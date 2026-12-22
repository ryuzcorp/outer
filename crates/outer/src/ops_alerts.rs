//! Operator alerts (L-24): mail to `OUTER_ADMIN_EMAILS` when the platform
//! itself needs attention. Owner-facing mail lives in [`crate::alerts`];
//! this module is the same managed path per admin: one shared bound of at
//! most one mail per alert key per 24 h for EVERY kind (a flapping
//! condition pages once, it never mails on every flap), bodies that never
//! carry secrets — counts, slugs and truncated error summaries only, never
//! tokens, keys or recipient addresses — and the same opt-out footer plus
//! `List-Unsubscribe` headers, gated by the `ops` scope (admins only).
//!
//! The eight triggers:
//!
//! | kind | source |
//! | --- | --- |
//! | `ops_snapshot` | the state-sync tick's last error (polled, not hooked) |
//! | `ops_disk` | free space on `OUTER_DATA` below a ratio or a byte floor |
//! | `ops_email` | Cloudflare Email Service failures, 429 included |
//! | `ops_jev` | the moderation classifier failing for over 15 minutes |
//! | `ops_suspended` | an app in `suspended` moderation state |
//! | `ops_queue` | non-terminal deploy rows over a depth threshold |
//! | `ops_email_budget_warn` | this UTC month's sends at 80 % of the 3,000 cap |
//! | `ops_email_budget_crit` | this UTC month's sends at 95 % of the 3,000 cap |
//! | `ops_usage_stale` | the hosted usage feed has not applied for over six hours |
//!
//! Jev and email outages are tracked in the `ops_heartbeat` table: the
//! classify call sites and the email sender record ok/err, and the sweep
//! below decides from `first_err_ms` + `consecutive_failures`. Every
//! decision function takes `now` explicitly; tests run them on a fake
//! clock, following the [`crate::alerts`] pattern.

use std::path::{Path, PathBuf};
use std::time::Duration;

use sqlx::SqlitePool;

use crate::auth::EmailSender;
use crate::store::snapshot::{SnapshotStatus, StateSync};

/// Dedupe ledger kinds. The shared `alert_send` table carries them, with an
/// `ops:` subject namespace so operator rows never collide with owner rows.
pub const KIND_SNAPSHOT: &str = "ops_snapshot";
pub const KIND_DISK: &str = "ops_disk";
pub const KIND_EMAIL: &str = "ops_email";
pub const KIND_JEV: &str = "ops_jev";
pub const KIND_SUSPENDED: &str = "ops_suspended";
/// The monthly email budget crossed 80 % (`ops:email-budget-80` subject).
pub const KIND_EMAIL_BUDGET_WARN: &str = "ops_email_budget_warn";
/// The monthly email budget crossed 95 % (`ops:email-budget-95` subject).
pub const KIND_EMAIL_BUDGET_CRIT: &str = "ops_email_budget_crit";
/// The hosted usage feed has not applied for over six hours
/// (`ops:usage-stale` subject).
pub const KIND_USAGE_STALE: &str = "ops_usage_stale";

/// Thresholds for the operator sweep. Parsed once from the environment in
/// [`crate::config`] (`OUTER_OPS_*`); tests build it literally.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpsAlertConfig {
    /// Alert when free space on `OUTER_DATA` drops below this percent.
    pub disk_free_pct: u64,
    /// Alert when free space on `OUTER_DATA` drops below these bytes.
    pub disk_free_min_bytes: u64,
    /// Alert when Jev has failed continuously for this long.
    pub jev_outage: Duration,
    /// Alert when the hosted usage feed has not applied for this long.
    pub usage_stale: Duration,
    /// At most one mail per alert key per this window, for every kind: a
    /// flapping condition pages once, it never mails on every flap.
    pub cooldown: Duration,
}

impl Default for OpsAlertConfig {
    fn default() -> Self {
        Self {
            disk_free_pct: 10,
            disk_free_min_bytes: 5 * 1024 * 1024 * 1024,
            jev_outage: Duration::from_secs(900),
            usage_stale: Duration::from_secs(6 * 3600),
            cooldown: Duration::from_secs(24 * 3600),
        }
    }
}

/// Everything one sweep tick needs: explicit dependencies, no globals.
pub struct OpsCtx<'a> {
    pub pool: &'a SqlitePool,
    pub sync: &'a StateSync,
    pub sender: &'a EmailSender,
    pub admins: &'a [String],
    pub cfg: &'a OpsAlertConfig,
    pub data_dir: &'a Path,
    pub issuer: &'a str,
    pub key: &'a [u8],
}

/// The email sender's failure hook: [`EmailSender::post`] records every
/// Cloudflare send into `ops_heartbeat(kind = 'ops_email')` through this.
/// Success clears the streak; any transport, 429 or provider refusal starts
/// or extends it. Per-recipient bounces are not provider outages and stay
/// out. Best effort: recording never fails the send.
#[derive(Clone, Debug)]
pub struct OpsMailHook {
    pub pool: SqlitePool,
}

/// One heartbeat row: the last success plus the current failure streak.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Heartbeat {
    pub last_ok_ms: Option<i64>,
    pub first_err_ms: Option<i64>,
    pub last_err_ms: Option<i64>,
    pub consecutive_failures: i64,
    pub detail: Option<String>,
}

/// The failure streak is live: another failure since the last success.
#[allow(clippy::type_complexity)]
pub async fn heartbeat(pool: &SqlitePool, kind: &str) -> Option<Heartbeat> {
    let row: Option<(Option<i64>, Option<i64>, Option<i64>, i64, Option<String>)> = sqlx::query_as(
        "SELECT last_ok_ms, first_err_ms, last_err_ms, consecutive_failures, detail \
         FROM ops_heartbeat WHERE kind = ?1",
    )
    .bind(kind)
    .fetch_optional(pool)
    .await
    .unwrap_or(None);
    row.map(
        |(last_ok_ms, first_err_ms, last_err_ms, consecutive_failures, detail)| Heartbeat {
            last_ok_ms,
            first_err_ms,
            last_err_ms,
            consecutive_failures,
            detail,
        },
    )
}

/// Record a success: clears the failure streak, keeps no detail.
pub async fn record_heartbeat_ok(pool: &SqlitePool, kind: &str, now: i64) {
    if let Err(err) = sqlx::query(
        "INSERT INTO ops_heartbeat (kind, last_ok_ms, first_err_ms, last_err_ms, consecutive_failures, detail) \
         VALUES (?1, ?2, NULL, NULL, 0, NULL) \
         ON CONFLICT(kind) DO UPDATE SET last_ok_ms = ?2, first_err_ms = NULL, last_err_ms = NULL, \
         consecutive_failures = 0, detail = NULL",
    )
    .bind(kind)
    .bind(now)
    .execute(pool)
    .await
    {
        tracing::warn!(kind, error = %format!("{err:#}"), "ops heartbeat ok write failed");
    }
}

