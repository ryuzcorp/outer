//! The platform backend behind each app (stack spec §7 phase 3).
//!
//! Slice 1 is the scaffold plus the project lifecycle: [`Platform`] names
//! one method per effect cluster, starting with the lifecycle methods
//! (`create`/`list`/`delete` project, [`Platform::mint_grant`] with
//! caching). [`native`] runs today's implementation against the local
//! database; [`noite`] talks to the hosted Noite `/v2` API. Call sites
//! switch on [`PlatformKind`]; unflagged apps never touch
//! the Noite client.

pub mod data;
pub mod edge;
pub mod edge_client;
pub mod edge_connector;
pub mod ingress;
pub mod native;
pub mod noite;
#[cfg(test)]
pub(crate) mod noite_stub;
pub(crate) mod observe;
pub mod policy;
pub mod publish_gate;
pub mod settings;
pub mod usage;
use sqlx::SqlitePool;
use std::future::Future;

pub use native::NativePlatform;
pub use noite::NoitePlatform;

/// Where one app's platform effects run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlatformKind {
    Native,
    Noite,
}

impl PlatformKind {
    /// The `app.platform` column value.
    pub fn as_str(self) -> &'static str {
        match self {
            PlatformKind::Native => "native",
            PlatformKind::Noite => "noite",
        }
    }

    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        match raw {
            "native" => Ok(PlatformKind::Native),
            "noite" => Ok(PlatformKind::Noite),
            other => anyhow::bail!("unknown platform {other:?}"),
        }
    }
}

/// What [`Platform::create_project`] needs: the owner and the slug.
/// (Plan enforcement stays in the caller: `apps::create` rechecks the
/// quota under the lock for native; Noite limits are set in slice 4.)
pub struct CreateProject<'a> {
    pub owner_id: &'a str,
    pub slug: &'a str,
    pub name: Option<&'a str>,
}

/// One project on either backend: the Outer app id and slug plus, on
/// Noite, the hosted project id every later call addresses.
///
/// On Noite the `app_id` starts empty: the create carries only
/// `outer.owner`, and [`provision_dogfood_project`] patches
/// `outer.app=<app id>` afterwards, which also names the row for
/// label-filtered lookups. `list_projects` fills `app_id` from the
/// `outer.app` label when present and falls back to the hosted project id
/// when the label is missing (older or foreign projects), so callers must
/// not assume it is always the Outer id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectRef {
    pub app_id: String,
    pub slug: String,
    /// `None` on native (the app id is the project); `Some` on Noite.
    pub noite_project_id: Option<String>,
}

/// A minted project-scoped bearer. Native calls carry no bearer: the
/// value exists so later slices thread one type through both backends.
#[derive(Debug, Clone)]
pub struct ProjectGrant {
    pub bearer: String,
    pub expires_at: std::time::Instant,
}

impl ProjectGrant {
    /// The native marker: local calls authenticate nothing per project.
    /// Never sent anywhere; never logged (it carries nothing).
    pub fn local() -> Self {
        Self {
            bearer: String::new(),
            expires_at: std::time::Instant::now(),
        }
    }
}
/// One file in a tree listing: the repo-relative path and its size.
/// (Noite also reports the blob id and mode; no caller needs them, so they
/// stay out of the shared shape.)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
    pub path: String,
    pub size: u64,
}

/// A tree listing at one commit: the resolved sha, the entries in listing
/// order, and whether the cap cut the listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeListing {
    pub sha: String,
    pub files: Vec<TreeEntry>,
    pub truncated: bool,
}

/// One file's bytes at one commit: the resolved sha, the blob id (the
/// `expect_blob` pin the write path takes back), the size, whether the
/// server cut the blob at its read cap (bytes are then empty), whether it
/// is binary, and the raw bytes. Text callers detect binary through
/// `binary` (set by Noite) or the NUL scan (native, same as today) and
/// decode UTF-8 themselves, exactly like the local `read_blob` callers do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileContent {
    pub sha: String,
    pub blob: String,
    pub size: u64,
    pub truncated: bool,
    pub binary: bool,
    pub bytes: Vec<u8>,
}

/// What [`Platform::search`] takes: the same knobs the MCP `search_code`
/// tool accepts. `limit` caps the reported matches.
#[derive(Debug, Clone)]
pub struct SearchOptions {
    pub regex: bool,
    pub case_insensitive: bool,
    pub word: bool,
    pub paths: Vec<String>,
    pub include_generated: bool,
    pub context: u8,
    pub limit: usize,
}

/// One search hit: the repo-relative path, the 1-based line number, the
/// line's text, and the surrounding context lines (empty unless `context`
/// was asked for).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchHit {
    pub path: String,
    pub line: u64,
    pub text: String,
    pub before: Vec<String>,
    pub after: Vec<String>,
}

/// A bounded code search: the resolved sha, the ref that was searched, the
/// hits in `git grep` order, and whether more existed past the cap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchResults {
    pub sha: String,
    pub git_ref: String,
    pub hits: Vec<SearchHit>,
    pub truncated: bool,
}

/// One commit's metadata, as the history list shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitSummary {
    pub sha: String,
    pub author_name: String,
    pub author_email: String,
    /// Author time, unix seconds.
    pub at: i64,
    pub message: String,
}

/// One page of history: the head sha (`None` before the first commit), the
/// entries, and the `next_skip` cursor (the skip that fetches the next
/// page: `skip + entries.len()`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryPage {
    pub head: Option<String>,
    pub commits: Vec<CommitSummary>,
    pub next_skip: usize,
}

/// One file in a commit or a range diff: the path, the single-letter status
/// (`A`/`M`/`D`/`R`/`T`…, as `git diff --name-status` reports), the
/// added/removed line counts (0 for binary files), and whether it is
/// binary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedFile {
    pub path: String,
    pub status: char,
    pub added: u64,
    pub removed: u64,
    pub binary: bool,
}

/// One commit with its files and unified patch: the metadata, every changed
/// file (never cut), the patch (cut at the byte cap with `truncated` set),
/// whether this is a root commit (the patch shows the whole tree), and the
/// commit's parents (empty for a root commit; callers use the first).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitDetail {
    pub commit: CommitSummary,
    pub files: Vec<ChangedFile>,
    pub patch: String,
    pub truncated: bool,
    pub root: bool,
    pub parents: Vec<String>,
}

/// The changed files and unified patch between two commits: the resolved
/// shas, the per-file stats, the patch, and whether the patch was cut.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffResult {
    pub base_sha: String,
    pub head_sha: String,
    pub files: Vec<ChangedFile>,
    pub patch: String,
    pub truncated: bool,
}

/// A one-hour presigned zip download of one revision: the archived commit
/// sha, the URL, its size in bytes, and when the URL stops working.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveInfo {
    pub sha: String,
    pub url: String,
    pub size_bytes: u64,
    pub expires_at: String,
}

/// One commit the write path carries: the message, the head CAS (`base`),
/// the caller identity, the full change set (writes, edits, line edits,
/// inserts, patch, deletes, moves — exactly what `commit`/`stage` accept),
/// and the idempotency key that makes a retry safe. The backends apply the
/// same order with the same validation; Noite materializes the ops into
/// full-file puts before sending them.
#[derive(Debug, Clone)]
pub struct PendingCommit {
    pub message: String,
    pub base: Option<String>,
    pub author_name: String,
    pub author_email: String,
    pub changes: crate::git::commit::CommitChanges,
    pub idempotency_key: String,
}

/// One file the platform formatter skipped, with why (native only: Noite
/// commits skip the local formatter and report no skips).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormatSkipped {
    pub path: String,
    pub reason: String,
}

/// What a direct or draft commit produced: the new commit sha, the files
/// the formatter rewrote, and the files committed unformatted with why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitResult {
    pub sha: String,
    pub formatted: Vec<String>,
    pub format_skipped: Vec<FormatSkipped>,
}

/// One deployment in the Outer deploy vocabulary (`queued`, `building`,
/// `deploying`, `success`, `failed`, `cancelled`, `stalled`): the deploy
/// row id, the commit it drives, the status, and the close reason when
/// terminal-and-not-success. Noite's target vocabulary
/// (`checking`/`staging`/`migrating`/`activating`/`serving`/`superseded`/
/// `stopped`) is mapped by [`outer_deploy_status`]; unknown values pass
/// through unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeploymentInfo {
    pub deploy_id: String,
    pub sha: String,
    pub status: String,
    pub error: Option<String>,
    /// The backend's raw status word when it has one (Noite sends
    /// `superseded` for an older attempt a newer target generation closed;
    /// that is a successfully served deploy, not a stalled run).
    pub(crate) platform_status: Option<String>,
}

/// What a rollback produced: the restore commit sha and, when the backend
/// deploys as part of the rollback (Noite), the deployment driving it.
/// Native rollbacks only commit; the caller triggers the deploy itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RollbackResult {
    pub sha: String,
    pub deploy_id: Option<String>,
}

