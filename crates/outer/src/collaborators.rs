//! Collaborators (spec §7.4, plan table owner-set 2026-10-26): Pro-only,
//! up to 10 per app.
//!
//! The owner (the account that created the app) invites by email. The invite
//! allowlists the email during the closed beta and emails it the spec
//! wording; the row's `userId` links when that email signs in (or is already
//! an account). Removal revokes access immediately but keeps nothing else:
//! the row is gone, so the next call answers `not_found` again.
//!
//! Collaborator access follows the owner's plan: on downgrade the rows stay
//! and every collaborator pauses until re-upgrade (spec §3). Everything a
//! collaborator does counts against the owner's plan (spec §3), so quota
//! checks take the owner's id.

use crate::apps::App;
use crate::auth::{normalize_email, EmailSender};

/// What the caller may do with an app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Owner,
    Collaborator,
}
/// Why `add` refused. Callers map these to the spec §8.3 codes; nothing
/// here carries a server path or token.
#[derive(Debug, thiserror::Error)]
pub enum AddError {
    /// The address is blank or has no usable shape.
    #[error("email {0:?} is not a usable address")]
    InvalidEmail(String),
    /// The owner invited themselves.
    #[error("that address already owns the app")]
    SelfInvite,
    /// The owner's plan allows no more (`limit` per app: Free 0, Pro 10).
    #[error("this app's plan allows {limit} collaborator(s)")]
    LimitReached { limit: u64 },
    /// The address is already on the list (joined or pending).
    #[error("that address is already a collaborator")]
    Duplicate,
    /// The database refused the insert or lookup.
    #[error("collaborator store failed: {0}")]
    Internal(#[from] anyhow::Error),
}

/// One invite row: `joined` is true once the email has signed in and linked.
#[derive(Debug, Clone)]
pub struct Collaborator {
    pub email: String,
    pub joined: bool,
    pub added_at: i64,
}

/// The caller's [`Role`] on the app, or `None` when the slug should read as
/// missing (spec §8.2: a slug the caller has no role on answers `not_found`,
/// exactly like a missing one). Access follows the owner's plan: Pro grants
/// every row; Free grants none, so a downgrade pauses every collaborator
/// without deleting them and an upgrade restores access with no re-invite.
pub async fn role(
    pool: &sqlx::SqlitePool,
    app_id: &str,
    owner_id: &str,
    account_id: &str,
    account_email: &str,
) -> anyhow::Result<Option<Role>> {
    if owner_id == account_id {
        return Ok(Some(Role::Owner));
    }
    // L-42: a banned owner's collaborators lose tool access: the owner's
    // apps are parked as stopped, and the slug must read as missing for
    // everyone but the owner from here on (every MCP tool, the console and
    // the activity log gate through this one function, so nothing downstream
    // can wake the fleet for them either).
    if owner_banned(pool, owner_id).await? {
        return Ok(None);
    }
    let email = normalize_email(account_email);
    let row: Option<(Option<String>,)> = sqlx::query_as(
        "SELECT userId FROM app_collaborator WHERE app_id = ?1 AND (userId = ?2 OR email = ?3)",
    )
    .bind(app_id)
    .bind(account_id)
    .bind(&email)
    .fetch_optional(pool)
    .await?;
    let Some(_) = row else {
        return Ok(None);
    };
    if owner_plan(pool, owner_id).await? == "pro" {
        return Ok(Some(Role::Collaborator));
    }
    // Free: collaborators are Pro-only, so no row grants access. The rows
    // stay so an upgrade restores access with no re-invite.
    Ok(None)
}

/// The app's collaborators, oldest first.
pub async fn list(pool: &sqlx::SqlitePool, app_id: &str) -> anyhow::Result<Vec<Collaborator>> {
    #[derive(sqlx::FromRow)]
    struct Row {
        email: String,
        #[sqlx(rename = "userId")]
        user_id: Option<String>,
        added_at: i64,
    }
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT email, userId, added_at FROM app_collaborator \
         WHERE app_id = ?1 ORDER BY added_at ASC, rowid ASC",
    )
    .bind(app_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| Collaborator {
            email: row.email,
            joined: row.user_id.is_some(),
            added_at: row.added_at,
        })
        .collect())
}

