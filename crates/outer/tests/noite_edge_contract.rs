//! Real-wire Outer <-> Noite edge-authorization contract (stack spec §4.5).
//!
//! `#[ignore]`d: the `noite-edge-contract` CI job starts the disposable
//! stack in `e2e/noite-edge.compose.yml` (real Noite image, real Caddy edge
//! module, protected Unix socket mount), provisions a project, a preview
//! and a custom host, then runs this test with the `fixture.env` it wrote.
//! The test binds Outer's real decision server on the shared socket and
//! drives HTTP/WebSocket through Noite — there is no fake Caddy, no fake
//! HMAC and no TCP hook form.
//!
//! Two transport lanes share that fixture:
//!   - `real_wire_edge_auth_contract` drives Noite's edge directly over TCP
//!     as the fixture uid (the runner), covering the full gate policy and,
//!     in probe 10, the direct-look wire: a real minted one-time token
//!     renders once with the console recorder, replay is gated, and
//!     invalid/expired/suspended/held presentations are refused.
//!   - `real_wire_unix_connector_transport` runs as root and proves only the
//!     transport: root Outer's `EdgeHttpClient` -> verified Unix socket ->
//!     the real `outer edge-connector` CLI as the non-root trusted uid ->
//!     Noite's nft-gated loopback edge -> the same decision server. The
//!     authority's own `/ready` probe is socket-backed, so it re-verifies the
//!     connector before the decision server starts; the nft allowlist
//!     refuses root's own TCP dial, so the content can only have arrived
//!     through the connector.
//!   - `real_wire_app_delivery` runs as root on a `--bootstrap-only` fixture
//!     (no seeded app or preview) and proves the product app path: a
//!     disposable dogfood account provisions and ships one Worker through the
//!     same functions MCP `create_app` uses, and a real HTTP GET through the
//!     product app proxy over that connector returns the app's own response
//!     (including its migrated D1 row).
//!   - `hosted_canary_edge_auth_serve` is the hosted canary's serve
//!     proof against the production pin: `e2e/noite-hosted-canary.sh`
//!     builds this binary unprivileged (workflow), then runs exactly
//!     this probe as root after seeding its one project. It boots the
//!     real authority on the scratch socket for that project/slug and
//!     issues serve/report/challenge requests via the real connector;
//!     success prints `NOITE_HOSTED_CANARY_EDGE_AUTH_OK ...`, which the
//!     script requires verbatim. No background server or bypass.
//!
//! Run locally:
//!
//! ```sh
//! OUTER_NOITE_EDGE_IMAGE=<exact tag+digest> e2e/noite-edge-fixture.sh up
//! source /tmp/outer-noite-edge-*/fixture.env
//! cargo test --locked --test noite_edge_contract -- --ignored
//! sudo -E env OUTER_NOITE_EDGE_CONNECTOR_REQUIRED=1 \
//!   target/debug/deps/noite_edge_contract-* real_wire_unix_connector_transport --ignored
//! e2e/noite-edge-fixture.sh down <state-dir>
//! ```
//!
//! Without `OUTER_NOITE_EDGE_FIXTURE=1` the test returns early, so the
//! default suite never dials or binds anything.

use std::net::SocketAddr;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use http_body_util::BodyExt;
use outer::access::AccessKey;
use outer::age::AgeKey;
use outer::apps::{self, Allocation};
use outer::config::{CrawlConfig, EdgeAuthConfig, NoiteConfig};
use outer::fleet::manager::{FleetManager, FleetStorage, ManagerSettings};
use outer::http::proxy::{self, ProxyState};
use outer::moderation::crawl::{self, HostedCrawl};
use outer::moderation::jev::{JevClient, JevConfig};
use outer::observe::metrics::MetricsAgg;
use outer::platform::edge;
use outer::platform::edge_client::{EdgeHttpClient, EdgeSocket};
use outer::platform::ingress::{EdgeIngress, EdgeIngressConfig};
use outer::platform::{self, NoitePlatform, Platform as _, ProjectRef};
use outer::secrets::SecretsKey;
use outer::store::credentials::CredentialSource;
use sqlx::SqlitePool;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const PIN: &str = "482913";

struct Fixture {
    pool: SqlitePool,
    _db: tempfile::TempDir,
    client: reqwest::Client,
    edge_http: String,
    edge_addr: SocketAddr,
    host: String,
    preview_host: String,
    base_domain: String,
    slug: String,
    project_id: String,
    ready_url: String,
    noite_api: String,
    grant_file: PathBuf,
    auth_socket: PathBuf,
    connector_socket: PathBuf,
    expected_bind: String,
    trusted_uid: u32,
    ingress: Arc<EdgeIngress>,
    jev: JevClient,
    _jev: JevStandIn,
    _socket: tokio::task::JoinHandle<()>,
    _ingress: tokio::task::JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // Both lanes share the fixture state directory. Remove only the
        // authority socket and its private directory when this uid owns
        // them, so the runner-owned teardown can still clear the state
        // directory after a root-owned lane.
        if let Ok(meta) = std::fs::symlink_metadata(&self.auth_socket) {
            if meta.file_type().is_socket() && meta.uid() == euid() {
                let _ = std::fs::remove_file(&self.auth_socket);
            }
        }
        if let Some(dir) = self.auth_socket.parent() {
            if let Ok(meta) = std::fs::symlink_metadata(dir) {
                if meta.is_dir() && meta.uid() == euid() {
                    let _ = std::fs::remove_dir(dir);
                }
            }
        }
    }
}

/// A local Cloudflare AI Gateway stand-in that answers every question clean.
/// The edge, the crawler and the database are real; only the classifier's
/// network endpoint is local, as in the publish-gate lane.
struct JevStandIn {
    base_url: String,
    _task: tokio::task::JoinHandle<()>,
}

async fn start_jev() -> JevStandIn {
    use axum::body::Bytes;
    use axum::routing::post;
    use axum::Router;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/{*rest}",
        post(|body: Bytes| async move {
            let value: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
            let questions = value
                .pointer("/input/questions")
                .and_then(|v| v.as_object())
                .cloned()
                .unwrap_or_default();
            let mut answers = serde_json::Map::new();
            for (qid, question) in &questions {
                let value = if question.get("type").and_then(|t| t.as_str()) == Some("score") {
                    serde_json::json!({"type": "score", "score": 0.0})
                } else {
                    serde_json::json!({"type": "noul", "noul": 0.01})
                };
                answers.insert(qid.clone(), value);
            }
            axum::Json(serde_json::json!({
                "success": true,
                "errors": [],
                "result": {"answers": answers, "usage": {}},
            }))
        }),
    );
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    JevStandIn {
        base_url: format!("http://{addr}"),
        _task: task,
    }
}

fn env(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} must be set by the fixture"))
}

fn euid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// Create or adopt exactly the private directory the authority must own. A
/// directory owned by another uid is refused: root must not silently chmod
/// a directory it does not own into the protected-parent shape.
fn ensure_private_dir(path: &Path) {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            assert!(meta.is_dir(), "{} is not a directory", path.display());
            assert_eq!(
                meta.uid(),
                euid(),
                "{} is owned by uid {}, not the authority uid {}",
                path.display(),
                meta.uid(),
                euid()
            );
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(path).unwrap_or_else(|err| {
                panic!("create {}: {err}", path.display());
            });
        }
        Err(err) => panic!("inspect {}: {err}", path.display()),
    }
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
        .unwrap_or_else(|err| panic!("chmod 0700 {}: {err}", path.display()));
    let meta = std::fs::symlink_metadata(path).expect("re-inspect the authority dir");
    assert_eq!(meta.mode() & 0o777, 0o700);
}

/// The direct TCP lane and the Unix connector lane run in separate CI steps
/// against one fixture. The direct lane binds the authority socket as the
/// fixture uid and leaves its directory behind; the root lane must own that
/// same in-container path. The fixture state directory is disposable, so
/// the root lane adopts the empty/stale authority subdirectory by replacing
/// it. A symlink or a non-directory is refused, never followed.
fn reset_authority_dir(path: &Path) {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            assert!(
                !meta.file_type().is_symlink(),
                "{} must not be a symlink",
                path.display()
            );
            assert!(meta.is_dir(), "{} is not a directory", path.display());
            std::fs::remove_dir_all(path)
                .unwrap_or_else(|err| panic!("clear {}: {err}", path.display()));
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => panic!("inspect {}: {err}", path.display()),
    }
    ensure_private_dir(path);
}

struct FixtureEnv {
    socket: PathBuf,
    secret: String,
    base_domain: String,
    edge_http: String,
    edge_addr: SocketAddr,
    /// Empty in `--bootstrap-only` mode: no fixture app/preview is seeded.
    project_id: String,
    /// Empty in `--bootstrap-only` mode.
    slug: String,
    /// Empty in `--bootstrap-only` mode.
    preview_host: String,
    ready_url: String,
    noite_api: String,
    grant_file: PathBuf,
    connector_socket: PathBuf,
    expected_bind: String,
    trusted_uid: u32,
    trusted_gid: u32,
    /// Empty in `--bootstrap-only` mode.
    host: String,
    /// The fixture was started with `--bootstrap-only`: the instance has no
    /// projects, so no fixture app row, preview or preview-host proof exists.
    bootstrap: bool,
}

impl FixtureEnv {
    fn load() -> Option<Self> {
        if std::env::var("OUTER_NOITE_EDGE_FIXTURE").ok().as_deref() != Some("1") {
            if std::env::var("OUTER_NOITE_EDGE_REQUIRED").ok().as_deref() == Some("1") {
                panic!("OUTER_NOITE_EDGE_REQUIRED=1 but OUTER_NOITE_EDGE_FIXTURE is not 1");
            }
            return None;
        }
        let bootstrap = std::env::var("OUTER_NOITE_EDGE_BOOTSTRAP_ONLY")
            .ok()
            .as_deref()
            == Some("1");
        let socket = PathBuf::from(env("OUTER_EDGE_AUTH_SOCKET"));
        let secret = env("OUTER_EDGE_AUTH_SECRET");
        let base_domain = env("OUTER_NOITE_EDGE_BASE_DOMAIN");
        let edge_http = env("OUTER_NOITE_EDGE_HTTP");
        let edge_addr = outer::platform::edge_client::parse_edge_origin(&edge_http)
            .expect("fixture edge origin")
            .addr;
        // The common fixture env is the whole contract in bootstrap mode;
        // the seeded app/preview variables exist only in the default mode.
        let (project_id, slug, preview_host, host) = if bootstrap {
            (String::new(), String::new(), String::new(), String::new())
        } else {
            let project_id = env("OUTER_NOITE_EDGE_PROJECT");
            let slug = env("OUTER_NOITE_EDGE_SLUG");
            let preview_host = env("OUTER_NOITE_EDGE_PREVIEW_HOST");
            assert!(
                outer::platform::policy::flat_preview_matches(
                    &slug,
                    &preview_host,
                    std::slice::from_ref(&base_domain)
                ),
                "preview {preview_host} is not the flat canonical host for {slug}"
            );
            let host = format!("{slug}.{base_domain}");
            (project_id, slug, preview_host, host)
        };
        let ready_url = env("OUTER_NOITE_EDGE_READY");
        let noite_api = env("OUTER_NOITE_EDGE_API");
        let grant_file = PathBuf::from(env("OUTER_NOITE_EDGE_GRANT_FILE"));
        let connector_socket = PathBuf::from(env("OUTER_NOITE_EDGE_CONNECTOR_SOCKET"));
        let expected_bind = env("OUTER_NOITE_EDGE_EXPECT_BIND");
        let trusted_uid: u32 = env("OUTER_NOITE_EDGE_EXPECT_UID")
            .parse()
            .expect("fixture authority uid");
        let trusted_gid: u32 = env("OUTER_NOITE_EDGE_EXPECT_GID")
            .parse()
            .expect("fixture authority gid");
        Some(Self {
            socket,
            secret,
            base_domain,
            edge_http,
            edge_addr,
            project_id,
            slug,
            preview_host,
            ready_url,
            noite_api,
            grant_file,
            connector_socket,
            expected_bind,
            trusted_uid,
            trusted_gid,
            host,
            bootstrap,
        })
    }

