//! The admin moderation domain (spec §15.3 + §13 `admin_stats`).
//!
//! The single implementation behind the console Admin endpoints (and the
//! future MCP `admin_*` tools, which do not exist yet): the queue, review,
//! suspend/restore, ban and stats queries below own every SQL statement, so
//! no second copy may grow elsewhere. Endpoints add the guard, the fleet
//! side-effects and the audit rows; this module only reads and writes the
//! database.
//!
//! Queue semantics: a gate block stays queued while it is its app's latest
//! gate check (a newer check supersedes it — the gate re-checked the new
//! text, so the old row is history, not work). The check carries Noite's
//! attempt id as its deploy id: hosted deploys never write local rows.
//! Held/suspended apps and unreviewed non-gate checks (crawl/report stages)
//! list alongside.
//!
//! Beta validation signals (spec §1.3) ride inside [`Stats::beta`].
//!
//! One honest limitation: `visitor_day` counts every distinct hashed IP per
//! UTC day, owner included — the database cannot tell the owner apart from
//! a visitor, so `shared_week1` is an upper bound.
//!
//! `shared_week1` reads the first seven days of `visitor_day`, which
//! the local metrics prune keeps past retention for exactly this
//! reason. Apps created before that exemption existed (2026-11-06) may have
//! lost the rows under the Free 24 h retention and then read as not shared;
//! Pro apps kept 30 days, so theirs are complete.

use serde::Serialize;
use sqlx::SqlitePool;
use std::cmp::Reverse;

use crate::mcp::error::ToolError;

fn parse_json_or_null(raw: Option<String>) -> serde_json::Value {
    raw.and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or(serde_json::Value::Null)
}

/// One unreviewed gate block with its app (`queue`): the check id, app,
/// owner, sha, findings, scores and stamp. The check row carries Noite's
/// attempt id as its deploy id; the queue keys on the check id.
type BlockedRow = (
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    i64,
);
/// One gate check reviewed by id: check, app, sha, verdict, slug.
type ReviewRow = (String, String, Option<String>, Option<String>, String);
/// The latest check context for a held/suspended app (`queue`).
type CheckRow = (Option<String>, Option<String>, Option<String>, Option<i64>);
/// One unreviewed non-gate check (`queue`).
type FlaggedRow = (
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    Option<String>,
    i64,
);

/// One actionable row on the moderation queue.
#[derive(Debug, Clone, Serialize)]
pub struct QueueItem {
    /// `blocked_deploy` | `held_app` | `suspended_app` | `flagged_check`.
    pub kind: String,
    /// The gate check id, app id or check id, matching `kind`.
    pub id: String,
    pub app_id: String,
    pub app_slug: String,
    pub owner_email: Option<String>,
    pub sha: Option<String>,
    pub reason: Option<String>,
    pub findings: serde_json::Value,
    pub scores: serde_json::Value,
    /// Who already looked (`deny` leaves the block in place).
    pub reviewed_by: Option<String>,
    pub reviewed_at: Option<i64>,
    pub created_at: i64,
}

/// The moderation queue: the latest blocked deploy per app, every
/// held/suspended app, and every unreviewed non-gate check, newest first.
pub async fn queue(pool: &SqlitePool) -> anyhow::Result<Vec<QueueItem>> {
    let mut items = Vec::new();
    // Gate blocks no newer gate check supersedes. The check rows carry
    // Noite's attempt id, so hosted blocks queue exactly like native ones
    // did — without any local deploy row.
    let blocked: Vec<BlockedRow> = sqlx::query_as(
        "SELECT c.id, c.app_id, a.slug, u.email, c.sha, \
                c.findings, c.scores, c.created_at \
         FROM moderation_check c \
         JOIN app a ON a.id = c.app_id \
         JOIN user u ON u.id = a.owner_id \
         WHERE c.stage = 'gate' AND c.verdict = 'blocked' AND c.reviewed_by IS NULL \
           AND NOT EXISTS (SELECT 1 FROM moderation_check newer \
                           WHERE newer.app_id = c.app_id AND newer.stage = 'gate' \
                             AND (newer.created_at, newer.rowid) > (c.created_at, c.rowid)) \
         ORDER BY c.created_at DESC",
    )
    .fetch_all(pool)
    .await?;
    for (id, app_id, slug, email, sha, findings, scores, created_at) in blocked {
        items.push(QueueItem {
            kind: "blocked_deploy".to_string(),
            id,
            app_id,
            app_slug: slug,
            owner_email: Some(email),
            sha,
            reason: Some("blocked".to_string()),
            findings: parse_json_or_null(findings),
            scores: parse_json_or_null(scores),
            reviewed_by: None,
            reviewed_at: None,
            created_at,
        });
    }
    // Held and suspended apps, with their latest check (any stage) for
    // context when one exists.
    let held: Vec<(String, String, String, Option<String>, i64)> = sqlx::query_as(
        "SELECT a.id, a.slug, a.moderation_state, u.email, a.created_at \
         FROM app a JOIN user u ON u.id = a.owner_id \
         WHERE a.moderation_state != 'ok' ORDER BY a.created_at DESC",
    )
    .fetch_all(pool)
    .await?;
    for (app_id, slug, state, email, created_at) in held {
        let check: Option<CheckRow> = sqlx::query_as(
            "SELECT findings, scores, reviewed_by, reviewed_at FROM moderation_check \
                 WHERE app_id = ?1 ORDER BY created_at DESC LIMIT 1",
        )
        .bind(&app_id)
        .fetch_optional(pool)
        .await?;
        let (findings, scores, reviewed_by, reviewed_at) =
            check.unwrap_or((None, None, None, None));
        items.push(QueueItem {
            kind: if state == "suspended" {
                "suspended_app".to_string()
            } else {
                "held_app".to_string()
            },
            id: app_id.clone(),
            app_id,
            app_slug: slug,
            owner_email: email,
            sha: None,
            reason: Some(state),
            findings: parse_json_or_null(findings),
            scores: parse_json_or_null(scores),
            reviewed_by,
            reviewed_at,
            created_at,
        });
    }
    // Unreviewed crawl/report checks: the after-live stages have no deploy
    // row of their own, so they queue on their own id.
    let flagged: Vec<FlaggedRow> = sqlx::query_as(
        "SELECT c.id, c.app_id, c.sha, c.findings, c.scores, a.slug, u.email, c.created_at \
         FROM moderation_check c \
         JOIN app a ON a.id = c.app_id JOIN user u ON u.id = a.owner_id \
         WHERE c.reviewed_by IS NULL AND c.stage != 'gate' AND c.verdict NOT IN ('pass', 'error') ORDER BY c.created_at DESC",
    )
    .fetch_all(pool)
    .await?;
    for (id, app_id, sha, findings, scores, slug, email, created_at) in flagged {
        items.push(QueueItem {
            kind: "flagged_check".to_string(),
            id,
            app_id,
            app_slug: slug,
            owner_email: email,
            sha,
            reason: None,
            findings: parse_json_or_null(findings),
            scores: parse_json_or_null(scores),
            reviewed_by: None,
            reviewed_at: None,
            created_at,
        });
    }
    items.sort_by_key(|item| Reverse(item.created_at));
    Ok(items)
}

