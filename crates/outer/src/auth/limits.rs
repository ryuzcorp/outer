//! Abuse limits on the `rate_limit_events` ledger: OTP sends (5/h per
//! email, 20/h per IP), DCR registrations (120/h per IP plus 300/h global),
//! account creation (3/day per IP). Rows older than the window stay until
//! the daily prune.

use sqlx::{SqliteConnection, SqlitePool};

/// Longest window `check_and_record` is called with (account creation,
/// 3/day per IP): rows older than `now - RETENTION_MS` are outside every
/// window, so the daily sweep may delete them. Bump it when adding a wider
/// window.
pub const RETENTION_MS: i64 = 86_400_000;

/// Count events for `subject` + `action` inside the window; when under the
/// limit, record this attempt and return `Ok(None)`. When the limit is hit,
/// return `Ok(Some(retry_after_s))`: the seconds until the oldest event in
/// the window ages out.
///
/// The count and the insert run in one `BEGIN IMMEDIATE` transaction: the
/// write lock is taken before the count is read, so concurrent callers
/// serialize (waiting on `busy_timeout`, never failing on a stale WAL
/// snapshot) and at most `limit` of them are admitted. A separate
/// count-then-insert let every request of a parallel burst read the same
/// count and pass (audit O-1, 2026-11-14: 200 parallel sends to one address
/// all went out).
pub async fn check_and_record(
    pool: &SqlitePool,
    subject: &str,
    action: &str,
    limit: u32,
    window_ms: i64,
    now: i64,
) -> anyhow::Result<Option<u64>> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let limited = check_and_record_in(&mut tx, subject, action, limit, window_ms, now).await?;
    tx.commit().await?;
    Ok(limited)
}

/// [`check_and_record`] inside the caller's already-`BEGIN IMMEDIATE`
/// transaction, so other writes (for example the abuse-report queue row)
/// commit or roll back with the quota claim. Returns `Ok(None)` when this
/// call claimed one slot, or `Ok(Some(retry_after_s))` when the window is
/// full and nothing was inserted.
pub async fn check_and_record_in(
    tx: &mut SqliteConnection,
    subject: &str,
    action: &str,
    limit: u32,
    window_ms: i64,
    now: i64,
) -> anyhow::Result<Option<u64>> {
    debug_assert!(
        window_ms <= RETENTION_MS,
        "window wider than the daily prune keeps: bump RETENTION_MS"
    );
    let inserted = sqlx::query(
        "INSERT INTO rate_limit_events (subject, action, created_at) \
         SELECT ?1, ?2, ?3 WHERE (SELECT COUNT(*) FROM rate_limit_events \
                                 WHERE subject = ?1 AND action = ?2 AND created_at > ?4) < ?5",
    )
    .bind(subject)
    .bind(action)
    .bind(now)
    .bind(now - window_ms)
    .bind(i64::from(limit))
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if inserted == 1 {
        return Ok(None);
    }
    let since = now - window_ms;
    let (count, oldest): (i64, Option<i64>) = sqlx::query_as(
        "SELECT COUNT(*), MIN(created_at) FROM rate_limit_events \
         WHERE subject = ? AND action = ? AND created_at > ?",
    )
    .bind(subject)
    .bind(action)
    .bind(since)
    .fetch_one(&mut *tx)
    .await?;
    if count >= i64::from(limit) {
        let retry_after_s = oldest
            .map(|first| (first + window_ms - now).max(1))
            .map(|wait_ms| ((wait_ms + 999) / 1000).max(1) as u64)
            .unwrap_or(1);
        return Ok(Some(retry_after_s));
    }
    Ok(None)
}

/// [`check_and_record`] without the record: for limits that count only some
/// outcomes (failed passwords), recorded afterwards with [`record`].
pub async fn check(
    pool: &SqlitePool,
    subject: &str,
    action: &str,
    limit: u32,
    window_ms: i64,
    now: i64,
) -> anyhow::Result<Option<u64>> {
    debug_assert!(
        window_ms <= RETENTION_MS,
        "window wider than the daily prune keeps: bump RETENTION_MS"
    );
    let since = now - window_ms;
    let (count, oldest): (i64, Option<i64>) = sqlx::query_as(
        "SELECT COUNT(*), MIN(created_at) FROM rate_limit_events \
         WHERE subject = ? AND action = ? AND created_at > ?",
    )
    .bind(subject)
    .bind(action)
    .bind(since)
    .fetch_one(pool)
    .await?;
    if count >= i64::from(limit) {
        let retry_after_s = oldest
            .map(|first| (first + window_ms - now).max(1))
            .map(|wait_ms| ((wait_ms + 999) / 1000).max(1) as u64)
            .unwrap_or(1);
        return Ok(Some(retry_after_s));
    }
    Ok(None)
}