/// Record a failure: extends the streak, stamping `first_err_ms` on its
/// first failure. The detail is truncated (bodies carry it) and must never
/// hold a secret; callers pass already-scrubbed provider errors.
pub async fn record_heartbeat_err(pool: &SqlitePool, kind: &str, now: i64, detail: &str) {
    let detail: String = detail.chars().take(300).collect();
    let current = heartbeat(pool, kind).await;
    let first_err_ms = match current {
        Some(hb) if hb.consecutive_failures > 0 => hb.first_err_ms.unwrap_or(now),
        _ => now,
    };
    if let Err(err) = sqlx::query(
        "INSERT INTO ops_heartbeat (kind, last_ok_ms, first_err_ms, last_err_ms, consecutive_failures, detail) \
         VALUES (?1, NULL, ?2, ?3, 1, ?4) \
         ON CONFLICT(kind) DO UPDATE SET first_err_ms = ?2, last_err_ms = ?3, \
         consecutive_failures = consecutive_failures + 1, detail = ?4",
    )
    .bind(kind)
    .bind(first_err_ms)
    .bind(now)
    .bind(&detail)
    .execute(pool)
    .await
    {
        tracing::warn!(kind, error = %format!("{err:#}"), "ops heartbeat err write failed");
    }
}

/// Disk alert decision: free space below the percent threshold OR below the
/// byte floor. A zero-size filesystem (unstatable in tests) never alerts.
pub fn disk_low(free_bytes: u64, total_bytes: u64, cfg: &OpsAlertConfig) -> bool {
    if total_bytes == 0 {
        return false;
    }
    free_bytes.saturating_mul(100) < cfg.disk_free_pct.saturating_mul(total_bytes)
        || free_bytes < cfg.disk_free_min_bytes
}

/// Jev outage decision: a live failure streak older than the outage window.
/// A cleared streak (`consecutive == 0`) or a missing stamp never alerts.
pub fn jev_outage(
    first_err_ms: Option<i64>,
    consecutive_failures: i64,
    now: i64,
    cfg: &OpsAlertConfig,
) -> bool {
    if consecutive_failures <= 0 {
        return false;
    }
    let Some(first) = first_err_ms else {
        return false;
    };
    now.saturating_sub(first) >= cfg.jev_outage.as_millis() as i64
}

/// Email outage decision: a live failure streak whose latest failure is
/// recent (within two cooldowns). Stale streaks stay silent: with no sends
/// attempted there is nothing new to report, and the next success clears
/// the row.
pub fn email_outage(hb: &Heartbeat, now: i64, cfg: &OpsAlertConfig) -> bool {
    if hb.consecutive_failures <= 0 {
        return false;
    }
    let Some(last) = hb.last_err_ms else {
        return false;
    };
    now.saturating_sub(last) <= cfg.cooldown.as_millis() as i64 * 2
}

/// Email budget decisions (L-22): pure in sent/cap, tested on literals.
/// `warn` fires in [80 %, 95 %); `crit` fires at 95 % and above, including
/// the hard cap itself. A zero cap never alerts (unconfigured, not empty).
pub fn email_budget_warn(sent: u64, cap: u64) -> bool {
    cap > 0 && sent * 100 >= cap * 80 && sent * 100 < cap * 95
}

/// Email budget decisions (L-22): pure in sent/cap, tested on literals. See
/// [`email_budget_warn`]: the crit edge at 95 % supersedes the warn.
pub fn email_budget_crit(sent: u64, cap: u64) -> bool {
    cap > 0 && sent * 100 >= cap * 95
}

/// Snapshot failure decision: the sync tick's last error, if any.
pub fn snapshot_failed(status: &SnapshotStatus) -> Option<&str> {
    status.last_error.as_deref()
}

/// Usage-staleness decision: the newest hosted usage applied more than the
/// threshold ago. `None` (the feed never applied) never alerts on its own:
/// a fresh boot or a Noite-disabled install has no cursor row, and the
/// sweep's hosted-app guard skips those anyway. A future stamp (clock skew)
/// reads as fresh, never stale.
pub fn usage_stale(last_applied_ms: Option<i64>, now: i64, cfg: &OpsAlertConfig) -> bool {
    match last_applied_ms {
        None => false,
        Some(last) => now.saturating_sub(last) > cfg.usage_stale.as_millis() as i64,
    }
}

/// Whether any hosted (Noite) app exists: without one there is no feed to
/// be stale, so the staleness check stays silent instead of paging about a
/// cursor row that can never exist.
async fn has_hosted_apps(pool: &SqlitePool) -> bool {
    sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM app WHERE platform = 'noite'")
        .fetch_one(pool)
        .await
        .map(|n| n > 0)
        .unwrap_or(false)
}

/// Free vs total bytes on `path` via `statvfs`. `None` when the path cannot
/// be stated (the sweep skips the disk check, it never alerts on that).
pub fn disk_free(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(path.as_ptr(), &mut stat) } != 0 {
        return None;
    }
    let free = stat.f_bavail as u64 * stat.f_frsize as u64;
    let total = stat.f_blocks as u64 * stat.f_frsize as u64;
    Some((free, total))
}

/// Slugs currently in the `suspended` moderation state.
pub async fn suspended_slugs(pool: &SqlitePool) -> anyhow::Result<Vec<String>> {
    Ok(sqlx::query_scalar(
        "SELECT slug FROM app WHERE moderation_state = 'suspended' ORDER BY slug",
    )
    .fetch_all(pool)
    .await?)
}

fn human_gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / 1_073_741_824.0)
}

fn minutes_ago(now: i64, since: i64) -> i64 {
    now.saturating_sub(since) / 60_000
}

