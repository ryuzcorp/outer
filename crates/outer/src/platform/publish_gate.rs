//! Publish-gate hook (stack spec §4.6): the Outer side of Noite's
//! synchronous post-build, pre-activation callback.
//!
//! Noite owns the call and its fail-closed policy (`apps/runner/src/host/
//! publish_gate.rs`): it POSTs the deploy coordinates plus an extracted
//! text manifest over loopback, signed HMAC-SHA256 over
//! `<timestamp>.<body>` with the shared secret. Outer answers
//! reviewable-class Jev predicates ([`crate::moderation::gate`]) over the
//! full reviewable text Noite sends for the built tree; a block, an
//! incomplete or over-caps manifest and a Jev outage all answer `deny`, so
//! Noite never activates content this side did not review.
//!
//! Trust boundary:
//!   - The listener is a loopback TCP port (`OUTER_PUBLISH_GATE_LISTEN`,
//!     validated at config parse). It is not on the public router: no tenant
//!     request can reach it, and no operator surface is exposed through it.
//!   - Every request must carry a fresh timestamp and a valid HMAC over the
//!     exact bytes. Unsigned, stale, replayed or malformed requests are
//!     refused before any database read, and Noite fails the deploy closed.
//!   - The app is resolved only by the signed `project_id`; the signed
//!     `slug` must match that row, the row must be a hosted (`noite`) app,
//!     and its policy generation must be fully applied. A stale identity or
//!     an in-flight generation is a refusal, never an allow.
//!   - The hook never fetches a URL from the body, never follows a
//!     redirect and never returns app bytes: the manifest is reviewed in
//!     place, and denials carry only the same owner-facing sentence a
//!     native gate writes.
//!
//! Default off: without the listen+secret pair there is no listener and
//! nothing changes. A denial writes the durable `moderation_check` row the
//! native gate writes (stage `gate`, deploy id and sha included); an answer
//! that would make the app serve differently goes through the same
//! `app_hosted_policy` generation bump as every other moderation
//! transition. No fleet or Cloudflare effect is ever applied here.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::Router;
use hmac::{Hmac, KeyInit, Mac};
use serde::de::{self, Visitor};
use serde::Deserialize;
use sha2::Sha256;
use sqlx::SqlitePool;

use crate::apps::App;
use crate::config::PublishGateConfig;
use crate::moderation::gate::{self, GateError, GateOutcome};
use crate::moderation::jev::JevClient;
use crate::moderation::{extract, unavailable_message};
use crate::platform::PlatformKind;

/// The one path the hook serves. Noite's `NOITE_PUBLISH_GATE_URL` points at
/// `http://<listen>/v1/publish-gate`; the listener serves nothing else.
pub const PATH: &str = "/v1/publish-gate";

const TIMESTAMP_WINDOW_SECS: i64 = 60;
const REPLAY_WINDOW_SECS: i64 = 120;
const REPLAY_MAX: usize = 2048;
/// Bounds the buffered request body: the 8 MiB reviewable-text cap plus
/// file-coordinate overhead for up to 3,000 files, with headroom for JSON
/// escaping. Anything larger is refused before parsing completes.
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
/// One manifest mirrors the moderation caps in
/// [`extract::validate_hosted_manifest`]: at most 3,000 files, 1 MiB per
/// reviewable file and 8 MiB of reviewable text, never silently truncated.
const MAX_FILES: usize = extract::MAX_FILES;
const MAX_PATH_BYTES: usize = 1_024;
const VERIFY_PERMITS: usize = 4;
/// A generic refusal for identity/policy mismatches: never confirms which
/// project id, slug or generation differed.
const DENIED: &str = "This deploy cannot be published.";
const UNAVAILABLE: &str = "The content check is unavailable.";

/// One file's coordinates in Noite's manifest.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestFile {
    path: String,
    bytes: u64,
    sha256: String,
}

/// The `text` map, deserialized fail-closed: a duplicate key is a parse
/// error rather than a silent last-wins, so no entry can shadow another.
#[derive(Debug, Default)]
struct TextMap(BTreeMap<String, String>);

