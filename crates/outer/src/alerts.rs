//! Email alerts (wave 3, feature #2, plus the inactivity reminders of spec
//! §7.8): the app owner (owner-only in v1) gets a plain-text email when a
//! deploy fails, when the daily code-change quota hits
//! 80 % and 100 %, and at 30, 7 and 1 day before an inactive app is deleted.
//!
//! Triggers run inline where they fit: deploy failures after
//! the deploy result in [`crate::mcp::tools::run_deploy`], quota
//! thresholds inline after a successful `commit` claim. The former
//! error-spike sweep over the local `error_issue` table is gone: hosted
//! apps never populate it and there is no windowed hosted equivalent.
//! Every send is debounced
//! through `alert_send` and gated by the per-account `alert_prefs` row
//! (absent means all on), except the inactivity reminders: those fire
//! at most once each, gated by the `app.inactivity_notices` bitmask the
//! inactivity sweep owns. Unsubscribe links carry an HMAC token so
//! one click opts out without a login.

use chrono::Datelike;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use sqlx::SqlitePool;

use crate::apps::App;
use crate::auth::{now_ms, EmailSender};

/// Debounce: at most one deploy-failure email per app per hour.
pub const DEPLOY_DEBOUNCE_MS: i64 = 3_600_000;
/// Debounce: at most one quota email per threshold per day.
pub const QUOTA_DEBOUNCE_MS: i64 = 24 * 3_600_000;

pub const KIND_DEPLOY_FAILED: &str = "deploy_failed";
pub const KIND_ERROR_SPIKE: &str = "error_spike";
pub const KIND_QUOTA_80: &str = "quota_80";
pub const KIND_QUOTA_100: &str = "quota_100";
/// Monthly soft request cap reached (spec §3): one owner email per month,
/// the app keeps serving.
pub const KIND_REQUESTS_100: &str = "requests_100";
/// Storage cap hit (spec §3): the app flipped to read-only. Sent only on
/// the transition, so the debounce is backstop, not policy.
pub const KIND_STORAGE_FROZEN: &str = "storage_frozen";

/// Unsubscribe scopes: one alert kind, or everything at once.
pub const SCOPE_ALL: &str = "all";
/// Unsubscribe scope for the inactivity reminders (spec §7.8): one toggle
/// covers all three deadline mails.
pub const SCOPE_INACTIVITY: &str = "inactivity";

/// Per-account toggles. Absence of a row means all four on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlertPrefs {
    pub deploy_failed: bool,
    pub error_spike: bool,
    pub quota: bool,
    pub inactivity: bool,
}

impl Default for AlertPrefs {
    fn default() -> Self {
        Self {
            deploy_failed: true,
            error_spike: true,
            quota: true,
            inactivity: true,
        }
    }
}

/// Partial update for the prefs endpoint: `None` leaves the column alone.
#[derive(Debug, Clone, Default)]
pub struct PrefsPatch {
    pub deploy_failed: Option<bool>,
    pub error_spike: Option<bool>,
    pub quota: Option<bool>,
    pub inactivity: Option<bool>,
}

/// Everything one alert send needs: explicit dependencies, no globals.
/// Call sites build it from their state (`McpState` or the sweep's owned
/// handles).
#[derive(Clone, Copy)]
pub struct Ctx<'a> {
    pub pool: &'a SqlitePool,
    pub sender: &'a EmailSender,
    pub issuer: &'a str,
    pub key: &'a [u8],
}

