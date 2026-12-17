//! Edge decision server: the Outer side of Noite's v2 external edge
//! authorization hook (stack spec §4.5, Noite's pinned wire).
//!
//! Noite's edge asks this server, over a protected Unix socket only, whether
//! one already-validated app request may proceed. Outer answers with the
//! visitor policy it already owns — PIN/password access, adults-only, the
//! serving states — and never with app bytes: `204` allows, a small closed
//! status set carries a bounded challenge page or a plain refusal, and every
//! answer is HMAC-signed.
//!
//! Trust boundary:
//!   - The listener is a protected Unix socket: no TCP form, no redirects,
//!     no proxy, a parent directory with no group/other bits owned by root
//!     or this process, and a real socket inode.
//!   - Request identity is entirely inside the signed JSON body (Noite's
//!     validated project id, host, surface, method/path/query, attested
//!     client IP and only the reserved gate cookies). No client header is
//!     trusted or echoed.
//!   - The app is resolved by `app.noite_project_id`; an unknown id, a
//!     stale row, a native row with a leftover id, a host/surface mismatch
//!     or a non-live serving state is a denial, never a public allow.
//!   - Response bodies are generated pages or short constants. App names are
//!     HTML-escaped; hashes, secrets, cookies and arbitrary page bytes never
//!     leave this module.

use std::collections::{HashMap, VecDeque};
use std::path::{Component, Path};
use std::sync::{Arc, Mutex};

use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::post;
use axum::Router;
use hmac::{Hmac, KeyInit, Mac};
use serde::Deserialize;
use sha2::Sha256;
use sqlx::SqlitePool;
use std::os::unix::fs::FileTypeExt;

use crate::access::{
    AccessKey, AccessMode, COOKIE_NAME as ACCESS_COOKIE, COOKIE_TTL_MS as ACCESS_TTL_MS,
};
use crate::age::{AgeKey, COOKIE_NAME as AGE_COOKIE, COOKIE_TTL_MS as AGE_TTL_MS};
use crate::apps::{self, App};
use crate::config::EdgeAuthConfig;
use crate::http::proxy::CrawlHooks;
use crate::http::report;
use crate::platform::ingress::EdgeIngress;
use crate::platform::PlatformKind;

/// The one canonical challenge path the edge routes here (Noite's
/// `NOITE_EDGE_AUTH_CHALLENGE_PATH`, under the `/.outer` state prefix).
/// Exact match only: no prefix, alias, dot segment or encoding variant.
pub const CHALLENGE_PATH: &str = "/.outer/access";

/// The one canonical browser-telemetry beacon path Noite intercepts on
/// app-shape routes and hands to this hook by path (`POST` only, exact
/// match on both the decoded and the escaped path).
pub const BEACON_PATH: &str = "/_outer/b";

const AUTH_RESOURCE: &str = "/v1/edge-auth";
const REQUEST_VERSION: &str = "2";
const USER_AGENT: &str = "noite-edge-auth/2";
const TIMESTAMP_WINDOW_SECS: i64 = 60;
const MAX_BODY_BYTES: usize = 32 * 1024;
const MAX_FORM_BYTES: usize = 8 * 1024;
const MAX_FIELD_BYTES: usize = 8 * 1024;
const MAX_COOKIE_BYTES: usize = 4 * 1024;
const REPLAY_WINDOW_SECS: i64 = 120;
const REPLAY_MAX: usize = 4096;

/// Validate the protected parent of the hook socket. Used both at config
/// parse time and again before binding, so the check cannot be skipped by a
/// directory replaced after boot.
pub fn validate_socket_parent(socket: &Path) -> Result<(), String> {
    if !socket.is_absolute() {
        return Err("must be an absolute Unix-socket path".to_string());
    }
    if socket
        .components()
        .any(|c| matches!(c, Component::CurDir | Component::ParentDir))
    {
        return Err("must not contain `.` or `..` components".to_string());
    }
    if socket.file_name().is_none() {
        return Err("must name a socket file".to_string());
    }
    let parent = socket
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| "must have a parent directory".to_string())?;
    let meta = std::fs::symlink_metadata(parent)
        .map_err(|err| format!("parent {} cannot be inspected: {err}", parent.display()))?;
    if meta.file_type().is_symlink() {
        return Err("parent must be a real directory, not a symlink".to_string());
    }
    if !meta.is_dir() {
        return Err("parent must be a directory".to_string());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.mode() & 0o077 != 0 {
            return Err(
                "parent must not be group/other accessible (mode 0700 or tighter)".to_string(),
            );
        }
        if meta.uid() != 0 && meta.uid() != current_uid() {
            return Err(
                "parent must be owned by root or this process (the tenant uids must not own it)"
                    .to_string(),
            );
        }
    }
    Ok(())
}

#[cfg(unix)]
fn current_uid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// Bind the hook socket and serve it on the current runtime. Returns the
/// task handle; the caller aborts it on shutdown. Binding is synchronous so
/// a bad path refuses the boot instead of failing every request later.
#[allow(clippy::too_many_arguments)]
pub async fn spawn(
    config: &EdgeAuthConfig,
    pool: SqlitePool,
    apps_domain: String,
    domain: String,
    access_key: Option<AccessKey>,
    age_key: Option<AgeKey>,
    ingress: Option<Arc<EdgeIngress>>,
    crawl_hooks: Option<CrawlHooks>,
    verify_permits: Arc<tokio::sync::Semaphore>,
) -> anyhow::Result<tokio::task::JoinHandle<()>> {
    validate_socket_parent(&config.socket).map_err(anyhow::Error::msg)?;
    match std::fs::symlink_metadata(&config.socket) {
        Ok(meta) if meta.file_type().is_socket() => {
            std::fs::remove_file(&config.socket)?;
        }
        Ok(_) => anyhow::bail!(
            "OUTER_EDGE_AUTH_SOCKET={} exists and is not a Unix socket",
            config.socket.display()
        ),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    let listener = tokio::net::UnixListener::bind(&config.socket)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&config.socket, std::fs::Permissions::from_mode(0o600))?;
        let meta = std::fs::symlink_metadata(&config.socket)?;
        if !meta.file_type().is_socket() {
            anyhow::bail!("bound edge-auth endpoint is not a Unix socket");
        }
    }
    let state = Arc::new(EdgeState {
        pool,
        secret: config.secret.clone(),
        apps_domain,
        domain,
        access_key,
        age_key,
        ingress,
        crawl_hooks,
        verify_permits,
        replay: Mutex::new(ReplayCache::new(REPLAY_MAX)),
    });
    let app = Router::new()
        .route(AUTH_RESOURCE, post(handle))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(state);
    tracing::info!(socket = %config.socket.display(), "edge decision server listening");
    Ok(tokio::spawn(async move {
        if let Err(err) = axum::serve(listener, app).await {
            tracing::error!(error = %err, "edge decision server stopped");
        }
    }))
}

/// Every domain suffix an app host may use: the apps domain and, when
/// different, the platform domain.
pub fn host_bases(apps_domain: &str, domain: &str) -> Vec<String> {
    let apps = apps_domain.trim_matches('.').to_ascii_lowercase();
    let platform = domain.trim_matches('.').to_ascii_lowercase();
    let mut bases = vec![apps];
    if platform != bases[0] {
        bases.push(platform);
    }
    bases
}

/// Resolve a preview host to the noite-flagged app that owns it: the flat
/// `<slug-prefix>-p-<hash8>` form or the legacy two-level form. A flat host
/// matching two apps is ambiguous and resolves to nothing (fail closed); the
/// legacy middle label is the exact slug. A native app never matches.
pub async fn resolve_preview_host(
    pool: &SqlitePool,
    host: &str,
    bases: &[String],
) -> anyhow::Result<Option<App>> {
    let mut found: Option<App> = None;
    for app in apps::list(pool).await? {
        if app.platform != PlatformKind::Noite
            || !crate::platform::policy::preview_host_matches(&app.slug, host, bases)
        {
            continue;
        }
        if found.is_some() {
            return Ok(None);
        }
        found = Some(app);
    }
    Ok(found)
}

/// Bounded replay window: insertion-ordered ids with timestamps. At
/// capacity the oldest id is evicted (and may then be replayed once), never
/// a global deny: the hook must not fail every request under load. Only
/// signed requests enter, so an attacker cannot pressure the map, and each
/// operation stays O(1) amortized with a hard capacity bound.
struct ReplayCache {
    entries: HashMap<String, i64>,
    order: VecDeque<String>,
    capacity: usize,
}

impl ReplayCache {
    fn new(capacity: usize) -> Self {
        Self {
            entries: HashMap::with_capacity(capacity.min(1024)),
            order: VecDeque::with_capacity(capacity.min(1024)),
            capacity: capacity.max(1),
        }
    }

    fn remember(&mut self, request_id: &str, now: i64) -> bool {
        while let Some(front) = self.order.front() {
            let expired = self
                .entries
                .get(front)
                .is_none_or(|at| now.saturating_sub(*at) >= REPLAY_WINDOW_SECS);
            if !expired {
                break;
            }
            let front = self.order.pop_front().expect("front exists");
            self.entries.remove(&front);
        }
        if self.entries.contains_key(request_id) {
            return false;
        }
        while self.entries.len() >= self.capacity {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
        self.entries.insert(request_id.to_string(), now);
        self.order.push_back(request_id.to_string());
        true
    }
}

struct EdgeState {
    pool: SqlitePool,
    secret: String,
    apps_domain: String,
    domain: String,
    access_key: Option<AccessKey>,
    age_key: Option<AgeKey>,
    /// Hosted ingress attestation (`OUTER_NOITE_EDGE` only). While the
    /// proven `/ready` proof is missing, stale or mismatched, every decision
    /// denies: an unproven loopback allowlist means a tenant uid could have
    /// spoofed the forwarding headers the request was gated on.
    ingress: Option<Arc<EdgeIngress>>,
    /// The proxy's already-wired after-live hooks (`None` in tests and on
    /// installs without them): a report still queues and the sweep remains
    /// the backstop. The report handler starts no task of its own.
    crawl_hooks: Option<CrawlHooks>,
    /// Shared Argon2 verification budget (`crate::auth::VERIFY_PERMITS`).
    verify_permits: Arc<tokio::sync::Semaphore>,
    replay: Mutex<ReplayCache>,
}

impl EdgeState {
    fn bases(&self) -> Vec<String> {
        host_bases(&self.apps_domain, &self.domain)
    }

    fn remember(&self, request_id: &str, now: i64) -> bool {
        self.replay.lock().unwrap().remember(request_id, now)
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Payload {
    version: u8,
    request_id: String,
    project_id: String,
    host: String,
    surface: String,
    method: String,
    path: String,
    escaped_path: String,
    query: String,
    client_ip: String,
    #[serde(default)]
    cookies: Option<HashMap<String, String>>,
    #[serde(default)]
    form: Option<String>,
    /// The edge consumed a one-time Noite look token for this request
    /// before calling the hook (the credential itself never reaches the
    /// hook). Absent on an older edge: no bypass, exactly as today.
    #[serde(default)]
    look: bool,
    /// Only the edge's non-forwarding hand-back signs this claim.
    #[serde(default)]
    beacon: bool,
}

impl Payload {
    fn validate(&self) -> Result<(), &'static str> {
        if self.version != 2 {
            return Err("body version");
        }
        if self.request_id.len() != 32
            || !self
                .request_id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err("request id");
        }
        if self.project_id.is_empty()
            || self.project_id.len() > 128
            || !self.project_id.bytes().all(|b| b.is_ascii_graphic())
        {
            return Err("project id");
        }
        if canonical_host(&self.host).as_deref() != Some(self.host.as_str()) {
            return Err("host");
        }
        if !matches!(self.surface.as_str(), "live" | "preview") {
            return Err("surface");
        }
        if self.method.is_empty()
            || self.method.len() > 16
            || !self.method.bytes().all(|b| b.is_ascii_uppercase())
        {
            return Err("method");
        }
        if !valid_path(&self.path) || !valid_path(&self.escaped_path) {
            return Err("path");
        }
        if !escapes_to(&self.escaped_path, &self.path) {
            return Err("path decode");
        }
        // An old edge can sign this exact POST for an ordinary fleet
        // request. Never send it an age-exempt allow, even on rollback.
        let canonical_beacon =
            self.method == "POST" && self.path == BEACON_PATH && self.escaped_path == BEACON_PATH;
        if self.beacon != canonical_beacon {
            return Err("beacon dispatch");
        }
        if self.query.len() > MAX_FIELD_BYTES || self.query.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Err("query");
        }
        if self.client_ip.parse::<std::net::IpAddr>().is_err() {
            return Err("client ip");
        }
        if let Some(cookies) = &self.cookies {
            if cookies.len() > 2 {
                return Err("cookies");
            }
            for (name, value) in cookies {
                if name != ACCESS_COOKIE && name != AGE_COOKIE {
                    return Err("cookie name");
                }
                if value.len() > MAX_COOKIE_BYTES || value.bytes().any(|b| b < 0x20 || b == 0x7f) {
                    return Err("cookie value");
                }
            }
        }
        if let Some(form) = &self.form {
            if self.method != "POST" {
                return Err("form outside the challenge");
            }
            let challenge = self.path == CHALLENGE_PATH && self.escaped_path == CHALLENGE_PATH;
            let report = self.path == report::PATH && self.escaped_path == report::PATH;
            if !challenge && !report {
                return Err("form outside the challenge");
            }
            let decoded =
                base64::Engine::decode(&base64::engine::general_purpose::STANDARD, form.as_bytes())
                    .map_err(|_| "form encoding")?;
            // The challenge keeps its pinned 8 KiB; the report handler owns
            // its 16 KiB answer (413) so the size class survives as a signed
            // report status instead of becoming a generic payload denial.
            if challenge && decoded.len() > MAX_FORM_BYTES {
                return Err("form size");
            }
        }
        Ok(())
    }

