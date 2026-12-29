//! Config surface on the hosted Noite backend (stack spec §4.5, §4.8, §4.9,
//! phase-3 slice 4): env/secrets, custom domains, limits/settings and project
//! state.
//!
//! Every call here is for an app whose `app.platform` is `noite`; native
//! apps keep their existing local paths untouched. Credentials follow the
//! stack spec exactly:
//!
//! - **project grants** for action endpoints: env reads/writes and limit
//!   reads mint a short-lived project grant (`project:read` /
//!   `project:deploy`) with the action label, so a bug on one path cannot
//!   reach another app;
//! - **the long-lived instance bearer** for the approved service
//!   operations whose scope is not mintable (domain add/verify/remove,
//!   limit writes, the browser-telemetry switch, project state) and for
//!   the background convergence reads (policy reconcile, error-spike
//!   sweep). Which bearer a read spends is the [`Reader`] argument.
//!
//! That split is Noite's (`api/farol_ops.rs` gates limit writes and domain
//! ingress on instance scopes, env writes on `project:deploy`), not a
//! fallback: nothing here ever calls Cloudflare, the local secret store or a
//! native fleet.
//!
//! ## Known Noite `/api/v1` gaps (route evidence, narrow fix)
//!
//! - **G-domain-dns (fixed upstream in the 3493685 pin):** Noite
//!   (`10994b58`, pinned by #333) projects `challengeName` (the exact
//!   TXT name `verify` looks up) and, when `NOITE_CF_FALLBACK_HOST` is
//!   configured, `cnameTarget` on every `SettingsDomain` row. Older
//!   pins (0.3.0-beta.3 and earlier, e.g. a rollback) predate them, so
//!   this adapter consumes the hints when present and derives
//!   `_noite-challenge.<hostname>` / reads `OUTER_NOITE_CNAME_TARGET`
//!   otherwise — identical output on those pins, no invented target
//!   on the new one.
//! - **G-domain-token (fixed upstream in the 3493685 pin):** Noite
//!   lets `instance:domains` satisfy the `GET .../domains` gate, so
//!   the service bearer listing carries pending tokens; `project:read`
//!   listings still never do. On older pins (beta.3 and earlier) the
//!   manager listing is refused (403: the gate is `project:read`
//!   only), and
//!   [`NoiteSettings::list_domains`] falls back to the pre-existing
//!   per-project `project:read` mint — no wider grant, and any other
//!   refusal propagates instead of being hidden. The manager listing
//!   is authorized-only (owner-gated callers plus the internal policy
//!   reconcile, which never renders tokens); it must never serve a
//!   collaborator-facing read.
//! - **G-idempotency:** §4.2 promises an idempotency key on every mutation,
//!   but `AddDomainBody`, `SetEnvBody`, `PutLimitsBody` and `PutStateBody`
//!   have no such field. The operations themselves are naturally idempotent
//!   (env upserts by name, a re-claimed domain returns the same pending
//!   claim, limits/state are full replacements), which is what this adapter
//!   relies on. Narrow fix: accept an optional `idempotencyKey` on those
//!   four bodies once the wire can carry it.
//! - **G-create-config:** §4.9 says create takes initial limits and state,
//!   but the pinned `CreateProjectBody` carries only `slug`, `name`, `labels`
//!   and `idempotencyKey` (Noite's `NoiteInitPolicy` adds the initial policy
//!   on a later pin). Until that pin lands, [`crate::platform::provision_hosted_project`]
//!   orders create → labels → reconcile limits (GET then `PUT .../limits`
//!   only when the plan-owned fields differ), so a retried provision
//!   converges with no extra write. Narrow fix: carry optional
//!   `limits`/`state` on the create body and apply them in the same
//!   transaction.
//! - **G-settings-scope:** `PATCH .../settings` gates every patch on
//!   `project:deploy` at the endpoint, then additionally requires
//!   `instance:limits` for quota and browser-telemetry fields. The
//!   service bearer carries `instance:limits` but not `project:deploy`,
//!   and a minted project grant cannot carry instance scopes, so no
//!   credential Outer holds satisfies both gates today (an admin-issued
//!   grant would). Until Noite narrows this — e.g. drop the endpoint
//!   gate for telemetry-only patches or admit `project:deploy` on the
//!   service instance grant — hosted telemetry writes fail closed here.
//! - **G-soft-request-cap:** spec §3's monthly request cap is soft (email
//!   only, never pause) but Noite's `monthly_cap` is a hard edge cap with
//!   no notify-only mode, and its `Option` wire conflates absent/null
//!   (= keep stored) with explicit clear. Outer therefore sends
//!   `monthlyCap: 0` (uncapped at the edge) and enforces the soft cap
//!   locally. Narrow fix upstream: accept `Option<Option<i64>>` so an
//!   explicit clear is expressible, and/or a soft-cap mode the edge
//!   reports without refusing.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::apps::domains::{DomainView, TxtRecord};
use crate::apps::{App, Visibility};
use crate::mcp::McpState;

use super::noite::{trim_transport, GatedRequestBuilder, NoitePlatform};
use super::{Platform, PlatformError, ProjectRef, Reader};

/// The TXT label Noite's direct-Caddy verifier reads
/// (`service/domains.rs`: `_noite-challenge.<hostname>`). Used only when
/// a row carries no server-provided `challengeName` (older pins;
/// gap G-domain-dns).
pub const CHALLENGE_LABEL: &str = "_noite-challenge";

/// One env/secrets row as Outer reports it: names and set times only. The
/// value is deliberately not part of this struct, so no caller can echo it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EnvVar {
    pub name: String,
    pub secret: bool,
    /// Unix milliseconds (Noite's `updatedAt` is ISO-8601 UTC).
    pub updated_at: i64,
}

/// One custom-domain claim as Noite serves it (`SettingsDomain`).
#[derive(Clone, PartialEq, Eq)]
pub struct DomainClaim {
    pub hostname: String,
    /// `pending` or `verified` (Noite's vocab).
    pub status: String,
    pub verified_at: Option<String>,
    /// Only pending claims carry it, and only to a grant that can manage
    /// domains (the instance bearer here).
    pub verification_token: Option<String>,
    /// Server-provided TXT name verification looks up (`challengeName`,
    /// 3493685 and later). `None` on older pins, where
    /// [`DomainClaim::view`] derives it from [`CHALLENGE_LABEL`]. Not
    /// secret: every listing reader sees it server-side.
    pub challenge_name: Option<String>,
    /// Server-provided CNAME target (`cnameTarget`: the instance's
    /// configured `NOITE_CF_FALLBACK_HOST`). Absent when unset there
    /// and on older pins; [`DomainClaim::view`] then falls back to
    /// Outer's configured target instead of inventing one.
    pub cname_target: Option<String>,
}

impl std::fmt::Debug for DomainClaim {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DomainClaim")
            .field("hostname", &self.hostname)
            .field("status", &self.status)
            .field("verified_at", &self.verified_at)
            .field(
                "verification_token",
                &self.verification_token.as_ref().map(|_| "<redacted>"),
            )
            .field("challenge_name", &self.challenge_name)
            .field("cname_target", &self.cname_target)
            .finish()
    }
}

impl DomainClaim {
    pub fn is_verified(&self) -> bool {
        self.status == "verified"
    }

    /// The shared [`DomainView`] the MCP tool and console already format:
    /// Noite's `verified` becomes Outer's `active`; a pending claim carries
    /// the ownership TXT record and the CNAME target. Server-provided
    /// hints win when present (`challengeName` verbatim, `cnameTarget`
    /// over the `cname_target` fallback argument — Outer's configured
    /// target on older pins); an empty server hint counts as absent.
    pub fn view(&self, cname_target: &str) -> DomainView {
        let mut txt_records = Vec::new();
        if !self.is_verified() {
            if let Some(token) = self
                .verification_token
                .as_deref()
                .filter(|token| !token.is_empty())
            {
                txt_records.push(TxtRecord {
                    name: self
                        .challenge_name
                        .as_deref()
                        .filter(|name| !name.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("{CHALLENGE_LABEL}.{}", self.hostname)),
                    value: token.to_string(),
                });
            }
        }
        DomainView {
            hostname: self.hostname.clone(),
            status: if self.is_verified() {
                "active".to_string()
            } else {
                self.status.clone()
            },
            // Noite does not project a certificate state yet; leave the
            // badge tooltip empty instead of inventing one.
            ssl_status: String::new(),
            cname_target: self
                .cname_target
                .as_deref()
                .filter(|target| !target.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| cname_target.to_string()),
            txt_records,
            reason: None,
        }
    }
}

/// One app's limit overrides (`None` = Noite platform default). The same
/// shape is the `PUT .../limits` body (a full replacement): absent fields
/// do not exist on that route, so every field is sent, null included.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Limits {
    #[serde(default)]
    pub app_rpm: Option<i64>,
    #[serde(default)]
    pub client_rpm: Option<i64>,
    #[serde(default)]
    pub monthly_cap: Option<i64>,
    #[serde(default)]
    pub memory_mb: Option<i64>,
    #[serde(default)]
    pub sleep_after_s: Option<i64>,
    #[serde(default)]
    pub log_retention_days: Option<i64>,
    #[serde(default)]
    pub backups_keep: Option<i64>,
    #[serde(default)]
    pub index_policy: Option<String>,
    /// Fields a newer Noite pin adds: carried through a read-merge-write
    /// instead of being reset to the platform default (finding 4).
    #[serde(default, flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// The fields `configure_app` pushes to Noite. Everything else in
/// [`Limits`] is preserved by read-merge-write; `sleep_after_s` is a nested
/// option because the outer `None` means "leave alone" and the inner `None`
/// means "reset to the platform default".
#[derive(Debug, Clone, Default)]
pub struct LimitsPatch {
    pub index_policy: Option<String>,
    pub sleep_after_s: Option<Option<i64>>,
}

/// A project's edge state (`ProjectStateView`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectState {
    pub project_id: String,
    pub state: String,
    pub updated_at: String,
    pub updated_by: String,
}

/// The hosted client bound to one app's project. `Clone` (the client shares
/// its grant cache); cheap enough to build per call.
#[derive(Clone)]
pub struct NoiteSettings {
    client: NoitePlatform,
    project: ProjectRef,
    cname_target: String,
}

/// The settings adapter for `app`. A native row, a missing client or
/// hosted id is an internal error, never a silent fallback. The `Option`
/// wrapper stays for the callers' match shape; it is always `Some` on
/// success now.
pub fn for_app(state: &McpState, app: &App) -> Result<Option<NoiteSettings>, PlatformError> {
    let project = super::project_ref(app)?;
    let Some(noite) = state.noite.as_ref() else {
        return Err(PlatformError::Internal(anyhow::anyhow!(
            "app {} is flagged noite without a configured Noite client",
            app.slug
        )));
    };
    Ok(Some(NoiteSettings::for_project(noite, project)))
}

/// Maximum entries kept in [`project_locks`] before uncontended locks are
/// pruned. Project deletion lives in `apps::delete`, outside this module, so
/// the size bound is the only eviction here.
const PROJECT_LOCK_LIMIT: usize = 512;

/// One lock per hosted project for read-merge-write settings operations
/// (limits patches/reconciles and the secret cap check). The lock is
/// process-wide so every `NoiteSettings` clone and backend shares it.
fn project_locks() -> &'static tokio::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>> {
    static LOCKS: OnceLock<tokio::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
        OnceLock::new();
    LOCKS.get_or_init(|| tokio::sync::Mutex::new(HashMap::new()))
}

