//! Plan limits (spec §3, owner-set 2026-10-26): one table feeding
//! enforcement, `whoami`, `/llms.txt` and error messages.
//!
//! The approved 2026-10-26 numbers live in `outer-guards` (re-exported
//! below, so Kani proves the admission predicates on them). Enforcement
//! reads these functions, never a second copy of the number:
//! - apps/changes/build minutes/collaborators/storage: hard refusals
//!   (`quota_exceeded`, §8.3) at the call sites in [`crate::mcp::tools`],
//!   [`crate::apps`], [`crate::collaborators`] and the
//!   console data panels. Agent-surface refusals carry `plans_url`; the
//!   console and owner emails still carry `upgrade_url`;
//! - requests: soft caps, one owner email per month, the app keeps serving;
//! - logs/backups: the daily prune sweeps read the retention numbers here.
//!
//! Abuse throttling: Outer never auto-pauses. Past 10× the monthly request
//! cap (sustained, not a spike) the operator reviews the app by hand; the
//! per-app nft counters stay observability only.

pub use outer_guards::{
    app_limit, app_quota_refuses, backups_keep, build_minutes_limit, build_ms_limit,
    build_quota_refuses, change_limit, collaborator_limit, d1_cap_bytes, is_pro, log_retention_ms,
    notify_limit, r2_cap_bytes, requests_cap, sleep_after, storage_freezes, FREE_APPS,
    FREE_BACKUPS_KEEP, FREE_BUILD_MINUTES_PER_DAY, FREE_CHANGES_PER_DAY, FREE_COLLABORATORS,
    FREE_D1_BYTES, FREE_LOG_RETENTION_MS, FREE_NOTIFY_PER_DAY, FREE_R2_BYTES,
    FREE_REQUESTS_PER_MONTH, FREE_SLEEP_AFTER, NOTIFY_SHARE_OF_EMAIL_BUDGET, PRO_APPS,
    PRO_BACKUPS_KEEP, PRO_BUILD_MINUTES_PER_DAY, PRO_CHANGES_PER_DAY, PRO_COLLABORATORS,
    PRO_D1_BYTES, PRO_LOG_RETENTION_MS, PRO_NOTIFY_PER_DAY, PRO_R2_BYTES, PRO_REQUESTS_PER_MONTH,
    REQUESTS_ABUSE_MULTIPLE,
};

use chrono::Datelike as _;

use crate::auth::EmailSender;
use crate::billing::BillingState;
use crate::store::Store;

/// UTC day (`usage_day.day`).
pub(crate) fn today_utc() -> String {
    chrono::Utc::now().format("%Y-%m-%d").to_string()
}

/// Native build milliseconds `account_id` already burned today (UTC):
/// the `usage_day` charge written by [`add_build_ms`]. Hosted (Noite)
/// attempts are added by [`build_ms_used_total_on`]; this stays the
/// native-only read.
pub async fn build_ms_used_today(pool: &sqlx::SqlitePool, account_id: &str) -> anyhow::Result<u64> {
    let used: Option<i64> =
        sqlx::query_scalar("SELECT build_ms FROM usage_day WHERE userId = ?1 AND day = ?2")
            .bind(account_id)
            .bind(today_utc())
            .fetch_optional(pool)
            .await?;
    Ok(used.unwrap_or(0).max(0) as u64)
}

/// Total build milliseconds `account_id` burned on UTC `day`
/// (`YYYY-MM-DD`): the native `usage_day` charge for that day (0 on days
/// before the native row exists) plus hosted `build_ms` attempts from
/// `app_usage_record` (measured `builder_ms`, else wall-clock `value`;
/// day from the record's event-time `window`). This is the number
/// build-minutes admission enforces, so native and hosted builds share
/// one daily cap.
pub async fn build_ms_used_total_on(
    pool: &sqlx::SqlitePool,
    account_id: &str,
    day: &str,
) -> anyhow::Result<u64> {
    let native: Option<i64> =
        sqlx::query_scalar("SELECT build_ms FROM usage_day WHERE userId = ?1 AND day = ?2")
            .bind(account_id)
            .bind(day)
            .fetch_optional(pool)
            .await?;
    let hosted = crate::platform::usage::build_ms_used_on_day(pool, account_id, day).await?;
    Ok((native.unwrap_or(0).max(0) as u64).saturating_add(hosted))
}

/// [`build_ms_used_total_on`] for today (UTC): native plus hosted.
pub async fn build_ms_used_total_today(
    pool: &sqlx::SqlitePool,
    account_id: &str,
) -> anyhow::Result<u64> {
    build_ms_used_total_on(pool, account_id, &today_utc()).await
}

/// Charge `ms` of install+build wall time to today's row. Never fails the
/// deploy: callers warn and continue.
///
/// Check-then-charge by design: admission runs before the build
/// ([`crate::mcp::tools::check_build_quota`]) and the charge lands after it
/// finishes, so N builds admitted together all get charged and the day's
/// total can overshoot the cap. The overshoot is bounded, not open-ended:
/// the deploy pipeline holds a host-wide build semaphore, so at most that
/// many builds run at once and a build in flight always finishes (its
/// minutes are real usage, not a leak). Per-account admission serialization
/// would close the gap further, but every deploy caller would have to share
/// one lock map across the MCP and Console paths; the bounded overshoot
/// stays the documented tradeoff instead.
pub async fn add_build_ms(
    pool: &sqlx::SqlitePool,
    account_id: &str,
    ms: u64,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO usage_day (userId, day, build_ms) VALUES (?1, ?2, ?3) \
         ON CONFLICT(userId, day) DO UPDATE SET build_ms = build_ms + ?3",
    )
    .bind(account_id)
    .bind(today_utc())
    .bind(ms.min(i64::MAX as u64) as i64)
    .execute(pool)
    .await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Storage freeze (read-only at the caps)
// ---------------------------------------------------------------------------

/// D1 bytes for `app_id`, estimated from the newest dump per binding
/// (`d1_backup.size_bytes`). A database that has never been backed up reads
/// as 0 until the daily backup sweep dumps it — the sweep orders backup
/// before sizing, so the gap closes within a day.
pub async fn d1_bytes_used(pool: &sqlx::SqlitePool, app_id: &str) -> anyhow::Result<u64> {
    let total: Option<i64> = sqlx::query_scalar::<_, Option<i64>>(
        "SELECT SUM(size_bytes) FROM d1_backup AS b WHERE b.app_id = ?1 \
         AND b.created_at = (SELECT MAX(created_at) FROM d1_backup \
                             WHERE app_id = b.app_id AND binding = b.binding)",
    )
    .bind(app_id)
    .fetch_optional(pool)
    .await?
    .flatten();
    Ok(total.unwrap_or(0).max(0) as u64)
}