    fn form_bytes(&self) -> Option<Vec<u8>> {
        let form = self.form.as_deref()?;
        base64::Engine::decode(&base64::engine::general_purpose::STANDARD, form.as_bytes()).ok()
    }

    /// The same-host relative target a challenge redirects back to.
    fn next(&self) -> String {
        let mut raw = self.escaped_path.clone();
        if !self.query.is_empty() {
            raw.push('?');
            raw.push_str(&self.query);
        }
        crate::access::sanitize_next(&raw).to_string()
    }
}

fn valid_path(path: &str) -> bool {
    path.starts_with('/')
        && path.len() <= MAX_FIELD_BYTES
        && !path.bytes().any(|b| b < 0x20 || b == 0x7f || b == b'\\')
}

/// The escaped path percent-decodes to exactly the signed decoded path.
fn escapes_to(escaped: &str, decoded: &str) -> bool {
    percent_encoding::percent_decode_str(escaped)
        .decode_utf8()
        .ok()
        .as_deref()
        == Some(decoded)
}

fn canonical_host(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.len() > 253 || raw != raw.to_ascii_lowercase() {
        return None;
    }
    if raw.starts_with('.') || raw.ends_with('.') || raw.contains("..") {
        return None;
    }
    for label in raw.split('.') {
        if label.is_empty() || label.len() > 63 || label.starts_with('-') || label.ends_with('-') {
            return None;
        }
        if !label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return None;
        }
    }
    Some(raw.to_string())
}

async fn handle(State(state): State<Arc<EdgeState>>, headers: HeaderMap, body: Bytes) -> Response {
    let now = unix_seconds();
    if let Err(reason) = verify_request(&state.secret, &headers, &body, now) {
        tracing::warn!(reason, "edge-auth request rejected before signature");
        return unsigned(StatusCode::SERVICE_UNAVAILABLE, "authorization unavailable");
    }
    let payload: Payload = match serde_json::from_slice(&body) {
        Ok(payload) => payload,
        Err(_) => {
            tracing::warn!("edge-auth request body is not the pinned v2 JSON");
            return unsigned(StatusCode::SERVICE_UNAVAILABLE, "authorization unavailable");
        }
    };
    if let Err(reason) = payload.validate() {
        tracing::warn!(reason, "edge-auth request failed validation");
        return signed(
            &state,
            &payload.request_id,
            Answer::text(StatusCode::FORBIDDEN, "invalid authorization request"),
        );
    }
    if !state.remember(&payload.request_id, now) {
        tracing::warn!(project = %payload.project_id, "edge-auth request replayed");
        return signed(
            &state,
            &payload.request_id,
            Answer::text(StatusCode::FORBIDDEN, "replayed authorization request"),
        );
    }
    let answer = decide(&state, &payload).await;
    if answer.fail_closed {
        tracing::warn!(project = %payload.project_id, "edge-auth side effect failed; failing closed");
        return unsigned(StatusCode::SERVICE_UNAVAILABLE, "authorization unavailable");
    }
    // Hyper drops a response body for HEAD on the wire; the edge verifies
    // the bytes it actually read, so sign the empty body too.
    let answer = if payload.method == "HEAD" {
        answer.without_body()
    } else {
        answer
    };
    signed(&state, &payload.request_id, answer)
}

fn verify_request(
    secret: &str,
    headers: &HeaderMap,
    body: &[u8],
    now: i64,
) -> Result<(), &'static str> {
    let content_type = header(headers, "content-type").ok_or("content type")?;
    let media = content_type.split(';').next().unwrap_or("").trim();
    if !media.eq_ignore_ascii_case("application/json") {
        return Err("content type");
    }
    if header(headers, "user-agent") != Some(USER_AGENT) {
        return Err("user agent");
    }
    if header(headers, "x-noite-edge-auth") != Some(REQUEST_VERSION) {
        return Err("header version");
    }
    let timestamp = header(headers, "x-noite-edge-auth-timestamp").ok_or("timestamp")?;
    if timestamp.is_empty() || !timestamp.bytes().all(|b| b.is_ascii_digit()) {
        return Err("timestamp");
    }
    let timestamp: i64 = timestamp.parse().map_err(|_| "timestamp")?;
    if now.saturating_sub(timestamp).abs() > TIMESTAMP_WINDOW_SECS {
        return Err("timestamp window");
    }
    let signature = header(headers, "x-noite-edge-auth-signature").ok_or("signature")?;
    let claimed = signature.strip_prefix("sha256=").ok_or("signature")?;
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC key");
    mac.update(timestamp.to_string().as_bytes());
    mac.update(b".");
    mac.update(body);
    let claimed = hex::decode(claimed).map_err(|_| "signature")?;
    mac.verify_slice(&claimed).map_err(|_| "signature")
}

fn header<'a>(headers: &'a HeaderMap, name: &'static str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

async fn decide(state: &EdgeState, payload: &Payload) -> Answer {
    if let Some(ingress) = state.ingress.as_ref() {
        if let Err(reason) = ingress.is_ready() {
            tracing::warn!(reason = %reason, "edge-auth denied: hosted ingress not proven");
            return Answer::text(StatusCode::SERVICE_UNAVAILABLE, "This app is unavailable.");
        }
    }
    // The payload is already signature- and shape-checked, so an exact
    // canonical report path is safe to classify here. Report denials below
    // answer the same private 404 ordinary traffic can never use to probe
    // which project owns a host; lookup failures fail closed instead.
    let report_request = payload.path == report::PATH && payload.escaped_path == report::PATH;
    let app = match apps::get_by_noite_project_id(&state.pool, &payload.project_id).await {
        Ok(Some(app)) => app,
        Ok(None) => {
            tracing::warn!(project = %payload.project_id, "edge-auth for an unknown project");
            if report_request {
                return Answer::text(StatusCode::NOT_FOUND, "no such page").private();
            }
            return Answer::text(StatusCode::FORBIDDEN, "This app is unavailable.");
        }
        Err(err) => {
            tracing::warn!(project = %payload.project_id, error = %format!("{err:#}"), "edge-auth app lookup failed");
            if report_request {
                return Answer::fail_closed();
            }
            return Answer::text(StatusCode::FORBIDDEN, "This app is unavailable.");
        }
    };
    let surface = match payload.surface.as_str() {
        "live" => crate::platform::policy::HostedSurface::Live,
        "preview" => crate::platform::policy::HostedSurface::Preview,
        _ if report_request => {
            return Answer::text(StatusCode::NOT_FOUND, "no such page").private();
        }
        _ => return Answer::text(StatusCode::FORBIDDEN, "This app is unavailable."),
    };
    let verdict = if report_request {
        crate::platform::policy::authorize_report_host(
            &state.pool,
            &app,
            &payload.host,
            surface,
            &state.bases(),
        )
        .await
    } else if payload.beacon {
        crate::platform::policy::authorize_beacon_host(
            &state.pool,
            &app,
            &payload.host,
            surface,
            &state.bases(),
        )
        .await
    } else {
        crate::platform::policy::authorize_host_look(
            &state.pool,
            &app,
            &payload.host,
            surface,
            &state.bases(),
            payload.look,
        )
        .await
    };
    match verdict {
        Ok(crate::platform::policy::HostedVerdict::Authorized) => {}
        Ok(crate::platform::policy::HostedVerdict::Denied(reason)) => {
            tracing::warn!(
                project = %payload.project_id,
                app = %app.slug,
                host = %payload.host,
                surface = %payload.surface,
                reason = reason.as_str(),
                "edge-auth policy denied"
            );
            if report_request {
                return Answer::text(StatusCode::NOT_FOUND, "no such page").private();
            }
            return Answer::text(StatusCode::FORBIDDEN, "This app is unavailable.");
        }
        Err(err) => {
            tracing::warn!(project = %payload.project_id, app = %app.slug, error = %format!("{err:#}"), "edge-auth policy lookup failed");
            if report_request {
                return Answer::fail_closed();
            }
            return Answer::text(StatusCode::FORBIDDEN, "This app is unavailable.");
        }
    }
    // The report is the product's own page (spec §15.2): dispatch it after
    // the signed host/project proof but before the live gate, so a known
    // held, suspended, stopped, paused or pre-first-deploy tenant can still
    // be reported. `authorize_report_host` already refused expired, and this
    // answer never carries an allow, cookie or redirect.
    if report_request {
        return report_flow(state, &app, payload).await;
    }
    let now_ms = apps::now_ms();
    let access_gated = app.access_mode != AccessMode::Open;
    let access_ok = !access_gated || access_cookie_ok(state, &app, payload, now_ms);
    let age_ok = !app.adults_only || age_cookie_ok(state, &app, payload, now_ms);
    // The browser-telemetry beacon (Noite intercepts `POST /_outer/b`
    // after its state page, before the fleet): the visitor gate is the
    // access gate only — an adults-only app still records a beacon from
    // an access-admitted visitor, and a consumed look token never widens
    // it. On allow Noite hands the beacon to its loopback intake; on
    // refusal the edge mirrors this private 401. Never a cookie, never a
    // redirect, never the age or lock pages.
    if payload.beacon {
        if access_ok {
            return Answer::allow();
        }
        return Answer::text(StatusCode::UNAUTHORIZED, "This app is private.").private();
    }
    let challenge = payload.path == CHALLENGE_PATH && payload.escaped_path == CHALLENGE_PATH;
    if challenge {
        return challenge_flow(
            state,
            &app,
            payload,
            access_gated,
            access_ok,
            age_ok,
            now_ms,
        )
        .await;
    }
    // A canonical machine webhook bypasses the visitor gate exactly as the
    // native proxy does: both the decoded and the escaped path must be the
    // canonical form, so no encoding or dot-segment alias can widen it.
    if payload.path == payload.escaped_path && canonical_webhook(&payload.method, &payload.path) {
        return Answer::allow();
    }
    // A consumed look token bypasses the PIN gate only, exactly like a
    // native console-capture token: it never bypasses the adults-only
    // gate below, and the challenge and webhook paths above keep their
    // answers unchanged (the challenge still sees the cookie verdicts).
    if !access_ok && !payload.look {
        if payload.method == "GET" || payload.method == "HEAD" {
            return Answer::html(
                StatusCode::UNAUTHORIZED,
                lock_page(&app, &payload.next(), None),
            );
        }
        return Answer::text(StatusCode::UNAUTHORIZED, "This app is private.");
    }
    if !age_ok {
        if payload.method == "GET" || payload.method == "HEAD" {
            return Answer::html(
                StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS,
                crate::age::render_age_page_at(
                    CHALLENGE_PATH,
                    Some("age"),
                    app.name.as_deref().unwrap_or(&app.slug),
                    &payload.next(),
                ),
            );
        }
        return Answer::text(StatusCode::FORBIDDEN, "This app is for adults (18+).");
    }
    Answer::allow()
}