/// Return the lock for `id`, inserting it if absent. Once the map passes
/// [`PROJECT_LOCK_LIMIT`], drop entries with no holder left (only the map
/// still references them); the returned clone keeps the caller's entry alive.
fn project_lock_for(
    locks: &mut HashMap<String, Arc<tokio::sync::Mutex<()>>>,
    id: &str,
) -> Arc<tokio::sync::Mutex<()>> {
    let lock = locks
        .entry(id.to_string())
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone();
    if locks.len() > PROJECT_LOCK_LIMIT {
        locks.retain(|_, candidate| Arc::strong_count(candidate) > 1);
    }
    lock
}

async fn project_lock(id: &str) -> Arc<tokio::sync::Mutex<()>> {
    let mut locks = project_locks().lock().await;
    project_lock_for(&mut locks, id)
}

/// Serializes one project's read-modify-write settings across threads *and*
/// processes (release handoff runs two listeners): an in-process tokio lock
/// plus an advisory file lock whose name is a hash of the project id.
struct ProjectGuard {
    _process: tokio::sync::OwnedMutexGuard<()>,
    _file: std::fs::File,
}

/// A contended lock is waited for without blocking a runtime worker. A
/// hosted tenant can create contention by patching limits; a bound keeps
/// that from pinning the process (the caller gets a retryable error).
#[cfg(unix)]
const LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(30);
#[cfg(unix)]
const LOCK_POLL: std::time::Duration = std::time::Duration::from_millis(10);

/// Private directory for the cross-process project locks: owned by this
/// process's uid, mode 0700, and refused if a foreign owner or symlink got
/// there first. The old predictable `/tmp/outer-noite-<hash>.lock` let any
/// local user pre-create or hold the file.
#[cfg(unix)]
fn lock_dir() -> std::io::Result<std::path::PathBuf> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let uid = unsafe { libc::geteuid() };
    let dir = std::env::temp_dir().join(format!("outer-noite-locks-{uid}"));
    match std::fs::create_dir(&dir) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err),
    }
    let meta = std::fs::symlink_metadata(&dir)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(std::io::Error::other(format!(
            "{dir:?} must be a real directory"
        )));
    }
    if meta.uid() != uid {
        return Err(std::io::Error::other(format!(
            "{dir:?} is owned by uid {}, not {uid}",
            meta.uid()
        )));
    }
    if meta.permissions().mode() & 0o077 != 0 {
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(dir)
}

/// Try `flock` without blocking. `WouldBlock` is the normal contended case.
#[cfg(unix)]
fn try_lock(file: &std::fs::File) -> std::io::Result<bool> {
    use std::os::unix::io::AsRawFd;
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        return Ok(true);
    }
    let err = std::io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::EWOULDBLOCK) || err.raw_os_error() == Some(libc::EAGAIN) {
        Ok(false)
    } else {
        Err(err)
    }
}

#[cfg(unix)]
async fn lock_file(file: &std::fs::File) -> std::io::Result<()> {
    let started = std::time::Instant::now();
    loop {
        if try_lock(file)? {
            return Ok(());
        }
        if started.elapsed() >= LOCK_WAIT {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "timed out waiting for the project settings lock",
            ));
        }
        tokio::time::sleep(LOCK_POLL).await;
    }
}

