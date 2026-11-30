//! Accounts, sign-in (OAuth 2.1 + email OTP, plus password sign-in for
//! operator-listed review accounts) and API keys.
//!
//! This module owns the Better Auth-shaped `user`, `session`, `account`,
//! `verification`, `apikey` and `oauth*` tables plus Outer's `oauthRequest`,
//! `beta_allowlist` and `waitlist`. Secret columns hold ONLY sha256 hashes.
//! The MCP handler only calls the functions below; names and shapes are binding.

pub mod cimd;
pub mod disposable;
pub mod email;
pub mod invites;
pub mod limits;
pub mod oauth;
pub mod pages;
pub mod tokens;

use std::sync::Arc;
use std::time::Duration;

use axum::http::HeaderValue;
use sqlx::SqlitePool;

use crate::config::ReviewLogin;

pub use email::{EmailFrom, EmailSender};
pub use oauth::router;

pub use tokens::{ACCESS_PREFIX, API_KEY_PREFIX, REFRESH_PREFIX};

/// True for a platform-host path the auth router owns: `/oauth` and its
/// subpaths, plus the exact well-known discovery paths it defines. Every
/// other `/.well-known/*` path belongs to the site and falls through to it.
pub fn owns_path(path: &str) -> bool {
    path == "/oauth" || path.starts_with("/oauth/") || oauth::WELL_KNOWN_PATHS.contains(&path)
}

/// Milliseconds of wall clock. Tests set row timestamps directly instead of
/// sleeping, so every expiry test stays deterministic.
pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Built once in main.rs from config.rs; passed explicitly (no globals).
#[derive(Clone, Debug)]
pub struct AuthConfig {
    /// `https://outer.now` (dev: `http://outer.localhost:8080`).
    pub issuer: String,
    /// Issuer + `/mcp`.
    pub resource: String,
    /// `OUTER_ADMIN_EMAILS`, normalized.
    pub admin_emails: Vec<String>,
    /// `OUTER_REVIEW_LOGINS_FILE`: reviewer accounts that sign in with a
    /// password on the console and OAuth pages. Empty = password sign-in is
    /// off.
    pub review_logins: Vec<ReviewLogin>,
    /// Concurrent Argon2 verifications (8 permits). A permit is taken before
    /// any hash runs; with every permit busy the sign-in fails fast with
    /// `rate_limited` instead of queueing expensive work.
    pub password_permits: Arc<tokio::sync::Semaphore>,
    /// `OUTER_SIGNUP=open|closed` (default closed).
    pub signup_open: bool,
    /// `OUTER_TERMS_VERSION`.
    pub terms_version: String,
    /// `OUTER_OPENAI_APPS_CHALLENGE`: when set, `GET
    /// /.well-known/openai-apps-challenge` serves it verbatim (OpenAI app
    /// submission domain check). `None` leaves the path to the site/404.
    pub openai_apps_challenge: Option<String>,
    /// `OUTER_GOOGLE_CONNECTED_APPS_TOKENS`: when non-empty, `GET
    /// /.well-known/google-connected-apps` serves them as
    /// `{"verification_tokens":[...]}` JSON (Google Connected Apps domain
    /// verification). Empty leaves the path to the site/404.
    pub google_connected_apps_tokens: Vec<String>,
    /// `OUTER_OAUTH_ACCESS_TTL_S` (3600).
    pub access_ttl: Duration,
    /// `OUTER_OAUTH_REFRESH_TTL_D` (90 d).
    pub refresh_ttl: Duration,
    /// Cloudflare Email Service, or log-only on localhost without the pair.
    pub email: EmailSender,
    /// `OUTER_NOTIFY_FROM`: the address app notify emails send from.
    /// `None` means notify is unconfigured (`POST /v1/notify` 503s).
    pub notify_from: Option<String>,
    pub is_local: bool,
    /// CIMD fetches allow loopback/client images (tests only, never prod).
    pub allow_loopback_fetch: bool,
    /// Behind the Cloudflare Tunnel: rate limits key on `CF-Connecting-IP`,
    /// else on the TCP peer.
    pub behind_tunnel: bool,
}

/// Axum state for [`router`].
#[derive(Clone)]
pub struct AuthState {
    pub pool: SqlitePool,
    pub config: AuthConfig,
}

#[derive(Debug, Clone)]
pub struct Principal {
    pub account_id: String,
    pub email: String,
    pub is_admin: bool,
    pub credential: Credential,
}

#[derive(Debug, Clone)]
pub enum Credential {
    ApiKey { key_id: String },
    OAuth { grant_id: String },
}

/// Domain error a tool returns as `isError` (spec §8.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthError {
    pub code: &'static str,
    pub message: String,
    pub user_message: Option<String>,
    pub retry_after_s: Option<u64>,
}

impl AuthError {
    fn new(code: &'static str, message: String) -> Self {
        Self {
            code,
            message,
            user_message: None,
            retry_after_s: None,
        }
    }

    fn rate_limited(retry_after_s: u64) -> Self {
        Self {
            code: "rate_limited",
            message: format!("too many attempts, try again in {retry_after_s}s"),
            user_message: Some(format!("Too many attempts. Try again in {retry_after_s}s.")),
            retry_after_s: Some(retry_after_s),
        }
    }
}

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for AuthError {}

#[derive(Debug)]
pub struct NewApiKey {
    pub id: String,
    pub prefix: String,
    pub key: String,
}

#[derive(Debug)]
pub struct ApiKeyInfo {
    pub id: String,
    pub name: Option<String>,
    pub prefix: String,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
    pub client_name: Option<String>,
    pub client_version: Option<String>,
}

