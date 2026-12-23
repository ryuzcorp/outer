//! Console: the web UI under `/console` (spec §13.1).
//!
//! Routes (platform host only; explicit Axum routes, so they win over the
//! site fallback in [`super::platform_fallback`]):
//!
//! - `GET /console/sign-in` + `POST /console/sign-in`: the web sign-in. The
//!   email step sends a code; the password step admits operator-listed review
//!   accounts (`OUTER_REVIEW_LOGINS_FILE`) with no code. Same rate limits, beta
//!   gate and terms acceptance as the OAuth steps ([`crate::auth`]); success
//!   mints a `__Host-outer_sid` session and redirects to `/console`.
//! - `GET /api/console/me`: `{email, plan}`.
//! - `GET /api/console/apps`: the caller's apps (same rows as MCP
//!   `list_apps`, plus `last_request_at` and the last deploy).
//! - `GET /api/console/apps/:slug`: the app plus its last 20 deploys.
//! - `GET /api/console/apps/:slug/actions?before=&limit=`: the agent
//!   action log, newest first (same rows as `actions::list`).
//! - `GET /api/console/apps/:slug/metrics?hours=`: requests, visitors,
//!   4xx/5xx, latency p50/p95, hourly buckets and top paths (same rows as
//!   `metrics::summary`; `hours` is 24, 168 or 720).
//! - `GET /api/console/apps/:slug/logs?since=&limit=`: the fleet's
//!   in-memory log ring merged with persisted lines (same lines as MCP `app_logs`).
//! - `GET /api/console/apps/:slug/errors?status=&source=`: grouped runtime
//!   errors plus the trailing-hour proxy 5xx (same rows as MCP `app_errors`).
//! - `POST /api/console/apps/:slug/browser-telemetry {on}`: the browser
//!   error-capture opt-out (every plan, owner only).
//! - `GET /api/console/apps/:slug/secrets`: the app's secret names plus
//!   `updated_at` (same rows as MCP `list_secrets`; values never leave the
//!   server — they are injected as Worker env vars at deploy time).
//! - `POST /api/console/apps/:slug/visibility {visibility}`: the MCP
//!   `set_visibility` path, including the shared Pro gate.
//! - `POST /api/console/apps/:slug/always-on {on}`: the MCP `set_always_on`
//!   path (Pro keep-warm), including the shared Pro gate.
//! - `POST /api/console/apps/:slug/access {mode, secret?}`: the MCP
//!   `set_access` path (Pro visitor gate), including the shared Pro gate.
//! - `POST /api/console/apps/:slug/adults-only {adults_only}`: the MCP
//!   `set_adults_only` path (adults-only 18+ flag, every plan).
//! - `POST /api/console/apps/:slug/delete {confirm}`: the MCP `delete_app`
//!   path; `confirm` must equal the slug.
//! - `PUT /api/console/apps/:slug/secrets/:name {value}` and
//!   `DELETE /api/console/apps/:slug/secrets/:name`: the MCP `set_secret` /
//!   `unset_secret` paths; values never leave the client again.
//! - `POST /api/console/apps/:slug/rollback {sha}`: the MCP `rollback`
//!   path, without waiting for the new deploy.
//! - `POST /api/console/sign-out`: deletes the session, clears the cookie.
//!
//! Rules: session cookie only (an `Authorization` header is ignored, never
//! honored); every app query is scoped to the signed-in account's apps, and
//! a foreign or unknown slug answers 404 exactly like a missing one (spec
//! §8.2); every `/api/console` request must carry
//! `Sec-Fetch-Site: same-origin` (403 otherwise, so a cross-site page cannot
//! drive the API off the user's cookie); JSON errors; `Cache-Control:
//! no-store` on everything.
//!
//!

pub mod account;
pub mod actions;
pub mod admin;
pub mod billing;
pub mod code;
pub mod collaborators;
pub mod data;
pub mod domains;
pub mod export;
pub mod notify;
pub mod observe;

use std::collections::HashMap;
use std::net::SocketAddr;

use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use maud::{html, Markup};
use serde::Deserialize;
use serde_json::json;

use crate::auth::{AccountRow, AuthState};
use crate::http::client_ip::client_ip;
use crate::mcp::tools::plan_of;
use crate::mcp::McpState;

pub fn router(state: super::AppState) -> Router<super::AppState> {
    Router::new()
        .route("/console/sign-in", get(sign_in_get).post(sign_in_post))
        .route("/api/console/me", get(api_me))
        .merge(admin::routes())
        .merge(admin::telemetry::routes())
        .merge(admin::users::routes())
        .route("/api/console/apps", get(api_apps))
        .route("/api/console/apps/{slug}", get(api_app))
        .route("/api/console/apps/{slug}/actions", get(api_actions))
        .route("/api/console/apps/{slug}/metrics", get(api_metrics))
        .route("/api/console/apps/{slug}/logs", get(api_logs))
        .route("/api/console/apps/{slug}/errors", get(api_errors))
        .route(
            "/api/console/apps/{slug}/browser-telemetry",
            post(api_browser_telemetry),
        )
        .route("/api/console/apps/{slug}/secrets", get(api_secrets))
        .merge(actions::routes())
        .merge(code::routes())
        .merge(admin::code::routes())
        .merge(admin::apps::routes())
        .merge(domains::routes())
        .merge(export::routes())
        .route("/api/console/sign-out", post(api_sign_out))
        .merge(observe::routes())
        .merge(account::routes())
        .merge(billing::routes())
        .merge(collaborators::routes())
        .merge(notify::routes())
        .with_state(state)
}

pub(crate) fn nostore_json(status: StatusCode, error: &str, message: &str) -> Response {
    (
        status,
        [
            ("cache-control", "no-store"),
            ("pragma", "no-cache"),
            ("content-type", "application/json"),
        ],
        json!({"error": error, "message": message}).to_string(),
    )
        .into_response()
}

/// The `user_message` variant (contract): the UI shows `user_message` in an
/// `alert`, and agents relay it word for word. Same codes as the MCP tools.
pub(crate) fn nostore_json_user(
    status: StatusCode,
    error: &str,
    message: impl Into<String>,
    user_message: impl Into<String>,
) -> Response {
    (
        status,
        [
            ("cache-control", "no-store"),
            ("pragma", "no-cache"),
            ("content-type", "application/json"),
        ],
        json!({"error": error, "message": message.into(), "user_message": user_message.into()})
            .to_string(),
    )
        .into_response()
}

/// The `payment_required` / `quota_exceeded` variant: same shape as
/// [`nostore_json_user`], plus the per-account `upgrade_url` checkout-starter
/// link the MCP refusals carry (spec §8.3), so the UI can offer the same
/// Upgrade button wherever a refusal names a price.
pub(crate) fn nostore_json_refusal(
    status: StatusCode,
    error: &str,
    message: impl Into<String>,
    user_message: impl Into<String>,
    upgrade_url: impl Into<String>,
) -> Response {
    (
        status,
        [
            ("cache-control", "no-store"),
            ("pragma", "no-cache"),
            ("content-type", "application/json"),
        ],
        json!({"error": error, "message": message.into(), "user_message": user_message.into(), "upgrade_url": upgrade_url.into()})
            .to_string(),
    )
        .into_response()
}
pub(crate) fn not_found() -> Response {
    nostore_json(StatusCode::NOT_FOUND, "not_found", "no such app")
}

/// `true` only when the request is a same-origin browser fetch. Browsers set
/// this header themselves; a cross-site page cannot spoof it, which is what
/// keeps the cookie-only API safe from CSRF.
pub(crate) fn fetch_ok(headers: &HeaderMap) -> bool {
    headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()) == Some("same-origin")
}

/// Shared with `console_data` (the D1/R2/DO panels): the same session,
/// same-origin and owner-scoped-404 checks as every other console API.
pub(crate) async fn guard(
    auth: &AuthState,
    headers: &HeaderMap,
) -> Result<AccountRow, Box<Response>> {
    let Some(session) = crate::auth::session_from_headers(headers) else {
        return Err(nostore_json(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "sign in at /console/sign-in",
        )
        .into());
    };
    let account = crate::auth::account_from_session(&auth.pool, &session)
        .await
        .map_err(|_| {
            Box::new(nostore_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                "unavailable",
                "sign-in is unavailable right now",
            ))
        })?;
    let Some(account) = account else {
        return Err(nostore_json(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "sign in at /console/sign-in",
        )
        .into());
    };
    if !fetch_ok(headers) {
        return Err(Box::new(nostore_json(
            StatusCode::FORBIDDEN,
            "forbidden",
            "same-origin requests only",
        )));
    }
    // Any authenticated Console session request counts as owner activity
    // (spec §7.8), throttled to one write per hour per account.
    crate::inactivity::touch_account(&auth.pool, &account.id, crate::apps::now_ms()).await;
    Ok(account)
}
/// The app `slug` names, visible to `account` as owner or collaborator
/// (Pro-gated: a downgrade hides the app again). Anything else is `None`,
/// and the caller answers 404 (spec §8.2).
pub(crate) async fn visible_app(
    mcp: &McpState,
    account: &AccountRow,
    slug: &str,
) -> anyhow::Result<Option<(crate::apps::App, crate::collaborators::Role)>> {
    let Some(app) = crate::apps::get_by_slug(&mcp.pool, slug).await? else {
        return Ok(None);
    };
    let role = crate::collaborators::role(
        &mcp.pool,
        &app.id,
        &app.owner_id,
        &account.id,
        &account.email,
    )
    .await?;
    Ok(role.map(|role| (app, role)))
}
/// What the caller may do with one app through the Console.
pub(crate) struct AuthorizedApp {
    pub account: AccountRow,
    pub app: crate::apps::App,
    pub role: crate::collaborators::Role,
    /// `true` when access comes from the admin override below (an admin
    /// acting on an app they neither own nor collaborate on). Handlers use
    /// this to attribute the audit row to the admin and to charge the app
    /// owner's plan, never the admin's.
    pub admin: bool,
}

/// Cap on admin-override accesses per admin per hour (reads and mutations
/// share it; it comfortably covers polling a few app views).
const ADMIN_ACT_LIMIT: u32 = 5_000;
const ADMIN_ACT_WINDOW_MS: i64 = 3_600_000;

/// Mark an audit summary as an admin act so the app's owner can tell it
/// apart in the activity log: `admin <email>: <summary>`. The `user_id`
/// column already carries the admin; the prefix makes it visible where the
/// log is rendered (the actions endpoint has no actor field).
pub(crate) fn audit_summary(account: &AccountRow, summary: &str, admin: bool) -> String {
    if admin {
        format!("admin {}: {summary}", account.email)
    } else {
        summary.to_string()
    }
}
/// Whose plan and quota a mutation charges: the app owner's when an admin
/// acts through the override, else the caller's. For owners the two are the
/// same account, so non-admin behavior is unchanged.
pub(crate) fn billing_id<'a>(
    account: &'a AccountRow,
    app: &'a crate::apps::App,
    admin: bool,
) -> &'a str {
    if admin {
        &app.owner_id
    } else {
        &account.id
    }
}

/// The single authorization point for Console app access (spec §15.3 admin
/// model): the owner/collaborator roles from [`visible_app`] as before, plus
/// one admin override. An admin whose session started inside
/// [`crate::auth::ADMIN_STEP_UP_MS`] (a fresh sign-in mints a fresh session
/// row) gets owner-equivalent access to any app. MCP tool calls never pass
/// through here, so the override is Console-only by construction.
///
/// `read_action` labels the audit row for a read (`None` for mutations: the
/// handler audits those itself). Reads on the caller's own apps are not
/// audited, exactly like today.
pub(crate) async fn authorized_app(
    mcp: &McpState,
    account: &AccountRow,
    headers: &HeaderMap,
    slug: &str,
    read_action: Option<&'static str>,
) -> Result<AuthorizedApp, Box<Response>> {
    match visible_app(mcp, account, slug).await {
        Ok(Some((app, role))) => Ok(AuthorizedApp {
            account: account.clone(),
            app,
            role,
            admin: false,
        }),
        Ok(None) => {
            if !crate::auth::is_admin(&mcp.auth.config, &account.email) {
                return Err(not_found().into());
            }
            // Step-up: the admin must have signed in recently. The sign-in
            // flow mints a new session, so this turns into "sign in again".
            let created_at = match crate::auth::session_from_headers(headers) {
                Some(session) => crate::auth::session_created_at(&mcp.pool, &session)
                    .await
                    .map_err(|_| {
                        Box::new(nostore_json(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "unavailable",
                            "could not check the session right now",
                        ))
                    })?,
                None => None,
            };
            let fresh = created_at.is_some_and(|created_at| {
                crate::auth::now_ms() - created_at <= crate::auth::ADMIN_STEP_UP_MS
            });
            if !fresh {
                return Err(nostore_json_user(
                    StatusCode::UNAUTHORIZED,
                    "reverify",
                    "admin session is stale; sign in again",
                    "Sign in again to continue viewing apps as an admin.",
                )
                .into());
            }
            admin_rate_limit(&mcp.pool, &account.email).await?;
            let Some(app) = crate::apps::get_by_slug(&mcp.pool, slug)
                .await
                .map_err(|_| {
                    Box::new(nostore_json(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "unavailable",
                        "could not load the app right now",
                    ))
                })?
            else {
                return Err(not_found().into());
            };
            if let Some(action) = read_action {
                crate::mcp::actions::record_console(
                    &mcp.pool,
                    &app.id,
                    &account.id,
                    action,
                    &format!("admin {}: {action} {slug}", account.email),
                    "ok",
                    None,
                    0,
                )
                .await;
            }
            Ok(AuthorizedApp {
                account: account.clone(),
                app,
                role: crate::collaborators::Role::Owner,
                admin: true,
            })
        }
        Err(_) => Err(nostore_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            "unavailable",
            "could not load the app right now",
        )
        .into()),
    }
}

/// The per-admin rate limit for override accesses (both directions of the
/// `rate_limit_events` ledger's subject/action pair). Over the limit answers
/// 429; a ledger failure answers 500 rather than silently skipping the
/// limit.
async fn admin_rate_limit(pool: &sqlx::SqlitePool, admin_email: &str) -> Result<(), Box<Response>> {
    let now = crate::auth::now_ms();
    match crate::auth::limits::check_and_record(
        pool,
        &format!("admin-act:{admin_email}"),
        "console_admin_act",
        ADMIN_ACT_LIMIT,
        ADMIN_ACT_WINDOW_MS,
        now,
    )
    .await
    {
        Ok(None) => Ok(()),
        Ok(Some(retry_after_s)) => Err(nostore_json(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            &format!("slow down and try again in {retry_after_s}s"),
        )
        .into()),
        Err(_) => Err(nostore_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            "unavailable",
            "could not check the rate limit right now",
        )
        .into()),
    }
}

/// Cap on account writes per admin per minute: bans, unbans and deletes
/// share one ledger. Destructive calls stay cheap for the operator but
/// expensive to abuse with a stolen session.
pub(super) const WRITE_LIMIT: u32 = 30;
pub(super) const WRITE_WINDOW_MS: i64 = 60_000;

pub(super) async fn check_write_rate_limit(
    pool: &sqlx::SqlitePool,
    admin_email: &str,
) -> Result<(), Box<Response>> {
    let now = crate::auth::now_ms();
    match crate::auth::limits::check_and_record(
        pool,
        &format!("admin-users-write:{admin_email}"),
        "console_admin_users_write",
        WRITE_LIMIT,
        WRITE_WINDOW_MS,
        now,
    )
    .await
    {
        Ok(None) => Ok(()),
        Ok(Some(retry_after_s)) => Err(nostore_json(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            &format!("slow down and try again in {retry_after_s}s"),
        )
        .into()),
        Err(_) => Err(nostore_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            "unavailable",
            "could not check the rate limit right now",
        )
        .into()),
    }
}

async fn api_me(State(state): State<super::AppState>, headers: HeaderMap) -> Response {
    let mcp = &state.mcp;
    let account = match guard(&mcp.auth, &headers).await {
        Ok(account) => account,
        Err(res) => return *res,
    };
    let plan = plan_of(&mcp.pool, &account.id)
        .await
        .unwrap_or_else(|_| "free".into());
    let is_admin = crate::auth::is_admin(&mcp.auth.config, &account.email);
    (
        StatusCode::OK,
        [
            ("cache-control", "no-store"),
            ("content-type", "application/json"),
        ],
        json!({"email": account.email, "plan": plan, "is_admin": is_admin}).to_string(),
    )
        .into_response()
}

/// The `guard` plus the admin check. Signed-in non-admins get the same 404
/// as an unknown slug — a 403 would oracle the admin surface (the admin
/// app directory already hides behind 404 for this reason). Unauthenticated
/// callers still get 401 from `guard`, and cross-site requests 403.
pub(crate) async fn admin_guard(
    auth: &AuthState,
    headers: &HeaderMap,
) -> Result<AccountRow, Box<Response>> {
    let account = guard(auth, headers).await?;
    if !crate::auth::is_admin(&auth.config, &account.email) {
        return Err(not_found().into());
    }
    Ok(account)
}

/// The `admin_guard` plus the step-up check from [`authorized_app`]: the
/// admin's session started inside [`crate::auth::ADMIN_STEP_UP_MS`]. Console
/// admin writes that act on accounts (bans, unbans, deletes) refuse stale
/// sessions with 401 `reverify` — sign in again — exactly like acting on a
/// foreign app does. Reads stay on [`admin_guard`].
pub(crate) async fn admin_guard_fresh(
    auth: &AuthState,
    headers: &HeaderMap,
) -> Result<AccountRow, Box<Response>> {
    let account = admin_guard(auth, headers).await?;
    let created_at = match crate::auth::session_from_headers(headers) {
        Some(session) => crate::auth::session_created_at(&auth.pool, &session)
            .await
            .map_err(|_| {
                Box::new(nostore_json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "unavailable",
                    "could not check the session right now",
                ))
            })?,
        None => None,
    };
    let fresh = created_at.is_some_and(|created_at| {
        crate::auth::now_ms() - created_at <= crate::auth::ADMIN_STEP_UP_MS
    });
    if !fresh {
        return Err(nostore_json_user(
            StatusCode::UNAUTHORIZED,
            "reverify",
            "admin session is stale; sign in again",
            "Sign in again to manage accounts as an admin.",
        )
        .into());
    }
    Ok(account)
}

/// The admin write reason, truncated once per handler: callers pass this
/// value to both the domain function and the audit summary, so a long
/// reason cannot land in full in one row and truncated in the other.
pub(crate) fn admin_reason(raw: &str) -> String {
    raw.trim().chars().take(500).collect()
}
/// Audit one console mutation, fail-closed on the admin-override path: when
/// `admin` is true the audit insert must land — a failure logs loudly and
/// the caller answers 500 instead of reporting success. Owner and
/// collaborator paths keep the existing best-effort behaviour. Note the
/// ordering: the mutation itself runs first (most console mutations have
/// non-transactional side effects — deploys, DNS, fleet stops — so the
/// audit cannot gate them), which means a failed admin audit surfaces as
/// a loud 500 for an already-applied change, never as silent success.
/// Where the mutation is truly gateable it is gated before: `api_delete`
/// writes its durable `account_action` row first and keeps the app when
/// the insert fails.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn audit_mutation(
    pool: &sqlx::SqlitePool,
    app_id: &str,
    account: &AccountRow,
    tool: &str,
    summary: &str,
    outcome: &str,
    error_code: Option<&str>,
    duration_ms: i64,
    admin: bool,
) -> Result<(), Box<Response>> {
    if !admin {
        crate::mcp::actions::record_console(
            pool,
            app_id,
            &account.id,
            tool,
            summary,
            outcome,
            error_code,
            duration_ms,
        )
        .await;
        return Ok(());
    }
    if let Err(err) = crate::mcp::actions::try_record_console(
        pool,
        app_id,
        &account.id,
        tool,
        summary,
        outcome,
        error_code,
        duration_ms,
    )
    .await
    {
        tracing::error!(user = %account.id, tool, error = %format!("{err:#}"), "admin console action audit failed");
        return Err(nostore_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            "unavailable",
            "could not record the admin action right now",
        )
        .into());
    }
    Ok(())
}

/// Audit one refused console mutation: best-effort for everyone — refusing
/// is already the closed outcome — but a lost row on the admin path logs
/// loudly.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn audit_console_refusal(
    pool: &sqlx::SqlitePool,
    app_id: &str,
    account: &AccountRow,
    tool: &str,
    summary: &str,
    error_code: Option<&str>,
    duration_ms: i64,
    admin: bool,
) {
    if let Err(err) = crate::mcp::actions::try_record_console(
        pool,
        app_id,
        &account.id,
        tool,
        summary,
        "error",
        error_code,
        duration_ms,
    )
    .await
    {
        if admin {
            tracing::error!(user = %account.id, tool, error = %format!("{err:#}"), "admin console refusal audit failed");
        } else {
            tracing::warn!(user = %account.id, tool, error = %format!("{err:#}"), "console refusal audit failed");
        }
    }
}

/// One hosted production attempt in the console deploy keys: the Noite
/// attempt id, sha, Outer status, the failure message when the backend
/// names one, and timestamps when Noite serves them (beta.28+; absent
/// reads as unknown, never a zero date). No findings ride along: the
/// content gate keeps its verdicts in `moderation_check`, not on the
/// attempt.
fn hosted_deploy_json(info: &crate::platform::DeploymentInfo) -> serde_json::Value {
    let mut v = json!({
        "deploy_id": info.deploy_id,
        "sha": info.sha,
        "status": info.status,
        "created_at": info.created_at_ms,
    });
    if let Some(error) = info.error.as_deref() {
        v["message"] = json!(error);
    }
    // Prefer the backend's own duration; older pins omit it, so fall back
    // to the finished-created window when both stamps are present.
    let duration = info.duration_ms.or_else(|| {
        info.finished_at_ms
            .zip(info.created_at_ms)
            .map(|(finished, created)| (finished - created).max(0))
    });
    if let Some(duration) = duration {
        v["duration_ms"] = json!(duration);
    }
    v
}

fn deploy_brief(info: &crate::platform::DeploymentInfo) -> serde_json::Value {
    let mut v = json!({"sha": info.sha, "status": info.status});
    if let Some(at) = info.finished_at_ms.or(info.created_at_ms) {
        v["at"] = json!(at);
    }
    let duration = info.duration_ms.or_else(|| {
        info.finished_at_ms
            .zip(info.created_at_ms)
            .map(|(finished, created)| (finished - created).max(0))
    });
    if let Some(duration) = duration {
        v["duration_ms"] = json!(duration);
    }
    v
}

/// Newest-first hosted production attempts for one app (`console:deploys`
/// grant). A Noite failure is the caller's 503, like the errors view:
/// hosted apps never fall back to local rows.
async fn hosted_deploys(
    mcp: &crate::mcp::McpState,
    app: &crate::apps::App,
    limit: u16,
) -> Result<Vec<crate::platform::DeploymentInfo>, crate::platform::PlatformError> {
    let Some(backend) = crate::platform::data::backend(mcp, app)? else {
        return Err(crate::platform::PlatformError::Internal(anyhow::anyhow!(
            "no hosted backend for app {}",
            app.slug
        )));
    };
    backend
        .0
        .deployments_for(&backend.1, false, limit, "console:deploys")
        .await
}

