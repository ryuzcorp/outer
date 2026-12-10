// Derived from noite apps/runner/src/host/git_manifest.rs @ 58a977a (Apache-2.0).
// Outer change: reduced to the single ref refs/heads/main; Store replaces the
// s3/exec/Config helpers, and GitConfig carries only repos_dir.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

use anyhow::Context as _;
use serde::{Deserialize, Serialize};

use crate::store::Store;

/// Manifest format version. Readers accept only what they know.
/// Version 1 already tolerates a missing `preview` entry (serde default),
/// so old manifests read as "no preview" without a version bump.
pub const MANIFEST_VERSION: u8 = 1;
/// The only ref Outer writes.
pub const MAIN_REF: &str = "refs/heads/main";
/// The trial ref preview deploys (Pro) write to instead of main: one per
/// app, never merged except by an explicit promote.
pub const PREVIEW_REF: &str = "refs/heads/preview";

/// What git needs: the local bare-mirror root.
#[derive(Debug, Clone)]
pub struct GitConfig {
    /// Local bare mirrors live here: `{repos_dir}/{slug}.git`.
    pub repos_dir: PathBuf,
    /// Platform-owned oxfmt binary that formats commits. `None` disables
    /// formatting (commit still works); tests use `None` or a fake script.
    pub oxfmt_bin: Option<PathBuf>,
    /// Process-wide cap on concurrent formatter processes. Cloned configs
    /// share the permits (one `GitConfig` is built per process in `serve`,
    /// then cloned per commit), so a burst of concurrent commits cannot
    /// fork-bomb the host. No global static: the owner passes this down.
    pub oxfmt_slots: std::sync::Arc<tokio::sync::Semaphore>,
}

/// Most formatter processes running anywhere in this process at once.
pub const OXFMT_PROCESS_LIMIT: usize = 8;

impl GitConfig {
    /// Fresh config with a process-local formatter semaphore. Clone the
    /// returned config (not `new` again) wherever commits share a process.
    pub fn new(repos_dir: PathBuf, oxfmt_bin: Option<PathBuf>) -> Self {
        Self {
            repos_dir,
            oxfmt_bin,
            oxfmt_slots: std::sync::Arc::new(tokio::sync::Semaphore::new(OXFMT_PROCESS_LIMIT)),
        }
    }
}

/// Key of a slug's manifest in the bucket.
pub fn manifest_key(slug: &str) -> String {
    format!("git/{slug}/MANIFEST.json")
}

/// Key of a tip bundle in the bucket.
pub fn bundle_key(slug: &str, sha: &str) -> String {
    format!("git/{slug}/main/{sha}.bundle")
}

