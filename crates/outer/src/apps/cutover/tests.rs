use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post};
use axum::{Json, Router};
use serde_json::{json, Value};

use super::*;
use crate::apps::export::artifact::ImportReceipt;
use crate::apps::export::export_native_app;
use crate::apps::export::source::RuntimeLimits;
use crate::apps::export::store::StoreLocator;
use crate::apps::migration::{self as journal, NewOperation, Phase};
use crate::secrets::SecretsKey;

const SLUG: &str = "groceries";
const HOST: &str = "groceries.noite.test";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ImportMode {
    Echo,
    FailFirst,
    Always504,
    WrongReceipt,
}

#[derive(Debug, Clone)]
struct FakeProject {
    id: String,
    slug: String,
    labels: BTreeMap<String, String>,
    state: String,
}

#[derive(Debug)]
struct FakeData {
    projects: HashMap<String, FakeProject>,
    next: u64,
    import_mode: ImportMode,
    import_calls: usize,
    import_keys: Vec<String>,
    import_paths: Vec<String>,
    create_calls: usize,
    delete_calls: usize,
    state_writes: Vec<String>,
    route_ok: bool,
    ready_ok: bool,
    expected_host: String,
    grant_bearer: String,
    /// Apply the `active` state, then answer 504: the operator never learns
    /// whether Noite committed the activation.
    lose_active_state_write: bool,
    /// Reject the next N held-project creates before inserting the project.
    create_failures: usize,
}

#[derive(Clone)]
struct Fake {
    data: Arc<tokio::sync::Mutex<FakeData>>,
}

struct FakeServer {
    base: String,
    fake: Fake,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for FakeServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Fake {
    async fn seed_project(&self, slug: &str, state: &str) -> String {
        self.seed_project_with_labels(
            slug,
            state,
            BTreeMap::from([("outer.move".to_string(), "seed".to_string())]),
        )
        .await
    }

    async fn seed_project_with_labels(
        &self,
        slug: &str,
        state: &str,
        labels: BTreeMap<String, String>,
    ) -> String {
        let mut data = self.data.lock().await;
        data.next += 1;
        let id = format!("p-{}", data.next);
        data.projects.insert(
            id.clone(),
            FakeProject {
                id: id.clone(),
                slug: slug.to_string(),
                labels,
                state: state.to_string(),
            },
        );
        id
    }

    async fn state(&self, id: &str) -> Option<String> {
        self.data
            .lock()
            .await
            .projects
            .get(id)
            .map(|project| project.state.clone())
    }

    async fn mode(&self, mode: ImportMode) {
        self.data.lock().await.import_mode = mode;
    }

    async fn set_route(&self, ok: bool) {
        self.data.lock().await.route_ok = ok;
    }

    async fn lose_active_state_write(&self) {
        self.data.lock().await.lose_active_state_write = true;
    }

    async fn fail_next_creates(&self, n: usize) {
        self.data.lock().await.create_failures = n;
    }

    async fn snapshot(&self) -> Snapshot {
        let data = self.data.lock().await;
        Snapshot {
            import_calls: data.import_calls,
            import_keys: data.import_keys.clone(),
            import_paths: data.import_paths.clone(),
            create_calls: data.create_calls,
            delete_calls: data.delete_calls,
            state_writes: data.state_writes.clone(),
            projects: data.projects.clone(),
        }
    }
}

#[derive(Debug)]
struct Snapshot {
    import_calls: usize,
    import_keys: Vec<String>,
    import_paths: Vec<String>,
    create_calls: usize,
    delete_calls: usize,
    state_writes: Vec<String>,
    projects: HashMap<String, FakeProject>,
}

async fn create_project(State(fake): State<Fake>, Json(body): Json<Value>) -> Response {
    let mut data = fake.data.lock().await;
    data.create_calls += 1;
    if data.create_failures > 0 {
        data.create_failures -= 1;
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"message": "create failed"})),
        )
            .into_response();
    }
    let slug = body["slug"].as_str().unwrap_or_default().to_string();
    let labels: BTreeMap<String, String> = body["labels"]
        .as_object()
        .map(|map| {
            map.iter()
                .filter_map(|(key, value)| {
                    value.as_str().map(|value| (key.clone(), value.to_string()))
                })
                .collect()
        })
        .unwrap_or_default();
    let state = body["state"].as_str().unwrap_or("active").to_string();
    if let Some(existing) = data
        .projects
        .values()
        .find(|project| project.slug == slug && project.labels == labels)
    {
        return (
            StatusCode::OK,
            Json(json!({
                "id": existing.id,
                "slug": existing.slug,
                "labels": existing.labels,
            })),
        )
            .into_response();
    }
    data.next += 1;
    let id = format!("p-{}", data.next);
    data.projects.insert(
        id.clone(),
        FakeProject {
            id: id.clone(),
            slug: slug.clone(),
            labels: labels.clone(),
            state,
        },
    );
    (
        StatusCode::CREATED,
        Json(json!({"id": id, "slug": slug, "labels": labels})),
    )
        .into_response()
}

async fn list_projects(
    State(fake): State<Fake>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let data = fake.data.lock().await;
    let filter = query.get("label").and_then(|label| {
        label
            .split_once('=')
            .map(|(key, value)| (key.to_string(), value.to_string()))
    });
    let projects: Vec<Value> = data
        .projects
        .values()
        .filter(|project| {
            filter.as_ref().is_none_or(|(key, value)| {
                project.labels.get(key).is_some_and(|found| found == value)
            })
        })
        .map(|project| {
            json!({
                "id": project.id,
                "slug": project.slug,
                "labels": project.labels,
            })
        })
        .collect();
    Json(json!({ "projects": projects })).into_response()
}

async fn get_project_state(State(fake): State<Fake>, Path(id): Path<String>) -> Response {
    let data = fake.data.lock().await;
    match data.projects.get(&id) {
        Some(project) => Json(json!({
            "projectId": project.id,
            "state": project.state,
            "updatedAt": "2026-12-10T00:00:00Z",
            "updatedBy": "test",
        }))
        .into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({"message": "project not found"})),
        )
            .into_response(),
    }
}

async fn put_project_state(
    State(fake): State<Fake>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let mut data = fake.data.lock().await;
    let state = body["state"].as_str().unwrap_or_default().to_string();
    match data.projects.get_mut(&id) {
        Some(project) => {
            project.state = state.clone();
            data.state_writes.push(state.clone());
            if state == "active" && data.lose_active_state_write {
                return (
                    StatusCode::GATEWAY_TIMEOUT,
                    Json(json!({"message": "gateway timeout after the state write"})),
                )
                    .into_response();
            }
            Json(json!({
                "projectId": id,
                "state": state,
                "updatedAt": "2026-12-10T00:00:00Z",
                "updatedBy": "test",
            }))
            .into_response()
        }
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({"message": "project not found"})),
        )
            .into_response(),
    }
}

async fn patch_labels(
    State(fake): State<Fake>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let mut data = fake.data.lock().await;
    match data.projects.get_mut(&id) {
        Some(project) => {
            if let Some(set) = body["set"].as_object() {
                for (key, value) in set {
                    if let Some(value) = value.as_str() {
                        project.labels.insert(key.clone(), value.to_string());
                    }
                }
            }
            Json(json!({"labels": project.labels})).into_response()
        }
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({"message": "project not found"})),
        )
            .into_response(),
    }
}

async fn delete_project(State(fake): State<Fake>, Path(id): Path<String>) -> Response {
    let mut data = fake.data.lock().await;
    if data.projects.remove(&id).is_some() {
        data.delete_calls += 1;
        StatusCode::NO_CONTENT.into_response()
    } else {
        (
            StatusCode::NOT_FOUND,
            Json(json!({"message": "project not found"})),
        )
            .into_response()
    }
}

async fn mint_grant(State(fake): State<Fake>) -> Response {
    let data = fake.data.lock().await;
    Json(json!({"bearer": data.grant_bearer})).into_response()
}

