//! Email alerts (wave 3, feature #2, plus the inactivity reminders of spec
//! §7.8): the app owner (owner-only in v1) gets a plain-text email when a
//! deploy fails, when errors spike, when the daily code-change quota hits
//! 80 % and 100 %, and at 30, 7 and 1 day before an inactive app is deleted.
//!
//! Triggers run where they fit: deploy failures inline after the pipeline
//! result in [`crate::mcp::tools::run_deploy`], quota thresholds inline
//! after a successful `commit` claim, and spikes in a [`spawn_sweep`]
//! loop over each app's hosted error issues (Noite telemetry read through
//! the service grant, never the local tables). Every send is debounced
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
/// Debounce: at most one error-spike email per app per 6 h.
pub const SPIKE_DEBOUNCE_MS: i64 = 6 * 3_600_000;
/// Error events counted as "recent" for the spike rules.
pub const SPIKE_WINDOW_MS: i64 = 15 * 60_000;
/// Burst rule: this many new error events in [`SPIKE_WINDOW_MS`].
pub const SPIKE_BURST_COUNT: i64 = 10;
/// Quiet-period rule: no error seen in this long before a new fingerprint.
pub const QUIET_MS: i64 = 24 * 3_600_000;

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
/// Unsubscribe scope for quota mail: daily code-change thresholds, the
/// monthly request soft cap and the storage freeze notice.
pub const SCOPE_QUOTA: &str = "quota";
/// Unsubscribe scope for billing mail: Pro payment failures, Pro ending,
/// and downgrade purge warnings. The confirm page says plainly that
/// payment and deletion warnings stop.
pub const SCOPE_BILLING: &str = "billing";
/// Unsubscribe scope for collaboration mail: collaborator invites and
/// app-ownership transfers.
pub const SCOPE_COLLABORATION: &str = "collaboration";
/// Unsubscribe scope for operator mail: platform pages to
/// `OUTER_ADMIN_EMAILS`. Admins only; toggled in the console like the
/// rest.
pub const SCOPE_OPS: &str = "ops";
/// Unsubscribe scope for moderation decisions about the account's apps:
/// holds, suspensions and hold lifts. The confirm page says plainly that
/// hold/suspend notices stop.
pub const SCOPE_MODERATION: &str = "moderation";
/// Account-level switch for app notify mail: off suppresses every
/// `notify:<app>` mail to that person, including apps created later. The
/// per-app link and switch stay for finer control.
pub const SCOPE_APP_MESSAGES: &str = "app_messages";
/// Per-app notify scope prefix: the full scope is `notify:<app_id>`. The
/// one-click link flips the app's own notify opt-out; the console app page
/// flips it back.
pub const SCOPE_NOTIFY_PREFIX: &str = "notify:";

/// The notify scope for one app's notify mail.
pub fn notify_scope(app_id: &str) -> String {
    format!("{SCOPE_NOTIFY_PREFIX}{app_id}")
}

