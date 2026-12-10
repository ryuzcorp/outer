//! Console data panels: D1, R2 and Durable Objects (spec §13.1 "Later").
//!
//! Routes live under `/api/console/apps/{slug}/data/…` with the same guard
//! as the other console APIs: `__Host-outer_sid` session,
//! `Sec-Fetch-Site: same-origin`, and an owner-scoped 404 for apps the
//! caller can't see. Owner-only in v1.
//!
//! Isolation: every panel takes only `(app slug, scoped credentials for
//! `fleets/{slug}/`)`, so a cross-app path is unconstructable. Database and
//! bucket names are validated against the app's declared bindings; a typo'd
//! name opens an empty namespace in *this* fleet, never another app's data
//! (see `deploy::migrate` for the same argument). R2 writes go through
//! cello (never plain S3 PUT) and are recorded in `agent_action` via
//! `mcp::actions::record_console` with both ids NULL (client "Console").

pub mod backups;
pub mod d1;
pub mod durable;
pub mod r2;

use std::time::Duration;

use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Router;
use serde_json::json;

use super::console::guard;

/// Routes for every data panel.
pub fn routes() -> Router<super::AppState> {
    d1::routes()
        .merge(backups::routes())
        .merge(r2::routes())
        .merge(durable::routes())
}

/// The HTTP state, re-exported under the name the panel modules see it as:
/// from `r2.rs`/`durable.rs`, `super` is this module, so `super::AppState`
/// would not resolve without this alias.
pub(crate) type AppState = super::AppState;

/// A console-data error: `{error, message, user_message}` with
/// `Cache-Control: no-store`, matching the console-actions contract. The UI
/// shows `user_message` when present, else `message`.
pub(crate) fn data_error(
    status: StatusCode,
    error: &str,
    message: impl Into<String>,
    user_message: Option<String>,
) -> Response {
    let message = message.into();
    let user_message = user_message.unwrap_or_else(|| message.clone());
    (
        status,
        [
            ("cache-control", "no-store"),
            ("pragma", "no-cache"),
            ("content-type", "application/json"),
        ],
        json!({"error": error, "message": message, "user_message": user_message}).to_string(),
    )
        .into_response()
}

/// Success JSON with `Cache-Control: no-store`.
pub(crate) fn data_json(status: StatusCode, value: serde_json::Value) -> Response {
    (
        status,
        [
            ("cache-control", "no-store"),
            ("pragma", "no-cache"),
            ("content-type", "application/json"),
        ],
        value.to_string(),
    )
        .into_response()
}

/// R2, Durable Objects and D1 are owner-only in v1 (spec §7.4): the shared
/// role-scoped lookup, then the owner check. A slug the caller has no role
/// on answers 404 exactly like a missing one (spec §8.2); a collaborator
/// reads 403 with a user message, the same shape the owner-only MCP tools
/// answer. `noun` names what the panel opens ("this database", "this data")
/// so the three panels share one message shape. The admin override reports
/// the owner role, so admins pass this check. `read_action` labels the
/// access audit for reads; mutations audit themselves.
pub(crate) async fn owner_app(
    mcp: &crate::mcp::McpState,
    headers: &HeaderMap,
    account: &crate::auth::AccountRow,
    slug: &str,
    noun: &str,
    read_action: Option<&'static str>,
) -> Result<(crate::apps::App, bool), Box<Response>> {
    match super::console::authorized_app(mcp, account, headers, slug, read_action).await {
        Ok(authz) if authz.role == crate::collaborators::Role::Owner => {
            Ok((authz.app, authz.admin))
        }
        Ok(_) => Err(data_error(
            StatusCode::FORBIDDEN,
            "forbidden",
            format!("only the app owner may open {noun}"),
            Some(format!(
                "Only the app owner can open {noun}. Data panels stay owner-only in v1."
            )),
        )
        .into()),
        Err(res) => Err(res),
    }
}

/// Refuse a data-panel write while the hourly sweep holds the app read-only
/// at its storage cap (spec §3, owner-set 2026-10-26). `None` means
/// writable. The shape matches `data_error` plus `quota` and `upgrade_url`,
/// so the UI can offer the same Upgrade button the MCP refusals carry.
/// Nothing is ever deleted.
pub(crate) async fn storage_frozen_refusal(
    mcp: &crate::mcp::McpState,
    app: &crate::apps::App,
) -> Option<Response> {
    let row: Option<(Option<i64>, Option<String>)> =
        sqlx::query_as("SELECT storage_frozen_at, storage_frozen_detail FROM app WHERE id = ?1")
            .bind(&app.id)
            .fetch_optional(&mcp.pool)
            .await
            .ok()?;
    let (at, detail) = row?;
    at?;
    let detail = detail.unwrap_or_else(|| "over its storage cap".to_string());
    let plan = crate::mcp::tools::plan_of(&mcp.pool, &app.owner_id)
        .await
        .unwrap_or_else(|_| "free".to_string());
    let upgrade_url = mcp
        .billing
        .upgrade_url(&app.owner_id, chrono::Utc::now().timestamp());
    Some(data_json(
        StatusCode::TOO_MANY_REQUESTS,
        json!({
            "error": "quota_exceeded",
            "message": format!("{} storage is read-only: {detail}", app.slug),
            "user_message": format!(
                "{} is over its storage cap on your Outer {plan} plan ({detail}), so writes are refused until it drops back under — nothing is deleted. Free space here or upgrade to Pro for bigger caps.",
                app.slug
            ),
            "quota": "storage_bytes",
            "upgrade_url": upgrade_url,
        }),
    ))
}

