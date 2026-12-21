//! Hosted lifecycle policy (stack spec §4.5, §4.6, §7 phase 3).
//!
//! One authoritative `Serving` precedence decides whether an app serves
//! ([`crate::apps::serving::decide`]); this module turns that decision into
//! the effective Noite project state and reconciles it durably. Every product
//! transition (plan downgrade, ownership transfer, ban, moderation,
//! inactivity expiry/restore, desired-state stop, custom-domain claim) marks
//! an `app_hosted_policy` generation in the same local transaction as its row
//! change. A single sweep owner then applies, in order:
//!
//! 1. `outer.owner` / `outer.app` labels (a transfer is never visible under
//!    the stale owner);
//! 2. the effective project state (`active | held | suspended | expired`);
//! 3. the plan-owned limits and indexing policy, plus the
//!    browser-telemetry switch (read first, written only on drift; an
//!    absent field on an older Noite leaves it untouched);
//! 4. every pending custom-domain removal, then the set of verified custom
//!    hosts recorded at the new generation;
//! 5. `ready_generation = generation` last, CASed on the generation it read.
//!
//! `generation != ready_generation` is the pending predicate. The edge
//! decision server calls [`authorize_host`] and denies while pending, so a
//! restricted app never becomes reachable through Noite's edge while a
//! reconcile is in flight or Noite is unavailable. A slow reconcile cannot
//! acknowledge a newer intent: the CAS fails and the newer generation is
//! retried immediately.
//!
//! Outside the Noite calls, every decision is read from Outer SQLite. A
//! custom host additionally needs the CURRENT owner to be Pro, so a downgrade
//! or transfer denies the claim immediately even before Noite drops it.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use anyhow::Context as _;
use sqlx::{SqliteConnection, SqlitePool};

use crate::apps::{self, App};
use crate::platform::{NoitePlatform, PlatformKind, ProjectRef};

use super::settings::{DomainClaim, NoiteSettings};

/// How often pending policy rows are reconciled.
pub const SWEEP_INTERVAL: Duration = Duration::from_secs(30);
/// A full scan (drift and first-run backfill) every this many ticks.
const FULL_EVERY_TICKS: u64 = 20;
/// Most rows one pass touches, so one noisy app cannot starve the rest.
const MAX_ROWS_PER_PASS: usize = 200;
/// Requeue bound inside one pass: a transition racing the apply is retried
/// immediately a few times, then left pending for the next tick.
const APPLY_ATTEMPTS: usize = 3;
/// Gap between apps in the full drift scan. The scan is sequential (no
/// fan-out to bound), but the boot scan still touches every hosted app back
/// to back, and that burst trips Noite's rate limit (429). The gap spreads
/// it: ~21 apps take ~10 s instead of landing at once.
pub(crate) const FULL_SCAN_PACING: Duration = Duration::from_millis(500);
/// Extra jitter on top of the pacing so two restarts close together do not
/// beat in lockstep against the same limiter window.
const FULL_SCAN_JITTER: Duration = Duration::from_millis(500);
/// Pause after a 429 that carried no `Retry-After` ask, before the next app.
const RATE_LIMIT_PAUSE: Duration = Duration::from_secs(2);
/// Upper bound on honoring a `Retry-After` ask: one rogue header cannot park
/// the sweep past two intervals.
const RATE_LIMIT_PAUSE_MAX: Duration = Duration::from_secs(60);

/// Which host surface the edge is authorizing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostedSurface {
    Live,
    Preview,
}

/// Why a hosted host request was not authorized. Callers log the reason and
/// return a generic unavailable page; the variants never reach a client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DenyReason {
    NotHosted,
    MissingPolicy,
    Pending,
    NotLive,
    Expired,
    WrongHost,
    Db,
}

impl DenyReason {
    pub fn as_str(self) -> &'static str {
        match self {
            DenyReason::NotHosted => "not_hosted",
            DenyReason::MissingPolicy => "missing_policy",
            DenyReason::Pending => "pending",
            DenyReason::NotLive => "not_live",
            DenyReason::Expired => "expired",
            DenyReason::WrongHost => "wrong_host",
            DenyReason::Db => "db",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostedVerdict {
    Authorized,
    Denied(DenyReason),
}

/// One sweep's outcome (logged; tests read it).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub requested: usize,
    pub applied: usize,
    pub failed: usize,
    pub requeued: usize,
}

/// Normalize a host the same way the edge payload does before comparing.
fn normalize_host(host: &str) -> String {
    host.trim().trim_end_matches('.').to_ascii_lowercase()
}

/// Noite's flat preview label prefix (`<slug-prefix>-p-<hash8>`).
pub fn slug_prefix(slug: &str) -> String {
    let mut out = String::with_capacity(48);
    for c in slug.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
        if out.len() >= 48 {
            break;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "preview".to_string()
    } else {
        out
    }
}

/// Whether `host` is one of the app's Noite flat preview hosts: one label
/// `<slug-prefix>-p-<8 lowercase hex>` under one of `bases`.
pub fn flat_preview_matches(slug: &str, host: &str, bases: &[String]) -> bool {
    let host = normalize_host(host);
    let prefix = format!("{}-p-", slug_prefix(slug));
    for base in bases {
        let Some(label) = host.strip_suffix(&format!(".{base}")) else {
            continue;
        };
        if label.contains('.') {
            continue;
        }
        let Some(hash) = label.strip_prefix(&prefix) else {
            continue;
        };
        if hash.len() == 8
            && hash
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return true;
        }
    }
    false
}

/// The legacy two-level preview host (`<label>.<slug>.<base>`, Noite's
/// pre-flat environment spelling). The middle label must be the app's exact
/// slug and there must be no further dot in the label.
pub fn legacy_preview_matches(slug: &str, host: &str, bases: &[String]) -> bool {
    let host = normalize_host(host);
    let slug = slug.to_ascii_lowercase();
    for base in bases {
        let Some(rest) = host.strip_suffix(&format!(".{}", base.to_ascii_lowercase())) else {
            continue;
        };
        let Some((label, got_slug)) = rest.split_once('.') else {
            continue;
        };
        if !label.is_empty() && !got_slug.is_empty() && !got_slug.contains('.') && got_slug == slug
        {
            return true;
        }
    }
    false
}

/// Any preview host Outer's edge may authorize for this app: the canonical
/// flat host or the legacy two-level spelling.
pub fn preview_host_matches(slug: &str, host: &str, bases: &[String]) -> bool {
    flat_preview_matches(slug, host, bases) || legacy_preview_matches(slug, host, bases)
}

fn tenant_host(slug: &str, host: &str, bases: &[String]) -> bool {
    let host = normalize_host(host);
    let slug = slug.to_ascii_lowercase();
    bases
        .iter()
        .any(|base| host == format!("{slug}.{}", base.to_ascii_lowercase()))
}

/// Authorize one Noite edge host request. Positive evidence only: a hosted
/// row, a fully applied generation, a live serving decision, and a host that
/// belongs to this app at that generation. A custom host additionally needs
/// the current owner to be Pro.
///
/// This function never calls Noite. An unreachable Noite changes nothing:
/// the edge sees the last applied generation (or pending) and fails closed.
pub async fn authorize_host(
    pool: &SqlitePool,
    app: &App,
    host: &str,
    surface: HostedSurface,
    bases: &[String],
) -> anyhow::Result<HostedVerdict> {
    authorize_host_look(pool, app, host, surface, bases, false).await
}