/// What is being reviewed: a blocked deploy (by deploy id) or a held app
/// (by slug). `allow` on a deploy clears that app's chunk hashes and asks
/// the caller to redeploy the blocked sha; on an app it lifts the hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewKind {
    Deploy,
    App,
}

/// Allow the publish/hold to lift, or deny it (the block stays, recorded).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Allow,
    Deny,
}

/// The decision's database effects. `redeploy` + `sha` tell the caller to
/// run the blocked sha again through the shared deploy machinery.
#[derive(Debug, Clone)]
pub struct ReviewApplied {
    pub app_id: String,
    pub app_slug: String,
    pub sha: Option<String>,
    pub redeploy: bool,
}

pub async fn apply_review(
    pool: &SqlitePool,
    kind: ReviewKind,
    id: &str,
    verdict: Verdict,
    reviewer: &str,
    now: i64,
) -> Result<ReviewApplied, ToolError> {
    match kind {
        ReviewKind::Deploy => {
            // The queue keys blocked deploys by gate check id; the check
            // carries Noite's attempt id, never a local deploy row.
            let row: Option<ReviewRow> = sqlx::query_as(
                "SELECT c.id, c.app_id, c.sha, c.verdict, a.slug \
                 FROM moderation_check c JOIN app a ON a.id = c.app_id \
                 WHERE c.id = ?1 AND c.stage = 'gate'",
            )
            .bind(id)
            .fetch_optional(pool)
            .await
            .map_err(|err| ToolError::internal(format!("review lookup failed: {err:#}")))?;
            let Some((check_id, app_id, sha, verdict_word, slug)) = row else {
                return Err(ToolError::not_found(format!("no blocked deploy {id:?}")));
            };
            if verdict_word.as_deref() != Some("blocked") {
                return Err(ToolError::invalid_argument(format!(
                    "check {check_id:?} is {}, only blocked deploys can be reviewed",
                    verdict_word.as_deref().unwrap_or("undecided"),
                )));
            }
            if verdict == Verdict::Allow {
                // Cleared chunks skip the gate, so the redeploy below lands
                // instead of blocking on the same text again.
                sqlx::query(
                    "UPDATE moderation_text SET verdict = 'allowed', checked_at = ?1 \
                     WHERE app_id = ?2",
                )
                .bind(now)
                .bind(&app_id)
                .execute(pool)
                .await
                .map_err(|err| ToolError::internal(format!("review update failed: {err:#}")))?;
            }
            sqlx::query(
                "UPDATE moderation_check SET reviewed_by = ?1, reviewed_at = ?2 \
                 WHERE id = ?3",
            )
            .bind(reviewer)
            .bind(now)
            .bind(&check_id)
            .execute(pool)
            .await
            .map_err(|err| ToolError::internal(format!("review update failed: {err:#}")))?;
            Ok(ReviewApplied {
                app_id,
                app_slug: slug,
                sha,
                redeploy: verdict == Verdict::Allow,
            })
        }
        ReviewKind::App => {
            let row: Option<(String, String, String)> =
                sqlx::query_as("SELECT id, slug, moderation_state FROM app WHERE slug = ?1")
                    .bind(id)
                    .fetch_optional(pool)
                    .await
                    .map_err(|err| ToolError::internal(format!("review lookup failed: {err:#}")))?;
            let Some((app_id, slug, _state)) = row else {
                return Err(ToolError::not_found(format!("no app {id:?}")));
            };
            if verdict == Verdict::Allow {
                let rows = sqlx::query("UPDATE app SET moderation_state = 'ok' WHERE id = ?1")
                    .bind(&app_id)
                    .execute(pool)
                    .await
                    .map_err(|err| ToolError::internal(format!("review update failed: {err:#}")))?
                    .rows_affected();
                if rows > 0 {
                    crate::platform::policy::mark_pool_best_effort(
                        pool,
                        &app_id,
                        false,
                        crate::apps::now_ms(),
                    )
                    .await;
                }
            }
            sqlx::query(
                "UPDATE moderation_check SET reviewed_by = ?1, reviewed_at = ?2 \
                 WHERE app_id = ?3 AND reviewed_by IS NULL",
            )
            .bind(reviewer)
            .bind(now)
            .bind(&app_id)
            .execute(pool)
            .await
            .map_err(|err| ToolError::internal(format!("review update failed: {err:#}")))?;
            Ok(ReviewApplied {
                app_id,
                app_slug: slug,
                sha: None,
                redeploy: false,
            })
        }
    }
}

