//! Billing HTTP surface (spec §4.2, §14.2): the Stripe webhook, the
//! per-account checkout-starter links refusals carry, the upgrade
//! confirmation page, and the console Plan-card endpoints. New endpoints
//! live here (not in `console.rs`); `console.rs` only gains the `.merge`
//! line.
//!
//! Rules (same as `CONSOLE-ACTIONS-CONTRACT.md`): session cookie only for
//! the console API, `Sec-Fetch-Site: same-origin`, account-action audit
//! rows with the MCP tool name and client "Console", `{error, message,
//! user_message?}` errors. The webhook is the exception: Stripe signs it,
//! so it authenticates with `Stripe-Signature` instead of a session.

use axum::extract::{Json, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::Router;
use bytes::Bytes;
use serde::Deserialize;
use serde_json::json;

use super::console::{guard, nostore_json, ok_json};
use super::console_actions::tool_response;
use crate::accounts::record_account_action;
use crate::auth::now_ms;
use crate::billing::{stripe, ApplyOutcome, WebhookCtx};
use crate::mcp::error::ToolError;

pub fn routes() -> Router<super::AppState> {
    Router::new()
        .route("/webhooks/stripe", post(api_webhook))
        .route("/billing/checkout", get(billing_checkout))
        .route("/billing/portal", get(billing_portal))
        .route("/billing/done", get(billing_done))
        .route("/api/console/billing/checkout", post(api_console_checkout))
        .route("/api/console/billing/portal", post(api_console_portal))
}

/// One `user` row as the billing starters read it: who pays, which plan,
/// and the Stripe ids that decide between a fresh checkout and the portal.
struct BillingAccount {
    email: String,
    plan: String,
    customer: Option<String>,
    subscription: Option<String>,
    banned: bool,
    ban_expires: Option<i64>,
}

#[derive(sqlx::FromRow)]
struct BillingAccountRow {
    email: String,
    plan: String,
    #[sqlx(rename = "stripeCustomerId")]
    customer: Option<String>,
    #[sqlx(rename = "stripeSubscriptionId")]
    subscription: Option<String>,
    banned: i64,
    #[sqlx(rename = "banExpires")]
    ban_expires: Option<i64>,
}

impl BillingAccount {
    /// Whether the account is currently banned (L-42): same expiry-aware
    /// rule as the webhook path (`UserBilling::banned_now`) and the OAuth
    /// session check, so an expired ban stops blocking checkout and portal.
    fn banned_now(&self, now_secs: i64) -> bool {
        self.banned && self.ban_expires.is_none_or(|until| now_secs < until)
    }
}

async fn billing_account(pool: &sqlx::SqlitePool, account_id: &str) -> Option<BillingAccount> {
    let row: Option<BillingAccountRow> = sqlx::query_as(
        "SELECT email, plan, stripeCustomerId, stripeSubscriptionId, banned, banExpires FROM user WHERE id = ?1",
    )
    .bind(account_id)
    .fetch_optional(pool)
    .await
    .unwrap_or(None);
    row.map(|row| BillingAccount {
        email: row.email,
        plan: row.plan,
        customer: row.customer,
        subscription: row.subscription,
        banned: row.banned != 0,
        ban_expires: row.ban_expires,
    })
}

/// `POST /webhooks/stripe` on the platform host (spec §14.2): verify
/// `Stripe-Signature` (HMAC-SHA256 over `t.payload`, 5-minute tolerance,
/// constant-time compare, every `v1` tried), then record the event
/// idempotently and apply its plan transition. Unknown event types are
/// recorded and ignored. Downgraded apps stop here too: rows plus fleets.
async fn api_webhook(
    State(state): State<super::AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let mcp = &state.mcp;
    let Some(secret) = mcp.billing.webhook_secret() else {
        return nostore_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "billing is not enabled on this host",
        );
    };
    let signature = headers
        .get("stripe-signature")
        .and_then(|value| value.to_str().ok());
    let now_secs = chrono::Utc::now().timestamp();
    if let Err(err) = stripe::verify_signature(secret, signature, &body, now_secs) {
        tracing::warn!("stripe webhook: bad signature: {err}");
        return nostore_json(
            StatusCode::BAD_REQUEST,
            "invalid_signature",
            &err.to_string(),
        );
    }
    let event: serde_json::Value = match serde_json::from_slice(&body) {
        Ok(event) => event,
        Err(_) => {
            return nostore_json(
                StatusCode::BAD_REQUEST,
                "invalid_argument",
                "webhook body is not JSON",
            );
        }
    };
    let (Some(id), Some(kind)) = (
        event.get("id").and_then(serde_json::Value::as_str),
        event.get("type").and_then(serde_json::Value::as_str),
    ) else {
        return nostore_json(
            StatusCode::BAD_REQUEST,
            "invalid_argument",
            "webhook event has no id or type",
        );
    };
    let object = event
        .get("data")
        .and_then(|data| data.get("object"))
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    // A redelivery of an already-recorded event answers as a duplicate
    // before any Stripe call: no refetch, no duplicate cleanup, nothing
    // recorded twice.
    let seen: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM stripe_event WHERE id = ?1)")
        .bind(id)
        .fetch_one(&mcp.pool)
        .await
        .unwrap_or(false);
    if seen {
        return ok_json(json!({"received": true, "duplicate": true}));
    }
    // Stripe does not guarantee webhook order, so refetch the live object
    // (docs: https://docs.stripe.com/api/subscriptions/retrieve) before
    // `apply_event` opens its transaction (no network inside the DB lock).
    // A fetch failure 500s with nothing recorded, and Stripe retries.
    // `checkout.session.completed` carries no line items, so its session
    // refetches the subscription separately for the O-5 price check.
    let mut object = object;
    let mut checkout_subscription: Option<serde_json::Value> = None;
    if matches!(
        kind,
        "customer.subscription.created" | "customer.subscription.updated"
    ) {
        if let Some(sub_id) = object
            .get("id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
        {
            match mcp.billing.retrieve_subscription(&sub_id).await {
                Some(Ok(fresh)) => object = fresh,
                Some(Err(err)) => {
                    tracing::warn!(event = %id, kind = %kind, "stripe webhook: refetch failed: {err:#}");
                    return nostore_json(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "unavailable",
                        "could not apply the event right now",
                    );
                }
                None => {}
            }
        }
    } else if kind == "checkout.session.completed" {
        if let Some(sub_id) = object
            .get("subscription")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
        {
            match mcp.billing.retrieve_subscription(&sub_id).await {
                Some(Ok(fresh)) => checkout_subscription = Some(fresh),
                Some(Err(err)) => {
                    tracing::warn!(event = %id, kind = %kind, "stripe webhook: checkout subscription refetch failed: {err:#}");
                    return nostore_json(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "unavailable",
                        "could not apply the event right now",
                    );
                }
                None => {}
            }
        }
    }
    // Two concurrent Checkouts while Free can both be paid, and pre-guard
    // duplicates exist: when this upgrade-shaped event names a different
    // subscription than the account's stored live one, the older is kept
    // and the newer is canceled and refunded now, before `apply_event`
    // opens its transaction (no network inside the DB lock). Any failure
    // 500s with nothing recorded, so Stripe retries.
    let cleanup = match crate::billing::resolve_duplicate_subscription(
        &mcp.billing,
        &mcp.pool,
        kind,
        &object,
        checkout_subscription.as_ref(),
        now_secs,
    )
    .await
    {
        Ok(cleanup) => cleanup,
        Err(err) => {
            tracing::warn!(event = %id, kind = %kind, "stripe webhook: duplicate cleanup failed: {err:#}");
            return nostore_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                "unavailable",
                "could not apply the event right now",
            );
        }
    };
    let ctx = WebhookCtx {
        pool: &mcp.pool,
        sender: &mcp.auth.config.email,
        billing: &mcp.billing,
        saas: crate::cloudflare::CustomHostnames::from_purge(mcp.delete_cfg.cache_purge.as_ref()),
        purge: mcp.delete_cfg.cache_purge.clone(),
        apps_domain: mcp.delete_cfg.apps_domain.clone(),
        egress: mcp.egress.clone(),
    };
    match crate::billing::apply_event(
        &ctx,
        id,
        kind,
        &object,
        checkout_subscription.as_ref(),
        cleanup.as_ref(),
        now_secs,
    )
    .await
    {
        Err(err) => {
            tracing::warn!(event = %id, kind = %kind, "stripe webhook: apply failed: {err:#}");
            nostore_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                "unavailable",
                "could not apply the event right now",
            )
        }
        Ok(ApplyOutcome::Duplicate) => ok_json(json!({"received": true, "duplicate": true})),
        Ok(ApplyOutcome::Applied {
            account_id,
            stopped,
        }) => {
            for slug in &stopped {
                mcp.fleets.stop_app(slug).await;
            }
            if let Some(account_id) = account_id.as_deref() {
                let pool = mcp.pool.clone();
                let noite = mcp.noite.clone();
                let owner = account_id.to_string();
                tokio::spawn(async move {
                    crate::platform::policy::sync_owner(
                        &pool,
                        noite.as_ref(),
                        &owner,
                        crate::apps::now_ms(),
                    )
                    .await;
                });
            }
            tracing::info!(event = %id, kind = %kind, account = ?account_id, stopped = ?stopped, "stripe webhook applied");
            ok_json(json!({"received": true}))
        }
    }
}

#[derive(Debug, Deserialize)]
struct CheckoutQuery {
    t: Option<String>,
    /// An optional human-typed promotion code (`?code=`): resolved against
    /// Stripe, it replaces the launch coupon on the session; anything
    /// unusable refuses with "That code isn't valid" and no session.
    code: Option<String>,
}

/// Cap on typed-code checkout attempts per account: 10 per hour, counted on
/// the `rate_limit_events` ledger under the `promo_code` action. Every guess
/// costs a live Stripe lookup, so coded checkouts share one budget picked to
/// survive honest typos (like the OTP-send budgets) while making brute force
/// useless; uncoded checkouts never touch it.
const PROMO_CODE_LIMIT: u32 = 10;
const PROMO_CODE_WINDOW_MS: i64 = 3_600_000;

/// Burn one code-guess attempt for `account_id`. `Ok(())` also records the
/// attempt — only coded checkouts call this, so normal checkouts never burn
/// the budget. `Err(Some(retry_after_s))` is over the limit;
/// `Err(None)` is a ledger failure, failed closed like the admin limits.
async fn check_promo_code_limit(
    pool: &sqlx::SqlitePool,
    account_id: &str,
) -> Result<(), Option<u64>> {
    match crate::auth::limits::check_and_record(
        pool,
        &format!("promo-code:{account_id}"),
        "promo_code",
        PROMO_CODE_LIMIT,
        PROMO_CODE_WINDOW_MS,
        crate::auth::now_ms(),
    )
    .await
    {
        Ok(None) => Ok(()),
        Ok(Some(retry_after_s)) => Err(Some(retry_after_s)),
        Err(_) => Err(None),
    }
}