impl<'de> Deserialize<'de> for TextMap {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct TextVisitor;
        impl<'de> Visitor<'de> for TextVisitor {
            type Value = TextMap;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a map of path to full file text")
            }

            fn visit_map<A>(self, mut access: A) -> Result<TextMap, A::Error>
            where
                A: de::MapAccess<'de>,
            {
                let mut map = BTreeMap::new();
                while let Some((path, content)) = access.next_entry::<String, String>()? {
                    if map.insert(path, content).is_some() {
                        return Err(de::Error::custom("duplicate text path"));
                    }
                }
                Ok(TextMap(map))
            }
        }
        deserializer.deserialize_map(TextVisitor)
    }
}

/// Noite's pinned request body (see its `GateRequest`). `deny_unknown_fields`
/// keeps a widened caller from smuggling fields past validation.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Payload {
    deploy_id: String,
    project_id: String,
    slug: String,
    sha: String,
    target: String,
    files: Vec<ManifestFile>,
    #[serde(default)]
    text: TextMap,
}

impl Payload {
    fn hosted_files(&self) -> Vec<extract::HostedFile<'_>> {
        self.files
            .iter()
            .map(|file| extract::HostedFile {
                path: &file.path,
                bytes: file.bytes,
                sha256: &file.sha256,
            })
            .collect()
    }
}

impl Payload {
    fn validate(&self) -> Result<(), &'static str> {
        if !bounded_graphic(&self.deploy_id, 128) {
            return Err("deploy id");
        }
        if !bounded_graphic(&self.project_id, 128) {
            return Err("project id");
        }
        if !bounded_graphic(&self.slug, 64) {
            return Err("slug");
        }
        if self.sha.is_empty()
            || self.sha.len() > 128
            || !self.sha.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err("sha");
        }
        if !bounded_graphic(&self.target, 256) {
            return Err("target");
        }
        if self.files.len() > MAX_FILES {
            return Err("manifest files");
        }
        for file in &self.files {
            if !valid_manifest_path(&file.path) {
                return Err("manifest path");
            }
            if file.sha256.len() != 64 || !file.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err("manifest hash");
            }
        }
        // Completeness: every reviewable file carries its full text, hashed
        // and within caps; nothing else carries text. No silent truncation,
        // sampling or budget exhaustion reaches the reviewer.
        extract::validate_hosted_manifest(&self.hosted_files(), &self.text.0)
    }
}

fn bounded_graphic(value: &str, max: usize) -> bool {
    !value.is_empty() && value.len() <= max && value.bytes().all(|b| b.is_ascii_graphic())
}

/// Repo-relative, `/`-separated, no traversal and no absolute form.
fn valid_manifest_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= MAX_PATH_BYTES
        && !path.starts_with('/')
        && !path.contains('\\')
        && !path.bytes().any(|b| b < 0x20 || b == 0x7f)
        && path
            .split('/')
            .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
}

struct GateState {
    pool: SqlitePool,
    secret: String,
    jev: Option<JevClient>,
    verify_permits: tokio::sync::Semaphore,
    replay: Mutex<Replay>,
}

/// Bounded replay window keyed by the request signature. Noite makes a new
/// timestamp per consult, so a captured request cannot be replayed inside
/// the timestamp window; at capacity the oldest key is evicted rather than
/// failing the whole hook.
struct Replay {
    entries: HashMap<String, i64>,
    order: VecDeque<String>,
    capacity: usize,
}

impl Replay {
    fn new(capacity: usize) -> Self {
        Self {
            entries: HashMap::with_capacity(capacity.min(256)),
            order: VecDeque::with_capacity(capacity.min(256)),
            capacity: capacity.max(1),
        }
    }