/// Session + same-origin + owner check. Foreign or unknown slugs answer 404
/// exactly like a missing one (spec §8.2); collaborators read 403 (see
/// [`owner_app`]).
// `Response` is 128 bytes, so this trips `result_large_err`; boxing would
// only add an allocation per request to satisfy the lint. The sibling
// `console::guard` boxes because it nests inside other boxed results —
// this one returns directly to handlers, so the plain `Response` stays.
#[allow(clippy::result_large_err)]
pub(crate) async fn console_app(
    state: &super::AppState,
    headers: &HeaderMap,
    slug: &str,
    read_action: Option<&'static str>,
) -> Result<(crate::auth::AccountRow, crate::apps::App, bool), Response> {
    let mcp = &state.mcp;
    let account = guard(&mcp.auth, headers).await.map_err(|b| *b)?;
    match owner_app(mcp, headers, &account, slug, "this data", read_action).await {
        Ok((app, admin)) => Ok((account, app, admin)),
        Err(res) => Err(*res),
    }
}

/// The deploy work dir the built wrangler config is read from at request
/// time: `dist/wrangler.json`, then `wrangler.jsonc`, then `wrangler.json`
/// (same discovery and symlink refusal as the deploy pipeline).
pub(crate) fn deploy_settings(
    state: &super::AppState,
) -> anyhow::Result<&crate::deploy::pipeline::DeploySettings> {
    state
        .mcp
        .deploys
        .deploy_settings()
        .ok_or_else(|| anyhow::anyhow!("storage panels are unavailable in this build"))
}

/// The single live-manifest reader (see `deploy::manifest`): the deploy
/// pointer cello publishes per upload plus the manifest it points at. R2, DO
/// and D1 parse their own binding sections out of it; the pipeline reads the
/// live D1 declarations out of it for the migrate/upload order.
pub(crate) use crate::deploy::manifest::deployed_manifest;

/// The deploy work dir the built wrangler config is read from at request
/// time: `dist/wrangler.json`, then `wrangler.jsonc`, then `wrangler.json`
/// (same discovery and symlink refusal as the deploy pipeline). Fallback
/// only: the bucket manifest above is authoritative whenever present.
pub(crate) fn built_config_value(
    state: &super::AppState,
    slug: &str,
) -> anyhow::Result<Option<serde_json::Value>> {
    let settings = deploy_settings(state)?;
    let work = settings.data_dir.join("work").join(slug);
    let Some(path) = crate::deploy::pipeline::find_deploy_config(&work)? else {
        return Ok(None);
    };
    Ok(Some(crate::deploy::pipeline::read_config_file(&path)?))
}

pub(crate) async fn scoped_s3(
    state: &super::AppState,
    slug: &str,
) -> anyhow::Result<crate::store::s3::S3Backend> {
    let settings = deploy_settings(state)?;
    let storage = &settings.storage;
    let creds = storage
        .credentials
        .for_prefix(&crate::fleet::manager::FleetStorage::fleet_prefix(slug))
        .await?;
    crate::store::s3::S3Backend::new(&crate::store::S3Config {
        endpoint: storage.endpoint.clone(),
        region: storage.region.clone(),
        bucket: storage.bucket.clone(),
        access_key_id: creds.access_key_id.clone(),
        secret_access_key: creds.secret_access_key.clone(),
        session_token: creds.session_token.clone(),
    })
}

pub(crate) fn cello_env(
    storage: &crate::fleet::manager::FleetStorage,
    creds: &crate::store::credentials::ScopedCredentials,
) -> Vec<(String, String)> {
    let mut env = vec![
        ("AWS_ACCESS_KEY_ID".to_string(), creds.access_key_id.clone()),
        (
            "AWS_SECRET_ACCESS_KEY".to_string(),
            creds.secret_access_key.clone(),
        ),
        ("AWS_REGION".to_string(), storage.region.clone()),
        ("AWS_EC2_METADATA_DISABLED".to_string(), "true".to_string()),
        ("S3_ENDPOINT".to_string(), storage.endpoint.clone()),
    ];
    if let Some(token) = creds.session_token.as_ref() {
        env.push(("AWS_SESSION_TOKEN".to_string(), token.clone()));
    }
    env
}

pub(crate) async fn scoped_creds(
    state: &super::AppState,
    slug: &str,
) -> anyhow::Result<crate::store::credentials::ScopedCredentials> {
    let settings = deploy_settings(state)?;
    let storage = &settings.storage;
    storage
        .credentials
        .for_prefix(&crate::fleet::manager::FleetStorage::fleet_prefix(slug))
        .await
}

/// A `cello` child that never started: no request left this process, so an
/// armed R2 mutation intent may be cleared.
#[derive(Debug)]
pub(crate) struct CelloNotStarted(std::io::Error);

impl std::fmt::Display for CelloNotStarted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "cello did not start: {}", self.0)
    }
}

impl std::error::Error for CelloNotStarted {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

/// True only for the one backend failure that proves nothing was sent: the
/// child could not be spawned. A timeout, signal, non-zero exit, cancellation,
/// lost response or restart all stay ambiguous.
pub(crate) fn provably_not_started(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.downcast_ref::<CelloNotStarted>().is_some())
}

