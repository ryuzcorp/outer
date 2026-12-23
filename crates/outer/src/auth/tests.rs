//! End-to-end auth tests: discovery, the full authorize flow, token
//! rotation, DCR, CIMD policy, OTP limits, API keys, sessions and CSRF.
//! Deterministic: codes are captured in memory, expiry is set with SQL, and
//! the only network is loopback to fake CIMD/email servers.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use crate::auth::test_support::{
    captured, test_config, test_pool, verify_and_accept_terms, REVIEW_EMAIL, REVIEW_PASSWORD,
};
use crate::auth::{self, tokens, AuthState};
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use tower::ServiceExt;

const PEER: &str = "127.0.0.1:43123";
const VERIFIER: &str = "test-verifier-0123456789abcdefghij";
const SCOPE: &str = "apps offline_access";
const RESOURCE: &str = "http://outer.localhost:8080/mcp";
const ISSUER: &str = "http://outer.localhost:8080";

fn peer(mut req: Request<Body>) -> Request<Body> {
    req.extensions_mut()
        .insert(ConnectInfo(PEER.parse::<SocketAddr>().unwrap()));
    req
}

fn form(params: &[(&str, &str)]) -> String {
    let mut out = url::form_urlencoded::Serializer::new(String::new());
    for (key, value) in params {
        out.append_pair(key, value);
    }
    out.finish()
}

async fn send(app: &Router, req: Request<Body>) -> (StatusCode, HeaderMap, String) {
    let response = app.clone().oneshot(peer(req)).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, headers, String::from_utf8(bytes.to_vec()).unwrap())
}

fn get(path: &str) -> Request<Body> {
    Request::get(path).body(Body::empty()).unwrap()
}

fn get_authed(path: &str, session: &str) -> Request<Body> {
    Request::get(path)
        .header("cookie", session)
        .body(Body::empty())
        .unwrap()
}