/// The product-owned report over the signed hook: GET serves the one form,
/// POST feeds the exact 16 KiB form to the shared handler, and anything else
/// is the relay's "no such page". Answers are 200/400/404/413/429 only;
/// cookies, redirects and allow never occur. An internal queue/rate failure
/// is the hook's fail-closed path (unsigned 503), never a fabricated report
/// status.
async fn report_flow(state: &EdgeState, app: &App, payload: &Payload) -> Answer {
    let reply = match payload.method.as_str() {
        "GET" => report::Reply::Form,
        "POST" => {
            let form = payload.form_bytes().unwrap_or_default();
            match report::submit(
                &state.pool,
                app,
                Some(&payload.client_ip),
                &form,
                state.crawl_hooks.as_ref(),
                apps::now_ms(),
            )
            .await
            {
                Ok(reply) => reply,
                Err(err) => {
                    tracing::warn!(
                        app = %app.slug,
                        error = %format!("{err:#}"),
                        "edge report handler failed; failing closed"
                    );
                    return Answer::fail_closed();
                }
            }
        }
        _ => report::Reply::NotFound,
    };
    let rendered = reply.render();
    let retry_after = (rendered.status == StatusCode::TOO_MANY_REQUESTS)
        .then_some(rendered.retry_after)
        .flatten();
    Answer {
        status: rendered.status,
        location: None,
        cookies: Vec::new(),
        content_type: Some(rendered.content_type.to_string()),
        body: rendered.body.into_bytes(),
        fail_closed: false,
        private: false,
        retry_after,
    }
    .private()
}

async fn challenge_flow(
    state: &EdgeState,
    app: &App,
    payload: &Payload,
    access_gated: bool,
    access_ok: bool,
    age_ok: bool,
    now_ms: i64,
) -> Answer {
    if !access_gated && !app.adults_only {
        return Answer::text(StatusCode::NOT_FOUND, "no such page");
    }
    match payload.method.as_str() {
        "GET" | "HEAD" => {
            if access_ok && age_ok {
                return Answer::redirect(payload.next(), None);
            }
            if !access_ok {
                return Answer::html(
                    StatusCode::UNAUTHORIZED,
                    lock_page(app, &payload.next(), None),
                );
            }
            Answer::html(
                StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS,
                crate::age::render_age_page_at(
                    CHALLENGE_PATH,
                    Some("age"),
                    app.name.as_deref().unwrap_or(&app.slug),
                    &payload.next(),
                ),
            )
        }
        "POST" => {
            let Some(bytes) = payload.form_bytes() else {
                return Answer::text(StatusCode::FORBIDDEN, "invalid challenge form");
            };
            let fields = crate::moderation::crawl::parse_form(&bytes);
            let next = fields
                .get("next")
                .map(|raw| crate::access::sanitize_next(raw))
                .unwrap_or("/");
            match fields.get("kind").map(String::as_str) {
                Some("unlock") if access_gated => {
                    unlock(state, app, payload, &fields, next, now_ms).await
                }
                Some("age") if app.adults_only => {
                    let Some(key) = state.age_key.as_ref() else {
                        return Answer::text(StatusCode::FORBIDDEN, "This app is unavailable.");
                    };
                    let value = crate::age::mint_cookie(key, &app.id, now_ms, &payload.host);
                    Answer::redirect(
                        next.to_string(),
                        Some(format!(
                            "{AGE_COOKIE}={value}; Secure; HttpOnly; SameSite=Lax; Path=/; Max-Age={}",
                            AGE_TTL_MS / 1000
                        )),
                    )
                }
                _ => Answer::text(StatusCode::FORBIDDEN, "invalid challenge form"),
            }
        }
        _ => Answer::text(StatusCode::FORBIDDEN, "invalid challenge method"),
    }
}

async fn unlock(
    state: &EdgeState,
    app: &App,
    payload: &Payload,
    fields: &HashMap<String, String>,
    next: &str,
    now_ms: i64,
) -> Answer {
    let Some(expected) = app.access_hash.as_deref() else {
        return Answer::text(StatusCode::FORBIDDEN, "This app is unavailable.");
    };
    let Some(key) = state.access_key.as_ref() else {
        return Answer::text(StatusCode::FORBIDDEN, "This app is unavailable.");
    };
    let client = Some(payload.client_ip.as_str());
    match crate::access::check_attempt(&state.pool, client, &app.id, app.access_mode, now_ms).await
    {
        Err(err) => {
            tracing::warn!(app = %app.slug, error = %format!("{err:#}"), "edge-auth unlock ledger failed");
            return Answer::text(StatusCode::FORBIDDEN, "This app is unavailable.");
        }
        Ok(Err(retry_after)) => {
            return Answer::text(
                StatusCode::TOO_MANY_REQUESTS,
                &format!(
                    "Too many tries. Try again in {} minutes.",
                    crate::access::retry_minutes(retry_after)
                ),
            );
        }
        Ok(Ok(())) => {}
    }
    let secret = fields.get("secret").map(String::as_str).unwrap_or("");
    let Ok(_permit) = state.verify_permits.try_acquire() else {
        return Answer::text(StatusCode::TOO_MANY_REQUESTS, "Too many tries. Try again.");
    };
    if crate::access::verify_secret(expected, secret).await {
        let value =
            crate::access::mint_cookie(key, &app.id, app.access_version, now_ms, &payload.host);
        Answer::redirect(
            next.to_string(),
            Some(format!(
                "{ACCESS_COOKIE}={value}; Secure; HttpOnly; SameSite=Lax; Path=/; Max-Age={}",
                ACCESS_TTL_MS / 1000
            )),
        )
    } else {
        if let Err(err) = crate::access::record_failure(&state.pool, client, &app.id, now_ms).await
        {
            tracing::warn!(app = %app.slug, error = %format!("{err:#}"), "edge-auth unlock ledger write failed");
        }
        Answer::html(
            StatusCode::UNAUTHORIZED,
            lock_page(app, next, Some("wrong")),
        )
    }
}

fn lock_page(app: &App, next: &str, error: Option<&str>) -> String {
    crate::access::render_lock_page_at(
        CHALLENGE_PATH,
        Some("unlock"),
        app.name.as_deref().unwrap_or(&app.slug),
        app.access_mode,
        next,
        error,
    )
}

fn access_cookie_ok(state: &EdgeState, app: &App, payload: &Payload, now_ms: i64) -> bool {
    let Some(key) = state.access_key.as_ref() else {
        return false;
    };
    payload.cookies.as_ref().is_some_and(|cookies| {
        cookies.get(ACCESS_COOKIE).is_some_and(|value| {
            crate::access::verify_cookie(
                key,
                value,
                &app.id,
                app.access_version,
                now_ms,
                &payload.host,
            )
        })
    })
}

fn age_cookie_ok(state: &EdgeState, app: &App, payload: &Payload, now_ms: i64) -> bool {
    let Some(key) = state.age_key.as_ref() else {
        return false;
    };
    payload.cookies.as_ref().is_some_and(|cookies| {
        cookies.get(AGE_COOKIE).is_some_and(|value| {
            crate::age::verify_cookie(key, value, &app.id, now_ms, &payload.host)
        })
    })
}

fn canonical_webhook(method: &str, path: &str) -> bool {
    let Ok(method) = axum::http::Method::from_bytes(method.as_bytes()) else {
        return false;
    };
    crate::access::is_webhook_bypass(&method, path)
}

struct Answer {
    status: StatusCode,
    location: Option<String>,
    cookies: Vec<String>,
    content_type: Option<String>,
    body: Vec<u8>,
    /// A report side effect failed before an answer existed: the hook must
    /// fail closed with an unsigned 503, never a signed status the edge could
    /// mistake for a report outcome.
    fail_closed: bool,
    /// A report page: private and non-indexable at this surface too, not
    /// only wherever the relay serves it.
    private: bool,
    /// The shared report handler's retry delay, carried only on a 429.
    retry_after: Option<u64>,
}

impl Answer {
    fn allow() -> Self {
        Self {
            status: StatusCode::NO_CONTENT,
            location: None,
            cookies: Vec::new(),
            content_type: None,
            body: Vec::new(),
            fail_closed: false,
            private: false,
            retry_after: None,
        }
    }

    fn text(status: StatusCode, body: &str) -> Self {
        Self {
            status,
            location: None,
            cookies: Vec::new(),
            content_type: Some("text/plain; charset=utf-8".to_string()),
            body: body.as_bytes().to_vec(),
            fail_closed: false,
            private: false,
            retry_after: None,
        }
    }

    fn html(status: StatusCode, body: String) -> Self {
        Self {
            status,
            location: None,
            cookies: Vec::new(),
            content_type: Some("text/html; charset=utf-8".to_string()),
            body: body.into_bytes(),
            fail_closed: false,
            private: false,
            retry_after: None,
        }
    }

    fn redirect(location: String, cookie: Option<String>) -> Self {
        Self {
            status: StatusCode::SEE_OTHER,
            location: Some(location),
            cookies: cookie.into_iter().collect(),
            content_type: None,
            body: Vec::new(),
            fail_closed: false,
            private: false,
            retry_after: None,
        }
    }

    /// The hook failure path: the caller answers an unsigned 503.
    fn fail_closed() -> Self {
        Self {
            status: StatusCode::SERVICE_UNAVAILABLE,
            location: None,
            cookies: Vec::new(),
            content_type: None,
            body: Vec::new(),
            fail_closed: true,
            private: false,
            retry_after: None,
        }
    }

    fn private(mut self) -> Self {
        self.private = true;
        self
    }

    fn without_body(mut self) -> Self {
        self.body.clear();
        self.content_type = None;
        self
    }
}

fn signed(state: &EdgeState, request_id: &str, answer: Answer) -> Response {
    let location = answer.location.clone().unwrap_or_default();
    let cookies = answer.cookies.join("\n");
    let mut material = Vec::with_capacity(
        answer.body.len() + location.len() + cookies.len() + request_id.len() + 32,
    );
    material.extend_from_slice(b"response\n");
    material.extend_from_slice(request_id.as_bytes());
    material.push(b'\n');
    material.extend_from_slice(answer.status.as_str().as_bytes());
    material.push(b'\n');
    material.extend_from_slice(location.as_bytes());
    material.push(b'\n');
    material.extend_from_slice(cookies.as_bytes());
    material.push(b'\n');
    material.extend_from_slice(&answer.body);
    let signature = hmac_hex(state.secret.as_bytes(), &material);
    let mut builder = Response::builder().status(answer.status).header(
        "x-noite-edge-auth-response-signature",
        format!("sha256={signature}"),
    );
    if answer.private {
        builder = builder
            .header("cache-control", "no-store")
            .header("x-robots-tag", "noindex, nofollow");
    }
    if answer.status == StatusCode::TOO_MANY_REQUESTS {
        if let Some(retry_after) = answer.retry_after {
            builder = builder.header("retry-after", retry_after.to_string());
        }
    }
    if let Some(content_type) = answer.content_type {
        builder = builder.header("content-type", content_type);
    }
    if let Some(location) = answer.location {
        builder = builder.header("location", location);
    }
    for cookie in answer.cookies {
        builder = builder.header("set-cookie", cookie);
    }
    builder.body(Body::from(answer.body)).unwrap()
}

fn unsigned(status: StatusCode, body: &str) -> Response {
    Response::builder()
        .status(status)
        .header("content-type", "text/plain; charset=utf-8")
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn hmac_hex(secret: &[u8], data: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).expect("HMAC key");
    mac.update(data);
    hex::encode(mac.finalize().into_bytes())
}