/// [`authorize_host`] for a request carrying a consumed Noite look token
/// (`look: true` in the signed payload). The host/generation proof is
/// identical — a look never bypasses it — but a held app may render for
/// this one request: the owner's own screenshot is how a held app gets
/// inspected before it is restored or taken down. Suspended, stopped,
/// paused and expired stay denied exactly as a native look token never
/// wakes their fleets. The held arm also guards the fields `decide`
/// precedence masks: a held app that is additionally stopped or paused
/// still reads `Held`, but renders for no look.
pub async fn authorize_host_look(
    pool: &SqlitePool,
    app: &App,
    host: &str,
    surface: HostedSurface,
    bases: &[String],
    look: bool,
) -> anyhow::Result<HostedVerdict> {
    let verdict = verify_host(pool, app, host, surface, bases).await?;
    if verdict == HostedVerdict::Authorized {
        match crate::apps::serving::decide(app) {
            crate::apps::serving::Serving::Live => {}
            crate::apps::serving::Serving::Held
                if look
                    && app.desired_state == crate::apps::serving::DesiredState::Running
                    && app.paused_reason.is_none() => {}
            _ => return Ok(HostedVerdict::Denied(DenyReason::NotLive)),
        }
    }
    Ok(verdict)
}

/// Authorize the product-owned abuse report on one known tenant or verified
/// custom host. The proof is the same as app traffic — hosted row, applied
/// generation, host ownership at that generation — but a known non-serving
/// state (held, suspended, stopped, paused, sleeping, pre-first-deploy) must
/// still reach the report handler: a report is the product's own page, not
/// app traffic and never a reason to wake or expose the tenant. Only
/// `expired` stays blocked, exactly as the relay answers before every other
/// gate.
pub async fn authorize_report_host(
    pool: &SqlitePool,
    app: &App,
    host: &str,
    surface: HostedSurface,
    bases: &[String],
) -> anyhow::Result<HostedVerdict> {
    let verdict = verify_host(pool, app, host, surface, bases).await?;
    if verdict == HostedVerdict::Authorized {
        // The app row the caller read may predate an expiry commit that
        // landed while the host proof ran: re-read the deadline after the
        // proof, and block if either snapshot says expired.
        let expired_now: Option<i64> =
            sqlx::query_scalar("SELECT expired_at FROM app WHERE id = ?1")
                .bind(&app.id)
                .fetch_optional(pool)
                .await
                .map_err(|err| anyhow::anyhow!("reading report expiry: {err:#}"))?
                .flatten();
        if expired_now.is_some()
            || crate::apps::serving::decide(app) == crate::apps::serving::Serving::Expired
        {
            return Ok(HostedVerdict::Denied(DenyReason::Expired));
        }
    }
    Ok(verdict)
}

/// Authorize one browser-telemetry beacon (`POST /_outer/b`). The
/// host/generation proof is the same as app traffic, but the serving rule
/// is the ordinary one, not the report's: Noite answers its state page for
/// every non-active project before the hook (sleeping is not a page — it
/// wakes on request below the beacon dispatch), so a beacon that reaches
/// this server for a held, suspended, stopped, paused or expired row is
/// denied defense-in-depth. A sleeping row still reads `Live` here
/// (`asleep_since` is not part of [`crate::apps::serving::decide`]) and is
/// allowed: the hook itself never wakes anything. A look token never
/// widens the beacon proof — look renders carry no telemetry tag, so no
/// beacon legitimately originates from one. The expiry re-read mirrors
/// [`authorize_report_host`]: the row the caller read may predate an
/// expiry commit that landed while the host proof ran.
pub async fn authorize_beacon_host(
    pool: &SqlitePool,
    app: &App,
    host: &str,
    surface: HostedSurface,
    bases: &[String],
) -> anyhow::Result<HostedVerdict> {
    let verdict = verify_host(pool, app, host, surface, bases).await?;
    if verdict == HostedVerdict::Authorized {
        let expired_now: Option<i64> =
            sqlx::query_scalar("SELECT expired_at FROM app WHERE id = ?1")
                .bind(&app.id)
                .fetch_optional(pool)
                .await
                .map_err(|err| anyhow::anyhow!("reading beacon expiry: {err:#}"))?
                .flatten();
        match crate::apps::serving::decide(app) {
            crate::apps::serving::Serving::Live if expired_now.is_none() => {}
            crate::apps::serving::Serving::Expired => {
                return Ok(HostedVerdict::Denied(DenyReason::Expired));
            }
            _ if expired_now.is_some() => {
                return Ok(HostedVerdict::Denied(DenyReason::Expired));
            }
            _ => return Ok(HostedVerdict::Denied(DenyReason::NotLive)),
        }
    }
    Ok(verdict)
}

/// The host/project proof both decisions share, with no opinion on the
/// serving state: the caller applies its own state rule.
async fn verify_host(
    pool: &SqlitePool,
    app: &App,
    host: &str,
    surface: HostedSurface,
    bases: &[String],
) -> anyhow::Result<HostedVerdict> {
    if app.platform != PlatformKind::Noite || app.noite_project_id.is_none() {
        return Ok(HostedVerdict::Denied(DenyReason::NotHosted));
    }
    let policy: Option<(i64, i64, Option<String>)> = sqlx::query_as(
        "SELECT generation, ready_generation, applied_index \
         FROM app_hosted_policy WHERE app_id = ?1",
    )
    .bind(&app.id)
    .fetch_optional(pool)
    .await
    .map_err(|err| anyhow::anyhow!("reading hosted policy: {err:#}"))?;
    let Some((generation, ready, applied_index)) = policy else {
        return Ok(HostedVerdict::Denied(DenyReason::MissingPolicy));
    };
    let desired_index = super::settings::index_policy(app.visibility);
    if generation != ready || applied_index.as_deref() != Some(desired_index) {
        return Ok(HostedVerdict::Denied(DenyReason::Pending));
    }
    match surface {
        HostedSurface::Preview => {
            if preview_host_matches(&app.slug, host, bases) {
                Ok(HostedVerdict::Authorized)
            } else {
                Ok(HostedVerdict::Denied(DenyReason::WrongHost))
            }
        }
        HostedSurface::Live => {
            if tenant_host(&app.slug, host, bases) {
                return Ok(HostedVerdict::Authorized);
            }
            let owned: Option<i64> = sqlx::query_scalar(
                "SELECT 1 FROM app_hosted_domain \
                 WHERE app_id = ?1 AND hostname = ?2 AND generation = ?3 LIMIT 1",
            )
            .bind(&app.id)
            .bind(normalize_host(host))
            .bind(ready)
            .fetch_optional(pool)
            .await
            .map_err(|err| anyhow::anyhow!("reading hosted custom host: {err:#}"))?;
            if owned.is_none() {
                return Ok(HostedVerdict::Denied(DenyReason::WrongHost));
            }
            // The current owner's plan is the authority: a downgrade or a
            // transfer to a Free account denies the claim immediately, even
            // while Noite's claim deletion is still pending.
            let plan: Option<String> = sqlx::query_scalar("SELECT plan FROM user WHERE id = ?1")
                .bind(&app.owner_id)
                .fetch_optional(pool)
                .await
                .map_err(|err| anyhow::anyhow!("reading hosted owner plan: {err:#}"))?;
            if plan.as_deref() == Some("pro") {
                Ok(HostedVerdict::Authorized)
            } else {
                Ok(HostedVerdict::Denied(DenyReason::WrongHost))
            }
        }
    }
}

