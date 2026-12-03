//! HTTP surface: the platform host (operator probes now; MCP and OAuth
//! later) and every app host through [`proxy`].

pub mod badge;
pub mod client_ip;
pub mod console;
pub mod console_account;
pub mod console_actions;
pub mod console_admin;
pub mod console_admin_apps;
pub mod console_admin_code;
pub mod console_admin_telemetry;
pub mod console_admin_users;
pub mod console_billing;
pub mod console_code;
pub mod console_collaborators;
pub mod console_data;
pub mod console_domains;
pub mod console_export;
pub mod console_notify;
pub mod console_observe;
pub mod keys;
pub mod legal;
pub mod notify;
pub mod proxy;
pub mod site;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::json;
use sqlx::SqlitePool;

use crate::store::snapshot::StateSync;

#[derive(Clone)]
pub struct AppState {
    pub pool: SqlitePool,
    pub sync: StateSync,
    pub auth: crate::auth::AuthState,
    pub mcp: crate::mcp::McpState,
    pub site: site::SiteDir,
    pub legal: legal::LegalDir,
}

pub fn router(state: AppState) -> Router {
    // The console API and sign-in are explicit routes, so they win over the
    // site fallback below (which serves the static `/console` pages): even
    // if a build ever emitted `console/sign-in/index.html`, the Rust
    // handler still answers `/console/sign-in`.
    let console = console::router(state.clone());
    // Data panels (D1, R2, Durable Objects): explicit Axum routes like the
    // console API above, so they win over the site fallback below.
    let console_data = console_data::routes();
    // `/keys` (D3): the web flow scripts use to mint an API key. An explicit
    // route, like the console above, so it wins over the site fallback.
    let keys = keys::routes();
    Router::new()
        .route("/health", get(health))
        .route("/ready", get(ready))
        // The MCP endpoint lives on the platform host only: this router
        // never serves app hosts. GET/DELETE on /mcp answer 405 from the
        // method router; the handler refuses bodies over 32 MiB (§8.1).
        .route("/mcp", post(crate::mcp::mcp_handler))
        // Host-served legal pages (EN + PL): explicit routes, so they win
        // over the site fallback below (the docs build no longer emits
        // them). `axum::routing::get` answers HEAD too.
        .route("/terms", get(legal::serve_terms))
        .route("/privacy", get(legal::serve_privacy))
        .route("/pl/terms", get(legal::serve_terms_pl))
        .route("/pl/privacy", get(legal::serve_privacy_pl))
        .merge(console)
        .merge(console_data)
        .merge(keys)
        .merge(notify::routes())
        .fallback(platform_fallback)
        .with_state(state)
}

/// Operator-managed domain-verification files (`OUTER_WELL_KNOWN_DIR`,
/// default `<data dir>/well-known`): `GET`/`HEAD /.well-known/<rest>`
/// serves `<dir>/<rest>` as `text/plain` when it is an existing regular
/// file, so directory listings (OpenAI app submissions, Muse connectors,
/// future verifiers) need a host file, never a release. Anything rejected
/// falls through to the site exactly as today.
const WELL_KNOWN_PREFIX: &str = "/.well-known/";
/// Bounds keeping one verification read small and host-shaped.
const WELL_KNOWN_MAX_REST_BYTES: usize = 256;
const WELL_KNOWN_MAX_SEGMENTS: usize = 4;
const WELL_KNOWN_MAX_FILE_BYTES: usize = 64 * 1024;
/// Google Connected Apps domain verification path: the configured tokens
/// serve here as `{"verification_tokens":[...]}` JSON.
const GOOGLE_CONNECTED_APPS_PATH: &str = "/.well-known/google-connected-apps";