/// Map one Noite attempt status onto the Outer deploy vocabulary. Terminal
/// states map exactly (`serving` is a success, `stopped`/`superseded` are
/// `stalled`); in-flight states collapse onto `building`, except
/// `activating`, which is already swapping traffic (`deploying`).
/// Anything else (including the v1 deploy vocabulary Noite serves through
/// the same endpoint) passes through unchanged.
pub fn outer_deploy_status(noite: &str) -> &str {
    match noite {
        "queued" => "queued",
        "building" | "checking" | "staging" | "migrating" => "building",
        "activating" | "deploying" => "deploying",
        "serving" | "success" => "success",
        "failed" => "failed",
        "cancelled" => "cancelled",
        "stopped" | "superseded" | "stalled" => "stalled",
        other => other,
    }
}

/// True when no more polling can change the outcome.
pub fn is_terminal_deploy_status(status: &str) -> bool {
    matches!(status, "success" | "failed" | "cancelled" | "stalled")
}

impl DeploymentInfo {
    /// Build from one Noite attempt: the Outer status vocabulary plus the
    /// close reason when terminal-and-not-success (the same `error` the
    /// deploy row carries natively).
    pub(crate) fn from_attempt(attempt: &crate::platform::noite::NoiteAttempt) -> Self {
        let status = outer_deploy_status(&attempt.status).to_string();
        let terminal = is_terminal_deploy_status(&status);
        Self {
            deploy_id: attempt.id.clone(),
            sha: attempt.sha.clone(),
            status,
            error: if terminal {
                attempt.error.clone()
            } else {
                None
            },
            platform_status: Some(attempt.status.clone()),
        }
    }
}

/// What a Noite preview launch produced: the preview target id, the flat
/// hostname URL serving it, and the deployment the create queued for the
/// ref's current tip (the caller polls it like any other deployment).
/// Native previews ride the fleet reservation flow and never produce this
/// shape; only the Noite backend returns it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewLaunch {
    pub target_id: String,
    pub url: String,
    pub deploy_id: String,
}

