//! Noite usage feed consumer (stack spec §4.7).
//!
//! One sweep owner pages `GET /api/v1/usage` with the persisted checkpoint and
//! applies each whole page in one transaction: the page row, every record
//! and the checkpoint (`resumeCursor`) commit together, so a crash or restart
//! replays a page instead of losing it. Records are at-least-once; the
//! natural key `(app, kind, window, recordId)` makes a replay idempotent.
//!
//! - `build_ms` is one row per terminal attempt (several share a minute), so
//!   its rows are additive: the total is `SUM(value)`, keyed by the stable
//!   `build_ms:deploy:<id>` / `build_ms:build:<id>` record id. A v1 page
//!   (no `feedVersion: 2`, no per-attempt id) leaves those rows unbilled: the
//!   old `(app, kind, window)` MAX would silently drop builds, and a guess is
//!   worse than an honest gap. `value` stays admission-to-terminal wall clock
//!   (queue and deploy included).
//! - `builderMs` (`feedVersion: 3`) is the optional measured tenant
//!   builder-stage time on the same stable `build_ms` attempt. `0` is a real
//!   measurement, an absent field is unknown, and it is stored beside `value`
//!   (never derived from it). Hosted build-minutes admission charges
//!   `builderMs` when present and falls back to the wall-clock `value` when
//!   it is absent (see [`build_ms_used_on_day`]): an unmeasured attempt is
//!   charged conservatively, never silently zero. The fallback overcharges
//!   queue/deploy time for pre-v3 or crashed attempts; that is the accepted
//!   tradeoff over letting unmeasured builds through unmetered.
//! - counters (`requests`, `cpu_ms`, `log_bytes`) are stable per key; a
//!   duplicate keeps the larger value, so a current-period total is the
//!   monotone `SUM` of window values.
//! - `d1_bytes` is an authoritative background gauge (`sampledAt`, rev
//!   checked, absent = unknown). It is only trusted fresh (2 h) and is the
//!   only D1 meter. `durable_bytes` is NOT D1: it is every non-R2 byte under
//!   the fleet prefix, including engine/DO state, and is never read as D1.
//! - `r2_bytes` is measured live at read time, windowed by the current hour,
//!   and trusted only when the row names that current hour.
//!
//! Attribution is event time locally. **Day** is the UTC day of a record's
//! `window` (Noite's attempt minute), never the day the sweep landed it
//! (`updated_at`), so a build delivered after midnight still spends the
//! day it ran. **Owner** is defined deterministically by the same instant
//! — the `window` start, or `sampled_at` for `d1_bytes` — against the
//! project's owner-start cutoff (`noite_project_owner.owner_since_ms`):
//! the instant the current owner acquired the project, recorded by Outer
//! in the transfer transaction itself. Windows starting before the
//! cutoff belong to a departed owner, so they are skipped — never
//! charged to the heir and never re-created after the departing owner's
//! metering rows were erased at account deletion — unless the row is
//! still stored, in which case the replay updates it in place and never
//! rewrites its owner. Nothing retains a departed owner's id. The cutoff
//! is 0 until the first recorded ownership change, so projects and
//! records predating it attribute exactly as before. Noite's windows are
//! truncated (the terminal minute for `build_ms`, the hour start for
//! hourly kinds and gauges), so sub-window exactness is bounded by that
//! granularity: a transfer inside a window attributes the whole window
//! by its start. The transfer is the only ownership change (account
//! deletion to the oldest eligible collaborator). Registry rows for
//! deleted apps are pruned only after the same `RETAIN_DAYS` horizon as
//! the usage records they attribute; deleting one at app-delete time
//! would strand a late record unmapped.
//!
//! `resumeCursor` (the last emitted row, present on every non-empty page
//! including the final one) is the only cursor the consumer synthesizes
//! from: v1 `nextCursor` is used when present, never a locally rebuilt key.
//!
//! A first page at a newer feed capability replays once from the source's
//! default bounded lookback (Noite uses 24 h), so v2 per-attempt ids and v3
//! measurements behind an already committed cursor are re-read. An empty
//! replay still persists the capability, and the ids/cursor make repeats
//! idempotent. Older history is not claimed.

use std::collections::HashMap;

use serde::Deserialize;
use sqlx::SqlitePool;

use super::noite::{trim_transport, NoitePlatform};

const DEFAULT_LIMIT: usize = 1000;
const MAX_PAGES_PER_TICK: usize = 8;
/// Late rows inserted behind the keyset cursor (a completion landing after
/// the sweep passed its minute) are recovered by this cursor-less tail.
const TAIL_HOURS: i64 = 6;
/// The tail's page size. Late rows are rare, so small pages keep each call
/// cheap; the page cap above still bounds a tick and the cursor-less replay
/// is idempotent, so a flood simply drains over several ticks.
const TAIL_LIMIT: usize = 200;
/// Kinds the cursor-less tail re-reads for late rows. The gauges belong here
/// as much as the counters: Noite samples them in the background, project by
/// project, so a sample often lands behind a cursor that already passed its
/// hour, and only this tail can still pick it up.
const TAIL_KINDS: &[&str] = &[
    "requests",
    "build_ms",
    "cpu_ms",
    "memory_bytes",
    "log_bytes",
    "d1_bytes",
    "r2_bytes",
    "durable_bytes",
];
/// Jittered exponential backoff for a failing feed (504s, 429s, transport
/// errors): consecutive failures push the next attempt out, so an outage
/// sees a trickle instead of a five-minute hammer. The cap is pure in the
/// failure count; the caller draws `0..=cap` jitter (tests inject it,
/// production draws from `rand`), so simultaneous ticks spread instead of
/// retrying in lockstep.
pub fn backoff_cap_ms(failures: u32) -> i64 {
    const BASE_MS: i64 = 30_000;
    const CAP_MS: i64 = 30 * 60_000;
    let shift = failures.saturating_sub(1).min(10);
    BASE_MS.saturating_mul(1 << shift).min(CAP_MS)
}

/// Backoff state for one feed consumer, shared by the ticker and the hourly
/// sweep so both back off together. In memory only: a restart retries
/// immediately, and the persisted cursor (not this) is what resumes the
/// feed, so nothing is lost by forgetting a streak across a boot.
#[derive(Debug, Default)]
pub struct FeedBackoff {
    failures: u32,
    retry_after_ms: i64,
}

impl FeedBackoff {
    /// Whether the next consume must be skipped at `now_ms`.
    pub fn should_wait(&self, now_ms: i64) -> bool {
        now_ms < self.retry_after_ms
    }

    /// A successful consume clears the streak.
    pub fn record_ok(&mut self) {
        self.failures = 0;
        self.retry_after_ms = 0;
    }

    /// Consecutive failures so far (0 after a success).
    pub fn failures(&self) -> u32 {
        self.failures
    }

