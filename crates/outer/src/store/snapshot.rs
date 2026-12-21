// Derived from noite apps/runner/src/host/state.rs @ 58a977a (Apache-2.0).
// Outer keeps the VACUUM INTO + zstd upload, the owner.json claim fence, the
// identical-hash skip and the poll/debounce/interval timers. Dropped:
// Noite's Config coupling, metrics, readiness plumbing and anything about an
// attached metrics.sqlite — Outer has one DB.

use anyhow::Context as _;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use sqlx::SqlitePool;

use super::{s3::is_not_found, Store};

/// Snapshot cadence: poll data_version every 2 s, wait 5 s for bursts to
/// settle, upload at most every 15 s. Worst-case loss on an ungraceful crash
/// is about 22 s of mutations; the identical-hash skip below keeps idle
/// hosts at zero uploads.
const POLL: Duration = Duration::from_secs(2);
const DEBOUNCE: Duration = Duration::from_secs(5);
const MIN_INTERVAL: Duration = Duration::from_secs(15);

/// Which local database to snapshot and where the snapshot lives in the
/// bucket (`{key_prefix}/outer.sqlite.zst` plus meta, owner, and `history/`
/// keys). Lineage: the bucket meta and a local `<db>.snapshot-sha` sidecar
/// both record the last uploaded/restored sha256; an upload lands only when
/// the bucket is empty or its sha matches the sidecar (or the bytes just
/// dumped) — otherwise the local file is the wrong database and the upload
/// is refused instead of overwriting the good snapshot.
#[derive(Clone, Debug)]
pub struct SnapshotConfig {
    /// Local SQLite file, e.g. `/data/outer.sqlite`.
    pub db_path: PathBuf,
    /// Bucket prefix for the snapshot keys, e.g. `"outer/state"`.
    pub key_prefix: String,
    /// This host's claim on the bucket state; the newest claimant wins.
    pub host_id: String,
}

impl SnapshotConfig {
    fn state_key(&self) -> String {
        format!("{}/outer.sqlite.zst", self.key_prefix)
    }

    fn meta_key(&self) -> String {
        format!("{}/outer.sqlite.meta.json", self.key_prefix)
    }

    fn owner_key(&self) -> String {
        format!("{}/owner.json", self.key_prefix)
    }

    /// Daily and release copies live here, never the live key.
    fn history_prefix(&self) -> String {
        format!("{}/history/", self.key_prefix)
    }

    /// sha256 of the snapshot this host last uploaded or restored. Written
    /// atomically only after those bytes are durable, so a crash leaves it
    /// stale but never ahead.
    fn sidecar_path(&self) -> PathBuf {
        let mut path = self.db_path.as_os_str().to_owned();
        path.push(".snapshot-sha");
        PathBuf::from(path)
    }

    /// The database lock file: next to the database, never renamed by a
    /// restore (the database itself moves aside, the lock stays put).
    fn lock_path(&self) -> PathBuf {
        let mut path = self.db_path.as_os_str().to_owned();
        path.push(".lock");
        PathBuf::from(path)
    }
}

/// Guard for the platform database file. `serve` holds it shared from boot
/// to shutdown — shared holders coexist, so the release handoff (two
/// processes on one SQLite file) boots fine — and `outer state restore
/// --force` takes it exclusive before touching the database, so a restore
/// refuses while any server runs against the same data dir, and a server
/// refuses to boot mid-restore. The kernel releases the lock on crash, so
/// there is no stale lock to clear. The bucket owner fence cannot do this
/// job: the claim persists after a stop and can't tell a running server
/// from a stopped one with the same host id.
pub struct DbLock {
    _file: std::fs::File,
}

impl Drop for DbLock {
    fn drop(&mut self) {
        // SAFETY: flock on the owned fd. The lock belongs to the open file
        // description, so a fork()ed child that inherited the fd keeps the
        // lock alive until it execs (CLOEXEC) or exits. An explicit LOCK_UN
        // releases the description's lock for every holder at once, making
        // drop synchronous regardless of concurrent fork/exec in the process.
        let _ = unsafe { libc::flock(self._file.as_raw_fd(), libc::LOCK_UN) };
    }
}

impl DbLock {
    /// Hold the lock shared: what `serve` takes at boot and keeps for the
    /// life of the process.
    pub fn shared(cfg: &SnapshotConfig) -> anyhow::Result<Self> {
        Self::take(
            cfg,
            libc::LOCK_SH,
            "another outer server holds the database lock for",
        )
    }

    /// Hold the lock exclusive, failing at once when a server holds it:
    /// what `state restore --force` takes before touching the database.
    pub fn exclusive(cfg: &SnapshotConfig) -> anyhow::Result<Self> {
        Self::take(
            cfg,
            libc::LOCK_EX,
            "outer is running against this data dir (it holds the database lock for",
        )
    }

    fn take(cfg: &SnapshotConfig, op: libc::c_int, busy_msg: &str) -> anyhow::Result<Self> {
        if let Some(parent) = cfg.db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let path = cfg.lock_path();
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        loop {
            // SAFETY: flock on an owned fd; retries on EINTR, non-blocking.
            let held = unsafe { libc::flock(file.as_raw_fd(), op | libc::LOCK_NB) } == 0;
            if held {
                return Ok(Self { _file: file });
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
                // Brief grace for a holder in another process that is going
                // away: a just-killed server never runs `Drop`, and a child it
                // forked keeps the flock until that child execs. In-process
                // fork races are closed by `Drop`'s explicit LOCK_UN. A real
                // holder keeps the lock for its whole lifetime, so a running
                // server still refuses, just 100 ms later.
                for _ in 0..5 {
                    std::thread::sleep(Duration::from_millis(20));
                    if unsafe { libc::flock(file.as_raw_fd(), op | libc::LOCK_NB) } == 0 {
                        return Ok(Self { _file: file });
                    }
                    let retry_err = std::io::Error::last_os_error();
                    if retry_err.raw_os_error() != Some(libc::EWOULDBLOCK) {
                        return Err(retry_err.into());
                    }
                }
                anyhow::bail!(
                    "{} {}; stop it first, then re-run",
                    busy_msg,
                    path.display()
                );
            }
            return Err(err.into());
        }
    }
}

/// History keeps the newest [`HISTORY_KEEP_DAILY`] daily copies (one per UTC
/// day) plus the newest [`HISTORY_KEEP_RELEASE`] pre-release copies.
/// Anything else under the history prefix goes: legacy hourly copies (the
/// writer used to file one per UTC hour) are all deleted, since the daily
/// writer files a different key shape and never reuses them.
const HISTORY_KEEP_DAILY: usize = 3;
const HISTORY_KEEP_RELEASE: usize = 3;

/// The bucket's current snapshot identity, from its meta object (reused: no
/// new companion key; re-read fresh before every upload attempt). `instance`
/// names the binary that wrote it; `lineage` is true only when a
/// lineage-aware binary wrote it (`"lineage": 1` in the meta).
enum BucketSnapshot {
    /// No meta object: nothing to overwrite, uploading is safe.
    Absent,
    /// A meta object exists; `sha`/`instance` are theirs when readable.
    Present {
        sha: Option<String>,
        instance: Option<String>,
        lineage: bool,
    },
}

/// After this many consecutive lineage refusals `/ready` fails: nothing
/// routes traffic by it today (no healthcheck by design), so this is
/// the monitoring tripwire that says backups stopped — with the refusal
/// reason attached, not just a stale age.
pub const READY_LINEAGE_REFUSAL_LIMIT: u64 = 30;

/// Upload only when the bucket has no snapshot, or its sha matches the local
/// sidecar (steady state, restore, takeover), or the bytes just dumped
/// (crash window: the retry re-sends identical bytes and repairs the
/// sidecar). No sidecar facing a snapshot is the wrong-bucket case: refuse.
fn check_lineage(
    bucket: &BucketSnapshot,
    sidecar: Option<&str>,
    local_hash: &str,
) -> Result<(), String> {
    match bucket {
        BucketSnapshot::Absent => Ok(()),
        BucketSnapshot::Present { sha: None, .. } => Err(
            "the bucket holds a snapshot whose meta has no readable sha256; not overwriting"
                .to_string(),
        ),
        BucketSnapshot::Present {
            sha: Some(bucket_sha),
            ..
        } => {
            if sidecar == Some(bucket_sha.as_str()) || bucket_sha == local_hash {
                Ok(())
            } else {
                Err(format!(
                    "bucket snapshot {bucket_sha} matches neither the local sidecar nor this database; not overwriting"
                ))
            }
        }
    }
}

/// Prune selection: keep the newest [`HISTORY_KEEP_DAILY`] daily copies and
/// the newest [`HISTORY_KEEP_RELEASE`] release copies; delete every legacy
/// hourly copy and anything past the caps. Unknown keys are never selected.
/// Pure over the key list for testing. Key shapes sort chronologically, so
/// "newest" is a string sort.
fn select_history_prune(keys: &[String], history_prefix: &str) -> Vec<String> {
    const SUFFIX: &str = ".sqlite.zst";
    let mut daily: Vec<&str> = Vec::new();
    let mut release: Vec<&str> = Vec::new();
    let mut delete: Vec<String> = Vec::new();
    for key in keys {
        let Some(rest) = key.strip_prefix(history_prefix) else {
            continue;
        };
        let Some(stamp) = rest.strip_suffix(SUFFIX) else {
            continue;
        };
        if let Some(dated) = stamp.strip_prefix("release-") {
            if parse_release_stamp(dated).is_some() {
                release.push(key.as_str());
            }
            // Unknown `release-*` shapes stay: not ours, not touched.
            continue;
        }
        if parse_day_stamp(stamp).is_some() {
            daily.push(key.as_str());
        } else if parse_hour_stamp(stamp).is_some() {
            // Legacy hourly copy: the daily writer never reuses this shape.
            delete.push(key.to_string());
        }
        // Anything else stays: not ours, not touched.
    }
    daily.sort();
    release.sort();
    for old in daily
        .iter()
        .take(daily.len().saturating_sub(HISTORY_KEEP_DAILY))
    {
        delete.push(old.to_string());
    }
    for old in release
        .iter()
        .take(release.len().saturating_sub(HISTORY_KEEP_RELEASE))
    {
        delete.push(old.to_string());
    }
    delete.sort();
    delete
}

/// Parse a daily stamp (`<UTC yyyy-mm-dd>`). Anything the writer never
/// emits is not a history key.
fn parse_day_stamp(stamp: &str) -> Option<chrono::NaiveDate> {
    chrono::NaiveDate::parse_from_str(stamp, "%Y-%m-%d").ok()
}

/// Parse a legacy hourly stamp (`<UTC yyyy-mm-ddTHH>`), filed by the writer
/// before the daily scheme. Only the prune selector and the list fallback
/// still read it, so existing copies are cleaned up and stay restorable by
/// name until they are. Split explicitly: chrono's `NaiveDateTime` parser
/// wants minutes too, so an hour-only format never parses.
fn parse_hour_stamp(stamp: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    let (date, hour) = stamp.split_once('T')?;
    if hour.len() != 2 {
        return None;
    }
    let date = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
    let h: u32 = hour.parse().ok()?;
    date.and_hms_opt(h, 0, 0).map(|naive| naive.and_utc())
}

/// Parse a release stamp (`<UTC yyyy-mm-ddTHH-MM-SSZ>-<hex sha>`), for prune
/// selection only (listing reads the timestamp out of the key name).
fn parse_release_stamp(stamp: &str) -> Option<(chrono::NaiveDateTime, &str)> {
    let (ts, sha) = stamp.rsplit_once('-')?;
    if sha.is_empty() || !sha.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    chrono::NaiveDateTime::parse_from_str(ts, "%Y-%m-%dT%H-%M-%SZ")
        .ok()
        .map(|at| (at, sha))
}

/// Snapshot health for `/ready`: whether this host still owns the bucket
/// claim, how long ago the last upload finished, the last upload error
/// (cleared by the next success), and consecutive lineage refusals (cleared
/// by the next success; trips the `/ready` gate at
/// [`READY_LINEAGE_REFUSAL_LIMIT`]).
#[derive(Clone, Debug, serde::Serialize)]
pub struct SnapshotStatus {
    pub owner: bool,
    pub last_upload_secs_ago: Option<u64>,
    pub last_error: Option<String>,
    pub consecutive_lineage_refusals: u64,
}

/// Marker on a refused upload (see [`check_lineage`]): lets `snapshot_now`
/// count lineage refusals apart from transport or owner-fence failures.
#[derive(Debug, Clone, Copy)]
struct LineageRefused;

impl std::fmt::Display for LineageRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "lineage refused")
    }
}

impl std::error::Error for LineageRefused {}

