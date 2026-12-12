//! Console observe endpoints, wave 2 (spec §13.1): error triage and the
//! live log tail. New endpoints live here (not in `console.rs`), which
//! only gains the one `.merge(routes())` line; the session guard, the
//! same-origin check and the role-scoped 404 come from `console.rs` as
//! `pub(crate)` helpers.
//!
//! Follow is server-sent events, not long-poll: one connection streams a
//! `{lines}` page every poll tick, the browser's `EventSource` reconnects
//! with backoff after drops, and closing the tab (or hiding it — the
//! view closes the source on `visibilitychange`) ends the stream
//! server-side when the receiver drops. No CSP change: the console
//! policy's `connect-src 'self'` already allows same-origin event
//! streams, and the stream carries `no-store` like every console answer.

use std::collections::HashMap;
use std::convert::Infallible;
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;

use super::console::{authorized_app, guard, logs_query, nostore_json, not_found, ok_json};

/// Seconds between follow polls; each tick emits at most one page.
const FOLLOW_POLL_SECS: u64 = 2;
/// Most lines one follow tick emits: a flood prints in pages, not one
/// giant event, and the cursor still advances past all of them.
const FOLLOW_PAGE: usize = 200;
/// Seconds between hosted follow polls of Noite's journal: bounded
/// `sinceSeq` pages, never a held-open upstream stream.
const HOSTED_FOLLOW_POLL_SECS: u64 = 1;

pub fn routes() -> Router<super::AppState> {
    Router::new()
        .route("/api/console/apps/{slug}/logs/stream", get(api_logs_stream))
        .route(
            "/api/console/apps/{slug}/errors/{fingerprint}",
            get(api_error_detail),
        )
        .route(
            "/api/console/apps/{slug}/errors/{fingerprint}/resolve",
            post(api_error_resolve),
        )
        .route(
            "/api/console/apps/{slug}/errors/{fingerprint}/ignore",
            post(api_error_ignore),
        )
        .route(
            "/api/console/apps/{slug}/errors/{fingerprint}/reopen",
            post(api_error_reopen),
        )
        .route(
            "/api/console/apps/{slug}/errors/bulk",
            post(api_errors_bulk),
        )
}

/// Re-verify one follow tick's entitlement (see [`api_logs_stream`]): a
/// revoked/expired session or ban ends the stream for everyone; admin
/// streams additionally re-check the step-up window, the admin flag and
/// that the app still exists. Any read error also ends it — reopening
/// re-runs the full guard.
async fn stream_entitled(
    pool: &sqlx::SqlitePool,
    auth: &crate::auth::AuthState,
    session: &str,
    admin: bool,
    slug: &str,
) -> bool {
    let Ok(Some(live)) = crate::auth::account_from_session(pool, session).await else {
        return false;
    };
    if admin {
        if !crate::auth::is_admin(&auth.config, &live.email) {
            return false;
        }
        let fresh = crate::auth::session_created_at(pool, session)
            .await
            .ok()
            .flatten()
            .is_some_and(|created| {
                crate::auth::now_ms() - created <= crate::auth::ADMIN_STEP_UP_MS
            });
        if !fresh {
            return false;
        }
        matches!(crate::apps::get_by_slug(pool, slug).await, Ok(Some(_)))
    } else {
        let Ok(Some(app)) = crate::apps::get_by_slug(pool, slug).await else {
            return false;
        };
        matches!(
            crate::collaborators::role(pool, &app.id, &app.owner_id, &live.id, &live.email).await,
            Ok(Some(_))
        )
    }
}

