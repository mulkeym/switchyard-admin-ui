// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! In-process `/admin` UI and JSON APIs for editing the deployment TOML.

mod sessions;
mod users;

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::extract::{Path as PathParam, State};
use axum::http::header::{CONTENT_TYPE, COOKIE, HOST, LOCATION, ORIGIN, SET_COOKIE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use parking_lot::Mutex;
use rust_embed::RustEmbed;
use serde::Deserialize;
use serde_json::json;

use crate::config::server_state_from_toml;
use crate::{ServerError, ServerResult, ServerState};

use self::sessions::{COOKIE_NAME, SESSION_TTL, Session, SessionMap};
use self::users::{UserStore, validate_new_password};

#[derive(RustEmbed)]
#[folder = "assets/admin/"]
struct AdminAssets;

/// Live admin bookkeeping attached to [`ServerState`].
#[derive(Clone)]
pub(crate) struct AdminRuntime {
    config_path: PathBuf,
    users: Arc<Mutex<UserStore>>,
    sessions: Arc<Mutex<SessionMap>>,
    apply_lock: Arc<Mutex<()>>,
    secure_cookie: bool,
}

impl AdminRuntime {
    pub(crate) fn bootstrap(
        config_path: PathBuf,
        users_path: PathBuf,
        secure_cookie: bool,
    ) -> ServerResult<Self> {
        Ok(Self {
            config_path,
            users: Arc::new(Mutex::new(UserStore::load_or_bootstrap(users_path)?)),
            sessions: Arc::new(Mutex::new(SessionMap::default())),
            apply_lock: Arc::new(Mutex::new(())),
            secure_cookie,
        })
    }
}

/// Default users file: `admin-users.json` beside `--config`.
pub fn default_admin_users_path(config: &Path) -> PathBuf {
    match config.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.join("admin-users.json"),
        _ => PathBuf::from("admin-users.json"),
    }
}

pub(crate) fn router() -> Router<ServerState> {
    Router::new()
        .route("/admin/api/login", post(login))
        .route("/admin/api/logout", post(logout))
        .route("/admin/api/session", get(session_info))
        .route("/admin/api/config", get(get_config))
        .route("/admin/api/config/validate", post(validate_config))
        .route("/admin/api/config/apply", post(apply_config))
        .route("/admin/api/users", get(list_users).post(create_user))
        .route(
            "/admin/api/users/{username}",
            axum::routing::delete(delete_user),
        )
        .route("/admin/api/password", post(change_password))
        .route("/admin/api/dashboard", get(get_dashboard))
        .route("/admin/api/live", get(get_live))
        .route("/admin/api/live/reset", post(reset_live))
        .route(
            "/admin/login",
            get(|| async { static_page("login.html", false) }),
        )
        .route("/admin", get(index_page))
        .route("/admin/", get(index_page))
        .route("/admin/users", get(users_page))
        .route("/admin/dashboard", get(dashboard_page))
        .route("/admin/live", get(live_page))
        .route("/admin/{*path}", get(static_asset))
}

#[derive(Deserialize)]
struct LoginBody {
    username: String,
    password: String,
}

#[derive(Deserialize)]
struct TomlBody {
    toml: String,
}

#[derive(Deserialize)]
struct CreateUserBody {
    username: String,
    password: String,
}

#[derive(Deserialize)]
struct PasswordBody {
    current: String,
    new: String,
}

async fn login(State(state): State<ServerState>, Json(body): Json<LoginBody>) -> Response {
    let Some(admin) = state.admin() else {
        return not_configured();
    };
    if admin.sessions.lock().is_rate_limited(&body.username) {
        return json_error(StatusCode::TOO_MANY_REQUESTS, "too many login attempts");
    }
    let users = admin.users.lock();
    let Some(user) = users.authenticate(&body.username, &body.password) else {
        drop(users);
        let limited = admin.sessions.lock().register_failure(&body.username);
        if limited {
            return json_error(StatusCode::TOO_MANY_REQUESTS, "too many login attempts");
        }
        return json_error(StatusCode::UNAUTHORIZED, "invalid credentials");
    };
    let must_change = user.must_change_password;
    let username = user.username.clone();
    drop(users);
    let token = admin.sessions.lock().insert(username, must_change);
    cookie_response(
        StatusCode::NO_CONTENT,
        &set_cookie(&token, admin.secure_cookie, false),
    )
}