/// Send one operator mail to every non-opted-out admin, recording the
/// dedupe row only when at least one send landed (a dead mailer retries on
/// the next tick instead of going silent). The `(key, kind)` bound is
/// checked once up front — never inside the per-admin loop — so every
/// admin is paged, not just the first. At most one mail per alert key per
/// [`OpsAlertConfig::cooldown`] (24 h by default) for EVERY kind. Never
/// raises. An opted-out admin is skipped, never queued.
async fn notify_ops(ctx: &OpsCtx<'_>, kind: &str, key: &str, subject: &str, body: &str, now: i64) {
    if ctx.admins.is_empty() {
        return;
    }
    let debounced = match crate::alerts::should_send(
        ctx.pool,
        key,
        kind,
        now,
        ctx.cfg.cooldown.as_millis() as i64,
    )
    .await
    {
        Ok(debounced) => debounced,
        Err(err) => {
            tracing::warn!(kind, error = %format!("{err:#}"), "ops alert debounce lookup failed");
            return;
        }
    };
    if !debounced {
        return;
    }
    let mut sent = 0;
    for admin in ctx.admins {
        let user_id: Option<String> = sqlx::query_scalar("SELECT id FROM user WHERE email = ?1")
            .bind(admin)
            .fetch_optional(ctx.pool)
            .await
            .unwrap_or(None);
        let alert_ctx = crate::alerts::Ctx {
            pool: ctx.pool,
            sender: ctx.sender,
            issuer: ctx.issuer,
            key: ctx.key,
        };
        match crate::alerts::send_managed(
            &alert_ctx,
            crate::alerts::ManagedMail {
                to: admin,
                user_id: user_id.as_deref(),
                scope: crate::alerts::SCOPE_OPS,
                subject: subject.to_string(),
                body: body.to_string(),
                why: "You get this because you are an Outer operator admin.",
                manage: None,
                extra_headers: Vec::new(),
                from: None,
                // No per-copy debounce: the shared bound above gates the
                // tick, and every copy still runs its own opt-out check.
                debounce: None,
                now,
            },
        )
        .await
        {
            crate::alerts::SendOutcome::Sent => sent += 1,
            crate::alerts::SendOutcome::Suppressed => {}
            crate::alerts::SendOutcome::Failed => {
                tracing::warn!(kind, admin, "operator alert failed");
            }
        }
    }
    if sent > 0 {
        if let Err(err) = crate::alerts::record_send(ctx.pool, key, kind, now).await {
            tracing::warn!(kind, error = %format!("{err:#}"), "ops alert ledger insert failed");
        }
    } else {
        tracing::info!(
            kind,
            key,
            "operator alert sent to nobody (opt-out or failure)"
        );
    }
}

async fn check_snapshot(ctx: &OpsCtx<'_>, now: i64) {
    let status = ctx.sync.snapshot_status();
    let Some(err) = snapshot_failed(&status) else {
        return;
    };
    let detail: String = err.chars().take(300).collect();
    notify_ops(
        ctx,
        KIND_SNAPSHOT,
        "ops:snapshot",
        "Outer state snapshot failing",
        &format!(
            "The platform state snapshot is failing, so SQLite writes are not reaching the bucket: {detail}\n\n\
             Writes keep serving locally, but a host loss now loses them. Fix the bucket or the owner fence; \
             this pages at most once every 24 hours until the snapshot lands again."
        ),
        now,
    )
    .await;
}

async fn check_disk(ctx: &OpsCtx<'_>, now: i64) {
    let Some((free, total)) = disk_free(ctx.data_dir) else {
        tracing::warn!("ops disk check: cannot stat OUTER_DATA");
        return;
    };
    if !disk_low(free, total, ctx.cfg) {
        return;
    }
    notify_ops(
        ctx,
        KIND_DISK,
        "ops:disk",
        "Outer disk low on OUTER_DATA",
        &format!(
            "Free space on the platform data dir is {free} of {total} total. \
             Snapshots, D1 backups and deploy worktrees all write here; free space or grow the volume.",
            free = human_gib(free),
            total = human_gib(total),
        ),
        now,
    )
    .await;
}

async fn check_email(ctx: &OpsCtx<'_>, now: i64) {
    let hb = match heartbeat(ctx.pool, KIND_EMAIL).await {
        Some(hb) => hb,
        None => return,
    };
    if !email_outage(&hb, now, ctx.cfg) {
        return;
    }
    let detail = hb.detail.as_deref().unwrap_or("no detail recorded");
    notify_ops(
        ctx,
        KIND_EMAIL,
        "ops:email",
        "Outer email sending is failing",
        &format!(
            "{n} consecutive email sends failed ({m} since the last success): {detail}\n\n\
             Sign-in codes, billing mail and alerts all go through hosted Noite instance mail; \
             a 429 here usually means the instance quota is spent. \
             This pages at most once every 24 hours while the outage lasts.",
            n = hb.consecutive_failures,
            m = hb
                .last_ok_ms
                .map(|ok| format!("{} minutes", minutes_ago(now, ok)))
                .unwrap_or_else(|| "never".to_string()),
        ),
        now,
    )
    .await;
}

async fn check_jev(ctx: &OpsCtx<'_>, now: i64) {
    let hb = match heartbeat(ctx.pool, KIND_JEV).await {
        Some(hb) => hb,
        None => return,
    };
    if !jev_outage(hb.first_err_ms, hb.consecutive_failures, now, ctx.cfg) {
        return;
    }
    let detail = hb.detail.as_deref().unwrap_or("no detail recorded");
    notify_ops(
        ctx,
        KIND_JEV,
        "ops:jev",
        "Outer moderation classifier (Jev) unavailable",
        &format!(
            "Jev classification has failed {n} times in a row for {m} minutes: {detail}\n\n\
             Deploys fail closed at the gate while Jev is down; after-live crawls fail open. \
             Check the Cloudflare AI Gateway account and balance. \
             This pages at most once every 24 hours while the outage lasts.",
            n = hb.consecutive_failures,
            m = hb
                .first_err_ms
                .map(|first| minutes_ago(now, first))
                .unwrap_or(0),
        ),
        now,
    )
    .await;
}

async fn check_suspended(ctx: &OpsCtx<'_>, now: i64) {
    let slugs = match suspended_slugs(ctx.pool).await {
        Ok(slugs) => slugs,
        Err(err) => {
            tracing::warn!(error = %format!("{err:#}"), "ops suspended list failed");
            return;
        }
    };
    for slug in &slugs {
        notify_ops(
            ctx,
            KIND_SUSPENDED,
            &format!("ops:suspended:{slug}"),
            &format!("Outer app suspended: {slug}"),
            &format!(
                "{slug} is suspended and visitors see the suspended page. \
                 Review it in the admin moderation queue; this pages at most once every 24 hours per app while it stays suspended."
            ),
            now,
        )
        .await;
    }
}

/// The hosted usage feed check: when hosted apps exist but the feed has not
/// applied for over the threshold, page the operator. Build-minutes
/// admission, the storage freeze and the usage ledger all read the feed's
/// rows, so a stale feed silently under-reads them; the mail names the lag
/// in hours and points at the feed, never at any app or owner. `now` is
/// injected (tests run it on a fake clock).
async fn check_usage(ctx: &OpsCtx<'_>, now: i64) {
    if !has_hosted_apps(ctx.pool).await {
        return;
    }
    let last = crate::platform::usage::last_applied_ms(ctx.pool).await;
    if !usage_stale(last, now, ctx.cfg) {
        return;
    }
    let hours = last.map(|t| minutes_ago(now, t) / 60).unwrap_or(-1);
    notify_ops(
        ctx,
        KIND_USAGE_STALE,
        "ops:usage-stale",
        "Outer hosted usage feed stale",
        &format!(
            "No hosted usage has applied for {hours} h (threshold {t} h). \
             Build-minutes admission, the storage freeze and the usage ledger read the \
             hosted feed's rows, so they are under-reading while it lags. Check the \
             limits sweep logs for `usage feed` refusals and whether Noite's \
             `/api/v1/usage` is inside its deadline; this pages at most once every 24 hours \
             while the feed stays stale.",
            t = ctx.cfg.usage_stale.as_secs() / 3600,
        ),
        now,
    )
    .await;
}

