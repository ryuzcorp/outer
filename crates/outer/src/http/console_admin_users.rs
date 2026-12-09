//! Console admin users (spec §15.3): the directory of every account, plus
//! account-level writes (unban, delete) for admins.
//!
//! `GET /api/console/admin/users` is the Users counterpart to the All Apps
//! directory in [`super::console_admin_apps`]: email, created, last
//! sign-in/activity, plan + plan status, apps count and banned state, with
//! search (`q` over email), filters (`plan`, `status`, `created`) and sort
//! (`created|active`, `asc|desc`) with keyset pagination (`limit`,
//! `before`). Server-side and admin-only: non-admins get the same 404 as an
//! unknown slug, so the endpoint does not reveal that it exists. The read
//! writes one throttled `account_action` row per admin (`admin_list_users`,
//! at most one per minute), mirroring the apps directory.
//!
//! `POST /api/console/admin/users/unban` clears the ban flag through the
//! SAME [`crate::moderation::admin::unban_account`] domain function any
//! future MCP tool would call (no second implementation). Owned apps stay
//! parked as `stopped` until the admin restores each one through the
//! existing per-app path. Banning stays on
//! `POST /api/console/admin/accounts/ban` ([`super::console_admin`]).
//!
//! `POST /api/console/admin/users/delete` removes the account through the
//! SAME [`crate::accounts::delete_account`] domain path self-deletion uses
//! (owned apps deleted like the `delete_app` tool deletes them, collaborator
//! copies invalidated via the notify token bump, usage/session rows dropped).
//! Like every admin write on accounts, both mutations require a fresh admin
//! session (401 `reverify` past [`crate::auth::ADMIN_STEP_UP_MS`]) and audit
//! fail-closed under the admin's own account.

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;

use super::console::{
    action_cursor, admin_guard_fresh, check_write_rate_limit, guard, nostore_json, not_found,
    ok_json, parse_action_cursor,
};
use super::console_actions::tool_response;
use super::AppState;
use crate::auth::AccountRow;
use crate::mcp::error::ToolError;
use crate::moderation::admin;

/// The admin users routes, merged by [`super::console::router`].
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/console/admin/users", get(api_list))
        .route("/api/console/admin/users/unban", post(api_unban))
        .route("/api/console/admin/users/delete", post(api_delete))
}

/// Cap on list calls per admin per minute: the directory is enumerable, so
/// it stays cheap to read but expensive to scrape.
const LIST_LIMIT: u32 = 60;
const LIST_WINDOW_MS: i64 = 60_000;
/// `GET /api/console/admin/users`: every account, newest first by default.
/// `q` matches email (substring, at most 128 chars); `plan` is `free|pro`;
/// `status` is `active|banned`; `created` is `7d|30d` (new in the last
/// 7/30 days); `sort` is `created|active` (account creation or last
/// activity); `order` is `asc|desc` (default `desc`); `limit` defaults to
/// 50 and clamps to 1–100; `before` is the opaque `<key>:<id>` cursor of
/// the last row on the previous page, where `<key>` is the sort column.
#[derive(Debug, Deserialize)]
struct ListQuery {
    q: Option<String>,
    plan: Option<String>,
    status: Option<String>,
    created: Option<String>,
    sort: Option<String>,
    order: Option<String>,
    limit: Option<u64>,
    before: Option<String>,
}

async fn api_list(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ListQuery>,
) -> Response {
    let mcp = &state.mcp;
    let account: AccountRow = match guard(&mcp.auth, &headers).await {
        Ok(account) => account,
        Err(res) => return *res,
    };
    // 404, not 403: the directory must not reveal that it exists.
    if !crate::auth::is_admin(&mcp.auth.config, &account.email) {
        return not_found();
    }
    if let Err(res) = check_list_rate_limit(&mcp.pool, &account.email).await {
        return *res;
    }
    let q = query.q.unwrap_or_default();
    if q.chars().count() > 128 {
        return nostore_json(
            StatusCode::BAD_REQUEST,
            "bad_query",
            "q is at most 128 characters",
        );
    }
    if let Some(plan) = query.plan.as_deref() {
        if !matches!(plan, "free" | "pro") {
            return nostore_json(
                StatusCode::BAD_REQUEST,
                "bad_plan",
                "plan must be one of free, pro",
            );
        }
    }
    if let Some(status) = query.status.as_deref() {
        if !matches!(status, "active" | "banned") {
            return nostore_json(
                StatusCode::BAD_REQUEST,
                "bad_status",
                "status must be one of active, banned",
            );
        }
    }
    let created_days: Option<i64> = match query.created.as_deref() {
        None | Some("") => None,
        Some("7d") => Some(7),
        Some("30d") => Some(30),
        Some(_) => {
            return nostore_json(
                StatusCode::BAD_REQUEST,
                "bad_created",
                "created must be one of 7d, 30d",
            );
        }
    };
    let sort_desc = match query.order.as_deref() {
        None | Some("") | Some("desc") => true,
        Some("asc") => false,
        Some(_) => {
            return nostore_json(
                StatusCode::BAD_REQUEST,
                "bad_order",
                "order must be one of asc, desc",
            );
        }
    };
    let sort_active = match query.sort.as_deref() {
        None | Some("") | Some("created") => false,
        Some("active") => true,
        Some(_) => {
            return nostore_json(
                StatusCode::BAD_REQUEST,
                "bad_sort",
                "sort must be one of created, active",
            );
        }
    };
    let limit = query.limit.unwrap_or(50).clamp(1, 100);
    let before = match query.before.as_deref() {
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
    let rows = match list_users(
        &mcp.pool,
        &q,
        query.plan.as_deref(),
        query.status.as_deref(),
        created_days,
        sort_active,
        sort_desc,
        before,
        limit,
    )
    .await
    {
        Ok(rows) => rows,
        Err(_) => {
            return nostore_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                "unavailable",
                "could not load the users right now",
            );
        }
    };
    // One extra row tells a full page from the last one.
    let (page, next) = match rows.len() as u64 > limit {
        true => (&rows[..limit as usize], {
            let last = &rows[limit as usize - 1];
            Some(action_cursor(last.sort_key, &last.id))
        }),
        false => (&rows[..], None),
    };
    audit_list(
        &mcp.pool,
        &account,
        &q,
        query.plan.as_deref(),
        query.status.as_deref(),
    )
    .await;
    let source_counts = source_counts(&mcp.pool).await;
    ok_json(json!({
        "users": page.iter().map(|row| {
            json!({
                "email": row.email,
                "created_at": row.created_at,
                "last_active_at": row.last_active_at,
                "last_sign_in_at": row.last_sign_in_at,
                "plan": row.plan,
                "plan_status": row.plan_status,
                "has_customer": row.has_customer,
                "has_subscription": row.has_subscription,
                "apps_count": row.apps_count,
                "banned": row.banned,
                "signup_source": row.signup_source,
                "signup_via": row.signup_via,
            })
        }).collect::<Vec<_>>(),
        "next": next,
        "source_counts": source_counts,
    }))
}