/// Key of a preview-tip bundle in the bucket. Preview bundles live under
/// their own prefix so discarding a preview deletes exactly its bundles
/// and main-tip pruning never touches them (nor vice versa).
pub fn preview_bundle_key(slug: &str, sha: &str) -> String {
    format!("git/{slug}/preview/{sha}.bundle")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestRef {
    pub sha: String,
    pub bundle: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    pub version: u8,
    pub seq: u64,
    pub main: Option<ManifestRef>,
    /// The preview tip, if a preview is (or was) active. Old manifests
    /// without this field read as `None`. Discard and promote clear it;
    /// a stale entry only ever resurrects on a cold-mirror rehydrate, so
    /// the DB row (preview_sha) is the authority, not this field.
    #[serde(default)]
    pub preview: Option<ManifestRef>,
}

/// Single-writer coordination for one slug: a per-slug mutex plus the last
/// manifest seq applied to the local bare mirror.
///
/// `applied_seq` only moves forward: a reader that syncs a manifest older
/// than one a concurrent write already applied must not drag the marker back.
/// Cold mirrors and purges reset/forget instead, so the next manifest wins.
#[derive(Clone, Default)]
pub struct GitSync {
    locks: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
    applied: Arc<Mutex<HashMap<String, u64>>>,
    /// Admission for native source publication. A clone made by [`admit`]
    /// holds the app's migration write lease until it is dropped; nested
    /// effects (a preview commit and its cap-rollback, a promote and its
    /// cleanup) reuse that clone instead of taking a second lease.
    admission: Option<Arc<GitAdmission>>,
    /// Production syncs require one: a publication that reaches the WAL
    /// without admission fails closed instead of racing an export. Unit-test
    /// syncs leave this off so the pure git tests need no database.
    require_admission: bool,
}

/// The app/DB identity every admitted publication arms its durable Git intent
/// under. `lease` is present for normal writers and absent for the deploy
/// pipeline's lockfile commit, which rides the deploy's already-held lease.
struct GitAdmission {
    pool: sqlx::SqlitePool,
    app_id: String,
    _lease: Option<crate::apps::migration::WriteLeaseGuard>,
}

/// One publication's durable intent. Constructed only by
/// [`GitSync::begin_publication`], so the private `cas_update`/`write_manifest`
/// primitives cannot be called without arming first. Dropping it leaves the
/// row armed; only a direct PUT success or a proven no-effect outcome may
/// [`settle`](Self::settle).
struct Publication {
    pool: Option<sqlx::SqlitePool>,
    intent: Option<crate::apps::data_intent::GitIntent>,
}

impl Publication {
    /// Clear the intent after a direct authoritative PUT success or after
    /// proving no authoritative effect. Never call this on an uncertain PUT.
    async fn settle(&self) {
        let (Some(pool), Some(intent)) = (&self.pool, &self.intent) else {
            return;
        };
        // A local delete that loses a transient lock must not turn a direct
        // PUT success into a false export block. Retry briefly; after that,
        // leave the row armed and report it.
        for attempt in 0..3 {
            match crate::apps::data_intent::clear_git(pool, intent).await {
                Ok(()) => return,
                Err(error) if attempt < 2 => {
                    tracing::warn!(
                        app = intent.app_id(),
                        error = %error,
                        "git publication settled but its durable intent clear failed; retrying"
                    );
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                Err(error) => {
                    tracing::warn!(
                        app = intent.app_id(),
                        error = %error,
                        "git publication settled but its durable intent could not be cleared; it stays armed"
                    );
                }
            }
        }
    }
}

impl GitSync {
    /// A sync for the serving process: every authoritative ref/WAL write must
    /// carry an [`admit`](Self::admit)ed clone (or a deploy-covered one).
    pub fn production() -> Self {
        Self {
            require_admission: true,
            ..Self::default()
        }
    }

    /// Take the app's migration write lease and return a clone that holds it.
    /// The lease is acquired before the caller's first authoritative effect,
    /// so a fence either denies this call here or drains after the clone is
    /// dropped. Calling it on a clone that already holds one reuses that
    /// admission: nested effects never take a second lease.
    pub async fn admit(
        &self,
        pool: &sqlx::SqlitePool,
        app_id: &str,
        purpose: &str,
    ) -> Result<Self, crate::apps::migration::WriteDenied> {
        if let Some(admission) = &self.admission {
            if admission.app_id != app_id {
                return Err(crate::apps::migration::WriteDenied::Internal(
                    anyhow::anyhow!(
                        "git admission is for app {:?}, not {app_id:?}",
                        admission.app_id
                    ),
                ));
            }
            return Ok(self.clone());
        }
        let writer = crate::apps::migration::WriteLeaseGuard::acquire(
            pool,
            app_id,
            &format!("git-{purpose}-{}", std::process::id()),
            purpose,
            Duration::from_secs(300),
        )
        .await?;
        let mut admitted = self.clone();
        admitted.admission = Some(Arc::new(GitAdmission {
            pool: pool.clone(),
            app_id: app_id.to_string(),
            _lease: Some(writer),
        }));
        admitted.require_admission = true;
        Ok(admitted)
    }

    /// Mark a sync as covered by the deploy pipeline's already-held lease.
    /// Carries the real app/DB identity so the lockfile publication still arms
    /// a durable intent; it invents no lease of its own.
    pub fn covered_by_deploy_admission(&self, pool: &sqlx::SqlitePool, app_id: &str) -> Self {
        if self.admission.is_some() {
            return self.clone();
        }
        let mut covered = self.clone();
        covered.admission = Some(Arc::new(GitAdmission {
            pool: pool.clone(),
            app_id: app_id.to_string(),
            _lease: None,
        }));
        covered.require_admission = true;
        covered
    }

    /// Arm the durable Git intent for one publication. A fence committed
    /// first refuses here, before any ref or WAL mutation.
    async fn begin_publication(
        &self,
        operation: crate::apps::data_intent::GitOperation,
        slug: &str,
    ) -> anyhow::Result<Publication> {
        match self.admission.as_deref() {
            Some(admission) => {
                let intent = crate::apps::data_intent::arm_git(
                    &admission.pool,
                    &admission.app_id,
                    operation,
                    slug,
                )
                .await?;
                Ok(Publication {
                    pool: Some(admission.pool.clone()),
                    intent: Some(intent),
                })
            }
            None if self.require_admission => {
                anyhow::bail!("refusing native {slug}: no migration write admission")
            }
            None => Ok(Publication {
                pool: None,
                intent: None,
            }),
        }
    }

    /// Hold across a whole publish (mirror CAS, bundle, manifest).
    pub async fn lock(&self, slug: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self.locks.lock().await;
            locks
                .entry(slug.to_string())
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        lock.lock_owned().await
    }

    pub async fn applied_seq(&self, slug: &str) -> Option<u64> {
        self.applied.lock().await.get(slug).copied()
    }

    /// Record an applied manifest seq. Only moves forward.
    pub async fn set_applied_seq(&self, slug: &str, seq: u64) {
        let mut applied = self.applied.lock().await;
        if applied.get(slug).is_none_or(|current| seq > *current) {
            applied.insert(slug.to_string(), seq);
        }
    }

    /// Unconditional seq record for a rebuilt mirror: the mirror was just
    /// hydrated from the bundle, so the next manifest read must win.
    pub async fn reset_applied_seq(&self, slug: &str, seq: u64) {
        self.applied.lock().await.insert(slug.to_string(), seq);
    }

    /// Drop a slug's generation marker. Purge calls this under the slug's
    /// lock, so a recreated slug's seq (which restarts at 0/1) is applied
    /// instead of skipped as stale.
    pub async fn forget(&self, slug: &str) {
        self.applied.lock().await.remove(slug);
    }
}

pub(crate) fn validate_slug(slug: &str) -> anyhow::Result<()> {
    let ok = !slug.is_empty()
        && slug.len() <= 64
        && slug
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        && !slug.starts_with('-')
        && !slug.ends_with('-');
    if ok {
        Ok(())
    } else {
        anyhow::bail!("bad slug {slug:?}")
    }
}

fn is_full_sha(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(crate) fn mirror_path(cfg: &GitConfig, slug: &str) -> PathBuf {
    cfg.repos_dir.join(format!("{slug}.git"))
}

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn tmp_path(prefix: &str) -> PathBuf {
    let n = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("outer-{prefix}-{}-{n}", std::process::id()))
}

/// Run git with an explicit env (no inherited HOME config), a timeout, and
/// its own process group so a timed-out step's grandchildren die with it.
pub(crate) async fn run_git(
    args: &[&str],
    env: &[(&str, &str)],
    timeout: Duration,
) -> anyhow::Result<String> {
    Ok(String::from_utf8_lossy(&run_git_inner(args, None, env, timeout).await?).into_owned())
}

/// [`run_git`] with raw stdout (blob bytes are not UTF-8).
pub(crate) async fn run_git_raw(
    args: &[&str],
    env: &[(&str, &str)],
    timeout: Duration,
) -> anyhow::Result<Vec<u8>> {
    run_git_inner(args, None, env, timeout).await
}

/// [`run_git`] with stdin bytes; returns raw stdout.
pub(crate) async fn run_git_stdin(
    args: &[&str],
    stdin: &[u8],
    env: &[(&str, &str)],
    timeout: Duration,
) -> anyhow::Result<Vec<u8>> {
    run_git_inner(args, Some(stdin.to_vec()), env, timeout).await
}

/// Locked-down env for git children that touch app content: start from
/// `env_clear` so platform secrets (`OUTER_*`, `AWS_*`, `STRIPE_*`, …)
/// never reach a process an app's gitattributes filters could steer, then
/// set only what git needs to run deterministically.
pub(crate) fn lock_tokio_git_env(cmd: &mut tokio::process::Command) {
    cmd.env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("LANG", "C.UTF-8")
        .env("HOME", "/nonexistent")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0");
}

/// [`lock_tokio_git_env`] for synchronous spawns (the export zip builder).
pub(crate) fn lock_std_git_env(cmd: &mut std::process::Command) {
    cmd.env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("LANG", "C.UTF-8")
        .env("HOME", "/nonexistent")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0");
}

async fn run_git_inner(
    args: &[&str],
    stdin: Option<Vec<u8>>,
    env: &[(&str, &str)],
    timeout: Duration,
) -> anyhow::Result<Vec<u8>> {
    use std::os::unix::process::CommandExt;

    fn kill_group(pid: u32) {
        unsafe {
            let _ = libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
        }
    }

    let mut cmd = tokio::process::Command::new("git");
    cmd.args(args);
    lock_tokio_git_env(&mut cmd);
    cmd.stdin(if stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.as_std_mut().process_group(0);
    let mut child = cmd.spawn().context("spawn git")?;
    let pid = child.id();
    let writer = match child.stdin.take() {
        Some(mut pipe) => {
            let input = stdin.unwrap_or_default();
            Some(tokio::spawn(async move {
                use tokio::io::AsyncWriteExt;
                let _ = pipe.write_all(&input).await;
                let _ = pipe.shutdown().await;
            }))
        }
        None => None,
    };
    let result = tokio::time::timeout(timeout, child.wait_with_output()).await;
    #[cfg(unix)]
    if let Some(pid) = pid {
        kill_group(pid);
    }
    let output = result
        .map_err(|_| anyhow::anyhow!("git {args:?} timed out"))?
        .context("wait git")?;
    if let Some(writer) = writer {
        let _ = writer.await;
    }
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("git {args:?} exit {:?}\n{err}", output.status.code());
    }
    Ok(output.stdout)
}

/// Read the manifest, if the slug has one yet. A missing key is `None`; any
/// other store failure is an error, so an unreachable store can never restart
/// `seq` and drop the old tip.
pub async fn read_manifest(store: &Store, slug: &str) -> anyhow::Result<Option<Manifest>> {
    let bytes = match store.get(&manifest_key(slug)).await? {
        Some(bytes) => bytes,
        None => return Ok(None),
    };
    let manifest: Manifest = serde_json::from_slice(&bytes)?;
    if manifest.version != MANIFEST_VERSION {
        anyhow::bail!("manifest version {} unsupported", manifest.version);
    }
    Ok(Some(manifest))
}

async fn write_manifest(
    store: &Store,
    slug: &str,
    manifest: &Manifest,
    _publication: &Publication,
) -> anyhow::Result<()> {
    let bytes = serde_json::to_vec(manifest)?;
    store.put(&manifest_key(slug), bytes).await
}

/// The store's manifest when the mirror still needs it: `None` when no
/// manifest exists yet or `applied_seq` already covers it. Unlocked; a caller
/// that decides to sync MUST re-call this under the slug's lock before
/// syncing, since a concurrent publish can flip the manifest in between.
pub async fn pending_manifest(
    store: &Store,
    sync: &GitSync,
    slug: &str,
) -> anyhow::Result<Option<Manifest>> {
    let manifest = match read_manifest(store, slug).await? {
        Some(manifest) => manifest,
        None => return Ok(None),
    };
    if sync
        .applied_seq(slug)
        .await
        .is_some_and(|applied| applied >= manifest.seq)
    {
        return Ok(None);
    }
    Ok(Some(manifest))
}

async fn spawn_publication<F, T>(task: F) -> anyhow::Result<T>
where
    F: Future<Output = anyhow::Result<T>> + Send + 'static,
    T: Send + 'static,
{
    // The task owns its arguments, admitted GitSync (lease) and durable
    // intent. If the client future is dropped, the task keeps running; the
    // intent, not the caller's stack, is what export certification sees.
    match tokio::spawn(task).await {
        Ok(result) => result,
        Err(error) => Err(anyhow::anyhow!("native publication task failed: {error}")),
    }
}

/// Create the bare mirror (`--initial-branch=main`) and write the empty
/// manifest (seq 0, `main: null`).
pub async fn init_repo(
    store: &Store,
    cfg: &GitConfig,
    sync: &GitSync,
    slug: &str,
) -> anyhow::Result<()> {
    let store = store.clone();
    let cfg = cfg.clone();
    let sync = sync.clone();
    let slug = slug.to_string();
    spawn_publication(async move { init_repo_inner(&store, &cfg, &sync, &slug).await }).await
}

async fn init_repo_inner(
    store: &Store,
    cfg: &GitConfig,
    sync: &GitSync,
    slug: &str,
) -> anyhow::Result<()> {
    validate_slug(slug)?;
    let _guard = sync.lock(slug).await;
    let bare = mirror_path(cfg, slug);
    if bare.join("HEAD").exists() {
        anyhow::bail!("repo for {slug} already exists");
    }
    let publication = sync
        .begin_publication(crate::apps::data_intent::GitOperation::InitRepo, slug)
        .await?;
    if bare.exists() {
        if let Err(error) = tokio::fs::remove_dir_all(&bare).await {
            // No manifest PUT was issued; a stale local mirror is not an
            // authoritative effect.
            publication.settle().await;
            return Err(error.into());
        }
    }
    if let Err(error) = init_bare(&bare).await {
        // No manifest PUT was issued; the local mirror is only local state.
        publication.settle().await;
        return Err(error);
    }
    let manifest = Manifest {
        version: MANIFEST_VERSION,
        seq: 0,
        main: None,
        preview: None,
    };
    write_manifest(store, slug, &manifest, &publication).await?;
    publication.settle().await;
    sync.reset_applied_seq(slug, 0).await;
    Ok(())
}

async fn init_bare(bare: &Path) -> anyhow::Result<()> {
    if let Some(parent) = bare.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let Some(path) = bare.to_str() else {
        anyhow::bail!("bare mirror path is not valid UTF-8: {}", bare.display());
    };
    run_git(
        &["init", "--bare", "--initial-branch=main", path],
        &[],
        Duration::from_secs(30),
    )
    .await?;
    Ok(())
}

/// The head of `refs/heads/main` in a mirror, or `None` when the repo is
/// empty (fresh init, or a manifest with `main: null`).
pub async fn head_of(bare: &Path) -> anyhow::Result<Option<String>> {
    head_of_ref(bare, MAIN_REF).await
}

/// The head of `refname` in a mirror, or `None` when the repo is empty or
/// the ref does not exist yet (a fresh init, or an unborn preview ref).
pub async fn head_of_ref(bare: &Path, refname: &str) -> anyhow::Result<Option<String>> {
    if !bare.join("HEAD").exists() {
        return Ok(None);
    }
    let git_dir = format!("--git-dir={}", bare.display());
    match run_git(
        &[&git_dir, "rev-parse", "--verify", refname],
        &[],
        Duration::from_secs(15),
    )
    .await
    {
        Ok(out) => Ok(Some(out.trim().to_string())),
        Err(_) => Ok(None),
    }
}

/// Whether both authoritative local refs are exactly the given values. Used
/// only to prove a failed publication left no local authoritative effect
/// before settling its intent.
async fn refs_restored(bare: &Path, main: Option<&str>, preview: Option<&str>) -> bool {
    head_of_ref(bare, MAIN_REF).await.ok().flatten().as_deref() == main
        && head_of_ref(bare, PREVIEW_REF)
            .await
            .ok()
            .flatten()
            .as_deref()
            == preview
}

/// Bring the mirror to what the manifest says, then return it. Hot path
/// serves local without the lock; only a newer manifest takes the lock and
/// re-reads before syncing, so a commit overlapping another publish can never
/// apply a pre-flip manifest read.
pub async fn ensure_synced(
    store: &Store,
    cfg: &GitConfig,
    sync: &GitSync,
    slug: &str,
) -> anyhow::Result<PathBuf> {
    validate_slug(slug)?;
    let bare = mirror_path(cfg, slug);
    if !bare.join("HEAD").exists() {
        rehydrate(store, cfg, sync, slug).await?;
        return Ok(bare);
    }
    if pending_manifest(store, sync, slug).await?.is_some() {
        rehydrate(store, cfg, sync, slug).await?;
    }
    Ok(bare)
}

/// Rebuild a missing or stale mirror from the manifest's bundle. Returns the
/// head afterwards (`None` for a slug with no manifest yet, or an empty
/// repo). A mirror already at the manifest's sha is left alone.
pub async fn rehydrate(
    store: &Store,
    cfg: &GitConfig,
    sync: &GitSync,
    slug: &str,
) -> anyhow::Result<Option<String>> {
    validate_slug(slug)?;
    let _guard = sync.lock(slug).await;
    rehydrate_inner(store, cfg, sync, slug).await
}

async fn rehydrate_inner(
    store: &Store,
    cfg: &GitConfig,
    sync: &GitSync,
    slug: &str,
) -> anyhow::Result<Option<String>> {
    let manifest = read_manifest(store, slug).await?;
    let bare = mirror_path(cfg, slug);
    let (seq, main, preview) = match manifest {
        Some(m) => (m.seq, m.main, m.preview),
        None => (0, None, None),
    };
    let main_sha = main.as_ref().map(|e| e.sha.clone());
    let preview_sha = preview.as_ref().map(|e| e.sha.clone());
    if main.is_none() {
        // No live tip yet: make sure an empty mirror exists (and drop a
        // stale preview ref: without main there is nothing to preview).
        if !bare.join("HEAD").exists() {
            if bare.exists() {
                tokio::fs::remove_dir_all(&bare).await?;
            }
            init_bare(&bare).await?;
        } else if head_of_ref(&bare, PREVIEW_REF).await?.is_some() {
            let git_dir = format!("--git-dir={}", bare.display());
            let _ = run_git(
                &[&git_dir, "update-ref", "-d", PREVIEW_REF],
                &[],
                Duration::from_secs(15),
            )
            .await;
        }
        sync.reset_applied_seq(slug, seq).await;
        return Ok(None);
    }
    let main_ok = head_of(&bare).await? == main_sha;
    let preview_ok = head_of_ref(&bare, PREVIEW_REF).await? == preview_sha;
    if main_ok && preview_ok {
        sync.set_applied_seq(slug, seq).await;
        return Ok(main_sha);
    }
    // Fetch each live bundle into its ref. Tmp files download first so a
    // missing bundle fails before the mirror is touched.
    let mut fetched: Vec<(PathBuf, String, String)> = Vec::new();
    for (entry, refname) in main
        .iter()
        .map(|e| (e, MAIN_REF))
        .chain(preview.iter().map(|e| (e, PREVIEW_REF)))
    {
        let tmp = tmp_path(&format!("rehydrate-{slug}"));
        if !store.get_to_file(&entry.bundle, &tmp).await? {
            for (path, _, _) in &fetched {
                let _ = tokio::fs::remove_file(path).await;
            }
            let _ = tokio::fs::remove_file(&tmp).await;
            anyhow::bail!("bundle {} missing for {slug}", entry.bundle);
        }
        fetched.push((tmp, refname.to_string(), entry.sha.clone()));
    }
    let result = async {
        if bare.exists() {
            tokio::fs::remove_dir_all(&bare).await?;
        }
        init_bare(&bare).await?;
        let git_dir = format!("--git-dir={}", bare.display());
        for (tmp, refname, sha) in &fetched {
            let Some(bundle) = tmp.to_str() else {
                anyhow::bail!("bundle tmp path is not valid UTF-8");
            };
            run_git(
                &[&git_dir, "fetch", bundle, &format!("+{sha}:{refname}")],
                &[],
                Duration::from_secs(120),
            )
            .await?;
        }
        Ok::<_, anyhow::Error>(())
    }
    .await;
    for (tmp, _, _) in &fetched {
        let _ = tokio::fs::remove_file(tmp).await;
    }
    result?;
    sync.reset_applied_seq(slug, seq).await;
    Ok(main_sha)
}

/// CAS-update `refs/heads/main` in the mirror, then publish exactly like a
/// push: tip bundle, one manifest write (the commit point, `seq + 1`), then
/// prune of the superseded bundle. `expected_old = None` asserts the ref does
/// not exist yet. A CAS mismatch is an error whose message contains
/// "tip moved". The manifest is read before the CAS under the same lock, so
/// a failed read leaves the mirror untouched instead of stranding it on an
/// unpublished commit. If the manifest write fails, the outcome is ambiguous
/// (a response lost after the store applied it), so the manifest is re-read:
/// when it already names the new tip the flip is adopted, otherwise the ref
/// is restored and the bundle is kept — never deleted, since it may be the
/// live tip.
pub async fn publish(
    store: &Store,
    cfg: &GitConfig,
    sync: &GitSync,
    slug: &str,
    expected_old: Option<&str>,
    new_sha: &str,
) -> anyhow::Result<String> {
    let store = store.clone();
    let cfg = cfg.clone();
    let sync = sync.clone();
    let slug = slug.to_string();
    let expected_old = expected_old.map(str::to_string);
    let new_sha = new_sha.to_string();
    spawn_publication(async move {
        publish_inner(
            &store,
            &cfg,
            &sync,
            &slug,
            expected_old.as_deref(),
            &new_sha,
        )
        .await
    })
    .await
}

async fn publish_inner(
    store: &Store,
    cfg: &GitConfig,
    sync: &GitSync,
    slug: &str,
    expected_old: Option<&str>,
    new_sha: &str,
) -> anyhow::Result<String> {
    validate_slug(slug)?;
    if !is_full_sha(new_sha) {
        anyhow::bail!("publish needs a full sha, got {new_sha:?}");
    }
    let _guard = sync.lock(slug).await;
    let bare = mirror_path(cfg, slug);
    if !bare.join("HEAD").exists() {
        rehydrate_inner(store, cfg, sync, slug).await?;
    }
    // Read before the CAS: a failed read must leave the mirror untouched.
    let old = read_manifest(store, slug).await?;
    // A normal same-base loser sees the winner's tip here, before it arms an
    // intent or mutates anything. The same sha published by another writer is
    // still an expectation mismatch, never a false latch.
    let current = head_of_ref(&bare, MAIN_REF).await?;
    if current.as_deref() != expected_old {
        anyhow::bail!(
            "tip moved under this update: {MAIN_REF} is {}",
            current.as_deref().unwrap_or("<absent>")
        );
    }
    let publication = sync
        .begin_publication(crate::apps::data_intent::GitOperation::PublishMain, slug)
        .await?;
    match cas_update(&bare, MAIN_REF, expected_old, new_sha, &publication).await? {
        CasUpdate::Applied => {}
        CasUpdate::ExpectedMismatch => {
            // The pre-update expectation check failed inside a serialized
            // attempt: no authoritative effect, so this does not latch.
            publication.settle().await;
            anyhow::bail!("tip moved under this update: {MAIN_REF}");
        }
    }
    let bundle = bundle_key(slug, new_sha);
    let uploaded = async {
        let tmp = tmp_path(&format!("bundle-{slug}"));
        let result = async {
            let git_dir = format!("--git-dir={}", bare.display());
            let Some(path) = tmp.to_str() else {
                anyhow::bail!("bundle tmp path is not valid UTF-8");
            };
            run_git(
                &[&git_dir, "bundle", "create", path, MAIN_REF],
                &[],
                Duration::from_secs(120),
            )
            .await?;
            store.put_file(&bundle, &tmp).await?;
            Ok::<_, anyhow::Error>(())
        }
        .await;
        let _ = tokio::fs::remove_file(&tmp).await;
        result
    }
    .await;
    if let Err(e) = uploaded {
        let _ = set_ref(&bare, MAIN_REF, expected_old).await;
        // Only a true orphan: bundle keys are content-addressed, so a
        // republish of the live tip reuses its key — deleting what the
        // manifest still names would remove the live bundle.
        if !bundle_is_live(old.as_ref(), &bundle) {
            let _ = store.delete(&bundle).await;
        }
        if head_of_ref(&bare, MAIN_REF).await.ok().flatten().as_deref() == expected_old {
            // The manifest PUT was never issued and the local ref is back.
            publication.settle().await;
        }
        return Err(e);
    }
    let seq = old.as_ref().map(|m| m.seq + 1).unwrap_or(1);
    let manifest = Manifest {
        version: MANIFEST_VERSION,
        seq,
        main: Some(ManifestRef {
            sha: new_sha.to_string(),
            bundle: bundle.clone(),
        }),
        // A main publish never touches the preview tip: preview commits
        // racing this publish keep their ref and bundle.
        preview: old.as_ref().and_then(|m| m.preview.clone()),
    };
    if let Err(e) = write_manifest(store, slug, &manifest, &publication).await {
        // The write may have landed despite the error (a response lost after
        // the store applied it). Re-read to learn the truth instead of
        // rolling back blindly: a manifest that already names our tip means
        // the flip happened, so adopt it. The durable intent stays armed in
        // every case: this read is not a request-unique acknowledgement.
        match read_manifest(store, slug).await {
            Ok(current) if manifest_names_tip(current.as_ref(), seq, new_sha) => {
                sync.set_applied_seq(slug, seq).await;
                prune_superseded(store, slug, &bundle).await;
                return Ok(new_sha.to_string());
            }
            _ => {
                let _ = set_ref(&bare, MAIN_REF, expected_old).await;
            }
        }
        return Err(e);
    }
    publication.settle().await;
    sync.set_applied_seq(slug, seq).await;
    // Prune superseded bundles only after the flip, so concurrent readers
    // already moved on.
    prune_superseded(store, slug, &bundle).await;
    Ok(new_sha.to_string())
}

/// Publish `new_sha` to the preview ref: the CAS + bundle + manifest shape
/// of [`publish`], but the main tip is preserved untouched and the seq
/// still moves forward (both refs share the manifest's seq space, so a
/// concurrent main publish and preview publish serialize on `seq + 1`
/// without losing either tip). The bundle covers the preview ref after the
/// CAS (a raw sha is not a valid bundle revision on its own), and prune
/// keeps only the live preview bundle. A CAS mismatch errors with "tip
/// moved" like [`publish`].
pub async fn publish_preview(
    store: &Store,
    cfg: &GitConfig,
    sync: &GitSync,
    slug: &str,
    expected_old: Option<&str>,
    new_sha: &str,
) -> anyhow::Result<String> {
    let store = store.clone();
    let cfg = cfg.clone();
    let sync = sync.clone();
    let slug = slug.to_string();
    let expected_old = expected_old.map(str::to_string);
    let new_sha = new_sha.to_string();
    spawn_publication(async move {
        publish_preview_inner(
            &store,
            &cfg,
            &sync,
            &slug,
            expected_old.as_deref(),
            &new_sha,
        )
        .await
    })
    .await
}

async fn publish_preview_inner(
    store: &Store,
    cfg: &GitConfig,
    sync: &GitSync,
    slug: &str,
    expected_old: Option<&str>,
    new_sha: &str,
) -> anyhow::Result<String> {
    validate_slug(slug)?;
    if !is_full_sha(new_sha) {
        anyhow::bail!("publish_preview needs a full sha, got {new_sha:?}");
    }
    let _guard = sync.lock(slug).await;
    let bare = mirror_path(cfg, slug);
    if !bare.join("HEAD").exists() {
        rehydrate_inner(store, cfg, sync, slug).await?;
    }
    let old = read_manifest(store, slug).await?;
    // A normal same-base preview loser sees the winner's preview tip here,
    // before it arms an intent or mutates anything.
    let current = head_of_ref(&bare, PREVIEW_REF).await?;
    if current.as_deref() != expected_old {
        anyhow::bail!(
            "tip moved under this update: {PREVIEW_REF} is {}",
            current.as_deref().unwrap_or("<absent>")
        );
    }
    let publication = sync
        .begin_publication(crate::apps::data_intent::GitOperation::PublishPreview, slug)
        .await?;
    match cas_update(&bare, PREVIEW_REF, expected_old, new_sha, &publication).await? {
        CasUpdate::Applied => {}
        CasUpdate::ExpectedMismatch => {
            publication.settle().await;
            anyhow::bail!("tip moved under this update: {PREVIEW_REF}");
        }
    }
    let bundle = preview_bundle_key(slug, new_sha);
    let uploaded = async {
        let tmp = tmp_path(&format!("preview-bundle-{slug}"));
        let result = async {
            let git_dir = format!("--git-dir={}", bare.display());
            let Some(path) = tmp.to_str() else {
                anyhow::bail!("bundle tmp path is not valid UTF-8");
            };
            run_git(
                &[&git_dir, "bundle", "create", path, PREVIEW_REF],
                &[],
                Duration::from_secs(120),
            )
            .await?;
            store.put_file(&bundle, &tmp).await?;
            Ok::<_, anyhow::Error>(())
        }
        .await;
        let _ = tokio::fs::remove_file(&tmp).await;
        result
    }
    .await;
    if let Err(e) = uploaded {
        let _ = set_ref(&bare, PREVIEW_REF, expected_old).await;
        if !preview_bundle_is_live(old.as_ref(), &bundle) {
            let _ = store.delete(&bundle).await;
        }
        if head_of_ref(&bare, PREVIEW_REF)
            .await
            .ok()
            .flatten()
            .as_deref()
            == expected_old
        {
            publication.settle().await;
        }
        return Err(e);
    }
    let seq = old.as_ref().map(|m| m.seq + 1).unwrap_or(1);
    let manifest = Manifest {
        version: MANIFEST_VERSION,
        seq,
        main: old.as_ref().and_then(|m| m.main.clone()),
        preview: Some(ManifestRef {
            sha: new_sha.to_string(),
            bundle: bundle.clone(),
        }),
    };
    if let Err(e) = write_manifest(store, slug, &manifest, &publication).await {
        // The durable intent stays armed: this re-read is adoption for the
        // local mirror, not a request-unique acknowledgement.
        match read_manifest(store, slug).await {
            Ok(current) if manifest_names_preview_tip(current.as_ref(), seq, new_sha) => {
                sync.set_applied_seq(slug, seq).await;
                prune_preview_bundles(store, slug, &bundle).await;
                return Ok(new_sha.to_string());
            }
            _ => {
                let _ = set_ref(&bare, PREVIEW_REF, expected_old).await;
            }
        }
        return Err(e);
    }
    publication.settle().await;
    sync.set_applied_seq(slug, seq).await;
    prune_preview_bundles(store, slug, &bundle).await;
    Ok(new_sha.to_string())
}

/// Fast-forward main to the preview tip: checks `preview_sha` is still the
/// manifest's preview entry and that the current main head is its ancestor
/// (a live commit since the preview branched refuses with "main moved"),
/// then CAS-updates main, re-bundles the main tip, and clears the preview
/// entry — all in one manifest write. Preview bundles are deleted: the
/// preview is over, and its history now ships inside the main bundle.
pub async fn promote_preview(
    store: &Store,
    cfg: &GitConfig,
    sync: &GitSync,
    slug: &str,
    preview_sha: &str,
) -> anyhow::Result<String> {
    let store = store.clone();
    let cfg = cfg.clone();
    let sync = sync.clone();
    let slug = slug.to_string();
    let preview_sha = preview_sha.to_string();
    spawn_publication(async move {
        promote_preview_inner(&store, &cfg, &sync, &slug, &preview_sha).await
    })
    .await
}

async fn promote_preview_inner(
    store: &Store,
    cfg: &GitConfig,
    sync: &GitSync,
    slug: &str,
    preview_sha: &str,
) -> anyhow::Result<String> {
    validate_slug(slug)?;
    if !is_full_sha(preview_sha) {
        anyhow::bail!("promote_preview needs a full sha, got {preview_sha:?}");
    }
    let _guard = sync.lock(slug).await;
    let bare = mirror_path(cfg, slug);
    if !bare.join("HEAD").exists() {
        rehydrate_inner(store, cfg, sync, slug).await?;
    }
    let old = read_manifest(store, slug).await?;
    let preview_entry = old.as_ref().and_then(|m| m.preview.clone());
    let Some(entry) = preview_entry else {
        anyhow::bail!("no preview to promote for {slug}");
    };
    if entry.sha != preview_sha {
        anyhow::bail!(
            "preview moved under this promote: expected {preview_sha}, manifest has {}",
            entry.sha
        );
    }
    let main_head = old
        .as_ref()
        .and_then(|m| m.main.as_ref().map(|r| r.sha.clone()));
    if let Some(head) = main_head.as_ref() {
        let git_dir = format!("--git-dir={}", bare.display());
        if run_git(
            &[&git_dir, "merge-base", "--is-ancestor", head, preview_sha],
            &[],
            Duration::from_secs(15),
        )
        .await
        .is_err()
        {
            anyhow::bail!(
                "main moved under this preview: {MAIN_REF} is {head}, not an ancestor of {preview_sha}"
            );
        }
    }
    // Promote mutates two refs; a promote-under-lock mirror mismatch is a
    // normal loser and must be refused before arming an intent.
    let current_main = head_of_ref(&bare, MAIN_REF).await?;
    if current_main.as_deref() != main_head.as_deref() {
        anyhow::bail!(
            "main ref moved under this promote: {MAIN_REF} is {}",
            current_main.as_deref().unwrap_or("<absent>")
        );
    }
    let current_preview = head_of_ref(&bare, PREVIEW_REF).await?;
    if current_preview.as_deref() != Some(preview_sha) {
        anyhow::bail!(
            "preview ref moved under this promote: {PREVIEW_REF} is {}",
            current_preview.as_deref().unwrap_or("<absent>")
        );
    }
    let publication = sync
        .begin_publication(crate::apps::data_intent::GitOperation::PromotePreview, slug)
        .await?;
    match cas_update(
        &bare,
        MAIN_REF,
        main_head.as_deref(),
        preview_sha,
        &publication,
    )
    .await?
    {
        CasUpdate::Applied => {}
        CasUpdate::ExpectedMismatch => {
            publication.settle().await;
            anyhow::bail!("main ref moved under this promote: {MAIN_REF}");
        }
    }
    // The trial ref dies with the promote: delete it from the mirror before
    // the manifest flip, so no window ever shows a manifest without a
    // preview entry next to a mirror that still has the ref. A crash here
    // rolls main back below; the next sync rebuilds the ref from the
    // manifest's bundle either way.
    if let Err(e) = run_git(
        &[
            &format!("--git-dir={}", bare.display()),
            "update-ref",
            "-d",
            PREVIEW_REF,
        ],
        &[],
        Duration::from_secs(15),
    )
    .await
    {
        let _ = set_ref(&bare, MAIN_REF, main_head.as_deref()).await;
        let _ = set_ref(&bare, PREVIEW_REF, Some(preview_sha)).await;
        if refs_restored(&bare, main_head.as_deref(), Some(preview_sha)).await {
            publication.settle().await;
        }
        return Err(e);
    }
    let bundle = bundle_key(slug, preview_sha);
    let uploaded = async {
        let tmp = tmp_path(&format!("bundle-{slug}"));
        let result = async {
            let git_dir = format!("--git-dir={}", bare.display());
            let Some(path) = tmp.to_str() else {
                anyhow::bail!("bundle tmp path is not valid UTF-8");
            };
            run_git(
                &[&git_dir, "bundle", "create", path, MAIN_REF],
                &[],
                Duration::from_secs(120),
            )
            .await?;
            store.put_file(&bundle, &tmp).await?;
            Ok::<_, anyhow::Error>(())
        }
        .await;
        let _ = tokio::fs::remove_file(&tmp).await;
        result
    }
    .await;
    if let Err(e) = uploaded {
        let _ = set_ref(&bare, MAIN_REF, main_head.as_deref()).await;
        let _ = set_ref(&bare, PREVIEW_REF, Some(preview_sha)).await;
        if !bundle_is_live(old.as_ref(), &bundle) {
            let _ = store.delete(&bundle).await;
        }
        if refs_restored(&bare, main_head.as_deref(), Some(preview_sha)).await {
            publication.settle().await;
        }
        return Err(e);
    }
    let seq = old.as_ref().map(|m| m.seq + 1).unwrap_or(1);
    let manifest = Manifest {
        version: MANIFEST_VERSION,
        seq,
        main: Some(ManifestRef {
            sha: preview_sha.to_string(),
            bundle: bundle.clone(),
        }),
        preview: None,
    };
    if let Err(e) = write_manifest(store, slug, &manifest, &publication).await {
        // Adoption here is for the local mirror only; the intent stays armed
        // because this read is not a request-unique acknowledgement.
        match read_manifest(store, slug).await {
            Ok(current) if manifest_names_tip(current.as_ref(), seq, preview_sha) => {
                sync.set_applied_seq(slug, seq).await;
                prune_superseded(store, slug, &bundle).await;
                delete_preview_bundles(store, slug).await;
                return Ok(preview_sha.to_string());
            }
            _ => {
                let _ = set_ref(&bare, MAIN_REF, main_head.as_deref()).await;
            }
        }
        return Err(e);
    }
    publication.settle().await;
    sync.set_applied_seq(slug, seq).await;
    prune_superseded(store, slug, &bundle).await;
    delete_preview_bundles(store, slug).await;
    Ok(preview_sha.to_string())
}

/// Clear the manifest's preview entry (discard/expiry path): one seq bump
/// with main preserved. The mirror's preview ref is deleted best-effort and
/// the preview bundles are deleted, all under the slug lock — the caller
/// must not delete bundles itself (a concurrent publish between the unlock
/// and the delete could lose the new bundle). Returns whether a preview
/// entry was present.
pub async fn clear_preview(
    store: &Store,
    cfg: &GitConfig,
    sync: &GitSync,
    slug: &str,
) -> anyhow::Result<bool> {
    let store = store.clone();
    let cfg = cfg.clone();
    let sync = sync.clone();
    let slug = slug.to_string();
    spawn_publication(async move { clear_preview_inner(&store, &cfg, &sync, &slug).await }).await
}

async fn clear_preview_inner(
    store: &Store,
    cfg: &GitConfig,
    sync: &GitSync,
    slug: &str,
) -> anyhow::Result<bool> {
    validate_slug(slug)?;
    let publication = sync
        .begin_publication(crate::apps::data_intent::GitOperation::ClearPreview, slug)
        .await?;
    let _guard = sync.lock(slug).await;
    let old = match read_manifest(store, slug).await {
        Ok(old) => old,
        Err(error) => {
            publication.settle().await;
            return Err(error);
        }
    };
    let Some(_) = old.as_ref().and_then(|m| m.preview.clone()) else {
        publication.settle().await;
        delete_preview_bundles(store, slug).await;
        return Ok(false);
    };
    let seq = old.as_ref().map(|m| m.seq + 1).unwrap_or(1);
    let manifest = Manifest {
        version: MANIFEST_VERSION,
        seq,
        main: old.as_ref().and_then(|m| m.main.clone()),
        preview: None,
    };
    write_manifest(store, slug, &manifest, &publication).await?;
    publication.settle().await;
    sync.set_applied_seq(slug, seq).await;
    delete_preview_bundles(store, slug).await;
    let bare = mirror_path(cfg, slug);
    if bare.join("HEAD").exists() {
        let git_dir = format!("--git-dir={}", bare.display());
        let _ = run_git(
            &[&git_dir, "update-ref", "-d", PREVIEW_REF],
            &[],
            Duration::from_secs(15),
        )
        .await;
    }
    Ok(true)
}

/// Delete every preview bundle for the slug (discard/expiry/promote path).
/// Best-effort per key; the live bundles under `git/{slug}/main/` are
/// never listed here.
pub async fn delete_preview_bundles(store: &Store, slug: &str) {
    let prefix = format!("git/{slug}/preview/");
    if let Ok(keys) = store.list(&prefix).await {
        for key in keys {
            if key.ends_with(".bundle") {
                let _ = store.delete(&key).await;
            }
        }
    }
}

fn manifest_names_preview_tip(current: Option<&Manifest>, seq: u64, sha: &str) -> bool {
    current.is_some_and(|m| m.seq == seq && m.preview.as_ref().is_some_and(|p| p.sha == sha))
}

fn preview_bundle_is_live(manifest: Option<&Manifest>, bundle: &str) -> bool {
    manifest
        .as_ref()
        .is_some_and(|m| m.preview.as_ref().is_some_and(|p| p.bundle == bundle))
}

/// Delete superseded preview bundles, keeping only the live preview tip.
async fn prune_preview_bundles(store: &Store, slug: &str, bundle: &str) {
    let prefix = format!("git/{slug}/preview/");
    if let Ok(keys) = store.list(&prefix).await {
        for key in keys {
            if key != bundle && key.ends_with(".bundle") {
                let _ = store.delete(&key).await;
            }
        }
    }
}

/// Whether the store's manifest already reflects this publish: it names our
/// tip at our seq. A failed write that still landed must be adopted, not
/// rolled back — otherwise the mirror is reset under a manifest that points
/// at a bundle the rollback just deleted.
fn manifest_names_tip(current: Option<&Manifest>, seq: u64, sha: &str) -> bool {
    current.is_some_and(|m| m.seq == seq && m.main.as_ref().is_some_and(|main| main.sha == sha))
}

/// Whether the manifest names `bundle` as its tip. Such a bundle is live and
/// must never be deleted as an "orphan": bundle keys are content-addressed,
/// so a republish of the same sha reuses the live key.
fn bundle_is_live(manifest: Option<&Manifest>, bundle: &str) -> bool {
    manifest
        .as_ref()
        .is_some_and(|m| m.main.as_ref().is_some_and(|main| main.bundle == bundle))
}

/// Delete superseded tip bundles, keeping only the live one. Runs only after
/// the manifest flip, so concurrent readers already moved on; every delete
/// is best-effort.
async fn prune_superseded(store: &Store, slug: &str, bundle: &str) {
    let prefix = format!("git/{slug}/main/");
    if let Ok(keys) = store.list(&prefix).await {
        for key in keys {
            if key != bundle && key.ends_with(".bundle") {
                let _ = store.delete(&key).await;
            }
        }
    }
}

/// Delete the mirror and the whole `git/{slug}/` prefix, and forget the
/// slug's generation so a recreated slug's seq is applied, not skipped.
pub async fn purge(
    store: &Store,
    cfg: &GitConfig,
    sync: &GitSync,
    slug: &str,
) -> anyhow::Result<()> {
    validate_slug(slug)?;
    let _guard = sync.lock(slug).await;
    let bare = mirror_path(cfg, slug);
    match tokio::fs::remove_dir_all(&bare).await {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    store.delete_prefix(&format!("git/{slug}/")).await?;
    sync.forget(slug).await;
    Ok(())
}

/// The typed result of a compare-and-swap attempt. Only an expectation
/// mismatch proven *before* `update-ref` starts is a safe no-effect outcome;
/// any error from the update itself stays uncertain.
enum CasUpdate {
    Applied,
    ExpectedMismatch,
}

/// Compare-and-swap one ref. The expectation is checked immediately before
/// the update; a mismatch returns [`CasUpdate::ExpectedMismatch`] without
/// attempting the update. Once `update-ref` runs, any error is uncertain:
/// the caller leaves the publication intent armed.
async fn cas_update(
    bare: &Path,
    refname: &str,
    expected_old: Option<&str>,
    new_sha: &str,
    _publication: &Publication,
) -> anyhow::Result<CasUpdate> {
    // This read is before the update: a mismatch here proves our update was
    // never attempted, even though the caller's earlier precheck may have
    // raced another process.
    let current = head_of_ref(bare, refname).await?;
    if current.as_deref() != expected_old {
        return Ok(CasUpdate::ExpectedMismatch);
    }
    let git_dir = format!("--git-dir={}", bare.display());
    // An empty old value is git's "the ref must not exist yet".
    let args = vec![
        git_dir.as_str(),
        "update-ref",
        refname,
        new_sha,
        expected_old.unwrap_or(""),
    ];
    run_git(&args, &[], Duration::from_secs(15))
        .await
        .context("update-ref")?;
    Ok(CasUpdate::Applied)
}

async fn set_ref(bare: &Path, refname: &str, sha: Option<&str>) -> anyhow::Result<()> {
    let git_dir = format!("--git-dir={}", bare.display());
    match sha {
        Some(sha) => {
            run_git(
                &[&git_dir, "update-ref", refname, sha],
                &[],
                Duration::from_secs(15),
            )
            .await?;
        }
        None => {
            run_git(
                &[&git_dir, "update-ref", "-d", refname],
                &[],
                Duration::from_secs(15),
            )
            .await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn setup(slug: &str) -> (tempfile::TempDir, GitConfig, Store, GitSync) {
        let dir = tempfile::tempdir().unwrap();
        let cfg = GitConfig::new(dir.path().join("git"), None);
        let store = Store::memory();
        let sync = GitSync::default();
        init_repo(&store, &cfg, &sync, slug).await.unwrap();
        (dir, cfg, store, sync)
    }

    #[tokio::test]
    async fn init_writes_empty_manifest_and_purge_clears_it() {
        let (_dir, cfg, store, sync) = setup("grocery").await;

        let manifest = read_manifest(&store, "grocery").await.unwrap().unwrap();
        assert_eq!(manifest.version, MANIFEST_VERSION);
        assert_eq!(manifest.seq, 0);
        assert!(manifest.main.is_none(), "a fresh repo has no main yet");
        assert!(head_of(&mirror_path(&cfg, "grocery"))
            .await
            .unwrap()
            .is_none());

        purge(&store, &cfg, &sync, "grocery").await.unwrap();
        assert!(read_manifest(&store, "grocery").await.unwrap().is_none());
        assert!(!mirror_path(&cfg, "grocery").exists());
    }

    #[tokio::test]
    async fn rehydrate_empty_repo_leaves_an_empty_mirror() {
        let (_dir, cfg, store, sync) = setup("empty").await;
        tokio::fs::remove_dir_all(mirror_path(&cfg, "empty"))
            .await
            .unwrap();

        let head = rehydrate(&store, &cfg, &sync, "empty").await.unwrap();
        assert_eq!(head, None);
        assert!(mirror_path(&cfg, "empty").join("HEAD").exists());
    }

    /// Build a commit on the empty tree in the mirror without touching refs,
    /// so `publish` has something to point at.
    async fn commit_on_empty_tree(bare: &Path, parent: Option<&str>) -> String {
        let git_dir = format!("--git-dir={}", bare.display());
        let tree = run_git_stdin(&[&git_dir, "mktree"], &[], &[], Duration::from_secs(15))
            .await
            .map(|b| String::from_utf8(b).unwrap())
            .unwrap();
        let tree = tree.trim().to_string();
        let mut args = vec![git_dir.as_str(), "commit-tree", tree.as_str(), "-m", "test"];
        if let Some(p) = parent {
            args.extend(["-p", p]);
        }
        run_git(
            &args,
            &[
                ("GIT_AUTHOR_NAME", "outer-test"),
                ("GIT_AUTHOR_EMAIL", "outer-test@example.com"),
                ("GIT_COMMITTER_NAME", "outer-test"),
                ("GIT_COMMITTER_EMAIL", "outer-test@example.com"),
            ],
            Duration::from_secs(15),
        )
        .await
        .map(|s| s.trim().to_string())
        .unwrap()
    }

    /// Publish flips the manifest to seq+1, records the bundle and prunes the
    /// superseded one; a second publish builds on the first.
    #[tokio::test]
    async fn publish_advances_manifest_and_prunes_old_bundle() {
        let (_dir, cfg, store, sync) = setup("publish").await;
        let bare = mirror_path(&cfg, "publish");
        let first = commit_on_empty_tree(&bare, None).await;
        assert_eq!(
            publish(&store, &cfg, &sync, "publish", None, &first)
                .await
                .unwrap(),
            first
        );
        let manifest = read_manifest(&store, "publish").await.unwrap().unwrap();
        assert_eq!(manifest.seq, 1);
        assert_eq!(manifest.main.as_ref().unwrap().sha, first);
        assert_eq!(sync.applied_seq("publish").await, Some(1));
        assert_eq!(
            head_of(&bare).await.unwrap().as_deref(),
            Some(first.as_str())
        );
        let first_bundle = bundle_key("publish", &first);
        assert!(store.get(&first_bundle).await.unwrap().is_some());

        let second = commit_on_empty_tree(&bare, Some(&first)).await;
        assert_eq!(
            publish(&store, &cfg, &sync, "publish", Some(&first), &second)
                .await
                .unwrap(),
            second
        );
        let manifest = read_manifest(&store, "publish").await.unwrap().unwrap();
        assert_eq!(manifest.seq, 2);
        assert_eq!(manifest.main.as_ref().unwrap().sha, second);
        assert!(store
            .get(&bundle_key("publish", &second))
            .await
            .unwrap()
            .is_some());
        assert!(
            store.get(&first_bundle).await.unwrap().is_none(),
            "the superseded bundle is pruned after the flip"
        );
    }

    /// A manifest that cannot be read must fail the publish before the CAS:
    /// the mirror keeps its old ref and no bundle is uploaded.
    #[tokio::test]
    async fn failed_manifest_read_leaves_mirror_untouched() {
        let (_dir, cfg, store, sync) = setup("unreadable").await;
        let bare = mirror_path(&cfg, "unreadable");
        let sha = commit_on_empty_tree(&bare, None).await;
        store
            .put(&manifest_key("unreadable"), b"{not json".to_vec())
            .await
            .unwrap();
        assert!(publish(&store, &cfg, &sync, "unreadable", None, &sha)
            .await
            .is_err());
        assert!(head_of(&bare).await.unwrap().is_none());
        assert!(
            store.list("git/unreadable/main/").await.unwrap().is_empty(),
            "no bundle is uploaded when the old manifest cannot be read"
        );
    }

    /// The reconcile predicate adopts only a manifest that already names our
    /// tip at our seq; a stale, diverged or missing manifest rolls back.
    #[test]
    fn manifest_reconcile_adopts_only_our_landed_tip() {
        let landed = Manifest {
            version: MANIFEST_VERSION,
            seq: 3,
            main: Some(ManifestRef {
                sha: "a".repeat(40),
                bundle: bundle_key("s", &"a".repeat(40)),
            }),
            preview: None,
        };
        let sha = "a".repeat(40);
        assert!(manifest_names_tip(Some(&landed), 3, &sha));
        assert!(!manifest_names_tip(Some(&landed), 4, &sha), "stale seq");
        assert!(
            !manifest_names_tip(Some(&landed), 3, &"b".repeat(40)),
            "diverged tip"
        );
        assert!(!manifest_names_tip(None, 3, &sha), "missing manifest");
        assert!(
            !manifest_names_tip(
                Some(&Manifest {
                    version: MANIFEST_VERSION,
                    seq: 3,
                    main: None,
                    preview: None,
                }),
                3,
                &sha
            ),
            "empty manifest"
        );
        assert!(bundle_is_live(Some(&landed), &bundle_key("s", &sha)));
        assert!(!bundle_is_live(Some(&landed), "git/s/main/deadbeef.bundle"));
        assert!(!bundle_is_live(None, &bundle_key("s", &sha)));
    }
    /// `clear_preview` deletes the preview bundles itself, under the slug
    /// lock: a concurrent publish between the unlock and an unlocked delete
    /// could lose the new bundle.
    #[tokio::test]
    async fn clear_preview_deletes_its_own_bundles() {
        let (_dir, cfg, store, sync) = setup("clearprev").await;
        let bare = mirror_path(&cfg, "clearprev");
        let sha = commit_on_empty_tree(&bare, None).await;
        publish_preview(&store, &cfg, &sync, "clearprev", None, &sha)
            .await
            .unwrap();
        assert!(
            !store
                .list("git/clearprev/preview/")
                .await
                .unwrap()
                .is_empty(),
            "a preview publish stores its bundle"
        );
        assert!(clear_preview(&store, &cfg, &sync, "clearprev")
            .await
            .unwrap());
        assert!(
            store
                .list("git/clearprev/preview/")
                .await
                .unwrap()
                .is_empty(),
            "clear_preview deletes the preview bundles"
        );
        assert!(read_manifest(&store, "clearprev")
            .await
            .unwrap()
            .unwrap()
            .preview
            .is_none());
    }
    async fn admission_fixture(id: &str) -> (tempfile::TempDir, sqlx::SqlitePool) {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("admission.sqlite"))
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO user (id, email, lastActiveAt, createdAt, updatedAt) \
             VALUES ('u1', 'u1@example.com', 0, 0, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO app (id, slug, owner_id, uid, last_activity_at, created_at) \
             VALUES (?1, ?1, 'u1', 1000, 0, 0)",
        )
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
        (dir, pool)
    }

    async fn fence_app(pool: &sqlx::SqlitePool, app_id: &str) {
        use crate::apps::migration::{self, NewOperation};
        let labels = serde_json::json!({});
        let op = migration::create(
            pool,
            &NewOperation {
                app_id,
                destination: "noite",
                dest_project_id: Some("project-1"),
                dest_labels: &labels,
                actor_uid: 1000,
                actor_host: "test-host",
            },
            None,
        )
        .await
        .unwrap();
        let claim = migration::claim(
            pool,
            &op.operation_id,
            "admission-test",
            Duration::from_secs(60),
        )
        .await
        .unwrap();
        migration::set_fence(pool, &op.operation_id, &claim)
            .await
            .unwrap();
    }

    /// A native main writer arriving after the fence is denied at admission:
    /// no lease row and no ref/WAL effect.
    #[tokio::test]
    async fn fenced_app_refuses_main_writer_admission() {
        let (_dir, pool) = admission_fixture("fenced-main").await;
        let sync = GitSync::production();
        fence_app(&pool, "fenced-main").await;
        let denied = match sync.admit(&pool, "fenced-main", "commit").await {
            Ok(_) => panic!("a fenced app must refuse admission"),
            Err(denied) => denied,
        };
        assert!(
            matches!(
                denied,
                crate::apps::migration::WriteDenied::Migrating { .. }
            ),
            "a fenced app must refuse admission: {denied}"
        );
        assert_eq!(
            crate::apps::migration::active_lease_count(&pool, "fenced-main")
                .await
                .unwrap(),
            0,
            "a denied writer holds no lease for the drain to wait on"
        );
    }

    /// A preview/ref writer arriving after the fence is denied the same way,
    /// and an unadmitted direct publication fails closed in production.
    #[tokio::test]
    async fn fenced_app_refuses_preview_ref_admission() {
        let (_dir, pool) = admission_fixture("fenced-preview").await;
        let store = Store::memory();
        let git = GitConfig::new(_dir.path().join("git"), None);
        let sync = GitSync::production();
        fence_app(&pool, "fenced-preview").await;
        let denied = match sync.admit(&pool, "fenced-preview", "commit-preview").await {
            Ok(_) => panic!("a fenced app must refuse preview admission"),
            Err(denied) => denied,
        };
        assert!(matches!(
            denied,
            crate::apps::migration::WriteDenied::Migrating { .. }
        ));

        // No caller may reach the preview WAL without admission: the
        // production sync refuses before the first ref effect, so even a
        // well-formed sha never reaches the mirror or the store.
        let sha = "a".repeat(40);
        let err = publish_preview(&store, &git, &sync, "fenced-preview", None, &sha)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("no migration write admission"),
            "unadmitted preview publish must fail closed: {err:#}"
        );
        assert!(read_manifest(&store, "fenced-preview")
            .await
            .unwrap()
            .is_none());
    }

    /// An admitted writer that began before the fence is visible to
    /// `wait_for_drain` and may finish its ref/WAL work; the drain returns
    /// only after the admission clone is dropped.
    #[tokio::test]
    async fn admitted_writer_is_observed_by_drain() {
        use crate::apps::migration;
        let (dir, pool) = admission_fixture("draining").await;
        let store = Store::memory();
        let git = GitConfig::new(dir.path().join("git"), None);
        let base = GitSync::production();
        let admitted = base.admit(&pool, "draining", "commit").await.unwrap();
        init_repo(&store, &git, &admitted, "draining")
            .await
            .unwrap();
        let bare = mirror_path(&git, "draining");
        let first = commit_on_empty_tree(&bare, None).await;
        publish(&store, &git, &admitted, "draining", None, &first)
            .await
            .unwrap();

        // A nested effect (the preview publish and its rollback shape) reuses
        // the held lease instead of taking a second one.
        let nested = admitted
            .admit(&pool, "draining", "commit-preview")
            .await
            .unwrap();
        assert_eq!(
            migration::active_lease_count(&pool, "draining")
                .await
                .unwrap(),
            1
        );
        drop(nested);
        assert_eq!(
            migration::active_lease_count(&pool, "draining")
                .await
                .unwrap(),
            1,
            "dropping a reused admission must not release the original lease"
        );

        fence_app(&pool, "draining").await;
        assert_eq!(
            migration::active_lease_count(&pool, "draining")
                .await
                .unwrap(),
            1,
            "the admitted writer's lease is what the drain waits on"
        );
        assert!(
            !migration::wait_for_drain(&pool, "draining", Duration::from_millis(100))
                .await
                .unwrap(),
            "the fence must not certify a drain while the writer holds its lease"
        );

        // A publication that has not armed its intent by the time the fence
        // wins is refused before any ref/WAL mutation, even though this clone
        // still holds its earlier lease.
        let second = commit_on_empty_tree(&bare, Some(&first)).await;
        let error = publish(&store, &git, &admitted, "draining", Some(&first), &second)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("being moved"),
            "the fence must refuse the unarmed publication: {error:#}"
        );
        assert_eq!(
            head_of(&bare).await.unwrap().as_deref(),
            Some(first.as_str()),
            "a refused publication leaves the local ref untouched"
        );
        let manifest = read_manifest(&store, "draining").await.unwrap().unwrap();
        assert_eq!(manifest.main.as_ref().unwrap().sha, first);

        drop(admitted);
        assert!(
            migration::wait_for_drain(&pool, "draining", Duration::from_secs(2))
                .await
                .unwrap(),
            "dropping the admitted clone releases the lease for the drain"
        );
    }
    /// A manifest PUT error that may have landed keeps the durable Git intent
    /// armed. A later read that happens to show the target is not a
    /// request-unique acknowledgement and must not clear it.
    #[tokio::test]
    async fn an_uncertain_manifest_put_keeps_the_git_intent_armed() {
        let (_dir, pool) = admission_fixture("latched").await;
        let store = Store::memory();
        let sync = GitSync::production()
            .admit(&pool, "latched", "test")
            .await
            .unwrap();
        let publication = sync
            .begin_publication(
                crate::apps::data_intent::GitOperation::PublishMain,
                "latched",
            )
            .await
            .unwrap();
        let sha = "a".repeat(40);
        let manifest = Manifest {
            version: MANIFEST_VERSION,
            seq: 1,
            main: Some(ManifestRef {
                sha: sha.clone(),
                bundle: bundle_key("latched", &sha),
            }),
            preview: None,
        };
        store.fail_next(1, "simulated lost manifest acknowledgement");
        let error = write_manifest(&store, "latched", &manifest, &publication)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("lost manifest acknowledgement"),
            "{error:#}"
        );
        assert_eq!(
            crate::apps::data_intent::unsettled_git(&pool, "latched")
                .await
                .unwrap(),
            1,
            "a failed manifest PUT must leave the intent armed"
        );

        // The PUT may have landed anyway. A read that now shows the exact
        // target is still not proof: the intent must stay armed.
        store
            .put(
                &manifest_key("latched"),
                serde_json::to_vec(&manifest).unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            read_manifest(&store, "latched").await.unwrap().unwrap().seq,
            1
        );
        assert_eq!(
            crate::apps::data_intent::unsettled_git(&pool, "latched")
                .await
                .unwrap(),
            1,
            "a latest-read match must not settle an uncertain PUT"
        );
    }

    /// Dropping the caller future must not cancel the spawned publication:
    /// the task owns the admitted lease and intent, finishes the manifest PUT
    /// and clears the intent on success.
    #[tokio::test]
    async fn a_dropped_caller_does_not_cancel_the_spawned_publication() {
        use futures::poll;

        let (dir, pool) = admission_fixture("detached").await;
        let store = Store::memory();
        let git = GitConfig::new(dir.path().join("git"), None);
        let admitted = GitSync::production()
            .admit(&pool, "detached", "commit")
            .await
            .unwrap();
        init_repo(&store, &git, &admitted, "detached")
            .await
            .unwrap();
        let bare = mirror_path(&git, "detached");
        let sha = commit_on_empty_tree(&bare, None).await;

        {
            let fut = publish(&store, &git, &admitted, "detached", None, &sha);
            tokio::pin!(fut);
            // First poll starts the spawned task; dropping the caller future
            // must leave that task running with its own admitted GitSync clone.
            assert!(poll!(fut.as_mut()).is_pending());
        }
        drop(admitted);

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let manifest = read_manifest(&store, "detached").await.unwrap();
            let settled = manifest
                .as_ref()
                .and_then(|m| m.main.as_ref())
                .is_some_and(|main| main.sha == sha);
            let intents = crate::apps::data_intent::unsettled_git(&pool, "detached")
                .await
                .unwrap();
            if settled && intents == 0 {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the detached publication did not finish after the caller dropped"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(head_of(&bare).await.unwrap().as_deref(), Some(sha.as_str()));
        assert_eq!(
            crate::apps::migration::active_lease_count(&pool, "detached")
                .await
                .unwrap(),
            0,
            "the detached task's lease is released once it finishes"
        );
    }
    /// A reused admission is bound to its app: a nested effect for another
    /// app cannot ride the first app's lease/intent identity.
    #[tokio::test]
    async fn admission_reuse_is_bound_to_one_app() {
        let (_dir, pool) = admission_fixture("bound-a").await;
        sqlx::query(
            "INSERT INTO app (id, slug, owner_id, uid, last_activity_at, created_at) \
             VALUES ('bound-b', 'bound-b', 'u1', 1001, 0, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        let admitted = GitSync::production()
            .admit(&pool, "bound-a", "test")
            .await
            .unwrap();
        let denied = match admitted.admit(&pool, "bound-b", "test").await {
            Ok(_) => panic!("an admission for one app must not cover another"),
            Err(denied) => denied,
        };
        assert!(matches!(
            denied,
            crate::apps::migration::WriteDenied::Internal(_)
        ));
    }
    /// A normal same-base main CAS loser sees the winner's ref under the slug
    /// lock: it must refuse before arming an intent, never latch a row. The
    /// winner's tip stays intact and a rebased retry succeeds, leaving the
    /// aggregate intent count at zero.
    #[tokio::test]
    async fn sequential_same_base_main_losers_do_not_latch_intents() {
        let (dir, pool) = admission_fixture("samebase-main").await;
        let store = Store::memory();
        let git = GitConfig::new(dir.path().join("git"), None);
        let admitted = GitSync::production()
            .admit(&pool, "samebase-main", "commit")
            .await
            .unwrap();
        init_repo(&store, &git, &admitted, "samebase-main")
            .await
            .unwrap();
        let bare = mirror_path(&git, "samebase-main");
        let base = commit_on_empty_tree(&bare, None).await;
        let winner = commit_on_empty_tree(&bare, Some(&base)).await;
        let loser = commit_on_empty_tree(&bare, Some(&base)).await;
        let retry = commit_on_empty_tree(&bare, Some(&winner)).await;
        set_ref(&bare, MAIN_REF, Some(&base)).await.unwrap();

        publish(
            &store,
            &git,
            &admitted,
            "samebase-main",
            Some(&base),
            &winner,
        )
        .await
        .unwrap();
        assert_eq!(
            crate::apps::data_intent::unsettled_git(&pool, "samebase-main")
                .await
                .unwrap(),
            0
        );

        let error = publish(
            &store,
            &git,
            &admitted,
            "samebase-main",
            Some(&base),
            &loser,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("tip moved"), "{error:#}");
        assert_eq!(
            crate::apps::data_intent::unsettled_git(&pool, "samebase-main")
                .await
                .unwrap(),
            0,
            "a pre-update expectation mismatch must not leave an intent"
        );
        assert_eq!(
            head_of(&bare).await.unwrap().as_deref(),
            Some(winner.as_str())
        );
        let manifest = read_manifest(&store, "samebase-main")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(manifest.main.as_ref().unwrap().sha, winner);
        assert!(store
            .get(&bundle_key("samebase-main", &winner))
            .await
            .unwrap()
            .is_some());

        // Publishing the winner's sha again is still an expectation
        // mismatch, not a false latch.
        let error = publish(
            &store,
            &git,
            &admitted,
            "samebase-main",
            Some(&base),
            &winner,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("tip moved"), "{error:#}");
        assert_eq!(
            crate::apps::data_intent::unsettled_git(&pool, "samebase-main")
                .await
                .unwrap(),
            0
        );

        // A rebased retry on the winning tip succeeds and clears everything.
        publish(
            &store,
            &git,
            &admitted,
            "samebase-main",
            Some(&winner),
            &retry,
        )
        .await
        .unwrap();
        let manifest = read_manifest(&store, "samebase-main")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(manifest.main.as_ref().unwrap().sha, retry);
        assert_eq!(
            crate::apps::data_intent::unsettled(&pool, "samebase-main")
                .await
                .unwrap(),
            0
        );
    }

    /// The preview ref has the same normal-loser rule: a stale same-base
    /// preview publish must not arm an intent, and a rebased retry clears.
    #[tokio::test]
    async fn sequential_same_base_preview_losers_do_not_latch_intents() {
        let (dir, pool) = admission_fixture("samebase-preview").await;
        let store = Store::memory();
        let git = GitConfig::new(dir.path().join("git"), None);
        let admitted = GitSync::production()
            .admit(&pool, "samebase-preview", "commit-preview")
            .await
            .unwrap();
        init_repo(&store, &git, &admitted, "samebase-preview")
            .await
            .unwrap();
        let bare = mirror_path(&git, "samebase-preview");
        let base = commit_on_empty_tree(&bare, None).await;
        let winner = commit_on_empty_tree(&bare, Some(&base)).await;
        let loser = commit_on_empty_tree(&bare, Some(&base)).await;
        let retry = commit_on_empty_tree(&bare, Some(&winner)).await;
        set_ref(&bare, PREVIEW_REF, Some(&base)).await.unwrap();

        publish_preview(
            &store,
            &git,
            &admitted,
            "samebase-preview",
            Some(&base),
            &winner,
        )
        .await
        .unwrap();
        let error = publish_preview(
            &store,
            &git,
            &admitted,
            "samebase-preview",
            Some(&base),
            &loser,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("tip moved"), "{error:#}");
        assert_eq!(
            crate::apps::data_intent::unsettled_git(&pool, "samebase-preview")
                .await
                .unwrap(),
            0,
            "a stale preview publish must not leave an intent"
        );
        assert_eq!(
            head_of_ref(&bare, PREVIEW_REF).await.unwrap().as_deref(),
            Some(winner.as_str())
        );
        let manifest = read_manifest(&store, "samebase-preview")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(manifest.preview.as_ref().unwrap().sha, winner);

        publish_preview(
            &store,
            &git,
            &admitted,
            "samebase-preview",
            Some(&winner),
            &retry,
        )
        .await
        .unwrap();
        let manifest = read_manifest(&store, "samebase-preview")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(manifest.preview.as_ref().unwrap().sha, retry);
        assert_eq!(
            crate::apps::data_intent::unsettled(&pool, "samebase-preview")
                .await
                .unwrap(),
            0
        );
    }

    /// Promote is not waived: a mirror ref that disagrees with the manifest
    /// under the slug lock refuses before arming, leaving both refs and the
    /// manifest untouched.
    #[tokio::test]
    async fn promote_mirror_mismatch_does_not_arm_an_intent() {
        let (dir, pool) = admission_fixture("promote-mismatch").await;
        let store = Store::memory();
        let git = GitConfig::new(dir.path().join("git"), None);
        let admitted = GitSync::production()
            .admit(&pool, "promote-mismatch", "preview-promote")
            .await
            .unwrap();
        init_repo(&store, &git, &admitted, "promote-mismatch")
            .await
            .unwrap();
        let bare = mirror_path(&git, "promote-mismatch");
        let root = commit_on_empty_tree(&bare, None).await;
        let preview = commit_on_empty_tree(&bare, Some(&root)).await;
        let other = commit_on_empty_tree(&bare, Some(&root)).await;
        publish(&store, &git, &admitted, "promote-mismatch", None, &root)
            .await
            .unwrap();
        publish_preview(&store, &git, &admitted, "promote-mismatch", None, &preview)
            .await
            .unwrap();
        // Under the slug lock the mirror main disagrees with the manifest.
        set_ref(&bare, MAIN_REF, Some(&other)).await.unwrap();

        let error = promote_preview(&store, &git, &admitted, "promote-mismatch", &preview)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("main ref moved"), "{error:#}");
        assert_eq!(
            crate::apps::data_intent::unsettled_git(&pool, "promote-mismatch")
                .await
                .unwrap(),
            0,
            "a mirror mismatch must refuse before arming"
        );
        let manifest = read_manifest(&store, "promote-mismatch")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(manifest.main.as_ref().unwrap().sha, root);
        assert_eq!(manifest.preview.as_ref().unwrap().sha, preview);
        assert_eq!(
            head_of(&bare).await.unwrap().as_deref(),
            Some(other.as_str())
        );
    }
}