#[derive(Debug)]
pub struct ConnectionInfo {
    pub grant_id: String,
    pub client_id: String,
    pub client_name: Option<String>,
    pub client_host: Option<String>,
    pub scope: String,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
}
/// Lowercase and trim. A single trailing dot on the domain is the FQDN
/// root, not a different domain, so it is stripped: `u@x.com.` normalizes
/// to `u@x.com`, and `valid_email`, the disposable check,
/// `canonical_email_for_limits` and the stored identity all see the
/// stripped form (every caller normalizes first).
pub fn normalize_email(email: &str) -> String {
    let email = email.trim().to_ascii_lowercase();
    match email.rsplit_once('@') {
        Some((local, domain)) => {
            format!("{local}@{}", domain.strip_suffix('.').unwrap_or(domain))
        }
        None => email,
    }
}

pub(crate) fn valid_email(email: &str) -> bool {
    let parts = email.split('@').collect::<Vec<_>>();
    parts.len() == 2 && !parts[0].is_empty() && parts[1].contains('.') && !parts[1].is_empty()
}

pub fn is_admin(cfg: &AuthConfig, email: &str) -> bool {
    cfg.admin_emails.iter().any(|admin| admin == email)
}

/// A valid Argon2id PHC (default params, fixed salt, 32-byte hash) that no
/// password matches. Unlisted emails verify against it so response time never
/// reveals allowlist membership.
const DUMMY_REVIEW_PHC: &str =
    "$argon2id$v=19$m=19456,t=2,p=1$c29tZXNhbHQ$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

/// The review-login entry for `email` (normalized by the caller).
fn review_login<'a>(cfg: &'a AuthConfig, email: &str) -> Option<&'a ReviewLogin> {
    cfg.review_logins.iter().find(|login| login.email == email)
}

/// A review address tried the email-code path: no code is ever minted.
fn password_required() -> AuthError {
    AuthError {
        code: "password_required",
        message: "this account signs in with a password".to_string(),
        user_message: Some("This account signs in with a password.".to_string()),
        retry_after_s: None,
    }
}

/// One message for an unlisted email and for a wrong password: the form must
/// never confirm which emails are review accounts.
fn invalid_credentials() -> AuthError {
    AuthError {
        code: "invalid_credentials",
        message: "email and password don't match a review account".to_string(),
        user_message: Some("Wrong email or password.".to_string()),
        retry_after_s: None,
    }
}

#[derive(Debug, Clone)]
pub struct AccountRow {
    pub id: String,
    pub email: String,
    pub terms_version: Option<String>,
    pub banned: bool,
}

impl AccountRow {
    /// The account accepted the current terms version.
    pub fn terms_accepted(&self, cfg: &AuthConfig) -> bool {
        self.terms_version.as_deref() == Some(cfg.terms_version.as_str())
    }
}

async fn account_by_email(pool: &SqlitePool, email: &str) -> anyhow::Result<Option<AccountRow>> {
    let row: Option<(String, String, Option<String>, i64)> =
        sqlx::query_as("SELECT id, email, termsVersion, banned FROM user WHERE email = ?")
            .bind(email)
            .fetch_optional(pool)
            .await?;
    Ok(row.map(|(id, email, terms_version, banned)| AccountRow {
        id,
        email,
        terms_version,
        banned: banned != 0,
    }))
}

/// Better Auth email-OTP identifier for an address: the `verification`
/// table is shared, so the kind namespaces the row.
fn otp_identifier(email: &str) -> String {
    format!("email-verification:{email}")
}

/// Comparisons one emailed code allows before it burns.
const OTP_MAX_ATTEMPTS: i64 = 5;

/// Code verifications one client IP may attempt per hour, across every
/// address.
const OTP_VERIFY_IP_LIMIT: u32 = 30;

/// Closed-beta gate: open signup, admin emails and allowlisted emails pass;
/// anyone else needs a valid invite code (§6.5.1) or lands on the waitlist
/// (counted) with the exact closed-beta user message. Idempotent: repeat
/// sends bump the waitlist count.
///
/// Returns the canonical invite code to carry with the pending verification
/// when the code is what admits the email; `None` admits without consuming
/// anything (existing/allowlisted/admin emails ignore the code, §6.5.1).
async fn check_beta(
    pool: &SqlitePool,
    cfg: &AuthConfig,
    email: &str,
    invite_code: Option<&str>,
    now: i64,
) -> Result<Option<String>, AuthError> {
    if cfg.signup_open || is_admin(cfg, email) {
        return Ok(None);
    }
    let allowed: Option<(String,)> =
        sqlx::query_as("SELECT email FROM beta_allowlist WHERE email = ?")
            .bind(email)
            .fetch_optional(pool)
            .await
            .map_err(|err| AuthError::new("db", format!("allowlist lookup failed: {err}")))?;
    if allowed.is_some() {
        return Ok(None);
    }
    if let Some(raw) = invite_code {
        if let Some(canonical) = invites::normalize_invite_code(raw) {
            let valid = invites::is_valid(pool, &canonical)
                .await
                .map_err(|err| AuthError::new("db", format!("invite lookup failed: {err}")))?;
            if valid {
                return Ok(Some(canonical));
            }
        }
    }
    sqlx::query(
        "INSERT INTO waitlist (email, first_seen, attempts) VALUES (?, ?, 1) \
         ON CONFLICT(email) DO UPDATE SET attempts = attempts + 1",
    )
    .bind(email)
    .bind(now)
    .execute(pool)
    .await
    .map_err(|err| AuthError::new("db", format!("waitlist record failed: {err}")))?;
    Err(AuthError {
        code: "closed_beta",
        message: format!("{email} is not on the beta allowlist"),
        user_message: Some(
            "Outer is in closed beta. Ask someone on Outer for an invite code, or you're on the waitlist."
                .to_string(),
        ),
        retry_after_s: None,
    })
}