/// Serve one operator verification file, or `None` to fall through to the
/// site. The raw (still percent-encoded) remainder must be short, dot-safe
/// segments; the base is canonicalized per request (cheap on this cold
/// path, and robust to the operator recreating the dir) and a symlinked
/// base is refused outright; the joined path must canonicalize back under
/// the base, so no symlink on the way down can escape it. The final file
/// is opened with `O_NOFOLLOW`, fstat-checked for regular-file + size,
/// verified against the base through `/proc/self/fd`, and read from the
/// handle with a bound, closing the check-then-read gap.
/// Files are read per request (small; no caching) so operators add/remove
/// challenges without a restart.
async fn serve_well_known_file(
    dir: &std::path::Path,
    method: &str,
    path: &str,
) -> Option<Response> {
    use std::os::unix::fs::OpenOptionsExt as _;
    use tokio::io::AsyncReadExt as _;
    let rest = path.strip_prefix(WELL_KNOWN_PREFIX)?;
    if !valid_well_known_rest(rest) {
        return None;
    }
    // A symlinked base is refused outright rather than resolved, so the
    // served tree is always exactly the configured directory; a missing
    // base errors the same way (feature off: fall through).
    if tokio::fs::symlink_metadata(dir)
        .await
        .ok()?
        .file_type()
        .is_symlink()
    {
        return None;
    }
    let base = tokio::fs::canonicalize(dir).await.ok()?;
    // Safe segments (`..`, `/`, and empties rejected above) keep the
    // lexical join under the base; the canonical check below confines the
    // resolved path, so intermediate symlinks cannot escape either.
    let mut full = base.clone();
    for segment in rest.split('/') {
        full.push(segment);
    }
    if !tokio::fs::canonicalize(&full)
        .await
        .ok()?
        .starts_with(&base)
    {
        return None;
    }
    // Open the lexical path (not the resolved one) with `O_NOFOLLOW` so
    // a final component swapped for a symlink between the check above and
    // the open fails instead of serving elsewhere; fstat the handle for
    // regular-file + size, then read bounded from the handle.
    let std_file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&full)
        .ok()?;
    let meta = std_file.metadata().ok()?;
    if !meta.file_type().is_file() || meta.len() > WELL_KNOWN_MAX_FILE_BYTES as u64 {
        return None;
    }
    // Defense in depth: verify the opened handle really lives under the
    // canonical base. `/proc/self/fd` resolves the fd itself, so even a
    // fully swapped path between the checks above and the open is
    // caught; fail closed when `/proc` is unavailable. `read_link` runs
    // on the blocking pool, so the runtime stays responsive.
    use std::os::unix::io::AsRawFd as _;
    let target = tokio::fs::read_link(format!("/proc/self/fd/{}", std_file.as_raw_fd()))
        .await
        .ok()?;
    if !target.starts_with(&base) {
        return None;
    }
    let file = tokio::fs::File::from_std(std_file);
    let mut bytes = Vec::new();
    file.take(WELL_KNOWN_MAX_FILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .await
        .ok()?;
    if bytes.len() > WELL_KNOWN_MAX_FILE_BYTES {
        return None;
    }
    // HEAD answers the same headers; hyper sends no body for it.
    let body = if method == "HEAD" {
        axum::body::Body::empty()
    } else {
        axum::body::Body::from(bytes)
    };
    let mut res = (StatusCode::OK, body).into_response();
    let headers = res.headers_mut();
    headers.insert(
        axum::http::header::CONTENT_TYPE,
        "text/plain; charset=utf-8"
            .parse()
            .expect("static content type parses"),
    );
    headers.insert(
        axum::http::header::CACHE_CONTROL,
        "no-store".parse().expect("static cache value parses"),
    );
    Some(res)
}

