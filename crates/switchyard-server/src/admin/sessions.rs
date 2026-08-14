// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! In-memory admin sessions and per-username login rate limits.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use rand::RngExt;

pub(crate) const COOKIE_NAME: &str = "switchyard_admin_session";
pub(crate) const SESSION_TTL: Duration = Duration::from_secs(12 * 60 * 60);
const MAX_FAILED_LOGINS: u32 = 5;
const LOGIN_WINDOW: Duration = Duration::from_secs(60);

#[derive(Clone, Debug)]
pub(crate) struct Session {
    pub username: String,
    pub expires_at: Instant,
    pub must_change_password: bool,
}

#[derive(Default)]
pub(crate) struct SessionMap {
    sessions: HashMap<String, Session>,
    failures: HashMap<String, LoginWindow>,
}

struct LoginWindow {
    started: Instant,
    count: u32,
}

impl SessionMap {
    pub(crate) fn insert(&mut self, username: String, must_change_password: bool) -> String {
        self.purge_expired();
        self.failures.remove(&username);
        let token = random_token();
        self.sessions.insert(
            token.clone(),
            Session {
                username,
                expires_at: Instant::now() + SESSION_TTL,
                must_change_password,
            },
        );
        token
    }

    pub(crate) fn get_mut(&mut self, token: &str) -> Option<&mut Session> {
        self.purge_expired();
        let session = self.sessions.get_mut(token)?;
        if session.expires_at <= Instant::now() {
            self.sessions.remove(token);
            return None;
        }
        session.expires_at = Instant::now() + SESSION_TTL;
        self.sessions.get_mut(token)
    }

    pub(crate) fn remove(&mut self, token: &str) {
        self.sessions.remove(token);
    }

    pub(crate) fn set_must_change(&mut self, username: &str, must_change_password: bool) {
        for session in self.sessions.values_mut() {
            if session.username == username {
                session.must_change_password = must_change_password;
            }
        }
    }

    pub(crate) fn drop_user(&mut self, username: &str) {
        self.sessions
            .retain(|_, session| session.username != username);
    }

    pub(crate) fn register_failure(&mut self, username: &str) -> bool {
        let now = Instant::now();
        let window = self
            .failures
            .entry(username.to_string())
            .or_insert(LoginWindow {
                started: now,
                count: 0,
            });
        if now.duration_since(window.started) >= LOGIN_WINDOW {
            window.started = now;
            window.count = 0;
        }
        window.count = window.count.saturating_add(1);
        window.count > MAX_FAILED_LOGINS
    }

    pub(crate) fn is_rate_limited(&self, username: &str) -> bool {
        self.failures.get(username).is_some_and(|window| {
            Instant::now().duration_since(window.started) < LOGIN_WINDOW
                && window.count >= MAX_FAILED_LOGINS
        })
    }

    fn purge_expired(&mut self) {
        let now = Instant::now();
        self.sessions.retain(|_, session| session.expires_at > now);
    }
}

fn random_token() -> String {
    let bytes: [u8; 32] = rand::rng().random();
    bytes
        .iter()
        .fold(String::with_capacity(64), |mut out, byte| {
            use std::fmt::Write;
            let _ = write!(out, "{byte:02x}");
            out
        })
}