/// The newest hosted attempt on one surface, or `None` before its first
/// deploy (or when Noite is unreachable — the list views stay resilient
/// and show no deploy rather than failing the whole page).
async fn hosted_latest(
    mcp: &crate::mcp::McpState,
    app: &crate::apps::App,
    preview: bool,
) -> Option<crate::platform::DeploymentInfo> {
    crate::platform::latest_attempt_for(mcp, app, preview, "console:deploys")
        .await
        .ok()
        .flatten()
}

async fn api_apps(State(state): State<super::AppState>, headers: HeaderMap) -> Response {
    let mcp = &state.mcp;
    let account = match guard(&mcp.auth, &headers).await {
        Ok(account) => account,
        Err(res) => return *res,
    };
    let apps = match crate::apps::list(&mcp.pool).await {
        Ok(apps) => apps,
        Err(_) => {
            return nostore_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                "unavailable",
                "could not list apps right now",
            );
        }
    };
    let mut out = Vec::new();
    for app in &apps {
        // Owners match inline; collaborators read their row (Pro-gated, so
        // a downgrade hides the app from the rail again).
        let role = match crate::collaborators::role(
            &mcp.pool,
            &app.id,
            &app.owner_id,
            &account.id,
            &account.email,
        )
        .await
        {
            Ok(role) => role,
            Err(_) => {
                return nostore_json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "unavailable",
                    "could not list apps right now",
                );
            }
        };
        let Some(role) = role else { continue };
        let last = hosted_latest(mcp, app, false).await;
        let status =
            crate::mcp::tools::apps::app_status(app, last.as_ref().map(|r| r.status.as_str()));
        let mut v = json!({
            "slug": app.slug,
            "url": mcp.app_url(&app.slug),
            "role": match role {
                crate::collaborators::Role::Owner => "owner",
                crate::collaborators::Role::Collaborator => "collaborator",
            },
            "visibility": app.visibility.as_str(),
            "access": app.access_mode.as_str(),
            "adults_only": app.adults_only,
            "status": status,
            "last_request_at": app.last_request_at,
        });
        // Inactivity deadline (spec §7.8) when it applies; Pro-owned apps
        // carry no key. The owner row is one indexed lookup per app.
        let (owner_plan, owner_last) =
            crate::inactivity::owner_clock(&mcp.pool, &app.owner_id).await;
        if let Some(deletes_at) = crate::inactivity::deletes_at_ms(
            app.last_activity_at,
            owner_last,
            &owner_plan,
            app.expired_at,
            app.downgraded_stopped_at,
            mcp.inactivity,
        ) {
            v["deletes_at"] = json!(deletes_at);
        }
        if let Some(last) = last {
            v["last_deploy"] = deploy_brief(&last);
        }
        out.push(v);
    }
    (
        StatusCode::OK,
        [
            ("cache-control", "no-store"),
            ("content-type", "application/json"),
        ],
        json!({"apps": out}).to_string(),
    )
        .into_response()
}

async fn api_app(
    State(state): State<super::AppState>,
    headers: HeaderMap,
    Path(slug): Path<String>,
) -> Response {
    let mcp = &state.mcp;
    let account = match guard(&mcp.auth, &headers).await {
        Ok(account) => account,
        Err(res) => return *res,
    };
    let authz = match authorized_app(mcp, &account, &headers, &slug, Some("app")).await {
        Ok(authz) => authz,
        Err(res) => return *res,
    };
    let app = authz.app;
    let role = authz.role;
    let last = hosted_latest(mcp, &app, false).await;
    let status =
        crate::mcp::tools::apps::app_status(&app, last.as_ref().map(|r| r.status.as_str()));
    // The action log and metrics live behind their own endpoints, so this
    // object stays small and each panel loads independently.
    let attempts = match hosted_deploys(mcp, &app, 20).await {
        Ok(attempts) => attempts,
        Err(_) => {
            return nostore_json(
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "could not load deploys right now",
            );
        }
    };
    // Newest first, like the local list was: the failed attempt a
    // `deploy_failed` alert names sits on top.
    let deploys: Vec<serde_json::Value> = attempts.iter().map(hosted_deploy_json).collect();
    let preview = match crate::preview::preview_of(&app) {
        Some(preview) => {
            let status = hosted_latest(mcp, &app, true)
                .await
                .map(|info| info.status)
                .unwrap_or_else(|| "building".to_string());
            Some(json!({
                "url": crate::preview::preview_url(
                    &mcp.app_scheme,
                    &app.slug,
                    &mcp.apps_domain,
                    &mcp.app_port_suffix,
                ),
                "sha": preview.sha,
                "status": status,
                "updated_at": preview.updated_at_ms,
            }))
        }
        None => None,
    };
    let mut v = json!({
        "slug": app.slug,
        "url": mcp.app_url(&app.slug),
        "role": match role {
            crate::collaborators::Role::Owner => "owner",
            crate::collaborators::Role::Collaborator => "collaborator",
        },
        "visibility": app.visibility.as_str(),
        "access": app.access_mode.as_str(),
        "adults_only": app.adults_only,
        "browser_telemetry": app.browser_telemetry,
        "status": status,
        "last_request_at": app.last_request_at,
        "deploys": deploys,
        "preview": preview,
    });
    // The caller's own notify-email subscription (feature F3): the per-app
    // bit ANDed with the link opt-outs and the account-level `app_messages`
    // switch, so the card shows the true state. Best effort like the rest
    // of this object: a lookup failure falls back to the raw per-app bit
    // rather than failing the page.
    let (notify, account_muted) = match notify::own_notify(
        &mcp.pool,
        &mcp.unsub_key,
        &app,
        role,
        &account.id,
        &account.email,
        authz.admin,
    )
    .await
    {
        Ok(own) => (own.notify, own.account_muted),
        Err(_) => (
            match role {
                crate::collaborators::Role::Owner => app.notify_owner,
                crate::collaborators::Role::Collaborator => false,
            },
            false,
        ),
    };
    v["notify"] = json!(notify);
    v["notify_account_muted"] = json!(account_muted);
    // Inactivity deadline (spec §7.8) when it applies; Pro-owned apps
    // carry no key.
    let (owner_plan, owner_last) = crate::inactivity::owner_clock(&mcp.pool, &app.owner_id).await;
    if let Some(deletes_at) = crate::inactivity::deletes_at_ms(
        app.last_activity_at,
        owner_last,
        &owner_plan,
        app.expired_at,
        app.downgraded_stopped_at,
        mcp.inactivity,
    ) {
        v["deletes_at"] = json!(deletes_at);
    }
    v["admin"] = json!(authz.admin);
    (
        StatusCode::OK,
        [
            ("cache-control", "no-store"),
            ("content-type", "application/json"),
        ],
        v.to_string(),
    )
        .into_response()
}

/// Parse the console logs query into a validated [`LogFilter`](crate::platform::observe::LogFilter)
/// plus cursor. Bounds: `q` at most 200 chars, `limit` 1–500, `stream` one
/// of `stdout|stderr`, `level` one of `error|warn|info`, `from`/`to` unix
/// milliseconds, `before` a seq cursor for `Load older`. Anything else is
/// a 400 — the filters shape SQL-adjacent reads, so unknown values refuse
/// loudly instead of silently returning everything.
pub(crate) fn logs_query(
    query: &HashMap<String, String>,
) -> Result<
    (
        crate::platform::observe::LogFilter,
        crate::platform::observe::LogCursor,
        usize,
    ),
    Box<Response>,
> {
    use crate::platform::observe::{LogCursor, LogFilter};
    let bad =
        |message: &str| Box::new(nostore_json(StatusCode::BAD_REQUEST, "bad_filter", message));
    let q = match query.get("q") {
        Some(q) if q.chars().count() > 200 => return Err(bad("q is at most 200 characters")),
        Some(q) if q.is_empty() => None,
        Some(q) => Some(q.clone()),
        None => None,
    };
    let stream = match query.get("stream").map(String::as_str) {
        None | Some("") => None,
        Some("stdout") | Some("stderr") => query.get("stream").cloned(),
        Some(_) => return Err(bad("stream is stdout or stderr")),
    };
    let level = match query.get("level").map(String::as_str) {
        None | Some("") => None,
        Some("error") | Some("warn") | Some("info") => query.get("level").cloned(),
        Some(_) => return Err(bad("level is error, warn or info")),
    };
    let parse_ms = |key: &str| -> Result<Option<i64>, Box<Response>> {
        let Some(raw) = query.get(key) else {
            return Ok(None);
        };
        if raw.is_empty() {
            return Ok(None);
        }
        raw.parse::<i64>()
            .map(Some)
            .map_err(|_| bad("from/to are unix milliseconds"))
    };
    let from = parse_ms("from")?;
    let to = parse_ms("to")?;
    if let (Some(from), Some(to)) = (from, to) {
        if from > to {
            return Err(bad("from is past to"));
        }
    }
    let since = query.get("since").and_then(|s| s.parse::<u64>().ok());
    let before = query.get("before").and_then(|s| s.parse::<u64>().ok());
    let cursor = match (since, before) {
        (Some(seq), _) => LogCursor::Since(seq),
        (None, Some(seq)) => LogCursor::Before(seq),
        (None, None) => LogCursor::Tail,
    };
    let limit = query
        .get("limit")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(100)
        .clamp(1, 500);
    Ok((
        LogFilter {
            q,
            stream,
            level,
            from,
            to,
        },
        cursor,
        limit,
    ))
}

async fn api_logs(
    State(state): State<super::AppState>,
    headers: HeaderMap,
    Path(slug): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let mcp = &state.mcp;
    let account = match guard(&mcp.auth, &headers).await {
        Ok(account) => account,
        Err(res) => return *res,
    };
    let authz = match authorized_app(mcp, &account, &headers, &slug, Some("logs")).await {
        Ok(authz) => authz,
        Err(res) => return *res,
    };
    let app = authz.app;
    let (filter, cursor, limit) = match logs_query(&query) {
        Ok(parsed) => parsed,
        Err(res) => return *res,
    };
    // Hosted apps read Noite's journal, never the local native tables: a
    // Noite failure is a 503, not a silent stale 200 (same rule as errors).
    let result = match crate::platform::data::backend(mcp, &app) {
        Ok(Some(backend)) => {
            crate::platform::observe::log_entries(&backend, &filter, cursor, limit, "console:logs")
                .await
        }
        Ok(None) => Err(crate::platform::PlatformError::Internal(anyhow::anyhow!(
            "no hosted backend for app {}",
            app.slug
        ))),
        Err(error) => Err(error),
    };
    match result {
        Ok(lines) => {
            let next_since = lines.last().map(|l| l.seq);
            let lines: Vec<serde_json::Value> = lines.iter().map(|l| l.to_json()).collect();
            (
                StatusCode::OK,
                [
                    ("cache-control", "no-store"),
                    ("content-type", "application/json"),
                ],
                json!({"lines": lines, "next_since": next_since}).to_string(),
            )
                .into_response()
        }
        Err(_) => nostore_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "could not load logs right now",
        ),
    }
}

/// `GET /api/console/apps/:slug/errors?status=&source=`: the app's grouped
/// runtime errors, newest first, plus the proxy 5xx count over the trailing
/// hour (same rows as MCP `app_errors`). `status` is `open`, `resolved` or
/// `ignored`; `source` is `server` or `browser`; unset returns every value,
/// anything else is a 400.
async fn api_errors(
    State(state): State<super::AppState>,
    headers: HeaderMap,
    Path(slug): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let mcp = &state.mcp;
    let account = match guard(&mcp.auth, &headers).await {
        Ok(account) => account,
        Err(res) => return *res,
    };
    let authz = match authorized_app(mcp, &account, &headers, &slug, Some("errors")).await {
        Ok(authz) => authz,
        Err(res) => return *res,
    };
    let app = authz.app;
    let status = query.get("status").map(String::as_str);
    if let Some(status) = status {
        if !matches!(status, "open" | "resolved" | "ignored") {
            return nostore_json(
                StatusCode::BAD_REQUEST,
                "bad_status",
                "status must be one of open, resolved, ignored",
            );
        }
    }
    let source = query.get("source").map(String::as_str);
    if let Some(source) = source {
        if !matches!(source, "server" | "browser") {
            return nostore_json(
                StatusCode::BAD_REQUEST,
                "bad_source",
                "source must be one of server, browser",
            );
        }
    }
    let result = match crate::platform::data::backend(mcp, &app) {
        Ok(Some(backend)) => {
            crate::platform::observe::overview(&backend, status, source, "console:errors").await
        }
        Ok(None) => Err(crate::platform::PlatformError::Internal(anyhow::anyhow!(
            "no hosted backend for app {}",
            app.slug
        ))),
        Err(error) => Err(error),
    };
    match result {
        Ok(page) => ok_json(page.console()),
        Err(_) => nostore_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "could not load errors right now",
        ),
    }
}

#[derive(Debug, Deserialize)]
struct BrowserTelemetryBody {
    on: bool,
}

/// `POST /api/console/apps/:slug/browser-telemetry {on}`: the browser
/// error-capture opt-out (F2). Owner only, like the other settings cards;
/// unlike keep-warm there is no Pro gate — the flag is every plan's.
/// `on` keeps the page beacon injected and reporting;
/// `off` removes the injection and the beacon drops its reports.
/// Hosted apps write Noite first (the `apply_*` settings order) and the
/// local row follows only a confirmed patch; native apps stay local.
async fn api_browser_telemetry(
    State(state): State<super::AppState>,
    headers: HeaderMap,
    Path(slug): Path<String>,
    axum::Json(body): axum::Json<BrowserTelemetryBody>,
) -> Response {
    let mcp = &state.mcp;
    let account = match guard(&mcp.auth, &headers).await {
        Ok(account) => account,
        Err(res) => return *res,
    };
    // Mutations audit themselves, so no read label.
    let authz = match authorized_app(mcp, &account, &headers, &slug, None).await {
        Ok(authz) => authz,
        Err(res) => return *res,
    };
    if authz.role != crate::collaborators::Role::Owner {
        return nostore_json_user(
            StatusCode::FORBIDDEN,
            "forbidden",
            format!("only the app owner may change {slug:?} this way"),
            "Only the app owner can do that. Collaborators can read and deploy, but not change these settings.",
        );
    }
    let app = authz.app;
    // Hosted resolution fails closed: a `noite` row without a client or
    // hosted id is an internal error, never a silent local flip.
    let hosted = match crate::platform::settings::for_app(mcp, &app) {
        Ok(hosted) => hosted,
        Err(_) => {
            return nostore_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                "unavailable",
                "could not save that right now",
            );
        }
    };
    if crate::platform::settings::apply_browser_telemetry(&mcp.pool, hosted.as_ref(), &app, body.on)
        .await
        .is_err()
    {
        return nostore_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            "unavailable",
            "could not save that right now",
        );
    }
    let summary = audit_summary(
        &account,
        &format!(
            "set_browser_telemetry {}",
            if body.on { "on" } else { "off" }
        ),
        authz.admin,
    );
    if let Err(res) = audit_mutation(
        &mcp.pool,
        &app.id,
        &account,
        "set_browser_telemetry",
        &summary,
        "ok",
        None,
        0,
        authz.admin,
    )
    .await
    {
        return *res;
    }
    ok_json(json!({"browser_telemetry": body.on}))
}
/// `GET /api/console/apps/:slug/secrets`: the app's secret names plus
/// `updated_at`, ordered by name. Values never leave the server. The caller
/// must see the app (see `visible_app`): anything else answers 404 exactly
/// like a missing app.
async fn api_secrets(
    State(state): State<super::AppState>,
    headers: HeaderMap,
    Path(slug): Path<String>,
) -> Response {
    let mcp = &state.mcp;
    let account = match guard(&mcp.auth, &headers).await {
        Ok(account) => account,
        Err(res) => return *res,
    };
    let authz = match authorized_app(mcp, &account, &headers, &slug, Some("secrets")).await {
        Ok(authz) => authz,
        Err(res) => return *res,
    };
    let app = authz.app;
    let rows = match crate::platform::settings::for_app(mcp, &app) {
        Ok(Some(hosted)) => hosted.list_env("console:secrets").await.map(|rows| {
            rows.into_iter()
                .map(|s| json!({"name": s.name, "updated_at": s.updated_at}))
                .collect::<Vec<_>>()
        }),
        Ok(None) => Err(crate::platform::PlatformError::Internal(anyhow::anyhow!(
            "the native backend was removed"
        ))),
        Err(err) => Err(err),
    };
    match rows {
        Ok(secrets) => ok_json(json!({"secrets": secrets})),
        Err(_) => nostore_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            "unavailable",
            "could not load secrets right now",
        ),
    }
}

/// `GET /api/console/apps/:slug/actions`: the app's agent action log,
/// newest first. `before` is the opaque `<created_at>:<id>` cursor of the
/// last row on the previous page; `limit` defaults to 20 and clamps to
/// 1–100. Answers `{actions, next?}` where `next` is the cursor for the
/// following page. The caller must see the app (see `visible_app`):
/// anything else answers 404 exactly like a missing app.
async fn api_actions(
    State(state): State<super::AppState>,
    headers: HeaderMap,
    Path(slug): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let mcp = &state.mcp;
    let account = match guard(&mcp.auth, &headers).await {
        Ok(account) => account,
        Err(res) => return *res,
    };
    let authz = match authorized_app(mcp, &account, &headers, &slug, Some("actions")).await {
        Ok(authz) => authz,
        Err(res) => return *res,
    };
    let app = authz.app;
    let limit = query
        .get("limit")
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(20)
        .clamp(1, 100);
    let before = match query.get("before") {
        None => None,
        Some(raw) => match parse_action_cursor(raw) {
            Some(cursor) => Some(cursor),
            None => {
                return nostore_json(
                    StatusCode::BAD_REQUEST,
                    "bad_cursor",
                    "before must be the next cursor from the previous page",
                );
            }
        },
    };
    // One extra row tells a full page from the last one.
    let rows = match crate::mcp::actions::list(&mcp.pool, &app.id, before, limit + 1).await {
        Ok(rows) => rows,
        Err(_) => {
            return nostore_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                "unavailable",
                "could not load the action log right now",
            );
        }
    };
    let (page, next) = match rows.len() as u64 > limit {
        true => (&rows[..limit as usize], {
            let last = &rows[limit as usize - 1];
            Some(action_cursor(last.created_at, &last.id))
        }),
        false => (&rows[..], None),
    };
    let actions: Vec<serde_json::Value> = page
        .iter()
        .map(|row| {
            serde_json::json!({
                "id": row.id,
                "at": row.created_at,
                "tool": row.tool,
                "summary": row.summary,
                "outcome": row.outcome,
                "error_code": row.error_code,
                "duration_ms": row.duration_ms,
                "by": row.client_label,
            })
        })
        .collect();
    ok_json(json!({"actions": actions, "next": next}))
}

/// Parse the opaque `before` cursor back into the `(created_at, id)` pair
/// that `actions::list` pages on. Anything else is a 400.
pub(crate) fn parse_action_cursor(raw: &str) -> Option<(i64, String)> {
    let (at, id) = raw.split_once(':')?;
    let at: i64 = at.parse().ok()?;
    if at < 0 || id.is_empty() || id.contains(':') {
        return None;
    }
    Some((at, id.to_string()))
}

/// Render one `actions::list` page edge as the opaque `before` cursor.
pub(crate) fn action_cursor(created_at: i64, id: &str) -> String {
    format!("{created_at}:{id}")
}

/// `GET /api/console/apps/:slug/metrics?hours=`: the `metrics::summary`
/// view over 24 h, 7 d or 30 d. Anything but `24|168|720` is a 400.
async fn api_metrics(
    State(state): State<super::AppState>,
    headers: HeaderMap,
    Path(slug): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let mcp = &state.mcp;
    let account = match guard(&mcp.auth, &headers).await {
        Ok(account) => account,
        Err(res) => return *res,
    };
    let authz = match authorized_app(mcp, &account, &headers, &slug, Some("metrics")).await {
        Ok(authz) => authz,
        Err(res) => return *res,
    };
    let app = authz.app;
    let hours: i64 = match query.get("hours").and_then(|s| s.parse().ok()) {
        Some(hours @ (24 | 168 | 720)) => hours,
        _ => {
            return nostore_json(
                StatusCode::BAD_REQUEST,
                "bad_hours",
                "hours must be one of 24, 168, 720",
            );
        }
    };
    // Hosted apps read Noite's summary, never the local native tables: a
    // Noite failure is a 503, not a silent stale 200 (same rule as errors).
    let result = match crate::platform::data::backend(mcp, &app) {
        Ok(Some(backend)) => {
            crate::platform::observe::metrics_summary(&backend, hours, "console:metrics")
                .await
                .map_err(|_| ())
        }
        Ok(None) => Err(()),
        Err(_) => Err(()),
    };
    match result {
        Ok(summary) => ok_json(serde_json::to_value(summary).unwrap_or(json!({}))),
        Err(_) => nostore_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "could not load metrics right now",
        ),
    }
}

/// A 200 JSON answer with the same `no-store` rules as the error shape.
pub(crate) fn ok_json(body: serde_json::Value) -> Response {
    (
        StatusCode::OK,
        [
            ("cache-control", "no-store"),
            ("content-type", "application/json"),
        ],
        body.to_string(),
    )
        .into_response()
}
async fn api_sign_out(State(state): State<super::AppState>, headers: HeaderMap) -> Response {
    let mcp = &state.mcp;
    let Some(session) = crate::auth::session_from_headers(&headers) else {
        return nostore_json(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "no session to sign out",
        );
    };
    // Same-origin gate, like every other /api/console request.
    if !fetch_ok(&headers) {
        return nostore_json(
            StatusCode::FORBIDDEN,
            "forbidden",
            "same-origin requests only",
        );
    }
    let hash = crate::auth::session_hash(&session);
    sqlx::query("DELETE FROM session WHERE token = ?")
        .bind(&hash)
        .execute(&mcp.pool)
        .await
        .ok();
    (
        StatusCode::OK,
        [
            ("cache-control", "no-store"),
            ("content-type", "application/json"),
            ("set-cookie", &crate::auth::clear_session_cookie() as &str),
        ],
        json!({"signed_out": true}).to_string(),
    )
        .into_response()
}

// --- Sign-in pages ---------------------------------------------------------

pub(crate) const SIGNIN_CSP: &str = "default-src 'none'; base-uri 'none'; form-action 'self'; \
    frame-ancestors 'none'; style-src 'unsafe-inline'";

pub(crate) fn layout(title: &str, body: Markup) -> Markup {
    html! {
        (maud::DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                meta name="robots" content="noindex, nofollow";
                title { (title) " · Outer console" }
            }
            body style="font-family:system-ui,sans-serif;max-width:28rem;margin:4rem auto;padding:0 1rem;color:#111" {
                h1 style="font-size:1.25rem" { "Outer console" }
                (body)
            }
        }
    }
}