#[derive(Clone, Debug)]
pub struct StateSync {
    dirty: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
    /// This host's claim on the bucket state (see module docs).
    instance: Arc<String>,
    /// False once another host took the claim; uploads stop.
    owner: Arc<AtomicBool>,
    /// sha256 of the last uploaded snapshot: an identical
    /// `VACUUM INTO` output skips the upload entirely.
    last_hash: Arc<std::sync::Mutex<Option<String>>>,
    /// Serializes concurrent snapshots: the sync tick and the shutdown
    /// snapshot share one host and one bucket, so without this two runs
    /// interleave on one temp path and upload each other's partial bytes.
    /// Unique temp names per run (see `snapshot_tmp_paths`) are the second
    /// half of the fix.
    snapshot_lock: Arc<tokio::sync::Mutex<()>>,
    /// When the last upload finished (wall age for `/ready`).
    last_upload: Arc<std::sync::Mutex<Option<Instant>>>,
    /// Last upload failure, cleared by the next success.
    last_error: Arc<std::sync::Mutex<Option<String>>>,
    /// Consecutive lineage refusals: incremented only by the gate,
    /// cleared by any success, untouched by transport or owner-fence
    /// failures (different outages, different signals).
    lineage_refusals: Arc<AtomicU64>,
}

/// What `adopt_lineage` decided: the sidecar now names the bucket sha,
/// or there was nothing to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdoptOutcome {
    /// Sidecar written from the bucket meta sha.
    Adopted,
    /// A sidecar already exists: steady host, leave it alone.
    AlreadyAdopted,
}

/// Marker on an expected adoption refusal (no local DB, no bucket
/// snapshot, unreadable meta, foreign instance): `outer state
/// adopt-lineage` (a manual operator command) reports it and exits
/// non-zero, instead of failing like a transport error.
#[derive(Debug, Clone, Copy)]
struct AdoptSkip;

impl std::fmt::Display for AdoptSkip {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "adoption skipped")
    }
}

impl std::error::Error for AdoptSkip {}

/// Write the lineage sidecar from the bucket meta `sha256`, but only
/// when the local database exists, no sidecar is present, and the meta
/// `instance` equals `expect_instance` — proof the bucket lineage was
/// written by the host whose data volume this is (a container id, which
/// changes across a release handoff, so the caller passes the *running*
/// container's hostname explicitly). Anything else is an error naming
/// the reason, except a present sidecar, which is exit-0 `AlreadyAdopted`.
/// Fsyncs like every other sidecar write.
pub async fn adopt_lineage(
    store: &Store,
    cfg: &SnapshotConfig,
    expect_instance: &str,
) -> anyhow::Result<AdoptOutcome> {
    if !cfg.db_path.exists() {
        return Err(anyhow::anyhow!(
            "no local database at {}; restore owns this case, nothing to adopt",
            cfg.db_path.display()
        )
        .context(AdoptSkip));
    }
    if read_sidecar(&cfg.sidecar_path()).await.is_some() {
        return Ok(AdoptOutcome::AlreadyAdopted);
    }
    let Some(bytes) = store.get(&cfg.meta_key()).await? else {
        return Err(
            anyhow::anyhow!("no snapshot in the bucket; nothing to adopt").context(AdoptSkip),
        );
    };
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
    let sha = v.get("sha256").and_then(|s| s.as_str());
    let instance = v.get("instance").and_then(|s| s.as_str());
    let (Some(sha), Some(instance)) = (sha, instance) else {
        return Err(anyhow::anyhow!(
            "bucket meta has no usable snapshot identity (missing sha256/instance); not adopting"
        )
        .context(AdoptSkip));
    };
    if instance != expect_instance {
        return Err(anyhow::anyhow!(
            "bucket snapshot was written by instance {instance:?}, expected {expect_instance:?}; refusing to adopt"
        )
        .context(AdoptSkip));
    }
    write_sidecar(&cfg.sidecar_path(), sha).await?;
    Ok(AdoptOutcome::Adopted)
}

impl StateSync {
    pub fn new(host_id: impl Into<String>) -> Self {
        Self {
            dirty: Arc::new(AtomicBool::new(false)),
            generation: Arc::new(AtomicU64::new(0)),
            instance: Arc::new(host_id.into()),
            owner: Arc::new(AtomicBool::new(true)),
            last_hash: Arc::new(std::sync::Mutex::new(None)),
            snapshot_lock: Arc::new(tokio::sync::Mutex::new(())),
            last_upload: Arc::new(std::sync::Mutex::new(None)),
            last_error: Arc::new(std::sync::Mutex::new(None)),
            lineage_refusals: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Mark dirty explicitly (API mutations; the poller catches the rest).
    pub fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::Relaxed);
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Relaxed)
    }

    /// Whether this host still owns the bucket state (for /ready detail).
    pub fn is_owner(&self) -> bool {
        self.owner.load(Ordering::Relaxed)
    }

    /// Snapshot health for `/ready`: the gate trips on
    /// [`READY_LINEAGE_REFUSAL_LIMIT`] consecutive lineage refusals (see
    /// `ready`); everything else stays additive detail.
    pub fn snapshot_status(&self) -> SnapshotStatus {
        let last_upload_secs_ago = self
            .last_upload
            .lock()
            .ok()
            .and_then(|guard| *guard)
            .map(|at| at.elapsed().as_secs());
        let last_error = self.last_error.lock().ok().and_then(|guard| guard.clone());
        SnapshotStatus {
            owner: self.is_owner(),
            last_upload_secs_ago,
            last_error,
            consecutive_lineage_refusals: self.lineage_refusals.load(Ordering::Relaxed),
        }
    }

    /// Claim the bucket state for this host (boot). Continues the stored
    /// generation so it stays monotonic across restarts. Only a missing
    /// meta object counts as "first boot" — a transport error refuses the
    /// boot instead of seeding generation 0, which would defeat the
    /// identical-skip and let the next upload overwrite a good snapshot with
    /// an empty database.
    pub async fn claim(&self, store: &Store, cfg: &SnapshotConfig) -> anyhow::Result<()> {
        match download_text(store, &cfg.meta_key()).await {
            Ok(text) => {
                let v: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
                if let Some(g) = v.get("generation").and_then(serde_json::Value::as_u64) {
                    self.generation.store(g, Ordering::Relaxed);
                }
                // Seed the identical-skip so the first pass after a
                // restart doesn't re-upload an unchanged snapshot.
                if let Some(h) = v.get("sha256").and_then(|x| x.as_str()) {
                    *self.last_hash.lock().unwrap_or_else(|e| e.into_inner()) = Some(h.to_string());
                }
            }
            Err(e) if is_not_found(&e) => {}
            Err(e) => {
                return Err(e.context(
                    "outer state meta download failed; refusing to claim the bucket state",
                ));
            }
        }
        let claim = serde_json::json!({
            "instance": self.instance.as_str(),
            "claimed_at": chrono::Utc::now().to_rfc3339(),
        });
        upload_text(store, &cfg.owner_key(), &claim.to_string()).await?;
        tracing::info!(instance = %self.instance, "claimed outer state in the bucket");
        Ok(())
    }

    async fn still_owner(&self, store: &Store, cfg: &SnapshotConfig) -> bool {
        let current = download_text(store, &cfg.owner_key())
            .await
            .ok()
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
            .and_then(|v| {
                v.get("instance")
                    .and_then(|i| i.as_str().map(str::to_owned))
            });
        let mine = match current {
            Some(instance) => instance == *self.instance,
            // Unreadable claim: keep uploading rather than silently stop.
            None => true,
        };
        if !mine && self.owner.swap(false, Ordering::Relaxed) {
            tracing::error!(
                instance = %self.instance,
                "another host claimed this bucket's state; this host stops uploading snapshots (two installs share one bucket?)"
            );
        }
        mine
    }

    /// Snapshot now: VACUUM INTO a temp file, upload, update meta. Serialized
    /// by `snapshot_lock`: the sync tick and the shutdown path share this
    /// host, and overlapping runs used to interleave on one fixed temp path
    /// and upload each other's partial bytes.
    pub async fn snapshot_now(
        &self,
        pool: &SqlitePool,
        store: &Store,
        cfg: &SnapshotConfig,
    ) -> anyhow::Result<u64> {
        let _snapshot = self.snapshot_lock.lock().await;
        if !self.still_owner(store, cfg).await {
            anyhow::bail!("outer state is owned by another host; not uploading");
        }
        // Clear first: a write that lands while we snapshot sets it again and
        // is picked up by the next pass instead of being lost.
        self.dirty.store(false, Ordering::Relaxed);
        let result = self.upload_snapshot(pool, store, cfg).await;
        match &result {
            // An upload landed: the bucket now holds this state and its meta.
            Ok(bytes) if *bytes > 0 => {
                *self.last_upload.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
                *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) = None;
                self.lineage_refusals.store(0, Ordering::Relaxed);
            }
            // Skipped as identical: `last_hash` is only recorded once state
            // and meta both landed, so the bucket already matches. Nothing
            // was uploaded, so the upload age stays the real one; an older
            // error no longer describes the bucket.
            Ok(_) => {
                *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) = None;
                self.lineage_refusals.store(0, Ordering::Relaxed);
            }
            Err(e) => {
                self.dirty.store(true, Ordering::Relaxed);
                // Only the lineage gate feeds the `/ready` tripwire; a
                // transport or owner-fence failure leaves the count alone.
                if e.downcast_ref::<LineageRefused>().is_some() {
                    self.lineage_refusals.fetch_add(1, Ordering::Relaxed);
                }
                let msg: String = format!("{e:#}").chars().take(300).collect();
                *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(msg);
            }
        }
        result
    }

    async fn upload_snapshot(
        &self,
        pool: &SqlitePool,
        store: &Store,
        cfg: &SnapshotConfig,
    ) -> anyhow::Result<u64> {
        let live = &cfg.db_path;
        let dir = live.parent().map(|p| p.to_path_buf()).unwrap_or_default();
        // Unique temp names per run — a fixed `.snapshot.sqlite` lets a
        // second concurrent run truncate the first's VACUUM output mid-read.
        // (Runs are also serialized by `snapshot_lock`; the names are defense
        // in depth against any future unlocked caller.)
        let (tmp, src) = snapshot_tmp_paths(&dir);
        let Some(target) = tmp.to_str() else {
            anyhow::bail!("snapshot path is not valid UTF-8");
        };
        // `VACUUM INTO` copies the database file; no attached databases are
        // snapshotted — Outer has one DB.
        let sql = format!("VACUUM INTO '{}'", target.replace('\'', "''"));
        if let Err(e) = sqlx::query(sqlx::AssertSqlSafe(sql)).execute(pool).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(e.into());
        }
        let raw = match tokio::fs::read(&tmp).await {
            Ok(raw) => raw,
            Err(e) => {
                let _ = tokio::fs::remove_file(&tmp).await;
                return Err(e.into());
            }
        };
        let _ = tokio::fs::remove_file(&tmp).await;
        // Skip identical snapshots: writes that don't change bytes (e.g. an
        // upsert of the same row) upload nothing.
        let hash = sha256_hex(&raw);
        // Lineage gate, before the identical-skip (so a wrong-bucket config
        // refuses loudly instead of silently skipping on unchanged bytes).
        let sidecar = read_sidecar(&cfg.sidecar_path()).await;
        let bucket = bucket_snapshot(store, cfg).await?;
        if let Err(reason) = check_lineage(&bucket, sidecar.as_deref(), &hash) {
            // Legacy-adoption rule: a pre-lineage binary's meta (no marker)
            // naming this host is this host's own lineage from before the
            // upgrade — adopt it and proceed. Re-applied on every attempt
            // while the bucket meta stays legacy, so an old container's last
            // uploads during a handoff overlap can't wedge the newcomer;
            // once a lineage-aware binary uploads, the marker is present and
            // the strict rule applies. A legacy meta naming another instance
            // still refuses below.
            let legacy = match &bucket {
                BucketSnapshot::Present {
                    sha: Some(sha),
                    instance,
                    lineage: false,
                } if instance.as_deref() == Some(self.instance.as_str()) => Some(sha.clone()),
                _ => None,
            };
            if let Some(bucket_sha) = legacy {
                write_sidecar(&cfg.sidecar_path(), &bucket_sha).await?;
                tracing::warn!(
                    bucket = store.bucket_label(),
                    key = cfg.state_key(),
                    instance = self.instance.as_str(),
                    "adopted snapshot sidecar from a legacy (pre-lineage) bucket meta; uploads resume"
                );
            } else {
                tracing::error!(
                    bucket = store.bucket_label(),
                    key = cfg.state_key(),
                    reason,
                    "refusing state snapshot upload: bucket identity matches neither the local sidecar nor this database; not overwriting (wrong bucket/prefix?)"
                );
                let err = anyhow::anyhow!("refusing state snapshot upload: {reason}");
                return Err(err.context(LineageRefused));
            }
        }
        // Crash window: the bucket holds these bytes but the sidecar predates
        // them. Repair now, including on the skip path, so a later change
        // uploads instead of wedging on a stale sidecar.
        let bucket_sha = match &bucket {
            BucketSnapshot::Present { sha: Some(sha), .. } => Some(sha.as_str()),
            _ => None,
        };
        if bucket_sha == Some(hash.as_str()) && sidecar.as_deref() != Some(hash.as_str()) {
            write_sidecar(&cfg.sidecar_path(), &hash).await?;
        }
        let unchanged = self
            .last_hash
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
            .as_deref()
            == Some(hash.as_str());
        if unchanged {
            tracing::debug!(hash = %hash, "outer state unchanged; skipping snapshot upload");
            return Ok(0);
        }
        // zstd level 3: saves bucket storage and upload bytes.
        let packed = zstd::encode_all(&raw[..], 3)?;
        let packed_len = packed.len() as u64;
        if let Err(e) = tokio::fs::write(&src, &packed).await {
            let _ = tokio::fs::remove_file(&src).await;
            return Err(e.into());
        }
        let uploaded = store.put_file(&cfg.state_key(), &src).await;
        let _ = tokio::fs::remove_file(&src).await;
        uploaded?;
        let generation = self.generation.fetch_add(1, Ordering::Relaxed) + 1;
        let meta = serde_json::json!({
            "generation": generation,
            "written_at": chrono::Utc::now().to_rfc3339(),
            "codec": "zstd",
            "sha256": hash.as_str(),
            "bytes": packed_len,
            "raw_bytes": raw.len(),
            "instance": self.instance.as_str(),
            // Marks a lineage-aware writer. Pre-lineage binaries ignore
            // unknown fields (their reader only `.get()`s known ones), so a
            // rollback still boots; the upload gate treats an unmarked meta
            // naming this host as adoptable legacy lineage.
            "lineage": 1,
        });
        upload_text(
            store,
            &cfg.meta_key(),
            &serde_json::to_string_pretty(&meta)?,
        )
        .await?;
        // The sidecar lands after state and meta both landed, and before
        // `last_hash`: a crash here retries the upload (the gate allows it)
        // instead of skipping as "identical" with a stale sidecar.
        write_sidecar(&cfg.sidecar_path(), &hash).await?;
        *self.last_hash.lock().unwrap_or_else(|e| e.into_inner()) = Some(hash.clone());
        tracing::info!(
            bytes = packed_len,
            raw_bytes = raw.len(),
            generation,
            "outer state snapshot uploaded"
        );
        file_daily_copy(store, cfg, &packed, &hash, raw.len()).await;
        prune_history(store, cfg).await;
        Ok(packed_len)
    }
}