/// `GET .../logs/stream` for a hosted app: the same SSE contract as the
/// native tail, backed by bounded 1s polls of Noite's `logs/entries`
/// (`sinceSeq` pages of [`FOLLOW_PAGE`]). A Noite failure at open is a
/// `503`; mid-stream it ends the stream and `EventSource` reconnects —
/// the local native tables are never read for a hosted app.
#[allow(clippy::too_many_arguments)]
async fn hosted_logs_stream(
    pool: sqlx::SqlitePool,
    auth: crate::auth::AuthState,
    session: String,
    admin: bool,
    app: crate::apps::App,
    filter: crate::observe::logs::LogFilter,
    cursor: crate::observe::logs::LogCursor,
    backend: crate::platform::data::NoiteBackend,
) -> Response {
    use crate::observe::logs::LogCursor;
    let seed = match cursor {
        LogCursor::Since(seq) => seq,
        _ => {
            match crate::platform::observe::log_entries(
                &backend,
                &filter,
                LogCursor::Tail,
                1,
                "console:logs:stream",
            )
            .await
            {
                Ok(lines) => lines.last().map(|l| l.seq).unwrap_or(0),
                Err(_) => {
                    return nostore_json(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "unavailable",
                        "could not load logs right now",
                    );
                }
            }
        }
    };
    let stream = futures::stream::unfold(
        (
            pool,
            auth,
            session,
            admin,
            app.slug.clone(),
            backend,
            filter,
            seed,
            true,
        ),
        move |(pool, auth, session, admin, slug, backend, filter, mut cursor, mut first)| async move {
            loop {
                tokio::time::sleep(Duration::from_secs(HOSTED_FOLLOW_POLL_SECS)).await;
                if !stream_entitled(&pool, &auth, &session, admin, &slug).await {
                    return None;
                }
                let lines = crate::platform::observe::log_entries(
                    &backend,
                    &filter,
                    LogCursor::Since(cursor),
                    FOLLOW_PAGE,
                    "console:logs:stream",
                )
                .await
                .ok()?;
                if let Some(last) = lines.last() {
                    cursor = last.seq;
                }
                if !lines.is_empty() || first {
                    first = false;
                    let data = json!({
                        "lines": lines.iter().map(|l| l.to_json()).collect::<Vec<_>>(),
                    })
                    .to_string();
                    let state = (
                        pool, auth, session, admin, slug, backend, filter, cursor, first,
                    );
                    return Some((Ok::<Event, Infallible>(Event::default().data(data)), state));
                }
            }
        },
    );
    let mut res = Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
        .into_response();
    res.headers_mut().insert(
        "cache-control",
        "no-store".parse().expect("static header parses"),
    );
    res
}

/// `GET .../logs/stream`: the live tail as server-sent events. Same query
/// as `GET .../logs` (`q`, `stream`, `level`, `from`, `to`, `limit`
/// ignored here); `since` seeds the cursor, unset starts after the
/// current tail. Every poll tick emits one `data: {"lines": [...]}` page
/// (possibly empty), so the client just appends. The stream ends when the
/// caller stops being entitled to it: every tick re-verifies the session
/// (live, unbanned), and admin streams additionally re-check the step-up
/// window, the admin flag, and that the app still exists — reopening
/// forces a fresh step-up check.
async fn api_logs_stream(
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
    // The tick re-verifies against this session, so hold it: `guard` just
    // proved it is present.
    let Some(session) = crate::auth::session_from_headers(&headers) else {
        return nostore_json(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "sign in at /console/sign-in",
        );
    };
    let app = authz.app;
    let (filter, cursor, _) = match logs_query(&query) {
        Ok(parsed) => parsed,
        Err(res) => return *res,
    };
    // Hosted apps follow Noite's journal, never the local native tables.
    match crate::platform::data::backend(mcp, &app) {
        Ok(Some(backend)) => {
            return hosted_logs_stream(
                mcp.pool.clone(),
                mcp.auth.clone(),
                session,
                authz.admin,
                app,
                filter,
                cursor,
                backend,
            )
            .await;
        }
        Ok(None) => {}
        Err(_) => {
            return nostore_json(
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "could not load logs right now",
            );
        }
    }
    let seed = match cursor {
        crate::observe::logs::LogCursor::Since(seq) => seq,
        // `before` and the bare tail both mean "only what arrives next":
        // seed the cursor past the current newest line.
        _ => {
            let tail = crate::observe::logs::read_filtered(
                &mcp.pool,
                &mcp.fleets,
                &app.id,
                &app.slug,
                &filter,
                crate::observe::logs::LogCursor::Tail,
                1,
            )
            .await;
            tail.last().map(|l| l.seq).unwrap_or(0)
        }
    };
    let data_dir = mcp.deploys.deploy_settings().map(|s| s.data_dir.clone());
    let stream = futures::stream::unfold(
        (
            mcp.pool.clone(),
            mcp.fleets.clone(),
            mcp.auth.clone(),
            session,
            authz.admin,
            app.id.clone(),
            app.slug.clone(),
            filter,
            seed,
            true,
            data_dir,
        ),
        move |(
            pool,
            fleets,
            auth,
            session,
            admin,
            app_id,
            slug,
            filter,
            mut cursor,
            mut first,
            data_dir,
        )| async move {
            // Re-verified every tick: a revoked or expired session, or a
            // ban, ends the stream for everyone (reopening signs in
            // again). Admin streams additionally re-check the step-up
            // window, the admin flag, and that the app still exists: the
            // step-up was only checked at open, and must not leak future
            // lines past its lapse.
            loop {
                tokio::time::sleep(Duration::from_secs(FOLLOW_POLL_SECS)).await;
                if !stream_entitled(&pool, &auth, &session, admin, &slug).await {
                    return None;
                }
                let mut lines = crate::observe::logs::read_filtered(
                    &pool,
                    &fleets,
                    &app_id,
                    &slug,
                    &filter,
                    crate::observe::logs::LogCursor::Since(cursor),
                    FOLLOW_PAGE,
                )
                .await;
                // Edge symbolication like the plain Logs view: one sha
                // query per page, each line against its own deploy.
                let shas = crate::observe::sourcemaps::deploy_shas(&pool, &app_id).await;
                let mut sym = crate::observe::sourcemaps::Symbolicator::new(
                    data_dir.as_deref(),
                    &slug,
                    &shas,
                );
                for line in &mut lines {
                    if let Some(s) = sym.as_mut() {
                        line.mapped = s.mapped_line(line.ts, &line.line);
                    }
                }
                if let Some(last) = lines.last() {
                    cursor = last.seq;
                }
                if !lines.is_empty() || first {
                    first = false;
                    let data = json!({
                        "lines": lines.iter().map(|l| l.to_json()).collect::<Vec<_>>(),
                    })
                    .to_string();
                    let state = (
                        pool, fleets, auth, session, admin, app_id, slug, filter, cursor, first,
                        data_dir,
                    );
                    return Some((Ok::<Event, Infallible>(Event::default().data(data)), state));
                }
            }
        },
    );
    let mut res = Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
        .into_response();
    res.headers_mut().insert(
        "cache-control",
        "no-store".parse().expect("static header parses"),
    );
    res
}