/// Accounts per signup source: `COALESCE(signupSource, '(direct)')` grouped
/// and counted. Best-effort like the read audit: an empty map on error, the
/// directory still answers.
async fn source_counts(pool: &sqlx::SqlitePool) -> serde_json::Value {
    let rows: Vec<(Option<String>, i64)> =
        sqlx::query_as("SELECT signupSource, COUNT(*) FROM user GROUP BY signupSource")
            .fetch_all(pool)
            .await
            .unwrap_or_default();
    let mut map = serde_json::Map::new();
    for (source, count) in rows {
        map.insert(
            source.unwrap_or_else(|| "(direct)".to_string()),
            count.into(),
        );
    }
    serde_json::Value::Object(map)
}

/// One throttled `account_action` row per admin directory read (tool
/// `admin_list_users`, under the admin's own account): the list is the
/// bulk-enumeration surface, so every page is traceable. At most one row
/// per minute per admin — fast paging must not flood the log, and the
/// per-minute list rate limit bounds the read itself. Best-effort like any
/// read audit: a lost row warns, the directory still answers.
async fn audit_list(
    pool: &sqlx::SqlitePool,
    account: &AccountRow,
    q: &str,
    plan: Option<&str>,
    status: Option<&str>,
) {
    let now = crate::auth::now_ms();
    let recent: Option<(i64,)> = sqlx::query_as(
        "SELECT created_at FROM account_action \
         WHERE user_id = ?1 AND tool = 'admin_list_users' AND created_at > ?2 \
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(&account.id)
    .bind(now - LIST_WINDOW_MS)
    .fetch_optional(pool)
    .await
    .unwrap_or(None);
    if recent.is_some() {
        return;
    }
    crate::accounts::record_account_action(
        pool,
        &account.id,
        "admin_list_users",
        &format!(
            "admin_list_users q={q:?} plan={} status={}",
            plan.unwrap_or("-"),
            status.unwrap_or("-"),
        ),
        "ok",
        None,
        now,
    )
    .await;
}

/// One directory row: the account plus its owned-app count, latest web
/// session creation (last sign-in, if the account ever signed in), and its
/// first-touch signup source and OAuth-client name.
struct ListRow {
    id: String,
    email: String,
    created_at: i64,
    last_active_at: i64,
    last_sign_in_at: Option<i64>,
    plan: String,
    plan_status: Option<String>,
    has_customer: bool,
    has_subscription: bool,
    apps_count: i64,
    banned: bool,
    signup_source: Option<String>,
    signup_via: Option<String>,
    /// The sort column value, for the page cursor.
    sort_key: i64,
}

#[allow(clippy::too_many_arguments)]
async fn list_users(
    pool: &sqlx::SqlitePool,
    q: &str,
    plan: Option<&str>,
    status: Option<&str>,
    created_days: Option<i64>,
    sort_active: bool,
    sort_desc: bool,
    before: Option<(i64, String)>,
    limit: u64,
) -> anyhow::Result<Vec<ListRow>> {
    type Row = (
        String,
        String,
        i64,
        i64,
        Option<i64>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        i64,
        i64,
        Option<String>,
        Option<String>,
        i64,
    );
    // One static query shape: empty filters match everything. Only the sort
    // column and direction splice in, and both come from validated enums
    // above — never from raw caller text.
    let key_col = match sort_active {
        true => "u.lastActiveAt",
        false => "u.createdAt",
    };
    let (cmp, dir) = match sort_desc {
        true => ("<", "DESC"),
        false => (">", "ASC"),
    };
    let like = format!("%{}%", escape_like(q.trim()));
    let plan_filter = plan.unwrap_or("").to_string();
    let status_filter = status.unwrap_or("").to_string();
    let now = crate::auth::now_ms();
    let created_since = created_days.map_or(0, |days| now - days * 86_400_000);
    let (before_key, before_id) = before.unwrap_or(match sort_desc {
        true => (i64::MAX, "\u{10FFFF}".to_string()),
        false => (i64::MIN, String::new()),
    });
    let sql = format!(
        "SELECT u.id, u.email, u.createdAt, u.lastActiveAt, \
                (SELECT MAX(s.createdAt) FROM session s WHERE s.userId = u.id), \
                u.plan, u.planStatus, u.stripeCustomerId, u.stripeSubscriptionId, u.banned, \
                (SELECT COUNT(*) FROM app WHERE owner_id = u.id), \
                u.signupSource, u.signupVia, \
                {key_col} \
         FROM user u \
         WHERE u.email LIKE ?1 ESCAPE '\\' \
           AND (?2 = '' OR COALESCE(u.plan, 'free') = ?2) \
           AND (?3 = '' OR (?3 = 'banned' AND u.banned != 0) \
                         OR (?3 = 'active' AND u.banned = 0)) \
           AND (?4 = 0 OR u.createdAt >= ?4) \
           AND ({key_col}, u.id) {cmp} (?5, ?6) \
         ORDER BY {key_col} {dir}, u.id {dir} LIMIT ?7"
    );
    // Only `key_col`/`cmp`/`dir` splice in, and all three come from validated
    // enums above — never from caller text. `AssertSqlSafe` records that audit.
    let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(&like)
        .bind(&plan_filter)
        .bind(&status_filter)
        .bind(created_since)
        .bind(before_key)
        .bind(&before_id)
        .bind((limit + 1) as i64)
        .fetch_all(pool)
        .await?;
    Ok(rows
        .into_iter()
        .map(
            |(
                id,
                email,
                created_at,
                last_active_at,
                last_sign_in_at,
                plan,
                plan_status,
                stripe_customer,
                stripe_subscription,
                banned,
                apps_count,
                signup_source,
                signup_via,
                sort_key,
            )| {
                ListRow {
                    id,
                    email,
                    created_at,
                    last_active_at,
                    last_sign_in_at,
                    plan: plan.unwrap_or_else(|| "free".to_string()),
                    plan_status,
                    has_customer: stripe_customer.is_some(),
                    has_subscription: stripe_subscription.is_some(),
                    apps_count,
                    banned: banned != 0,
                    signup_source,
                    signup_via,
                    sort_key,
                }
            },
        )
        .collect())
}

/// Escape the `LIKE` wildcards in a caller-supplied substring.
fn escape_like(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
        if matches!(c, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

async fn check_list_rate_limit(
    pool: &sqlx::SqlitePool,
    admin_email: &str,
) -> Result<(), Box<Response>> {
    let now = crate::auth::now_ms();
    match crate::auth::limits::check_and_record(
        pool,
        &format!("admin-users-list:{admin_email}"),
        "console_admin_users_list",
        LIST_LIMIT,
        LIST_WINDOW_MS,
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

#[derive(Debug, Deserialize)]
struct UnbanBody {
    email: String,
    reason: String,
}

/// `POST /api/console/admin/users/unban {email, reason}`: the
/// `admin_unban_account` path — clear the ban flag so sign-in works again.
/// Owned apps stay parked as `stopped` until the admin restores each one.
/// Audited as `admin_unban_account` in `account_action` under the admin's
/// own account (fail-closed: a lost row answers 500).
async fn api_unban(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<UnbanBody>,
) -> Response {
    let mcp = &state.mcp;
    let account = match admin_guard_fresh(&mcp.auth, &headers).await {
        Ok(account) => account,
        Err(res) => return *res,
    };
    let started = crate::auth::now_ms();
    if let Err(res) = check_write_rate_limit(&mcp.pool, &account.email).await {
        return *res;
    }
    let target = crate::auth::normalize_email(&body.email);
    let reason = super::console::admin_reason(&body.reason);
    if crate::auth::is_admin(&mcp.auth.config, &target) {
        return tool_response(&ToolError::forbidden(
            "administrator accounts cannot be unbanned".to_string(),
        ));
    }
    let outcome = admin::unban_account(&mcp.pool, &target, &reason).await;
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(err) => {
            // A refused unban is already the closed outcome; its audit
            // stays best-effort but a lost row logs loudly.
            if let Err(audit_err) = crate::accounts::try_record_account_action(
                &mcp.pool,
                &account.id,
                "admin_unban_account",
                &format!("admin_unban_account {target}"),
                "error",
                Some(err.code),
                started,
            )
            .await
            {
                tracing::error!(user = %account.id, error = %format!("{audit_err:#}"), "admin unban refusal audit failed");
            }
            return tool_response(&err);
        }
    };
    // The audit row lands before answering; a lost row answers 500 instead
    // of reporting an unaudited unban.
    if let Err(err) = crate::accounts::try_record_account_action(
        &mcp.pool,
        &account.id,
        "admin_unban_account",
        &format!("admin_unban_account {}: {reason}", outcome.email,),
        "ok",
        None,
        started,
    )
    .await
    {
        tracing::error!(user = %account.id, error = %format!("{err:#}"), "admin unban audit failed");
        return nostore_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            "unavailable",
            "could not record the admin action right now",
        );
    }
    ok_json(json!({
        "unbanned": true,
        "email": outcome.email,
    }))
}

#[derive(Debug, Deserialize)]
struct DeleteBody {
    email: String,
    /// Typed confirmation: must equal the target email exactly, like
    /// self-deletion's `confirm`.
    confirm: String,
    reason: String,
}

/// `POST /api/console/admin/users/delete {email, confirm, reason}`: delete
/// the account through the SAME
/// [`crate::accounts::delete_account`] domain path self-deletion uses — a
/// live Stripe subscription is canceled first (fail-closed, immediate, no
/// automatic refund), owned apps go through the `delete_app` deletion,
/// collaborations on other apps' rows go NULL (with the notify token bump
/// invalidating copied tokens), sessions, usage and verification rows drop.
/// Refuses the caller's own account and any administrator account. Audited
/// as `admin_delete_account` under the admin's own account (fail-closed).
async fn api_delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<DeleteBody>,
) -> Response {
    let mcp = &state.mcp;
    let account = match admin_guard_fresh(&mcp.auth, &headers).await {
        Ok(account) => account,
        Err(res) => return *res,
    };
    let started = crate::auth::now_ms();
    if let Err(res) = check_write_rate_limit(&mcp.pool, &account.email).await {
        return *res;
    }
    let target = crate::auth::normalize_email(&body.email);
    let reason = super::console::admin_reason(&body.reason);
    if reason.is_empty() {
        return tool_response(&ToolError::invalid_argument(
            "a delete reason is required".to_string(),
        ));
    }
    // id, email. A live Stripe subscription needs no acknowledgment: the
    // shared delete path cancels it first and fails closed when Stripe is
    // unreachable.
    type TargetRow = (String, String);
    let row: Option<TargetRow> = sqlx::query_as("SELECT id, email FROM user WHERE email = ?1")
        .bind(&target)
        .fetch_optional(&mcp.pool)
        .await
        .unwrap_or(None);
    let Some((target_id, target_email)) = row else {
        return tool_response(&ToolError::not_found(format!("no account {target:?}")));
    };
    if target_id == account.id {
        return tool_response(&ToolError::forbidden(
            "you cannot delete your own administrator account".to_string(),
        ));
    }
    if crate::auth::is_admin(&mcp.auth.config, &target) {
        return tool_response(&ToolError::forbidden(
            "administrator accounts cannot be deleted".to_string(),
        ));
    }
    let confirm: String = body.confirm.chars().take(320).collect();
    if crate::auth::normalize_email(&confirm) != crate::auth::normalize_email(&target_email) {
        return tool_response(&ToolError::invalid_argument(
            "confirm must equal the account email exactly".to_string(),
        ));
    }
    let mcp_url = mcp.mcp_url();
    let deps = crate::accounts::DeleteAccountDeps {
        pool: &mcp.pool,
        store: &mcp.store,
        git: &mcp.git,
        sync: &mcp.sync,
        fleets: &mcp.fleets,
        deploys: &mcp.deploys,
        rollback_locks: &mcp.rollback_locks,
        delete_cfg: &mcp.delete_cfg,
        billing: &mcp.billing,
        sender: &mcp.auth.config.email,
        mcp_url: &mcp_url,
        noite: mcp.noite.as_ref(),
    };
    let out = match crate::accounts::delete_account(&deps, &target_id, &target_email).await {
        Ok(out) => out,
        Err(err) => {
            if let Err(audit_err) = crate::accounts::try_record_account_action(
                &mcp.pool,
                &account.id,
                "admin_delete_account",
                &format!("admin_delete_account {target_email}"),
                "error",
                Some(err.code),
                started,
            )
            .await
            {
                tracing::error!(user = %account.id, error = %format!("{audit_err:#}"), "admin delete refusal audit failed");
            }
            return tool_response(&err.into());
        }
    };
    // The durable `delete_account` row the shared path wrote is keyed to the
    // now-deleted user id; this admin row under the admin's own account is
    // where the admin audit view finds the act. Fail-closed like the ban.
    if let Err(err) = crate::accounts::try_record_account_action(
        &mcp.pool,
        &account.id,
        "admin_delete_account",
        &format!(
            "admin_delete_account {} ({} deleted, {} transferred app(s)): {reason}",
            out.email,
            out.deleted_apps.len(),
            out.transferred_apps.len()
        ),
        "ok",
        None,
        started,
    )
    .await
    {
        tracing::error!(user = %account.id, error = %format!("{err:#}"), "admin delete audit failed");
        return nostore_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            "unavailable",
            "could not record the admin action right now",
        );
    }
    // Owned apps (and their uids) are gone: reinstall at once (best-effort;
    // the sweep tick is the backstop), like self-deletion does.
    mcp.egress.refresh(&mcp.pool).await;
    ok_json(json!({
        "deleted": true,
        "email": out.email,
        "deleted_apps": out.deleted_apps,
       "transferred_apps": out.transferred_apps,
        "signed_out_sessions": out.signed_out_sessions,
    }))
}

#[cfg(test)]
mod tests {
    use super::super::console::WRITE_LIMIT;
    use super::*;
    use crate::auth::test_support::{test_config, test_pool};
    use crate::auth::{create_session, session_hash, AuthState};
    use crate::mcp::McpState;
    use crate::store::snapshot::StateSync;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use axum::Router;
    use serde_json::Value;
    use sqlx::SqlitePool;
    use tower::ServiceExt;

    async fn send(app: &Router, req: Request<Body>) -> (StatusCode, Value) {
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        (status, body)
    }

    fn same_origin(req: axum::http::request::Builder) -> axum::http::request::Builder {
        req.header("sec-fetch-site", "same-origin")
    }

    fn authed(path: &str, cookie: &str) -> Request<Body> {
        same_origin(Request::get(path))
            .header("cookie", cookie)
            .body(Body::empty())
            .unwrap()
    }

    fn post_json(path: &str, cookie: &str, body: Value) -> Request<Body> {
        same_origin(Request::post(path).header("content-type", "application/json"))
            .header("cookie", cookie)
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    /// Admin plus a spread of accounts: ana (free, old), pro (paid, new),
    /// banned (flagged), plus three filler accounts for paging. Sessions
    /// are fresh, so the admin passes step-up.
    async fn harness() -> (Router, SqlitePool, String, String) {
        let (config, _codes) = test_config();
        let pool = test_pool().await;
        let auth = AuthState {
            pool: pool.clone(),
            config: config.clone(),
        };
        let mcp = McpState::for_tests(pool.clone(), auth.clone());
        let missing = std::path::Path::new("/nonexistent-site");
        let app = super::super::router(super::super::AppState {
            pool: pool.clone(),
            sync: StateSync::new("test"),
            auth,
            mcp: mcp.clone(),
            site: crate::http::site::SiteDir::new(missing),
            legal: crate::http::legal::LegalDir::missing(),
        });
        let now = crate::auth::now_ms();
        for (id, email, plan, created, active) in [
            (
                "acct-owner@example.com",
                "owner@example.com",
                "free",
                now,
                now,
            ),
            (
                "acct-ana@example.com",
                "ana@example.com",
                "free",
                now - 40 * 86_400_000,
                now - 9_000_000,
            ),
            (
                "acct-pro@example.com",
                "pro@example.com",
                "pro",
                now - 3 * 86_400_000,
                now - 60_000,
            ),
            (
                "acct-banned@example.com",
                "banned@example.com",
                "free",
                now - 20 * 86_400_000,
                now - 20 * 86_400_000,
            ),
            (
                "acct-u1@example.com",
                "u1@example.com",
                "free",
                now - 2 * 86_400_000,
                now - 2_000_000,
            ),
            (
                "acct-u2@example.com",
                "u2@example.com",
                "free",
                now - 86_400_000,
                now - 1_000_000,
            ),
            (
                "acct-u3@example.com",
                "u3@example.com",
                "free",
                now - 10_000,
                now - 5_000,
            ),
        ] {
            sqlx::query(
                "INSERT INTO user (id, email, plan, lastActiveAt, createdAt, updatedAt) \
                 VALUES (?, ?, ?, ?, ?, ?)",
            )
            .bind(id)
            .bind(email)
            .bind(plan)
            .bind(active)
            .bind(created)
            .bind(created)
            .execute(&pool)
            .await
            .unwrap();
        }
        sqlx::query(
            "UPDATE user SET banned = 1, banReason = 'spam', planStatus = 'active', \
             stripeCustomerId = 'cus_pro', stripeSubscriptionId = 'sub_pro' \
             WHERE email = 'pro@example.com'",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE user SET banned = 1, banReason = 'spam' WHERE email = 'banned@example.com'",
        )
        .execute(&pool)
        .await
        .unwrap();
        // One owned app for ana (the ban parks it, the delete drops it)
        // and one for pro (the delete's collaborator-token assertion reads
        // its notify generation through ana's email-keyed collaboration).
        for (id, slug, owner, i) in [
            ("app-groceries", "groceries", "acct-ana@example.com", 0),
            ("app-shop", "shop", "acct-pro@example.com", 1),
        ] {
            let i = i as i64;
            sqlx::query(
                "INSERT INTO app (id, slug, owner_id, uid, port, internal_port, last_activity_at, created_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(id)
            .bind(slug)
            .bind(owner)
            .bind(300001 + i)
            .bind(18001 + (i * 2))
            .bind(18002 + (i * 2))
            .bind(now)
            .bind(now)
            .execute(&pool)
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO app_collaborator (app_id, email, userId, added_at) \
             VALUES ('app-shop', 'ana@example.com', 'acct-ana@example.com', 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        let admin = login(&pool, "owner@example.com").await;
        let stranger = login(&pool, "ana@example.com").await;
        (app, pool, admin, stranger)
    }

    async fn login(pool: &SqlitePool, email: &str) -> String {
        let id = create_session(pool, &format!("acct-{email}"))
            .await
            .unwrap();
        format!("__Host-outer_sid={id}")
    }

    async fn backdate(pool: &SqlitePool, cookie: &str) {
        let raw = cookie.trim_start_matches("__Host-outer_sid=");
        let hash = session_hash(raw);
        sqlx::query("UPDATE session SET createdAt = ? WHERE token = ?")
            .bind(crate::auth::now_ms() - crate::auth::ADMIN_STEP_UP_MS - 1)
            .bind(hash)
            .execute(pool)
            .await
            .unwrap();
    }

    fn emails(body: &Value) -> Vec<String> {
        body["users"]
            .as_array()
            .unwrap()
            .iter()
            .map(|u| u["email"].as_str().unwrap().to_string())
            .collect()
    }

    #[tokio::test]
    async fn users_list_stays_hidden_from_non_admins_and_guests() {
        let (app, _, admin, stranger) = harness().await;
        let (status, body) = send(&app, authed("/api/console/admin/users", &stranger)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "not_found");
        for (status, body) in [
            send(
                &app,
                post_json(
                    "/api/console/admin/users/unban",
                    &stranger,
                    serde_json::json!({"email": "ana@example.com", "reason": "x"}),
                ),
            )
            .await,
            send(
                &app,
                post_json(
                    "/api/console/admin/users/delete",
                    &stranger,
                    serde_json::json!({"email": "ana@example.com", "confirm": "ana@example.com", "reason": "x"}),
                ),
            )
            .await,
        ] {
            assert_eq!(status, StatusCode::NOT_FOUND);
            assert_eq!(body["error"], "not_found");
        }
        // No session at all is 401.
        let (status, _) = send(
            &app,
            same_origin(Request::get("/api/console/admin/users"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        // The admin sees all seven seeded accounts.
        let (status, body) = send(&app, authed("/api/console/admin/users?limit=100", &admin)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(emails(&body).len(), 7);
    }

    #[tokio::test]
    async fn users_endpoints_need_same_origin() {
        let (app, _, admin, _) = harness().await;
        let (status, body) = send(
            &app,
            Request::get("/api/console/admin/users")
                .header("cookie", &admin)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"], "forbidden");
        let (status, _) = send(
            &app,
            Request::post("/api/console/admin/users/unban")
                .header("content-type", "application/json")
                .header("cookie", &admin)
                .body(Body::from(
                    serde_json::json!({"email": "banned@example.com", "reason": "appeal"})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn users_list_is_rate_limited() {
        let (app, _, admin, _) = harness().await;
        for _ in 0..LIST_LIMIT {
            let (status, _) = send(&app, authed("/api/console/admin/users", &admin)).await;
            assert_eq!(status, StatusCode::OK);
        }
        let (status, body) = send(&app, authed("/api/console/admin/users", &admin)).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(body["error"], "rate_limited");
    }

    #[tokio::test]
    async fn users_list_filters_sort_and_pages() {
        let (app, _, admin, _) = harness().await;
        // Text search: substring over email.
        let (status, body) = send(
            &app,
            authed("/api/console/admin/users?q=pro%40example", &admin),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(emails(&body), vec!["pro@example.com".to_string()]);
        // Plan filter.
        let (status, body) = send(
            &app,
            authed("/api/console/admin/users?plan=pro&limit=100", &admin),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(emails(&body), vec!["pro@example.com".to_string()]);
        // Status filter.
        let (status, body) = send(
            &app,
            authed("/api/console/admin/users?status=banned&limit=100", &admin),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let mut got = emails(&body);
        got.sort();
        assert_eq!(
            got,
            vec![
                "banned@example.com".to_string(),
                "pro@example.com".to_string()
            ]
        );
        // Created filter: only the last 7 days (ana at 40d and banned at
        // 20d drop out).
        let (status, body) = send(
            &app,
            authed("/api/console/admin/users?created=7d&limit=100", &admin),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let got = emails(&body);
        assert!(!got.contains(&"ana@example.com".to_string()), "{got:?}");
        assert!(!got.contains(&"banned@example.com".to_string()), "{got:?}");
        assert!(got.contains(&"pro@example.com".to_string()), "{got:?}");
        // Newest first by default: the owner row (seeded at harness time)
        // leads.
        let (status, body) = send(&app, authed("/api/console/admin/users?limit=100", &admin)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(emails(&body)[0], "owner@example.com");
        // Oldest first: ana (40d) leads.
        let (status, body) = send(
            &app,
            authed(
                "/api/console/admin/users?sort=created&order=asc&limit=100",
                &admin,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(emails(&body)[0], "ana@example.com");
        // Sort by activity ascending: banned (20d) is quietest.
        let (status, body) = send(
            &app,
            authed(
                "/api/console/admin/users?sort=active&order=asc&limit=100",
                &admin,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(emails(&body)[0], "banned@example.com");
        // Keyset walk with limit=3 covers all 7 accounts exactly once.
        let mut seen = Vec::new();
        let mut before: Option<String> = None;
        loop {
            let path = match &before {
                Some(cursor) => format!("/api/console/admin/users?limit=3&before={cursor}"),
                None => "/api/console/admin/users?limit=3".to_string(),
            };
            let (status, body) = send(&app, authed(&path, &admin)).await;
            assert_eq!(status, StatusCode::OK);
            seen.extend(emails(&body));
            match body["next"].as_str() {
                Some(cursor) => before = Some(cursor.to_string()),
                None => break,
            }
        }
        seen.sort();
        let mut expected = [
            "owner@example.com",
            "ana@example.com",
            "pro@example.com",
            "banned@example.com",
            "u1@example.com",
            "u2@example.com",
            "u3@example.com",
        ];
        expected.sort();
        assert_eq!(seen, expected);
    }

    #[tokio::test]
    async fn users_list_row_shape_and_validation() {
        let (app, _, admin, _) = harness().await;
        let (status, body) = send(
            &app,
            authed("/api/console/admin/users?q=pro%40example", &admin),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let row = &body["users"].as_array().unwrap()[0];
        assert_eq!(row["email"], "pro@example.com");
        assert_eq!(row["plan"], "pro");
        assert_eq!(row["plan_status"], "active");
        assert_eq!(row["has_customer"], true);
        assert_eq!(row["has_subscription"], true);
        assert_eq!(row["apps_count"], 1);
        assert_eq!(row["banned"], true);
        assert!(row["created_at"].as_i64().unwrap() > 0);
        assert!(row["last_active_at"].as_i64().unwrap() > 0);
        for (path, error) in [
            ("/api/console/admin/users?plan=gold", "bad_plan"),
            ("/api/console/admin/users?status=pending", "bad_status"),
            ("/api/console/admin/users?created=90d", "bad_created"),
            ("/api/console/admin/users?sort=email", "bad_sort"),
            ("/api/console/admin/users?order=sideways", "bad_order"),
            ("/api/console/admin/users?before=nope", "bad_cursor"),
        ] {
            let (status, body) = send(&app, authed(path, &admin)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
            assert_eq!(body["error"], error, "{path}");
        }
    }

    /// The directory carries each account's first-touch source and via,
    /// plus accounts-per-source. Unattributed rows read `(direct)`.
    #[tokio::test]
    async fn users_list_shows_signup_source_and_counts() {
        let (app, pool, admin, _) = harness().await;
        sqlx::query(
            "UPDATE user SET signupSource = 'x', signupVia = 'Claude' WHERE email = 'ana@example.com'",
        )
        .execute(&pool)
        .await
        .unwrap();
        let (status, body) = send(
            &app,
            authed("/api/console/admin/users?q=ana%40example", &admin),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let row = &body["users"].as_array().unwrap()[0];
        assert_eq!(row["email"], "ana@example.com");
        assert_eq!(row["signup_source"], "x");
        assert_eq!(row["signup_via"], "Claude");
        assert_eq!(body["source_counts"]["x"], 1);
        let (status, body) = send(&app, authed("/api/console/admin/users", &admin)).await;
        assert_eq!(status, StatusCode::OK);
        let row = body["users"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["email"] == "owner@example.com")
            .unwrap();
        assert!(row["signup_source"].is_null(), "unset stays null: {row}");
        assert!(row["signup_via"].is_null(), "unset stays null: {row}");
        assert!(body["source_counts"]["(direct)"].as_i64().unwrap() > 0);
    }

    #[tokio::test]
    async fn users_list_audits_once_per_minute() {
        let (app, pool, admin, _) = harness().await;
        for _ in 0..3 {
            let (status, _) = send(&app, authed("/api/console/admin/users?q=a", &admin)).await;
            assert_eq!(status, StatusCode::OK);
        }
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT summary FROM account_action WHERE user_id = 'acct-owner@example.com' AND tool = 'admin_list_users'",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].0.contains("q=\"a\""), "{:?}", rows[0].0);
    }

    #[tokio::test]
    async fn unban_clears_flag_keeps_apps_stopped_and_audits() {
        let (app, pool, admin, _) = harness().await;
        // Banned sign-in refuses: the session no longer resolves.
        let banned_cookie = login(&pool, "banned@example.com").await;
        let raw = banned_cookie.trim_start_matches("__Host-outer_sid=");
        let gone = crate::auth::account_from_session(&pool, raw).await.unwrap();
        assert!(gone.is_none());
        let (status, body) = send(
            &app,
            post_json(
                "/api/console/admin/users/unban",
                &admin,
                serde_json::json!({"email": "banned@example.com", "reason": "appeal granted"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            serde_json::json!({"unbanned": true, "email": "banned@example.com"})
        );
        let (banned, reason): (i64, Option<String>) =
            sqlx::query_as("SELECT banned, banReason FROM user WHERE email = 'banned@example.com'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!((banned, reason), (0, None));
        // Sign-in works again through the same session row.
        let back = crate::auth::account_from_session(&pool, raw).await.unwrap();
        assert_eq!(
            back.map(|a| a.email),
            Some("banned@example.com".to_string())
        );
        let (tool, summary, outcome): (String, String, String) = sqlx::query_as(
            "SELECT tool, summary, outcome FROM account_action \
             WHERE user_id = 'acct-owner@example.com' AND tool = 'admin_unban_account'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            (tool.as_str(), outcome.as_str()),
            ("admin_unban_account", "ok")
        );
        assert!(summary.contains("appeal granted"), "{summary:?}");
        // Unbanning someone who is not banned is a 400, not a silent ok.
        let (status, body) = send(
            &app,
            post_json(
                "/api/console/admin/users/unban",
                &admin,
                serde_json::json!({"email": "ana@example.com", "reason": "oops"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "invalid_argument");
        // Unknown accounts 404; admins cannot be unbanned.
        let (status, _) = send(
            &app,
            post_json(
                "/api/console/admin/users/unban",
                &admin,
                serde_json::json!({"email": "ghost@example.com", "reason": "x"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, body) = send(
            &app,
            post_json(
                "/api/console/admin/users/unban",
                &admin,
                serde_json::json!({"email": "owner@example.com", "reason": "x"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"], "forbidden");
    }

    #[tokio::test]
    async fn account_writes_refuse_stale_admin_sessions() {
        let (app, pool, admin, _) = harness().await;
        backdate(&pool, &admin).await;
        for (status, body) in [
            send(
                &app,
                post_json(
                    "/api/console/admin/accounts/ban",
                    &admin,
                    serde_json::json!({"email": "ana@example.com", "reason": "spam"}),
                ),
            )
            .await,
            send(
                &app,
                post_json(
                    "/api/console/admin/users/unban",
                    &admin,
                    serde_json::json!({"email": "banned@example.com", "reason": "appeal"}),
                ),
            )
            .await,
            send(
                &app,
                post_json(
                    "/api/console/admin/users/delete",
                    &admin,
                    serde_json::json!({"email": "u1@example.com", "confirm": "u1@example.com", "reason": "test"}),
                ),
            )
            .await,
        ] {
            assert_eq!(status, StatusCode::UNAUTHORIZED);
            assert_eq!(body["error"], "reverify");
        }
        // Nothing landed while the session was stale.
        let (banned,): (i64,) =
            sqlx::query_as("SELECT banned FROM user WHERE email = 'ana@example.com'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(banned, 0);
    }

    #[tokio::test]
    async fn account_writes_are_rate_limited() {
        let (app, _, admin, _) = harness().await;
        // Unknown targets still consume the ledger: the limit answers
        // before any lookup.
        for _ in 0..WRITE_LIMIT {
            let (status, _) = send(
                &app,
                post_json(
                    "/api/console/admin/users/unban",
                    &admin,
                    serde_json::json!({"email": "ghost@example.com", "reason": "x"}),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND);
        }
        let (status, body) = send(
            &app,
            post_json(
                "/api/console/admin/users/delete",
                &admin,
                serde_json::json!({"email": "ghost@example.com", "confirm": "ghost@example.com", "reason": "x"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(body["error"], "rate_limited");
    }

    #[tokio::test]
    async fn admin_reason_truncates_to_500_chars_in_domain_and_audit() {
        let (app, pool, admin, _) = harness().await;
        let long = "x".repeat(600);
        let (status, _) = send(
            &app,
            post_json(
                "/api/console/admin/users/unban",
                &admin,
                serde_json::json!({"email": "banned@example.com", "reason": long}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (summary,): (String,) = sqlx::query_as(
            "SELECT summary FROM account_action WHERE user_id = 'acct-owner@example.com' AND tool = 'admin_unban_account'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            summary,
            format!(
                "admin_unban_account banned@example.com: {}",
                "x".repeat(500)
            )
        );
    }

    #[tokio::test]
    async fn delete_runs_the_self_delete_path() {
        let (app, pool, admin, _) = harness().await;
        let gen_before: i64 =
            sqlx::query_scalar("SELECT notify_token_gen FROM app WHERE slug = 'shop'")
                .fetch_one(&pool)
                .await
                .unwrap();
        let (status, body) = send(
            &app,
            post_json(
                "/api/console/admin/users/delete",
                &admin,
                serde_json::json!({"email": "ana@example.com", "confirm": "ana@example.com", "reason": "abuse"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        assert_eq!(body["deleted"], true);
        assert_eq!(body["email"], "ana@example.com");
        assert_eq!(body["deleted_apps"], serde_json::json!(["groceries"]));
        // The user row is gone with its sessions; the owned app is gone.
        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM user WHERE email = 'ana@example.com'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(count, 0);
        let apps: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM app WHERE slug = 'groceries'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(apps, 0);
        // The collaboration on pro's app survived, but its notify token
        // generation bumped — the shared path's side effect.
        let gen_after: i64 =
            sqlx::query_scalar("SELECT notify_token_gen FROM app WHERE slug = 'shop'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(gen_after, gen_before + 1);
        // Both audit rows landed: the shared `delete_account` row under the
        // deleted id, and the admin row under the admin.
        let shared: Vec<(String,)> = sqlx::query_as(
            "SELECT summary FROM account_action WHERE user_id = 'acct-ana@example.com' AND tool = 'delete_account'",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(shared.len(), 1);
        let admin_rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT summary, outcome FROM account_action WHERE user_id = 'acct-owner@example.com' AND tool = 'admin_delete_account'",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(admin_rows.len(), 1);
        assert_eq!(admin_rows[0].1, "ok");
        assert!(admin_rows[0].0.contains("abuse"), "{:?}", admin_rows[0].0);
    }

    #[tokio::test]
    async fn delete_refuses_self_admins_and_mismatch_but_not_live_billing() {
        let (app, pool, admin, _) = harness().await;
        // Self-deletion through the admin path is refused.
        let (status, body) = send(
            &app,
            post_json(
                "/api/console/admin/users/delete",
                &admin,
                serde_json::json!({"email": "owner@example.com", "confirm": "owner@example.com", "reason": "x"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"], "forbidden");
        // Unknown accounts 404.
        let (status, _) = send(
            &app,
            post_json(
                "/api/console/admin/users/delete",
                &admin,
                serde_json::json!({"email": "ghost@example.com", "confirm": "ghost@example.com", "reason": "x"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        // Typed confirmation must match exactly.
        let (status, body) = send(
            &app,
            post_json(
                "/api/console/admin/users/delete",
                &admin,
                serde_json::json!({"email": "u1@example.com", "confirm": "u2@example.com", "reason": "x"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "invalid_argument");
        // A reason is required.
        let (status, _) = send(
            &app,
            post_json(
                "/api/console/admin/users/delete",
                &admin,
                serde_json::json!({"email": "u1@example.com", "confirm": "u1@example.com", "reason": "  "}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        // pro holds a live subscription, but the shared delete path cancels
        // it first: no acknowledgment round-trip, the delete just goes
        // through (billing is disabled in this harness, so there is no
        // Stripe call to make — the Enabled-billing cancel is pinned by the
        // console_billing delete tests instead).
        let (status, body) = send(
            &app,
            post_json(
                "/api/console/admin/users/delete",
                &admin,
                serde_json::json!({"email": "pro@example.com", "confirm": "pro@example.com", "reason": "abuse"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        // Pro's app had ana as a collaborator, so it transfers instead of
        // deleting: ana stays under her Free app limit, so it keeps running.
        assert_eq!(body["deleted_apps"], serde_json::json!([]));
        assert_eq!(
            body["transferred_apps"],
            serde_json::json!([{"slug": "shop", "heir_email": "ana@example.com"}])
        );
        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM user WHERE email = 'pro@example.com'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(count, 0);
        let owner: String = sqlx::query_scalar("SELECT owner_id FROM app WHERE slug = 'shop'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(owner, "acct-ana@example.com");
    }
}