/// Shared send path for the web sign-in and the OAuth email step: same codes,
/// same 10-minute expiry, same 5/h-per-email and 20/h-per-IP limits. The
/// optional invite code (§6.5.1) only matters for a new email during the
/// closed beta: existing accounts, allowlisted emails and admins ignore it.
pub async fn send_code(
    pool: &SqlitePool,
    cfg: &AuthConfig,
    email: &str,
    invite_code: Option<&str>,
    client_ip: Option<&str>,
) -> Result<u64, AuthError> {
    const EXPIRES_IN_S: u64 = 600;
    let now = now_ms();
    let email = normalize_email(email);
    if !valid_email(&email) {
        return Err(AuthError::new(
            "invalid_email",
            format!("{email:?} is not an email address"),
        ));
    }
    // Operator-listed review accounts never get a code: refusing here covers
    // the console, the OAuth email step and the MCP send path in one place.
    // No account, beta or limit work happens for them.
    if review_login(cfg, &email).is_some() {
        return Err(password_required());
    }
    let existing = account_by_email(pool, &email)
        .await
        .map_err(|err| AuthError::new("db", format!("account lookup failed: {err}")))?;
    if let Some(account) = &existing {
        if account.banned {
            return Err(AuthError::new(
                "forbidden",
                "this account is banned".to_string(),
            ));
        }
    }
    // Returning users sign straight back in: the beta gate only admits new
    // emails (invite joiners are never allowlisted, §6.5.1). Disposable
    // domains are refused for new emails only (spec §14.3): existing
    // accounts keep signing in, and reviewer password logins never reach
    // here.
    let carried = match &existing {
        Some(_) => None,
        None => {
            disposable::check_new_email(&email)?;
            check_beta(pool, cfg, &email, invite_code, now).await?
        }
    };
    // The per-email OTP bucket keys on the canonical form (`a+1@x` and
    // `a+2@x` share one limit): the code row itself stays per exact
    // address, and account identity is untouched.
    let limit_email = disposable::canonical_email_for_limits(&email);
    match limits::check_and_record(
        pool,
        &format!("email:{limit_email}"),
        "otp_send",
        5,
        3_600_000,
        now,
    )
    .await
    {
        Ok(Some(retry_after_s)) => return Err(AuthError::rate_limited(retry_after_s)),
        Ok(None) => {}
        Err(err) => return Err(AuthError::new("db", format!("{err}"))),
    }
    if let Some(ip) = client_ip {
        match limits::check_and_record(pool, &format!("ip:{ip}"), "otp_send", 20, 3_600_000, now)
            .await
        {
            Ok(Some(retry_after_s)) => return Err(AuthError::rate_limited(retry_after_s)),
            Ok(None) => {}
            Err(err) => return Err(AuthError::new("db", format!("{err}"))),
        }
    }
    let code = tokens::new_otp_code();
    sqlx::query(
        "INSERT INTO verification (id, identifier, value, expiresAt, createdAt, updatedAt, inviteCode) \
         VALUES (?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT(identifier) DO UPDATE SET value = excluded.value, \
           expiresAt = excluded.expiresAt, attempts = 0, updatedAt = excluded.updatedAt, \
           inviteCode = excluded.inviteCode",
    )
    .bind(tokens::new_id())
    .bind(otp_identifier(&email))
    .bind(tokens::sha256_hex(&code))
    .bind(now + (EXPIRES_IN_S as i64) * 1000)
    .bind(now)
    .bind(now)
    .bind(carried)
    .execute(pool)
    .await
    .map_err(|err| AuthError::new("db", format!("code store failed: {err}")))?;
    let sent = cfg.email.send_code(&email, &code).await;
    if let Err(err) = &sent {
        // The operator must see a broken sender; the address stays out of
        // the log line (the error detail carries no secret either).
        tracing::warn!(error = %err, "sign-in code email failed");
    }
    match sent {
        Ok(()) => Ok(EXPIRES_IN_S),
        Err(email::EmailError::Retryable(detail)) => Err(AuthError {
            code: "email_retry",
            message: format!("email send failed, retry: {detail}"),
            user_message: Some("Outer couldn't send the code. Try again shortly.".to_string()),
            retry_after_s: Some(30),
        }),
        Err(email::EmailError::BudgetExhausted { month, sent, cap }) => Err(AuthError {
            // Sign-in codes flow until the hard cap; at the cap the caller
            // retries next month, not in 30 s. Distinct code so the console
            // (429 + budget text) and MCP (`rate_limited` + month-scale
            // `retry_after_s`) answer accordingly.
            code: "email_budget",
            message: format!("email budget exhausted for {month} ({sent}/{cap} sent)"),
            user_message: Some(
                "Outer couldn't send the code: this month's email budget is spent. Try again next month."
                    .to_string(),
            ),
            retry_after_s: Some(email::secs_until_next_month_utc()),
        }),
        Err(email::EmailError::Permanent(detail)) => Err(AuthError {
            code: "email_failed",
            message: format!("email send failed: {detail}"),
            user_message: Some("Outer couldn't send the code to that address.".to_string()),
            retry_after_s: None,
        }),
    }
}