/// The raw remainder must be at most 256 bytes in at most 4 `/`-separated
/// segments of `[A-Za-z0-9._-]+`, none empty and none `.`/`..`. Raw means
/// still percent-encoded here (`%` is not in the alphabet), so an encoded
/// traversal (`%2e%2e`) never decodes into anything else.
fn valid_well_known_rest(rest: &str) -> bool {
    if rest.is_empty() || rest.len() > WELL_KNOWN_MAX_REST_BYTES {
        return false;
    }
    let mut segments = 0;
    for segment in rest.split('/') {
        segments += 1;
        if segments > WELL_KNOWN_MAX_SEGMENTS {
            return false;
        }
        if segment.is_empty() || segment == "." || segment == ".." {
            return false;
        }
        if !segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.' || b == b'_')
        {
            return false;
        }
    }
    true
}

/// Platform-host fallback: auth-owned paths (OAuth, well-known discovery)
/// reach the auth router first; then the configured Google tokens and the
/// operator well-known dir; then the built web site (static files from
/// `OUTER_SITE_DIR`); the auth router's own 404 answers anything else.
async fn platform_fallback(State(state): State<AppState>, req: axum::extract::Request) -> Response {
    let method = req.method().as_str().to_string();
    let path = req.uri().path().to_string();
    let query = req.uri().query().map(str::to_string);
    let headers = req.headers().clone();
    // OAuth and the exact well-known discovery paths belong to the auth
    // router even when the site has no file for them: the site's 404 must
    // not swallow them. Every other `/.well-known/*` path tries the
    // operator dir first, then the site's files (Blume ships
    // `ai-catalog.json`, `ard.json`, `agent-skills/…` there).
    let auth_owned = crate::auth::owns_path(&path);
    if !auth_owned {
        // Google Connected Apps domain verification: the configured
        // tokens, served as JSON. Empty leaves the path to the site and
        // its 404.
        if path == GOOGLE_CONNECTED_APPS_PATH
            && (method == "GET" || method == "HEAD")
            && !state.auth.config.google_connected_apps_tokens.is_empty()
        {
            // HEAD answers the same headers with an empty body, matching
            // the operator dir handler below.
            let body = if method == "HEAD" {
                axum::body::Body::empty()
            } else {
                axum::body::Body::from(
                    json!({
                        "verification_tokens": state.auth.config.google_connected_apps_tokens,
                    })
                    .to_string(),
                )
            };
            return (
                StatusCode::OK,
                [
                    ("content-type", "application/json"),
                    ("cache-control", "no-store"),
                ],
                body,
            )
                .into_response();
        }
        // Operator-managed domain-verification files: auth-owned discovery
        // paths already returned above, so they keep priority over a
        // same-named file. Anything rejected (missing dir, bad path,
        // symlink, oversized file) falls through to the site below.
        if method == "GET" || method == "HEAD" {
            if let Some(res) =
                serve_well_known_file(&state.auth.config.well_known_dir, &method, &path).await
            {
                return res;
            }
        }
        if let Some(res) = state
            .site
            .serve_request(&method, &path, query.as_deref(), &headers)
            .await
        {
            return res;
        }
    }
    use tower::ServiceExt as _;
    match crate::auth::router(state.auth.clone()).oneshot(req).await {
        Ok(res) => res,
        Err(never) => match never {},
    }
}

/// The whole HTTP surface: requests for the platform host (or with no
/// `Host`) reach [`router`]; every other host is an app and goes to
/// [`proxy::handle`], which answers 404 for hosts that aren't apps.
pub fn app(platform: AppState, apps: proxy::ProxyState, platform_host: String) -> Router {
    let platform = router(platform);
    Router::new().fallback(move |req: axum::extract::Request| {
        let platform = platform.clone();
        let apps = apps.clone();
        let platform_host = platform_host.clone();
        async move {
            let host = proxy::request_host(&req)
                .map(|h| h.split(':').next().unwrap_or(&h).to_ascii_lowercase());
            match host {
                Some(host) if host != platform_host => proxy::handle(apps, req).await,
                _ => {
                    use tower::ServiceExt as _;
                    match platform.oneshot(req).await {
                        Ok(res) => res,
                        Err(never) => match never {},
                    }
                }
            }
        }
    })
}