/// Flip an app's moderation state (`suspended` or back to `ok`). The caller
/// stops the fleet and purges the edge on suspend; the wake sweep already
/// skips non-`ok` apps, so restore needs nothing else.
pub async fn set_moderation_state(
    pool: &SqlitePool,
    slug: &str,
    state: &str,
) -> Result<(String, String), ToolError> {
    if state != "suspended" && state != "ok" {
        return Err(ToolError::invalid_argument(format!(
            "state must be suspended or ok, got {state:?}"
        )));
    }
    let done = sqlx::query("UPDATE app SET moderation_state = ?1 WHERE slug = ?2")
        .bind(state)
        .bind(slug)
        .execute(pool)
        .await
        .map_err(|err| ToolError::internal(format!("moderation update failed: {err:#}")))?;
    if done.rows_affected() == 0 {
        return Err(ToolError::not_found(format!("no app {slug:?}")));
    }
    let app_id: String = sqlx::query_scalar("SELECT id FROM app WHERE slug = ?1")
        .bind(slug)
        .fetch_one(pool)
        .await
        .map_err(|err| ToolError::internal(format!("moderation lookup failed: {err:#}")))?;
    // The local state is authoritative for the edge; the hosted state
    // reconcile is durable even if this best-effort mark is lost.
    crate::platform::policy::mark_pool_best_effort(pool, &app_id, false, crate::apps::now_ms())
        .await;
    Ok((app_id, slug.to_string()))
}

/// The outcome of a ban: whose apps the caller must stop, and what happened
/// to billing.
#[derive(Debug, Clone)]
pub struct BanOutcome {
    pub user_id: String,
    pub email: String,
    pub app_slugs: Vec<String>,
    /// Live Stripe subscriptions canceled with the ban (same no-refund
    /// policy as account deletion).
    pub canceled_subscriptions: Vec<String>,
    /// When Stripe failed: the ban still applied, and the admin must retry
    /// the ban to cancel again (idempotent per-subscription keys). Carried
    /// to the admin in the response and the audit row.
    pub billing_warning: Option<String>,
}

/// Ban an account (spec §15.3): sign-in and sessions already refuse banned
/// rows, so the ban flips the flag and parks every owned app as `stopped`.
/// The caller stops the live fleets; restore is per-app plus clearing the
/// flag elsewhere (no self-serve unban here).
///
/// A ban is an operator stop, not a plan downgrade: the update clears the
/// downgrade stamps, so a later checkout cannot restart the apps (see
/// `billing::set_pro`), the stopped page shows the operator text, and the
/// day-30 retention never purges a banned owner's evidence.
pub async fn ban_account(
    pool: &SqlitePool,
    billing: &crate::billing::BillingState,
    email_or_id: &str,
    reason: &str,
) -> Result<BanOutcome, ToolError> {
    let reason = reason.trim();
    if reason.is_empty() {
        return Err(ToolError::invalid_argument(
            "a ban reason is required".to_string(),
        ));
    }
    let reason: String = reason.chars().take(500).collect();
    let row: Option<(String, String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT id, email, stripeSubscriptionId, stripeCustomerId FROM user \
         WHERE email = ?1 OR id = ?1",
    )
    .bind(email_or_id)
    .fetch_optional(pool)
    .await
    .map_err(|err| ToolError::internal(format!("ban lookup failed: {err:#}")))?;
    let Some((user_id, email, subscription, customer)) = row else {
        return Err(ToolError::not_found(format!("no account {email_or_id:?}")));
    };
    // One transaction: the ban flag and the app parking land together, so a
    // failure mid-ban cannot leave a banned account still serving or a
    // stopped account that can sign back in.
    let mut tx = pool
        .begin()
        .await
        .map_err(|err| ToolError::internal(format!("ban update failed: {err:#}")))?;
    sqlx::query("UPDATE user SET banned = 1, banReason = ?1, banExpires = NULL WHERE id = ?2")
        .bind(&reason)
        .bind(&user_id)
        .execute(&mut *tx)
        .await
        .map_err(|err| ToolError::internal(format!("ban update failed: {err:#}")))?;
    let slugs: Vec<(String,)> =
        sqlx::query_as("SELECT slug FROM app WHERE owner_id = ?1 ORDER BY slug")
            .bind(&user_id)
            .fetch_all(&mut *tx)
            .await
            .map_err(|err| ToolError::internal(format!("ban lookup failed: {err:#}")))?;
    let app_slugs: Vec<String> = slugs.into_iter().map(|(slug,)| slug).collect();
    sqlx::query(
        "UPDATE app SET desired_state = 'stopped', downgraded_stopped_at = NULL, \
         downgrade_purge_warned_at = NULL WHERE owner_id = ?1",
    )
    .bind(&user_id)
    .execute(&mut *tx)
    .await
    .map_err(|err| ToolError::internal(format!("ban update failed: {err:#}")))?;
    crate::platform::policy::mark_owner(&mut tx, &user_id, false, crate::apps::now_ms())
        .await
        .map_err(|err| ToolError::internal(format!("ban policy update failed: {err:#}")))?;
    tx.commit()
        .await
        .map_err(|err| ToolError::internal(format!("ban update failed: {err:#}")))?;
    // A banned payer must stop billing now: cancel every live subscription
    // through the same path as account deletion (no refund), after the ban
    // commit. The ban is a safety action and still applies when Stripe
    // fails: the warning tells the admin to retry the ban, which retries
    // the cancel through the idempotent per-subscription keys.
    let (canceled_subscriptions, billing_warning) =
        match crate::accounts::cancel_all_live_subscriptions(
            billing,
            &user_id,
            subscription.as_deref(),
            customer.as_deref(),
            "ban-account",
        )
        .await
        {
            Ok(canceled) => (canceled, None),
            Err(message) => (
                Vec::new(),
                Some(format!(
                    "the ban is applied but live billing was not canceled ({message}); \
                     retry the ban to cancel again"
                )),
            ),
        };
    Ok(BanOutcome {
        user_id,
        email,
        app_slugs,
        canceled_subscriptions,
        billing_warning,
    })
}

