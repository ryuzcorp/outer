//! Test-only thin Noite `/api/v1` double.
//!
//! It stores what Outer writes and reads it back: projects with labels
//! and idempotent creates, file trees per commit (opaque 40-hex ids),
//! one compare-and-swap guard shared by every mutating git path (so
//! multi-step flows can detect a moved head), draft refs, promote,
//! rollback, tree/file/history reads over the stored trees, deployment
//! attempts per surface (production attempts queue `serving` the moment
//! `main` moves), preview targets, build-only runs, env/secrets, domains,
//! limits/state/settings, look-tokens, and the canned hosted metrics
//! reads. Unknown project ids auto-vivify as empty projects. Everything
//! else answers scripted replies the test queued (search matches, commit
//! detail files+patch, diff files+patch, D1/R2/DO pages, logs, errors):
//! unmatched calls get a documented empty default, so a missing script
//! fails loudly in the test's own assertions, not in the double.
//!
//! Deliberately NOT re-implemented here (Noite owns these; the live
//! contract suite in `crates/outer/tests/noite_*.rs` covers them against
//! the real image): commit edit/merge semantics (tests script coded
//! refusals through `fail_next_commit`), diff/patch generation, search
//! matching and shape validation, archive scope checks, D1/R2/DO engines,
//! D1 snapshots, and usage maths.
//!
//! `McpState::for_tests` spawns one of these per test state (on its own
//! runtime thread) so tool/console tests exercise the hosted paths end
//! to end without a live Noite; the `noite_mcp_stage_ship_round_trip`
//! test stays the live contract check.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{delete, get, patch, post};
use axum::{Json, Router};
use base64::Engine as _;
use serde_json::{json, Value};

/// Fallback sha for deploy triggers that name no commit.
pub(crate) const SEED_SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn now_iso() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

fn err(status: StatusCode, code: &str, message: &str) -> axum::response::Response {
    (status, Json(json!({"code": code, "message": message}))).into_response()
}

fn not_found(message: &str) -> axum::response::Response {
    err(StatusCode::NOT_FOUND, "not_found", message)
}

/// One scripted commit refusal: `(status, code, message, details)`.
type CommitRefusal = (u16, String, String, Option<Value>);

/// A typed `tip_moved` refusal: the CAS loser names the ref, its current
/// tip and the expected one, so the client retries without re-reading.
fn tip_moved(refname: &str, current: &str, expected: &str) -> axum::response::Response {
    let details = json!({
        "kind": "tip_moved",
        "ref": refname,
        "current": current,
        "expected": expected,
    });
    (
        StatusCode::CONFLICT,
        Json(json!({
            "code": "tip_moved",
            "message": format!("tip moved: {refname} is {current}, expected {expected}"),
            "details": details,
        })),
    )
        .into_response()
}

