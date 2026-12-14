//! Real-wire Noite -> Outer publish-gate contract (stack spec §4.6).
//!
//! `#[ignore]`d: `e2e/noite-publish-gate-fixture.sh up` starts a disposable
//! pinned hosted Noite (host networking), seeds and deploys a clean v1, and
//! writes `fixture.env`. This test then:
//!   1. binds Outer's real gate on the fixture's loopback port with a Jev
//!      stand-in (the fixture may use ON_ERROR=allow for its bootstrap seed;
//!      these deploys are authenticated by the real Noite-secret HMAC),
//!   2. deploys a clean v2 and asserts it activates and serves its marker,
//!   3. deploys a flagged v3 and asserts the hook denies it, the deploy
//!      fails, and v2 is still live.
//!
//! Run locally:
//!   OUTER_NOITE_PUBLISH_GATE_IMAGE=<exact tag+digest> e2e/noite-publish-gate-fixture.sh up
//!   source /tmp/outer-noite-gate-*/fixture.env
//!   cargo test --locked --test noite_publish_gate_contract -- --ignored
//!   e2e/noite-publish-gate-fixture.sh down <state-dir>
//!
//! Without OUTER_NOITE_PUBLISH_GATE_FIXTURE=1 the test returns early, so the
//! default suite never dials or binds anything.

use std::path::PathBuf;
use std::time::Duration;

use outer::config::PublishGateConfig;
use outer::moderation::jev::{JevClient, JevConfig};
use outer::platform::publish_gate;
use sqlx::SqlitePool;

const SECRET_ENV: &str = "OUTER_PUBLISH_GATE_SECRET";

struct Fixture {
    pool: SqlitePool,
    _db: tempfile::TempDir,
    api: String,
    edge: String,
    host: String,
    project: String,
    token: String,
    gate: Option<tokio::task::JoinHandle<()>>,
    _jev: JevStandIn,
    client: reqwest::Client,
}

fn env(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} must be set by the fixture"))
}

/// Minimal Jev stand-in: any chunk containing `PROFANE` scores profanity 0.95,
/// everything else is clear. The gate batches chunks but the request shape is
/// the client's own; answers are keyed by the question ids it sent.
struct JevStandIn {
    base_url: String,
    _task: tokio::task::JoinHandle<()>,
}