async fn import(
    State(fake): State<Fake>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let mut data = fake.data.lock().await;
    data.import_calls += 1;
    data.import_keys.push(
        body["operationKey"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
    );
    data.import_paths.push(id.clone());
    match data.import_mode {
        ImportMode::FailFirst if data.import_calls == 1 => {
            return (
                StatusCode::GATEWAY_TIMEOUT,
                Json(json!({"code": "deadline_exceeded", "message": "deadline_exceeded"})),
            )
                .into_response()
        }
        ImportMode::Always504 => {
            return (
                StatusCode::GATEWAY_TIMEOUT,
                Json(json!({"code": "deadline_exceeded", "message": "deadline_exceeded"})),
            )
                .into_response()
        }
        _ => {}
    }
    let Some(project) = data.projects.get(&id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"message": "project not found"})),
        )
            .into_response();
    };
    if project.state != "held" {
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "code": "transfer_destination_not_held",
                "message": format!("destination is {}", project.state),
            })),
        )
            .into_response();
    }
    let receipt = &body["receipt"];
    let has_git = receipt["git"]["key"].is_string();
    let objects = receipt["objects"]
        .as_u64()
        .unwrap_or(0)
        .saturating_sub(1 + u64::from(has_git));
    let mut manifest = receipt["manifestSha256"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    if data.import_mode == ImportMode::WrongReceipt {
        manifest = "0".repeat(64);
    }
    let response = json!({
        "operationKey": body["operationKey"],
        "projectId": id,
        "sourceProjectId": receipt["projectId"],
        "sourceSlug": project.slug,
        "fenceId": receipt["fenceId"],
        "manifestSha256": manifest,
        "manifestSize": receipt["manifestSize"],
        "projectSha256": "ab".repeat(32),
        "objects": objects,
        "bytes": receipt["bytes"].as_u64().unwrap_or(0).saturating_sub(1),
        "cells": receipt["cells"],
        "d1": receipt["d1"],
        "git": receipt["git"],
        "secretsRequired": receipt["secrets"]["names"],
        "env": [],
        "state": "held",
        "warnings": [],
    });
    Json(response).into_response()
}

async fn ready(State(fake): State<Fake>) -> Response {
    let ok = fake.data.lock().await.ready_ok;
    if ok {
        Json(json!({"ok": true, "service": "noite-runner"})).into_response()
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"ok": false, "failing": ["bucket"]})),
        )
            .into_response()
    }
}

async fn route(State(fake): State<Fake>, headers: HeaderMap) -> Response {
    let data = fake.data.lock().await;
    let host = headers
        .get(reqwest::header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if data.route_ok && host == data.expected_host {
        (StatusCode::OK, "not a real app page").into_response()
    } else {
        (StatusCode::NOT_FOUND, "Not deployed yet").into_response()
    }
}

async fn start_fake() -> FakeServer {
    let fake = Fake {
        data: Arc::new(tokio::sync::Mutex::new(FakeData {
            projects: HashMap::new(),
            next: 0,
            import_mode: ImportMode::Echo,
            import_calls: 0,
            import_keys: Vec::new(),
            import_paths: Vec::new(),
            create_calls: 0,
            delete_calls: 0,
            state_writes: Vec::new(),
            route_ok: true,
            ready_ok: true,
            expected_host: HOST.to_string(),
            grant_bearer: "grant-bearer-secret".to_string(),
            lose_active_state_write: false,
            create_failures: 0,
        })),
    };
    let app = Router::new()
        .route("/v2/projects", get(list_projects).post(create_project))
        .route("/v2/projects/{id}", delete(delete_project))
        .route("/v2/projects/{id}/labels", patch(patch_labels))
        .route(
            "/v2/projects/{id}/state",
            get(get_project_state).put(put_project_state),
        )
        .route("/v2/projects/{id}/transfer/import", post(import))
        .route("/v2/grants", post(mint_grant))
        .route("/ready", get(ready))
        .route("/", get(route))
        .with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind fake Noite");
    let addr = listener.local_addr().expect("fake addr");
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    FakeServer {
        base: format!("http://{addr}"),
        fake,
        task,
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    pool: sqlx::SqlitePool,
    deploy: crate::store::Store,
    source: TransferStore,
    dest: TransferStore,
    git: crate::platform::git::GitConfig,
    app: crate::apps::App,
    cfg: DestinationConfig,
    spool: std::path::PathBuf,
    server: FakeServer,
    noite: NoitePlatform,
    pin: crate::apps::native_pin::PinConfig,
    pin_store: TransferStore,
    secrets_key: SecretsKey,
}

fn destination_config(prefix: &str) -> DestinationConfig {
    DestinationConfig {
        endpoint: "http://127.0.0.1:9000".to_string(),
        bucket: "artifacts".to_string(),
        prefix: prefix.to_string(),
        region: "auto".to_string(),
        keys: crate::apps::export::store::Keys::new(
            "artifact-access-key",
            "artifact-secret-key",
            None,
        ),
    }
}

async fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let pool = crate::db::open(&dir.path().join("outer.sqlite"))
        .await
        .unwrap();
    let owner = crate::apps::ensure_account(&pool, "ana@example.com")
        .await
        .unwrap();
    let alloc = crate::apps::Allocation {
        uid_range: (210_000, 210_009),
        port_range: (18_000, 18_099),
    };
    let app = crate::apps::create(
        &pool,
        &owner,
        SLUG,
        None,
        &alloc,
        crate::limits::app_limit(""),
    )
    .await
    .unwrap();
    let deploy = crate::store::Store::memory();
    deploy
        .put(
            "fleets/groceries/deploy/current.json",
            br#"{"prefix":"deploy/outer-app/v1"}"#.to_vec(),
        )
        .await
        .unwrap();
    deploy
        .put(
            "fleets/groceries/deploy/outer-app/v1/manifest.json",
            br#"{"main_module":"index.js","raw_metadata":{"bindings":[{"type":"d1","name":"DB","database_name":"groceries-db","database_id":"db-id-1"}]}}"#.to_vec(),
        )
        .await
        .unwrap();
    let source = TransferStore::memory(crate::apps::export::store::StoreLocator {
        endpoint: "http://127.0.0.1:9000".to_string(),
        bucket: "outer".to_string(),
        region: "auto".to_string(),
    });
    let json = vec![("content-type".to_string(), "application/json".to_string())];
    source
        .put_bytes(
            "fleets/groceries/cells/c1/own.json",
            br#"{"node":"node-a","epoch":3}"#,
            &json,
        )
        .await
        .unwrap();
    let ltx = vec![
        (
            "content-type".to_string(),
            "application/octet-stream".to_string(),
        ),
        ("x-amz-meta-cello-kind".to_string(), "ltx".to_string()),
    ];
    source
        .put_bytes("fleets/groceries/cells/c1/ltx/0001", b"cell-bytes", &ltx)
        .await
        .unwrap();
    let text = vec![("content-type".to_string(), "text/plain".to_string())];
    source
        .put_bytes("fleets/groceries/r2/default/hello.txt", b"hello", &text)
        .await
        .unwrap();
    source
        .put_bytes("fleets/groceries/kv/blobs/abc", b"blob", &text)
        .await
        .unwrap();
    source
        .put_bytes("fleets/groceries/kv/blobs-v2/e3/def", b"blob2", &text)
        .await
        .unwrap();
    let dest = TransferStore::memory(crate::apps::export::store::StoreLocator {
        endpoint: "http://127.0.0.1:9000".to_string(),
        bucket: "artifacts".to_string(),
        region: "auto".to_string(),
    });
    let git = crate::platform::git::GitConfig::new(dir.path().join("git"), None);
    let spool = dir.path().join("spool");
    std::fs::create_dir_all(&spool).unwrap();
    let server = start_fake().await;
    let noite = NoitePlatform::for_tests(&server.base);
    let pin = crate::apps::native_pin::PinConfig {
        endpoint: "http://127.0.0.1:9100".to_string(),
        bucket: "pins".to_string(),
        prefix: "recovery".to_string(),
        region: "auto".to_string(),
        keys: crate::apps::export::store::Keys::new("pin-access-key", "pin-secret-key", None),
    };
    let pin_store = TransferStore::memory(StoreLocator {
        endpoint: pin.endpoint.clone(),
        bucket: pin.bucket.clone(),
        region: pin.region.clone(),
    });
    let secrets_key = SecretsKey::derive("outer-test-move-secret");
    Fixture {
        _dir: dir,
        pool,
        deploy,
        source,
        dest,
        git,
        app,
        cfg: destination_config("exports/groceries"),
        spool,
        server,
        noite,
        pin,
        pin_store,
        secrets_key,
    }
}

fn limits() -> RuntimeLimits<'static> {
    RuntimeLimits {
        memory_mb: 1024,
        cpu_max: "50000 100000",
        sleep_after_secs: 900,
    }
}

