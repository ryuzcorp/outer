//! The MCP endpoint (spec §8): a hand-written Axum handler for `POST /mcp`
//! on the platform host only.
//!
//! One JSON-RPC message per POST, one JSON response, no SSE, no sessions.
//! `initialize`, `ping`, `tools/list` and `tools/call` are the only methods;
//! `GET`/`DELETE` on `/mcp` answer `405` via the method router, unknown
//! methods `−32601`, bad envelopes `−32600`, bad JSON `−32700` and bad
//! params (including unknown tools) `−32602`.

pub mod actions;
pub mod docs;
pub mod error;
pub mod registry;
pub mod telemetry;
pub mod tools;
pub mod tools_page;

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{json, Value};
use sqlx::SqlitePool;

use crate::apps::{Allocation, App};
use crate::auth::{AuthState, Principal};
use crate::deploy::{DeployOutcome, Deployer};
use crate::fleet::manager::FleetManager;
use crate::git::GitConfig;
use crate::git::GitSync;
use crate::store::Store;

/// Protocol revisions the handler speaks. The server answers the client's
/// revision when it knows it, else the newest one.
pub const PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-11-25"];
pub const LATEST_PROTOCOL: &str = "2025-11-25";

/// What Outer is, in domain terms (some clients read only this much). The
/// length test pins it at or under 512 chars. It states what the server
/// offers — never workflow orders, how the model should behave, or pointers
/// to documents that can change without the connector changing.
pub const INSTRUCTIONS: &str = "Outer is an app cloud for AI agents: each app is an Ilha + Void site at https://<slug>.outer.now, with code, a D1 database, files, secrets and scheduled jobs. Drafts stage edits, deploys build and publish, previews trial changes before going live. Tools also cover logs, errors and metrics, database queries and backups, sharing and visitor access, collaborators, custom domains, and account keys and connections.";

/// The stable public asset the `initialize` icons point at (the square
/// transparent master in `web/public/brand/mark.svg`).
pub const SERVER_ICON_SRC: &str = "https://outer.now/brand/mark.svg";
/// The service homepage, served as `websiteUrl` in `initialize`.
pub const SERVER_WEBSITE_URL: &str = "https://outer.now/";
/// The annotation title for the server itself.
pub const SERVER_TITLE: &str = "Outer";
/// One sentence on what the server is, served as `description`.
pub const SERVER_DESCRIPTION: &str =
    "Outer hosts the apps your AI agent builds, with a database, sign-in and email, at a link you can share.";

/// Largest `POST /mcp` body: one `commit` at the caps fits (spec §8.1).
pub const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;

/// How the MCP layer runs deploys. Production wraps the real pipeline;
/// tests substitute a fake that writes terminal deploy rows without
/// touching cello or the network.
#[derive(Clone)]
pub struct Deploys {
    inner: Arc<DeploysInner>,
}

enum DeploysInner {
    Live(Box<Deployer>),
    #[cfg(test)]
    Fake(Box<FakeDeploys>),
}

impl Deploys {
    /// Run real deploys through the pipeline.
    pub fn live(deployer: Deployer) -> Self {
        Self {
            inner: Arc::new(DeploysInner::Live(Box::new(deployer))),
        }
    }

    /// A fake that answers every deploy with `outcome`, for tests. The fake
    /// `check` answers every step skipped until `set_fake_check` says more.
    #[cfg(test)]
    pub fn fake(outcome: FakeOutcome) -> Self {
        let (finished, _) = tokio::sync::watch::channel(Vec::new());
        Self {
            inner: Arc::new(DeploysInner::Fake(Box::new(FakeDeploys {
                outcome: std::sync::Mutex::new(outcome),
                check: std::sync::Mutex::new(crate::deploy::CheckOutput {
                    steps: ["install", "build", "typecheck", "lint", "tests"]
                        .iter()
                        .map(|name| crate::deploy::CheckStep {
                            name: name.to_string(),
                            ms: 1,
                            skipped: true,
                            ok: true,
                        })
                        .collect(),
                    log: "fake check ok".to_string(),
                    lockfile_refreshed: false,
                }),
                locks: std::sync::Mutex::new(HashMap::new()),
                finished,
            }))),
        }
    }

    /// Change what the fake `check` answers (tests drive pass/fail paths).
    #[cfg(test)]
    pub fn set_fake_check(&self, output: crate::deploy::CheckOutput) {
        if let DeploysInner::Fake(fake) = &*self.inner {
            *fake.check.lock().expect("fake check poisoned") = output;
        }
    }

    /// Change what the fake answers (tests drive blocked/failed paths).
    #[cfg(test)]
    pub fn set_fake(&self, outcome: FakeOutcome) {
        if let DeploysInner::Fake(fake) = &*self.inner {
            *fake.outcome.lock().expect("fake outcome poisoned") = outcome;
        }
    }

    /// How many fake deploys have finished so far (test-only). Capture it
    /// before a deploy-producing call and pass it to
    /// [`Deploys::finished_deploy`].
    #[cfg(test)]
    pub fn deploys_finished(&self) -> usize {
        match &*self.inner {
            DeploysInner::Live(_) => 0,
            #[cfg(test)]
            DeploysInner::Fake(fake) => fake.finished.borrow().len(),
        }
    }

