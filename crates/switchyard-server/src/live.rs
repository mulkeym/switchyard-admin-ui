// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! In-memory feed of in-flight and recent routed requests for the admin UI.

use std::collections::{HashMap, VecDeque};
use std::fs::OpenOptions;
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime};

use parking_lot::Mutex;
use serde::Serialize;
use switchyard_protocol::Usage;

use crate::usage_metrics::token_usage;

const MAX_RECENT: usize = 80;
const PROMPT_CHARS: usize = 240;

/// Process-local live request journal.
#[derive(Clone)]
pub(crate) struct LiveFeed {
    inner: std::sync::Arc<Mutex<LiveInner>>,
    next_id: std::sync::Arc<AtomicU64>,
}

struct LiveInner {
    active: HashMap<u64, LiveRequest>,
    recent: VecDeque<LiveRequest>,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct LiveRequest {
    pub id: u64,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub active: bool,
    pub route: String,
    pub selected_model: String,
    pub rationale: String,
    pub prompt: String,
    pub kind: String,
    pub streaming: bool,
    pub status: Option<u16>,
    pub prompt_tokens: u64,
    pub cached_tokens: u64,
    pub completion_tokens: u64,
    pub messages: u32,
    pub tools: u32,
    pub context_chars: u64,
    pub system_chars: u64,
    pub tool_chars: u64,
    pub duration_ms: f64,
}

/// Inbound request shape recorded with the user-text snippet.
#[derive(Clone, Debug, Default)]
pub(crate) struct RequestShape {
    pub kind: String,
    pub messages: u32,
    pub tools: u32,
    pub context_chars: u64,
    pub system_chars: u64,
    pub tool_chars: u64,
}

/// Classifies Open WebUI background task prompts versus a normal user turn.
pub(crate) fn request_kind(prompt: &str) -> &'static str {
    let lower = prompt.to_ascii_lowercase();
    if lower.contains("### task:")
        || lower.contains("follow-up question")
        || lower.contains("generate a concise")
        || lower.contains("generate 1-3 broad tags")
    {
        "task"
    } else {
        "chat"
    }
}

impl LiveFeed {
    pub(crate) fn new() -> Self {
        Self {
            inner: std::sync::Arc::new(Mutex::new(LiveInner {
                active: HashMap::new(),
                recent: VecDeque::new(),
            })),
            next_id: std::sync::Arc::new(AtomicU64::new(1)),
        }
    }