/// Why a platform call refused. The bearer never appears here.
#[derive(Debug, thiserror::Error)]
pub enum PlatformError {
    /// Transport failure reaching Noite.
    #[error("noite request failed: {0}")]
    Transport(String),
    /// Noite answered 4xx/5xx. The message comes from Noite's `{code,
    /// message}` body; the bearer is never part of it.
    #[error("noite refused ({status}): {message}")]
    Api { status: u16, message: String },
    /// Noite answered 409 with a coded body: `tip_moved` (a stale CAS
    /// parent) or `blob_conflict` (a stale per-file pin). The message is
    /// Noite's own; callers map it onto the existing conflict errors.
    #[error("noite conflict ({code}): {message}")]
    Conflict { code: String, message: String },
    /// The write was refused before reaching Noite (an unreadable base
    /// file, an unmaterializable op). The caller's bug, like a 400.
    #[error("invalid platform write: {0}")]
    Invalid(String),
    /// A commit the backend refused the same way the local commit path
    /// does. Callers map it with the existing commit errors, so agents
    /// read identical messages on both backends.
    #[error("commit failed: {0}")]
    Commit(#[from] Box<crate::git::commit::CommitError>),
    /// The local database or pool failed.
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

impl PlatformError {
    /// A 404 from Noite: the project is already gone (a retried delete, or
    /// one removed out of band). Callers treat it as done, never a failure.
    pub fn is_not_found(&self) -> bool {
        matches!(self, PlatformError::Api { status: 404, .. })
    }
}

/// One method per platform effect cluster, lifecycle first. Later slices
/// add the read/write/config/data/observe clusters; each addition lands
/// with its fail-before probe. Methods desugar to `impl Future` (not
/// `async fn`) so the `Send` bound is explicit: the lint `async_fn_in_trait`
/// is deny-by-default under this repo's clippy flags.
pub trait Platform: Send + Sync {
    /// Create the project (Noite: `POST /v2/projects` with the labels
    /// `outer.owner`/`outer.app` and an idempotency key, so a retry after
    /// a crash returns the same project instead of a second one). The
    /// returned `app_id` starts empty: [`provision_dogfood_project`] patches
    /// `outer.app` afterwards (see [`ProjectRef`]).
    fn create_project(
        &self,
        req: CreateProject<'_>,
    ) -> impl Future<Output = Result<ProjectRef, PlatformError>> + Send;
    /// Projects visible to `owner_id` (Noite: `GET /v2/projects` filtered
    /// by the `outer.owner` label). Each entry's `app_id` is the hosted
    /// `outer.app` label, falling back to the hosted project id when the
    /// label is missing (see [`ProjectRef`]).
    fn list_projects(
        &self,
        owner_id: &str,
    ) -> impl Future<Output = Result<Vec<ProjectRef>, PlatformError>> + Send;
    /// Delete the project and everything under it (Noite: `DELETE
    /// /v2/projects/{id}` stops fleets, purges git/data/domains/cache).
    fn delete_project(
        &self,
        project: &ProjectRef,
    ) -> impl Future<Output = Result<(), PlatformError>> + Send;
    /// A short-lived project-scoped bearer for one user action
    /// (`label` names it in Noite's audit trail, e.g. `mcp:commit`).
    /// Noite caches the mint until its expiry per project/scope-set/label
    /// and hands out the real remaining lifetime, so one action mints at
    /// most once (concurrent actions singleflight onto the same mint).
    fn mint_grant(
        &self,
        project: &ProjectRef,
        scopes: &[&str],
        label: &str,
    ) -> impl Future<Output = Result<ProjectGrant, PlatformError>> + Send;
    /// Every blob under `rev`'s tree (default: head), optionally under
    /// `prefix/`. Noite mints with `project:read`; ranged reads slice the
    /// whole file locally.
    fn read_tree(
        &self,
        project: &ProjectRef,
        rev: Option<&str>,
        prefix: Option<&str>,
        label: &str,
    ) -> impl Future<Output = Result<TreeListing, PlatformError>> + Send;
    /// The blob at `rev:path`: its sha and bytes. Blobs over the read cap
    /// fail (native) or truncate (Noite sets `truncated` with empty bytes);
    /// callers report the cap from `size` either way.
    fn read_file(
        &self,
        project: &ProjectRef,
        rev: Option<&str>,
        path: &str,
        label: &str,
    ) -> impl Future<Output = Result<FileContent, PlatformError>> + Send;
    /// Bounded code search at `rev` (default: head), in `git grep` order
    /// with `before`/`after` attached when `opts.context` is nonzero.
    fn search(
        &self,
        project: &ProjectRef,
        rev: Option<&str>,
        query: &str,
        opts: &SearchOptions,
        label: &str,
    ) -> impl Future<Output = Result<SearchResults, PlatformError>> + Send;
    /// One page of history at `rev` (default: head), optionally touching
    /// `path`: `skip` commits past the tip, then `limit` commits.
    fn history(
        &self,
        project: &ProjectRef,
        rev: Option<&str>,
        path: Option<&str>,
        skip: usize,
        limit: usize,
        label: &str,
    ) -> impl Future<Output = Result<HistoryPage, PlatformError>> + Send;
    /// One commit's metadata, changed files and unified patch. `paths`
    /// narrows the patch to those files (the stats still name every
    /// changed file); backends without server-side filtering narrow
    /// client-side instead.
    fn commit_detail(
        &self,
        project: &ProjectRef,
        sha: &str,
        paths: &[String],
        label: &str,
    ) -> impl Future<Output = Result<CommitDetail, PlatformError>> + Send;
    /// The changed files and unified patch between `base` and `head`.
    fn diff(
        &self,
        project: &ProjectRef,
        base: &str,
        head: &str,
        label: &str,
    ) -> impl Future<Output = Result<DiffResult, PlatformError>> + Send;
    /// A one-hour presigned zip of `rev` (default: head). Noite mints with
    /// `project:deploy` (its scope table gates archives as writes); the
    /// bytes travel over the presigned URL, never through Outer.
    fn archive(
        &self,
        project: &ProjectRef,
        rev: Option<&str>,
        label: &str,
    ) -> impl Future<Output = Result<ArchiveInfo, PlatformError>> + Send;
    /// Commit `req` onto the main ref: validate, apply and publish like
    /// `commit` does today (native), or materialize the ops into full-file
    /// puts and send them with CAS `parent` and `idempotency_key` (Noite).
    /// A moved head fails the commit; the caller maps the conflict.
    fn commit_direct(
        &self,
        project: &ProjectRef,
        req: PendingCommit,
        label: &str,
    ) -> impl Future<Output = Result<CommitResult, PlatformError>> + Send;
    /// One deployment's status in the Outer vocabulary (see
    /// [`DeploymentInfo`]). `preview` selects the preview runs on native;
    /// on Noite every attempt id resolves on its own. Noite mints with
    /// `project:read` (its status and log reads are reads).
    fn deployment_status(
        &self,
        project: &ProjectRef,
        deploy_id: &str,
        preview: bool,
        label: &str,
    ) -> impl Future<Output = Result<DeploymentInfo, PlatformError>> + Send;
    /// One deployment's stored build log (untrusted: it may hold app or
    /// visitor text). Empty while in flight.
    fn deployment_log(
        &self,
        project: &ProjectRef,
        deploy_id: &str,
        preview: bool,
        label: &str,
    ) -> impl Future<Output = Result<String, PlatformError>> + Send;
    /// Restore `sha` as the serving tree in one commit. Native only
    /// commits (the caller triggers the deploy itself); Noite pins the
    /// rejected tip and drives the rollback through the deploy path, so
    /// the result carries the deployment to poll.
    fn rollback(
        &self,
        project: &ProjectRef,
        sha: &str,
        author_name: &str,
        author_email: &str,
        label: &str,
    ) -> impl Future<Output = Result<RollbackResult, PlatformError>> + Send;
}
/// The hosted project ref for `app`, or `None` when the app runs native.
/// A `noite` row with no hosted id is a bug, never a native app: fail
/// loudly instead of reading the wrong backend.
pub fn project_ref(app: &crate::apps::App) -> Result<Option<ProjectRef>, PlatformError> {
    if app.platform == PlatformKind::Native {
        return Ok(None);
    }
    let Some(noite_project_id) = app.noite_project_id.clone() else {
        return Err(PlatformError::Internal(anyhow::anyhow!(
            "app {} is flagged noite with no hosted project id",
            app.slug
        )));
    };
    Ok(Some(ProjectRef {
        app_id: app.id.clone(),
        slug: app.slug.clone(),
        noite_project_id: Some(noite_project_id),
    }))
}

/// The backend a read runs on: native resolves the local mirror, Noite
/// mints a per-action project grant. Call sites switch once on
/// [`backend_for`]; every method below keeps the shared output shape for
/// both backends, so tools and console routes format once.
pub enum Backend {
    Native(NativePlatform, ProjectRef),
    Noite(NoitePlatform, ProjectRef),
}

/// The backend for `app`: Noite when the row names a hosted project and
/// the client is configured, else native. A `noite` row without a
/// configured client is an internal error, never a silent native read.
pub fn backend_for(
    state: &crate::mcp::McpState,
    app: &crate::apps::App,
) -> Result<Backend, PlatformError> {
    let native_ref = || ProjectRef {
        app_id: app.id.clone(),
        slug: app.slug.clone(),
        noite_project_id: None,
    };
    match project_ref(app)? {
        Some(project) => match &state.noite {
            Some(noite) => Ok(Backend::Noite(noite.clone(), project)),
            None => Err(PlatformError::Internal(anyhow::anyhow!(
                "app {} is flagged noite without a configured Noite client",
                app.slug
            ))),
        },
        None => Ok(Backend::Native(
            NativePlatform::new(
                state.pool.clone(),
                state.alloc,
                state.store.clone(),
                state.git.clone(),
                state.sync.clone(),
            ),
            native_ref(),
        )),
    }
}

impl Backend {
    /// The project the call addresses (native: the app row; Noite: the
    /// hosted id).
    pub fn project(&self) -> ProjectRef {
        match self {
            Backend::Native(_, project) => project.clone(),
            Backend::Noite(_, project) => project.clone(),
        }
    }

    pub async fn read_tree(
        &self,
        rev: Option<&str>,
        prefix: Option<&str>,
        label: &str,
    ) -> Result<TreeListing, PlatformError> {
        match self {
            Backend::Native(n, p) => n.read_tree(p, rev, prefix, label).await,
            Backend::Noite(n, p) => n.read_tree(p, rev, prefix, label).await,
        }
    }

    pub async fn read_file(
        &self,
        rev: Option<&str>,
        path: &str,
        label: &str,
    ) -> Result<FileContent, PlatformError> {
        match self {
            Backend::Native(n, p) => n.read_file(p, rev, path, label).await,
            Backend::Noite(n, p) => n.read_file(p, rev, path, label).await,
        }
    }

    pub async fn search(
        &self,
        rev: Option<&str>,
        query: &str,
        opts: &SearchOptions,
        label: &str,
    ) -> Result<SearchResults, PlatformError> {
        match self {
            Backend::Native(n, p) => n.search(p, rev, query, opts, label).await,
            Backend::Noite(n, p) => n.search(p, rev, query, opts, label).await,
        }
    }

    pub async fn history(
        &self,
        rev: Option<&str>,
        path: Option<&str>,
        skip: usize,
        limit: usize,
        label: &str,
    ) -> Result<HistoryPage, PlatformError> {
        match self {
            Backend::Native(n, p) => n.history(p, rev, path, skip, limit, label).await,
            Backend::Noite(n, p) => n.history(p, rev, path, skip, limit, label).await,
        }
    }

    pub async fn commit_detail(
        &self,
        sha: &str,
        paths: &[String],
        label: &str,
    ) -> Result<CommitDetail, PlatformError> {
        match self {
            Backend::Native(n, p) => n.commit_detail(p, sha, paths, label).await,
            Backend::Noite(n, p) => n.commit_detail(p, sha, paths, label).await,
        }
    }

    pub async fn diff(
        &self,
        base: &str,
        head: &str,
        label: &str,
    ) -> Result<DiffResult, PlatformError> {
        match self {
            Backend::Native(n, p) => n.diff(p, base, head, label).await,
            Backend::Noite(n, p) => n.diff(p, base, head, label).await,
        }
    }

    pub async fn archive(
        &self,
        rev: Option<&str>,
        label: &str,
    ) -> Result<ArchiveInfo, PlatformError> {
        match self {
            Backend::Native(n, p) => n.archive(p, rev, label).await,
            Backend::Noite(n, p) => n.archive(p, rev, label).await,
        }
    }
    /// Commit `req` onto the main ref through the app's backend.
    pub async fn commit_direct(
        &self,
        req: PendingCommit,
        label: &str,
    ) -> Result<CommitResult, PlatformError> {
        match self {
            Backend::Native(n, p) => n.commit_direct(p, req, label).await,
            Backend::Noite(n, p) => n.commit_direct(p, req, label).await,
        }
    }

    /// One deployment's status through the app's backend.
    pub async fn deployment_status(
        &self,
        deploy_id: &str,
        preview: bool,
        label: &str,
    ) -> Result<DeploymentInfo, PlatformError> {
        match self {
            Backend::Native(n, p) => n.deployment_status(p, deploy_id, preview, label).await,
            Backend::Noite(n, p) => n.deployment_status(p, deploy_id, preview, label).await,
        }
    }

    /// One deployment's stored build log through the app's backend.
    pub async fn deployment_log(
        &self,
        deploy_id: &str,
        preview: bool,
        label: &str,
    ) -> Result<String, PlatformError> {
        match self {
            Backend::Native(n, p) => n.deployment_log(p, deploy_id, preview, label).await,
            Backend::Noite(n, p) => n.deployment_log(p, deploy_id, preview, label).await,
        }
    }

    /// Restore `sha` through the app's backend.
    pub async fn rollback(
        &self,
        sha: &str,
        author_name: &str,
        author_email: &str,
        label: &str,
    ) -> Result<RollbackResult, PlatformError> {
        match self {
            Backend::Native(n, p) => n.rollback(p, sha, author_name, author_email, label).await,
            Backend::Noite(n, p) => n.rollback(p, sha, author_name, author_email, label).await,
        }
    }
}

pub fn dogfood_for(noite: Option<&NoitePlatform>, owner_id: &str) -> bool {
    match noite {
        Some(n) => n.dogfood_for(owner_id),
        None => false,
    }
}

/// The configured Noite client when `owner_id` is in the dogfood set
/// (`OUTER_NOITE_DOGFOOD`), else `None`: one call that both create paths
/// and the admin override share, so native stays untouched without it.
pub fn dogfood_client<'a>(
    noite: Option<&'a NoitePlatform>,
    owner_id: &str,
) -> Option<&'a NoitePlatform> {
    noite.filter(|n| n.dogfood_for(owner_id))
}

/// The Noite client for a hosted create: the configured client when
/// hosted-only mode is on (every account, dogfood set aside), else the
/// dogfood client for `owner_id`. `None` in hosted-only mode means the
/// caller must refuse rather than fall back to a native create (boot
/// already refuses that combination; this keeps any residual native
/// create path honest).
pub fn hosted_client<'a>(
    noite: Option<&'a NoitePlatform>,
    hosted_only: bool,
    owner_id: &str,
) -> Option<&'a NoitePlatform> {
    if hosted_only {
        noite
    } else {
        dogfood_client(noite, owner_id)
    }
}