/// Whether `app_id` is frozen read-only at its storage cap
/// (`app.storage_frozen_at`, migration 0016).
pub async fn storage_frozen(pool: &sqlx::SqlitePool, app_id: &str) -> anyhow::Result<bool> {
    // The scalar is `Option<i64>` explicitly: a NULL flag must decode to
    // None, and sqlx-sqlite decodes NULL into a bare `i64` as 0.
    let frozen: Option<i64> =
        sqlx::query_scalar::<_, Option<i64>>("SELECT storage_frozen_at FROM app WHERE id = ?1")
            .bind(app_id)
            .fetch_optional(pool)
            .await?
            .flatten();
    Ok(frozen.is_some())
}

/// Freeze `app_id` read-only. Returns true when the flag flipped (the caller
/// sends the owner email only then).
pub async fn freeze_storage(
    pool: &sqlx::SqlitePool,
    app_id: &str,
    detail: &str,
    now_ms: i64,
) -> anyhow::Result<bool> {
    let rows = sqlx::query(
        "UPDATE app SET storage_frozen_at = ?1, storage_frozen_detail = ?2 \
         WHERE id = ?3 AND storage_frozen_at IS NULL",
    )
    .bind(now_ms)
    .bind(detail)
    .bind(app_id)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(rows > 0)
}

/// Clear a freeze (the app dropped back under its caps). Returns true when
/// the flag flipped.
pub async fn unfreeze_storage(pool: &sqlx::SqlitePool, app_id: &str) -> anyhow::Result<bool> {
    let rows = sqlx::query(
        "UPDATE app SET storage_frozen_at = NULL, storage_frozen_detail = NULL WHERE id = ?1",
    )
    .bind(app_id)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(rows > 0)
}

// ---------------------------------------------------------------------------
// Hourly sweep: request rollup + soft-cap email, storage freeze
// ---------------------------------------------------------------------------

/// What the hourly sweep needs: explicit dependencies, no globals.
pub struct LimitsSweep {
    pub pool: sqlx::SqlitePool,
    pub store: Store,
    pub sender: EmailSender,
    pub issuer: String,
    pub unsub_key: Vec<u8>,
    pub billing: BillingState,
    /// Hosted backend for the storage measurements and the usage feed.
    pub noite: Option<crate::platform::NoitePlatform>,
}

/// Roll `metric_minute` request counts into `usage_month` (per owner,
/// current calendar month), advancing the `usage_rollup_cursor` watermark so
/// a minute is never counted twice. Runs hourly because Free minute rows
/// prune after 24 h — a daily rollup could lose a day to downtime.
///
/// One `BEGIN IMMEDIATE` transaction covers the whole pass: the snapshot of
/// the newest minute, the aggregation and the cursor advance commit or roll
/// back together. A snapshot taken outside the transaction would either
/// double-count (a partial failure leaves the cursor behind already-counted
/// rows) or skip minutes (rows arriving between the aggregate and the cursor
/// read move the watermark past minutes never summed).
pub async fn rollup_requests(pool: &sqlx::SqlitePool, month: &str) -> anyhow::Result<u64> {
    let mut conn = pool.acquire().await?;
    sqlx::query("BEGIN IMMEDIATE").execute(&mut *conn).await?;
    let outcome = rollup_requests_inner(&mut conn, month).await;
    match outcome {
        Ok(owners) => {
            sqlx::query("COMMIT").execute(&mut *conn).await?;
            Ok(owners)
        }
        Err(err) => {
            let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
            Err(err)
        }
    }
}

async fn rollup_requests_inner(
    conn: &mut sqlx::SqliteConnection,
    month: &str,
) -> anyhow::Result<u64> {
    let cursor: Option<i64> =
        sqlx::query_scalar("SELECT last_minute FROM usage_rollup_cursor WHERE id = 'requests'")
            .fetch_optional(&mut *conn)
            .await?;
    let cursor = cursor.unwrap_or(0);
    // The snapshot: minutes at or below this are this pass's universe, so
    // rows arriving mid-pass stay for the next tick instead of moving the
    // watermark past unsummed minutes.
    let snap: Option<i64> =
        sqlx::query_scalar::<_, Option<i64>>("SELECT MAX(minute) FROM metric_minute")
            .fetch_optional(&mut *conn)
            .await?
            .flatten();
    let Some(snap) = snap else { return Ok(0) };
    if snap <= cursor {
        return Ok(0);
    }
    let rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT a.owner_id, SUM(m.requests) FROM metric_minute AS m \
         JOIN app AS a ON a.id = m.app_id \
         WHERE m.minute > ?1 AND m.minute <= ?2 GROUP BY a.owner_id",
    )
    .bind(cursor)
    .bind(snap)
    .fetch_all(&mut *conn)
    .await?;
    let mut owners = 0u64;
    for (owner_id, requests) in &rows {
        sqlx::query(
            "INSERT INTO usage_month (userId, month, requests, storage_peak_bytes, egress_bytes) \
             VALUES (?1, ?2, ?3, 0, 0) \
             ON CONFLICT(userId, month) DO UPDATE SET requests = requests + ?3",
        )
        .bind(owner_id)
        .bind(month)
        .bind((*requests).max(0))
        .execute(&mut *conn)
        .await?;
        owners += 1;
    }
    sqlx::query(
        "INSERT INTO usage_rollup_cursor (id, last_minute) VALUES ('requests', ?1) \
         ON CONFLICT(id) DO UPDATE SET last_minute = ?1",
    )
    .bind(snap.max(cursor))
    .execute(&mut *conn)
    .await?;
    Ok(owners)
}