/// The outcome of an unban: whose sign-in works again.
#[derive(Debug, Clone)]
pub struct UnbanOutcome {
    pub user_id: String,
    pub email: String,
}

/// Unban an account (spec §15.3): clear the flag so sign-in and sessions
/// work again. Owned apps stay parked as `stopped` (the ban's operator
/// stop): the admin restores each app through the existing per-app restore
/// path after reviewing it — an unbanned account must not silently resume
/// serving. Requires a reason so the audit row says why.
pub async fn unban_account(
    pool: &SqlitePool,
    email_or_id: &str,
    reason: &str,
) -> Result<UnbanOutcome, ToolError> {
    let reason: String = reason.trim().chars().take(500).collect();
    if reason.is_empty() {
        return Err(ToolError::invalid_argument(
            "an unban reason is required".to_string(),
        ));
    }
    let row: Option<(String, String, i64)> =
        sqlx::query_as("SELECT id, email, banned FROM user WHERE email = ?1 OR id = ?1")
            .bind(email_or_id)
            .fetch_optional(pool)
            .await
            .map_err(|err| ToolError::internal(format!("unban lookup failed: {err:#}")))?;
    let Some((user_id, email, banned)) = row else {
        return Err(ToolError::not_found(format!("no account {email_or_id:?}")));
    };
    if banned == 0 {
        return Err(ToolError::invalid_argument(format!(
            "account {email:?} is not banned"
        )));
    }
    sqlx::query("UPDATE user SET banned = 0, banReason = NULL WHERE id = ?1")
        .bind(&user_id)
        .execute(pool)
        .await
        .map_err(|err| ToolError::internal(format!("unban update failed: {err:#}")))?;
    Ok(UnbanOutcome { user_id, email })
}

/// One plan row of the overview.
#[derive(Debug, Clone, Serialize)]
pub struct PlanCount {
    pub plan: String,
    pub accounts: i64,
}

/// The `admin_stats` overview (spec §13): accounts, fleets,
/// build-duration percentiles from hosted usage records, the moderation
/// queue depth, this UTC month's email sends against the Cloudflare plan
/// cap (L-22), and the spec §1.3 beta validation signals in `beta`.
#[derive(Debug, Clone, Serialize)]
pub struct Stats {
    pub accounts_total: i64,
    pub accounts_by_plan: Vec<PlanCount>,
    pub apps_total: i64,
    pub apps_awake: i64,
    pub apps_asleep: i64,
    pub apps_held: i64,
    pub apps_suspended: i64,
    /// Latest-per-app unreviewed gate blocks (the queue's deploy arm).
    pub blocked_deploys: i64,
    pub unreviewed_checks: i64,
    /// Build duration percentiles over the trailing 7 days of hosted
    /// `build_ms` usage records (measured builder time when present, else
    /// wall time), or `None` with no builds. The local `deploy` table is
    /// gone: per-deploy counts, failure rates and attempt signals have no
    /// hosted source and are not reported.
    pub deploy_p50_ms_7d: Option<i64>,
    pub deploy_p95_ms_7d: Option<i64>,
    pub beta: BetaSignals,
    pub email: EmailBudget,
}

/// This UTC month's email sends against the Cloudflare plan cap (L-22): the
/// same count the ops sweep alerts on at 80 % and 95 %. Admins watch it on
/// the admin stats view; the sender refuses past `cap` with a
/// retry-next-month message.
#[derive(Debug, Clone, Serialize)]
pub struct EmailBudget {
    pub month: String,
    pub sent: u64,
    pub cap: u64,
}
/// numerator/denominator for one §1.3 signal. `pct` is 0.0 when `of == 0`.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Rate {
    pub met: i64,
    pub of: i64,
    pub pct: f64,
}

