//! Account-level domain paths (spec §6, §8.2, §13.1, §14.1): the account
//! summary behind Console → Usage, sign-out of other sessions, and account
//! deletion. One implementation serves the console endpoints
//! ([`crate::http::console::account`]) and the MCP `delete_account` tool, so
//! both delete exactly the same way.
//!
//! Numbers never originate here: plan limits come from the same functions
//! the quota checks use ([`crate::mcp::tools`]), and usage from the same
//! `usage_day` / `usage_month` rows the quota claims update.

use sqlx::SqlitePool;

use crate::auth::{normalize_email, now_ms};
use crate::mcp::{error::ToolError, tools};

/// Console-facing domain error: the §8.3 code plus the human message the
/// UI shows. HTTP status derives from the code in
/// [`crate::http::console::actions::tool_response`], the same envelope every
/// console mutation answers with.
#[derive(Debug)]
pub struct AccountError {
    pub code: &'static str,
    pub message: String,
    pub user_message: String,
}

impl AccountError {
    pub(crate) fn new(code: &'static str, message: String, user_message: String) -> Self {
        Self {
            code,
            message,
            user_message,
        }
    }

    pub fn not_found(message: String) -> Self {
        Self::new("not_found", message.clone(), message)
    }

    pub fn invalid_argument(message: String, user_message: String) -> Self {
        Self::new("invalid_argument", message, user_message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        let message = message.into();
        tracing::warn!(error = %message, "account domain internal error");
        Self::new(
            "internal",
            message,
            "Something broke on our side; try again in a minute.".to_string(),
        )
    }
}

impl From<ToolError> for AccountError {
    fn from(err: ToolError) -> Self {
        let user_message = err
            .user_message
            .clone()
            .unwrap_or_else(|| err.message.clone());
        Self::new(err.code, err.message, user_message)
    }
}

impl From<AccountError> for ToolError {
    fn from(err: AccountError) -> Self {
        Self::new(err.code, err.message).with_user(err.user_message)
    }
}

impl From<crate::auth::AuthError> for AccountError {
    fn from(err: crate::auth::AuthError) -> Self {
        Self::from(ToolError::from_auth(err))
    }
}

impl From<sqlx::Error> for AccountError {
    fn from(err: sqlx::Error) -> Self {
        Self::internal(format!("db: {err}"))
    }
}

/// Insert one `account_action` row inside an existing transaction, returning
/// the insert result so the caller can fail closed (the billing webhook
/// records its duplicate cleanups atomically with the event: a lost audit
/// row must surface as a 500 with nothing recorded, never a silent
/// success). The pool-based [`try_record_account_action`] delegates to this.
pub async fn try_record_account_action_in_tx(
    conn: &mut sqlx::SqliteConnection,
    user_id: &str,
    tool: &str,
    summary: &str,
    outcome: &str,
    error_code: Option<&str>,
    started_ms: i64,
) -> Result<(), sqlx::Error> {
    let summary: String = summary.chars().take(2000).collect();
    sqlx::query(
        "INSERT INTO account_action (id, user_id, tool, summary, outcome, error_code, duration_ms, created_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(user_id)
    .bind(tool)
    .bind(&summary)
    .bind(outcome)
    .bind(error_code)
    .bind(now_ms().saturating_sub(started_ms).max(0))
    .bind(now_ms())
    .execute(&mut *conn)
    .await
    .map(|_| ())
}

/// Insert one `account_action` row, returning the insert result so
/// admin-override paths can fail closed (a lost audit row on an admin act
/// must surface as a 500, never a silent success).
pub async fn try_record_account_action(
    pool: &SqlitePool,
    user_id: &str,
    tool: &str,
    summary: &str,
    outcome: &str,
    error_code: Option<&str>,
    started_ms: i64,
) -> Result<(), sqlx::Error> {
    let mut conn = pool.acquire().await?;
    try_record_account_action_in_tx(
        &mut conn, user_id, tool, summary, outcome, error_code, started_ms,
    )
    .await
}

/// One `account_action` row (migration 0005): the account-level equivalent
/// of an `agent_action` row, with the MCP tool name and client "Console".
/// A failed insert warns and the mutation result stands, like
/// [`crate::mcp::actions::record`].
pub async fn record_account_action(
    pool: &SqlitePool,
    user_id: &str,
    tool: &str,
    summary: &str,
    outcome: &str,
    error_code: Option<&str>,
    started_ms: i64,
) {
    if let Err(err) = try_record_account_action(
        pool, user_id, tool, summary, outcome, error_code, started_ms,
    )
    .await
    {
        tracing::warn!(user = %user_id, tool, error = %format!("{err:#}"), "account_action insert failed");
    }
}

/// UTC month (`usage_month.month`).
pub fn month_utc() -> String {
    chrono::Utc::now().format("%Y-%m").to_string()
}

/// Rollback budget used today by one owned app (same `rollback_day` rows
/// and limit [`tools::ROLLBACKS_PER_DAY`] the rollback quota check uses).
#[derive(Debug, Clone, serde::Serialize)]
pub struct RollbackUsage {
    pub slug: String,
    pub used_today: u64,
    pub limit: u64,
}

/// Everything Console → Usage shows, from the single sources of truth.
#[derive(Debug, Clone, serde::Serialize)]
pub struct AccountSummary {
    pub email: String,
    pub plan: String,
    pub plan_status: Option<String>,
    /// Unix seconds the past-due grace ends (`user.graceUntil`).
    pub grace_until: Option<i64>,
    /// Whether Stripe knows this account (portal available).
    pub has_customer: bool,
    pub member_since: i64,
    pub apps_owned: u64,
    pub apps_limit: u64,
    pub code_changes_today: u64,
    pub code_changes_limit: u64,
    /// Build wall time charged today (ms): native `usage_day` plus hosted
    /// Noite attempts (measured `builder_ms`, else wall-clock `value`),
    /// the same total build-minutes admission enforces.
    pub build_ms_today: u64,
    /// Daily build-minutes cap on the account's plan (spec §3).
    pub build_minutes_limit: u64,
    pub rollbacks: Vec<RollbackUsage>,
    pub rollback_limit: u64,
    /// This month's proxy counts (`usage_month`); zero when nothing was
    /// tracked yet. The soft cap emails but never pauses (spec §3).
    pub requests_month: u64,
    /// Soft monthly request cap on the account's plan (spec §3).
    pub requests_limit: u64,
    /// Peak same-window hosted storage (`d1_bytes + r2_bytes` gauges) this
    /// month, or the native `usage_month` peak when larger. Never sums
    /// gauges across windows. See
    /// [`crate::limits::hosted_storage_peak_on_month`].
    pub storage_peak_bytes: u64,
    /// Native-only month egress. The Noite feed carries no egress kind
    /// (upstream gap), so hosted apps contribute nothing here rather than
    /// a fabricated estimate.
    pub egress_bytes_month: u64,
    pub resets_at: String,
}

/// The account summary: plan from [`tools::plan_of`], usage from
/// `usage_day` / `usage_month`, limits from the quota functions.
pub async fn account_summary(
    pool: &SqlitePool,
    account_id: &str,
) -> Result<AccountSummary, AccountError> {
    #[derive(sqlx::FromRow)]
    struct SummaryRow {
        email: String,
        plan: String,
        #[sqlx(rename = "planStatus")]
        plan_status: Option<String>,
        #[sqlx(rename = "graceUntil")]
        grace_until: Option<i64>,
        #[sqlx(rename = "stripeCustomerId")]
        stripe_customer: Option<String>,
        #[sqlx(rename = "createdAt")]
        member_since: i64,
    }
    let row: Option<SummaryRow> = sqlx::query_as(
        "SELECT email, plan, planStatus, graceUntil, stripeCustomerId, createdAt FROM user WHERE id = ?1",
    )
    .bind(account_id)
    .fetch_optional(pool)
    .await?;
    let Some(SummaryRow {
        email,
        plan,
        plan_status,
        grace_until,
        stripe_customer,
        member_since,
    }) = row
    else {
        return Err(AccountError::not_found("no such account".to_string()));
    };
    // One instant feeds the day, month and freshness window so a midnight
    // or month crossing between queries cannot split the totals.
    let now = chrono::Utc::now();
    let month_key = now.format("%Y-%m").to_string();
    let apps_owned = tools::apps_owned(pool, account_id).await?;
    let code_changes_today = tools::changes_used_today(pool, account_id).await?;
    let build_ms_today = crate::limits::build_ms_used_total_today(pool, account_id)
        .await
        .map_err(|err| AccountError::internal(format!("build usage read failed: {err:#}")))?;
    let month: Option<(i64, i64, i64)> = sqlx::query_as(
        "SELECT requests, storage_peak_bytes, egress_bytes FROM usage_month WHERE userId = ?1 AND month = ?2",
    )
    .bind(account_id)
    .bind(&month_key)
    .fetch_optional(pool)
    .await?;
    let owned: Vec<(String, String)> =
        sqlx::query_as("SELECT id, slug FROM app WHERE owner_id = ?1 ORDER BY slug")
            .bind(account_id)
            .fetch_all(pool)
            .await?;
    let mut rollbacks = Vec::with_capacity(owned.len());
    for (app_id, slug) in &owned {
        let used: Option<i64> =
            sqlx::query_scalar("SELECT count FROM rollback_day WHERE app_id = ?1 AND day = ?2")
                .bind(app_id)
                .bind(tools::today_utc())
                .fetch_optional(pool)
                .await?;
        rollbacks.push(RollbackUsage {
            slug: slug.clone(),
            used_today: used.unwrap_or(0).max(0) as u64,
            limit: tools::ROLLBACKS_PER_DAY,
        });
    }
    let (requests_month, storage_peak_bytes, egress_bytes_month) = month
        .map(|(r, s, e)| (r.max(0) as u64, s.max(0) as u64, e.max(0) as u64))
        .unwrap_or_default();
    let hosted_requests = crate::platform::usage::requests_month_by_owner(pool, &month_key)
        .await
        .map_err(|err| AccountError::internal(format!("hosted usage read failed: {err:#}")))?
        .get(account_id)
        .copied()
        .unwrap_or(0);
    let hosted_storage_peak =
        crate::limits::hosted_storage_peak_on_month(pool, account_id, &month_key)
            .await
            .map_err(|err| {
                AccountError::internal(format!("hosted storage read failed: {err:#}"))
            })?;

    Ok(AccountSummary {
        email,
        apps_owned,
        apps_limit: tools::app_limit(&plan),
        code_changes_today,
        code_changes_limit: tools::change_limit(&plan),
        build_ms_today,
        build_minutes_limit: crate::limits::build_minutes_limit(&plan),
        rollbacks,
        rollback_limit: tools::ROLLBACKS_PER_DAY,
        requests_month: requests_month + hosted_requests,
        requests_limit: crate::limits::requests_cap(&plan),
        storage_peak_bytes: storage_peak_bytes.max(hosted_storage_peak),
        egress_bytes_month,
        resets_at: tools::resets_at_utc(),
        plan,
        plan_status,
        grace_until,
        has_customer: stripe_customer.is_some(),
        member_since,
    })
}

/// Sign out every web session except the current one. Returns how many
/// sessions were deleted; the current session row is untouched.
pub async fn sign_out_others(
    pool: &SqlitePool,
    account_id: &str,
    current_session_hash: &str,
) -> Result<u64, AccountError> {
    let result = sqlx::query("DELETE FROM session WHERE userId = ?1 AND token != ?2")
        .bind(account_id)
        .bind(current_session_hash)
        .execute(pool)
        .await?;
    Ok(result.rows_affected())
}

/// What `delete_account` needs beyond the pool: the same pieces the MCP
/// `delete_app` tool builds its [`crate::apps::delete::DeleteDeps`] from,
/// plus the per-app locks that serialize a deletion against deploys,
/// rollbacks and wakes, plus billing so a live Stripe subscription is
/// canceled before any row is dropped.
pub struct DeleteAccountDeps<'a> {
    pub pool: &'a SqlitePool,
    pub store: &'a crate::store::Store,
    pub locks: &'a crate::mcp::AppLocks,
    pub rollback_locks: &'a crate::mcp::RollbackLocks,
    pub delete_cfg: &'a crate::apps::delete::DeleteConfig,
    pub billing: &'a crate::billing::BillingState,
    pub sender: &'a crate::auth::EmailSender,
    pub mcp_url: &'a str,
    pub issuer: &'a str,
    pub unsub_key: &'a [u8],
    /// Hosted backend for `platform = 'noite'` apps (see
    /// [`crate::apps::delete::DeleteDeps`]).
    pub noite: Option<&'a crate::platform::NoitePlatform>,
}

/// What a finished account deletion hands back.
#[derive(Debug)]
pub struct DeleteAccountOutput {
    pub email: String,
    pub deleted_apps: Vec<String>,
    pub transferred_apps: Vec<TransferredApp>,
    pub signed_out_sessions: u64,
}

/// One owned app that survived its owner's deletion: the oldest
/// account-holding, unbanned collaborator inherited it instead.
#[derive(Debug, Clone, serde::Serialize)]
pub struct TransferredApp {
    pub slug: String,
    pub heir_email: String,
}

/// Fail-closed answer when the pre-delete billing cancel (list or cancel)
/// fails: nothing was deleted, and the human message says the subscription,
/// not the database, blocked the delete.
fn cancel_failed(message: String) -> AccountError {
    AccountError::new(
        "unavailable",
        message,
        "We couldn't cancel your Pro subscription, so the account wasn't deleted. Try again or contact support.".to_string(),
    )
}

/// A deletion step failed after the subscription was already canceled
/// (`canceled_any`): answer the retry-safe message instead of the generic
/// internal error. The cancel's per-subscription idempotency keys make a
/// second attempt free — the subscription is never canceled twice and the
/// customer is not charged again. Anything but an internal error, or no
/// cancel at all, passes through untouched.
fn failed_after_cancel(canceled_any: bool, err: AccountError) -> AccountError {
    if canceled_any && err.code == "internal" {
        AccountError::new(
            "unavailable",
            err.message,
            "Your Pro subscription was canceled, but deleting the account didn't finish. Try again to complete it; you won't be charged again.".to_string(),
        )
    } else {
        err
    }
}

/// Cancel every live subscription on an account before it stops billing the
/// customer: the stored `stripeSubscriptionId` plus everything still
/// billable on the account's Stripe customer (older accounts can hold a
/// second live subscription from before Outer stored exactly one). No
/// refund — same policy as account deletion. Returns the canceled ids, or
/// the first failure message: account deletion fails closed on it (nothing
/// deleted), while a ban still applies and surfaces it as a retry warning.
/// `key_prefix` namespaces the per-account-subscription idempotency keys a
/// retried call reuses (`delete-account`, `ban-account`), so Stripe never
/// cancels twice. Disabled billing (localhost dev) answers `None` per id:
/// nothing to cancel against.
pub async fn cancel_all_live_subscriptions(
    billing: &crate::billing::BillingState,
    account_id: &str,
    subscription: Option<&str>,
    customer: Option<&str>,
    key_prefix: &str,
) -> Result<Vec<String>, String> {
    let stored = subscription.filter(|s| !s.is_empty());
    let customer = customer.filter(|c| !c.is_empty());
    if stored.is_none() && customer.is_none() {
        return Ok(Vec::new());
    }
    let mut sub_ids: Vec<String> = stored.map(str::to_string).into_iter().collect();
    if let Some(customer) = customer {
        match billing.list_subscriptions(customer).await {
            None => {}
            Some(Err(err)) => {
                return Err(format!("stripe list {customer} failed: {err:#}"));
            }
            Some(Ok(mut listed)) => {
                listed.retain(|id| !sub_ids.contains(id));
                sub_ids.append(&mut listed);
            }
        }
    }
    let mut canceled = Vec::new();
    for sub in &sub_ids {
        let key = format!("{key_prefix}-{account_id}-{sub}");
        match billing.cancel_subscription(sub, &key).await {
            Some(Err(err)) => {
                return Err(format!("stripe cancel {sub} failed: {err:#}"));
            }
            // An already-canceled or already-missing subscription is `Ok`:
            // there is nothing left to bill.
            Some(Ok(_)) => canceled.push(sub.clone()),
            None => {}
        }
    }
    Ok(canceled)
}

/// Delete the account (spec §8.2 `delete_account`): `confirm` must equal
/// the account email exactly (normalized like every email comparison).
/// Every live Stripe subscription on the account's customer is canceled
/// first — the stored one plus anything else still billable — before any
/// row is dropped: the customer must never keep billing after the account
/// is gone. A failed list or cancel refuses the delete with nothing deleted
/// (an already canceled or already missing subscription still counts as
/// canceled, so a retry is safe). Cancellation is immediate with no
/// automatic refund. A later deletion step that fails after a successful
/// cancel answers with the retry-safe "was canceled, but didn't finish"
/// message instead of the generic internal error.
/// Deletes owned apps through the SAME [`crate::apps::delete::delete_app`]
/// path the MCP tool uses (fleet stopped, bucket prefixes wiped, rows
/// dropped — freed slugs are claimable again immediately), leaves apps the
/// account only collaborates on (`app_collaborator.userId` goes NULL), then
/// deletes the sessions, usage rows and the user row (API keys, OAuth grants
/// and tokens cascade).
/// The `account_action` row for the deletion itself is written first and
/// survives, since it carries no foreign key.
/// An owned app with a collaborator who holds a live, unbanned account is
/// not deleted: ownership passes to the oldest such collaborator (same
/// oldest-first order as [`crate::collaborators::list`]: `added_at`,
/// `rowid` breaking ties for same-millisecond invites) under the same
/// per-app locks the deletion holds, in one transaction that also drops
/// the heir's own collaborator row and bumps the notify token generation.
/// Other collaborators stay. When the heir is over their plan's app limit
/// afterwards, the transferred app — never the heir's own apps — stops
/// and loses its Pro extras through the same row changes the grace-sweep
/// downgrade makes, and the heir gets an email saying so.
/// The heir the transfer found: their account id and email. The plan is
/// re-read after the move, never trusted from the lookup.
struct Heir {
    id: String,
    email: String,
}

/// How many times a deletion looks for an heir when the chosen one goes
/// stale between the lookup and the transfer transaction.
const HEIR_ATTEMPTS: usize = 3;

/// The oldest collaborator who can inherit `app_id`: linked to a live,
/// unbanned account that is not the deleted owner. Pending invites
/// (`userId` NULL) can never inherit, so invite-only apps delete exactly
/// like apps with no collaborators at all. Banned means the same here as
/// everywhere else (`banned` set with no expiry, or an unexpired one).
async fn heir_for_app(
    pool: &SqlitePool,
    app_id: &str,
    owner_id: &str,
) -> Result<Option<Heir>, sqlx::Error> {
    let now = chrono::Utc::now().timestamp();
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT u.id, u.email FROM app_collaborator AS c \
          JOIN user AS u ON u.id = c.userId \
          WHERE c.app_id = ?1 AND c.userId IS NOT NULL AND c.userId != ?2 \
          AND (u.banned = 0 OR (u.banExpires IS NOT NULL AND u.banExpires <= ?3)) \
          ORDER BY c.added_at ASC, c.rowid ASC LIMIT 1",
    )
    .bind(app_id)
    .bind(owner_id)
    .bind(now)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(id, email)| Heir { id, email }))
}

