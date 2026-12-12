//! Apps: the `app` table, account lookup, and creation with uid/port allocation.
//! A deleted slug is claimable again immediately; rename redirects live in
//! `slug_redirect` and never block a claim.
//!
//! The proxy slice reads through [`get_by_slug`] and [`list`]; the deploy
//! slice records [`set_last_deploy`]; the fleet manager drives [`set_asleep`]
//! and [`touch_request`].

use anyhow::Context as _;
use sqlx::SqlitePool;

pub mod always_on;
pub(crate) mod data_intent;
pub mod delete;
pub mod domains;
pub mod lifecycle;
pub mod migration;
pub mod rename;
pub mod serving;
mod slug;
pub use slug::{
    brand_hit, brand_in_text, check_slug_profanity, validate_slug, ProfanityError, SlugError,
};

/// Bucket prefixes a slug owns. Shared by the claim check, the rename guard
/// and the maintenance drain: a slug is its fleet state, its repo WAL, and
/// its D1 backups (which live outside `fleets/` so app code can't touch them).

/// Bucket scope for every D1 backup object. Not under `fleets/{slug}/` on
/// purpose: app code must never reach its backups.
pub(crate) const BACKUP_ROOT: &str = "outer/backups";

/// The bucket prefix one slug's backups live under.
pub(crate) fn backup_prefix(slug: &str) -> String {
    format!("{BACKUP_ROOT}/{slug}/")
}

pub(crate) fn cleanup_prefixes(slug: &str) -> [String; 3] {
    [
        format!("fleets/{slug}/"),
        format!("git/{slug}/"),
        backup_prefix(slug),
    ]
}

/// The new slug is claimable: well-formed, not reserved, naming no live app,
/// and with no pending `prefix_cleanup` row (a leftover prefix still holds
/// someone's data, so no app may inherit it). Shared by [`create`] and
/// [`rename::rename_app`]: both refuse exactly the same slugs with exactly
/// the same errors. Claiming the slug drops its rename redirect, if any:
/// the new app answers under this hostname now, so the old 308 must go.
/// (A live app always wins in the proxy anyway — it checks the app row
/// first — but the delete keeps stale rows from accumulating.)
pub(crate) async fn check_slug_claimable(pool: &SqlitePool, slug: &str) -> Result<(), CreateError> {
    let mut conn = pool.acquire().await.map_err(internal)?;
    check_slug_claimable_conn(&mut conn, slug).await
}

/// [`check_slug_claimable`] on an open transaction, for the rename commit's
/// authoritative re-check (a racing create converges on `Taken` there).
pub(crate) async fn check_slug_claimable_conn(
    conn: &mut sqlx::SqliteConnection,
    slug: &str,
) -> Result<(), CreateError> {
    validate_slug(slug)?;
    let [fleets_prefix, git_prefix, backups_prefix] = cleanup_prefixes(slug);
    let blocked: Option<String> = sqlx::query_scalar(
        "SELECT prefix FROM prefix_cleanup WHERE prefix IN (?1, ?2, ?3) LIMIT 1",
    )
    .bind(&fleets_prefix)
    .bind(&git_prefix)
    .bind(&backups_prefix)
    .fetch_optional(&mut *conn)
    .await
    .map_err(internal)?;
    if blocked.is_some() {
        return Err(CreateError::Taken);
    }
    let taken: Option<String> = sqlx::query_scalar("SELECT id FROM app WHERE slug = ?1")
        .bind(slug)
        .fetch_optional(&mut *conn)
        .await
        .map_err(internal)?;
    if taken.is_some() {
        return Err(CreateError::Taken);
    }
    sqlx::query("DELETE FROM slug_redirect WHERE slug = ?1")
        .bind(slug)
        .execute(&mut *conn)
        .await
        .map_err(internal)?;
    Ok(())
}

/// The rename redirect for `slug`, if any: the slug a renamed-away app moved
/// to. Never blocks a claim — claiming the slug deletes the row — so the
/// proxy checks the live app row first and only then falls through to this.
pub async fn redirect_lookup(pool: &SqlitePool, slug: &str) -> anyhow::Result<Option<String>> {
    let target: Option<String> =
        sqlx::query_scalar("SELECT renamed_to FROM slug_redirect WHERE slug = ?1")
            .bind(slug)
            .fetch_optional(pool)
            .await?;
    Ok(target)
}

/// Fast pre-check for renames: well-formed and naming no live app. Pending
/// cleanup rows are ignored on purpose: they may be our own abandoned
/// attempt's (adopted by the pre-copy guard, whose copy wipes the target
/// first) or another in-flight rename's target (serialized on the new slug's
/// wake lock, which the rename holds). The flip transaction re-checks
/// authoritatively with [`check_slug_claimable_conn`], cleanup rows
/// included — so this early refusal can only be conservative, never wrong in
/// the other direction. Rename redirects never block: claiming the target
/// drops its row.
pub(crate) async fn check_slug_preclaim(pool: &SqlitePool, slug: &str) -> Result<(), CreateError> {
    validate_slug(slug)?;
    let taken: Option<String> = sqlx::query_scalar("SELECT id FROM app WHERE slug = ?1")
        .bind(slug)
        .fetch_optional(pool)
        .await
        .map_err(internal)?;
    if taken.is_some() {
        return Err(CreateError::Taken);
    }
    Ok(())
}

/// One process-wide lock serializing [`create`]: the check-then-insert over
/// slug, uids and ports must not interleave with itself.
static CREATE_LOCK: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

/// Who may open the app. Unlisted hides it from search engines; the pages
/// themselves stay reachable to anyone with the link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Visibility {
    Unlisted,
    Public,
}

impl Visibility {
    /// The `app.visibility` column value.
    pub fn as_str(self) -> &'static str {
        match self {
            Visibility::Unlisted => "unlisted",
            Visibility::Public => "public",
        }
    }

    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        match raw {
            "public" => Ok(Visibility::Public),
            "unlisted" => Ok(Visibility::Unlisted),
            other => anyhow::bail!("unknown visibility {other:?}"),
        }
    }
}

/// What the after-live moderation crawls decided about the app (spec §15.2).
/// The proxy serves the held/suspended/paused pages while the state is not
/// `Ok`; the wake sweep skips non-`Ok` apps, and `admin_restore_app` (or an
/// `allow` review) flips the row back to `Ok`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModerationState {
    Ok,
    Held,
    Suspended,
}

impl ModerationState {
    /// The `app.moderation_state` column value.
    pub fn as_str(self) -> &'static str {
        match self {
            ModerationState::Ok => "ok",
            ModerationState::Held => "held",
            ModerationState::Suspended => "suspended",
        }
    }

    /// Parse the `app.moderation_state` column value.
    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        match raw {
            "ok" => Ok(ModerationState::Ok),
            "held" => Ok(ModerationState::Held),
            "suspended" => Ok(ModerationState::Suspended),
            other => anyhow::bail!("unknown moderation_state {other:?}"),
        }
    }
}