async fn logout(State(state): State<ServerState>, headers: HeaderMap) -> Response {
    let Some(admin) = state.admin() else {
        return not_configured();
    };
    if let Some(token) = session_token(&headers) {
        admin.sessions.lock().remove(&token);
    }
    cookie_response(
        StatusCode::NO_CONTENT,
        &set_cookie("", admin.secure_cookie, true),
    )
}

async fn session_info(State(state): State<ServerState>, headers: HeaderMap) -> Response {
    match require_session(&state, &headers, false) {
        Ok(session) => Json(json!({
            "username": session.username,
            "must_change_password": session.must_change_password,
        }))
        .into_response(),
        Err(response) => response,
    }
}

async fn get_config(State(state): State<ServerState>, headers: HeaderMap) -> Response {
    if let Err(response) = require_session(&state, &headers, true) {
        return response;
    }
    let Some(admin) = state.admin() else {
        return not_configured();
    };
    match fs::read_to_string(&admin.config_path) {
        Ok(toml) => Json(json!({
            "path": admin.config_path,
            "toml": toml,
        }))
        .into_response(),
        Err(error) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed to read {}: {error}", admin.config_path.display()),
        ),
    }
}

async fn validate_config(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Json(body): Json<TomlBody>,
) -> Response {
    if let Err(response) = require_session(&state, &headers, true) {
        return response;
    }
    let Some(admin) = state.admin() else {
        return not_configured();
    };
    match build_routes(&body.toml, &admin.config_path) {
        Ok(route_ids) => Json(json!({ "ok": true, "route_ids": route_ids })).into_response(),
        Err(error) => json_error(StatusCode::BAD_REQUEST, error),
    }
}

async fn apply_config(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Json(body): Json<TomlBody>,
) -> Response {
    if let Err(response) = require_origin(&headers, state.admin()) {
        return response;
    }
    if let Err(response) = require_session(&state, &headers, true) {
        return response;
    }
    let Some(admin) = state.admin() else {
        return not_configured();
    };
    let _guard = admin.apply_lock.lock();
    let built = match server_state_from_toml(&body.toml) {
        Ok(built) => built,
        Err(error) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                format!(
                    "invalid server config {}: {error}",
                    admin.config_path.display()
                ),
            );
        }
    };
    let route_ids = built.models().collect::<Vec<_>>();
    let new_routes = built.snapshot_routes();
    if let Err(error) = atomic_replace(&admin.config_path, &body.toml) {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string());
    }
    state.replace_routes(new_routes);
    Json(json!({
        "path": admin.config_path,
        "route_ids": route_ids,
    }))
    .into_response()
}

async fn list_users(State(state): State<ServerState>, headers: HeaderMap) -> Response {
    if let Err(response) = require_session(&state, &headers, true) {
        return response;
    }
    let Some(admin) = state.admin() else {
        return not_configured();
    };
    let users = admin
        .users
        .lock()
        .list()
        .map(|user| json!({ "username": user.username, "auth_source": user.auth_source }))
        .collect::<Vec<_>>();
    Json(json!({ "users": users })).into_response()
}

async fn create_user(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Json(body): Json<CreateUserBody>,
) -> Response {
    if let Err(response) = require_origin(&headers, state.admin()) {
        return response;
    }
    if let Err(response) = require_session(&state, &headers, true) {
        return response;
    }
    let Some(admin) = state.admin() else {
        return not_configured();
    };
    match admin.users.lock().create(body.username, &body.password) {
        Ok(()) => StatusCode::CREATED.into_response(),
        Err(error) if error.to_string().contains("already exists") => {
            json_error(StatusCode::CONFLICT, error.to_string())
        }
        Err(error) => json_error(StatusCode::BAD_REQUEST, error.to_string()),
    }
}

async fn delete_user(
    State(state): State<ServerState>,
    headers: HeaderMap,
    PathParam(username): PathParam<String>,
) -> Response {
    if let Err(response) = require_origin(&headers, state.admin()) {
        return response;
    }
    let session = match require_session(&state, &headers, true) {
        Ok(session) => session,
        Err(response) => return response,
    };
    let Some(admin) = state.admin() else {
        return not_configured();
    };
    match admin.users.lock().delete(&username, &session.username) {
        Ok(()) => {
            admin.sessions.lock().drop_user(&username);
            StatusCode::NO_CONTENT.into_response()
        }
        Err(error) if error.to_string().contains("not found") => {
            json_error(StatusCode::NOT_FOUND, error.to_string())
        }
        Err(error) => json_error(StatusCode::CONFLICT, error.to_string()),
    }
}

