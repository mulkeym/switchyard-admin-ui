// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Integration tests for the in-process `/admin` config UI.

use std::error::Error;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{Request as HttpRequest, StatusCode};
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router as UpstreamRouter};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use switchyard_server::build_switchyard_router;
use switchyard_server::config::{load_server_state, server_state_from_toml};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, Notify};
use tokio::task::JoinHandle;
use tower::ServiceExt;

type TestError = Box<dyn Error + Send + Sync>;
type TestResult<T = ()> = Result<T, TestError>;

const NEW_PASSWORD: &str = "correct-horse-battery";

fn noop_toml() -> String {
    r#"
schema_version = 1
[targets]
[routes.smoke]
id = "noop-route"
type = "noop"
"#
    .to_string()
}

fn passthrough_toml(base_url: &str, route_id: &str, model: &str) -> String {
    format!(
        r#"
schema_version = 1

[llm_clients.mock]
format = "openai_chat"
base_url = "{base_url}"

[targets.one]
id = "{model}"
llm_client = "mock"

[routes.main]
id = "{route_id}"
type = "passthrough"
target = "one"
"#
    )
}

fn classifier_toml(base_url: &str) -> String {
    format!(
        r#"
schema_version = 1

[llm_clients.mock]
format = "openai_chat"
base_url = "{base_url}"

[targets.classifier]
id = "model/classifier"
llm_client = "mock"

[targets.strong]
id = "model/strong"
llm_client = "mock"

[targets.weak]
id = "model/weak"
llm_client = "mock"

[routes.smart]
id = "smart"
type = "llm_classifier"
mode = "capability"
classifier_target = "classifier"
strong_target = "strong"
weak_target = "weak"
base_threshold = 0.5
"#
    )
}

struct Fixture {
    dir: tempfile::TempDir,
    config: std::path::PathBuf,
    users: std::path::PathBuf,
    app: Router,
}

impl Fixture {
    fn new(toml: &str) -> TestResult<Self> {
        let dir = tempfile::tempdir()?;
        let config = dir.path().join("routes.toml");
        let users = dir.path().join("admin-users.json");
        std::fs::write(&config, toml)?;
        let state = load_server_state(&config)?.with_admin(&config, &users, false)?;
        let app = build_switchyard_router(state);
        Ok(Self {
            dir,
            config,
            users,
            app,
        })
    }
}

struct Response {
    status: StatusCode,
    headers: axum::http::HeaderMap,
    bytes: Bytes,
}

impl Response {
    fn json(&self) -> TestResult<Value> {
        Ok(serde_json::from_slice(&self.bytes)?)
    }

    fn cookie(&self) -> Option<String> {
        let value = self.headers.get("set-cookie")?.to_str().ok()?;
        value.split(';').next().map(str::to_string)
    }
}

async fn send(
    app: &Router,
    method: &str,
    path: &str,
    body: Option<Value>,
    cookie: Option<&str>,
) -> TestResult<Response> {
    let mut builder = HttpRequest::builder().method(method).uri(path);
    if let Some(cookie) = cookie {
        builder = builder.header("cookie", cookie);
    }
    let request_body = if let Some(body) = body {
        builder = builder.header("content-type", "application/json");
        Body::from(serde_json::to_vec(&body)?)
    } else {
        Body::empty()
    };
    let response = app.clone().oneshot(builder.body(request_body)?).await?;
    Ok(Response {
        status: response.status(),
        headers: response.headers().clone(),
        bytes: response.into_body().collect().await?.to_bytes(),
    })
}

async fn login(app: &Router, username: &str, password: &str) -> TestResult<Response> {
    send(
        app,
        "POST",
        "/admin/api/login",
        Some(json!({ "username": username, "password": password })),
        None,
    )
    .await
}

async fn change_bootstrap_password(app: &Router, cookie: &str) -> TestResult<Response> {
    send(
        app,
        "POST",
        "/admin/api/password",
        Some(json!({ "current": "password123", "new": NEW_PASSWORD })),
        Some(cookie),
    )
    .await
}

async fn operator_cookie(app: &Router) -> TestResult<String> {
    let login = login(app, "admin", "password123").await?;
    assert_eq!(login.status, StatusCode::NO_CONTENT);
    let cookie = login.cookie().expect("session cookie");
    let changed = change_bootstrap_password(app, &cookie).await?;
    assert_eq!(
        changed.status,
        StatusCode::NO_CONTENT,
        "{}",
        changed.json().unwrap_or(json!({}))
    );
    Ok(cookie)
}