/// The toggles for `user_id`, defaulting to all-on when no row exists.
pub async fn get_prefs(pool: &SqlitePool, user_id: &str) -> anyhow::Result<AlertPrefs> {
    let row: Option<(i64, i64, i64, i64)> = sqlx::query_as(
        "SELECT deploy_failed, error_spike, quota, inactivity FROM alert_prefs WHERE user_id = ?1",
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await?;
    Ok(match row {
        None => AlertPrefs::default(),
        Some((deploy_failed, error_spike, quota, inactivity)) => AlertPrefs {
            deploy_failed: deploy_failed != 0,
            error_spike: error_spike != 0,
            quota: quota != 0,
            inactivity: inactivity != 0,
        },
    })
}

/// Upsert the provided toggles, leaving the rest (or the all-on default)
/// alone. Returns the effective row.
pub async fn set_prefs(
    pool: &SqlitePool,
    user_id: &str,
    patch: &PrefsPatch,
    now: i64,
) -> anyhow::Result<AlertPrefs> {
    let current = get_prefs(pool, user_id).await?;
    let next = AlertPrefs {
        deploy_failed: patch.deploy_failed.unwrap_or(current.deploy_failed),
        error_spike: patch.error_spike.unwrap_or(current.error_spike),
        quota: patch.quota.unwrap_or(current.quota),
        inactivity: patch.inactivity.unwrap_or(current.inactivity),
    };
    sqlx::query(
        "INSERT INTO alert_prefs (user_id, deploy_failed, error_spike, quota, inactivity, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
         ON CONFLICT(user_id) DO UPDATE SET deploy_failed = ?2, error_spike = ?3, quota = ?4, inactivity = ?5, updated_at = ?6",
    )
    .bind(user_id)
    .bind(next.deploy_failed as i64)
    .bind(next.error_spike as i64)
    .bind(next.quota as i64)
    .bind(next.inactivity as i64)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(next)
}

/// True when no `kind` send to `subject` happened inside the window.
pub(crate) async fn should_send(
    pool: &SqlitePool,
    subject: &str,
    kind: &str,
    now: i64,
    window_ms: i64,
) -> anyhow::Result<bool> {
    let recent: Option<i64> = sqlx::query_scalar(
        "SELECT sent_at FROM alert_send WHERE subject = ?1 AND kind = ?2 AND sent_at > ?3 \
         ORDER BY sent_at DESC LIMIT 1",
    )
    .bind(subject)
    .bind(kind)
    .bind(now - window_ms)
    .fetch_optional(pool)
    .await?;
    Ok(recent.is_none())
}

pub(crate) async fn record_send(
    pool: &SqlitePool,
    subject: &str,
    kind: &str,
    now: i64,
) -> anyhow::Result<()> {
    sqlx::query("INSERT INTO alert_send (subject, kind, sent_at) VALUES (?1, ?2, ?3)")
        .bind(subject)
        .bind(kind)
        .bind(now)
        .execute(pool)
        .await?;
    Ok(())
}

async fn owner_email(pool: &SqlitePool, owner_id: &str) -> anyhow::Result<Option<String>> {
    Ok(sqlx::query_scalar("SELECT email FROM user WHERE id = ?1")
        .bind(owner_id)
        .fetch_optional(pool)
        .await?)
}

/// `https://outer.now/console?app={slug}&t={view}` (or the localhost
/// equivalent in dev): the console reads its view from `?t=`.
pub fn console_app_url(issuer: &str, slug: &str, view: &str) -> String {
    format!(
        "{}/console?app={}&t={}",
        issuer.trim_end_matches('/'),
        slug,
        view
    )
}

/// `https://outer.now/console?t={view}` for account-level pages.
pub fn console_url(issuer: &str, view: &str) -> String {
    format!("{}/console?t={}", issuer.trim_end_matches('/'), view)
}

pub fn unsubscribe_url(issuer: &str, token: &str) -> String {
    format!(
        "{}/console/alerts/unsubscribe?token={}",
        issuer.trim_end_matches('/'),
        token
    )
}

/// Sign a one-click unsubscribe token for `user_id` + `scope`
/// (`all` or one alert kind). HMAC-SHA256 over a domain-separated
/// message, so tokens from other features never verify here.
pub fn sign_unsubscribe(key: &[u8], user_id: &str, scope: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes any key length");
    mac.update(format!("outer-alert-unsub-v1\n{user_id}\n{scope}").as_bytes());
    let tag = mac.finalize().into_bytes();
    use base64::Engine as _;
    let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    format!(
        "v1.{}.{}.{}",
        engine.encode(user_id.as_bytes()),
        scope,
        engine.encode(tag)
    )
}

/// The inverse of [`sign_unsubscribe`]: the `(user_id, scope)` the token
/// carries, or `None` when malformed, out-of-scope or forged.
pub fn verify_unsubscribe(key: &[u8], token: &str) -> Option<(String, String)> {
    let parts: Vec<&str> = token.split('.').collect();
    let ["v1", user_b64, scope, tag_b64] = parts.as_slice() else {
        return None;
    };
    if !matches!(
        *scope,
        SCOPE_ALL | KIND_DEPLOY_FAILED | KIND_ERROR_SPIKE | "quota" | SCOPE_INACTIVITY
    ) {
        return None;
    }
    use base64::Engine as _;
    let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let user_bytes = engine.decode(user_b64).ok()?;
    let tag = engine.decode(tag_b64).ok()?;
    let user_id = String::from_utf8(user_bytes).ok()?;
    if user_id.is_empty() || user_id.len() > 200 {
        return None;
    }
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes any key length");
    mac.update(format!("outer-alert-unsub-v1\n{user_id}\n{scope}").as_bytes());
    mac.verify_slice(&tag).ok()?;
    Some((user_id, scope.to_string()))
}

/// Turn `scope` off for `user_id` (one click, no login). `all` clears all
/// four toggles. Returns the effective row.
pub async fn apply_unsubscribe(
    pool: &SqlitePool,
    user_id: &str,
    scope: &str,
    now: i64,
) -> anyhow::Result<AlertPrefs> {
    let patch = match scope {
        SCOPE_ALL => PrefsPatch {
            deploy_failed: Some(false),
            error_spike: Some(false),
            quota: Some(false),
            inactivity: Some(false),
        },
        KIND_DEPLOY_FAILED => PrefsPatch {
            deploy_failed: Some(false),
            ..PrefsPatch::default()
        },
        KIND_ERROR_SPIKE => PrefsPatch {
            error_spike: Some(false),
            ..PrefsPatch::default()
        },
        SCOPE_INACTIVITY => PrefsPatch {
            inactivity: Some(false),
            ..PrefsPatch::default()
        },
        _ => PrefsPatch {
            quota: Some(false),
            ..PrefsPatch::default()
        },
    };
    set_prefs(pool, user_id, &patch, now).await
}

fn truncate_middle(text: &str, max_chars: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        return text.to_string();
    }
    chars[..max_chars].iter().collect()
}