fn post_form(path: &str, body: &str) -> Request<Body> {
    Request::post(path)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn post_json(path: &str, body: &serde_json::Value) -> Request<Body> {
    Request::post(path)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

/// Pre-fill `count` events for one limiter bucket (the ledger is
/// `rate_limit_events(subject, action, created_at)`).
async fn fill_rate_events(
    pool: &sqlx::SqlitePool,
    subject: &str,
    action: &str,
    count: u32,
    now: i64,
) {
    for _ in 0..count {
        sqlx::query("INSERT INTO rate_limit_events (subject, action, created_at) VALUES (?, ?, ?)")
            .bind(subject)
            .bind(action)
            .bind(now)
            .execute(pool)
            .await
            .unwrap();
    }
}

/// The per-IP DCR cap (120/h in `oauth`): filling exactly this many events
/// trips the next request, which the limiter checks before recording.
const DCR_IP_TEST_LIMIT: u32 = 120;
/// The global DCR cap (300/h in `oauth`).
const DCR_GLOBAL_TEST_LIMIT: u32 = 300;

/// `Authorization: Basic` for a client id/secret pair.
fn basic(id: &str, secret: &str) -> String {
    use base64::Engine;
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{id}:{secret}"))
    )
}

/// `name="X" value="..."` out of a maud form.
fn hidden(body: &str, name: &str) -> String {
    let needle = format!(r#"name="{name}" value=""#);
    let start = body
        .find(&needle)
        .unwrap_or_else(|| panic!("{name} input missing"));
    let rest = &body[start + needle.len()..];
    rest[..rest.find('"').unwrap()].to_string()
}

fn set_session(headers: &HeaderMap) -> String {
    let value = headers
        .get_all("set-cookie")
        .iter()
        .find_map(|value| {
            let value = value.to_str().ok()?;
            value
                .starts_with("__Host-outer_sid=")
                .then(|| value.to_string())
        })
        .expect("session cookie set");
    value.split(';').next().unwrap().to_string()
}

fn raw_set_session(headers: &HeaderMap) -> String {
    headers
        .get_all("set-cookie")
        .iter()
        .find_map(|value| {
            let value = value.to_str().ok()?;
            value
                .starts_with("__Host-outer_sid=")
                .then(|| value.to_string())
        })
        .expect("session cookie set")
}

/// The client URL the Allow/Deny page navigates to (its `<meta refresh>`).
fn return_query(body: &str) -> HashMap<String, String> {
    let start = body.find("0;url=").expect("refresh target") + "0;url=".len();
    let end = start + body[start..].find('"').expect("closing quote");
    let target = body[start..end].replace("&amp;", "&");
    url::Url::parse(&target)
        .unwrap()
        .query_pairs()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect()
}

fn app_with(state: &AuthState) -> Router {
    auth::router(state.clone())
}

#[tokio::test]
async fn discovery_documents_match_the_spec() {
    let pool = test_pool().await;
    let (config, _) = test_config();
    let state = AuthState { pool, config };
    let app = app_with(&state);

    for path in [
        "/.well-known/oauth-protected-resource",
        "/.well-known/oauth-protected-resource/mcp",
    ] {
        let (status, _, body) = send(&app, get(path)).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        let doc: serde_json::Value = body.parse().unwrap();
        assert_eq!(
            doc,
            serde_json::json!({
                "resource": format!("{ISSUER}/mcp"),
                "authorization_servers": [ISSUER],
                "scopes_supported": ["apps"],
                "bearer_methods_supported": ["header"],
            })
        );
    }

    for path in [
        "/.well-known/oauth-authorization-server",
        "/.well-known/openid-configuration",
    ] {
        let (status, headers, body) = send(&app, get(path)).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert_eq!(headers.get("cache-control").unwrap(), "no-store");
        let doc: serde_json::Value = body.parse().unwrap();
        assert_eq!(
            doc,
            serde_json::json!({
                "issuer": ISSUER,
                "authorization_endpoint": format!("{ISSUER}/oauth/authorize"),
                "token_endpoint": format!("{ISSUER}/oauth/token"),
                "registration_endpoint": format!("{ISSUER}/oauth/register"),
                "revocation_endpoint": format!("{ISSUER}/oauth/revoke"),
                "response_types_supported": ["code"],
                "grant_types_supported": ["authorization_code", "refresh_token"],
                "code_challenge_methods_supported": ["S256"],
                "token_endpoint_auth_methods_supported": ["none", "client_secret_post", "client_secret_basic"],
                "client_id_metadata_document_supported": true,
                "authorization_response_iss_parameter_supported": true,
                "scopes_supported": ["apps", "offline_access"],
            })
        );
    }
}

#[tokio::test]
async fn www_authenticate_has_the_exact_lazy_auth_shape() {
    let (config, _) = test_config();
    let value = auth::www_authenticate(&config);
    assert_eq!(
        value.to_str().unwrap(),
        format!(
            "Bearer error=\"invalid_token\", error_description=\"Sign in to Outer to use this tool\", \
             resource_metadata=\"{ISSUER}/.well-known/oauth-protected-resource/mcp\", scope=\"apps\""
        )
    );
}

struct Flow {
    app: Router,
    state: AuthState,
    codes: Arc<Mutex<HashMap<String, String>>>,
}

async fn flow() -> Flow {
    let pool = test_pool().await;
    let (config, codes) = test_config();
    let state = AuthState { pool, config };
    let app = app_with(&state);
    Flow { app, state, codes }
}

/// Register a DCR client for flow tests.
async fn dcr_client(app: &Router, redirect: &str) -> String {
    let (status, _, body) = send(
        app,
        post_json(
            "/oauth/register",
            &serde_json::json!({ "redirect_uris": [redirect], "client_name": "Flow App" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body.parse::<serde_json::Value>().unwrap()["client_id"]
        .as_str()
        .unwrap()
        .to_string()
}

/// Authorize URL for a client; PKCE challenge included, state fixed.
fn authorize_url(client_id: &str, redirect_uri: &str) -> String {
    let query = form(&[
        ("response_type", "code"),
        ("client_id", client_id),
        ("redirect_uri", redirect_uri),
        ("code_challenge", &tokens::pkce_s256(VERIFIER)),
        ("code_challenge_method", "S256"),
        ("scope", SCOPE),
        ("resource", RESOURCE),
        ("state", "xyz-state"),
    ]);
    format!("/oauth/authorize?{query}")
}

/// Run the email → code → terms steps; return request id, csrf and session.
async fn sign_in(
    flow: &Flow,
    client_id: &str,
    redirect_uri: &str,
    email: &str,
) -> (String, String, String) {
    let (status, _, body) = send(&flow.app, get(&authorize_url(client_id, redirect_uri))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("Send code"));
    assert!(
        !body.to_lowercase().contains("invite")
            && !body.contains("waitlist")
            && !body.contains("closed beta"),
        "open signup shows no gate copy on the OAuth page"
    );
    let request_id = hidden(&body, "request_id");
    let csrf = hidden(&body, "csrf");

    let (status, _, body) = send(
        &flow.app,
        post_form(
            "/oauth/authorize",
            &form(&[
                ("request_id", &request_id),
                ("csrf", &csrf),
                ("step", "email"),
                ("email", email),
            ]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("6-digit code"));
    let code = captured(&flow.codes, &email.to_lowercase());

    let (status, headers, body) = send(
        &flow.app,
        post_form(
            "/oauth/authorize",
            &form(&[
                ("request_id", &request_id),
                ("csrf", &csrf),
                ("step", "code"),
                ("email", email),
                ("code", &code),
            ]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("Terms"), "first sign-in owes terms: {body}");
    let session = set_session(&headers);

    let (status, _, body) = send(
        &flow.app,
        post_form(
            "/oauth/authorize",
            &form(&[
                ("request_id", &request_id),
                ("csrf", &csrf),
                ("step", "terms"),
                ("accept", "yes"),
            ]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    (request_id, csrf, session)
}

/// Consent Allow → the redirect carries code, state and iss.
async fn allow(
    flow: &Flow,
    request_id: &str,
    csrf: &str,
    session: &str,
) -> HashMap<String, String> {
    let mut req = post_form(
        "/oauth/authorize",
        &form(&[
            ("request_id", request_id),
            ("csrf", csrf),
            ("step", "decision"),
            ("allow", "yes"),
        ]),
    );
    req.headers_mut().insert("cookie", session.parse().unwrap());
    let (status, _, body) = send(&flow.app, req).await;
    assert_eq!(status, StatusCode::OK);
    let params = return_query(&body);
    assert_eq!(params.get("state").map(String::as_str), Some("xyz-state"));
    assert_eq!(params.get("iss").map(String::as_str), Some(ISSUER));
    assert!(params.contains_key("code"));
    params
}

async fn exchange(
    flow: &Flow,
    client_id: &str,
    params: &HashMap<String, String>,
    redirect_uri: &str,
) -> serde_json::Value {
    let (status, headers, body) = send(
        &flow.app,
        post_form(
            "/oauth/token",
            &form(&[
                ("grant_type", "authorization_code"),
                ("client_id", client_id),
                ("code", &params["code"]),
                ("redirect_uri", redirect_uri),
                ("code_verifier", VERIFIER),
                ("resource", RESOURCE),
            ]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(headers.get("cache-control").unwrap(), "no-store");
    body.parse().unwrap()
}

/// Register a confidential DCR client with `client_secret_post`.
async fn confidential_client(app: &Router, redirect: &str) -> (String, String) {
    let (status, _, body) = send(
        app,
        post_json(
            "/oauth/register",
            &serde_json::json!({
                "redirect_uris": [redirect],
                "client_name": "Confidential App",
                "token_endpoint_auth_method": "client_secret_post",
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let doc: serde_json::Value = body.parse().unwrap();
    (
        doc["client_id"].as_str().unwrap().to_string(),
        doc["client_secret"].as_str().unwrap().to_string(),
    )
}

/// POST `/oauth/token` with optional extra headers (Basic authentication).
async fn token_request(
    flow: &Flow,
    body: &str,
    headers: &[(&str, &str)],
) -> (StatusCode, HeaderMap, String) {
    let mut req = post_form("/oauth/token", body);
    for (name, value) in headers {
        req.headers_mut().insert(
            axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
            value.parse().unwrap(),
        );
    }
    send(&flow.app, req).await
}

/// Redeem a code as a confidential client, presenting the secret in the form.
async fn exchange_confidential(
    flow: &Flow,
    client_id: &str,
    secret: &str,
    params: &HashMap<String, String>,
    redirect_uri: &str,
) -> serde_json::Value {
    let body = form(&[
        ("grant_type", "authorization_code"),
        ("client_id", client_id),
        ("client_secret", secret),
        ("code", &params["code"]),
        ("redirect_uri", redirect_uri),
        ("code_verifier", VERIFIER),
        ("resource", RESOURCE),
    ]);
    let (status, _, body) = token_request(flow, &body, &[]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body.parse().unwrap()
}

#[tokio::test]
async fn full_authorize_flow_mints_a_working_token() {
    let flow = flow().await;
    let redirect_uri = "https://app.example/cb";
    let client_id = dcr_client(&flow.app, redirect_uri).await;
    let (request_id, csrf, session) =
        sign_in(&flow, &client_id, redirect_uri, "ana@example.com").await;

    // DCR clients show the unverified label plus no loopback warning here.
    let (status, _, body) = send(
        &flow.app,
        post_form(
            "/oauth/authorize",
            &form(&[
                ("request_id", "x"),
                ("csrf", "y"),
                ("step", "decision"),
                ("allow", "yes"),
            ]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.contains("expired") || body.contains("Start over"));

    let params = allow(&flow, &request_id, &csrf, &session).await;
    let tokens: serde_json::Value = exchange(&flow, &client_id, &params, redirect_uri).await;
    assert_eq!(tokens["token_type"], "Bearer");
    assert_eq!(tokens["scope"], SCOPE);
    assert!(tokens["refresh_token"]
        .as_str()
        .is_some_and(|token| !token.is_empty()));

    let principal = auth::resolve_bearer(
        &flow.state.pool,
        &flow.state.config,
        tokens["access_token"].as_str().unwrap(),
    )
    .await
    .unwrap()
    .expect("access token resolves");
    assert_eq!(principal.email, "ana@example.com");
    assert!(!principal.is_admin);
    assert!(matches!(
        principal.credential,
        auth::Credential::OAuth { .. }
    ));

    // Refresh rotates: a new pair, same grant family.
    let (status, _, rotated_body) = send(
        &flow.app,
        post_form(
            "/oauth/token",
            &form(&[
                ("grant_type", "refresh_token"),
                ("client_id", &client_id),
                ("refresh_token", tokens["refresh_token"].as_str().unwrap()),
            ]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{rotated_body}");
    let rotated: serde_json::Value = rotated_body.parse().unwrap();
    assert_ne!(rotated["access_token"], tokens["access_token"]);

    // A retry with the old token inside the replay grace gets the identical
    // pair back and the grant stays live (clients retry; a retry is not
    // theft). The body is byte-identical to the rotation's answer.
    let (status, _, replay_body) = send(
        &flow.app,
        post_form(
            "/oauth/token",
            &form(&[
                ("grant_type", "refresh_token"),
                ("client_id", &client_id),
                ("refresh_token", tokens["refresh_token"].as_str().unwrap()),
            ]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{replay_body}");
    assert_eq!(replay_body, rotated_body, "replay returns the stored pair");
    assert!(
        auth::resolve_bearer(
            &flow.state.pool,
            &flow.state.config,
            rotated["access_token"].as_str().unwrap(),
        )
        .await
        .unwrap()
        .is_some(),
        "the replay did not revoke the grant"
    );

    // After the grace, the same reuse is theft: revoke the whole grant.
    sqlx::query("UPDATE oauthRefreshToken SET rotationReplayExpiresAt = 0 WHERE token = ?")
        .bind(tokens::sha256_hex(
            tokens["refresh_token"].as_str().unwrap(),
        ))
        .execute(&flow.state.pool)
        .await
        .unwrap();
    let (status, _, body) = send(
        &flow.app,
        post_form(
            "/oauth/token",
            &form(&[
                ("grant_type", "refresh_token"),
                ("client_id", &client_id),
                ("refresh_token", tokens["refresh_token"].as_str().unwrap()),
            ]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("invalid_grant"));
    for token in [
        tokens["access_token"].as_str().unwrap(),
        rotated["access_token"].as_str().unwrap(),
    ] {
        let resolved = auth::resolve_bearer(&flow.state.pool, &flow.state.config, token)
            .await
            .unwrap();
        assert!(resolved.is_none(), "revoked grant stops resolving");
    }

    // Deny redirects with error=access_denied, state and iss.
    let (request_id, csrf, session) =
        sign_in(&flow, &client_id, redirect_uri, "bob@example.com").await;
    let mut req = post_form(
        "/oauth/authorize",
        &form(&[
            ("request_id", &request_id),
            ("csrf", &csrf),
            ("step", "decision"),
            ("allow", "no"),
        ]),
    );
    req.headers_mut().insert("cookie", session.parse().unwrap());
    let (status, _, body) = send(&flow.app, req).await;
    assert_eq!(status, StatusCode::OK);
    let params = return_query(&body);
    assert_eq!(
        params.get("error").map(String::as_str),
        Some("access_denied")
    );
    assert_eq!(params.get("state").map(String::as_str), Some("xyz-state"));
    assert_eq!(params.get("iss").map(String::as_str), Some(ISSUER));
}

/// Concurrent redemption of one code mints at most one grant, and two
/// concurrent uses of one refresh token never both succeed: the loser is
/// reuse and revokes the grant (theft detection survives the race).
#[tokio::test]
async fn concurrent_code_and_refresh_reuse_cannot_double_spend() {
    let flow = flow().await;
    let redirect_uri = "https://app.example/cb";
    let client_id = dcr_client(&flow.app, redirect_uri).await;
    let (request_id, csrf, session) =
        sign_in(&flow, &client_id, redirect_uri, "ana@example.com").await;
    let params = allow(&flow, &request_id, &csrf, &session).await;
    let redeem = || {
        send(
            &flow.app,
            post_form(
                "/oauth/token",
                &form(&[
                    ("grant_type", "authorization_code"),
                    ("client_id", &client_id),
                    ("code", &params["code"]),
                    ("redirect_uri", redirect_uri),
                    ("code_verifier", VERIFIER),
                ]),
            ),
        )
    };
    let (a, b) = tokio::join!(redeem(), redeem());
    let ok: Vec<_> = [&a, &b]
        .into_iter()
        .filter(|r| r.0 == StatusCode::OK)
        .collect();
    assert_eq!(ok.len(), 1, "exactly one redemption wins: {a:?} {b:?}");
    let tokens: serde_json::Value = ok[0].2.parse().unwrap();

    let refresh = tokens["refresh_token"].as_str().unwrap().to_string();
    let use_refresh = || {
        send(
            &flow.app,
            post_form(
                "/oauth/token",
                &form(&[
                    ("grant_type", "refresh_token"),
                    ("client_id", &client_id),
                    ("refresh_token", &refresh),
                ]),
            ),
        )
    };
    let (a, b) = tokio::join!(use_refresh(), use_refresh());
    // Both succeed: the loser of the rotation gets the winner's stored pair
    // back instead of a revocation, byte for byte.
    assert_eq!(a.0, StatusCode::OK, "first refresh: {a:?}");
    assert_eq!(b.0, StatusCode::OK, "second refresh: {b:?}");
    assert_eq!(a.2, b.2, "concurrent refreshes answer the same pair");
    let rotated: serde_json::Value = a.2.parse().unwrap();
    let resolved = auth::resolve_bearer(
        &flow.state.pool,
        &flow.state.config,
        rotated["access_token"].as_str().unwrap(),
    )
    .await
    .unwrap();
    assert!(resolved.is_some(), "the race did not revoke the grant");

    // Once the grace is over, the same reuse is theft and revokes.
    sqlx::query("UPDATE oauthRefreshToken SET rotationReplayExpiresAt = 0 WHERE token = ?")
        .bind(tokens::sha256_hex(&refresh))
        .execute(&flow.state.pool)
        .await
        .unwrap();
    let (status, _, body) = use_refresh().await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("invalid_grant"));
    let resolved = auth::resolve_bearer(
        &flow.state.pool,
        &flow.state.config,
        rotated["access_token"].as_str().unwrap(),
    )
    .await
    .unwrap();
    assert!(resolved.is_none(), "reuse revoked the grant");
}

#[tokio::test]
async fn authorize_rejects_bad_params_without_redirecting() {
    let flow = flow().await;
    let client_id = dcr_client(&flow.app, "https://app.example/cb").await;

    // Wrong response_type.
    let (status, _, _) = send(&flow.app, get("/oauth/authorize?response_type=token")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // Non-S256 method.
    let (status, _, body) = send(
        &flow.app,
        get(&format!(
            "/oauth/authorize?response_type=code&client_id={client_id}&redirect_uri=https://app.example/cb&code_challenge=x&code_challenge_method=plain"
        )),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.contains("S256"));
    // Unknown client.
    let (status, _, _) = send(
        &flow.app,
        get("/oauth/authorize?response_type=code&client_id=https%3A%2F%2Funknown.example%2Fdoc&redirect_uri=https://app.example/cb&code_challenge=x&code_challenge_method=S256"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // Redirect URI the client never registered.
    let query = form(&[
        ("response_type", "code"),
        ("client_id", &client_id),
        ("redirect_uri", "https://evil.example/cb"),
        ("code_challenge", "x"),
        ("code_challenge_method", "S256"),
    ]);
    let (status, _, body) = send(&flow.app, get(&format!("/oauth/authorize?{query}"))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.contains("redirect_uri"));
    // Scope outside the fixed set.
    let query = form(&[
        ("response_type", "code"),
        ("client_id", &client_id),
        ("redirect_uri", "https://app.example/cb"),
        ("code_challenge", "x"),
        ("code_challenge_method", "S256"),
        ("scope", "apps admin"),
    ]);
    let (status, _, _) = send(&flow.app, get(&format!("/oauth/authorize?{query}"))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn codes_are_single_use_expiring_and_pkce_bound() {
    let flow = flow().await;
    let redirect_uri = "https://app.example/cb";
    let client_id = dcr_client(&flow.app, redirect_uri).await;
    let (request_id, csrf, session) =
        sign_in(&flow, &client_id, redirect_uri, "ana@example.com").await;
    let params = allow(&flow, &request_id, &csrf, &session).await;

    // Wrong PKCE verifier.
    let (status, _, body) = send(
        &flow.app,
        post_form(
            "/oauth/token",
            &form(&[
                ("grant_type", "authorization_code"),
                ("client_id", &client_id),
                ("code", &params["code"]),
                ("redirect_uri", redirect_uri),
                ("code_verifier", "wrong-verifier"),
            ]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("invalid_grant"));

    // Wrong redirect_uri.
    let (status, _, body) = send(
        &flow.app,
        post_form(
            "/oauth/token",
            &form(&[
                ("grant_type", "authorization_code"),
                ("client_id", &client_id),
                ("code", &params["code"]),
                ("redirect_uri", "https://evil.example/cb"),
                ("code_verifier", VERIFIER),
            ]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // The code above is still unused (failures don't consume... but PKCE and
    // redirect failures DO consume: single use deletes the row first). The
    // first exchange attempt deleted it, so a fresh flow is needed for the
    // success path.
    let (status, _, body) = send(
        &flow.app,
        post_form(
            "/oauth/token",
            &form(&[
                ("grant_type", "authorization_code"),
                ("client_id", &client_id),
                ("code", &params["code"]),
                ("redirect_uri", redirect_uri),
                ("code_verifier", VERIFIER),
            ]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("invalid_grant"), "single use: {body}");

    // Expired codes die too.
    let (request_id, csrf, session) =
        sign_in(&flow, &client_id, redirect_uri, "bob@example.com").await;
    let params = allow(&flow, &request_id, &csrf, &session).await;
    sqlx::query("UPDATE oauth_request SET expires_at = 0 WHERE code_hash = ?")
        .bind(auth::tokens::sha256_hex(&params["code"]))
        .execute(&flow.state.pool)
        .await
        .unwrap();
    let (status, _, body) = send(
        &flow.app,
        post_form(
            "/oauth/token",
            &form(&[
                ("grant_type", "authorization_code"),
                ("client_id", &client_id),
                ("code", &params["code"]),
                ("redirect_uri", redirect_uri),
                ("code_verifier", VERIFIER),
            ]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("invalid_grant"));
}

#[tokio::test]
async fn token_endpoint_binds_client_id() {
    let flow = flow().await;
    let redirect_uri = "https://app.example/cb";
    let client_a = dcr_client(&flow.app, redirect_uri).await;
    let client_b = dcr_client(&flow.app, redirect_uri).await;
    let (request_id, csrf, session) =
        sign_in(&flow, &client_a, redirect_uri, "ana@example.com").await;
    let params = allow(&flow, &request_id, &csrf, &session).await;
    let code = params["code"].clone();

    // Missing client_id fails closed as invalid_client and does NOT consume
    // the code: the id check runs before the row is even loaded.
    let (status, _, body) = send(
        &flow.app,
        post_form(
            "/oauth/token",
            &form(&[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", redirect_uri),
                ("code_verifier", VERIFIER),
            ]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("invalid_client"), "{body}");

    // Another client's id fails as invalid_grant and consumes the code:
    // single use survives the theft attempt.
    let (status, _, body) = send(
        &flow.app,
        post_form(
            "/oauth/token",
            &form(&[
                ("grant_type", "authorization_code"),
                ("client_id", &client_b),
                ("code", &code),
                ("redirect_uri", redirect_uri),
                ("code_verifier", VERIFIER),
            ]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("invalid_grant"), "{body}");

    // The right client now finds the code already spent.
    let (status, _, body) = send(
        &flow.app,
        post_form(
            "/oauth/token",
            &form(&[
                ("grant_type", "authorization_code"),
                ("client_id", &client_a),
                ("code", &code),
                ("redirect_uri", redirect_uri),
                ("code_verifier", VERIFIER),
            ]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("invalid_grant"), "{body}");

    // Refresh binding: a live grant for the mismatch probes.
    let (request_id, csrf, session) =
        sign_in(&flow, &client_a, redirect_uri, "bob@example.com").await;
    let params = allow(&flow, &request_id, &csrf, &session).await;
    let tokens: serde_json::Value = exchange(&flow, &client_a, &params, redirect_uri).await;
    let refresh = tokens["refresh_token"].as_str().unwrap().to_string();

    // Missing client_id: invalid_client, grant untouched.
    let (status, _, body) = send(
        &flow.app,
        post_form(
            "/oauth/token",
            &form(&[("grant_type", "refresh_token"), ("refresh_token", &refresh)]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("invalid_client"), "{body}");

    // Wrong client_id: invalid_grant, and the grant is NOT revoked — a
    // mismatched id never counts as reuse.
    let (status, _, body) = send(
        &flow.app,
        post_form(
            "/oauth/token",
            &form(&[
                ("grant_type", "refresh_token"),
                ("client_id", &client_b),
                ("refresh_token", &refresh),
            ]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("invalid_grant"), "{body}");

    // The grant survives both probes: the real client rotates fine.
    let (status, _, body) = send(
        &flow.app,
        post_form(
            "/oauth/token",
            &form(&[
                ("grant_type", "refresh_token"),
                ("client_id", &client_a),
                ("refresh_token", &refresh),
            ]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Confidential grants bind the same way: another client's id is
    // invalid_grant and never revokes, so the real client still refreshes.
    let (confidential, secret) = confidential_client(&flow.app, redirect_uri).await;
    let (request_id, csrf, session) =
        sign_in(&flow, &confidential, redirect_uri, "carol@example.com").await;
    let params = allow(&flow, &request_id, &csrf, &session).await;
    let tokens: serde_json::Value =
        exchange_confidential(&flow, &confidential, &secret, &params, redirect_uri).await;
    let refresh = tokens["refresh_token"].as_str().unwrap().to_string();
    let body = form(&[
        ("grant_type", "refresh_token"),
        ("client_id", &client_b),
        ("refresh_token", &refresh),
    ]);
    let (status, _, body) = token_request(&flow, &body, &[]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("invalid_grant"), "{body}");
    let body = form(&[
        ("grant_type", "refresh_token"),
        ("client_id", &confidential),
        ("client_secret", &secret),
        ("refresh_token", &refresh),
    ]);
    let (status, _, body) = token_request(&flow, &body, &[]).await;
    assert_eq!(status, StatusCode::OK, "grant survived the probe: {body}");
}

/// A second registration with a secret method gets a different secret and
/// stores only its hash.
#[tokio::test]
async fn dcr_confidential_registers_hashes_and_returns_secret() {
    let flow = flow().await;
    let mut seen = Vec::new();
    for method in ["client_secret_post", "client_secret_basic"] {
        for _ in 0..2 {
            let (status, headers, body) = send(
                &flow.app,
                post_json(
                    "/oauth/register",
                    &serde_json::json!({
                        "redirect_uris": ["https://app.example/cb"],
                        "token_endpoint_auth_method": method,
                    }),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "{body}");
            assert_eq!(headers.get("cache-control").unwrap(), "no-store");
            let doc: serde_json::Value = body.parse().unwrap();
            let secret = doc["client_secret"].as_str().unwrap().to_string();
            assert!(secret.starts_with("outer_cs_"), "{secret}");
            assert_eq!(doc["client_secret_expires_at"], 0);
            assert_eq!(doc["token_endpoint_auth_method"], method);
            let (stored, stored_method): (Option<String>, Option<String>) = sqlx::query_as(
                "SELECT clientSecret, tokenEndpointAuthMethod FROM oauthClient WHERE clientId = ?",
            )
            .bind(doc["client_id"].as_str().unwrap())
            .fetch_one(&flow.state.pool)
            .await
            .unwrap();
            assert_eq!(
                stored.as_deref(),
                Some(tokens::sha256_hex(&secret).as_str())
            );
            assert_eq!(stored_method.as_deref(), Some(method));
            seen.push(secret);
        }
    }
    assert_eq!(
        seen.iter().collect::<std::collections::HashSet<_>>().len(),
        seen.len(),
        "every registration mints a fresh secret"
    );
}

/// A DCR row that cannot be stored must not answer 201 with a secret the
/// client can never authenticate with.
#[tokio::test]
async fn dcr_insert_failure_is_500_and_no_secret() {
    let flow = flow().await;
    sqlx::query("DROP TABLE oauthClient")
        .execute(&flow.state.pool)
        .await
        .unwrap();
    let (status, _, body) = send(
        &flow.app,
        post_json(
            "/oauth/register",
            &serde_json::json!({
                "redirect_uris": ["https://app.example/cb"],
                "token_endpoint_auth_method": "client_secret_post",
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert!(body.contains("server_error"), "{body}");
    assert!(!body.contains("client_secret"), "{body}");
}

/// A client lookup that fails must not read as "public client": that would
/// skip the secret check for a confidential client.
#[tokio::test]
async fn client_lookup_error_fails_closed() {
    let flow = flow().await;
    let redirect_uri = "https://app.example/cb";
    let (client_id, secret) = confidential_client(&flow.app, redirect_uri).await;
    sqlx::query("DROP TABLE oauthClient")
        .execute(&flow.state.pool)
        .await
        .unwrap();
    let body = form(&[
        ("grant_type", "authorization_code"),
        ("client_id", &client_id),
        ("client_secret", &secret),
        ("code", "whatever"),
        ("redirect_uri", redirect_uri),
        ("code_verifier", VERIFIER),
    ]);
    let (status, headers, body) = token_request(&flow, &body, &[]).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert!(body.contains("server_error"), "{body}");
    assert!(!body.contains("invalid_client"), "{body}");
    assert!(headers.get("www-authenticate").is_none(), "{body}");
}

/// Confidential clients authenticate with `client_secret_post` or Basic;
/// a missing or wrong secret is 401 and never burns a code or a grant.
#[tokio::test]
async fn token_endpoint_authenticates_confidential_clients() {
    let flow = flow().await;
    let redirect_uri = "https://app.example/cb";
    let (client_id, secret) = confidential_client(&flow.app, redirect_uri).await;
    let (request_id, csrf, session) =
        sign_in(&flow, &client_id, redirect_uri, "ana@example.com").await;
    let params = allow(&flow, &request_id, &csrf, &session).await;

    // Wrong secret: 401 invalid_client, and the code is not consumed.
    let body = form(&[
        ("grant_type", "authorization_code"),
        ("client_id", &client_id),
        ("client_secret", "outer_cs_wrong"),
        ("code", &params["code"]),
        ("redirect_uri", redirect_uri),
        ("code_verifier", VERIFIER),
    ]);
    let (status, headers, body) = token_request(&flow, &body, &[]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert!(body.contains("invalid_client"), "{body}");
    assert!(!headers.contains_key("www-authenticate"));

    // The same code still redeems with the right secret (form post).
    let tokens = exchange_confidential(&flow, &client_id, &secret, &params, redirect_uri).await;
    let refresh = tokens["refresh_token"].as_str().unwrap().to_string();
    let access = tokens["access_token"].as_str().unwrap().to_string();
    assert!(
        auth::resolve_bearer(&flow.state.pool, &flow.state.config, &access)
            .await
            .unwrap()
            .is_some()
    );

    // Refresh with Basic works.
    let body = form(&[
        ("grant_type", "refresh_token"),
        ("client_id", &client_id),
        ("refresh_token", &refresh),
    ]);
    let (status, _, body) = token_request(
        &flow,
        &body,
        &[("authorization", &basic(&client_id, &secret))],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let refreshed: serde_json::Value = body.parse().unwrap();
    assert_eq!(refreshed["refresh_token"], refresh.as_str());

    // A wrong secret in the form: 401 without a Basic challenge.
    let body = form(&[
        ("grant_type", "refresh_token"),
        ("client_id", &client_id),
        ("client_secret", "outer_cs_wrong"),
        ("refresh_token", &refresh),
    ]);
    let (status, headers, body) = token_request(&flow, &body, &[]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert!(body.contains("invalid_client"), "{body}");
    assert!(!headers.contains_key("www-authenticate"));

    // A wrong secret in Basic: 401 with the Basic challenge.
    let body = form(&[
        ("grant_type", "refresh_token"),
        ("client_id", &client_id),
        ("refresh_token", &refresh),
    ]);
    let (status, headers, body) = token_request(
        &flow,
        &body,
        &[("authorization", &basic(&client_id, "outer_cs_wrong"))],
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(
        headers.get("www-authenticate").unwrap(),
        "Basic realm=\"outer\""
    );

    // No secret at all: 401 (a confidential client must present one).
    let body = form(&[
        ("grant_type", "refresh_token"),
        ("client_id", &client_id),
        ("refresh_token", &refresh),
    ]);
    let (status, _, body) = token_request(&flow, &body, &[]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert!(body.contains("invalid_client"), "{body}");

    // Only Basic without a form client_id also authenticates.
    let body = form(&[("grant_type", "refresh_token"), ("refresh_token", &refresh)]);
    let (status, _, body) = token_request(
        &flow,
        &body,
        &[("authorization", &basic(&client_id, &secret))],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // RFC 6749 §2.3.1: Basic credentials are form-urlencoded. `%2D` decodes
    // to `-`, which is not in the secret, so this must fail…
    let encoded_wrong = format!("Basic {}", {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.encode(format!("{client_id}:outer_cs%2Dwrong"))
    });
    let body = form(&[("grant_type", "refresh_token"), ("refresh_token", &refresh)]);
    let (status, _, body) = token_request(&flow, &body, &[("authorization", &encoded_wrong)]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    // …while percent-encoding the real secret's prefix still authenticates.
    let encoded_secret = format!("outer%5Fcs%5F{}", &secret["outer_cs_".len()..]);
    let body = form(&[("grant_type", "refresh_token"), ("refresh_token", &refresh)]);
    let (status, _, body) = token_request(
        &flow,
        &body,
        &[("authorization", &basic(&client_id, &encoded_secret))],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // None of those failures revoked the grant.
    assert!(
        auth::resolve_bearer(&flow.state.pool, &flow.state.config, &access)
            .await
            .unwrap()
            .is_some(),
        "a secret failure never revokes"
    );
}

/// Public clients keep working against clients that send a secret or a
/// Basic header anyway (the pre-L-11 compatibility promise).
#[tokio::test]
async fn public_clients_ignore_secrets_and_basic() {
    let flow = flow().await;
    let redirect_uri = "https://app.example/cb";
    let client_id = dcr_client(&flow.app, redirect_uri).await;

    let (request_id, csrf, session) =
        sign_in(&flow, &client_id, redirect_uri, "ana@example.com").await;
    let params = allow(&flow, &request_id, &csrf, &session).await;
    let body = form(&[
        ("grant_type", "authorization_code"),
        ("client_id", &client_id),
        ("client_secret", "garbage"),
        ("code", &params["code"]),
        ("redirect_uri", redirect_uri),
        ("code_verifier", VERIFIER),
    ]);
    let (status, _, body) = token_request(&flow, &body, &[]).await;
    assert_eq!(status, StatusCode::OK, "form secret ignored: {body}");

    let (request_id, csrf, session) =
        sign_in(&flow, &client_id, redirect_uri, "bob@example.com").await;
    let params = allow(&flow, &request_id, &csrf, &session).await;
    let body = form(&[
        ("grant_type", "authorization_code"),
        ("client_id", &client_id),
        ("code", &params["code"]),
        ("redirect_uri", redirect_uri),
        ("code_verifier", VERIFIER),
    ]);
    let (status, _, body) =
        token_request(&flow, &body, &[("authorization", &basic(&client_id, ""))]).await;
    assert_eq!(status, StatusCode::OK, "empty Basic secret ignored: {body}");
}

/// CIMD clients are public whatever a caller presents: refresh rotates with
/// the replay grace, never slides (a shared document URL cannot carry a
/// per-instance secret).
#[tokio::test]
async fn cimd_clients_are_always_public() {
    let flow = flow().await;
    let (base, _server) = fake_cimd().await;
    let client_id = format!("{base}/good");
    let redirect_uri = "http://127.0.0.1:9/cb";
    let (request_id, csrf, session) =
        sign_in(&flow, &client_id, redirect_uri, "ana@example.com").await;
    let params = allow(&flow, &request_id, &csrf, &session).await;

    // A Basic header with a made-up secret is ignored.
    let body = form(&[
        ("grant_type", "authorization_code"),
        ("client_id", &client_id),
        ("code", &params["code"]),
        ("redirect_uri", redirect_uri),
        ("code_verifier", VERIFIER),
        ("resource", RESOURCE),
    ]);
    let (status, _, body) = token_request(
        &flow,
        &body,
        &[("authorization", &basic(&client_id, "not-a-secret"))],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let tokens: serde_json::Value = body.parse().unwrap();
    let refresh = tokens["refresh_token"].as_str().unwrap().to_string();

    // Rotated, not slid: a new refresh token, and the old row is marked.
    let body = form(&[
        ("grant_type", "refresh_token"),
        ("client_id", &client_id),
        ("refresh_token", &refresh),
    ]);
    let (status, _, rotated_body) = token_request(&flow, &body, &[]).await;
    assert_eq!(status, StatusCode::OK, "{rotated_body}");
    let rotated: serde_json::Value = rotated_body.parse().unwrap();
    assert_ne!(rotated["refresh_token"], refresh.as_str());
    let (rotated_at,): (Option<i64>,) =
        sqlx::query_as("SELECT rotatedAt FROM oauthRefreshToken WHERE token = ?")
            .bind(tokens::sha256_hex(&refresh))
            .fetch_one(&flow.state.pool)
            .await
            .unwrap();
    assert!(rotated_at.is_some(), "a public refresh rotates");

    // Inside the grace the old token replays the identical pair.
    let (status, _, replay) = token_request(&flow, &body, &[]).await;
    assert_eq!(status, StatusCode::OK, "{replay}");
    assert_eq!(replay, rotated_body);

    // Past the grace it is theft.
    sqlx::query("UPDATE oauthRefreshToken SET rotationReplayExpiresAt = 0 WHERE token = ?")
        .bind(tokens::sha256_hex(&refresh))
        .execute(&flow.state.pool)
        .await
        .unwrap();
    let (status, _, body) = token_request(&flow, &body, &[]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("invalid_grant"));
    assert!(
        auth::resolve_bearer(
            &flow.state.pool,
            &flow.state.config,
            rotated["access_token"].as_str().unwrap(),
        )
        .await
        .unwrap()
        .is_none(),
        "reuse past the grace revokes the grant"
    );
}

/// Confidential refreshes never rotate: the same token keeps working, its
/// expiry slides forward, and each use mints a fresh access token.
#[tokio::test]
async fn confidential_refresh_does_not_rotate_but_slides() {
    let flow = flow().await;
    let redirect_uri = "https://app.example/cb";
    let (client_id, secret) = confidential_client(&flow.app, redirect_uri).await;
    let (request_id, csrf, session) =
        sign_in(&flow, &client_id, redirect_uri, "ana@example.com").await;
    let params = allow(&flow, &request_id, &csrf, &session).await;
    let tokens = exchange_confidential(&flow, &client_id, &secret, &params, redirect_uri).await;
    let refresh = tokens["refresh_token"].as_str().unwrap().to_string();
    let hash = tokens::sha256_hex(&refresh);

    let body = form(&[
        ("grant_type", "refresh_token"),
        ("client_id", &client_id),
        ("client_secret", &secret),
        ("refresh_token", &refresh),
    ]);
    let (status, _, first) = token_request(&flow, &body, &[]).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let first: serde_json::Value = first.parse().unwrap();
    let (rotated_at, expires_first): (Option<i64>, Option<i64>) =
        sqlx::query_as("SELECT rotatedAt, expiresAt FROM oauthRefreshToken WHERE token = ?")
            .bind(&hash)
            .fetch_one(&flow.state.pool)
            .await
            .unwrap();
    assert!(
        rotated_at.is_none(),
        "a confidential refresh does not rotate"
    );
    assert_eq!(first["refresh_token"], refresh.as_str());

    let (status, _, second) = token_request(&flow, &body, &[]).await;
    assert_eq!(status, StatusCode::OK, "{second}");
    let second: serde_json::Value = second.parse().unwrap();
    assert_eq!(second["refresh_token"], refresh.as_str());
    assert_ne!(first["access_token"], second["access_token"]);
    let expires_second: Option<i64> =
        sqlx::query_scalar("SELECT expiresAt FROM oauthRefreshToken WHERE token = ?")
            .bind(&hash)
            .fetch_one(&flow.state.pool)
            .await
            .unwrap();
    assert!(
        expires_second > expires_first,
        "each use slides the expiry: {expires_first:?} -> {expires_second:?}"
    );
    for token in [
        first["access_token"].as_str().unwrap(),
        second["access_token"].as_str().unwrap(),
    ] {
        assert!(
            auth::resolve_bearer(&flow.state.pool, &flow.state.config, token)
                .await
                .unwrap()
                .is_some()
        );
    }

    // Revoking the connection kills the still-valid refresh token.
    let principal = auth::resolve_bearer(
        &flow.state.pool,
        &flow.state.config,
        second["access_token"].as_str().unwrap(),
    )
    .await
    .unwrap()
    .unwrap();
    let grant_id = match &principal.credential {
        auth::Credential::OAuth { grant_id } => grant_id.clone(),
        _ => panic!("expected an OAuth grant"),
    };
    assert!(
        auth::revoke_connection(&flow.state.pool, &principal.account_id, &grant_id)
            .await
            .unwrap()
    );
    let (status, _, body) = token_request(&flow, &body, &[]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("invalid_grant"), "{body}");
}

/// A narrow `scope` on a confidential refresh narrows the row, so a later
/// refresh cannot widen it back.
#[tokio::test]
async fn confidential_scope_narrowing_persists() {
    let flow = flow().await;
    let redirect_uri = "https://app.example/cb";
    let (client_id, secret) = confidential_client(&flow.app, redirect_uri).await;
    let (request_id, csrf, session) =
        sign_in(&flow, &client_id, redirect_uri, "ana@example.com").await;
    let params = allow(&flow, &request_id, &csrf, &session).await;
    let tokens = exchange_confidential(&flow, &client_id, &secret, &params, redirect_uri).await;
    let refresh = tokens["refresh_token"].as_str().unwrap().to_string();

    let body = form(&[
        ("grant_type", "refresh_token"),
        ("client_id", &client_id),
        ("client_secret", &secret),
        ("refresh_token", &refresh),
        ("scope", "apps"),
    ]);
    let (status, _, body) = token_request(&flow, &body, &[]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let narrowed: serde_json::Value = body.parse().unwrap();
    assert_eq!(narrowed["scope"], "apps");

    let body = form(&[
        ("grant_type", "refresh_token"),
        ("client_id", &client_id),
        ("client_secret", &secret),
        ("refresh_token", &refresh),
        ("scope", "apps offline_access"),
    ]);
    let (status, _, body) = token_request(&flow, &body, &[]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("invalid_scope"), "{body}");
}

/// The authorize page has its own per-IP budget: over it, a 429 page with
/// `retry-after`, and no `oauth_request` row is created.
#[tokio::test]
async fn authorize_is_rate_limited() {
    let flow = flow().await;
    let client_id = dcr_client(&flow.app, "https://app.example/cb").await;
    sqlx::query("DELETE FROM rate_limit_events")
        .execute(&flow.state.pool)
        .await
        .unwrap();
    fill_rate_events(
        &flow.state.pool,
        "ip:127.0.0.1",
        "oauth_authorize",
        120,
        auth::now_ms(),
    )
    .await;
    let (status, headers, body) = send(
        &flow.app,
        get(&authorize_url(&client_id, "https://app.example/cb")),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert!(headers.contains_key("retry-after"));
    assert_eq!(headers.get("cache-control").unwrap(), "no-store");
    assert!(body.contains("Too many attempts"), "{body}");
    let (requests,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM oauth_request")
        .fetch_one(&flow.state.pool)
        .await
        .unwrap();
    assert_eq!(requests, 0, "a rate-limited GET inserts no request row");
}

/// `oauth-client add` creates a confidential client (the Gemini-style
/// out-of-band registration): it completes the full flow with Basic and
/// gets non-rotating refreshes. Its Google-run redirect is accepted at
/// registration and at authorize, and the stale-DCR prune keeps it.
#[tokio::test]
async fn operator_client_completes_the_flow_with_basic() {
    use crate::auth::oauth;
    let flow = flow().await;
    let redirect_uri = "https://oauth-redirect.googleusercontent.com/r/outer-project";
    let (client_id, secret) = oauth::add_operator_client(
        &flow.state.pool,
        "Gemini",
        &[redirect_uri.to_string()],
        "client_secret_basic",
    )
    .await
    .unwrap();
    assert!(client_id.starts_with("dcr_"));
    assert!(secret.starts_with("outer_cs_"));
    let (stored, method, verified): (Option<String>, Option<String>, i64) = sqlx::query_as(
        "SELECT clientSecret, tokenEndpointAuthMethod, verified FROM oauthClient WHERE clientId = ?",
    )
    .bind(&client_id)
    .fetch_one(&flow.state.pool)
    .await
    .unwrap();
    assert_eq!(
        stored.as_deref(),
        Some(tokens::sha256_hex(&secret).as_str())
    );
    assert_eq!(method.as_deref(), Some("client_secret_basic"));
    assert_eq!(verified, 1);

    let (request_id, csrf, session) =
        sign_in(&flow, &client_id, redirect_uri, "ana@example.com").await;
    let params = allow(&flow, &request_id, &csrf, &session).await;

    let body = form(&[
        ("grant_type", "authorization_code"),
        ("client_id", &client_id),
        ("code", &params["code"]),
        ("redirect_uri", redirect_uri),
        ("code_verifier", VERIFIER),
        ("resource", RESOURCE),
    ]);
    let (status, _, body) = token_request(
        &flow,
        &body,
        &[("authorization", &basic(&client_id, &secret))],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let tokens: serde_json::Value = body.parse().unwrap();
    let refresh = tokens["refresh_token"].as_str().unwrap().to_string();

    // Non-rotating: the same token twice, each time a new access token.
    let body = form(&[("grant_type", "refresh_token"), ("refresh_token", &refresh)]);
    for _ in 0..2 {
        let (status, _, body) = token_request(
            &flow,
            &body,
            &[("authorization", &basic(&client_id, &secret))],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let refreshed: serde_json::Value = body.parse().unwrap();
        assert_eq!(refreshed["refresh_token"], refresh.as_str());
        assert!(auth::resolve_bearer(
            &flow.state.pool,
            &flow.state.config,
            refreshed["access_token"].as_str().unwrap(),
        )
        .await
        .unwrap()
        .is_some());
    }
    let (rotated_at,): (Option<i64>,) =
        sqlx::query_as("SELECT rotatedAt FROM oauthRefreshToken WHERE token = ?")
            .bind(tokens::sha256_hex(&refresh))
            .fetch_one(&flow.state.pool)
            .await
            .unwrap();
    assert!(rotated_at.is_none(), "operator clients never rotate");

    // The stale-DCR prune runs 30 days later and must keep the operator row
    // even though it never paid for a token (DCR rows would be deleted).
    sqlx::query("UPDATE oauthClient SET lastTokenAt = NULL WHERE clientId = ?")
        .bind(&client_id)
        .execute(&flow.state.pool)
        .await
        .unwrap();
    let (_requests, _tokens, pruned) =
        oauth::prune_expired(&flow.state.pool, auth::now_ms() + 31 * 86_400_000)
            .await
            .unwrap();
    assert_eq!(pruned, 0, "operator clients are exempt from the prune");
    let (kept,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM oauthClient WHERE clientId = ?")
        .bind(&client_id)
        .fetch_one(&flow.state.pool)
        .await
        .unwrap();
    assert_eq!(kept, 1);
}

/// Two concurrent refreshes of one token both answer the same pair (the
/// loser replays the winner's response), and once the consent is revoked
/// nothing from the family authenticates — not even a token planted
/// directly on the revoked row (`resolve_bearer` joins `revokedAt IS NULL`,
/// the second barrier behind the rotation transaction).
#[tokio::test]
async fn refresh_race_and_revocation_leave_no_survivors() {
    let flow = flow().await;
    let redirect_uri = "https://app.example/cb";
    let client_id = dcr_client(&flow.app, redirect_uri).await;
    let (request_id, csrf, session) =
        sign_in(&flow, &client_id, redirect_uri, "ana@example.com").await;
    let params = allow(&flow, &request_id, &csrf, &session).await;
    let tokens: serde_json::Value = exchange(&flow, &client_id, &params, redirect_uri).await;
    let first_access = tokens["access_token"].as_str().unwrap().to_string();
    let refresh = tokens["refresh_token"].as_str().unwrap().to_string();
    let principal = auth::resolve_bearer(&flow.state.pool, &flow.state.config, &first_access)
        .await
        .unwrap()
        .expect("fresh access resolves");
    let grant_id = match &principal.credential {
        auth::Credential::OAuth { grant_id } => grant_id.clone(),
        _ => panic!("expected an OAuth grant"),
    };

    // Race the same refresh twice: at most one rotation commits.
    let use_refresh = || {
        send(
            &flow.app,
            post_form(
                "/oauth/token",
                &form(&[
                    ("grant_type", "refresh_token"),
                    ("client_id", &client_id),
                    ("refresh_token", &refresh),
                ]),
            ),
        )
    };
    let (a, b) = tokio::join!(use_refresh(), use_refresh());
    // Both succeed with the identical pair: the loser replays the winner's
    // stored response, so a client retry never revokes the grant.
    assert_eq!(a.0, StatusCode::OK, "first refresh: {a:?}");
    assert_eq!(b.0, StatusCode::OK, "second refresh: {b:?}");
    assert_eq!(a.2, b.2, "concurrent refreshes answer the same pair");
    let won: serde_json::Value = a.2.parse().unwrap();
    let family = vec![
        first_access.clone(),
        won["access_token"].as_str().unwrap().to_string(),
    ];

    // Explicit revocation wipes the family: no survivor authenticates, the
    // refresh is dead, and the token rows are gone.
    assert!(
        auth::revoke_connection(&flow.state.pool, &principal.account_id, &grant_id)
            .await
            .unwrap()
    );
    for token in &family {
        assert!(
            auth::resolve_bearer(&flow.state.pool, &flow.state.config, token)
                .await
                .unwrap()
                .is_none(),
            "revoked consent stops resolving"
        );
    }
    let (status, _, body) = send(
        &flow.app,
        post_form(
            "/oauth/token",
            &form(&[
                ("grant_type", "refresh_token"),
                ("client_id", &client_id),
                ("refresh_token", &refresh),
            ]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("invalid_grant"), "{body}");
    let (left,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM oauthAccessToken WHERE referenceId = ?")
            .bind(&grant_id)
            .fetch_one(&flow.state.pool)
            .await
            .unwrap();
    assert_eq!(left, 0, "revocation deletes the family's tokens");

    // Even a token minted behind the revocation's back (the rotation-race
    // shape: committed onto a revoked consent) cannot authenticate: the
    // `revokedAt IS NULL` join blocks it.
    let (planted, planted_hash) = auth::tokens::new_access_token();
    sqlx::query(
        "INSERT INTO oauthAccessToken (id, token, clientId, userId, referenceId, scopes, expiresAt, createdAt) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(auth::tokens::new_id())
    .bind(&planted_hash)
    .bind(&client_id)
    .bind(&principal.account_id)
    .bind(&grant_id)
    .bind("apps offline_access")
    .bind(auth::now_ms() + 3_600_000)
    .bind(auth::now_ms())
    .execute(&flow.state.pool)
    .await
    .unwrap();
    assert!(
        auth::resolve_bearer(&flow.state.pool, &flow.state.config, &planted)
            .await
            .unwrap()
            .is_none(),
        "token on a revoked consent does not resolve"
    );
}
/// Banned users fail closed at both grant types; an expired temporary ban
/// does not. The access token stops resolving while banned, and deleting
/// the user kills the grant (the join finds no row: `invalid_grant`).
#[tokio::test]
async fn banned_users_cannot_redeem_or_refresh() {
    let flow = flow().await;
    let redirect_uri = "https://app.example/cb";
    let client_id = dcr_client(&flow.app, redirect_uri).await;
    // A live grant for the refresh probes, minted before the ban.
    let (request_id, csrf, session) =
        sign_in(&flow, &client_id, redirect_uri, "bob@example.com").await;
    let params = allow(&flow, &request_id, &csrf, &session).await;
    let tokens: serde_json::Value = exchange(&flow, &client_id, &params, redirect_uri).await;
    let access = tokens["access_token"].as_str().unwrap().to_string();
    let mut refresh = tokens["refresh_token"].as_str().unwrap().to_string();
    fn refresh_post(client_id: &str, refresh: &str) -> Request<Body> {
        post_form(
            "/oauth/token",
            &form(&[
                ("grant_type", "refresh_token"),
                ("client_id", client_id),
                ("refresh_token", refresh),
            ]),
        )
    }

    sqlx::query("UPDATE user SET banned = 1 WHERE email = 'bob@example.com'")
        .execute(&flow.state.pool)
        .await
        .unwrap();
    let (status, _, body) = send(&flow.app, refresh_post(&client_id, &refresh)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("invalid_grant"), "{body}");
    assert!(
        auth::resolve_bearer(&flow.state.pool, &flow.state.config, &access)
            .await
            .unwrap()
            .is_none(),
        "banned user's access token stops resolving"
    );

    // An expired temporary ban no longer counts: rotation works again.
    sqlx::query("UPDATE user SET banExpires = 0 WHERE email = 'bob@example.com'")
        .execute(&flow.state.pool)
        .await
        .unwrap();
    let (status, _, body) = send(&flow.app, refresh_post(&client_id, &refresh)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    refresh = body.parse::<serde_json::Value>().unwrap()["refresh_token"]
        .as_str()
        .unwrap()
        .to_string();

    // An active temporary ban fails again.
    sqlx::query("UPDATE user SET banExpires = 9999999999999 WHERE email = 'bob@example.com'")
        .execute(&flow.state.pool)
        .await
        .unwrap();
    let (status, _, body) = send(&flow.app, refresh_post(&client_id, &refresh)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("invalid_grant"), "{body}");

    // A deleted user is an unknown grant: the join finds no row.
    sqlx::query("DELETE FROM user WHERE email = 'bob@example.com'")
        .execute(&flow.state.pool)
        .await
        .unwrap();
    let (status, _, body) = send(&flow.app, refresh_post(&client_id, &refresh)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("invalid_grant"), "{body}");

    // Code redemption fails closed for banned users too.
    // Fresh code for ana, banned before redeeming:
    let (request_id, csrf, session) =
        sign_in(&flow, &client_id, redirect_uri, "ana@example.com").await;
    let params = allow(&flow, &request_id, &csrf, &session).await;
    sqlx::query("UPDATE user SET banned = 1, banExpires = NULL WHERE email = 'ana@example.com'")
        .execute(&flow.state.pool)
        .await
        .unwrap();
    let (status, _, body) = send(
        &flow.app,
        post_form(
            "/oauth/token",
            &form(&[
                ("grant_type", "authorization_code"),
                ("client_id", &client_id),
                ("code", &params["code"]),
                ("redirect_uri", redirect_uri),
                ("code_verifier", VERIFIER),
            ]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("invalid_grant"), "{body}");
}

/// `apikey.expiresAt` is enforced and the token `revoked` flag is honored:
/// expired keys and revoked-flagged access tokens do not resolve, live ones
/// do.
#[tokio::test]
async fn bearer_rejects_expired_keys_and_revoked_tokens() {
    let flow = flow().await;
    let redirect_uri = "https://app.example/cb";
    let client_id = dcr_client(&flow.app, redirect_uri).await;
    let (request_id, csrf, session) =
        sign_in(&flow, &client_id, redirect_uri, "ana@example.com").await;
    let params = allow(&flow, &request_id, &csrf, &session).await;
    let tokens: serde_json::Value = exchange(&flow, &client_id, &params, redirect_uri).await;
    let access = tokens["access_token"].as_str().unwrap().to_string();
    let principal = auth::resolve_bearer(&flow.state.pool, &flow.state.config, &access)
        .await
        .unwrap()
        .expect("fresh access resolves");
    let access_hash = auth::tokens::sha256_hex(&access);

    // A set `revoked` flag blocks the access token; clearing it restores it.
    sqlx::query("UPDATE oauthAccessToken SET revoked = 1 WHERE token = ?")
        .bind(&access_hash)
        .execute(&flow.state.pool)
        .await
        .unwrap();
    assert!(
        auth::resolve_bearer(&flow.state.pool, &flow.state.config, &access)
            .await
            .unwrap()
            .is_none(),
        "revoked-flagged access token does not resolve"
    );
    sqlx::query("UPDATE oauthAccessToken SET revoked = 0 WHERE token = ?")
        .bind(&access_hash)
        .execute(&flow.state.pool)
        .await
        .unwrap();
    assert!(
        auth::resolve_bearer(&flow.state.pool, &flow.state.config, &access)
            .await
            .unwrap()
            .is_some(),
        "unflagged access token resolves again"
    );

    // API keys: no expiry resolves, a past expiry does not, a future one
    // does.
    let created = auth::create_api_key(&flow.state.pool, &principal.account_id, None)
        .await
        .unwrap();
    let key_hash = auth::tokens::sha256_hex(&created.key);
    assert!(
        auth::resolve_bearer(&flow.state.pool, &flow.state.config, &created.key)
            .await
            .unwrap()
            .is_some(),
        "unexpiring key resolves"
    );
    sqlx::query("UPDATE apikey SET expiresAt = 0 WHERE key = ?")
        .bind(&key_hash)
        .execute(&flow.state.pool)
        .await
        .unwrap();
    assert!(
        auth::resolve_bearer(&flow.state.pool, &flow.state.config, &created.key)
            .await
            .unwrap()
            .is_none(),
        "expired key does not resolve"
    );
    sqlx::query("UPDATE apikey SET expiresAt = 9999999999999 WHERE key = ?")
        .bind(&key_hash)
        .execute(&flow.state.pool)
        .await
        .unwrap();
    assert!(
        auth::resolve_bearer(&flow.state.pool, &flow.state.config, &created.key)
            .await
            .unwrap()
            .is_some(),
        "unexpired key resolves"
    );
}

/// The token request cannot change the authorize request's resource (RFC
/// 8707): omitting it binds the stored value, sending anything else —
/// including the server default over a non-default stored value — fails
/// with `invalid_target`.
#[tokio::test]
async fn token_resource_must_match_authorize_request() {
    let flow = flow().await;
    let redirect_uri = "https://app.example/cb";
    let client_id = dcr_client(&flow.app, redirect_uri).await;
    // Four distinct users up front: account creation is limited to 3/day
    // per IP, and the OTP flow enforces it.
    for n in 1..=4u32 {
        sqlx::query(
            "INSERT INTO user (id, email, emailVerified, lastActiveAt, createdAt, updatedAt) \
             VALUES (?, ?, 1, 0, 0, 0)",
        )
        .bind(format!("user-{n}"))
        .bind(format!("ana{n}@example.com"))
        .execute(&flow.state.pool)
        .await
        .unwrap();
    }
    async fn mint_code(flow: &Flow, client_id: &str, redirect_uri: &str, n: u32) -> String {
        let email = format!("ana{n}@example.com");
        let (request_id, csrf, session) = sign_in(flow, client_id, redirect_uri, &email).await;
        allow(flow, &request_id, &csrf, &session).await["code"].clone()
    }
    let redeem = |code: &str, resource: Option<&str>| {
        let mut pairs = vec![
            ("grant_type", "authorization_code"),
            ("client_id", client_id.as_str()),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("code_verifier", VERIFIER),
        ];
        if let Some(resource) = resource {
            pairs.push(("resource", resource));
        }
        send(&flow.app, post_form("/oauth/token", &form(&pairs)))
    };

    // A resource the authorize request never saw is rejected.
    let code = mint_code(&flow, &client_id, redirect_uri, 1).await;
    let (status, _, body) = redeem(&code, Some("https://other.example/mcp")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("invalid_target"), "{body}");

    // Omitting it binds the stored value and succeeds.
    let code = mint_code(&flow, &client_id, redirect_uri, 2).await;
    let (status, _, body) = redeem(&code, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Stored non-default + server default sent: a downgrade, rejected. (The
    // authorize page only issues the default, so plant the foreign shape
    // directly.)
    const FOREIGN: &str = "https://foreign.example/mcp";
    let code = mint_code(&flow, &client_id, redirect_uri, 3).await;
    sqlx::query("UPDATE oauth_request SET resource = ? WHERE code_hash = ?")
        .bind(FOREIGN)
        .bind(auth::tokens::sha256_hex(&code))
        .execute(&flow.state.pool)
        .await
        .unwrap();
    let (status, _, body) = redeem(&code, Some(RESOURCE)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("invalid_target"), "{body}");

    // The matching stored value succeeds and the grant carries it.
    let code = mint_code(&flow, &client_id, redirect_uri, 4).await;
    sqlx::query("UPDATE oauth_request SET resource = ? WHERE code_hash = ?")
        .bind(FOREIGN)
        .bind(auth::tokens::sha256_hex(&code))
        .execute(&flow.state.pool)
        .await
        .unwrap();
    let (status, _, body) = redeem(&code, Some(FOREIGN)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let issued: serde_json::Value = body.parse().unwrap();
    let (resources,): (Option<String>,) =
        sqlx::query_as("SELECT resources FROM oauthConsent WHERE resources = ?")
            .bind(FOREIGN)
            .fetch_one(&flow.state.pool)
            .await
            .unwrap();
    assert_eq!(resources.as_deref(), Some(FOREIGN));

    // A token for another resource opens nothing here, even though this
    // server issued it and knows no such resource (any more).
    let principal = auth::resolve_bearer(
        &flow.state.pool,
        &flow.state.config,
        issued["access_token"].as_str().unwrap(),
    )
    .await
    .unwrap();
    assert!(principal.is_none());
}

#[tokio::test]
async fn dcr_validates_and_rate_limits() {
    let flow = flow().await;
    // Plain http to a remote host, script URLs and garbage are refused.
    for redirect in ["http://app.example/cb", "javascript:alert(1)", "not-a-url"] {
        let (status, _, body) = send(
            &flow.app,
            post_json(
                "/oauth/register",
                &serde_json::json!({ "redirect_uris": [redirect] }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{redirect}: {body}");
    }
    // Desktop apps register their own scheme (RFC 8252), e.g. Cursor.
    let (status, _, body) = send(
        &flow.app,
        post_json(
            "/oauth/register",
            &serde_json::json!({ "redirect_uris": ["cursor://anysphere.cursor-retrieval/oauth/user-outer/callback"] }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    // A directory that registers with a secret method gets one (hash only
    // stored); the answer echoes the method it actually registered.
    let (status, headers, body) = send(
        &flow.app,
        post_json(
            "/oauth/register",
            &serde_json::json!({ "redirect_uris": ["https://app.example/cb"], "token_endpoint_auth_method": "client_secret_basic" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(headers.get("cache-control").unwrap(), "no-store");
    let registered: serde_json::Value = body.parse().unwrap();
    assert_eq!(
        registered["token_endpoint_auth_method"],
        "client_secret_basic"
    );
    assert_eq!(registered["client_secret_expires_at"], 0);
    let secret = registered["client_secret"].as_str().unwrap();
    assert!(secret.starts_with("outer_cs_"), "{secret}");
    let (stored, method): (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT clientSecret, tokenEndpointAuthMethod FROM oauthClient WHERE clientId = ?",
    )
    .bind(registered["client_id"].as_str().unwrap())
    .fetch_one(&flow.state.pool)
    .await
    .unwrap();
    assert_eq!(stored.as_deref(), Some(tokens::sha256_hex(secret).as_str()));
    assert_ne!(stored.as_deref(), Some(secret), "only the hash is stored");
    assert_eq!(method.as_deref(), Some("client_secret_basic"));

    // An unsupported method falls back to `none` instead of locking the
    // client out, and carries no `client_secret`.
    let (status, _, body) = send(
        &flow.app,
        post_json(
            "/oauth/register",
            &serde_json::json!({ "redirect_uris": ["https://app.example/cb"], "token_endpoint_auth_method": "private_key_jwt" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let registered: serde_json::Value = body.parse().unwrap();
    assert_eq!(registered["token_endpoint_auth_method"], "none");
    assert!(registered.get("client_secret").is_none(), "{registered}");

    // No method at all: a public client.
    let (status, _, body) = send(
        &flow.app,
        post_json(
            "/oauth/register",
            &serde_json::json!({ "redirect_uris": ["https://app.example/cb"] }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let registered: serde_json::Value = body.parse().unwrap();
    assert_eq!(registered["token_endpoint_auth_method"], "none");
    assert!(registered.get("client_secret").is_none(), "{registered}");

    // Loopback http is fine.
    let (status, _, _) = send(
        &flow.app,
        post_json(
            "/oauth/register",
            &serde_json::json!({ "redirect_uris": ["http://localhost:43123/cb"] }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    // Gemini registers a Google-run redirect host; the shared rules accept it.
    let (status, _, body) = send(
        &flow.app,
        post_json(
            "/oauth/register",
            &serde_json::json!({ "redirect_uris": ["https://oauth-redirect.googleusercontent.com/r/outer-project"] }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    // Per-IP budget: 120/h. A full hour already spent trips the next call.
    sqlx::query("DELETE FROM rate_limit_events")
        .execute(&flow.state.pool)
        .await
        .unwrap();
    fill_rate_events(
        &flow.state.pool,
        "ip:127.0.0.1",
        "dcr_register",
        DCR_IP_TEST_LIMIT,
        auth::now_ms(),
    )
    .await;
    let (status, headers, body) = send(
        &flow.app,
        post_json(
            "/oauth/register",
            &serde_json::json!({ "redirect_uris": ["https://app.example/cb"] }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert!(headers.contains_key("retry-after"));

    // Global budget: 300/h, independent of the address (provider egress).
    sqlx::query("DELETE FROM rate_limit_events")
        .execute(&flow.state.pool)
        .await
        .unwrap();
    fill_rate_events(
        &flow.state.pool,
        "global",
        "dcr_register",
        DCR_GLOBAL_TEST_LIMIT,
        auth::now_ms(),
    )
    .await;
    let (status, headers, body) = send(
        &flow.app,
        post_json(
            "/oauth/register",
            &serde_json::json!({ "redirect_uris": ["https://app.example/cb"] }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert!(headers.contains_key("retry-after"));
}
#[tokio::test]
async fn otp_attempts_expiry_and_limits() {
    let pool = test_pool().await;
    let (config, codes) = test_config();
    let state = AuthState {
        pool: pool.clone(),
        config,
    };

    // Five wrong codes burn the row.
    auth::send_code(&pool, &state.config, "ana@example.com", None)
        .await
        .unwrap();
    for _ in 0..5 {
        let err = auth::verify_code_core(&pool, &state.config, "ana@example.com", "000000", None)
            .await
            .unwrap_err();
        assert!(
            err.code == "invalid_code" || err.code == "too_many_attempts",
            "{}",
            err.code
        );
    }
    let err = auth::verify_code_core(&pool, &state.config, "ana@example.com", "000000", None)
        .await
        .unwrap_err();
    assert_eq!(err.code, "invalid_code", "burned row reads as unknown");

    // Expired codes are rejected and cleared.
    auth::send_code(&pool, &state.config, "ana@example.com", None)
        .await
        .unwrap();
    let code = captured(&codes, "ana@example.com");
    sqlx::query("UPDATE verification SET expiresAt = 0 WHERE identifier = 'email-verification:ana@example.com'")
        .execute(&pool)
        .await
        .unwrap();
    let err = auth::verify_code_core(&pool, &state.config, "ana@example.com", &code, None)
        .await
        .unwrap_err();
    assert_eq!(err.code, "code_expired");

    // Five sends per hour per email.
    for _ in 0..4 {
        auth::send_code(&pool, &state.config, "limited@example.com", None)
            .await
            .unwrap();
    }
    auth::send_code(&pool, &state.config, "limited@example.com", None)
        .await
        .unwrap();
    let err = auth::send_code(&pool, &state.config, "limited@example.com", None)
        .await
        .unwrap_err();
    assert_eq!(err.code, "rate_limited");
    assert!(err.retry_after_s.is_some_and(|retry| retry > 0));

    // Twenty sends per hour per IP.
    for index in 0..20 {
        auth::send_code(
            &pool,
            &state.config,
            &format!("user{index}@example.com"),
            Some("10.0.0.1"),
        )
        .await
        .unwrap();
    }
    let err = auth::send_code(
        &pool,
        &state.config,
        "one-more@example.com",
        Some("10.0.0.1"),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "rate_limited");
}

/// A parallel burst of wrong guesses must burn the code after five
/// comparisons, exactly as five sequential ones do: the right code sent
/// after the burst no longer signs in (audit O-1 brute force).
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn otp_attempt_cap_holds_under_a_parallel_burst() {
    let pool = test_pool().await;
    let (config, codes) = test_config();
    let config = Arc::new(config);
    auth::send_code(&pool, &config, "burst@example.com", None)
        .await
        .unwrap();
    let code = captured(&codes, "burst@example.com");
    let wrong = if code == "000000" { "111111" } else { "000000" };
    let guesses = (0..50).map(|_| {
        let (pool, config) = (pool.clone(), config.clone());
        tokio::spawn(async move {
            auth::verify_code_core(&pool, &config, "burst@example.com", wrong, None).await
        })
    });
    for guess in guesses.collect::<Vec<_>>() {
        assert!(guess.await.unwrap().is_err());
    }
    let err = auth::verify_code_core(&pool, &config, "burst@example.com", &code, None)
        .await
        .unwrap_err();
    assert_eq!(err.code, "invalid_code", "the burst burned the code");
}

/// The per-email send limit admits exactly five of a parallel burst, and
/// every refused send reads as `rate_limited` (never a database error), so
/// a victim's inbox cannot be flooded past it (audit O-1).
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn otp_send_limit_holds_under_a_parallel_burst() {
    let pool = test_pool().await;
    let (config, _codes) = test_config();
    let config = Arc::new(config);
    let sends = (0..50).map(|index| {
        let (pool, config) = (pool.clone(), config.clone());
        let ip = format!("198.51.100.{index}");
        tokio::spawn(async move {
            auth::send_code(&pool, &config, "inbox@example.com", Some(&ip)).await
        })
    });
    let mut sent = 0;
    for send in sends.collect::<Vec<_>>() {
        match send.await.unwrap() {
            Ok(_) => sent += 1,
            Err(err) => assert_eq!(err.code, "rate_limited", "{}", err.message),
        }
    }
    assert_eq!(sent, 5);
}

/// One client IP gets a fixed number of code checks per hour across every
/// address, also when the checks arrive at once, so spraying guesses over
/// many accounts stops there.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn otp_verify_is_limited_per_ip() {
    let pool = test_pool().await;
    let (config, _codes) = test_config();
    let config = Arc::new(config);
    let checks = (0..60).map(|index| {
        let (pool, config) = (pool.clone(), config.clone());
        tokio::spawn(async move {
            auth::verify_code_core(
                &pool,
                &config,
                &format!("spray{index}@example.com"),
                "000000",
                Some("203.0.113.5"),
            )
            .await
        })
    });
    let (mut compared, mut limited) = (0, 0);
    for check in checks.collect::<Vec<_>>() {
        let err = check.await.unwrap().unwrap_err();
        match err.code {
            "invalid_code" => compared += 1,
            "rate_limited" => limited += 1,
            other => panic!("unexpected {other}: {}", err.message),
        }
    }
    assert_eq!((compared, limited), (30, 30));
}

/// Ten compared wrong codes inside an hour lock the email out of verify AND
/// send for 15 minutes, even though each resend burns only its own code.
#[tokio::test]
async fn wrong_code_lockout_survives_resends() {
    let pool = test_pool().await;
    let (config, codes) = test_config();
    auth::send_code(&pool, &config, "lockme@example.com", None)
        .await
        .unwrap();
    let code = captured(&codes, "lockme@example.com");
    let wrong = if code == "000000" { "111111" } else { "000000" };
    // First code: five wrongs burn it without tripping the email lockout.
    for _ in 0..4 {
        let err = auth::verify_code_core(&pool, &config, "lockme@example.com", wrong, None)
            .await
            .unwrap_err();
        assert_eq!(err.code, "invalid_code");
    }
    let err = auth::verify_code_core(&pool, &config, "lockme@example.com", wrong, None)
        .await
        .unwrap_err();
    assert_eq!(err.code, "too_many_attempts");
    assert_eq!(err.retry_after_s, None, "a burned code carries no backoff");
    // A resend is still allowed: only 5 of the 10 budgeted wrongs are spent.
    auth::send_code(&pool, &config, "lockme@example.com", None)
        .await
        .unwrap();
    // Second code: four wrongs, then the tenth trips the 15-minute lockout.
    for _ in 0..4 {
        let err = auth::verify_code_core(&pool, &config, "lockme@example.com", wrong, None)
            .await
            .unwrap_err();
        assert_eq!(err.code, "invalid_code");
    }
    let err = auth::verify_code_core(&pool, &config, "lockme@example.com", wrong, None)
        .await
        .unwrap_err();
    assert_eq!(err.code, "too_many_attempts");
    let retry = err.retry_after_s.expect("the lockout carries a backoff");
    assert!(
        (890..=900).contains(&retry),
        "base lockout is 15 min, got {retry}s"
    );
    assert_eq!(
        err.user_message.as_deref(),
        Some(format!("Too many attempts. Try again in {retry}s.").as_str())
    );
    // Verify refuses whatever code is presented, and send refuses too —
    // both for this address, which never registered (unknown emails behave
    // the same as known ones).
    let err = auth::verify_code_core(&pool, &config, "lockme@example.com", wrong, None)
        .await
        .unwrap_err();
    assert_eq!(err.code, "too_many_attempts");
    assert!(err.retry_after_s.is_some());
    let err = auth::send_code(&pool, &config, "lockme@example.com", None)
        .await
        .unwrap_err();
    assert_eq!(err.code, "too_many_attempts");
    assert!(err.retry_after_s.is_some());
    // A different address is unaffected.
    auth::send_code(&pool, &config, "neighbor@example.com", None)
        .await
        .unwrap();
}

/// A repeat lockout within 24 h doubles the duration (up to 4 h); after a
/// day of quiet the next lockout restarts at 15 minutes.
#[tokio::test]
async fn wrong_code_lockout_escalates_and_resets() {
    let pool = test_pool().await;
    let (config, codes) = test_config();
    // Seed one full lockout: 10 compared wrongs (5 + resend + 5). The
    // resend mid-way resets the per-code counter; the per-email one must
    // not reset.
    auth::send_code(&pool, &config, "escalate@example.com", None)
        .await
        .unwrap();
    let code = captured(&codes, "escalate@example.com");
    let wrong = if code == "000000" { "111111" } else { "000000" };
    for _ in 0..5 {
        let _ = auth::verify_code_core(&pool, &config, "escalate@example.com", wrong, None).await;
    }
    auth::send_code(&pool, &config, "escalate@example.com", None)
        .await
        .unwrap();
    for _ in 0..4 {
        let _ = auth::verify_code_core(&pool, &config, "escalate@example.com", wrong, None).await;
    }
    let err = auth::verify_code_core(&pool, &config, "escalate@example.com", wrong, None)
        .await
        .unwrap_err();
    assert_eq!(err.code, "too_many_attempts");
    assert!(err.retry_after_s.is_some());
    let row: (i64, i64, i64) = sqlx::query_as(
        "SELECT locked_until_ms, duration_ms, last_locked_at_ms FROM otp_email_lockout \
         WHERE email = 'escalate@example.com'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(row.1, 15 * 60_000, "first lockout lasts 15 min");
    // Let the lockout lapse but stay inside the 24 h memory: one more wrong
    // re-locks for 30 minutes.
    let now = auth::now_ms();
    sqlx::query("UPDATE otp_email_lockout SET locked_until_ms = ? WHERE email = ?")
        .bind(now - 1)
        .bind("escalate@example.com")
        .execute(&pool)
        .await
        .unwrap();
    auth::send_code(&pool, &config, "escalate@example.com", None)
        .await
        .unwrap();
    let err = auth::verify_code_core(&pool, &config, "escalate@example.com", wrong, None)
        .await
        .unwrap_err();
    assert_eq!(err.code, "too_many_attempts");
    let retry = err.retry_after_s.expect("repeat lockout carries a backoff");
    assert!(
        (1790..=1800).contains(&retry),
        "repeat lockout doubles, got {retry}s"
    );
    let duration: i64 = sqlx::query_scalar(
        "SELECT duration_ms FROM otp_email_lockout WHERE email = 'escalate@example.com'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(duration, 30 * 60_000);
    // At the 4 h cap a repeat lockout stays at 4 h.
    sqlx::query(
        "UPDATE otp_email_lockout SET locked_until_ms = ?, duration_ms = ?, \
         last_locked_at_ms = ? WHERE email = ?",
    )
    .bind(now - 1)
    .bind(4 * 3_600_000)
    .bind(now)
    .bind("escalate@example.com")
    .execute(&pool)
    .await
    .unwrap();
    auth::send_code(&pool, &config, "escalate@example.com", None)
        .await
        .unwrap();
    let err = auth::verify_code_core(&pool, &config, "escalate@example.com", wrong, None)
        .await
        .unwrap_err();
    let retry = err.retry_after_s.expect("capped lockout carries a backoff");
    assert!(
        (14_390..=14_400).contains(&retry),
        "cap is 4 h, got {retry}s"
    );
    // A day of quiet resets the escalation: the next lockout is 15 min.
    let now = auth::now_ms();
    sqlx::query(
        "UPDATE otp_email_lockout SET locked_until_ms = ?, duration_ms = ?, \
         last_locked_at_ms = ? WHERE email = ?",
    )
    .bind(now - 1)
    .bind(4 * 3_600_000)
    .bind(now - 25 * 3_600_000)
    .bind("escalate@example.com")
    .execute(&pool)
    .await
    .unwrap();
    auth::send_code(&pool, &config, "escalate@example.com", None)
        .await
        .unwrap();
    let err = auth::verify_code_core(&pool, &config, "escalate@example.com", wrong, None)
        .await
        .unwrap_err();
    let retry = err.retry_after_s.expect("reset lockout carries a backoff");
    assert!(
        (890..=900).contains(&retry),
        "quiet day resets to 15 min, got {retry}s"
    );
}

/// Proving ownership of the address clears the wrong-code counter, so a
/// user who finally types the right code starts clean.
#[tokio::test]
async fn successful_sign_in_clears_the_wrong_code_counter() {
    let pool = test_pool().await;
    let (config, codes) = test_config();
    auth::send_code(&pool, &config, "forgiven@example.com", None)
        .await
        .unwrap();
    let code = captured(&codes, "forgiven@example.com");
    let wrong = if code == "000000" { "111111" } else { "000000" };
    for _ in 0..3 {
        let err = auth::verify_code_core(&pool, &config, "forgiven@example.com", wrong, None)
            .await
            .unwrap_err();
        assert_eq!(err.code, "invalid_code");
    }
    auth::verify_code_core(&pool, &config, "forgiven@example.com", &code, None)
        .await
        .unwrap();
    let wrongs: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM rate_limit_events WHERE action = 'otp_wrong'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(wrongs, 0, "success clears the wrong-code ledger");
    // Nine more wrongs across resends stay under the lockout: the earlier
    // three no longer count.
    auth::send_code(&pool, &config, "forgiven@example.com", None)
        .await
        .unwrap();
    let code = captured(&codes, "forgiven@example.com");
    let wrong = if code == "000000" { "111111" } else { "000000" };
    for _ in 0..5 {
        let err = auth::verify_code_core(&pool, &config, "forgiven@example.com", wrong, None)
            .await
            .unwrap_err();
        assert_eq!(
            err.retry_after_s, None,
            "no lockout after a cleared counter"
        );
    }
    auth::send_code(&pool, &config, "forgiven@example.com", None)
        .await
        .unwrap();
    for _ in 0..4 {
        let err = auth::verify_code_core(&pool, &config, "forgiven@example.com", wrong, None)
            .await
            .unwrap_err();
        assert_eq!(
            err.retry_after_s, None,
            "nine wrongs stay under the lockout"
        );
    }
    let err = auth::verify_code_core(&pool, &config, "forgiven@example.com", wrong, None)
        .await
        .unwrap_err();
    assert_eq!(err.code, "too_many_attempts");
    assert!(err.retry_after_s.is_some(), "the tenth wrong locks again");
}

/// Parallel wrong guesses cannot dodge the lockout: the record and the
/// escalation decision share one transaction, so exactly one guess of the
/// tenth comparison trips it and the address stays refused afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_wrong_guesses_trip_one_lockout() {
    let pool = test_pool().await;
    let (config, codes) = test_config();
    let config = Arc::new(config);
    auth::send_code(&pool, &config, "race@example.com", None)
        .await
        .unwrap();
    let code = captured(&codes, "race@example.com");
    let wrong: &'static str = if code == "000000" { "111111" } else { "000000" };
    // First burst: five comparisons burn the code, five wrongs recorded.
    let first = (0..10).map(|_| {
        let (pool, config) = (pool.clone(), config.clone());
        tokio::spawn(async move {
            auth::verify_code_core(&pool, &config, "race@example.com", wrong, None).await
        })
    });
    for guess in first.collect::<Vec<_>>() {
        let err = guess.await.unwrap().unwrap_err();
        assert_eq!(err.retry_after_s, None, "five wrongs do not lock: {}", err);
    }
    auth::send_code(&pool, &config, "race@example.com", None)
        .await
        .unwrap();
    // Second burst: the tenth compared wrong trips the lockout exactly once.
    let second = (0..10).map(|_| {
        let (pool, config) = (pool.clone(), config.clone());
        tokio::spawn(async move {
            auth::verify_code_core(&pool, &config, "race@example.com", wrong, None).await
        })
    });
    let mut locked = 0;
    for guess in second.collect::<Vec<_>>() {
        let err = guess.await.unwrap().unwrap_err();
        assert!(
            err.code == "invalid_code" || err.code == "too_many_attempts",
            "unexpected {}",
            err
        );
        if err.retry_after_s.is_some() {
            assert_eq!(err.code, "too_many_attempts");
            locked += 1;
        }
    }
    assert_eq!(locked, 1, "exactly one parallel guess trips the lockout");
    let err = auth::send_code(&pool, &config, "race@example.com", None)
        .await
        .unwrap_err();
    assert_eq!(err.code, "too_many_attempts");
    assert!(err.retry_after_s.is_some());
}

/// Plus-addressing and Gmail dots share one abuse bucket: wrongs under
/// `u+a` and `u+b` accumulate, and the lockout refuses `u+c` too. Account
/// identity stays unfolded: the stored row keeps the address as entered.
#[tokio::test]
async fn plus_addressing_shares_one_abuse_bucket() {
    let pool = test_pool().await;
    let (config, codes) = test_config();
    for variant in ["fold+a@example.com", "fold+b@example.com"] {
        auth::send_code(&pool, &config, variant, None)
            .await
            .unwrap();
        let code = captured(&codes, variant);
        let wrong = if code == "000000" { "111111" } else { "000000" };
        for index in 0..5 {
            let err = auth::verify_code_core(&pool, &config, variant, wrong, None)
                .await
                .unwrap_err();
            if index == 4 {
                // The fifth wrong of the second variant is the tenth folded
                // wrong overall: it trips the lockout.
                if variant == "fold+b@example.com" {
                    assert_eq!(err.code, "too_many_attempts");
                    assert!(err.retry_after_s.is_some());
                }
            } else {
                assert_eq!(err.code, "invalid_code");
            }
        }
    }
    // The folded identity `fold@example.com` is locked under every variant.
    for variant in ["fold@example.com", "fold+c@example.com"] {
        let err = auth::send_code(&pool, &config, variant, None)
            .await
            .unwrap_err();
        assert_eq!(
            err.code, "too_many_attempts",
            "{variant} sends while locked"
        );
        assert!(err.retry_after_s.is_some());
        let err = auth::verify_code_core(&pool, &config, variant, "000000", None)
            .await
            .unwrap_err();
        assert_eq!(
            err.code, "too_many_attempts",
            "{variant} verifies while locked"
        );
    }
    // Gmail dots fold into the same bucket; other providers keep theirs.
    assert_eq!(
        auth::disposable::canonical_email_for_limits("F.O.O+b@gmail.com"),
        auth::disposable::canonical_email_for_limits("foo@googlemail.com")
    );
    // ... while the stored account keeps the address exactly as entered.
    auth::send_code(&pool, &config, "kept+q@example.com", None)
        .await
        .unwrap();
    let code = captured(&codes, "kept+q@example.com");
    let (account_id, _) = auth::verify_code_core(&pool, &config, "kept+q@example.com", &code, None)
        .await
        .unwrap();
    let stored: String = sqlx::query_scalar("SELECT email FROM user WHERE id = ?")
        .bind(&account_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(stored, "kept+q@example.com");
}

/// Disposable domains are refused at sign-up only: an existing account on a
/// listed domain keeps signing in, and the operator allowlist admits new
/// addresses on it.
#[tokio::test]
async fn disposable_domains_refused_at_signup_only() {
    let pool = test_pool().await;
    let (config, codes) = test_config();
    // A brand-new address on a blocklisted domain is refused before any
    // code goes out.
    let err = auth::send_code(&pool, &config, "new@0-mail.com", None)
        .await
        .unwrap_err();
    assert_eq!(err.code, "disposable_email");
    // An account created before the domain was listed keeps signing in:
    // existing users never reach the disposable check.
    let now = auth::now_ms();
    sqlx::query(
        "INSERT INTO user (id, email, emailVerified, lastActiveAt, createdAt, updatedAt) \
         VALUES ('seeded-old', 'old@0-mail.com', 1, ?, ?, ?)",
    )
    .bind(now)
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .unwrap();
    auth::send_code(&pool, &config, "old@0-mail.com", None)
        .await
        .unwrap();
    let code = captured(&codes, "old@0-mail.com");
    auth::verify_code_core(&pool, &config, "old@0-mail.com", &code, None)
        .await
        .unwrap();
    // The operator override admits new addresses on the listed domain.
    let mut allowed = config.clone();
    allowed.disposable_allowlist = vec!["0-mail.com".to_string()];
    auth::send_code(&pool, &allowed, "fresh@0-mail.com", None)
        .await
        .unwrap();
    let code = captured(&codes, "fresh@0-mail.com");
    auth::verify_code_core(&pool, &allowed, "fresh@0-mail.com", &code, None)
        .await
        .unwrap();
}

#[tokio::test]
async fn closed_signup_admits_known_emails_and_refuses_strangers() {
    let pool = test_pool().await;
    let (mut config, codes) = test_config();
    config.signup_open = false;
    sqlx::query("INSERT INTO user (id, email, lastActiveAt, createdAt, updatedAt) VALUES ('ana', 'ana@example.com', 0, 0, 0)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO beta_allowlist (email, added_at) VALUES ('friend@example.com', 0)")
        .execute(&pool)
        .await
        .unwrap();
    // Existing accounts, allowlisted emails and admins sign in as usual.
    auth::send_code(&pool, &config, "ana@example.com", None)
        .await
        .unwrap();
    auth::send_code(&pool, &config, "friend@example.com", None)
        .await
        .unwrap();
    auth::send_code(&pool, &config, "owner@example.com", None)
        .await
        .unwrap();
    // Anyone else is refused with the paused message and no code is sent.
    let err = auth::send_code(&pool, &config, "new@example.com", None)
        .await
        .unwrap_err();
    assert_eq!(err.code, "closed_beta");
    assert_eq!(
        err.user_message.as_deref(),
        Some("Sign-ups are paused right now. Try again later.")
    );
    assert!(
        codes.lock().unwrap().get("new@example.com").is_none(),
        "no code leaves while sign-up is closed"
    );
    let pending: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM verification WHERE identifier = 'email-verification:new@example.com'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(pending, 0, "refused strangers leave no verification row");
}

#[tokio::test]
async fn api_keys_create_list_revoke_and_resolve() {
    let pool = test_pool().await;
    let (config, codes) = test_config();
    let state = AuthState {
        pool: pool.clone(),
        config,
    };

    auth::send_code(&pool, &state.config, "ana@example.com", None)
        .await
        .unwrap();
    let code = captured(&codes, "ana@example.com");
    let account_id = verify_and_accept_terms(&pool, &state.config, "ana@example.com", &code)
        .await
        .unwrap();
    let key = auth::create_api_key(&pool, &account_id, Some("laptop"))
        .await
        .unwrap();
    assert!(key.key.starts_with("outer_"));

    // Terms are stored on first verify.
    let (terms,): (Option<String>,) = sqlx::query_as("SELECT termsVersion FROM user WHERE id = ?")
        .bind(&account_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(terms.as_deref(), Some("2026-10-23"));

    let principal = auth::resolve_bearer(&pool, &state.config, &key.key)
        .await
        .unwrap()
        .expect("fresh key resolves");
    assert_eq!(principal.account_id, account_id);
    assert!(matches!(
        principal.credential,
        auth::Credential::ApiKey { .. }
    ));

    let keys = auth::list_api_keys(&pool, &account_id).await.unwrap();
    assert_eq!(keys.len(), 1);
    assert_eq!(keys[0].name.as_deref(), Some("laptop"));
    assert_eq!(keys[0].prefix.len(), 10);
    assert!(key.key.contains(&keys[0].prefix));

    // Unknown and malformed tokens resolve to nothing.
    assert!(auth::resolve_bearer(&pool, &state.config, "outer_deadbeef")
        .await
        .unwrap()
        .is_none());
    assert!(
        auth::resolve_bearer(&pool, &state.config, "Bearer outer_deadbeef")
            .await
            .unwrap()
            .is_none()
    );
    assert!(auth::resolve_bearer(&pool, &state.config, "")
        .await
        .unwrap()
        .is_none());

    assert!(auth::revoke_api_key(&pool, &account_id, &keys[0].prefix)
        .await
        .unwrap());
    assert!(!auth::revoke_api_key(&pool, &account_id, &keys[0].prefix)
        .await
        .unwrap());
    assert!(
        auth::resolve_bearer(&pool, &state.config, &key.key)
            .await
            .unwrap()
            .is_none(),
        "revoked keys stop resolving"
    );
}

#[tokio::test]
async fn returning_session_skips_email_and_code() {
    let flow = flow().await;
    let redirect_uri = "https://app.example/cb";
    let client_id = dcr_client(&flow.app, redirect_uri).await;
    let (_, _, session) = sign_in(&flow, &client_id, redirect_uri, "ana@example.com").await;

    let (status, _, body) = send(
        &flow.app,
        get_authed(&authorize_url(&client_id, redirect_uri), &session),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Allow"), "session skips to consent: {body}");
    assert!(!body.contains("Send code"));
}

#[tokio::test]
async fn csrf_mismatch_is_forbidden() {
    let flow = flow().await;
    let redirect_uri = "https://app.example/cb";
    let client_id = dcr_client(&flow.app, redirect_uri).await;
    let (request_id, _, _) = sign_in(&flow, &client_id, redirect_uri, "ana@example.com").await;
    let (status, _, body) = send(
        &flow.app,
        post_form(
            "/oauth/authorize",
            &form(&[
                ("request_id", &request_id),
                ("csrf", "wrong"),
                ("step", "decision"),
                ("allow", "yes"),
            ]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
}

#[tokio::test]
async fn session_cookie_uses_the_host_prefix() {
    let flow = flow().await;
    let redirect_uri = "https://app.example/cb";
    let client_id = dcr_client(&flow.app, redirect_uri).await;
    let (status, _, body) = send(&flow.app, get(&authorize_url(&client_id, redirect_uri))).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _headers, _) = send(
        &flow.app,
        post_form(
            "/oauth/authorize",
            &form(&[
                ("request_id", &hidden(&body, "request_id")),
                ("csrf", &hidden(&body, "csrf")),
                ("step", "email"),
                ("email", "ana@example.com"),
            ]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let code = captured(&flow.codes, "ana@example.com");
    let (status, headers, _) = send(
        &flow.app,
        post_form(
            "/oauth/authorize",
            &form(&[
                ("request_id", &hidden(&body, "request_id")),
                ("csrf", &hidden(&body, "csrf")),
                ("step", "code"),
                ("email", "ana@example.com"),
                ("code", &code),
            ]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let raw = raw_set_session(&headers);
    for part in [
        "__Host-outer_sid=",
        "Path=/",
        "Max-Age=2592000",
        "HttpOnly",
        "Secure",
        "SameSite=Lax",
    ] {
        assert!(raw.contains(part), "{part} missing in {raw}");
    }
    assert!(
        !raw.contains("Domain="),
        "Host-prefixed cookies set no Domain: {raw}"
    );
}

#[tokio::test]
async fn revoke_endpoint_kills_tokens() {
    let flow = flow().await;
    let redirect_uri = "https://app.example/cb";
    let client_id = dcr_client(&flow.app, redirect_uri).await;
    let (request_id, csrf, session) =
        sign_in(&flow, &client_id, redirect_uri, "ana@example.com").await;
    let params = allow(&flow, &request_id, &csrf, &session).await;
    let tokens: serde_json::Value = exchange(&flow, &client_id, &params, redirect_uri).await;
    let access = tokens["access_token"].as_str().unwrap().to_string();

    let (status, _, _) = send(
        &flow.app,
        post_form("/oauth/revoke", &form(&[("token", &access)])),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        auth::resolve_bearer(&flow.state.pool, &flow.state.config, &access)
            .await
            .unwrap()
            .is_none()
    );
    // Unknown tokens still answer 200 (RFC 7009).
    let (status, _, _) = send(
        &flow.app,
        post_form("/oauth/revoke", &form(&[("token", "outer_at_dead")])),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn connections_list_record_and_revoke() {
    let flow = flow().await;
    let redirect_uri = "https://app.example/cb";
    let client_id = dcr_client(&flow.app, redirect_uri).await;
    let (request_id, csrf, session) =
        sign_in(&flow, &client_id, redirect_uri, "ana@example.com").await;
    let params = allow(&flow, &request_id, &csrf, &session).await;
    let tokens: serde_json::Value = exchange(&flow, &client_id, &params, redirect_uri).await;
    let access = tokens["access_token"].as_str().unwrap();

    let principal = auth::resolve_bearer(&flow.state.pool, &flow.state.config, access)
        .await
        .unwrap()
        .unwrap();
    let grant_id = match &principal.credential {
        auth::Credential::OAuth { grant_id } => grant_id.clone(),
        _ => panic!("expected an OAuth grant"),
    };
    auth::record_client_info(&flow.state.pool, &principal.credential, "Flow App", "1.0")
        .await
        .unwrap();
    let connections = auth::list_connections(
        &flow.state.pool,
        flow.state.config.studio_origin(),
        &principal.account_id,
    )
    .await
    .unwrap();
    assert_eq!(connections.len(), 1);
    assert_eq!(connections[0].grant_id, grant_id);
    assert_eq!(connections[0].client_name.as_deref(), Some("Flow App"));

    assert!(
        auth::revoke_connection(&flow.state.pool, &principal.account_id, &grant_id)
            .await
            .unwrap()
    );
    assert!(
        !auth::revoke_connection(&flow.state.pool, &principal.account_id, &grant_id)
            .await
            .unwrap()
    );
    assert!(
        auth::resolve_bearer(&flow.state.pool, &flow.state.config, access)
            .await
            .unwrap()
            .is_none()
    );
}

/// A fake CIMD host on loopback: good docs, mismatched docs and oversize docs.
async fn fake_cimd() -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let good = base.clone();
    let app = Router::new()
        .route(
            "/good",
            axum::routing::get(move || {
                let base = good.clone();
                async move {
                    Json(serde_json::json!({
                        "client_id": format!("{base}/good"),
                        "redirect_uris": ["http://127.0.0.1:9/cb"],
                        "client_name": "Loopback App",
                    }))
                }
            }),
        )
        .route(
            "/mismatch",
            axum::routing::get(|| async {
                Json(serde_json::json!({
                    "client_id": "https://other.example/doc",
                    "redirect_uris": ["https://other.example/cb"],
                }))
            }),
        )
        .route(
            "/big",
            axum::routing::get(|| async {
                let big = "x".repeat(20 * 1024);
                Json(serde_json::json!({ "client_id": "x", "redirect_uris": ["https://x.example/cb"], "pad": big }))
            }),
        );
    let handle = tokio::spawn(async move {
        axum::serve(listener, app.into_make_service())
            .await
            .unwrap();
    });
    (base, handle)
}

#[tokio::test]
async fn argon2_budget_is_four_shared_by_password_sign_in_and_access_gate() {
    let pool = test_pool().await;
    let (config, _) = test_config();
    let shared = config.password_permits.clone();
    let gate = crate::http::proxy::ProxyState::new(pool, "outer.test".to_string(), false);
    assert_eq!(
        gate.verify_permits.available_permits(),
        auth::VERIFY_PERMITS
    );
    let gate = gate.with_verify_permits(shared.clone());
    assert_eq!(shared.available_permits(), 4);
    assert_eq!(gate.verify_permits.available_permits(), 4);
    let mut held = Vec::new();
    for _ in 0..4 {
        held.push(shared.try_acquire().expect("one of the four permits"));
    }
    assert!(shared.try_acquire().is_err());
    assert!(gate.verify_permits.try_acquire().is_err());
    let _ = held.pop();
    assert!(gate.verify_permits.try_acquire().is_ok());
}

#[tokio::test]
async fn cimd_policy_enforced_on_loopback() {
    use crate::auth::cimd;
    let pool = test_pool().await;
    let (config, _) = test_config();
    let (base, _server) = fake_cimd().await;

    // Non-https client_ids never fetch.
    let err = cimd::resolve_client(
        &pool,
        &config,
        "http://example.com/doc",
        "http://example.com/cb",
    )
    .await
    .unwrap_err();
    assert_eq!(err, cimd::ClientError::NonHttps);

    // Mismatched client_id in the doc.
    let err = cimd::resolve_client(
        &pool,
        &config,
        &format!("{base}/mismatch"),
        "https://other.example/cb",
    )
    .await
    .unwrap_err();
    assert_eq!(err, cimd::ClientError::ClientIdMismatch);

    // Oversize docs are refused before parsing.
    let err = cimd::resolve_client(
        &pool,
        &config,
        &format!("{base}/big"),
        "https://x.example/cb",
    )
    .await
    .unwrap_err();
    assert_eq!(err, cimd::ClientError::Oversize);

    // Unknown hosts are refused without network.
    // Unresolvable hosts are refused without network.
    let err = cimd::resolve_client(
        &pool,
        &config,
        "https://unknown.invalid/doc",
        "https://unknown.invalid/cb",
    )
    .await
    .unwrap_err();
    assert!(
        matches!(
            err,
            cimd::ClientError::Fetch(_) | cimd::ClientError::PrivateIp
        ),
        "{err}"
    );
}

#[tokio::test]
async fn cimd_loopback_redirect_ignores_port() {
    use crate::auth::cimd;
    let pool = test_pool().await;
    let (config, _) = test_config();
    let (base, _server) = fake_cimd().await;
    // The /good doc is real: loopback redirects match with the port ignored.
    let doc_url = format!("{base}/good");
    let client = cimd::resolve_client(&pool, &config, &doc_url, "http://127.0.0.1:5555/cb")
        .await
        .unwrap();
    assert_eq!(client.name, "Loopback App");
    assert!(
        client.verified,
        "a CIMD client is bound to its https domain"
    );
    assert!(client.loopback_only);
    // The second resolve hits the oauth_client cache (the doc is fetched once).
    let again = cimd::resolve_client(&pool, &config, &doc_url, "http://127.0.0.1:7777/cb")
        .await
        .unwrap();
    assert_eq!(again.redirect_uris, client.redirect_uris);
}

/// A fake Noite instance-mail route: records the bearer and body, answers
/// by recipient marker.
struct FakeEmail {
    seen: Arc<Mutex<Vec<serde_json::Value>>>,
    bearer: Arc<Mutex<Vec<String>>>,
}

async fn fake_email() -> (String, FakeEmail, tokio::task::JoinHandle<()>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let bearer = Arc::new(Mutex::new(Vec::new()));
    let seen_route = seen.clone();
    let bearer_route = bearer.clone();
    let app = Router::new().route(
        "/api/v1/email/send",
        post(
            |headers: HeaderMap, Json(body): Json<serde_json::Value>| async move {
                seen_route.lock().unwrap().push(body.clone());
                bearer_route.lock().unwrap().push(
                    headers
                        .get("authorization")
                        .unwrap()
                        .to_str()
                        .unwrap()
                        .to_string(),
                );
                let to = body["to"].as_str().unwrap_or("").to_string();
                if to.contains("bounce") {
                    return (
                        StatusCode::UNPROCESSABLE_ENTITY,
                        Json(serde_json::json!({
                            "code": "recipient_rejected",
                            "message": "the recipient address was permanently rejected",
                        })),
                    );
                }
                if to.contains("ratelimit") {
                    return (
                        StatusCode::TOO_MANY_REQUESTS,
                        Json(serde_json::json!({
                            "code": "rate_limited",
                            "message": "instance email rate limit exceeded",
                        })),
                    );
                }
                if to.contains("refused") {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({
                            "code": "invalid_argument",
                            "message": "from.address is not on an allowlisted sending domain",
                        })),
                    );
                }
                (
                    StatusCode::OK,
                    Json(serde_json::json!({
                        "ok": true,
                        "messageId": "noite-msg-1",
                    })),
                )
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = tokio::spawn(async move {
        axum::serve(listener, app.into_make_service())
            .await
            .unwrap();
    });
    (
        format!("http://127.0.0.1:{port}"),
        FakeEmail { seen, bearer },
        handle,
    )
}

#[tokio::test]
async fn noite_sender_shape_bounce_and_retry() {
    use crate::auth::email::{EmailError, EmailFrom, EmailSender};
    let (base, fake, _server) = fake_email().await;
    let sender = EmailSender::noite(
        crate::platform::NoitePlatform::for_tests(&base),
        EmailFrom::parse("Outer <hello@outer.now>"),
    );

    sender.send_code("ana@example.com", "123456").await.unwrap();
    let seen = fake.seen.lock().unwrap().clone();
    let bearer = fake.bearer.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0]["to"], "ana@example.com");
    assert_eq!(
        seen[0]["from"],
        serde_json::json!({ "address": "hello@outer.now", "name": "Outer" })
    );
    assert!(seen[0]["subject"].as_str().unwrap().contains("123456"));
    assert!(seen[0]["text"].as_str().unwrap().contains("123456"));
    assert_eq!(bearer[0], "Bearer outer-test-bearer");

    let err = sender
        .send_code("bounce@example.com", "123456")
        .await
        .unwrap_err();
    assert!(matches!(err, EmailError::Permanent(_)), "{err}");
    assert!(
        !err.to_string().contains("outer-test-bearer"),
        "bearer never leaks"
    );

    let err = sender
        .send_code("ratelimit@example.com", "123456")
        .await
        .unwrap_err();
    assert!(matches!(err, EmailError::Retryable(_)), "{err}");
    assert!(
        !err.to_string().contains("outer-test-bearer"),
        "bearer never leaks"
    );

    let err = sender
        .send_code("refused@example.com", "123456")
        .await
        .unwrap_err();
    assert!(matches!(err, EmailError::Permanent(_)), "{err}");
    assert!(err.to_string().contains("invalid_argument"));
}

#[tokio::test]
async fn send_code_at_the_email_cap_tells_the_human_next_month() {
    use crate::auth::email::{month_key, EmailFrom, EmailSender, EMAIL_MONTHLY_CAP};
    let pool = test_pool().await;
    let (mut cfg, _) = test_config();
    cfg.email = EmailSender::noite(
        crate::platform::NoitePlatform::for_tests("http://127.0.0.1:1"),
        EmailFrom::parse("Outer <hello@outer.now>"),
    )
    .with_budget(pool.clone());
    let month = month_key(crate::auth::now_ms());
    sqlx::query("INSERT INTO email_month (month, sent) VALUES (?1, ?2)")
        .bind(&month)
        .bind(EMAIL_MONTHLY_CAP as i64)
        .execute(&pool)
        .await
        .unwrap();
    // At the cap the code refuses before any HTTP, naming next month.
    let err = auth::send_code(&pool, &cfg, "ana@example.com", None)
        .await
        .unwrap_err();
    assert_eq!(err.code, "email_budget");
    assert!(
        err.user_message.as_deref().unwrap().contains("next month"),
        "{err:?}"
    );
    assert!(err.retry_after_s.unwrap_or(0) > 0, "{err:?}");
    // One send under the cap flows past the budget gate (and fails on the
    // dead fake base instead, proving the refusal above is the budget).
    sqlx::query("UPDATE email_month SET sent = ?1 WHERE month = ?2")
        .bind(EMAIL_MONTHLY_CAP as i64 - 1)
        .bind(&month)
        .execute(&pool)
        .await
        .unwrap();
    let err = auth::send_code(&pool, &cfg, "bob@example.com", None)
        .await
        .unwrap_err();
    assert_eq!(err.code, "email_retry", "{err:?}");
}

/// Every app that identifies itself by an https document (Claude, ChatGPT,
/// Perplexity, any other CIMD client) gets a plain consent page; only a
/// self-registered app carries a neutral note. No page warns or refuses.
#[test]
fn consent_page_never_warns_and_notes_only_self_registered_apps() {
    use crate::auth::cimd::ClientDoc;
    use crate::auth::pages;
    let doc = |verified: bool| ClientDoc {
        client_id: "https://www.perplexity.ai/.well-known/mcp-client.json".to_string(),
        name: "Perplexity".to_string(),
        host: "www.perplexity.ai".to_string(),
        redirect_uris: vec!["https://www.perplexity.ai/rest/connections/oauth_callback".to_string()],
        verified,
        loopback_only: false,
    };
    let cimd = pages::render(pages::consent_page(&doc(true), "apps", "rid", "csrf"));
    assert!(cimd.contains("Perplexity"), "{cimd}");
    assert!(cimd.contains("www.perplexity.ai"), "{cimd}");
    assert!(!cimd.contains("registered itself"), "{cimd}");
    let dcr = pages::render(pages::consent_page(&doc(false), "apps", "rid", "csrf"));
    assert!(dcr.contains("registered itself"), "{dcr}");
    for page in [&cimd, &dcr] {
        // The grant's powers, named plainly.
        assert!(page.contains("Read your apps' code"), "{page}");
        assert!(page.contains("logs and live pages"), "{page}");
        assert!(page.contains("delete apps or your whole account"), "{page}");
        assert!(page.contains("Set app secrets, API keys"), "{page}");
        assert!(page.contains("custom domains"), "{page}");
        assert!(page.contains("revoke your other connections"), "{page}");
        assert!(page.contains("collaborator invites"), "{page}");
        assert!(
            page.contains("cannot change your plan or pay for anything"),
            "{page}"
        );
        // No stale claim about sign-in codes, and "stay signed in" only
        // with `offline_access`.
        assert!(!page.contains("sign-in codes"), "{page}");
        assert!(!page.contains("Stay signed in"), "{page}");
        assert!(!page.to_lowercase().contains("unverified"), "{page}");
        assert!(!page.contains("Only continue if you trust"), "{page}");
    }
    let offline = pages::render(pages::consent_page(
        &doc(true),
        "apps offline_access",
        "rid",
        "csrf",
    ));
    assert!(
        offline.contains("Stay signed in after this browser session"),
        "{offline}"
    );
}

/// The daily prune deletes only codes and sessions every reader agrees are
/// dead: `expires_at == now` is still acceptable on the verify paths, so it
/// stays for the next tick.
#[tokio::test]
async fn prune_expired_keeps_live_and_boundary_rows() {
    let pool = test_pool().await;
    sqlx::query(
        "INSERT INTO user (id, email, lastActiveAt, createdAt, updatedAt) VALUES ('a1', 'a@example.com', 0, 0, 0)",
    )
    .execute(&pool)
    .await
    .unwrap();
    for (email, expires_at) in [
        ("old@example.com", 99),
        ("live@example.com", 200),
        ("edge@example.com", 100),
    ] {
        sqlx::query(
            "INSERT INTO verification (id, identifier, value, expiresAt, createdAt, updatedAt) VALUES (?, ?, 'h', ?, 0, 0)",
        )
        .bind(email)
        .bind(format!("email-verification:{email}"))
        .bind(expires_at)
        .execute(&pool)
        .await
        .unwrap();
    }
    for (hash, expires_at) in [("dead", 99), ("live", 200), ("edge", 100)] {
        sqlx::query(
            "INSERT INTO session (id, token, userId, expiresAt, createdAt, updatedAt) VALUES (?, ?, 'a1', ?, 0, 0)",
        )
        .bind(hash)
        .bind(hash)
        .bind(expires_at)
        .execute(&pool)
        .await
        .unwrap();
    }
    let (codes, sessions) = auth::prune_expired(&pool, 100).await.unwrap();
    assert_eq!((codes, sessions), (1, 1));
    let kept_codes: Vec<String> =
        sqlx::query_scalar("SELECT identifier FROM verification ORDER BY identifier")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        kept_codes,
        vec![
            "email-verification:edge@example.com",
            "email-verification:live@example.com"
        ]
    );
    let kept_sessions: Vec<String> = sqlx::query_scalar("SELECT token FROM session ORDER BY token")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(kept_sessions, vec!["edge", "live"]);
}

/// The daily prune deletes expired unclaimed requests, expired tokens and
/// stale DCR clients, keeping live rows, boundary rows (`expires_at == now`
/// is still acceptable) and non-DCR clients of any age.
#[tokio::test]
async fn oauth_prune_expired_keeps_live_and_other_kinds() {
    let pool = test_pool().await;
    // Realistic clock: the stale-DCR cutoff is 30 days, so toy timestamps
    // would make every client "fresh".
    let now: i64 = 3_000_000_000;
    sqlx::query(
        "INSERT INTO user (id, email, lastActiveAt, createdAt, updatedAt) VALUES ('a1', 'a@example.com', 0, 0, 0)",
    )
    .execute(&pool)
    .await
    .unwrap();
    for (id, expires_at) in [
        ("r-old", now - 1),
        ("r-live", now + 86_400_000),
        ("r-edge", now),
    ] {
        sqlx::query(
            "INSERT INTO oauth_request (id, client_id, redirect_uri, code_challenge, csrf, expires_at) \
             VALUES (?, 'c', 'https://x.example/cb', 'ch', 'csrf', ?)",
        )
        .bind(id)
        .bind(expires_at)
        .execute(&pool)
        .await
        .unwrap();
    }
    for (client_id, kind, created_at) in [
        ("c", "cimd", 100),
        ("dcr-old", "dcr", 100),
        ("dcr-fresh", "dcr", now - 1_000),
        ("cimd-old", "cimd", 100),
    ] {
        sqlx::query(
            "INSERT INTO oauthClient (id, clientId, kind, redirectUris, verified, createdAt, updatedAt) VALUES (?, ?, ?, '[]', 0, ?, ?)",
        )
        .bind(format!("oc-{client_id}"))
        .bind(client_id)
        .bind(kind)
        .bind(created_at)
        .bind(created_at)
        .execute(&pool)
        .await
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO oauthConsent (id, clientId, userId, scopes, resources, createdAt, updatedAt) \
         VALUES ('g1', 'c', 'a1', 'apps', 'r', 0, 0)",
    )
    .execute(&pool)
    .await
    .unwrap();
    for (hash, expires_at) in [
        ("t-old", now - 1),
        ("t-live", now + 86_400_000),
        ("t-edge", now),
    ] {
        sqlx::query(
            "INSERT INTO oauthAccessToken (id, token, clientId, userId, referenceId, scopes, expiresAt, createdAt) VALUES (?, ?, 'c', 'a1', 'g1', 'apps', ?, 0)",
        )
        .bind(hash)
        .bind(hash)
        .bind(expires_at)
        .execute(&pool)
        .await
        .unwrap();
    }
    let (requests, tokens, clients) = auth::oauth::prune_expired(&pool, now).await.unwrap();
    assert_eq!((requests, tokens, clients), (1, 1, 1));
    let kept_requests: Vec<String> = sqlx::query_scalar("SELECT id FROM oauth_request ORDER BY id")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(kept_requests, vec!["r-edge", "r-live"]);
    let kept_tokens: Vec<String> =
        sqlx::query_scalar("SELECT token FROM oauthAccessToken ORDER BY token")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(kept_tokens, vec!["t-edge", "t-live"]);
    let kept_clients: Vec<String> =
        sqlx::query_scalar("SELECT clientId FROM oauthClient ORDER BY clientId")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(kept_clients, vec!["c", "cimd-old", "dcr-fresh"]);
}

#[tokio::test]
async fn reviewer_password_sign_in_admits_a_listed_account_without_a_code() {
    let pool = test_pool().await;
    let (config, codes) = test_config();
    let (account_id, terms_ok) = auth::reviewer_sign_in(
        &pool,
        &config,
        "Review@Example.COM",
        REVIEW_PASSWORD,
        Some("10.0.0.7"),
    )
    .await
    .unwrap();
    assert!(!terms_ok, "a fresh reviewer owes the terms step");
    let (email,): (String,) = sqlx::query_as("SELECT email FROM user WHERE id = ?")
        .bind(&account_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(email, REVIEW_EMAIL, "the email is normalized");
    assert!(
        codes.lock().unwrap().is_empty(),
        "password sign-in mints no email code"
    );
}

#[tokio::test]
async fn reviewer_password_errors_are_generic_and_banned_is_forbidden() {
    let pool = test_pool().await;
    let (config, _) = test_config();
    let wrong = auth::reviewer_sign_in(&pool, &config, REVIEW_EMAIL, "wrong", None)
        .await
        .unwrap_err();
    let unlisted = auth::reviewer_sign_in(
        &pool,
        &config,
        "stranger@example.com",
        REVIEW_PASSWORD,
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(wrong.code, "invalid_credentials");
    assert_eq!(unlisted.code, "invalid_credentials");
    assert_eq!(
        wrong.user_message, unlisted.user_message,
        "the form must not reveal allowlist membership"
    );
    assert_eq!(wrong.message, unlisted.message);

    auth::reviewer_sign_in(&pool, &config, REVIEW_EMAIL, REVIEW_PASSWORD, None)
        .await
        .unwrap();
    sqlx::query("UPDATE user SET banned = 1 WHERE email = ?")
        .bind(REVIEW_EMAIL)
        .execute(&pool)
        .await
        .unwrap();
    let banned = auth::reviewer_sign_in(&pool, &config, REVIEW_EMAIL, REVIEW_PASSWORD, None)
        .await
        .unwrap_err();
    assert_eq!(banned.code, "forbidden");
}

#[tokio::test]
async fn reviewer_password_sign_in_limits_per_email_before_hashing() {
    let pool = test_pool().await;
    let (config, _) = test_config();
    for attempt in 0..5 {
        let err = auth::reviewer_sign_in(&pool, &config, REVIEW_EMAIL, "wrong", None)
            .await
            .unwrap_err();
        assert_eq!(err.code, "invalid_credentials", "attempt {attempt}");
    }
    let limited = auth::reviewer_sign_in(&pool, &config, REVIEW_EMAIL, REVIEW_PASSWORD, None)
        .await
        .unwrap_err();
    assert_eq!(limited.code, "rate_limited");
    assert!(
        limited.retry_after_s.is_some_and(|s| s > 0 && s <= 900),
        "{limited:?}"
    );
}

#[tokio::test]
async fn reviewer_password_limit_counts_only_failures_per_ip() {
    let pool = test_pool().await;
    let (config, _) = test_config();
    // A reviewer connecting several clients signs in often: successes never
    // count toward the lockout.
    for attempt in 0..7 {
        auth::reviewer_sign_in(
            &pool,
            &config,
            REVIEW_EMAIL,
            REVIEW_PASSWORD,
            Some("198.51.100.7"),
        )
        .await
        .unwrap_or_else(|err| panic!("sign-in {attempt}: {err:?}"));
    }
    // A stranger who knows the address burns the failure budget from their IP…
    for _ in 0..5 {
        let err =
            auth::reviewer_sign_in(&pool, &config, REVIEW_EMAIL, "wrong", Some("203.0.113.9"))
                .await
                .unwrap_err();
        assert_eq!(err.code, "invalid_credentials");
    }
    let locked = auth::reviewer_sign_in(
        &pool,
        &config,
        REVIEW_EMAIL,
        REVIEW_PASSWORD,
        Some("203.0.113.9"),
    )
    .await
    .unwrap_err();
    assert_eq!(locked.code, "rate_limited", "the stranger's IP is locked");
    // …but the reviewer's own IP still signs in.
    auth::reviewer_sign_in(
        &pool,
        &config,
        REVIEW_EMAIL,
        REVIEW_PASSWORD,
        Some("198.51.100.7"),
    )
    .await
    .expect("the reviewer is not locked out by someone else's failures");
}

#[tokio::test]
async fn reviewer_password_sign_in_works_while_signup_is_closed() {
    let pool = test_pool().await;
    let (mut config, _) = test_config();
    config.signup_open = false;
    let (account_id, _) =
        auth::reviewer_sign_in(&pool, &config, REVIEW_EMAIL, REVIEW_PASSWORD, None)
            .await
            .unwrap();
    assert!(!account_id.is_empty());
}

#[tokio::test]
async fn send_code_refuses_a_review_email_with_no_code_or_row() {
    let pool = test_pool().await;
    let (mut config, codes) = test_config();
    config.signup_open = false;
    let err = auth::send_code(&pool, &config, REVIEW_EMAIL, Some("10.0.0.8"))
        .await
        .unwrap_err();
    assert_eq!(err.code, "password_required");
    assert!(codes.lock().unwrap().is_empty(), "no code was sent");
    let verification: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM verification")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(verification, 0, "no verification row is created");
    let refused = auth::verify_code_core(&pool, &config, REVIEW_EMAIL, "123456", None)
        .await
        .unwrap_err();
    assert_eq!(refused.code, "password_required");
}

#[tokio::test]
async fn password_sign_in_authorizes_without_an_email_code() {
    let flow = flow().await;
    let redirect_uri = "https://app.example/cb";
    let client_id = dcr_client(&flow.app, redirect_uri).await;
    let (status, _, body) = send(&flow.app, get(&authorize_url(&client_id, redirect_uri))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body.contains("Review account? Sign in with a password"),
        "the password form is on the page: {body}"
    );
    let request_id = hidden(&body, "request_id");
    let csrf = hidden(&body, "csrf");

    // A wrong CSRF refuses before any password work.
    let (status, _, _) = send(
        &flow.app,
        post_form(
            "/oauth/authorize",
            &form(&[
                ("request_id", &request_id),
                ("csrf", "not-the-csrf"),
                ("step", "password"),
                ("email", REVIEW_EMAIL),
                ("password", REVIEW_PASSWORD),
            ]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, headers, body) = send(
        &flow.app,
        post_form(
            "/oauth/authorize",
            &form(&[
                ("request_id", &request_id),
                ("csrf", &csrf),
                ("step", "password"),
                ("email", REVIEW_EMAIL),
                ("password", REVIEW_PASSWORD),
            ]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("Terms"), "first sign-in owes terms: {body}");
    let session = set_session(&headers);
    assert!(
        flow.codes.lock().unwrap().is_empty(),
        "no email code was sent for the password flow"
    );

    let (status, _, body) = send(
        &flow.app,
        post_form(
            "/oauth/authorize",
            &form(&[
                ("request_id", &request_id),
                ("csrf", &csrf),
                ("step", "terms"),
                ("accept", "yes"),
            ]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("Allow"), "consent follows terms: {body}");

    let params = allow(&flow, &request_id, &csrf, &session).await;
    let tokens: serde_json::Value = exchange(&flow, &client_id, &params, redirect_uri).await;
    let principal = auth::resolve_bearer(
        &flow.state.pool,
        &flow.state.config,
        tokens["access_token"].as_str().unwrap(),
    )
    .await
    .unwrap()
    .expect("password sign-in mints a working token");
    assert_eq!(principal.email, REVIEW_EMAIL);
}

#[test]
fn dummy_review_hash_is_a_valid_argon2id_phc() {
    // Unlisted emails verify against this hash for timing symmetry; a value
    // that fails to parse would return early and leak allowlist membership.
    let parsed = argon2::password_hash::PasswordHash::new(crate::auth::DUMMY_REVIEW_PHC)
        .expect("the dummy review hash parses");
    assert_eq!(parsed.algorithm.as_str(), "argon2id");
    assert!(parsed.hash.is_some(), "the dummy hash carries output bytes");
    assert!(
        crate::access::has_default_argon2_cost(&parsed),
        "the dummy hash keeps the cost `outer hash-password` produces"
    );
}

/// A blocklisted domain is refused at sign-up, including subdomains of a
/// listed domain — but an account that already exists on one still signs in
/// (the list never locks anyone out).
#[tokio::test]
async fn disposable_blocklist_refuses_new_signups_but_not_existing() {
    let pool = test_pool().await;
    let (config, _codes) = test_config();

    let err = auth::send_code(&pool, &config, "new@0-mail.com", None)
        .await
        .unwrap_err();
    assert_eq!(err.code, "disposable_email");
    assert!(
        err.user_message.is_some_and(|message| !message.is_empty()),
        "refusal carries a user-facing message"
    );

    let err = auth::send_code(&pool, &config, "new@sub.0-mail.com", None)
        .await
        .unwrap_err();
    assert_eq!(err.code, "disposable_email", "subdomains are refused too");

    // A lookalike that merely ends in the domain is a different domain.
    auth::send_code(&pool, &config, "new@not-0-mail.com", None)
        .await
        .unwrap();

    // An existing account on a blocklisted domain signs in untouched.
    crate::apps::ensure_account(&pool, "old@0-mail.com")
        .await
        .unwrap();
    auth::send_code(&pool, &config, "old@0-mail.com", None)
        .await
        .unwrap();
}

/// Plus-address variants share one OTP bucket: five sends across `u+1`…
/// `u+5` admit the sixth send nowhere, while distinct base addresses keep
/// their own buckets.
#[tokio::test]
async fn plus_variants_share_the_otp_limit() {
    let pool = test_pool().await;
    let (config, _codes) = test_config();

    for index in 1..=5 {
        auth::send_code(&pool, &config, &format!("u+{index}@example.com"), None)
            .await
            .unwrap();
    }
    let err = auth::send_code(&pool, &config, "u+6@example.com", None)
        .await
        .unwrap_err();
    assert_eq!(err.code, "rate_limited");
    assert!(err.retry_after_s.is_some_and(|retry| retry > 0));

    // A different base address is unaffected by `u`'s bucket.
    auth::send_code(&pool, &config, "v+1@example.com", None)
        .await
        .unwrap();
}

/// First-touch signup attribution on the email-code path: the values arrive
/// only at creation, and a later sign-in with different values changes
/// nothing.
/// One `user` row's six signup columns, in storage order.
type AttributionRow = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);
#[tokio::test]
async fn signup_attribution_email_code_flow_is_first_touch_only() {
    use crate::auth::attribution::SignupAttribution;

    let pool = test_pool().await;
    let (config, codes) = test_config();
    let first = SignupAttribution {
        source: Some("x".to_string()),
        medium: None,
        campaign: Some("launch".to_string()),
        referrer: None,
        lang: Some("en".to_string()),
        via: None,
    };
    auth::send_code(&pool, &config, "ana@example.com", None)
        .await
        .unwrap();
    let code = captured(&codes, "ana@example.com");
    let (account_id, _) =
        auth::verify_code_attributed(&pool, &config, "ana@example.com", &code, None, Some(&first))
            .await
            .unwrap();
    let row: AttributionRow = sqlx::query_as(
        "SELECT signupSource, signupMedium, signupCampaign, signupReferrer, signupLang, signupVia \
         FROM user WHERE id = ?",
    )
    .bind(&account_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        row,
        (
            Some("x".to_string()),
            None,
            Some("launch".to_string()),
            None,
            Some("en".to_string()),
            None,
        )
    );

    // A second sign-in with different attribution leaves the stored row alone.
    auth::send_code(&pool, &config, "ana@example.com", None)
        .await
        .unwrap();
    let code = captured(&codes, "ana@example.com");
    let second = SignupAttribution {
        source: Some("other".to_string()),
        medium: Some("email".to_string()),
        campaign: None,
        referrer: Some("evil.example".to_string()),
        lang: Some("pl".to_string()),
        via: Some("Evil".to_string()),
    };
    let (again_id, _) = auth::verify_code_attributed(
        &pool,
        &config,
        "ana@example.com",
        &code,
        None,
        Some(&second),
    )
    .await
    .unwrap();
    assert_eq!(again_id, account_id);
    let row: AttributionRow = sqlx::query_as(
        "SELECT signupSource, signupMedium, signupCampaign, signupReferrer, signupLang, signupVia \
         FROM user WHERE id = ?",
    )
    .bind(&account_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        row,
        (
            Some("x".to_string()),
            None,
            Some("launch".to_string()),
            None,
            Some("en".to_string()),
            None,
        )
    );
}

/// The OAuth authorize flow carries attribution from the authorize URL to
/// the created account and stamps the client's name as `signupVia`.
#[tokio::test]
async fn signup_attribution_oauth_flow_sets_source_and_via() {
    let flow = flow().await;
    let client_id = dcr_client(&flow.app, "https://app.example/cb").await;
    let url = format!(
        "{}&utm_source=x&utm_campaign=launch&src_lang=en",
        authorize_url(&client_id, "https://app.example/cb")
    );
    let (status, _, body) = send(&flow.app, get(&url)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let request_id = hidden(&body, "request_id");
    let csrf = hidden(&body, "csrf");

    let email = "oauth-attr@example.com";
    let (status, _, body) = send(
        &flow.app,
        post_form(
            "/oauth/authorize",
            &form(&[
                ("request_id", &request_id),
                ("csrf", &csrf),
                ("step", "email"),
                ("email", email),
            ]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let code = captured(&flow.codes, email);

    let (status, _, body) = send(
        &flow.app,
        post_form(
            "/oauth/authorize",
            &form(&[
                ("request_id", &request_id),
                ("csrf", &csrf),
                ("step", "code"),
                ("email", email),
                ("code", &code),
            ]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("Terms"), "first sign-in owes terms: {body}");

    let row: (
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    ) = sqlx::query_as(
        "SELECT signupSource, signupCampaign, signupLang, signupVia FROM user WHERE email = ?",
    )
    .bind(email)
    .fetch_one(&flow.state.pool)
    .await
    .unwrap();
    assert_eq!(
        row,
        (
            Some("x".to_string()),
            Some("launch".to_string()),
            Some("en".to_string()),
            Some("Flow App".to_string()),
        ),
        "attribution from the authorize URL plus the DCR client name"
    );
}

/// Studio's first-party shape in tests: an https origin (no loopback
/// exception applies). Nothing is ever fetched from it — the client is
/// known from config — so no server listens there.
const STUDIO_ORIGIN: &str = "https://studio.example";
const STUDIO_CLIENT: &str = "https://studio.example/oauth/client.json";
const STUDIO_CALLBACK: &str = "https://studio.example/auth/callback";
const STUDIO_SCOPE: &str = "studio";

/// A flow with Studio configured (production: `https://studio.outer.now`).
async fn studio_flow_with(accounts: crate::config::StudioAllowlist) -> Flow {
    let pool = test_pool().await;
    let (mut config, codes) = test_config();
    config.studio = Some(crate::config::StudioConfig {
        origin: STUDIO_ORIGIN.to_string(),
        accounts,
        exec: None,
    });
    let state = AuthState { pool, config };
    let app = app_with(&state);
    Flow { app, state, codes }
}

/// Studio configured with an open allowlist.
async fn studio_flow() -> Flow {
    studio_flow_with(crate::config::StudioAllowlist::All).await
}

/// The first-party authorize URL: Studio's client id and callback, scope
/// exactly `studio`, the Studio origin as resource.
fn fp_authorize_url(state_param: &str) -> String {
    let query = form(&[
        ("response_type", "code"),
        ("client_id", STUDIO_CLIENT),
        ("redirect_uri", STUDIO_CALLBACK),
        ("code_challenge", &tokens::pkce_s256(VERIFIER)),
        ("code_challenge_method", "S256"),
        ("scope", STUDIO_SCOPE),
        ("resource", STUDIO_ORIGIN),
        ("state", state_param),
    ]);
    format!("/oauth/authorize?{query}")
}

/// Email → code → (terms when owed) → the callback page. Returns request
/// id, csrf, session cookie and callback params. Asserts no consent page
/// appears anywhere: the bodies name Studio, never consent.
async fn fp_sign_in(
    flow: &Flow,
    email: &str,
    state_param: &str,
) -> (String, String, String, HashMap<String, String>) {
    let (status, _, body) = send(&flow.app, get(&fp_authorize_url(state_param))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("Studio"), "{body}");
    assert!(!body.contains(">Allow<"), "no consent page: {body}");
    let request_id = hidden(&body, "request_id");
    let csrf = hidden(&body, "csrf");

    let (status, _, body) = send(
        &flow.app,
        post_form(
            "/oauth/authorize",
            &form(&[
                ("request_id", &request_id),
                ("csrf", &csrf),
                ("step", "email"),
                ("email", email),
            ]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let code = captured(&flow.codes, &email.to_lowercase());

    let (status, headers, body) = send(
        &flow.app,
        post_form(
            "/oauth/authorize",
            &form(&[
                ("request_id", &request_id),
                ("csrf", &csrf),
                ("step", "code"),
                ("email", email),
                ("code", &code),
            ]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let session = set_session(&headers);
    assert!(!body.contains(">Allow<"), "no consent page: {body}");
    let body = if body.contains("Terms") {
        let (status, _, body) = send(
            &flow.app,
            post_form(
                "/oauth/authorize",
                &form(&[
                    ("request_id", &request_id),
                    ("csrf", &csrf),
                    ("step", "terms"),
                    ("accept", "yes"),
                ]),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    } else {
        body
    };
    assert!(!body.contains(">Allow<"), "no consent page: {body}");
    assert!(body.contains("Returning to"), "{body}");
    let params = return_query(&body);
    assert_eq!(params.get("state").map(String::as_str), Some(state_param));
    assert_eq!(params.get("iss").map(String::as_str), Some(ISSUER));
    assert!(params.contains_key("code"), "{params:?}");
    (request_id, csrf, session, params)
}

/// `GET /oauth/account` with an optional bearer token.
async fn get_account(flow: &Flow, token: Option<&str>) -> (StatusCode, HeaderMap, String) {
    let mut req = Request::get("/oauth/account").body(Body::empty()).unwrap();
    if let Some(token) = token {
        req.headers_mut()
            .insert("authorization", format!("Bearer {token}").parse().unwrap());
    }
    send(&flow.app, req).await
}

/// Redeem a first-party code. Asserts the token shape: exactly
/// `access_token`, `token_type`, `expires_in` and `scope` — no refresh
/// token — with scope `studio`.
async fn fp_exchange(
    flow: &Flow,
    params: &HashMap<String, String>,
) -> (StatusCode, serde_json::Value) {
    let body = form(&[
        ("grant_type", "authorization_code"),
        ("client_id", STUDIO_CLIENT),
        ("code", params["code"].as_str()),
        ("redirect_uri", STUDIO_CALLBACK),
        ("code_verifier", VERIFIER),
        ("resource", STUDIO_ORIGIN),
    ]);
    let (status, headers, body) = send(&flow.app, post_form("/oauth/token", &body)).await;
    assert_eq!(headers.get("cache-control").unwrap(), "no-store");
    (status, body.parse().unwrap_or(serde_json::Value::Null))
}

#[tokio::test]
async fn studio_first_party_signs_in_with_a_302_and_no_consent() {
    let flow = studio_flow().await;
    // Not signed in: the normal sign-in page, naming Studio.
    let (status, _, body) = send(&flow.app, get(&fp_authorize_url("s1"))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("Send code"), "{body}");

    // Through code sign-in straight to the callback: no consent page on
    // any step, and the token carries scope `studio` with no refresh.
    let (_request_id, _csrf, _session, params) = fp_sign_in(&flow, "ana@example.com", "s1").await;
    let (status, tokens) = fp_exchange(&flow, &params).await;
    assert_eq!(status, StatusCode::OK, "{tokens}");
    assert_eq!(tokens["token_type"], "Bearer");
    assert_eq!(tokens["scope"], "studio");
    assert!(tokens["refresh_token"].is_null(), "{tokens}");
    assert!(tokens["expires_in"].as_i64().unwrap_or(0) > 0, "{tokens}");
    let access = tokens["access_token"].as_str().unwrap().to_string();

    let (status, _, body) = get_account(&flow, Some(&access)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let doc: serde_json::Value = body.parse().unwrap();
    assert!(doc["account_id"].as_str().is_some_and(|id| !id.is_empty()));
    assert!(doc["display_name"].is_null(), "{doc}");
    assert!(doc["plan"].as_str().is_some(), "{doc}");
    assert!(
        doc["expires_at"].as_i64().unwrap_or(0) > auth::now_ms(),
        "{doc}"
    );
}

#[tokio::test]
async fn studio_returning_session_gets_a_302_with_the_code() {
    let flow = studio_flow().await;
    let (_request_id, _csrf, session, _params) = fp_sign_in(&flow, "ana@example.com", "s2").await;

    let mut req = get(&fp_authorize_url("s2-again"));
    req.headers_mut().insert("cookie", session.parse().unwrap());
    let (status, headers, _) = send(&flow.app, req).await;
    assert_eq!(status, StatusCode::FOUND);
    let location = headers
        .get("location")
        .expect("302 carries Location")
        .to_str()
        .unwrap()
        .to_string();
    let url = url::Url::parse(&location).unwrap();
    assert_eq!(
        format!(
            "{}://{}{}",
            url.scheme(),
            url.host_str().unwrap(),
            url.path()
        ),
        STUDIO_CALLBACK,
        "{location}"
    );
    let params: HashMap<String, String> = url
        .query_pairs()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect();
    assert_eq!(params.get("state").map(String::as_str), Some("s2-again"));
    assert_eq!(params.get("iss").map(String::as_str), Some(ISSUER));
    assert!(params.contains_key("code"), "{params:?}");

    // The 302 code redeems like any other.
    let (status, tokens) = fp_exchange(&flow, &params).await;
    assert_eq!(status, StatusCode::OK, "{tokens}");
    let access = tokens["access_token"].as_str().unwrap().to_string();
    let (status, _, _) = get_account(&flow, Some(&access)).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn studio_login_state_returns_untouched() {
    let flow = studio_flow().await;
    // Reserved characters must round-trip exactly, on both the POST path
    // (`<meta refresh>`) and the GET path (302 `Location`).
    let state_param = "fp state +/=&?רק";
    let (_request_id, _csrf, session, params) =
        fp_sign_in(&flow, "ana@example.com", state_param).await;
    assert_eq!(params.get("state").map(String::as_str), Some(state_param));

    let mut req = get(&fp_authorize_url(state_param));
    req.headers_mut().insert("cookie", session.parse().unwrap());
    let (status, headers, _) = send(&flow.app, req).await;
    assert_eq!(status, StatusCode::FOUND);
    let location = headers.get("location").unwrap().to_str().unwrap();
    let url = url::Url::parse(location).unwrap();
    let back: HashMap<String, String> = url
        .query_pairs()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect();
    assert_eq!(back.get("state").map(String::as_str), Some(state_param));
}

#[tokio::test]
async fn studio_closed_account_gets_403_never_a_code() {
    // One pool, two configs: the first signs the account in, the second
    // denies it — the allowlist is live config, not baked at sign-in.
    let pool = test_pool().await;
    let (mut open_config, open_codes) = test_config();
    open_config.studio = Some(crate::config::StudioConfig {
        origin: STUDIO_ORIGIN.to_string(),
        accounts: crate::config::StudioAllowlist::All,
        exec: None,
    });
    let open_state = AuthState {
        pool: pool.clone(),
        config: open_config,
    };
    let open_app = app_with(&open_state);
    let open = Flow {
        app: open_app,
        state: open_state,
        codes: open_codes,
    };
    let (_request_id, _csrf, session, _params) =
        fp_sign_in(&open, "ana@example.com", "denied").await;

    let (mut closed_config, closed_codes) = test_config();
    closed_config.studio = Some(crate::config::StudioConfig {
        origin: STUDIO_ORIGIN.to_string(),
        accounts: crate::config::StudioAllowlist::Ids(
            ["someone-else".to_string()].into_iter().collect(),
        ),
        exec: None,
    });
    let closed_state = AuthState {
        pool: pool.clone(),
        config: closed_config,
    };
    let closed_app = app_with(&closed_state);
    let closed = Flow {
        app: closed_app,
        state: closed_state,
        codes: closed_codes,
    };

    // Returning session: 403 before terms, before any code.
    let mut req = get(&fp_authorize_url("denied"));
    req.headers_mut().insert("cookie", session.parse().unwrap());
    let (status, _, body) = send(&closed.app, req).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.contains("Studio is not open yet"), "{body}");

    // After code sign-in: the account owes terms, but the 403 lands first.
    let (status, _, body) = send(&closed.app, get(&fp_authorize_url("denied-2"))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let request_id = hidden(&body, "request_id");
    let csrf = hidden(&body, "csrf");
    let (status, _, _) = send(
        &closed.app,
        post_form(
            "/oauth/authorize",
            &form(&[
                ("request_id", &request_id),
                ("csrf", &csrf),
                ("step", "email"),
                ("email", "zon@example.com"),
            ]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let code = captured(&closed.codes, "zon@example.com");
    let (status, headers, body) = send(
        &closed.app,
        post_form(
            "/oauth/authorize",
            &form(&[
                ("request_id", &request_id),
                ("csrf", &csrf),
                ("step", "code"),
                ("email", "zon@example.com"),
                ("code", &code),
            ]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.contains("Studio is not open yet"), "{body}");
    assert!(
        body.contains("/console"),
        "the closed door links the console, no dead end: {body}"
    );
    assert!(
        headers.get_all("set-cookie").iter().any(|value| value
            .to_str()
            .unwrap_or("")
            .starts_with("__Host-outer_sid=")),
        "the closed door still signs in to Outer: {headers:?}"
    );
    assert!(
        !body.contains("Terms"),
        "no terms for a closed account: {body}"
    );

    let (code_hash,): (Option<String>,) =
        sqlx::query_as("SELECT code_hash FROM oauth_request WHERE id = ?")
            .bind(&request_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(
        code_hash.is_none(),
        "a closed account is never issued a code"
    );

    // Unset allowlist admits nobody either.
    let (mut unset_config, _) = test_config();
    unset_config.studio = Some(crate::config::StudioConfig {
        origin: STUDIO_ORIGIN.to_string(),
        accounts: crate::config::StudioAllowlist::Nobody,
        exec: None,
    });
    assert!(!unset_config.studio.as_ref().unwrap().accounts.allows("ana"));
}

#[tokio::test]
async fn studio_foreign_client_asking_for_studio_is_refused() {
    let bare = flow().await;
    let flow = studio_flow().await;
    let redirect_uri = "https://app.example/cb";
    let client_id = dcr_client(&flow.app, redirect_uri).await;
    // Any other client asking for scope or resource `studio` is refused,
    // before any client-document fetch.
    for (scope, resource) in [
        ("studio", Some(STUDIO_ORIGIN)),
        ("studio offline_access", Some(STUDIO_ORIGIN)),
        ("apps", Some(STUDIO_ORIGIN)),
        ("studio", None),
        ("apps studio", Some(STUDIO_ORIGIN)),
    ] {
        let challenge = tokens::pkce_s256(VERIFIER);
        let mut pairs = vec![
            ("response_type", "code"),
            ("client_id", client_id.as_str()),
            ("redirect_uri", redirect_uri),
            ("code_challenge", challenge.as_str()),
            ("code_challenge_method", "S256"),
            ("scope", scope),
            ("state", "x"),
        ];
        if let Some(resource) = resource {
            pairs.push(("resource", resource));
        }
        let (status, _, body) = send(
            &flow.app,
            get(&format!("/oauth/authorize?{}", form(&pairs))),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "{scope:?} {resource:?}: {body}"
        );
    }
    // Unset, `studio` is an unknown scope and the Studio origin an unknown
    // resource, byte for byte as before.
    let (status, _, body) = send(
        &bare.app,
        get(&format!(
            "/oauth/authorize?{}",
            form(&[
                ("response_type", "code"),
                ("client_id", client_id.as_str()),
                ("redirect_uri", redirect_uri),
                ("code_challenge", tokens::pkce_s256(VERIFIER).as_str()),
                ("code_challenge_method", "S256"),
                ("scope", "studio"),
                ("state", "x"),
            ])
        )),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body.contains("apps offline_access") && !body.contains("studio"),
        "{body}"
    );
}

#[tokio::test]
async fn studio_client_asking_for_anything_else_is_refused() {
    let flow = studio_flow().await;
    // The Studio client id on its own callback asking for anything but
    // exactly scope `studio` on the Studio resource is refused — and a
    // wrong redirect never reaches a fetch either.
    for (redirect_uri, scope, resource) in [
        (STUDIO_CALLBACK, "apps", Some(RESOURCE)),
        (
            STUDIO_CALLBACK,
            "studio offline_access",
            Some(STUDIO_ORIGIN),
        ),
        (STUDIO_CALLBACK, "studio", Some(RESOURCE)),
        (STUDIO_CALLBACK, "studio", None),
        ("https://evil.example/cb", "studio", Some(STUDIO_ORIGIN)),
    ] {
        let challenge = tokens::pkce_s256(VERIFIER);
        let mut pairs = vec![
            ("response_type", "code"),
            ("client_id", STUDIO_CLIENT),
            ("redirect_uri", redirect_uri),
            ("code_challenge", challenge.as_str()),
            ("code_challenge_method", "S256"),
            ("scope", scope),
            ("state", "x"),
        ];
        if let Some(resource) = resource {
            pairs.push(("resource", resource));
        }
        let (status, _, body) = send(
            &flow.app,
            get(&format!("/oauth/authorize?{}", form(&pairs))),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "{redirect_uri} {scope} {resource:?}: {body}"
        );
        assert!(!body.contains(">Allow<"), "refused, never consent: {body}");
    }
}

#[tokio::test]
async fn studio_session_must_be_alive_at_the_exchange() {
    let flow = studio_flow().await;
    let (_request_id, _csrf, _session, params) =
        fp_sign_in(&flow, "ana@example.com", "alive").await;
    sqlx::query("DELETE FROM session")
        .execute(&flow.state.pool)
        .await
        .unwrap();
    let (status, body) = fp_exchange(&flow, &params).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "invalid_grant");
}

/// A forged first-party decision mints nothing: no consent page ever posts
/// one, so it is refused as an expired sign-in.
#[tokio::test]
async fn studio_forged_decision_mints_no_code() {
    let flow = studio_flow().await;
    let (status, _, body) = send(&flow.app, get(&fp_authorize_url("forged"))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let request_id = hidden(&body, "request_id");
    let csrf = hidden(&body, "csrf");
    let (status, _, _) = send(
        &flow.app,
        post_form(
            "/oauth/authorize",
            &form(&[
                ("request_id", &request_id),
                ("csrf", &csrf),
                ("step", "email"),
                ("email", "ana@example.com"),
            ]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let code = captured(&flow.codes, "ana@example.com");
    let (status, _, terms) = send(
        &flow.app,
        post_form(
            "/oauth/authorize",
            &form(&[
                ("request_id", &request_id),
                ("csrf", &csrf),
                ("step", "code"),
                ("email", "ana@example.com"),
                ("code", &code),
            ]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{terms}");
    assert!(terms.contains("Terms"), "fresh account owes terms: {terms}");
    // The terms page is showing, not consent: forging the decision must
    // not mint a code.
    let (status, _, body) = send(
        &flow.app,
        post_form(
            "/oauth/authorize",
            &form(&[
                ("request_id", &request_id),
                ("csrf", &csrf),
                ("step", "decision"),
                ("allow", "yes"),
            ]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (code_hash,): (Option<String>,) =
        sqlx::query_as("SELECT code_hash FROM oauth_request WHERE id = ?")
            .bind(&request_id)
            .fetch_one(&flow.state.pool)
            .await
            .unwrap();
    assert!(code_hash.is_none(), "a forged decision mints no code");
}

/// The ordinary decision has the same hole: it is only shown after the
/// terms step, but a forged decision can arrive first. The code waits for
/// accepted terms, read from the database.
#[tokio::test]
async fn forged_decision_before_terms_shows_terms_not_a_code() {
    let flow = flow().await;
    let redirect_uri = "https://app.example/cb";
    let client_id = dcr_client(&flow.app, redirect_uri).await;
    let (status, _, body) = send(&flow.app, get(&authorize_url(&client_id, redirect_uri))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let request_id = hidden(&body, "request_id");
    let csrf = hidden(&body, "csrf");
    let (status, _, _) = send(
        &flow.app,
        post_form(
            "/oauth/authorize",
            &form(&[
                ("request_id", &request_id),
                ("csrf", &csrf),
                ("step", "email"),
                ("email", "ana@example.com"),
            ]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let code = captured(&flow.codes, "ana@example.com");
    let (status, _, terms) = send(
        &flow.app,
        post_form(
            "/oauth/authorize",
            &form(&[
                ("request_id", &request_id),
                ("csrf", &csrf),
                ("step", "code"),
                ("email", "ana@example.com"),
                ("code", &code),
            ]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{terms}");
    assert!(terms.contains("Terms"), "fresh account owes terms: {terms}");
    let (status, _, body) = send(
        &flow.app,
        post_form(
            "/oauth/authorize",
            &form(&[
                ("request_id", &request_id),
                ("csrf", &csrf),
                ("step", "decision"),
                ("allow", "yes"),
            ]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("Terms"), "the code waits for terms: {body}");
    assert!(!body.contains(">Allow<"), "no consent yet: {body}");
    let (code_hash,): (Option<String>,) =
        sqlx::query_as("SELECT code_hash FROM oauth_request WHERE id = ?")
            .bind(&request_id)
            .fetch_one(&flow.state.pool)
            .await
            .unwrap();
    assert!(code_hash.is_none(), "a forged decision mints no code");
}

/// A temporary ban that ran out is the same as no ban on every check: the
/// account signs in, exchanges, reads `/oauth/account` and still resolves
/// on the MCP path — while a live temporary ban refuses the sign-in.
#[tokio::test]
async fn expired_temporary_ban_signs_in_again() {
    let flow = studio_flow().await;
    // Create the account and hold an MCP token for it: terms are accepted
    // from here on, so later code steps land on consent, not terms.
    let (_request_id, _csrf, _session, params) =
        fp_sign_in(&flow, "ana@example.com", "ban-new").await;
    let (status, _) = fp_exchange(&flow, &params).await;
    assert_eq!(status, StatusCode::OK);
    let redirect_uri = "https://app.example/cb";
    let client_id = dcr_client(&flow.app, redirect_uri).await;
    let (status, _, body) = send(&flow.app, get(&authorize_url(&client_id, redirect_uri))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let request_id = hidden(&body, "request_id");
    let csrf = hidden(&body, "csrf");
    let (status, _, _) = send(
        &flow.app,
        post_form(
            "/oauth/authorize",
            &form(&[
                ("request_id", &request_id),
                ("csrf", &csrf),
                ("step", "email"),
                ("email", "ana@example.com"),
            ]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let code = captured(&flow.codes, "ana@example.com");
    let (status, headers, body) = send(
        &flow.app,
        post_form(
            "/oauth/authorize",
            &form(&[
                ("request_id", &request_id),
                ("csrf", &csrf),
                ("step", "code"),
                ("email", "ana@example.com"),
                ("code", &code),
            ]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let session = set_session(&headers);
    assert!(body.contains(">Allow<"), "terms are accepted: {body}");
    let params = allow(&flow, &request_id, &csrf, &session).await;
    let apps_tokens: serde_json::Value = exchange(&flow, &client_id, &params, redirect_uri).await;
    let apps_access = apps_tokens["access_token"].as_str().unwrap().to_string();

    // Expired temporary ban: a full sign-in works again, on every check.
    sqlx::query("UPDATE user SET banned = 1, banExpires = ? WHERE email = 'ana@example.com'")
        .bind(auth::now_ms() - 1000)
        .execute(&flow.state.pool)
        .await
        .unwrap();
    let (_request_id, _csrf, _session, params) =
        fp_sign_in(&flow, "ana@example.com", "ban-expired").await;
    let (status, tokens) = fp_exchange(&flow, &params).await;
    assert_eq!(status, StatusCode::OK, "{tokens}");
    let access = tokens["access_token"].as_str().unwrap().to_string();
    let (status, _, _) = get_account(&flow, Some(&access)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        auth::resolve_bearer(&flow.state.pool, &flow.state.config, &apps_access)
            .await
            .unwrap()
            .is_some(),
        "an expired temporary ban no longer counts on the MCP path"
    );

    // Live temporary ban: the sign-in is refused at the email step.
    sqlx::query("UPDATE user SET banned = 1, banExpires = ? WHERE email = 'ana@example.com'")
        .bind(auth::now_ms() + 60_000)
        .execute(&flow.state.pool)
        .await
        .unwrap();
    let (status, _, body) = send(&flow.app, get(&fp_authorize_url("ban-live"))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let request_id = hidden(&body, "request_id");
    let csrf = hidden(&body, "csrf");
    let (status, _, body) = send(
        &flow.app,
        post_form(
            "/oauth/authorize",
            &form(&[
                ("request_id", &request_id),
                ("csrf", &csrf),
                ("step", "email"),
                ("email", "ana@example.com"),
            ]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    // And the MCP token stops resolving while the ban is live.
    assert!(
        auth::resolve_bearer(&flow.state.pool, &flow.state.config, &apps_access)
            .await
            .unwrap()
            .is_none(),
        "a live temporary ban still locks the MCP path"
    );
}

#[tokio::test]
async fn studio_token_dies_with_its_session() {
    let flow = studio_flow().await;
    let (_request_id, _csrf, _session, params) = fp_sign_in(&flow, "ana@example.com", "dies").await;
    let (status, tokens) = fp_exchange(&flow, &params).await;
    assert_eq!(status, StatusCode::OK, "{tokens}");
    let access = tokens["access_token"].as_str().unwrap().to_string();
    let (status, _, _) = get_account(&flow, Some(&access)).await;
    assert_eq!(status, StatusCode::OK);

    // Sign-out: the very next call 401s.
    sqlx::query("DELETE FROM session")
        .execute(&flow.state.pool)
        .await
        .unwrap();
    let (status, headers, _) = get_account(&flow, Some(&access)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(headers.contains_key("www-authenticate"));

    // Expiry: same answer.
    let (_request_id, _csrf, _session, params) =
        fp_sign_in(&flow, "ana@example.com", "dies-2").await;
    let (status, tokens) = fp_exchange(&flow, &params).await;
    assert_eq!(status, StatusCode::OK, "{tokens}");
    let access = tokens["access_token"].as_str().unwrap().to_string();
    sqlx::query("UPDATE session SET expiresAt = ?")
        .bind(auth::now_ms() - 1)
        .execute(&flow.state.pool)
        .await
        .unwrap();
    let (status, _, _) = get_account(&flow, Some(&access)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Sign-out-others kills exactly the other sessions: run the same
    // statement the console uses and watch the token die.
    let (_request_id, _csrf, session_cookie, params) =
        fp_sign_in(&flow, "ana@example.com", "dies-3").await;
    let (status, tokens) = fp_exchange(&flow, &params).await;
    assert_eq!(status, StatusCode::OK, "{tokens}");
    let access = tokens["access_token"].as_str().unwrap().to_string();
    let account_id: String =
        sqlx::query_scalar("SELECT id FROM user WHERE email = 'ana@example.com'")
            .fetch_one(&flow.state.pool)
            .await
            .unwrap();
    let (raw_current, _) = auth::create_session(&flow.state.pool, &account_id)
        .await
        .unwrap();
    crate::accounts::sign_out_others(
        &flow.state.pool,
        &account_id,
        &auth::session_hash(&raw_current),
    )
    .await
    .unwrap();
    let (status, _, _) = get_account(&flow, Some(&access)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let raw_old = session_cookie
        .strip_prefix("__Host-outer_sid=")
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    assert!(
        auth::account_from_session(&flow.state.pool, raw_old)
            .await
            .unwrap()
            .is_none(),
        "the console guard reads this lookup: no session, no account"
    );

    // A row whose session id NULLed out never passes, whatever else holds.
    let (_request_id, _csrf, _session, params) =
        fp_sign_in(&flow, "ana@example.com", "dies-4").await;
    let (status, tokens) = fp_exchange(&flow, &params).await;
    assert_eq!(status, StatusCode::OK, "{tokens}");
    let access = tokens["access_token"].as_str().unwrap().to_string();
    sqlx::query("UPDATE oauthAccessToken SET sessionId = NULL WHERE token = ?")
        .bind(tokens::sha256_hex(&access))
        .execute(&flow.state.pool)
        .await
        .unwrap();
    let (status, _, _) = get_account(&flow, Some(&access)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn studio_revoke_ends_the_session() {
    let flow = studio_flow().await;
    let (_request_id, _csrf, session_cookie, params) =
        fp_sign_in(&flow, "ana@example.com", "revoke").await;
    let (status, tokens) = fp_exchange(&flow, &params).await;
    assert_eq!(status, StatusCode::OK, "{tokens}");
    let access = tokens["access_token"].as_str().unwrap().to_string();
    let raw_old = session_cookie
        .strip_prefix("__Host-outer_sid=")
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    // Another session of the same account stays live.
    let account_id: String =
        sqlx::query_scalar("SELECT id FROM user WHERE email = 'ana@example.com'")
            .fetch_one(&flow.state.pool)
            .await
            .unwrap();
    let (raw_other, _) = auth::create_session(&flow.state.pool, &account_id)
        .await
        .unwrap();

    let (status, _, _) = send(
        &flow.app,
        post_form("/oauth/revoke", &form(&[("token", &access)])),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let gone: Option<(String,)> = sqlx::query_as("SELECT id FROM session WHERE token = ?")
        .bind(auth::session_hash(&raw_old))
        .fetch_optional(&flow.state.pool)
        .await
        .unwrap();
    assert!(
        gone.is_none(),
        "revoking the Studio token ends that session"
    );
    assert!(
        auth::account_from_session(&flow.state.pool, &raw_old)
            .await
            .unwrap()
            .is_none(),
        "the console guard reads this lookup: its next request is 401"
    );
    assert!(
        auth::account_from_session(&flow.state.pool, &raw_other)
            .await
            .unwrap()
            .is_some(),
        "other sessions are untouched"
    );
    let (status, _, _) = get_account(&flow, Some(&access)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // A Studio token never authenticates on the MCP path — resolve_bearer
    // only accepts Outer MCP-resource grants.
    assert!(
        auth::resolve_bearer(&flow.state.pool, &flow.state.config, &access)
            .await
            .unwrap()
            .is_none(),
        "Studio tokens never authenticate on the MCP path"
    );
}

/// Revoking a Studio token is scoped to that token and its session,
/// however often it is sent: a retry, or a revoke after sign-out-others
/// NULLed the binding, leaves the reused grant and every other session's
/// token live.
#[tokio::test]
async fn studio_revoke_is_idempotent_and_session_scoped() {
    let flow = studio_flow().await;
    let raw_session = |cookie: &str| {
        cookie
            .strip_prefix("__Host-outer_sid=")
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string()
    };
    let (_request_id, _csrf, cookie_a, params_a) =
        fp_sign_in(&flow, "ana@example.com", "scope-a").await;
    let (status, tokens_a) = fp_exchange(&flow, &params_a).await;
    assert_eq!(status, StatusCode::OK, "{tokens_a}");
    let token_a = tokens_a["access_token"].as_str().unwrap().to_string();
    let (_request_id, _csrf, _cookie_b, params_b) =
        fp_sign_in(&flow, "ana@example.com", "scope-b").await;
    let (status, tokens_b) = fp_exchange(&flow, &params_b).await;
    assert_eq!(status, StatusCode::OK, "{tokens_b}");
    let token_b = tokens_b["access_token"].as_str().unwrap().to_string();
    let raw_a = raw_session(&cookie_a);
    // One grant serves both sessions.
    let account_id: String =
        sqlx::query_scalar("SELECT id FROM user WHERE email = 'ana@example.com'")
            .fetch_one(&flow.state.pool)
            .await
            .unwrap();
    let (grants,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM oauthConsent WHERE userId = ?")
        .bind(&account_id)
        .fetch_one(&flow.state.pool)
        .await
        .unwrap();
    assert_eq!(grants, 1);

    // Revoking A ends A and deletes A's token row; B keeps working.
    let (status, _, _) = send(
        &flow.app,
        post_form("/oauth/revoke", &form(&[("token", &token_a)])),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        auth::account_from_session(&flow.state.pool, &raw_a)
            .await
            .unwrap()
            .is_none(),
        "A's session is gone"
    );
    let (status, _, _) = get_account(&flow, Some(&token_a)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _, _) = get_account(&flow, Some(&token_b)).await;
    assert_eq!(status, StatusCode::OK, "B's token survives A's revoke");

    // A retry finds no token row and falls through to a harmless 200: the
    // grant and B are untouched.
    let (status, _, _) = send(
        &flow.app,
        post_form("/oauth/revoke", &form(&[("token", &token_a)])),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = get_account(&flow, Some(&token_b)).await;
    assert_eq!(status, StatusCode::OK, "a retry kills nothing");

    // After sign-out-others NULLed B's binding, revoking B deletes B's
    // token row and nothing else; the third session keeps working.
    let (_request_id, _csrf, cookie_c, params_c) =
        fp_sign_in(&flow, "ana@example.com", "scope-c").await;
    let (status, tokens_c) = fp_exchange(&flow, &params_c).await;
    assert_eq!(status, StatusCode::OK, "{tokens_c}");
    let token_c = tokens_c["access_token"].as_str().unwrap().to_string();
    let raw_c = raw_session(&cookie_c);
    crate::accounts::sign_out_others(&flow.state.pool, &account_id, &auth::session_hash(&raw_c))
        .await
        .unwrap();
    let (status, _, _) = get_account(&flow, Some(&token_b)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _, _) = send(
        &flow.app,
        post_form("/oauth/revoke", &form(&[("token", &token_b)])),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (rows,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM oauthAccessToken WHERE token = ?")
        .bind(tokens::sha256_hex(&token_b))
        .fetch_one(&flow.state.pool)
        .await
        .unwrap();
    assert_eq!(rows, 0, "B's token row is gone");
    let (status, _, _) = get_account(&flow, Some(&token_c)).await;
    assert_eq!(status, StatusCode::OK, "C keeps working");
    let (grants,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM oauthConsent WHERE userId = ? AND revokedAt IS NULL")
            .bind(&account_id)
            .fetch_one(&flow.state.pool)
            .await
            .unwrap();
    assert_eq!(grants, 1, "the reused grant is never revoked");
}

#[tokio::test]
async fn studio_and_apps_tokens_are_refused_cross_product() {
    let flow = studio_flow().await;
    let (_request_id, _csrf, _session, params) =
        fp_sign_in(&flow, "ana@example.com", "cross").await;
    let (status, studio_tokens) = fp_exchange(&flow, &params).await;
    assert_eq!(status, StatusCode::OK, "{studio_tokens}");
    let studio_access = studio_tokens["access_token"].as_str().unwrap().to_string();

    let redirect_uri = "https://app.example/cb";
    let client_id = dcr_client(&flow.app, redirect_uri).await;
    // Same account as the Studio sign-in above: terms are already
    // accepted, so the code step lands on consent, not terms.
    let (status, _, body) = send(&flow.app, get(&authorize_url(&client_id, redirect_uri))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let request_id = hidden(&body, "request_id");
    let csrf = hidden(&body, "csrf");
    let (status, _, body) = send(
        &flow.app,
        post_form(
            "/oauth/authorize",
            &form(&[
                ("request_id", &request_id),
                ("csrf", &csrf),
                ("step", "email"),
                ("email", "ana@example.com"),
            ]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let code = captured(&flow.codes, "ana@example.com");
    let (status, headers, body) = send(
        &flow.app,
        post_form(
            "/oauth/authorize",
            &form(&[
                ("request_id", &request_id),
                ("csrf", &csrf),
                ("step", "code"),
                ("email", "ana@example.com"),
                ("code", &code),
            ]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        !body.contains("Terms"),
        "terms are already accepted: {body}"
    );
    let session = set_session(&headers);
    assert!(
        body.contains(">Allow<"),
        "the code step lands on consent: {body}"
    );
    let params = allow(&flow, &request_id, &csrf, &session).await;
    let apps_tokens: serde_json::Value = exchange(&flow, &client_id, &params, redirect_uri).await;
    let apps_access = apps_tokens["access_token"].as_str().unwrap().to_string();

    // Each token works on its own endpoint only.
    let (status, _, _) = get_account(&flow, Some(&studio_access)).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = get_account(&flow, Some(&apps_access)).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "an MCP token 401s at Studio's endpoint"
    );
    assert!(
        auth::resolve_bearer(&flow.state.pool, &flow.state.config, &studio_access)
            .await
            .unwrap()
            .is_none(),
        "a Studio token never resolves on the MCP path"
    );
    assert!(
        auth::resolve_bearer(&flow.state.pool, &flow.state.config, &apps_access)
            .await
            .unwrap()
            .is_some(),
        "the MCP token still resolves"
    );
}

#[tokio::test]
async fn studio_grants_are_not_connections_and_do_not_pile_up() {
    let flow = studio_flow().await;
    let (_request_id, _csrf, session, params) = fp_sign_in(&flow, "ana@example.com", "pile").await;
    let (status, _) = fp_exchange(&flow, &params).await;
    assert_eq!(status, StatusCode::OK);

    // Sign in again on the live session: a second token, same grant row.
    let mut req = get(&fp_authorize_url("pile-2"));
    req.headers_mut().insert("cookie", session.parse().unwrap());
    let (status, headers, _) = send(&flow.app, req).await;
    assert_eq!(status, StatusCode::FOUND);
    let location = headers.get("location").unwrap().to_str().unwrap();
    let url = url::Url::parse(location).unwrap();
    let params: HashMap<String, String> = url
        .query_pairs()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect();
    let (status, _) = fp_exchange(&flow, &params).await;
    assert_eq!(status, StatusCode::OK);

    let account_id: String =
        sqlx::query_scalar("SELECT id FROM user WHERE email = 'ana@example.com'")
            .fetch_one(&flow.state.pool)
            .await
            .unwrap();
    let connections = auth::list_connections(
        &flow.state.pool,
        flow.state.config.studio_origin(),
        &account_id,
    )
    .await
    .unwrap();
    assert!(
        connections.is_empty(),
        "sign-in is not a connection: {connections:?}"
    );
    let (grants,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM oauthConsent WHERE userId = ? AND revokedAt IS NULL")
            .bind(&account_id)
            .fetch_one(&flow.state.pool)
            .await
            .unwrap();
    assert_eq!(grants, 1, "the live grant is reused, not duplicated");
}

#[tokio::test]
async fn studio_suspends_and_deletes_like_other_grants() {
    let flow = studio_flow().await;
    let (_request_id, _csrf, _session, params) =
        fp_sign_in(&flow, "ana@example.com", "suspend").await;
    let (status, tokens) = fp_exchange(&flow, &params).await;
    assert_eq!(status, StatusCode::OK, "{tokens}");
    let access = tokens["access_token"].as_str().unwrap().to_string();

    sqlx::query("UPDATE user SET banned = 1 WHERE email = 'ana@example.com'")
        .execute(&flow.state.pool)
        .await
        .unwrap();
    let (status, headers, _) = get_account(&flow, Some(&access)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(headers.contains_key("www-authenticate"));

    sqlx::query("UPDATE user SET banned = 1, banExpires = ? WHERE email = 'ana@example.com'")
        .bind(auth::now_ms() - 1000)
        .execute(&flow.state.pool)
        .await
        .unwrap();
    let (status, _, _) = get_account(&flow, Some(&access)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "an expired temporary ban no longer counts"
    );

    sqlx::query("DELETE FROM user WHERE email = 'ana@example.com'")
        .execute(&flow.state.pool)
        .await
        .unwrap();
    let (status, headers, _) = get_account(&flow, Some(&access)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(headers.contains_key("www-authenticate"));
    let (grants,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM oauthConsent")
        .fetch_one(&flow.state.pool)
        .await
        .unwrap();
    assert_eq!(grants, 0, "oauthConsent cascades with the account");
    let (token_rows,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM oauthAccessToken WHERE token = ?")
            .bind(tokens::sha256_hex(&access))
            .fetch_one(&flow.state.pool)
            .await
            .unwrap();
    assert_eq!(token_rows, 0, "oauthAccessToken cascades with the account");
}

/// Pre-Studio rows store NULL resources: they mean Outer's MCP, so they
/// keep working there and never at `/oauth/account`.
#[tokio::test]
async fn studio_null_resource_rows_mean_outer_mcp() {
    let flow = studio_flow().await;
    let redirect_uri = "https://app.example/cb";
    let client_id = dcr_client(&flow.app, redirect_uri).await;
    let (request_id, csrf, session) =
        sign_in(&flow, &client_id, redirect_uri, "ana@example.com").await;
    let params = allow(&flow, &request_id, &csrf, &session).await;
    let tokens: serde_json::Value = exchange(&flow, &client_id, &params, redirect_uri).await;
    let access = tokens["access_token"].as_str().unwrap().to_string();

    sqlx::query("UPDATE oauthAccessToken SET resources = NULL WHERE token = ?")
        .bind(tokens::sha256_hex(&access))
        .execute(&flow.state.pool)
        .await
        .unwrap();
    assert!(
        auth::resolve_bearer(&flow.state.pool, &flow.state.config, &access)
            .await
            .unwrap()
            .is_some(),
        "a NULL-resource row still means Outer's MCP"
    );
    let (status, _, _) = get_account(&flow, Some(&access)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

/// Metadata lists `studio` only when configured. The publish connection —
/// the same client id with `/outer/callback`, `apps offline_access` and
/// Outer's MCP resource — stays an ordinary third-party flow with consent:
/// its document is fetched as today.
#[tokio::test]
async fn studio_metadata_and_publish_connection() {
    let flow = studio_flow().await;
    let (status, _, body) = send(&flow.app, get("/.well-known/oauth-authorization-server")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let doc: serde_json::Value = body.parse().unwrap();
    assert_eq!(
        doc["scopes_supported"],
        serde_json::json!(["apps", "offline_access", "studio"])
    );
    let (status, _, body) = send(&flow.app, get("/.well-known/oauth-protected-resource/mcp")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body.parse::<serde_json::Value>().unwrap()["scopes_supported"],
        serde_json::json!(["apps"])
    );

    // The publish connection serves its client document on loopback; the
    // origin is loopback so plain http is allowed there.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let doc_origin = origin.clone();
    let app = axum::Router::new().route(
        "/oauth/client.json",
        axum::routing::get(move || {
            let origin = doc_origin.clone();
            async move {
                axum::Json(serde_json::json!({
                    "client_id": format!("{origin}/oauth/client.json"),
                    "redirect_uris": [
                        format!("{origin}/auth/callback"),
                        format!("{origin}/outer/callback"),
                    ],
                    "client_name": "Studio",
                }))
            }
        }),
    );
    let _server = tokio::spawn(async move {
        axum::serve(listener, app.into_make_service())
            .await
            .unwrap();
    });
    let pool = test_pool().await;
    let (mut config, codes) = test_config();
    config.studio = Some(crate::config::StudioConfig {
        origin: origin.clone(),
        accounts: crate::config::StudioAllowlist::All,
        exec: None,
    });
    let state = AuthState { pool, config };
    let app = app_with(&state);
    let publish = Flow { app, state, codes };

    let client_id = format!("{origin}/oauth/client.json");
    let redirect_uri = format!("{origin}/outer/callback");
    let query = form(&[
        ("response_type", "code"),
        ("client_id", client_id.as_str()),
        ("redirect_uri", redirect_uri.as_str()),
        ("code_challenge", tokens::pkce_s256(VERIFIER).as_str()),
        ("code_challenge_method", "S256"),
        ("scope", SCOPE),
        ("resource", RESOURCE),
        ("state", "publish-state"),
    ]);
    let (status, _, body) = send(&publish.app, get(&format!("/oauth/authorize?{query}"))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body.contains("Send code"),
        "the publish connection signs in first: {body}"
    );
    assert!(
        !body.contains(">Allow<"),
        "no consent before sign-in: {body}"
    );
    let request_id = hidden(&body, "request_id");
    let csrf = hidden(&body, "csrf");

    let (status, _, body) = send(
        &publish.app,
        post_form(
            "/oauth/authorize",
            &form(&[
                ("request_id", &request_id),
                ("csrf", &csrf),
                ("step", "email"),
                ("email", "ana@example.com"),
            ]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let code = captured(&publish.codes, "ana@example.com");
    let (status, headers, body) = send(
        &publish.app,
        post_form(
            "/oauth/authorize",
            &form(&[
                ("request_id", &request_id),
                ("csrf", &csrf),
                ("step", "code"),
                ("email", "ana@example.com"),
                ("code", &code),
            ]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let session = set_session(&headers);
    let body = if body.contains("Terms") {
        let (status, _, body) = send(
            &publish.app,
            post_form(
                "/oauth/authorize",
                &form(&[
                    ("request_id", &request_id),
                    ("csrf", &csrf),
                    ("step", "terms"),
                    ("accept", "yes"),
                ]),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    } else {
        body
    };
    assert!(body.contains(">Allow<"), "consent before the code: {body}");
    let mut req = post_form(
        "/oauth/authorize",
        &form(&[
            ("request_id", &request_id),
            ("csrf", &csrf),
            ("step", "decision"),
            ("allow", "yes"),
        ]),
    );
    req.headers_mut().insert("cookie", session.parse().unwrap());
    let (status, _, body) = send(&publish.app, req).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let params = return_query(&body);
    assert_eq!(
        params.get("state").map(String::as_str),
        Some("publish-state")
    );
    let tokens: serde_json::Value = exchange(&publish, &client_id, &params, &redirect_uri).await;
    assert!(tokens["refresh_token"]
        .as_str()
        .is_some_and(|token| !token.is_empty()));
    let access = tokens["access_token"].as_str().unwrap().to_string();
    assert!(
        auth::resolve_bearer(&publish.state.pool, &publish.state.config, &access)
            .await
            .unwrap()
            .is_some(),
        "the publish token resolves on the MCP path"
    );
    let (status, _, _) = get_account(&publish, Some(&access)).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "an MCP token 401s at Studio's endpoint"
    );
}

/// All Studio users arrive through Studio's one address: bad tokens use up
/// the address's budget, but a valid token still gets its answer, counted
/// against its own account.
#[tokio::test]
async fn studio_account_budget_is_per_account_for_valid_tokens() {
    let flow = studio_flow().await;
    let (_request_id, _csrf, _session, params) =
        fp_sign_in(&flow, "ana@example.com", "budget").await;
    let (status, tokens) = fp_exchange(&flow, &params).await;
    assert_eq!(status, StatusCode::OK, "{tokens}");
    let access = tokens["access_token"].as_str().unwrap().to_string();
    let fill = async |key: &str| {
        fill_rate_events(&flow.state.pool, key, "oauth_account", 600, auth::now_ms()).await;
    };

    fill("ip:127.0.0.1").await;
    let (status, headers, body) = get_account(&flow, Some("outer_at_deadbeef")).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert!(headers.contains_key("retry-after"));
    assert!(body.contains("rate_limited"), "{body}");

    let (status, _, body) = get_account(&flow, Some(&access)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let doc: serde_json::Value = body.parse().unwrap();

    fill(&format!("account:{}", doc["account_id"].as_str().unwrap())).await;
    let (status, _, body) = get_account(&flow, Some(&access)).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
}
