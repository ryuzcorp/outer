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
use crate::platform::PlatformKind;

/// The one canonical challenge path the edge routes here (Noite's
/// `NOITE_EDGE_AUTH_CHALLENGE_PATH`, under the `/.outer` state prefix).
/// Exact match only: no prefix, alias, dot segment or encoding variant.
pub const CHALLENGE_PATH: &str = "/.outer/access";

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
const VERIFY_PERMITS: usize = 8;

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
pub async fn spawn(
    config: &EdgeAuthConfig,
    pool: SqlitePool,
    apps_domain: String,
    domain: String,
    access_key: Option<AccessKey>,
    age_key: Option<AgeKey>,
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
    let policy = PolicyTables::detect(&pool).await;
    if !policy.policy {
        tracing::error!(
            "app_hosted_policy is missing: every edge decision will be denied until the policy migration is applied"
        );
    }
    let state = Arc::new(EdgeState {
        pool,
        secret: config.secret.clone(),
        apps_domain,
        domain,
        access_key,
        age_key,
        verify_permits: tokio::sync::Semaphore::new(VERIFY_PERMITS),
        replay: Mutex::new(ReplayCache::new(REPLAY_MAX)),
        policy,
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

/// Noite's flat preview label prefix (`<slug-prefix>-p-<hash8>`). The hash
/// binds the project and source ref; Outer only verifies the shape and the
/// slug prefix, because Noite's validated route already names the project
/// and its preview environment.
pub fn slug_prefix(slug: &str) -> String {
    let mut out = String::with_capacity(48);
    for c in slug.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
        if out.len() >= 48 {
            break;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "preview".to_string()
    } else {
        out
    }
}

/// Whether `host` is one of the app's Noite flat preview hosts: one label
/// `<slug-prefix>-p-<8 lowercase hex>` under one of `bases`.
pub fn preview_host_matches(slug: &str, host: &str, bases: &[String]) -> bool {
    let prefix = format!("{}-p-", slug_prefix(slug));
    for base in bases {
        let Some(label) = host.strip_suffix(&format!(".{base}")) else {
            continue;
        };
        if label.contains('.') {
            continue;
        }
        let Some(hash) = label.strip_prefix(&prefix) else {
            continue;
        };
        if hash.len() == 8
            && hash
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return true;
        }
    }
    false
}

/// Resolve a flat preview host to the noite-flagged app whose slug prefix
/// matches. A host matching two apps is ambiguous and resolves to nothing
/// (fail closed); a native app never matches, so preview traffic cannot fall
/// back to a native backend.
pub async fn resolve_preview_host(
    pool: &SqlitePool,
    host: &str,
    bases: &[String],
) -> anyhow::Result<Option<App>> {
    let mut found: Option<App> = None;
    for app in apps::list(pool).await? {
        if app.platform != PlatformKind::Noite || !preview_host_matches(&app.slug, host, bases) {
            continue;
        }
        if found.is_some() {
            return Ok(None);
        }
        found = Some(app);
    }
    Ok(found)
}

/// TEMPORARY interim policy detection for the same swap. Which durable
/// policy tables the policy slice created. Detected once at
/// bind time (the migration set is fixed for the process lifetime); absence
/// is a deny, never an allow.
#[derive(Clone, Copy, Debug)]
struct PolicyTables {
    policy: bool,
    domains: bool,
}

impl PolicyTables {
    async fn detect(pool: &SqlitePool) -> Self {
        let names: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'table' \
             AND name IN ('app_hosted_policy', 'app_hosted_domain')",
        )
        .fetch_all(pool)
        .await
        .unwrap_or_default();
        Self {
            policy: names.iter().any(|name| name == "app_hosted_policy"),
            domains: names.iter().any(|name| name == "app_hosted_domain"),
        }
    }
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
    verify_permits: tokio::sync::Semaphore,
    replay: Mutex<ReplayCache>,
    policy: PolicyTables,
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
            if self.method != "POST"
                || self.path != CHALLENGE_PATH
                || self.escaped_path != CHALLENGE_PATH
            {
                return Err("form outside the challenge");
            }
            let decoded =
                base64::Engine::decode(&base64::engine::general_purpose::STANDARD, form.as_bytes())
                    .map_err(|_| "form encoding")?;
            if decoded.len() > MAX_FORM_BYTES {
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
    let app = match apps::get_by_noite_project_id(&state.pool, &payload.project_id).await {
        Ok(Some(app)) => app,
        Ok(None) => {
            tracing::warn!(project = %payload.project_id, "edge-auth for an unknown project");
            return Answer::text(StatusCode::FORBIDDEN, "This app is unavailable.");
        }
        Err(err) => {
            tracing::warn!(project = %payload.project_id, error = %format!("{err:#}"), "edge-auth app lookup failed");
            return Answer::text(StatusCode::FORBIDDEN, "This app is unavailable.");
        }
    };
    if app.platform != PlatformKind::Noite
        || app.noite_project_id.as_deref() != Some(&payload.project_id)
    {
        tracing::warn!(project = %payload.project_id, app = %app.slug, "edge-auth for a stale or native app row");
        return Answer::text(StatusCode::FORBIDDEN, "This app is unavailable.");
    }
    // Hook-armed attestation: a durable hosted-policy row at the ready
    // generation is required. Absence, a pending transition or a database
    // error is a deny, never an allow.
    let ready_generation = match ready_policy_generation(state, &app).await {
        Ok(Some(generation)) => generation,
        Ok(None) => {
            tracing::warn!(project = %payload.project_id, app = %app.slug, "edge-auth without a ready hosted policy");
            return Answer::text(StatusCode::FORBIDDEN, "This app is unavailable.");
        }
        Err(err) => {
            tracing::warn!(project = %payload.project_id, app = %app.slug, error = %format!("{err:#}"), "edge-auth policy lookup failed");
            return Answer::text(StatusCode::FORBIDDEN, "This app is unavailable.");
        }
    };
    if crate::apps::serving::decide(&app) != crate::apps::serving::Serving::Live {
        return Answer::text(StatusCode::FORBIDDEN, "This app is unavailable.");
    }
    if !host_belongs(state, &app, payload, ready_generation).await {
        tracing::warn!(
            project = %payload.project_id,
            host = %payload.host,
            surface = %payload.surface,
            "edge-auth host does not belong to the project"
        );
        return Answer::text(StatusCode::FORBIDDEN, "This app is unavailable.");
    }
    let now_ms = apps::now_ms();
    let access_gated = app.access_mode != AccessMode::Open;
    let access_ok = !access_gated || access_cookie_ok(state, &app, payload, now_ms);
    let age_ok = !app.adults_only || age_cookie_ok(state, &app, payload, now_ms);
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
    if !access_ok {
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

/// TEMPORARY interim predicate until `platform::policy::authorize_host`
/// lands (OuterPolicySync PR #262): the row's ready generation, or `None`
/// while the policy tables are missing, the row is absent, or a transition
/// is pending (`generation != ready_generation`). Callers deny on `None`.
/// Do not add new rules here; swap this for the policy module.
async fn ready_policy_generation(state: &EdgeState, app: &App) -> anyhow::Result<Option<i64>> {
    if !state.policy.policy {
        return Ok(None);
    }
    let row: Option<(i64, i64)> = sqlx::query_as(
        "SELECT generation, ready_generation FROM app_hosted_policy WHERE app_id = ?1",
    )
    .bind(&app.id)
    .fetch_optional(&state.pool)
    .await?;
    Ok(match row {
        Some((generation, ready)) if generation == ready => Some(ready),
        _ => None,
    })
}

async fn host_belongs(
    state: &EdgeState,
    app: &App,
    payload: &Payload,
    ready_generation: i64,
) -> bool {
    let bases = state.bases();
    match payload.surface.as_str() {
        "live" => {
            if bases
                .iter()
                .any(|base| payload.host == format!("{}.{base}", app.slug))
            {
                return true;
            }
            // A custom host is authorized only by the durable hosted policy:
            // the host must be recorded for this app at the ready generation
            // and the owner must currently be Pro. `app_domain.status` alone
            // is not authorization (a pending transfer/downgrade must deny
            // before Noite's claim is removed).
            if !state.policy.domains {
                return false;
            }
            let recorded: Option<i64> = sqlx::query_scalar(
                "SELECT 1 FROM app_hosted_domain WHERE app_id = ?1 AND hostname = ?2 AND generation = ?3",
            )
            .bind(&app.id)
            .bind(&payload.host)
            .bind(ready_generation)
            .fetch_optional(&state.pool)
            .await
            .ok()
            .flatten();
            if recorded.is_none() {
                return false;
            }
            matches!(
                sqlx::query_scalar::<_, String>("SELECT plan FROM user WHERE id = ?1")
                    .bind(&app.owner_id)
                    .fetch_optional(&state.pool)
                    .await,
                Ok(Some(plan)) if plan == "pro"
            )
        }
        "preview" => preview_host_matches(&app.slug, &payload.host, &bases),
        _ => false,
    }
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
}

impl Answer {
    fn allow() -> Self {
        Self {
            status: StatusCode::NO_CONTENT,
            location: None,
            cookies: Vec::new(),
            content_type: None,
            body: Vec::new(),
        }
    }

    fn text(status: StatusCode, body: &str) -> Self {
        Self {
            status,
            location: None,
            cookies: Vec::new(),
            content_type: Some("text/plain; charset=utf-8".to_string()),
            body: body.as_bytes().to_vec(),
        }
    }

    fn html(status: StatusCode, body: String) -> Self {
        Self {
            status,
            location: None,
            cookies: Vec::new(),
            content_type: Some("text/html; charset=utf-8".to_string()),
            body: body.into_bytes(),
        }
    }

    fn redirect(location: String, cookie: Option<String>) -> Self {
        Self {
            status: StatusCode::SEE_OTHER,
            location: Some(location),
            cookies: cookie.into_iter().collect(),
            content_type: None,
            body: Vec::new(),
        }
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
        Arc::new(EdgeState {
            pool,
            secret: SECRET.to_string(),
            apps_domain: "outer.test".to_string(),
            domain: "outer.test".to_string(),
            access_key: Some(AccessKey::test_key()),
            age_key: Some(AgeKey::test_key()),
            verify_permits: tokio::sync::Semaphore::new(VERIFY_PERMITS),
            replay: Mutex::new(ReplayCache::new(REPLAY_MAX)),
            policy: PolicyTables {
                policy: true,
                domains: true,
            },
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

        let bases = host_bases("outer.test", "outer.test");
        assert!(
            resolve_preview_host(&fix.pool, "pizza-p-deadbeef.outer.test", &bases)
                .await
                .unwrap()
                .is_some()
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
            "INSERT INTO app_hosted_policy (app_id, generation, ready_generation, demote_domains, updated_at) \
             VALUES ('app-1', 2, 1, 0, 0)",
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
    #[tokio::test]
    async fn missing_policy_tables_deny_everything() {
        let fix = fixture().await;
        insert_app(&fix.pool, "app-1", "shop", Some("h-1"), "noite").await;
        // Simulate a boot before the policy migration: the table is absent,
        // so detection records false and every decision is a deny.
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
            verify_permits: tokio::sync::Semaphore::new(VERIFY_PERMITS),
            replay: Mutex::new(ReplayCache::new(REPLAY_MAX)),
            policy: PolicyTables {
                policy: false,
                domains: false,
            },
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
    }
}