async fn change_password(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Json(body): Json<PasswordBody>,
) -> Response {
    if let Err(response) = require_origin(&headers, state.admin()) {
        return response;
    }
    let session = match require_session(&state, &headers, false) {
        Ok(session) => session,
        Err(response) => return response,
    };
    if let Err(error) = validate_new_password(&body.new) {
        return json_error(StatusCode::BAD_REQUEST, error.to_string());
    }
    let Some(admin) = state.admin() else {
        return not_configured();
    };
    match admin
        .users
        .lock()
        .set_password(&session.username, &body.current, &body.new)
    {
        Ok(()) => {
            admin
                .sessions
                .lock()
                .set_must_change(&session.username, false);
            StatusCode::NO_CONTENT.into_response()
        }
        Err(error) if error.to_string() == "invalid credentials" => {
            json_error(StatusCode::UNAUTHORIZED, error.to_string())
        }
        Err(error) => json_error(StatusCode::BAD_REQUEST, error.to_string()),
    }
}

async fn index_page(State(state): State<ServerState>, headers: HeaderMap) -> Response {
    gated_page(&state, &headers, "index.html")
}

async fn get_dashboard(State(state): State<ServerState>, headers: HeaderMap) -> Response {
    if let Err(response) = require_session(&state, &headers, true) {
        return response;
    }
    let stats = state.stats_snapshot();
    let live = state.live().snapshot();
    let uptime_secs = state.uptime().as_secs_f64().max(1.0);
    let hours = uptime_secs / 3600.0;
    let error_rate = if stats.total_requests == 0 {
        0.0
    } else {
        stats.total_errors as f64 / stats.total_requests as f64
    };
    let health = if stats.total_errors > 0 && error_rate >= 0.25 {
        "error"
    } else if stats.total_errors > 0 || stats.classifier.total_errors > 0 {
        "degraded"
    } else {
        "ok"
    };
    let tokens_per_hour = stats.total_tokens.total as f64 / hours;
    let requests_per_hour = stats.total_requests as f64 / hours;
    Json(json!({
        "uptime_secs": uptime_secs.round() as u64,
        "health": {
            "status": health,
            "error_rate": error_rate,
            "active_requests": live.active.len(),
        },
        "forecast": {
            "tokens_per_hour": tokens_per_hour,
            "requests_per_hour": requests_per_hour,
            "tokens_next_24h": tokens_per_hour * 24.0,
            "tokens_next_30d": tokens_per_hour * 24.0 * 30.0,
            "sample_hours": hours,
        },
        "stats": stats,
        "live": live,
    }))
    .into_response()
}

async fn reset_live(State(state): State<ServerState>, headers: HeaderMap) -> Response {
    if let Err(response) = require_origin(&headers, state.admin()) {
        return response;
    }
    if let Err(response) = require_session(&state, &headers, true) {
        return response;
    }
    state.live().clear();
    state.reset_stats();
    StatusCode::NO_CONTENT.into_response()
}

async fn get_live(State(state): State<ServerState>, headers: HeaderMap) -> Response {
    if let Err(response) = require_session(&state, &headers, true) {
        return response;
    }
    Json(state.live().snapshot()).into_response()
}

async fn dashboard_page(State(state): State<ServerState>, headers: HeaderMap) -> Response {
    gated_page(&state, &headers, "dashboard.html")
}

async fn live_page(State(state): State<ServerState>, headers: HeaderMap) -> Response {
    gated_page(&state, &headers, "live.html")
}

async fn users_page(State(state): State<ServerState>, headers: HeaderMap) -> Response {
    if let Err(response) = require_session(&state, &headers, true) {
        if response.status() == StatusCode::UNAUTHORIZED {
            return redirect_login();
        }
        return response;
    }
    static_page("users.html", false)
}

async fn static_asset(PathParam(path): PathParam<String>) -> Response {
    if path.ends_with(".html") {
        return StatusCode::NOT_FOUND.into_response();
    }
    static_page(&path, true)
}

fn gated_page(state: &ServerState, headers: &HeaderMap, name: &str) -> Response {
    match require_session(state, headers, false) {
        Ok(_) => static_page(name, false),
        Err(_) => redirect_login(),
    }
}

fn asset_mime(name: &str) -> &'static str {
    if name.ends_with(".css") {
        "text/css; charset=utf-8"
    } else if name.ends_with(".js") {
        "text/javascript; charset=utf-8"
    } else if name.ends_with(".html") {
        "text/html; charset=utf-8"
    } else {
        "application/octet-stream"
    }
}

