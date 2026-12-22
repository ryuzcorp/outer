//! Console notification emails (feature F3).
//!
//! - `GET /api/console/apps/{slug}/notify`: the caller's own subscription
//!   state (`{role, notify}`). Owners and collaborators read; anyone else
//!   gets the owner-scoped 404, exactly like a missing app.
//! - `POST /api/console/apps/{slug}/notify {on}`: set the caller's own
//!   state. An owner flips `app.notify_owner`; a collaborator flips only
//!   their own `app_collaborator.notify` row. The admin override reports
//!   the owner role but owns no subscription, so it reads fine and refuses
//!   the write.
//! - `POST /api/console/apps/{slug}/notify/rotate` (owner only): bump the
//!   token generation, invalidating every issued token at once. The app
//!   must redeploy to pick up the fresh token.
//!
//! Session cookie only, same-origin only, role-scoped 404s — the same rules
//! as the collaborators endpoints. Preference changes are user-scoped, not
//! agent actions, so they write no audit row.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;

use super::{authorized_app, fetch_ok, guard, nostore_json, ok_json};
use crate::collaborators::Role;
use crate::http::AppState;
use crate::mcp::McpState;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/console/apps/{slug}/notify",
            get(api_notify).post(api_notify_set),
        )
        .route(
            "/api/console/apps/{slug}/notify/rotate",
            post(api_notify_rotate),
        )
}

#[derive(Debug, Deserialize)]
struct NotifyBody {
    on: bool,
}

/// The caller's own effective subscription: the owner's
/// `app.notify_owner`, a collaborator's own `app_collaborator.notify` row,
/// the owner's bit for the admin view (it owns no subscription of its
/// own). The collaborator match mirrors [`crate::collaborators::role`]:
/// the account id or the normalized email, so a linked row is found
/// either way. The result ANDs the per-app bit with the link opt-outs and
/// the account-level `app_messages` switch, so the toggle shows the true
/// state; `account_muted` tells the UI to render it off and disabled.
pub(crate) struct OwnNotify {
    pub notify: bool,
    pub account_muted: bool,
}

/// The caller's own subscription bits (see [`OwnNotify`]).
pub(crate) async fn own_notify(
    pool: &sqlx::SqlitePool,
    key: &[u8],
    app: &crate::apps::App,
    role: Role,
    account_id: &str,
    email: &str,
    admin: bool,
) -> Result<OwnNotify, Box<Response>> {
    let bit = if admin || role == Role::Owner {
        app.notify_owner
    } else {
        let notify: Option<i64> = sqlx::query_scalar(
            "SELECT notify FROM app_collaborator \
             WHERE app_id = ?1 AND (userId = ?2 OR email = ?3)",
        )
        .bind(&app.id)
        .bind(account_id)
        .bind(crate::auth::normalize_email(email))
        .fetch_optional(pool)
        .await
        .map_err(|_| {
            Box::new(nostore_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                "unavailable",
                "could not load the preference right now",
            ))
        })?;
        notify.is_some_and(|flag| flag != 0)
    };
    // The one-click opt-out and the account-level switch read off too, so
    // the toggle shows the true state including opt-outs made through a
    // mail link or on the Account page. The admin view owns no subscription
    // of its own, so the admin's personal switch never mutes it.
    let account_muted = if admin {
        false
    } else {
        match crate::alerts::get_prefs(pool, account_id).await {
            Ok(prefs) => !prefs.app_messages,
            Err(_) => {
                return Err(Box::new(nostore_json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "unavailable",
                    "could not load the preference right now",
                )));
            }
        }
    };
    let opted_out = crate::notify::notify_opted_out(pool, key, &app.id, email)
        .await
        .unwrap_or(false);
    Ok(OwnNotify {
        notify: bit && !opted_out && !account_muted,
        account_muted,
    })
}

/// `GET /api/console/apps/:slug/notify`.
async fn api_notify(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(slug): Path<String>,
) -> Response {
    let mcp = &state.mcp;
    let account = match guard(&mcp.auth, &headers).await {
        Ok(account) => account,
        Err(res) => return *res,
    };
    if !fetch_ok(&headers) {
        return nostore_json(
            StatusCode::FORBIDDEN,
            "forbidden",
            "same-origin requests only",
        );
    }
    let authz = match authorized_app(mcp, &account, &headers, &slug, Some("notify")).await {
        Ok(authz) => authz,
        Err(res) => return *res,
    };
    let own = match own_notify(
        &mcp.pool,
        &mcp.unsub_key,
        &authz.app,
        authz.role,
        &authz.account.id,
        &authz.account.email,
        authz.admin,
    )
    .await
    {
        Ok(own) => own,
        Err(res) => return *res,
    };
    ok_json(json!({
        "app": authz.app.slug,
        "role": match authz.role {
            Role::Owner => "owner",
            Role::Collaborator => "collaborator",
        },
        "admin": authz.admin,
        "notify": own.notify,
        "account_muted": own.account_muted,
    }))
}