#[cfg(not(unix))]
async fn lock_file(_file: &std::fs::File) -> std::io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn open_lock_file(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    let uid = unsafe { libc::geteuid() };
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .mode(0o600)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.uid() != uid {
        return Err(std::io::Error::other(format!(
            "{path:?} must be a regular file owned by uid {uid}"
        )));
    }
    if meta.permissions().mode() & 0o077 != 0 {
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

#[cfg(not(unix))]
fn open_lock_file(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)
}

async fn project_guard(id: &str) -> Result<ProjectGuard, PlatformError> {
    let process = project_lock(id).await.lock_owned().await;
    let digest = hex::encode(&Sha256::digest(id.as_bytes())[..8]);
    #[cfg(unix)]
    let path = lock_dir()
        .map_err(|err| PlatformError::Internal(anyhow::anyhow!("project lock directory: {err}")))?
        .join(format!("{digest}.lock"));
    #[cfg(not(unix))]
    let path = std::env::temp_dir().join(format!("outer-noite-{digest}.lock"));
    let file = open_lock_file(&path)
        .map_err(|err| PlatformError::Internal(anyhow::anyhow!("opening {path:?}: {err}")))?;
    lock_file(&file)
        .await
        .map_err(|err| PlatformError::Internal(anyhow::anyhow!("locking {path:?}: {err}")))?;
    Ok(ProjectGuard {
        _process: process,
        _file: file,
    })
}

impl NoiteSettings {
    /// Bind the adapter to a known hosted project (provisioning runs before
    /// the app row flips, so it has no `McpState` to resolve through).
    pub fn for_project(noite: &NoitePlatform, project: ProjectRef) -> Self {
        Self {
            cname_target: noite.cname_target.clone(),
            client: noite.clone(),
            project,
        }
    }

    pub fn project(&self) -> &ProjectRef {
        &self.project
    }

    /// The shared client for a follow-up policy reconcile (same app).
    pub(crate) fn platform(&self) -> &NoitePlatform {
        &self.client
    }

    /// The fallback CNAME target for a claim whose row carries no
    /// server `cnameTarget` (older pin, or no `NOITE_CF_FALLBACK_HOST`
    /// upstream); empty when the operator has not configured one.
    pub fn cname_target(&self) -> &str {
        &self.cname_target
    }

    fn id(&self) -> Result<&str, PlatformError> {
        NoitePlatform::hosted_id(&self.project)
    }

    fn base(&self) -> &str {
        &self.client.api_base
    }

    fn service(&self) -> &str {
        &self.client.service_bearer
    }

    async fn minted_bearer(&self, scopes: &[&str], label: &str) -> Result<String, PlatformError> {
        Ok(self
            .client
            .mint_grant(&self.project, scopes, label)
            .await?
            .bearer)
    }

    /// The one place a [`Reader`] becomes a bearer: [`Reader::Service`]
    /// spends the instance bearer the loop already holds, [`Reader::Action`]
    /// mints (or reuses the cached) project grant with its audit label.
    async fn bearer_for(
        &self,
        scopes: &[&str],
        reader: Reader<'_>,
    ) -> Result<String, PlatformError> {
        match reader {
            Reader::Service => Ok(self.service().to_string()),
            Reader::Action(label) => self.minted_bearer(scopes, label).await,
        }
    }

    /// Mint one one-time look token for `look_at_app`: a short-lived
    /// `project:read` grant (label `mcp:look_at_app`, so the audit trail
    /// names the tool) authenticates `POST .../look-tokens`, and the raw
    /// token Noite returns is the credential. The TTL field stays absent,
    /// so Noite's default (60 s, single use) applies; the browser presents
    /// the token to the edge as `X-Noite-Look`, and the grant bearer itself
    /// never leaves this process.
    pub async fn mint_look_token(&self) -> Result<String, PlatformError> {
        let id = self.id()?;
        let bearer = self
            .minted_bearer(&["project:read"], "mcp:look_at_app")
            .await?;
        let wire: LookTokenWire = self
            .send_json(
                self.client
                    .client
                    .post(format!("{}/api/v1/projects/{id}/look-tokens", self.base()))
                    .bearer_auth(&bearer)
                    .json(&serde_json::json!({})),
            )
            .await?;
        Ok(wire.token)
    }

    /// Send one request and decode its JSON body.
    async fn send_json<T: DeserializeOwned>(
        &self,
        req: GatedRequestBuilder,
    ) -> Result<T, PlatformError> {
        let res = req
            .send()
            .await
            .map_err(|err| PlatformError::Transport(trim_transport(&err)))?;
        let res = self.client.check(res).await?;
        res.json()
            .await
            .map_err(|err| PlatformError::Transport(trim_transport(&err)))
    }

    /// A stable `Idempotency-Key` for one mutation: the action, the project
    /// and the exact JSON body, so a retry of the same write carries the same
    /// key while a later value change does not. The server does not dedupe
    /// these four bodies yet (gap G-idempotency); the header is the §4.2
    /// contract, and callers never auto-retry lost responses.
    fn idempotency_key(&self, action: &str, body: &impl Serialize) -> String {
        let mut hasher = Sha256::new();
        hasher.update(action.as_bytes());
        hasher.update([0]);
        hasher.update(
            self.project
                .noite_project_id
                .as_deref()
                .unwrap_or_default()
                .as_bytes(),
        );
        hasher.update([0]);
        hasher.update(serde_json::to_vec(body).unwrap_or_default());
        format!("outer-{action}-{}", hex::encode(&hasher.finalize()[..16]))
    }

    async fn get_json<T: DeserializeOwned>(
        &self,
        path: &str,
        bearer: &str,
    ) -> Result<T, PlatformError> {
        self.send_json(
            self.client
                .client
                .get(format!("{}{path}", self.base()))
                .bearer_auth(bearer),
        )
        .await
    }

    /// `GET .../env`: names, secret flags and update times; values are
    /// masked server-side and the wire `value` is not even decoded here.
    pub async fn list_env(&self, label: &str) -> Result<Vec<EnvVar>, PlatformError> {
        let id = self.id()?;
        let bearer = self.minted_bearer(&["project:read"], label).await?;
        let rows: Vec<EnvVarWire> = self
            .get_json(&format!("/api/v1/projects/{id}/env"), &bearer)
            .await?;
        Ok(rows.into_iter().map(EnvVarWire::into_env).collect())
    }

    /// `POST .../env` with `secret: true`: Noite seals the value under the
    /// instance master key. The answer is the masked row, never the value.
    pub async fn set_secret(
        &self,
        name: &str,
        value: &str,
        label: &str,
    ) -> Result<EnvVar, PlatformError> {
        let id = self.id()?;
        let bearer = self.minted_bearer(&["project:deploy"], label).await?;
        let body = SetEnvBody {
            name,
            value,
            secret: true,
        };
        let key = self.idempotency_key("env-set", &body);
        let wire: EnvVarWire = self
            .send_json(
                self.client
                    .client
                    .post(format!("{}/api/v1/projects/{id}/env", self.base()))
                    .bearer_auth(&bearer)
                    .header("idempotency-key", key)
                    .json(&body),
            )
            .await?;
        Ok(wire.into_env())
    }

    /// Cap-check and write one secret under the project lock: Noite has no
    /// per-app cap, so this is the atomic equivalent of native
    /// `secrets::set`'s conditional insert. `None` means the cap refused.
    pub async fn set_secret_capped(
        &self,
        name: &str,
        value: &str,
        max_names: u64,
        label: &str,
    ) -> Result<Option<EnvVar>, PlatformError> {
        let id = self.id()?;
        let _guard = project_guard(id).await?;
        let existing = self.list_env(label).await?;
        if !existing.iter().any(|row| row.name == name) && existing.len() as u64 >= max_names {
            return Ok(None);
        }
        self.set_secret(name, value, label).await.map(Some)
    }

    /// `DELETE .../env/{name}`: idempotent server-side (a missing name is
    /// still 200). Callers that need native's `not_found` read the list
    /// first.
    pub async fn delete_secret(&self, name: &str, label: &str) -> Result<(), PlatformError> {
        let id = self.id()?;
        let bearer = self.minted_bearer(&["project:deploy"], label).await?;
        let key = self.idempotency_key("env-delete", &serde_json::json!({"name": name}));
        let res = self
            .client
            .client
            .delete(format!(
                "{}/api/v1/projects/{id}/env/{}",
                self.base(),
                encode(name)
            ))
            .bearer_auth(bearer)
            .header("idempotency-key", key)
            .send()
            .await
            .map_err(|err| PlatformError::Transport(trim_transport(&err)))?;
        self.client.check(res).await?;
        Ok(())
    }

    /// `GET .../domains`, manager-first: the 3493685 pin admits the
    /// service bearer's `instance:domains` scope on this read and
    /// projects the pending token plus the DNS hints
    /// (`challengeName`, optional `cnameTarget`) only to a domain
    /// manager. This listing is authorized-only — every user-facing
    /// caller is owner-gated
    /// (console `owner_app`, MCP `set_domain`/`open_app` domain
    /// include) and the internal policy reconcile never renders
    /// tokens — so a collaborator never receives the manager token
    /// through it. Do not reuse it for a collaborator-facing read.
    ///
    /// Older pins (0.3.0-beta.3 and earlier, e.g. a rollback) predate
    /// the manager read: their gate is `project:read` only, so the
    /// service listing answers 403 and this falls back to the
    /// pre-existing per-project `project:read` mint (claim listed, no
    /// token, hints derived in [`DomainClaim::view`]). Only that 403
    /// falls back — the fallback grants nothing wider, and every other
    /// refusal (including a failed fallback mint/read) propagates
    /// unhidden.
    pub async fn list_domains(&self, label: &str) -> Result<Vec<DomainClaim>, PlatformError> {
        let id = self.id()?;
        let manager = self
            .get_json::<Vec<DomainWire>>(&format!("/api/v1/projects/{id}/domains"), self.service())
            .await;
        let rows = match manager {
            Ok(rows) => rows,
            Err(PlatformError::Api { status: 403, .. }) => {
                let bearer = self.minted_bearer(&["project:read"], label).await?;
                self.get_json(&format!("/api/v1/projects/{id}/domains"), &bearer)
                    .await?
            }
            Err(err) => return Err(err),
        };
        Ok(rows.into_iter().map(DomainWire::into_claim).collect())
    }

    /// `POST .../domains`: claim a hostname. Re-claiming the app's own
    /// pending hostname is idempotent server-side (same token).
    pub async fn add_domain(&self, hostname: &str) -> Result<Vec<DomainClaim>, PlatformError> {
        let id = self.id()?;
        let body = AddDomainBody { hostname };
        let key = self.idempotency_key("domain-add", &body);
        let rows: Vec<DomainWire> = self
            .send_json(
                self.client
                    .client
                    .post(format!("{}/api/v1/projects/{id}/domains", self.base()))
                    .bearer_auth(self.service())
                    .header("idempotency-key", key)
                    .json(&body),
            )
            .await?;
        Ok(rows.into_iter().map(DomainWire::into_claim).collect())
    }

    /// `POST .../domains/verify`: prove the pending TXT record. Noite keeps
    /// the claim pending until Cloudflare's own verification completes, so
    /// callers may need to retry; failures carry the exact DNS hint.
    pub async fn verify_domain(&self, hostname: &str) -> Result<Vec<DomainClaim>, PlatformError> {
        let id = self.id()?;
        let body = AddDomainBody { hostname };
        let key = self.idempotency_key("domain-verify", &body);
        let rows: Vec<DomainWire> = self
            .send_json(
                self.client
                    .client
                    .post(format!(
                        "{}/api/v1/projects/{id}/domains/verify",
                        self.base()
                    ))
                    .bearer_auth(self.service())
                    .header("idempotency-key", key)
                    .json(&body),
            )
            .await?;
        Ok(rows.into_iter().map(DomainWire::into_claim).collect())
    }

    /// A tracked claim change: bump the edge-visible generation *before*
    /// Noite is mutated, then reconcile immediately so the new verified set
    /// and `ready_generation` land together. A failed reconcile leaves the
    /// row pending and the edge keeps denying the host; the sweep retries.
    async fn begin_claim_change(&self, pool: &sqlx::SqlitePool) -> Result<(), PlatformError> {
        if self.project.app_id.is_empty() {
            return Ok(());
        }
        let now = crate::apps::now_ms();
        super::policy::begin_claim_change(pool, &self.project.app_id, now)
            .await
            .map_err(|err| {
                PlatformError::Internal(anyhow::anyhow!("starting a hosted domain change: {err:#}"))
            })?;
        Ok(())
    }

    async fn finish_claim_change(&self, pool: &sqlx::SqlitePool) {
        if self.project.app_id.is_empty() {
            return;
        }
        let now = crate::apps::now_ms();
        super::policy::sync_app(pool, Some(&self.client), &self.project.app_id, now).await;
    }

    /// `POST .../domains` with the edge policy generation protocol.
    pub async fn add_domain_tracked(
        &self,
        pool: &sqlx::SqlitePool,
        hostname: &str,
    ) -> Result<Vec<DomainClaim>, PlatformError> {
        self.begin_claim_change(pool).await?;
        let out = self.add_domain(hostname).await;
        self.finish_claim_change(pool).await;
        out
    }

    /// `POST .../domains/verify` with the edge policy generation protocol.
    pub async fn verify_domain_tracked(
        &self,
        pool: &sqlx::SqlitePool,
        hostname: &str,
    ) -> Result<Vec<DomainClaim>, PlatformError> {
        self.begin_claim_change(pool).await?;
        let out = self.verify_domain(hostname).await;
        self.finish_claim_change(pool).await;
        out
    }

    /// `DELETE .../domains/{hostname}` with the edge policy generation
    /// protocol.
    pub async fn remove_domain_tracked(
        &self,
        pool: &sqlx::SqlitePool,
        hostname: &str,
    ) -> Result<Vec<DomainClaim>, PlatformError> {
        self.begin_claim_change(pool).await?;
        let out = self.remove_domain(hostname).await;
        self.finish_claim_change(pool).await;
        out
    }

    /// `DELETE .../domains/{hostname}`: removes the claim (and the CF
    /// custom hostname Noite owns).
    pub async fn remove_domain(&self, hostname: &str) -> Result<Vec<DomainClaim>, PlatformError> {
        let id = self.id()?;
        let key = self.idempotency_key("domain-remove", &serde_json::json!({"hostname": hostname}));
        let res = self
            .client
            .client
            .delete(format!(
                "{}/api/v1/projects/{id}/domains/{}",
                self.base(),
                encode(hostname)
            ))
            .bearer_auth(self.service())
            .header("idempotency-key", key)
            .send()
            .await
            .map_err(|err| PlatformError::Transport(trim_transport(&err)))?;
        let res = self.client.check(res).await?;
        let rows: Vec<DomainWire> = res
            .json()
            .await
            .map_err(|err| PlatformError::Transport(trim_transport(&err)))?;
        Ok(rows.into_iter().map(DomainWire::into_claim).collect())
    }

    /// `GET .../limits` needs `project:read`, which the service bearer
    /// carries only as `instance:projects` (gap noted in §4.2 scopes):
    /// [`Reader::Action`] mints the read grant, [`Reader::Service`] spends
    /// the instance bearer Noite's `require_project_read` accepts. The
    /// write below uses `instance:limits` either way.
    pub async fn get_limits(&self, reader: Reader<'_>) -> Result<Limits, PlatformError> {
        let id = self.id()?;
        let bearer = self.bearer_for(&["project:read"], reader).await?;
        self.get_json(&format!("/api/v1/projects/{id}/limits"), &bearer)
            .await
    }

    /// `PUT .../limits`: a full replacement (null clears to the platform
    /// default). Idempotent: replaying the same body converges. Serialized
    /// per project so a concurrent patch cannot interleave its GET/PUT.
    pub async fn put_limits(&self, limits: &Limits) -> Result<Limits, PlatformError> {
        let id = self.id()?;
        let _guard = project_guard(id).await?;
        self.put_limits_unlocked(limits).await
    }

    async fn put_limits_unlocked(&self, limits: &Limits) -> Result<Limits, PlatformError> {
        let id = self.id()?;
        let key = self.idempotency_key("limits-put", limits);
        self.send_json(
            self.client
                .client
                .put(format!("{}/api/v1/projects/{id}/limits", self.base()))
                .bearer_auth(self.service())
                .header("idempotency-key", key)
                .json(limits),
        )
        .await
    }

    /// Read-merge-write one limits change: the write route replaces every
    /// field, so untouched overrides are read back first.
    pub async fn patch_limits(
        &self,
        patch: LimitsPatch,
        label: &str,
    ) -> Result<Limits, PlatformError> {
        let id = self.id()?;
        let _guard = project_guard(id).await?;
        let mut next = self.get_limits(Reader::Action(label)).await?;
        if let Some(policy) = patch.index_policy {
            next.index_policy = Some(policy);
        }
        if let Some(sleep) = patch.sleep_after_s {
            next.sleep_after_s = sleep;
        }
        self.put_limits_unlocked(&next).await
    }

    /// Reconcile the product's plan/visibility/keep-warm decision.
    /// Provisioning and the policy loop both read through
    /// [`Reader::Service`]; provisioning and reconcile converge the same
    /// way, and a retried provision (or a create that already carried the
    /// policy on a newer Noite pin) leaves Noite alone.
    pub async fn apply_plan_limits(
        &self,
        plan: &str,
        visibility: Visibility,
        always_on: bool,
        reader: Reader<'_>,
    ) -> Result<Limits, PlatformError> {
        let id = self.id()?;
        let _guard = project_guard(id).await?;
        let desired = plan_limits(plan, visibility, always_on);
        let current = self.get_limits(reader).await?;
        if plan_owned_fields_match(&current, &desired) {
            return Ok(current);
        }
        // Write only the fields the plan owns; operator overrides the plan
        // has no input for stay exactly as they are.
        let next = Limits {
            monthly_cap: desired.monthly_cap,
            sleep_after_s: desired.sleep_after_s,
            log_retention_days: desired.log_retention_days,
            backups_keep: desired.backups_keep,
            index_policy: desired.index_policy,
            ..current
        };
        self.put_limits_unlocked(&next).await
    }

    /// `configure_app` visibility: `unlisted` → `noindex`, `public` →
    /// `index` (spec §4.5), preserving every other override.
    pub async fn set_visibility(
        &self,
        visibility: Visibility,
        label: &str,
    ) -> Result<Limits, PlatformError> {
        self.patch_limits(
            LimitsPatch {
                index_policy: Some(index_policy(visibility).to_string()),
                sleep_after_s: None,
            },
            label,
        )
        .await
    }

    /// `configure_app` keep-warm: on = never sleep (`sleepAfterS: 0`); off =
    /// the plan's idle timeout (Free 15 min, Pro the Noite platform default).
    pub async fn set_always_on(
        &self,
        plan: &str,
        on: bool,
        label: &str,
    ) -> Result<Limits, PlatformError> {
        self.patch_limits(
            LimitsPatch {
                index_policy: None,
                sleep_after_s: Some(plan_sleep_after_s(plan, on)),
            },
            label,
        )
        .await
    }

    /// `GET .../state` is a project read (`project:read`), unlike the
    /// `instance:state` write. [`Reader::Service`] spends the instance
    /// bearer Noite's `require_project_read` accepts.
    pub async fn get_state(&self, reader: Reader<'_>) -> Result<ProjectState, PlatformError> {
        let id = self.id()?;
        let bearer = self.bearer_for(&["project:read"], reader).await?;
        self.get_json(&format!("/api/v1/projects/{id}/state"), &bearer)
            .await
    }

    /// `PUT .../state` with `instance:state`: `active | sleeping | held |
    /// suspended | expired`. Idempotent (the same state is a no-op write).
    pub async fn set_state(&self, state: &str) -> Result<ProjectState, PlatformError> {
        let id = self.id()?;
        let body = PutStateBody { state };
        let key = self.idempotency_key("state-put", &body);
        self.send_json(
            self.client
                .client
                .put(format!("{}/api/v1/projects/{id}/state", self.base()))
                .bearer_auth(self.service())
                .header("idempotency-key", key)
                .json(&body),
        )
        .await
    }
    /// `GET .../settings`: the browser-telemetry switch as Noite projects
    /// it (`browserTelemetry`, absent row = ON server-side). Decoded as an
    /// option on purpose: an older Noite that does not project the field
    /// answers `None` (unknown), never a default — treating absent as
    /// either value could flip the switch the wrong way.
    pub async fn get_browser_telemetry(
        &self,
        reader: Reader<'_>,
    ) -> Result<Option<bool>, PlatformError> {
        let id = self.id()?;
        let bearer = self.bearer_for(&["project:read"], reader).await?;
        let wire: ProjectSettingsWire = self
            .get_json(&format!("/api/v1/projects/{id}/settings"), &bearer)
            .await?;
        Ok(wire.browser_telemetry)
    }

    /// `PATCH .../settings` with only `browserTelemetry` present: absent
    /// sibling fields leave Noite's other settings alone. The write rides
    /// the service bearer, whose `instance:limits` scope is the bucket
    /// Noite gates this switch on (gap G-settings-scope: the endpoint's
    /// additional `project:deploy` gate is not satisfiable by the same
    /// credential today, so this fails closed until Noite narrows it).
    /// The answer must confirm the requested value; anything else is an
    /// error, so callers never persist a local flip Noite did not take.
    pub async fn set_browser_telemetry(&self, on: bool) -> Result<bool, PlatformError> {
        let id = self.id()?;
        let body = PatchBrowserTelemetryBody {
            browser_telemetry: on,
        };
        let key = self.idempotency_key("settings-browser-telemetry", &body);
        let wire: ProjectSettingsWire = self
            .send_json(
                self.client
                    .client
                    .patch(format!("{}/api/v1/projects/{id}/settings", self.base()))
                    .bearer_auth(self.service())
                    .header("idempotency-key", key)
                    .json(&body),
            )
            .await?;
        match wire.browser_telemetry {
            Some(confirmed) if confirmed == on => Ok(confirmed),
            other => Err(PlatformError::Internal(anyhow::anyhow!(
                "Noite settings patch did not confirm browserTelemetry={on} (got {other:?})"
            ))),
        }
    }

    /// Reconcile the switch toward the local value: read first, write
    /// only on drift. An absent field (older Noite) writes nothing and
    /// reports `None` — unknown is never reset in either direction.
    pub async fn reconcile_browser_telemetry(
        &self,
        desired: bool,
        reader: Reader<'_>,
    ) -> Result<Option<bool>, PlatformError> {
        match self.get_browser_telemetry(reader).await? {
            None => Ok(None),
            Some(current) if current == desired => Ok(Some(current)),
            Some(_) => self.set_browser_telemetry(desired).await.map(Some),
        }
    }
}

/// A settings transition refusal: the product gate/local store refused, or
/// Noite did. Provider errors keep their kind so callers can map 429/409/403
/// instead of flattening everything to `internal`.
#[derive(Debug)]
pub enum ApplyError<E> {
    Refused(E),
    Platform(PlatformError),
}

/// Apply a visibility change with Noite first (finding 3): a Noite refusal
/// leaves the Outer row untouched, so the caller's error is true. If Noite
/// accepts but the row write fails, the platform policy is restored before
/// returning the refusal. The Pro gate runs before either write. Native
/// apps pass `None` and keep the local-only path.
pub async fn apply_visibility(
    pool: &sqlx::SqlitePool,
    hosted: Option<&NoiteSettings>,
    app: &App,
    visibility: Visibility,
    plan: &str,
    label: &str,
) -> Result<(), ApplyError<crate::apps::VisibilityError>> {
    use crate::apps::VisibilityError;
    if visibility == Visibility::Public && plan != "pro" {
        return Err(ApplyError::Refused(VisibilityError::ProOnly));
    }
    if let Some(hosted) = hosted {
        // Indexing is edge-visible policy: make the change pending before
        // Noite is touched so the edge denies until the new policy is
        // acknowledged, then reconcile the applied index in the same action.
        let now = crate::apps::now_ms();
        crate::platform::policy::mark_pool(pool, &app.id, false, now)
            .await
            .map_err(|err| {
                ApplyError::Platform(PlatformError::Internal(anyhow::anyhow!(
                    "marking the hosted visibility change: {err:#}"
                )))
            })?;
        hosted
            .set_visibility(visibility, label)
            .await
            .map_err(ApplyError::Platform)?;
        if let Err(err) = crate::apps::set_visibility(pool, &app.id, visibility, plan).await {
            if let Err(restore) = hosted
                .set_visibility(app.visibility, "reconcile:visibility")
                .await
            {
                tracing::warn!(
                    slug = %app.slug,
                    error = %format!("{restore:#}"),
                    "could not restore Noite indexing after a local visibility write failed"
                );
            }
            crate::platform::policy::sync_app(pool, Some(hosted.platform()), &app.id, now).await;
            return Err(ApplyError::Refused(err));
        }
        crate::platform::policy::sync_app(pool, Some(hosted.platform()), &app.id, now).await;
        return Ok(());
    }
    crate::apps::set_visibility(pool, &app.id, visibility, plan)
        .await
        .map_err(ApplyError::Refused)
}

/// Apply a keep-warm change with Noite first (finding 3), same contract as
/// [`apply_visibility`].
pub async fn apply_always_on(
    pool: &sqlx::SqlitePool,
    hosted: Option<&NoiteSettings>,
    app: &App,
    on: bool,
    plan: &str,
    label: &str,
) -> Result<(), ApplyError<crate::apps::always_on::AlwaysOnError>> {
    use crate::apps::always_on::AlwaysOnError;
    if on && plan != "pro" {
        return Err(ApplyError::Refused(AlwaysOnError::ProOnly {
            slug: app.slug.clone(),
        }));
    }
    if let Some(hosted) = hosted {
        hosted
            .set_always_on(plan, on, label)
            .await
            .map_err(ApplyError::Platform)?;
        if let Err(err) = crate::apps::always_on::set_always_on(pool, &app.id, on, plan).await {
            if let Err(restore) = hosted
                .set_always_on(plan, app.always_on, "reconcile:keep-warm")
                .await
            {
                tracing::warn!(
                    slug = %app.slug,
                    error = %format!("{restore:#}"),
                    "could not restore Noite keep-warm after a local write failed"
                );
            }
            return Err(ApplyError::Refused(err));
        }
        return Ok(());
    }
    crate::apps::always_on::set_always_on(pool, &app.id, on, plan)
        .await
        .map_err(ApplyError::Refused)
}

/// Apply a browser-telemetry change with Noite first (finding 3), same
/// contract as [`apply_always_on`]: a Noite refusal leaves the Outer row
/// untouched. If Noite accepts but the row write fails, the previous
/// local value is restored on Noite before returning the refusal (the
/// periodic reconcile converges any restore that itself fails). Native
/// apps pass `None` and keep the local-only write. There is no plan
/// gate: the flag is every plan's, like the console endpoint states.
pub async fn apply_browser_telemetry(
    pool: &sqlx::SqlitePool,
    hosted: Option<&NoiteSettings>,
    app: &App,
    on: bool,
) -> Result<(), ApplyError<sqlx::Error>> {
    if let Some(hosted) = hosted {
        hosted
            .set_browser_telemetry(on)
            .await
            .map_err(ApplyError::Platform)?;
        if let Err(err) = set_local_browser_telemetry(pool, &app.id, on).await {
            if let Err(restore) = hosted.set_browser_telemetry(app.browser_telemetry).await {
                tracing::warn!(
                    slug = %app.slug,
                    error = %format!("{restore:#}"),
                    "could not restore Noite browser telemetry after a local write failed"
                );
            }
            return Err(ApplyError::Refused(err));
        }
        return Ok(());
    }
    set_local_browser_telemetry(pool, &app.id, on)
        .await
        .map_err(ApplyError::Refused)
}

async fn set_local_browser_telemetry(
    pool: &sqlx::SqlitePool,
    app_id: &str,
    on: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE app SET browser_telemetry = ?1 WHERE id = ?2")
        .bind(i64::from(on))
        .bind(app_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// The Noite wire row: `value` is intentionally absent, so the masked (or
/// FLAG_*) value never leaves this function.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EnvVarWire {
    name: String,
    secret: bool,
    updated_at: String,
}

impl EnvVarWire {
    fn into_env(self) -> EnvVar {
        EnvVar {
            name: self.name,
            secret: self.secret,
            updated_at: epoch_ms(&self.updated_at),
        }
    }
}

/// One minted look token as `/api/v1` serves it (`LookTokenMintView`): the raw
/// token is shown once and never stored server-side, so it is the only
/// field decoded here.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LookTokenWire {
    token: String,
}

#[derive(Serialize)]
struct SetEnvBody<'a> {
    name: &'a str,
    value: &'a str,
    secret: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DomainWire {
    hostname: String,
    status: String,
    #[serde(default)]
    verified_at: Option<String>,
    #[serde(default)]
    verification_token: Option<String>,
    /// Present on the 3493685 pin and later; absent on older pins.
    #[serde(default)]
    challenge_name: Option<String>,
    /// Present on the 3493685 pin with `NOITE_CF_FALLBACK_HOST` set.
    #[serde(default)]
    cname_target: Option<String>,
}

impl DomainWire {
    fn into_claim(self) -> DomainClaim {
        DomainClaim {
            hostname: self.hostname,
            status: self.status,
            verified_at: self.verified_at,
            verification_token: self.verification_token,
            challenge_name: self.challenge_name,
            cname_target: self.cname_target,
        }
    }
}

#[derive(Debug, Serialize)]
struct AddDomainBody<'a> {
    hostname: &'a str,
}