/// True for a well-formed per-app notify scope (`notify:<app_id>` with a
/// server-shaped id, so tokens cannot smuggle dots or whitespace).
pub fn is_notify_scope(scope: &str) -> bool {
    let Some(app_id) = scope.strip_prefix(SCOPE_NOTIFY_PREFIX) else {
        return false;
    };
    !app_id.is_empty()
        && app_id.len() <= 64
        && app_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Per-account toggles. Absence of a row means all seven on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlertPrefs {
    pub deploy_failed: bool,
    pub error_spike: bool,
    pub quota: bool,
    pub inactivity: bool,
    pub billing: bool,
    pub collaboration: bool,
    pub ops: bool,
    pub moderation: bool,
    pub app_messages: bool,
}

impl Default for AlertPrefs {
    fn default() -> Self {
        Self {
            deploy_failed: true,
            error_spike: true,
            quota: true,
            inactivity: true,
            billing: true,
            collaboration: true,
            ops: true,
            moderation: true,
            app_messages: true,
        }
    }
}

impl AlertPrefs {
    /// Whether `scope` mail stays on for this row. `all` (the moderation
    /// safety notices, which carry no narrower scope) stays on while any
    /// toggle is on; per-app notify scopes live in the `email_optout`
    /// table, so they read on here.
    pub fn on(&self, scope: &str) -> bool {
        match scope {
            KIND_DEPLOY_FAILED => self.deploy_failed,
            KIND_ERROR_SPIKE => self.error_spike,
            SCOPE_QUOTA => self.quota,
            SCOPE_INACTIVITY => self.inactivity,
            SCOPE_BILLING => self.billing,
            SCOPE_COLLABORATION => self.collaboration,
            SCOPE_OPS => self.ops,
            SCOPE_MODERATION => self.moderation,
            SCOPE_APP_MESSAGES => self.app_messages,
            // Per-app notify scopes live in the `email_optout` table, so
            // they read on here. `all` is never a live mail scope: it only
            // verifies old, already-delivered v1 links and drives all_off.
            _ => true,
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
    pub billing: Option<bool>,
    pub collaboration: Option<bool>,
    pub ops: Option<bool>,
    pub moderation: Option<bool>,
    pub app_messages: Option<bool>,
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

/// One `alert_prefs` row: the nine toggles in column order.
type PrefsRow = (i64, i64, i64, i64, i64, i64, i64, i64, i64);

/// The toggles for `user_id`, defaulting to all-on when no row exists.
pub async fn get_prefs(pool: &SqlitePool, user_id: &str) -> anyhow::Result<AlertPrefs> {
    let row: Option<PrefsRow> = sqlx::query_as(
        "SELECT deploy_failed, error_spike, quota, inactivity, billing, collaboration, ops, \
         moderation, app_messages \
         FROM alert_prefs WHERE user_id = ?1",
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await?;
    Ok(match row {
        None => AlertPrefs::default(),
        Some((
            deploy_failed,
            error_spike,
            quota,
            inactivity,
            billing,
            collaboration,
            ops,
            moderation,
            app_messages,
        )) => AlertPrefs {
            deploy_failed: deploy_failed != 0,
            error_spike: error_spike != 0,
            quota: quota != 0,
            inactivity: inactivity != 0,
            billing: billing != 0,
            collaboration: collaboration != 0,
            ops: ops != 0,
            moderation: moderation != 0,
            app_messages: app_messages != 0,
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
        billing: patch.billing.unwrap_or(current.billing),
        collaboration: patch.collaboration.unwrap_or(current.collaboration),
        ops: patch.ops.unwrap_or(current.ops),
        moderation: patch.moderation.unwrap_or(current.moderation),
        app_messages: patch.app_messages.unwrap_or(current.app_messages),
    };
    sqlx::query(
        "INSERT INTO alert_prefs (user_id, deploy_failed, error_spike, quota, inactivity, \
           billing, collaboration, ops, moderation, app_messages, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11) \
         ON CONFLICT(user_id) DO UPDATE SET deploy_failed = ?2, error_spike = ?3, quota = ?4, \
           inactivity = ?5, billing = ?6, collaboration = ?7, ops = ?8, moderation = ?9, \
           app_messages = ?10, updated_at = ?11",
    )
    .bind(user_id)
    .bind(next.deploy_failed as i64)
    .bind(next.error_spike as i64)
    .bind(next.quota as i64)
    .bind(next.inactivity as i64)
    .bind(next.billing as i64)
    .bind(next.collaboration as i64)
    .bind(next.ops as i64)
    .bind(next.moderation as i64)
    .bind(next.app_messages as i64)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(next)
}

/// The effective toggles for an account: the `alert_prefs` row ANDed with
/// the email-hash opt-outs for the account's current address, so an
/// opt-out made through a mail link before the account existed still shows
/// (and stays) off until switched back on in the console.
pub async fn effective_prefs(
    pool: &SqlitePool,
    key: &[u8],
    user_id: &str,
    email: &str,
) -> anyhow::Result<AlertPrefs> {
    let mut prefs = get_prefs(pool, user_id).await?;
    let id = email_id(key, email);
    // No `all` branch: v2 tokens never carry the `all` scope (see
    // `verify_unsubscribe_any`), so an address-hash `all` row cannot be
    // created and would be unliftable through the UI.
    for (scope, flag) in [
        (KIND_DEPLOY_FAILED, &mut prefs.deploy_failed),
        (KIND_ERROR_SPIKE, &mut prefs.error_spike),
        (SCOPE_QUOTA, &mut prefs.quota),
        (SCOPE_INACTIVITY, &mut prefs.inactivity),
        (SCOPE_BILLING, &mut prefs.billing),
        (SCOPE_COLLABORATION, &mut prefs.collaboration),
        (SCOPE_OPS, &mut prefs.ops),
        (SCOPE_MODERATION, &mut prefs.moderation),
        (SCOPE_APP_MESSAGES, &mut prefs.app_messages),
    ] {
        if has_email_optout(pool, &id, scope).await? {
            *flag = false;
        }
    }
    Ok(prefs)
}

/// Clear the email-hash opt-outs for `email` covered by `patch`: switching
/// a toggle back on in the console must also lift a pre-account opt-out,
/// or the mail would stay suppressed while the UI shows on.
pub async fn clear_email_optouts(
    pool: &SqlitePool,
    key: &[u8],
    email: &str,
    patch: &PrefsPatch,
) -> anyhow::Result<()> {
    let id = email_id(key, email);
    let mut scopes: Vec<&str> = Vec::new();
    if patch.deploy_failed == Some(true) {
        scopes.push(KIND_DEPLOY_FAILED);
    }
    if patch.error_spike == Some(true) {
        scopes.push(KIND_ERROR_SPIKE);
    }
    if patch.quota == Some(true) {
        scopes.push(SCOPE_QUOTA);
    }
    if patch.inactivity == Some(true) {
        scopes.push(SCOPE_INACTIVITY);
    }
    if patch.billing == Some(true) {
        scopes.push(SCOPE_BILLING);
    }
    if patch.collaboration == Some(true) {
        scopes.push(SCOPE_COLLABORATION);
    }
    if patch.ops == Some(true) {
        scopes.push(SCOPE_OPS);
    }
    if patch.moderation == Some(true) {
        scopes.push(SCOPE_MODERATION);
    }
    if patch.app_messages == Some(true) {
        scopes.push(SCOPE_APP_MESSAGES);
    }
    for scope in scopes {
        sqlx::query("DELETE FROM email_optout WHERE email_hash = ?1 AND scope = ?2")
            .bind(&id)
            .bind(scope)
            .execute(pool)
            .await?;
    }
    Ok(())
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

/// Whether `scope` may ride a token at all: the fixed scopes, plus the
/// per-app notify scopes.
fn token_scope_ok(scope: &str) -> bool {
    matches!(
        scope,
        SCOPE_ALL
            | KIND_DEPLOY_FAILED
            | KIND_ERROR_SPIKE
            | SCOPE_QUOTA
            | SCOPE_INACTIVITY
            | SCOPE_BILLING
            | SCOPE_COLLABORATION
            | SCOPE_OPS
            | SCOPE_MODERATION
            | SCOPE_APP_MESSAGES
    ) || is_notify_scope(scope)
}

/// The inverse of [`sign_unsubscribe`]: the `(user_id, scope)` the token
/// carries, or `None` when malformed, out-of-scope or forged. Accepts the
/// older format already delivered in sent mail, so those links keep
/// working.
pub fn verify_unsubscribe(key: &[u8], token: &str) -> Option<(String, String)> {
    let parts: Vec<&str> = token.split('.').collect();
    let ["v1", user_b64, scope, tag_b64] = parts.as_slice() else {
        return None;
    };
    if !token_scope_ok(scope) {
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

/// The opaque id behind an email-keyed token: the normalized address
/// HMACed with the unsubscribe key. Stable per address, but it carries no
/// plaintext email and reverses to nothing without the address itself.
pub fn email_id(key: &[u8], email: &str) -> String {
    use base64::Engine as _;
    let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes any key length");
    mac.update(format!("outer-mail-id-v1\n{}", crate::auth::normalize_email(email)).as_bytes());
    engine.encode(mac.finalize().into_bytes())
}

/// Sign a one-click unsubscribe token for an address with no account
/// (collaborator invites to addresses that never signed up). `v2` tokens
/// carry the email hash, never the address; verification recomputes the
/// tag from the carried parts, so a forged or cross-scope token fails.
pub fn sign_unsubscribe_email(key: &[u8], email: &str, scope: &str) -> String {
    debug_assert!(token_scope_ok(scope));
    let id = email_id(key, email);
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes any key length");
    mac.update(format!("outer-mail-unsub-v2\n{id}\n{scope}").as_bytes());
    let tag = mac.finalize().into_bytes();
    use base64::Engine as _;
    let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    format!("v2.{id}.{scope}.{}", engine.encode(tag))
}

/// Whoever a token unsubscribes: an account (`v1`) or an address hash
/// (`v2`). The scope rides along in both.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnsubTarget {
    Account(String, String),
    Email(String, String),
}

/// The inverse of [`sign_unsubscribe`] and [`sign_unsubscribe_email`]:
/// whoever the token unsubscribes, or `None` when malformed, out-of-scope
/// or forged.
pub fn verify_unsubscribe_any(key: &[u8], token: &str) -> Option<UnsubTarget> {
    if let Some((user_id, scope)) = verify_unsubscribe(key, token) {
        return Some(UnsubTarget::Account(user_id, scope));
    }
    let parts: Vec<&str> = token.split('.').collect();
    let ["v2", id, scope, tag_b64] = parts.as_slice() else {
        return None;
    };
    // `all` never rides a v2 token: nothing mints one, and an
    // address-hash `all` row would be unliftable (the console only clears
    // per-scope rows). Old v1 `all` links keep verifying above.
    if *scope == SCOPE_ALL || !token_scope_ok(scope) {
        return None;
    }
    if id.is_empty() || id.len() > 64 {
        return None;
    }
    use base64::Engine as _;
    let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let tag = engine.decode(tag_b64).ok()?;
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes any key length");
    mac.update(format!("outer-mail-unsub-v2\n{id}\n{scope}").as_bytes());
    mac.verify_slice(&tag).ok()?;
    Some(UnsubTarget::Email(id.to_string(), scope.to_string()))
}

/// Turn `scope` off for `user_id` (one click, no login). `all` clears all
/// seven toggles; a per-app notify scope records an email opt-out for the
/// account's current address instead (the app toggle has no column).
/// Returns the effective prefs row.
pub async fn apply_unsubscribe(
    pool: &SqlitePool,
    key: &[u8],
    user_id: &str,
    scope: &str,
    now: i64,
) -> anyhow::Result<AlertPrefs> {
    if is_notify_scope(scope) {
        if let Some(email) = owner_email(pool, user_id).await? {
            apply_unsubscribe_email(pool, &email_id(key, &email), scope, now).await?;
        }
        return get_prefs(pool, user_id).await;
    }
    let patch = match scope {
        SCOPE_ALL => PrefsPatch {
            deploy_failed: Some(false),
            error_spike: Some(false),
            quota: Some(false),
            inactivity: Some(false),
            billing: Some(false),
            collaboration: Some(false),
            ops: Some(false),
            moderation: Some(false),
            app_messages: Some(false),
        },
        KIND_DEPLOY_FAILED => PrefsPatch {
            deploy_failed: Some(false),
            ..PrefsPatch::default()
        },
        KIND_ERROR_SPIKE => PrefsPatch {
            error_spike: Some(false),
            ..PrefsPatch::default()
        },
        SCOPE_QUOTA => PrefsPatch {
            quota: Some(false),
            ..PrefsPatch::default()
        },
        SCOPE_INACTIVITY => PrefsPatch {
            inactivity: Some(false),
            ..PrefsPatch::default()
        },
        SCOPE_BILLING => PrefsPatch {
            billing: Some(false),
            ..PrefsPatch::default()
        },
        SCOPE_COLLABORATION => PrefsPatch {
            collaboration: Some(false),
            ..PrefsPatch::default()
        },
        SCOPE_OPS => PrefsPatch {
            ops: Some(false),
            ..PrefsPatch::default()
        },
        SCOPE_MODERATION => PrefsPatch {
            moderation: Some(false),
            ..PrefsPatch::default()
        },
        SCOPE_APP_MESSAGES => PrefsPatch {
            app_messages: Some(false),
            ..PrefsPatch::default()
        },
        _ => PrefsPatch {
            quota: Some(false),
            ..PrefsPatch::default()
        },
    };
    set_prefs(pool, user_id, &patch, now).await
}

/// Record an address-hash opt-out (one click, no login): the `v2` side of
/// [`apply_unsubscribe`]. Idempotent: unsubscribing twice is fine.
pub async fn apply_unsubscribe_email(
    pool: &SqlitePool,
    email_hash: &str,
    scope: &str,
    now: i64,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO email_optout (email_hash, scope, created_at) \
         VALUES (?1, ?2, ?3) ON CONFLICT(email_hash, scope) DO NOTHING",
    )
    .bind(email_hash)
    .bind(scope)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(())
}

/// True when `email_hash` opted out of `scope`. There is no `all` branch:
/// v2 tokens never carry `all`, so no such row can be created.
async fn has_email_optout(
    pool: &SqlitePool,
    email_hash: &str,
    scope: &str,
) -> anyhow::Result<bool> {
    let one: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM email_optout WHERE email_hash = ?1 AND scope = ?2")
            .bind(email_hash)
            .bind(scope)
            .fetch_optional(pool)
            .await?;
    Ok(one.is_some())
}

/// Whether `scope` mail to `email` is suppressed: the address-hash
/// opt-outs, plus the account row when `user_id` is known. One lookup path
/// for account and non-account recipients: an opt-out made before the
/// address had an account still holds afterwards.
pub async fn mail_opted_out(
    pool: &SqlitePool,
    key: &[u8],
    user_id: Option<&str>,
    email: &str,
    scope: &str,
) -> anyhow::Result<bool> {
    let id = email_id(key, email);
    if has_email_optout(pool, &id, scope).await? {
        return Ok(true);
    }
    if let Some(uid) = user_id {
        if !get_prefs(pool, uid).await?.on(scope) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Human label for a scope, shared by the confirm pages and the mail
/// footers ("Turn off {label} emails").
pub fn scope_label(scope: &str) -> &'static str {
    match scope {
        KIND_DEPLOY_FAILED => "deploy failure",
        KIND_ERROR_SPIKE => "error spike",
        SCOPE_ALL => "alert",
        SCOPE_INACTIVITY => "inactivity reminder",
        SCOPE_BILLING => "billing",
        SCOPE_COLLABORATION => "collaboration",
        SCOPE_OPS => "operator",
        SCOPE_QUOTA => "quota",
        SCOPE_MODERATION => "moderation",
        SCOPE_APP_MESSAGES => "app messages",
        _ => {
            if is_notify_scope(scope) {
                "app notification"
            } else {
                "quota"
            }
        }
    }
}

fn truncate_middle(text: &str, max_chars: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        return text.to_string();
    }
    chars[..max_chars].iter().collect()
}

/// Owner mail across all apps per account per day for the noisy kinds
/// (deploy failures and error spikes together; quota, billing and the rest
/// are rare by construction). Past the cap the trigger logs and drops the
/// mail: suppressed ones are never queued.
pub const OWNER_ALERT_CAP_PER_DAY: i64 = 5;
/// The window behind [`OWNER_ALERT_CAP_PER_DAY`].
pub const OWNER_ALERT_CAP_WINDOW_MS: i64 = 24 * 3_600_000;
/// The kinds the owner daily cap covers.
pub const OWNER_ALERT_CAP_KINDS: [&str; 2] = [KIND_DEPLOY_FAILED, KIND_ERROR_SPIKE];

/// True when the account already got [`OWNER_ALERT_CAP_PER_DAY`] noisy
/// owner mails in the window: the trigger drops this one too. Counts
/// successful sends from the `alert_send` ledger across all of the
/// account's apps.
/// Drop old `alert_send` rows: the ledger only backs debounce and cap
/// windows (the longest is the monthly requests-cap window), so anything
/// older is dead weight. Called from the daily inactivity sweep.
/// Returns rows removed.
pub async fn prune_alert_ledger(pool: &SqlitePool, now: i64) -> anyhow::Result<u64> {
    // 45 days: past the longest window (a ~31-day calendar month) with
    // headroom, so pruning never eats a live debounce.
    const RETENTION_MS: i64 = 45 * 24 * 3_600_000;
    let removed = sqlx::query("DELETE FROM alert_send WHERE sent_at < ?1")
        .bind(now - RETENTION_MS)
        .execute(pool)
        .await?
        .rows_affected();
    Ok(removed)
}

pub async fn owner_alert_cap_reached(
    pool: &SqlitePool,
    owner_id: &str,
    now: i64,
) -> anyhow::Result<bool> {
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM alert_send \
         WHERE kind IN ('deploy_failed', 'error_spike') AND sent_at > ?1 \
           AND subject IN (SELECT id FROM app WHERE owner_id = ?2)",
    )
    .bind(now - OWNER_ALERT_CAP_WINDOW_MS)
    .bind(owner_id)
    .fetch_optional(pool)
    .await?
    .unwrap_or(0);
    Ok(count >= OWNER_ALERT_CAP_PER_DAY)
}

/// Collaborator invites: at most one invite mail per (app, address) per
/// day, on top of the per-address daily cap below.
pub const INVITE_DEBOUNCE_MS: i64 = 24 * 3_600_000;
/// Collaborator invites: at most this many invite mails per recipient
/// address per day, across all apps and inviters.
pub const INVITE_DAILY_CAP_PER_RECIPIENT: i64 = 5;
/// The `alert_send` kind behind the invite bounds.
pub const KIND_COLLAB_INVITE: &str = "collab_invite";

/// The outcome of one managed mail: sent, suppressed (opt-out, debounce
/// or cap — the caller logs the reason), or failed to send.
pub enum SendOutcome {
    Sent,
    Suppressed,
    Failed,
}

/// Everything one managed mail needs: the recipient, the scope the
/// opt-out, footer and headers derive from, and the copy around them.
/// This is the only path non-auth mail takes to the sender (see
/// [`EmailSender::send_managed`](crate::auth::EmailSender::send_managed)):
/// it checks the opt-out first, appends the footer with the one-click
/// link, and sets the `List-Unsubscribe` (+ RFC 8058 one-click
/// `List-Unsubscribe-Post`) headers, which the Noite instance-mail route
/// allowlists as a `headers` object.
pub struct ManagedMail<'a> {
    /// The recipient address.
    pub to: &'a str,
    /// The recipient account, when they have one. `None` for addresses
    /// without an account: the token is email-keyed and the opt-out lands
    /// in the `email_optout` table, where it still holds if the address
    /// later creates an account.
    pub user_id: Option<&'a str>,
    /// The unsubscribe scope (`billing`, `collaboration`, `notify:<app>`,
    /// ...): opt-out lookup, footer label and token in one.
    pub scope: &'a str,
    pub subject: String,
    /// The main copy; the helper appends the footer.
    pub body: String,
    /// Why this mail was sent ("You get this because ..."), first footer
    /// line.
    pub why: &'a str,
    /// Where "Manage all email alerts" points. Defaults to the console
    /// account page's Email notifications section.
    pub manage: Option<String>,
    /// Optional debounce: `(subject, kind, window_ms)`. A recent send
    /// suppresses (not an error): the trigger logs and moves on. The
    /// subject is owned: callers build it from ids that may not outlive
    /// the call.
    pub debounce: Option<(String, &'a str, i64)>,
    /// The trigger's clock (tests run it on a fake clock): the debounce
    /// ledger stamps and reads against this.
    pub now: i64,
    /// Extra `headers`-object entries for the instance-mail route, after
    /// the unsubscribe pair (used for `X-Outer-App` on app notify mail).
    pub extra_headers: Vec<(String, String)>,
    /// Explicit sender identity: app notify mail signs as
    /// `<brand> via Outer`. `None` sends as Outer itself.
    pub from: Option<crate::auth::email::EmailFrom>,
}

/// Send one managed mail: the enforcing entry point lives on
/// [`EmailSender`](crate::auth::EmailSender) (the raw transport is
/// private to `crate::auth::email`, so this is the only way non-auth mail
/// reaches the sender). Recording the debounce row only on success so a
/// failed send retries on the next trigger instead of going silent.
/// Never raises.
pub async fn send_managed(ctx: &Ctx<'_>, mail: ManagedMail<'_>) -> SendOutcome {
    ctx.sender
        .send_managed(ctx.pool, ctx.key, ctx.issuer, mail)
        .await
}

/// The console account page's Email notifications section: where "Manage
/// all email alerts" points from every mail footer.
pub fn manage_url(issuer: &str) -> String {
    format!(
        "{}/console?t=account#email-notifications",
        issuer.trim_end_matches('/')
    )
}

/// Email the app owner after the agent's commit produced a failed deploy.
/// At most one email per app per hour; never raises: a dead mailer must
/// not fail the deploy response. `deploy_id` is the Noite attempt the
/// follow-up settled: the mail deep-links the console Deploys view at that
/// row; without one the mail links the list.
pub async fn notify_deploy_failed(
    ctx: &Ctx<'_>,
    app: &App,
    failed_step: Option<&str>,
    error: Option<&str>,
    deploy_id: Option<&str>,
    now: i64,
) {
    let Some(to) = (match owner_email(ctx.pool, &app.owner_id).await {
        Ok(email) => email,
        Err(err) => {
            tracing::warn!(error = %format!("{err:#}"), "deploy alert owner lookup failed");
            return;
        }
    }) else {
        return;
    };
    match owner_alert_cap_reached(ctx.pool, &app.owner_id, now).await {
        Ok(true) => {
            tracing::info!(app = %app.slug, "deploy alert suppressed by owner daily cap");
            return;
        }
        Ok(false) => {}
        Err(err) => {
            tracing::warn!(error = %format!("{err:#}"), "deploy alert cap lookup failed");
            return;
        }
    }
    let step = failed_step.unwrap_or("unknown step");
    let detail = truncate_middle(error.unwrap_or("no detail recorded"), 500);
    let mut console = console_app_url(ctx.issuer, &app.slug, "deploys");
    if let Some(id) = deploy_id {
        console.push_str(&format!(
            "&deploy={}",
            url::form_urlencoded::byte_serialize(id.as_bytes()).collect::<String>()
        ));
    }
    let subject = format!("Deploy failed for {}", app.slug);
    let body = format!(
        "The latest deploy of {slug} failed at step \"{step}\":\n\n{detail}\n\n\
         See what happened:\n{console}\n",
        slug = app.slug,
        console = console,
    );
    send_managed(
        ctx,
        ManagedMail {
            to: &to,
            user_id: Some(&app.owner_id),
            scope: KIND_DEPLOY_FAILED,
            subject,
            body,
            why: "You get this because deploy alerts are on for your account.",
            manage: None,
            extra_headers: Vec::new(),
            from: None,
            debounce: Some((app.id.clone(), KIND_DEPLOY_FAILED, DEPLOY_DEBOUNCE_MS)),
            now,
        },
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
    let body = format!(
        "{line}\n\n\
         See your usage:\n{console}\n",
        console = console_url(ctx.issuer, "usage"),
    );
    // One email per threshold per UTC quota day: the window starts at
    // midnight UTC (the epoch was a Thursday midnight, so the day number
    // is `now / QUOTA_DEBOUNCE_MS`).
    let since_midnight = now.rem_euclid(QUOTA_DEBOUNCE_MS);
    send_managed(
        ctx,
        ManagedMail {
            to: &to,
            user_id: Some(user_id),
            scope: SCOPE_QUOTA,
            subject,
            body,
            why: "You get this because quota alerts are on for your account.",
            manage: None,
            extra_headers: Vec::new(),
            from: None,
            debounce: Some((user_id.to_string(), kind, since_midnight + 1)),
            now,
        },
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
    let body = format!(
        "{line}\n\n\
         See your usage:\n{console}\n",
        console = console_url(ctx.issuer, "usage"),
    );
    // One email per calendar month: the window starts at the month's first
    // millisecond.
    let window = now.saturating_sub(month_start_ms).max(1);
    send_managed(
        ctx,
        ManagedMail {
            to: &to,
            user_id: Some(user_id),
            scope: SCOPE_QUOTA,
            subject,
            body,
            why: "You get this because quota alerts are on for your account.",
            manage: None,
            extra_headers: Vec::new(),
            from: None,
            debounce: Some((user_id.to_string(), KIND_REQUESTS_100, window)),
            now,
        },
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
    let body = format!(
        "{slug} passed its storage cap ({detail}), so its data is read-only until it drops back under: writes are refused, nothing is deleted.\n\n\
         Free space (Console → D1 / R2) or upgrade to Pro for bigger caps: {upgrade_url}\n\n\
         See your usage:\n{console}\n",
        console = console_url(ctx.issuer, "usage"),
    );
    send_managed(
        ctx,
        ManagedMail {
            to: &to,
            user_id: Some(user_id),
            scope: SCOPE_QUOTA,
            subject,
            body,
            why: "You get this because quota alerts are on for your account.",
            manage: None,
            extra_headers: Vec::new(),
            from: None,
            debounce: Some((user_id.to_string(), KIND_STORAGE_FROZEN, QUOTA_DEBOUNCE_MS)),
            now,
        },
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

/// What one inactivity reminder did: the sweep stamps the bit on `Sent`
/// and on `Suppressed` alike, so an opted-out owner never postpones the
/// purge (which requires a delivered-or-suppressed reminder); only a
/// `Failed` send leaves the bit unset for the next tick's retry.
pub enum NoticeOutcome {
    Sent,
    Suppressed,
    Failed,
}

/// Email the owner that `slug` will be deleted for inactivity in
/// `notice.days_left` ("30 days", "7 days", "1 day"). The inactivity sweep
/// calls this when a reminder mark is crossed; the sweep's
/// `app.inactivity_notices` bit (not the `alert_send` ledger) records the
/// send, so a crash between the send and the stamp only risks one duplicate.
/// Never raises: a dead mailer must not fail the sweep.
pub async fn notify_inactivity(ctx: &Ctx<'_>, notice: &InactiveNotice<'_>) -> NoticeOutcome {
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
    let subject = format!("{} will be deleted in {}", notice.slug, notice.days_left);
    let body = format!(
        "{} hasn't been touched since {touched} and will be deleted on {deadline}.{visits_line} \
         To keep it, ask your agent to connect to Outer: any request counts.\n\n\
         See your app:\n{console}\n",
        notice.slug,
        touched = mail_date(notice.touched_ms),
        deadline = mail_date(notice.deadline_ms),
        console = console_app_url(ctx.issuer, notice.slug, "overview"),
    );
    match send_managed(
        ctx,
        ManagedMail {
            to: notice.to,
            user_id: Some(notice.owner_id),
            scope: SCOPE_INACTIVITY,
            subject,
            body,
            why: "You get this because inactivity reminders are on for your account.",
            manage: None,
            extra_headers: Vec::new(),
            from: None,
            debounce: None,
            now: notice.now,
        },
    )
    .await
    {
        SendOutcome::Sent => NoticeOutcome::Sent,
        SendOutcome::Suppressed => NoticeOutcome::Suppressed,
        SendOutcome::Failed => NoticeOutcome::Failed,
    }
}

/// One app's spike verdict from its hosted error issues: which rule
/// fired, if any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpikeVerdict {
    /// [`SPIKE_BURST_COUNT`] or more new error events in
    /// [`SPIKE_WINDOW_MS`].
    Burst { events: i64 },
    /// A new fingerprint after [`QUIET_MS`] without errors.
    NewAfterQuiet { fingerprints: Vec<String> },
}

/// Evaluate the spike rules for one app from its hosted issues.
/// Ignored/resolved issues stay silent (ignoring is the owner's explicit
/// opt-out); only `open` issues count. This is the pure port of the old
/// `error_issue` SQL over one fetched page: the hosted overview carries
/// at most [`crate::platform::observe::MAX_ISSUES`] issues per app,
/// newest first, so a burst spread over more groups than that page
/// undercounts — the same approximation the console and MCP surfaces
/// already ship.
pub fn spike_verdict(issues: &[crate::platform::observe::Issue], now: i64) -> Option<SpikeVerdict> {
    let window_start = now - SPIKE_WINDOW_MS;
    // Burst: issues born inside the window carry (almost) all their
    // events inside it, so their summed count is the window's new events.
    let fresh_events: i64 = issues
        .iter()
        .filter(|issue| issue.status == "open" && issue.first_seen >= window_start)
        .map(|issue| issue.count)
        .fold(0i64, i64::saturating_add);
    if fresh_events >= SPIKE_BURST_COUNT {
        return Some(SpikeVerdict::Burst {
            events: fresh_events,
        });
    }
    // Quiet period: a new fingerprint while nothing else fired recently.
    let mut fresh: Vec<&crate::platform::observe::Issue> = issues
        .iter()
        .filter(|issue| issue.status == "open" && issue.first_seen >= window_start)
        .collect();
    if fresh.is_empty() {
        return None;
    }
    // Stable sort: ties keep the page's newest-first order, like the old
    // `ORDER BY first_seen DESC LIMIT 5`.
    fresh.sort_by_key(|issue| std::cmp::Reverse(issue.first_seen));
    let recent_old = issues.iter().any(|issue| {
        issue.status == "open"
            && issue.first_seen < window_start
            && issue.last_seen >= now - QUIET_MS
    });
    if recent_old {
        return None;
    }
    Some(SpikeVerdict::NewAfterQuiet {
        fingerprints: fresh
            .iter()
            .take(5)
            .map(|issue| issue.fingerprint.clone())
            .collect(),
    })
}

/// The human-readable messages behind `fingerprints`, in verdict order,
/// deduplicated. Fingerprints are content hashes: useless to a reader,
/// so the quiet-day email names the errors instead and links the errors
/// view.
fn quiet_messages(
    issues: &[crate::platform::observe::Issue],
    fingerprints: &[String],
    now: i64,
) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for fp in fingerprints {
        for issue in issues.iter().filter(|issue| {
            issue.status == "open"
                && issue.first_seen >= now - SPIKE_WINDOW_MS
                && &issue.fingerprint == fp
        }) {
            if seen.insert(issue.message.clone()) {
                out.push(truncate_middle(&issue.message, 140));
            }
        }
    }
    out
}

/// One sweep tick: for every app, read its open errors from Noite through
/// the service grant (no per-app mint) and mail the owner when a spike rule fires
/// (at most one email per app per 6 h). Never raises: a failed app list,
/// a native row with no hosted project, a hosted fetch failure, a prefs
/// or debounce lookup failure, or a missing owner each skip only that
/// app (or the whole tick for the list), and the next tick retries —
/// the debounce row is written by [`send_managed`] only on a successful
/// send, so a failed tick never goes silent for 6 h.
pub async fn check_error_spikes(
    ctx: &Ctx<'_>,
    noite: Option<&crate::platform::NoitePlatform>,
    now: i64,
) {
    let Some(noite) = noite else {
        tracing::warn!("spike sweep skipped: no Noite client configured");
        return;
    };
    let apps = match crate::apps::list(ctx.pool).await {
        Ok(apps) => apps,
        Err(err) => {
            tracing::warn!(error = %format!("{err:#}"), "spike sweep app list failed");
            return;
        }
    };
    for app in &apps {
        // Every app is hosted now; a row without a hosted project has no
        // telemetry to read and is skipped, never read from local tables.
        let project = match crate::platform::project_ref(app) {
            Ok(project) => project,
            Err(err) => {
                tracing::warn!(
                    app = %app.slug,
                    error = %err,
                    "spike sweep skipped app without a hosted project"
                );
                continue;
            }
        };
        let backend = (noite.clone(), project);
        let page = match crate::platform::observe::overview(
            &backend,
            Some("open"),
            None,
            crate::platform::Reader::Service,
        )
        .await
        {
            Ok(page) => page,
            Err(err) => {
                tracing::warn!(
                    app = %app.slug,
                    error = %err,
                    "spike sweep hosted errors fetch failed"
                );
                continue;
            }
        };
        let (issues, _s5xx_last_hour) = page.into_issues();
        // Recency gate, as before: no open issue seen inside the window,
        // nothing to verdict (and no prefs/debounce lookups either).
        let recent = issues
            .iter()
            .any(|issue| issue.status == "open" && issue.last_seen >= now - SPIKE_WINDOW_MS);
        if !recent {
            continue;
        }
        let Some(verdict) = spike_verdict(&issues, now) else {
            continue;
        };
        let owner = match owner_email(ctx.pool, &app.owner_id).await {
            Ok(email) => email,
            Err(err) => {
                tracing::warn!(error = %format!("{err:#}"), "spike owner lookup failed");
                continue;
            }
        };
        let Some(to) = owner else { continue };
        match owner_alert_cap_reached(ctx.pool, &app.owner_id, now).await {
            Ok(true) => {
                tracing::info!(app = %app.slug, "spike alert suppressed by owner daily cap");
                continue;
            }
            Ok(false) => {}
            Err(err) => {
                tracing::warn!(error = %format!("{err:#}"), "spike alert cap lookup failed");
                continue;
            }
        }
        let line = match &verdict {
            SpikeVerdict::Burst { events } => {
                format!(
                    "{events} new app errors in the last 15 minutes on {slug}.",
                    slug = app.slug
                )
            }
            SpikeVerdict::NewAfterQuiet { fingerprints } => {
                let plural = if fingerprints.len() == 1 { "" } else { "s" };
                let messages = quiet_messages(&issues, fingerprints, now);
                if messages.is_empty() {
                    format!(
                        "New error{plural} on {slug} after a quiet day.",
                        slug = app.slug
                    )
                } else {
                    format!(
                        "New error{plural} on {slug} after a quiet day: {}.",
                        truncate_middle(&messages.join("; "), 300),
                        slug = app.slug
                    )
                }
            }
        };
        let subject = format!("Error spike on {}", app.slug);
        let body = format!(
            "{line}\n\n\
             See the errors:\n{console}\n",
            console = console_app_url(ctx.issuer, &app.slug, "errors"),
        );
        send_managed(
            ctx,
            ManagedMail {
                to: &to,
                user_id: Some(&app.owner_id),
                scope: KIND_ERROR_SPIKE,
                subject,
                body,
                why: "You get this because error alerts are on for your account.",
                manage: None,
                extra_headers: Vec::new(),
                from: None,
                debounce: Some((app.id.clone(), KIND_ERROR_SPIKE, SPIKE_DEBOUNCE_MS)),
                now,
            },
        )
        .await;
    }
}

/// Run [`check_error_spikes`] every `every`; each tick logs and continues.
/// `noite` is the shared hosted client: the sweep reads every app's
/// errors through its service grant (no per-project mint), so without one
/// (a native-only boot) each tick logs and sends nothing.
pub fn spawn_sweep(
    pool: SqlitePool,
    sender: EmailSender,
    issuer: String,
    key: Vec<u8>,
    noite: Option<crate::platform::NoitePlatform>,
    every: std::time::Duration,
) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(every);
        loop {
            interval.tick().await;
            let ctx = Ctx {
                pool: &pool,
                sender: &sender,
                issuer: &issuer,
                key: &key,
            };
            check_error_spikes(&ctx, noite.as_ref(), now_ms()).await;
        }
    });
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
        notify_deploy_failed(&ctx, &app, Some("build"), Some("boom"), None, 1_000).await;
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
        notify_deploy_failed(&ctx, &app, Some("build"), Some("boom again"), None, 2_000).await;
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
            None,
            DEPLOY_DEBOUNCE_MS + 2_000,
        )
        .await;
        assert!(sent_to(&codes, "owner@example.com")
            .unwrap()
            .contains("later"));
    }

    #[tokio::test]
    async fn deploy_failure_deep_links_the_hosted_attempt() {
        let pool = test_pool().await;
        let (config, codes) = test_config();
        seed_user(&pool, "u1", "owner@example.com").await;
        let app = test_app("app1", "shop", "u1");
        let issuer = "http://outer.localhost:8080";

        // With a Noite attempt id, the mail names the exact row the
        // console Deploys view shows (attempt ids, not local row ids).
        let id_ctx = ctx(&pool, &config.email, issuer);
        notify_deploy_failed(
            &id_ctx,
            &app,
            Some("build"),
            Some("boom"),
            Some("dep-7"),
            1_000,
        )
        .await;
        let with_id = sent_to(&codes, "owner@example.com").expect("deploy failure emails");
        assert!(
            with_id.contains("/console?app=shop&t=deploys&deploy=dep-7"),
            "deep-links the hosted attempt: {with_id}"
        );

        // Without one, the mail links the list, like before.
        let pool = test_pool().await;
        seed_user(&pool, "u1", "owner@example.com").await;
        let list_ctx = ctx(&pool, &config.email, issuer);
        notify_deploy_failed(&list_ctx, &app, Some("build"), Some("boom"), None, 1_000).await;
        let without_id = sent_to(&codes, "owner@example.com").expect("deploy failure emails");
        assert!(
            without_id.contains("/console?app=shop&t=deploys"),
            "links the deploys list: {without_id}"
        );
        assert!(
            !without_id.contains("&deploy="),
            "no dangling param: {without_id}"
        );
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
        notify_deploy_failed(&ctx, &app, None, None, None, 1_000).await;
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
        apply_unsubscribe(&pool, KEY, &user_id, &scope, 1_000)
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
                billing: true,
                collaboration: true,
                ops: true,
                moderation: true,
                app_messages: true,
            }
        );

        let (user_id, scope) =
            verify_unsubscribe(KEY, &sign_unsubscribe(KEY, "u1", SCOPE_ALL)).unwrap();
        apply_unsubscribe(&pool, KEY, &user_id, &scope, 2_000)
            .await
            .unwrap();
        assert_eq!(
            get_prefs(&pool, "u1").await.unwrap(),
            AlertPrefs {
                deploy_failed: false,
                error_spike: false,
                quota: false,
                inactivity: false,
                billing: false,
                collaboration: false,
                ops: false,
                moderation: false,
                app_messages: false,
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
        apply_unsubscribe(&pool, KEY, &user_id, &scope, 1_000)
            .await
            .unwrap();
        let prefs = get_prefs(&pool, "u1").await.unwrap();
        assert!(!prefs.inactivity, "{prefs:?}");
        assert!(
            prefs.deploy_failed && prefs.error_spike && prefs.quota,
            "{prefs:?}"
        );
    }

    fn issue(
        fp: &str,
        message: &str,
        count: i64,
        first_seen: i64,
        last_seen: i64,
        status: &str,
    ) -> crate::platform::observe::Issue {
        crate::platform::observe::Issue {
            fingerprint: fp.to_string(),
            message: message.to_string(),
            frame: None,
            count,
            first_seen,
            last_seen,
            status: status.to_string(),
            source: "server".to_string(),
            resolved_at: None,
        }
    }

    async fn seed_app_row(
        pool: &SqlitePool,
        id: &str,
        slug: &str,
        owner: &str,
        platform: &str,
        project: Option<&str>,
    ) {
        use std::sync::atomic::{AtomicU32, Ordering};
        static NEXT: AtomicU32 = AtomicU32::new(1);
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let uid = 20000 + n;
        let port = 19100 + 10 * n;
        sqlx::query(
            "INSERT INTO app (id, slug, owner_id, uid, port, internal_port, \
                          last_activity_at, created_at, platform, noite_project_id) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, 0, ?7, ?8)",
        )
        .bind(id)
        .bind(slug)
        .bind(owner)
        .bind(uid as i64)
        .bind(port as i64)
        .bind((port + 1) as i64)
        .bind(platform)
        .bind(project)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn stub_client() -> (
        crate::platform::noite_stub::NoiteStub,
        crate::platform::NoitePlatform,
    ) {
        let stub = crate::platform::noite_stub::spawn().await;
        let client = crate::platform::NoitePlatform::for_tests(&stub.base);
        (stub, client)
    }

    /// One wire issue in the stub's overview shape.
    fn wire_issue(fp: &str, message: &str, count: i64, first_ms: i64) -> serde_json::Value {
        serde_json::json!({
            "fingerprint": fp,
            "message": message,
            "culprit": "at handler (x:1:2)",
            "source": "server",
            "count": count,
            "firstSeenUs": first_ms * 1000,
            "lastSeenUs": first_ms * 1000,
            "status": "open",
            "regressed": false,
            "statusAtUs": null,
        })
    }

    /// One scripted error group for the sweep (grouping is the server's,
    /// covered live).
    async fn script_overview(
        state: &crate::platform::noite_stub::StubState,
        issues: Vec<serde_json::Value>,
    ) {
        state
            .script(
                "GET",
                "errors",
                200,
                serde_json::json!({
                    "issues": issues,
                    "counts": {"open": 1, "resolved": 0, "ignored": 0},
                    "s5xxLastHour": 0,
                }),
            )
            .await;
    }

    async fn spike_sends(pool: &SqlitePool, app_id: &str) -> i64 {
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM alert_send WHERE subject = ?1 AND kind = 'error_spike'",
        )
        .bind(app_id)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    #[test]
    fn spike_burst_rule_needs_ten_fresh_events() {
        let now = 10_000_000;
        // Errors an hour ago keep this out of the quiet-period rule, so
        // only the burst bar matters here.
        let mut issues = vec![
            issue(
                "old",
                "Error: kaboom",
                4,
                now - 2 * 3_600_000,
                now - 3_600_000,
                "open",
            ),
            issue(
                "fp1",
                "Error: kaboom",
                5,
                now - 60_000,
                now - 60_000,
                "open",
            ),
        ];
        assert_eq!(spike_verdict(&issues, now), None, "five is quiet");

        issues.push(issue(
            "fp2",
            "Error: kaboom",
            5,
            now - 60_000,
            now - 60_000,
            "open",
        ));
        assert_eq!(
            spike_verdict(&issues, now),
            Some(SpikeVerdict::Burst { events: 10 }),
            "ten fresh events trip the burst rule"
        );
    }

    #[test]
    fn spike_new_fingerprint_after_quiet_day() {
        let now = 100_000_000;
        let issues = vec![
            issue(
                "old",
                "Error: kaboom",
                4,
                now - 2 * 86_400_000,
                now - 2 * 86_400_000,
                "open",
            ),
            issue(
                "new",
                "Error: kaboom",
                1,
                now - 60_000,
                now - 60_000,
                "open",
            ),
        ];
        assert_eq!(
            spike_verdict(&issues, now),
            Some(SpikeVerdict::NewAfterQuiet {
                fingerprints: vec!["new".to_string()],
            }),
            "new fingerprint after a quiet day alerts"
        );
    }

    #[test]
    fn spike_silent_when_errors_are_ongoing() {
        let now = 100_000_000;
        // Errors an hour ago mean this is ongoing, not a new spike — and a
        // single fresh event is far below the burst bar.
        let issues = vec![
            issue(
                "old",
                "Error: kaboom",
                4,
                now - 2 * 3_600_000,
                now - 3_600_000,
                "open",
            ),
            issue(
                "new",
                "Error: kaboom",
                1,
                now - 60_000,
                now - 60_000,
                "open",
            ),
        ];
        assert_eq!(spike_verdict(&issues, now), None);
    }

    #[test]
    fn spike_ignores_non_open_issues() {
        let now = 100_000_000;
        // A fat ignored issue neither bursts nor counts as recent-old:
        // ignoring is the owner's explicit opt-out.
        let ignored = vec![issue(
            "noisy",
            "Error: kaboom",
            50,
            now - 60_000,
            now - 60_000,
            "ignored",
        )];
        assert_eq!(spike_verdict(&ignored, now), None);

        // A resolved issue seen an hour ago does not block the
        // quiet-period rule either; only open history does.
        let issues = vec![
            issue(
                "done",
                "Error: kaboom",
                4,
                now - 2 * 3_600_000,
                now - 3_600_000,
                "resolved",
            ),
            issue(
                "new",
                "Error: kaboom",
                1,
                now - 60_000,
                now - 60_000,
                "open",
            ),
        ];
        assert_eq!(
            spike_verdict(&issues, now),
            Some(SpikeVerdict::NewAfterQuiet {
                fingerprints: vec!["new".to_string()],
            })
        );
        let resolved_only = vec![issue(
            "done",
            "Error: kaboom",
            50,
            now - 60_000,
            now - 60_000,
            "resolved",
        )];
        assert_eq!(spike_verdict(&resolved_only, now), None);
    }

    #[test]
    fn spike_window_and_quiet_boundaries_are_inclusive() {
        let now = 100_000_000;
        let edge = now - SPIKE_WINDOW_MS;
        // Born exactly at the window edge: inside the burst sum.
        let at_edge = vec![issue("fp", "Error: kaboom", 10, edge, edge, "open")];
        assert_eq!(
            spike_verdict(&at_edge, now),
            Some(SpikeVerdict::Burst { events: 10 })
        );
        // One millisecond older: outside the burst sum, and not fresh.
        let past_edge = vec![issue("fp", "Error: kaboom", 10, edge - 1, edge - 1, "open")];
        assert_eq!(spike_verdict(&past_edge, now), None);

        // Last seen exactly QUIET_MS ago still blocks the quiet rule;
        // one millisecond older lets it fire.
        for (last_seen, fires) in [(now - QUIET_MS, false), (now - QUIET_MS - 1, true)] {
            let issues = vec![
                issue(
                    "old",
                    "Error: kaboom",
                    1,
                    now - 2 * QUIET_MS,
                    last_seen,
                    "open",
                ),
                issue(
                    "new",
                    "Error: kaboom",
                    1,
                    now - 60_000,
                    now - 60_000,
                    "open",
                ),
            ];
            let verdict = spike_verdict(&issues, now);
            if fires {
                assert!(
                    matches!(verdict, Some(SpikeVerdict::NewAfterQuiet { .. })),
                    "quiet edge at {last_seen} should fire: {verdict:?}"
                );
            } else {
                assert_eq!(verdict, None, "quiet edge at {last_seen} must block");
            }
        }
    }

    #[test]
    fn spike_quiet_verdict_caps_fingerprints_at_five_newest() {
        let now = 100_000_000;
        let mut issues = vec![issue(
            "stale",
            "Error: kaboom",
            1,
            now - 2 * QUIET_MS,
            now - 2 * QUIET_MS,
            "open",
        )];
        for i in 0..7 {
            let first = now - 60_000 + i * 1_000;
            issues.push(issue(
                &format!("fp{i}"),
                "Error: kaboom",
                1,
                first,
                first,
                "open",
            ));
        }
        assert_eq!(
            spike_verdict(&issues, now),
            Some(SpikeVerdict::NewAfterQuiet {
                fingerprints: vec![
                    "fp6".to_string(),
                    "fp5".to_string(),
                    "fp4".to_string(),
                    "fp3".to_string(),
                    "fp2".to_string(),
                ],
            }),
            "five newest fresh fingerprints, newest first"
        );
    }

    #[tokio::test]
    async fn spike_sweep_sends_burst_and_debounces_per_app_for_6h() {
        let pool = test_pool().await;
        let (config, codes) = test_config();
        seed_user(&pool, "u1", "owner@example.com").await;
        seed_app_row(&pool, "app1", "shop", "u1", "noite", Some("h-shop")).await;
        seed_app_row(&pool, "app2", "blog", "u1", "noite", Some("h-blog")).await;
        let now = 100_000_000;
        let issuer = "http://outer.localhost:8080";
        let (stub, client) = stub_client().await;
        // The sweep reads apps in slug order (blog, then shop): one
        // script per app. Blog is quiet; shop bursts.
        script_overview(&stub.state, vec![]).await;
        script_overview(
            &stub.state,
            vec![wire_issue("fp1", "Error: kaboom", 12, now - 60_000)],
        )
        .await;

        let ctx = ctx(&pool, &config.email, issuer);
        check_error_spikes(&ctx, Some(&client), now).await;
        let mail = sent_to(&codes, "owner@example.com").expect("spike emails the owner");
        assert!(
            mail.contains("Error spike on shop"),
            "names the app: {mail}"
        );
        assert!(
            mail.contains("12 new app errors in the last 15 minutes on shop."),
            "burst line: {mail}"
        );
        assert!(
            mail.contains("/console?app=shop&t=errors"),
            "links to errors: {mail}"
        );
        assert!(
            mail.contains("Turn off error spike emails:"),
            "error-spike unsubscribe travels in the mail: {mail}"
        );
        assert_eq!(spike_sends(&pool, "app1").await, 1);
        assert_eq!(spike_sends(&pool, "app2").await, 0);

        // A second app on the same owner is debounced independently: its
        // burst still sends while shop is inside its 6 h window. (The
        // capture map is keyed by recipient, so the blog mail overwrites
        // shop's there; the ledger rows are the per-app truth.)
        // Sweep order is slug order (blog, then shop): one script each.
        script_overview(
            &stub.state,
            vec![wire_issue("fp1", "Error: kaboom", 12, now - 60_000)],
        )
        .await;
        script_overview(
            &stub.state,
            vec![wire_issue("fp-b", "Error: kaboom", 12, now + 60_000)],
        )
        .await;
        check_error_spikes(&ctx, Some(&client), now + 120_000).await;
        let mail = sent_to(&codes, "owner@example.com").expect("blog spike emails too");
        assert!(
            mail.contains("Error spike on blog"),
            "per-app debounce: {mail}"
        );
        assert_eq!(spike_sends(&pool, "app1").await, 1, "shop still debounced");
        assert_eq!(spike_sends(&pool, "app2").await, 1);

        // Past the 6 h debounce a fresh burst on shop sends again (blog,
        // first in slug order, stays quiet).
        let later = now + SPIKE_DEBOUNCE_MS + 60_000;
        script_overview(&stub.state, vec![]).await;
        script_overview(
            &stub.state,
            vec![wire_issue("fp3", "Error: again", 12, later - 60_000)],
        )
        .await;
        check_error_spikes(&ctx, Some(&client), later).await;
        assert_eq!(
            spike_sends(&pool, "app1").await,
            2,
            "debounce expires after 6 h"
        );
        assert!(
            stub.state.minted_grants().await.is_empty(),
            "the spike sweep reads through the service grant and mints nothing"
        );
    }

    #[tokio::test]
    async fn spike_sweep_quiet_email_names_messages_not_fingerprints() {
        let pool = test_pool().await;
        let (config, codes) = test_config();
        seed_user(&pool, "u1", "owner@example.com").await;
        seed_app_row(&pool, "app1", "shop", "u1", "noite", Some("h-shop")).await;
        let now = 100_000_000;
        let (stub, client) = stub_client().await;
        // One group: the stale fingerprint plus two fresh ones sharing a
        // message.
        script_overview(
            &stub.state,
            vec![
                wire_issue("old", "Error: kaboom", 4, now - 2 * 86_400_000),
                wire_issue(
                    "fp-abc-123",
                    "TypeError: Cannot read properties of null",
                    1,
                    now - 60_000,
                ),
                wire_issue(
                    "fp-def-456",
                    "TypeError: Cannot read properties of null",
                    1,
                    now - 60_000,
                ),
            ],
        )
        .await;

        let ctx = ctx(&pool, &config.email, "http://outer.localhost:8080");
        check_error_spikes(&ctx, Some(&client), now).await;
        let mail = sent_to(&codes, "owner@example.com").expect("quiet-day spike emails");
        assert!(
            mail.contains("New errors on shop after a quiet day"),
            "plural, names the app: {mail}"
        );
        assert_eq!(
            mail.matches("TypeError: Cannot read properties of null")
                .count(),
            1,
            "duplicate messages deduped: {mail}"
        );
        assert!(!mail.contains("fp-abc-123"), "no raw fingerprints: {mail}");
        assert!(!mail.contains("fp-def-456"), "no raw fingerprints: {mail}");
        assert!(
            mail.contains("/console?app=shop&t=errors"),
            "links to the errors view: {mail}"
        );
    }

    #[tokio::test]
    async fn spike_sweep_respects_the_error_spike_toggle() {
        let pool = test_pool().await;
        let (config, codes) = test_config();
        seed_user(&pool, "u1", "owner@example.com").await;
        set_prefs(
            &pool,
            "u1",
            &PrefsPatch {
                error_spike: Some(false),
                ..PrefsPatch::default()
            },
            0,
        )
        .await
        .unwrap();
        seed_app_row(&pool, "app1", "shop", "u1", "noite", Some("h-shop")).await;
        let now = 100_000_000;
        let (stub, client) = stub_client().await;
        script_overview(
            &stub.state,
            vec![wire_issue("fp1", "Error: kaboom", 12, now - 60_000)],
        )
        .await;

        let ctx = ctx(&pool, &config.email, "http://outer.localhost:8080");
        check_error_spikes(&ctx, Some(&client), now).await;
        assert_eq!(
            sent_to(&codes, "owner@example.com"),
            None,
            "toggled off: silent"
        );
        assert_eq!(spike_sends(&pool, "app1").await, 0, "no ledger row either");
    }

    #[tokio::test]
    async fn spike_sweep_attributes_each_app_to_its_owner() {
        let pool = test_pool().await;
        let (config, codes) = test_config();
        seed_user(&pool, "u1", "owner@example.com").await;
        seed_user(&pool, "u2", "other@example.com").await;
        seed_app_row(&pool, "app1", "shop", "u1", "noite", Some("h-shop")).await;
        seed_app_row(&pool, "app2", "blog", "u2", "noite", Some("h-blog")).await;
        let now = 100_000_000;
        let (stub, client) = stub_client().await;
        // Insertion order (shop, blog): one script each.
        script_overview(
            &stub.state,
            vec![wire_issue("fp1", "Error: kaboom", 12, now - 60_000)],
        )
        .await;
        script_overview(
            &stub.state,
            vec![wire_issue("fp2", "Error: kaboom", 12, now - 60_000)],
        )
        .await;

        let ctx = ctx(&pool, &config.email, "http://outer.localhost:8080");
        check_error_spikes(&ctx, Some(&client), now).await;
        let shop_mail = sent_to(&codes, "owner@example.com").expect("shop owner emailed");
        let blog_mail = sent_to(&codes, "other@example.com").expect("blog owner emailed");
        assert!(shop_mail.contains("Error spike on shop"), "{shop_mail}");
        assert!(!shop_mail.contains("Error spike on blog"), "{shop_mail}");
        assert!(blog_mail.contains("Error spike on blog"), "{blog_mail}");
        assert!(!blog_mail.contains("Error spike on shop"), "{blog_mail}");
    }

    #[tokio::test]
    async fn spike_sweep_skips_native_rows_and_continues() {
        let pool = test_pool().await;
        let (config, codes) = test_config();
        seed_user(&pool, "u1", "owner@example.com").await;
        // Slug sorts first: the sweep meets the native row before the
        // hosted one and must skip it, not abort on it.
        seed_app_row(&pool, "app0", "aaa-legacy", "u1", "native", None).await;
        seed_app_row(&pool, "app1", "shop", "u1", "noite", Some("h-shop")).await;
        let now = 100_000_000;
        let (stub, client) = stub_client().await;
        script_overview(
            &stub.state,
            vec![wire_issue("fp1", "Error: kaboom", 12, now - 60_000)],
        )
        .await;

        let ctx = ctx(&pool, &config.email, "http://outer.localhost:8080");
        check_error_spikes(&ctx, Some(&client), now).await;
        let mail = sent_to(&codes, "owner@example.com").expect("hosted app still emails");
        assert!(mail.contains("Error spike on shop"), "{mail}");
        assert_eq!(
            spike_sends(&pool, "app0").await,
            0,
            "native row never reads local tables"
        );
        assert_eq!(spike_sends(&pool, "app1").await, 1);
    }

    #[tokio::test]
    async fn spike_sweep_failure_leaves_no_debounce_row_and_retries() {
        let pool = test_pool().await;
        let (config, codes) = test_config();
        seed_user(&pool, "u1", "owner@example.com").await;
        seed_app_row(&pool, "app1", "shop", "u1", "noite", Some("h-shop")).await;
        let now = 100_000_000;
        let (stub, client) = stub_client().await;
        script_overview(
            &stub.state,
            vec![wire_issue("fp1", "Error: kaboom", 12, now - 60_000)],
        )
        .await;
        let ctx = ctx(&pool, &config.email, "http://outer.localhost:8080");

        // No client at all, then a client whose Noite is unreachable:
        // silent ticks, and crucially no debounce row, so the spike is
        // not swallowed for 6 h.
        check_error_spikes(&ctx, None, now).await;
        let dead = crate::platform::NoitePlatform::for_tests("http://127.0.0.1:1");
        check_error_spikes(&ctx, Some(&dead), now).await;
        assert_eq!(
            sent_to(&codes, "owner@example.com"),
            None,
            "failed ticks send nothing"
        );
        assert_eq!(
            spike_sends(&pool, "app1").await,
            0,
            "failed ticks record nothing"
        );

        // The next healthy tick catches the same burst up.
        check_error_spikes(&ctx, Some(&client), now).await;
        let mail = sent_to(&codes, "owner@example.com").expect("retry tick emails");
        assert!(mail.contains("Error spike on shop"), "{mail}");
        assert_eq!(spike_sends(&pool, "app1").await, 1);
    }

    // --- mail opt-out contract ---

    const ISSUER: &str = "http://outer.localhost:8080";
    const NOW: i64 = 1_800_000_000_000;

    fn all_scopes() -> Vec<&'static str> {
        vec![
            KIND_DEPLOY_FAILED,
            KIND_ERROR_SPIKE,
            SCOPE_QUOTA,
            SCOPE_INACTIVITY,
            SCOPE_BILLING,
            SCOPE_COLLABORATION,
            SCOPE_OPS,
            SCOPE_MODERATION,
            SCOPE_APP_MESSAGES,
        ]
    }

    async fn opt_out(pool: &SqlitePool, user_id: &str, scope: &str) {
        apply_unsubscribe(pool, KEY, user_id, scope, 1_000)
            .await
            .unwrap();
    }

    /// Each scope suppresses exactly its own mail: opting out of one
    /// scope leaves every other scope deliverable, for account and
    /// address-hash opt-outs alike.
    #[tokio::test]
    async fn each_scope_suppresses_only_its_own_mail() {
        for scope in all_scopes() {
            let pool = test_pool().await;
            seed_user(&pool, "u1", "owner@example.com").await;
            opt_out(&pool, "u1", scope).await;
            for other in all_scopes() {
                let suppressed = mail_opted_out(&pool, KEY, Some("u1"), "owner@example.com", other)
                    .await
                    .unwrap();
                assert_eq!(suppressed, other == scope, "opt-out {scope}: {other}");
            }
            // Same matrix through the address hash (pre-account opt-out).
            let pool = test_pool().await;
            let id = email_id(KEY, "ghost@example.com");
            apply_unsubscribe_email(&pool, &id, scope, 1_000)
                .await
                .unwrap();
            for other in all_scopes() {
                let suppressed = mail_opted_out(&pool, KEY, None, "ghost@example.com", other)
                    .await
                    .unwrap();
                assert_eq!(suppressed, other == scope, "hash opt-out {scope}: {other}");
            }
        }
    }

    /// End to end: an opted-out scope's mail is suppressed (footer, headers
    /// and all) while a sibling scope still delivers with its footer.
    #[tokio::test]
    async fn opted_out_scope_suppresses_its_mail_only_end_to_end() {
        let pool = test_pool().await;
        let (config, codes) = test_config();
        seed_user(&pool, "u1", "owner@example.com").await;
        let app = test_app("app1", "shop", "u1");
        let ctx = ctx(&pool, &config.email, ISSUER);

        notify_deploy_failed(&ctx, &app, Some("build"), Some("boom"), None, NOW).await;
        let mail = sent_to(&codes, "owner@example.com").expect("deploy mail delivers");
        assert!(mail.contains("Turn off deploy failure emails"), "{mail}");
        assert!(mail.contains("List-Unsubscribe:"), "{mail}");
        assert!(
            mail.contains("/console?t=account#email-notifications"),
            "{mail}"
        );

        opt_out(&pool, "u1", KIND_DEPLOY_FAILED).await;
        codes.lock().unwrap().clear();
        notify_deploy_failed(&ctx, &app, Some("build"), Some("boom"), None, NOW).await;
        assert_eq!(
            sent_to(&codes, "owner@example.com"),
            None,
            "opted-out deploy mail is suppressed"
        );

        notify_quota(&ctx, "u1", 80, 100, NOW).await;
        let mail = sent_to(&codes, "owner@example.com").expect("quota still delivers");
        assert!(mail.contains("Turn off quota emails"), "{mail}");
    }

    /// Tokens already delivered keep working: the v1 shape (user id,
    /// fixed scopes, `all`, `quota`) verifies and applies exactly as
    /// before the new scopes existed.
    #[tokio::test]
    async fn v1_links_delivered_before_still_work() {
        let pool = test_pool().await;
        seed_user(&pool, "u1", "owner@example.com").await;
        let (user_id, scope) =
            verify_unsubscribe(KEY, &sign_unsubscribe(KEY, "u1", SCOPE_QUOTA)).unwrap();
        assert_eq!((user_id.as_str(), scope.as_str()), ("u1", SCOPE_QUOTA));
        opt_out(&pool, &user_id, &scope).await;
        let prefs = get_prefs(&pool, "u1").await.unwrap();
        assert!(!prefs.quota && prefs.deploy_failed && prefs.moderation);

        let (user_id, scope) =
            verify_unsubscribe(KEY, &sign_unsubscribe(KEY, "u1", SCOPE_ALL)).unwrap();
        opt_out(&pool, &user_id, &scope).await;
        assert_eq!(
            get_prefs(&pool, "u1").await.unwrap(),
            AlertPrefs {
                deploy_failed: false,
                error_spike: false,
                quota: false,
                inactivity: false,
                billing: false,
                collaboration: false,
                ops: false,
                moderation: false,
                app_messages: false,
            }
        );
    }

    /// The address-hash flow for recipients without an account: sign,
    /// verify, apply without login, idempotent, and still holding after
    /// the address creates an account — until switched back on.
    #[tokio::test]
    async fn v2_flow_for_accountless_recipient() {
        let pool = test_pool().await;
        let token = sign_unsubscribe_email(KEY, "Ghost@Example.com", SCOPE_COLLABORATION);
        assert!(!token.contains("ghost"), "no plaintext email in the token");
        let target = verify_unsubscribe_any(KEY, &token).unwrap();
        let hash = match target {
            UnsubTarget::Email(hash, scope) => {
                assert_eq!(scope, SCOPE_COLLABORATION);
                hash
            }
            UnsubTarget::Account(_, _) => panic!("email token reads as an account token"),
        };
        assert_eq!(hash, email_id(KEY, "ghost@example.com"), "normalised");
        for _ in 0..2 {
            apply_unsubscribe_email(&pool, &hash, SCOPE_COLLABORATION, 1_000)
                .await
                .unwrap();
        }
        assert!(
            mail_opted_out(&pool, KEY, None, "ghost@example.com", SCOPE_COLLABORATION)
                .await
                .unwrap()
        );
        assert!(
            !mail_opted_out(&pool, KEY, None, "ghost@example.com", SCOPE_BILLING)
                .await
                .unwrap()
        );

        // The address creates an account: the opt-out still holds.
        seed_user(&pool, "u9", "ghost@example.com").await;
        assert!(
            mail_opted_out(
                &pool,
                KEY,
                Some("u9"),
                "ghost@example.com",
                SCOPE_COLLABORATION
            )
            .await
            .unwrap(),
            "pre-account opt-out holds after signup"
        );
        // ... and the console shows it off until switched back on.
        let prefs = effective_prefs(&pool, KEY, "u9", "ghost@example.com")
            .await
            .unwrap();
        assert!(!prefs.collaboration && prefs.billing);
        set_prefs(
            &pool,
            "u9",
            &PrefsPatch {
                collaboration: Some(true),
                ..PrefsPatch::default()
            },
            2_000,
        )
        .await
        .unwrap();
        clear_email_optouts(
            &pool,
            KEY,
            "ghost@example.com",
            &PrefsPatch {
                collaboration: Some(true),
                ..PrefsPatch::default()
            },
        )
        .await
        .unwrap();
        assert!(
            !mail_opted_out(
                &pool,
                KEY,
                Some("u9"),
                "ghost@example.com",
                SCOPE_COLLABORATION
            )
            .await
            .unwrap(),
            "switching back on lifts the hash opt-out"
        );
    }

    /// Forged, wrong-key, unknown-scope and cross-scope tokens verify to
    /// nothing, and `all` never rides a v2 token.
    #[tokio::test]
    async fn forged_and_cross_scope_tokens_refused() {
        let good = sign_unsubscribe(KEY, "u1", SCOPE_BILLING);
        let mut bad = good.clone();
        bad.pop();
        bad.push(if bad.ends_with('A') { 'B' } else { 'A' });
        assert_eq!(verify_unsubscribe_any(KEY, &bad), None, "tampered tag");
        assert_eq!(
            verify_unsubscribe_any(b"wrong-key", &good),
            None,
            "wrong key"
        );
        assert_eq!(
            verify_unsubscribe_any(KEY, "v1.eA.bogus.eA"),
            None,
            "unknown scope"
        );
        // Cross-scope: the scope string no longer matches the tag.
        let parts: Vec<&str> = good.split('.').collect();
        let crossed = format!("{}.{}.{}.{}", parts[0], parts[1], SCOPE_QUOTA, parts[3]);
        assert_eq!(verify_unsubscribe_any(KEY, &crossed), None, "swapped scope");
        // `all` on a v2 token refuses even with a valid tag shape.
        let all_v2 = sign_unsubscribe_email(KEY, "ghost@example.com", SCOPE_ALL);
        assert_eq!(
            verify_unsubscribe_any(KEY, &all_v2),
            None,
            "v2 never carries all"
        );
        // Unknown garbage never verifies either side.
        for token in ["", "v2", "v1...", "v2.a.b", "v2.a.b.c.d.e"] {
            assert_eq!(verify_unsubscribe_any(KEY, token), None, "{token}");
        }
    }

    /// The owner daily cap: five noisy mails across apps, then silence —
    /// quota-style mail is exempt.
    #[tokio::test]
    async fn owner_daily_cap_suppresses_sixth_noisy_mail() {
        let pool = test_pool().await;
        let (config, codes) = test_config();
        seed_user(&pool, "u1", "owner@example.com").await;
        for (i, (id, slug)) in [("app1", "shop"), ("app2", "blog")].into_iter().enumerate() {
            let i = i as i64;
            sqlx::query(
                "INSERT INTO app (id, slug, owner_id, uid, port, internal_port, last_activity_at, created_at) \
                 VALUES (?1, ?2, 'u1', ?3, ?4, ?5, 0, 0)",
            )
            .bind(id)
            .bind(slug)
            .bind(10001 + i)
            .bind(18101 + 10 * i)
            .bind(18102 + 10 * i)
            .execute(&pool)
            .await
            .unwrap();
        }
        let ctx = ctx(&pool, &config.email, ISSUER);
        let app1 = test_app("app1", "shop", "u1");
        for i in 0..3 {
            record_send(&pool, "app1", KIND_DEPLOY_FAILED, NOW + i)
                .await
                .unwrap();
        }
        for i in 0..2 {
            record_send(&pool, "app2", KIND_ERROR_SPIKE, NOW + i)
                .await
                .unwrap();
        }
        assert!(owner_alert_cap_reached(&pool, "u1", NOW).await.unwrap());
        codes.lock().unwrap().clear();
        notify_deploy_failed(&ctx, &app1, Some("build"), Some("boom"), None, NOW).await;
        assert_eq!(
            sent_to(&codes, "owner@example.com"),
            None,
            "sixth noisy mail suppressed"
        );
        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM alert_send WHERE kind = 'deploy_failed'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(count, 3, "suppressed mail records nothing");

        // One send on the other app: the cap has room and this app's
        // debounce is open, so the mail goes out.
        sqlx::query("DELETE FROM alert_send")
            .execute(&pool)
            .await
            .unwrap();
        record_send(&pool, "app2", KIND_DEPLOY_FAILED, NOW)
            .await
            .unwrap();
        assert!(!owner_alert_cap_reached(&pool, "u1", NOW).await.unwrap());
        notify_deploy_failed(&ctx, &app1, Some("build"), Some("boom"), None, NOW).await;
        assert!(
            sent_to(&codes, "owner@example.com").is_some(),
            "under the cap delivers"
        );
    }

    /// Ledger pruning drops only rows older than the longest window, so a
    /// live debounce survives the sweep.
    #[tokio::test]
    async fn prune_keeps_live_windows_drops_old_rows() {
        let pool = test_pool().await;
        let old = NOW - 46 * 24 * 3_600_000;
        record_send(&pool, "app1", KIND_DEPLOY_FAILED, old)
            .await
            .unwrap();
        record_send(&pool, "app1", KIND_DEPLOY_FAILED, NOW - 3_000_000)
            .await
            .unwrap();
        assert_eq!(prune_alert_ledger(&pool, NOW).await.unwrap(), 1);
        assert!(
            !should_send(&pool, "app1", KIND_DEPLOY_FAILED, NOW, DEPLOY_DEBOUNCE_MS)
                .await
                .unwrap(),
            "the live debounce row survives pruning"
        );
        assert!(
            should_send(
                &pool,
                "app1",
                KIND_DEPLOY_FAILED,
                NOW + DEPLOY_DEBOUNCE_MS,
                1
            )
            .await
            .unwrap(),
            "the old row is gone"
        );
    }

    /// Moderation mail carries its own scope: opting out stops it and
    /// nothing else.
    #[tokio::test]
    async fn moderation_opt_out_suppresses_only_moderation_mail() {
        let pool = test_pool().await;
        let (config, _) = test_config();
        seed_user(&pool, "u1", "owner@example.com").await;
        let ctx = ctx(&pool, &config.email, ISSUER);
        let managed = |scope: &'static str| ManagedMail {
            to: "owner@example.com",
            user_id: Some("u1"),
            scope,
            subject: "s".to_string(),
            body: "b".to_string(),
            why: "w",
            manage: None,
            extra_headers: Vec::new(),
            from: None,
            debounce: None,
            now: NOW,
        };
        assert!(matches!(
            send_managed(&ctx, managed(SCOPE_MODERATION)).await,
            SendOutcome::Sent
        ));
        opt_out(&pool, "u1", SCOPE_MODERATION).await;
        assert!(matches!(
            send_managed(&ctx, managed(SCOPE_MODERATION)).await,
            SendOutcome::Suppressed
        ));
        assert!(matches!(
            send_managed(&ctx, managed(KIND_DEPLOY_FAILED)).await,
            SendOutcome::Sent
        ));
    }
}
