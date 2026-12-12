//! Test-only Noite `/v2` stub that answers the hosted create path end to
//! end: grant minting, project create/labels, plan-limit reconciliation, the
//! seed commit + promote, and the production deploy join.
//!
//! It exists so `create_app` can be exercised without a live Noite (the
//! `noite_mcp_stage_ship_round_trip` test stays the live contract check).
//! The state records what the create path did: how many projects it created,
//! whether it committed, and which projects it deleted.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{delete, get, patch, post};
use axum::{Json, Router};
use serde_json::{json, Value};

/// The seed sha every stub commit and promote names: 40 hex digits, the only
/// shape the hosted path hands back to the agent.
pub(crate) const SEED_SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

/// What the create path did against the stub.
#[derive(Default)]
pub(crate) struct StubState {
    projects_created: AtomicUsize,
    commits: AtomicUsize,
    deleted: tokio::sync::Mutex<Vec<String>>,
    fail_commits: AtomicBool,
    fail_observe: AtomicBool,
    observe_queries: tokio::sync::Mutex<Vec<String>>,
    pause_next_project: AtomicBool,
    project_reached: tokio::sync::Notify,
    project_release: tokio::sync::Notify,
    /// `(project id, authorization, body)` per look-token mint, in order.
    look_mints: tokio::sync::Mutex<Vec<(String, String, String)>>,
}

impl StubState {
    /// How many projects the create path asked Noite to create.
    pub(crate) fn projects_created(&self) -> usize {
        self.projects_created.load(Ordering::SeqCst)
    }

    /// How many commits it landed (the seed is exactly one).
    pub(crate) fn commits(&self) -> usize {
        self.commits.load(Ordering::SeqCst)
    }

    /// Project ids it deleted, in order.
    pub(crate) async fn deleted(&self) -> Vec<String> {
        self.deleted.lock().await.clone()
    }

    /// Every look-token mint the stub served, in order.
    pub(crate) async fn look_mints(&self) -> Vec<(String, String, String)> {
        self.look_mints.lock().await.clone()
    }

    /// Make the next commit fail, so the create's seed-failure cleanup runs.
    pub(crate) fn fail_commits(&self) {
        self.fail_commits.store(true, Ordering::SeqCst);
    }

    /// Make the hosted log/metrics reads fail with a 500.
    pub(crate) fn fail_observe(&self) {
        self.fail_observe.store(true, Ordering::SeqCst);
    }

    /// Every `logs/entries` + `metrics/summary` raw query string, in order.
    pub(crate) async fn observe_queries(&self) -> Vec<String> {
        self.observe_queries.lock().await.clone()
    }

    /// Let commits succeed again (a retry after a failed create).
    pub(crate) fn allow_commits(&self) {
        self.fail_commits.store(false, Ordering::SeqCst);
    }

    /// Hold the next project create inside its handler, so a test can admit
    /// a lifecycle operation while the create is provisioning and its seed
    /// lease is held.
    pub(crate) fn pause_next_project(&self) {
        self.pause_next_project.store(true, Ordering::SeqCst);
    }

    /// Resolve once the paused project create is in its handler.
    pub(crate) async fn wait_project_paused(&self) {
        self.project_reached.notified().await;
    }

    /// Let the paused project create answer.
    pub(crate) fn release_project(&self) {
        self.project_release.notify_one();
    }
}

/// A running stub: its base URL and recorded state.
pub(crate) struct NoiteStub {
    pub(crate) base: String,
    pub(crate) state: Arc<StubState>,
}

/// Spawn the stub on a loopback port and return its base URL.
pub(crate) async fn spawn() -> NoiteStub {
    let state = Arc::new(StubState::default());
    let app = Router::new()
        .route("/v2/grants", post(grant))
        .route("/v2/projects", post(create_project))
        .route("/v2/projects/{id}/look-tokens", post(mint_look_token))
        .route(
            "/v2/projects/{id}",
            patch(patch_project).delete(delete_project),
        )
        .route("/v2/projects/{id}/labels", patch(patch_project))
        .route(
            "/v2/projects/{id}/limits",
            get(get_limits).put(patch_project),
        )
        .route("/v2/projects/{id}/tree", get(tree))
        .route("/v2/projects/{id}/commits", post(commit))
        .route("/v2/projects/{id}/promote", post(promote))
        .route("/v2/projects/{id}/drafts/{draft}", delete(delete_draft))
        .route(
            "/v2/projects/{id}/deployments",
            get(list_deployments).post(trigger_deploy),
        )
        .route("/v2/projects/{id}/targets", get(not_found))
        .route("/v2/projects/{id}/env", get(empty_list))
        .route("/v2/projects/{id}/logs/entries", get(log_entries))
        .route("/v2/projects/{id}/metrics/summary", get(metrics_summary))
        .fallback(not_found)
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind the noite stub");
    let addr = listener.local_addr().expect("stub addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    NoiteStub {
        base: format!("http://{addr}"),
        state,
    }
}

async fn grant() -> impl IntoResponse {
    Json(json!({
        "bearer": "stub-bearer",
        "grantId": "g-1",
        "expiresAt": "2030-01-01T00:00:00Z"
    }))
}

/// One one-time look token, presented by the browser as `X-Noite-Look`.
async fn mint_look_token(
    State(state): State<Arc<StubState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    headers: axum::http::HeaderMap,
    body: String,
) -> impl IntoResponse {
    let auth = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    state.look_mints.lock().await.push((id.clone(), auth, body));
    Json(json!({
        "projectId": id,
        "token": "stub-look-token",
        "expiresAt": "2030-01-01T00:00:00Z"
    }))
}

