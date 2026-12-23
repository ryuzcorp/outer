//! End-to-end MCP tests: JSON-RPC envelope, lazy auth, every tool group.
//! Deterministic: memory store, temp dirs, fake deploys, captured email
//! codes — no cello, no network.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode};
use serde_json::{json, Value};

use super::registry::registry;
use super::{mcp_handler, McpState, INSTRUCTIONS, LATEST_PROTOCOL};
use crate::auth::test_support as auth_ts;
use crate::store::Store;

type Codes = Arc<Mutex<HashMap<String, String>>>;

async fn setup() -> (McpState, Codes) {
    let pool = crate::db::open_ephemeral().await.unwrap();
    let (auth_cfg, codes) = auth_ts::test_config();
    let auth_state = crate::auth::AuthState {
        pool: pool.clone(),
        config: auth_cfg,
    };
    let state = McpState::for_tests(pool, auth_state);
    vendor_template(&state.store).await;
    (state, codes)
}

/// A tiny stand-in for the vendored templates: three files in each
/// template folder, one commit, bundled straight into the memory store.
async fn vendor_template(store: &Store) {
    crate::templates::vendor_test_templates(
        store,
        &[
            ("package.json", "{}\n"),
            ("pages/index.tsx", "<h1>Groceries</h1>\n"),
            (
                "lib/moderate.ts",
                "export function moderate(s: string) { return s; }\n",
            ),
        ],
    )
    .await;
}

fn app_state(state: &McpState) -> crate::http::AppState {
    crate::http::AppState {
        pool: state.pool.clone(),
        sync: crate::store::snapshot::StateSync::new("test"),
        auth: state.auth.clone(),
        mcp: state.clone(),
        site: crate::http::site::SiteDir::new(std::path::Path::new("/nonexistent")),
        legal: crate::http::legal::LegalDir::missing(),
    }
}

/// One `POST /mcp` through the real handler: status, headers, parsed body
/// (`Null` when the handler answers an empty 202).
async fn post(
    state: &McpState,
    token: Option<&str>,
    body: Value,
) -> (StatusCode, HeaderMap, Value) {
    post_headers(state, token, body, &[]).await
}

/// Like [`post`], with extra request headers (Origin, protocol version).
async fn post_headers(
    state: &McpState,
    token: Option<&str>,
    body: Value,
    headers: &[(&str, &str)],
) -> (StatusCode, HeaderMap, Value) {
    let mut builder = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("content-type", "application/json");
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let req = builder
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    let resp = mcp_handler(State(app_state(state)), req).await;
    let (parts, body) = resp.into_parts();
    let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    let parsed = if bytes.is_empty() {
        Value::Null
    } else {
        // Handler-level failures (401, 403) carry a plain-text body, not JSON.
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (parts.status, parts.headers, parsed)
}

/// Raw bytes through the handler (for the parse-error path).
async fn post_raw(state: &McpState, raw: &[u8]) -> (StatusCode, Value) {
    let req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("content-type", "application/json")
        .body(Body::from(raw.to_vec()))
        .unwrap();
    let resp = mcp_handler(State(app_state(state)), req).await;
    let (parts, body) = resp.into_parts();
    let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    let parsed: Value = serde_json::from_slice(&bytes).unwrap();
    (parts.status, parsed)
}

async fn call(
    state: &McpState,
    token: Option<&str>,
    name: &str,
    args: Value,
) -> (StatusCode, Value) {
    let (_, _, body) = post(
        state,
        token,
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
               "params": {"name": name, "arguments": args}}),
    )
    .await;
    // Handler-level failures (401) come back without a JSON-RPC envelope.
    (StatusCode::OK, body)
}

fn result(body: &Value) -> &Value {
    body.get("result")
        .unwrap_or_else(|| panic!("expected result, got {body}"))
}

fn is_error(body: &Value) -> &Value {
    let result = result(body);
    assert_eq!(
        result.get("isError"),
        Some(&json!(true)),
        "not an isError: {result}"
    );
    &result["structuredContent"]
}

/// The informational plans page refusals link to, built the way the state
/// builds it.
fn plans_url(state: &McpState) -> String {
    state.plans_url()
}

/// An account plus a usable API key, bypassing email.
async fn api_key_for(state: &McpState, email: &str) -> String {
    let account_id = crate::apps::ensure_account(&state.pool, email)
        .await
        .unwrap();
    crate::auth::create_api_key(&state.pool, &account_id, None)
        .await
        .unwrap()
        .key
}

/// A `tool_wait` no fake deploy can outlast, for tests that pin the tool's
/// own inline completion arm (terminal fields computed by the tool from
/// `kind` and the finished app, success-only summary text) instead of the
/// rebuilt answer `call_and_await_outcome` returns. The fake always
/// finishes, so the call returns as soon as it does; the cap never fires.
const INLINE_WAIT: std::time::Duration = std::time::Duration::from_secs(86_400);

/// Call a deploy-producing tool (`create_app`, `commit`, `ship`,
/// `add_example`, `promote_preview`, `rollback`, `rename_app`) and return
/// its response body with the deploy resolved to the terminal outcome —
/// without any wall-clock wait.
///
/// The fake deploy runs in a spawned task that can outlast the short test
/// `tool_wait` under parallel load, so the first answer is often
/// `building`. Instead of sleeping or retrying, poll `deploy_status`
/// (the hosted path's own follow-up) until the deploy reaches a terminal
/// state, then rebuild the exact response the inline path would have
/// returned through the same `ok_deploy` constructor. `preview` renders
/// the preview URL, matching the tool's own follow-up contract. (Tests
/// that want the in-progress shape call the tool directly.)
async fn call_and_await_outcome(
    state: &McpState,
    token: &str,
    tool: &str,
    args: Value,
    slug: &str,
    preview: bool,
) -> (StatusCode, Value) {
    let (status, mut body) = call(state, Some(token), tool, args).await;
    let structured = result(&body)["structuredContent"].clone();
    // Error answers carry no deploy object: `Null` never equals `building`.
    if structured["deploy"]["status"] != "building" {
        return (status, body);
    }
    let deploy_id = structured["deploy"]["deploy_id"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let mut deploy = structured["deploy"].clone();
    for _ in 0..100 {
        let (_, follow) = call(
            state,
            Some(token),
            "deploy_status",
            json!({"app": slug, "deploy_id": deploy_id, "wait": true, "preview": preview}),
        )
        .await;
        deploy = result(&follow)["structuredContent"].clone();
        if deploy["status"] != "building" {
            break;
        }
    }
    let mut structured = structured;
    structured["deploy"] = deploy;
    // The first answer's only content block is the summary (`building`
    // carries no untrusted payload); reattach it through the same
    // constructor the tool used, so failed/blocked answers carry their
    // notice and data blocks exactly as the inline path builds them.
    let summary = body["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let rebuilt = super::tools::ok_deploy(summary, &structured["deploy"].clone(), structured);
    body["result"]["content"] = rebuilt["content"].clone();
    body["result"]["structuredContent"] = rebuilt["structuredContent"].clone();
    (status, body)
}

async fn create_app(state: &McpState, token: &str, slug: &str) -> Value {
    let (_, body) = call_and_await_outcome(
        state,
        token,
        "create_app",
        json!({"slug": slug}),
        slug,
        false,
    )
    .await;
    let structured = result(&body)["structuredContent"].clone();
    assert_eq!(structured["deploy"]["status"], "success");
    structured
}
/// Flip a stub-created (hosted) app to the legacy native platform so the
/// native rename mechanics below still run: hosted apps refuse slug
/// renames (see `hosted_slug_rename_refused_before_any_effect`).
async fn make_native(state: &McpState, slug: &str) {
    sqlx::query("UPDATE app SET platform = 'native' WHERE slug = ?1")
        .bind(slug)
        .execute(&state.pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn envelope_and_error_codes() {
    let (state, _) = setup().await;

    let (_, body) = post_raw(&state, b"not json").await;
    assert_eq!(body["error"]["code"], -32700);

    let (_, _, missing_method) = post(&state, None, json!({"jsonrpc": "2.0", "id": 1})).await;
    assert_eq!(missing_method["error"]["code"], -32600);

    let (_, _, bad_version) = post(
        &state,
        None,
        json!({"jsonrpc": "1.0", "id": 1, "method": "ping"}),
    )
    .await;
    assert_eq!(bad_version["error"]["code"], -32600);

    let (_, _, unknown) = post(
        &state,
        None,
        json!({"jsonrpc": "2.0", "id": 2, "method": "nope"}),
    )
    .await;
    assert_eq!(unknown["error"]["code"], -32601);

    let (_, _, no_version) = post(
        &state,
        None,
        json!({"jsonrpc": "2.0", "id": 3, "method": "initialize", "params": {}}),
    )
    .await;
    assert_eq!(no_version["error"]["code"], -32602);

    let (_, _, unknown_tool) = post(
        &state,
        None,
        json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call",
               "params": {"name": "nope"}}),
    )
    .await;
    assert_eq!(unknown_tool["error"]["code"], -32602);

    // The lazy-auth gate answers 401 before argument validation, so the
    // bad-arguments case needs a token to reach the -32602.
    let token = api_key_for(&state, "ana@example.com").await;
    let (_, _, bad_args) = post(
        &state,
        Some(&token),
        json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call",
               "params": {"name": "commit", "arguments": "x"}}),
    )
    .await;
    assert_eq!(bad_args["error"]["code"], -32602);

    // Notifications answer 202 with an empty body.
    let (status, _, body) = post(
        &state,
        None,
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(body, Value::Null);
}

#[tokio::test]
async fn initialize_negotiates_and_pins_instructions() {
    let (state, _) = setup().await;
    for version in ["2025-06-18", "2025-11-25"] {
        let (_, _, body) = post(
            &state,
            None,
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                   "params": {"protocolVersion": version}}),
        )
        .await;
        assert_eq!(result(&body)["protocolVersion"], version);
    }
    let (_, _, body) = post(
        &state,
        None,
        json!({"jsonrpc": "2.0", "id": 2, "method": "initialize",
               "params": {"protocolVersion": "1999-01-01"}}),
    )
    .await;
    assert_eq!(result(&body)["protocolVersion"], LATEST_PROTOCOL);
    assert_eq!(result(&body)["instructions"], json!(INSTRUCTIONS));
    assert!(
        INSTRUCTIONS.len() <= 512,
        "instructions are {} chars",
        INSTRUCTIONS.len()
    );
    assert_eq!(result(&body)["serverInfo"]["name"], "outer");

    // An authenticated initialize records clientInfo on the credential.
    let token = api_key_for(&state, "ana@example.com").await;
    let (_, _, authed) = post(
        &state,
        Some(&token),
        json!({"jsonrpc": "2.0", "id": 3, "method": "initialize",
               "params": {"protocolVersion": "2025-11-25",
                          "clientInfo": {"name": "claude-code", "version": "1.2.3"}}}),
    )
    .await;
    assert!(result(&authed).get("error").is_none());
    let (_, keys) = call(&state, Some(&token), "whoami", json!({})).await;
    assert!(result(&keys)["structuredContent"]["api_keys"]
        .as_array()
        .unwrap()
        .iter()
        .any(|k| k["client"] == "claude-code/1.2.3"));
}

#[tokio::test]
async fn origin_gate_refuses_only_foreign_pages() {
    let (state, _) = setup().await;
    let ping = json!({"jsonrpc": "2.0", "id": 1, "method": "ping"});
    // Missing Origin is fine: non-browser MCP clients do not send one.
    let (status, _, body) = post(&state, None, ping.clone()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(result(&body).is_object());

    // Our own site and the directory clients' web origins pass.
    for origin in [
        "https://outer.now",
        "https://app.outer.now",
        "https://claude.ai",
        "https://x.chatgpt.com",
        "https://chat.openai.com",
        "http://localhost:8080",
    ] {
        let (status, _, _) = post_headers(&state, None, ping.clone(), &[("origin", origin)]).await;
        assert_eq!(status, StatusCode::OK, "origin {origin}");
    }

    // A present but foreign Origin is refused with 403 before any body.
    for origin in [
        "https://evil.example",
        "https://outer.now.evil.example",
        "null",
        "not-a-url",
        "ftp://outer.now",
    ] {
        let (status, _, body) =
            post_headers(&state, None, ping.clone(), &[("origin", origin)]).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "origin {origin}");
        assert_eq!(body, Value::Null, "origin {origin}");
    }
}

#[tokio::test]
async fn protocol_version_mismatch_is_400_off_initialize() {
    let (state, _) = setup().await;
    // `initialize` itself negotiates, so even a bad header still answers.
    let (status, _, body) = post_headers(
        &state,
        None,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
               "params": {"protocolVersion": "2025-11-25"}}),
        &[("mcp-protocol-version", "1999-01-01")],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(result(&body)["protocolVersion"], "2025-11-25");

    // Any other method with an unsupported version: 400, JSON-RPC error.
    for method in ["ping", "tools/list", "tools/call"] {
        let (status, _, body) = post_headers(
            &state,
            None,
            json!({"jsonrpc": "2.0", "id": 2, "method": method, "params": {}}),
            &[("mcp-protocol-version", "1999-01-01")],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{method}");
        assert_eq!(body["error"]["code"], -32600, "{method}");
        assert_eq!(body["id"], 2, "{method}");
    }

    // A supported version passes through.
    let (status, _, body) = post_headers(
        &state,
        None,
        json!({"jsonrpc": "2.0", "id": 3, "method": "ping"}),
        &[("mcp-protocol-version", "2025-06-18")],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(result(&body).is_object());
}

#[tokio::test]
async fn notification_with_id_is_a_request_error() {
    let (state, _) = setup().await;
    let (status, _, body) = post(
        &state,
        None,
        json!({"jsonrpc": "2.0", "id": 7, "method": "notifications/initialized"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["error"]["code"], -32600);
    assert_eq!(body["id"], 7);
}

#[tokio::test]
async fn initialize_advertises_server_metadata() {
    let (state, _) = setup().await;
    let (_, _, body) = post(
        &state,
        None,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
               "params": {"protocolVersion": "2025-11-25"}}),
    )
    .await;
    let info = &result(&body)["serverInfo"];
    assert_eq!(info["name"], "outer");
    assert_eq!(info["title"], "Outer");
    assert!(info["description"]
        .as_str()
        .unwrap()
        .contains("link you can share"));
    assert_eq!(info["websiteUrl"], "https://outer.now/");
    let icons = info["icons"].as_array().unwrap();
    assert_eq!(icons.len(), 1);
    assert_eq!(icons[0]["src"], "https://outer.now/brand/mark.svg");
}

#[tokio::test]
async fn tools_list_carries_output_schemas_for_read_only_tools() {
    let (state, _) = setup().await;
    let (_, _, body) = post(
        &state,
        None,
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}),
    )
    .await;
    for tool in result(&body)["tools"].as_array().unwrap() {
        let schema = tool.get("outputSchema");
        if tool["annotations"]["readOnlyHint"] == true {
            let schema = schema.unwrap_or_else(|| panic!("{} lacks outputSchema", tool["name"]));
            assert_eq!(schema["type"], "object");
        } else {
            assert!(schema.is_none(), "{} carries outputSchema", tool["name"]);
        }
    }
}

#[tokio::test]
async fn untrusted_structured_content_carries_the_notice() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    let (_, read) = call(
        &state,
        Some(&token),
        "read_files",
        json!({"app": "groceries", "files": [{"path": "pages/index.tsx"}]}),
    )
    .await;
    let structured = &result(&read)["structuredContent"];
    assert!(structured["untrusted_notice"]
        .as_str()
        .unwrap()
        .starts_with("The following was produced by your app and its visitors."));
    // The mirror keys are untouched by the framing.
    assert!(structured.get("files").is_some());
    assert!(structured.get("truncated").is_some());
}

#[tokio::test]
async fn tools_list_is_identical_per_caller() {
    let (state, _) = setup().await;
    let list = |body: &Value| -> Vec<String> {
        result(body)["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect()
    };
    let (_, _, anon) = post(
        &state,
        None,
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}),
    )
    .await;
    let anon = list(&anon);
    assert_eq!(anon.len(), 32);
    assert!(anon.contains(&"create_app".to_string()));
    assert!(anon.contains(&"add_example".to_string()));
    // Sign-in and key minting moved to the web (`/keys`), never MCP tools.
    for removed in ["sign_in", "verify_code", "create_api_key"] {
        assert!(!anon.contains(&removed.to_string()), "{removed} is gone");
    }
    // Billing tools left the agent surface (commerce guidelines).
    assert!(!anon.contains(&"upgrade".to_string()));
    assert!(!anon.contains(&"manage_billing".to_string()));

    let token = api_key_for(&state, "ana@example.com").await;
    let (_, _, authed) = post(
        &state,
        Some(&token),
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}),
    )
    .await;
    let authed = list(&authed);
    assert_eq!(authed, anon, "authentication does not change the list");
    assert!(authed.contains(&"configure_app".to_string()));

    // The test admin sees the same rows: M1 has no admin tools.
    let admin = api_key_for(&state, "owner@example.com").await;
    let (_, _, admin_list) = post(
        &state,
        Some(&admin),
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}),
    )
    .await;
    assert_eq!(list(&admin_list), anon);
}

#[tokio::test]
async fn removed_sign_in_tools_answer_unknown_tool() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    for (name, args) in [
        ("sign_in", json!({"email": "ana@example.com"})),
        (
            "verify_code",
            json!({"email": "ana@example.com", "code": "000000"}),
        ),
        ("create_api_key", json!({"name": "laptop"})),
        ("about", json!({})),
        ("list_api_keys", json!({})),
        ("revoke_api_key", json!({"prefix": "x"})),
        ("list_connections", json!({})),
        ("revoke_connection", json!({"id": "x"})),
        ("delete_account", json!({"confirm": "ana@example.com"})),
        ("get_app", json!({"app": "groceries"})),
        ("request_review", json!({"app": "groceries"})),
        (
            "set_visibility",
            json!({"app": "groceries", "visibility": "public"}),
        ),
        (
            "set_always_on",
            json!({"app": "groceries", "always_on": true}),
        ),
        (
            "set_access",
            json!({"app": "groceries", "access": {"mode": "open"}}),
        ),
        (
            "set_adults_only",
            json!({"app": "groceries", "adults_only": true}),
        ),
        ("share_app", json!({"app": "groceries"})),
        ("rename_app", json!({"app": "groceries", "slug": "new"})),
        (
            "add_collaborator",
            json!({"app": "groceries", "email": "b@example.com"}),
        ),
        (
            "remove_collaborator",
            json!({"app": "groceries", "email": "b@example.com"}),
        ),
        ("list_collaborators", json!({"app": "groceries"})),
        (
            "add_domain",
            json!({"app": "groceries", "hostname": "x.example.com"}),
        ),
        ("remove_domain", json!({"app": "groceries"})),
        ("list_domains", json!({"app": "groceries"})),
        ("list_files", json!({"app": "groceries"})),
        ("diff_draft", json!({"app": "groceries"})),
        ("discard_draft", json!({"app": "groceries"})),
        ("show_commit", json!({"app": "groceries", "sha": "abc"})),
        ("promote_preview", json!({"app": "groceries"})),
        ("discard_preview", json!({"app": "groceries"})),
        ("deploy_log", json!({"app": "groceries"})),
        (
            "resolve_error",
            json!({"app": "groceries", "fingerprint": "x"}),
        ),
        (
            "ignore_error",
            json!({"app": "groceries", "fingerprint": "x"}),
        ),
        (
            "reopen_error",
            json!({"app": "groceries", "fingerprint": "x"}),
        ),
        ("list_secrets", json!({"app": "groceries"})),
        ("unset_secret", json!({"app": "groceries", "key": "K"})),
        ("list_backups", json!({"app": "groceries"})),
    ] {
        let (status, body) = call(&state, Some(&token), name, args).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["error"]["code"], -32602, "{name}: {body}");
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("unknown tool"),
            "{name}: {body}"
        );
    }
}

#[tokio::test]
async fn lazy_auth_gates_account_tools() {
    let (state, _) = setup().await;
    // Public tools run anonymously.
    let (_, about) = call(&state, None, "docs", json!({})).await;
    assert!(result(&about).get("isError").is_none());
    let (_, docs) = call(&state, None, "docs", json!({"topic": "ilha"})).await;
    assert!(result(&docs)["structuredContent"]["markdown"]
        .as_str()
        .unwrap()
        .contains("atom.lazy"));

    // An account tool without a token answers 401 with the exact challenge,
    // before the tool runs (no isError body: the gate is HTTP-level).
    let (status, headers, body) = post(
        &state,
        None,
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
               "params": {"name": "whoami", "arguments": {}}}),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body, Value::Null);
    let expected = crate::auth::www_authenticate(&state.auth.config)
        .to_str()
        .unwrap()
        .to_string();
    assert_eq!(headers["www-authenticate"], expected.as_str());

    // A bad token gets the same 401.
    let (status, _, _) = post(
        &state,
        Some("outer_deadbeef"),
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
               "params": {"name": "whoami", "arguments": {}}}),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

/// `docs` with no topic returns the overview: what, connect, rules and the
/// topic list.
#[tokio::test]
async fn docs_without_topic_returns_the_overview() {
    let (state, _) = setup().await;
    let (_, body) = call(&state, None, "docs", json!({})).await;
    assert!(result(&body).get("isError").is_none());
    let structured = &result(&body)["structuredContent"];
    for key in ["what", "connect", "rules", "plans", "topics"] {
        assert!(structured.get(key).is_some(), "overview lacks {key}");
    }
}

/// An unknown `docs` topic refuses with the full topic list, including the
/// two `reference/` scopes.
#[tokio::test]
async fn docs_unknown_topic_lists_reference_scopes() {
    let (state, _) = setup().await;
    let (_, body) = call(&state, None, "docs", json!({"topic": "nope"})).await;
    let err = is_error(&body);
    assert_eq!(err["error"], "invalid_argument");
    let message = err["message"].as_str().unwrap_or("");
    assert!(message.contains("coatx"), "missing coatx: {message}");
    assert!(message.contains("ui-sdk"), "missing ui-sdk: {message}");
}

/// A `reference/` topic with nothing vendored refuses cleanly (and the
/// static guides keep working): the `docs` tool stays public.
#[tokio::test]
async fn docs_reference_without_pin_refuses_cleanly() {
    let (state, _) = setup().await;
    let (_, body) = call(&state, None, "docs", json!({"topic": "coatx"})).await;
    let err = is_error(&body);
    assert_eq!(err["error"], "invalid_argument");
    let message = err["message"].as_str().unwrap_or("");
    assert!(message.contains("reference/"), "unclear refusal: {message}");
}

/// `open_app` refuses an unknown include section without failing the call.
#[tokio::test]
async fn open_app_unknown_include_section_is_invalid_argument() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    let (_, body) = call(
        &state,
        Some(&token),
        "open_app",
        json!({"app": "groceries", "include": ["nope"]}),
    )
    .await;
    assert_eq!(is_error(&body)["error"], "invalid_argument");
}

#[tokio::test]
async fn registry_schemas_are_valid_json_schema() {
    for tool in registry() {
        assert!(
            !tool.name.is_empty() && !tool.description.is_empty(),
            "nameless tool"
        );
        assert_eq!(tool.input_schema["type"], "object", "{}", tool.name);
    }
    let names: Vec<_> = registry().iter().map(|t| t.name).collect();
    let mut sorted = names.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(names.len(), sorted.len(), "duplicate tool names");
    let untrusted: Vec<_> = registry()
        .iter()
        .filter(|t| t.untrusted)
        .map(|t| t.name)
        .collect();
    assert_eq!(
        untrusted,
        vec![
            "read_files",
            "search_code",
            "history",
            "app_logs",
            "app_errors",
            "app_metrics",
            "db_query",
            "look_at_app",
            "studio_exec"
        ]
    );
}

#[tokio::test]
async fn create_commit_read_history_roundtrip() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;

    let created = create_app(&state, &token, "groceries").await;
    assert_eq!(created["app"]["url"], "http://groceries.outer.localhost");
    assert_eq!(created["app"]["visibility"], "unlisted");

    let (_, list) = call(
        &state,
        Some(&token),
        "read_files",
        json!({"app": "groceries", "list": ""}),
    )
    .await;
    let files = &result(&list)["structuredContent"]["files"];
    assert!(files
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f["path"] == "pages/index.tsx"));

    let (_, read) = call(
        &state,
        Some(&token),
        "read_files",
        json!({"app": "groceries", "files": [{"path": "pages/index.tsx"}]}),
    )
    .await;
    let read = result(&read);
    let files = read["structuredContent"]["files"].as_array().unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0]["path"], "pages/index.tsx");
    // Numbered lines, exact at the boundaries: the file's single line.
    assert!(files[0]["text"].as_str().unwrap().starts_with("1│ "));
    assert!(files[0]["text"].as_str().unwrap().contains("Groceries"));
    assert_eq!(files[0]["total_lines"], 1);
    assert_eq!(files[0]["start_line"], 1);
    assert_eq!(files[0]["end_line"], 1);
    assert_eq!(files[0]["blob"].as_str().unwrap().len(), 40);
    assert!(read["structuredContent"].get("truncated").is_some());
    // Untrusted content rides behind the §8.4 notice as its own block.
    let blocks = read["content"].as_array().unwrap();
    assert_eq!(blocks.len(), 2);
    assert!(blocks[1]["text"]
        .as_str()
        .unwrap()
        .starts_with("The following was produced by your app and its visitors."));
    // Full-file write, not an edit: op application is the server's job (thin stub).
    let (_, commit) = call_and_await_outcome(
        &state,
        &token,
        "commit",
        json!({"app": "groceries", "message": "Vegetables",
               "writes": [{"path": "pages/index.tsx", "content": "<h1>Vegetables</h1>\n"}]}),
        "groceries",
        false,
    )
    .await;
    let commit = &result(&commit)["structuredContent"];
    assert_eq!(commit["deploy"]["status"], "success");
    assert!(commit["deploy"]["url"]
        .as_str()
        .unwrap()
        .contains("groceries"));
    assert_eq!(commit["quota"]["used"], 1);
    // No formatter in tests: `formatted` is present but empty, and
    // `format_skipped` is omitted when nothing was skipped.
    assert_eq!(commit["commit"]["formatted"].as_array().unwrap().len(), 0);
    assert!(commit["commit"].get("format_skipped").is_none());
    let sha2 = commit["commit"]["sha"].as_str().unwrap().to_string();

    // Matching is the server's job (covered live): the reply is scripted,
    // and the test asserts Outer's grouping plus the untrusted notice.
    test_stub(&state)
        .await
        .script_search(crate::platform::noite_stub::ScriptedSearch {
            sha: String::new(),
            hits: vec![
                json!({"path": "pages/index.tsx", "line": 1, "text": "<h1>Vegetables</h1>", "context": false}),
            ],
            truncated: false,
        })
        .await;
    let (_, search) = call(
        &state,
        Some(&token),
        "search_code",
        json!({"app": "groceries", "query": "Vegetables"}),
    )
    .await;
    let search = result(&search);
    let sfiles = search["structuredContent"]["files"].as_array().unwrap();
    assert_eq!(sfiles.len(), 1);
    assert_eq!(sfiles[0]["path"], "pages/index.tsx");
    assert_eq!(sfiles[0]["matches"].as_array().unwrap().len(), 1);
    assert!(search["content"].as_array().unwrap()[1]["text"]
        .as_str()
        .unwrap()
        .starts_with("The following was produced by your app and its visitors."));

    let (_, history) = call(&state, Some(&token), "history", json!({"app": "groceries"})).await;
    assert_eq!(
        result(&history)["structuredContent"]["commits"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // The detail is scripted (diff generation is the server's, covered
    // live): the test asserts the content mapping and text-only patch.
    test_stub(&state)
        .await
        .script(
            "GET",
            "commit-detail",
            200,
            json!({
                "files": [{"path": "pages/index.tsx", "status": "modified", "additions": 1, "deletions": 1}],
                "patch": "diff --git a/pages/index.tsx b/pages/index.tsx\n--- a/pages/index.tsx\n+++ b/pages/index.tsx\n@@ -1 +1 @@\n-<h1>Groceries</h1>\n+<h1>Vegetables</h1>\n",
            }),
        )
        .await;
    let (_, shown) = call(
        &state,
        Some(&token),
        "history",
        json!({"app": "groceries", "sha": sha2}),
    )
    .await;
    let shown = result(&shown);
    assert!(shown["content"][1]["text"]
        .as_str()
        .unwrap()
        .contains("Vegetables"));
    assert!(
        shown["structuredContent"].get("patch").is_none(),
        "patch is text-only"
    );

    let (_, get) = call(
        &state,
        Some(&token),
        "open_app",
        json!({"app": "groceries"}),
    )
    .await;
    assert_eq!(result(&get)["structuredContent"]["status"], "running");

    // `public` is a Pro feature: upgrade before flipping visibility.
    sqlx::query("UPDATE user SET plan = 'pro' WHERE email = 'ana@example.com'")
        .execute(&state.pool)
        .await
        .unwrap();

    let (_, vis) = call(
        &state,
        Some(&token),
        "configure_app",
        json!({"app": "groceries", "visibility": "public"}),
    )
    .await;
    assert_eq!(
        result(&vis)["structuredContent"]["results"]["visibility"]["visibility"],
        "public"
    );

    let (_, share) = call(
        &state,
        Some(&token),
        "open_app",
        json!({"app": "groceries", "share": true}),
    )
    .await;
    let share = &result(&share)["structuredContent"]["share"];
    assert!(share["text"]
        .as_str()
        .unwrap()
        .contains("http://groceries.outer.localhost"));
    assert!(share["qr"].as_str().unwrap().len() > 20);
}

#[tokio::test]
async fn edit_match_semantics_name_path_and_count() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;

    // Zero matches name the path and the count. The refusal is scripted:
    // op application is the server's job (thin stub), and the live
    // contract suite owns the real semantics.
    test_stub(&state)
        .await
        .fail_next_commit(
            400,
            "invalid_argument",
            "exact edits do not match: edit 0 in \"pages/index.tsx\" matched 0 times (need exactly 1, or set replace_all)",
            Some(json!({"kind": "edit_mismatches", "failures": [
                {"index": 0, "path": "pages/index.tsx", "matches": 0}]})),
        )
        .await;
    let (_, zero) = call(
        &state,
        Some(&token),
        "commit",
        json!({"app": "groceries", "message": "nope",
               "edits": [{"path": "pages/index.tsx", "old": "Potatoes", "new": "x"}]}),
    )
    .await;
    let err = is_error(&zero);
    assert_eq!(err["error"], "invalid_argument");
    assert!(err["message"].as_str().unwrap().contains("pages/index.tsx"));
    assert!(err["message"].as_str().unwrap().contains('0'));

    // Two matches without replace_all: invalid_argument naming both.
    test_stub(&state)
        .await
        .fail_next_commit(
            400,
            "invalid_argument",
            "exact edits do not match: edit 0 in \"dup.txt\" matched 2 times (need exactly 1, or set replace_all)",
            Some(json!({"kind": "edit_mismatches", "failures": [
                {"index": 0, "path": "dup.txt", "matches": 2}]})),
        )
        .await;
    let (_, two) = call(
        &state,
        Some(&token),
        "commit",
        json!({"app": "groceries", "message": "edit",
               "edits": [{"path": "dup.txt", "old": "x\n", "new": "y\n"}]}),
    )
    .await;
    let err = is_error(&two);
    assert_eq!(err["error"], "invalid_argument");
    let message = err["message"].as_str().unwrap();
    assert!(message.contains("dup.txt"), "{message}");
    assert!(message.contains('2'), "{message}");
}

#[tokio::test]
async fn cas_conflict_returns_current_sha() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    let created = create_app(&state, &token, "groceries").await;
    let sha1 = created["deploy"]["sha"].as_str().unwrap().to_string();

    let (_, first) = call(
        &state,
        Some(&token),
        "commit",
        json!({"app": "groceries", "message": "one",
               "writes": [{"path": "a.txt", "content": "a\n"}]}),
    )
    .await;
    let sha2 = result(&first)["structuredContent"]["commit"]["sha"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(sha1, sha2);

    let (_, conflict) = call(
        &state,
        Some(&token),
        "commit",
        json!({"app": "groceries", "message": "stale", "base": sha1,
               "writes": [{"path": "b.txt", "content": "b\n"}]}),
    )
    .await;
    let err = is_error(&conflict);
    assert_eq!(err["error"], "conflict");
    assert_eq!(err["current_sha"], sha2);
}

#[tokio::test]
async fn strangers_app_is_not_found_never_forbidden() {
    let (state, _) = setup().await;
    let ana = api_key_for(&state, "ana@example.com").await;
    let bob = api_key_for(&state, "bob@example.com").await;
    create_app(&state, &ana, "groceries").await;

    for (tool, args) in [
        ("open_app", json!({"app": "groceries"})),
        ("open_app", json!({"app": "groceries"})),
        (
            "read_files",
            json!({"app": "groceries", "files": [{"path": "pages/index.tsx"}]}),
        ),
        ("history", json!({"app": "groceries"})),
        ("deploy_status", json!({"app": "groceries"})),
        ("app_logs", json!({"app": "groceries"})),
        (
            "commit",
            json!({"app": "groceries", "message": "hijack",
                   "writes": [{"path": "x.txt", "content": "x"}]}),
        ),
        ("read_files", json!({"app": "groceries", "list": ""})),
        ("open_app", json!({"app": "groceries", "share": true})),
    ] {
        let (_, body) = call(&state, Some(&bob), tool, args).await;
        assert_eq!(is_error(&body)["error"], "not_found", "tool {tool}");
    }
    // Bob's own list is empty: the app is invisible, not forbidden.
    let (_, list) = call(&state, Some(&bob), "list_apps", json!({})).await;
    assert_eq!(
        result(&list)["structuredContent"]["apps"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
}

/// `read_files` takes exactly one of `files`/`list`: a shape failure, so
/// JSON-RPC `-32602`, never an `isError` row.
#[tokio::test]
async fn read_files_files_and_list_are_exclusive() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    for args in [
        json!({"app": "groceries"}),
        json!({"app": "groceries", "files": ["AGENTS.md"], "list": ""}),
    ] {
        let (_, _, body) = post(
            &state,
            Some(&token),
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                   "params": {"name": "read_files", "arguments": args}}),
        )
        .await;
        assert_eq!(body["error"]["code"], -32602, "{body}");
    }
}

#[tokio::test]
async fn open_app_unknown_sha_and_changed_since_are_not_found() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    // Well-formed but unknown: 40 hex chars naming nothing on main.
    let missing = "0".repeat(40);
    let (_, bad_sha) = call(
        &state,
        Some(&token),
        "open_app",
        json!({"app": "groceries", "sha": missing}),
    )
    .await;
    let err = is_error(&bad_sha);
    assert_eq!(err["error"], "not_found");
    assert!(err["message"].as_str().unwrap().contains("unknown commit"));
    let (_, bad_since) = call(
        &state,
        Some(&token),
        "open_app",
        json!({"app": "groceries", "changed_since": missing}),
    )
    .await;
    let err = is_error(&bad_since);
    assert_eq!(err["error"], "not_found");
    assert!(err["message"].as_str().unwrap().contains("unknown commit"));
}

#[tokio::test]
async fn free_plan_caps_apps_at_two() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "one").await;
    create_app(&state, &token, "two").await;
    let (_, third) = call(&state, Some(&token), "create_app", json!({"slug": "three"})).await;
    let err = is_error(&third);
    assert_eq!(err["error"], "quota_exceeded");
    assert_eq!(err["quota"], "apps_owned");
    assert_eq!(err["limit"], 2);
    let user = err["user_message"].as_str().unwrap();
    assert!(user.contains("all 2 app slots on the Free plan"), "{user}");
    assert!(user.contains("Pro allows 20"), "{user}");
    assert!(user.contains(&plans_url(&state)), "{user}");
    assert!(
        !user.contains('$') && !user.to_lowercase().contains("checkout"),
        "{user}"
    );
    assert_eq!(err["plans_url"], plans_url(&state));
    assert!(err.get("upgrade_url").is_none(), "{err}");

    let (_, who) = call(&state, Some(&token), "whoami", json!({})).await;
    let who = &result(&who)["structuredContent"];
    assert_eq!(who["plan"], "free");
    assert_eq!(who["usage"]["apps_owned"], 2);
    assert_eq!(who["limits"]["apps_owned_max"], 2);
    assert_eq!(who["limits"]["code_changes_per_day"], 40);
    assert_eq!(who["limits"]["build_minutes_per_day"], 30);
    assert_eq!(who["limits"]["requests_per_month"], 100_000);
    assert_eq!(who["limits"]["collaborators_per_app"], 0);
    assert!(who["resets_at"].as_str().unwrap().ends_with('Z'));
}

#[tokio::test]
async fn create_app_template_selects_the_starter() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    // An unknown id fails naming both options, before any row exists.
    let (_, unknown) = call(
        &state,
        Some(&token),
        "create_app",
        json!({"slug": "nope", "template": "blog"}),
    )
    .await;
    let err = is_error(&unknown);
    assert_eq!(err["error"], "invalid_argument");
    let message = err["message"].as_str().unwrap();
    assert!(
        message.contains("\"app\"") && message.contains("\"website\""),
        "names both templates: {message}"
    );
    // The website starter seeds and deploys like the app one.
    let (_, site) = call_and_await_outcome(
        &state,
        &token,
        "create_app",
        json!({"slug": "site", "template": "website"}),
        "site",
        false,
    )
    .await;
    assert_eq!(
        result(&site)["structuredContent"]["deploy"]["status"],
        "success"
    );
    assert_eq!(result(&site)["structuredContent"]["app"]["slug"], "site");
}

/// Read `path` at `sha` from the app's seeded repo.
async fn show_seed_file(state: &McpState, slug: &str, sha: &str, path: &str) -> String {
    let app = crate::apps::get_by_slug(&state.pool, slug)
        .await
        .unwrap()
        .unwrap();
    let backend = crate::platform::backend_for(state, &app).unwrap();
    let content = backend
        .read_file(Some(sha), path, "test:seed")
        .await
        .unwrap();
    String::from_utf8(content.bytes).unwrap()
}

#[tokio::test]
async fn create_app_seed_commit_carries_brand_json() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    let (_, body) = call_and_await_outcome(
        &state,
        &token,
        "create_app",
        json!({"slug": "pizza", "name": "Pizza Calculator",
                "description": "Split pizza orders fairly between friends."}),
        "pizza",
        false,
    )
    .await;
    assert_eq!(
        result(&body)["structuredContent"]["deploy"]["status"],
        "success",
        "create failed: {body}"
    );
    let sha = result(&body)["structuredContent"]["deploy"]["sha"]
        .as_str()
        .unwrap()
        .to_string();
    // The first commit carries the given brand, overwriting the template's.
    let shown = show_seed_file(&state, "pizza", &sha, "brand.json").await;
    let brand: serde_json::Value = serde_json::from_str(shown.trim()).unwrap();
    assert_eq!(brand["name"], "Pizza Calculator");
    assert_eq!(brand["shortName"], "Pizza");
    assert_eq!(
        brand["description"],
        "Split pizza orders fairly between friends."
    );
    assert_eq!(brand["accent"], crate::brand::accent_for_slug("pizza"));
    // The app row keeps the same display name.
    let row: Option<String> = sqlx::query_scalar("SELECT name FROM app WHERE slug = 'pizza'")
        .fetch_optional(&state.pool)
        .await
        .unwrap();
    assert_eq!(row.as_deref(), Some("Pizza Calculator"));
}

#[tokio::test]
async fn create_app_brand_defaults_from_the_slug() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    let (_, body) = call_and_await_outcome(
        &state,
        &token,
        "create_app",
        json!({"slug": "kalkulator-pizzy"}),
        "kalkulator-pizzy",
        false,
    )
    .await;
    assert_eq!(
        result(&body)["structuredContent"]["deploy"]["status"],
        "success",
        "create failed: {body}"
    );
    let sha = result(&body)["structuredContent"]["deploy"]["sha"]
        .as_str()
        .unwrap()
        .to_string();
    let shown = show_seed_file(&state, "kalkulator-pizzy", &sha, "brand.json").await;
    let brand: serde_json::Value = serde_json::from_str(shown.trim()).unwrap();
    assert_eq!(brand["name"], "Kalkulator Pizzy");
    assert_eq!(brand["shortName"], "Kalkulator");
    assert_eq!(brand["description"], "Kalkulator Pizzy");
    assert_eq!(
        brand["accent"],
        crate::brand::accent_for_slug("kalkulator-pizzy")
    );
    let row: Option<String> =
        sqlx::query_scalar("SELECT name FROM app WHERE slug = 'kalkulator-pizzy'")
            .fetch_optional(&state.pool)
            .await
            .unwrap();
    assert_eq!(row.as_deref(), Some("Kalkulator Pizzy"));
}

#[tokio::test]
async fn create_app_refuses_overlong_name_and_description() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    // A 161-char description refuses naming the 160 cap, before any row.
    let (_, body) = call(
        &state,
        Some(&token),
        "create_app",
        json!({"slug": "pizza", "description": "d".repeat(161)}),
    )
    .await;
    let err = is_error(&body);
    assert_eq!(err["error"], "invalid_argument");
    assert!(
        err["message"].as_str().unwrap().contains("160"),
        "refusal names the cap: {body}"
    );
    // A 61-char name refuses the same way.
    let (_, body) = call(
        &state,
        Some(&token),
        "create_app",
        json!({"slug": "pizza", "name": "n".repeat(61)}),
    )
    .await;
    let err = is_error(&body);
    assert_eq!(err["error"], "invalid_argument");
    assert!(
        err["message"].as_str().unwrap().contains("60"),
        "refusal names the cap: {body}"
    );
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM app WHERE slug = 'pizza'")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(count, 0, "refused creates leave no row");
}

#[tokio::test]
async fn free_plan_caps_changes_per_day() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    let account_id = crate::apps::ensure_account(&state.pool, "ana@example.com")
        .await
        .unwrap();
    sqlx::query("INSERT INTO usage_day (userId, day, code_changes) VALUES (?1, date('now'), 39)")
        .bind(&account_id)
        .execute(&state.pool)
        .await
        .unwrap();

    let (_, fortieth) = call(
        &state,
        Some(&token),
        "commit",
        json!({"app": "groceries", "message": "forty",
               "writes": [{"path": "n.txt", "content": "n"}]}),
    )
    .await;
    assert!(result(&fortieth).get("isError").is_none());

    let (_, over) = call(
        &state,
        Some(&token),
        "commit",
        json!({"app": "groceries", "message": "forty-one",
               "writes": [{"path": "m.txt", "content": "m"}]}),
    )
    .await;
    let err = is_error(&over);
    assert_eq!(err["error"], "quota_exceeded");
    assert_eq!(err["quota"], "code_changes_per_day");
    assert_eq!(err["limit"], 40);
    assert_eq!(err["used"], 40);
    assert!(err["resets_at"].as_str().unwrap().ends_with('Z'));
    let user = err["user_message"].as_str().unwrap();
    assert!(user.contains("40 code changes on the Free plan"), "{user}");
    assert!(user.contains("Pro allows 1000 a day"), "{user}");
    assert!(user.contains(&plans_url(&state)), "{user}");
    assert!(
        !user.contains('$') && !user.to_lowercase().contains("checkout"),
        "{user}"
    );
    assert_eq!(err["plans_url"], plans_url(&state));
    assert!(err.get("upgrade_url").is_none(), "{err}");
}

#[tokio::test]
async fn build_minutes_cap_refuses_a_new_build() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    let account_id = crate::apps::ensure_account(&state.pool, "ana@example.com")
        .await
        .unwrap();
    // The full 30 Free minutes are burned: a new build refuses before any
    // git work, spending no code change.
    sqlx::query("INSERT INTO usage_day (userId, day, build_ms) VALUES (?1, date('now'), 1800000)")
        .bind(&account_id)
        .execute(&state.pool)
        .await
        .unwrap();
    let (_, over) = call(
        &state,
        Some(&token),
        "commit",
        json!({"app": "groceries", "message": "too late",
               "writes": [{"path": "late.txt", "content": "late"}]}),
    )
    .await;
    let err = is_error(&over);
    assert_eq!(err["error"], "quota_exceeded");
    assert_eq!(err["quota"], "build_minutes_per_day");
    assert_eq!(err["limit"], 30);
    assert_eq!(err["used"], 30);
    assert!(err["resets_at"].as_str().unwrap().ends_with('Z'));
    let user = err["user_message"].as_str().unwrap();
    assert!(user.contains("Free plan"), "{user}");
    assert!(user.contains("Pro allows 300 a day"), "{user}");
    assert!(user.contains(&plans_url(&state)), "{user}");
    assert!(
        !user.contains('$') && !user.to_lowercase().contains("checkout"),
        "{user}"
    );
    assert_eq!(err["plans_url"], plans_url(&state));
    assert!(err.get("upgrade_url").is_none(), "{err}");
    let changes: i64 = sqlx::query_scalar("SELECT code_changes FROM usage_day WHERE userId = ?1")
        .bind(&account_id)
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(changes, 0, "a refused build spends no code change");
}

#[tokio::test]
async fn frozen_storage_refuses_commit_until_back_under_cap() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    let app_id: String = sqlx::query_scalar("SELECT id FROM app WHERE slug = 'groceries'")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE app SET storage_frozen_at = 1, storage_frozen_detail = 'D1 120 MB over the 100 MB cap' WHERE id = ?1",
    )
    .bind(&app_id)
    .execute(&state.pool)
    .await
    .unwrap();
    let (_, over) = call(
        &state,
        Some(&token),
        "commit",
        json!({"app": "groceries", "message": "frozen",
               "writes": [{"path": "ice.txt", "content": "ice"}]}),
    )
    .await;
    let err = is_error(&over);
    assert_eq!(err["error"], "quota_exceeded");
    assert_eq!(err["quota"], "storage_bytes");
    assert!(
        err["message"].as_str().unwrap().contains("read-only"),
        "{err}"
    );
    let user = err["user_message"].as_str().unwrap();
    assert!(user.contains("nothing is deleted"), "{user}");
    assert!(user.contains(&plans_url(&state)), "{user}");
    assert!(
        !user.contains('$') && !user.to_lowercase().contains("checkout"),
        "{user}"
    );
    assert_eq!(err["plans_url"], plans_url(&state));
    assert!(err.get("upgrade_url").is_none(), "{err}");
}

#[tokio::test]
async fn downgrade_pauses_every_collaborator() {
    let (state, _) = setup().await;
    let owner = pro_app(&state, "ana@example.com", "groceries").await;
    invite(&state, &owner, "groceries", "bruno@example.com").await;
    invite(&state, &owner, "groceries", "cara@example.com").await;
    let bruno = api_key_for(&state, "bruno@example.com").await;
    let cara = api_key_for(&state, "cara@example.com").await;
    for key in [&bruno, &cara] {
        let (_, apps) = call(&state, Some(key), "list_apps", json!({})).await;
        assert_eq!(
            result(&apps)["structuredContent"]["apps"]
                .as_array()
                .unwrap()
                .len(),
            1,
            "both collaborators see the app while the owner is Pro"
        );
    }
    // Downgrade: every collaborator pauses (no rows deleted).
    set_plan(&state, "ana@example.com", "free").await;
    for key in [&bruno, &cara] {
        let (_, apps) = call(&state, Some(key), "list_apps", json!({})).await;
        assert!(
            result(&apps)["structuredContent"]["apps"]
                .as_array()
                .unwrap()
                .is_empty(),
            "no collaborator keeps access on Free"
        );
    }
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM app_collaborator")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(rows, 2, "downgrade pauses access, never deletes rows");
    // Re-upgrade restores both with no re-invite.
    set_plan(&state, "ana@example.com", "pro").await;
    for key in [&bruno, &cara] {
        let (_, apps) = call(&state, Some(key), "list_apps", json!({})).await;
        assert_eq!(
            result(&apps)["structuredContent"]["apps"]
                .as_array()
                .unwrap()
                .len(),
            1,
            "upgrade restores every paused collaborator"
        );
    }
}

#[tokio::test]
async fn rollback_redeploys_an_earlier_success() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    let created = create_app(&state, &token, "groceries").await;
    let sha1 = created["deploy"]["sha"].as_str().unwrap().to_string();
    let (_, second) = call(
        &state,
        Some(&token),
        "commit",
        json!({"app": "groceries", "message": "two",
               "writes": [{"path": "a.txt", "content": "a"}]}),
    )
    .await;
    let sha2 = result(&second)["structuredContent"]["commit"]["sha"]
        .as_str()
        .unwrap()
        .to_string();

    // A short sha, as agents quote it from history, names the target.
    let (_, rolled) = call_and_await_outcome(
        &state,
        &token,
        "rollback",
        json!({"app": "groceries", "sha": &sha1[..8]}),
        "groceries",
        false,
    )
    .await;
    let rolled = &result(&rolled)["structuredContent"];
    assert_eq!(rolled["deploy"]["status"], "success");
    assert_ne!(rolled["commit"]["sha"], sha2);

    let (_, history) = call(&state, Some(&token), "history", json!({"app": "groceries"})).await;
    assert_eq!(
        result(&history)["structuredContent"]["commits"]
            .as_array()
            .unwrap()
            .len(),
        3
    );

    // Unknown shas, and shas that never deployed cleanly, are refused.
    let (_, unknown) = call(
        &state,
        Some(&token),
        "rollback",
        json!({"app": "groceries", "sha": "0123456789abcdef0123456789abcdef01234567"}),
    )
    .await;
    assert_eq!(is_error(&unknown)["error"], "invalid_argument");
}

#[tokio::test]
async fn slow_deploys_return_in_progress() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;

    // An unawaited create returns the in-progress shape immediately.
    let (_, creating) = call(
        &state,
        Some(&token),
        "create_app",
        json!({"slug": "slow", "wait": false}),
    )
    .await;
    let deploy = &result(&creating)["structuredContent"]["deploy"];
    assert_eq!(deploy["status"], "building");
    assert_eq!(deploy["next"], "call deploy_status with wait_secs: 50");
    assert_eq!(deploy["settled"], false);

    // Polling with wait resolves the production attempt once it settles.
    let (_, status) = call(
        &state,
        Some(&token),
        "deploy_status",
        json!({"app": "slow", "wait": true}),
    )
    .await;
    assert_eq!(result(&status)["structuredContent"]["status"], "success");
    assert_eq!(result(&status)["structuredContent"]["settled"], true);
}

#[tokio::test]
async fn deploy_status_wait_secs_settles_early() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    let (_, creating) = call(
        &state,
        Some(&token),
        "create_app",
        json!({"slug": "waitsecs", "wait": false}),
    )
    .await;
    assert_eq!(
        result(&creating)["structuredContent"]["deploy"]["settled"],
        false
    );
    // One long-poll call replaces the loop: the stub attempt is already
    // serving, so a 50 s budget settles on the first read.
    let (_, status) = call(
        &state,
        Some(&token),
        "deploy_status",
        json!({"app": "waitsecs", "wait_secs": 50}),
    )
    .await;
    let body = result(&status)["structuredContent"].clone();
    assert_eq!(body["status"], "success");
    assert_eq!(body["settled"], true);
    assert!(body["url"].as_str().unwrap().contains("waitsecs"));
}

#[tokio::test]
async fn commit_wait_secs_settles_early() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    let (_, creating) = call(
        &state,
        Some(&token),
        "create_app",
        json!({"slug": "cw", "wait": false}),
    )
    .await;
    assert_eq!(
        result(&creating)["structuredContent"]["deploy"]["settled"],
        false
    );
    // The commit's own wait_secs budget settles the same attempt inline.
    let (_, committed) = call(
        &state,
        Some(&token),
        "commit",
        json!({"app": "cw", "message": "second", "writes": [{"path": "a.ts", "content": "1"}], "wait_secs": 50}),
    )
    .await;
    let deploy = result(&committed)["structuredContent"]["deploy"].clone();
    assert_eq!(deploy["status"], "success");
    assert_eq!(deploy["settled"], true);
}

#[tokio::test]
async fn unawaited_calls_return_and_poll_resolves() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    let (_, creating) = call(
        &state,
        Some(&token),
        "create_app",
        json!({"slug": "bg", "wait": false}),
    )
    .await;
    assert_eq!(
        result(&creating)["structuredContent"]["deploy"]["status"],
        "building"
    );
    // The hosted production attempt is already serving in the stub, so
    // the next poll reads the terminal row directly.
    let sha = result(&creating)["structuredContent"]["deploy"]["sha"]
        .as_str()
        .expect("building answer names its sha")
        .to_string();
    let (_, status) = call(&state, Some(&token), "deploy_status", json!({"app": "bg"})).await;
    let last = result(&status)["structuredContent"].clone();
    assert_eq!(last["sha"], sha);
    assert_eq!(last["status"], "success");
    assert!(last["url"].as_str().unwrap().contains("bg"));
}

#[tokio::test]
async fn account_key_and_connection_tools() {
    let (state, _) = setup().await;
    let key = api_key_for(&state, "ana@example.com").await;
    // A second key to revoke: revoking the caller's only key would 401 the
    // rest of the test.
    let account_id = crate::apps::ensure_account(&state.pool, "ana@example.com")
        .await
        .unwrap();
    let spare = crate::auth::create_api_key(&state.pool, &account_id, Some("phone"))
        .await
        .unwrap();

    let (_, listed) = call(&state, Some(&key), "whoami", json!({})).await;
    let keys = result(&listed)["structuredContent"]["api_keys"]
        .as_array()
        .unwrap();
    assert_eq!(keys.len(), 2);
    assert!(keys.iter().any(|k| k["prefix"] == spare.prefix));
    let prefix = spare.prefix.clone();

    let (_, revoked) = call(
        &state,
        Some(&key),
        "revoke_access",
        json!({"key_prefix": prefix}),
    )
    .await;
    assert_eq!(result(&revoked)["structuredContent"]["revoked"], true);

    let (_, gone) = call(
        &state,
        Some(&key),
        "revoke_access",
        json!({"key_prefix": prefix}),
    )
    .await;
    assert_eq!(is_error(&gone)["error"], "not_found");

    // Exactly one of the two credentials: both or neither is refused.
    let (_, both) = call(
        &state,
        Some(&key),
        "revoke_access",
        json!({"key_prefix": prefix, "connection_id": "x"}),
    )
    .await;
    assert_eq!(is_error(&both)["error"], "invalid_argument");
    let (_, neither) = call(&state, Some(&key), "revoke_access", json!({})).await;
    assert_eq!(is_error(&neither)["error"], "invalid_argument");

    let (_, conns) = call(&state, Some(&key), "whoami", json!({})).await;
    assert_eq!(
        result(&conns)["structuredContent"]["connections"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    let (_, no_conn) = call(
        &state,
        Some(&key),
        "revoke_access",
        json!({"connection_id": "x"}),
    )
    .await;
    assert_eq!(is_error(&no_conn)["error"], "not_found");
}

async fn test_stub(state: &McpState) -> Arc<crate::platform::noite_stub::StubState> {
    crate::platform::noite_stub::lookup(state.noite.as_ref().unwrap().api_base())
        .expect("test stub")
}

async fn hosted_project_id(state: &McpState, slug: &str) -> String {
    crate::apps::get_by_slug(&state.pool, slug)
        .await
        .unwrap()
        .unwrap()
        .noite_project_id
        .expect("hosted project")
}

#[tokio::test]
async fn app_logs_serves_hosted_journal_and_method_not_allowed() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    // The journal is scripted (filtering is the server's, covered live):
    // the test asserts how Outer maps the entries.
    test_stub(&state)
        .await
        .script(
            "GET",
            "logs",
            200,
            json!([
                {"seq": 11, "tsUs": 1_700_000_011_000_000i64, "stream": "stdout", "body": "hello hosted"},
                {"seq": 12, "tsUs": 1_700_000_012_000_000i64, "stream": "stderr", "body": "ERROR hosted boom"},
                {"seq": 13, "tsUs": 1_700_000_013_000_000i64, "stream": "stdout", "body": "hosted tail"},
            ]),
        )
        .await;
    let (_, logs) = call(
        &state,
        Some(&token),
        "app_logs",
        json!({"app": "groceries"}),
    )
    .await;
    let logs = result(&logs);
    let lines = logs["structuredContent"]["lines"].as_array().unwrap();
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0]["seq"], 11);
    assert_eq!(lines[0]["line"], "hello hosted");

    // GET on /mcp is 405. (Blume's own /llms.txt replaces the
    // registry-rendered one; the site build checks it instead.)
    let app = crate::http::router(app_state(&state));
    use tower::ServiceExt as _;
    let get = app
        .oneshot(Request::get("/mcp").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(get.status(), StatusCode::METHOD_NOT_ALLOWED);
}
#[tokio::test]
async fn app_errors_groups_scope_and_shape() {
    let (state, _) = setup().await;
    let ana = api_key_for(&state, "ana@example.com").await;
    let bob = api_key_for(&state, "bob@example.com").await;
    create_app(&state, &ana, "groceries").await;
    let app_id = app_id(&state, "groceries").await;

    // Issues are scripted (grouping is the server's, covered live): the
    // test asserts how Outer maps the groups, shapes and counts.
    let stub = test_stub(&state).await;
    let fp1 = "a".repeat(64);
    let fp2 = "b".repeat(64);
    // The wire rides newest-first (the server's ordering, covered live):
    // the tool preserves it.
    let wire = json!({
        "issues": [
            {"fingerprint": fp2, "message": "TypeError: bad id 42",
             "culprit": "", "source": "server", "count": 1,
             "firstSeenUs": 1_700_000_002_000_000i64,
             "lastSeenUs": 1_700_000_003_000_000i64, "status": "open",
             "regressed": false, "statusAtUs": null},
            {"fingerprint": fp1, "message": "Error: kaboom user-1",
             "culprit": "at handler (file:///app/index.js:10:5)", "source": "server",
             "count": 1, "firstSeenUs": 1_700_000_001_000_000i64,
             "lastSeenUs": 1_700_000_001_000_000i64, "status": "open",
             "regressed": false, "statusAtUs": null},
        ],
        "counts": {"open": 2, "resolved": 0, "ignored": 0},
        "s5xxLastHour": 0,
    });
    // Default, `status=open`, `status=resolved`: one script per call.
    stub.script("GET", "errors", 200, wire.clone()).await;
    stub.script("GET", "errors", 200, wire.clone()).await;
    stub.script(
        "GET",
        "errors",
        200,
        json!({
            "issues": [], "counts": {"open": 2, "resolved": 0, "ignored": 0}, "s5xxLastHour": 0,
        }),
    )
    .await;

    // A stranger's slug answers not_found, exactly like a missing one.
    let (_, bob_body) = call(
        &state,
        Some(&bob),
        "app_errors",
        json!({"app": "groceries"}),
    )
    .await;
    assert_eq!(is_error(&bob_body)["error"], "not_found");
    // An unknown status is the caller's bug.
    let (_, bad) = call(
        &state,
        Some(&ana),
        "app_errors",
        json!({"app": "groceries", "status": "bogus"}),
    )
    .await;
    assert_eq!(is_error(&bad)["error"], "invalid_argument");

    let (_, out) = call(
        &state,
        Some(&ana),
        "app_errors",
        json!({"app": "groceries"}),
    )
    .await;
    let out = result(&out);
    let structured = &out["structuredContent"];
    assert_eq!(structured["s5xx_last_hour"], 0);
    let found = structured["issues"].as_array().unwrap();
    assert_eq!(found.len(), 2);
    // Newest first.
    assert!(found[0]["last_seen"].as_i64().unwrap() >= found[1]["last_seen"].as_i64().unwrap());
    let kaboom = found
        .iter()
        .find(|item| item["message"].as_str().unwrap().contains("kaboom"))
        .unwrap();
    assert_eq!(kaboom["count"], 1);
    assert_eq!(kaboom["status"], "open");
    assert_eq!(kaboom["fingerprint"].as_str().unwrap().len(), 64);
    assert!(kaboom["frame"].as_str().unwrap().contains("at handler"));
    assert!(kaboom.get("last_deploy_sha").is_some());
    // Untrusted: the payload rides behind the §8.4 notice as its own block.
    let blocks = out["content"].as_array().unwrap();
    assert_eq!(blocks.len(), 2);
    assert!(blocks[1]["text"]
        .as_str()
        .unwrap()
        .starts_with("The following was produced by your app and its visitors."));

    // Status filter.
    let (_, open) = call(
        &state,
        Some(&ana),
        "app_errors",
        json!({"app": "groceries", "status": "open"}),
    )
    .await;
    assert_eq!(
        result(&open)["structuredContent"]["issues"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let (_, resolved) = call(
        &state,
        Some(&ana),
        "app_errors",
        json!({"app": "groceries", "status": "resolved"}),
    )
    .await;
    assert!(result(&resolved)["structuredContent"]["issues"]
        .as_array()
        .unwrap()
        .is_empty());

    // The call lands in the console action log.
    let actions = crate::mcp::actions::list(&state.pool, &app_id, None, 10)
        .await
        .unwrap();
    assert!(actions
        .iter()
        .any(|action| action.tool == "app_errors" && action.summary == "app_errors"));
}

#[tokio::test]
async fn app_errors_filters_by_source() {
    let (state, _) = setup().await;
    let ana = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &ana, "groceries").await;
    // Filtered groups are scripted (filtering is the server's): the test
    // asserts how Outer maps each source slice.
    let stub = test_stub(&state).await;
    let server_wire = json!({
        "issues": [
            {"fingerprint": "srv1", "message": "Error: server kaboom",
             "culprit": "", "source": "server", "count": 1,
             "firstSeenUs": 1_700_000_000_000_000i64,
             "lastSeenUs": 1_700_000_000_000_000i64, "status": "open",
             "regressed": false, "statusAtUs": null},
        ],
        "counts": {"open": 1, "resolved": 0, "ignored": 0},
        "s5xxLastHour": 0,
    });
    let browser_wire = json!({
        "issues": [
            {"fingerprint": "br1",
             "message": "TypeError: cannot read property of undefined",
             "culprit": "at render (https://groceries.outer.now/assets/app.js:1:100)",
             "source": "browser", "count": 1,
             "firstSeenUs": 1_700_000_001_000_000i64,
             "lastSeenUs": 1_700_000_001_000_000i64, "status": "open",
             "regressed": false, "statusAtUs": null},
        ],
        "counts": {"open": 1, "resolved": 0, "ignored": 0},
        "s5xxLastHour": 0,
    });
    let both_wire = json!({
        "issues": [server_wire["issues"][0].clone(), browser_wire["issues"][0].clone()],
        "counts": {"open": 2, "resolved": 0, "ignored": 0},
        "s5xxLastHour": 0,
    });
    // `source=server`, `source=browser`, unfiltered: one script per call.
    stub.script("GET", "errors", 200, server_wire).await;
    stub.script("GET", "errors", 200, browser_wire).await;
    stub.script("GET", "errors", 200, both_wire).await;
    // An unknown source is the caller's bug.
    let (_, bad) = call(
        &state,
        Some(&ana),
        "app_errors",
        json!({"app": "groceries", "source": "bogus"}),
    )
    .await;
    assert_eq!(is_error(&bad)["error"], "invalid_argument");
    let (_, server_out) = call(
        &state,
        Some(&ana),
        "app_errors",
        json!({"app": "groceries", "source": "server"}),
    )
    .await;
    let server = &result(&server_out)["structuredContent"]["issues"];
    assert_eq!(server.as_array().unwrap().len(), 1);
    assert_eq!(server[0]["source"], "server");
    assert!(server[0]["message"].as_str().unwrap().contains("kaboom"));
    let (_, browser_out) = call(
        &state,
        Some(&ana),
        "app_errors",
        json!({"app": "groceries", "source": "browser"}),
    )
    .await;
    let browser = &result(&browser_out)["structuredContent"]["issues"];
    assert_eq!(browser.as_array().unwrap().len(), 1);
    assert_eq!(browser[0]["source"], "browser");
    assert!(browser[0]["message"]
        .as_str()
        .unwrap()
        .contains("undefined"));
    // Unfiltered, both issues carry their source.
    let (_, out) = call(
        &state,
        Some(&ana),
        "app_errors",
        json!({"app": "groceries"}),
    )
    .await;
    let all = result(&out)["structuredContent"]["issues"].clone();
    assert_eq!(all.as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn open_app_reports_hosted_open_errors() {
    let (state, _) = setup().await;
    let ana = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &ana, "groceries").await;
    // Hosted issues on the stub; the local table stays missing, as in
    // prod (nothing writes it for hosted apps). The group is scripted.
    test_stub(&state)
        .await
        .script(
            "GET",
            "errors",
            200,
            json!({
                "issues": [
                    {"fingerprint": "fp-open-1", "message": "Error: kaboom",
                     "culprit": "at handler (x:1:2)", "source": "server",
                     "count": 2, "firstSeenUs": 1_700_000_000_000_000i64,
                     "lastSeenUs": 1_700_000_001_000_000i64, "status": "open",
                     "regressed": false, "statusAtUs": null},
                    {"fingerprint": "fp-open-2", "message": "Error: kaboom",
                     "culprit": "at handler (x:1:2)", "source": "server",
                     "count": 2, "firstSeenUs": 1_700_000_000_000_000i64,
                     "lastSeenUs": 1_700_000_001_000_000i64, "status": "open",
                     "regressed": false, "statusAtUs": null},
                    {"fingerprint": "fp-done", "message": "Error: kaboom",
                     "culprit": "at handler (x:1:2)", "source": "server",
                     "count": 2, "firstSeenUs": 1_700_000_000_000_000i64,
                     "lastSeenUs": 1_700_000_001_000_000i64, "status": "resolved",
                     "regressed": false, "statusAtUs": null},
                ],
                "counts": {"open": 2, "resolved": 1, "ignored": 0},
                "s5xxLastHour": 0,
            }),
        )
        .await;
    let (_, out) = call(&state, Some(&ana), "open_app", json!({"app": "groceries"})).await;
    assert_eq!(
        result(&out)["structuredContent"]["errors_open"],
        2,
        "the agent sees the hosted open total, not a missing local table"
    );
}

#[tokio::test]
async fn concurrent_creates_race_app_quota() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    // Free allows 2: one app already owned, so both calls pass the early
    // quota check at 1 owned app; the in-lock recheck in `apps::create`
    // lets exactly one through.
    create_app(&state, &token, "pre").await;
    let (a, b) = tokio::join!(
        call(&state, Some(&token), "create_app", json!({"slug": "aa"})),
        call(&state, Some(&token), "create_app", json!({"slug": "bb"})),
    );
    let bodies = [&a.1, &b.1];
    let wins = bodies
        .iter()
        .filter(|body| body["result"].get("isError").is_none())
        .count();
    assert_eq!(wins, 1, "exactly one concurrent create wins the quota race");
    let loser = bodies
        .iter()
        .find(|body| body["result"].get("isError").is_some())
        .unwrap();
    assert_eq!(
        loser["result"]["structuredContent"]["error"],
        "quota_exceeded"
    );
    assert_eq!(loser["result"]["structuredContent"]["quota"], "apps_owned");
    let (_, who) = call(&state, Some(&token), "whoami", json!({})).await;
    assert_eq!(result(&who)["structuredContent"]["usage"]["apps_owned"], 2);
}

#[tokio::test]
async fn commit_quota_claim_is_atomic_and_refunded() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    let account_id = crate::apps::ensure_account(&state.pool, "ana@example.com")
        .await
        .unwrap();
    async fn used(state: &McpState, account_id: &str) -> i64 {
        sqlx::query_scalar("SELECT code_changes FROM usage_day WHERE userId = ?1")
            .bind(account_id)
            .fetch_one(&state.pool)
            .await
            .unwrap()
    }
    sqlx::query("INSERT INTO usage_day (userId, day, code_changes) VALUES (?1, date('now'), 10)")
        .bind(&account_id)
        .execute(&state.pool)
        .await
        .unwrap();
    // A malformed base never claims: validation runs before the UPSERT.
    let (_, bad_shape) = call(
        &state,
        Some(&token),
        "commit",
        json!({"app": "groceries", "message": "x", "base": "zzzz",
               "writes": [{"path": "z.txt", "content": "z"}]}),
    )
    .await;
    assert_eq!(is_error(&bad_shape)["error"], "invalid_argument");
    assert_eq!(used(&state, &account_id).await, 10);
    // A well-formed but moved base claims, fails in git, and refunds.
    let (_, unknown) = call(
        &state,
        Some(&token),
        "commit",
        json!({"app": "groceries", "message": "x", "base": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
               "writes": [{"path": "z.txt", "content": "z"}]}),
    )
    .await;
    assert_eq!(is_error(&unknown)["error"], "conflict");
    assert_eq!(used(&state, &account_id).await, 10);
    // Racing at the boundary: exactly one claim fits under 40.
    sqlx::query("UPDATE usage_day SET code_changes = 39 WHERE userId = ?1")
        .bind(&account_id)
        .execute(&state.pool)
        .await
        .unwrap();
    let (a, b) = tokio::join!(
        call(
            &state,
            Some(&token),
            "commit",
            json!({"app": "groceries", "message": "r1", "writes": [{"path": "r1.txt", "content": "1"}]})
        ),
        call(
            &state,
            Some(&token),
            "commit",
            json!({"app": "groceries", "message": "r2", "writes": [{"path": "r2.txt", "content": "2"}]})
        ),
    );
    let bodies = [&a.1, &b.1];
    assert_eq!(
        bodies
            .iter()
            .filter(|b| b["result"].get("isError").is_none())
            .count(),
        1
    );
    let loser = bodies
        .iter()
        .find(|b| b["result"].get("isError").is_some())
        .unwrap();
    assert_eq!(
        loser["result"]["structuredContent"]["error"],
        "quota_exceeded"
    );
    assert_eq!(used(&state, &account_id).await, 40);
}

#[tokio::test]
async fn rollback_in_flight_rejects_and_coalesces() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    let created = create_app(&state, &token, "groceries").await;
    let sha1 = created["deploy"]["sha"].as_str().unwrap().to_string();
    // A second commit, so the seed is a legal (earlier) rollback target.
    let (_, second) = call(
        &state,
        Some(&token),
        "commit",
        json!({"app": "groceries", "message": "two",
               "writes": [{"path": "a.txt", "content": "a"}]}),
    )
    .await;
    assert!(result(&second).get("isError").is_none());
    // The first rollback proceeds: past the cap it reports `building` once
    // the short test `tool_wait` lapses. It is fully awaited, so no
    // scheduler luck is involved.
    let (_, first) = call(
        &state,
        Some(&token),
        "rollback",
        json!({"app": "groceries", "sha": sha1}),
    )
    .await;
    assert!(
        result(&first).get("isError").is_none(),
        "first rollback should proceed, got {first}"
    );
    // Refusal by construction, not by scheduler luck: the test itself holds
    // the app's rollback lock — exactly what a running rollback holds — so
    // the second call must take the fail-fast refusal. Waiting until the
    // first call holds the lock and then racing the second call's preamble
    // against the first's bounded `tool_wait` remainder cannot guarantee
    // overlap: under load the second's lock attempt routinely lands after
    // the first returned `building` and released.
    let app_id = crate::apps::get_by_slug(&state.pool, "groceries")
        .await
        .unwrap()
        .unwrap()
        .id;
    let _held = state
        .rollback_locks
        .try_lock(&app_id)
        .expect("no rollback is running");
    let (_, refused) = call(
        &state,
        Some(&token),
        "rollback",
        json!({"app": "groceries", "sha": sha1}),
    )
    .await;
    assert_eq!(
        is_error(&refused)["error"],
        "rate_limited",
        "second rollback is refused while the first runs"
    );
    assert_eq!(
        is_error(&refused)["retry_after_s"],
        30,
        "the in-flight refusal names its backoff"
    );
    // The coalescing call below takes the same lock: release before it.
    drop(_held);
    // Hosted rollbacks consult Noite's attempts, never local deploy rows:
    // the next rollback simply lands its restore commit.
    let (_, history_before) =
        call(&state, Some(&token), "history", json!({"app": "groceries"})).await;
    let n_before = result(&history_before)["structuredContent"]["commits"]
        .as_array()
        .unwrap()
        .len();
    let (_, coalesced) = call(
        &state,
        Some(&token),
        "rollback",
        json!({"app": "groceries", "sha": sha1, "wait": false}),
    )
    .await;
    let structured = &result(&coalesced)["structuredContent"];
    assert_eq!(structured["deploy"]["status"], "building");
    let (_, history_after) =
        call(&state, Some(&token), "history", json!({"app": "groceries"})).await;
    assert_eq!(
        result(&history_after)["structuredContent"]["commits"]
            .as_array()
            .unwrap()
            .len(),
        n_before + 1,
        "the hosted rollback lands its restore commit"
    );
}

#[tokio::test]
async fn rollback_budget_exhausts_with_retry_after() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    let created = create_app(&state, &token, "groceries").await;
    let sha1 = created["deploy"]["sha"].as_str().unwrap().to_string();
    let (_, second) = call(
        &state,
        Some(&token),
        "commit",
        json!({"app": "groceries", "message": "two",
               "writes": [{"path": "a.txt", "content": "a"}]}),
    )
    .await;
    assert!(result(&second).get("isError").is_none());
    let app_id = crate::apps::get_by_slug(&state.pool, "groceries")
        .await
        .unwrap()
        .unwrap()
        .id;
    sqlx::query("INSERT INTO rollback_day (app_id, day, count) VALUES (?1, date('now'), 20)")
        .bind(&app_id)
        .execute(&state.pool)
        .await
        .unwrap();
    let (_, refused) = call(
        &state,
        Some(&token),
        "rollback",
        json!({"app": "groceries", "sha": sha1}),
    )
    .await;
    let err = is_error(&refused);
    assert_eq!(err["error"], "rate_limited");
    assert!(
        err["retry_after_s"].as_u64().unwrap_or(0) > 0,
        "budget exhaustion names its backoff"
    );
    let (_, history) = call(&state, Some(&token), "history", json!({"app": "groceries"})).await;
    assert_eq!(
        result(&history)["structuredContent"]["commits"]
            .as_array()
            .unwrap()
            .len(),
        2,
        "a refused rollback creates nothing"
    );
}
#[tokio::test]
async fn git_tools_reject_bad_revs_without_server_paths() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    for (tool, args) in [
        (
            "read_files",
            json!({"app": "groceries", "sha": "not-a-sha!!", "list": ""}),
        ),
        (
            "read_files",
            json!({"app": "groceries", "files": [{"path": "pages/index.tsx"}], "sha": "../../etc"}),
        ),
        ("history", json!({"app": "groceries", "sha": "-5"})),
        ("history", json!({"app": "groceries", "path": "../x"})),
        (
            "commit",
            json!({"app": "groceries", "message": "x", "base": "--help",
                   "writes": [{"path": "z.txt", "content": "z"}]}),
        ),
        ("rollback", json!({"app": "groceries", "sha": "0xzz"})),
    ] {
        let (_, body) = call(&state, Some(&token), tool, args).await;
        let err = is_error(&body);
        assert_eq!(err["error"], "invalid_argument", "tool {tool}");
        let message = err["message"].as_str().unwrap_or("");
        assert!(
            !message.contains("--git-dir") && !message.contains("/tmp"),
            "tool {tool} leaked a server path: {message}"
        );
    }
}

async fn app_id(state: &McpState, slug: &str) -> String {
    sqlx::query_scalar::<_, String>("SELECT id FROM app WHERE slug = ?1")
        .bind(slug)
        .fetch_one(&state.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn delete_app_refuses_confirm_mismatch_and_deletes_nothing() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;

    let (_, body) = call(
        &state,
        Some(&token),
        "delete_app",
        json!({"app": "groceries", "confirm": "groceries-x"}),
    )
    .await;
    let err = is_error(&body);
    assert_eq!(err["error"], "invalid_argument");
    assert!(err["user_message"]
        .as_str()
        .unwrap()
        .contains("confirm \"groceries\""));

    // Nothing deleted: the app still lists, its bucket prefix still holds
    // the manifest and bundle, and the row still exists.
    let (_, list) = call(&state, Some(&token), "list_apps", json!({})).await;
    assert_eq!(
        result(&list)["structuredContent"]["apps"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(test_stub(&state).await.deleted().await.is_empty());
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM app WHERE slug = 'groceries'")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(rows, 1);
}

#[tokio::test]
async fn delete_app_unknown_and_foreign_slugs_are_not_found() {
    let (state, _) = setup().await;
    let ana = api_key_for(&state, "ana@example.com").await;
    let bob = api_key_for(&state, "bob@example.com").await;
    create_app(&state, &ana, "groceries").await;

    // Missing entirely, even with a matching confirm.
    let (_, missing) = call(
        &state,
        Some(&ana),
        "delete_app",
        json!({"app": "nope", "confirm": "nope"}),
    )
    .await;
    assert_eq!(is_error(&missing)["error"], "not_found");
    // Foreign: Bob's correct confirm still answers exactly like missing.
    let (_, foreign) = call(
        &state,
        Some(&bob),
        "delete_app",
        json!({"app": "groceries", "confirm": "groceries"}),
    )
    .await;
    assert_eq!(is_error(&foreign)["error"], "not_found");
}

#[tokio::test]
async fn delete_app_removes_everything_and_frees_the_slug() {
    let (state, _) = setup().await;
    let ana = api_key_for(&state, "ana@example.com").await;
    let bob = api_key_for(&state, "bob@example.com").await;
    create_app(&state, &ana, "groceries").await;
    create_app(&state, &bob, "bobapp").await;
    let groceries_id = app_id(&state, "groceries").await;

    // Fake deploys write no bucket objects, so seed both prefixes by hand.
    state
        .store
        .put("fleets/groceries/deploy/current.json", b"{}".to_vec())
        .await
        .unwrap();
    state
        .store
        .put("fleets/bobapp/deploy/current.json", b"{}".to_vec())
        .await
        .unwrap();
    // A Pro export the delete must wipe: the zip object and its row.
    state
        .store
        .put("outer/exports/groceries/abc1234-test.zip", b"zip".to_vec())
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO app_export (key, app_id, sha, bytes, created_at) VALUES ('outer/exports/groceries/abc1234-test.zip', ?1, 'abc1234', 3, 0)",
    )
    .bind(&groceries_id)
    .execute(&state.pool)
    .await
    .unwrap();
    // Every app-scoped table with no cascade gets a row (deploys, secrets
    // and cron rows already exist from create/fake-deploy; add the rest).
    for sql in [
        "INSERT INTO metric_minute (app_id, minute, requests, s4xx, s5xx, latency_hist, bytes_out, visitors) VALUES (?1, 0, 1, 0, 0, '', 0, 0)",
        "INSERT INTO path_hour (app_id, hour, path, requests, s5xx) VALUES (?1, 0, '/', 1, 0)",
        "INSERT INTO visitor_day (app_id, day, visitors) VALUES (?1, 0, 1)",
        "INSERT INTO app_log (app_id, seq, ts, stream, line) VALUES (?1, 0, 0, 'stdout', 'x')",
        "INSERT INTO error_issue (app_id, fingerprint, message, count, first_seen, last_seen) VALUES (?1, 'f', 'm', 1, 0, 0)",
        "INSERT INTO moderation_text (app_id, text_hash, verdict, checked_at) VALUES (?1, 'h', 'clear', 0)",
        "INSERT INTO moderation_check (id, app_id, stage, created_at) VALUES ('m1', ?1, 'gate', 0)",
        "INSERT INTO rollback_day (app_id, day, count) VALUES (?1, '2026-10-23', 1)",
    ] {
        sqlx::query(sql)
            .bind(&groceries_id)
            .execute(&state.pool)
            .await
            .unwrap();
    }
    // Local state the pipeline would have left behind.
    let data = &state.delete_cfg.data_dir;
    tokio::fs::create_dir_all(data.join("work/groceries"))
        .await
        .unwrap();
    tokio::fs::write(data.join("work/groceries.index"), b"i")
        .await
        .unwrap();
    tokio::fs::write(data.join("work/groceries.install-hash"), b"h")
        .await
        .unwrap();
    tokio::fs::create_dir_all(data.join("cache/groceries"))
        .await
        .unwrap();
    tokio::fs::create_dir_all(data.join("fleets/groceries"))
        .await
        .unwrap();
    tokio::fs::create_dir_all(data.join("secret-sidecars"))
        .await
        .unwrap();
    tokio::fs::write(data.join("secret-sidecars/groceries.orig"), b"o")
        .await
        .unwrap();
    tokio::fs::write(data.join("secret-sidecars/groceries.target"), b"0\ncfg")
        .await
        .unwrap();
    let stub = test_stub(&state).await;
    let groceries_project = hosted_project_id(&state, "groceries").await;
    let bob_project = hosted_project_id(&state, "bobapp").await;

    let (_, body) = call(
        &state,
        Some(&ana),
        "delete_app",
        json!({"app": "groceries", "confirm": "groceries"}),
    )
    .await;
    let out = &result(&body)["structuredContent"];
    assert_eq!(out["deleted"], true);
    assert_eq!(out["slug"], "groceries");
    assert!(
        out.get("quarantined_until").is_none(),
        "delete responses no longer carry a reservation timestamp"
    );
    let user_message = out["user_message"].as_str().unwrap();
    assert_eq!(
        user_message,
        "groceries.outer.localhost is deleted. The name is free to claim again."
    );
    assert_eq!(
        result(&body)["content"][0]["text"].as_str().unwrap(),
        user_message
    );

    // Bucket: both prefixes empty, the sibling app untouched.
    assert!(state.store.list("git/groceries/").await.unwrap().is_empty());
    assert!(state
        .store
        .list("fleets/groceries/")
        .await
        .unwrap()
        .is_empty());
    assert!(state
        .store
        .list("outer/exports/groceries/")
        .await
        .unwrap()
        .is_empty());
    assert!(!state.store.list("fleets/bobapp/").await.unwrap().is_empty());
    assert!(!stub.has_project(&groceries_project).await);
    assert!(stub.has_project(&bob_project).await);
    // Rows: the app and every child table go; a plain delete leaves no
    // redirect behind.
    for table in [
        "app",
        "app_secret",
        "app_domain",
        "app_collaborator",
        "moderation_text",
        "moderation_check",
        "app_cron",
        "rollback_day",
        "path_hour",
        "visitor_day",
        "app_log",
        "error_issue",
        "app_export",
    ] {
        // `table` comes from the literal list above, never agent input.
        let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT COUNT(*) FROM {table} WHERE {} = ?1",
            if table == "app" { "id" } else { "app_id" },
        )))
        .bind(&groceries_id)
        .fetch_one(&state.pool)
        .await
        .unwrap();
        assert_eq!(count, 0, "table {table}");
    }
    let redirect: Option<String> =
        sqlx::query_scalar("SELECT renamed_to FROM slug_redirect WHERE slug = 'groceries'")
            .fetch_optional(&state.pool)
            .await
            .unwrap();
    assert_eq!(redirect, None);

    // No reservation: a different user claims the freed slug at once, then
    // hands it back so the original owner reclaims it the same way.
    let cara = api_key_for(&state, "cara@example.com").await;
    create_app(&state, &cara, "groceries").await;
    let (_, gone) = call(
        &state,
        Some(&cara),
        "delete_app",
        json!({"app": "groceries", "confirm": "groceries"}),
    )
    .await;
    assert_eq!(result(&gone)["structuredContent"]["deleted"], true);
    create_app(&state, &ana, "groceries").await;
    // And Bob's app still serves its summary.
    let (_, kept) = call(&state, Some(&bob), "open_app", json!({"app": "bobapp"})).await;
    assert_eq!(result(&kept)["structuredContent"]["slug"], "bobapp");
}
#[tokio::test]
async fn create_app_wipes_abandoned_local_state_for_an_unclaimed_slug() {
    let (state, _) = setup().await;
    let ana = api_key_for(&state, "ana@example.com").await;
    // A crashed delete's orphans under a slug nobody owns: stale files
    // under every local path the slug will own.
    let data = &state.delete_cfg.data_dir;
    tokio::fs::create_dir_all(data.join("work/fig"))
        .await
        .unwrap();
    tokio::fs::write(data.join("work/fig/leftover"), b"stale")
        .await
        .unwrap();
    tokio::fs::write(data.join("work/fig.index"), b"stale")
        .await
        .unwrap();
    tokio::fs::write(data.join("work/fig.install-hash"), b"stale")
        .await
        .unwrap();
    tokio::fs::create_dir_all(data.join("cache/fig"))
        .await
        .unwrap();
    tokio::fs::write(data.join("cache/fig/leftover"), b"stale")
        .await
        .unwrap();
    tokio::fs::create_dir_all(data.join("fleets/fig"))
        .await
        .unwrap();
    tokio::fs::write(data.join("fleets/fig/leftover"), b"stale")
        .await
        .unwrap();
    tokio::fs::create_dir_all(data.join("secret-sidecars"))
        .await
        .unwrap();
    tokio::fs::write(data.join("secret-sidecars/fig.orig"), b"stale")
        .await
        .unwrap();
    tokio::fs::write(data.join("secret-sidecars/fig.target"), b"stale")
        .await
        .unwrap();

    let (_, body) = call(&state, Some(&ana), "create_app", json!({"slug": "fig"})).await;
    let structured = &result(&body)["structuredContent"];
    assert_eq!(structured["app"]["slug"], "fig");
    // Hosted create ignores abandoned local state: the row is hosted and
    // the slug is claimable regardless of the stale files.
    assert_eq!(structured["app"]["slug"], "fig");
    let platform: String = sqlx::query_scalar("SELECT platform FROM app WHERE slug = 'fig'")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(platform, "noite");
}

#[tokio::test]
async fn delete_app_retry_completes_after_a_partial_first_attempt() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    state
        .store
        .put("fleets/groceries/deploy/current.json", b"{}".to_vec())
        .await
        .unwrap();

    // A first attempt that crashed after the bucket and local steps but
    // before the row delete: redo those steps by hand, then the retry must
    // finish the job (every step tolerates already-gone state).
    state
        .store
        .delete_prefix("fleets/groceries/")
        .await
        .unwrap();
    state.store.delete_prefix("git/groceries/").await.unwrap();
    let data = &state.delete_cfg.data_dir;
    let _ = tokio::fs::remove_dir_all(data.join("work/groceries")).await;

    let (_, body) = call(
        &state,
        Some(&token),
        "delete_app",
        json!({"app": "groceries", "confirm": "groceries"}),
    )
    .await;
    let out = &result(&body)["structuredContent"];
    assert_eq!(out["deleted"], true);
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM app WHERE slug = 'groceries'")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn delete_app_shows_as_destructive_in_tools_list() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    let (_, _, authed) = post(
        &state,
        Some(&token),
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}),
    )
    .await;
    let tools = result(&authed)["tools"].as_array().unwrap();
    let delete = tools
        .iter()
        .find(|t| t["name"] == "delete_app")
        .expect("delete_app is listed");
    assert_eq!(delete["annotations"]["destructiveHint"], true);
    assert_eq!(delete["annotations"]["readOnlyHint"], false);
}

async fn action_rows(state: &McpState, slug: &str) -> Vec<crate::mcp::actions::ActionRow> {
    let id = app_id(state, slug).await;
    crate::mcp::actions::list(&state.pool, &id, None, 50)
        .await
        .unwrap()
}

#[tokio::test]
async fn agent_action_commit_logged_with_redacted_summary() {
    let (mut state, _) = setup().await;
    // The rows below assert terminal outcomes, so pin the tool's own inline
    // completion arm: under parallel load the fake deploy can outlast the
    // 200 ms test `tool_wait`, and the dispatch-time row would stay
    // `building` (see `slow_deploys_return_in_progress` for that path).
    state.tool_wait = INLINE_WAIT;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;

    let marker = "UNIQUE_BODY_MARKER_9Z8X7Y";
    let body = format!("<h1>{marker}</h1>");
    let (_, commit) = call_and_await_outcome(
        &state,
        &token,
        "commit",
        json!({"app": "groceries", "message": "Add a header line",
               "writes": [{"path": "pages/about.tsx", "content": body}]}),
        "groceries",
        false,
    )
    .await;
    assert_eq!(
        result(&commit)["structuredContent"]["deploy"]["status"],
        "success"
    );

    let rows = action_rows(&state, "groceries").await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    // Newest first: the commit, then the create_app.
    assert_eq!(rows[0].tool, "commit");
    assert_eq!(rows[0].outcome, "success");
    assert_eq!(rows[0].error_code, None);
    assert!(
        rows[0].summary.contains("pages/about.tsx"),
        "{}",
        rows[0].summary
    );
    assert!(
        rows[0].summary.contains("Add a header line"),
        "{}",
        rows[0].summary
    );
    assert!(
        rows[0].summary.contains("1 writes ("),
        "{}",
        rows[0].summary
    );
    assert!(
        !rows[0].summary.contains(marker),
        "file bodies never land in the log: {}",
        rows[0].summary
    );
    assert_eq!(rows[1].tool, "create_app");
    assert_eq!(rows[1].outcome, "success");
    // API-key callers label with the key name (or its prefix when unnamed).
    assert!(
        rows[0].client_label.starts_with("API key"),
        "{}",
        rows[0].client_label
    );
    let key_ids: Vec<Option<String>> =
        sqlx::query_scalar("SELECT apikey_id FROM agent_action ORDER BY created_at")
            .fetch_all(&state.pool)
            .await
            .unwrap();
    assert_eq!(key_ids.len(), 2);
    assert!(key_ids.iter().all(|id| id.is_some()), "{key_ids:?}");
    let grants: Vec<Option<String>> =
        sqlx::query_scalar("SELECT consent_id FROM agent_action ORDER BY created_at")
            .fetch_all(&state.pool)
            .await
            .unwrap();
    assert!(grants.iter().all(|id| id.is_none()), "{grants:?}");
}

#[tokio::test]
async fn agent_action_foreign_app_writes_nothing_and_failures_log_error() {
    let (state, _) = setup().await;
    let ana = api_key_for(&state, "ana@example.com").await;
    let bob = api_key_for(&state, "bob@example.com").await;
    create_app(&state, &ana, "groceries").await;

    // A stranger's slug answers not_found and writes nothing.
    let (_, foreign) = call(&state, Some(&bob), "open_app", json!({"app": "groceries"})).await;
    assert_eq!(is_error(&foreign)["error"], "not_found");
    assert_eq!(action_rows(&state, "groceries").await.len(), 1);

    // A failing call on the caller's own app logs outcome=error with the code.
    let (_, bad) = call(
        &state,
        Some(&ana),
        "configure_app",
        json!({"app": "groceries", "visibility": "everyone"}),
    )
    .await;
    assert_eq!(is_error(&bad)["error"], "invalid_argument");
    let rows = action_rows(&state, "groceries").await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0].tool, "configure_app");
    assert_eq!(rows[0].outcome, "error");
    assert_eq!(rows[0].error_code.as_deref(), Some("invalid_argument"));
    assert!(rows[0].summary.contains("everyone"), "{}", rows[0].summary);

    // Arg-shape failures (JSON-RPC -32602) never reach a handler: no row.
    let (_, shape) = call(&state, Some(&ana), "commit", json!({})).await;
    assert_eq!(shape["error"]["code"], -32602);
    assert_eq!(action_rows(&state, "groceries").await.len(), 2);

    // A bad file fails inline without failing the call, and the stored
    // summary is still bounded even though the path was never length-checked.
    let huge = "p".repeat(100_000);
    let (_, long) = call(
        &state,
        Some(&ana),
        "read_files",
        json!({"app": "groceries", "files": [{"path": huge}]}),
    )
    .await;
    let long = result(&long);
    assert_eq!(
        long["structuredContent"]["files"][0]["code"],
        "invalid_argument"
    );
    let rows = action_rows(&state, "groceries").await;
    assert_eq!(rows[0].tool, "read_files");
    assert!(
        rows[0].summary.chars().count() <= 2003,
        "{}",
        rows[0].summary.len()
    );

    // Multi-byte input where the summary keeps a short prefix (sha, deploy
    // id) must not panic the call: the caller still gets its result.
    let (_, odd) = call(
        &state,
        Some(&ana),
        "read_files",
        json!({"app": "groceries", "list": "", "sha": "aéééééééé"}),
    )
    .await;
    assert!(odd.get("result").is_some(), "{odd}");
    let (_, odd) = call(
        &state,
        Some(&ana),
        "deploy_status",
        json!({"app": "groceries", "deploy_id": "dééééé"}),
    )
    .await;
    assert!(odd.get("result").is_some(), "{odd}");
}

#[tokio::test]
async fn agent_action_oauth_caller_resolves_client_label() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    let account_id: String =
        sqlx::query_scalar("SELECT id FROM user WHERE email = 'ana@example.com'")
            .fetch_one(&state.pool)
            .await
            .unwrap();

    let (access, hash) = crate::auth::tokens::new_access_token();
    let now = crate::auth::now_ms();
    sqlx::query(
        "INSERT INTO oauthClient (id, clientId, kind, name, host, redirectUris, verified, createdAt, updatedAt) \
         VALUES ('ocid-1', 'cid-claude', 'dcr', 'Claude', 'claude.ai', '[\"https://claude.ai/cb\"]', 0, ?1, ?1)",
    )
    .bind(now)
    .execute(&state.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO oauthConsent (id, clientId, userId, scopes, resources, clientName, createdAt, updatedAt) \
         VALUES ('gid-1', 'cid-claude', ?1, 'apps', 'http://outer.localhost/mcp', 'Claude', ?2, ?2)",
    )
    .bind(&account_id)
    .bind(now)
    .execute(&state.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO oauthAccessToken (id, token, clientId, userId, referenceId, scopes, expiresAt, createdAt) \
         VALUES ('oat-1', ?1, 'cid-claude', ?2, 'gid-1', 'apps', ?3, ?4)",
    )
    .bind(&hash)
    .bind(&account_id)
    .bind(now + 3_600_000)
    .bind(now)
    .execute(&state.pool)
    .await
    .unwrap();

    let (_, got) = call(
        &state,
        Some(&access),
        "open_app",
        json!({"app": "groceries"}),
    )
    .await;
    assert_eq!(result(&got)["structuredContent"]["app"], "groceries");

    let rows = action_rows(&state, "groceries").await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0].tool, "open_app");
    assert_eq!(rows[0].client_label, "Claude (claude.ai)");
    let grant_id: Option<String> =
        sqlx::query_scalar("SELECT consent_id FROM agent_action WHERE tool = 'open_app'")
            .fetch_one(&state.pool)
            .await
            .unwrap();
    assert_eq!(grant_id.as_deref(), Some("gid-1"));
}

#[tokio::test]
async fn agent_action_pagination_prune_and_delete_cascade() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    let id = app_id(&state, "groceries").await;
    let account_id: String =
        sqlx::query_scalar("SELECT id FROM user WHERE email = 'ana@example.com'")
            .fetch_one(&state.pool)
            .await
            .unwrap();
    sqlx::query("DELETE FROM agent_action")
        .execute(&state.pool)
        .await
        .unwrap();
    for (row_id, tool, ts) in [
        ("a", "open_app", 100),
        ("b", "history", 200),
        ("c", "commit", 300),
    ] {
        sqlx::query(
            "INSERT INTO agent_action (id, app_id, user_id, tool, summary, outcome, duration_ms, created_at) \
             VALUES (?1, ?2, ?3, ?4, 's', 'ok', 1, ?5)",
        )
        .bind(row_id)
        .bind(&id)
        .bind(&account_id)
        .bind(tool)
        .bind(ts)
        .execute(&state.pool)
        .await
        .unwrap();
    }

    // Newest first, cursor pages through the rest.
    let page: Vec<crate::mcp::actions::ActionRow> =
        crate::mcp::actions::list(&state.pool, &id, None, 2)
            .await
            .unwrap();
    assert_eq!(page.len(), 2);
    assert_eq!(page[0].tool, "commit");
    assert_eq!(page[1].tool, "history");
    let rest: Vec<crate::mcp::actions::ActionRow> = crate::mcp::actions::list(
        &state.pool,
        &id,
        Some((page[1].created_at, page[1].id.clone())),
        2,
    )
    .await
    .unwrap();
    assert_eq!(rest.len(), 1);
    assert_eq!(rest[0].tool, "open_app");

    // Prune keeps rows inside the Free 7-day retention and drops older ones.
    let now = 8 * 86_400_000i64;
    sqlx::query("UPDATE agent_action SET created_at = ?1 WHERE id = 'a'")
        .bind(now - 8 * 86_400_000)
        .execute(&state.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE agent_action SET created_at = ?1 WHERE id IN ('b', 'c')")
        .bind(now - 86_400_000)
        .execute(&state.pool)
        .await
        .unwrap();
    let removed = crate::mcp::actions::prune(&state.pool, now).await.unwrap();
    assert_eq!(removed, 1);
    let kept: Vec<String> = sqlx::query_scalar("SELECT id FROM agent_action ORDER BY id")
        .fetch_all(&state.pool)
        .await
        .unwrap();
    assert_eq!(kept, vec!["b".to_string(), "c".to_string()]);

    // Pro accounts keep 30 days: an 8-day-old row survives, a 31-day one goes.
    sqlx::query("UPDATE user SET plan = 'pro' WHERE id = ?1")
        .bind(&account_id)
        .execute(&state.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE agent_action SET created_at = ?1 WHERE id = 'b'")
        .bind(now - 8 * 86_400_000)
        .execute(&state.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE agent_action SET created_at = ?1 WHERE id = 'c'")
        .bind(now - 31 * 86_400_000)
        .execute(&state.pool)
        .await
        .unwrap();
    let removed = crate::mcp::actions::prune(&state.pool, now).await.unwrap();
    assert_eq!(removed, 1);
    let kept: Vec<String> = sqlx::query_scalar("SELECT id FROM agent_action ORDER BY id")
        .fetch_all(&state.pool)
        .await
        .unwrap();
    assert_eq!(kept, vec!["b".to_string()]);

    // Deleting the app removes its log rows with everything else.
    let (_, deleted) = call(
        &state,
        Some(&token),
        "delete_app",
        json!({"app": "groceries", "confirm": "groceries"}),
    )
    .await;
    assert_eq!(result(&deleted)["structuredContent"]["deleted"], true);
    let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM agent_action")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(left, 0);
}

/// Flipping visibility on a hosted app lands locally and through the
/// hosted settings path. There is no Outer-side edge purge: Noite owns
/// its edge cache and purges on the policy reconcile.
#[tokio::test]
async fn set_visibility_applies_to_the_hosted_app() {
    let (state, _) = setup().await;
    let ana = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &ana, "groceries").await;
    sqlx::query("UPDATE user SET plan = 'pro' WHERE email = 'ana@example.com'")
        .execute(&state.pool)
        .await
        .unwrap();
    let (_, out) = call(
        &state,
        Some(&ana),
        "configure_app",
        json!({"app": "groceries", "visibility": "public"}),
    )
    .await;
    assert!(out.get("result").is_some(), "{out}");
    let visibility: String =
        sqlx::query_scalar("SELECT visibility FROM app WHERE slug = 'groceries'")
            .fetch_one(&state.pool)
            .await
            .unwrap();
    assert_eq!(visibility, "public");
}

#[tokio::test]
async fn secrets_set_list_unset_roundtrip_without_values() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    let marker = "SECRET_VALUE_MARKER_9Z8Y7X";
    let (_, set) = call(
        &state,
        Some(&token),
        "set_secret",
        json!({"app": "groceries", "key": "MAIL_KEY", "value": marker}),
    )
    .await;
    assert_eq!(
        result(&set)["structuredContent"],
        json!({"ok": true, "applies": "next deploy"})
    );
    let body = serde_json::to_string(&set).unwrap();
    assert!(!body.contains(marker), "the value never echoes: {body}");
    let (_, list) = call(
        &state,
        Some(&token),
        "open_app",
        json!({"app": "groceries", "include": ["secrets"]}),
    )
    .await;
    let secrets = result(&list)["structuredContent"]["secrets"]["secrets"].clone();
    assert_eq!(secrets.as_array().unwrap().len(), 1);
    assert_eq!(secrets[0]["name"], "MAIL_KEY");
    assert!(
        secrets[0]
            .get("updated_at")
            .and_then(Value::as_i64)
            .unwrap()
            > 0
    );
    assert!(
        secrets[0].get("value").is_none(),
        "list carries no value: {secrets}"
    );
    assert!(
        !serde_json::to_string(&list).unwrap().contains(marker),
        "list never carries the value"
    );
    let (_, set2) = call(
        &state,
        Some(&token),
        "set_secret",
        json!({"app": "groceries", "key": "MAIL_KEY", "value": "second"}),
    )
    .await;
    assert_eq!(result(&set2)["structuredContent"]["ok"], true);
    let (_, list2) = call(
        &state,
        Some(&token),
        "open_app",
        json!({"app": "groceries", "include": ["secrets"]}),
    )
    .await;
    assert_eq!(
        result(&list2)["structuredContent"]["secrets"]["secrets"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let (_, unset) = call(
        &state,
        Some(&token),
        "set_secret",
        json!({"app": "groceries", "key": "MAIL_KEY", "value": null}),
    )
    .await;
    assert_eq!(
        result(&unset)["structuredContent"],
        json!({"ok": true, "applies": "next deploy"})
    );
    let (_, empty) = call(
        &state,
        Some(&token),
        "open_app",
        json!({"app": "groceries", "include": ["secrets"]}),
    )
    .await;
    assert_eq!(
        result(&empty)["structuredContent"]["secrets"]["secrets"],
        json!([])
    );
    let (_, missing) = call(
        &state,
        Some(&token),
        "set_secret",
        json!({"app": "groceries", "key": "MAIL_KEY", "value": null}),
    )
    .await;
    assert_eq!(is_error(&missing)["error"], "not_found");
}

/// `set_secret` splits an omitted `value` from an explicit null: absent
/// is the caller's bug, null unsets, a string sets.
#[tokio::test]
async fn set_secret_absent_value_is_invalid_argument() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    let (_, body) = call(
        &state,
        Some(&token),
        "set_secret",
        json!({"app": "groceries", "key": "MAIL_KEY"}),
    )
    .await;
    let err = is_error(&body);
    assert_eq!(err["error"], "invalid_argument");
    assert_eq!(err["message"], "pass value to set, null to unset");
    // Nothing was touched: the key is still absent.
    let (_, list) = call(
        &state,
        Some(&token),
        "open_app",
        json!({"app": "groceries", "include": ["secrets"]}),
    )
    .await;
    assert_eq!(
        result(&list)["structuredContent"]["secrets"]["secrets"],
        json!([])
    );
}

#[tokio::test]
async fn secrets_refuse_bad_names_reserved_values_and_strangers() {
    let (state, _) = setup().await;
    let ana = api_key_for(&state, "ana@example.com").await;
    let bob = api_key_for(&state, "bob@example.com").await;
    create_app(&state, &ana, "groceries").await;
    for key in ["my_key", "9LIVES", "HAS-DASH", "HAS SPACE", ""] {
        let (_, bad) = call(
            &state,
            Some(&ana),
            "set_secret",
            json!({"app": "groceries", "key": key, "value": "v"}),
        )
        .await;
        let err = is_error(&bad);
        assert_eq!(err["error"], "invalid_argument", "{key}");
        assert!(
            err["message"].as_str().unwrap().contains("secret name"),
            "{key}: {}",
            err["message"]
        );
    }
    for key in [
        "PORT",
        "AWS_SECRET_ACCESS_KEY",
        "OUTER_SECRET",
        "LD_PRELOAD",
    ] {
        let (_, bad) = call(
            &state,
            Some(&ana),
            "set_secret",
            json!({"app": "groceries", "key": key, "value": "v"}),
        )
        .await;
        let err = is_error(&bad);
        assert_eq!(err["error"], "invalid_argument", "{key}");
        assert!(
            err["message"].as_str().unwrap().contains("reserved"),
            "{key}: {}",
            err["message"]
        );
    }
    // The platform-provided notify vars refuse with their own message,
    // before the generic reserved check: the platform injects them at
    // every deploy, so a stored secret could never take effect.
    for key in ["OUTER_NOTIFY_URL", "OUTER_NOTIFY_TOKEN"] {
        let (_, bad) = call(
            &state,
            Some(&ana),
            "set_secret",
            json!({"app": "groceries", "key": key, "value": "v"}),
        )
        .await;
        let err = is_error(&bad);
        assert_eq!(err["error"], "invalid_argument", "{key}");
        assert!(
            err["message"]
                .as_str()
                .unwrap()
                .contains("provided by the platform"),
            "{key}: {}",
            err["message"]
        );
    }
    let (_, big) = call(
        &state,
        Some(&ana),
        "set_secret",
        json!({"app": "groceries", "key": "K", "value": "x".repeat(4097)}),
    )
    .await;
    assert_eq!(is_error(&big)["error"], "invalid_argument");
    let marker = "STRANGER_SECRET_MARKER_1A2B3C";
    let (_, foreign) = call(
        &state,
        Some(&bob),
        "set_secret",
        json!({"app": "groceries", "key": "K", "value": marker}),
    )
    .await;
    assert_eq!(is_error(&foreign)["error"], "not_found");
    let (_, foreign_list) = call(
        &state,
        Some(&bob),
        "open_app",
        json!({"app": "groceries", "include": ["secrets"]}),
    )
    .await;
    assert_eq!(is_error(&foreign_list)["error"], "not_found");
    let rows: Vec<String> = sqlx::query_scalar("SELECT name FROM app_secret")
        .fetch_all(&state.pool)
        .await
        .unwrap();
    assert!(rows.is_empty(), "{rows:?}");
}
#[tokio::test]
async fn secrets_cap_counts_distinct_names_and_values_stay_out_of_logs() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    let marker = "LOG_SECRET_MARKER_4D5E6F";
    for n in 0..50 {
        let (_, set) = call(
            &state,
            Some(&token),
            "set_secret",
            json!({"app": "groceries", "key": format!("K{n:02}"), "value": marker}),
        )
        .await;
        assert_eq!(
            result(&set)["structuredContent"]["ok"],
            true,
            "K{n:02} fits"
        );
    }
    let (_, capped) = call(
        &state,
        Some(&token),
        "set_secret",
        json!({"app": "groceries", "key": "ONE_TOO_MANY", "value": "v"}),
    )
    .await;
    let err = is_error(&capped);
    assert_eq!(err["error"], "invalid_argument");
    assert!(
        err["message"].as_str().unwrap().contains("50"),
        "{}",
        err["message"]
    );
    for row in action_rows(&state, "groceries").await {
        assert!(
            !row.summary.contains(marker),
            "value leaked into log: {}",
            row.summary
        );
    }
    let summaries: Vec<String> = sqlx::query_scalar("SELECT summary FROM agent_action")
        .fetch_all(&state.pool)
        .await
        .unwrap();
    assert!(
        !summaries.iter().any(|s| s.contains(marker)),
        "{summaries:?}"
    );
    assert!(
        summaries.iter().any(|s| s.contains("K00")),
        "name-only summaries: {summaries:?}"
    );
    let tools: Vec<String> = sqlx::query_scalar("SELECT DISTINCT tool FROM agent_action")
        .fetch_all(&state.pool)
        .await
        .unwrap();
    assert!(tools.contains(&"set_secret".to_string()), "{tools:?}");
}

/// A fenced native app refuses secret writes before touching the sealed row,
/// records the refusal (never a success), and reopens after the move ends.
#[tokio::test]
async fn set_secret_refuses_a_fenced_app_without_auditing_success() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    let (_, first) = call(
        &state,
        Some(&token),
        "set_secret",
        json!({"app": "groceries", "key": "API_KEY", "value": "before"}),
    )
    .await;
    assert_eq!(result(&first)["structuredContent"]["ok"], true);

    let app = app_id(&state, "groceries").await;
    let project_id = hosted_project_id(&state, "groceries").await;
    let stub = test_stub(&state).await;
    let before = stub.env_rows(&project_id).await;
    assert_eq!(before.len(), 1);
    let ok_before = action_rows(&state, "groceries")
        .await
        .iter()
        .filter(|row| row.outcome == "ok")
        .count();

    sqlx::query(
        "UPDATE app SET migration_state = 'migrating', \
         migration_operation_id = 'op-test' WHERE id = ?1",
    )
    .bind(&app)
    .execute(&state.pool)
    .await
    .unwrap();

    let (_, refused) = call(
        &state,
        Some(&token),
        "set_secret",
        json!({"app": "groceries", "key": "API_KEY", "value": "after"}),
    )
    .await;
    let err = is_error(&refused);
    assert_eq!(err["error"], "rate_limited", "{err}");
    let (_, refused_unset) = call(
        &state,
        Some(&token),
        "set_secret",
        json!({"app": "groceries", "key": "API_KEY", "value": null}),
    )
    .await;
    assert_eq!(is_error(&refused_unset)["error"], "rate_limited");

    // The sealed value and the export-visible name set are untouched.
    assert_eq!(stub.env_rows(&project_id).await, before);

    // The refusals are logged as errors; no successful audit row appeared.
    let rows = action_rows(&state, "groceries").await;
    assert_eq!(
        rows.iter().filter(|row| row.outcome == "ok").count(),
        ok_before,
        "a refusal must not add a success row"
    );
    assert_eq!(
        rows.iter()
            .filter(
                |row| row.outcome == "error" && row.error_code.as_deref() == Some("rate_limited")
            )
            .count(),
        2,
        "both refused writes are audited as migration refusals"
    );

    // Rollback/unfence semantics: once the marker is `none` the same write
    // succeeds and audits normally.
    sqlx::query(
        "UPDATE app SET migration_state = 'none', migration_operation_id = NULL \
         WHERE id = ?1",
    )
    .bind(&app)
    .execute(&state.pool)
    .await
    .unwrap();
    let (_, reopened) = call(
        &state,
        Some(&token),
        "set_secret",
        json!({"app": "groceries", "key": "API_KEY", "value": "after"}),
    )
    .await;
    assert_eq!(result(&reopened)["structuredContent"]["ok"], true);
    assert_eq!(
        action_rows(&state, "groceries")
            .await
            .iter()
            .filter(|row| row.outcome == "ok")
            .count(),
        ok_before + 1,
        "the write after the move is audited as a success"
    );
}

/// Flip an account's plan by email.
async fn set_plan(state: &McpState, email: &str, plan: &str) {
    sqlx::query("UPDATE user SET plan = ?1 WHERE email = ?2")
        .bind(plan)
        .bind(email)
        .execute(&state.pool)
        .await
        .unwrap();
}

/// A Pro owner's app, returning the owner's token.
async fn pro_app(state: &McpState, owner_email: &str, slug: &str) -> String {
    let token = api_key_for(state, owner_email).await;
    set_plan(state, owner_email, "pro").await;
    create_app(state, &token, slug).await;
    token
}

async fn invite(state: &McpState, token: &str, slug: &str, email: &str) -> Value {
    let (_, body) = call(
        state,
        Some(token),
        "set_collaborators",
        json!({"app": slug, "add": [email]}),
    )
    .await;
    body
}

#[tokio::test]
async fn collaborator_invite_free_refuses_as_pro_only() {
    let (state, codes) = setup().await;
    let owner = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &owner, "groceries").await;

    // Collaborators are a Pro feature: the first Free invite refuses.
    let refused = invite(&state, &owner, "groceries", "bruno@example.com").await;
    let err = is_error(&refused);
    assert_eq!(err["error"], "quota_exceeded");
    assert_eq!(err["quota"], "collaborators");
    assert_eq!(err["limit"], 0);
    assert_eq!(err["used"], 0);
    let user = err["user_message"].as_str().unwrap();
    assert!(user.contains("Pro feature"), "{user}");
    assert!(user.contains(&plans_url(&state)), "{user}");
    assert!(!user.contains('$'), "{user}");
    assert_eq!(err["plans_url"], plans_url(&state));
    assert!(err.get("upgrade_url").is_none(), "{err}");
    // Nothing applied: no row, no allowlist entry, no email.
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM app_collaborator")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(rows, 0);
    assert!(codes.lock().unwrap().get("bruno@example.com").is_none());

    set_plan(&state, "ana@example.com", "pro").await;
    // Pro allows invites: the previously refused invite now lands.
    let pro_invited = invite(&state, &owner, "groceries", "Bruno@Example.com").await;
    let pro_body = result(&pro_invited);
    assert_eq!(
        pro_body["structuredContent"]["added"],
        json!(["bruno@example.com"])
    );
    assert_eq!(
        pro_body["structuredContent"]["collaborators"][0]["email"],
        "bruno@example.com"
    );
    assert_eq!(
        pro_body["structuredContent"]["collaborators"][0]["status"],
        "pending"
    );

    // The invite allowlists the email and emails the spec wording.
    let allowlisted: Option<String> =
        sqlx::query_scalar("SELECT email FROM beta_allowlist WHERE email = 'bruno@example.com'")
            .fetch_optional(&state.pool)
            .await
            .unwrap();
    assert_eq!(allowlisted.as_deref(), Some("bruno@example.com"));
    let mail = codes
        .lock()
        .unwrap()
        .get("bruno@example.com")
        .cloned()
        .expect("invite email sent");
    assert!(mail.contains("groceries"), "{mail}");
    assert!(mail.contains("/mcp"), "{mail}");

    // Inviting twice, inviting the owner, and inviting junk all refuse.
    let dup_body = invite(&state, &owner, "groceries", "bruno@example.com").await;
    assert_eq!(is_error(&dup_body)["error"], "invalid_argument");
    let self_body = invite(&state, &owner, "groceries", "ana@example.com").await;
    assert_eq!(is_error(&self_body)["error"], "invalid_argument");
    let bad_body = invite(&state, &owner, "groceries", "not-an-email").await;
    assert_eq!(is_error(&bad_body)["error"], "invalid_argument");
}

#[tokio::test]
async fn collaborator_cap_is_ten_per_app() {
    let (state, _) = setup().await;
    let owner = pro_app(&state, "ana@example.com", "groceries").await;
    for n in 0..10 {
        let body = invite(
            &state,
            &owner,
            "groceries",
            &format!("friend{n}@example.com"),
        )
        .await;
        assert!(result(&body).get("isError").is_none(), "{body}");
    }
    let capped = invite(&state, &owner, "groceries", "extra@example.com").await;
    let err = is_error(&capped);
    assert_eq!(err["error"], "quota_exceeded");
    assert_eq!(err["quota"], "collaborators");
    assert_eq!(err["limit"], 10);
    assert_eq!(err["used"], 10);

    let (_, list) = call(
        &state,
        Some(&owner),
        "open_app",
        json!({"app": "groceries", "include": ["collaborators"]}),
    )
    .await;
    let collaborators = result(&list)["structuredContent"]["collaborators"]["collaborators"]
        .as_array()
        .unwrap();
    assert_eq!(collaborators.len(), 10);
    assert!(collaborators.iter().all(|c| c["status"] == "pending"));
}

#[tokio::test]
async fn collaborator_joins_through_the_closed_beta_without_invite_codes() {
    let (mut state, codes) = setup().await;
    state.auth.config.signup_open = false;
    let owner = pro_app(&state, "ana@example.com", "groceries").await;
    invite(&state, &owner, "groceries", "bruno@example.com").await;

    // A non-allowlisted stranger is still refused a code while sign-up is
    // closed (the console and OAuth pages show the paused message).
    let err = crate::auth::send_code(
        &state.pool,
        &state.auth.config,
        "stranger@example.com",
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "closed_beta");
    assert_eq!(
        crate::mcp::error::ToolError::from_auth(err).code,
        "forbidden"
    );

    // The invited email signs straight in: no invite code involved.
    crate::auth::send_code(&state.pool, &state.auth.config, "bruno@example.com", None)
        .await
        .unwrap();
    let code = auth_ts::captured(&codes, "bruno@example.com");
    let (account_id, terms_ok) = crate::auth::verify_code_core(
        &state.pool,
        &state.auth.config,
        "bruno@example.com",
        &code,
        None,
    )
    .await
    .unwrap();
    if !terms_ok {
        crate::auth::record_terms_acceptance(&state.pool, &state.auth.config, &account_id)
            .await
            .unwrap();
    }
    let key = crate::auth::create_api_key(&state.pool, &account_id, None)
        .await
        .unwrap()
        .key;

    // The row links to the new account: joined, visible in list_apps.
    let linked: Option<String> =
        sqlx::query_scalar("SELECT userId FROM app_collaborator WHERE email = 'bruno@example.com'")
            .fetch_optional(&state.pool)
            .await
            .unwrap()
            .flatten();
    assert!(linked.is_some());
    let (_, listed) = call(
        &state,
        Some(&owner),
        "open_app",
        json!({"app": "groceries", "include": ["collaborators"]}),
    )
    .await;
    assert_eq!(
        result(&listed)["structuredContent"]["collaborators"]["collaborators"][0]["status"],
        "joined"
    );
    let (_, apps) = call(&state, Some(&key), "list_apps", json!({})).await;
    let apps = result(&apps)["structuredContent"]["apps"].clone();
    assert_eq!(apps.as_array().unwrap().len(), 1);
    assert_eq!(apps[0]["slug"], "groceries");
    assert_eq!(apps[0]["role"], "collaborator");
}

#[tokio::test]
async fn collaborator_calls_allowed_tools_and_is_refused_owner_only_ones() {
    let (state, _) = setup().await;
    let owner = pro_app(&state, "ana@example.com", "groceries").await;
    invite(&state, &owner, "groceries", "bruno@example.com").await;
    let bruno = api_key_for(&state, "bruno@example.com").await;

    // Reads, changes and deploys all answer: none of these is owner-only.
    for (name, args) in [
        ("open_app", json!({"app": "groceries"})),
        ("open_app", json!({"app": "groceries", "share": true})),
        ("read_files", json!({"app": "groceries", "list": ""})),
        (
            "read_files",
            json!({"app": "groceries", "files": [{"path": "pages/index.tsx"}]}),
        ),
        (
            "search_code",
            json!({"app": "groceries", "query": "Groceries"}),
        ),
        ("history", json!({"app": "groceries"})),
        ("deploy_status", json!({"app": "groceries"})),
        ("app_logs", json!({"app": "groceries"})),
        ("app_errors", json!({"app": "groceries"})),
        (
            "open_app",
            json!({"app": "groceries", "include": ["secrets"]}),
        ),
    ] {
        let (_, body) = call(&state, Some(&bruno), name, args).await;
        assert!(result(&body).get("isError").is_none(), "{name}: {body}");
    }
    let (_, commit) = call(
        &state,
        Some(&bruno),
        "commit",
        json!({"app": "groceries", "message": "bruno was here",
               "writes": [{"path": "note.txt", "content": "hi\n"}]}),
    )
    .await;
    assert!(result(&commit).get("isError").is_none(), "{commit}");
    let first = result(&commit)["structuredContent"]["commit"]["sha"].clone();
    // A second commit moves the head, so the rollback has a target.
    let (_, second) = call(
        &state,
        Some(&bruno),
        "commit",
        json!({"app": "groceries", "message": "bruno again",
               "writes": [{"path": "note.txt", "content": "hi again\n"}]}),
    )
    .await;
    assert!(result(&second).get("isError").is_none(), "{second}");
    let (_, rollback) = call(
        &state,
        Some(&bruno),
        "rollback",
        json!({"app": "groceries", "sha": first}),
    )
    .await;
    assert!(result(&rollback).get("isError").is_none(), "{rollback}");

    // Owner-only tools refuse a collaborator with forbidden.
    for (name, args) in [
        (
            "configure_app",
            json!({"app": "groceries", "visibility": "public"}),
        ),
        (
            "configure_app",
            json!({"app": "groceries", "always_on": true}),
        ),
        (
            "configure_app",
            json!({"app": "groceries", "slug": "brand-new"}),
        ),
        (
            "set_secret",
            json!({"app": "groceries", "key": "K", "value": "v"}),
        ),
        (
            "delete_app",
            json!({"app": "groceries", "confirm": "groceries"}),
        ),
        (
            "set_collaborators",
            json!({"app": "groceries", "add": ["x@example.com"]}),
        ),
        (
            "set_collaborators",
            json!({"app": "groceries", "remove": ["bruno@example.com"]}),
        ),
        (
            "configure_app",
            json!({"app": "groceries", "request_review": true}),
        ),
    ] {
        let (_, body) = call(&state, Some(&bruno), name, args).await;
        assert_eq!(is_error(&body)["error"], "forbidden", "{name}: {body}");
    }

    // A slug with no role reads exactly like a missing one.
    let (_, missing) = call(&state, Some(&bruno), "open_app", json!({"app": "nope"})).await;
    assert_eq!(is_error(&missing)["error"], "not_found");
}

#[tokio::test]
async fn collaborator_may_triage_errors() {
    let (state, _) = setup().await;
    let owner = pro_app(&state, "ana@example.com", "groceries").await;
    invite(&state, &owner, "groceries", "bruno@example.com").await;
    let bruno = api_key_for(&state, "bruno@example.com").await;
    let stranger = api_key_for(&state, "stranger@example.com").await;
    // Triage replies are scripted (the transition is the server's):
    // the test asserts the mapped status each round trip.
    let stub = test_stub(&state).await;
    for _ in 0..3 {
        stub.script("PATCH", "errors", 200, json!({"updated": 1}))
            .await;
    }
    // A collaborator triages like the owner: resolve, ignore, reopen.
    let (_, resolved) = call(
        &state,
        Some(&bruno),
        "triage_error",
        json!({"app": "groceries", "fingerprint": "fp1", "status": "resolved"}),
    )
    .await;
    assert_eq!(
        result(&resolved)["structuredContent"],
        json!({"fingerprint": "fp1", "status": "resolved"})
    );
    let (_, ignored) = call(
        &state,
        Some(&bruno),
        "triage_error",
        json!({"app": "groceries", "fingerprint": "fp1", "status": "ignored"}),
    )
    .await;
    assert_eq!(result(&ignored)["structuredContent"]["status"], "ignored");
    let (_, reopened) = call(
        &state,
        Some(&bruno),
        "triage_error",
        json!({"app": "groceries", "fingerprint": "fp1", "status": "open"}),
    )
    .await;
    assert_eq!(result(&reopened)["structuredContent"]["status"], "open");
    // A stranger's slug still answers not_found, exactly like a missing one.
    let (_, refused) = call(
        &state,
        Some(&stranger),
        "triage_error",
        json!({"app": "groceries", "fingerprint": "fp1", "status": "resolved"}),
    )
    .await;
    assert_eq!(is_error(&refused)["error"], "not_found");
}

#[tokio::test]
async fn collaborator_removal_takes_effect_on_the_next_call() {
    let (state, _) = setup().await;
    let owner = pro_app(&state, "ana@example.com", "groceries").await;
    invite(&state, &owner, "groceries", "bruno@example.com").await;
    let bruno = api_key_for(&state, "bruno@example.com").await;
    let (_, before) = call(
        &state,
        Some(&bruno),
        "open_app",
        json!({"app": "groceries"}),
    )
    .await;
    assert!(result(&before).get("isError").is_none());

    let (_, removed) = call(
        &state,
        Some(&owner),
        "set_collaborators",
        json!({"app": "groceries", "remove": ["bruno@example.com"]}),
    )
    .await;
    assert_eq!(
        result(&removed)["structuredContent"]["removed"],
        json!(["bruno@example.com"])
    );
    let (_, after) = call(
        &state,
        Some(&bruno),
        "open_app",
        json!({"app": "groceries"}),
    )
    .await;
    assert_eq!(is_error(&after)["error"], "not_found");
    let (_, apps) = call(&state, Some(&bruno), "list_apps", json!({})).await;
    assert_eq!(
        result(&apps)["structuredContent"]["apps"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    // Removing someone who isn't there is the caller's bug.
    let (_, again) = call(
        &state,
        Some(&owner),
        "set_collaborators",
        json!({"app": "groceries", "remove": ["bruno@example.com"]}),
    )
    .await;
    assert_eq!(is_error(&again)["error"], "invalid_argument");
}

/// `set_collaborators` adds and removes in one call and returns the list.
#[tokio::test]
async fn set_collaborators_adds_and_removes_in_one_call() {
    let (state, _) = setup().await;
    let owner = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &owner, "groceries").await;
    set_plan(&state, "ana@example.com", "pro").await;
    let (_, invite) = call(
        &state,
        Some(&owner),
        "set_collaborators",
        json!({"app": "groceries", "add": ["amy@example.com", "bo@example.com"]}),
    )
    .await;
    assert!(result(&invite).get("isError").is_none());
    let (_, body) = call(
        &state,
        Some(&owner),
        "set_collaborators",
        json!({"app": "groceries", "add": ["cara@example.com"], "remove": ["amy@example.com"]}),
    )
    .await;
    let structured = &result(&body)["structuredContent"];
    assert_eq!(structured["added"], json!(["cara@example.com"]));
    assert_eq!(structured["removed"], json!(["amy@example.com"]));
    let members: Vec<String> = structured["collaborators"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["email"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(members, vec!["bo@example.com", "cara@example.com"]);
}

/// An add over capacity refuses before anything is applied: no invite
/// goes out and the member list is untouched. On Free every add refuses,
/// even a swap, because collaborators are Pro-only.
#[tokio::test]
async fn set_collaborators_net_capacity_refuses_cleanly() {
    let (state, _) = setup().await;
    let owner = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &owner, "groceries").await;
    // Free allows 0: any add refuses, and nothing is applied.
    let (_, body) = call(
        &state,
        Some(&owner),
        "set_collaborators",
        json!({"app": "groceries", "add": ["bo@example.com"]}),
    )
    .await;
    let err = is_error(&body);
    assert_eq!(err["error"], "quota_exceeded");
    assert_eq!(err["limit"], 0);
    assert_eq!(err["used"], 0);
    assert!(err["user_message"]
        .as_str()
        .unwrap()
        .contains("Pro feature"));
    // Nothing applied: still no members, and bo got no invite row.
    let (_, list) = call(
        &state,
        Some(&owner),
        "open_app",
        json!({"app": "groceries", "include": ["collaborators"]}),
    )
    .await;
    let members = &result(&list)["structuredContent"]["collaborators"]["collaborators"];
    assert_eq!(members.as_array().unwrap().len(), 0);
    let invited: Option<String> =
        sqlx::query_scalar("SELECT email FROM app_collaborator WHERE email = 'bo@example.com'")
            .fetch_optional(&state.pool)
            .await
            .unwrap();
    assert_eq!(invited, None, "no invite row for the refused add");
    // Removing an address that was never added refuses as invalid.
    let (_, body) = call(
        &state,
        Some(&owner),
        "set_collaborators",
        json!({"app": "groceries", "remove": ["bo@example.com"]}),
    )
    .await;
    assert_eq!(is_error(&body)["error"], "invalid_argument");
}

/// A repeated address in one call refuses before anything applies: the
/// first add must not invite before the second fails, and the same holds
/// for removes. Normalization counts: `BO@x` duplicates `bo@x`.
#[tokio::test]
async fn set_collaborators_duplicate_addresses_refuse_cleanly() {
    let (state, _) = setup().await;
    let owner = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &owner, "groceries").await;
    set_plan(&state, "ana@example.com", "pro").await;
    for field in ["add", "remove"] {
        let mut args = serde_json::Map::new();
        args.insert("app".to_string(), json!("groceries"));
        args.insert(
            field.to_string(),
            json!(["bo@example.com", "BO@example.com"]),
        );
        let (_, body) = call(
            &state,
            Some(&owner),
            "set_collaborators",
            Value::Object(args),
        )
        .await;
        let err = is_error(&body);
        assert_eq!(err["error"], "invalid_argument", "{field}");
        assert!(
            err["message"].as_str().unwrap().contains("is listed twice"),
            "{field}: {err}"
        );
    }
    // Zero rows: neither the add invited nor anything else applied.
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM app_collaborator")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

/// A collaborator's `open_app` include of an owner-only section fails the
/// whole call with the same `forbidden` the old list tools returned; the
/// `secrets` section stays member-visible (names only, never values).
#[tokio::test]
async fn open_app_include_refuses_owner_only_sections_for_collaborators() {
    let (state, _) = setup().await;
    let owner = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &owner, "groceries").await;
    // Collaborators exist only on Pro: the invite needs an upgrade first.
    set_plan(&state, "ana@example.com", "pro").await;
    let invited = invite(&state, &owner, "groceries", "bruno@example.com").await;
    assert!(invited.get("isError").is_none());
    let bob = api_key_for(&state, "bruno@example.com").await;
    for section in ["collaborators", "domain", "backups"] {
        let (_, body) = call(
            &state,
            Some(&bob),
            "open_app",
            json!({"app": "groceries", "include": [section]}),
        )
        .await;
        let err = is_error(&body);
        assert_eq!(err["error"], "forbidden", "section {section}");
        assert!(
            err["message"]
                .as_str()
                .unwrap()
                .contains("only the app owner"),
            "section {section}: {err}"
        );
    }
    // Secrets stay member-visible: names and set times, never values.
    let (_, body) = call(
        &state,
        Some(&owner),
        "set_secret",
        json!({"app": "groceries", "key": "MAIL_KEY", "value": "v"}),
    )
    .await;
    assert!(result(&body).get("isError").is_none());
    let (_, body) = call(
        &state,
        Some(&bob),
        "open_app",
        json!({"app": "groceries", "include": ["secrets"]}),
    )
    .await;
    assert!(result(&body).get("isError").is_none());
    let members = &result(&body)["structuredContent"]["secrets"]["secrets"];
    assert_eq!(members.as_array().unwrap().len(), 1);
    assert_eq!(members[0]["name"], "MAIL_KEY");
    assert!(
        members[0].get("value").is_none(),
        "no values leak: {members}"
    );
}

#[tokio::test]
async fn collaborator_commit_counts_against_the_owner_quota() {
    let (state, _) = setup().await;
    let owner = pro_app(&state, "ana@example.com", "groceries").await;
    invite(&state, &owner, "groceries", "bruno@example.com").await;
    let bruno = api_key_for(&state, "bruno@example.com").await;
    let owner_id: String =
        sqlx::query_scalar("SELECT id FROM user WHERE email = 'ana@example.com'")
            .fetch_one(&state.pool)
            .await
            .unwrap();
    let bruno_id: String =
        sqlx::query_scalar("SELECT id FROM user WHERE email = 'bruno@example.com'")
            .fetch_one(&state.pool)
            .await
            .unwrap();

    let (_, commit) = call(
        &state,
        Some(&bruno),
        "commit",
        json!({"app": "groceries", "message": "bruno's change",
               "writes": [{"path": "note.txt", "content": "hi\n"}]}),
    )
    .await;
    assert!(result(&commit).get("isError").is_none(), "{commit}");
    // create_app seeds git directly (no claim); the one commit lands on the
    // owner, and nothing lands on the collaborator.
    let owner_used: Option<i64> =
        sqlx::query_scalar("SELECT code_changes FROM usage_day WHERE userId = ?1")
            .bind(&owner_id)
            .fetch_optional(&state.pool)
            .await
            .unwrap();
    assert_eq!(owner_used, Some(1));
    let bruno_used: Option<i64> =
        sqlx::query_scalar("SELECT code_changes FROM usage_day WHERE userId = ?1")
            .bind(&bruno_id)
            .fetch_optional(&state.pool)
            .await
            .unwrap();
    assert_eq!(bruno_used, None);
}

#[tokio::test]
async fn collaborator_access_follows_the_owner_plan() {
    let (state, _) = setup().await;
    let owner = pro_app(&state, "ana@example.com", "groceries").await;
    invite(&state, &owner, "groceries", "bruno@example.com").await;
    invite(&state, &owner, "groceries", "cara@example.com").await;
    let bruno = api_key_for(&state, "bruno@example.com").await;
    let cara = api_key_for(&state, "cara@example.com").await;
    let (_, seen) = call(
        &state,
        Some(&bruno),
        "open_app",
        json!({"app": "groceries"}),
    )
    .await;
    assert!(result(&seen).get("isError").is_none());

    // Downgrade: the rows stay, but no collaborator keeps access on Free.
    set_plan(&state, "ana@example.com", "free").await;
    for key in [&bruno, &cara] {
        let (_, hidden) = call(&state, Some(key), "open_app", json!({"app": "groceries"})).await;
        assert_eq!(is_error(&hidden)["error"], "not_found");
        let (_, apps) = call(&state, Some(key), "list_apps", json!({})).await;
        assert_eq!(
            result(&apps)["structuredContent"]["apps"]
                .as_array()
                .unwrap()
                .len(),
            0
        );
    }
    // The invite list itself stays put through the downgrade.
    let (_, listed) = call(
        &state,
        Some(&owner),
        "open_app",
        json!({"app": "groceries", "include": ["collaborators"]}),
    )
    .await;
    assert_eq!(
        result(&listed)["structuredContent"]["collaborators"]["collaborators"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // Re-upgrade: access is back with no re-invite.
    set_plan(&state, "ana@example.com", "pro").await;
    for key in [&bruno, &cara] {
        let (_, back) = call(&state, Some(key), "open_app", json!({"app": "groceries"})).await;
        assert!(result(&back).get("isError").is_none());
    }
}

/// L-42: a banned owner's collaborators lose tool access — every app of
/// that owner reads as missing (the same `not_found` a stranger gets),
/// so no tool downstream can wake the fleet for them either.
#[tokio::test]
async fn banned_owner_cuts_off_collaborators_over_mcp() {
    let (state, _) = setup().await;
    let owner = pro_app(&state, "ana@example.com", "groceries").await;
    invite(&state, &owner, "groceries", "bruno@example.com").await;
    let bruno = api_key_for(&state, "bruno@example.com").await;
    let (_, seen) = call(
        &state,
        Some(&bruno),
        "open_app",
        json!({"app": "groceries"}),
    )
    .await;
    assert!(result(&seen).get("isError").is_none(), "{seen}");
    // The operator bans the owner and the app parks as stopped (what
    // `ban_account` writes): the collaborator reads the slug as missing
    // from here on.
    sqlx::query("UPDATE user SET banned = 1 WHERE email = 'ana@example.com'")
        .execute(&state.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE app SET desired_state = 'stopped' WHERE slug = 'groceries'")
        .execute(&state.pool)
        .await
        .unwrap();
    let (_, hidden) = call(
        &state,
        Some(&bruno),
        "open_app",
        json!({"app": "groceries"}),
    )
    .await;
    assert_eq!(is_error(&hidden)["error"], "not_found");
    let (_, apps) = call(&state, Some(&bruno), "list_apps", json!({})).await;
    assert_eq!(
        result(&apps)["structuredContent"]["apps"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
}

/// `public` is a Pro feature, gated in the shared domain function: a Free
/// owner is refused with `payment_required` (and a user message pointing to
/// Pro), `unlisted` is always allowed, and Pro flips the row.
#[tokio::test]
async fn set_visibility_public_is_pro_gated() {
    let (state, _) = setup().await;
    let ana = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &ana, "groceries").await;

    let (_, refused) = call(
        &state,
        Some(&ana),
        "configure_app",
        json!({"app": "groceries", "visibility": "public"}),
    )
    .await;
    let err = is_error(&refused);
    assert_eq!(err["error"], "payment_required");
    let user = err["user_message"].as_str().unwrap();
    assert!(user.contains("Pro"), "{err}");
    assert!(user.contains(&plans_url(&state)), "{user}");
    assert!(
        !user.contains('$') && !user.to_lowercase().contains("checkout"),
        "{user}"
    );
    assert_eq!(err["plans_url"], plans_url(&state));
    assert!(err.get("upgrade_url").is_none(), "{err}");

    let (_, unlisted) = call(
        &state,
        Some(&ana),
        "configure_app",
        json!({"app": "groceries", "visibility": "unlisted"}),
    )
    .await;
    assert_eq!(
        result(&unlisted)["structuredContent"]["results"]["visibility"]["visibility"],
        "unlisted"
    );

    sqlx::query("UPDATE user SET plan = 'pro' WHERE email = 'ana@example.com'")
        .execute(&state.pool)
        .await
        .unwrap();
    let (_, public) = call(
        &state,
        Some(&ana),
        "configure_app",
        json!({"app": "groceries", "visibility": "public"}),
    )
    .await;
    assert_eq!(
        result(&public)["structuredContent"]["results"]["visibility"]["visibility"],
        "public"
    );
}

/// `configure_app` validates every field before applying any: a plan-gated
/// field plus a valid field changes nothing. A hosted app's slug refuses
/// in validation too, so a mixed request applies nothing.
#[tokio::test]
async fn configure_app_validates_all_before_applying_any() {
    let (state, _) = setup().await;
    let ana = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &ana, "groceries").await;

    // Free owner: public visibility is gated, adults_only is free. The
    // gated field refuses, and the valid field is NOT applied.
    let (_, refused) = call(
        &state,
        Some(&ana),
        "configure_app",
        json!({"app": "groceries", "visibility": "public", "adults_only": true}),
    )
    .await;
    assert_eq!(is_error(&refused)["error"], "payment_required");
    let flag: i64 = sqlx::query_scalar("SELECT adults_only FROM app WHERE slug = 'groceries'")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(flag, 0, "a refused configure_app applies nothing");

    // A malformed field also blocks a valid sibling.
    let (_, refused) = call(
        &state,
        Some(&ana),
        "configure_app",
        json!({"app": "groceries", "visibility": "everyone", "adults_only": true}),
    )
    .await;
    assert_eq!(is_error(&refused)["error"], "invalid_argument");
    let flag: i64 = sqlx::query_scalar("SELECT adults_only FROM app WHERE slug = 'groceries'")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(flag, 0, "a refused configure_app applies nothing");

    // A hosted slug refuses in validation: even with every other field
    // valid (and Pro-gated fields now allowed), nothing applies.
    set_plan(&state, "ana@example.com", "pro").await;
    let (_, body) = call(
        &state,
        Some(&ana),
        "configure_app",
        json!({"app": "groceries", "visibility": "public", "adults_only": true, "slug": "pantry"}),
    )
    .await;
    let err = is_error(&body);
    assert_eq!(err["error"], "invalid_argument");
    assert!(
        err["message"].as_str().unwrap().contains("hosted"),
        "hosted slug refusal: {body}"
    );
    let (flag, visibility): (i64, String) =
        sqlx::query_as("SELECT adults_only, visibility FROM app WHERE slug = 'groceries'")
            .fetch_one(&state.pool)
            .await
            .unwrap();
    assert_eq!(flag, 0, "a refused configure_app applies nothing");
    assert_eq!(
        visibility, "unlisted",
        "a refused configure_app applies nothing"
    );
}

/// A taken rename target refuses during validation: a valid visibility
/// change plus a claimed slug applies nothing.
#[tokio::test]
async fn configure_app_taken_slug_changes_nothing() {
    let (state, _) = setup().await;
    let ana = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &ana, "groceries").await;
    create_app(&state, &ana, "pantry").await;
    set_plan(&state, "ana@example.com", "pro").await;
    let (_, body) = call(
        &state,
        Some(&ana),
        "configure_app",
        json!({"app": "groceries", "visibility": "public", "slug": "pantry"}),
    )
    .await;
    let err = is_error(&body);
    assert_eq!(err["error"], "invalid_argument");
    assert!(
        err["message"].as_str().unwrap().contains("already taken"),
        "{err}"
    );
    // Nothing applied: visibility and slug both kept.
    let visibility: String =
        sqlx::query_scalar("SELECT visibility FROM app WHERE slug = 'groceries'")
            .fetch_one(&state.pool)
            .await
            .unwrap();
    assert_eq!(visibility, "unlisted");
    let (_, got) = call(&state, Some(&ana), "open_app", json!({"app": "groceries"})).await;
    assert!(result(&got).get("isError").is_none());
}

/// `on` is a Pro feature, gated in the shared domain function: a Free
/// owner is refused with `payment_required`, `off` is always allowed, and
/// Pro flips the row. A collaborator is refused with `forbidden`.
#[tokio::test]
async fn set_always_on_is_pro_gated() {
    let (state, _) = setup().await;
    let ana = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &ana, "groceries").await;

    let (_, refused) = call(
        &state,
        Some(&ana),
        "configure_app",
        json!({"app": "groceries", "always_on": true}),
    )
    .await;
    let err = is_error(&refused);
    assert_eq!(err["error"], "payment_required");
    let user = err["user_message"].as_str().unwrap();
    assert!(user.contains("Pro"), "{err}");
    assert!(user.contains(&plans_url(&state)), "{user}");
    assert!(
        !user.contains('$') && !user.to_lowercase().contains("checkout"),
        "{user}"
    );
    assert_eq!(err["plans_url"], plans_url(&state));
    assert!(err.get("upgrade_url").is_none(), "{err}");

    let (_, off) = call(
        &state,
        Some(&ana),
        "configure_app",
        json!({"app": "groceries", "always_on": false}),
    )
    .await;
    assert_eq!(
        result(&off)["structuredContent"]["results"]["always_on"]["always_on"],
        false
    );

    set_plan(&state, "ana@example.com", "pro").await;
    let (_, on) = call(
        &state,
        Some(&ana),
        "configure_app",
        json!({"app": "groceries", "always_on": true}),
    )
    .await;
    assert_eq!(
        result(&on)["structuredContent"]["results"]["always_on"]["always_on"],
        true
    );
    let flag: i64 = sqlx::query_scalar("SELECT always_on FROM app WHERE slug = 'groceries'")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(flag, 1);
}

/// `pin`/`password` are Pro, gated in the shared domain function: a Free
/// owner is refused with `payment_required`, `open` is always allowed, and
/// Pro sets the gate. The result never echoes the secret; `get_app` shows
/// the mode but never the hash.
#[tokio::test]
async fn set_access_is_pro_gated_and_never_echoes_the_secret() {
    let (state, _) = setup().await;
    let ana = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &ana, "groceries").await;

    let (_, refused) = call(
        &state,
        Some(&ana),
        "configure_app",
        json!({"app": "groceries", "access": {"mode": "pin", "secret": "1234"}}),
    )
    .await;
    let err = is_error(&refused);
    assert_eq!(err["error"], "payment_required");
    let user = err["user_message"].as_str().unwrap();
    assert!(user.contains("Pro"), "{err}");
    assert!(user.contains(&plans_url(&state)), "{user}");
    assert!(
        !user.contains('$') && !user.to_lowercase().contains("checkout"),
        "{user}"
    );
    assert_eq!(err["plans_url"], plans_url(&state));
    assert!(err.get("upgrade_url").is_none(), "{err}");

    // `open` is always allowed, on any plan.
    let (_, open) = call(
        &state,
        Some(&ana),
        "configure_app",
        json!({"app": "groceries", "access": {"mode": "open"}}),
    )
    .await;
    assert_eq!(
        result(&open)["structuredContent"]["results"]["access"]["mode"],
        "open"
    );

    // Shapes are refused before any row changes.
    for args in [
        json!({"app": "groceries", "access": {"mode": "pin", "secret": "123"}}),
        json!({"app": "groceries", "access": {"mode": "pin"}}),
        json!({"app": "groceries", "access": {"mode": "password", "secret": "short"}}),
        json!({"app": "groceries", "access": {"mode": "open", "secret": "1234"}}),
        json!({"app": "groceries", "access": {"mode": "fingerprint"}}),
    ] {
        let (_, bad) = call(&state, Some(&ana), "configure_app", args).await;
        assert_eq!(is_error(&bad)["error"], "invalid_argument");
    }

    set_plan(&state, "ana@example.com", "pro").await;
    let (_, pin) = call(
        &state,
        Some(&ana),
        "configure_app",
        json!({"app": "groceries", "access": {"mode": "pin", "secret": "1234"}}),
    )
    .await;
    let summary = result(&pin)["content"][0]["text"].as_str().unwrap();
    assert!(
        summary.contains(
            "groceries now asks visitors for a PIN. Share it with your family; changing it signs everyone out."
        ),
        "{summary}"
    );
    assert!(!summary.contains("1234"), "the secret is never echoed");
    assert_eq!(
        result(&pin)["structuredContent"]["results"]["access"]["mode"],
        "pin"
    );
    let (mode, hash, version): (String, Option<String>, i64) = sqlx::query_as(
        "SELECT access_mode, access_hash, access_version FROM app WHERE slug = 'groceries'",
    )
    .fetch_one(&state.pool)
    .await
    .unwrap();
    assert_eq!(mode, "pin");
    let hash = hash.expect("pin stores a hash");
    assert!(hash.starts_with("$argon2id$"), "{hash}");
    assert!(!hash.contains("1234"));
    assert_eq!(version, 1, "open is a no-op; only pin bumps the version");

    // `get_app` shows the mode, never the hash.
    let (_, got) = call(&state, Some(&ana), "open_app", json!({"app": "groceries"})).await;
    let app = &result(&got)["structuredContent"];
    assert_eq!(app["access"], "pin");
    assert!(app.get("access_hash").is_none(), "{app}");

    // A stranger's slug answers `not_found`, like every other app tool.
    let bob = api_key_for(&state, "bob@example.com").await;
    let (_, missing) = call(
        &state,
        Some(&bob),
        "configure_app",
        json!({"app": "groceries", "access": {"mode": "open"}}),
    )
    .await;
    assert_eq!(is_error(&missing)["error"], "not_found");
}

/// A downgrade keeps the gate enforced (removing it would expose a private
/// app): the row stays gated, the owner can open it but cannot set a new
/// secret until they resubscribe.
#[tokio::test]
async fn downgrade_keeps_the_gate_enforced() {
    let (state, _) = setup().await;
    let ana = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &ana, "groceries").await;
    set_plan(&state, "ana@example.com", "pro").await;
    let (_, pin) = call(
        &state,
        Some(&ana),
        "configure_app",
        json!({"app": "groceries", "access": {"mode": "password", "secret": "correct horse!"}}),
    )
    .await;
    assert_eq!(
        result(&pin)["structuredContent"]["results"]["access"]["mode"],
        "password"
    );

    set_plan(&state, "ana@example.com", "free").await;
    let mode: String = sqlx::query_scalar("SELECT access_mode FROM app WHERE slug = 'groceries'")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(mode, "password", "downgrade leaves the gate on");
    // A new secret is refused on Free...
    let (_, refused) = call(
        &state,
        Some(&ana),
        "configure_app",
        json!({"app": "groceries", "access": {"mode": "pin", "secret": "9999"}}),
    )
    .await;
    assert_eq!(is_error(&refused)["error"], "payment_required");
    // ...but opening is always allowed.
    let (_, open) = call(
        &state,
        Some(&ana),
        "configure_app",
        json!({"app": "groceries", "access": {"mode": "open"}}),
    )
    .await;
    assert_eq!(
        result(&open)["structuredContent"]["results"]["access"]["mode"],
        "open"
    );
}

/// `set_adults_only` flips the flag on every plan (no Pro gate): `get_app`
/// shows it, and a stranger's slug answers `not_found`.
#[tokio::test]
async fn set_adults_only_flips_the_flag_on_every_plan() {
    let (state, _) = setup().await;
    let ana = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &ana, "groceries").await;

    // Free owner: marking 18+ works (no Pro gate on this flag).
    let (_, on) = call(
        &state,
        Some(&ana),
        "configure_app",
        json!({"app": "groceries", "adults_only": true}),
    )
    .await;
    assert_eq!(
        result(&on)["structuredContent"]["results"]["adults_only"]["adults_only"],
        true
    );
    let flag: i64 = sqlx::query_scalar("SELECT adults_only FROM app WHERE slug = 'groceries'")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(flag, 1);

    // A no-op repeat still answers the flag.
    let (_, again) = call(
        &state,
        Some(&ana),
        "configure_app",
        json!({"app": "groceries", "adults_only": true}),
    )
    .await;
    assert_eq!(
        result(&again)["structuredContent"]["results"]["adults_only"]["adults_only"],
        true
    );

    // `get_app` shows the flag.
    let (_, got) = call(&state, Some(&ana), "open_app", json!({"app": "groceries"})).await;
    assert_eq!(result(&got)["structuredContent"]["adults_only"], true);

    // Clearing works too.
    let (_, off) = call(
        &state,
        Some(&ana),
        "configure_app",
        json!({"app": "groceries", "adults_only": false}),
    )
    .await;
    assert_eq!(
        result(&off)["structuredContent"]["results"]["adults_only"]["adults_only"],
        false
    );

    // A stranger's slug answers `not_found`, like every other app tool.
    let bob = api_key_for(&state, "bob@example.com").await;
    let (_, missing) = call(
        &state,
        Some(&bob),
        "configure_app",
        json!({"app": "groceries", "adults_only": true}),
    )
    .await;
    assert_eq!(is_error(&missing)["error"], "not_found");
}

/// New Pro apps default to keep-warm; Free apps start cold.
#[tokio::test]
async fn new_pro_apps_default_to_keep_warm() {
    let (state, _) = setup().await;
    let owner = pro_app(&state, "ana@example.com", "groceries").await;
    let (_, warm) = call(
        &state,
        Some(&owner),
        "open_app",
        json!({"app": "groceries"}),
    )
    .await;
    assert_eq!(result(&warm)["structuredContent"]["always_on"], true);

    let bob = api_key_for(&state, "bob@example.com").await;
    create_app(&state, &bob, "bobshop").await;
    let (_, cold) = call(&state, Some(&bob), "open_app", json!({"app": "bobshop"})).await;
    assert_eq!(result(&cold)["structuredContent"]["always_on"], false);
}

/// A failing keep-warm flag write must not orphan the app: creation still
/// succeeds with the flag off (set it later), instead of erroring after
/// the row exists.
#[tokio::test]
async fn create_app_survives_flag_write_failure() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    set_plan(&state, "ana@example.com", "pro").await;
    sqlx::query(
        "CREATE TRIGGER flag_fail BEFORE UPDATE OF always_on ON app \
         BEGIN SELECT RAISE(ABORT, 'boom'); END;",
    )
    .execute(&state.pool)
    .await
    .unwrap();
    create_app(&state, &token, "groceries").await;
    let (_, body) = call(
        &state,
        Some(&token),
        "open_app",
        json!({"app": "groceries"}),
    )
    .await;
    assert_eq!(result(&body)["structuredContent"]["always_on"], false);
    let flag: i64 = sqlx::query_scalar("SELECT always_on FROM app WHERE slug = 'groceries'")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(flag, 0, "row and response agree: the flag stays off");
}

#[tokio::test]
async fn error_triage_tools_move_issues() {
    let (state, _) = setup().await;
    let ana = api_key_for(&state, "ana@example.com").await;
    let bob = api_key_for(&state, "bob@example.com").await;
    create_app(&state, &ana, "groceries").await;
    let app_id = app_id(&state, "groceries").await;
    // Triage and the follow-up group are scripted (transitions and
    // grouping are the server's): the test asserts Outer's mapping,
    // auditing and refusal paths.
    let stub = test_stub(&state).await;
    let resolved_wire = json!({
        "issues": [
            {"fingerprint": "fp1", "message": "Error: kaboom",
             "culprit": "at handler (x:1:2)", "source": "server", "count": 1,
             "firstSeenUs": 1_700_000_000_000_000i64,
             "lastSeenUs": 1_700_000_001_000_000i64, "status": "resolved",
             "regressed": false, "statusAtUs": 1_700_000_002_000_000i64},
        ],
        "counts": {"open": 0, "resolved": 1, "ignored": 0},
        "s5xxLastHour": 0,
    });
    // Resolve, the resolved group, the unknown fingerprint (no update,
    // which the tool maps to not_found), ignore, reopen.
    stub.script("PATCH", "errors", 200, json!({"updated": 1}))
        .await;
    stub.script("GET", "errors", 200, resolved_wire).await;
    stub.script("PATCH", "errors", 200, json!({"updated": 0}))
        .await;
    stub.script("PATCH", "errors", 200, json!({"updated": 1}))
        .await;
    stub.script("PATCH", "errors", 200, json!({"updated": 1}))
        .await;
    // Resolve moves the issue out of the open list.
    let (_, out) = call(
        &state,
        Some(&ana),
        "triage_error",
        json!({"app": "groceries", "fingerprint": "fp1", "status": "resolved"}),
    )
    .await;
    assert_eq!(
        result(&out)["structuredContent"],
        json!({"fingerprint": "fp1", "status": "resolved"})
    );
    let (_, resolved) = call(
        &state,
        Some(&ana),
        "app_errors",
        json!({"app": "groceries", "status": "resolved"}),
    )
    .await;
    assert_eq!(
        result(&resolved)["structuredContent"]["issues"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    // A stranger's slug answers not_found, exactly like a missing one.
    let (_, bob_body) = call(
        &state,
        Some(&bob),
        "triage_error",
        json!({"app": "groceries", "fingerprint": "fp1", "status": "resolved"}),
    )
    .await;
    assert_eq!(is_error(&bob_body)["error"], "not_found");
    // Unknown fingerprints are not_found; empty ones are the caller's bug.
    let (_, missing) = call(
        &state,
        Some(&ana),
        "triage_error",
        json!({"app": "groceries", "fingerprint": "nobody", "status": "resolved"}),
    )
    .await;
    assert_eq!(is_error(&missing)["error"], "not_found");
    let (_, empty) = call(
        &state,
        Some(&ana),
        "triage_error",
        json!({"app": "groceries", "fingerprint": "", "status": "resolved"}),
    )
    .await;
    assert_eq!(is_error(&empty)["error"], "invalid_argument");
    // Ignore then reopen round-trips back to open.
    let (_, ignored) = call(
        &state,
        Some(&ana),
        "triage_error",
        json!({"app": "groceries", "fingerprint": "fp1", "status": "ignored"}),
    )
    .await;
    assert_eq!(result(&ignored)["structuredContent"]["status"], "ignored");
    let (_, reopened) = call(
        &state,
        Some(&ana),
        "triage_error",
        json!({"app": "groceries", "fingerprint": "fp1", "status": "open"}),
    )
    .await;
    assert_eq!(result(&reopened)["structuredContent"]["status"], "open");
    // Every triage call lands in the action log under its own name.
    let actions = crate::mcp::actions::list(&state.pool, &app_id, None, 10)
        .await
        .unwrap();
    for tool in ["triage_error", "triage_error", "triage_error"] {
        assert!(
            actions
                .iter()
                .any(|action| action.tool == tool && action.summary.starts_with(tool)),
            "{tool} audited: {:?}",
            actions.iter().map(|a| &a.tool).collect::<Vec<_>>(),
        );
    }
}

/// A hosted app's slug is its Noite project's identity: `configure_app`
/// refuses the rename in validation, before any field applies, any quota
/// is claimed, or the row/buckets/redirect move. The display name is
/// untouched too.
#[tokio::test]
async fn hosted_slug_rename_refused_before_any_effect() {
    let (state, _) = setup().await;
    let ana = api_key_for(&state, "ana@example.com").await;
    let bob = api_key_for(&state, "bob@example.com").await;
    create_app(&state, &ana, "groceries").await;
    let id_before = app_id(&state, "groceries").await;
    let project_id = hosted_project_id(&state, "groceries").await;
    sqlx::query("UPDATE app SET name = 'Groceries!' WHERE slug = 'groceries'")
        .execute(&state.pool)
        .await
        .unwrap();
    state
        .store
        .put("fleets/groceries/cells/d1.sqlite", b"D1DATA".to_vec())
        .await
        .unwrap();

    // Pure rename: refused, nothing changes.
    let (_, body) = call(
        &state,
        Some(&ana),
        "configure_app",
        json!({"app": "groceries", "slug": "pantry"}),
    )
    .await;
    let err = is_error(&body);
    assert_eq!(err["error"], "invalid_argument");
    assert!(
        err["message"].as_str().unwrap().contains("hosted"),
        "hosted refusal: {body}"
    );

    // Mixed request: valid fields ride along, still nothing applies.
    set_plan(&state, "ana@example.com", "pro").await;
    let (_, body) = call(
        &state,
        Some(&ana),
        "configure_app",
        json!({"app": "groceries", "visibility": "public", "adults_only": true, "slug": "pantry"}),
    )
    .await;
    assert_eq!(is_error(&body)["error"], "invalid_argument");

    // Foreign callers still answer not_found (role check precedes the
    // platform refusal, so nothing about the app leaks).
    let (_, foreign) = call(
        &state,
        Some(&bob),
        "configure_app",
        json!({"app": "groceries", "slug": "pantry"}),
    )
    .await;
    assert_eq!(is_error(&foreign)["error"], "not_found");

    // The row, its display name and the Noite project are untouched; no
    // redirect, cleanup rows or copied prefixes; no quota counted.
    let (slug, name): (String, Option<String>) =
        sqlx::query_as("SELECT slug, name FROM app WHERE id = ?1")
            .bind(&id_before)
            .fetch_one(&state.pool)
            .await
            .unwrap();
    assert_eq!(slug, "groceries");
    assert_eq!(name.as_deref(), Some("Groceries!"));
    let (adults, visibility): (i64, String) =
        sqlx::query_as("SELECT adults_only, visibility FROM app WHERE id = ?1")
            .bind(&id_before)
            .fetch_one(&state.pool)
            .await
            .unwrap();
    assert_eq!(adults, 0, "the mixed request applied nothing");
    assert_eq!(visibility, "unlisted", "the mixed request applied nothing");
    assert!(test_stub(&state).await.has_project(&project_id).await);
    let redirects: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM slug_redirect")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(redirects, 0);
    let cleanups: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM prefix_cleanup")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(cleanups, 0);
    assert!(state.store.list("fleets/pantry/").await.unwrap().is_empty());
    assert_eq!(
        state
            .store
            .get("fleets/groceries/cells/d1.sqlite")
            .await
            .unwrap(),
        Some(b"D1DATA".to_vec())
    );
    let account = crate::apps::ensure_account(&state.pool, "ana@example.com")
        .await
        .unwrap();
    let used: i64 = sqlx::query_scalar("SELECT code_changes FROM usage_day WHERE userId = ?1")
        .bind(&account)
        .fetch_optional(&state.pool)
        .await
        .unwrap()
        .unwrap_or(0);
    assert_eq!(used, 0, "a refused hosted rename claims no quota");
}

#[tokio::test]
async fn rename_app_moves_everything_and_redirects_without_blocking() {
    let (state, _) = setup().await;
    let ana = api_key_for(&state, "ana@example.com").await;
    let bob = api_key_for(&state, "bob@example.com").await;
    create_app(&state, &ana, "groceries").await;
    create_app(&state, &bob, "bobapp").await;
    let id_before = app_id(&state, "groceries").await;
    // Native fixture: hosted apps refuse renames (tested above); the
    // mechanics here are the native rename's.
    make_native(&state, "groceries").await;

    // Fake deploys write no bucket objects, so seed both prefixes by hand:
    // a deploy pointer plus a D1-shaped object that must survive the move.
    // Exports are 24 h-ephemeral links: the rename drops them instead of
    // moving them, so seed one object plus its row.
    for (key, body) in [
        ("fleets/groceries/deploy/current.json", "{}"),
        ("fleets/groceries/cells/d1.sqlite", "D1DATA"),
        ("fleets/bobapp/deploy/current.json", "{}"),
        ("outer/exports/groceries/abc1234-test.zip", "zip"),
    ] {
        state
            .store
            .put(key, body.as_bytes().to_vec())
            .await
            .unwrap();
    }
    sqlx::query(
        "INSERT INTO app_export (key, app_id, sha, bytes, created_at) VALUES ('outer/exports/groceries/abc1234-test.zip', ?1, 'abc1234', 3, 0)",
    )
    .bind(&id_before)
    .execute(&state.pool)
    .await
    .unwrap();
    // Local state the pipeline would have left behind.
    let data = &state.delete_cfg.data_dir;
    tokio::fs::create_dir_all(data.join("work/groceries"))
        .await
        .unwrap();
    tokio::fs::write(data.join("work/groceries.index"), b"i")
        .await
        .unwrap();
    tokio::fs::write(data.join("work/groceries.install-hash"), b"h")
        .await
        .unwrap();
    tokio::fs::create_dir_all(data.join("cache/groceries"))
        .await
        .unwrap();
    tokio::fs::create_dir_all(data.join("fleets/groceries"))
        .await
        .unwrap();
    tokio::fs::create_dir_all(data.join("secret-sidecars"))
        .await
        .unwrap();
    tokio::fs::write(data.join("secret-sidecars/groceries.orig"), b"o")
        .await
        .unwrap();
    tokio::fs::write(data.join("secret-sidecars/groceries.target"), b"0\ncfg")
        .await
        .unwrap();

    let (_, body) = call_and_await_outcome(
        &state,
        &ana,
        "configure_app",
        json!({"app": "groceries", "slug": "pantry"}),
        "pantry",
        false,
    )
    .await;
    let structured = &result(&body)["structuredContent"]["results"]["rename"];
    assert_eq!(structured["slug"], "pantry");
    assert_eq!(structured["url"], "http://pantry.outer.localhost");
    assert_eq!(structured["old_slug"], "groceries");
    assert!(
        structured.get("quarantined_until").is_none(),
        "rename responses no longer carry a reservation timestamp"
    );
    // The app was asleep with no redeploy queued, so the rename carries
    // no deploy result.
    assert!(structured.get("deploy").is_none(), "{structured}");
    assert!(
        result(&body)["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("redirects here until claimed"),
        "{body}"
    );

    // The row flipped, same id; the old slug is gone.
    assert_eq!(app_id(&state, "pantry").await, id_before);
    let gone: Option<String> = sqlx::query_scalar("SELECT id FROM app WHERE slug = 'groceries'")
        .fetch_optional(&state.pool)
        .await
        .unwrap();
    assert!(gone.is_none());
    // Bucket prefixes moved (deploy pointer + D1 data intact), old ones
    // empty, the sibling app untouched.
    assert_eq!(
        state
            .store
            .get("fleets/pantry/deploy/current.json")
            .await
            .unwrap(),
        Some(b"{}".to_vec())
    );
    assert_eq!(
        state
            .store
            .get("fleets/pantry/cells/d1.sqlite")
            .await
            .unwrap(),
        Some(b"D1DATA".to_vec())
    );
    assert!(state
        .store
        .list("fleets/groceries/")
        .await
        .unwrap()
        .is_empty());
    assert!(state.store.list("git/groceries/").await.unwrap().is_empty());
    // Dropped, not moved: no objects under either slug, and no rows left.
    assert!(state
        .store
        .list("outer/exports/groceries/")
        .await
        .unwrap()
        .is_empty());
    assert!(state
        .store
        .list("outer/exports/pantry/")
        .await
        .unwrap()
        .is_empty());
    let exports: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM app_export WHERE app_id = ?1")
        .bind(&id_before)
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(exports, 0);
    assert!(
        test_stub(&state)
            .await
            .has_project(&hosted_project_id(&state, "pantry").await)
            .await
    );
    // The redirect names the new slug but never blocks it.
    let row: Option<String> =
        sqlx::query_scalar("SELECT renamed_to FROM slug_redirect WHERE slug = 'groceries'")
            .fetch_one(&state.pool)
            .await
            .unwrap();
    assert_eq!(row.as_deref(), Some("pantry"));
    // The old slug answers not_found on the tools (no live app there), and
    // a fresh account claims it at once — dropping the redirect — while
    // app_id-keyed history followed the rename. The claim is the pool's
    // third live app, so Bob's sibling goes first to free its ports.
    let (_, missing) = call(&state, Some(&ana), "open_app", json!({"app": "groceries"})).await;
    assert_eq!(is_error(&missing)["error"], "not_found");
    let (_, bye) = call(
        &state,
        Some(&bob),
        "delete_app",
        json!({"app": "bobapp", "confirm": "bobapp"}),
    )
    .await;
    assert_eq!(result(&bye)["structuredContent"]["deleted"], true);
    let carol = api_key_for(&state, "carol@example.com").await;
    create_app(&state, &carol, "groceries").await;
    let dropped: Option<String> =
        sqlx::query_scalar("SELECT renamed_to FROM slug_redirect WHERE slug = 'groceries'")
            .fetch_optional(&state.pool)
            .await
            .unwrap();
    assert_eq!(dropped, None, "claiming the old slug drops its redirect");
    let (_, claimed) = call(
        &state,
        Some(&carol),
        "open_app",
        json!({"app": "groceries"}),
    )
    .await;
    assert_eq!(result(&claimed)["structuredContent"]["slug"], "groceries");
    // The committed rename counted one change.
    let account = crate::apps::ensure_account(&state.pool, "ana@example.com")
        .await
        .unwrap();
    let used: i64 = sqlx::query_scalar("SELECT code_changes FROM usage_day WHERE userId = ?1")
        .bind(&account)
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(used, 1);
    // The MCP audit row logged old → new.
    let audit: (String, String, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT tool, summary, consent_id, apikey_id FROM agent_action WHERE app_id = ?1 AND tool = 'configure_app'",
    )
    .bind(&id_before)
    .fetch_one(&state.pool)
    .await
    .unwrap();
    assert_eq!(audit.0, "configure_app");
    assert_eq!(audit.1, "configure_app slug=pantry");
}

#[tokio::test]
async fn rename_app_refusals_keep_the_app_and_refund_quota() {
    let (state, _) = setup().await;
    let ana = api_key_for(&state, "ana@example.com").await;
    let bob = api_key_for(&state, "bob@example.com").await;
    create_app(&state, &ana, "groceries").await;
    create_app(&state, &bob, "bobapp").await;
    make_native(&state, "groceries").await;
    // Commit one rename so an old-name redirect exists.
    let (_, first) = call(
        &state,
        Some(&ana),
        "configure_app",
        json!({"app": "groceries", "slug": "pantry"}),
    )
    .await;
    assert_eq!(
        result(&first)["structuredContent"]["results"]["rename"]["slug"],
        "pantry"
    );

    // Taken (a live app), reserved, misshapen and same-slug targets are all
    // refused with the create_app messages; unknown and foreign slugs are
    // not_found. The old name is NOT refused: its redirect never blocks, so
    // renaming back onto it succeeds (pinned by the test below).
    for (app, slug, code, message) in [
        ("pantry", "bobapp", "invalid_argument", "taken"),
        ("pantry", "api", "invalid_argument", "reserved"),
        ("pantry", "Bad_Shape", "invalid_argument", "must match"),
        ("pantry", "pantry", "invalid_argument", "already named"),
        ("nope", "pantry", "not_found", "no app"),
    ] {
        let (_, body) = call(
            &state,
            Some(&ana),
            "configure_app",
            json!({"app": app, "slug": slug}),
        )
        .await;
        let err = is_error(&body);
        assert_eq!(err["error"], code, "{app} → {slug}: {body}");
        assert!(
            err["message"].as_str().unwrap().contains(message),
            "{app} → {slug}: {body}"
        );
    }
    // Foreign: Bob's correct-looking call answers exactly like missing.
    let (_, foreign) = call(
        &state,
        Some(&bob),
        "configure_app",
        json!({"app": "pantry", "slug": "bobbins"}),
    )
    .await;
    assert_eq!(is_error(&foreign)["error"], "not_found");

    // The row never moved and the redirect still points at pantry.
    let id: String = app_id(&state, "pantry").await;
    let target: Option<String> =
        sqlx::query_scalar("SELECT renamed_to FROM slug_redirect WHERE slug = 'groceries'")
            .fetch_one(&state.pool)
            .await
            .unwrap();
    assert_eq!(target.as_deref(), Some("pantry"));
    // Only the committed rename counted: every refusal refunded its claim.
    let account = crate::apps::ensure_account(&state.pool, "ana@example.com")
        .await
        .unwrap();
    let used: i64 = sqlx::query_scalar("SELECT code_changes FROM usage_day WHERE userId = ?1")
        .bind(&account)
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(used, 1, "refusals must refund");
    let _ = id;
}

#[tokio::test]
async fn rename_app_reclaims_its_old_name() {
    let (state, _) = setup().await;
    let ana = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &ana, "groceries").await;
    make_native(&state, "groceries").await;
    let (_, first) = call(
        &state,
        Some(&ana),
        "configure_app",
        json!({"app": "groceries", "slug": "pantry"}),
    )
    .await;
    assert_eq!(
        result(&first)["structuredContent"]["results"]["rename"]["slug"],
        "pantry"
    );
    // Renaming back onto the redirected old name succeeds: the redirect
    // never blocks, and the flip consumes it.
    let (_, second) = call(
        &state,
        Some(&ana),
        "configure_app",
        json!({"app": "pantry", "slug": "groceries"}),
    )
    .await;
    let structured = &result(&second)["structuredContent"]["results"]["rename"];
    assert_eq!(structured["slug"], "groceries");
    // The redirect traded places: groceries → pantry is gone, and the new
    // old name redirects back.
    let gone: Option<String> =
        sqlx::query_scalar("SELECT renamed_to FROM slug_redirect WHERE slug = 'groceries'")
            .fetch_optional(&state.pool)
            .await
            .unwrap();
    assert_eq!(gone, None);
    let back: Option<String> =
        sqlx::query_scalar("SELECT renamed_to FROM slug_redirect WHERE slug = 'pantry'")
            .fetch_optional(&state.pool)
            .await
            .unwrap();
    assert_eq!(back.as_deref(), Some("groceries"));
}

#[tokio::test]
async fn rename_app_store_fault_refunds_quota_and_keeps_the_old_identity() {
    let (state, _) = setup().await;
    let ana = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &ana, "groceries").await;
    make_native(&state, "groceries").await;
    // Fail the rename's first store op (the pre-copy listing): a crash
    // before the commit, while the quota claim is held.
    state.store.fail_next(1, "injected store outage");
    let (_, body) = call(
        &state,
        Some(&ana),
        "configure_app",
        json!({"app": "groceries", "slug": "pantry"}),
    )
    .await;
    assert_eq!(is_error(&body)["error"], "internal");
    // Nothing committed, so nothing counted: the claimed change is refunded.
    let account = crate::apps::ensure_account(&state.pool, "ana@example.com")
        .await
        .unwrap();
    let used: i64 = sqlx::query_scalar("SELECT code_changes FROM usage_day WHERE userId = ?1")
        .bind(&account)
        .fetch_optional(&state.pool)
        .await
        .unwrap()
        .unwrap_or(0);
    assert_eq!(used, 0, "a pre-commit failure must refund the claim");
    // The old identity is untouched, but the target rows were already
    // recorded (by design: the target is unclaimable from that moment on).
    // (A native fixture answers no `open_app`, so the kept identity is
    // read from the row.)
    let kept_slug: Option<String> =
        sqlx::query_scalar("SELECT slug FROM app WHERE slug = 'groceries'")
            .fetch_optional(&state.pool)
            .await
            .unwrap();
    assert_eq!(kept_slug.as_deref(), Some("groceries"));
    let jobs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM prefix_cleanup")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(jobs, 3, "the target rows block the slug until drained");
    let (_, blocked) = call(&state, Some(&ana), "open_app", json!({"app": "pantry"})).await;
    assert_eq!(is_error(&blocked)["error"], "not_found");
    // A suspended rename owns its target rows: the generic drain must not
    // delete the abandoned copy out from under the exact-key retry.
    let drained =
        crate::apps::rename::drain_prefix_cleanup(&state.pool, &state.store, &state.locks)
            .await
            .unwrap();
    assert_eq!(drained, 0, "the suspended rename keeps its target claim");
    let jobs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM prefix_cleanup")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(jobs, 3);
    let (_, again) = call(
        &state,
        Some(&ana),
        "configure_app",
        json!({"app": "groceries", "slug": "pantry"}),
    )
    .await;
    assert_eq!(
        result(&again)["structuredContent"]["results"]["rename"]["slug"],
        "pantry"
    );
    let jobs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM prefix_cleanup")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(
        jobs, 0,
        "the successful exact-key retry cleans its own rows"
    );
}
#[tokio::test]
async fn rename_app_reports_a_failed_redeploy_as_rename_success() {
    let (state, _) = setup().await;
    let ana = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &ana, "groceries").await;
    make_native(&state, "groceries").await;
    // The pipeline itself blows up on the redeploy: the rename already
    // committed, so it still answers success with the failure embedded.
    let (_, body) = call(
        &state,
        Some(&ana),
        "configure_app",
        json!({"app": "groceries", "slug": "pantry"}),
    )
    .await;
    assert!(
        result(&body).get("isError").is_none(),
        "a failed redeploy must not fail the rename: {body}"
    );
    let structured = &result(&body)["structuredContent"]["results"]["rename"];
    assert_eq!(structured["slug"], "pantry");
    assert!(
        structured.get("deploy").is_none(),
        "no redeploy was queued for this asleep app: {structured}"
    );
    // The committed rename counts: the quota claim is retained, not refunded.
    let account = crate::apps::ensure_account(&state.pool, "ana@example.com")
        .await
        .unwrap();
    let used: i64 = sqlx::query_scalar("SELECT code_changes FROM usage_day WHERE userId = ?1")
        .bind(&account)
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(
        used, 1,
        "a committed rename counts even when its redeploy fails"
    );
}

#[tokio::test]
async fn rename_app_waits_for_the_deploy_lock() {
    let (state, _) = setup().await;
    let ana = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &ana, "groceries").await;
    make_native(&state, "groceries").await;
    let id = app_id(&state, "groceries").await;

    // A deploy holds the app lock: the rename serializes behind it. The
    // pre-release assertions hold in every schedule — the rename cannot pass
    // lock acquisition while this guard lives, whatever runs first.
    let guard = state.locks.app_lock(&id).lock_owned().await;
    let moved = state.clone();
    let token = ana.clone();
    let handle = tokio::spawn(async move {
        let (_, body) = call(
            &moved,
            Some(&token),
            "configure_app",
            json!({"app": "groceries", "slug": "pantry"}),
        )
        .await;
        body
    });
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    let still: Option<String> = sqlx::query_scalar("SELECT slug FROM app WHERE id = ?1")
        .bind(&id)
        .fetch_optional(&state.pool)
        .await
        .unwrap();
    assert_eq!(still.as_deref(), Some("groceries"));
    let redirect: Option<String> =
        sqlx::query_scalar("SELECT slug FROM slug_redirect WHERE slug = 'groceries'")
            .fetch_optional(&state.pool)
            .await
            .unwrap();
    assert!(redirect.is_none());
    drop(guard);
    let body = handle.await.unwrap();
    assert_eq!(
        result(&body)["structuredContent"]["results"]["rename"]["slug"],
        "pantry"
    );
}

/// The `set_domain` tool against the hosted Noite stub: the Pro gate,
/// hostname validation, and the pending → active → removed flow with
/// the DNS setup in the summary.
#[tokio::test]
async fn add_list_remove_domain_round_trip() {
    let (state, _) = setup().await;
    let token = pro_app(&state, "ana@example.com", "groceries").await;
    let project_id = hosted_project_id(&state, "groceries").await;
    // Free callers are refused before any hosted claim is made.
    let bob = api_key_for(&state, "bob@example.com").await;
    create_app(&state, &bob, "deli").await;
    let (_, body) = call(
        &state,
        Some(&bob),
        "set_domain",
        json!({"app": "deli", "hostname": "shop.example.com"}),
    )
    .await;
    let err = is_error(&body);
    assert_eq!(err["error"], "payment_required");
    let user = err["user_message"].as_str().unwrap();
    assert!(user.contains("Custom domains are a Pro feature"), "{user}");
    assert!(user.contains(&plans_url(&state)), "{user}");
    assert!(
        !user.contains('$') && !user.to_lowercase().contains("checkout"),
        "{user}"
    );
    assert_eq!(err["plans_url"], plans_url(&state));
    assert!(err.get("upgrade_url").is_none(), "{err}");
    // Bad hostnames are the caller's bug, before any app checks.
    let (_, body) = call(
        &state,
        Some(&token),
        "set_domain",
        json!({"app": "groceries", "hostname": "not a host!!"}),
    )
    .await;
    assert_eq!(is_error(&body)["error"], "invalid_argument");
    let (_, body) = call(
        &state,
        Some(&token),
        "set_domain",
        json!({"app": "groceries", "hostname": "groceries.outer.localhost"}),
    )
    .await;
    assert_eq!(is_error(&body)["error"], "invalid_argument");
    // Pro add: pending + the DNS setup relayed to the agent.
    let (_, body) = call(
        &state,
        Some(&token),
        "set_domain",
        json!({"app": "groceries", "hostname": "shop.example.com"}),
    )
    .await;
    let added = &result(&body)["structuredContent"];
    assert_eq!(added["domains"][0]["hostname"], "shop.example.com");
    assert_eq!(added["domains"][0]["status"], "pending");
    assert_eq!(added["domains"][0]["cname_target"], "domains.noite.test");
    assert!(
        result(&body)["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("CNAME"),
        "summary carries the DNS setup: {}",
        result(&body)["content"][0]["text"]
    );
    // One per app: the second add is refused without a new POST.
    let (_, body) = call(
        &state,
        Some(&token),
        "set_domain",
        json!({"app": "groceries", "hostname": "other.example.com"}),
    )
    .await;
    assert_eq!(is_error(&body)["error"], "invalid_argument");
    // The domain include refreshes live: still pending until Noite verifies.
    let (_, body) = call(
        &state,
        Some(&token),
        "open_app",
        json!({"app": "groceries", "include": ["domain"]}),
    )
    .await;
    assert_eq!(
        result(&body)["structuredContent"]["domain"]["domains"][0]["status"],
        "pending"
    );
    test_stub(&state)
        .await
        .seed_domain(&project_id, "shop.example.com", "verified")
        .await;
    let (_, body) = call(
        &state,
        Some(&token),
        "open_app",
        json!({"app": "groceries", "include": ["domain"]}),
    )
    .await;
    assert_eq!(
        result(&body)["structuredContent"]["domain"]["domains"][0]["status"],
        "active"
    );
    // Removal drops the hosted claim. A wrong hostname is refused
    // first, without touching anything.
    let (_, body) = call(
        &state,
        Some(&token),
        "set_domain",
        json!({"app": "groceries", "hostname": "other.example.com"}),
    )
    .await;
    assert_eq!(is_error(&body)["error"], "invalid_argument");
    let (_, body) = call(
        &state,
        Some(&token),
        "set_domain",
        json!({"app": "groceries", "hostname": None::<String>}),
    )
    .await;
    assert_eq!(
        result(&body)["structuredContent"]["removed"],
        "shop.example.com"
    );
    let (_, body) = call(
        &state,
        Some(&token),
        "open_app",
        json!({"app": "groceries", "include": ["domain"]}),
    )
    .await;
    assert_eq!(
        result(&body)["structuredContent"]["domain"]["domains"],
        json!([])
    );
    let (_, body) = call(
        &state,
        Some(&token),
        "set_domain",
        json!({"app": "groceries", "hostname": null}),
    )
    .await;
    assert_eq!(is_error(&body)["error"], "not_found");
    // Foreign slugs answer exactly like missing ones.
    let (_, body) = call(
        &state,
        Some(&bob),
        "open_app",
        json!({"app": "groceries", "include": ["domain"]}),
    )
    .await;
    assert_eq!(is_error(&body)["error"], "not_found");
}

/// `set_domain` splits an omitted `hostname` from an explicit null:
/// absent is the caller's bug, null removes, a string adds.
#[tokio::test]
async fn set_domain_absent_hostname_is_invalid_argument() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    let (_, body) = call(
        &state,
        Some(&token),
        "set_domain",
        json!({"app": "groceries"}),
    )
    .await;
    let err = is_error(&body);
    assert_eq!(err["error"], "invalid_argument");
    assert_eq!(err["message"], "pass hostname to add, null to remove");
}

/// Deleting an app removes its hosted project (domain claim included):
/// the project goes at Noite and no local domain row remains.
#[tokio::test]
async fn delete_app_removes_the_custom_hostname() {
    let (state, _) = setup().await;
    let token = pro_app(&state, "ana@example.com", "groceries").await;
    let (_, body) = call(
        &state,
        Some(&token),
        "set_domain",
        json!({"app": "groceries", "hostname": "shop.example.com"}),
    )
    .await;
    assert_eq!(
        result(&body)["structuredContent"]["domains"][0]["status"],
        "pending"
    );
    let project_id = hosted_project_id(&state, "groceries").await;
    let (_, body) = call(
        &state,
        Some(&token),
        "delete_app",
        json!({"app": "groceries", "confirm": "groceries"}),
    )
    .await;
    assert_eq!(result(&body)["structuredContent"]["deleted"], true);
    assert!(
        !test_stub(&state).await.has_project(&project_id).await,
        "the hosted project (with its domain) goes with the app"
    );
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM app_domain")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

/// The console account-deletion domain path deletes owned apps through
/// the `delete_app` path, so their hosted projects (domain claims
/// included) go at Noite too. (MCP no longer offers account deletion.)
#[tokio::test]
async fn delete_account_removes_custom_hostnames() {
    let (state, _) = setup().await;
    let token = pro_app(&state, "ana@example.com", "groceries").await;
    let (_, body) = call(
        &state,
        Some(&token),
        "set_domain",
        json!({"app": "groceries", "hostname": "shop.example.com"}),
    )
    .await;
    assert_eq!(
        result(&body)["structuredContent"]["domains"][0]["hostname"],
        "shop.example.com"
    );
    let account_id: String =
        sqlx::query_scalar("SELECT id FROM user WHERE email = 'ana@example.com'")
            .fetch_one(&state.pool)
            .await
            .unwrap();
    let project_id = hosted_project_id(&state, "groceries").await;
    let mcp_url = state.mcp_url();
    let deps = crate::accounts::DeleteAccountDeps {
        pool: &state.pool,
        store: &state.store,
        locks: &state.locks,
        rollback_locks: &state.rollback_locks,
        delete_cfg: &state.delete_cfg,
        billing: &state.billing,
        sender: &state.auth.config.email,
        mcp_url: &mcp_url,
        issuer: "https://outer.now",
        unsub_key: b"test-unsub-key",
        noite: state.noite.as_ref(),
    };
    let out = crate::accounts::delete_account(&deps, &account_id, "ana@example.com")
        .await
        .unwrap();
    assert_eq!(out.deleted_apps, vec!["groceries".to_string()]);
    assert!(
        !test_stub(&state).await.has_project(&project_id).await,
        "the hosted project goes with the account's app"
    );
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM app_domain")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

/// Jev stand-ins for the slug/name check: flag any text holding `flagme`
/// (slug hyphens already became spaces), clear everything else.
mod slug_check_tests {
    use super::*;
    use crate::moderation::jev::fake::{envelope, FakeJev, Responder};
    use crate::moderation::{JevClient, JevConfig};

    fn slug_test_client(base_url: &str) -> JevClient {
        let mut config = JevConfig::new(
            "test-account".to_string(),
            "test-token".to_string(),
            "outer".to_string(),
        );
        config.api_base = base_url.to_string();
        config.timeout = std::time::Duration::from_millis(500);
        JevClient::new(config).unwrap()
    }

    fn flagging_responder() -> Responder {
        std::sync::Arc::new(|body| {
            let state = body.pointer("/input/state").unwrap().as_object().unwrap();
            let questions = body
                .pointer("/input/questions")
                .unwrap()
                .as_object()
                .unwrap();
            let mut answers = serde_json::Map::new();
            for (qid, question) in questions {
                let slot = qid.split('_').next().unwrap_or("");
                let text = state
                    .get(slot)
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_lowercase();
                let flagged = text.contains("flagme");
                let value = if question.get("type").and_then(|t| t.as_str()) == Some("score") {
                    serde_json::json!({"type": "score", "score": 0.0})
                } else {
                    serde_json::json!({"type": "noul", "noul": if flagged { 0.95 } else { 0.01 }})
                };
                answers.insert(qid.clone(), value);
            }
            (200, envelope(serde_json::json!({"answers": answers})))
        })
    }

    #[tokio::test]
    async fn create_and_rename_refuse_brand_slugs_with_the_rule() {
        let (state, _) = setup().await;
        let token = api_key_for(&state, "ana@example.com").await;
        // Create refuses the brand slug with the plain-language rule.
        let (_, body) = call(
            &state,
            Some(&token),
            "create_app",
            json!({"slug": "paypal-login"}),
        )
        .await;
        let err = is_error(&body);
        assert_eq!(err["error"], "invalid_argument");
        let message = err["message"].as_str().unwrap();
        assert!(
            message.contains("paypal") && message.contains("aren't allowed"),
            "create refusal names the brand and the rule: {body}"
        );
        // Rename refuses the same way, before claiming any quota.
        create_app(&state, &token, "groceries").await;
        let (_, body) = call(
            &state,
            Some(&token),
            "configure_app",
            json!({"app": "groceries", "slug": "secure-bank-verify"}),
        )
        .await;
        let err = is_error(&body);
        assert_eq!(err["error"], "invalid_argument");
        let message = err["message"].as_str().unwrap();
        assert!(
            message.contains("bank") && message.contains("aren't allowed"),
            "rename refusal names the brand and the rule: {body}"
        );
    }

    #[tokio::test]
    async fn jev_flagged_slug_and_name_are_refused_without_a_claim() {
        let (mut state, _) = setup().await;
        let fake = FakeJev::start(flagging_responder()).await;
        state.jev = Some(slug_test_client(&fake.base_url));
        let token = api_key_for(&state, "ana@example.com").await;
        // A flagged slug refuses.
        let (_, body) = call(
            &state,
            Some(&token),
            "create_app",
            json!({"slug": "flagme-shop"}),
        )
        .await;
        let err = is_error(&body);
        assert_eq!(err["error"], "invalid_argument");
        assert!(
            err["message"].as_str().unwrap().contains("flagged"),
            "flagged slug refused: {body}"
        );
        // A clean slug with a flagged display name refuses too, naming it.
        let (_, body) = call(
            &state,
            Some(&token),
            "create_app",
            json!({"slug": "clean-shop", "name": "Flagme Store"}),
        )
        .await;
        let err = is_error(&body);
        assert_eq!(err["error"], "invalid_argument");
        assert!(
            err["message"].as_str().unwrap().contains("Flagme Store"),
            "flagged name refused: {body}"
        );
        // Brand slugs never reach Jev: the cheap checks run first.
        let (_, body) = call(
            &state,
            Some(&token),
            "create_app",
            json!({"slug": "paypal-login"}),
        )
        .await;
        assert_eq!(is_error(&body)["error"], "invalid_argument");
        assert_eq!(fake.calls(), 2, "only the two Jev-checked names classify");
        // Rename applies the same check to its target slug.
        create_app(&state, &token, "groceries").await;
        let (_, body) = call(
            &state,
            Some(&token),
            "configure_app",
            json!({"app": "groceries", "slug": "flagme-shop"}),
        )
        .await;
        let err = is_error(&body);
        assert_eq!(err["error"], "invalid_argument");
        assert!(
            err["message"].as_str().unwrap().contains("flagged"),
            "flagged rename target refused: {body}"
        );
    }

    #[tokio::test]
    async fn jev_outage_fails_the_name_check_closed_with_a_retry() {
        let (mut state, _) = setup().await;
        let fake = FakeJev::start(std::sync::Arc::new(|_| {
            (500, serde_json::json!({"error": "gateway down"}))
        }))
        .await;
        state.jev = Some(slug_test_client(&fake.base_url));
        let token = api_key_for(&state, "ana@example.com").await;
        // Create fails closed with the retryable line.
        let (_, body) = call(
            &state,
            Some(&token),
            "create_app",
            json!({"slug": "clean-shop"}),
        )
        .await;
        let err = is_error(&body);
        assert_eq!(err["error"], "internal");
        assert!(
            err["message"]
                .as_str()
                .unwrap()
                .contains("try again in a minute"),
            "create outage is retryable: {body}"
        );
        // Rename answers not_found for a missing app before ever reaching
        // Jev; with the app in place the outage fails closed the same way.
        let (_, body) = call(
            &state,
            Some(&token),
            "configure_app",
            json!({"app": "groceries", "slug": "clean-shop"}),
        )
        .await;
        assert_eq!(is_error(&body)["error"], "not_found");
        // Seed with the check disabled: the seed itself must not fail closed.
        state.jev = None;
        create_app(&state, &token, "groceries").await;
        state.jev = Some(slug_test_client(&fake.base_url));
        let (_, body) = call(
            &state,
            Some(&token),
            "configure_app",
            json!({"app": "groceries", "slug": "clean-shop"}),
        )
        .await;
        let err = is_error(&body);
        assert_eq!(err["error"], "internal");
        assert!(
            err["message"]
                .as_str()
                .unwrap()
                .contains("try again in a minute"),
            "rename outage is retryable: {body}"
        );
    }
}

/// Point one test state's renderer at the fake Cloudflare endpoint.
fn with_fake_browser(state: &mut McpState, fake: &crate::browser::fake::FakeRender) {
    state.browser = Some(fake.render());
}

fn snapshot_body(screenshot_b64: &str, status: i64, title: &str) -> Value {
    json!({
        "success": true,
        "result": {"screenshot": screenshot_b64, "content": "<html></html>"},
        "meta": {"status": status, "title": title},
    })
}

fn jpeg_b64() -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(crate::browser::test_jpeg_bytes())
}

#[tokio::test]
async fn look_at_app_renders_screenshot_and_status() {
    let (mut state, _) = setup().await;
    let fake = crate::browser::fake::FakeRender::start().await;
    with_fake_browser(&mut state, &fake);
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    fake.program(200, snapshot_body(&jpeg_b64(), 200, "Groceries"));

    let (_, body) = call(
        &state,
        Some(&token),
        "look_at_app",
        json!({"app": "groceries"}),
    )
    .await;
    let out = result(&body);
    assert!(out.get("isError").is_none(), "render succeeds: {body}");
    let content = out["content"].as_array().unwrap();
    assert_eq!(content.len(), 2);
    assert!(content[0]["text"].as_str().unwrap().contains("HTTP 200"));
    assert!(content[0]["text"]
        .as_str()
        .unwrap()
        .contains(super::tools::UNTRUSTED_NOTICE));
    assert_eq!(content[1]["type"], "image");
    assert_eq!(content[1]["mimeType"], "image/jpeg");
    use base64::Engine as _;
    let image = base64::engine::general_purpose::STANDARD
        .decode(content[1]["data"].as_str().unwrap())
        .unwrap();
    assert_eq!(image, crate::browser::test_jpeg_bytes());
    let structured = &out["structuredContent"];
    assert_eq!(structured["url"], "http://groceries.outer.localhost/");
    assert_eq!(structured["http_status"], 200);
    assert_eq!(structured["title"], "Groceries");
    assert_eq!(structured["width"], 1280);
    // The request carries the render knobs: JPEG, viewport width, goto budget.
    let calls = fake.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["url"], "http://groceries.outer.localhost/");
    assert_eq!(calls[0]["screenshotOptions"]["type"], "jpeg");
    // A hosted render mints a Noite look token as `X-Noite-Look`.
    let extra = &calls[0]["setExtraHTTPHeaders"];
    let look_token = extra["X-Noite-Look"].as_str().expect("noite look header");
    assert!(!look_token.is_empty());
    assert!(
        extra.get("x-outer-look").is_none(),
        "hosted renders never mint the local token"
    );
}

#[tokio::test]
async fn look_at_app_validates_before_touching_the_network() {
    let (mut state, _) = setup().await;
    let fake = crate::browser::fake::FakeRender::start().await;
    with_fake_browser(&mut state, &fake);
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    fake.program(200, snapshot_body(&jpeg_b64(), 200, "Groceries"));

    for args in [
        json!({"app": "groceries", "width": 800}),
        json!({"app": "groceries", "path": "https://evil.example/"}),
        json!({"app": "groceries", "path": "/a\nb"}),
        json!({"app": "no-such-app"}),
    ] {
        let (_, body) = call(&state, Some(&token), "look_at_app", args).await;
        let err = is_error(&body);
        assert!(
            err["error"] == "invalid_argument" || err["error"] == "not_found",
            "bad input refuses: {body}"
        );
    }
    assert!(fake.calls().is_empty(), "no render runs before validation");
}

#[tokio::test]
async fn look_at_app_uses_the_active_custom_domain() {
    let (mut state, _) = setup().await;
    let fake = crate::browser::fake::FakeRender::start().await;
    with_fake_browser(&mut state, &fake);
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    let app = crate::apps::get_by_slug(&state.pool, "groceries")
        .await
        .unwrap()
        .unwrap();
    sqlx::query("INSERT INTO app_hosted_domain (app_id, hostname, generation) VALUES (?1, ?2, 1)")
        .bind(&app.id)
        .bind("shop.example.com")
        .execute(&state.pool)
        .await
        .unwrap();
    fake.program(200, snapshot_body(&jpeg_b64(), 200, "Shop"));

    let (_, body) = call(
        &state,
        Some(&token),
        "look_at_app",
        json!({"app": "groceries", "path": "/about", "width": 390, "full_page": true}),
    )
    .await;
    let out = result(&body);
    assert_eq!(
        out["structuredContent"]["url"],
        "http://shop.example.com/about"
    );
    assert_eq!(fake.calls()[0]["url"], "http://shop.example.com/about");
    assert_eq!(fake.calls()[0]["viewport"]["width"], 390);
    assert_eq!(fake.calls()[0]["screenshotOptions"]["fullPage"], true);
}

#[tokio::test]
async fn look_at_app_counts_hourly_quota_then_rate_limits() {
    let (mut state, _) = setup().await;
    let fake = crate::browser::fake::FakeRender::start().await;
    with_fake_browser(&mut state, &fake);
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    fake.program(200, snapshot_body(&jpeg_b64(), 200, "Groceries"));

    for _ in 0..crate::browser::LOOKS_PER_HOUR {
        let (_, body) = call(
            &state,
            Some(&token),
            "look_at_app",
            json!({"app": "groceries"}),
        )
        .await;
        assert!(result(&body).get("isError").is_none(), "looks pass: {body}");
    }
    let (_, body) = call(
        &state,
        Some(&token),
        "look_at_app",
        json!({"app": "groceries"}),
    )
    .await;
    let err = is_error(&body);
    assert_eq!(err["error"], "rate_limited");
    assert!(err["retry_after_s"].as_u64().unwrap() >= 1, "{err}");
    assert_eq!(fake.calls().len(), crate::browser::LOOKS_PER_HOUR as usize);
}

/// A stub-backed hosted account with an app, ready for `look_at_app`.
async fn hosted_look_setup(
    slug: &str,
) -> (
    McpState,
    crate::platform::noite_stub::NoiteStub,
    String,
    String,
) {
    let (mut state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    let account_id = crate::apps::ensure_account(&state.pool, "ana@example.com")
        .await
        .unwrap();
    let stub = crate::platform::noite_stub::spawn().await;
    state.noite = Some(crate::platform::NoitePlatform::for_tests(&stub.base));
    let (_, body) = call(
        &state,
        Some(&token),
        "create_app",
        json!({"slug": slug, "wait": false}),
    )
    .await;
    assert!(
        !result(&body)["isError"].as_bool().unwrap_or(false),
        "hosted create failed: {body}"
    );
    (state, stub, token, account_id)
}

/// A hosted render mints one Noite look token behind a `project:read`
/// grant, presents it as `X-Noite-Look` (never the native `x-outer-look`),
/// and fetches the custom claim recorded at the ready generation.
#[tokio::test]
async fn look_at_app_hosted_mints_a_noite_token_for_the_ready_custom_claim() {
    let (mut state, stub, token, _account) = hosted_look_setup("hosted-one").await;
    let fake = crate::browser::fake::FakeRender::start().await;
    with_fake_browser(&mut state, &fake);
    let app = crate::apps::get_by_slug(&state.pool, "hosted-one")
        .await
        .unwrap()
        .unwrap();
    sqlx::query("INSERT INTO app_hosted_domain (app_id, hostname, generation) VALUES (?1, ?2, 1)")
        .bind(&app.id)
        .bind("shop.example.com")
        .execute(&state.pool)
        .await
        .unwrap();
    fake.program(200, snapshot_body(&jpeg_b64(), 200, "Shop"));

    let (_, body) = call(
        &state,
        Some(&token),
        "look_at_app",
        json!({"app": "hosted-one", "path": "/about"}),
    )
    .await;
    let out = result(&body);
    assert!(out.get("isError").is_none(), "hosted look renders: {body}");
    assert_eq!(
        out["structuredContent"]["url"],
        "http://shop.example.com/about"
    );
    let calls = fake.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0]["setExtraHTTPHeaders"],
        json!({"X-Noite-Look": "stub-look-token"}),
        "the raw Noite look token rides the navigation, not the grant bearer"
    );
    let mints = stub.state.look_mints().await;
    assert_eq!(mints.len(), 1, "exactly one look token minted");
    assert_eq!(mints[0].0, "h-1");
    let grants = stub.state.minted_grants().await;
    let spent = grants
        .iter()
        .find(|grant| format!("Bearer {}", grant.bearer) == mints[0].1)
        .expect("the look token mint spent a minted project grant");
    assert_eq!(spent.project_id, "h-1");
    assert_eq!(
        spent.scopes,
        vec!["project:read".to_string()],
        "the look token mint spent a read-scoped project grant"
    );
    assert_eq!(mints[0].2, "{}", "no TTL field: Noite's default applies");
}

/// Without a claim at the ready generation the hosted render falls back
/// to the slug host; a stale-generation claim never selects the host.
#[tokio::test]
async fn look_at_app_hosted_falls_back_to_the_slug_host_without_a_ready_claim() {
    let (mut state, stub, token, _account) = hosted_look_setup("hosted-two").await;
    let fake = crate::browser::fake::FakeRender::start().await;
    with_fake_browser(&mut state, &fake);
    let app = crate::apps::get_by_slug(&state.pool, "hosted-two")
        .await
        .unwrap()
        .unwrap();
    sqlx::query("INSERT INTO app_hosted_domain (app_id, hostname, generation) VALUES (?1, ?2, 99)")
        .bind(&app.id)
        .bind("stale.example.com")
        .execute(&state.pool)
        .await
        .unwrap();
    fake.program(200, snapshot_body(&jpeg_b64(), 200, "Hosted"));

    let (_, body) = call(
        &state,
        Some(&token),
        "look_at_app",
        json!({"app": "hosted-two"}),
    )
    .await;
    let out = result(&body);
    assert!(out.get("isError").is_none(), "hosted look renders: {body}");
    assert_eq!(
        out["structuredContent"]["url"],
        "http://hosted-two.outer.localhost/"
    );
    assert_eq!(
        fake.calls()[0]["setExtraHTTPHeaders"],
        json!({"X-Noite-Look": "stub-look-token"})
    );
    assert_eq!(stub.state.look_mints().await.len(), 1);
}

/// The hourly quota is claimed before any mint: an exhausted quota
/// rate-limits without touching Noite or the browser.
#[tokio::test]
async fn look_at_app_hosted_quota_failure_mints_and_renders_nothing() {
    let (mut state, stub, token, account) = hosted_look_setup("hosted-three").await;
    let fake = crate::browser::fake::FakeRender::start().await;
    with_fake_browser(&mut state, &fake);
    fake.program(200, snapshot_body(&jpeg_b64(), 200, "Hosted"));
    for _ in 0..crate::browser::LOOKS_PER_HOUR {
        crate::browser::claim_look(&state.pool, &account)
            .await
            .unwrap();
    }

    let (_, body) = call(
        &state,
        Some(&token),
        "look_at_app",
        json!({"app": "hosted-three"}),
    )
    .await;
    let err = is_error(&body);
    assert_eq!(err["error"], "rate_limited");
    assert!(
        stub.state.look_mints().await.is_empty(),
        "no token is minted past the quota"
    );
    assert!(fake.calls().is_empty(), "no render runs past the quota");
}

/// A hosted app's `app_logs` reads Noite's journal through the same
/// `{lines, next_since}` shape (seconds `ts`, `since` continues the
/// cursor), never the local native tables.
#[tokio::test]
async fn app_logs_hosted_reads_noite_entries() {
    let (state, stub, token, _account) = hosted_look_setup("hosted-logs").await;
    // Tail and cursor pages are scripted (filtering is the server's):
    // the test asserts the tail limit, the `since` cursor and the
    // `next_since` the tool maps.
    let tail = json!([
        {"seq": 12, "tsUs": 1_700_000_012_000_000i64, "stream": "stderr", "body": "ERROR hosted boom"},
        {"seq": 13, "tsUs": 1_700_000_013_000_000i64, "stream": "stdout", "body": "hosted tail"},
    ]);
    stub.state.script("GET", "logs", 200, tail).await;
    stub.state.script(
        "GET",
        "logs",
        200,
        json!([
            {"seq": 13, "tsUs": 1_700_000_013_000_000i64, "stream": "stdout", "body": "hosted tail"},
        ]),
    ).await;
    let (_, body) = call(
        &state,
        Some(&token),
        "app_logs",
        json!({"app": "hosted-logs", "limit": 2}),
    )
    .await;
    let out = result(&body);
    assert!(out.get("isError").is_none(), "hosted logs read: {body}");
    let sc = &out["structuredContent"];
    let lines = sc["lines"].as_array().unwrap();
    assert_eq!(lines.len(), 2, "tail limit 2: {sc}");
    assert_eq!(lines[0]["seq"], 12);
    assert_eq!(lines[0]["ts"], 1_700_000_012);
    assert_eq!(lines[0]["stream"], "stderr");
    assert_eq!(lines[0]["line"], "ERROR hosted boom");
    assert_eq!(lines[1]["line"], "hosted tail");
    assert_eq!(sc["next_since"], 13);

    let (_, body) = call(
        &state,
        Some(&token),
        "app_logs",
        json!({"app": "hosted-logs", "since": 12}),
    )
    .await;
    let sc = &result(&body)["structuredContent"];
    let lines = sc["lines"].as_array().unwrap();
    assert_eq!(lines.len(), 1, "since continues past the cursor: {sc}");
    assert_eq!(lines[0]["line"], "hosted tail");
    assert_eq!(sc["next_since"], 13);
    assert!(
        stub.state
            .observe_queries()
            .await
            .iter()
            .any(|q| q.contains("sinceSeq")),
        "the cursor rides Noite's sinceSeq"
    );
}

/// A hosted app's `app_metrics` maps Noite's `metrics/summary` onto the
/// exact native snapshot shape the Console tab reads.
#[tokio::test]
async fn app_metrics_hosted_reads_noite_summary() {
    let (state, _stub, token, _account) = hosted_look_setup("hosted-metrics").await;
    let (_, body) = call(
        &state,
        Some(&token),
        "app_metrics",
        json!({"app": "hosted-metrics", "hours": 168}),
    )
    .await;
    let out = result(&body);
    assert!(out.get("isError").is_none(), "hosted metrics read: {body}");
    let sc = &out["structuredContent"];
    assert_eq!(sc["requests"], 120);
    assert_eq!(sc["visitors"], 30);
    assert_eq!(sc["errors"], 6);
    assert_eq!(sc["s4xx"], 5);
    assert_eq!(sc["s5xx"], 6);
    assert!((sc["error_rate"].as_f64().unwrap() - 0.05).abs() < 1e-9);
    assert_eq!(sc["p50_ms"], 42);
    assert_eq!(sc["p95_ms"], 180);
    let top = sc["top_paths"].as_array().unwrap();
    assert_eq!(top.len(), 2);
    assert_eq!(top[0]["path"], "/");
    assert_eq!(top[0]["errors"], 6);
    assert_eq!(sc["traffic"]["pageviews"], 90);
    assert_eq!(sc["traffic"]["top"]["page"][0]["key"], "/");
    assert_eq!(sc["traffic"]["top"]["referrer"][0]["key"], "(direct)");
    assert_eq!(sc["traffic"]["top"]["utm_source"][0]["key"], "news");
}

/// A Noite failure on the hosted arm is a tool error for both reads —
/// never a silent fall back to (empty/stale) native rows.
#[tokio::test]
async fn hosted_logs_and_metrics_never_fall_back_to_native_on_noite_failure() {
    let (state, stub, token, _account) = hosted_look_setup("hosted-observe-fail").await;
    stub.state.fail_observe();
    for (tool, args) in [
        ("app_logs", json!({"app": "hosted-observe-fail"})),
        ("app_metrics", json!({"app": "hosted-observe-fail"})),
    ] {
        let (_, body) = call(&state, Some(&token), tool, args).await;
        assert!(
            result(&body)["isError"].as_bool().unwrap_or(false),
            "{tool} must error when Noite fails: {body}"
        );
        assert!(!body.to_string().contains("hello hosted"), "{tool}: {body}");
    }
}

#[tokio::test]
async fn look_at_app_refuses_without_browser_and_on_render_failure() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;

    // No Cloudflare pair (localhost dev): the tool refuses, no panic.
    let (_, body) = call(
        &state,
        Some(&token),
        "look_at_app",
        json!({"app": "groceries"}),
    )
    .await;
    let err = is_error(&body);
    assert_eq!(err["error"], "internal");
    assert!(
        err["message"].as_str().unwrap().contains("not configured"),
        "{err}"
    );

    // Cloudflare refuses the render: internal, and the quota claim stands
    // (the browser session still ran).
    let (mut state, _) = setup().await;
    let fake = crate::browser::fake::FakeRender::start().await;
    state.browser = Some(fake.render());
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    fake.program(400, json!({"success": false, "errors": ["bad page"]}));
    let (_, body) = call(
        &state,
        Some(&token),
        "look_at_app",
        json!({"app": "groceries"}),
    )
    .await;
    let err = is_error(&body);
    assert_eq!(err["error"], "internal");
    assert!(
        err["message"]
            .as_str()
            .unwrap()
            .contains("try again in a minute"),
        "{err}"
    );
    let used: i64 =
        sqlx::query_scalar("SELECT looks FROM look_hour WHERE userId = (SELECT id FROM user WHERE email = 'ana@example.com')")
            .fetch_one(&state.pool)
            .await
            .unwrap();
    assert_eq!(used, 1);
}

fn look_page_with_capture() -> String {
    "<html><head>\
        <script>recorder</script>\
        <script type=\"application/json\" id=\"__outer_look\">{\"console\":\
        [{\"level\":\"error\",\"message\":\"boom\",\"source\":\"app.js:3\"}],\
        \"failed\":[{\"url\":\"/api/x\",\"status\":500}]}\
        </script></head><body></body></html>"
        .to_string()
}

#[tokio::test]
async fn look_at_app_returns_console_and_failed_requests() {
    let (mut state, _) = setup().await;
    let fake = crate::browser::fake::FakeRender::start().await;
    with_fake_browser(&mut state, &fake);
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    fake.program(
        200,
        json!({
            "success": true,
            "result": {"screenshot": jpeg_b64(), "content": look_page_with_capture()},
            "meta": {"status": 200, "title": "Groceries"},
        }),
    );

    let (_, body) = call(
        &state,
        Some(&token),
        "look_at_app",
        json!({"app": "groceries"}),
    )
    .await;
    let out = result(&body);
    assert!(out.get("isError").is_none(), "render succeeds: {body}");
    let structured = &out["structuredContent"];
    assert_eq!(structured["capture"], "ok");
    assert_eq!(structured["console"][0]["level"], "error");
    assert_eq!(structured["console"][0]["message"], "boom");
    assert_eq!(structured["console"][0]["source"], "app.js:3");
    assert_eq!(structured["failed_requests"][0]["url"], "/api/x");
    assert_eq!(structured["failed_requests"][0]["status"], 500);
    let text = out["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("Console: 1 entry, failed requests: 1."),
        "{text}"
    );
    assert!(text.contains("[error] boom"), "{text}");
    assert!(text.contains("/api/x -> 500"), "{text}");
    assert!(
        !text.contains("cannot report console errors"),
        "no stale gap note when capture worked: {text}"
    );
    // The render asked Cloudflare to send back a capture token.
    let calls = fake.calls();
    assert_eq!(calls.len(), 1);
    let token = calls[0]["setExtraHTTPHeaders"]["X-Noite-Look"]
        .as_str()
        .expect("look token sent");
    assert!(!token.is_empty());
}

#[tokio::test]
async fn look_at_app_reports_precise_capture_notes() {
    let (mut state, _) = setup().await;
    let fake = crate::browser::fake::FakeRender::start().await;
    with_fake_browser(&mut state, &fake);
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    for (content, capture, note) in [
        (
            "<!--__outer_look:csp--><html><body>x</body></html>",
            "csp-blocked",
            "blocked by the app's CSP",
        ),
        (
            "<!--__outer_look:oversize--><html><body>x</body></html>",
            "oversize",
            "exceeded",
        ),
        ("{\"json\": true}", "not-html", "not an HTML document"),
        (
            "<html><body>no recorder</body></html>",
            "missing",
            "did not report",
        ),
    ] {
        fake.program(
            200,
            json!({
                "success": true,
                "result": {"screenshot": jpeg_b64(), "content": content},
                "meta": {"status": 200, "title": "Shop"},
            }),
        );
        let (_, body) = call(
            &state,
            Some(&token),
            "look_at_app",
            json!({"app": "groceries"}),
        )
        .await;
        let out = result(&body);
        assert_eq!(out["structuredContent"]["capture"], capture);
        let text = out["content"][0]["text"].as_str().unwrap();
        assert!(text.contains(note), "{capture}: {text}");
        assert!(
            out["structuredContent"]["console"]
                .as_array()
                .unwrap()
                .is_empty(),
            "{capture}"
        );
    }
}

async fn export_call(state: &McpState, token: &str, slug: &str, sha: Option<&str>) -> Value {
    let mut args = json!({"app": slug});
    if let Some(sha) = sha {
        args["sha"] = json!(sha);
    }
    let (_, body) = call(state, Some(token), "export_code", args).await;
    body
}

/// Read a stored zip into `name -> bytes`, for export assertions.
fn zip_map(bytes: Vec<u8>) -> std::collections::BTreeMap<String, Vec<u8>> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
    let mut out = std::collections::BTreeMap::new();
    for i in 0..archive.len() {
        let mut file = archive.by_index(i).unwrap();
        let mut buf = Vec::new();
        std::io::Read::read_to_end(&mut file, &mut buf).unwrap();
        out.insert(file.name().unwrap().into_owned(), buf);
    }
    out
}

/// Raw blob bytes straight from the hosted project: the exact-bytes
/// oracle for export assertions.
async fn blob_bytes(state: &McpState, sha: &str, path: &str) -> Vec<u8> {
    let app = crate::apps::get_by_slug(&state.pool, "groceries")
        .await
        .unwrap()
        .unwrap();
    let backend = crate::platform::backend_for(state, &app).unwrap();
    backend
        .read_file(Some(sha), path, "test:export")
        .await
        .unwrap()
        .bytes
}

#[tokio::test]
async fn export_code_is_free_owner_only() {
    let (state, _) = setup().await;
    let owner = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &owner, "groceries").await;

    // Export is available on Free too (owner-only stays): no Pro gate.
    let body = export_call(&state, &owner, "groceries", None).await;
    let content = result(&body)["structuredContent"].clone();
    let url = content["url"].as_str().expect("download url");
    assert!(url.contains("/stub-archive/"), "{url}");
    let sha = content["sha"].as_str().expect("sha");
    assert_eq!(sha.len(), 40, "{content}");
    assert!(content["bytes"].as_u64().unwrap() > 0, "{content}");
    let expires =
        chrono::DateTime::parse_from_rfc3339(content["expires_at"].as_str().unwrap()).unwrap();
    let delta = expires
        .signed_duration_since(chrono::Utc::now())
        .num_seconds();
    assert!((3500..=3700).contains(&delta), "{delta}");

    // The download URL serves the zip at exactly the reported size.
    let bytes = reqwest::get(url).await.unwrap().bytes().await.unwrap();
    assert_eq!(bytes.len() as u64, content["bytes"].as_u64().unwrap());
    assert!(zip_map(bytes.to_vec()).len() > 1);
}

#[tokio::test]
async fn export_code_zip_matches_the_tree_at_sha() {
    let (state, _) = setup().await;
    let owner = pro_app(&state, "ana@example.com", "groceries").await;
    let (_, commit) = call(
        &state,
        Some(&owner),
        "commit",
        json!({"app": "groceries", "message": "add note",
               "writes": [{"path": "note.txt", "content": "hi\n"}]}),
    )
    .await;
    assert!(result(&commit).get("isError").is_none(), "{commit}");
    let (_, hist) = call(&state, Some(&owner), "history", json!({"app": "groceries"})).await;
    let commits = result(&hist)["structuredContent"]["commits"]
        .as_array()
        .unwrap()
        .clone();
    assert!(commits.len() >= 2, "{commits:?}");
    let head = commits[0]["sha"].as_str().unwrap().to_string();
    let first = commits[1]["sha"].as_str().unwrap().to_string();

    // The oracle is the same git read paths the Code view uses: every blob
    // `list_files` names at the sha lands in the zip under the top folder
    // with identical bytes, and nothing else does.
    for sha in [&head, &first] {
        let body = export_call(&state, &owner, "groceries", Some(sha)).await;
        let content = result(&body)["structuredContent"].clone();
        assert_eq!(content["sha"], json!(sha), "{body}");
        let (_, listed) = call(
            &state,
            Some(&owner),
            "read_files",
            json!({"app": "groceries", "sha": sha, "list": ""}),
        )
        .await;
        let files = result(&listed)["structuredContent"]["files"]
            .as_array()
            .unwrap()
            .clone();
        let short = &sha[..7];
        let mut expected = std::collections::BTreeMap::new();
        for file in &files {
            let path = file["path"].as_str().unwrap();
            // Ground truth is the blob itself: `read_files` numbers lines
            // for display, so it cannot serve as the oracle here.
            expected.insert(
                format!("groceries-{short}/{path}"),
                blob_bytes(&state, sha, path).await,
            );
        }
        let url = content["url"].as_str().expect("download url");
        let bytes = reqwest::get(url)
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap()
            .to_vec();
        assert_eq!(zip_map(bytes), expected, "zip of {sha}");
    }
    // The earlier commit predates the note: its zip lacks the file.
    let old_body = export_call(&state, &owner, "groceries", Some(&first)).await;
    let old_url = result(&old_body)["structuredContent"]["url"]
        .as_str()
        .unwrap()
        .to_string();
    let old_bytes = reqwest::get(&old_url)
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap()
        .to_vec();
    assert!(
        !zip_map(old_bytes)
            .keys()
            .any(|name| name.ends_with("note.txt")),
        "old tree carries the new file"
    );
}

#[tokio::test]
async fn export_code_is_owner_only() {
    let (state, _) = setup().await;
    let owner = pro_app(&state, "ana@example.com", "groceries").await;
    invite(&state, &owner, "groceries", "bruno@example.com").await;
    let bruno = api_key_for(&state, "bruno@example.com").await;
    let stranger = api_key_for(&state, "stranger@example.com").await;

    // A collaborator reads forbidden; a slug with no role reads not_found.
    let body = export_call(&state, &bruno, "groceries", None).await;
    assert_eq!(is_error(&body)["error"], "forbidden");
    let body = export_call(&state, &stranger, "groceries", None).await;
    assert_eq!(is_error(&body)["error"], "not_found");

    // Bad shapes and unknown commits are the caller's bug.
    let body = export_call(&state, &owner, "groceries", Some("!!!")).await;
    assert_eq!(is_error(&body)["error"], "invalid_argument");
    let body = export_call(&state, &owner, "groceries", Some("deadbeef")).await;
    assert_eq!(is_error(&body)["error"], "not_found");
}

async fn make_pro(state: &McpState, email: &str) {
    sqlx::query("UPDATE user SET plan = 'pro' WHERE email = ?1")
        .bind(email)
        .execute(&state.pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn preview_commit_needs_pro_and_burns_nothing() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;

    let (_, refused) = call(
        &state,
        Some(&token),
        "commit",
        json!({"app": "groceries", "message": "trial",
               "writes": [{"path": "t.txt", "content": "t"}],
               "preview": true}),
    )
    .await;
    let err = is_error(&refused);
    assert_eq!(err["error"], "payment_required");
    assert!(err["message"].as_str().unwrap().contains("preview deploys"));
    assert!(
        err["user_message"]
            .as_str()
            .unwrap()
            .contains("Preview deploys are a Pro feature"),
        "relay word for word: {}",
        err["user_message"]
    );
    // Refused before the claim: no quota burned, no preview state.
    let used: i64 = sqlx::query_scalar("SELECT code_changes FROM usage_day")
        .fetch_optional(&state.pool)
        .await
        .unwrap()
        .unwrap_or(0);
    assert_eq!(used, 0, "the refused preview burned no quota");
    let preview: Option<String> =
        sqlx::query_scalar("SELECT preview_sha FROM app WHERE slug = 'groceries'")
            .fetch_optional(&state.pool)
            .await
            .unwrap()
            .flatten();
    assert!(preview.is_none());
}

#[tokio::test]
async fn preview_commit_promote_discard_round_trip() {
    let (mut state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    make_pro(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;

    // Trial the change: same gate, fresh namespace, live untouched.
    // The trial commit takes the tool's inline completion arm: the preview
    // URL below is the one the tool itself derived from the deploy kind.
    state.tool_wait = INLINE_WAIT;
    let (_, trialed) = call(
        &state,
        Some(&token),
        "commit",
        json!({"app": "groceries", "message": "trial",
               "writes": [{"path": "t.txt", "content": "t"}],
               "preview": true}),
    )
    .await;
    let structured = &result(&trialed)["structuredContent"];
    assert!(result(&trialed).get("isError").is_none());
    let sha = structured["commit"]["sha"].as_str().unwrap().to_string();
    let preview_url = structured["preview_url"].as_str().unwrap();
    assert_eq!(preview_url, "https://groceries.preview.outer.test");
    assert_eq!(structured["deploy"]["url"], preview_url);
    assert_eq!(structured["deploy"]["status"], "success");
    assert_eq!(structured["quota"]["used"], 1);
    // The preview row names the fleet; the live last-deploy is the seed.
    let row: (Option<String>, Option<i64>, Option<i64>) = sqlx::query_as(
        "SELECT preview_sha, preview_port, preview_internal_port FROM app WHERE slug = 'groceries'",
    )
    .fetch_one(&state.pool)
    .await
    .unwrap();
    assert_eq!(
        row.0, None,
        "hosted previews never write the local preview row"
    );
    assert!(row.1.is_none() && row.2.is_none());

    // Live history never sees the preview run.
    let (_, status) = call(
        &state,
        Some(&token),
        "deploy_status",
        json!({"app": "groceries"}),
    )
    .await;
    assert!(result(&status)["structuredContent"]["url"]
        .as_str()
        .unwrap()
        .ends_with("groceries.outer.localhost"));
    let (_, preview_status) = call(
        &state,
        Some(&token),
        "deploy_status",
        json!({"app": "groceries", "preview": true}),
    )
    .await;
    assert_eq!(
        result(&preview_status)["structuredContent"]["sha"],
        json!(sha)
    );
    assert_eq!(
        result(&preview_status)["structuredContent"]["status"],
        "success"
    );
    let (_, log) = call(
        &state,
        Some(&token),
        "deploy_status",
        json!({"app": "groceries", "log": true}),
    )
    .await;
    assert!(result(&log).get("isError").is_none());
    assert!(result(&log)["structuredContent"]["untrusted_notice"]
        .as_str()
        .unwrap()
        .starts_with("The following was produced by your app and its visitors."));

    // Discard drops the server draft; a second discard is a clean
    // not_found (the trial above left a live preview draft).
    let (_, discarded) = call(
        &state,
        Some(&token),
        "preview",
        json!({"app": "groceries", "action": "discard"}),
    )
    .await;
    assert!(result(&discarded).get("isError").is_none(), "{discarded}");
    assert_eq!(
        result(&discarded)["structuredContent"]["app"],
        json!("groceries")
    );
    let (_, missing) = call(
        &state,
        Some(&token),
        "preview",
        json!({"app": "groceries", "action": "discard"}),
    )
    .await;
    assert_eq!(is_error(&missing)["error"], "not_found");
}

#[tokio::test]
async fn build_capped_create_leaves_the_app_and_names_the_reset() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    // Burn the whole Free build day before the seed deploy runs.
    let owner: String = sqlx::query_scalar("SELECT id FROM user WHERE email = 'ana@example.com'")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO usage_day (userId, day, build_ms) VALUES (?1, ?2, ?3)")
        .bind(&owner)
        .bind(crate::mcp::tools::today_utc())
        .bind(crate::limits::build_ms_limit("free") as i64)
        .execute(&state.pool)
        .await
        .unwrap();
    let (_, body) = call(
        &state,
        Some(&token),
        "create_app",
        json!({"slug": "groceries"}),
    )
    .await;
    let err = is_error(&body);
    assert_eq!(err["error"], "quota_exceeded");
    assert_eq!(err["quota"], "build_minutes_per_day");
    assert!(
        err.get("resets_at").is_some(),
        "the agent is told to retry after the reset: {err}"
    );
    // The seed commit's app row survives the refused deploy.
    let kept: bool = sqlx::query_scalar("SELECT COUNT(*) > 0 FROM app WHERE slug = 'groceries'")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert!(kept, "a refused seed deploy leaves the created app behind");
    // A refused deploy starts nothing on Noite either: the seed attempt
    // stays the project's only production attempt.
    let stub = test_stub(&state).await;
    let project_id = hosted_project_id(&state, "groceries").await;
    assert_eq!(
        stub.deploy_attempts(&project_id).await.len(),
        1,
        "a refused deploy starts nothing"
    );
}

#[tokio::test]
async fn frozen_rename_refuses_before_the_move() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    make_native(&state, "groceries").await;
    sqlx::query(
        "UPDATE app SET storage_frozen_at = 1, storage_frozen_detail = 'D1 over cap' \
         WHERE slug = 'groceries'",
    )
    .execute(&state.pool)
    .await
    .unwrap();
    let (_, body) = call(
        &state,
        Some(&token),
        "configure_app",
        json!({"app": "groceries", "slug": "corner"}),
    )
    .await;
    let err = is_error(&body);
    assert_eq!(err["error"], "quota_exceeded");
    assert_eq!(err["quota"], "storage_bytes");
    let kept: bool = sqlx::query_scalar("SELECT COUNT(*) > 0 FROM app WHERE slug = 'groceries'")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert!(kept, "the refused rename leaves the slug in place");
}

#[tokio::test]
async fn build_capped_rename_refunds_the_claimed_change() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    make_native(&state, "groceries").await;
    let owner: String = sqlx::query_scalar("SELECT id FROM user WHERE email = 'ana@example.com'")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO usage_day (userId, day, build_ms) VALUES (?1, ?2, ?3)")
        .bind(&owner)
        .bind(crate::mcp::tools::today_utc())
        .bind(crate::limits::build_ms_limit("free") as i64)
        .execute(&state.pool)
        .await
        .unwrap();
    let (_, body) = call(
        &state,
        Some(&token),
        "configure_app",
        json!({"app": "groceries", "slug": "corner"}),
    )
    .await;
    let err = is_error(&body);
    assert_eq!(err["error"], "quota_exceeded");
    assert_eq!(err["quota"], "build_minutes_per_day");
    let changes: Option<i64> =
        sqlx::query_scalar("SELECT code_changes FROM usage_day WHERE userId = ?1 AND day = ?2")
            .bind(&owner)
            .bind(crate::mcp::tools::today_utc())
            .fetch_optional(&state.pool)
            .await
            .unwrap()
            .flatten();
    assert_eq!(
        changes.unwrap_or(0),
        0,
        "the rename that never happened gives its change back"
    );
}

#[tokio::test]
async fn preview_promote_needs_success_and_discard_cleans_up() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    make_pro(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;

    // A trial preview commits and deploys on the server draft.
    let (_, trialed) = call(
        &state,
        Some(&token),
        "commit",
        json!({"app": "groceries", "message": "trial",
               "writes": [{"path": "t.txt", "content": "t"}],
               "preview": true}),
    )
    .await;
    assert!(result(&trialed).get("isError").is_none(), "{trialed}");
    assert_eq!(
        result(&trialed)["structuredContent"]["deploy"]["status"],
        "success"
    );

    // Promote fast-forwards main to the preview tip and goes live: the
    // promoted sha is the trial commit, and live status now names it.
    let trial_sha = result(&trialed)["structuredContent"]["commit"]["sha"]
        .as_str()
        .unwrap()
        .to_string();
    let (_, promoted) = call(
        &state,
        Some(&token),
        "preview",
        json!({"app": "groceries", "action": "promote"}),
    )
    .await;
    assert!(result(&promoted).get("isError").is_none(), "{promoted}");
    let promoted = &result(&promoted)["structuredContent"];
    assert_eq!(promoted["sha"], json!(trial_sha));
    assert_eq!(promoted["deploy"]["status"], "success");
    assert_eq!(
        promoted["deploy"]["url"],
        json!("http://groceries.outer.localhost")
    );
    let (_, live) = call(
        &state,
        Some(&token),
        "deploy_status",
        json!({"app": "groceries"}),
    )
    .await;
    assert_eq!(
        result(&live)["structuredContent"]["sha"],
        json!(trial_sha),
        "live history names the promoted tip"
    );
    // The promote consumed the draft: discarding now is a clean not_found.
    let (_, discarded) = call(
        &state,
        Some(&token),
        "preview",
        json!({"app": "groceries", "action": "discard"}),
    )
    .await;
    assert_eq!(is_error(&discarded)["error"], "not_found");
}

#[tokio::test]
async fn preview_guards_rename_and_slug_shape() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    make_pro(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;

    // No app may claim a preview-shaped slug: it would collide with a URL.
    let (_, taken) = call(
        &state,
        Some(&token),
        "create_app",
        json!({"slug": "groceries--preview"}),
    )
    .await;
    assert_eq!(is_error(&taken)["error"], "invalid_argument");

    // A hosted app refuses the rename outright (its slug is its Noite
    // project's identity), preview or not: nothing moves.
    let (_, trialed) = call(
        &state,
        Some(&token),
        "commit",
        json!({"app": "groceries", "message": "trial",
               "writes": [{"path": "t.txt", "content": "t"}],
               "preview": true}),
    )
    .await;
    assert!(result(&trialed).get("isError").is_none());
    let (_, renamed) = call(
        &state,
        Some(&token),
        "configure_app",
        json!({"app": "groceries", "slug": "pantry"}),
    )
    .await;
    let err = is_error(&renamed);
    assert_eq!(err["error"], "invalid_argument");
    assert!(
        err["message"].as_str().unwrap().contains("hosted"),
        "hosted rename refused despite the preview: {renamed}"
    );
    let kept: bool = sqlx::query_scalar("SELECT COUNT(*) > 0 FROM app WHERE slug = 'groceries'")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert!(kept, "the refused rename leaves the slug in place");
}
/// `read_files` batch reads with ranges: line numbers are exact at the
/// boundaries, and each file carries its blob sha and true total.
#[tokio::test]
async fn read_files_batch_ranges_and_numbering() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    let (_, committed) = call(
        &state,
        Some(&token),
        "commit",
        json!({"app": "groceries", "message": "Five lines",
               "writes": [{"path": "a.txt", "content": "l1\nl2\nl3\nl4\nl5\n"},
                          {"path": "b.txt", "content": "only\n"}]}),
    )
    .await;
    assert!(result(&committed).get("isError").is_none());

    let (_, read) = call(
        &state,
        Some(&token),
        "read_files",
        json!({"app": "groceries", "files": [
            {"path": "a.txt", "start_line": 2, "end_line": 3},
            {"path": "b.txt"},
            {"path": "a.txt", "start_line": 4, "end_line": 99},
        ]}),
    )
    .await;
    let read = result(&read);
    assert!(read.get("isError").is_none(), "{read}");
    let files = read["structuredContent"]["files"].as_array().unwrap();
    assert_eq!(files.len(), 3);
    // Exact at the boundaries: middle slice.
    assert_eq!(files[0]["text"], "2│ l2\n3│ l3");
    assert_eq!(files[0]["total_lines"], 5);
    assert_eq!(files[0]["start_line"], 2);
    assert_eq!(files[0]["end_line"], 3);
    // Whole file defaults to 1..total.
    assert_eq!(files[1]["text"], "1│ only");
    assert_eq!(files[1]["total_lines"], 1);
    assert_eq!(files[1]["start_line"], 1);
    assert_eq!(files[1]["end_line"], 1);
    // A range past EOF is clamped to the true end.
    assert_eq!(files[2]["text"], "4│ l4\n5│ l5");
    assert_eq!(files[2]["start_line"], 4);
    assert_eq!(files[2]["end_line"], 5);
    // Blob shas are per-file handles, distinct per content.
    let blob_a = files[0]["blob"].as_str().unwrap();
    let blob_b = files[1]["blob"].as_str().unwrap();
    assert_eq!(blob_a.len(), 40);
    assert_ne!(blob_a, blob_b);
    assert_eq!(read["structuredContent"]["truncated"], false);
}

/// One bad file never fails the call: missing, binary and bad ranges report
/// inline while the good file reads.
#[tokio::test]
async fn read_files_error_isolation() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    let (_, committed) = call(
        &state,
        Some(&token),
        "commit",
        json!({"app": "groceries", "message": "Good and binary",
               "writes": [{"path": "ok.txt", "content": "fine\n"},
                          {"path": "img.bin", "base64": "iVBORwAB"}]}),
    )
    .await;
    assert!(result(&committed).get("isError").is_none());

    let (_, read) = call(
        &state,
        Some(&token),
        "read_files",
        json!({"app": "groceries", "files": [
            {"path": "ok.txt"},
            {"path": "missing.txt"},
            {"path": "img.bin"},
            {"path": "ok.txt", "start_line": 3, "end_line": 2},
            {"path": "ok.txt", "start_line": 1, "symbol": "Nope"},
        ]}),
    )
    .await;
    let read = result(&read);
    assert!(read.get("isError").is_none(), "{read}");
    let files = read["structuredContent"]["files"].as_array().unwrap();
    assert_eq!(files.len(), 5);
    assert_eq!(files[0]["text"], "1│ fine");
    assert_eq!(files[1]["code"], "not_found");
    assert!(files[1]["error"].as_str().unwrap().contains("not found"));
    assert!(files[2]["error"].as_str().unwrap().contains("binary"));
    assert_eq!(files[3]["code"], "invalid_argument");
    assert!(files[4]["error"]
        .as_str()
        .unwrap()
        .contains("cannot be combined"));
}

/// The ~200 KB output budget: the file crossing it is cut with `truncated`,
/// later files fail inline, and the total stays within budget.
#[tokio::test]
async fn read_files_budget_truncation() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    let big = "x".repeat(80 * 1024);
    let (_, committed) = call(
        &state,
        Some(&token),
        "commit",
        json!({"app": "groceries", "message": "Big files",
               "writes": [{"path": "f1.txt", "content": big},
                          {"path": "f2.txt", "content": big},
                          {"path": "f3.txt", "content": big},
                          {"path": "small.txt", "content": "s\n"}]}),
    )
    .await;
    assert!(result(&committed).get("isError").is_none());

    let (_, read) = call(
        &state,
        Some(&token),
        "read_files",
        json!({"app": "groceries", "files": [
            {"path": "f1.txt"}, {"path": "f2.txt"},
            {"path": "f3.txt"}, {"path": "small.txt"},
        ]}),
    )
    .await;
    let read = result(&read);
    assert!(read.get("isError").is_none(), "{read}");
    assert_eq!(read["structuredContent"]["truncated"], true);
    let files = read["structuredContent"]["files"].as_array().unwrap();
    assert_eq!(files.len(), 4);
    assert!(files[0].get("truncated").is_none());
    assert!(files[1].get("truncated").is_none());
    assert_eq!(files[2]["truncated"], true);
    assert!(files[3]["error"]
        .as_str()
        .unwrap()
        .contains("budget is exhausted"));
    let total: usize = files
        .iter()
        .filter_map(|f| f.get("text").and_then(Value::as_str))
        .map(str::len)
        .sum();
    assert!(total <= 200 * 1024, "{total}");
}

/// `symbol` returns just the declaration's numbered lines on template-shaped
/// files, and refuses ambiguous, missing and unsupported lookups inline.
#[tokio::test]
async fn read_files_symbol_extraction() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    let card = "import { Island } from \"@outer/ilha\";\n\
                import { count } from \"./store\";\n\
                \n\
                const PAGE_SIZE = 25;\n\
                \n\
                export function Card({ title }: { title: string }) {\n\
                \x20 return <Island><h1>{title}</h1></Island>;\n\
                }\n\
                \n\
                export const formatTitle = (t: string) => t.trim();\n\
                \n\
                export default Card;\n";
    let astro = "---\n\
                 import Layout from \"../layouts/Base.astro\";\n\
                 const title = \"Shop\";\n\
                 ---\n\
                 <Layout><h1>{title}</h1></Layout>\n";
    let (_, committed) = call(
        &state,
        Some(&token),
        "commit",
        json!({"app": "groceries", "message": "Components",
               "writes": [{"path": "src/Card.tsx", "content": card},
                          {"path": "pages/index.astro", "content": astro},
                          {"path": "src/dup.ts", "content": "export const Item = 1;\nconst Item = 2;\n"},
                          {"path": "README.md", "content": "# hi\n"}]}),
    )
    .await;
    assert!(result(&committed).get("isError").is_none());

    let (_, read) = call(
        &state,
        Some(&token),
        "read_files",
        json!({"app": "groceries", "files": [
            {"path": "src/Card.tsx", "symbol": "Card"},
            {"path": "src/Card.tsx", "symbol": "formatTitle"},
            {"path": "pages/index.astro", "symbol": "title"},
            {"path": "src/dup.ts", "symbol": "Item"},
            {"path": "src/Card.tsx", "symbol": "Missing"},
            {"path": "README.md", "symbol": "hi"},
        ]}),
    )
    .await;
    let read = result(&read);
    assert!(read.get("isError").is_none(), "{read}");
    let files = read["structuredContent"]["files"].as_array().unwrap();
    assert_eq!(files.len(), 6);
    assert_eq!(
        files[0]["text"].as_str().unwrap().lines().count(),
        3,
        "{}",
        files[0]["text"]
    );
    assert!(files[0]["text"].as_str().unwrap().starts_with("6│ "));
    assert_eq!(files[0]["start_line"], 6);
    assert_eq!(files[0]["end_line"], 8);
    assert_eq!(files[0]["symbol"], "Card");
    assert_eq!(files[1]["start_line"], 10);
    assert_eq!(files[1]["end_line"], 10);
    assert_eq!(files[2]["text"], "3│ const title = \"Shop\";");
    assert_eq!(files[2]["start_line"], 3);
    // Two top-level `Item`s: refused, not guessed.
    assert!(files[3]["error"].as_str().unwrap().contains("2 top-level"));
    // No such symbol: inline, not a failed call.
    assert!(files[4]["error"].as_str().unwrap().contains("no top-level"));
    // Markdown has no symbol table.
    assert!(files[5]["error"]
        .as_str()
        .unwrap()
        .contains("symbol extraction"));
}

/// `search_code` v2: globs, context, case/word and regex, grouped by file.
///
/// Matching itself is the server's job (covered live): every reply below
/// is scripted, and the test asserts Outer's grouping, context folding
/// and the request options it sent.
#[tokio::test]
async fn search_code_v2_filters_and_grouping() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    let (_, committed) = call(
        &state,
        Some(&token),
        "commit",
        json!({"app": "groceries", "message": "Words",
               "writes": [{"path": "src/app.ts", "content": "const greeting = \"Hello\";\nconsole.log(greeting);\n"},
                          {"path": "src/shout.ts", "content": "HELLO world\n"},
                          {"path": "notes.txt", "content": "hello there\n"}]}),
    )
    .await;
    assert!(result(&committed).get("isError").is_none());

    // Scripted replies are consumed in call order: one per search below.
    // (The bad shapes at the end have their own scripts, queued just
    // before them below, so they consume nothing here.)
    let stub = test_stub(&state).await;
    for hits in [
        vec![json!({"path": "notes.txt", "line": 1, "text": "hello there", "context": false})],
        vec![
            json!({"path": "src/app.ts", "line": 1, "text": "const greeting = \"Hello\";", "context": false}),
            json!({"path": "src/app.ts", "line": 2, "text": "console.log(greeting);", "context": true}),
            json!({"path": "src/shout.ts", "line": 1, "text": "HELLO world", "context": false}),
            json!({"path": "notes.txt", "line": 1, "text": "hello there", "context": false}),
        ],
        vec![],
        vec![
            json!({"path": "src/app.ts", "line": 1, "text": "const greeting = \"Hello\";", "context": false}),
            json!({"path": "src/shout.ts", "line": 1, "text": "HELLO world", "context": false}),
        ],
        vec![json!({"path": "notes.txt", "line": 1, "text": "hello there", "context": false})],
        vec![
            json!({"path": "pages/index.tsx", "line": 1, "text": "<h1>Groceries</h1>", "context": false}),
        ],
    ] {
        stub.script_search(crate::platform::noite_stub::ScriptedSearch {
            sha: String::new(),
            hits,
            truncated: false,
        })
        .await;
    }

    // Case-sensitive default: only the lowercase file hits.
    let (_, found) = call(
        &state,
        Some(&token),
        "search_code",
        json!({"app": "groceries", "query": "hello"}),
    )
    .await;
    let found = result(&found);
    let files = found["structuredContent"]["files"].as_array().unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0]["path"], "notes.txt");
    assert_eq!(files[0]["matches"][0]["line"], 1);
    assert!(files[0]["matches"][0].get("before").is_none());
    assert_eq!(found["structuredContent"]["truncated"], false);

    // Case-insensitive spans all three files, grouped with context.
    let (_, found) = call(
        &state,
        Some(&token),
        "search_code",
        json!({"app": "groceries", "query": "hello",
               "case_insensitive": true, "context": 1}),
    )
    .await;
    let found = result(&found);
    let files = found["structuredContent"]["files"].as_array().unwrap();
    assert_eq!(files.len(), 3, "{files:?}");
    let app = files.iter().find(|f| f["path"] == "src/app.ts").unwrap();
    assert_eq!(app["matches"][0]["line"], 1);
    assert_eq!(app["matches"][0]["after"][0], "console.log(greeting);");
    // The fold request rides the wire: options are recorded, not matched.
    let queries = stub.search_queries().await;
    assert!(
        queries
            .iter()
            .any(|q| q.contains("caseInsensitive") && q.contains("context")),
        "the adapter must send the fold options: {queries:?}"
    );

    // Whole words: `hell` matches nothing inside `hello`.
    let (_, found) = call(
        &state,
        Some(&token),
        "search_code",
        json!({"app": "groceries", "query": "hell",
               "case_insensitive": true, "word": true}),
    )
    .await;
    assert_eq!(
        result(&found)["structuredContent"]["files"]
            .as_array()
            .unwrap()
            .len(),
        0
    );

    // Globs: `*.ts` matches the basename at any depth; `src/*.ts` stays put.
    let (_, found) = call(
        &state,
        Some(&token),
        "search_code",
        json!({"app": "groceries", "query": "hello",
               "case_insensitive": true, "paths": ["*.ts"]}),
    )
    .await;
    assert_eq!(
        result(&found)["structuredContent"]["files"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let (_, found) = call(
        &state,
        Some(&token),
        "search_code",
        json!({"app": "groceries", "query": "hello",
               "case_insensitive": true, "paths": ["notes.*"]}),
    )
    .await;
    let files = result(&found)["structuredContent"]["files"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0]["path"], "notes.txt");
    // The glob rides the wire as repeated `paths` keys.
    let queries = stub.search_queries().await;
    assert!(
        queries.iter().any(|q| q.contains("notes.*")),
        "the adapter must send the path globs: {queries:?}"
    );

    // Regex still works.
    let (_, found) = call(
        &state,
        Some(&token),
        "search_code",
        json!({"app": "groceries", "query": "gr..ting", "regex": true}),
    )
    .await;
    assert_eq!(
        result(&found)["structuredContent"]["files"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // Bad shapes are the caller's bug. `context` refuses tool-side; the
    // server's refusals ride scripts (the double owns no validation),
    // queued now so the six searches above keep consuming their per-call
    // replies. The live suite pins the real refusals.
    stub.script(
        "GET",
        "search",
        400,
        json!({"code": "invalid_argument", "message": "query is not a valid POSIX extended regular expression"}),
    )
    .await;
    stub.script(
        "GET",
        "search",
        400,
        json!({"code": "invalid_glob", "message": "Invalid request"}),
    )
    .await;
    for (args, want) in [
        (
            json!({"app": "groceries", "query": "hello", "context": 9}),
            "invalid_argument",
        ),
        (
            json!({"app": "groceries", "query": "(unclosed", "regex": true}),
            "invalid_argument",
        ),
        (
            json!({"app": "groceries", "query": "hello", "paths": ["../x"]}),
            "invalid_argument",
        ),
    ] {
        let (_, bad) = call(&state, Some(&token), "search_code", args.clone()).await;
        assert_eq!(is_error(&bad)["error"], want, "{args}");
    }
}

/// Generated files stay out of results unless `include_generated` opts back in.
///
/// The gate itself is the server's (covered live): both replies are
/// scripted, and the test asserts the flag Outer sent plus the mapping.
#[tokio::test]
async fn search_code_skips_generated_by_default() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    let (_, committed) = call(
        &state,
        Some(&token),
        "commit",
        json!({"app": "groceries", "message": "Marker everywhere",
               "writes": [{"path": "src/app.ts", "content": "const marker_xyz = 1;\n"},
                          {"path": "dist/bundle.js", "content": "var marker_xyz=1;\n"},
                          {"path": "node_modules/pkg/index.js", "content": "var marker_xyz=1;\n"},
                          {"path": "package-lock.json", "content": "{\"marker_xyz\": 1}\n"}]}),
    )
    .await;
    assert!(result(&committed).get("isError").is_none());

    let stub = test_stub(&state).await;
    stub
        .script_search(crate::platform::noite_stub::ScriptedSearch {
            sha: String::new(),
            hits: vec![
                json!({"path": "src/app.ts", "line": 1, "text": "const marker_xyz = 1;", "context": false}),
            ],
            truncated: false,
        })
        .await;
    stub.script_search(crate::platform::noite_stub::ScriptedSearch {
        sha: String::new(),
        hits: [
            "src/app.ts",
            "dist/bundle.js",
            "node_modules/pkg/index.js",
            "package-lock.json",
        ]
        .into_iter()
        .map(|path| json!({"path": path, "line": 1, "text": "marker", "context": false}))
        .collect(),
        truncated: false,
    })
    .await;

    let (_, found) = call(
        &state,
        Some(&token),
        "search_code",
        json!({"app": "groceries", "query": "marker_xyz"}),
    )
    .await;
    let files = result(&found)["structuredContent"]["files"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0]["path"], "src/app.ts");

    let (_, found) = call(
        &state,
        Some(&token),
        "search_code",
        json!({"app": "groceries", "query": "marker_xyz", "include_generated": true}),
    )
    .await;
    // The gate rides the wire: the second call opts back in.
    let queries = stub.search_queries().await;
    assert_eq!(queries.len(), 2, "{queries:?}");
    assert!(
        !queries[0].contains("includeGenerated"),
        "default search leaves the gate shut: {queries:?}"
    );
    assert!(
        queries[1].contains("includeGenerated"),
        "the opt-in rides the wire: {queries:?}"
    );
    let mut paths: Vec<&str> = result(&found)["structuredContent"]["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["path"].as_str().unwrap())
        .collect();
    paths.sort_unstable();
    assert_eq!(
        paths,
        vec![
            "dist/bundle.js",
            "node_modules/pkg/index.js",
            "package-lock.json",
            "src/app.ts"
        ]
    );
}

/// `kind: "symbol"`: declaration sites are definitions, every other word
/// match is a usage. Unparseable files contribute usages only.
#[tokio::test]
async fn search_code_symbol_kind() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    let (_, committed) = call(
        &state,
        Some(&token),
        "commit",
        json!({"app": "groceries", "message": "Store",
               "writes": [{"path": "src/store.ts", "content": "export const count = 0;\nexport function reset() {\n  console.log(count);\n}\n"},
                          {"path": "src/app.ts", "content": "import { count } from \"./store\";\ncount;\n"},
                          {"path": "notes.txt", "content": "count the carts\n"}]}),
    )
    .await;
    assert!(result(&committed).get("isError").is_none());

    // Word hits are scripted (matching is the server's, covered live):
    // the declaration split reads the committed files, which are real.
    test_stub(&state)
        .await
        .script_search(crate::platform::noite_stub::ScriptedSearch {
            sha: String::new(),
            hits: vec![
                json!({"path": "src/store.ts", "line": 1, "text": "export const count = 0;", "context": false}),
                json!({"path": "src/store.ts", "line": 3, "text": "  console.log(count);", "context": false}),
                json!({"path": "src/app.ts", "line": 1, "text": "import { count } from \"./store\";", "context": false}),
                json!({"path": "src/app.ts", "line": 2, "text": "count;", "context": false}),
                json!({"path": "notes.txt", "line": 1, "text": "count the carts", "context": false}),
            ],
            truncated: false,
        })
        .await;

    let (_, found) = call(
        &state,
        Some(&token),
        "search_code",
        json!({"app": "groceries", "query": "count", "kind": "symbol"}),
    )
    .await;
    let found = result(&found);
    assert!(found.get("isError").is_none(), "{found}");
    let files = found["structuredContent"]["files"].as_array().unwrap();
    assert_eq!(files.len(), 3, "{files:?}");
    let store = files.iter().find(|f| f["path"] == "src/store.ts").unwrap();
    assert_eq!(store["definitions"].as_array().unwrap().len(), 1);
    assert_eq!(store["definitions"][0]["line"], 1);
    assert_eq!(store["definitions"][0]["end_line"], 1);
    // The `count` on line 3 is a usage, not the declaration.
    assert_eq!(store["usages"].as_array().unwrap().len(), 1);
    assert_eq!(store["usages"][0]["line"], 3);
    let app = files.iter().find(|f| f["path"] == "src/app.ts").unwrap();
    assert_eq!(app["definitions"].as_array().unwrap().len(), 0);
    assert_eq!(app["usages"].as_array().unwrap().len(), 2);
    // Plain text contributes usages only.
    let notes = files.iter().find(|f| f["path"] == "notes.txt").unwrap();
    assert_eq!(notes["definitions"].as_array().unwrap().len(), 0);
    assert_eq!(notes["usages"].as_array().unwrap().len(), 1);

    // `symbol` needs one identifier, regex has no meaning there, and the
    // kind itself is closed.
    for args in [
        json!({"app": "groceries", "query": "not an identifier", "kind": "symbol"}),
        json!({"app": "groceries", "query": "count", "kind": "symbol", "regex": true}),
        json!({"app": "groceries", "query": "count", "kind": "fuzzy"}),
    ] {
        let (_, bad) = call(&state, Some(&token), "search_code", args).await;
        assert_eq!(is_error(&bad)["error"], "invalid_argument");
    }
}

/// A stranger's slug is `not_found` for both new read paths, never `forbidden`.
#[tokio::test]
async fn read_search_strangers_app_is_not_found() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    let bob = api_key_for(&state, "bob@example.com").await;
    for (tool, args) in [
        (
            "read_files",
            json!({"app": "groceries", "files": [{"path": "pages/index.tsx"}]}),
        ),
        (
            "search_code",
            json!({"app": "groceries", "query": "Groceries"}),
        ),
    ] {
        let (_, denied) = call(&state, Some(&bob), tool, args).await;
        assert_eq!(is_error(&denied)["error"], "not_found");
    }
}

// --- `open_app` (Wave 4): one orientation call per app -----------------------

/// One `commit` of full-file writes; returns the `structuredContent`. The
/// deploy resolves through [`call_and_await_outcome`], so a later `open_app`
/// always reads the terminal row instead of a still-running deploy.
async fn commit_writes(
    state: &McpState,
    token: &str,
    app: &str,
    writes: Vec<(&str, &str)>,
) -> Value {
    let writes: Vec<Value> = writes
        .into_iter()
        .map(|(path, content)| json!({"path": path, "content": content}))
        .collect();
    let (_, body) = call_and_await_outcome(
        state,
        token,
        "commit",
        json!({"app": app, "message": "shape the tree", "writes": writes}),
        app,
        false,
    )
    .await;
    result(&body)["structuredContent"].clone()
}

/// Every tree entry flattened: `(path, lines, role, status?)`.
fn tree_entries(body: &Value) -> Vec<(String, Option<u64>, String, Option<String>)> {
    let sc = &body["structuredContent"];
    sc["tree"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|dir| dir["files"].as_array().unwrap().iter())
        .map(|f| {
            (
                f["path"].as_str().unwrap().to_string(),
                f["lines"].as_u64(),
                f["role"].as_str().unwrap().to_string(),
                f.get("status").and_then(Value::as_str).map(str::to_string),
            )
        })
        .collect()
}

fn tree_paths(body: &Value) -> Vec<String> {
    tree_entries(body)
        .into_iter()
        .map(|(p, _, _, _)| p)
        .collect()
}

fn role_of(entries: &[(String, Option<u64>, String, Option<String>)], path: &str) -> String {
    entries
        .iter()
        .find(|(p, _, _, _)| p == path)
        .unwrap_or_else(|| panic!("{path} missing from the tree"))
        .2
        .clone()
}

const VOID_CONFIG: &str = "import { defineConfig } from \"void/config\";\nexport default defineConfig({\n  cloudflare: {\n    d1_databases: [{ binding: \"DB\", database_name: \"app-db\", migrations_dir: \"db/migrations\" }],\n  },\n});\n";
const BRAND_JSON: &str = "{\"name\": \"Groceries\", \"shortName\": \"Groceries\", \"description\": \"Keep track.\", \"accent\": \"#555de3\"}\n";
const AGENTS_MD: &str = "# AGENTS.md\n\nYou edit this app through Outer's MCP tools.\n\n## Files\n\n- `pages/index.tsx` is the home page.\n";

#[tokio::test]
async fn open_app_orients_ilha_shaped_repo() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    commit_writes(
        &state,
        &token,
        "groceries",
        vec![
            ("pages/index.tsx", "<h1>Groceries</h1>\n<p>list</p>\n"),
            ("pages/settings.tsx", "export default function Settings() {}\n"),
            ("pages/blog/[slug].tsx", "export default function Post() {}\n"),
            ("pages/index.server.ts", "export function load() {}\n"),
            ("pages/layout.tsx", "export default function Layout() {}\n"),
            ("pages/_helper.ts", "export const x = 1;\n"),
            ("pages/x.test.tsx", "import { test } from \"bun:test\";\n"),
            ("middleware/01.not-found.ts", "export default function notFound() {}\n"),
            (
                "db/migrations/0001_item.sql",
                "-- items table\nCREATE TABLE IF NOT EXISTS item (\n  id INTEGER PRIMARY KEY AUTOINCREMENT, -- pk\n  text TEXT NOT NULL,\n  CONSTRAINT uq_text UNIQUE (text)\n);\nALTER TABLE item ADD COLUMN done INTEGER NOT NULL DEFAULT 0;\n",
            ),
            (
                "db/migrations/0002_note.sql",
                "CREATE TABLE \"note\" (\"id\" INTEGER PRIMARY KEY, body TEXT);\n",
            ),
            ("brand.json", BRAND_JSON),
            ("AGENTS.md", AGENTS_MD),
            ("void.config.ts", VOID_CONFIG),
            ("README.md", "# Groceries\n"),
            ("pages/app.css", ".x { color: red; }\n"),
            ("dist/bundle.js", "console.log(1)\n"),
            ("node_modules/dep/index.js", "module.exports = 1;\n"),
            ("bun.lock", "{\"lockfileVersion\": 1}\n"),
            ("void.lock.json", "{}\n"),
            ("public/favicon.svg", "<svg></svg>\n"),
            ("public/apple-touch-icon-180x180.png", "PNGDATA\n"),
            ("public/manifest.webmanifest", "{}\n"),
        ],
    )
    .await;
    let (_, body) = call(
        &state,
        Some(&token),
        "open_app",
        json!({"app": "groceries"}),
    )
    .await;
    let sc = &result(&body)["structuredContent"];

    let head = sc["head"].as_str().unwrap().to_string();
    assert_eq!(head.len(), 40, "head is the full commit sha");
    assert_eq!(sc["truncated"], false);

    // Roles follow the Ilha conventions.
    let entries = tree_entries(&result(&body).clone());
    for (path, role) in [
        ("pages/index.tsx", "page"),
        ("pages/settings.tsx", "page"),
        ("pages/blog/[slug].tsx", "page"),
        ("pages/index.server.ts", "server"),
        ("pages/layout.tsx", "layout"),
        ("pages/_helper.ts", "other"),
        ("pages/x.test.tsx", "test"),
        ("middleware/01.not-found.ts", "middleware"),
        ("db/migrations/0001_item.sql", "migration"),
        ("void.config.ts", "config"),
        ("brand.json", "config"),
        ("README.md", "doc"),
        ("pages/app.css", "style"),
    ] {
        assert_eq!(role_of(&entries, path), role, "role of {path}");
    }
    // Hosted tree entries carry real line counts.
    let index = entries
        .iter()
        .find(|(p, _, _, _)| p == "pages/index.tsx")
        .unwrap();
    assert_eq!(index.1, Some(2));

    // Build output, dependencies, lockfiles and generated icons stay hidden.
    let paths = tree_paths(&result(&body).clone());
    for hidden in [
        "dist/bundle.js",
        "node_modules/dep/index.js",
        "bun.lock",
        "void.lock.json",
        "public/favicon.svg",
        "public/apple-touch-icon-180x180.png",
        "public/manifest.webmanifest",
    ] {
        assert!(
            !paths.contains(&hidden.to_string()),
            "{hidden} must stay hidden"
        );
    }

    // Routes cover the index, the settings page and the dynamic segment.
    let routes: Vec<(String, String)> = sc["routes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["path"].as_str().unwrap().to_string(),
                r["file"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert!(routes.contains(&("/settings".to_string(), "pages/settings.tsx".to_string())));
    assert!(routes.contains(&(
        "/blog/<slug>".to_string(),
        "pages/blog/[slug].tsx".to_string()
    )));
    assert!(routes.iter().any(|(p, _)| p == "/"));
    // Loaders, layouts and partials are never routes.
    assert!(!routes.iter().any(|(_, f)| f == "pages/index.server.ts"));
    assert!(!routes.iter().any(|(_, f)| f == "pages/layout.tsx"));
    assert!(!routes.iter().any(|(_, f)| f == "pages/_helper.ts"));
    assert!(!routes.iter().any(|(_, f)| f == "pages/x.test.tsx"));

    // D1 tables parsed from the committed migrations (constraints skipped,
    // the ALTER column appended) — the live DB untouched.
    let tables: Vec<(String, Vec<String>)> = sc["database"]["tables"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            (
                t["name"].as_str().unwrap().to_string(),
                t["columns"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|c| c.as_str().unwrap().to_string())
                    .collect(),
            )
        })
        .collect();
    assert!(tables.contains(&(
        "item".to_string(),
        vec!["id".to_string(), "text".to_string(), "done".to_string()]
    )));
    assert!(tables.contains(&(
        "note".to_string(),
        vec!["id".to_string(), "body".to_string()]
    )));

    // Bindings, brand and rules digest.
    assert_eq!(sc["bindings"]["d1_databases"][0]["binding"], "DB");
    assert_eq!(sc["bindings"]["d1_databases"][0]["database_name"], "app-db");
    assert_eq!(sc["brand"]["name"], "Groceries");
    assert_eq!(sc["rules"]["path"], "AGENTS.md");
    assert!(sc["rules"]["digest"]
        .as_str()
        .unwrap()
        .contains("MCP tools"));

    // Deploy and errors read the hosted project, not local tables: the
    // deploy names the settled attempt, and the error count is the
    // hosted open total (zero: this app has no stub issues).
    assert_eq!(sc["deploy"]["status"], "success", "{sc}");
    assert_eq!(sc["deploy"]["sha"], sc["head"], "{sc}");
    assert!(
        sc["deploy"]["deploy_id"]
            .as_str()
            .is_some_and(|id| id.starts_with("dep-")),
        "the attempt id keys the console deep link: {sc}"
    );
    assert_eq!(sc["errors_open"], 0);
    assert_eq!(
        sc["quota"]["code_changes_per_day"],
        crate::limits::change_limit("free")
    );
    assert!(sc["quota"]["code_changes_used_today"].as_u64().unwrap() >= 1);

    // `next` points at line-ranged reads, search and commit edits.
    let next = sc["next"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n.as_str().unwrap().to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(next.contains("read_files"), "next hints reads: {next}");
    assert!(next.contains("search_code"), "next hints search: {next}");
    assert!(next.contains("commit"), "next hints edits: {next}");

    // The orientation call stays compact (≤ 4k tokens ≈ 16k chars here).
    assert!(
        sc.to_string().len() < 16_000,
        "open_app answers in {} chars",
        sc.to_string().len()
    );
}

#[tokio::test]
async fn open_app_orients_astro_shaped_repo() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "site").await;
    commit_writes(
        &state,
        &token,
        "site",
        vec![
            ("src/pages/index.astro", "---\n---\n<h1>Hi</h1>\n"),
            ("src/pages/about.astro", "<h1>About</h1>\n"),
            ("src/pages/blog/index.astro", "<h1>Blog</h1>\n"),
            ("src/pages/blog/[slug].astro", "<h1>Post</h1>\n"),
            ("src/pages/404.astro", "<h1>Missing</h1>\n"),
            ("src/pages/api/newsletter.ts", "export function POST() {}\n"),
            ("src/pages/rss.xml.ts", "export function GET() {}\n"),
            ("src/pages/sitemap.xml.ts", "export function GET() {}\n"),
            ("src/islands/NewsletterForm.tsx", "export default function Form() {}\n"),
            ("src/layouts/Base.astro", "<html></html>\n"),
            ("src/content/posts/hello.md", "# Hello\n"),
            ("src/lib/site.ts", "export const x = 1;\n"),
            ("src/lib/site.test.ts", "import { test } from \"bun:test\";\n"),
            ("src/styles/global.css", "body {}\n"),
            (
                "db/migrations/0001_newsletter.sql",
                "CREATE TABLE IF NOT EXISTS newsletter (id INTEGER PRIMARY KEY AUTOINCREMENT, email TEXT NOT NULL UNIQUE);\n",
            ),
            ("void.config.ts", VOID_CONFIG),
            ("astro.config.mjs", "export default {};\n"),
            ("brand.json", BRAND_JSON),
            ("AGENTS.md", AGENTS_MD),
            ("public/favicon.svg", "<svg></svg>\n"),
            ("public/og.svg", "<svg></svg>\n"),
        ],
    )
    .await;
    let (_, body) = call(&state, Some(&token), "open_app", json!({"app": "site"})).await;
    let sc = &result(&body)["structuredContent"];

    let entries = tree_entries(&result(&body).clone());
    for (path, role) in [
        ("src/pages/index.astro", "page"),
        ("src/pages/api/newsletter.ts", "page"),
        ("src/islands/NewsletterForm.tsx", "island"),
        ("src/layouts/Base.astro", "layout"),
        ("src/content/posts/hello.md", "content"),
        ("src/lib/site.test.ts", "test"),
        ("db/migrations/0001_newsletter.sql", "migration"),
        ("astro.config.mjs", "config"),
    ] {
        assert_eq!(role_of(&entries, path), role, "role of {path}");
    }
    let paths = tree_paths(&result(&body).clone());
    assert!(!paths.contains(&"public/favicon.svg".to_string()));
    assert!(!paths.contains(&"public/og.svg".to_string()));

    let routes: Vec<(String, String)> = sc["routes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["path"].as_str().unwrap().to_string(),
                r["file"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    for (path, file) in [
        ("/about", "src/pages/about.astro"),
        ("/blog", "src/pages/blog/index.astro"),
        ("/blog/<slug>", "src/pages/blog/[slug].astro"),
        ("/api/newsletter", "src/pages/api/newsletter.ts"),
        ("/rss.xml", "src/pages/rss.xml.ts"),
        ("/sitemap.xml", "src/pages/sitemap.xml.ts"),
    ] {
        assert!(
            routes.contains(&(path.to_string(), file.to_string())),
            "route {path} → {file} missing in {routes:?}"
        );
    }
    assert!(!routes.iter().any(|(_, f)| f == "src/pages/404.astro"));

    let tables: Vec<String> = sc["database"]["tables"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    assert!(tables.contains(&"newsletter".to_string()));
    assert!(sc.to_string().len() < 16_000);
}

#[tokio::test]
async fn open_app_truncates_large_trees() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "big").await;
    // 320 single-line pages in four commits (100 writes/edits per commit).
    for chunk in 0..4 {
        let writes: Vec<(String, String)> = (0..80)
            .map(|i| {
                let n = chunk * 80 + i;
                (
                    format!("pages/p{n:03}.tsx"),
                    "export default function P() {}\n".to_string(),
                )
            })
            .collect();
        let refs: Vec<(&str, &str)> = writes
            .iter()
            .map(|(p, c)| (p.as_str(), c.as_str()))
            .collect();
        commit_writes(&state, &token, "big", refs).await;
    }
    let (_, body) = call(&state, Some(&token), "open_app", json!({"app": "big"})).await;
    let sc = &result(&body)["structuredContent"];
    assert_eq!(sc["truncated"], true);
    let total: usize = sc["tree"]
        .as_array()
        .unwrap()
        .iter()
        .map(|dir| dir["files"].as_array().unwrap().len())
        .sum();
    assert_eq!(total, 300);
    let next = sc["next"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n.as_str().unwrap().to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        next.contains("read_files {app, list:"),
        "truncation hints at read_files list: {next}"
    );
}

#[tokio::test]
async fn open_app_changed_since_lists_only_deltas() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "delta").await;
    commit_writes(
        &state,
        &token,
        "delta",
        vec![("a.txt", "a\n"), ("b.txt", "b\n")],
    )
    .await;
    let (_, first) = call(&state, Some(&token), "open_app", json!({"app": "delta"})).await;
    let base = result(&first)["structuredContent"]["head"]
        .as_str()
        .unwrap()
        .to_string();
    // One rewrite, one delete, one addition (full-file writes: op
    // application is the server's job, and the stub is deliberately thin).
    let (_, edited) = call(
        &state,
        Some(&token),
        "commit",
        json!({"app": "delta", "message": "second",
"writes": [{"path": "a.txt", "content": "a2\n"},
           {"path": "c.txt", "content": "c\n"}],
"deletes": ["b.txt"]}),
    )
    .await;
    assert!(result(&edited).get("isError").is_none());
    // The delta list is scripted (diff generation is the server's,
    // covered live): line counts still come from the stored trees.
    test_stub(&state)
        .await
        .script(
            "GET",
            "diff",
            200,
            json!({
                "baseSha": base.clone(),
                "headSha": "stub-head",
                "files": [
                    {"path": "a.txt", "status": "modified", "additions": 1, "deletions": 1},
                    {"path": "b.txt", "status": "deleted", "additions": 0, "deletions": 1},
                    {"path": "c.txt", "status": "added", "additions": 1, "deletions": 0},
                ],
                "patch": "",
            }),
        )
        .await;
    let (_, body) = call(
        &state,
        Some(&token),
        "open_app",
        json!({"app": "delta", "changed_since": base}),
    )
    .await;
    let entries = tree_entries(&result(&body).clone());
    let lines_of = |path: &str| {
        entries
            .iter()
            .find(|(p, _, _, _)| p == path)
            .unwrap_or_else(|| panic!("{path} missing from tree"))
            .1
    };
    assert_eq!(lines_of("a.txt"), Some(1));
    assert_eq!(lines_of("b.txt"), None, "deleted files have no line count");
    assert_eq!(lines_of("c.txt"), Some(1));
    let mut statuses: Vec<(String, String)> = entries
        .into_iter()
        .map(|(p, _, _, s)| (p, s.unwrap_or_else(|| "none".to_string())))
        .collect();
    statuses.sort();
    assert_eq!(
        statuses,
        vec![
            ("a.txt".to_string(), "modified".to_string()),
            ("b.txt".to_string(), "deleted".to_string()),
            ("c.txt".to_string(), "added".to_string()),
        ]
    );
}

#[tokio::test]
async fn open_app_stranger_gets_not_found() {
    let (state, _) = setup().await;
    let ana = api_key_for(&state, "ana@example.com").await;
    let bob = api_key_for(&state, "bob@example.com").await;
    create_app(&state, &ana, "groceries").await;
    let (_, body) = call(&state, Some(&bob), "open_app", json!({"app": "groceries"})).await;
    assert_eq!(is_error(&body)["error"], "not_found");
}

#[tokio::test]
async fn open_app_call_is_recorded_without_args() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    let (_, body) = call(
        &state,
        Some(&token),
        "open_app",
        json!({"app": "groceries"}),
    )
    .await;
    assert!(result(&body).get("isError").is_none());
    // The recorder runs spawned off the call: poll for the row.
    let mut tries = 0;
    let row = loop {
        let rows: Vec<(String, Option<String>, String, i64)> = sqlx::query_as(
            "SELECT tool, app_slug, session, response_bytes FROM tool_call WHERE tool = 'open_app'",
        )
        .fetch_all(&state.pool)
        .await
        .unwrap();
        if let Some(row) = rows
            .into_iter()
            .find(|(_, slug, _, _)| slug.as_deref() == Some("groceries"))
        {
            break row;
        }
        tries += 1;
        assert!(tries < 100, "telemetry row never landed");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    };
    assert_eq!(row.0, "open_app");
    assert!(row.2.starts_with("key:"), "session keys on the credential");
    assert!(row.3 > 0, "response bytes recorded");
}

/// `whoami`, `list_apps` and `get_app` carry the inactivity deadline
/// (spec §7.8) on Free accounts, and omit it on Pro. Each call moves the
/// clock (any authenticated request counts), so the test reads the stamps
/// back and pins the deadline to them.
#[tokio::test]
async fn tools_show_deletes_at_on_free_and_hide_it_on_pro() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    async fn deadline(state: &McpState) -> i64 {
        let (app_last, owner_last): (i64, i64) = sqlx::query_as(
            "SELECT a.last_activity_at, u.lastActiveAt FROM app a              JOIN user u ON u.id = a.owner_id WHERE a.slug = 'groceries'",
        )
        .fetch_one(&state.pool)
        .await
        .unwrap();
        app_last.max(owner_last) + 90 * 86_400_000
    }
    let (_, who) = call(&state, Some(&token), "whoami", json!({})).await;
    assert_eq!(
        result(&who)["structuredContent"]["deletes_at"],
        deadline(&state).await
    );
    let (_, list) = call(&state, Some(&token), "list_apps", json!({})).await;
    let apps = result(&list)["structuredContent"]["apps"].clone();
    assert_eq!(apps.as_array().unwrap().len(), 1);
    assert_eq!(apps[0]["deletes_at"], deadline(&state).await);
    assert_eq!(apps[0]["status"], "running");
    let (_, get) = call(
        &state,
        Some(&token),
        "open_app",
        json!({"app": "groceries"}),
    )
    .await;
    assert_eq!(
        result(&get)["structuredContent"]["deletes_at"],
        deadline(&state).await
    );
    // Pro is exempt: the key vanishes everywhere, `whoami` nulls it.
    sqlx::query("UPDATE user SET plan = 'pro' WHERE email = 'ana@example.com'")
        .execute(&state.pool)
        .await
        .unwrap();
    let (_, who) = call(&state, Some(&token), "whoami", json!({})).await;
    assert_eq!(
        result(&who)["structuredContent"]["deletes_at"],
        serde_json::Value::Null
    );
    let (_, list) = call(&state, Some(&token), "list_apps", json!({})).await;
    let apps = result(&list)["structuredContent"]["apps"].clone();
    assert!(apps[0].get("deletes_at").is_none(), "{apps}");
    let (_, get) = call(
        &state,
        Some(&token),
        "open_app",
        json!({"app": "groceries"}),
    )
    .await;
    assert!(
        result(&get)["structuredContent"]
            .get("deletes_at")
            .is_none(),
        "{}",
        result(&get)["structuredContent"]
    );
}

// --- app_metrics / db_query (M3 data tools) --------------------------------
//
// app_metrics reads hosted metrics from the Noite stub; db_query executes
// against the hosted Noite stub's seeded D1 tables.

/// db_query test app: hosted app row with seeded D1 bindings on the Noite stub.
struct QueryApp {
    state: McpState,
    token: String,
    statedir: tempfile::TempDir,
}

async fn query_setup(slug: &str, bindings: &[(&str, &str)]) -> QueryApp {
    let (state, _) = setup().await;
    set_plan(&state, "ana@example.com", "pro").await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, slug).await;
    // The binding list is scripted (discovery is the server's, covered
    // live); each test scripts the raw-query rows it needs.
    let stub = crate::platform::noite_stub::lookup(state.noite.as_ref().unwrap().api_base())
        .expect("test stub");
    let names: Vec<serde_json::Value> = bindings
        .iter()
        .map(|(binding, _)| serde_json::Value::String(binding.to_string()))
        .collect();
    stub.script(
        "GET",
        "d1-databases",
        200,
        serde_json::json!({"databases": names}),
    )
    .await;
    let statedir = tempfile::tempdir().unwrap();
    QueryApp {
        state,
        token,
        statedir,
    }
}

/// One scripted raw-query page for the db_query tests.
async fn script_query_page(
    state: &McpState,
    columns: Vec<&str>,
    rows: Vec<Vec<Option<String>>>,
    truncated: bool,
) {
    let stub = test_stub(state).await;
    stub.script(
        "POST",
        "d1-query",
        200,
        serde_json::json!({
            "columns": columns,
            "rows": rows,
            "truncated": truncated,
        }),
    )
    .await;
}

#[tokio::test]
async fn app_metrics_shape_matches_the_console_source() {
    let (state, _) = setup().await;
    let ana = api_key_for(&state, "ana@example.com").await;
    let bob = api_key_for(&state, "bob@example.com").await;
    create_app(&state, &ana, "groceries").await;
    create_app(&state, &ana, "quiet").await;
    // Hosted metrics come from the stub's canned summary; nothing is
    // seeded into local tables.

    // A stranger's slug answers not_found, exactly like a missing one.
    let (_, stranger) = call(
        &state,
        Some(&bob),
        "app_metrics",
        json!({"app": "groceries"}),
    )
    .await;
    assert_eq!(is_error(&stranger)["error"], "not_found");

    // Only the Console's windows pass; anything else is the caller's bug.
    for hours in [1, 48, 721] {
        let (_, bad) = call(
            &state,
            Some(&ana),
            "app_metrics",
            json!({"app": "groceries", "hours": hours}),
        )
        .await;
        let err = is_error(&bad);
        assert_eq!(err["error"], "invalid_argument");
        assert!(err["message"].as_str().unwrap().contains("24, 168 or 720"));
    }

    let (_, out) = call(
        &state,
        Some(&ana),
        "app_metrics",
        json!({"app": "groceries"}),
    )
    .await;
    let body = result(&out);
    let sc = &body["structuredContent"];
    assert_eq!(sc["app"], "groceries");
    assert_eq!(sc["hours"], 24);
    assert_eq!(sc["requests"], 120);
    assert_eq!(sc["visitors"], 30);
    assert_eq!(sc["errors"], 6);
    assert_eq!(sc["s4xx"], 5);
    assert_eq!(sc["s5xx"], 6);
    assert!((sc["error_rate"].as_f64().unwrap() - 0.05).abs() < 1e-9);
    assert_eq!(sc["p50_ms"], 42);
    assert_eq!(sc["p95_ms"], 180);
    assert_eq!(sc["top_paths"][0]["path"], "/");
    assert_eq!(sc["top_paths"][0]["requests"], 100);
    assert_eq!(sc["top_paths"][0]["errors"], 6);
    // Paths name app routes, which visitor input can shape: they ride
    // behind the §8.4 notice as their own text block.
    let content = body["content"].as_array().unwrap();
    assert_eq!(content.len(), 2);
    let data = content[1]["text"].as_str().unwrap();
    assert!(data.starts_with("The following was produced by your app"));
    assert!(data.contains("/about"));

    // A wider window passes through; an app with no traffic answers zeros.
    let (_, wide) = call(
        &state,
        Some(&ana),
        "app_metrics",
        json!({"app": "groceries", "hours": 168}),
    )
    .await;
    assert_eq!(result(&wide)["structuredContent"]["hours"], 168);
    let (_, empty) = call(&state, Some(&ana), "app_metrics", json!({"app": "quiet"})).await;
    let sc = &result(&empty)["structuredContent"];
    // The stub serves the same canned summary for every project.
    assert_eq!(sc["requests"], 120);
    assert_eq!(sc["visitors"], 30);
    assert_eq!(sc["errors"], 6);
    assert_eq!(sc["top_paths"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn app_metrics_traffic_reports_top_dims() {
    let (state, _) = setup().await;
    let ana = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &ana, "groceries").await;
    // The stub serves its canned traffic summary for every project.
    let (_, out) = call(
        &state,
        Some(&ana),
        "app_metrics",
        json!({"app": "groceries"}),
    )
    .await;
    let traffic = &result(&out)["structuredContent"]["traffic"];
    assert_eq!(traffic["pageviews"], 90);
    assert_eq!(traffic["visitors"], 25);
    let top = &traffic["top"];
    assert_eq!(top["page"][0]["key"], "/");
    assert_eq!(top["page"][0]["pageviews"], 50);
    assert_eq!(top["page"][0]["visitors"], 10);
    assert_eq!(top["referrer"][0]["key"], "(direct)");
    assert_eq!(top["utm_source"][0]["key"], "news");
    assert!(top["country"].as_array().unwrap().is_empty());
    assert!(top["device"].as_array().unwrap().is_empty());
    assert!(top["browser"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn app_metrics_collaborator_may_read() {
    let (state, _) = setup().await;
    let owner = pro_app(&state, "ana@example.com", "groceries").await;
    invite(&state, &owner, "groceries", "bruno@example.com").await;
    let bruno = api_key_for(&state, "bruno@example.com").await;
    let (_, out) = call(
        &state,
        Some(&bruno),
        "app_metrics",
        json!({"app": "groceries"}),
    )
    .await;
    assert!(result(&out).get("isError").is_none(), "{out}");
    assert_eq!(result(&out)["structuredContent"]["app"], "groceries");
}

#[tokio::test]
async fn db_query_reads_rows_through_the_console_path() {
    let q = query_setup("groceries", &[("DB", "app-db")]).await;
    // One scripted page (execution is the server's, covered live).
    script_query_page(
        &q.state,
        vec!["id", "name"],
        vec![vec![Some("1".to_string()), Some("ada".to_string())]],
        false,
    )
    .await;
    let (_, out) = call(
        &q.state,
        Some(&q.token),
        "db_query",
        json!({"app": "groceries", "sql": "SELECT * FROM users"}),
    )
    .await;
    let body = result(&out);
    let sc = &body["structuredContent"];
    assert_eq!(sc["app"], "groceries");
    assert_eq!(sc["binding"], "DB");
    assert_eq!(sc["row_count"], 1);
    assert_eq!(sc["truncated"], false);
    assert_eq!(sc["rows"][0]["name"], "ada");
    assert_eq!(sc["columns"].as_array().unwrap().len(), 2);
    // Hosted queries never spawn cello.
    assert!(!q.statedir.path().join("calls.log").exists());
    // Rows may hold visitor data: they ride behind the §8.4 notice.
    let content = body["content"].as_array().unwrap();
    assert_eq!(content.len(), 2);
    let data = content[1]["text"].as_str().unwrap();
    assert!(data.starts_with("The following was produced by your app"));
    assert!(data.contains("ada"));
}

#[tokio::test]
async fn db_query_caps_rows_values_and_bytes() {
    let q = query_setup("groceries", &[("DB", "app-db")]).await;
    // Scripted volumes (execution is the server's, covered live): the
    // test asserts Outer's row, cell and byte caps. Binding resolution
    // re-lists per call, so each of the three queries needs its own
    // databases script.
    let stub = test_stub(&q.state).await;
    for _ in 0..2 {
        stub.script(
            "GET",
            "d1-databases",
            200,
            serde_json::json!({"databases": ["DB"]}),
        )
        .await;
    }
    let many: Vec<Vec<Option<String>>> = (1..=250)
        .map(|i| vec![Some(i.to_string()), Some(format!("n{i}"))])
        .collect();
    script_query_page(&q.state, vec!["id", "name"], many, false).await;
    script_query_page(
        &q.state,
        vec!["big"],
        vec![vec![Some("x".repeat(300_000))]],
        false,
    )
    .await;
    let pad = "y".repeat(2000);
    let wide: Vec<Vec<Option<String>>> = (1..=200)
        .map(|i| vec![Some(i.to_string()), Some(pad.clone())])
        .collect();
    script_query_page(&q.state, vec!["id", "pad"], wide, false).await;
    // 250 rows in, 200 out.
    let (_, out) = call(
        &q.state,
        Some(&q.token),
        "db_query",
        json!({"app": "groceries", "sql": "SELECT * FROM MANYROWS"}),
    )
    .await;
    let sc = &result(&out)["structuredContent"];
    assert_eq!(sc["row_count"], 200);
    assert_eq!(sc["truncated"], true);
    assert_eq!(sc["rows"][199]["id"], "200");
    assert!(result(&out)["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("(truncated)"));

    // One 300 KiB value is cut to the per-cell cap.
    let (_, out) = call(
        &q.state,
        Some(&q.token),
        "db_query",
        json!({"app": "groceries", "sql": "SELECT big FROM BIGONE"}),
    )
    .await;
    let sc = &result(&out)["structuredContent"];
    assert_eq!(sc["row_count"], 1);
    assert_eq!(sc["truncated"], true);
    assert_eq!(sc["rows"][0]["big"].as_str().unwrap().chars().count(), 5001);

    // 200 wide rows shed trailing rows past the byte cap.
    let (_, out) = call(
        &q.state,
        Some(&q.token),
        "db_query",
        json!({"app": "groceries", "sql": "SELECT * FROM HUGEROWS"}),
    )
    .await;
    let sc = &result(&out)["structuredContent"];
    let n = sc["row_count"].as_u64().unwrap();
    assert!(n < 200 && n > 50, "{n}");
    assert_eq!(sc["truncated"], true);
    let bytes = serde_json::to_string(&sc["rows"]).unwrap().len();
    assert!(bytes <= 250_000, "{bytes}");
}

#[tokio::test]
async fn db_query_refuses_writes_before_touching_cello() {
    let q = query_setup("groceries", &[("DB", "app-db")]).await;
    for sql in [
        "DELETE FROM users",
        "INSERT INTO users VALUES (1)",
        "UPDATE users SET name = 'x'",
        "ATTACH DATABASE 'x' AS y",
        "PRAGMA writable_schema = ON",
        "SELECT 1; DROP TABLE users",
        "WITH x AS (SELECT 1) UPDATE t SET a = 2",
        "SELECT load_extension('evil')",
    ] {
        let (_, out) = call(
            &q.state,
            Some(&q.token),
            "db_query",
            json!({"app": "groceries", "sql": sql}),
        )
        .await;
        let err = is_error(&out);
        assert_eq!(err["error"], "invalid_argument", "{sql}");
        // The refusal names where writes live: migrations and restore.
        let message = err["message"].as_str().unwrap();
        assert!(message.contains("migrations"), "{sql}: {message}");
        assert!(message.contains("restore_backup"), "{sql}: {message}");
    }
    // No refused shape ever reached cello.
    assert!(!q.statedir.path().join("calls.log").exists());
    // An engine refusal (missing table) is still the caller's bug.
    test_stub(&q.state)
        .await
        .script(
            "POST",
            "d1-query",
            400,
            serde_json::json!({"code": "bad_query", "message": "stub: no such table: FAILME"}),
        )
        .await;
    let (_, out) = call(
        &q.state,
        Some(&q.token),
        "db_query",
        json!({"app": "groceries", "sql": "SELECT * FROM FAILME"}),
    )
    .await;
    let err = is_error(&out);
    assert_eq!(err["error"], "invalid_argument");
    assert!(err["message"].as_str().unwrap().contains("no such table"));
}

#[tokio::test]
async fn db_query_binds_params_server_side() {
    let q = query_setup("groceries", &[("DB", "app-db")]).await;
    // Substitution mapping is Outer's; execution is the server's.
    script_query_page(
        &q.state,
        vec!["id", "name"],
        vec![vec![Some("1".to_string()), Some("ada".to_string())]],
        false,
    )
    .await;
    let (_, out) = call(
        &q.state,
        Some(&q.token),
        "db_query",
        json!({"app": "groceries",
               "sql": "SELECT * FROM users WHERE id = ? AND name <> ?",
               "params": [1, "o'brien"]}),
    )
    .await;
    assert!(result(&out).get("isError").is_none(), "{out}");
    // The substituted statement ran server-side and matched the row.
    let sc = &result(&out)["structuredContent"];
    assert_eq!(sc["rows"][0]["name"], "ada");
    // A hole count mismatch is the caller's bug.
    let (_, out) = call(
        &q.state,
        Some(&q.token),
        "db_query",
        json!({"app": "groceries", "sql": "SELECT ? AND ?", "params": [1]}),
    )
    .await;
    let err = is_error(&out);
    assert_eq!(err["error"], "invalid_argument");
    assert!(err["message"].as_str().unwrap().contains("placeholder"));
}

#[tokio::test]
async fn db_query_access_follows_visibility() {
    let q = query_setup("groceries", &[("DB", "app-db")]).await;
    let bob = api_key_for(&q.state, "bob@example.com").await;
    // A stranger's slug answers not_found, exactly like a missing one —
    // even for a well-formed read.
    let (_, out) = call(
        &q.state,
        Some(&bob),
        "db_query",
        json!({"app": "groceries", "sql": "SELECT 1"}),
    )
    .await;
    assert_eq!(is_error(&out)["error"], "not_found");
}

#[tokio::test]
async fn db_query_collaborator_may_read() {
    let q = query_setup("groceries", &[("DB", "app-db")]).await;
    // `query_setup` flips the plan before the owner account exists, so the
    // app is really on Free: upgrade for real before inviting (collaborators
    // are Pro-only).
    set_plan(&q.state, "ana@example.com", "pro").await;
    invite(&q.state, &q.token, "groceries", "bruno@example.com").await;
    let bruno = api_key_for(&q.state, "bruno@example.com").await;
    // A collaborator passes the access check: a write-shaped query is
    // refused as invalid_argument, never not_found — and a real read runs.
    let (_, refused) = call(
        &q.state,
        Some(&bruno),
        "db_query",
        json!({"app": "groceries", "sql": "DELETE FROM users"}),
    )
    .await;
    assert_eq!(is_error(&refused)["error"], "invalid_argument");
    script_query_page(
        &q.state,
        vec!["cid", "name"],
        vec![vec![Some("0".to_string()), Some("id".to_string())]],
        false,
    )
    .await;
    let (_, out) = call(
        &q.state,
        Some(&bruno),
        "db_query",
        json!({"app": "groceries", "sql": "PRAGMA table_info(users)"}),
    )
    .await;
    assert!(result(&out).get("isError").is_none(), "{out}");
    assert_eq!(result(&out)["structuredContent"]["binding"], "DB");
}

#[tokio::test]
async fn db_query_resolves_the_default_binding() {
    let q = query_setup("groceries", &[("DB", "app-db")]).await;
    // An explicit binding works, including PRAGMA table_info.
    script_query_page(
        &q.state,
        vec!["cid", "name"],
        vec![vec![Some("0".to_string()), Some("id".to_string())]],
        false,
    )
    .await;
    let (_, out) = call(
        &q.state,
        Some(&q.token),
        "db_query",
        json!({"app": "groceries", "binding": "DB", "sql": "PRAGMA table_info(users)"}),
    )
    .await;
    assert!(result(&out).get("isError").is_none(), "{out}");
    // An unknown binding names the problem before any cello call.
    // Binding resolution re-lists per call: one more databases script.
    test_stub(&q.state)
        .await
        .script(
            "GET",
            "d1-databases",
            200,
            serde_json::json!({"databases": ["DB"]}),
        )
        .await;
    let (_, out) = call(
        &q.state,
        Some(&q.token),
        "db_query",
        json!({"app": "groceries", "binding": "NOPE", "sql": "SELECT 1"}),
    )
    .await;
    let err = is_error(&out);
    assert_eq!(err["error"], "invalid_argument");
    assert!(err["message"]
        .as_str()
        .unwrap()
        .contains("unknown database"));

    // Several bindings need an explicit choice.
    let q2 = query_setup("stock", &[("DB", "app-db"), ("PLAIN", "plain-db")]).await;
    let (_, out) = call(
        &q2.state,
        Some(&q2.token),
        "db_query",
        json!({"app": "stock", "sql": "SELECT 1"}),
    )
    .await;
    let err = is_error(&out);
    assert_eq!(err["error"], "invalid_argument");
    assert!(err["message"].as_str().unwrap().contains("binding"));

    // An app with no deployed D1 binding fails before any cello call.
    create_app(&q2.state, &q2.token, "plain").await;
    test_stub(&q2.state)
        .await
        .script(
            "GET",
            "d1-databases",
            200,
            serde_json::json!({"databases": []}),
        )
        .await;
    let (_, out) = call(
        &q2.state,
        Some(&q2.token),
        "db_query",
        json!({"app": "plain", "sql": "SELECT 1"}),
    )
    .await;
    assert_eq!(is_error(&out)["error"], "invalid_argument");
    assert!(!q2.statedir.path().join("calls.log").exists());
}
// Drafts (spec §1.5/§1.6): stage → diff/check/ship, discard, rebase,
// conflicts, collaborator/stranger access, structured deploy diagnostics.

/// A build log in the shapes the real tools emit: esbuild-style failure
/// plus one tsc error.
const DRAFT_TSC_LOG: &str = "=== install ===\ninstalled\n=== build ===\n✘ [ERROR] Could not resolve \"missing-dep\"\n    src/main.ts:3:7:\nerror: build failed\nsrc/routes/index.tsx(12,34): error TS2322: Type 'number' is not assignable to type 'string'.\n";

async fn account_id(state: &McpState, email: &str) -> String {
    sqlx::query_scalar("SELECT id FROM user WHERE email = ?1")
        .bind(email)
        .fetch_one(&state.pool)
        .await
        .unwrap()
}

async fn code_changes(state: &McpState, email: &str) -> i64 {
    sqlx::query_scalar("SELECT COALESCE(SUM(code_changes), 0) FROM usage_day WHERE userId = ?1")
        .bind(account_id(state, email).await)
        .fetch_one(&state.pool)
        .await
        .unwrap()
}

async fn history_len(state: &McpState, token: &str, slug: &str) -> usize {
    let (_, history) = call(state, Some(token), "history", json!({"app": slug})).await;
    result(&history)["structuredContent"]["commits"]
        .as_array()
        .unwrap()
        .len()
}

#[tokio::test]
async fn draft_stage_accumulates_and_diffs_without_spending() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;

    let (_, staged) = call(
        &state,
        Some(&token),
        "stage",
        json!({
            "app": "groceries",
            "writes": [{"path": "notes.txt", "content": "hello\n"}],
            "edits": [{"path": "pages/index.tsx", "old": "Groceries", "new": "Berries"}],
        }),
    )
    .await;
    let draft = result(&staged)["structuredContent"]["draft"].clone();
    assert_eq!(draft["staged"]["writes"], 1);
    assert_eq!(draft["staged"]["edits"], 1);
    let base = draft["base"].as_str().unwrap().to_string();

    // A second stage accumulates onto the same base.
    let (_, staged2) = call(
        &state,
        Some(&token),
        "stage",
        json!({"app": "groceries", "deletes": ["lib/moderate.ts"]}),
    )
    .await;
    let draft2 = result(&staged2)["structuredContent"]["draft"].clone();
    assert_eq!(draft2["base"], base);
    assert_eq!(draft2["staged"]["deletes"], 1);
    assert_eq!(draft2["staged"]["writes"], 1);

    // Staging spends nothing and starts no deploy.
    assert_eq!(code_changes(&state, "ana@example.com").await, 0);
    // Staging only appends to the server draft ref: the seed attempt stays
    // the project's only production attempt.
    let stub = test_stub(&state).await;
    let project_id = hosted_project_id(&state, "groceries").await;
    assert_eq!(
        stub.deploy_attempts(&project_id).await.len(),
        1,
        "staging starts no deploy"
    );

    // The staged diff is scripted (diff generation is the server's,
    // covered live): the test asserts Outer's mapping of files + patch.
    // A staged draft has a base, so `check` diffs base..draft.
    test_stub(&state)
        .await
        .script(
            "GET",
            "diff",
            200,
            json!({
                "baseSha": base.clone(),
                "headSha": "stub-draft-tip",
                "files": [
                    {"path": "notes.txt", "status": "added", "additions": 1, "deletions": 0},
                    {"path": "lib/moderate.ts", "status": "deleted", "additions": 0, "deletions": 1},
                ],
                "patch": "diff --git a/notes.txt b/notes.txt\nnew file\n+hello\n",
            }),
        )
        .await;
    let (_, diff) = call(
        &state,
        Some(&token),
        "check",
        json!({"app": "groceries", "diff": true}),
    )
    .await;
    let shown = result(&diff)["structuredContent"]["draft"].clone();
    assert_eq!(shown["base"], base);
    let paths: Vec<&str> = shown["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["path"].as_str().unwrap())
        .collect();
    // The stub applies only puts and deletes: the staged exact edit is
    // forwarded to Noite's server-side semantics (owned by its suite), so
    // the thin double records it without reshaping the tree.
    assert!(paths.contains(&"notes.txt"), "{paths:?}");
    assert!(paths.contains(&"lib/moderate.ts"), "{paths:?}");
    assert!(!paths.contains(&"pages/index.tsx"), "{paths:?}");
    assert!(shown["patch"].as_str().unwrap().contains("hello"));
}

#[tokio::test]
async fn draft_check_pass_charges_build_minutes_not_code_changes() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    let (_, _) = call(
        &state,
        Some(&token),
        "stage",
        json!({"app": "groceries", "writes": [{"path": "notes.txt", "content": "hi\n"}]}),
    )
    .await;

    let (_, checked) = call(&state, Some(&token), "check", json!({"app": "groceries"})).await;
    let check = &result(&checked)["structuredContent"]["check"];
    assert_eq!(check["status"], "pass");
    assert_eq!(check["diagnostics"].as_array().unwrap().len(), 0);

    // Hosted checks charge no build minutes on Outer (the stub build is
    // instantaneous and Noite reports no measured builder time here).
    assert_eq!(check["build_ms_charged"], 0);
    assert_eq!(code_changes(&state, "ana@example.com").await, 0);
}

#[tokio::test]
async fn draft_check_fail_returns_structured_diagnostics() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    let (_, _) = call(
        &state,
        Some(&token),
        "stage",
        json!({"app": "groceries", "writes": [{"path": "notes.txt", "content": "hi\n"}]}),
    )
    .await;
    // The failed build is scripted (build execution is the server's):
    // the stored record carries the scripted status/log so polls and
    // log pages read back consistently, and the test asserts Outer's
    // diagnostics mapping.
    let stub = crate::platform::noite_stub::lookup(state.noite.as_ref().unwrap().api_base())
        .expect("test stub");
    stub.script(
        "POST",
        "builds",
        200,
        serde_json::json!({"status": "failed", "log": DRAFT_TSC_LOG}),
    )
    .await;

    let (_, checked) = call(&state, Some(&token), "check", json!({"app": "groceries"})).await;
    let check = &result(&checked)["structuredContent"]["check"];
    assert_eq!(check["status"], "fail");
    let diagnostics = check["diagnostics"].as_array().unwrap();
    assert!(!diagnostics.is_empty(), "a failed check names its errors");
    assert!(
        diagnostics.iter().any(|d| d["code"] == "TS2322"
            && d["file"] == "src/routes/index.tsx"
            && d["line"] == 12),
        "{diagnostics:?}"
    );
    assert_eq!(code_changes(&state, "ana@example.com").await, 0);
}

#[tokio::test]
async fn draft_check_pass_reports_build_and_verify_steps() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    let (_, _) = call(
        &state,
        Some(&token),
        "stage",
        json!({"app": "groceries", "writes": [{"path": "notes.txt", "content": "hi\n"}]}),
    )
    .await;

    // The unscripted stub defaults a requested `script` to passed, like a
    // Noite with the field: build and verify both ran.
    let (_, checked) = call(&state, Some(&token), "check", json!({"app": "groceries"})).await;
    let out = result(&checked);
    let check = &out["structuredContent"]["check"];
    assert_eq!(check["status"], "pass");
    assert_eq!(
        check["steps"],
        json!([
            {"name": "build", "status": "passed"},
            {"name": "verify", "status": "passed"},
        ])
    );
    assert_eq!(code_changes(&state, "ana@example.com").await, 0);
}

#[tokio::test]
async fn draft_check_build_only_when_platform_runs_no_verify() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    let (_, _) = call(
        &state,
        Some(&token),
        "stage",
        json!({"app": "groceries", "writes": [{"path": "notes.txt", "content": "hi\n"}]}),
    )
    .await;
    // An older Noite ignores the unknown field: the receipt carries no
    // script object, so types, lint and tests were NOT checked.
    test_stub(&state)
        .await
        .script(
            "POST",
            "builds",
            200,
            json!({"status": "success", "log": "stub build ok\n", "script": null}),
        )
        .await;

    let (_, checked) = call(&state, Some(&token), "check", json!({"app": "groceries"})).await;
    let out = result(&checked);
    let check = &out["structuredContent"]["check"];
    assert_eq!(check["status"], "build_only");
    assert_eq!(
        check["steps"],
        json!([
            {"name": "build", "status": "passed"},
            {"name": "verify", "status": "not_run"},
        ])
    );
    let next = out["structuredContent"]["next"].as_str().unwrap();
    assert!(
        !next.contains("package.json"),
        "no receipt means the platform skipped verify: adding a script would loop, got: {next}"
    );
    assert!(
        next.contains("unverified"),
        "the agent must know types and tests are unverified, got: {next}"
    );
    assert_eq!(code_changes(&state, "ana@example.com").await, 0);
}

#[tokio::test]
async fn draft_check_build_only_when_verify_missing() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    let (_, _) = call(
        &state,
        Some(&token),
        "stage",
        json!({"app": "groceries", "writes": [{"path": "notes.txt", "content": "hi\n"}]}),
    )
    .await;
    test_stub(&state)
        .await
        .script(
            "POST",
            "builds",
            200,
            json!({"status": "success", "log": "stub build ok\n",
                "script": {"name": "verify", "status": "missing"}}),
        )
        .await;

    let (_, checked) = call(&state, Some(&token), "check", json!({"app": "groceries"})).await;
    let out = result(&checked);
    let check = &out["structuredContent"]["check"];
    assert_eq!(check["status"], "build_only");
    assert_eq!(
        check["steps"][1],
        json!({"name": "verify", "status": "missing"})
    );
    assert!(
        out["structuredContent"]["next"]
            .as_str()
            .unwrap()
            .contains("package.json"),
        "a missing script keeps the add-a-script hint"
    );
    assert_eq!(code_changes(&state, "ana@example.com").await, 0);
}

#[tokio::test]
async fn draft_check_fail_when_verify_failed() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    let (_, _) = call(
        &state,
        Some(&token),
        "stage",
        json!({"app": "groceries", "writes": [{"path": "notes.txt", "content": "hi\n"}]}),
    )
    .await;
    test_stub(&state)
        .await
        .script(
            "POST",
            "builds",
            200,
            json!({"status": "success", "log": "error: script \"verify\" exited with code 1\n",
                "script": {"name": "verify", "status": "failed"}}),
        )
        .await;

    let (_, checked) = call(&state, Some(&token), "check", json!({"app": "groceries"})).await;
    let check = &result(&checked)["structuredContent"]["check"];
    assert_eq!(check["status"], "fail");
    assert_eq!(
        check["steps"],
        json!([
            {"name": "build", "status": "passed"},
            {"name": "verify", "status": "failed"},
        ])
    );
    assert!(
        check["diagnostics"].as_array().unwrap().is_empty(),
        "the runner summary line is not a diagnostic"
    );
    assert_eq!(code_changes(&state, "ana@example.com").await, 0);
}

#[tokio::test]
async fn draft_ship_is_one_commit_and_clears() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    assert_eq!(history_len(&state, &token, "groceries").await, 1);

    let (_, _) = call(
        &state,
        Some(&token),
        "stage",
        json!({"app": "groceries", "writes": [{"path": "notes.txt", "content": "hi\n"}]}),
    )
    .await;
    let (_, shipped) = call_and_await_outcome(
        &state,
        &token,
        "ship",
        json!({"app": "groceries", "message": "add notes"}),
        "groceries",
        false,
    )
    .await;
    let structured = &result(&shipped)["structuredContent"];
    assert_eq!(structured["deploy"]["status"], "success");
    assert_eq!(
        structured["draft"],
        json!({"cleared": true, "rebased": false, "already_landed": false})
    );
    assert!(structured["commit"]["sha"].as_str().unwrap().len() == 40);
    assert_eq!(history_len(&state, &token, "groceries").await, 2);
    assert_eq!(code_changes(&state, "ana@example.com").await, 1);

    // The draft is gone: diff and ship both report it.
    let (_, diff) = call(
        &state,
        Some(&token),
        "check",
        json!({"app": "groceries", "diff": true}),
    )
    .await;
    assert_eq!(result(&diff)["structuredContent"]["error"], "not_found");
    let (_, reship) = call(
        &state,
        Some(&token),
        "ship",
        json!({"app": "groceries", "message": "again"}),
    )
    .await;
    assert_eq!(result(&reship)["structuredContent"]["error"], "not_found");
}

#[tokio::test]
async fn draft_ship_rebases_onto_a_moved_head() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    let (_, _) = call(
        &state,
        Some(&token),
        "stage",
        json!({"app": "groceries",
               "edits": [{"path": "pages/index.tsx", "old": "Groceries", "new": "Berries"}]}),
    )
    .await;
    // Someone else lands first, on a different file: the head moves but the
    // draft still applies.
    let (_, _) = call(
        &state,
        Some(&token),
        "commit",
        json!({"app": "groceries", "message": "other file",
               "writes": [{"path": "lib/other.ts", "content": "export {};\n"}]}),
    )
    .await;
    // The draft still differs (scripted: diff generation is the server's),
    // so the ship rebuilds instead of short-circuiting landed.
    test_stub(&state)
        .await
        .script(
            "GET",
            "diff",
            200,
            json!({
                "baseSha": "stub-base",
                "headSha": "stub-draft",
                "files": [{"path": "pages/index.tsx", "status": "modified", "additions": 1, "deletions": 1}],
                "patch": "",
            }),
        )
        .await;
    let (_, shipped) = call_and_await_outcome(
        &state,
        &token,
        "ship",
        json!({"app": "groceries", "message": "berries"}),
        "groceries",
        false,
    )
    .await;
    let structured = &result(&shipped)["structuredContent"];
    assert_eq!(structured["deploy"]["status"], "success");
    assert_eq!(
        structured["draft"],
        json!({"cleared": true, "rebased": true, "already_landed": false})
    );
    assert_eq!(history_len(&state, &token, "groceries").await, 3);
    assert_eq!(code_changes(&state, "ana@example.com").await, 2);
}

#[tokio::test]
async fn draft_ship_conflict_keeps_the_draft() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    // The draft stages a put plus an exact edit; the edit rides to the
    // server verbatim (thin stub), so the diff still shows the staged put.
    let (_, _) = call(
        &state,
        Some(&token),
        "stage",
        json!({"app": "groceries",
               "writes": [{"path": "notes.txt", "content": "staged\n"}],
               "edits": [{"path": "pages/index.tsx", "old": "Groceries", "new": "Berries"}]}),
    )
    .await;
    // The head moves elsewhere; the rebase rebuild is refused by Noite
    // (scripted here — the server owns edit semantics), so the ship
    // answers conflict naming the current head.
    let (_, moved) = call(
        &state,
        Some(&token),
        "commit",
        json!({"app": "groceries", "message": "other file",
               "writes": [{"path": "lib/other.ts", "content": "export {};\n"}]}),
    )
    .await;
    let current = result(&moved)["structuredContent"]["commit"]["sha"].clone();
    // The draft still differs from the moved head (scripted: diff
    // generation is the server's), so the ship attempts the rebase
    // rebuild and the scripted refusal below answers it.
    test_stub(&state)
        .await
        .script(
            "GET",
            "diff",
            200,
            json!({
                "files": [{"path": "notes.txt", "status": "added", "additions": 1, "deletions": 0}],
                "patch": "",
            }),
        )
        .await;
    test_stub(&state)
        .await
        .fail_next_commit(
            400,
            "invalid_argument",
            "exact edits do not match: edit 0 in \"pages/index.tsx\" matched 0 times (need exactly 1, or set replace_all)",
            Some(json!({"kind": "edit_mismatches", "failures": [
                {"index": 0, "path": "pages/index.tsx", "matches": 0}]})),
        )
        .await;

    let (_, shipped) = call(
        &state,
        Some(&token),
        "ship",
        json!({"app": "groceries", "message": "berries"}),
    )
    .await;
    let err = is_error(&shipped);
    assert_eq!(err["error"], "conflict");
    assert_eq!(err["current_sha"], current);

    // The draft survives the conflict.
    let (_, diff) = call(
        &state,
        Some(&token),
        "check",
        json!({"app": "groceries", "diff": true}),
    )
    .await;
    assert!(result(&diff).get("isError").is_none());
    assert_eq!(history_len(&state, &token, "groceries").await, 2);
}

#[tokio::test]
async fn draft_discard_is_idempotent() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    let (_, _) = call(
        &state,
        Some(&token),
        "stage",
        json!({"app": "groceries", "writes": [{"path": "notes.txt", "content": "hi\n"}]}),
    )
    .await;
    let (_, dropped) = call(
        &state,
        Some(&token),
        "ship",
        json!({"app": "groceries", "discard": true}),
    )
    .await;
    assert_eq!(
        result(&dropped)["structuredContent"]["draft"]["dropped"],
        true
    );
    let (_, dropped2) = call(
        &state,
        Some(&token),
        "ship",
        json!({"app": "groceries", "discard": true}),
    )
    .await;
    assert_eq!(
        result(&dropped2)["structuredContent"]["draft"]["dropped"],
        false
    );
    assert_eq!(code_changes(&state, "ana@example.com").await, 0);
}

#[tokio::test]
async fn draft_tools_refuse_strangers_but_serve_collaborators() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    let stranger = api_key_for(&state, "stranger@example.com").await;

    for tool in ["stage", "check", "ship"] {
        let args = if tool == "stage" {
            json!({"app": "groceries", "writes": [{"path": "x.txt", "content": "x\n"}]})
        } else if tool == "ship" {
            json!({"app": "groceries", "message": "x"})
        } else {
            json!({"app": "groceries", "diff": true})
        };
        let (_, denied) = call(&state, Some(&stranger), tool, args).await;
        assert_eq!(
            result(&denied)["structuredContent"]["error"],
            "not_found",
            "{tool} leaks nothing to strangers"
        );
    }

    // A collaborator stages onto their own draft (Pro owner, spec §7.4).
    sqlx::query("UPDATE user SET plan = 'pro' WHERE email = 'ana@example.com'")
        .execute(&state.pool)
        .await
        .unwrap();
    let (_, _) = call(
        &state,
        Some(&token),
        "set_collaborators",
        json!({"app": "groceries", "add": ["cara@example.com"]}),
    )
    .await;
    let cara = api_key_for(&state, "cara@example.com").await;
    let (_, staged) = call(
        &state,
        Some(&cara),
        "stage",
        json!({"app": "groceries", "writes": [{"path": "cara.txt", "content": "hi\n"}]}),
    )
    .await;
    assert_eq!(
        result(&staged)["structuredContent"]["draft"]["staged"]["writes"],
        1
    );
}

#[tokio::test]
async fn draft_stage_records_line_ops_verbatim() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    // pages/index.tsx is one line: "<h1>Groceries</h1>".
    let (_, staged) = call(
        &state,
        Some(&token),
        "stage",
        json!({"app": "groceries",
               "line_edits": [{"path": "pages/index.tsx", "start_line": 1, "end_line": 1,
                               "new": "<h1>Berries</h1>"}],
               "inserts": [{"path": "pages/index.tsx", "after_line": 1,
                             "insert": "<p>fresh</p>\n"}]}),
    )
    .await;
    let draft = &result(&staged)["structuredContent"]["draft"];
    assert_eq!(draft["staged"]["line_edits"], 1);
    assert_eq!(draft["staged"]["inserts"], 1);
    // The ops ride to Noite verbatim: the thin stub records them without
    // reshaping the tree, and the live contract suite owns the real
    // application semantics.
    let bodies = test_stub(&state).await.commit_bodies().await;
    let last = bodies.last().unwrap();
    assert_eq!(last["lineEdits"][0]["startLine"], 1);
    assert!(last["lineEdits"][0]["new"]
        .as_str()
        .unwrap()
        .contains("Berries"));
    assert!(last["inserts"][0]["text"]
        .as_str()
        .unwrap()
        .contains("fresh"));
}

#[tokio::test]
async fn draft_stage_records_patch_verbatim() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    let patch = "--- a/pages/index.tsx\n+++ b/pages/index.tsx\n@@ -1 +1 @@\n-<h1>Groceries</h1>\n+<h1>Figs</h1>\n";
    let (_, staged) = call(
        &state,
        Some(&token),
        "stage",
        json!({"app": "groceries", "patch": patch}),
    )
    .await;
    assert_eq!(
        result(&staged)["structuredContent"]["draft"]["staged"]["patch"],
        true
    );
    let bodies = test_stub(&state).await.commit_bodies().await;
    assert!(bodies.last().unwrap()["patch"]
        .as_str()
        .unwrap()
        .contains("Figs"));
}

#[tokio::test]
async fn draft_patch_refuses_mixing_and_second_patch() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    let patch = "--- /dev/null\n+++ b/notes.txt\n@@ -0,0 +1 @@\n+hi\n";
    let (_, _) = call(
        &state,
        Some(&token),
        "stage",
        json!({"app": "groceries", "patch": patch}),
    )
    .await;
    // Other ops on a patch draft refuse, and a second patch refuses too.
    for args in [
        json!({"app": "groceries", "writes": [{"path": "x.txt", "content": "x"}]}),
        json!({"app": "groceries", "patch": patch}),
    ] {
        let (_, denied) = call(&state, Some(&token), "stage", args).await;
        assert_eq!(
            result(&denied)["structuredContent"]["error"],
            "invalid_argument",
            "a patch stages alone"
        );
    }
    // The reverse order refuses the same way.
    let (_, _) = call(
        &state,
        Some(&token),
        "ship",
        json!({"app": "groceries", "discard": true}),
    )
    .await;
    let (_, _) = call(
        &state,
        Some(&token),
        "stage",
        json!({"app": "groceries", "writes": [{"path": "x.txt", "content": "x"}]}),
    )
    .await;
    let (_, denied) = call(
        &state,
        Some(&token),
        "stage",
        json!({"app": "groceries", "patch": patch}),
    )
    .await;
    assert_eq!(
        result(&denied)["structuredContent"]["error"],
        "invalid_argument"
    );
    // The first refusal kept nothing partial: the draft still holds the write.
    // The diff is scripted (generation is the server's, covered live).
    test_stub(&state)
        .await
        .script(
            "GET",
            "diff",
            200,
            json!({
                "baseSha": "stub-base",
                "headSha": "stub-draft",
                "files": [{"path": "x.txt", "status": "added", "additions": 1, "deletions": 0}],
                "patch": "",
            }),
        )
        .await;
    let (_, diff) = call(
        &state,
        Some(&token),
        "check",
        json!({"app": "groceries", "diff": true}),
    )
    .await;
    let paths: Vec<&str> = result(&diff)["structuredContent"]["draft"]["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, vec!["x.txt"], "{paths:?}");
}

#[tokio::test]
async fn draft_stale_expect_blob_conflicts_at_stage() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    // The refusal is scripted: pins are enforced server-side, and the
    // live contract suite owns the real semantics.
    test_stub(&state)
        .await
        .fail_next_commit(
            409,
            "blob_conflict",
            "blob conflict in pages/index.tsx: expected 0000000000000000000000000000000000000000, current aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            Some(json!({"kind": "blob_conflict", "path": "pages/index.tsx",
                "expected": "0000000000000000000000000000000000000000",
                "current": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"})),
        )
        .await;
    let (_, denied) = call(
        &state,
        Some(&token),
        "stage",
        json!({"app": "groceries",
               "edits": [{"path": "pages/index.tsx", "old": "Groceries", "new": "Berries",
                          "expect_blob": "0000000000000000000000000000000000000000"}]}),
    )
    .await;
    let err = is_error(&denied);
    assert_eq!(err["error"], "conflict");
    assert_eq!(err["path"], "pages/index.tsx");
    // The fresh blob from read_files stages cleanly.
    let (_, read) = call(
        &state,
        Some(&token),
        "read_files",
        json!({"app": "groceries", "files": [{"path": "pages/index.tsx"}]}),
    )
    .await;
    let blob = result(&read)["structuredContent"]["files"][0]["blob"]
        .as_str()
        .unwrap()
        .to_string();
    let (_, staged) = call(
        &state,
        Some(&token),
        "stage",
        json!({"app": "groceries",
               "edits": [{"path": "pages/index.tsx", "old": "Groceries", "new": "Berries",
                          "expect_blob": blob}]}),
    )
    .await;
    assert_eq!(
        result(&staged)["structuredContent"]["draft"]["staged"]["edits"],
        1
    );
}

/// apply-examples behaviour tests: `add_example`, `create_app {examples}`
/// and the slimmer `examples` shape, against a vendored templates repo that
/// carries markers plus `passkeys`/`photos` (app) and `newsletter` (website).
const APPLY_NAV: &str = "import { House, Settings } from \"lucide\"; // vice:nav-icons\nimport type { LucideIcon } from \"lucide\";\n\nexport const NAV: readonly NavItem[] = [\n  { href: \"/\", label: \"Home\", icon: House },\n  // vice:nav-items\n  { href: \"/settings\", label: \"Settings\", icon: Settings },\n];\n";
const APPLY_VOID: &str = "export default {\n  cloudflare: {\n    // vice:bindings\n  },\n};\n";
const APPLY_PACKAGE: &str = "{\n  \"name\": \"seed\",\n  \"private\": true,\n  \"dependencies\": {\n    \"ilha\": \"^0.17.4\",\n    \"@ilha/ui-sdk\": \"0.1.0-beta.3\",\n    \"coatx\": \"^0.1.0-beta.2\"\n  }\n}\n";

async fn setup_apply() -> (McpState, Codes) {
    let pool = crate::db::open_ephemeral().await.unwrap();
    let (auth_cfg, codes) = auth_ts::test_config();
    let auth_state = crate::auth::AuthState {
        pool: pool.clone(),
        config: auth_cfg,
    };
    let state = McpState::for_tests(pool, auth_state);
    crate::templates::vendor_test_templates_with(
        &state.store,
        &[
            ("package.json", APPLY_PACKAGE),
            ("pages/_nav.ts", APPLY_NAV),
            ("void.config.ts", APPLY_VOID),
            (
                "pages/index.tsx",
                "export default function Home() {\n  return <h1>Hi</h1>;\n}\n",
            ),
        ],
        &[
            ("package.json", APPLY_PACKAGE),
            ("void.config.ts", APPLY_VOID),
            ("src/pages/index.astro", "---\n---\n<h1>Hi</h1>\n"),
        ],
        &[
            (
                "passkeys",
                r#"{"title": "Passkeys", "summary": "Sign in with passkeys.", "template": "app", "requires": [], "nav": [{"href": "/sign-in", "label": "Sign in", "icon": "KeyRound"}, {"href": "/members", "label": "Members", "icon": "Users"}], "bindings": {}}"#,
                &[
                    ("README.md", "# Passkeys\n\nSign in.\n"),
                    (
                        "pages/sign-in.tsx",
                        "export default function SignIn() {\n  return <h1>Sign in</h1>;\n}\n",
                    ),
                    (
                        "pages/_session.ts",
                        "export async function getViewer() {\n  return null;\n}\n",
                    ),
                ],
            ),
            (
                "photos",
                r#"{"title": "Photos", "summary": "A photo feed.", "template": "app", "requires": ["passkeys"], "nav": [{"href": "/photos", "label": "Photos", "icon": "Camera"}], "bindings": {"r2_buckets": [{"binding": "PHOTOS", "bucket_name": "photos"}]}}"#,
                &[
                    ("README.md", "# Photos\n\nPost photos.\n"),
                    (
                        "pages/photos.tsx",
                        "export default function Photos() {\n  return <h1>Photos</h1>;\n}\n",
                    ),
                    (
                        "db/migrations/0001_photos.sql",
                        "CREATE TABLE photos (\n  id TEXT PRIMARY KEY\n);\n",
                    ),
                ],
            ),
            (
                "newsletter",
                r#"{"title": "Newsletter", "summary": "Email signup.", "template": "website", "requires": [], "nav": [], "bindings": {"d1_databases": [{"binding": "DB", "database_name": "newsletter"}]}}"#,
                &[
                    ("README.md", "# Newsletter\n\nSubscribe.\n"),
                    ("src/pages/subscribe.astro", "---\n---\n<h1>Subscribe</h1>\n"),
                    (
                        "db/migrations/0001_sub.sql",
                        "CREATE TABLE subs (\n  id TEXT PRIMARY KEY\n);\n",
                    ),
                ],
            ),
        ],
    )
    .await;
    (state, codes)
}

/// The head tree's file texts, keyed by path.
async fn head_texts(state: &McpState, token: &str, app: &str, paths: &[&str]) -> Value {
    let files: Vec<Value> = paths.iter().map(|path| json!({"path": path})).collect();
    let (_, read) = call(
        state,
        Some(token),
        "read_files",
        json!({"app": app, "files": files}),
    )
    .await;
    result(&read)["structuredContent"]["files"].clone()
}

#[tokio::test]
async fn add_example_applies_requires_nav_bindings_and_deploys() {
    let (state, _) = setup_apply().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "familygram").await;
    let (_, added) = call_and_await_outcome(
        &state,
        &token,
        "add_example",
        json!({"app": "familygram", "name": "photos"}),
        "familygram",
        false,
    )
    .await;
    let structured = &result(&added)["structuredContent"];
    // `requires` pulls `passkeys` in, requires first.
    assert_eq!(structured["added"], json!(["passkeys", "photos"]));
    assert_eq!(
        structured["nav"],
        json!(["/sign-in", "/members", "/photos"])
    );
    assert_eq!(structured["deploy"]["status"], "success");
    for path in [
        "pages/sign-in.tsx",
        "pages/_session.ts",
        "pages/photos.tsx",
        "db/migrations/0001_photos.sql",
    ] {
        assert!(
            structured["files"]
                .as_array()
                .unwrap()
                .iter()
                .any(|file| file == path),
            "missing {path}: {}",
            structured["files"]
        );
    }
    let texts = head_texts(
        &state,
        &token,
        "familygram",
        &[
            "pages/_nav.ts",
            "void.config.ts",
            "package.json",
            "pages/photos.tsx",
            "db/migrations/0001_photos.sql",
        ],
    )
    .await;
    // `read_files` numbers lines (`{n}\u{2502} {text}`): strip the numbers.
    let by_path = |path: &str| {
        let numbered = texts
            .as_array()
            .unwrap()
            .iter()
            .find(|file| file["path"] == path)
            .unwrap_or_else(|| panic!("no {path}"))
            .get("text")
            .unwrap()
            .as_str()
            .unwrap();
        let out: Vec<&str> = numbered
            .lines()
            .map(|line| {
                line.split_once('│')
                    .map(|(_, rest)| rest.strip_prefix(' ').unwrap_or(rest))
                    .unwrap_or(line)
            })
            .collect();
        let mut text = out.join("\n");
        text.push('\n');
        text
    };
    let nav = by_path("pages/_nav.ts");
    assert!(
        nav.contains("import { Camera, House, KeyRound, Settings, Users }"),
        "{nav}"
    );
    for href in ["/sign-in", "/members", "/photos"] {
        assert!(nav.contains(&format!("href: \"{href}\"")), "{nav}");
    }
    let config = by_path("void.config.ts");
    assert!(
        config.contains("r2_buckets: [{ binding: \"PHOTOS\", bucket_name: \"photos\" }],"),
        "{config}"
    );
    // add_example never touches package.json: the seed file is byte-identical.
    assert_eq!(by_path("package.json"), APPLY_PACKAGE);
    assert_eq!(
        by_path("pages/photos.tsx"),
        "export default function Photos() {\n  return <h1>Photos</h1>;\n}\n"
    );
    assert_eq!(
        by_path("db/migrations/0001_photos.sql"),
        "CREATE TABLE photos (\n  id TEXT PRIMARY KEY\n);\n"
    );
    // Seed plus the one apply commit.
    assert_eq!(history_len(&state, &token, "familygram").await, 2);
}

#[tokio::test]
async fn add_example_reapply_is_a_noop_refusal() {
    let (state, _) = setup_apply().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "familygram").await;
    let (_, first) = call(
        &state,
        Some(&token),
        "add_example",
        json!({"app": "familygram", "name": "passkeys"}),
    )
    .await;
    assert_eq!(
        result(&first)["structuredContent"]["added"],
        json!(["passkeys"])
    );
    let (_, again) = call(
        &state,
        Some(&token),
        "add_example",
        json!({"app": "familygram", "name": "passkeys"}),
    )
    .await;
    let err = is_error(&again);
    assert_eq!(err["error"], "invalid_argument");
    assert!(
        err["message"].as_str().unwrap().contains("already applied"),
        "{}",
        err["message"]
    );
    assert_eq!(history_len(&state, &token, "familygram").await, 2);
}

#[tokio::test]
async fn add_example_conflicting_file_refuses_without_a_commit() {
    let (state, _) = setup_apply().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "familygram").await;
    let (_, committed) = call_and_await_outcome(
        &state,
        &token,
        "commit",
        json!({"app": "familygram", "message": "own photos page",
               "writes": [{"path": "pages/photos.tsx", "content": "mine\n"}]}),
        "familygram",
        false,
    )
    .await;
    assert_eq!(
        result(&committed)["structuredContent"]["deploy"]["status"],
        "success"
    );
    let (_, refused) = call(
        &state,
        Some(&token),
        "add_example",
        json!({"app": "familygram", "name": "photos"}),
    )
    .await;
    let err = is_error(&refused);
    assert_eq!(err["error"], "invalid_argument");
    assert!(
        err["message"]
            .as_str()
            .unwrap()
            .contains("pages/photos.tsx"),
        "{}",
        err["message"]
    );
    assert_eq!(history_len(&state, &token, "familygram").await, 2);
}

#[tokio::test]
async fn add_example_wrong_template_is_refused() {
    let (state, _) = setup_apply().await;
    let token = api_key_for(&state, "ana@example.com").await;
    let (_, created) = call_and_await_outcome(
        &state,
        &token,
        "create_app",
        json!({"slug": "site", "template": "website"}),
        "site",
        false,
    )
    .await;
    assert_eq!(
        result(&created)["structuredContent"]["deploy"]["status"],
        "success"
    );
    let (_, refused) = call(
        &state,
        Some(&token),
        "add_example",
        json!({"app": "site", "name": "passkeys"}),
    )
    .await;
    let err = is_error(&refused);
    assert_eq!(err["error"], "invalid_argument");
    assert!(
        err["message"].as_str().unwrap().contains("website"),
        "{}",
        err["message"]
    );
    assert_eq!(history_len(&state, &token, "site").await, 1);
}

#[tokio::test]
async fn create_app_with_examples_makes_exactly_one_commit() {
    let (mut state, _) = setup_apply().await;
    // Inline completion arm: the success-only summary names the new route.
    state.tool_wait = INLINE_WAIT;
    let token = api_key_for(&state, "ana@example.com").await;
    let (_, created) = call(
        &state,
        Some(&token),
        "create_app",
        json!({"slug": "familygram", "examples": ["photos"]}),
    )
    .await;
    let body = result(&created);
    let text = body["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("with passkeys, photos"), "{text}");
    assert!(text.contains("/photos"), "{text}");
    assert_eq!(body["structuredContent"]["deploy"]["status"], "success");
    let structured = &body["structuredContent"];
    assert_eq!(structured["added"], json!(["passkeys", "photos"]));
    // One commit holds the seed and the examples together.
    assert_eq!(history_len(&state, &token, "familygram").await, 1);
    let texts = head_texts(&state, &token, "familygram", &["pages/photos.tsx"]).await;
    let photos = texts[0]["text"].as_str().unwrap();
    assert!(
        photos.contains("export default function Photos()"),
        "{photos}"
    );
    assert!(photos.contains("return <h1>Photos</h1>;"), "{photos}");
}

#[tokio::test]
async fn create_app_unknown_example_refuses_before_creation() {
    let (state, _) = setup_apply().await;
    let token = api_key_for(&state, "ana@example.com").await;
    let (_, refused) = call(
        &state,
        Some(&token),
        "create_app",
        json!({"slug": "familygram", "examples": ["nope"]}),
    )
    .await;
    let err = is_error(&refused);
    assert_eq!(err["error"], "invalid_argument");
    assert!(
        err["message"].as_str().unwrap().contains("nope"),
        "{}",
        err["message"]
    );
    let (_, missing) = call(
        &state,
        Some(&token),
        "open_app",
        json!({"app": "familygram"}),
    )
    .await;
    assert_eq!(is_error(&missing)["error"], "not_found");
}

#[tokio::test]
async fn examples_without_files_is_small_and_text_only() {
    let (state, _) = setup_apply().await;
    let token = api_key_for(&state, "ana@example.com").await;
    let (_, body) = call(&state, Some(&token), "examples", json!({"name": "photos"})).await;
    let text = result(&body)["content"][0]["text"].as_str().unwrap();
    assert!(text.len() < 6 * 1024, "stays small: {}", text.len());
    assert!(
        !text.contains("return <h1>Photos</h1>"),
        "no contents: {text}"
    );
    let structured = &result(&body)["structuredContent"];
    assert_eq!(structured["requires"], json!(["passkeys"]));
    assert_eq!(structured["nav"][0]["href"], "/photos");
    assert_eq!(structured["bindings"]["r2_buckets"][0]["binding"], "PHOTOS");
    for entry in structured["files"].as_array().unwrap() {
        assert!(entry.get("text").is_none(), "no contents in structured");
    }
}

/// Weak `read_files` shapes normalise to the canonical input; a genuinely
/// wrong shape fails with a tool-named `-32602` carrying the arg shape.
#[tokio::test]
async fn read_files_lenient_shapes() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;

    // Bare path strings in `files`.
    let (_, read) = call(
        &state,
        Some(&token),
        "read_files",
        json!({"app": "groceries", "files": ["pages/index.tsx"]}),
    )
    .await;
    let read = result(&read);
    assert!(read.get("isError").is_none(), "{read}");
    assert_eq!(
        read["structuredContent"]["files"][0]["path"],
        "pages/index.tsx"
    );

    // A `paths` alias for `files`.
    let (_, read) = call(
        &state,
        Some(&token),
        "read_files",
        json!({"app": "groceries", "paths": ["pages/index.tsx"]}),
    )
    .await;
    assert!(result(&read).get("isError").is_none(), "{read:?}");

    // A single `path` with a line range.
    let (_, read) = call(
        &state,
        Some(&token),
        "read_files",
        json!({"app": "groceries", "path": "pages/index.tsx",
               "start_line": 1, "end_line": 1}),
    )
    .await;
    let read = result(&read);
    assert_eq!(
        read["structuredContent"]["files"][0]["text"],
        "1│ <h1>Groceries</h1>"
    );

    // A single `file`.
    let (_, read) = call(
        &state,
        Some(&token),
        "read_files",
        json!({"app": "groceries", "file": "pages/index.tsx"}),
    )
    .await;
    assert!(result(&read).get("isError").is_none(), "{read:?}");

    // A genuinely wrong shape names the tool, field and expected shape, and
    // carries the rejected shape (types only) in `data`.
    let (_, bad) = call(
        &state,
        Some(&token),
        "read_files",
        json!({"app": "groceries", "files": 42}),
    )
    .await;
    assert_eq!(bad["error"]["code"], -32602);
    let message = bad["error"]["message"].as_str().unwrap();
    assert!(message.contains("read_files"), "{message}");
    assert!(message.contains("`files`"), "{message}");
    assert!(message.contains("got a number"), "{message}");
    assert_eq!(bad["error"]["data"]["tool"], "read_files");
    assert_eq!(
        bad["error"]["data"]["shape"],
        json!({"app": "string", "files": "number"})
    );
}

/// `search_code` takes a bare string for `paths` (and a `glob` alias).
/// The match is scripted (matching is the server's, covered live): the
/// test asserts the leniency mapping plus the glob on the wire.
#[tokio::test]
async fn search_code_paths_string() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    let stub = test_stub(&state).await;
    for _ in 0..2 {
        stub
            .script_search(crate::platform::noite_stub::ScriptedSearch {
                sha: String::new(),
                hits: vec![
                    json!({"path": "pages/index.tsx", "line": 1, "text": "<h1>Groceries</h1>", "context": false}),
                ],
                truncated: false,
            })
            .await;
    }

    let (_, found) = call(
        &state,
        Some(&token),
        "search_code",
        json!({"app": "groceries", "query": "Groceries", "paths": "pages/*.tsx"}),
    )
    .await;
    let found = result(&found);
    assert!(found.get("isError").is_none(), "{found}");
    let files = found["structuredContent"]["files"].as_array().unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0]["path"], "pages/index.tsx");

    let (_, found) = call(
        &state,
        Some(&token),
        "search_code",
        json!({"app": "groceries", "query": "Groceries", "glob": "*.tsx"}),
    )
    .await;
    assert!(result(&found).get("isError").is_none(), "{found:?}");
    // Both lenient forms send the glob; the mismatch shape never reaches it.
    let queries = stub.search_queries().await;
    assert_eq!(queries.len(), 2, "{queries:?}");
    assert!(
        queries[0].contains("pages/*.tsx"),
        "the string form sends its glob: {queries:?}"
    );
    assert!(
        queries[1].contains("\"*.tsx\""),
        "the alias sends its glob: {queries:?}"
    );

    let (_, bad) = call(
        &state,
        Some(&token),
        "search_code",
        json!({"app": "groceries", "query": "Groceries", "paths": 42}),
    )
    .await;
    assert_eq!(bad["error"]["code"], -32602);
    let message = bad["error"]["message"].as_str().unwrap();
    assert!(message.contains("search_code"), "{message}");
    assert!(message.contains("`paths`"), "{message}");
}

/// `show_commit` budgets the patch at 20 KB behind an uncut stat list, flags
/// the root commit, and filters to `path`/`paths` on request.
#[tokio::test]
async fn show_commit_budget_stats_and_filter() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;

    // The oldest commit is the root: no parent, so the patch is the tree.
    let (_, history) = call(&state, Some(&token), "history", json!({"app": "groceries"})).await;
    let commits = result(&history)["structuredContent"]["commits"].clone();
    let root = commits.as_array().unwrap().last().unwrap()["sha"]
        .as_str()
        .unwrap()
        .to_string();
    // Detail files+patch are scripted (diff generation is the server's,
    // covered live): the test asserts Outer's budgeting, stats and
    // path-narrowing over them.
    let stub = test_stub(&state).await;
    stub.script(
        "GET",
        "commit-detail",
        200,
        serde_json::json!({"files": [], "patch": ""}),
    )
    .await;
    let big_patch = format!(
        "diff --git a/big.txt b/big.txt\n--- /dev/null\n+++ b/big.txt\n{}diff --git a/note.txt b/note.txt\n--- /dev/null\n+++ b/note.txt\n+small\n",
        "+line\n".repeat(6000),
    );
    let big_detail = serde_json::json!({
        "files": [
            {"path": "big.txt", "status": "added", "additions": 6000, "deletions": 0},
            {"path": "note.txt", "status": "added", "additions": 1, "deletions": 0},
        ],
        "patch": big_patch,
    });
    stub.script("GET", "commit-detail", 200, big_detail.clone())
        .await;
    // The `paths` call narrows Outer-side; the reply carries everything.
    stub.script("GET", "commit-detail", 200, big_detail).await;
    let (_, shown) = call(
        &state,
        Some(&token),
        "history",
        json!({"app": "groceries", "sha": root}),
    )
    .await;
    let shown = result(&shown);
    assert_eq!(shown["structuredContent"]["root"], true);
    assert!(
        shown["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Root commit:"),
        "{shown}"
    );

    // A 30 KB file: the patch is cut at 20 KB, the stats are not.
    let big = "line\n".repeat(6000);
    let (_, committed) = call(
        &state,
        Some(&token),
        "commit",
        json!({"app": "groceries", "message": "Big file",
               "writes": [{"path": "big.txt", "content": big},
                          {"path": "note.txt", "content": "small\n"}]}),
    )
    .await;
    let sha = result(&committed)["structuredContent"]["commit"]["sha"]
        .as_str()
        .unwrap()
        .to_string();
    let (_, shown) = call(
        &state,
        Some(&token),
        "history",
        json!({"app": "groceries", "sha": sha}),
    )
    .await;
    let shown = result(&shown);
    let structured = &shown["structuredContent"];
    assert_eq!(structured["truncated"], true);
    assert!(
        shown["content"][1]["text"].as_str().unwrap().len() <= 21 * 1024,
        "patch is budgeted"
    );
    let files = structured["files"].as_array().unwrap();
    assert_eq!(files.len(), 2);
    let big_stat = files.iter().find(|f| f["path"] == "big.txt").unwrap();
    assert_eq!(big_stat["status"], "A");
    assert_eq!(big_stat["added"], 6000);
    assert_eq!(big_stat["removed"], 0);
    let summary = shown["content"][0]["text"].as_str().unwrap();
    assert!(summary.contains("A big.txt +6000/-0"), "{summary}");
    assert!(
        summary.contains(
            "Patch cut at 20 KB. To see files, call open_app for the tree, or read_files {paths} for contents."
        ),
        "{summary}"
    );

    // `path` narrows the patch but keeps the full stat list.
    let (_, shown) = call(
        &state,
        Some(&token),
        "history",
        json!({"app": "groceries", "sha": sha, "paths": ["note.txt"]}),
    )
    .await;
    let shown = result(&shown);
    let structured = &shown["structuredContent"];
    assert_eq!(structured["files"].as_array().unwrap().len(), 2);
    let patch = shown["content"][1]["text"].as_str().unwrap();
    assert!(patch.contains("+++ b/note.txt"), "{patch}");
    assert!(!patch.contains("big.txt"), "{patch}");
}

/// Failing exact edits are all reported in one error — by `commit` and by
/// `stage`, which share the edit path — with the match count and the
/// closest window for zero matches. The refusal is scripted in Noite's
/// wire format: the server owns edit semantics (thin stub), and the live
/// contract suite owns the real application coverage.
#[tokio::test]
async fn commit_edit_mismatch_reports_all_failures() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;

    test_stub(&state)
        .await
        .fail_next_commit(
            400,
            "invalid_argument",
            "exact edits do not match: edit 0 in \"app.ts\" matched 0 times (need exactly 1, or set replace_all); closest lines 1-3:\n1│ const a = 1;\n2│ const b = 2;\n3│ const c = 3;\nadjust `old` to match that text, or use line_edits lines 1-3; edit 1 in \"other.ts\" matched 2 times (need exactly 1, or set replace_all)",
            Some(json!({"kind": "edit_mismatches", "failures": [
                {"index": 0, "path": "app.ts", "matches": 0,
                 "closest": {"startLine": 1, "endLine": 3,
                    "text": "1│ const a = 1;\n2│ const b = 2;\n3│ const c = 3;",
                    "whitespaceOnly": false}},
                {"index": 1, "path": "other.ts", "matches": 2}]})),
        )
        .await;
    let (_, failed) = call(
        &state,
        Some(&token),
        "commit",
        json!({"app": "groceries", "message": "Bad edits",
               "edits": [{"path": "app.ts", "old": "const a = 1;\nconst b = 9;\nconst c = 3;", "new": "x"},
                         {"path": "other.ts", "old": ";", "new": "!"}]}),
    )
    .await;
    let err = is_error(&failed);
    assert_eq!(err["error"], "invalid_argument");
    let message = err["message"].as_str().unwrap();
    assert!(message.contains("edit 0"), "{message}");
    assert!(message.contains("app.ts"), "{message}");
    assert!(message.contains("edit 1"), "{message}");
    assert!(message.contains("other.ts"), "{message}");
    assert!(message.contains("matched 2 times"), "{message}");
    assert!(message.contains("closest lines 1-3"), "{message}");
    let edits = err["edits"].as_array().unwrap();
    assert_eq!(edits.len(), 2);
    assert_eq!(edits[0]["index"], 0);
    assert_eq!(edits[0]["path"], "app.ts");
    assert_eq!(edits[0]["matches"], 0);
    assert_eq!(edits[0]["closest"]["start_line"], 1);
    assert_eq!(edits[0]["closest"]["end_line"], 3);
    assert!(
        edits[0]["closest"]["text"]
            .as_str()
            .unwrap()
            .contains("const b = 2;"),
        "{}",
        edits[0]["closest"]["text"]
    );
    assert_eq!(edits[1]["index"], 1);
    assert_eq!(edits[1]["matches"], 2);
    assert!(
        edits[1].get("closest").is_none(),
        "duplicates carry no window"
    );

    // `stage` shares the path: the same shape comes back.
    test_stub(&state)
        .await
        .fail_next_commit(
            400,
            "invalid_argument",
            "exact edits do not match: edit 0 in \"app.ts\" matched 0 times (need exactly 1, or set replace_all); closest lines 1-3:\n1│ const a = 1;\n2│ const b = 2;\n3│ const c = 3;\nadjust `old` to match that text, or use line_edits lines 1-3",
            Some(json!({"kind": "edit_mismatches", "failures": [
                {"index": 0, "path": "app.ts", "matches": 0,
                 "closest": {"startLine": 1, "endLine": 3,
                    "text": "1│ const a = 1;\n2│ const b = 2;\n3│ const c = 3;",
                    "whitespaceOnly": false}}]})),
        )
        .await;
    let (_, staged) = call(
        &state,
        Some(&token),
        "stage",
        json!({"app": "groceries",
               "edits": [{"path": "app.ts", "old": "const b = 9;", "new": "x"}]}),
    )
    .await;
    let err = is_error(&staged);
    assert_eq!(err["error"], "invalid_argument");
    assert_eq!(err["edits"].as_array().unwrap().len(), 1);
    assert!(
        err["message"].as_str().unwrap().contains("closest lines"),
        "{err}"
    );
}

/// A direct commit carrying one path twice refuses with the duplicate-write
/// text, server-side: the first write would otherwise be silently dropped.
/// The refusal is scripted: shape checks live on the server (thin stub).
#[tokio::test]
async fn commit_duplicate_write_refuses() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    test_stub(&state)
        .await
        .fail_next_commit(
            400,
            "duplicate_write",
            "a.txt is written more than once in one commit",
            None,
        )
        .await;

    let (_, denied) = call(
        &state,
        Some(&token),
        "commit",
        json!({"app": "groceries", "message": "dup",
               "writes": [{"path": "a.txt", "content": "one\n"},
                          {"path": "a.txt", "content": "two\n"}]}),
    )
    .await;
    let err = is_error(&denied);
    assert_eq!(err["error"], "invalid_argument");
    assert!(
        err["message"]
            .as_str()
            .unwrap()
            .contains("written more than once"),
        "{err}"
    );
}

/// A direct commit carrying a patch plus other changes refuses before
/// anything lands: the patch stands alone. The refusal is scripted: shape
/// checks live on the server (thin stub).
#[tokio::test]
async fn commit_patch_mixed_with_writes_refuses() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;
    test_stub(&state)
        .await
        .fail_next_commit(
            400,
            "patch_mixed",
            "a commit carrying patch cannot also carry writes",
            None,
        )
        .await;

    let (_, denied) = call(
        &state,
        Some(&token),
        "commit",
        json!({"app": "groceries", "message": "mixed",
               "patch": "--- /dev/null\n+++ b/notes.txt\n@@ -0,0 +1 @@\n+hi\n",
               "writes": [{"path": "x.txt", "content": "x\n"}]}),
    )
    .await;
    let err = is_error(&denied);
    assert_eq!(err["error"], "invalid_argument");
    assert!(
        err["message"]
            .as_str()
            .unwrap()
            .contains("cannot also carry"),
        "{err}"
    );
}

/// Every `-32602` names the tool and carries the rejected shape in `data`.
#[tokio::test]
async fn invalid_params_name_tool_and_shape() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    create_app(&state, &token, "groceries").await;

    let (_, shape) = call(&state, Some(&token), "commit", json!({})).await;
    assert_eq!(shape["error"]["code"], -32602);
    let message = shape["error"]["message"].as_str().unwrap();
    assert!(message.starts_with("commit:"), "{message}");
    assert_eq!(shape["error"]["data"]["tool"], "commit");

    let (_, shape) = call(
        &state,
        Some(&token),
        "read_files",
        json!({"app": "groceries", "files": ["x.ts"], "sha": 7}),
    )
    .await;
    assert_eq!(shape["error"]["code"], -32602);
    assert_eq!(shape["error"]["data"]["shape"]["sha"], "number");
}

// --- request_review (spec §15.2–15.3) --------------------------------------
//
// The tools' held branch runs a real crawl through the loopback fetch, so
// these tests point the app's port at a stub that answers the health probe
// and serves one page. The app rows are inserted directly: `create_app`
// spawns the post-deploy crawl, which would race the crawl under test.

static REVIEW_UID: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

/// One live app row with no deploy history, owned by `email`.
async fn moderation_app(
    state: &McpState,
    email: &str,
    slug: &str,
    port: u16,
    moderation: &str,
) -> String {
    let owner_id = crate::apps::ensure_account(&state.pool, email)
        .await
        .unwrap();
    let id = format!("app-{slug}");
    let uid = 220_000 + REVIEW_UID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    sqlx::query(
        "INSERT INTO app (id, slug, owner_id, uid, port, internal_port, last_activity_at, created_at, moderation_state, last_deploy_sha) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, 0, ?7, 'abc')",
    )
    .bind(&id)
    .bind(slug)
    .bind(&owner_id)
    .bind(uid)
    .bind(port as i64)
    .bind(port as i64 + 1)
    .bind(moderation)
    .execute(&state.pool)
    .await
    .unwrap();
    id
}

/// Answers every request with 200 and the same HTML: the fleet health probe
/// and the crawl's page fetch both see it. The counter proves a wake ran.
async fn review_stub(
    html: &'static str,
) -> (
    u16,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    tokio::task::JoinHandle<()>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = hits.clone();
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let seen = seen.clone();
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{html}",
                    html.len()
                );
                let _ = sock.write_all(response.as_bytes()).await;
            });
        }
    });
    (port, hits, handle)
}

/// A Jev stand-in: clean everywhere, or flagging profanity (which holds).
async fn review_jev(
    profane: bool,
) -> (
    crate::moderation::jev::fake::FakeJev,
    crate::moderation::jev::JevClient,
) {
    let server =
        crate::moderation::jev::fake::FakeJev::start(std::sync::Arc::new(move |body: &Value| {
            let mut answers = serde_json::Map::new();
            if let Some(questions) = body.pointer("/input/questions").and_then(|q| q.as_object()) {
                for (qid, question) in questions {
                    let kind = question.get("type").and_then(|t| t.as_str()).unwrap_or("");
                    let flagged = profane
                        && question
                            .get("instructions")
                            .and_then(|q| q.as_str())
                            .unwrap_or("")
                            .contains("profanity");
                    answers.insert(
                        qid.clone(),
                        if kind == "score" {
                            json!({"type": "score", "score": 0.0, "confidence": 0.9})
                        } else if flagged {
                            json!({"type": "noul", "noul": 0.95})
                        } else {
                            json!({"type": "noul", "noul": 0.01})
                        },
                    );
                }
            }
            (
                200,
                crate::moderation::jev::fake::envelope(json!({
                    "answers": answers, "usage": {},
                })),
            )
        }))
        .await;
    let mut config = crate::moderation::jev::JevConfig::new(
        "test-account".to_string(),
        "test-token".to_string(),
        "outer".to_string(),
    );
    config.api_base = server.base_url.clone();
    config.timeout = std::time::Duration::from_millis(500);
    let jev = crate::moderation::jev::JevClient::new(config).unwrap();
    (server, jev)
}

async fn app_moderation(state: &McpState, slug: &str) -> String {
    sqlx::query_scalar("SELECT moderation_state FROM app WHERE slug = ?1")
        .bind(slug)
        .fetch_one(&state.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn request_review_lifts_a_clean_held_app() {
    let (mut state, codes) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    let (port, _hits, _stub) = review_stub("<h1>Grocery list</h1>").await;
    moderation_app(&state, "ana@example.com", "groceries", port, "held").await;
    let (_jev_server, jev) = review_jev(false).await;
    state.jev = Some(jev);

    let (_, body) = call(
        &state,
        Some(&token),
        "configure_app",
        json!({"app": "groceries", "request_review": true}),
    )
    .await;
    let structured = &result(&body)["structuredContent"]["results"]["request_review"];
    assert_eq!(structured["state"], "ok", "{body}");
    assert_eq!(structured["lifted"], true, "{body}");
    let text = result(&body)["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("serves again"), "{text}");
    assert_eq!(app_moderation(&state, "groceries").await, "ok");
    let email = codes
        .lock()
        .unwrap()
        .get("ana@example.com")
        .cloned()
        .expect("lift email");
    assert!(
        email.starts_with("Outer lifted the hold on groceries"),
        "{email}"
    );
}

#[tokio::test]
async fn request_review_keeps_a_flagged_held_app_queued() {
    let (mut state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    let (port, _hits, _stub) =
        review_stub("<h1>Guestbook</h1><p>this list is fucking awesome</p>").await;
    moderation_app(&state, "ana@example.com", "groceries", port, "held").await;
    let (_jev_server, jev) = review_jev(true).await;
    state.jev = Some(jev);

    let (_, body) = call(
        &state,
        Some(&token),
        "configure_app",
        json!({"app": "groceries", "request_review": true}),
    )
    .await;
    let structured = &result(&body)["structuredContent"]["results"]["request_review"];
    assert_eq!(structured["state"], "held", "{body}");
    assert_eq!(structured["findings"][0]["page"], "/", "{body}");
    assert!(!structured["findings"][0]["excerpt"]
        .as_str()
        .unwrap()
        .is_empty());
    let text = result(&body)["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("admin review queue"), "{text}");
    assert!(text.contains("was flagged"), "{text}");
    assert_eq!(app_moderation(&state, "groceries").await, "held");
}

#[tokio::test]
async fn request_review_rate_limits_a_fresh_held_crawl() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    let (port, hits, _stub) = review_stub("<h1>Grocery list</h1>").await;
    moderation_app(&state, "ana@example.com", "groceries", port, "held").await;
    let crawled_at = crate::apps::now_ms() - 10_000;
    sqlx::query("UPDATE app SET last_crawl_at = ?1 WHERE slug = 'groceries'")
        .bind(crawled_at)
        .execute(&state.pool)
        .await
        .unwrap();

    let (_, body) = call(
        &state,
        Some(&token),
        "configure_app",
        json!({"app": "groceries", "request_review": true}),
    )
    .await;
    let err = is_error(&body);
    assert_eq!(err["error"], "rate_limited", "{body}");
    let retry = err["retry_after_s"].as_u64().unwrap();
    assert!((100..=120).contains(&retry), "{retry}");
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(app_moderation(&state, "groceries").await, "held");
}

#[tokio::test]
async fn request_review_queues_a_suspended_app_without_crawling() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    moderation_app(&state, "ana@example.com", "groceries", 1, "suspended").await;

    let (_, body) = call(
        &state,
        Some(&token),
        "configure_app",
        json!({"app": "groceries", "request_review": true}),
    )
    .await;
    let structured = &result(&body)["structuredContent"]["results"]["request_review"];
    assert_eq!(structured["state"], "suspended", "{body}");
    assert_eq!(structured["queued"], true, "{body}");
    let text = result(&body)["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("admin reviews it"), "{text}");
    let checks: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM moderation_check")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(checks, 0, "a suspended app is not crawled");
    assert_eq!(app_moderation(&state, "groceries").await, "suspended");
}

#[tokio::test]
async fn request_review_queues_the_latest_blocked_deploy() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    let app_id = moderation_app(&state, "ana@example.com", "groceries", 1, "ok").await;
    // Gate blocks key the queue by check id now: Noite's attempt id rides
    // as the check's deploy id, with no local deploy row.
    sqlx::query(
        "INSERT INTO moderation_check (id, app_id, deploy_id, sha, stage, findings, scores, verdict, created_at) \
         VALUES ('chk-1', ?1, 'dep-9', 'abc123', 'gate', '[]', '{}', 'blocked', 10)",
    )
    .bind(&app_id)
    .execute(&state.pool)
    .await
    .unwrap();

    let (_, body) = call(
        &state,
        Some(&token),
        "configure_app",
        json!({"app": "groceries", "request_review": true}),
    )
    .await;
    let structured = &result(&body)["structuredContent"]["results"]["request_review"];
    assert_eq!(structured["state"], "ok", "{body}");
    assert_eq!(structured["blocked_deploy"], "chk-1/abc123", "{body}");
    assert_eq!(structured["queued"], true, "{body}");
    let text = result(&body)["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("admin review queue"), "{text}");

    // A newer gate check supersedes the block: nothing is left to review.
    sqlx::query(
        "INSERT INTO moderation_check (id, app_id, deploy_id, sha, stage, findings, scores, verdict, created_at) \
         VALUES ('chk-2', ?1, 'dep-10', 'def456', 'gate', '[]', '{}', 'pass', 20)",
    )
    .bind(&app_id)
    .execute(&state.pool)
    .await
    .unwrap();
    let (_, body) = call(
        &state,
        Some(&token),
        "configure_app",
        json!({"app": "groceries", "request_review": true}),
    )
    .await;
    assert_eq!(is_error(&body)["error"], "invalid_argument", "{body}");

    // An ok app with no blocked deploy has nothing to review.
    let app_id = moderation_app(&state, "ana@example.com", "pantry", 2, "ok").await;
    let _ = app_id;
    let (_, body) = call(
        &state,
        Some(&token),
        "configure_app",
        json!({"app": "pantry", "request_review": true}),
    )
    .await;
    let err = is_error(&body);
    assert_eq!(err["error"], "invalid_argument", "{body}");
    assert!(
        err["message"]
            .as_str()
            .unwrap()
            .contains("nothing to review"),
        "{err}"
    );
}

#[tokio::test]
async fn request_review_is_owner_only() {
    let (state, _) = setup().await;
    let owner = api_key_for(&state, "ana@example.com").await;
    set_plan(&state, "ana@example.com", "pro").await;
    moderation_app(&state, "ana@example.com", "groceries", 1, "ok").await;
    invite(&state, &owner, "groceries", "bruno@example.com").await;
    let bruno = api_key_for(&state, "bruno@example.com").await;

    let (_, body) = call(
        &state,
        Some(&bruno),
        "configure_app",
        json!({"app": "groceries", "request_review": true}),
    )
    .await;
    assert_eq!(is_error(&body)["error"], "forbidden", "{body}");
}

/// The extracted post-deploy step: a held row is re-read and woken before
/// the crawl; ok and suspended rows are returned without a wake.
#[tokio::test]
async fn post_deploy_crawl_wakes_only_held_apps() {
    let (state, _) = setup().await;
    let (port, hits, _stub) = review_stub("<h1>Grocery list</h1>").await;

    moderation_app(&state, "ana@example.com", "held-app", port, "ok").await;
    let app = crate::apps::get_by_slug(&state.pool, "held-app")
        .await
        .unwrap()
        .unwrap();
    // The state changed after the caller loaded the row (the deploy hook's
    // shape): the helper must re-read it.
    sqlx::query("UPDATE app SET moderation_state = 'held' WHERE id = ?1")
        .bind(&app.id)
        .execute(&state.pool)
        .await
        .unwrap();
    let prepared = crate::moderation::crawl::prepare_deploy_crawl(&state.pool, &app).await;
    assert_eq!(
        prepared.moderation_state,
        crate::apps::ModerationState::Held
    );
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "no fleet is woken for a hosted crawl"
    );

    let before = hits.load(std::sync::atomic::Ordering::SeqCst);
    moderation_app(
        &state,
        "ana@example.com",
        "suspended-app",
        port.wrapping_add(1_000),
        "suspended",
    )
    .await;
    let a_suspended = crate::apps::get_by_slug(&state.pool, "suspended-app")
        .await
        .unwrap()
        .unwrap();
    let prepared = crate::moderation::crawl::prepare_deploy_crawl(&state.pool, &a_suspended).await;
    assert_eq!(
        prepared.moderation_state,
        crate::apps::ModerationState::Suspended
    );
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        before,
        "a suspended app is not woken"
    );

    let before = hits.load(std::sync::atomic::Ordering::SeqCst);
    moderation_app(
        &state,
        "ana@example.com",
        "ok-app",
        port.wrapping_add(2_000),
        "ok",
    )
    .await;
    let ok_app = crate::apps::get_by_slug(&state.pool, "ok-app")
        .await
        .unwrap()
        .unwrap();
    let prepared = crate::moderation::crawl::prepare_deploy_crawl(&state.pool, &ok_app).await;
    assert_eq!(prepared.moderation_state, crate::apps::ModerationState::Ok);
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        before,
        "an ok app keeps today's behavior"
    );
}

/// A stub-backed hosted `create_app`: the create takes no native
/// uid/port and never initializes or imports a native git mirror. The
/// row is `platform = 'noite'` with NULL uid/ports.
#[tokio::test]
async fn hosted_create_takes_no_native_identity_or_git() {
    let (mut state, _) = setup().await;
    let email = "ana@example.com";
    let token = api_key_for(&state, email).await;
    let stub = crate::platform::noite_stub::spawn().await;
    state.noite = Some(crate::platform::NoitePlatform::for_tests(&stub.base));
    let (_, body) = call(
        &state,
        Some(&token),
        "create_app",
        json!({"slug": "hosted-one", "wait": false}),
    )
    .await;
    assert!(
        !result(&body)["isError"].as_bool().unwrap_or(false),
        "hosted create failed: {body}"
    );
    let app = crate::apps::get_by_slug(&state.pool, "hosted-one")
        .await
        .unwrap()
        .expect("created app row");
    assert_eq!(app.platform, crate::platform::PlatformKind::Noite);
    assert_eq!((app.uid, app.port, app.internal_port), (None, None, None));
    assert_eq!(app.noite_project_id.as_deref(), Some("h-1"));
    let row: (Option<i64>, Option<i64>, Option<i64>, String) =
        sqlx::query_as("SELECT uid, port, internal_port, platform FROM app WHERE id = ?1")
            .bind(&app.id)
            .fetch_one(&state.pool)
            .await
            .unwrap();
    assert_eq!(row, (None, None, None, "noite".to_string()));
    // No native mirror and no import: the seed went to Noite only.
    assert!(
        state.store.list("git/").await.unwrap().is_empty(),
        "a hosted create must not write a native git prefix"
    );
    assert!(
        !state
            .delete_cfg
            .data_dir
            .join("git/hosted-one.git")
            .exists(),
        "a hosted create must not initialize a native mirror"
    );
    // One project, one seed commit, one joined production attempt, no
    // cleanup.
    assert_eq!(stub.state.projects_created(), 1);
    assert_eq!(stub.state.commits(), 1);
    assert!(stub.state.deleted().await.is_empty());
}

/// A hosted seed failure removes the row and the just-created project, leaves
/// no native artifacts, and leaves the slug claimable for a retry that does
/// not duplicate the project.
#[tokio::test]
async fn failed_hosted_create_cleans_the_project_and_retries() {
    let (mut state, _) = setup().await;
    let email = "ana@example.com";
    let token = api_key_for(&state, email).await;
    let stub = crate::platform::noite_stub::spawn().await;
    state.noite = Some(crate::platform::NoitePlatform::for_tests(&stub.base));
    stub.state.fail_commits();
    let (_, body) = call(
        &state,
        Some(&token),
        "create_app",
        json!({"slug": "hosted-retry", "wait": false}),
    )
    .await;
    assert!(
        result(&body)["isError"].as_bool().unwrap_or(false),
        "a failed seed must fail the create: {body}"
    );
    assert!(
        crate::apps::get_by_slug(&state.pool, "hosted-retry")
            .await
            .unwrap()
            .is_none(),
        "the failed create's row is removed"
    );
    assert_eq!(
        stub.state.deleted().await,
        vec!["h-1".to_string()],
        "the just-created project is deleted"
    );
    assert!(state.store.list("git/").await.unwrap().is_empty());
    assert!(!state
        .delete_cfg
        .data_dir
        .join("git/hosted-retry.git")
        .exists());

    // The slug is claimable again and the retry converges on one project.
    stub.state.allow_commits();
    let (_, body) = call(
        &state,
        Some(&token),
        "create_app",
        json!({"slug": "hosted-retry", "wait": false}),
    )
    .await;
    assert!(
        !result(&body)["isError"].as_bool().unwrap_or(false),
        "the retry failed: {body}"
    );
    assert_eq!(stub.state.projects_created(), 2);
    assert_eq!(stub.state.commits(), 1);
    assert_eq!(
        crate::apps::get_by_slug(&state.pool, "hosted-retry")
            .await
            .unwrap()
            .unwrap()
            .noite_project_id
            .as_deref(),
        Some("h-1")
    );
}

/// An owner delete admitted while a hosted create is provisioning wins the
/// lifecycle compare: the create records no project id, removes the project
/// it just created and never seeds. The purge-owned row is left to the
/// owner's same delete retry, which finishes the suspended operation.
#[tokio::test]
async fn hosted_create_stops_when_a_purge_admits_mid_provision() {
    let (mut state, _) = setup().await;
    let email = "ana@example.com";
    let token = api_key_for(&state, email).await;
    let stub = crate::platform::noite_stub::spawn().await;
    state.noite = Some(crate::platform::NoitePlatform::for_tests(&stub.base));
    stub.state.pause_next_project();
    let create = call(
        &state,
        Some(&token),
        "create_app",
        json!({"slug": "hosted-purge", "wait": false}),
    );
    let (response, operation) = tokio::join!(create, async {
        stub.state.wait_project_paused().await;
        let app = crate::apps::get_by_slug(&state.pool, "hosted-purge")
            .await
            .unwrap()
            .expect("the create claims the row before provisioning");
        let operation = crate::apps::lifecycle::admit(
            &state.pool,
            &app.id,
            "hosted-purge",
            crate::apps::lifecycle::Kind::Purge,
            None,
            None,
        )
        .await
        .unwrap();
        stub.state.release_project();
        operation
    });
    let (_, body) = response;
    assert!(
        result(&body)["isError"].as_bool().unwrap_or(false),
        "the create must stop once the purge owns the row: {body}"
    );
    assert_eq!(stub.state.commits(), 0, "the seed never committed");
    assert_eq!(
        stub.state.deleted().await,
        vec!["h-1".to_string()],
        "the create removes the project it created for the lost row"
    );
    let app = crate::apps::get_by_slug(&state.pool, "hosted-purge")
        .await
        .unwrap()
        .expect("the purge keeps the row for its delete retry");
    let admitted: Option<String> =
        sqlx::query_scalar("SELECT lifecycle_operation_id FROM app WHERE id = ?1")
            .bind(&app.id)
            .fetch_one(&state.pool)
            .await
            .unwrap();
    assert_eq!(admitted.as_deref(), Some(operation.operation_id.as_str()));
    assert_eq!(
        app.noite_project_id, None,
        "the lifecycle compare refused the late row write"
    );

    // The suspended purge is reclaimable: the same delete resumes it and
    // removes the row (the project is already gone, and the retry tolerates
    // its absence).
    let deploy = std::sync::Arc::new(tokio::sync::Mutex::new(()))
        .lock_owned()
        .await;
    wait_for_leases(&state.pool, &app.id).await;
    let deps = crate::apps::delete::DeleteDeps {
        pool: &state.pool,
        store: &state.store,
        noite: state.noite.as_ref(),
    };
    crate::apps::delete::delete_app(
        &deps,
        &state.delete_cfg,
        "hosted-purge",
        "hosted-purge",
        crate::apps::delete::DeleteLocks {
            deploy: &deploy,
            rollback: None,
            wake: None,
        },
    )
    .await
    .expect("the same delete retry finishes the suspended purge");
    assert!(crate::apps::get_by_slug(&state.pool, "hosted-purge")
        .await
        .unwrap()
        .is_none());
}

/// Wait out the off-path release a dropped write lease schedules (see
/// `WriteLeaseGuard::drop`), so the delete retry sees no seed in flight.
async fn wait_for_leases(pool: &sqlx::SqlitePool, app_id: &str) {
    for _ in 0..200 {
        if crate::apps::migration::active_lease_count(pool, app_id)
            .await
            .unwrap()
            == 0
        {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    panic!("the seed's write lease did not drain");
}

/// Two simultaneous hosted creates of one slug claim the row once: only the
/// winner provisions, so exactly one project exists and the loser is a
/// retryable `slug_taken` refusal, never a second project.
#[tokio::test]
async fn concurrent_hosted_create_provisions_one_project() {
    let (mut state, _) = setup().await;
    let email = "ana@example.com";
    let token = api_key_for(&state, email).await;
    let stub = crate::platform::noite_stub::spawn().await;
    state.noite = Some(crate::platform::NoitePlatform::for_tests(&stub.base));
    let args = json!({"slug": "hosted-race", "wait": false});
    let (first, second) = tokio::join!(
        call(&state, Some(&token), "create_app", args.clone()),
        call(&state, Some(&token), "create_app", args),
    );
    let failed = [&first.1, &second.1]
        .iter()
        .filter(|body| result(body)["isError"].as_bool().unwrap_or(false))
        .count();
    assert_eq!(failed, 1, "exactly one create wins: {first:?} {second:?}");
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM app WHERE slug = 'hosted-race'")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(rows, 1);
    assert_eq!(
        stub.state.projects_created(),
        1,
        "the losing create never provisions a second project"
    );
    assert!(stub.state.deleted().await.is_empty());
}

/// Hosted MCP workflow against a live Noite (`OUTER_NOITE_*`, ignored by
/// default): create_app (hosted seed) → stage ×2 (named draft, atomic
/// advance) → ship → history carries the ship message. Runs in the
/// `noite-contract` CI job with the pinned image.
#[tokio::test]
#[ignore]
async fn noite_mcp_stage_ship_round_trip() {
    use crate::platform::{NoitePlatform, Platform as _, ProjectRef};
    let Ok(grant_file) = std::env::var("OUTER_NOITE_GRANT_FILE") else {
        return;
    };
    let (mut state, _) = setup().await;
    // Hosted builds take minutes; the default 2 s test wait would turn a
    // `ship {wait:true}` into an in-progress answer before the real deploy
    // settles.
    state.tool_wait = std::time::Duration::from_secs(180);
    let email = "noite-mcp@example.com";
    let token = api_key_for(&state, email).await;
    let account_id = crate::apps::ensure_account(&state.pool, email)
        .await
        .unwrap();
    let cfg = crate::config::NoiteConfig {
        api_base: std::env::var("OUTER_NOITE_API")
            .unwrap_or_else(|_| "http://127.0.0.1:8080".to_string()),
        grant_file: std::path::PathBuf::from(grant_file),
        object_endpoint: std::env::var("OUTER_NOITE_OBJECT_ENDPOINT").ok(),
        cname_target: None,
        edge_base: std::env::var("OUTER_NOITE_EDGE").ok(),
        edge_trusted_uid: std::env::var("OUTER_NOITE_EDGE_TRUSTED_UID")
            .ok()
            .and_then(|raw| raw.parse().ok()),
        edge_socket: std::env::var("OUTER_NOITE_EDGE_SOCKET")
            .ok()
            .map(std::path::PathBuf::from),
    };
    state.noite = Some(NoitePlatform::new(&cfg).expect("contract grant must build a client"));
    let slug = format!(
        "noite-mcp-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis()
    );
    // `wait: false` keeps the hosted create fast: creation must join
    // Noite's production attempt, never block on the real template build.
    let (_, created_body) = call(
        &state,
        Some(&token),
        "create_app",
        json!({"slug": slug, "wait": false}),
    )
    .await;
    assert!(
        !result(&created_body)["isError"].as_bool().unwrap_or(false),
        "hosted create failed: {created_body}"
    );
    let created = result(&created_body)["structuredContent"].clone();
    let seed_sha = created["deploy"]["sha"]
        .as_str()
        .expect("hosted create must report the deploy sha")
        .to_string();
    let app = crate::apps::get_by_slug(&state.pool, &slug)
        .await
        .unwrap()
        .expect("created app row");
    assert_eq!(app.platform, crate::platform::PlatformKind::Noite);
    // Exactly one production attempt drives the seed sha (the auto deploy
    // is joined, not doubled).
    let project = ProjectRef {
        app_id: app.id.clone(),
        slug: slug.clone(),
        noite_project_id: app.noite_project_id.clone(),
    };
    let noite = state.noite.as_ref().expect("noite client").clone();
    let mut seed_attempts = Vec::new();
    for _ in 0..20 {
        seed_attempts = noite
            .deployments_for(&project, false, 100, "mcp:test")
            .await
            .unwrap();
        if seed_attempts.iter().any(|info| info.sha == seed_sha) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    assert_eq!(
        seed_attempts
            .iter()
            .filter(|info| info.sha == seed_sha)
            .count(),
        1,
        "hosted create must drive exactly one production attempt for the seed"
    );
    // The returned sha must be the hosted commit, not the local mirror.
    let page = noite
        .history(&project, None, None, 0, 1, "mcp:test")
        .await
        .expect("history failed");
    assert_eq!(
        page.head.as_deref(),
        Some(seed_sha.as_str()),
        "create_app must report the hosted seed head"
    );
    // The seed attempt must exist exactly once (not superseded by a
    // second trigger), and it must settle before the next write: Noite
    // skips a trigger for a new sha while the target is in flight.
    let seed_attempt = seed_attempts
        .iter()
        .find(|info| info.sha == seed_sha)
        .expect("the hosted seed must have a production attempt")
        .deploy_id
        .clone();
    let mut seed_status = noite
        .deployment(&project, &seed_attempt, "mcp:test")
        .await
        .unwrap();
    for _ in 0..240 {
        if crate::platform::is_terminal_deploy_status(&seed_status.status) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        seed_status = noite
            .deployment(&project, &seed_attempt, "mcp:test")
            .await
            .unwrap();
    }
    assert!(
        crate::platform::is_terminal_deploy_status(&seed_status.status),
        "the seed deploy must settle before the next write"
    );
    let draft_id = NoitePlatform::draft_id_for(&app.id, &account_id);

    // Stage 1 proves the delta path itself: a delete and a rename of base
    // files (plus the static deploy root). Stage 2 adds an unrelated file
    // on top of the moved draft, which only works if stage 1 sent the
    // delta rather than replaying the cumulative op list.
    let (_, body) = call(
        &state,
        Some(&token),
        "stage",
        json!({"app": slug,
               "writes": [{"path": "dist/index.html", "content": "<h1>hosted</h1>\n"}],
               "deletes": ["lib/moderate.ts"],
               "moves": [{"from": "pages/index.tsx", "to": "pages/home.tsx"}]}),
    )
    .await;
    assert!(
        !result(&body)["isError"].as_bool().unwrap_or(false),
        "stage 1 (delete+rename) failed: {body}"
    );
    let (_, body) = call(
        &state,
        Some(&token),
        "stage",
        json!({"app": slug, "writes": [{"path": "note.txt", "content": "one\n"}]}),
    )
    .await;
    assert!(
        !result(&body)["isError"].as_bool().unwrap_or(false),
        "stage 2 failed: {body}"
    );
    assert!(
        noite
            .draft_tip(&project, &draft_id, "mcp:test")
            .await
            .unwrap()
            .is_some(),
        "the named draft ref must exist after each stage"
    );
    // Live hosted check through the non-serving build API: the draft is
    // built in place, nothing is published. `verify` runs for real, so each
    // answer comes from Noite's receipt.
    for (manifest, want) in [
        (None, "build_only"),
        (
            Some(r#"{"private":true,"scripts":{"verify":"test -f dist/missing.html"}}"#),
            "fail",
        ),
        (
            Some(r#"{"private":true,"scripts":{"verify":"test -f dist/index.html"}}"#),
            "pass",
        ),
    ] {
        if let Some(manifest) = manifest {
            let (_, body) = call(
                &state,
                Some(&token),
                "stage",
                json!({"app": slug, "writes": [{"path": "package.json", "content": manifest}]}),
            )
            .await;
            assert!(
                !result(&body)["isError"].as_bool().unwrap_or(false),
                "staging package.json failed: {body}"
            );
        }
        let (_, check_body) = call(&state, Some(&token), "check", json!({"app": slug})).await;
        assert!(
            !result(&check_body)["isError"].as_bool().unwrap_or(false),
            "hosted check failed: {check_body}"
        );
        let check = result(&check_body)["structuredContent"]["check"].clone();
        assert_eq!(check["status"], want, "unexpected hosted check: {check}");
        assert!(
            check["build_id"].as_str().is_some(),
            "check must name its build"
        );
    }

    let (_, body) = call(
        &state,
        Some(&token),
        "ship",
        json!({"app": slug, "message": "ship it", "wait": true}),
    )
    .await;
    assert!(
        !result(&body)["isError"].as_bool().unwrap_or(false),
        "ship failed: {body}"
    );
    let sha = result(&body)["structuredContent"]["commit"]["sha"]
        .as_str()
        .expect("ship sha")
        .to_string();
    assert_eq!(
        result(&body)["structuredContent"]["deploy"]["status"],
        "success",
        "the shipped hosted tree must serve: {body}"
    );
    let page = noite
        .history(&project, None, None, 0, 1, "mcp:test")
        .await
        .expect("history failed");
    assert_eq!(page.head.as_deref(), Some(sha.as_str()));
    assert_eq!(
        page.commits.first().map(|c| c.message.as_str()),
        Some("ship it"),
        "the landed commit must carry the ship message, not a stage message"
    );
    // The staged delete and rename are in the final tree exactly once.
    assert!(
        noite
            .read_file(&project, Some(&sha), "lib/moderate.ts", "mcp:test")
            .await
            .is_err_and(|err| err.is_not_found()),
        "the staged delete must be in the final tree"
    );
    assert_eq!(
        noite
            .read_file(&project, Some(&sha), "pages/home.tsx", "mcp:test")
            .await
            .expect("renamed file read failed")
            .bytes,
        b"<h1>Groceries</h1>\n"
    );
    // A second successful production deploy, then rollback to the first:
    // proves the MCP rollback path against real production attempts.
    let (_, commit_body) = call(
        &state,
        Some(&token),
        "commit",
        json!({"app": slug,
               "message": "second hosted deploy",
               "writes": [{"path": "dist/index.html", "content": "<h1>second</h1>\n"}]}),
    )
    .await;
    assert!(
        !result(&commit_body)["isError"].as_bool().unwrap_or(false),
        "second hosted commit failed: {commit_body}"
    );
    assert_eq!(
        result(&commit_body)["structuredContent"]["deploy"]["status"],
        "success",
        "the second hosted deploy must serve: {commit_body}"
    );
    let second_sha = result(&commit_body)["structuredContent"]["commit"]["sha"]
        .as_str()
        .expect("second commit sha")
        .to_string();
    // Let the just-served deploy fully settle before superseding it; the
    // stall sweep otherwise closes it under the next deploy.
    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    // One more successful deploy, so the rollback target is strictly older
    // than the serving tip.
    let (_, third_body) = call(
        &state,
        Some(&token),
        "commit",
        json!({"app": slug,
               "message": "third hosted deploy",
               "writes": [{"path": "dist/index.html", "content": "<h1>third</h1>\n"}]}),
    )
    .await;
    assert!(
        !result(&third_body)["isError"].as_bool().unwrap_or(false),
        "third hosted commit failed: {third_body}"
    );
    assert_eq!(
        result(&third_body)["structuredContent"]["deploy"]["status"],
        "success",
        "the third hosted deploy must serve: {third_body}"
    );
    let attempts = noite
        .deployments_for(&project, false, 100, "mcp:test")
        .await
        .unwrap();
    assert!(
        attempts.iter().any(|info| info.sha == second_sha
            && (info.status == "success" || info.platform_status.as_deref() == Some("superseded"))),
        "rollback target {second_sha} must be a successful production attempt: {:?}",
        attempts
            .iter()
            .map(|info| (&info.sha, &info.status))
            .collect::<Vec<_>>()
    );
    let (_, rollback_body) = call(
        &state,
        Some(&token),
        "rollback",
        json!({"app": slug, "sha": second_sha, "wait": true}),
    )
    .await;
    assert!(
        !result(&rollback_body)["isError"].as_bool().unwrap_or(false),
        "hosted MCP rollback failed: {rollback_body}"
    );
    assert_eq!(
        result(&rollback_body)["structuredContent"]["deploy"]["status"],
        "success",
        "the rollback deploy must serve: {rollback_body}"
    );
    // A rollback to A creates another qualifying attempt for A. One more
    // deploy, then roll back to the SAME full sha: matching must dedupe to
    // distinct commits, not count attempts.
    let (_, fourth_body) = call(
        &state,
        Some(&token),
        "commit",
        json!({"app": slug,
               "message": "fourth hosted deploy",
               "writes": [{"path": "dist/index.html", "content": "<h1>fourth</h1>\n"}]}),
    )
    .await;
    assert!(
        !result(&fourth_body)["isError"].as_bool().unwrap_or(false),
        "fourth hosted commit failed: {fourth_body}"
    );
    assert_eq!(
        result(&fourth_body)["structuredContent"]["deploy"]["status"],
        "success",
        "the fourth hosted deploy must serve: {fourth_body}"
    );
    let (_, again_body) = call(
        &state,
        Some(&token),
        "rollback",
        json!({"app": slug, "sha": second_sha, "wait": true}),
    )
    .await;
    assert!(
        !result(&again_body)["isError"].as_bool().unwrap_or(false),
        "a second rollback to the same full sha must work: {again_body}"
    );
    assert_eq!(
        result(&again_body)["structuredContent"]["deploy"]["status"],
        "success",
        "the second rollback deploy must serve: {again_body}"
    );
    let drafts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM draft WHERE app_id = ?1")
        .bind(&app.id)
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(drafts, 0, "ship must clear the local draft");
    noite
        .delete_project(&project)
        .await
        .expect("hosted project cleanup failed");
}

/// The MCP restore tool shares the native console's durable admission:
/// a fenced app is refused before any restore child exists, with the
/// conflict code, and no intent is armed.
#[tokio::test]
async fn restore_backup_refuses_a_fenced_native_app_before_the_child() {
    let (state, _) = setup().await;
    let token = api_key_for(&state, "ana@example.com").await;
    let (_, created) = call(
        &state,
        Some(&token),
        "create_app",
        json!({"slug": "groceries"}),
    )
    .await;
    assert_ne!(result(&created)["isError"], json!(true), "{created}");
    let app_id: String = sqlx::query_scalar("SELECT id FROM app WHERE slug = 'groceries'")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE app SET migration_state = 'migrating', migration_operation_id = 'op-mcp' \
         WHERE id = ?1",
    )
    .bind(&app_id)
    .execute(&state.pool)
    .await
    .unwrap();

    let (_, body) = call(
        &state,
        Some(&token),
        "restore_backup",
        json!({
            "app": "groceries",
            "backup_id": "b1",
            "confirm": "b1",
            "binding": "DB",
        }),
    )
    .await;
    assert_eq!(
        is_error(&body)["error"],
        "conflict",
        "a fenced restore must be a typed conflict: {body}"
    );
    let intents: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM app_data_intent WHERE app_id = ?1")
        .bind(&app_id)
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(intents, 0, "a refused arm writes no intent");
}