fn unix_seconds() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use base64::Engine as _;
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt as _;
    use std::sync::atomic::{AtomicU64, Ordering};

    const SECRET: &str = "edge-test-secret-0123456789abcdef";

    struct Fixture {
        pool: SqlitePool,
        _dir: tempfile::TempDir,
    }

    async fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("outer.sqlite"))
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO user (id, email, lastActiveAt, createdAt, updatedAt) \
             VALUES ('a1', 'owner@example.com', 0, 0, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        // Test shorthand for the policy slice's durable tables. After 0011
        // lands db::open creates the real shape first and these IF NOT
        // EXISTS statements are no-ops; insert_app seeds a ready row from
        // whatever shape is present.
        for sql in [
            "CREATE TABLE IF NOT EXISTS app_hosted_policy (app_id TEXT PRIMARY KEY, generation INTEGER NOT NULL DEFAULT 1, ready_generation INTEGER NOT NULL DEFAULT 1, demote_domains INTEGER NOT NULL DEFAULT 0, last_attempt_at INTEGER, last_error TEXT, updated_at INTEGER NOT NULL DEFAULT 0)",
            "CREATE TABLE IF NOT EXISTS app_hosted_domain (app_id TEXT NOT NULL, hostname TEXT NOT NULL, generation INTEGER NOT NULL, PRIMARY KEY (app_id, hostname))",
        ] {
            sqlx::query(sql).execute(&pool).await.unwrap();
        }
        Fixture { pool, _dir: dir }
    }

    async fn insert_app(
        pool: &SqlitePool,
        id: &str,
        slug: &str,
        project: Option<&str>,
        platform: &str,
    ) {
        sqlx::query(
            "INSERT INTO app (id, slug, owner_id, uid, port, internal_port, visibility, \
             last_activity_at, created_at, last_deploy_sha, platform, noite_project_id) \
             VALUES (?, ?, 'a1', (SELECT COALESCE(MAX(uid), 200000) + 1 FROM app), \
             (SELECT COALESCE(MAX(port), 30000) + 1 FROM app), \
             (SELECT COALESCE(MAX(internal_port), 38000) + 1 FROM app), 'public', 0, 1000, '0123456789abcdef0123456789abcdef01234567', ?, ?)",
        )
        .bind(id)
        .bind(slug)
        .bind(platform)
        .bind(project)
        .execute(pool)
        .await
        .unwrap();
        seed_test_policy(pool, id).await;
    }

    /// Seed a ready policy row from the live table shape, so this fixture
    /// keeps working before and after the policy slice's 0011 migration.
    async fn seed_test_policy(pool: &SqlitePool, app_id: &str) {
        let columns: Vec<(String, String, i64, Option<String>)> = sqlx::query_as(
            "SELECT name, type, \"notnull\", dflt_value FROM pragma_table_info('app_hosted_policy')",
        )
        .fetch_all(pool)
        .await
        .expect("inspect app_hosted_policy");
        let mut names = vec![
            "app_id".to_string(),
            "generation".to_string(),
            "ready_generation".to_string(),
        ];
        let mut values = vec!["?".to_string(), "1".to_string(), "1".to_string()];
        if columns
            .iter()
            .any(|(name, _, _, _)| name == "applied_index")
        {
            names.push("applied_index".to_string());
            // The fixture's app visibility is 'public'.
            values.push("'index'".to_string());
        }
        for (name, kind, notnull, default) in columns {
            if names.contains(&name) || notnull == 0 || default.is_some() {
                continue;
            }
            let value = if kind.to_ascii_uppercase().contains("TEXT") {
                "''".to_string()
            } else {
                "0".to_string()
            };
            names.push(name);
            values.push(value);
        }
        let sql = format!(
            "INSERT INTO app_hosted_policy ({}) VALUES ({})",
            names.join(", "),
            values.join(", ")
        );
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(app_id)
            .execute(pool)
            .await
            .expect("seed app_hosted_policy");
    }

    async fn gate(pool: &SqlitePool, app_id: &str, mode: &str, secret: &str, adults: bool) {
        let hash = crate::access::hash_secret(secret).await.unwrap();
        sqlx::query(
            "UPDATE app SET access_mode = ?, access_hash = ?, access_version = 1, adults_only = ? WHERE id = ?",
        )
        .bind(mode)
        .bind(hash)
        .bind(i64::from(adults))
        .bind(app_id)
        .execute(pool)
        .await
        .unwrap();
    }

    fn state(pool: SqlitePool) -> Arc<EdgeState> {
        state_with_ingress(pool, None)
    }

    fn state_with_ingress(pool: SqlitePool, ingress: Option<Arc<EdgeIngress>>) -> Arc<EdgeState> {
        Arc::new(EdgeState {
            pool,
            secret: SECRET.to_string(),
            apps_domain: "outer.test".to_string(),
            domain: "outer.test".to_string(),
            access_key: Some(AccessKey::test_key()),
            age_key: Some(AgeKey::test_key()),
            ingress,
            crawl_hooks: None,
            verify_permits: Arc::new(tokio::sync::Semaphore::new(crate::auth::VERIFY_PERMITS)),
            replay: Mutex::new(ReplayCache::new(REPLAY_MAX)),
        })
    }

    fn new_request_id() -> String {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        format!("{:032x}", NEXT.fetch_add(1, Ordering::SeqCst))
    }

    fn req_payload(
        project: &str,
        host: &str,
        surface: &str,
        method: &str,
        path: &str,
        cookies: &[(&str, &str)],
        form: Option<&[u8]>,
    ) -> serde_json::Value {
        let cookies: serde_json::Map<String, serde_json::Value> = cookies
            .iter()
            .map(|(name, value)| (name.to_string(), json!(value)))
            .collect();
        let mut payload = json!({
            "version": 2,
            "request_id": new_request_id(),
            "project_id": project,
            "host": host,
            "surface": surface,
            "method": method,
            "path": path,
            "escaped_path": path,
            "query": "",
            "client_ip": "203.0.113.9",
        });
        if !cookies.is_empty() {
            payload["cookies"] = serde_json::Value::Object(cookies);
        }
        if let Some(form) = form {
            payload["form"] = json!(base64::engine::general_purpose::STANDARD.encode(form));
        }
        payload
    }

    fn sign(body: &[u8], timestamp: i64) -> (HeaderMap, Bytes) {
        let mut mac = Hmac::<Sha256>::new_from_slice(SECRET.as_bytes()).unwrap();
        mac.update(timestamp.to_string().as_bytes());
        mac.update(b".");
        mac.update(body);
        let signature = format!("sha256={}", hex::encode(mac.finalize().into_bytes()));
        let mut headers = HeaderMap::new();
        headers.insert("content-type", "application/json".parse().unwrap());
        headers.insert("user-agent", "noite-edge-auth/2".parse().unwrap());
        headers.insert("x-noite-edge-auth", "2".parse().unwrap());
        headers.insert(
            "x-noite-edge-auth-timestamp",
            timestamp.to_string().parse().unwrap(),
        );
        headers.insert("x-noite-edge-auth-signature", signature.parse().unwrap());
        (headers, Bytes::from(body.to_vec()))
    }

    async fn call_raw(
        state: &Arc<EdgeState>,
        headers: HeaderMap,
        body: Bytes,
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        let res = handle(State(state.clone()), headers, body).await;
        let (parts, body) = res.into_parts();
        let bytes = to_bytes(body, 1024 * 1024).await.unwrap().to_vec();
        (parts.status, parts.headers, bytes)
    }

    async fn call(
        state: &Arc<EdgeState>,
        payload: &serde_json::Value,
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        let raw = serde_json::to_vec(payload).unwrap();
        let (headers, body) = sign(&raw, unix_seconds());
        call_raw(state, headers, body).await
    }

    /// Like [`call`], with a fresh request id: for multi-step probes whose
    /// assertions do not pin the id.
    async fn call_fresh(
        state: &Arc<EdgeState>,
        payload: &serde_json::Value,
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        let mut payload = payload.clone();
        payload["request_id"] = json!(new_request_id());
        call(state, &payload).await
    }

    fn expected_signature(
        request_id: &str,
        status: StatusCode,
        headers: &HeaderMap,
        body: &[u8],
    ) -> String {
        let location = headers
            .get("location")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let cookies: Vec<&str> = headers
            .get_all("set-cookie")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect();
        let mut material = Vec::new();
        material.extend_from_slice(b"response\n");
        material.extend_from_slice(request_id.as_bytes());
        material.push(b'\n');
        material.extend_from_slice(status.as_str().as_bytes());
        material.push(b'\n');
        material.extend_from_slice(location.as_bytes());
        material.push(b'\n');
        material.extend_from_slice(cookies.join("\n").as_bytes());
        material.push(b'\n');
        material.extend_from_slice(body);
        let mut mac = Hmac::<Sha256>::new_from_slice(SECRET.as_bytes()).unwrap();
        mac.update(&material);
        format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
    }

    fn assert_signed(request_id: &str, status: StatusCode, headers: &HeaderMap, body: &[u8]) {
        let claimed = headers
            .get("x-noite-edge-auth-response-signature")
            .and_then(|v| v.to_str().ok())
            .expect("response signature");
        assert_eq!(
            claimed,
            expected_signature(request_id, status, headers, body),
            "response signature must cover status, location, cookies and body"
        );
    }

    fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
        headers.get_all("set-cookie").iter().find_map(|value| {
            let text = value.to_str().ok()?;
            let head = text.split(';').next()?;
            let (got, value) = head.split_once('=')?;
            (got == name).then(|| value.to_string())
        })
    }

    #[tokio::test]
    async fn unproven_hosted_ingress_denies_every_decision() {
        let fix = fixture().await;
        insert_app(&fix.pool, "app-1", "shop", Some("h-1"), "noite").await;
        // A handle that was never probed cannot attest the loopback guard;
        // the decision must deny before any policy/app lookup, even for an
        // otherwise public, live, correctly-owned request.
        let ingress = crate::platform::ingress::EdgeIngress::new(
            crate::platform::ingress::EdgeIngressConfig {
                ready_url: "http://127.0.0.1:9/ready".to_string(),
                expected_bind: "127.0.0.1:8091".to_string(),
                trusted_uid: unsafe { libc::geteuid() },
                socket: None,
            },
        );
        let state = state_with_ingress(fix.pool.clone(), Some(ingress));
        let payload = req_payload("h-1", "shop.outer.test", "live", "GET", "/", &[], None);
        let (status, headers, body) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "unproven ingress");
        assert_signed(
            payload["request_id"].as_str().unwrap(),
            status,
            &headers,
            &body,
        );
    }

    #[tokio::test]
    async fn forged_stale_and_wrong_version_requests_get_no_decision() {
        let fix = fixture().await;
        insert_app(&fix.pool, "app-1", "shop", Some("h-1"), "noite").await;
        let state = state(fix.pool.clone());
        let payload = req_payload("h-1", "shop.outer.test", "live", "GET", "/", &[], None);
        let raw = serde_json::to_vec(&payload).unwrap();

        // Valid signature, tampered body.
        let (headers, _) = sign(&raw, unix_seconds());
        let (status, out, _) = call_raw(&state, headers, Bytes::from_static(b"{}")).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(out.get("x-noite-edge-auth-response-signature").is_none());

        // Stale timestamp (outside ±60 s).
        let (headers, body) = sign(&raw, unix_seconds() - 120);
        let (status, _, _) = call_raw(&state, headers, body).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

        // Wrong wire version.
        let (mut headers, body) = sign(&raw, unix_seconds());
        headers.insert("x-noite-edge-auth", "1".parse().unwrap());
        let (status, _, _) = call_raw(&state, headers, body).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn unknown_native_stale_and_mismatched_hosts_are_signed_denials() {
        let fix = fixture().await;
        insert_app(&fix.pool, "app-1", "shop", Some("h-1"), "noite").await;
        insert_app(&fix.pool, "app-2", "old", Some("h-stale"), "native").await;
        let state = state(fix.pool.clone());

        let request_id = new_request_id();
        let mut payload = req_payload(
            "h-unknown",
            "shop.outer.test",
            "live",
            "GET",
            "/",
            &[],
            None,
        );
        payload["request_id"] = json!(request_id);
        let (status, headers, out) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_signed(&request_id, status, &headers, &out);

        let request_id = new_request_id();
        let mut payload = req_payload("h-stale", "old.outer.test", "live", "GET", "/", &[], None);
        payload["request_id"] = json!(request_id);
        let (status, headers, out) = call(&state, &payload).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "a native row must never admit"
        );
        assert_signed(&request_id, status, &headers, &out);

        let request_id = new_request_id();
        let mut payload = req_payload("h-1", "other.outer.test", "live", "GET", "/", &[], None);
        payload["request_id"] = json!(request_id);
        let (status, headers, out) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "foreign live host");
        assert_signed(&request_id, status, &headers, &out);

        let request_id = new_request_id();
        let mut payload = req_payload("h-1", "shop.outer.test", "preview", "GET", "/", &[], None);
        payload["request_id"] = json!(request_id);
        let (status, headers, out) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "live host as preview");
        assert_signed(&request_id, status, &headers, &out);

        // Outer's serving state stays authoritative even when Noite asks.
        sqlx::query("UPDATE app SET desired_state = 'stopped' WHERE id = 'app-1'")
            .execute(&fix.pool)
            .await
            .unwrap();
        let payload = req_payload("h-1", "shop.outer.test", "live", "GET", "/", &[], None);
        let (status, _, _) = call(&state, &payload).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "stopped app must not be admitted"
        );
    }

    #[tokio::test]
    async fn pin_challenge_and_cookie_round_trip() {
        let fix = fixture().await;
        insert_app(&fix.pool, "app-1", "shop", Some("h-1"), "noite").await;
        gate(&fix.pool, "app-1", "pin", "1234", false).await;
        let state = state(fix.pool.clone());

        let payload = req_payload("h-1", "shop.outer.test", "live", "GET", "/items", &[], None);
        let (status, headers, out) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let html = String::from_utf8(out.clone()).unwrap();
        assert!(html.contains("action=\"/.outer/access\""));
        assert!(html.contains("name=\"kind\" value=\"unlock\""));
        assert!(html.contains("inputmode=\"numeric\""));
        assert_signed(
            payload["request_id"].as_str().unwrap(),
            status,
            &headers,
            &out,
        );

        // Wrong secret renders the same page and records one failure.
        let form = b"kind=unlock&next=%2Fitems&secret=0000";
        let payload = req_payload(
            "h-1",
            "shop.outer.test",
            "live",
            "POST",
            CHALLENGE_PATH,
            &[],
            Some(form),
        );
        let (status, _, out) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(String::from_utf8(out).unwrap().contains("Wrong PIN"));

        // Spend the remaining per-IP PIN budget; the correct secret must
        // not even be hashed past it.
        let now = apps::now_ms();
        for _ in 0..4 {
            sqlx::query(
                "INSERT INTO rate_limit_events (subject, action, created_at) VALUES (?, 'access_fail', ?)",
            )
            .bind("access-ip:203.0.113.9:app-1")
            .bind(now)
            .execute(&fix.pool)
            .await
            .unwrap();
        }
        let form = b"kind=unlock&next=%2Fitems&secret=1234";
        let payload = req_payload(
            "h-1",
            "shop.outer.test",
            "live",
            "POST",
            CHALLENGE_PATH,
            &[],
            Some(form),
        );
        let (status, _, _) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);

        // A fresh client gets through and the signed cookie binds host+app.
        let form = b"kind=unlock&next=%2Fitems%3Fx%3D1&secret=1234";
        let payload = req_payload(
            "h-1",
            "shop.outer.test",
            "live",
            "POST",
            CHALLENGE_PATH,
            &[],
            Some(form),
        );
        let mut payload = payload;
        payload["client_ip"] = json!("198.51.100.7");
        let request_id = payload["request_id"].as_str().unwrap().to_string();
        let (status, headers, out) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(
            headers.get("location").unwrap(),
            "/items?x=1",
            "rooted relative redirect only"
        );
        assert_signed(&request_id, status, &headers, &out);
        let value = cookie_value(&headers, ACCESS_COOKIE).expect("access cookie");
        let now = apps::now_ms();
        assert!(crate::access::verify_cookie(
            &AccessKey::test_key(),
            &value,
            "app-1",
            1,
            now,
            "shop.outer.test"
        ));

        let payload = req_payload(
            "h-1",
            "shop.outer.test",
            "live",
            "GET",
            "/items",
            &[(ACCESS_COOKIE, &value)],
            None,
        );
        let (status, headers, out) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(out.is_empty());
        assert_signed(
            payload["request_id"].as_str().unwrap(),
            status,
            &headers,
            &out,
        );

        // The same cookie on a preview host is a different host scope.
        let payload = req_payload(
            "h-1",
            "shop-p-deadbeef.outer.test",
            "preview",
            "GET",
            "/",
            &[(ACCESS_COOKIE, &value)],
            None,
        );
        let (status, _, _) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    /// `look: true` (the edge consumed a one-time Noite look token) skips
    /// the PIN gate on an ordinary path — never the adults-only gate, and
    /// never the challenge or webhook answers. Absent or false changes
    /// nothing.
    #[tokio::test]
    async fn look_payload_bypasses_pin_only_never_age_challenge_or_webhook() {
        let fix = fixture().await;
        insert_app(&fix.pool, "app-1", "shop", Some("h-1"), "noite").await;
        gate(&fix.pool, "app-1", "pin", "1234", false).await;
        let state = state(fix.pool.clone());
        let look_payload = |payload: serde_json::Value, look: bool| {
            let mut payload = payload;
            payload["look"] = json!(look);
            payload
        };

        // Absent look: the PIN gate answers as before.
        let payload = req_payload("h-1", "shop.outer.test", "live", "GET", "/items", &[], None);
        let (status, _, _) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        // Explicit false is the same refusal.
        let payload = look_payload(payload, false);
        let (status, _, _) = call_fresh(&state, &payload).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        // Look true: allowed, no cookie minted for the browser to keep.
        let payload = look_payload(payload, true);
        let (status, headers, out) = call_fresh(&state, &payload).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(out.is_empty());
        assert!(headers.get_all("set-cookie").iter().next().is_none());

        // The challenge path is unchanged by look: still the lock page.
        let payload = req_payload(
            "h-1",
            "shop.outer.test",
            "live",
            "GET",
            CHALLENGE_PATH,
            &[],
            None,
        );
        let payload = look_payload(payload, true);
        let (status, _, out) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(String::from_utf8(out)
            .unwrap()
            .contains("action=\"/.outer/access\""));

        // The webhook bypass is likewise unchanged (allowed either way).
        let payload = req_payload(
            "h-1",
            "shop.outer.test",
            "live",
            "POST",
            "/webhooks/stripe",
            &[],
            None,
        );
        let (status, _, _) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        // Adults-only still refuses a look render, PIN bypassed or not.
        gate(&fix.pool, "app-1", "pin", "1234", true).await;
        let payload = req_payload("h-1", "shop.outer.test", "live", "GET", "/", &[], None);
        let payload = look_payload(payload, true);
        let (status, _, _) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS);
        // A non-GET look render gets the plain 403, never the PIN page.
        let payload = req_payload(
            "h-1",
            "shop.outer.test",
            "live",
            "POST",
            "/items",
            &[],
            None,
        );
        let payload = look_payload(payload, true);
        let (status, _, out) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "This app is for adults (18+)."
        );
    }

    /// A held app renders only with `look: true`; suspended and expired
    /// stay denied with a look, exactly as without one.
    #[tokio::test]
    async fn look_payload_renders_held_but_never_suspended_or_expired() {
        let fix = fixture().await;
        insert_app(&fix.pool, "app-1", "shop", Some("h-1"), "noite").await;
        let state = state(fix.pool.clone());
        let probe = |look: bool| {
            let mut payload = req_payload("h-1", "shop.outer.test", "live", "GET", "/", &[], None);
            payload["look"] = json!(look);
            payload
        };

        sqlx::query("UPDATE app SET moderation_state = 'held' WHERE id = 'app-1'")
            .execute(&fix.pool)
            .await
            .unwrap();
        let (status, _, _) = call(&state, &probe(false)).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _, _) = call(&state, &probe(true)).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        // Held masks stopped/paused in `decide` precedence: combined rows
        // still deny with a look.
        sqlx::query("UPDATE app SET desired_state = 'stopped' WHERE id = 'app-1'")
            .execute(&fix.pool)
            .await
            .unwrap();
        let (status, _, _) = call(&state, &probe(true)).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        sqlx::query(
            "UPDATE app SET desired_state = 'running', paused_reason = 'quota' WHERE id = 'app-1'",
        )
        .execute(&fix.pool)
        .await
        .unwrap();
        let (status, _, _) = call(&state, &probe(true)).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        sqlx::query("UPDATE app SET paused_reason = NULL WHERE id = 'app-1'")
            .execute(&fix.pool)
            .await
            .unwrap();

        sqlx::query("UPDATE app SET moderation_state = 'suspended' WHERE id = 'app-1'")
            .execute(&fix.pool)
            .await
            .unwrap();
        let (status, _, _) = call(&state, &probe(true)).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        sqlx::query("UPDATE app SET moderation_state = 'ok', expired_at = 1000 WHERE id = 'app-1'")
            .execute(&fix.pool)
            .await
            .unwrap();
        let (status, _, _) = call(&state, &probe(true)).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn adults_only_interstitial_and_age_cookie_round_trip() {
        let fix = fixture().await;
        insert_app(&fix.pool, "app-1", "shop", Some("h-1"), "noite").await;
        gate(&fix.pool, "app-1", "open", "unused", true).await;
        let state = state(fix.pool.clone());

        let payload = req_payload("h-1", "shop.outer.test", "live", "GET", "/", &[], None);
        let (status, headers, out) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS);
        let html = String::from_utf8(out.clone()).unwrap();
        assert!(html.contains("This app is for adults (18+)"));
        assert!(html.contains("name=\"kind\" value=\"age\""));
        assert_signed(
            payload["request_id"].as_str().unwrap(),
            status,
            &headers,
            &out,
        );

        let payload = req_payload(
            "h-1",
            "shop.outer.test",
            "live",
            "POST",
            CHALLENGE_PATH,
            &[],
            Some(b"kind=age&next=%2Fgallery"),
        );
        let request_id = payload["request_id"].as_str().unwrap().to_string();
        let (status, headers, out) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(headers.get("location").unwrap(), "/gallery");
        assert_signed(&request_id, status, &headers, &out);
        let value = cookie_value(&headers, AGE_COOKIE).expect("age cookie");

        let payload = req_payload(
            "h-1",
            "shop.outer.test",
            "live",
            "GET",
            "/",
            &[(AGE_COOKIE, &value)],
            None,
        );
        let (status, _, _) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        // A cookie minted for another host is not a confirmation here.
        let other = crate::age::mint_cookie(
            &AgeKey::test_key(),
            "app-1",
            apps::now_ms(),
            "other.outer.test",
        );
        let payload = req_payload(
            "h-1",
            "shop.outer.test",
            "live",
            "GET",
            "/",
            &[(AGE_COOKIE, &other)],
            None,
        );
        let (status, _, _) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS);
    }

    #[tokio::test]
    async fn challenge_and_webhook_paths_are_exact() {
        let fix = fixture().await;
        insert_app(&fix.pool, "app-1", "shop", Some("h-1"), "noite").await;
        gate(&fix.pool, "app-1", "password", "correct horse", false).await;
        let state = state(fix.pool.clone());

        // Canonical machine webhooks bypass the visitor gate on both paths.
        let payload = req_payload(
            "h-1",
            "shop.outer.test",
            "live",
            "POST",
            "/webhooks/stripe",
            &[],
            None,
        );
        let (status, _, _) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        // A crawler GET stays gated.
        let payload = req_payload(
            "h-1",
            "shop.outer.test",
            "live",
            "GET",
            "/webhooks/stripe",
            &[],
            None,
        );
        let (status, _, _) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // Non-canonical aliases never bypass and never reach the form.
        for path in ["//webhooks/stripe", "/webhooks/../secret"] {
            let payload = req_payload("h-1", "shop.outer.test", "live", "POST", path, &[], None);
            let (status, _, _) = call(&state, &payload).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
        }
        // An encoded dot segment decodes to a different route: the hook
        // refuses the disagreement before any decision.
        let mut payload = req_payload(
            "h-1",
            "shop.outer.test",
            "live",
            "POST",
            "/webhooks/../x",
            &[],
            None,
        );
        payload["escaped_path"] = json!("/webhooks/%2e%2e/x");
        let (status, _, _) = call(&state, &payload).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "a decoded/escaped disagreement never widens the webhook bypass"
        );

        // A trailing slash on the challenge path is an ordinary path: a
        // POST is a plain denial, never a form submission.
        let payload = req_payload(
            "h-1",
            "shop.outer.test",
            "live",
            "POST",
            "/.outer/access/",
            &[],
            None,
        );
        let (status, headers, _) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(
            headers.get("content-type").unwrap(),
            "text/plain; charset=utf-8"
        );

        // A decoded/escaped disagreement is refused before any decision.
        let mut payload = req_payload(
            "h-1",
            "shop.outer.test",
            "live",
            "POST",
            CHALLENGE_PATH,
            &[],
            Some(b"kind=unlock&secret=x"),
        );
        payload["escaped_path"] = json!("/.outer/access/");
        let (status, _, _) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // The native unlock path is not the configured challenge.
        let payload = req_payload(
            "h-1",
            "shop.outer.test",
            "live",
            "POST",
            "/.outer/unlock",
            &[],
            Some(b"secret=correct horse"),
        );
        let (status, _, _) = call(&state, &payload).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "a form outside the one challenge path is refused"
        );
    }

    #[tokio::test]
    async fn replay_and_foreign_cookies_are_refused() {
        let fix = fixture().await;
        insert_app(&fix.pool, "app-1", "shop", Some("h-1"), "noite").await;
        gate(&fix.pool, "app-1", "pin", "1234", false).await;
        let state = state(fix.pool.clone());

        let payload = req_payload("h-1", "shop.outer.test", "live", "GET", "/", &[], None);
        let raw = serde_json::to_vec(&payload).unwrap();
        let (headers, body) = sign(&raw, unix_seconds());
        let (first, _, _) = call_raw(&state, headers.clone(), body.clone()).await;
        let (second, _, _) = call_raw(&state, headers, body).await;
        assert_eq!(first, StatusCode::UNAUTHORIZED);
        assert_eq!(second, StatusCode::FORBIDDEN, "replayed signed request");

        let payload = req_payload(
            "h-1",
            "shop.outer.test",
            "live",
            "GET",
            "/",
            &[("session", "attacker")],
            None,
        );
        let (status, _, _) = call(&state, &payload).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "only reserved cookies are signed"
        );
    }

    #[tokio::test]
    async fn preview_hosts_bind_to_the_noite_app_only() {
        let fix = fixture().await;
        insert_app(&fix.pool, "app-1", "pizza", Some("h-1"), "noite").await;
        insert_app(&fix.pool, "app-2", "native-pizza", Some("h-2"), "native").await;
        gate(&fix.pool, "app-1", "open", "unused", false).await;
        let state = state(fix.pool.clone());

        let payload = req_payload(
            "h-1",
            "pizza-p-deadbeef.outer.test",
            "preview",
            "GET",
            "/",
            &[],
            None,
        );
        let (status, _, _) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        let payload = req_payload(
            "h-1",
            "pizza-p-deadbeef.outer.test",
            "live",
            "GET",
            "/",
            &[],
            None,
        );
        let (status, _, _) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "preview host as live");

        // Noite's legacy two-level environment host is still authorized.
        let payload = req_payload(
            "h-1",
            "pr-1.pizza.outer.test",
            "preview",
            "GET",
            "/",
            &[],
            None,
        );
        let (status, _, _) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "legacy preview allows");

        let bases = host_bases("outer.test", "outer.test");
        assert!(
            resolve_preview_host(&fix.pool, "pizza-p-deadbeef.outer.test", &bases)
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            resolve_preview_host(&fix.pool, "pr-1.pizza.outer.test", &bases)
                .await
                .unwrap()
                .is_some(),
            "the legacy two-level host resolves to the same app"
        );
        assert!(
            resolve_preview_host(&fix.pool, "native-pizza-p-deadbeef.outer.test", &bases)
                .await
                .unwrap()
                .is_none(),
            "a native app never maps to the Noite edge"
        );
        assert!(
            resolve_preview_host(&fix.pool, "pizza-p-NOTHEX.outer.test", &bases)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn head_challenges_sign_the_empty_wire_body() {
        let fix = fixture().await;
        insert_app(&fix.pool, "app-1", "shop", Some("h-1"), "noite").await;
        gate(&fix.pool, "app-1", "pin", "1234", false).await;
        let state = state(fix.pool.clone());
        let payload = req_payload("h-1", "shop.outer.test", "live", "HEAD", "/", &[], None);
        let (status, headers, out) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(out.is_empty(), "HEAD response bodies are empty on the wire");
        assert_signed(
            payload["request_id"].as_str().unwrap(),
            status,
            &headers,
            &out,
        );
    }
    #[tokio::test]
    async fn socket_transport_serves_a_signed_allow() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let fix = fixture().await;
        insert_app(&fix.pool, "app-1", "shop", Some("h-1"), "noite").await;
        let dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let socket = dir.path().join("edge.sock");
        let config = EdgeAuthConfig {
            socket: socket.clone(),
            secret: SECRET.to_string(),
        };
        let task = spawn(
            &config,
            fix.pool.clone(),
            "outer.test".to_string(),
            "outer.test".to_string(),
            Some(AccessKey::test_key()),
            Some(AgeKey::test_key()),
            None,
            None,
            Arc::new(tokio::sync::Semaphore::new(crate::auth::VERIFY_PERMITS)),
        )
        .await
        .unwrap();
        let payload = req_payload("h-1", "shop.outer.test", "live", "GET", "/", &[], None);
        let raw = serde_json::to_vec(&payload).unwrap();
        let (headers, _) = sign(&raw, unix_seconds());
        let head = format!(
            "POST /v1/edge-auth HTTP/1.1\r\nHost: localhost\r\nContent-Type: {}\r\nUser-Agent: {}\r\nX-Noite-Edge-Auth: 2\r\nX-Noite-Edge-Auth-Timestamp: {}\r\nX-Noite-Edge-Auth-Signature: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            headers.get("content-type").unwrap().to_str().unwrap(),
            headers.get("user-agent").unwrap().to_str().unwrap(),
            headers.get("x-noite-edge-auth-timestamp").unwrap().to_str().unwrap(),
            headers.get("x-noite-edge-auth-signature").unwrap().to_str().unwrap(),
            raw.len(),
        );
        let mut stream = tokio::net::UnixStream::connect(&socket).await.unwrap();
        stream.write_all(head.as_bytes()).await.unwrap();
        stream.write_all(&raw).await.unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.unwrap();
        let text = String::from_utf8_lossy(&response);
        assert!(text.starts_with("HTTP/1.1 204"), "{text}");
        assert!(
            text.to_ascii_lowercase()
                .contains("x-noite-edge-auth-response-signature: sha256="),
            "{text}"
        );
        assert_eq!(
            std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777,
            0o600,
            "the socket is private"
        );
        task.abort();
        assert!(
            crate::platform::edge::validate_socket_parent(&socket).is_ok(),
            "the protected parent still validates"
        );
    }

    #[tokio::test]
    async fn spawn_refuses_a_regular_file_at_the_socket_path() {
        let fix = fixture().await;
        let dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let socket = dir.path().join("edge.sock");
        std::fs::write(&socket, b"not a socket").unwrap();
        let config = EdgeAuthConfig {
            socket,
            secret: SECRET.to_string(),
        };
        let err = spawn(
            &config,
            fix.pool,
            "outer.test".to_string(),
            "outer.test".to_string(),
            None,
            None,
            None,
            None,
            Arc::new(tokio::sync::Semaphore::new(crate::auth::VERIFY_PERMITS)),
        )
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains("not a Unix socket"), "{err:#}");
    }
    #[tokio::test]
    async fn policy_absence_or_pending_generation_denies() {
        let fix = fixture().await;
        insert_app(&fix.pool, "app-1", "shop", Some("h-1"), "noite").await;
        let state = state(fix.pool.clone());

        let payload = req_payload("h-1", "shop.outer.test", "live", "GET", "/", &[], None);
        let (status, _, _) = call_fresh(&state, &payload).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "ready row allows");

        sqlx::query("DELETE FROM app_hosted_policy WHERE app_id = 'app-1'")
            .execute(&fix.pool)
            .await
            .unwrap();
        let (status, _, _) = call_fresh(&state, &payload).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "absent policy denies");

        sqlx::query(
            "INSERT INTO app_hosted_policy \
               (app_id, generation, ready_generation, applied_index, demote_domains, updated_at) \
             VALUES ('app-1', 2, 1, 'index', 0, 0)",
        )
        .execute(&fix.pool)
        .await
        .unwrap();
        let (status, _, _) = call_fresh(&state, &payload).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "pending transition denies");

        sqlx::query("UPDATE app_hosted_policy SET ready_generation = 2 WHERE app_id = 'app-1'")
            .execute(&fix.pool)
            .await
            .unwrap();
        let (status, _, _) = call_fresh(&state, &payload).await;
        assert_eq!(
            status,
            StatusCode::NO_CONTENT,
            "new ready generation allows"
        );
    }

    #[tokio::test]
    async fn custom_hosts_need_a_hosted_domain_row_and_pro_plan() {
        let fix = fixture().await;
        insert_app(&fix.pool, "app-1", "shop", Some("h-1"), "noite").await;
        let state = state(fix.pool.clone());
        let payload = req_payload("h-1", "shop.example", "live", "GET", "/", &[], None);

        let (status, _, _) = call_fresh(&state, &payload).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "unrecorded custom host");

        sqlx::query(
            "INSERT INTO app_hosted_domain (app_id, hostname, generation) VALUES ('app-1', 'shop.example', 1)",
        )
        .execute(&fix.pool)
        .await
        .unwrap();
        let (status, _, _) = call_fresh(&state, &payload).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "Free owner cannot keep a custom host"
        );

        sqlx::query("UPDATE user SET plan = 'pro' WHERE id = 'a1'")
            .execute(&fix.pool)
            .await
            .unwrap();
        let (status, _, _) = call_fresh(&state, &payload).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "recorded host + Pro allows");

        sqlx::query(
            "UPDATE app_hosted_policy SET generation = 2, ready_generation = 1 WHERE app_id = 'app-1'",
        )
        .execute(&fix.pool)
        .await
        .unwrap();
        let (status, _, _) = call_fresh(&state, &payload).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "pending transition denies custom host"
        );
    }

    #[tokio::test]
    async fn report_answers_are_signed_product_pages_with_no_allow_cookie_or_redirect() {
        let fix = fixture().await;
        insert_app(&fix.pool, "app-1", "shop", Some("h-1"), "noite").await;
        let state = state(fix.pool.clone());

        let payload = req_payload(
            "h-1",
            "shop.outer.test",
            "live",
            "GET",
            report::PATH,
            &[],
            None,
        );
        let (status, headers, body) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::OK, "the report form answers");
        let html = String::from_utf8(body.clone()).unwrap();
        assert!(
            html.contains(&format!("action=\"{}\"", report::PATH)),
            "{html}"
        );
        assert_eq!(
            headers.get("content-type").unwrap(),
            "text/html; charset=utf-8"
        );
        assert_eq!(headers.get("cache-control").unwrap(), "no-store");
        assert_eq!(headers.get("x-robots-tag").unwrap(), "noindex, nofollow");
        assert!(headers.get("location").is_none());
        assert_eq!(headers.get_all("set-cookie").iter().count(), 0);
        assert_signed(
            payload["request_id"].as_str().unwrap(),
            status,
            &headers,
            &body,
        );

        let payload = req_payload(
            "h-1",
            "shop.outer.test",
            "live",
            "POST",
            report::PATH,
            &[],
            Some(b"reason=phishing&details=fake+login+page"),
        );
        let (status, headers, body) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::OK, "a valid submit is queued");
        assert!(String::from_utf8(body.clone())
            .unwrap()
            .contains("report received"));
        assert!(headers.get("location").is_none());
        assert_eq!(headers.get_all("set-cookie").iter().count(), 0);
        assert_signed(
            payload["request_id"].as_str().unwrap(),
            status,
            &headers,
            &body,
        );
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT stage, verdict FROM moderation_check WHERE app_id = 'app-1'")
                .fetch_all(&fix.pool)
                .await
                .unwrap();
        assert_eq!(rows, [("report".to_string(), "flag".to_string())]);

        // A malformed form is the shared 400 page, not a policy rejection.
        let payload = req_payload(
            "h-1",
            "shop.outer.test",
            "live",
            "POST",
            report::PATH,
            &[],
            Some(b"reason=bogus&details=x"),
        );
        let (status, headers, body) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(String::from_utf8(body.clone())
            .unwrap()
            .contains("Report not sent"));
        assert_signed(
            payload["request_id"].as_str().unwrap(),
            status,
            &headers,
            &body,
        );

        // The 16 KiB decoded form cap keeps its own status class.
        let oversized = vec![b'a'; report::MAX_BODY_BYTES + 1];
        let payload = req_payload(
            "h-1",
            "shop.outer.test",
            "live",
            "POST",
            report::PATH,
            &[],
            Some(&oversized),
        );
        let (status, headers, body) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(body, b"report too large");
        assert_signed(
            payload["request_id"].as_str().unwrap(),
            status,
            &headers,
            &body,
        );

        // A form on GET is outside the pinned envelope, and a method the
        // report does not answer is the relay's plain 404.
        let payload = req_payload(
            "h-1",
            "shop.outer.test",
            "live",
            "GET",
            report::PATH,
            &[],
            Some(b"reason=spam&details=x"),
        );
        let (status, _, _) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let payload = req_payload(
            "h-1",
            "shop.outer.test",
            "live",
            "PUT",
            report::PATH,
            &[],
            None,
        );
        let (status, _, body) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, b"no such page");
    }

    #[tokio::test]
    async fn report_reaches_known_non_serving_states_but_never_expired() {
        let fix = fixture().await;
        insert_app(&fix.pool, "app-1", "shop", Some("h-1"), "noite").await;
        let state = state(fix.pool.clone());
        let blocked = |status: StatusCode, app: &str| {
            assert_eq!(status, StatusCode::NOT_FOUND, "{app} must reach no report");
        };
        let payload = req_payload(
            "h-1",
            "shop.outer.test",
            "live",
            "GET",
            report::PATH,
            &[],
            None,
        );

        sqlx::query("UPDATE app SET moderation_state = 'held' WHERE id = 'app-1'")
            .execute(&fix.pool)
            .await
            .unwrap();
        let (status, _, body) = call_fresh(&state, &payload).await;
        assert_eq!(status, StatusCode::OK, "held apps can still be reported");
        assert!(String::from_utf8(body).unwrap().contains("Report this app"));

        sqlx::query("UPDATE app SET moderation_state = 'suspended' WHERE id = 'app-1'")
            .execute(&fix.pool)
            .await
            .unwrap();
        let (status, _, _) = call_fresh(&state, &payload).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "suspended apps can still be reported"
        );

        sqlx::query(
            "UPDATE app SET moderation_state = 'ok', desired_state = 'stopped' WHERE id = 'app-1'",
        )
        .execute(&fix.pool)
        .await
        .unwrap();
        let (status, _, _) = call_fresh(&state, &payload).await;
        assert_eq!(status, StatusCode::OK, "stopped apps can still be reported");

        sqlx::query(
            "UPDATE app SET desired_state = 'running', last_deploy_sha = NULL WHERE id = 'app-1'",
        )
        .execute(&fix.pool)
        .await
        .unwrap();
        let (status, _, _) = call_fresh(&state, &payload).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "a pre-first-deploy tenant can still be reported"
        );

        sqlx::query("UPDATE app SET asleep_since = 1 WHERE id = 'app-1'")
            .execute(&fix.pool)
            .await
            .unwrap();
        let (status, _, _) = call_fresh(&state, &payload).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "sleeping apps can still be reported"
        );

        sqlx::query("UPDATE app SET expired_at = 1 WHERE id = 'app-1'")
            .execute(&fix.pool)
            .await
            .unwrap();
        let (status, headers, body) = call(&state, &payload).await;
        blocked(status, "expired");
        assert_eq!(headers.get("cache-control").unwrap(), "no-store");
        assert_eq!(headers.get("x-robots-tag").unwrap(), "noindex, nofollow");
        assert_eq!(body, b"no such page");
        assert_signed(
            payload["request_id"].as_str().unwrap(),
            status,
            &headers,
            &body,
        );
    }

    #[tokio::test]
    async fn report_is_bound_to_the_signed_project_and_attested_client() {
        let fix = fixture().await;
        insert_app(&fix.pool, "app-1", "shop", Some("h-1"), "noite").await;
        insert_app(&fix.pool, "app-2", "other", Some("h-2"), "noite").await;
        let state = state(fix.pool.clone());
        let report_payload = |project: &str, host: &str| {
            req_payload(project, host, "live", "GET", report::PATH, &[], None)
        };

        let (status, headers, body) =
            call_fresh(&state, &report_payload("h-2", "shop.outer.test")).await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "one project cannot report as another"
        );
        assert_eq!(headers.get("cache-control").unwrap(), "no-store");
        assert_eq!(headers.get("x-robots-tag").unwrap(), "noindex, nofollow");
        assert_eq!(body, b"no such page");
        let (status, _, _) = call_fresh(&state, &report_payload("h-1", "other.outer.test")).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "a foreign tenant host");
        let (status, _, _) =
            call_fresh(&state, &report_payload("h-unknown", "shop.outer.test")).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "an unknown project");
        let (status, _, _) = call_fresh(&state, &report_payload("h-1", "shop.example")).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "an unverified custom host");
        // Ordinary traffic keeps the signed 403 denial the report mapping
        // must not widen.
        let ordinary = req_payload(
            "h-unknown",
            "shop.outer.test",
            "live",
            "GET",
            "/",
            &[],
            None,
        );
        let (status, _, _) = call_fresh(&state, &ordinary).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "ordinary traffic is unchanged"
        );

        sqlx::query("UPDATE user SET plan = 'pro' WHERE id = 'a1'")
            .execute(&fix.pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO app_hosted_domain (app_id, hostname, generation) VALUES ('app-1', 'shop.example', 1)",
        )
        .execute(&fix.pool)
        .await
        .unwrap();
        let (status, _, _) = call_fresh(&state, &report_payload("h-1", "shop.example")).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "a verified custom host reaches the report"
        );

        // The report budget is keyed on the signed, attested client IP, not
        // on anything a caller could put in a header (the hook body has no
        // headers at all). Two clients hold independent budgets.
        let form = b"reason=spam&details=x";
        for _ in 0..5 {
            let payload = req_payload(
                "h-1",
                "shop.outer.test",
                "live",
                "POST",
                report::PATH,
                &[],
                Some(form),
            );
            let mut payload = payload;
            payload["client_ip"] = json!("203.0.113.9");
            let (status, _, _) = call(&state, &payload).await;
            assert_eq!(status, StatusCode::OK);
        }
        let payload = req_payload(
            "h-1",
            "shop.outer.test",
            "live",
            "POST",
            report::PATH,
            &[],
            Some(form),
        );
        let mut payload = payload;
        payload["client_ip"] = json!("203.0.113.9");
        let (status, headers, body) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(body, b"too many reports; try again later");
        let retry_after: u64 = headers
            .get("retry-after")
            .expect("signed 429 carries Retry-After")
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!(retry_after > 0);
        assert_signed(
            payload["request_id"].as_str().unwrap(),
            status,
            &headers,
            &body,
        );
        let mut other = req_payload(
            "h-1",
            "shop.outer.test",
            "live",
            "POST",
            report::PATH,
            &[],
            Some(form),
        );
        other["client_ip"] = json!("198.51.100.7");
        let (status, _, _) = call(&state, &other).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "a different attested client has its own budget"
        );
    }

    #[tokio::test]
    async fn report_dispatch_leaves_the_challenge_flow_unchanged() {
        let fix = fixture().await;
        insert_app(&fix.pool, "app-1", "shop", Some("h-1"), "noite").await;
        gate(&fix.pool, "app-1", "pin", "1234", false).await;
        let state = state(fix.pool.clone());

        let payload = req_payload("h-1", "shop.outer.test", "live", "GET", "/items", &[], None);
        let (status, _, body) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "the gate still engages");
        assert!(String::from_utf8(body)
            .unwrap()
            .contains("action=\"/.outer/access\""));

        // The report is product-owned even on a PIN-locked app.
        let payload = req_payload(
            "h-1",
            "shop.outer.test",
            "live",
            "GET",
            report::PATH,
            &[],
            None,
        );
        let (status, _, body) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::OK);
        assert!(String::from_utf8(body).unwrap().contains("Report this app"));

        // The challenge POST keeps its unlock semantics.
        let payload = req_payload(
            "h-1",
            "shop.outer.test",
            "live",
            "POST",
            CHALLENGE_PATH,
            &[],
            Some(b"kind=unlock&next=%2Fitems&secret=1234"),
        );
        let (status, headers, _) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(headers.get("location").unwrap(), "/items");
        assert!(cookie_value(&headers, ACCESS_COOKIE).is_some());
    }

    #[tokio::test]
    async fn socket_transport_serves_a_signed_report() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let fix = fixture().await;
        insert_app(&fix.pool, "app-1", "shop", Some("h-1"), "noite").await;
        let dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let socket = dir.path().join("edge.sock");
        let config = EdgeAuthConfig {
            socket: socket.clone(),
            secret: SECRET.to_string(),
        };
        let task = spawn(
            &config,
            fix.pool.clone(),
            "outer.test".to_string(),
            "outer.test".to_string(),
            Some(AccessKey::test_key()),
            Some(AgeKey::test_key()),
            None,
            None,
            Arc::new(tokio::sync::Semaphore::new(crate::auth::VERIFY_PERMITS)),
        )
        .await
        .unwrap();
        let mut payload = req_payload(
            "h-1",
            "shop.outer.test",
            "live",
            "POST",
            report::PATH,
            &[],
            Some(b"reason=abuse&details=harassment"),
        );
        payload["client_ip"] = json!("203.0.113.9");
        let raw = serde_json::to_vec(&payload).unwrap();
        let (headers, _) = sign(&raw, unix_seconds());
        let head = format!(
            "POST /v1/edge-auth HTTP/1.1\r\nHost: localhost\r\nContent-Type: {}\r\nUser-Agent: {}\r\nX-Noite-Edge-Auth: 2\r\nX-Noite-Edge-Auth-Timestamp: {}\r\nX-Noite-Edge-Auth-Signature: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            headers.get("content-type").unwrap().to_str().unwrap(),
            headers.get("user-agent").unwrap().to_str().unwrap(),
            headers.get("x-noite-edge-auth-timestamp").unwrap().to_str().unwrap(),
            headers.get("x-noite-edge-auth-signature").unwrap().to_str().unwrap(),
            raw.len(),
        );
        let mut stream = tokio::net::UnixStream::connect(&socket).await.unwrap();
        stream.write_all(head.as_bytes()).await.unwrap();
        stream.write_all(&raw).await.unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.unwrap();
        let text = String::from_utf8_lossy(&response);
        assert!(text.starts_with("HTTP/1.1 200"), "{text}");
        assert!(
            text.to_ascii_lowercase()
                .contains("x-noite-edge-auth-response-signature: sha256="),
            "{text}"
        );
        assert!(text.contains("report received"), "{text}");
        assert!(!text.to_ascii_lowercase().contains("set-cookie:"), "{text}");
        assert!(
            !text.to_ascii_lowercase().contains("\r\nlocation:"),
            "{text}"
        );
        task.abort();
    }

    #[test]
    fn replay_cache_evicts_oldest_instead_of_denying_under_load() {
        let mut cache = ReplayCache::new(2);
        assert!(cache.remember("a", 100));
        assert!(cache.remember("b", 100));
        assert!(cache.remember("c", 100), "a full cache still admits");
        assert!(
            cache.remember("a", 100),
            "the oldest id was evicted, not a global deny"
        );
        assert!(!cache.remember("c", 100), "a live id is still a replay");
        assert_eq!(cache.entries.len(), 2, "capacity is a hard bound");
        assert_eq!(cache.order.len(), 2);

        let mut expiring = ReplayCache::new(4);
        assert!(expiring.remember("x", 0));
        assert!(
            expiring.remember("x", REPLAY_WINDOW_SECS),
            "expired ids leave the window"
        );
    }
    /// `POST /_outer/b` is Noite's beacon hand-back dispatch: allowed iff
    /// the app is open or the access cookie verifies — the adults-only
    /// gate and a look token never change the answer — and refused with
    /// the signed private 401 otherwise. GET, trailing-slash and escaped
    /// aliases stay on the ordinary flow, and the challenge, webhook and
    /// report siblings are unchanged on the same gated row.
    #[tokio::test]
    async fn beacon_dispatch_allows_open_or_access_ok_and_never_age_checks() {
        let fix = fixture().await;
        insert_app(&fix.pool, "app-1", "shop", Some("h-1"), "noite").await;
        let state = state(fix.pool.clone());
        let beacon = |cookies: &[(&str, &str)]| {
            let mut payload = req_payload(
                "h-1",
                "shop.outer.test",
                "live",
                "POST",
                BEACON_PATH,
                cookies,
                None,
            );
            payload["beacon"] = json!(true);
            payload
        };

        // Open app: allowed, signed, no cookie or redirect.
        let payload = beacon(&[]);
        let (status, headers, out) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(out.is_empty());
        assert!(headers.get("location").is_none());
        assert_eq!(headers.get_all("set-cookie").iter().count(), 0);
        assert_signed(
            payload["request_id"].as_str().unwrap(),
            status,
            &headers,
            &out,
        );

        // PIN-gated and adults-only: no cookie is the signed private
        // plain-text 401, never the lock or age pages.
        gate(&fix.pool, "app-1", "pin", "1234", true).await;
        let payload = beacon(&[]);
        let (status, headers, out) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(out, b"This app is private.");
        assert_eq!(
            headers.get("content-type").unwrap(),
            "text/plain; charset=utf-8"
        );
        assert_eq!(headers.get("cache-control").unwrap(), "no-store");
        assert_eq!(headers.get("x-robots-tag").unwrap(), "noindex, nofollow");
        assert!(headers.get("location").is_none());
        assert_eq!(headers.get_all("set-cookie").iter().count(), 0);
        assert_signed(
            payload["request_id"].as_str().unwrap(),
            status,
            &headers,
            &out,
        );

        // A look token never widens the beacon past the PIN gate.
        let mut payload = beacon(&[]);
        payload["look"] = json!(true);
        let (status, _, _) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // The access cookie alone admits the beacon: adults-only is
        // never checked, though the same cookie on an ordinary page
        // still hits the age gate.
        let access = crate::access::mint_cookie(
            &AccessKey::test_key(),
            "app-1",
            1,
            apps::now_ms(),
            "shop.outer.test",
        );
        let payload = beacon(&[(ACCESS_COOKIE, &access)]);
        let (status, headers, out) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(out.is_empty());
        assert_eq!(headers.get_all("set-cookie").iter().count(), 0);
        // An older edge signs the same path for a normal fleet request.
        let mut legacy = beacon(&[(ACCESS_COOKIE, &access)]);
        legacy.as_object_mut().unwrap().remove("beacon");
        let (status, _, _) = call(&state, &legacy).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "legacy edge must not reach the app"
        );
        for (method, path, escaped) in [
            ("GET", BEACON_PATH, BEACON_PATH),
            ("POST", "/other", "/other"),
            ("POST", BEACON_PATH, "/%5Fouter/b"),
        ] {
            let mut bad = beacon(&[(ACCESS_COOKIE, &access)]);
            bad["method"] = json!(method);
            bad["path"] = json!(path);
            bad["escaped_path"] = json!(escaped);
            let (status, _, body) = call(&state, &bad).await;
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert_eq!(body, b"invalid authorization request");
        }
        let payload = req_payload(
            "h-1",
            "shop.outer.test",
            "live",
            "GET",
            "/",
            &[(ACCESS_COOKIE, &access)],
            None,
        );
        let (status, _, _) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS);

        // Non-canonical beacon shapes stay ordinary: GET gets the lock
        // page; the trailing-slash and escaped POSTs get the ordinary
        // (non-private) plain-text denial.
        let payload = req_payload(
            "h-1",
            "shop.outer.test",
            "live",
            "GET",
            BEACON_PATH,
            &[],
            None,
        );
        let (status, headers, out) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(
            headers.get("content-type").unwrap(),
            "text/html; charset=utf-8"
        );
        assert!(String::from_utf8(out)
            .unwrap()
            .contains("action=\"/.outer/access\""));
        for (path, escaped) in [("/_outer/b/", "/_outer/b/"), (BEACON_PATH, "/%5Fouter/b")] {
            let mut payload =
                req_payload("h-1", "shop.outer.test", "live", "POST", path, &[], None);
            payload["escaped_path"] = json!(escaped);
            let (status, headers, out) = call(&state, &payload).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{path} {escaped}");
            assert_eq!(out, b"This app is private.");
            assert!(
                headers.get("cache-control").is_none(),
                "ordinary flow is not the beacon's private answer"
            );
        }

        // Siblings unchanged on the same gated row: the challenge is
        // still the lock page, the webhook still bypasses, and the
        // report still serves its form.
        let payload = req_payload(
            "h-1",
            "shop.outer.test",
            "live",
            "GET",
            CHALLENGE_PATH,
            &[],
            None,
        );
        let (status, _, out) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(String::from_utf8(out)
            .unwrap()
            .contains("action=\"/.outer/access\""));
        let payload = req_payload(
            "h-1",
            "shop.outer.test",
            "live",
            "POST",
            "/webhooks/stripe",
            &[],
            None,
        );
        let (status, _, _) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let payload = req_payload(
            "h-1",
            "shop.outer.test",
            "live",
            "GET",
            report::PATH,
            &[],
            None,
        );
        let (status, _, out) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::OK);
        assert!(String::from_utf8(out)
            .unwrap()
            .contains(&format!("action=\"{}\"", report::PATH)));
    }

    /// The beacon proof is the ordinary live proof with the same
    /// host/generation binding: sleeping and preview hosts pass; held,
    /// suspended, stopped, paused and expired rows, wrong hosts, unknown
    /// projects, native rows and pending generations are signed denials.
    /// A look token never widens it.
    #[tokio::test]
    async fn beacon_dispatch_denies_non_live_wrong_host_and_pending_generation() {
        let fix = fixture().await;
        insert_app(&fix.pool, "app-1", "shop", Some("h-1"), "noite").await;
        insert_app(&fix.pool, "app-2", "nativeapp", Some("h-2"), "native").await;
        let state = state(fix.pool.clone());
        let beacon = |project: &str, host: &str, surface: &str| {
            let mut payload = req_payload(project, host, surface, "POST", BEACON_PATH, &[], None);
            payload["beacon"] = json!(true);
            payload
        };
        let probe = |project: &str, host: &str, surface: &str| {
            let state = state.clone();
            let payload = beacon(project, host, surface);
            async move { call(&state, &payload).await }
        };
        let set = |sql: &'static str| {
            let pool = fix.pool.clone();
            async move {
                sqlx::query(sql).execute(&pool).await.unwrap();
            }
        };

        let (status, _, _) = probe("h-1", "shop.outer.test", "live").await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        // Sleeping: allowed — the hook itself never wakes anything.
        set("UPDATE app SET asleep_since = 1 WHERE id = 'app-1'").await;
        let (status, _, _) = probe("h-1", "shop.outer.test", "live").await;
        assert_eq!(status, StatusCode::NO_CONTENT, "sleeping beacon");

        for sql in [
            "UPDATE app SET asleep_since = NULL, moderation_state = 'held' WHERE id = 'app-1'",
            "UPDATE app SET moderation_state = 'suspended' WHERE id = 'app-1'",
            "UPDATE app SET moderation_state = 'ok', desired_state = 'stopped' WHERE id = 'app-1'",
            "UPDATE app SET desired_state = 'running', paused_reason = 'quota' WHERE id = 'app-1'",
            "UPDATE app SET paused_reason = NULL, expired_at = 1 WHERE id = 'app-1'",
        ] {
            set(sql).await;
            let payload = beacon("h-1", "shop.outer.test", "live");
            let (status, headers, out) = call(&state, &payload).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{sql}");
            assert_eq!(out, b"This app is unavailable.");
            assert_signed(
                payload["request_id"].as_str().unwrap(),
                status,
                &headers,
                &out,
            );
        }
        // Held + look still denies a beacon.
        set("UPDATE app SET expired_at = NULL, moderation_state = 'held' WHERE id = 'app-1'").await;
        let mut payload = beacon("h-1", "shop.outer.test", "live");
        payload["look"] = json!(true);
        let (status, _, _) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "held look beacon");
        set("UPDATE app SET moderation_state = 'ok' WHERE id = 'app-1'").await;
        let (status, _, _) = probe("h-1", "shop.outer.test", "live").await;
        assert_eq!(status, StatusCode::NO_CONTENT, "restored live row");

        // Host/project/generation proof, unchanged from ordinary traffic.
        let (status, _, _) = probe("h-1", "other.outer.test", "live").await;
        assert_eq!(status, StatusCode::FORBIDDEN, "wrong host");
        let (status, _, _) = probe("h-unknown", "shop.outer.test", "live").await;
        assert_eq!(status, StatusCode::FORBIDDEN, "unknown project");
        let (status, _, _) = probe("h-2", "nativeapp.outer.test", "live").await;
        assert_eq!(status, StatusCode::FORBIDDEN, "native row");
        let (status, _, _) = probe("h-1", "shop-p-deadbeef.outer.test", "preview").await;
        assert_eq!(
            status,
            StatusCode::NO_CONTENT,
            "preview surface, same proof"
        );
        let (status, _, _) = probe("h-1", "shop-p-deadbeef.outer.test", "live").await;
        assert_eq!(status, StatusCode::FORBIDDEN, "preview host as live");
        let (status, _, _) = probe("h-1", "other-p-deadbeef.outer.test", "preview").await;
        assert_eq!(status, StatusCode::FORBIDDEN, "another app's preview host");

        set("UPDATE app_hosted_policy SET ready_generation = 0 WHERE app_id = 'app-1'").await;
        let (status, _, _) = probe("h-1", "shop.outer.test", "live").await;
        assert_eq!(status, StatusCode::FORBIDDEN, "pending generation");
        set("UPDATE app_hosted_policy SET ready_generation = generation WHERE app_id = 'app-1'")
            .await;
        let (status, _, _) = probe("h-1", "shop.outer.test", "live").await;
        assert_eq!(status, StatusCode::NO_CONTENT, "ready generation again");
    }
    #[tokio::test]
    async fn missing_policy_tables_deny_everything() {
        let fix = fixture().await;
        insert_app(&fix.pool, "app-1", "shop", Some("h-1"), "noite").await;
        // Simulate a boot before the policy migration: the table is absent,
        // so authorize_host denies every decision.
        sqlx::query("DROP TABLE app_hosted_policy")
            .execute(&fix.pool)
            .await
            .unwrap();
        let state = Arc::new(EdgeState {
            pool: fix.pool.clone(),
            secret: SECRET.to_string(),
            apps_domain: "outer.test".to_string(),
            domain: "outer.test".to_string(),
            access_key: Some(AccessKey::test_key()),
            age_key: Some(AgeKey::test_key()),
            ingress: None,
            crawl_hooks: None,
            verify_permits: Arc::new(tokio::sync::Semaphore::new(crate::auth::VERIFY_PERMITS)),
            replay: Mutex::new(ReplayCache::new(REPLAY_MAX)),
        });
        let payload = req_payload("h-1", "shop.outer.test", "live", "GET", "/", &[], None);
        let (status, headers, _) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(
            headers
                .get("x-noite-edge-auth-response-signature")
                .is_some(),
            "the denial is signed even when policy tables are absent"
        );

        // The beacon's policy-error path fails closed exactly like the
        // ordinary one: a signed denial, never an allow.
        let mut payload = req_payload(
            "h-1",
            "shop.outer.test",
            "live",
            "POST",
            BEACON_PATH,
            &[],
            None,
        );
        payload["beacon"] = json!(true);
        let (status, headers, _) = call(&state, &payload).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "beacon policy error");
        assert!(
            headers
                .get("x-noite-edge-auth-response-signature")
                .is_some(),
            "the beacon denial is signed even when policy tables are absent"
        );
    }

    #[tokio::test]
    async fn edge_verify_permits_share_the_argon2_budget() {
        let shared = Arc::new(tokio::sync::Semaphore::new(crate::auth::VERIFY_PERMITS));
        let state = EdgeState {
            pool: SqlitePool::connect_lazy("sqlite::memory:").unwrap(),
            secret: SECRET.to_string(),
            apps_domain: "outer.test".to_string(),
            domain: "outer.test".to_string(),
            access_key: Some(AccessKey::test_key()),
            age_key: Some(AgeKey::test_key()),
            ingress: None,
            crawl_hooks: None,
            verify_permits: shared.clone(),
            replay: Mutex::new(ReplayCache::new(REPLAY_MAX)),
        };
        let mut held = Vec::new();
        for _ in 0..crate::auth::VERIFY_PERMITS {
            held.push(shared.try_acquire().expect("one of the shared permits"));
        }
        assert!(shared.try_acquire().is_err());
        assert!(state.verify_permits.try_acquire().is_err());
        let _ = held.pop();
        assert!(state.verify_permits.try_acquire().is_ok());
    }
}
