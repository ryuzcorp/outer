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

use crate::auth::{AuthState, Principal};
use crate::store::Store;

/// Protocol revisions the handler speaks. The server answers the client's
/// revision when it knows it, else the newest one.
pub const PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-11-25"];
pub const LATEST_PROTOCOL: &str = "2025-11-25";

/// What Outer is, in domain terms (some clients read only this much). The
/// length test pins it at or under 512 chars. It states what the server
/// offers — never workflow orders, how the model should behave, or pointers
/// to documents that can change without the connector changing.
pub const INSTRUCTIONS: &str = "Outer is an app cloud for AI agents: each app is an Ilha + Void site at https://<slug>.outer.now, with code, a D1 database, files, secrets and scheduled jobs. Every app builds on ilha, @ilha/ui-sdk and coatx. Drafts stage edits, deploys build and publish, previews trial changes before going live. Tools also cover logs, errors and metrics, database queries and backups, sharing and visitor access, collaborators, custom domains, and account keys and connections.";

/// The stable public asset the `initialize` icons point at (the square
/// transparent master in `apps/website/public/brand/mark.svg`).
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

/// Per-app serialization shared by deploys, rollbacks, deletes, renames
/// and wakes. One map, two namespaces: the app deploy lock (by app id,
/// taken across a whole delete/rename so no deploy can start mid-flight)
/// and the slug wake lock (by slug; hosted apps have no local fleet to
/// wake, but the lock still serializes slug-keyed lifecycle work such as
/// rename prefix cleanup against a racing delete/rename).
#[derive(Debug, Clone, Default)]
pub struct AppLocks {
    inner: Arc<std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
}

impl AppLocks {
    fn slot(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.inner
            .lock()
            .expect("app locks poisoned")
            .entry(key.to_string())
            .or_default()
            .clone()
    }

    /// The app's deploy mutex: `delete_app` and rename hold it across the
    /// whole operation so no deploy can start mid-delete/-rename.
    pub fn app_lock(&self, app_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.slot(&format!("app:{app_id}"))
    }

    /// The slug's wake mutex (formerly the fleet manager's): no wake,
    /// rename or delete lifecycle step for this slug interleaves another.
    pub fn wake_lock(&self, slug: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.slot(&format!("slug:{slug}"))
    }
}

/// `studio_exec` run slots plus its HTTP client (the tool itself lives in
/// [`tools::studio`]). One run at a time per account, four overall:
/// anything busier is refused retryably, never queued. The wiring comes
/// from [`crate::auth::AuthConfig::studio`], never from here.
#[derive(Clone)]
pub struct StudioExec {
    caps: std::sync::Arc<StudioCaps>,
}

struct StudioCaps {
    global: std::sync::Arc<tokio::sync::Semaphore>,
    running: std::sync::Mutex<std::collections::HashSet<String>>,
    http: reqwest::Client,
}

/// The permits one `studio_exec` run holds to the end. Dropping them frees
/// the account and global slots (the account entry leaves the set, so it
/// never grows past the live runs).
pub struct StudioPermits {
    caps: std::sync::Arc<StudioCaps>,
    account: String,
    _global: tokio::sync::OwnedSemaphorePermit,
}

impl std::fmt::Debug for StudioPermits {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StudioPermits")
            .field("account", &self.account)
            .finish_non_exhaustive()
    }
}

impl StudioExec {
    /// Four runs overall, one per account, one HTTP client.
    pub fn new() -> Self {
        Self {
            caps: std::sync::Arc::new(StudioCaps {
                global: std::sync::Arc::new(tokio::sync::Semaphore::new(4)),
                running: std::sync::Mutex::new(std::collections::HashSet::new()),
                http: reqwest::Client::builder()
                    .connect_timeout(std::time::Duration::from_secs(10))
                    .build()
                    .expect("the studio HTTP client builds without network"),
            }),
        }
    }

    /// The process-wide Studio HTTP client.
    pub fn http(&self) -> &reqwest::Client {
        &self.caps.http
    }

    /// Hold one account slot and one global slot, or refuse with the
    /// message the tool answers retryably. Never waits: a busy account
    /// means the caller retried into a running run.
    pub fn try_run(&self, account_id: &str) -> Result<StudioPermits, String> {
        {
            let mut running = self.caps.running.lock().expect("studio slots poisoned");
            if !running.insert(account_id.to_string()) {
                return Err(
                    "one studio run at a time per account; wait for it to finish, then try again"
                        .to_string(),
                );
            }
        }
        let global = self.caps.global.clone().try_acquire_owned();
        let Ok(global) = global else {
            self.caps
                .running
                .lock()
                .expect("studio slots poisoned")
                .remove(account_id);
            return Err(
                "Outer runs at most 4 studio runs at once; try again in a minute".to_string(),
            );
        };
        Ok(StudioPermits {
            caps: self.caps.clone(),
            account: account_id.to_string(),
            _global: global,
        })
    }
}