/// sha256 of snapshot bytes, hex — the one name upload, restore and sidecar
/// all use.
fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    let mut h = sha2::Sha256::new();
    h.update(bytes);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// The bucket's snapshot identity, from its meta (re-read fresh per attempt).
async fn bucket_snapshot(store: &Store, cfg: &SnapshotConfig) -> anyhow::Result<BucketSnapshot> {
    match store.get(&cfg.meta_key()).await? {
        None => Ok(BucketSnapshot::Absent),
        Some(bytes) => {
            let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
            let sha = v.get("sha256").and_then(|s| s.as_str().map(str::to_owned));
            let instance = v
                .get("instance")
                .and_then(|s| s.as_str().map(str::to_owned));
            let lineage = v.get("lineage").and_then(|v| v.as_u64()) == Some(1);
            Ok(BucketSnapshot::Present {
                sha,
                instance,
                lineage,
            })
        }
    }
}

/// Missing/unreadable sidecar is `None` (the gate treats "no sidecar" facing
/// a snapshot as the wrong-bucket case); an empty file is never a sha.
async fn read_sidecar(path: &Path) -> Option<String> {
    let raw = tokio::fs::read_to_string(path).await.ok()?;
    let sha = raw.trim().to_string();
    if sha.is_empty() {
        None
    } else {
        Some(sha)
    }
}

/// Temp + rename after the named bytes are durable: a crash leaves it stale
/// but never ahead. The temp file is fsynced before the rename and the
/// parent dir after, so a power loss cannot leave a missing sidecar that
/// the next boot misreads as the wrong-bucket case.
async fn write_sidecar(path: &Path, sha: &str) -> anyhow::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    tokio::fs::write(&tmp, format!("{sha}\n")).await?;
    tokio::fs::File::open(&tmp).await?.sync_all().await?;
    tokio::fs::rename(&tmp, path).await?;
    fsync_parent(path).await?;
    Ok(())
}

/// fsync the directory holding `path`, so a just-renamed file (sidecar or
/// restored database) survives a power loss instead of vanishing from the
/// directory entry.
async fn fsync_parent(path: &Path) -> anyhow::Result<()> {
    if let Some(dir) = path.parent() {
        tokio::fs::File::open(dir).await?.sync_all().await?;
    }
    Ok(())
}

/// Checksum companion for a history copy (`<data key>.meta.json`): the
/// sha256 of the raw database the packed bytes decode to, so `state
/// restore --key` verifies before replacing anything. Best-effort like the
/// copies themselves: a failure warns, and the copy restores only with
/// `--no-verify`.
async fn file_history_meta(
    store: &Store,
    key: &str,
    raw_hash: &str,
    packed_len: usize,
    raw_len: usize,
    source: &str,
) {
    let meta = serde_json::json!({
        "sha256": raw_hash,
        "bytes": packed_len,
        "raw_bytes": raw_len,
        "written_at": chrono::Utc::now().to_rfc3339(),
        "source": source,
    });
    let meta_key = format!("{key}.meta.json");
    if let Err(e) = store
        .put(&meta_key, serde_json::to_vec(&meta).unwrap_or_default())
        .await
    {
        tracing::warn!(meta_key, error = %e, "state history checksum filing failed");
    }
}

/// Daily copy, first per UTC day wins. Best-effort (the live snapshot
/// already landed); a failure warns and the next upload retries. A new copy
/// files its checksum companion alongside; a day another upload already
/// filed stays exactly as it is, companion or not — a copy without one
/// restores only with `--no-verify`.
async fn file_daily_copy(
    store: &Store,
    cfg: &SnapshotConfig,
    packed: &[u8],
    raw_hash: &str,
    raw_len: usize,
) {
    let day = chrono::Utc::now().format("%Y-%m-%d");
    let key = format!("{}{day}.sqlite.zst", cfg.history_prefix());
    match store.get(&key).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            if let Err(e) = store.put(&key, packed.to_vec()).await {
                tracing::warn!(key, error = %e, "state history copy failed; next upload retries");
            } else {
                file_history_meta(store, &key, raw_hash, packed.len(), raw_len, "daily").await;
            }
        }
        Err(e) => {
            tracing::warn!(key, error = %e, "state history check failed; next upload retries")
        }
    }
}

/// Prune only after a successful upload: never the live key, bounded per
/// pass, failures warn and continue.
async fn prune_history(store: &Store, cfg: &SnapshotConfig) {
    let prefix = cfg.history_prefix();
    let keys = match store.list(&prefix).await {
        Ok(keys) => keys,
        Err(e) => {
            tracing::warn!(error = %e, "state history prune list failed; next upload retries");
            return;
        }
    };
    for key in select_history_prune(&keys, &prefix) {
        if let Err(e) = store.delete(&key).await {
            tracing::warn!(key, error = %e, "state history prune delete failed");
        }
        // The checksum companion goes with its copy; a missing one is fine
        // (copies filed before companions existed have none).
        let meta_key = format!("{key}.meta.json");
        if let Err(e) = store.delete(&meta_key).await {
            tracing::warn!(meta_key, error = %e, "state history prune delete failed");
        }
    }
}

