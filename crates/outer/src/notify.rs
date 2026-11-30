//! App notify emails: an app emails its own people.
//!
//! A deployed app gets two platform-provided Worker env vars,
//! `OUTER_NOTIFY_URL` (`{platform_url}/v1/notify`) and `OUTER_NOTIFY_TOKEN`.
//! Its server code calls that URL after a D1 insert (contact form, new
//! signup, alert) and Outer emails the app's owner and opted-in
//! collaborators — never arbitrary recipients. Anything else (receipts to
//! customers, digests) still goes through the app's own provider key.
//!
//! Rules, in order: the token is derived, never stored (deleting the app
//! invalidates it); recipients are never caller-controlled (only the owner
//! when their toggle is on, plus collaborators who opted in themselves and
//! have a linked account); the daily quota is claimed atomically BEFORE
//! sending so concurrent calls cannot exceed the cap; refused unless the app
//! is live and its owner unbanned.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use hkdf::Hkdf;
use sha2::Sha256;
use sqlx::SqlitePool;

use crate::auth::EmailSender;
use crate::secrets::SecretsKey;

/// Token prefix: `ont_<app_id>_<base64url(mac)>`.
pub const TOKEN_PREFIX: &str = "ont_";
/// HKDF `info`, domain-separated from every other `OUTER_SECRET` use.
pub const KEY_INFO: &[u8] = b"outer notify v1";
/// Platform-provided Worker env var carrying `{platform_url}/v1/notify`.
pub const NOTIFY_URL_VAR: &str = "OUTER_NOTIFY_URL";
/// Platform-provided Worker env var carrying the app's notify token.
pub const NOTIFY_TOKEN_VAR: &str = "OUTER_NOTIFY_TOKEN";
/// The request body is small JSON; anything bigger is not a notify call.
pub const MAX_BODY_BYTES: usize = 16 * 1024;
/// Subject: 1–150 chars, one line.
pub const MAX_SUBJECT_CHARS: usize = 150;
/// Text: 1–10,000 chars.
pub const MAX_TEXT_CHARS: usize = 10_000;
/// Per-app burst: at most this many calls per minute.
pub const BURST_PER_MINUTE: u32 = 10;
/// Window for [`BURST_PER_MINUTE`], in milliseconds.
pub const BURST_WINDOW_MS: i64 = 60_000;
/// Per-IP burst behind the tunnel, looser than the per-app one.
pub const IP_BURST_PER_MINUTE: u32 = 30;

/// The raw MAC behind [`derive_token`].
fn derive_mac(key: &SecretsKey, app_id: &str) -> [u8; 32] {
    let mut info = Vec::with_capacity(KEY_INFO.len() + 1 + app_id.len());
    info.extend_from_slice(KEY_INFO);
    info.push(0);
    info.extend_from_slice(app_id.as_bytes());
    let hk = Hkdf::<Sha256>::new(None, key.raw());
    let mut mac = [0u8; 32];
    hk.expand(&info, &mut mac)
        .expect("HKDF-SHA256 expands to 32 bytes");
    mac
}

/// Mint the app's notify token: `ont_<app_id>_<base64url(mac)>`. Derived,
/// never stored; rotation rides `OUTER_SECRET` like every other derived
/// value, and deleting the app invalidates it (no row, no send).
pub fn derive_token(key: &SecretsKey, app_id: &str) -> String {
    let mac = derive_mac(key, app_id);
    format!("{TOKEN_PREFIX}{app_id}_{}", URL_SAFE_NO_PAD.encode(mac))
}

/// Check a bearer token, returning the app id it was minted for. Anything
/// malformed, truncated or forged is `None`: callers answer 401 without
/// saying which half failed.
pub fn verify_token(key: &SecretsKey, token: &str) -> Option<String> {
    let rest = token.strip_prefix(TOKEN_PREFIX)?;
    // App ids are uuids (no `_`), while the base64url MAC may itself hold
    // `_`: the first `_` splits id from MAC.
    let (app_id, mac_b64) = rest.split_once('_')?;
    if app_id.is_empty() || app_id.contains('_') || mac_b64.is_empty() {
        return None;
    }
    let got = URL_SAFE_NO_PAD.decode(mac_b64).ok()?;
    let expected = derive_mac(key, app_id);
    if got.len() != expected.len() {
        return None;
    }
    // Constant time: a valid token cannot be forged byte by byte.
    if constant_time_eq::constant_time_eq(&got, &expected) {
        Some(app_id.to_string())
    } else {
        None
    }
}