/// Bump one app's policy generation and (optionally) record a custom-domain
/// demotion intent. Runs inside the caller's transaction, so the intent and
/// the local state change commit together. Native apps get no row.
pub async fn mark_app(
    conn: &mut SqliteConnection,
    app_id: &str,
    demote_domains: bool,
    now_ms: i64,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO app_hosted_policy \
           (app_id, generation, ready_generation, demote_domains, updated_at) \
         SELECT id, 1, 0, ?2, ?3 FROM app WHERE id = ?1 AND platform = 'noite' \
         ON CONFLICT(app_id) DO UPDATE SET \
           generation = app_hosted_policy.generation + 1, \
           demote_domains = MAX(app_hosted_policy.demote_domains, excluded.demote_domains), \
           updated_at = excluded.updated_at",
    )
    .bind(app_id)
    .bind(i64::from(demote_domains))
    .bind(now_ms)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Bump every hosted app `owner_id` owns. Used by plan, ban and transfer
/// transitions; native rows are untouched.
pub async fn mark_owner(
    conn: &mut SqliteConnection,
    owner_id: &str,
    demote_domains: bool,
    now_ms: i64,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO app_hosted_policy \
           (app_id, generation, ready_generation, demote_domains, updated_at) \
         SELECT id, 1, 0, ?2, ?3 FROM app WHERE owner_id = ?1 AND platform = 'noite' \
         ON CONFLICT(app_id) DO UPDATE SET \
           generation = app_hosted_policy.generation + 1, \
           demote_domains = MAX(app_hosted_policy.demote_domains, excluded.demote_domains), \
           updated_at = excluded.updated_at",
    )
    .bind(owner_id)
    .bind(i64::from(demote_domains))
    .bind(now_ms)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

pub async fn mark_pool(
    pool: &SqlitePool,
    app_id: &str,
    demote_domains: bool,
    now_ms: i64,
) -> sqlx::Result<()> {
    let mut conn = pool.acquire().await?;
    mark_app(&mut conn, app_id, demote_domains, now_ms).await
}

/// Best-effort variant for callers that already committed the local policy
/// change and must not turn a successful transition into a 500. A missed mark
/// still cannot open a restricted app: the edge reads the local `Serving`
/// decision, and the periodic full scan reconciles drift.
pub async fn mark_pool_best_effort(
    pool: &SqlitePool,
    app_id: &str,
    demote_domains: bool,
    now_ms: i64,
) {
    if let Err(err) = mark_pool(pool, app_id, demote_domains, now_ms).await {
        tracing::warn!(app = %app_id, error = %format!("{err:#}"), "hosted policy mark failed");
    }
}

/// Seed the ready row after provisioning applied the initial limits/state.
pub async fn ensure_provisioned(pool: &SqlitePool, app_id: &str, now_ms: i64) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO app_hosted_policy \
           (app_id, generation, ready_generation, applied_index, demote_domains, updated_at) \
         SELECT id, 1, 1, \
                CASE visibility WHEN 'public' THEN 'index' ELSE 'noindex' END, \
                0, ?2 \
         FROM app WHERE id = ?1 AND platform = 'noite' \
         ON CONFLICT(app_id) DO NOTHING",
    )
    .bind(app_id)
    .bind(now_ms)
    .execute(pool)
    .await?;
    Ok(())
}