/// `GET /billing/checkout?t=`: the link every refusal's `upgrade_url`
/// carries. Verifies the signed token, mints a fresh Checkout Session for
/// that account, and redirects to Stripe. Fresh per click, so the link
/// never goes stale the way a stored `checkout.stripe.com` URL would. A
/// stored customer reuses their Stripe customer; an account with a live
/// subscription goes to the Customer Portal instead, so the click can
/// never open the second subscription that double-bills.
async fn billing_checkout(
    State(state): State<super::AppState>,
    Query(query): Query<CheckoutQuery>,
) -> Response {
    let now_secs = chrono::Utc::now().timestamp();
    let Some(token) = query.t.filter(|token| !token.is_empty()) else {
        return text(
            StatusCode::BAD_REQUEST,
            "This checkout link is missing. Ask your agent for a fresh upgrade link.",
        );
    };
    let Some(account_id) = state.mcp.billing.verify_checkout_token(&token, now_secs) else {
        return text(
            StatusCode::BAD_REQUEST,
            "This checkout link is bad or expired. Ask your agent for a fresh upgrade link.",
        );
    };
    let Some(account) = billing_account(&state.mcp.pool, &account_id).await else {
        return text(
            StatusCode::NOT_FOUND,
            "This account is gone. Ask your agent to sign you in again.",
        );
    };
    // L-42: a banned account can never pay its way back — the link refuses
    // before Stripe is involved, so no Checkout Session is ever minted. An
    // expired ban no longer blocks: same expiry-aware rule as the webhook.
    if account.banned_now(now_ms() / 1000) {
        return text(
            StatusCode::FORBIDDEN,
            "This account is banned and cannot upgrade. Contact support if this is a mistake.",
        );
    }
    if state.mcp.billing.enabled()
        && crate::billing::has_live_subscription(&account.plan, account.subscription.as_deref())
    {
        let Some(customer) = account.customer.as_deref() else {
            return text(
                StatusCode::SERVICE_UNAVAILABLE,
                "This account is already on Pro. Ask your agent for a billing link.",
            );
        };
        return match state.mcp.billing.portal_url(customer).await {
            Some(Ok(session)) => Redirect::to(&session.url).into_response(),
            _ => text(
                StatusCode::SERVICE_UNAVAILABLE,
                "The billing portal is unavailable right now; try again in a minute.",
            ),
        };
    }
    let notice = state.legal.checkout_notice();
    // A code guess costs a live Stripe lookup: coded attempts burn the
    // per-account budget, uncoded checkouts skip it entirely.
    let code = query.code.as_deref().filter(|code| !code.trim().is_empty());
    if code.is_some() {
        match check_promo_code_limit(&state.mcp.pool, &account_id).await {
            Ok(()) => {}
            Err(Some(retry_after_s)) => {
                return text(
                    StatusCode::TOO_MANY_REQUESTS,
                    &format!("Too many code attempts. Try again in {retry_after_s}s."),
                );
            }
            Err(None) => {
                return text(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Checkout is unavailable right now; try again in a minute.",
                );
            }
        }
    }
    match state
        .mcp
        .billing
        .checkout_url(
            &account_id,
            &account.email,
            account.customer.as_deref(),
            notice.as_deref(),
            code,
        )
        .await
    {
        None => text(
            StatusCode::SERVICE_UNAVAILABLE,
            "Billing is not enabled on this host yet.",
        ),
        Some(Err(stripe::CheckoutError::InvalidCode)) => text(
            StatusCode::BAD_REQUEST,
            "That code isn't valid. Check the code and try again.",
        ),
        Some(Err(stripe::CheckoutError::Stripe(err))) => {
            tracing::warn!(account = %account_id, "checkout-starter: Stripe refused: {err:#}");
            text(
                StatusCode::SERVICE_UNAVAILABLE,
                "Checkout is unavailable right now; try again in a minute.",
            )
        }
        Some(Ok(session)) => Redirect::to(&session.url).into_response(),
    }
}

/// `GET /billing/portal?t=`: the link the past-due mails carry. Verifies
/// the signed token, mints a fresh Customer Portal session for that
/// account, and redirects to Stripe. Fresh per click, because portal
/// session URLs are short-lived and a stored one would go stale.
async fn billing_portal(
    State(state): State<super::AppState>,
    Query(query): Query<CheckoutQuery>,
) -> Response {
    let now_secs = chrono::Utc::now().timestamp();
    let Some(token) = query.t.filter(|token| !token.is_empty()) else {
        return text(
            StatusCode::BAD_REQUEST,
            "This portal link is missing. Ask your agent for a fresh billing link.",
        );
    };
    let Some(account_id) = state.mcp.billing.verify_portal_token(&token, now_secs) else {
        return text(
            StatusCode::BAD_REQUEST,
            "This portal link is bad or expired. Ask your agent for a fresh billing link.",
        );
    };
    // Decode the nullable column as `Option`: sqlx reads a NULL into a bare
    // `String` as "", which would mint a portal session for no customer.
    let row: Option<(Option<String>, i64, Option<i64>)> =
        sqlx::query_as("SELECT stripeCustomerId, banned, banExpires FROM user WHERE id = ?1")
            .bind(&account_id)
            .fetch_optional(&state.mcp.pool)
            .await
            .ok()
            .flatten();
    let Some((customer, banned, ban_expires)) = row else {
        return text(
            StatusCode::NOT_FOUND,
            "This account has no billing history yet. Ask your agent for a fresh upgrade link.",
        );
    };
    // L-42: a banned account gets no portal session either — same as the
    // checkout starter, the link refuses before Stripe is involved. An
    // expired ban no longer blocks.
    if banned != 0 && ban_expires.is_none_or(|until| now_ms() / 1000 < until) {
        return text(
            StatusCode::FORBIDDEN,
            "This account is banned and cannot manage billing. Contact support if this is a mistake.",
        );
    }
    let Some(customer) = customer else {
        return text(
            StatusCode::NOT_FOUND,
            "This account has no billing history yet. Ask your agent for a fresh upgrade link.",
        );
    };
    match state.mcp.billing.portal_url(&customer).await {
        Some(Ok(session)) => Redirect::to(&session.url).into_response(),
        _ => text(
            StatusCode::SERVICE_UNAVAILABLE,
            "The billing portal is unavailable right now; try again in a minute.",
        ),
    }
}

/// `GET /billing/done` (spec §4.2): where Stripe returns the payer. Plain
/// text on purpose: the human's next step is with their agent.
async fn billing_done() -> Response {
    text(
        StatusCode::OK,
        "You're upgraded to Outer Pro — go back to your agent. The new limits apply on its next call.",
    )
}

fn text(status: StatusCode, body: &str) -> Response {
    (
        status,
        [("content-type", "text/plain; charset=utf-8")],
        body.to_string(),
    )
        .into_response()
}

/// `POST /api/console/billing/checkout`: the Plan card's Upgrade button.
/// Same live session as the MCP `upgrade` tool, session-authed instead of
/// token-authed. Audited as `upgrade` with client "Console". An account
/// with a live subscription is refused: the Upgrade button only shows for
/// Free accounts, and a second Checkout Session would double-bill, so the
/// UI must send these humans to Manage billing instead. The optional
/// `code` field carries a human-typed promotion code: a usable code
/// replaces the launch coupon on the session, anything else refuses with
/// `invalid_argument` ("That code isn't valid") and no session is minted.
async fn api_console_checkout(
    State(state): State<super::AppState>,
    headers: HeaderMap,
    body: Option<Json<ConsoleCheckoutBody>>,
) -> Response {
    let mcp = &state.mcp;
    let account = match guard(&mcp.auth, &headers).await {
        Ok(account) => account,
        Err(res) => return *res,
    };
    let started = now_ms();
    let now_secs = started / 1000;
    let stored = billing_account(&mcp.pool, &account.id).await;
    let live = stored.as_ref().is_some_and(|row| {
        crate::billing::has_live_subscription(&row.plan, row.subscription.as_deref())
    });
    // L-42: a banned account can never pay its way back — refused and
    // audited before the live-subscription check or any Stripe call. The
    // rule is expiry-aware like every other ban check, so an expired ban
    // stops blocking checkout and portal.
    if stored.as_ref().is_some_and(|row| row.banned_now(now_secs)) {
        record_account_action(
            &mcp.pool,
            &account.id,
            "upgrade",
            "upgrade",
            "error",
            Some("forbidden"),
            started,
        )
        .await;
        return tool_response(&ToolError::forbidden(
            "this account is banned and cannot upgrade; contact support if this is a mistake",
        ));
    }
    if live && mcp.billing.enabled() {
        record_account_action(
            &mcp.pool,
            &account.id,
            "upgrade",
            "upgrade",
            "error",
            Some("invalid_argument"),
            started,
        )
        .await;
        return tool_response(&ToolError::invalid_argument(
            "this account already has an active Pro subscription; use Manage billing to update payment details",
        ));
    }
    let customer = stored.and_then(|row| row.customer);
    let notice = state.legal.checkout_notice();
    let promo_code = body.and_then(|body| body.code.clone());
    // A code guess costs a live Stripe lookup: coded attempts burn the
    // per-account budget (10/hour) before Stripe is involved, uncoded
    // checkouts skip it entirely.
    if promo_code
        .as_deref()
        .is_some_and(|code| !code.trim().is_empty())
    {
        match check_promo_code_limit(&mcp.pool, &account.id).await {
            Ok(()) => {}
            Err(Some(retry_after_s)) => {
                record_account_action(
                    &mcp.pool,
                    &account.id,
                    "upgrade",
                    "upgrade",
                    "error",
                    Some("rate_limited"),
                    started,
                )
                .await;
                return tool_response(
                    &ToolError::rate_limited(
                        format!("too many code attempts; try again in {retry_after_s}s"),
                        retry_after_s,
                    )
                    .with_user(format!(
                        "Too many code attempts. Try again in {retry_after_s}s."
                    )),
                );
            }
            Err(None) => {
                record_account_action(
                    &mcp.pool,
                    &account.id,
                    "upgrade",
                    "upgrade",
                    "error",
                    Some("unavailable"),
                    started,
                )
                .await;
                return tool_response(&ToolError::internal(
                    "checkout is unavailable right now; try again in a minute",
                ));
            }
        }
    }
    match mcp
        .billing
        .checkout_url(
            &account.id,
            &account.email,
            customer.as_deref(),
            notice.as_deref(),
            promo_code.as_deref(),
        )
        .await
    {
        None => {
            record_account_action(
                &mcp.pool,
                &account.id,
                "upgrade",
                "upgrade",
                "error",
                Some("unavailable"),
                started,
            )
            .await;
            tool_response(&ToolError::internal(
                "billing is not enabled on this host yet; every account stays on Free",
            ))
        }
        Some(Err(stripe::CheckoutError::InvalidCode)) => {
            record_account_action(
                &mcp.pool,
                &account.id,
                "upgrade",
                "upgrade",
                "error",
                Some("invalid_argument"),
                started,
            )
            .await;
            tool_response(
                &ToolError::invalid_argument("that code isn't valid; check the code and try again")
                    .with_user("That code isn't valid. Check the code and try again."),
            )
        }
        Some(Err(stripe::CheckoutError::Stripe(err))) => {
            tracing::warn!(account = %account.id, "console checkout: Stripe refused: {err:#}");
            record_account_action(
                &mcp.pool,
                &account.id,
                "upgrade",
                "upgrade",
                "error",
                Some("unavailable"),
                started,
            )
            .await;
            tool_response(&ToolError::internal(
                "checkout is unavailable right now; try again in a minute",
            ))
        }
        Some(Ok(session)) => {
            record_account_action(
                &mcp.pool,
                &account.id,
                "upgrade",
                "upgrade",
                "ok",
                None,
                started,
            )
            .await;
            ok_json(json!({"checkout_url": session.url}))
        }
    }
}

/// The `POST /api/console/billing/checkout` body: just the optional
/// human-typed promotion code. Absent (or empty) means the launch-coupon
/// path, exactly like the button behaved before codes existed.
#[derive(Debug, Deserialize)]
struct ConsoleCheckoutBody {
    code: Option<String>,
}