/// The spec §1.3 validation signals, measured from the tables the beta
/// already writes. Windows that have not elapsed are excluded from the
/// denominator so a fresh sign-up cannot depress the rate. Deploy-derived
/// signals (first success, build failures, attempts) are gone with the
/// local `deploy` table; what remains reads `visitor_day`, `usage_day`
/// and the `user` plan.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct BetaSignals {
    pub shared_week1: Rate,
    pub return_week2: Rate,
    pub launch_price: Rate,
}

fn rate(met: i64, of: i64) -> Rate {
    Rate {
        met,
        of,
        pct: if of == 0 {
            0.0
        } else {
            100.0 * met as f64 / of as f64
        },
    }
}

async fn count(pool: &SqlitePool, sql: &'static str) -> anyhow::Result<i64> {
    let (n,): (i64,) = sqlx::query_as(sql).fetch_one(pool).await?;
    Ok(n)
}

pub async fn stats(pool: &SqlitePool, now: i64) -> anyhow::Result<Stats> {
    let accounts_total = count(pool, "SELECT COUNT(*) FROM user").await?;
    let plans: Vec<(String, i64)> =
        sqlx::query_as("SELECT plan, COUNT(*) FROM user GROUP BY plan ORDER BY plan")
            .fetch_all(pool)
            .await?;
    let apps_total = count(pool, "SELECT COUNT(*) FROM app").await?;
    let apps_awake = count(pool, "SELECT COUNT(*) FROM app WHERE asleep_since IS NULL").await?;
    let apps_asleep = apps_total - apps_awake;
    let apps_held = count(
        pool,
        "SELECT COUNT(*) FROM app WHERE moderation_state = 'held'",
    )
    .await?;
    let apps_suspended = count(
        pool,
        "SELECT COUNT(*) FROM app WHERE moderation_state = 'suspended'",
    )
    .await?;
    // Latest-per-app unreviewed gate blocks: the queue's deploy arm, which
    // keys on the check id now that the `deploy` table is gone.
    let blocked_deploys = count(
        pool,
        "SELECT COUNT(*) FROM moderation_check c WHERE c.stage = 'gate' \
         AND c.verdict = 'blocked' AND c.reviewed_by IS NULL \
         AND NOT EXISTS (SELECT 1 FROM moderation_check newer \
          WHERE newer.app_id = c.app_id AND newer.stage = 'gate' \
          AND (newer.created_at, newer.rowid) > (c.created_at, c.rowid))",
    )
    .await?;
    let unreviewed_checks = count(
        pool,
        "SELECT COUNT(*) FROM moderation_check \
         WHERE reviewed_by IS NULL AND stage != 'gate' AND verdict != 'pass'",
    )
    .await?;
    // Build durations from hosted usage records: measured builder time when
    // present, else wall time (the same preference the quota charge uses).
    // Event time is the record window, so a build delivered after midnight
    // still counts for the day it ran.
    let week_cutoff = chrono::DateTime::from_timestamp_millis(now - 7 * 24 * 60 * 60 * 1000)
        .map(|dt| dt.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_default();
    let durations: Vec<(Option<i64>, i64)> = sqlx::query_as(
        "SELECT builder_ms, value FROM app_usage_record \
         WHERE kind = 'build_ms' AND window >= ?1",
    )
    .bind(&week_cutoff)
    .fetch_all(pool)
    .await?;
    let mut durations: Vec<i64> = durations
        .into_iter()
        .map(|(builder_ms, value)| builder_ms.unwrap_or(value).max(0))
        .collect();
    durations.sort_unstable();
    let percentile = |p: f64| {
        if durations.is_empty() {
            None
        } else {
            let at = ((p * durations.len() as f64).ceil() as usize).saturating_sub(1);
            Some(durations[at.min(durations.len() - 1)])
        }
    };
    let (shared_of, shared_met): (i64, i64) = sqlx::query_as(
        "SELECT COUNT(*), COALESCE(SUM(CASE WHEN (SELECT COALESCE(SUM(v.visitors), 0) FROM visitor_day v \
         WHERE v.app_id = a.id AND v.day >= a.created_at / 86400000 AND v.day < a.created_at / 86400000 + 7) >= 3 \
         THEN 1 ELSE 0 END), 0) FROM app a WHERE a.created_at <= ?1 - 604800000",
    )
    .bind(now)
    .fetch_one(pool)
    .await?;
    let (return_of, return_met): (i64, i64) = sqlx::query_as(
        "SELECT COUNT(*), COALESCE(SUM(CASE WHEN EXISTS (SELECT 1 FROM usage_day ud WHERE ud.userId = u.id \
         AND ud.code_changes > 0 AND ud.day >= date(u.createdAt / 1000, 'unixepoch', '+7 days') \
         AND ud.day < date(u.createdAt / 1000, 'unixepoch', '+14 days')) THEN 1 ELSE 0 END), 0) \
         FROM user u WHERE u.createdAt <= ?1 - 1209600000",
    )
    .bind(now)
    .fetch_one(pool)
    .await?;
    let (launch_met, launch_of): (i64, i64) = sqlx::query_as(
        "SELECT COALESCE(SUM(CASE WHEN plan = 'pro' AND planStatus = 'active' THEN 1 ELSE 0 END), 0), \
         COUNT(*) FROM user",
    )
    .fetch_one(pool)
    .await?;
    let beta = BetaSignals {
        shared_week1: rate(shared_met, shared_of),
        return_week2: rate(return_met, return_of),
        launch_price: rate(launch_met, launch_of),
    };
    Ok(Stats {
        accounts_total,
        accounts_by_plan: plans
            .into_iter()
            .map(|(plan, accounts)| PlanCount { plan, accounts })
            .collect(),
        apps_total,
        apps_awake,
        apps_asleep,
        apps_held,
        apps_suspended,
        blocked_deploys,
        unreviewed_checks,
        deploy_p50_ms_7d: percentile(0.5),
        deploy_p95_ms_7d: percentile(0.95),
        beta,
        email: {
            use crate::auth::email::{month_key, sent_in_month, EMAIL_MONTHLY_CAP};
            let month = month_key(now);
            let sent = sent_in_month(pool, &month).await;
            EmailBudget {
                month,
                sent,
                cap: EMAIL_MONTHLY_CAP,
            }
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::test_support::test_pool;

    const DAY_MS: i64 = 86_400_000;

    async fn seed_user(
        pool: &SqlitePool,
        id: &str,
        email: &str,
        created_at: i64,
        plan: &str,
        plan_status: Option<&str>,
    ) {
        sqlx::query(
            "INSERT INTO user (id, email, lastActiveAt, createdAt, updatedAt, plan, planStatus) \
             VALUES (?1, ?2, ?3, ?3, ?3, ?4, ?5)",
        )
        .bind(id)
        .bind(email)
        .bind(created_at)
        .bind(plan)
        .bind(plan_status)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn seed_app(
        pool: &SqlitePool,
        id: &str,
        slug: &str,
        owner: &str,
        created_at: i64,
        n: i64,
    ) {
        sqlx::query(
            "INSERT INTO app (id, slug, owner_id, uid, port, internal_port, last_activity_at, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
        )
        .bind(id)
        .bind(slug)
        .bind(owner)
        .bind(400_000 + n)
        .bind(28_000 + n)
        .bind(28_001 + n)
        .bind(created_at)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn seed_build_ms(
        pool: &SqlitePool,
        app: &str,
        owner: &str,
        record: &str,
        window: &str,
        value: i64,
        builder_ms: Option<i64>,
    ) {
        sqlx::query(
            "INSERT INTO app_usage_record \
               (app_id, owner_id, project_id, kind, window, record_id, value, builder_ms, updated_at) \
             VALUES (?1, ?2, 'hosted-x', 'build_ms', ?3, ?4, ?5, ?6, 0)",
        )
        .bind(app)
        .bind(owner)
        .bind(window)
        .bind(record)
        .bind(value)
        .bind(builder_ms)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn shared_week1_sums_first_seven_days() {
        let pool = test_pool().await;
        let now = 1_750_000_000_000;
        seed_user(&pool, "u-1", "one@x.test", now - 20 * DAY_MS, "free", None).await;
        let old = now - 10 * DAY_MS;
        let fresh = now - 3 * DAY_MS;
        seed_app(&pool, "a-met", "met", "u-1", old, 1).await;
        seed_app(&pool, "a-quiet", "quiet", "u-1", old, 2).await;
        seed_app(&pool, "a-fresh", "fresh", "u-1", fresh, 3).await;
        let d0 = old.div_euclid(DAY_MS);
        for (app, day, visitors) in [
            ("a-met", d0, 3),
            ("a-met", d0 + 6, 1),
            ("a-quiet", d0, 2),
            ("a-quiet", d0 + 10, 5),
        ] {
            sqlx::query("INSERT INTO visitor_day (app_id, day, visitors) VALUES (?1, ?2, ?3)")
                .bind(app)
                .bind(day)
                .bind(visitors)
                .execute(&pool)
                .await
                .unwrap();
        }
        let s = stats(&pool, now).await.unwrap();
        assert_eq!(
            s.beta.shared_week1,
            Rate {
                met: 1,
                of: 2,
                pct: 50.0
            }
        );
    }

    #[tokio::test]
    async fn return_week2_needs_code_changes_in_second_week() {
        let pool = test_pool().await;
        let now = 1_750_000_000_000;
        let old = now - 15 * DAY_MS;
        let young = now - 10 * DAY_MS;
        seed_user(&pool, "u-met", "met@x.test", old, "free", None).await;
        seed_user(&pool, "u-early", "early@x.test", old, "free", None).await;
        seed_user(&pool, "u-young", "young@x.test", young, "free", None).await;
        for (user, created, offset) in [
            ("u-met", old, "+8 days"),
            ("u-early", old, "+3 days"),
            ("u-young", young, "+8 days"),
        ] {
            sqlx::query(
                "INSERT INTO usage_day (userId, day, code_changes) \
                 VALUES (?1, date(?2 / 1000, 'unixepoch', ?3), 1)",
            )
            .bind(user)
            .bind(created)
            .bind(offset)
            .execute(&pool)
            .await
            .unwrap();
        }
        let s = stats(&pool, now).await.unwrap();
        assert_eq!(
            s.beta.return_week2,
            Rate {
                met: 1,
                of: 2,
                pct: 50.0
            }
        );
    }

    #[tokio::test]
    async fn build_durations_come_from_hosted_usage_records() {
        let pool = test_pool().await;
        let now = 1_750_000_000_000;
        seed_user(&pool, "u-1", "one@x.test", now - 20 * DAY_MS, "free", None).await;
        seed_app(&pool, "a-1", "one", "u-1", now - 20 * DAY_MS, 1).await;
        // Measured builder time wins over wall time; wall time covers
        // unmeasured attempts. The 8-day-old row falls outside the window.
        for (record, window, value, builder) in [
            ("r1", "2025-06-10T00:00:00Z", 10_000, Some(100)),
            ("r2", "2025-06-11T00:00:00Z", 200, None),
            ("r3", "2025-06-12T00:00:00Z", 9_000, Some(300)),
            ("r4", "2025-06-13T00:00:00Z", 400, None),
            ("r-old", "2025-06-01T00:00:00Z", 1, Some(1)),
        ] {
            seed_build_ms(&pool, "a-1", "u-1", record, window, value, builder).await;
        }
        let s = stats(&pool, now).await.unwrap();
        assert_eq!(s.deploy_p50_ms_7d, Some(200));
        assert_eq!(s.deploy_p95_ms_7d, Some(400));

        let empty = test_pool().await;
        let s = stats(&empty, now).await.unwrap();
        assert_eq!(s.deploy_p50_ms_7d, None);
        assert_eq!(s.deploy_p95_ms_7d, None);
    }

    #[tokio::test]
    async fn launch_price_counts_active_pro_over_every_account() {
        let pool = test_pool().await;
        let now = 1_750_000_000_000;
        seed_user(
            &pool,
            "u-pro",
            "pro@x.test",
            now - 20 * DAY_MS,
            "pro",
            Some("active"),
        )
        .await;
        seed_user(
            &pool,
            "u-canceled",
            "canceled@x.test",
            now - 20 * DAY_MS,
            "pro",
            Some("canceled"),
        )
        .await;
        seed_user(
            &pool,
            "u-free",
            "free@x.test",
            now - 20 * DAY_MS,
            "free",
            None,
        )
        .await;
        let s = stats(&pool, now).await.unwrap();
        assert_eq!(
            s.beta.launch_price,
            Rate {
                met: 1,
                of: 3,
                pct: 100.0 / 3.0
            }
        );
    }

    #[tokio::test]
    async fn stats_json_carries_beta_wire_contract() {
        let pool = test_pool().await;
        let s = stats(&pool, 1_750_000_000_000).await.unwrap();
        let v = serde_json::to_value(&s).unwrap();
        let beta = &v["beta"];
        for key in ["shared_week1", "return_week2", "launch_price"] {
            assert!(beta[key]["met"].is_number(), "{key}.met");
            assert!(beta[key]["of"].is_number(), "{key}.of");
            assert!(beta[key]["pct"].is_number(), "{key}.pct");
        }
        assert!(v["blocked_deploys"].is_number());
        assert!(v.get("deploy_p50_ms_7d").is_some());
        assert!(v.get("deploy_p95_ms_7d").is_some());
        assert!(
            v.get("deploys_7d").is_none(),
            "dropped with the deploy table"
        );
        assert!(
            beta.get("attempts_before_first_success").is_none(),
            "dropped with the deploy table"
        );
    }

    #[tokio::test]
    async fn stats_carries_this_months_email_count() {
        let pool = test_pool().await;
        let now = 1_750_000_000_000;
        let month = crate::auth::email::month_key(now);
        sqlx::query("INSERT INTO email_month (month, sent) VALUES (?1, 42)")
            .bind(&month)
            .execute(&pool)
            .await
            .unwrap();
        let s = stats(&pool, now).await.unwrap();
        assert_eq!(s.email.month, month);
        assert_eq!(s.email.sent, 42);
        assert_eq!(s.email.cap, crate::auth::email::EMAIL_MONTHLY_CAP);
        // A month with no sends reads as zero, not missing.
        let other = stats(&pool, now + 40 * DAY_MS).await.unwrap();
        assert_eq!(other.email.sent, 0);
        assert_eq!(
            other.email.month,
            crate::auth::email::month_key(now + 40 * DAY_MS)
        );
    }

    /// One recorded `DELETE /v1/subscriptions/{id}`: the path plus the
    /// idempotency key the client sent.
    type RecordedDelete = (String, Option<String>);

    /// Loopback double for ban-time billing: a one-item live-subscription
    /// list plus immediate cancels, with an outage mode.
    struct FakeBanStripe {
        base: String,
        deletes: std::sync::Arc<std::sync::Mutex<Vec<RecordedDelete>>>,
        fail: std::sync::Arc<std::sync::Mutex<bool>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for FakeBanStripe {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    impl FakeBanStripe {
        async fn start() -> Self {
            use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let deletes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let seen = deletes.clone();
            let fail = std::sync::Arc::new(std::sync::Mutex::new(false));
            let failing = fail.clone();
            let task = tokio::spawn(async move {
                loop {
                    let Ok((conn, _)) = listener.accept().await else {
                        return;
                    };
                    let seen = seen.clone();
                    let failing = failing.clone();
                    tokio::spawn(async move {
                        let mut lines = tokio::io::BufReader::new(conn);
                        let mut request_line = String::new();
                        if lines.read_line(&mut request_line).await.is_err() {
                            return;
                        }
                        let mut words = request_line.split_whitespace();
                        let method = words.next().unwrap_or("").to_string();
                        let path = words.next().unwrap_or("").to_string();
                        let mut content_length = 0usize;
                        let mut key = None;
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
                                    key = Some(value.trim().to_string());
                                }
                            }
                        }
                        let mut raw = vec![0u8; content_length];
                        if lines.read_exact(&mut raw).await.is_err() {
                            return;
                        }
                        let reply = if method == "DELETE" && path.starts_with("/v1/subscriptions/")
                        {
                            seen.lock().unwrap().push((path.clone(), key));
                            let id = path.rsplit('/').next().unwrap_or_default();
                            if *failing.lock().unwrap() {
                                let err = r#"{"error":{"message":"boom"}}"#;
                                format!("HTTP/1.1 500 Internal Server Error\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{err}", err.len())
                            } else {
                                let canceled = format!(
                                    "{{\"id\":\"{id}\",\"object\":\"subscription\",\"status\":\"canceled\"}}"
                                );
                                format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{canceled}", canceled.len())
                            }
                        } else {
                            let page = r#"{"object":"list","data":[{"id":"sub_list","object":"subscription","status":"active"}],"has_more":false}"#;
                            format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{page}", page.len())
                        };
                        let mut stream = lines.into_inner();
                        let _ = stream.write_all(reply.as_bytes()).await;
                    });
                }
            });
            Self {
                base: format!("http://127.0.0.1:{port}"),
                deletes,
                fail,
                task,
            }
        }

        fn set_fail(&self, fail: bool) {
            *self.fail.lock().unwrap() = fail;
        }
    }

    fn ban_billing(base: String) -> crate::billing::BillingState {
        crate::billing::BillingState::Enabled {
            client: crate::billing::stripe::StripeClient::new(
                "sk_test_1".to_string(),
                "price_pro".to_string(),
                None,
            )
            .unwrap()
            .with_base(base),
            webhook_secret: "whsec_test".to_string(),
            platform_base: "https://outer.now".to_string(),
            sign_key: b"test-sign-key".to_vec(),
        }
    }

    /// A ban cancels every live subscription at once — the stored one plus
    /// the customer list sweep — with ban-scoped idempotency keys and no
    /// refund. The ban itself still parks the apps.
    #[tokio::test]
    async fn ban_cancels_every_live_subscription_without_refund() {
        let fake = FakeBanStripe::start().await;
        let billing = ban_billing(fake.base.clone());
        let pool = test_pool().await;
        let now = crate::auth::now_ms();
        seed_user(&pool, "u-ban", "ban@x.test", now, "pro", Some("active")).await;
        sqlx::query(
            "UPDATE user SET stripeCustomerId = 'cus_1', stripeSubscriptionId = 'sub_stored' \
             WHERE id = 'u-ban'",
        )
        .execute(&pool)
        .await
        .unwrap();
        seed_app(&pool, "app-ban", "banned-app", "u-ban", now, 0).await;
        let outcome = ban_account(&pool, &billing, "ban@x.test", "spam")
            .await
            .unwrap();
        assert_eq!(
            outcome.canceled_subscriptions,
            vec!["sub_stored".to_string(), "sub_list".to_string()]
        );
        assert!(outcome.billing_warning.is_none());
        let (banned,): (i64,) = sqlx::query_as("SELECT banned FROM user WHERE id = 'u-ban'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(banned, 1);
        let (desired,): (String,) =
            sqlx::query_as("SELECT desired_state FROM app WHERE id = 'app-ban'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(desired, "stopped");
        let deletes = fake.deletes.lock().unwrap().clone();
        assert_eq!(deletes.len(), 2);
        for (path, key) in &deletes {
            let id = path.rsplit('/').next().unwrap_or_default();
            assert_eq!(
                key.as_deref(),
                Some(format!("ban-account-u-ban-{id}").as_str()),
                "one ban-scoped idempotency key per subscription"
            );
            assert!(
                path == "/v1/subscriptions/sub_stored" || path == "/v1/subscriptions/sub_list",
                "{path}"
            );
        }
    }

    /// When Stripe is down the ban still applies, with a retry warning —
    /// and re-banning retries the cancel through the idempotent keys.
    #[tokio::test]
    async fn ban_still_applies_when_stripe_fails_and_reban_retries() {
        let fake = FakeBanStripe::start().await;
        let billing = ban_billing(fake.base.clone());
        let pool = test_pool().await;
        let now = crate::auth::now_ms();
        seed_user(&pool, "u-ban", "ban@x.test", now, "pro", Some("active")).await;
        sqlx::query("UPDATE user SET stripeSubscriptionId = 'sub_stored' WHERE id = 'u-ban'")
            .execute(&pool)
            .await
            .unwrap();
        fake.set_fail(true);
        let outcome = ban_account(&pool, &billing, "ban@x.test", "spam")
            .await
            .unwrap();
        assert!(outcome.canceled_subscriptions.is_empty());
        let warning = outcome.billing_warning.expect("a retry warning");
        assert!(warning.contains("retry the ban"), "{warning}");
        let (banned,): (i64,) = sqlx::query_as("SELECT banned FROM user WHERE id = 'u-ban'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(banned, 1, "the ban still applies when Stripe fails");
        fake.set_fail(false);
        let outcome = ban_account(&pool, &billing, "ban@x.test", "spam")
            .await
            .unwrap();
        assert_eq!(
            outcome.canceled_subscriptions,
            vec!["sub_stored".to_string()]
        );
        assert!(outcome.billing_warning.is_none());
        let deletes = fake.deletes.lock().unwrap().clone();
        assert_eq!(deletes.len(), 2, "failed attempt plus retry");
        for (_, key) in &deletes {
            assert_eq!(
                key.as_deref(),
                Some("ban-account-u-ban-sub_stored"),
                "the retry reuses the idempotency key"
            );
        }
    }
}