/// The post-sign-in destination a `next` form field names: only a local
/// path (starts with a single `/`, no `//`, no `\`, no scheme, no control
/// characters). Anything else falls back to `/console`, so an attacker
/// cannot turn sign-in into an open redirect.
fn safe_next(next: Option<&str>) -> String {
    outer_guards::safe_next(next)
}

/// Hidden inputs carrying first-touch signup attribution through the
/// sign-in forms (`utm_source`, `utm_medium`, `utm_campaign`, `ref`,
/// `src_ref`, `src_lang`). Only known values ride along; the server
/// re-validates everything before storing it on the new account.
fn attribution_inputs(attr: &crate::auth::attribution::SignupAttribution) -> Markup {
    html! {
        @if let Some(source) = &attr.source { input type="hidden" name="utm_source" value=(source); }
        @if let Some(medium) = &attr.medium { input type="hidden" name="utm_medium" value=(medium); }
        @if let Some(campaign) = &attr.campaign { input type="hidden" name="utm_campaign" value=(campaign); }
        @if let Some(referrer) = &attr.referrer { input type="hidden" name="src_ref" value=(referrer); }
        @if let Some(lang) = &attr.lang { input type="hidden" name="src_lang" value=(lang); }
    }
}

/// The `ref` tag counterpart: `from_query` folds it into `source`, so its
/// sanitized value rides along to survive a later step's rebuild.
fn ref_input(ref_tag: Option<&str>) -> Markup {
    let tag = ref_tag.and_then(crate::auth::attribution::sanitize_tag);
    html! {
        @if let Some(tag) = tag { input type="hidden" name="ref" value=(tag); }
    }
}

fn email_form(
    error: Option<&str>,
    password_error: Option<&str>,
    next: &str,
    attr: &crate::auth::attribution::SignupAttribution,
    ref_tag: Option<&str>,
) -> Markup {
    layout(
        "Sign in",
        html! {
            p { "Sign in with your email to see your apps." }
            @if let Some(error) = error {
                p style="color:#a00" { (error) }
            }
            form method="post" action="/console/sign-in" {
                input type="hidden" name="step" value="email";
                input type="hidden" name="next" value=(next);
                (attribution_inputs(attr))
                (ref_input(ref_tag))
                label {
                    "Email" br;
                    input type="email" name="email" required autocomplete="email"
                        style="width:100%;padding:.5rem;margin:.25rem 0";
                }
                br;
                button type="submit" style="padding:.5rem 1rem" { "Send code" }
            }
            hr style="margin:2rem 0 1.25rem;border:0;border-top:1px solid #ddd";
            h2 style="font-size:1.1rem" { "Review account? Sign in with a password" }
            @if let Some(error) = password_error {
                p style="color:#a00" { (error) }
            }
            form method="post" action="/console/sign-in" {
                input type="hidden" name="step" value="password";
                input type="hidden" name="next" value=(next);
                (attribution_inputs(attr))
                (ref_input(ref_tag))
                label {
                    "Email" br;
                    input type="email" name="email" required autocomplete="username"
                        style="width:100%;padding:.5rem;margin:.25rem 0";
                }
                label {
                    "Password" br;
                    input type="password" name="password" required autocomplete="current-password"
                        style="width:100%;padding:.5rem;margin:.25rem 0";
                }
                br;
                button type="submit" style="padding:.5rem 1rem" { "Sign in" }
            }
        },
    )
}

fn code_form(
    email: &str,
    error: Option<&str>,
    next: &str,
    attr: &crate::auth::attribution::SignupAttribution,
    ref_tag: Option<&str>,
) -> Markup {
    layout(
        "Enter code",
        html! {
            p { "We emailed a 6-digit code to " strong { (email) } "." }
            @if let Some(error) = error {
                p style="color:#a00" { (error) }
            }
            form method="post" action="/console/sign-in" {
                input type="hidden" name="step" value="code";
                input type="hidden" name="email" value=(email);
                input type="hidden" name="next" value=(next);
                (attribution_inputs(attr))
                (ref_input(ref_tag))
                label {
                    "Code" br;
                    input type="text" name="code" required inputmode="numeric"
                        autocomplete="one-time-code" style="width:100%;padding:.5rem;margin:.25rem 0";
                }
                br;
                button type="submit" style="padding:.5rem 1rem" { "Sign in" }
            }
        },
    )
}

fn terms_form(version: &str, error: Option<&str>, next: &str) -> Markup {
    layout(
        "Terms",
        html! {
            p { "One more step: accept the Terms (version " (version) ") and Privacy Policy to continue." }
            @if let Some(error) = error {
                p style="color:#a00" { (error) }
            }
            form method="post" action="/console/sign-in" {
                input type="hidden" name="step" value="terms";
                input type="hidden" name="next" value=(next);
                label {
                    input type="checkbox" name="accept" value="yes" required;
                    " I accept the Terms and Privacy Policy"
                }
                br; br;
                button type="submit" style="padding:.5rem 1rem" { "Continue" }
            }
        },
    )
}

fn page(status: StatusCode, page: Markup, cookie: Option<String>) -> Response {
    let mut response = (
        status,
        [
            ("content-type", "text/html; charset=utf-8"),
            ("content-security-policy", SIGNIN_CSP),
            ("cache-control", "no-store"),
        ],
        crate::auth::pages::render(page),
    )
        .into_response();
    if let Some(cookie) = cookie {
        response.headers_mut().append(
            axum::http::header::SET_COOKIE,
            cookie.parse().expect("session cookie is header-safe"),
        );
    }
    response
}

fn redirect(to: &str, cookie: Option<String>) -> Response {
    let mut response = (StatusCode::SEE_OTHER, [("location", to)], "").into_response();
    if let Some(cookie) = cookie {
        response.headers_mut().append(
            axum::http::header::SET_COOKIE,
            cookie.parse().expect("session cookie is header-safe"),
        );
    }
    response
}

fn request_ip(
    headers: &HeaderMap,
    behind_tunnel: bool,
    peer: Option<SocketAddr>,
) -> Option<String> {
    client_ip(headers, behind_tunnel, peer)
}

/// `GET /console/sign-in`: a signed-in session with current terms skips
/// straight to `next` (or `/console`); a session owing terms sees the terms
/// step; else the email form. `next` must be a local path. Signup
/// attribution (`utm_source`, `ref`, `src_ref`, `src_lang`, …) rides hidden
/// fields from here through the `code`/`password` step to account creation.
async fn sign_in_get(
    State(state): State<super::AppState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let mcp = &state.mcp;
    let target = safe_next(query.get("next").map(String::as_str));
    if let Some(session) = crate::auth::session_from_headers(&headers) {
        if let Ok(Some(account)) = crate::auth::account_from_session(&mcp.pool, &session).await {
            if account.terms_accepted(&mcp.auth.config) {
                return redirect(&target, None);
            }
            return page(
                StatusCode::OK,
                terms_form(&mcp.auth.config.terms_version, None, &target),
                None,
            );
        }
    }
    let attr = attribution_of(&query);
    page(
        StatusCode::OK,
        email_form(
            None,
            None,
            &target,
            &attr,
            query.get("ref").map(String::as_str),
        ),
        None,
    )
}

/// First-touch signup attribution from sign-in params, or empty when none
/// arrived. The account-creating steps re-validate before storing.
fn attribution_of(params: &HashMap<String, String>) -> crate::auth::attribution::SignupAttribution {
    crate::auth::attribution::SignupAttribution::from_query(params).unwrap_or_default()
}