/// Drop policy state when an app leaves the hosted backend (or is purged).
pub async fn forget_app(pool: &SqlitePool, app_id: &str) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM app_hosted_domain WHERE app_id = ?1")
        .bind(app_id)
        .execute(pool)
        .await?;
    sqlx::query("DELETE FROM app_hosted_policy WHERE app_id = ?1")
        .bind(app_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// One sweep tick: pending rows first; with `full`, every hosted app also
/// gets a drift check (and a first-run custom-host backfill).
pub async fn sweep_once(
    pool: &SqlitePool,
    noite: Option<&NoitePlatform>,
    full: bool,
    now_ms: i64,
) -> anyhow::Result<Counts> {
    let Some(noite) = noite else {
        return Ok(Counts::default());
    };
    let mut counts = Counts::default();
    let mut seen = HashSet::new();
    let pending: Vec<(String,)> = sqlx::query_as(
        "SELECT p.app_id FROM app_hosted_policy AS p \
         JOIN app AS a ON a.id = p.app_id \
         WHERE a.platform = 'noite' AND p.generation != p.ready_generation \
         ORDER BY p.updated_at ASC, p.app_id ASC LIMIT ?1",
    )
    .bind(MAX_ROWS_PER_PASS as i64)
    .fetch_all(pool)
    .await?;
    for (app_id,) in pending {
        seen.insert(app_id.clone());
        counts.requested += 1;
        match reconcile_app(pool, noite, &app_id, now_ms).await {
            Ok(Outcome::Applied) => counts.applied += 1,
            Ok(Outcome::Requeued) => counts.requeued += 1,
            Ok(Outcome::Gone) => {}
            Err(err) => {
                counts.failed += 1;
                tracing::warn!(app = %app_id, error = %format!("{err:#}"), "hosted policy reconcile failed; retrying");
            }
        }
    }
    if full {
        let all: Vec<(String,)> = sqlx::query_as(
            "SELECT a.id FROM app AS a JOIN app_hosted_policy AS p ON p.app_id = a.id \
             WHERE a.platform = 'noite' ORDER BY p.updated_at ASC, a.id ASC LIMIT ?1",
        )
        .bind(MAX_ROWS_PER_PASS as i64)
        .fetch_all(pool)
        .await?;
        for (app_id,) in all {
            if !seen.insert(app_id.clone()) {
                continue;
            }
            if counts.requested > 0 {
                tokio::time::sleep(pace_delay()).await;
            }
            counts.requested += 1;
            match reconcile_app(pool, noite, &app_id, now_ms).await {
                Ok(Outcome::Applied) => counts.applied += 1,
                Ok(Outcome::Requeued) => counts.requeued += 1,
                Ok(Outcome::Gone) => {}
                Err(err) => {
                    counts.failed += 1;
                    if let Some(pause) = rate_limit_pause(&err) {
                        tracing::warn!(app = %app_id, pause = ?pause, error = %format!("{err:#}"), "hosted policy drift check rate-limited; pausing the scan");
                        tokio::time::sleep(pause).await;
                    } else {
                        tracing::warn!(app = %app_id, error = %format!("{err:#}"), "hosted policy drift check failed; retrying");
                    }
                }
            }
        }
    }
    Ok(counts)
}

/// Jittered gap before the next drift check in a full scan. `rand`, not a
/// counter: a counter would re-sync every scan into the same rhythm.
fn pace_delay() -> Duration {
    let jitter_ms = rand::random::<u64>() % FULL_SCAN_JITTER.as_millis() as u64;
    FULL_SCAN_PACING + Duration::from_millis(jitter_ms)
}

/// How long the full scan waits after Noite rate-limits one app: the
/// server's `Retry-After` ask when it sent one, else [`RATE_LIMIT_PAUSE`].
/// Anything else (or a non-platform error) is not a slow-down signal.
/// Capped by [`RATE_LIMIT_PAUSE_MAX`], floored at one second so a `0`
/// never busy-loops the scan.
pub(crate) fn rate_limit_pause(err: &anyhow::Error) -> Option<Duration> {
    let plat = err.downcast_ref::<crate::platform::PlatformError>()?;
    match plat {
        crate::platform::PlatformError::Api {
            status: 429,
            retry_after_secs,
            ..
        } => Some(
            retry_after_secs
                .map(Duration::from_secs)
                .unwrap_or(RATE_LIMIT_PAUSE)
                .min(RATE_LIMIT_PAUSE_MAX)
                .max(Duration::from_secs(1)),
        ),
        _ => None,
    }
}

/// Reconcile every pending hosted app `owner_id` owns, immediately (best
/// effort). Called after a local transition so the common path does not wait
/// for the next tick; the persistent row is the retry.
pub async fn sync_owner(
    pool: &SqlitePool,
    noite: Option<&NoitePlatform>,
    owner_id: &str,
    now_ms: i64,
) {
    let Some(noite) = noite else { return };
    let apps: Vec<(String,)> = match sqlx::query_as(
        "SELECT id FROM app WHERE owner_id = ?1 AND platform = 'noite' ORDER BY id",
    )
    .bind(owner_id)
    .fetch_all(pool)
    .await
    {
        Ok(rows) => rows,
        Err(err) => {
            tracing::warn!(owner = %owner_id, error = %format!("{err:#}"), "hosted policy owner sync lookup failed");
            return;
        }
    };
    for (app_id,) in apps {
        if let Err(err) = reconcile_app(pool, noite, &app_id, now_ms).await {
            tracing::warn!(app = %app_id, error = %format!("{err:#}"), "hosted policy immediate sync failed; the sweep retries");
        }
    }
}

/// Reconcile one app immediately (best effort). Domain add/remove uses this
/// to commit `ready_generation` right after the Noite answer.
pub async fn sync_app(pool: &SqlitePool, noite: Option<&NoitePlatform>, app_id: &str, now_ms: i64) {
    let Some(noite) = noite else { return };
    if let Err(err) = reconcile_app(pool, noite, app_id, now_ms).await {
        tracing::warn!(app = %app_id, error = %format!("{err:#}"), "hosted policy immediate sync failed; the sweep retries");
    }
}

enum Outcome {
    Applied,
    Requeued,
    Gone,
}

async fn reconcile_app(
    pool: &SqlitePool,
    noite: &NoitePlatform,
    app_id: &str,
    now_ms: i64,
) -> anyhow::Result<Outcome> {
    for _ in 0..APPLY_ATTEMPTS {
        let Some(app) = apps::get_by_id(pool, app_id).await? else {
            forget_app(pool, app_id).await?;
            return Ok(Outcome::Gone);
        };
        if app.platform != PlatformKind::Noite {
            forget_app(pool, app_id).await?;
            return Ok(Outcome::Gone);
        }
        let Some(project_id) = app.noite_project_id.clone() else {
            forget_app(pool, app_id).await?;
            return Ok(Outcome::Gone);
        };
        // A hosted row without policy state is a pending row, never trusted.
        sqlx::query(
            "INSERT INTO app_hosted_policy \
               (app_id, generation, ready_generation, demote_domains, updated_at) \
             VALUES (?1, 1, 0, 0, ?2) ON CONFLICT(app_id) DO NOTHING",
        )
        .bind(&app.id)
        .bind(now_ms)
        .execute(pool)
        .await?;
        let (generation, _ready, demote): (i64, i64, i64) = sqlx::query_as(
            "SELECT generation, ready_generation, demote_domains \
             FROM app_hosted_policy WHERE app_id = ?1",
        )
        .bind(&app.id)
        .fetch_one(pool)
        .await?;
        let plan = owner_plan(pool, &app.owner_id).await?;
        let settings = NoiteSettings::for_project(
            noite,
            ProjectRef {
                app_id: app.id.clone(),
                slug: app.slug.clone(),
                noite_project_id: Some(project_id.clone()),
            },
        );
        match apply_app(
            pool, noite, &settings, &app, &plan, generation, demote, now_ms,
        )
        .await
        {
            Ok(Apply::Applied) => return Ok(Outcome::Applied),
            Ok(Apply::Requeued) => continue,
            Err(err) => {
                let _ = sqlx::query(
                    "UPDATE app_hosted_policy SET last_attempt_at = ?2, last_error = ?3 \
                     WHERE app_id = ?1 AND generation = ?4",
                )
                .bind(&app.id)
                .bind(now_ms)
                .bind(format!("{err:#}"))
                .bind(generation)
                .execute(pool)
                .await;
                return Err(err);
            }
        }
    }
    Ok(Outcome::Requeued)
}

enum Apply {
    Applied,
    Requeued,
}

#[allow(clippy::too_many_arguments)]
async fn apply_app(
    pool: &SqlitePool,
    noite: &NoitePlatform,
    settings: &NoiteSettings,
    app: &App,
    plan: &str,
    generation: i64,
    demote: i64,
    now_ms: i64,
) -> anyhow::Result<Apply> {
    // 1. Ownership label first: a transfer never remains visible under the
    // stale owner, even if a later step fails and the sweep retries.
    let project_id = app.noite_project_id.clone().unwrap_or_default();
    noite
        .set_labels(
            &project_id,
            HashMap::from([
                ("outer.owner".to_string(), app.owner_id.clone()),
                ("outer.app".to_string(), app.id.clone()),
            ]),
        )
        .await
        .context("updating hosted labels")?;

    // 2. Effective state from the one precedence.
    let desired = crate::apps::serving::noite_state(app).to_string();
    let current = settings
        .get_state("admin:reconcile")
        .await
        .context("reading hosted state")?;
    if current.state != desired {
        settings
            .set_state(&desired)
            .await
            .with_context(|| format!("setting hosted state {desired:?}"))?;
    }

    // 3. Plan limits and indexing.
    settings
        .apply_plan_limits(plan, app.visibility, app.always_on)
        .await
        .context("reconciling hosted limits")?;

    // 3b. Browser-telemetry switch: the local row is the intent. Absent
    // on Noite (older pin) writes nothing; a refusal fails the pass so
    // the sweep retries instead of acking a drifted switch.
    settings
        .reconcile_browser_telemetry(app.browser_telemetry, "admin:reconcile")
        .await
        .context("reconciling hosted browser telemetry")?;

    // 4. Domains: remove every claim when a downgrade/transfer asked for it,
    // then record only verified claims at this generation.
    let mut claims: Vec<DomainClaim> = settings
        .list_domains("admin:reconcile")
        .await
        .context("listing hosted domains")?;
    if demote != 0 {
        for claim in &claims {
            match settings.remove_domain(&claim.hostname).await {
                Ok(_) => {}
                Err(err) if err.is_not_found() => {}
                Err(err) => {
                    return Err(err).with_context(|| {
                        format!("removing hosted custom domain {}", claim.hostname)
                    });
                }
            }
        }
        claims.clear();
    }
    let hosts: Vec<String> = claims
        .iter()
        .filter(|claim| claim.is_verified())
        .map(|claim| normalize_host(&claim.hostname))
        .collect();

    // 5. Commit the observed host set and ready_generation atomically, CASed
    // on the generation read before the network calls. A newer intent makes
    // both the host rewrite and the acknowledgement roll back.
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM app_hosted_domain WHERE app_id = ?1")
        .bind(&app.id)
        .execute(&mut *tx)
        .await?;
    for host in &hosts {
        sqlx::query(
            "INSERT INTO app_hosted_domain (app_id, hostname, generation) VALUES (?1, ?2, ?3)",
        )
        .bind(&app.id)
        .bind(host)
        .bind(generation)
        .execute(&mut *tx)
        .await?;
    }
    let would_index = super::settings::index_policy(app.visibility);
    let acked = sqlx::query(
        "UPDATE app_hosted_policy SET ready_generation = ?2, demote_domains = 0, \
         applied_index = ?4, last_attempt_at = ?3, last_error = NULL, updated_at = ?3 \
         WHERE app_id = ?1 AND generation = ?2",
    )
    .bind(&app.id)
    .bind(generation)
    .bind(now_ms)
    .bind(would_index)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if acked == 0 {
        tx.rollback().await?;
        return Ok(Apply::Requeued);
    }
    tx.commit().await?;
    Ok(Apply::Applied)
}

async fn owner_plan(pool: &SqlitePool, owner_id: &str) -> anyhow::Result<String> {
    let plan: Option<String> = sqlx::query_scalar("SELECT plan FROM user WHERE id = ?1")
        .bind(owner_id)
        .fetch_optional(pool)
        .await?;
    Ok(plan.unwrap_or_else(|| "free".to_string()))
}

/// Spawn the one reconcile owner. Safe with no configured Noite client: the
/// tick is a no-op, so hosted rows simply stay pending (the edge denies).
pub fn spawn(pool: SqlitePool, noite: Option<NoitePlatform>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut timer = tokio::time::interval(SWEEP_INTERVAL);
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut tick: u64 = 0;
        loop {
            timer.tick().await;
            let full = tick % FULL_EVERY_TICKS == 0;
            tick = tick.wrapping_add(1);
            let now_ms = chrono::Utc::now().timestamp_millis();
            match sweep_once(&pool, noite.as_ref(), full, now_ms).await {
                Ok(counts) if counts.requested > 0 => {
                    tracing::info!(
                        requested = counts.requested,
                        applied = counts.applied,
                        failed = counts.failed,
                        requeued = counts.requeued,
                        "hosted policy reconcile"
                    );
                }
                Ok(_) => {}
                Err(err) => {
                    tracing::warn!(error = %format!("{err:#}"), "hosted policy sweep failed")
                }
            }
        }
    })
}