    /// Register a failure at `now_ms`, holding retries until
    /// `now_ms + jitter_ms`. The caller draws `jitter_ms` from
    /// `0..=backoff_cap_ms(failures + 1)`; it is clamped here, so tests can
    /// pass exact edges without an RNG.
    pub fn record_err(&mut self, now_ms: i64, jitter_ms: i64) {
        self.failures = self.failures.saturating_add(1);
        let cap = backoff_cap_ms(self.failures);
        self.retry_after_ms = now_ms.saturating_add(jitter_ms.clamp(0, cap));
    }
}
const RETAIN_DAYS: i64 = 35;
/// A feed/page older than two hourly sweeps is no longer evidence for a hard
/// quota decision. Noite's D1 sampler ticks every 10 min and keeps the last
/// complete sample while a project sleeps, so any sample older than this is
/// unknown (it may describe bytes that have since changed).
const FRESH_MS: i64 = 2 * 3_600_000;
/// The page marker that first certifies per-attempt record ids and
/// `resumeCursor`. Absent marker = v1.
const FEED_VERSION_V2: i64 = 2;
/// Additive on v2: the optional measured `builderMs` on `build_ms` attempts.
const FEED_VERSION_V3: i64 = 3;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UsagePage {
    #[serde(default)]
    records: Vec<UsageRecord>,
    #[serde(default)]
    next_cursor: Option<String>,
    #[serde(default)]
    resume_cursor: Option<String>,
    #[serde(default)]
    feed_version: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UsageRecord {
    project: String,
    kind: String,
    window: String,
    value: i64,
    /// Stable server-derived id (`build_ms:deploy:<id>` etc.). Absent on v1.
    #[serde(default)]
    record_id: Option<String>,
    /// Exact sample time for `d1_bytes`; absent (stale) means unknown.
    #[serde(default)]
    sampled_at: Option<String>,
    /// `build_ms` only (`feedVersion: 3`): persisted measured builder-stage
    /// time. Absent = unknown, `0` = a real measurement.
    #[serde(default)]
    builder_ms: Option<i64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub records: usize,
    pub pages: usize,
    pub mapped: usize,
    pub unknown_project: usize,
    /// `build_ms` rows skipped because the page could not prove a per-attempt
    /// id (v1 feed): recorded for observability, never billed.
    pub ambiguous_builds: usize,
    /// Records whose window starts before the current owner's cutoff and
    /// that are not already stored: a departed owner's work, skipped
    /// rather than charged to the heir or re-created after erasure.
    pub before_owner_start: usize,
}

#[derive(Debug, Default, sqlx::FromRow)]
struct Checkpoint {
    cursor: Option<String>,
    feed_version: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GaugeSample {
    pub value: u64,
    pub window: String,
    pub sampled_at: Option<String>,
}

enum CursorWrite<'a> {
    Keep,
    Set(Option<&'a str>),
}

/// Consume the feed once. Bounded so one tick cannot page forever; the
/// checkpoint makes the remainder the next tick's work.
pub async fn consume(
    pool: &SqlitePool,
    noite: Option<&NoitePlatform>,
    now_ms: i64,
) -> anyhow::Result<Counts> {
    let Some(noite) = noite else {
        return Ok(Counts::default());
    };
    let mut counts = Counts::default();
    let checkpoint = load_checkpoint(pool).await?;
    let mut cursor = checkpoint.cursor.clone();
    let mut stored_version = checkpoint.feed_version;

    // Anchor the read at the oldest un-applied position. Noite defaults an
    // absent `since` to the last 24 h, so after a longer outage the cursor
    // alone would skip the gap between the cursor and that default forever:
    // a missed window would never backfill. A cursor that is not a server
    // cursor shape (hand-written test cursors) keeps the default lookback.
    let anchored_since = cursor.as_deref().and_then(cursor_window);

    for _ in 0..MAX_PAGES_PER_TICK {
        let mut page = fetch_page(
            noite,
            cursor.as_deref(),
            anchored_since.as_deref(),
            None,
            DEFAULT_LIMIT,
        )
        .await?;
        // First page at a newer capability after a committed cursor: replay
        // once from the source's default lookback so records already behind
        // the old cursor (v2 ids, then v3 builder measurements) are re-read.
        if needs_upgrade_replay(
            page.feed_version.unwrap_or(1),
            stored_version.unwrap_or(0),
            cursor.is_some(),
        ) {
            cursor = None;
            page = fetch_page(noite, None, None, None, DEFAULT_LIMIT).await?;
        }
        counts.pages += 1;
        let version = page.feed_version.unwrap_or(1);
        validate_page(&page, version)?;
        if page.records.is_empty() {
            apply_page(
                pool,
                &page,
                &[],
                now_ms,
                version,
                CursorWrite::Keep,
                Some(version),
                cursor.as_deref(),
            )
            .await?;
            break;
        }
        let advance = page_advance(&page, version)?;
        counts.records += page.records.len();
        let page_counts = apply_page(
            pool,
            &page,
            &page.records,
            now_ms,
            version,
            advance
                .as_deref()
                .map_or(CursorWrite::Keep, |next| CursorWrite::Set(Some(next))),
            Some(version),
            cursor.as_deref(),
        )
        .await?;
        merge_counts(&mut counts, page_counts);
        stored_version = Some(version);
        if let Some(next) = advance {
            cursor = Some(next);
        }
        // `nextCursor` keeps its has-more-only meaning; a final page still
        // advanced the checkpoint with `resumeCursor`, so stop here.
        if page.next_cursor.is_none() {
            break;
        }
    }

    // Late events behind the keyset cursor. This never moves the checkpoint;
    // the record id makes every re-apply idempotent. One kind-filtered walk
    // per stored kind (see `TAIL_KINDS`).
    let since = iso(now_ms.saturating_sub(TAIL_HOURS * 3_600_000));
    for kind in TAIL_KINDS {
        let mut tail_cursor: Option<String> = None;
        for _ in 0..MAX_PAGES_PER_TICK {
            let page = fetch_page(
                noite,
                tail_cursor.as_deref(),
                Some(&since),
                Some(kind),
                TAIL_LIMIT,
            )
            .await?;
            counts.pages += 1;
            let version = page.feed_version.unwrap_or(1);
            validate_page(&page, version)?;
            if page.records.is_empty() {
                apply_page(
                    pool,
                    &page,
                    &[],
                    now_ms,
                    version,
                    CursorWrite::Keep,
                    None,
                    None,
                )
                .await?;
                break;
            }
            counts.records += page.records.len();
            let page_counts = apply_page(
                pool,
                &page,
                &page.records,
                now_ms,
                version,
                CursorWrite::Keep,
                None,
                None,
            )
            .await?;
            merge_counts(&mut counts, page_counts);
            match page.next_cursor {
                Some(next) => tail_cursor = Some(next),
                None => break,
            }
        }
    }
    Ok(counts)
}

/// The cursor's window: the oldest position the checkpoint has not
/// certified. Server cursors are shaped `window|project|kind[|pos]`, so the
/// text before the first `|` is the window to resume from. Anything else
/// keeps the server default lookback (returns `None`).
fn cursor_window(cursor: &str) -> Option<String> {
    if !cursor.contains('|') {
        return None;
    }
    let window = cursor.split('|').next().filter(|w| !w.is_empty())?;
    chrono::DateTime::parse_from_rfc3339(window).ok()?;
    Some(window.to_string())
}

/// The last successful feed apply (`noite_usage_cursor.updated_at` moves on
/// every applied page, empty ones included; failures never touch it). `None`
/// when the feed never applied: Noite disabled or a fresh boot. The
/// `usage_stale` operator alert reads this.
pub async fn last_applied_ms(pool: &SqlitePool) -> Option<i64> {
    sqlx::query_scalar("SELECT updated_at FROM noite_usage_cursor WHERE id = 'noite'")
        .fetch_optional(pool)
        .await
        .unwrap_or(None)
}

fn merge_counts(into: &mut Counts, from: Counts) {
    into.mapped += from.mapped;
    into.unknown_project += from.unknown_project;
    into.ambiguous_builds += from.ambiguous_builds;
    into.before_owner_start += from.before_owner_start;
}

/// One cursor-less replay is due when the first page proves a newer
/// capability than the last one persisted and a cursor already skips rows.
/// v2 added per-attempt ids; v3 adds measured `builderMs`. The replay uses
/// the source's default lookback (Noite: 24 h), so older history is not
/// recovered and no month-scale backfill is claimed.
fn needs_upgrade_replay(observed: i64, stored: i64, has_cursor: bool) -> bool {
    has_cursor
        && ((observed >= FEED_VERSION_V2 && stored < FEED_VERSION_V2)
            || (observed >= FEED_VERSION_V3 && stored < FEED_VERSION_V3))
}

/// A v2 page must be internally complete before any row or checkpoint is
/// committed: every record carries a stable id, `build_ms` ids name the
/// attempt, and a non-empty page carries `resumeCursor`. v3 adds an optional
/// nonnegative `builderMs`, only on a `build_ms` attempt. A malformed page is
/// retried, never partially applied or certified fresh.
fn validate_page(page: &UsagePage, version: i64) -> anyhow::Result<()> {
    // A page that cannot certify v2 ids cannot carry v3's measured field
    // either; accepting it would store a measurement without an attempt.
    if version < FEED_VERSION_V2 {
        if page
            .records
            .iter()
            .any(|record| record.builder_ms.is_some())
        {
            anyhow::bail!("usage feed v1 page carries builderMs without per-attempt ids");
        }
        return Ok(());
    }
    for record in &page.records {
        let Some(record_id) = record.record_id.as_deref().filter(|id| !id.is_empty()) else {
            anyhow::bail!(
                "usage feed v2 record {}/{} has no recordId",
                record.project,
                record.kind
            );
        };
        if record.window.is_empty() {
            anyhow::bail!("usage feed v2 record {record_id} has no window");
        }
        if record.value < 0 {
            anyhow::bail!("usage feed v2 record {record_id} has a negative value");
        }
        if record.kind == "build_ms" && !record_id.starts_with("build_ms:") {
            anyhow::bail!("usage feed v2 build record {record_id} is not a build_ms id");
        }
        if let Some(builder_ms) = record.builder_ms {
            if version < FEED_VERSION_V3 {
                anyhow::bail!(
                    "usage feed v{version} record {record_id} carries builderMs before v3"
                );
            }
            if record.kind != "build_ms" {
                anyhow::bail!("usage feed record {record_id} carries builderMs outside build_ms");
            }
            if builder_ms < 0 {
                anyhow::bail!("usage feed build record {record_id} has a negative builderMs");
            }
        }
    }
    if !page.records.is_empty() && page.resume_cursor.as_deref().is_none_or(str::is_empty) {
        anyhow::bail!("usage feed v2 page has no resumeCursor");
    }
    Ok(())
}

/// The checkpoint a complete non-empty page advances to. v2 mandates
/// `resumeCursor` on every such page (final included); a missing one is a
/// broken feed, not a reason to synthesize a position from a build row.
fn page_advance(page: &UsagePage, version: i64) -> anyhow::Result<Option<String>> {
    if version >= FEED_VERSION_V2 {
        return page
            .resume_cursor
            .clone()
            .filter(|cursor| !cursor.is_empty())
            .map(Some)
            .ok_or_else(|| anyhow::anyhow!("usage feed v2 page has no resumeCursor"));
    }
    Ok(page.next_cursor.clone().filter(|cursor| !cursor.is_empty()))
}

async fn fetch_page(
    noite: &NoitePlatform,
    cursor: Option<&str>,
    since: Option<&str>,
    kind: Option<&str>,
    limit: usize,
) -> anyhow::Result<UsagePage> {
    let mut url = format!("{}/api/v1/usage?limit={limit}", noite.api_base());
    if let Some(cursor) = cursor {
        url.push_str("&cursor=");
        url.push_str(&encode(cursor));
    }
    if let Some(since) = since {
        url.push_str("&since=");
        url.push_str(&encode(since));
    }
    if let Some(kind) = kind {
        url.push_str("&kind=");
        url.push_str(&encode(kind));
    }
    let res = noite
        .http()
        .get(&url)
        .bearer_auth(&noite.service_bearer)
        .send()
        .await
        .map_err(|err| anyhow::anyhow!("usage feed request failed: {}", trim_transport(&err)))?;
    let res = noite
        .check(res)
        .await
        .map_err(|err| anyhow::anyhow!("usage feed refused: {err:#}"))?;
    res.json()
        .await
        .map_err(|err| anyhow::anyhow!("usage feed body: {}", trim_transport(&err)))
}

/// Record `owner_id` as `project_id`'s current owner on `conn`. The
/// owner-start cutoff (`owner_since_ms`) moves to `now_ms` whenever the
/// app or owner actually changed — the transfer transaction calls this
/// with the transfer instant, inside its own transaction, so the cutoff
/// and the ownership move commit together. `force_owner_start` extends
/// that to the INSERT branch: a transfer whose project has no registry
/// row yet (provisioned, crashed before the first sweep sync) still gets
/// the transfer instant as its cutoff, instead of 0. Ordinary first
/// sightings (provisioning, the per-sweep refresh) pass `false` and keep
/// the cutoff at 0 — attribute everything, as before the cutoff
/// existed. An unchanged owner only refreshes the registry stamp, so
/// the per-sweep refresh never moves the cutoff. The row names only the
/// current owner; no departed owner's id is retained anywhere.
async fn record_project_owner(
    conn: &mut sqlx::SqliteConnection,
    project_id: &str,
    app_id: &str,
    owner_id: &str,
    now_ms: i64,
    force_owner_start: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO noite_project_owner \
           (project_id, app_id, owner_id, updated_at, owner_since_ms) \
         VALUES (?1, ?2, ?3, ?4, ?5) \
         ON CONFLICT(project_id) DO UPDATE SET app_id = excluded.app_id, \
           owner_id = excluded.owner_id, updated_at = excluded.updated_at, \
           owner_since_ms = CASE \
             WHEN noite_project_owner.app_id <> excluded.app_id \
               OR noite_project_owner.owner_id <> excluded.owner_id \
             THEN excluded.updated_at \
             ELSE noite_project_owner.owner_since_ms END",
    )
    .bind(project_id)
    .bind(app_id)
    .bind(owner_id)
    .bind(now_ms)
    .bind(if force_owner_start { now_ms } else { 0 })
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// The instant that decides a record's ownership: its exact sample time
/// when carried (`d1_bytes`), else its truncated `window` start.
fn event_ms(record: &UsageRecord) -> Option<i64> {
    record
        .sampled_at
        .as_deref()
        .and_then(parse_ms)
        .or_else(|| parse_ms(&record.window))
}
/// Apply one complete page and its checkpoint in a single transaction.
/// `record_version` decides whether `build_ms` rows are billable; the
/// optional `persist_version` updates the stored feed capability (the tail
/// never downgrades it).
#[allow(clippy::too_many_arguments)]
async fn apply_page(
    pool: &SqlitePool,
    page: &UsagePage,
    records: &[UsageRecord],
    now_ms: i64,
    record_version: i64,
    cursor_write: CursorWrite<'_>,
    persist_version: Option<i64>,
    cursor_from: Option<&str>,
) -> anyhow::Result<Counts> {
    let mut counts = Counts::default();
    // The attribution snapshot is read inside the transaction, after the
    // registry refresh takes the write lock: a transfer committing
    // concurrently is either fully before this page (live rows and the
    // heir's cutoff are visible) or fully after it (this page still
    // charges under the pre-transfer cutoff). Reading before `begin`
    // could regress the registry with a stale pre-transfer snapshot and
    // mischarge the page's post-transfer records.
    let mut tx = pool.begin().await?;
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT id, noite_project_id, owner_id FROM app \
         WHERE platform = 'noite' AND noite_project_id IS NOT NULL",
    )
    .fetch_all(&mut *tx)
    .await?;
    for (id, project, owner) in &rows {
        record_project_owner(&mut tx, project, id, owner, now_ms, false).await?;
    }
    let registered: Vec<(String, String, String, i64)> = sqlx::query_as(
        "SELECT project_id, app_id, owner_id, owner_since_ms FROM noite_project_owner",
    )
    .fetch_all(&mut *tx)
    .await?;
    // Current attribution per project: the registry (refreshed above, so
    // it names every live app's owner and cutoff) plus the last known
    // owner for a project whose app is gone. A live row wins over the
    // registry snapshot without losing the cutoff the refresh kept.
    let mut mapping: HashMap<String, (String, String, i64)> = registered
        .into_iter()
        .map(|(project, app, owner, since)| (project, (app, owner, since)))
        .collect();
    for (id, project, owner) in &rows {
        let since = mapping.get(project).map_or(0, |(_, _, since)| *since);
        mapping.insert(project.clone(), (id.clone(), owner.clone(), since));
    }
    for record in records {
        let Some((app_id, owner_id, owner_since)) = mapping.get(record.project.as_str()).cloned()
        else {
            counts.unknown_project += 1;
            continue;
        };
        let value = record.value.max(0);
        let record_id = match record.kind.as_str() {
            "build_ms" => {
                let id = record
                    .record_id
                    .as_deref()
                    .filter(|id| id.starts_with("build_ms:"));
                if record_version < FEED_VERSION_V2 || id.is_none() {
                    // v1 collapsed every build in a minute into one key. Do
                    // not bill an attempt the feed cannot name.
                    counts.ambiguous_builds += 1;
                    continue;
                }
                id.unwrap().to_string()
            }
            _ => record
                .record_id
                .clone()
                .filter(|id| !id.is_empty())
                .unwrap_or_else(|| format!("{}:{}:{}", record.kind, record.project, record.window)),
        };
        // Owner-start cutoff: a window starting before the current owner
        // acquired the project is a departed owner's work. Skip it —
        // charging it would spend the heir's quota, and re-inserting it
        // after the departing account's erasure would resurrect erased
        // metering. A row that is still stored (replay racing the
        // transfer/erasure) falls through: the upsert below updates it
        // in place and never rewrites its owner. An unparseable event
        // time cannot prove pre-cutoff, so it attributes as before.
        if owner_since > 0 && event_ms(record).is_some_and(|event| event < owner_since) {
            let stored: Option<i64> = sqlx::query_scalar(
                "SELECT 1 FROM app_usage_record \
                 WHERE app_id = ?1 AND kind = ?2 AND window = ?3 AND record_id = ?4",
            )
            .bind(&app_id)
            .bind(&record.kind)
            .bind(&record.window)
            .bind(&record_id)
            .fetch_optional(&mut *tx)
            .await?;
            if stored.is_none() {
                counts.before_owner_start += 1;
                continue;
            }
        }
        let builder_ms = record
            .builder_ms
            .filter(|_| record.kind == "build_ms" && record_version >= FEED_VERSION_V3);
        sqlx::query(
            "INSERT INTO app_usage_record \
               (app_id, owner_id, project_id, kind, window, record_id, value, sampled_at, \
                builder_ms, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10) \
             ON CONFLICT(app_id, kind, window, record_id) DO UPDATE SET \
               value = CASE WHEN excluded.kind IN ('requests','cpu_ms','log_bytes','build_ms') \
                            THEN MAX(app_usage_record.value, excluded.value) \
                            ELSE excluded.value END, \
               sampled_at = CASE WHEN excluded.kind = 'd1_bytes' \
                                 THEN excluded.sampled_at \
                                 ELSE app_usage_record.sampled_at END, \
               builder_ms = COALESCE(app_usage_record.builder_ms, excluded.builder_ms), \
               project_id = excluded.project_id, \
               updated_at = excluded.updated_at",
        )
        .bind(app_id)
        .bind(owner_id)
        .bind(&record.project)
        .bind(&record.kind)
        .bind(&record.window)
        .bind(&record_id)
        .bind(value)
        .bind(record.sampled_at.as_deref())
        .bind(builder_ms)
        .bind(now_ms)
        .execute(&mut *tx)
        .await?;
        counts.mapped += 1;
    }
    if let Some(version) = persist_version {
        sqlx::query(
            "INSERT INTO noite_usage_cursor (id, cursor, updated_at, feed_version) \
             VALUES ('noite', NULL, ?1, ?2) \
             ON CONFLICT(id) DO UPDATE SET \
               updated_at = excluded.updated_at, \
               feed_version = COALESCE(?2, noite_usage_cursor.feed_version)",
        )
        .bind(now_ms)
        .bind(version)
        .execute(&mut *tx)
        .await?;
    } else {
        touch_checkpoint(&mut tx, now_ms).await?;
    }
    if let CursorWrite::Set(cursor) = cursor_write {
        sqlx::query("UPDATE noite_usage_cursor SET cursor = ?1 WHERE id = 'noite'")
            .bind(cursor)
            .execute(&mut *tx)
            .await?;
    }
    let first_window = records.first().map(|record| record.window.as_str());
    let last_window = records.last().map(|record| record.window.as_str());
    sqlx::query(
        "INSERT INTO noite_usage_page \
           (cursor_from, cursor_to, first_window, last_window, records, mapped, unknown, \
            ambiguous, feed_version, applied_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
    )
    .bind(cursor_from)
    .bind(match &cursor_write {
        CursorWrite::Set(cursor) => *cursor,
        CursorWrite::Keep => page.next_cursor.as_deref(),
    })
    .bind(first_window)
    .bind(last_window)
    .bind(records.len() as i64)
    .bind(counts.mapped as i64)
    .bind(counts.unknown_project as i64)
    .bind(counts.ambiguous_builds as i64)
    .bind(persist_version)
    .bind(now_ms)
    .execute(&mut *tx)
    .await?;
    let cutoff = iso(now_ms.saturating_sub(RETAIN_DAYS * 86_400_000));
    sqlx::query("DELETE FROM app_usage_record WHERE window < ?1")
        .bind(cutoff)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM noite_usage_page WHERE applied_at < ?1")
        .bind(now_ms.saturating_sub(RETAIN_DAYS * 86_400_000))
        .execute(&mut *tx)
        .await?;
    // Project-owner registry rows outlive their app by design (see the
    // attribution note in `apply_page`): a record delivered after the app
    // is gone still charges the last owner. Bound that retention to the
    // same horizon as the records it attributes. Live rows were refreshed
    // to `now_ms` by the upsert above, so anything older names a project
    // with no live app for a full retention window — past the feed's
    // lookback and tail, a late row could no longer land.
    sqlx::query("DELETE FROM noite_project_owner WHERE updated_at < ?1")
        .bind(now_ms.saturating_sub(RETAIN_DAYS * 86_400_000))
        .execute(&mut *tx)
        .await?;
    // The cutoff column needs no separate pruning: it lives on the
    // registry row pruned above, and once that row ages out its windows
    // are past every retained record anyway. Account deletion erases a
    // departed owner's records and registry row; nothing here retains
    // their id, and pre-cutoff windows of a transferred project are
    // skipped above rather than re-created.
    tx.commit().await?;
    Ok(counts)
}

async fn touch_checkpoint(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    now_ms: i64,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO noite_usage_cursor (id, cursor, updated_at) VALUES ('noite', NULL, ?1) \
         ON CONFLICT(id) DO UPDATE SET updated_at = excluded.updated_at",
    )
    .bind(now_ms)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn load_checkpoint(pool: &SqlitePool) -> anyhow::Result<Checkpoint> {
    let row: Option<Checkpoint> =
        sqlx::query_as("SELECT cursor, feed_version FROM noite_usage_cursor WHERE id = 'noite'")
            .fetch_optional(pool)
            .await?;
    Ok(row.unwrap_or_default())
}

/// Copy the current app owner into the project registry, moving the
/// owner-start cutoff when the owner changed. Called when a hosted
/// project is provisioned and inside the transfer transaction when an
/// app changes owner, so the cutoff and the move commit atomically and
/// pre-transfer windows are never charged to the new owner.
pub async fn sync_project_owner(
    pool: &SqlitePool,
    app_id: &str,
    now_ms: i64,
) -> anyhow::Result<()> {
    let mut conn = pool.acquire().await?;
    sync_project_owner_conn(&mut conn, app_id, now_ms, false)
        .await
        .map_err(Into::into)
}

/// `force_owner_start` is the transfer case: the cutoff must land at
/// `now_ms` even when this creates the registry row (no prior sweep
/// sync), because windows before the transfer belong to the departing
/// owner. Ordinary provision/refresh callers pass `false` and a first
/// sighting keeps cutoff 0.
pub async fn sync_project_owner_conn(
    conn: &mut sqlx::SqliteConnection,
    app_id: &str,
    now_ms: i64,
    force_owner_start: bool,
) -> Result<(), sqlx::Error> {
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT noite_project_id, owner_id FROM app \
         WHERE id = ?1 AND noite_project_id IS NOT NULL",
    )
    .bind(app_id)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some((project_id, owner_id)) = row {
        record_project_owner(
            conn,
            &project_id,
            app_id,
            &owner_id,
            now_ms,
            force_owner_start,
        )
        .await?;
    }
    Ok(())
}