/// One owner email per month when `usage_month.requests` passes the plan's
/// soft cap (spec §3). The app keeps serving; nothing pauses.
pub async fn check_requests_caps(
    deps: &LimitsSweep,
    month: &str,
    now_ms: i64,
) -> anyhow::Result<u64> {
    #[derive(sqlx::FromRow)]
    struct OwnerRow {
        id: String,
        plan: String,
        requests: Option<i64>,
    }
    let rows: Vec<OwnerRow> = sqlx::query_as(
        "SELECT u.id AS id, u.plan AS plan, m.requests AS requests FROM user AS u \
         LEFT JOIN usage_month AS m ON m.userId = u.id AND m.month = ?1",
    )
    .bind(month)
    .fetch_all(&deps.pool)
    .await?;
    // Hosted projects meter through Noite's feed, not `metric_minute`; a
    // monotone `SUM` of the period's window totals adds them without ever
    // double-counting a replay.
    let hosted = crate::platform::usage::requests_month_by_owner(&deps.pool, month).await?;
    let now_secs = now_ms / 1000;
    let month_start_ms = month_start_ms(now_ms);
    let mut mailed = 0u64;
    for row in &rows {
        let used =
            row.requests.unwrap_or(0).max(0) as u64 + hosted.get(&row.id).copied().unwrap_or(0);
        let cap = requests_cap(&row.plan);
        if used < cap {
            continue;
        }
        let ctx = crate::alerts::Ctx {
            pool: &deps.pool,
            sender: &deps.sender,
            issuer: &deps.issuer,
            key: &deps.unsub_key,
        };
        crate::alerts::notify_requests_cap(
            &ctx,
            &row.id,
            used,
            cap,
            is_pro(&row.plan),
            &deps.billing.upgrade_url(&row.id, now_secs),
            month_start_ms,
            now_ms,
        )
        .await;
        mailed += 1;
    }
    Ok(mailed)
}

/// Freeze apps past their D1/R2 caps (read-only; never delete) and unfreeze
/// apps back under. The owner email fires only on the freeze transition.
///
/// What counts: D1 is the newest dump per binding (`d1_bytes_used`); R2 is
/// the bytes under `fleets/{slug}/r2/`. App code writes through cello with
/// scoped credentials, so Outer cannot refuse an in-runtime write at the
/// call — the sweep flips the flag within the hour and the Console, commit
/// and upload paths refuse while it is set. The Console R2 upload path
/// additionally refuses prospectively (last sweep measurement plus the
/// upload's size against the plan cap); in-runtime writes stay
/// sweep-enforced and can burst past the cap within the hour by design.
///
/// The sweep records its R2 measurement on `app.r2_measured_bytes` when no
/// measurement is stored yet, so the upload gate has a number even before
/// the first sweep sizes a fresh app; the Console upload and delete paths
/// adjust the stored number afterwards.
pub async fn check_storage(deps: &LimitsSweep, now_ms: i64) -> anyhow::Result<(usize, usize)> {
    #[derive(sqlx::FromRow)]
    struct AppRow {
        id: String,
        slug: String,
        owner_id: String,
        plan: String,
        storage_frozen_at: Option<i64>,
        platform: String,
    }
    let apps: Vec<AppRow> = sqlx::query_as(
        "SELECT a.id AS id, a.slug AS slug, a.owner_id AS owner_id, u.plan AS plan, \
         a.storage_frozen_at AS storage_frozen_at, a.platform AS platform \
         FROM app AS a JOIN user AS u ON u.id = a.owner_id",
    )
    .fetch_all(&deps.pool)
    .await?;
    let now_secs = now_ms / 1000;
    let mut frozen = 0usize;
    let mut unfrozen = 0usize;
    for app in &apps {
        let d1_cap = d1_cap_bytes(&app.plan);
        let r2_cap = r2_cap_bytes(&app.plan);
        if app.platform == "noite" {
            // Hosted data lives in Noite: never size the local backup rows
            // or the native R2 prefix, and never let a local "zero" clear a
            // hosted freeze. Only a complete authoritative sample, fresh
            // enough to describe the current bytes, can change the decision;
            // `durable_bytes` is engine/DO state and is never the D1 meter.
            let d1 = crate::platform::usage::fresh_gauge(&deps.pool, &app.id, "d1_bytes", now_ms)
                .await?
                .map(|sample| sample.value);
            let r2 = crate::platform::usage::fresh_gauge(&deps.pool, &app.id, "r2_bytes", now_ms)
                .await?
                .map(|sample| sample.value);
            if d1.is_none() && r2.is_none() {
                // Nothing measured (or only stale samples): preserve the
                // current decision.
                continue;
            }
            let d1_over = d1.is_some_and(|bytes| bytes > d1_cap);
            let r2_over = r2.is_some_and(|bytes| bytes > r2_cap);
            if !d1_over && !r2_over {
                // Both caps need a *fresh* real sample before a hosted
                // freeze can be cleared; a missing or aged D1 meter keeps it
                // in place.
                if d1.is_some()
                    && r2.is_some()
                    && app.storage_frozen_at.is_some()
                    && unfreeze_storage(&deps.pool, &app.id).await?
                {
                    unfrozen += 1;
                }
                continue;
            }
            let mut over = Vec::new();
            if let Some(bytes) = d1.filter(|_| d1_over) {
                over.push(format!(
                    "D1 {} MB over the {} MB cap",
                    bytes / 1_048_576,
                    d1_cap / 1_048_576
                ));
            }
            if let Some(bytes) = r2.filter(|_| r2_over) {
                over.push(format!(
                    "R2 {} MB over the {} MB cap",
                    bytes / 1_048_576,
                    r2_cap / 1_048_576
                ));
            }
            let detail = over.join("; ");
            if app.storage_frozen_at.is_none()
                && freeze_storage(&deps.pool, &app.id, &detail, now_ms).await?
            {
                frozen += 1;
                let ctx = crate::alerts::Ctx {
                    pool: &deps.pool,
                    sender: &deps.sender,
                    issuer: &deps.issuer,
                    key: &deps.unsub_key,
                };
                crate::alerts::notify_storage_frozen(
                    &ctx,
                    &app.owner_id,
                    &app.slug,
                    &detail,
                    &deps.billing.upgrade_url(&app.owner_id, now_secs),
                    now_ms,
                )
                .await;
            }
            continue;
        }
        let d1 = match d1_bytes_used(&deps.pool, &app.id).await {
            Ok(bytes) => bytes,
            Err(err) => {
                tracing::warn!(slug = %app.slug, error = %format!("{err:#}"), "storage sweep: D1 sizing failed");
                continue;
            }
        };
        let r2_prefix = format!("fleets/{}/r2/", app.slug);
        let r2 = match deps.store.prefix_bytes(&r2_prefix).await {
            Ok(bytes) => bytes,
            Err(err) => {
                tracing::warn!(slug = %app.slug, error = %format!("{err:#}"), "storage sweep: R2 sizing failed");
                continue;
            }
        };
        // Record the sweep's R2 measurement when none is stored yet (fresh
        // app, or a database created before the column existed): the Console
        // upload gate reads this number prospectively. A stored value is
        // left alone — the upload/delete paths keep it current, and the
        // freeze decision above always uses the live sizing, never this.
        // Best effort like the freeze itself: a write failure must not fail
        // the sweep.
        if let Err(err) = sqlx::query(
            "UPDATE app SET r2_measured_bytes = ?1 WHERE id = ?2 AND r2_measured_bytes IS NULL",
        )
        .bind(r2.min(i64::MAX as u64) as i64)
        .bind(&app.id)
        .execute(&deps.pool)
        .await
        {
            tracing::warn!(slug = %app.slug, error = %format!("{err:#}"), "storage sweep: R2 measurement store failed");
        }
        let mut over = Vec::new();
        if d1 > d1_cap {
            over.push(format!(
                "D1 {} MB over the {} MB cap",
                d1 / 1_048_576,
                d1_cap / 1_048_576
            ));
        }
        if r2 > r2_cap {
            over.push(format!(
                "R2 {} MB over the {} MB cap",
                r2 / 1_048_576,
                r2_cap / 1_048_576
            ));
        }
        // The proven predicate decides; `over` only words the alert.
        if !storage_freezes(d1, d1_cap, r2, r2_cap) {
            if app.storage_frozen_at.is_some() && unfreeze_storage(&deps.pool, &app.id).await? {
                unfrozen += 1;
            }
            continue;
        }
        let detail = over.join("; ");
        if app.storage_frozen_at.is_none()
            && freeze_storage(&deps.pool, &app.id, &detail, now_ms).await?
        {
            frozen += 1;
            let ctx = crate::alerts::Ctx {
                pool: &deps.pool,
                sender: &deps.sender,
                issuer: &deps.issuer,
                key: &deps.unsub_key,
            };
            crate::alerts::notify_storage_frozen(
                &ctx,
                &app.owner_id,
                &app.slug,
                &detail,
                &deps.billing.upgrade_url(&app.owner_id, now_secs),
                now_ms,
            )
            .await;
        }
    }
    Ok((frozen, unfrozen))
}

