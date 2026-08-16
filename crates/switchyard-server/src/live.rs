// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! In-memory feed of in-flight and recent routed requests for the admin UI.

use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use parking_lot::Mutex;
use serde::Serialize;
use switchyard_protocol::{LlmRequest, Role, Usage};

use crate::usage_metrics::token_usage;

const MAX_RECENT: usize = 80;
const MAX_JUDGES: usize = 40;
const MAX_SESSIONS: usize = 5;
const PROMPT_CHARS: usize = 240;
const LABEL_CHARS: usize = 80;
const TASK_ATTACH_WINDOW: Duration = Duration::from_secs(5);

/// Process-local live request journal.
#[derive(Clone)]
pub(crate) struct LiveFeed {
    inner: std::sync::Arc<Mutex<LiveInner>>,
    next_id: std::sync::Arc<AtomicU64>,
}

struct LiveInner {
    active: HashMap<u64, LiveRequest>,
    recent: VecDeque<LiveRequest>,
    judges: VecDeque<JudgeCall>,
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
    pub response: String,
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
    pub session_id: String,
    pub key_kind: String,
    pub join_reason: String,
    pub tool_names: Vec<String>,
    #[serde(skip)]
    started_instant: Instant,
    #[serde(skip)]
    finished_instant: Option<Instant>,
    #[serde(skip)]
    header_session_id: Option<String>,
    #[serde(skip)]
    opening: Option<String>,
    #[serde(skip)]
    prompt_raw: String,
}

/// Inputs for one completed classifier or judge call.
pub(crate) struct JudgeObservation<'a> {
    pub route: &'a str,
    pub judge_model: &'a str,
    pub prompt: &'a str,
    pub response: &'a str,
    pub success: bool,
    pub usage: Option<&'a Usage>,
    pub duration: Duration,
}