#[derive(Debug, Serialize)]
struct PutStateBody<'a> {
    state: &'a str,
}

/// The one projected field of Noite's `ProjectSettings` this adapter
/// reads. Everything else (identity, domains, limits) is ignored here;
/// limits have their own routes above.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProjectSettingsWire {
    #[serde(default)]
    browser_telemetry: Option<bool>,
}

/// `PATCH .../settings` body carrying only the telemetry switch, so
/// every sibling field stays absent (= leave alone) server-side.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct PatchBrowserTelemetryBody {
    browser_telemetry: bool,
}

/// Plan-derived limits, product ownership: log retention, backups and idle
/// timeout come from `outer-guards`; visibility decides indexing. Values
/// Noite has no plan input for (`appRpm`, `clientRpm`, `memoryMb`) stay at
/// the platform default.
///
/// The monthly request cap is deliberately **not** propagated: spec §3
/// makes it soft (email + upgrade ask, the app keeps serving, never a
/// pause), while Noite's `monthly_cap` is a hard edge cap. Outer enforces
/// the soft cap itself (`limits::check_requests_caps` + alerts), so the
/// plan sends `monthlyCap: 0` — Noite's edge treats `0` as uncapped
/// (`cap > 0` gate in `host/edge_table.rs`). `0`, not `null`, is the
/// explicit clear: Noite's `PutLimitsBody.monthly_cap` is a plain
/// `Option` (absent and null both decode to `None`) and its
/// `service::limits::set` keeps the stored value when the field is
/// `None`, so a null would silently preserve a previously propagated hard
/// cap. Sending `0` replaces it. Existing projects carrying the old plan
/// number converge on the policy reconcile's full pass — at boot, then
/// every 10 minutes (the 30 s ticks service generation changes only).
pub fn plan_limits(plan: &str, visibility: Visibility, always_on: bool) -> Limits {
    Limits {
        app_rpm: None,
        client_rpm: None,
        memory_mb: None,
        monthly_cap: Some(0),
        sleep_after_s: plan_sleep_after_s(plan, always_on),
        log_retention_days: Some(crate::limits::log_retention_ms(plan) / 86_400_000),
        backups_keep: Some(crate::limits::backups_keep(plan)),
        index_policy: Some(index_policy(visibility).to_string()),
        extra: serde_json::Map::new(),
    }
}