/// One row of the `app` table.
#[derive(Debug, Clone)]
pub struct App {
    pub id: String,
    pub slug: String,
    pub owner_id: String,
    pub name: Option<String>,
    /// Native execution identity (stack spec §4): the Unix uid its fleet runs
    /// as plus the public and internal loopback ports it binds. A hosted
    /// (`platform = 'noite'`) row created since migration 0023 takes no
    /// identity and stores `None`; a row created before it, or a native
    /// source an in-flight move adopted, keeps the identity it was created
    /// with. Native code paths must read them through
    /// [`App::native_identity`].
    pub uid: Option<u32>,
    pub port: Option<u16>,
    pub internal_port: Option<u16>,
    pub visibility: Visibility,
    /// After-live moderation state (spec §15.2): `Ok` serves, `Held` serves
    /// the 503 being-reviewed page, `Suspended` serves the 451 page and the
    /// fleet stays stopped. Flipped by the crawl engine, cleared by an
    /// admin restore/allow.
    pub moderation_state: ModerationState,
    /// Whether the app is meant to run (spec §3): a downgrade past the Free
    /// app cap or an account ban stops it, and the proxy serves the stopped
    /// page while no sweep wakes its fleet. Cleared back to `running` by a
    /// re-upgrade only for the downgrade's own stops.
    pub desired_state: serving::DesiredState,
    /// Quota pause message (spec §4.2 `/.outer/*` pages): when set the proxy
    /// serves the paused page instead of the app.
    pub paused_reason: Option<String>,
    pub asleep_since: Option<i64>,
    pub last_request_at: Option<i64>,
    pub last_deploy_sha: Option<String>,
    /// Owner activity (any authenticated request) and collaborator tool
    /// calls on the app (spec §7.8). Visitor traffic never touches this;
    /// the sleep sweep reads `last_request_at` instead.
    pub last_activity_at: i64,
    /// When the inactivity sweep stopped the app (spec §7.8): the host
    /// serves the `expired` page until activity during grace restores it
    /// or grace lapses and the row is purged.
    pub expired_at: Option<i64>,
    /// When a downgrade stopped the app (spec §3, unix seconds like the
    /// downgrade retention): the downgrade-retention pass owns it (purge at
    /// day 30), not the inactivity sweep.
    pub downgraded_stopped_at: Option<i64>,
    pub created_at: i64,
    /// Keep-warm flag (feature #6): the sweep skips the app while its owner
    /// is Pro (up to the host cap) and the warm-up restarts it when stopped.
    /// Stored for every plan; ignored on Free.
    pub always_on: bool,
    /// Visitor gate (Pro): `open` serves everyone, `pin`/`password` need the
    /// unlock cookie. Stored for every plan; ignored only when `open`.
    pub access_mode: crate::access::AccessMode,
    /// Argon2id hash of the PIN/password (`None` when open). Never leaves
    /// the server: tools and console show the mode, never this.
    pub access_hash: Option<String>,
    /// Bumps on every gate change, so a new secret signs old cookies out.
    pub access_version: i64,
    /// Adults-only flag (18+): the proxy serves the age interstitial until
    /// the visitor confirms, after the access gate. Stored for every plan.
    pub adults_only: bool,
    /// Notify emails to the owner: on by default. The owner toggles it in
    /// the console; off means the owner gets no notify mail for this app.
    pub notify_owner: bool,
    /// Notify token generation: every derived `OUTER_NOTIFY_TOKEN` binds
    /// this counter, so bumping it (collaborator removal, owner rotation)
    /// invalidates issued tokens until the next deploy mints fresh ones.
    pub notify_token_gen: i64,
    /// The active preview deploy (Pro feature #7), if any: the commit on
    /// the `preview` git ref, served at `<slug>--preview.<apps_domain>`
    /// from a fresh data namespace. All four are set or cleared together.
    pub preview_sha: Option<String>,
    pub preview_updated_at: Option<i64>,
    pub preview_port: Option<u16>,
    pub preview_internal_port: Option<u16>,
    /// Browser telemetry (F2): `true` serves `/_outer/c.js`, injects it into
    /// HTML pages and answers the `/_outer/b` beacon. `false` skips the
    /// injection and the beacon 204s without recording.
    pub browser_telemetry: bool,
    /// Where the app's platform effects run (stack spec §7 phase 3):
    /// `native` is today's local fleet/git/store; `noite` is the hosted
    /// Noite project named by `noite_project_id`. Migration 0010 defaults
    /// every existing row to `native`.
    pub platform: crate::platform::PlatformKind,
    /// The hosted Noite project id (`None` on native).
    pub noite_project_id: Option<String>,
}

impl App {
    /// The native execution identity: uid, public port and internal port.
    ///
    /// Every native code path (fleet, deploy, preview, proxy forward, crawl)
    /// runs only for `platform = 'native'` rows; hosted rows are routed to
    /// Noite before they get here. A hosted row that reaches one is a
    /// routing bug, so this refuses instead of guessing a uid or port.
    pub fn native_identity(&self) -> anyhow::Result<(u32, u16, u16)> {
        match (self.uid, self.port, self.internal_port) {
            (Some(uid), Some(port), Some(internal_port)) => Ok((uid, port, internal_port)),
            _ => anyhow::bail!(
                "app {:?} has no native uid/port (platform {:?}); a native execution path was reached for a hosted row",
                self.slug,
                self.platform
            ),
        }
    }
}

/// The free uid/port ranges one app takes its [`App::uid`], [`App::port`]
/// and [`App::internal_port`] from. Bounds are inclusive.
#[derive(Debug, Clone, Copy)]
pub struct Allocation {
    pub uid_range: (u32, u32),
    pub port_range: (u16, u16),
}

/// App slots per plan (spec §3, owner-set 2026-10-26: Free 2, Pro 20).
/// Enforced in [`create`]; the MCP layer's early check uses the same number.
/// The number lives in [`crate::limits`]; this stays as the thin redirect so
/// existing call sites keep reading `apps::app_limit_for_plan`.
pub fn app_limit_for_plan(plan: &str) -> u64 {
    crate::limits::app_limit(plan)
}