    /// Wait for the fake deploy of `sha` that finishes after the first
    /// `after` deploys, and return how it ended (test-only). No deadline:
    /// every fake deploy exit records one entry, so this resolves as soon as
    /// the deploy the caller started ends, however long the scheduler took
    /// to run it. A wall-clock cap would fire spuriously when the whole
    /// runtime stalls under load. `wait_for` checks the current value before
    /// sleeping, so a deploy that already finished returns at once.
    #[cfg(test)]
    pub async fn finished_deploy(&self, after: usize, sha: &str) -> Result<DeployOutcome, String> {
        let mut rx = match &*self.inner {
            DeploysInner::Live(_) => panic!("finished_deploy needs the fake"),
            #[cfg(test)]
            DeploysInner::Fake(fake) => fake.finished.subscribe(),
        };
        let finished = rx
            .wait_for(|done| done.iter().skip(after).any(|r| r.sha == sha))
            .await
            .expect("fake deploys outlive every test");
        finished
            .iter()
            .skip(after)
            .find(|r| r.sha == sha)
            .map(|r| r.result.clone())
            .expect("wait_for saw the record")
    }

    /// The per-app deploy mutex. Live runs serialize on the pipeline's own
    /// lock; the fake has no pipeline, so it keeps an equivalent map.
    /// `delete_app` holds it across the whole deletion so no deploy can
    /// start mid-delete.
    pub(crate) fn app_lock(&self, app_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        match &*self.inner {
            DeploysInner::Live(deployer) => deployer.app_lock(app_id),
            #[cfg(test)]
            DeploysInner::Fake(fake) => fake.app_lock(app_id),
        }
    }

    /// The live pipeline's settings, for the console data panels (scoped
    /// storage reads, cello calls, work-dir config reads). `None` for the
    /// test fake, which has no pipeline — those endpoints answer
    /// "unavailable" there.
    pub(crate) fn deploy_settings(&self) -> Option<&crate::deploy::pipeline::DeploySettings> {
        match &*self.inner {
            DeploysInner::Live(deployer) => Some(deployer.settings()),
            #[cfg(test)]
            DeploysInner::Fake(_) => None,
        }
    }

    pub async fn deploy(
        &self,
        pool: &SqlitePool,
        store: &Store,
        git: &GitConfig,
        sync: &GitSync,
        app: &App,
        sha: &str,
    ) -> anyhow::Result<DeployOutcome> {
        match &*self.inner {
            DeploysInner::Live(deployer) => deployer.deploy(pool, store, git, sync, app, sha).await,
            #[cfg(test)]
            DeploysInner::Fake(fake) => fake.deploy(pool, app, sha).await,
        }
    }

    /// The `check` counterpart: steps over a draft tree in the check dir,
    /// never deploying. `pool` charges nothing here; the caller charges the
    /// elapsed wall time to build minutes so the fake path charges too.
    pub async fn check(
        &self,
        pool: &SqlitePool,
        git: &GitConfig,
        app: &App,
        draft_sha: &str,
    ) -> anyhow::Result<crate::deploy::CheckOutput> {
        match &*self.inner {
            DeploysInner::Live(deployer) => deployer.check_tree(pool, git, app, draft_sha).await,
            #[cfg(test)]
            DeploysInner::Fake(fake) => fake.check(),
        }
    }

    /// The preview counterpart: the row lands as `kind = 'preview'` and a
    /// success never touches `last_deploy_sha`. `app` is the base app; the
    /// fake resolves the preview row the same way the pipeline does.
    pub async fn deploy_preview(
        &self,
        pool: &SqlitePool,
        store: &Store,
        git: &GitConfig,
        sync: &GitSync,
        app: &App,
        sha: &str,
    ) -> anyhow::Result<DeployOutcome> {
        match &*self.inner {
            DeploysInner::Live(deployer) => {
                deployer
                    .deploy_preview(pool, store, git, sync, app, sha)
                    .await
            }
            #[cfg(test)]
            DeploysInner::Fake(fake) => fake.deploy_preview(pool, app, sha).await,
        }
    }

    /// True while this process drains (SIGTERM) or a release handoff is
    /// open: [`run_deploy`] refuses new deploys retryably up front. The
    /// test fake never drains.
    ///
    /// [`run_deploy`]: crate::mcp::tools::run_deploy
    pub fn is_draining(&self) -> bool {
        match &*self.inner {
            DeploysInner::Live(deployer) => deployer.is_draining(),
            #[cfg(test)]
            DeploysInner::Fake(_) => false,
        }
    }