/// Move `slug` to `heir` and drop the heir's own collaborator row, in one
/// `BEGIN IMMEDIATE` transaction: the fleet cannot serve a half-moved app
/// because the caller holds the deploy, rollback and wake locks across the
/// call, and every row lands or rolls back together. The audit row and the
/// heir email go out after the commit. Returns `Ok(None)` when the heir
/// stopped being eligible inside the transaction (banned or unlinked
/// since the lookup): the caller then looks for the next heir.
async fn transfer_app_to_heir(
    deps: &DeleteAccountDeps<'_>,
    owner_email: &str,
    app_id: &str,
    slug: &str,
    heir: &Heir,
) -> Result<Option<TransferredApp>, AccountError> {
    let mut conn = deps.pool.acquire().await?;
    sqlx::query("BEGIN IMMEDIATE").execute(&mut *conn).await?;
    let moved = async {
        let now = chrono::Utc::now().timestamp();
        let now_ms = chrono::Utc::now().timestamp_millis();
        let live: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM app_collaborator AS c \
              JOIN user AS u ON u.id = c.userId \
              WHERE c.app_id = ?1 AND c.userId = ?2 \
              AND (u.banned = 0 OR (u.banExpires IS NOT NULL AND u.banExpires <= ?3)) \
              LIMIT 1",
        )
        .bind(app_id)
        .bind(&heir.id)
        .bind(now)
        .fetch_optional(&mut *conn)
        .await?;
        if live.is_none() {
            return Ok::<bool, sqlx::Error>(false);
        }
        sqlx::query("UPDATE app SET owner_id = ?1 WHERE id = ?2")
            .bind(&heir.id)
            .bind(app_id)
            .execute(&mut *conn)
            .await?;
        // New owner from now on; already-charged usage rows keep the owner
        // they were charged to. The owner sync sets the heir's owner-start
        // cutoff at this instant (millisecond precision, inside this
        // transaction): hosted usage windows starting before it are
        // skipped by the feed consumer, never charged to the heir (see
        // `platform::usage`).
        crate::platform::usage::sync_project_owner_conn(&mut conn, app_id, now_ms, true).await?;
        sqlx::query("DELETE FROM app_collaborator WHERE app_id = ?1 AND userId = ?2")
            .bind(app_id)
            .bind(&heir.id)
            .execute(&mut *conn)
            .await?;
        sqlx::query("UPDATE app SET notify_token_gen = notify_token_gen + 1 WHERE id = ?1")
            .bind(app_id)
            .execute(&mut *conn)
            .await?;
        // A new owner is a policy generation: the hosted reconcile updates
        // outer.owner, applies the heir's plan and records its hosts.
        crate::platform::policy::mark_app(&mut conn, app_id, false, now * 1000).await?;
        Ok::<bool, sqlx::Error>(true)
    }
    .await;
    match moved {
        Ok(true) => {
            sqlx::query("COMMIT").execute(&mut *conn).await?;
        }
        Ok(false) => {
            let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
            return Ok(None);
        }
        Err(err) => {
            let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
            return Err(AccountError::internal(format!(
                "transferring {slug:?} to {} failed: {err:#}",
                heir.email
            )));
        }
    }
    record_account_action(
        deps.pool,
        &heir.id,
        "transfer_app_owner",
        &format!(
            "transfer_app_owner {slug} from {owner_email} to {}",
            heir.email
        ),
        "ok",
        None,
        now_ms(),
    )
    .await;
    // Over the heir's app limit, the transferred app parks: `stopped` with
    // the same downgrade stamps the grace-sweep downgrade writes (so the
    // retention flow treats it like any other over-limit stop), custom
    // hostnames dropped and public visibility back to unlisted. The heir's
    // own apps are never touched. The plan is re-read here: it may have
    // changed since the heir lookup.
    let owned: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM app WHERE owner_id = ?1")
        .bind(&heir.id)
        .fetch_optional(deps.pool)
        .await?
        .unwrap_or(0);
    let plan: Option<String> = sqlx::query_scalar("SELECT plan FROM user WHERE id = ?1")
        .bind(&heir.id)
        .fetch_optional(deps.pool)
        .await?
        .flatten();
    let plan = plan.unwrap_or_else(|| "free".to_string());
    let now_secs = chrono::Utc::now().timestamp();
    let now_ms = now_secs * 1000;
    let over = owned.max(0) as u64 > crate::limits::app_limit(&plan);
    let free = plan != "pro";
    let (visibility, platform): (Option<String>, String) =
        sqlx::query_as("SELECT visibility, platform FROM app WHERE id = ?1")
            .bind(app_id)
            .fetch_optional(deps.pool)
            .await?
            .unwrap_or((None, "native".to_string()));
    if over {
        sqlx::query(
            "UPDATE app SET desired_state = 'stopped', \
              downgraded_stopped_at = CASE WHEN desired_state = 'running' THEN ?1 \
                                           ELSE downgraded_stopped_at END, \
              downgrade_purge_warned_at = CASE WHEN desired_state = 'running' THEN NULL \
                                               ELSE downgrade_purge_warned_at END, \
              last_activity_at = ?2 WHERE id = ?3",
        )
        .bind(now_secs)
        .bind(now_ms)
        .bind(app_id)
        .execute(deps.pool)
        .await?;
    }
    if free && visibility.as_deref() == Some(crate::apps::Visibility::Public.as_str()) {
        let _ = crate::apps::set_visibility(
            deps.pool,
            app_id,
            crate::apps::Visibility::Unlisted,
            "free",
        )
        .await;
    }
    if platform == "noite" {
        // No local fleet, cache or Cloudflare claim exists for a hosted
        // app: only the durable policy intent (domains demoted when the new
        // owner is Free, Free limits, suspended state when over the cap)
        // travels, and the edge denies while it is pending.
        crate::platform::policy::mark_pool(deps.pool, app_id, free, now_ms).await?;
    }
    let stopped = over;
    let subject = format!("You now own {slug} on Outer");
    let text = if stopped {
        format!(
             "The owner's account was deleted, so ownership of {slug} on Outer passed to you as the oldest collaborator with an active account. The app stopped because you are over your plan's app limit — your own apps are untouched. Free it up or upgrade, then restart it. Ask your agent to connect to {}.",
             deps.mcp_url
         )
    } else {
        format!(
             "The owner's account was deleted, so ownership of {slug} on Outer passed to you as the oldest collaborator with an active account. Ask your agent to connect to {}.",
             deps.mcp_url
         )
    };
    let alert_ctx = crate::alerts::Ctx {
        pool: deps.pool,
        sender: deps.sender,
        issuer: deps.issuer,
        key: deps.unsub_key,
    };
    match crate::alerts::send_managed(
        &alert_ctx,
        crate::alerts::ManagedMail {
            to: &heir.email,
            user_id: Some(&heir.id),
            scope: crate::alerts::SCOPE_COLLABORATION,
            subject,
            body: text,
            why: "You get this because collaboration notices are on for your account.",
            manage: None,
            extra_headers: Vec::new(),
            from: None,
            debounce: None,
            now: now_ms,
        },
    )
    .await
    {
        crate::alerts::SendOutcome::Sent | crate::alerts::SendOutcome::Suppressed => {}
        crate::alerts::SendOutcome::Failed => {
            tracing::warn!(app = %slug, email = %heir.email, "ownership transfer email failed");
        }
    }
    Ok(Some(TransferredApp {
        slug: slug.to_string(),
        heir_email: heir.email.clone(),
    }))
}