/// Why [`create`] refused the app. Each message tells the agent what to change.
#[derive(Debug, thiserror::Error)]
pub enum CreateError {
    /// The slug breaks the shape rule, is reserved, or imitates a brand.
    #[error(transparent)]
    InvalidSlug(#[from] SlugError),
    /// Jev flagged the slug (or app name), or was unreachable (fail closed).
    #[error(transparent)]
    Profanity(#[from] ProfanityError),
    /// The slug names a live app, or a pending cleanup row still guards its
    /// leftover local state (a crashed or in-flight delete or rename).
    #[error("slug is taken; choose another slug")]
    Taken,
    /// The platform itself is full: the uid range or the fleet-port range
    /// has no room left. Unlike [`CreateError::Quota`] (the owner's plan),
    /// this is the operator's quota, so it refuses retryably: capacity only
    /// frees when other apps are deleted. Carries `resource` (`"uids"` or
    /// `"ports"`) for the MCP `capacity` error.
    #[error("platform capacity is full: no free {resource} left; try again in a minute")]
    Capacity { resource: &'static str },
    /// The owner's plan allows no more apps (`limit` slots, `used` taken).
    #[error("plan allows {limit} app(s), {used} owned")]
    Quota { limit: u64, used: u64 },
    /// Anything else: the database or the pool failed.
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

fn internal(e: sqlx::Error) -> CreateError {
    CreateError::Internal(e.into())
}

fn is_unique_violation(e: &sqlx::Error) -> bool {
    e.as_database_error()
        .is_some_and(|d| d.message().contains("UNIQUE constraint failed"))
}

const APP_COLS: &str = "id, slug, owner_id, name, uid, port, internal_port, visibility, \
    moderation_state, desired_state, paused_reason, \
    asleep_since, last_request_at, last_deploy_sha, last_activity_at, expired_at, \
    downgraded_stopped_at, created_at, always_on, access_mode, access_hash, access_version, \
    adults_only, notify_owner, notify_token_gen, preview_sha, preview_updated_at, \
    preview_port, preview_internal_port, browser_telemetry, platform, noite_project_id";

#[derive(Debug, sqlx::FromRow)]
struct AppRow {
    id: String,
    slug: String,
    owner_id: String,
    name: Option<String>,
    uid: Option<i64>,
    port: Option<i64>,
    internal_port: Option<i64>,
    visibility: String,
    moderation_state: String,
    desired_state: String,
    paused_reason: Option<String>,
    asleep_since: Option<i64>,
    last_request_at: Option<i64>,
    last_deploy_sha: Option<String>,
    last_activity_at: i64,
    expired_at: Option<i64>,
    downgraded_stopped_at: Option<i64>,
    created_at: i64,
    always_on: i64,
    access_mode: String,
    access_hash: Option<String>,
    access_version: i64,
    adults_only: i64,
    notify_owner: i64,
    notify_token_gen: i64,
    preview_sha: Option<String>,
    preview_updated_at: Option<i64>,
    preview_port: Option<i64>,
    preview_internal_port: Option<i64>,
    browser_telemetry: i64,
    platform: String,
    noite_project_id: Option<String>,
}

impl AppRow {
    fn into_app(self) -> anyhow::Result<App> {
        let visibility = Visibility::parse(&self.visibility)?;
        let moderation_state = ModerationState::parse(&self.moderation_state)?;
        let desired_state = serving::DesiredState::parse(&self.desired_state)?;
        Ok(App {
            id: self.id,
            slug: self.slug,
            owner_id: self.owner_id,
            name: self.name,
            uid: self
                .uid
                .map(u32::try_from)
                .transpose()
                .context("uid out of range")?,
            port: self
                .port
                .map(u16::try_from)
                .transpose()
                .context("port out of range")?,
            internal_port: self
                .internal_port
                .map(u16::try_from)
                .transpose()
                .context("internal_port out of range")?,
            visibility,
            moderation_state,
            desired_state,
            paused_reason: self.paused_reason,
            asleep_since: self.asleep_since,
            last_request_at: self.last_request_at,
            last_deploy_sha: self.last_deploy_sha,
            last_activity_at: self.last_activity_at,
            expired_at: self.expired_at,
            downgraded_stopped_at: self.downgraded_stopped_at,
            access_mode: crate::access::AccessMode::parse(&self.access_mode)?,
            access_hash: self.access_hash,
            access_version: self.access_version,
            adults_only: self.adults_only != 0,
            notify_owner: self.notify_owner != 0,
            notify_token_gen: self.notify_token_gen,
            created_at: self.created_at,
            always_on: self.always_on != 0,
            preview_sha: self.preview_sha,
            preview_updated_at: self.preview_updated_at,
            preview_port: self
                .preview_port
                .map(u16::try_from)
                .transpose()
                .context("preview port out of range")?,
            preview_internal_port: self
                .preview_internal_port
                .map(u16::try_from)
                .transpose()
                .context("preview port out of range")?,
            browser_telemetry: self.browser_telemetry != 0,
            platform: crate::platform::PlatformKind::parse(&self.platform)?,
            noite_project_id: self.noite_project_id,
        })
    }
}

/// Unix milliseconds, the unit of every timestamp in the schema.
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Find-or-create an account for `email` (lowercased), refreshing
/// `last_active_at` either way. First-touch signup attribution is stamped
/// on the created row only: existing rows come back untouched, so a later
/// sign-in never rewrites where the account came from.
pub async fn ensure_account_with_attribution(
    pool: &SqlitePool,
    email: &str,
    attribution: Option<&crate::auth::attribution::SignupAttribution>,
) -> anyhow::Result<String> {
    let email = email.trim().to_lowercase();
    anyhow::ensure!(!email.is_empty(), "email is empty");
    let now = now_ms();
    if let Some(id) = sqlx::query_scalar::<_, String>("SELECT id FROM user WHERE email = ?1")
        .bind(&email)
        .fetch_optional(pool)
        .await?
    {
        sqlx::query("UPDATE user SET lastActiveAt = ?1, updatedAt = ?1 WHERE id = ?2")
            .bind(now)
            .bind(&id)
            .execute(pool)
            .await?;
        return Ok(id);
    }
    let id = uuid::Uuid::new_v4().to_string();
    let none: Option<String> = None;
    let (source, medium, campaign, referrer, lang, via) = match attribution {
        Some(attr) => (
            attr.source.clone(),
            attr.medium.clone(),
            attr.campaign.clone(),
            attr.referrer.clone(),
            attr.lang.clone(),
            attr.via.clone(),
        ),
        None => (
            none.clone(),
            none.clone(),
            none.clone(),
            none.clone(),
            none.clone(),
            none,
        ),
    };
    let insert = sqlx::query(
        "INSERT INTO user (id, email, emailVerified, signupSource, signupMedium, \
         signupCampaign, signupReferrer, signupLang, signupVia, \
         lastActiveAt, createdAt, updatedAt) \
         VALUES (?1, ?2, 1, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9, ?9)",
    )
    .bind(&id)
    .bind(&email)
    .bind(source)
    .bind(medium)
    .bind(campaign)
    .bind(referrer)
    .bind(lang)
    .bind(via)
    .bind(now)
    .execute(pool)
    .await;
    match insert {
        Ok(_) => Ok(id),
        Err(e) if is_unique_violation(&e) => {
            // A concurrent caller inserted the same email first.
            let id = sqlx::query_scalar::<_, String>("SELECT id FROM user WHERE email = ?1")
                .bind(&email)
                .fetch_one(pool)
                .await?;
            sqlx::query("UPDATE user SET lastActiveAt = ?1, updatedAt = ?1 WHERE id = ?2")
                .bind(now)
                .bind(&id)
                .execute(pool)
                .await?;
            Ok(id)
        }
        Err(e) => Err(e.into()),
    }
}

/// The account id for `email` (lowercased), creating the row when missing and
/// refreshing `last_active_at` either way. No signup attribution: use
/// [`ensure_account_with_attribution`] on sign-in paths that carry it.
pub async fn ensure_account(pool: &SqlitePool, email: &str) -> anyhow::Result<String> {
    ensure_account_with_attribution(pool, email, None).await
}

/// The lowest `n` integers in `[lo, hi]` absent from `used` (sorted). `None`
/// when the range cannot fit `n` more.
fn lowest_free(used: &[i64], lo: i64, hi: i64, n: usize) -> Option<Vec<i64>> {
    let mut out = Vec::with_capacity(n);
    let mut cand = lo;
    while cand <= hi && out.len() < n {
        if used.binary_search(&cand).is_err() {
            out.push(cand);
        }
        cand += 1;
    }
    (out.len() == n).then_some(out)
}

/// Create an app: validate the slug, refuse taken slugs, re-check the owner's
/// plan quota under the lock (a pre-check races), then allocate the lowest
/// free uid and the two lowest free ports no app row uses,
/// and insert with `last_activity_at` = now and `desired_state` 'running'.
///
/// One process-wide mutex serializes creates; the count and the insert also
/// run inside a `BEGIN IMMEDIATE` transaction, so two creates racing from
/// different processes serialize on the database write lock instead of both
/// passing the count: the loser re-reads after the winner commits and hits
/// the quota. A `UNIQUE` race against another process still maps to
/// [`CreateError::Taken`].
pub async fn create(
    pool: &SqlitePool,
    owner_id: &str,
    slug: &str,
    name: Option<&str>,
    alloc: &Allocation,
    app_limit: u64,
) -> Result<App, CreateError> {
    create_serialized(pool, owner_id, slug, name, Some(alloc), app_limit).await
}

/// Create a hosted (`platform = 'noite'`) app: the same slug, quota and
/// transaction rules as [`create`], but **no** native execution identity is
/// allocated (`uid`, `port` and `internal_port` stay NULL), so hosted apps
/// never consume the native uid range or ports. The caller provisions the
/// Noite project immediately after and runs
/// [`crate::apps::delete::cleanup_failed_create`] on any later failure.
pub async fn create_hosted(
    pool: &SqlitePool,
    owner_id: &str,
    slug: &str,
    name: Option<&str>,
    app_limit: u64,
) -> Result<App, CreateError> {
    create_serialized(pool, owner_id, slug, name, None, app_limit).await
}

/// [`create`] and [`create_hosted`] share this: `identity` is `Some` for a
/// native row (allocate a uid and two ports) and `None` for a hosted one.
async fn create_serialized(
    pool: &SqlitePool,
    owner_id: &str,
    slug: &str,
    name: Option<&str>,
    identity: Option<&Allocation>,
    app_limit: u64,
) -> Result<App, CreateError> {
    let _guard = CREATE_LOCK.lock().await;
    check_slug_claimable(pool, slug).await?;
    let now = now_ms();
    let mut conn = pool.acquire().await.map_err(internal)?;
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut *conn)
        .await
        .map_err(internal)?;
    let outcome = create_inner(&mut conn, owner_id, slug, name, identity, app_limit, now).await;
    match outcome {
        Ok(app) => {
            sqlx::query("COMMIT")
                .execute(&mut *conn)
                .await
                .map_err(internal)?;
            Ok(app)
        }
        Err(err) => {
            let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
            Err(err)
        }
    }
}

/// The quota recheck, the uid/port allocation (native only) and the row
/// insert, inside the caller's immediate-write transaction.
#[allow(clippy::too_many_arguments)]
async fn create_inner(
    conn: &mut sqlx::SqliteConnection,
    owner_id: &str,
    slug: &str,
    name: Option<&str>,
    identity: Option<&Allocation>,
    app_limit: u64,
    now: i64,
) -> Result<App, CreateError> {
    // The commit-time claim check, inside the same immediate-write transaction
    // as the insert: a rename's admission may have reserved the target after
    // the caller's fast precheck, and a plain precheck outside this write is
    // not enough for the check-then-insert race across processes.
    check_slug_claimable_conn(conn, slug).await?;
    // The plan quota re-checked under the lock AND the write transaction: an
    // earlier check races with concurrent creates, so the count here is the
    // one that counts — across processes, not just tasks.
    let owned: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM app WHERE owner_id = ?1")
        .bind(owner_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(internal)?
        .unwrap_or(0);
    let used = owned.max(0) as u64;
    if crate::limits::app_quota_refuses(used, app_limit) {
        return Err(CreateError::Quota {
            limit: app_limit,
            used,
        });
    }
    // A hosted row has no native execution identity: it takes no uid or
    // ports, so it can never hit the 1,024-uid native ceiling (G11).
    let (uid, port, internal_port, platform) = match identity {
        Some(alloc) => {
            // Hosted rows have NULL uid; only native rows hold a slot here.
            let mut uids: Vec<i64> =
                sqlx::query_scalar("SELECT uid FROM app WHERE uid IS NOT NULL")
                    .fetch_all(&mut *conn)
                    .await
                    .map_err(internal)?;
            uids.sort_unstable();
            let uid = lowest_free(&uids, alloc.uid_range.0 as i64, alloc.uid_range.1 as i64, 1)
                .ok_or(CreateError::Capacity { resource: "uids" })?[0];
            // Preview fleets take their ports from the same ranges, so their
            // ports count here too: a create must never hand a live app a
            // port a preview fleet is serving on (and vice versa in
            // `claim_preview_ports`).
            let mut ports: Vec<i64> = sqlx::query_scalar(
                "SELECT port FROM app WHERE port IS NOT NULL \
                 UNION SELECT internal_port FROM app WHERE internal_port IS NOT NULL \
                 UNION SELECT preview_port FROM app WHERE preview_port IS NOT NULL \
                 UNION SELECT preview_internal_port FROM app WHERE preview_internal_port IS NOT NULL",
            )
            .fetch_all(&mut *conn)
            .await
            .map_err(internal)?;
            ports.sort_unstable();
            let free = lowest_free(
                &ports,
                alloc.port_range.0 as i64,
                alloc.port_range.1 as i64,
                2,
            )
            .ok_or(CreateError::Capacity { resource: "ports" })?;
            (
                Some(uid),
                Some(free[0]),
                Some(free[1]),
                crate::platform::PlatformKind::Native,
            )
        }
        None => (None, None, None, crate::platform::PlatformKind::Noite),
    };
    let id = uuid::Uuid::new_v4().to_string();
    let insert = sqlx::query(
        "INSERT INTO app (id, slug, owner_id, name, uid, port, internal_port, \
         desired_state, visibility, last_activity_at, created_at, platform) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'running', 'unlisted', ?8, ?8, ?9)",
    )
    .bind(&id)
    .bind(slug)
    .bind(owner_id)
    .bind(name)
    .bind(uid)
    .bind(port)
    .bind(internal_port)
    .bind(now)
    .bind(platform.as_str())
    .execute(&mut *conn)
    .await;
    if let Err(e) = insert {
        if is_unique_violation(&e) {
            return Err(CreateError::Taken);
        }
        return Err(internal(e));
    }
    Ok(App {
        id,
        slug: slug.to_string(),
        owner_id: owner_id.to_string(),
        name: name.map(str::to_string),
        uid: uid.map(|v| v as u32),
        port: port.map(|v| v as u16),
        internal_port: internal_port.map(|v| v as u16),
        visibility: Visibility::Unlisted,
        moderation_state: ModerationState::Ok,
        desired_state: serving::DesiredState::Running,
        paused_reason: None,
        asleep_since: None,
        last_request_at: None,
        last_deploy_sha: None,
        last_activity_at: now,
        expired_at: None,
        downgraded_stopped_at: None,
        created_at: now,
        // New apps start open; the owner gates them with `set_access`.
        access_mode: crate::access::AccessMode::Open,
        access_hash: None,
        access_version: 0,
        adults_only: false,
        notify_owner: true,
        notify_token_gen: 0,
        // New rows start cold; the MCP `create_app` path flips Pro apps
        // on right after (the plan lives with the caller, not here).
        always_on: false,
        preview_sha: None,
        preview_updated_at: None,
        preview_port: None,
        preview_internal_port: None,
        // Telemetry defaults on; the owner opts out per app.
        browser_telemetry: true,
        platform,
        noite_project_id: None,
    })
}

/// The host preview cap filled between the commit path's pre-check and its
/// reservation: the caller rolls back its git work and refuses with
/// `rate_limited` instead of recording a preview past the cap.
#[derive(Debug, thiserror::Error)]
#[error("preview capacity is full ({used}/{max} active previews)")]
pub struct PreviewCapFull {
    /// Previews holding state when the reservation ran.
    pub used: u64,
    /// The host cap ([`crate::preview::DEFAULT_PREVIEW_MAX`]).
    pub max: usize,
}

/// Claim two free loopback ports for an app's preview fleet and record them
/// on the row: the same ranges and lowest-free rule as [`create`]. The host
/// cap check, the port scan and the row write run under one process lock, so
/// two concurrent first-time preview commits can neither take the same pair
/// (the second claim already sees the first's row write) nor overshoot the
/// host cap past its pre-check. The caller writes the sha alongside these
/// same ports when it records the preview state. Errors when the cap is
/// full ([`PreviewCapFull`]) or the ranges are exhausted ([`CreateError::Capacity`]).
pub async fn claim_preview_ports(
    pool: &SqlitePool,
    alloc: &Allocation,
    app_id: &str,
    max: usize,
) -> anyhow::Result<(u16, u16)> {
    let _guard = CREATE_LOCK.lock().await;
    let used = crate::preview::count_previews(pool).await?;
    if used >= max as u64 {
        anyhow::bail!(PreviewCapFull { used, max });
    }
    let mut ports: Vec<i64> = sqlx::query_scalar(
        "SELECT port FROM app WHERE port IS NOT NULL \
         UNION SELECT internal_port FROM app WHERE internal_port IS NOT NULL \
         UNION SELECT preview_port FROM app WHERE preview_port IS NOT NULL \
         UNION SELECT preview_internal_port FROM app WHERE preview_internal_port IS NOT NULL",
    )
    .fetch_all(pool)
    .await?;
    ports.sort_unstable();
    let free = lowest_free(
        &ports,
        alloc.port_range.0 as i64,
        alloc.port_range.1 as i64,
        2,
    )
    .ok_or(CreateError::Capacity { resource: "ports" })?;
    sqlx::query("UPDATE app SET preview_port = ?1, preview_internal_port = ?2 WHERE id = ?3")
        .bind(free[0] as i64)
        .bind(free[1] as i64)
        .bind(app_id)
        .execute(pool)
        .await?;
    Ok((free[0] as u16, free[1] as u16))
}

/// Delete the app row, freeing the slug for an immediate claim. Returns
/// whether a row was deleted: `false` means a concurrent delete won the row
/// (missing rows are otherwise untouched).
///
/// This is the row-only path (platform compensation, repair). It refuses the
/// same lifecycle holds as [`delete::delete_app`], in one immediate
/// transaction with the row delete, so a retained moved source or an open
/// incident cannot lose its row through this bypass. An admitted purge uses
/// [`delete_row_admitted`].
///
/// Crash-safety for prefixes comes from `prefix_cleanup` on rename and from
/// the caller's admitted lifecycle row on delete; one transaction here keeps
/// the row and redirect cleanup together.
pub async fn delete_row(pool: &SqlitePool, app_id: &str) -> anyhow::Result<bool> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let slug: Option<String> = sqlx::query_scalar("SELECT slug FROM app WHERE id = ?1")
        .bind(app_id)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(slug) = slug else {
        tx.rollback().await?;
        return Ok(false);
    };
    lifecycle::screen_conn(&mut tx, app_id, &slug, lifecycle::Kind::Purge, None).await?;
    let deleted = match sqlx::query("DELETE FROM app WHERE id = ?1")
        .bind(app_id)
        .execute(&mut *tx)
        .await
    {
        Ok(result) => result.rows_affected(),
        Err(err) => {
            if let sqlx::Error::Database(db) = &err {
                log_child_fk_failure(app_id, db.as_ref());
            }
            return Err(err.into());
        }
    };
    // Drop redirects touching the slug: one keyed by it (defensive — a live
    // slug never carries one, since claiming deletes it) and any pointing at
    // it (they would 308 to a dead host).
    sqlx::query("DELETE FROM slug_redirect WHERE slug = ?1 OR renamed_to = ?1")
        .bind(&slug)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(deleted > 0)
}

/// Finish an admitted purge: delete the row inside the caller's operation
/// transaction and drop its lifecycle identity only after the exact
/// app/slug/key matched.
pub(crate) async fn delete_row_admitted(
    pool: &SqlitePool,
    app_id: &str,
    operation_id: &str,
) -> anyhow::Result<bool> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let deleted = match lifecycle::delete_admitted_conn(&mut tx, app_id, operation_id).await {
        Ok(deleted) => deleted,
        Err(err) => {
            if let Some(sqlx::Error::Database(db)) = err.downcast_ref::<sqlx::Error>() {
                log_child_fk_failure(app_id, db.as_ref());
            }
            return Err(err);
        }
    };
    tx.commit().await?;
    Ok(deleted)
}

/// A RESTRICT child (today `app_domain_intent`) must fail the purge loudly:
/// log the app and the fix instead of returning an opaque FK error.
fn log_child_fk_failure(app_id: &str, db: &dyn sqlx::error::DatabaseError) {
    if db.is_foreign_key_violation() {
        tracing::error!(
            app = %app_id,
            "app deletion blocked by a live child row; resolve the armed custom-domain intent (or other RESTRICT child) before purging"
        );
    }
}

/// The app with `slug`, if any.
pub async fn get_by_slug(pool: &SqlitePool, slug: &str) -> anyhow::Result<Option<App>> {
    let row: Option<AppRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {APP_COLS} FROM app WHERE slug = ?1"
    )))
    .bind(slug)
    .fetch_optional(pool)
    .await?;
    row.map(AppRow::into_app).transpose()
}