    /// The live pipeline's drain flag for the shutdown path (`None` for the
    /// test fake, which never drains).
    pub fn drain_handle(&self) -> Option<std::sync::Arc<std::sync::atomic::AtomicBool>> {
        match &*self.inner {
            DeploysInner::Live(deployer) => Some(deployer.drain_handle()),
            #[cfg(test)]
            DeploysInner::Fake(_) => None,
        }
    }
}
/// What the fake deploy answers with.
#[cfg(test)]
#[derive(Debug, Clone)]
pub struct FakeOutcome {
    pub status: &'static str,
    pub failed_step: Option<&'static str>,
    pub error: Option<&'static str>,
    pub reason: Option<&'static str>,
    pub findings: Vec<crate::moderation::gate::Finding>,
    pub user_message: Option<&'static str>,
    /// Answer only after this long (timeout-path tests).
    pub delay: Duration,
    /// The build log the fake persists and returns. `None` keeps the stock
    /// "fake deploy ok" line; tests set it to exercise log parsing.
    pub log_tail: Option<&'static str>,
    /// Fail the deploy itself instead of answering an outcome (the pipeline
    /// blew up): `deploy` answers `Err`, so callers take their
    /// infrastructure-failure path.
    pub transport_error: bool,
}
#[cfg(test)]
impl FakeOutcome {
    pub fn success() -> Self {
        Self {
            status: "success",
            failed_step: None,
            error: None,
            reason: None,
            findings: Vec::new(),
            user_message: None,
            delay: Duration::ZERO,
            transport_error: false,
            log_tail: None,
        }
    }

    /// A successful deploy that answers only after 30 s: longer than any
    /// test `tool_wait`, so awaited calls take the in-progress path.
    pub fn slow() -> Self {
        Self {
            delay: Duration::from_secs(30),
            ..Self::success()
        }
    }

    pub fn failed() -> Self {
        Self {
            status: "failed",
            failed_step: Some("build"),
            error: Some("bun run build failed"),
            reason: None,
            findings: Vec::new(),
            user_message: None,
            delay: Duration::ZERO,
            transport_error: false,
            log_tail: None,
        }
    }

    pub fn blocked() -> Self {
        Self {
            status: "blocked",
            failed_step: Some("gate"),
            error: Some("profanity"),
            reason: Some("profanity"),
            findings: vec![crate::moderation::gate::Finding {
                path: "pages/index.tsx".to_string(),
                line: 42,
                excerpt: "this list is fucking awesome".to_string(),
                category: "profanity",
                signal: "jev",
                score: 0.93,
            }],
            user_message: Some(
                "Outer didn't publish this change because the page text has strong profanity (pages/index.tsx, line 42). Your app still shows the previous version.",
            ),
            delay: Duration::ZERO,
            transport_error: false,
            log_tail: None,
        }
    }

    /// The pipeline itself failed: `deploy` answers `Err` instead of an
    /// outcome, so callers take their infrastructure-failure path.
    pub fn transport_error() -> Self {
        Self {
            transport_error: true,
            ..Self::success()
        }
    }
}

#[cfg(test)]
/// How one fake deploy ended: its terminal outcome, or the infrastructure
/// error that replaced it.
struct RecordedDeploy {
    sha: String,
    result: Result<DeployOutcome, String>,
}

#[cfg(test)]
struct FakeDeploys {
    outcome: std::sync::Mutex<FakeOutcome>,
    check: std::sync::Mutex<crate::deploy::CheckOutput>,
    locks: std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// How every fake deploy ended, in completion order. A `watch` so
    /// [`Deploys::finished_deploy`] can await an entry without polling.
    finished: tokio::sync::watch::Sender<Vec<RecordedDeploy>>,
}

#[cfg(test)]
impl FakeDeploys {
    fn app_lock(&self, app_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.locks
            .lock()
            .expect("fake deploy locks poisoned")
            .entry(app_id.to_string())
            .or_default()
            .clone()
    }

    fn check(&self) -> anyhow::Result<crate::deploy::CheckOutput> {
        Ok(self.check.lock().expect("fake check poisoned").clone())
    }

    /// File how one fake deploy ended, `Ok` or `Err` alike: every exit of
    /// `deploy`/`deploy_preview` passes through here, so a waiter on
    /// [`Deploys::finished_deploy`] never sleeps past a finished deploy.
    /// `send_modify` updates the value even with no live receiver.
    fn record(&self, sha: &str, result: &anyhow::Result<DeployOutcome>) {
        let entry = RecordedDeploy {
            sha: sha.to_string(),
            result: match result {
                Ok(outcome) => Ok(outcome.clone()),
                Err(err) => Err(format!("{err:#}")),
            },
        };
        self.finished.send_modify(|done| done.push(entry));
    }

    async fn deploy(
        &self,
        pool: &SqlitePool,
        app: &App,
        sha: &str,
    ) -> anyhow::Result<DeployOutcome> {
        let result = self.deploy_inner(pool, app, sha, "main", true).await;
        self.record(sha, &result);
        result
    }

    async fn deploy_preview(
        &self,
        pool: &SqlitePool,
        app: &App,
        sha: &str,
    ) -> anyhow::Result<DeployOutcome> {
        let result = self.deploy_preview_inner(pool, app, sha).await;
        self.record(sha, &result);
        result
    }

    async fn deploy_preview_inner(
        &self,
        pool: &SqlitePool,
        app: &App,
        sha: &str,
    ) -> anyhow::Result<DeployOutcome> {
        // The pipeline resolves the preview identity (ports, bucket prefix)
        // from the row; a deploy without preview state is a caller bug, not
        // a deploy failure. Pinning it here keeps the fake honest.
        let preview: Option<String> =
            sqlx::query_scalar("SELECT preview_sha FROM app WHERE id = ?1")
                .bind(&app.id)
                .fetch_optional(pool)
                .await?;
        if preview.is_none() {
            return Err(anyhow::anyhow!("fake preview deploy without preview state"));
        }
        self.deploy_inner(pool, app, sha, "preview", false).await
    }