#[tokio::test]
async fn login_page_is_public_when_admin_is_enabled() -> TestResult {
    let fixture = Fixture::new(&noop_toml())?;
    let page = send(&fixture.app, "GET", "/admin/login", None, None).await?;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.json().is_err());
    let body = String::from_utf8(page.bytes.to_vec())?;
    assert!(body.contains("Sign in"));
    assert!(body.contains("/admin/dashboard"));
    Ok(())
}

#[tokio::test]
async fn dashboard_embeds_live_and_live_path_redirects() -> TestResult {
    let fixture = Fixture::new(&noop_toml())?;
    let cookie = operator_cookie(&fixture.app).await?;
    let page = send(&fixture.app, "GET", "/admin/dashboard", None, Some(&cookie)).await?;
    assert_eq!(page.status, StatusCode::OK);
    let body = String::from_utf8(page.bytes.to_vec())?;
    assert!(body.contains("id=\"sessions\""));
    assert!(body.contains("id=\"judge-view\""));
    assert!(body.contains("/admin/live.js"));
    assert!(!body.contains("href=\"/admin/live\""));
    let live = send(&fixture.app, "GET", "/admin/live", None, Some(&cookie)).await?;
    assert_eq!(live.status, StatusCode::SEE_OTHER);
    assert_eq!(
        live.headers
            .get("location")
            .and_then(|value| value.to_str().ok()),
        Some("/admin/dashboard")
    );
    Ok(())
}

#[tokio::test]
async fn admin_routes_are_absent_without_the_flag() -> TestResult {
    let dir = tempfile::tempdir()?;
    let config = dir.path().join("routes.toml");
    std::fs::write(&config, noop_toml())?;
    let app = build_switchyard_router(load_server_state(&config)?);
    let admin = send(&app, "GET", "/admin", None, None).await?;
    assert_eq!(admin.status, StatusCode::NOT_FOUND);
    let login = send(&app, "POST", "/admin/api/login", Some(json!({})), None).await?;
    assert_eq!(login.status, StatusCode::NOT_FOUND);
    let models = send(&app, "GET", "/v1/models", None, None).await?;
    assert_eq!(models.status, StatusCode::OK);
    Ok(())
}

#[tokio::test]
async fn first_listen_creates_bootstrap_users_file() -> TestResult {
    let fixture = Fixture::new(&noop_toml())?;
    assert!(fixture.users.exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&fixture.users)?.permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    let raw: Value = serde_json::from_str(&std::fs::read_to_string(&fixture.users)?)?;
    assert_eq!(raw["users"][0]["username"], "admin");
    assert_eq!(raw["users"][0]["must_change_password"], true);
    let _ = fixture.dir;
    Ok(())
}