/// UTC month (`usage_month.month`).
pub fn current_month() -> String {
    chrono::Utc::now().format("%Y-%m").to_string()
}

/// First millisecond of `now_ms`'s UTC month, for the monthly email window.
fn month_start_ms(now_ms: i64) -> i64 {
    let date = chrono::DateTime::from_timestamp_millis(now_ms)
        .map(|dt| dt.date_naive())
        .unwrap_or_else(|| chrono::Utc::now().date_naive());
    date.with_day(1)
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|t| t.and_utc().timestamp_millis())
        .unwrap_or(0)
}

/// How often the hosted usage feed is consumed outside the hourly sweep.
/// Build-minutes admission reads `app_usage_record`, so an hourly-only
/// consumer lets a spent budget keep admitting builds for up to an hour
/// after the terminal record exists upstream (prod: ledger max build
/// window 17:28Z while a deploy ran successfully at ~19:03Z). Five
/// minutes bounds that staleness without unbounded polling: every tick
/// makes Noite re-measure the live `r2_bytes` prefix per project, so the
/// cadence is a cost bound, not just a freshness choice.
const FEED_TICK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(300);

/// Consume the hosted feed once under the shared guard (see
/// [`spawn_limits_sweep`]), honoring the shared jittered backoff: after a
/// failure (504, 429, transport) ticks skip the feed until the backoff
/// lapses instead of hammering an ailing upstream every five minutes. A
/// skipped tick returns empty success, so the hourly sweep still rolls up
/// native minutes and checks caps. The persisted cursor (not the backoff)
/// is what resumes the feed, so a skipped tick loses nothing.
async fn consume_feed(
    pool: &sqlx::SqlitePool,
    noite: Option<&crate::platform::NoitePlatform>,
    now_ms: i64,
    guard: &tokio::sync::Mutex<()>,
    backoff: &tokio::sync::Mutex<crate::platform::usage::FeedBackoff>,
) -> anyhow::Result<crate::platform::usage::Counts> {
    if backoff.lock().await.should_wait(now_ms) {
        return Ok(crate::platform::usage::Counts::default());
    }
    let _ticket = guard.lock().await;
    let out = crate::platform::usage::consume(pool, noite, now_ms).await;
    let mut state = backoff.lock().await;
    match &out {
        Ok(_) => state.record_ok(),
        Err(_) => {
            let cap = crate::platform::usage::backoff_cap_ms(state.failures().saturating_add(1));
            state.record_err(now_ms, rand::random_range(0..=cap));
        }
    }
    out
}

/// The frequent feed ticker: same serialized consume as the hourly sweep,
/// on its own short interval. Detached (like the sweep tasks this binary
/// spawns); a failed tick warns, arms the shared backoff, and the next
/// tick resumes from the persisted cursor.
fn spawn_feed_ticker(
    pool: sqlx::SqlitePool,
    noite: Option<crate::platform::NoitePlatform>,
    interval: std::time::Duration,
    guard: std::sync::Arc<tokio::sync::Mutex<()>>,
    backoff: std::sync::Arc<tokio::sync::Mutex<crate::platform::usage::FeedBackoff>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut timer = tokio::time::interval(interval);
        // A tick that overruns its interval (slow upstream) skips the
        // missed beats instead of bursting catch-up consumes at it.
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            timer.tick().await;
            let now_ms = chrono::Utc::now().timestamp_millis();
            if let Err(err) = consume_feed(&pool, noite.as_ref(), now_ms, &guard, &backoff).await {
                tracing::warn!("usage feed ticker: hosted usage feed failed: {err:#}");
            }
        }
    })
}