/// `GET .../errors/{fingerprint}`: one issue with its sparkline and the
/// most recent matching log lines. Unknown fingerprints 404, exactly like
/// a missing app.
async fn api_error_detail(
    State(state): State<super::AppState>,
    headers: HeaderMap,
    Path((slug, fingerprint)): Path<(String, String)>,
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
    if fingerprint.is_empty() || fingerprint.len() > 64 {
        return not_found();
    }
    let hosted = match crate::platform::data::backend(mcp, &app) {
        Ok(Some(backend)) => Some(crate::platform::observe::detail(&backend, &fingerprint).await),
        Ok(None) => None,
        Err(error) => Some(Err(error)),
    };
    if let Some(result) = hosted {
        return match result {
            Ok(detail) => ok_json(detail),
            Err(error) if error.is_not_found() => not_found(),
            Err(_) => nostore_json(
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "could not load the error right now",
            ),
        };
    }
    let mut detail = match crate::observe::logs::issue_detail(
        &mcp.pool,
        &app.id,
        &fingerprint,
        crate::apps::now_ms(),
    )
    .await
    {
        Ok(Some(detail)) => detail,
        Ok(None) => return not_found(),
        Err(_) => {
            return nostore_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                "unavailable",
                "could not load the error right now",
            );
        }
    };
    // Same edge symbolication as the issues list: the frame against its
    // own deploy, each recent line against its own.
    let shas = crate::observe::sourcemaps::deploy_shas(&mcp.pool, &app.id).await;
    let mut sym = crate::observe::sourcemaps::Symbolicator::new(
        mcp.deploys.deploy_settings().map(|s| s.data_dir.as_path()),
        &app.slug,
        &shas,
    );
    let mapped_frame = sym.as_mut().and_then(|s| {
        s.mapped_frame(
            detail.issue.last_seen.saturating_div(1000),
            detail.issue.frame.as_deref(),
        )
    });
    for line in &mut detail.recent {
        if let Some(s) = sym.as_mut() {
            line.mapped = s.mapped_line(line.ts, &line.line);
        }
    }
    ok_json(json!({
        "issue": {
            "fingerprint": detail.issue.fingerprint,
            "message": detail.issue.message,
            "frame": detail.issue.frame,
            "mapped_frame": mapped_frame,
            "count": detail.issue.count,
            "first_seen": detail.issue.first_seen,
            "last_seen": detail.issue.last_seen,
            "status": detail.issue.status,
            "resolved_at": detail.issue.resolved_at,
            "source": detail.issue.source,
            "regressed": crate::observe::logs::is_regressed(&detail.issue),
        },
        "sparkline": detail.sparkline.iter().map(|b| json!({"start": b.start, "count": b.count})).collect::<Vec<_>>(),
        "recent": detail.recent.iter().map(|l| l.to_json()).collect::<Vec<_>>(),
    }))
}