/// Everything [`add`] needs to mail the invite: the sender plus the issuer
/// and unsubscribe key behind the invite's opt-out footer and headers.
pub struct InviteMail<'a> {
    pub sender: &'a EmailSender,
    pub issuer: &'a str,
    pub key: &'a [u8],
    pub mcp_url: &'a str,
}

/// Invite `raw_email` to `app`: the owner's plan cap (Free 0, Pro 10), the
/// insert (linking `userId` when the address already has an account), the
/// closed-beta allowlist, and the spec-worded email. Returns the stored row.
/// The invite takes effect even when its mail is suppressed (opt-out or
/// rate bound): only the mail is skipped, and the inviter is never told.
pub async fn add(
    pool: &sqlx::SqlitePool,
    mail: &InviteMail<'_>,
    app: &App,
    owner_email: &str,
    raw_email: &str,
) -> Result<Collaborator, AddError> {
    let email = normalize_email(raw_email);
    if !crate::auth::valid_email(&email) {
        return Err(AddError::InvalidEmail(raw_email.to_string()));
    }
    if email == normalize_email(owner_email) {
        return Err(AddError::SelfInvite);
    }
    let plan = owner_plan(pool, &app.owner_id)
        .await
        .map_err(AddError::Internal)?;
    let limit = crate::limits::collaborator_limit(&plan);
    // The count and the insert run in one immediate-write transaction: two
    // racing invites cannot both read under the cap and both insert. The
    // lock is per-database (SQLite takes the write lock up front), so this
    // closes the race across processes too, not just across tasks.
    let mut conn = pool
        .acquire()
        .await
        .map_err(|err| AddError::Internal(err.into()))?;
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut *conn)
        .await
        .map_err(|err| AddError::Internal(err.into()))?;
    let outcome = add_inner(&mut conn, app, &email, limit).await;
    match outcome {
        Ok((user_id, now)) => {
            if let Err(err) = sqlx::query("COMMIT").execute(&mut *conn).await {
                return Err(AddError::Internal(err.into()));
            }
            finish_invite(pool, mail, app, owner_email, &email, user_id, now).await
        }
        Err(err) => {
            let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
            Err(err)
        }
    }
}

/// The count check and the row insert, inside the caller's `BEGIN IMMEDIATE`
/// transaction. Returns the linked `userId` and the invite timestamp for the
/// email the caller sends after commit.
async fn add_inner(
    conn: &mut sqlx::SqliteConnection,
    app: &App,
    email: &str,
    limit: u64,
) -> Result<(Option<String>, i64), AddError> {
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM app_collaborator WHERE app_id = ?1")
        .bind(&app.id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|err| AddError::Internal(err.into()))?
        .unwrap_or(0);
    if count.max(0) as u64 >= limit {
        return Err(AddError::LimitReached { limit });
    }
    // An existing account links immediately; a future sign-in links through
    // [`link_user`].
    let user_id: Option<String> = sqlx::query_scalar("SELECT id FROM user WHERE email = ?1")
        .bind(email)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|err| AddError::Internal(err.into()))?;
    let now = now_ms();
    let inserted = sqlx::query(
        "INSERT INTO app_collaborator (app_id, email, userId, added_at) \
         VALUES (?1, ?2, ?3, ?4) ON CONFLICT(app_id, email) DO NOTHING",
    )
    .bind(&app.id)
    .bind(email)
    .bind(&user_id)
    .bind(now)
    .execute(&mut *conn)
    .await
    .map_err(|err| AddError::Internal(err.into()))?;
    if inserted.rows_affected() == 0 {
        return Err(AddError::Duplicate);
    }
    Ok((user_id, now))
}

