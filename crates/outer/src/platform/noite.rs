//! The hosted Noite backend (stack spec §4): `POST /api/v1/projects`,
//! label-filtered `GET /api/v1/projects`, `DELETE /api/v1/projects/{id}` and
//! `POST /api/v1/grants`, all against the loopback API with the long-lived
//! service grant. The bearer travels in the `Authorization` header only:
//! it is never logged, never appears in errors, and [`NoitePlatform`]
//! redacts it from `Debug`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::{
    ArchiveInfo, ChangedFile, CommitDetail, CommitResult, CommitSummary, DeploymentInfo,
    DiffResult, FileContent, HistoryPage, PendingCommit, Platform, PlatformError, ProjectGrant,
    ProjectRef, RollbackResult, SearchHit, SearchOptions, SearchResults, TreeEntry, TreeListing,
};
use super::{CreateProject, PreviewLaunch};

/// Grant TTL requested on every mint (seconds): the Noite ceiling
/// (`MAX_GRANT_TTL_SECS`). Entries stay cached until that expiry and hand
/// out the real remaining lifetime.
const GRANT_TTL_SECS: i64 = 900;
/// Stop serving a cached grant this long before its client-side expiry.
/// The server starts its expiry clock when it mints, before the response
/// reaches this client, so a bearer served up to the exact client expiry
/// can already be server-expired — periodic callers whose interval aligns
/// with the TTL (the 5-minute alerts sweep, every third tick) then eat a
/// spurious 401 and skip that app until the next tick. The margin costs
/// one extra mint per key per TTL at most.
const GRANT_CACHE_MARGIN_SECS: u64 = 30;
/// One user action, one label: the audit trail names what the grant was for.
const LABEL_MAX_BYTES: usize = 64;
/// Maximum entries kept in [`NoitePlatform::key_locks`] before idle locks
/// (`Arc::strong_count == 1`) are pruned.
const KEY_LOCK_LIMIT: usize = 512;

/// Who a Noite project read is for. Background loops (policy reconcile,
/// error-spike sweep) read through the service grant's `instance:projects`
/// — Noite gates every one of these reads on `require_project_read`, which
/// that scope satisfies — so they mint no per-app grant and write no extra
/// grant-audit row. One user action reads through its own labeled
/// `project:read` grant instead, so a bug on one path cannot reach another
/// app and the audit trail names the action. Each read addresses its own
/// project id in the URL either way.
#[derive(Debug, Clone, Copy)]
pub enum Reader<'a> {
    /// A background loop: the long-lived instance bearer.
    Service,
    /// One user action: mint (or reuse the cached) `project:read` grant
    /// with this audit label.
    Action(&'a str),
}

/// What scopes a minted grant may carry is Noite's call (`/api/v1` refuses the
/// rest); the client only forwards the caller's list.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct GrantKey {
    project_id: String,
    scopes: Vec<String>,
    label: String,
}

struct CachedGrant {
    bearer: String,
    minted_at: Instant,
    expires_at: Instant,
}

#[derive(Default)]
struct GrantCache {
    entries: HashMap<GrantKey, CachedGrant>,
}

impl GrantCache {
    /// A live entry's bearer with its remaining lifetime, or `None` when
    /// the key is unknown or the entry is expired or inside
    /// [`GRANT_CACHE_MARGIN_SECS`] of its client-side expiry (the server
    /// may already consider it dead by then).
    fn get(&self, key: &GrantKey) -> Option<(&str, Duration)> {
        let entry = self.entries.get(key)?;
        let now = Instant::now();
        // Never serve past the requested TTL, even if a future server-set
        // expiry runs longer.
        let remaining = entry
            .expires_at
            .min(entry.minted_at + Duration::from_secs(GRANT_TTL_SECS as u64))
            .saturating_duration_since(now);
        if remaining <= Duration::from_secs(GRANT_CACHE_MARGIN_SECS) {
            return None;
        }
        Some((entry.bearer.as_str(), remaining))
    }