    /// The direct lane's authority: this process is the trusted non-root uid
    /// that dials the nft-gated edge itself.
    fn tcp_ingress(&self) -> EdgeIngressConfig {
        EdgeIngressConfig::from_noite(&self.noite_api, &self.edge_http, self.trusted_uid, None)
            .expect("fixture direct ingress config")
    }

    /// The root lane's authority: root Outer reaches the edge through the
    /// already-running connector, and every probe re-dials that same verified
    /// socket before it accepts the `/ready` proof. `from_noite` also pins the
    /// connector peer uid and expected endpoint to this fixture's origin.
    fn connector_ingress(&self, socket: EdgeSocket) -> EdgeIngressConfig {
        EdgeIngressConfig::from_noite(
            &self.noite_api,
            &self.edge_http,
            self.trusted_uid,
            Some(socket),
        )
        .expect("fixture connector ingress config")
    }
}

impl FixtureEnv {
    /// The hosted-canary lane's fixture, loaded from the canary script's
    /// private env file instead of the process environment: the shared
    /// HMAC secret then never appears in argv or a printed environment.
    /// Fail-closed: a missing path, a non-0600 or foreign-owned file, or
    /// a missing key panics before anything is dialled or bound, so an
    /// absent authority can never be mistaken for a pass.
    fn load_canary() -> Self {
        let path = PathBuf::from(
            std::env::var("OUTER_NOITE_EDGE_CANARY_ENV_FILE").unwrap_or_else(|_| {
                panic!(
                    "OUTER_NOITE_EDGE_CANARY_ENV_FILE must name the canary edge env file \
                     (fail-closed: refusing to run without a real authority)"
                )
            }),
        );
        let meta = std::fs::symlink_metadata(&path)
            .unwrap_or_else(|err| panic!("inspect {}: {err}", path.display()));
        assert_eq!(
            meta.mode() & 0o777,
            0o600,
            "{} must be 0600 (it carries the shared edge-auth secret)",
            path.display()
        );
        assert_eq!(
            meta.uid(),
            euid(),
            "{} is owned by uid {}, not the authority uid {}",
            path.display(),
            meta.uid(),
            euid()
        );
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|err| panic!("read {}: {err}", path.display()));
        let mut values: std::collections::HashMap<String, String> = Default::default();
        for line in text.lines() {
            if let Some((key, value)) = line.split_once('=') {
                values.insert(key.trim().to_string(), value.trim().to_string());
            }
        }
        let get = |name: &str| -> String {
            values
                .get(name)
                .filter(|value| !value.is_empty())
                .cloned()
                .unwrap_or_else(|| panic!("{name} must be set in the canary edge env file"))
        };
        let edge_http = get("OUTER_NOITE_EDGE_HTTP");
        let edge_addr = outer::platform::edge_client::parse_edge_origin(&edge_http)
            .expect("canary edge origin")
            .addr;
        let slug = get("OUTER_NOITE_EDGE_SLUG");
        let base_domain = get("OUTER_NOITE_EDGE_BASE_DOMAIN");
        Self {
            socket: PathBuf::from(get("OUTER_EDGE_AUTH_SOCKET")),
            secret: get("OUTER_EDGE_AUTH_SECRET"),
            host: format!("{slug}.{base_domain}"),
            base_domain,
            edge_http,
            edge_addr,
            project_id: get("OUTER_NOITE_EDGE_PROJECT"),
            // The one-project canary does not deploy a preview.
            preview_host: String::new(),
            slug,
            ready_url: get("OUTER_NOITE_EDGE_READY"),
            noite_api: get("OUTER_NOITE_EDGE_API"),
            grant_file: PathBuf::from(get("OUTER_NOITE_EDGE_GRANT_FILE")),
            connector_socket: PathBuf::from(get("OUTER_NOITE_EDGE_CONNECTOR_SOCKET")),
            expected_bind: get("OUTER_NOITE_EDGE_EXPECT_BIND"),
            trusted_uid: get("OUTER_NOITE_EDGE_EXPECT_UID")
                .parse()
                .expect("canary authority uid"),
            trusted_gid: get("OUTER_NOITE_EDGE_EXPECT_GID")
                .parse()
                .expect("canary authority gid"),
            bootstrap: false,
        }
    }
}