/// A verified storage gauge for one app. `None` is genuinely unknown (no
/// sample, a stale sample, or a kind this consumer does not meter), never
/// zero. `d1_bytes` must carry a fresh `sampledAt`; `r2_bytes` must be the
/// current UTC hour's live measurement. Every other kind — including
/// `durable_bytes` — is refused so it can never stand in for D1.
pub async fn fresh_gauge(
    pool: &SqlitePool,
    app_id: &str,
    kind: &str,
    now_ms: i64,
) -> anyhow::Result<Option<GaugeSample>> {
    let row: Option<(i64, String, Option<String>)> = sqlx::query_as(
        "SELECT value, window, sampled_at FROM app_usage_record \
         WHERE app_id = ?1 AND kind = ?2 ORDER BY window DESC, updated_at DESC LIMIT 1",
    )
    .bind(app_id)
    .bind(kind)
    .fetch_optional(pool)
    .await?;
    let Some((value, window, sampled_at)) = row else {
        return Ok(None);
    };
    let fresh = match kind {
        "d1_bytes" => sampled_at
            .as_deref()
            .and_then(parse_ms)
            .is_some_and(|sampled| is_fresh(sampled, now_ms)),
        // Live at read time, windowed by the current hour: a previous-hour
        // row describes bytes that may already have changed.
        "r2_bytes" => window == hour_iso(now_ms),
        _ => false,
    };
    Ok(fresh.then(|| GaugeSample {
        value: value.max(0) as u64,
        window,
        sampled_at,
    }))
}

/// `now_ms` truncated to its UTC hour, matching Noite's R2 gauge window.
fn hour_iso(now_ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(now_ms)
        .unwrap_or_else(chrono::Utc::now)
        .format("%Y-%m-%dT%H:00:00Z")
        .to_string()
}

fn is_fresh(stamp_ms: i64, now_ms: i64) -> bool {
    // A stamp slightly in the future is tolerated (clock skew); anything
    // older than the bound is unknown.
    stamp_ms <= now_ms.saturating_add(300_000) && now_ms.saturating_sub(stamp_ms) <= FRESH_MS
}

/// Current period (`YYYY-MM`) request totals per owner from the hosted feed.
/// Keys are monotone window totals, so `SUM` across Windows can only grow as
/// new minutes arrive; a replay updates a key in place.
pub async fn requests_month_by_owner(
    pool: &SqlitePool,
    month: &str,
) -> anyhow::Result<HashMap<String, u64>> {
    let (start, end) = month_bounds(month);
    let rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT owner_id, COALESCE(SUM(value), 0) FROM app_usage_record \
         WHERE kind = 'requests' AND window >= ?1 AND window < ?2 \
         GROUP BY owner_id",
    )
    .bind(start)
    .bind(end)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(owner, total)| (owner, total.max(0) as u64))
        .collect())
}