/// Send one alert, recording the debounce row only on success so a
/// failed send retries on the next trigger instead of going silent.
/// `list_unsubscribe` is the same one-click URL already printed in the
/// body: it also travels as `List-Unsubscribe` (+ the RFC 8058 one-click
/// `List-Unsubscribe-Post`) headers, which the Cloudflare Email Sending
/// REST API accepts as a `headers` object.
async fn send_alert(
    ctx: &Ctx<'_>,
    to: &str,
    subject: &str,
    body: &str,
    debounce: (&str, &str),
    now: i64,
    list_unsubscribe: Option<&str>,
) {
    let (debounce_subject, kind) = debounce;
    let headers: Vec<(&str, String)> = match list_unsubscribe {
        Some(url) => vec![
            ("List-Unsubscribe", format!("<{url}>")),
            (
                "List-Unsubscribe-Post",
                "List-Unsubscribe=One-Click".to_string(),
            ),
        ],
        None => Vec::new(),
    };
    match ctx
        .sender
        .send_text_with_headers(to, subject, body, &headers)
        .await
    {
        Ok(()) => {
            if let Err(err) = record_send(ctx.pool, debounce_subject, kind, now).await {
                tracing::warn!(kind, error = %format!("{err:#}"), "alert send ledger insert failed");
            }
        }
        Err(err) => {
            tracing::warn!(kind, to, error = %err.to_string(), "alert email failed");
        }
    }
}

/// Email the app owner after the agent's commit produced a failed deploy.
/// At most one email per app per hour; never raises: a dead mailer must
/// not fail the deploy response.
pub async fn notify_deploy_failed(
    ctx: &Ctx<'_>,
    app: &App,
    failed_step: Option<&str>,
    error: Option<&str>,
    now: i64,
) {
    let prefs = match get_prefs(ctx.pool, &app.owner_id).await {
        Ok(prefs) => prefs,
        Err(err) => {
            tracing::warn!(error = %format!("{err:#}"), "deploy alert prefs lookup failed");
            return;
        }
    };
    if !prefs.deploy_failed {
        return;
    }
    let debounced = match should_send(
        ctx.pool,
        &app.id,
        KIND_DEPLOY_FAILED,
        now,
        DEPLOY_DEBOUNCE_MS,
    )
    .await
    {
        Ok(debounced) => debounced,
        Err(err) => {
            tracing::warn!(error = %format!("{err:#}"), "deploy alert debounce lookup failed");
            return;
        }
    };
    if !debounced {
        return;
    }
    let Some(to) = (match owner_email(ctx.pool, &app.owner_id).await {
        Ok(email) => email,
        Err(err) => {
            tracing::warn!(error = %format!("{err:#}"), "deploy alert owner lookup failed");
            return;
        }
    }) else {
        return;
    };
    let step = failed_step.unwrap_or("unknown step");
    let detail = truncate_middle(error.unwrap_or("no detail recorded"), 500);
    let unsub = unsubscribe_url(
        ctx.issuer,
        &sign_unsubscribe(ctx.key, &app.owner_id, KIND_DEPLOY_FAILED),
    );
    let subject = format!("Deploy failed for {}", app.slug);
    let body = format!(
        "The latest deploy of {slug} failed at step \"{step}\":\n\n{detail}\n\n\
         See what happened:\n{console}\n\n\
         ---\n\
         You get this because deploy alerts are on for your account.\n\
         Turn off deploy emails:\n{unsub}\n\
         Manage all email alerts:\n{manage}\n",
        slug = app.slug,
        console = console_app_url(ctx.issuer, &app.slug, "deploys"),
        manage = console_url(ctx.issuer, "account"),
    );
    send_alert(
        ctx,
        &to,
        &subject,
        &body,
        (app.id.as_str(), KIND_DEPLOY_FAILED),
        now,
        Some(&unsub),
    )
    .await;
}