/// True when the app has deploy history: any row in `deploy` for it, or a
/// recorded tip sha. The phase-4 mover is the only path that switches such
/// an app, so `outer admin platform` refuses them (see [`refuse_switch`]).
pub async fn has_deploys(pool: &SqlitePool, app_id: &str) -> anyhow::Result<bool> {
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM deploy WHERE app_id = ?1")
        .bind(app_id)
        .fetch_one(pool)
        .await?;
    if rows > 0 {
        return Ok(true);
    }
    let tip: Option<String> = sqlx::query_scalar("SELECT last_deploy_sha FROM app WHERE id = ?1")
        .bind(app_id)
        .fetch_optional(pool)
        .await?
        .flatten();
    Ok(tip.is_some())
}

/// Refuse a platform switch for an app with deploy history: without the
/// phase-4 mover the switch would orphan its fleets, git history and data.
pub fn refuse_switch(slug: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "refusing to switch {slug:?}: it has deploys; move it with the phase-4 mover (`outer admin migrate-app`), not by flipping the flag"
    )
}
/// Switch a Noite app back to native: delete the hosted project first so
/// nothing billable lingers, then clear the row (`platform = 'native'`,
/// `noite_project_id = NULL`) and the in-memory copy together. A row that
/// names no hosted id skips the delete and just clears. Refuses to invent
/// a client: without the configured Noite backend the switch would orphan
/// the hosted project.
pub async fn switch_to_native(
    pool: &SqlitePool,
    noite: Option<&NoitePlatform>,
    data_dir: &std::path::Path,
    app: &mut crate::apps::App,
) -> anyhow::Result<()> {
    // First read-only check, before the hosted env read, lifecycle admission
    // or project delete: a hosted row created since migration 0023 has no
    // native uid/port, and a native row without them cannot wake or deploy.
    // This path has no allocation policy, so it refuses instead of inventing
    // an identity; the row, its hosted id and the in-memory copy stay as
    // they were. A hosted row created before the migration (or adopted by a
    // move) still carries its identity and is unaffected.
    if app.native_identity().is_err() {
        anyhow::bail!(
            "{:?} is hosted with no native uid/port, so switching it back would leave a native row without an execution identity; the switch is refused (a move that allocates one belongs to the phase-4 mover)",
            app.slug
        );
    }
    // Read-only preflight before admission: a missing client or sealed hosted
    // env refuses without creating a lifecycle row. Only the hosted delete
    // below is an effect.
    let cleanup = if let Some(hosted_id) = app.noite_project_id.clone() {
        let Some(n) = noite else {
            anyhow::bail!(
                "{:?} has hosted project {hosted_id:?}: configure the Noite client (OUTER_NOITE_GRANT_FILE) so the switch can delete it, not orphan it",
                app.slug
            );
        };
        let project = ProjectRef {
            app_id: app.id.clone(),
            slug: app.slug.clone(),
            noite_project_id: Some(hosted_id.clone()),
        };
        // Sealed hosted values cannot be read back, so deleting the project
        // would discard them without a copy. Refuse until they are removed.
        match settings::NoiteSettings::for_project(n, project.clone())
            .list_env("admin:switch")
            .await
        {
            Ok(rows) if !rows.is_empty() => anyhow::bail!(
                "{:?} has {} hosted env/secrets; delete them in the console first (their values are write-only and cannot be copied back), then switch",
                app.slug,
                rows.len()
            ),
            Ok(_) => {}
            Err(err) if err.is_not_found() => {}
            Err(err) => anyhow::bail!(
                "cannot verify {:?}'s hosted env before switching: {err:#}",
                app.slug
            ),
        }
        Some((n, project))
    } else {
        None
    };

    // A switch deletes the hosted destination and can destroy a moved source's
    // only live copy. Take the same durable lifecycle identity and process run
    // lock as delete, so a live move refuses here and a retained/uncertain
    // source stays fail-closed. A crash leaves this exact operation resumable;
    // it is not silently retried by another owner.
    let operation = crate::apps::lifecycle::admit(
        pool,
        &app.id,
        &app.slug,
        crate::apps::lifecycle::Kind::Switch,
        None,
        None,
    )
    .await
    .map_err(|err| anyhow::anyhow!("{err}"))?;
    let _run = crate::apps::lifecycle::RunGuard::acquire(data_dir, &operation.operation_id)
        .map_err(|err| anyhow::anyhow!("{err}"))?;
    if let Some((n, project)) = cleanup {
        match n.delete_project(&project).await {
            Ok(()) => {}
            // Already gone (an out-of-band delete, or a retry after the row
            // update below failed): done, not an error — same as
            // `apps/delete.rs`.
            Err(err) if err.is_not_found() => {}
            Err(err) => return Err(anyhow::anyhow!("deleting the hosted project: {err:#}")),
        }
    }
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let updated = sqlx::query(
        "UPDATE app SET platform = 'native', noite_project_id = NULL \
         WHERE id = ?1 AND lifecycle_operation_id = ?2",
    )
    .bind(&app.id)
    .bind(&operation.operation_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if updated != 1 {
        anyhow::bail!(
            "app {:?} changed under switch operation {:?}",
            app.slug,
            operation.operation_id
        );
    }
    crate::apps::lifecycle::finish_conn(&mut tx, &operation.operation_id, &app.id).await?;
    tx.commit().await?;
    crate::platform::policy::forget_app(pool, &app.id).await?;
    app.platform = PlatformKind::Native;
    app.noite_project_id = None;
    Ok(())
}

/// Point an existing app at a hosted project after cutover verification. This
/// is the same pair of fields [`provision_dogfood_project`] writes, with the
/// hosted policy row so noite's edge decision hook sees a provisioned app.
/// The update is idempotent for the same destination and refuses to hijack a
/// row that already names another project.
pub async fn adopt_hosted_pointer(
    pool: &SqlitePool,
    app: &mut crate::apps::App,
    hosted_id: &str,
) -> anyhow::Result<()> {
    let updated = sqlx::query(
        "UPDATE app SET platform = 'noite', noite_project_id = ?1 \
         WHERE id = ?2 AND migration_state <> 'complete' \
         AND ((platform = 'native' AND noite_project_id IS NULL) \
              OR (platform = 'noite' AND noite_project_id = ?1))",
    )
    .bind(hosted_id)
    .bind(&app.id)
    .execute(pool)
    .await?
    .rows_affected();
    if updated != 1 {
        let current: Option<(String, Option<String>, String)> = sqlx::query_as(
            "SELECT platform, noite_project_id, migration_state FROM app WHERE id = ?1",
        )
        .bind(&app.id)
        .fetch_optional(pool)
        .await?;
        anyhow::bail!(
            "app {:?} cannot adopt hosted project {hosted_id:?}: current row is {current:?} \
             (a completed move or another hosted project owns it)",
            app.slug
        );
    }
    let now = crate::apps::now_ms();
    usage::sync_project_owner(pool, &app.id, now).await?;
    policy::ensure_provisioned(pool, &app.id, now).await?;
    app.platform = PlatformKind::Noite;
    app.noite_project_id = Some(hosted_id.to_string());
    Ok(())
}

/// Undo [`adopt_hosted_pointer`] on a failed cutover. Only a row that still
/// names exactly this destination is changed; the migration fence is left in
/// place, so the native source stays 503 until the operation is rolled back.
pub async fn restore_native_pointer(
    pool: &SqlitePool,
    app_id: &str,
    expected_hosted_id: &str,
) -> anyhow::Result<bool> {
    let updated = sqlx::query(
        "UPDATE app SET platform = 'native', noite_project_id = NULL \
         WHERE id = ?1 AND platform = 'noite' AND noite_project_id = ?2 \
         AND migration_state <> 'complete'",
    )
    .bind(app_id)
    .bind(expected_hosted_id)
    .execute(pool)
    .await?
    .rows_affected();
    if updated == 1 {
        policy::forget_app(pool, app_id).await?;
        // The hosted usage snapshot is owned by the pointer: once the row is
        // native again the project is no longer a billable hosted app.
        sqlx::query("DELETE FROM noite_project_owner WHERE app_id = ?1")
            .bind(app_id)
            .execute(pool)
            .await?;
    }
    Ok(updated == 1)
}

/// Best-effort hosted cleanup after a failed create or seed: the local row
/// is going away, so delete the hosted project it named (if any) without
/// ever failing the cleanup itself. A missing backend or a failed delete
/// warns loudly instead: the orphan keeps only its `outer.owner` label and
/// an operator can find it by listing that label.
pub async fn cleanup_hosted_project(noite: Option<&NoitePlatform>, app: &crate::apps::App) {
    let Some(hosted_id) = app.noite_project_id.as_deref() else {
        return;
    };
    let Some(n) = noite else {
        tracing::warn!(
            slug = %app.slug,
            "seed failed after provisioning hosted project {hosted_id:?} with no Noite client; the project lingers under its outer.owner label"
        );
        return;
    };
    match n
        .delete_project(&ProjectRef {
            app_id: app.id.clone(),
            slug: app.slug.clone(),
            noite_project_id: Some(hosted_id.to_string()),
        })
        .await
    {
        Ok(()) => {}
        // Already gone (a seed retry cleaned it, or it was removed out of
        // band): done, not a warning — same as `apps/delete.rs`.
        Err(err) if err.is_not_found() => {}
        Err(err) => tracing::warn!(
            slug = %app.slug,
            error = %format!("{err:#}"),
            "seed failed and the hosted project {hosted_id:?} would not delete; it lingers under its outer.owner label"
        ),
    }
}

/// Materialize the template seed into a freshly provisioned (empty) hosted
/// project: one root commit carrying the same files the local mirror
/// imported, batched to Noite's 100-write / 25 MiB commit cap.
///
/// Deterministic idempotency keys (per app, message part and batch) make a
/// retry after a crash converge: batch 1 replays its root commit, later
/// batches parent on the replayed sha. The seed is committed exactly once
/// per creation, before the row is deployed or flagged live; a failure is
/// the caller's seed-failure path, which removes the row and the hosted
/// project so the slug stays claimable.
pub async fn seed_hosted_project(
    noite: &NoitePlatform,
    project: &ProjectRef,
    seed_dir: &std::path::Path,
    message: &str,
) -> anyhow::Result<String> {
    use crate::git::commit::{FileWrite, WriteBody};
    let files = crate::git::commit::collect_dir(seed_dir)?;
    anyhow::ensure!(!files.is_empty(), "the template seed has no files");
    // Batch conservatively under the 25 MiB decoded cap: base64 inflates a
    // put by ~4/3, so 18 MiB of decoded bytes stays under Noite's 40 MiB
    // commit body even when every file is binary.
    const BATCH_BYTES: usize = 18 * 1024 * 1024;
    let mut batches: Vec<Vec<crate::git::commit::RawFile>> = Vec::new();
    let mut batch: Vec<crate::git::commit::RawFile> = Vec::new();
    let mut batch_bytes = 0usize;
    for file in files {
        if !batch.is_empty() && (batch.len() >= 100 || batch_bytes + file.bytes.len() > BATCH_BYTES)
        {
            batches.push(std::mem::take(&mut batch));
            batch_bytes = 0;
        }
        batch_bytes += file.bytes.len();
        batch.push(file);
    }
    if !batch.is_empty() {
        batches.push(batch);
    }
    let total = batches.len();
    // One seed commit batch tree on a named draft, then ONE promote: the
    // main move is the only deploy trigger, so batching never boots the app
    // several times or publishes an intermediate seed.
    let draft = seed_key(&project.app_id, message, usize::MAX).replace("outer-seed-", "seed-");
    let draft = draft.chars().take(64).collect::<String>();
    let draft_ref = format!("refs/drafts/{draft}");
    noite
        .delete_draft(project, &draft, "platform:seed")
        .await
        .ok();
    let mut parent: Option<String> = None;
    for (index, batch) in batches.into_iter().enumerate() {
        let writes = batch
            .into_iter()
            .map(|file| {
                let body = match String::from_utf8(file.bytes) {
                    // Noite's text put caps at 256 KiB; larger text rides the
                    // same base64 path as binary so the seed never silently
                    // drops a file.
                    Ok(text)
                        if !text.as_bytes().contains(&0)
                            && text.len() <= crate::git::commit::MAX_TEXT_BYTES =>
                    {
                        WriteBody::Text(text)
                    }
                    Ok(text) => WriteBody::Base64(base64::Engine::encode(
                        &base64::engine::general_purpose::STANDARD,
                        text.as_bytes(),
                    )),
                    Err(err) => WriteBody::Base64(base64::Engine::encode(
                        &base64::engine::general_purpose::STANDARD,
                        err.as_bytes(),
                    )),
                };
                FileWrite {
                    path: file.path,
                    body,
                    expect_blob: None,
                }
            })
            .collect();
        let part_message = if total == 1 {
            message.to_string()
        } else {
            format!("{message} [{}/{total}]", index + 1)
        };
        let content_base = if parent.is_some() {
            Some(draft_ref.as_str())
        } else {
            None
        };
        let req = PendingCommit {
            message: part_message.clone(),
            base: parent.clone(),
            author_name: "Outer".to_string(),
            author_email: "seed@outer.invalid".to_string(),
            changes: crate::git::commit::CommitChanges {
                writes,
                ..Default::default()
            },
            idempotency_key: seed_key(&project.app_id, message, index),
        };
        let outcome = noite
            .commit_draft(
                project,
                &draft,
                &req,
                content_base,
                parent.as_deref(),
                "platform:seed",
            )
            .await?;
        parent = Some(outcome.sha);
    }
    // Promote the fully built draft once; its notify is the single boot
    // deploy the create path then joins.
    let promoted = noite
        .promote(
            project,
            &draft,
            None,
            &seed_key(&project.app_id, message, usize::MAX),
            "platform:seed",
        )
        .await?;
    Ok(promoted)
}

/// The retry-stable key for one seed batch: app, seed message and batch
/// index. Derived (never random) so a crashed create replays instead of
/// duplicating a root commit or a later batch.
fn seed_key(app_id: &str, message: &str, batch: usize) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(b"outer-seed");
    hasher.update([0]);
    hasher.update(app_id.as_bytes());
    hasher.update([0]);
    hasher.update(message.as_bytes());
    hasher.update([0]);
    hasher.update(batch.to_string().as_bytes());
    let hex: String = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("outer-seed-{}", &hex[..40])
}