impl Default for StudioExec {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for StudioPermits {
    fn drop(&mut self) {
        self.caps
            .running
            .lock()
            .expect("studio slots poisoned")
            .remove(&self.account);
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
    /// Per-app deploy locks and per-slug wake locks (see [`AppLocks`]).
    pub locks: AppLocks,
    /// Set on the first shutdown signal (and by a release handoff): new
    /// deploys refuse retryably while the process drains. Shared with the
    /// shutdown path in `main.rs`.
    pub draining: Arc<std::sync::atomic::AtomicBool>,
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
    /// At most one rollback runs per app (fails fast otherwise).
    pub rollback_locks: RollbackLocks,
    /// `studio_exec` wiring plus its run slots (see [`StudioExec`]).
    pub studio: StudioExec,
    /// Stripe billing (spec §14.2) for the console plan card and the
    /// webhook. MCP refusals never touch it: they link the informational
    /// plans page instead of minting checkout links. `Disabled` on localhost
    /// dev without `STRIPE_*`.
    pub billing: crate::billing::BillingState,
    /// What `delete_app` wipes and purges: dirs, edge host, zone.
    pub delete_cfg: crate::apps::delete::DeleteConfig,
    /// Hosted Noite client (`OUTER_NOITE_*`); `None` leaves no client
    /// configured, so `create_app` and hosted deploy refuse (local dev and
    /// tests boot without one).
    pub noite: Option<crate::platform::NoitePlatform>,
    /// Test-only owner of the temp dir `delete_cfg.data_dir` points into.
    /// `for_tests` keeps it here so the dir lives exactly as long as the
    /// state (and its clones) instead of being leaked; `None` in production.
    #[cfg(test)]
    #[allow(dead_code)]
    pub test_data_dir: Option<Arc<tempfile::TempDir>>,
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
    /// True while this process drains (SIGTERM) or a release handoff is
    /// open: deploy paths refuse new deploys retryably up front.
    pub fn is_draining(&self) -> bool {
        self.draining.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// The shared drain flag for the shutdown path, which sets it on the
    /// first signal and waits for in-flight requests to finish.
    pub fn drain_handle(&self) -> Arc<std::sync::atomic::AtomicBool> {
        self.draining.clone()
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
    /// A live state for tests: memory store, temp dirs, the hosted stub,
    /// no network. The temp data dir is owned by the returned state (see
    /// `test_data_dir`), so it lives exactly as long as the test needs it.
    pub fn for_tests(pool: SqlitePool, auth: AuthState) -> Self {
        let dir = tempfile::tempdir().expect("mcp test dir");
        let data_dir = dir.path().to_path_buf();
        Self {
            pool,
            auth,
            store: Store::memory(),
            locks: AppLocks::default(),
            draining: Arc::new(std::sync::atomic::AtomicBool::new(false)),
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
            rollback_locks: RollbackLocks::default(),
            billing: crate::billing::BillingState::Disabled {
                platform_base: "http://outer.localhost".to_string(),
            },
            studio: StudioExec::new(),
            delete_cfg: crate::apps::delete::DeleteConfig {
                data_dir: data_dir.clone(),
                apps_domain: "outer.localhost".to_string(),
            },
            noite: {
                let stub = crate::platform::noite_stub::spawn_sync();
                Some(
                    crate::platform::NoitePlatform::for_tests(&stub.base)
                        .with_object_endpoint(&stub.base),
                )
            },
            test_data_dir: Some(Arc::new(dir)),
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
            // `studio_exec` is absent for everyone but allowed accounts:
            // the listing, like the call, hides it.
            let caller = resolve_caller(state, &headers).await;
            let tools: Vec<Value> = registry::registry()
                .iter()
                .filter(|t| {
                    t.name != "studio_exec"
                        || tools::studio::studio_visible(
                            &state.auth.config,
                            caller.as_ref().map(|c| c.account_id.as_str()),
                        )
                        .is_some()
                })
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
    // `studio_exec` hides like an unknown tool for everyone but allowed
    // accounts: the same `-32602`, the same text.
    if name == "studio_exec"
        && tools::studio::studio_visible(
            &state.auth.config,
            caller.as_ref().map(|c| c.account_id.as_str()),
        )
        .is_none()
    {
        return rpc_error(Some(id), -32602, format!("unknown tool {name:?}"));
    }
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