    async fn deploy_inner(
        &self,
        pool: &SqlitePool,
        app: &App,
        sha: &str,
        kind: &str,
        touches_live: bool,
    ) -> anyhow::Result<DeployOutcome> {
        let outcome = self.outcome.lock().expect("fake outcome poisoned").clone();
        if outcome.transport_error {
            return Err(anyhow::anyhow!("fake deploy transport failure"));
        }
        if !outcome.delay.is_zero() {
            tokio::time::sleep(outcome.delay).await;
        }
        let deploy_id = uuid::Uuid::new_v4().to_string();
        let now = crate::apps::now_ms();
        let steps_json = r#"[{"name":"fake","ms":1,"skipped":false}]"#;
        let findings_json = serde_json::to_string(&outcome.findings)?;
        let log_tail = outcome.log_tail.unwrap_or("fake deploy ok").to_string();
        sqlx::query(
            "INSERT INTO deploy (id, app_id, sha, kind, status, steps, error, findings, log_tail, created_at, finished_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10)",
        )
        .bind(&deploy_id)
        .bind(&app.id)
        .bind(sha)
        .bind(kind)
        .bind(outcome.status)
        .bind(steps_json)
        .bind(outcome.error)
        .bind(if outcome.findings.is_empty() { None } else { Some(findings_json) })
        .bind(&log_tail)
        .bind(now)
        .execute(pool)
        .await?;
        if touches_live && outcome.status == "success" {
            crate::apps::set_last_deploy(pool, &app.id, sha).await?;
        }
        Ok(DeployOutcome {
            deploy_id,
            sha: sha.to_string(),
            status: outcome.status,
            failed_step: outcome.failed_step.map(str::to_string),
            error: outcome.error.map(str::to_string),
            reason: outcome.reason.map(str::to_string),
            findings: outcome.findings,
            user_message: outcome.user_message.map(str::to_string),
            steps: vec![crate::deploy::Step {
                name: "fake".to_string(),
                ms: 1,
                skipped: false,
            }],
            log_tail,
            version: None,
            reloaded: false,
        })
    }
}

/// At most one rollback runs per app: `try_lock` fails fast with
/// `rate_limited` instead of queueing another full build behind one.
#[derive(Debug, Clone, Default)]
pub struct RollbackLocks {
    inner: Arc<std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
}

impl RollbackLocks {
    fn slot(&self, app_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.inner
            .lock()
            .expect("rollback locks poisoned")
            .entry(app_id.to_string())
            .or_default()
            .clone()
    }

    pub fn try_lock(&self, app_id: &str) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        self.slot(app_id).try_lock_owned().ok()
    }

    /// The app's rollback guard, waiting. `delete_app` holds it across the
    /// whole deletion so no rollback can start (or be mid-commit) mid-delete;
    /// a rollback racing a delete fails fast on `try_lock` instead.
    pub async fn lock(&self, app_id: &str) -> tokio::sync::OwnedMutexGuard<()> {
        self.slot(app_id).lock_owned().await
    }
}

/// Everything one MCP call touches. Built once in `main.rs` from config;
/// no globals.
#[derive(Clone)]
pub struct McpState {
    pub pool: SqlitePool,
    pub auth: AuthState,
    pub store: Store,
    pub git: GitConfig,
    pub sync: GitSync,
    pub deploys: Deploys,
    pub fleets: FleetManager,
    pub alloc: Allocation,
    /// AES-256-GCM key for app secrets, derived from `OUTER_SECRET` at boot.
    pub secrets_key: crate::secrets::SecretsKey,
    /// HMAC key for alert unsubscribe tokens, `OUTER_SECRET` bytes: the
    /// sweep and the deploy hook sign with it, the console verifies.
    pub unsub_key: Vec<u8>,
    /// Noreply identities are `<account-id>@users.noreply.<domain>`.
    pub domain: String,
    /// Apps live at `<slug>.<apps_domain>`.
    pub apps_domain: String,
    /// `http` on localhost dev, `https` behind Cloudflare.
    pub app_scheme: String,
    /// `:port` when the listener is off the scheme's default port, else "".
    pub app_port_suffix: String,
    /// Jev client for the slug/name check on `create_app` and `rename_app`.
    /// `None` is localhost dev without the Cloudflare pair: the check logs
    /// a warning and passes, exactly like the pre-live gate.
    pub jev: Option<crate::moderation::JevClient>,
    /// After-live crawl cadence and budgets (spec §15.2): the post-deploy
    /// hook and the periodic sweep share this config.
    pub crawl: crate::config::CrawlConfig,
    /// Hosted after-live crawl path (`OUTER_CRAWL_HOSTED` plus a configured
    /// Noite edge with its live ingress proof): `request_review` and the
    /// post-deploy hook fetch through this instead of an app port. `None`
    /// refuses hosted crawling rather than falling back to a native fleet.
    pub hosted_crawl: Option<crate::moderation::crawl::HostedCrawl>,
    /// Awaited calls return the in-progress status after this long (§10.3).
    pub tool_wait: Duration,
    /// Inactivity windows (spec §7.8) from `OUTER_INACTIVE_DAYS` /
    /// `OUTER_INACTIVE_GRACE_DAYS`: tool outputs and the daily sweep share it.
    pub inactivity: crate::inactivity::Windows,
    /// Cloudflare browser rendering for `look_at_app`. `None` on localhost
    /// dev without the Cloudflare pair: the tool refuses, exactly like the
    /// Jev gate when the pair is missing.
    pub browser: Option<crate::browser::BrowserRender>,
    /// Single-use console-capture tokens `look_at_app` mints: the proxy
    /// half of the same table claims them. Shared, never global.
    pub look_tokens: crate::look_tokens::LookTokens,
    /// At most one rollback runs per app (fails fast otherwise).
    pub rollback_locks: RollbackLocks,
    /// Stripe billing (spec §14.2) for the console plan card and the
    /// webhook. MCP refusals never touch it: they link the informational
    /// plans page instead of minting checkout links. `Disabled` on localhost
    /// dev without `STRIPE_*`.
    pub billing: crate::billing::BillingState,
    /// What `delete_app` wipes and purges: dirs, edge host, zone.
    pub delete_cfg: crate::apps::delete::DeleteConfig,
    /// The installed per-app egress policy: app create/delete refreshes it
    /// so the new uid set is covered at once.
    pub egress: crate::fleet::egress::EgressFirewall,
    /// Detached edge purges (the deploy pipeline's mechanism): the access
    /// gate change path enqueues host purges here so a slow Cloudflare never
    /// holds up the `set_access` response.
    pub purges: crate::deploy::pipeline::PurgeTasks,
    /// Hosted Noite client (`OUTER_NOITE_*`); `None` is native-only. The
    /// dogfood `create_app` path provisions through it; every other tool
    /// ignores it (slice 1).
    pub noite: Option<crate::platform::NoitePlatform>,
    /// Hosted-only creation (`OUTER_HOSTED_ONLY`): when on, `create_app`
    /// creates every account's apps hosted on Noite (the dogfood set no
    /// longer decides) and refuses instead of ever falling back to a
    /// native create. Off (default) is today's dogfood/native routing.
    pub hosted_only: bool,
}
impl McpState {
    /// `https://<slug>.outer.now`, or the localhost equivalent in dev.
    pub fn app_url(&self, slug: &str) -> String {
        format!(
            "{}://{}.{}{}",
            self.app_scheme, slug, self.apps_domain, self.app_port_suffix
        )
    }

