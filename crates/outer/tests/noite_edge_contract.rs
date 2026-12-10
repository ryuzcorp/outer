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
//! Run locally:
//!
//! ```sh
//! OUTER_NOITE_EDGE_IMAGE=<exact tag+digest> e2e/noite-edge-fixture.sh up
//! source /tmp/outer-noite-edge-*/fixture.env
//! cargo test --locked --test noite_edge_contract -- --ignored
//! e2e/noite-edge-fixture.sh down <state-dir>
//! ```
//!
//! Without `OUTER_NOITE_EDGE_FIXTURE=1` the test returns early, so the
//! default suite never dials or binds anything.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use outer::access::AccessKey;
use outer::age::AgeKey;
use outer::config::EdgeAuthConfig;
use outer::platform::edge;
use outer::platform::ingress::{EdgeIngress, EdgeIngressConfig};
use sqlx::SqlitePool;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const PIN: &str = "482913";

struct Fixture {
    pool: SqlitePool,
    _db: tempfile::TempDir,
    client: reqwest::Client,
    edge_http: String,
    host: String,
    preview_host: String,
    expected_bind: String,
    trusted_uid: u32,
    _socket: tokio::task::JoinHandle<()>,
    _ingress: tokio::task::JoinHandle<()>,
}

fn env(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} must be set by the fixture"))
}

async fn setup() -> Option<Fixture> {
    if std::env::var("OUTER_NOITE_EDGE_FIXTURE").ok().as_deref() != Some("1") {
        if std::env::var("OUTER_NOITE_EDGE_REQUIRED").ok().as_deref() == Some("1") {
            panic!("OUTER_NOITE_EDGE_REQUIRED=1 but OUTER_NOITE_EDGE_FIXTURE is not 1");
        }
        return None;
    }
    let socket = PathBuf::from(env("OUTER_EDGE_AUTH_SOCKET"));
    let secret = env("OUTER_EDGE_AUTH_SECRET");
    let base_domain = env("OUTER_NOITE_EDGE_BASE_DOMAIN");
    let edge_http = env("OUTER_NOITE_EDGE_HTTP");
    let project_id = env("OUTER_NOITE_EDGE_PROJECT");
    let slug = env("OUTER_NOITE_EDGE_SLUG");
    let preview_host = env("OUTER_NOITE_EDGE_PREVIEW_HOST");
    let ready_url = env("OUTER_NOITE_EDGE_READY");
    let expected_bind = env("OUTER_NOITE_EDGE_EXPECT_BIND");
    let trusted_uid: u32 = env("OUTER_NOITE_EDGE_EXPECT_UID")
        .parse()
        .expect("fixture authority uid");
    let host = format!("{slug}.{base_domain}");

    // The real proof against the real Noite image: the live `/ready` body
    // must attest the external owner match for this exact bind/uid/netns.
    let ingress = EdgeIngress::new(EdgeIngressConfig {
        ready_url: ready_url.clone(),
        expected_bind: expected_bind.clone(),
        trusted_uid,
    });
    let proof = ingress
        .probe()
        .await
        .expect("Noite /ready must attest the external ingress");
    // Keep the proof fresh for the whole run: the edge decision denies once
    // it is older than the production 15 s bound.
    let ingress_task = ingress.spawn();
    assert_eq!(proof.bind(), expected_bind);
    assert_eq!(proof.trusted_uid(), trusted_uid);
    assert!(ingress.is_ready().is_ok());
    // A mismatched expectation must never be accepted from the same live
    // proof: this is the fail-closed half of the attestation.
    let wrong_bind = EdgeIngress::new(EdgeIngressConfig {
        ready_url,
        expected_bind: "127.0.0.1:1".to_string(),
        trusted_uid,
    });
    assert!(
        wrong_bind.probe().await.is_err(),
        "a proof for another bind must be refused"
    );
    assert!(wrong_bind.is_ready().is_err());
    // SPEC-V2 §5.3: the fixture must hand out the flat canonical host.
    assert!(
        outer::platform::policy::flat_preview_matches(
            &slug,
            &preview_host,
            &[base_domain.clone(), base_domain.clone()]
        ),
        "preview {preview_host} is not the flat canonical host for {slug}"
    );

    let db = tempfile::tempdir().expect("tempdir");
    let pool = outer::db::open(&db.path().join("outer.sqlite"))
        .await
        .expect("open Outer db");
    // The policy slice's durable tables (same shape as its migration). The
    // edge denies on absence, so the fixture provisions a ready row; after
    // the real 0011 lands these IF NOT EXISTS statements are no-ops.
    for sql in [
        "CREATE TABLE IF NOT EXISTS app_hosted_policy (app_id TEXT PRIMARY KEY, generation INTEGER NOT NULL DEFAULT 1, ready_generation INTEGER NOT NULL DEFAULT 1, demote_domains INTEGER NOT NULL DEFAULT 0, last_attempt_at INTEGER, last_error TEXT, updated_at INTEGER NOT NULL DEFAULT 0)",
        "CREATE TABLE IF NOT EXISTS app_hosted_domain (app_id TEXT NOT NULL, hostname TEXT NOT NULL, generation INTEGER NOT NULL, PRIMARY KEY (app_id, hostname))",
    ] {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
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
    .bind(&slug)
    .bind(&project_id)
    .execute(&pool)
    .await
    .unwrap();
    seed_hosted_policy(&pool).await;
    let handle = edge::spawn(
        &EdgeAuthConfig {
            socket: socket.clone(),
            secret,
        },
        pool.clone(),
        base_domain.clone(),
        base_domain,
        Some(AccessKey::derive("outer-edge-contract-access")),
        Some(AgeKey::derive("outer-edge-contract-age")),
        Some(ingress.clone()),
    )
    .await
    .expect("bind the edge decision socket");
    for _ in 0..100 {
        if socket.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(socket.exists(), "decision socket never appeared");
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .build()
        .unwrap();
    Some(Fixture {
        pool,
        _db: db,
        client,
        edge_http,
        host,
        preview_host,
        expected_bind,
        trusted_uid,
        _socket: handle,
        _ingress: ingress_task,
    })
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
        let body = res.bytes().await.expect("edge body").to_vec();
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

#[tokio::test]
#[ignore = "needs the real-wire Noite edge fixture (e2e/noite-edge-fixture.sh)"]
async fn real_wire_edge_auth_contract() {
    let Some(f) = setup().await else { return };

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

    println!(
        "edge-auth contract: ingress proof (bind={}, uid={}) public/held, PIN+age, flat preview={}, canonical, bounded, trusted IP, WS, private cache OK",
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