/// The monthly email budget check (L-22): warn at 80 %, crit at 95 %. Both
/// read this UTC month's `email_month` count; neither blocks any send —
/// sign-in codes flow until the [`crate::auth::email::EMAIL_MONTHLY_CAP`]
/// hard cap, where the sender itself refuses with a retry-next-month
/// message. `now` is injected (tests run it on a fake clock).
async fn check_email_budget(ctx: &OpsCtx<'_>, now: i64) {
    use crate::auth::email::{month_key, sent_in_month, EMAIL_MONTHLY_CAP};
    let month = month_key(now);
    let sent = sent_in_month(ctx.pool, &month).await;
    let cap = EMAIL_MONTHLY_CAP;
    if email_budget_crit(sent, cap) {
        notify_ops(
            ctx,
            KIND_EMAIL_BUDGET_CRIT,
            "ops:email-budget-95",
            "Outer email budget critical (95 %)",
            &format!(
                "{sent}/{cap} emails sent in {month} (Cloudflare plan cap). \
                 Sign-in codes keep flowing until the {cap} hard cap; at the cap every send \
                 refuses with a retry-next-month message. Raise the Cloudflare plan or wait \
                 for the month to turn; this pages at most once every 24 hours while over 95 %."
            ),
            now,
        )
        .await;
        return;
    }
    if email_budget_warn(sent, cap) {
        notify_ops(
            ctx,
            KIND_EMAIL_BUDGET_WARN,
            "ops:email-budget-80",
            "Outer email budget at 80 %",
            &format!(
                "{sent}/{cap} emails sent in {month} (Cloudflare plan cap). \
                 Sign-in codes keep flowing until the {cap} hard cap; at the cap every send \
                 refuses with a retry-next-month message. Watch usage or raise the Cloudflare \
                 plan; this pages at most once every 24 hours while over 80 %."
            ),
            now,
        )
        .await;
    }
}

/// One sweep tick: all eight checks. Never raises; a dead mailer or a failed
/// lookup only logs.
pub async fn check_all(ctx: &OpsCtx<'_>, now: i64) {
    check_snapshot(ctx, now).await;
    check_disk(ctx, now).await;
    check_email(ctx, now).await;
    check_email_budget(ctx, now).await;
    check_jev(ctx, now).await;
    check_suspended(ctx, now).await;
    check_usage(ctx, now).await;
}

/// Everything one operator sweep needs, owned for the spawned task.
pub struct OpsSweep {
    pub pool: SqlitePool,
    pub sync: StateSync,
    pub sender: EmailSender,
    pub admins: Vec<String>,
    pub cfg: OpsAlertConfig,
    pub data_dir: PathBuf,
    pub issuer: String,
    pub key: Vec<u8>,
    pub every: Duration,
}

