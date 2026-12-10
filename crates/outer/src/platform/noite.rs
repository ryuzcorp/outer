//! The hosted Noite backend (stack spec §4): `POST /v2/projects`,
//! label-filtered `GET /v2/projects`, `DELETE /v2/projects/{id}` and
//! `POST /v2/grants`, all against the loopback API with the long-lived
//! service grant. The bearer travels in the `Authorization` header only:
//! it is never logged, never appears in errors, and [`NoitePlatform`]
//! redacts it from `Debug`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::{
    ArchiveInfo, ChangedFile, CommitDetail, CommitSummary, DiffResult, FileContent, HistoryPage,
    SearchHit, SearchOptions, SearchResults, TreeEntry, TreeListing,
};
use super::{CreateProject, Platform, PlatformError, ProjectGrant, ProjectRef};

/// Grant TTL requested on every mint (seconds): the Noite ceiling
/// (`MAX_GRANT_TTL_SECS`). Entries stay cached until that expiry and hand
/// out the real remaining lifetime.
const GRANT_TTL_SECS: i64 = 900;
/// One user action, one label: the audit trail names what the grant was for.
const LABEL_MAX_BYTES: usize = 64;

/// What scopes a minted grant may carry is Noite's call (`/v2` refuses the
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
    /// the key is unknown or the entry already reached its expiry.
    fn get(&self, key: &GrantKey) -> Option<(&str, Duration)> {
        let entry = self.entries.get(key)?;
        let now = Instant::now();
        // Never serve past the requested TTL, even if a future server-set
        // expiry runs longer.
        let remaining = entry
            .expires_at
            .min(entry.minted_at + Duration::from_secs(GRANT_TTL_SECS as u64))
            .saturating_duration_since(now);
        if remaining.is_zero() {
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

/// A `git diff --name-status` letter for a Noite lowercase status word.
/// Unknown words are not an error: they surface as `modified`, the same
/// bucket the local `changed_paths` mapping falls back to.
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

/// The hosted Noite client: loopback `/v2` with the service grant.
/// Build once from [`crate::config::NoiteConfig`]; share by reference.
/// Clone shares the grant cache and the per-key mint locks (one mint budget
/// per client).
#[derive(Clone)]
pub struct NoitePlatform {
    pub(crate) client: reqwest::Client,
    pub(crate) api_base: String,
    pub(crate) service_bearer: String,
    /// Expected origin for presigned snapshot downloads (Noite's
    /// `S3_PUBLIC_ENDPOINT`), or `None`: unset refuses downloads.
    object_endpoint: Option<reqwest::Url>,
    /// The CNAME target custom domains point at (`OUTER_NOITE_CNAME_TARGET`).
    /// Noite's `/v2` domain projection does not carry it yet (gap G-domain-dns,
    /// see `platform::settings`), so the operator configures it once.
    pub(crate) cname_target: String,
    dogfood_accounts: HashSet<String>,
    grants: Arc<tokio::sync::Mutex<GrantCache>>,
    /// One mutex per key with a mint on the wire: concurrent actions on
    /// that key serialize on it instead of minting twice, while other keys
    /// (and cache hits, which never take a key lock) never wait on it. The
    /// guard drops on abort, so a cancelled mint never wedges the key.
    key_locks: Arc<tokio::sync::Mutex<HashMap<GrantKey, Arc<tokio::sync::Mutex<()>>>>>,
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
        let object_endpoint = match &cfg.object_endpoint {
            Some(raw) => Some(
                reqwest::Url::parse(raw)
                    .map_err(|err| anyhow::anyhow!("parsing OUTER_NOITE_OBJECT_ENDPOINT: {err}"))?,
            ),
            None => None,
        };
        Ok(Self {
            client,
            api_base: cfg.api_base.trim_end_matches('/').to_string(),
            service_bearer: bearer,
            object_endpoint,
            cname_target: cfg.cname_target.clone().unwrap_or_default(),
            dogfood_accounts: cfg.dogfood_accounts.iter().cloned().collect(),
            grants: Arc::new(tokio::sync::Mutex::new(GrantCache::default())),
            key_locks: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        })
    }

    /// Test client against a stub server: no grant file involved.
    #[cfg(test)]
    pub fn for_tests(api_base: &str) -> Self {
        Self {
            // Same no-redirect posture as production.
            client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("test noite client"),
            api_base: api_base.trim_end_matches('/').to_string(),
            service_bearer: "outer-test-bearer".to_string(),
            object_endpoint: None,
            cname_target: "domains.noite.test".to_string(),
            dogfood_accounts: HashSet::new(),
            grants: Arc::new(tokio::sync::Mutex::new(GrantCache::default())),
            key_locks: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        }
    }

    /// The loopback base URL: the data adapter (sibling module) builds its
    /// own `/v2` requests against the same client and base.
    pub(crate) fn api_base(&self) -> &str {
        &self.api_base
    }

    /// The shared reqwest client (30 s timeout, redirects disabled: the
    /// loopback service grant must never follow a 3xx off-host).
    pub(crate) fn http(&self) -> &reqwest::Client {
        &self.client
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

    /// True when `owner_id` is in the dogfood set.
    pub fn dogfood_for(&self, owner_id: &str) -> bool {
        self.dogfood_accounts.contains(owner_id)
    }

    /// Upsert `set` on the project's labels (service principal). Used to
    /// record `outer.app=<app id>` after create.
    pub async fn set_labels(
        &self,
        project_id: &str,
        set: HashMap<String, String>,
    ) -> Result<(), PlatformError> {
        let url = format!("{}/v2/projects/{project_id}/labels", self.api_base);
        let res = self
            .client
            .patch(&url)
            .bearer_auth(&self.service_bearer)
            .json(&PatchLabelsBody { set })
            .send()
            .await
            .map_err(|err| PlatformError::Transport(trim_transport(&err)))?;
        check_ok(res).await?;
        Ok(())
    }

    async fn get_projects(&self, label: &str) -> Result<Vec<NoiteProject>, PlatformError> {
        // `label` is `key=value` with caller ids; encode it into the URL
        // directly (reqwest is built without the query serializer here).
        let encoded: String =
            percent_encoding::utf8_percent_encode(label, percent_encoding::NON_ALPHANUMERIC)
                .to_string();
        let url = format!("{}/v2/projects?label={encoded}", self.api_base);
        let res = self
            .client
            .get(&url)
            .bearer_auth(&self.service_bearer)
            .send()
            .await
            .map_err(|err| PlatformError::Transport(trim_transport(&err)))?;
        let res = check_ok(res).await?;
        let page: ProjectPage = res
            .json()
            .await
            .map_err(|err| PlatformError::Transport(trim_transport(&err)))?;
        Ok(page.projects)
    }

    /// The raw mint: `POST /v2/grants` with no cache. The cached path is
    /// the [`Platform::mint_grant`] impl below; tests and probes that must
    /// observe the server use this one.
    pub async fn mint_grant_uncached(
        &self,
        project_id: &str,
        scopes: &[&str],
        label: &str,
    ) -> Result<ProjectGrant, PlatformError> {
        let url = format!("{}/v2/grants", self.api_base);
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
            .send()
            .await
            .map_err(|err| PlatformError::Transport(trim_transport(&err)))?;
        let res = check_ok(res).await?;
        let minted: MintedGrant = res
            .json()
            .await
            .map_err(|err| PlatformError::Transport(trim_transport(&err)))?;
        Ok(ProjectGrant {
            bearer: minted.bearer,
            expires_at: Instant::now() + Duration::from_secs(GRANT_TTL_SECS as u64),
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
    /// this scope (archives are the exception: Noite gates them as writes).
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

    /// `GET` one `/v2` path with a project bearer, decoding the JSON body.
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
        let res = check_ok(res).await?;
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
}

/// Never log the bearer — not even inside a `Debug`.
impl std::fmt::Debug for NoitePlatform {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NoitePlatform")
            .field("api_base", &self.api_base)
            .field("dogfood_accounts", &self.dogfood_accounts.len())
            .finish_non_exhaustive()
    }
}

impl Platform for NoitePlatform {
    async fn create_project(&self, req: CreateProject<'_>) -> Result<ProjectRef, PlatformError> {
        let url = format!("{}/v2/projects", self.api_base);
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
        let res = check_ok(res).await?;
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
        let url = format!("{}/v2/projects/{id}", self.api_base);
        let res = self
            .client
            .delete(&url)
            .bearer_auth(&self.service_bearer)
            .send()
            .await
            .map_err(|err| PlatformError::Transport(trim_transport(&err)))?;
        check_ok(res).await?;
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
            locks
                .entry(key.clone())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone()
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
        let path = format!("/v2/projects/{id}/tree");
        let tree: NoiteTree = self.get_json(&path, &query, &grant.bearer).await?;
        Ok(TreeListing {
            sha: tree.sha,
            files: tree
                .files
                .into_iter()
                .map(|f| TreeEntry {
                    path: f.path,
                    size: f.size,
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
        let route = format!("/v2/projects/{id}/files/{}", Self::encode_path(path));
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
        let url = format!("{}/v2/projects/{id}/search?{raw}", self.api_base);
        let res = self
            .client
            .get(&url)
            .bearer_auth(&grant.bearer)
            .send()
            .await
            .map_err(|err| PlatformError::Transport(trim_transport(&err)))?;
        let res = check_ok(res).await?;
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
        let route = format!("/v2/projects/{id}/history");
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
                    message: c.subject,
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
        let route = format!("/v2/projects/{id}/commits/{}", Self::encode(sha));
        let detail: NoiteCommitDetail = self.get_json(&route, &[], &grant.bearer).await?;
        // Noite splits `%B` into `subject` + `body`; the local reader keeps
        // the whole trimmed body as the message, so rejoin them the way git
        // lays them out (`subject`, blank, `body`). `parents` rides on the
        // detail summary, so a root commit (empty parents) reports `root`
        // like the local reader does.
        let message = if detail.body.is_empty() {
            detail.commit.subject.clone()
        } else {
            format!("{}\n\n{}", detail.commit.subject, detail.body)
        };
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
        let route = format!("/v2/projects/{id}/diff");
        let query = [("base", base_e.as_str()), ("head", head_e.as_str())];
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
        // Archives are writes in Noite's scope table, so this is the one
        // read-cluster call that mints `project:deploy`.
        let owned = ProjectRef {
            app_id: project.app_id.clone(),
            slug: project.slug.clone(),
            noite_project_id: Some(id.to_string()),
        };
        let grant = self.mint_grant(&owned, &["project:deploy"], label).await?;
        let url = format!("{}/v2/projects/{id}/archives", self.api_base);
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
        let res = check_ok(res).await?;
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
    let message = res
        .json::<serde_json::Value>()
        .await
        .ok()
        .and_then(|body| {
            body.get("message")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| format!("request failed with {status}"));
    let mut message = message.chars().take(300).collect::<String>();
    if message.is_empty() {
        message = format!("request failed with {status}");
    }
    Err(PlatformError::Api {
        status: status.as_u16(),
        message,
    })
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

    /// Every mint-test await sits under this: a stuck stub fails the test
    /// instead of hanging `cargo test --locked`.
    const TEST_TIMEOUT: Duration = Duration::from_secs(10);

    /// Stub `/v2/grants` server for the mint tests: counts every request it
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
            dogfood_accounts: Vec::new(),
            object_endpoint: None,
            cname_target: None,
            edge_base: None,
            edge_trusted_uid: None,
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
            r#"{"sha":"abc","files":[{"path":"a.ts","size":3,"sha":"b1","mode":"100644"}],"truncated":false}"#,
        )
        .expect("tree shape");
        assert_eq!(tree.files.len(), 1);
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
            r#"{"commits":[{"sha":"abc","parents":[],"authorName":"a","authorEmail":"a@x","authoredAt":1,"committerName":"a","committedAt":1,"subject":"s"}],"nextSkip":null}"#,
        )
        .expect("log shape");
        assert!(log.next_skip.is_none());
        let detail: NoiteCommitDetail = serde_json::from_str(
            r#"{"commit":{"sha":"abc","parents":[],"authorName":"a","authorEmail":"a@x","authoredAt":1,"committerName":"a","committedAt":1,"subject":"s"},"body":"","files":[{"path":"a.ts","oldPath":null,"additions":1,"deletions":0,"status":"added"}],"patch":"p","truncated":false}"#,
        )
        .expect("detail shape");
        assert_eq!(detail.files.len(), 1);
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
}