    fn remember(&mut self, key: &str, now: i64) -> bool {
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
        if self.entries.contains_key(key) {
            return false;
        }
        while self.entries.len() >= self.capacity {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
        self.entries.insert(key.to_string(), now);
        self.order.push_back(key.to_string());
        true
    }
}

/// Bind the loopback listener and serve the hook. The caller aborts the
/// returned task on shutdown; a bind failure refuses boot instead of
/// failing every deploy later (with the gate configured, every deploy would
/// fail closed).
pub async fn spawn(
    config: &PublishGateConfig,
    pool: SqlitePool,
    jev: Option<JevClient>,
) -> anyhow::Result<tokio::task::JoinHandle<()>> {
    // Handoff-compatible bind (SO_REUSEPORT, like the main listener): the
    // successor process binds the same address before the old one exits.
    let listener = crate::handoff::bind_reuseport(config.listen)?;
    let local = listener.local_addr()?;
    if !local.ip().is_loopback() {
        anyhow::bail!("publish gate bound a non-loopback address {local}");
    }
    let state = Arc::new(GateState {
        pool,
        secret: config.secret.clone(),
        jev,
        verify_permits: tokio::sync::Semaphore::new(VERIFY_PERMITS),
        replay: Mutex::new(Replay::new(REPLAY_MAX)),
    });
    let listener = tokio::net::TcpListener::from_std(listener)?;
    let app = Router::new()
        .route(PATH, post(handle))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(state);
    tracing::info!(listen = %local, "publish gate listening");
    Ok(tokio::spawn(async move {
        if let Err(err) = axum::serve(listener, app).await {
            tracing::error!(error = %err, "publish gate stopped");
        }
    }))
}

async fn handle(State(state): State<Arc<GateState>>, headers: HeaderMap, body: Bytes) -> Response {
    let now = chrono::Utc::now().timestamp();
    if let Err(reason) = verify_request(&state.secret, &headers, &body, now) {
        tracing::warn!(reason, "publish gate request rejected before signature");
        return signed_refusal();
    }
    let payload: Payload = match serde_json::from_slice(&body) {
        Ok(payload) => payload,
        Err(_) => {
            tracing::warn!("publish gate body is not the pinned JSON");
            return signed_refusal();
        }
    };
    let signature = header(&headers, "x-noite-gate-signature").unwrap_or_default();
    if !state.replay.lock().unwrap().remember(signature, now) {
        tracing::warn!(project = %payload.project_id, "publish gate request replayed");
        return signed_refusal();
    }
    if payload.validate().is_err() {
        tracing::warn!(project = %payload.project_id, "publish gate request failed validation");
        return answer(StatusCode::BAD_REQUEST, "deny", "Invalid publish request.");
    }
    // Bound one consultation: a gate answer must arrive before Noite's
    // timeout (10 s default) or Noite fails the deploy closed anyway. The
    // semaphore keeps a burst from holding unbounded Jev work.
    let _permit = match state.verify_permits.try_acquire() {
        Ok(permit) => permit,
        Err(_) => {
            tracing::warn!(project = %payload.project_id, "publish gate overloaded");
            return answer(StatusCode::SERVICE_UNAVAILABLE, "deny", UNAVAILABLE);
        }
    };
    match decide(&state, &payload).await {
        Ok(Verdict::Allow) => answer(StatusCode::OK, "allow", ""),
        Ok(Verdict::Deny(reason)) => answer(StatusCode::OK, "deny", &reason),
        Err(err) => {
            tracing::warn!(project = %payload.project_id, error = %format!("{err:#}"), "publish gate decision failed");
            answer(StatusCode::SERVICE_UNAVAILABLE, "deny", UNAVAILABLE)
        }
    }
}

fn header<'a>(headers: &'a HeaderMap, name: &'static str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

/// The exact no-op when the request cannot be trusted: a status-only
/// refusal (no JSON decision) that Noite treats as a failed consultation and
/// therefore fails the deploy closed.
fn signed_refusal() -> Response {
    (StatusCode::SERVICE_UNAVAILABLE, "publish gate unavailable").into_response()
}

fn answer(status: StatusCode, decision: &str, reason: &str) -> Response {
    let body = serde_json::json!({
        "decision": decision,
        "reason": reason.chars().take(500).collect::<String>(),
    });
    (status, axum::Json(body)).into_response()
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
    let timestamp = header(headers, "x-noite-gate-timestamp").ok_or("timestamp")?;
    let parsed = chrono::DateTime::parse_from_rfc3339(timestamp).map_err(|_| "timestamp")?;
    if (now - parsed.timestamp()).abs() > TIMESTAMP_WINDOW_SECS {
        return Err("timestamp window");
    }
    let signature = header(headers, "x-noite-gate-signature").ok_or("signature")?;
    let claimed = signature.strip_prefix("sha256=").ok_or("signature")?;
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC key");
    mac.update(timestamp.as_bytes());
    mac.update(b".");
    mac.update(body);
    let claimed = hex::decode(claimed).map_err(|_| "signature")?;
    mac.verify_slice(&claimed).map_err(|_| "signature")
}

enum Verdict {
    Allow,
    Deny(String),
}

/// Resolve the signed identity and run the native pre-live gate over the
/// manifest. Identity and policy freshness are checked before any Jev work.
async fn decide(state: &GateState, payload: &Payload) -> anyhow::Result<Verdict> {
    let Some(app) = resolve_app(&state.pool, payload).await? else {
        return Ok(Verdict::Deny(DENIED.to_string()));
    };
    let mut chunks = match extract::extract_validated_text(&payload.text.0) {
        Ok(chunks) => chunks,
        Err(too_large) => {
            // Same durable row and sentence as the native over-caps block.
            let outcome = gate::run_too_large(
                &state.pool,
                &app.id,
                &payload.deploy_id,
                &payload.sha,
                &too_large,
            )
            .await?;
            return Ok(blocked(outcome));
        }
    };
    // The native gate reviews app metadata alongside the tree.
    chunks.push(crate::moderation::Chunk {
        path: "slug".to_string(),
        line: 1,
        text: app.slug.clone(),
    });
    if let Some(name) = &app.name {
        chunks.push(crate::moderation::Chunk {
            path: "name".to_string(),
            line: 1,
            text: name.clone(),
        });
    }
    let Some(jev) = &state.jev else {
        // Localhost dev without the Cloudflare pair: the native path passes
        // unchecked with a warning, and the hook is opt-in here too.
        tracing::warn!(slug = %app.slug, "publish gate: no Jev client (localhost dev); passing unchecked");
        gate::run_skipped(
            &state.pool,
            &app.id,
            &payload.deploy_id,
            &payload.sha,
            &chunks,
        )
        .await?;
        return Ok(Verdict::Allow);
    };
    match gate::run_gate(
        &state.pool,
        &app.id,
        &payload.deploy_id,
        &payload.sha,
        chunks,
        jev,
    )
    .await
    {
        Ok(GateOutcome::Pass { .. }) => Ok(Verdict::Allow),
        Ok(GateOutcome::Block { user_message, .. }) => Ok(Verdict::Deny(user_message)),
        // Fail closed with the native gate's owner-facing outage sentence:
        // Noite refuses the deploy and the previous version keeps serving.
        Err(GateError::Unavailable(_)) => Ok(Verdict::Deny(unavailable_message())),
        Err(GateError::Other(err)) => Err(err),
    }
}

fn blocked(outcome: GateOutcome) -> Verdict {
    match outcome {
        GateOutcome::Block { user_message, .. } => Verdict::Deny(user_message),
        GateOutcome::Pass { .. } => Verdict::Allow,
    }
}

/// Resolve the signed project id to a hosted app at a fully applied policy
/// generation. `None` means the request does not name the current identity;
/// the caller answers a generic denial and leaks nothing.
async fn resolve_app(pool: &SqlitePool, payload: &Payload) -> anyhow::Result<Option<App>> {
    let app = crate::apps::get_by_noite_project_id(pool, &payload.project_id).await?;
    let Some(app) = app else {
        return Ok(None);
    };
    if app.platform != PlatformKind::Noite
        || app.noite_project_id.as_deref() != Some(payload.project_id.as_str())
        || app.slug != payload.slug
        || app.expired_at.is_some()
    {
        return Ok(None);
    }
    // A transition in flight means the app's effective state is not yet
    // what this deploy would activate under; refuse rather than race it.
    let policy: Option<(i64, i64)> = sqlx::query_as(
        "SELECT generation, ready_generation FROM app_hosted_policy WHERE app_id = ?1",
    )
    .bind(&app.id)
    .fetch_optional(pool)
    .await?;
    let Some((generation, ready)) = policy else {
        return Ok(None);
    };
    if generation != ready {
        return Ok(None);
    }
    Ok(Some(app))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::moderation::jev::fake::{envelope, FakeJev, Responder};
    use crate::moderation::jev::JevConfig;
    use std::sync::Arc;
    use std::time::Duration;

    const SECRET: &str = "publish-gate-test-secret-0123456789abcdef";

    async fn pool() -> (tempfile::TempDir, SqlitePool) {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("gate.sqlite"))
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO user (id, email, plan, lastActiveAt, createdAt, updatedAt) \
             VALUES ('u1', 'owner@example.com', 'pro', 0, 0, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        seed_app(&pool, "app-1", "shop", "hosted-project-1").await;
        (dir, pool)
    }

    async fn seed_app(pool: &SqlitePool, id: &str, slug: &str, project: &str) {
        sqlx::query(
            "INSERT INTO app (id, slug, owner_id, uid, port, internal_port, last_activity_at, \
             created_at, platform, noite_project_id, last_deploy_sha, visibility) \
             VALUES (?1, ?2, 'u1', 20001, 20002, 20003, 0, 0, 'noite', ?3, 'a', 'public')",
        )
        .bind(id)
        .bind(slug)
        .bind(project)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO app_hosted_policy (app_id, generation, ready_generation, applied_index, \
             demote_domains, updated_at) VALUES (?1, 1, 1, 'index', 0, 0)",
        )
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    }