/// `POST /api/console/billing/portal`: the Plan card's Manage billing
/// button. Same live session as the MCP `manage_billing` tool. Audited as
/// `manage_billing` with client "Console".
async fn api_console_portal(State(state): State<super::AppState>, headers: HeaderMap) -> Response {
    let mcp = &state.mcp;
    let account = match guard(&mcp.auth, &headers).await {
        Ok(account) => account,
        Err(res) => return *res,
    };
    let started = now_ms();
    // Decode the nullable columns as `Option`: sqlx reads a NULL into a
    // bare `String` as "", which would mint a portal session for no
    // customer. The ban check is expiry-aware like every other ban check,
    // so an expired ban stops blocking the portal.
    let row: Option<(Option<String>, i64, Option<i64>)> =
        sqlx::query_as("SELECT stripeCustomerId, banned, banExpires FROM user WHERE id = ?1")
            .bind(&account.id)
            .fetch_optional(&mcp.pool)
            .await
            .ok()
            .flatten();
    // L-42: a banned account gets no portal session — refused and audited
    // before any Stripe call.
    if row.as_ref().is_some_and(|(_, banned, ban_expires)| {
        *banned != 0 && ban_expires.is_none_or(|until| started / 1000 < until)
    }) {
        record_account_action(
            &mcp.pool,
            &account.id,
            "manage_billing",
            "manage_billing",
            "error",
            Some("forbidden"),
            started,
        )
        .await;
        return tool_response(&ToolError::forbidden(
            "this account is banned and cannot manage billing; contact support if this is a mistake",
        ));
    }
    let Some(customer) = row.and_then(|(customer, _, _)| customer) else {
        record_account_action(
            &mcp.pool,
            &account.id,
            "manage_billing",
            "manage_billing",
            "error",
            Some("invalid_argument"),
            started,
        )
        .await;
        return tool_response(&ToolError::invalid_argument(
            "no billing history on this account yet; upgrade to Pro first",
        ));
    };
    match mcp.billing.portal_url(&customer).await {
        None => {
            record_account_action(
                &mcp.pool,
                &account.id,
                "manage_billing",
                "manage_billing",
                "error",
                Some("unavailable"),
                started,
            )
            .await;
            tool_response(&ToolError::internal(
                "billing is not enabled on this host yet; every account stays on Free",
            ))
        }
        Some(Err(err)) => {
            tracing::warn!(account = %account.id, "console portal: Stripe refused: {err:#}");
            record_account_action(
                &mcp.pool,
                &account.id,
                "manage_billing",
                "manage_billing",
                "error",
                Some("unavailable"),
                started,
            )
            .await;
            tool_response(&ToolError::internal(
                "the billing portal is unavailable right now; try again in a minute",
            ))
        }
        Some(Ok(session)) => {
            record_account_action(
                &mcp.pool,
                &account.id,
                "manage_billing",
                "manage_billing",
                "ok",
                None,
                started,
            )
            .await;
            ok_json(json!({"portal_url": session.url}))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::SqlitePool;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use axum::body::Body;
    use axum::extract::Request;
    use tower::ServiceExt as _;

    const SECRET: &str = "whsec_test";

    fn enabled_billing(base: String) -> crate::billing::BillingState {
        crate::billing::BillingState::Enabled {
            client: stripe::StripeClient::new(
                "sk_test_1".to_string(),
                "price_pro".to_string(),
                Some("launch50".to_string()),
            )
            .unwrap()
            .with_base(base),
            webhook_secret: SECRET.to_string(),
            platform_base: "https://outer.now".to_string(),
            sign_key: b"test-sign-key".to_vec(),
        }
    }

    async fn app_state(
        billing: crate::billing::BillingState,
    ) -> (
        super::super::AppState,
        SqlitePool,
        Arc<Mutex<HashMap<String, String>>>,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("webhook.sqlite"))
            .await
            .unwrap();
        std::mem::forget(dir);
        let (config, codes) = crate::auth::test_support::test_config();
        let auth = crate::auth::AuthState {
            pool: pool.clone(),
            config,
        };
        let mcp = crate::mcp::McpState::for_tests(pool.clone(), auth.clone()).with_billing(billing);
        let state = super::super::AppState {
            pool: pool.clone(),
            sync: crate::store::snapshot::StateSync::new("test"),
            auth,
            mcp,
            site: crate::http::site::SiteDir::new(std::path::Path::new("/nonexistent")),
            legal: crate::http::legal::LegalDir::missing(),
        };
        (state, pool, codes)
    }

    async fn seed_user(pool: &SqlitePool) {
        sqlx::query(
            "INSERT INTO user (id, email, stripeCustomerId, lastActiveAt, createdAt, updatedAt) \
             VALUES ('a1', 'a@example.com', 'cus_1', 0, 0, 0)",
        )
        .execute(pool)
        .await
        .unwrap();
    }

    /// A loopback double answering one canned Checkout Session, recording
    /// the raw form so the route test pins the spec params end to end. It
    /// also serves `GET /v1/subscriptions/{id}` from a settable object so
    /// the webhook refetch tests control what is current, and answers
    /// `DELETE /v1/subscriptions/{id}` with a canceled object so the
    /// account-deletion tests prove billing is canceled first. Every POST
    /// path is recorded so the double-checkout test can prove no new
    /// Checkout Session was minted; portal POSTs answer a canned portal
    /// pin the retry-safe cancel, with `delete_fail` (Stripe outage),
    /// `delete_missing` (already-canceled subscription) and per-id
    /// `fail_delete_for` failure modes. `GET /v1/subscriptions?...` serves
    /// settable list pages (second page after `starting_after=`), with a
    /// `fail_list` outage mode, so the delete tests pin the cancel-every-
    /// live-subscription sweep.
    /// One recorded `DELETE /v1/subscriptions/{id}`: the path plus the
    /// idempotency key the client sent.
    type RecordedDelete = (String, Option<String>);
    /// One recorded `POST /v1/refunds`: the path, the idempotency key and
    /// the raw form body.
    type RecordedRefund = (String, Option<String>, String);
    struct FakeStripe {
        base: String,
        body: Arc<Mutex<Option<String>>>,
        posts: Arc<Mutex<Vec<String>>>,
        sub: Arc<Mutex<serde_json::Value>>,
        fail_sub: Arc<Mutex<bool>>,
        deletes: Arc<Mutex<Vec<RecordedDelete>>>,
        delete_fail: Arc<Mutex<bool>>,
        delete_missing: Arc<Mutex<bool>>,
        fail_delete_for: Arc<Mutex<Vec<String>>>,
        list_pages: Arc<Mutex<Vec<serde_json::Value>>>,
        fail_list: Arc<Mutex<bool>>,
        subs: Arc<Mutex<HashMap<String, serde_json::Value>>>,
        invoices: Arc<Mutex<HashMap<String, serde_json::Value>>>,
        refunds: Arc<Mutex<Vec<RecordedRefund>>>,
        fail_refund: Arc<Mutex<bool>>,
        promo_lookups: Arc<Mutex<u64>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for FakeStripe {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    impl FakeStripe {
        async fn start() -> Self {
            Self::start_with(serde_json::json!({
                "id": "sub_1", "customer": "cus_1", "status": "active",
                "cancel_at_period_end": false,
                "items": {"data": [{"price": {"id": "price_pro"}}]},
            }))
            .await
        }

        async fn start_with(sub: serde_json::Value) -> Self {
            use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let seen = Arc::new(Mutex::new(None));
            let body = seen.clone();
            let posts = Arc::new(Mutex::new(Vec::new()));
            let posted = posts.clone();
            let sub = Arc::new(Mutex::new(sub));
            let current = sub.clone();
            let fail_sub = Arc::new(Mutex::new(false));
            let failing = fail_sub.clone();
            let delete_fail = Arc::new(Mutex::new(false));
            let failing_delete = delete_fail.clone();
            let delete_missing = Arc::new(Mutex::new(false));
            let missing_delete = delete_missing.clone();
            let deletes = Arc::new(Mutex::new(Vec::new()));
            let canceled = deletes.clone();
            let fail_delete_for = Arc::new(Mutex::new(Vec::new()));
            let failing_ids = fail_delete_for.clone();
            let list_pages = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
            let pages = list_pages.clone();
            let fail_list = Arc::new(Mutex::new(false));
            let failing_list = fail_list.clone();
            let subs: Arc<Mutex<HashMap<String, serde_json::Value>>> =
                Arc::new(Mutex::new(HashMap::new()));
            let per_sub = subs.clone();
            let invoices: Arc<Mutex<HashMap<String, serde_json::Value>>> =
                Arc::new(Mutex::new(HashMap::new()));
            let pages_by_sub = invoices.clone();
            let refunds: Arc<Mutex<Vec<RecordedRefund>>> = Arc::new(Mutex::new(Vec::new()));
            let refunded = refunds.clone();
            let fail_refund = Arc::new(Mutex::new(false));
            let failing_refund = fail_refund.clone();
            let promo_lookups = Arc::new(Mutex::new(0u64));
            let counted_promos = promo_lookups.clone();
            let task = tokio::spawn(async move {
                loop {
                    let Ok((conn, _)) = listener.accept().await else {
                        return;
                    };
                    let seen = seen.clone();
                    let posted = posted.clone();
                    let current = current.clone();
                    let failing = failing.clone();
                    let failing_delete = failing_delete.clone();
                    let missing_delete = missing_delete.clone();
                    let canceled = canceled.clone();
                    let failing_ids = failing_ids.clone();
                    let pages = pages.clone();
                    let failing_list = failing_list.clone();
                    let per_sub = per_sub.clone();
                    let pages_by_sub = pages_by_sub.clone();
                    let refunded = refunded.clone();
                    let failing_refund = failing_refund.clone();
                    let counted_promos = counted_promos.clone();
                    tokio::spawn(async move {
                        let mut lines = tokio::io::BufReader::new(conn);
                        let mut request_line = String::new();
                        if lines.read_line(&mut request_line).await.is_err() {
                            return;
                        }
                        let mut words = request_line.split_whitespace();
                        let method = words.next().unwrap_or("").to_string();
                        let path = words.next().unwrap_or("").to_string();
                        let mut content_length = 0;
                        let mut idempotency_key = None;
                        loop {
                            let mut line = String::new();
                            if lines.read_line(&mut line).await.is_err() {
                                return;
                            }
                            if line.trim().is_empty() {
                                break;
                            }
                            if let Some((name, value)) = line.split_once(':') {
                                if name.trim().eq_ignore_ascii_case("content-length") {
                                    content_length = value.trim().parse().unwrap_or(0);
                                } else if name.trim().eq_ignore_ascii_case("idempotency-key") {
                                    idempotency_key = Some(value.trim().to_string());
                                }
                            }
                        }
                        let mut raw = vec![0u8; content_length];
                        if lines.read_exact(&mut raw).await.is_err() {
                            return;
                        }
                        // Subscription refetches are GETs with no form body;
                        // only the checkout/portal POSTs are recorded. The
                        // promo switch reads the coupon here: live, so the
                        // starter test pins the couponed checkout end to end.
                        let reply = if method == "GET" && path.starts_with("/v1/promotion_codes") {
                            // Coded checkouts look the code up here: no test
                            // code is ever usable, so the reply is an empty
                            // list and every coded attempt refuses as invalid.
                            *counted_promos.lock().unwrap() += 1;
                            let promos = "{\"object\":\"list\",\"data\":[],\"has_more\":false}";
                            format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{promos}", promos.len())
                        } else if path.starts_with("/v1/coupons/") {
                            let coupon = "{\"id\":\"launch50\",\"object\":\"coupon\",\"valid\":true,\"percent_off\":50,\"duration\":\"forever\"}";
                            format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{coupon}", coupon.len())
                        } else if method == "DELETE" && path.starts_with("/v1/subscriptions/") {
                            canceled
                                .lock()
                                .unwrap()
                                .push((path.clone(), idempotency_key));
                            let id = path.rsplit('/').next().unwrap_or("sub_1");
                            if *failing_delete.lock().unwrap()
                                || failing_ids.lock().unwrap().contains(&id.to_string())
                            {
                                let err = r#"{"error":{"message":"boom"}}"#;
                                format!("HTTP/1.1 500 Internal Server Error\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{err}", err.len())
                            } else if *missing_delete.lock().unwrap() {
                                let err = r#"{"error":{"code":"resource_missing","message":"No such subscription: 'sub_1'","type":"invalid_request_error"}}"#;
                                format!("HTTP/1.1 404 Not Found\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{err}", err.len())
                            } else {
                                let deleted = format!("{{\"id\":\"{id}\",\"object\":\"subscription\",\"status\":\"canceled\"}}");
                                format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{deleted}", deleted.len())
                            }
                        } else if method == "GET" && path.starts_with("/v1/subscriptions?") {
                            if *failing_list.lock().unwrap() {
                                let err = r#"{"error":{"message":"boom"}}"#;
                                format!("HTTP/1.1 500 Internal Server Error\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{err}", err.len())
                            } else {
                                let pages = pages.lock().unwrap();
                                let page = if path.contains("starting_after=") {
                                    pages.get(1)
                                } else {
                                    pages.first()
                                };
                                let body = page.map(|p| p.to_string()).unwrap_or_else(|| {
                                    r#"{"object":"list","data":[],"has_more":false}"#.to_string()
                                });
                                format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
                            }
                        } else if path.starts_with("/v1/subscriptions/") {
                            if *failing.lock().unwrap() {
                                let err = r#"{"error":{"message":"boom"}}"#;
                                format!("HTTP/1.1 500 Internal Server Error\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{err}", err.len())
                            } else {
                                let id = path.rsplit('/').next().unwrap_or_default();
                                let sub = per_sub
                                    .lock()
                                    .unwrap()
                                    .get(id)
                                    .cloned()
                                    .unwrap_or_else(|| current.lock().unwrap().clone())
                                    .to_string();
                                format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{sub}", sub.len())
                            }
                        } else if method == "GET" && path.starts_with("/v1/invoices") {
                            // The duplicate cleanup reads the newest paid
                            // invoice per subscription id; unset ids get a
                            // single paid invoice with a default intent.
                            let query = path.split('?').nth(1).unwrap_or_default();
                            let sub = query.split('&').find_map(|pair| {
                                pair.strip_prefix("subscription=").map(str::to_string)
                            });
                            let page = sub
                                .as_deref()
                                .and_then(|id| pages_by_sub.lock().unwrap().get(id).cloned())
                                .unwrap_or_else(|| {
                                    serde_json::json!({
                                        "object": "list",
                                        "data": [{
                                            "id": "in_default", "object": "invoice",
                                            "customer": "cus_1", "status": "paid",
                                            "payment_intent": "pi_default",
                                        }],
                                        "has_more": false,
                                    })
                                })
                                .to_string();
                            format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{page}", page.len())
                        } else if method == "POST" && path == "/v1/refunds" {
                            refunded.lock().unwrap().push((
                                path.clone(),
                                idempotency_key,
                                String::from_utf8_lossy(&raw).into_owned(),
                            ));
                            if *failing_refund.lock().unwrap() {
                                let err = r#"{"error":{"message":"boom"}}"#;
                                format!("HTTP/1.1 500 Internal Server Error\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{err}", err.len())
                            } else {
                                let refund = "{\"id\":\"re_1\",\"object\":\"refund\",\"status\":\"succeeded\"}";
                                format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{refund}", refund.len())
                            }
                        } else if path.starts_with("/v1/billing_portal/sessions") {
                            posted.lock().unwrap().push(path);
                            *seen.lock().unwrap() =
                                Some(String::from_utf8_lossy(&raw).into_owned());
                            let session = "{\"id\":\"bps_test_9\",\"object\":\"billing_portal.session\",\"url\":\"https://billing.stripe.com/p/session/test_portal_9\"}";
                            format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{session}", session.len())
                        } else {
                            posted.lock().unwrap().push(path);
                            *seen.lock().unwrap() =
                                Some(String::from_utf8_lossy(&raw).into_owned());
                            let session = "{\"id\":\"cs_test_9\",\"object\":\"checkout.session\",\"url\":\"https://checkout.stripe.com/pay/cs_test_9\"}";
                            format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{session}", session.len())
                        };
                        let mut stream = lines.into_inner();
                        let _ = stream.write_all(reply.as_bytes()).await;
                    });
                }
            });
            Self {
                base: format!("http://127.0.0.1:{port}"),
                body,
                posts,
                sub,
                fail_sub,
                deletes,
                delete_fail,
                delete_missing,
                fail_delete_for,
                list_pages,
                fail_list,
                subs,
                invoices,
                refunds,
                fail_refund,
                promo_lookups,
                task,
            }
        }

        fn set_subscription(&self, sub: serde_json::Value) {
            *self.sub.lock().unwrap() = sub;
        }

        fn set_fail(&self, fail: bool) {
            *self.fail_sub.lock().unwrap() = fail;
        }

        fn deletes(&self) -> Vec<RecordedDelete> {
            self.deletes.lock().unwrap().clone()
        }

        fn promo_lookups(&self) -> u64 {
            *self.promo_lookups.lock().unwrap()
        }

        fn set_fail_delete(&self, fail: bool) {
            *self.delete_fail.lock().unwrap() = fail;
        }

        fn set_missing_delete(&self, missing: bool) {
            *self.delete_missing.lock().unwrap() = missing;
        }

        fn set_fail_delete_for(&self, id: &str) {
            self.fail_delete_for.lock().unwrap().push(id.to_string());
        }

        fn set_list_pages(&self, pages: Vec<serde_json::Value>) {
            *self.list_pages.lock().unwrap() = pages;
        }

        fn set_fail_list(&self, fail: bool) {
            *self.fail_list.lock().unwrap() = fail;
        }

        fn set_subscription_for(&self, id: &str, sub: serde_json::Value) {
            self.subs.lock().unwrap().insert(id.to_string(), sub);
        }

        fn set_invoice_page(&self, subscription_id: &str, page: serde_json::Value) {
            self.invoices
                .lock()
                .unwrap()
                .insert(subscription_id.to_string(), page);
        }

        fn refunds(&self) -> Vec<RecordedRefund> {
            self.refunds.lock().unwrap().clone()
        }

        fn set_fail_refund(&self, fail: bool) {
            *self.fail_refund.lock().unwrap() = fail;
        }
    }
    #[tokio::test]
    async fn webhook_applies_payment_failed_and_mails() {
        let fake = FakeStripe::start().await;
        let (state, pool, codes) = app_state(enabled_billing(fake.base.clone())).await;
        seed_user(&pool).await;
        let payload = r#"{"id":"evt_1","type":"invoice.payment_failed","data":{"object":{"id":"in_1","customer":"cus_1","subscription":"sub_1"}}}"#;
        let post = || {
            let fresh = stripe::sign_test_header(
                SECRET,
                payload.as_bytes(),
                chrono::Utc::now().timestamp(),
            );
            Request::post("/webhooks/stripe")
                .header("stripe-signature", fresh)
                .header("content-type", "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap()
        };
        let res = super::super::router(state.clone())
            .oneshot(post())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let (plan, status): (String, Option<String>) =
            sqlx::query_as("SELECT plan, planStatus FROM user WHERE id = 'a1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(plan, "pro");
        assert_eq!(status.as_deref(), Some("past_due"));
        assert!(codes.lock().unwrap().get("a@example.com").is_some());
        // A redelivery is a 200 duplicate with no second row.
        let res = super::super::router(state).oneshot(post()).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM stripe_event WHERE id = 'evt_1'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 1);
    }
    fn subscription_object(cancel_at_period_end: bool) -> serde_json::Value {
        serde_json::json!({
            "id": "sub_1", "customer": "cus_1", "status": "active",
            "cancel_at_period_end": cancel_at_period_end,
            "items": {"data": [{"price": {"id": "price_pro"}}]},
        })
    }

    fn updated_payload(event_id: &str, cancel_at_period_end: bool) -> String {
        format!(
            "{{\"id\":\"{event_id}\",\"type\":\"customer.subscription.updated\",\
             \"data\":{{\"object\":{}}}}}",
            subscription_object(cancel_at_period_end),
        )
    }

    async fn post_signed_webhook(
        state: super::super::AppState,
        payload: &str,
    ) -> axum::response::Response {
        let signature =
            stripe::sign_test_header(SECRET, payload.as_bytes(), chrono::Utc::now().timestamp());
        let req = Request::post("/webhooks/stripe")
            .header("stripe-signature", signature)
            .header("content-type", "application/json")
            .body(Body::from(payload.to_string()))
            .unwrap();
        super::super::router(state).oneshot(req).await.unwrap()
    }

    async fn seed_pro_subscription(pool: &SqlitePool) {
        seed_user(pool).await;
        sqlx::query(
            "UPDATE user SET plan = 'pro', planStatus = 'active', \
             stripeSubscriptionId = 'sub_1' WHERE id = 'a1'",
        )
        .execute(pool)
        .await
        .unwrap();
    }

    async fn plan_status(pool: &SqlitePool) -> (String, Option<String>) {
        sqlx::query_as("SELECT plan, planStatus FROM user WHERE id = 'a1'")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// Stripe does not promise webhook order, so the route applies the live
    /// subscription, not the event payload. Both arrival orders land here:
    /// each delivered event contradicts what the fake currently serves, and
    /// the stored plan follows the fake. Without the refetch both halves
    /// fail, storing the stale payload instead.
    #[tokio::test]
    async fn webhook_applies_current_subscription_not_stale_payload() {
        let fake = FakeStripe::start().await;
        let (state, pool, _) = app_state(enabled_billing(fake.base.clone())).await;
        seed_pro_subscription(&pool).await;
        // The portal cancel already landed, but the delivered event is the
        // older pre-cancel version: the plan must still say `canceled`.
        fake.set_subscription(subscription_object(true));
        let res = post_signed_webhook(state.clone(), &updated_payload("evt_stale_1", false)).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            plan_status(&pool).await,
            ("pro".to_string(), Some("canceled".to_string()))
        );
        // The portal undo already landed, and the older still-flagged event
        // arrives late: the plan stays `active`.
        fake.set_subscription(subscription_object(false));
        let res = post_signed_webhook(state.clone(), &updated_payload("evt_stale_2", true)).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            plan_status(&pool).await,
            ("pro".to_string(), Some("active".to_string()))
        );
    }

    /// A failed refetch 500s with nothing recorded, so Stripe retries; the
    /// plan is untouched and no `stripe_event` row claims the event.
    #[tokio::test]
    async fn webhook_refetch_failure_retries_without_recording() {
        let fake = FakeStripe::start().await;
        let (state, pool, _) = app_state(enabled_billing(fake.base.clone())).await;
        seed_pro_subscription(&pool).await;
        fake.set_fail(true);
        let res = post_signed_webhook(state, &updated_payload("evt_boom", false)).await;
        assert_eq!(res.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            plan_status(&pool).await,
            ("pro".to_string(), Some("active".to_string()))
        );
        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM stripe_event WHERE id = 'evt_boom'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(count, 0);
    }

    fn checkout_payload(event_id: &str, session: serde_json::Value) -> String {
        serde_json::json!({
            "id": event_id, "type": "checkout.session.completed",
            "data": {"object": session},
        })
        .to_string()
    }

    fn checkout_session(
        subscription: Option<&str>,
        mode: &str,
        payment_status: &str,
    ) -> serde_json::Value {
        serde_json::json!({
            "id": "cs_1", "mode": mode, "payment_status": payment_status,
            "client_reference_id": "a1", "metadata": {"account_id": "a1"},
            "customer": "cus_1", "subscription": subscription,
        })
    }

    async fn stored_subscription(pool: &SqlitePool) -> Option<String> {
        sqlx::query_scalar("SELECT stripeSubscriptionId FROM user WHERE id = 'a1'")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// The normal path end to end: Outer's reference, subscription mode, a
    /// paid status and a Pro-priced refetch, so the account goes Pro.
    #[tokio::test]
    async fn webhook_checkout_completed_upgrades_with_pro_price() {
        let fake = FakeStripe::start().await;
        let (state, pool, _) = app_state(enabled_billing(fake.base.clone())).await;
        seed_user(&pool).await;
        let payload = checkout_payload(
            "evt_cs_ok",
            checkout_session(Some("sub_1"), "subscription", "paid"),
        );
        let res = post_signed_webhook(state, &payload).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            plan_status(&pool).await,
            ("pro".to_string(), Some("active".to_string()))
        );
        assert_eq!(stored_subscription(&pool).await.as_deref(), Some("sub_1"));
    }

    /// O-5 end to end: the refetch bills a foreign price — acknowledged
    /// (no retry), but nothing upgrades and no id is stored.
    #[tokio::test]
    async fn webhook_checkout_ignores_a_foreign_price() {
        let fake = FakeStripe::start().await;
        fake.set_subscription(serde_json::json!({
            "id": "sub_9", "customer": "cus_1", "status": "active",
            "items": {"data": [{"price": {"id": "price_other"}}]},
        }));
        let (state, pool, _) = app_state(enabled_billing(fake.base.clone())).await;
        seed_user(&pool).await;
        let payload = checkout_payload(
            "evt_cs_foreign",
            checkout_session(Some("sub_9"), "subscription", "paid"),
        );
        let res = post_signed_webhook(state, &payload).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(plan_status(&pool).await, ("free".to_string(), None));
        assert_eq!(stored_subscription(&pool).await, None);
    }

    /// O-5 end to end: a one-time payment session is acknowledged and
    /// ignored — no refetch, no Pro.
    #[tokio::test]
    async fn webhook_checkout_ignores_payment_mode() {
        let fake = FakeStripe::start().await;
        let (state, pool, _) = app_state(enabled_billing(fake.base.clone())).await;
        seed_user(&pool).await;
        let payload = checkout_payload("evt_cs_pay", checkout_session(None, "payment", "paid"));
        let res = post_signed_webhook(state, &payload).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(plan_status(&pool).await, ("free".to_string(), None));
    }

    /// A failed checkout refetch 500s like the subscription-event path.
    #[tokio::test]
    async fn webhook_checkout_refetch_failure_retries_without_recording() {
        let fake = FakeStripe::start().await;
        let (state, pool, _) = app_state(enabled_billing(fake.base.clone())).await;
        seed_user(&pool).await;
        fake.set_fail(true);
        let payload = checkout_payload(
            "evt_cs_boom",
            checkout_session(Some("sub_1"), "subscription", "paid"),
        );
        let res = post_signed_webhook(state, &payload).await;
        assert_eq!(res.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(plan_status(&pool).await, ("free".to_string(), None));
        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM stripe_event WHERE id = 'evt_cs_boom'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(count, 0);
    }
    /// A live duplicate subscription object with a `created` stamp, for the
    /// keep-the-older rule.
    fn dup_subscription(id: &str, created: i64) -> serde_json::Value {
        serde_json::json!({
            "id": id, "customer": "cus_1", "status": "active",
            "created": created, "cancel_at_period_end": false,
            "items": {"data": [{"price": {"id": "price_pro"}}]},
        })
    }

    /// A one-invoice paid page for a subscription, for the refund half of
    /// the duplicate cleanup.
    fn invoice_page(invoice_id: &str, payment_intent: &str) -> serde_json::Value {
        serde_json::json!({
            "object": "list",
            "data": [{
                "id": invoice_id, "object": "invoice", "customer": "cus_1",
                "status": "paid", "payment_intent": payment_intent,
            }],
            "has_more": false,
        })
    }

    fn subscription_updated_payload(event_id: &str, id: &str) -> String {
        format!(
            "{{\"id\":\"{event_id}\",\"type\":\"customer.subscription.updated\",\
             \"data\":{{\"object\":{{\"id\":\"{id}\",\"customer\":\"cus_1\",\"status\":\"active\"}}}}}}",
        )
    }

    async fn duplicate_audit(pool: &SqlitePool) -> Vec<(String, String, String)> {
        sqlx::query_as(
            "SELECT tool, summary, outcome FROM account_action \
             WHERE user_id = 'a1' AND tool = 'billing_duplicate_cleanup'",
        )
        .fetch_all(pool)
        .await
        .unwrap()
    }

    /// Two concurrent Checkouts while Free both get paid: the first adopts,
    /// the second keeps the stored subscription, cancels the event's one
    /// immediately and refunds its latest paid invoice. The kept side never
    /// sees a Stripe call, the plan stays Pro, and the cleanup is audited.
    /// Redelivering the duplicate event is a 200 duplicate with no new
    /// Stripe calls and no second audit row.
    #[tokio::test]
    async fn webhook_double_checkout_keeps_stored_cancels_and_refunds_newer() {
        let fake = FakeStripe::start().await;
        let (state, pool, _) = app_state(enabled_billing(fake.base.clone())).await;
        seed_user(&pool).await;
        fake.set_subscription_for("sub_old", dup_subscription("sub_old", 100));
        fake.set_subscription_for("sub_new", dup_subscription("sub_new", 200));
        fake.set_invoice_page("sub_new", invoice_page("in_new", "pi_new"));
        let first = checkout_payload(
            "evt_dup_1",
            checkout_session(Some("sub_old"), "subscription", "paid"),
        );
        let res = post_signed_webhook(state.clone(), &first).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(stored_subscription(&pool).await.as_deref(), Some("sub_old"));
        let second = checkout_payload(
            "evt_dup_2",
            checkout_session(Some("sub_new"), "subscription", "paid"),
        );
        let res = post_signed_webhook(state.clone(), &second).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            stored_subscription(&pool).await.as_deref(),
            Some("sub_old"),
            "the kept subscription stays stored"
        );
        assert_eq!(
            plan_status(&pool).await,
            ("pro".to_string(), Some("active".to_string()))
        );
        assert_eq!(
            fake.deletes(),
            vec![(
                "/v1/subscriptions/sub_new".to_string(),
                Some("duplicate-subscription-a1-sub_new".to_string())
            )],
            "exactly one cancel, for the newer duplicate, never the kept one"
        );
        let refunds = fake.refunds();
        assert_eq!(refunds.len(), 1);
        assert_eq!(refunds[0].0, "/v1/refunds");
        assert_eq!(
            refunds[0].1.as_deref(),
            Some("duplicate-subscription-refund-a1-in_new")
        );
        assert!(
            refunds[0].2.contains("payment_intent=pi_new"),
            "{}",
            refunds[0].2
        );
        let audit = duplicate_audit(&pool).await;
        assert_eq!(audit.len(), 1);
        assert_eq!(audit[0].2, "ok");
        assert!(
            audit[0].1.contains("sub_new") && audit[0].1.contains("sub_old"),
            "{}",
            audit[0].1
        );
        // A redelivery answers as a duplicate before any Stripe call.
        let res = post_signed_webhook(state.clone(), &second).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(fake.deletes().len(), 1, "no new cancel on replay");
        assert_eq!(fake.refunds().len(), 1, "no new refund on replay");
        assert_eq!(duplicate_audit(&pool).await.len(), 1);
    }

    /// A true concurrent double checkout resolves `None` on both sides
    /// (the store is empty for both): applied sequentially without
    /// re-resolving, the first adopts and the second fails closed with
    /// nothing recorded instead of overwriting. The retry re-resolves into
    /// the dedup path and cancels+refunds the newer side.
    #[tokio::test]
    async fn webhook_concurrent_double_checkout_second_fails_closed() {
        let fake = FakeStripe::start().await;
        let (state, pool, _) = app_state(enabled_billing(fake.base.clone())).await;
        seed_user(&pool).await;
        fake.set_subscription_for("sub_old", dup_subscription("sub_old", 100));
        fake.set_subscription_for("sub_new", dup_subscription("sub_new", 200));
        fake.set_invoice_page("sub_new", invoice_page("in_new", "pi_new"));
        let now = chrono::Utc::now().timestamp();
        let session_old = checkout_session(Some("sub_old"), "subscription", "paid");
        let session_new = checkout_session(Some("sub_new"), "subscription", "paid");
        let old_obj = state
            .mcp
            .billing
            .retrieve_subscription("sub_old")
            .await
            .expect("billing enabled")
            .expect("fake serves sub_old");
        let new_obj = state
            .mcp
            .billing
            .retrieve_subscription("sub_new")
            .await
            .expect("billing enabled")
            .expect("fake serves sub_new");
        let billing = &state.mcp.billing;
        let c1 = crate::billing::resolve_duplicate_subscription(
            billing,
            &pool,
            "checkout.session.completed",
            &session_old,
            Some(&old_obj),
            now,
        )
        .await
        .unwrap();
        let c2 = crate::billing::resolve_duplicate_subscription(
            billing,
            &pool,
            "checkout.session.completed",
            &session_new,
            Some(&new_obj),
            now,
        )
        .await
        .unwrap();
        assert!(
            c1.is_none() && c2.is_none(),
            "both resolve against the empty store"
        );
        let sender = crate::auth::EmailSender::Capture {
            codes: std::sync::Arc::new(std::sync::Mutex::new(HashMap::new())),
        };
        let ctx = crate::billing::WebhookCtx {
            pool: &pool,
            sender: &sender,
            billing,
            saas: None,
            purge: None,
            apps_domain: "outer.now".to_string(),
            egress: crate::fleet::egress::EgressFirewall::disabled(),
        };
        let outcome = crate::billing::apply_event(
            &ctx,
            "evt_m1_1",
            "checkout.session.completed",
            &session_old,
            Some(&old_obj),
            c1.as_ref(),
            now,
        )
        .await
        .unwrap();
        assert!(matches!(outcome, ApplyOutcome::Applied { .. }));
        // The second event would overwrite the first: it fails instead,
        // recording nothing, so Stripe retries it.
        let err = crate::billing::apply_event(
            &ctx,
            "evt_m1_2",
            "checkout.session.completed",
            &session_new,
            Some(&new_obj),
            c2.as_ref(),
            now,
        )
        .await
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("conflicts with stored subscription"),
            "{err:#}"
        );
        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM stripe_event WHERE id = 'evt_m1_2'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(count, 0, "nothing recorded on failure");
        assert_eq!(stored_subscription(&pool).await.as_deref(), Some("sub_old"));
        // The retry re-resolves against the adopted store and lands the
        // dedup: the newer side canceled+refunded, the kept side adopted.
        let c3 = crate::billing::resolve_duplicate_subscription(
            billing,
            &pool,
            "checkout.session.completed",
            &session_new,
            Some(&new_obj),
            now,
        )
        .await
        .unwrap()
        .expect("retry sees the stored subscription");
        let outcome = crate::billing::apply_event(
            &ctx,
            "evt_m1_2",
            "checkout.session.completed",
            &session_new,
            Some(&new_obj),
            Some(&c3),
            now,
        )
        .await
        .unwrap();
        assert!(matches!(outcome, ApplyOutcome::Applied { .. }));
        assert_eq!(stored_subscription(&pool).await.as_deref(), Some("sub_old"));
        assert_eq!(
            fake.deletes(),
            vec![(
                "/v1/subscriptions/sub_new".to_string(),
                Some("duplicate-subscription-a1-sub_new".to_string())
            )],
        );
        assert_eq!(fake.refunds().len(), 1);
        assert_eq!(duplicate_audit(&pool).await.len(), 1);
    }
    /// When the stored subscription is already dead at Stripe, the new one
    /// is adopted as today: no cancel, no refund, just the decision and its
    /// audit row.
    #[tokio::test]
    async fn webhook_duplicate_adopts_new_when_stored_is_dead() {
        let fake = FakeStripe::start().await;
        let (state, pool, _) = app_state(enabled_billing(fake.base.clone())).await;
        seed_user(&pool).await;
        sqlx::query(
            "UPDATE user SET plan = 'pro', planStatus = 'active', \
             stripeSubscriptionId = 'sub_old' WHERE id = 'a1'",
        )
        .execute(&pool)
        .await
        .unwrap();
        fake.set_subscription_for(
            "sub_old",
            serde_json::json!({
                "id": "sub_old", "customer": "cus_1", "status": "canceled",
                "created": 100,
                "items": {"data": [{"price": {"id": "price_pro"}}]},
            }),
        );
        fake.set_subscription_for("sub_new", dup_subscription("sub_new", 200));
        let res =
            post_signed_webhook(state, &subscription_updated_payload("evt_adopt", "sub_new")).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(stored_subscription(&pool).await.as_deref(), Some("sub_new"));
        assert_eq!(
            plan_status(&pool).await,
            ("pro".to_string(), Some("active".to_string()))
        );
        assert!(fake.deletes().is_empty(), "nothing canceled");
        assert!(fake.refunds().is_empty(), "nothing refunded");
        let audit = duplicate_audit(&pool).await;
        assert_eq!(audit.len(), 1);
        assert!(audit[0].1.contains("sub_new"), "{}", audit[0].1);
    }

    /// When the stored subscription is already ending (a portal cancel at
    /// period end), dedup is skipped: the new subscription is adopted as
    /// today with no cancel and no refund — the old one dies on its own.
    #[tokio::test]
    async fn webhook_duplicate_adopts_new_when_stored_is_ending() {
        let fake = FakeStripe::start().await;
        let (state, pool, _) = app_state(enabled_billing(fake.base.clone())).await;
        seed_user(&pool).await;
        sqlx::query(
            "UPDATE user SET plan = 'pro', planStatus = 'canceled', \
             stripeSubscriptionId = 'sub_old' WHERE id = 'a1'",
        )
        .execute(&pool)
        .await
        .unwrap();
        fake.set_subscription_for(
            "sub_old",
            serde_json::json!({
                "id": "sub_old", "customer": "cus_1", "status": "active",
                "created": 100, "cancel_at_period_end": true,
                "items": {"data": [{"price": {"id": "price_pro"}}]},
            }),
        );
        fake.set_subscription_for("sub_new", dup_subscription("sub_new", 200));
        let res = post_signed_webhook(
            state,
            &subscription_updated_payload("evt_ending", "sub_new"),
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(stored_subscription(&pool).await.as_deref(), Some("sub_new"));
        assert_eq!(
            plan_status(&pool).await,
            ("pro".to_string(), Some("active".to_string()))
        );
        assert!(fake.deletes().is_empty(), "nothing canceled");
        assert!(fake.refunds().is_empty(), "nothing refunded");
        let audit = duplicate_audit(&pool).await;
        assert_eq!(audit.len(), 1);
        assert!(audit[0].1.contains("sub_new"), "{}", audit[0].1);
    }
    /// The stored subscription wins regardless of age: when the duplicate
    /// event names the older subscription, the stored newer one is kept
    /// and the event's older one is canceled and refunded.
    #[tokio::test]
    async fn webhook_duplicate_keeps_stored_regardless_of_age() {
        let fake = FakeStripe::start().await;
        let (state, pool, _) = app_state(enabled_billing(fake.base.clone())).await;
        seed_user(&pool).await;
        fake.set_subscription_for("sub_new", dup_subscription("sub_new", 200));
        fake.set_subscription_for("sub_old", dup_subscription("sub_old", 100));
        fake.set_invoice_page("sub_old", invoice_page("in_old", "pi_old"));
        let res = post_signed_webhook(
            state.clone(),
            &checkout_payload(
                "evt_ooo_1",
                checkout_session(Some("sub_new"), "subscription", "paid"),
            ),
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(stored_subscription(&pool).await.as_deref(), Some("sub_new"));
        let res =
            post_signed_webhook(state, &subscription_updated_payload("evt_ooo_2", "sub_old")).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            stored_subscription(&pool).await.as_deref(),
            Some("sub_new"),
            "the stored subscription wins regardless of age"
        );
        assert_eq!(
            fake.deletes(),
            vec![(
                "/v1/subscriptions/sub_old".to_string(),
                Some("duplicate-subscription-a1-sub_old".to_string())
            )],
        );
        let refunds = fake.refunds();
        assert_eq!(refunds.len(), 1);
        assert!(
            refunds[0].2.contains("payment_intent=pi_old"),
            "{}",
            refunds[0].2
        );
        assert_eq!(duplicate_audit(&pool).await.len(), 1);
    }
    /// A Stripe outage during the refund fails the webhook with nothing
    /// recorded, so Stripe retries; the retry reuses the idempotency keys
    /// and lands the cleanup exactly once.
    #[tokio::test]
    async fn webhook_duplicate_refund_failure_retries_without_recording() {
        let fake = FakeStripe::start().await;
        let (state, pool, _) = app_state(enabled_billing(fake.base.clone())).await;
        seed_user(&pool).await;
        fake.set_subscription_for("sub_old", dup_subscription("sub_old", 100));
        fake.set_subscription_for("sub_new", dup_subscription("sub_new", 200));
        fake.set_invoice_page("sub_new", invoice_page("in_new", "pi_new"));
        let res = post_signed_webhook(
            state.clone(),
            &checkout_payload(
                "evt_rf_1",
                checkout_session(Some("sub_old"), "subscription", "paid"),
            ),
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        fake.set_fail_refund(true);
        let res = post_signed_webhook(
            state.clone(),
            &checkout_payload(
                "evt_rf_2",
                checkout_session(Some("sub_new"), "subscription", "paid"),
            ),
        )
        .await;
        assert_eq!(res.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM stripe_event WHERE id = 'evt_rf_2'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(count, 0, "nothing recorded on failure");
        assert_eq!(stored_subscription(&pool).await.as_deref(), Some("sub_old"));
        assert!(duplicate_audit(&pool).await.is_empty());
        // The retry redelivers the same event id and lands the cleanup.
        fake.set_fail_refund(false);
        let res = post_signed_webhook(
            state,
            &checkout_payload(
                "evt_rf_2",
                checkout_session(Some("sub_new"), "subscription", "paid"),
            ),
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(stored_subscription(&pool).await.as_deref(), Some("sub_old"));
        assert_eq!(duplicate_audit(&pool).await.len(), 1);
        for (_, key) in &fake.deletes() {
            assert_eq!(
                key.as_deref(),
                Some("duplicate-subscription-a1-sub_new"),
                "retried cancels reuse the key"
            );
        }
        for (_, key, _) in &fake.refunds() {
            assert_eq!(
                key.as_deref(),
                Some("duplicate-subscription-refund-a1-in_new"),
                "retried refunds reuse the key"
            );
        }
    }

    /// A foreign-price event for an account that already stores a
    /// subscription is never one side of a duplicate: no cancel, no refund,
    /// no audit row, plan untouched.
    #[tokio::test]
    async fn webhook_duplicate_never_cancels_a_foreign_subscription() {
        let fake = FakeStripe::start().await;
        fake.set_subscription_for(
            "sub_9",
            serde_json::json!({
                "id": "sub_9", "customer": "cus_1", "status": "active",
                "created": 300,
                "items": {"data": [{"price": {"id": "price_other"}}]},
            }),
        );
        let (state, pool, _) = app_state(enabled_billing(fake.base.clone())).await;
        seed_pro_subscription(&pool).await;
        let res =
            post_signed_webhook(state, &subscription_updated_payload("evt_foreign", "sub_9")).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(stored_subscription(&pool).await.as_deref(), Some("sub_1"));
        assert!(fake.deletes().is_empty());
        assert!(fake.refunds().is_empty());
        assert!(duplicate_audit(&pool).await.is_empty());
    }

    #[tokio::test]
    async fn webhook_rejects_a_bad_signature() {
        let (state, _, _) = app_state(enabled_billing("http://127.0.0.1:1".to_string())).await;
        let req = Request::post("/webhooks/stripe")
            .header("stripe-signature", "t=1700000000,v1=00")
            .body(Body::from("{}"))
            .unwrap();
        let res = super::super::router(state).oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn webhook_refuses_cleanly_when_disabled() {
        let billing = crate::billing::BillingState::Disabled {
            platform_base: "https://outer.now".to_string(),
        };
        let (state, _, _) = app_state(billing).await;
        let req = Request::post("/webhooks/stripe")
            .body(Body::from("{}"))
            .unwrap();
        let res = super::super::router(state).oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn checkout_starter_redirects_to_a_fresh_session() {
        let fake = FakeStripe::start().await;
        let (state, pool, _) = app_state(enabled_billing(fake.base.clone())).await;
        seed_user(&pool).await;
        let token = crate::billing::sign_checkout_token(
            b"test-sign-key",
            "a1",
            chrono::Utc::now().timestamp() + 60,
        );
        let req = Request::get(format!("/billing/checkout?t={token}"))
            .body(Body::empty())
            .unwrap();
        let res = super::super::router(state).oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        let location = res
            .headers()
            .get("location")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert_eq!(location, "https://checkout.stripe.com/pay/cs_test_9");
        // The click minted a subscription checkout with tax and the coupon.
        let body = fake.body.lock().unwrap().clone().unwrap();
        assert!(body.contains("mode=subscription"), "{body}");
        assert!(body.contains("automatic_tax%5Benabled%5D=true"), "{body}");
        assert!(
            body.contains("discounts%5B0%5D%5Bcoupon%5D=launch50"),
            "{body}"
        );
        assert!(body.contains("client_reference_id=a1"), "{body}");
        // The stored customer is reused: no second customer record, and no
        // `customer_email` alongside it (Stripe rejects both together).
        assert!(body.contains("customer=cus_1"), "{body}");
        assert!(!body.contains("customer_email"), "{body}");
        // No legal dir in tests: localhost behavior, no custom_text.
        assert!(!body.contains("custom_text"), "{body}");
    }

    #[tokio::test]
    async fn checkout_starter_rejects_bad_tokens() {
        let (state, _, _) = app_state(enabled_billing("http://127.0.0.1:1".to_string())).await;
        let req = Request::get("/billing/checkout?t=nope")
            .body(Body::empty())
            .unwrap();
        let res = super::super::router(state).oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    }

    /// A second checkout for an account with a live subscription must not
    /// mint another Checkout Session (the first subscription keeps billing
    /// and the portal would no longer show it): the starter sends the human
    /// to the Customer Portal instead.
    #[tokio::test]
    async fn second_checkout_for_active_pro_lands_on_portal() {
        let fake = FakeStripe::start().await;
        let (state, pool, _) = app_state(enabled_billing(fake.base.clone())).await;
        seed_pro_subscription(&pool).await;
        let token = crate::billing::sign_checkout_token(
            b"test-sign-key",
            "a1",
            chrono::Utc::now().timestamp() + 60,
        );
        let req = Request::get(format!("/billing/checkout?t={token}"))
            .body(Body::empty())
            .unwrap();
        let res = super::super::router(state).oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        let location = res
            .headers()
            .get("location")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert_eq!(
            location,
            "https://billing.stripe.com/p/session/test_portal_9"
        );
        let posts = fake.posts.lock().unwrap();
        assert!(
            posts
                .iter()
                .any(|path| path == "/v1/billing_portal/sessions"),
            "{posts:?}"
        );
        assert!(
            !posts.iter().any(|path| path == "/v1/checkout/sessions"),
            "{posts:?}"
        );
    }

    /// Typed-code checkouts burn a per-account guess budget (10/hour): the
    /// 11th coded attempt refuses with `rate_limited` before any Stripe
    /// lookup, while an uncoded checkout right after still mints a session.
    #[tokio::test]
    async fn coded_checkouts_are_rate_limited_per_account() {
        let fake = FakeStripe::start().await;
        let (state, pool, _) = app_state(enabled_billing(fake.base.clone())).await;
        seed_user(&pool).await;
        let session = crate::auth::create_session(&pool, "a1").await.unwrap();
        let cookie = format!("__Host-outer_sid={session}");
        let post_checkout = |body: &str| {
            Request::post("/api/console/billing/checkout")
                .header("cookie", &cookie)
                .header("sec-fetch-site", "same-origin")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap()
        };
        for _ in 0..10 {
            let res = super::super::router(state.clone())
                .oneshot(post_checkout(r#"{"code":"EXAMPLE-CODE"}"#))
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        }
        assert_eq!(fake.promo_lookups(), 10);
        let res = super::super::router(state.clone())
            .oneshot(post_checkout(r#"{"code":"EXAMPLE-CODE"}"#))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::TOO_MANY_REQUESTS);
        let body = axum::body::to_bytes(res.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["error"], "rate_limited");
        // The 11th attempt never reached Stripe: still 10 lookups, and no
        // Checkout Session was ever minted for a coded attempt.
        assert_eq!(fake.promo_lookups(), 10);
        assert!(!fake
            .posts
            .lock()
            .unwrap()
            .iter()
            .any(|path| path == "/v1/checkout/sessions"),);
        // An uncoded checkout skips the budget and still mints a session.
        let res = super::super::router(state.clone())
            .oneshot(post_checkout(r#"{}"#))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(
            json["checkout_url"]
                .as_str()
                .is_some_and(|url| url.contains("checkout.stripe.com")),
            "{json}"
        );
    }

    /// The checkout starter burns the same guess budget: 10 coded clicks
    /// refuse as invalid, the 11th answers 429 without a Stripe lookup.
    #[tokio::test]
    async fn starter_coded_checkouts_are_rate_limited() {
        let fake = FakeStripe::start().await;
        let (state, pool, _) = app_state(enabled_billing(fake.base.clone())).await;
        seed_user(&pool).await;
        let token = crate::billing::sign_checkout_token(
            b"test-sign-key",
            "a1",
            chrono::Utc::now().timestamp() + 3600,
        );
        let uri = format!("/billing/checkout?t={token}&code=EXAMPLE-CODE");
        for _ in 0..10 {
            let res = super::super::router(state.clone())
                .oneshot(Request::get(uri.clone()).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        }
        assert_eq!(fake.promo_lookups(), 10);
        let res = super::super::router(state.clone())
            .oneshot(Request::get(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(fake.promo_lookups(), 10);
    }

    /// The portal starter mints a fresh portal session for the stored
    /// customer and redirects to it.
    #[tokio::test]
    async fn portal_starter_redirects_to_a_fresh_session() {
        let fake = FakeStripe::start().await;
        let (state, pool, _) = app_state(enabled_billing(fake.base.clone())).await;
        seed_user(&pool).await;
        let token = crate::billing::sign_portal_token(
            b"test-sign-key",
            "a1",
            chrono::Utc::now().timestamp() + 60,
        );
        let req = Request::get(format!("/billing/portal?t={token}"))
            .body(Body::empty())
            .unwrap();
        let res = super::super::router(state).oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        let location = res
            .headers()
            .get("location")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert_eq!(
            location,
            "https://billing.stripe.com/p/session/test_portal_9"
        );
        let body = fake.body.lock().unwrap().clone().unwrap();
        assert!(body.contains("customer=cus_1"), "{body}");
    }

    /// Bad or expired portal tokens, a checkout token on the portal route,
    /// and an account with no customer all refuse in plain text.
    #[tokio::test]
    async fn portal_starter_refuses_bad_tokens_and_missing_customers() {
        let fake = FakeStripe::start().await;
        let (state, pool, _) = app_state(enabled_billing(fake.base.clone())).await;
        seed_user(&pool).await;
        sqlx::query(
            "INSERT INTO user (id, email, lastActiveAt, createdAt, updatedAt) \
             VALUES ('b1', 'b@example.com', 0, 0, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        let now = chrono::Utc::now().timestamp();
        for token in [
            "nope".to_string(),
            crate::billing::sign_portal_token(b"test-sign-key", "a1", now - 1),
            crate::billing::sign_checkout_token(b"test-sign-key", "a1", now + 60),
        ] {
            let req = Request::get(format!("/billing/portal?t={token}"))
                .body(Body::empty())
                .unwrap();
            let res = super::super::router(state.clone())
                .oneshot(req)
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::BAD_REQUEST, "{token}");
        }
        let token = crate::billing::sign_portal_token(b"test-sign-key", "b1", now + 60);
        let req = Request::get(format!("/billing/portal?t={token}"))
            .body(Body::empty())
            .unwrap();
        let res = super::super::router(state).oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        assert!(
            fake.posts.lock().unwrap().is_empty(),
            "no Stripe call on refusal"
        );
    }

    /// The console Upgrade button for an account with a live subscription
    /// is refused instead of minting a second Checkout Session: the Upgrade
    /// button only shows for non-Pro accounts, and the UI must send these
    /// humans to Manage billing.
    #[tokio::test]
    async fn console_checkout_refuses_a_live_subscription() {
        let fake = FakeStripe::start().await;
        let (state, pool, _) = app_state(enabled_billing(fake.base.clone())).await;
        seed_pro_subscription(&pool).await;
        let id = crate::auth::create_session(&pool, "a1").await.unwrap();
        let req = Request::post("/api/console/billing/checkout")
            .header("content-type", "application/json")
            .header("sec-fetch-site", "same-origin")
            .header("cookie", format!("{}={id}", crate::auth::SESSION_COOKIE))
            .body(Body::from("{}"))
            .unwrap();
        let res = super::super::router(state).oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"], "invalid_argument");
        assert!(
            fake.posts.lock().unwrap().is_empty(),
            "no Checkout Session minted"
        );
    }

    /// The host's `checkout-notice.txt` rides the starter checkout as
    /// `custom_text[submit][message]`, read per request like the legal pages.
    #[tokio::test]
    async fn checkout_starter_sends_the_host_notice_as_custom_text() {
        let fake = FakeStripe::start().await;
        let (mut state, pool, _) = app_state(enabled_billing(fake.base.clone())).await;
        seed_user(&pool).await;
        let legal = tempfile::tempdir().unwrap();
        std::fs::write(
            legal.path().join("checkout-notice.txt"),
            "Seller: Example Sp. z o.o., ul. Przykladowa 1, 00-001 Warszawa\n",
        )
        .unwrap();
        state.legal = crate::http::legal::LegalDir::new(Some(legal.path()));
        let token = crate::billing::sign_checkout_token(
            b"test-sign-key",
            "a1",
            chrono::Utc::now().timestamp() + 60,
        );
        let req = Request::get(format!("/billing/checkout?t={token}"))
            .body(Body::empty())
            .unwrap();
        let res = super::super::router(state).oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        let body = fake.body.lock().unwrap().clone().unwrap();
        assert!(
            body.contains(
                "custom_text%5Bsubmit%5D%5Bmessage%5D=Seller%3A+Example+Sp.+z+o.o.%2C+\
                 ul.+Przykladowa+1%2C+00-001+Warszawa"
            ),
            "{body}"
        );
    }

    /// The console checkout and portal handlers refuse through the same
    /// expiry-aware rule as every other ban check: a live ban blocks, an
    /// expired ban (or no ban) does not.
    #[tokio::test]
    async fn billing_account_ban_expiry_stops_blocking() {
        let (state, pool, _) = app_state(enabled_billing("http://127.0.0.1:1".to_string())).await;
        seed_user(&pool).await;
        let _ = state;
        let now = chrono::Utc::now().timestamp();
        async fn banned_now(pool: &SqlitePool, now: i64) -> bool {
            billing_account(pool, "a1")
                .await
                .expect("seeded user")
                .banned_now(now)
        }
        assert!(!banned_now(&pool, now).await);
        sqlx::query("UPDATE user SET banned = 1, banExpires = NULL WHERE id = 'a1'")
            .execute(&pool)
            .await
            .unwrap();
        assert!(banned_now(&pool, now).await, "a live ban blocks checkout");
        sqlx::query("UPDATE user SET banExpires = ?1 WHERE id = 'a1'")
            .bind(now - 60)
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            !banned_now(&pool, now).await,
            "an expired ban stops blocking"
        );
        sqlx::query("UPDATE user SET banExpires = ?1 WHERE id = 'a1'")
            .bind(now + 3600)
            .execute(&pool)
            .await
            .unwrap();
        assert!(banned_now(&pool, now).await, "a future expiry still blocks");
    }

    async fn seed_banned(pool: &SqlitePool) {
        sqlx::query("UPDATE user SET banned = 1 WHERE id = 'a1'")
            .execute(pool)
            .await
            .unwrap();
    }

    async fn text_body(res: axum::response::Response) -> (StatusCode, String) {
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    /// L-42: the checkout starter refuses a banned account before Stripe
    /// is involved — no Checkout Session is ever minted.
    #[tokio::test]
    async fn checkout_starter_refuses_a_banned_user() {
        let fake = FakeStripe::start().await;
        let (state, pool, _) = app_state(enabled_billing(fake.base.clone())).await;
        seed_user(&pool).await;
        seed_banned(&pool).await;
        let token = crate::billing::sign_checkout_token(
            b"test-sign-key",
            "a1",
            chrono::Utc::now().timestamp() + 60,
        );
        let req = Request::get(format!("/billing/checkout?t={token}"))
            .body(Body::empty())
            .unwrap();
        let res = super::super::router(state).oneshot(req).await.unwrap();
        let (status, body) = text_body(res).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(body.contains("banned"), "{body}");
        assert!(
            fake.posts.lock().unwrap().is_empty(),
            "no Checkout Session minted"
        );
    }

    /// L-42: the console Upgrade button refuses a banned account. The ban
    /// kills the session first (`account_from_session` only resolves
    /// unbanned rows), so the endpoint 401s before the handler's own
    /// banned check — which stays as cover for a ban racing the guard —
    /// and no Checkout Session is ever minted.
    #[tokio::test]
    async fn console_checkout_refuses_a_banned_user() {
        let fake = FakeStripe::start().await;
        let (state, pool, _) = app_state(enabled_billing(fake.base.clone())).await;
        seed_user(&pool).await;
        let id = crate::auth::create_session(&pool, "a1").await.unwrap();
        seed_banned(&pool).await;
        let req = Request::post("/api/console/billing/checkout")
            .header("content-type", "application/json")
            .header("sec-fetch-site", "same-origin")
            .header("cookie", format!("{}={id}", crate::auth::SESSION_COOKIE))
            .body(Body::from("{}"))
            .unwrap();
        let res = super::super::router(state).oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
        assert!(
            fake.posts.lock().unwrap().is_empty(),
            "no Checkout Session minted"
        );
    }

    /// L-42: the portal starter refuses a banned account before Stripe is
    /// involved — no portal session is ever minted.
    #[tokio::test]
    async fn portal_starter_refuses_a_banned_user() {
        let fake = FakeStripe::start().await;
        let (state, pool, _) = app_state(enabled_billing(fake.base.clone())).await;
        seed_user(&pool).await;
        seed_banned(&pool).await;
        let token = crate::billing::sign_portal_token(
            b"test-sign-key",
            "a1",
            chrono::Utc::now().timestamp() + 60,
        );
        let req = Request::get(format!("/billing/portal?t={token}"))
            .body(Body::empty())
            .unwrap();
        let res = super::super::router(state).oneshot(req).await.unwrap();
        let (status, body) = text_body(res).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(body.contains("banned"), "{body}");
        assert!(
            fake.posts.lock().unwrap().is_empty(),
            "no portal session minted"
        );
    }

    /// L-42: the console Manage billing button refuses a banned account.
    /// Same session-first refusal as the Upgrade button: the ban kills
    /// the session, the endpoint 401s, and no portal session is minted.
    #[tokio::test]
    async fn console_portal_refuses_a_banned_user() {
        let fake = FakeStripe::start().await;
        let (state, pool, _) = app_state(enabled_billing(fake.base.clone())).await;
        seed_user(&pool).await;
        let id = crate::auth::create_session(&pool, "a1").await.unwrap();
        seed_banned(&pool).await;
        let req = Request::post("/api/console/billing/portal")
            .header("content-type", "application/json")
            .header("sec-fetch-site", "same-origin")
            .header("cookie", format!("{}={id}", crate::auth::SESSION_COOKIE))
            .body(Body::from("{}"))
            .unwrap();
        let res = super::super::router(state).oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
        assert!(
            fake.posts.lock().unwrap().is_empty(),
            "no portal session minted"
        );
    }

    /// Self-deletion with a live subscription cancels it in Stripe first —
    /// one DELETE carrying the per-subscription idempotency key — then
    /// deletes the account. The customer never keeps billing after the rows
    /// drop.
    #[tokio::test]
    async fn account_delete_cancels_a_live_subscription_then_deletes() {
        let fake = FakeStripe::start().await;
        let (state, pool, _) = app_state(enabled_billing(fake.base.clone())).await;
        seed_pro_subscription(&pool).await;
        let id = crate::auth::create_session(&pool, "a1").await.unwrap();
        let req = Request::post("/api/console/account/delete")
            .header("content-type", "application/json")
            .header("sec-fetch-site", "same-origin")
            .header("cookie", format!("{}={id}", crate::auth::SESSION_COOKIE))
            .body(Body::from(r#"{"confirm":"a@example.com"}"#))
            .unwrap();
        let res = super::super::router(state).oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["deleted"], true);
        assert_eq!(
            fake.deletes(),
            vec![(
                "/v1/subscriptions/sub_1".to_string(),
                Some("delete-account-a1-sub_1".to_string())
            )],
        );
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM user WHERE id = 'a1'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 0);
    }

    /// A Stripe outage fails the delete closed: the account (and its plan
    /// row) is untouched, and the human message says the subscription, not
    /// the database, blocked the delete. A retry reuses the idempotency
    /// key, so it can never double-cancel.
    #[tokio::test]
    async fn account_delete_keeps_the_account_when_stripe_cancel_fails() {
        let fake = FakeStripe::start().await;
        fake.set_fail_delete(true);
        let (state, pool, _) = app_state(enabled_billing(fake.base.clone())).await;
        seed_pro_subscription(&pool).await;
        let id = crate::auth::create_session(&pool, "a1").await.unwrap();
        let req = Request::post("/api/console/account/delete")
            .header("content-type", "application/json")
            .header("sec-fetch-site", "same-origin")
            .header("cookie", format!("{}={id}", crate::auth::SESSION_COOKIE))
            .body(Body::from(r#"{"confirm":"a@example.com"}"#))
            .unwrap();
        let res = super::super::router(state).oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"], "unavailable");
        assert!(
            body["user_message"]
                .as_str()
                .unwrap()
                .contains("couldn't cancel your Pro subscription"),
            "{body}"
        );
        let (count, plan): (i64, String) = sqlx::query_as(
            "SELECT COUNT(*), COALESCE(MAX(plan), 'free') FROM user WHERE id = 'a1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!((count, plan.as_str()), (1, "pro"));
        assert_eq!(fake.deletes().len(), 1, "the cancel was attempted");
    }

    /// An already-canceled (Stripe 404 `resource_missing`) subscription
    /// still deletes: there is nothing left to bill.
    #[tokio::test]
    async fn account_delete_proceeds_when_the_subscription_is_already_gone() {
        let fake = FakeStripe::start().await;
        fake.set_missing_delete(true);
        let (state, pool, _) = app_state(enabled_billing(fake.base.clone())).await;
        seed_pro_subscription(&pool).await;
        let id = crate::auth::create_session(&pool, "a1").await.unwrap();
        let req = Request::post("/api/console/account/delete")
            .header("content-type", "application/json")
            .header("sec-fetch-site", "same-origin")
            .header("cookie", format!("{}={id}", crate::auth::SESSION_COOKIE))
            .body(Body::from(r#"{"confirm":"a@example.com"}"#))
            .unwrap();
        let res = super::super::router(state).oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM user WHERE id = 'a1'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 0);
    }

    /// A pre-#134 second live subscription on the same Stripe customer is
    /// canceled too: the stored id plus everything the customer list still
    /// calls billable each get a DELETE with their own per-subscription
    /// idempotency key, then the account is deleted.
    #[tokio::test]
    async fn account_delete_cancels_every_live_subscription_on_the_customer() {
        let fake = FakeStripe::start().await;
        fake.set_list_pages(vec![serde_json::json!({
            "object": "list",
            "data": [
                {"id": "sub_1", "status": "active"},
                {"id": "sub_2", "status": "past_due"},
                {"id": "sub_gone", "status": "canceled"},
            ],
            "has_more": false,
        })]);
        let (state, pool, _) = app_state(enabled_billing(fake.base.clone())).await;
        seed_pro_subscription(&pool).await;
        let id = crate::auth::create_session(&pool, "a1").await.unwrap();
        let req = Request::post("/api/console/account/delete")
            .header("content-type", "application/json")
            .header("sec-fetch-site", "same-origin")
            .header("cookie", format!("{}={id}", crate::auth::SESSION_COOKIE))
            .body(Body::from(r#"{"confirm":"a@example.com"}"#))
            .unwrap();
        let res = super::super::router(state).oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            fake.deletes(),
            vec![
                (
                    "/v1/subscriptions/sub_1".to_string(),
                    Some("delete-account-a1-sub_1".to_string())
                ),
                (
                    "/v1/subscriptions/sub_2".to_string(),
                    Some("delete-account-a1-sub_2".to_string())
                ),
            ],
        );
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM user WHERE id = 'a1'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 0);
    }

    /// The customer sweep follows `has_more` with `starting_after`: a live
    /// subscription on the second page is canceled like one on the first.
    #[tokio::test]
    async fn account_delete_follows_subscription_list_pages() {
        let fake = FakeStripe::start().await;
        fake.set_list_pages(vec![
            serde_json::json!({
                "object": "list",
                "data": [{"id": "sub_1", "status": "active"}],
                "has_more": true,
            }),
            serde_json::json!({
                "object": "list",
                "data": [{"id": "sub_2", "status": "trialing"}],
                "has_more": false,
            }),
        ]);
        let (state, pool, _) = app_state(enabled_billing(fake.base.clone())).await;
        seed_pro_subscription(&pool).await;
        let id = crate::auth::create_session(&pool, "a1").await.unwrap();
        let req = Request::post("/api/console/account/delete")
            .header("content-type", "application/json")
            .header("sec-fetch-site", "same-origin")
            .header("cookie", format!("{}={id}", crate::auth::SESSION_COOKIE))
            .body(Body::from(r#"{"confirm":"a@example.com"}"#))
            .unwrap();
        let res = super::super::router(state).oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let deletes = fake.deletes();
        assert_eq!(deletes.len(), 2);
        assert!(deletes.contains(&(
            "/v1/subscriptions/sub_1".to_string(),
            Some("delete-account-a1-sub_1".to_string())
        )));
        assert!(deletes.contains(&(
            "/v1/subscriptions/sub_2".to_string(),
            Some("delete-account-a1-sub_2".to_string())
        )));
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM user WHERE id = 'a1'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 0);
    }

    /// One failing cancel fails the delete closed: the first subscription
    /// was canceled, so nothing is deleted and the account stays Pro. The
    /// per-subscription idempotency keys make a retry safe.
    #[tokio::test]
    async fn account_delete_keeps_the_account_when_a_second_cancel_fails() {
        let fake = FakeStripe::start().await;
        fake.set_list_pages(vec![serde_json::json!({
            "object": "list",
            "data": [
                {"id": "sub_1", "status": "active"},
                {"id": "sub_2", "status": "active"},
            ],
            "has_more": false,
        })]);
        fake.set_fail_delete_for("sub_2");
        let (state, pool, _) = app_state(enabled_billing(fake.base.clone())).await;
        seed_pro_subscription(&pool).await;
        let id = crate::auth::create_session(&pool, "a1").await.unwrap();
        let req = Request::post("/api/console/account/delete")
            .header("content-type", "application/json")
            .header("sec-fetch-site", "same-origin")
            .header("cookie", format!("{}={id}", crate::auth::SESSION_COOKIE))
            .body(Body::from(r#"{"confirm":"a@example.com"}"#))
            .unwrap();
        let res = super::super::router(state).oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"], "unavailable");
        assert!(
            body["user_message"]
                .as_str()
                .unwrap()
                .contains("couldn't cancel your Pro subscription"),
            "{body}"
        );
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM user WHERE id = 'a1'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 1, "both cancels were attempted, nothing deleted");
        assert_eq!(fake.deletes().len(), 2);
    }

    /// A failing customer list fails the delete closed like a failing
    /// cancel: nothing is deleted and no cancel is attempted.
    #[tokio::test]
    async fn account_delete_keeps_the_account_when_the_subscription_list_fails() {
        let fake = FakeStripe::start().await;
        fake.set_fail_list(true);
        let (state, pool, _) = app_state(enabled_billing(fake.base.clone())).await;
        seed_pro_subscription(&pool).await;
        let id = crate::auth::create_session(&pool, "a1").await.unwrap();
        let req = Request::post("/api/console/account/delete")
            .header("content-type", "application/json")
            .header("sec-fetch-site", "same-origin")
            .header("cookie", format!("{}={id}", crate::auth::SESSION_COOKIE))
            .body(Body::from(r#"{"confirm":"a@example.com"}"#))
            .unwrap();
        let res = super::super::router(state).oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"], "unavailable");
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM user WHERE id = 'a1'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 1);
        assert!(fake.deletes().is_empty(), "no cancel without the list");
    }

    /// The cancel lands, then Stripe's own `customer.subscription.deleted`
    /// arrives for a user that no longer exists: a recorded 200 no-op, no
    /// resurrected row, and nothing for Stripe to retry.
    #[tokio::test]
    async fn webhook_for_a_deleted_user_is_a_recorded_noop() {
        let fake = FakeStripe::start().await;
        let (state, pool, _) = app_state(enabled_billing(fake.base.clone())).await;
        seed_pro_subscription(&pool).await;
        sqlx::query("DELETE FROM user WHERE id = 'a1'")
            .execute(&pool)
            .await
            .unwrap();
        let payload = serde_json::json!({
            "id": "evt_deleted_after_delete",
            "type": "customer.subscription.deleted",
            "data": {"object": {"id": "sub_1", "customer": "cus_1", "status": "canceled"}},
        })
        .to_string();
        let res = post_signed_webhook(state, &payload).await;
        assert_eq!(res.status(), StatusCode::OK);
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM user WHERE id = 'a1'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 0, "the webhook must not resurrect the user");
        let events: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM stripe_event WHERE id = 'evt_deleted_after_delete'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(events, 1, "recorded, so Stripe does not retry");
    }
}