    fn put(&mut self, key: GrantKey, bearer: String) {
        let minted_at = Instant::now();
        // Drop dead entries with the write: the map keys on a bounded set of
        // (project, scopes, label) triples and must not grow past it.
        self.entries.retain(|_, entry| entry.expires_at > minted_at);
        self.entries.insert(
            key,
            CachedGrant {
                bearer,
                minted_at,
                expires_at: minted_at + Duration::from_secs(GRANT_TTL_SECS as u64),
            },
        );
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NoiteProject {
    id: String,
    slug: String,
    #[serde(default)]
    labels: HashMap<String, String>,
    #[serde(default)]
    serving_sha: Option<String>,
}

/// One label-filtered project beside its full labels. Operator destination
/// adoption checks the operation/owner/app labels instead of trusting a
/// same-owner match.
#[derive(Debug, Clone)]
pub struct LabelledProject {
    pub project: ProjectRef,
    pub labels: HashMap<String, String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProjectPage {
    #[serde(default)]
    projects: Vec<NoiteProject>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct CreateProjectBody {
    slug: String,
    name: String,
    labels: HashMap<String, String>,
    idempotency_key: String,
}

/// `POST /api/v1/projects` with an explicit initial state: the operator move
/// creates the destination `held` in the same transaction as the row, so no
/// window exists where it could be `active` (and importable never).
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct CreateHeldBody {
    slug: String,
    name: String,
    labels: std::collections::BTreeMap<String, String>,
    state: &'static str,
    idempotency_key: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct PatchLabelsBody {
    #[serde(default)]
    set: HashMap<String, String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct MintGrantBody {
    project_id: String,
    scopes: Vec<String>,
    ttl_secs: i64,
    label: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MintedGrant {
    bearer: String,
}

/// One instance-mail send: the whole `POST /api/v1/email/send` body minus
/// `html` (Outer sends text only). Extra headers ride as an object; Noite
/// allowlists the names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceEmail {
    pub from_name: String,
    pub from_address: String,
    pub to: String,
    pub subject: String,
    pub text: String,
    pub headers: Vec<(String, String)>,
}

/// The accepted send: Noite's relay message id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceEmailSent {
    pub message_id: String,
}

/// How one instance-mail send failed. The service bearer never appears in
/// any variant; `Upstream`/`Transport` carry Noite's `{code, message}` text
/// or the trimmed transport line, already bearer-free.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstanceEmailError {
    /// Noite refused the shape (unknown header, off-allowlist sender, line
    /// break): the caller's bug, never retried.
    InvalidArgument(String),
    /// Noite has no SMTP relay configured.
    NotConfigured,
    /// A permanent 5xx on RCPT: drop the address, never retry it.
    RecipientRejected,
    /// The per-instance budget is spent; `retry_after_secs` carries Noite's
    /// `Retry-After` ask when it sent one.
    RateLimited { retry_after_secs: Option<u64> },
    /// Noite refused or failed the send any other way.
    Upstream(String),
    /// The request never reached Noite.
    Transport(String),
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct InstanceEmailBody {
    from: InstanceEmailFrom,
    to: String,
    subject: String,
    text: String,
    #[serde(skip_serializing_if = "std::collections::HashMap::is_empty")]
    headers: std::collections::HashMap<String, String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct InstanceEmailFrom {
    name: String,
    address: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct InstanceEmailSentBody {
    #[serde(default)]
    message_id: String,
}
/// The `tree` response: the resolved sha, the entries, and whether the cap
/// cut the listing (`host/source.rs` caps at 5,000 like the local reader).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NoiteTree {
    sha: String,
    files: Vec<NoiteTreeEntry>,
    truncated: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NoiteTreeEntry {
    path: String,
    size: u64,
    /// Line count from `?lines=true`: `None` on servers that omit the
    /// field, for binary blobs and above the text cap.
    #[serde(default)]
    lines: Option<u64>,
}

/// The `files/{path}` response: the resolved sha, the blob id (the
/// `expectBlob` pin), the size, and the text (empty when `truncated` or
/// `binary`).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NoiteBlob {
    sha: String,
    blob: String,
    size: u64,
    truncated: bool,
    binary: bool,
    text: String,
}

/// One `search` hit: `context` marks a surrounding line, not the match
/// itself.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NoiteMatch {
    path: String,
    line: u64,
    text: String,
    context: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NoiteSearch {
    #[serde(rename = "ref")]
    git_ref: String,
    sha: String,
    matches: Vec<NoiteMatch>,
    truncated: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NoiteCommitSummary {
    sha: String,
    parents: Vec<String>,
    author_name: String,
    author_email: String,
    authored_at: i64,
    subject: String,
    /// Normalized `%b` body (empty for subject-only messages); defaults so
    /// older pins without the field still decode.
    #[serde(default)]
    body: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NoiteLog {
    commits: Vec<NoiteCommitSummary>,
    next_skip: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NoiteFileStat {
    path: String,
    status: String,
    additions: Option<i64>,
    deletions: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NoiteCommitDetail {
    commit: NoiteCommitSummary,
    body: String,
    files: Vec<NoiteFileStat>,
    patch: String,
    truncated: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NoiteCompare {
    base_sha: String,
    head_sha: String,
    files: Vec<NoiteFileStat>,
    patch: String,
    truncated: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NoiteArchive {
    sha: String,
    size_bytes: u64,
    url: String,
    expires_at: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct NoiteArchiveBody {
    #[serde(rename = "ref")]
    git_ref: Option<String>,
}

/// One full-file write: exactly one of `content` (UTF-8) or
/// `contentBase64` (raw bytes), mirroring Noite's `CommitPut`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct NoitePut {
    path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    content_base64: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expect_blob: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct NoiteRename {
    from: String,
    to: String,
}

/// One exact-match edit, applied server-side against the base commit
/// (mirrors Noite's `CommitEdit`).
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct NoiteEdit {
    path: String,
    old: String,
    new: String,
    replace_all: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    expect_blob: Option<String>,
}

/// One line-range replacement, applied server-side (mirrors Noite's
/// `CommitLineEdit`).
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct NoiteLineEdit {
    path: String,
    start_line: u64,
    end_line: u64,
    new: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    expect_blob: Option<String>,
}

/// One after-line insertion, applied server-side (mirrors Noite's
/// `CommitInsert`).
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct NoiteInsert {
    path: String,
    after_line: u64,
    text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    expect_blob: Option<String>,
}

/// The op half of a commits body, split out so the tuple never grows.
#[derive(Debug, Default)]
struct CommitBodyOps {
    puts: Vec<NoitePut>,
    edits: Vec<NoiteEdit>,
    line_edits: Vec<NoiteLineEdit>,
    inserts: Vec<NoiteInsert>,
    patch: Option<String>,
    deletes: Vec<String>,
    renames: Vec<NoiteRename>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct NoiteAuthor {
    name: String,
    email: String,
}

/// `POST /api/v1/projects/{id}/commits`: direct writes land on main, draft
/// writes land on `refs/drafts/<draft>`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct NoiteCommitsBody {
    message: String,
    author: NoiteAuthor,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    puts: Vec<NoitePut>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    edits: Vec<NoiteEdit>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    line_edits: Vec<NoiteLineEdit>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    inserts: Vec<NoiteInsert>,
    #[serde(skip_serializing_if = "Option::is_none")]
    patch: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    deletes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    renames: Vec<NoiteRename>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    copy_tree_from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    draft: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    idempotency_key: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NoiteCommitCreated {
    sha: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct NoitePromoteBody {
    draft: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    idempotency_key: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NoitePromoted {
    sha: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct NoiteTriggerBody {
    sha: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    idempotency_key: Option<String>,
}

/// One deployment served through the attempt shape: only the fields the
/// adapter maps are decoded, the rest is ignored. `error` is absent on
/// the wire while in flight and on success.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NoiteAttempt {
    pub(crate) id: String,
    pub(crate) sha: String,
    pub(crate) status: String,
    /// `production` or `refs/heads/<branch>`; absent on shapes that do not
    /// carry it (a preview create's queued deployment).
    #[serde(default)]
    pub(crate) source_ref: Option<String>,
    #[serde(default)]
    pub(crate) error: Option<String>,
    /// Attempt timing (beta.28 `TargetAttempt` contract): `createdAt` rides
    /// on every attempt, `startedAt` once it starts, `finishedAt` and
    /// `durationMs` at terminal. Queued attempts omit the three optionals;
    /// older pins (beta.27 and earlier) omit everything. The wire stamps
    /// are ISO-8601 strings, parsed to unix millis here so every reader
    /// works in one unit; absence reads as unknown, never a zero date,
    /// while a present-but-unparseable stamp is a protocol violation.
    #[serde(default, rename = "createdAt", deserialize_with = "iso_millis")]
    pub(crate) created_at: Option<i64>,
    #[serde(default, rename = "startedAt", deserialize_with = "iso_millis")]
    pub(crate) started_at: Option<i64>,
    #[serde(default, rename = "finishedAt", deserialize_with = "iso_millis")]
    pub(crate) finished_at: Option<i64>,
    #[serde(default, rename = "durationMs")]
    pub(crate) duration_ms: Option<i64>,
}

/// One ISO-8601 wire stamp as unix millis (`None` stays `None`, so absent
/// stays absent and `null` never becomes zero).
fn iso_millis<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize as _;
    Option::<String>::deserialize(deserializer)?
        .map(|raw| {
            chrono::DateTime::parse_from_rfc3339(&raw)
                .map(|moment| moment.timestamp_millis())
                .map_err(serde::de::Error::custom)
        })
        .transpose()
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NoiteDeploymentPage {
    #[serde(default)]
    deployments: Vec<NoiteAttempt>,
    #[serde(default)]
    next_cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NoiteTarget {
    id: String,
    kind: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NoiteDeploymentLog {
    log: String,
}

/// What `POST …/rollback` answers: the v2 `TargetAttempt` shape, whose row
/// id is the deployment to poll (`id`, not `deployId`).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NoiteRollback {
    sha: String,
    #[serde(default, rename = "id")]
    deploy_id: Option<String>,
}

/// The preview target the create queued a deploy for: only the target id
/// and the flat URL are decoded.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NoitePreview {
    target: NoitePreviewTarget,
    deployment: NoiteAttempt,
    url: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NoitePreviewTarget {
    id: String,
}

/// One non-serving build (stack spec §4.6 build-only contract): status is
/// `queued | running | success | failed | stale`, and the log is paged.
/// `script` rides the receipt only when the create requested one: absent
/// on older pins that ignore the unknown field, never an error.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NoiteBuild {
    pub id: String,
    pub sha: String,
    pub status: String,
    #[serde(default)]
    pub error: Option<String>,
    /// True when the server capped the build log overall.
    #[serde(default)]
    pub log_truncated: bool,
    #[serde(default)]
    pub script: Option<NoiteBuildScript>,
}

/// The `script` half of a build receipt: the requested package.json
/// script's name and its `pending | passed | failed | missing` outcome.
/// `missing` means the tree has no such script; the build can still be
/// `success` (the script never ran).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NoiteBuildScript {
    pub name: String,
    pub status: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NoiteBuildLog {
    #[serde(default)]
    log: String,
    #[serde(default)]
    truncated: bool,
    #[serde(default)]
    next_offset: u64,
    #[serde(default)]
    eof: bool,
}

/// Rejoin Noite's split commit summary into the shared full message: the
/// subject alone when the body is empty, else subject, blank line, body.
fn commit_message(subject: &str, body: &str) -> String {
    if body.is_empty() {
        subject.to_string()
    } else {
        format!("{subject}\n\n{body}")
    }
}

/// A `git diff --name-status` letter for a Noite lowercase status word.
/// Unknown words are not an error: they surface as `modified`.
fn status_letter(status: &str) -> char {
    match status {
        "added" => 'A',
        "deleted" => 'D',
        "renamed" => 'R',
        "modified" => 'M',
        _ => 'M',
    }
}

fn changed_file(stat: NoiteFileStat) -> ChangedFile {
    let binary = stat.additions.is_none() || stat.deletions.is_none();
    ChangedFile {
        path: stat.path,
        status: status_letter(&stat.status),
        added: stat.additions.unwrap_or(0).max(0) as u64,
        removed: stat.deletions.unwrap_or(0).max(0) as u64,
        binary,
    }
}
/// Fold Noite's per-match `context` flags into the shared shape's
/// `before`/`after` lines. `radius` is the `context=` radius sent with the
/// search: every emitted line on the same path within `radius` lines of a
/// match belongs to that side of it (`before` when above the match,
/// `after` when below) — match lines included, excluding only the hit
/// line itself — and a line within range of two matches lands on both,
/// the same overlap the native reader's `attach_context` produces.
/// Context with no match in range is dropped. Emission is per-file in
/// line order, so pushing in order keeps every window ascending.
fn fold_context(matches: Vec<NoiteMatch>, radius: u64) -> Vec<SearchHit> {
    let mut hits: Vec<SearchHit> = Vec::new();
    for m in &matches {
        if !m.context {
            hits.push(SearchHit {
                path: m.path.clone(),
                line: m.line,
                text: m.text.clone(),
                before: Vec::new(),
                after: Vec::new(),
            });
        }
    }
    for m in &matches {
        for hit in hits.iter_mut() {
            if hit.path != m.path || m.line == hit.line {
                continue;
            }
            if m.line < hit.line && hit.line - m.line <= radius {
                hit.before.push(m.text.clone());
            } else if m.line > hit.line && m.line - hit.line <= radius {
                hit.after.push(m.text.clone());
            }
        }
    }
    hits
}

/// Sustained send rate per gated bucket: under the 60/min gates Noite
/// enforces on grant mint, commit mutation and build admission
/// (`GRANT_MINT_LIMITER`, `COMMIT_MUTATION_LIMITER`, `BUILD_ADMISSION_LIMITER`:
/// 60 requests per 60 s window). Since beta.29 every limiter keys by
/// principal *and* project — so Outer mirrors that: one bucket per
/// (class, project) for grants, commits and builds. Reads and other
/// ungated routes never queue behind a spent budget, and one project's
/// spent bucket never slows another project.
const SEND_REFILL_PER_SEC: f64 = 0.9;
/// Burst a quiet bucket may spend at once; sustained traffic then paces at
/// [`SEND_REFILL_PER_SEC`].
const SEND_BURST: u32 = 20;
/// Cap on per-project buckets: one stray project id per request cannot
/// grow the map without bound. Breaching it evicts the stalest idle
/// bucket; a live 429 pause is never evicted for an idle one.
const SEND_MAX_PROJECT_BUCKETS: usize = 512;
/// Idle buckets older than this are pruned when a new project bucket
/// arrives: a project quiet this long re-enters with a full burst, which
/// the server's own window would have replenished anyway.
const SEND_BUCKET_IDLE_TTL: Duration = Duration::from_secs(600);
/// Longest a server `Retry-After` can park a bucket: one rogue header
/// cannot park every sweep past two intervals.
const SEND_MAX_PAUSE: Duration = Duration::from_secs(60);
/// Pause when a 429 carried no `Retry-After` ask.
const SEND_DEFAULT_PAUSE: Duration = Duration::from_secs(2);

/// The server gates worth mirroring client-side. Anything else passes
/// straight through: Noite limits only these three classes, so throttling
/// reads would trade real latency for no server budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum GateClass {
    /// `POST /api/v1/grants`
    /// (`grant-mint:{principal}:{project}`, 60/min per project). The
    /// project rides in the POST body, so the mint call passes its key
    /// explicitly; the path alone classifies nothing.
    Grants,
    /// `POST /api/v1/projects/{id}/commits` and `.../archives`
    /// (`commit-mutation:{principal}:{project}`, 60/min per project).
    Commits,
    /// `POST /api/v1/projects/{id}/builds`
    /// (`build-admission:{principal}:{project}`, 60/min per project).
    Builds,
}

/// What one request draws from: its [`GateClass`] plus the project id it
/// addresses. The route names the project for commits and builds; the
/// mint call passes its own key explicitly (the project is body-only on
/// `POST /api/v1/grants`), never by parsing JSON in the gate.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct GateKey {
    class: GateClass,
    project: String,
}

impl GateKey {
    fn grants(project: &str) -> Self {
        Self {
            class: GateClass::Grants,
            project: project.to_string(),
        }
    }

    fn commits(project: &str) -> Self {
        Self {
            class: GateClass::Commits,
            project: project.to_string(),
        }
    }

    fn builds(project: &str) -> Self {
        Self {
            class: GateClass::Builds,
            project: project.to_string(),
        }
    }
}

impl GateClass {
    /// The class of one request, by method and path shape. Only `POST` is
    /// ever gated — the gated shapes have no read-method twin today, and a
    /// future `GET` twin must not inherit a mutating budget — and paths
    /// are absolute (`/api/v1/...`); anything else is ungated.
    #[cfg(test)]
    pub(crate) fn classify(method: &reqwest::Method, path: &str) -> Option<Self> {
        Self::route(method, path).map(|key| key.class)
    }

    /// The bucket one request draws from: its class plus the project id
    /// the route names. The id is the raw path segment (project ids are
    /// URL-safe; decoding would alias the same project under two
    /// spellings). `POST /api/v1/grants` classifies nothing: its project
    /// rides in the body, so the mint call passes its key explicitly.
    fn route(method: &reqwest::Method, path: &str) -> Option<GateKey> {
        if *method != reqwest::Method::POST {
            return None;
        }
        let rest = path.strip_prefix("/api/v1/")?;
        let after_projects = rest.strip_prefix("projects/")?;
        let slash = after_projects.find('/')?;
        let project = &after_projects[..slash];
        match &after_projects[slash + 1..] {
            "commits" | "archives" => Some(GateKey::commits(project)),
            "builds" => Some(GateKey::builds(project)),
            _ => None,
        }
    }
}

/// Client-side limiter for one [`NoitePlatform`]: one token bucket per
/// [`GateKey`] plus a global pause every send honors after an
/// unclassifiable 429. `Clone` shares it (every settings adapter and sweep
/// holds a clone), so concurrent sweeps draw from the same buckets and one
/// 429 stills only its (class, project).
#[derive(Debug)]
pub(crate) struct NoiteSendGate {
    state: std::sync::Mutex<GateState>,
    burst: u32,
    refill_per_sec: f64,
    max_project_buckets: usize,
}

#[derive(Debug)]
struct GateState {
    buckets: HashMap<GateKey, ClassState>,
    /// Park-everything pause from a 429 on a route no class mirrors.
    /// Checked on every send, gated or not.
    global_pause: Option<Instant>,
}

#[derive(Debug)]
struct ClassState {
    tokens: f64,
    last: Instant,
    paused_until: Option<Instant>,
}

impl NoiteSendGate {
    fn production() -> Self {
        Self::with_budget(SEND_BURST, SEND_REFILL_PER_SEC)
    }

    fn with_budget(burst: u32, refill_per_sec: f64) -> Self {
        Self::with_limits(burst, refill_per_sec, SEND_MAX_PROJECT_BUCKETS)
    }

    fn with_limits(burst: u32, refill_per_sec: f64, max_project_buckets: usize) -> Self {
        // Every bucket arrives per project (beta.29 keys grant-mint by
        // principal and project too), so the map starts empty: the first
        // send for a (class, project) opens its bucket full.
        Self {
            state: std::sync::Mutex::new(GateState {
                buckets: HashMap::new(),
                global_pause: None,
            }),
            burst,
            refill_per_sec,
            max_project_buckets,
        }
    }

    /// Wait until one request of `key` may go: ungated (`None`) traffic
    /// waits only on a global park, never on a bucket budget or pause. A
    /// poisoned lock fails open (the bound is a politeness backstop, not
    /// an auth decision).
    async fn acquire(&self, key: Option<GateKey>) {
        loop {
            let wait = {
                let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                let now = Instant::now();
                let global = match state.global_pause {
                    Some(until) if now < until => until.saturating_duration_since(now),
                    _ => {
                        state.global_pause = None;
                        Duration::ZERO
                    }
                };
                let gated = match &key {
                    None => Duration::ZERO,
                    Some(key) => {
                        let entry =
                            Self::bucket(&mut state.buckets, key, self.max_project_buckets, now);
                        match entry.paused_until {
                            Some(until) if now < until => until.saturating_duration_since(now),
                            _ => {
                                entry.paused_until = None;
                                Self::take(entry, now, self.burst, self.refill_per_sec)
                                    .unwrap_or(Duration::ZERO)
                            }
                        }
                    }
                };
                global.max(gated)
            };
            if wait.is_zero() {
                return;
            }
            tokio::time::sleep(wait).await;
        }
    }

    /// The bucket for `key`, creating it on first use. A fresh bucket
    /// starts full: the server's window would have replenished it while
    /// we were away. Creation prunes idle buckets past
    /// [`SEND_BUCKET_IDLE_TTL`] and then, still over
    /// [`SEND_MAX_PROJECT_BUCKETS`], evicts the stalest idle (never a
    /// live pause: a parked project keeps its pause).
    fn bucket<'a>(
        buckets: &'a mut HashMap<GateKey, ClassState>,
        key: &GateKey,
        max_project_buckets: usize,
        now: Instant,
    ) -> &'a mut ClassState {
        if !buckets.contains_key(key) {
            Self::make_room(buckets, max_project_buckets, now);
            buckets.insert(
                key.clone(),
                ClassState {
                    tokens: f64::INFINITY,
                    last: now,
                    paused_until: None,
                },
            );
        }
        buckets.get_mut(key).expect("just inserted")
    }

    /// Drop idle buckets (no live pause, quiet past the TTL); if still
    /// over budget, evict the stalest idle one, preferring to keep every
    /// live pause. Only called when a new bucket arrives, so hot buckets
    /// are never touched.
    fn make_room(
        buckets: &mut HashMap<GateKey, ClassState>,
        max_project_buckets: usize,
        now: Instant,
    ) {
        let live = |entry: &ClassState| entry.paused_until.is_some_and(|until| now < until);
        buckets.retain(|_, entry| live(entry) || now - entry.last < SEND_BUCKET_IDLE_TTL);
        while buckets.len() >= max_project_buckets {
            let victim = buckets
                .iter()
                .filter(|(_, entry)| !live(entry))
                .min_by_key(|(_, entry)| entry.last)
                .map(|(key, _)| key.clone())
                .or_else(|| {
                    buckets
                        .iter()
                        .min_by_key(|(_, entry)| entry.last)
                        .map(|(key, _)| key.clone())
                });
            let Some(victim) = victim else { break };
            buckets.remove(&victim);
        }
    }

    /// Take a token when one is banked; else how long until the next
    /// refill mints one.
    fn take(
        state: &mut ClassState,
        now: Instant,
        burst: u32,
        refill_per_sec: f64,
    ) -> Option<Duration> {
        let elapsed = now.saturating_duration_since(state.last).as_secs_f64();
        state.tokens = (state.tokens + elapsed * refill_per_sec).min(burst as f64);
        state.last = now;
        if state.tokens >= 1.0 {
            state.tokens -= 1.0;
            None
        } else {
            Some(Duration::from_secs_f64(
                (1.0 - state.tokens) / refill_per_sec,
            ))
        }
    }

    /// Park `key` after a 429 (`None` parks every bucket: the 429 came
    /// from a route no class mirrors, so every budget might be over).
    /// `secs` is the server's `Retry-After` ask, clamped to
    /// [`SEND_MAX_PAUSE`]. The furthest pause wins, so concurrent 429s
    /// extend rather than shorten it. A per-project 429 parks only its
    /// (class, project): other projects keep flowing.
    fn note_rate_limited(&self, key: Option<GateKey>, secs: u64) {
        let until = Instant::now() + Duration::from_secs(secs.clamp(1, SEND_MAX_PAUSE.as_secs()));
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let longer = |prev: Option<Instant>| prev.map_or(until, |p| p.max(until));
        match &key {
            Some(key) => {
                if let Some(entry) = state.buckets.get_mut(key) {
                    entry.paused_until = Some(longer(entry.paused_until));
                }
            }
            None => {
                state.global_pause = Some(longer(state.global_pause));
            }
        }
    }
}

/// The only way to send to Noite's API: `send` draws from the request's
/// own [`GateKey`] bucket in the shared [`NoiteSendGate`]. Call sites
/// read like reqwest
/// (`client.get(..).bearer_auth(..).json(..).send()`); only the `send` at
/// the end is gated.
#[derive(Debug, Clone)]
pub(crate) struct GatedClient {
    inner: reqwest::Client,
    gate: Arc<NoiteSendGate>,
}

impl GatedClient {
    fn new(inner: reqwest::Client, gate: Arc<NoiteSendGate>) -> Self {
        Self { inner, gate }
    }

    pub(crate) fn get<U: reqwest::IntoUrl>(&self, url: U) -> GatedRequestBuilder {
        self.request(reqwest::Method::GET, url)
    }

    pub(crate) fn post<U: reqwest::IntoUrl>(&self, url: U) -> GatedRequestBuilder {
        self.request(reqwest::Method::POST, url)
    }

    pub(crate) fn put<U: reqwest::IntoUrl>(&self, url: U) -> GatedRequestBuilder {
        self.request(reqwest::Method::PUT, url)
    }

    pub(crate) fn patch<U: reqwest::IntoUrl>(&self, url: U) -> GatedRequestBuilder {
        self.request(reqwest::Method::PATCH, url)
    }

    pub(crate) fn delete<U: reqwest::IntoUrl>(&self, url: U) -> GatedRequestBuilder {
        self.request(reqwest::Method::DELETE, url)
    }

    fn request<U: reqwest::IntoUrl>(&self, method: reqwest::Method, url: U) -> GatedRequestBuilder {
        GatedRequestBuilder {
            inner: self.inner.request(method, url),
            gate: self.gate.clone(),
            client: self.inner.clone(),
            key: None,
        }
    }
}

/// A reqwest builder that draws from its route's bucket on `send`. The key
/// comes from the request's own path ([`GateClass::route`]), or from an
/// explicit [`Self::gate_key`] override when the path cannot name the
/// project (`POST /api/v1/grants` carries it in the body). Only the
/// combinators the platform uses are forwarded; anything else goes
/// through [`NoitePlatform::http`] on the raw client (tests and the
/// unauthenticated presigned downloads, which are not Noite API traffic).
pub(crate) struct GatedRequestBuilder {
    inner: reqwest::RequestBuilder,
    gate: Arc<NoiteSendGate>,
    client: reqwest::Client,
    key: Option<GateKey>,
}

impl GatedRequestBuilder {
    pub(crate) fn bearer_auth<T>(self, token: T) -> Self
    where
        T: std::fmt::Display,
    {
        Self {
            inner: self.inner.bearer_auth(token),
            gate: self.gate,
            client: self.client,
            key: self.key,
        }
    }

    pub(crate) fn json<T>(self, json: &T) -> Self
    where
        T: serde::Serialize + ?Sized,
    {
        Self {
            inner: self.inner.json(json),
            gate: self.gate,
            client: self.client,
            key: self.key,
        }
    }

    /// Draw from `key` instead of the route's bucket: for the mint call,
    /// whose project rides in the POST body where
    /// [`GateClass::route`] cannot see it.
    pub(crate) fn gate_key(self, key: GateKey) -> Self {
        Self {
            inner: self.inner,
            gate: self.gate,
            client: self.client,
            key: Some(key),
        }
    }

    pub(crate) fn header<K, V>(self, key: K, value: V) -> Self
    where
        reqwest::header::HeaderName: TryFrom<K>,
        <reqwest::header::HeaderName as TryFrom<K>>::Error: Into<http::Error>,
        reqwest::header::HeaderValue: TryFrom<V>,
        <reqwest::header::HeaderValue as TryFrom<V>>::Error: Into<http::Error>,
    {
        Self {
            inner: self.inner.header(key, value),
            gate: self.gate,
            client: self.client,
            key: self.key,
        }
    }

    pub(crate) fn timeout(self, timeout: Duration) -> Self {
        Self {
            inner: self.inner.timeout(timeout),
            gate: self.gate,
            client: self.client,
            key: self.key,
        }
    }

    pub(crate) fn body<T>(self, body: T) -> Self
    where
        T: Into<reqwest::Body>,
    {
        Self {
            inner: self.inner.body(body),
            gate: self.gate,
            client: self.client,
            key: self.key,
        }
    }

    /// Draw from the override when set, else resolve the bucket by the
    /// request's own method and route (ungated routes never wait), then
    /// send. The error is reqwest's own, like the call sites had; the key
    /// rides along for [`NoitePlatform::check`], so a 429 on a mint parks
    /// only that project's grants bucket.
    pub(crate) async fn send(self) -> Result<GatedResponse, reqwest::Error> {
        let req = self.inner.build()?;
        let key = self
            .key
            .or_else(|| GateClass::route(req.method(), req.url().path()));
        self.gate.acquire(key.clone()).await;
        let response = self.client.execute(req).await?;
        Ok(GatedResponse { response, key })
    }
}

/// A sent response with the [`GateKey`] its request drew from, so
/// [`NoitePlatform::check`] parks exactly the bucket a 429 came from.
/// Derefs to the response for status/headers reads; bodies decode after
/// [`NoitePlatform::check`] unwraps it back to a plain response.
pub(crate) struct GatedResponse {
    response: reqwest::Response,
    key: Option<GateKey>,
}

impl std::ops::Deref for GatedResponse {
    type Target = reqwest::Response;
    fn deref(&self) -> &Self::Target {
        &self.response
    }
}
/// The hosted Noite client: loopback `/api/v1` with the service grant.
/// Build once from [`crate::config::NoiteConfig`]; share by reference.
/// Clone shares the grant cache, the per-key mint locks and the send gate
/// (one mint budget and one send budget per (class, project) per client).
#[derive(Clone)]
pub struct NoitePlatform {
    pub(crate) client: GatedClient,
    pub(crate) api_base: String,
    pub(crate) service_bearer: String,
    /// Expected origin for presigned snapshot downloads (Noite's
    /// `S3_PUBLIC_ENDPOINT`), or `None`: unset refuses downloads.
    object_endpoint: Option<reqwest::Url>,
    /// Fallback CNAME target for custom domains
    /// (`OUTER_NOITE_CNAME_TARGET`): used when a domain row carries no
    /// server `cnameTarget` (older pin, or no `NOITE_CF_FALLBACK_HOST`
    /// upstream; see `platform::settings`). Empty when unset.
    pub(crate) cname_target: String,
    grants: Arc<tokio::sync::Mutex<GrantCache>>,
    /// One mutex per key with a mint on the wire: concurrent actions on
    /// that key serialize on it instead of minting twice, while other keys
    /// (and cache hits, which never take a key lock) never wait on it. The
    /// guard drops on abort, so a cancelled mint never wedges the key.
    /// Bounded to [`KEY_LOCK_LIMIT`] live entries; project deletion drops
    /// every key for the deleted project.
    key_locks: Arc<tokio::sync::Mutex<HashMap<GrantKey, Arc<tokio::sync::Mutex<()>>>>>,
}

/// Return the mint lock for `key`, inserting it if absent. Once the map
/// passes [`KEY_LOCK_LIMIT`], drop entries whose lock has no other holder
/// (uncontended `Arc::strong_count == 1`); the returned clone keeps the
/// caller's entry alive through the prune.
fn key_lock_for(
    locks: &mut HashMap<GrantKey, Arc<tokio::sync::Mutex<()>>>,
    key: &GrantKey,
) -> Arc<tokio::sync::Mutex<()>> {
    let lock = locks
        .entry(key.clone())
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone();
    if locks.len() > KEY_LOCK_LIMIT {
        locks.retain(|_, candidate| Arc::strong_count(candidate) > 1);
    }
    lock
}

impl NoitePlatform {
    /// Read the service bearer from `cfg.grant_file` and build the client.
    /// Refuses an empty file, and refuses a file holding JSON (the raw
    /// `grant create` output): it must contain only the bearer, extracted
    /// the same way the `noite-contract` CI job extracts it. A missing
    /// bearer must fail the boot, never silently run unscoped. The path
    /// may appear in errors; the bearer never does.
    pub fn new(cfg: &crate::config::NoiteConfig) -> anyhow::Result<Self> {
        let bearer = std::fs::read_to_string(&cfg.grant_file)
            .map_err(|err| anyhow::anyhow!("reading {}: {err:#}", cfg.grant_file.display()))?
            .trim()
            .to_string();
        anyhow::ensure!(
            !bearer.is_empty(),
            "empty bearer in {}",
            cfg.grant_file.display()
        );
        anyhow::ensure!(
            !bearer.starts_with('{'),
            "grant file {} holds JSON, not the bearer: write only the `bearer` field from `grant create` (see deploy/NOITE.md)",
            cfg.grant_file.display()
        );
        // Fail closed on redirects: the service grant is a loopback-only
        // credential, and a 3xx from the API must never forward it to a
        // different origin. Every caller checks the final status itself.
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|err| anyhow::anyhow!("building the noite client: {err:#}"))?;
        let gate = Arc::new(NoiteSendGate::production());
        let object_endpoint = match &cfg.object_endpoint {
            Some(raw) => Some(
                reqwest::Url::parse(raw)
                    .map_err(|err| anyhow::anyhow!("parsing OUTER_NOITE_OBJECT_ENDPOINT: {err}"))?,
            ),
            None => None,
        };
        Ok(Self {
            client: GatedClient::new(client, gate),
            api_base: cfg.api_base.trim_end_matches('/').to_string(),
            service_bearer: bearer,
            object_endpoint,
            cname_target: cfg.cname_target.clone().unwrap_or_default(),
            grants: Arc::new(tokio::sync::Mutex::new(GrantCache::default())),
            key_locks: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        })
    }

    /// Test client against a stub server: no grant file involved.
    #[cfg(test)]
    pub fn for_tests(api_base: &str) -> Self {
        Self {
            // Same no-redirect posture as production.
            client: GatedClient::new(
                reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .build()
                    .expect("test noite client"),
                Arc::new(NoiteSendGate::production()),
            ),
            api_base: api_base.trim_end_matches('/').to_string(),
            service_bearer: "outer-test-bearer".to_string(),
            object_endpoint: None,
            cname_target: "domains.noite.test".to_string(),
            grants: Arc::new(tokio::sync::Mutex::new(GrantCache::default())),
            key_locks: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        }
    }

    /// The loopback base URL: the data adapter (sibling module) builds its
    /// own `/api/v1` requests against the same client and base.
    pub(crate) fn api_base(&self) -> &str {
        &self.api_base
    }

    /// The shared gated client (30 s timeout, redirects disabled: the
    /// loopback service grant must never follow a 3xx off-host). Every
    /// send draws from the shared bucket; tests use this too, so stub
    /// traffic shapes like production.
    pub(crate) fn http(&self) -> &GatedClient {
        &self.client
    }

    /// `check_ok` plus the per-bucket 429 brake: the response carries the
    /// key its request drew from, and only that bucket pauses (the
    /// server's `Retry-After` ask, else a short default). A 429 from a
    /// route no class mirrors parks everything rather than guessing.
    /// Presigned-download responses keep the free `check_ok`: R2 429s
    /// must not park Noite traffic.
    pub(crate) async fn check(
        &self,
        res: GatedResponse,
    ) -> Result<reqwest::Response, PlatformError> {
        let key = res.key;
        let out = check_ok(res.response).await;
        if let Err(PlatformError::Api {
            status: 429,
            retry_after_secs,
            ..
        }) = &out
        {
            self.client.gate.note_rate_limited(
                key,
                retry_after_secs.unwrap_or(SEND_DEFAULT_PAUSE.as_secs()),
            );
        }
        out
    }

    /// A presigned download URL validated against the configured object
    /// endpoint. Unset config, a non-http(s) scheme, embedded credentials or
    /// a foreign origin are refused before any fetch.
    pub(crate) fn presigned_url(&self, raw: &str) -> Result<reqwest::Url, PlatformError> {
        let url = reqwest::Url::parse(raw).map_err(|err| {
            PlatformError::Internal(anyhow::anyhow!("snapshot download URL is not a URL: {err}"))
        })?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(PlatformError::Internal(anyhow::anyhow!(
                "snapshot download URL must be http(s), got {:?}",
                url.scheme()
            )));
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(PlatformError::Internal(anyhow::anyhow!(
                "snapshot download URL must not carry credentials"
            )));
        }
        let Some(expected) = &self.object_endpoint else {
            return Err(PlatformError::Internal(anyhow::anyhow!(
                "OUTER_NOITE_OBJECT_ENDPOINT is not set: refusing to fetch a hosted snapshot from an unverified origin"
            )));
        };
        let same_origin = url.scheme() == expected.scheme()
            && url.host_str() == expected.host_str()
            && url.port_or_known_default() == expected.port_or_known_default();
        if !same_origin {
            return Err(PlatformError::Internal(anyhow::anyhow!(
                "snapshot download URL origin {:?} is not OUTER_NOITE_OBJECT_ENDPOINT {:?}",
                url.origin().ascii_serialization(),
                expected.origin().ascii_serialization()
            )));
        }
        Ok(url)
    }

    /// Test-only: point the presigned-download validator at an endpoint.
    #[cfg(test)]
    pub fn with_object_endpoint(mut self, endpoint: &str) -> Self {
        self.object_endpoint = Some(reqwest::Url::parse(endpoint).expect("test endpoint"));
        self
    }

    /// The project's current labels through the service grant's
    /// `instance:projects` — the same read [`Self::serving_sha`] uses, so
    /// no project grant is minted. The policy loop compares before writing,
    /// so converged rounds skip the `PATCH` (and Noite's snapshot) entirely.
    pub async fn project_labels(
        &self,
        project_id: &str,
    ) -> Result<HashMap<String, String>, PlatformError> {
        let url = format!("{}/api/v1/projects/{project_id}", self.api_base);
        let res = self
            .client
            .get(&url)
            .bearer_auth(&self.service_bearer)
            .send()
            .await
            .map_err(|err| PlatformError::Transport(trim_transport(&err)))?;
        let res = self.check(res).await?;
        let project: NoiteProject = res
            .json()
            .await
            .map_err(|err| PlatformError::Transport(trim_transport(&err)))?;
        Ok(project.labels)
    }

    /// Upsert `set` on the project's labels (service principal). Used to
    /// record `outer.app=<app id>` after create.
    pub async fn set_labels(
        &self,
        project_id: &str,
        set: HashMap<String, String>,
    ) -> Result<(), PlatformError> {
        let url = format!("{}/api/v1/projects/{project_id}/labels", self.api_base);
        let res = self
            .client
            .patch(&url)
            .bearer_auth(&self.service_bearer)
            .json(&PatchLabelsBody { set })
            .send()
            .await
            .map_err(|err| PlatformError::Transport(trim_transport(&err)))?;
        self.check(res).await?;
        Ok(())
    }

    /// Create one destination project already `held`, carrying the owner, app
    /// and operation labels. A replay with the same operation id returns the
    /// project the first attempt created; a different operation's create with
    /// the same slug is refused by Noite, never silently adopted here.
    pub async fn create_held_project(
        &self,
        operation_id: &str,
        owner_id: &str,
        app_id: &str,
        slug: &str,
        name: &str,
    ) -> Result<ProjectRef, PlatformError> {
        let url = format!("{}/api/v1/projects", self.api_base);
        let labels = std::collections::BTreeMap::from([
            ("outer.owner".to_string(), owner_id.to_string()),
            ("outer.app".to_string(), app_id.to_string()),
            ("outer.move".to_string(), operation_id.to_string()),
        ]);
        let body = CreateHeldBody {
            slug: slug.to_string(),
            name: name.to_string(),
            labels,
            state: "held",
            idempotency_key: format!("outer-move-{operation_id}"),
        };
        let res = self
            .client
            .post(&url)
            .bearer_auth(&self.service_bearer)
            .json(&body)
            .send()
            .await
            .map_err(|err| PlatformError::Transport(trim_transport(&err)))?;
        let res = self.check(res).await?;
        let project: NoiteProject = res
            .json()
            .await
            .map_err(|err| PlatformError::Transport(trim_transport(&err)))?;
        Ok(ProjectRef {
            app_id: project.labels.get("outer.app").cloned().unwrap_or_default(),
            slug: project.slug,
            noite_project_id: Some(project.id),
        })
    }

    /// Projects carrying one `key=value` label, exactly as `GET
    /// /api/v1/projects?label=` answers. Used to recover a destination created by
    /// this operation before its id reached the journal.
    pub async fn projects_by_label(&self, label: &str) -> Result<Vec<ProjectRef>, PlatformError> {
        Ok(self
            .get_projects(label)
            .await?
            .into_iter()
            .map(|project| ProjectRef {
                app_id: project
                    .labels
                    .get("outer.app")
                    .cloned()
                    .unwrap_or_else(|| project.id.clone()),
                slug: project.slug,
                noite_project_id: Some(project.id),
            })
            .collect())
    }

    /// Label-filtered project rows with their full label set. Destination
    /// adoption must distinguish projects that share an owner and slug, so it
    /// checks `outer.move`, `outer.owner` and `outer.app` from these labels
    /// rather than treating an owner match as identity.
    pub async fn projects_with_labels(
        &self,
        label: &str,
    ) -> Result<Vec<LabelledProject>, PlatformError> {
        Ok(self
            .get_projects(label)
            .await?
            .into_iter()
            .map(|project| {
                let app_id = project
                    .labels
                    .get("outer.app")
                    .cloned()
                    .unwrap_or_else(|| project.id.clone());
                LabelledProject {
                    project: ProjectRef {
                        app_id,
                        slug: project.slug,
                        noite_project_id: Some(project.id),
                    },
                    labels: project.labels,
                }
            })
            .collect())
    }

    /// `GET /ready` on the loopback runner: 200 only when reconcile, storage,
    /// isolation and the external-ingress proof all hold.
    pub async fn ready(&self) -> Result<(), PlatformError> {
        let res = self
            .client
            .get(format!("{}/ready", self.api_base))
            .send()
            .await
            .map_err(|err| PlatformError::Transport(trim_transport(&err)))?;
        self.check(res).await?;
        Ok(())
    }

    /// `POST /api/v1/projects/{id}/transfer/import` with a project `deploy`
    /// grant. The runner detaches the install, so a timeout is not a failure:
    /// callers replay the same key and body until the stored receipt returns.
    pub async fn import_artifact(
        &self,
        project_id: &str,
        bearer: &str,
        body: &crate::platform::artifact::ImportRequest,
    ) -> Result<crate::platform::artifact::ImportReceipt, PlatformError> {
        let url = format!(
            "{}/api/v1/projects/{}/transfer/import",
            self.api_base, project_id
        );
        let res = self
            .client
            .post(&url)
            .bearer_auth(bearer)
            .json(body)
            .send()
            .await
            .map_err(|err| PlatformError::Transport(trim_transport(&err)))?;
        let res = self.check(res).await?;
        res.json()
            .await
            .map_err(|err| PlatformError::Transport(trim_transport(&err)))
    }

    /// The SHA the production target currently serves, or `None` before the
    /// first successful deploy and while the app is stopped. The project
    /// read uses the service grant's `instance:projects` (Noite's project
    /// read route).
    pub async fn serving_sha(&self, project: &ProjectRef) -> Result<Option<String>, PlatformError> {
        let id = Self::hosted_id(project)?;
        let url = format!("{}/api/v1/projects/{}", self.api_base, Self::encode(id));
        let res = self
            .client
            .get(&url)
            .bearer_auth(&self.service_bearer)
            .send()
            .await
            .map_err(|err| PlatformError::Transport(trim_transport(&err)))?;
        let res = self.check(res).await?;
        let project: NoiteProject = res
            .json()
            .await
            .map_err(|err| PlatformError::Transport(trim_transport(&err)))?;
        Ok(project.serving_sha)
    }

    async fn get_projects(&self, label: &str) -> Result<Vec<NoiteProject>, PlatformError> {
        // `label` is `key=value` with caller ids; encode it into the URL
        // directly (reqwest is built without the query serializer here).
        let encoded: String =
            percent_encoding::utf8_percent_encode(label, percent_encoding::NON_ALPHANUMERIC)
                .to_string();
        let url = format!("{}/api/v1/projects?label={encoded}", self.api_base);
        let res = self
            .client
            .get(&url)
            .bearer_auth(&self.service_bearer)
            .send()
            .await
            .map_err(|err| PlatformError::Transport(trim_transport(&err)))?;
        let res = self.check(res).await?;
        let page: ProjectPage = res
            .json()
            .await
            .map_err(|err| PlatformError::Transport(trim_transport(&err)))?;
        Ok(page.projects)
    }

    /// The raw mint: `POST /api/v1/grants` with no cache. The cached path is
    /// the [`Platform::mint_grant`] impl below; tests and probes that must
    /// observe the server use this one.
    pub async fn mint_grant_uncached(
        &self,
        project_id: &str,
        scopes: &[&str],
        label: &str,
    ) -> Result<ProjectGrant, PlatformError> {
        let url = format!("{}/api/v1/grants", self.api_base);
        let body = MintGrantBody {
            project_id: project_id.to_string(),
            scopes: scopes.iter().map(ToString::to_string).collect(),
            ttl_secs: GRANT_TTL_SECS,
            label: label.chars().take(LABEL_MAX_BYTES).collect(),
        };
        let res = self
            .client
            .post(&url)
            .bearer_auth(&self.service_bearer)
            .json(&body)
            .gate_key(GateKey::grants(&body.project_id))
            .send()
            .await
            .map_err(|err| PlatformError::Transport(trim_transport(&err)))?;
        let res = self.check(res).await?;
        let minted: MintedGrant = res
            .json()
            .await
            .map_err(|err| PlatformError::Transport(trim_transport(&err)))?;
        Ok(ProjectGrant {
            bearer: minted.bearer,
            expires_at: Instant::now() + Duration::from_secs(GRANT_TTL_SECS as u64),
        })
    }
    /// Instance mail through Noite (`POST /api/v1/email/send`) with the
    /// service bearer: the grant must carry `instance:email`. Deliberately
    /// outside the send gate and [`Self::check`]: the route has its own
    /// Noite-side budget (a 429 here parks nothing else), and the
    /// per-class 429 brake is for the commit/build/grant budgets the gate
    /// mirrors. Callers map [`InstanceEmailError`] onto their own failure
    /// contract; the bearer never appears in any variant.
    pub async fn send_instance_email(
        &self,
        req: &InstanceEmail,
    ) -> Result<InstanceEmailSent, InstanceEmailError> {
        let url = format!("{}/api/v1/email/send", self.api_base);
        let body = InstanceEmailBody {
            from: InstanceEmailFrom {
                name: req.from_name.clone(),
                address: req.from_address.clone(),
            },
            to: req.to.clone(),
            subject: req.subject.clone(),
            text: req.text.clone(),
            headers: req.headers.iter().cloned().collect(),
        };
        let res = self
            .client
            .post(&url)
            .bearer_auth(&self.service_bearer)
            .json(&body)
            .send()
            .await
            .map_err(|err| InstanceEmailError::Transport(trim_transport(&err)))?;
        let GatedResponse { response, .. } = res;
        let res = check_ok(response).await.map_err(|err| match err {
            PlatformError::Api {
                status,
                message,
                retry_after_secs,
            } => match status {
                400 => InstanceEmailError::InvalidArgument(message),
                422 => InstanceEmailError::RecipientRejected,
                429 => InstanceEmailError::RateLimited { retry_after_secs },
                503 => InstanceEmailError::NotConfigured,
                _ => InstanceEmailError::Upstream(message),
            },
            PlatformError::Conflict { message, .. } => InstanceEmailError::Upstream(message),
            PlatformError::Transport(message) => InstanceEmailError::Transport(message),
            PlatformError::Invalid(message) => InstanceEmailError::Transport(message),
            PlatformError::Internal(err) => InstanceEmailError::Transport(format!("{err:#}")),
            PlatformError::Commit(err) => InstanceEmailError::Transport(err.to_string()),
        })?;
        let sent: InstanceEmailSentBody = res
            .json()
            .await
            .map_err(|err| InstanceEmailError::Transport(trim_transport(&err)))?;
        Ok(InstanceEmailSent {
            message_id: sent.message_id,
        })
    }

    /// The hosted id every read/write addresses. A native-shaped ref here
    /// is a caller bug: fail loudly instead of addressing the wrong scope.
    pub(crate) fn hosted_id(project: &ProjectRef) -> Result<&str, PlatformError> {
        project.noite_project_id.as_deref().ok_or_else(|| {
            PlatformError::Internal(anyhow::anyhow!(
                "native project {} has no hosted id",
                project.slug
            ))
        })
    }

    /// A minted `project:read` bearer for one user action. All reads share
    /// this scope, including archives.
    async fn read_grant(
        &self,
        project: &ProjectRef,
        label: &str,
    ) -> Result<ProjectGrant, PlatformError> {
        let id = Self::hosted_id(project)?;
        let owned = ProjectRef {
            app_id: project.app_id.clone(),
            slug: project.slug.clone(),
            noite_project_id: Some(id.to_string()),
        };
        self.mint_grant(&owned, &["project:read"], label).await
    }

    /// `GET` one `/api/v1` path with a project bearer, decoding the JSON body.
    /// Query pairs are appended verbatim (callers encode values); the
    /// bearer travels in the header only, never in the URL.
    async fn get_json<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, &str)],
        bearer: &str,
    ) -> Result<T, PlatformError> {
        let mut url = format!("{}{path}", self.api_base);
        if !query.is_empty() {
            url.push('?');
            url.push_str(
                &query
                    .iter()
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect::<Vec<_>>()
                    .join("&"),
            );
        }
        let res = self
            .client
            .get(&url)
            .bearer_auth(bearer)
            .send()
            .await
            .map_err(|err| PlatformError::Transport(trim_transport(&err)))?;
        let res = self.check(res).await?;
        res.json()
            .await
            .map_err(|err| PlatformError::Transport(trim_transport(&err)))
    }

    /// Encode one query value (`ref`, prefix, search text, globs): the
    /// loopback API takes raw query strings, so values are percent-encoded
    /// the same way the label filter already is.
    fn encode(value: &str) -> String {
        percent_encoding::utf8_percent_encode(value, percent_encoding::NON_ALPHANUMERIC).to_string()
    }

    /// Encode a repo-relative file path segment by segment: `/` separates
    /// the wildcard capture, everything else is encoded.
    fn encode_path(path: &str) -> String {
        path.split('/')
            .map(Self::encode)
            .collect::<Vec<_>>()
            .join("/")
    }

    /// A minted `project:deploy` bearer for one user action: commits,
    /// promotes, triggers, rollbacks, drafts and log reads that gate on
    /// writes all mint under this scope.
    async fn deploy_grant(
        &self,
        project: &ProjectRef,
        label: &str,
    ) -> Result<ProjectGrant, PlatformError> {
        let id = Self::hosted_id(project)?;
        let owned = ProjectRef {
            app_id: project.app_id.clone(),
            slug: project.slug.clone(),
            noite_project_id: Some(id.to_string()),
        };
        self.mint_grant(&owned, &["project:deploy"], label).await
    }

    /// A minted `project:deploy` + `project:read` bearer for commits. Noite
    /// quotes file text (the closest-window hint on a zero-match edit) only
    /// to bearers that may read the project; deploy alone gets counts.
    async fn commit_grant(
        &self,
        project: &ProjectRef,
        label: &str,
    ) -> Result<ProjectGrant, PlatformError> {
        let id = Self::hosted_id(project)?;
        let owned = ProjectRef {
            app_id: project.app_id.clone(),
            slug: project.slug.clone(),
            noite_project_id: Some(id.to_string()),
        };
        self.mint_grant(&owned, &["project:deploy", "project:read"], label)
            .await
    }

    /// A minted `project:preview` bearer for one user action: preview
    /// creates and deletes.
    async fn preview_grant(
        &self,
        project: &ProjectRef,
        label: &str,
    ) -> Result<ProjectGrant, PlatformError> {
        let id = Self::hosted_id(project)?;
        let owned = ProjectRef {
            app_id: project.app_id.clone(),
            slug: project.slug.clone(),
            noite_project_id: Some(id.to_string()),
        };
        self.mint_grant(&owned, &["project:preview"], label).await
    }

    /// `POST` one `/api/v1` path with a project bearer, decoding the JSON
    /// body. The bearer travels in the header only, never in the URL.
    async fn post_json<B: serde::Serialize, T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        bearer: &str,
        body: &B,
    ) -> Result<T, PlatformError> {
        let url = format!("{}{path}", self.api_base);
        let res = self
            .client
            .post(&url)
            .bearer_auth(bearer)
            .json(body)
            .send()
            .await
            .map_err(|err| PlatformError::Transport(trim_transport(&err)))?;
        let res = self.check(res).await?;
        res.json()
            .await
            .map_err(|err| PlatformError::Transport(trim_transport(&err)))
    }

    /// The stable draft id for one account's draft on one app: the pair
    /// hashed to the charset Noite accepts (`[A-Za-z0-9._-]{1,64}`), so
    /// every stage lands on the same `refs/drafts/<id>` the ship promotes.
    /// Both ids are hashed rather than embedded: the concatenation could
    /// exceed 64 chars and truncation kept only part of the account id.
    pub fn draft_id_for(app_id: &str, account_id: &str) -> String {
        Self::stable_id("d", app_id, account_id)
    }

    /// The stable preview draft id for one account's preview on one app.
    /// A separate namespace from stage drafts so a preview never promotes
    /// a staged draft (or vice versa); reusing the id keeps Noite's
    /// per-`source_ref` preview environment bounded to one per account.
    pub fn preview_draft_id_for(app_id: &str, account_id: &str) -> String {
        Self::stable_id("p", app_id, account_id)
    }

    fn stable_id(prefix: &str, app_id: &str, account_id: &str) -> String {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(prefix.as_bytes());
        hasher.update([0]);
        hasher.update(app_id.as_bytes());
        hasher.update([0]);
        hasher.update(account_id.as_bytes());
        let hex = hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        format!("{prefix}-{}", &hex[..40])
    }

    async fn fetch_tree(
        &self,
        project: &ProjectRef,
        rev: Option<&str>,
        label: &str,
    ) -> Result<Option<(String, Vec<NoiteTreeEntry>, bool)>, PlatformError> {
        let id = Self::hosted_id(project)?;
        let grant = self.read_grant(project, label).await?;
        let reference = rev.map(Self::encode);
        let mut query = Vec::new();
        if let Some(reference) = reference.as_deref() {
            query.push(("ref", reference));
        }
        let path = format!("/api/v1/projects/{id}/tree");
        match self
            .get_json::<NoiteTree>(&path, &query, &grant.bearer)
            .await
        {
            Ok(tree) => Ok(Some((tree.sha, tree.files, tree.truncated))),
            Err(err) if err.is_not_found() => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// Resolve the commit's parent: the tree at `base_rev` (`None` reads
    /// head). A 404 on an explicit base reads as `UnknownBase`; a missing
    /// head or draft ref reads as an empty base for a root or first-draft
    /// commit. The ops themselves apply server-side, so no tree is listed
    /// and no listing cap applies.
    async fn resolve_base(
        &self,
        project: &ProjectRef,
        base_rev: Option<&str>,
        new_ref: bool,
        label: &str,
    ) -> Result<Option<String>, PlatformError> {
        use crate::platform::commit::CommitError;
        match self.fetch_tree(project, base_rev, label).await? {
            Some((sha, _, _)) => Ok(Some(sha)),
            None if new_ref || base_rev.is_none() => Ok(None),
            None => {
                let current = match self.fetch_tree(project, None, label).await? {
                    Some((sha, _, _)) => sha,
                    None => "<unborn>".to_string(),
                };
                Err(PlatformError::Commit(Box::new(CommitError::UnknownBase {
                    base: base_rev.unwrap_or("<unborn>").to_string(),
                    current,
                })))
            }
        }
    }

    /// The op half of a commits body: writes as puts, deletes and renames
    /// as-is, and the edit ops verbatim — Noite applies them server-side
    /// against the base tree. Per-file pins travel on the op that named
    /// them, exactly like the mirror engine's CAS check read them.
    fn commit_ops(req: &PendingCommit) -> CommitBodyOps {
        use crate::platform::commit::WriteBody;
        let puts = req
            .changes
            .writes
            .iter()
            .map(|w| {
                // `Base64` already carries the encoded string; it rides
                // through verbatim (encoding it again would land the
                // base64 text as the file's bytes).
                let (content, content_base64) = match &w.body {
                    WriteBody::Text(text) => (Some(text.clone()), None),
                    WriteBody::Base64(encoded) => (None, Some(encoded.clone())),
                };
                NoitePut {
                    path: w.path.clone(),
                    content,
                    content_base64,
                    expect_blob: w.expect_blob.clone(),
                }
            })
            .collect();
        let edits = req
            .changes
            .edits
            .iter()
            .map(|e| NoiteEdit {
                path: e.path.clone(),
                old: e.old.clone(),
                new: e.new.clone(),
                replace_all: e.replace_all,
                expect_blob: e.expect_blob.clone(),
            })
            .collect();
        let line_edits = req
            .changes
            .line_edits
            .iter()
            .map(|e| NoiteLineEdit {
                path: e.path.clone(),
                start_line: e.start_line,
                end_line: e.end_line,
                new: e.new.clone(),
                expect_blob: e.expect_blob.clone(),
            })
            .collect();
        let inserts = req
            .changes
            .inserts
            .iter()
            .map(|i| NoiteInsert {
                path: i.path.clone(),
                after_line: i.after_line,
                text: i.text.clone(),
                expect_blob: i.expect_blob.clone(),
            })
            .collect();
        let renames = req
            .changes
            .moves
            .iter()
            .map(|m| NoiteRename {
                from: m.from.clone(),
                to: m.to.clone(),
            })
            .collect();
        CommitBodyOps {
            puts,
            edits,
            line_edits,
            inserts,
            patch: req.changes.patch.clone(),
            deletes: req.changes.deletes.clone(),
            renames,
        }
    }
}

/// The wire `details` object on a commits-family refusal, mirroring
/// Noite's `CommitErrorDetails` (`kind` plus the refusal facts). Every
/// commit, promote and draft-delete refusal the engine reports as a
/// typed value carries one; anything else (caps, shapes, budgets) has
/// none and travels as the plain coded error. Absent `current` tips
/// read as `None`: Noite withholds them from callers without read scope
/// as well as serialising explicit nulls.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum CommitErrorDetails {
    #[serde(rename_all = "camelCase")]
    TipMoved {
        #[serde(rename = "ref")]
        refname: String,
        current: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    BlobConflict {
        path: String,
        expected: String,
        current: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    EditMismatches {
        failures: Vec<crate::platform::commit::EditFailure>,
    },
    #[serde(rename_all = "camelCase")]
    LineRangeOutOfRange {
        path: String,
        start_line: u64,
        end_line: u64,
        total: u64,
    },
    #[serde(rename_all = "camelCase")]
    InsertOutOfRange {
        path: String,
        after_line: u64,
        total: u64,
    },
    #[serde(rename_all = "camelCase")]
    OverlappingLines { path: String },
    #[serde(rename_all = "camelCase")]
    PatchReject {
        file: String,
        hunk: usize,
        reason: String,
    },
    #[serde(rename_all = "camelCase")]
    FileNotFound { path: String },
    #[serde(rename_all = "camelCase")]
    UnknownBase {
        base: String,
        current: Option<String>,
    },
}

/// Map a commits-family refusal's `details` onto the commit vocabulary
/// agents read. `None` (no `details`, or an unknown future `kind` the
/// typed enum cannot name) falls through to the plain coded error, so
/// an unfamiliar refusal degrades to its code and message, never to a
/// new shape.
fn typed_commit_error(details: Option<CommitErrorDetails>) -> Option<PlatformError> {
    use crate::platform::commit::{CommitError, EditMismatches};
    let err = match details? {
        CommitErrorDetails::TipMoved { refname, current } => {
            let current_sha = current.unwrap_or_default();
            if refname.starts_with("refs/drafts/") {
                CommitError::PreviewConflict { current_sha }
            } else {
                CommitError::Conflict { current_sha }
            }
        }
        CommitErrorDetails::BlobConflict {
            path,
            expected,
            current,
        } => CommitError::BlobConflict {
            path,
            expected,
            // No base file reads as the local engine's `<missing>`.
            current: current.unwrap_or_else(|| "<missing>".to_string()),
        },
        CommitErrorDetails::EditMismatches { failures } => {
            CommitError::EditMismatches(EditMismatches(failures))
        }
        CommitErrorDetails::LineRangeOutOfRange {
            path,
            start_line,
            end_line,
            total,
        } => CommitError::OutOfRange {
            path,
            start_line,
            end_line,
            total,
        },
        CommitErrorDetails::InsertOutOfRange {
            path,
            after_line,
            total,
        } => CommitError::InsertOutOfRange {
            path,
            after_line,
            total,
        },
        CommitErrorDetails::OverlappingLines { path } => CommitError::OverlappingLines { path },
        CommitErrorDetails::PatchReject { file, hunk, reason } => {
            CommitError::PatchReject { file, hunk, reason }
        }
        CommitErrorDetails::FileNotFound { path } => CommitError::NotFound { path },
        CommitErrorDetails::UnknownBase { base, current } => CommitError::UnknownBase {
            base,
            current: current.unwrap_or_else(|| "<unborn>".to_string()),
        },
    };
    Some(PlatformError::Commit(Box::new(err)))
}

/// Never log the bearer — not even inside a `Debug`.
impl std::fmt::Debug for NoitePlatform {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NoitePlatform")
            .field("api_base", &self.api_base)
            .finish_non_exhaustive()
    }
}

impl Platform for NoitePlatform {
    async fn create_project(&self, req: CreateProject<'_>) -> Result<ProjectRef, PlatformError> {
        let url = format!("{}/api/v1/projects", self.api_base);
        let body = CreateProjectBody {
            slug: req.slug.to_string(),
            name: req.name.unwrap_or(req.slug).to_string(),
            labels: HashMap::from([("outer.owner".to_string(), req.owner_id.to_string())]),
            // One owner holds one live slug, so the key is stable across
            // retries of the same create and distinct across apps.
            idempotency_key: format!("outer-create-{}-{}", req.owner_id, req.slug),
        };
        let res = self
            .client
            .post(&url)
            .bearer_auth(&self.service_bearer)
            .json(&body)
            .send()
            .await
            .map_err(|err| PlatformError::Transport(trim_transport(&err)))?;
        let res = self.check(res).await?;
        let project: NoiteProject = res
            .json()
            .await
            .map_err(|err| PlatformError::Transport(trim_transport(&err)))?;
        Ok(ProjectRef {
            app_id: project.labels.get("outer.app").cloned().unwrap_or_default(),
            slug: project.slug,
            noite_project_id: Some(project.id),
        })
    }

    async fn list_projects(&self, owner_id: &str) -> Result<Vec<ProjectRef>, PlatformError> {
        let projects = self
            .get_projects(&format!("outer.owner={owner_id}"))
            .await?;
        Ok(projects
            .into_iter()
            .map(|project| ProjectRef {
                app_id: project
                    .labels
                    .get("outer.app")
                    .cloned()
                    .unwrap_or_else(|| project.id.clone()),
                slug: project.slug,
                noite_project_id: Some(project.id),
            })
            .collect())
    }

    async fn delete_project(&self, project: &ProjectRef) -> Result<(), PlatformError> {
        let Some(id) = project.noite_project_id.as_deref() else {
            return Err(PlatformError::Internal(anyhow::anyhow!(
                "native project {} has no hosted id",
                project.slug
            )));
        };
        let url = format!("{}/api/v1/projects/{id}", self.api_base);
        let res = self
            .client
            .delete(&url)
            .bearer_auth(&self.service_bearer)
            .send()
            .await
            .map_err(|err| PlatformError::Transport(trim_transport(&err)))?;
        self.check(res).await?;
        // The project is gone; drop every mint lock keyed to it so a long
        // run never keeps stale project locks around.
        self.key_locks
            .lock()
            .await
            .retain(|key, _| key.project_id != id);
        Ok(())
    }

    async fn mint_grant(
        &self,
        project: &ProjectRef,
        scopes: &[&str],
        label: &str,
    ) -> Result<ProjectGrant, PlatformError> {
        let Some(id) = project.noite_project_id.as_deref() else {
            return Err(PlatformError::Internal(anyhow::anyhow!(
                "cannot mint a grant for a native project"
            )));
        };
        let mut sorted: Vec<String> = scopes.iter().map(ToString::to_string).collect();
        sorted.sort();
        let key = GrantKey {
            project_id: id.to_string(),
            scopes: sorted.clone(),
            label: label.to_string(),
        };
        // Fast path: a live entry serves without touching any key lock.
        {
            let cache = self.grants.lock().await;
            if let Some((bearer, remaining)) = cache.get(&key) {
                return Ok(ProjectGrant {
                    bearer: bearer.to_string(),
                    expires_at: Instant::now() + remaining,
                });
            }
        }
        // Slow path: serialize on the key's mutex. The recheck inside covers
        // the caller that missed while waiting: whoever mints first fills
        // the cache and the rest hit above. The guard drops on abort, so a
        // cancelled mint never wedges the key; hits on other keys never take
        // a key lock at all.
        let key_lock = {
            let mut locks = self.key_locks.lock().await;
            key_lock_for(&mut locks, &key)
        };
        let _held = key_lock.lock().await;
        {
            let cache = self.grants.lock().await;
            if let Some((bearer, remaining)) = cache.get(&key) {
                return Ok(ProjectGrant {
                    bearer: bearer.to_string(),
                    expires_at: Instant::now() + remaining,
                });
            }
        }
        let minted = self
            .mint_grant_uncached(
                id,
                &sorted.iter().map(String::as_str).collect::<Vec<_>>(),
                label,
            )
            .await?;
        self.grants.lock().await.put(key, minted.bearer.clone());
        Ok(minted)
    }

    async fn read_tree(
        &self,
        project: &ProjectRef,
        rev: Option<&str>,
        prefix: Option<&str>,
        label: &str,
    ) -> Result<TreeListing, PlatformError> {
        let id = Self::hosted_id(project)?;
        let grant = self.read_grant(project, label).await?;
        let reference = rev.map(Self::encode);
        let pr = prefix.map(Self::encode);
        let mut query = Vec::new();
        if let Some(reference) = reference.as_deref() {
            query.push(("ref", reference));
        }
        if let Some(pr) = pr.as_deref() {
            query.push(("prefix", pr));
        }
        query.push(("lines", "true"));
        let path = format!("/api/v1/projects/{id}/tree");
        let tree: NoiteTree = self.get_json(&path, &query, &grant.bearer).await?;
        Ok(TreeListing {
            sha: tree.sha,
            files: tree
                .files
                .into_iter()
                .map(|f| TreeEntry {
                    path: f.path,
                    size: f.size,
                    lines: f.lines,
                })
                .collect(),
            truncated: tree.truncated,
        })
    }

    async fn read_file(
        &self,
        project: &ProjectRef,
        rev: Option<&str>,
        path: &str,
        label: &str,
    ) -> Result<FileContent, PlatformError> {
        let id = Self::hosted_id(project)?;
        let grant = self.read_grant(project, label).await?;
        let reference = rev.map(Self::encode);
        let mut query = Vec::new();
        if let Some(reference) = reference.as_deref() {
            query.push(("ref", reference));
        }
        let route = format!("/api/v1/projects/{id}/files/{}", Self::encode_path(path));
        let blob: NoiteBlob = self.get_json(&route, &query, &grant.bearer).await?;
        Ok(FileContent {
            sha: blob.sha,
            blob: blob.blob,
            size: blob.size,
            truncated: blob.truncated,
            binary: blob.binary,
            bytes: blob.text.into_bytes(),
        })
    }

    async fn search(
        &self,
        project: &ProjectRef,
        rev: Option<&str>,
        query_text: &str,
        opts: &SearchOptions,
        label: &str,
    ) -> Result<SearchResults, PlatformError> {
        let id = Self::hosted_id(project)?;
        let grant = self.read_grant(project, label).await?;
        // The API takes one query string plus one `paths` key per glob;
        // both are percent-encoded into the raw query the helper appends.
        let mut raw = format!("query={}", Self::encode(query_text));
        for glob in &opts.paths {
            raw.push_str(&format!("&paths={}", Self::encode(glob)));
        }
        let mut params = String::new();
        if let Some(rev) = rev {
            params.push_str(&format!("&ref={}", Self::encode(rev)));
        }
        if opts.regex {
            params.push_str("&regex=true");
        }
        params.push_str(&format!("&context={}", opts.context.min(5)));
        if opts.case_insensitive {
            params.push_str("&caseInsensitive=true");
        }
        if opts.word {
            params.push_str("&word=true");
        }
        if opts.include_generated {
            params.push_str("&includeGenerated=true");
        }
        params.push_str(&format!("&limit={}", opts.limit.min(200)));
        raw.push_str(&params);
        let url = format!("{}/api/v1/projects/{id}/search?{raw}", self.api_base);
        let res = self
            .client
            .get(&url)
            .bearer_auth(&grant.bearer)
            .send()
            .await
            .map_err(|err| PlatformError::Transport(trim_transport(&err)))?;
        let res = self.check(res).await?;
        let found: NoiteSearch = res
            .json()
            .await
            .map_err(|err| PlatformError::Transport(trim_transport(&err)))?;
        // Noite flags context lines per match; the shared shape carries
        // `before`/`after` instead: fold with the radius the search was
        // asked for (Noite clamps `context` to 5 server-side, same as here).
        let hits = fold_context(found.matches, opts.context.min(5) as u64);
        Ok(SearchResults {
            sha: found.sha,
            git_ref: found.git_ref,
            hits,
            truncated: found.truncated,
        })
    }

    async fn history(
        &self,
        project: &ProjectRef,
        rev: Option<&str>,
        path: Option<&str>,
        skip: usize,
        limit: usize,
        label: &str,
    ) -> Result<HistoryPage, PlatformError> {
        let id = Self::hosted_id(project)?;
        let grant = self.read_grant(project, label).await?;
        let reference = rev.map(Self::encode);
        let at_path = path.map(Self::encode);
        let skip_s = skip.to_string();
        let limit_s = limit.clamp(1, 100).to_string();
        let mut query = Vec::new();
        if let Some(reference) = reference.as_deref() {
            query.push(("ref", reference));
        }
        if let Some(at_path) = at_path.as_deref() {
            query.push(("path", at_path));
        }
        query.push(("skip", &skip_s));
        query.push(("limit", &limit_s));
        let route = format!("/api/v1/projects/{id}/history");
        let log: NoiteLog = self.get_json(&route, &query, &grant.bearer).await?;
        // The shared cursor is `skip + entries.len()`, like the local
        // reader: a null `nextSkip` (last page) lands on the same value.
        let next_skip = log
            .next_skip
            .map(|n| n.max(0) as usize)
            .unwrap_or(skip + log.commits.len());
        Ok(HistoryPage {
            head: log.commits.first().map(|c| c.sha.clone()),
            commits: log
                .commits
                .into_iter()
                .map(|c| CommitSummary {
                    sha: c.sha,
                    author_name: c.author_name,
                    author_email: c.author_email,
                    at: c.authored_at,
                    message: commit_message(&c.subject, &c.body),
                })
                .collect(),
            next_skip,
        })
    }

    async fn commit_detail(
        &self,
        project: &ProjectRef,
        sha: &str,
        paths: &[String],
        label: &str,
    ) -> Result<CommitDetail, PlatformError> {
        // The commit endpoint has no path filter: callers narrow the patch
        // client-side with `filter_patch`.
        let _ = paths;
        let id = Self::hosted_id(project)?;
        let grant = self.read_grant(project, label).await?;
        let route = format!("/api/v1/projects/{id}/commits/{}", Self::encode(sha));
        let detail: NoiteCommitDetail = self.get_json(&route, &[], &grant.bearer).await?;
        // Noite splits the commit into `subject` + `body`; the local reader
        // keeps the whole trimmed body as the message, so rejoin them the way
        // git lays them out (`subject`, blank, `body`). Prefer the summary's
        // normalized `%b` body (empty on older pins) and fall back to the
        // legacy top-level body so older pins keep their detail message.
        // `parents` rides on the detail summary, so a root commit (empty
        // parents) reports `root` like the local reader does.
        let body = if detail.commit.body.is_empty() {
            detail.body.as_str()
        } else {
            detail.commit.body.as_str()
        };
        let message = commit_message(&detail.commit.subject, body);
        let root = detail.commit.parents.is_empty();
        Ok(CommitDetail {
            commit: CommitSummary {
                sha: detail.commit.sha,
                author_name: detail.commit.author_name,
                author_email: detail.commit.author_email,
                at: detail.commit.authored_at,
                message,
            },
            files: detail.files.into_iter().map(changed_file).collect(),
            patch: detail.patch,
            truncated: detail.truncated,
            root,
            parents: detail.commit.parents,
        })
    }

    async fn diff(
        &self,
        project: &ProjectRef,
        base: &str,
        head: &str,
        label: &str,
    ) -> Result<DiffResult, PlatformError> {
        let id = Self::hosted_id(project)?;
        let grant = self.read_grant(project, label).await?;
        let (base_e, head_e) = (Self::encode(base), Self::encode(head));
        let route = format!("/api/v1/projects/{id}/diff");
        let query = [
            ("base", base_e.as_str()),
            ("head", head_e.as_str()),
            ("mode", "two-dot"),
        ];
        let compared: NoiteCompare = self.get_json(&route, &query, &grant.bearer).await?;
        Ok(DiffResult {
            base_sha: compared.base_sha,
            head_sha: compared.head_sha,
            files: compared.files.into_iter().map(changed_file).collect(),
            patch: compared.patch,
            truncated: compared.truncated,
        })
    }

    async fn archive(
        &self,
        project: &ProjectRef,
        rev: Option<&str>,
        label: &str,
    ) -> Result<ArchiveInfo, PlatformError> {
        let id = Self::hosted_id(project)?;
        // Archives are read-scoped in Noite: exports never borrow a deploy
        // grant (older pins still accept the legacy deploy scope on this
        // route during rollout).
        let grant = self.read_grant(project, label).await?;
        let url = format!("{}/api/v1/projects/{id}/archives", self.api_base);
        let res = self
            .client
            .post(&url)
            .bearer_auth(&grant.bearer)
            .json(&NoiteArchiveBody {
                git_ref: rev.map(str::to_string),
            })
            .send()
            .await
            .map_err(|err| PlatformError::Transport(trim_transport(&err)))?;
        let res = self.check(res).await?;
        let archived: NoiteArchive = res
            .json()
            .await
            .map_err(|err| PlatformError::Transport(trim_transport(&err)))?;
        Ok(ArchiveInfo {
            sha: archived.sha,
            url: archived.url,
            size_bytes: archived.size_bytes,
            expires_at: archived.expires_at,
        })
    }

    async fn commit_direct(
        &self,
        project: &ProjectRef,
        req: PendingCommit,
        label: &str,
    ) -> Result<CommitResult, PlatformError> {
        let id = Self::hosted_id(project)?.to_string();
        let base_sha = self
            .resolve_base(project, req.base.as_deref(), false, label)
            .await?;
        let grant = self.commit_grant(project, label).await?;
        let ops = Self::commit_ops(&req);
        let body = NoiteCommitsBody {
            message: req.message,
            author: NoiteAuthor {
                name: req.author_name,
                email: req.author_email,
            },
            puts: ops.puts,
            edits: ops.edits,
            line_edits: ops.line_edits,
            inserts: ops.inserts,
            patch: ops.patch,
            deletes: ops.deletes,
            renames: ops.renames,
            parent: base_sha,
            copy_tree_from: None,
            mode: None,
            draft: None,
            idempotency_key: Some(req.idempotency_key),
        };
        let created: NoiteCommitCreated = self
            .post_json(
                &format!("/api/v1/projects/{id}/commits"),
                &grant.bearer,
                &body,
            )
            .await?;
        // Noite commits skip the local formatter: nothing is rewritten and
        // nothing is skipped.
        Ok(CommitResult {
            sha: created.sha,
            formatted: Vec::new(),
            format_skipped: Vec::new(),
        })
    }

    async fn deployment_status(
        &self,
        project: &ProjectRef,
        deploy_id: &str,
        _preview: bool,
        label: &str,
    ) -> Result<DeploymentInfo, PlatformError> {
        // Status and log reads are reads on Noite, even for deploy-scoped
        // callers: every attempt id resolves on its own.
        self.deployment(project, deploy_id, label).await
    }

    async fn deployment_log(
        &self,
        project: &ProjectRef,
        deploy_id: &str,
        _preview: bool,
        label: &str,
    ) -> Result<String, PlatformError> {
        let id = Self::hosted_id(project)?;
        let grant = self.read_grant(project, label).await?;
        let log: NoiteDeploymentLog = self
            .get_json(
                &format!(
                    "/api/v1/projects/{id}/deployments/{}/log",
                    Self::encode(deploy_id)
                ),
                &[],
                &grant.bearer,
            )
            .await?;
        Ok(log.log)
    }

    async fn rollback(
        &self,
        project: &ProjectRef,
        sha: &str,
        _author_name: &str,
        _author_email: &str,
        label: &str,
    ) -> Result<RollbackResult, PlatformError> {
        // The author is the service-side rollback itself: Noite pins the
        // rejected tip and drives the restore through the deploy path.
        let id = Self::hosted_id(project)?.to_string();
        let grant = self.deploy_grant(project, label).await?;
        let body = serde_json::json!({ "sha": sha });
        let restored: NoiteRollback = self
            .post_json(
                &format!("/api/v1/projects/{id}/rollback"),
                &grant.bearer,
                &body,
            )
            .await?;
        Ok(RollbackResult {
            sha: restored.sha,
            deploy_id: restored.deploy_id,
        })
    }
}

/// The write calls only the write tools use: drafts, promotes, triggers,
/// previews and the latest-deploy lookup. Native apps never reach these;
/// their tools stay on the existing table/fleet paths.
impl NoitePlatform {
    /// Commit `req`'s ops onto `refs/drafts/<draft>`, sent exactly like
    /// [`Platform::commit_direct`]. The content base only validates the
    /// base still exists (the commit parents — and CAS's — on `parent`,
    /// the exact tip the caller read). Noite applies the ops server-side
    /// against that parent.
    ///
    /// Noite's commits API cannot move an existing draft ref to a parent
    /// other than its tip; callers that need a fresh base commit to a new
    /// draft id instead of forcing the ref.
    pub async fn commit_draft(
        &self,
        project: &ProjectRef,
        draft: &str,
        req: &PendingCommit,
        content_base: Option<&str>,
        parent: Option<&str>,
        label: &str,
    ) -> Result<CommitResult, PlatformError> {
        let id = Self::hosted_id(project)?.to_string();
        let draft_ref = format!("refs/drafts/{draft}");
        let tip = self
            .fetch_tree(project, Some(&draft_ref), label)
            .await?
            .map(|(sha, _, _)| sha);
        // Existence only: the base must still resolve (an explicit base
        // that vanished reads as `UnknownBase`); the ops apply against
        // `parent` server-side.
        let _ = self
            .resolve_base(project, content_base, tip.is_none(), label)
            .await?;
        let grant = self.commit_grant(project, label).await?;
        let ops = Self::commit_ops(req);
        let body = NoiteCommitsBody {
            message: req.message.clone(),
            author: NoiteAuthor {
                name: req.author_name.clone(),
                email: req.author_email.clone(),
            },
            puts: ops.puts,
            edits: ops.edits,
            line_edits: ops.line_edits,
            inserts: ops.inserts,
            patch: ops.patch,
            deletes: ops.deletes,
            renames: ops.renames,
            parent: parent.map(str::to_string),
            copy_tree_from: None,
            mode: Some("draft".to_string()),
            draft: Some(draft.to_string()),
            idempotency_key: Some(req.idempotency_key.clone()),
        };
        let created: NoiteCommitCreated = self
            .post_json(
                &format!("/api/v1/projects/{id}/commits"),
                &grant.bearer,
                &body,
            )
            .await?;
        Ok(CommitResult {
            sha: created.sha,
            formatted: Vec::new(),
            format_skipped: Vec::new(),
        })
    }

    /// Land one commit on `main` whose tree is `tree_ref`'s tree (a draft
    /// ref: a draft-only sha is not caller-visible): the ship-message
    /// commit. The parent is the CAS'd `parent` (the promoted
    /// tip), so the final commit never rewrites another writer's history,
    /// and the tree is identical to the promoted draft, so it deploys the
    /// same content. Noite's `copyTreeFrom` carries no writes or pins.
    #[allow(clippy::too_many_arguments)]
    pub async fn commit_tree_copy(
        &self,
        project: &ProjectRef,
        tree_ref: &str,
        parent: Option<&str>,
        message: &str,
        author_name: &str,
        author_email: &str,
        key: &str,
        label: &str,
    ) -> Result<CommitResult, PlatformError> {
        let id = Self::hosted_id(project)?.to_string();
        let grant = self.deploy_grant(project, label).await?;
        let body = NoiteCommitsBody {
            message: message.to_string(),
            author: NoiteAuthor {
                name: author_name.to_string(),
                email: author_email.to_string(),
            },
            puts: Vec::new(),
            edits: Vec::new(),
            line_edits: Vec::new(),
            inserts: Vec::new(),
            patch: None,
            deletes: Vec::new(),
            renames: Vec::new(),
            parent: parent.map(str::to_string),
            copy_tree_from: Some(tree_ref.to_string()),
            mode: None,
            draft: None,
            idempotency_key: Some(key.to_string()),
        };
        let created: NoiteCommitCreated = self
            .post_json(
                &format!("/api/v1/projects/{id}/commits"),
                &grant.bearer,
                &body,
            )
            .await?;
        Ok(CommitResult {
            sha: created.sha,
            formatted: Vec::new(),
            format_skipped: Vec::new(),
        })
    }

    /// Move `main` to a draft's tip through the normal deploy path
    /// (fast-forward only): the ship of a staged draft. Returns the new
    /// main tip; the caller triggers the deploy itself.
    pub async fn promote(
        &self,
        project: &ProjectRef,
        draft: &str,
        parent: Option<&str>,
        key: &str,
        label: &str,
    ) -> Result<String, PlatformError> {
        let id = Self::hosted_id(project)?.to_string();
        let grant = self.deploy_grant(project, label).await?;
        let body = NoitePromoteBody {
            draft: draft.to_string(),
            parent: parent.map(str::to_string),
            idempotency_key: Some(key.to_string()),
        };
        let promoted: NoitePromoted = self
            .post_json(
                &format!("/api/v1/projects/{id}/promote"),
                &grant.bearer,
                &body,
            )
            .await?;
        Ok(promoted.sha)
    }

    /// Drive `sha` on the production target (idempotent on the key):
    /// the deploy behind `commit` and `ship`. Returns the attempt the
    /// caller polls with [`Platform::deployment_status`].
    pub async fn trigger_deploy(
        &self,
        project: &ProjectRef,
        sha: &str,
        key: &str,
        label: &str,
    ) -> Result<DeploymentInfo, PlatformError> {
        let id = Self::hosted_id(project)?.to_string();
        let grant = self.deploy_grant(project, label).await?;
        let body = NoiteTriggerBody {
            sha: sha.to_string(),
            idempotency_key: Some(key.to_string()),
        };
        let attempt: NoiteAttempt = self
            .post_json(
                &format!("/api/v1/projects/{id}/deployments"),
                &grant.bearer,
                &body,
            )
            .await?;
        Ok(DeploymentInfo::from_attempt(&attempt))
    }

    /// One deployment by id (status reads are `project:read` on Noite),
    /// mapped onto the Outer deploy vocabulary.
    pub async fn deployment(
        &self,
        project: &ProjectRef,
        deploy_id: &str,
        label: &str,
    ) -> Result<DeploymentInfo, PlatformError> {
        let id = Self::hosted_id(project)?;
        let grant = self.read_grant(project, label).await?;
        let attempt: NoiteAttempt = self
            .get_json(
                &format!(
                    "/api/v1/projects/{id}/deployments/{}",
                    Self::encode(deploy_id)
                ),
                &[],
                &grant.bearer,
            )
            .await?;
        Ok(DeploymentInfo::from_attempt(&attempt))
    }

    /// The newest deployments across production and preview targets, newest
    /// first (the `deploy_status` no-id branch and the rollback prefix
    /// search page through these). Status reads are `project:read` on
    /// Noite. The cap is Noite's page ceiling (100).
    pub async fn list_deployments(
        &self,
        project: &ProjectRef,
        limit: u16,
        label: &str,
    ) -> Result<Vec<DeploymentInfo>, PlatformError> {
        Ok(self
            .attempt_page(project, limit, label)
            .await?
            .iter()
            .map(DeploymentInfo::from_attempt)
            .collect())
    }

    /// The raw attempt page: the callers that filter by target
    /// ([`Self::production_attempt_for`]) need the row's source ref, which
    /// [`DeploymentInfo`] does not carry.
    async fn attempt_page(
        &self,
        project: &ProjectRef,
        limit: u16,
        label: &str,
    ) -> Result<Vec<NoiteAttempt>, PlatformError> {
        Ok(self
            .attempt_page_with(project, None, None, limit, label)
            .await?
            .0)
    }

    /// One keyset page, optionally filtered to one target. `next_cursor`
    /// comes from the server and is the exact resume point; a null cursor
    /// is the last page.
    async fn attempt_page_with(
        &self,
        project: &ProjectRef,
        target_id: Option<&str>,
        cursor: Option<&str>,
        limit: u16,
        label: &str,
    ) -> Result<(Vec<NoiteAttempt>, Option<String>), PlatformError> {
        let id = Self::hosted_id(project)?;
        let grant = self.read_grant(project, label).await?;
        let limit_s = limit.clamp(1, 100).to_string();
        let mut query: Vec<(&str, &str)> = vec![("limit", limit_s.as_str())];
        if let Some(target) = target_id {
            query.push(("targetId", target));
        }
        if let Some(cursor) = cursor {
            query.push(("cursor", cursor));
        }
        let page: NoiteDeploymentPage = self
            .get_json(
                &format!("/api/v1/projects/{id}/deployments"),
                &query,
                &grant.bearer,
            )
            .await?;
        Ok((page.deployments, page.next_cursor))
    }

    /// The production target id (the only row with kind `production`).
    async fn production_target_id(
        &self,
        project: &ProjectRef,
        label: &str,
    ) -> Result<Option<String>, PlatformError> {
        let id = Self::hosted_id(project)?;
        let grant = self.read_grant(project, label).await?;
        let targets: Vec<NoiteTarget> = match self
            .get_json(
                &format!("/api/v1/projects/{id}/targets"),
                &[],
                &grant.bearer,
            )
            .await
        {
            Ok(targets) => targets,
            // A pin (or a stub) without the targets route still has
            // `sourceRef` on each attempt; the caller falls back to that.
            Err(err) if err.is_not_found() => return Ok(None),
            Err(err) => return Err(err),
        };
        Ok(targets
            .into_iter()
            .find(|target| target.kind == "production")
            .map(|target| target.id))
    }

    /// The newest deployments for one surface: `production` is the
    /// `sourceRef == "production"` target only, preview is every other
    /// target (preview and branch). Live status must never report a preview
    /// build as the app's current deploy, and rollback must never accept a
    /// preview-only sha.
    pub async fn deployments_for(
        &self,
        project: &ProjectRef,
        preview: bool,
        limit: u16,
        label: &str,
    ) -> Result<Vec<DeploymentInfo>, PlatformError> {
        if !preview {
            // Production pages are filtered by target id at the server and
            // walked by the exact keyset cursor, so a burst of preview rows
            // can never hide an older production attempt.
            let Some(target) = self.production_target_id(project, label).await? else {
                // No production target exists before the first deploy: the
                // attempt list still names `sourceRef: production`.
                return Ok(self
                    .attempt_page(project, limit, label)
                    .await?
                    .iter()
                    .filter(|attempt| !Self::attempt_is_preview(attempt))
                    .map(DeploymentInfo::from_attempt)
                    .collect());
            };
            let mut out = Vec::new();
            let mut cursor: Option<String> = None;
            loop {
                let want = limit.saturating_sub(out.len() as u16).clamp(1, 100);
                let (rows, next) = self
                    .attempt_page_with(project, Some(&target), cursor.as_deref(), want, label)
                    .await?;
                out.extend(rows.iter().map(DeploymentInfo::from_attempt));
                if out.len() >= limit as usize || next.is_none() {
                    break;
                }
                cursor = next;
            }
            return Ok(out);
        }
        Ok(self
            .attempt_page(project, limit, label)
            .await?
            .iter()
            .filter(|attempt| Self::attempt_is_preview(attempt))
            .map(DeploymentInfo::from_attempt)
            .collect())
    }

    /// The newest attempt on one surface, or `None` before its first
    /// deploy.
    pub async fn latest_deployment_for(
        &self,
        project: &ProjectRef,
        preview: bool,
        label: &str,
    ) -> Result<Option<DeploymentInfo>, PlatformError> {
        Ok(self
            .deployments_for(project, preview, 100, label)
            .await?
            .into_iter()
            .next())
    }

    /// Whether one attempt belongs to the preview surface: production is
    /// the row whose `sourceRef` is exactly `production`.
    fn attempt_is_preview(attempt: &NoiteAttempt) -> bool {
        attempt.source_ref.as_deref() != Some("production")
    }

    /// The source ref of one attempt (a deploy id resolves on its own; the
    /// caller checks the surface). `None` when the shape omits it.
    pub async fn deployment_source_ref(
        &self,
        project: &ProjectRef,
        deploy_id: &str,
        label: &str,
    ) -> Result<Option<String>, PlatformError> {
        let id = Self::hosted_id(project)?;
        let grant = self.read_grant(project, label).await?;
        let attempt: NoiteAttempt = self
            .get_json(
                &format!(
                    "/api/v1/projects/{id}/deployments/{}",
                    Self::encode(deploy_id)
                ),
                &[],
                &grant.bearer,
            )
            .await?;
        Ok(attempt.source_ref)
    }

    /// The production attempt driving `sha`, if the project already has
    /// one. Publishing `main` (a commit, a promote, a rollback's restore
    /// commit) makes Noite deploy the moved tip by itself, so the attempt
    /// is usually already there — in flight, or already finished. Newest
    /// first over Noite's page ceiling (100): the attempt this call cares
    /// about is at most a few rows old, because it was queued for the
    /// write that just landed.
    pub async fn production_attempt_for(
        &self,
        project: &ProjectRef,
        sha: &str,
        label: &str,
    ) -> Result<Option<DeploymentInfo>, PlatformError> {
        Ok(self
            .deployments_for(project, false, 100, label)
            .await?
            .into_iter()
            .find(|info| info.sha == sha))
    }

    /// The attempt that deploys `sha` on production, joining one Noite
    /// already queued and triggering only when there is none. This is what
    /// keeps one production deployment per change: Noite coalesces a
    /// repeated trigger only while an attempt is in flight, so triggering
    /// again after the automatic deploy finished would queue a second
    /// build of the same sha and supersede the first.
    pub async fn ensure_production_deploy(
        &self,
        project: &ProjectRef,
        sha: &str,
        key: &str,
        label: &str,
    ) -> Result<DeploymentInfo, PlatformError> {
        if let Some(info) = self.production_attempt_for(project, sha, label).await? {
            return Ok(info);
        }
        self.trigger_deploy(project, sha, key, label).await
    }

    /// The newest deployment across production and preview targets, for
    /// callers that hold no deploy id (the `deploy_status` without one).
    /// `None` before the first deploy.
    pub async fn latest_deployment(
        &self,
        project: &ProjectRef,
        label: &str,
    ) -> Result<Option<DeploymentInfo>, PlatformError> {
        Ok(self
            .list_deployments(project, 1, label)
            .await?
            .into_iter()
            .next())
    }

    /// The tip of one server draft ref (`refs/drafts/<draft>`), or `None`
    /// when the draft is gone (never created, already promoted, or
    /// discarded out of band). Reads the tree and keeps only the sha.
    pub async fn draft_tip(
        &self,
        project: &ProjectRef,
        draft: &str,
        label: &str,
    ) -> Result<Option<String>, PlatformError> {
        let draft_ref = format!("refs/drafts/{draft}");
        Ok(self
            .fetch_tree(project, Some(&draft_ref), label)
            .await?
            .map(|(sha, _, _)| sha))
    }

    /// Create (idempotently) the preview target for `source_ref` — a
    /// branch or `refs/drafts/<id>` — queuing a deploy of the ref's
    /// current tip. Returns the target, its flat URL and the queued
    /// deployment to poll.
    pub async fn preview_create(
        &self,
        project: &ProjectRef,
        source_ref: &str,
        label: &str,
    ) -> Result<PreviewLaunch, PlatformError> {
        let id = Self::hosted_id(project)?.to_string();
        let grant = self.preview_grant(project, label).await?;
        let body = serde_json::json!({ "sourceRef": source_ref });
        let preview: NoitePreview = self
            .post_json(
                &format!("/api/v1/projects/{id}/previews"),
                &grant.bearer,
                &body,
            )
            .await?;
        Ok(PreviewLaunch {
            target_id: preview.target.id,
            url: preview.url,
            deploy_id: preview.deployment.id,
        })
    }

    /// Delete a preview target. A missing target reads as done (a retried
    /// discard, or one reclaimed out of band).
    pub async fn preview_delete(
        &self,
        project: &ProjectRef,
        target_id: &str,
        label: &str,
    ) -> Result<(), PlatformError> {
        let id = Self::hosted_id(project)?;
        let grant = self.preview_grant(project, label).await?;
        let url = format!(
            "{}/api/v1/projects/{id}/previews/{}",
            self.api_base,
            Self::encode(target_id)
        );
        let res = self
            .client
            .delete(&url)
            .bearer_auth(&grant.bearer)
            .send()
            .await
            .map_err(|err| PlatformError::Transport(trim_transport(&err)))?;
        match self.check(res).await {
            Ok(_) => Ok(()),
            Err(err) if err.is_not_found() => Ok(()),
            Err(err) => Err(err),
        }
    }

    /// Queue (or replay) one non-serving build of `source_ref` (a draft ref
    /// or sha). Never creates a preview target, host or port, and never
    /// moves `main`/the serving tip: this is the `check` build.
    pub async fn build_create(
        &self,
        project: &ProjectRef,
        source_ref: &str,
        key: &str,
        label: &str,
        script: Option<&str>,
    ) -> Result<NoiteBuild, PlatformError> {
        let id = Self::hosted_id(project)?.to_string();
        let grant = self.deploy_grant(project, label).await?;
        let mut body = serde_json::json!({ "ref": source_ref, "idempotencyKey": key });
        if let Some(script) = script {
            body["script"] = serde_json::json!(script);
        }
        self.post_json(
            &format!("/api/v1/projects/{id}/builds"),
            &grant.bearer,
            &body,
        )
        .await
    }

    /// One build's status. `project:deploy` per the approved contract.
    pub async fn build(
        &self,
        project: &ProjectRef,
        build_id: &str,
        label: &str,
    ) -> Result<NoiteBuild, PlatformError> {
        let id = Self::hosted_id(project)?;
        let grant = self.deploy_grant(project, label).await?;
        self.get_json(
            &format!("/api/v1/projects/{id}/builds/{}", Self::encode(build_id)),
            &[],
            &grant.bearer,
        )
        .await
    }

    /// One page of a build log from `offset` (the contract pages by byte
    /// offset and marks `eof`; `truncated` means the server capped it).
    pub async fn build_log(
        &self,
        project: &ProjectRef,
        build_id: &str,
        offset: u64,
        label: &str,
    ) -> Result<(String, bool, u64, bool), PlatformError> {
        let id = Self::hosted_id(project)?;
        let grant = self.deploy_grant(project, label).await?;
        let offset_s = offset.to_string();
        let page: NoiteBuildLog = self
            .get_json(
                &format!(
                    "/api/v1/projects/{id}/builds/{}/log",
                    Self::encode(build_id)
                ),
                &[("offset", offset_s.as_str())],
                &grant.bearer,
            )
            .await?;
        Ok((page.log, page.truncated, page.next_offset, page.eof))
    }

    /// Discard a draft ref without promoting it. A missing draft reads as
    /// done, like the preview delete above.
    pub async fn delete_draft(
        &self,
        project: &ProjectRef,
        draft: &str,
        label: &str,
    ) -> Result<(), PlatformError> {
        let id = Self::hosted_id(project)?;
        let grant = self.deploy_grant(project, label).await?;
        let url = format!(
            "{}/api/v1/projects/{id}/drafts/{}",
            self.api_base,
            Self::encode(draft)
        );
        let res = self
            .client
            .delete(&url)
            .bearer_auth(&grant.bearer)
            .send()
            .await
            .map_err(|err| PlatformError::Transport(trim_transport(&err)))?;
        match self.check(res).await {
            Ok(_) => Ok(()),
            Err(err) if err.is_not_found() => Ok(()),
            Err(err) => Err(err),
        }
    }
}

/// Accept any 2xx (create answers 201, replayed idempotent creates and
/// deletes their own codes); anything else becomes `Api` with Noite's
/// `{code, message}` body, truncated. The bearer is never in the URL or
/// the body, so it cannot leak here.
pub(crate) async fn check_ok(res: reqwest::Response) -> Result<reqwest::Response, PlatformError> {
    let status = res.status();
    if status.is_success() {
        return Ok(res);
    }
    // Capture the rate-limit ask before `json()` consumes the response.
    let retry_after = retry_after_secs(&res);
    let body = res.json::<serde_json::Value>().await.ok();
    let message = body
        .as_ref()
        .and_then(|body| {
            body.get("message")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| format!("request failed with {status}"));
    // A typed commits-family refusal maps onto the commit vocabulary from
    // `details`, never by matching the message: an unknown future `kind`
    // (or no `details` at all) falls through to the plain coded error.
    let details: Option<CommitErrorDetails> = body
        .as_ref()
        .and_then(|body| body.get("details"))
        .and_then(|details| serde_json::from_value(details.clone()).ok());
    if let Some(err) = typed_commit_error(details) {
        return Err(err);
    }
    // Refusals without `details` (caps, budgets, a promote refused without
    // moving the tip, idempotency and rollback conflicts) keep enough of
    // the message that the unmapped MCP error still names the path.
    let mut message = message.chars().take(8000).collect::<String>();
    if message.is_empty() {
        message = format!("request failed with {status}");
    }
    // A coded 409 is the caller's to retry: it surfaces as `Conflict` so
    // write paths map it onto a conflict instead of `internal`. Every
    // `tip_moved` carries `details` and mapped above; what lands here has
    // none.
    if status == reqwest::StatusCode::CONFLICT {
        if let Some(code) = body.as_ref().and_then(|body| {
            body.get("code")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        }) {
            return Err(PlatformError::Conflict { code, message });
        }
    }
    Err(PlatformError::Api {
        status: status.as_u16(),
        message,
        retry_after_secs: retry_after,
    })
}

/// Noite's `Retry-After` ask in seconds, when it sent a delta-seconds one.
/// HTTP-dates are not worth clock-skew math for a sweep pause; a missing or
/// unparsable value reads as no ask. Clamped so a rogue header cannot park
/// a sweep for an hour.
pub(crate) fn retry_after_secs(res: &reqwest::Response) -> Option<u64> {
    if res.status() != reqwest::StatusCode::TOO_MANY_REQUESTS {
        return None;
    }
    let raw = res.headers().get(reqwest::header::RETRY_AFTER)?;
    let secs: u64 = raw.to_str().ok()?.trim().parse().ok()?;
    Some(secs.clamp(1, 300))
}

/// Transport errors render long (URLs, timeouts); keep the first line.
pub(crate) fn trim_transport(err: &reqwest::Error) -> String {
    err.to_string()
        .lines()
        .next()
        .unwrap_or("request failed")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    use serde_json::Value;

    fn lock_test_key(project_id: &str) -> GrantKey {
        GrantKey {
            project_id: project_id.to_string(),
            scopes: vec!["project:read".to_string()],
            label: "test".to_string(),
        }
    }

    #[test]
    fn key_locks_prune_uncontended_entries_past_the_limit() {
        let mut locks: HashMap<GrantKey, Arc<tokio::sync::Mutex<()>>> = HashMap::new();
        for i in 0..KEY_LOCK_LIMIT {
            let key = lock_test_key(&format!("project-{i}"));
            drop(key_lock_for(&mut locks, &key));
        }
        assert_eq!(locks.len(), KEY_LOCK_LIMIT);

        // Kept alive outside the map: strong_count > 1, so it must survive.
        let held_key = lock_test_key("held");
        let held = key_lock_for(&mut locks, &held_key);
        // This insert pushes the map past the limit and prunes idle entries.
        let current_key = lock_test_key("current");
        drop(key_lock_for(&mut locks, &current_key));

        assert!(!locks.contains_key(&lock_test_key("project-0")));
        assert!(locks.contains_key(&held_key));
        assert_eq!(Arc::strong_count(&held), 2);
        assert!(locks.contains_key(&current_key));
    }

    #[test]
    fn debug_redacts_the_bearer() {
        let mut platform = NoitePlatform::for_tests("http://127.0.0.1:8080");
        platform.service_bearer = "outer-test-bearer-abcdef".to_string();
        let rendered = format!("{platform:?}");
        assert!(
            !rendered.contains("outer-test-bearer-abcdef"),
            "bearer leaked: {rendered}"
        );
        assert!(rendered.contains("127.0.0.1:8080"));
    }

    #[test]
    fn cache_reuses_a_fresh_grant_with_its_remaining_lifetime() {
        let mut cache = GrantCache::default();
        let key = GrantKey {
            project_id: "p1".to_string(),
            scopes: vec!["project:read".to_string()],
            label: "mcp:commit".to_string(),
        };
        assert!(cache.get(&key).is_none());
        cache.put(key.clone(), "bearer-1".to_string());
        let (bearer, remaining) = cache.get(&key).expect("fresh entry must hit");
        assert_eq!(bearer, "bearer-1");
        assert!(
            remaining <= Duration::from_secs(GRANT_TTL_SECS as u64) && !remaining.is_zero(),
            "remaining lifetime must be positive and within the TTL: {remaining:?}"
        );
        // A different label is a different budget line: no cross-talk.
        let other = GrantKey {
            label: "mcp:db".to_string(),
            ..key.clone()
        };
        assert!(other != key);
        assert!(cache.get(&other).is_none());
    }

    #[test]
    fn cache_misses_an_expired_grant() {
        let mut cache = GrantCache::default();
        let key = GrantKey {
            project_id: "p1".to_string(),
            scopes: vec!["project:read".to_string()],
            label: "mcp:commit".to_string(),
        };
        let past = Instant::now() - Duration::from_secs(GRANT_TTL_SECS as u64 + 1);
        cache.entries.insert(
            key.clone(),
            CachedGrant {
                bearer: "bearer-old".to_string(),
                minted_at: past,
                expires_at: past + Duration::from_secs(GRANT_TTL_SECS as u64),
            },
        );
        assert!(cache.get(&key).is_none(), "an expired entry must miss");
    }

    #[test]
    fn cache_misses_a_grant_inside_the_safety_margin() {
        // Regression: the server's expiry clock starts at mint, before the
        // response reaches this client, so a bearer handed out in its last
        // seconds can already be dead server-side (401 "Valid runner grant
        // required"). Inside the margin the cache must miss so the caller
        // remints; just outside it the entry still hits.
        let mut cache = GrantCache::default();
        let key = GrantKey {
            project_id: "p1".to_string(),
            scopes: vec!["project:read".to_string()],
            label: "alerts:error_spike".to_string(),
        };
        let soon = Instant::now() - Duration::from_secs(GRANT_TTL_SECS as u64 - 2);
        cache.entries.insert(
            key.clone(),
            CachedGrant {
                bearer: "bearer-near-death".to_string(),
                minted_at: soon,
                expires_at: soon + Duration::from_secs(GRANT_TTL_SECS as u64),
            },
        );
        assert!(
            cache.get(&key).is_none(),
            "an entry inside the safety margin must miss (remint, not 401)"
        );
        let later = Instant::now()
            - Duration::from_secs(GRANT_TTL_SECS as u64 - GRANT_CACHE_MARGIN_SECS - 30);
        cache.entries.insert(
            key.clone(),
            CachedGrant {
                bearer: "bearer-live".to_string(),
                minted_at: later,
                expires_at: later + Duration::from_secs(GRANT_TTL_SECS as u64),
            },
        );
        let (bearer, remaining) = cache
            .get(&key)
            .expect("an entry outside the safety margin must still hit");
        assert_eq!(bearer, "bearer-live");
        assert!(remaining > Duration::from_secs(GRANT_CACHE_MARGIN_SECS));
    }

    /// Every mint-test await sits under this: a stuck stub fails the test
    /// instead of hanging `cargo test --locked`.
    const TEST_TIMEOUT: Duration = Duration::from_secs(10);

    /// Stub `/api/v1/grants` server for the mint tests: counts every request it
    /// fully reads. When `hold` is set, each request first signals `arrived`
    /// and then parks on `release` before answering — the signal goes out
    /// *before* the wait, so the test's release can never fire while the
    /// stub is not yet waiting (no missed wakeup, no hang).
    async fn spawn_grant_stub(
        hold: Option<(
            tokio::sync::mpsc::UnboundedSender<()>,
            Arc<tokio::sync::Notify>,
        )>,
    ) -> (
        std::net::SocketAddr,
        Arc<std::sync::atomic::AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let requests = Arc::new(AtomicUsize::new(0));
        let serve_requests = requests.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let serve_requests = serve_requests.clone();
                let hold = hold.clone();
                tokio::spawn(async move {
                    // One request per connection (`connection: close` below):
                    // headers, then the body they name.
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
                    // Drain any body bytes past what the head read took.
                    let mut taken = head.len();
                    while taken < body_len {
                        let n = socket.read(&mut buf).await.unwrap();
                        if n == 0 {
                            return;
                        }
                        taken += n;
                    }
                    serve_requests.fetch_add(1, Ordering::SeqCst);
                    if let Some((arrived, release)) = hold {
                        let _ = arrived.send(());
                        release.notified().await;
                    }
                    let body = r#"{"bearer":"stub-bearer","grantId":"g-1","expiresAt":"2030-01-01T00:00:00Z"}"#;
                    let response = format!(
                        "HTTP/1.1 201 Created\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        (addr, requests, server)
    }

    /// Ten concurrent actions on one key mint exactly once: the stub counts
    /// the wire mints, and every action gets the one bearer.
    #[tokio::test]
    async fn concurrent_mints_singleflight_onto_one_wire_mint() {
        use std::sync::atomic::Ordering;

        let (addr, requests, server) = spawn_grant_stub(None).await;
        let platform = NoitePlatform::for_tests(&format!("http://{addr}"));
        let project = ProjectRef {
            app_id: String::new(),
            slug: "groceries".to_string(),
            noite_project_id: Some("p-1".to_string()),
        };
        let mut tasks = Vec::new();
        for _ in 0..10 {
            let backend = platform.clone();
            let owned = project.clone();
            tasks.push(tokio::spawn(async move {
                backend
                    .mint_grant(&owned, &["project:read"], "mcp:commit")
                    .await
            }));
        }
        for task in tasks {
            let grant = tokio::time::timeout(TEST_TIMEOUT, task)
                .await
                .expect("a minter must finish")
                .expect("a minter must not panic")
                .expect("mint must succeed");
            assert_eq!(grant.bearer, "stub-bearer");
        }
        assert_eq!(
            requests.load(Ordering::SeqCst),
            1,
            "ten concurrent actions must share one wire mint"
        );
        server.abort();
    }

    #[test]
    fn new_refuses_a_grant_file_holding_json() {
        // Fail-before: the raw `grant create` output is JSON, not the
        // bearer. Booting with it would 401 every Noite call.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("noite-grant");
        std::fs::write(&path, "{\"bearer\":\"abc\",\"grantId\":\"g-1\"}").unwrap();
        let cfg = crate::config::NoiteConfig {
            api_base: "http://127.0.0.1:8080".to_string(),
            grant_file: path,
            object_endpoint: None,
            cname_target: None,
            edge_base: None,
            edge_trusted_uid: None,
            edge_socket: None,
        };
        let err = NoitePlatform::new(&cfg).unwrap_err();
        assert!(
            format!("{err:#}").contains("holds JSON"),
            "must point at the bearer extraction: {err:#}"
        );
    }

    /// A cache hit on key B returns while key A's mint is still blocked on
    /// the wire: the mint lock is per key, not one global mint lock.
    #[tokio::test]
    async fn cache_hit_does_not_wait_on_another_keys_mint() {
        use std::sync::atomic::Ordering;

        let (arrived_tx, mut arrived_rx) = tokio::sync::mpsc::unbounded_channel();
        let release = Arc::new(tokio::sync::Notify::new());
        let (addr, requests, server) = spawn_grant_stub(Some((arrived_tx, release.clone()))).await;
        let platform = NoitePlatform::for_tests(&format!("http://{addr}"));
        // Seed key B straight into the cache: a hit that must never dial.
        let key_b = GrantKey {
            project_id: "p-b".to_string(),
            scopes: vec!["project:read".to_string()],
            label: "mcp:commit".to_string(),
        };
        platform
            .grants
            .lock()
            .await
            .put(key_b, "bearer-b".to_string());
        let project_a = ProjectRef {
            app_id: String::new(),
            slug: "groceries".to_string(),
            noite_project_id: Some("p-a".to_string()),
        };
        let project_b = ProjectRef {
            app_id: String::new(),
            slug: "bakery".to_string(),
            noite_project_id: Some("p-b".to_string()),
        };
        let minter = platform.clone();
        let mint_a = tokio::spawn(async move {
            minter
                .mint_grant(&project_a, &["project:read"], "mcp:commit")
                .await
        });
        // Rendezvous: the stub signals after reading A's request, before it
        // parks on the gate — A's mint is provably in flight.
        tokio::time::timeout(TEST_TIMEOUT, arrived_rx.recv())
            .await
            .expect("key A's mint must reach the stub")
            .expect("the stub must signal the arrival");
        // Key B hits the cache while A's mint is still blocked.
        let hit = tokio::time::timeout(
            TEST_TIMEOUT,
            platform.mint_grant(&project_b, &["project:read"], "mcp:commit"),
        )
        .await
        .expect("key B must not wait on key A's mint")
        .expect("cached hit must succeed");
        assert_eq!(hit.bearer, "bearer-b");
        // Open the gate: A's mint completes with exactly one wire mint.
        release.notify_waiters();
        let grant_a = tokio::time::timeout(TEST_TIMEOUT, mint_a)
            .await
            .expect("key A's mint must finish")
            .expect("key A's mint must not panic")
            .expect("mint must succeed");
        assert_eq!(grant_a.bearer, "stub-bearer");
        assert_eq!(
            requests.load(Ordering::SeqCst),
            1,
            "only key A minted on the wire"
        );
        server.abort();
    }

    /// Aborting a minter mid-mint frees the key: the guard drops with the
    /// task, so the next caller mints instead of hanging on a dead owner.
    #[tokio::test]
    async fn aborted_mint_does_not_wedge_the_key() {
        use std::sync::atomic::Ordering;

        let (arrived_tx, mut arrived_rx) = tokio::sync::mpsc::unbounded_channel();
        let release = Arc::new(tokio::sync::Notify::new());
        let (addr, requests, server) = spawn_grant_stub(Some((arrived_tx, release.clone()))).await;
        let platform = NoitePlatform::for_tests(&format!("http://{addr}"));
        let project = ProjectRef {
            app_id: String::new(),
            slug: "groceries".to_string(),
            noite_project_id: Some("p-1".to_string()),
        };
        // Park the first mint on the stub gate, then cancel it.
        let minter = platform.clone();
        let owned = project.clone();
        let mint_a = tokio::spawn(async move {
            minter
                .mint_grant(&owned, &["project:read"], "mcp:commit")
                .await
        });
        tokio::time::timeout(TEST_TIMEOUT, arrived_rx.recv())
            .await
            .expect("the first mint must reach the stub")
            .expect("the stub must signal the arrival");
        mint_a.abort();
        let outcome = tokio::time::timeout(TEST_TIMEOUT, mint_a)
            .await
            .expect("the abort must take effect");
        assert!(outcome.is_err(), "the first mint must die with the abort");
        // The next caller on the same key mints on the wire and succeeds.
        let retry = tokio::spawn(async move {
            platform
                .mint_grant(&project, &["project:read"], "mcp:commit")
                .await
        });
        tokio::time::timeout(TEST_TIMEOUT, arrived_rx.recv())
            .await
            .expect("the retry must reach the stub")
            .expect("the stub must signal the arrival");
        release.notify_waiters();
        let grant = tokio::time::timeout(TEST_TIMEOUT, retry)
            .await
            .expect("the retry must finish")
            .expect("the retry must not panic")
            .expect("the retry mint must succeed");
        assert_eq!(grant.bearer, "stub-bearer");
        assert_eq!(
            requests.load(Ordering::SeqCst),
            2,
            "the abort plus the retry is two wire mints, never a wedged key"
        );
        server.abort();
    }

    #[test]
    fn read_dtos_match_noites_camel_case_shapes() {
        // Fixtures mirror `host/source.rs` + `farol_commits.rs` field for
        // field: a rename on either side breaks these before it breaks a
        // probe run.
        let tree: NoiteTree = serde_json::from_str(
            r#"{"sha":"abc","files":[{"path":"a.ts","size":3,"sha":"b1","mode":"100644","lines":2}],"truncated":false}"#,
        )
        .expect("tree shape");
        assert_eq!(tree.files.len(), 1);
        assert_eq!(tree.files[0].lines, Some(2));
        let legacy_tree: NoiteTree = serde_json::from_str(
            r#"{"sha":"abc","files":[{"path":"a.ts","size":3,"sha":"b1","mode":"100644"}],"truncated":false}"#,
        )
        .expect("older-pin tree shape");
        assert_eq!(legacy_tree.files[0].lines, None);
        let blob: NoiteBlob = serde_json::from_str(
            r#"{"sha":"abc","path":"a.ts","blob":"b1","size":3,"truncated":false,"binary":false,"text":"hi\n"}"#,
        )
        .expect("blob shape");
        assert!(!blob.binary && !blob.truncated);
        let search: NoiteSearch = serde_json::from_str(
            r#"{"ref":"main","sha":"abc","matches":[{"path":"a.ts","line":2,"text":"hi","context":false}],"truncated":false}"#,
        )
        .expect("search shape");
        assert_eq!(search.matches.len(), 1);
        let log: NoiteLog = serde_json::from_str(
            r#"{"commits":[{"sha":"abc","parents":[],"authorName":"a","authorEmail":"a@x","authoredAt":1,"committerName":"a","committedAt":1,"subject":"s","body":"why"}],"nextSkip":null}"#,
        )
        .expect("log shape");
        assert!(log.next_skip.is_none());
        assert_eq!(log.commits[0].body, "why");
        let legacy_log: NoiteLog = serde_json::from_str(
            r#"{"commits":[{"sha":"abc","parents":[],"authorName":"a","authorEmail":"a@x","authoredAt":1,"subject":"s"}],"nextSkip":null}"#,
        )
        .expect("older-pin log shape");
        assert!(legacy_log.commits[0].body.is_empty());
        let detail: NoiteCommitDetail = serde_json::from_str(
            r#"{"commit":{"sha":"abc","parents":[],"authorName":"a","authorEmail":"a@x","authoredAt":1,"committerName":"a","committedAt":1,"subject":"s","body":"why"},"body":"detail","files":[{"path":"a.ts","oldPath":null,"additions":1,"deletions":0,"status":"added"}],"patch":"p","truncated":false}"#,
        )
        .expect("detail shape");
        assert_eq!(detail.files.len(), 1);
        assert_eq!(detail.commit.body, "why");
        let compare: NoiteCompare = serde_json::from_str(
            r#"{"base":"main","head":"x","baseSha":"a","headSha":"b","ahead":1,"behind":0,"commits":[],"files":[],"mergeBase":null,"patch":"","truncated":false,"mergeable":true,"conflicts":[]}"#,
        )
        .expect("compare shape");
        assert_eq!(compare.base_sha, "a");
        let archive: NoiteArchive = serde_json::from_str(
            r#"{"sha":"abc","sizeBytes":10,"url":"https://x/y.zip","expiresAt":"2030-01-01T00:00:00Z"}"#,
        )
        .expect("archive shape");
        assert_eq!(archive.size_bytes, 10);
    }

    #[test]
    fn status_letters_cover_noites_status_words() {
        for (word, letter) in [
            ("added", 'A'),
            ("modified", 'M'),
            ("deleted", 'D'),
            ("renamed", 'R'),
            ("whatever", 'M'),
        ] {
            assert_eq!(status_letter(word), letter, "{word}");
        }
        // Null counts are binary files with no line counts.
        let binary = changed_file(NoiteFileStat {
            path: "a.png".to_string(),
            status: "added".to_string(),
            additions: None,
            deletions: None,
        });
        assert!(binary.binary);
        assert_eq!((binary.added, binary.removed), (0, 0));
        let text = changed_file(NoiteFileStat {
            path: "a.ts".to_string(),
            status: "modified".to_string(),
            additions: Some(3),
            deletions: Some(1),
        });
        assert!(!text.binary);
        assert_eq!((text.added, text.removed), (3, 1));
    }

    #[test]
    fn context_folds_into_before_and_after() {
        let hit = |path: &str, line: u64, text: &str, context: bool| NoiteMatch {
            path: path.to_string(),
            line,
            text: text.to_string(),
            context,
        };
        let hits = fold_context(
            vec![
                hit("a.ts", 1, "use x", true),
                hit("a.ts", 2, "x()", false),
                hit("a.ts", 3, "done", true),
                hit("b.ts", 9, "x = 1", false),
                hit("b.ts", 10, "tail", true),
            ],
            1,
        );
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].before, vec!["use x".to_string()]);
        assert_eq!(hits[0].after, vec!["done".to_string()]);
        assert!(hits[1].before.is_empty());
        assert_eq!(hits[1].after, vec!["tail".to_string()]);
        // Context with no real match is dropped, never a phantom hit.
        assert!(fold_context(vec![hit("a.ts", 1, "x", true)], 1).is_empty());
    }

    #[test]
    fn distant_matches_keep_only_their_own_window() {
        // Matches at lines 10 and 20 with radius 1: the lines between them
        // belong to neither window, and neither match steals the other's.
        let hit = |line: u64, text: &str, context: bool| NoiteMatch {
            path: "context.txt".to_string(),
            line,
            text: text.to_string(),
            context,
        };
        let hits = fold_context(
            vec![
                hit(9, "filler 9", true),
                hit(10, "needle ten", false),
                hit(11, "filler 11", true),
                hit(19, "filler 19", true),
                hit(20, "needle twenty", false),
                hit(21, "filler 21", true),
            ],
            1,
        );
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].before, vec!["filler 9".to_string()]);
        assert_eq!(hits[0].after, vec!["filler 11".to_string()]);
        assert_eq!(hits[1].before, vec!["filler 19".to_string()]);
        assert_eq!(hits[1].after, vec!["filler 21".to_string()]);
    }

    #[test]
    fn overlap_lines_land_on_both_sides() {
        // Matches at lines 10 and 12 with radius 1: line 11 is after the
        // first and before the second, like the native reader attaches it.
        let hit = |line: u64, text: &str, context: bool| NoiteMatch {
            path: "a.ts".to_string(),
            line,
            text: text.to_string(),
            context,
        };
        let hits = fold_context(
            vec![
                hit(9, "nine", true),
                hit(10, "ten", false),
                hit(11, "eleven", true),
                hit(12, "twelve", false),
                hit(13, "thirteen", true),
            ],
            1,
        );
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].before, vec!["nine".to_string()]);
        assert_eq!(hits[0].after, vec!["eleven".to_string()]);
        assert_eq!(hits[1].before, vec!["eleven".to_string()]);
        assert_eq!(hits[1].after, vec!["thirteen".to_string()]);
    }

    #[test]
    fn adjacent_matches_borrow_each_other() {
        // `needle one\nneedle two\n` with radius 1: each match line is the
        // other's context, exactly as the native blob read attaches it.
        let hit = |line: u64, text: &str, context: bool| NoiteMatch {
            path: "a.ts".to_string(),
            line,
            text: text.to_string(),
            context,
        };
        let hits = fold_context(
            vec![
                hit(9, "nine", true),
                hit(10, "needle one", false),
                hit(11, "needle two", false),
                hit(12, "twelve", true),
            ],
            1,
        );
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].before, vec!["nine".to_string()]);
        assert_eq!(hits[0].after, vec!["needle two".to_string()]);
        assert_eq!(hits[1].before, vec!["needle one".to_string()]);
        assert_eq!(hits[1].after, vec!["twelve".to_string()]);
    }

    /// Path-routed JSON stub: records every request line, answers by path
    /// prefix (query ignored), 404s the rest. The grant route mints the
    /// stub bearer so cached-grant paths work unchanged.
    async fn spawn_route_stub(
        routes: Vec<(String, u16, String)>,
    ) -> (
        std::net::SocketAddr,
        Arc<tokio::sync::Mutex<Vec<String>>>,
        tokio::task::JoinHandle<()>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let seen: Arc<tokio::sync::Mutex<Vec<String>>> =
            Arc::new(tokio::sync::Mutex::new(Vec::new()));
        // The probe reads through this clone; the server task moves `seen`.
        let recorded = seen.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let routes = routes.clone();
                let seen = seen.clone();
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
                    let request_line = String::from_utf8_lossy(&head)
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .to_string();
                    seen.lock().await.push(request_line.clone());
                    let target = request_line
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or_default()
                        .to_string();
                    let method = request_line.split_whitespace().next().unwrap_or_default();
                    let path = target.split('?').next().unwrap_or_default().to_string();
                    let method_path = format!("{method} {path}");
                    let (status, body) = routes
                        .iter()
                        .find(|(prefix, _, _)| method_path.starts_with(prefix.as_str()))
                        .map(|(_, status, body)| (*status, body.clone()))
                        .unwrap_or((404, r#"{"message":"no stub route"}"#.to_string()));
                    let reason = match status {
                        200 => "OK",
                        201 => "Created",
                        _ => "Error",
                    };
                    let response = format!(
                        "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        (addr, recorded, server)
    }

    /// The write-path list/tip/rollback shapes against the stub: the list
    /// maps attempts onto the Outer vocabulary, the draft tip reads the
    /// draft ref's tree, and the rollback's deployment rides on the
    /// attempt `id` (fail-before: the first cut decoded `deployId` and
    /// lost the deploy to poll).
    #[tokio::test]
    async fn write_paths_hit_the_documented_shapes() {
        let sha = "a".repeat(40);
        let attempt = format!(
            r#"{{"id":"dep-1","sha":"{sha}","status":"serving","createdAt":"2026-01-01T00:00:00Z","updatedAt":"2026-01-01T00:00:00Z"}}"#
        );
        let tree = format!(r#"{{"sha":"{sha}","files":[],"truncated":false}}"#);
        let (addr, seen, server) = spawn_route_stub(vec![
            (
                "POST /api/v1/grants".to_string(),
                200,
                r#"{"bearer":"stub-bearer"}"#.to_string(),
            ),
            (
                "GET /api/v1/projects/p-1/deployments".to_string(),
                200,
                format!(r#"{{"deployments":[{attempt}]}}"#),
            ),
            ("GET /api/v1/projects/p-1/tree".to_string(), 200, tree),
            (
                "POST /api/v1/projects/p-1/rollback".to_string(),
                200,
                format!(r#"{{"sha":"{sha}","id":"dep-9"}}"#),
            ),
        ])
        .await;
        let platform = NoitePlatform::for_tests(&format!("http://{addr}"));
        let project = ProjectRef {
            app_id: "app-1".to_string(),
            slug: "groceries".to_string(),
            noite_project_id: Some("p-1".to_string()),
        };
        let listed = tokio::time::timeout(
            TEST_TIMEOUT,
            platform.list_deployments(&project, 100, "mcp:test"),
        )
        .await
        .expect("list must finish")
        .expect("list must succeed");
        assert_eq!(listed.len(), 1, "the stub serves one attempt");
        assert_eq!(listed[0].deploy_id, "dep-1");
        assert_eq!(listed[0].sha, sha);
        assert_eq!(listed[0].status, "success", "serving maps to success");
        let tip =
            tokio::time::timeout(TEST_TIMEOUT, platform.draft_tip(&project, "d1", "mcp:test"))
                .await
                .expect("tip must finish")
                .expect("tip must succeed");
        assert_eq!(tip.as_deref(), Some(sha.as_str()));
        let restored = tokio::time::timeout(
            TEST_TIMEOUT,
            crate::platform::Platform::rollback(&platform, &project, &sha, "t", "t@e", "mcp:test"),
        )
        .await
        .expect("rollback must finish")
        .expect("rollback must succeed");
        assert_eq!(restored.sha, sha);
        assert_eq!(
            restored.deploy_id.as_deref(),
            Some("dep-9"),
            "the rollback deployment rides on the attempt id"
        );
        let seen = seen.lock().await.join("\n");
        for route in [
            "GET /api/v1/projects/p-1/deployments?limit=100 ",
            "GET /api/v1/projects/p-1/tree?ref=refs%2Fdrafts%2Fd1 ",
            "POST /api/v1/projects/p-1/rollback ",
        ] {
            assert!(seen.contains(route), "stub never saw {route}:\n{seen}");
        }
        server.abort();
    }

    /// A deploy asked for after Noite already queued or finished one for the
    /// same sha must join that attempt: a bare repeat trigger only coalesces
    /// while an attempt is in flight, so it would queue a second build once
    /// the automatic deploy finished. The filter is production-only, so a
    /// preview attempt for the same sha is never joined, and a missing
    /// production attempt still triggers.
    #[tokio::test]
    async fn deploys_join_a_finished_production_attempt_instead_of_triggering() {
        let sha = "b".repeat(40);
        let other = "c".repeat(40);
        let attempt = |id: &str, sha: &str, source: &str, status: &str| {
            format!(
                r#"{{"id":"{id}","sha":"{sha}","sourceRef":"{source}","status":"{status}","createdAt":"2026-01-01T00:00:00Z","updatedAt":"2026-01-01T00:00:00Z"}}"#
            )
        };
        let page = format!(
            r#"{{"deployments":[{},{},{}]}}"#,
            attempt("preview-1", &sha, "refs/heads/preview", "serving"),
            attempt("dep-old", &other, "production", "serving"),
            attempt("dep-joined", &sha, "production", "serving"),
        );
        let (addr, seen, server) = spawn_route_stub(vec![
            (
                "POST /api/v1/grants".to_string(),
                200,
                r#"{"bearer":"stub-bearer"}"#.to_string(),
            ),
            (
                "GET /api/v1/projects/p-1/deployments".to_string(),
                200,
                page.clone(),
            ),
            (
                "POST /api/v1/projects/p-1/deployments".to_string(),
                200,
                attempt("dep-new", &sha, "production", "queued"),
            ),
        ])
        .await;
        let platform = NoitePlatform::for_tests(&format!("http://{addr}"));
        let project = ProjectRef {
            app_id: "app-1".to_string(),
            slug: "groceries".to_string(),
            noite_project_id: Some("p-1".to_string()),
        };
        let joined = tokio::time::timeout(
            TEST_TIMEOUT,
            platform.ensure_production_deploy(&project, &sha, "key-1", "mcp:test"),
        )
        .await
        .expect("ensure must finish")
        .expect("ensure must succeed");
        assert_eq!(
            joined.deploy_id, "dep-joined",
            "the finished production attempt must be joined, not redeployed"
        );
        let seen_log = seen.lock().await.join("\n");
        assert!(
            !seen_log.contains("POST /api/v1/projects/p-1/deployments "),
            "a joined deploy must not trigger: {seen_log}"
        );

        // No production attempt for this sha: ensure triggers one.
        let missing = "d".repeat(40);
        let triggered = tokio::time::timeout(
            TEST_TIMEOUT,
            platform.ensure_production_deploy(&project, &missing, "key-2", "mcp:test"),
        )
        .await
        .expect("ensure must finish")
        .expect("ensure must trigger");
        assert_eq!(triggered.deploy_id, "dep-new");
        let seen_log = seen.lock().await.join("\n");
        assert!(
            seen_log.contains("POST /api/v1/projects/p-1/deployments "),
            "a sha with no attempt must trigger one: {seen_log}"
        );
        server.abort();
    }

    #[test]
    fn build_dtos_match_the_approved_contract() {
        let build: NoiteBuild = serde_json::from_str(
            r#"{"id":"b1","projectId":"p1","ref":"refs/drafts/d-1","sha":"aa","status":"failed","error":"boom","logTruncated":true,"script":{"name":"verify","status":"passed"},"createdAt":"t0","updatedAt":"t1"}"#,
        )
        .expect("build shape");
        assert_eq!(build.id, "b1");
        assert_eq!(build.status, "failed");
        assert_eq!(build.error.as_deref(), Some("boom"));
        assert!(build.log_truncated);
        assert_eq!(
            build
                .script
                .as_ref()
                .map(|s| (s.name.as_str(), s.status.as_str())),
            Some(("verify", "passed"))
        );
        let bare: NoiteBuild = serde_json::from_str(r#"{"id":"b2","sha":"bb","status":"success"}"#)
            .expect("older receipt without script");
        assert!(bare.script.is_none(), "older pins omit the script object");
        let page: NoiteBuildLog = serde_json::from_str(
            r#"{"buildId":"b1","status":"running","log":"one\n","truncated":false,"offset":0,"nextOffset":4,"eof":false}"#,
        )
        .expect("log page shape");
        assert_eq!(page.next_offset, 4);
        assert!(!page.eof && !page.truncated);
        assert_eq!(page.log, "one\n");
    }

    #[test]
    fn rollback_without_an_attempt_id_decodes_to_none() {
        let parsed: NoiteRollback =
            serde_json::from_str(r#"{"sha":"abc"}"#).expect("legacy rollback shape");
        assert_eq!(parsed.sha, "abc");
        assert_eq!(parsed.deploy_id, None);
    }

    #[test]
    fn draft_and_preview_ids_are_stable_distinct_and_within_cap() {
        let draft = NoitePlatform::draft_id_for("app-123", "account-456");
        assert_eq!(
            draft,
            NoitePlatform::draft_id_for("app-123", "account-456"),
            "the same pair must address the same draft ref"
        );
        let preview = NoitePlatform::preview_draft_id_for("app-123", "account-456");
        assert_ne!(draft, preview, "a preview must not promote a stage draft");
        for id in [&draft, &preview] {
            assert!(id.len() <= 64, "{id} exceeds Noite's 64-char draft id");
            assert!(id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-'));
        }
        assert!(draft.starts_with("d-") && preview.starts_with("p-"));
    }

    async fn stub_commit(base: &str, body: Value) -> String {
        let res = reqwest::Client::new()
            .post(format!("{base}/api/v1/projects/p-1/commits"))
            .json(&body)
            .send()
            .await
            .expect("stub commit failed to send");
        assert!(res.status().is_success(), "stub commit refused");
        res.json::<Value>()
            .await
            .expect("stub commit body")
            .get("sha")
            .and_then(Value::as_str)
            .expect("stub commit sha")
            .to_string()
    }

    fn stub_project() -> ProjectRef {
        ProjectRef {
            app_id: "app-1".to_string(),
            slug: "stub".to_string(),
            noite_project_id: Some("p-1".to_string()),
        }
    }

    #[tokio::test]
    async fn history_and_detail_join_the_commit_body() {
        let stub = crate::platform::noite_stub::spawn().await;
        let platform = NoitePlatform::for_tests(&stub.base);
        let project = stub_project();
        let first = stub_commit(
            &stub.base,
            serde_json::json!({
                "message": "initial\n\nwhy it started",
                "puts": [{"path": "a.ts", "content": "a\n"}],
            }),
        )
        .await;
        let second = stub_commit(
            &stub.base,
            serde_json::json!({
                "message": "follow up",
                "puts": [{"path": "b.ts", "content": "b\n"}],
            }),
        )
        .await;
        let page = platform
            .history(&project, None, None, 0, 50, "test:read")
            .await
            .expect("history");
        assert_eq!(page.commits[0].message, "follow up");
        assert_eq!(page.commits[1].message, "initial\n\nwhy it started");
        let detail = platform
            .commit_detail(&project, &first, &[], "test:read")
            .await
            .expect("detail");
        assert_eq!(detail.commit.message, "initial\n\nwhy it started");
        let simple = platform
            .commit_detail(&project, &second, &[], "test:read")
            .await
            .expect("simple detail");
        assert_eq!(simple.commit.message, "follow up");
    }

    #[tokio::test]
    async fn read_tree_requests_and_decodes_line_counts() {
        let stub = crate::platform::noite_stub::spawn().await;
        let platform = NoitePlatform::for_tests(&stub.base);
        let project = stub_project();
        stub_commit(
            &stub.base,
            serde_json::json!({
                "message": "files",
                "puts": [
                    {"path": "two.txt", "content": "one\ntwo"},
                    {"path": "empty.txt", "content": ""},
                    {"path": "bin.dat", "content": "a\u{0}b\n"},
                ],
            }),
        )
        .await;
        // Stub parity: without the flag every entry reports a null count.
        let raw: Value = reqwest::Client::new()
            .get(format!("{}/api/v1/projects/p-1/tree", stub.base))
            .send()
            .await
            .expect("raw tree send")
            .json()
            .await
            .expect("raw tree body");
        for entry in raw["files"].as_array().expect("raw files") {
            assert!(entry["lines"].is_null(), "lines without flag: {entry}");
        }
        // The platform asks `lines=true`, so text files carry counts and
        // binary files stay null. Oversized budgets are the server's job
        // (covered live); the double counts every text file.
        let tree = platform
            .read_tree(&project, None, None, "test:read")
            .await
            .expect("read_tree");
        let lines = |path: &str| {
            tree.files
                .iter()
                .find(|f| f.path == path)
                .unwrap_or_else(|| panic!("{path} missing"))
                .lines
        };
        assert_eq!(lines("two.txt"), Some(2));
        assert_eq!(lines("empty.txt"), Some(0));
        assert_eq!(lines("bin.dat"), None);
    }

    #[tokio::test]
    async fn diff_sends_two_dot_mode_to_the_stub() {
        let stub = crate::platform::noite_stub::spawn().await;
        let platform = NoitePlatform::for_tests(&stub.base);
        let project = stub_project();
        let base = stub_commit(
            &stub.base,
            serde_json::json!({
                "message": "base",
                "puts": [{"path": "a.ts", "content": "a\n"}],
            }),
        )
        .await;
        // A draft forks from `base`, then main advances independently.
        stub_commit(
            &stub.base,
            serde_json::json!({
                "message": "draft",
                "mode": "draft",
                "draft": "dx",
                "parent": base,
                "puts": [{"path": "x.ts", "content": "x\n"}],
            }),
        )
        .await;
        stub_commit(
            &stub.base,
            serde_json::json!({
                "message": "main move",
                "parent": base,
                "puts": [{"path": "b.ts", "content": "b\n"}],
            }),
        )
        .await;
        // Outer's platform call must request two-dot: the literal diff shows
        // main's added file as deleted alongside the draft's addition.
        // Merge-base semantics live on the server (covered live), so the
        // reply is scripted and the test asserts the request mode.
        stub.state
            .script(
                "GET",
                "diff",
                200,
                serde_json::json!({
                    "baseSha": "stub-base",
                    "headSha": "stub-head",
                    "files": [
                        {"path": "b.ts", "status": "deleted", "additions": 0, "deletions": 1},
                        {"path": "x.ts", "status": "added", "additions": 1, "deletions": 0},
                    ],
                    "patch": "",
                }),
            )
            .await;
        let compared = platform
            .diff(&project, "main", "refs/drafts/dx", "test:read")
            .await
            .expect("diff");
        let mut files: Vec<(String, char)> = compared
            .files
            .into_iter()
            .map(|f| (f.path, f.status))
            .collect();
        files.sort();
        assert_eq!(
            files,
            vec![("b.ts".to_string(), 'D'), ("x.ts".to_string(), 'A')]
        );
        assert!(
            stub.state
                .diff_queries()
                .await
                .iter()
                .any(|q| q.contains("two-dot")),
            "the adapter must ask two-dot mode"
        );
    }

    /// The adapter's archive call mints `project:read` (fail-before: it
    /// minted `project:deploy`). Scope refusal itself is the server's job
    /// (covered live); the thin double answers every grant.
    #[tokio::test]
    async fn archive_mints_read_scope() {
        let stub = crate::platform::noite_stub::spawn().await;
        let platform = NoitePlatform::for_tests(&stub.base);
        let project = stub_project();
        let sha = stub_commit(
            &stub.base,
            serde_json::json!({
                "message": "seed",
                "puts": [{"path": "a.ts", "content": "a\n"}],
            }),
        )
        .await;

        let info = platform
            .archive(&project, None, "test:archive")
            .await
            .expect("archive with the read-scoped grant");
        assert_eq!(info.sha, sha, "archive must pin the tip");
        let grants = stub.state.minted_grants().await;
        assert!(
            grants.iter().any(|grant| grant.project_id == "p-1"
                && grant.scopes == vec!["project:read".to_string()]),
            "archive must mint project:read: {grants:?}"
        );
    }

    #[tokio::test]
    async fn instance_email_posts_the_noite_body_and_returns_its_id() {
        let stub = crate::platform::noite_stub::spawn().await;
        let platform = NoitePlatform::for_tests(&stub.base);
        let sent = platform
            .send_instance_email(&InstanceEmail {
                from_name: "Outer".to_string(),
                from_address: "hello@outer.now".to_string(),
                to: "ana@example.com".to_string(),
                subject: "Your Outer sign-in code is 123456".to_string(),
                text: "Your Outer sign-in code is 123456.".to_string(),
                headers: vec![("X-Outer-App".to_string(), "shop".to_string())],
            })
            .await
            .expect("stub instance mail");
        assert_eq!(sent.message_id, "stub-email-1");
        let bodies = stub.state.sent_emails().await;
        assert_eq!(bodies.len(), 1);
        assert_eq!(
            bodies[0],
            serde_json::json!({
                "from": { "name": "Outer", "address": "hello@outer.now" },
                "to": "ana@example.com",
                "subject": "Your Outer sign-in code is 123456",
                "text": "Your Outer sign-in code is 123456.",
                "headers": { "X-Outer-App": "shop" },
            }),
            "the client posts Noite's wire shape: {bodies:?}"
        );
    }

    /// Five tasks against a burst-2 commit bucket: at most two hold the
    /// critical section at once, no matter the scheduling. The refill
    /// (2/s) keeps the test to ~1.5 s; the 100 ms holds need a >400 ms
    /// scheduling stall to overlap a third task, so the bound is stable.
    /// All five draw from one project's bucket: per-project keys still
    /// bound same-project concurrency.
    #[tokio::test]
    async fn send_gate_burst_bounds_concurrent_callers() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let gate = Arc::new(NoiteSendGate::with_budget(2, 2.0));
        let live = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..5 {
            let (gate, live, peak) = (gate.clone(), live.clone(), peak.clone());
            handles.push(tokio::spawn(async move {
                gate.acquire(Some(GateKey::commits("p"))).await;
                let n = live.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(n, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(100)).await;
                live.fetch_sub(1, Ordering::SeqCst);
            }));
        }
        for handle in handles {
            handle.await.unwrap();
        }
        assert_eq!(peak.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn gate_class_classify_pins_gated_shapes() {
        use GateClass::*;
        let post = reqwest::Method::POST;
        let get = reqwest::Method::GET;
        // The mirrored gates: POST only. The mint path classifies
        // nothing: its project rides in the body, so the mint call passes
        // its key explicitly.
        assert_eq!(GateClass::classify(&post, "/api/v1/grants"), None);
        assert_eq!(
            GateClass::classify(&post, "/api/v1/projects/p-1/commits"),
            Some(Commits)
        );
        assert_eq!(
            GateClass::classify(&post, "/api/v1/projects/p-1/archives"),
            Some(Commits)
        );
        assert_eq!(
            GateClass::classify(&post, "/api/v1/projects/p-1/builds"),
            Some(Builds)
        );
        // The route names the project; grants classify nothing by path.
        assert_eq!(GateClass::route(&post, "/api/v1/grants"), None);
        assert_eq!(
            GateClass::route(&post, "/api/v1/projects/p-1/commits"),
            Some(GateKey::commits("p-1"))
        );
        assert_eq!(
            GateClass::route(&post, "/api/v1/projects/p-1/archives"),
            Some(GateKey::commits("p-1"))
        );
        assert_eq!(
            GateClass::route(&post, "/api/v1/projects/p-1/builds"),
            Some(GateKey::builds("p-1"))
        );
        assert_eq!(GateClass::route(&get, "/api/v1/grants"), None);
        // A future GET twin on any gated shape stays ungated.
        for twin in [
            "/api/v1/grants",
            "/api/v1/projects/p-1/commits",
            "/api/v1/projects/p-1/archives",
            "/api/v1/projects/p-1/builds",
        ] {
            assert_eq!(GateClass::classify(&get, twin), None, "GET {twin}");
        }
        // Reads and everything else pass straight through — including the
        // commit-detail GET, which shares the commits prefix but carries
        // the sha segment.
        for open in [
            "/api/v1/projects",
            "/api/v1/projects/p-1",
            "/api/v1/projects/p-1/tree",
            "/api/v1/projects/p-1/files/a.ts",
            "/api/v1/projects/p-1/search",
            "/api/v1/projects/p-1/history",
            "/api/v1/projects/p-1/commits/abc123",
            "/api/v1/projects/p-1/previews/t-1",
            "/api/v1/projects/p-1/errors",
            "/api/v1/projects/p-1/state",
            "/api/v1/ready",
            "/ready",
            "/api/v1/grants/extra",
        ] {
            assert_eq!(GateClass::classify(&post, open), None, "{open}");
            assert_eq!(GateClass::classify(&get, open), None, "{open}");
        }
    }

    /// A drained commit bucket never delays reads — or other projects:
    /// ungated traffic skips the class budgets entirely, other classes
    /// keep their own, and commits to project B never wait on project A's
    /// spent bucket. Blocking is asserted with timeouts (deterministic: a
    /// blocked acquire cannot complete, however slow CI is); the instant
    /// ones are bounded generously instead of asserting exact zeros.
    #[tokio::test]
    async fn reads_ignore_an_exhausted_commit_bucket() {
        let gate = NoiteSendGate::with_budget(1, 0.000_1);
        // Spend project A's single commit token (refill takes ~3 h).
        gate.acquire(Some(GateKey::commits("a"))).await;
        // Reads, other classes and other projects still pass immediately —
        // including project A's own grants bucket, which no global mint
        // budget parks.
        for key in [
            None,
            Some(GateKey::builds("a")),
            Some(GateKey::grants("a")),
            Some(GateKey::commits("b")),
        ] {
            tokio::time::timeout(Duration::from_secs(5), gate.acquire(key))
                .await
                .expect("ungated traffic must not queue behind commits")
        }
        // The drained bucket stays parked.
        tokio::time::timeout(
            Duration::from_millis(300),
            gate.acquire(Some(GateKey::commits("a"))),
        )
        .await
        .expect_err("an exhausted commit bucket must block");
    }

    /// A 429 on a commit route pauses only that project's commit bucket:
    /// reads keep flowing while that project's commits wait out the
    /// server's `Retry-After` ask, and other projects never notice.
    #[tokio::test]
    async fn commit_class_429_pauses_only_commits() {
        use axum::http::{HeaderMap, StatusCode};
        let app = axum::Router::new().route(
            "/api/v1/projects/p/commits",
            axum::routing::post(|| async {
                let mut headers = HeaderMap::new();
                headers.insert(axum::http::header::RETRY_AFTER, "60".parse().unwrap());
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    headers,
                    "{\"code\":\"rate_limited\",\"message\":\"slow down\"}",
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let noche = NoitePlatform::for_tests(&format!("http://{addr}"));
        let res = noche
            .http()
            .post(format!("http://{addr}/api/v1/projects/p/commits"))
            .json(&serde_json::json!({}))
            .send()
            .await
            .unwrap();
        let err = noche.check(res).await.unwrap_err();
        server.abort();
        assert!(
            matches!(
                err,
                PlatformError::Api {
                    status: 429,
                    retry_after_secs: Some(60),
                    ..
                }
            ),
            "unexpected error: {err:#}"
        );
        // Reads (and other classes) never notice; the parked project's
        // commits stay parked while another project's flow straight
        // through: the 429 keyed only its (class, project).
        tokio::time::timeout(Duration::from_secs(5), noche.client.gate.acquire(None))
            .await
            .expect("reads must not wait on a commit-class 429");
        tokio::time::timeout(
            Duration::from_secs(5),
            noche.client.gate.acquire(Some(GateKey::commits("other"))),
        )
        .await
        .expect("another project's commits must not wait on this 429");
        tokio::time::timeout(
            Duration::from_millis(300),
            noche.client.gate.acquire(Some(GateKey::commits("p"))),
        )
        .await
        .expect_err("commits must wait out their 429");
    }

    /// The per-project map is bounded: past the cap the stalest idle
    /// bucket is evicted, so a fresh project re-enters with a full burst
    /// while hot buckets keep their state. A live 429 pause is never
    /// evicted for an idle bucket.
    #[tokio::test]
    async fn project_buckets_evict_stalest_idle_first() {
        let gate = NoiteSendGate::with_limits(1, 0.000_1, 2);
        // Spend A and B (refill takes ~3 h); the sleeps separate their
        // idle stamps so the stalest victim is deterministic.
        gate.acquire(Some(GateKey::commits("a"))).await;
        tokio::time::sleep(Duration::from_millis(2)).await;
        gate.acquire(Some(GateKey::commits("b"))).await;
        // C arrives over the cap of 2: A, stalest and idle, is evicted
        // while B and C keep their spent state.
        gate.acquire(Some(GateKey::commits("c"))).await;
        for spent in ["b", "c"] {
            tokio::time::timeout(
                Duration::from_millis(300),
                gate.acquire(Some(GateKey::commits(spent))),
            )
            .await
            .expect_err("hot buckets must keep their spent state");
        }
        // The evicted project re-enters with a full burst (re-inserting
        // it evicts a hot bucket in turn, so no project asserts follow —
        // except a fresh grants bucket for another project, which mints
        // independently of every commit bucket).
        tokio::time::timeout(
            Duration::from_secs(5),
            gate.acquire(Some(GateKey::commits("a"))),
        )
        .await
        .expect("an evicted bucket must re-enter fresh");
        tokio::time::timeout(
            Duration::from_secs(5),
            gate.acquire(Some(GateKey::grants("g"))),
        )
        .await
        .expect("another project's grants bucket mints independently");
    }

    /// Two projects mint independently: a 429 on one project's mint
    /// pauses only that project's grants bucket, never another project's
    /// mint (or its commits).
    #[tokio::test]
    async fn mint_429_pauses_only_that_projects_grants() {
        use axum::http::{HeaderMap, StatusCode};
        let app = axum::Router::new().route(
            "/api/v1/grants",
            axum::routing::post(|| async {
                let mut headers = HeaderMap::new();
                headers.insert(axum::http::header::RETRY_AFTER, "60".parse().unwrap());
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    headers,
                    "{\"code\":\"rate_limited\",\"message\":\"slow down\"}",
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let noche = NoitePlatform::for_tests(&format!("http://{addr}"));
        // The mint call names its project explicitly, so the 429 keys
        // that project's grants bucket.
        let res = noche
            .client
            .post(format!("http://{addr}/api/v1/grants"))
            .bearer_auth("test-bearer")
            .json(&serde_json::json!({"projectId": "p"}))
            .gate_key(GateKey::grants("p"))
            .send()
            .await
            .unwrap();
        let err = noche.check(res).await.unwrap_err();
        server.abort();
        assert!(
            matches!(
                err,
                PlatformError::Api {
                    status: 429,
                    retry_after_secs: Some(60),
                    ..
                }
            ),
            "unexpected error: {err:#}"
        );
        // Another project's mint (and this project's commits) keep
        // flowing; only this project's grants wait out the 429.
        tokio::time::timeout(
            Duration::from_secs(5),
            noche.client.gate.acquire(Some(GateKey::grants("other"))),
        )
        .await
        .expect("another project's mint must not wait on this 429");
        tokio::time::timeout(
            Duration::from_secs(5),
            noche.client.gate.acquire(Some(GateKey::commits("p"))),
        )
        .await
        .expect("this project's commits must not wait on a mint 429");
        tokio::time::timeout(
            Duration::from_millis(300),
            noche.client.gate.acquire(Some(GateKey::grants("p"))),
        )
        .await
        .expect_err("this project's grants must wait out their 429");
    }

    /// A 429 from a route no class mirrors parks everything rather than
    /// guessing which budget is over — including ungated reads.
    #[tokio::test]
    async fn unclassified_429_parks_everything() {
        use axum::http::{HeaderMap, StatusCode};
        let app = axum::Router::new().route(
            "/api/v1/projects",
            axum::routing::get(|| async {
                let mut headers = HeaderMap::new();
                headers.insert(axum::http::header::RETRY_AFTER, "60".parse().unwrap());
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    headers,
                    "{\"code\":\"rate_limited\",\"message\":\"slow down\"}",
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let noche = NoitePlatform::for_tests(&format!("http://{addr}"));
        let res = noche
            .http()
            .get(format!("http://{addr}/api/v1/projects?label=x"))
            .send()
            .await
            .unwrap();
        let err = noche.check(res).await.unwrap_err();
        server.abort();
        assert!(
            matches!(
                err,
                PlatformError::Api {
                    status: 429,
                    retry_after_secs: Some(60),
                    ..
                }
            ),
            "unexpected error: {err:#}"
        );
        for key in [None, Some(GateKey::commits("p"))] {
            tokio::time::timeout(Duration::from_millis(300), noche.client.gate.acquire(key))
                .await
                .expect_err("an unclassified 429 must park every bucket");
        }
    }

    #[test]
    fn only_production_source_ref_is_the_live_surface() {
        let attempt = |source_ref: Option<&str>| NoiteAttempt {
            id: "id".to_string(),
            sha: "a".repeat(40),
            status: "success".to_string(),
            source_ref: source_ref.map(str::to_string),
            error: None,
            created_at: None,
            started_at: None,
            finished_at: None,
            duration_ms: None,
        };
        assert!(!NoitePlatform::attempt_is_preview(&attempt(Some(
            "production"
        ))));
        assert!(NoitePlatform::attempt_is_preview(&attempt(Some(
            "refs/drafts/p-1"
        ))));
        assert!(NoitePlatform::attempt_is_preview(&attempt(Some(
            "refs/heads/feature"
        ))));
    }

    #[test]
    fn typed_details_map_to_commit_errors() {
        use crate::platform::commit::CommitError;
        let map = |details: serde_json::Value| {
            let details: Option<CommitErrorDetails> = serde_json::from_value(details).ok();
            typed_commit_error(details)
        };
        let commit = |err: PlatformError| match err {
            PlatformError::Commit(err) => *err,
            other => panic!("a typed refusal must map to a commit error, got: {other}"),
        };
        // A moved `main` retries against `current`.
        let err = commit(
            map(
                serde_json::json!({"kind": "tip_moved", "ref": "refs/heads/main",
                "current": "b".repeat(40), "expected": "a".repeat(40)}),
            )
            .unwrap(),
        );
        assert!(
            matches!(err, CommitError::Conflict { current_sha } if current_sha == "b".repeat(40))
        );
        // A moved draft ref reads as a preview conflict instead.
        let err = commit(
            map(
                serde_json::json!({"kind": "tip_moved", "ref": "refs/drafts/d-1",
                "current": "b".repeat(40), "expected": "a".repeat(40)}),
            )
            .unwrap(),
        );
        assert!(matches!(err, CommitError::PreviewConflict { .. }));
        // A missing base file reads as the local engine's `<missing>`.
        let err = commit(
            map(
                serde_json::json!({"kind": "blob_conflict", "path": "gone.txt",
                "expected": "a".repeat(40), "current": null}),
            )
            .unwrap(),
        );
        assert!(matches!(err, CommitError::BlobConflict { current, .. } if current == "<missing>"));
        // Edit mismatches carry index, path, count and the closest window.
        let err = commit(
            map(serde_json::json!({"kind": "edit_mismatches", "failures": [
                {"index": 0, "path": "app.ts", "matches": 0,
                 "closest": {"startLine": 1, "endLine": 3, "text": "1│ a", "whitespaceOnly": true}},
                {"index": 1, "path": "other.ts", "matches": 2}]}))
            .unwrap(),
        );
        let CommitError::EditMismatches(list) = err else {
            panic!("edit details must map to mismatches");
        };
        assert_eq!(list.0.len(), 2);
        assert_eq!(list.0[0].path, "app.ts");
        assert!(list.0[0].closest.as_ref().unwrap().whitespace_only);
        assert!(list.0[1].closest.is_none());
        // The remaining range, patch, missing-file and base refusals map
        // onto their existing variants.
        let err = commit(
            map(
                serde_json::json!({"kind": "line_range_out_of_range", "path": "a.txt",
                "startLine": 9, "endLine": 10, "total": 3}),
            )
            .unwrap(),
        );
        assert!(matches!(err, CommitError::OutOfRange { total: 3, .. }));
        let err = commit(
            map(
                serde_json::json!({"kind": "insert_out_of_range", "path": "a.txt",
                "afterLine": 9, "total": 3}),
            )
            .unwrap(),
        );
        assert!(matches!(err, CommitError::InsertOutOfRange { .. }));
        let err =
            commit(map(serde_json::json!({"kind": "overlapping_lines", "path": "a.txt"})).unwrap());
        assert!(matches!(err, CommitError::OverlappingLines { .. }));
        let err = commit(
            map(serde_json::json!({"kind": "patch_reject", "file": "a.txt", "hunk": 2, "reason": "context"}))
            .unwrap(),
        );
        assert!(matches!(err, CommitError::PatchReject { hunk: 2, .. }));
        let err =
            commit(map(serde_json::json!({"kind": "file_not_found", "path": "gone.txt"})).unwrap());
        assert!(matches!(err, CommitError::NotFound { .. }));
        let err = commit(
            map(serde_json::json!({"kind": "unknown_base", "base": "dead", "current": null}))
                .unwrap(),
        );
        assert!(matches!(err, CommitError::UnknownBase { current, .. } if current == "<unborn>"));
        // Without read scope `current` is omitted outright (not null):
        // same fallback.
        let err = commit(map(serde_json::json!({"kind": "unknown_base", "base": "dead"})).unwrap());
        assert!(matches!(err, CommitError::UnknownBase { current, .. } if current == "<unborn>"));
        // An unknown future `kind` (or no `details` at all) degrades to the
        // plain coded error instead of failing to deserialise.
        assert!(map(serde_json::json!({"kind": "future_kind", "path": "a.txt"})).is_none());
        assert!(typed_commit_error(None).is_none());
    }

    /// A typed `tip_moved` body maps end to end: `check` answers the commit
    /// conflict carrying `current`, with no extra read.
    #[tokio::test]
    async fn check_maps_typed_tip_moved_to_commit_conflict() {
        use axum::http::StatusCode;
        let current = "b".repeat(40);
        let body = serde_json::json!({
            "code": "tip_moved",
            "message": "tip moved",
            "details": {"kind": "tip_moved", "ref": "refs/heads/main",
                "current": current, "expected": "a".repeat(40)},
        })
        .to_string();
        let app = axum::Router::new().route(
            "/api/v1/projects/p/commits",
            axum::routing::post(move || {
                let body = body.clone();
                async {
                    (
                        StatusCode::CONFLICT,
                        [(axum::http::header::CONTENT_TYPE, "application/json")],
                        body,
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let noche = NoitePlatform::for_tests(&format!("http://{addr}"));
        let res = noche
            .http()
            .post(format!("http://{addr}/api/v1/projects/p/commits"))
            .json(&serde_json::json!({}))
            .send()
            .await
            .unwrap();
        let err = noche.check(res).await.unwrap_err();
        server.abort();
        match err {
            PlatformError::Commit(err) => assert!(
                matches!(&*err, crate::platform::commit::CommitError::Conflict { current_sha } if *current_sha == current),
                "typed tip_moved must carry current, got: {err}"
            ),
            other => panic!("typed tip_moved must map to a commit error, got: {other}"),
        }
    }
}