/// Liveness: the process answers.
async fn health() -> &'static str {
    "ok"
}

/// Readiness: 200 only when every dependency answers, else 503 naming the
/// failing checks. The snapshot status rides along, and trips the gate only
/// after [`READY_LINEAGE_REFUSAL_LIMIT`] consecutive lineage refusals: by
/// then the host is serving writes it cannot back up, and monitoring must
/// see it as down. A slow bucket alone never takes the platform out of
/// rotation.
async fn ready(State(state): State<AppState>) -> Response {
    let mut failing = Vec::new();
    if let Err(err) = sqlx::query("SELECT 1").execute(&state.pool).await {
        failing.push(format!("db: {err}"));
    }
    let snapshot = state.sync.snapshot_status();
    if snapshot.consecutive_lineage_refusals >= crate::store::snapshot::READY_LINEAGE_REFUSAL_LIMIT
    {
        failing.push(format!(
            "snapshot: refusing uploads ({} consecutive, backups stopped): {}",
            snapshot.consecutive_lineage_refusals,
            snapshot.last_error.as_deref().unwrap_or("lineage refused"),
        ));
    }
    if failing.is_empty() {
        Json(json!({ "ok": true, "snapshot": snapshot })).into_response()
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ok": false, "failing": failing, "snapshot": snapshot })),
        )
            .into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    /// One request through the whole platform router.
    async fn get(
        app: &Router,
        path: &str,
        accept: Option<&str>,
    ) -> (StatusCode, axum::http::HeaderMap, String) {
        let mut req = Request::get(path);
        if let Some(accept) = accept {
            req = req.header(axum::http::header::ACCEPT, accept);
        }
        let res = app
            .clone()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = res.status();
        let headers = res.headers().clone();
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, headers, String::from_utf8(body.to_vec()).unwrap())
    }

    /// The platform router over a temp database and site dir, carrying
    /// `well-known/<rel> = body` operator files and Google Connected Apps
    /// verification tokens in the auth config. The dir defaults to
    /// `<dir>/well-known` (absent = feature off) unless files are given.
    async fn test_router(
        dir: &std::path::Path,
        site_root: &std::path::Path,
        well_known_files: &[(&str, &str)],
        google_tokens: &[&str],
    ) -> Router {
        let pool = crate::db::open(&dir.join("outer.sqlite")).await.unwrap();
        let mut auth = crate::auth::test_support::test_state(pool.clone());
        let well_known = dir.join("well-known");
        for (rel, body) in well_known_files {
            let dest = well_known.join(rel);
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(&dest, body).unwrap();
        }
        auth.config.well_known_dir = well_known;
        auth.config.google_connected_apps_tokens =
            google_tokens.iter().map(|t| t.to_string()).collect();
        router(AppState {
            pool: pool.clone(),
            sync: StateSync::new("test"),
            auth: auth.clone(),
            mcp: crate::mcp::McpState::for_tests(pool.clone(), auth),
            site: site::SiteDir::new(site_root),
            legal: legal::LegalDir::missing(),
        })
    }

    #[tokio::test]
    async fn ready_reports_a_closed_database() {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("outer.sqlite"))
            .await
            .unwrap();
        let auth = crate::auth::test_support::test_state(pool.clone());
        let app = router(AppState {
            pool: pool.clone(),
            sync: StateSync::new("test"),
            auth: auth.clone(),
            mcp: crate::mcp::McpState::for_tests(pool.clone(), auth),
            site: site::SiteDir::new(std::path::Path::new("/nonexistent")),
            legal: legal::LegalDir::missing(),
        });

        let ok = app
            .clone()
            .oneshot(Request::get("/ready").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);

        pool.close().await;
        let down = app
            .oneshot(Request::get("/ready").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(down.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    /// `/ready` fails after sustained lineage refusals (backups stopped),
    /// naming the refusal — and recovers when an upload lands again.
    #[tokio::test]
    async fn ready_fails_after_sustained_lineage_refusals() {
        use crate::store::snapshot::{SnapshotConfig, READY_LINEAGE_REFUSAL_LIMIT};
        use crate::store::Store;

        // A bucket holding another database's snapshot.
        let bucket_dir = tempfile::tempdir().unwrap();
        let bucket_db = bucket_dir.path().join("outer.sqlite");
        let url = format!("sqlite:{0}?mode=rwc", bucket_db.display());
        let bucket_pool = sqlx::SqlitePool::connect(&url).await.unwrap();
        sqlx::query("CREATE TABLE kv (k TEXT PRIMARY KEY, v TEXT)")
            .execute(&bucket_pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO kv (k, v) VALUES ('a', '1')")
            .execute(&bucket_pool)
            .await
            .unwrap();
        let bucket_store = Store::memory();
        let bucket_cfg = SnapshotConfig {
            db_path: bucket_db,
            key_prefix: "outer/state".into(),
            host_id: "host-1".into(),
        };
        let seeder = StateSync::new("host-1");
        seeder.claim(&bucket_store, &bucket_cfg).await.unwrap();
        seeder
            .snapshot_now(&bucket_pool, &bucket_store, &bucket_cfg)
            .await
            .unwrap();
        bucket_pool.close().await;

        // This host: same bucket, different database, no sidecar.
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("outer.sqlite"))
            .await
            .unwrap();
        sqlx::query("CREATE TABLE kv (k TEXT PRIMARY KEY, v TEXT)")
            .execute(&pool)
            .await
            .unwrap();
        let sync = StateSync::new("host-1");
        let auth = crate::auth::test_support::test_state(pool.clone());
        let app = router(AppState {
            pool: pool.clone(),
            sync: sync.clone(),
            auth: auth.clone(),
            mcp: crate::mcp::McpState::for_tests(pool.clone(), auth),
            site: site::SiteDir::new(std::path::Path::new("/nonexistent")),
            legal: legal::LegalDir::missing(),
        });
        let cfg = SnapshotConfig {
            db_path: dir.path().join("outer.sqlite"),
            key_prefix: "outer/state".into(),
            host_id: "host-1".into(),
        };
        assert_eq!(get(&app, "/ready", None).await.0, StatusCode::OK);
        for _ in 0..READY_LINEAGE_REFUSAL_LIMIT {
            sync.snapshot_now(&pool, &bucket_store, &cfg)
                .await
                .expect_err("wrong bucket refuses");
        }
        let (status, _, body) = get(&app, "/ready", None).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            body.contains("refusing uploads") && body.contains("refusing state snapshot upload"),
            "ready names the refusal: {body}"
        );
        // A landed upload clears the tripwire.
        let home = Store::memory();
        sync.claim(&home, &cfg).await.unwrap();
        sync.snapshot_now(&pool, &home, &cfg).await.unwrap();
        assert_eq!(get(&app, "/ready", None).await.0, StatusCode::OK);
        pool.close().await;
    }

    /// The platform fallback order: Outer's own routes first, then the
    /// built site, then the auth router (OAuth, well-known) with its 404.
    #[tokio::test]
    async fn platform_fallback_serves_site_then_auth() {
        let site_root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(site_root.path().join("connect")).unwrap();
        std::fs::write(site_root.path().join("index.html"), "<h1>Outer</h1>").unwrap();
        std::fs::write(
            site_root.path().join("connect/index.html"),
            "<h1>Connect</h1>",
        )
        .unwrap();
        std::fs::write(site_root.path().join("connect.md"), "# Connect\n").unwrap();
        std::fs::write(site_root.path().join("404.html"), "<h1>Missing</h1>").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("outer.sqlite"))
            .await
            .unwrap();
        let auth = crate::auth::test_support::test_state(pool.clone());
        let app = router(AppState {
            pool: pool.clone(),
            sync: StateSync::new("test"),
            auth: auth.clone(),
            mcp: crate::mcp::McpState::for_tests(pool.clone(), auth),
            site: site::SiteDir::new(site_root.path()),
            legal: legal::LegalDir::missing(),
        });

        // Outer's own routes win and never reach the site.
        let (status, _, body) = get(&app, "/health", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "ok");

        // The site serves extensionless routes and the .md twin.
        let (status, _, body) = get(&app, "/", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "<h1>Outer</h1>");
        let (status, headers, _) = get(&app, "/connect", Some("text/markdown")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers[axum::http::header::CONTENT_TYPE],
            "text/markdown; charset=utf-8"
        );

        // Trailing slashes redirect; missing pages use the site's 404.
        let res = app
            .clone()
            .oneshot(Request::get("/connect/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::MOVED_PERMANENTLY);
        assert_eq!(res.headers()[axum::http::header::LOCATION], "/connect");
        let (status, _, body) = get(&app, "/nope", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, "<h1>Missing</h1>");

        // OAuth and OpenID discovery aliases both reach the auth router.
        for path in [
            "/.well-known/oauth-authorization-server",
            "/.well-known/openid-configuration",
        ] {
            let (status, _, _) = get(&app, path, None).await;
            assert_eq!(status, StatusCode::OK, "{path}");
        }
    }

    /// `/.well-known/*`: only the auth router's exact discovery paths are
    /// auth-owned; everything else tries the operator dir, then the site.
    #[tokio::test]
    async fn well_known_is_site_except_auth_paths() {
        let site_root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(site_root.path().join(".well-known/agent-skills")).unwrap();
        std::fs::write(
            site_root.path().join(".well-known/ai-catalog.json"),
            "{\"apps\":[]}",
        )
        .unwrap();
        std::fs::write(
            site_root.path().join(".well-known/agent-skills/index.json"),
            "[]",
        )
        .unwrap();
        // A site file at an auth-owned path must lose to the auth router.
        std::fs::write(
            site_root
                .path()
                .join(".well-known/oauth-authorization-server"),
            "from-site",
        )
        .unwrap();
        std::fs::write(
            site_root.path().join(".well-known/openid-configuration"),
            "from-site",
        )
        .unwrap();
        std::fs::write(site_root.path().join("404.html"), "<h1>Missing</h1>").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let app = test_router(dir.path(), site_root.path(), &[], &[]).await;

        // Blume's own well-known files are served, nested paths included.
        let (status, headers, body) = get(&app, "/.well-known/ai-catalog.json", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers[axum::http::header::CONTENT_TYPE],
            "application/json"
        );
        assert_eq!(body, "{\"apps\":[]}");
        let (status, _, body) = get(&app, "/.well-known/agent-skills/index.json", None).await;
        assert_eq!((status, body.as_str()), (StatusCode::OK, "[]"));

        // The auth router wins for both discovery aliases even when the site
        // directory holds files with the same names.
        for path in [
            "/.well-known/oauth-authorization-server",
            "/.well-known/openid-configuration",
        ] {
            let (status, headers, body) = get(&app, path, None).await;
            assert_eq!(status, StatusCode::OK, "{path}");
            assert_eq!(
                headers[axum::http::header::CONTENT_TYPE],
                "application/json"
            );
            assert!(body.contains("\"issuer\""), "{body}");
        }
        let (status, _, _) = get(&app, "/.well-known/oauth-protected-resource", None).await;
        assert_eq!(status, StatusCode::OK);

        // Unknown well-known paths are the site's, so its 404 answers.
        let (status, _, body) = get(&app, "/.well-known/nope", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, "<h1>Missing</h1>");

        // Absent operator dir: no handler, so the challenge path falls
        // through to the site's 404 too.
        let (status, _, _) = get(&app, "/.well-known/openai-apps-challenge", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    /// `OUTER_WELL_KNOWN_DIR` files: `GET`/`HEAD /.well-known/<rest>`
    /// serves the exact bytes as plain text with `no-store`; auth-owned
    /// paths still win over a same-named file; every rejected path falls
    /// through to the site and never reads outside the dir.
    #[tokio::test]
    async fn well_known_dir_serves_operator_files() {
        let site_root = tempfile::tempdir().unwrap();
        std::fs::write(site_root.path().join("404.html"), "<h1>Missing</h1>").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let app = test_router(
            dir.path(),
            site_root.path(),
            &[
                ("muse-challenge/abc123", "claude-code-token"),
                (
                    "openai-apps-challenge",
                    "openai-apps-challenge-token-abc123",
                ),
                ("a/b/c/d", "four-deep"),
            ],
            &[],
        )
        .await;

        // Files serve with their exact bytes, as plain text, never cached —
        // including the migrated OpenAI challenge path.
        for (path, body) in [
            ("/.well-known/muse-challenge/abc123", "claude-code-token"),
            (
                "/.well-known/openai-apps-challenge",
                "openai-apps-challenge-token-abc123",
            ),
            ("/.well-known/a/b/c/d", "four-deep"),
        ] {
            let (status, headers, got) = get(&app, path, None).await;
            assert_eq!(status, StatusCode::OK, "{path}");
            assert_eq!(
                headers[axum::http::header::CONTENT_TYPE],
                "text/plain; charset=utf-8",
                "{path}"
            );
            assert_eq!(
                headers[axum::http::header::CACHE_CONTROL],
                "no-store",
                "{path}"
            );
            assert_eq!(got, body, "{path}");
        }

        // HEAD gets the same status and headers (hyper sends no body).
        let res = app
            .clone()
            .oneshot(
                Request::head("/.well-known/muse-challenge/abc123")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            res.headers()[axum::http::header::CONTENT_TYPE],
            "text/plain; charset=utf-8"
        );
        assert_eq!(res.headers()[axum::http::header::CACHE_CONTROL], "no-store");

        // Reads happen per request: a host edit goes live with no restart.
        std::fs::write(
            dir.path().join("well-known/muse-challenge/abc123"),
            "rotated-token",
        )
        .unwrap();
        let (status, _, body) = get(&app, "/.well-known/muse-challenge/abc123", None).await;
        assert_eq!((status, body.as_str()), (StatusCode::OK, "rotated-token"));

        // Missing files fall through to the site's 404.
        let (status, _, body) = get(&app, "/.well-known/nope", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, "<h1>Missing</h1>");

        // Traversal, encoded traversal, empty segments, over-deep and
        // bad-character paths all fall through to the site's 404.
        let mut rejected = vec![
            "/.well-known/%2e%2e/secret".to_string(),
            "/.well-known/%2E%2E/secret".to_string(),
            "/.well-known//abs".to_string(),
            "/.well-known/a/b/c/d/e".to_string(),
            "/.well-known/price$now".to_string(),
            "/.well-known/.".to_string(),
            "/.well-known/a/./b".to_string(),
            "/.well-known".to_string(),
            format!("/.well-known/{}", "a".repeat(257)),
        ];
        for path in rejected.drain(..) {
            let (status, _, body) = get(&app, &path, None).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
            assert_eq!(body, "<h1>Missing</h1>", "{path}");
        }

        // A literal `..` falls through to the site too; the site answers
        // its own plain 404 for dot-dot paths (same as today, no new page).
        let (status, _, body) = get(&app, "/.well-known/../secret", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, "not found");

        // Trailing-slash paths fall through to the site's redirect, exactly
        // as today (no special error page).
        let res = app
            .clone()
            .oneshot(
                Request::get("/.well-known/trailing/")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::MOVED_PERMANENTLY);
        assert_eq!(
            res.headers()[axum::http::header::LOCATION],
            "/.well-known/trailing"
        );

        // Symlinks never resolve: a file link and a directory link on the
        // way down both fall through, never reading outside the dir.
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret"), "outside-bytes").unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("secret"),
            dir.path().join("well-known/link-file"),
        )
        .unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("well-known/link-dir")).unwrap();
        for path in ["/.well-known/link-file", "/.well-known/link-dir/secret"] {
            let (status, _, body) = get(&app, path, None).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
            assert_eq!(body, "<h1>Missing</h1>", "{path}");
        }

        // A symlinked base is refused outright, even when it resolves to
        // the real dir: the served tree is always exactly the configured
        // directory.
        let linkbase = dir.path().join("linkbase");
        std::os::unix::fs::symlink(dir.path().join("well-known"), &linkbase).unwrap();
        let res =
            serve_well_known_file(&linkbase, "GET", "/.well-known/muse-challenge/abc123").await;
        assert!(res.is_none());

        // An oversized file falls through instead of serving.
        std::fs::write(dir.path().join("well-known/big"), "x".repeat(64 * 1024 + 1)).unwrap();
        let (status, _, body) = get(&app, "/.well-known/big", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, "<h1>Missing</h1>");

        // Auth-owned discovery paths still win over a same-named file.
        std::fs::write(
            dir.path().join("well-known/oauth-authorization-server"),
            "from-operator-dir",
        )
        .unwrap();
        let (status, headers, body) =
            get(&app, "/.well-known/oauth-authorization-server", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers[axum::http::header::CONTENT_TYPE],
            "application/json"
        );
        assert!(body.contains("\"issuer\""), "{body}");

        // Only GET/HEAD serve: other methods fall through to the router.
        let res = app
            .clone()
            .oneshot(
                Request::post("/.well-known/muse-challenge/abc123")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
    }

    /// A missing operator dir is feature-off: every challenge path falls
    /// through to the site (no error, no handler).
    #[tokio::test]
    async fn well_known_dir_missing_is_feature_off() {
        let site_root = tempfile::tempdir().unwrap();
        std::fs::write(site_root.path().join("404.html"), "<h1>Missing</h1>").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let app = test_router(dir.path(), site_root.path(), &[], &[]).await;
        assert!(!dir.path().join("well-known").exists());
        let (status, _, body) = get(&app, "/.well-known/openai-apps-challenge", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, "<h1>Missing</h1>");
    }

    /// `/.well-known/google-connected-apps`: unset falls through to the
    /// site's 404; set serves the tokens as JSON in configured order.
    #[tokio::test]
    async fn google_connected_apps_serves_tokens_as_json() {
        let site_root = tempfile::tempdir().unwrap();
        std::fs::write(site_root.path().join("404.html"), "<h1>Missing</h1>").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let app = test_router(dir.path(), site_root.path(), &[], &[]).await;

        // Unset: no handler, so the path falls through to the site's 404.
        let (status, _, body) = get(&app, "/.well-known/google-connected-apps", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, "<h1>Missing</h1>");

        // Set: exact JSON body, in order, never cached.
        let dir = tempfile::tempdir().unwrap();
        let app = test_router(dir.path(), site_root.path(), &[], &["a", "b"]).await;
        let (status, headers, body) = get(&app, "/.well-known/google-connected-apps", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers[axum::http::header::CONTENT_TYPE],
            "application/json"
        );
        assert_eq!(headers[axum::http::header::CACHE_CONTROL], "no-store");
        assert_eq!(body, "{\"verification_tokens\":[\"a\",\"b\"]}");

        // HEAD gets the same status and headers (hyper sends no body).
        let res = app
            .clone()
            .oneshot(
                Request::head("/.well-known/google-connected-apps")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            res.headers()[axum::http::header::CONTENT_TYPE],
            "application/json"
        );
        assert_eq!(res.headers()[axum::http::header::CACHE_CONTROL], "no-store");
    }
}