/// Whether the fields the plan owns already match, so provisioning can
/// skip the write. Operator overrides (`appRpm`, `clientRpm`, `memoryMb`)
/// are never reset by a reconcile.
fn plan_owned_fields_match(current: &Limits, desired: &Limits) -> bool {
    current.monthly_cap == desired.monthly_cap
        && current.sleep_after_s == desired.sleep_after_s
        && current.log_retention_days == desired.log_retention_days
        && current.backups_keep == desired.backups_keep
        && current.index_policy == desired.index_policy
}

/// The indexing policy Noite enforces for one visibility (spec §4.5).
pub fn index_policy(visibility: Visibility) -> &'static str {
    match visibility {
        Visibility::Unlisted => "noindex",
        Visibility::Public => "index",
    }
}

/// Keep-warm off keeps the plan's idle timeout: Free pins 15 minutes (the
/// same number the native sweep uses); Pro falls back to the Noite platform
/// default (`None`). On is `0` = never sleep.
fn plan_sleep_after_s(plan: &str, always_on: bool) -> Option<i64> {
    if always_on {
        Some(0)
    } else if crate::limits::is_pro(plan) {
        None
    } else {
        Some(crate::limits::FREE_SLEEP_AFTER.as_secs() as i64)
    }
}

fn epoch_ms(iso: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(iso)
        .map(|stamp| stamp.timestamp_millis())
        .unwrap_or(0)
}