/// Shared verify path. On success the code row is gone and the account
/// exists; `terms_ok` tells the caller whether the terms step still owes.
/// Account creation counts against 3/day per IP when the IP is known.
pub async fn verify_code_core(
    pool: &SqlitePool,
    cfg: &AuthConfig,
    email: &str,
    code: &str,
    client_ip: Option<&str>,
) -> Result<(String, bool), AuthError> {
    let db = |err: sqlx::Error| AuthError::new("db", format!("{err}"));
    let now = now_ms();
    let email = normalize_email(email);
    // Defense in depth: `send_code` never mints a code for a review address,
    // and a code planted another way still cannot verify one.
    if review_login(cfg, &email).is_some() {
        return Err(password_required());
    }
    // Every verify from one client counts, whatever the address: a client
    // spraying codes across many emails stops here before any comparison.
    if let Some(ip) = client_ip {
        match limits::check_and_record(
            pool,
            &format!("ip:{ip}"),
            "otp_verify",
            OTP_VERIFY_IP_LIMIT,
            3_600_000,
            now,
        )
        .await
        {
            Ok(Some(retry_after_s)) => return Err(AuthError::rate_limited(retry_after_s)),
            Ok(None) => {}
            Err(err) => return Err(AuthError::new("db", format!("{err}"))),
        }
    }
    let identifier = otp_identifier(&email);
    // Claim one attempt BEFORE comparing, in one statement: concurrent
    // guesses serialize on SQLite's write lock, so a code is compared at
    // most `OTP_MAX_ATTEMPTS` times however many requests race. Reading the
    // count and writing it back separately let every guess of a parallel
    // burst compare (audit O-1, 2026-11-14: 2000 of 2000 compared). A guess
    // that lands after a re-send counts against the new code; that costs the
    // guesser, never more than five comparisons per code.
    let claimed: Option<(String, i64, Option<String>)> = sqlx::query_as(
        "UPDATE verification SET attempts = attempts + 1, updatedAt = ?2 \
         WHERE identifier = ?1 AND attempts < ?3 AND expiresAt >= ?2 \
         RETURNING value, attempts, inviteCode",
    )
    .bind(&identifier)
    .bind(now)
    .bind(OTP_MAX_ATTEMPTS)
    .fetch_optional(pool)
    .await
    .map_err(db)?;
    let Some((code_hash, attempts, carried_invite)) = claimed else {
        // Nothing claimable: no code, an expired one, or one out of attempts.
        // The delete re-checks "dead" in the same statement, so a code re-sent
        // since the claim (fresh expiry, attempts reset) is never removed.
        let dead: Option<(i64,)> = sqlx::query_as(
            "DELETE FROM verification \
             WHERE identifier = ?1 AND (expiresAt < ?2 OR attempts >= ?3) \
             RETURNING expiresAt",
        )
        .bind(&identifier)
        .bind(now)
        .bind(OTP_MAX_ATTEMPTS)
        .fetch_optional(pool)
        .await
        .map_err(db)?;
        let Some((expires_at,)) = dead else {
            return Err(AuthError::new(
                "invalid_code",
                "no pending code for this email".to_string(),
            ));
        };
        return Err(if now > expires_at {
            AuthError::new(
                "code_expired",
                "the code expired, ask for a new one".to_string(),
            )
        } else {
            AuthError::new(
                "too_many_attempts",
                "too many wrong codes, ask for a new one".to_string(),
            )
        });
    };
    if !tokens::ct_eq(&tokens::sha256_hex(code.trim()), &code_hash) {
        if attempts >= OTP_MAX_ATTEMPTS {
            // Burn this code only: a fresh code sent meanwhile has another
            // value and survives.
            sqlx::query("DELETE FROM verification WHERE identifier = ? AND value = ?")
                .bind(&identifier)
                .bind(&code_hash)
                .execute(pool)
                .await
                .map_err(db)?;
            return Err(AuthError::new(
                "too_many_attempts",
                "too many wrong codes, ask for a new one".to_string(),
            ));
        }
        return Err(AuthError::new(
            "invalid_code",
            "that code doesn't match".to_string(),
        ));
    }
    // Single use: of two concurrent correct guesses only the one whose
    // delete removes the row signs in.
    let consumed = sqlx::query("DELETE FROM verification WHERE identifier = ? AND value = ?")
        .bind(&identifier)
        .bind(&code_hash)
        .execute(pool)
        .await
        .map_err(db)?
        .rows_affected();
    if consumed != 1 {
        return Err(AuthError::new(
            "invalid_code",
            "that code was already used".to_string(),
        ));
    }
    let account = match account_by_email(pool, &email)
        .await
        .map_err(|err| AuthError::new("db", format!("{err}")))?
    {
        // Existing accounts ignore the code: it admitted nobody, so it
        // burns nothing (§6.5.1).
        Some(account) => account,
        None => {
            // Defense in depth: `send_code` refuses these before minting a
            // code, but a code minted before the domain was listed must not
            // create an account either.
            disposable::check_new_email(&email)?;
            if let Some(ip) = client_ip {
                if let Some(retry_after_s) = limits::check_and_record(
                    pool,
                    &format!("ip:{ip}"),
                    "account_create",
                    3,
                    86_400_000,
                    now,
                )
                .await
                .map_err(|err| AuthError::new("db", format!("{err}")))?
                {
                    return Err(AuthError::rate_limited(retry_after_s));
                }
            }
            // One transaction: insert the account, consume the carried
            // invite, mint the 3 grant codes (admins get none). The consume
            // is conditional, so a code spent between starting sign-in and
            // verify refuses here and creates nothing.
            let mut tx = pool.begin().await.map_err(db)?;
            let id = tokens::new_id();
            sqlx::query(
                "INSERT INTO user (id, email, emailVerified, lastActiveAt, createdAt, updatedAt) \
                 VALUES (?, ?, 1, ?, ?, ?)",
            )
            .bind(&id)
            .bind(&email)
            .bind(now)
            .bind(now)
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
            if let Some(code) = carried_invite.as_deref() {
                let won = invites::consume(&mut tx, code, &id, now)
                    .await
                    .map_err(|err| AuthError::new("db", format!("{err}")))?;
                if !won {
                    tx.rollback().await.map_err(db)?;
                    return Err(AuthError {
                        code: "invite_used",
                        message: format!("invite code {code} was just used"),
                        user_message: Some("That invite code was just used.".to_string()),
                        retry_after_s: None,
                    });
                }
            }
            // A collaborator invite for this address links here: the row's
            // userId names the new account (spec §7.4). Invites to addresses
            // that already had accounts linked in `collaborators::add`.
            sqlx::query(
                "UPDATE app_collaborator SET userId = ?1 WHERE email = ?2 AND userId IS NULL",
            )
            .bind(&id)
            .bind(&email)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
            // Only people who joined with an invite get codes to pass on
            // (owner, 2026-10-24): not admins, not allowlisted emails, and
            // not app collaborators, who are admitted through the allowlist.
            if carried_invite.is_some() && !is_admin(cfg, &email) {
                invites::mint_grants(&mut tx, &id, now)
                    .await
                    .map_err(|err| AuthError::new("db", format!("{err}")))?;
            }
            tx.commit().await.map_err(db)?;
            AccountRow {
                id,
                email: email.clone(),
                terms_version: None,
                banned: false,
            }
        }
    };
    if account.banned {
        return Err(AuthError::new(
            "forbidden",
            "this account is banned".to_string(),
        ));
    }
    sqlx::query("UPDATE user SET lastActiveAt = ?, updatedAt = ? WHERE id = ?")
        .bind(now)
        .bind(now)
        .bind(&account.id)
        .execute(pool)
        .await
        .map_err(db)?;
    let terms_ok = account.terms_accepted(cfg);
    Ok((account.id, terms_ok))
}