/// The post-commit half of [`add`]: the closed-beta allowlist and the
/// spec-worded invite email. Runs after `COMMIT` so a rolled-back invite
/// never allowlists or mails. The row stands whatever the mail does: an
/// opt-out, a rate bound or a dead mailer only skips the mail, and the
/// inviter is never told.
async fn finish_invite(
    pool: &sqlx::SqlitePool,
    mail: &InviteMail<'_>,
    app: &App,
    owner_email: &str,
    email: &str,
    user_id: Option<String>,
    now: i64,
) -> Result<Collaborator, AddError> {
    // A Pro invite admits the email for the closed beta (spec §7.4).
    sqlx::query("INSERT INTO beta_allowlist (email, added_at) VALUES (?1, ?2) ON CONFLICT(email) DO NOTHING")
        .bind(email)
        .bind(now)
        .execute(pool)
        .await
        .map_err(|err| AddError::Internal(err.into()))?;
    let owner_name = owner_email
        .split('@')
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or(owner_email);
    let subject = format!("You've been added to {} on Outer", app.slug);
    let text = format!(
        "{owner_name} added you to {} on Outer. Ask your agent to connect to {}.",
        app.slug, mail.mcp_url,
    );
    // Adding then removing someone repeatedly must not mail them again and
    // again: at most one invite mail per (app, address) per day, and a
    // small daily cap per recipient address across all apps and inviters.
    let id = crate::alerts::email_id(mail.key, email);
    let pair_subject = format!("invite:{}:{id}", app.id);
    // Fail closed: when the cap cannot be read, the mail is skipped (the
    // invite still stands). An anti-spam bound must not fail open.
    let capped = match invite_cap_reached(pool, &id, now).await {
        Ok(capped) => capped,
        Err(err) => {
            tracing::warn!(app = %app.slug, email = %email, error = %format!("{err:#}"), "invite cap lookup failed; mail skipped");
            true
        }
    };
    if capped {
        tracing::info!(app = %app.slug, email = %email, "collaborator invite mail suppressed by daily cap");
    } else {
        let ctx = crate::alerts::Ctx {
            pool,
            sender: mail.sender,
            issuer: mail.issuer,
            key: mail.key,
        };
        match crate::alerts::send_managed(
            &ctx,
            crate::alerts::ManagedMail {
                to: email,
                user_id: user_id.as_deref(),
                scope: crate::alerts::SCOPE_COLLABORATION,
                subject,
                body: text,
                why: "You get this because someone added you to an app on Outer.",
                manage: None,
                extra_headers: Vec::new(),
                from: None,
                debounce: Some((
                    pair_subject,
                    crate::alerts::KIND_COLLAB_INVITE,
                    crate::alerts::INVITE_DEBOUNCE_MS,
                )),
                now,
            },
        )
        .await
        {
            crate::alerts::SendOutcome::Sent => {
                // The per-recipient side of the daily cap: exact-match rows,
                // one per delivered invite mail.
                if let Err(err) =
                    crate::alerts::record_send(pool, &id, crate::alerts::KIND_COLLAB_INVITE, now)
                        .await
                {
                    tracing::warn!(app = %app.slug, error = %format!("{err:#}"), "invite cap ledger insert failed");
                }
            }
            crate::alerts::SendOutcome::Suppressed => {}
            crate::alerts::SendOutcome::Failed => {
                tracing::warn!(app = %app.slug, email = %email, "collaborator invite email failed");
            }
        }
    }
    Ok(Collaborator {
        email: email.to_string(),
        joined: user_id.is_some(),
        added_at: now,
    })
}

/// True when the address already got [`crate::alerts::INVITE_DAILY_CAP_PER_RECIPIENT`]
/// invite mails in the last 24 h, across all apps and inviters.
async fn invite_cap_reached(pool: &sqlx::SqlitePool, id: &str, now: i64) -> anyhow::Result<bool> {
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM alert_send WHERE kind = 'collab_invite' AND subject = ?1 AND sent_at > ?2",
    )
    .bind(id)
    .bind(now - crate::alerts::INVITE_DEBOUNCE_MS)
    .fetch_optional(pool)
    .await?
    .unwrap_or(0);
    Ok(count >= crate::alerts::INVITE_DAILY_CAP_PER_RECIPIENT)
}