/// Domain-claim call sites bump the target generation before the Noite
/// mutation and reconcile right after it, so a claim is never authorized
/// while it is being added, verified or removed. Returns the new generation.
pub async fn begin_claim_change(
    pool: &SqlitePool,
    app_id: &str,
    now_ms: i64,
) -> anyhow::Result<i64> {
    mark_pool(pool, app_id, false, now_ms).await?;
    let generation: Option<i64> =
        sqlx::query_scalar("SELECT generation FROM app_hosted_policy WHERE app_id = ?1")
            .bind(app_id)
            .fetch_optional(pool)
            .await?;
    generation.ok_or_else(|| anyhow::anyhow!("hosted app {app_id:?} has no policy row"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apps::{ModerationState, Visibility};
    use sqlx::SqlitePool;

    async fn pool() -> (tempfile::TempDir, SqlitePool) {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("policy.sqlite"))
            .await
            .unwrap();
        (dir, pool)
    }

    async fn seed_user(pool: &SqlitePool, id: &str, plan: &str) {
        sqlx::query(
            "INSERT INTO user (id, email, plan, lastActiveAt, createdAt, updatedAt) \
             VALUES (?1, ?2, ?3, 0, 0, 0)",
        )
        .bind(id)
        .bind(format!("{id}@example.com"))
        .bind(plan)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn seed_app(pool: &SqlitePool, id: &str, slug: &str, owner: &str, platform: &str) {
        use std::sync::atomic::{AtomicI64, Ordering};
        static NEXT: AtomicI64 = AtomicI64::new(30000);
        let n = NEXT.fetch_add(2, Ordering::SeqCst);
        sqlx::query(
            "INSERT INTO app (id, slug, owner_id, uid, port, internal_port, last_activity_at, \
             created_at, platform, noite_project_id, last_deploy_sha, visibility) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, 0, ?7, ?8, 'a', 'public')",
        )
        .bind(id)
        .bind(slug)
        .bind(owner)
        .bind(n as u32)
        .bind(n as u16)
        .bind((n + 1) as u16)
        .bind(platform)
        .bind((platform == "noite").then(|| format!("hosted-{id}")))
        .execute(pool)
        .await
        .unwrap();
    }

    fn app(id: &str, slug: &str, owner: &str, platform: PlatformKind) -> App {
        App {
            id: id.to_string(),
            slug: slug.to_string(),
            owner_id: owner.to_string(),
            name: None,
            uid: Some(1),
            port: Some(10001),
            internal_port: Some(10002),
            visibility: Visibility::Public,
            moderation_state: ModerationState::Ok,
            desired_state: apps::serving::DesiredState::Running,
            paused_reason: None,
            asleep_since: None,
            last_request_at: None,
            last_deploy_sha: Some("a".to_string()),
            last_activity_at: 0,
            expired_at: None,
            downgraded_stopped_at: None,
            created_at: 0,
            always_on: false,
            access_mode: crate::access::AccessMode::Open,
            access_hash: None,
            access_version: 0,
            adults_only: false,
            notify_owner: true,
            notify_token_gen: 0,
            browser_telemetry: false,
            platform,
            noite_project_id: (platform == PlatformKind::Noite).then(|| format!("hosted-{id}")),
            preview_sha: None,
            preview_updated_at: None,
            preview_port: None,
            preview_internal_port: None,
        }
    }

    fn bases() -> Vec<String> {
        vec!["outer.test".to_string()]
    }

    #[tokio::test]
    async fn pending_generation_denies_until_ready_and_native_is_untouched() {
        let (_dir, pool) = pool().await;
        seed_user(&pool, "u1", "pro").await;
        seed_app(&pool, "n1", "native", "u1", "native").await;
        seed_app(&pool, "h1", "shop", "u1", "noite").await;
        ensure_provisioned(&pool, "h1", 1).await.unwrap();
        let hosted = app("h1", "shop", "u1", PlatformKind::Noite);
        assert_eq!(
            authorize_host(
                &pool,
                &hosted,
                "shop.outer.test",
                HostedSurface::Live,
                &bases()
            )
            .await
            .unwrap(),
            HostedVerdict::Authorized
        );

        mark_pool(&pool, "h1", false, 2).await.unwrap();
        assert_eq!(
            authorize_host(
                &pool,
                &hosted,
                "shop.outer.test",
                HostedSurface::Live,
                &bases()
            )
            .await
            .unwrap(),
            HostedVerdict::Denied(DenyReason::Pending)
        );

        // A native app never gets a policy row, even when marked.
        mark_pool(&pool, "n1", true, 2).await.unwrap();
        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM app_hosted_policy WHERE app_id = 'n1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn rate_limit_pause_honors_the_server_ask() {
        use crate::platform::PlatformError as E;
        let asked = anyhow::anyhow!(E::Api {
            status: 429,
            message: "slow down".to_string(),
            retry_after_secs: Some(9),
        });
        assert_eq!(rate_limit_pause(&asked), Some(Duration::from_secs(9)));
        // No ask: the fixed pause, not a hammer-through.
        let bare = anyhow::anyhow!(E::Api {
            status: 429,
            message: "slow down".to_string(),
            retry_after_secs: None,
        });
        assert_eq!(rate_limit_pause(&bare), Some(RATE_LIMIT_PAUSE));
        // A rogue ask cannot park the sweep.
        let rogue = anyhow::anyhow!(E::Api {
            status: 429,
            message: "slow down".to_string(),
            retry_after_secs: Some(3600),
        });
        assert_eq!(rate_limit_pause(&rogue), Some(RATE_LIMIT_PAUSE_MAX));
        // Anything else is not a slow-down signal.
        let other = anyhow::anyhow!(E::Api {
            status: 500,
            message: "boom".to_string(),
            retry_after_secs: Some(5),
        });
        assert_eq!(rate_limit_pause(&other), None);
        assert_eq!(rate_limit_pause(&anyhow::anyhow!("plain failure")), None);
    }

    #[test]
    fn full_scan_pacing_is_a_real_gap() {
        assert!(FULL_SCAN_PACING >= Duration::from_millis(100));
        assert!(pace_delay() >= FULL_SCAN_PACING);
        assert!(pace_delay() < FULL_SCAN_PACING + FULL_SCAN_JITTER + Duration::from_millis(1));
    }

    /// Every route 429s with a 1 s `Retry-After`: the full scan must still
    /// finish every app (failed, retried next tick) and must arrive paced —
    /// the elapsed floor pins the pacing the boot burst tripped over.
    #[tokio::test]
    async fn full_scan_survives_a_rate_limited_noite() {
        use axum::http::{HeaderMap, StatusCode};
        let app = axum::Router::new().fallback(|| async {
            let mut headers = HeaderMap::new();
            headers.insert(axum::http::header::RETRY_AFTER, "1".parse().unwrap());
            (
                StatusCode::TOO_MANY_REQUESTS,
                headers,
                "{\"code\":\"rate_limited\",\"message\":\"slow down\"}",
            )
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (_dir, pool) = pool().await;
        seed_user(&pool, "u1", "pro").await;
        seed_app(&pool, "h1", "one", "u1", "noite").await;
        seed_app(&pool, "h2", "two", "u1", "noite").await;
        ensure_provisioned(&pool, "h1", 1).await.unwrap();
        ensure_provisioned(&pool, "h2", 1).await.unwrap();
        let noche = crate::platform::NoitePlatform::for_tests(&format!("http://{addr}"));
        let started = std::time::Instant::now();
        let counts = sweep_once(&pool, Some(&noche), true, 1).await.unwrap();
        let elapsed = started.elapsed();
        server.abort();
        assert_eq!(counts.requested, 2);
        assert_eq!(counts.failed, 2);
        // One pacing gap between the two apps: the scan never lands as one
        // burst. (One-sided: slow CI only grows the elapsed.)
        assert!(
            elapsed >= FULL_SCAN_PACING,
            "full scan of 2 apps took only {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn downgrade_denies_custom_host_before_noite_deletion() {
        let (_dir, pool) = pool().await;
        seed_user(&pool, "u1", "pro").await;
        seed_app(&pool, "h1", "shop", "u1", "noite").await;
        ensure_provisioned(&pool, "h1", 1).await.unwrap();
        sqlx::query(
            "INSERT INTO app_hosted_domain (app_id, hostname, generation) VALUES ('h1','shop.example','1')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let hosted = app("h1", "shop", "u1", PlatformKind::Noite);
        assert_eq!(
            authorize_host(
                &pool,
                &hosted,
                "shop.example",
                HostedSurface::Live,
                &bases()
            )
            .await
            .unwrap(),
            HostedVerdict::Authorized
        );

        // The plan row changes first, then the generation bump: the claim is
        // denied immediately even though its Noite row still exists.
        sqlx::query("UPDATE user SET plan = 'free' WHERE id = 'u1'")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            authorize_host(
                &pool,
                &hosted,
                "shop.example",
                HostedSurface::Live,
                &bases()
            )
            .await
            .unwrap(),
            HostedVerdict::Denied(DenyReason::WrongHost)
        );
        // The tenant host still works for a Free app (unless its state says
        // otherwise), so a downgrade does not take the app itself down.
        seed_user(&pool, "u2", "free").await;
        mark_pool(&pool, "h1", true, 2).await.unwrap();
        assert_eq!(
            authorize_host(
                &pool,
                &hosted,
                "shop.outer.test",
                HostedSurface::Live,
                &bases()
            )
            .await
            .unwrap(),
            HostedVerdict::Denied(DenyReason::Pending)
        );
    }

    #[tokio::test]
    async fn lifecycle_restrictions_deny_the_tenant_host() {
        let (_dir, pool) = pool().await;
        seed_user(&pool, "u1", "free").await;
        seed_app(&pool, "h1", "shop", "u1", "noite").await;
        ensure_provisioned(&pool, "h1", 1).await.unwrap();
        let mut hosted = app("h1", "shop", "u1", PlatformKind::Noite);

        hosted.moderation_state = ModerationState::Held;
        assert_eq!(
            authorize_host(
                &pool,
                &hosted,
                "shop.outer.test",
                HostedSurface::Live,
                &bases()
            )
            .await
            .unwrap(),
            HostedVerdict::Denied(DenyReason::NotLive)
        );
        hosted.moderation_state = ModerationState::Suspended;
        assert_eq!(
            authorize_host(
                &pool,
                &hosted,
                "shop.outer.test",
                HostedSurface::Live,
                &bases()
            )
            .await
            .unwrap(),
            HostedVerdict::Denied(DenyReason::NotLive)
        );
        hosted.moderation_state = ModerationState::Ok;
        hosted.expired_at = Some(1);
        assert_eq!(
            authorize_host(
                &pool,
                &hosted,
                "shop.outer.test",
                HostedSurface::Live,
                &bases()
            )
            .await
            .unwrap(),
            HostedVerdict::Denied(DenyReason::NotLive)
        );
    }

    /// A consumed look token renders a held app for that one request, and
    /// nothing else: suspended, stopped, paused and expired stay denied,
    /// and the host/generation proof still runs first.
    #[tokio::test]
    async fn look_renders_held_only_and_never_bypasses_host_or_generation() {
        let (_dir, pool) = pool().await;
        seed_user(&pool, "u1", "free").await;
        seed_app(&pool, "h1", "shop", "u1", "noite").await;
        ensure_provisioned(&pool, "h1", 1).await.unwrap();
        let mut hosted = app("h1", "shop", "u1", PlatformKind::Noite);
        let look = |hosted: &App| {
            let pool = pool.clone();
            let hosted = hosted.clone();
            async move {
                authorize_host_look(
                    &pool,
                    &hosted,
                    "shop.outer.test",
                    HostedSurface::Live,
                    &bases(),
                    true,
                )
                .await
                .unwrap()
            }
        };

        hosted.moderation_state = ModerationState::Held;
        assert_eq!(look(&hosted).await, HostedVerdict::Authorized);
        // Without the look the same held app stays denied.
        assert_eq!(
            authorize_host_look(
                &pool,
                &hosted,
                "shop.outer.test",
                HostedSurface::Live,
                &bases(),
                false
            )
            .await
            .unwrap(),
            HostedVerdict::Denied(DenyReason::NotLive)
        );
        // A wrong host is still a wrong host, look or not.
        assert_eq!(
            authorize_host_look(
                &pool,
                &hosted,
                "other.outer.test",
                HostedSurface::Live,
                &bases(),
                true
            )
            .await
            .unwrap(),
            HostedVerdict::Denied(DenyReason::WrongHost)
        );
        // `decide` precedence masks stopped/paused behind held: a held app
        // that is additionally stopped or paused still denies with a look.
        hosted.desired_state = apps::serving::DesiredState::Stopped;
        assert_eq!(
            look(&hosted).await,
            HostedVerdict::Denied(DenyReason::NotLive)
        );
        hosted.desired_state = apps::serving::DesiredState::Running;
        hosted.paused_reason = Some("quota".to_string());
        assert_eq!(
            look(&hosted).await,
            HostedVerdict::Denied(DenyReason::NotLive)
        );
        hosted.paused_reason = None;

        hosted.moderation_state = ModerationState::Suspended;
        assert_eq!(
            look(&hosted).await,
            HostedVerdict::Denied(DenyReason::NotLive)
        );
        hosted.moderation_state = ModerationState::Ok;
        hosted.desired_state = apps::serving::DesiredState::Stopped;
        assert_eq!(
            look(&hosted).await,
            HostedVerdict::Denied(DenyReason::NotLive)
        );
        hosted.desired_state = apps::serving::DesiredState::Running;
        hosted.paused_reason = Some("quota".to_string());
        assert_eq!(
            look(&hosted).await,
            HostedVerdict::Denied(DenyReason::NotLive)
        );
        hosted.paused_reason = None;
        hosted.expired_at = Some(1);
        assert_eq!(
            look(&hosted).await,
            HostedVerdict::Denied(DenyReason::NotLive)
        );

        // A pending generation denies even a held look render.
        hosted.expired_at = None;
        hosted.moderation_state = ModerationState::Held;
        mark_pool(&pool, "h1", false, 2).await.unwrap();
        assert_eq!(
            look(&hosted).await,
            HostedVerdict::Denied(DenyReason::Pending)
        );
    }

    /// The beacon proof is the ordinary live rule with no report and no
    /// look widening: a sleeping row (still `Live` in serving terms) is
    /// authorized, every non-live state is denied, and expiry committed
    /// after the caller's snapshot is caught by the re-read.
    #[tokio::test]
    async fn beacon_host_requires_live_serving_and_the_same_proof() {
        let (_dir, pool) = pool().await;
        seed_user(&pool, "u1", "free").await;
        seed_app(&pool, "h1", "shop", "u1", "noite").await;
        ensure_provisioned(&pool, "h1", 1).await.unwrap();
        let mut hosted = app("h1", "shop", "u1", PlatformKind::Noite);
        let beacon = |hosted: &App, host: &str| {
            let pool = pool.clone();
            let hosted = hosted.clone();
            let host = host.to_string();
            async move {
                authorize_beacon_host(&pool, &hosted, &host, HostedSurface::Live, &bases())
                    .await
                    .unwrap()
            }
        };
        let not_live = HostedVerdict::Denied(DenyReason::NotLive);

        assert_eq!(
            beacon(&hosted, "shop.outer.test").await,
            HostedVerdict::Authorized
        );
        hosted.asleep_since = Some(1);
        assert_eq!(
            beacon(&hosted, "shop.outer.test").await,
            HostedVerdict::Authorized,
            "sleeping stays authorized: the hook never wakes"
        );
        hosted.asleep_since = None;
        hosted.moderation_state = ModerationState::Held;
        assert_eq!(beacon(&hosted, "shop.outer.test").await, not_live);
        hosted.moderation_state = ModerationState::Suspended;
        assert_eq!(beacon(&hosted, "shop.outer.test").await, not_live);
        hosted.moderation_state = ModerationState::Ok;
        hosted.desired_state = apps::serving::DesiredState::Stopped;
        assert_eq!(beacon(&hosted, "shop.outer.test").await, not_live);
        hosted.desired_state = apps::serving::DesiredState::Running;
        hosted.paused_reason = Some("quota".to_string());
        assert_eq!(beacon(&hosted, "shop.outer.test").await, not_live);
        hosted.paused_reason = None;
        hosted.expired_at = Some(1);
        assert_eq!(
            beacon(&hosted, "shop.outer.test").await,
            HostedVerdict::Denied(DenyReason::Expired)
        );
        hosted.expired_at = None;
        // Expiry committed after the caller's snapshot: the re-read wins.
        sqlx::query("UPDATE app SET expired_at = 1 WHERE id = 'h1'")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            beacon(&hosted, "shop.outer.test").await,
            HostedVerdict::Denied(DenyReason::Expired)
        );
        sqlx::query("UPDATE app SET expired_at = NULL WHERE id = 'h1'")
            .execute(&pool)
            .await
            .unwrap();
        // The host/generation proof itself is unchanged.
        assert_eq!(
            beacon(&hosted, "other.outer.test").await,
            HostedVerdict::Denied(DenyReason::WrongHost)
        );
        mark_pool(&pool, "h1", false, 2).await.unwrap();
        assert_eq!(
            beacon(&hosted, "shop.outer.test").await,
            HostedVerdict::Denied(DenyReason::Pending)
        );
    }

    #[test]
    fn flat_preview_matches_only_the_apps_shape() {
        let b = bases();
        assert!(flat_preview_matches(
            "pizza",
            "pizza-p-deadbeef.outer.test",
            &b
        ));
        assert!(flat_preview_matches(
            "pizza-shop",
            "pizza-shop-p-0123abcd.outer.test",
            &b
        ));
        assert!(!flat_preview_matches(
            "pizza",
            "pizza-p-NOTHEX.outer.test",
            &b
        ));
        assert!(!flat_preview_matches(
            "pizza",
            "other-p-deadbeef.outer.test",
            &b
        ));
        assert!(!flat_preview_matches("pizza", "shop.outer.test", &b));
        // Noite's legacy two-level environment host still authorizes.
        assert!(legacy_preview_matches("pizza", "pr-1.pizza.outer.test", &b));
        assert!(preview_host_matches(
            "pizza",
            "pizza-p-deadbeef.outer.test",
            &b
        ));
        assert!(!legacy_preview_matches(
            "pizza",
            "pr-1.other.outer.test",
            &b
        ));
        assert!(!legacy_preview_matches(
            "pizza",
            "deep.pr-1.pizza.outer.test",
            &b
        ));
    }

    #[tokio::test]
    async fn missing_provisioning_row_denies_even_for_a_hosted_app() {
        let (_dir, pool) = pool().await;
        seed_user(&pool, "u1", "pro").await;
        seed_app(&pool, "h1", "shop", "u1", "noite").await;
        let hosted = app("h1", "shop", "u1", PlatformKind::Noite);
        assert_eq!(
            authorize_host(
                &pool,
                &hosted,
                "shop.outer.test",
                HostedSurface::Live,
                &bases()
            )
            .await
            .unwrap(),
            HostedVerdict::Denied(DenyReason::MissingPolicy)
        );
    }
}

#[cfg(test)]
mod reconcile_tests {
    use super::*;
    use axum::body::to_bytes;
    use axum::extract::Request;
    use axum::response::{IntoResponse, Response};
    use axum::routing::any;
    use axum::Router;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Calls {
        log: Arc<Mutex<Vec<(String, String, String)>>>,
    }

    impl Calls {
        fn push(&self, method: &str, path: &str, body: &str) {
            self.log
                .lock()
                .unwrap()
                .push((method.to_string(), path.to_string(), body.to_string()));
        }
        fn has(&self, method: &str, needle: &str) -> bool {
            self.log
                .lock()
                .unwrap()
                .iter()
                .any(|(m, p, b)| m == method && (p.contains(needle) || b.contains(needle)))
        }
    }

    async fn stub() -> (String, Calls) {
        let calls = Calls::default();
        let seen = calls.clone();
        let app = Router::new().fallback(any(move |req: Request| {
            let seen = seen.clone();
            async move {
                let method = req.method().to_string();
                let path = req.uri().path().to_string();
                let body = to_bytes(req.into_body(), 64 * 1024)
                    .await
                    .map(|b| String::from_utf8_lossy(&b).to_string())
                    .unwrap_or_default();
                seen.push(&method, &path, &body);
                let payload = if path == "/api/v1/grants" {
                    serde_json::json!({"bearer": "grant"})
                } else if path.ends_with("/state") && method == "PUT" {
                    let state: String = serde_json::from_str(&body)
                        .ok()
                        .and_then(|v: serde_json::Value| v.get("state").and_then(|s| s.as_str()).map(ToString::to_string))
                        .unwrap_or_else(|| "active".to_string());
                    serde_json::json!({"projectId":"hosted-h1","state":state,"updatedAt":"2026-12-10T00:00:00Z","updatedBy":"outer"})
                } else if path.ends_with("/state") {
                    serde_json::json!({"projectId":"hosted-h1","state":"active","updatedAt":"2026-12-10T00:00:00Z","updatedBy":"outer"})
                } else if path.ends_with("/domains") && method == "GET" {
                    serde_json::json!([{"hostname":"old.example","status":"verified"}])
                } else if path.ends_with("/settings") && method == "PATCH" {
                    let on: bool = serde_json::from_str::<serde_json::Value>(&body)
                        .ok()
                        .and_then(|v| v.get("browserTelemetry").and_then(|s| s.as_bool()))
                        .unwrap_or(false);
                    serde_json::json!({"browserTelemetry": on})
                } else if path.ends_with("/settings") {
                    serde_json::json!({"browserTelemetry": false})
                } else if path.contains("/domains/") && method == "DELETE" {
                    serde_json::json!([])
                } else {
                    serde_json::json!({})
                };
                Response::builder()
                    .status(200)
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(payload.to_string()))
                    .unwrap()
                    .into_response()
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}"), calls)
    }

    async fn pool() -> (tempfile::TempDir, SqlitePool) {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("policy.sqlite"))
            .await
            .unwrap();
        (dir, pool)
    }

    async fn seed(pool: &SqlitePool) {
        sqlx::query(
            "INSERT INTO user (id, email, plan, lastActiveAt, createdAt, updatedAt) \
             VALUES ('u1','u1@example.com','pro',0,0,0)",
        )
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO app (id, slug, owner_id, uid, port, internal_port, last_activity_at, \
             created_at, platform, noite_project_id, last_deploy_sha) \
             VALUES ('h1','shop','u1',1,10001,10002,0,0,'noite','hosted-h1','a')",
        )
        .execute(pool)
        .await
        .unwrap();
        ensure_provisioned(pool, "h1", 1).await.unwrap();
    }

    async fn hosted(pool: &SqlitePool) -> App {
        apps::get_by_id(pool, "h1").await.unwrap().unwrap()
    }

    #[tokio::test]
    async fn reconcile_applies_state_limits_labels_and_domains_then_acks() {
        let (_dir, pool) = pool().await;
        seed(&pool).await;
        let (base, calls) = stub().await;
        let noite = NoitePlatform::for_tests(&base);
        sqlx::query("UPDATE app SET moderation_state = 'held' WHERE id = 'h1'")
            .execute(&pool)
            .await
            .unwrap();
        mark_pool(&pool, "h1", false, 2).await.unwrap();
        assert!(matches!(
            reconcile_app(&pool, &noite, "h1", 3).await.unwrap(),
            Outcome::Applied
        ));
        assert!(calls.has("PATCH", "/labels"));
        assert!(calls.has("PUT", "held"));
        assert!(calls.has("GET", "/domains"));
        // The stub reports the switch off; the local row (on) wins with
        // exactly the switch field in the patch body.
        assert!(calls.has("PATCH", "/settings"));
        assert!(calls.has("PATCH", "\"browserTelemetry\":true"));
        let (generation, ready, demote): (i64, i64, i64) = sqlx::query_as(
            "SELECT generation, ready_generation, demote_domains FROM app_hosted_policy WHERE app_id = 'h1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!((generation, ready, demote), (2, 2, 0));
        // The recorded custom host is now visible to the edge predicate.
        assert_eq!(
            authorize_host(
                &pool,
                &hosted(&pool).await,
                "old.example",
                HostedSurface::Live,
                &["outer.test".to_string()]
            )
            .await
            .unwrap(),
            HostedVerdict::Denied(DenyReason::NotLive)
        );
    }

    #[tokio::test]
    async fn a_stale_generation_cannot_ack_and_requeues() {
        let (_dir, pool) = pool().await;
        seed(&pool).await;
        let (base, _calls) = stub().await;
        let noite = NoitePlatform::for_tests(&base);
        mark_pool(&pool, "h1", false, 2).await.unwrap();
        // A newer intent lands before the older apply acknowledges.
        mark_pool(&pool, "h1", false, 3).await.unwrap();
        let app = hosted(&pool).await;
        let settings = NoiteSettings::for_project(
            &noite,
            ProjectRef {
                app_id: app.id.clone(),
                slug: app.slug.clone(),
                noite_project_id: app.noite_project_id.clone(),
            },
        );
        let out = apply_app(&pool, &noite, &settings, &app, "pro", 2, 0, 4)
            .await
            .unwrap();
        assert!(matches!(out, Apply::Requeued));
        let ready: i64 = sqlx::query_scalar(
            "SELECT ready_generation FROM app_hosted_policy WHERE app_id = 'h1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(ready, 1, "the stale generation never becomes ready");
        // The next pass applies the newest generation.
        assert!(matches!(
            reconcile_app(&pool, &noite, "h1", 5).await.unwrap(),
            Outcome::Applied
        ));
        let ready: i64 = sqlx::query_scalar(
            "SELECT ready_generation FROM app_hosted_policy WHERE app_id = 'h1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(ready, 3);
    }

    #[tokio::test]
    async fn noite_unavailable_keeps_the_generation_pending_and_denies() {
        let (_dir, pool) = pool().await;
        seed(&pool).await;
        let noite = NoitePlatform::for_tests("http://127.0.0.1:9");
        mark_pool(&pool, "h1", false, 2).await.unwrap();
        let counts = sweep_once(&pool, Some(&noite), false, 3).await.unwrap();
        assert_eq!(counts.failed, 1);
        let app = hosted(&pool).await;
        assert_eq!(
            authorize_host(
                &pool,
                &app,
                "shop.outer.test",
                HostedSurface::Live,
                &["outer.test".to_string()]
            )
            .await
            .unwrap(),
            HostedVerdict::Denied(DenyReason::Pending)
        );
        let error: Option<String> =
            sqlx::query_scalar("SELECT last_error FROM app_hosted_policy WHERE app_id = 'h1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(
            error.is_some(),
            "the failure is recorded for the next retry"
        );
    }

    #[tokio::test]
    async fn domain_demotion_removes_claims_before_ack() {
        let (_dir, pool) = pool().await;
        seed(&pool).await;
        sqlx::query(
            "INSERT INTO app_hosted_domain (app_id, hostname, generation) VALUES ('h1','old.example','1')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let (base, calls) = stub().await;
        let noite = NoitePlatform::for_tests(&base);
        mark_pool(&pool, "h1", true, 2).await.unwrap();
        assert!(matches!(
            reconcile_app(&pool, &noite, "h1", 3).await.unwrap(),
            Outcome::Applied
        ));
        assert!(calls.has("DELETE", "/domains/"));
        let hosts: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM app_hosted_domain WHERE app_id = 'h1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(hosts, 0);
        let (ready, demote): (i64, i64) = sqlx::query_as(
            "SELECT ready_generation, demote_domains FROM app_hosted_policy WHERE app_id = 'h1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!((ready, demote), (2, 0));
    }
}