/// Record one event for `subject` + `action`.
pub async fn record(
    pool: &SqlitePool,
    subject: &str,
    action: &str,
    now: i64,
) -> anyhow::Result<()> {
    sqlx::query("INSERT INTO rate_limit_events (subject, action, created_at) VALUES (?, ?, ?)")
        .bind(subject)
        .bind(action)
        .bind(now)
        .execute(pool)
        .await?;
    Ok(())
}

/// Wrong emailed codes that lock one canonical email out of verify AND send.
///
/// After [`OTP_WRONG_LIMIT`] compared wrong codes inside
/// [`OTP_WRONG_WINDOW_MS`] for one email, that email is refused for
/// [`OTP_LOCKOUT_BASE_MS`]; a repeat lockout within [`OTP_LOCKOUT_MEMORY_MS`]
/// of the previous one doubles the duration, capped at [`OTP_LOCKOUT_MAX_MS`].
/// Callers pass [`crate::auth::disposable::canonical_email_for_limits`]
/// output, so `a+1@x` and `a+2@x` (and Gmail dots) share one lockout while
/// account identity stays unfolded.
pub const OTP_WRONG_ACTION: &str = "otp_wrong";
pub const OTP_WRONG_LIMIT: u32 = 10;
pub const OTP_WRONG_WINDOW_MS: i64 = 3_600_000;
pub const OTP_LOCKOUT_BASE_MS: i64 = 15 * 60_000;
pub const OTP_LOCKOUT_MAX_MS: i64 = 4 * 3_600_000;
pub const OTP_LOCKOUT_MEMORY_MS: i64 = 24 * 3_600_000;

/// Seconds until `locked_until_ms`, rounded up (at least 1).
fn retry_after_s(locked_until_ms: i64, now: i64) -> u64 {
    (((locked_until_ms - now).max(1) + 999) / 1000).max(1) as u64
}

/// The live lockout for `canonical_email`, if any: `Some(retry_after_s)`
/// while `locked_until_ms` is in the future, else `None`. Unknown emails
/// read exactly like known ones (the table is keyed on the address alone,
/// never on account existence), so this reveals nothing about registration.
pub async fn otp_lockout_remaining(
    pool: &SqlitePool,
    canonical_email: &str,
    now: i64,
) -> anyhow::Result<Option<u64>> {
    let locked_until: Option<i64> =
        sqlx::query_scalar("SELECT locked_until_ms FROM otp_email_lockout WHERE email = ?")
            .bind(canonical_email)
            .fetch_optional(pool)
            .await?;
    Ok(match locked_until {
        Some(locked_until_ms) if locked_until_ms > now => Some(retry_after_s(locked_until_ms, now)),
        _ => None,
    })
}

/// Record one compared wrong code for `canonical_email` and, when the
/// window now holds [`OTP_WRONG_LIMIT`] wrongs, impose (or escalate) the
/// lockout. Returns `Some(retry_after_s)` exactly when this wrong tripped
/// the lockout.
///
/// The insert, the count and the lockout upsert run in one `BEGIN IMMEDIATE`
/// transaction, matching the claim-before-compare pattern in
/// `verify_code_attributed`: concurrent guesses serialize on the write lock,
/// so no two of them can both read a stale count and both skip the lockout.
/// Only compared guesses reach here (unclaimable ones never compared), so
/// the count is exactly the number of wrong comparisons.
pub async fn record_otp_wrong_and_lockout(
    pool: &SqlitePool,
    canonical_email: &str,
    now: i64,
) -> anyhow::Result<Option<u64>> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query("INSERT INTO rate_limit_events (subject, action, created_at) VALUES (?, ?, ?)")
        .bind(format!("email:{canonical_email}"))
        .bind(OTP_WRONG_ACTION)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM rate_limit_events \
         WHERE subject = ? AND action = ? AND created_at > ?",
    )
    .bind(format!("email:{canonical_email}"))
    .bind(OTP_WRONG_ACTION)
    .bind(now - OTP_WRONG_WINDOW_MS)
    .fetch_one(&mut *tx)
    .await?;
    if count < i64::from(OTP_WRONG_LIMIT) {
        tx.commit().await?;
        return Ok(None);
    }
    let row: Option<(i64, i64)> = sqlx::query_as(
        "SELECT duration_ms, last_locked_at_ms FROM otp_email_lockout WHERE email = ?",
    )
    .bind(canonical_email)
    .fetch_optional(&mut *tx)
    .await?;
    // A repeat lockout within a day of the previous one doubles; anything
    // older (or a first lockout) restarts at the base. The cap is 4 h.
    let duration_ms = match row {
        Some((previous_ms, last_locked_at_ms))
            if now - last_locked_at_ms < OTP_LOCKOUT_MEMORY_MS =>
        {
            (previous_ms.saturating_mul(2)).min(OTP_LOCKOUT_MAX_MS)
        }
        _ => OTP_LOCKOUT_BASE_MS,
    };
    let locked_until_ms = now + duration_ms;
    sqlx::query(
        "INSERT INTO otp_email_lockout \
           (email, locked_until_ms, duration_ms, lockouts, last_locked_at_ms) \
         VALUES (?, ?, ?, 1, ?) \
         ON CONFLICT(email) DO UPDATE SET \
           locked_until_ms = excluded.locked_until_ms, \
           duration_ms = excluded.duration_ms, \
           lockouts = lockouts + 1, \
           last_locked_at_ms = excluded.last_locked_at_ms",
    )
    .bind(canonical_email)
    .bind(locked_until_ms)
    .bind(duration_ms)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some(retry_after_s(locked_until_ms, now)))
}

