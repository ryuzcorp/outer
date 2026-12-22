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

/// Token prefix: `ont_<app_id>_<gen>_<base64url(mac)>`.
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

/// The raw MAC behind [`derive_token`]. Binds the app id AND the token
/// generation: bumping the generation (collaborator removal, owner
/// rotation) invalidates every issued token without touching the secret.
fn derive_mac(key: &SecretsKey, app_id: &str, gen: i64) -> [u8; 32] {
    let gen_text = gen.to_string();
    let mut info = Vec::with_capacity(KEY_INFO.len() + 2 + app_id.len() + gen_text.len());
    info.extend_from_slice(KEY_INFO);
    info.push(0);
    info.extend_from_slice(app_id.as_bytes());
    info.push(0);
    info.extend_from_slice(gen_text.as_bytes());
    let hk = Hkdf::<Sha256>::new(None, key.raw());
    let mut mac = [0u8; 32];
    hk.expand(&info, &mut mac)
        .expect("HKDF-SHA256 expands to 32 bytes");
    mac
}

/// Mint the app's notify token: `ont_<app_id>_<gen>_<base64url(mac)>`.
/// Derived, never stored; rotation rides `OUTER_SECRET` like every other
/// derived value, deleting the app invalidates it (no row, no send), and a
/// bumped generation makes it stale (the endpoint answers
/// `notify_token_rotated` until the next deploy mints a fresh one).
pub fn derive_token(key: &SecretsKey, app_id: &str, gen: i64) -> String {
    let mac = derive_mac(key, app_id, gen);
    format!(
        "{TOKEN_PREFIX}{app_id}_{gen}_{}",
        URL_SAFE_NO_PAD.encode(mac)
    )
}

/// Check a bearer token, returning the app id and the generation it was
/// minted for. A stale generation still verifies here: the caller compares
/// it against the row and answers `notify_token_rotated`. Anything
/// malformed, truncated or forged is `None`: callers answer 401 without
/// saying which half failed.
pub fn verify_token(key: &SecretsKey, token: &str) -> Option<(String, i64)> {
    let rest = token.strip_prefix(TOKEN_PREFIX)?;
    // App ids are uuids (no `_`), while the base64url MAC may itself hold
    // `_`: the app id ends at the first `_`, the generation at the next.
    let (app_id, rest) = rest.split_once('_')?;
    let (gen_text, mac_b64) = rest.split_once('_')?;
    if app_id.is_empty() || app_id.contains('_') || mac_b64.is_empty() {
        return None;
    }
    let gen: i64 = gen_text.parse().ok()?;
    let got = URL_SAFE_NO_PAD.decode(mac_b64).ok()?;
    let expected = derive_mac(key, app_id, gen);
    if got.len() != expected.len() {
        return None;
    }
    // Constant time: a valid token cannot be forged byte by byte.
    if constant_time_eq::constant_time_eq(&got, &expected) {
        Some((app_id.to_string(), gen))
    } else {
        None
    }
}