/// Email the account when a claimed change crosses 80 % or 100 % of the
/// daily code-change quota. At most one email per threshold per day.
pub async fn notify_quota(ctx: &Ctx<'_>, user_id: &str, used: u64, limit: u64, now: i64) {
    if limit == 0 {
        return;
    }
    let kind = if used >= limit {
        KIND_QUOTA_100
    } else if used * 100 >= limit * 80 {
        KIND_QUOTA_80
    } else {
        return;
    };
    let prefs = match get_prefs(ctx.pool, user_id).await {
        Ok(prefs) => prefs,
        Err(err) => {
            tracing::warn!(error = %format!("{err:#}"), "quota alert prefs lookup failed");
            return;
        }
    };
    if !prefs.quota {
        return;
    }
    // One email per threshold per UTC quota day: the window starts at
    // midnight UTC (the epoch was a Thursday midnight, so the day number
    // is `now / QUOTA_DEBOUNCE_MS`).
    let since_midnight = now.rem_euclid(QUOTA_DEBOUNCE_MS);
    let debounced = match should_send(ctx.pool, user_id, kind, now, since_midnight + 1).await {
        Ok(debounced) => debounced,
        Err(err) => {
            tracing::warn!(error = %format!("{err:#}"), "quota alert debounce lookup failed");
            return;
        }
    };
    if !debounced {
        return;
    }
    let Some(to) = (match owner_email(ctx.pool, user_id).await {
        Ok(email) => email,
        Err(err) => {
            tracing::warn!(error = %format!("{err:#}"), "quota alert owner lookup failed");
            return;
        }
    }) else {
        return;
    };
    let (subject, line) = if kind == KIND_QUOTA_100 {
        (
            "Outer code-change quota reached (100%)".to_string(),
            format!(
                "You have used all {limit} of today's code changes. They reset at midnight UTC."
            ),
        )
    } else {
        (
            "Outer code-change quota at 80%".to_string(),
            format!(
                "You have used {used} of today's {limit} code changes. They reset at midnight UTC."
            ),
        )
    };
    let unsub = unsubscribe_url(ctx.issuer, &sign_unsubscribe(ctx.key, user_id, "quota"));
    let body = format!(
        "{line}\n\n\
         See your usage:\n{console}\n\n\
         ---\n\
         You get this because quota alerts are on for your account.\n\
         Turn off quota emails:\n{unsub}\n\
         Manage all email alerts:\n{manage}\n",
        console = console_url(ctx.issuer, "usage"),
        manage = console_url(ctx.issuer, "account"),
    );
    send_alert(
        ctx,
        &to,
        &subject,
        &body,
        (user_id, kind),
        now,
        Some(&unsub),
    )
    .await;
}

/// Email the owner when an account's month requests pass its soft cap (spec
/// §3, owner-set 2026-10-26: soft 100k Free, soft 5M Pro). One email per
/// calendar month; the app keeps serving, nothing pauses. Never raises.
#[allow(clippy::too_many_arguments)]
pub async fn notify_requests_cap(
    ctx: &Ctx<'_>,
    user_id: &str,
    used: u64,
    limit: u64,
    is_pro: bool,
    upgrade_url: &str,
    month_start_ms: i64,
    now: i64,
) {
    if limit == 0 {
        return;
    }
    if !match get_prefs(ctx.pool, user_id).await {
        Ok(prefs) => prefs.quota,
        Err(err) => {
            tracing::warn!(error = %format!("{err:#}"), "requests alert prefs lookup failed");
            return;
        }
    } {
        return;
    }
    // One email per calendar month: the window starts at the month's first
    // millisecond.
    let window = now.saturating_sub(month_start_ms).max(1);
    let debounced = match should_send(ctx.pool, user_id, KIND_REQUESTS_100, now, window).await {
        Ok(debounced) => debounced,
        Err(err) => {
            tracing::warn!(error = %format!("{err:#}"), "requests alert debounce lookup failed");
            return;
        }
    };
    if !debounced {
        return;
    }
    let Some(to) = (match owner_email(ctx.pool, user_id).await {
        Ok(email) => email,
        Err(err) => {
            tracing::warn!(error = %format!("{err:#}"), "requests alert owner lookup failed");
            return;
        }
    }) else {
        return;
    };
    let subject = format!("Outer requests passed {limit} this month");
    let line = if is_pro {
        format!(
            "Your apps served {used} requests this month (soft cap {limit}). Everything keeps serving."
        )
    } else {
        format!(
            "Your apps served {used} requests this month (soft cap {limit}). Everything keeps serving — upgrade to Pro for a 5M soft cap: {upgrade_url}"
        )
    };
    let unsub = unsubscribe_url(ctx.issuer, &sign_unsubscribe(ctx.key, user_id, "quota"));
    let body = format!(
        "{line}\n\n\
         See your usage:\n{console}\n\n\
         ---\n\
         You get this because quota alerts are on for your account.\n\
         Turn off quota emails:\n{unsub}\n\
         Manage all email alerts:\n{manage}\n",
        console = console_url(ctx.issuer, "usage"),
        manage = console_url(ctx.issuer, "account"),
    );
    send_alert(
        ctx,
        &to,
        &subject,
        &body,
        (user_id, KIND_REQUESTS_100),
        now,
        Some(&unsub),
    )
    .await;
}