#[tokio::test]
async fn bootstrap_session_cannot_read_config_until_password_changes() -> TestResult {
    let fixture = Fixture::new(&noop_toml())?;
    let login = login(&fixture.app, "admin", "password123").await?;
    assert_eq!(login.status, StatusCode::NO_CONTENT);
    let cookie = login.cookie().expect("cookie");
    let config = send(
        &fixture.app,
        "GET",
        "/admin/api/config",
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(config.status, StatusCode::FORBIDDEN);
    let changed = change_bootstrap_password(&fixture.app, &cookie).await?;
    assert_eq!(changed.status, StatusCode::NO_CONTENT);
    let config = send(
        &fixture.app,
        "GET",
        "/admin/api/config",
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(config.status, StatusCode::OK);
    assert!(
        config.json()?["toml"]
            .as_str()
            .unwrap_or("")
            .contains("noop-route")
    );
    Ok(())
}

#[tokio::test]
async fn apply_updates_models_and_rejects_invalid_toml() -> TestResult {
    let fixture = Fixture::new(&passthrough_toml(
        "http://127.0.0.1:9/v1",
        "route-a",
        "model/a",
    ))?;
    let cookie = operator_cookie(&fixture.app).await?;
    let before = send(&fixture.app, "GET", "/v1/models", None, None).await?;
    assert!(
        before.json()?["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["id"] == "route-a")
    );

    let next = passthrough_toml("http://127.0.0.1:9/v1", "route-b", "model/b");
    let applied = send(
        &fixture.app,
        "POST",
        "/admin/api/config/apply",
        Some(json!({ "toml": next })),
        Some(&cookie),
    )
    .await?;
    assert_eq!(
        applied.status,
        StatusCode::OK,
        "{}",
        applied.json().unwrap_or(json!({}))
    );
    let after = send(&fixture.app, "GET", "/v1/models", None, None).await?;
    let ids: Vec<_> = after.json()?["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["id"].as_str().unwrap_or("").to_string())
        .collect();
    assert_eq!(ids, vec!["route-b".to_string()]);
    assert!(std::fs::read_to_string(&fixture.config)?.contains("route-b"));

    let original = std::fs::read(&fixture.config)?;
    let invalid = send(
        &fixture.app,
        "POST",
        "/admin/api/config/apply",
        Some(json!({ "toml": "schema_version = 1\n[targets]\n" })),
        Some(&cookie),
    )
    .await?;
    assert_eq!(invalid.status, StatusCode::BAD_REQUEST);
    assert_eq!(std::fs::read(&fixture.config)?, original);
    let still = send(&fixture.app, "GET", "/v1/models", None, None).await?;
    assert_eq!(still.json()?["data"][0]["id"], "route-b");

    let missing_env = send(
        &fixture.app,
        "POST",
        "/admin/api/config/apply",
        Some(json!({
            "toml": passthrough_toml("http://127.0.0.1:9/v1", "route-c", "model/c")
                .replace("[llm_clients.mock]", "[llm_clients.mock]\napi_key_env = \"SWITCHYARD_ADMIN_TEST_MISSING_KEY\"")
        })),
        Some(&cookie),
    )
    .await?;
    assert_eq!(missing_env.status, StatusCode::BAD_REQUEST);
    assert_eq!(std::fs::read(&fixture.config)?, original);
    Ok(())
}

#[tokio::test]
async fn unauthenticated_apply_is_rejected() -> TestResult {
    let fixture = Fixture::new(&noop_toml())?;
    let response = send(
        &fixture.app,
        "POST",
        "/admin/api/config/apply",
        Some(json!({ "toml": noop_toml() })),
        None,
    )
    .await?;
    assert_eq!(response.status, StatusCode::UNAUTHORIZED);
    Ok(())
}

#[tokio::test]
async fn cannot_delete_last_user_or_self() -> TestResult {
    let fixture = Fixture::new(&noop_toml())?;
    let cookie = operator_cookie(&fixture.app).await?;
    let self_delete = send(
        &fixture.app,
        "DELETE",
        "/admin/api/users/admin",
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(self_delete.status, StatusCode::CONFLICT);
    send(
        &fixture.app,
        "POST",
        "/admin/api/users",
        Some(json!({ "username": "other", "password": NEW_PASSWORD })),
        Some(&cookie),
    )
    .await?;
    let last = send(
        &fixture.app,
        "DELETE",
        "/admin/api/users/other",
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(last.status, StatusCode::NO_CONTENT);
    let last_admin = send(
        &fixture.app,
        "DELETE",
        "/admin/api/users/admin",
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(last_admin.status, StatusCode::CONFLICT);
    Ok(())
}

#[tokio::test]
async fn classifier_round_trip_still_loads() -> TestResult {
    let fixture = Fixture::new(&classifier_toml("http://127.0.0.1:9/v1"))?;
    let cookie = operator_cookie(&fixture.app).await?;
    let cfg = send(
        &fixture.app,
        "GET",
        "/admin/api/config",
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(cfg.status, StatusCode::OK);
    let toml = cfg.json()?["toml"].as_str().unwrap().to_string();
    let applied = send(
        &fixture.app,
        "POST",
        "/admin/api/config/apply",
        Some(json!({ "toml": toml })),
        Some(&cookie),
    )
    .await?;
    assert_eq!(
        applied.status,
        StatusCode::OK,
        "{}",
        applied.json().unwrap_or(json!({}))
    );
    server_state_from_toml(&std::fs::read_to_string(&fixture.config)?)?;
    load_server_state(&fixture.config)?;
    Ok(())
}

struct GatedUpstream {
    base_url: String,
    started: Arc<Notify>,
    release: Arc<Notify>,
    models: Arc<Mutex<Vec<String>>>,
    task: JoinHandle<()>,
}

impl GatedUpstream {
    async fn start() -> TestResult<Self> {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let models = Arc::new(Mutex::new(Vec::new()));
        let app = UpstreamRouter::new()
            .route("/v1/chat/completions", post(gated_chat))
            .with_state(GateState {
                started: Arc::clone(&started),
                release: Arc::clone(&release),
                models: Arc::clone(&models),
            });
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Ok(Self {
            base_url: format!("http://{addr}/v1"),
            started,
            release,
            models,
            task,
        })
    }
}

impl Drop for GatedUpstream {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Clone)]
struct GateState {
    started: Arc<Notify>,
    release: Arc<Notify>,
    models: Arc<Mutex<Vec<String>>>,
}

async fn gated_chat(State(state): State<GateState>, Json(body): Json<Value>) -> impl IntoResponse {
    let model = body["model"].as_str().unwrap_or("").to_string();
    state.models.lock().await.push(model.clone());
    state.started.notify_one();
    state.release.notified().await;
    Json(json!({
        "id": "chatcmpl-gate",
        "object": "chat.completion",
        "model": model,
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": "ok"},
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
    }))
}

#[tokio::test]
async fn in_flight_request_finishes_on_old_route_after_apply() -> TestResult {
    let upstream = GatedUpstream::start().await?;
    let fixture = Fixture::new(&passthrough_toml(&upstream.base_url, "route-a", "model/a"))?;
    let cookie = operator_cookie(&fixture.app).await?;

    let app = fixture.app.clone();
    let inflight = tokio::spawn(async move {
        send(
            &app,
            "POST",
            "/v1/chat/completions",
            Some(json!({
                "model": "route-a",
                "messages": [{"role": "user", "content": "hi"}]
            })),
            None,
        )
        .await
    });

    tokio::time::timeout(Duration::from_secs(2), upstream.started.notified())
        .await
        .map_err(|_| "upstream did not see the in-flight request")?;

    let applied = send(
        &fixture.app,
        "POST",
        "/admin/api/config/apply",
        Some(json!({ "toml": passthrough_toml(&upstream.base_url, "route-b", "model/b") })),
        Some(&cookie),
    )
    .await?;
    assert_eq!(
        applied.status,
        StatusCode::OK,
        "{}",
        applied.json().unwrap_or(json!({}))
    );

    upstream.release.notify_waiters();
    let first = inflight.await??;
    assert_eq!(first.status, StatusCode::OK);

    let app = fixture.app.clone();
    let second = tokio::spawn(async move {
        send(
            &app,
            "POST",
            "/v1/chat/completions",
            Some(json!({
                "model": "route-b",
                "messages": [{"role": "user", "content": "hi"}]
            })),
            None,
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(2), upstream.started.notified())
        .await
        .map_err(|_| "upstream did not see the post-apply request")?;
    upstream.release.notify_waiters();
    let second = second.await??;
    assert_eq!(
        second.status,
        StatusCode::OK,
        "{}",
        second.json().unwrap_or(json!({}))
    );

    let seen = upstream.models.lock().await.clone();
    assert_eq!(seen.first().map(String::as_str), Some("model/a"));
    assert_eq!(seen.last().map(String::as_str), Some("model/b"));
    Ok(())
}

struct ClassifierUpstream {
    base_url: String,
    task: JoinHandle<()>,
}

impl ClassifierUpstream {
    async fn start() -> TestResult<Self> {
        let app = UpstreamRouter::new().route("/v1/chat/completions", post(classifier_chat));
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Ok(Self {
            base_url: format!("http://{addr}/v1"),
            task,
        })
    }
}

impl Drop for ClassifierUpstream {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn classifier_chat(Json(body): Json<Value>) -> impl IntoResponse {
    let model = body["model"].as_str().unwrap_or("").to_string();
    let content = if model == "model/classifier" {
        r#"{"crux":"bounded task","primary_rule":"SUP-1","capability_boundary":"supported","p_solve":0.9}"#
    } else {
        "ok"
    };
    Json(json!({
        "id": "chatcmpl-judge",
        "object": "chat.completion",
        "model": model,
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": content},
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12}
    }))
}

#[tokio::test]
async fn dashboard_lists_judge_calls_with_the_invoking_route() -> TestResult {
    let upstream = ClassifierUpstream::start().await?;
    let fixture = Fixture::new(&classifier_toml(&upstream.base_url))?;
    let cookie = operator_cookie(&fixture.app).await?;
    let chat = send(
        &fixture.app,
        "POST",
        "/v1/chat/completions",
        Some(json!({
            "model": "smart",
            "messages": [{"role": "user", "content": "summarize this ticket"}]
        })),
        None,
    )
    .await?;
    assert_eq!(
        chat.status,
        StatusCode::OK,
        "{}",
        chat.json().unwrap_or(json!({}))
    );

    let dashboard = send(
        &fixture.app,
        "GET",
        "/admin/api/dashboard",
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(dashboard.status, StatusCode::OK);
    let body = dashboard.json()?;
    assert_eq!(body["stats"]["classifier"]["total_requests"], 1);
    assert_eq!(body["stats"]["classifier"]["routes"]["smart"]["calls"], 1);
    let judges = body["live"]["judges"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(judges.len(), 1);
    assert_eq!(judges[0]["route"], "smart");
    assert_eq!(judges[0]["judge_model"], "model/classifier");
    assert_eq!(judges[0]["success"], true);
    assert!(
        judges[0]["prompt"]
            .as_str()
            .unwrap_or("")
            .contains("summarize this ticket")
    );
    assert!(
        judges[0]["response"]
            .as_str()
            .unwrap_or("")
            .contains("p_solve")
    );
    assert_eq!(judges[0]["selected_model"], "model/weak");
    Ok(())
}