/// Bump the app's token generation (collaborator removal, owner rotation):
/// every issued token goes stale at once. Returns the new generation.
pub async fn bump_token_gen(pool: &SqlitePool, app_id: &str) -> anyhow::Result<i64> {
    sqlx::query("UPDATE app SET notify_token_gen = notify_token_gen + 1 WHERE id = ?1")
        .bind(app_id)
        .execute(pool)
        .await?;
    let gen: Option<i64> = sqlx::query_scalar("SELECT notify_token_gen FROM app WHERE id = ?1")
        .bind(app_id)
        .fetch_optional(pool)
        .await?;
    Ok(gen.unwrap_or(0))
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

/// The plain-text body: a fixed first line naming the sending app, then the
/// caller's text, then the footer naming the sender and the stop link (the
/// console app page, where the toggle lives). The fixed line keeps a
/// spoofed-looking subject honest about who sent it.
pub fn message_text(caller_text: &str, slug: &str, apps_domain: &str, console_url: &str) -> String {
    format!(
        "This message was sent by the app {slug}.{apps_domain}, not by Outer.\n\n{caller_text}\n—\nSent by {slug}.{apps_domain} on Outer. Stop these emails: {console_url}"
    )
}

/// The `From` display name for `app`: `<brand> via Outer`, sanitized. A
/// brand reaching for the platform's own name (any case of "outer") falls
/// back to the slug: only Outer signs as Outer.
pub fn from_display_name(app_name: Option<&str>, slug: &str) -> String {
    let display = sanitize_display(app_name.unwrap_or(slug));
    let display = if display.is_empty() || display.to_lowercase().contains("outer") {
        slug.to_string()
    } else {
        display
    };
    format!("{display} via Outer")
}

/// The console deep link behind the stop footer: the console's real app
/// URL shape (`/console?app=<slug>`), on the platform origin.
pub fn console_url(platform_url: &str, slug: &str) -> String {
    format!("{platform_url}/console?app={slug}")
}

/// The subscribed recipient addresses for `app` on the owner's `plan`,
/// oldest first: the owner when their toggle is on, then collaborators who
/// opted in themselves, have a linked account, AND still have access under
/// the plan rule ([`crate::collaborators::role`]: collaborators are
/// Pro-only, so on Free no collaborator row gets mail). Owner duplicates
/// (an owner email also invited as a collaborator) send once.
pub async fn recipients(
    pool: &SqlitePool,
    app: &crate::apps::App,
    plan: &str,
) -> anyhow::Result<Vec<String>> {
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
    // Collaborators are Pro-only: on Free no row gets mail, on Pro every
    // opted-in linked row does. This mirrors `role`, so mail and tool
    // access never disagree.
    if crate::limits::is_pro(plan) {
        let collabs: Vec<String> = sqlx::query_scalar(
            "SELECT email FROM app_collaborator \
             WHERE app_id = ?1 AND notify = 1 AND userId IS NOT NULL ORDER BY email",
        )
        .bind(&app.id)
        .fetch_all(pool)
        .await?;
        out.extend(collabs);
    }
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

/// Whether `email` opted out of this app's notify mail, in any of the
/// three layers: the per-app one-click opt-out, the in-app toggles
/// (`app.notify_owner`, `app_collaborator.notify`, checked by
/// [`recipients`]), or the account-level `app_messages` switch — which
/// covers every app, including ones created later. The link-based layers
/// have no account-gated toggle; this is the one lookup path for all of
/// them.
pub async fn notify_opted_out(
    pool: &SqlitePool,
    key: &[u8],
    app_id: &str,
    email: &str,
) -> anyhow::Result<bool> {
    let id = crate::alerts::email_id(key, email);
    let hit: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM email_optout WHERE email_hash = ?1 AND scope = ?2")
            .bind(&id)
            .bind(crate::alerts::notify_scope(app_id))
            .fetch_optional(pool)
            .await?;
    if hit.is_some() {
        return Ok(true);
    }
    let user_id: Option<String> = sqlx::query_scalar("SELECT id FROM user WHERE email = ?1")
        .bind(email)
        .fetch_optional(pool)
        .await?;
    let Some(user_id) = user_id else {
        return Ok(false);
    };
    Ok(!crate::alerts::get_prefs(pool, &user_id).await?.app_messages)
}

/// Lift the per-app one-click opt-out, e.g. when the recipient switches
/// notify back on in the console app page.
pub async fn clear_notify_optout(
    pool: &SqlitePool,
    key: &[u8],
    app_id: &str,
    email: &str,
) -> anyhow::Result<()> {
    let id = crate::alerts::email_id(key, email);
    sqlx::query("DELETE FROM email_optout WHERE email_hash = ?1 AND scope = ?2")
        .bind(&id)
        .bind(crate::alerts::notify_scope(app_id))
        .execute(pool)
        .await?;
    Ok(())
}

/// Everything one `send_all` call needs: the pool, key and issuer behind
/// the opt-out and footer, the sender and per-app identity, and the copy.
pub struct SendAll<'a> {
    pub pool: &'a SqlitePool,
    pub key: &'a [u8],
    pub issuer: &'a str,
    pub sender: &'a EmailSender,
    pub from: &'a crate::auth::email::EmailFrom,
    pub app: &'a crate::apps::App,
    pub recipients: &'a [String],
    pub subject: &'a str,
    pub text: &'a str,
}

/// Send one copy per recipient (no shared To list), counting successes. A
/// failed copy warns with the error kind only — the detail carries the
/// address, which never reaches a log line — and the call continues with
/// the rest. An opted-out recipient is skipped, never queued; every copy
/// carries the same one-click `List-Unsubscribe` headers as owner mail,
/// scoped to this app.
pub async fn send_all(args: &SendAll<'_>) -> usize {
    let pool = args.pool;
    let key = args.key;
    let issuer = args.issuer;
    let sender = args.sender;
    let from = args.from;
    let app = args.app;
    let recipients = args.recipients;
    let subject = args.subject;
    let text = args.text;
    let scope = crate::alerts::notify_scope(&app.id);
    let mut sent = 0usize;
    for to in recipients {
        let suppressed = notify_opted_out(pool, key, &app.id, to)
            .await
            .unwrap_or(false);
        if suppressed {
            tracing::info!(app = %app.slug, "notify send suppressed by opt-out");
            continue;
        }
        let user_id: Option<String> = sqlx::query_scalar("SELECT id FROM user WHERE email = ?1")
            .bind(to)
            .fetch_optional(pool)
            .await
            .unwrap_or(None);
        // The managed path appends the footer (why + one-click link +
        // manage link) and the List-Unsubscribe headers; the per-app tag
        // rides along as an extra header.
        let body = format!(
            "{text}\n\n---\nYou get this because the app {slug} sends you notifications.\n\
             Its own page (Stop these emails) holds the per-app switch.",
            slug = app.slug,
        );
        let outcome = sender
            .send_managed(
                pool,
                key,
                issuer,
                crate::alerts::ManagedMail {
                    to,
                    user_id: user_id.as_deref(),
                    scope: &scope,
                    subject: subject.to_string(),
                    body,
                    why: "You get this because the app sends you notifications.",
                    manage: Some(crate::notify::console_url(issuer, &app.slug)),
                    debounce: None,
                    now: crate::apps::now_ms(),
                    extra_headers: vec![("X-Outer-App".to_string(), app.slug.clone())],
                    from: Some(from.clone()),
                },
            )
            .await;
        match outcome {
            crate::alerts::SendOutcome::Sent => sent += 1,
            crate::alerts::SendOutcome::Suppressed => {}
            crate::alerts::SendOutcome::Failed => {
                tracing::warn!(app = %app.slug, "notify send failed for a recipient");
            }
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
        let token = derive_token(&key(), "app-1", 0);
        assert!(token.starts_with(TOKEN_PREFIX));
        assert_eq!(verify_token(&key(), &token), Some(("app-1".to_string(), 0)));
        let rotated = derive_token(&key(), "app-1", 3);
        assert_eq!(
            verify_token(&key(), &rotated),
            Some(("app-1".to_string(), 3))
        );
    }

    #[test]
    fn token_rejects_tampered_and_malformed() {
        let token = derive_token(&key(), "app-1", 0);
        // Tampered MAC.
        let mut bad = token.clone();
        bad.pop();
        bad.push(if bad.ends_with('A') { 'B' } else { 'A' });
        assert_eq!(verify_token(&key(), &bad), None);
        // Flipped generation: the MAC binds the gen, so it reads as forged.
        let flipped = token.replacen("_0_", "_1_", 1);
        assert_eq!(verify_token(&key(), &flipped), None);
        // Wrong app: the MAC binds the id.
        let other = derive_token(&key(), "app-2", 0);
        assert_ne!(verify_token(&key(), &other), Some(("app-1".to_string(), 0)));
        // A stale generation still verifies (the caller compares it against
        // the row and answers `notify_token_rotated`).
        assert_ne!(
            derive_token(&key(), "app-1", 0),
            derive_token(&key(), "app-1", 1)
        );
        // Malformed shapes.
        for malformed in [
            "",
            "ont_",
            "ont_app-1",
            "ont_app-1_0",
            "bogus_app-1_0_AAAA",
            "ont_app-1_x_AAAA",
            "ont_app-1_!!!",
            "ont_app-1_0_AA",
        ] {
            assert_eq!(verify_token(&key(), malformed), None, "{malformed}");
        }
    }

    #[test]
    fn token_is_stable_per_app_and_secret() {
        assert_eq!(
            derive_token(&key(), "app-1", 0),
            derive_token(&key(), "app-1", 0)
        );
        assert_ne!(
            derive_token(&key(), "app-1", 0),
            derive_token(&key(), "app-2", 0)
        );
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
        crate::db::open_ephemeral().await.unwrap()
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

    fn capture_sender() -> (
        EmailSender,
        std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, String>>>,
    ) {
        let codes = std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
        (
            EmailSender::Capture {
                codes: codes.clone(),
            },
            codes,
        )
    }

    fn send_args<'a>(
        pool: &'a SqlitePool,
        sender: &'a EmailSender,
        from: &'a crate::auth::email::EmailFrom,
        app: &'a crate::apps::App,
        recipients: &'a [String],
    ) -> SendAll<'a> {
        SendAll {
            pool,
            key: b"outer-test-unsub-key",
            issuer: "https://outer.now",
            sender,
            from,
            app,
            recipients,
            subject: "New signup",
            text: "someone signed up",
        }
    }

    #[tokio::test]
    async fn recipients_select_owner_and_opted_in_linked() {
        let pool = pool().await;
        seed(&pool).await;
        let got = recipients(&pool, &app(&pool).await, "pro").await.unwrap();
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
        let got = recipients(&pool, &app(&pool).await, "pro").await.unwrap();
        assert_eq!(got, vec!["c1@example.com"]);
    }

    #[tokio::test]
    async fn recipients_follow_the_pro_only_rule() {
        let pool = pool().await;
        seed(&pool).await;
        // A second opted-in, linked collaborator joins after the first.
        sqlx::query(
            "INSERT INTO user (id, email, plan, lastActiveAt, createdAt, updatedAt) \
             VALUES ('c2', 'c2@example.com', 'free', 0, 0, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO app_collaborator (app_id, email, userId, added_at, notify) \
             VALUES ('app1', 'c2@example.com', 'c2', 4, 1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        // Free is Pro-only for collaborators: no collaborator gets mail.
        let got = recipients(&pool, &app(&pool).await, "free").await.unwrap();
        assert_eq!(got, vec!["owner@example.com"]);
        // Pro admits every opted-in, linked collaborator.
        let got = recipients(&pool, &app(&pool).await, "pro").await.unwrap();
        assert_eq!(
            got,
            vec!["owner@example.com", "c1@example.com", "c2@example.com"]
        );
    }

    #[test]
    fn from_name_refuses_the_platform_name() {
        assert_eq!(
            from_display_name(Some("Grocery"), "shop"),
            "Grocery via Outer"
        );
        assert_eq!(from_display_name(None, "shop"), "shop via Outer");
        assert_eq!(from_display_name(Some(""), "shop"), "shop via Outer");
        for brand in ["outer", "Outer", "OUTER", "my outer app", "Outerbounds"] {
            assert_eq!(
                from_display_name(Some(brand), "shop"),
                "shop via Outer",
                "{brand}"
            );
        }
    }

    fn from() -> crate::auth::email::EmailFrom {
        crate::auth::email::EmailFrom {
            name: "Shop via Outer".to_string(),
            address: "hello@outer.now".to_string(),
        }
    }

    /// Per-app one-click opt-outs skip only that app's mail: other
    /// recipients still get their copy with footer and headers.
    #[tokio::test]
    async fn send_all_skips_per_app_opt_outs() {
        let pool = pool().await;
        seed(&pool).await;
        let app = app(&pool).await;
        let (sender, codes) = capture_sender();
        let from = from();
        crate::alerts::apply_unsubscribe_email(
            &pool,
            &crate::alerts::email_id(b"outer-test-unsub-key", "c1@example.com"),
            &crate::alerts::notify_scope("app1"),
            1_000,
        )
        .await
        .unwrap();
        let recipients = vec![
            "owner@example.com".to_string(),
            "c1@example.com".to_string(),
        ];
        let sent = send_all(&send_args(&pool, &sender, &from, &app, &recipients)).await;
        assert_eq!(sent, 1);
        let owner_mail = codes
            .lock()
            .unwrap()
            .get("owner@example.com")
            .cloned()
            .expect("owner still mailed");
        assert!(owner_mail.contains("List-Unsubscribe:"), "{owner_mail}");
        assert!(owner_mail.contains("X-Outer-App: shop"), "{owner_mail}");
        assert_eq!(
            codes.lock().unwrap().get("c1@example.com"),
            None,
            "opted-out collaborator stays silent"
        );
    }

    /// The account-level switch suppresses every app's mail for that
    /// person — owner and collaborator alike, including apps created
    /// later — while everyone else still gets theirs.
    #[tokio::test]
    async fn account_switch_suppresses_every_app_including_later_ones() {
        let pool = pool().await;
        seed(&pool).await;
        let app = app(&pool).await;
        let (sender, codes) = capture_sender();
        let from = from();
        for (user, scope) in [
            ("owner1", crate::alerts::SCOPE_APP_MESSAGES),
            ("c1", crate::alerts::SCOPE_APP_MESSAGES),
        ] {
            crate::alerts::apply_unsubscribe(&pool, b"outer-test-unsub-key", user, scope, 1_000)
                .await
                .unwrap();
        }
        let recipients = vec![
            "owner@example.com".to_string(),
            "c1@example.com".to_string(),
        ];
        let sent = send_all(&send_args(&pool, &sender, &from, &app, &recipients)).await;
        assert_eq!(sent, 0, "both opted out at the account level");
        assert!(codes.lock().unwrap().is_empty());

        // A later-created app is covered too: no per-app row needed.
        sqlx::query(
            "INSERT INTO app (id, slug, owner_id, uid, port, internal_port, \
             last_activity_at, created_at) \
             VALUES ('app2', 'newshop', 'owner1', 300002, 20003, 20004, 0, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        let app2 = crate::apps::get_by_slug(&pool, "newshop")
            .await
            .unwrap()
            .expect("seeded app");
        let recipients = vec!["owner@example.com".to_string()];
        let sent = send_all(&send_args(&pool, &sender, &from, &app2, &recipients)).await;
        assert_eq!(sent, 0, "later apps are covered by the account switch");

        // Switching back on restores mail without any per-app change.
        crate::alerts::set_prefs(
            &pool,
            "owner1",
            &crate::alerts::PrefsPatch {
                app_messages: Some(true),
                ..crate::alerts::PrefsPatch::default()
            },
            2_000,
        )
        .await
        .unwrap();
        let recipients = vec!["owner@example.com".to_string()];
        let sent = send_all(&send_args(&pool, &sender, &from, &app2, &recipients)).await;
        assert_eq!(sent, 1, "re-enable restores mail");
        assert!(codes.lock().unwrap().contains_key("owner@example.com"));
    }

    #[test]
    fn message_text_opens_with_the_fixed_sender_line() {
        let text = message_text(
            "hello",
            "shop",
            "outer.now",
            "https://outer.now/console?app=shop",
        );
        assert!(
            text.starts_with("This message was sent by the app shop.outer.now, not by Outer.\n\n"),
            "{text}"
        );
        assert!(text.contains("hello"), "{text}");
        assert!(
            text.contains("Stop these emails: https://outer.now/console?app=shop"),
            "{text}"
        );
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