/// Check the subject shape: 1–150 chars, a single line (no CR/LF/control).
/// The message names the fix.
pub fn check_subject(subject: &str) -> Result<(), String> {
    let len = subject.chars().count();
    if !(1..=MAX_SUBJECT_CHARS).contains(&len) {
        return Err(format!(
            "subject is {len} characters; keep subjects to 1-{MAX_SUBJECT_CHARS} characters"
        ));
    }
    if subject.chars().any(|c| c.is_control()) {
        return Err("subject must be a single line with no control characters".to_string());
    }
    Ok(())
}

/// Check the text shape: 1–10,000 chars. The message names the fix.
pub fn check_text(text: &str) -> Result<(), String> {
    let len = text.chars().count();
    if !(1..=MAX_TEXT_CHARS).contains(&len) {
        return Err(format!(
            "text is {len} characters; keep bodies to 1-{MAX_TEXT_CHARS} characters"
        ));
    }
    Ok(())
}

/// Sanitize a display name for the `From` header: drop control characters
/// (header-injection bytes), collapse whitespace, cap at the brand-name
/// width. Empty in, empty out — the caller falls back to the slug.
pub fn sanitize_display(raw: &str) -> String {
    let clean: String = raw.chars().filter(|c| !c.is_control()).collect();
    let collapsed = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed.trim();
    if trimmed.chars().count() <= crate::brand::MAX_NAME_CHARS {
        return trimmed.to_string();
    }
    trimmed
        .chars()
        .take(crate::brand::MAX_NAME_CHARS)
        .collect::<String>()
        .trim_end()
        .to_string()
}

/// The plain-text body: the caller's text plus the footer naming the sender
/// and the stop link (the console app page, where the toggle lives).
pub fn message_text(caller_text: &str, slug: &str, apps_domain: &str, console_url: &str) -> String {
    format!(
        "{caller_text}\n—\nSent by {slug}.{apps_domain} on Outer. Stop these emails: {console_url}"
    )
}

/// The console deep link behind the stop footer: the console's real app
/// URL shape (`/console?app=<slug>`), on the platform origin.
pub fn console_url(platform_url: &str, slug: &str) -> String {
    format!("{platform_url}/console?app={slug}")
}

/// The subscribed recipient addresses for `app`, oldest first: the owner
/// when their toggle is on, then collaborators who opted in themselves and
/// have a linked account. Owner duplicates (an owner email also invited as
/// a collaborator) send once.
pub async fn recipients(pool: &SqlitePool, app: &crate::apps::App) -> anyhow::Result<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    if app.notify_owner {
        let owner: Option<String> = sqlx::query_scalar("SELECT email FROM user WHERE id = ?1")
            .bind(&app.owner_id)
            .fetch_optional(pool)
            .await?;
        if let Some(email) = owner {
            out.push(email);
        }
    }
    let collabs: Vec<String> = sqlx::query_scalar(
        "SELECT email FROM app_collaborator \
         WHERE app_id = ?1 AND notify = 1 AND userId IS NOT NULL ORDER BY email",
    )
    .bind(&app.id)
    .fetch_all(pool)
    .await?;
    out.extend(collabs);
    // One send per address: the owner row and a collaborator row can share
    // an email, and SQLite collation is case-sensitive while mail is not.
    let mut seen = std::collections::HashSet::new();
    out.retain(|email| seen.insert(email.to_lowercase()));
    Ok(out)
}

/// Whether `owner_id` is currently banned: `banned` set and the ban not yet
/// expired (a NULL `banExpires` never expires). Mirrors the OAuth session
/// check, so every caller agrees on who counts as banned.
pub async fn owner_banned(pool: &SqlitePool, owner_id: &str) -> anyhow::Result<bool> {
    let row: Option<(i64, Option<i64>)> =
        sqlx::query_as("SELECT banned, banExpires FROM user WHERE id = ?1")
            .bind(owner_id)
            .fetch_optional(pool)
            .await?;
    let Some((banned, expires)) = row else {
        return Ok(true);
    };
    if banned == 0 {
        return Ok(false);
    }
    let now = crate::apps::now_ms();
    Ok(expires.is_none_or(|exp| exp > now))
}

/// Today's notify sends for `owner_id` (UTC `usage_day.notify_sent`).
pub async fn sent_today(pool: &SqlitePool, owner_id: &str) -> anyhow::Result<u64> {
    let used: Option<i64> =
        sqlx::query_scalar("SELECT notify_sent FROM usage_day WHERE userId = ?1 AND day = ?2")
            .bind(owner_id)
            .bind(crate::limits::today_utc())
            .fetch_optional(pool)
            .await?;
    Ok(used.unwrap_or(0).max(0) as u64)
}