    pub(crate) fn begin(
        &self,
        route: &str,
        prompt: &str,
        streaming: bool,
        shape: RequestShape,
    ) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let record = LiveRequest {
            id,
            started_at: rfc3339(SystemTime::now()),
            finished_at: None,
            active: true,
            route: route.to_string(),
            selected_model: String::new(),
            rationale: String::new(),
            prompt: truncate(prompt),
            kind: if shape.kind.is_empty() {
                request_kind(prompt).to_string()
            } else {
                shape.kind
            },
            streaming,
            status: None,
            prompt_tokens: 0,
            cached_tokens: 0,
            completion_tokens: 0,
            messages: shape.messages,
            tools: shape.tools,
            context_chars: shape.context_chars,
            system_chars: shape.system_chars,
            tool_chars: shape.tool_chars,
            duration_ms: 0.0,
        };
        self.inner.lock().active.insert(id, record);
        id
    }

    pub(crate) fn set_decision(&self, id: u64, model: &str, rationale: Option<&str>) {
        if let Some(record) = self.inner.lock().active.get_mut(&id) {
            record.selected_model = model.to_string();
            record.rationale = rationale.unwrap_or("").to_string();
        }
    }

    pub(crate) fn finish(&self, id: u64, status: u16, usage: Option<&Usage>, started: Instant) {
        let mut inner = self.inner.lock();
        let Some(mut record) = inner.active.remove(&id) else {
            return;
        };
        record.active = false;
        record.status = Some(status);
        record.finished_at = Some(rfc3339(SystemTime::now()));
        record.duration_ms = started.elapsed().as_secs_f64() * 1_000.0;
        if let Some(usage) = usage {
            let usage = token_usage(usage);
            record.prompt_tokens = usage.prompt_tokens;
            record.cached_tokens = usage.cached_tokens;
            record.completion_tokens = usage.completion_tokens;
        }
        persist_finished(&record);
        inner.recent.push_front(record);
        while inner.recent.len() > MAX_RECENT {
            inner.recent.pop_back();
        }
    }

    pub(crate) fn clear(&self) {
        let mut inner = self.inner.lock();
        inner.active.clear();
        inner.recent.clear();
    }

    pub(crate) fn snapshot(&self) -> LiveSnapshot {
        let inner = self.inner.lock();
        let mut active: Vec<_> = inner.active.values().cloned().collect();
        active.sort_by_key(|record| record.id);
        LiveSnapshot {
            active,
            recent: inner.recent.iter().cloned().collect(),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct LiveSnapshot {
    pub active: Vec<LiveRequest>,
    pub recent: Vec<LiveRequest>,
}

fn persist_finished(record: &LiveRequest) {
    tracing::info!(
        target: "switchyard",
        kind = record.kind.as_str(),
        messages = record.messages,
        tools = record.tools,
        context_chars = record.context_chars,
        system_chars = record.system_chars,
        tool_chars = record.tool_chars,
        prompt_tokens = record.prompt_tokens,
        cached_tokens = record.cached_tokens,
        completion_tokens = record.completion_tokens,
        "live request finished"
    );
    let path = "/tmp/switchyard-admin/last-requests.jsonl";
    let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) else {
        return;
    };
    let line = serde_json::json!({
        "kind": record.kind,
        "prompt": record.prompt,
        "selected_model": record.selected_model,
        "prompt_tokens": record.prompt_tokens,
        "cached_tokens": record.cached_tokens,
        "completion_tokens": record.completion_tokens,
        "messages": record.messages,
        "tools": record.tools,
        "context_chars": record.context_chars,
        "system_chars": record.system_chars,
        "tool_chars": record.tool_chars,
    });
    let _ = writeln!(file, "{line}");
}

fn truncate(text: &str) -> String {
    let trimmed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if trimmed.chars().count() <= PROMPT_CHARS {
        return trimmed;
    }
    let mut out: String = trimmed.chars().take(PROMPT_CHARS.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn rfc3339(time: SystemTime) -> String {
    humantime::format_rfc3339_millis(time).to_string()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn recent_ring_evicts_oldest() {
        let feed = LiveFeed::new();
        let start = Instant::now();
        for index in 0..(MAX_RECENT + 5) {
            let id = feed.begin(
                "switchyard",
                &format!("prompt {index}"),
                false,
                RequestShape::default(),
            );
            feed.set_decision(id, "model/a", Some("ok"));
            feed.finish(id, 200, None, start);
        }
        let snap = feed.snapshot();
        assert_eq!(snap.recent.len(), MAX_RECENT);
        assert!(snap.active.is_empty());
        assert!(snap.recent[0].prompt.contains(&(MAX_RECENT + 4).to_string()));
    }

    #[test]
    fn begin_shows_as_active_until_finish() {
        let feed = LiveFeed::new();
        let id = feed.begin(
            "switchyard",
            "hello world",
            true,
            RequestShape {
                messages: 1,
                tools: 0,
                context_chars: 80,
                ..RequestShape::default()
            },
        );
        feed.set_decision(id, "weak", Some("custom"));
        let snap = feed.snapshot();
        assert_eq!(snap.active.len(), 1);
        assert_eq!(snap.active[0].selected_model, "weak");
        assert_eq!(snap.active[0].messages, 1);
        assert_eq!(snap.active[0].context_chars, 80);
        assert!(snap.active[0].active);
        feed.finish(id, 200, None, Instant::now() - Duration::from_millis(10));
        let snap = feed.snapshot();
        assert!(snap.active.is_empty());
        assert_eq!(snap.recent[0].status, Some(200));
        feed.clear();
        let snap = feed.snapshot();
        assert!(snap.active.is_empty());
        assert!(snap.recent.is_empty());
    }

    #[test]
    fn finish_copies_prompt_and_cached_from_usage() {
        let feed = LiveFeed::new();
        let id = feed.begin("switchyard", "hi", false, RequestShape::default());
        let usage = Usage {
            input_tokens: Some(9),
            cache: Usage::cache_details(Some(2), None),
            output_tokens: Some(8),
            ..Usage::default()
        };
        feed.finish(id, 200, Some(&usage), Instant::now());
        let snap = feed.snapshot();
        assert_eq!(snap.recent[0].prompt_tokens, 11);
        assert_eq!(snap.recent[0].cached_tokens, 2);
        assert_eq!(snap.recent[0].completion_tokens, 8);
    }

    #[test]
    fn request_kind_tags_open_webui_task_prompts() {
        assert_eq!(request_kind("hi"), "chat");
        assert_eq!(
            request_kind("### Task:\nSuggest 3-5 relevant follow-up questions"),
            "task"
        );
        assert_eq!(
            request_kind("### Task:\nGenerate a concise 3-5 word title"),
            "task"
        );
    }
}