/// Provision the Noite project for a hosted app row.
///
/// The hosted `create_app` path inserts its row as `platform = 'noite'`
/// with no native uid or ports and calls this before seeding; the phase-4
/// mover also calls it on an existing native row being switched. Either
/// way, on success the row names the hosted project id. The create carries
/// `outer.owner` plus an idempotency key derived from the owner and slug
/// (`outer-create-{owner}-{slug}`), so a retry after a crash adopts the
/// project the first attempt created; the `outer.app` label is then set to
/// the app id (spec §4.3), which names the row for label-filtered lookups.
/// The pointer write compares `migration_state` and
/// `lifecycle_operation_id` in one statement: a row a delete, rename or
/// fence already owns refuses the write and the just-created project is
/// removed. Callers wrap this in their seed-failure cleanup: any error
/// removes the row again and the slug stays claimable.
pub async fn provision_dogfood_project(
    pool: &SqlitePool,
    noite: &NoitePlatform,
    owner_id: &str,
    app: &mut crate::apps::App,
) -> anyhow::Result<()> {
    // A switch must never hide data the product still owns: native secrets
    // and native domain claims do not move to Noite here, and their values
    // cannot be read back. New dogfood apps have neither.
    let secrets: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM app_secret WHERE app_id = ?1")
        .bind(&app.id)
        .fetch_one(pool)
        .await?;
    if secrets > 0 {
        anyhow::bail!(
            "refusing to move {:?} to Noite: it has {secrets} local secret(s), and their write-only values cannot be copied; delete them or move after re-entering them",
            app.slug
        );
    }
    let claims: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM app_domain WHERE app_id = ?1")
        .bind(&app.id)
        .fetch_one(pool)
        .await?;
    if claims > 0 {
        anyhow::bail!(
            "refusing to move {:?} to Noite: its native custom-domain claim would become unmanageable; remove it first",
            app.slug
        );
    }
    let project = noite
        .create_project(CreateProject {
            owner_id,
            slug: &app.slug,
            name: app.name.as_deref(),
        })
        .await
        .map_err(|err| anyhow::anyhow!("provisioning the hosted project: {err:#}"))?;
    let Some(hosted_id) = project.noite_project_id.clone() else {
        anyhow::bail!("provisioning the hosted project: the backend returned no project id");
    };
    // Record the id on the in-memory app before the calls that can still
    // fail: the seed-failure cleanup deletes the hosted project by this id
    // even when the label patch or the row update below never ran.
    app.noite_project_id = Some(hosted_id.clone());
    noite
        .set_labels(
            &hosted_id,
            std::collections::HashMap::from([("outer.app".to_string(), app.id.clone())]),
        )
        .await
        .map_err(|err| anyhow::anyhow!("recording the outer.app label: {err:#}"))?;
    // Initial plan limits (stack spec §4.9). The create body cannot carry
    // them yet (gap G-create-config), so this is a replay-safe full
    // replacement after create and before the row flips. Ordering matters:
    // a retry re-creates the same project (idempotency key), re-labels it,
    // then re-applies the same limits.
    let plan = crate::apps::always_on::owner_plan(pool, owner_id).await?;
    // Use the current row, not the caller's snapshot: an owner may have
    // changed visibility/keep-warm while the switch was provisioning.
    let (visibility, always_on) = match crate::apps::get_by_id(pool, &app.id).await? {
        Some(current) => (current.visibility, current.always_on),
        None => (app.visibility, app.always_on),
    };
    settings::NoiteSettings::for_project(
        noite,
        ProjectRef {
            app_id: app.id.clone(),
            slug: app.slug.clone(),
            noite_project_id: Some(hosted_id.clone()),
        },
    )
    .apply_plan_limits(&plan, visibility, always_on)
    .await
    .map_err(|err| anyhow::anyhow!("applying the hosted project's initial limits: {err:#}"))?;
    // Record the hosted id on the row with the same compare a lifecycle
    // admission makes: only while the app is open. A Purge (or rename)
    // admitted while provisioning waited holds `lifecycle_operation_id`, so
    // this write loses and the just-created project is removed below: the
    // create never records a hosted project under a row the owner is
    // deleting, and the seed that follows never starts. When the write wins
    // first, a purge admitted afterwards reads the committed id and deletes
    // the project with the row.
    let updated = sqlx::query(
        "UPDATE app SET platform = 'noite', noite_project_id = ?1 \
         WHERE id = ?2 AND migration_state = 'none' AND lifecycle_operation_id IS NULL",
    )
    .bind(project.noite_project_id.as_deref())
    .bind(&app.id)
    .execute(pool)
    .await?;
    if updated.rows_affected() != 1 {
        // The row went away, was fenced, or is owned by a lifecycle
        // operation mid-provision: the just-created hosted project would
        // orphan, so remove it by the in-memory id the row no longer
        // carries, then fail. A delete failure warns loudly with the id for
        // manual deletion — same ownership as `cleanup_hosted_project`.
        let orphan = ProjectRef {
            app_id: app.id.clone(),
            slug: app.slug.clone(),
            noite_project_id: Some(hosted_id.clone()),
        };
        match noite.delete_project(&orphan).await {
            Ok(()) => {}
            Err(err) if err.is_not_found() => {}
            Err(err) => tracing::warn!(
                slug = %app.slug,
                error = %format!("{err:#}"),
                "provisioned hosted project {hosted_id:?} for an app that is gone or lifecycle-owned and could not remove it; delete it manually"
            ),
        }
        let current: Option<(String, Option<String>)> =
            sqlx::query_as("SELECT migration_state, lifecycle_operation_id FROM app WHERE id = ?1")
                .bind(&app.id)
                .fetch_optional(pool)
                .await?;
        match current {
            None => anyhow::bail!(
                "app {:?} vanished mid-provision; the hosted project was removed",
                app.slug
            ),
            Some((state, lifecycle)) => anyhow::bail!(
                "app {:?} is no longer open mid-provision (migration_state {state:?}, lifecycle operation {lifecycle:?}); the hosted project was removed",
                app.slug
            ),
        }
    }
    // Snapshot the owner for usage that may land after the app is deleted.
    crate::platform::usage::sync_project_owner(pool, &app.id, crate::apps::now_ms()).await?;
    crate::platform::policy::ensure_provisioned(pool, &app.id, crate::apps::now_ms()).await?;
    app.platform = PlatformKind::Noite;
    app.noite_project_id = project.noite_project_id;
    Ok(())
}