/// Hosted storage peak for `account_id` in `month` (`YYYY-MM`): the
/// largest single app's same-window `d1_bytes + r2_bytes` sum over the
/// account's hosted gauge records that month. This follows the existing
/// summary definition the console shows ("Largest app storage footprint
/// seen this month", `account.tsx`) — a per-app peak, not an owner-wide
/// total across apps. Gauges from different windows are never added
/// together — a peak fabricated across hours would overstate usage that
/// never coexisted — so a window holding only one kind contributes that
/// kind alone (an honest under-read, never an invention). The caller
/// takes the max with the native `usage_month` peak.
pub async fn hosted_storage_peak_on_month(
    pool: &sqlx::SqlitePool,
    account_id: &str,
    month: &str,
) -> anyhow::Result<u64> {
    let peak: Option<i64> = sqlx::query_scalar(
        "SELECT MAX(window_total) FROM (\
           SELECT SUM(value) AS window_total FROM app_usage_record \
           WHERE owner_id = ?1 AND kind IN ('d1_bytes', 'r2_bytes') \
             AND substr(window, 1, 7) = ?2 \
           GROUP BY app_id, window\
         )",
    )
    .bind(account_id)
    .bind(month)
    .fetch_optional(pool)
    .await?;
    Ok(peak.unwrap_or(0).max(0) as u64)
}