fn settings() -> MoveSettings {
    MoveSettings {
        import_deadline: Duration::from_secs(3),
        route_deadline: Duration::from_millis(1500),
        poll: Duration::from_millis(20),
    }
}

fn context(fx: &Fixture) -> MoveContext<'_> {
    MoveContext {
        pool: &fx.pool,
        deploy_store: &fx.deploy,
        source_store: &fx.source,
        dest_store: &fx.dest,
        git: &fx.git,
        limits: limits(),
        spool_dir: &fx.spool,
        noite: &fx.noite,
        destination: &fx.cfg,
        settings: settings(),
        edge_client: EdgeHttpClient::new(&fx.server.base).ok(),
        pin: Some(PinMoveContext {
            config: &fx.pin,
            store: &fx.pin_store,
            secrets_key: &fx.secrets_key,
        }),
    }
}

fn export_context<'a>(fx: &'a Fixture, limits: &'a RuntimeLimits<'a>) -> ExportContext<'a> {
    ExportContext {
        pool: &fx.pool,
        deploy_store: &fx.deploy,
        source_store: &fx.source,
        dest_store: &fx.dest,
        git: &fx.git,
        limits: *limits,
        spool_dir: &fx.spool,
    }
}

async fn complete_stop(pool: &sqlx::SqlitePool, app_id: &str, code: Option<i32>) {
    for _ in 0..600 {
        let row: Option<(String, Option<i64>, Option<i64>)> = sqlx::query_as(
            "SELECT operation_id, stop_requested_at, stop_completed_at FROM app_migration \
             WHERE app_id = ?1 ORDER BY created_at DESC, rowid DESC LIMIT 1",
        )
        .bind(app_id)
        .fetch_optional(pool)
        .await
        .unwrap();
        if let Some((id, Some(_), None)) = row {
            crate::apps::migration::complete_stop(pool, &id, code, "test stop")
                .await
                .unwrap();
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("export never requested a stop");
}

async fn run_with_stop(
    fx: &Fixture,
    app: &mut crate::apps::App,
    request: &MoveRequest,
) -> Result<MoveReport, MoveError> {
    let future = move_app(context(fx), app, request);
    let (result, ()) = tokio::join!(future, complete_stop(&fx.pool, &fx.app.id, Some(0)));
    result
}

async fn latest_operation(fx: &Fixture) -> Operation {
    journal::latest_by_app(&fx.pool, &fx.app.id)
        .await
        .unwrap()
        .expect("operation")
}

async fn migration_state(pool: &sqlx::SqlitePool, app_id: &str) -> String {
    sqlx::query_scalar("SELECT migration_state FROM app WHERE id = ?1")
        .bind(app_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

fn request() -> MoveRequest {
    MoveRequest {
        operation: None,
        expect_host: Some(HOST.to_string()),
    }
}

#[tokio::test]
async fn full_move_completes_replays_and_keeps_source_data() {
    let fx = fixture().await;
    let mut app = fx.app.clone();
    let report = run_with_stop(&fx, &mut app, &request()).await.unwrap();
    assert_eq!(report.phase, Phase::Completed);
    assert!(report.destination_created);
    let op = latest_operation(&fx).await;
    assert_eq!(op.phase, Phase::Completed);
    assert_eq!(
        op.import_operation_key.as_deref(),
        Some(format!("outer-import-{}", op.operation_id).as_str())
    );
    assert_eq!(report.destination_project_id, op.dest_project_id);
    let snap = fx.server.fake.snapshot().await;
    assert_eq!(snap.create_calls, 1);
    assert_eq!(snap.import_calls, 1);
    assert_eq!(snap.import_paths[0], op.dest_project_id.clone().unwrap());
    assert_eq!(
        snap.import_keys[0],
        op.import_operation_key.clone().unwrap()
    );
    assert_eq!(
        snap.projects
            .get(op.dest_project_id.as_deref().unwrap())
            .unwrap()
            .state,
        "active"
    );
    let current = crate::apps::get_by_slug(&fx.pool, SLUG)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.platform, crate::platform::PlatformKind::Noite);
    assert_eq!(current.noite_project_id, op.dest_project_id);
    // Source data is never deleted by the move.
    assert!(!fx
        .source
        .list("fleets/groceries/")
        .await
        .unwrap()
        .is_empty());
    assert!(crate::apps::get_by_slug(&fx.pool, SLUG)
        .await
        .unwrap()
        .is_some());
    // No credential appears in the operator report.
    let rendered = serde_json::to_string(&report).unwrap();
    assert!(!rendered.contains("grant-bearer-secret"));
    assert!(!rendered.contains("artifact-secret-key"));
    assert!(!rendered.contains("artifact-access-key"));
    let source = import_source(&fx.cfg);
    assert!(!format!("{source:?}").contains("artifact-secret-key"));

    // A replay is answered from the journal: no create, no second import.
    let replay = move_app(context(&fx), &mut current.clone(), &request())
        .await
        .unwrap();
    assert_eq!(replay.phase, Phase::Completed);
    let after = fx.server.fake.snapshot().await;
    assert_eq!(after.create_calls, 1);
    assert_eq!(after.import_calls, 1);
    assert_eq!(migration_state(&fx.pool, &fx.app.id).await, "complete");
}

#[tokio::test]
async fn import_timeout_is_replayed_with_the_same_key() {
    let fx = fixture().await;
    fx.server.fake.mode(ImportMode::FailFirst).await;
    let mut app = fx.app.clone();
    let report = run_with_stop(&fx, &mut app, &request()).await.unwrap();
    assert_eq!(report.phase, Phase::Completed);
    let snap = fx.server.fake.snapshot().await;
    assert_eq!(snap.import_calls, 2, "one timeout plus one replay");
    assert_eq!(snap.import_keys.len(), 2);
    assert_eq!(
        snap.import_keys[0], snap.import_keys[1],
        "the timed-out import must replay with the same operation key"
    );
    assert_eq!(
        snap.import_paths[0], snap.import_paths[1],
        "the replay must target the same destination project"
    );
}

#[tokio::test]
async fn wrong_import_receipt_keeps_source_fenced_and_refuses_native_rollback() {
    let fx = fixture().await;
    fx.server.fake.mode(ImportMode::WrongReceipt).await;
    let mut app = fx.app.clone();
    let error = run_with_stop(&fx, &mut app, &request()).await.unwrap_err();
    assert!(matches!(error, MoveError::ImportReceipt { .. }), "{error}");
    let op = latest_operation(&fx).await;
    assert_eq!(op.phase, Phase::Exported);
    assert_eq!(migration_state(&fx.pool, &fx.app.id).await, "migrating");
    let current = crate::apps::get_by_slug(&fx.pool, SLUG)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.platform, crate::platform::PlatformKind::Native);
    assert_eq!(
        fx.server
            .fake
            .state(op.dest_project_id.as_deref().unwrap())
            .await
            .as_deref(),
        Some("held")
    );
    assert!(
        op.destination_write_uncertain_at.is_some(),
        "the import request is preceded by durable uncertainty"
    );
    let error = rollback_move(RollbackContext { pool: &fx.pool }, &current, None)
        .await
        .unwrap_err();
    assert!(
        matches!(error, MoveError::DestinationMayWrite { .. }),
        "{error}"
    );
    assert_eq!(migration_state(&fx.pool, &fx.app.id).await, "migrating");
    let snap = fx.server.fake.snapshot().await;
    assert_eq!(
        snap.delete_calls, 0,
        "an imported destination is never deleted by a native rollback"
    );
    assert_eq!(
        snap.projects
            .get(op.dest_project_id.as_deref().unwrap())
            .unwrap()
            .state,
        "held"
    );
    assert!(!fx
        .source
        .list("fleets/groceries/")
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn failed_route_verification_leaves_destination_held_then_resume_completes() {
    let fx = fixture().await;
    fx.server.fake.set_route(false).await;
    let mut app = fx.app.clone();
    let error = run_with_stop(&fx, &mut app, &request()).await.unwrap_err();
    assert!(matches!(error, MoveError::Verification { .. }), "{error}");
    let op = latest_operation(&fx).await;
    assert_eq!(op.phase, Phase::Imported);
    assert_eq!(migration_state(&fx.pool, &fx.app.id).await, "migrating");
    let current = crate::apps::get_by_slug(&fx.pool, SLUG)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.platform, crate::platform::PlatformKind::Native);
    assert_eq!(
        fx.server
            .fake
            .state(op.dest_project_id.as_deref().unwrap())
            .await
            .as_deref(),
        Some("held")
    );
    let snap = fx.server.fake.snapshot().await;
    assert_eq!(snap.import_calls, 1);

    fx.server.fake.set_route(true).await;
    let mut app = current.clone();
    let resumed = move_app(context(&fx), &mut app, &request()).await.unwrap();
    assert_eq!(resumed.phase, Phase::Completed);
    let after = fx.server.fake.snapshot().await;
    assert_eq!(
        after.import_calls, 1,
        "resume must not import a second time"
    );
    assert_eq!(
        after.import_keys[0],
        format!("outer-import-{}", op.operation_id)
    );
    assert_eq!(
        after
            .projects
            .get(op.dest_project_id.as_deref().unwrap())
            .unwrap()
            .state,
        "active"
    );
}

#[tokio::test]
async fn lost_activation_response_is_durable_and_refuses_rollback() {
    let fx = fixture().await;
    fx.server.fake.lose_active_state_write().await;
    let mut app = fx.app.clone();
    let error = run_with_stop(&fx, &mut app, &request()).await.unwrap_err();
    assert!(matches!(error, MoveError::Platform(_)), "{error}");
    let op = latest_operation(&fx).await;
    assert_eq!(op.phase, Phase::Imported);
    assert!(
        op.destination_write_uncertain_at.is_some(),
        "uncertainty must be committed before the activation request"
    );
    let dest = op.dest_project_id.clone().unwrap();
    assert_eq!(
        fx.server.fake.state(&dest).await.as_deref(),
        Some("active"),
        "the fake committed the activation before losing the response"
    );
    assert_eq!(migration_state(&fx.pool, &fx.app.id).await, "migrating");

    for attempt in 1..=2 {
        let current = crate::apps::get_by_slug(&fx.pool, SLUG)
            .await
            .unwrap()
            .unwrap();
        let error = rollback_move(
            RollbackContext { pool: &fx.pool },
            &current,
            Some(&op.operation_id),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(error, MoveError::DestinationMayWrite { .. }),
            "attempt {attempt}: {error}"
        );
        let snap = fx.server.fake.snapshot().await;
        assert_eq!(snap.delete_calls, 0);
        assert_eq!(
            snap.projects.get(&dest).unwrap().state,
            "active",
            "a destination that may have written is left untouched"
        );
        assert_eq!(
            snap.state_writes,
            vec!["active".to_string()],
            "rollback issued no deactivation"
        );
        assert_eq!(migration_state(&fx.pool, &fx.app.id).await, "migrating");
        let current = crate::apps::get_by_slug(&fx.pool, SLUG)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(current.platform, crate::platform::PlatformKind::Native);
        assert_eq!(current.noite_project_id, None);
    }
}

#[tokio::test]
async fn failed_write_uncertainty_mark_never_requests_the_import_or_activation() {
    let fx = fixture().await;
    sqlx::query(
        "CREATE TRIGGER test_refuse_uncertainty \
         BEFORE UPDATE OF destination_write_uncertain_at ON app_migration \
         BEGIN SELECT RAISE(ABORT, 'uncertainty marker unavailable'); END",
    )
    .execute(&fx.pool)
    .await
    .unwrap();
    let mut app = fx.app.clone();
    let error = run_with_stop(&fx, &mut app, &request()).await.unwrap_err();
    assert!(matches!(error, MoveError::Journal(_)), "{error}");
    let op = latest_operation(&fx).await;
    assert_eq!(op.phase, Phase::Exported);
    assert_eq!(op.destination_write_uncertain_at, None);
    let dest = op.dest_project_id.clone().unwrap();
    assert_eq!(
        fx.server.fake.state(&dest).await.as_deref(),
        Some("held"),
        "neither the import nor activation may run without the durable mark"
    );
    let snap = fx.server.fake.snapshot().await;
    assert_eq!(snap.import_calls, 0, "no import request before the mark");
    assert!(
        snap.state_writes.is_empty(),
        "no external state write before the mark"
    );
    assert_eq!(migration_state(&fx.pool, &fx.app.id).await, "migrating");
}

async fn failed_operation_with_destination(fx: &Fixture, state: &str) -> (Operation, String) {
    let labels = artifact_labels(&fx.cfg);
    let spec = NewOperation {
        app_id: &fx.app.id,
        destination: "artifact",
        dest_project_id: None,
        dest_labels: &labels,
        actor_uid: 1000,
        actor_host: "test",
    };
    let op = journal::create(&fx.pool, &spec, None).await.unwrap();
    let dest = fx.server.fake.seed_project(SLUG, state).await;
    sqlx::query(
        "UPDATE app_migration SET phase = 'failed', fence_epoch = 1, dest_project_id = ?1, \
         dest_created = 1, move_host = ?2 WHERE operation_id = ?3",
    )
    .bind(&dest)
    .bind(HOST)
    .bind(&op.operation_id)
    .execute(&fx.pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE app SET migration_state = 'failed', migration_operation_id = ?1 WHERE id = ?2",
    )
    .bind(&op.operation_id)
    .bind(&fx.app.id)
    .execute(&fx.pool)
    .await
    .unwrap();
    (
        journal::get(&fx.pool, &op.operation_id)
            .await
            .unwrap()
            .unwrap(),
        dest,
    )
}

#[tokio::test]
async fn rollback_refuses_a_managed_destination_with_no_write_marker() {
    let fx = fixture().await;
    let (op, dest) = failed_operation_with_destination(&fx, "held").await;
    assert_eq!(op.destination_write_uncertain_at, None);
    assert_eq!(op.destination_activated_at, None);
    let app = crate::apps::get_by_slug(&fx.pool, SLUG)
        .await
        .unwrap()
        .unwrap();
    for attempt in 1..=2 {
        let error = rollback_move(
            RollbackContext { pool: &fx.pool },
            &app,
            Some(&op.operation_id),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(error, MoveError::DestinationMayWrite { .. }),
            "attempt {attempt}: {error}"
        );
        let snap = fx.server.fake.snapshot().await;
        assert_eq!(snap.delete_calls, 0, "no managed destination is dropped");
        assert_eq!(snap.projects.get(&dest).unwrap().state, "held");
        assert!(
            snap.state_writes.is_empty(),
            "rollback must not deactivate it either"
        );
        assert_eq!(migration_state(&fx.pool, &fx.app.id).await, "failed");
    }
    let stored = latest_operation(&fx).await;
    assert_eq!(
        stored.destination_write_uncertain_at, None,
        "the recorded destination alone is the durable evidence; no network probe"
    );
}

#[tokio::test]
async fn rollback_refuses_a_legacy_import_request_without_a_destination_id() {
    let fx = fixture().await;
    let labels = artifact_labels(&fx.cfg);
    let spec = NewOperation {
        app_id: &fx.app.id,
        destination: "artifact",
        dest_project_id: None,
        dest_labels: &labels,
        actor_uid: 1000,
        actor_host: "test",
    };
    let op = journal::create(&fx.pool, &spec, None).await.unwrap();
    sqlx::query(
        "UPDATE app_migration SET phase = 'failed', fence_epoch = 1, \
         import_operation_key = 'outer-import-legacy', dest_project_id = NULL \
         WHERE operation_id = ?1",
    )
    .bind(&op.operation_id)
    .execute(&fx.pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE app SET migration_state = 'failed', migration_operation_id = ?1 WHERE id = ?2",
    )
    .bind(&op.operation_id)
    .bind(&fx.app.id)
    .execute(&fx.pool)
    .await
    .unwrap();
    let app = crate::apps::get_by_slug(&fx.pool, SLUG)
        .await
        .unwrap()
        .unwrap();
    let error = rollback_move(
        RollbackContext { pool: &fx.pool },
        &app,
        Some(&op.operation_id),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(error, MoveError::DestinationMayWrite { .. }),
        "{error}"
    );
    assert_eq!(migration_state(&fx.pool, &fx.app.id).await, "failed");
}

#[tokio::test]
async fn resume_from_exported_imports_once_into_the_journaled_destination() {
    let fx = fixture().await;
    let op = {
        let limits = limits();
        let future = export_native_app(export_context(&fx, &limits), &fx.app, &fx.cfg, None);
        let (result, ()) = tokio::join!(future, complete_stop(&fx.pool, &fx.app.id, Some(0)));
        result.unwrap();
        latest_operation(&fx).await
    };
    assert_eq!(op.phase, Phase::Exported);
    let foreign = fx.server.fake.seed_project("some-other-app", "held").await;
    let mut app = crate::apps::get_by_slug(&fx.pool, SLUG)
        .await
        .unwrap()
        .unwrap();
    let report = move_app(
        context(&fx),
        &mut app,
        &MoveRequest {
            operation: Some(op.operation_id.clone()),
            expect_host: Some(HOST.to_string()),
        },
    )
    .await
    .unwrap();
    assert_eq!(report.phase, Phase::Completed);
    let snap = fx.server.fake.snapshot().await;
    assert_eq!(snap.import_calls, 1);
    assert_eq!(
        snap.import_paths[0],
        report.destination_project_id.clone().unwrap(),
        "import must target the destination the journal recorded"
    );
    assert_ne!(
        snap.import_paths[0], foreign,
        "import must never target an unrelated held project"
    );
    let stored = latest_operation(&fx).await;
    assert_eq!(stored.dest_project_id, report.destination_project_id);
}

#[tokio::test]
async fn rollback_refuses_a_completed_move() {
    let fx = fixture().await;
    let mut app = fx.app.clone();
    run_with_stop(&fx, &mut app, &request()).await.unwrap();
    let current = crate::apps::get_by_slug(&fx.pool, SLUG)
        .await
        .unwrap()
        .unwrap();
    let error = rollback_move(RollbackContext { pool: &fx.pool }, &current, None)
        .await
        .unwrap_err();
    assert!(matches!(error, MoveError::SourceMoved(_)), "{error}");
    let snap = fx.server.fake.snapshot().await;
    assert_eq!(snap.delete_calls, 0);
    let op = latest_operation(&fx).await;
    assert_eq!(
        snap.projects
            .get(op.dest_project_id.as_deref().unwrap())
            .unwrap()
            .state,
        "active"
    );
}

#[tokio::test]
async fn rollback_refuses_an_activated_destination_and_keeps_the_source_fenced() {
    let fx = fixture().await;
    let labels = artifact_labels(&fx.cfg);
    let spec = NewOperation {
        app_id: &fx.app.id,
        destination: "artifact",
        dest_project_id: None,
        dest_labels: &labels,
        actor_uid: 1000,
        actor_host: "test",
    };
    let op = journal::create(&fx.pool, &spec, None).await.unwrap();
    let dest = fx.server.fake.seed_project(SLUG, "active").await;
    for phase in ["fenced", "stopped", "exported", "imported", "activated"] {
        sqlx::query("UPDATE app_migration SET phase = ?1 WHERE operation_id = ?2")
            .bind(phase)
            .bind(&op.operation_id)
            .execute(&fx.pool)
            .await
            .unwrap();
    }
    sqlx::query(
        "UPDATE app_migration SET dest_project_id = ?1, dest_created = 1, \
         destination_activated_at = 123, move_host = ?2 WHERE operation_id = ?3",
    )
    .bind(&dest)
    .bind(HOST)
    .bind(&op.operation_id)
    .execute(&fx.pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE app SET migration_state = 'migrating', migration_operation_id = ?1, \
         platform = 'noite', noite_project_id = ?2 WHERE id = ?3",
    )
    .bind(&op.operation_id)
    .bind(&dest)
    .bind(&fx.app.id)
    .execute(&fx.pool)
    .await
    .unwrap();
    let app = crate::apps::get_by_slug(&fx.pool, SLUG)
        .await
        .unwrap()
        .unwrap();
    for attempt in 1..=2 {
        let error = rollback_move(
            RollbackContext { pool: &fx.pool },
            &app,
            Some(&op.operation_id),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(error, MoveError::DestinationMayWrite { .. }),
            "attempt {attempt}: {error}"
        );
        assert_eq!(
            fx.server.fake.state(&dest).await.as_deref(),
            Some("active"),
            "attempt {attempt} must not deactivate a potentially writable destination"
        );
        let snap = fx.server.fake.snapshot().await;
        assert_eq!(snap.delete_calls, 0, "activated destination data is kept");
        assert!(
            snap.state_writes.is_empty(),
            "no external mutation before the guard passes: {snap:?}"
        );
        let current = crate::apps::get_by_slug(&fx.pool, SLUG)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            current.platform,
            crate::platform::PlatformKind::Noite,
            "the pointer must not move back to the stale native source"
        );
        assert_eq!(current.noite_project_id.as_deref(), Some(dest.as_str()));
        assert_eq!(migration_state(&fx.pool, &fx.app.id).await, "migrating");
    }
    let stored = latest_operation(&fx).await;
    assert_eq!(stored.phase, Phase::Activated);
}

#[tokio::test]
async fn always_timing_out_import_never_mints_a_second_key() {
    let fx = fixture().await;
    fx.server.fake.mode(ImportMode::Always504).await;
    let mut app = fx.app.clone();
    let error = run_with_stop(&fx, &mut app, &request()).await.unwrap_err();
    assert!(matches!(error, MoveError::ImportTimeout { .. }), "{error}");
    let op = latest_operation(&fx).await;
    assert_eq!(op.phase, Phase::Exported);
    assert!(
        op.destination_write_uncertain_at.is_some(),
        "the import request was preceded by durable uncertainty"
    );
    let snap = fx.server.fake.snapshot().await;
    assert!(snap.import_calls >= 2);
    assert!(snap
        .import_keys
        .iter()
        .all(|key| key == &snap.import_keys[0]));
    assert_eq!(
        snap.import_keys[0],
        format!("outer-import-{}", op.operation_id)
    );
}

#[tokio::test]
async fn resume_after_pointer_flip_before_verification_completes() {
    let fx = fixture().await;
    fx.server.fake.set_route(false).await;
    let mut app = fx.app.clone();
    let error = run_with_stop(&fx, &mut app, &request()).await.unwrap_err();
    assert!(matches!(error, MoveError::Verification { .. }), "{error}");
    let op = latest_operation(&fx).await;
    assert_eq!(op.phase, Phase::Imported);
    let dest = op.dest_project_id.clone().unwrap();
    // Simulate the crash window: the pointer flip committed, verification did
    // not. The destination is still held.
    sqlx::query("UPDATE app SET platform = 'noite', noite_project_id = ?1 WHERE id = ?2")
        .bind(&dest)
        .bind(&fx.app.id)
        .execute(&fx.pool)
        .await
        .unwrap();
    fx.server.fake.set_route(true).await;
    let mut hosted = crate::apps::get_by_slug(&fx.pool, SLUG)
        .await
        .unwrap()
        .unwrap();
    let report = move_app(
        context(&fx),
        &mut hosted,
        &MoveRequest {
            operation: Some(op.operation_id.clone()),
            expect_host: Some(HOST.to_string()),
        },
    )
    .await
    .unwrap();
    assert_eq!(report.phase, Phase::Completed);
    let after = fx.server.fake.snapshot().await;
    assert_eq!(after.import_calls, 1, "the stored import receipt is reused");
    assert_eq!(after.create_calls, 1, "no second destination is created");
    assert_eq!(
        after.projects.get(&dest).unwrap().state,
        "active",
        "the already-adopted destination is activated, not hijacked"
    );
}

#[tokio::test]
async fn hosted_app_without_operation_is_refused_before_creating_a_journal_row() {
    let fx = fixture().await;
    sqlx::query("UPDATE app SET platform = 'noite', noite_project_id = 'p-foreign' WHERE id = ?1")
        .bind(&fx.app.id)
        .execute(&fx.pool)
        .await
        .unwrap();
    let mut app = crate::apps::get_by_slug(&fx.pool, SLUG)
        .await
        .unwrap()
        .unwrap();
    let error = move_app(context(&fx), &mut app, &request())
        .await
        .unwrap_err();
    assert!(matches!(error, MoveError::NotNative { .. }), "{error}");
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM app_migration WHERE app_id = ?1")
        .bind(&fx.app.id)
        .fetch_one(&fx.pool)
        .await
        .unwrap();
    assert_eq!(
        rows, 0,
        "a hosted app must not leave a stray started operation"
    );
}

#[tokio::test]
async fn resume_with_a_conflicting_expect_host_is_refused() {
    let fx = fixture().await;
    fx.server.fake.set_route(false).await;
    let mut app = fx.app.clone();
    let error = run_with_stop(&fx, &mut app, &request()).await.unwrap_err();
    assert!(matches!(error, MoveError::Verification { .. }), "{error}");
    let op = latest_operation(&fx).await;
    let mut current = crate::apps::get_by_slug(&fx.pool, SLUG)
        .await
        .unwrap()
        .unwrap();
    let error = move_app(
        context(&fx),
        &mut current,
        &MoveRequest {
            operation: Some(op.operation_id.clone()),
            expect_host: Some("other.noite.test".to_string()),
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(error, MoveError::JournalRefused { .. }), "{error}");
    let stored = latest_operation(&fx).await;
    assert_eq!(stored.phase, Phase::Imported);
    assert_eq!(stored.move_host.as_deref(), Some(HOST));
}

#[tokio::test]
async fn failed_pre_destination_rollback_unfences_without_touching_a_destination() {
    let fx = fixture().await;
    let labels = artifact_labels(&fx.cfg);
    let spec = NewOperation {
        app_id: &fx.app.id,
        destination: "artifact",
        dest_project_id: None,
        dest_labels: &labels,
        actor_uid: 1000,
        actor_host: "test",
    };
    let op = journal::create(&fx.pool, &spec, None).await.unwrap();
    sqlx::query(
        "UPDATE app_migration SET phase = 'failed', fence_epoch = 1 \
         WHERE operation_id = ?1",
    )
    .bind(&op.operation_id)
    .execute(&fx.pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE app SET migration_state = 'failed', migration_operation_id = ?1 WHERE id = ?2",
    )
    .bind(&op.operation_id)
    .bind(&fx.app.id)
    .execute(&fx.pool)
    .await
    .unwrap();
    let app = crate::apps::get_by_slug(&fx.pool, SLUG)
        .await
        .unwrap()
        .unwrap();
    let report = rollback_move(
        RollbackContext { pool: &fx.pool },
        &app,
        Some(&op.operation_id),
    )
    .await
    .unwrap();
    assert_eq!(report.phase, Phase::Failed);
    assert_eq!(migration_state(&fx.pool, &fx.app.id).await, "none");
    let snap = fx.server.fake.snapshot().await;
    assert_eq!(snap.delete_calls, 0);
    assert!(snap.projects.is_empty());
}

#[tokio::test]
async fn rollback_after_activation_is_refused_even_after_the_failure_deactivated_it() {
    let fx = fixture().await;
    fx.server.fake.set_route(false).await;
    let mut app = fx.app.clone();
    let error = run_with_stop(&fx, &mut app, &request()).await.unwrap_err();
    assert!(matches!(error, MoveError::Verification { .. }), "{error}");
    let op = latest_operation(&fx).await;
    assert_eq!(op.phase, Phase::Imported);
    let dest = op.dest_project_id.clone().unwrap();
    // The failed verification deactivated the destination, but activation had
    // been attempted, so rollback must not treat it as never writable.
    for attempt in 1..=2 {
        let current = crate::apps::get_by_slug(&fx.pool, SLUG)
            .await
            .unwrap()
            .unwrap();
        let error = rollback_move(
            RollbackContext { pool: &fx.pool },
            &current,
            Some(&op.operation_id),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(error, MoveError::DestinationMayWrite { .. }),
            "attempt {attempt}: {error}"
        );
        let snap = fx.server.fake.snapshot().await;
        assert_eq!(
            snap.delete_calls, 0,
            "a destination that may have written is never deleted"
        );
        assert_eq!(snap.projects.get(&dest).unwrap().state, "held");
        assert_eq!(migration_state(&fx.pool, &fx.app.id).await, "migrating");
    }
}

#[tokio::test]
async fn exported_with_a_stored_import_receipt_finishes_instead_of_refusing() {
    let fx = fixture().await;
    let op = {
        let limits = limits();
        let future = export_native_app(export_context(&fx, &limits), &fx.app, &fx.cfg, None);
        let (result, ()) = tokio::join!(future, complete_stop(&fx.pool, &fx.app.id, Some(0)));
        result.unwrap();
        latest_operation(&fx).await
    };
    assert_eq!(op.phase, Phase::Exported);
    let export: ExportReceipt = serde_json::from_str(op.receipt_json.as_deref().unwrap()).unwrap();
    let dest = fx.server.fake.seed_project(SLUG, "held").await;
    let installed = export
        .objects
        .saturating_sub(1 + u64::from(export.git.key.is_some()));
    let import = ImportReceipt {
        operation_key: format!("outer-import-{}", op.operation_id),
        project_id: dest.clone(),
        source_project_id: fx.app.id.clone(),
        source_slug: SLUG.to_string(),
        fence_id: export.fence_id.clone(),
        manifest_sha256: export.manifest_sha256.clone(),
        manifest_size: export.manifest_size,
        project_sha256: "ab".repeat(32),
        objects: installed,
        bytes: export.bytes.saturating_sub(1),
        cells: export.cells.clone(),
        d1: export.d1.clone(),
        git: export.git.clone(),
        secrets_required: export.secrets.names.clone(),
        env: Vec::new(),
        state: "held".to_string(),
        warnings: Vec::new(),
    };
    // The crash window: receipt committed, `imported` transition never ran.
    sqlx::query(
        "UPDATE app_migration SET import_receipt_json = ?1, import_operation_key = ?2, \
         dest_project_id = ?3, dest_created = 1, move_host = ?4 WHERE operation_id = ?5",
    )
    .bind(serde_json::to_string(&import).unwrap())
    .bind(&import.operation_key)
    .bind(&dest)
    .bind(HOST)
    .bind(&op.operation_id)
    .execute(&fx.pool)
    .await
    .unwrap();
    let mut app = crate::apps::get_by_slug(&fx.pool, SLUG)
        .await
        .unwrap()
        .unwrap();
    let report = move_app(
        context(&fx),
        &mut app,
        &MoveRequest {
            operation: Some(op.operation_id.clone()),
            expect_host: Some(HOST.to_string()),
        },
    )
    .await
    .unwrap();
    assert_eq!(report.phase, Phase::Completed);
    let stored = latest_operation(&fx).await;
    assert_eq!(stored.phase, Phase::Completed);
    let snap = fx.server.fake.snapshot().await;
    assert_eq!(
        snap.import_calls, 0,
        "the stored receipt must not re-import"
    );
    assert_eq!(snap.projects.get(&dest).unwrap().state, "active");
}

#[tokio::test]
async fn move_probe_transits_the_verified_socket() {
    use std::os::unix::fs::PermissionsExt as _;
    let server = start_fake().await;
    let addr: std::net::SocketAddr = server.base.trim_start_matches("http://").parse().unwrap();
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = dir.path().join("edge.sock");
    let path = socket.clone();
    let config = crate::platform::edge_connector::ConnectorConfig {
        socket: path,
        upstream: addr,
        allowed_peer_uid: unsafe { libc::geteuid() },
        max_connections: crate::platform::edge_connector::MAX_CONNECTIONS,
    };
    let task = tokio::spawn(async move {
        let _ = crate::platform::edge_connector::serve(config).await;
    });
    for _ in 0..200 {
        if std::fs::symlink_metadata(&socket).is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let client = EdgeHttpClient::with_socket(
        &server.base,
        crate::platform::edge_client::EdgeSocket {
            path: socket,
            peer_uid: unsafe { libc::geteuid() },
            expected: addr,
        },
    )
    .expect("socket edge client");
    let status = probe_edge(&client, &format!("{}/", server.base), HOST)
        .await
        .expect("verified socket transit");
    assert_eq!(status, 200);
    task.abort();
}

#[tokio::test]
async fn move_probe_never_falls_back_to_tcp_when_the_socket_fails() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");
    let dir = tempfile::tempdir().unwrap();
    let client = EdgeHttpClient::with_socket(
        &base,
        crate::platform::edge_client::EdgeSocket {
            path: dir.path().join("missing.sock"),
            peer_uid: unsafe { libc::geteuid() },
            expected: addr,
        },
    )
    .expect("socket edge client");
    assert!(
        probe_edge(&client, &format!("{base}/"), HOST)
            .await
            .is_err(),
        "a missing socket must fail the probe"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(300), listener.accept())
            .await
            .is_err(),
        "the configured TCP origin is never dialed once a socket is set"
    );
}

async fn pin_effect(fx: &Fixture, operation_id: &str) -> Option<(String, i64)> {
    sqlx::query_as(
        "SELECT detail, recorded_at FROM app_migration_effect \
         WHERE operation_id = ?1 AND effect_key = 'pin:manifest'",
    )
    .bind(operation_id)
    .fetch_optional(&fx.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_fresh_move_without_pin_config_never_fences_or_creates_a_destination() {
    let fx = fixture().await;
    let mut app = fx.app.clone();
    let mut ctx = context(&fx);
    ctx.pin = None;
    let error = move_app(ctx, &mut app, &request()).await.unwrap_err();
    assert!(matches!(error, MoveError::PinRequired { .. }), "{error}");
    let op = latest_operation(&fx).await;
    assert_eq!(op.phase, Phase::Started);
    assert!(op.fence_epoch.is_none(), "the source was never fenced");
    assert!(
        op.stop_requested_at.is_none(),
        "the source was never stopped"
    );
    assert_eq!(migration_state(&fx.pool, &fx.app.id).await, "none");
    let snap = fx.server.fake.snapshot().await;
    assert_eq!(snap.create_calls, 0);
    assert!(snap.projects.is_empty());
    assert_eq!(fx.pin_store.put_count(), 0);

    // A refused pre-halt preparation leaves no destination evidence, so a
    // native rollback still returns the source to service.
    let current = crate::apps::get_by_slug(&fx.pool, SLUG)
        .await
        .unwrap()
        .unwrap();
    let report = rollback_move(RollbackContext { pool: &fx.pool }, &current, None)
        .await
        .unwrap();
    assert_eq!(report.phase, Phase::RolledBack);
    assert_eq!(migration_state(&fx.pool, &fx.app.id).await, "none");
}

#[tokio::test]
async fn a_fresh_move_with_an_overlapping_pin_destination_never_fences_the_source() {
    let fx = fixture().await;
    let bad = crate::apps::native_pin::PinConfig {
        endpoint: fx.cfg.endpoint.clone(),
        bucket: fx.cfg.bucket.clone(),
        prefix: "recovery".to_string(),
        region: fx.cfg.region.clone(),
        keys: crate::apps::export::store::Keys::new("pin-access", "pin-secret", None),
    };
    let ctx = MoveContext {
        pin: Some(PinMoveContext {
            config: &bad,
            store: &fx.pin_store,
            secrets_key: &fx.secrets_key,
        }),
        ..context(&fx)
    };
    let mut app = fx.app.clone();
    let error = move_app(ctx, &mut app, &request()).await.unwrap_err();
    assert!(
        matches!(
            error,
            MoveError::Pin(crate::apps::native_pin::PinError::ArtifactOverlap { .. })
        ),
        "{error}"
    );
    let op = latest_operation(&fx).await;
    assert_eq!(op.phase, Phase::Started);
    assert!(op.fence_epoch.is_none());
    assert!(op.stop_requested_at.is_none());
    let snap = fx.server.fake.snapshot().await;
    assert_eq!(snap.create_calls, 0);
    assert_eq!(fx.pin_store.put_count(), 0);
}

#[tokio::test]
async fn a_pin_verification_failure_after_export_creates_no_destination_and_still_rolls_back() {
    let fx = fixture().await;
    let operation_id = uuid::Uuid::new_v4().to_string();
    let labels = artifact_labels(&fx.cfg);
    journal::create(
        &fx.pool,
        &NewOperation {
            app_id: &fx.app.id,
            destination: "artifact",
            dest_project_id: None,
            dest_labels: &labels,
            actor_uid: 1000,
            actor_host: "test",
        },
        Some(&operation_id),
    )
    .await
    .unwrap();
    // A foreign object with no recorded preflight makes the pin fail closed
    // after the certified export, before the held create can run.
    fx.pin_store
        .put_bytes(
            &format!("recovery/native-pin-v1/{SLUG}/{operation_id}/objects/foreign"),
            b"x",
            &[("content-type".to_string(), "text/plain".to_string())],
        )
        .await
        .unwrap();
    let request = MoveRequest {
        operation: Some(operation_id.clone()),
        expect_host: Some(HOST.to_string()),
    };
    let mut app = fx.app.clone();
    let error = run_with_stop(&fx, &mut app, &request).await.unwrap_err();
    assert!(
        matches!(
            error,
            MoveError::Pin(crate::apps::native_pin::PinError::Dirty { .. })
        ),
        "{error}"
    );
    let op = journal::get(&fx.pool, &operation_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(op.phase, Phase::Exported);
    assert!(op.dest_project_id.is_none());
    let snap = fx.server.fake.snapshot().await;
    assert_eq!(snap.create_calls, 0, "no held project may be created");
    assert!(snap.projects.is_empty());

    // Without a destination attempt this is still a legal native rollback.
    let current = crate::apps::get_by_slug(&fx.pool, SLUG)
        .await
        .unwrap()
        .unwrap();
    let report = rollback_move(
        RollbackContext { pool: &fx.pool },
        &current,
        Some(&operation_id),
    )
    .await
    .unwrap();
    assert_eq!(report.phase, Phase::RolledBack);
    assert_eq!(migration_state(&fx.pool, &fx.app.id).await, "none");
    let snap = fx.server.fake.snapshot().await;
    assert_eq!(snap.delete_calls, 0);
    assert!(snap.projects.is_empty());
}

#[tokio::test]
async fn a_failed_held_create_replays_the_same_pin_then_creates_once() {
    let fx = fixture().await;
    fx.server.fake.fail_next_creates(1).await;
    let mut app = fx.app.clone();
    let error = run_with_stop(&fx, &mut app, &request()).await.unwrap_err();
    assert!(matches!(error, MoveError::Platform(_)), "{error}");
    let op = latest_operation(&fx).await;
    assert_eq!(op.phase, Phase::Exported);
    assert!(op.dest_project_id.is_none());
    let (detail, recorded_at) = pin_effect(&fx, &op.operation_id)
        .await
        .expect("the pin is recorded before the create attempt");
    let pins_before = fx.pin_store.memory_state().lock().unwrap().puts;
    assert!(pins_before > 0);

    let mut current = crate::apps::get_by_slug(&fx.pool, SLUG)
        .await
        .unwrap()
        .unwrap();
    let report = move_app(
        context(&fx),
        &mut current,
        &MoveRequest {
            operation: Some(op.operation_id.clone()),
            expect_host: Some(HOST.to_string()),
        },
    )
    .await
    .unwrap();
    assert_eq!(report.phase, Phase::Completed);
    let (replayed_detail, replayed_at) = pin_effect(&fx, &op.operation_id)
        .await
        .expect("the pin locator remains");
    assert_eq!(replayed_detail, detail, "the same pin locator is replayed");
    assert_eq!(
        replayed_at, recorded_at,
        "the recorded effect is not rewritten"
    );
    assert_eq!(
        fx.pin_store.memory_state().lock().unwrap().puts,
        pins_before,
        "a pin replay verifies the stored objects instead of copying again"
    );
    let snap = fx.server.fake.snapshot().await;
    assert_eq!(snap.create_calls, 2, "one failed attempt plus one replay");
    assert_eq!(snap.projects.len(), 1);
}

#[tokio::test]
async fn a_foreign_live_owner_blocks_the_move_before_the_pin_or_create() {
    let fx = fixture().await;
    let operation_id = uuid::Uuid::new_v4().to_string();
    let labels = artifact_labels(&fx.cfg);
    journal::create(
        &fx.pool,
        &NewOperation {
            app_id: &fx.app.id,
            destination: "artifact",
            dest_project_id: None,
            dest_labels: &labels,
            actor_uid: 1000,
            actor_host: "test",
        },
        Some(&operation_id),
    )
    .await
    .unwrap();
    let foreign = journal::claim(
        &fx.pool,
        &operation_id,
        "foreign-live",
        Duration::from_secs(300),
    )
    .await
    .unwrap();
    let mut app = fx.app.clone();
    let error = move_app(
        context(&fx),
        &mut app,
        &MoveRequest {
            operation: Some(operation_id.clone()),
            expect_host: Some(HOST.to_string()),
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(error, MoveError::Claim(ClaimError::Held { .. })),
        "{error}"
    );
    let op = journal::get(&fx.pool, &operation_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(op.phase, Phase::Started);
    assert!(op.fence_epoch.is_none());
    assert!(op.stop_requested_at.is_none());
    let snap = fx.server.fake.snapshot().await;
    assert_eq!(snap.create_calls, 0);
    assert_eq!(fx.pin_store.put_count(), 0);
    journal::release_claim(&fx.pool, &operation_id, &foreign)
        .await
        .unwrap();
}

async fn exported_and_pinned(fx: &Fixture) -> Operation {
    let limits = limits();
    let future = export_native_app(export_context(fx, &limits), &fx.app, &fx.cfg, None);
    let (result, ()) = tokio::join!(future, complete_stop(&fx.pool, &fx.app.id, Some(0)));
    result.unwrap();
    let op = latest_operation(fx).await;
    assert_eq!(op.phase, Phase::Exported);
    let destination = fx.pin.view();
    crate::apps::native_pin::pin_native_app(
        crate::apps::native_pin::PinContext {
            pool: &fx.pool,
            source_store: &fx.source,
            git: &fx.git,
            secrets_key: &fx.secrets_key,
            spool_dir: &fx.spool,
        },
        &fx.app,
        &destination,
        &fx.pin_store,
        &op.operation_id,
    )
    .await
    .unwrap();
    op
}

#[tokio::test]
async fn an_exact_operation_lost_create_response_resumes_without_recreating() {
    let fx = fixture().await;
    let op = exported_and_pinned(&fx).await;
    let seeded = fx
        .server
        .fake
        .seed_project_with_labels(
            SLUG,
            "held",
            BTreeMap::from([
                ("outer.owner".to_string(), fx.app.owner_id.clone()),
                ("outer.app".to_string(), fx.app.id.clone()),
                ("outer.move".to_string(), op.operation_id.clone()),
            ]),
        )
        .await;
    let pins_before = fx.pin_store.memory_state().lock().unwrap().puts;
    let mut app = crate::apps::get_by_slug(&fx.pool, SLUG)
        .await
        .unwrap()
        .unwrap();
    let report = move_app(
        context(&fx),
        &mut app,
        &MoveRequest {
            operation: Some(op.operation_id.clone()),
            expect_host: Some(HOST.to_string()),
        },
    )
    .await
    .unwrap();
    assert_eq!(report.phase, Phase::Completed);
    assert_eq!(
        report.destination_project_id.as_deref(),
        Some(seeded.as_str()),
        "the exact outer.move project is adopted"
    );
    let snap = fx.server.fake.snapshot().await;
    assert_eq!(snap.create_calls, 0, "no second destination is created");
    assert_eq!(snap.import_paths, vec![seeded.clone()]);
    assert_eq!(
        snap.projects.get(&seeded).unwrap().state,
        "active",
        "the adopted project is activated, not hijacked"
    );
    assert_eq!(
        fx.pin_store.memory_state().lock().unwrap().puts,
        pins_before,
        "the same pin is verified rather than copied again"
    );
    assert!(
        pin_effect(&fx, &op.operation_id).await.is_some(),
        "the job still records the verified pin manifest"
    );
}

async fn assert_unbound_same_owner_and_slug_is_refused(bound: Option<&str>) {
    let fx = fixture().await;
    let op = exported_and_pinned(&fx).await;
    let mut labels = BTreeMap::from([
        ("outer.owner".to_string(), fx.app.owner_id.clone()),
        ("outer.app".to_string(), fx.app.id.clone()),
    ]);
    if let Some(other) = bound {
        labels.insert("outer.move".to_string(), other.to_string());
    }
    let seeded = fx
        .server
        .fake
        .seed_project_with_labels(SLUG, "held", labels)
        .await;
    let pins_before = fx.pin_store.memory_state().lock().unwrap().puts;
    let mut app = crate::apps::get_by_slug(&fx.pool, SLUG)
        .await
        .unwrap()
        .unwrap();
    let error = move_app(
        context(&fx),
        &mut app,
        &MoveRequest {
            operation: Some(op.operation_id.clone()),
            expect_host: Some(HOST.to_string()),
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(error, MoveError::DestinationUnbound { .. }),
        "{error}"
    );
    let snap = fx.server.fake.snapshot().await;
    assert_eq!(snap.create_calls, 0, "a duplicate slug is never created");
    assert_eq!(snap.import_calls, 0, "the other project is never imported");
    assert_eq!(
        snap.projects.get(&seeded).unwrap().state,
        "held",
        "the other project is left untouched"
    );
    assert_eq!(
        fx.pin_store.memory_state().lock().unwrap().puts,
        pins_before
    );
    let stored = latest_operation(&fx).await;
    assert!(stored.dest_project_id.is_none());
}

#[tokio::test]
async fn a_same_owner_and_slug_project_bound_to_another_move_is_never_adopted() {
    assert_unbound_same_owner_and_slug_is_refused(Some("another-operation")).await;
}

#[tokio::test]
async fn a_same_owner_and_slug_project_without_a_move_label_is_never_adopted() {
    assert_unbound_same_owner_and_slug_is_refused(None).await;
}