    /// The absolute MCP endpoint clients connect to.
    pub fn mcp_url(&self) -> String {
        self.auth.config.resource.clone()
    }

    /// The human-facing platform site, from the same config-built issuer
    /// (`{scheme}://{domain}{port_suffix}`) the auth module uses.
    pub fn platform_url(&self) -> String {
        self.auth.config.issuer.clone()
    }

    /// The informational plans page every `payment_required` and
    /// `quota_exceeded` refusal links to (commerce guidelines §D2): a page
    /// that explains plans, never a checkout or an upgrade call to action.
    pub fn plans_url(&self) -> String {
        format!("{}/account/plans", self.platform_url())
    }
}

/// `Authorization: Bearer <token>`, or `None` when the request carries none.
fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(axum::http::header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
        .map(str::trim)
        .filter(|token| !token.is_empty())
}

async fn resolve_caller(state: &McpState, headers: &HeaderMap) -> Option<Principal> {
    let token = bearer_token(headers)?;
    crate::auth::resolve_bearer(&state.pool, &state.auth.config, token)
        .await
        .unwrap_or(None)
}

fn rpc_error(id: Option<Value>, code: i64, message: impl Into<String>) -> Response {
    rpc_error_with_status(id, code, message, StatusCode::OK)
}

/// A JSON-RPC error with a non-200 transport status (the 400 the spec
/// demands for an unsupported `MCP-Protocol-Version`).
fn rpc_error_with_status(
    id: Option<Value>,
    code: i64,
    message: impl Into<String>,
    status: StatusCode,
) -> Response {
    let id = id.unwrap_or(Value::Null);
    (
        status,
        axum::Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": code, "message": message.into()},
        })),
    )
        .into_response()
}
fn rpc_result(id: Value, result: Value) -> Response {
    (
        StatusCode::OK,
        axum::Json(json!({"jsonrpc": "2.0", "id": id, "result": result})),
    )
        .into_response()
}