    fn clear_responder() -> Responder {
        Arc::new(|body| {
            let state = body.pointer("/input/state").unwrap().as_object().unwrap();
            let questions = body
                .pointer("/input/questions")
                .unwrap()
                .as_object()
                .unwrap();
            let mut answers = serde_json::Map::new();
            for (qid, question) in questions {
                let slot = qid.split('_').next().unwrap_or("");
                let text = state.get(slot).and_then(|v| v.as_str()).unwrap_or("");
                let profane = text.contains("PROFANE");
                let value = if question.get("type").and_then(|t| t.as_str()) == Some("score") {
                    serde_json::json!({"type": "score", "score": 0.0})
                } else if qid.ends_with("_profanity") {
                    serde_json::json!({"type": "noul", "noul": if profane { 0.9 } else { 0.01 }})
                } else {
                    serde_json::json!({"type": "noul", "noul": 0.0})
                };
                answers.insert(qid.clone(), value);
            }
            (200, envelope(serde_json::json!({"answers": answers})))
        })
    }

    fn client(base_url: &str) -> JevClient {
        let mut config =
            JevConfig::new("acct".to_string(), "token".to_string(), "outer".to_string());
        config.api_base = base_url.to_string();
        config.timeout = Duration::from_millis(500);
        JevClient::new(config).unwrap()
    }