/// Hosted build minutes `owner_id` burned on UTC `day` (`YYYY-MM-DD`),
/// summed over terminal `build_ms` attempts. Each attempt charges its
/// measured `builder_ms` when one was recorded — a measured `0` charges
/// `0` — and falls back to the wall-clock `value` when `builder_ms` is
/// absent (pre-v3 feed, pre-build reject, crashed run): unknown is never
/// silently zero, so unmeasured attempts overcharge queue/deploy time
/// rather than escaping the cap. The fallback is the accepted tradeoff
/// documented at the module top.
///
/// The day comes from the record's `window` (Noite's attempt minute, ISO
/// 8601 UTC), i.e. event time — not `updated_at`, which is when the sweep
/// landed the record. Owner is the owner stored on the record: windows
/// starting before the current owner's cutoff are skipped at ingestion
/// (see the module docs), so a transferred app's pre-transfer builds
/// never spend the heir's quota.
pub async fn build_ms_used_on_day(
    pool: &SqlitePool,
    owner_id: &str,
    day: &str,
) -> anyhow::Result<u64> {
    let total: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(CASE WHEN builder_ms IS NOT NULL \
             THEN MAX(builder_ms, 0) ELSE MAX(value, 0) END), 0) \
         FROM app_usage_record \
         WHERE kind = 'build_ms' AND owner_id = ?1 AND substr(window, 1, 10) = ?2",
    )
    .bind(owner_id)
    .bind(day)
    .fetch_one(pool)
    .await?;
    Ok(total.max(0) as u64)
}

/// `YYYY-MM` → first and exclusive next UTC month start.
fn month_bounds(month: &str) -> (String, String) {
    let start = chrono::NaiveDate::parse_from_str(&format!("{month}-01"), "%Y-%m-%d")
        .unwrap_or_else(|_| chrono::NaiveDate::from_ymd_opt(1970, 1, 1).expect("valid date"));
    let end = if start.month() == 12 {
        chrono::NaiveDate::from_ymd_opt(start.year() + 1, 1, 1)
    } else {
        chrono::NaiveDate::from_ymd_opt(start.year(), start.month() + 1, 1)
    }
    .unwrap_or(start);
    (iso_of_date(start), iso_of_date(end))
}

fn iso_of_date(date: chrono::NaiveDate) -> String {
    format!("{}T00:00:00Z", date.format("%Y-%m-%d"))
}

fn parse_ms(raw: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|stamp| stamp.timestamp_millis())
}

use chrono::Datelike as _;

fn iso(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .unwrap_or_else(chrono::Utc::now)
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string()
}