#[cfg(test)]
impl McpState {
    /// A live state for tests: memory store, temp dirs, fake deploys, no
    /// network. The data dir is leaked so mirrors survive the whole test.
    pub fn for_tests(pool: SqlitePool, auth: AuthState) -> Self {
        let dir = tempfile::tempdir().expect("mcp test dir");
        let data_dir = dir.path().to_path_buf();
        std::mem::forget(dir);
        let fleets = FleetManager::new(crate::fleet::manager::ManagerSettings {
            data_dir: data_dir.clone(),
            cello_bin: "cello".to_string(),
            storage: crate::fleet::manager::FleetStorage {
                endpoint: "http://127.0.0.1:1".to_string(),
                region: "us-east-1".to_string(),
                bucket: "outer-mcp-test".to_string(),
                credentials: crate::store::credentials::CredentialSource::Static {
                    access_key_id: "outeraccess".to_string(),
                    secret_access_key: "outersecretoutersecretoutersecret12".to_string(),
                },
            },
            cgroups: None,
            memory_max_bytes: 512 * 1024 * 1024,
            cpu_max: "50000 100000".to_string(),
            sleep_after: Duration::from_secs(1800),
            credential_refresh_after: Duration::from_secs(6 * 86400),
            wake_timeout: Duration::from_secs(30),
            wake_concurrency: 4,
            secrets_key: crate::secrets::SecretsKey::test_key(),
            always_on_max: 10,
            preview_max: 20,
        });
        Self {
            pool,
            auth,
            store: Store::memory(),
            git: GitConfig::new(data_dir.join("git"), None),
            sync: GitSync::default(),
            deploys: Deploys::fake(FakeOutcome::success()),
            fleets,
            alloc: Allocation {
                uid_range: (210000, 210003),
                port_range: (18000, 18003),
            },
            secrets_key: crate::secrets::SecretsKey::test_key(),
            unsub_key: b"outer-test-unsub-key".to_vec(),
            domain: "outer.localhost".to_string(),
            apps_domain: "outer.localhost".to_string(),
            app_scheme: "http".to_string(),
            app_port_suffix: String::new(),
            jev: None,
            crawl: crate::config::CrawlConfig::default(),
            hosted_crawl: None,
            tool_wait: Duration::from_millis(200),
            inactivity: crate::inactivity::Windows::default(),
            browser: None,
            look_tokens: crate::look_tokens::LookTokens::new(),
            rollback_locks: RollbackLocks::default(),
            billing: crate::billing::BillingState::Disabled {
                platform_base: "http://outer.localhost".to_string(),
            },
            delete_cfg: crate::apps::delete::DeleteConfig {
                data_dir: data_dir.clone(),
                cgroups: None,
                apps_domain: "outer.localhost".to_string(),
                cache_purge: None,
            },
            egress: crate::fleet::egress::EgressFirewall::disabled(),
            purges: crate::deploy::pipeline::PurgeTasks::default(),
            noite: {
                let stub = crate::platform::noite_stub::spawn_sync();
                Some(
                    crate::platform::NoitePlatform::for_tests(&stub.base)
                        .with_object_endpoint(&stub.base),
                )
            },
            hosted_only: false,
        }
    }

    /// Tests override this when they need an enabled signer: the default
    /// is disabled (no `STRIPE_*` in the test env), and refusals point at
    /// the console plan card.
    pub fn with_billing(mut self, billing: crate::billing::BillingState) -> Self {
        self.billing = billing;
        self
    }
}

/// `POST /mcp`: one JSON-RPC message in, one JSON response out. The whole
/// request is taken so oversized bodies are refused before they load.
pub async fn mcp_handler(
    State(app): State<crate::http::AppState>,
    req: axum::extract::Request,
) -> Response {
    let state = &app.mcp;
    let (parts, body) = req.into_parts();
    let headers = parts.headers;
    // DNS-rebinding guard (2025-11-25 transport): a present `Origin` that is
    // not an allowed page is refused with 403 before the body even loads. A
    // missing `Origin` is fine — non-browser MCP clients do not send one.
    if let Some(origin) = headers.get("origin") {
        let origin = origin.to_str().unwrap_or("");
        if !origin_allowed(origin) {
            return (StatusCode::FORBIDDEN, "Origin not allowed").into_response();
        }
    }
    let peer = parts
        .extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0);
    let body = match axum::body::to_bytes(body, MAX_BODY_BYTES).await {
        Ok(body) => body,
        Err(_) => {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                "request body over the 32 MiB cap",
            )
                .into_response();
        }
    };
    let message: Value = match serde_json::from_slice(&body) {
        Ok(message) => message,
        Err(_) => return rpc_error(extract_id(&body), -32700, "Parse error"),
    };
    let Some(message) = message.as_object() else {
        return rpc_error(None, -32600, "Invalid Request: expected an object");
    };
    if message.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return rpc_error(
            clone_id(message),
            -32600,
            "Invalid Request: jsonrpc must be \"2.0\"",
        );
    }
    let id = clone_id(message);
    let notification = id.is_none();
    let Some(method) = message.get("method").and_then(Value::as_str) else {
        if notification {
            return StatusCode::ACCEPTED.into_response();
        }
        return rpc_error(id, -32600, "Invalid Request: missing method");
    };
    let params = message.get("params").cloned().unwrap_or(Value::Null);
    // The 2025-06-18/2025-11-25 transport: after `initialize` negotiates the
    // revision, the client repeats it on every request. An unsupported
    // revision is the client's bug: 400 with a JSON-RPC error. `initialize`
    // itself negotiates (unknown falls back to the newest), so only the
    // other methods are checked.
    if method != "initialize" {
        if let Some(version) = headers.get("mcp-protocol-version") {
            let version = version.to_str().unwrap_or("").trim();
            if !PROTOCOL_VERSIONS.contains(&version) {
                return rpc_error_with_status(
                    id.clone(),
                    -32600,
                    format!("Invalid Request: unsupported MCP-Protocol-Version {version:?}"),
                    StatusCode::BAD_REQUEST,
                );
            }
        }
    }

    match method {
        "initialize" => {
            let id = match id {
                Some(id) => id,
                None => return StatusCode::ACCEPTED.into_response(),
            };
            handle_initialize(state, &headers, id, &params).await
        }
        "ping" => {
            let id = match id {
                Some(id) => id,
                None => return StatusCode::ACCEPTED.into_response(),
            };
            rpc_result(id, json!({}))
        }
        "tools/list" => {
            let id = match id {
                Some(id) => id,
                None => return StatusCode::ACCEPTED.into_response(),
            };
            let tools: Vec<Value> = registry::registry()
                .iter()
                .map(|t| {
                    let mut entry = json!({
                        "name": t.name,
                        "title": registry::title_of(t.name),
                        "description": t.description,
                        "inputSchema": t.input_schema,
                        "annotations": t.hints.to_json(&registry::title_of(t.name)),
                    });
                    if let Some(schema) = &t.output_schema {
                        entry["outputSchema"] = schema.clone();
                    }
                    entry
                })
                .collect();
            rpc_result(id, json!({"tools": tools}))
        }
        "tools/call" => {
            let id = match id {
                Some(id) => id,
                None => return StatusCode::ACCEPTED.into_response(),
            };
            handle_call(state, &headers, peer, id, &params).await
        }
        _ if method.starts_with("notifications/") => {
            match id {
                // A notification carries no `id` by definition; one that
                // does is a malformed request, answered with a JSON-RPC
                // error instead of the bare 202.
                Some(id) => rpc_error(
                    Some(id),
                    -32600,
                    "Invalid Request: notifications must not include an id",
                ),
                None => StatusCode::ACCEPTED.into_response(),
            }
        }
        _ => {
            if notification {
                return StatusCode::ACCEPTED.into_response();
            }
            rpc_error(id, -32601, format!("Method not found: {method}"))
        }
    }
}