/// Recheck deploy history after a `noite` switch provisioned the hosted
/// project: a first deploy may have queued while Noite provisioned, after
/// the pre-switch check passed. On a hit the switch is compensated — the
/// just-provisioned project is deleted again best-effort and the row and
/// the copy flip back to native — and refused, so the app keeps its deploy
/// history on native. Even when the compensating delete fails the row still
/// flips back (a later `native` switch cannot retry: deploys now refuse it),
/// and the failure warns loudly with the project id for manual deletion. A
/// switch with no deploy history succeeds untouched.
pub async fn recheck_switch_admission(
    pool: &SqlitePool,
    noite: &NoitePlatform,
    app: &mut crate::apps::App,
) -> anyhow::Result<()> {
    if has_deploys(pool, &app.id).await? {
        if let Some(hosted_id) = app.noite_project_id.clone() {
            let orphan = ProjectRef {
                app_id: app.id.clone(),
                slug: app.slug.clone(),
                noite_project_id: Some(hosted_id.clone()),
            };
            match noite.delete_project(&orphan).await {
                Ok(()) => {}
                Err(err) if err.is_not_found() => {}
                Err(err) => tracing::warn!(
                    slug = %app.slug,
                    error = %format!("{err:#}"),
                    "switch compensated to native but hosted project {hosted_id:?} would not delete; delete it manually"
                ),
            }
        }
        sqlx::query("UPDATE app SET platform = 'native', noite_project_id = NULL WHERE id = ?1")
            .bind(&app.id)
            .execute(pool)
            .await?;
        crate::platform::policy::forget_app(pool, &app.id).await?;
        app.platform = PlatformKind::Native;
        app.noite_project_id = None;
        return Err(refuse_switch(&app.slug));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn deploy_status_mapping_covers_the_target_vocabulary() {
        // Terminal states map exactly; in-flight states collapse onto the
        // Outer words agents already read.
        assert_eq!(outer_deploy_status("serving"), "success");
        assert_eq!(outer_deploy_status("failed"), "failed");
        assert_eq!(outer_deploy_status("cancelled"), "cancelled");
        assert_eq!(outer_deploy_status("stopped"), "stalled");
        assert_eq!(outer_deploy_status("superseded"), "stalled");
        assert_eq!(outer_deploy_status("queued"), "queued");
        assert_eq!(outer_deploy_status("building"), "building");
        assert_eq!(outer_deploy_status("checking"), "building");
        assert_eq!(outer_deploy_status("activating"), "deploying");
        // The v1 deploy vocabulary Noite serves through the same endpoint
        // passes through unchanged.
        assert_eq!(outer_deploy_status("success"), "success");
        assert_eq!(outer_deploy_status("stalled"), "stalled");
        assert!(is_terminal_deploy_status("success"));
        assert!(is_terminal_deploy_status("failed"));
        assert!(!is_terminal_deploy_status("building"));
        assert!(!is_terminal_deploy_status("deploying"));
    }

    use super::*;

    async fn setup() -> (tempfile::TempDir, SqlitePool) {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("outer.sqlite"))
            .await
            .unwrap();
        (dir, pool)
    }

    async fn make_app(pool: &SqlitePool, slug: &str) -> crate::apps::App {
        let owner = crate::apps::ensure_account(pool, "ana@example.com")
            .await
            .unwrap();
        let alloc = crate::apps::Allocation {
            uid_range: (210_000, 210_009),
            port_range: (18_000, 18_099),
        };
        crate::apps::create(
            pool,
            &owner,
            slug,
            None,
            &alloc,
            crate::limits::app_limit(""),
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn switch_to_native_refuses_a_retained_or_live_move() {
        let (dir, pool) = setup().await;
        let app = make_app(&pool, "groceries").await;
        sqlx::query(
            "INSERT INTO app_migration \
             (operation_id, app_id, slug, destination, dest_project_id, phase, actor_uid, \
              actor_host, created_at, updated_at, destination_activated_at) \
             VALUES ('op-done', ?1, 'groceries', 'noite', 'h-1', 'completed', 1, 'test', 1, 1, 1)",
        )
        .bind(&app.id)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE app SET migration_state = 'complete', migration_operation_id = 'op-done', \
             platform = 'noite', noite_project_id = NULL WHERE id = ?1",
        )
        .bind(&app.id)
        .execute(&pool)
        .await
        .unwrap();
        let mut kept = crate::apps::get_by_slug(&pool, "groceries")
            .await
            .unwrap()
            .unwrap();
        let err = switch_to_native(&pool, None, dir.path(), &mut kept)
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("cannot be switched back"),
            "{err:#}"
        );
        assert_eq!(kept.noite_project_id, None);
        // A live move refuses before any hosted effect.
        sqlx::query(
            "UPDATE app SET migration_state = 'none', migration_operation_id = NULL WHERE id = ?1",
        )
        .bind(&app.id)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO app_migration \
             (operation_id, app_id, slug, destination, phase, actor_uid, actor_host, \
              created_at, updated_at) \
             VALUES ('op-live', ?1, 'groceries', 'artifact', 'started', 1, 'test', 2, 2)",
        )
        .bind(&app.id)
        .execute(&pool)
        .await
        .unwrap();
        let err = switch_to_native(&pool, None, dir.path(), &mut kept)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("live migration"), "{err:#}");
    }

    #[tokio::test]
    async fn switch_to_native_clears_the_row_and_the_copy() {
        let (dir, pool) = setup().await;
        // A native app with no hosted id clears trivially, no client needed.
        let mut app = make_app(&pool, "groceries").await;
        switch_to_native(&pool, None, dir.path(), &mut app)
            .await
            .unwrap();
        assert_eq!(app.platform, PlatformKind::Native);
        assert_eq!(app.noite_project_id, None);
        // A row that already reads `noite` but names no hosted id also
        // clears without dialing anywhere.
        sqlx::query("UPDATE app SET platform = 'noite' WHERE id = ?1")
            .bind(&app.id)
            .execute(&pool)
            .await
            .unwrap();
        let mut app = crate::apps::get_by_slug(&pool, "groceries")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(app.platform, PlatformKind::Noite);
        switch_to_native(&pool, None, dir.path(), &mut app)
            .await
            .unwrap();
        assert_eq!(app.platform, PlatformKind::Native);
        assert_eq!(app.noite_project_id, None);
        let row = crate::apps::get_by_slug(&pool, "groceries")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.platform, PlatformKind::Native);
        assert_eq!(row.noite_project_id, None);
    }

    /// A hosted row created under this schema has no native identity and this
    /// command has no allocation policy: it refuses as the first read-only
    /// check, before reading hosted env, admitting a lifecycle operation or
    /// deleting the project. A row that names a project and one that names
    /// none both keep their state and send nothing to Noite.
    #[tokio::test]
    async fn switch_to_native_refuses_a_hosted_row_without_native_identity() {
        let (dir, pool) = setup().await;
        let owner = crate::apps::ensure_account(&pool, "ana@example.com")
            .await
            .unwrap();
        let deleted = std::sync::Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let api_base = stub_noite(deleted.clone(), "[]").await;
        let noite = NoitePlatform::for_tests(&api_base);

        for (slug, hosted_id) in [("mapped", Some("h-1")), ("bare", None)] {
            let mut app =
                crate::apps::create_hosted(&pool, &owner, slug, None, crate::limits::app_limit(""))
                    .await
                    .unwrap();
            assert!(
                app.native_identity().is_err(),
                "hosted create took no uid/port"
            );
            sqlx::query("UPDATE app SET platform = 'noite', noite_project_id = ?1 WHERE id = ?2")
                .bind(hosted_id)
                .bind(&app.id)
                .execute(&pool)
                .await
                .unwrap();
            app = crate::apps::get_by_slug(&pool, slug)
                .await
                .unwrap()
                .unwrap();
            let err = switch_to_native(&pool, Some(&noite), dir.path(), &mut app)
                .await
                .unwrap_err();
            let text = format!("{err:#}");
            assert!(
                text.contains("no native uid/port"),
                "the refusal must name the missing identity: {text}"
            );
            // Refused means untouched: both copies and the lifecycle state.
            assert_eq!(app.platform, PlatformKind::Noite);
            assert_eq!(app.noite_project_id.as_deref(), hosted_id);
            let row = crate::apps::get_by_slug(&pool, slug)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(row.platform, PlatformKind::Noite);
            assert_eq!(row.noite_project_id.as_deref(), hosted_id);
            assert!(crate::apps::lifecycle::operation_for(&pool, &app.id)
                .await
                .unwrap()
                .is_none());
        }
        assert!(
            deleted.lock().await.is_empty(),
            "the refused switch never reaches the hosted delete"
        );
    }

    #[tokio::test]
    async fn switch_to_native_refuses_to_orphan_without_a_client() {
        let (dir, pool) = setup().await;
        let app = make_app(&pool, "groceries").await;
        sqlx::query("UPDATE app SET platform = 'noite', noite_project_id = 'h-1' WHERE id = ?1")
            .bind(&app.id)
            .execute(&pool)
            .await
            .unwrap();
        let mut app = crate::apps::get_by_slug(&pool, "groceries")
            .await
            .unwrap()
            .unwrap();
        let err = switch_to_native(&pool, None, dir.path(), &mut app)
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("OUTER_NOITE_GRANT_FILE"),
            "{err:#}"
        );
        // Refused means untouched: the row and the copy keep the id, and the
        // read-only preflight left no lifecycle row to abandon.
        assert_eq!(app.platform, PlatformKind::Noite);
        assert_eq!(app.noite_project_id.as_deref(), Some("h-1"));
        assert!(crate::apps::lifecycle::operation_for(&pool, &app.id)
            .await
            .unwrap()
            .is_none());
        let row = crate::apps::get_by_slug(&pool, "groceries")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.platform, PlatformKind::Noite);
        assert_eq!(row.noite_project_id.as_deref(), Some("h-1"));
    }

    /// Route-aware stub for the three switch endpoints: create answers the
    /// hosted id, the label patch is a no-op, deletes are recorded.
    async fn stub_noite(
        deleted: std::sync::Arc<tokio::sync::Mutex<Vec<String>>>,
        hosted_env: &'static str,
    ) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let deleted = deleted.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let mut head = Vec::new();
                    let body_len = loop {
                        let n = socket.read(&mut buf).await.unwrap();
                        if n == 0 {
                            return;
                        }
                        head.extend_from_slice(&buf[..n]);
                        if let Some(end) = head.windows(4).position(|w| w == b"\r\n\r\n") {
                            let headers = String::from_utf8_lossy(&head[..end]);
                            let len = headers
                                .lines()
                                .find_map(|line| {
                                    line.strip_prefix("content-length:")
                                        .or_else(|| line.strip_prefix("Content-Length:"))
                                        .and_then(|v| v.trim().parse::<usize>().ok())
                                })
                                .unwrap_or(0);
                            break (end + 4) + len;
                        }
                    };
                    let mut taken = head.len();
                    while taken < body_len {
                        let n = socket.read(&mut buf).await.unwrap();
                        if n == 0 {
                            return;
                        }
                        taken += n;
                    }
                    let request_line = String::from_utf8_lossy(&head);
                    let mut request_line = request_line.lines();
                    let first = request_line.next().unwrap_or("");
                    let (status, body) = if first.starts_with("POST /v2/grants") {
                        (
                            201u16,
                            "{\"bearer\":\"stub-bearer\",\"grantId\":\"g-1\",\"expiresAt\":\"2030-01-01T00:00:00Z\"}",
                        )
                    } else if first.starts_with("GET /v2/projects/h-1/limits") {
                        // Already reconciled with the Free/unlisted plan, so
                        // provisioning does not write twice (slice 4).
                        (
                            200u16,
                            "{\"monthlyCap\":100000,\"logRetentionDays\":1,\"backupsKeep\":3,\"sleepAfterS\":900,\"indexPolicy\":\"noindex\"}",
                        )
                    } else if first.starts_with("POST /v2/projects") {
                        (
                            201u16,
                            "{\"id\":\"h-1\",\"slug\":\"groceries\",\"labels\":{}}",
                        )
                    } else if first.starts_with("GET /v2/projects/") && first.contains("/env ") {
                        (200u16, hosted_env)
                    } else if first.starts_with("PATCH /v2/projects/") {
                        (200u16, "{}")
                    } else if first.starts_with("DELETE /v2/projects/") {
                        let id = first
                            .split_whitespace()
                            .nth(1)
                            .and_then(|path| path.rsplit('/').next())
                            .unwrap_or("")
                            .to_string();
                        if id == "gone-id" {
                            (
                                404u16,
                                "{\"code\":\"not_found\",\"message\":\"stub: gone\"}",
                            )
                        } else if id == "h-500" {
                            (500u16, "{\"code\":\"internal\",\"message\":\"stub: boom\"}")
                        } else {
                            deleted.lock().await.push(id);
                            (204u16, "")
                        }
                    } else {
                        (
                            404u16,
                            "{\"code\":\"not_found\",\"message\":\"stub: no such route\"}",
                        )
                    };
                    let reason = match status {
                        200 => "OK",
                        201 => "Created",
                        204 => "No Content",
                        404 => "Not Found",
                        500 => "Internal Server Error",
                        _ => "Created",
                    };
                    let response = format!(
                        "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    socket.write_all(response.as_bytes()).await.unwrap();
                });
            }
        });
        format!("http://{addr}")
    }

    /// A deploy queued between the pre-switch check and the post-provision
    /// recheck is compensated: the hosted project is deleted again, the row
    /// and the copy flip back to native, and the switch is refused. With no
    /// deploy the recheck is a no-op and the app stays on Noite.
    #[tokio::test]
    async fn switch_recheck_compensates_a_deploy_queued_mid_switch() {
        let (_dir, pool) = setup().await;
        let deleted = std::sync::Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let api_base = stub_noite(deleted.clone(), "[]").await;
        let noite = NoitePlatform::for_tests(&api_base);
        let owner = crate::apps::ensure_account(&pool, "ana@example.com")
            .await
            .unwrap();

        // Happy path first: provision, no deploy, recheck passes.
        let mut app = make_app(&pool, "groceries").await;
        provision_dogfood_project(&pool, &noite, &owner, &mut app)
            .await
            .unwrap();
        assert_eq!(app.platform, PlatformKind::Noite);
        recheck_switch_admission(&pool, &noite, &mut app)
            .await
            .unwrap();
        assert_eq!(app.platform, PlatformKind::Noite);
        assert!(deleted.lock().await.is_empty());

        // The race: a first deploy queues after provisioning, before the
        // recheck. The switch is compensated and refused.
        sqlx::query(
            "INSERT INTO deploy (id, app_id, sha, status, created_at) VALUES (?1, ?2, ?3, 'queued', ?4)",
        )
        .bind("deploy-1")
        .bind(&app.id)
        .bind("abc123")
        .bind(1i64)
        .execute(&pool)
        .await
        .unwrap();
        let err = recheck_switch_admission(&pool, &noite, &mut app)
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("has deploys"),
            "must refuse the raced switch: {err:#}"
        );
        assert_eq!(app.platform, PlatformKind::Native);
        assert_eq!(app.noite_project_id, None);
        assert_eq!(*deleted.lock().await, vec!["h-1".to_string()]);
        let row = crate::apps::get_by_slug(&pool, "groceries")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.platform, PlatformKind::Native);
        assert_eq!(row.noite_project_id, None);
    }

    /// A hosted project deleted out of band (or by a retry whose row update
    /// failed) is done, not an error: the switch still clears the row.
    #[tokio::test]
    async fn switch_to_native_treats_a_missing_hosted_project_as_done() {
        let (dir, pool) = setup().await;
        let deleted = std::sync::Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let api_base = stub_noite(deleted.clone(), "[]").await;
        let noite = NoitePlatform::for_tests(&api_base);
        let app = make_app(&pool, "groceries").await;
        sqlx::query(
            "UPDATE app SET platform = 'noite', noite_project_id = 'gone-id' WHERE id = ?1",
        )
        .bind(&app.id)
        .execute(&pool)
        .await
        .unwrap();
        let mut app = crate::apps::get_by_slug(&pool, "groceries")
            .await
            .unwrap()
            .unwrap();
        switch_to_native(&pool, Some(&noite), dir.path(), &mut app)
            .await
            .unwrap();
        assert_eq!(app.platform, PlatformKind::Native);
        assert_eq!(app.noite_project_id, None);
        let row = crate::apps::get_by_slug(&pool, "groceries")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.platform, PlatformKind::Native);
        assert_eq!(row.noite_project_id, None);
        assert!(deleted.lock().await.is_empty());
    }

    /// The owner deletes the still-native app mid-provision: the row update
    /// hits zero rows, the just-created hosted project is removed by the
    /// in-memory id, and provisioning fails instead of reporting success.
    #[tokio::test]
    async fn provision_cleans_up_when_the_row_is_gone() {
        let (_dir, pool) = setup().await;
        let deleted = std::sync::Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let api_base = stub_noite(deleted.clone(), "[]").await;
        let noite = NoitePlatform::for_tests(&api_base);
        let owner = crate::apps::ensure_account(&pool, "ana@example.com")
            .await
            .unwrap();
        let mut app = make_app(&pool, "groceries").await;
        sqlx::query("DELETE FROM app WHERE id = ?1")
            .bind(&app.id)
            .execute(&pool)
            .await
            .unwrap();
        let err = provision_dogfood_project(&pool, &noite, &owner, &mut app)
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("vanished mid-provision"),
            "must name the lost row: {err:#}"
        );
        assert_eq!(
            *deleted.lock().await,
            vec!["h-1".to_string()],
            "the orphan must be removed by the in-memory id"
        );
        assert_eq!(app.noite_project_id.as_deref(), Some("h-1"));
        assert_eq!(app.platform, PlatformKind::Native);
    }

    /// A switch must not hide data the product still owns: local secrets
    /// cannot be copied (write-only) and native domain claims would become
    /// unmanageable. Both refuse before any hosted project is created.
    #[tokio::test]
    async fn provision_refuses_local_secrets_and_domain_claims() {
        let (_dir, pool) = setup().await;
        let noite = NoitePlatform::for_tests("http://127.0.0.1:1");

        let mut secret_app = make_app(&pool, "secretapp").await;
        sqlx::query(
            "INSERT INTO app_secret (app_id, name, value_enc, updated_at) VALUES (?1, 'API_KEY', x'00', 0)",
        )
        .bind(&secret_app.id)
        .execute(&pool)
        .await
        .unwrap();
        let owner = secret_app.owner_id.clone();
        let err = provision_dogfood_project(&pool, &noite, &owner, &mut secret_app)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("local secret"), "{err:#}");
        assert_eq!(secret_app.noite_project_id, None, "no project was created");

        let mut domain_app = make_app(&pool, "domainapp").await;
        sqlx::query(
            "INSERT INTO app_domain (hostname, app_id, cf_custom_hostname_id, status, created_at) \
             VALUES ('shop.example.com', ?1, 'cf-1', 'pending', 0)",
        )
        .bind(&domain_app.id)
        .execute(&pool)
        .await
        .unwrap();
        let owner = domain_app.owner_id.clone();
        let err = provision_dogfood_project(&pool, &noite, &owner, &mut domain_app)
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("custom-domain claim"),
            "{err:#}"
        );
        assert_eq!(domain_app.noite_project_id, None);
    }

    /// Provisioning reconciles the current row, not the caller's snapshot:
    /// if an owner changed visibility while the switch was in flight, the
    /// hosted policy follows the row. The stub has no PUT route, so using
    /// the stale Public snapshot would fail the provision.
    #[tokio::test]
    async fn provision_uses_the_current_visibility_snapshot() {
        let (_dir, pool) = setup().await;
        let deleted = std::sync::Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let api_base = stub_noite(deleted, "[]").await;
        let noite = NoitePlatform::for_tests(&api_base);
        let mut app = make_app(&pool, "stalevis").await;
        app.visibility = crate::apps::Visibility::Public;
        let owner = app.owner_id.clone();
        provision_dogfood_project(&pool, &noite, &owner, &mut app)
            .await
            .expect("the current row is unlisted, already reconciled");
        assert_eq!(app.platform, PlatformKind::Noite);
    }

    /// Deleting the hosted project discards sealed values that no read can
    /// return, so a switch back is refused while env/secrets exist.
    #[tokio::test]
    async fn switch_to_native_refuses_when_hosted_env_exists() {
        let (dir, pool) = setup().await;
        let deleted = std::sync::Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let api_base = stub_noite(
            deleted.clone(),
            "[{\"name\":\"API_KEY\",\"secret\":true,\"updatedAt\":\"2026-12-09T10:00:00Z\"}]",
        )
        .await;
        let noite = NoitePlatform::for_tests(&api_base);
        let app = make_app(&pool, "hasenv").await;
        sqlx::query("UPDATE app SET platform = 'noite', noite_project_id = 'h-1' WHERE id = ?1")
            .bind(&app.id)
            .execute(&pool)
            .await
            .unwrap();
        let mut app = crate::apps::get_by_slug(&pool, "hasenv")
            .await
            .unwrap()
            .unwrap();
        let err = switch_to_native(&pool, Some(&noite), dir.path(), &mut app)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("hosted env/secrets"), "{err:#}");
        assert!(deleted.lock().await.is_empty(), "nothing was deleted");
        assert_eq!(app.platform, PlatformKind::Noite);
        assert!(crate::apps::lifecycle::operation_for(&pool, &app.id)
            .await
            .unwrap()
            .is_none());
    }

    /// Compensation is best-effort: even when the hosted delete fails (500
    /// here), the row still flips back to native and the switch is refused,
    /// with the project id left to the operator's warning for manual
    /// deletion. A retry cannot help (deploys now refuse it), so failing
    /// here would strand the row on `noite`.
    #[tokio::test]
    async fn switch_recheck_flips_to_native_when_compensation_fails() {
        let (_dir, pool) = setup().await;
        let deleted = std::sync::Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let api_base = stub_noite(deleted.clone(), "[]").await;
        let noite = NoitePlatform::for_tests(&api_base);
        let app = make_app(&pool, "groceries").await;
        sqlx::query("UPDATE app SET platform = 'noite', noite_project_id = 'h-500' WHERE id = ?1")
            .bind(&app.id)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO deploy (id, app_id, sha, status, created_at) VALUES (?1, ?2, ?3, 'queued', ?4)",
        )
        .bind("deploy-1")
        .bind(&app.id)
        .bind("abc123")
        .bind(1i64)
        .execute(&pool)
        .await
        .unwrap();
        let mut app = crate::apps::get_by_slug(&pool, "groceries")
            .await
            .unwrap()
            .unwrap();
        let err = recheck_switch_admission(&pool, &noite, &mut app)
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("has deploys"),
            "must refuse the raced switch: {err:#}"
        );
        assert_eq!(app.platform, PlatformKind::Native);
        assert_eq!(app.noite_project_id, None);
        let row = crate::apps::get_by_slug(&pool, "groceries")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.platform, PlatformKind::Native);
        assert_eq!(row.noite_project_id, None);
        assert!(
            deleted.lock().await.is_empty(),
            "the failed delete must not be recorded as done"
        );
    }
}