/// The app whose hosted Noite project is `project_id`, if any. The edge
/// decision server resolves every hook request through this lookup: the
/// id comes from Noite's validated route, never from a client header.
pub async fn get_by_noite_project_id(
    pool: &SqlitePool,
    project_id: &str,
) -> anyhow::Result<Option<App>> {
    let row: Option<AppRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {APP_COLS} FROM app WHERE noite_project_id = ?1"
    )))
    .bind(project_id)
    .fetch_optional(pool)
    .await?;
    row.map(AppRow::into_app).transpose()
}

/// The app with `id`, if any.
pub async fn get_by_id(pool: &SqlitePool, app_id: &str) -> anyhow::Result<Option<App>> {
    let row: Option<AppRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {APP_COLS} FROM app WHERE id = ?1"
    )))
    .bind(app_id)
    .fetch_optional(pool)
    .await?;
    row.map(AppRow::into_app).transpose()
}

/// Every app, in slug order.
pub async fn list(pool: &SqlitePool) -> anyhow::Result<Vec<App>> {
    let rows: Vec<AppRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {APP_COLS} FROM app ORDER BY slug"
    )))
    .fetch_all(pool)
    .await?;
    rows.into_iter().map(AppRow::into_app).collect()
}

/// Mark the app asleep at `since_ms`, or wake it when `None` (clears the marker).
pub async fn set_asleep(
    pool: &SqlitePool,
    app_id: &str,
    since_ms: Option<i64>,
) -> anyhow::Result<()> {
    sqlx::query("UPDATE app SET asleep_since = ?1 WHERE id = ?2")
        .bind(since_ms)
        .bind(app_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Record a served request at `at_ms`. A request means the app is awake, so
/// this also clears `asleep_since`.
pub async fn touch_request(pool: &SqlitePool, app_id: &str, at_ms: i64) -> anyhow::Result<()> {
    sqlx::query("UPDATE app SET last_request_at = ?1, asleep_since = NULL WHERE id = ?2")
        .bind(at_ms)
        .bind(app_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Record the sha of the app's latest successful deploy.
pub async fn set_last_deploy(pool: &SqlitePool, app_id: &str, sha: &str) -> anyhow::Result<()> {
    sqlx::query("UPDATE app SET last_deploy_sha = ?1 WHERE id = ?2")
        .bind(sha)
        .bind(app_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Why [`set_visibility`] refused the change. `ProOnly` is decided here, in
/// the shared domain function, so the MCP tool and the console endpoint gate
/// identically: making an app `public` is a Pro feature, switching back to
/// `unlisted` is always allowed.
#[derive(Debug, thiserror::Error)]
pub enum VisibilityError {
    #[error("public apps are a Pro feature; upgrade to Pro to make the app public (unlisted is always free)")]
    ProOnly,
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

/// Change who may discover the app: `unlisted` (default, kept out of search
/// engines) or `public`. Owner-only; the MCP layer enforces the role.
/// `plan` is the owner's plan (`"pro"` unlocks `public`).
pub async fn set_visibility(
    pool: &SqlitePool,
    app_id: &str,
    visibility: Visibility,
    plan: &str,
) -> Result<(), VisibilityError> {
    if visibility == Visibility::Public && plan != "pro" {
        return Err(VisibilityError::ProOnly);
    }
    sqlx::query("UPDATE app SET visibility = ?1 WHERE id = ?2")
        .bind(visibility.as_str())
        .bind(app_id)
        .execute(pool)
        .await
        .map_err(|err| VisibilityError::Internal(err.into()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alloc() -> Allocation {
        Allocation {
            uid_range: (210000, 210003),
            port_range: (18000, 18003),
        }
    }

    async fn setup() -> (tempfile::TempDir, SqlitePool, String) {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("outer.sqlite"))
            .await
            .unwrap();
        let owner = ensure_account(&pool, "ana@example.com").await.unwrap();
        (dir, pool, owner)
    }

    #[tokio::test]
    async fn ensure_account_lowercases_and_refreshes_activity() {
        let (_dir, pool, first) = setup().await;
        let second = ensure_account(&pool, "  ANA@example.com ").await.unwrap();
        assert_eq!(first, second, "same email lowercases to the same account");
        let (email, last_active_at): (String, i64) =
            sqlx::query_as("SELECT email, lastActiveAt FROM user WHERE id = ?1")
                .bind(&first)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(email, "ana@example.com");
        assert!(last_active_at > 0, "last_active_at is set to now");
    }

    #[tokio::test]
    async fn create_round_trips_through_get_and_list() {
        let (_dir, pool, owner) = setup().await;
        let app = create(&pool, &owner, "grocery", Some("Groceries"), &alloc(), 10)
            .await
            .unwrap();
        assert_eq!(app.slug, "grocery");
        assert_eq!(app.owner_id, owner);
        assert_eq!(app.name.as_deref(), Some("Groceries"));
        assert_eq!(app.visibility, Visibility::Unlisted);
        assert_eq!(
            (app.uid, app.port, app.internal_port),
            (Some(210000), Some(18000), Some(18001))
        );
        let got = get_by_slug(&pool, "grocery").await.unwrap().unwrap();
        assert_eq!((got.id, got.created_at), (app.id, app.created_at));
        assert!(get_by_slug(&pool, "missing").await.unwrap().is_none());
        let apps = list(&pool).await.unwrap();
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].slug, "grocery");
    }

    #[tokio::test]
    async fn create_hosted_takes_no_uid_or_port_and_ignores_the_native_cap() {
        let (_dir, pool, owner) = setup().await;
        // One uid and two ports: a second native create cannot fit, so the
        // platform is at `Capacity { resource: "uids" }`. A hosted create
        // must neither allocate nor care.
        let tiny = Allocation {
            uid_range: (210000, 210000),
            port_range: (18000, 18001),
        };
        create(&pool, &owner, "native-one", None, &tiny, 10)
            .await
            .unwrap();
        assert!(matches!(
            create(&pool, &owner, "native-two", None, &tiny, 10).await,
            Err(CreateError::Capacity { resource: "uids" })
        ));
        let hosted = create_hosted(&pool, &owner, "hosted-one", None, 10)
            .await
            .unwrap();
        assert_eq!(hosted.platform, crate::platform::PlatformKind::Noite);
        assert_eq!(
            (hosted.uid, hosted.port, hosted.internal_port),
            (None, None, None),
            "a hosted row has no native execution identity"
        );
        // The stored row agrees: NULL, not a reserved slot.
        let row: (
            Option<i64>,
            Option<i64>,
            Option<i64>,
            String,
            Option<String>,
        ) = sqlx::query_as(
            "SELECT uid, port, internal_port, platform, noite_project_id FROM app WHERE id = ?1",
        )
        .bind(&hosted.id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            row,
            (None, None, None, "noite".to_string(), None),
            "hosted rows store NULL uid/ports and start unprovisioned"
        );
        // The native identity is refused on the hosted row, never guessed.
        assert!(hosted.native_identity().is_err());
        // Read back through the shared row converter, so a NULL uid decodes.
        let got = get_by_slug(&pool, "hosted-one").await.unwrap().unwrap();
        assert_eq!((got.uid, got.port, got.internal_port), (None, None, None));
        // Hosted rows do not consume native slots: the tiny range is still
        // exactly as full as before (one native row), so no native retry
        // succeeds, and a second hosted row still fits.
        create_hosted(&pool, &owner, "hosted-two", None, 10)
            .await
            .unwrap();
        assert!(matches!(
            create(&pool, &owner, "native-three", None, &tiny, 10).await,
            Err(CreateError::Capacity { resource: "uids" })
        ));
    }

    #[tokio::test]
    async fn create_refuses_bad_slugs_and_taken() {
        let (_dir, pool, owner) = setup().await;
        assert!(matches!(
            create(&pool, &owner, "Bad Slug!", None, &alloc(), 10).await,
            Err(CreateError::InvalidSlug(_))
        ));
        assert!(matches!(
            create(&pool, &owner, "api", None, &alloc(), 10).await,
            Err(CreateError::InvalidSlug(SlugError::Reserved(_)))
        ));
        assert!(matches!(
            create(&pool, &owner, "paypal-login", None, &alloc(), 10).await,
            Err(CreateError::InvalidSlug(SlugError::Brand { .. }))
        ));
        let message = create(&pool, &owner, "secure-bank-verify", None, &alloc(), 10)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            message.contains("bank") && message.contains("aren't allowed"),
            "brand refusal tells the agent the rule: {message}"
        );
        let app = create(&pool, &owner, "gone", None, &alloc(), 10)
            .await
            .unwrap();
        assert!(matches!(
            create(&pool, &owner, "gone", None, &alloc(), 10).await,
            Err(CreateError::Taken)
        ));
        assert!(delete_row(&pool, &app.id).await.unwrap());
        assert!(get_by_slug(&pool, "gone").await.unwrap().is_none());
        // No reservation: a different owner claims the freed slug at once.
        let bob = ensure_account(&pool, "bob@example.com").await.unwrap();
        create(&pool, &bob, "gone", None, &alloc(), 10)
            .await
            .unwrap();
        assert!(get_by_slug(&pool, "gone").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn deleted_slug_is_immediately_reclaimable_by_the_same_owner() {
        let (_dir, pool, owner) = setup().await;
        let app = create(&pool, &owner, "gone", None, &alloc(), 10)
            .await
            .unwrap();
        assert!(delete_row(&pool, &app.id).await.unwrap());
        assert!(
            !delete_row(&pool, &app.id).await.unwrap(),
            "a second delete of the same row wins nothing"
        );
        create(&pool, &owner, "gone", None, &alloc(), 10)
            .await
            .unwrap();
        assert!(get_by_slug(&pool, "gone").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn allocation_reuses_the_lowest_free_uid_and_ports() {
        let (_dir, pool, owner) = setup().await;
        let a = create(&pool, &owner, "aaa", None, &alloc(), 10)
            .await
            .unwrap();
        let b = create(&pool, &owner, "bbb", None, &alloc(), 10)
            .await
            .unwrap();
        assert_eq!(
            (b.uid, b.port, b.internal_port),
            (Some(210001), Some(18002), Some(18003))
        );
        delete_row(&pool, &a.id).await.unwrap();
        let c = create(&pool, &owner, "ccc", None, &alloc(), 10)
            .await
            .unwrap();
        assert_eq!(
            (c.uid, c.port, c.internal_port),
            (Some(210000), Some(18000), Some(18001)),
            "delete frees the lowest uid and both ports"
        );
    }

    #[tokio::test]
    async fn allocation_exhaustion_names_the_resource() {
        let (_dir, pool, owner) = setup().await;
        let tiny_uid = Allocation {
            uid_range: (500000, 500000),
            port_range: (18000, 18100),
        };
        create(&pool, &owner, "first", None, &tiny_uid, 10)
            .await
            .unwrap();
        assert!(matches!(
            create(&pool, &owner, "second", None, &tiny_uid, 10).await,
            Err(CreateError::Capacity { resource: "uids" })
        ));
        let tiny_ports = Allocation {
            uid_range: (500000, 500100),
            port_range: (19000, 19001),
        };
        create(&pool, &owner, "third", None, &tiny_ports, 10)
            .await
            .unwrap();
        assert!(
            matches!(
                create(&pool, &owner, "fourth", None, &tiny_ports, 10).await,
                Err(CreateError::Capacity { resource: "ports" })
            ),
            "one app takes both ports, so a two-port range fits exactly one"
        );
    }

    #[tokio::test]
    async fn concurrent_creates_of_one_slug_have_exactly_one_winner() {
        let (_dir, pool, owner) = setup().await;
        let mut tasks = Vec::new();
        for i in 0..8 {
            let (pool, owner, alloc) = (pool.clone(), owner.clone(), alloc());
            let name = format!("racer-{i}");
            tasks.push(tokio::spawn(async move {
                create(&pool, &owner, "race", Some(&name), &alloc, 10).await
            }));
        }
        let mut wins = 0;
        for task in tasks {
            if task.await.unwrap().is_ok() {
                wins += 1;
            }
        }
        assert_eq!(wins, 1, "exactly one concurrent create wins the slug");
    }

    #[tokio::test]
    async fn create_inner_refuses_a_prefix_reserved_after_the_precheck() {
        let (_dir, pool, owner) = setup().await;
        let mut conn = pool.acquire().await.unwrap();
        sqlx::query("BEGIN IMMEDIATE")
            .execute(&mut *conn)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO prefix_cleanup (prefix, reason, created_at) \
             VALUES ('fleets/pantry/', 'rename-target', 1)",
        )
        .execute(&mut *conn)
        .await
        .unwrap();
        let err = create_inner(&mut conn, &owner, "pantry", None, Some(&alloc()), 10, 1)
            .await
            .unwrap_err();
        assert!(matches!(err, CreateError::Taken), "{err}");
        sqlx::query("ROLLBACK").execute(&mut *conn).await.unwrap();
        assert!(get_by_slug(&pool, "pantry").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn create_enforces_the_plan_quota_under_its_lock() {
        let (_dir, pool, owner) = setup().await;
        create(&pool, &owner, "only", None, &alloc(), 1)
            .await
            .unwrap();
        assert!(
            matches!(
                create(&pool, &owner, "second", None, &alloc(), 1).await,
                Err(CreateError::Quota { limit: 1, used: 1 })
            ),
            "the second app is refused even though nothing else changed"
        );
    }
    #[tokio::test]
    async fn concurrent_creates_share_the_plan_quota() {
        let (_dir, pool, owner) = setup().await;
        // Eight creates race for three slots with distinct slugs (no UNIQUE
        // interference): the count and the insert are one atomic step, so
        // exactly three win — in-process via the lock, across processes via
        // the immediate-write transaction.
        let mut tasks = Vec::new();
        // The range fits all eight, so only the quota can refuse.
        let wide = Allocation {
            uid_range: (210000, 210020),
            port_range: (18000, 18020),
        };
        for i in 0..8 {
            let (pool, owner, alloc) = (pool.clone(), owner.clone(), wide);
            tasks.push(tokio::spawn(async move {
                create(&pool, &owner, &format!("quota-racer-{i}"), None, &alloc, 3).await
            }));
        }
        let mut wins = 0;
        let mut quotas = 0;
        for task in tasks {
            match task.await.unwrap() {
                Ok(_) => wins += 1,
                Err(CreateError::Quota { limit: 3, used: 3 }) => quotas += 1,
                Err(other) => panic!("unexpected create outcome: {other:?}"),
            }
        }
        assert_eq!(wins, 3, "exactly three racing creates take the three slots");
        assert_eq!(quotas, 5, "the rest hit the quota, none slip past it");
        let owned: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM app WHERE owner_id = ?1")
            .bind(&owner)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(owned, 3);
    }
    #[tokio::test]
    async fn touch_asleep_and_last_deploy_round_trip() {
        let (_dir, pool, owner) = setup().await;
        let app = create(&pool, &owner, "sleepy", None, &alloc(), 10)
            .await
            .unwrap();
        touch_request(&pool, &app.id, 123).await.unwrap();
        let got = get_by_slug(&pool, "sleepy").await.unwrap().unwrap();
        assert_eq!(got.last_request_at, Some(123));
        assert_eq!(got.asleep_since, None);
        set_asleep(&pool, &app.id, Some(456)).await.unwrap();
        let got = get_by_slug(&pool, "sleepy").await.unwrap().unwrap();
        assert_eq!(got.asleep_since, Some(456));
        touch_request(&pool, &app.id, 789).await.unwrap();
        let got = get_by_slug(&pool, "sleepy").await.unwrap().unwrap();
        assert_eq!((got.last_request_at, got.asleep_since), (Some(789), None));
        set_asleep(&pool, &app.id, None).await.unwrap();
        set_last_deploy(&pool, &app.id, "abc123").await.unwrap();
        let got = get_by_slug(&pool, "sleepy").await.unwrap().unwrap();
        assert_eq!(got.asleep_since, None);
        assert_eq!(got.last_deploy_sha.as_deref(), Some("abc123"));
    }

    #[tokio::test]
    async fn delete_row_drops_redirects_touching_the_slug() {
        let (_dir, pool, owner) = setup().await;
        let app = create(&pool, &owner, "gone", None, &alloc(), 10)
            .await
            .unwrap();
        // History around the slug: an earlier rename away from `old`, and
        // an earlier rename away from `gone` itself.
        for (slug, target) in [("old", "gone"), ("gone", "new")] {
            sqlx::query("INSERT INTO slug_redirect (slug, renamed_to) VALUES (?1, ?2)")
                .bind(slug)
                .bind(target)
                .execute(&pool)
                .await
                .unwrap();
        }
        assert!(delete_row(&pool, &app.id).await.unwrap());
        let left: Vec<String> = sqlx::query_scalar("SELECT slug FROM slug_redirect")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert!(
            left.is_empty(),
            "the delete drops redirects keyed by and pointing at the slug: {left:?}"
        );
    }

    #[tokio::test]
    async fn claiming_a_slug_drops_its_redirect() {
        let (_dir, pool, owner) = setup().await;
        sqlx::query("INSERT INTO slug_redirect (slug, renamed_to) VALUES ('stale', 'newer')")
            .execute(&pool)
            .await
            .unwrap();
        // A bare redirect never refuses the slug, and the claim consumes it.
        check_slug_claimable(&pool, "stale").await.unwrap();
        let dropped: Option<String> =
            sqlx::query_scalar("SELECT renamed_to FROM slug_redirect WHERE slug = 'stale'")
                .fetch_optional(&pool)
                .await
                .unwrap();
        assert_eq!(dropped, None);
        create(&pool, &owner, "stale", None, &alloc(), 10)
            .await
            .unwrap();
        assert!(get_by_slug(&pool, "stale").await.unwrap().is_some());
    }
    #[tokio::test]
    async fn preview_port_claims_reserve_under_one_lock() {
        let (_dir, pool, owner) = setup().await;
        let wide = Allocation {
            uid_range: (220000, 220010),
            port_range: (18100, 18109),
        };
        let a = create(&pool, &owner, "aaa", None, &wide, 10).await.unwrap();
        let b = create(&pool, &owner, "bbb", None, &wide, 10).await.unwrap();
        // The ports land on the row inside the claim lock: a second claim
        // already sees the first's pair and cannot take it again.
        let first = claim_preview_ports(&pool, &wide, &a.id, 10).await.unwrap();
        assert_eq!(first, (18104, 18105));
        let second = claim_preview_ports(&pool, &wide, &b.id, 10).await.unwrap();
        assert_ne!(
            first, second,
            "two first-time preview claims must not take the same ports"
        );
        assert_eq!(second, (18106, 18107));
        // And the host cap is enforced in the same critical section: with
        // one preview recorded, a cap of one refuses the second app.
        crate::preview::set_preview(&pool, &a.id, &"c".repeat(40), 1000, first.0, first.1)
            .await
            .unwrap();
        let err = claim_preview_ports(&pool, &wide, &b.id, 1)
            .await
            .unwrap_err();
        assert!(
            err.is::<PreviewCapFull>(),
            "a full host cap refuses with PreviewCapFull: {err:#}"
        );
    }
}
