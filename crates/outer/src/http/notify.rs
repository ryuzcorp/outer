//! `POST /v1/notify`: an app emails its own people.
//!
//! The platform route a deployed app's server code calls after a D1 insert
//! (contact form, new signup, alert), authenticated with the derived
//! `OUTER_NOTIFY_TOKEN` the platform injected at deploy time. The recipients
//! are never caller-controlled: only the app owner (when their toggle is
//! on) and collaborators who opted in themselves and have a linked account.
//!
//! Success is `200 {"sent": <n recipients>}`; `n` may be 0 when nobody is
//! subscribed. Errors are `{error, message}` JSON: 400 `invalid_argument`,
//! 401 `unauthorized`, 403 `forbidden`, 413 `too_large`, 429
//! `rate_limited` (burst) or `notify_limit` (daily cap), 503
//! `notify_unavailable` (sending not configured). Request bodies cap at 16
//! KiB; the per-app burst (10/minute) and the daily cap (per plan, per
//! owner, counted per delivered recipient) both claim before sending, so
//! concurrent calls cannot exceed them.

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::Router;
use serde::Deserialize;

use super::console::nostore_json;
use crate::apps::serving::{decide, Serving};
use crate::notify::{self, BURST_PER_MINUTE, BURST_WINDOW_MS, IP_BURST_PER_MINUTE, MAX_BODY_BYTES};

pub fn routes() -> Router<super::AppState> {
    Router::new().route("/v1/notify", post(post_notify))
}