/// One completed classifier or judge call for the dashboard Judge section.
#[derive(Clone, Debug, Serialize)]
pub(crate) struct JudgeCall {
    pub id: u64,
    pub finished_at: String,
    pub route: String,
    pub judge_model: String,
    pub prompt: String,
    pub response: String,
    pub selected_model: String,
    pub success: bool,
    pub prompt_tokens: u64,
    pub cached_tokens: u64,
    pub completion_tokens: u64,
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
    pub session_id: Option<String>,
    pub opening: Option<String>,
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

/// Latest non-empty user message. Used for kind detection and session joining.
pub(crate) fn last_user_text(request: &LlmRequest) -> String {
    request
        .messages
        .iter()
        .rev()
        .filter(|message| message.role == Role::User)
        .filter_map(|message| message.text_content("\n"))
        .find(|text| !text.trim().is_empty())
        .unwrap_or_default()
}

/// Newest user turn from a last-user-message blob, for the Live prompt column.
///
/// Coding agents and Open WebUI side-tasks often send the whole transcript in
/// one user string. The row should show only the new user text.
pub(crate) fn latest_user_turn(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Some(turn) = last_delimited_user(trimmed, "<user_query>", "</user_query>") {
        return turn;
    }
    if let Some(turn) =
        last_marked_user(trimmed, "<|im_start|>user", &["<|im_end|>", "<|im_start|>"])
    {
        return turn;
    }
    if let Some(turn) = last_marked_user(
        trimmed,
        "<|start_header_id|>user<|end_header_id|>",
        &["<|eot_id|>", "<|start_header_id|>"],
    ) {
        return turn;
    }
    if let Some(turn) = last_marked_user(
        trimmed,
        "<start_of_turn>user",
        &["<end_of_turn>", "<start_of_turn>"],
    ) {
        return turn;
    }
    if let Some(turn) = last_inst_user(trimmed) {
        return turn;
    }
    if let Some(turn) = last_labeled_user(trimmed) {
        return turn;
    }
    trimmed.to_string()
}

/// First user message that is not an Open WebUI-style side task.
pub(crate) fn opening_task_text(request: &LlmRequest) -> Option<String> {
    request
        .messages
        .iter()
        .filter(|message| message.role == Role::User)
        .filter_map(|message| message.text_content("\n"))
        .find(|text| request_kind(text) == "chat")
        .filter(|text| !text.trim().is_empty())
}

impl LiveFeed {
    pub(crate) fn new() -> Self {
        Self {
            inner: std::sync::Arc::new(Mutex::new(LiveInner {
                active: HashMap::new(),
                recent: VecDeque::new(),
                judges: VecDeque::new(),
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
        let kind = if shape.kind.is_empty() {
            request_kind(prompt).to_string()
        } else {
            shape.kind
        };
        let record = LiveRequest {
            id,
            started_at: rfc3339(SystemTime::now()),
            finished_at: None,
            active: true,
            route: route.to_string(),
            selected_model: String::new(),
            rationale: String::new(),
            prompt: clip(&latest_user_turn(prompt), PROMPT_CHARS),
            response: String::new(),
            kind,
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
            session_id: String::new(),
            key_kind: String::new(),
            join_reason: String::new(),
            tool_names: Vec::new(),
            started_instant: Instant::now(),
            finished_instant: None,
            header_session_id: nonempty(shape.session_id),
            opening: nonempty(shape.opening),
            prompt_raw: prompt.to_string(),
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

    pub(crate) fn record_tools<I, S>(&self, id: u64, names: I)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        if let Some(record) = self.inner.lock().active.get_mut(&id) {
            push_unique_tools(&mut record.tool_names, names);
        }
    }

    pub(crate) fn finish(
        &self,
        id: u64,
        status: u16,
        usage: Option<&Usage>,
        started: Instant,
        response: Option<&str>,
    ) {
        let mut inner = self.inner.lock();
        let Some(mut record) = inner.active.remove(&id) else {
            return;
        };
        record.active = false;
        record.status = Some(status);
        record.finished_at = Some(rfc3339(SystemTime::now()));
        record.finished_instant = Some(Instant::now());
        record.duration_ms = started.elapsed().as_secs_f64() * 1_000.0;
        if let Some(usage) = usage {
            let usage = token_usage(usage);
            record.prompt_tokens = usage.prompt_tokens;
            record.cached_tokens = usage.cached_tokens;
            record.completion_tokens = usage.completion_tokens;
        }
        if let Some(response) = response {
            record.response = clip(response, PROMPT_CHARS);
        }
        persist_finished(&record);
        inner.recent.push_front(record);
        while inner.recent.len() > MAX_RECENT {
            inner.recent.pop_back();
        }
    }

    /// Records one completed classifier or judge call for the dashboard Judge table.
    pub(crate) fn record_judge(&self, observation: JudgeObservation<'_>) -> u64 {
        let tokens = observation.usage.map(token_usage).unwrap_or_default();
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let record = JudgeCall {
            id,
            finished_at: rfc3339(SystemTime::now()),
            route: if observation.route.is_empty() {
                "unkeyed".to_string()
            } else {
                observation.route.to_string()
            },
            judge_model: observation.judge_model.to_string(),
            prompt: clip(&latest_user_turn(observation.prompt), PROMPT_CHARS),
            response: clip(observation.response, PROMPT_CHARS),
            selected_model: String::new(),
            success: observation.success,
            prompt_tokens: tokens.prompt_tokens,
            cached_tokens: tokens.cached_tokens,
            completion_tokens: tokens.completion_tokens,
            duration_ms: observation.duration.as_secs_f64() * 1_000.0,
        };
        let mut inner = self.inner.lock();
        inner.judges.push_front(record);
        while inner.judges.len() > MAX_JUDGES {
            inner.judges.pop_back();
        }
        id
    }

    /// Names the serving model the parent request used after this judge call.
    pub(crate) fn set_judge_selected(&self, id: u64, model: &str) {
        if let Some(record) = self.inner.lock().judges.iter_mut().find(|row| row.id == id) {
            record.selected_model = model.to_string();
        }
    }

    pub(crate) fn clear(&self) {
        let mut inner = self.inner.lock();
        inner.active.clear();
        inner.recent.clear();
        inner.judges.clear();
    }

    pub(crate) fn snapshot(&self) -> LiveSnapshot {
        let inner = self.inner.lock();
        LiveSnapshot {
            active_requests: inner.active.len(),
            sessions: group_sessions(&inner),
            judges: inner.judges.iter().cloned().collect(),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct LiveSnapshot {
    pub sessions: Vec<LiveSession>,
    pub judges: Vec<JudgeCall>,
    pub active_requests: usize,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct LiveSession {
    pub id: String,
    pub key_kind: String,
    pub label: String,
    pub route: String,
    pub active: bool,
    pub started_at: String,
    pub last_activity_at: String,
    pub request_count: usize,
    pub prompt_tokens: u64,
    pub cached_tokens: u64,
    pub completion_tokens: u64,
    pub tool_names: Vec<String>,
    pub models: Vec<String>,
    pub kinds: BTreeMap<String, u64>,
    pub joins: BTreeMap<String, u64>,
    pub model_counts: BTreeMap<String, u64>,
    pub tool_counts: BTreeMap<String, u64>,
    pub requests: Vec<LiveRequest>,
}

#[derive(Clone)]
struct Assignment {
    session_id: String,
    key_kind: String,
    join_reason: String,
}

fn group_sessions(inner: &LiveInner) -> Vec<LiveSession> {
    let mut records: Vec<LiveRequest> = inner
        .active
        .values()
        .cloned()
        .chain(inner.recent.iter().cloned())
        .collect();
    records.sort_by_key(|record| record.id);

    let mut assigned: HashMap<u64, Assignment> = HashMap::new();
    let mut session_opening: HashMap<String, String> = HashMap::new();
    let mut session_key_kind: HashMap<String, String> = HashMap::new();

    for record in &records {
        if let Some(header) = record.header_session_id.as_deref() {
            let session_id = format!("header:{header}");
            remember_opening(&mut session_opening, &session_id, record.opening.as_deref());
            session_key_kind.insert(session_id.clone(), "header".to_string());
            assigned.insert(
                record.id,
                Assignment {
                    session_id,
                    key_kind: "header".to_string(),
                    join_reason: "session_header".to_string(),
                },
            );
            continue;
        }
        if record.kind == "task" {
            continue;
        }
        if let Some(opening) = record.opening.as_deref() {
            let session_id = format!("hash:{}", opening_hash(opening));
            remember_opening(&mut session_opening, &session_id, Some(opening));
            session_key_kind.insert(session_id.clone(), "opening_hash".to_string());
            assigned.insert(
                record.id,
                Assignment {
                    session_id,
                    key_kind: "opening_hash".to_string(),
                    join_reason: "opening_hash".to_string(),
                },
            );
        } else {
            let session_id = format!("unkeyed:{}", record.id);
            session_key_kind.insert(session_id.clone(), "unkeyed".to_string());
            assigned.insert(
                record.id,
                Assignment {
                    session_id,
                    key_kind: "unkeyed".to_string(),
                    join_reason: "unkeyed".to_string(),
                },
            );
        }
    }

    for record in &records {
        if assigned.contains_key(&record.id) {
            continue;
        }
        if let Some(session_id) =
            best_contained_session(record, &records, &assigned, &session_opening)
        {
            let key_kind = session_key_kind
                .get(&session_id)
                .cloned()
                .unwrap_or_else(|| "unkeyed".to_string());
            assigned.insert(
                record.id,
                Assignment {
                    session_id,
                    key_kind,
                    join_reason: "task_contains_opening".to_string(),
                },
            );
            continue;
        }
        let candidates = recent_chat_sessions(record, &records, &assigned);
        if candidates.len() == 1 {
            let session_id = candidates.into_iter().next().expect("one candidate");
            let key_kind = session_key_kind
                .get(&session_id)
                .cloned()
                .unwrap_or_else(|| "unkeyed".to_string());
            assigned.insert(
                record.id,
                Assignment {
                    session_id,
                    key_kind,
                    join_reason: "task_recent_same_route".to_string(),
                },
            );
        } else {
            let session_id = format!("unkeyed:{}", record.id);
            session_key_kind.insert(session_id.clone(), "unkeyed".to_string());
            assigned.insert(
                record.id,
                Assignment {
                    session_id,
                    key_kind: "unkeyed".to_string(),
                    join_reason: "unkeyed".to_string(),
                },
            );
        }
    }

    let mut grouped: HashMap<String, Vec<LiveRequest>> = HashMap::new();
    for mut record in records {
        let Some(assignment) = assigned.get(&record.id) else {
            continue;
        };
        record.session_id = assignment.session_id.clone();
        record.key_kind = assignment.key_kind.clone();
        record.join_reason = assignment.join_reason.clone();
        grouped
            .entry(assignment.session_id.clone())
            .or_default()
            .push(record);
    }

    let mut sessions: Vec<LiveSession> = grouped
        .into_iter()
        .map(|(id, mut requests)| {
            requests.sort_by(|left, right| {
                left.activity()
                    .cmp(&right.activity())
                    .then_with(|| left.id.cmp(&right.id))
            });
            build_session(id, requests)
        })
        .collect();
    sessions.sort_by(|left, right| {
        right
            .last_activity()
            .cmp(&left.last_activity())
            .then_with(|| right_max_id(right).cmp(&right_max_id(left)))
    });
    sessions.truncate(MAX_SESSIONS);
    for session in &mut sessions {
        session.requests.reverse();
    }
    sessions
}

fn remember_opening(map: &mut HashMap<String, String>, session_id: &str, opening: Option<&str>) {
    if let Some(opening) = opening
        && !map.contains_key(session_id)
    {
        map.insert(session_id.to_string(), opening.to_string());
    }
}

fn best_contained_session(
    task: &LiveRequest,
    records: &[LiveRequest],
    assigned: &HashMap<u64, Assignment>,
    session_opening: &HashMap<String, String>,
) -> Option<String> {
    let mut best: Option<(String, Instant)> = None;
    for (session_id, opening) in session_opening {
        if opening.is_empty() || !task.prompt_raw.contains(opening.as_str()) {
            continue;
        }
        let activity = session_activity(session_id, records, assigned);
        if best
            .as_ref()
            .is_none_or(|(_, current)| activity >= *current)
        {
            best = Some((session_id.clone(), activity));
        }
    }
    best.map(|(session_id, _)| session_id)
}

fn recent_chat_sessions(
    task: &LiveRequest,
    records: &[LiveRequest],
    assigned: &HashMap<u64, Assignment>,
) -> HashSet<String> {
    records
        .iter()
        .filter(|record| record.kind == "chat" && record.route == task.route)
        .filter(|record| within_window(task, record))
        .filter_map(|record| assigned.get(&record.id).map(|a| a.session_id.clone()))
        .collect()
}

fn session_activity(
    session_id: &str,
    records: &[LiveRequest],
    assigned: &HashMap<u64, Assignment>,
) -> Instant {
    records
        .iter()
        .filter(|record| {
            assigned
                .get(&record.id)
                .is_some_and(|assignment| assignment.session_id == session_id)
        })
        .map(LiveRequest::activity)
        .max()
        .unwrap_or_else(Instant::now)
}

fn within_window(task: &LiveRequest, other: &LiveRequest) -> bool {
    let left = task.activity();
    let right = other.activity();
    let delta = if left >= right {
        left.duration_since(right)
    } else {
        right.duration_since(left)
    };
    delta <= TASK_ATTACH_WINDOW
}

fn build_session(id: String, chronological: Vec<LiveRequest>) -> LiveSession {
    let key_kind = chronological
        .first()
        .map(|record| record.key_kind.clone())
        .unwrap_or_else(|| "unkeyed".to_string());
    let label = session_label(&key_kind, &id, &chronological);
    let newest = chronological
        .last()
        .expect("session has at least one request");
    let oldest = chronological
        .first()
        .expect("session has at least one request");
    let mut prompt_tokens = 0;
    let mut cached_tokens = 0;
    let mut completion_tokens = 0;
    let mut tool_names = Vec::new();
    let mut models = Vec::new();
    let mut kinds = BTreeMap::new();
    let mut joins = BTreeMap::new();
    let mut model_counts = BTreeMap::new();
    let mut tool_counts = BTreeMap::new();
    let mut active = false;
    for record in &chronological {
        active |= record.active;
        if !record.active {
            prompt_tokens += record.prompt_tokens;
            cached_tokens += record.cached_tokens;
            completion_tokens += record.completion_tokens;
        }
        push_unique_tools(&mut tool_names, record.tool_names.iter());
        for name in &record.tool_names {
            *tool_counts.entry(name.clone()).or_insert(0) += 1;
        }
        if !record.selected_model.is_empty() {
            push_unique_tools(&mut models, [&record.selected_model]);
            *model_counts
                .entry(record.selected_model.clone())
                .or_insert(0) += 1;
        }
        let kind = if record.kind.is_empty() {
            "chat"
        } else {
            record.kind.as_str()
        };
        *kinds.entry(kind.to_string()).or_insert(0) += 1;
        if !record.join_reason.is_empty() {
            *joins.entry(record.join_reason.clone()).or_insert(0) += 1;
        }
    }
    LiveSession {
        id,
        key_kind,
        label,
        route: newest.route.clone(),
        active,
        started_at: oldest.started_at.clone(),
        last_activity_at: newest.activity_stamp().to_string(),
        request_count: chronological.len(),
        prompt_tokens,
        cached_tokens,
        completion_tokens,
        tool_names,
        models,
        kinds,
        joins,
        model_counts,
        tool_counts,
        requests: chronological,
    }
}

fn session_label(key_kind: &str, session_id: &str, requests: &[LiveRequest]) -> String {
    match key_kind {
        "header" => session_id
            .strip_prefix("header:")
            .unwrap_or(session_id)
            .to_string(),
        "opening_hash" => requests
            .iter()
            .find_map(|record| record.opening.as_deref())
            .map(|opening| clip(opening, LABEL_CHARS))
            .unwrap_or_else(|| "unkeyed".to_string()),
        _ => "unkeyed".to_string(),
    }
}

impl LiveSession {
    fn last_activity(&self) -> Instant {
        self.requests
            .iter()
            .map(LiveRequest::activity)
            .max()
            .unwrap_or_else(Instant::now)
    }
}

impl LiveRequest {
    fn activity(&self) -> Instant {
        self.finished_instant.unwrap_or(self.started_instant)
    }

    fn activity_stamp(&self) -> &str {
        self.finished_at
            .as_deref()
            .unwrap_or(self.started_at.as_str())
    }
}

fn right_max_id(session: &LiveSession) -> u64 {
    session
        .requests
        .iter()
        .map(|record| record.id)
        .max()
        .unwrap_or(0)
}

fn opening_hash(text: &str) -> String {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

fn nonempty(value: Option<String>) -> Option<String> {
    value.filter(|text| !text.is_empty())
}

fn push_unique_tools<I, S>(dest: &mut Vec<String>, names: I)
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    for name in names {
        let name = name.as_ref().trim();
        if name.is_empty() || dest.iter().any(|existing| existing == name) {
            continue;
        }
        dest.push(name.to_string());
    }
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
}

fn last_delimited_user(text: &str, open: &str, close: &str) -> Option<String> {
    let start = text.rfind(open)? + open.len();
    let rest = text.get(start..)?;
    let end = rest.find(close).unwrap_or(rest.len());
    let turn = rest.get(..end)?.trim();
    (!turn.is_empty()).then(|| turn.to_string())
}

fn last_marked_user(text: &str, start_mark: &str, end_marks: &[&str]) -> Option<String> {
    let start = text.rfind(start_mark)? + start_mark.len();
    let rest = text.get(start..)?.trim_start_matches(['\n', '\r']);
    let end = end_marks
        .iter()
        .filter_map(|mark| rest.find(mark))
        .min()
        .unwrap_or(rest.len());
    let turn = rest.get(..end)?.trim();
    (!turn.is_empty()).then(|| turn.to_string())
}

fn last_inst_user(text: &str) -> Option<String> {
    last_delimited_user(text, "[INST]", "[/INST]")
}

fn last_labeled_user(text: &str) -> Option<String> {
    let mut starts = Vec::new();
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        if let Some(label_len) = user_label_len(trim_line_end(line)) {
            starts.push(offset + label_len);
        }
        offset += line.len();
    }
    if starts.is_empty() {
        return None;
    }
    if starts.len() < 2 && !looks_like_transcript(text) {
        return None;
    }
    let body = text.get(*starts.last()?..)?;
    let mut end = body.len();
    let mut seen = 0;
    for line in body.split_inclusive('\n') {
        if seen > 0 && is_turn_stop(trim_line_end(line)) {
            end = seen;
            break;
        }
        seen += line.len();
    }
    let turn = body.get(..end)?.trim();
    (!turn.is_empty()).then(|| turn.to_string())
}

fn looks_like_transcript(text: &str) -> bool {
    text.contains("<chat_history>")
        || text.split('\n').any(|line| {
            strip_markup_prefix(line)
                .get(..10)
                .is_some_and(|head| head.eq_ignore_ascii_case("ASSISTANT:"))
        })
}

fn user_label_len(line: &str) -> Option<usize> {
    let stripped = strip_markup_prefix(line);
    let skipped = line.len().saturating_sub(stripped.len());
    for label in ["USER:", "HUMAN:"] {
        if stripped
            .get(..label.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(label))
        {
            return Some(skipped + label.len());
        }
    }
    None
}

fn is_turn_stop(line: &str) -> bool {
    let trimmed = line.trim_start();
    if trimmed.starts_with("</chat_history>")
        || trimmed.starts_with("<|im_start|>")
        || trimmed.starts_with("<start_of_turn>")
        || trimmed.starts_with("<|start_header_id|>")
    {
        return true;
    }
    let stripped = strip_markup_prefix(trimmed);
    ["ASSISTANT:", "USER:", "HUMAN:", "SYSTEM:", "MODEL:", "AI:"]
        .iter()
        .any(|label| {
            stripped
                .get(..label.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(label))
        })
}

fn strip_markup_prefix(line: &str) -> &str {
    line.trim_start_matches(['#', '*', '-', ' ', '\t'])
}

fn trim_line_end(line: &str) -> &str {
    line.trim_end_matches(['\n', '\r'])
}

fn clip(text: &str, max: usize) -> String {
    let trimmed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if trimmed.chars().count() <= max {
        return trimmed;
    }
    let mut out: String = trimmed.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn rfc3339(time: SystemTime) -> String {
    humantime::format_rfc3339_millis(time).to_string()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use switchyard_protocol::{LlmRequest, Message, Role};

    use super::*;

    fn chat(opening: &str) -> RequestShape {
        RequestShape {
            kind: "chat".to_string(),
            opening: Some(opening.to_string()),
            messages: 1,
            ..RequestShape::default()
        }
    }

    fn header(session: &str, opening: &str) -> RequestShape {
        RequestShape {
            kind: "chat".to_string(),
            session_id: Some(session.to_string()),
            opening: Some(opening.to_string()),
            messages: 1,
            ..RequestShape::default()
        }
    }

    fn task() -> RequestShape {
        RequestShape {
            kind: "task".to_string(),
            ..RequestShape::default()
        }
    }

    fn done(feed: &LiveFeed, id: u64) {
        feed.finish(
            id,
            200,
            None,
            Instant::now() - Duration::from_millis(5),
            None,
        );
    }

    fn first_session(snap: &LiveSnapshot) -> &LiveSession {
        snap.sessions.first().expect("session")
    }

    #[test]
    fn recent_ring_keeps_newest_sessions_only() {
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
            feed.finish(id, 200, None, start, None);
        }
        let snap = feed.snapshot();
        assert_eq!(snap.sessions.len(), MAX_SESSIONS);
        assert_eq!(snap.active_requests, 0);
        assert!(
            first_session(&snap).requests[0]
                .prompt
                .contains(&(MAX_RECENT + 4).to_string())
        );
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
                opening: Some("hello world".to_string()),
                ..RequestShape::default()
            },
        );
        feed.set_decision(id, "weak", Some("custom"));
        let snap = feed.snapshot();
        assert_eq!(snap.active_requests, 1);
        assert_eq!(snap.sessions.len(), 1);
        assert!(first_session(&snap).active);
        assert_eq!(first_session(&snap).requests[0].selected_model, "weak");
        assert_eq!(first_session(&snap).requests[0].messages, 1);
        assert_eq!(first_session(&snap).requests[0].context_chars, 80);
        feed.finish(
            id,
            200,
            None,
            Instant::now() - Duration::from_millis(10),
            None,
        );
        let snap = feed.snapshot();
        assert_eq!(snap.active_requests, 0);
        assert!(!first_session(&snap).active);
        assert_eq!(first_session(&snap).requests[0].status, Some(200));
        feed.clear();
        let snap = feed.snapshot();
        assert!(snap.sessions.is_empty());
        assert!(snap.judges.is_empty());
        assert_eq!(snap.active_requests, 0);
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
        feed.finish(
            id,
            200,
            Some(&usage),
            Instant::now(),
            Some("here is the answer"),
        );
        let snap = feed.snapshot();
        let row = &first_session(&snap).requests[0];
        assert_eq!(row.prompt_tokens, 11);
        assert_eq!(row.cached_tokens, 2);
        assert_eq!(row.completion_tokens, 8);
        assert_eq!(row.response, "here is the answer");
        assert_eq!(first_session(&snap).prompt_tokens, 11);
    }

    #[test]
    fn judge_ring_keeps_newest_calls_and_names_the_route() {
        let feed = LiveFeed::new();
        let usage = Usage {
            input_tokens: Some(10),
            output_tokens: Some(2),
            ..Usage::default()
        };
        for index in 0..(MAX_JUDGES + 3) {
            let prompt = format!("classify {index}");
            feed.record_judge(JudgeObservation {
                route: "smart",
                judge_model: "model/classifier",
                prompt: &prompt,
                response: r#"{"p_solve":0.9}"#,
                success: true,
                usage: Some(&usage),
                duration: Duration::from_millis(8),
            });
        }
        feed.record_judge(JudgeObservation {
            route: "",
            judge_model: "model/classifier",
            prompt: "ungrouped",
            response: "",
            success: false,
            usage: None,
            duration: Duration::from_millis(3),
        });
        let snap = feed.snapshot();
        assert_eq!(snap.judges.len(), MAX_JUDGES);
        assert_eq!(snap.judges[0].route, "unkeyed");
        assert!(!snap.judges[0].success);
        assert_eq!(snap.judges[1].route, "smart");
        assert_eq!(snap.judges[1].judge_model, "model/classifier");
        assert_eq!(snap.judges[1].prompt_tokens, 10);
        assert_eq!(snap.judges[1].completion_tokens, 2);
        assert!(snap.judges[1].selected_model.is_empty());
        assert!(
            snap.judges[1]
                .prompt
                .contains(&(MAX_JUDGES + 2).to_string())
        );
        feed.set_judge_selected(snap.judges[1].id, "model/weak");
        assert_eq!(feed.snapshot().judges[1].selected_model, "model/weak");
        feed.clear();
        assert!(feed.snapshot().judges.is_empty());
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

    #[test]
    fn header_sessions_group_and_split() {
        let feed = LiveFeed::new();
        let a1 = feed.begin("switchyard", "one", false, header("s-a", "one"));
        let a2 = feed.begin("switchyard", "two", false, header("s-a", "one"));
        let b1 = feed.begin("switchyard", "other", false, header("s-b", "other"));
        done(&feed, a1);
        done(&feed, a2);
        done(&feed, b1);
        let snap = feed.snapshot();
        assert_eq!(snap.sessions.len(), 2);
        let session_a = snap
            .sessions
            .iter()
            .find(|session| session.id == "header:s-a")
            .expect("s-a");
        assert_eq!(session_a.key_kind, "header");
        assert_eq!(session_a.label, "s-a");
        assert_eq!(session_a.request_count, 2);
        assert!(
            session_a
                .requests
                .iter()
                .all(|row| row.join_reason == "session_header")
        );
        assert_eq!(session_a.requests[0].prompt, "two");
        assert!(
            snap.sessions
                .iter()
                .any(|session| session.id == "header:s-b" && session.request_count == 1)
        );
    }

    #[test]
    fn opening_hash_groups_same_opening_only() {
        let feed = LiveFeed::new();
        let a1 = feed.begin("switchyard", "follow up a", false, chat("Add a unit test."));
        let a2 = feed.begin("switchyard", "follow up b", false, chat("Add a unit test."));
        let b1 = feed.begin("switchyard", "other", false, chat("Reimplement this."));
        done(&feed, a1);
        done(&feed, a2);
        done(&feed, b1);
        let snap = feed.snapshot();
        assert_eq!(snap.sessions.len(), 2);
        let hashed = snap
            .sessions
            .iter()
            .find(|session| session.request_count == 2)
            .expect("hashed pair");
        assert_eq!(hashed.key_kind, "opening_hash");
        assert_eq!(hashed.label, "Add a unit test.");
        assert!(
            hashed
                .requests
                .iter()
                .all(|row| row.join_reason == "opening_hash")
        );
        assert!(hashed.id.starts_with("hash:"));
    }

    #[test]
    fn task_joins_when_prompt_contains_opening() {
        let feed = LiveFeed::new();
        let chat_id = feed.begin(
            "switchyard",
            "Add a unit test.",
            false,
            chat("Add a unit test."),
        );
        done(&feed, chat_id);
        let task_id = feed.begin(
            "switchyard",
            "### Task:\nGenerate a concise title\n\nAdd a unit test.",
            false,
            task(),
        );
        done(&feed, task_id);
        let snap = feed.snapshot();
        assert_eq!(snap.sessions.len(), 1);
        let session = first_session(&snap);
        assert_eq!(session.request_count, 2);
        assert_eq!(session.requests[0].join_reason, "task_contains_opening");
        assert_eq!(session.requests[0].kind, "task");
        assert_eq!(session.requests[1].join_reason, "opening_hash");
    }

    #[test]
    fn task_joins_single_recent_same_route_chat() {
        let feed = LiveFeed::new();
        let chat_id = feed.begin(
            "switchyard",
            "secret opening",
            false,
            chat("secret opening"),
        );
        done(&feed, chat_id);
        let task_id = feed.begin(
            "switchyard",
            "### Task:\nGenerate a concise title",
            false,
            task(),
        );
        done(&feed, task_id);
        let snap = feed.snapshot();
        assert_eq!(snap.sessions.len(), 1);
        assert_eq!(
            first_session(&snap).requests[0].join_reason,
            "task_recent_same_route"
        );
    }

    #[test]
    fn task_stays_unkeyed_when_two_recent_chats_share_a_route() {
        let feed = LiveFeed::new();
        let a = feed.begin("switchyard", "alpha", false, chat("alpha opening"));
        let b = feed.begin("switchyard", "beta", false, chat("beta opening"));
        done(&feed, a);
        done(&feed, b);
        let task_id = feed.begin(
            "switchyard",
            "### Task:\nGenerate a concise title",
            false,
            task(),
        );
        done(&feed, task_id);
        let snap = feed.snapshot();
        assert_eq!(snap.sessions.len(), 3);
        let lone = snap
            .sessions
            .iter()
            .find(|session| session.requests.iter().any(|row| row.kind == "task"))
            .expect("task session");
        assert_eq!(lone.key_kind, "unkeyed");
        assert_eq!(lone.label, "unkeyed");
        assert_eq!(lone.requests[0].join_reason, "unkeyed");
    }

    #[test]
    fn header_wins_over_opening_hash() {
        let feed = LiveFeed::new();
        let hashed = feed.begin("switchyard", "shared", false, chat("shared opening"));
        let headed = feed.begin(
            "switchyard",
            "shared",
            false,
            header("explicit", "shared opening"),
        );
        done(&feed, hashed);
        done(&feed, headed);
        let snap = feed.snapshot();
        assert_eq!(snap.sessions.len(), 2);
        assert!(
            snap.sessions
                .iter()
                .any(|session| session.id == "header:explicit")
        );
        assert!(
            snap.sessions
                .iter()
                .any(|session| session.key_kind == "opening_hash")
        );
    }

    #[test]
    fn snapshot_orders_sessions_and_requests_newest_first() {
        let feed = LiveFeed::new();
        let mut ids = Vec::new();
        for index in 0..6 {
            let id = feed.begin(
                "switchyard",
                &format!("session {index}"),
                false,
                chat(&format!("opening {index}")),
            );
            done(&feed, id);
            ids.push(id);
        }
        let extra = feed.begin("switchyard", "later turn", false, chat("opening 5"));
        done(&feed, extra);
        let snap = feed.snapshot();
        assert_eq!(snap.sessions.len(), 5);
        assert!(first_session(&snap).label.contains("opening 5"));
        assert_eq!(first_session(&snap).requests[0].prompt, "later turn");
        assert_eq!(first_session(&snap).requests[1].prompt, "session 5");
        assert!(
            !snap
                .sessions
                .iter()
                .any(|session| session.label.contains("opening 0"))
        );
    }

    #[test]
    fn session_returns_all_prompts_and_full_counts() {
        let feed = LiveFeed::new();
        for index in 0..7 {
            let id = feed.begin(
                "switchyard",
                &format!("turn {index}"),
                false,
                chat("shared opening"),
            );
            feed.set_decision(id, if index < 5 { "weak" } else { "strong" }, None);
            done(&feed, id);
        }
        let task_id = feed.begin(
            "switchyard",
            "### Task:\nGenerate a concise title\n\nshared opening",
            false,
            task(),
        );
        done(&feed, task_id);
        let snap = feed.snapshot();
        let session = first_session(&snap);
        assert_eq!(session.request_count, 8);
        assert_eq!(session.requests.len(), 8);
        assert_eq!(session.requests[0].kind, "task");
        assert_eq!(session.requests[1].prompt, "turn 6");
        assert_eq!(session.requests[7].prompt, "turn 0");
        assert_eq!(session.kinds.get("chat"), Some(&7));
        assert_eq!(session.kinds.get("task"), Some(&1));
        assert_eq!(session.joins.get("opening_hash"), Some(&7));
        assert_eq!(session.joins.get("task_contains_opening"), Some(&1));
        assert_eq!(session.models, ["weak", "strong"]);
        assert_eq!(session.model_counts.get("weak"), Some(&5));
        assert_eq!(session.model_counts.get("strong"), Some(&2));
    }

    #[test]
    fn advertised_tools_are_not_invoked_tool_names() {
        let feed = LiveFeed::new();
        let id = feed.begin(
            "switchyard",
            "use tools",
            false,
            RequestShape {
                kind: "chat".to_string(),
                opening: Some("use tools".to_string()),
                tools: 4,
                ..RequestShape::default()
            },
        );
        feed.record_tools(id, ["Read", "Bash", "Read"]);
        done(&feed, id);
        let snap = feed.snapshot();
        let session = first_session(&snap);
        assert_eq!(session.requests[0].tools, 4);
        assert_eq!(session.requests[0].tool_names, ["Read", "Bash"]);
        assert_eq!(session.tool_names, ["Read", "Bash"]);
        assert_eq!(session.tool_counts.get("Read"), Some(&1));
        assert_eq!(session.tool_counts.get("Bash"), Some(&1));
    }

    #[test]
    fn last_user_text_is_the_latest_user_message() {
        let request = LlmRequest {
            messages: vec![
                Message::text(Role::System, "instructions"),
                Message::text(Role::User, "Add a unit test."),
                Message::text(Role::Assistant, "Which file?"),
                Message::text(Role::User, "the parser"),
            ],
            ..LlmRequest::default()
        };
        assert_eq!(last_user_text(&request), "the parser");
        assert_eq!(last_user_text(&LlmRequest::default()), "");
    }

    #[test]
    fn latest_user_turn_keeps_a_plain_prompt() {
        assert_eq!(latest_user_turn("Add a unit test."), "Add a unit test.");
        assert_eq!(latest_user_turn("User: I need help"), "User: I need help");
        assert_eq!(latest_user_turn(""), "");
    }

    #[test]
    fn latest_user_turn_picks_the_new_user_line_from_a_transcript() {
        let dump = "### Task:\nGenerate a concise title\n\n<chat_history>\nUSER: Add a unit test.\nASSISTANT: Which file?\nUSER: the parser\n</chat_history>";
        assert_eq!(request_kind(dump), "task");
        assert_eq!(latest_user_turn(dump), "the parser");
        assert_eq!(
            latest_user_turn(
                "<user_query>first</user_query>\n<user_query>newest turn</user_query>"
            ),
            "newest turn"
        );
        assert_eq!(
            latest_user_turn(
                "<|im_start|>user\nfirst<|im_end|>\n<|im_start|>assistant\nok<|im_end|>\n<|im_start|>user\nnewest turn"
            ),
            "newest turn"
        );
        assert_eq!(
            latest_user_turn(
                "<start_of_turn>user\nfirst<end_of_turn>\n<start_of_turn>model\nok<end_of_turn>\n<start_of_turn>user\nnewest turn"
            ),
            "newest turn"
        );
    }

    #[test]
    fn live_row_shows_newest_turn_and_keeps_task_kind() {
        let dump = "### Task:\nGenerate a concise title\n\n<chat_history>\nUSER: Add a unit test.\nASSISTANT: Which file?\nUSER: the parser\n</chat_history>";
        let feed = LiveFeed::new();
        let id = feed.begin(
            "switchyard",
            dump,
            false,
            RequestShape {
                kind: request_kind(dump).to_string(),
                opening: Some("Add a unit test.".to_string()),
                ..RequestShape::default()
            },
        );
        done(&feed, id);
        let snap = feed.snapshot();
        let row = &first_session(&snap).requests[0];
        assert_eq!(row.kind, "task");
        assert_eq!(row.prompt, "the parser");
    }

    #[test]
    fn opening_task_text_skips_side_task_messages() {
        let request = LlmRequest {
            messages: vec![
                Message::text(Role::System, "instructions"),
                Message::text(Role::User, "Add a unit test."),
                Message::text(Role::User, "### Task:\nGenerate a concise title"),
            ],
            ..LlmRequest::default()
        };
        assert_eq!(
            opening_task_text(&request).as_deref(),
            Some("Add a unit test.")
        );
        assert!(opening_task_text(&LlmRequest::default()).is_none());
    }
}