async fn create_project(State(state): State<Arc<StubState>>) -> impl IntoResponse {
    if state.pause_next_project.swap(false, Ordering::SeqCst) {
        state.project_reached.notify_one();
        state.project_release.notified().await;
    }
    state.projects_created.fetch_add(1, Ordering::SeqCst);
    // Every stub project is `h-1`: one create per test, so the id only has
    // to be stable across the seed and the deploy join.
    Json(json!({"id": "h-1", "slug": "hosted", "labels": {}}))
}

async fn patch_project() -> impl IntoResponse {
    Json(json!({}))
}

async fn get_limits() -> impl IntoResponse {
    // Exactly the Free / unlisted / keep-warm-off reconcile, so
    // `apply_plan_limits` skips its PUT and the create writes nothing.
    Json(json!({
        "monthlyCap": 100000,
        "logRetentionDays": 1,
        "backupsKeep": 3,
        "sleepAfterS": 900,
        "indexPolicy": "noindex"
    }))
}

/// An unborn repository: `materialize` reads this as an empty base, so the
/// seed lands as the project's root commit.
async fn tree() -> impl IntoResponse {
    (
        StatusCode::NOT_FOUND,
        Json(json!({"code": "not_found", "message": "stub: unborn"})),
    )
}

async fn commit(State(state): State<Arc<StubState>>) -> impl IntoResponse {
    if state.fail_commits.load(Ordering::SeqCst) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"code": "internal", "message": "stub: commit failed"})),
        );
    }
    state.commits.fetch_add(1, Ordering::SeqCst);
    (StatusCode::CREATED, Json(json!({"sha": SEED_SHA})))
}

async fn promote() -> impl IntoResponse {
    Json(json!({"sha": SEED_SHA}))
}

async fn delete_draft() -> impl IntoResponse {
    StatusCode::NO_CONTENT
}

async fn list_deployments() -> impl IntoResponse {
    Json(json!({"deployments": []}))
}

async fn trigger_deploy(Json(body): Json<Value>) -> impl IntoResponse {
    let sha = body
        .get("sha")
        .and_then(Value::as_str)
        .unwrap_or(SEED_SHA)
        .to_string();
    Json(json!({
        "id": "d-1",
        "sha": sha,
        "status": "queued",
        "sourceRef": "production"
    }))
}

async fn delete_project(
    State(state): State<Arc<StubState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> impl IntoResponse {
    state.deleted.lock().await.push(id);
    StatusCode::NO_CONTENT
}

async fn empty_list() -> impl IntoResponse {
    Json(json!([]))
}

/// The canned journal behind `logs/entries`: three lines whose seq/ts the
/// hosted-read tests pin (seconds on the Outer side, `tsUs` here).
const STUB_LOG_ENTRIES: [(i64, &str, &str); 3] = [
    (11, "stdout", "hello hosted"),
    (12, "stderr", "ERROR hosted boom"),
    (13, "stdout", "hosted tail"),
];

async fn log_entries(
    State(state): State<Arc<StubState>>,
    axum::extract::Query(query): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> impl IntoResponse {
    state
        .observe_queries
        .lock()
        .await
        .push(format!("logs/entries?{query:?}"));
    if state.fail_observe.load(Ordering::SeqCst) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"code": "internal", "message": "stub: observe failed"})),
        )
            .into_response();
    }
    let limit: usize = query
        .get("limit")
        .and_then(|v| v.parse().ok())
        .unwrap_or(100);
    let since: Option<i64> = query.get("sinceSeq").and_then(|v| v.parse().ok());
    let before: Option<i64> = query.get("beforeSeq").and_then(|v| v.parse().ok());
    let mut entries: Vec<Value> = STUB_LOG_ENTRIES
        .iter()
        .filter(|(seq, _, _)| since.is_none_or(|s| *seq > s) && before.is_none_or(|b| *seq < b))
        .map(|(seq, stream, body)| {
            json!({"seq": seq, "tsUs": 1_700_000_000_000_000i64 + seq * 1_000_000,
                   "stream": stream, "body": body})
        })
        .collect();
    if since.is_none() {
        let skip = entries.len().saturating_sub(limit);
        entries.drain(..skip);
    } else {
        entries.truncate(limit);
    }
    Json(entries).into_response()
}

async fn metrics_summary(
    State(state): State<Arc<StubState>>,
    axum::extract::Query(query): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> impl IntoResponse {
    state
        .observe_queries
        .lock()
        .await
        .push(format!("metrics/summary?{query:?}"));
    if state.fail_observe.load(Ordering::SeqCst) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"code": "internal", "message": "stub: observe failed"})),
        )
            .into_response();
    }
    Json(json!({
        "requests": 120, "visitors": 30, "s4xx": 5, "s5xx": 6,
        "p50Ms": 42, "p95Ms": 180,
        "buckets": [{"hour": 1700000000000i64, "requests": 120, "s4xx": 5, "s5xx": 6}],
        "topPaths": [
            {"path": "/", "requests": 100, "s5xx": 6},
            {"path": "/about", "requests": 20, "s5xx": 0}
        ],
        "traffic": {"pageviews": 90, "visitors": 25, "top": {
            "page": [{"key": "/", "pageviews": 50, "visitors": 10}],
            "referrer": [{"key": "(direct)", "pageviews": 90, "visitors": 25}],
            "utmSource": [{"key": "news", "pageviews": 3, "visitors": 2}],
            "country": [], "device": [], "browser": []
        }}
    }))
    .into_response()
}

async fn not_found() -> impl IntoResponse {
    (
        StatusCode::NOT_FOUND,
        Json(json!({"code": "not_found", "message": "stub: no such route"})),
    )
}