#[derive(Deserialize)]
struct NotifyBody {
    subject: String,
    text: String,
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(axum::http::header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
        .map(str::trim)
        .filter(|token| !token.is_empty())
}

/// The quota-refusal sentence: the plan's number, today's usage and the
/// informational plans page. No prices, no checkout link.
fn limit_message(plan: &str, limit: u64, used: u64, plans_url: &str) -> String {
    format!("{plan} plan: {limit} notification emails per day, {used} used. See {plans_url}")
}

async fn post_notify(
    State(state): State<super::AppState>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let mcp = &state.mcp;
    let bytes = match axum::body::to_bytes(body, MAX_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return nostore_json(
                StatusCode::PAYLOAD_TOO_LARGE,
                "too_large",
                "request body is at most 16 KiB",
            );
        }
    };
    let parsed: NotifyBody = match serde_json::from_slice(&bytes) {
        Ok(parsed) => parsed,
        Err(_) => {
            return nostore_json(
                StatusCode::BAD_REQUEST,
                "invalid_argument",
                "body must be JSON {subject, text}",
            );
        }
    };
    if let Err(message) = notify::check_subject(&parsed.subject) {
        return nostore_json(StatusCode::BAD_REQUEST, "invalid_argument", &message);
    }
    if let Err(message) = notify::check_text(&parsed.text) {
        return nostore_json(StatusCode::BAD_REQUEST, "invalid_argument", &message);
    }
    let Some(token) = bearer(&headers) else {
        return nostore_json(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "a valid notify token is required",
        );
    };
    let Some(app_id) = notify::verify_token(&mcp.secrets_key, token) else {
        return nostore_json(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "a valid notify token is required",
        );
    };
    let Some(app) = crate::apps::get_by_id(&mcp.pool, &app_id)
        .await
        .unwrap_or(None)
    else {
        // The token is well-formed but the app is gone: deleting the app
        // invalidates its token. Same answer as a forged token.
        return nostore_json(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "a valid notify token is required",
        );
    };
    if notify::owner_banned(&mcp.pool, &app.owner_id)
        .await
        .unwrap_or(true)
    {
        return nostore_json(
            StatusCode::FORBIDDEN,
            "forbidden",
            "this app cannot send right now",
        );
    }
    if decide(&app) != Serving::Live {
        return nostore_json(
            StatusCode::FORBIDDEN,
            "forbidden",
            "this app is not currently serving",
        );
    }
    let Some(notify_from) = mcp.auth.config.notify_from.clone() else {
        return nostore_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "notify_unavailable",
            "notify email is not configured on this platform",
        );
    };
    let recipients = match notify::recipients(&mcp.pool, &app).await {
        Ok(recipients) => recipients,
        Err(_) => {
            return nostore_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                "unavailable",
                "could not load recipients right now",
            );
        }
    };
    if recipients.is_empty() {
        return (
            StatusCode::OK,
            [("content-type", "application/json")],
            serde_json::json!({"sent": 0}).to_string(),
        )
            .into_response();
    }
    let now = crate::apps::now_ms();
    // Per-app burst: 10 calls/minute, counted before the daily claim so a
    // burst never burns the day's budget one call at a time.
    match crate::auth::limits::check_and_record(
        &mcp.pool,
        &format!("notify-app:{}", app.id),
        "notify_burst",
        BURST_PER_MINUTE,
        BURST_WINDOW_MS,
        now,
    )
    .await
    {
        Ok(None) => {}
        Ok(Some(retry_after_s)) => {
            return nostore_json(
                StatusCode::TOO_MANY_REQUESTS,
                "rate_limited",
                &format!("slow down and try again in {retry_after_s}s"),
            );
        }
        Err(_) => {
            return nostore_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                "unavailable",
                "could not check the rate limit right now",
            );
        }
    }
    // Per-IP burst behind the tunnel, where the client IP is attested. On
    // localhost dev there is no trustworthy client key, so only the per-app
    // burst above applies.
    if mcp.auth.config.behind_tunnel {
        if let Some(ip) = crate::http::client_ip::cf_connecting_ip(&headers) {
            match crate::auth::limits::check_and_record(
                &mcp.pool,
                &format!("notify-ip:{ip}"),
                "notify_burst_ip",
                IP_BURST_PER_MINUTE,
                BURST_WINDOW_MS,
                now,
            )
            .await
            {
                Ok(None) => {}
                Ok(Some(retry_after_s)) => {
                    return nostore_json(
                        StatusCode::TOO_MANY_REQUESTS,
                        "rate_limited",
                        &format!("slow down and try again in {retry_after_s}s"),
                    );
                }
                Err(_) => {
                    return nostore_json(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "unavailable",
                        "could not check the rate limit right now",
                    );
                }
            }
        }
    }
    let plan = crate::mcp::tools::plan_of(&mcp.pool, &app.owner_id)
        .await
        .unwrap_or_else(|_| "free".to_string());
    let claim =
        match notify::claim_quota(&mcp.pool, &app.owner_id, &plan, recipients.len() as u64).await {
            Ok(claim) => claim,
            Err(_) => {
                return nostore_json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "unavailable",
                    "could not check the notify quota right now",
                );
            }
        };
    if !claim.admitted {
        return nostore_json(
            StatusCode::TOO_MANY_REQUESTS,
            "notify_limit",
            &limit_message(&plan, claim.limit, claim.used, &mcp.plans_url()),
        );
    }
    let parsed_from = crate::auth::email::EmailFrom::parse(&notify_from);
    let display = notify::sanitize_display(app.name.as_deref().unwrap_or(&app.slug));
    let display = if display.is_empty() {
        app.slug.clone()
    } else {
        display
    };
    let from = crate::auth::email::EmailFrom {
        name: format!("{display} via Outer"),
        address: parsed_from.address,
    };
    let text = notify::message_text(
        &parsed.text,
        &app.slug,
        &mcp.apps_domain,
        &notify::console_url(&mcp.auth.config.issuer, &app.slug),
    );
    let sent = notify::send_all(
        &mcp.auth.config.email,
        &from,
        &app.slug,
        &recipients,
        &parsed.subject,
        &text,
    )
    .await;
    (
        StatusCode::OK,
        [("content-type", "application/json")],
        serde_json::json!({"sent": sent}).to_string(),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    use crate::http::site;
    use crate::store::snapshot::StateSync;

    type Codes = crate::auth::test_support::Codes;

    async fn test_router(pool: sqlx::SqlitePool) -> (Router, Codes) {
        let (config, codes) = crate::auth::test_support::test_config();
        let auth = crate::auth::AuthState {
            pool: pool.clone(),
            config,
        };
        let mcp = crate::mcp::McpState::for_tests(pool.clone(), auth.clone());
        let router = crate::http::router(crate::http::AppState {
            pool: pool.clone(),
            sync: StateSync::new("test"),
            auth: auth.clone(),
            mcp,
            site: site::SiteDir::new(std::path::Path::new("/nonexistent-site")),
            legal: crate::http::legal::LegalDir::missing(),
        });
        (router, codes)
    }

    async fn pool() -> sqlx::SqlitePool {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("notify_http.sqlite"))
            .await
            .unwrap();
        std::mem::forget(dir);
        pool
    }

    async fn seed(pool: &sqlx::SqlitePool, slug: &str, app_id: &str, owner: &str) {
        sqlx::query(
            "INSERT INTO user (id, email, plan, lastActiveAt, createdAt, updatedAt) \
             VALUES (?1, ?2, 'free', 0, 0, 0)",
        )
        .bind(owner)
        .bind(format!("{owner}@example.com"))
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO app (id, slug, owner_id, uid, port, internal_port, \
             last_activity_at, created_at) \
             VALUES (?1, ?2, ?3, 300001, 20001, 20002, 0, 0)",
        )
        .bind(app_id)
        .bind(slug)
        .bind(owner)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn post(
        app: &Router,
        token: Option<&str>,
        body: serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        let mut req = Request::post("/v1/notify");
        if let Some(token) = token {
            req = req.header("authorization", format!("Bearer {token}"));
        }
        let res = app
            .clone()
            .oneshot(
                req.header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        (status, json)
    }

    #[tokio::test]
    async fn notify_sends_to_the_subscribed_owner() {
        let pool = pool().await;
        seed(&pool, "shop", "app1", "owner1").await;
        let (app, codes) = test_router(pool.clone()).await;
        let token = notify::derive_token(&crate::secrets::SecretsKey::test_key(), "app1");
        let (status, body) = post(
            &app,
            Some(&token),
            serde_json::json!({"subject": "New signup", "text": "someone signed up"}),
        )
        .await;
        assert_eq!(
            (status, &body),
            (StatusCode::OK, &serde_json::json!({"sent": 1}))
        );
        // The stored copy carries the caller's text plus the footer naming
        // the sender and the stop link (never a shared To list: one copy
        // per recipient, keyed by address).
        let stored = crate::auth::test_support::captured(&codes, "owner1@example.com");
        assert!(stored.contains("someone signed up"), "{stored}");
        assert!(stored.contains("Sent by shop."), "{stored}");
        assert!(stored.contains("/console?app=shop"), "{stored}");
        assert!(stored.contains("New signup"), "{stored}");
        // One delivered email burned one quota unit.
        assert_eq!(notify::sent_today(&pool, "owner1").await.unwrap(), 1);
    }

    #[tokio::test]
    async fn notify_rejects_forged_and_malformed_tokens() {
        let pool = pool().await;
        seed(&pool, "shop", "app1", "owner1").await;
        let (app, _codes) = test_router(pool.clone()).await;
        let key = crate::secrets::SecretsKey::test_key();
        let mut tampered = notify::derive_token(&key, "app1");
        tampered.pop();
        tampered.push('A');
        let other_app = notify::derive_token(&key, "app2");
        let body = serde_json::json!({"subject": "Hi", "text": "hello"});
        // No header, empty bearer, truncated, tampered, and a token minted
        // for a different (here missing) app: all 401, all the same shape.
        let cases: Vec<Option<String>> = vec![
            None,
            Some(String::new()),
            Some("ont_app1_AAAA".to_string()),
            Some(tampered),
            Some(other_app),
        ];
        for token in &cases {
            let (status, body) = post(&app, token.as_deref(), body.clone()).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{token:?}");
            assert_eq!(body["error"], "unauthorized");
        }
        // A token for a deleted app invalidates with the row.
        sqlx::query("DELETE FROM app WHERE id = 'app1'")
            .execute(&pool)
            .await
            .unwrap();
        let token = notify::derive_token(&key, "app1");
        let (status, body) = post(&app, Some(&token), body).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"], "unauthorized");
    }

    #[tokio::test]
    async fn notify_rejects_injection_subjects_and_oversize_bodies() {
        let pool = pool().await;
        seed(&pool, "shop", "app1", "owner1").await;
        let (app, _codes) = test_router(pool.clone()).await;
        let token = notify::derive_token(&crate::secrets::SecretsKey::test_key(), "app1");
        for subject in ["a\nb", "a\rb", "x".repeat(151).as_str()] {
            let (status, body) = post(
                &app,
                Some(&token),
                serde_json::json!({"subject": subject, "text": "hello"}),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{subject:?}");
            assert_eq!(body["error"], "invalid_argument");
        }
        let big = "t".repeat(MAX_BODY_BYTES);
        let (status, body) = post(
            &app,
            Some(&token),
            serde_json::json!({"subject": "Hi", "text": big}),
        )
        .await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(body["error"], "too_large");
    }

    #[tokio::test]
    async fn notify_refuses_non_live_apps_and_banned_owners() {
        let pool = pool().await;
        seed(&pool, "shop", "app1", "owner1").await;
        let (app, _codes) = test_router(pool.clone()).await;
        let token = notify::derive_token(&crate::secrets::SecretsKey::test_key(), "app1");
        let make_body = || serde_json::json!({"subject": "Hi", "text": "hello"});
        sqlx::query("UPDATE app SET desired_state = 'stopped' WHERE id = 'app1'")
            .execute(&pool)
            .await
            .unwrap();
        let (status, body) = post(&app, Some(&token), make_body()).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"], "forbidden");
        sqlx::query("UPDATE app SET desired_state = 'running' WHERE id = 'app1'")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE user SET banned = 1, banExpires = NULL WHERE id = 'owner1'")
            .execute(&pool)
            .await
            .unwrap();
        let (status, body) = post(&app, Some(&token), make_body()).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"], "forbidden");
    }

    #[tokio::test]
    async fn notify_503s_when_sending_is_unconfigured() {
        let pool = pool().await;
        seed(&pool, "shop", "app1", "owner1").await;
        let mut auth = crate::auth::test_support::test_state(pool.clone());
        auth.config.notify_from = None;
        let mcp = crate::mcp::McpState::for_tests(pool.clone(), auth.clone());
        let app = crate::http::router(crate::http::AppState {
            pool: pool.clone(),
            sync: StateSync::new("test"),
            auth: auth.clone(),
            mcp,
            site: site::SiteDir::new(std::path::Path::new("/nonexistent-site")),
            legal: crate::http::legal::LegalDir::missing(),
        });
        let token = notify::derive_token(&crate::secrets::SecretsKey::test_key(), "app1");
        let (status, body) = post(
            &app,
            Some(&token),
            serde_json::json!({"subject": "Hi", "text": "hello"}),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["error"], "notify_unavailable");
    }

    #[tokio::test]
    async fn notify_429s_past_the_daily_cap_with_the_plans_link() {
        let pool = pool().await;
        seed(&pool, "shop", "app1", "owner1").await;
        // Spend the whole Free budget (20) before the call.
        notify::claim_quota(&pool, "owner1", "free", 20)
            .await
            .unwrap();
        let (app, _codes) = test_router(pool.clone()).await;
        let token = notify::derive_token(&crate::secrets::SecretsKey::test_key(), "app1");
        let (status, body) = post(
            &app,
            Some(&token),
            serde_json::json!({"subject": "Hi", "text": "hello"}),
        )
        .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(body["error"], "notify_limit");
        assert!(
            body["message"].as_str().unwrap().contains("/account/plans"),
            "{body}"
        );
    }

    #[tokio::test]
    async fn notify_sends_nothing_when_nobody_subscribes() {
        let pool = pool().await;
        seed(&pool, "shop", "app1", "owner1").await;
        sqlx::query("UPDATE app SET notify_owner = 0 WHERE id = 'app1'")
            .execute(&pool)
            .await
            .unwrap();
        let (app, _codes) = test_router(pool.clone()).await;
        let token = notify::derive_token(&crate::secrets::SecretsKey::test_key(), "app1");
        let (status, body) = post(
            &app,
            Some(&token),
            serde_json::json!({"subject": "Hi", "text": "hello"}),
        )
        .await;
        assert_eq!(
            (status, &body),
            (StatusCode::OK, &serde_json::json!({"sent": 0}))
        );
        assert_eq!(notify::sent_today(&pool, "owner1").await.unwrap(), 0);
    }
}