/// Password sign-in for an operator-listed review account
/// (`OUTER_REVIEW_LOGINS_FILE`). Returns `(account_id, terms_ok)` exactly like
/// `verify_code_core`; mints no OTP and no API key, and never logs the
/// password or hash.
///
/// The env list is the allowlist: closed beta, invites and the waitlist do
/// not apply. An unknown email spends the same Argon2 time as a known one and
/// gets the same generic refusal as a wrong password, so the form never
/// confirms which addresses are review accounts.
pub async fn reviewer_sign_in(
    pool: &SqlitePool,
    cfg: &AuthConfig,
    email: &str,
    password: &str,
    client_ip: Option<&str>,
) -> Result<(String, bool), AuthError> {
    let db = |err: sqlx::Error| AuthError::new("db", format!("{err}"));
    let now = now_ms();
    let email = normalize_email(email);
    // Limits before any hashing. Every attempt counts against the IP (twenty
    // per fifteen minutes), which bounds hashing and guessing. Only wrong
    // passwords count against the email, and per email *and* IP (five per
    // fifteen minutes): a reviewer who signs in from several clients never
    // trips it, and a stranger who knows a review address can lock out only
    // their own IP, not the reviewer.
    if let Some(ip) = client_ip {
        match limits::check_and_record(
            pool,
            &format!("ip:{ip}"),
            "password_login",
            20,
            900_000,
            now,
        )
        .await
        {
            Ok(Some(retry_after_s)) => return Err(AuthError::rate_limited(retry_after_s)),
            Ok(None) => {}
            Err(err) => return Err(AuthError::new("db", format!("{err}"))),
        }
    }
    let failures = format!("email:{email}|ip:{}", client_ip.unwrap_or("-"));
    match limits::check(pool, &failures, "password_failure", 5, 900_000, now).await {
        Ok(Some(retry_after_s)) => return Err(AuthError::rate_limited(retry_after_s)),
        Ok(None) => {}
        Err(err) => return Err(AuthError::new("db", format!("{err}"))),
    }
    // One Argon2 verify at a time per permit; with all eight busy the caller
    // gets a retry instead of queueing another expensive hash.
    let permit = match cfg.password_permits.try_acquire() {
        Ok(permit) => permit,
        Err(_) => return Err(AuthError::rate_limited(1)),
    };
    let matched = match review_login(cfg, &email) {
        Some(login) => crate::access::verify_secret(&login.password_hash, password).await,
        None => {
            let _ = crate::access::verify_secret(DUMMY_REVIEW_PHC, password).await;
            false
        }
    };
    drop(permit);
    if !matched {
        limits::record(pool, &failures, "password_failure", now)
            .await
            .map_err(|err| AuthError::new("db", format!("{err}")))?;
        return Err(invalid_credentials());
    }
    let account_id = crate::apps::ensure_account(pool, &email)
        .await
        .map_err(|err| AuthError::new("db", format!("{err}")))?;
    let account = account_by_email(pool, &email)
        .await
        .map_err(|err| AuthError::new("db", format!("{err}")))?
        .ok_or_else(|| {
            AuthError::new("db", "the account row vanished after creation".to_string())
        })?;
    if account.banned {
        return Err(AuthError::new(
            "forbidden",
            "this account is banned".to_string(),
        ));
    }
    sqlx::query("UPDATE user SET lastActiveAt = ?, updatedAt = ? WHERE id = ?")
        .bind(now)
        .bind(now)
        .bind(&account_id)
        .execute(pool)
        .await
        .map_err(db)?;
    let terms_ok = account.terms_accepted(cfg);
    Ok((account_id, terms_ok))
}