/// Run one `cello` storage subcommand against the fleet's own bucket.
/// `args` after the binary; `env` carries the scoped grant. Request-scoped
/// with a short timeout — no fleet wake, no sandboxing: the credential
/// prefix (`fleets/{slug}/`) is the isolation.
pub(crate) async fn run_cello(
    state: &super::AppState,
    args: &[String],
    env: &[(String, String)],
    timeout: Duration,
) -> anyhow::Result<String> {
    let cello_bin = deploy_settings(state)?.cello_bin.clone();
    let mut cmd = tokio::process::Command::new(&cello_bin);
    cmd.args(args);
    // Like `d1.rs` and the fleet supervisor: start from an empty env so the
    // server's own environment (parent bucket keys included) never reaches
    // the child, then add only the PATH and the caller's scoped grant.
    cmd.env_clear();
    cmd.env("PATH", "/usr/local/bin:/usr/bin:/bin");
    cmd.envs(env.iter().map(|(k, v)| (k, v)));
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    cmd.kill_on_drop(true);
    // Spawn outside the timeout so a failure here is provably "not started";
    // an error from `wait_with_output` happens after the child existed and is
    // therefore ambiguous.
    let child = cmd
        .spawn()
        .map_err(|error| anyhow::Error::new(CelloNotStarted(error)))?;
    let output = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "cello {} timed out",
                args.first().map(String::as_str).unwrap_or("?")
            )
        })?
        .map_err(|e| anyhow::anyhow!("waiting for cello: {e:#}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let tail: String = stderr.lines().rev().take(5).collect::<Vec<_>>().join(" | ");
        anyhow::bail!("cello failed: {tail}");
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

// Console writes audit through `mcp::actions::record_console` (both ids
// NULL, which the action log labels client "Console"): there is exactly one
// audit path for every console mutation.
//
// Error shape for data endpoints: `{error, message, user_message}` per the
// console-actions contract. `message` carries the detail the owner needs to
// act on (validation failures and cello/S3 failure tails — env values and
// credentials never enter them); `user_message` is a friendly constant on
// backend failures (see `unavailable_friendly`), so raw store XML never
// reaches the UI. The shorthands below delegate to [`data_error`] /
// [`data_json`] above; they are not a second error path.

/// A 400 for a bad bucket, key, prefix or body: the caller's input, so the
/// message is safe to show.
pub(crate) fn bad_request(message: impl Into<String>) -> Response {
    data_error(StatusCode::BAD_REQUEST, "bad_request", message.into(), None)
}

/// A 500 for a cello/S3 failure: the message carries the failure's tail
/// (never credentials — env values never enter it).
pub(crate) fn unavailable(message: impl Into<String>) -> Response {
    unavailable_friendly(message, "Couldn't reach the bucket right now. Try again.")
}

/// A 500 like [`unavailable`], but the UI shows only the friendly constant:
/// raw store XML stays in `message`/logs, never in `user_message`.
pub(crate) fn unavailable_friendly(message: impl Into<String>, user_message: &str) -> Response {
    data_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "unavailable",
        message.into(),
        Some(user_message.to_string()),
    )
}

/// A 404 for a missing object or undeclared bucket/class.
pub(crate) fn missing(message: impl Into<String>) -> Response {
    data_error(StatusCode::NOT_FOUND, "not_found", message.into(), None)
}

/// A 413 for an object or upload over the cap.
pub(crate) fn too_large(message: impl Into<String>) -> Response {
    data_error(
        StatusCode::PAYLOAD_TOO_LARGE,
        "too_large",
        message.into(),
        None,
    )
}

/// A 409 for a write the migration fence refused before any backend call.
/// The typed [`crate::apps::migration::WriteDenied`] stays distinct from a
/// store failure: retrying the same request cannot help until the move ends.
pub(crate) fn conflict(message: impl Into<String>) -> Response {
    data_error(StatusCode::CONFLICT, "conflict", message.into(), None)
}

/// A 200 JSON answer with the console's `no-store` rules.
pub(crate) fn ok(body: serde_json::Value) -> Response {
    data_json(StatusCode::OK, body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::test_support::{test_config, test_pool};
    use crate::auth::AuthState;
    use crate::deploy::pipeline::{DeploySettings, Deployer};
    use crate::fleet::manager::FleetStorage;
    use crate::mcp::{Deploys, McpState};
    use crate::store::credentials::CredentialSource;
    use crate::store::snapshot::StateSync;
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::Request;
    use futures::StreamExt as _;
    use std::net::SocketAddr;
    use tower::ServiceExt;

    const PEER: &str = "127.0.0.1:43123";

    fn peer(mut req: Request<Body>) -> Request<Body> {
        req.extensions_mut().insert(ConnectInfo(
            PEER.parse::<SocketAddr>().expect("test peer parses"),
        ));
        req
    }

    async fn send(app: &axum::Router, req: Request<Body>) -> (StatusCode, HeaderMap, String) {
        let res = app.clone().oneshot(peer(req)).await.unwrap();
        let status = res.status();
        let headers = res.headers().clone();
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, headers, String::from_utf8(body.to_vec()).unwrap())
    }

    fn authed(path: &str, cookie: &str) -> axum::http::request::Builder {
        Request::get(path)
            .header("sec-fetch-site", "same-origin")
            .header("cookie", cookie)
    }

    /// Live deploys with a fake `cello` and static credentials: guard and
    /// allowlist paths run fully; only S3 reads would touch the network,
    /// and no test below reaches them.
    async fn test_state(
        cello_bin: &str,
    ) -> (
        axum::Router,
        sqlx::SqlitePool,
        std::path::PathBuf,
        crate::store::Store,
    ) {
        let pool = test_pool().await;
        let (config, _) = test_config();
        let auth = AuthState {
            pool: pool.clone(),
            config,
        };
        let mut mcp = McpState::for_tests(pool.clone(), auth.clone());
        let store = mcp.store.clone();
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().to_path_buf();
        std::mem::forget(dir);
        mcp.deploys = Deploys::live(Deployer::new(
            DeploySettings {
                data_dir: data_dir.clone(),
                cello_bin: cello_bin.to_string(),
                esbuild_bin: None,
                bun_bin: "bun".to_string(),
                storage: FleetStorage {
                    endpoint: "http://127.0.0.1:1".to_string(),
                    region: "auto".to_string(),
                    bucket: "outer-test".to_string(),
                    credentials: CredentialSource::Static {
                        access_key_id: "testaccess".to_string(),
                        secret_access_key: "testsecret".to_string(),
                    },
                },
                step_timeout: Duration::from_secs(30),
                cgroups: None,
                build_cpu_max: "200000 100000".to_string(),
                apps_domain: "example.com".to_string(),
                domain: "example.com".to_string(),
                cache_purge: None,
                jev: None,
                wake: None,
                secrets_key: crate::secrets::SecretsKey::test_key(),
                notify_platform_url: None,
            },
            1,
        ));
        let missing = std::path::Path::new("/nonexistent-site");
        let app = super::super::router(super::AppState {
            pool: pool.clone(),
            sync: StateSync::new("test"),
            auth,
            mcp,
            site: crate::http::site::SiteDir::new(missing),
            legal: super::super::legal::LegalDir::missing(),
        });
        (app, pool, data_dir, store)
    }

    async fn seed_app(pool: &sqlx::SqlitePool, owner: &str, slug: &str, now: i64) {
        sqlx::query(
            "INSERT INTO user (id, email, lastActiveAt, createdAt, updatedAt) VALUES (?, ?, ?, ?, ?)",
        )
        .bind(format!("acct-{owner}"))
        .bind(owner)
        .bind(now)
        .bind(now)
        .bind(now)
        .execute(pool)
        .await
        .unwrap();
        let uid = 300_000 + slug.bytes().map(u32::from).sum::<u32>() % 10_000;
        let port = 18_000 + uid % 1_000;
        sqlx::query(
            "INSERT INTO app (id, slug, owner_id, uid, port, internal_port, last_activity_at, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(format!("app-{slug}"))
        .bind(slug)
        .bind(format!("acct-{owner}"))
        .bind(uid)
        .bind(port as i64)
        .bind(port as i64 + 1)
        .bind(now)
        .bind(now)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn login(pool: &sqlx::SqlitePool, email: &str) -> String {
        let id = crate::auth::create_session(pool, &format!("acct-{email}"))
            .await
            .unwrap();
        format!("__Host-outer_sid={id}")
    }

    fn fake_cello(exit: i32) -> std::path::PathBuf {
        fake_cello_script(&format!("#!/bin/sh\nexit {exit}\n"))
    }

    fn fake_cello_script(script: &str) -> std::path::PathBuf {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("cello");
        // Atomic install (write tmp, chmod, rename): an exec racing a direct
        // write fails ETXTBSY under the parallel suite.
        let tmp = bin.with_extension("tmp");
        std::fs::write(&tmp, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::rename(&tmp, &bin).unwrap();
        std::mem::forget(dir);
        bin
    }

    fn write_config(data_dir: &std::path::Path, slug: &str, value: serde_json::Value) {
        let dist = data_dir.join("work").join(slug).join("dist");
        std::fs::create_dir_all(&dist).unwrap();
        std::fs::write(dist.join("wrangler.json"), value.to_string()).unwrap();
    }

    async fn seed_manifest(store: &crate::store::Store, slug: &str) {
        let prefix = "deploy/test/abc123";
        store
            .put(
                &format!("fleets/{slug}/deploy/current.json"),
                serde_json::json!({"script_name": slug, "version": "abc123", "prefix": prefix})
                    .to_string()
                    .into_bytes(),
            )
            .await
            .unwrap();
        // `vars` rides along like production (injected secrets included):
        // the endpoints must never return it.
        store
            .put(
                &format!("fleets/{slug}/{prefix}/manifest.json"),
                serde_json::json!({
                    "raw_metadata": {
                        "bindings": [
                            {"type": "r2_bucket", "name": "FILES", "bucket_name": "files"},
                            {"type": "r2_bucket", "name": "AVATARS", "bucket_name": "avatars"},
                            {"type": "d1", "name": "DB", "database_name": "app-db"},
                        ],
                        "vars": {"SECRET": "should-never-leak"},
                    },
                    "do_classes": ["Counter", "RateLimiter", "__D1Database"],
                    "sqlite_classes": [],
                })
                .to_string()
                .into_bytes(),
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn data_endpoints_need_session_and_same_origin() {
        let (app, pool, _, _) = test_state("cello").await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        let cookie = login(&pool, "ana@example.com").await;
        // No session cookie: 401, even with the header.
        let (status, headers, _) = send(
            &app,
            Request::get("/api/console/apps/groceries/data/r2/buckets")
                .header("sec-fetch-site", "same-origin")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(headers["cache-control"], "no-store");
        // Session but cross-site: 403.
        let (status, _, _) = send(
            &app,
            Request::get("/api/console/apps/groceries/data/r2/buckets")
                .header("cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn data_endpoints_hide_foreign_apps() {
        let (app, pool, _, _) = test_state("cello").await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        seed_app(&pool, "bob@example.com", "bakery", now).await;
        let cookie = login(&pool, "ana@example.com").await;
        for path in [
            "/api/console/apps/bakery/data/r2/buckets",
            "/api/console/apps/bakery/data/do/classes",
            "/api/console/apps/missing/data/r2/buckets",
        ] {
            let (status, _, body) =
                send(&app, authed(path, &cookie).body(Body::empty()).unwrap()).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "for {path}");
            let body: serde_json::Value = body.parse().unwrap();
            assert_eq!(body["error"], "not_found");
        }
    }
    #[tokio::test]
    async fn data_panels_stay_owner_only_for_collaborators() {
        let (app, pool, _, _) = test_state("cello").await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        // Collaborators count only while the owner is Pro (spec §7.4): the
        // 403 below is the owner check, not a missing role.
        sqlx::query("UPDATE user SET plan = 'pro' WHERE email = 'ana@example.com'")
            .execute(&pool)
            .await
            .unwrap();
        for email in ["bruno@example.com", "stranger@example.com"] {
            sqlx::query(
                "INSERT INTO user (id, email, lastActiveAt, createdAt, updatedAt) VALUES (?, ?, ?, ?, ?)",
            )
            .bind(format!("acct-{email}"))
            .bind(email)
            .bind(now)
            .bind(now)
            .bind(now)
            .execute(&pool)
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO app_collaborator (app_id, email, userId, added_at) \
             VALUES ('app-groceries', 'bruno@example.com', 'acct-bruno@example.com', ?1)",
        )
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
        let bruno = login(&pool, "bruno@example.com").await;
        let stranger = login(&pool, "stranger@example.com").await;
        // R2 and Durable Objects are owner-only in v1 exactly like D1: a
        // collaborator reads 403 with a user message, before any store or
        // fleet work runs. (`bucket` is required by the list extractor, so
        // the query rides along; the 403 fires first.)
        for path in [
            "/api/console/apps/groceries/data/r2/list?bucket=FILES",
            "/api/console/apps/groceries/data/do/classes",
        ] {
            let (status, _, body) =
                send(&app, authed(path, &bruno).body(Body::empty()).unwrap()).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "for {path}");
            let body: serde_json::Value = body.parse().unwrap();
            assert_eq!(body["error"], "forbidden");
            assert!(
                body["user_message"].as_str().is_some_and(|m| !m.is_empty()),
                "for {path}: {body}"
            );
            // A stranger's slug still reads 404 exactly like a missing one.
            let (status, _, _) =
                send(&app, authed(path, &stranger).body(Body::empty()).unwrap()).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "for {path}");
        }
    }

    #[tokio::test]
    async fn r2_buckets_come_from_the_manifest_then_the_local_config() {
        let (app, pool, data_dir, store) = test_state("cello").await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        let cookie = login(&pool, "ana@example.com").await;
        // Nothing anywhere: empty, not an error.
        let (status, headers, body) = send(
            &app,
            authed("/api/console/apps/groceries/data/r2/buckets", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers["cache-control"], "no-store");
        let body: serde_json::Value = body.parse().unwrap();
        assert_eq!(body["buckets"], serde_json::json!([]));
        // The local build artifact is the fallback when the manifest is
        // missing.
        write_config(
            &data_dir,
            "groceries",
            serde_json::json!({"r2_buckets": [{"binding": "LOCAL", "bucket_name": "local"}]}),
        );
        let (status, _, body) = send(
            &app,
            authed("/api/console/apps/groceries/data/r2/buckets", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let body: serde_json::Value = body.parse().unwrap();
        assert_eq!(
            body["buckets"],
            serde_json::json!([{"binding": "LOCAL", "bucket": "local"}])
        );
        // The bucket manifest wins over the local artifact, carries the
        // binding names, and never leaks `vars`.
        seed_manifest(&store, "groceries").await;
        let (status, _, body) = send(
            &app,
            authed("/api/console/apps/groceries/data/r2/buckets", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            !body.contains("should-never-leak"),
            "manifest vars leaked: {body}"
        );
        let body: serde_json::Value = body.parse().unwrap();
        assert_eq!(
            body["buckets"],
            serde_json::json!([
                {"binding": "FILES", "bucket": "files"},
                {"binding": "AVATARS", "bucket": "avatars"},
            ])
        );
    }

    #[tokio::test]
    async fn r2_undeclared_bucket_is_404_and_bad_keys_are_400() {
        let (app, pool, _, store) = test_state("cello").await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        let cookie = login(&pool, "ana@example.com").await;
        seed_manifest(&store, "groceries").await;
        let (status, _, body) = send(
            &app,
            authed(
                "/api/console/apps/groceries/data/r2/list?bucket=nope&prefix=",
                &cookie,
            )
            .body(Body::empty())
            .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let body: serde_json::Value = body.parse().unwrap();
        assert_eq!(body["error"], "not_found");
        assert!(body["user_message"].is_string());
        // A traversal key never reaches cello: 400.
        let (status, _, _) = send(
            &app,
            authed(
                "/api/console/apps/groceries/data/r2/file?bucket=files&key=..%2Fescape",
                &cookie,
            )
            .body(Body::empty())
            .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        // A leading-dash key would parse as a cello option: 400 with a
        // user_message, before any credential or cello call.
        let (status, _, body) = send(
            &app,
            authed(
                "/api/console/apps/groceries/data/r2/file?bucket=files&key=-evil",
                &cookie,
            )
            .body(Body::empty())
            .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let body: serde_json::Value = body.parse().unwrap();
        assert_eq!(body["error"], "bad_request");
        assert!(body["user_message"].is_string());
    }

    #[tokio::test]
    async fn r2_put_and_delete_audit_console_rows() {
        let bin = fake_cello(0);
        let (app, pool, _, store) = test_state(bin.to_str().unwrap()).await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        let cookie = login(&pool, "ana@example.com").await;
        seed_manifest(&store, "groceries").await;
        let (status, _, body) = send(
            &app,
            Request::put("/api/console/apps/groceries/data/r2/object?bucket=files&key=a%2Fb.txt")
                .header("sec-fetch-site", "same-origin")
                .header("cookie", &cookie)
                .header("content-type", "text/plain")
                .body(Body::from("hello"))
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "put failed: {body}");
        let (status, _, body) = send(
            &app,
            Request::post("/api/console/apps/groceries/data/r2/delete")
                .header("sec-fetch-site", "same-origin")
                .header("cookie", &cookie)
                .header("content-type", "application/json")
                .body(Body::from(r#"{"bucket":"files","keys":["a/b.txt"]}"#))
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "delete failed: {body}");
        let body: serde_json::Value = body.parse().unwrap();
        assert_eq!(body["deleted"], 1);
        // Both mutations wrote audit rows with both ids NULL (client "Console").
        let rows: Vec<(String, String, Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT tool, outcome, consent_id, apikey_id FROM agent_action WHERE app_id = 'app-groceries' ORDER BY created_at",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].0, "r2_put");
        assert_eq!(rows[0].1, "ok");
        assert_eq!(rows[1].0, "r2_delete");
        assert!(rows.iter().all(|r| r.2.is_none() && r.3.is_none()));
    }

    /// A fenced app is refused at the choke point before any `cello r2` child
    /// exists; the typed `WriteDenied` becomes a 409, not a store failure.
    #[tokio::test]
    async fn fenced_app_refuses_native_r2_mutations_before_spawning_cello() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("invoked");
        let bin = fake_cello_script(&format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\nexit 0\n",
            marker.display()
        ));
        let (app, pool, _, store) = test_state(bin.to_str().unwrap()).await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        let cookie = login(&pool, "ana@example.com").await;
        seed_manifest(&store, "groceries").await;
        sqlx::query(
            "UPDATE app SET migration_state = 'migrating', migration_operation_id = 'op-r2' \
             WHERE id = 'app-groceries'",
        )
        .execute(&pool)
        .await
        .unwrap();

        let (status, _, body) = send(
            &app,
            Request::put("/api/console/apps/groceries/data/r2/object?bucket=files&key=a%2Fb.txt")
                .header("sec-fetch-site", "same-origin")
                .header("cookie", &cookie)
                .header("content-type", "text/plain")
                .body(Body::from("hello"))
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "put: {body}");
        let body: serde_json::Value = body.parse().unwrap();
        assert_eq!(body["error"], "conflict");

        let (status, _, body) = send(
            &app,
            Request::post("/api/console/apps/groceries/data/r2/delete")
                .header("sec-fetch-site", "same-origin")
                .header("cookie", &cookie)
                .header("content-type", "application/json")
                .body(Body::from(r#"{"bucket":"files","keys":["a/b.txt"]}"#))
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "delete: {body}");
        assert!(
            !marker.exists(),
            "a fenced mutation must never start the cello child"
        );
        let intents: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM app_data_intent WHERE app_id = 'app-groceries'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(intents, 0, "a refused arm writes no intent");
        // The detached task writes the refusal once; the handler adds none.
        let audits: Vec<(String, i64)> = sqlx::query_as(
            "SELECT tool, COUNT(*) FROM agent_action WHERE app_id = 'app-groceries' \
             GROUP BY tool ORDER BY tool",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            audits,
            vec![("r2_delete".to_string(), 1), ("r2_put".to_string(), 1)]
        );
    }

    /// A request cancelled after handoff while the detached task's SQLx
    /// admission is waiting on a held `BEGIN IMMEDIATE` must not strand the
    /// intent: the task owns the commit, then runs and clears on success.
    #[tokio::test]
    async fn a_cancelled_request_after_handoff_still_arms_runs_and_clears() {
        let dir = tempfile::tempdir().unwrap();
        let started = dir.path().join("started");
        let bin = fake_cello_script(&format!("#!/bin/sh\n: > {}\nexit 0\n", started.display()));
        let (app, pool, _, store) = test_state(bin.to_str().unwrap()).await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "handoff-put", now).await;
        let cookie = login(&pool, "ana@example.com").await;
        seed_manifest(&store, "handoff-put").await;
        let app_id = "app-handoff-put";
        // Keep the cap gate read-only so the request can reach the handoff.
        sqlx::query("UPDATE app SET r2_measured_bytes = 0 WHERE id = ?1")
            .bind(app_id)
            .execute(&pool)
            .await
            .unwrap();
        let gate = super::r2::test_seam::arm(app_id);

        let request = peer(
            Request::put("/api/console/apps/handoff-put/data/r2/object?bucket=files&key=a.txt")
                .header("sec-fetch-site", "same-origin")
                .header("cookie", &cookie)
                .header("content-type", "text/plain")
                .body(Body::from("hello"))
                .unwrap(),
        );
        let app_clone = app.clone();
        let handle = tokio::spawn(async move { app_clone.oneshot(request).await });
        tokio::time::timeout(std::time::Duration::from_secs(2), gate.entered.notified())
            .await
            .expect("the detached task reached the handoff");

        // The request has handed off and the task is parked before admission.
        // Take the DB write lock, cancel the request, then let admission start:
        // the task's `BEGIN IMMEDIATE` waits here, owned by the task.
        let mut held = pool.acquire().await.unwrap();
        sqlx::query("BEGIN IMMEDIATE")
            .execute(&mut *held)
            .await
            .unwrap();
        handle.abort();
        let _ = handle.await;
        gate.allow.notify_one();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        sqlx::query("COMMIT").execute(&mut *held).await.unwrap();
        drop(held);

        for _ in 0..300 {
            if started.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            started.exists(),
            "the detached task must run the child after admission"
        );
        for _ in 0..300 {
            let ready: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM agent_action WHERE app_id = ?1 AND tool = 'r2_put' \
                 AND outcome = 'ok'",
            )
            .bind(app_id)
            .fetch_one(&pool)
            .await
            .unwrap();
            if ready == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let intents: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM app_data_intent WHERE app_id = ?1")
                .bind(app_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(intents, 0, "definitive success cleared the intent");
        let audits: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM agent_action WHERE app_id = ?1 AND tool = 'r2_put'",
        )
        .bind(app_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(audits, 1, "exactly one success audit");
        super::r2::test_seam::disarm(app_id);
    }

    /// The same held-DB cancellation, but the app is fenced: the detached
    /// task observes the typed refusal, writes exactly one refusal audit and
    /// leaves no intent and no child.
    #[tokio::test]
    async fn a_cancelled_request_after_handoff_gets_a_fenced_refusal() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("invoked");
        let bin = fake_cello_script(&format!("#!/bin/sh\n: > {}\nexit 0\n", marker.display()));
        let (app, pool, _, store) = test_state(bin.to_str().unwrap()).await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "handoff-fence", now).await;
        let cookie = login(&pool, "ana@example.com").await;
        seed_manifest(&store, "handoff-fence").await;
        let app_id = "app-handoff-fence";
        sqlx::query("UPDATE app SET r2_measured_bytes = 0 WHERE id = ?1")
            .bind(app_id)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "UPDATE app SET migration_state = 'migrating', migration_operation_id = 'op-handoff' \
             WHERE id = ?1",
        )
        .bind(app_id)
        .execute(&pool)
        .await
        .unwrap();
        let gate = super::r2::test_seam::arm(app_id);

        let request = peer(
            Request::put("/api/console/apps/handoff-fence/data/r2/object?bucket=files&key=a.txt")
                .header("sec-fetch-site", "same-origin")
                .header("cookie", &cookie)
                .header("content-type", "text/plain")
                .body(Body::from("hello"))
                .unwrap(),
        );
        let app_clone = app.clone();
        let handle = tokio::spawn(async move { app_clone.oneshot(request).await });
        tokio::time::timeout(std::time::Duration::from_secs(2), gate.entered.notified())
            .await
            .expect("the detached task reached the handoff");

        let mut held = pool.acquire().await.unwrap();
        sqlx::query("BEGIN IMMEDIATE")
            .execute(&mut *held)
            .await
            .unwrap();
        handle.abort();
        let _ = handle.await;
        gate.allow.notify_one();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        sqlx::query("COMMIT").execute(&mut *held).await.unwrap();
        drop(held);

        for _ in 0..300 {
            let refused: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM agent_action WHERE app_id = ?1 AND tool = 'r2_put' \
                 AND outcome = 'error'",
            )
            .bind(app_id)
            .fetch_one(&pool)
            .await
            .unwrap();
            if refused == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            !marker.exists(),
            "a typed fence denial must not start the cello child"
        );
        let intents: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM app_data_intent WHERE app_id = ?1")
                .bind(app_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(intents, 0, "a refused arm leaves no intent");
        let rows: Vec<(String, i64)> = sqlx::query_as(
            "SELECT outcome, COUNT(*) FROM agent_action WHERE app_id = ?1 \
             AND tool = 'r2_put' GROUP BY outcome ORDER BY outcome",
        )
        .bind(app_id)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            rows,
            vec![("error".to_string(), 1)],
            "exactly one refusal audit, no success row"
        );
        super::r2::test_seam::disarm(app_id);
    }

    /// A successful child clears the intent; a non-zero exit leaves it armed.
    #[tokio::test]
    async fn native_r2_intents_clear_only_on_a_definitive_success() {
        let (app, pool, _, store) = test_state(fake_cello(0).to_str().unwrap()).await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        let cookie = login(&pool, "ana@example.com").await;
        seed_manifest(&store, "groceries").await;
        let (status, _, body) = send(
            &app,
            Request::put("/api/console/apps/groceries/data/r2/object?bucket=files&key=ok.txt")
                .header("sec-fetch-site", "same-origin")
                .header("cookie", &cookie)
                .header("content-type", "text/plain")
                .body(Body::from("hello"))
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "put: {body}");
        let intents: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM app_data_intent WHERE app_id = 'app-groceries'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(intents, 0, "a definitive success releases the intent");

        let (app, pool, _, store) = test_state(fake_cello(1).to_str().unwrap()).await;
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        let cookie = login(&pool, "ana@example.com").await;
        seed_manifest(&store, "groceries").await;
        let (status, _, _) = send(
            &app,
            Request::post("/api/console/apps/groceries/data/r2/delete")
                .header("sec-fetch-site", "same-origin")
                .header("cookie", &cookie)
                .header("content-type", "application/json")
                .body(Body::from(r#"{"bucket":"files","keys":["a/b.txt"]}"#))
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        let intents: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM app_data_intent WHERE app_id = 'app-groceries'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            intents, 1,
            "a non-zero exit may still have reached the store; the intent stays armed"
        );
    }

    /// A missing `cello` binary proves nothing was sent: the intent is cleared.
    #[tokio::test]
    async fn native_r2_intent_clears_when_cello_never_starts() {
        let (app, pool, _, store) = test_state("/nonexistent/cello-r2-drain").await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        let cookie = login(&pool, "ana@example.com").await;
        seed_manifest(&store, "groceries").await;
        let (status, _, body) = send(
            &app,
            Request::put("/api/console/apps/groceries/data/r2/object?bucket=files&key=a.txt")
                .header("sec-fetch-site", "same-origin")
                .header("cookie", &cookie)
                .header("content-type", "text/plain")
                .body(Body::from("hello"))
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        let intents: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM app_data_intent WHERE app_id = 'app-groceries'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(intents, 0, "a spawn failure cannot have sent a request");
    }

    /// Dropping the HTTP request after admission must not forget the write:
    /// the detached worker keeps running, its result is still unknown here,
    /// and the intent stays armed while the child is pending.
    #[tokio::test]
    async fn a_dropped_native_r2_request_keeps_its_intent() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("started");
        let bin = fake_cello_script(&format!("#!/bin/sh\n: > {}\nsleep 30\n", marker.display()));
        let (app, pool, _, store) = test_state(bin.to_str().unwrap()).await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        let cookie = login(&pool, "ana@example.com").await;
        seed_manifest(&store, "groceries").await;

        let request = peer(
            Request::post("/api/console/apps/groceries/data/r2/delete")
                .header("sec-fetch-site", "same-origin")
                .header("cookie", &cookie)
                .header("content-type", "application/json")
                .body(Body::from(r#"{"bucket":"files","keys":["a/b.txt"]}"#))
                .unwrap(),
        );
        let app_clone = app.clone();
        let handle = tokio::spawn(async move { app_clone.oneshot(request).await });
        for _ in 0..600 {
            if marker.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(marker.exists(), "the fake cello child must have started");
        handle.abort();
        let _ = handle.await;
        let intents: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM app_data_intent WHERE app_id = 'app-groceries'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            intents, 1,
            "a dropped request leaves the admitted write armed while the child is pending"
        );
    }

    /// A request dropped before admission (while the body is still arriving)
    /// never arms an intent and never starts a child.
    #[tokio::test]
    async fn a_disconnect_before_admission_starts_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("started");
        let bin = fake_cello_script(&format!("#!/bin/sh\n: > {}\nexit 0\n", marker.display()));
        let (app, pool, _, store) = test_state(bin.to_str().unwrap()).await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        let cookie = login(&pool, "ana@example.com").await;
        seed_manifest(&store, "groceries").await;

        // One chunk, then no EOF: the handler is still reading the body and
        // has not reached admission when the request is dropped.
        let body = Body::from_stream(
            futures::stream::once(async { Ok::<_, std::io::Error>(b"hello".to_vec()) })
                .chain(futures::stream::pending::<Result<Vec<u8>, std::io::Error>>()),
        );
        let request = peer(
            Request::put("/api/console/apps/groceries/data/r2/object?bucket=files&key=a.txt")
                .header("sec-fetch-site", "same-origin")
                .header("cookie", &cookie)
                .header("content-type", "text/plain")
                .body(body)
                .unwrap(),
        );
        let app_clone = app.clone();
        let handle = tokio::spawn(async move { app_clone.oneshot(request).await });
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        handle.abort();
        let _ = handle.await;
        assert!(
            !marker.exists(),
            "a pre-admission disconnect must not start cello"
        );
        let intents: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM app_data_intent WHERE app_id = 'app-groceries'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(intents, 0, "nothing was admitted, so nothing is armed");
    }

    /// After a disconnect the detached worker still finishes the child and
    /// writes its success audit and intent clear; the request being gone must
    /// not turn a definitive success into a latched row.
    #[tokio::test]
    async fn a_dropped_request_still_finishes_cleanup_and_audit() {
        let dir = tempfile::tempdir().unwrap();
        let started = dir.path().join("started");
        let bin = fake_cello_script(&format!(
            "#!/bin/sh\n: > {}\nsleep 0.3\nexit 0\n",
            started.display()
        ));
        let (app, pool, _, store) = test_state(bin.to_str().unwrap()).await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        let cookie = login(&pool, "ana@example.com").await;
        seed_manifest(&store, "groceries").await;

        let request = peer(
            Request::put("/api/console/apps/groceries/data/r2/object?bucket=files&key=a.txt")
                .header("sec-fetch-site", "same-origin")
                .header("cookie", &cookie)
                .header("content-type", "text/plain")
                .body(Body::from("hello"))
                .unwrap(),
        );
        let app_clone = app.clone();
        let handle = tokio::spawn(async move { app_clone.oneshot(request).await });
        for _ in 0..600 {
            if started.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(started.exists(), "the fake cello child must have started");
        handle.abort();
        let _ = handle.await;
        tokio::time::sleep(std::time::Duration::from_millis(900)).await;

        let intents: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM app_data_intent WHERE app_id = 'app-groceries'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            intents, 0,
            "the detached worker's definitive success cleared the intent"
        );
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT tool, outcome FROM agent_action WHERE app_id = 'app-groceries' ORDER BY created_at",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            rows,
            vec![("r2_put".to_string(), "ok".to_string())],
            "success audit is written even though the request was dropped"
        );
    }

    #[tokio::test]
    async fn r2_delete_rejects_empty_and_oversized_key_lists() {
        let bin = fake_cello(0);
        let (app, pool, _, store) = test_state(bin.to_str().unwrap()).await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        let cookie = login(&pool, "ana@example.com").await;
        seed_manifest(&store, "groceries").await;
        for payload in [
            r#"{"bucket":"files","keys":[]}"#,
            r#"{"bucket":"files","keys":["a/../b"]}"#,
            // A leading-dash key would parse as a cello option.
            r#"{"bucket":"files","keys":["-evil"]}"#,
        ] {
            let (status, _, _) = send(
                &app,
                Request::post("/api/console/apps/groceries/data/r2/delete")
                    .header("sec-fetch-site", "same-origin")
                    .header("cookie", &cookie)
                    .header("content-type", "application/json")
                    .body(Body::from(payload))
                    .unwrap(),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "for {payload}");
        }
        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM agent_action WHERE app_id = 'app-groceries'")
                .fetch_one(&pool)
                .await
                .unwrap();
        // Refused writes still audit (outcome error), like MCP's `record`.
        assert_eq!(count, 3);
    }

    #[tokio::test]
    async fn do_classes_list_and_unknown_class_is_400() {
        let (app, pool, _, store) = test_state("cello").await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        let cookie = login(&pool, "ana@example.com").await;
        seed_manifest(&store, "groceries").await;
        let (status, _, body) = send(
            &app,
            authed("/api/console/apps/groceries/data/do/classes", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let body: serde_json::Value = body.parse().unwrap();
        assert_eq!(
            body["classes"],
            serde_json::json!([{"name": "Counter", "class": "Counter"}, {"name": "RateLimiter", "class": "RateLimiter"}])
        );
        let (status, _, body) = send(
            &app,
            authed(
                "/api/console/apps/groceries/data/do/instances?class=Nope",
                &cookie,
            )
            .body(Body::empty())
            .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let body: serde_json::Value = body.parse().unwrap();
        assert!(body["user_message"].is_string());
        // A leading-dash class would parse as a cello option: refused
        // before any credential or cello call.
        let (status, _, _) = send(
            &app,
            authed(
                "/api/console/apps/groceries/data/do/instances?class=-evil",
                &cookie,
            )
            .body(Body::empty())
            .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn do_probe_is_best_effort_null() {
        let (app, pool, _, _) = test_state("cello").await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        let cookie = login(&pool, "ana@example.com").await;
        // Nothing listens on the test app's internal port: the probe stays
        // blank instead of failing.
        let (status, _, body) = send(
            &app,
            authed(
                "/api/console/apps/groceries/data/do/probe?scope=room-1",
                &cookie,
            )
            .body(Body::empty())
            .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let body: serde_json::Value = body.parse().unwrap();
        assert_eq!(body["scope"], "room-1");
        assert!(body["preview"].is_null());
    }

    #[test]
    fn cello_env_carries_the_scoped_grant() {
        let storage = FleetStorage {
            endpoint: "https://ep".to_string(),
            region: "auto".to_string(),
            bucket: "outer-test".to_string(),
            credentials: CredentialSource::Static {
                access_key_id: "id".to_string(),
                secret_access_key: "secret".to_string(),
            },
        };
        let creds = crate::store::credentials::ScopedCredentials {
            access_key_id: "scoped-id".to_string(),
            secret_access_key: "scoped-secret".to_string(),
            session_token: Some("token".to_string()),
            minted_at: None,
            reused: false,
        };
        let env = cello_env(&storage, &creds);
        let get = |k: &str| env.iter().find(|(key, _)| key == k).map(|(_, v)| v.clone());
        assert_eq!(get("AWS_ACCESS_KEY_ID").as_deref(), Some("scoped-id"));
        assert_eq!(get("S3_ENDPOINT").as_deref(), Some("https://ep"));
        assert_eq!(get("AWS_SESSION_TOKEN").as_deref(), Some("token"));
        assert_eq!(get("AWS_REGION").as_deref(), Some("auto"));
        assert_eq!(get("AWS_EC2_METADATA_DISABLED").as_deref(), Some("true"));
    }
}