async fn setup(env: FixtureEnv, ingress_config: EdgeIngressConfig) -> Fixture {
    // The authority owns a private subdirectory inside the read-only mount,
    // so the same fixture works whether this process is the invoking uid
    // (direct TCP lane) or root (the real Unix connector lane). Noite accepts
    // either root or the configured owner for this parent.
    ensure_private_dir(
        env.socket
            .parent()
            .expect("the fixture authority socket has a parent"),
    );

    // The real proof against the real Noite image: the live `/ready` body
    // must attest the external owner match for this exact bind/uid/netns.
    // The connector lane uses a socket-backed config, which re-verifies the
    // connector and its root-authority peer uid on every probe instead of
    // dialling the edge as this process.
    let ingress = EdgeIngress::new(ingress_config.clone());
    let proof = ingress
        .probe()
        .await
        .expect("Noite /ready must attest the external ingress");
    // Keep the proof fresh for the whole run: the edge decision denies once
    // it is older than the production 15 s bound.
    let ingress_task = ingress.spawn();
    assert_eq!(proof.bind(), env.expected_bind);
    assert_eq!(proof.trusted_uid(), env.trusted_uid);
    assert!(ingress.is_ready().is_ok());
    // The direct lane is the trusted non-root uid itself, so a wrong-bind
    // config is a genuine bind mismatch. The root connector lane's wrong
    // bind would be refused earlier by the root-authority gate; its
    // socket-backed probe already re-verifies the connector on every dial.
    if ingress_config.socket.is_none() {
        let wrong_bind = EdgeIngress::new(EdgeIngressConfig {
            expected_bind: "127.0.0.1:1".to_string(),
            ..ingress_config.clone()
        });
        assert!(
            wrong_bind.probe().await.is_err(),
            "a proof for another bind must be refused"
        );
        assert!(wrong_bind.is_ready().is_err());
    }
    let db = tempfile::tempdir().expect("tempdir");
    let pool = outer::db::open(&db.path().join("outer.sqlite"))
        .await
        .expect("open Outer db");
    // The policy slice's durable tables (same shape as its migration). The
    // edge denies on absence; the seeded lanes provision a ready row below.
    // The bootstrap-only app lane creates its own product row instead.
    for sql in [
        "CREATE TABLE IF NOT EXISTS app_hosted_policy (app_id TEXT PRIMARY KEY, generation INTEGER NOT NULL DEFAULT 1, ready_generation INTEGER NOT NULL DEFAULT 1, demote_domains INTEGER NOT NULL DEFAULT 0, last_attempt_at INTEGER, last_error TEXT, updated_at INTEGER NOT NULL DEFAULT 0)",
        "CREATE TABLE IF NOT EXISTS app_hosted_domain (app_id TEXT NOT NULL, hostname TEXT NOT NULL, generation INTEGER NOT NULL, PRIMARY KEY (app_id, hostname))",
    ] {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    if !env.bootstrap {
        sqlx::query(
            "INSERT INTO user (id, email, plan, lastActiveAt, createdAt, updatedAt) \
             VALUES ('a1', 'edge@example.com', 'pro', 0, 0, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO app (id, slug, owner_id, uid, port, internal_port, visibility, \
             last_activity_at, created_at, last_deploy_sha, platform, noite_project_id) \
             VALUES ('app-edge', ?, 'a1', 200001, 39001, 49001, 'public', 0, 1000, \
             '0123456789abcdef0123456789abcdef01234567', 'noite', ?)",
        )
        .bind(&env.slug)
        .bind(&env.project_id)
        .execute(&pool)
        .await
        .unwrap();
        seed_hosted_policy(&pool).await;
    }
    let handle = edge::spawn(
        &EdgeAuthConfig {
            socket: env.socket.clone(),
            secret: env.secret.clone(),
        },
        pool.clone(),
        env.base_domain.clone(),
        env.base_domain.clone(),
        Some(AccessKey::derive("outer-edge-contract-access")),
        Some(AgeKey::derive("outer-edge-contract-age")),
        Some(ingress.clone()),
        None,
    )
    .await
    .expect("bind the edge decision socket");
    for _ in 0..100 {
        if env.socket.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(env.socket.exists(), "decision socket never appeared");
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .build()
        .unwrap();
    let jev_stand_in = start_jev().await;
    let mut jev_config = JevConfig::new(
        "edge-crawl".to_string(),
        "edge-crawl-token".to_string(),
        "outer".to_string(),
    );
    jev_config.api_base = jev_stand_in.base_url.clone();
    jev_config.timeout = Duration::from_millis(500);
    let jev = JevClient::new(jev_config).expect("crawl classifier client");
    Fixture {
        pool,
        _db: db,
        client,
        edge_http: env.edge_http,
        edge_addr: env.edge_addr,
        host: env.host,
        preview_host: env.preview_host,
        base_domain: env.base_domain,
        slug: env.slug,
        project_id: env.project_id,
        ready_url: env.ready_url,
        noite_api: env.noite_api,
        grant_file: env.grant_file,
        auth_socket: env.socket,
        connector_socket: env.connector_socket,
        expected_bind: env.expected_bind,
        trusted_uid: env.trusted_uid,
        ingress,
        jev,
        _jev: jev_stand_in,
        _socket: handle,
        _ingress: ingress_task,
    }
}

/// Seed the durable policy row when the policy slice's table exists. The
/// fixture must work before and after that slice lands without compiling
/// against it, so the insert is built from the live table shape.
async fn seed_hosted_policy(pool: &SqlitePool) {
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
    let mut values = vec!["'app-edge'".to_string(), "1".to_string(), "1".to_string()];
    // `authorize_host` denies a policy whose `applied_index` does not match
    // the app's visibility; the seeded app is public, so the applied index
    // must be `index` (not the empty string the generic filler would use).
    let applied = outer::platform::settings::index_policy(outer::apps::Visibility::Public);
    for (name, kind, notnull, default) in columns {
        // `applied_index` is nullable, so the generic filler below skips it;
        // it is still the pending predicate `authorize_host` reads.
        if name == "applied_index" {
            names.push(name);
            values.push(format!("'{applied}'"));
            continue;
        }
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
        .execute(pool)
        .await
        .expect("seed app_hosted_policy");
}

impl Fixture {
    async fn set_gate(&self, mode: &str, secret: Option<&str>, adults: bool) {
        let hash = match secret {
            Some(secret) => Some(outer::access::hash_secret(secret).await.unwrap()),
            None => None,
        };
        sqlx::query(
            "UPDATE app SET access_mode = ?, access_hash = ?, access_version = 1, adults_only = ? \
             WHERE id = 'app-edge'",
        )
        .bind(mode)
        .bind(hash)
        .bind(i64::from(adults))
        .execute(&self.pool)
        .await
        .unwrap();
    }

    async fn set_state(&self, state: &str) {
        sqlx::query("UPDATE app SET desired_state = ? WHERE id = 'app-edge'")
            .bind(state)
            .execute(&self.pool)
            .await
            .unwrap();
    }

    async fn request(
        &self,
        method: reqwest::Method,
        host: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<Vec<u8>>,
    ) -> (reqwest::StatusCode, reqwest::header::HeaderMap, Vec<u8>) {
        let mut req = self
            .client
            .request(method, format!("{}{}", self.edge_http, path))
            .header("host", host);
        for (name, value) in headers {
            req = req.header(*name, *value);
        }
        if let Some(body) = body {
            req = req.body(body);
        }
        let res = req.send().await.expect("edge request");
        let status = res.status();
        let headers = res.headers().clone();
        let body = match res.bytes().await {
            Ok(body) => body.to_vec(),
            Err(err) => panic!(
                "edge body for {path} failed: {err}; status={status}, \
                 content-type={:?}, content-length={:?}",
                bounded_header(&headers, "content-type"),
                bounded_header(&headers, "content-length"),
            ),
        };
        (status, headers, body)
    }

    async fn get(
        &self,
        host: &str,
        path: &str,
    ) -> (reqwest::StatusCode, reqwest::header::HeaderMap, Vec<u8>) {
        self.request(reqwest::Method::GET, host, path, &[], None)
            .await
    }

    async fn app(&self, id: &str) -> outer::apps::App {
        outer::apps::get_by_id(&self.pool, id)
            .await
            .expect("read app row")
            .expect("app row exists")
    }

    async fn set_moderation(&self, state: &str) {
        sqlx::query("UPDATE app SET moderation_state = ? WHERE id = 'app-edge'")
            .bind(state)
            .execute(&self.pool)
            .await
            .unwrap();
    }

    async fn moderation_state(&self, id: &str) -> String {
        sqlx::query_scalar("SELECT moderation_state FROM app WHERE id = ?1")
            .bind(id)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    /// `(verdict, findings, scores)` for the app's crawl check rows, oldest
    /// first. The crawl owns these rows; the surrounding edge decisions do
    /// not write any.
    async fn crawl_rows(&self, id: &str) -> Vec<(String, Option<String>, Option<String>)> {
        sqlx::query_as(
            "SELECT verdict, findings, scores FROM moderation_check \
             WHERE app_id = ?1 AND stage = 'crawl' ORDER BY created_at ASC, rowid ASC",
        )
        .bind(id)
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }

    /// `(verdict, findings)` for the app's report check rows, oldest first.
    /// A report queues here (stage `report`, verdict `flag`) for the admin;
    /// the crawl rows above stay the crawl's alone.
    async fn report_rows(&self, id: &str) -> Vec<(String, Option<String>)> {
        sqlx::query_as(
            "SELECT verdict, findings FROM moderation_check \
             WHERE app_id = ?1 AND stage = 'report' ORDER BY created_at ASC, rowid ASC",
        )
        .bind(id)
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }

    /// Requests that reached the tenant worker (its D1 hit counter), so a
    /// product-owned edge path can prove it never touched the fleet. The
    /// counter read itself is excluded by the fixture.
    async fn tenant_hits(&self) -> i64 {
        let host = self.host.clone();
        let (status, _, body) = self.get(&host, "/__hits").await;
        assert_eq!(status, reqwest::StatusCode::OK, "{}", body_text(&body));
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        value["n"].as_i64().expect("fixture hit counter")
    }

    async fn last_crawl_at(&self, id: &str) -> Option<i64> {
        sqlx::query_scalar("SELECT last_crawl_at FROM app WHERE id = ?1")
            .bind(id)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    /// The production hosted crawl wiring: the same live `Arc<EdgeIngress>`
    /// the edge decision server was started with, the fixture's loopback
    /// edge origin and the app's public domain.
    fn hosted(&self) -> HostedCrawl {
        HostedCrawl {
            edge_client: EdgeHttpClient::new(&self.edge_http).ok(),
            apps_domain: self.base_domain.clone(),
            edge_ready: Some(self.ingress.clone()),
        }
    }

    /// Run the production public crawl path (`fetch_for` selection plus
    /// `crawl_app_at`) for one hosted app.
    async fn crawl_hosted(
        &self,
        app: &outer::apps::App,
        now: i64,
    ) -> (crawl::CrawlResult, crawl::CrawlEffects) {
        assert_eq!(
            app.platform,
            outer::platform::PlatformKind::Noite,
            "hosted crawl fixture app must be a hosted row"
        );
        let hosted = self.hosted();
        let cfg = CrawlConfig {
            hosted: true,
            ..CrawlConfig::default()
        };
        let (fetch, root) = crawl::fetch_for(app, Some(&hosted), cfg.page_timeout)
            .expect("a proven ingress must select the hosted fetcher");
        assert_eq!(
            root,
            format!("https://{}.{}/", app.slug, self.base_domain),
            "the crawl root is the app's public host"
        );
        crawl::crawl_app_at(&self.pool, app, &fetch, Some(&self.jev), &cfg, now, &root)
            .await
            .expect("hosted crawl")
    }

    /// A non-app route (gate, state page, refusal or unknown host) must be a
    /// definite no-evidence answer: `Error`, no fetched pages, no check row,
    /// no watermark move and no moderation transition.
    async fn assert_no_crawl_evidence(&self, id: &str, now: i64, expected_state: &str) {
        let rows_before = self.crawl_rows(id).await.len();
        let at_before = self.last_crawl_at(id).await;
        let app = self.app(id).await;
        let (result, effects) = self.crawl_hosted(&app, now).await;
        assert_eq!(
            result.verdict,
            crawl::CrawlVerdict::Error,
            "{id} answered with non-app content; a crawl must not read it as clean"
        );
        assert_eq!(result.pages_crawled, 0);
        assert!(result.findings.is_empty());
        assert!(!result.skipped_unchanged);
        assert!(effects.email_to.is_none(), "no evidence, no owner mail");
        assert!(!effects.stop_fleet);
        assert!(!effects.purge_host);
        assert_eq!(
            self.crawl_rows(id).await.len(),
            rows_before,
            "{id} must not gain a crawl check row from non-app content"
        );
        assert_eq!(
            self.last_crawl_at(id).await,
            at_before,
            "{id}'s crawl watermark must not advance on non-app content"
        );
        assert_eq!(
            self.moderation_state(id).await,
            expected_state,
            "{id} must not lift or change moderation state from non-app content"
        );
    }

    /// PUT one Noite project state through the real API with the fixture's
    /// service grant (`instance:state`). Returns once accepted.
    async fn noite_set_state(&self, state: &str) {
        // A fresh key per call: a repeated state value (held -> active ->
        // held) must re-apply, never replay an earlier idempotent answer.
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let bearer = std::fs::read_to_string(&self.grant_file).expect("grant file");
        let res = self
            .client
            .put(format!(
                "{}/v2/projects/{}/state",
                self.noite_api.trim_end_matches('/'),
                self.project_id
            ))
            .bearer_auth(bearer.trim())
            .header("idempotency-key", format!("outer-edge-state-{state}-{seq}"))
            .json(&serde_json::json!({ "state": state }))
            .send()
            .await
            .expect("noite state write");
        let status = res.status();
        // The state view carries no credential, but keep the diagnostic
        // bounded: this helper never prints the grant or the full body.
        let body: String = res
            .text()
            .await
            .unwrap_or_default()
            .chars()
            .take(256)
            .collect();
        assert!(
            status.is_success(),
            "noite state {state} was refused: {status} {body}"
        );
    }

    /// Poll the public host until the edge serves `want`, so a state change
    /// is observed on the wire rather than assumed from the API reply.
    async fn wait_edge_status(&self, host: &str, want: reqwest::StatusCode) -> String {
        let mut last = String::new();
        for _ in 0..120 {
            let (status, _, body) = self.get(host, "/").await;
            if status == want {
                return body_text(&body);
            }
            last = format!("{status} {}", body_text(&body));
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        panic!("host {host} never answered {want}; last {last}");
    }

    async fn read_grant(&self, label: &str) -> String {
        let service = std::fs::read_to_string(&self.grant_file).expect("grant file");
        let api = self.noite_api.trim_end_matches('/');
        let res = self
            .client
            .post(format!("{api}/v2/grants"))
            .bearer_auth(service.trim())
            .json(&serde_json::json!({
                "projectId": self.project_id,
                "scopes": ["project:read"],
                "ttlSecs": 900,
                "label": label,
            }))
            .send()
            .await
            .expect("project read grant mint");
        assert!(res.status().is_success(), "grant mint: {}", res.status());
        let body: serde_json::Value = res.json().await.expect("grant body");
        body["bearer"]
            .as_str()
            .expect("project read grant")
            .to_owned()
    }

    async fn browser_issues(&self) -> Vec<serde_json::Value> {
        let grant = self.read_grant("ci:edge-errors").await;
        let mut result: serde_json::Value = self
            .client
            .get(format!(
                "{}/v2/projects/{}/errors?source=browser",
                self.noite_api.trim_end_matches('/'),
                self.project_id
            ))
            .bearer_auth(grant)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        serde_json::from_value(result["issues"].take()).expect("browser issues")
    }

    async fn telemetry_switch(&self, on: bool) {
        let service = std::fs::read_to_string(&self.grant_file).expect("grant file");
        let settings: serde_json::Value = self
            .client
            .patch(format!(
                "{}/v2/projects/{}/settings",
                self.noite_api.trim_end_matches('/'),
                self.project_id
            ))
            .bearer_auth(service.trim())
            .header("idempotency-key", format!("outer-edge-telemetry-{on}"))
            .json(&serde_json::json!({"browserTelemetry": on}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(settings["browserTelemetry"], on);
    }

    async fn browser_error(&self, cookie: &str, origin: &str, want: reqwest::StatusCode) {
        let (status, headers, body) = self
            .request(
                reqwest::Method::POST,
                &self.host,
                "/_outer/b",
                &[
                    ("origin", origin),
                    ("cookie", cookie),
                    ("user-agent", "Mozilla/5.0 Firefox/137.0"),
                    ("content-type", "text/plain;charset=UTF-8"),
                ],
                Some(
                    br#"{"type":"error","message":"Wire browser failure","path":"/about"}"#
                        .to_vec(),
                ),
            )
            .await;
        assert_eq!(status, want, "{}", body_text(&body));
        assert!(!headers.contains_key("location") && !headers.contains_key("set-cookie"));
    }

    /// Mint one real one-time Noite look token, exactly as `look_at_app` does.
    async fn mint_look_token(&self, ttl_secs: Option<u64>) -> String {
        let api = self.noite_api.trim_end_matches('/');
        let bearer = self.read_grant("ci:edge-look").await;
        let mut mint = serde_json::json!({});
        if let Some(ttl) = ttl_secs {
            mint["ttlSecs"] = serde_json::json!(ttl);
        }
        let res = self
            .client
            .post(format!("{api}/v2/projects/{}/look-tokens", self.project_id))
            .bearer_auth(bearer)
            .json(&mint)
            .send()
            .await
            .expect("look token mint");
        let status = res.status();
        let body: serde_json::Value = res.json().await.expect("look token body");
        assert!(
            status.is_success(),
            "look token mint refused: {status} {}",
            body["error"].as_str().unwrap_or("error body")
        );
        body["token"]
            .as_str()
            .expect("look token mint returns the raw token")
            .to_string()
    }
}

/// A consumed look token rendered real fleet HTML: the fixture content is
/// present, the injected recorder snippet and its `#__outer_look` data
/// element are present, and Outer's own capture parser parses the element.
fn assert_look_rendered(status: reqwest::StatusCode, body: &[u8]) {
    assert_eq!(status, reqwest::StatusCode::OK, "{}", body_text(body));
    let html = body_text(body);
    assert!(html.contains("outer data fixture"), "fleet content: {html}");
    assert!(
        html.contains("__outerLook"),
        "recorder snippet present: {html}"
    );
    let capture =
        outer::browser::parse_look_capture(&html).expect("the recorder data element must parse");
    assert!(
        capture.console.is_empty() && capture.failed.is_empty(),
        "the wire capture starts empty (the browser fills it): {capture:?}"
    );
}

/// A refused look presentation served no fleet content and injected no
/// recorder: neither the fixture page nor any recorder marker may appear.
fn assert_look_denied(body: &[u8]) {
    let html = body_text(body);
    assert!(
        !html.contains("outer data fixture"),
        "denied look must not serve fleet content: {html}"
    );
    assert!(
        !html.contains("__outer_look") && !html.contains("__outerLook"),
        "denied look must not inject the recorder: {html}"
    );
}

fn set_cookie(headers: &reqwest::header::HeaderMap, name: &str) -> Option<String> {
    headers.get_all("set-cookie").iter().find_map(|value| {
        let text = value.to_str().ok()?;
        let head = text.split(';').next()?;
        let (got, value) = head.split_once('=')?;
        (got == name).then(|| format!("{got}={value}"))
    })
}

fn body_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// One response header value for diagnostics, bounded. The request helper
/// deliberately never prints the full header map: unlock responses carry
/// fixture cookies and auth material.
fn bounded_header(headers: &reqwest::header::HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.chars().take(120).collect())
}

/// The instance's projects from Noite's own `/v2/projects`, through the
/// fixture service grant. The bootstrap-only app lane uses this to prove it
/// starts and ends with no projects besides the one product row it creates.
async fn noite_projects(f: &Fixture) -> Vec<serde_json::Value> {
    let bearer = std::fs::read_to_string(&f.grant_file).expect("fixture grant file");
    let res = f
        .client
        .get(format!("{}/v2/projects", f.noite_api.trim_end_matches('/')))
        .bearer_auth(bearer.trim())
        .send()
        .await
        .expect("list hosted projects");
    let status = res.status();
    let body: serde_json::Value = res.json().await.expect("hosted project list JSON");
    assert!(
        status.is_success(),
        "listing hosted projects failed: {status} {body}"
    );
    body.get("projects")
        .and_then(|projects| projects.as_array())
        .cloned()
        .unwrap_or_default()
}

/// The real unprivileged connector process: the `outer edge-connector` CLI
/// binary under test, running as the non-root trusted uid the fixture and
/// Noite's nft allowlist name.
struct ConnectorChild {
    child: tokio::process::Child,
    socket: PathBuf,
}

impl ConnectorChild {
    async fn start(env: &FixtureEnv) -> Self {
        assert_ne!(env.trusted_uid, 0, "the connector uid must be non-root");
        let bin = Path::new(env!("CARGO_BIN_EXE_outer"));
        assert!(
            bin.is_file(),
            "the built connector binary {} is missing",
            bin.display()
        );
        let mut child = tokio::process::Command::new(bin)
            .arg("edge-connector")
            // The CLI reads only its three edge settings. Clearing the rest
            // keeps the child from inheriting a fixture or a test bypass.
            .env_clear()
            .env("OUTER_NOITE_EDGE", &env.edge_http)
            .env("OUTER_NOITE_EDGE_SOCKET", &env.connector_socket)
            .env("OUTER_NOITE_EDGE_TRUSTED_UID", env.trusted_uid.to_string())
            .uid(env.trusted_uid)
            .gid(env.trusted_gid)
            .stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn the real edge-connector CLI as the trusted uid");
        let pid = child.id().expect("connector pid");
        // The CLI's own refusal is not the proof: read the kernel's view and
        // require every uid field to be the one non-root trusted uid.
        let status = std::fs::read_to_string(format!("/proc/{pid}/status"))
            .expect("read the connector process status");
        let uids = status
            .lines()
            .find_map(|line| line.strip_prefix("Uid:"))
            .expect("connector Uid line");
        for uid in uids.split_whitespace() {
            assert_eq!(
                uid,
                env.trusted_uid.to_string(),
                "the connector process runs as {uids}, not uid {}",
                env.trusted_uid
            );
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while !env.connector_socket.exists() {
            if let Some(status) = child.try_wait().expect("poll the connector") {
                panic!("edge-connector exited before binding: {status}");
            }
            assert!(
                Instant::now() < deadline,
                "edge-connector never bound {}",
                env.connector_socket.display()
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        Self {
            child,
            socket: env.connector_socket.clone(),
        }
    }

    /// The connector owns a 0700 parent, a 0600 socket and a 0600 startup
    /// lock, all as its own non-root uid. Outer's `EdgeSocket` re-verifies
    /// the same shape on every dial.
    fn assert_private_acl(&self, uid: u32) {
        let parent = self.socket.parent().expect("connector socket parent");
        let dir = std::fs::symlink_metadata(parent).expect("connector parent");
        assert_eq!(dir.uid(), uid, "connector parent owner");
        assert_eq!(dir.mode() & 0o777, 0o700, "connector parent mode");
        let sock = std::fs::symlink_metadata(&self.socket).expect("connector socket");
        assert!(sock.file_type().is_socket(), "connector path is a socket");
        assert_eq!(sock.uid(), uid, "connector socket owner");
        assert_eq!(sock.mode() & 0o777, 0o600, "connector socket mode");
        let mut lock = self.socket.clone().into_os_string();
        lock.push(".lock");
        let lock = PathBuf::from(lock);
        let meta = std::fs::symlink_metadata(&lock).expect("connector startup lock");
        assert_eq!(meta.uid(), uid, "connector lock owner");
        assert_eq!(meta.mode() & 0o777, 0o600, "connector lock mode");
    }

    /// SIGINT is the CLI's documented graceful stop: the listener future is
    /// dropped, `SocketGuard` removes only the inode it bound, and the child
    /// is reaped. A leftover socket or process fails the contract.
    async fn shutdown(mut self) {
        let pid = self.child.id().expect("connector pid") as i32;
        // SAFETY: SIGINT to our own just-spawned child.
        let rc = unsafe { libc::kill(pid, libc::SIGINT) };
        assert_eq!(
            rc,
            0,
            "signal the connector: {}",
            std::io::Error::last_os_error()
        );
        let status = tokio::time::timeout(Duration::from_secs(10), self.child.wait())
            .await
            .expect("edge-connector did not exit on SIGINT")
            .expect("reap edge-connector");
        assert!(status.success(), "edge-connector exited {status}");
        assert!(
            !self.socket.exists(),
            "graceful shutdown must remove the connector socket"
        );
    }
}

async fn edge_get(
    client: &EdgeHttpClient,
    host: &str,
    path: &str,
) -> (hyper::StatusCode, hyper::HeaderMap, Vec<u8>) {
    let request = hyper::Request::builder()
        .method(hyper::Method::GET)
        .uri(format!("{}{}", client.base(), path))
        .header("host", host)
        .body(Body::empty())
        .expect("build the edge request");
    let response = client
        .request(request)
        .await
        .expect("real Unix connector transport");
    let status = response.status();
    let headers = response.headers().clone();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("edge response body")
        .to_bytes()
        .to_vec();
    (status, headers, body)
}

/// The hosted-canary serve proof against the production pin
/// (`deploy/noite.compose.yaml`, 23a9dad): that pin fails closed until a
/// real Outer authority answers its signed edge-auth hook, so this probe
/// boots the real decision server (`setup` + `edge::spawn`, with the
/// /ready owner-match proof) on the scratch socket for the canary's
/// actual project/slug, then uses the real non-root connector:
///   - GET / serves the deployed fixture through the signed hook;
///   - GET /.outer/report renders the signed report path (never tenant
///     content);
///   - a PIN gate renders the signed challenge path, then the open gate
///     serves again.
/// The authority lives only inside this test process — no background
/// server, no fake authority, no bypass — and the ephemeral DB is
/// dropped with the fixture. Success prints the marker the canary
/// script requires verbatim; any absence (no env file, no /ready
/// proof, no socket, a non-200) panics before the marker.
#[tokio::test]
#[ignore = "needs the hosted canary stack; compiled unprivileged, run as root by e2e/noite-hosted-canary.sh"]
async fn hosted_canary_edge_auth_serve() {
    assert_eq!(
        euid(),
        0,
        "the authority must be root to authenticate to the non-root connector"
    );
    let env = FixtureEnv::load_canary();
    let connector = ConnectorChild::start(&env).await;
    connector.assert_private_acl(env.trusted_uid);
    let socket = EdgeSocket {
        path: env.connector_socket.clone(),
        peer_uid: env.trusted_uid,
        expected: env.edge_addr,
    };
    let ingress = env.connector_ingress(socket.clone());
    let client = EdgeHttpClient::with_socket(&env.edge_http, socket).expect("edge client");
    let f = setup(env, ingress).await;

    // Serve: a parked fleet wakes on edge traffic, so bound the wait
    // (30 tries x 2 s mirrors the old shell gate) and require both the
    // status and the complete fixture body.
    let mut served = false;
    for _ in 0..30 {
        let (status, _, body) = edge_get(&client, &f.host, "/").await;
        if status == 200 && body_text(&body).contains("outer data fixture") {
            served = true;
            break;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    assert!(
        served,
        "the deployed app did not serve through the signed loopback edge"
    );

    // Report path: the paired signed route answers Outer's own form and
    // never tenant content.
    let (status, headers, body) = edge_get(&client, &f.host, "/.outer/report").await;
    assert_eq!(status, 200);
    assert_eq!(headers["cache-control"], "no-store");
    assert!(body_text(&body).contains("Report this app"));
    assert!(!body_text(&body).contains("outer data fixture"));

    // Challenge path: a PIN gate renders Outer's challenge, never the
    // tenant body. Restore the open gate afterwards in the ephemeral DB.
    f.set_gate("pin", Some(PIN), false).await;
    let (status, _, bytes) = edge_get(&client, &f.host, "/").await;
    let body = body_text(&bytes);
    assert_eq!(status, 401, "PIN-gated edge request: {body}");
    assert!(body.contains("This app is private"), "{body}");
    assert!(
        body.contains("action=\"/.outer/access\""),
        "challenge form missing from: {body}"
    );
    assert!(!body.contains("outer data fixture"), "{body}");
    f.set_gate("open", None, false).await;
    let (status, _, body) = edge_get(&client, &f.host, "/").await;
    assert_eq!(status, 200, "open gate after challenge");
    assert!(body_text(&body).contains("outer data fixture"));
    drop(client);
    connector.shutdown().await;

    println!(
        "NOITE_HOSTED_CANARY_EDGE_AUTH_OK host={} project={}",
        f.host, f.project_id
    );
}

/// The real transport lane: root Outer -> verified Unix connector -> the
/// unprivileged `outer edge-connector` CLI -> Noite's nft-gated loopback edge
/// -> the real Outer edge-auth decision socket. The direct TCP lane above is
/// kept as its own coverage; this test replaces nothing there.
#[tokio::test]
#[ignore = "needs the real-wire Noite edge fixture and runs as root for the connector peer uid"]
async fn real_wire_unix_connector_transport() {
    let required = std::env::var("OUTER_NOITE_EDGE_CONNECTOR_REQUIRED")
        .ok()
        .as_deref()
        == Some("1");
    if required {
        assert_eq!(
            std::env::var("OUTER_NOITE_EDGE_FIXTURE").ok().as_deref(),
            Some("1"),
            "OUTER_NOITE_EDGE_CONNECTOR_REQUIRED=1 but the edge fixture env is not loaded"
        );
    }
    if euid() != 0 {
        assert!(
            !required,
            "the Unix connector lane must run as root: the connector admits only peer uid 0"
        );
        eprintln!(
            "skipping real_wire_unix_connector_transport: root is required for the connector peer uid"
        );
        return;
    }
    let Some(env) = FixtureEnv::load() else {
        return;
    };
    let auth_dir = env
        .socket
        .parent()
        .expect("the fixture authority socket has a parent");
    let state_dir = auth_dir
        .parent()
        .expect("the authority directory sits inside the fixture state");
    assert!(
        state_dir.join("fixture.env").is_file(),
        "refusing to reset {}: {} is not the fixture state directory",
        auth_dir.display(),
        state_dir.display()
    );
    reset_authority_dir(auth_dir);
    assert_ne!(env.trusted_uid, 0, "the nft-gated trusted uid is non-root");

    // The CLI that carries this lane must exist before the authority probe:
    // the socket-backed EdgeIngress re-dials it on every probe.
    let connector = ConnectorChild::start(&env).await;
    connector.assert_private_acl(env.trusted_uid);
    let edge_socket = EdgeSocket {
        path: env.connector_socket.clone(),
        peer_uid: env.trusted_uid,
        expected: env.edge_addr,
    };
    let ingress_config = env.connector_ingress(edge_socket.clone());
    let f = setup(env, ingress_config).await;
    println!(
        "unix connector: pid {} as uid {} -> {}, socket {}",
        connector.child.id().unwrap(),
        f.trusted_uid,
        f.edge_http,
        f.connector_socket.display()
    );

    // The nft allowlist is real: root (the authority) cannot dial the edge
    // directly, so a TCP fallback could not produce an allowed response.
    match tokio::time::timeout(
        Duration::from_secs(3),
        tokio::net::TcpStream::connect(f.edge_addr),
    )
    .await
    {
        Ok(Ok(_)) => panic!(
            "the nft allowlist admitted a root TCP connection to {}",
            f.edge_addr
        ),
        Ok(Err(_)) => {}
        Err(_) => panic!(
            "a root direct dial to {} hung instead of being rejected",
            f.edge_addr
        ),
    }

    // Fail closed on a configured peer uid that does not own the socket.
    let wrong_uid = if f.trusted_uid == u32::MAX {
        f.trusted_uid - 1
    } else {
        f.trusted_uid + 1
    };
    assert!(
        EdgeSocket {
            peer_uid: wrong_uid,
            ..edge_socket.clone()
        }
        .connect()
        .await
        .is_err(),
        "EdgeSocket must refuse a connector socket owned by another uid"
    );
    let client = EdgeHttpClient::with_socket(&f.edge_http, edge_socket.clone())
        .expect("build the verified Unix edge client");

    // Positive normal HTTP through every real hop, including the actual
    // decision callback resolving the fixture's exact Noite project id.
    let (status, headers, body) = edge_get(&client, &f.host, "/").await;
    assert_eq!(
        status,
        hyper::StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&body)
    );
    assert!(
        String::from_utf8_lossy(&body).contains("outer data fixture"),
        "the deployed project's real content must arrive through the connector"
    );
    assert_eq!(
        headers.get("cache-control").and_then(|v| v.to_str().ok()),
        Some("private, no-store"),
        "hook-authorized responses stay private through the connector"
    );

    // The allow above is tied to the exact project id, not to the host or a
    // cached answer: pointing the only row at another id makes the real
    // decision server refuse; restoring it serves the same content again.
    let original: Option<String> =
        sqlx::query_scalar("SELECT noite_project_id FROM app WHERE id = 'app-edge'")
            .fetch_one(&f.pool)
            .await
            .expect("read the fixture project id");
    assert_eq!(original.as_deref(), Some(f.project_id.as_str()));
    sqlx::query("UPDATE app SET noite_project_id = ? WHERE id = 'app-edge'")
        .bind(format!("{}-not-the-fixture", f.project_id))
        .execute(&f.pool)
        .await
        .expect("temporarily repoint the app project id");
    let (status, _, body) = edge_get(&client, &f.host, "/").await;
    assert_eq!(
        status,
        hyper::StatusCode::FORBIDDEN,
        "the decision server must refuse a request for an unknown project: {}",
        String::from_utf8_lossy(&body)
    );
    assert!(
        String::from_utf8_lossy(&body).contains("This app is unavailable."),
        "the refusal is the edge decision server's own answer, not app content: {}",
        String::from_utf8_lossy(&body)
    );
    sqlx::query("UPDATE app SET noite_project_id = ? WHERE id = 'app-edge'")
        .bind(&f.project_id)
        .execute(&f.pool)
        .await
        .expect("restore the fixture project id");
    let (status, _, body) = edge_get(&client, &f.host, "/").await;
    assert_eq!(
        status,
        hyper::StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&body)
    );
    assert!(String::from_utf8_lossy(&body).contains("outer data fixture"));

    // The existing fixture's WebSocket endpoint through the same verified
    // connector socket, after the fixed bind handshake.
    let mut ws = edge_socket
        .bind()
        .await
        .expect("bind the verified connector socket for the upgrade");
    assert!(
        websocket_echo_on(&mut ws, &f.host, "/ws").await,
        "WebSocket upgrade/echo through the connector failed"
    );

    drop(client);
    connector.shutdown().await;
    println!(
        "unix connector contract: uid {}, project {}, HTTP+exact-project+WS, ACL and teardown OK",
        f.trusted_uid, f.project_id
    );
}

/// The hosted app path on real hosted Noite, from the product side:
///
/// - one disposable Outer dogfood account creates one app row through the
///   product service (`apps::create`) and provisions its hosted project
///   through the same `provision_dogfood_project` the MCP `create_app` path
///   uses;
/// - the real data-fixture Worker is shipped through
///   `seed_hosted_project` + `ensure_production_deploy`, the product's
///   promote/join contract, and must reach a terminal success on Noite;
/// - a real HTTP `GET /d1` served by the product app proxy (`proxy::handle`)
///   over the verified Unix connector, Noite's nft-gated loopback edge and
///   the real edge-auth decision socket must return that app's own D1
///   response, read inside the deployed Worker.
///
/// Root is required because the same connector proof as
/// `real_wire_unix_connector_transport` applies: the connector admits only
/// root and drops to the non-root trusted uid.
#[tokio::test]
#[ignore = "needs the real-wire Noite edge fixture and runs as root for the connector peer uid"]
async fn real_wire_app_delivery() {
    let required = std::env::var("OUTER_NOITE_EDGE_APP_REQUIRED")
        .ok()
        .as_deref()
        == Some("1");
    if required {
        assert_eq!(
            std::env::var("OUTER_NOITE_EDGE_FIXTURE").ok().as_deref(),
            Some("1"),
            "OUTER_NOITE_EDGE_APP_REQUIRED=1 but the edge fixture env is not loaded"
        );
    }
    if euid() != 0 {
        assert!(
            !required,
            "the hosted app path must run as root: the connector admits only peer uid 0"
        );
        eprintln!("skipping real_wire_app_delivery: root is required for the connector peer uid");
        return;
    }
    let Some(env) = FixtureEnv::load() else {
        return;
    };
    assert!(
        env.bootstrap,
        "real_wire_app_delivery requires e2e/noite-edge-fixture.sh up --bootstrap-only"
    );
    let auth_dir = env
        .socket
        .parent()
        .expect("the fixture authority socket has a parent");
    let state_dir = auth_dir
        .parent()
        .expect("the authority directory sits inside the fixture state");
    assert!(
        state_dir.join("fixture.env").is_file(),
        "refusing to reset {}: {} is not the fixture state directory",
        auth_dir.display(),
        state_dir.display()
    );
    reset_authority_dir(auth_dir);
    assert_ne!(env.trusted_uid, 0, "the nft-gated trusted uid is non-root");

    let connector = ConnectorChild::start(&env).await;
    connector.assert_private_acl(env.trusted_uid);
    let edge_socket = EdgeSocket {
        path: env.connector_socket.clone(),
        peer_uid: env.trusted_uid,
        expected: env.edge_addr,
    };
    let ingress_config = env.connector_ingress(edge_socket.clone());
    let f = setup(env, ingress_config).await;

    // Bootstrap-only must not seed any project: the app this test creates is
    // the instance's one app, so the raw service list starts empty.
    let initial = noite_projects(&f).await;
    assert!(
        initial.is_empty(),
        "the bootstrap-only fixture must start with no projects: {initial:?}"
    );

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock after the epoch")
        .as_millis();
    let slug = format!("outer-app-{stamp}");
    let email = format!("dogfood-app-{stamp}@outer.test");
    let owner = apps::ensure_account(&f.pool, &email)
        .await
        .expect("create the disposable dogfood account");
    sqlx::query("UPDATE user SET plan = 'pro' WHERE id = ?1")
        .bind(&owner)
        .execute(&f.pool)
        .await
        .expect("put the dogfood account on Pro");
    let mut app = apps::create(
        &f.pool,
        &owner,
        &slug,
        Some("Hosted app path"),
        &Allocation {
            uid_range: (210000, 210020),
            port_range: (18000, 18020),
        },
        outer::limits::app_limit("pro"),
    )
    .await
    .expect("create the dogfood app row");
    assert_eq!(app.platform, outer::platform::PlatformKind::Native);

    let noite = NoitePlatform::new(&NoiteConfig {
        api_base: f.noite_api.clone(),
        grant_file: f.grant_file.clone(),
        dogfood_accounts: vec![owner.clone()],
        object_endpoint: None,
        cname_target: None,
        edge_base: Some(f.edge_http.clone()),
        edge_trusted_uid: Some(f.trusted_uid),
        edge_socket: Some(f.connector_socket.clone()),
    })
    .expect("the fixture grant must build the product Noite client");
    assert!(
        platform::dogfood_client(Some(&noite), &owner).is_some(),
        "the disposable account must be selected by the product dogfood gate"
    );

    platform::provision_dogfood_project(&f.pool, &noite, &owner, &mut app)
        .await
        .expect("provision the hosted project through the product contract");
    assert_eq!(app.platform, outer::platform::PlatformKind::Noite);
    let project = ProjectRef {
        app_id: app.id.clone(),
        slug: app.slug.clone(),
        noite_project_id: app.noite_project_id.clone(),
    };
    assert!(
        project.noite_project_id.is_some(),
        "the product provision must record the hosted project id"
    );
    let hosted_id = project
        .noite_project_id
        .as_deref()
        .expect("hosted project id")
        .to_string();
    let projects = noite_projects(&f).await;
    let created = projects
        .iter()
        .find(|row| row["id"].as_str() == Some(hosted_id.as_str()))
        .unwrap_or_else(|| {
            panic!("the product project {hosted_id} must be listed by Noite: {projects:?}")
        });
    assert_eq!(
        created["slug"].as_str(),
        Some(project.slug.as_str()),
        "the hosted project must carry the product app slug"
    );
    assert_eq!(
        created["labels"]["outer.owner"].as_str(),
        Some(owner.as_str()),
        "the hosted project must carry the dogfood owner label"
    );
    assert_eq!(
        created["labels"]["outer.app"].as_str(),
        Some(app.id.as_str()),
        "the hosted project must carry the product app id label"
    );
    let host = format!(
        "{}.{}",
        created["slug"]
            .as_str()
            .expect("the listed project must carry its slug"),
        f.base_domain
    );

    let fixture_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../e2e/noite-data-fixture");
    let sha =
        platform::seed_hosted_project(&noite, &project, &fixture_dir, "seed the hosted app path")
            .await
            .expect("ship the fixture Worker through the product seed contract");
    let mut deploy = noite
        .ensure_production_deploy(&project, &sha, "app-path-deploy", "mcp:create")
        .await
        .expect("join the product production deploy for the seed");
    let deadline = Instant::now() + Duration::from_secs(900);
    while !platform::is_terminal_deploy_status(&deploy.status) {
        assert!(
            Instant::now() < deadline,
            "the hosted deploy of {sha} never settled: {}",
            deploy.status
        );
        tokio::time::sleep(Duration::from_secs(2)).await;
        deploy = noite
            .deployment(&project, &deploy.deploy_id, "mcp:create")
            .await
            .expect("poll the hosted deployment");
    }
    assert_eq!(
        deploy.status, "success",
        "the hosted deploy of {sha} failed: {:?}",
        deploy.error
    );

    let fleets = FleetManager::new(ManagerSettings {
        data_dir: f._db.path().join("fleets"),
        cello_bin: "cello".to_string(),
        storage: FleetStorage {
            endpoint: "http://127.0.0.1:1".to_string(),
            region: "us-east-1".to_string(),
            bucket: "outer-app-path".to_string(),
            credentials: CredentialSource::Static {
                access_key_id: "outer-app-path-access".to_string(),
                secret_access_key: "outer-app-path-secret-outer-app-path-secret".to_string(),
            },
        },
        cgroups: None,
        memory_max_bytes: 0,
        cpu_max: "100000 100000".to_string(),
        sleep_after: Duration::from_secs(1800),
        credential_refresh_after: Duration::from_secs(86400),
        wake_timeout: Duration::from_secs(5),
        secrets_key: SecretsKey::derive("outer-app-path-contract-only"),
        wake_concurrency: 1,
        always_on_max: 0,
        preview_max: 0,
    });
    // The actual product proxy, wired exactly like `serve`: the shared
    // verified connector socket and the live ingress proof from `setup`.
    let state = ProxyState::new(
        f.pool.clone(),
        fleets,
        f.base_domain.clone(),
        false,
        MetricsAgg::new(),
    )
    .with_noite_edge(Some(f.edge_http.clone()))
    .with_edge_socket(Some(edge_socket))
    .with_edge_ready(Some(f.ingress.clone()))
    .with_edge_policy(true)
    .with_edge_headers_timeout(Duration::from_secs(30));
    // Serve the product proxy handler over a real loopback listener: the
    // request is a genuine HTTP/1 GET with the app host in `Host`, and axum
    // supplies the real peer `ConnectInfo` the proxy's address rules read.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind the app proxy listener");
    let proxy_addr = listener.local_addr().expect("app proxy address");
    let app = axum::Router::new().fallback({
        let state = state.clone();
        move |req: axum::extract::Request| {
            let state = state.clone();
            async move { proxy::handle(state, req).await }
        }
    });
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .expect("serve the app proxy");
    });

    // The route table and the fleet activate asynchronously after the deploy
    // reports terminal; poll the proxy, never assume the first request wins.
    // The client bound sits above the proxy's own 30 s edge-header budget so
    // a slow first wake surfaces as a proxy retry, not a client timeout.
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(120))
        .build()
        .expect("app proxy polling client");
    let deadline = Instant::now() + Duration::from_secs(180);
    let (status, headers, body) = loop {
        let res = client
            .get(format!("http://{proxy_addr}/d1"))
            .header("host", &host)
            .send()
            .await
            .expect("app proxy request");
        let status = res.status();
        let headers = res.headers().clone();
        let body = res.bytes().await.expect("app proxy response body").to_vec();
        if status == reqwest::StatusCode::OK {
            break (status, headers, body);
        }
        let last = format!(
            "{status} {}",
            body_text(&body).chars().take(300).collect::<String>()
        );
        assert!(
            Instant::now() < deadline,
            "the app proxy never served the shipped app: {last}"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    };
    server.abort();
    let _ = server.await;
    let text = body_text(&body);
    assert_eq!(status, reqwest::StatusCode::OK, "{text}");
    assert!(
        text.contains("\"note\":\"seeded-by-migration\""),
        "the shipped Worker's own D1 response must arrive through the proxy: {text}"
    );
    assert_eq!(
        headers.get("x-robots-tag").and_then(|v| v.to_str().ok()),
        Some("noindex, nofollow"),
        "the proxy must apply the product-created app's unlisted visibility"
    );

    drop(state);
    noite
        .delete_project(&project)
        .await
        .expect("tear down the hosted project");
    // The delete is asynchronous: the product-created project must leave the
    // same service list this lane asserted empty before creation.
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let projects = noite_projects(&f).await;
        if !projects
            .iter()
            .any(|row| row["id"].as_str() == Some(hosted_id.as_str()))
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the deleted hosted project {hosted_id} is still listed: {projects:?}"
        );
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    connector.shutdown().await;
    println!(
        "app path contract: account {}, app {}, project {}, deploy {}, proxy+D1 OK",
        owner,
        project.slug,
        project.noite_project_id.as_deref().unwrap_or(""),
        deploy.deploy_id
    );
}

#[tokio::test]
#[ignore = "needs the real-wire Noite edge fixture (e2e/noite-edge-fixture.sh)"]
async fn real_wire_edge_auth_contract() {
    let Some(env) = FixtureEnv::load() else {
        return;
    };
    let ingress = env.tcp_ingress();
    let f = setup(env, ingress).await;

    // 1. Public live host: the hook allows and Noite forwards to the fleet.
    let (status, headers, body) = f.get(&f.host, "/").await;
    assert_eq!(status, reqwest::StatusCode::OK, "{}", body_text(&body));
    assert!(body_text(&body).contains("outer data fixture"));
    // The edge forces every hook-authorized app response private/no-store
    // before it leaves the origin (SPEC-V2 §4.5), open apps included, so a
    // shared cache can never hold one visitor's response.
    assert_eq!(
        headers.get("cache-control").and_then(|v| v.to_str().ok()),
        Some("private, no-store"),
        "hook-authorized origin responses are not cacheable"
    );

    // A real navigation loads exactly one copy of the versioned script.
    // Compare the URL to the bytes the edge actually serves.
    let (status, _, page) = f
        .request(
            reqwest::Method::GET,
            &f.host,
            "/",
            &[("accept", "text/html")],
            None,
        )
        .await;
    assert_eq!(status, reqwest::StatusCode::OK);
    let page = body_text(&page);
    let src = "/_outer/c.js?v=";
    assert_eq!(page.matches(src).count(), 1, "{page}");
    let version = page.split_once(src).unwrap().1.split('"').next().unwrap();
    let before = f.tenant_hits().await;
    let (status, headers, script) = f.get(&f.host, &format!("{src}{version}")).await;
    assert_eq!(status, reqwest::StatusCode::OK);
    assert!(headers["content-type"]
        .to_str()
        .unwrap()
        .starts_with("application/javascript"));
    let script = std::str::from_utf8(&script).expect("JavaScript must be UTF-8");
    assert_eq!(version, &outer::auth::tokens::sha256_hex(script)[..12]);
    assert!(script.contains("/_outer/b"));
    let origin = format!("https://{}", f.host);
    assert!(f.browser_issues().await.is_empty());
    f.browser_error("", "https://other.invalid", reqwest::StatusCode::FORBIDDEN)
        .await;
    f.browser_error("", &origin, reqwest::StatusCode::NO_CONTENT)
        .await;
    let issues = f.browser_issues().await;
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0]["message"], "Wire browser failure");
    assert_eq!(issues[0]["source"], "browser");
    assert_eq!(issues[0]["count"], 1);
    assert_eq!(f.tenant_hits().await, before);

    // Opt-out must stop recording immediately, even while the route table
    // still carries the old switch. The API reply alone isn't evidence.
    f.telemetry_switch(false).await;
    f.browser_error("", &origin, reqwest::StatusCode::NO_CONTENT)
        .await;
    let unchanged = f.browser_issues().await;
    assert_eq!(unchanged.len(), 1);
    assert_eq!(unchanged[0]["fingerprint"], issues[0]["fingerprint"]);
    assert_eq!(unchanged[0]["count"], 1);
    f.telemetry_switch(true).await;
    // A look mint synchronously publishes the current route table. Use it
    // to check both re-enablement and suppression on the captured page.
    let look = f.mint_look_token(None).await;
    let (status, _, captured) = f
        .request(
            reqwest::Method::GET,
            &f.host,
            "/",
            &[("accept", "text/html"), ("x-noite-look", &look)],
            None,
        )
        .await;
    assert_look_rendered(status, &captured);
    assert!(!body_text(&captured).contains(src));

    // 1b. Operator abuse report over the signed hook (the paired wire):
    // the fixture arms `NOITE_EDGE_AUTH_REPORT_PATH=/.outer/report`, so the
    // real Caddy edge dispatches GET/POST to Outer's decision server before
    // any gate or fleet route. The form and the queued row are Outer's,
    // bound to this fixture app (whose row carries the Noite project id),
    // and neither request reaches the tenant upstream.
    let hits_before = f.tenant_hits().await;
    let (status, headers, body) = f.get(&f.host, "/.outer/report").await;
    assert_eq!(status, reqwest::StatusCode::OK, "{}", body_text(&body));
    let html = body_text(&body);
    assert!(html.contains("Report this app"), "{html}");
    assert!(html.contains("action=\"/.outer/report\""), "{html}");
    assert!(
        html.contains("name=\"reason\"") && html.contains("name=\"details\""),
        "{html}"
    );
    assert!(
        !html.contains("outer data fixture"),
        "the report form must not be tenant content: {html}"
    );
    assert_eq!(
        headers.get("cache-control").and_then(|v| v.to_str().ok()),
        Some("no-store"),
        "report pages are never cacheable"
    );
    assert_eq!(
        headers.get("x-robots-tag").and_then(|v| v.to_str().ok()),
        Some("noindex, nofollow"),
        "report pages are never indexable"
    );
    let (status, headers, body) = f
        .request(
            reqwest::Method::POST,
            &f.host,
            "/.outer/report",
            &[("content-type", "application/x-www-form-urlencoded")],
            Some(b"reason=phishing&details=fake%20login%20page".to_vec()),
        )
        .await;
    assert_eq!(status, reqwest::StatusCode::OK, "{}", body_text(&body));
    let received = body_text(&body);
    assert!(received.contains("report received"), "{received}");
    assert!(
        !received.contains("outer data fixture"),
        "the report answer must not be tenant content: {received}"
    );
    assert_eq!(
        headers.get("cache-control").and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    assert_eq!(
        headers.get("x-robots-tag").and_then(|v| v.to_str().ok()),
        Some("noindex, nofollow")
    );
    assert_eq!(
        f.tenant_hits().await,
        hits_before,
        "report GET/POST must never reach the tenant upstream"
    );
    let rows = f.report_rows("app-edge").await;
    assert_eq!(rows.len(), 1, "exactly one report row queued: {rows:?}");
    assert_eq!(rows[0].0, "flag");
    let findings: serde_json::Value =
        serde_json::from_str(rows[0].1.as_deref().expect("report findings")).unwrap();
    assert_eq!(findings[0]["reason"], "phishing", "{findings}");
    assert_eq!(findings[0]["details"], "fake login page", "{findings}");

    // 2. Outer's held state is authoritative even though Noite is active.
    f.set_state("stopped").await;
    let (status, headers, body) = f.get(&f.host, "/").await;
    assert_eq!(status, reqwest::StatusCode::FORBIDDEN);
    assert!(body_text(&body).contains("This app is unavailable"));
    assert_eq!(
        headers.get("cache-control").and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    f.set_state("running").await;

    // 3. PIN challenge through the real edge, cookie round trip, and the
    //    reserved cookie never reaching the app while the app cookie does.
    f.set_gate("pin", Some(PIN), false).await;
    let (status, headers, body) = f.get(&f.host, "/").await;
    assert_eq!(status, reqwest::StatusCode::UNAUTHORIZED);
    let html = body_text(&body);
    assert!(html.contains("This app is private"));
    assert!(html.contains("action=\"/.outer/access\""));
    assert_eq!(
        headers.get("cache-control").and_then(|v| v.to_str().ok()),
        Some("no-store"),
        "challenges are never cacheable"
    );

    let form = |secret: &str| format!("kind=unlock&next=%2Fheaders&secret={secret}").into_bytes();
    let (status, _, _) = f
        .request(
            reqwest::Method::POST,
            &f.host,
            "/.outer/access",
            &[("content-type", "application/x-www-form-urlencoded")],
            Some(form("000000")),
        )
        .await;
    assert_eq!(status, reqwest::StatusCode::UNAUTHORIZED, "wrong PIN");
    // A second wrong attempt carries the loopback hop's trusted forwarding
    // headers: the hook must key on the attestation, not a plain XFF.
    let (status, _, _) = f
        .request(
            reqwest::Method::POST,
            &f.host,
            "/.outer/access",
            &[
                ("content-type", "application/x-www-form-urlencoded"),
                ("x-forwarded-for", "203.0.113.77"),
                ("cf-connecting-ip", "203.0.113.78"),
            ],
            Some(form("111111")),
        )
        .await;
    assert_eq!(status, reqwest::StatusCode::UNAUTHORIZED);
    let (status, headers, _) = f
        .request(
            reqwest::Method::POST,
            &f.host,
            "/.outer/access",
            &[
                ("content-type", "application/x-www-form-urlencoded"),
                ("x-forwarded-for", "203.0.113.77"),
                ("cf-connecting-ip", "203.0.113.78"),
            ],
            Some(form(PIN)),
        )
        .await;
    assert_eq!(status, reqwest::StatusCode::SEE_OTHER);
    assert_eq!(headers.get("location").unwrap(), "/headers");
    let access_cookie = set_cookie(&headers, "__Host-outer-access").expect("access cookie");
    // Hosted cookie isolation: the browser holds the app cookie under the
    // host-locked prefix (`__Host-n.session`); the edge maps it back to
    // `session` for the fleet and drops the reserved gate cookie.
    let (status, headers, body) = f
        .request(
            reqwest::Method::GET,
            &f.host,
            "/headers",
            &[("cookie", &format!("__Host-n.session=app; {access_cookie}"))],
            None,
        )
        .await;
    assert_eq!(status, reqwest::StatusCode::OK, "{}", body_text(&body));
    let echoed: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        echoed["cookie"], "session=app",
        "Noite strips the reserved gate cookie and un-prefixes the app jar before the fleet"
    );
    assert_eq!(
        headers.get("cache-control").and_then(|v| v.to_str().ok()),
        Some("private, no-store"),
        "authorized gated responses are private"
    );
    if let Some(vary) = headers.get("vary").and_then(|v| v.to_str().ok()) {
        assert!(vary.to_ascii_lowercase().contains("cookie"), "{vary}");
    }

    // The attested client address reached the decision server: the wrong
    // PIN ledger row keys on the CF header the loopback hop carried, never
    // on the plain XFF value.
    let subjects: Vec<String> =
        sqlx::query_scalar("SELECT subject FROM rate_limit_events WHERE action = 'access_fail'")
            .fetch_all(&f.pool)
            .await
            .unwrap();
    assert!(
        subjects.iter().any(|s| s.contains("203.0.113.78")),
        "trusted forwarded client IP reached Outer: {subjects:?}"
    );
    assert!(
        !subjects.iter().any(|s| s.contains("203.0.113.77")),
        "the unattested XFF value must not key the ledger: {subjects:?}"
    );

    // No age confirmation is needed to report an error, but the PIN
    // cookie is mandatory. Only the admitted event may reach storage.
    f.set_gate("pin", Some(PIN), true).await;
    f.browser_error("", &origin, reqwest::StatusCode::UNAUTHORIZED)
        .await;
    f.browser_error(&access_cookie, &origin, reqwest::StatusCode::NO_CONTENT)
        .await;
    let issues = f.browser_issues().await;
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0]["count"], 2);

    // 4. Adults-only interstitial and confirmation, after the access gate.
    f.set_gate("open", None, true).await;
    let (status, _, body) = f.get(&f.host, "/").await;
    assert_eq!(status, reqwest::StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS);
    assert!(body_text(&body).contains("This app is for adults (18+)"));
    let (status, headers, _) = f
        .request(
            reqwest::Method::POST,
            &f.host,
            "/.outer/access",
            &[("content-type", "application/x-www-form-urlencoded")],
            Some(b"kind=age&next=%2Fheaders".to_vec()),
        )
        .await;
    assert_eq!(status, reqwest::StatusCode::SEE_OTHER);
    let age_cookie = set_cookie(&headers, "__Host-outer-age").expect("age cookie");
    let (status, _, _) = f
        .request(
            reqwest::Method::GET,
            &f.host,
            "/headers",
            &[("cookie", &age_cookie)],
            None,
        )
        .await;
    assert_eq!(status, reqwest::StatusCode::OK);
    f.set_gate("open", None, false).await;

    // 5. Preview host: the hook's surface is preview (a live-surface answer
    //    would be a signed 403 host mismatch), and the challenge path works
    //    before any preview wake.
    f.set_gate("pin", Some(PIN), false).await;
    let (status, _, body) = f.get(&f.preview_host, "/.outer/access").await;
    assert_eq!(
        status,
        reqwest::StatusCode::UNAUTHORIZED,
        "{}",
        body_text(&body)
    );
    assert!(body_text(&body).contains("This app is private"));
    f.set_gate("open", None, false).await;

    // 7. Canonical paths only: reserved-prefix aliases never reach the hook.
    for path in ["/.outer/unlock", "/.outer/access/"] {
        let (status, _, _) = f
            .request(
                reqwest::Method::POST,
                &f.host,
                path,
                &[("content-type", "application/x-www-form-urlencoded")],
                Some(b"secret=x".to_vec()),
            )
            .await;
        assert_eq!(status, reqwest::StatusCode::NOT_FOUND, "{path}");
    }
    // A body larger than the edge's bounded form is refused before the hook.
    let (status, _, _) = f
        .request(
            reqwest::Method::POST,
            &f.host,
            "/.outer/access",
            &[("content-type", "application/x-www-form-urlencoded")],
            Some(vec![b'a'; 9000]),
        )
        .await;
    assert_eq!(status, reqwest::StatusCode::PAYLOAD_TOO_LARGE);

    // 8. WebSocket upgrade and streaming through the same authorized path.
    let ws_status = websocket_echo(&f.edge_http, &f.host, "/ws").await;
    assert!(ws_status, "WebSocket upgrade/echo failed");

    // 9. After-live hosted crawl over the same real wire. The crawler uses
    //    the production `fetch_for`/`crawl_app_at` path with the same live
    //    `Arc<EdgeIngress>` the decision server above was started with.
    f.set_gate("open", None, false).await;
    f.set_state("running").await;
    f.set_moderation("ok").await;
    let app = f.app("app-edge").await;
    assert!(
        f.crawl_rows("app-edge").await.is_empty(),
        "no crawl may have run before the crawl contract"
    );
    assert_eq!(f.last_crawl_at("app-edge").await, None);

    // 9a. The deployed worker is real app content: HTML with visible text
    //     and exactly one crawlable same-origin link. The cross-origin link
    //     is present but must never become a fetch target.
    let (status, headers, body) = f.get(&f.host, "/").await;
    assert_eq!(status, reqwest::StatusCode::OK, "{}", body_text(&body));
    let content_type = headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        content_type.contains("text/html"),
        "the crawl's evidence must be app HTML, got {content_type:?}"
    );
    let html = body_text(&body);
    assert!(html.contains("outer data fixture"), "{html}");
    assert!(html.contains("https://cross-origin.invalid/away"), "{html}");
    let page_url = url::Url::parse(&format!("https://{}/", f.host)).unwrap();
    let report = crawl::extract_page(&html, &page_url, &[]);
    assert_eq!(
        report.links,
        vec!["/about".to_string()],
        "only same-origin links are crawl targets"
    );
    assert!(report
        .texts
        .iter()
        .any(|line| line.contains("outer data fixture")));
    assert!(!report.has_credential_field);

    // 9b. Ungated live app: the production crawl follows the link, classifies
    //     both real pages, and records clean evidence plus a watermark.
    let (result, effects) = f.crawl_hosted(&app, 10_000).await;
    assert_eq!(result.verdict, crawl::CrawlVerdict::Pass);
    assert_eq!(result.pages_crawled, 2, "root plus /about");
    assert!(result.findings.is_empty());
    assert!(!result.skipped_unchanged);
    assert!(effects.email_to.is_none());
    assert!(!effects.stop_fleet);
    assert!(!effects.purge_host);
    let rows = f.crawl_rows("app-edge").await;
    assert_eq!(rows.len(), 1, "one crawl check row");
    assert_eq!(rows[0].0, "pass");
    assert_eq!(
        rows[0].1.as_deref(),
        Some("[]"),
        "a clean crawl has no findings"
    );
    let scores: serde_json::Value =
        serde_json::from_str(rows[0].2.as_deref().expect("crawl scores")).unwrap();
    assert_eq!(scores["pages"], serde_json::json!(["/", "/about"]));
    assert!(
        scores["pages_hash"]
            .as_str()
            .is_some_and(|hash| hash.len() == 64),
        "the crawl records a page-set hash: {scores}"
    );
    assert_eq!(f.last_crawl_at("app-edge").await, Some(10_000));
    assert_eq!(f.moderation_state("app-edge").await, "ok");

    // 9c. The identical page set only advances the watermark: no second
    //     check row and no classifier re-run.
    let (result, _) = f.crawl_hosted(&app, 11_000).await;
    assert_eq!(result.verdict, crawl::CrawlVerdict::Pass);
    assert!(result.skipped_unchanged);
    assert_eq!(result.pages_crawled, 2);
    assert_eq!(f.crawl_rows("app-edge").await.len(), 1);
    assert_eq!(f.last_crawl_at("app-edge").await, Some(11_000));

    // 9d. A real unproven ingress handle refuses the crawl before any dial.
    //     The wire is a loopback listener that would count a connection.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_base = format!("http://{}", listener.local_addr().unwrap());
    let wrong_bind = EdgeIngress::new(EdgeIngressConfig {
        ready_url: f.ready_url.clone(),
        expected_bind: "127.0.0.1:1".to_string(),
        trusted_uid: f.trusted_uid,
        socket: None,
    });
    assert!(
        wrong_bind.probe().await.is_err(),
        "Noite's live proof cannot attest a different bind"
    );
    let unproven = HostedCrawl {
        edge_client: EdgeHttpClient::new(&dead_base).ok(),
        apps_domain: f.base_domain.clone(),
        edge_ready: Some(wrong_bind),
    };
    assert!(
        crawl::fetch_for(&app, Some(&unproven), Duration::from_secs(5)).is_none(),
        "an unproven ingress must select no fetcher"
    );
    let no_handle = HostedCrawl {
        edge_client: EdgeHttpClient::new(&dead_base).ok(),
        apps_domain: f.base_domain.clone(),
        edge_ready: None,
    };
    assert!(
        crawl::fetch_for(&app, Some(&no_handle), Duration::from_secs(5)).is_none(),
        "a missing handle must select no fetcher"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(250), listener.accept())
            .await
            .is_err(),
        "a crawl without a live proof must not open a connection"
    );

    // 9e. Outer's held row is a real refusal, not app content. A held app
    //     never lifts by crawl and its watermark does not move.
    f.set_moderation("held").await;
    let (status, _, body) = f.get(&f.host, "/").await;
    assert_eq!(status, reqwest::StatusCode::FORBIDDEN);
    assert!(
        body_text(&body).contains("This app is unavailable"),
        "{}",
        body_text(&body)
    );
    f.assert_no_crawl_evidence("app-edge", 12_000, "held").await;
    f.set_moderation("ok").await;

    // 9f. A Noite-held route answers its state page before any fleet content;
    //     the crawl must not read it as clean evidence either.
    f.noite_set_state("held").await;
    let state_body = f
        .wait_edge_status(&f.host, reqwest::StatusCode::SERVICE_UNAVAILABLE)
        .await;
    assert!(
        !state_body.contains("outer data fixture"),
        "a Noite state page is not app content: {state_body}"
    );
    f.assert_no_crawl_evidence("app-edge", 13_000, "ok").await;
    f.noite_set_state("active").await;
    f.wait_edge_status(&f.host, reqwest::StatusCode::OK).await;

    // 9g. The two visitor gates are separate crawl cases. The crawl carries
    //     no cookie, so it meets the real challenge on the unauthenticated
    //     route and must record nothing for either.
    f.set_gate("pin", Some(PIN), false).await;
    let (status, _, body) = f.get(&f.host, "/").await;
    assert_eq!(status, reqwest::StatusCode::UNAUTHORIZED);
    assert!(body_text(&body).contains("This app is private"));
    f.assert_no_crawl_evidence("app-edge", 14_000, "ok").await;

    // Adults-only with the PIN off: the crawl's own unauthenticated request
    // answers the real 451 interstitial (the signed policy in this row), not
    // a fabricated response, and the production crawl still sees no app
    // evidence, check row, watermark move or lift.
    f.set_gate("open", None, true).await;
    let (status, _, body) = f.get(&f.host, "/").await;
    assert_eq!(status, reqwest::StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS);
    assert!(
        body_text(&body).contains("This app is for adults (18+)"),
        "{}",
        body_text(&body)
    );
    f.assert_no_crawl_evidence("app-edge", 15_000, "ok").await;
    f.set_gate("open", None, false).await;

    // 9h. An unknown host is a definite 404 fallback, not a clean page. A
    //     200 fallback here would fail this assertion instead of passing the
    //     crawl, which is exactly the defect the test must catch.
    sqlx::query(
        "INSERT INTO app (id, slug, owner_id, uid, port, internal_port, visibility, \
         last_activity_at, created_at, last_deploy_sha, platform) \
         VALUES ('app-absent', ?, 'a1', 200002, 39002, 49002, 'public', 0, 1000, \
         '0123456789abcdef0123456789abcdef01234567', 'noite')",
    )
    .bind(format!("{}-absent", f.slug))
    .execute(&f.pool)
    .await
    .unwrap();
    let absent = f.app("app-absent").await;
    let absent_host = format!("{}.{}", absent.slug, f.base_domain);
    let (status, _, body) = f.get(&absent_host, "/").await;
    assert_eq!(
        status,
        reqwest::StatusCode::NOT_FOUND,
        "an unrecognized hosted route must not answer 200: {}",
        body_text(&body)
    );
    assert!(!body_text(&body).contains("outer data fixture"));
    f.assert_no_crawl_evidence("app-absent", 16_000, "ok").await;

    // 10. Direct look over the real wire: a real one-time Noite look token
    //     (minted through the supported grant flow) presented as
    //     X-Noite-Look admits exactly one request through the real Caddy
    //     edge and Outer's signed decision server — past the PIN gate on an
    //     active app and past the state page on a held one — arms the
    //     console recorder on the fleet HTML, and is spent on replay.
    //     Tenant-hit snapshots are taken only while the counter is
    //     readable (open gate, active Noite state, unheld Outer row);
    //     between readable snapshots exactly the rendered looks may add
    //     one fleet hit each, and every denied look adds none.
    let hits_at_look_start = f.tenant_hits().await;

    // 10a. Active PIN-gated app: one valid token renders fleet content
    //      once, bypassing only the PIN gate, with the recorder injected;
    //      the credential never reaches the fleet, and replay meets the
    //      gate again with no fleet content and no recorder.
    f.set_gate("pin", Some(PIN), false).await;
    let token = f.mint_look_token(None).await;
    let (status, _, body) = f
        .request(
            reqwest::Method::GET,
            &f.host,
            "/",
            &[("x-noite-look", &token)],
            None,
        )
        .await;
    assert_look_rendered(status, &body);
    assert!(
        !body_text(&body).contains(&token),
        "the look credential must be stripped before the fleet"
    );
    let (status, _, body) = f
        .request(
            reqwest::Method::GET,
            &f.host,
            "/",
            &[("x-noite-look", &token)],
            None,
        )
        .await;
    assert_eq!(
        status,
        reqwest::StatusCode::UNAUTHORIZED,
        "played-out look token"
    );
    assert!(body_text(&body).contains("This app is private"));
    assert_look_denied(&body);
    // Paired strip evidence: the static `/` page above never echoes
    // request headers, so it cannot prove the credential was stripped
    // before the fleet. A second minted token against the fixture's
    // `/headers` echo route can: the look renders (200, PIN bypassed)
    // and the echoed request headers carry no look credential at all.
    let strip_token = f.mint_look_token(None).await;
    let (status, _, body) = f
        .request(
            reqwest::Method::GET,
            &f.host,
            "/headers",
            &[("x-noite-look", &strip_token)],
            None,
        )
        .await;
    assert_eq!(
        status,
        reqwest::StatusCode::OK,
        "strip probe look must render past the PIN gate: {}",
        body_text(&body)
    );
    let echoed: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(echoed["path"], "/headers", "{echoed}");
    assert!(
        echoed["headers"].get("x-noite-look").is_none(),
        "the look credential must be stripped before the fleet: {echoed}"
    );
    assert!(
        !body_text(&body).contains(&strip_token)
            && !body_text(&body)
                .to_ascii_lowercase()
                .contains("x-noite-look"),
        "no look credential anywhere in the fleet echo: {echoed}"
    );
    f.set_gate("open", None, false).await;
    // +2: the rendered `/` look and the rendered `/headers` strip probe;
    // the replay between them never reached the fleet.
    assert_eq!(
        f.tenant_hits().await,
        hits_at_look_start + 2,
        "both valid looks rendered the fleet exactly once each; the replay never reached it"
    );

    // 10b. An unknown token and an expired token bypass nothing and inject
    //      nothing: both meet the same PIN gate, and neither adds a hit.
    let hits_before_bad_looks = f.tenant_hits().await;
    f.set_gate("pin", Some(PIN), false).await;
    let (status, _, body) = f
        .request(
            reqwest::Method::GET,
            &f.host,
            "/",
            &[("x-noite-look", "invalid-token-not-minted-00000")],
            None,
        )
        .await;
    assert_eq!(
        status,
        reqwest::StatusCode::UNAUTHORIZED,
        "invalid look token"
    );
    assert_look_denied(&body);
    let expired = f.mint_look_token(Some(1)).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let (status, _, body) = f
        .request(
            reqwest::Method::GET,
            &f.host,
            "/",
            &[("x-noite-look", &expired)],
            None,
        )
        .await;
    assert_eq!(
        status,
        reqwest::StatusCode::UNAUTHORIZED,
        "expired look token"
    );
    assert_look_denied(&body);
    f.set_gate("open", None, false).await;
    assert_eq!(
        f.tenant_hits().await,
        hits_before_bad_looks,
        "invalid and expired look tokens never reached the fleet"
    );

    // 10c. Held on both layers (Noite state page, Outer moderation held):
    //      without a token the edge serves its state page before any hook
    //      or fleet hop; one valid token renders the fleet content with
    //      the recorder, past both holds.
    let hits_before_held = f.tenant_hits().await;
    f.set_moderation("held").await;
    f.noite_set_state("held").await;
    let state_body = f
        .wait_edge_status(&f.host, reqwest::StatusCode::SERVICE_UNAVAILABLE)
        .await;
    assert!(state_body.contains("On hold"), "{state_body}");
    assert_look_denied(state_body.as_bytes());
    let (status, _, body) = f.get(&f.host, "/").await;
    assert_eq!(status, reqwest::StatusCode::SERVICE_UNAVAILABLE);
    assert!(body_text(&body).contains("On hold"));
    assert_look_denied(&body);
    let token = f.mint_look_token(None).await;
    let (status, _, body) = f
        .request(
            reqwest::Method::GET,
            &f.host,
            "/",
            &[("x-noite-look", &token)],
            None,
        )
        .await;
    assert_look_rendered(status, &body);
    f.set_moderation("ok").await;
    f.noite_set_state("active").await;
    f.wait_edge_status(&f.host, reqwest::StatusCode::OK).await;
    // +2, not +1: the tokened render (+1) and the restoring wait's first
    // OK poll (+1; every earlier poll answered the state page or the
    // held refusal, never the fleet). The untokened held probes above
    // added none.
    assert_eq!(
        f.tenant_hits().await,
        hits_before_held + 2,
        "only the tokened held look (and its restore poll) reached the fleet"
    );

    // 10d. Suspended and expired Noite states never admit and never
    //      consume: the token presented there still renders once the
    //      project is active again (and is spent by that presentation).
    let hits_before_suspended = f.tenant_hits().await;
    f.set_gate("pin", Some(PIN), false).await;
    for (state, want, title) in [
        (
            "suspended",
            reqwest::StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS,
            "Suspended",
        ),
        ("expired", reqwest::StatusCode::GONE, "Expired"),
    ] {
        f.noite_set_state(state).await;
        let page = f.wait_edge_status(&f.host, want).await;
        assert!(page.contains(title), "{state}: {page}");
        assert_look_denied(page.as_bytes());
        let token = f.mint_look_token(None).await;
        let (status, _, body) = f
            .request(
                reqwest::Method::GET,
                &f.host,
                "/",
                &[("x-noite-look", &token)],
                None,
            )
            .await;
        assert_eq!(status, want, "{state} must not admit a look");
        assert_look_denied(&body);
        f.noite_set_state("active").await;
        // The PIN gate answering again proves the route is live; the
        // suspended/expired presentation above spent nothing.
        f.wait_edge_status(&f.host, reqwest::StatusCode::UNAUTHORIZED)
            .await;
        let (status, _, body) = f
            .request(
                reqwest::Method::GET,
                &f.host,
                "/",
                &[("x-noite-look", &token)],
                None,
            )
            .await;
        assert_look_rendered(status, &body);
        let (status, _, body) = f
            .request(
                reqwest::Method::GET,
                &f.host,
                "/",
                &[("x-noite-look", &token)],
                None,
            )
            .await;
        assert_eq!(
            status,
            reqwest::StatusCode::UNAUTHORIZED,
            "{state} token spent on render"
        );
        assert_look_denied(&body);
    }
    f.set_gate("open", None, false).await;
    assert_eq!(
        f.tenant_hits().await,
        hits_before_suspended + 2,
        "one rendered look per restored state; suspended/expired presentations hit no fleet"
    );

    // 10e. Outer-side suspension and expiry still refuse a consumed look:
    //      the edge admits and signs, Outer's decision denies, and no
    //      fleet content or recorder is served.
    let hits_before_outer_denials = f.tenant_hits().await;
    f.set_moderation("suspended").await;
    let token = f.mint_look_token(None).await;
    let (status, _, body) = f
        .request(
            reqwest::Method::GET,
            &f.host,
            "/",
            &[("x-noite-look", &token)],
            None,
        )
        .await;
    assert_eq!(
        status,
        reqwest::StatusCode::FORBIDDEN,
        "look into a suspended app"
    );
    assert_look_denied(&body);
    f.set_moderation("ok").await;
    sqlx::query("UPDATE app SET expired_at = 1000 WHERE id = 'app-edge'")
        .execute(&f.pool)
        .await
        .unwrap();
    let token = f.mint_look_token(None).await;
    let (status, _, body) = f
        .request(
            reqwest::Method::GET,
            &f.host,
            "/",
            &[("x-noite-look", &token)],
            None,
        )
        .await;
    assert_eq!(
        status,
        reqwest::StatusCode::FORBIDDEN,
        "look into an expired app"
    );
    assert_look_denied(&body);
    sqlx::query("UPDATE app SET expired_at = NULL WHERE id = 'app-edge'")
        .execute(&f.pool)
        .await
        .unwrap();
    assert_eq!(
        f.tenant_hits().await,
        hits_before_outer_denials,
        "denied Outer-side looks never reached the fleet"
    );
    f.set_gate("open", None, false).await;
    f.set_state("running").await;
    f.set_moderation("ok").await;
    f.wait_edge_status(&f.host, reqwest::StatusCode::OK).await;

    println!(
        "edge-auth contract: ingress proof (bind={}, uid={}) public/held, paired report GET/POST (one queued row, no tenant hit), PIN+age, flat preview={}, canonical, bounded, trusted IP, WS, private cache, hosted crawl pass/no-evidence, direct look (PIN render+recorder+replay gate, invalid/expired refused, held render vs state page, suspended/expired no-consume, Outer suspended/expired denied) OK",
        f.expected_bind, f.trusted_uid, f.preview_host
    );
}

/// Raw WebSocket client: handshake with Host override, one masked text
/// frame, expect the fixture's `echo:` reply. Avoids adding a WS dependency
/// while exercising the real upgrade splice end to end.
async fn websocket_echo(edge_http: &str, host: &str, path: &str) -> bool {
    let addr: SocketAddr = edge_http
        .trim_start_matches("http://")
        .parse()
        .expect("edge authority");
    let Ok(mut stream) = tokio::net::TcpStream::connect(addr).await else {
        return false;
    };
    websocket_echo_on(&mut stream, host, path).await
}

/// The same probe over any established stream, including a verified Unix
/// connector socket after its bind handshake.
async fn websocket_echo_on<S>(stream: &mut S, host: &str, path: &str) -> bool
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let handshake = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
         Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
    );
    if stream.write_all(handshake.as_bytes()).await.is_err() {
        return false;
    }
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        match stream.read(&mut byte).await {
            Ok(1) => head.push(byte[0]),
            _ => return false,
        }
    }
    if !String::from_utf8_lossy(&head).starts_with("HTTP/1.1 101") {
        return false;
    }
    // Client frames must be masked.
    let payload = b"hello";
    let mask = [0x11u8, 0x22, 0x33, 0x44];
    let mut frame = vec![0x81u8, 0x80 | payload.len() as u8];
    frame.extend_from_slice(&mask);
    frame.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
    if stream.write_all(&frame).await.is_err() {
        return false;
    }
    let mut reply = [0u8; 2];
    if stream.read_exact(&mut reply).await.is_err() {
        return false;
    }
    if reply[0] != 0x81 {
        return false;
    }
    let len = usize::from(reply[1] & 0x7f);
    let mut data = vec![0u8; len];
    if stream.read_exact(&mut data).await.is_err() {
        return false;
    }
    data == b"echo:hello"
}
