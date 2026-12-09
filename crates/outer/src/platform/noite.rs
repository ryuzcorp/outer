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
use tokio::sync::Notify;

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

/// The hosted Noite client: loopback `/v2` with the service grant.
/// Build once from [`crate::config::NoiteConfig`]; share by reference.
/// Clone shares the grant cache and the in-flight mints (one mint budget
/// per client).
#[derive(Clone)]
pub struct NoitePlatform {
    client: reqwest::Client,
    api_base: String,
    service_bearer: String,
    dogfood_accounts: HashSet<String>,
    grants: Arc<tokio::sync::Mutex<GrantCache>>,
    /// One [`Notify`] per key with a mint on the wire: concurrent actions
    /// on that key wait on it instead of minting twice, while other keys
    /// (and cache hits) never wait on it.
    inflight: Arc<tokio::sync::Mutex<HashMap<GrantKey, Arc<Notify>>>>,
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
        Ok(Self {
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(30))
                .build()
                .map_err(|err| anyhow::anyhow!("building the noite client: {err:#}"))?,
            api_base: cfg.api_base.trim_end_matches('/').to_string(),
            service_bearer: bearer,
            dogfood_accounts: cfg.dogfood_accounts.iter().cloned().collect(),
            grants: Arc::new(tokio::sync::Mutex::new(GrantCache::default())),
            inflight: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        })
    }

    /// Test client against a stub server: no grant file involved.
    #[cfg(test)]
    pub fn for_tests(api_base: &str) -> Self {
        Self {
            client: reqwest::Client::new(),
            api_base: api_base.trim_end_matches('/').to_string(),
            service_bearer: "outer-test-bearer".to_string(),
            dogfood_accounts: HashSet::new(),
            grants: Arc::new(tokio::sync::Mutex::new(GrantCache::default())),
            inflight: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        }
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
        loop {
            // Fast path: a live entry serves without touching any mint.
            {
                let cache = self.grants.lock().await;
                if let Some((bearer, remaining)) = cache.get(&key) {
                    return Ok(ProjectGrant {
                        bearer: bearer.to_string(),
                        expires_at: Instant::now() + remaining,
                    });
                }
            }
            // Slow path: at most one mint per key is on the wire. A second
            // action on the same key waits on its `Notify` and rechecks the
            // cache; any other key (and every cache hit above) never waits
            // on another key's mint.
            let waiter = {
                let mut inflight = self.inflight.lock().await;
                match inflight.get(&key) {
                    Some(notify) => Some(notify.clone()),
                    None => {
                        inflight.insert(key.clone(), Arc::new(Notify::new()));
                        None
                    }
                }
            };
            if let Some(waiter) = waiter {
                waiter.notified().await;
                continue;
            }
            let minted = self
                .mint_grant_uncached(
                    id,
                    &sorted.iter().map(String::as_str).collect::<Vec<_>>(),
                    label,
                )
                .await;
            {
                if let Ok(grant) = &minted {
                    self.grants
                        .lock()
                        .await
                        .put(key.clone(), grant.bearer.clone());
                }
                let mut inflight = self.inflight.lock().await;
                if let Some(notify) = inflight.remove(&key) {
                    notify.notify_waiters();
                }
            }
            return minted;
        }
    }
}

/// Accept any 2xx (create answers 201, replayed idempotent creates and
/// deletes their own codes); anything else becomes `Api` with Noite's
/// `{code, message}` body, truncated. The bearer is never in the URL or
/// the body, so it cannot leak here.
async fn check_ok(res: reqwest::Response) -> Result<reqwest::Response, PlatformError> {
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
fn trim_transport(err: &reqwest::Error) -> String {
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

    /// Ten concurrent actions on one key mint exactly once: the stub counts
    /// the wire mints, and every action gets the one bearer.
    #[tokio::test]
    async fn concurrent_mints_singleflight_onto_one_wire_mint() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let wire_mints = Arc::new(AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let serve_mints = wire_mints.clone();
        let server = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let serve_mints = serve_mints.clone();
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
                    serve_mints.fetch_add(1, Ordering::SeqCst);
                    let body = r#"{"bearer":"stub-bearer","grantId":"g-1","expiresAt":"2030-01-01T00:00:00Z"}"#;
                    let response = format!(
                        "HTTP/1.1 201 Created\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    socket.write_all(response.as_bytes()).await.unwrap();
                });
            }
        });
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
            let grant = task.await.unwrap().expect("mint must succeed");
            assert_eq!(grant.bearer, "stub-bearer");
        }
        assert_eq!(
            wire_mints.load(Ordering::SeqCst),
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
        };
        let err = NoitePlatform::new(&cfg).unwrap_err();
        assert!(
            format!("{err:#}").contains("holds JSON"),
            "must point at the bearer extraction: {err:#}"
        );
    }

    /// A cache hit on key B returns while key A's mint is still blocked on
    /// the wire: singleflight is per key, not one global mint lock.
    #[tokio::test]
    async fn cache_hit_does_not_wait_on_another_keys_mint() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let wire_mints = Arc::new(AtomicUsize::new(0));
        // Closed gate: the stub holds every mint request open until the
        // test opens it, so key A's mint stays in flight on demand.
        let gate = Arc::new(tokio::sync::Notify::new());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let serve_mints = wire_mints.clone();
        let serve_gate = gate.clone();
        let server = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let serve_mints = serve_mints.clone();
                let serve_gate = serve_gate.clone();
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
                    // Key A's mint waits here until the gate opens.
                    serve_gate.notified().await;
                    serve_mints.fetch_add(1, Ordering::SeqCst);
                    let body = r#"{"bearer":"stub-bearer","grantId":"g-1","expiresAt":"2030-01-01T00:00:00Z"}"#;
                    let response = format!(
                        "HTTP/1.1 201 Created\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    socket.write_all(response.as_bytes()).await.unwrap();
                });
            }
        });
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
        // Wait until key A's mint is on the wire (blocked at the gate).
        let deadline = Instant::now() + Duration::from_secs(10);
        while wire_mints.load(Ordering::SeqCst) == 0 {
            // The stub counts only once it answers, after the gate: poll
            // the inflight map instead, which the minter fills first.
            if platform.inflight.lock().await.len() == 1 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "key A's mint never went in flight"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // Key B hits the cache while A's mint is still blocked.
        let hit = tokio::time::timeout(
            Duration::from_secs(10),
            platform.mint_grant(&project_b, &["project:read"], "mcp:commit"),
        )
        .await
        .expect("key B must not wait on key A's mint")
        .expect("cached hit must succeed");
        assert_eq!(hit.bearer, "bearer-b");
        // Open the gate: A's mint completes with exactly one wire mint.
        gate.notify_waiters();
        let grant_a = mint_a.await.unwrap().expect("mint must succeed");
        assert_eq!(grant_a.bearer, "stub-bearer");
        assert_eq!(
            wire_mints.load(Ordering::SeqCst),
            1,
            "only key A minted on the wire"
        );
        server.abort();
    }
}