/// Move one issue (or a bulk list) to a new status through the same
/// domain function the MCP triage tools call, and record the console
/// mutation as an `agent_action` row under the MCP tool's name.
/// Collaborators may triage, like the MCP tools (spec §7.4): the endpoints
/// below gate on [`authorized_app`], not the owner.
async fn triage(
    mcp: &crate::mcp::McpState,
    account: &crate::auth::AccountRow,
    admin: bool,
    app: &crate::apps::App,
    fingerprints: &[&str],
    status: &str,
) -> Result<u64, Box<Response>> {
    match crate::platform::observe::triage(mcp, app, fingerprints, status, "console:triage_error")
        .await
    {
        Ok(updated) => {
            // Only an actual mutation audits: an unknown fingerprint moves
            // nothing, and the 404 already says so.
            if updated > 0 {
                let tool = "triage_error";
                let summary = if fingerprints.len() == 1 {
                    format!(
                        "{tool} {}",
                        fingerprints[0].chars().take(12).collect::<String>()
                    )
                } else {
                    format!("{tool} {} issues", fingerprints.len())
                };
                let summary = super::console::audit_summary(account, &summary, admin);
                super::console::audit_mutation(
                    &mcp.pool, &app.id, account, tool, &summary, "ok", None, 0, admin,
                )
                .await?;
            }
            Ok(updated)
        }
        Err(_) => Err(Box::new(nostore_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "could not update errors right now",
        ))),
    }
}

async fn api_error_resolve(
    State(state): State<super::AppState>,
    headers: HeaderMap,
    Path((slug, fingerprint)): Path<(String, String)>,
) -> Response {
    api_error_triage_one(state, headers, slug, fingerprint, "resolved").await
}

async fn api_error_ignore(
    State(state): State<super::AppState>,
    headers: HeaderMap,
    Path((slug, fingerprint)): Path<(String, String)>,
) -> Response {
    api_error_triage_one(state, headers, slug, fingerprint, "ignored").await
}

async fn api_error_reopen(
    State(state): State<super::AppState>,
    headers: HeaderMap,
    Path((slug, fingerprint)): Path<(String, String)>,
) -> Response {
    api_error_triage_one(state, headers, slug, fingerprint, "open").await
}

async fn api_error_triage_one(
    state: super::AppState,
    headers: HeaderMap,
    slug: String,
    fingerprint: String,
    status: &'static str,
) -> Response {
    let mcp = &state.mcp;
    let account = match guard(&mcp.auth, &headers).await {
        Ok(account) => account,
        Err(res) => return *res,
    };
    let authz = match authorized_app(mcp, &account, &headers, &slug, None).await {
        Ok(authz) => authz,
        Err(res) => return *res,
    };
    let app = authz.app;
    if fingerprint.is_empty() || fingerprint.len() > 64 {
        return not_found();
    }
    match triage(mcp, &account, authz.admin, &app, &[&fingerprint], status).await {
        Ok(0) => not_found(),
        Ok(updated) => {
            ok_json(json!({"fingerprint": fingerprint, "status": status, "updated": updated}))
        }
        Err(res) => *res,
    }
}

#[derive(Debug, Deserialize)]
struct BulkTriage {
    fingerprints: Vec<String>,
    action: String,
}

/// `POST .../errors/bulk {fingerprints, action}`: resolve, ignore or
/// reopen a checkbox selection (at most 100). Unknown fingerprints match
/// nothing; the answer reports how many moved.
async fn api_errors_bulk(
    State(state): State<super::AppState>,
    headers: HeaderMap,
    Path(slug): Path<String>,
    Json(body): Json<BulkTriage>,
) -> Response {
    let mcp = &state.mcp;
    let account = match guard(&mcp.auth, &headers).await {
        Ok(account) => account,
        Err(res) => return *res,
    };
    let authz = match authorized_app(mcp, &account, &headers, &slug, None).await {
        Ok(authz) => authz,
        Err(res) => return *res,
    };
    let app = authz.app;
    let status = match body.action.as_str() {
        "resolve" => "resolved",
        "ignore" => "ignored",
        "reopen" => "open",
        _ => {
            return nostore_json(
                StatusCode::BAD_REQUEST,
                "bad_action",
                "action is resolve, ignore or reopen",
            );
        }
    };
    if body.fingerprints.is_empty()
        || body.fingerprints.len() > crate::observe::logs::MAX_BULK_TRIAGE
    {
        return nostore_json(
            StatusCode::BAD_REQUEST,
            "bad_triage",
            "triage takes 1–100 fingerprints",
        );
    }
    if body
        .fingerprints
        .iter()
        .any(|fp| fp.is_empty() || fp.len() > 64)
    {
        return nostore_json(
            StatusCode::BAD_REQUEST,
            "bad_triage",
            "fingerprints are at most 64 characters",
        );
    }
    let refs: Vec<&str> = body.fingerprints.iter().map(String::as_str).collect();
    match triage(mcp, &account, authz.admin, &app, &refs, status).await {
        Ok(updated) => {
            ok_json(json!({"action": body.action, "status": status, "updated": updated}))
        }
        Err(res) => *res,
    }
}