/// The one compare-and-swap guard every mutating git path shares: when
/// the caller names the tip it built on (`parent`), the write lands only
/// if that tip is still current. A `None` current ref (a fresh draft id)
/// passes — the caller built on content, not on a tip that could have
/// moved. Multi-step flows (ship, promote) need this to detect a moved
/// head; everything else about the server's merge semantics is Noite's
/// suite's.
fn cas_tip(
    refname: &str,
    parent: Option<&str>,
    current: Option<&str>,
) -> Option<axum::response::Response> {
    if let (Some(expected), Some(actual)) = (parent, current) {
        if expected != actual {
            return Some(tip_moved(refname, actual, expected));
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Opaque 40-hex wire ids (the shape, not git object ids).
// ---------------------------------------------------------------------------

/// Opaque 40-hex ids (the wire shape, not git object ids): five FNV-1a
/// lanes over the input, so short prefixes resolve distinctly like the
/// agents' quoted shas. Commits mix in a sequence number so two identical
/// trees still land distinct ids; blobs are content-keyed so identical
/// files share a pin.
fn id40(input: &[u8], salt: u64) -> String {
    let mut out = String::with_capacity(40);
    for lane in 0..5u64 {
        let mut h: u64 =
            0xcbf29ce4842225a5 ^ salt.wrapping_add(lane.wrapping_mul(0x9e3779b97f4a7c15));
        for &b in input {
            h ^= b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        out.push_str(&format!("{:08x}", (h >> 32) as u32));
    }
    out
}

fn is_binary(bytes: &[u8]) -> bool {
    bytes.contains(&0) || std::str::from_utf8(bytes).is_err()
}

/// The stable pin for these bytes: identical files share an id.
fn blob_id(bytes: &[u8]) -> String {
    id40(bytes, 0x9e3779b97f4a7c15)
}

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct CommitRec {
    sha: String,
    parents: Vec<String>,
    author_name: String,
    author_email: String,
    authored_at: i64,
    message: String,
    tree: BTreeMap<String, Vec<u8>>,
}

#[derive(Clone)]
struct DeployRec {
    id: String,
    sha: String,
    status: String,
    source_ref: String,
    target_id: String,
    /// Deterministic stand-ins for the beta.28 `createdAt`/`startedAt`/
    /// `finishedAt`/`durationMs` timing (millis): the attempt index spaces
    /// creations a minute apart; `createdAt` always rides; queued attempts
    /// omit the rest; in-flight attempts carry only `startedAt`; terminal
    /// attempts close five seconds later with a five-second duration.
    created_at_ms: i64,
    started_at_ms: Option<i64>,
    finished_at_ms: Option<i64>,
    duration_ms: Option<i64>,
}

/// A status with no terminal reading: the stub leaves its attempt open.
fn deploy_in_flight(status: &str) -> bool {
    matches!(
        status,
        "queued" | "building" | "checking" | "staging" | "migrating" | "activating" | "deploying"
    )
}

fn deploy_timestamps(index: usize, status: &str) -> (i64, Option<i64>, Option<i64>, Option<i64>) {
    let created = 1_700_000_000_000 + index as i64 * 60_000;
    if status == "queued" {
        return (created, None, None, None);
    }
    let started = created + 1_000;
    if deploy_in_flight(status) {
        return (created, Some(started), None, None);
    }
    (created, Some(started), Some(created + 5_000), Some(5_000))
}

/// One deterministic millis stamp as the wire's ISO-8601 string.
fn iso_stamp(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|moment| moment.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .unwrap_or_default()
}

#[derive(Clone)]
struct BuildRec {
    id: String,
    sha: String,
    status: String,
    log: String,
    script_name: Option<String>,
    script_status: Option<String>,
}

#[derive(Clone)]
struct EnvRec {
    name: String,
    value: String,
    secret: bool,
    updated_at: String,
}

#[derive(Clone)]
struct DomainRec {
    hostname: String,
    status: String,
    verified_at: Option<String>,
    token: String,
}

struct Project {
    id: String,
    slug: String,
    labels: HashMap<String, String>,
    commits: HashMap<String, CommitRec>,
    main_tip: Option<String>,
    serving_sha: Option<String>,
    drafts: HashMap<String, String>,
    deployments: Vec<DeployRec>,
    previews: HashMap<String, String>, // target_id -> source_ref
    builds: HashMap<String, BuildRec>,
    limits: Value,
    state: String,
    browser_telemetry: bool,
    env: Vec<EnvRec>,
    domains: Vec<DomainRec>,
}

impl Project {
    fn new(id: String, slug: String, labels: HashMap<String, String>) -> Self {
        Self {
            id,
            slug,
            labels,
            commits: HashMap::new(),
            main_tip: None,
            serving_sha: None,
            drafts: HashMap::new(),
            deployments: Vec::new(),
            previews: HashMap::new(),
            builds: HashMap::new(),
            limits: json!({
                "monthlyCap": 0,
                "logRetentionDays": 1,
                "backupsKeep": 3,
                "sleepAfterS": 900,
                "indexPolicy": "noindex"
            }),
            state: "active".to_string(),
            browser_telemetry: true,
            env: Vec::new(),
            domains: Vec::new(),
        }
    }

    fn resolve(&self, rev: Option<&str>) -> Option<String> {
        let rev = rev?;
        if self.commits.contains_key(rev) {
            return Some(rev.to_string());
        }
        match rev {
            "main" | "HEAD" | "refs/heads/main" => return self.main_tip.clone(),
            _ => {}
        }
        if let Some(draft) = rev.strip_prefix("refs/drafts/") {
            return self.drafts.get(draft).cloned();
        }
        if let Some(sha) = self.drafts.get(rev) {
            return Some(sha.clone());
        }
        if rev.len() >= 4 {
            let hits: Vec<&String> = self
                .commits
                .keys()
                .filter(|sha| sha.starts_with(rev))
                .collect();
            if hits.len() == 1 {
                return Some(hits[0].clone());
            }
        }
        None
    }

    fn queue_deploy(&mut self, sha: &str, source_ref: &str, target_id: &str) -> String {
        let id = format!("dep-{}", self.deployments.len() + 1);
        let (created_at_ms, started_at_ms, finished_at_ms, duration_ms) =
            deploy_timestamps(self.deployments.len(), "serving");
        self.deployments.push(DeployRec {
            id: id.clone(),
            sha: sha.to_string(),
            status: "serving".to_string(),
            source_ref: source_ref.to_string(),
            target_id: target_id.to_string(),
            created_at_ms,
            started_at_ms,
            finished_at_ms,
            duration_ms,
        });
        id
    }

    fn queue_production(&mut self, sha: &str) -> String {
        self.serving_sha = Some(sha.to_string());
        self.queue_deploy(sha, "production", "prod")
    }
}

#[derive(Default)]
struct Inner {
    projects: HashMap<String, Project>,
    idem_projects: HashMap<String, String>,
    next_project: usize,
    clock: i64,
    /// Sequence mixed into fresh commit ids so identical trees land
    /// distinct shas.
    next_id: u64,
}

impl Inner {
    fn project_or_create(&mut self, id: &str) -> &mut Project {
        self.projects
            .entry(id.to_string())
            .or_insert_with(|| Project::new(id.to_string(), id.to_string(), HashMap::new()))
    }

    fn tick(&mut self) -> i64 {
        if self.clock == 0 {
            self.clock = 1_700_000_000;
        }
        self.clock += 1;
        self.clock
    }

    /// One fresh opaque commit id (see `id40`).
    fn fresh_id(&mut self) -> String {
        self.next_id += 1;
        id40(&self.next_id.to_be_bytes(), 0)
    }
}

/// One grant minted through the stub: its bearer, project and scopes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MintedGrant {
    pub(crate) bearer: String,
    pub(crate) project_id: String,
    pub(crate) scopes: Vec<String>,
}

/// One scripted search reply: the tip sha plus the wire `matches` entries
/// (`{path, line, text, context}`) the test wants back. Matching itself is
/// the server's job (covered live); tests assert the request Outer sent
/// and how Outer maps the reply.
#[derive(Debug, Clone, Default)]
pub(crate) struct ScriptedSearch {
    pub(crate) sha: String,
    pub(crate) hits: Vec<Value>,
    pub(crate) truncated: bool,
}

/// One scripted reply for any other route: matched by method plus path
/// prefix, consumed FIFO. Tests script exactly the replies their flow
/// needs; anything unmatched gets the handler's documented default so a
/// missing script fails loudly in the test's own assertions, not in the
/// double.
#[derive(Debug, Clone)]
pub(crate) struct ScriptedReply {
    pub(crate) method: String,
    pub(crate) path: String,
    pub(crate) status: u16,
    pub(crate) body: Value,
}

/// What the create path and tests did against the stub.
#[derive(Default)]
pub(crate) struct StubState {
    projects_created: AtomicUsize,
    commits: AtomicUsize,
    deleted: tokio::sync::Mutex<Vec<String>>,
    fail_commits: AtomicBool,
    /// Canned commit refusals, consumed in order: tests script Noite's
    /// coded refusals here instead of the stub re-implementing the
    /// server's edit semantics. The edit ops themselves (`edits`,
    /// `lineEdits`, `inserts`, `patch`) are never applied — Noite's suite
    /// owns those semantics.
    commit_refusals: tokio::sync::Mutex<Vec<CommitRefusal>>,
    /// Every commits body the stub received, in order: tests assert the
    /// request shape (ops plus `expectBlob` pins) Outer sends.
    commit_bodies: tokio::sync::Mutex<Vec<Value>>,
    fail_observe: AtomicBool,
    observe_queries: tokio::sync::Mutex<Vec<String>>,
    diff_queries: tokio::sync::Mutex<Vec<String>>,
    search_scripts: tokio::sync::Mutex<VecDeque<ScriptedSearch>>,
    search_queries: tokio::sync::Mutex<Vec<String>>,
    /// Generic scripted replies, matched by method plus path prefix.
    scripts: tokio::sync::Mutex<Vec<ScriptedReply>>,
    pause_next_project: AtomicBool,
    project_reached: tokio::sync::Notify,
    project_release: tokio::sync::Notify,
    /// `(project id, authorization, body)` per look-token mint, in order.
    look_mints: tokio::sync::Mutex<Vec<(String, String, String)>>,
    next_grant: AtomicUsize,
    /// Grants minted through `/api/v1/grants`, in order.
    grants: tokio::sync::Mutex<Vec<MintedGrant>>,
    /// Every instance-mail body received through `/api/v1/email/send`, in
    /// order.
    sent_emails: tokio::sync::Mutex<Vec<Value>>,
    inner: tokio::sync::Mutex<Inner>,
}

impl StubState {
    /// How many project-create requests the stub served.
    pub(crate) fn projects_created(&self) -> usize {
        self.projects_created.load(Ordering::SeqCst)
    }

    /// How many new commits it landed (idempotent replays excluded).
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

    /// Every grant minted through `/api/v1/grants`, in order.
    pub(crate) async fn minted_grants(&self) -> Vec<MintedGrant> {
        self.grants.lock().await.clone()
    }

    /// Every instance-mail body received through `/api/v1/email/send`, in
    /// order.
    pub(crate) async fn sent_emails(&self) -> Vec<Value> {
        self.sent_emails.lock().await.clone()
    }

    /// Make the next commit fail, so the create's seed-failure cleanup runs.
    pub(crate) fn fail_commits(&self) {
        self.fail_commits.store(true, Ordering::SeqCst);
    }

    /// Script one commit refusal `(status, code, message, details)`,
    /// consumed by the next commit call: the test pins how Outer maps
    /// Noite's coded refusal without the stub re-implementing the
    /// server's semantics.
    pub(crate) async fn fail_next_commit(
        &self,
        status: u16,
        code: &str,
        message: &str,
        details: Option<Value>,
    ) {
        self.commit_refusals.lock().await.push((
            status,
            code.to_string(),
            message.to_string(),
            details,
        ));
    }

    /// Every commits body the stub received, in order.
    pub(crate) async fn commit_bodies(&self) -> Vec<Value> {
        self.commit_bodies.lock().await.clone()
    }

    /// Make the hosted log/metrics reads fail with a 500.
    pub(crate) fn fail_observe(&self) {
        self.fail_observe.store(true, Ordering::SeqCst);
    }

    /// Every `logs/entries` + `metrics/summary` raw query string, in order.
    pub(crate) async fn observe_queries(&self) -> Vec<String> {
        self.observe_queries.lock().await.clone()
    }

    /// Every `diff` raw query string, in order: tests assert Outer asks
    /// two-dot mode without pinning merge-base behavior.
    pub(crate) async fn diff_queries(&self) -> Vec<String> {
        self.diff_queries.lock().await.clone()
    }

    /// Queue one search reply, consumed by the next search call in order.
    pub(crate) async fn script_search(&self, reply: ScriptedSearch) {
        self.search_scripts.lock().await.push_back(reply);
    }

    /// Queue one reply for `method` + path prefix, consumed FIFO by the
    /// first matching call. Anything unmatched gets the handler's
    /// documented default.
    pub(crate) async fn script(&self, method: &str, path: &str, status: u16, body: Value) {
        self.scripts.lock().await.push(ScriptedReply {
            method: method.to_string(),
            path: path.to_string(),
            status,
            body,
        });
    }

    /// Pop the first reply queued for `method` + path prefix, if any.
    async fn pop_script(&self, method: &str, path: &str) -> Option<(u16, Value)> {
        let mut scripts = self.scripts.lock().await;
        let at = scripts
            .iter()
            .position(|s| s.method == method && path.starts_with(s.path.as_str()))?;
        let reply = scripts.remove(at);
        Some((reply.status, reply.body))
    }

    /// Every search raw query string, in order: tests assert the options
    /// Outer sent without pinning the server's matching.
    pub(crate) async fn search_queries(&self) -> Vec<String> {
        self.search_queries.lock().await.clone()
    }

    /// Let commits succeed again (a retry after a failed create).
    pub(crate) fn allow_commits(&self) {
        self.fail_commits.store(false, Ordering::SeqCst);
    }

    /// Hold the next project create inside its handler.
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

    /// Create an empty project with this id (a row that names a hosted
    /// project the test never provisioned through the API).
    pub(crate) async fn seed_project(&self, project_id: &str) {
        self.inner.lock().await.project_or_create(project_id);
    }

    /// Seed or update one env row (`updated_at` is an ISO-8601 string).
    pub(crate) async fn seed_env(
        &self,
        project_id: &str,
        name: &str,
        value: &str,
        secret: bool,
        updated_at: &str,
    ) {
        let mut inner = self.inner.lock().await;
        let project = inner.project_or_create(project_id);
        if let Some(e) = project.env.iter_mut().find(|e| e.name == name) {
            e.value = value.to_string();
            e.secret = secret;
            e.updated_at = updated_at.to_string();
        } else {
            project.env.push(EnvRec {
                name: name.to_string(),
                value: value.to_string(),
                secret,
                updated_at: updated_at.to_string(),
            });
        }
    }

    /// Whether a project with this id currently exists in the stub.
    pub(crate) async fn has_project(&self, project_id: &str) -> bool {
        self.inner.lock().await.projects.contains_key(project_id)
    }

    /// Seed one production deployment attempt with an explicit status
    /// (e.g. a `failed` row for the console retry tests). Returns the
    /// attempt id.
    pub(crate) async fn seed_deploy(&self, project_id: &str, sha: &str, status: &str) -> String {
        let mut inner = self.inner.lock().await;
        let project = inner.project_or_create(project_id);
        let id = format!("dep-{}", project.deployments.len() + 1);
        let (created_at_ms, started_at_ms, finished_at_ms, duration_ms) =
            deploy_timestamps(project.deployments.len(), status);
        project.deployments.push(DeployRec {
            id: id.clone(),
            sha: sha.to_string(),
            status: status.to_string(),
            source_ref: "production".to_string(),
            target_id: "prod".to_string(),
            created_at_ms,
            started_at_ms,
            finished_at_ms,
            duration_ms,
        });
        id
    }

    /// `(attempt id, sha, status)` for a project's production attempts,
    /// newest first (the console retry tests use it to prove a retry
    /// queued a NEW attempt instead of replaying the failed one).
    pub(crate) async fn deploy_attempts(&self, project_id: &str) -> Vec<(String, String, String)> {
        let inner = self.inner.lock().await;
        inner
            .projects
            .get(project_id)
            .map(|p| {
                p.deployments
                    .iter()
                    .rev()
                    .map(|d| (d.id.clone(), d.sha.clone(), d.status.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Seed or update one domain claim on a project.
    pub(crate) async fn seed_domain(&self, project_id: &str, hostname: &str, status: &str) {
        let mut inner = self.inner.lock().await;
        let project = inner.project_or_create(project_id);
        if let Some(d) = project.domains.iter_mut().find(|d| d.hostname == hostname) {
            d.status = status.to_string();
            if status == "verified" {
                d.verified_at = Some(now_iso());
            }
        } else {
            project.domains.push(DomainRec {
                hostname: hostname.to_string(),
                status: status.to_string(),
                verified_at: (status == "verified").then(now_iso),
                token: format!("stub-txt-{hostname}"),
            });
        }
    }

    /// `(name, updated_at)` per env row on a project.
    pub(crate) async fn env_rows(&self, project_id: &str) -> Vec<(String, String)> {
        let inner = self.inner.lock().await;
        inner
            .projects
            .get(project_id)
            .map(|p| {
                p.env
                    .iter()
                    .map(|e| (e.name.clone(), e.updated_at.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// The state behind a spawned stub base URL, so tests that only hold an
/// `McpState` can still seed the stub its client points at.
static REGISTRY: std::sync::LazyLock<std::sync::Mutex<HashMap<String, Arc<StubState>>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

pub(crate) fn lookup(base: &str) -> Option<Arc<StubState>> {
    REGISTRY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(base.trim_end_matches('/'))
        .cloned()
}

fn register(base: &str, state: &Arc<StubState>) {
    REGISTRY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(base.trim_end_matches('/').to_string(), state.clone());
}

/// A running stub: its base URL and recorded state.
pub(crate) struct NoiteStub {
    pub(crate) base: String,
    pub(crate) state: Arc<StubState>,
}

fn router(state: Arc<StubState>) -> Router {
    Router::new()
        .route("/ready", get(|| async { Json(json!({})) }))
        .route("/api/v1/grants", post(grant))
        .route("/api/v1/projects", post(create_project).get(list_projects))
        .route("/api/v1/email/send", post(send_email))
        .route(
            "/api/v1/projects/{id}",
            get(get_project).patch(patch_project).delete(delete_project),
        )
        .route("/api/v1/projects/{id}/labels", patch(patch_labels))
        .route(
            "/api/v1/projects/{id}/limits",
            get(get_limits).put(put_limits).patch(patch_project),
        )
        .route("/api/v1/projects/{id}/state", get(get_state).put(put_state))
        .route(
            "/api/v1/projects/{id}/settings",
            get(get_settings).patch(patch_settings),
        )
        .route("/api/v1/projects/{id}/look-tokens", post(mint_look_token))
        .route("/api/v1/projects/{id}/tree", get(tree))
        .route("/api/v1/projects/{id}/files/{*path}", get(read_file))
        .route("/api/v1/projects/{id}/search", get(search))
        .route("/api/v1/projects/{id}/history", get(history))
        .route("/api/v1/projects/{id}/commits", post(commit))
        .route("/api/v1/projects/{id}/commits/{sha}", get(commit_detail))
        .route("/api/v1/projects/{id}/diff", get(diff))
        .route("/api/v1/projects/{id}/archives", post(archive))
        .route("/api/v1/projects/{id}/promote", post(promote))
        .route("/api/v1/projects/{id}/rollback", post(rollback))
        .route("/api/v1/projects/{id}/drafts/{draft}", delete(delete_draft))
        .route(
            "/api/v1/projects/{id}/deployments",
            get(list_deployments).post(trigger_deploy),
        )
        .route(
            "/api/v1/projects/{id}/deployments/{dep}",
            get(get_deployment),
        )
        .route(
            "/api/v1/projects/{id}/deployments/{dep}/log",
            get(deployment_log),
        )
        .route("/api/v1/projects/{id}/targets", get(targets))
        .route("/api/v1/projects/{id}/previews", post(preview_create))
        .route(
            "/api/v1/projects/{id}/previews/{target}",
            delete(preview_delete),
        )
        .route("/api/v1/projects/{id}/builds", post(build_create))
        .route("/api/v1/projects/{id}/builds/{build}", get(build_get))
        .route("/api/v1/projects/{id}/builds/{build}/log", get(build_log))
        .route("/api/v1/projects/{id}/env", get(list_env).post(set_env))
        .route("/api/v1/projects/{id}/env/{name}", delete(delete_env))
        .route(
            "/api/v1/projects/{id}/domains",
            get(list_domains).post(add_domain),
        )
        .route("/api/v1/projects/{id}/domains/verify", post(verify_domain))
        .route(
            "/api/v1/projects/{id}/domains/{host}",
            delete(remove_domain),
        )
        .route("/api/v1/projects/{id}/logs/entries", get(log_entries))
        .route(
            "/api/v1/projects/{id}/metrics/summary",
            get(metrics_summary),
        )
        .route(
            "/api/v1/projects/{id}/errors",
            get(errors_overview).patch(errors_triage),
        )
        .route("/api/v1/projects/{id}/errors/{fp}", get(error_detail))
        .route("/api/v1/projects/{id}/data/d1", get(d1_databases))
        .route("/api/v1/projects/{id}/data/d1/{db}/tables", get(d1_tables))
        .route(
            "/api/v1/projects/{id}/data/d1/{db}/tables/{table}/rows",
            post(d1_rows),
        )
        .route("/api/v1/projects/{id}/data/d1/{db}/write", post(d1_write))
        .route(
            "/api/v1/projects/{id}/data/d1/{db}/delete-rows",
            post(d1_delete_rows),
        )
        .route("/api/v1/projects/{id}/data/d1/{db}/query", post(d1_query))
        .route("/api/v1/projects/{id}/data/r2", get(r2_buckets))
        .route("/api/v1/projects/{id}/data/r2/{bucket}", get(r2_list))
        .route(
            "/api/v1/projects/{id}/data/r2/{bucket}/object",
            get(r2_file).put(r2_upload),
        )
        .route(
            "/api/v1/projects/{id}/data/r2/{bucket}/object/raw",
            get(r2_raw),
        )
        .route(
            "/api/v1/projects/{id}/data/r2/{bucket}/delete",
            post(r2_delete),
        )
        .route("/api/v1/projects/{id}/data/do", get(do_classes))
        .route("/api/v1/projects/{id}/data/do/{class}", get(do_instances))
        .route("/stub-archive/{id}/{sha}", get(archive_bytes))
        .fallback(not_found_json)
        .layer(axum::extract::DefaultBodyLimit::max(64 * 1024 * 1024))
        .with_state(state)
}

/// Spawn the stub on a loopback port and return its base URL.
pub(crate) async fn spawn() -> NoiteStub {
    let state = Arc::new(StubState::default());
    let app = router(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind the noite stub");
    let addr = listener.local_addr().expect("stub addr");
    let base = format!("http://{addr}");
    register(&base, &state);
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    NoiteStub { base, state }
}

/// Spawn the stub from synchronous code (test-state constructors).
/// Inside a runtime (the usual test case) the server runs as a task on
/// it and dies with the test; outside one it gets a leaked
/// current-thread runtime thread.
pub(crate) fn spawn_sync() -> NoiteStub {
    let state = Arc::new(StubState::default());
    let app = router(state.clone());
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind the noite stub");
    listener
        .set_nonblocking(true)
        .expect("stub listener nonblocking");
    let addr = listener.local_addr().expect("stub addr");
    let base = format!("http://{addr}");
    register(&base, &state);
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => {
            handle.spawn(async move {
                let listener = tokio::net::TcpListener::from_std(listener).expect("stub listener");
                let _ = axum::serve(listener, app).await;
            });
        }
        Err(_) => {
            std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("stub runtime");
                rt.block_on(async move {
                    let listener =
                        tokio::net::TcpListener::from_std(listener).expect("stub listener");
                    let _ = axum::serve(listener, app).await;
                });
            });
        }
    }
    NoiteStub { base, state }
}

async fn not_found_json() -> axum::response::Response {
    not_found("stub: no such route")
}

/// A thin canned double for instance mail: records the body and answers
/// `{ok: true, messageId}`. Refusal mapping is covered against scripted
/// fakes in `auth::email`, not here.
async fn send_email(
    State(state): State<Arc<StubState>>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    state.sent_emails.lock().await.push(body);
    let n = state.sent_emails.lock().await.len();
    Json(json!({ "ok": true, "messageId": format!("stub-email-{n}") }))
}

async fn grant(State(state): State<Arc<StubState>>, Json(body): Json<Value>) -> impl IntoResponse {
    let project_id = body
        .get("projectId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let scopes: Vec<String> = body
        .get("scopes")
        .and_then(Value::as_array)
        .map(|scopes| {
            scopes
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let bearer = format!(
        "stub-bearer-{}",
        state.next_grant.fetch_add(1, Ordering::SeqCst) + 1
    );
    state.grants.lock().await.push(MintedGrant {
        bearer: bearer.clone(),
        project_id,
        scopes,
    });
    Json(json!({
        "bearer": bearer,
        "grantId": "g-1",
        "expiresAt": "2030-01-01T00:00:00Z"
    }))
}

// ---------------------------------------------------------------------------
// Projects
// ---------------------------------------------------------------------------

fn project_json(p: &Project) -> Value {
    json!({
        "id": p.id,
        "slug": p.slug,
        "labels": p.labels,
        "servingSha": p.serving_sha,
    })
}

async fn create_project(
    State(state): State<Arc<StubState>>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    if state.pause_next_project.swap(false, Ordering::SeqCst) {
        state.project_reached.notify_one();
        state.project_release.notified().await;
    }
    state.projects_created.fetch_add(1, Ordering::SeqCst);
    let slug = body
        .get("slug")
        .and_then(Value::as_str)
        .unwrap_or("hosted")
        .to_string();
    let labels: HashMap<String, String> = body
        .get("labels")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect()
        })
        .unwrap_or_default();
    let key = body
        .get("idempotencyKey")
        .and_then(Value::as_str)
        .map(str::to_string);
    let mut inner = state.inner.lock().await;
    if let Some(key) = &key {
        if let Some(id) = inner.idem_projects.get(key).cloned() {
            // Replay (possibly resurrecting a deleted project under the
            // same id, which the retry-after-failure path relies on).
            let project = inner.project_or_create(&id);
            if project.slug == id {
                project.slug = slug.clone();
            }
            for (k, v) in &labels {
                project.labels.entry(k.clone()).or_insert_with(|| v.clone());
            }
            let out = project_json(project);
            return (StatusCode::CREATED, Json(out)).into_response();
        }
    }
    inner.next_project += 1;
    let id = format!("h-{}", inner.next_project);
    if let Some(key) = &key {
        inner.idem_projects.insert(key.clone(), id.clone());
    }
    let project = Project::new(id.clone(), slug, labels);
    let out = project_json(&project);
    inner.projects.insert(id, project);
    (StatusCode::CREATED, Json(out)).into_response()
}

async fn list_projects(
    State(state): State<Arc<StubState>>,
    Query(query): Query<HashMap<String, String>>,
) -> axum::response::Response {
    let label = query.get("label").cloned().unwrap_or_default();
    let (lk, lv) = label.split_once('=').unwrap_or((&label, ""));
    let inner = state.inner.lock().await;
    let projects: Vec<Value> = inner
        .projects
        .values()
        .filter(|p| label.is_empty() || p.labels.get(lk).is_some_and(|v| v == lv))
        .map(project_json)
        .collect();
    Json(json!({"projects": projects})).into_response()
}

async fn get_project(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
) -> axum::response::Response {
    let inner = state.inner.lock().await;
    match inner.projects.get(&id) {
        Some(p) => Json(project_json(p)).into_response(),
        None => not_found("stub: no such project"),
    }
}

async fn patch_labels(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    if let Some(set) = body.get("set").and_then(Value::as_object) {
        for (k, v) in set {
            if let Some(s) = v.as_str() {
                project.labels.insert(k.clone(), s.to_string());
            }
        }
    }
    Json(json!({})).into_response()
}

async fn patch_project(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    // The limits PATCH fallback and plain project patches: merge labels if
    // present, otherwise accept and echo nothing.
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    if let Some(set) = body.get("set").and_then(Value::as_object) {
        for (k, v) in set {
            if let Some(s) = v.as_str() {
                project.labels.insert(k.clone(), s.to_string());
            }
        }
    }
    Json(json!({})).into_response()
}

async fn delete_project(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    if inner.projects.remove(&id).is_some() {
        drop(inner);
        state.deleted.lock().await.push(id);
        StatusCode::NO_CONTENT.into_response()
    } else {
        not_found("stub: no such project")
    }
}

// ---------------------------------------------------------------------------
// Settings cluster: limits / state / settings / env / domains / look-tokens
// ---------------------------------------------------------------------------

async fn get_limits(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    Json(inner.project_or_create(&id).limits.clone()).into_response()
}

async fn put_limits(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    project.limits = body.clone();
    Json(body).into_response()
}

fn state_json(p: &Project) -> Value {
    json!({"projectId": p.id, "state": p.state, "updatedAt": now_iso(), "updatedBy": "stub"})
}

async fn get_state(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    Json(state_json(inner.project_or_create(&id))).into_response()
}

async fn put_state(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    let new_state = body
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("active")
        .to_string();
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    project.state = new_state;
    Json(state_json(project)).into_response()
}

async fn get_settings(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    let on = inner.project_or_create(&id).browser_telemetry;
    Json(json!({"browserTelemetry": on})).into_response()
}

async fn patch_settings(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    if let Some(on) = body.get("browserTelemetry").and_then(Value::as_bool) {
        project.browser_telemetry = on;
    }
    Json(json!({"browserTelemetry": project.browser_telemetry})).into_response()
}

async fn mint_look_token(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: String,
) -> axum::response::Response {
    let auth = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    state.look_mints.lock().await.push((id.clone(), auth, body));
    {
        let mut inner = state.inner.lock().await;
        inner.project_or_create(&id);
    }
    Json(json!({
        "projectId": id,
        "token": "stub-look-token",
        "expiresAt": "2030-01-01T00:00:00Z"
    }))
    .into_response()
}

fn env_json(e: &EnvRec) -> Value {
    json!({"name": e.name, "secret": e.secret, "updatedAt": e.updated_at})
}

async fn list_env(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    let mut env = project.env.clone();
    env.sort_by(|a, b| a.name.cmp(&b.name));
    let rows: Vec<Value> = env.iter().map(env_json).collect();
    Json(rows).into_response()
}

async fn set_env(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    let name = body
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let value = body
        .get("value")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let secret = body.get("secret").and_then(Value::as_bool).unwrap_or(false);
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    let rec = EnvRec {
        name: name.clone(),
        value,
        secret,
        updated_at: now_iso(),
    };
    if let Some(existing) = project.env.iter_mut().find(|e| e.name == name) {
        *existing = rec;
    } else {
        project.env.push(rec);
    }
    let row = project.env.iter().find(|e| e.name == name).unwrap();
    Json(env_json(row)).into_response()
}

async fn delete_env(
    State(state): State<Arc<StubState>>,
    Path((id, name)): Path<(String, String)>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    inner.project_or_create(&id).env.retain(|e| e.name != name);
    Json(json!({})).into_response()
}

fn domain_json(d: &DomainRec) -> Value {
    json!({
        "hostname": d.hostname,
        "status": d.status,
        "verifiedAt": d.verified_at,
        "verificationToken": d.token,
    })
}

async fn list_domains(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    let rows: Vec<Value> = inner
        .project_or_create(&id)
        .domains
        .iter()
        .map(domain_json)
        .collect();
    Json(rows).into_response()
}

async fn add_domain(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    let hostname = body
        .get("hostname")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    if !project.domains.iter().any(|d| d.hostname == hostname) {
        project.domains.push(DomainRec {
            hostname: hostname.clone(),
            status: "pending".to_string(),
            verified_at: None,
            token: format!("stub-txt-{hostname}"),
        });
    }
    let rows: Vec<Value> = project.domains.iter().map(domain_json).collect();
    Json(rows).into_response()
}

async fn verify_domain(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    let hostname = body
        .get("hostname")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    if let Some(d) = project.domains.iter_mut().find(|d| d.hostname == hostname) {
        d.status = "verified".to_string();
        d.verified_at = Some(now_iso());
    }
    let rows: Vec<Value> = project.domains.iter().map(domain_json).collect();
    Json(rows).into_response()
}

async fn remove_domain(
    State(state): State<Arc<StubState>>,
    Path((id, host)): Path<(String, String)>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    project.domains.retain(|d| d.hostname != host);
    let rows: Vec<Value> = project.domains.iter().map(domain_json).collect();
    Json(rows).into_response()
}

// ---------------------------------------------------------------------------
// Git reads
// ---------------------------------------------------------------------------

/// Byte line count: split at `\n`, with a final unterminated line still
/// counted (empty content is 0). No byte budgets: Noite owns the caps
/// (covered live) and the double counts every text file.
fn count_lines(content: &[u8]) -> u64 {
    let newlines = content.iter().filter(|byte| **byte == b'\n').count() as u64;
    newlines + u64::from(!content.is_empty() && !content.ends_with(b"\n"))
}

async fn tree(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> axum::response::Response {
    let rev = query.get("ref").map(String::as_str);
    let prefix = query.get("prefix").cloned();
    let with_lines = query.get("lines").is_some_and(|value| value == "true");
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    let sha = project.resolve(rev.or(Some("main"))).filter(|_s| {
        // `ref` absent means head; an unborn repo 404s so materialize
        // reads an empty base.
        rev.is_some() || project.main_tip.is_some()
    });
    let Some(sha) = sha else {
        return not_found(
            &rev.map(|r| format!("unknown commit {r:?}"))
                .unwrap_or_else(|| "stub: unborn".to_string()),
        );
    };
    let Some(commit) = project.commits.get(&sha) else {
        return not_found("stub: unborn");
    };
    let files: Vec<Value> = commit
        .tree
        .iter()
        .filter(|(path, _)| match &prefix {
            None => true,
            Some(p) => {
                let p = p.strip_suffix('/').unwrap_or(p);
                path.as_str() == p || path.starts_with(&format!("{p}/"))
            }
        })
        .map(|(path, bytes)| {
            let lines = if with_lines && !bytes.contains(&0) {
                json!(count_lines(bytes))
            } else {
                Value::Null
            };
            json!({
                "path": path,
                "size": bytes.len(),
                "sha": blob_id(bytes),
                "mode": "100644",
                "lines": lines,
            })
        })
        .collect();
    Json(json!({"sha": sha, "files": files, "truncated": false})).into_response()
}

async fn read_file(
    State(state): State<Arc<StubState>>,
    Path((id, path)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
) -> axum::response::Response {
    let rev = query.get("ref").map(String::as_str);
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    let Some(sha) = project.resolve(rev.or(Some("main"))) else {
        return not_found(
            &rev.map(|r| format!("unknown commit {r:?}"))
                .unwrap_or_else(|| "stub: unborn".to_string()),
        );
    };
    let Some(commit) = project.commits.get(&sha) else {
        return not_found("stub: unborn");
    };
    let Some(bytes) = commit.tree.get(&path) else {
        return not_found(&format!("not found: {path}"));
    };
    let binary = is_binary(bytes);
    const READ_CAP: usize = 256 * 1024;
    let truncated = bytes.len() > READ_CAP;
    let visible = if truncated {
        &bytes[..READ_CAP]
    } else {
        bytes.as_slice()
    };
    let text = if binary {
        String::new()
    } else {
        String::from_utf8_lossy(visible).into_owned()
    };
    Json(json!({
        "sha": sha,
        "blob": blob_id(bytes),
        "size": bytes.len(),
        "truncated": truncated,
        "binary": binary,
        "text": text,
    }))
    .into_response()
}

async fn search(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    uri: axum::http::Uri,
) -> axum::response::Response {
    let rev = query.get("ref").cloned();
    // Repeated `paths=` keys: a HashMap keeps only the last, so collect
    // every value from the raw query string.
    let paths: Vec<String> = uri
        .query()
        .unwrap_or_default()
        .split('&')
        .filter_map(|pair| {
            let (k, v) = pair.split_once('=')?;
            (k == "paths").then(|| {
                percent_encoding::percent_decode_str(v)
                    .decode_utf8_lossy()
                    .into_owned()
            })
        })
        .collect();
    // Matching itself is the server's job (covered live): tests script
    // the reply they need and assert the request Outer sent. Coded
    // refusals (bad regex, bad globs) also ride scripts: the double owns
    // no validation.
    state
        .search_queries
        .lock()
        .await
        .push(format!("search query={query:?} paths={paths:?}"));
    if let Some((status, body)) = state.pop_script("GET", "search").await {
        return (
            StatusCode::from_u16(status).unwrap_or(StatusCode::OK),
            Json(body),
        )
            .into_response();
    }
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    let tip = project
        .resolve(rev.as_deref().or(Some("main")))
        .unwrap_or_default();
    let script = state.search_scripts.lock().await.pop_front();
    let (sha, hits, truncated) = match script {
        Some(reply) => (
            if reply.sha.is_empty() { tip } else { reply.sha },
            reply.hits,
            reply.truncated,
        ),
        None => (tip, Vec::new(), false),
    };
    Json(json!({
        "ref": rev.clone().unwrap_or_else(|| "HEAD".to_string()),
        "sha": sha,
        "matches": hits,
        "truncated": truncated,
    }))
    .into_response()
}

/// The stored message after its first blank line, matching Noite's
/// `subject` + `%b` summary split.
fn stored_body(message: &str) -> String {
    match message.split_once("\n\n") {
        Some((_, rest)) => rest.trim_start_matches('\n').to_string(),
        None => String::new(),
    }
}

fn summary_json(c: &CommitRec) -> Value {
    json!({
        "sha": c.sha,
        "parents": c.parents,
        "authorName": c.author_name,
        "authorEmail": c.author_email,
        "authoredAt": c.authored_at,
        "subject": c.message.lines().next().unwrap_or(""),
        "body": stored_body(&c.message),
    })
}

async fn history(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> axum::response::Response {
    let rev = query.get("ref").map(String::as_str);
    let at_path = query.get("path").cloned();
    let skip: usize = query.get("skip").and_then(|v| v.parse().ok()).unwrap_or(0);
    let limit: usize = query
        .get("limit")
        .and_then(|v| v.parse().ok())
        .unwrap_or(100);
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    let Some(tip) = project.resolve(rev.or(Some("main"))) else {
        return Json(json!({"commits": [], "nextSkip": null})).into_response();
    };
    // First-parent chain from the tip.
    let mut chain: Vec<String> = Vec::new();
    let mut cur = Some(tip);
    while let Some(sha) = cur {
        let Some(commit) = project.commits.get(&sha) else {
            break;
        };
        if let Some(p) = &at_path {
            let parent_tree: Option<&BTreeMap<String, Vec<u8>>> = commit
                .parents
                .first()
                .and_then(|par| project.commits.get(par))
                .map(|c| &c.tree);
            let before = parent_tree.and_then(|t| t.get(p));
            let after = commit.tree.get(p);
            if before == after {
                cur = commit.parents.first().cloned();
                continue;
            }
        }
        chain.push(sha.clone());
        cur = commit.parents.first().cloned();
    }
    let page: Vec<Value> = chain
        .iter()
        .skip(skip)
        .take(limit)
        .filter_map(|sha| project.commits.get(sha))
        .map(summary_json)
        .collect();
    let taken = page.len();
    let next_skip = if skip + taken < chain.len() {
        json!(skip + taken)
    } else {
        Value::Null
    };
    Json(json!({"commits": page, "nextSkip": next_skip})).into_response()
}

async fn commit_detail(
    State(state): State<Arc<StubState>>,
    Path((id, sha)): Path<(String, String)>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    let Some(commit) = project
        .commits
        .get(&sha)
        .or_else(|| {
            project
                .resolve(Some(&sha))
                .and_then(|s| project.commits.get(&s))
        })
        .cloned()
    else {
        return not_found(&format!("unknown commit {sha:?}"));
    };
    // The summary is real (message join, parents); files+patch are
    // scripted: diff generation is the server's job (covered live).
    let (files, patch) = match state.pop_script("GET", "commit-detail").await {
        Some((_, body)) => (
            body.get("files").cloned().unwrap_or_else(|| json!([])),
            body.get("patch").cloned().unwrap_or_else(|| json!("")),
        ),
        None => (json!([]), json!("")),
    };
    let body = stored_body(&commit.message);
    Json(json!({
        "commit": summary_json(&commit),
        "body": body,
        "files": files,
        "patch": patch,
        "truncated": false,
    }))
    .into_response()
}

async fn diff(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> axum::response::Response {
    let base = query.get("base").cloned().unwrap_or_default();
    let head = query.get("head").cloned().unwrap_or_default();
    state
        .diff_queries
        .lock()
        .await
        .push(format!("diff?{query:?}"));
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    let (Some(base_sha), Some(head_sha)) =
        (project.resolve(Some(&base)), project.resolve(Some(&head)))
    else {
        return not_found(&format!("unknown commit {base:?}..{head:?}"));
    };
    // Base/head resolution is real; files+patch are scripted: diff
    // generation is the server's job (covered live).
    let (files, patch) = match state.pop_script("GET", "diff").await {
        Some((_, body)) => (
            body.get("files").cloned().unwrap_or_else(|| json!([])),
            body.get("patch").cloned().unwrap_or_else(|| json!("")),
        ),
        None => (json!([]), json!("")),
    };
    Json(json!({
        "baseSha": base_sha,
        "headSha": head_sha,
        "files": files,
        "patch": patch,
        "truncated": false,
    }))
    .into_response()
}

// ---------------------------------------------------------------------------
// Commits, promote, rollback, archives
// ---------------------------------------------------------------------------

async fn commit(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    if state.fail_commits.load(Ordering::SeqCst) {
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "stub: commit failed",
        );
    }
    state.commit_bodies.lock().await.push(body.clone());
    let mut refusals = state.commit_refusals.lock().await;
    let refusal = if refusals.is_empty() {
        None
    } else {
        Some(refusals.remove(0))
    };
    drop(refusals);
    if let Some((status, code, message, details)) = refusal {
        let status = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST);
        let mut body = json!({"code": code, "message": message});
        if let Some(details) = details {
            body["details"] = details;
        }
        return (status, Json(body)).into_response();
    }
    // Idempotency keys are accepted but never replayed: the create path's
    // project-level replay is the only one a test relies on.
    let mut inner = state.inner.lock().await;
    let at = inner.tick();
    let sha = inner.fresh_id();
    let project = inner.project_or_create(&id);
    let message = body
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let author_name = body
        .pointer("/author/name")
        .and_then(Value::as_str)
        .unwrap_or("Outer")
        .to_string();
    let author_email = body
        .pointer("/author/email")
        .and_then(Value::as_str)
        .unwrap_or("outer@invalid")
        .to_string();
    let parent = body
        .get("parent")
        .and_then(Value::as_str)
        .map(str::to_string);
    let mode_draft = body
        .get("draft")
        .and_then(Value::as_str)
        .map(str::to_string);
    let copy_from = body
        .get("copyTreeFrom")
        .and_then(Value::as_str)
        .map(str::to_string);

    let (tree, parents): (BTreeMap<String, Vec<u8>>, Vec<String>) = if let Some(src) = &copy_from {
        let Some(src_sha) = project.resolve(Some(src)) else {
            return not_found("stub: copyTreeFrom not found");
        };
        if let Some(resp) = cas_tip(
            "refs/heads/main",
            parent.as_deref(),
            project.main_tip.as_deref(),
        ) {
            return resp;
        }
        let tree = project
            .commits
            .get(&src_sha)
            .map(|c| c.tree.clone())
            .unwrap_or_default();
        let parents = match &parent {
            Some(p) => vec![p.clone()],
            None => project.main_tip.clone().into_iter().collect(),
        };
        (tree, parents)
    } else if let Some(draft) = &mode_draft {
        let existing = project.drafts.get(draft).cloned();
        // For a fresh draft id `parent` is the content parent (the ship
        // rebase rebuild passes the moved main tip), so the guard passes
        // while the draft does not exist yet.
        if let Some(resp) = cas_tip(
            &format!("refs/drafts/{draft}"),
            parent.as_deref(),
            existing.as_deref(),
        ) {
            return resp;
        }
        let base_sha = parent
            .clone()
            .or(existing.clone())
            .or_else(|| project.main_tip.clone());
        let mut tree = base_sha
            .as_ref()
            .and_then(|s| project.commits.get(s))
            .map(|c| c.tree.clone())
            .unwrap_or_default();
        // No pin or shape checks: the server owns them. Tests script
        // refusals through `fail_next_commit`.
        if let Some(resp) = apply_puts(project, &mut tree, &body) {
            return resp;
        }
        let parents = base_sha.into_iter().collect();
        (tree, parents)
    } else {
        if let Some(resp) = cas_tip(
            "refs/heads/main",
            parent.as_deref(),
            project.main_tip.as_deref(),
        ) {
            return resp;
        }
        let base_sha = parent.clone().or_else(|| project.main_tip.clone());
        let mut tree = base_sha
            .as_ref()
            .and_then(|s| project.commits.get(s))
            .map(|c| c.tree.clone())
            .unwrap_or_default();
        if let Some(resp) = apply_puts(project, &mut tree, &body) {
            return resp;
        }
        let parents = base_sha.into_iter().collect();
        (tree, parents)
    };

    let rec = CommitRec {
        sha: sha.clone(),
        parents,
        author_name,
        author_email,
        authored_at: at,
        message,
        tree,
    };
    project.commits.insert(sha.clone(), rec);
    if let Some(draft) = &mode_draft {
        project.drafts.insert(draft.clone(), sha.clone());
    } else {
        project.main_tip = Some(sha.clone());
        project.queue_production(&sha);
    }
    state.commits.fetch_add(1, Ordering::SeqCst);
    (StatusCode::CREATED, Json(json!({"sha": sha}))).into_response()
}

/// Apply `puts`/`deletes`/`renames` to `tree`; `Some(response)` on refusal.
///
/// Deliberately thin: the edit ops (`edits`, `lineEdits`, `inserts`,
/// `patch`) are never applied and no pins or shapes are validated — that
/// is the server's job, owned by Noite's suite. Tests script Noite's coded
/// refusals through `fail_next_commit` and assert the request shape through
/// the captured bodies instead.
fn apply_puts(
    _project: &Project,
    tree: &mut BTreeMap<String, Vec<u8>>,
    body: &Value,
) -> Option<axum::response::Response> {
    if let Some(renames) = body.get("renames").and_then(Value::as_array) {
        for r in renames {
            let (Some(from), Some(to)) = (
                r.get("from").and_then(Value::as_str),
                r.get("to").and_then(Value::as_str),
            ) else {
                continue;
            };
            if let Some(bytes) = tree.remove(from) {
                tree.insert(to.to_string(), bytes);
            }
        }
    }
    if let Some(deletes) = body.get("deletes").and_then(Value::as_array) {
        for d in deletes.iter().filter_map(Value::as_str) {
            tree.remove(d);
        }
    }
    if let Some(puts) = body.get("puts").and_then(Value::as_array) {
        for put in puts {
            let Some(path) = put.get("path").and_then(Value::as_str) else {
                continue;
            };
            let bytes = if let Some(text) = put.get("content").and_then(Value::as_str) {
                text.as_bytes().to_vec()
            } else if let Some(b64) = put.get("contentBase64").and_then(Value::as_str) {
                base64::engine::general_purpose::STANDARD
                    .decode(b64)
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            tree.insert(path.to_string(), bytes);
        }
    }
    None
}

async fn promote(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    let draft = body
        .get("draft")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let parent = body
        .get("parent")
        .and_then(Value::as_str)
        .map(str::to_string);
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    let Some(tip) = project.drafts.get(&draft).cloned() else {
        return not_found("stub: no such draft");
    };
    if let Some(resp) = cas_tip(
        "refs/heads/main",
        parent.as_deref(),
        project.main_tip.as_deref(),
    ) {
        return resp;
    }
    project.main_tip = Some(tip.clone());
    project.drafts.remove(&draft);
    project.queue_production(&tip);
    Json(json!({"sha": tip})).into_response()
}

async fn delete_draft(
    State(state): State<Arc<StubState>>,
    Path((id, draft)): Path<(String, String)>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    inner.project_or_create(&id).drafts.remove(&draft);
    StatusCode::NO_CONTENT.into_response()
}

async fn rollback(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    let target = body
        .get("sha")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let mut inner = state.inner.lock().await;
    let at = inner.tick();
    let sha = inner.fresh_id();
    let project = inner.project_or_create(&id);
    let Some(target_sha) = project.resolve(Some(&target)) else {
        return not_found("stub: no such commit");
    };
    let tree = project
        .commits
        .get(&target_sha)
        .map(|c| c.tree.clone())
        .unwrap_or_default();
    let parents: Vec<String> = project.main_tip.clone().into_iter().collect();
    let message = format!("rollback to {target_sha}");
    project.commits.insert(
        sha.clone(),
        CommitRec {
            sha: sha.clone(),
            parents,
            author_name: "Outer".to_string(),
            author_email: "outer@invalid".to_string(),
            authored_at: at,
            message,
            tree,
        },
    );
    project.main_tip = Some(sha.clone());
    let dep = project.queue_production(&sha);
    state.commits.fetch_add(1, Ordering::SeqCst);
    Json(json!({"sha": sha, "id": dep})).into_response()
}

async fn archive(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> axum::response::Response {
    // No scope check: the live server accepts broader grants during
    // rollout, and the adapter's `project:read` mint is asserted through
    // the recorded grants instead.
    let rev = body.get("ref").and_then(Value::as_str).map(str::to_string);
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    let Some(sha) = project.resolve(rev.as_deref().or(Some("main"))) else {
        return not_found(
            &rev.map(|r| format!("unknown commit {r:?}"))
                .unwrap_or_else(|| "stub: no commits yet".to_string()),
        );
    };
    let size = project
        .commits
        .get(&sha)
        .map(|c| build_zip_bytes(&project.slug, &sha, &c.tree).len() as u64)
        .unwrap_or(0);
    let host = headers
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("127.0.0.1");
    let expires = (chrono::Utc::now() + chrono::Duration::hours(1))
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string();
    Json(json!({
        "sha": sha,
        "sizeBytes": size,
        "url": format!("http://{host}/stub-archive/{id}/{sha}"),
        "expiresAt": expires,
    }))
    .into_response()
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut table = [0u32; 256];
    for i in 0..256u32 {
        let mut c = i;
        for _ in 0..8 {
            c = if c & 1 != 0 {
                0xEDB88320 ^ (c >> 1)
            } else {
                c >> 1
            };
        }
        table[i as usize] = c;
    }
    let mut crc = 0xFFFF_FFFFu32;
    for &b in bytes {
        crc = table[((crc ^ b as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    crc ^ 0xFFFF_FFFF
}

/// A stored (uncompressed) zip of the tree under `<slug>-<shortsha>/`.
fn build_zip_bytes(slug: &str, sha: &str, tree: &BTreeMap<String, Vec<u8>>) -> Vec<u8> {
    let prefix = format!("{slug}-{}", &sha[..7.min(sha.len())]);
    let mut out: Vec<u8> = Vec::new();
    let mut central: Vec<u8> = Vec::new();
    for (path, data) in tree {
        let name = format!("{prefix}/{path}");
        let crc = crc32(data);
        let offset = out.len() as u32;
        out.extend_from_slice(&0x04034b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0u16.to_le_bytes()); // flags
        out.extend_from_slice(&0u16.to_le_bytes()); // method: stored
        out.extend_from_slice(&0u16.to_le_bytes()); // time
        out.extend_from_slice(&0u16.to_le_bytes()); // date
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(data);
        central.extend_from_slice(&0x02014b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes()); // version made by
        central.extend_from_slice(&20u16.to_le_bytes()); // version needed
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(name.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes()); // extra
        central.extend_from_slice(&0u16.to_le_bytes()); // comment
        central.extend_from_slice(&0u16.to_le_bytes()); // disk
        central.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        central.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name.as_bytes());
    }
    let central_start = out.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x06054b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(tree.len() as u16).to_le_bytes());
    out.extend_from_slice(&(tree.len() as u16).to_le_bytes());
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&central_start.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // comment
    out
}

async fn archive_bytes(
    State(state): State<Arc<StubState>>,
    Path((id, sha)): Path<(String, String)>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    let Some(commit) = project.commits.get(&sha).cloned() else {
        return not_found("stub: no such commit");
    };
    build_zip_bytes(&project.slug, &sha, &commit.tree).into_response()
}

// ---------------------------------------------------------------------------
// Deployments, previews, builds
// ---------------------------------------------------------------------------

fn deploy_json(d: &DeployRec) -> Value {
    json!({
        "id": d.id,
        "sha": d.sha,
        "status": d.status,
        "sourceRef": d.source_ref,
        "targetId": d.target_id,
        "error": null,
        "createdAt": iso_stamp(d.created_at_ms),
        "startedAt": d.started_at_ms.map(iso_stamp),
        "finishedAt": d.finished_at_ms.map(iso_stamp),
        "durationMs": d.duration_ms,
    })
}

async fn list_deployments(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> axum::response::Response {
    let limit: usize = query
        .get("limit")
        .and_then(|v| v.parse().ok())
        .unwrap_or(100);
    let target_id = query.get("targetId").cloned();
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    let deployments: Vec<Value> = project
        .deployments
        .iter()
        .rev()
        .filter(|d| target_id.is_none() || target_id.as_deref() == Some(d.target_id.as_str()))
        .take(limit.clamp(1, 100))
        .map(deploy_json)
        .collect();
    Json(json!({"deployments": deployments, "nextCursor": null})).into_response()
}

async fn trigger_deploy(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    let sha = body
        .get("sha")
        .and_then(Value::as_str)
        .unwrap_or(SEED_SHA)
        .to_string();
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    let dep = project.queue_production(&sha);
    let d = project.deployments.iter().find(|d| d.id == dep).unwrap();
    Json(deploy_json(d)).into_response()
}

async fn get_deployment(
    State(state): State<Arc<StubState>>,
    Path((id, dep)): Path<(String, String)>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    match project.deployments.iter().find(|d| d.id == dep) {
        Some(d) => Json(deploy_json(d)).into_response(),
        None => not_found("stub: no such deployment"),
    }
}

async fn deployment_log(
    State(state): State<Arc<StubState>>,
    Path((id, dep)): Path<(String, String)>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    if project.deployments.iter().any(|d| d.id == dep) {
        Json(json!({"log": "stub deploy ok\n"})).into_response()
    } else {
        not_found("stub: no such deployment")
    }
}

async fn targets(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    let mut out = vec![json!({"id": "prod", "kind": "production"})];
    for target in project.previews.keys() {
        out.push(json!({"id": target, "kind": "preview"}));
    }
    Json(out).into_response()
}

async fn preview_create(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    let source_ref = body
        .get("sourceRef")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    let Some(sha) = project.resolve(Some(&source_ref)) else {
        return not_found("stub: no such ref");
    };
    let slug = project.slug.clone();
    // Every create mints a fresh target: no dedup, Noite owns preview
    // identity (no test creates the same source twice).
    let target_id = format!("prev-{}", project.previews.len() + 1);
    project
        .previews
        .insert(target_id.clone(), source_ref.clone());
    let dep_id = project.queue_deploy(&sha, &source_ref, &target_id);
    let d = project
        .deployments
        .iter()
        .find(|d| d.id == dep_id)
        .unwrap()
        .clone();
    Json(json!({
        "target": {"id": target_id},
        "deployment": deploy_json(&d),
        "url": format!("https://{slug}.preview.outer.test"),
    }))
    .into_response()
}

async fn preview_delete(
    State(state): State<Arc<StubState>>,
    Path((id, target)): Path<(String, String)>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    match project.previews.remove(&target) {
        Some(_) => StatusCode::NO_CONTENT.into_response(),
        None => not_found("stub: no such preview"),
    }
}

fn build_json(b: &BuildRec) -> Value {
    let mut out =
        json!({"id": b.id, "sha": b.sha, "status": b.status, "error": null, "logTruncated": false});
    if let (Some(name), Some(status)) = (b.script_name.as_ref(), b.script_status.as_ref()) {
        out["script"] = json!({"name": name, "status": status});
    }
    out
}

async fn build_create(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    let source_ref = body
        .get("ref")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    let sha = project
        .resolve(Some(&source_ref))
        .unwrap_or_else(|| source_ref.clone());
    let bid = format!("build-{}", project.builds.len() + 1);
    // Scripted failures (hosted `check` diagnostics) override the
    // default success; the scripted status/log ride the stored record so
    // polls and log pages read back consistently. A requested `script`
    // defaults to passed (the thin double runs nothing); the scripted
    // body overrides it with its own `script` object, or drops it with
    // an explicit `"script": null` (an older Noite ignoring the field).
    let requested = body
        .get("script")
        .and_then(Value::as_str)
        .map(str::to_string);
    let mut rec = BuildRec {
        id: bid.clone(),
        sha,
        status: "success".to_string(),
        log: "stub build ok\n".to_string(),
        script_name: requested.clone(),
        script_status: requested.map(|_| "passed".to_string()),
    };
    if let Some((_, body)) = state.pop_script("POST", "builds").await {
        if let Some(status) = body.get("status").and_then(Value::as_str) {
            rec.status = status.to_string();
        }
        if let Some(log) = body.get("log").and_then(Value::as_str) {
            rec.log = log.to_string();
        }
        match body.get("script") {
            None => {}
            Some(Value::Null) => {
                rec.script_name = None;
                rec.script_status = None;
            }
            Some(s) => {
                rec.script_name = s.get("name").and_then(Value::as_str).map(str::to_string);
                rec.script_status = s.get("status").and_then(Value::as_str).map(str::to_string);
            }
        }
    }
    project.builds.insert(bid.clone(), rec.clone());
    Json(build_json(&rec)).into_response()
}

async fn build_get(
    State(state): State<Arc<StubState>>,
    Path((id, build)): Path<(String, String)>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    match project.builds.get(&build) {
        Some(b) => Json(build_json(b)).into_response(),
        None => not_found("stub: no such build"),
    }
}

async fn build_log(
    State(state): State<Arc<StubState>>,
    Path((id, build)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
) -> axum::response::Response {
    let offset: usize = query
        .get("offset")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    let Some(b) = project.builds.get(&build) else {
        return not_found("stub: no such build");
    };
    let slice = &b.log[offset.min(b.log.len())..];
    Json(json!({
        "log": slice,
        "truncated": false,
        "nextOffset": b.log.len(),
        "eof": true,
    }))
    .into_response()
}

// ---------------------------------------------------------------------------
// Observe: logs / metrics / errors
// ---------------------------------------------------------------------------

async fn log_entries(
    State(state): State<Arc<StubState>>,
    Query(query): Query<HashMap<String, String>>,
) -> axum::response::Response {
    state
        .observe_queries
        .lock()
        .await
        .push(format!("logs/entries?{query:?}"));
    if state.fail_observe.load(Ordering::SeqCst) {
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "stub: observe failed",
        );
    }
    // Scripted journal: tests script the entries their flow needs and
    // assert how Outer maps them (tailing, cursors, timestamps). Filtering
    // is the server's job (shape covered live; content filtering is
    // Noite's suite's).
    if let Some((status, body)) = state.pop_script("GET", "logs").await {
        return (
            StatusCode::from_u16(status).unwrap_or(StatusCode::OK),
            Json(body),
        )
            .into_response();
    }
    Json(Vec::<Value>::new()).into_response()
}

async fn metrics_summary(
    State(state): State<Arc<StubState>>,
    Query(query): Query<HashMap<String, String>>,
) -> axum::response::Response {
    state
        .observe_queries
        .lock()
        .await
        .push(format!("metrics/summary?{query:?}"));
    if state.fail_observe.load(Ordering::SeqCst) {
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "stub: observe failed",
        )
        .into_response();
    }
    let hour_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64 / 3_600_000 * 3_600_000)
        .unwrap_or(1_700_000_000_000);
    Json(json!({
        "requests": 120, "visitors": 30, "s4xx": 5, "s5xx": 6,
        "p50Ms": 42, "p95Ms": 180,
        "buckets": [{"hour": hour_ms, "requests": 120, "s4xx": 5, "s5xx": 6}],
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

async fn errors_overview(
    State(state): State<Arc<StubState>>,
    Query(query): Query<HashMap<String, String>>,
) -> axum::response::Response {
    state
        .observe_queries
        .lock()
        .await
        .push(format!("errors?{query:?}"));
    // Scripted issues: tests script the groups they assert (scope, shape,
    // counts) and how Outer maps them. Grouping and sorting live on the
    // server (covered live on shapes).
    if let Some((status, body)) = state.pop_script("GET", "errors").await {
        return (
            StatusCode::from_u16(status).unwrap_or(StatusCode::OK),
            Json(body),
        )
            .into_response();
    }
    Json(json!({
        "issues": [],
        "counts": {"open": 0, "resolved": 0, "ignored": 0},
        "s5xxLastHour": 0,
    }))
    .into_response()
}

async fn error_detail(
    State(state): State<Arc<StubState>>,
    Path((_, _)): Path<(String, String)>,
) -> axum::response::Response {
    // Scripted detail: tests script the sparkline and recent lines they
    // assert; unknown fingerprints 404 without a script.
    if let Some((status, body)) = state.pop_script("GET", "error-detail").await {
        return (
            StatusCode::from_u16(status).unwrap_or(StatusCode::OK),
            Json(body),
        )
            .into_response();
    }
    not_found("stub: unknown issue")
}

async fn errors_triage(
    State(state): State<Arc<StubState>>,
    Json(_body): Json<Value>,
) -> axum::response::Response {
    if let Some((status, reply)) = state.pop_script("PATCH", "errors").await {
        return (
            StatusCode::from_u16(status).unwrap_or(StatusCode::OK),
            Json(reply),
        )
            .into_response();
    }
    Json(json!({"updated": 0})).into_response()
}

// ---------------------------------------------------------------------------
// D1: scripted replies (the whole engine is the server's job, covered
// live). Tests script the rows/tables/counts they assert and how Outer
// maps them (caps, audits, bindings); unmatched calls get an empty page
// or a 404 for unknown databases/tables, matching the wire.
// ---------------------------------------------------------------------------

/// Pop a scripted reply for `key`, or answer `default` with 200.
async fn scripted_or(
    state: &Arc<StubState>,
    method: &str,
    key: &str,
    default: Value,
) -> axum::response::Response {
    if let Some((status, body)) = state.pop_script(method, key).await {
        return (
            StatusCode::from_u16(status).unwrap_or(StatusCode::OK),
            Json(body),
        )
            .into_response();
    }
    Json(default).into_response()
}

async fn d1_databases(State(state): State<Arc<StubState>>) -> axum::response::Response {
    scripted_or(&state, "GET", "d1-databases", json!({"databases": []})).await
}

async fn d1_tables(State(state): State<Arc<StubState>>) -> axum::response::Response {
    // Scripted tables: unknown databases 404 without a script, matching
    // the wire the console's OTHER-database test pins.
    if let Some((status, body)) = state.pop_script("GET", "d1-tables").await {
        return (
            StatusCode::from_u16(status).unwrap_or(StatusCode::OK),
            Json(body),
        )
            .into_response();
    }
    not_found("stub: no such database")
}

async fn d1_rows(
    State(state): State<Arc<StubState>>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    state
        .observe_queries
        .lock()
        .await
        .push(format!("d1-rows?{body:?}"));
    scripted_or(
        &state,
        "POST",
        "d1-rows",
        json!({"table": "", "columns": [], "rows": [], "total": 0, "page": 0, "pageSize": 50}),
    )
    .await
}

async fn d1_write(
    State(state): State<Arc<StubState>>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    state
        .observe_queries
        .lock()
        .await
        .push(format!("d1-write?{body:?}"));
    scripted_or(
        &state,
        "POST",
        "d1-write",
        json!({"ok": true, "deleted": 0}),
    )
    .await
}

async fn d1_delete_rows(
    State(state): State<Arc<StubState>>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    state
        .observe_queries
        .lock()
        .await
        .push(format!("d1-delete-rows?{body:?}"));
    scripted_or(
        &state,
        "POST",
        "d1-delete-rows",
        json!({"ok": true, "deleted": 0}),
    )
    .await
}

async fn d1_query(
    State(state): State<Arc<StubState>>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    state
        .observe_queries
        .lock()
        .await
        .push(format!("d1-query?{body:?}"));
    scripted_or(
        &state,
        "POST",
        "d1-query",
        json!({"columns": [], "rows": [], "truncated": false}),
    )
    .await
}

// D1 snapshots are NOT implemented here: no unit test exercises them, and
// the live contract suite covers the real snapshot cycle end to end.

// ---------------------------------------------------------------------------
// R2 / Durable Objects
// ---------------------------------------------------------------------------

// R2/DO: scripted listings (the KV semantics are the server's, covered
// live). Tests script the buckets/objects/classes they assert; anything
// unscripted reads empty, and unknown objects/classes 404.
async fn r2_buckets(State(state): State<Arc<StubState>>) -> axum::response::Response {
    scripted_or(&state, "GET", "r2-buckets", json!({"buckets": []})).await
}

async fn r2_list(
    State(state): State<Arc<StubState>>,
    Query(query): Query<HashMap<String, String>>,
) -> axum::response::Response {
    let prefix = query.get("prefix").cloned().unwrap_or_default();
    state
        .observe_queries
        .lock()
        .await
        .push(format!("r2-list?{query:?}"));
    if let Some((status, mut body)) = state.pop_script("GET", "r2-list").await {
        if body.get("prefix").is_none() {
            body["prefix"] = json!(prefix);
        }
        return (
            StatusCode::from_u16(status).unwrap_or(StatusCode::OK),
            Json(body),
        )
            .into_response();
    }
    Json(json!({"bucket": "", "prefix": prefix, "folders": [], "objects": [], "nextCursor": null}))
        .into_response()
}

async fn r2_file(State(state): State<Arc<StubState>>) -> axum::response::Response {
    if let Some((status, body)) = state.pop_script("GET", "r2-file").await {
        return (
            StatusCode::from_u16(status).unwrap_or(StatusCode::OK),
            Json(body),
        )
            .into_response();
    }
    not_found("stub: no such object")
}

async fn r2_upload(
    State(state): State<Arc<StubState>>,
    Query(query): Query<HashMap<String, String>>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    let key = query.get("key").cloned().unwrap_or_default();
    state
        .observe_queries
        .lock()
        .await
        .push(format!("r2-upload?{query:?}"));
    if let Some((status, reply)) = state.pop_script("PUT", "r2-object").await {
        return (
            StatusCode::from_u16(status).unwrap_or(StatusCode::OK),
            Json(reply),
        )
            .into_response();
    }
    Json(json!({"ok": true, "key": key, "bytes": body.len()})).into_response()
}

async fn r2_raw(State(state): State<Arc<StubState>>) -> axum::response::Response {
    // Raw bytes ride a scripted body: tests script small payloads only.
    if let Some((status, body)) = state.pop_script("GET", "r2-raw").await {
        let text = body.get("text").and_then(Value::as_str).unwrap_or_default();
        let bytes = if let Some(b64) = body.get("contentBase64").and_then(Value::as_str) {
            base64::engine::general_purpose::STANDARD
                .decode(b64)
                .unwrap_or_default()
        } else {
            text.as_bytes().to_vec()
        };
        let mut resp = bytes.into_response();
        if let Some(ct) = body.get("contentType").and_then(Value::as_str) {
            resp.headers_mut().insert(
                axum::http::header::CONTENT_TYPE,
                axum::http::HeaderValue::from_str(ct).unwrap_or_else(|_| {
                    axum::http::HeaderValue::from_static("application/octet-stream")
                }),
            );
        }
        let _ = status;
        return resp;
    }
    not_found("stub: no such object")
}

async fn r2_delete(
    State(state): State<Arc<StubState>>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    state
        .observe_queries
        .lock()
        .await
        .push(format!("r2-delete?{body:?}"));
    scripted_or(
        &state,
        "POST",
        "r2-delete",
        json!({"ok": true, "deleted": 0}),
    )
    .await
}

async fn do_classes(State(state): State<Arc<StubState>>) -> axum::response::Response {
    scripted_or(&state, "GET", "do-classes", json!({"classes": []})).await
}

async fn do_instances(State(state): State<Arc<StubState>>) -> axum::response::Response {
    // Unknown classes 404 without a script, matching the wire the
    // console's unknown-class test pins.
    if let Some((status, body)) = state.pop_script("GET", "do-instances").await {
        return (
            StatusCode::from_u16(status).unwrap_or(StatusCode::OK),
            Json(body),
        )
            .into_response();
    }
    not_found("stub: no such Durable Object class")
}