/// Remove `raw_email` from `app`. True when a row was there: removal revokes
/// access on the next call, since [`role`] reads this table every time. The
/// beta allowlist keeps the email (admission is sticky; re-invites resend).
pub async fn remove(
    pool: &sqlx::SqlitePool,
    app_id: &str,
    raw_email: &str,
) -> anyhow::Result<bool> {
    let email = normalize_email(raw_email);
    let deleted = sqlx::query("DELETE FROM app_collaborator WHERE app_id = ?1 AND email = ?2")
        .bind(app_id)
        .bind(&email)
        .execute(pool)
        .await?;
    if deleted.rows_affected() == 0 {
        return Ok(false);
    }
    // A removed collaborator may hold the app's notify token: bump the
    // generation so every issued token goes stale until the next deploy
    // mints fresh ones.
    crate::notify::bump_token_gen(pool, app_id).await?;
    Ok(true)
}

/// Link `app_collaborator.userId` when an address becomes an account. Called
/// from account creation (both the email-code and OAuth paths create rows
/// there); invites to existing accounts link in [`add`] instead.
pub async fn link_user(pool: &sqlx::SqlitePool, email: &str, user_id: &str) -> anyhow::Result<()> {
    sqlx::query("UPDATE app_collaborator SET userId = ?1 WHERE email = ?2 AND userId IS NULL")
        .bind(user_id)
        .bind(normalize_email(email))
        .execute(pool)
        .await?;
    Ok(())
}