fn static_page(name: &str, _not_found_if_missing: bool) -> Response {
    match AdminAssets::get(name) {
        Some(file) => {
            let mime = asset_mime(name);
            (
                [(CONTENT_TYPE, HeaderValue::from_static(mime))],
                file.data.into_owned(),
            )
                .into_response()
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

#[allow(clippy::result_large_err)]
fn require_session(
    state: &ServerState,
    headers: &HeaderMap,
    password_changed: bool,
) -> Result<Session, Response> {
    let Some(admin) = state.admin() else {
        return Err(not_configured());
    };
    let Some(token) = session_token(headers) else {
        return Err(json_error(StatusCode::UNAUTHORIZED, "not authenticated"));
    };
    let mut sessions = admin.sessions.lock();
    let Some(session) = sessions.get_mut(&token) else {
        return Err(json_error(StatusCode::UNAUTHORIZED, "not authenticated"));
    };
    if password_changed && session.must_change_password {
        return Err(json_error(
            StatusCode::FORBIDDEN,
            "password change required",
        ));
    }
    Ok(session.clone())
}

#[allow(clippy::result_large_err)]
fn require_origin(headers: &HeaderMap, admin: Option<&AdminRuntime>) -> Result<(), Response> {
    let Some(origin) = headers.get(ORIGIN).and_then(|value| value.to_str().ok()) else {
        return Ok(());
    };
    let Some(host) = headers.get(HOST).and_then(|value| value.to_str().ok()) else {
        return Err(json_error(StatusCode::FORBIDDEN, "invalid origin"));
    };
    let secure = admin.is_some_and(|admin| admin.secure_cookie);
    let expected = if secure {
        format!("https://{host}")
    } else {
        format!("http://{host}")
    };
    if origin == expected {
        Ok(())
    } else {
        Err(json_error(StatusCode::FORBIDDEN, "invalid origin"))
    }
}

fn session_token(headers: &HeaderMap) -> Option<String> {
    let cookie = headers.get(COOKIE)?.to_str().ok()?;
    cookie.split(';').find_map(|part| {
        let part = part.trim();
        part.strip_prefix(&format!("{COOKIE_NAME}="))
            .map(str::to_string)
    })
}

fn set_cookie(token: &str, secure: bool, clear: bool) -> String {
    let mut cookie = if clear {
        format!("{COOKIE_NAME}=; Path=/admin; HttpOnly; SameSite=Lax; Max-Age=0")
    } else {
        format!(
            "{COOKIE_NAME}={token}; Path=/admin; HttpOnly; SameSite=Lax; Max-Age={}",
            SESSION_TTL.as_secs()
        )
    };
    if secure {
        cookie.push_str("; Secure");
    }
    cookie
}

fn cookie_response(status: StatusCode, cookie: &str) -> Response {
    let mut response = status.into_response();
    if let Ok(value) = HeaderValue::from_str(cookie) {
        response.headers_mut().insert(SET_COOKIE, value);
    }
    response
}

fn redirect_login() -> Response {
    let mut response = StatusCode::SEE_OTHER.into_response();
    response
        .headers_mut()
        .insert(LOCATION, HeaderValue::from_static("/admin/login"));
    response
}

fn json_error(status: StatusCode, error: impl Into<String>) -> Response {
    let mut response = Json(json!({ "error": error.into() })).into_response();
    *response.status_mut() = status;
    response
}

fn not_configured() -> Response {
    json_error(StatusCode::NOT_FOUND, "admin is not enabled")
}

fn build_routes(toml: &str, path: &Path) -> Result<Vec<String>, String> {
    server_state_from_toml(toml)
        .map(|state| state.models().collect())
        .map_err(|error| format!("invalid server config {}: {error}", path.display()))
}

fn atomic_replace(path: &Path, contents: &str) -> ServerResult<()> {
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let previous = fs::read(path).ok();
    write_file(&tmp, contents.as_bytes()).map_err(|error| {
        let _ = fs::remove_file(&tmp);
        ServerError::new(format!("failed to write {}: {error}", tmp.display()))
    })?;
    fs::rename(&tmp, path).map_err(|error| {
        let _ = fs::remove_file(&tmp);
        ServerError::new(format!("failed to replace {}: {error}", path.display()))
    })?;
    if let Some(previous) = previous {
        let bak = {
            let mut bak = path.as_os_str().to_os_string();
            bak.push(".bak");
            PathBuf::from(bak)
        };
        if let Err(error) = fs::write(&bak, previous) {
            tracing::warn!(path = %bak.display(), %error, "failed to write config backup");
        }
    }
    Ok(())
}

fn write_file(path: &Path, body: &[u8]) -> std::io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)?;
    file.write_all(body)?;
    file.sync_all()
}