/// The outcome of an atomic quota claim: admitted or refused, with the
/// day's usage either way for the refusal message.
pub struct ClaimOutcome {
    pub admitted: bool,
    pub used: u64,
    pub limit: u64,
}

/// Claim `count` recipient sends against the owner's daily cap, atomically
/// BEFORE sending. One conditional upsert: two racing calls at `cap - 1`
/// admit exactly one, because the second sees the first's row. A refused
/// call sends nothing; an admitted call that later fails to send keeps its
/// claim (bounded, like every other claim-then-act quota in the codebase).
pub async fn claim_quota(
    pool: &SqlitePool,
    owner_id: &str,
    plan: &str,
    count: u64,
) -> anyhow::Result<ClaimOutcome> {
    let limit = crate::limits::notify_limit(plan);
    if count == 0 {
        let used = sent_today(pool, owner_id).await?;
        return Ok(ClaimOutcome {
            admitted: true,
            used,
            limit,
        });
    }
    if count > limit {
        let used = sent_today(pool, owner_id).await?;
        return Ok(ClaimOutcome {
            admitted: false,
            used,
            limit,
        });
    }
    let day = crate::limits::today_utc();
    let rows = sqlx::query(
        "INSERT INTO usage_day (userId, day, notify_sent) VALUES (?1, ?2, ?3) \
         ON CONFLICT(userId, day) DO UPDATE SET notify_sent = notify_sent + ?3 \
         WHERE notify_sent + ?3 <= ?4",
    )
    .bind(owner_id)
    .bind(&day)
    .bind(count.min(i64::MAX as u64) as i64)
    .bind(limit.min(i64::MAX as u64) as i64)
    .execute(pool)
    .await?
    .rows_affected();
    let used = sent_today(pool, owner_id).await?;
    Ok(ClaimOutcome {
        admitted: rows > 0,
        used,
        limit,
    })
}