/// `POST /console/sign-in`: one step per form (`email` → `code`, or
/// `password` for a review account; then `terms`). Same codes, limits and
/// beta gate as the OAuth email step; the session is minted at `code` or
/// `password`, so the `terms` step is already authenticated. The `next`
/// field rides through every step and is validated each time: only a local
/// path survives, anything else lands on `/console`.
async fn sign_in_post(
    State(state): State<super::AppState>,
    headers: HeaderMap,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    // Same-origin gate on every step: the terms step acts on the session
    // cookie, so a cross-site form must not be able to drive it.
    if !fetch_ok(&headers) {
        return page(
            StatusCode::FORBIDDEN,
            email_form(
                Some("Open the sign-in page on outer.now and try again."),
                None,
                "/console",
                &crate::auth::attribution::SignupAttribution::default(),
                None,
            ),
            None,
        );
    }
    let mcp = &state.mcp;
    let ip = request_ip(&headers, mcp.auth.config.behind_tunnel, Some(peer));
    let target = safe_next(form.get("next").map(String::as_str));
    // First-touch attribution rides hidden fields from the `email` form
    // through the `code`/`password` step to account creation below.
    let attr = attribution_of(&form);
    let ref_tag = form.get("ref").map(String::as_str);
    match form.get("step").map(String::as_str) {
        Some("email") => {
            let email = form.get("email").cloned().unwrap_or_default();
            match crate::auth::send_code(&mcp.pool, &mcp.auth.config, &email, ip.as_deref()).await {
                Ok(_) => page(
                    StatusCode::OK,
                    code_form(
                        &crate::auth::normalize_email(&email),
                        None,
                        &target,
                        &attr,
                        ref_tag,
                    ),
                    None,
                ),
                Err(err) => {
                    // Quota errors and the per-email wrong-code lockout
                    // answer 429 with a `Retry-After` backoff; anything else
                    // (including a burned code) stays a 400.
                    let status = if err.should_backoff() {
                        StatusCode::TOO_MANY_REQUESTS
                    } else {
                        StatusCode::BAD_REQUEST
                    };
                    let message =
                        crate::auth::pages::friendly_error_with_retry(err.code, err.retry_after_s);
                    let mut response = page(
                        status,
                        email_form(Some(&message), None, &target, &attr, ref_tag),
                        None,
                    );
                    if let Some(retry_after_s) = err.retry_after_s {
                        response
                            .headers_mut()
                            .insert("retry-after", retry_after_s.to_string().parse().unwrap());
                    }
                    response
                }
            }
        }
        Some("code") => {
            let email = form.get("email").cloned().unwrap_or_default();
            let code = form.get("code").cloned().unwrap_or_default();
            match crate::auth::verify_code_attributed(
                &mcp.pool,
                &mcp.auth.config,
                &email,
                &code,
                ip.as_deref(),
                Some(&attr),
            )
            .await
            {
                Ok((account_id, terms_ok)) => {
                    let session = crate::auth::create_session(&mcp.pool, &account_id)
                        .await
                        .ok()
                        .map(|(id, _)| crate::auth::set_session_cookie(&id));
                    if !terms_ok {
                        return page(
                            StatusCode::OK,
                            terms_form(&mcp.auth.config.terms_version, None, &target),
                            session,
                        );
                    }
                    redirect(&target, session)
                }
                Err(err) => {
                    // Same 429 + `Retry-After` backoff as the email step for
                    // quota errors and the wrong-code lockout.
                    let status = if err.should_backoff() {
                        StatusCode::TOO_MANY_REQUESTS
                    } else {
                        StatusCode::BAD_REQUEST
                    };
                    let message =
                        crate::auth::pages::friendly_error_with_retry(err.code, err.retry_after_s);
                    let mut response = page(
                        status,
                        code_form(
                            &crate::auth::normalize_email(&email),
                            Some(&message),
                            &target,
                            &attr,
                            ref_tag,
                        ),
                        None,
                    );
                    if let Some(retry_after_s) = err.retry_after_s {
                        response
                            .headers_mut()
                            .insert("retry-after", retry_after_s.to_string().parse().unwrap());
                    }
                    response
                }
            }
        }
        Some("password") => {
            let email = form.get("email").cloned().unwrap_or_default();
            let password = form.get("password").cloned().unwrap_or_default();
            match crate::auth::reviewer_sign_in_attributed(
                &mcp.pool,
                &mcp.auth.config,
                &email,
                &password,
                ip.as_deref(),
                Some(&attr),
            )
            .await
            {
                Ok((account_id, terms_ok)) => {
                    let session = crate::auth::create_session(&mcp.pool, &account_id)
                        .await
                        .ok()
                        .map(|(id, _)| crate::auth::set_session_cookie(&id));
                    if !terms_ok {
                        return page(
                            StatusCode::OK,
                            terms_form(&mcp.auth.config.terms_version, None, &target),
                            session,
                        );
                    }
                    redirect(&target, session)
                }
                Err(err) => {
                    let status = if err.code == "rate_limited" {
                        StatusCode::TOO_MANY_REQUESTS
                    } else {
                        StatusCode::BAD_REQUEST
                    };
                    page(
                        status,
                        email_form(
                            None,
                            Some(crate::auth::pages::friendly_error(err.code)),
                            &target,
                            &attr,
                            ref_tag,
                        ),
                        None,
                    )
                }
            }
        }
        Some("terms") => {
            // The account already exists by the terms step: attribution was
            // stamped at the `code`/`password` step, so these renders carry
            // none.
            let no_attr = crate::auth::attribution::SignupAttribution::default();
            let Some(session) = crate::auth::session_from_headers(&headers) else {
                return page(
                    StatusCode::BAD_REQUEST,
                    email_form(
                        Some("Sign in with email first."),
                        None,
                        "/console",
                        &no_attr,
                        None,
                    ),
                    None,
                );
            };
            let Ok(Some(account)) = crate::auth::account_from_session(&mcp.pool, &session).await
            else {
                return page(
                    StatusCode::BAD_REQUEST,
                    email_form(
                        Some("Sign in with email first."),
                        None,
                        "/console",
                        &no_attr,
                        None,
                    ),
                    None,
                );
            };
            if form.get("accept").map(String::as_str) != Some("yes") {
                return page(
                    StatusCode::BAD_REQUEST,
                    terms_form(
                        &mcp.auth.config.terms_version,
                        Some("Accept the Terms and Privacy Policy to continue."),
                        &target,
                    ),
                    None,
                );
            }
            if crate::auth::record_terms_acceptance(&mcp.pool, &mcp.auth.config, &account.id)
                .await
                .is_err()
            {
                return page(
                    StatusCode::BAD_REQUEST,
                    terms_form(
                        &mcp.auth.config.terms_version,
                        Some("Sign-in is unavailable right now."),
                        &target,
                    ),
                    None,
                );
            }
            redirect(&target, None)
        }
        _ => page(
            StatusCode::BAD_REQUEST,
            email_form(
                Some("Unknown sign-in step."),
                None,
                "/console",
                &crate::auth::attribution::SignupAttribution::default(),
                None,
            ),
            None,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::test_support::{
        captured, test_config, test_pool, REVIEW_EMAIL, REVIEW_PASSWORD,
    };
    use crate::auth::AuthConfig;
    use crate::store::snapshot::StateSync;
    use axum::body::Body;
    use axum::http::Request;
    use sqlx::SqlitePool;
    use tower::ServiceExt;

    const PEER: &str = "127.0.0.1:43123";

    fn peer(mut req: Request<Body>) -> Request<Body> {
        req.extensions_mut().insert(ConnectInfo(
            PEER.parse::<SocketAddr>().expect("test peer parses"),
        ));
        req
    }

    async fn app_with_config(config: AuthConfig) -> (Router, SqlitePool) {
        let pool = test_pool().await;
        let auth = AuthState {
            pool: pool.clone(),
            config,
        };
        let mcp = McpState::for_tests(pool.clone(), auth.clone());
        let missing = std::path::Path::new("/nonexistent-site");
        // The fully wired platform router: also pins that the console
        // routes win over the site fallback and the auth router.
        let app = super::super::router(super::super::AppState {
            pool: pool.clone(),
            sync: StateSync::new("test"),
            auth,
            mcp,
            site: crate::http::site::SiteDir::new(missing),
            legal: crate::http::legal::LegalDir::missing(),
        });
        (app, pool)
    }

    /// `app_with_config` with a stub-backed Noite client, for the hosted
    /// observe reads (logs/metrics/stream).
    async fn hosted_test_app(base: &str) -> (Router, SqlitePool) {
        let (config, _) = test_config();
        let pool = test_pool().await;
        let auth = AuthState {
            pool: pool.clone(),
            config,
        };
        let mut mcp = McpState::for_tests(pool.clone(), auth.clone());
        mcp.noite = Some(crate::platform::NoitePlatform::for_tests(base));
        let missing = std::path::Path::new("/nonexistent-site");
        let app = super::super::router(super::super::AppState {
            pool: pool.clone(),
            sync: StateSync::new("test"),
            auth,
            mcp,
            site: crate::http::site::SiteDir::new(missing),
            legal: crate::http::legal::LegalDir::missing(),
        });
        (app, pool)
    }

    async fn test_app() -> (
        Router,
        SqlitePool,
        AuthConfig,
        std::sync::Arc<std::sync::Mutex<HashMap<String, String>>>,
    ) {
        let (config, codes) = test_config();
        let (app, pool) = app_with_config(config.clone()).await;
        (app, pool, config, codes)
    }
    /// A test app whose Noite client is a fresh stub; returns the stub
    /// state so tests can seed issues/logs/env on the hosted project.
    async fn test_app_with_stub() -> (
        Router,
        SqlitePool,
        std::sync::Arc<crate::platform::noite_stub::StubState>,
    ) {
        let stub = crate::platform::noite_stub::spawn().await;
        let (app, pool) = hosted_test_app(&stub.base).await;
        (app, pool, stub.state.clone())
    }

    /// A test app with no Noite client configured (hosted rows refuse).
    async fn app_without_noite() -> (Router, SqlitePool) {
        let (config, _) = test_config();
        let pool = test_pool().await;
        let auth = AuthState {
            pool: pool.clone(),
            config,
        };
        let mut mcp = McpState::for_tests(pool.clone(), auth.clone());
        mcp.noite = None;
        let missing = std::path::Path::new("/nonexistent-site");
        let app = super::super::router(super::super::AppState {
            pool: pool.clone(),
            sync: StateSync::new("test"),
            auth,
            mcp,
            site: crate::http::site::SiteDir::new(missing),
            legal: crate::http::legal::LegalDir::missing(),
        });
        (app, pool)
    }

    async fn send(app: &Router, req: Request<Body>) -> (StatusCode, HeaderMap, String) {
        let res = app.clone().oneshot(peer(req)).await.unwrap();
        let status = res.status();
        let headers = res.headers().clone();
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, headers, String::from_utf8(body.to_vec()).unwrap())
    }

    fn same_origin(req: axum::http::request::Builder) -> axum::http::request::Builder {
        req.header("sec-fetch-site", "same-origin")
    }

    fn form(params: &[(&str, &str)]) -> String {
        let mut out = url::form_urlencoded::Serializer::new(String::new());
        for (key, value) in params {
            out.append_pair(key, value);
        }
        out.finish()
    }

    fn post_form(path: &str, body: &str, cookie: Option<&str>) -> Request<Body> {
        // Browsers send `Sec-Fetch-Site: same-origin` on the sign-in form.
        let mut req = same_origin(
            Request::post(path).header("content-type", "application/x-www-form-urlencoded"),
        );
        if let Some(cookie) = cookie {
            req = req.header("cookie", cookie);
        }
        req.body(Body::from(body.to_string())).unwrap()
    }

    fn session_cookie(headers: &HeaderMap) -> String {
        headers
            .get_all("set-cookie")
            .iter()
            .find_map(|value| {
                let value = value.to_str().ok()?;
                value
                    .starts_with("__Host-outer_sid=")
                    .then(|| value.split(';').next().unwrap().to_string())
            })
            .expect("session cookie set")
    }

    /// Drive the real email→code→terms flow over HTTP; returns the session
    /// cookie for later calls.
    async fn sign_in(
        app: &Router,
        codes: &std::sync::Arc<std::sync::Mutex<HashMap<String, String>>>,
        email: &str,
    ) -> String {
        let (status, _, body) = send(
            app,
            post_form(
                "/console/sign-in",
                &form(&[("step", "email"), ("email", email)]),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("6-digit"), "code step renders, got: {body}");
        let code = captured(codes, &crate::auth::normalize_email(email));
        let (status, headers, body) = send(
            app,
            post_form(
                "/console/sign-in",
                &form(&[("step", "code"), ("email", email), ("code", &code)]),
                None,
            ),
        )
        .await;
        // Fresh accounts owe the terms step before any redirect.
        assert_eq!(status, StatusCode::OK, "terms step renders, got: {body}");
        assert!(body.contains("Terms"), "terms step renders, got: {body}");
        let cookie = session_cookie(&headers);
        let (status, headers, _) = send(
            app,
            post_form(
                "/console/sign-in",
                &form(&[("step", "terms"), ("accept", "yes")]),
                Some(&cookie),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(headers["location"], "/console");
        cookie
    }

    /// One `user` row's six signup columns, in storage order.
    type ConsoleAttributionRow = (
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );

    /// The campaign params on `GET /console/sign-in` ride hidden fields
    /// through the email→code steps and land on the new account row only.
    #[tokio::test]
    async fn sign_in_carries_signup_attribution_to_the_new_account() {
        let (app, pool, _config, codes) = test_app().await;
        let landing =
            "/console/sign-in?utm_source=x&utm_campaign=launch&src_ref=news.example.com&src_lang=en";
        let (status, _, body) = send(
            &app,
            same_origin(Request::get(landing))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        for field in [
            r#"name="utm_source" value="x""#,
            r#"name="utm_campaign" value="launch""#,
            r#"name="src_ref" value="news.example.com""#,
            r#"name="src_lang" value="en""#,
        ] {
            assert!(
                body.contains(field),
                "email form keeps {field}, got: {body}"
            );
        }
        let email = "attr@example.com";
        let (status, _, body) = send(
            &app,
            post_form(
                "/console/sign-in",
                &form(&[
                    ("step", "email"),
                    ("email", email),
                    ("utm_source", "x"),
                    ("utm_campaign", "launch"),
                    ("src_ref", "news.example.com"),
                    ("src_lang", "en"),
                ]),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body.contains(r#"name="utm_source" value="x""#),
            "code form keeps attribution, got: {body}"
        );
        let code = captured(&codes, email);
        let (status, headers, body) = send(
            &app,
            post_form(
                "/console/sign-in",
                &form(&[
                    ("step", "code"),
                    ("email", email),
                    ("code", &code),
                    ("utm_source", "x"),
                    ("utm_campaign", "launch"),
                    ("src_ref", "news.example.com"),
                    ("src_lang", "en"),
                ]),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "terms step renders, got: {body}");
        assert!(body.contains("Terms"), "terms step renders, got: {body}");
        let row: (Option<String>, Option<String>, Option<String>, Option<String>) =
            sqlx::query_as(
                "SELECT signupSource, signupCampaign, signupReferrer, signupLang FROM user WHERE email = ?",
            )
            .bind(email)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            row,
            (
                Some("x".to_string()),
                Some("launch".to_string()),
                Some("news.example.com".to_string()),
                Some("en".to_string()),
            )
        );
        // Accepting the terms afterwards changes nothing about attribution.
        let cookie = session_cookie(&headers);
        let (status, _, _) = send(
            &app,
            post_form(
                "/console/sign-in",
                &form(&[("step", "terms"), ("accept", "yes")]),
                Some(&cookie),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        // The terms step wrote no attribution: all six columns read back the
        // values stamped at the `code` step (nulls where none arrived).
        let row: ConsoleAttributionRow = sqlx::query_as(
            "SELECT signupSource, signupMedium, signupCampaign, signupReferrer, signupLang, signupVia \
             FROM user WHERE email = ?",
        )
        .bind(email)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            row,
            (
                Some("x".to_string()),
                None,
                Some("launch".to_string()),
                Some("news.example.com".to_string()),
                Some("en".to_string()),
                None,
            )
        );
    }

    #[tokio::test]
    async fn api_without_cookie_is_401_with_nostore() {
        let (app, _) = app_with_config(test_config().0).await;
        let (status, headers, body) = send(
            &app,
            same_origin(Request::get("/api/console/me"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(headers["cache-control"], "no-store");
        let body: serde_json::Value = body.parse().unwrap();
        assert_eq!(body["error"], "unauthorized");
    }

    #[tokio::test]
    async fn bearer_header_is_ignored_without_session_cookie() {
        let (app, pool, config, codes) = test_app().await;
        // A real account with a real API key: the Authorization header
        // must still not authenticate the console API.
        let (_, key) = crate::auth::test_support::sign_in_and_accept_terms(
            &pool,
            &config,
            &codes,
            "ana@example.com",
        )
        .await;
        let (status, _, _) = send(
            &app,
            same_origin(Request::get("/api/console/me"))
                .header("authorization", format!("Bearer {}", key.key))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    /// Seed one account plus one app with one finished deploy.
    async fn seed_app(pool: &SqlitePool, owner: &str, slug: &str, now: i64) {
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
            "INSERT INTO app (id, slug, owner_id, uid, port, internal_port, platform, noite_project_id, last_activity_at, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, 'noite', ?, ?, ?)",
        )
        .bind(format!("app-{slug}"))
        .bind(slug)
        .bind(format!("acct-{owner}"))
        .bind(uid)
        .bind(port as i64)
        .bind(port as i64 + 1)
        .bind(format!("h-{slug}"))
        .bind(now)
        .bind(now)
        .execute(pool)
        .await
        .unwrap();
    }

    /// A session cookie pair (`name=value`) for assertions that don't go
    /// through the HTTP sign-in: the account row already exists via
    /// `seed_app`, so the session is minted directly.
    async fn login(pool: &SqlitePool, email: &str) -> String {
        let (id, _) = crate::auth::create_session(pool, &format!("acct-{email}"))
            .await
            .unwrap();
        format!("__Host-outer_sid={id}")
    }

    fn authed(path: &str, cookie: &str) -> Request<Body> {
        same_origin(Request::get(path))
            .header("cookie", cookie)
            .body(Body::empty())
            .unwrap()
    }

    #[tokio::test]
    async fn cross_site_fetch_metadata_is_403() {
        let (app, pool, _, _) = test_app().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        let session = login(&pool, "ana@example.com").await;
        // No metadata at all: refuse.
        let (status, _, _) = send(
            &app,
            Request::get("/api/console/me")
                .header("cookie", session.clone())
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        // Cross-site: refuse even with a valid session.
        let (status, _, _) = send(
            &app,
            Request::get("/api/console/me")
                .header("cookie", session.clone())
                .header("sec-fetch-site", "cross-site")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        // Same-origin: through.
        let (status, _, body) = send(&app, authed("/api/console/me", &session)).await;
        assert_eq!(status, StatusCode::OK);
        let body: serde_json::Value = body.parse().unwrap();
        assert_eq!(
            body,
            serde_json::json!({"email": "ana@example.com", "plan": "free", "is_admin": false})
        );
    }

    #[tokio::test]
    async fn apps_are_owner_scoped_with_last_deploy() {
        let (app, pool, stub) = test_app_with_stub().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        seed_app(&pool, "ben@example.com", "benblog", now).await;
        // Hosted attempts, not local rows: the newest ("serving") is the
        // live deploy, the older failure carries its message.
        stub.seed_deploy("h-groceries", "abc123", "failed").await;
        let live_id = stub.seed_deploy("h-groceries", "def456", "serving").await;
        assert_eq!(&live_id[..4], "dep-", "attempt ids key the list rows");
        let session = login(&pool, "ana@example.com").await;

        let (status, _, body) = send(&app, authed("/api/console/apps", &session)).await;
        assert_eq!(status, StatusCode::OK);
        let body: serde_json::Value = body.parse().unwrap();
        let slugs: Vec<&str> = body["apps"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["slug"].as_str().unwrap())
            .collect();
        assert_eq!(slugs, vec!["groceries"], "only the caller's own apps list");
        let first = &body["apps"][0];
        assert_eq!(first["role"], "owner");
        assert_eq!(first["status"], "running");
        assert!(first["url"].as_str().unwrap().contains("groceries"));
        assert_eq!(first["last_deploy"]["sha"], "def456");
        assert_eq!(first["last_deploy"]["status"], "success");

        // The app detail carries the last 20 deploys, newest first.
        let (status, _, body) = send(&app, authed("/api/console/apps/groceries", &session)).await;
        assert_eq!(status, StatusCode::OK);
        let body: serde_json::Value = body.parse().unwrap();
        assert_eq!(body["slug"], "groceries");
        let deploys = body["deploys"].as_array().unwrap();
        assert_eq!(deploys.len(), 2);
        assert_eq!(deploys[0]["deploy_id"], live_id.as_str());
        assert_eq!(deploys[0]["sha"], "def456");
        assert_eq!(deploys[0]["status"], "success");
        assert!(
            deploys[0].get("message").is_none(),
            "success carries no message"
        );
        assert!(deploys[0]["created_at"].is_number());
        assert_eq!(deploys[1]["sha"], "abc123");
        assert_eq!(deploys[1]["status"], "failed");
        assert!(
            deploys[1]["message"].is_string() || deploys[1].get("message").is_none(),
            "a failed attempt names its error when Noite sends one"
        );

        // A foreign slug answers exactly like a missing one.
        let (status, _, foreign) = send(&app, authed("/api/console/apps/benblog", &session)).await;
        let (missing_status, _, missing) =
            send(&app, authed("/api/console/apps/nope", &session)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(missing_status, StatusCode::NOT_FOUND);
        assert_eq!(foreign, missing);
        assert_eq!(
            foreign.parse::<serde_json::Value>().unwrap()["error"],
            "not_found"
        );
    }

    /// The terms step acts on the session cookie: a cross-site form must not
    /// drive any sign-in step.
    /// `next` rides through the email/code/terms steps and only ever names a
    /// local path: the `/keys` page uses it, and open redirects fall back.
    #[tokio::test]
    async fn sign_in_next_is_local_and_lands_on_keys() {
        let (app, _, _, codes) = test_app().await;
        let (status, _, body) = send(
            &app,
            post_form(
                "/console/sign-in",
                &form(&[
                    ("step", "email"),
                    ("email", "next@example.com"),
                    ("next", "/keys"),
                ]),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body.contains("name=\"next\" value=\"/keys\""),
            "next rides through the code step, got: {body}"
        );
        let code = captured(&codes, "next@example.com");
        let (status, headers, body) = send(
            &app,
            post_form(
                "/console/sign-in",
                &form(&[
                    ("step", "code"),
                    ("email", "next@example.com"),
                    ("code", &code),
                    ("next", "/keys"),
                ]),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "terms step renders: {body}");
        let cookie = session_cookie(&headers);
        let (status, headers, _) = send(
            &app,
            post_form(
                "/console/sign-in",
                &form(&[("step", "terms"), ("accept", "yes"), ("next", "/keys")]),
                Some(&cookie),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(headers["location"], "/keys");

        // Already signed in with current terms: sign-in goes straight there.
        let (status, headers, _) = send(
            &app,
            Request::get("/console/sign-in?next=/keys")
                .header("cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(headers["location"], "/keys");

        // Forged targets are refused and fall back to the console.
        for evil in ["//evil.com", "https://evil.com", "/\\evil"] {
            let (status, headers, _) = send(
                &app,
                post_form(
                    "/console/sign-in",
                    &form(&[("step", "terms"), ("accept", "yes"), ("next", evil)]),
                    Some(&cookie),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::SEE_OTHER, "{evil}");
            assert_eq!(headers["location"], "/console", "{evil}");
        }
    }

    #[tokio::test]
    async fn sign_in_post_refuses_cross_site_forms() {
        let (app, _, _, codes) = test_app().await;
        let cookie = sign_in(&app, &codes, "ana@example.com").await;
        let (status, _, _) = send(
            &app,
            Request::post("/console/sign-in")
                .header("content-type", "application/x-www-form-urlencoded")
                .header("sec-fetch-site", "cross-site")
                .header("cookie", &cookie)
                .body(Body::from(form(&[
                    ("step", "terms"),
                    ("accept_terms", "on"),
                ])))
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn sign_in_flow_signs_out_and_respects_closed_signup() {
        let (app, _, config, codes) = test_app().await;
        let cookie = sign_in(&app, &codes, "ana@example.com").await;
        let (status, _, body) = send(&app, authed("/api/console/me", &cookie)).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "session authenticates the API, got: {body}"
        );

        let (status, headers, _) = send(
            &app,
            same_origin(Request::post("/api/console/sign-out"))
                .header("cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(headers["set-cookie"]
            .to_str()
            .unwrap()
            .contains("Max-Age=0"));
        let (status, _, _) = send(&app, authed("/api/console/me", &cookie)).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "sign-out kills the session"
        );

        // Closed signup: a stranger is refused with the paused message and
        // no code; nobody is recorded anywhere.
        let mut closed = config.clone();
        closed.signup_open = false;
        let (closed_app, _) = app_with_config(closed).await;
        let (status, _, body) = send(
            &closed_app,
            post_form(
                "/console/sign-in",
                &form(&[("step", "email"), ("email", "stranger@example.com")]),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(
            body.contains("Sign-ups are paused right now"),
            "closed signup refuses, got: {body}"
        );
        assert!(
            codes.lock().unwrap().get("stranger@example.com").is_none(),
            "no code leaves while sign-up is closed"
        );
        let (status, _, _) = send(
            &closed_app,
            post_form(
                "/console/sign-in",
                &form(&[("step", "email"), ("email", "owner@example.com")]),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn disposable_email_gets_the_throwaway_message_not_a_generic_error() {
        let (app, _, _, codes) = test_app().await;
        let (status, _, body) = send(
            &app,
            post_form(
                "/console/sign-in",
                &form(&[("step", "email"), ("email", "someone@mailinator.com")]),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(
            body.contains("throwaway email address"),
            "the refusal names the reason, got: {body}"
        );
        assert!(codes
            .lock()
            .unwrap()
            .get("someone@mailinator.com")
            .is_none());
    }

    #[tokio::test]
    async fn sign_in_page_shows_no_invite_copy_in_either_mode() {
        let (app, _, config, _) = test_app().await;
        assert!(config.signup_open, "the default test app runs open");
        let mut closed = config.clone();
        closed.signup_open = false;
        let (closed_app, _) = app_with_config(closed).await;
        for app in [&app, &closed_app] {
            let (status, _, body) = send(
                app,
                Request::get("/console/sign-in")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            assert!(
                !body.to_lowercase().contains("invite"),
                "no invite copy on the sign-in page, got: {body}"
            );
            assert!(
                !body.contains("waitlist"),
                "no waitlist copy on the sign-in page, got: {body}"
            );
        }
    }

    #[tokio::test]
    async fn sign_in_page_carries_noindex() {
        let (app, _, _, _) = test_app().await;
        let (status, _, body) = send(
            &app,
            Request::get("/console/sign-in")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body.contains(r#"name="robots" content="noindex, nofollow""#),
            "sign-in page lacks robots noindex, got: {body}"
        );
    }

    #[tokio::test]
    async fn console_routes_win_over_site_files() {
        // Even if a build emits `console/sign-in/index.html`, the Rust
        // handler answers `/console/sign-in`: the explicit route beats the
        // site fallback.
        let site_root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(site_root.path().join("console/sign-in")).unwrap();
        std::fs::write(
            site_root.path().join("console/sign-in/index.html"),
            "<h1>stale static page</h1>",
        )
        .unwrap();
        let (config, _) = test_config();
        let pool = test_pool().await;
        let auth = AuthState {
            pool: pool.clone(),
            config,
        };
        let mcp = McpState::for_tests(pool.clone(), auth.clone());
        let app = super::super::router(super::super::AppState {
            pool: pool.clone(),
            sync: StateSync::new("test"),
            auth,
            mcp,
            site: crate::http::site::SiteDir::new(site_root.path()),
            legal: crate::http::legal::LegalDir::missing(),
        });
        let (status, _, body) = send(
            &app,
            Request::get("/console/sign-in")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body.contains("Outer console"),
            "Rust sign-in page wins, got: {body}"
        );
    }

    async fn seed_action(
        pool: &SqlitePool,
        app_id: &str,
        id: &str,
        tool: &str,
        outcome: &str,
        created_at: i64,
    ) {
        sqlx::query(
            "INSERT INTO agent_action (id, app_id, user_id, consent_id, apikey_id, \
             tool, summary, outcome, error_code, duration_ms, created_at) \
             VALUES (?1, ?2, 'acct-ana@example.com', NULL, NULL, ?3, 'did a thing', ?4, NULL, 120, ?5)",
        )
        .bind(id)
        .bind(app_id)
        .bind(tool)
        .bind(outcome)
        .bind(created_at)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn actions_and_metrics_need_session_and_same_origin() {
        let (app, pool, _, _) = test_app().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        let paths = [
            "/api/console/apps/groceries/actions".to_string(),
            "/api/console/apps/groceries/metrics?hours=24".to_string(),
            "/api/console/apps/groceries/errors".to_string(),
        ];
        for path in &paths {
            let (status, headers, _) = send(
                &app,
                same_origin(Request::get(path)).body(Body::empty()).unwrap(),
            )
            .await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
            assert_eq!(headers["cache-control"], "no-store", "{path}");
        }
        let session = login(&pool, "ana@example.com").await;
        for path in &paths {
            let (status, _, _) = send(
                &app,
                Request::get(path)
                    .header("cookie", session.clone())
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
        }
    }

    #[tokio::test]
    async fn actions_and_metrics_are_owner_scoped() {
        let (app, pool, _, _) = test_app().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        seed_app(&pool, "ben@example.com", "benblog", now).await;
        let session = login(&pool, "ana@example.com").await;
        for prefix in ["actions", "metrics?hours=24", "errors"] {
            let (status, _, foreign) = send(
                &app,
                authed(&format!("/api/console/apps/benblog/{prefix}"), &session),
            )
            .await;
            let (missing_status, _, missing) = send(
                &app,
                authed(&format!("/api/console/apps/nope/{prefix}"), &session),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{prefix}");
            assert_eq!(missing_status, StatusCode::NOT_FOUND, "{prefix}");
            assert_eq!(foreign, missing, "foreign answers like missing: {prefix}");
        }
    }

    #[tokio::test]
    async fn actions_rejects_bad_cursor() {
        let (app, pool, _, _) = test_app().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        let session = login(&pool, "ana@example.com").await;
        for before in ["bogus", "abc:xyz", "-5:zzz", "123:", ":zzz", "12:34:56"] {
            let (status, _, body) = send(
                &app,
                authed(
                    &format!("/api/console/apps/groceries/actions?before={before}"),
                    &session,
                ),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{before}");
            assert_eq!(
                body.parse::<serde_json::Value>().unwrap()["error"],
                "bad_cursor",
                "{before}"
            );
        }
        // No cursor: the first page, empty here.
        let (status, headers, body) = send(
            &app,
            authed("/api/console/apps/groceries/actions", &session),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers["cache-control"], "no-store");
        let body: serde_json::Value = body.parse().unwrap();
        assert_eq!(body["actions"], json!([]));
        assert!(body["next"].is_null());
    }

    #[tokio::test]
    async fn actions_page_newest_first_with_cursor_round_trip() {
        let (app, pool, _, _) = test_app().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        seed_action(
            &pool,
            "app-groceries",
            "a1",
            "open_app",
            "success",
            now - 3000,
        )
        .await;
        seed_action(
            &pool,
            "app-groceries",
            "a2",
            "commit",
            "blocked",
            now - 2000,
        )
        .await;
        seed_action(
            &pool,
            "app-groceries",
            "a3",
            "rollback",
            "failed",
            now - 2000,
        )
        .await;
        let session = login(&pool, "ana@example.com").await;
        let (status, _, body) = send(
            &app,
            authed("/api/console/apps/groceries/actions?limit=2", &session),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let body: serde_json::Value = body.parse().unwrap();
        let ids: Vec<&str> = body["actions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["id"].as_str().unwrap())
            .collect();
        // Same `created_at` breaks the tie by id, newest first.
        assert_eq!(ids, vec!["a3", "a2"]);
        let first = &body["actions"][0];
        assert_eq!(first["at"], now - 2000);
        assert_eq!(first["tool"], "rollback");
        assert_eq!(first["summary"], "did a thing");
        assert_eq!(first["outcome"], "failed");
        assert!(first["error_code"].is_null());
        assert_eq!(first["duration_ms"], 120);
        // NULL consent + API key IDs are console writes (console-actions
        // contract): the action log labels them "Console".
        assert_eq!(first["by"], "Console");
        let next = body["next"]
            .as_str()
            .expect("full page carries next")
            .to_string();
        let (status, _, body) = send(
            &app,
            authed(
                &format!("/api/console/apps/groceries/actions?limit=2&before={next}"),
                &session,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let body: serde_json::Value = body.parse().unwrap();
        let ids: Vec<&str> = body["actions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["a1"]);
        assert!(body["next"].is_null(), "last page carries no cursor");
    }

    #[tokio::test]
    async fn metrics_rejects_bad_hours() {
        let (app, pool, _, _) = test_app().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        let session = login(&pool, "ana@example.com").await;
        for query in ["", "?hours=25", "?hours=abc", "?hours=0", "?hours=48"] {
            let (status, _, body) = send(
                &app,
                authed(
                    &format!("/api/console/apps/groceries/metrics{query}"),
                    &session,
                ),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{query:?}");
            assert_eq!(
                body.parse::<serde_json::Value>().unwrap()["error"],
                "bad_hours",
                "{query:?}"
            );
        }
    }

    #[tokio::test]
    async fn metrics_happy_path_shape() {
        let (app, pool, _stub) = test_app_with_stub().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        let session = login(&pool, "ana@example.com").await;
        let (status, headers, body) = send(
            &app,
            authed("/api/console/apps/groceries/metrics?hours=24", &session),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers["cache-control"], "no-store");
        let body: serde_json::Value = body.parse().unwrap();
        // The stub's canned hosted summary.
        assert_eq!(body["requests"], 120);
        assert_eq!(body["visitors"], 30);
        assert_eq!(body["s4xx"], 5);
        assert_eq!(body["s5xx"], 6);
        assert_eq!(body["p50_ms"], 42);
        assert_eq!(body["p95_ms"], 180);
        let buckets = body["buckets"].as_array().unwrap();
        assert!(!buckets.is_empty(), "at least the live bucket: {body}");
        let total: i64 = buckets
            .iter()
            .map(|b| b["requests"].as_i64().unwrap())
            .sum();
        assert_eq!(total, 120);
        let paths = body["top_paths"].as_array().unwrap();
        assert_eq!(paths.len(), 2);
        assert_eq!(paths[0]["path"], "/");
        assert_eq!(paths[0]["requests"], 100);
        assert_eq!(paths[0]["s5xx"], 6);
        assert_eq!(body["traffic"]["pageviews"], 90);
        assert_eq!(body["traffic"]["visitors"], 25);
        assert_eq!(body["traffic"]["top"]["page"][0]["key"], "/");
        assert_eq!(body["traffic"]["top"]["page"][0]["pageviews"], 50);
        assert_eq!(body["traffic"]["top"]["referrer"][0]["key"], "(direct)");
    }

    #[tokio::test]
    async fn errors_shape_rejects_bad_status_and_counts_s5xx() {
        let (app, pool, stub) = test_app_with_stub().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        // Group slices are scripted (grouping is the server's, covered
        // live): the test asserts the console's shape, counts and scope
        // mapping per slice.
        let full = serde_json::json!({
            "issues": [
                {"fingerprint": "fp1", "message": "Error: kaboom",
                 "culprit": "at handler (x:1:2)", "source": "server", "count": 3,
                 "firstSeenUs": (now - 1_000) * 1000, "lastSeenUs": (now - 500) * 1000,
                 "status": "open", "regressed": false, "statusAtUs": null,
                 "hourly": [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], "events": []},
                {"fingerprint": "fp-web", "message": "TypeError: null is not an object",
                 "culprit": "at onClick (app.js:9:3)", "source": "browser", "count": 5,
                 "firstSeenUs": (now - 900) * 1000, "lastSeenUs": (now - 600) * 1000,
                 "status": "open", "regressed": false, "statusAtUs": null,
                 "hourly": [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], "events": []},
            ],
            "counts": {"open": 2, "resolved": 0, "ignored": 0},
            "s5xxLastHour": 0,
        });
        // Default, `status=open`, `source=server`, `status=open&source=browser`:
        // one script per call (bad shapes refuse console-side).
        stub.script("GET", "errors", 200, full.clone()).await;
        stub.script("GET", "errors", 200, full.clone()).await;
        stub.script(
            "GET",
            "errors",
            200,
            serde_json::json!({
                "issues": [full["issues"][0].clone()],
                "counts": {"open": 1, "resolved": 0, "ignored": 0},
                "s5xxLastHour": 0,
            }),
        )
        .await;
        stub.script(
            "GET",
            "errors",
            200,
            serde_json::json!({
                "issues": [full["issues"][1].clone()],
                "counts": {"open": 1, "resolved": 0, "ignored": 0},
                "s5xxLastHour": 0,
            }),
        )
        .await;
        let session = login(&pool, "ana@example.com").await;
        let (status, headers, body) =
            send(&app, authed("/api/console/apps/groceries/errors", &session)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers["cache-control"], "no-store");
        let body: serde_json::Value = body.parse().unwrap();
        // The hosted overview carries its own s5xx count (the stub's is 0).
        assert_eq!(body["s5xx_last_hour"], 0);
        assert_eq!(
            body["counts"],
            serde_json::json!({"open": 2, "resolved": 0, "ignored": 0})
        );
        let found = body["issues"].as_array().unwrap();
        assert_eq!(found.len(), 2);
        assert_eq!(found[0]["fingerprint"], "fp1");
        assert_eq!(found[0]["message"], "Error: kaboom");
        assert_eq!(found[0]["frame"], "at handler (x:1:2)");
        assert_eq!(found[0]["count"], 3);
        assert_eq!(found[0]["status"], "open");
        assert_eq!(found[0]["source"], "server");
        assert!(found[0]["resolved_at"].is_null());
        assert_eq!(found[0]["regressed"], false);
        assert_eq!(found[1]["fingerprint"], "fp-web");
        assert_eq!(found[1]["source"], "browser");
        let (open_status, _, open_body) = send(
            &app,
            authed("/api/console/apps/groceries/errors?status=open", &session),
        )
        .await;
        assert_eq!(open_status, StatusCode::OK);
        assert_eq!(
            open_body.parse::<serde_json::Value>().unwrap()["issues"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        // Source filter narrows to one capture side; a bad source refuses.
        let (_, _, server_body) = send(
            &app,
            authed("/api/console/apps/groceries/errors?source=server", &session),
        )
        .await;
        let server = server_body.parse::<serde_json::Value>().unwrap();
        assert_eq!(server["issues"].as_array().unwrap().len(), 1);
        assert_eq!(server["issues"][0]["fingerprint"], "fp1");
        let (_, _, browser_body) = send(
            &app,
            authed(
                "/api/console/apps/groceries/errors?status=open&source=browser",
                &session,
            ),
        )
        .await;
        let browser = browser_body.parse::<serde_json::Value>().unwrap();
        assert_eq!(browser["issues"].as_array().unwrap().len(), 1);
        assert_eq!(browser["issues"][0]["fingerprint"], "fp-web");
        let (bad_source, _, bad_source_body) = send(
            &app,
            authed("/api/console/apps/groceries/errors?source=cdn", &session),
        )
        .await;
        assert_eq!(bad_source, StatusCode::BAD_REQUEST);
        assert_eq!(
            bad_source_body.parse::<serde_json::Value>().unwrap()["error"],
            "bad_source"
        );
        let (resolved_status, _, _) = send(
            &app,
            authed(
                "/api/console/apps/groceries/errors?status=resolved",
                &session,
            ),
        )
        .await;
        assert_eq!(resolved_status, StatusCode::OK);
        let (bad_status, _, bad_body) = send(
            &app,
            authed("/api/console/apps/groceries/errors?status=bogus", &session),
        )
        .await;
        assert_eq!(bad_status, StatusCode::BAD_REQUEST);
        assert_eq!(
            bad_body.parse::<serde_json::Value>().unwrap()["error"],
            "bad_status"
        );
    }

    async fn seed_local_issue(
        pool: &SqlitePool,
        fp: &str,
        status: &str,
        resolved_at: Option<i64>,
        now: i64,
        source: &str,
    ) {
        sqlx::query(
            "INSERT INTO error_issue (app_id, fingerprint, message, frame, count, first_seen, last_seen, status, source, resolved_at) \
             VALUES ('app-groceries', ?1, 'Error: kaboom', 'at handler (x:1:2)', 2, ?2, ?3, ?4, ?5, ?6)",
        )
        .bind(fp)
        .bind(now - 60_000)
        .bind(now - 1_000)
        .bind(status)
        .bind(source)
        .bind(resolved_at)
        .execute(pool)
        .await
        .unwrap();
    }
    /// One scripted overview row in the stub's wire shape.
    fn wire_issue(fp: &str, status: &str, regressed: bool, now: i64) -> serde_json::Value {
        serde_json::json!({
            "fingerprint": fp,
            "message": "Error: kaboom",
            "culprit": "at handler (x:1:2)",
            "source": "server",
            "count": 2,
            "firstSeenUs": (now - 60_000) * 1000,
            "lastSeenUs": (now - 1_000) * 1000,
            "status": status,
            "regressed": regressed,
            "statusAtUs": null,
            "hourly": [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2],
            "events": [],
        })
    }

    async fn seed_log(pool: &SqlitePool, seq: i64, ts_secs: i64, stream: &str, line: &str) {
        sqlx::query(
            "INSERT INTO app_log (app_id, seq, ts, stream, line) \
             VALUES ('app-groceries', ?1, ?2, ?3, ?4)",
        )
        .bind(seq)
        .bind(ts_secs)
        .bind(stream)
        .bind(line)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn errors_tabs_carry_counts_and_regressed_flags() {
        let (app, pool, stub) = test_app_with_stub().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        // One scripted group (grouping is the server's, covered live):
        // the test asserts the console's tab counts and regressed flags.
        stub.script(
            "GET",
            "errors",
            200,
            serde_json::json!({
                "issues": [
                    wire_issue("fp-open", "open", false, now),
                    wire_issue("fp-regressed", "open", true, now),
                    wire_issue("fp-resolved", "resolved", false, now),
                    wire_issue("fp-ignored", "ignored", false, now),
                ],
                "counts": {"open": 2, "resolved": 1, "ignored": 1},
                "s5xxLastHour": 0,
            }),
        )
        .await;
        let session = login(&pool, "ana@example.com").await;
        let (_, _, body) = send(&app, authed("/api/console/apps/groceries/errors", &session)).await;
        let body: serde_json::Value = body.parse().unwrap();
        assert_eq!(
            body["counts"],
            serde_json::json!({"open": 2, "resolved": 1, "ignored": 1}),
            "tabs count every status, not just the 50-issue page"
        );
        let by_fp = |fp: &str| {
            body["issues"]
                .as_array()
                .unwrap()
                .iter()
                .find(|i| i["fingerprint"] == fp)
                .cloned()
                .unwrap()
        };
        assert_eq!(by_fp("fp-open")["regressed"], false);
        assert_eq!(
            by_fp("fp-regressed")["regressed"],
            true,
            "open with a stamp is a regression"
        );
        assert_eq!(by_fp("fp-resolved")["regressed"], false);
        assert_eq!(by_fp("fp-ignored")["regressed"], false);
        // Hosted mapping: a regression's stamp is the new occurrence, not
        // presented as a resolution date.
        assert!(by_fp("fp-regressed")["resolved_at"].is_null());
    }

    #[tokio::test]
    async fn errors_triage_moves_issues_and_audits_console() {
        let (app, pool, stub) = test_app_with_stub().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        seed_app(&pool, "ben@example.com", "benblog", now).await;
        // Triage replies plus the emptied open tab are scripted
        // (transitions are the server's): the test asserts the console's
        // mapping, refusal paths and auditing.
        stub.script("PATCH", "errors", 200, serde_json::json!({"updated": 1}))
            .await;
        stub.script(
            "GET",
            "errors",
            200,
            serde_json::json!({
                "issues": [], "counts": {"open": 0, "resolved": 1, "ignored": 0}, "s5xxLastHour": 0,
            }),
        )
        .await;
        stub.script("PATCH", "errors", 200, serde_json::json!({"updated": 1}))
            .await;
        stub.script("PATCH", "errors", 200, serde_json::json!({"updated": 1}))
            .await;
        let session = login(&pool, "ana@example.com").await;
        // Resolve moves the issue out of the open tab.
        let (status, _, body) = send(
            &app,
            post_json(
                "/api/console/apps/groceries/errors/fp1/resolve",
                &session,
                serde_json::json!({}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let body: serde_json::Value = body.parse().unwrap();
        assert_eq!(
            body,
            serde_json::json!({"fingerprint": "fp1", "status": "resolved", "updated": 1})
        );
        let (_, _, open) = send(
            &app,
            authed("/api/console/apps/groceries/errors?status=open", &session),
        )
        .await;
        assert!(open.parse::<serde_json::Value>().unwrap()["issues"]
            .as_array()
            .unwrap()
            .is_empty());
        // Ignore then reopen round-trips the stamp.
        let (status, _, _) = send(
            &app,
            post_json(
                "/api/console/apps/groceries/errors/fp1/ignore",
                &session,
                serde_json::json!({}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _, body) = send(
            &app,
            post_json(
                "/api/console/apps/groceries/errors/fp1/reopen",
                &session,
                serde_json::json!({}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.parse::<serde_json::Value>().unwrap()["status"], "open");
        // Unknown fingerprints 404, exactly like a missing app.
        let (status, _, _) = send(
            &app,
            post_json(
                "/api/console/apps/groceries/errors/nope/resolve",
                &session,
                serde_json::json!({}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        // A foreign slug answers exactly like a missing one.
        let (status, _, _) = send(
            &app,
            post_json(
                "/api/console/apps/benblog/errors/fp1/resolve",
                &session,
                serde_json::json!({}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        // No session: 401 even with the right shape.
        let (status, _, _) = send(
            &app,
            same_origin(Request::post(
                "/api/console/apps/groceries/errors/fp1/resolve",
            ))
            .body(Body::from("{}"))
            .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        // The console mutation is an agent_action row under the MCP tool
        // name, and the action log labels its client Console.
        let row: (String, Option<String>, Option<String>) = sqlx::query_as(
            "SELECT tool, consent_id, apikey_id FROM agent_action WHERE app_id = 'app-groceries' ORDER BY rowid DESC LIMIT 1",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.0, "triage_error");
        assert_eq!((row.1, row.2), (None, None));
        let (_, _, actions) = send(
            &app,
            authed("/api/console/apps/groceries/actions", &session),
        )
        .await;
        let actions: serde_json::Value = actions.parse().unwrap();
        let reopened = actions["actions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["tool"] == "triage_error")
            .expect("console triage is in the action log");
        assert_eq!(reopened["by"], "Console");
    }

    #[tokio::test]
    async fn hosted_triage_never_reads_or_updates_stale_local_issues_when_noite_is_missing() {
        let (app, pool) = app_without_noite().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        seed_local_issue(&pool, "fp1", "open", None, now, "server").await;
        let session = login(&pool, "ana@example.com").await;
        for uri in [
            "/api/console/apps/groceries/errors",
            "/api/console/apps/groceries/errors/fp1",
        ] {
            let (status, _, body) = send(&app, authed(uri, &session)).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
            assert!(!body.contains("fp1"));
        }
        let (status, _, _) = send(
            &app,
            post_json(
                "/api/console/apps/groceries/errors/bulk",
                &session,
                serde_json::json!({"action":"resolve", "fingerprints":["fp1"]}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        let issue: String = sqlx::query_scalar(
            "SELECT status FROM error_issue WHERE app_id='app-groceries' AND fingerprint='fp1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(issue, "open");
        let audits: i64 = sqlx::query_scalar("SELECT count(*) FROM agent_action WHERE app_id='app-groceries' AND tool='triage_error'")
            .fetch_one(&pool).await.unwrap();
        assert_eq!(audits, 0);
    }

    /// A hosted app's console logs/metrics/stream read Noite (same JSON
    /// shapes as native), never the local rows seeded alongside.
    #[tokio::test]
    async fn hosted_logs_metrics_and_stream_read_noite_never_local_rows() {
        let stub = crate::platform::noite_stub::spawn().await;
        let (app, pool) = hosted_test_app(&stub.base).await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        seed_log(&pool, 0, now / 1000, "stdout", "local stale line").await;
        sqlx::query("UPDATE app SET platform = 'noite', noite_project_id = 'h-1' WHERE id = 'app-groceries'")
            .execute(&pool).await.unwrap();
        // Tail, metrics and stream pages are scripted (filtering is the
        // server's, covered live on shapes): the test asserts the console
        // mapping and that local rows never leak in.
        let journal = serde_json::json!([
            {"seq": 11, "tsUs": 1_700_000_011_000_000i64, "stream": "stdout", "body": "hello hosted"},
            {"seq": 12, "tsUs": 1_700_000_012_000_000i64, "stream": "stderr", "body": "ERROR hosted boom"},
            {"seq": 13, "tsUs": 1_700_000_013_000_000i64, "stream": "stdout", "body": "hosted tail"},
        ]);
        // Initial page (?limit=2 tails to the last two), then the stream's
        // polls; extras are harmless.
        stub.state.script("GET", "logs", 200, serde_json::json!([
            {"seq": 12, "tsUs": 1_700_000_012_000_000i64, "stream": "stderr", "body": "ERROR hosted boom"},
            {"seq": 13, "tsUs": 1_700_000_013_000_000i64, "stream": "stdout", "body": "hosted tail"},
        ])).await;
        stub.state.script("GET", "logs", 200, journal.clone()).await;
        stub.state.script("GET", "logs", 200, journal).await;
        let session = login(&pool, "ana@example.com").await;

        let (status, _, body) = send(
            &app,
            authed("/api/console/apps/groceries/logs?limit=2", &session),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            !body.contains("local stale line"),
            "never the native row: {body}"
        );
        let page: serde_json::Value = body.parse().unwrap();
        let lines = page["lines"].as_array().unwrap();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["line"], "ERROR hosted boom");
        assert_eq!(lines[0]["ts"], 1_700_000_012_000i64);
        assert_eq!(lines[1]["line"], "hosted tail");
        assert_eq!(page["next_since"], 13);

        let (status, _, body) = send(
            &app,
            authed("/api/console/apps/groceries/metrics?hours=24", &session),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let page: serde_json::Value = body.parse().unwrap();
        assert_eq!(page["requests"], 120);
        assert_eq!(page["p50_ms"], 42);
        assert_eq!(page["p95_ms"], 180);
        assert_eq!(page["top_paths"][0]["path"], "/");
        assert_eq!(page["traffic"]["top"]["utm_source"][0]["key"], "news");

        // The SSE follow polls `sinceSeq` from the seed cursor and emits
        // the same `{lines}` pages (ms timestamps, no local rows).
        let mut stream_body = open_stream(
            &app,
            "/api/console/apps/groceries/logs/stream?since=11",
            &session,
        )
        .await;
        use http_body_util::BodyExt as _;
        let frame = tokio::time::timeout(std::time::Duration::from_secs(10), stream_body.frame())
            .await
            .expect("first hosted SSE tick")
            .expect("frame ok")
            .expect("first frame");
        let chunk = String::from_utf8(frame.into_data().unwrap().to_vec()).unwrap();
        assert!(
            chunk.contains("ERROR hosted boom"),
            "hosted line streams: {chunk}"
        );
        assert!(
            chunk.contains("hosted tail"),
            "hosted tail streams: {chunk}"
        );
        assert!(
            !chunk.contains("local stale line"),
            "never the native row: {chunk}"
        );
    }

    /// Noite down on the hosted arm: logs/metrics/stream answer 503 at
    /// open instead of silently serving stale native rows.
    #[tokio::test]
    async fn hosted_logs_metrics_and_stream_503_when_noite_is_down() {
        let stub = crate::platform::noite_stub::spawn().await;
        stub.state.fail_observe();
        let (app, pool) = hosted_test_app(&stub.base).await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        seed_log(&pool, 0, now / 1000, "stdout", "local stale line").await;
        sqlx::query("UPDATE app SET platform = 'noite', noite_project_id = 'h-1' WHERE id = 'app-groceries'")
            .execute(&pool).await.unwrap();
        let session = login(&pool, "ana@example.com").await;
        for uri in [
            "/api/console/apps/groceries/logs",
            "/api/console/apps/groceries/metrics?hours=24",
        ] {
            let (status, _, body) = send(&app, authed(uri, &session)).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{uri}: {body}");
            assert!(!body.contains("local stale line"), "{uri}: {body}");
        }
        // The bare tail seeds through Noite at open, so it 503s there too;
        // a `since`-seeded stream opens but ends on its first failed poll
        // (EventSource then reconnects) instead of serving local rows.
        let (status, _, _) = send(
            &app,
            authed("/api/console/apps/groceries/logs/stream", &session),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        let (status, _, body) = send(
            &app,
            authed("/api/console/apps/groceries/logs/stream?since=11", &session),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(!body.contains("local stale line"), "stream: {body}");
    }

    #[tokio::test]
    async fn errors_bulk_moves_a_selection_with_bounds() {
        let (app, pool, stub) = test_app_with_stub().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        // One scripted bulk update (transitions are the server's): unknown
        // fingerprints fall through to the {updated: 0} default.
        stub.script("PATCH", "errors", 200, serde_json::json!({"updated": 2}))
            .await;
        let session = login(&pool, "ana@example.com").await;
        let bulk = |action: &str, fps: serde_json::Value| {
            post_json(
                "/api/console/apps/groceries/errors/bulk",
                &session,
                serde_json::json!({"action": action, "fingerprints": fps}),
            )
        };
        let (status, _, body) = send(
            &app,
            bulk("resolve", serde_json::json!(["fp1", "fp2", "fpX"])),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let body: serde_json::Value = body.parse().unwrap();
        assert_eq!(
            body,
            serde_json::json!({"action": "resolve", "status": "resolved", "updated": 2})
        );
        // Unknown action, empty list and oversize lists refuse loudly.
        for (action, fps) in [
            ("explode", serde_json::json!(["fp1"])),
            ("resolve", serde_json::json!([])),
            ("resolve", serde_json::json!(vec!["fp1"; 101])),
        ] {
            let (status, _, error) = send(&app, bulk(action, fps)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "action {action}");
            assert!(error.contains("bad_"), "error code, got: {error}");
        }
        // Unknown fingerprints match nothing but still audit zero moves.
        let (status, _, body) = send(&app, bulk("ignore", serde_json::json!(["fpX"]))).await;
        assert_eq!(status, StatusCode::OK);
        // Unknown fingerprints match nothing and audit nothing.
        assert_eq!(body.parse::<serde_json::Value>().unwrap()["updated"], 0);
    }

    #[tokio::test]
    async fn error_detail_serves_sparkline_and_recent_lines() {
        let (app, pool, stub) = test_app_with_stub().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        // One scripted detail (aggregation is the server's, covered live
        // on shapes): the test asserts the console's sparkline and
        // recent-lines mapping.
        stub
            .script(
                "GET",
                "error-detail",
                200,
                serde_json::json!({
                    "issue": {
                        "fingerprint": "fp1", "message": "Error: kaboom",
                        "culprit": "at handler (x:1:2)", "source": "server", "count": 1,
                        "firstSeenUs": (now - 1_000) * 1000, "lastSeenUs": now * 1000,
                        "status": "open", "regressed": false, "statusAtUs": null,
                        "hourly": [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1],
                    },
                    "events": [{
                        "tsUs": now * 1000,
                        "logs": ["Error: kaboom"],
                        "frames": [{"function": "handler", "location": "x:1:2", "inApp": true}],
                    }],
                    "hourlyStartMs": now - 23 * 3_600_000,
                }),
            )
            .await;
        let fp = "fp1";
        let session = login(&pool, "ana@example.com").await;
        let (status, _, body) = send(
            &app,
            authed(
                &format!("/api/console/apps/groceries/errors/{fp}"),
                &session,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let body: serde_json::Value = body.parse().unwrap();
        assert_eq!(body["issue"]["fingerprint"], fp);
        assert_eq!(body["issue"]["count"], 1);
        assert_eq!(body["issue"]["status"], "open");
        assert_eq!(body["issue"]["regressed"], false);
        let sparkline = body["sparkline"].as_array().unwrap();
        assert_eq!(sparkline.len(), 24, "24 hourly buckets");
        assert_eq!(
            sparkline
                .iter()
                .map(|b| b["count"].as_i64().unwrap())
                .sum::<i64>(),
            1,
            "the one retained event lands in the window"
        );
        let recent = body["recent"].as_array().unwrap();
        assert_eq!(recent.len(), 2, "the event's own lines");
        assert!(recent[0]["line"].as_str().unwrap().contains("kaboom"));
        assert_eq!(recent[0]["fingerprint"], fp);
        let (status, _, _) = send(
            &app,
            authed("/api/console/apps/groceries/errors/nope", &session),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn logs_filters_page_and_reject_bad_shapes() {
        let (app, pool, stub) = test_app_with_stub().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        // Filtered pages are scripted (filtering is the server's, covered
        // live on shapes): the test asserts the console's mapping, paging
        // and bad-shape refusal per query. Bad shapes refuse console-side
        // and consume nothing.
        let ts_us = now / 1000 * 1_000_000;
        let entry = |seq: i64, stream: &str, body: &str| serde_json::json!({"seq": seq, "tsUs": ts_us, "stream": stream, "body": body});
        let serving = entry(0, "stdout", "INFO serving on :8080");
        let hello = entry(1, "stdout", "console.log hello visitor");
        let disk = entry(2, "stderr", "ERROR disk full on vol-9");
        let retry = entry(3, "stderr", "WARN retrying fetch");
        // ?q=DISK, ?stream=stderr&level=warn, the hour window, the empty
        // window, ?limit=2 tail, ?limit=2&before=: one script per call.
        for page in [
            vec![disk.clone()],
            vec![retry.clone()],
            vec![serving.clone(), hello.clone(), disk.clone(), retry.clone()],
            vec![],
            vec![disk.clone(), retry.clone()],
            vec![serving.clone(), hello.clone()],
        ] {
            stub.script("GET", "logs", 200, serde_json::Value::Array(page))
                .await;
        }
        let session = login(&pool, "ana@example.com").await;
        let get = |qs: &str| authed(&format!("/api/console/apps/groceries/logs{qs}"), &session);
        // Substring search is case-insensitive; stream and level filter.
        let (_, _, body) = send(&app, get("?q=DISK")).await;
        let lines = body.parse::<serde_json::Value>().unwrap()["lines"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["stream"], "stderr");
        let (_, _, body) = send(&app, get("?stream=stderr&level=warn")).await;
        let lines = body.parse::<serde_json::Value>().unwrap()["lines"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(lines.len(), 1);
        assert!(lines[0]["line"].as_str().unwrap().contains("retrying"));
        // Time range in unix ms; a window ending an hour ago is empty.
        let (_, _, body) = send(
            &app,
            get(&format!("?from={}&to={}", now - 3_600_000, now + 60_000)),
        )
        .await;
        assert_eq!(
            body.parse::<serde_json::Value>().unwrap()["lines"]
                .as_array()
                .unwrap()
                .len(),
            4
        );
        let (_, _, body) = send(&app, get(&format!("?to={}", now - 3_600_000))).await;
        assert!(body.parse::<serde_json::Value>().unwrap()["lines"]
            .as_array()
            .unwrap()
            .is_empty());
        // `Load older`: the newest lines strictly older than the seq.
        let (_, _, body) = send(&app, get("?limit=2")).await;
        let tail = body.parse::<serde_json::Value>().unwrap()["lines"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(tail[1]["line"].as_str().unwrap(), "WARN retrying fetch");
        assert_eq!(
            tail[1]["ts"].as_i64().unwrap(),
            ts_us / 1000,
            "console log timestamps are unix ms, like every other console time"
        );
        let before = tail[0]["seq"].as_u64().unwrap();
        let (_, _, body) = send(&app, get(&format!("?limit=2&before={before}"))).await;
        let older = body.parse::<serde_json::Value>().unwrap()["lines"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(older.len(), 2);
        assert!(older[0]["line"].as_str().unwrap().contains("serving"));
        // Bad shapes refuse loudly instead of silently returning everything.
        for qs in [
            "?stream=bogus",
            "?level=bogus",
            "?from=nope",
            "?from=5&to=4",
        ] {
            let (status, _, error) = send(&app, get(qs)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "query {qs}");
            let error: serde_json::Value = error.parse().unwrap();
            assert!(
                error["error"].as_str().unwrap().starts_with("bad_"),
                "query {qs}"
            );
        }
        let long_q = "q=".to_string() + &"x".repeat(201);
        let (status, _, _) = send(&app, get(&format!("?{long_q}"))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn logs_stream_emits_the_live_tail() {
        use http_body_util::BodyExt as _;
        let (app, pool, _, _) = test_app().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        seed_log(&pool, 0, now / 1000, "stdout", "hello persisted").await;
        let session = login(&pool, "ana@example.com").await;
        let res = app
            .clone()
            .oneshot(peer(authed(
                "/api/console/apps/groceries/logs/stream",
                &session,
            )))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers()["cache-control"], "no-store");
        assert!(
            res.headers()["content-type"]
                .to_str()
                .unwrap()
                .starts_with("text/event-stream"),
            "SSE content type"
        );
        let mut body = res.into_body();
        // The first tick always emits (possibly empty), so a few seconds
        // of waiting proves the stream is live without hanging the suite.
        let frame = tokio::time::timeout(std::time::Duration::from_secs(10), body.frame())
            .await
            .expect("first SSE tick")
            .expect("frame ok")
            .expect("first frame");
        let chunk = String::from_utf8(frame.into_data().unwrap().to_vec()).unwrap();
        assert!(chunk.starts_with("data: "), "SSE data frame, got: {chunk}");
        assert!(
            chunk.contains("\"lines\""),
            "log page payload, got: {chunk}"
        );
    }

    #[tokio::test]
    async fn secrets_need_session_and_same_origin() {
        let (app, pool, _, _) = test_app().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        // No cookie: 401, even same-origin.
        let (status, _, _) = send(
            &app,
            same_origin(Request::get("/api/console/apps/groceries/secrets"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        // Valid session but cross-site: 403.
        let session = login(&pool, "ana@example.com").await;
        let (status, _, _) = send(
            &app,
            Request::get("/api/console/apps/groceries/secrets")
                .header("cookie", session.clone())
                .header("sec-fetch-site", "cross-site")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn secrets_are_owner_scoped_and_names_only() {
        let (app, pool, stub) = test_app_with_stub().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        seed_app(&pool, "ben@example.com", "benblog", now).await;
        let iso = chrono::DateTime::from_timestamp_millis(now)
            .unwrap()
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        for name in ["STRIPE_KEY", "API_TOKEN"] {
            stub.seed_env("h-groceries", name, "shh", true, &iso).await;
        }
        let session = login(&pool, "ana@example.com").await;
        let (status, headers, body) = send(
            &app,
            authed("/api/console/apps/groceries/secrets", &session),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers["cache-control"], "no-store");
        let body: serde_json::Value = body.parse().unwrap();
        let names: Vec<&str> = body["secrets"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["API_TOKEN", "STRIPE_KEY"], "ordered by name");
        for secret in body["secrets"].as_array().unwrap() {
            assert_eq!(
                secret.as_object().unwrap().len(),
                2,
                "name + updated_at only, never a value: {secret}"
            );
            assert_eq!(secret["updated_at"], now);
        }
        let raw = body.to_string();
        assert!(!raw.contains("shh"), "no plaintext value in the response");
        // A foreign slug answers exactly like a missing one.
        let (foreign_status, _, foreign_body) =
            send(&app, authed("/api/console/apps/benblog/secrets", &session)).await;
        let (missing_status, _, missing) =
            send(&app, authed("/api/console/apps/nope/secrets", &session)).await;
        assert_eq!(foreign_status, StatusCode::NOT_FOUND);
        assert_eq!(missing_status, StatusCode::NOT_FOUND);
        assert_eq!(foreign_body, missing);
        assert_eq!(
            foreign_body.parse::<serde_json::Value>().unwrap()["error"],
            "not_found"
        );
    }
    fn post_json(path: &str, cookie: &str, body: serde_json::Value) -> Request<Body> {
        same_origin(Request::post(path).header("content-type", "application/json"))
            .header("cookie", cookie)
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    /// A bare account (no apps): the invite endpoints need none.
    async fn seed_account(pool: &SqlitePool, email: &str) {
        sqlx::query(
            "INSERT INTO user (id, email, lastActiveAt, createdAt, updatedAt) VALUES (?, ?, 0, 0, 0)",
        )
        .bind(format!("acct-{email}"))
        .bind(email)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn console_me_reports_is_admin() {
        let (app, pool, _, _) = test_app().await;
        seed_account(&pool, "ana@example.com").await;
        seed_account(&pool, "owner@example.com").await;
        let ana = login(&pool, "ana@example.com").await;
        let owner = login(&pool, "owner@example.com").await;

        let (status, _, body) = send(&app, authed("/api/console/me", &ana)).await;
        assert_eq!(status, StatusCode::OK);
        let me: serde_json::Value = body.parse().unwrap();
        assert_eq!(me["is_admin"], false);
        let (status, _, body) = send(&app, authed("/api/console/me", &owner)).await;
        assert_eq!(status, StatusCode::OK);
        let me: serde_json::Value = body.parse().unwrap();
        assert_eq!(me["is_admin"], true, "OUTER_ADMIN_EMAILS decides");
    }

    fn put_json(path: &str, cookie: &str, body: serde_json::Value) -> Request<Body> {
        same_origin(Request::put(path).header("content-type", "application/json"))
            .header("cookie", cookie)
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    fn delete_authed(path: &str, cookie: &str) -> Request<Body> {
        same_origin(Request::delete(path))
            .header("cookie", cookie)
            .body(Body::empty())
            .unwrap()
    }

    async fn action_rows(pool: &SqlitePool) -> Vec<(String, String, Option<String>)> {
        sqlx::query_as("SELECT tool, outcome, error_code FROM agent_action ORDER BY created_at")
            .fetch_all(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn console_visibility_pro_gate() {
        let (app, pool, _, _) = test_app().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        let session = login(&pool, "ana@example.com").await;
        let path = "/api/console/apps/groceries/visibility";

        // Free owner: `public` is refused with the MCP code and a user
        // message pointing to Pro.
        let (status, _, body) = send(
            &app,
            post_json(path, &session, serde_json::json!({"visibility": "public"})),
        )
        .await;
        assert_eq!(status, StatusCode::PAYMENT_REQUIRED);
        let body: serde_json::Value = body.parse().unwrap();
        assert_eq!(body["error"], "payment_required");
        assert!(
            body["user_message"].as_str().unwrap().contains("Pro"),
            "{body}"
        );

        // `unlisted` is always allowed, on any plan.
        let (status, _, body) = send(
            &app,
            post_json(
                path,
                &session,
                serde_json::json!({"visibility": "unlisted"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body.parse::<serde_json::Value>().unwrap()["visibility"],
            "unlisted"
        );

        // Pro owner: `public` flips the row.
        sqlx::query("UPDATE user SET plan = 'pro' WHERE id = 'acct-ana@example.com'")
            .execute(&pool)
            .await
            .unwrap();
        let (status, _, body) = send(
            &app,
            post_json(path, &session, serde_json::json!({"visibility": "public"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body.parse::<serde_json::Value>().unwrap()["visibility"],
            "public"
        );
        let visibility: Option<String> =
            sqlx::query_scalar("SELECT visibility FROM app WHERE slug = 'groceries'")
                .fetch_optional(&pool)
                .await
                .unwrap();
        assert_eq!(visibility.as_deref(), Some("public"));

        // Every attempt audited under the MCP tool name, with no grant or
        // key ids — the log labels the client "Console".
        let rows = action_rows(&pool).await;
        assert_eq!(rows.len(), 3, "{rows:?}");
        assert!(
            rows.iter().all(|(tool, _, _)| tool == "configure_app"),
            "{rows:?}"
        );
        assert!(rows.iter().any(|(_, outcome, _)| outcome == "ok"));
        assert!(rows.iter().any(|(_, outcome, code)| outcome == "error"
            && *code == Some("payment_required".to_string())));
        let ids: Vec<(Option<String>, Option<String>)> =
            sqlx::query_as("SELECT consent_id, apikey_id FROM agent_action")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert!(
            ids.iter().all(|(c, k)| c.is_none() && k.is_none()),
            "{ids:?}"
        );
        let listed = crate::mcp::actions::list(&pool, "app-groceries", None, 10)
            .await
            .unwrap();
        assert_eq!(listed.len(), 3);
        assert!(
            listed.iter().all(|row| row.client_label == "Console"),
            "{listed:?}"
        );
    }

    #[tokio::test]
    async fn console_always_on_pro_gate() {
        let (app, pool, _, _) = test_app().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        let session = login(&pool, "ana@example.com").await;
        let path = "/api/console/apps/groceries/always-on";

        // Free owner: `on` is refused with the MCP code and a user
        // message pointing to Pro.
        let (status, _, body) = send(
            &app,
            post_json(path, &session, serde_json::json!({"on": true})),
        )
        .await;
        assert_eq!(status, StatusCode::PAYMENT_REQUIRED);
        let body: serde_json::Value = body.parse().unwrap();
        assert_eq!(body["error"], "payment_required");
        assert!(
            body["user_message"].as_str().unwrap().contains("Pro"),
            "{body}"
        );

        // `off` is always allowed, on any plan.
        let (status, _, body) = send(
            &app,
            post_json(path, &session, serde_json::json!({"on": false})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body.parse::<serde_json::Value>().unwrap()["always_on"],
            false
        );

        // Pro owner: `on` flips the row.
        sqlx::query("UPDATE user SET plan = 'pro' WHERE id = 'acct-ana@example.com'")
            .execute(&pool)
            .await
            .unwrap();
        let (status, _, body) = send(
            &app,
            post_json(path, &session, serde_json::json!({"on": true})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body.parse::<serde_json::Value>().unwrap()["always_on"],
            true
        );
        let flag: i64 = sqlx::query_scalar("SELECT always_on FROM app WHERE slug = 'groceries'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(flag, 1);

        // Every attempt audited under the MCP tool name.
        let rows = action_rows(&pool).await;
        assert_eq!(rows.len(), 3, "{rows:?}");
        assert!(
            rows.iter().all(|(tool, _, _)| tool == "configure_app"),
            "{rows:?}"
        );
        assert!(rows.iter().any(|(_, outcome, _)| outcome == "ok"));
        assert!(rows.iter().any(|(_, outcome, code)| outcome == "error"
            && *code == Some("payment_required".to_string())));
    }

    #[tokio::test]
    async fn console_access_pro_gate() {
        let (app, pool, _, _) = test_app().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        let session = login(&pool, "ana@example.com").await;
        let path = "/api/console/apps/groceries/access";

        // Free owner: `pin` is refused with the MCP code and a user
        // message pointing to Pro.
        let (status, _, body) = send(
            &app,
            post_json(
                path,
                &session,
                serde_json::json!({"mode": "pin", "secret": "1234"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::PAYMENT_REQUIRED);
        let body: serde_json::Value = body.parse().unwrap();
        assert_eq!(body["error"], "payment_required");
        assert!(
            body["user_message"].as_str().unwrap().contains("Pro"),
            "{body}"
        );

        // `open` is always allowed, on any plan.
        let (status, _, body) = send(
            &app,
            post_json(path, &session, serde_json::json!({"mode": "open"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.parse::<serde_json::Value>().unwrap()["access"], "open");

        // Pro owner: `pin` flips the row, storing a hash, never the secret.
        sqlx::query("UPDATE user SET plan = 'pro' WHERE id = 'acct-ana@example.com'")
            .execute(&pool)
            .await
            .unwrap();
        let (status, _, body) = send(
            &app,
            post_json(
                path,
                &session,
                serde_json::json!({"mode": "pin", "secret": "1234"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.parse::<serde_json::Value>().unwrap()["access"], "pin");
        let (mode, hash): (String, Option<String>) =
            sqlx::query_as("SELECT access_mode, access_hash FROM app WHERE slug = 'groceries'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(mode, "pin");
        let hash = hash.expect("pin stores a hash");
        assert!(hash.starts_with("$argon2id$"), "{hash}");

        // Bad shapes are refused as invalid_argument.
        let (status, _, _) = send(
            &app,
            post_json(
                path,
                &session,
                serde_json::json!({"mode": "pin", "secret": "12"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // Every attempt audited under the MCP tool name, and no summary
        // ever carries the secret.
        let rows = action_rows(&pool).await;
        assert!(
            rows.iter().all(|(tool, _, _)| tool == "configure_app"),
            "{rows:?}"
        );
        assert!(rows.iter().any(|(_, outcome, _)| outcome == "ok"));
        assert!(rows.iter().any(|(_, outcome, code)| outcome == "error"
            && *code == Some("payment_required".to_string())));
        let summaries: Vec<String> =
            sqlx::query_scalar("SELECT summary FROM agent_action WHERE tool = 'configure_app' AND summary LIKE '%access%'")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert!(!summaries.is_empty());
        assert!(
            summaries.iter().all(|s| !s.contains("1234")),
            "audit never holds the secret: {summaries:?}"
        );
    }

    #[tokio::test]
    async fn console_adults_only_flips_the_flag() {
        let (app, pool, _, _) = test_app().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        seed_app(&pool, "bob@example.com", "bobshop", now).await;
        let ana = login(&pool, "ana@example.com").await;
        let bob = login(&pool, "bob@example.com").await;
        let path = "/api/console/apps/groceries/adults-only";

        // Owner flips the flag on, on any plan.
        let (status, _, body) = send(
            &app,
            post_json(path, &ana, serde_json::json!({"adults_only": true})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body.parse::<serde_json::Value>().unwrap()["adults_only"],
            true
        );
        let flag: i64 = sqlx::query_scalar("SELECT adults_only FROM app WHERE slug = 'groceries'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(flag, 1);

        // And back off.
        let (status, _, body) = send(
            &app,
            post_json(path, &ana, serde_json::json!({"adults_only": false})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body.parse::<serde_json::Value>().unwrap()["adults_only"],
            false
        );

        // Another owner's slug answers 404, exactly like a missing one.
        let (status, _, _) = send(
            &app,
            post_json(path, &bob, serde_json::json!({"adults_only": true})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Every attempt audited under the MCP tool name.
        let rows = action_rows(&pool).await;
        assert!(
            rows.iter().all(|(tool, _, _)| tool == "configure_app"),
            "{rows:?}"
        );
        assert!(rows.iter().any(|(_, outcome, _)| outcome == "ok"));
    }

    #[tokio::test]
    async fn console_browser_telemetry_flips_without_a_pro_gate() {
        let (app, pool, _, _) = test_app().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        seed_app(&pool, "bob@example.com", "bobshop", now).await;
        // Collaborators count only while the owner is Pro (spec §7.4); the
        // telemetry flag itself stays ungated on every plan.
        sqlx::query("UPDATE user SET plan = 'pro' WHERE email = 'ana@example.com'")
            .execute(&pool)
            .await
            .unwrap();
        seed_account(&pool, "bruno@example.com").await;
        sqlx::query(
            "INSERT INTO app_collaborator (app_id, email, userId, added_at) \
             VALUES ('app-groceries', 'bruno@example.com', 'acct-bruno@example.com', ?1)",
        )
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
        let ana = login(&pool, "ana@example.com").await;
        let bob = login(&pool, "bob@example.com").await;
        let bruno = login(&pool, "bruno@example.com").await;
        let path = "/api/console/apps/groceries/browser-telemetry";

        // Free owner: the flag defaults on and flips off with no Pro gate.
        let flag: i64 =
            sqlx::query_scalar("SELECT browser_telemetry FROM app WHERE slug = 'groceries'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(flag, 1);
        let (status, _, body) = send(
            &app,
            post_json(path, &ana, serde_json::json!({"on": false})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body.parse::<serde_json::Value>().unwrap()["browser_telemetry"],
            false
        );
        let flag: i64 =
            sqlx::query_scalar("SELECT browser_telemetry FROM app WHERE slug = 'groceries'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(flag, 0);

        // The detail builder carries the flag for the settings card.
        let (status, _, detail) = send(&app, authed("/api/console/apps/groceries", &ana)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            detail.parse::<serde_json::Value>().unwrap()["browser_telemetry"],
            false
        );

        // And back on.
        let (status, _, body) =
            send(&app, post_json(path, &ana, serde_json::json!({"on": true}))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body.parse::<serde_json::Value>().unwrap()["browser_telemetry"],
            true
        );

        // A collaborator reads 403 with the owner-only message.
        let (status, _, refused) = send(
            &app,
            post_json(path, &bruno, serde_json::json!({"on": false})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(
            refused.parse::<serde_json::Value>().unwrap()["error"],
            "forbidden"
        );

        // Another owner's slug answers 404, exactly like a missing one.
        let (status, _, _) = send(
            &app,
            post_json(path, &bob, serde_json::json!({"on": false})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Every successful flip audited under the endpoint's tool name.
        let rows = action_rows(&pool).await;
        assert!(
            rows.iter()
                .all(|(tool, _, _)| tool == "set_browser_telemetry"),
            "{rows:?}"
        );
        assert_eq!(
            rows.iter()
                .filter(|(_, outcome, _)| outcome == "ok")
                .count(),
            2
        );
    }

    #[tokio::test]
    async fn console_visibility_rejects_bad_value_foreign_slugs_and_cross_site() {
        let (app, pool, _, _) = test_app().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        seed_app(&pool, "bob@example.com", "bobshop", now).await;
        let ana = login(&pool, "ana@example.com").await;
        let bob = login(&pool, "bob@example.com").await;
        let path = "/api/console/apps/groceries/visibility";

        let (status, _, body) = send(
            &app,
            post_json(path, &ana, serde_json::json!({"visibility": "everyone"})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body.parse::<serde_json::Value>().unwrap()["error"],
            "invalid_argument"
        );

        // Another owner's slug answers 404, exactly like a missing one.
        let (status, _, _) = send(
            &app,
            post_json(path, &bob, serde_json::json!({"visibility": "unlisted"})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Same-origin required, like every other /api/console route.
        let (status, _, _) = send(
            &app,
            Request::post(path)
                .header("content-type", "application/json")
                .header("cookie", ana)
                .body(Body::from(r#"{"visibility":"unlisted"}"#))
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn console_rename_moves_the_app_and_audits_as_console() {
        let (app, pool, _, _) = test_app().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        // Native fixture: hosted apps refuse renames (tested below).
        sqlx::query("UPDATE app SET platform = 'native' WHERE id = 'app-groceries'")
            .execute(&pool)
            .await
            .unwrap();
        let cookie = login(&pool, "ana@example.com").await;

        let (status, _, body) = send(
            &app,
            post_json(
                "/api/console/apps/groceries/rename",
                &cookie,
                serde_json::json!({"slug": "pantry"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let out: serde_json::Value = body.parse().unwrap();
        assert_eq!(out["slug"], "pantry");
        assert_eq!(out["url"], "http://pantry.outer.localhost");

        // The row flipped and the old slug keeps a non-blocking redirect.
        let id: String = sqlx::query_scalar("SELECT id FROM app WHERE slug = 'pantry'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(id, "app-groceries");
        let row: Option<String> =
            sqlx::query_scalar("SELECT renamed_to FROM slug_redirect WHERE slug = 'groceries'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(row.as_deref(), Some("pantry"));

        // The audit row is the MCP tool name with both credential columns
        // NULL, and the action log reads that pair as "Console".
        let audit: (String, String, Option<String>, Option<String>) = sqlx::query_as(
            "SELECT tool, summary, consent_id, apikey_id FROM agent_action WHERE app_id = 'app-groceries' AND tool = 'configure_app' AND summary LIKE '%slug groceries to pantry%'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(audit.1, "configure_app slug groceries to pantry");
        assert!(audit.2.is_none() && audit.3.is_none());
        let (status, _, body) =
            send(&app, authed("/api/console/apps/pantry/actions", &cookie)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let actions: serde_json::Value = body.parse().unwrap();
        let entry = actions["actions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["tool"] == "configure_app")
            .expect("rename audit row listed");
        assert_eq!(entry["by"], "Console");
        assert_eq!(entry["summary"], "configure_app slug groceries to pantry");
    }
    #[tokio::test]
    async fn console_rename_refuses_a_hosted_app_before_any_effect() {
        let (app, pool, _, _) = test_app().await;
        let now = crate::auth::now_ms();
        // seed_app plants a hosted (Noite) app.
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        let cookie = login(&pool, "ana@example.com").await;

        let (status, _, body) = send(
            &app,
            post_json(
                "/api/console/apps/groceries/rename",
                &cookie,
                serde_json::json!({"slug": "pantry"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        let err: serde_json::Value = body.parse().unwrap();
        assert_eq!(err["error"], "invalid_argument");
        assert!(
            err["message"].as_str().unwrap().contains("hosted"),
            "hosted refusal: {err}"
        );
        // Nothing moved: the row keeps its slug and no redirect was left.
        let slug: String = sqlx::query_scalar("SELECT slug FROM app WHERE id = 'app-groceries'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(slug, "groceries");
        let redirect: Option<String> =
            sqlx::query_scalar("SELECT renamed_to FROM slug_redirect WHERE slug = 'groceries'")
                .fetch_optional(&pool)
                .await
                .unwrap();
        assert_eq!(redirect, None);
    }

    #[tokio::test]
    async fn console_rename_needs_same_origin_owner_and_shape() {
        let (app, pool, _, _) = test_app().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        seed_app(&pool, "bob@example.com", "bobapp", now).await;
        let cookie = login(&pool, "ana@example.com").await;

        // No same-origin metadata: refuse before touching anything.
        let (status, _, _) = send(
            &app,
            Request::post("/api/console/apps/groceries/rename")
                .header("cookie", cookie.clone())
                .header("content-type", "application/json")
                .body(Body::from(r#"{"slug":"pantry"}"#))
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        // Foreign slug answers exactly like a missing one.
        let (status, _, _) = send(
            &app,
            post_json(
                "/api/console/apps/bobapp/rename",
                &cookie,
                serde_json::json!({"slug": "bobbins"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        // Missing and misshapen bodies are 400 with the MCP error codes.
        for body in [
            serde_json::json!({}),
            serde_json::json!({"slug": ""}),
            serde_json::json!({"slug": "Bad_Shape"}),
        ] {
            let (status, _, text) = send(
                &app,
                post_json("/api/console/apps/groceries/rename", &cookie, body.clone()),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            let err: serde_json::Value = text.parse().unwrap();
            assert_eq!(err["error"], "invalid_argument", "{body}");
            assert!(err["message"].is_string(), "{body}");
            assert!(err["user_message"].is_null(), "{body}");
        }
        // Nothing moved.
        let slug: String = sqlx::query_scalar("SELECT slug FROM app WHERE id = 'app-groceries'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(slug, "groceries");
    }

    #[tokio::test]
    async fn console_delete_requires_confirm_and_is_owner_scoped() {
        let (app, pool, _, _) = test_app().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        seed_app(&pool, "bob@example.com", "bobshop", now).await;
        let ana = login(&pool, "ana@example.com").await;
        let bob = login(&pool, "bob@example.com").await;
        let path = "/api/console/apps/groceries/delete";

        // A wrong confirm refuses and deletes nothing.
        let (status, _, body) = send(
            &app,
            post_json(path, &ana, serde_json::json!({"confirm": "grocerie"})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body.parse::<serde_json::Value>().unwrap()["error"],
            "invalid_argument"
        );
        let (status, _, body) = send(&app, authed("/api/console/apps", &ana)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("groceries"), "{body}");

        // Another owner's slug answers 404, exactly like a missing one.
        let (status, _, _) = send(
            &app,
            post_json(path, &bob, serde_json::json!({"confirm": "groceries"})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // The exact slug deletes: the rail drops the app and frees the slug
        // at once — no redirect, no reservation.
        let (status, _, body) = send(
            &app,
            post_json(path, &ana, serde_json::json!({"confirm": "groceries"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let body: serde_json::Value = body.parse().unwrap();
        assert_eq!(body["deleted"], true);
        let (status, _, body) = send(&app, authed("/api/console/apps", &ana)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!body.contains("groceries"), "{body}");
        let redirect: Option<String> =
            sqlx::query_scalar("SELECT renamed_to FROM slug_redirect WHERE slug = 'groceries'")
                .fetch_optional(&pool)
                .await
                .unwrap();
        assert_eq!(redirect, None);
    }

    #[tokio::test]
    async fn console_secrets_round_trip_never_returns_values() {
        let (app, pool, _, _) = test_app().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        seed_app(&pool, "bob@example.com", "bobshop", now).await;
        let ana = login(&pool, "ana@example.com").await;
        let bob = login(&pool, "bob@example.com").await;
        let put_path = "/api/console/apps/groceries/secrets/API_KEY";

        let (status, _, body) = send(
            &app,
            put_json(put_path, &ana, serde_json::json!({"value": "s3cr3t-value"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let body: serde_json::Value = body.parse().unwrap();
        assert_eq!(body["name"], "API_KEY");
        assert_eq!(body["applies"], "next deploy");
        assert!(body["updated_at"].as_i64().is_some_and(|at| at >= now));

        // Neither the write nor the read ever carries the value.
        let (status, _, body) =
            send(&app, authed("/api/console/apps/groceries/secrets", &ana)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!body.contains("s3cr3t-value"), "{body}");
        let list: serde_json::Value = body.parse().unwrap();
        assert_eq!(list["secrets"].as_array().unwrap().len(), 1);
        assert_eq!(list["secrets"][0]["name"], "API_KEY");

        // Replace re-validates: lowercase and oversize values refuse.
        let (status, _, _) = send(
            &app,
            put_json(
                "/api/console/apps/groceries/secrets/lower",
                &ana,
                serde_json::json!({"value": "x"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let big = "v".repeat(crate::secrets::MAX_VALUE_BYTES + 1);
        let (status, _, _) = send(
            &app,
            put_json(put_path, &ana, serde_json::json!({"value": big})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // Another owner sees 404 on the write.
        let (status, _, _) = send(
            &app,
            put_json(put_path, &bob, serde_json::json!({"value": "x"})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Remove, then removing again is 404.
        let (status, _, body) = send(&app, delete_authed(put_path, &ana)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body.parse::<serde_json::Value>().unwrap()["name"],
            "API_KEY"
        );
        let (status, _, _) = send(&app, delete_authed(put_path, &ana)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // The secret mutations audited under the MCP tool names.
        let rows = action_rows(&pool).await;
        let tools: Vec<&str> = rows.iter().map(|(tool, _, _)| tool.as_str()).collect();
        assert!(tools.contains(&"set_secret"), "{tools:?}");
        assert!(tools.contains(&"set_secret"), "{tools:?}");
    }

    #[tokio::test]
    async fn console_secrets_refuse_platform_notify_names() {
        let (app, pool, _, _) = test_app().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        let ana = login(&pool, "ana@example.com").await;
        for name in ["OUTER_NOTIFY_URL", "OUTER_NOTIFY_TOKEN"] {
            let (status, _, body) = send(
                &app,
                put_json(
                    &format!("/api/console/apps/groceries/secrets/{name}"),
                    &ana,
                    serde_json::json!({"value": "v"}),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{name}");
            let body: serde_json::Value = body.parse().unwrap();
            assert_eq!(body["error"], "invalid_argument");
            assert!(
                body["message"]
                    .as_str()
                    .unwrap()
                    .contains("provided by the platform"),
                "{name}: {body}"
            );
        }
    }

    #[tokio::test]
    async fn console_notify_owner_flips_only_the_owner_bit() {
        let (app, pool, _, _) = test_app().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        let ana = login(&pool, "ana@example.com").await;
        let path = "/api/console/apps/groceries/notify";

        let (status, _, body) = send(&app, authed(path, &ana)).await;
        assert_eq!(status, StatusCode::OK);
        let got: serde_json::Value = body.parse().unwrap();
        assert_eq!(got["role"], "owner");
        assert_eq!(got["notify"], true, "owner starts subscribed");

        let (status, _, body) = send(
            &app,
            post_json(path, &ana, serde_json::json!({"on": false})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.parse::<serde_json::Value>().unwrap()["notify"], false);
        let flag: i64 = sqlx::query_scalar("SELECT notify_owner FROM app WHERE slug = 'groceries'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(flag, 0);

        let (status, _, _) =
            send(&app, post_json(path, &ana, serde_json::json!({"on": true}))).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _, body) = send(&app, authed(path, &ana)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.parse::<serde_json::Value>().unwrap()["notify"], true);
    }

    #[tokio::test]
    async fn console_notify_collaborator_flips_only_their_own_row() {
        let (app, pool, _, _) = test_app().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        // Collaborators count only while the owner is Pro (spec §7.4).
        sqlx::query("UPDATE user SET plan = 'pro' WHERE email = 'ana@example.com'")
            .execute(&pool)
            .await
            .unwrap();
        seed_account(&pool, "cara@example.com").await;
        sqlx::query(
            "INSERT INTO app_collaborator (app_id, email, userId, added_at, notify) \
             VALUES ('app-groceries', 'cara@example.com', 'acct-cara@example.com', 1, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        let ana = login(&pool, "ana@example.com").await;
        let cara = login(&pool, "cara@example.com").await;
        let path = "/api/console/apps/groceries/notify";

        let (status, _, body) = send(&app, authed(path, &cara)).await;
        assert_eq!(status, StatusCode::OK);
        let got: serde_json::Value = body.parse().unwrap();
        assert_eq!(got["role"], "collaborator");
        assert_eq!(got["notify"], false, "opt-in starts off");

        let (status, _, body) = send(
            &app,
            post_json(path, &cara, serde_json::json!({"on": true})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.parse::<serde_json::Value>().unwrap()["notify"], true);
        // The collaborator's row flips; the owner's bit is untouched.
        let (row, owner): (i64, i64) = sqlx::query_as(
            "SELECT (SELECT notify FROM app_collaborator WHERE app_id = 'app-groceries' \
             AND email = 'cara@example.com'), \
             (SELECT notify_owner FROM app WHERE slug = 'groceries')",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!((row, owner), (1, 1));
        // The owner still reads their own subscription, unchanged.
        let (status, _, body) = send(&app, authed(path, &ana)).await;
        assert_eq!(status, StatusCode::OK);
        let got: serde_json::Value = body.parse().unwrap();
        assert_eq!(got["role"], "owner");
        assert_eq!(got["notify"], true);
    }

    /// The account-level app-messages switch holds the app page toggle off
    /// and disabled: the app detail and the per-app endpoint both report
    /// the effective state plus the muted flag.
    #[tokio::test]
    async fn console_notify_account_switch_holds_app_off() {
        let (app, pool, _, _) = test_app().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        let ana = login(&pool, "ana@example.com").await;
        // Per-app bit on (the seed default), account switch off.
        crate::alerts::apply_unsubscribe(
            &pool,
            b"outer-test-unsub-key",
            "acct-ana@example.com",
            crate::alerts::SCOPE_APP_MESSAGES,
            now,
        )
        .await
        .unwrap();
        let (status, _, body) =
            send(&app, authed("/api/console/apps/groceries/notify", &ana)).await;
        assert_eq!(status, StatusCode::OK);
        let got: serde_json::Value = body.parse().unwrap();
        assert_eq!(got["notify"], false, "effective state is off");
        assert_eq!(got["account_muted"], true, "UI renders off and disabled");
        // The app detail card agrees.
        let (status, _, body) = send(&app, authed("/api/console/apps/groceries", &ana)).await;
        assert_eq!(status, StatusCode::OK);
        let got: serde_json::Value = body.parse().unwrap();
        assert_eq!(got["notify"], false);
        assert_eq!(got["notify_account_muted"], true);
    }

    #[tokio::test]
    async fn console_notify_scoping_matches_the_console_convention() {
        let (app, pool, _, _) = test_app().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        seed_account(&pool, "bob@example.com").await;
        seed_account(&pool, "owner@example.com").await;
        let bob = login(&pool, "bob@example.com").await;
        let admin = login(&pool, "owner@example.com").await;
        let path = "/api/console/apps/groceries/notify";

        // A non-member reads 404 exactly like a missing app, on both verbs.
        let (status, _, body) = send(&app, authed(path, &bob)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            body.parse::<serde_json::Value>().unwrap()["error"],
            "not_found"
        );
        let (status, _, body) =
            send(&app, post_json(path, &bob, serde_json::json!({"on": true}))).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            body.parse::<serde_json::Value>().unwrap()["error"],
            "not_found"
        );

        // The admin override reads the owner's bit but cannot flip it: it
        // owns no subscription of its own.
        let (status, _, body) = send(&app, authed(path, &admin)).await;
        assert_eq!(status, StatusCode::OK);
        let got: serde_json::Value = body.parse().unwrap();
        assert_eq!(got["role"], "owner");
        assert_eq!(got["notify"], true);
        assert_eq!(got["admin"], true);
        let (status, _, body) = send(
            &app,
            post_json(path, &admin, serde_json::json!({"on": false})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(
            body.parse::<serde_json::Value>().unwrap()["error"],
            "forbidden"
        );

        // A cross-site request is refused like the other console writes,
        // with or without any fetch metadata at all.
        let ana = login(&pool, "ana@example.com").await;
        for req in [
            Request::get(path)
                .header("cookie", ana.clone())
                .body(Body::empty())
                .unwrap(),
            Request::get(path)
                .header("cookie", ana.clone())
                .header("sec-fetch-site", "cross-site")
                .body(Body::empty())
                .unwrap(),
            Request::post(path)
                .header("cookie", ana.clone())
                .header("content-type", "application/json")
                .body(Body::from(r#"{"on":false}"#))
                .unwrap(),
        ] {
            let (status, _, body) = send(&app, req).await;
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert_eq!(
                body.parse::<serde_json::Value>().unwrap()["error"],
                "forbidden"
            );
        }
    }

    #[tokio::test]
    async fn console_notify_rotate_is_owner_only_and_bumps_the_gen() {
        let (app, pool, _, _) = test_app().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        // Collaborators count only while the owner is Pro (spec §7.4).
        sqlx::query("UPDATE user SET plan = 'pro' WHERE email = 'ana@example.com'")
            .execute(&pool)
            .await
            .unwrap();
        seed_account(&pool, "bob@example.com").await;
        seed_account(&pool, "cara@example.com").await;
        sqlx::query(
            "INSERT INTO app_collaborator (app_id, email, userId, added_at, notify) \
             VALUES ('app-groceries', 'cara@example.com', 'acct-cara@example.com', 1, 1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        let ana = login(&pool, "ana@example.com").await;
        let bob = login(&pool, "bob@example.com").await;
        let cara = login(&pool, "cara@example.com").await;
        let path = "/api/console/apps/groceries/notify/rotate";

        // Owner rotates: the generation bumps and the answer says which.
        let (status, _, body) = send(&app, post_json(path, &ana, serde_json::json!({}))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.parse::<serde_json::Value>().unwrap()["gen"], 1);
        let gen: i64 =
            sqlx::query_scalar("SELECT notify_token_gen FROM app WHERE slug = 'groceries'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(gen, 1);

        // A collaborator reads 403 (never 404: the slug is theirs); a
        // non-member reads the owner-scoped 404.
        let (status, _, body) = send(&app, post_json(path, &cara, serde_json::json!({}))).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(
            body.parse::<serde_json::Value>().unwrap()["error"],
            "forbidden"
        );
        let (status, _, body) = send(&app, post_json(path, &bob, serde_json::json!({}))).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            body.parse::<serde_json::Value>().unwrap()["error"],
            "not_found"
        );
        // Neither refusal bumps the generation.
        let gen: i64 =
            sqlx::query_scalar("SELECT notify_token_gen FROM app WHERE slug = 'groceries'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(gen, 1);
    }

    #[tokio::test]
    async fn console_rollback_refuses_unknown_sha_without_spending_quota() {
        let (app, pool, _, _) = test_app().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        let ana = login(&pool, "ana@example.com").await;

        let (status, _, body) = send(
            &app,
            post_json(
                "/api/console/apps/groceries/rollback",
                &ana,
                serde_json::json!({"sha": "0123456789abcdef0123456789abcdef01234567"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let body: serde_json::Value = body.parse().unwrap();
        assert_eq!(body["error"], "invalid_argument");

        // Refused before the claim: the daily rollback budget is untouched.
        let spent: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM rollback_day WHERE app_id = 'app-groceries'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(spent, 0);
        let rows = action_rows(&pool).await;
        assert!(
            rows.iter().any(|(tool, outcome, code)| tool == "rollback"
                && outcome == "error"
                && *code == Some("invalid_argument".to_string())),
            "{rows:?}"
        );
    }

    #[tokio::test]
    async fn console_retry_refuses_unknown_sha_without_triggering() {
        let (app, pool, stub) = test_app_with_stub().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        let ana = login(&pool, "ana@example.com").await;

        let (status, _, body) = send(
            &app,
            post_json(
                "/api/console/apps/groceries/retry",
                &ana,
                serde_json::json!({"sha": "0123456789abcdef0123456789abcdef01234567"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        let body: serde_json::Value = body.parse().unwrap();
        assert_eq!(body["error"], "invalid_argument");

        // Refused before the trigger: no attempt was queued on Noite.
        assert!(stub.deploy_attempts("h-groceries").await.is_empty());
        let rows = action_rows(&pool).await;
        assert!(
            rows.iter().any(|(tool, outcome, code)| tool == "retry"
                && outcome == "error"
                && *code == Some("invalid_argument".to_string())),
            "{rows:?}"
        );
    }

    #[tokio::test]
    async fn console_retry_requeues_a_failed_deploy_as_a_new_attempt() {
        let (app, pool, stub) = test_app_with_stub().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        let sha = "f".repeat(40);
        let first = stub.seed_deploy("h-groceries", &sha, "failed").await;
        let ana = login(&pool, "ana@example.com").await;

        let (status, _, body) = send(
            &app,
            post_json(
                "/api/console/apps/groceries/retry",
                &ana,
                serde_json::json!({"sha": sha}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let body: serde_json::Value = body.parse().unwrap();
        assert_eq!(body["sha"], sha);
        assert_eq!(body["deploy"]["status"], "building");

        // A NEW attempt for the same sha: the failed one is never replayed
        // (the default `deploy` idempotency key would have returned it).
        let attempts = stub.deploy_attempts("h-groceries").await;
        assert_eq!(attempts.len(), 2, "{attempts:?}");
        assert!(attempts.iter().all(|(_, s, _)| s == &sha), "{attempts:?}");
        assert!(
            attempts.iter().any(|(id, _, _)| id == &first),
            "{attempts:?}"
        );
        assert!(
            attempts.iter().any(|(id, _, _)| id != &first),
            "{attempts:?}"
        );

        let rows = action_rows(&pool).await;
        assert!(
            rows.iter()
                .any(|(tool, outcome, _)| tool == "retry" && outcome == "ok"),
            "{rows:?}"
        );
    }

    #[tokio::test]
    async fn console_retry_refuses_successful_and_live_shas() {
        let (app, pool, stub) = test_app_with_stub().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        // The stub serves `serving`, which maps onto `success`.
        stub.seed_deploy("h-groceries", &"s".repeat(40), "serving")
            .await;
        stub.seed_deploy("h-groceries", &"b".repeat(40), "building")
            .await;
        let ana = login(&pool, "ana@example.com").await;

        // A successful sha is rolled back to, never retried.
        let (status, _, body) = send(
            &app,
            post_json(
                "/api/console/apps/groceries/retry",
                &ana,
                serde_json::json!({"sha": "s".repeat(40)}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body.parse::<serde_json::Value>().unwrap()["error"],
            "invalid_argument"
        );

        // A live sha is already running: poll it instead.
        let (status, _, body) = send(
            &app,
            post_json(
                "/api/console/apps/groceries/retry",
                &ana,
                serde_json::json!({"sha": "b".repeat(40)}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body.parse::<serde_json::Value>().unwrap()["error"],
            "conflict"
        );
    }

    async fn seed_pro_app(pool: &SqlitePool, owner: &str, slug: &str, now: i64) {
        // seed_app inserts the account row too; the plan flips after.
        seed_app(pool, owner, slug, now).await;
        sqlx::query("UPDATE user SET plan = 'pro' WHERE email = ?1")
            .bind(owner)
            .execute(pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn console_collaborators_owner_invite_and_remove_flow() {
        let (app, pool, _, _) = test_app().await;
        let now = crate::auth::now_ms();
        seed_pro_app(&pool, "ana@example.com", "groceries", now).await;
        let owner = login(&pool, "ana@example.com").await;

        let (status, _, body) = send(
            &app,
            authed("/api/console/apps/groceries/collaborators", &owner),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let list: serde_json::Value = body.parse().unwrap();
        assert_eq!(list["role"], "owner");
        assert_eq!(list["owner_plan"], "pro");
        assert!(list["collaborators"].as_array().unwrap().is_empty());

        let (status, _, body) = send(
            &app,
            post_json(
                "/api/console/apps/groceries/collaborators",
                &owner,
                serde_json::json!({"email": "bruno@example.com"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let added: serde_json::Value = body.parse().unwrap();
        assert_eq!(added["collaborator"]["email"], "bruno@example.com");
        assert_eq!(added["collaborator"]["status"], "pending");

        // The mutation is audited as the MCP tool with client "Console".
        let rows = crate::mcp::actions::list(&pool, "app-groceries", None, 10)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].tool, "set_collaborators");
        assert_eq!(rows[0].client_label, "Console");

        let (status, _, body) = send(
            &app,
            post_json(
                "/api/console/apps/groceries/collaborators/remove",
                &owner,
                serde_json::json!({"email": "bruno@example.com"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let removed: serde_json::Value = body.parse().unwrap();
        assert_eq!(removed["removed"], true);
        let (status, _, body) = send(
            &app,
            authed("/api/console/apps/groceries/collaborators", &owner),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let list: serde_json::Value = body.parse().unwrap();
        assert!(list["collaborators"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn console_collaborators_are_scoped_like_the_tools() {
        let (app, pool, _, _) = test_app().await;
        let now = crate::auth::now_ms();
        seed_pro_app(&pool, "ana@example.com", "groceries", now).await;
        seed_account(&pool, "bruno@example.com").await;
        seed_account(&pool, "stranger@example.com").await;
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

        // The app shows in the collaborator's rail and detail as Shared.
        let (status, _, body) = send(&app, authed("/api/console/apps", &bruno)).await;
        assert_eq!(status, StatusCode::OK);
        let list: serde_json::Value = body.parse().unwrap();
        let apps = list["apps"].as_array().unwrap();
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0]["slug"], "groceries");
        assert_eq!(apps[0]["role"], "collaborator");
        let (status, _, body) = send(&app, authed("/api/console/apps/groceries", &bruno)).await;
        assert_eq!(status, StatusCode::OK);
        let detail: serde_json::Value = body.parse().unwrap();
        assert_eq!(detail["role"], "collaborator");

        // Collaborator reads (list, secrets) but never invites.
        let (status, _, _) = send(
            &app,
            authed("/api/console/apps/groceries/collaborators", &bruno),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _, _) =
            send(&app, authed("/api/console/apps/groceries/secrets", &bruno)).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _, body) = send(
            &app,
            post_json(
                "/api/console/apps/groceries/collaborators",
                &bruno,
                serde_json::json!({"email": "x@example.com"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let refused: serde_json::Value = body.parse().unwrap();
        assert_eq!(refused["error"], "forbidden");
        assert!(refused["user_message"].as_str().unwrap().contains("owner"));

        // No role reads exactly like a missing app.
        let (status, _, _) = send(&app, authed("/api/console/apps/groceries", &stranger)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _, _) = send(
            &app,
            post_json(
                "/api/console/apps/groceries/collaborators",
                &stranger,
                serde_json::json!({"email": "x@example.com"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn console_collaborator_invite_free_refuses_as_pro_only() {
        let (app, pool, _, _) = test_app().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        let owner = login(&pool, "ana@example.com").await;
        let (status, _, body) = send(
            &app,
            post_json(
                "/api/console/apps/groceries/collaborators",
                &owner,
                serde_json::json!({"email": "bruno@example.com"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        let refused: serde_json::Value = body.parse().unwrap();
        assert_eq!(refused["error"], "quota_exceeded");
        assert!(
            refused["user_message"]
                .as_str()
                .unwrap()
                .contains("Pro feature"),
            "{refused}"
        );
        assert!(refused["upgrade_url"].as_str().is_some());
    }

    #[tokio::test]
    async fn console_mutations_scope_collaborators_like_the_tools() {
        let (app, pool, _, _) = test_app().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        seed_account(&pool, "bruno@example.com").await;
        seed_account(&pool, "stranger@example.com").await;
        sqlx::query("UPDATE user SET plan = 'pro' WHERE email = 'ana@example.com'")
            .execute(&pool)
            .await
            .unwrap();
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

        // Rollback admits collaborators like the MCP tool: the scope gate
        // passes and the unknown sha refuses as `invalid_argument`.
        let (status, _, body) = send(
            &app,
            post_json(
                "/api/console/apps/groceries/rollback",
                &bruno,
                serde_json::json!({"sha": "0123456789abcdef0123456789abcdef01234567"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body.parse::<serde_json::Value>().unwrap()["error"],
            "invalid_argument"
        );

        // Visibility, rename, secret writes and delete stay owner-only: a
        // collaborator reads 403 with the MCP code and a user message.
        for (path, body) in [
            (
                "/api/console/apps/groceries/visibility",
                serde_json::json!({"visibility": "unlisted"}),
            ),
            (
                "/api/console/apps/groceries/rename",
                serde_json::json!({"slug": "brand-new"}),
            ),
            (
                "/api/console/apps/groceries/delete",
                serde_json::json!({"confirm": "groceries"}),
            ),
        ] {
            let (status, _, body) = send(&app, post_json(path, &bruno, body)).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
            let refused: serde_json::Value = body.parse().unwrap();
            assert_eq!(refused["error"], "forbidden", "{path}");
            assert!(
                refused["user_message"].as_str().unwrap().contains("owner"),
                "{path}: {refused}"
            );
        }
        let (status, _, body) = send(
            &app,
            put_json(
                "/api/console/apps/groceries/secrets/API_KEY",
                &bruno,
                serde_json::json!({"value": "x"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let refused: serde_json::Value = body.parse().unwrap();
        assert_eq!(refused["error"], "forbidden");
        assert!(
            refused["user_message"].as_str().unwrap().contains("owner"),
            "{refused}"
        );

        // A stranger's slug reads 404 exactly like a missing one.
        let (status, _, _) = send(
            &app,
            post_json(
                "/api/console/apps/groceries/visibility",
                &stranger,
                serde_json::json!({"visibility": "unlisted"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _, _) = send(
            &app,
            post_json(
                "/api/console/apps/groceries/rollback",
                &stranger,
                serde_json::json!({"sha": "0123456789abcdef0123456789abcdef01234567"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn console_collaborator_may_triage_and_read_observe() {
        let (app, pool, stub) = test_app_with_stub().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        sqlx::query("UPDATE user SET plan = 'pro' WHERE email = 'ana@example.com'")
            .execute(&pool)
            .await
            .unwrap();
        seed_account(&pool, "bruno@example.com").await;
        seed_account(&pool, "stranger@example.com").await;
        sqlx::query(
            "INSERT INTO app_collaborator (app_id, email, userId, added_at) \
             VALUES ('app-groceries', 'bruno@example.com', 'acct-bruno@example.com', ?1)",
        )
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
        // Issues are scripted (grouping is the server's, covered live):
        // the list, the detail, and the two triage calls each consume
        // one script.
        stub.script(
            "GET",
            "errors",
            200,
            serde_json::json!({
                "issues": [
                    {"fingerprint": "fp1", "message": "Error: kaboom",
                     "culprit": "at handler (x:1:2)", "source": "server", "count": 1,
                     "firstSeenUs": (now - 1_000) * 1000, "lastSeenUs": now * 1000,
                     "status": "open", "regressed": false, "statusAtUs": null},
                ],
                "counts": {"open": 1, "resolved": 0, "ignored": 0},
                "s5xxLastHour": 0,
            }),
        )
        .await;
        stub.script(
            "GET",
            "error-detail",
            200,
            serde_json::json!({
                "issue": {
                    "fingerprint": "fp1", "message": "Error: kaboom",
                    "culprit": "at handler (x:1:2)", "source": "server", "count": 1,
                    "firstSeenUs": (now - 1_000) * 1000, "lastSeenUs": now * 1000,
                    "status": "open", "regressed": false, "statusAtUs": null,
                    "hourly": [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1],
                },
                "events": [],
                "hourlyStartMs": now - 23 * 3_600_000,
            }),
        )
        .await;
        stub.script("PATCH", "errors", 200, serde_json::json!({"updated": 1}))
            .await;
        stub.script("PATCH", "errors", 200, serde_json::json!({"updated": 1}))
            .await;
        let bruno = login(&pool, "bruno@example.com").await;
        let stranger = login(&pool, "stranger@example.com").await;

        // Observe reads admit collaborators: the error list and one issue.
        let (status, _, _) = send(&app, authed("/api/console/apps/groceries/errors", &bruno)).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _, _) = send(
            &app,
            authed("/api/console/apps/groceries/errors/fp1", &bruno),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        // Triage admits collaborators, like the MCP tools: resolve one
        // issue, then ignore the selection through bulk.
        let (status, _, body) = send(
            &app,
            post_json(
                "/api/console/apps/groceries/errors/fp1/resolve",
                &bruno,
                serde_json::json!({}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let triaged: serde_json::Value = body.parse().unwrap();
        assert_eq!(triaged["status"], "resolved");
        let (status, _, body) = send(
            &app,
            post_json(
                "/api/console/apps/groceries/errors/bulk",
                &bruno,
                serde_json::json!({"fingerprints": ["fp1"], "action": "ignore"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let bulk: serde_json::Value = body.parse().unwrap();
        assert_eq!(bulk["updated"], 1);

        // A stranger's slug reads 404 exactly like a missing one, for
        // reads and triage alike.
        let (status, _, _) = send(
            &app,
            authed("/api/console/apps/groceries/errors/fp1", &stranger),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _, _) = send(
            &app,
            post_json(
                "/api/console/apps/groceries/errors/fp1/resolve",
                &stranger,
                serde_json::json!({}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    /// The apps list and the app overview carry the inactivity deadline
    /// (spec §7.8) on Free accounts. Guard touches move the clock, so the
    /// test reads the stamps back and pins the deadline to them.
    #[tokio::test]
    async fn console_shows_deletes_at_on_the_apps_list_and_overview() {
        let (app, pool, _, _) = test_app().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        let session = login(&pool, "ana@example.com").await;
        async fn deadline(pool: &SqlitePool, slug: &str) -> i64 {
            let (app_last, owner_last): (i64, i64) = sqlx::query_as(
                "SELECT a.last_activity_at, u.lastActiveAt FROM app a \
                 JOIN user u ON u.id = a.owner_id WHERE a.slug = ?1",
            )
            .bind(slug)
            .fetch_one(pool)
            .await
            .unwrap();
            app_last.max(owner_last) + 90 * 86_400_000
        }
        let (status, _, body) = send(&app, authed("/api/console/apps", &session)).await;
        assert_eq!(status, StatusCode::OK);
        let body: serde_json::Value = body.parse().unwrap();
        assert_eq!(body["apps"].as_array().unwrap().len(), 1);
        assert_eq!(body["apps"][0]["status"], "running");
        assert_eq!(
            body["apps"][0]["deletes_at"],
            deadline(&pool, "groceries").await
        );
        let (status, _, body) = send(&app, authed("/api/console/apps/groceries", &session)).await;
        assert_eq!(status, StatusCode::OK);
        let body: serde_json::Value = body.parse().unwrap();
        assert_eq!(body["deletes_at"], deadline(&pool, "groceries").await);
    }

    // --- Admin-override hardening (spec §15.3 review fixes) ---
    //
    // No migration: the durable admin audit reuses `account_action`
    // (migration 0005), which carries no app foreign key, so its rows
    // survive an app delete. Per-app admin reads and mutations stay in
    // that app's `agent_action` log with the `admin <email>:` prefix.

    #[tokio::test]
    async fn admin_delete_leaves_owner_visible_audit() {
        let (app, pool, _, _) = test_app().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        seed_account(&pool, "owner@example.com").await;
        let admin = login(&pool, "owner@example.com").await;
        let ana = login(&pool, "ana@example.com").await;

        let (status, _, _) = send(
            &app,
            post_json(
                "/api/console/apps/groceries/delete",
                &admin,
                serde_json::json!({"confirm": "groceries"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        // The app row — and any `agent_action` row — is gone ...
        let gone: Option<(String,)> = sqlx::query_as("SELECT id FROM app WHERE slug = 'groceries'")
            .fetch_optional(&pool)
            .await
            .unwrap();
        assert!(gone.is_none(), "the app itself is deleted");

        // ... but the durable copy survives, keyed to the owner's account,
        // naming the slug, the app id, the owner, and the admin.
        let rows: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT user_id, tool, summary FROM account_action WHERE tool = 'admin_delete_app'",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(rows.len(), 1, "exactly one durable delete row");
        assert_eq!(rows[0].0, "acct-ana@example.com", "keyed to the owner");
        assert!(
            rows[0].2.contains("owner@example.com") && rows[0].2.contains("groceries"),
            "summary names the admin and the slug, got: {}",
            rows[0].2
        );

        // The owner reads it in the Console account area ...
        let (status, _, body) = send(&app, authed("/api/console/account/actions", &ana)).await;
        assert_eq!(status, StatusCode::OK);
        let actions = body.parse::<serde_json::Value>().unwrap()["actions"]
            .as_array()
            .unwrap()
            .clone();
        assert!(
            actions.iter().any(|a| a["tool"] == "admin_delete_app"),
            "owner sees the admin delete, got: {actions:?}"
        );

        // ... and admins in the admin audit view.
        let (status, _, body) = send(&app, authed("/api/console/admin/audit", &admin)).await;
        assert_eq!(status, StatusCode::OK);
        let actions = body.parse::<serde_json::Value>().unwrap()["actions"]
            .as_array()
            .unwrap()
            .clone();
        assert!(
            actions.iter().any(|a| a["tool"] == "admin_delete_app"),
            "admin sees the delete in the audit view, got: {actions:?}"
        );
    }

    #[tokio::test]
    async fn owner_delete_leaves_account_audit() {
        let (app, pool, _, _) = test_app().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        let ana = login(&pool, "ana@example.com").await;

        let (status, _, _) = send(
            &app,
            post_json(
                "/api/console/apps/groceries/delete",
                &ana,
                serde_json::json!({"confirm": "groceries"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT user_id, tool FROM account_action WHERE tool = 'delete_app'")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, "acct-ana@example.com");
    }

    #[tokio::test]
    async fn admin_delete_fails_closed_when_audit_lost() {
        let (app, pool, _, _) = test_app().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        sqlx::query(
            "INSERT INTO app (id, slug, owner_id, uid, port, internal_port, last_activity_at, created_at) \
             VALUES ('app-shop', 'shop', 'acct-ana@example.com', 300002, 18002, 18003, ?1, ?1)",
        )
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
        seed_account(&pool, "owner@example.com").await;
        let admin = login(&pool, "owner@example.com").await;
        let ana = login(&pool, "ana@example.com").await;
        sqlx::query("DROP TABLE account_action")
            .execute(&pool)
            .await
            .unwrap();

        // Admin path: 500 and the app is kept.
        let (status, _, _) = send(
            &app,
            post_json(
                "/api/console/apps/groceries/delete",
                &admin,
                serde_json::json!({"confirm": "groceries"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        let kept: Option<(String,)> = sqlx::query_as("SELECT id FROM app WHERE slug = 'groceries'")
            .fetch_optional(&pool)
            .await
            .unwrap();
        assert!(kept.is_some(), "failed admin audit keeps the app");

        // Owner path: best-effort, the delete still goes through.
        let (status, _, _) = send(
            &app,
            post_json(
                "/api/console/apps/shop/delete",
                &ana,
                serde_json::json!({"confirm": "shop"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn admin_cannot_grant_collaborator_access() {
        let (app, pool, _, _) = test_app().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        sqlx::query("UPDATE user SET plan = 'pro' WHERE email = 'ana@example.com'")
            .execute(&pool)
            .await
            .unwrap();
        seed_account(&pool, "owner@example.com").await;
        let admin = login(&pool, "owner@example.com").await;
        let ana = login(&pool, "ana@example.com").await;

        // The admin cannot invite themselves (or anyone) ...
        let (status, _, body) = send(
            &app,
            post_json(
                "/api/console/apps/groceries/collaborators",
                &admin,
                serde_json::json!({"email": "owner@example.com"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(
            body.parse::<serde_json::Value>().unwrap()["error"],
            "forbidden"
        );
        let count: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM app_collaborator WHERE app_id = 'app-groceries'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(count.0, 0, "no collaborator row is created");
        // ... and the refusal is audited with the admin prefix.
        let refused: Vec<(String,)> = sqlx::query_as(
            "SELECT summary FROM agent_action WHERE tool = 'set_collaborators' AND outcome = 'error'",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(refused.len(), 1);
        assert!(
            refused[0].0.starts_with("admin owner@example.com:"),
            "admin prefix, got: {}",
            refused[0].0
        );

        // The true owner can still invite ...
        let (status, _, _) = send(
            &app,
            post_json(
                "/api/console/apps/groceries/collaborators",
                &ana,
                serde_json::json!({"email": "bruno@example.com"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        // ... and the admin cannot remove that grant either.
        let (status, _, _) = send(
            &app,
            post_json(
                "/api/console/apps/groceries/collaborators/remove",
                &admin,
                serde_json::json!({"email": "bruno@example.com"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let count: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM app_collaborator WHERE app_id = 'app-groceries' AND email = 'bruno@example.com'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(count.0, 1, "the owner's grant survives");
    }

    #[tokio::test]
    async fn admin_mutation_fails_closed_when_audit_lost() {
        let (app, pool, _, _) = test_app().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        // Native fixture: the rename is the mutation vehicle for the
        // audit invariant (hosted apps refuse renames outright).
        sqlx::query("UPDATE app SET platform = 'native' WHERE id = 'app-groceries'")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE user SET plan = 'pro' WHERE email = 'ana@example.com'")
            .execute(&pool)
            .await
            .unwrap();
        seed_account(&pool, "owner@example.com").await;
        let admin = login(&pool, "owner@example.com").await;
        let ana = login(&pool, "ana@example.com").await;
        sqlx::query("DROP TABLE agent_action")
            .execute(&pool)
            .await
            .unwrap();

        // Admin path: the mutation is not reported as success.
        let (status, _, _) = send(
            &app,
            post_json(
                "/api/console/apps/groceries/rename",
                &admin,
                serde_json::json!({"slug": "shop2"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);

        // Owner path: best-effort, the rename still answers success. (The
        // admin rename above applied server-side before its audit failed —
        // the 500 is the loud signal, never silent success — so the owner
        // continues from the renamed slug.)
        let (status, _, body) = send(
            &app,
            post_json(
                "/api/console/apps/shop2/rename",
                &ana,
                serde_json::json!({"slug": "shop3"}),
            ),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "owner rename survives audit loss: {body}"
        );
    }

    async fn open_stream(app: &Router, path: &str, cookie: &str) -> axum::body::Body {
        let res = app
            .clone()
            .oneshot(peer(authed(path, cookie)))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        res.into_body()
    }

    async fn first_frame(body: &mut axum::body::Body) {
        use http_body_util::BodyExt as _;
        let frame = tokio::time::timeout(std::time::Duration::from_secs(10), body.frame())
            .await
            .expect("first tick")
            .expect("frame ok")
            .expect("first frame");
        let chunk = String::from_utf8(frame.into_data().unwrap().to_vec()).unwrap();
        assert!(chunk.starts_with("data: "), "SSE data frame, got: {chunk}");
    }

    async fn expect_stream_end(body: &mut axum::body::Body, why: &str) {
        use http_body_util::BodyExt as _;
        let end = tokio::time::timeout(std::time::Duration::from_secs(10), body.frame())
            .await
            .expect("stream ends promptly");
        assert!(end.is_none(), "{why}");
    }

    #[tokio::test]
    async fn admin_stream_ends_when_step_up_lapses() {
        let (app, pool, _, _) = test_app().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        seed_account(&pool, "owner@example.com").await;
        seed_log(&pool, 0, now / 1000, "stdout", "serving").await;
        let admin = login(&pool, "owner@example.com").await;
        let mut body = open_stream(&app, "/api/console/apps/groceries/logs/stream", &admin).await;
        first_frame(&mut body).await;
        // The 15-minute step-up lapses mid-stream; a new line arrives after.
        let stale = now - crate::auth::ADMIN_STEP_UP_MS - 60_000;
        sqlx::query("UPDATE session SET createdAt = ?1")
            .bind(stale)
            .execute(&pool)
            .await
            .unwrap();
        seed_log(&pool, 1, now / 1000, "stdout", "after the lapse").await;
        // The stream ends instead of leaking the new line.
        expect_stream_end(&mut body, "stale admin stream must end").await;
    }

    #[tokio::test]
    async fn admin_stream_ends_when_app_deleted() {
        let (app, pool, _, _) = test_app().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        seed_account(&pool, "owner@example.com").await;
        seed_log(&pool, 0, now / 1000, "stdout", "serving").await;
        let admin = login(&pool, "owner@example.com").await;
        let mut body = open_stream(&app, "/api/console/apps/groceries/logs/stream", &admin).await;
        first_frame(&mut body).await;
        sqlx::query("DELETE FROM app WHERE slug = 'groceries'")
            .execute(&pool)
            .await
            .unwrap();
        seed_log(&pool, 1, now / 1000, "stdout", "after the delete").await;
        expect_stream_end(&mut body, "deleted-app admin stream must end").await;
    }

    #[tokio::test]
    async fn admin_stream_ends_when_deadmined() {
        let (app, pool, _, _) = test_app().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        seed_account(&pool, "owner@example.com").await;
        seed_log(&pool, 0, now / 1000, "stdout", "serving").await;
        let admin = login(&pool, "owner@example.com").await;
        let mut body = open_stream(&app, "/api/console/apps/groceries/logs/stream", &admin).await;
        first_frame(&mut body).await;
        // The address no longer matches OUTER_ADMIN_EMAILS mid-stream ...
        sqlx::query(
            "UPDATE user SET email = 'exowner@example.com' WHERE email = 'owner@example.com'",
        )
        .execute(&pool)
        .await
        .unwrap();
        seed_log(&pool, 1, now / 1000, "stdout", "after the removal").await;
        // ... so the tick's admin-flag recheck ends the stream.
        expect_stream_end(&mut body, "de-admined stream must end").await;
    }

    #[tokio::test]
    async fn stream_ends_when_caller_banned() {
        let (app, pool, _, _) = test_app().await;
        let now = crate::auth::now_ms();
        seed_app(&pool, "ana@example.com", "groceries", now).await;
        seed_log(&pool, 0, now / 1000, "stdout", "serving").await;
        let ana = login(&pool, "ana@example.com").await;
        let mut body = open_stream(&app, "/api/console/apps/groceries/logs/stream", &ana).await;
        first_frame(&mut body).await;
        sqlx::query("UPDATE user SET banned = 1 WHERE email = 'ana@example.com'")
            .execute(&pool)
            .await
            .unwrap();
        seed_log(&pool, 1, now / 1000, "stdout", "after the ban").await;
        expect_stream_end(&mut body, "banned caller stream must end").await;
    }

    fn password_post(email: &str, password: &str) -> String {
        form(&[
            ("step", "password"),
            ("email", email),
            ("password", password),
        ])
    }

    #[tokio::test]
    async fn password_sign_in_sets_the_session_and_owes_terms() {
        let (app, pool, _, _) = test_app().await;
        let (status, headers, body) = send(
            &app,
            post_form(
                "/console/sign-in",
                &password_post(REVIEW_EMAIL, REVIEW_PASSWORD),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.contains("Terms"), "first sign-in owes terms: {body}");
        let cookie = session_cookie(&headers);
        let (status, headers, _) = send(
            &app,
            post_form(
                "/console/sign-in",
                &form(&[("step", "terms"), ("accept", "yes")]),
                Some(&cookie),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(headers["location"], "/console");
        let (status, _, body) = send(&app, authed("/api/console/me", &cookie)).await;
        assert_eq!(status, StatusCode::OK);
        let me: serde_json::Value = body.parse().unwrap();
        assert_eq!(me["email"], REVIEW_EMAIL);
        assert_eq!(me["plan"], "free");
        let (email,): (String,) = sqlx::query_as("SELECT email FROM user WHERE email = ?")
            .bind(REVIEW_EMAIL)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(email, REVIEW_EMAIL);
    }

    #[tokio::test]
    async fn password_sign_in_redirects_when_terms_are_current() {
        let (app, pool, config, _) = test_app().await;
        let (account_id, _) =
            crate::auth::reviewer_sign_in(&pool, &config, REVIEW_EMAIL, REVIEW_PASSWORD, None)
                .await
                .unwrap();
        crate::auth::record_terms_acceptance(&pool, &config, &account_id)
            .await
            .unwrap();
        let (status, headers, _) = send(
            &app,
            post_form(
                "/console/sign-in",
                &password_post(REVIEW_EMAIL, REVIEW_PASSWORD),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(headers["location"], "/console");
        session_cookie(&headers);
    }

    #[tokio::test]
    async fn password_sign_in_honors_a_local_next_and_refuses_forged_targets() {
        let (app, pool, config, _) = test_app().await;
        let (account_id, _) =
            crate::auth::reviewer_sign_in(&pool, &config, REVIEW_EMAIL, REVIEW_PASSWORD, None)
                .await
                .unwrap();
        crate::auth::record_terms_acceptance(&pool, &config, &account_id)
            .await
            .unwrap();

        // The form carries the validated target through to the POST.
        let (status, _, body) = send(
            &app,
            Request::get("/console/sign-in?next=/keys")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body.contains(r#"name="next" value="/keys""#),
            "the password form carries next: {body}"
        );

        let (status, headers, _) = send(
            &app,
            post_form(
                "/console/sign-in",
                &form(&[
                    ("step", "password"),
                    ("email", REVIEW_EMAIL),
                    ("password", REVIEW_PASSWORD),
                    ("next", "/keys"),
                ]),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(headers["location"], "/keys");

        // A forged target falls back to the console.
        for evil in ["//evil.com", "https://evil.com"] {
            let (status, headers, _) = send(
                &app,
                post_form(
                    "/console/sign-in",
                    &form(&[
                        ("step", "password"),
                        ("email", REVIEW_EMAIL),
                        ("password", REVIEW_PASSWORD),
                        ("next", evil),
                    ]),
                    None,
                ),
            )
            .await;
            assert_eq!(status, StatusCode::SEE_OTHER, "{evil}");
            assert_eq!(headers["location"], "/console", "{evil}");
        }
    }

    #[tokio::test]
    async fn password_sign_in_keeps_next_through_the_terms_step() {
        let (app, _, _, _) = test_app().await;
        let (status, headers, body) = send(
            &app,
            post_form(
                "/console/sign-in",
                &form(&[
                    ("step", "password"),
                    ("email", REVIEW_EMAIL),
                    ("password", REVIEW_PASSWORD),
                    ("next", "/keys"),
                ]),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "terms step renders: {body}");
        assert!(
            body.contains(r#"name="next" value="/keys""#),
            "the terms form carries next: {body}"
        );
        let cookie = session_cookie(&headers);
        let (status, headers, _) = send(
            &app,
            post_form(
                "/console/sign-in",
                &form(&[("step", "terms"), ("accept", "yes"), ("next", "/keys")]),
                Some(&cookie),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(headers["location"], "/keys");
    }

    #[tokio::test]
    async fn password_sign_in_wrong_password_rerenders_the_generic_message() {
        let (app, _, _, _) = test_app().await;
        let (status, _, body) = send(
            &app,
            post_form(
                "/console/sign-in",
                &password_post(REVIEW_EMAIL, "not-the-password"),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body.contains("Wrong email or password."), "{body}");
        assert!(
            body.contains("Review account? Sign in with a password"),
            "the password form is re-rendered: {body}"
        );
    }

    #[tokio::test]
    async fn password_step_refuses_a_cross_site_post() {
        let (app, pool, _, _) = test_app().await;
        let req = Request::post("/console/sign-in")
            .header("content-type", "application/x-www-form-urlencoded")
            .header("sec-fetch-site", "cross-site")
            .body(Body::from(password_post(REVIEW_EMAIL, REVIEW_PASSWORD)))
            .unwrap();
        let (status, headers, _) = send(&app, req).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(
            headers.get_all("set-cookie").iter().next().is_none(),
            "a refused cross-site request mints no session"
        );
        let accounts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM user WHERE email = ?")
            .bind(REVIEW_EMAIL)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(accounts, 0, "no account is created");
    }
}