/// Accept the current terms for `account_id` (first sign-in, or a version
/// change re-asks at next sign-in).
pub async fn record_terms_acceptance(
    pool: &SqlitePool,
    cfg: &AuthConfig,
    account_id: &str,
) -> anyhow::Result<()> {
    let now = now_ms();
    sqlx::query(
        "UPDATE user SET termsVersion = ?, termsAcceptedAt = ?, updatedAt = ? WHERE id = ?",
    )
    .bind(&cfg.terms_version)
    .bind(now)
    .bind(now)
    .bind(account_id)
    .execute(pool)
    .await?;
    sqlx::query("UPDATE user SET lastActiveAt = ?, updatedAt = ? WHERE id = ?")
        .bind(now)
        .bind(now)
        .bind(account_id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn create_api_key(
    pool: &SqlitePool,
    account_id: &str,
    name: Option<&str>,
) -> Result<NewApiKey, AuthError> {
    let db = |err: sqlx::Error| AuthError::new("db", format!("{err}"));
    let now = now_ms();
    let name = name
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(|name| name.chars().take(100).collect::<String>());
    let (key, prefix, key_hash) = tokens::new_api_key();
    let id = tokens::new_id();
    sqlx::query(
        "INSERT INTO apikey (id, name, prefix, key, referenceId, createdAt, updatedAt) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(&name)
    .bind(&prefix)
    .bind(&key_hash)
    .bind(account_id)
    .bind(now)
    .bind(now)
    .execute(pool)
    .await
    .map_err(db)?;
    Ok(NewApiKey { id, prefix, key })
}

/// One API key row: id, name, prefix, createdAt, lastRequest, clientName/clientVersion.
type ApiKeyRow = (
    String,
    Option<String>,
    String,
    i64,
    Option<i64>,
    Option<String>,
    Option<String>,
);

pub async fn list_api_keys(pool: &SqlitePool, account_id: &str) -> anyhow::Result<Vec<ApiKeyInfo>> {
    let rows: Vec<ApiKeyRow> = sqlx::query_as(
        "SELECT id, name, prefix, createdAt, lastRequest, clientName, clientVersion \
             FROM apikey WHERE referenceId = ? AND enabled != 0 ORDER BY createdAt",
    )
    .bind(account_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(id, name, prefix, created_at, last_used_at, client_name, client_version)| {
                ApiKeyInfo {
                    id,
                    name,
                    prefix,
                    created_at,
                    last_used_at,
                    client_name,
                    client_version,
                }
            },
        )
        .collect())
}

pub async fn revoke_api_key(
    pool: &SqlitePool,
    account_id: &str,
    prefix: &str,
) -> Result<bool, AuthError> {
    // Exactly one live key per prefix, or nothing: a (vanishingly rare)
    // prefix collision must never revoke a key the caller didn't mean.
    let result = sqlx::query(
        "UPDATE apikey SET enabled = 0, updatedAt = ? \
         WHERE referenceId = ? AND prefix = ? AND enabled != 0 \
           AND (SELECT COUNT(*) FROM apikey \
                WHERE referenceId = ? AND prefix = ? AND enabled != 0) = 1",
    )
    .bind(now_ms())
    .bind(account_id)
    .bind(prefix)
    .bind(account_id)
    .bind(prefix)
    .execute(pool)
    .await
    .map_err(|err| AuthError::new("db", format!("{err}")))?;
    Ok(result.rows_affected() > 0)
}

/// One consent row with the client label: consent id, clientId, consent/client names, host, scopes, created, last used.
type ConnectionRow = (
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    i64,
    Option<i64>,
);

pub async fn list_connections(
    pool: &SqlitePool,
    account_id: &str,
) -> anyhow::Result<Vec<ConnectionInfo>> {
    let rows: Vec<ConnectionRow> =
        sqlx::query_as(
            "SELECT c.id, c.clientId, c.clientName, o.name, o.host, c.scopes, c.createdAt, c.lastUsedAt \
             FROM oauthConsent c LEFT JOIN oauthClient o ON o.clientId = c.clientId \
             WHERE c.userId = ? AND c.revokedAt IS NULL ORDER BY c.createdAt",
        )
        .bind(account_id)
        .fetch_all(pool)
        .await?;
    Ok(rows
        .into_iter()
        .map(
            |(
                grant_id,
                client_id,
                grant_name,
                client_name,
                client_host,
                scope,
                created_at,
                last_used_at,
            )| {
                ConnectionInfo {
                    grant_id,
                    client_id,
                    client_name: grant_name.or(client_name),
                    client_host,
                    scope,
                    created_at,
                    last_used_at,
                }
            },
        )
        .collect())
}

pub async fn revoke_connection(
    pool: &SqlitePool,
    account_id: &str,
    grant_id: &str,
) -> Result<bool, AuthError> {
    let db = |err: sqlx::Error| AuthError::new("db", format!("{err}"));
    let now = now_ms();
    let result = sqlx::query(
        "UPDATE oauthConsent SET revokedAt = ?, updatedAt = ? WHERE id = ? AND userId = ? AND revokedAt IS NULL",
    )
    .bind(now)
    .bind(now)
    .bind(grant_id)
    .bind(account_id)
    .execute(pool)
    .await
    .map_err(db)?;
    if result.rows_affected() == 0 {
        return Ok(false);
    }
    sqlx::query("DELETE FROM oauthAccessToken WHERE referenceId = ?")
        .bind(grant_id)
        .execute(pool)
        .await
        .map_err(db)?;
    sqlx::query("DELETE FROM oauthRefreshToken WHERE referenceId = ?")
        .bind(grant_id)
        .execute(pool)
        .await
        .map_err(db)?;
    Ok(true)
}

/// Record initialize.clientInfo per grant or key (§8.1).
pub async fn record_client_info(
    pool: &SqlitePool,
    credential: &Credential,
    name: &str,
    version: &str,
) -> anyhow::Result<()> {
    let name = name.trim().chars().take(200).collect::<String>();
    let version = version.trim().chars().take(100).collect::<String>();
    match credential {
        Credential::ApiKey { key_id } => {
            sqlx::query(
                "UPDATE apikey SET clientName = ?, clientVersion = ?, updatedAt = ? WHERE id = ?",
            )
            .bind(&name)
            .bind(&version)
            .bind(now_ms())
            .bind(key_id)
            .execute(pool)
            .await?;
        }
        Credential::OAuth { grant_id } => {
            sqlx::query("UPDATE oauthConsent SET clientName = ?, clientVersion = ?, updatedAt = ? WHERE id = ?")
                .bind(&name)
                .bind(&version)
                .bind(now_ms())
                .bind(grant_id)
                .execute(pool)
                .await?;
        }
    }
    Ok(())
}

/// `Authorization: Bearer <token>` → who it is. Accepts `outer_at_…`
/// (OAuth access token: unexpired, grant not revoked) and `outer_…` API
/// keys (not revoked). Unknown/expired/revoked → `Ok(None)`. Updates
/// last_used_at at most once a minute. Never logs the token.
pub async fn resolve_bearer(
    pool: &SqlitePool,
    cfg: &AuthConfig,
    token: &str,
) -> anyhow::Result<Option<Principal>> {
    let token = token.trim();
    let token = token
        .strip_prefix("Bearer ")
        .or_else(|| token.strip_prefix("bearer "))
        .unwrap_or(token);
    if token.is_empty() {
        return Ok(None);
    }
    let now = now_ms();
    if let Some(body) = token.strip_prefix(ACCESS_PREFIX) {
        if body.is_empty() {
            return Ok(None);
        }
        let hash = tokens::sha256_hex(token);
        let row: Option<(String, String, String, i64, Option<i64>)> = sqlx::query_as(
            "SELECT c.id, c.userId, u.email, c.createdAt, c.lastUsedAt \
             FROM oauthAccessToken t JOIN oauthConsent c ON c.id = t.referenceId \
             JOIN user u ON u.id = c.userId \
             WHERE t.token = ? AND t.expiresAt > ? \
               AND (t.revoked IS NULL OR t.revoked = 0) \
               AND c.revokedAt IS NULL AND u.banned = 0",
        )
        .bind(&hash)
        .bind(now)
        .fetch_optional(pool)
        .await?;
        let Some((grant_id, account_id, email, _, last_used_at)) = row else {
            return Ok(None);
        };
        touch_grant(pool, &grant_id, last_used_at, now).await?;
        return Ok(Some(Principal {
            account_id: account_id.clone(),
            email: email.clone(),
            is_admin: is_admin(cfg, &email),
            credential: Credential::OAuth { grant_id },
        }));
    }
    if token.starts_with(REFRESH_PREFIX) {
        return Ok(None);
    }
    let Some(body) = token.strip_prefix(API_KEY_PREFIX) else {
        return Ok(None);
    };
    if body.is_empty() {
        return Ok(None);
    }
    let hash = tokens::sha256_hex(token);
    let row: Option<(String, String, String, Option<i64>)> = sqlx::query_as(
        "SELECT k.id, k.referenceId, u.email, k.lastRequest \
         FROM apikey k JOIN user u ON u.id = k.referenceId \
         WHERE k.key = ? AND k.enabled != 0 AND u.banned = 0 \
           AND (k.expiresAt IS NULL OR k.expiresAt > ?)",
    )
    .bind(&hash)
    .bind(now)
    .fetch_optional(pool)
    .await?;
    let Some((key_id, account_id, email, last_used_at)) = row else {
        return Ok(None);
    };
    if last_used_at.is_none_or(|last| now - last >= 60_000) {
        sqlx::query("UPDATE apikey SET lastRequest = ?, updatedAt = ? WHERE id = ?")
            .bind(now)
            .bind(now)
            .bind(&key_id)
            .execute(pool)
            .await?;
    }
    Ok(Some(Principal {
        account_id: account_id.clone(),
        email: email.clone(),
        is_admin: is_admin(cfg, &email),
        credential: Credential::ApiKey { key_id },
    }))
}

async fn touch_grant(
    pool: &SqlitePool,
    grant_id: &str,
    last_used_at: Option<i64>,
    now: i64,
) -> anyhow::Result<()> {
    if last_used_at.is_none_or(|last| now - last >= 60_000) {
        sqlx::query("UPDATE oauthConsent SET lastUsedAt = ?, updatedAt = ? WHERE id = ?")
            .bind(now)
            .bind(now)
            .bind(grant_id)
            .execute(pool)
            .await?;
    }
    Ok(())
}

/// The lazy-auth 401 header value (spec §6.1):
/// `Bearer error="invalid_token", error_description="Sign in to Outer to use
/// this tool",
/// resource_metadata="<issuer>/.well-known/oauth-protected-resource/mcp",
/// scope="apps"`.
pub fn www_authenticate(cfg: &AuthConfig) -> HeaderValue {
    HeaderValue::from_str(&format!(
        "Bearer error=\"invalid_token\", error_description=\"Sign in to Outer to use this tool\", \
         resource_metadata=\"{}/.well-known/oauth-protected-resource/mcp\", scope=\"apps\"",
        cfg.issuer
    ))
    .expect("issuer is set by config, not the request")
}

/// Web sessions (`__Host-outer_sid`, 30 days). Only the hash is stored.
pub const SESSION_COOKIE: &str = "__Host-outer_sid";
/// How recently an admin must have signed in to act on an app they don't own
/// (the step-up window, spec §15.3): every console sign-in mints a fresh
/// session row, so the session's `createdAt` is the last re-verification.
/// No migration: this reuses the existing `session.createdAt` column.
pub const ADMIN_STEP_UP_MS: i64 = 15 * 60 * 1000;
pub const SESSION_TTL_MS: i64 = 30 * 86_400_000;

pub async fn create_session(pool: &SqlitePool, account_id: &str) -> anyhow::Result<String> {
    let now = now_ms();
    let (id, hash) = tokens::new_session_id();
    sqlx::query(
        "INSERT INTO session (id, token, userId, expiresAt, createdAt, updatedAt) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(tokens::new_id())
    .bind(&hash)
    .bind(account_id)
    .bind(now + SESSION_TTL_MS)
    .bind(now)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(id)
}

pub async fn account_from_session(
    pool: &SqlitePool,
    session_id: &str,
) -> anyhow::Result<Option<AccountRow>> {
    let now = now_ms();
    let hash = tokens::sha256_hex(session_id.trim());
    let row: Option<(String, String, Option<String>, i64)> = sqlx::query_as(
        "SELECT u.id, u.email, u.termsVersion, u.banned FROM session s \
         JOIN user u ON u.id = s.userId \
         WHERE s.token = ? AND s.expiresAt > ? AND u.banned = 0",
    )
    .bind(&hash)
    .bind(now)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(id, email, terms_version, banned)| AccountRow {
        id,
        email,
        terms_version,
        banned: banned != 0,
    }))
}
/// When the presented session was created (`session.createdAt`), if it is
/// still live. The admin step-up check uses this as the last re-verification
/// time: a fresh sign-in means a fresh row.
pub async fn session_created_at(
    pool: &SqlitePool,
    session_id: &str,
) -> anyhow::Result<Option<i64>> {
    let now = now_ms();
    let hash = tokens::sha256_hex(session_id.trim());
    let row: Option<(i64,)> =
        sqlx::query_as("SELECT createdAt FROM session WHERE token = ? AND expiresAt > ?")
            .bind(&hash)
            .bind(now)
            .fetch_optional(pool)
            .await?;
    Ok(row.map(|(created_at,)| created_at))
}

pub fn set_session_cookie(session_id: &str) -> String {
    format!(
        "{SESSION_COOKIE}={session_id}; Path=/; Max-Age={}; HttpOnly; Secure; SameSite=Lax",
        SESSION_TTL_MS / 1000
    )
}

/// The session cookie value from a `Cookie` header, if present.
pub fn session_from_headers(headers: &axum::http::HeaderMap) -> Option<String> {
    let cookie = headers.get(axum::http::header::COOKIE)?.to_str().ok()?;
    cookie.split(';').find_map(|pair| {
        let (name, value) = pair.split_once('=')?;
        if name.trim() == SESSION_COOKIE {
            Some(value.trim().to_string())
        } else {
            None
        }
    })
}

/// The `session.token` hash for a presented session id (sign-out deletes
/// by hash; the raw id never reaches storage). The column holds ONLY the
/// sha256 hex digest, never the raw session id (a deliberate departure
/// from Better Auth, which stores the raw session token).
pub fn session_hash(session_id: &str) -> String {
    tokens::sha256_hex(session_id.trim())
}

/// Expire the session cookie in the browser (sign-out answers this alongside
/// the deleted row).
pub fn clear_session_cookie() -> String {
    format!("{SESSION_COOKIE}=; Path=/; Max-Age=0; HttpOnly; Secure; SameSite=Lax")
}

pub async fn prune_expired(pool: &SqlitePool, now: i64) -> anyhow::Result<(u64, u64)> {
    let codes = sqlx::query("DELETE FROM verification WHERE expiresAt < ?")
        .bind(now)
        .execute(pool)
        .await?
        .rows_affected();
    let sessions = sqlx::query("DELETE FROM session WHERE expiresAt < ?")
        .bind(now)
        .execute(pool)
        .await?
        .rows_affected();
    Ok((codes, sessions))
}

#[cfg(test)]
mod tests;

#[cfg(test)]
pub mod test_support {
    use super::*;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    pub type Codes = Arc<Mutex<HashMap<String, String>>>;
    /// A review account every test config carries: password sign-in, no OTP.
    pub const REVIEW_EMAIL: &str = "review@example.com";
    /// The password hashed in [`REVIEW_PHC`].
    pub const REVIEW_PASSWORD: &str = "review-password-1";
    /// Argon2id PHC of [`REVIEW_PASSWORD`] (fixed salt): a constant so
    /// building a test config costs no hashing.
    pub const REVIEW_PHC: &str =
        "$argon2id$v=19$m=19456,t=2,p=1$BwcHBwcHBwcHBwcHBwcHBw$HL6eRSwxts6l2Ijs6QF7ncIJFQ1TDBnZMlPYWH1sXUo";

    /// Deterministic test config: codes are captured, loopback CIMD allowed,
    /// real network never touched.
    pub fn test_config() -> (AuthConfig, Arc<Mutex<HashMap<String, String>>>) {
        let codes = Arc::new(Mutex::new(HashMap::new()));
        let config = AuthConfig {
            issuer: "http://outer.localhost:8080".to_string(),
            resource: "http://outer.localhost:8080/mcp".to_string(),
            admin_emails: vec!["owner@example.com".to_string()],
            review_logins: vec![crate::config::ReviewLogin {
                email: REVIEW_EMAIL.to_string(),
                password_hash: REVIEW_PHC.to_string(),
            }],
            password_permits: Arc::new(tokio::sync::Semaphore::new(8)),
            signup_open: true,
            terms_version: "2026-10-23".to_string(),
            openai_apps_challenge: None,
            google_connected_apps_tokens: Vec::new(),
            access_ttl: Duration::from_secs(3600),
            refresh_ttl: Duration::from_secs(90 * 86400),
            email: EmailSender::Capture {
                codes: codes.clone(),
            },
            notify_from: Some("notify@notify.outer.localhost".to_string()),
            is_local: true,
            allow_loopback_fetch: true,
            behind_tunnel: false,
        };
        (config, codes)
    }

    pub fn test_state(pool: SqlitePool) -> AuthState {
        let (config, _) = test_config();
        AuthState { pool, config }
    }

    pub async fn test_pool() -> SqlitePool {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("auth.sqlite"))
            .await
            .unwrap();
        // `TempDir` would delete the database while the pool is open; leak it
        // so oneshot tests keep a live database for their whole run.
        std::mem::forget(dir);
        pool
    }

    pub fn captured(codes: &Arc<Mutex<HashMap<String, String>>>, email: &str) -> String {
        codes
            .lock()
            .unwrap()
            .get(email)
            .cloned()
            .unwrap_or_else(|| panic!("no code sent to {email}"))
    }

    /// Verify a captured code and accept the current terms when the account
    /// still owes them. Returns the account id.
    pub async fn verify_and_accept_terms(
        pool: &SqlitePool,
        cfg: &AuthConfig,
        email: &str,
        code: &str,
    ) -> Result<String, AuthError> {
        let (account_id, terms_ok) = verify_code_core(pool, cfg, email, code, None).await?;
        if !terms_ok {
            record_terms_acceptance(pool, cfg, &account_id)
                .await
                .map_err(|err| AuthError::new("db", format!("{err}")))?;
        }
        Ok(account_id)
    }

    /// The full non-OAuth sign-in the `/keys` page drives: send a code,
    /// capture it, verify it, accept the terms when this account still owes
    /// them, then mint an API key.
    pub async fn sign_in_and_accept_terms(
        pool: &SqlitePool,
        cfg: &AuthConfig,
        codes: &Arc<Mutex<HashMap<String, String>>>,
        email: &str,
    ) -> (String, NewApiKey) {
        let email = normalize_email(email);
        send_code(pool, cfg, &email, None, None).await.unwrap();
        let code = captured(codes, &email);
        let (account_id, terms_ok) = verify_code_core(pool, cfg, &email, &code, None)
            .await
            .unwrap();
        if !terms_ok {
            record_terms_acceptance(pool, cfg, &account_id)
                .await
                .unwrap();
        }
        let key = create_api_key(pool, &account_id, None).await.unwrap();
        (account_id, key)
    }
}