/// Send one copy per recipient (no shared To list), counting successes. A
/// failed copy warns without the address or body — those never reach a log
/// line — and the call continues with the rest.
pub async fn send_all(
    sender: &EmailSender,
    from: &crate::auth::email::EmailFrom,
    app_slug: &str,
    recipients: &[String],
    subject: &str,
    text: &str,
) -> usize {
    let mut sent = 0usize;
    for _to in recipients {
        let headers = [(String::from("X-Outer-App"), app_slug.to_string())];
        let header_refs: Vec<(&str, String)> = headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.clone()))
            .collect();
        match sender
            .send_text_from(from, _to, subject, text, &header_refs)
            .await
        {
            Ok(()) => sent += 1,
            Err(err) => tracing::warn!(
                app = %app_slug,
                error = %err.to_string(),
                "notify send failed for a recipient"
            ),
        }
    }
    sent
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> SecretsKey {
        SecretsKey::test_key()
    }

    #[test]
    fn token_round_trips_and_binds_the_app() {
        let token = derive_token(&key(), "app-1");
        assert!(token.starts_with(TOKEN_PREFIX));
        assert_eq!(verify_token(&key(), &token), Some("app-1".to_string()));
    }

    #[test]
    fn token_rejects_tampered_and_malformed() {
        let token = derive_token(&key(), "app-1");
        // Tampered MAC.
        let mut bad = token.clone();
        bad.pop();
        bad.push(if bad.ends_with('A') { 'B' } else { 'A' });
        assert_eq!(verify_token(&key(), &bad), None);
        // Wrong app: the MAC binds the id.
        let other = derive_token(&key(), "app-2");
        assert_ne!(verify_token(&key(), &other), Some("app-1".to_string()));
        // Malformed shapes.
        for malformed in [
            "",
            "ont_",
            "ont_app-1",
            "bogus_app-1_AAAA",
            "ont_app-1_!!!",
            "ont_app-1_AA",
        ] {
            assert_eq!(verify_token(&key(), malformed), None, "{malformed}");
        }
    }

    #[test]
    fn token_is_stable_per_app_and_secret() {
        assert_eq!(derive_token(&key(), "app-1"), derive_token(&key(), "app-1"));
        assert_ne!(derive_token(&key(), "app-1"), derive_token(&key(), "app-2"));
    }

    #[test]
    fn subject_rejects_injection_and_length() {
        assert!(check_subject("New signup").is_ok());
        assert!(check_subject("").is_err());
        assert!(check_subject(&"s".repeat(150)).is_ok());
        assert!(check_subject(&"s".repeat(151)).is_err());
        for bad in ["line one\nline two", "a\rb", "tab\there", "null\0byte"] {
            assert!(check_subject(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn text_rejects_empty_and_overlong() {
        assert!(check_text("hello").is_ok());
        assert!(check_text("").is_err());
        assert!(check_text(&"t".repeat(10_000)).is_ok());
        assert!(check_text(&"t".repeat(10_001)).is_err());
    }

    #[test]
    fn display_name_strips_header_bytes() {
        assert_eq!(sanitize_display("Grocery"), "Grocery");
        assert_eq!(sanitize_display("A\r\nBcc: evil@x"), "ABcc: evil@x");
        assert_eq!(sanitize_display("  spaced   out  "), "spaced out");
        assert_eq!(sanitize_display("\n\r"), "");
    }

    async fn pool() -> SqlitePool {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("notify.sqlite"))
            .await
            .unwrap();
        std::mem::forget(dir);
        pool
    }

    async fn seed(pool: &SqlitePool) {
        sqlx::query(
            "INSERT INTO user (id, email, plan, lastActiveAt, createdAt, updatedAt) \
             VALUES ('owner1', 'owner@example.com', 'free', 0, 0, 0), \
                    ('c1', 'c1@example.com', 'free', 0, 0, 0), \
                    ('pending1', 'pending@example.com', 'free', 0, 0, 0)",
        )
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO app (id, slug, owner_id, uid, port, internal_port, \
             last_activity_at, created_at) \
             VALUES ('app1', 'shop', 'owner1', 300001, 20001, 20002, 0, 0)",
        )
        .execute(pool)
        .await
        .unwrap();
        // Opted-in with an account, opted-in without one, not opted in.
        sqlx::query(
            "INSERT INTO app_collaborator (app_id, email, userId, added_at, notify) \
             VALUES ('app1', 'c1@example.com', 'c1', 1, 1), \
                    ('app1', 'ghost@example.com', NULL, 2, 1), \
                    ('app1', 'pending@example.com', 'pending1', 3, 0)",
        )
        .execute(pool)
        .await
        .unwrap();
    }

    async fn app(pool: &SqlitePool) -> crate::apps::App {
        crate::apps::get_by_slug(pool, "shop")
            .await
            .unwrap()
            .expect("seeded app")
    }

    #[tokio::test]
    async fn recipients_select_owner_and_opted_in_linked() {
        let pool = pool().await;
        seed(&pool).await;
        let got = recipients(&pool, &app(&pool).await).await.unwrap();
        assert_eq!(got, vec!["owner@example.com", "c1@example.com"]);
    }

    #[tokio::test]
    async fn recipients_drop_owner_when_toggled_off() {
        let pool = pool().await;
        seed(&pool).await;
        sqlx::query("UPDATE app SET notify_owner = 0 WHERE id = 'app1'")
            .execute(&pool)
            .await
            .unwrap();
        let got = recipients(&pool, &app(&pool).await).await.unwrap();
        assert_eq!(got, vec!["c1@example.com"]);
    }

    #[tokio::test]
    async fn quota_claim_admits_then_refuses_at_the_cap() {
        let pool = pool().await;
        seed(&pool).await;
        // Free cap is 20: claim 19, then two racing claims of 1.
        let first = claim_quota(&pool, "owner1", "free", 19).await.unwrap();
        assert!(first.admitted);
        let (a, b) = tokio::join!(
            claim_quota(&pool, "owner1", "free", 1),
            claim_quota(&pool, "owner1", "free", 1)
        );
        let (a, b) = (a.unwrap(), b.unwrap());
        assert!(a.admitted != b.admitted, "exactly one claim at cap-1 wins");
        let used = sent_today(&pool, "owner1").await.unwrap();
        assert_eq!(used, 20);
        let over = claim_quota(&pool, "owner1", "free", 1).await.unwrap();
        assert!(!over.admitted);
        assert_eq!(over.limit, 20);
    }

    #[tokio::test]
    async fn banned_owner_is_refused() {
        let pool = pool().await;
        seed(&pool).await;
        assert!(!owner_banned(&pool, "owner1").await.unwrap());
        sqlx::query("UPDATE user SET banned = 1, banExpires = NULL WHERE id = 'owner1'")
            .execute(&pool)
            .await
            .unwrap();
        assert!(owner_banned(&pool, "owner1").await.unwrap());
        // An expired ban reads as unbanned.
        sqlx::query("UPDATE user SET banExpires = 1 WHERE id = 'owner1'")
            .execute(&pool)
            .await
            .unwrap();
        assert!(!owner_banned(&pool, "owner1").await.unwrap());
    }
}