/// The `id` of a body that failed to parse as JSON: best effort, else null.
fn extract_id(body: &[u8]) -> Option<Value> {
    serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| v.get("id").cloned())
}

fn clone_id(message: &serde_json::Map<String, Value>) -> Option<Value> {
    match message.get("id") {
        None | Some(Value::Null) => None,
        Some(id) => Some(id.clone()),
    }
}

async fn handle_initialize(
    state: &McpState,
    headers: &HeaderMap,
    id: Value,
    params: &Value,
) -> Response {
    let requested = params.get("protocolVersion").and_then(Value::as_str);
    let Some(requested) = requested else {
        return rpc_error(
            Some(id),
            -32602,
            "Invalid params: protocolVersion is required",
        );
    };
    let negotiated = if PROTOCOL_VERSIONS.contains(&requested) {
        requested.to_string()
    } else {
        LATEST_PROTOCOL.to_string()
    };
    // Record who is connecting, for the validation stats (spec §8.1).
    if let Some(caller) = resolve_caller(state, headers).await {
        if let (Some(name), Some(version)) = (
            params
                .get("clientInfo")
                .and_then(|c| c.get("name"))
                .and_then(Value::as_str),
            params
                .get("clientInfo")
                .and_then(|c| c.get("version"))
                .and_then(Value::as_str),
        ) {
            if !name.is_empty() {
                let _ =
                    crate::auth::record_client_info(&state.pool, &caller.credential, name, version)
                        .await;
            }
        }
    }
    rpc_result(
        id,
        json!({
            "protocolVersion": negotiated,
            "capabilities": {"tools": {"listChanged": false}},
            "serverInfo": {
                "name": "outer",
                "title": SERVER_TITLE,
                "version": env!("CARGO_PKG_VERSION"),
                "description": SERVER_DESCRIPTION,
                "websiteUrl": SERVER_WEBSITE_URL,
                "icons": [{"src": SERVER_ICON_SRC, "mimeType": "image/svg+xml", "sizes": ["any"]}],
            },
            "instructions": INSTRUCTIONS,
        }),
    )
}

/// Whether a present `Origin` header comes from a page the MCP endpoint
/// serves. Browsers send `Origin` on cross-site POSTs; non-browser MCP
/// clients (CLIs, IDE agents, directory backends) send none, and a missing
/// header is therefore allowed. Anything else — including `"null"` — is
/// refused: only our own site and the directory clients' web origins may
/// drive the endpoint from a browser.
fn origin_allowed(origin: &str) -> bool {
    let Some(host) = origin_host(origin) else {
        return false;
    };
    if host == "localhost" || host == "127.0.0.1" || host == "::1" {
        return true;
    }
    // Our own site, plus the web origins the directory clients connect
    // from (custom connectors and MCP apps run in their pages).
    const SUFFIXES: &[&str] = &["outer.now", "claude.ai", "chatgpt.com", "openai.com"];
    SUFFIXES
        .iter()
        .any(|suffix| host == *suffix || host.ends_with(&format!(".{suffix}")))
}

/// The lowercase host of an `Origin` header value, or `None` when it is not
/// an `http(s)` origin at all.
fn origin_host(origin: &str) -> Option<String> {
    let (scheme, rest) = origin.trim().split_once("://")?;
    if scheme != "https" && scheme != "http" {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next()?;
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(bracketed) = authority.strip_prefix('[') {
        bracketed.split(']').next()?
    } else if let Some((host, port)) = authority.rsplit_once(':') {
        if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) {
            host
        } else {
            authority
        }
    } else {
        authority
    };
    if host.is_empty() {
        return None;
    }
    Some(host.to_ascii_lowercase())
}