/// `POST /api/console/apps/:slug/notify {on}`.
async fn api_notify_set(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(slug): Path<String>,
    Json(body): Json<NotifyBody>,
) -> Response {
    let mcp = &state.mcp;
    let account = match guard(&mcp.auth, &headers).await {
        Ok(account) => account,
        Err(res) => return *res,
    };
    if !fetch_ok(&headers) {
        return nostore_json(
            StatusCode::FORBIDDEN,
            "forbidden",
            "same-origin requests only",
        );
    }
    let authz = match authorized_app(mcp, &account, &headers, &slug, None).await {
        Ok(authz) => authz,
        Err(res) => return *res,
    };
    if authz.admin {
        return nostore_json(
            StatusCode::FORBIDDEN,
            "forbidden",
            "sign in as the owner or a collaborator to change notification emails",
        );
    }
    if let Err(res) = set_own_notify(
        mcp,
        &authz.app,
        authz.role,
        &authz.account.id,
        &authz.account.email,
        body.on,
    )
    .await
    {
        return *res;
    }
    // The effective value, not the bare bit: the account switch or a
    // link opt-out can hold it off. Re-read the app: `authz.app` predates
    // the flip above.
    let fresh = crate::apps::get_by_slug(&mcp.pool, &authz.app.slug)
        .await
        .ok()
        .flatten();
    let effective = match fresh {
        Some(app) => match own_notify(
            &mcp.pool,
            &mcp.unsub_key,
            &app,
            authz.role,
            &authz.account.id,
            &authz.account.email,
            authz.admin,
        )
        .await
        {
            Ok(own) => json!({"notify": own.notify, "account_muted": own.account_muted}),
            Err(_) => json!({"notify": body.on, "account_muted": false}),
        },
        None => json!({"notify": body.on, "account_muted": false}),
    };
    ok_json(effective)
}

async fn set_own_notify(
    mcp: &McpState,
    app: &crate::apps::App,
    role: Role,
    account_id: &str,
    email: &str,
    on: bool,
) -> Result<(), Box<Response>> {
    let flag = i64::from(on);
    let rows = if role == Role::Owner {
        sqlx::query("UPDATE app SET notify_owner = ?1 WHERE id = ?2")
            .bind(flag)
            .bind(&app.id)
            .execute(&mcp.pool)
            .await
    } else {
        sqlx::query(
            "UPDATE app_collaborator SET notify = ?1 \
             WHERE app_id = ?2 AND (userId = ?3 OR email = ?4)",
        )
        .bind(flag)
        .bind(&app.id)
        .bind(account_id)
        .bind(crate::auth::normalize_email(email))
        .execute(&mcp.pool)
        .await
    }
    .map_err(|_| {
        Box::new(nostore_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            "unavailable",
            "could not save the preference right now",
        ))
    })?;
    if rows.rows_affected() == 0 {
        // A collaborator row vanishes only through removal, which revokes
        // access: by the time this runs the slug reads as missing.
        return Err(Box::new(nostore_json(
            StatusCode::NOT_FOUND,
            "not_found",
            "app not found",
        )));
    }
    if on {
        // Switching back on lifts the one-click opt-out too, so the toggle
        // shows the true state and mail flows again.
        if let Err(err) =
            crate::notify::clear_notify_optout(&mcp.pool, &mcp.unsub_key, &app.id, email).await
        {
            tracing::warn!(error = %format!("{err:#}"), "notify opt-out clear failed");
            return Err(Box::new(nostore_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                "unavailable",
                "could not save the preference right now",
            )));
        }
    }
    Ok(())
}

/// `POST /api/console/apps/:slug/notify/rotate` (owner only): bump the
/// token generation, invalidating every issued token at once. Answers the
/// new generation; the app must redeploy before the fresh token works.
async fn api_notify_rotate(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(slug): Path<String>,
) -> Response {
    let mcp = &state.mcp;
    let account = match guard(&mcp.auth, &headers).await {
        Ok(account) => account,
        Err(res) => return *res,
    };
    if !fetch_ok(&headers) {
        return nostore_json(
            StatusCode::FORBIDDEN,
            "forbidden",
            "same-origin requests only",
        );
    }
    // Owner-only: a collaborator reads 403 with the same code the MCP tool
    // answers (never 404: the slug is theirs, only the write is refused).
    // The admin override reports the owner role, so admins pass this check.
    let authz = match authorized_app(mcp, &account, &headers, &slug, None).await {
        Ok(authz) if authz.role == Role::Owner => authz,
        Ok(_) => {
            return nostore_json(
                StatusCode::FORBIDDEN,
                "forbidden",
                "only the app owner can rotate the notify token",
            );
        }
        Err(res) => return *res,
    };
    match crate::notify::bump_token_gen(&mcp.pool, &authz.app.id).await {
        Ok(gen) => {
            crate::mcp::actions::record_console(
                &mcp.pool,
                &authz.app.id,
                &authz.account.id,
                "rotate_notify_token",
                &super::audit_summary(&authz.account, "rotate_notify_token", authz.admin),
                "ok",
                None,
                0,
            )
            .await;
            ok_json(json!({"gen": gen}))
        }
        Err(_) => nostore_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            "unavailable",
            "could not rotate the token right now",
        ),
    }
}