/// A successful sign-in clears the abuse state for `canonical_email`: the
/// wrong-code events and the lockout row go away together, so proving
/// ownership of the address resets both the counter and any escalation.
pub async fn clear_otp_abuse(pool: &SqlitePool, canonical_email: &str) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM rate_limit_events WHERE subject = ? AND action = ?")
        .bind(format!("email:{canonical_email}"))
        .bind(OTP_WRONG_ACTION)
        .execute(pool)
        .await?;
    sqlx::query("DELETE FROM otp_email_lockout WHERE email = ?")
        .bind(canonical_email)
        .execute(pool)
        .await?;
    Ok(())
}

/// Drop lockout rows whose lockout ended over [`OTP_LOCKOUT_MEMORY_MS`] ago:
/// past any escalation memory, they can never fire again.
pub async fn prune_otp_lockouts(pool: &SqlitePool, now: i64) -> anyhow::Result<u64> {
    let result = sqlx::query("DELETE FROM otp_email_lockout WHERE locked_until_ms < ?")
        .bind(now - OTP_LOCKOUT_MEMORY_MS)
        .execute(pool)
        .await?;
    Ok(result.rows_affected())
}

/// Delete ledger rows older than `older_than_ms` (the daily prune).
pub async fn prune(pool: &SqlitePool, older_than_ms: i64) -> anyhow::Result<u64> {
    let result = sqlx::query("DELETE FROM rate_limit_events WHERE created_at < ?")
        .bind(older_than_ms)
        .execute(pool)
        .await?;
    Ok(result.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn pool() -> SqlitePool {
        crate::auth::test_support::test_pool().await
    }

    #[tokio::test]
    async fn limit_hits_after_n_attempts_with_retry_after() {
        let pool = pool().await;
        for _ in 0..5 {
            let limited =
                check_and_record(&pool, "email:a@x.y", "otp_send", 5, 3_600_000, 1_000_000)
                    .await
                    .unwrap();
            assert_eq!(limited, None);
        }
        let limited = check_and_record(
            &pool,
            "email:a@x.y",
            "otp_send",
            5,
            3_600_000,
            1_000_000 + 1_000,
        )
        .await
        .unwrap();
        // Oldest event ages out one hour after the first send.
        assert_eq!(limited, Some(3599));
        // Other subjects are unaffected.
        let limited = check_and_record(
            &pool,
            "email:b@x.y",
            "otp_send",
            5,
            3_600_000,
            1_000_000 + 1_000,
        )
        .await
        .unwrap();
        assert_eq!(limited, None);
    }

    #[tokio::test]
    async fn window_sliding_readmits_after_expiry() {
        let pool = pool().await;
        let limited = check_and_record(&pool, "ip:1.2.3.4", "otp_send", 1, 60_000, 0)
            .await
            .unwrap();
        assert_eq!(limited, None);
        let limited = check_and_record(&pool, "ip:1.2.3.4", "otp_send", 1, 60_000, 30_000)
            .await
            .unwrap();
        assert_eq!(limited, Some(30));
        let limited = check_and_record(&pool, "ip:1.2.3.4", "otp_send", 1, 60_000, 61_000)
            .await
            .unwrap();
        assert_eq!(limited, None);
    }

    #[tokio::test]
    async fn prune_deletes_only_rows_older_than_the_cutoff() {
        let pool = pool().await;
        for created_at in [10, 99_999, 100_000] {
            sqlx::query(
                "INSERT INTO rate_limit_events (subject, action, created_at) VALUES ('ip:1', 'otp_send', ?)",
            )
            .bind(created_at)
            .execute(&pool)
            .await
            .unwrap();
        }
        let removed = prune(&pool, 100_000).await.unwrap();
        assert_eq!(removed, 2);
        let kept: Vec<i64> = sqlx::query_scalar("SELECT created_at FROM rate_limit_events")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(kept, vec![100_000]);
    }
}