async fn handle_call(
    state: &McpState,
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
    id: Value,
    params: &Value,
) -> Response {
    let name = params.get("name").and_then(Value::as_str);
    let Some(name) = name else {
        return rpc_error(Some(id), -32602, "Invalid params: name is required");
    };
    let Some(def) = registry::registry()
        .iter()
        .find(|t| t.name == name)
        .cloned()
    else {
        return rpc_error(Some(id), -32602, format!("unknown tool {name:?}"));
    };
    let args = params.get("arguments").cloned();
    // Lazy auth (spec §6.1): the gate lives in the HTTP handler, before the
    // tool runs. Anonymous callers see the same `tools/list` — only calling
    // a non-`Public` tool without a token answers 401.
    let caller = resolve_caller(state, headers).await;
    // Owner activity (spec §7.8): any authenticated tool call stamps the
    // account, plus the touched app when the caller has a role on it. Runs
    // before the tool so a refused call still counts as activity, and never
    // alters the outcome.
    if let Some(caller) = caller.as_ref() {
        let app_slug = args
            .as_ref()
            .and_then(|v| v.get("app"))
            .and_then(Value::as_str);
        crate::inactivity::record_call(
            &state.pool,
            &caller.account_id,
            &caller.email,
            app_slug,
            crate::apps::now_ms(),
        )
        .await;
    }
    if def.access != registry::Access::Public && caller.is_none() {
        return (
            StatusCode::UNAUTHORIZED,
            [(
                axum::http::header::WWW_AUTHENTICATE,
                crate::auth::www_authenticate(&state.auth.config),
            )],
            "Sign in to Outer to use this tool",
        )
            .into_response();
    }
    let client_ip =
        crate::http::client_ip::client_ip(headers, state.auth.config.behind_tunnel, peer);
    let ctx = tools::Ctx {
        state,
        principal: caller,
        client_ip: client_ip.clone(),
    };
    // The agent action log (spec §13.1): time the call, then record one row
    // for app-targeting tools. Recording runs after the result is computed
    // and never alters it: a failed insert only warns.
    let started = std::time::Instant::now();
    let outcome = tools::dispatch(name, args.clone(), &ctx).await;
    let duration_ms = started.elapsed().as_millis().min(i64::MAX as u128) as i64;
    if let Some(caller) = ctx.principal.as_ref() {
        actions::record(
            &state.pool,
            caller,
            name,
            args.as_ref(),
            &outcome,
            duration_ms,
        )
        .await;
    }
    // Tool telemetry (migration 0015): every call, spawned so the insert
    // never slows the response. Only scalar facts reach the row — never
    // arguments or outputs.
    telemetry::spawn_record(
        state.pool.clone(),
        telemetry::RecordReq::from_outcome(
            name,
            ctx.principal.clone(),
            client_ip.clone(),
            args.as_ref(),
            &outcome,
            duration_ms,
        ),
    );
    match outcome {
        Ok(result) => rpc_result(id, result),
        Err(tools::CallError::Rpc(code, message)) => {
            if code == -32602 {
                // Argument-shape failures name the tool, the field and the
                // expected shape, and log the rejected shape (types and keys
                // only, never values) so the next failure tells us what the
                // client sent.
                let shape = arg_shape(args.as_ref());
                tracing::info!(tool = name, shape = %shape, "rejected tool arguments");
                let detail = message.strip_prefix("invalid params: ").unwrap_or(&message);
                let message = detail
                    .strip_prefix(&format!("{name}: "))
                    .map(|rest| format!("{name}: {rest}"))
                    .unwrap_or_else(|| format!("{name}: invalid params: {detail}"));
                rpc_error_data(
                    Some(id),
                    code,
                    message,
                    json!({"tool": name, "shape": shape}),
                )
            } else {
                rpc_error(Some(id), code, message)
            }
        }
        Err(tools::CallError::Tool(err)) => rpc_result(id, err.into_result()),
    }
}

/// The `data` of a `-32602` error plus [`arg_shape`].
fn rpc_error_data(
    id: Option<Value>,
    code: i64,
    message: impl Into<String>,
    data: Value,
) -> Response {
    let id = id.unwrap_or(Value::Null);
    (
        StatusCode::OK,
        axum::Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": code, "message": message.into(), "data": data},
        })),
    )
        .into_response()
}

/// The rejected argument's shape: JSON types and keys only, never values
/// (bounded: at most 5 array elements, 4 levels deep).
fn arg_shape(args: Option<&Value>) -> Value {
    match args {
        None | Some(Value::Null) => Value::Null,
        Some(value) => shape_of(value, 0),
    }
}

fn shape_of(value: &Value, depth: usize) -> Value {
    if depth > 4 {
        return json!(shape_name(value));
    }
    match value {
        Value::Null => json!("null"),
        Value::Bool(_) => json!("boolean"),
        Value::Number(_) => json!("number"),
        Value::String(_) => json!("string"),
        Value::Array(items) => {
            let mut shapes: Vec<Value> = items
                .iter()
                .take(5)
                .map(|item| shape_of(item, depth + 1))
                .collect();
            if items.len() > 5 {
                shapes.push(json!("..."));
            }
            Value::Array(shapes)
        }
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, item)| (key.clone(), shape_of(item, depth + 1)))
                .collect(),
        ),
    }
}

/// The bare type name for a value past the shape depth cap.
fn shape_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}