/// Run [`check_all`] every `every`; each tick logs and continues.
pub fn spawn_ops_sweep(sweep: OpsSweep) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(sweep.every);
        loop {
            interval.tick().await;
            let ctx = OpsCtx {
                pool: &sweep.pool,
                sync: &sweep.sync,
                sender: &sweep.sender,
                admins: &sweep.admins,
                cfg: &sweep.cfg,
                data_dir: &sweep.data_dir,
                issuer: &sweep.issuer,
                key: &sweep.key,
            };
            check_all(&ctx, crate::auth::now_ms()).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::test_support::{test_config, test_pool};

    const NOW: i64 = 1_800_000_000_000;

    fn cfg() -> OpsAlertConfig {
        OpsAlertConfig::default()
    }

    const ISSUER: &str = "https://outer.now";
    const KEY: &[u8] = b"outer-test-unsub-key";

    fn ctx<'a>(
        pool: &'a SqlitePool,
        sync: &'a StateSync,
        sender: &'a EmailSender,
        admins: &'a [String],
        cfg: &'a OpsAlertConfig,
        data_dir: &'a Path,
    ) -> OpsCtx<'a> {
        OpsCtx {
            pool,
            sync,
            sender,
            admins,
            cfg,
            data_dir,
            issuer: ISSUER,
            key: KEY,
        }
    }

    async fn seed_user(pool: &SqlitePool, id: &str, email: &str) {
        sqlx::query(
            "INSERT INTO user (id, email, lastActiveAt, createdAt, updatedAt) \
             VALUES (?1, ?2, 0, 0, 0)",
        )
        .bind(id)
        .bind(email)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn seed_app(pool: &SqlitePool, id: &str, slug: &str, owner: &str) {
        sqlx::query(
            "INSERT INTO app (id, slug, owner_id, uid, port, internal_port, \
                          last_activity_at, created_at) \
             VALUES (?1, ?2, ?3, 10001, 18101, 18102, 0, 0)",
        )
        .bind(id)
        .bind(slug)
        .bind(owner)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn ledger_count(pool: &SqlitePool, kind: &str) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM alert_send WHERE kind = ?1")
            .bind(kind)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[test]
    fn disk_low_fires_on_ratio_or_floor() {
        let cfg = cfg();
        // 6 % free on a 100 GiB volume: under the 10 % ratio.
        assert!(disk_low(
            6 * 1024 * 1024 * 1024,
            100 * 1024 * 1024 * 1024,
            &cfg
        ));
        // 20 % free on a 10 GiB volume is 2 GiB: over the ratio, under the
        // 5 GiB floor.
        assert!(disk_low(
            2 * 1024 * 1024 * 1024,
            10 * 1024 * 1024 * 1024,
            &cfg
        ));
        // Plenty free on both axes: silent.
        assert!(!disk_low(
            20 * 1024 * 1024 * 1024,
            100 * 1024 * 1024 * 1024,
            &cfg
        ));
        // Exactly at the ratio with room on the floor: silent.
        assert!(!disk_low(
            10 * 1024 * 1024 * 1024,
            100 * 1024 * 1024 * 1024,
            &cfg
        ));
        // An unstatable filesystem never alerts.
        assert!(!disk_low(0, 0, &cfg));
    }

    #[test]
    fn jev_outage_needs_a_live_streak_past_the_window() {
        let cfg = cfg();
        let window = cfg.jev_outage.as_millis() as i64;
        assert!(!jev_outage(None, 0, NOW, &cfg));
        assert!(!jev_outage(None, 3, NOW, &cfg));
        assert!(!jev_outage(Some(NOW - window + 60_000), 3, NOW, &cfg));
        assert!(jev_outage(Some(NOW - window), 3, NOW, &cfg));
        assert!(jev_outage(Some(NOW - window - 1), 1, NOW, &cfg));
    }

    #[test]
    fn snapshot_failed_passes_the_error_through() {
        let failing = SnapshotStatus {
            owner: true,
            last_upload_secs_ago: None,
            last_error: Some("lineage refused".to_string()),
            consecutive_lineage_refusals: 3,
        };
        assert_eq!(snapshot_failed(&failing), Some("lineage refused"));
        let healthy = SnapshotStatus {
            owner: true,
            last_upload_secs_ago: Some(60),
            last_error: None,
            consecutive_lineage_refusals: 0,
        };
        assert_eq!(snapshot_failed(&healthy), None);
    }

    #[tokio::test]
    async fn heartbeat_streak_starts_continues_and_clears() {
        let pool = test_pool().await;
        assert_eq!(heartbeat(&pool, KIND_JEV).await, None);

        record_heartbeat_err(&pool, KIND_JEV, NOW, "timeout").await;
        let first = heartbeat(&pool, KIND_JEV).await.unwrap();
        assert_eq!(first.consecutive_failures, 1);
        assert_eq!(first.first_err_ms, Some(NOW));
        assert_eq!(first.last_err_ms, Some(NOW));

        record_heartbeat_err(&pool, KIND_JEV, NOW + 60_000, "timeout again").await;
        let second = heartbeat(&pool, KIND_JEV).await.unwrap();
        assert_eq!(second.consecutive_failures, 2);
        assert_eq!(second.first_err_ms, Some(NOW));
        assert_eq!(second.last_err_ms, Some(NOW + 60_000));

        record_heartbeat_ok(&pool, KIND_JEV, NOW + 120_000).await;
        let cleared = heartbeat(&pool, KIND_JEV).await.unwrap();
        assert_eq!(cleared.consecutive_failures, 0);
        assert_eq!(cleared.first_err_ms, None);
    }

    #[tokio::test]
    async fn ops_alert_dedupes_within_the_cooldown() {
        let pool = test_pool().await;
        let (config, codes) = test_config();
        let sync = StateSync::new("test");
        let admins = vec!["ops@example.com".to_string()];
        let cfg = cfg();
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(&pool, &sync, &config.email, &admins, &cfg, dir.path());

        notify_ops(
            &ctx,
            KIND_SUSPENDED,
            "ops:suspended",
            "subject",
            "body",
            NOW,
        )
        .await;
        assert_eq!(ledger_count(&pool, KIND_SUSPENDED).await, 1);
        assert!(codes.lock().unwrap().contains_key("ops@example.com"));

        // Inside the cooldown: silent, no new ledger row.
        codes.lock().unwrap().clear();
        notify_ops(
            &ctx,
            KIND_SUSPENDED,
            "ops:suspended",
            "subject",
            "changed",
            NOW + 1_000,
        )
        .await;
        assert_eq!(ledger_count(&pool, KIND_SUSPENDED).await, 1);
        assert!(!codes.lock().unwrap().contains_key("ops@example.com"));

        // Past the cooldown: sends again.
        notify_ops(
            &ctx,
            KIND_SUSPENDED,
            "ops:suspended",
            "subject",
            "changed",
            NOW + cfg.cooldown.as_millis() as i64,
        )
        .await;
        assert_eq!(ledger_count(&pool, KIND_SUSPENDED).await, 2);
    }

    #[tokio::test]
    async fn suspended_app_mails_once_per_day_per_slug() {
        let pool = test_pool().await;
        let (config, _) = test_config();
        let sync = StateSync::new("test");
        let admins = vec!["ops@example.com".to_string()];
        let cfg = cfg();
        let dir = tempfile::tempdir().unwrap();
        seed_user(&pool, "u1", "owner@example.com").await;
        seed_app(&pool, "app1", "shop", "u1").await;
        sqlx::query("UPDATE app SET moderation_state = 'suspended' WHERE id = 'app1'")
            .execute(&pool)
            .await
            .unwrap();
        let ctx = ctx(&pool, &sync, &config.email, &admins, &cfg, dir.path());

        check_suspended(&ctx, NOW).await;
        assert_eq!(ledger_count(&pool, KIND_SUSPENDED).await, 1);

        check_suspended(&ctx, NOW + 1_000).await;
        assert_eq!(ledger_count(&pool, KIND_SUSPENDED).await, 1);

        // Lifting the suspension stops the daily repeat.
        sqlx::query("UPDATE app SET moderation_state = 'ok' WHERE id = 'app1'")
            .execute(&pool)
            .await
            .unwrap();
        check_suspended(&ctx, NOW + cfg.cooldown.as_millis() as i64).await;
        assert_eq!(ledger_count(&pool, KIND_SUSPENDED).await, 1);
    }

    /// The shared bound gates the tick, not the loop: every healthy admin
    /// is paged (not just the first), an opt-out skips only its own admin,
    /// and a new day pages again — while inside the window nobody is.
    #[tokio::test]
    async fn notify_ops_pages_every_admin_not_just_the_first() {
        let pool = test_pool().await;
        let (config, codes) = test_config();
        let sync = StateSync::new("test-fanout");
        seed_user(&pool, "a1", "first-admin@example.com").await;
        let admins = vec![
            "first-admin@example.com".to_string(),
            "second-admin@example.com".to_string(),
        ];
        let cfg = cfg();
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(&pool, &sync, &config.email, &admins, &cfg, dir.path());
        let day = cfg.cooldown.as_millis() as i64;

        notify_ops(&ctx, KIND_DISK, "ops:disk", "subject", "body", NOW).await;
        assert_eq!(ledger_count(&pool, KIND_DISK).await, 1);
        assert!(codes
            .lock()
            .unwrap()
            .contains_key("first-admin@example.com"));
        assert!(codes
            .lock()
            .unwrap()
            .contains_key("second-admin@example.com"));

        // One admin opts out: the other is still paged, on its own copy.
        crate::alerts::apply_unsubscribe(&pool, KEY, "a1", crate::alerts::SCOPE_OPS, NOW)
            .await
            .unwrap();
        codes.lock().unwrap().clear();
        notify_ops(&ctx, KIND_DISK, "ops:disk", "subject", "body", NOW + day).await;
        assert_eq!(ledger_count(&pool, KIND_DISK).await, 2);
        assert!(!codes
            .lock()
            .unwrap()
            .contains_key("first-admin@example.com"));
        assert!(codes
            .lock()
            .unwrap()
            .contains_key("second-admin@example.com"));

        // Inside the window: nobody, not even the healthy admin.
        codes.lock().unwrap().clear();
        notify_ops(
            &ctx,
            KIND_DISK,
            "ops:disk",
            "subject",
            "body",
            NOW + day + 3_600_000,
        )
        .await;
        assert_eq!(ledger_count(&pool, KIND_DISK).await, 2);
        assert!(codes.lock().unwrap().is_empty());
    }

    /// A failed copy does not cancel the rest: the second admin is still
    /// paged and the bound still records, while an all-failed tick records
    /// nothing and retries.
    #[tokio::test]
    async fn notify_ops_first_failure_still_pages_the_second() {
        let pool = test_pool().await;
        let (base, inbox, server) = fake_email_server().await;
        let sender = EmailSender::noite(
            crate::platform::NoitePlatform::for_tests(&base),
            crate::auth::EmailFrom::parse("Outer <hello@outer.now>"),
        );
        let sync = StateSync::new("test-fanout-fail");
        let cfg = cfg();
        let dir = tempfile::tempdir().unwrap();
        let failing = "ops-ratelimit@example.com".to_string();
        let healthy = "ops-ok@example.com".to_string();

        // A failing first copy does not cancel the rest: the healthy
        // admin is still paged and the bound still records.
        let admins = vec![failing.clone(), healthy.clone()];
        let octx = ctx(&pool, &sync, &sender, &admins, &cfg, dir.path());
        notify_ops(&octx, KIND_DISK, "ops:disk", "subject", "body", NOW).await;
        assert_eq!(
            inbox.delivered.lock().unwrap().clone(),
            vec![healthy.clone()]
        );
        assert_eq!(ledger_count(&pool, KIND_DISK).await, 1);
        inbox.delivered.lock().unwrap().clear();

        // Only the failing admin: nothing lands, nothing records, and the
        // next tick retries instead of going silent for a day.
        let admins = vec![failing.clone()];
        let octx = ctx(&pool, &sync, &sender, &admins, &cfg, dir.path());
        notify_ops(&octx, KIND_EMAIL, "ops:email", "subject", "body", NOW).await;
        assert_eq!(ledger_count(&pool, KIND_EMAIL).await, 0);
        assert!(inbox.delivered.lock().unwrap().is_empty());
        notify_ops(
            &octx,
            KIND_EMAIL,
            "ops:email",
            "subject",
            "body",
            NOW + 3_600_000,
        )
        .await;
        assert_eq!(ledger_count(&pool, KIND_EMAIL).await, 0);
        assert!(inbox.delivered.lock().unwrap().is_empty());

        // The healthy admin joins: its copy lands and the bound records.
        let admins = vec![failing.clone(), healthy.clone()];
        let octx = ctx(&pool, &sync, &sender, &admins, &cfg, dir.path());
        notify_ops(
            &octx,
            KIND_EMAIL,
            "ops:email",
            "subject",
            "body",
            NOW + 7_200_000,
        )
        .await;
        assert_eq!(
            inbox.delivered.lock().unwrap().clone(),
            vec![healthy.clone()]
        );
        assert_eq!(ledger_count(&pool, KIND_EMAIL).await, 1);
        server.abort();
    }

    /// A flapping condition pages once per day: suspend, lift, suspend
    /// again inside the window stays at one mail; only a new day mails
    /// again.
    #[tokio::test]
    async fn flapping_suspension_mails_once_per_day() {
        let pool = test_pool().await;
        let (config, codes) = test_config();
        let sync = StateSync::new("test-flap");
        let admins = vec!["ops@example.com".to_string()];
        let cfg = cfg();
        let dir = tempfile::tempdir().unwrap();
        seed_user(&pool, "u1", "owner@example.com").await;
        seed_app(&pool, "app1", "shop", "u1").await;
        let ctx = ctx(&pool, &sync, &config.email, &admins, &cfg, dir.path());
        let day = cfg.cooldown.as_millis() as i64;
        let suspend = |suspended: bool| {
            sqlx::query("UPDATE app SET moderation_state = ?1 WHERE id = 'app1'")
                .bind(if suspended { "suspended" } else { "ok" })
                .execute(&pool)
        };

        suspend(true).await.unwrap();
        check_suspended(&ctx, NOW).await;
        assert_eq!(ledger_count(&pool, KIND_SUSPENDED).await, 1);
        codes.lock().unwrap().clear();
        // Flap off and back on inside the window: still one mail.
        suspend(false).await.unwrap();
        check_suspended(&ctx, NOW + 1_000).await;
        suspend(true).await.unwrap();
        check_suspended(&ctx, NOW + 2_000).await;
        assert_eq!(ledger_count(&pool, KIND_SUSPENDED).await, 1);
        assert!(!codes.lock().unwrap().contains_key("ops@example.com"));
        // A day later the still-suspended app pages again.
        check_suspended(&ctx, NOW + day).await;
        assert_eq!(ledger_count(&pool, KIND_SUSPENDED).await, 2);
    }

    /// An admin who opted out of the ops scope gets no operator mail;
    /// every other admin still does, with footer and one-click headers.
    #[tokio::test]
    async fn opted_out_admin_gets_no_ops_mail() {
        let pool = test_pool().await;
        let (config, codes) = test_config();
        let sync = StateSync::new("test-ops-optout");
        seed_user(&pool, "a1", "quiet-admin@example.com").await;
        seed_user(&pool, "a2", "loud-admin@example.com").await;
        let admins = vec![
            "quiet-admin@example.com".to_string(),
            "loud-admin@example.com".to_string(),
        ];
        let cfg = cfg();
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(&pool, &sync, &config.email, &admins, &cfg, dir.path());
        crate::alerts::apply_unsubscribe(&pool, KEY, "a1", crate::alerts::SCOPE_OPS, NOW)
            .await
            .unwrap();

        notify_ops(&ctx, KIND_DISK, "ops:disk", "subject", "body", NOW).await;
        assert_eq!(ledger_count(&pool, KIND_DISK).await, 1);
        assert!(
            !codes
                .lock()
                .unwrap()
                .contains_key("quiet-admin@example.com"),
            "opted-out admin stays silent"
        );
        let mail = codes
            .lock()
            .unwrap()
            .get("loud-admin@example.com")
            .cloned()
            .expect("other admin still paged");
        assert!(mail.contains("Turn off operator emails"), "{mail}");
        assert!(mail.contains("List-Unsubscribe:"), "{mail}");
        assert!(mail.contains("List-Unsubscribe-Post:"), "{mail}");
        // The one-click link verifies for that admin and scope.
        let line = mail
            .lines()
            .find(|line| line.starts_with("Turn off operator emails:"))
            .and_then(|_| {
                mail.lines()
                    .skip_while(|line| !line.starts_with("Turn off operator emails:"))
                    .nth(1)
            })
            .expect("unsubscribe link follows the label");
        let token = line
            .rsplit("/console/alerts/unsubscribe?token=")
            .next()
            .unwrap();
        let (user_id, scope) = crate::alerts::verify_unsubscribe(KEY, token).unwrap();
        assert_eq!(user_id, "a2");
        assert_eq!(scope, crate::alerts::SCOPE_OPS);
    }

    #[tokio::test]
    async fn email_outage_ignores_stale_streaks() {
        let pool = test_pool().await;
        let cfg = cfg();
        record_heartbeat_err(&pool, KIND_EMAIL, NOW, "email provider is rate limited").await;
        let fresh = heartbeat(&pool, KIND_EMAIL).await.unwrap();
        assert!(email_outage(&fresh, NOW + 1_000, &cfg));

        // No send attempted for over two cooldowns: stale, silent.
        let stale_at = NOW + cfg.cooldown.as_millis() as i64 * 2 + 1;
        assert!(!email_outage(&fresh, stale_at, &cfg));

        // A success clears the streak.
        record_heartbeat_ok(&pool, KIND_EMAIL, stale_at).await;
        let cleared = heartbeat(&pool, KIND_EMAIL).await.unwrap();
        assert!(!email_outage(&cleared, stale_at + 1_000, &cfg));
    }

    #[test]
    fn email_budget_fires_at_80_and_95() {
        // Edges: warn covers [80 %, 95 %), crit covers 95 % and up.
        assert!(!email_budget_warn(2399, 3000));
        assert!(email_budget_warn(2400, 3000));
        assert!(email_budget_warn(2849, 3000));
        assert!(!email_budget_warn(2850, 3000));
        assert!(!email_budget_crit(2849, 3000));
        assert!(email_budget_crit(2850, 3000));
        assert!(email_budget_crit(3000, 3000));
        assert!(
            !email_budget_warn(3000, 3000),
            "crit supersedes warn at the cap"
        );
        // A zero cap never alerts (unconfigured, not empty).
        assert!(!email_budget_warn(0, 0));
        assert!(!email_budget_crit(0, 0));
        assert!(!email_budget_crit(1, 0));
    }

    #[tokio::test]
    async fn email_budget_check_alerts_once_per_kind() {
        use std::collections::HashMap;
        use std::sync::{Arc, Mutex};
        let pool = test_pool().await;
        let cfg = cfg();
        let sync = StateSync::new("test-budget");
        let sender = EmailSender::Capture {
            codes: Arc::new(Mutex::new(HashMap::new())),
        };
        let admins = vec!["ops@example.com".to_string()];
        let data_dir = tempfile::tempdir().unwrap();
        let data_path = data_dir.path().to_path_buf();
        let month = crate::auth::email::month_key(NOW);
        async fn seed(pool: &SqlitePool, month: &str, sent: i64) {
            sqlx::query(
                "INSERT INTO email_month (month, sent) VALUES (?1, ?2) \
                 ON CONFLICT(month) DO UPDATE SET sent = ?2",
            )
            .bind(month)
            .bind(sent)
            .execute(pool)
            .await
            .unwrap();
        }
        // Below 80 %: silent.
        seed(&pool, &month, 2399).await;
        check_all(&ctx(&pool, &sync, &sender, &admins, &cfg, &data_path), NOW).await;
        assert_eq!(ledger_count(&pool, KIND_EMAIL_BUDGET_WARN).await, 0);
        assert_eq!(ledger_count(&pool, KIND_EMAIL_BUDGET_CRIT).await, 0);
        // At 80 %: one warn mail, no crit.
        seed(&pool, &month, 2400).await;
        check_all(&ctx(&pool, &sync, &sender, &admins, &cfg, &data_path), NOW).await;
        assert_eq!(ledger_count(&pool, KIND_EMAIL_BUDGET_WARN).await, 1);
        assert_eq!(ledger_count(&pool, KIND_EMAIL_BUDGET_CRIT).await, 0);
        // At 95 %: one crit mail, and the warn does not refire on the same tick.
        seed(&pool, &month, 2850).await;
        check_all(&ctx(&pool, &sync, &sender, &admins, &cfg, &data_path), NOW).await;
        assert_eq!(ledger_count(&pool, KIND_EMAIL_BUDGET_WARN).await, 1);
        assert_eq!(ledger_count(&pool, KIND_EMAIL_BUDGET_CRIT).await, 1);
    }

    #[tokio::test]
    async fn noite_429_extends_the_email_streak() {
        let pool = test_pool().await;
        let (base, fake, server) = fake_email_server().await;
        let sender = EmailSender::noite(
            crate::platform::NoitePlatform::for_tests(&base),
            crate::auth::EmailFrom::parse("Outer <hello@outer.now>"),
        )
        .with_ops_hook(pool.clone());
        // The fake 429s this address and delivers everything else. The
        // sign-in code rides the same transport (and hook) as every other
        // mail, so it exercises the provider-outage streak identically.
        let err = sender
            .send_code("ops-ratelimit@example.com", "123456")
            .await
            .expect_err("fake 429s the ratelimit address");
        assert!(matches!(err, crate::auth::email::EmailError::Retryable(_)));
        let streak = heartbeat(&pool, KIND_EMAIL).await.unwrap();
        assert_eq!(streak.consecutive_failures, 1);
        // The hook stamps the real clock, so the outage verdict runs on it
        // too (the fake NOW above is for the injected-clock decision fns).
        assert!(email_outage(&streak, crate::auth::now_ms(), &cfg()));

        sender
            .send_code("ops-ok@example.com", "123456")
            .await
            .unwrap();
        let cleared = heartbeat(&pool, KIND_EMAIL).await.unwrap();
        assert_eq!(cleared.consecutive_failures, 0);
        assert_eq!(fake.delivered.lock().unwrap().len(), 1);
        server.abort();
    }

    /// Minimal Noite instance-mail fake: 429 for `ratelimit`
    /// recipients, success otherwise. Localhost only, like the sender
    /// fakes in [`crate::auth::tests`].
    async fn fake_email_server() -> (String, FakeInbox, tokio::task::JoinHandle<()>) {
        use axum::extract::Json;
        use axum::http::StatusCode;
        use axum::routing::post;
        let inbox = FakeInbox::default();
        let route_inbox = inbox.clone();
        let app = axum::Router::new().route(
            "/api/v1/email/send",
            post(move |Json(body): Json<serde_json::Value>| async move {
                let to = body["to"].as_str().unwrap_or("").to_string();
                if to.contains("ratelimit") {
                    return (
                        StatusCode::TOO_MANY_REQUESTS,
                        Json(serde_json::json!({
                            "code": "rate_limited",
                            "message": "instance email rate limit exceeded",
                        })),
                    );
                }
                route_inbox.delivered.lock().unwrap().push(to);
                (
                    StatusCode::OK,
                    Json(serde_json::json!({ "ok": true, "messageId": "noite-msg-1" })),
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = tokio::spawn(async move {
            axum::serve(listener, app.into_make_service())
                .await
                .unwrap();
        });
        (format!("http://127.0.0.1:{port}"), inbox, handle)
    }

    #[derive(Clone, Default)]
    struct FakeInbox {
        delivered: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    #[test]
    fn usage_stale_fires_past_the_threshold() {
        let cfg = cfg();
        let window = cfg.usage_stale.as_millis() as i64;
        // Never applied (fresh boot, Noite disabled): silent on its own;
        // the sweep's hosted-app guard decides those cases.
        assert!(!usage_stale(None, NOW, &cfg));
        assert!(!usage_stale(Some(NOW), NOW, &cfg));
        assert!(!usage_stale(Some(NOW - window), NOW, &cfg));
        assert!(usage_stale(Some(NOW - window - 1), NOW, &cfg));
        // A future stamp (clock skew) reads as fresh, never stale.
        assert!(!usage_stale(Some(NOW + 60_000), NOW, &cfg));
    }

    async fn seed_hosted_app(pool: &SqlitePool) {
        sqlx::query(
            "INSERT INTO app (id, slug, owner_id, uid, port, internal_port, \
                          last_activity_at, created_at, platform, noite_project_id) \
             VALUES ('hosted-app', 'hosted-shop', 'u1', 10002, 18201, 18202, 0, 0, \
                     'noite', 'hosted-proj')",
        )
        .execute(pool)
        .await
        .unwrap();
    }

    async fn seed_cursor(pool: &SqlitePool, updated_at: i64) {
        sqlx::query(
            "INSERT INTO noite_usage_cursor (id, cursor, updated_at, feed_version) \
             VALUES ('noite', 'cursor', ?1, 3) \
             ON CONFLICT(id) DO UPDATE SET updated_at = ?1",
        )
        .bind(updated_at)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn stale_feed_mails_once_per_day_while_stale() {
        let pool = test_pool().await;
        let (config, codes) = test_config();
        let sync = StateSync::new("test-usage");
        let admins = vec!["ops@example.com".to_string()];
        let cfg = cfg();
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(&pool, &sync, &config.email, &admins, &cfg, dir.path());
        seed_user(&pool, "u1", "owner@example.com").await;
        seed_hosted_app(&pool).await;
        let stale = NOW - cfg.usage_stale.as_millis() as i64 - 60_000;
        let day = cfg.cooldown.as_millis() as i64;
        seed_cursor(&pool, stale).await;

        // First detection: mails immediately.
        check_usage(&ctx, NOW).await;
        assert_eq!(ledger_count(&pool, KIND_USAGE_STALE).await, 1);
        let first = codes
            .lock()
            .unwrap()
            .get("ops@example.com")
            .cloned()
            .unwrap();
        assert!(first.contains("List-Unsubscribe"), "{first}");

        // Still stale an hour later: silent (no hourly repeats).
        codes.lock().unwrap().clear();
        check_usage(&ctx, NOW + 3_600_000).await;
        assert_eq!(ledger_count(&pool, KIND_USAGE_STALE).await, 1);
        assert!(!codes.lock().unwrap().contains_key("ops@example.com"));

        // Still stale a full cooldown later: mails again.
        check_usage(&ctx, NOW + day).await;
        assert_eq!(ledger_count(&pool, KIND_USAGE_STALE).await, 2);

        // A fresh apply clears the alert without any mail. There is no
        // recovery shortcut: a regression inside the window stays silent
        // until the flat bound lapses.
        seed_cursor(&pool, NOW + day).await;
        check_usage(&ctx, NOW + day).await;
        assert_eq!(ledger_count(&pool, KIND_USAGE_STALE).await, 2);
        seed_cursor(&pool, stale).await;
        check_usage(&ctx, NOW + day + 1_000).await;
        assert_eq!(ledger_count(&pool, KIND_USAGE_STALE).await, 2);
        check_usage(&ctx, NOW + 2 * day).await;
        assert_eq!(ledger_count(&pool, KIND_USAGE_STALE).await, 3);

        // Other kinds share the same flat bound.
        notify_ops(&ctx, KIND_JEV, "ops:jev", "subject", "body", NOW).await;
        assert_eq!(ledger_count(&pool, KIND_JEV).await, 1);
        notify_ops(
            &ctx,
            KIND_JEV,
            "ops:jev",
            "subject",
            "body",
            NOW + 3_600_000,
        )
        .await;
        assert_eq!(ledger_count(&pool, KIND_JEV).await, 1);
        notify_ops(&ctx, KIND_JEV, "ops:jev", "subject", "body", NOW + day).await;
        assert_eq!(ledger_count(&pool, KIND_JEV).await, 2);
    }

    #[tokio::test]
    async fn usage_check_silent_without_hosted_apps_or_a_fresh_feed() {
        let pool = test_pool().await;
        let (config, codes) = test_config();
        let sync = StateSync::new("test-usage-quiet");
        let admins = vec!["ops@example.com".to_string()];
        let cfg = cfg();
        let dir = tempfile::tempdir().unwrap();
        seed_user(&pool, "u1", "owner@example.com").await;
        seed_app(&pool, "app1", "shop", "u1").await;

        // A stale cursor but no hosted apps: nothing to be stale.
        seed_cursor(&pool, NOW - cfg.usage_stale.as_millis() as i64 - 60_000).await;
        check_usage(
            &ctx(&pool, &sync, &config.email, &admins, &cfg, dir.path()),
            NOW,
        )
        .await;
        assert_eq!(ledger_count(&pool, KIND_USAGE_STALE).await, 0);
        assert!(!codes.lock().unwrap().contains_key("ops@example.com"));

        // Hosted apps but a fresh feed: silent.
        seed_hosted_app(&pool).await;
        seed_cursor(&pool, NOW).await;
        check_usage(
            &ctx(&pool, &sync, &config.email, &admins, &cfg, dir.path()),
            NOW,
        )
        .await;
        assert_eq!(ledger_count(&pool, KIND_USAGE_STALE).await, 0);
        assert!(!codes.lock().unwrap().contains_key("ops@example.com"));
    }

    #[tokio::test]
    async fn usage_check_silent_when_the_feed_never_applied() {
        let pool = test_pool().await;
        let (config, codes) = test_config();
        let sync = StateSync::new("test-usage-never");
        let admins = vec!["ops@example.com".to_string()];
        let cfg = cfg();
        let dir = tempfile::tempdir().unwrap();
        seed_user(&pool, "u1", "owner@example.com").await;
        seed_hosted_app(&pool).await;

        // No cursor row at all (`None` last-applied): never alerts.
        check_usage(
            &ctx(&pool, &sync, &config.email, &admins, &cfg, dir.path()),
            NOW,
        )
        .await;
        assert_eq!(ledger_count(&pool, KIND_USAGE_STALE).await, 0);
        assert!(!codes.lock().unwrap().contains_key("ops@example.com"));
    }
}