/// Email the owner when an app flips to storage read-only at its D1/R2 cap
/// (spec §3). Sent only on the transition (the sweep calls this after a
/// successful [`crate::limits::freeze_storage`] flip); the debounce is a
/// backstop. Never raises. Nothing is ever deleted: the owner frees space
/// or upgrades.
pub async fn notify_storage_frozen(
    ctx: &Ctx<'_>,
    user_id: &str,
    slug: &str,
    detail: &str,
    upgrade_url: &str,
    now: i64,
) {
    if !match get_prefs(ctx.pool, user_id).await {
        Ok(prefs) => prefs.quota,
        Err(err) => {
            tracing::warn!(error = %format!("{err:#}"), "storage alert prefs lookup failed");
            return;
        }
    } {
        return;
    }
    let debounced = match should_send(
        ctx.pool,
        user_id,
        KIND_STORAGE_FROZEN,
        now,
        QUOTA_DEBOUNCE_MS,
    )
    .await
    {
        Ok(debounced) => debounced,
        Err(err) => {
            tracing::warn!(error = %format!("{err:#}"), "storage alert debounce lookup failed");
            return;
        }
    };
    if !debounced {
        return;
    }
    let Some(to) = (match owner_email(ctx.pool, user_id).await {
        Ok(email) => email,
        Err(err) => {
            tracing::warn!(error = %format!("{err:#}"), "storage alert owner lookup failed");
            return;
        }
    }) else {
        return;
    };
    let subject = format!("Outer storage full: {slug} is read-only");
    let unsub = unsubscribe_url(ctx.issuer, &sign_unsubscribe(ctx.key, user_id, "quota"));
    let body = format!(
        "{slug} passed its storage cap ({detail}), so its data is read-only until it drops back under: writes are refused, nothing is deleted.\n\n\
         Free space (Console → D1 / R2) or upgrade to Pro for bigger caps: {upgrade_url}\n\n\
         See your usage:\n{console}\n\n\
         ---\n\
         You get this because quota alerts are on for your account.\n\
         Turn off quota emails:\n{unsub}\n\
         Manage all email alerts:\n{manage}\n",
        console = console_url(ctx.issuer, "usage"),
        manage = console_url(ctx.issuer, "account"),
    );
    send_alert(
        ctx,
        &to,
        &subject,
        &body,
        (user_id, KIND_STORAGE_FROZEN),
        now,
        Some(&unsub),
    )
    .await;
}

/// Visit window behind the "visits this month" line of the reminder mail:
/// the last 30 UTC days of `visitor_day`, the cheap source the spec asks
/// for. Zero visits omit the sentence instead of printing it.
const REMINDER_VISIT_WINDOW_MS: i64 = 30 * 24 * 3_600_000;

/// The date line of the reminder bodies: "July 24" (UTC, no year, spec
/// wording). Millis outside the `DateTime` range fall back to "a while ago".
fn mail_date(ms: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms)
        .map(|d| format!("{} {}", d.format("%B"), d.day()))
        .unwrap_or_else(|| "a while ago".to_string())
}

/// One inactivity reminder: what [`notify_inactivity`] needs beyond the
/// shared [`Ctx`].
pub struct InactiveNotice<'a> {
    /// The `app.id` row the sweep owns (visits lookup, nothing written).
    pub app_id: &'a str,
    pub slug: &'a str,
    pub owner_id: &'a str,
    pub to: &'a str,
    /// "30 days" | "7 days" | "1 day": subject and body wording.
    pub days_left: &'a str,
    pub deadline_ms: i64,
    pub touched_ms: i64,
    pub now: i64,
}