/// The hourly plan-limits sweep: request rollup + soft-cap email, storage
/// freeze. A missed tick only delays mail and flags; the next tick catches
/// up (the rollup watermark never double-counts).
pub fn spawn_limits_sweep(deps: LimitsSweep) -> tokio::task::JoinHandle<()> {
    // One guard serializes every feed consume (hourly sweep and the
    // frequent ticker below) so two ticks never page the same cursor at
    // once and race the checkpoint. One backoff state backs both off
    // together after a failure.
    let feed_guard = std::sync::Arc::new(tokio::sync::Mutex::new(()));
    let feed_backoff = std::sync::Arc::new(tokio::sync::Mutex::new(
        crate::platform::usage::FeedBackoff::default(),
    ));
    spawn_feed_ticker(
        deps.pool.clone(),
        deps.noite.clone(),
        FEED_TICK_INTERVAL,
        feed_guard.clone(),
        feed_backoff.clone(),
    );
    tokio::spawn(async move {
        let mut timer = tokio::time::interval(std::time::Duration::from_secs(3600));
        loop {
            timer.tick().await;
            let now_ms = chrono::Utc::now().timestamp_millis();
            // Hosted metering first: the storage pass below reads the rows
            // this tick applied. A missed feed tick only delays a gauge; the
            // cursor makes the next tick resume without double-charging.
            match consume_feed(
                &deps.pool,
                deps.noite.as_ref(),
                now_ms,
                &feed_guard,
                &feed_backoff,
            )
            .await
            {
                Ok(counts) if counts.records > 0 => tracing::info!(
                    records = counts.records,
                    mapped = counts.mapped,
                    unknown = counts.unknown_project,
                    "limits sweep: applied hosted usage records"
                ),
                Ok(_) => {}
                Err(err) => tracing::warn!("limits sweep: hosted usage feed failed: {err:#}"),
            }
            let month = current_month();
            match rollup_requests(&deps.pool, &month).await {
                Ok(0) => {}
                Ok(n) => tracing::info!(owners = n, "limits sweep: rolled up request counts"),
                Err(err) => tracing::warn!("limits sweep: request rollup failed: {err:#}"),
            }
            match check_requests_caps(&deps, &month, now_ms).await {
                Ok(0) => {}
                Ok(n) => tracing::info!(mailed = n, "limits sweep: request cap emails"),
                Err(err) => tracing::warn!("limits sweep: request cap check failed: {err:#}"),
            }
            match check_storage(&deps, now_ms).await {
                Ok((0, 0)) => {}
                Ok((frozen, unfrozen)) => {
                    tracing::info!(frozen, unfrozen, "limits sweep: storage freeze pass")
                }
                Err(err) => tracing::warn!("limits sweep: storage check failed: {err:#}"),
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A refused tick arms the shared backoff, and an armed backoff skips
    /// the feed call instead of redialing: the skip still succeeds so the
    /// hourly sweep rolls up native minutes regardless. A closed loopback
    /// port refuses fast and deterministically.
    #[tokio::test]
    async fn feed_backoff_skips_after_a_refused_tick() {
        let pool = pool().await;
        let noite = crate::platform::NoitePlatform::for_tests("http://127.0.0.1:1");
        let guard = tokio::sync::Mutex::new(());
        let backoff = tokio::sync::Mutex::new(crate::platform::usage::FeedBackoff::default());
        let now = 1_000_000i64;
        let err = consume_feed(&pool, Some(&noite), now, &guard, &backoff)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("usage feed"), "{err:?}");
        assert_eq!(backoff.lock().await.failures(), 1);

        // The skip itself is deterministic: an armed gate with a failing
        // backend still returns empty success without dialing.
        let armed = tokio::sync::Mutex::new(crate::platform::usage::FeedBackoff::default());
        armed.lock().await.record_err(now, 30_000);
        let counts = consume_feed(&pool, Some(&noite), now + 1_000, &guard, &armed)
            .await
            .unwrap();
        assert_eq!(counts, crate::platform::usage::Counts::default());
        assert_eq!(armed.lock().await.failures(), 1);
    }

    #[test]
    fn free_is_the_default_plan_shape() {
        assert!(!is_pro("free"));
        assert!(!is_pro(""));
        assert!(!is_pro("team"));
        assert!(is_pro("pro"));
    }

    #[test]
    fn approved_table_numbers() {
        assert_eq!(app_limit("free"), 2);
        assert_eq!(app_limit("pro"), 20);
        assert_eq!(change_limit("free"), 40);
        assert_eq!(change_limit("pro"), 1_000);
        assert_eq!(build_minutes_limit("free"), 30);
        assert_eq!(build_minutes_limit("pro"), 300);
        assert_eq!(collaborator_limit("free"), 0);
        assert_eq!(collaborator_limit("pro"), 10);
        assert_eq!(backups_keep("free"), 3);
        assert_eq!(backups_keep("pro"), 30);
        assert_eq!(requests_cap("free"), 100_000);
        assert_eq!(requests_cap("pro"), 5_000_000);
        assert_eq!(notify_limit("free"), 20);
        assert_eq!(notify_limit("pro"), 500);
    }

    #[test]
    fn sleep_is_15_min_free_and_host_default_pro() {
        let host = std::time::Duration::from_secs(1800);
        assert_eq!(
            sleep_after("free", host),
            std::time::Duration::from_secs(900)
        );
        assert_eq!(sleep_after("pro", host), host);
    }

    async fn pool() -> sqlx::SqlitePool {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("limits.sqlite"))
            .await
            .unwrap();
        std::mem::forget(dir);
        pool
    }

    async fn seed_user(pool: &sqlx::SqlitePool, id: &str, plan: &str) {
        sqlx::query("INSERT INTO user (id, email, plan, lastActiveAt, createdAt, updatedAt) VALUES (?1, ?2, ?3, 0, 0, 0)")
            .bind(id)
            .bind(format!("{id}@example.com"))
            .bind(plan)
            .execute(pool)
            .await
            .unwrap();
    }

    async fn seed_app(pool: &sqlx::SqlitePool, id: &str, slug: &str, owner: &str) {
        sqlx::query(
            "INSERT INTO app (id, slug, owner_id, uid, port, internal_port, \
             last_activity_at, created_at) \
             VALUES (?1, ?2, ?3, 300001, 20001, 20002, 0, 0)",
        )
        .bind(id)
        .bind(slug)
        .bind(owner)
        .execute(pool)
        .await
        .unwrap();
    }

    fn sweep_deps(
        pool: sqlx::SqlitePool,
        store: crate::store::Store,
        sender: crate::auth::EmailSender,
    ) -> LimitsSweep {
        LimitsSweep {
            pool,
            store,
            sender,
            issuer: "https://outer.now".to_string(),
            unsub_key: vec![0u8; 32],
            billing: crate::billing::BillingState::Disabled {
                platform_base: "https://outer.now".to_string(),
            },
            noite: None,
        }
    }

    #[tokio::test]
    async fn rollup_never_double_counts_a_minute() {
        let pool = pool().await;
        seed_user(&pool, "a1", "free").await;
        seed_app(&pool, "app1", "shop", "a1").await;
        let minute = 1_700_000_000_000i64 / 60_000;
        sqlx::query("INSERT INTO metric_minute (app_id, minute, requests) VALUES ('app1', ?1, 7)")
            .bind(minute)
            .execute(&pool)
            .await
            .unwrap();
        let month = "2024-01".to_string();
        assert_eq!(rollup_requests(&pool, &month).await.unwrap(), 1);
        let total: i64 = sqlx::query_scalar(
            "SELECT requests FROM usage_month WHERE userId = 'a1' AND month = '2024-01'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(total, 7);
        // A second rollup counts nothing new.
        assert_eq!(rollup_requests(&pool, &month).await.unwrap(), 0);
        let total: i64 = sqlx::query_scalar(
            "SELECT requests FROM usage_month WHERE userId = 'a1' AND month = '2024-01'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(total, 7, "the watermark holds: no double count");
    }
    #[tokio::test]
    async fn rollup_counts_minutes_arriving_mid_pass_on_the_next_tick() {
        // A minute row inserted while the upserts run must not move the
        // watermark past itself unsummed: the pass snapshots its universe
        // first and the newcomer waits for the next tick.
        let pool = pool().await;
        seed_user(&pool, "a1", "free").await;
        seed_app(&pool, "app1", "shop", "a1").await;
        let minute = 1_700_000_000_000i64 / 60_000;
        sqlx::query("INSERT INTO metric_minute (app_id, minute, requests) VALUES ('app1', ?1, 7)")
            .bind(minute)
            .execute(&pool)
            .await
            .unwrap();
        // A row landing mid-pass, after the aggregate but before the cursor
        // advance: the trigger fires on the pass's own `usage_month` upsert.
        sqlx::query(
            "CREATE TRIGGER rollup_midpass AFTER INSERT ON usage_month FOR EACH ROW \
             BEGIN INSERT INTO metric_minute (app_id, minute, requests) \
             VALUES ('app1', 1_700_000_000_000 / 60000 + 10, 5); END",
        )
        .execute(&pool)
        .await
        .unwrap();
        let month = "2024-01".to_string();
        assert_eq!(rollup_requests(&pool, &month).await.unwrap(), 1);
        let cursor: i64 =
            sqlx::query_scalar("SELECT last_minute FROM usage_rollup_cursor WHERE id = 'requests'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            cursor, minute,
            "the watermark stops at the snapshot, not past it"
        );
        // The mid-pass arrival is still unsummed; the next tick counts it.
        assert_eq!(rollup_requests(&pool, &month).await.unwrap(), 1);
        let total: i64 = sqlx::query_scalar(
            "SELECT requests FROM usage_month WHERE userId = 'a1' AND month = '2024-01'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(total, 12, "no minute is skipped by a mid-pass arrival");
        sqlx::query("DROP TRIGGER rollup_midpass")
            .execute(&pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn rollup_failure_counts_nothing_and_recovers_exactly_once() {
        // Two owners aggregate in one pass; the second upsert aborts. The
        // whole pass must roll back (no partial count for the first owner),
        // so the retry after the failure counts every minute exactly once.
        let pool = pool().await;
        seed_user(&pool, "a1", "free").await;
        seed_user(&pool, "a2", "free").await;
        seed_app(&pool, "app1", "shop", "a1").await;
        // The shared helper hardcodes ports, so the second app seeds
        // directly with its own.
        sqlx::query(
            "INSERT INTO app (id, slug, owner_id, uid, port, internal_port, \
             last_activity_at, created_at) \
             VALUES ('app2', 'mall', 'a2', 300002, 20003, 20004, 0, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        let minute = 1_700_000_000_000i64 / 60_000;
        for (app, requests) in [("app1", 7), ("app2", 5)] {
            sqlx::query("INSERT INTO metric_minute (app_id, minute, requests) VALUES (?1, ?2, ?3)")
                .bind(app)
                .bind(minute)
                .bind(requests)
                .execute(&pool)
                .await
                .unwrap();
        }
        sqlx::query(
            "CREATE TRIGGER rollup_boom BEFORE INSERT ON usage_month \
             WHEN NEW.userId = 'a2' BEGIN SELECT RAISE(ABORT, 'boom'); END",
        )
        .execute(&pool)
        .await
        .unwrap();
        let month = "2024-01".to_string();
        assert!(
            rollup_requests(&pool, &month).await.is_err(),
            "the aborted upsert fails the pass"
        );
        let rows: Vec<(String, i64)> =
            sqlx::query_as("SELECT userId, requests FROM usage_month WHERE month = '2024-01'")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert!(
            rows.is_empty(),
            "a failed pass counts nothing, not even the first owner: {rows:?}"
        );
        sqlx::query("DROP TRIGGER rollup_boom")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(rollup_requests(&pool, &month).await.unwrap(), 2);
        let total: i64 =
            sqlx::query_scalar("SELECT SUM(requests) FROM usage_month WHERE month = '2024-01'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(total, 12, "the retry counts every minute exactly once");
        assert_eq!(rollup_requests(&pool, &month).await.unwrap(), 0);
        let total: i64 =
            sqlx::query_scalar("SELECT SUM(requests) FROM usage_month WHERE month = '2024-01'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(total, 12, "no double count after recovery");
    }

    #[tokio::test]
    async fn sweep_records_its_r2_measurement_only_when_none_is_stored() {
        let pool = pool().await;
        seed_user(&pool, "a1", "free").await;
        seed_app(&pool, "app1", "shop", "a1").await;
        let store = crate::store::Store::memory();
        store
            .put("fleets/shop/r2/assets/logo.png", vec![0u8; 100])
            .await
            .unwrap();
        let (sender, _codes) = capture_sender();
        let deps = sweep_deps(pool.clone(), store, sender);
        assert_eq!(
            check_storage(&deps, 1_700_000_000_000).await.unwrap(),
            (0, 0)
        );
        let measured: Option<i64> =
            sqlx::query_scalar("SELECT r2_measured_bytes FROM app WHERE id = 'app1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(measured, Some(100), "the sweep fills a missing measurement");
        // A stored value is left alone: the upload/delete paths own it after
        // the first fill, and the freeze decision always uses live sizing.
        sqlx::query("UPDATE app SET r2_measured_bytes = 40 WHERE id = 'app1'")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            check_storage(&deps, 1_700_000_000_001).await.unwrap(),
            (0, 0)
        );
        let measured: Option<i64> =
            sqlx::query_scalar("SELECT r2_measured_bytes FROM app WHERE id = 'app1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            measured,
            Some(40),
            "a stored measurement is never overwritten"
        );
    }

    #[tokio::test]
    async fn d1_over_cap_freezes_and_back_under_unfreezes() {
        let pool = pool().await;
        seed_user(&pool, "a1", "free").await;
        seed_app(&pool, "app1", "shop", "a1").await;
        let store = crate::store::Store::memory();
        let (sender, _codes) = capture_sender();
        let deps = sweep_deps(pool.clone(), store, sender);
        // A fresh free app stays writable.
        assert_eq!(
            check_storage(&deps, 1_700_000_000_000).await.unwrap(),
            (0, 0)
        );
        assert!(!storage_frozen(&pool, "app1").await.unwrap());
        // A dump over the 100 MB Free D1 cap freezes the app read-only.
        sqlx::query(
            "INSERT INTO d1_backup (id, app_id, binding, store_key, created_at, size_bytes) \
             VALUES ('b1', 'app1', 'DB', 'outer/backups/shop/1-DB.sql', 1, 200 * 1024 * 1024)",
        )
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(
            check_storage(&deps, 1_700_000_000_000).await.unwrap(),
            (1, 0)
        );
        assert!(storage_frozen(&pool, "app1").await.unwrap());
        // Re-running while over the cap does not re-freeze (no second mail).
        assert_eq!(
            check_storage(&deps, 1_700_000_000_001).await.unwrap(),
            (0, 0)
        );
        // Back under the cap unfreezes.
        sqlx::query("DELETE FROM d1_backup WHERE id = 'b1'")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            check_storage(&deps, 1_700_000_000_002).await.unwrap(),
            (0, 1)
        );
        assert!(!storage_frozen(&pool, "app1").await.unwrap());
    }

    pub(crate) fn capture_sender() -> (
        crate::auth::EmailSender,
        std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, String>>>,
    ) {
        let codes = std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
        (
            crate::auth::EmailSender::Capture {
                codes: codes.clone(),
            },
            codes,
        )
    }
}

#[cfg(test)]
mod hosted_storage_tests {
    use super::*;

    async fn pool() -> sqlx::SqlitePool {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("hosted-limits.sqlite"))
            .await
            .unwrap();
        std::mem::forget(dir);
        pool
    }

    async fn seed(pool: &sqlx::SqlitePool, frozen: bool) {
        sqlx::query(
            "INSERT INTO user (id, email, plan, lastActiveAt, createdAt, updatedAt) \
             VALUES ('a1','a1@example.com','free',0,0,0)",
        )
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO app (id, slug, owner_id, uid, port, internal_port, \
             last_activity_at, created_at, platform, noite_project_id) \
             VALUES ('app1','shop','a1',300001,20001,20002,0,0,'noite','hosted-app1')",
        )
        .execute(pool)
        .await
        .unwrap();
        if frozen {
            freeze_storage(pool, "app1", "prior hosted measurement", 1)
                .await
                .unwrap();
        }
    }

    fn deps(pool: sqlx::SqlitePool) -> LimitsSweep {
        let (sender, _) = super::tests::capture_sender();
        LimitsSweep {
            pool,
            store: crate::store::Store::memory(),
            sender,
            issuer: "https://outer.now".to_string(),
            unsub_key: vec![0u8; 32],
            billing: crate::billing::BillingState::Disabled {
                platform_base: "https://outer.now".to_string(),
            },
            noite: None,
        }
    }

    async fn gauge(
        pool: &sqlx::SqlitePool,
        kind: &str,
        window: &str,
        sampled_at: Option<&str>,
        value: i64,
    ) {
        sqlx::query(
            "INSERT INTO app_usage_record \
             (app_id, owner_id, project_id, kind, window, record_id, value, sampled_at, \
              updated_at) \
             VALUES ('app1','a1','hosted-app1',?1,?2,?1 || ':hosted-app1:' || ?2,?3,?4,1) \
             ON CONFLICT(app_id, kind, window, record_id) DO UPDATE SET \
               value = excluded.value, sampled_at = excluded.sampled_at",
        )
        .bind(kind)
        .bind(window)
        .bind(value)
        .bind(sampled_at)
        .execute(pool)
        .await
        .unwrap();
    }

    fn iso(ms: i64) -> String {
        chrono::DateTime::from_timestamp_millis(ms)
            .unwrap()
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string()
    }

    /// The current hour and a sample two hours before `now`, the way Noite
    /// windows the R2 gauge and stamps a D1 sample.
    fn hour(now: i64) -> String {
        iso(now - now.rem_euclid(3_600_000))
    }

    #[tokio::test]
    async fn hosted_freeze_is_preserved_without_an_authoritative_sample() {
        let pool = pool().await;
        seed(&pool, true).await;
        let d = deps(pool.clone());
        assert_eq!(check_storage(&d, 1_700_000_000_000).await.unwrap(), (0, 0));
        assert!(storage_frozen(&pool, "app1").await.unwrap());
    }

    #[tokio::test]
    async fn real_r2_can_freeze_but_missing_d1_never_unfreezes() {
        let pool = pool().await;
        seed(&pool, false).await;
        let d = deps(pool.clone());
        let now = 1_700_000_000_000;
        let window = hour(now);
        gauge(
            &pool,
            "r2_bytes",
            &window,
            None,
            r2_cap_bytes("free") as i64 + 1,
        )
        .await;
        assert_eq!(check_storage(&d, now).await.unwrap(), (1, 0));
        assert!(storage_frozen(&pool, "app1").await.unwrap());

        gauge(&pool, "r2_bytes", &window, None, 1).await;
        assert_eq!(check_storage(&d, now + 1_000).await.unwrap(), (0, 0));
        assert!(
            storage_frozen(&pool, "app1").await.unwrap(),
            "a missing D1 meter keeps the freeze in place"
        );

        gauge(&pool, "d1_bytes", &window, Some(&iso(now)), 1).await;
        assert_eq!(check_storage(&d, now + 2_000).await.unwrap(), (0, 1));
        assert!(!storage_frozen(&pool, "app1").await.unwrap());
    }

    #[tokio::test]
    async fn stale_or_overdue_samples_never_clear_a_freeze() {
        let pool = pool().await;
        seed(&pool, true).await;
        let d = deps(pool.clone());
        let now = 1_700_000_000_000;
        let stale_window = hour(now - 3 * 3_600_000);
        gauge(&pool, "r2_bytes", &stale_window, None, 1).await;
        gauge(
            &pool,
            "d1_bytes",
            &stale_window,
            Some(&iso(now - 3 * 3_600_000)),
            1,
        )
        .await;
        assert_eq!(
            check_storage(&d, now).await.unwrap(),
            (0, 0),
            "aged samples are unknown, not under-cap evidence"
        );
        assert!(storage_frozen(&pool, "app1").await.unwrap());

        // A D1 row with no sampledAt is unknown even in the current hour.
        let window = hour(now);
        gauge(&pool, "r2_bytes", &window, None, 1).await;
        gauge(&pool, "d1_bytes", &window, None, 1).await;
        assert_eq!(check_storage(&d, now + 1_000).await.unwrap(), (0, 0));
        assert!(
            storage_frozen(&pool, "app1").await.unwrap(),
            "an unverified D1 sample is not authoritative"
        );
    }

    /// The summary peak sums `d1_bytes + r2_bytes` only within one
    /// (app, window); larger gauges in other hours never add together,
    /// and other owners/months never count.
    #[tokio::test]
    async fn hosted_storage_peak_sums_only_same_window_gauges() {
        let pool = pool().await;
        seed(&pool, false).await;
        // Same window: 300 + 200 = 500 is the peak candidate.
        gauge(&pool, "d1_bytes", "2026-12-10T01:00:00Z", None, 300).await;
        gauge(&pool, "r2_bytes", "2026-12-10T01:00:00Z", None, 200).await;
        // Other windows hold larger single gauges (400) that must not be
        // added to the 01:00 window or to each other.
        gauge(&pool, "d1_bytes", "2026-12-10T02:00:00Z", None, 400).await;
        gauge(&pool, "r2_bytes", "2026-12-11T01:00:00Z", None, 450).await;
        // Another month and another owner must not leak in.
        gauge(&pool, "r2_bytes", "2026-11-10T01:00:00Z", None, 999_999).await;
        sqlx::query(
            "INSERT INTO app_usage_record \
             (app_id, owner_id, project_id, kind, window, record_id, value, updated_at) \
             VALUES ('app1','other','hosted-app1','r2_bytes','2026-12-10T03:00:00Z','x',999999,1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(
            hosted_storage_peak_on_month(&pool, "a1", "2026-12")
                .await
                .unwrap(),
            500
        );
        assert_eq!(
            hosted_storage_peak_on_month(&pool, "nobody", "2026-12")
                .await
                .unwrap(),
            0
        );
    }

    /// The frequent ticker lands feed records without waiting for the
    /// hourly sweep, so build admission sees them on its own cadence.
    #[tokio::test]
    async fn feed_ticker_lands_records_between_hourly_sweeps() {
        let pool = pool().await;
        seed(&pool, false).await;
        crate::platform::usage::sync_project_owner(&pool, "app1", 1)
            .await
            .unwrap();
        let hit = std::sync::Arc::new(tokio::sync::Notify::new());
        let hit_seen = hit.clone();
        let page = serde_json::json!({
            "feedVersion": 3,
            "records": [{
                "project": "hosted-app1",
                "kind": "build_ms",
                "window": "2026-12-10T01:00:00Z",
                "value": 500,
                "recordId": "build_ms:deploy:ticker1",
                "builderMs": 120
            }],
            "resumeCursor": "ticker-cursor"
        });
        let app = axum::Router::new().route(
            "/api/v1/usage",
            axum::routing::get(move |uri: axum::http::Uri| {
                let hit = hit_seen.clone();
                let page = page.clone();
                async move {
                    hit.notify_one();
                    if uri.query().unwrap_or_default().contains("since=") {
                        axum::Json(serde_json::json!({"feedVersion": 3, "records": []}))
                    } else {
                        axum::Json(page)
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind usage stub");
        let addr = listener.local_addr().expect("usage stub addr");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let noite = crate::platform::NoitePlatform::for_tests(&format!("http://{addr}"));
        let guard = std::sync::Arc::new(tokio::sync::Mutex::new(()));
        let backoff = std::sync::Arc::new(tokio::sync::Mutex::new(
            crate::platform::usage::FeedBackoff::default(),
        ));
        let ticker = spawn_feed_ticker(
            pool.clone(),
            Some(noite),
            std::time::Duration::from_millis(10),
            guard,
            backoff,
        );
        tokio::time::timeout(std::time::Duration::from_secs(10), hit.notified())
            .await
            .expect("ticker consumed the feed");
        // The record lands asynchronously after the stub hit; poll the
        // ledger the admission path reads until the tick applies it.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let used = build_ms_used_total_on(&pool, "a1", "2026-12-10")
                .await
                .unwrap();
            if used == 120 {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "ticker never landed the build record (used={used})"
            );
            tokio::task::yield_now().await;
        }
        ticker.abort();
        server.abort();
    }
}