pub async fn delete_account(
    deps: &DeleteAccountDeps<'_>,
    account_id: &str,
    confirm: &str,
) -> Result<DeleteAccountOutput, AccountError> {
    let row: Option<(String, String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT id, email, stripeSubscriptionId, stripeCustomerId FROM user WHERE id = ?1",
    )
    .bind(account_id)
    .fetch_optional(deps.pool)
    .await?;
    let Some((id, email, subscription, customer)) = row else {
        return Err(AccountError::not_found("no such account".to_string()));
    };
    if normalize_email(confirm) != normalize_email(&email) {
        return Err(AccountError::invalid_argument(
            format!("confirm {confirm:?} does not match the account email"),
            "To delete your account, type your email address exactly.".to_string(),
        ));
    }
    let owned: Vec<(String, String)> =
        sqlx::query_as("SELECT id, slug FROM app WHERE owner_id = ?1 ORDER BY slug")
            .bind(&id)
            .fetch_all(deps.pool)
            .await?;
    // Preflight before canceling billing or deleting anything: an app with no
    // heir that is under migration retention or an open incident must refuse
    // the whole account deletion, not leave a half-deleted account. An app
    // with an heir is transferred below and is not a destructive purge.
    for (app_id, slug) in &owned {
        if heir_for_app(deps.pool, app_id, &id).await?.is_some() {
            continue;
        }
        if let Err(err) = crate::apps::lifecycle::precheck_purge(deps.pool, app_id, slug).await {
            return Err(AccountError::internal(format!(
                "cannot delete the account: app {slug:?} is held ({err})"
            )));
        }
    }
    // Cancel every live subscription before any row is dropped (see
    // `cancel_all_live_subscriptions`): a failed list or any failed cancel
    // refuses the delete with nothing deleted. An empty list is success —
    // the customer genuinely bills nothing.
    let canceled = cancel_all_live_subscriptions(
        deps.billing,
        account_id,
        subscription.as_deref(),
        customer.as_deref(),
        "delete-account",
    )
    .await
    .map_err(cancel_failed)?;
    let canceled_any = !canceled.is_empty();
    let mut deleted_apps = Vec::with_capacity(owned.len());
    let mut transferred_apps = Vec::new();
    for (app_id, slug) in &owned {
        let rollback = deps.rollback_locks.lock(app_id).await;
        let deploy = deps.locks.app_lock(app_id).lock_owned().await;
        let wake_key = deps.locks.wake_lock(slug);
        let wake = wake_key.lock_owned().await;
        // An app with an heir survives: it moves to the oldest live,
        // unbanned collaborator instead of deleting. Anything without an
        // heir (no collaborators, or invites only) deletes as before. An heir
        // that went stale inside the transfer transaction answers `Ok(None)`:
        // look again so the next eligible collaborator inherits (the lookup
        // no longer returns the stale one). Bounded, then the app deletes.
        let mut transferred = None;
        for _ in 0..HEIR_ATTEMPTS {
            let heir = heir_for_app(deps.pool, app_id, &id).await.map_err(|err| {
                failed_after_cancel(
                    canceled_any,
                    AccountError::internal(format!(
                        "looking up collaborators for {slug:?} failed: {err:#}"
                    )),
                )
            })?;
            let Some(heir) = heir else { break };
            match transfer_app_to_heir(deps, &email, app_id, slug, &heir).await {
                Ok(Some(moved)) => {
                    transferred = Some(moved);
                    break;
                }
                Ok(None) => {}
                Err(err) => return Err(failed_after_cancel(canceled_any, err)),
            }
        }
        if let Some(moved) = transferred {
            transferred_apps.push(moved);
            continue;
        }
        let app_deps = crate::apps::delete::DeleteDeps {
            pool: deps.pool,
            store: deps.store,
            noite: deps.noite,
        };
        let locks = crate::apps::delete::DeleteLocks {
            deploy: &deploy,
            rollback: Some(&rollback),
            wake: Some(&wake),
        };
        match crate::apps::delete::delete_app(&app_deps, deps.delete_cfg, slug, slug, locks).await {
            Ok(_) => deleted_apps.push(slug.clone()),
            Err(crate::apps::delete::DeleteError::NotFound(_)) => {}
            Err(crate::apps::delete::DeleteError::Refused(err)) => {
                return Err(failed_after_cancel(
                    canceled_any,
                    AccountError::internal(format!("refusing to delete owned app {slug:?}: {err}")),
                ));
            }
            Err(crate::apps::delete::DeleteError::ConfirmMismatch(_, _)) => {
                return Err(failed_after_cancel(
                    canceled_any,
                    AccountError::internal(format!(
                        "refusing to delete owned app {slug:?}: internal confirm mismatch"
                    )),
                ));
            }
            Err(crate::apps::delete::DeleteError::Internal(err)) => {
                return Err(failed_after_cancel(
                    canceled_any,
                    AccountError::internal(format!("deleting owned app {slug:?} failed: {err:#}")),
                ));
            }
        }
    }
    // An app created mid-deletion (after the snapshot above) would survive
    // the user delete below as an ownerless row: refuse instead, so a retry
    // sees it and handles it.
    let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM app WHERE owner_id = ?1")
        .bind(&id)
        .fetch_optional(deps.pool)
        .await?
        .unwrap_or(0);
    if remaining > 0 {
        return Err(failed_after_cancel(
            canceled_any,
            AccountError::internal(format!(
                "refusing to delete the account with {remaining} owned app(s) left"
            )),
        ));
    }
    let sessions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM session WHERE userId = ?1")
        .bind(&id)
        .fetch_optional(deps.pool)
        .await?
        .unwrap_or(0);
    record_account_action(
        deps.pool,
        &id,
        "delete_account",
        &format!(
            "delete_account {} ({} deleted, {} transferred app(s))",
            email,
            deleted_apps.len(),
            transferred_apps.len()
        ),
        "ok",
        None,
        now_ms(),
    )
    .await;
    sqlx::query("DELETE FROM session WHERE userId = ?1")
        .bind(&id)
        .execute(deps.pool)
        .await?;
    sqlx::query("DELETE FROM usage_day WHERE userId = ?1")
        .bind(&id)
        .execute(deps.pool)
        .await?;
    sqlx::query("DELETE FROM usage_month WHERE userId = ?1")
        .bind(&id)
        .execute(deps.pool)
        .await?;
    // Account deletion is the only path that forgets metering: app deletion
    // and transfer keep the charge with the owner who consumed it. Nothing
    // here retains the departing owner: the transferred app's registry row
    // already names the heir plus their owner-start cutoff, and the feed
    // consumer skips windows starting before that cutoff, so no erased (or
    // never-delivered) pre-transfer record is re-created under the heir.
    sqlx::query("DELETE FROM app_usage_record WHERE owner_id = ?1")
        .bind(&id)
        .execute(deps.pool)
        .await?;
    sqlx::query("DELETE FROM noite_project_owner WHERE owner_id = ?1")
        .bind(&id)
        .execute(deps.pool)
        .await?;
    sqlx::query("DELETE FROM verification WHERE identifier = ?1")
        .bind(normalize_email(&email))
        .execute(deps.pool)
        .await?;
    // Collaborator rows survive the user delete below (`ON DELETE SET
    // NULL`) and silently drop out of `recipients()`: bump every app this
    // account touches (by id or email) so any copied token goes stale with
    // the account instead of staying valid.
    let touched: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT app_id FROM app_collaborator WHERE userId = ?1 OR email = ?2",
    )
    .bind(&id)
    .bind(normalize_email(&email))
    .fetch_all(deps.pool)
    .await?;
    for app_id in &touched {
        crate::notify::bump_token_gen(deps.pool, app_id)
            .await
            .map_err(|err| {
                failed_after_cancel(
                    canceled_any,
                    AccountError::internal(format!("rotating notify tokens failed: {err:#}")),
                )
            })?;
    }
    sqlx::query("DELETE FROM user WHERE id = ?1")
        .bind(&id)
        .execute(deps.pool)
        .await?;
    Ok(DeleteAccountOutput {
        email,
        deleted_apps,
        transferred_apps,
        signed_out_sessions: sessions.max(0) as u64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A failure after a successful cancel answers the retry-safe message,
    /// not the generic internal error: the idempotency keys make a second
    /// attempt free.
    #[test]
    fn failed_after_cancel_rewrites_internal_errors() {
        let err = failed_after_cancel(true, AccountError::internal("boom".to_string()));
        assert_eq!(err.code, "unavailable");
        assert!(
            err.user_message
                .contains("was canceled, but deleting the account didn't finish"),
            "{}",
            err.user_message
        );
        assert!(
            err.user_message.contains("won't be charged again"),
            "{}",
            err.user_message
        );
    }

    /// No cancel, no rewrite: the generic internal error stands.
    #[test]
    fn failed_after_cancel_passes_through_without_a_cancel() {
        let err = failed_after_cancel(false, AccountError::internal("boom".to_string()));
        assert_eq!(err.code, "internal");
    }

    /// A non-internal error is never a "didn't finish": it passes through
    /// even when a cancel ran first.
    #[test]
    fn failed_after_cancel_passes_through_non_internal_errors() {
        let err = failed_after_cancel(
            true,
            AccountError::invalid_argument("bad".to_string(), "Bad.".to_string()),
        );
        assert_eq!(err.code, "invalid_argument");
        assert_eq!(err.user_message, "Bad.");
    }
}