async fn start_jev() -> JevStandIn {
    use axum::body::Bytes;
    use axum::http::HeaderMap;
    use axum::routing::post;
    use axum::Router;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/{*rest}",
        post(|_headers: HeaderMap, body: Bytes| async move {
            let value: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
            let state = value
                .pointer("/input/state")
                .and_then(|v| v.as_object())
                .cloned()
                .unwrap_or_default();
            let questions = value
                .pointer("/input/questions")
                .and_then(|v| v.as_object())
                .cloned()
                .unwrap_or_default();
            let flagged: Vec<String> = state
                .iter()
                .filter(|(_, text)| text.as_str().is_some_and(|t| t.contains("PROFANE")))
                .map(|(key, _)| key.clone())
                .collect();
            let mut answers = serde_json::Map::new();
            for (qid, question) in &questions {
                let slot = qid.split('_').next().unwrap_or("");
                let hit = flagged.iter().any(|key| key == slot);
                let value = if question.get("type").and_then(|t| t.as_str()) == Some("score") {
                    serde_json::json!({"type": "score", "score": 0.0})
                } else if qid.ends_with("_profanity") {
                    serde_json::json!({"type": "noul", "noul": if hit { 0.95 } else { 0.01 }})
                } else {
                    serde_json::json!({"type": "noul", "noul": 0.0})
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

async fn setup() -> Option<Fixture> {
    if std::env::var("OUTER_NOITE_PUBLISH_GATE_FIXTURE")
        .ok()
        .as_deref()
        != Some("1")
    {
        if std::env::var("OUTER_NOITE_PUBLISH_GATE_REQUIRED")
            .ok()
            .as_deref()
            == Some("1")
        {
            panic!(
                "OUTER_NOITE_PUBLISH_GATE_REQUIRED=1 but OUTER_NOITE_PUBLISH_GATE_FIXTURE is not 1"
            );
        }
        return None;
    }
    let listen = env("OUTER_PUBLISH_GATE_LISTEN");
    let secret = env(SECRET_ENV);
    let api = env("OUTER_NOITE_PUBLISH_API");
    let edge = env("OUTER_NOITE_PUBLISH_EDGE");
    let host = env("OUTER_NOITE_PUBLISH_HOST");
    let project = env("OUTER_NOITE_PUBLISH_PROJECT");
    let slug = env("OUTER_NOITE_PUBLISH_SLUG");
    let grant_file = PathBuf::from(env("OUTER_NOITE_PUBLISH_GRANT_FILE"));
    let token = std::fs::read_to_string(&grant_file)
        .expect("read the fixture grant file")
        .trim()
        .to_string();

    let db = tempfile::tempdir().expect("tempdir");
    let pool = outer::db::open(&db.path().join("outer.sqlite"))
        .await
        .expect("open Outer db");
    sqlx::query(
        "INSERT INTO user (id, email, plan, lastActiveAt, createdAt, updatedAt) \
         VALUES ('owner-1', 'gate@example.com', 'pro', 0, 0, 0)",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO app (id, slug, owner_id, uid, port, internal_port, last_activity_at, \
         created_at, platform, noite_project_id, visibility) \
         VALUES ('app-gate', ?1, 'owner-1', 20001, 20002, 20003, 0, 0, 'noite', ?2, 'public')",
    )
    .bind(&slug)
    .bind(&project)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO app_hosted_policy (app_id, generation, ready_generation, applied_index, \
         demote_domains, updated_at) \
         VALUES ('app-gate', 1, 1, 'index', 0, 0)",
    )
    .execute(&pool)
    .await
    .unwrap();

    let jev = start_jev().await;
    let mut config = JevConfig::new("acct".to_string(), "token".to_string(), "outer".to_string());
    config.api_base = jev.base_url.clone();
    config.timeout = Duration::from_millis(500);
    let jev_client = JevClient::new(config).expect("jev client");
    let gate = publish_gate::spawn(
        &PublishGateConfig {
            listen: listen.parse().expect("loopback listen"),
            secret,
        },
        pool.clone(),
        Some(jev_client),
    )
    .await
    .expect("start the real publish gate");

    Some(Fixture {
        pool,
        _db: db,
        api,
        edge,
        host,
        project,
        token,
        gate: Some(gate),
        _jev: jev,
        client: reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap(),
    })
}

impl Fixture {
    async fn call(
        &self,
        method: &str,
        path: &str,
        body: Option<serde_json::Value>,
    ) -> serde_json::Value {
        let request = self
            .client
            .request(
                reqwest::Method::from_bytes(method.as_bytes()).unwrap(),
                format!("{}{path}", self.api),
            )
            .bearer_auth(&self.token)
            .header("content-type", "application/json");
        let response = match body {
            Some(body) => request.json(&body).send().await,
            None => request.send().await,
        }
        .expect("Noite request");
        let status = response.status();
        let bytes = response.bytes().await.expect("read Noite response");
        assert!(
            status.is_success(),
            "{method} {path} -> {status}: {}",
            String::from_utf8_lossy(&bytes)
        );
        if bytes.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::from_slice(&bytes).expect("Noite JSON")
        }
    }

    async fn grant(&self, scopes: &[&str]) -> String {
        self.call(
            "POST",
            "/api/v1/grants",
            Some(serde_json::json!({
                "projectId": self.project,
                "scopes": scopes,
                "ttlSecs": 900,
                "label": "ci:publish-gate",
            })),
        )
        .await["bearer"]
            .as_str()
            .expect("grant bearer")
            .to_string()
    }

    async fn commit(&self, token: &str, message: &str, content: &str) -> String {
        let outcome = self
            .client
            .post(format!(
                "{}/api/v1/projects/{}/commits",
                self.api, self.project
            ))
            .bearer_auth(token)
            .json(&serde_json::json!({
                "message": message,
                "author": {"name": "Outer CI", "email": "ci@outer.test"},
                "puts": [{"path": "index.ts", "content": content}],
                "idempotencyKey": format!("gate-{message}"),
            }))
            .send()
            .await
            .expect("commit request");
        let status = outcome.status();
        let value: serde_json::Value = outcome.json().await.expect("commit JSON");
        assert!(status.is_success(), "commit: {value}");
        value["sha"].as_str().expect("commit sha").to_string()
    }

    async fn deploy(&self, token: &str, sha: &str) -> String {
        self.client
            .post(format!(
                "{}/api/v1/projects/{}/deployments",
                self.api, self.project
            ))
            .bearer_auth(token)
            .json(&serde_json::json!({"sha": sha, "idempotencyKey": format!("gate-{sha}")}))
            .send()
            .await
            .expect("deploy request")
            .json::<serde_json::Value>()
            .await
            .expect("deploy JSON")["id"]
            .as_str()
            .expect("deploy id")
            .to_string()
    }

    /// Poll until terminal; returns the final status and error text.
    async fn wait_deploy(&self, read: &str, id: &str) -> (String, String) {
        for _ in 0..120 {
            let row: serde_json::Value = self
                .client
                .get(format!(
                    "{}/api/v1/projects/{}/deployments/{id}",
                    self.api, self.project
                ))
                .bearer_auth(read)
                .send()
                .await
                .expect("deployment read")
                .json()
                .await
                .expect("deployment JSON");
            let status = row["status"].as_str().unwrap_or("").to_string();
            if matches!(
                status.as_str(),
                "serving" | "succeeded" | "active" | "live" | "failed" | "cancelled" | "error"
            ) {
                return (status, row["error"].as_str().unwrap_or("").to_string());
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
        panic!("deploy {id} never reached a terminal state");
    }

    async fn live_body(&self) -> String {
        let response = self
            .client
            .get(format!("{}/", self.edge))
            .header(reqwest::header::HOST, &self.host)
            .send()
            .await
            .expect("live fetch");
        assert_eq!(response.status(), 200, "live host not serving");
        response.text().await.expect("live body")
    }
}

fn fixture_source(marker: &str) -> String {
    let original = std::fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../e2e/noite-data-fixture/index.ts"),
    )
    .expect("read fixture index.ts");
    // The fixture's default route is now the crawl's HTML evidence; swap
    // its final response for the marker page this test deploys.
    original.replace(
        "return html(homePage());",
        &format!("return new Response(\"{marker}\\n\");"),
    )
}

#[tokio::test]
#[ignore = "needs the real-wire publish-gate fixture (e2e/noite-publish-gate-fixture.sh)"]
async fn real_noite_publish_gate_allows_clean_and_keeps_old_live_on_refusal() {
    let Some(mut fixture) = setup().await else {
        return;
    };
    let deploy = fixture.grant(&["project:deploy", "project:read"]).await;
    let read = fixture.grant(&["project:read"]).await;

    // Clean v2: the real Noite-secret HMAC reaches the real Outer gate, the
    // fake Jev clears it, and the deploy activates.
    let sha2 = fixture
        .commit(&deploy, "clean v2", &fixture_source("outer gate v2"))
        .await;
    let id2 = fixture.deploy(&deploy, &sha2).await;
    let (status2, error2) = fixture.wait_deploy(&read, &id2).await;
    assert!(
        matches!(
            status2.as_str(),
            "serving" | "succeeded" | "active" | "live"
        ),
        "clean deploy must activate: {status2} {error2}"
    );
    assert!(
        fixture.live_body().await.contains("outer gate v2"),
        "clean deploy must be live"
    );
    let allow_row: Option<String> = sqlx::query_scalar(
        "SELECT verdict FROM moderation_check \
         WHERE app_id = 'app-gate' AND stage = 'gate' AND deploy_id = ?1",
    )
    .bind(&id2)
    .fetch_optional(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(
        allow_row.as_deref(),
        Some("pass"),
        "the clean v2 consultation must record an allow row for its deploy id"
    );

    // Flagged v3: the gate denies, Noite fails the deploy, v2 stays live.
    let sha3 = fixture
        .commit(
            &deploy,
            "flagged v3",
            &fixture_source("PROFANE outer gate v3"),
        )
        .await;
    let id3 = fixture.deploy(&deploy, &sha3).await;
    let (status3, error3) = fixture.wait_deploy(&read, &id3).await;
    assert!(
        matches!(status3.as_str(), "failed" | "cancelled" | "error"),
        "flagged deploy must fail: {status3} {error3}"
    );
    let deny_row: Option<String> = sqlx::query_scalar(
        "SELECT verdict FROM moderation_check \
         WHERE app_id = 'app-gate' AND stage = 'gate' AND deploy_id = ?1",
    )
    .bind(&id3)
    .fetch_optional(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(
        deny_row.as_deref(),
        Some("blocked"),
        "the flagged v3 consultation must record a deny row for its deploy id: {error3}"
    );
    assert!(
        fixture.live_body().await.contains("outer gate v2"),
        "a refused build must leave the old live version serving"
    );

    // Fail closed: with the gate listener gone, a clean build must not
    // activate under NOITE_PUBLISH_GATE_ON_ERROR=deny (the fixture armed the
    // hook with that policy after the seed).
    fixture.gate.take().expect("gate was started").abort();
    let sha4 = fixture
        .commit(
            &deploy,
            "clean v4 after gate loss",
            &fixture_source("outer gate v4"),
        )
        .await;
    let id4 = fixture.deploy(&deploy, &sha4).await;
    let (status4, error4) = fixture.wait_deploy(&read, &id4).await;
    assert!(
        matches!(status4.as_str(), "failed" | "cancelled" | "error"),
        "a transport failure must fail the deploy closed: {status4} {error4}"
    );
    assert!(
        !fixture.live_body().await.contains("outer gate v4"),
        "an unreviewed v4 must never activate"
    );
    assert!(fixture.live_body().await.contains("outer gate v2"));
}