/// Pre-release copy for `deploy/release.sh`: files the live snapshot under
/// `{prefix}/history/release-<UTC timestamp>-<git sha>.sqlite.zst`, or
/// returns `None` (skipped) when the bucket holds no snapshot yet. No
/// server-side copy exists in the store layer, so download plus re-upload.
pub async fn release_copy(
    store: &Store,
    cfg: &SnapshotConfig,
    git_sha: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> anyhow::Result<Option<String>> {
    anyhow::ensure!(
        !git_sha.is_empty() && git_sha.chars().all(|c| c.is_ascii_hexdigit()),
        "release copy needs a hex git sha, got {git_sha:?}"
    );
    let Some(bytes) = store.get(&cfg.state_key()).await? else {
        tracing::warn!("no state snapshot in the bucket; skipping the pre-release copy");
        return Ok(None);
    };
    let key = format!(
        "{}release-{}-{git_sha}.sqlite.zst",
        cfg.history_prefix(),
        now.format("%Y-%m-%dT%H-%M-%SZ"),
    );
    store.put(&key, bytes.clone()).await?;
    prune_history(store, cfg).await;
    // The companion records the sha256 of the raw database the copy decodes
    // to, so `state restore --key` verifies before replacing anything. A
    // copy whose bytes don't decode stays filed but unrestorable without
    // `--no-verify` (the release must not fail on a companion).
    match zstd::decode_all(&bytes[..]) {
        Ok(raw) => {
            file_history_meta(
                store,
                &key,
                &sha256_hex(&raw),
                bytes.len(),
                raw.len(),
                "release",
            )
            .await;
        }
        Err(e) => {
            tracing::warn!(key, error = %e, "state pre-release copy does not decode; no checksum filed");
        }
    }
    tracing::info!(key, "state pre-release copy filed");
    Ok(Some(key))
}

/// Unique temp paths for one snapshot run: the sqlite dump and its
/// zstd packing never share names across runs, so overlapping sync-tick
/// and shutdown snapshots cannot truncate or read each other's bytes.
fn snapshot_tmp_paths(dir: &std::path::Path) -> (PathBuf, PathBuf) {
    let tag = uuid::Uuid::new_v4();
    (
        dir.join(format!(".snapshot-{tag}.sqlite")),
        dir.join(format!(".snapshot-{tag}.sqlite.zst")),
    )
}

async fn download_text(store: &Store, key: &str) -> anyhow::Result<String> {
    match store.get(key).await? {
        Some(bytes) => Ok(String::from_utf8_lossy(&bytes).into_owned()),
        None => Err(not_found(key)),
    }
}

async fn upload_text(store: &Store, key: &str, text: &str) -> anyhow::Result<()> {
    store.put(key, text.as_bytes().to_vec()).await
}

/// Missing-key error that [`is_not_found`] recognizes: only a missing key
/// counts as "no snapshot", never a transport failure.
fn not_found(key: &str) -> anyhow::Error {
    super::s3::not_found_error(key)
}

/// Boot path: if the local DB file does not exist, download the snapshot
/// before connecting, and record its sha in the local sidecar so the first
/// upload's lineage gate recognizes this database as the bucket's. Returns
/// Ok(false) only when the bucket has no snapshot; any other failure is an
/// error the caller must not start past, because starting with an empty
/// database would upload it over the good snapshot on the next write. If
/// the local file exists, keep it. The download verifies against the
/// snapshot checksum when the metadata records one; a pre-checksum snapshot
/// lands with a warning, so an ancient snapshot never bricks a boot.
pub async fn restore_if_missing(store: &Store, cfg: &SnapshotConfig) -> anyhow::Result<bool> {
    if cfg.db_path.exists() {
        return Ok(false);
    }
    if let Some(parent) = cfg.db_path.parent() {
        tokio::fs::create_dir_all(parent).await.ok();
    }
    match download_snapshot(store, cfg).await {
        Ok(restored) => Ok(restored),
        Err(e) => {
            Err(e.context("outer state restore failed; refusing to start with an empty database"))
        }
    }
}

async fn download_snapshot(store: &Store, cfg: &SnapshotConfig) -> anyhow::Result<bool> {
    let partial = cfg.db_path.with_extension("sqlite.restoring");
    match download_with_retry(store, &cfg.state_key(), &partial).await {
        Err(e) if is_not_found(&e) => {
            let _ = tokio::fs::remove_file(&partial).await;
            tracing::info!("no outer state snapshot in the bucket; starting fresh");
            return Ok(false);
        }
        Err(e) => {
            let _ = tokio::fs::remove_file(&partial).await;
            return Err(e);
        }
        Ok(()) => {}
    }
    // The download landed exactly once: verify it once. A checksum mismatch
    // (or undecodable bytes) is deterministic — retrying would just sleep
    // 45 s before refusing the boot on bytes that will never verify.
    let placed = verify_and_place(store, cfg, &partial).await;
    let _ = tokio::fs::remove_file(&partial).await;
    placed
}

/// Verify downloaded bytes once against the snapshot checksum and place
/// them: the shared tail of the boot restore (after its retried download)
/// and of [`try_restore_once`].
async fn verify_and_place(
    store: &Store,
    cfg: &SnapshotConfig,
    partial: &std::path::Path,
) -> anyhow::Result<bool> {
    let expected = snapshot_checksum(store, cfg, &cfg.state_key()).await?;
    let (_, raw) = read_and_verify(partial, &cfg.state_key(), expected.as_deref(), true).await?;
    place_restored_db(cfg, &raw).await?;
    Ok(true)
}

/// One restore attempt. Only a missing key counts as no-snapshot — a
/// transport error must never read as "start fresh". A restored database
/// records the sidecar, so it is provably the bucket's database when the
/// first upload's lineage gate runs.
/// Test-only single attempt (fault injection needs exactly one try, not the
/// boot path's retried download).
#[cfg(test)]
async fn try_restore_once(
    store: &Store,
    cfg: &SnapshotConfig,
    partial: &std::path::Path,
) -> anyhow::Result<bool> {
    if !store.get_to_file(&cfg.state_key(), partial).await? {
        return Err(not_found(&cfg.state_key()));
    }
    verify_and_place(store, cfg, partial).await
}

/// Download `key` to `partial`, retrying transport errors. Only a missing
/// key counts as absent — a transport error must never read as "no snapshot".
async fn download_with_retry(store: &Store, key: &str, partial: &Path) -> anyhow::Result<()> {
    let mut last_err = None;
    for attempt in 1..=5u64 {
        match store.get_to_file(key, partial).await {
            Ok(true) => return Ok(()),
            Ok(false) => return Err(not_found(key)),
            Err(e) => {
                tracing::warn!(attempt, error = %e, "snapshot download failed; retrying");
                last_err = Some(e);
                tokio::time::sleep(Duration::from_secs(attempt * 3)).await;
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("snapshot download failed")))
}

/// Read back a downloaded snapshot, decode it, and check the decoded bytes
/// against the checksum the snapshot's metadata recorded — before anything
/// is replaced. A recorded checksum that mismatches always refuses (swapped
/// or corrupt bytes must never land, `--no-verify` or not). A snapshot with
/// no recorded checksum restores only when `bless_missing` is set: the boot
/// path for pre-checksum snapshots, or `state restore --no-verify`.
async fn read_and_verify(
    partial: &Path,
    key: &str,
    expected_sha: Option<&str>,
    bless_missing: bool,
) -> anyhow::Result<(u64, Vec<u8>)> {
    let packed = tokio::fs::read(partial).await?;
    let bytes = packed.len() as u64;
    let raw = zstd::decode_all(&packed[..])
        .with_context(|| format!("snapshot {key} is not valid zstd"))?;
    match expected_sha {
        Some(sha) => {
            let actual = sha256_hex(&raw);
            if actual != sha {
                anyhow::bail!("checksum mismatch for snapshot {key}: metadata says {sha}, downloaded bytes hash to {actual}; refusing");
            }
        }
        None if bless_missing => {
            tracing::warn!(
                key,
                "snapshot records no checksum; restoring unverified (old snapshot)"
            );
        }
        None => {
            anyhow::bail!("no checksum recorded for snapshot {key}; refusing (old snapshot — re-run with --no-verify to bless it)");
        }
    }
    Ok((bytes, raw))
}

/// Write a verified snapshot into place: the data reaches the disk before
/// the rename (without the fsync a power loss right after the rename can
/// leave a zero-length file, which reads as a valid empty SQLite database
/// and would then be uploaded over the good snapshot), the directory entry
/// is fsynced so the rename survives a power loss, and the sidecar records
/// the restored sha so the lineage gate adopts this database.
async fn place_restored_db(cfg: &SnapshotConfig, raw: &[u8]) -> anyhow::Result<()> {
    // Rename into place only once complete: a crash mid-write must not leave
    // a truncated database that "exists".
    let decoded = cfg.db_path.with_extension("sqlite.decoded");
    {
        use tokio::io::AsyncWriteExt;
        let mut f = tokio::fs::File::create(&decoded).await?;
        f.write_all(raw).await?;
        f.sync_all().await?;
    }
    tokio::fs::rename(&decoded, &cfg.db_path).await?;
    // The rename itself must survive a power loss too: without the dir
    // fsync the new database can vanish and the next boot sees "no local
    // file", restores again (or, worse, starts fresh if the bucket moved).
    fsync_parent(&cfg.db_path).await?;
    // The bytes are durable now: record the sidecar so the lineage gate
    // adopts this database. Before the rename it would name bytes that may
    // never land; after, a crash leaves at worst a stale sidecar, which the
    // crash-window rule repairs.
    write_sidecar(&cfg.sidecar_path(), &sha256_hex(raw)).await?;
    tracing::info!(path = %cfg.db_path.display(), "outer state restored from bucket");
    Ok(())
}

/// The checksum a snapshot's metadata records for the raw database its
/// packed bytes decode to: the live key's meta, or a history copy's
/// `<key>.meta.json` companion. `None` means the snapshot predates
/// checksums (or its companion never landed).
async fn snapshot_checksum(
    store: &Store,
    cfg: &SnapshotConfig,
    key: &str,
) -> anyhow::Result<Option<String>> {
    let meta_key = if key == cfg.state_key() {
        cfg.meta_key()
    } else {
        format!("{key}.meta.json")
    };
    match store.get(&meta_key).await? {
        None => Ok(None),
        Some(bytes) => Ok(serde_json::from_slice::<serde_json::Value>(&bytes)
            .unwrap_or_default()
            .get("sha256")
            .and_then(|s| s.as_str())
            .map(str::to_owned)),
    }
}

/// Options for `outer state restore --force`.
#[derive(Clone, Debug)]
pub struct RestoreOpts {
    /// Snapshot key to restore; the live snapshot when `None`. A custom key
    /// must be the live key or a `history/` copy, so a typo can't land an
    /// unrelated bucket object as the database.
    pub key: Option<String>,
    /// Bless a snapshot whose metadata records no checksum. A recorded
    /// checksum that mismatches always refuses.
    pub no_verify: bool,
}

/// What a force restore did, for the CLI to print.
#[derive(Clone, Debug)]
pub struct RestoreReport {
    /// The snapshot key restored.
    pub key: String,
    /// Where the previous database moved, if one existed.
    pub backup: Option<PathBuf>,
    /// Packed bytes downloaded.
    pub bytes: u64,
    /// Raw database bytes restored.
    pub raw_bytes: usize,
    /// sha256 of the restored database.
    pub sha256: String,
}

/// Restore the platform SQLite from the bucket snapshot even when a local
/// database exists: the default key is the live snapshot, `--key` picks a
/// history copy (see `outer state list`). Verifies the checksum before
/// replacing anything; moves the existing database aside to
/// `outer.sqlite.pre-restore-<UTC timestamp>-<pid>` instead of deleting it;
/// and refuses while a server holds the database (the exclusive [`DbLock`]
/// fails), so a restore never races a running outer.
pub async fn force_restore(
    store: &Store,
    cfg: &SnapshotConfig,
    opts: &RestoreOpts,
) -> anyhow::Result<RestoreReport> {
    let _exclusive = DbLock::exclusive(cfg)?;
    let key = match opts.key.as_deref() {
        None => cfg.state_key(),
        Some(key) if key == cfg.state_key() => key.to_string(),
        Some(key) if key.starts_with(&cfg.history_prefix()) && key.ends_with(".sqlite.zst") => {
            key.to_string()
        }
        Some(key) => {
            anyhow::bail!("refusing to restore {key:?}: not a snapshot key (pick one from `outer state list`)")
        }
    };
    let expected = snapshot_checksum(store, cfg, &key).await?;
    let partial = cfg.db_path.with_extension("sqlite.restoring");
    let download = async {
        download_with_retry(store, &key, &partial).await?;
        read_and_verify(&partial, &key, expected.as_deref(), opts.no_verify).await
    }
    .await;
    let _ = tokio::fs::remove_file(&partial).await;
    let (bytes, raw) = download.map_err(|e| {
        if is_not_found(&e) {
            anyhow::anyhow!("no snapshot at {key} (see `outer state list`)")
        } else {
            e
        }
    })?;
    let backup = if cfg.db_path.exists() {
        Some(move_aside_db(cfg).await?)
    } else {
        None
    };
    if let Err(e) = place_restored_db(cfg, &raw).await {
        if let Some(backup) = backup.as_ref() {
            return Err(e.context(format!(
                "download verified but replacing the database failed; the previous database is intact at {}",
                backup.display()
            )));
        }
        return Err(e);
    }
    let sha256 = sha256_hex(&raw);
    Ok(RestoreReport {
        key,
        backup,
        bytes,
        raw_bytes: raw.len(),
        sha256,
    })
}

/// Move the live database (plus any WAL sidecars) aside to
/// `outer.sqlite.pre-restore-<UTC timestamp>-<pid>`, so a restore never
/// deletes local state. The pid keeps two restores in one second apart.
async fn move_aside_db(cfg: &SnapshotConfig) -> anyhow::Result<PathBuf> {
    let stamp = chrono::Utc::now().format("%Y-%m-%dT%H-%M-%SZ");
    let target = PathBuf::from(format!(
        "{}.pre-restore-{stamp}-{}",
        cfg.db_path.display(),
        std::process::id()
    ));
    tokio::fs::rename(&cfg.db_path, &target).await?;
    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = PathBuf::from(format!("{}{suffix}", cfg.db_path.display()));
        if sidecar.exists() {
            let dest = PathBuf::from(format!("{}{suffix}", target.display()));
            tokio::fs::rename(&sidecar, &dest).await?;
        }
    }
    fsync_parent(&target).await?;
    tracing::info!(from = %cfg.db_path.display(), to = %target.display(), "moved existing database aside for restore");
    Ok(target)
}

/// One restorable snapshot for `outer state list`.
#[derive(Clone, Debug)]
pub struct SnapshotEntry {
    /// The full bucket key: the live snapshot or a `history/` copy.
    pub key: String,
    /// When the snapshot was filed: the metadata timestamp, else the
    /// timestamp baked into a history key name, else `None` (unknown).
    pub written_at: Option<String>,
}

/// Every restorable snapshot key with its timestamp: the live snapshot plus
/// the `history/` copies. Companions (`*.meta.json`) and the owner claim are
/// not snapshots and never listed.
pub async fn list_snapshots(
    store: &Store,
    cfg: &SnapshotConfig,
) -> anyhow::Result<Vec<SnapshotEntry>> {
    let mut out = Vec::new();
    for key in store.list(&format!("{}/", cfg.key_prefix)).await? {
        let live = key == cfg.state_key();
        let history = key.starts_with(&cfg.history_prefix()) && key.ends_with(".sqlite.zst");
        if !live && !history {
            continue;
        }
        out.push(SnapshotEntry {
            written_at: snapshot_written_at(store, cfg, &key).await?,
            key,
        });
    }
    out.sort_by(|a, b| a.key.cmp(&b.key));
    Ok(out)
}

async fn snapshot_written_at(
    store: &Store,
    cfg: &SnapshotConfig,
    key: &str,
) -> anyhow::Result<Option<String>> {
    let meta_key = if key == cfg.state_key() {
        cfg.meta_key()
    } else {
        format!("{key}.meta.json")
    };
    if let Some(bytes) = store.get(&meta_key).await? {
        let ts = serde_json::from_slice::<serde_json::Value>(&bytes)
            .unwrap_or_default()
            .get("written_at")
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        if ts.is_some() {
            return Ok(ts);
        }
    }
    Ok(name_timestamp(key, &cfg.history_prefix()))
}

/// Timestamps baked into history key names: daily
/// `<prefix><UTC yyyy-mm-dd>.sqlite.zst`, legacy hourly
/// `<prefix><UTC yyyy-mm-ddTHH>.sqlite.zst`, and release
/// `<prefix>release-<UTC ts>-<sha>.sqlite.zst`. Pure for testing.
fn name_timestamp(key: &str, history_prefix: &str) -> Option<String> {
    let rest = key.strip_prefix(history_prefix)?;
    let stem = rest.strip_suffix(".sqlite.zst")?;
    if parse_day_stamp(stem).is_some() || parse_hour_stamp(stem).is_some() {
        return Some(stem.to_string());
    }
    let dated = stem.strip_prefix("release-")?;
    let (ts, _sha) = dated.rsplit_once('-')?;
    if chrono::NaiveDateTime::parse_from_str(ts, "%Y-%m-%dT%H-%M-%SZ").is_ok() {
        return Some(ts.to_string());
    }
    None
}

/// Background sync: poll `data_version` on a dedicated connection, then
/// snapshot on the debounce / min-interval schedule from the module docs.
pub fn spawn_sync_task(sync: StateSync, pool: SqlitePool, store: Store, cfg: SnapshotConfig) {
    tokio::spawn(async move {
        let mut conn = match pool.acquire().await {
            Ok(c) => c.detach(),
            Err(e) => {
                tracing::error!(error = %e, "state sync: no dedicated connection; snapshots disabled");
                return;
            }
        };
        let mut last_version: Option<i64> = None;
        let mut dirty_since: Option<Instant> = None;
        let mut last_upload = Instant::now() - MIN_INTERVAL;
        loop {
            tokio::time::sleep(POLL).await;
            if let Ok(v) = sqlx::query_scalar::<_, i64>("PRAGMA data_version")
                .fetch_one(&mut conn)
                .await
            {
                if last_version.is_some_and(|prev| prev != v) {
                    sync.mark_dirty();
                }
                last_version = Some(v);
            }
            if !sync.is_dirty() {
                dirty_since = None;
                continue;
            }
            let since = dirty_since.get_or_insert_with(Instant::now);
            if !should_upload(true, Some(*since), last_upload, Instant::now()) {
                continue;
            }
            match sync.snapshot_now(&pool, &store, &cfg).await {
                Ok(_) => {
                    last_upload = Instant::now();
                    dirty_since = None;
                }
                Err(e) => tracing::warn!(error = %e, "state snapshot failed"),
            }
        }
    });
}

/// Pure upload gate (injected clock, no I/O): dirty, quiet for DEBOUNCE, and
/// MIN_INTERVAL since the last upload. Unit-tested with explicit Instants.
fn should_upload(
    dirty: bool,
    dirty_since: Option<Instant>,
    last_upload: Instant,
    now: Instant,
) -> bool {
    dirty
        && dirty_since.is_some_and(|since| now.duration_since(since) >= DEBOUNCE)
        && now.duration_since(last_upload) >= MIN_INTERVAL
}

/// Final snapshot on graceful shutdown.
pub async fn final_snapshot(
    sync: &StateSync,
    pool: &SqlitePool,
    store: &Store,
    cfg: &SnapshotConfig,
) {
    if let Err(e) = sync.snapshot_now(pool, store, cfg).await {
        tracing::warn!(error = %e, "final state snapshot failed");
    }
}

#[cfg(test)]
mod tests {
    use super::{should_upload, snapshot_tmp_paths, DEBOUNCE, MIN_INTERVAL};
    use std::time::Instant;
    fn test_cfg(dir: &std::path::Path, host: &str) -> super::SnapshotConfig {
        super::SnapshotConfig {
            db_path: dir.join("outer.sqlite"),
            key_prefix: "outer/state".into(),
            host_id: host.into(),
        }
    }

    async fn test_pool(path: &std::path::Path) -> sqlx::SqlitePool {
        let url = format!("sqlite:{0}?mode=rwc", path.display());
        let pool = sqlx::SqlitePool::connect(&url)
            .await
            .expect("test database");
        // Seeded once; a reopened database already has the table.
        let exists: bool = sqlx::query_scalar(
            "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type = 'table' AND name = 'kv'",
        )
        .fetch_one(&pool)
        .await
        .expect("table probe");
        if !exists {
            sqlx::query("CREATE TABLE kv (k TEXT PRIMARY KEY, v TEXT)")
                .execute(&pool)
                .await
                .expect("test table");
            sqlx::query("INSERT INTO kv (k, v) VALUES ('a', '1')")
                .execute(&pool)
                .await
                .expect("seed row");
        }
        pool
    }

    /// Snapshot then restore round-trips the database through the store:
    /// delete the local file, boot again, the row is back.
    #[tokio::test]
    async fn snapshot_restore_roundtrip() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = super::Store::memory();
        let cfg = test_cfg(dir.path(), "host-1");
        let pool = test_pool(&cfg.db_path).await;
        let sync = super::StateSync::new("host-1");
        sync.claim(&store, &cfg).await.expect("claim");
        let bytes = sync
            .snapshot_now(&pool, &store, &cfg)
            .await
            .expect("snapshot");
        assert!(bytes > 0, "a seeded database uploads bytes");
        pool.close().await;
        tokio::fs::remove_file(&cfg.db_path)
            .await
            .expect("remove local db");
        assert!(super::restore_if_missing(&store, &cfg)
            .await
            .expect("restore"));
        let pool =
            sqlx::SqlitePool::connect(&format!("sqlite:{0}?mode=rwc", cfg.db_path.display()))
                .await
                .expect("reopen");
        let v: String = sqlx::query_scalar("SELECT v FROM kv WHERE k = 'a'")
            .fetch_one(&pool)
            .await
            .expect("row restored");
        assert_eq!(v, "1");
        pool.close().await;
    }

    /// Unchanged bytes upload nothing: the second snapshot skips and keeps
    /// the real upload age instead of refreshing it.
    #[tokio::test]
    async fn identical_snapshot_skips_upload() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = super::Store::memory();
        let cfg = test_cfg(dir.path(), "host-1");
        let pool = test_pool(&cfg.db_path).await;
        let sync = super::StateSync::new("host-1");
        sync.claim(&store, &cfg).await.expect("claim");
        assert!(sync.snapshot_now(&pool, &store, &cfg).await.expect("first") > 0);
        let first_upload = sync.snapshot_status().last_upload_secs_ago;
        assert!(first_upload.is_some());
        assert_eq!(
            sync.snapshot_now(&pool, &store, &cfg)
                .await
                .expect("resnapshot"),
            0
        );
        assert!(sync.snapshot_status().last_error.is_none());
        // A write changes the bytes, so the next snapshot uploads again.
        sqlx::query("INSERT INTO kv (k, v) VALUES ('b', '2')")
            .execute(&pool)
            .await
            .expect("new row");
        sync.mark_dirty();
        assert!(
            sync.snapshot_now(&pool, &store, &cfg)
                .await
                .expect("after write")
                > 0
        );
        pool.close().await;
    }

    /// The owner fence: once another host claims the bucket, this host's
    /// uploads refuse instead of overwriting the new owner's state.
    #[tokio::test]
    async fn owner_fence_refuses_after_another_host_claims() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = super::Store::memory();
        let cfg = test_cfg(dir.path(), "host-1");
        let pool = test_pool(&cfg.db_path).await;
        let first = super::StateSync::new("host-1");
        first.claim(&store, &cfg).await.expect("first claim");
        assert!(
            first
                .snapshot_now(&pool, &store, &cfg)
                .await
                .expect("first upload")
                > 0
        );
        let second = super::StateSync::new("host-2");
        second.claim(&store, &cfg).await.expect("second claim");
        let err = first
            .snapshot_now(&pool, &store, &cfg)
            .await
            .expect_err("fenced upload must fail");
        assert!(
            format!("{err:#}").contains("owned by another host"),
            "unexpected: {err:#}"
        );
        assert!(!first.is_owner());
        // The new owner's first upload of unchanged data is an identical-hash
        // skip (it seeded the hash from the meta it claimed over), so change
        // the data to prove it can upload.
        sqlx::query("CREATE TABLE after_handover (x INTEGER)")
            .execute(&pool)
            .await
            .expect("write");
        assert!(
            second
                .snapshot_now(&pool, &store, &cfg)
                .await
                .expect("owner uploads")
                > 0
        );
        pool.close().await;
    }

    /// Boot keeps the local file when it exists: no download, no overwrite.
    #[tokio::test]
    async fn restore_skipped_when_local_exists() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = super::Store::memory();
        let cfg = test_cfg(dir.path(), "host-1");
        // A snapshot exists in the bucket, but the local file wins.
        let pool = test_pool(&cfg.db_path).await;
        let sync = super::StateSync::new("host-1");
        sync.claim(&store, &cfg).await.expect("claim");
        sync.snapshot_now(&pool, &store, &cfg)
            .await
            .expect("snapshot");
        pool.close().await;
        let sentinel = b"local file stays".to_vec();
        tokio::fs::write(&cfg.db_path, &sentinel)
            .await
            .expect("sentinel");
        assert!(!super::restore_if_missing(&store, &cfg).await.expect("skip"));
        assert_eq!(tokio::fs::read(&cfg.db_path).await.expect("read"), sentinel);
    }

    /// No snapshot in the bucket starts fresh: restore reports false, and a
    /// later claim seeds generation 0 without refusing the boot.
    #[tokio::test]
    async fn restore_empty_bucket_starts_fresh() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = super::Store::memory();
        let cfg = test_cfg(dir.path(), "host-1");
        assert!(!super::restore_if_missing(&store, &cfg)
            .await
            .expect("fresh start"));
        super::StateSync::new("host-1")
            .claim(&store, &cfg)
            .await
            .expect("first-boot claim");
    }

    /// Every snapshot run gets its own temp names — two runs never share a
    /// path, so overlapping sync-tick and shutdown snapshots cannot
    /// truncate or read each other's bytes.
    #[test]
    fn snapshot_tmp_paths_are_unique_per_run() {
        let dir = std::path::Path::new("/data");
        let (a_sqlite, a_zst) = snapshot_tmp_paths(dir);
        let (b_sqlite, b_zst) = snapshot_tmp_paths(dir);
        assert_ne!(a_sqlite, b_sqlite);
        assert_ne!(a_zst, b_zst);
        assert_ne!(a_sqlite, a_zst);
        for path in [&a_sqlite, &a_zst, &b_sqlite, &b_zst] {
            assert_eq!(path.parent(), Some(dir));
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            assert!(name.starts_with(".snapshot-"), "{name}");
        }
    }

    /// Injected-clock gate: nothing uploads before its time, whatever the
    /// wall clock says. Pure function on explicit Instants — no sleeps.
    #[test]
    fn upload_gate_needs_quiet_and_interval() {
        let now = Instant::now();
        let old_upload = now - MIN_INTERVAL;
        // Clean is never uploaded, however stale the last one is.
        assert!(!should_upload(false, None, old_upload, now));
        assert!(!should_upload(false, Some(now - DEBOUNCE), old_upload, now));
        // Dirty but still settling.
        assert!(!should_upload(true, Some(now), old_upload, now));
        // Quiet long enough, but the last upload was just now.
        // Boundaries are inclusive: exactly quiet / exactly due uploads.
        assert!(should_upload(
            true,
            Some(now - DEBOUNCE - std::time::Duration::from_nanos(1)),
            now - MIN_INTERVAL,
            now
        ));
    }

    fn sidecar_path(cfg: &super::SnapshotConfig) -> std::path::PathBuf {
        let mut path = cfg.db_path.as_os_str().to_owned();
        path.push(".snapshot-sha");
        std::path::PathBuf::from(path)
    }

    async fn live_bytes(store: &super::Store, cfg: &super::SnapshotConfig) -> Vec<u8> {
        let key = format!("{}/outer.sqlite.zst", cfg.key_prefix);
        store
            .get(&key)
            .await
            .expect("read live snapshot")
            .expect("live snapshot exists")
    }

    /// One claimed host with one uploaded snapshot; the tempdir is returned
    /// so the database file outlives the pool.
    async fn seed_store() -> (
        tempfile::TempDir,
        super::Store,
        super::SnapshotConfig,
        sqlx::SqlitePool,
    ) {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = super::Store::memory();
        let cfg = test_cfg(dir.path(), "host-1");
        let pool = test_pool(&cfg.db_path).await;
        let sync = super::StateSync::new("host-1");
        sync.claim(&store, &cfg).await.expect("claim");
        sync.snapshot_now(&pool, &store, &cfg)
            .await
            .expect("first upload");
        (dir, store, cfg, pool)
    }

    /// Wrong bucket: the local DB and sidecar belong to bucket A, but the
    /// config now points at bucket B holding a different snapshot. The
    /// upload must be refused and B's snapshot left untouched.
    #[tokio::test]
    async fn wrong_bucket_upload_is_refused() {
        let (_dir, local, cfg, pool) = seed_store().await;
        let sync = super::StateSync::new("host-1");
        sync.claim(&local, &cfg).await.expect("claim");

        // Bucket B holds a different snapshot: seed, diverge the database,
        // upload again under a fresh sync (a rebooted host).
        let (_other_dir, remote, other_cfg, other_pool) = seed_store().await;
        sqlx::query("INSERT INTO kv (k, v) VALUES ('b', '2')")
            .execute(&other_pool)
            .await
            .expect("diverge");
        let other_sync = super::StateSync::new("host-1");
        other_sync.claim(&remote, &other_cfg).await.expect("claim");
        other_sync
            .snapshot_now(&other_pool, &remote, &other_cfg)
            .await
            .expect("remote upload");
        other_pool.close().await;
        let before = live_bytes(&remote, &other_cfg).await;

        // Same local DB, now pointed at bucket B: refuse, no write.
        let err = sync
            .snapshot_now(&pool, &remote, &cfg)
            .await
            .expect_err("wrong-bucket upload must be refused");
        assert!(
            format!("{err:#}").contains("refusing"),
            "unexpected: {err:#}"
        );
        assert_eq!(live_bytes(&remote, &cfg).await, before);
        pool.close().await;
    }

    /// A fresh local DB with no sidecar must not upload over a bucket that
    /// already holds a snapshot (the wrong-bucket boot that started fresh).
    #[tokio::test]
    async fn fresh_local_db_does_not_upload_over_a_bucket_snapshot() {
        let (_dir, store, cfg, pool) = seed_store().await;
        pool.close().await;
        let before = live_bytes(&store, &cfg).await;

        let fresh = tempfile::tempdir().expect("temp dir");
        let fresh_cfg = test_cfg(fresh.path(), "host-1");
        let fresh_pool = test_pool(&fresh_cfg.db_path).await;
        // A wrong-bucket boot starts a *different* database: same schema,
        // different bytes (otherwise the crash-window rule would — rightly —
        // read this as the bucket's own bytes).
        sqlx::query("INSERT INTO kv (k, v) VALUES ('fresh', '1')")
            .execute(&fresh_pool)
            .await
            .expect("fresh row");
        let fresh_sync = super::StateSync::new("host-1");
        let err = fresh_sync
            .snapshot_now(&fresh_pool, &store, &fresh_cfg)
            .await
            .expect_err("fresh local over a bucket snapshot must be refused");
        assert!(
            format!("{err:#}").contains("refusing"),
            "unexpected: {err:#}"
        );
        assert_eq!(live_bytes(&store, &cfg).await, before);
        fresh_pool.close().await;
    }

    /// Steady state advances the sidecar: after an upload it names the sha
    /// the bucket meta records. (Checked inside the history test, which
    /// already seeds and uploads.)
    async fn assert_sidecar_matches_meta(store: &super::Store, cfg: &super::SnapshotConfig) {
        let sidecar = tokio::fs::read_to_string(sidecar_path(cfg))
            .await
            .expect("sidecar written after upload");
        let meta_key = format!("{}/outer.sqlite.meta.json", cfg.key_prefix);
        let meta: serde_json::Value = serde_json::from_slice(
            &store
                .get(&meta_key)
                .await
                .expect("read meta")
                .expect("meta exists"),
        )
        .expect("meta json");
        assert_eq!(
            sidecar.trim(),
            meta.get("sha256")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
        );
    }

    /// A crash between the upload and the sidecar write must not wedge the
    /// next upload (the bucket already holds these bytes: the retry repairs
    /// the sidecar) — but a changed database with a stale sidecar stays
    /// refused, since the bucket holds something this host cannot prove it
    /// wrote.
    #[tokio::test]
    async fn crash_window_recovers_then_changed_db_refuses() {
        let (_dir, store, cfg, pool) = seed_store().await;
        pool.close().await;
        let stale = "0".repeat(64);

        // Reboot with a stale sidecar and an unchanged database: allowed,
        // and the sidecar is repaired to the bucket's sha.
        tokio::fs::write(sidecar_path(&cfg), &stale)
            .await
            .expect("stale sidecar");
        let pool = test_pool(&cfg.db_path).await;
        let reboot = super::StateSync::new("host-1");
        reboot.claim(&store, &cfg).await.expect("claim");
        reboot
            .snapshot_now(&pool, &store, &cfg)
            .await
            .expect("crash recovery must not wedge uploads");
        assert_sidecar_matches_meta(&store, &cfg).await;

        // ... but a local change with a stale sidecar stays refused, and the
        // bucket keeps the pre-crash snapshot.
        let before = live_bytes(&store, &cfg).await;
        tokio::fs::write(sidecar_path(&cfg), &stale)
            .await
            .expect("stale sidecar");
        sqlx::query("INSERT INTO kv (k, v) VALUES ('b', '2')")
            .execute(&pool)
            .await
            .expect("local change after the crash");
        let reboot = super::StateSync::new("host-1");
        reboot.claim(&store, &cfg).await.expect("claim");
        let err = reboot
            .snapshot_now(&pool, &store, &cfg)
            .await
            .expect_err("changed db with a stale sidecar must be refused");
        assert!(
            format!("{err:#}").contains("refusing"),
            "unexpected: {err:#}"
        );
        assert_eq!(live_bytes(&store, &cfg).await, before);
        pool.close().await;
    }

    fn history_key_at(days_ago: i64) -> String {
        let day = (chrono::Utc::now() - chrono::Duration::days(days_ago))
            .format("%Y-%m-%d")
            .to_string();
        format!("outer/state/history/{day}.sqlite.zst")
    }
    fn legacy_hour_key_at(days_ago: i64, hour: u32) -> String {
        let day = (chrono::Utc::now() - chrono::Duration::days(days_ago))
            .format("%Y-%m-%d")
            .to_string();
        format!("outer/state/history/{day}T{hour:02}.sqlite.zst")
    }
    /// An upload files a daily history copy (first copy per UTC day wins)
    /// while the live key keeps advancing, and the same upload prunes: only
    /// the newest 3 daily copies and 3 release copies stay, legacy hourly
    /// copies all go, unknown keys stay, and the live key is never touched.
    #[tokio::test]
    async fn daily_history_copy_and_prune() {
        let (_dir, store, cfg, pool) = seed_store().await;
        let sync = super::StateSync::new("host-1");
        sync.claim(&store, &cfg).await.expect("claim");
        let first_live = live_bytes(&store, &cfg).await;

        // Seeded old copies the coming upload must prune (or keep): three
        // past daily keepers plus overflow, legacy hourly shapes, and junk.
        let seeds = [5, 4, 3, 2];
        for &days in &seeds {
            store
                .put(&history_key_at(days), b"old".to_vec())
                .await
                .expect("seed old history");
        }
        for (days, hour) in [(40, 6), (1, 7)] {
            store
                .put(&legacy_hour_key_at(days, hour), b"old".to_vec())
                .await
                .expect("seed legacy hourly history");
        }
        let release = "outer/state/history/release-2026-01-01T00-00-00Z-abc123.sqlite.zst";
        store
            .put(release, b"release".to_vec())
            .await
            .expect("seed release copy");
        store
            .put("outer/state/history/junk.sqlite.zst", b"junk".to_vec())
            .await
            .expect("seed unknown key");

        sqlx::query("INSERT INTO kv (k, v) VALUES ('b', '2')")
            .execute(&pool)
            .await
            .expect("new row");
        sync.snapshot_now(&pool, &store, &cfg)
            .await
            .expect("second upload");
        let second_live = live_bytes(&store, &cfg).await;
        assert_ne!(second_live, first_live);

        let keys = store
            .list("outer/state/history/")
            .await
            .expect("list history");
        // The two uploads wrote today's copy (the seed wrote the first one,
        // the second upload saw the day already filed): it holds uploaded
        // bytes, and only it plus the seeded keys checked below may exist
        // outside release/junk/companions.
        let seeds: Vec<String> = seeds.into_iter().map(history_key_at).collect();
        let today = history_key_at(0);
        let daily: Vec<&String> = keys
            .iter()
            .filter(|k| {
                !k.contains("release-")
                    && !k.ends_with("junk.sqlite.zst")
                    && !k.ends_with(".meta.json")
                    && !seeds.contains(k)
            })
            .collect();
        assert_eq!(
            daily,
            vec![&today],
            "one daily copy for today; have {keys:?}"
        );
        let bytes = store
            .get(today.as_str())
            .await
            .expect("read history")
            .expect("history copy");
        assert!(
            bytes == first_live || bytes == second_live,
            "history holds only uploaded bytes: {today}"
        );
        // Prune: the newest 3 daily copies stay (today plus the two newest
        // seeds), older seeds and every legacy hourly copy go, release and
        // unknown keys stay, the live key advances untouched.
        for kept in [
            history_key_at(2),
            history_key_at(3),
            today.clone(),
            release.to_string(),
            "outer/state/history/junk.sqlite.zst".to_string(),
        ] {
            assert!(keys.contains(&kept), "kept {kept}; have {keys:?}");
        }
        for dropped in [
            history_key_at(4),
            history_key_at(5),
            legacy_hour_key_at(40, 6),
            legacy_hour_key_at(1, 7),
        ] {
            assert!(!keys.contains(&dropped), "dropped {dropped}; have {keys:?}");
        }
        assert_sidecar_matches_meta(&store, &cfg).await;
        pool.close().await;
    }

    /// A store failure during restore is fatal, never "no snapshot": booting
    /// past it would start fresh and upload over the good snapshot.
    #[tokio::test]
    async fn restore_refuses_boot_on_store_errors() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = super::Store::memory();
        let cfg = test_cfg(dir.path(), "host-1");
        store.fail_next(1, "html proxy page");
        let partial = dir.path().join("x.restoring");
        let err = super::try_restore_once(&store, &cfg, &partial)
            .await
            .expect_err("store errors must fail the restore");
        assert!(
            format!("{err:#}").contains("html proxy page"),
            "unexpected: {err:#}"
        );
    }
    /// The lineage gate, all cases: absent bucket uploads, a matching
    /// sidecar uploads, a matching local hash uploads (crash window), and
    /// everything else — including a snapshot with no readable sha and a
    /// sidecar-less database facing a snapshot — refuses.
    #[test]
    fn lineage_gate_decisions() {
        use super::{check_lineage, BucketSnapshot};
        assert!(check_lineage(&BucketSnapshot::Absent, None, "abc").is_ok());
        assert!(check_lineage(&BucketSnapshot::Absent, Some("stale"), "abc").is_ok());
        let present = |sha: Option<&str>| BucketSnapshot::Present {
            sha: sha.map(str::to_string),
            instance: Some("host-1".to_string()),
            lineage: true,
        };
        assert!(check_lineage(&present(Some("abc")), Some("abc"), "abc").is_ok());
        // Same bytes, stale sidecar: the crash window recovers.
        assert!(check_lineage(&present(Some("abc")), Some("stale"), "abc").is_ok());
        assert!(check_lineage(&present(Some("abc")), None, "abc").is_ok());
        // Wrong bucket: neither matches.
        assert!(check_lineage(&present(Some("abc")), Some("stale"), "xyz").is_err());
        assert!(check_lineage(&present(Some("abc")), None, "xyz").is_err());
        // A snapshot whose identity cannot be read is never safe to
        // overwrite, even when the local database claims it.
        assert!(check_lineage(&present(None), Some("abc"), "abc").is_err());
        assert!(check_lineage(&present(None), None, "abc").is_err());
    }

    /// Prune selection: the newest 3 daily copies stay, every legacy hourly
    /// copy goes, the newest 3 release copies stay, unknown keys are never
    /// selected. Pure over the key list — no clock involved.
    #[test]
    fn history_prune_selects_dailies_releases_and_legacy_hourly() {
        use super::select_history_prune;
        let prefix = "outer/state/history/";
        let day_key = |day: &str| format!("{prefix}{day}.sqlite.zst");
        let release_key = |ts: &str, sha: &str| format!("{prefix}release-{ts}-{sha}.sqlite.zst");
        let keys = vec![
            day_key("2026-11-10"),
            day_key("2026-11-11"),
            day_key("2026-11-12"),
            day_key("2026-11-13"),
            day_key("2026-11-14"),
            format!("{prefix}2026-11-14T15.sqlite.zst"),
            format!("{prefix}2026-01-01T00.sqlite.zst"),
            release_key("2026-01-01T00-00-00Z", "abc123"),
            release_key("2026-06-01T00-00-00Z", "def456"),
            release_key("2026-11-01T00-00-00Z", "aaa111"),
            release_key("2026-11-14T15-04-22Z", "bbb222"),
            format!("{prefix}junk.sqlite.zst"),
            format!("{prefix}release-junk.sqlite.zst"),
        ];
        let delete = select_history_prune(&keys, prefix);
        // Dailies keep 11-12/11-13/11-14; both legacy hourly shapes go even
        // though one is from the newest day; releases keep the newest 3;
        // junk and a malformed `release-*` key stay.
        assert_eq!(
            delete,
            vec![
                format!("{prefix}2026-01-01T00.sqlite.zst"),
                day_key("2026-11-10"),
                day_key("2026-11-11"),
                format!("{prefix}2026-11-14T15.sqlite.zst"),
                release_key("2026-01-01T00-00-00Z", "abc123"),
            ]
        );
    }

    /// The pre-release copy files the live snapshot under a
    /// `history/release-<timestamp>-<sha>` key, and skips (no error) when
    /// the bucket holds no snapshot yet.
    #[tokio::test]
    async fn release_copy_files_and_skips() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = super::Store::memory();
        let cfg = test_cfg(dir.path(), "host-1");
        let now = chrono::DateTime::parse_from_rfc3339("2026-11-14T15:04:22Z")
            .expect("fixed now")
            .to_utc();
        assert_eq!(
            super::release_copy(&store, &cfg, "abc123", now)
                .await
                .expect("skip is not an error"),
            None
        );
        let pool = test_pool(&cfg.db_path).await;
        let sync = super::StateSync::new("host-1");
        sync.claim(&store, &cfg).await.expect("claim");
        sync.snapshot_now(&pool, &store, &cfg)
            .await
            .expect("upload");
        pool.close().await;
        let key = super::release_copy(&store, &cfg, "abc123", now)
            .await
            .expect("copy")
            .expect("key");
        assert_eq!(
            key,
            "outer/state/history/release-2026-11-14T15-04-22Z-abc123.sqlite.zst"
        );
        assert_eq!(
            store
                .get(&key)
                .await
                .expect("read copy")
                .expect("copy bytes"),
            live_bytes(&store, &cfg).await
        );
        assert!(super::release_copy(&store, &cfg, "not a sha!!", now)
            .await
            .is_err());
    }
    /// `adopt_lineage` writes the sidecar from the bucket meta when the
    /// instance matches, refuses loudly on a mismatch or a missing database,
    /// and no-ops when the sidecar already exists.
    #[tokio::test]
    async fn adopt_lineage_decisions() {
        let (_dir, store, cfg, pool) = seed_store().await;
        pool.close().await;
        tokio::fs::remove_file(sidecar_path(&cfg))
            .await
            .expect("drop sidecar");

        // Happy path: instance matches, sidecar written from the meta sha.
        assert_eq!(
            super::adopt_lineage(&store, &cfg, "host-1")
                .await
                .expect("adopt"),
            super::AdoptOutcome::Adopted
        );
        assert_sidecar_matches_meta(&store, &cfg).await;

        // Sidecar present: exit-0 no-op, never rewritten.
        assert_eq!(
            super::adopt_lineage(&store, &cfg, "host-1")
                .await
                .expect("no-op"),
            super::AdoptOutcome::AlreadyAdopted
        );

        // Foreign instance: non-zero refusal naming both sides.
        tokio::fs::remove_file(sidecar_path(&cfg))
            .await
            .expect("drop sidecar");
        let err = super::adopt_lineage(&store, &cfg, "host-2")
            .await
            .expect_err("foreign instance must refuse");
        assert!(format!("{err:#}").contains("host-2"), "unexpected: {err:#}");
        assert!(!sidecar_path(&cfg).exists());

        // No local database: non-zero refusal, restore owns this case.
        let missing = test_cfg(std::path::Path::new("/nonexistent-dir-xyz"), "host-1");
        let err = super::adopt_lineage(&store, &missing, "host-1")
            .await
            .expect_err("missing DB must refuse");
        assert!(
            format!("{err:#}").contains("no local database"),
            "unexpected: {err:#}"
        );
    }

    /// Simulate a pre-lineage binary's upload: same state bytes and meta
    /// shape, but no `lineage` marker, with `instance` naming the writer.
    async fn legacy_upload(
        store: &super::Store,
        cfg: &super::SnapshotConfig,
        pool: &sqlx::SqlitePool,
        instance: &str,
    ) {
        let dir = cfg.db_path.parent().expect("db dir");
        let tmp = dir.join(format!(".legacy-{}.sqlite", uuid::Uuid::new_v4()));
        let target = tmp.to_str().expect("utf8");
        let sql = format!("VACUUM INTO '{}'", target.replace('\'', "''"));
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .execute(pool)
            .await
            .expect("vacuum");
        let raw = tokio::fs::read(&tmp).await.expect("read dump");
        let _ = tokio::fs::remove_file(&tmp).await;
        let hash = super::sha256_hex(&raw);
        let packed = zstd::encode_all(&raw[..], 3).expect("zstd");
        let packed_len = packed.len();
        store
            .put(&format!("{}/outer.sqlite.zst", cfg.key_prefix), packed)
            .await
            .expect("legacy state");
        let meta = serde_json::json!({
            "generation": meta_generation(store, cfg).await + 1,
            "written_at": chrono::Utc::now().to_rfc3339(),
            "codec": "zstd",
            "sha256": hash,
            "bytes": packed_len,
            "raw_bytes": raw.len(),
            "instance": instance,
        });
        store
            .put(
                &format!("{}/outer.sqlite.meta.json", cfg.key_prefix),
                serde_json::to_vec(&meta).expect("meta bytes"),
            )
            .await
            .expect("legacy meta");
    }

    /// A legacy (pre-lineage, unmarked) meta from this host adopts on
    /// upload and lands — the upgrade path while an old binary overlaps.
    #[tokio::test]
    async fn legacy_same_instance_adopts_and_lands() {
        let (_dir, store, cfg, pool) = seed_store().await;
        pool.close().await;
        tokio::fs::remove_file(sidecar_path(&cfg))
            .await
            .expect("drop sidecar");
        // The old binary uploads once more after the sidecar was dropped.
        let pool = test_pool(&cfg.db_path).await;
        sqlx::query("INSERT INTO kv (k, v) VALUES ('b', '2')")
            .execute(&pool)
            .await
            .expect("old write");
        legacy_upload(&store, &cfg, &pool, "host-1").await;
        // The newcomer diverges again, then uploads: the gate adopts the
        // legacy sha instead of refusing.
        sqlx::query("INSERT INTO kv (k, v) VALUES ('c', '3')")
            .execute(&pool)
            .await
            .expect("new write");
        let sync = super::StateSync::new("host-1");
        sync.claim(&store, &cfg).await.expect("claim");
        assert!(
            sync.snapshot_now(&pool, &store, &cfg)
                .await
                .expect("legacy adopts and lands")
                > 0
        );
        assert_sidecar_matches_meta(&store, &cfg).await;
        pool.close().await;
    }

    /// A legacy meta from another instance still refuses: adoption keys
    /// off the author, not just the missing marker.
    #[tokio::test]
    async fn legacy_foreign_instance_refuses() {
        let (_dir, store, cfg, pool) = seed_store().await;
        pool.close().await;
        tokio::fs::remove_file(sidecar_path(&cfg))
            .await
            .expect("drop sidecar");
        let pool = test_pool(&cfg.db_path).await;
        sqlx::query("INSERT INTO kv (k, v) VALUES ('b', '2')")
            .execute(&pool)
            .await
            .expect("old write");
        legacy_upload(&store, &cfg, &pool, "host-2").await;
        sqlx::query("INSERT INTO kv (k, v) VALUES ('c', '3')")
            .execute(&pool)
            .await
            .expect("new write");
        let sync = super::StateSync::new("host-1");
        sync.claim(&store, &cfg).await.expect("claim");
        let err = sync
            .snapshot_now(&pool, &store, &cfg)
            .await
            .expect_err("foreign legacy must refuse");
        assert!(
            format!("{err:#}").contains("refusing"),
            "unexpected: {err:#}"
        );
        pool.close().await;
    }

    /// The overlap: the newcomer uploaded (sidecar S1, marked meta), then
    /// the old binary uploaded new bytes with a legacy meta. The next
    /// attempt must re-adopt and land, not wedge on the stale sidecar.
    #[tokio::test]
    async fn overlap_legacy_upload_readopts_and_lands() {
        let (_dir, store, cfg, pool) = seed_store().await;
        sqlx::query("INSERT INTO kv (k, v) VALUES ('b', '2')")
            .execute(&pool)
            .await
            .expect("old write");
        legacy_upload(&store, &cfg, &pool, "host-1").await;
        sqlx::query("INSERT INTO kv (k, v) VALUES ('c', '3')")
            .execute(&pool)
            .await
            .expect("new write");
        let sync = super::StateSync::new("host-1");
        sync.claim(&store, &cfg).await.expect("claim");
        assert!(
            sync.snapshot_now(&pool, &store, &cfg)
                .await
                .expect("re-adopts and lands")
                > 0
        );
        assert_sidecar_matches_meta(&store, &cfg).await;
        pool.close().await;
    }

    /// Rollback safety: the pre-lineage Value-based reader (8906f24) only
    /// `.get()`s known fields, so a lineage-marked meta still boots a
    /// rollback — generation keeps counting through unknown fields.
    #[tokio::test]
    async fn claim_ignores_unknown_meta_fields() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = super::Store::memory();
        let cfg = test_cfg(dir.path(), "host-1");
        let pool = test_pool(&cfg.db_path).await;
        let meta = serde_json::json!({
            "generation": 7u64,
            "written_at": chrono::Utc::now().to_rfc3339(),
            "codec": "zstd",
            "sha256": "abc",
            "bytes": 1u64,
            "raw_bytes": 2u64,
            "instance": "host-1",
            "lineage": 1u64,
            "future": {"nested": true},
        });
        store
            .put(
                &format!("{}/outer.sqlite.meta.json", cfg.key_prefix),
                serde_json::to_vec(&meta).expect("meta bytes"),
            )
            .await
            .expect("marked meta");
        // Sidecar matches the marked sha so the gate passes; the upload
        // then proves `claim` seeded generation 7 through unknown fields.
        tokio::fs::write(sidecar_path(&cfg), "abc\n")
            .await
            .expect("sidecar");
        let sync = super::StateSync::new("host-1");
        sync.claim(&store, &cfg).await.expect("claim parses");
        sqlx::query("INSERT INTO kv (k, v) VALUES ('b', '2')")
            .execute(&pool)
            .await
            .expect("write");
        sync.snapshot_now(&pool, &store, &cfg)
            .await
            .expect("upload");
        assert_eq!(meta_generation(&store, &cfg).await, 8);
        pool.close().await;
    }

    /// Takeover path: restore, modify, upload lands on the restored lineage,
    /// and the generation the claim seeded keeps counting up.
    #[tokio::test]
    async fn restore_modify_upload_keeps_generation_monotonic() {
        let (_dir, store, cfg, pool) = seed_store().await;
        pool.close().await;
        let first_gen = meta_generation(&store, &cfg).await;
        assert_eq!(first_gen, 1);

        // A new host with no local state restores the bucket snapshot.
        let fresh = tempfile::tempdir().expect("temp dir");
        let fresh_cfg = test_cfg(fresh.path(), "host-2");
        assert!(super::restore_if_missing(&store, &fresh_cfg)
            .await
            .expect("restore"));
        let pool = test_pool(&fresh_cfg.db_path).await;
        sqlx::query("INSERT INTO kv (k, v) VALUES ('b', '2')")
            .execute(&pool)
            .await
            .expect("new host writes");
        let sync = super::StateSync::new("host-2");
        sync.claim(&store, &fresh_cfg).await.expect("claim");
        assert!(
            sync.snapshot_now(&pool, &store, &fresh_cfg)
                .await
                .expect("takeover upload lands")
                > 0
        );
        assert_eq!(meta_generation(&store, &fresh_cfg).await, first_gen + 1);
        pool.close().await;
    }

    /// Force restore replaces the live database and keeps the old file: the
    /// sentinel local database moves aside, the restored row is back, and
    /// the sidecar names the bucket sha so uploads resume.
    #[tokio::test]
    async fn force_restore_replaces_and_keeps_old_file() {
        let (_dir, store, cfg, pool) = seed_store().await;
        pool.close().await;
        let sentinel = b"local file stays unless forced".to_vec();
        tokio::fs::write(&cfg.db_path, &sentinel)
            .await
            .expect("sentinel");
        let report = super::force_restore(
            &store,
            &cfg,
            &super::RestoreOpts {
                key: None,
                no_verify: false,
            },
        )
        .await
        .expect("force restore");
        assert_eq!(report.key, format!("{}/outer.sqlite.zst", cfg.key_prefix));
        let backup = report.backup.expect("old file moves aside");
        assert_eq!(
            tokio::fs::read(&backup).await.expect("read backup"),
            sentinel
        );
        assert!(backup
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .starts_with("outer.sqlite.pre-restore-"));
        let pool = test_pool(&cfg.db_path).await;
        let v: String = sqlx::query_scalar("SELECT v FROM kv WHERE k = 'a'")
            .fetch_one(&pool)
            .await
            .expect("row restored");
        assert_eq!(v, "1");
        pool.close().await;
        assert_sidecar_matches_meta(&store, &cfg).await;
    }

    /// A recorded checksum that mismatches refuses, `--no-verify` or not:
    /// swapped or corrupt bytes must never land, and the local file is
    /// untouched.
    #[tokio::test]
    async fn force_restore_checksum_mismatch_refuses() {
        let (_dir, store, cfg, pool) = seed_store().await;
        pool.close().await;
        let live_key = format!("{}/outer.sqlite.zst", cfg.key_prefix);
        // Valid zstd of *other* bytes: decodes fine, hashes differently, so
        // the restore reaches the checksum comparison and refuses there.
        let other = zstd::encode_all(b"other database".as_slice(), 3).expect("encode");
        store
            .put(&live_key, other)
            .await
            .expect("tamper live bytes");
        for no_verify in [false, true] {
            let err = super::force_restore(
                &store,
                &cfg,
                &super::RestoreOpts {
                    key: None,
                    no_verify,
                },
            )
            .await
            .expect_err("mismatch must refuse");
            assert!(
                format!("{err:#}").contains("checksum mismatch"),
                "unexpected: {err:#}"
            );
        }
        // The local database is untouched: the seeded row is still there.
        let pool = test_pool(&cfg.db_path).await;
        let v: String = sqlx::query_scalar("SELECT v FROM kv WHERE k = 'a'")
            .fetch_one(&pool)
            .await
            .expect("local row survives");
        assert_eq!(v, "1");
        pool.close().await;
    }

    /// Boot verifies too: a tampered live snapshot refuses the boot restore
    /// instead of landing corrupt bytes.
    #[tokio::test]
    async fn boot_restore_verifies_live_checksum() {
        let (_dir, store, cfg, pool) = seed_store().await;
        pool.close().await;
        tokio::fs::remove_file(&cfg.db_path)
            .await
            .expect("drop local db");
        let live_key = format!("{}/outer.sqlite.zst", cfg.key_prefix);
        let other = zstd::encode_all(b"other database".as_slice(), 3).expect("encode");
        store
            .put(&live_key, other)
            .await
            .expect("tamper live bytes");
        let err = super::restore_if_missing(&store, &cfg)
            .await
            .expect_err("tampered snapshot must refuse boot");
        assert!(
            format!("{err:#}").contains("checksum mismatch"),
            "unexpected: {err:#}"
        );
        assert!(!cfg.db_path.exists());
    }

    /// A held database lock refuses the force restore: the "server" is the
    /// shared holder, and releasing it lets the restore through.
    #[tokio::test]
    async fn force_restore_running_server_lock_refuses() {
        let (_dir, store, cfg, pool) = seed_store().await;
        pool.close().await;
        let server = super::DbLock::shared(&cfg).expect("server holds the lock");
        let err = super::force_restore(
            &store,
            &cfg,
            &super::RestoreOpts {
                key: None,
                no_verify: false,
            },
        )
        .await
        .expect_err("running server must refuse");
        assert!(
            format!("{err:#}").contains("running"),
            "unexpected: {err:#}"
        );
        assert!(!cfg.db_path.with_extension("sqlite.restoring").exists());
        drop(server);
        super::force_restore(
            &store,
            &cfg,
            &super::RestoreOpts {
                key: None,
                no_verify: false,
            },
        )
        .await
        .expect("restore proceeds once the server is gone");
    }

    /// Lock discipline: shared holders coexist (the release handoff runs two
    /// servers on one database), an exclusive fails while any shared lives,
    /// and a shared fails while an exclusive lives.
    #[test]
    fn db_lock_shared_coexists_exclusive_refuses() {
        let dir = tempfile::tempdir().expect("temp dir");
        let cfg = test_cfg(dir.path(), "host-1");
        let first = super::DbLock::shared(&cfg).expect("first shared");
        let _second = super::DbLock::shared(&cfg).expect("second shared coexists");
        assert!(super::DbLock::exclusive(&cfg).is_err());
        drop(first);
        assert!(super::DbLock::exclusive(&cfg).is_err());
        drop(_second);
        let exclusive = super::DbLock::exclusive(&cfg).expect("exclusive once free");
        assert!(super::DbLock::shared(&cfg).is_err());
        drop(exclusive);
        let _free = super::DbLock::shared(&cfg).expect("shared once free");
    }

    /// A forked child inherits the open file description of an open lock, so
    /// closing the parent's fd does not release the flock until the child
    /// execs or exits. Dropping the guard must unlock the description itself so
    /// an exclusive restore is never blocked by a concurrent fork/exec.
    #[test]
    fn db_lock_drop_unlocks_description_inherited_by_forked_child() {
        let dir = tempfile::tempdir().expect("temp dir");
        let cfg = test_cfg(dir.path(), "host-1");
        let lock = super::DbLock::shared(&cfg).expect("shared");

        // A child that keeps the inherited fd open until signalled, without
        // ever execing (an exec would close it via O_CLOEXEC).
        let mut fds = [0i32; 2];
        assert_eq!(
            unsafe { libc::pipe(fds.as_mut_ptr()) },
            0,
            "pipe: {}",
            std::io::Error::last_os_error()
        );
        let (read_fd, write_fd) = (fds[0], fds[1]);
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork: {}", std::io::Error::last_os_error());
        if pid == 0 {
            unsafe {
                libc::close(write_fd);
                let mut byte = 0u8;
                let _ = libc::read(read_fd, &mut byte as *mut u8 as *mut libc::c_void, 1);
                libc::_exit(0);
            }
        }
        unsafe {
            libc::close(read_fd);
        }

        drop(lock);
        // On a close-only release the child's inherited description keeps the
        // shared lock, and this fails.
        let exclusive = super::DbLock::exclusive(&cfg).expect("exclusive once dropped");
        drop(exclusive);

        // Release the child and reap it.
        let byte = 1u8;
        assert_eq!(
            unsafe { libc::write(write_fd, &byte as *const u8 as *const libc::c_void, 1,) },
            1
        );
        unsafe {
            libc::close(write_fd);
        }
        let mut status = 0i32;
        let waited = unsafe { libc::waitpid(pid, &mut status, 0) };
        assert_eq!(waited, pid, "reap child");
        assert!(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0);
    }

    /// `--key` restores a history copy: diverge the live database, restore
    /// the day's copy, the old row is back and the diverged database
    /// moves aside.
    #[tokio::test]
    async fn force_restore_history_key_rolls_back() {
        let (_dir, store, cfg, pool) = seed_store().await;
        // The seed upload filed the day's copy (one row); diverge and
        // upload again so the live snapshot carries two.
        sqlx::query("INSERT INTO kv (k, v) VALUES ('b', '2')")
            .execute(&pool)
            .await
            .expect("diverge");
        let sync = super::StateSync::new("host-1");
        sync.claim(&store, &cfg).await.expect("claim");
        sync.snapshot_now(&pool, &store, &cfg)
            .await
            .expect("second upload");
        pool.close().await;
        let history_key = super::list_snapshots(&store, &cfg)
            .await
            .expect("list")
            .into_iter()
            .map(|e| e.key)
            .find(|k| k.contains("/history/"))
            .expect("daily copy listed");
        let report = super::force_restore(
            &store,
            &cfg,
            &super::RestoreOpts {
                key: Some(history_key.clone()),
                no_verify: false,
            },
        )
        .await
        .expect("history restore");
        assert_eq!(report.key, history_key);
        let pool = test_pool(&cfg.db_path).await;
        let rows: Vec<String> = sqlx::query_scalar("SELECT k FROM kv ORDER BY k")
            .fetch_all(&pool)
            .await
            .expect("rows restored");
        assert_eq!(rows, vec!["a".to_string()]);
        pool.close().await;
        // The diverged database moved aside with both rows.
        let backup = report.backup.expect("diverged file moves aside");
        let pool = test_pool(&backup).await;
        let rows: Vec<String> = sqlx::query_scalar("SELECT k FROM kv ORDER BY k")
            .fetch_all(&pool)
            .await
            .expect("backup rows");
        assert_eq!(rows, vec!["a".to_string(), "b".to_string()]);
        pool.close().await;
    }

    /// A history copy filed before companions existed restores only with
    /// `--no-verify`; a non-snapshot key always refuses.
    #[tokio::test]
    async fn force_restore_history_without_checksum_needs_no_verify() {
        let (_dir, store, cfg, pool) = seed_store().await;
        pool.close().await;
        let legacy_key = format!("{}/history/legacy.sqlite.zst", cfg.key_prefix);
        store
            .put(&legacy_key, live_bytes(&store, &cfg).await)
            .await
            .expect("legacy copy without companion");
        let err = super::force_restore(
            &store,
            &cfg,
            &super::RestoreOpts {
                key: Some(legacy_key.clone()),
                no_verify: false,
            },
        )
        .await
        .expect_err("checksum-less copy must refuse");
        assert!(
            format!("{err:#}").contains("no checksum"),
            "unexpected: {err:#}"
        );
        super::force_restore(
            &store,
            &cfg,
            &super::RestoreOpts {
                key: Some(legacy_key),
                no_verify: true,
            },
        )
        .await
        .expect("--no-verify blesses a checksum-less copy");
        let err = super::force_restore(
            &store,
            &cfg,
            &super::RestoreOpts {
                key: Some("outer/state/owner.json".to_string()),
                no_verify: true,
            },
        )
        .await
        .expect_err("non-snapshot key must refuse");
        assert!(
            format!("{err:#}").contains("not a snapshot key"),
            "unexpected: {err:#}"
        );
    }

    /// A live snapshot whose metadata records no checksum restores only with
    /// `--no-verify` (and the boot path still blesses it with a warning).
    #[tokio::test]
    async fn force_restore_live_without_checksum_needs_no_verify() {
        let (_dir, store, cfg, pool) = seed_store().await;
        pool.close().await;
        let meta_key = format!("{}/outer.sqlite.meta.json", cfg.key_prefix);
        store
            .put(&meta_key, b"{}".to_vec())
            .await
            .expect("strip live checksum");
        let err = super::force_restore(
            &store,
            &cfg,
            &super::RestoreOpts {
                key: None,
                no_verify: false,
            },
        )
        .await
        .expect_err("checksum-less live snapshot must refuse");
        assert!(
            format!("{err:#}").contains("no checksum"),
            "unexpected: {err:#}"
        );
        super::force_restore(
            &store,
            &cfg,
            &super::RestoreOpts {
                key: None,
                no_verify: true,
            },
        )
        .await
        .expect("--no-verify blesses a checksum-less live snapshot");
    }

    /// `state list` shows the live snapshot and the history copies with
    /// timestamps, and never the companions or the owner claim.
    #[tokio::test]
    async fn state_list_shows_keys_with_timestamps() {
        let (_dir, store, cfg, pool) = seed_store().await;
        let sync = super::StateSync::new("host-1");
        sync.claim(&store, &cfg).await.expect("claim");
        let now = chrono::DateTime::parse_from_rfc3339("2026-11-14T15:04:22Z")
            .expect("fixed now")
            .to_utc();
        let release = super::release_copy(&store, &cfg, "abc123", now)
            .await
            .expect("release copy")
            .expect("key");
        pool.close().await;
        store
            .put("outer/state/history/junk.sqlite.zst", b"junk".to_vec())
            .await
            .expect("seed unknown key");
        let mut entries = super::list_snapshots(&store, &cfg).await.expect("list");
        entries.sort_by(|a, b| a.key.cmp(&b.key));
        let keys: Vec<&str> = entries.iter().map(|e| e.key.as_str()).collect();
        let live = format!("{}/outer.sqlite.zst", cfg.key_prefix);
        assert!(keys.contains(&live.as_str()), "live listed; have {keys:?}");
        assert!(
            keys.contains(&release.as_str()),
            "release listed; have {keys:?}"
        );
        assert!(
            keys.iter()
                .any(|k| k.contains("/history/") && k.ends_with(".sqlite.zst")),
            "daily listed; have {keys:?}"
        );
        assert!(
            !keys
                .iter()
                .any(|k| k.ends_with(".meta.json") || k.ends_with("owner.json")),
            "no companions or claims; have {keys:?}"
        );
        for entry in &entries {
            if entry.key.ends_with("junk.sqlite.zst") {
                assert_eq!(entry.written_at, None);
            } else {
                assert!(entry.written_at.is_some(), "timestamp for {}", entry.key);
            }
        }
    }

    /// The pre-release copy files its checksum companion alongside, so a
    /// `--key` restore of it verifies.
    #[tokio::test]
    async fn release_copy_files_checksum_companion() {
        let (_dir, store, cfg, pool) = seed_store().await;
        pool.close().await;
        let now = chrono::Utc::now();
        let key = super::release_copy(&store, &cfg, "abc123", now)
            .await
            .expect("copy")
            .expect("key");
        let meta: serde_json::Value = serde_json::from_slice(
            &store
                .get(&format!("{key}.meta.json"))
                .await
                .expect("read companion")
                .expect("companion filed"),
        )
        .expect("companion json");
        let packed = live_bytes(&store, &cfg).await;
        let raw = zstd::decode_all(&packed[..]).expect("decode live");
        assert_eq!(
            meta.get("sha256").and_then(|v| v.as_str()),
            Some(super::sha256_hex(&raw).as_str())
        );
        assert!(meta.get("written_at").and_then(|v| v.as_str()).is_some());
    }

    /// Prune takes a copy's checksum companion with it.
    #[tokio::test]
    async fn prune_removes_checksum_companions() {
        let (_dir, store, cfg, pool) = seed_store().await;
        // Four seeded dailies plus today's copy: only the newest 3 stay, so
        // the oldest goes — with its checksum companion.
        for days_ago in [43, 42, 41, 40] {
            store
                .put(&history_key_at(days_ago), b"old".to_vec())
                .await
                .expect("seed old copy");
        }
        let old = history_key_at(43);
        let companion = format!("{old}.meta.json");
        store
            .put(&companion, b"old".to_vec())
            .await
            .expect("seed old companion");
        sqlx::query("INSERT INTO kv (k, v) VALUES ('b', '2')")
            .execute(&pool)
            .await
            .expect("new row");
        let sync = super::StateSync::new("host-1");
        sync.claim(&store, &cfg).await.expect("claim");
        sync.snapshot_now(&pool, &store, &cfg)
            .await
            .expect("upload prunes");
        pool.close().await;
        let keys = store
            .list("outer/state/history/")
            .await
            .expect("list history");
        assert!(!keys.contains(&old), "copy pruned; have {keys:?}");
        assert!(
            !keys.contains(&companion),
            "companion pruned; have {keys:?}"
        );
    }

    /// History key names carry their timestamps; anything else is unknown.
    #[test]
    fn history_name_timestamps_parse() {
        let prefix = "outer/state/history/";
        assert_eq!(
            super::name_timestamp("outer/state/history/2026-11-25.sqlite.zst", prefix),
            Some("2026-11-25".to_string())
        );
        assert_eq!(
            super::name_timestamp("outer/state/history/2026-11-25T03.sqlite.zst", prefix),
            Some("2026-11-25T03".to_string())
        );
        assert_eq!(
            super::name_timestamp(
                "outer/state/history/release-2026-01-01T00-00-00Z-abc123.sqlite.zst",
                prefix
            ),
            Some("2026-01-01T00-00-00Z".to_string())
        );
        assert_eq!(
            super::name_timestamp("outer/state/history/junk.sqlite.zst", prefix),
            None
        );
        assert_eq!(
            super::name_timestamp("outer/state/outer.sqlite.zst", prefix),
            None
        );
    }

    async fn meta_generation(store: &super::Store, cfg: &super::SnapshotConfig) -> u64 {
        let meta_key = format!("{}/outer.sqlite.meta.json", cfg.key_prefix);
        serde_json::from_slice::<serde_json::Value>(
            &store
                .get(&meta_key)
                .await
                .expect("read meta")
                .expect("meta exists"),
        )
        .expect("meta json")
        .get("generation")
        .and_then(|v| v.as_u64())
        .unwrap_or_default()
    }
}