/// Percent-encode one path segment (names and hostnames are caller text).
fn encode(value: &str) -> String {
    percent_encoding::utf8_percent_encode(value, percent_encoding::NON_ALPHANUMERIC).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn project_locks_prune_uncontended_entries_past_the_limit() {
        let mut locks: HashMap<String, Arc<tokio::sync::Mutex<()>>> = HashMap::new();
        for i in 0..PROJECT_LOCK_LIMIT {
            let id = format!("project-{i}");
            drop(project_lock_for(&mut locks, &id));
        }
        assert_eq!(locks.len(), PROJECT_LOCK_LIMIT);

        // Kept alive outside the map: strong_count > 1, so it must survive.
        let held = project_lock_for(&mut locks, "held");
        // This insert pushes the map past the limit and prunes idle entries.
        drop(project_lock_for(&mut locks, "current"));

        assert!(!locks.contains_key("project-0"));
        assert!(!locks.contains_key(&format!("project-{}", PROJECT_LOCK_LIMIT - 1)));
        assert!(locks.contains_key("held"));
        assert_eq!(Arc::strong_count(&held), 2);
        assert!(locks.contains_key("current"));
    }

    #[derive(Debug, Clone)]
    struct Recorded {
        method: String,
        path: String,
        auth: String,
        idempotency: String,
        body: String,
    }

    struct Route {
        method: &'static str,
        path: &'static str,
        status: u16,
        body: String,
        /// Exact `Authorization` header to match (`Bearer ...`), or
        /// `None` for any credential. Auth-specific routes win over
        /// agnostic ones for the same method/path.
        auth: Option<&'static str>,
    }

    fn route(method: &'static str, path: &'static str, body: &str) -> Route {
        Route {
            method,
            path,
            status: 200,
            body: body.to_string(),
            auth: None,
        }
    }

    fn route_auth(
        method: &'static str,
        path: &'static str,
        status: u16,
        body: &str,
        auth: &'static str,
    ) -> Route {
        Route {
            method,
            path,
            status,
            body: body.to_string(),
            auth: Some(auth),
        }
    }

    /// A tiny HTTP/1.1 stub: it records each request (method, path without
    /// query, bearer, body) and answers the first matching route. One
    /// request per connection, like the other platform stubs.
    async fn spawn_stub(
        routes: Vec<Route>,
    ) -> (
        std::net::SocketAddr,
        Arc<Mutex<Vec<Recorded>>>,
        tokio::task::JoinHandle<()>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let recorded = Arc::new(Mutex::new(Vec::new()));
        let sink = recorded.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let routes = Arc::new(routes);
        let server = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let sink = sink.clone();
                let routes = routes.clone();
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
                            let text = String::from_utf8_lossy(&head[..end]);
                            let len = text
                                .lines()
                                .find_map(|line| {
                                    let (name, value) = line.split_once(':')?;
                                    name.eq_ignore_ascii_case("content-length")
                                        .then(|| value.trim().parse::<usize>().ok())
                                        .flatten()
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
                        head.extend_from_slice(&buf[..n]);
                        taken += n;
                    }
                    let text = String::from_utf8_lossy(&head).to_string();
                    let mut lines = text.lines();
                    let request = lines.next().unwrap_or_default();
                    let mut parts = request.split_whitespace();
                    let method = parts.next().unwrap_or_default().to_string();
                    let path = parts
                        .next()
                        .unwrap_or_default()
                        .split('?')
                        .next()
                        .unwrap_or_default()
                        .to_string();
                    let auth = text
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("authorization")
                                .then(|| value.trim().to_string())
                        })
                        .unwrap_or_default();
                    let idempotency = text
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("idempotency-key")
                                .then(|| value.trim().to_string())
                        })
                        .unwrap_or_default();
                    let body = text
                        .find("\r\n\r\n")
                        .map(|at| text[at + 4..].to_string())
                        .unwrap_or_default();
                    sink.lock().unwrap().push(Recorded {
                        method: method.clone(),
                        path: path.clone(),
                        auth: auth.clone(),
                        idempotency,
                        body,
                    });
                    let credentialed = |r: &Route| {
                        r.method == method
                            && path.starts_with(r.path)
                            && r.auth == Some(auth.as_str())
                    };
                    let agnostic = |r: &Route| {
                        r.method == method && path.starts_with(r.path) && r.auth.is_none()
                    };
                    let found = routes
                        .iter()
                        .find(|r| credentialed(r))
                        .or_else(|| routes.iter().find(|r| agnostic(r)));
                    let (status, body) = match found {
                        Some(r) => (r.status, r.body.clone()),
                        None => (
                            404,
                            r#"{"code":"not_found","message":"no route"}"#.to_string(),
                        ),
                    };
                    let response = format!(
                        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        (addr, recorded, server)
    }

    fn project() -> ProjectRef {
        ProjectRef {
            app_id: "app-1".to_string(),
            slug: "groceries".to_string(),
            noite_project_id: Some("p-1".to_string()),
        }
    }

    fn settings_at(addr: std::net::SocketAddr) -> NoiteSettings {
        NoiteSettings::for_project(
            &NoitePlatform::for_tests(&format!("http://{addr}")),
            project(),
        )
    }

    const MINT: &str =
        r#"{"bearer":"minted-bearer","grantId":"g-1","expiresAt":"2030-01-01T00:00:00Z"}"#;

    #[tokio::test]
    async fn env_set_uses_a_project_grant_and_never_surfaces_the_value() {
        let (addr, seen, server) = spawn_stub(vec![
            route("POST", "/api/v1/grants", MINT),
            route(
                "GET",
                "/api/v1/projects/p-1/env",
                r#"[{"name":"API_KEY","value":"","secret":true,"updatedAt":"2026-12-09T10:00:00Z"}]"#,
            ),
            route(
                "POST",
                "/api/v1/projects/p-1/env",
                r#"{"name":"API_KEY","value":"","secret":true,"updatedAt":"2026-12-09T10:00:00Z"}"#,
            ),
        ])
        .await;
        let hosted = settings_at(addr);
        let listed = hosted.list_env("mcp:set_secret").await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "API_KEY");
        assert!(listed[0].secret);
        assert_eq!(
            listed[0].updated_at,
            chrono::DateTime::parse_from_rfc3339("2026-12-09T10:00:00Z")
                .unwrap()
                .timestamp_millis()
        );
        // The shared shape has no value field, so nothing can echo one.
        assert!(!format!("{listed:?}").contains("value"));

        let set = hosted
            .set_secret("API_KEY", "super-secret", "mcp:set_secret")
            .await
            .unwrap();
        assert_eq!(set.name, "API_KEY");
        assert!(!format!("{set:?}").contains("super-secret"));
        // Replaying the same write and a rotated value: the first two carry
        // the same key, the rotation does not.
        hosted
            .set_secret("API_KEY", "super-secret", "mcp:set_secret")
            .await
            .unwrap();
        hosted
            .set_secret("API_KEY", "rotated", "mcp:set_secret")
            .await
            .unwrap();
        server.abort();

        let recorded = seen.lock().unwrap();
        let mint = recorded
            .iter()
            .filter(|r| r.path == "/api/v1/grants")
            .map(|r| serde_json::from_str::<serde_json::Value>(&r.body).unwrap())
            .find(|body| body["scopes"] == serde_json::json!(["project:deploy"]))
            .expect("the env write minted a project:deploy grant");
        assert_eq!(mint["label"], "mcp:set_secret");
        let env_post = recorded
            .iter()
            .find(|r| r.method == "POST" && r.path == "/api/v1/projects/p-1/env")
            .expect("env write reached Noite");
        assert_eq!(env_post.auth, "Bearer minted-bearer");
        assert_ne!(
            env_post.auth, "Bearer outer-test-bearer",
            "the instance bearer never writes env"
        );
        let sent: serde_json::Value = serde_json::from_str(&env_post.body).unwrap();
        assert_eq!(sent["secret"], true);
        assert_eq!(sent["value"], "super-secret");
        assert_eq!(sent["name"], "API_KEY");
    }

    #[tokio::test]
    async fn background_reads_ride_the_service_bearer_and_mint_nothing() {
        let (addr, seen, server) = spawn_stub(vec![
            route(
                "GET",
                "/api/v1/projects/p-1/state",
                r#"{"projectId":"p-1","state":"active","updatedAt":"2026-12-09T10:00:00Z","updatedBy":"outer"}"#,
            ),
            route("GET", "/api/v1/projects/p-1/limits", r#"{}"#),
            route(
                "GET",
                "/api/v1/projects/p-1/settings",
                r#"{"browserTelemetry":true}"#,
            ),
        ])
        .await;
        let hosted = settings_at(addr);
        let state = hosted.get_state(Reader::Service).await.unwrap();
        assert_eq!(state.state, "active");
        assert_eq!(
            hosted.get_limits(Reader::Service).await.unwrap(),
            Limits::default()
        );
        assert_eq!(
            hosted.get_browser_telemetry(Reader::Service).await.unwrap(),
            Some(true)
        );
        server.abort();

        let recorded = seen.lock().unwrap();
        assert!(
            !recorded.iter().any(|r| r.path == "/api/v1/grants"),
            "service reads mint no grant: {recorded:?}"
        );
        assert!(
            recorded
                .iter()
                .all(|r| r.auth == "Bearer outer-test-bearer"),
            "every background read rides the instance bearer: {recorded:?}"
        );
    }

    /// The look mint is a `project:read` grant (label `mcp:look_at_app`)
    /// spent on `POST .../look-tokens` with no TTL field, so Noite's
    /// default one-time token applies; the raw token comes back and the
    /// grant bearer itself never surfaces.
    #[tokio::test]
    async fn mint_look_token_spends_a_read_grant_and_returns_the_raw_token() {
        let (addr, seen, server) = spawn_stub(vec![
            route("POST", "/api/v1/grants", MINT),
            route(
                "POST",
                "/api/v1/projects/p-1/look-tokens",
                r#"{"projectId":"p-1","token":"raw-look-token","expiresAt":"2026-12-09T10:01:00Z"}"#,
            ),
        ])
        .await;
        let hosted = settings_at(addr);
        let token = hosted.mint_look_token().await.unwrap();
        assert_eq!(token, "raw-look-token");
        server.abort();

        let recorded = seen.lock().unwrap();
        let mint = recorded
            .iter()
            .find(|r| r.path == "/api/v1/grants")
            .expect("the look mint starts from a project grant");
        let grant: serde_json::Value = serde_json::from_str(&mint.body).unwrap();
        assert_eq!(grant["scopes"], serde_json::json!(["project:read"]));
        assert_eq!(grant["label"], "mcp:look_at_app");
        assert_eq!(grant["projectId"], "p-1");
        let post = recorded
            .iter()
            .find(|r| r.method == "POST" && r.path == "/api/v1/projects/p-1/look-tokens")
            .expect("the grant bearer calls the look-token mint");
        assert_eq!(post.auth, "Bearer minted-bearer");
        assert_ne!(post.auth, "Bearer outer-test-bearer");
        let body: serde_json::Value = serde_json::from_str(&post.body).unwrap();
        assert_eq!(
            body,
            serde_json::json!({}),
            "no TTL field: Noite's default applies"
        );
    }

    #[tokio::test]
    async fn domain_calls_use_the_instance_bearer_and_surface_the_txt_proof() {
        let (addr, seen, server) = spawn_stub(vec![
            route(
                "POST",
                "/api/v1/projects/p-1/domains/verify",
                r#"[{"hostname":"shop.example.com","status":"verified","verifiedAt":"2026-12-09T10:05:00Z"}]"#,
            ),
            route(
                "POST",
                "/api/v1/projects/p-1/domains",
                r#"[{"hostname":"shop.example.com","status":"pending","verificationToken":"tok-1","challengeName":"_proof.shop.example.com","cnameTarget":"fallback.cf.test"}]"#,
            ),
        ])
        .await;
        let hosted = settings_at(addr);
        let pending = hosted.add_domain("shop.example.com").await.unwrap();
        let view = pending[0].view(hosted.cname_target());
        assert_eq!(view.status, "pending");
        assert_eq!(view.txt_records.len(), 1);
        assert_eq!(
            view.txt_records[0].name, "_proof.shop.example.com",
            "the server-provided challengeName is used verbatim, not derived"
        );
        assert_eq!(view.txt_records[0].value, "tok-1");
        assert_eq!(
            view.cname_target, "fallback.cf.test",
            "the server cnameTarget wins over Outer's configured fallback"
        );
        assert!(
            !format!("{:?}", pending[0]).contains("tok-1"),
            "the pending token stays redacted in Debug"
        );
        let verified = hosted.verify_domain("shop.example.com").await.unwrap();
        let view = verified[0].view(hosted.cname_target());
        assert_eq!(view.status, "active");
        assert!(view.txt_records.is_empty(), "verified claims carry no TXT");
        server.abort();

        let recorded = seen.lock().unwrap();
        assert!(
            !recorded.iter().any(|r| r.path == "/api/v1/grants"),
            "domain ingress is an instance service operation: {:?}",
            recorded.iter().map(|r| r.path.as_str()).collect::<Vec<_>>()
        );
        for req in recorded.iter() {
            assert_eq!(req.auth, "Bearer outer-test-bearer");
        }
        let add = recorded
            .iter()
            .find(|r| r.method == "POST" && r.path == "/api/v1/projects/p-1/domains")
            .unwrap();
        assert!(!add.idempotency.is_empty(), "every mutation carries a key");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&add.body).unwrap(),
            serde_json::json!({"hostname":"shop.example.com"})
        );
    }

    /// The 3493685 pin: the manager (instance) listing carries the
    /// token and DNS hints. The service bearer spends it directly —
    /// no project grant is minted, so no wider credential is created
    /// for a read.
    #[tokio::test]
    async fn domain_listing_manager_read_carries_token_and_hints() {
        let (addr, seen, server) = spawn_stub(vec![route_auth(
            "GET",
            "/api/v1/projects/p-1/domains",
            200,
            r#"[{"hostname":"shop.example.com","status":"pending","verificationToken":"tok-9","challengeName":"_noite-challenge.shop.example.com","cnameTarget":"fallback.cf.test"}]"#,
            "Bearer outer-test-bearer",
        )])
        .await;
        let hosted = settings_at(addr);
        let claims = hosted.list_domains("console:domains").await.unwrap();
        server.abort();
        assert_eq!(claims.len(), 1);
        assert_eq!(claims[0].verification_token.as_deref(), Some("tok-9"));
        assert_eq!(
            claims[0].challenge_name.as_deref(),
            Some("_noite-challenge.shop.example.com")
        );
        assert_eq!(claims[0].cname_target.as_deref(), Some("fallback.cf.test"));
        let recorded = seen.lock().unwrap();
        assert!(
            !recorded.iter().any(|r| r.path == "/api/v1/grants"),
            "the manager listing must not mint a project grant: {:?}",
            recorded.iter().map(|r| r.path.as_str()).collect::<Vec<_>>()
        );
        let get = recorded
            .iter()
            .find(|r| r.method == "GET" && r.path == "/api/v1/projects/p-1/domains")
            .unwrap();
        assert_eq!(get.auth, "Bearer outer-test-bearer");
    }

    /// An older pin (beta.3 and earlier): the manager listing is
    /// refused (its gate is `project:read` only), so the pre-existing
    /// minted `project:read` read takes over. The claim lists without
    /// a token and without hints; `view` derives the challenge name
    /// and uses Outer's configured CNAME target, exactly as before.
    #[tokio::test]
    async fn domain_listing_falls_back_to_project_read_on_the_old_pin() {
        let (addr, seen, server) = spawn_stub(vec![
            route_auth(
                "GET",
                "/api/v1/projects/p-1/domains",
                403,
                r#"{"code":"forbidden","message":"grant does not allow this operation"}"#,
                "Bearer outer-test-bearer",
            ),
            route("POST", "/api/v1/grants", MINT),
            route_auth(
                "GET",
                "/api/v1/projects/p-1/domains",
                200,
                r#"[{"hostname":"shop.example.com","status":"pending"}]"#,
                "Bearer minted-bearer",
            ),
        ])
        .await;
        let hosted = settings_at(addr);
        let claims = hosted.list_domains("console:domains").await.unwrap();
        server.abort();
        assert_eq!(claims.len(), 1);
        assert_eq!(claims[0].verification_token, None);
        assert_eq!(claims[0].challenge_name, None);
        assert_eq!(claims[0].cname_target, None);
        let view = claims[0].view(hosted.cname_target());
        assert!(view.txt_records.is_empty(), "no token, no TXT record");
        assert_eq!(view.cname_target, "domains.noite.test");
        assert_eq!(view.status, "pending");
        // The old pin's other token-bearing rows (add response) carry
        // no `challengeName` either: derivation still applies there.
        let derived = DomainClaim {
            verification_token: Some("tok-old".to_string()),
            ..claims[0].clone()
        }
        .view(hosted.cname_target());
        assert_eq!(
            derived.txt_records[0].name,
            "_noite-challenge.shop.example.com"
        );
        let recorded = seen.lock().unwrap();
        let mint = recorded
            .iter()
            .find(|r| r.path == "/api/v1/grants")
            .expect("the old-pin fallback mints the pre-existing read grant");
        let grant: serde_json::Value = serde_json::from_str(&mint.body).unwrap();
        assert_eq!(grant["scopes"], serde_json::json!(["project:read"]));
        let gets: Vec<&Recorded> = recorded
            .iter()
            .filter(|r| r.method == "GET" && r.path == "/api/v1/projects/p-1/domains")
            .collect();
        assert_eq!(gets.len(), 2, "manager attempt, then the fallback read");
        assert_eq!(gets[0].auth, "Bearer outer-test-bearer");
        assert_eq!(gets[1].auth, "Bearer minted-bearer");
    }

    /// A manager-listing refusal other than the old pin's 403 is a real
    /// error: it propagates typed and no fallback grant is minted to
    /// mask it (and none is granted wider either).
    #[tokio::test]
    async fn domain_listing_non_403_refusal_propagates_without_fallback() {
        let (addr, seen, server) = spawn_stub(vec![route_auth(
            "GET",
            "/api/v1/projects/p-1/domains",
            500,
            r#"{"code":"internal","message":"stub: down"}"#,
            "Bearer outer-test-bearer",
        )])
        .await;
        let hosted = settings_at(addr);
        let err = hosted.list_domains("console:domains").await.unwrap_err();
        server.abort();
        match err {
            PlatformError::Api {
                status, message, ..
            } => {
                assert_eq!(status, 500);
                assert!(message.contains("stub: down"), "{message}");
            }
            other => panic!("expected a typed 500, got {other}"),
        }
        let recorded = seen.lock().unwrap();
        assert!(
            !recorded.iter().any(|r| r.path == "/api/v1/grants"),
            "a non-403 refusal must not fall back to a minted grant"
        );
        assert_eq!(
            recorded
                .iter()
                .filter(|r| r.method == "GET" && r.path == "/api/v1/projects/p-1/domains")
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn verify_failure_keeps_noites_actionable_hint() {
        let (addr, _seen, server) = spawn_stub(vec![Route {
            method: "POST",
            path: "/api/v1/projects/p-1/domains/verify",
            status: 400,
            body: r#"{"code":"bad_request","message":"no TXT record at _noite-challenge.shop.example.com yet — create it, then verify again"}"#.to_string(),
            auth: None,
        }])
        .await;
        let hosted = settings_at(addr);
        let err = hosted.verify_domain("shop.example.com").await.unwrap_err();
        server.abort();
        match err {
            PlatformError::Api {
                status, message, ..
            } => {
                assert_eq!(status, 400);
                assert!(message.contains("no TXT record"), "{message}");
            }
            other => panic!("expected a typed 400, got {other}"),
        }
    }

    #[tokio::test]
    async fn limits_patch_reads_with_a_project_grant_and_writes_the_full_body() {
        let limits = r#"{"appRpm":100,"clientRpm":50,"monthlyCap":1000,"memoryMb":512,"sleepAfterS":1800,"logRetentionDays":3,"backupsKeep":7,"indexPolicy":"index","futureField":7}"#;
        let (addr, seen, server) = spawn_stub(vec![
            route("POST", "/api/v1/grants", MINT),
            route("GET", "/api/v1/projects/p-1/limits", limits),
            route("PUT", "/api/v1/projects/p-1/limits", limits),
        ])
        .await;
        let hosted = settings_at(addr);
        for _ in 0..2 {
            hosted
                .patch_limits(
                    LimitsPatch {
                        index_policy: Some("noindex".to_string()),
                        sleep_after_s: Some(Some(0)),
                    },
                    "mcp:configure_app",
                )
                .await
                .unwrap();
        }
        server.abort();

        let recorded = seen.lock().unwrap();
        let get = recorded
            .iter()
            .find(|r| r.method == "GET" && r.path == "/api/v1/projects/p-1/limits")
            .unwrap();
        assert_eq!(get.auth, "Bearer minted-bearer");
        let puts: Vec<&Recorded> = recorded
            .iter()
            .filter(|r| r.method == "PUT" && r.path == "/api/v1/projects/p-1/limits")
            .collect();
        assert_eq!(puts.len(), 2);
        assert_eq!(puts[0].auth, "Bearer outer-test-bearer");
        assert!(!puts[0].idempotency.is_empty());
        assert_eq!(
            puts[0].idempotency, puts[1].idempotency,
            "the same replacement replays the same key"
        );
        let sent: serde_json::Value = serde_json::from_str(&puts[0].body).unwrap();
        assert_eq!(sent["indexPolicy"], "noindex");
        assert_eq!(sent["sleepAfterS"], 0);
        // Read-merge-write preserves the untouched overrides.
        assert_eq!(sent["appRpm"], 100);
        assert_eq!(sent["clientRpm"], 50);
        assert_eq!(sent["memoryMb"], 512);
        assert_eq!(sent["logRetentionDays"], 3);
        assert_eq!(sent["backupsKeep"], 7);
        assert_eq!(sent["monthlyCap"], 1000);
        assert_eq!(
            sent["futureField"], 7,
            "unknown server fields survive a read-merge-write"
        );
    }

    #[tokio::test]
    async fn plan_limits_reconcile_and_write_only_when_needed() {
        let desired = r#"{"indexPolicy":"noindex","monthlyCap":0,"logRetentionDays":1,"backupsKeep":3,"sleepAfterS":900}"#;
        // Already reconciled (a retry after a successful PUT, or a newer
        // Noite create that carried the policy): no write at all.
        let (addr, seen, server) =
            spawn_stub(vec![route("GET", "/api/v1/projects/p-1/limits", desired)]).await;
        let hosted = settings_at(addr);
        hosted
            .apply_plan_limits("free", Visibility::Unlisted, false, Reader::Service)
            .await
            .unwrap();
        server.abort();
        {
            let recorded = seen.lock().unwrap();
            assert!(
                !recorded.iter().any(|r| r.method == "PUT"),
                "a converged project is not rewritten"
            );
        }

        // Drifted: one full PUT with the plan values, preserving operator
        // overrides the plan does not own.
        let current = r#"{"appRpm":100,"indexPolicy":"index","monthlyCap":1000,"logRetentionDays":3,"backupsKeep":7,"sleepAfterS":1800}"#;
        let (addr, seen, server) = spawn_stub(vec![
            route("GET", "/api/v1/projects/p-1/limits", current),
            route("PUT", "/api/v1/projects/p-1/limits", desired),
        ])
        .await;
        let hosted = settings_at(addr);
        hosted
            .apply_plan_limits("free", Visibility::Unlisted, false, Reader::Service)
            .await
            .unwrap();
        server.abort();

        let recorded = seen.lock().unwrap();
        let puts: Vec<&Recorded> = recorded
            .iter()
            .filter(|r| r.method == "PUT" && r.path == "/api/v1/projects/p-1/limits")
            .collect();
        assert_eq!(puts.len(), 1, "only a drifted project is written");
        assert_eq!(
            puts[0].auth, "Bearer outer-test-bearer",
            "the PUT is an instance operation"
        );
        let sent: serde_json::Value = serde_json::from_str(&puts[0].body).unwrap();
        assert_eq!(
            sent["monthlyCap"], 0,
            "0 explicitly clears any hard cap; null would keep the stored value upstream"
        );
        assert_eq!(sent["logRetentionDays"], 1);
        assert_eq!(sent["backupsKeep"], 3);
        assert_eq!(sent["sleepAfterS"], 900);
        assert_eq!(sent["indexPolicy"], "noindex");
        assert_eq!(sent["appRpm"], 100, "operator overrides survive");
    }

    #[tokio::test]
    async fn keep_warm_pushes_never_sleep_and_free_falls_back_to_fifteen_minutes() {
        let limits = r#"{"indexPolicy":"index","sleepAfterS":null}"#;
        let (addr, seen, server) = spawn_stub(vec![
            route("POST", "/api/v1/grants", MINT),
            route("GET", "/api/v1/projects/p-1/limits", limits),
            route("PUT", "/api/v1/projects/p-1/limits", limits),
        ])
        .await;
        let hosted = settings_at(addr);
        hosted
            .set_always_on("pro", true, "mcp:configure_app")
            .await
            .unwrap();
        hosted
            .set_always_on("free", false, "mcp:configure_app")
            .await
            .unwrap();
        server.abort();

        let recorded = seen.lock().unwrap();
        let puts: Vec<serde_json::Value> = recorded
            .iter()
            .filter(|r| r.method == "PUT")
            .map(|r| serde_json::from_str(&r.body).unwrap())
            .collect();
        assert_eq!(puts[0]["sleepAfterS"], 0, "on means never sleep");
        assert_eq!(puts[1]["sleepAfterS"], 900, "Free idles out at 15 min");
    }

    #[tokio::test]
    async fn project_state_uses_the_instance_scope() {
        let state = r#"{"projectId":"p-1","state":"held","updatedAt":"2026-12-09T10:00:00Z","updatedBy":"outer"}"#;
        let (addr, seen, server) =
            spawn_stub(vec![route("PUT", "/api/v1/projects/p-1/state", state)]).await;
        let hosted = settings_at(addr);
        let out = hosted.set_state("held").await.unwrap();
        assert_eq!(out.state, "held");
        server.abort();
        let recorded = seen.lock().unwrap();
        assert_eq!(recorded[0].auth, "Bearer outer-test-bearer");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&recorded[0].body).unwrap(),
            serde_json::json!({"state":"held"})
        );
    }

    #[test]
    fn plan_limits_follow_the_product_table() {
        let free = plan_limits("free", Visibility::Unlisted, false);
        assert_eq!(
            free.monthly_cap,
            Some(0),
            "soft cap stays Outer-side; 0 = uncapped at Noite's edge"
        );
        assert_eq!(free.log_retention_days, Some(1));
        assert_eq!(free.backups_keep, Some(3));
        assert_eq!(free.sleep_after_s, Some(900));
        assert_eq!(free.index_policy.as_deref(), Some("noindex"));
        let pro = plan_limits("pro", Visibility::Public, true);
        assert_eq!(pro.monthly_cap, Some(0));
        assert_eq!(pro.log_retention_days, Some(30));
        assert_eq!(pro.backups_keep, Some(30));
        assert_eq!(pro.sleep_after_s, Some(0));
        assert_eq!(pro.index_policy.as_deref(), Some("index"));
    }
    /// A limits stub whose GET/PUT share state, with a small delay so two
    /// unserialized patches would overlap their reads.
    async fn spawn_limits_stub(
        initial: serde_json::Value,
    ) -> (
        std::net::SocketAddr,
        Arc<Mutex<serde_json::Value>>,
        tokio::task::JoinHandle<()>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let state = Arc::new(Mutex::new(initial));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let shared = state.clone();
        let server = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let shared = shared.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let mut head = Vec::new();
                    let body_len = loop {
                        let n = socket.read(&mut buf).await.unwrap();
                        if n == 0 {
                            return;
                        }
                        head.extend_from_slice(&buf[..n]);
                        if let Some(end) = head.windows(4).position(|w| w == b"\r\n\r\n") {
                            let text = String::from_utf8_lossy(&head[..end]);
                            let len = text
                                .lines()
                                .find_map(|line| {
                                    let (name, value) = line.split_once(':')?;
                                    name.eq_ignore_ascii_case("content-length")
                                        .then(|| value.trim().parse::<usize>().ok())
                                        .flatten()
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
                        head.extend_from_slice(&buf[..n]);
                        taken += n;
                    }
                    let text = String::from_utf8_lossy(&head).to_string();
                    let first = text.lines().next().unwrap_or_default().to_string();
                    let (status, body) = if first.starts_with("POST /api/v1/grants") {
                        (201u16, MINT.to_string())
                    } else if first.starts_with("GET /api/v1/projects/p-1/limits") {
                        // Widen the read-modify-write window.
                        tokio::time::sleep(std::time::Duration::from_millis(15)).await;
                        (200, shared.lock().unwrap().to_string())
                    } else if first.starts_with("PUT /api/v1/projects/p-1/limits") {
                        let body = text
                            .find("\r\n\r\n")
                            .map(|at| text[at + 4..].to_string())
                            .unwrap_or_default();
                        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
                        *shared.lock().unwrap() = parsed.clone();
                        (200, parsed.to_string())
                    } else {
                        (404, r#"{"code":"not_found","message":"no route"}"#.into())
                    };
                    let response = format!(
                        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        (addr, state, server)
    }

    async fn pool_with_app(id: &str) -> (tempfile::TempDir, sqlx::SqlitePool) {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("outer.sqlite"))
            .await
            .unwrap();
        let owner = crate::apps::ensure_account(&pool, "ana@example.com")
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO app (id, slug, owner_id, uid, port, internal_port, visibility, \
             last_activity_at, created_at) VALUES (?1, 'groceries', ?2, 210000, 18000, 18001, \
             'unlisted', 0, 0)",
        )
        .bind(id)
        .bind(owner)
        .execute(&pool)
        .await
        .unwrap();
        (dir, pool)
    }

    #[tokio::test]
    async fn visibility_and_keep_warm_fail_without_touching_the_row() {
        let (_dir, pool) = pool_with_app("app-1").await;
        let app = crate::apps::get_by_slug(&pool, "groceries")
            .await
            .unwrap()
            .unwrap();
        let limits = r#"{"indexPolicy":"noindex","sleepAfterS":900}"#;
        let (addr, seen, server) = spawn_stub(vec![
            route("POST", "/api/v1/grants", MINT),
            route("GET", "/api/v1/projects/p-1/limits", limits),
            Route {
                method: "PUT",
                path: "/api/v1/projects/p-1/limits",
                status: 500,
                body: r#"{"code":"internal","message":"stub: down"}"#.to_string(),
                auth: None,
            },
        ])
        .await;
        let hosted = settings_at(addr);

        let err = apply_visibility(
            &pool,
            Some(&hosted),
            &app,
            Visibility::Public,
            "pro",
            "test",
        )
        .await
        .unwrap_err();
        assert!(
            matches!(
                err,
                ApplyError::Platform(PlatformError::Api { status: 500, .. })
            ),
            "a provider refusal keeps its kind"
        );
        let row = crate::apps::get_by_slug(&pool, "groceries")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            row.visibility,
            Visibility::Unlisted,
            "a Noite refusal leaves the product row unchanged"
        );

        let err = apply_always_on(&pool, Some(&hosted), &app, true, "pro", "test")
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            ApplyError::Platform(PlatformError::Api { status: 500, .. })
        ));
        let row = crate::apps::get_by_slug(&pool, "groceries")
            .await
            .unwrap()
            .unwrap();
        assert!(!row.always_on, "keep-warm stays off after the refusal");

        // Plans are refused before any Noite call; none of the writes above
        // reached a local row either.
        let puts = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.method == "PUT")
            .count();
        assert_eq!(puts, 2, "both attempts reached the failing Noite write");
        server.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn project_lock_directory_and_file_are_private_to_this_uid() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let id = format!("policy-lock-test-{}", std::process::id());
        let guard = project_guard(&id).await.unwrap();
        let digest = hex::encode(&Sha256::digest(id.as_bytes())[..8]);
        let dir = lock_dir().unwrap();
        let dir_meta = std::fs::symlink_metadata(&dir).unwrap();
        assert!(dir_meta.is_dir() && !dir_meta.file_type().is_symlink());
        assert_eq!(dir_meta.permissions().mode() & 0o777, 0o700);
        assert_eq!(dir_meta.uid(), unsafe { libc::geteuid() });
        let file_meta = std::fs::symlink_metadata(dir.join(format!("{digest}.lock"))).unwrap();
        assert!(file_meta.is_file() && !file_meta.file_type().is_symlink());
        assert_eq!(file_meta.permissions().mode() & 0o777, 0o600);
        drop(guard);
    }

    #[tokio::test]
    async fn concurrent_limit_patches_serialize_and_preserve_unknown_fields() {
        let initial = serde_json::json!({
            "indexPolicy": "noindex",
            "sleepAfterS": 900,
            "futureField": 7,
        });
        let (addr, state, server) = spawn_limits_stub(initial).await;
        let hosted = settings_at(addr);
        let index = {
            let hosted = hosted.clone();
            tokio::spawn(async move {
                hosted
                    .patch_limits(
                        LimitsPatch {
                            index_policy: Some("index".to_string()),
                            sleep_after_s: None,
                        },
                        "test:index",
                    )
                    .await
            })
        };
        let warm = {
            let hosted = hosted.clone();
            tokio::spawn(async move {
                hosted
                    .patch_limits(
                        LimitsPatch {
                            index_policy: None,
                            sleep_after_s: Some(Some(0)),
                        },
                        "test:warm",
                    )
                    .await
            })
        };
        index.await.unwrap().unwrap();
        warm.await.unwrap().unwrap();
        server.abort();
        let final_state = state.lock().unwrap().clone();
        assert_eq!(final_state["indexPolicy"], "index");
        assert_eq!(final_state["sleepAfterS"], 0);
        assert_eq!(
            final_state["futureField"], 7,
            "an additive server field is carried through both patches"
        );
    }
    /// The telemetry write is a service-bearer `PATCH` carrying only the
    /// switch field: no project grant is minted, and every sibling
    /// settings field stays absent so Noite leaves them alone. A reply
    /// that does not confirm the requested value is an error.
    #[tokio::test]
    async fn browser_telemetry_patch_uses_the_service_bearer_and_only_the_switch() {
        let (addr, seen, server) = spawn_stub(vec![route(
            "PATCH",
            "/api/v1/projects/p-1/settings",
            r#"{"project":{"id":"p-1"},"domains":[],"limits":{},"browserTelemetry":false}"#,
        )])
        .await;
        let hosted = settings_at(addr);
        let confirmed = hosted.set_browser_telemetry(false).await.unwrap();
        assert!(!confirmed);
        server.abort();

        let recorded = seen.lock().unwrap().clone();
        assert!(
            !recorded.iter().any(|r| r.path == "/api/v1/grants"),
            "the instance-scope write mints no project grant: {:?}",
            recorded.iter().map(|r| r.path.as_str()).collect::<Vec<_>>()
        );
        let patch = recorded
            .iter()
            .find(|r| r.method == "PATCH" && r.path == "/api/v1/projects/p-1/settings")
            .expect("the settings patch reached Noite");
        assert_eq!(
            patch.auth, "Bearer outer-test-bearer",
            "the service bearer carries instance:limits"
        );
        assert!(
            !patch.idempotency.is_empty(),
            "every mutation carries a key"
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&patch.body).unwrap(),
            serde_json::json!({"browserTelemetry": false}),
            "only the switch is present; absent siblings are left alone"
        );

        // A reply that does not confirm the asked value fails closed.
        let (addr, _seen, server) = spawn_stub(vec![route(
            "PATCH",
            "/api/v1/projects/p-1/settings",
            r#"{"browserTelemetry":true}"#,
        )])
        .await;
        let hosted = settings_at(addr);
        let err = hosted.set_browser_telemetry(false).await.unwrap_err();
        server.abort();
        assert!(
            matches!(err, PlatformError::Internal(_)),
            "an unconfirmed patch is an error, got {err:?}"
        );
    }

    /// Reads decode the projected field when present and stay unknown
    /// (`None`) when an older Noite omits it — absent never defaults.
    #[tokio::test]
    async fn browser_telemetry_read_absent_field_stays_unknown() {
        let (addr, seen, server) = spawn_stub(vec![
            route("POST", "/api/v1/grants", MINT),
            route(
                "GET",
                "/api/v1/projects/p-1/settings",
                r#"{"project":{"id":"p-1"},"domains":[],"limits":{}}"#,
            ),
        ])
        .await;
        let hosted = settings_at(addr);
        assert_eq!(
            hosted
                .get_browser_telemetry(Reader::Action("admin:reconcile"))
                .await
                .unwrap(),
            None,
            "no projected field means unknown, not a default"
        );
        server.abort();
        let recorded = seen.lock().unwrap().clone();
        let get = recorded
            .iter()
            .find(|r| r.method == "GET" && r.path == "/api/v1/projects/p-1/settings")
            .unwrap();
        assert_eq!(get.auth, "Bearer minted-bearer");

        let (addr, _seen, server) = spawn_stub(vec![
            route("POST", "/api/v1/grants", MINT),
            route(
                "GET",
                "/api/v1/projects/p-1/settings",
                r#"{"browserTelemetry":false}"#,
            ),
        ])
        .await;
        let hosted = settings_at(addr);
        assert_eq!(
            hosted
                .get_browser_telemetry(Reader::Action("admin:reconcile"))
                .await
                .unwrap(),
            Some(false)
        );
        server.abort();
    }

    /// Reconcile writes only on drift and never when the field is absent:
    /// unknown coverage leaves Noite's switch exactly as it is.
    #[tokio::test]
    async fn browser_telemetry_reconcile_writes_only_on_drift() {
        // Absent field: no PATCH at all, whatever the desired value.
        let (addr, seen, server) = spawn_stub(vec![
            route("POST", "/api/v1/grants", MINT),
            route("GET", "/api/v1/projects/p-1/settings", r#"{"limits":{}}"#),
        ])
        .await;
        let hosted = settings_at(addr);
        assert_eq!(
            hosted
                .reconcile_browser_telemetry(true, Reader::Action("admin:reconcile"))
                .await
                .unwrap(),
            None
        );
        server.abort();
        assert!(
            !seen.lock().unwrap().iter().any(|r| r.method == "PATCH"),
            "an absent field must never reset the switch"
        );

        // Drifted: exactly one PATCH carrying the desired value.
        let (addr, seen, server) = spawn_stub(vec![
            route("POST", "/api/v1/grants", MINT),
            route(
                "GET",
                "/api/v1/projects/p-1/settings",
                r#"{"browserTelemetry":false}"#,
            ),
            route(
                "PATCH",
                "/api/v1/projects/p-1/settings",
                r#"{"browserTelemetry":true}"#,
            ),
        ])
        .await;
        let hosted = settings_at(addr);
        assert_eq!(
            hosted
                .reconcile_browser_telemetry(true, Reader::Action("admin:reconcile"))
                .await
                .unwrap(),
            Some(true)
        );
        server.abort();
        let recorded = seen.lock().unwrap().clone();
        let patches: Vec<&Recorded> = recorded.iter().filter(|r| r.method == "PATCH").collect();
        assert_eq!(patches.len(), 1, "only the drifted switch is written");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&patches[0].body).unwrap(),
            serde_json::json!({"browserTelemetry": true})
        );

        // Converged: read only, no write.
        let (addr, seen, server) = spawn_stub(vec![
            route("POST", "/api/v1/grants", MINT),
            route(
                "GET",
                "/api/v1/projects/p-1/settings",
                r#"{"browserTelemetry":true}"#,
            ),
        ])
        .await;
        let hosted = settings_at(addr);
        assert_eq!(
            hosted
                .reconcile_browser_telemetry(true, Reader::Action("admin:reconcile"))
                .await
                .unwrap(),
            Some(true)
        );
        server.abort();
        assert!(
            !seen.lock().unwrap().iter().any(|r| r.method == "PATCH"),
            "a converged switch is not rewritten"
        );
    }

    /// Noite first, local second: a Noite refusal leaves the row at its
    /// old value; a successful patch flips it. Native (`None`) keeps the
    /// local-only write and never calls Noite.
    #[tokio::test]
    async fn browser_telemetry_apply_fails_closed_and_native_stays_local() {
        let (_dir, pool) = pool_with_app("app-1").await;
        let app = crate::apps::get_by_slug(&pool, "groceries")
            .await
            .unwrap()
            .unwrap();
        assert!(app.browser_telemetry, "the flag defaults on");

        // Native regression: no hosted adapter, purely the local row.
        apply_browser_telemetry(&pool, None, &app, false)
            .await
            .unwrap();
        let row = crate::apps::get_by_slug(&pool, "groceries")
            .await
            .unwrap()
            .unwrap();
        assert!(!row.browser_telemetry, "native flip stays local-only");
        apply_browser_telemetry(&pool, None, &row, true)
            .await
            .unwrap();

        let (addr, _seen, server) = spawn_stub(vec![Route {
            method: "PATCH",
            path: "/api/v1/projects/p-1/settings",
            status: 403,
            body: r#"{"code":"forbidden","message":"grant does not allow this operation"}"#
                .to_string(),
            auth: None,
        }])
        .await;
        let hosted = settings_at(addr);
        let app = crate::apps::get_by_slug(&pool, "groceries")
            .await
            .unwrap()
            .unwrap();
        let err = apply_browser_telemetry(&pool, Some(&hosted), &app, false)
            .await
            .unwrap_err();
        server.abort();
        assert!(
            matches!(
                err,
                ApplyError::Platform(PlatformError::Api { status: 403, .. })
            ),
            "a provider refusal keeps its kind, got {err:?}"
        );
        let row = crate::apps::get_by_slug(&pool, "groceries")
            .await
            .unwrap()
            .unwrap();
        assert!(
            row.browser_telemetry,
            "a Noite refusal never flips the local row"
        );

        // Success path: Noite confirms, then the row follows.
        let (addr, _seen, server) = spawn_stub(vec![route(
            "PATCH",
            "/api/v1/projects/p-1/settings",
            r#"{"browserTelemetry":false}"#,
        )])
        .await;
        let hosted = settings_at(addr);
        apply_browser_telemetry(&pool, Some(&hosted), &app, false)
            .await
            .unwrap();
        server.abort();
        let row = crate::apps::get_by_slug(&pool, "groceries")
            .await
            .unwrap()
            .unwrap();
        assert!(!row.browser_telemetry, "the row follows a confirmed patch");
    }
}