/// Email the owner that `slug` will be deleted for inactivity in
/// `notice.days_left` ("30 days", "7 days", "1 day"). The inactivity sweep
/// calls this when a reminder mark is crossed; the sweep's
/// `app.inactivity_notices` bit (not the `alert_send` ledger) records the
/// send, so a crash between the send and the stamp only risks one duplicate.
///
/// Returns whether the mail went out: `false` when the account opted out of
/// inactivity mails or the send failed (the sweep leaves the bit unset, so
/// an opt-in or a working mailer retries on the next tick). Never raises: a
/// dead mailer must not fail the sweep.
pub async fn notify_inactivity(ctx: &Ctx<'_>, notice: &InactiveNotice<'_>) -> bool {
    let prefs = match get_prefs(ctx.pool, notice.owner_id).await {
        Ok(prefs) => prefs,
        Err(err) => {
            tracing::warn!(error = %format!("{err:#}"), "inactivity prefs lookup failed");
            return false;
        }
    };
    if !prefs.inactivity {
        return false;
    }
    let day = notice.now.div_euclid(86_400_000);
    let since_day = (notice.now - REMINDER_VISIT_WINDOW_MS).div_euclid(86_400_000);
    let visits: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(visitors), 0) FROM visitor_day \
         WHERE app_id = ?1 AND day >= ?2 AND day <= ?3",
    )
    .bind(notice.app_id)
    .bind(since_day)
    .bind(day)
    .fetch_optional(ctx.pool)
    .await
    .unwrap_or(None)
    .unwrap_or(0);
    let visits_line = if visits > 0 {
        format!(" It had {visits} visits this month.")
    } else {
        String::new()
    };
    let unsub = unsubscribe_url(
        ctx.issuer,
        &sign_unsubscribe(ctx.key, notice.owner_id, SCOPE_INACTIVITY),
    );
    let subject = format!("{} will be deleted in {}", notice.slug, notice.days_left);
    let body = format!(
        "{} hasn't been touched since {touched} and will be deleted on {deadline}.{visits_line} \
         To keep it, ask your agent to connect to Outer: any request counts.\n\n\
         See your app:\n{console}\n\n\
         ---\n\
         You get this because inactivity reminders are on for your account.\n\
         Turn off inactivity emails:\n{unsub}\n\
         Manage all email alerts:\n{manage}\n",
        notice.slug,
        touched = mail_date(notice.touched_ms),
        deadline = mail_date(notice.deadline_ms),
        console = console_app_url(ctx.issuer, notice.slug, "overview"),
        manage = console_url(ctx.issuer, "account"),
    );
    let headers = [
        ("List-Unsubscribe", format!("<{unsub}>")),
        (
            "List-Unsubscribe-Post",
            "List-Unsubscribe=One-Click".to_string(),
        ),
    ];
    let header_refs: Vec<(&str, String)> = headers.iter().map(|(k, v)| (*k, v.clone())).collect();
    match ctx
        .sender
        .send_text_with_headers(notice.to, &subject, &body, &header_refs)
        .await
    {
        Ok(()) => true,
        Err(err) => {
            tracing::warn!(slug = notice.slug, to = notice.to, error = %err.to_string(), "inactivity email failed");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::test_support::{test_config, test_pool};

    const KEY: &[u8] = b"outer-test-unsub-key";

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
        use std::sync::atomic::{AtomicU32, Ordering};
        static NEXT: AtomicU32 = AtomicU32::new(1);
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let uid = 10000 + n;
        let port = 18100 + 10 * n;
        sqlx::query(
            "INSERT INTO app (id, slug, owner_id, uid, port, internal_port, \
                          last_activity_at, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, 0)",
        )
        .bind(id)
        .bind(slug)
        .bind(owner)
        .bind(uid as i64)
        .bind(port as i64)
        .bind((port + 1) as i64)
        .execute(pool)
        .await
        .unwrap();
    }

    fn test_app(id: &str, slug: &str, owner: &str) -> App {
        App {
            id: id.to_string(),
            slug: slug.to_string(),
            owner_id: owner.to_string(),
            name: None,
            uid: Some(10001),
            port: Some(18101),
            internal_port: Some(18102),
            visibility: crate::apps::Visibility::Unlisted,
            moderation_state: crate::apps::ModerationState::Ok,
            desired_state: crate::apps::serving::DesiredState::Running,
            paused_reason: None,
            asleep_since: None,
            last_request_at: None,
            last_deploy_sha: None,
            last_activity_at: 0,
            expired_at: None,
            downgraded_stopped_at: None,
            access_mode: crate::access::AccessMode::Open,
            access_hash: None,
            access_version: 0,
            adults_only: false,
            notify_owner: true,
            notify_token_gen: 0,
            browser_telemetry: false,
            platform: crate::platform::PlatformKind::Native,
            noite_project_id: None,
            created_at: 0,
            always_on: false,
            preview_sha: None,
            preview_updated_at: None,
            preview_port: None,
            preview_internal_port: None,
        }
    }

    fn sent_to(
        codes: &std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, String>>>,
        email: &str,
    ) -> Option<String> {
        codes.lock().unwrap().get(email).cloned()
    }
    fn ctx<'a>(
        pool: &'a SqlitePool,
        sender: &'a crate::auth::EmailSender,
        issuer: &'a str,
    ) -> Ctx<'a> {
        Ctx {
            pool,
            sender,
            issuer,
            key: KEY,
        }
    }

    #[tokio::test]
    async fn deploy_failure_sends_once_per_hour_per_app() {
        let pool = test_pool().await;
        let (config, codes) = test_config();
        seed_user(&pool, "u1", "owner@example.com").await;
        let app = test_app("app1", "shop", "u1");
        let issuer = "http://outer.localhost:8080";

        let ctx = ctx(&pool, &config.email, issuer);
        notify_deploy_failed(&ctx, &app, Some("build"), Some("boom"), 1_000).await;
        let first = sent_to(&codes, "owner@example.com").expect("deploy failure emails the owner");
        assert!(
            first.contains("Deploy failed for shop"),
            "subject travels in the capture: {first}"
        );
        assert!(
            first.contains("/console?app=shop&t=deploys"),
            "links to the console view: {first}"
        );
        assert!(!first.contains("**"), "plain text, no markdown: {first}");

        // A repeat failure inside the hour stays silent …
        notify_deploy_failed(&ctx, &app, Some("build"), Some("boom again"), 2_000).await;
        assert!(
            !sent_to(&codes, "owner@example.com")
                .unwrap()
                .contains("boom again"),
            "debounced within the hour"
        );
        // … and sends again past the hour.
        notify_deploy_failed(
            &ctx,
            &app,
            Some("build"),
            Some("later"),
            DEPLOY_DEBOUNCE_MS + 2_000,
        )
        .await;
        assert!(sent_to(&codes, "owner@example.com")
            .unwrap()
            .contains("later"));
    }

    #[tokio::test]
    async fn deploy_failure_respects_the_toggle() {
        let pool = test_pool().await;
        let (config, codes) = test_config();
        seed_user(&pool, "u1", "owner@example.com").await;
        set_prefs(
            &pool,
            "u1",
            &PrefsPatch {
                deploy_failed: Some(false),
                ..PrefsPatch::default()
            },
            0,
        )
        .await
        .unwrap();
        let app = test_app("app1", "shop", "u1");
        let ctx = ctx(&pool, &config.email, "http://outer.localhost:8080");
        notify_deploy_failed(&ctx, &app, None, None, 1_000).await;
        assert_eq!(
            sent_to(&codes, "owner@example.com"),
            None,
            "toggled off: silent"
        );
    }

    #[tokio::test]
    async fn quota_thresholds_fire_once_per_day() {
        let pool = test_pool().await;
        let (config, codes) = test_config();
        seed_user(&pool, "u1", "owner@example.com").await;
        let issuer = "http://outer.localhost:8080";

        let ctx = ctx(&pool, &config.email, issuer);
        notify_quota(&ctx, "u1", 30, 50, 1_000).await;
        assert_eq!(
            sent_to(&codes, "owner@example.com"),
            None,
            "below 80%: silent"
        );

        notify_quota(&ctx, "u1", 40, 50, 2_000).await;
        let at_80 = sent_to(&codes, "owner@example.com").expect("80% emails");
        assert!(at_80.contains("80%"), "names the threshold: {at_80}");
        assert!(
            at_80.contains("/console?t=usage"),
            "links to usage: {at_80}"
        );

        notify_quota(&ctx, "u1", 45, 50, 3_000).await;
        assert!(
            !sent_to(&codes, "owner@example.com").unwrap().contains("45"),
            "80% debounced for the day"
        );

        notify_quota(&ctx, "u1", 50, 50, 4_000).await;
        let at_100 = sent_to(&codes, "owner@example.com").expect("100% emails");
        assert!(
            at_100.contains("100%"),
            "100% is its own threshold: {at_100}"
        );
    }

    #[tokio::test]
    async fn quota_threshold_resets_each_utc_day() {
        let pool = test_pool().await;
        let (config, codes) = test_config();
        seed_user(&pool, "u1", "owner@example.com").await;
        let issuer = "http://outer.localhost:8080";
        let ctx = ctx(&pool, &config.email, issuer);

        // 80% at 23:00 UTC, then 80% again at 22:00 UTC the next day:
        // inside a rolling 24 h window, but a new UTC quota day.
        let day = QUOTA_DEBOUNCE_MS;
        notify_quota(&ctx, "u1", 40, 50, day - 3_600_000).await;
        let first = sent_to(&codes, "owner@example.com").expect("80% emails");
        assert!(first.contains("40 of today's 50"), "{first}");

        notify_quota(&ctx, "u1", 44, 50, day + 22 * 3_600_000).await;
        let next_day = sent_to(&codes, "owner@example.com").expect("next UTC day emails again");
        assert!(
            next_day.contains("44 of today's 50"),
            "new UTC day resets the debounce: {next_day}"
        );
        assert!(
            next_day.contains(
                "List-Unsubscribe: <http://outer.localhost:8080/console/alerts/unsubscribe?token="
            ),
            "one-click header travels with the mail: {next_day}"
        );
        assert!(
            next_day.contains("List-Unsubscribe-Post: List-Unsubscribe=One-Click"),
            "one-click POST header travels with the mail: {next_day}"
        );

        // Same UTC day stays silent.
        notify_quota(&ctx, "u1", 46, 50, day + 22 * 3_600_000 + 1_000).await;
        assert!(
            !sent_to(&codes, "owner@example.com")
                .unwrap()
                .contains("46 of"),
            "same UTC day debounced"
        );
    }

    #[tokio::test]
    async fn quota_respects_the_toggle() {
        let pool = test_pool().await;
        let (config, codes) = test_config();
        seed_user(&pool, "u1", "owner@example.com").await;
        set_prefs(
            &pool,
            "u1",
            &PrefsPatch {
                quota: Some(false),
                ..PrefsPatch::default()
            },
            0,
        )
        .await
        .unwrap();
        let ctx = ctx(&pool, &config.email, "http://outer.localhost:8080");
        notify_quota(&ctx, "u1", 50, 50, 1_000).await;
        assert_eq!(
            sent_to(&codes, "owner@example.com"),
            None,
            "toggled off: silent"
        );
    }

    #[tokio::test]
    async fn unsubscribe_token_round_trip() {
        let (user_id, scope) =
            verify_unsubscribe(KEY, &sign_unsubscribe(KEY, "u-9", SCOPE_ALL)).unwrap();
        assert_eq!((user_id.as_str(), scope.as_str()), ("u-9", SCOPE_ALL));

        // Tampered, wrong-key and out-of-scope tokens all fail.
        let mut bad = sign_unsubscribe(KEY, "u-9", KIND_DEPLOY_FAILED);
        bad.push('x');
        assert_eq!(verify_unsubscribe(KEY, &bad), None);
        assert_eq!(
            verify_unsubscribe(b"wrong-key", &sign_unsubscribe(KEY, "u-9", SCOPE_ALL)),
            None
        );
        assert_eq!(verify_unsubscribe(KEY, "v1.eA.evil.eA"), None);
        assert_eq!(verify_unsubscribe(KEY, "not-a-token"), None);
    }

    #[tokio::test]
    async fn unsubscribe_disables_only_its_scope() {
        let pool = test_pool().await;
        seed_user(&pool, "u1", "owner@example.com").await;

        let (user_id, scope) =
            verify_unsubscribe(KEY, &sign_unsubscribe(KEY, "u1", KIND_DEPLOY_FAILED)).unwrap();
        apply_unsubscribe(&pool, &user_id, &scope, 1_000)
            .await
            .unwrap();
        let prefs = get_prefs(&pool, "u1").await.unwrap();
        assert_eq!(
            prefs,
            AlertPrefs {
                deploy_failed: false,
                error_spike: true,
                quota: true,
                inactivity: true,
            }
        );

        let (user_id, scope) =
            verify_unsubscribe(KEY, &sign_unsubscribe(KEY, "u1", SCOPE_ALL)).unwrap();
        apply_unsubscribe(&pool, &user_id, &scope, 2_000)
            .await
            .unwrap();
        assert_eq!(
            get_prefs(&pool, "u1").await.unwrap(),
            AlertPrefs {
                deploy_failed: false,
                error_spike: false,
                quota: false,
                inactivity: false,
            }
        );
    }

    #[tokio::test]
    async fn prefs_default_on_and_patch_is_partial() {
        let pool = test_pool().await;
        seed_user(&pool, "u1", "owner@example.com").await;
        assert_eq!(get_prefs(&pool, "u1").await.unwrap(), AlertPrefs::default());
        let next = set_prefs(
            &pool,
            "u1",
            &PrefsPatch {
                quota: Some(false),
                ..PrefsPatch::default()
            },
            1_000,
        )
        .await
        .unwrap();
        assert!(!next.quota && next.deploy_failed && next.error_spike);
        assert_eq!(get_prefs(&pool, "u1").await.unwrap(), next);
    }

    #[tokio::test]
    async fn requests_cap_emails_once_per_month_free_asks_upgrade() {
        let pool = test_pool().await;
        let (config, codes) = test_config();
        seed_user(&pool, "u1", "owner@example.com").await;
        let issuer = "http://outer.localhost:8080";
        let ctx = ctx(&pool, &config.email, issuer);
        let month_start = 1_700_000_000_000i64;
        // At the cap: one Free email with the upgrade ask.
        notify_requests_cap(
            &ctx,
            "u1",
            100_000,
            100_000,
            false,
            "https://upgrade",
            month_start,
            month_start + 1,
        )
        .await;
        let first = sent_to(&codes, "owner@example.com").expect("soft cap emails once");
        assert!(first.contains("100000"), "{first}");
        assert!(first.contains("https://upgrade"), "{first}");
        // Same month: debounced, no second send.
        notify_requests_cap(
            &ctx,
            "u1",
            120_000,
            100_000,
            false,
            "https://upgrade",
            month_start,
            month_start + 2,
        )
        .await;
        let sends: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM alert_send WHERE kind = 'requests_100'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(sends, 1, "one email per month, the app keeps serving");
        // Next month: the window resets, the mail goes again.
        let next_month = month_start + 31 * 86_400_000;
        notify_requests_cap(
            &ctx,
            "u1",
            100_001,
            100_000,
            false,
            "https://upgrade",
            next_month,
            next_month + 1,
        )
        .await;
        let sends: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM alert_send WHERE kind = 'requests_100'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(sends, 2);
    }

    #[tokio::test]
    async fn requests_cap_pro_has_no_upgrade_ask() {
        let pool = test_pool().await;
        let (config, codes) = test_config();
        seed_user(&pool, "u1", "owner@example.com").await;
        let issuer = "http://outer.localhost:8080";
        let ctx = ctx(&pool, &config.email, issuer);
        let month_start = 1_700_000_000_000i64;
        notify_requests_cap(
            &ctx,
            "u1",
            5_000_000,
            5_000_000,
            true,
            "https://upgrade",
            month_start,
            month_start + 1,
        )
        .await;
        let mail = sent_to(&codes, "owner@example.com").expect("pro soft cap emails too");
        assert!(
            mail.contains("keeps serving") || mail.contains("Everything keeps serving"),
            "{mail}"
        );
        assert!(!mail.contains("https://upgrade"), "{mail}");
    }

    #[tokio::test]
    async fn inactivity_unsubscribe_disables_only_its_scope() {
        let pool = test_pool().await;
        seed_user(&pool, "u1", "owner@example.com").await;
        let (user_id, scope) =
            verify_unsubscribe(KEY, &sign_unsubscribe(KEY, "u1", SCOPE_INACTIVITY)).unwrap();
        apply_unsubscribe(&pool, &user_id, &scope, 1_000)
            .await
            .unwrap();
        let prefs = get_prefs(&pool, "u1").await.unwrap();
        assert!(!prefs.inactivity, "{prefs:?}");
        assert!(
            prefs.deploy_failed && prefs.error_spike && prefs.quota,
            "{prefs:?}"
        );
    }
}