async fn owner_plan(pool: &sqlx::SqlitePool, owner_id: &str) -> anyhow::Result<String> {
    let plan: Option<String> = sqlx::query_scalar("SELECT plan FROM user WHERE id = ?1")
        .bind(owner_id)
        .fetch_optional(pool)
        .await?;
    Ok(plan.unwrap_or_else(|| "free".to_string()))
}
/// Whether `owner_id` is currently banned (L-42): `banned` set and the ban
/// not yet expired. A NULL `banExpires` never expires (the operator ban in
/// `moderation::admin` writes NULL), mirroring the OAuth session check, so
/// every caller agrees on who counts as banned.
async fn owner_banned(pool: &sqlx::SqlitePool, owner_id: &str) -> anyhow::Result<bool> {
    let row: Option<(i64, Option<i64>)> =
        sqlx::query_as("SELECT banned, banExpires FROM user WHERE id = ?1")
            .bind(owner_id)
            .fetch_optional(pool)
            .await?;
    let now = chrono::Utc::now().timestamp();
    Ok(
        matches!(row, Some((banned, expires)) if banned != 0 && expires.is_none_or(|until| now < until)),
    )
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn setup() -> (tempfile::TempDir, sqlx::SqlitePool, App, EmailSender) {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("outer.sqlite"))
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO user (id, email, plan, lastActiveAt, createdAt, updatedAt) \
             VALUES ('owner', 'owner@example.com', 'free', 0, 0, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO app (id, slug, owner_id, uid, port, internal_port, \
             last_activity_at, created_at) \
             VALUES ('app1', 'shop', 'owner', 300001, 20001, 20002, 0, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        let app = crate::apps::get_by_slug(&pool, "shop")
            .await
            .unwrap()
            .unwrap();
        let sender = EmailSender::Capture {
            codes: std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        };
        (dir, pool, app, sender)
    }

    #[tokio::test]
    async fn free_invites_refuse_every_race() {
        let (_dir, pool, app, sender) = setup().await;
        // Collaborators are Pro-only: all eight racing invites hit the cap
        // and no row lands, however they interleave.
        let mut tasks = Vec::new();
        for i in 0..8 {
            let (pool, app, sender) = (pool.clone(), app.clone(), sender.clone());
            tasks.push(tokio::spawn(async move {
                let mail = InviteMail {
                    sender: &sender,
                    issuer: "https://outer.now",
                    key: b"test-unsub-key",
                    mcp_url: "https://outer.now",
                };
                add(
                    &pool,
                    &mail,
                    &app,
                    "owner@example.com",
                    &format!("racer{i}@example.com"),
                )
                .await
            }));
        }
        let mut limited = 0;
        for task in tasks {
            match task.await.unwrap() {
                Ok(_) => panic!("a Free invite landed, none should"),
                Err(AddError::LimitReached { limit: 0 }) => limited += 1,
                Err(other) => panic!("unexpected invite outcome: {other:?}"),
            }
        }
        assert_eq!(limited, 8, "every racing invite hits the cap");
        let rows: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM app_collaborator WHERE app_id = 'app1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(rows, 0);
    }

    #[tokio::test]
    async fn free_rows_pause_and_upgrade_restores() {
        let (_dir, pool, app, _) = setup().await;
        for email in ["first@example.com", "second@example.com"] {
            sqlx::query(
                "INSERT INTO app_collaborator (app_id, email, userId, added_at) \
                 VALUES ('app1', ?1, NULL, 1_700_000_000_000)",
            )
            .bind(email)
            .execute(&pool)
            .await
            .unwrap();
        }
        // Downgraded rows stay listed but grant nothing on Free.
        for email in ["first@example.com", "second@example.com"] {
            assert_eq!(
                role(&pool, &app.id, &app.owner_id, "nobody", email)
                    .await
                    .unwrap(),
                None,
                "no collaborator keeps access on Free"
            );
        }
        let listed = list(&pool, &app.id).await.unwrap();
        let order: Vec<&str> = listed.iter().map(|c| c.email.as_str()).collect();
        assert_eq!(order, ["first@example.com", "second@example.com"]);
        // Re-upgrade restores access with no re-invite.
        sqlx::query("UPDATE user SET plan = 'pro' WHERE id = 'owner'")
            .execute(&pool)
            .await
            .unwrap();
        for email in ["first@example.com", "second@example.com"] {
            assert_eq!(
                role(&pool, &app.id, &app.owner_id, "nobody", email)
                    .await
                    .unwrap(),
                Some(Role::Collaborator),
                "upgrade restores every paused row"
            );
        }
    }

    /// L-42: a banned owner's collaborators lose tool access — the slug
    /// reads as missing for everyone but the owner. An expired ban
    /// restores access.
    #[tokio::test]
    async fn banned_owner_cuts_off_collaborators() {
        let (_dir, pool, app, _) = setup().await;
        sqlx::query(
            "INSERT INTO app_collaborator (app_id, email, userId, added_at) \
             VALUES ('app1', 'friend@example.com', NULL, 1_700_000_000_000)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("UPDATE user SET plan = 'pro' WHERE id = 'owner'")
            .execute(&pool)
            .await
            .unwrap();
        // Pro owner: access before the ban.
        assert_eq!(
            role(
                &pool,
                &app.id,
                &app.owner_id,
                "nobody",
                "friend@example.com"
            )
            .await
            .unwrap(),
            Some(Role::Collaborator),
            "the collaborator has access before the ban"
        );
        // The operator ban parks the account (NULL expiry = permanent).
        sqlx::query("UPDATE user SET banned = 1, banExpires = NULL WHERE id = 'owner'")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            role(
                &pool,
                &app.id,
                &app.owner_id,
                "nobody",
                "friend@example.com"
            )
            .await
            .unwrap(),
            None,
            "a banned owner's collaborator loses access"
        );
        assert_eq!(
            role(&pool, &app.id, &app.owner_id, "owner", "owner@example.com")
                .await
                .unwrap(),
            Some(Role::Owner),
            "the owner row itself is untouched by the cutoff"
        );
        // An expired ban restores access: the cutoff follows the same clock
        // as the OAuth session check.
        sqlx::query("UPDATE user SET banExpires = 1 WHERE id = 'owner'")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            role(
                &pool,
                &app.id,
                &app.owner_id,
                "nobody",
                "friend@example.com"
            )
            .await
            .unwrap(),
            Some(Role::Collaborator),
            "an expired ban restores access"
        );
    }

    fn invite_mail<'a>(sender: &'a EmailSender) -> InviteMail<'a> {
        InviteMail {
            sender,
            issuer: "https://outer.now",
            key: b"test-unsub-key",
            mcp_url: "https://outer.now",
        }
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

    async fn invite_ledger_count(pool: &sqlx::SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM alert_send WHERE kind = 'collab_invite'")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// Adding then removing someone repeatedly mails once per day: the
    /// row still stands on every re-invite, and the inviter is never told
    /// the mail was skipped.
    #[tokio::test]
    async fn repeated_invites_mail_once_per_day_but_row_stands() {
        let (_dir, pool, app, _) = setup().await;
        sqlx::query("UPDATE user SET plan = 'pro' WHERE id = 'owner'")
            .execute(&pool)
            .await
            .unwrap();
        let (sender, codes) = capture_sender();
        let mail = invite_mail(&sender);

        let c1 = add(
            &pool,
            &mail,
            &app,
            "owner@example.com",
            "friend@example.com",
        )
        .await
        .unwrap();
        assert!(!c1.joined, "unknown address links nothing yet");
        let first = codes
            .lock()
            .unwrap()
            .get("friend@example.com")
            .cloned()
            .expect("first invite mails");
        assert!(first.contains("You've been added to shop"), "{first}");
        assert!(first.contains("List-Unsubscribe:"), "{first}");
        assert!(first.contains("List-Unsubscribe-Post:"), "{first}");
        assert!(
            first.contains("/console/alerts/unsubscribe?token="),
            "{first}"
        );
        assert_eq!(invite_ledger_count(&pool).await, 2);

        // Remove and re-invite inside the day: Ok (the invite stands), no
        // second mail, no new ledger rows.
        assert!(remove(&pool, "app1", "friend@example.com").await.unwrap());
        let c2 = add(
            &pool,
            &mail,
            &app,
            "owner@example.com",
            "friend@example.com",
        )
        .await
        .unwrap();
        assert!(!c2.joined);
        assert!(
            list(&pool, "app1")
                .await
                .unwrap()
                .iter()
                .any(|c| c.email == "friend@example.com"),
            "the re-invite row stands"
        );
        assert_eq!(invite_ledger_count(&pool).await, 2, "no second mail");
    }

    /// The per-address daily cap spans apps and inviters: with five
    /// delivered invite mails in the last day, the next invite still
    /// lands but stays silent.
    #[tokio::test]
    async fn invite_daily_cap_suppresses_but_keeps_the_row() {
        let (_dir, pool, app, _) = setup().await;
        sqlx::query("UPDATE user SET plan = 'pro' WHERE id = 'owner'")
            .execute(&pool)
            .await
            .unwrap();
        let (sender, codes) = capture_sender();
        let mail = invite_mail(&sender);
        let now = crate::auth::now_ms();
        let id = crate::alerts::email_id(b"test-unsub-key", "capped@example.com");
        for i in 0..5 {
            crate::alerts::record_send(
                &pool,
                &id,
                crate::alerts::KIND_COLLAB_INVITE,
                now - i * 3_600_000,
            )
            .await
            .unwrap();
        }
        let c = add(
            &pool,
            &mail,
            &app,
            "owner@example.com",
            "capped@example.com",
        )
        .await
        .expect("the invite stands past the cap");
        assert!(!c.joined);
        assert!(list(&pool, "app1")
            .await
            .unwrap()
            .iter()
            .any(|c| c.email == "capped@example.com"));
        assert_eq!(
            codes.lock().unwrap().get("capped@example.com"),
            None,
            "capped invite stays silent"
        );
        assert_eq!(invite_ledger_count(&pool).await, 5);
    }

    /// Fail closed: when the cap ledger cannot be read, the mail is
    /// skipped and the invite still lands.
    #[tokio::test]
    async fn invite_cap_lookup_failure_skips_mail_keeps_row() {
        let (_dir, pool, app, _) = setup().await;
        sqlx::query("UPDATE user SET plan = 'pro' WHERE id = 'owner'")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DROP TABLE alert_send")
            .execute(&pool)
            .await
            .unwrap();
        let (sender, codes) = capture_sender();
        let mail = invite_mail(&sender);
        add(
            &pool,
            &mail,
            &app,
            "owner@example.com",
            "unlucky@example.com",
        )
        .await
        .expect("the invite stands when the ledger is down");
        assert!(list(&pool, "app1")
            .await
            .unwrap()
            .iter()
            .any(|c| c.email == "unlucky@example.com"));
        assert_eq!(
            codes.lock().unwrap().get("unlucky@example.com"),
            None,
            "no mail without a readable cap"
        );
    }
}