    /// Boot the real listener on an ephemeral loopback port. Returns the
    /// base URL and the task handle (aborts on drop of the returned handle
    /// only when the test aborts it explicitly; the server dies with the
    /// runtime).
    async fn serve(pool: SqlitePool, jev: Option<JevClient>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(GateState {
            pool,
            secret: SECRET.to_string(),
            jev,
            verify_permits: tokio::sync::Semaphore::new(VERIFY_PERMITS),
            replay: Mutex::new(Replay::new(REPLAY_MAX)),
        });
        let app = Router::new()
            .route(PATH, post(handle))
            .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
            .with_state(state);
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}{PATH}")
    }

    /// Noite's own serializer shape and signature construction
    /// (`apps/runner/src/host/publish_gate.rs`): the timestamp is RFC 3339
    /// with milliseconds and the HMAC covers `<timestamp>.<body>`.
    fn sign(secret: &str, timestamp: &str, body: &[u8]) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(timestamp.as_bytes());
        mac.update(b".");
        mac.update(body);
        format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
    }

    fn manifest_body(slug: &str, text: &[(&str, &str)]) -> Vec<u8> {
        use sha2::Digest as _;
        let files: Vec<serde_json::Value> = text
            .iter()
            .map(|(path, content)| {
                serde_json::json!({
                    "path": path,
                    "bytes": content.len(),
                    "sha256": hex::encode(Sha256::digest(content.as_bytes())),
                })
            })
            .collect();
        let text: serde_json::Map<String, serde_json::Value> = text
            .iter()
            .map(|(path, content)| (path.to_string(), serde_json::json!(content)))
            .collect();
        serde_json::to_vec(&serde_json::json!({
            "deploy_id": "deploy-1",
            "project_id": "hosted-project-1",
            "slug": slug,
            "sha": "0123456789abcdef0123456789abcdef01234567",
            "target": "production",
            "files": files,
            "text": text,
        }))
        .unwrap()
    }

    fn timestamp() -> String {
        chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    }

    fn test_client() -> &'static reqwest::Client {
        static CLIENT: std::sync::LazyLock<reqwest::Client> =
            std::sync::LazyLock::new(reqwest::Client::new);
        &CLIENT
    }

    async fn send_signed(
        url: &str,
        body: &[u8],
        secret: &str,
        timestamp: &str,
    ) -> (u16, serde_json::Value) {
        let response = test_client()
            .post(url)
            .header("content-type", "application/json")
            .header("x-noite-gate-timestamp", timestamp)
            .header("x-noite-gate-signature", sign(secret, timestamp, body))
            .body(body.to_vec())
            .send()
            .await
            .unwrap();
        let status = response.status().as_u16();
        let bytes = response.bytes().await.unwrap();
        let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, json)
    }

    #[tokio::test]
    async fn pinned_noite_wire_allows_clean_manifest_and_records_the_check() {
        let (_dir, pool) = pool().await;
        let fake = FakeJev::start(clear_responder()).await;
        let url = serve(pool.clone(), Some(client(&fake.base_url))).await;
        let body = manifest_body("shop", &[("pages/index.tsx", "const title = \"hello\";")]);
        let ts = timestamp();
        let (status, json) = send_signed(&url, &body, SECRET, &ts).await;
        assert_eq!(status, 200, "{json}");
        assert_eq!(json["decision"], "allow");
        let (verdict, stage): (String, String) = sqlx::query_as(
            "SELECT verdict, stage FROM moderation_check WHERE app_id = 'app-1' ORDER BY created_at DESC LIMIT 1",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!((verdict.as_str(), stage.as_str()), ("pass", "gate"));
    }

    #[tokio::test]
    async fn flagged_manifest_denies_and_keeps_the_previous_version() {
        let (_dir, pool) = pool().await;
        let fake = FakeJev::start(clear_responder()).await;
        let url = serve(pool.clone(), Some(client(&fake.base_url))).await;
        let body = manifest_body("shop", &[("pages/index.tsx", "const title = \"PROFANE\";")]);
        let (status, json) = send_signed(&url, &body, SECRET, &timestamp()).await;
        assert_eq!(status, 200);
        assert_eq!(json["decision"], "deny");
        let reason = json["reason"].as_str().unwrap();
        assert!(reason.contains("profanity"), "{reason}");
        let verdict: String = sqlx::query_scalar(
            "SELECT verdict FROM moderation_check WHERE app_id = 'app-1' ORDER BY created_at DESC LIMIT 1",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(verdict, "blocked");
        // A denial never changes the local serving state.
        let state: String =
            sqlx::query_scalar("SELECT moderation_state FROM app WHERE id = 'app-1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(state, "ok");
    }

    #[tokio::test]
    async fn jev_outage_denies_closed() {
        let (_dir, pool) = pool().await;
        let fake = FakeJev::start(Arc::new(|_| (500, serde_json::json!({"error": "down"})))).await;
        let url = serve(pool.clone(), Some(client(&fake.base_url))).await;
        let body = manifest_body("shop", &[("pages/index.tsx", "const title = \"hello\";")]);
        let (status, json) = send_signed(&url, &body, SECRET, &timestamp()).await;
        assert_eq!(status, 200);
        assert_eq!(json["decision"], "deny");
        assert!(json["reason"]
            .as_str()
            .unwrap()
            .contains("temporarily unavailable"));
        assert!(
            json["reason"]
                .as_str()
                .unwrap()
                .contains("previous version"),
            "{}",
            json["reason"]
        );
    }

    #[tokio::test]
    async fn stale_identity_or_generation_is_a_generic_denial() {
        let (_dir, pool) = pool().await;
        let url = serve(pool.clone(), None).await;

        // Wrong slug for the signed project id.
        let body = manifest_body("other-shop", &[("pages/index.tsx", "hello")]);
        let (status, json) = send_signed(&url, &body, SECRET, &timestamp()).await;
        assert_eq!((status, json["decision"].as_str()), (200, Some("deny")));
        assert_eq!(json["reason"], DENIED);

        // A transition in flight: generation != ready_generation.
        sqlx::query(
            "UPDATE app_hosted_policy SET generation = 2, ready_generation = 1 WHERE app_id = 'app-1'",
        )
        .execute(&pool)
        .await
        .unwrap();
        let body = manifest_body("shop", &[("pages/index.tsx", "hello")]);
        let (_, json) = send_signed(&url, &body, SECRET, &timestamp()).await;
        assert_eq!(json["decision"], "deny");
        assert_eq!(json["reason"], DENIED);

        // A native row with a stale project id (no hosted identity).
        sqlx::query("UPDATE app SET platform = 'native' WHERE id = 'app-1'")
            .execute(&pool)
            .await
            .unwrap();
        let (_, json) = send_signed(&url, &body, SECRET, &timestamp()).await;
        assert_eq!(json["decision"], "deny");

        // Unknown project id.
        let body = manifest_body("shop", &[("pages/index.tsx", "hello")]);
        let mut value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        value["project_id"] = serde_json::json!("not-a-project");
        let body = serde_json::to_vec(&value).unwrap();
        let (_, json) = send_signed(&url, &body, SECRET, &timestamp()).await;
        assert_eq!(json["decision"], "deny");
    }

    #[tokio::test]
    async fn unsigned_stale_and_replayed_requests_are_refused_before_any_read() {
        let (_dir, pool) = pool().await;
        let url = serve(pool.clone(), None).await;
        let body = manifest_body("shop", &[("pages/index.tsx", "hello")]);

        let (status, json) = send_signed(&url, &body, "wrong-secret", &timestamp()).await;
        assert_eq!(status, 503);
        assert!(json.is_null());

        let stale = (chrono::Utc::now() - chrono::Duration::seconds(120))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let (status, _) = send_signed(&url, &body, SECRET, &stale).await;
        assert_eq!(status, 503);

        let ts = timestamp();
        let (status, _) = send_signed(&url, &body, SECRET, &ts).await;
        assert_eq!(status, 200, "the first signed request is accepted");
        let (status, _) = send_signed(&url, &body, SECRET, &ts).await;
        assert_eq!(status, 503, "the same signed request is replayed");

        let checks: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM moderation_check")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            checks, 1,
            "only the one accepted request may write a review row; refusals write none"
        );
    }

    #[tokio::test]
    async fn manifest_traversal_and_text_outside_the_manifest_are_refused() {
        let (_dir, pool) = pool().await;
        let url = serve(pool.clone(), None).await;

        let mut value: serde_json::Value =
            serde_json::from_slice(&manifest_body("shop", &[("../escape.tsx", "hello")])).unwrap();
        value["files"][0]["path"] = serde_json::json!("../escape.tsx");
        let raw = serde_json::to_vec(&value).unwrap();
        let (status, json) = send_signed(&url, &raw, SECRET, &timestamp()).await;
        assert_eq!(status, 400);
        assert_eq!(json["decision"], "deny");

        let mut value: serde_json::Value =
            serde_json::from_slice(&manifest_body("shop", &[("pages/index.tsx", "hello")]))
                .unwrap();
        value["text"]["other.tsx"] = serde_json::json!("unlisted text");
        let raw = serde_json::to_vec(&value).unwrap();
        let (status, _) = send_signed(&url, &raw, SECRET, &timestamp()).await;
        assert_eq!(status, 400);
    }

    #[tokio::test]
    async fn over_the_manifest_bound_is_refused_before_review() {
        let (_dir, pool) = pool().await;
        let url = serve(pool.clone(), None).await;
        let mut value: serde_json::Value =
            serde_json::from_slice(&manifest_body("shop", &[("pages/index.tsx", "hello")]))
                .unwrap();
        let files: Vec<serde_json::Value> = (0..=MAX_FILES)
            .map(|i| {
                serde_json::json!({
                    "path": format!("pages/{i}.tsx"),
                    "bytes": 1,
                    "sha256": "a".repeat(64),
                })
            })
            .collect();
        value["files"] = serde_json::Value::Array(files);
        value["text"] = serde_json::json!({});
        let raw = serde_json::to_vec(&value).unwrap();
        let (status, json) = send_signed(&url, &raw, SECRET, &timestamp()).await;
        assert_eq!(status, 400, "over the manifest bound refuses at validation");
        assert_eq!(json["decision"], "deny");
    }

    #[tokio::test]
    async fn missing_partial_and_binary_reviewable_text_are_refused_before_review() {
        let (_dir, pool) = pool().await;
        let url = serve(pool.clone(), None).await;

        // Missing: the reviewable file carries no text entry at all.
        let mut value: serde_json::Value =
            serde_json::from_slice(&manifest_body("shop", &[("pages/index.tsx", "hello")]))
                .unwrap();
        value["text"] = serde_json::json!({});
        let raw = serde_json::to_vec(&value).unwrap();
        let (status, json) = send_signed(&url, &raw, SECRET, &timestamp()).await;
        assert_eq!((status, json["decision"].as_str()), (400, Some("deny")));

        // Partial: text shorter than the signed byte count (and hash).
        let mut value: serde_json::Value = serde_json::from_slice(&manifest_body(
            "shop",
            &[("pages/index.tsx", "hello world")],
        ))
        .unwrap();
        value["text"]["pages/index.tsx"] = serde_json::json!("hello");
        let raw = serde_json::to_vec(&value).unwrap();
        let (status, json) = send_signed(&url, &raw, SECRET, &timestamp()).await;
        assert_eq!((status, json["decision"].as_str()), (400, Some("deny")));

        // Binary: a NUL inside otherwise complete, correctly hashed text.
        let raw = manifest_body("shop", &[("pages/index.tsx", "he\0llo")]);
        let (status, json) = send_signed(&url, &raw, SECRET, &timestamp()).await;
        assert_eq!((status, json["decision"].as_str()), (400, Some("deny")));

        let checks: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM moderation_check")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            checks, 0,
            "incomplete manifests are refused before any review row"
        );
    }

    #[tokio::test]
    async fn built_json_is_reviewed_and_flagged_content_denies() {
        let (_dir, pool) = pool().await;
        let fake = FakeJev::start(clear_responder()).await;
        let url = serve(pool.clone(), Some(client(&fake.base_url))).await;
        // Built JSON at the deploy root (no public/ prefix) is reviewable.
        let body = manifest_body("shop", &[("data.json", "{\"note\": \"PROFANE\"}")]);
        let (status, json) = send_signed(&url, &body, SECRET, &timestamp()).await;
        assert_eq!(status, 200, "{json}");
        assert_eq!(
            json["decision"], "deny",
            "built JSON must reach the reviewer: {json}"
        );
    }

    #[test]
    fn duplicate_text_keys_are_a_parse_error() {
        let raw = r#"{
            "deploy_id": "d1", "project_id": "p1", "slug": "shop",
            "sha": "abc123", "target": "production",
            "files": [{"path": "index.html", "bytes": 8, "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}],
            "text": {"index.html": "<p>a</p>", "index.html": "<p>b</p>"}
        }"#;
        assert!(serde_json::from_str::<Payload>(raw).is_err());
    }
    #[tokio::test]
    async fn gate_listener_coexists_across_a_handoff_rebind() {
        // Pick a free loopback port, then bind it twice through `spawn`:
        // SO_REUSEPORT (the handoff bind) must allow the successor process
        // to start before the old one exits. A plain Tokio bind would fail
        // the second attempt.
        let probe = crate::handoff::bind_reuseport("127.0.0.1:0".parse().unwrap()).unwrap();
        let listen = probe.local_addr().unwrap();
        drop(probe);
        let (_dir, pool) = pool().await;
        let config = PublishGateConfig {
            listen,
            secret: SECRET.to_string(),
        };
        let first = spawn(&config, pool.clone(), None).await.unwrap();
        let second = spawn(&config, pool, None).await.unwrap();
        first.abort();
        second.abort();
    }
}