fn encode(value: &str) -> String {
    percent_encoding::utf8_percent_encode(value, percent_encoding::NON_ALPHANUMERIC).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn pool() -> (tempfile::TempDir, SqlitePool) {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("usage.sqlite"))
            .await
            .unwrap();
        (dir, pool)
    }

    async fn seed_hosted(pool: &SqlitePool) {
        sqlx::query(
            "INSERT INTO user (id, email, plan, lastActiveAt, createdAt, updatedAt) \
             VALUES ('u1','u1@example.com','free',0,0,0)",
        )
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO app (id, slug, owner_id, uid, port, internal_port, last_activity_at, \
             created_at, platform, noite_project_id) \
             VALUES ('a1','app','u1',1,10001,10002,0,0,'noite','hosted-a1')",
        )
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO app (id, slug, owner_id, uid, port, internal_port, last_activity_at, \
             created_at, platform) \
             VALUES ('n1','native','u1',2,10003,10004,0,0,'native')",
        )
        .execute(pool)
        .await
        .unwrap();
    }

    fn record(
        project: &str,
        kind: &str,
        window: &str,
        value: i64,
        id: Option<&str>,
    ) -> UsageRecord {
        UsageRecord {
            project: project.to_string(),
            kind: kind.to_string(),
            window: window.to_string(),
            value,
            record_id: id.map(str::to_string),
            sampled_at: None,
            builder_ms: None,
        }
    }

    fn page(records: Vec<UsageRecord>, version: Option<i64>) -> UsagePage {
        UsagePage {
            records,
            next_cursor: None,
            resume_cursor: None,
            feed_version: version,
        }
    }

    async fn apply(
        pool: &SqlitePool,
        records: &[UsageRecord],
        now: i64,
        version: i64,
        cursor: Option<&str>,
    ) -> Counts {
        apply_page(
            pool,
            &page(records.to_vec(), Some(version)),
            records,
            now,
            version,
            cursor.map_or(CursorWrite::Keep, |c| CursorWrite::Set(Some(c))),
            Some(version),
            None,
        )
        .await
        .unwrap()
    }

    async fn build_total(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar(
            "SELECT COALESCE(SUM(value),0) FROM app_usage_record WHERE kind = 'build_ms'",
        )
        .fetch_one(pool)
        .await
        .unwrap()
    }

    async fn attempt(pool: &SqlitePool, record_id: &str) -> (i64, Option<i64>) {
        sqlx::query_as("SELECT value, builder_ms FROM app_usage_record WHERE record_id = ?1")
            .bind(record_id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// `builderMs` rides a stable attempt: absent stays unknown, a measured
    /// zero is real, a replay may fill an unknown value, and the first
    /// measurement is immutable. The attempt's `value` keeps its wall-clock
    /// meaning and is never derived from or replaced by `builderMs`.
    #[tokio::test]
    async fn builder_measurement_is_optional_zero_is_real_and_first_wins() {
        let (_dir, pool) = pool().await;
        seed_hosted(&pool).await;
        let window = "2026-12-10T01:00:00Z";
        let id = "build_ms:deploy:d1";

        // A v2 attempt carries only the wall value; the measurement is
        // unknown, not zero.
        apply(
            &pool,
            &[record("hosted-a1", "build_ms", window, 500, Some(id))],
            1,
            2,
            None,
        )
        .await;
        assert_eq!(attempt(&pool, id).await, (500, None));

        // The first v3 replay fills the measurement beside the same value.
        let mut measured = record("hosted-a1", "build_ms", window, 500, Some(id));
        measured.builder_ms = Some(120);
        apply(&pool, &[measured], 2, 3, None).await;
        assert_eq!(attempt(&pool, id).await, (500, Some(120)));

        // An older feed or an absent field replay cannot erase it.
        apply(
            &pool,
            &[record("hosted-a1", "build_ms", window, 500, Some(id))],
            3,
            3,
            None,
        )
        .await;
        assert_eq!(attempt(&pool, id).await, (500, Some(120)));
        apply(
            &pool,
            &[record("hosted-a1", "build_ms", window, 500, Some(id))],
            4,
            2,
            None,
        )
        .await;
        assert_eq!(attempt(&pool, id).await, (500, Some(120)));

        // A measured sub-millisecond stage is a real 0, distinct from an
        // attempt with no measurement.
        let mut zero = record(
            "hosted-a1",
            "build_ms",
            window,
            100,
            Some("build_ms:build:b1"),
        );
        zero.builder_ms = Some(0);
        apply(
            &pool,
            &[
                zero,
                record(
                    "hosted-a1",
                    "build_ms",
                    window,
                    90,
                    Some("build_ms:build:b2"),
                ),
            ],
            4,
            3,
            None,
        )
        .await;
        assert_eq!(attempt(&pool, "build_ms:build:b1").await, (100, Some(0)));
        assert_eq!(
            attempt(&pool, "build_ms:build:b2").await,
            (90, None),
            "an absent measurement is unknown, not zero"
        );

        // A contradictory measurement keeps the immutable first value; the
        // wall value is untouched and sums stay exact.
        let mut contradiction = record("hosted-a1", "build_ms", window, 500, Some(id));
        contradiction.builder_ms = Some(999);
        apply(&pool, &[contradiction], 5, 3, None).await;
        assert_eq!(attempt(&pool, id).await, (500, Some(120)));
        assert_eq!(build_total(&pool).await, 690);
    }

    /// The admission sum: measured `builder_ms` wins (a measured `0`
    /// charges 0, not the wall value), absent falls back to the wall
    /// value, and the day is the record window's UTC date.
    #[tokio::test]
    async fn build_ms_used_on_day_charges_builder_else_wall_by_window_day() {
        let (_dir, pool) = pool().await;
        seed_hosted(&pool).await;
        let mut zero = record(
            "hosted-a1",
            "build_ms",
            "2026-12-10T01:00:00Z",
            500,
            Some("build_ms:build:z1"),
        );
        zero.builder_ms = Some(0);
        let mut measured = record(
            "hosted-a1",
            "build_ms",
            "2026-12-10T02:00:00Z",
            900,
            Some("build_ms:build:z2"),
        );
        measured.builder_ms = Some(120);
        apply(
            &pool,
            &[
                zero,
                measured,
                record(
                    "hosted-a1",
                    "build_ms",
                    "2026-12-10T03:00:00Z",
                    300,
                    Some("build_ms:build:z3"),
                ),
                record(
                    "hosted-a1",
                    "build_ms",
                    "2026-12-09T23:59:00Z",
                    700,
                    Some("build_ms:build:z4"),
                ),
            ],
            1,
            3,
            None,
        )
        .await;
        // 0 (measured) + 120 (measured) + 300 (wall fallback); the
        // 2026-12-09 attempt belongs to its own window day.
        assert_eq!(
            build_ms_used_on_day(&pool, "u1", "2026-12-10")
                .await
                .unwrap(),
            420
        );
        assert_eq!(
            build_ms_used_on_day(&pool, "u1", "2026-12-09")
                .await
                .unwrap(),
            700
        );
        assert_eq!(
            build_ms_used_on_day(&pool, "u1", "2026-12-11")
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            build_ms_used_on_day(&pool, "nobody", "2026-12-10")
                .await
                .unwrap(),
            0
        );
    }

    #[test]
    fn v3_builder_field_is_rejected_outside_a_stable_build_attempt() {
        let mut outside = page(
            vec![record(
                "hosted-a1",
                "requests",
                "2026-12-10T01:00:00Z",
                1,
                Some("requests:hosted-a1:2026-12-10T01:00:00Z"),
            )],
            Some(3),
        );
        outside.resume_cursor = Some("pos".to_string());
        outside.records[0].builder_ms = Some(5);
        assert!(
            validate_page(&outside, 3).is_err(),
            "builderMs outside build_ms"
        );

        let mut negative = page(
            vec![record(
                "hosted-a1",
                "build_ms",
                "2026-12-10T01:00:00Z",
                1,
                Some("build_ms:deploy:d1"),
            )],
            Some(3),
        );
        negative.resume_cursor = Some("pos".to_string());
        negative.records[0].builder_ms = Some(-1);
        assert!(validate_page(&negative, 3).is_err(), "negative builderMs");

        // The field is certified only by v3; v2/v1 pages carrying it are
        // malformed instead of being silently read as measurements.
        let mut v2 = negative.clone();
        v2.records[0].builder_ms = Some(0);
        assert!(validate_page(&v2, 2).is_err(), "builderMs before v3");
        assert!(validate_page(&v2, 1).is_err(), "builderMs without ids");

        // A measured zero on a v3 build attempt is valid.
        let mut zero = v2;
        zero.records[0].builder_ms = Some(0);
        assert!(validate_page(&zero, 3).is_ok());
    }

    #[test]
    fn capability_upgrades_replay_once_from_a_lookback() {
        assert!(needs_upgrade_replay(2, 1, true), "v1 -> v2");
        assert!(needs_upgrade_replay(3, 2, true), "v2 -> v3");
        assert!(needs_upgrade_replay(3, 0, true), "v1 -> v3");
        assert!(!needs_upgrade_replay(3, 3, true), "already v3");
        assert!(!needs_upgrade_replay(2, 2, true), "already v2");
        assert!(
            !needs_upgrade_replay(3, 2, false),
            "no committed cursor means no replay"
        );
        assert!(
            !needs_upgrade_replay(4, 3, true),
            "a newer unknown capability does not replay"
        );
    }

    /// A local `/api/v1/usage` stub: records every query string, answers the
    /// configured page for keyset requests and an empty page for `since`
    /// (tail) requests.
    async fn spawn_usage_stub(
        page: serde_json::Value,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let state_seen = seen.clone();
        let app = axum::Router::new().route(
            "/api/v1/usage",
            axum::routing::get(move |uri: axum::http::Uri| {
                let seen = state_seen.clone();
                let page = page.clone();
                async move {
                    let query = uri.query().unwrap_or_default().to_string();
                    let empty = query.contains("since=");
                    seen.lock().expect("queries").push(query);
                    if empty {
                        axum::Json(serde_json::json!({"feedVersion": 3, "records": []}))
                    } else {
                        axum::Json(page)
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind usage stub");
        let addr = listener.local_addr().expect("usage stub addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), seen)
    }

    fn replay_requests(queries: &[String]) -> usize {
        queries
            .iter()
            .filter(|query| !query.contains("cursor=") && !query.contains("since="))
            .count()
    }

    /// The first v3 page after a committed v2 cursor replays once from the
    /// source's default lookback, so an attempt already recorded by v2 picks
    /// up its measurement. The replay is one-time across ticks and neither
    /// the wall value nor the cursor is distorted.
    #[tokio::test]
    async fn v2_to_v3_replays_once_and_recovers_builder_measurements() {
        let (_dir, pool) = pool().await;
        seed_hosted(&pool).await;
        let window = "2026-12-10T01:00:00Z";
        let id = "build_ms:deploy:d1";
        apply(
            &pool,
            &[record("hosted-a1", "build_ms", window, 500, Some(id))],
            1,
            2,
            None,
        )
        .await;
        assert_eq!(attempt(&pool, id).await, (500, None));
        sqlx::query("UPDATE noite_usage_cursor SET cursor = 'v2-cursor' WHERE id = 'noite'")
            .execute(&pool)
            .await
            .unwrap();

        let page = serde_json::json!({
            "feedVersion": 3,
            "records": [{
                "project": "hosted-a1",
                "kind": "build_ms",
                "window": window,
                "value": 500,
                "recordId": id,
                "builderMs": 120
            }],
            "resumeCursor": "v3-cursor"
        });
        let (base, seen) = spawn_usage_stub(page).await;
        let noite = NoitePlatform::for_tests(&base);
        let counts = consume(&pool, Some(&noite), 5).await.unwrap();
        assert!(counts.records > 0);
        assert_eq!(attempt(&pool, id).await, (500, Some(120)));
        let checkpoint = load_checkpoint(&pool).await.unwrap();
        assert_eq!(checkpoint.cursor.as_deref(), Some("v3-cursor"));
        assert_eq!(checkpoint.feed_version, Some(3));

        let queries = seen.lock().expect("queries").clone();
        assert!(
            queries[0].contains("cursor=v2"),
            "the old committed cursor is tried first: {queries:?}"
        );
        assert_eq!(
            replay_requests(&queries),
            1,
            "exactly one cursor-less replay: {queries:?}"
        );
        assert!(
            queries[2].contains("since="),
            "the tail follows the replay: {queries:?}"
        );

        // The next tick starts at the new cursor and must not replay again;
        // the page is still at-least-once but the row is idempotent.
        let counts = consume(&pool, Some(&noite), 6).await.unwrap();
        assert!(counts.records > 0);
        assert_eq!(attempt(&pool, id).await, (500, Some(120)));
        assert_eq!(build_total(&pool).await, 500);
        assert_eq!(
            load_checkpoint(&pool).await.unwrap().cursor.as_deref(),
            Some("v3-cursor")
        );
        let queries = seen.lock().expect("queries").clone();
        assert_eq!(
            replay_requests(&queries),
            1,
            "no second capability replay: {queries:?}"
        );
    }

    /// An empty upgrade replay still persists the capability and keeps the
    /// old cursor; a crash/restart that reruns the empty page does not loop
    /// or invent rows.
    #[tokio::test]
    async fn empty_v3_replay_persists_capability_and_restart_does_not_replay() {
        let (_dir, pool) = pool().await;
        seed_hosted(&pool).await;
        sqlx::query(
            "INSERT INTO noite_usage_cursor (id, cursor, updated_at, feed_version) \
             VALUES ('noite', 'old-cursor', 0, 2)",
        )
        .execute(&pool)
        .await
        .unwrap();

        let empty = serde_json::json!({"feedVersion": 3, "records": []});
        let (base, seen) = spawn_usage_stub(empty).await;
        let noite = NoitePlatform::for_tests(&base);
        consume(&pool, Some(&noite), 10).await.unwrap();
        let checkpoint = load_checkpoint(&pool).await.unwrap();
        assert_eq!(checkpoint.cursor.as_deref(), Some("old-cursor"));
        assert_eq!(checkpoint.feed_version, Some(3));
        assert_eq!(replay_requests(&seen.lock().expect("queries")), 1);

        // Restart: the marker is now v3, so the same empty page is not
        // replayed and nothing is fabricated.
        consume(&pool, Some(&noite), 11).await.unwrap();
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM app_usage_record")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows, 0);
        let checkpoint = load_checkpoint(&pool).await.unwrap();
        assert_eq!(checkpoint.cursor.as_deref(), Some("old-cursor"));
        assert_eq!(checkpoint.feed_version, Some(3));
        assert_eq!(replay_requests(&seen.lock().expect("queries")), 1);
    }

    /// A page with a valid record and an invalid `builderMs` is refused
    /// whole: no record, page audit row or cursor checkpoint commits.
    #[tokio::test]
    async fn invalid_builder_field_commits_no_partial_page_or_cursor() {
        let (_dir, pool) = pool().await;
        seed_hosted(&pool).await;
        let page = serde_json::json!({
            "feedVersion": 3,
            "records": [
                {
                    "project": "hosted-a1",
                    "kind": "build_ms",
                    "window": "2026-12-10T01:00:00Z",
                    "value": 500,
                    "recordId": "build_ms:deploy:ok",
                    "builderMs": 120
                },
                {
                    "project": "hosted-a1",
                    "kind": "requests",
                    "window": "2026-12-10T01:00:00Z",
                    "value": 1,
                    "recordId": "requests:hosted-a1:2026-12-10T01:00:00Z",
                    "builderMs": 9
                }
            ],
            "resumeCursor": "bad-page"
        });
        let (base, _seen) = spawn_usage_stub(page).await;
        let noite = NoitePlatform::for_tests(&base);
        let err = consume(&pool, Some(&noite), 20).await.unwrap_err();
        assert!(err.to_string().contains("outside build_ms"), "{err}");
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM app_usage_record")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows, 0);
        let pages: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM noite_usage_page")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(pages, 0);
        let checkpoint = load_checkpoint(&pool).await.unwrap();
        assert_eq!(checkpoint.cursor, None);
        assert_eq!(checkpoint.feed_version, None);
    }

    #[tokio::test]
    async fn distinct_builds_in_one_minute_are_summed_exactly_once() {
        let (_dir, pool) = pool().await;
        seed_hosted(&pool).await;
        let window = "2026-12-10T01:00:00Z";
        let rows = vec![
            record(
                "hosted-a1",
                "build_ms",
                window,
                500,
                Some("build_ms:deploy:d1"),
            ),
            record(
                "hosted-a1",
                "build_ms",
                window,
                300,
                Some("build_ms:build:b1"),
            ),
        ];
        let counts = apply(&pool, &rows, 1, 2, None).await;
        assert_eq!(counts.mapped, 2);
        assert_eq!(build_total(&pool).await, 800);

        // A replayed page updates the same two rows: no double charge.
        apply(&pool, &rows, 2, 2, None).await;
        assert_eq!(build_total(&pool).await, 800);
    }

    #[tokio::test]
    async fn v1_build_rows_are_ambiguous_and_never_billed() {
        let (_dir, pool) = pool().await;
        seed_hosted(&pool).await;
        let rows = vec![
            record("hosted-a1", "build_ms", "2026-12-10T01:00:00Z", 700, None),
            record("hosted-a1", "requests", "2026-12-10T01:00:00Z", 10, None),
        ];
        let counts = apply(&pool, &rows, 1, 1, None).await;
        assert_eq!(counts.ambiguous_builds, 1);
        assert_eq!(build_total(&pool).await, 0);
        assert_eq!(counts.mapped, 1, "requests are still accounted");
    }

    #[tokio::test]
    async fn final_page_resume_cursor_advances_past_the_last_build() {
        let (_dir, pool) = pool().await;
        seed_hosted(&pool).await;
        let mut last = page(
            vec![record(
                "hosted-a1",
                "build_ms",
                "2026-12-10T01:00:00Z",
                500,
                Some("build_ms:deploy:d1"),
            )],
            Some(2),
        );
        last.resume_cursor = Some("2026-12-10T01:00:00Z|hosted-a1|build_ms|t|d1".to_string());
        assert!(last.next_cursor.is_none(), "final page has no nextCursor");
        let advance = page_advance(&last, 2).unwrap();
        assert_eq!(advance.as_deref(), last.resume_cursor.as_deref());
        apply_page(
            &pool,
            &last,
            &last.records,
            1,
            2,
            CursorWrite::Set(advance.as_deref()),
            Some(2),
            None,
        )
        .await
        .unwrap();
        let checkpoint = load_checkpoint(&pool).await.unwrap();
        assert_eq!(checkpoint.cursor, last.resume_cursor);
        // Replaying the final page (a crash before the ack was durable in
        // the caller's mind) is still exactly once.
        apply(&pool, &last.records, 2, 2, None).await;
        assert_eq!(build_total(&pool).await, 500);
    }

    #[test]
    fn v2_page_without_resume_cursor_is_rejected_not_synthesized() {
        let mut missing = page(
            vec![record(
                "hosted-a1",
                "build_ms",
                "2026-12-10T01:00:00Z",
                1,
                Some("build_ms:deploy:d1"),
            )],
            Some(2),
        );
        missing.next_cursor = Some("has-more".to_string());
        assert!(page_advance(&missing, 2).is_err());
        // v1 keeps the server's nextCursor, or nothing.
        assert_eq!(
            page_advance(&missing, 1).unwrap().as_deref(),
            Some("has-more")
        );
        let mut final_v1 = missing.clone();
        final_v1.next_cursor = None;
        assert_eq!(page_advance(&final_v1, 1).unwrap(), None);
    }

    #[test]
    fn malformed_v2_pages_are_rejected_whole() {
        let mut without_id = page(
            vec![record(
                "hosted-a1",
                "build_ms",
                "2026-12-10T01:00:00Z",
                1,
                None,
            )],
            Some(2),
        );
        without_id.resume_cursor = Some("pos".to_string());
        assert!(validate_page(&without_id, 2).is_err());

        let mut bad_build_id = page(
            vec![record(
                "hosted-a1",
                "build_ms",
                "2026-12-10T01:00:00Z",
                1,
                Some("attempt-1"),
            )],
            Some(2),
        );
        bad_build_id.resume_cursor = Some("pos".to_string());
        assert!(validate_page(&bad_build_id, 2).is_err());

        let mut negative = page(
            vec![record(
                "hosted-a1",
                "requests",
                "2026-12-10T01:00:00Z",
                -1,
                Some("requests:hosted-a1:2026-12-10T01:00:00Z"),
            )],
            Some(2),
        );
        negative.resume_cursor = Some("pos".to_string());
        assert!(validate_page(&negative, 2).is_err());

        let mut no_resume = page(
            vec![record(
                "hosted-a1",
                "requests",
                "2026-12-10T01:00:00Z",
                1,
                Some("requests:hosted-a1:2026-12-10T01:00:00Z"),
            )],
            Some(2),
        );
        assert!(validate_page(&no_resume, 2).is_err());
        no_resume.resume_cursor = Some("pos".to_string());
        assert!(validate_page(&no_resume, 2).is_ok());
        // v1 pages keep their lenient shape.
        assert!(validate_page(&without_id, 1).is_ok());
    }

    #[tokio::test]
    async fn late_build_behind_the_cursor_is_applied_by_the_tail() {
        let (_dir, pool) = pool().await;
        seed_hosted(&pool).await;
        // Main sweep already passed this minute.
        apply(
            &pool,
            &[record(
                "hosted-a1",
                "build_ms",
                "2026-12-10T02:00:00Z",
                400,
                Some("build_ms:deploy:late1"),
            )],
            1,
            2,
            Some("2026-12-10T02:00:00Z|hosted-a1|build_ms|t|late1"),
        )
        .await;
        // Tail re-reads the last hours with no cursor; the earlier minute
        // still lands exactly once.
        apply_page(
            &pool,
            &page(vec![], Some(2)),
            &[record(
                "hosted-a1",
                "build_ms",
                "2026-12-10T01:00:00Z",
                250,
                Some("build_ms:deploy:late1"),
            )],
            2,
            2,
            CursorWrite::Keep,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(build_total(&pool).await, 650);
        let checkpoint = load_checkpoint(&pool).await.unwrap();
        assert_eq!(
            checkpoint.cursor.as_deref(),
            Some("2026-12-10T02:00:00Z|hosted-a1|build_ms|t|late1"),
            "the tail never moves the keyset cursor"
        );
    }

    #[tokio::test]
    async fn only_hosted_projects_are_mapped_and_unknown_projects_are_skipped() {
        let (_dir, pool) = pool().await;
        seed_hosted(&pool).await;
        let rows = vec![
            record("hosted-a1", "requests", "2026-12-10T01:00:00Z", 5, None),
            // The native app shares the owner but no feed project.
            record("native", "requests", "2026-12-10T01:00:00Z", 9, None),
            record("foreign", "requests", "2026-12-10T01:00:00Z", 7, None),
        ];
        let counts = apply(&pool, &rows, 1, 2, None).await;
        assert_eq!(counts.mapped, 1);
        assert_eq!(counts.unknown_project, 2);
        let total: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(value),0) FROM app_usage_record WHERE kind = 'requests'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(total, 5);
    }

    #[tokio::test]
    async fn request_totals_are_monotone_window_sums_for_the_current_period() {
        let (_dir, pool) = pool().await;
        seed_hosted(&pool).await;
        apply(
            &pool,
            &[
                record("hosted-a1", "requests", "2026-12-01T00:00:00Z", 10, None),
                record("hosted-a1", "requests", "2026-12-01T00:01:00Z", 5, None),
                record("hosted-a1", "requests", "2026-11-30T23:59:00Z", 99, None),
            ],
            1,
            2,
            None,
        )
        .await;
        // A replay with a larger observation for an existing minute must not
        // double count; it replaces the window total.
        apply(
            &pool,
            &[record(
                "hosted-a1",
                "requests",
                "2026-12-01T00:01:00Z",
                7,
                None,
            )],
            2,
            2,
            None,
        )
        .await;
        let totals = requests_month_by_owner(&pool, "2026-12").await.unwrap();
        assert_eq!(totals.get("u1"), Some(&17));
        let december = &totals["u1"];
        apply(
            &pool,
            &[record(
                "hosted-a1",
                "requests",
                "2026-12-01T00:02:00Z",
                3,
                None,
            )],
            3,
            2,
            None,
        )
        .await;
        let later = requests_month_by_owner(&pool, "2026-12").await.unwrap();
        assert!(
            *later.get("u1").unwrap() >= *december,
            "window sums never regress"
        );
        assert_eq!(later.get("u1"), Some(&20));
    }

    #[tokio::test]
    async fn old_windows_are_pruned_but_the_current_period_stays() {
        let (_dir, pool) = pool().await;
        seed_hosted(&pool).await;
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-10T12:00:00Z")
            .unwrap()
            .timestamp_millis();
        apply(
            &pool,
            &[
                record("hosted-a1", "requests", "2026-10-01T00:00:00Z", 1, None),
                record("hosted-a1", "requests", "2026-12-10T11:00:00Z", 2, None),
            ],
            now,
            2,
            None,
        )
        .await;
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM app_usage_record")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn gauges_are_fresh_or_unknown_and_durable_is_not_d1() {
        let (_dir, pool) = pool().await;
        seed_hosted(&pool).await;
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-10T12:00:00Z")
            .unwrap()
            .timestamp_millis();
        // R2 is windowed: the current hour is fresh, an old hour is unknown.
        apply(
            &pool,
            &[record(
                "hosted-a1",
                "r2_bytes",
                "2026-12-10T12:00:00Z",
                100,
                None,
            )],
            now,
            2,
            None,
        )
        .await;
        assert_eq!(
            fresh_gauge(&pool, "a1", "r2_bytes", now)
                .await
                .unwrap()
                .map(|g| g.value),
            Some(100)
        );
        assert_eq!(
            fresh_gauge(&pool, "a1", "r2_bytes", now + 3 * 3_600_000)
                .await
                .unwrap(),
            None
        );
        // D1 needs a fresh `sampledAt`; without one it is unknown.
        apply(
            &pool,
            &[record(
                "hosted-a1",
                "d1_bytes",
                "2026-12-10T12:00:00Z",
                420,
                None,
            )],
            now,
            2,
            None,
        )
        .await;
        // The insert above wrote no sampledAt, so the gauge is unknown.
        assert_eq!(
            fresh_gauge(&pool, "a1", "d1_bytes", now).await.unwrap(),
            None
        );
        let mut sampled = record("hosted-a1", "d1_bytes", "2026-12-10T12:00:00Z", 420, None);
        sampled.sampled_at = Some("2026-12-10T12:00:00Z".to_string());
        apply_page(
            &pool,
            &page(vec![], Some(2)),
            &[sampled],
            now,
            2,
            CursorWrite::Keep,
            Some(2),
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            fresh_gauge(&pool, "a1", "d1_bytes", now)
                .await
                .unwrap()
                .map(|g| g.value),
            Some(420)
        );
        // durable_bytes never stands in for D1: reading it as D1 leaves D1
        // unknown even though the durable row exists.
        sqlx::query(
            "INSERT INTO app_usage_record \
             (app_id, owner_id, project_id, kind, window, record_id, value, updated_at) \
             VALUES ('a1','u1','hosted-a1','durable_bytes','2026-12-10T12:00:00Z', \
                     'durable_bytes:hosted-a1:2026-12-10T12:00:00Z', 999, ?1)",
        )
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
        assert!(
            fresh_gauge(&pool, "a1", "d1_bytes", now)
                .await
                .unwrap()
                .is_some(),
            "the D1 meter is the d1_bytes row, not durable_bytes"
        );

        // An unstamped replacement makes the D1 sample unknown; it must not
        // inherit the earlier fresh timestamp.
        let mut unstamped = record("hosted-a1", "d1_bytes", "2026-12-10T12:00:00Z", 999, None);
        unstamped.sampled_at = None;
        apply_page(
            &pool,
            &page(vec![], Some(2)),
            &[unstamped],
            now,
            2,
            CursorWrite::Keep,
            Some(2),
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            fresh_gauge(&pool, "a1", "d1_bytes", now).await.unwrap(),
            None,
            "an unstamped sample is not freshened by the old timestamp"
        );

        // R2 evidence must be the current hour, not merely within 2 h.
        sqlx::query("DELETE FROM app_usage_record WHERE app_id = 'a1' AND kind = 'r2_bytes'")
            .execute(&pool)
            .await
            .unwrap();
        let previous_hour = hour_iso(now - 3_600_000);
        sqlx::query(
            "INSERT INTO app_usage_record \
             (app_id, owner_id, project_id, kind, window, record_id, value, updated_at) \
             VALUES ('a1','u1','hosted-a1','r2_bytes',?1, \
                     'r2_bytes:hosted-a1:' || ?1, 50, ?2)",
        )
        .bind(&previous_hour)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(
            fresh_gauge(&pool, "a1", "r2_bytes", now).await.unwrap(),
            None,
            "a previous-hour R2 row is not current evidence"
        );
    }

    #[tokio::test]
    async fn late_record_for_a_deleted_project_uses_the_registry_owner() {
        let (_dir, pool) = pool().await;
        seed_hosted(&pool).await;
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-10T12:00:00Z")
            .unwrap()
            .timestamp_millis();
        // A sweep while the app still exists registers its project owner.
        apply_page(
            &pool,
            &page(vec![], Some(2)),
            &[],
            now,
            2,
            CursorWrite::Keep,
            Some(2),
            None,
        )
        .await
        .unwrap();
        sqlx::query("DELETE FROM app WHERE id = 'a1'")
            .execute(&pool)
            .await
            .unwrap();
        // A record completed before deletion but delivered afterwards still
        // lands on the last known owner instead of becoming unmapped.
        let counts = apply(
            &pool,
            &[record(
                "hosted-a1",
                "requests",
                "2026-12-10T11:00:00Z",
                7,
                None,
            )],
            now,
            2,
            None,
        )
        .await;
        assert_eq!(counts.mapped, 1);
        assert_eq!(counts.unknown_project, 0);
        let totals = requests_month_by_owner(&pool, "2026-12").await.unwrap();
        assert_eq!(totals.get("u1"), Some(&7));
    }

    #[tokio::test]
    async fn deleting_an_app_does_not_refund_consumed_usage() {
        let (_dir, pool) = pool().await;
        seed_hosted(&pool).await;
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-10T12:00:00Z")
            .unwrap()
            .timestamp_millis();
        apply_page(
            &pool,
            &page(vec![], Some(2)),
            &[
                record(
                    "hosted-a1",
                    "build_ms",
                    "2026-12-10T11:00:00Z",
                    600_000,
                    Some("build_ms:deploy:d1"),
                ),
                record("hosted-a1", "requests", "2026-12-10T11:00:00Z", 42, None),
            ],
            now,
            2,
            CursorWrite::Keep,
            Some(2),
            None,
        )
        .await
        .unwrap();
        sqlx::query("DELETE FROM app WHERE id = 'a1'")
            .execute(&pool)
            .await
            .unwrap();
        let (owner, build_ms): (String, i64) = sqlx::query_as(
            "SELECT owner_id, COALESCE(SUM(value), 0) FROM app_usage_record \
             WHERE kind = 'build_ms' GROUP BY owner_id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(owner, "u1");
        assert_eq!(build_ms, 600_000);
        let totals = requests_month_by_owner(&pool, "2026-12").await.unwrap();
        assert_eq!(totals.get("u1"), Some(&42));
    }

    /// The registry row deliberately outlives its app (a late record must
    /// still charge the last owner), but only within the retention
    /// horizon: a row stale past `RETAIN_DAYS` is pruned by the next page,
    /// a fresh orphan is kept, and a live row is refreshed before the
    /// prune so it is never collected from under its app.
    #[tokio::test]
    async fn stale_project_owner_rows_are_pruned_after_the_retention_window() {
        let (_dir, pool) = pool().await;
        seed_hosted(&pool).await;
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-10T12:00:00Z")
            .unwrap()
            .timestamp_millis();
        let day_ms = 86_400_000;
        // Register the owner with an old stamp, then prove a live page
        // refreshes it instead of pruning it.
        apply(&pool, &[], now - 40 * day_ms, 2, None).await;
        apply(&pool, &[], now, 2, None).await;
        let live_stamp: i64 = sqlx::query_scalar(
            "SELECT updated_at FROM noite_project_owner WHERE project_id = 'hosted-a1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(live_stamp, now, "live rows refresh before the prune");
        // The app goes away: its (fresh) registry row must survive so a
        // late record can still be attributed. Stale and fresh synthetic
        // orphans bracket the retention horizon.
        sqlx::query("DELETE FROM app WHERE id = 'a1'")
            .execute(&pool)
            .await
            .unwrap();
        for (project, stamp) in [
            ("hosted-stale", now - 40 * day_ms),
            ("hosted-fresh", now - day_ms),
        ] {
            sqlx::query(
                "INSERT INTO noite_project_owner (project_id, app_id, owner_id, updated_at) \
                 VALUES (?1, 'gone', 'u1', ?2)",
            )
            .bind(project)
            .bind(stamp)
            .execute(&pool)
            .await
            .unwrap();
        }
        apply(&pool, &[], now, 2, None).await;
        let remaining: Vec<String> =
            sqlx::query_scalar("SELECT project_id FROM noite_project_owner ORDER BY project_id")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(remaining, ["hosted-a1", "hosted-fresh"]);
    }

    fn at(s: &str) -> i64 {
        chrono::DateTime::parse_from_rfc3339(s)
            .unwrap()
            .timestamp_millis()
    }

    /// Move `app_id` to `to` exactly as the transfer transaction does: the
    /// row update plus the in-transaction owner sync at `at_ms`.
    async fn transfer(pool: &SqlitePool, app_id: &str, to: &str, at_ms: i64) {
        sqlx::query(
            "INSERT INTO user (id, email, plan, lastActiveAt, createdAt, updatedAt) \
             VALUES (?1, ?1 || '@example.com', 'free', 0, 0, 0) \
             ON CONFLICT(id) DO NOTHING",
        )
        .bind(to)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query("UPDATE app SET owner_id = ?1 WHERE id = ?2")
            .bind(to)
            .bind(app_id)
            .execute(pool)
            .await
            .unwrap();
        let mut conn = pool.acquire().await.unwrap();
        sync_project_owner_conn(&mut conn, app_id, at_ms, true)
            .await
            .unwrap();
    }

    async fn stored_owner(pool: &SqlitePool, record_id: &str) -> Option<String> {
        sqlx::query_scalar("SELECT owner_id FROM app_usage_record WHERE record_id = ?1")
            .bind(record_id)
            .fetch_optional(pool)
            .await
            .unwrap()
    }

    /// A build completed before the transfer but delivered after it is
    /// skipped: it must not spend the heir's quota (and no departed owner
    /// is retained to charge instead). Work at or after the cutoff —
    /// including a window starting exactly at it — charges the heir.
    #[tokio::test]
    async fn delayed_record_after_transfer_is_skipped_not_charged_to_the_heir() {
        let (_dir, pool) = pool().await;
        seed_hosted(&pool).await;
        apply(&pool, &[], at("2026-12-10T10:00:00Z"), 3, None).await;
        transfer(&pool, "a1", "u2", at("2026-12-10T12:00:00Z")).await;

        // Completed 11:00 under u1, delivered 13:00 after the transfer.
        let counts = apply(
            &pool,
            &[record(
                "hosted-a1",
                "build_ms",
                "2026-12-10T11:00:00Z",
                600_000,
                Some("build_ms:deploy:pre"),
            )],
            at("2026-12-10T13:00:00Z"),
            3,
            None,
        )
        .await;
        assert_eq!(counts.before_owner_start, 1);
        assert_eq!(counts.mapped, 0);
        assert_eq!(stored_owner(&pool, "build_ms:deploy:pre").await, None);

        // A window starting exactly at the cutoff is the heir's; after it
        // likewise.
        apply(
            &pool,
            &[
                record(
                    "hosted-a1",
                    "build_ms",
                    "2026-12-10T12:00:00Z",
                    1,
                    Some("build_ms:deploy:edge"),
                ),
                record(
                    "hosted-a1",
                    "build_ms",
                    "2026-12-10T12:30:00Z",
                    300_000,
                    Some("build_ms:deploy:post"),
                ),
            ],
            at("2026-12-10T13:00:00Z"),
            3,
            None,
        )
        .await;
        assert_eq!(
            stored_owner(&pool, "build_ms:deploy:edge").await.as_deref(),
            Some("u2")
        );
        assert_eq!(
            build_ms_used_on_day(&pool, "u1", "2026-12-10")
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            build_ms_used_on_day(&pool, "u2", "2026-12-10")
                .await
                .unwrap(),
            300_001
        );

        // Sweeps under the same owner never move the cutoff.
        apply(&pool, &[], at("2026-12-10T14:00:00Z"), 3, None).await;
        let since: i64 = sqlx::query_scalar(
            "SELECT owner_since_ms FROM noite_project_owner \
             WHERE project_id = 'hosted-a1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(since, at("2026-12-10T12:00:00Z"));
    }

    /// Account deletion erases the departing owner's charged rows. A
    /// replay (or a first delivery that was merely delayed) afterwards
    /// must not re-create them under the heir: pre-cutoff windows are
    /// skipped, and nothing retains the departed owner's id.
    #[tokio::test]
    async fn replay_after_departing_owner_erasure_is_not_recreated_under_the_heir() {
        let (_dir, pool) = pool().await;
        seed_hosted(&pool).await;
        apply(&pool, &[], at("2026-12-10T10:00:00Z"), 3, None).await;
        apply(
            &pool,
            &[record(
                "hosted-a1",
                "build_ms",
                "2026-12-10T11:00:00Z",
                600_000,
                Some("build_ms:deploy:pre"),
            )],
            at("2026-12-10T11:30:00Z"),
            3,
            None,
        )
        .await;
        assert_eq!(
            stored_owner(&pool, "build_ms:deploy:pre").await.as_deref(),
            Some("u1")
        );

        transfer(&pool, "a1", "u2", at("2026-12-10T12:00:00Z")).await;
        // The erasure `delete_account` performs for the departing owner.
        sqlx::query("DELETE FROM app_usage_record WHERE owner_id = 'u1'")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM noite_project_owner WHERE owner_id = 'u1'")
            .execute(&pool)
            .await
            .unwrap();
        // The departing owner's remaining (native) app deletes with the
        // account, as in `delete_account`, leaving nothing owned behind.
        sqlx::query("DELETE FROM app WHERE id = 'n1'")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM user WHERE id = 'u1'")
            .execute(&pool)
            .await
            .unwrap();

        // Replay of the erased record and first delivery of a delayed
        // pre-transfer attempt: both skipped, neither re-created.
        let counts = apply(
            &pool,
            &[
                record(
                    "hosted-a1",
                    "build_ms",
                    "2026-12-10T11:00:00Z",
                    600_000,
                    Some("build_ms:deploy:pre"),
                ),
                record(
                    "hosted-a1",
                    "build_ms",
                    "2026-12-10T11:45:00Z",
                    120_000,
                    Some("build_ms:deploy:late"),
                ),
            ],
            at("2026-12-10T13:00:00Z"),
            3,
            None,
        )
        .await;
        assert_eq!(counts.before_owner_start, 2);
        assert_eq!(stored_owner(&pool, "build_ms:deploy:pre").await, None);
        assert_eq!(stored_owner(&pool, "build_ms:deploy:late").await, None);
        assert_eq!(
            build_ms_used_on_day(&pool, "u2", "2026-12-10")
                .await
                .unwrap(),
            0,
            "the heir never inherits the departing owner's charges"
        );
    }

    /// Current data survives a transfer: a row still stored at replay time
    /// keeps its owner and value (the post-transfer replay updates it in
    /// place; the upsert never rewrites `owner_id`).
    #[tokio::test]
    async fn already_charged_record_keeps_its_owner_on_replay_after_transfer() {
        let (_dir, pool) = pool().await;
        seed_hosted(&pool).await;
        let pre = record(
            "hosted-a1",
            "build_ms",
            "2026-12-10T11:00:00Z",
            600_000,
            Some("build_ms:deploy:pre"),
        );
        apply(
            &pool,
            std::slice::from_ref(&pre),
            at("2026-12-10T11:30:00Z"),
            3,
            None,
        )
        .await;
        transfer(&pool, "a1", "u2", at("2026-12-10T12:00:00Z")).await;
        apply(&pool, &[pre], at("2026-12-10T13:00:00Z"), 3, None).await;
        assert_eq!(
            stored_owner(&pool, "build_ms:deploy:pre").await.as_deref(),
            Some("u1")
        );
        assert_eq!(
            build_ms_used_on_day(&pool, "u1", "2026-12-10")
                .await
                .unwrap(),
            600_000
        );
        assert_eq!(
            build_ms_used_on_day(&pool, "u2", "2026-12-10")
                .await
                .unwrap(),
            0
        );
        assert_eq!(build_total(&pool).await, 600_000, "not double-counted");
    }

    /// The cutoff covers every kind, gauges included: a `d1_bytes` sample
    /// taken before the transfer must not freeze the heir's gauge, and a
    /// transfer inside a minute attributes that whole minute by its
    /// start (skipped), the next minute by its start (heir's).
    #[tokio::test]
    async fn pre_cutoff_gauge_and_same_minute_windows_are_skipped() {
        let (_dir, pool) = pool().await;
        seed_hosted(&pool).await;
        apply(&pool, &[], at("2026-12-10T10:00:00Z"), 3, None).await;
        // Transfer mid-minute: 12:00:30.500.
        transfer(&pool, "a1", "u2", at("2026-12-10T12:00:00.500Z")).await;
        let mut gauge = record("hosted-a1", "d1_bytes", "2026-12-10T11:00:00Z", 999, None);
        gauge.sampled_at = Some("2026-12-10T11:30:00Z".into());
        let counts = apply(
            &pool,
            &[
                gauge,
                record("hosted-a1", "requests", "2026-12-10T12:00:00Z", 5, None),
                record("hosted-a1", "requests", "2026-12-10T12:01:00Z", 7, None),
            ],
            at("2026-12-10T13:00:00Z"),
            3,
            None,
        )
        .await;
        assert_eq!(counts.before_owner_start, 2);
        let gauges: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM app_usage_record WHERE kind = 'd1_bytes'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(gauges, 0, "pre-transfer sample does not freeze the heir");
        let totals = requests_month_by_owner(&pool, "2026-12").await.unwrap();
        assert_eq!(totals.get("u2"), Some(&7));
        assert!(!totals.contains_key("u1"));
    }

    /// Ordinary first sighting (provisioning / first sweep refresh) keeps
    /// the cutoff at 0: work completed before that first refresh, while
    /// the same owner held the app throughout, is still charged.
    #[tokio::test]
    async fn ordinary_first_refresh_keeps_the_cutoff_at_zero() {
        let (_dir, pool) = pool().await;
        seed_hosted(&pool).await;
        apply(
            &pool,
            &[record(
                "hosted-a1",
                "build_ms",
                "2026-12-10T09:00:00Z",
                600_000,
                Some("build_ms:deploy:early"),
            )],
            at("2026-12-10T10:00:00Z"),
            3,
            None,
        )
        .await;
        assert_eq!(
            stored_owner(&pool, "build_ms:deploy:early")
                .await
                .as_deref(),
            Some("u1")
        );
        let since: i64 = sqlx::query_scalar(
            "SELECT owner_since_ms FROM noite_project_owner \
             WHERE project_id = 'hosted-a1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(since, 0);
    }

    /// A transfer whose project has no registry row yet (provisioned,
    /// crashed before the first sweep sync) still forces the cutoff to
    /// the transfer instant on INSERT — pre-transfer windows must not
    /// land on the heir just because the registry was absent.
    #[tokio::test]
    async fn transfer_without_a_registry_row_forces_the_cutoff() {
        let (_dir, pool) = pool().await;
        seed_hosted(&pool).await;
        // No sweep ran: no registry row exists for hosted-a1.
        transfer(&pool, "a1", "u2", at("2026-12-10T12:00:00Z")).await;
        let (owner, since): (String, i64) = sqlx::query_as(
            "SELECT owner_id, owner_since_ms FROM noite_project_owner \
             WHERE project_id = 'hosted-a1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!((owner.as_str(), since), ("u2", at("2026-12-10T12:00:00Z")));

        let counts = apply(
            &pool,
            &[
                record(
                    "hosted-a1",
                    "build_ms",
                    "2026-12-10T11:00:00Z",
                    600_000,
                    Some("build_ms:deploy:pre"),
                ),
                record(
                    "hosted-a1",
                    "build_ms",
                    "2026-12-10T12:30:00Z",
                    300_000,
                    Some("build_ms:deploy:post"),
                ),
            ],
            at("2026-12-10T13:00:00Z"),
            3,
            None,
        )
        .await;
        assert_eq!(counts.before_owner_start, 1);
        assert_eq!(stored_owner(&pool, "build_ms:deploy:pre").await, None);
        assert_eq!(
            stored_owner(&pool, "build_ms:deploy:post").await.as_deref(),
            Some("u2")
        );
    }

    #[test]
    fn backoff_cap_doubles_to_a_thirty_minute_ceiling() {
        assert_eq!(backoff_cap_ms(0), 30_000);
        assert_eq!(backoff_cap_ms(1), 30_000);
        assert_eq!(backoff_cap_ms(2), 60_000);
        assert_eq!(backoff_cap_ms(3), 120_000);
        assert_eq!(backoff_cap_ms(6), 960_000);
        assert_eq!(backoff_cap_ms(7), 1_800_000);
        assert_eq!(backoff_cap_ms(100), 1_800_000);
    }

    #[test]
    fn feed_backoff_skips_then_recovers() {
        let mut backoff = FeedBackoff::default();
        assert!(!backoff.should_wait(1_000));
        backoff.record_err(1_000, 30_000);
        assert_eq!(backoff.failures(), 1);
        assert!(backoff.should_wait(1_000 + 29_999));
        assert!(!backoff.should_wait(1_000 + 30_000));
        backoff.record_ok();
        assert_eq!(backoff.failures(), 0);
        assert!(!backoff.should_wait(1_000 + 30_000));
        // Jitter clamps to the cap: a wild draw cannot hold the feed
        // for longer than the failure count earns.
        backoff.record_err(5_000, i64::MAX);
        assert!(backoff.should_wait(5_000 + 29_999));
        assert!(!backoff.should_wait(5_000 + 30_000));
    }

    #[test]
    fn cursor_window_anchors_server_cursors_only() {
        assert_eq!(
            cursor_window("2026-12-10T00:00:00Z|hosted-a1|requests").as_deref(),
            Some("2026-12-10T00:00:00Z")
        );
        assert_eq!(
            cursor_window(
                "2026-12-10T00:00:00Z|hosted-a1|build_ms|2026-12-10T00:05:00Z|build_ms:deploy:x"
            )
            .as_deref(),
            Some("2026-12-10T00:00:00Z")
        );
        assert_eq!(cursor_window("v2-cursor"), None);
        assert_eq!(cursor_window("not-a-date|hosted-a1|requests"), None);
        assert_eq!(cursor_window(""), None);
    }

    #[tokio::test]
    async fn last_applied_ms_tracks_success_only() {
        let (_dir, pool) = pool().await;
        seed_hosted(&pool).await;
        assert_eq!(last_applied_ms(&pool).await, None);
        apply(&pool, &[], 42, 3, None).await;
        assert_eq!(last_applied_ms(&pool).await, Some(42));
    }

    /// A scripted `/api/v1/usage` stub with Noite-like range semantics: it
    /// serves `statuses` head-first (a scripted refusal, then success) and
    /// filters `records` to windows at or after `max(since, cursor window)`
    /// and strictly past the cursor key, defaulting an absent `since` to
    /// the last 24 h exactly like Noite.
    async fn spawn_scripted_usage_stub(
        statuses: Vec<u16>,
        records: Vec<serde_json::Value>,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use axum::response::IntoResponse as _;
        use std::collections::VecDeque;
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let pending = std::sync::Arc::new(std::sync::Mutex::new(VecDeque::from(statuses)));
        let app = axum::Router::new().route(
            "/api/v1/usage",
            axum::routing::get({
                let seen = seen.clone();
                let pending = pending.clone();
                move |uri: axum::http::Uri| {
                    let seen = seen.clone();
                    let pending = pending.clone();
                    let records = records.clone();
                    async move {
                        let raw = uri.query().unwrap_or_default().to_string();
                        seen.lock().expect("queries").push(raw.clone());
                        let status = pending.lock().expect("statuses").pop_front().unwrap_or(200);
                        if status != 200 {
                            return (
                                axum::http::StatusCode::from_u16(status)
                                    .unwrap_or(axum::http::StatusCode::BAD_GATEWAY),
                                axum::Json(serde_json::json!({
                                    "code": "upstream_timeout",
                                    "message": "stub: scripted refusal",
                                })),
                            )
                                .into_response();
                        }
                        let query: std::collections::HashMap<String, String> = raw
                            .split('&')
                            .filter(|pair| !pair.is_empty())
                            .filter_map(|pair| {
                                let (k, v) = pair.split_once('=')?;
                                let v = percent_encoding::percent_decode_str(v)
                                    .decode_utf8()
                                    .ok()?
                                    .into_owned();
                                Some((k.to_string(), v))
                            })
                            .collect();
                        let day_ago = (chrono::Utc::now() - chrono::Duration::hours(24))
                            .format("%Y-%m-%dT%H:%M:%SZ")
                            .to_string();
                        let since = query.get("since").cloned().unwrap_or(day_ago);
                        let (floor, triple): (String, (String, String, String, String)) =
                            match query.get("cursor") {
                                Some(cursor) => {
                                    let mut parts = cursor.split('|');
                                    let w = parts.next().unwrap_or_default().to_string();
                                    (
                                        w.clone(),
                                        (
                                            w,
                                            parts.next().unwrap_or_default().to_string(),
                                            parts.next().unwrap_or_default().to_string(),
                                            parts.next().unwrap_or_default().to_string(),
                                        ),
                                    )
                                }
                                None => (
                                    String::new(),
                                    (String::new(), String::new(), String::new(), String::new()),
                                ),
                            };
                        let at = since.max(floor);
                        let mut kept: Vec<&serde_json::Value> = records
                            .iter()
                            .filter(|row| {
                                let w = row["window"].as_str().unwrap_or_default();
                                let p = row["project"].as_str().unwrap_or_default();
                                let k = row["kind"].as_str().unwrap_or_default();
                                w >= at.as_str()
                                    && query.get("kind").is_none_or(|kind| kind == k)
                                    && (w.to_string(), p.to_string(), k.to_string(), String::new())
                                        > triple
                            })
                            .collect();
                        kept.sort_by(|a, b| {
                            (
                                a["window"].as_str().unwrap_or_default(),
                                a["project"].as_str().unwrap_or_default(),
                                a["kind"].as_str().unwrap_or_default(),
                            )
                                .cmp(&(
                                    b["window"].as_str().unwrap_or_default(),
                                    b["project"].as_str().unwrap_or_default(),
                                    b["kind"].as_str().unwrap_or_default(),
                                ))
                        });
                        let resume = kept.last().map(|row| {
                            format!(
                                "{}|{}|{}",
                                row["window"].as_str().unwrap_or_default(),
                                row["project"].as_str().unwrap_or_default(),
                                row["kind"].as_str().unwrap_or_default()
                            )
                        });
                        (
                            axum::http::StatusCode::OK,
                            axum::Json(serde_json::json!({
                                "feedVersion": 3,
                                "records": kept,
                                "nextCursor": null,
                                "resumeCursor": resume,
                            })),
                        )
                            .into_response()
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind scripted usage stub");
        let addr = listener.local_addr().expect("scripted usage stub addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), seen)
    }

    /// Noite samples storage in the background, so a project's gauge for the
    /// current hour can appear after the cursor passed that key. The tail
    /// must still apply it: the storage freeze reads only the current hour.
    #[tokio::test]
    async fn storage_gauge_landing_behind_the_cursor_is_applied() {
        let (_dir, pool) = pool().await;
        seed_hosted(&pool).await;
        let now = chrono::Utc::now().timestamp_millis();
        let hour = hour_iso(now);
        sqlx::query(
            "INSERT INTO noite_usage_cursor (id, cursor, updated_at, feed_version) \
             VALUES ('noite', ?1, 1, 3)",
        )
        .bind(format!("{hour}|zz-later-project|requests"))
        .execute(&pool)
        .await
        .unwrap();
        let late = ["r2_bytes", "durable_bytes"]
            .map(|kind| {
                serde_json::json!({"project": "hosted-a1", "kind": kind, "window": hour, "value": 77, "recordId": format!("{kind}:{hour}")})
            })
            .to_vec();
        let (base, _) = spawn_scripted_usage_stub(vec![], late).await;

        consume(&pool, Some(&NoitePlatform::for_tests(&base)), now)
            .await
            .unwrap();
        for kind in ["r2_bytes", "durable_bytes"] {
            let value: Option<i64> = sqlx::query_scalar(
                "SELECT value FROM app_usage_record WHERE app_id = 'a1' AND kind = ?1",
            )
            .bind(kind)
            .fetch_optional(&pool)
            .await
            .unwrap();
            assert_eq!(value, Some(77), "{kind} behind the cursor");
        }
    }

    /// A 504 fails the tick and commits nothing; the recovery replays from
    /// the cursor window (not Noite's 24 h default lookback), so the missed
    /// window backfills with no holes and the checkpoint advances. Every
    /// tail re-read is kind-filtered.
    #[tokio::test]
    async fn feed_refusal_then_success_backfills_the_gap() {
        let (_dir, pool) = pool().await;
        seed_hosted(&pool).await;
        sqlx::query(
            "INSERT INTO noite_usage_cursor (id, cursor, updated_at, feed_version) \
             VALUES ('noite', '2026-12-10T00:00:00Z|hosted-a1|requests', 1, 3)",
        )
        .execute(&pool)
        .await
        .unwrap();
        let gap = vec![
            serde_json::json!({"project": "hosted-a1", "kind": "build_ms", "window": "2026-12-10T01:00:00Z", "value": 500, "recordId": "build_ms:deploy:gap1"}),
            serde_json::json!({"project": "hosted-a1", "kind": "build_ms", "window": "2026-12-10T02:00:00Z", "value": 300, "recordId": "build_ms:deploy:gap2"}),
        ];
        let (base, seen) = spawn_scripted_usage_stub(vec![504], gap).await;
        let noche = NoitePlatform::for_tests(&base);

        let err = consume(&pool, Some(&noche), 2).await.unwrap_err();
        assert!(err.to_string().contains("refused"), "{err:?}");
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM app_usage_record")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows, 0, "a refused page commits nothing");
        assert_eq!(
            load_checkpoint(&pool).await.unwrap().cursor.as_deref(),
            Some("2026-12-10T00:00:00Z|hosted-a1|requests")
        );

        let counts = consume(&pool, Some(&noche), 3).await.unwrap();
        assert!(counts.records >= 2, "{counts:?}");
        assert_eq!(
            build_ms_used_on_day(&pool, "u1", "2026-12-10")
                .await
                .unwrap(),
            800,
            "the missed window backfills once the feed recovers"
        );
        assert_eq!(
            load_checkpoint(&pool).await.unwrap().cursor.as_deref(),
            Some("2026-12-10T02:00:00Z|hosted-a1|build_ms")
        );

        let queries = seen.lock().expect("queries").clone();
        assert!(
            queries[0].contains("since=2026%2D12%2D10"),
            "the keyset walk anchors `since` at the cursor window: {queries:?}"
        );
        for query in &queries {
            if query.contains("since=") {
                assert!(
                    query.contains("kind=") || query.contains("cursor="),
                    "no unfiltered tail sweep: {query}"
                );
            }
        }
    }
}
