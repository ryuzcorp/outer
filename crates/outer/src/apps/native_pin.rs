//! Operator-owned native recovery pin (stack spec §7 phase 4, R0).
//!
//! `outer admin app pin-native --operation UUID` copies one *journal-owned,
//! certified* native source into a dedicated operator retention namespace.
//! The pin is deliberately separate from the portable
//! `noite-transfer-manifest-v1` artifact: that artifact is the Noite importer's
//! input, while this pin is the last-resort native recovery set an operator
//! keeps before the first forward cutover (and through the seven-day gate).
//!
//! What makes a pin trustworthy:
//!
//! - A fresh copy needs a live journal row owned by the app at `stopped` or
//!   `exported`, before activation, with the certified `--require-drain-proof`
//!   Preserve stop (`exit 0`), the durable admission fence naming this
//!   operation, every admitted write lease gone, no deploy or prefix cleanup
//!   in flight, and the shared durable intent read (console R2, D1 and native
//!   Git) at zero. A `held` app alone is not a fence.
//! - A valid orphan manifest left by a crash before `pin:manifest` is adopted
//!   at any claimable non-terminal phase; it is validation plus the missing
//!   locator, not a fresh source copy.
//! - The pin namespace is operation-bound, operator-only and empty (or an
//!   exact resumable subset of this same pin). Its authority and bucket must
//!   be distinct from the journal's artifact reader; a prefix is never a
//!   separation boundary.
//! - Every copied object is read back and verified by size, SHA-256 and the
//!   headers a restore needs. Deploy manifests and fleet key material are
//!   encrypted at rest with the existing `OUTER_SECRET` AES-256-GCM key; no
//!   plaintext secret reaches the store, a receipt, the journal or a log.
//! - The pin manifest is written last, read back, and its immutable digest,
//!   location and namespace are recorded as the `pin:manifest` journal
//!   locator. A replay loads the stored manifest, verifies every object, and
//!   returns the same receipt. A complete manifest left by a crash before that
//!   effect is validated and adopted, not overwritten.
//! - The manifest states exactly what is restorable and what is not. Reads
//!   are fence-bound, not a point-in-time snapshot. The command configures no
//!   object-lock retention and never claims one.
//!
//! The module writes no journal phase, clears no fence and deletes nothing.
//! An error leaves the journal operation and the source untouched; a partial
//! namespace is resumed by the same command, never overwritten blindly.

#[cfg(test)]
pub mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use super::export::artifact::{
    canonical_endpoint, destination_key, millis_iso, normalize_prefix, valid_object_key, valid_slug,
};
use super::export::store::{Fetched, Keys, StoreLocator, TransferError, TransferStore};
use super::{migration, App};
use crate::secrets::SecretsKey;

pub const PIN_FORMAT: &str = "outer-native-pin-v1";
pub const METADATA_FORMAT: &str = "outer-native-pin-metadata-v1";
pub const PROTECTION_SCHEME: &str = "outer-app-secret-aes256gcm-v1";
pub const PROTECTION_HEADER: &str = "x-amz-meta-outer-native-pin-protection";
pub const PREFLIGHT_EFFECT: &str = "pin:preflight";
pub const MANIFEST_EFFECT: &str = "pin:manifest";

const CLAIM_TTL: Duration = Duration::from_secs(30 * 60);
const MAX_PIN_OBJECTS: u64 = 200_000;
const MAX_PIN_MANIFEST_BYTES: usize = 64 * 1024 * 1024;
const MAX_METADATA_BYTES: usize = 16 * 1024 * 1024;
const MAX_PROTECTED_BYTES: usize = 64 * 1024 * 1024;
/// `secrets::encrypt` writes version(1) + nonce(12) + tag(16) around the
/// plaintext. Protected destination reads must allow that overhead.
const PROTECTION_OVERHEAD: usize = 1 + 12 + 16;
const MAX_PROTECTED_BLOB_BYTES: usize = MAX_PROTECTED_BYTES + PROTECTION_OVERHEAD;
const MAX_SOURCE_KEY_BYTES: usize = 4096;
/// Tenant and artifact namespaces that can never be an operator pin prefix.
const TENANT_OBJECT_PREFIXES: &[&str] = &["fleets/", "git/", "outer/"];

/// Where the operator-owned pin goes. The endpoint, bucket, prefix and keys
/// come from `OUTER_PIN_*`; `from_env` also reads `OUTER_EXPORT_ENDPOINT` and
/// `OUTER_EXPORT_BUCKET` to refuse a shared authority. Credentials are never
/// printed, journaled or included in a receipt; only the destination identity
/// appears in the locator/receipt.
#[derive(Clone)]
pub struct PinConfig {
    pub endpoint: String,
    pub bucket: String,
    /// Required, non-empty, and outside every tenant/artifact namespace.
    pub prefix: String,
    pub region: String,
    pub keys: Keys,
}

impl std::fmt::Debug for PinConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PinConfig")
            .field("endpoint", &self.endpoint)
            .field("bucket", &self.bucket)
            .field("prefix", &self.prefix)
            .field("region", &self.region)
            .field("keys", &"[redacted]")
            .finish()
    }
}

impl PinConfig {
    pub fn from_env() -> anyhow::Result<Self> {
        fn get(name: &str) -> Option<String> {
            std::env::var(name)
                .ok()
                .filter(|value| !value.trim().is_empty())
        }
        let missing = |name: &str| anyhow::anyhow!("{name} is not set");
        let endpoint = get("OUTER_PIN_ENDPOINT").ok_or_else(|| missing("OUTER_PIN_ENDPOINT"))?;
        let endpoint = canonical_endpoint(&endpoint)
            .map_err(|detail| anyhow::anyhow!("OUTER_PIN_ENDPOINT {detail}"))?;
        let bucket = get("OUTER_PIN_BUCKET").ok_or_else(|| missing("OUTER_PIN_BUCKET"))?;
        if bucket.contains('/') || bucket.chars().any(char::is_control) {
            anyhow::bail!("OUTER_PIN_BUCKET is not a bucket name");
        }
        let raw_prefix = get("OUTER_PIN_PREFIX").ok_or_else(|| missing("OUTER_PIN_PREFIX"))?;
        let prefix = normalize_prefix(Some(&raw_prefix))
            .map_err(|detail| anyhow::anyhow!("OUTER_PIN_PREFIX {detail}"))?;
        if prefix.is_empty() {
            anyhow::bail!(
                "OUTER_PIN_PREFIX must name a dedicated operator namespace, not the bucket root"
            );
        }
        validate_operator_prefix(&prefix)
            .map_err(|detail| anyhow::anyhow!("OUTER_PIN_PREFIX {detail}"))?;
        let access_key_id =
            get("OUTER_PIN_ACCESS_KEY_ID").ok_or_else(|| missing("OUTER_PIN_ACCESS_KEY_ID"))?;
        let secret_access_key = get("OUTER_PIN_SECRET_ACCESS_KEY")
            .ok_or_else(|| missing("OUTER_PIN_SECRET_ACCESS_KEY"))?;

        // The journal's artifact labels are the primary identity check in
        // `pin_native_app`. If the operator also configured the artifact
        // destination here, its endpoint/bucket must parse and be disjoint
        // from the pin's authority/bucket. Never trust a shared prefix.
        let export_endpoint = get("OUTER_EXPORT_ENDPOINT")
            .map(|raw| {
                canonical_endpoint(&raw)
                    .map_err(|detail| anyhow::anyhow!("OUTER_EXPORT_ENDPOINT {detail}"))
            })
            .transpose()?;
        let export_bucket = get("OUTER_EXPORT_BUCKET");
        match (export_endpoint, export_bucket) {
            (Some(export_endpoint), Some(export_bucket)) => {
                validate_authority_separation(&endpoint, &bucket, &export_endpoint, &export_bucket)
                    .map_err(|detail| anyhow::anyhow!("OUTER_PIN_BUCKET/ENDPOINT {detail}"))?;
                if get("OUTER_PIN_ACCESS_KEY_ID") == get("OUTER_EXPORT_ACCESS_KEY_ID") {
                    tracing::warn!(
                        "OUTER_PIN_ACCESS_KEY_ID equals OUTER_EXPORT_ACCESS_KEY_ID; \
                         the pin namespace must be protected by its bucket policy"
                    );
                }
            }
            (None, None) => {}
            _ => {
                anyhow::bail!("OUTER_EXPORT_ENDPOINT and OUTER_EXPORT_BUCKET must be set together")
            }
        }

        Ok(Self {
            endpoint,
            bucket,
            prefix,
            region: get("OUTER_PIN_REGION").unwrap_or_else(|| "auto".to_string()),
            keys: Keys::new(
                access_key_id,
                secret_access_key,
                get("OUTER_PIN_SESSION_TOKEN"),
            ),
        })
    }

    pub fn store(&self) -> anyhow::Result<TransferStore> {
        TransferStore::new(
            StoreLocator {
                endpoint: self.endpoint.clone(),
                bucket: self.bucket.clone(),
                region: self.region.clone(),
            },
            self.keys.clone(),
        )
    }

    pub fn view(&self) -> PinDestination {
        PinDestination {
            endpoint: self.endpoint.clone(),
            bucket: self.bucket.clone(),
            prefix: self.prefix.clone(),
        }
    }
}

fn valid_source_key(key: &str) -> bool {
    !key.is_empty() && key.len() <= MAX_SOURCE_KEY_BYTES && !key.chars().any(char::is_control)
}

fn validate_operator_prefix(prefix: &str) -> Result<(), String> {
    for tenant in TENANT_OBJECT_PREFIXES {
        if prefix == tenant.trim_end_matches('/') || prefix.starts_with(tenant) {
            return Err(format!(
                "{prefix:?} is inside a tenant/artifact namespace; use a dedicated operator prefix"
            ));
        }
    }
    Ok(())
}

fn validate_authority_separation(
    endpoint: &str,
    bucket: &str,
    artifact_endpoint: &str,
    artifact_bucket: &str,
) -> Result<(), String> {
    if endpoint == artifact_endpoint && bucket == artifact_bucket {
        return Err(format!(
            "the pin destination {endpoint}/{bucket} is the artifact reader; choose a \
             distinct bucket or authority"
        ));
    }
    Ok(())
}

/// The source/deployment handles one pin needs.
pub struct PinContext<'a> {
    pub pool: &'a SqlitePool,
    /// The metadata-capable plane over Outer's bucket.
    pub source_store: &'a TransferStore,
    pub git: &'a crate::platform::git::GitConfig,
    pub secrets_key: &'a SecretsKey,
    /// Large-object spool on the data volume, never the OS tmpfs.
    pub spool_dir: &'a Path,
}

struct SourceCopy<'a, 'ctx> {
    ctx: &'a PinContext<'ctx>,
    dest_store: &'a TransferStore,
    app: &'a App,
    operation_id: &'a str,
    namespace: &'a str,
    protected: bool,
    resumed: bool,
}

/// What one pin produced.
#[derive(Debug, Clone)]
pub struct Pinned {
    pub operation_id: String,
    pub receipt: PinReceipt,
    pub replay: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PinPreflight {
    endpoint: String,
    bucket: String,
    prefix: String,
    app_id: String,
    slug: String,
    operation_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PinLocator {
    endpoint: String,
    bucket: String,
    prefix: String,
    namespace: String,
    manifest_key: String,
    app_id: String,
    slug: String,
    operation_id: String,
    manifest_sha256: String,
    manifest_size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PinDestination {
    pub endpoint: String,
    pub bucket: String,
    pub prefix: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PinSource {
    pub endpoint: String,
    pub bucket: String,
    pub fleet_prefix: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FenceView {
    pub phase: String,
    pub fence_epoch: Option<i64>,
    pub stop_exit_code: Option<i64>,
    pub stop_completed_at: Option<i64>,
    pub admission_operation_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Protection {
    pub scheme: String,
    pub app_id: String,
    /// The exact AES-GCM AAD name (`native-pin:<operation>:<source_key>`).
    pub aad_name: String,
    pub plaintext_size: u64,
    pub plaintext_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PinObject {
    pub kind: String,
    /// The source key; absent for the generated Git bundle.
    pub source_key: Option<String>,
    pub key: String,
    /// The stored object's size and SHA-256 (ciphertext for protected keys).
    pub size: u64,
    pub sha256: String,
    /// Headers read back from the pin store.
    pub headers: BTreeMap<String, String>,
    /// The source headers before protection, for an exact restore.
    pub source_headers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protection: Option<Protection>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GitView {
    pub state: String,
    pub key: Option<String>,
    pub head: Option<String>,
    pub refs: BTreeMap<String, String>,
    pub size: Option<u64>,
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SnapshotView {
    pub atomic: bool,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RetentionView {
    /// Never true unless the store itself enforces and the operator configured
    /// object lock. This command does not.
    pub object_lock: bool,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PinCounts {
    /// Every entry in `objects`: source objects plus the metadata snapshot and
    /// the generated Git bundle.
    pub objects: u64,
    pub bytes: u64,
    /// Source objects encrypted with the existing app-secret AES-256-GCM key.
    pub protected: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PinManifest {
    pub format: String,
    pub operation_id: String,
    pub app_id: String,
    pub slug: String,
    pub captured_at: String,
    pub source: PinSource,
    pub destination: PinDestination,
    pub fence: FenceView,
    pub metadata: PinObject,
    pub git: GitView,
    pub objects: Vec<PinObject>,
    pub counts: PinCounts,
    pub snapshot: SnapshotView,
    pub retention: RetentionView,
    pub guaranteed: Vec<String>,
    pub excluded: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PinReceipt {
    pub format: String,
    pub snapshot: SnapshotView,
    pub operation_id: String,
    pub app_id: String,
    pub slug: String,
    pub destination: PinDestination,
    pub manifest_key: String,
    pub manifest_sha256: String,
    pub manifest_size: u64,
    pub metadata_key: String,
    pub metadata_sha256: String,
    pub metadata_size: u64,
    pub objects: u64,
    pub bytes: u64,
    pub protected: u64,
    pub git: GitView,
    pub fence: FenceView,
    pub retention: RetentionView,
    pub guaranteed: Vec<String>,
    pub excluded: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum PinError {
    #[error("operation {0:?} does not exist")]
    OperationNotFound(String),
    #[error("operation {operation_id} belongs to app {actual}, not {expected}")]
    OperationMismatch {
        operation_id: String,
        expected: String,
        actual: String,
    },
    #[error("app {slug:?} is not a native app")]
    NotNative { slug: String },
    #[error(
        "operation {operation_id} is {phase}; a native pin runs only at stopped or \
         exported, before activation"
    )]
    Phase { operation_id: String, phase: String },
    #[error("operation {operation_id} has no certified Preserve stop: {detail}")]
    StopNotCertified {
        operation_id: String,
        detail: String,
    },
    #[error("operation {operation_id} does not own the live admission fence: {detail}")]
    FenceNotOwned {
        operation_id: String,
        detail: String,
    },
    #[error("app {slug:?} still has {count} admitted write lease(s); the drain is incomplete")]
    LeaseNotDrained { slug: String, count: u64 },
    #[error("a deploy for {slug:?} is still in flight")]
    DeployInFlight { slug: String },
    #[error("a prefix cleanup for {slug:?} is pending")]
    CleanupInFlight { slug: String },
    #[error("the zero-mutation barrier is unavailable: {detail}")]
    BarrierUnavailable { detail: String },
    #[error("{count} unsettled source mutation intent(s) remain for {slug:?}")]
    IntentsUnsettled { slug: String, count: u64 },
    #[error("the operation has no usable artifact destination: {detail}")]
    ArtifactUnknown { detail: String },
    #[error(
        "the pin destination {endpoint}/{bucket} is the artifact reader; choose a distinct bucket or authority"
    )]
    ArtifactOverlap { endpoint: String, bucket: String },
    #[error(
        "the pin location changed from {expected} to {actual}; resume under the original locator"
    )]
    LocationChanged { expected: String, actual: String },
    #[error("pin namespace {namespace:?} is dirty: {detail}")]
    Dirty { namespace: String, detail: String },
    #[error("the pin exceeds a bound: {detail}")]
    Bounds { detail: String },
    #[error("the native source changed during the pin: {detail}")]
    SourceChanged { detail: String },
    #[error("app secret {name:?} cannot be decrypted with the current OUTER_SECRET/AAD")]
    SecretUnreadable { name: String },
    #[error("cell {cell:?} has durable objects but no own.json owner record")]
    OwnerMissing { cell: String },
    #[error("cell {cell:?} has an invalid own.json: {detail}")]
    OwnerInvalid { cell: String, detail: String },
    #[error("the copied {what:?} bytes do not match the metadata snapshot")]
    ByteMismatch { what: String },
    #[error("protected pin object {key:?} failed verification: {detail}")]
    ProtectedMismatch { key: String, detail: String },
    #[error("pin manifest {key:?} is unreadable or inconsistent: {detail}")]
    ManifestDamaged { key: String, detail: String },
    #[error("configuration: {0}")]
    Config(String),
    #[error(transparent)]
    Transfer(#[from] TransferError),
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

impl From<sqlx::Error> for PinError {
    fn from(error: sqlx::Error) -> Self {
        Self::Internal(error.into())
    }
}

fn internal(error: impl Into<anyhow::Error>) -> PinError {
    PinError::Internal(error.into())
}

/// The exact recovery guarantees the pin manifest carries. Keep these
/// statements true in code; a change here is a contract change.
fn guaranteed(slug: &str) -> Vec<String> {
    vec![
        format!(
            "every object under fleets/{slug}/cells/ (including own.json, LTX and \
             __D1Database cells), byte-identical with its preserved headers"
        ),
        format!("every object under fleets/{slug}/kv/blobs/ and kv/blobs-v2/"),
        format!("every object under fleets/{slug}/r2/"),
        format!(
            "every object under fleets/{slug}/deploy/ and deploy-blobs/ (pointer, \
             manifests, bundles, assets and images); deploy manifests are AES-256-GCM \
             encrypted and recorded with their plaintext digest"
        ),
        format!(
            "fleets/{slug}/wake/ and legacy wake-* only when a wake format marker is \
             present; otherwise wake state is excluded and re-seeded from cells/"
        ),
        format!("fleets/{slug}/fleet/** (may carry fleet key material; encrypted in the pin)"),
        "the authoritative git/{slug} WAL manifest and every pointed live bundle \
         when present (main and preview); mirror-only refs are not claimed"
            .to_string(),
        "a typed logical metadata snapshot: app row, owner and plan, collaborators, \
         domains, encrypted app-secret ciphertext, lifecycle policy and cron entries, \
         and the live deploy pointer and D1 declarations"
            .to_string(),
        "protected values and app-secret ciphertext restore only with the same \
         OUTER_SECRET that was active at pin time, and app-secret ciphertext also \
         only into the same app id; no key id or rotation support exists, so retire \
         every pin before discarding that key"
            .to_string(),
    ]
}

fn excluded(slug: &str) -> Vec<String> {
    vec![
        format!(
            "fleets/{slug}/nodes/** and node-cells/** (node leases and legacy markers; \
             re-created by the destination)"
        ),
        format!("fleets/{slug}/log/** and telemetry/** (logs and OTel data, not tenant state)"),
        format!("fleets/{slug}/drain/** and probe/** (handoff and probe ephemera)"),
        format!("fleets/{slug}/fleet/capacity-v1.json (capacity sample)"),
        "Git reflogs, stashes, unreachable objects and per-repository config (a bundle \
         carries refs and reachable objects only)"
            .to_string(),
        "live process and request state, in-flight requests, fleet child memory and \
         local worktrees"
            .to_string(),
        "traffic metrics, usage/billing rows and other platform analytics".to_string(),
        "Cloudflare custom-hostname state beyond the app_domain rows".to_string(),
        "any object outside the app's fleet prefix and Git mirror".to_string(),
    ]
}

const SNAPSHOT_DETAIL: &str = "fence-bound object reads, not an atomic point-in-time \
snapshot: a write admitted before the durable fence could land while the copy runs; \
the pin is taken before activation and must be re-verified before any reverse restore";

const RETENTION_DETAIL: &str = "operator-managed namespace only; this command does not \
configure or verify object-lock/retention, so it makes no object-lock claim";

struct PinStart {
    operation_id: String,
    namespace: String,
    manifest_key: String,
}

enum PinEntry {
    Replay(Box<Pinned>),
    Fresh(PinStart),
}

fn validate_destination_shape(destination: &PinDestination) -> Result<(), PinError> {
    let normalized_prefix = normalize_prefix(Some(&destination.prefix))
        .map_err(|detail| PinError::Config(format!("pin prefix {detail}")))?;
    if destination.prefix.is_empty() || normalized_prefix != destination.prefix {
        return Err(PinError::Config(
            "the pin destination prefix must be a non-empty, normalized operator prefix".into(),
        ));
    }
    validate_operator_prefix(&destination.prefix)
        .map_err(|detail| PinError::Config(format!("pin prefix {detail}")))
}

/// Validate the operator pin configuration against a live operation without
/// touching the source, the journal or the pin namespace. A move calls this
/// before its export can fence and stop the source, so a typo cannot cost the
/// source its serving process.
pub async fn validate_pin_destination(
    pool: &SqlitePool,
    destination: &PinDestination,
    operation_id: &str,
) -> Result<(), PinError> {
    validate_destination_shape(destination)?;
    let op = migration::get(pool, operation_id)
        .await?
        .ok_or_else(|| PinError::OperationNotFound(operation_id.to_string()))?;
    let artifact = artifact_destination(&op)?;
    validate_pin_separation(destination, &artifact)
}

async fn pin_entry(
    ctx: &PinContext<'_>,
    app: &App,
    destination: &PinDestination,
    dest_store: &TransferStore,
    operation_id: &str,
) -> Result<PinEntry, PinError> {
    validate_destination_shape(destination)?;
    prepare_spool_dir(ctx.spool_dir)?;

    let op = migration::get(ctx.pool, operation_id)
        .await?
        .ok_or_else(|| PinError::OperationNotFound(operation_id.to_string()))?;
    if op.app_id != app.id {
        return Err(PinError::OperationMismatch {
            operation_id: operation_id.to_string(),
            expected: app.id.clone(),
            actual: op.app_id,
        });
    }
    if !valid_slug(&app.slug) {
        return Err(PinError::Config(format!("invalid slug {:?}", app.slug)));
    }

    // A recorded manifest is an immutable pin. Replaying it only reads the
    // operator namespace at its recorded locator; it does not need the source,
    // the fence or a claim, so the pin stays verifiable after the operation
    // moves on or the app is later hosted.
    if let Some(locator) = recorded_pin(ctx.pool, operation_id).await? {
        require_same_location(destination, &locator)?;
        let receipt = replay_pin(ctx, app, dest_store, &locator, &op).await?;
        return Ok(PinEntry::Replay(Box::new(Pinned {
            operation_id: operation_id.to_string(),
            receipt,
            replay: true,
        })));
    }

    let artifact = artifact_destination(&op)?;
    validate_pin_separation(destination, &artifact)?;
    // The namespace is journal-owned, so an orphan manifest stays findable
    // even if the app row was renamed before the retry.
    let namespace = pin_namespace(destination, &op.slug, operation_id);
    let manifest_key = destination_key(&namespace, "manifest.json");
    let pre_listed = dest_store.list(&namespace).await?;
    let has_orphan = pre_listed.iter().any(|key| key == &manifest_key);

    if !has_orphan
        && !matches!(
            op.phase,
            migration::Phase::Stopped | migration::Phase::Exported
        )
    {
        return Err(PinError::Phase {
            operation_id: operation_id.to_string(),
            phase: op.phase.as_str().to_string(),
        });
    }
    Ok(PinEntry::Fresh(PinStart {
        operation_id: operation_id.to_string(),
        namespace,
        manifest_key,
    }))
}

/// Pin one native app's certified source for `operation_id`.
pub async fn pin_native_app(
    ctx: PinContext<'_>,
    app: &App,
    destination: &PinDestination,
    dest_store: &TransferStore,
    operation_id: &str,
) -> Result<Pinned, PinError> {
    match pin_entry(&ctx, app, destination, dest_store, operation_id).await? {
        PinEntry::Replay(pinned) => Ok(*pinned),
        PinEntry::Fresh(start) => {
            let pool = ctx.pool;
            let instance = instance_id();
            let claim = claim_operation(pool, operation_id, &instance).await?;
            let mut heartbeat_task = Some(spawn_heartbeat(
                pool.clone(),
                operation_id.to_string(),
                claim.clone(),
            ));
            let result = pin_fresh_claimed(
                ctx,
                &app.id,
                destination,
                dest_store,
                start,
                &claim,
                &mut heartbeat_task,
            )
            .await;
            if let Some(task) = heartbeat_task.take() {
                task.abort();
            }
            let _ = migration::release_claim(pool, operation_id, &claim).await;
            result
        }
    }
}

/// Pin under a caller's live operation claim. The move already owns the
/// operation for its export-import sequence, so this borrows that exact claim
/// instead of contending for a second generation, and it never releases it.
pub async fn pin_native_app_with_claim(
    ctx: PinContext<'_>,
    app: &App,
    destination: &PinDestination,
    dest_store: &TransferStore,
    operation_id: &str,
    claim: &migration::Claim,
) -> Result<Pinned, PinError> {
    match pin_entry(&ctx, app, destination, dest_store, operation_id).await? {
        PinEntry::Replay(pinned) => Ok(*pinned),
        PinEntry::Fresh(start) => {
            let mut heartbeat_task = Some(spawn_heartbeat(
                ctx.pool.clone(),
                operation_id.to_string(),
                claim.clone(),
            ));
            let result = pin_fresh_claimed(
                ctx,
                &app.id,
                destination,
                dest_store,
                start,
                claim,
                &mut heartbeat_task,
            )
            .await;
            if let Some(task) = heartbeat_task.take() {
                task.abort();
            }
            result
        }
    }
}

async fn pin_fresh_claimed(
    ctx: PinContext<'_>,
    app_id: &str,
    destination: &PinDestination,
    dest_store: &TransferStore,
    start: PinStart,
    claim: &migration::Claim,
    heartbeat_task: &mut Option<tokio::task::JoinHandle<Result<(), PinError>>>,
) -> Result<Pinned, PinError> {
    let PinStart {
        operation_id,
        namespace,
        manifest_key,
    } = start;
    let operation_id = operation_id.as_str();
    // Re-read after the claim: another process may have moved the row.
    let app = crate::apps::get_by_id(ctx.pool, app_id)
        .await?
        .ok_or_else(|| PinError::Internal(anyhow::anyhow!("app {app_id} vanished")))?;
    let op = migration::get(ctx.pool, operation_id)
        .await?
        .ok_or_else(|| PinError::OperationNotFound(operation_id.to_string()))?;

    // A crash can leave a complete manifest before its journal locator.
    // Validate it exactly like a replay, then record the locator from the
    // readback instead of copying the source again. This is verification
    // plus one append-only effect, so it needs a claimable non-terminal
    // operation; a terminal operation without a locator cannot be adopted
    // because the journal refuses a late claim.
    let listed_now = dest_store.list(&namespace).await?;
    if listed_now.iter().any(|key| key == &manifest_key) {
        let receipt =
            adopt_orphan_manifest(&ctx, &app, dest_store, destination, &namespace, &op, claim)
                .await?;
        return Ok(Pinned {
            operation_id: operation_id.to_string(),
            receipt,
            replay: true,
        });
    }

    if !matches!(
        op.phase,
        migration::Phase::Stopped | migration::Phase::Exported
    ) {
        return Err(PinError::Phase {
            operation_id: operation_id.to_string(),
            phase: op.phase.as_str().to_string(),
        });
    }
    if app.slug != op.slug {
        return Err(PinError::SourceChanged {
            detail: format!(
                "app slug {:?} no longer matches the journal operation slug {:?}; \
                     a first pin must use the recorded slug",
                app.slug, op.slug
            ),
        });
    }
    if app.platform != crate::platform::PlatformKind::Native {
        return Err(PinError::NotNative {
            slug: app.slug.clone(),
        });
    }
    let preflight = recorded_preflight(ctx.pool, operation_id).await?;
    if let Some(preflight) = preflight.as_ref() {
        require_same_location(destination, preflight)?;
        if preflight.app_id != app.id
            || preflight.slug != app.slug
            || preflight.operation_id != op.operation_id
        {
            return Err(PinError::LocationChanged {
                expected: format!(
                    "{}:{}:{}",
                    preflight.operation_id, preflight.slug, preflight.app_id
                ),
                actual: format!("{}:{}:{}", op.operation_id, app.slug, app.id),
            });
        }
    }
    require_certified_source(ctx.pool, &app, &op).await?;
    require_zero_intents(ctx.pool, &app).await?;

    let inventory = source_inventory(ctx.source_store, &app.slug).await?;
    let git = read_git_wal(ctx.source_store, ctx.git, &app.slug, &inventory).await?;
    let metadata = build_metadata(&ctx, &app.id, &op, &inventory).await?;
    let metadata_bytes =
        serde_json::to_vec_pretty(&metadata).map_err(|error| PinError::Internal(error.into()))?;
    if metadata_bytes.len() > MAX_METADATA_BYTES {
        return Err(PinError::Bounds {
            detail: format!(
                "the metadata snapshot is {} bytes, above the {MAX_METADATA_BYTES}-byte bound",
                metadata_bytes.len()
            ),
        });
    }
    let metadata_aad = metadata_protection_name(operation_id);
    let metadata_cipher =
        crate::secrets::encrypt(ctx.secrets_key, &app.id, &metadata_aad, &metadata_bytes);
    let metadata_protection = Protection {
        scheme: PROTECTION_SCHEME.to_string(),
        app_id: app.id.clone(),
        aad_name: metadata_aad,
        plaintext_size: metadata_bytes.len() as u64,
        plaintext_sha256: super::export::store::sha256_hex(&metadata_bytes),
    };
    let metadata_key = destination_key(&namespace, "metadata.json.enc");
    let metadata_headers = generated_headers(
        "application/octet-stream",
        &[
            ("x-amz-meta-outer-native-pin-kind", "metadata"),
            (PROTECTION_HEADER, PROTECTION_SCHEME),
        ],
    );
    ensure_pin_key(&metadata_key)?;
    let listed = dest_store.list(&namespace).await?;
    let resumed = preflight.is_some();
    if !listed.is_empty() && !resumed {
        return Err(PinError::Dirty {
            namespace: namespace.clone(),
            detail: "the namespace holds objects from no recorded pin attempt".into(),
        });
    }
    validate_partial_listing(&ctx, &namespace, &listed, &inventory, &app).await?;
    if !resumed {
        let preflight = PinPreflight {
            endpoint: destination.endpoint.clone(),
            bucket: destination.bucket.clone(),
            prefix: destination.prefix.clone(),
            app_id: app.id.clone(),
            slug: app.slug.clone(),
            operation_id: op.operation_id.clone(),
        };
        let detail =
            serde_json::to_string(&preflight).map_err(|error| PinError::Internal(error.into()))?;
        migration::record_effect(
            ctx.pool,
            operation_id,
            claim,
            PREFLIGHT_EFFECT,
            Some(&detail),
        )
        .await
        .map_err(internal)?;
    }

    let mut objects: Vec<PinObject> = Vec::new();
    let mut bytes_total = 0_u64;
    let mut protected_total = 0_u64;

    // Metadata first: it is the typed logical half of the recovery set,
    // encrypted as one object so owner/collaborator emails, access hashes,
    // domain ids and secret ciphertext never sit in a readable payload.
    let metadata_object = match existing_bytes(
        dest_store,
        &metadata_key,
        MAX_METADATA_BYTES.saturating_add(64),
    )
    .await?
    {
        Some((bytes, fetched)) => {
            let expected = super::export::store::header_map(&metadata_headers);
            if fetched.header_map() != expected {
                return Err(PinError::SourceChanged {
                    detail: "the stored metadata object lost its pin headers".into(),
                });
            }
            let plaintext = crate::secrets::decrypt(
                ctx.secrets_key,
                &metadata_protection.app_id,
                &metadata_protection.aad_name,
                &bytes,
            )
            .map_err(|_| PinError::SecretUnreadable {
                name: "metadata".to_string(),
            })?;
            if plaintext != metadata_bytes {
                return Err(PinError::SourceChanged {
                    detail: "the logical metadata snapshot differs from the stored pin".into(),
                });
            }
            object_from_fetched(
                "metadata",
                None,
                metadata_key.clone(),
                &fetched,
                fetched.header_map(),
                Some(metadata_protection.clone()),
            )
        }
        None => {
            let stored = dest_store
                .put_bytes(&metadata_key, &metadata_cipher, &metadata_headers)
                .await?;
            let readback = readback_bounded(
                dest_store,
                &metadata_key,
                MAX_METADATA_BYTES.saturating_add(64),
                stored.size,
                &stored.sha256,
                &metadata_headers,
            )
            .await?;
            object_from_fetched(
                "metadata",
                None,
                metadata_key.clone(),
                &readback,
                readback.header_map(),
                Some(metadata_protection.clone()),
            )
        }
    };
    bytes_total = checked_bytes(bytes_total, metadata_object.size)?;
    if metadata_object.protection.is_some() {
        protected_total = protected_total.saturating_add(1);
    }
    objects.push(metadata_object);

    // Source objects: exact bytes and headers; only known secret-bearing
    // deploy/fleet documents are protected.
    for (index, (source_key, kind)) in inventory.iter().enumerate() {
        let protected = is_protected_key(&app.slug, source_key);
        let copy = SourceCopy {
            ctx: &ctx,
            dest_store,
            app: &app,
            operation_id,
            namespace: &namespace,
            protected,
            resumed,
        };
        let object = copy_or_verify_source(&copy, source_key, kind).await?;
        if object.protection.is_some() {
            protected_total = protected_total.saturating_add(1);
        }
        bytes_total = checked_bytes(bytes_total, object.size)?;
        objects.push(object);
        if index % 25 == 24 {
            heartbeat(ctx.pool, operation_id, claim).await?;
            check_heartbeat(heartbeat_task).await?;
        }
    }

    // The Git WAL is copied as authoritative bucket objects (manifest +
    // pointed live bundles), independently of the local mirror.
    let git_view = git.unwrap_or_else(|| GitView {
        state: "empty".to_string(),
        key: None,
        head: None,
        refs: BTreeMap::new(),
        size: None,
        sha256: None,
    });
    if git_view.key.is_some() {
        heartbeat(ctx.pool, operation_id, claim).await?;
    }

    bind_copied_bytes(&metadata, &objects)?;

    // The stored Git WAL must still name exactly the copied manifest and
    // bundles before the pin becomes publishable.
    verify_git_wal(dest_store, &git_view, &objects).await?;

    // Stability gate: re-list the source and re-read Git refs after the
    // copy. A changed key set or ref map fails before the manifest exists.
    let after = source_inventory(ctx.source_store, &app.slug).await?;
    if after != inventory {
        return Err(PinError::SourceChanged {
            detail: "the source object inventory changed while the pin ran".into(),
        });
    }
    let metadata_after = build_metadata(&ctx, &app.id, &op, &inventory).await?;
    let metadata_after_bytes = serde_json::to_vec_pretty(&metadata_after)
        .map_err(|error| PinError::Internal(error.into()))?;
    if metadata_after_bytes != metadata_bytes {
        return Err(PinError::SourceChanged {
            detail: "the logical metadata snapshot changed while the pin ran".into(),
        });
    }
    let git_after = read_git_wal(ctx.source_store, ctx.git, &app.slug, &inventory).await?;
    require_stable_git_wal(&git_view, git_after.as_ref())?;
    require_certified_source(ctx.pool, &app, &op).await?;
    require_zero_intents(ctx.pool, &app).await?;
    heartbeat(ctx.pool, operation_id, claim).await?;
    check_heartbeat(heartbeat_task).await?;

    objects.sort_by(|a, b| a.key.cmp(&b.key));
    let counts = PinCounts {
        objects: u64::try_from(objects.len()).unwrap_or(u64::MAX),
        bytes: bytes_total,
        protected: protected_total,
    };
    let expected: BTreeSet<String> = objects.iter().map(|object| object.key.clone()).collect();
    let listed_now: BTreeSet<String> = dest_store.list(&namespace).await?.into_iter().collect();
    if listed_now != expected {
        return Err(PinError::Dirty {
            namespace: namespace.clone(),
            detail: "the namespace gained objects that are not part of this pin".into(),
        });
    }
    let manifest = PinManifest {
        format: PIN_FORMAT.to_string(),
        operation_id: operation_id.to_string(),
        app_id: app.id.clone(),
        slug: app.slug.clone(),
        captured_at: millis_iso(op.stop_completed_at.unwrap_or(op.created_at)),
        source: PinSource {
            endpoint: ctx.source_store.locator().endpoint.clone(),
            bucket: ctx.source_store.locator().bucket.clone(),
            fleet_prefix: format!("fleets/{}/", app.slug),
        },
        destination: destination.clone(),
        fence: fence_view(&op),
        metadata: objects
            .iter()
            .find(|object| object.kind == "metadata")
            .cloned()
            .ok_or_else(|| PinError::ManifestDamaged {
                key: metadata_key.clone(),
                detail: "metadata entry missing from the pin plan".into(),
            })?,
        git: git_view,
        objects,
        counts,
        snapshot: SnapshotView {
            atomic: false,
            detail: SNAPSHOT_DETAIL.to_string(),
        },
        retention: RetentionView {
            object_lock: false,
            detail: RETENTION_DETAIL.to_string(),
        },
        guaranteed: guaranteed(&app.slug),
        excluded: excluded(&app.slug),
    };
    let manifest_bytes =
        serde_json::to_vec_pretty(&manifest).map_err(|error| PinError::Internal(error.into()))?;
    if manifest_bytes.len() > MAX_PIN_MANIFEST_BYTES {
        return Err(PinError::Bounds {
            detail: format!(
                "the pin manifest is {} bytes, above the {MAX_PIN_MANIFEST_BYTES}-byte bound",
                manifest_bytes.len()
            ),
        });
    }
    // The manifest is the last write. A crash before it leaves a
    // resumable prefix; a crash after it leaves a verifiable pin.
    ensure_pin_key(&manifest_key)?;
    let manifest_headers = manifest_headers();
    let stored = dest_store
        .put_bytes(&manifest_key, &manifest_bytes, &manifest_headers)
        .await?;
    let readback = readback_bounded(
        dest_store,
        &manifest_key,
        MAX_PIN_MANIFEST_BYTES,
        stored.size,
        &stored.sha256,
        &manifest_headers,
    )
    .await?;
    if readback.sha256 != stored.sha256 || readback.size != stored.size {
        return Err(PinError::ManifestDamaged {
            key: manifest_key.clone(),
            detail: "the manifest readback does not match the write".into(),
        });
    }
    record_pin_locator(
        ctx.pool,
        claim,
        destination,
        &namespace,
        &readback.sha256,
        readback.size,
        &op,
    )
    .await?;
    Ok(Pinned {
        operation_id: operation_id.to_string(),
        receipt: receipt_from_manifest(&manifest, &manifest_key, &readback),
        replay: false,
    })
}

fn checked_bytes(total: u64, size: u64) -> Result<u64, PinError> {
    total.checked_add(size).ok_or_else(|| PinError::Bounds {
        detail: "the pin byte total overflows u64".into(),
    })
}

fn artifact_destination(
    op: &migration::Operation,
) -> Result<super::export::artifact::DestinationView, PinError> {
    if op.destination != "artifact" {
        return Err(PinError::ArtifactUnknown {
            detail: format!(
                "the operation destination is {:?}, not artifact",
                op.destination
            ),
        });
    }
    let raw: super::export::artifact::DestinationView =
        serde_json::from_value(op.dest_labels.clone()).map_err(|error| {
            PinError::ArtifactUnknown {
                detail: format!("the journal artifact labels do not parse: {error}"),
            }
        })?;
    let endpoint =
        canonical_endpoint(&raw.endpoint).map_err(|detail| PinError::ArtifactUnknown { detail })?;
    if raw.bucket.trim().is_empty()
        || raw.bucket.contains('/')
        || raw.bucket.chars().any(char::is_control)
    {
        return Err(PinError::ArtifactUnknown {
            detail: "the journal artifact bucket is not a bucket name".into(),
        });
    }
    let prefix =
        normalize_prefix(Some(&raw.prefix)).map_err(|detail| PinError::ArtifactUnknown {
            detail: format!("journal artifact prefix {detail}"),
        })?;
    Ok(super::export::artifact::DestinationView {
        endpoint,
        bucket: raw.bucket,
        prefix,
    })
}

fn validate_pin_separation(
    destination: &PinDestination,
    artifact: &super::export::artifact::DestinationView,
) -> Result<(), PinError> {
    validate_authority_separation(
        &destination.endpoint,
        &destination.bucket,
        &artifact.endpoint,
        &artifact.bucket,
    )
    .map_err(|_| PinError::ArtifactOverlap {
        endpoint: destination.endpoint.clone(),
        bucket: destination.bucket.clone(),
    })
}

fn require_same_location<T: LocationView>(
    destination: &PinDestination,
    recorded: &T,
) -> Result<(), PinError> {
    if destination.endpoint != recorded.endpoint()
        || destination.bucket != recorded.bucket()
        || destination.prefix != recorded.prefix()
    {
        return Err(PinError::LocationChanged {
            expected: format!(
                "{}/{}/{}",
                recorded.endpoint(),
                recorded.bucket(),
                recorded.prefix()
            ),
            actual: format!(
                "{}/{}/{}",
                destination.endpoint, destination.bucket, destination.prefix
            ),
        });
    }
    Ok(())
}

trait LocationView {
    fn endpoint(&self) -> &str;
    fn bucket(&self) -> &str;
    fn prefix(&self) -> &str;
}

impl LocationView for PinLocator {
    fn endpoint(&self) -> &str {
        &self.endpoint
    }
    fn bucket(&self) -> &str {
        &self.bucket
    }
    fn prefix(&self) -> &str {
        &self.prefix
    }
}

impl LocationView for PinPreflight {
    fn endpoint(&self) -> &str {
        &self.endpoint
    }
    fn bucket(&self) -> &str {
        &self.bucket
    }
    fn prefix(&self) -> &str {
        &self.prefix
    }
}

fn pin_namespace(destination: &PinDestination, slug: &str, operation_id: &str) -> String {
    destination_key(
        &destination.prefix,
        &format!("native-pin-v1/{slug}/{operation_id}"),
    )
}

fn instance_id() -> String {
    format!(
        "native-pin-{}-{}",
        super::export::actor_host(),
        std::process::id()
    )
}

async fn claim_operation(
    pool: &SqlitePool,
    operation_id: &str,
    instance: &str,
) -> Result<migration::Claim, PinError> {
    match migration::claim(pool, operation_id, instance, CLAIM_TTL).await {
        Ok(claim) => Ok(claim),
        Err(migration::ClaimError::StaleOwner { generation }) => {
            migration::takeover(pool, operation_id, instance, generation, CLAIM_TTL)
                .await
                .map_err(|error| PinError::Internal(error.into()))
        }
        Err(error) => Err(PinError::Internal(error.into())),
    }
}

async fn heartbeat(
    pool: &SqlitePool,
    operation_id: &str,
    claim: &migration::Claim,
) -> Result<(), PinError> {
    migration::heartbeat(pool, operation_id, claim, CLAIM_TTL)
        .await
        .map(|_| ())
        .map_err(internal)
}

fn spawn_heartbeat(
    pool: SqlitePool,
    operation_id: String,
    claim: migration::Claim,
) -> tokio::task::JoinHandle<Result<(), PinError>> {
    tokio::spawn(async move {
        let period = CLAIM_TTL / 3;
        loop {
            tokio::time::sleep(period).await;
            migration::heartbeat(&pool, &operation_id, &claim, CLAIM_TTL)
                .await
                .map_err(internal)?;
        }
    })
}

async fn check_heartbeat(
    task: &mut Option<tokio::task::JoinHandle<Result<(), PinError>>>,
) -> Result<(), PinError> {
    let finished = task.as_ref().is_some_and(|handle| handle.is_finished());
    if finished {
        let handle = task.take().expect("checked above");
        return match handle.await {
            Ok(result) => result,
            Err(error) => Err(internal(error)),
        };
    }
    Ok(())
}

fn fence_view(op: &migration::Operation) -> FenceView {
    FenceView {
        phase: op.phase.as_str().to_string(),
        fence_epoch: op.fence_epoch,
        stop_exit_code: op.stop_exit_code,
        stop_completed_at: op.stop_completed_at,
        admission_operation_id: op.operation_id.clone(),
    }
}

fn receipt_from_manifest(
    manifest: &PinManifest,
    manifest_key: &str,
    readback: &Fetched,
) -> PinReceipt {
    PinReceipt {
        format: PIN_FORMAT.to_string(),
        snapshot: manifest.snapshot.clone(),
        operation_id: manifest.operation_id.clone(),
        app_id: manifest.app_id.clone(),
        slug: manifest.slug.clone(),
        destination: manifest.destination.clone(),
        manifest_key: manifest_key.to_string(),
        manifest_sha256: readback.sha256.clone(),
        manifest_size: readback.size,
        metadata_key: manifest.metadata.key.clone(),
        metadata_sha256: manifest.metadata.sha256.clone(),
        metadata_size: manifest.metadata.size,
        objects: manifest.counts.objects,
        bytes: manifest.counts.bytes,
        protected: manifest.counts.protected,
        git: manifest.git.clone(),
        fence: manifest.fence.clone(),
        retention: manifest.retention.clone(),
        guaranteed: manifest.guaranteed.clone(),
        excluded: manifest.excluded.clone(),
    }
}

fn manifest_headers() -> Vec<(String, String)> {
    generated_headers(
        "application/json",
        &[("x-amz-meta-outer-native-pin-kind", "manifest")],
    )
}

fn generated_headers(content_type: &str, extra: &[(&str, &str)]) -> Vec<(String, String)> {
    let mut headers = vec![("content-type".to_string(), content_type.to_string())];
    for (name, value) in extra {
        headers.push((name.to_string(), value.to_string()));
    }
    headers
}

async fn existing_bytes(
    store: &TransferStore,
    key: &str,
    limit: usize,
) -> Result<Option<(Vec<u8>, Fetched)>, PinError> {
    match store.fetch_bounded_memory(key, limit).await {
        Ok((bytes, fetched)) => Ok(Some((bytes, fetched))),
        Err(TransferError::MissingSource { .. }) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

async fn readback_bounded(
    store: &TransferStore,
    key: &str,
    limit: usize,
    expected_size: u64,
    expected_sha: &str,
    expected_headers: &[(String, String)],
) -> Result<Fetched, PinError> {
    let (_, fetched) = store
        .fetch_bounded_memory(key, limit)
        .await
        .map_err(|error| PinError::ManifestDamaged {
            key: key.to_string(),
            detail: format!("readback failed: {error}"),
        })?;
    if fetched.size != expected_size || fetched.sha256 != expected_sha {
        return Err(PinError::ManifestDamaged {
            key: key.to_string(),
            detail: "readback size/SHA-256 changed".into(),
        });
    }
    if fetched.header_map() != super::export::store::header_map(expected_headers) {
        return Err(PinError::ManifestDamaged {
            key: key.to_string(),
            detail: "readback headers changed".into(),
        });
    }
    Ok(fetched)
}

fn ensure_pin_key(key: &str) -> Result<(), PinError> {
    if !valid_object_key(key) {
        return Err(PinError::Config(format!(
            "pin object key {key:?} is not a valid object key (length or shape)"
        )));
    }
    Ok(())
}

fn object_from_fetched(
    kind: &str,
    source_key: Option<&str>,
    key: String,
    fetched: &Fetched,
    source_headers: BTreeMap<String, String>,
    protection: Option<Protection>,
) -> PinObject {
    PinObject {
        kind: kind.to_string(),
        source_key: source_key.map(str::to_string),
        key,
        size: fetched.size,
        sha256: fetched.sha256.clone(),
        headers: fetched.header_map(),
        source_headers,
        protection,
    }
}

async fn copy_or_verify_source(
    copy: &SourceCopy<'_, '_>,
    source_key: &str,
    kind: &'static str,
) -> Result<PinObject, PinError> {
    let SourceCopy {
        ctx,
        dest_store,
        app,
        operation_id,
        namespace,
        protected,
        resumed,
    } = *copy;
    if protected {
        let (source_bytes, source_fetched) = match ctx
            .source_store
            .fetch_bounded_memory(source_key, MAX_PROTECTED_BYTES)
            .await
        {
            Ok(value) => value,
            Err(error) => return Err(error.into()),
        };
        let dest_key = source_object_key(namespace, source_key, &source_fetched.sha256);
        ensure_pin_key(&dest_key)?;
        let exists = if resumed {
            dest_store.exists(&dest_key).await?
        } else {
            false
        };
        let aad_name = protection_name(operation_id, source_key);
        let protection = Protection {
            scheme: PROTECTION_SCHEME.to_string(),
            app_id: app.id.clone(),
            aad_name: aad_name.clone(),
            plaintext_size: source_fetched.size,
            plaintext_sha256: source_fetched.sha256.clone(),
        };
        let mut headers = source_fetched.headers.clone();
        if headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case(PROTECTION_HEADER))
        {
            return Err(PinError::ProtectedMismatch {
                key: source_key.to_string(),
                detail: "the source object carries the reserved protection header".into(),
            });
        }
        headers.push((PROTECTION_HEADER.to_string(), PROTECTION_SCHEME.to_string()));
        headers.sort_by(|a, b| a.0.cmp(&b.0));
        if exists {
            verify_protected_existing(
                dest_store,
                &dest_key,
                app,
                ctx.secrets_key,
                &aad_name,
                &source_fetched,
                &headers,
            )
            .await?;
            let (_, readback) = dest_store
                .fetch_bounded_memory(&dest_key, MAX_PROTECTED_BLOB_BYTES)
                .await?;
            return Ok(object_from_fetched(
                kind,
                Some(source_key),
                dest_key.to_string(),
                &readback,
                source_fetched.header_map(),
                Some(protection),
            ));
        }
        let ciphertext =
            crate::secrets::encrypt(ctx.secrets_key, &app.id, &aad_name, &source_bytes);
        let stored = dest_store
            .put_bytes(&dest_key, &ciphertext, &headers)
            .await?;
        let (_, readback) = dest_store
            .fetch_bounded_memory(&dest_key, MAX_PROTECTED_BLOB_BYTES)
            .await?;
        if readback.size != stored.size || readback.sha256 != stored.sha256 {
            return Err(PinError::ProtectedMismatch {
                key: dest_key.to_string(),
                detail: "the protected object readback differs from the write".into(),
            });
        }
        if !readback.headers.iter().any(|(name, value)| {
            name.eq_ignore_ascii_case(PROTECTION_HEADER) && value == PROTECTION_SCHEME
        }) {
            return Err(PinError::ProtectedMismatch {
                key: dest_key.to_string(),
                detail: "the pin store dropped the protection metadata header".into(),
            });
        }
        Ok(object_from_fetched(
            kind,
            Some(source_key),
            dest_key.to_string(),
            &readback,
            source_fetched.header_map(),
            Some(protection),
        ))
    } else {
        let source_spool = spool_path(ctx.spool_dir, "source");
        // The destination readback needs its own path: a spooled read refuses
        // to reuse an existing file (create_new), so the source copy must not
        // be the destination's spool as well.
        let dest_spool = spool_path(ctx.spool_dir, "dest");
        let source_fetched = ctx
            .source_store
            .fetch_to_file(source_key, &source_spool)
            .await?;
        let dest_key = source_object_key(namespace, source_key, &source_fetched.sha256);
        ensure_pin_key(&dest_key)?;
        let exists = if resumed {
            dest_store.exists(&dest_key).await?
        } else {
            false
        };
        if source_fetched
            .headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case(PROTECTION_HEADER))
        {
            let _ = tokio::fs::remove_file(&source_spool).await;
            return Err(PinError::SourceChanged {
                detail: format!(
                    "source object {source_key:?} carries the reserved pin protection header"
                ),
            });
        }
        let expected = Fetched {
            size: source_fetched.size,
            sha256: source_fetched.sha256.clone(),
            headers: source_fetched.headers.clone(),
        };
        if exists {
            let actual = dest_store.fetch_to_file(&dest_key, &dest_spool).await?;
            compare_fetched(&dest_key, &expected, &actual)?;
            let _ = tokio::fs::remove_file(&source_spool).await;
            let _ = tokio::fs::remove_file(&dest_spool).await;
            return Ok(object_from_fetched(
                kind,
                Some(source_key),
                dest_key.to_string(),
                &actual,
                source_fetched.header_map(),
                None,
            ));
        }
        dest_store
            .put_file(
                &dest_key,
                &source_spool,
                source_fetched.size,
                &source_fetched.headers,
            )
            .await?;
        let actual = dest_store.fetch_to_file(&dest_key, &dest_spool).await?;
        compare_fetched(&dest_key, &expected, &actual)?;
        let _ = tokio::fs::remove_file(&source_spool).await;
        let _ = tokio::fs::remove_file(&dest_spool).await;
        Ok(object_from_fetched(
            kind,
            Some(source_key),
            dest_key.to_string(),
            &actual,
            source_fetched.header_map(),
            None,
        ))
    }
}

async fn verify_protected_existing(
    store: &TransferStore,
    key: &str,
    app: &App,
    secrets_key: &SecretsKey,
    aad_name: &str,
    source: &Fetched,
    expected_headers: &[(String, String)],
) -> Result<(), PinError> {
    let (bytes, fetched) = store
        .fetch_bounded_memory(key, MAX_PROTECTED_BLOB_BYTES)
        .await
        .map_err(|error| PinError::ProtectedMismatch {
            key: key.to_string(),
            detail: format!("existing protected object is unreadable: {error}"),
        })?;
    let actual = fetched.header_map();
    let expected = super::export::store::header_map(expected_headers);
    if actual != expected {
        return Err(PinError::ProtectedMismatch {
            key: key.to_string(),
            detail: "existing protected object headers differ from the source".into(),
        });
    }
    let plaintext =
        crate::secrets::decrypt(secrets_key, &app.id, aad_name, &bytes).map_err(|error| {
            PinError::ProtectedMismatch {
                key: key.to_string(),
                detail: format!("existing protected object does not decrypt: {error}"),
            }
        })?;
    if plaintext.len() as u64 != source.size
        || super::export::store::sha256_hex(&plaintext) != source.sha256
    {
        return Err(PinError::SourceChanged {
            detail: format!("protected pin object {key:?} no longer matches the source"),
        });
    }
    Ok(())
}

fn compare_fetched(key: &str, expected: &Fetched, actual: &Fetched) -> Result<(), PinError> {
    if actual.size != expected.size {
        return Err(PinError::SourceChanged {
            detail: format!(
                "pin object {key:?} size {} differs from the source {}",
                actual.size, expected.size
            ),
        });
    }
    if actual.sha256 != expected.sha256 {
        return Err(PinError::SourceChanged {
            detail: format!("pin object {key:?} SHA-256 differs from the source"),
        });
    }
    if actual.header_map() != expected.header_map() {
        return Err(PinError::SourceChanged {
            detail: format!("pin object {key:?} headers differ from the source"),
        });
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct GitRefs {
    head: Option<String>,
    refs: BTreeMap<String, String>,
}

struct WalView {
    view: GitView,
    bundles: Vec<String>,
}

/// Read the authoritative bucket Git WAL. The local bare mirror is only a
/// consistency witness: a cold or absent mirror never hides the WAL, and a
/// mirror that disagrees with the WAL fails closed.
fn require_stable_git_wal(before: &GitView, after: Option<&GitView>) -> Result<(), PinError> {
    let drifted = match (after, before.key.as_ref()) {
        (Some(after), _) => after != before,
        (None, Some(_)) => true,
        (None, None) => false,
    };
    if drifted {
        return Err(PinError::SourceChanged {
            detail: "the Git WAL changed while the pin ran".into(),
        });
    }
    Ok(())
}

async fn read_git_wal(
    source: &TransferStore,
    git: &crate::platform::git::GitConfig,
    slug: &str,
    inventory: &BTreeMap<String, &'static str>,
) -> Result<Option<GitView>, PinError> {
    let manifest_key = format!("git/{slug}/MANIFEST.json");
    let (bytes, fetched) = match source.fetch_bounded(&manifest_key, 1024 * 1024).await {
        Ok(value) => value,
        Err(TransferError::MissingSource { .. }) => {
            if inventory.contains_key(&manifest_key)
                || inventory
                    .keys()
                    .any(|key| key.starts_with(&format!("git/{slug}/")))
            {
                return Err(PinError::SourceChanged {
                    detail: format!(
                        "the Git WAL has objects under git/{slug}/ but no {manifest_key}"
                    ),
                });
            }
            if let Some(local) = local_git_refs(git, slug).await? {
                if !local.refs.is_empty() {
                    return Err(PinError::SourceChanged {
                        detail: "the local Git mirror has refs but the bucket WAL has no manifest"
                            .into(),
                    });
                }
            }
            return Ok(None);
        }
        Err(error) => return Err(error.into()),
    };
    let wal = parse_wal_manifest(slug, &bytes, fetched)?;
    for bundle in &wal.bundles {
        if !inventory.contains_key(bundle) {
            return Err(PinError::SourceChanged {
                detail: format!("the Git WAL names unreadable bundle {bundle:?}"),
            });
        }
    }
    if let Some(local) = local_git_refs(git, slug).await? {
        if local.refs != wal.view.refs {
            return Err(PinError::SourceChanged {
                detail: "the local Git mirror refs disagree with the bucket WAL".into(),
            });
        }
    }
    Ok(Some(wal.view))
}

fn parse_wal_manifest(slug: &str, bytes: &[u8], fetched: Fetched) -> Result<WalView, PinError> {
    let manifest: crate::platform::git::manifest::Manifest = serde_json::from_slice(bytes)
        .map_err(|error| PinError::SourceChanged {
            detail: format!("the Git WAL manifest does not parse: {error}"),
        })?;
    if manifest.version != crate::platform::git::manifest::MANIFEST_VERSION {
        return Err(PinError::SourceChanged {
            detail: format!(
                "the Git WAL manifest version {} is unsupported",
                manifest.version
            ),
        });
    }
    if manifest.main.is_none() && manifest.preview.is_some() {
        return Err(PinError::SourceChanged {
            detail: "the Git WAL names a preview without a main tip".into(),
        });
    }
    let mut refs = BTreeMap::new();
    let mut bundles = Vec::new();
    let mut head = None;
    if let Some(main) = manifest.main.as_ref() {
        validate_git_ref(slug, "main", main)?;
        refs.insert(
            crate::platform::git::manifest::MAIN_REF.to_string(),
            main.sha.clone(),
        );
        head = Some(main.sha.clone());
        bundles.push(main.bundle.clone());
    }
    if let Some(preview) = manifest.preview.as_ref() {
        validate_git_ref(slug, "preview", preview)?;
        refs.insert(
            crate::platform::git::manifest::PREVIEW_REF.to_string(),
            preview.sha.clone(),
        );
        bundles.push(preview.bundle.clone());
    }
    bundles.sort();
    bundles.dedup();
    Ok(WalView {
        view: GitView {
            state: "wal".to_string(),
            key: Some(crate::platform::git::manifest::manifest_key(slug)),
            head,
            refs,
            size: Some(fetched.size),
            sha256: Some(fetched.sha256),
        },
        bundles,
    })
}

fn validate_git_ref(
    slug: &str,
    kind: &str,
    reference: &crate::platform::git::manifest::ManifestRef,
) -> Result<(), PinError> {
    if reference.sha.len() < 40
        || reference.sha.len() > 64
        || !reference.sha.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(PinError::SourceChanged {
            detail: format!("the Git WAL {kind} tip is not a git object id"),
        });
    }
    let expected = match kind {
        "main" => crate::platform::git::manifest::bundle_key(slug, &reference.sha),
        "preview" => crate::platform::git::manifest::preview_bundle_key(slug, &reference.sha),
        _ => {
            return Err(PinError::SourceChanged {
                detail: format!("the Git WAL {kind} reference has no known bundle key"),
            })
        }
    };
    if reference.bundle != expected {
        return Err(PinError::SourceChanged {
            detail: format!(
                "the Git WAL {kind} bundle key {:?} is not the recorded {expected:?}",
                reference.bundle
            ),
        });
    }
    Ok(())
}

async fn local_git_refs(
    git: &crate::platform::git::GitConfig,
    slug: &str,
) -> Result<Option<GitRefs>, PinError> {
    let bare = crate::platform::git::manifest::mirror_path(git, slug);
    if !bare.join("HEAD").exists() && !bare.join("refs").exists() {
        return Ok(None);
    }
    let bare_s = bare.to_string_lossy().into_owned();
    let out = crate::platform::git::manifest::run_git(
        &[
            "-C",
            &bare_s,
            "for-each-ref",
            "--format=%(refname)%1f%(objectname)",
            "refs/",
        ],
        &[],
        Duration::from_secs(60),
    )
    .await
    .map_err(PinError::Internal)?;
    let mut refs = BTreeMap::new();
    for line in out.lines() {
        if let Some((name, sha)) = line.split_once('\u{1f}') {
            if !name.is_empty() && !sha.is_empty() {
                refs.insert(name.to_string(), sha.to_string());
            }
        }
    }
    let head = match crate::platform::git::manifest::run_git(
        &["-C", &bare_s, "rev-parse", "--verify", "--quiet", "HEAD"],
        &[],
        Duration::from_secs(30),
    )
    .await
    {
        Ok(text) => {
            let head = text.trim().to_string();
            (!head.is_empty()).then_some(head)
        }
        Err(_) => None,
    };
    if refs.is_empty() && head.is_none() {
        return Ok(None);
    }
    Ok(Some(GitRefs { head, refs }))
}

async fn verify_git_wal(
    store: &TransferStore,
    view: &GitView,
    entries: &[PinObject],
) -> Result<(), PinError> {
    let Some(key) = view.key.as_deref() else {
        return Ok(());
    };
    let Some(entry) = entries
        .iter()
        .find(|entry| entry.source_key.as_deref() == Some(key))
    else {
        return Err(PinError::ManifestDamaged {
            key: key.to_string(),
            detail: "the Git WAL manifest is not in the pin objects".into(),
        });
    };
    let (bytes, fetched) = store
        .fetch_bounded(&entry.key, 1024 * 1024)
        .await
        .map_err(|error| PinError::ManifestDamaged {
            key: entry.key.clone(),
            detail: format!("the Git WAL manifest is unreadable: {error}"),
        })?;
    if fetched.size != entry.size || fetched.sha256 != entry.sha256 {
        return Err(PinError::ManifestDamaged {
            key: entry.key.clone(),
            detail: "the Git WAL manifest size/SHA-256 changed".into(),
        });
    }
    let slug = key
        .strip_prefix("git/")
        .and_then(|rest| rest.strip_suffix("/MANIFEST.json"))
        .ok_or_else(|| PinError::ManifestDamaged {
            key: key.to_string(),
            detail: "the Git WAL manifest key has no slug".into(),
        })?;
    let wal = parse_wal_manifest(slug, &bytes, fetched)?;
    if wal.view.refs != view.refs || wal.view.head != view.head {
        return Err(PinError::ManifestDamaged {
            key: key.to_string(),
            detail: "the Git WAL manifest no longer matches the recorded ref map".into(),
        });
    }
    for bundle in &wal.bundles {
        if !entries
            .iter()
            .any(|entry| entry.source_key.as_deref() == Some(bundle) && entry.kind == "git-wal")
        {
            return Err(PinError::ManifestDamaged {
                key: bundle.clone(),
                detail: "the Git WAL names a bundle missing from the pin".into(),
            });
        }
    }
    Ok(())
}

fn spool_path(dir: &Path, name: &str) -> PathBuf {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    dir.join(format!("{stamp}-{name}"))
}

fn protection_name(operation_id: &str, source_key: &str) -> String {
    format!("native-pin:{operation_id}:{source_key}")
}

fn metadata_protection_name(operation_id: &str) -> String {
    format!("native-pin-metadata:{operation_id}")
}

fn prepare_spool_dir(dir: &Path) -> Result<(), PinError> {
    std::fs::create_dir_all(dir).map_err(|error| PinError::Internal(error.into()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|error| PinError::Internal(error.into()))?;
    }
    Ok(())
}

fn is_protected_key(slug: &str, key: &str) -> bool {
    let fleet = format!("fleets/{slug}/");
    let Some(relative) = key.strip_prefix(&fleet) else {
        return false;
    };
    relative.starts_with("fleet/")
        || (relative.starts_with("deploy/") && relative.ends_with("/manifest.json"))
}

async fn source_inventory(
    source: &TransferStore,
    slug: &str,
) -> Result<BTreeMap<String, &'static str>, PinError> {
    if !valid_slug(slug) {
        return Err(PinError::Config(format!("invalid slug {slug:?}")));
    }
    let fleet = format!("fleets/{slug}/");
    let keys = source.list(&fleet).await?;
    let mut wake = BTreeSet::new();
    let mut inventory = BTreeMap::new();
    for key in keys {
        if key.len() <= fleet.len() || !key.starts_with(&fleet) {
            continue;
        }
        if !valid_source_key(&key) {
            return Err(PinError::Config(format!("unsafe source key {key:?}")));
        }
        let relative = key[fleet.len()..].to_string();
        if is_ephemeral(&relative) {
            continue;
        }
        if relative.starts_with("wake/") || relative.starts_with("wake-") {
            wake.insert((key, relative));
            continue;
        }
        inventory.insert(key, kind_of(&relative));
    }
    if !wake.is_empty() {
        let has_format = wake
            .iter()
            .any(|(_, relative)| relative == "wake/format.json" || relative == "wake-format.json");
        if !has_format {
            return Err(PinError::SourceChanged {
                detail: "wake data exists without a wake format marker; refusing an \
                         all-or-nothing partial wake copy"
                    .into(),
            });
        }
        for (key, relative) in wake {
            inventory.insert(key, kind_of(&relative));
        }
    }
    // The Git WAL lives outside the fleet prefix: the authoritative manifest
    // and the live tip bundles it names. This is copied even when the local
    // bare mirror is cold or absent.
    let git_prefix = format!("git/{slug}/");
    for key in source.list(&git_prefix).await? {
        if key.len() <= git_prefix.len() || !key.starts_with(&git_prefix) {
            continue;
        }
        if !valid_source_key(&key) {
            return Err(PinError::Config(format!("unsafe Git WAL key {key:?}")));
        }
        inventory.insert(key, "git-wal");
    }
    if inventory.len() as u64 > MAX_PIN_OBJECTS {
        return Err(PinError::Bounds {
            detail: format!(
                "{} filtered objects exceeds the {MAX_PIN_OBJECTS} bound",
                inventory.len()
            ),
        });
    }
    Ok(inventory)
}

fn is_ephemeral(relative: &str) -> bool {
    relative.starts_with("nodes/")
        || relative.starts_with("node-cells/")
        || relative.starts_with("log/")
        || relative.starts_with("drain/")
        || relative.starts_with("probe/")
        || relative.starts_with("telemetry/")
        || relative == "fleet/capacity-v1.json"
}

fn kind_of(relative: &str) -> &'static str {
    if relative == "fleet/peer-auth.json" || relative.starts_with("fleet/") {
        "fleet"
    } else if relative.starts_with("cells/") {
        "cell"
    } else if relative.starts_with("kv/") {
        "kv"
    } else if relative.starts_with("r2/") {
        "r2"
    } else if relative.starts_with("deploy-blobs/") {
        "deploy-blob"
    } else if relative.starts_with("deploy/") {
        if relative.ends_with("/manifest.json") {
            "deploy-manifest"
        } else {
            "deploy"
        }
    } else if relative.starts_with("wake/") || relative.starts_with("wake-") {
        "wake"
    } else {
        "other"
    }
}

fn source_object_key(namespace: &str, source_key: &str, sha256: &str) -> String {
    destination_key(
        namespace,
        &format!(
            "objects/{}/{}",
            super::export::store::sha256_hex(source_key.as_bytes()),
            sha256
        ),
    )
}

async fn validate_partial_listing(
    ctx: &PinContext<'_>,
    namespace: &str,
    listed: &[String],
    inventory: &BTreeMap<String, &'static str>,
    app: &App,
) -> Result<(), PinError> {
    let metadata_key = destination_key(namespace, "metadata.json.enc");
    let manifest_key = destination_key(namespace, "manifest.json");
    let by_hash: BTreeMap<String, &str> = inventory
        .keys()
        .map(|key| {
            (
                super::export::store::sha256_hex(key.as_bytes()),
                key.as_str(),
            )
        })
        .collect();
    for key in listed {
        if key == &metadata_key {
            continue;
        }
        if key == &manifest_key {
            return Err(PinError::Dirty {
                namespace: namespace.to_string(),
                detail: "a manifest exists without a recorded locator".into(),
            });
        }
        let relative =
            key.strip_prefix(&format!("{namespace}/"))
                .ok_or_else(|| PinError::Dirty {
                    namespace: namespace.to_string(),
                    detail: format!("listed key {key:?} is outside the pin namespace"),
                })?;
        let rest = relative
            .strip_prefix("objects/")
            .ok_or_else(|| PinError::Dirty {
                namespace: namespace.to_string(),
                detail: format!("unplanned object {key:?}"),
            })?;
        let (source_hash, sha) = rest.rsplit_once('/').ok_or_else(|| PinError::Dirty {
            namespace: namespace.to_string(),
            detail: format!("unplanned object {key:?}"),
        })?;
        if sha.len() != 64 || !sha.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(PinError::Dirty {
                namespace: namespace.to_string(),
                detail: format!("unplanned object {key:?}"),
            });
        }
        let source_key = by_hash
            .get(source_hash)
            .copied()
            .ok_or_else(|| PinError::Dirty {
                namespace: namespace.to_string(),
                detail: format!("object {key:?} hashes no source key in the inventory"),
            })?;
        let fetched = if is_protected_key(&app.slug, source_key) {
            ctx.source_store
                .fetch_bounded_memory(source_key, MAX_PROTECTED_BYTES)
                .await?
                .1
        } else {
            let spool = spool_path(ctx.spool_dir, "partial-check");
            let fetched = match ctx.source_store.fetch_to_file(source_key, &spool).await {
                Ok(fetched) => fetched,
                Err(error) => {
                    let _ = tokio::fs::remove_file(&spool).await;
                    return Err(error.into());
                }
            };
            let _ = tokio::fs::remove_file(&spool).await;
            fetched
        };
        if fetched.sha256 != sha {
            return Err(PinError::SourceChanged {
                detail: format!("object {key:?} is not the current source content"),
            });
        }
    }
    Ok(())
}

async fn require_certified_source(
    pool: &SqlitePool,
    app: &App,
    op: &migration::Operation,
) -> Result<(), PinError> {
    if op.fence_epoch.is_none() {
        return Err(PinError::FenceNotOwned {
            operation_id: op.operation_id.clone(),
            detail: "the operation has no committed fence epoch".into(),
        });
    }
    if op.stop_exit_code != Some(0) || op.stop_completed_at.is_none() {
        return Err(PinError::StopNotCertified {
            operation_id: op.operation_id.clone(),
            detail: op
                .stop_detail
                .clone()
                .filter(|detail| !detail.is_empty())
                .unwrap_or_else(|| "the Preserve stop did not certify exit 0".to_string()),
        });
    }
    let marker: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT migration_state, migration_operation_id FROM app WHERE id = ?1")
            .bind(&app.id)
            .fetch_optional(pool)
            .await?;
    match marker {
        Some((state, Some(operation))) if state == "migrating" && operation == op.operation_id => {}
        Some((state, operation)) => {
            return Err(PinError::FenceNotOwned {
                operation_id: op.operation_id.clone(),
                detail: format!("admission marker is {state:?} for operation {operation:?}"),
            })
        }
        None => {
            return Err(PinError::FenceNotOwned {
                operation_id: op.operation_id.clone(),
                detail: format!("app {} vanished", app.id),
            })
        }
    }
    // Fail closed now instead of waiting: a live admitted writer means the
    // operator must let the drain finish and rerun the pin.
    let leases = migration::active_lease_count(pool, &app.id).await?;
    if leases > 0 {
        return Err(PinError::LeaseNotDrained {
            slug: app.slug.clone(),
            count: leases,
        });
    }
    let inflight: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM deploy WHERE app_id = ?1 \
         AND status NOT IN ('success', 'failed', 'blocked')",
    )
    .bind(&app.id)
    .fetch_one(pool)
    .await?;
    if inflight > 0 {
        return Err(PinError::DeployInFlight {
            slug: app.slug.clone(),
        });
    }
    for prefix in super::cleanup_prefixes(&app.slug) {
        let found: Option<String> =
            sqlx::query_scalar("SELECT prefix FROM prefix_cleanup WHERE prefix = ?1")
                .bind(&prefix)
                .fetch_optional(pool)
                .await?;
        if found.is_some() {
            return Err(PinError::CleanupInFlight {
                slug: app.slug.clone(),
            });
        }
    }
    Ok(())
}

async fn require_zero_intents(pool: &SqlitePool, app: &App) -> Result<(), PinError> {
    // The shared durable-intent read covers console R2/D1 and native Git.
    // The pin needs an exact zero over both before reading source bytes.
    let total = super::data_intent::unsettled(pool, &app.id)
        .await
        .map_err(internal)?;
    if total > 0 {
        return Err(PinError::IntentsUnsettled {
            slug: app.slug.clone(),
            count: total,
        });
    }
    Ok(())
}

async fn adopt_orphan_manifest(
    ctx: &PinContext<'_>,
    app: &App,
    store: &TransferStore,
    destination: &PinDestination,
    namespace: &str,
    op: &migration::Operation,
    claim: &migration::Claim,
) -> Result<PinReceipt, PinError> {
    let operation_id = &op.operation_id;
    let manifest_key = destination_key(namespace, "manifest.json");
    let (bytes, fetched) = store
        .fetch_bounded(&manifest_key, MAX_PIN_MANIFEST_BYTES)
        .await
        .map_err(|error| PinError::ManifestDamaged {
            key: manifest_key.to_string(),
            detail: format!("orphan pin manifest is unreadable: {error}"),
        })?;
    if fetched.header_map() != super::export::store::header_map(&manifest_headers()) {
        return Err(PinError::ManifestDamaged {
            key: manifest_key.to_string(),
            detail: "the orphan pin manifest has the wrong headers".into(),
        });
    }
    let manifest: PinManifest =
        serde_json::from_slice(&bytes).map_err(|error| PinError::ManifestDamaged {
            key: manifest_key.to_string(),
            detail: format!("the orphan pin manifest does not parse: {error}"),
        })?;
    if manifest.format != PIN_FORMAT
        || manifest.operation_id != op.operation_id
        || manifest.app_id != app.id
        || manifest.slug != op.slug
        || manifest.destination != *destination
    {
        return Err(PinError::ManifestDamaged {
            key: manifest_key.to_string(),
            detail:
                "the orphan pin manifest names a different format, operation, app, slug or location"
                    .into(),
        });
    }
    let locator = PinLocator {
        endpoint: destination.endpoint.clone(),
        bucket: destination.bucket.clone(),
        prefix: destination.prefix.clone(),
        namespace: namespace.to_string(),
        manifest_key: manifest_key.clone(),
        app_id: op.app_id.clone(),
        slug: op.slug.clone(),
        operation_id: operation_id.to_string(),
        manifest_sha256: fetched.sha256.clone(),
        manifest_size: fetched.size,
    };
    let receipt = replay_pin(ctx, app, store, &locator, op).await?;
    record_pin_locator(
        ctx.pool,
        claim,
        destination,
        namespace,
        &fetched.sha256,
        fetched.size,
        op,
    )
    .await?;
    Ok(receipt)
}

async fn recorded_pin(
    pool: &SqlitePool,
    operation_id: &str,
) -> Result<Option<PinLocator>, PinError> {
    let Some(detail) = effect_detail(pool, operation_id, MANIFEST_EFFECT).await? else {
        return Ok(None);
    };
    let locator: PinLocator =
        serde_json::from_str(&detail).map_err(|error| PinError::ManifestDamaged {
            key: MANIFEST_EFFECT.to_string(),
            detail: format!("the recorded pin locator does not parse: {error}"),
        })?;
    if locator.operation_id != operation_id {
        return Err(PinError::ManifestDamaged {
            key: MANIFEST_EFFECT.to_string(),
            detail: "the recorded pin locator names a different operation".into(),
        });
    }
    Ok(Some(locator))
}

async fn recorded_preflight(
    pool: &SqlitePool,
    operation_id: &str,
) -> Result<Option<PinPreflight>, PinError> {
    let Some(detail) = effect_detail(pool, operation_id, PREFLIGHT_EFFECT).await? else {
        return Ok(None);
    };
    let locator: PinPreflight =
        serde_json::from_str(&detail).map_err(|error| PinError::ManifestDamaged {
            key: PREFLIGHT_EFFECT.to_string(),
            detail: format!("the recorded pin preflight does not parse: {error}"),
        })?;
    if locator.operation_id != operation_id {
        return Err(PinError::ManifestDamaged {
            key: PREFLIGHT_EFFECT.to_string(),
            detail: "the recorded pin preflight names a different operation".into(),
        });
    }
    Ok(Some(locator))
}

async fn effect_detail(
    pool: &SqlitePool,
    operation_id: &str,
    effect_key: &str,
) -> Result<Option<String>, PinError> {
    Ok(sqlx::query_scalar(
        "SELECT detail FROM app_migration_effect \
         WHERE operation_id = ?1 AND effect_key = ?2",
    )
    .bind(operation_id)
    .bind(effect_key)
    .fetch_optional(pool)
    .await?)
}

async fn record_pin_locator(
    pool: &SqlitePool,
    claim: &migration::Claim,
    destination: &PinDestination,
    namespace: &str,
    manifest_sha256: &str,
    manifest_size: u64,
    op: &migration::Operation,
) -> Result<(), PinError> {
    let operation_id = &op.operation_id;
    let manifest_key = destination_key(namespace, "manifest.json");
    let locator = PinLocator {
        endpoint: destination.endpoint.clone(),
        bucket: destination.bucket.clone(),
        prefix: destination.prefix.clone(),
        namespace: namespace.to_string(),
        manifest_key: manifest_key.clone(),
        app_id: op.app_id.clone(),
        slug: op.slug.clone(),
        operation_id: op.operation_id.clone(),
        manifest_sha256: manifest_sha256.to_string(),
        manifest_size,
    };
    if locator.namespace != namespace
        || locator.manifest_key != manifest_key
        || locator.operation_id != op.operation_id
    {
        return Err(PinError::Config(
            "the pin locator does not match its namespace or operation".into(),
        ));
    }
    let detail =
        serde_json::to_string(&locator).map_err(|error| PinError::Internal(error.into()))?;
    let outcome =
        migration::record_effect(pool, operation_id, claim, MANIFEST_EFFECT, Some(&detail))
            .await
            .map_err(internal)?;
    if outcome == migration::EffectOutcome::AlreadyRecorded {
        let recorded = recorded_pin(pool, operation_id).await?;
        if recorded.as_ref() != Some(&locator) {
            return Err(PinError::ManifestDamaged {
                key: MANIFEST_EFFECT.to_string(),
                detail: "the journal already records a different pin locator".into(),
            });
        }
    }
    Ok(())
}

async fn replay_pin(
    ctx: &PinContext<'_>,
    app: &App,
    store: &TransferStore,
    locator: &PinLocator,
    op: &migration::Operation,
) -> Result<PinReceipt, PinError> {
    let manifest_key = locator.manifest_key.clone();
    if manifest_key != destination_key(&locator.namespace, "manifest.json") {
        return Err(PinError::ManifestDamaged {
            key: manifest_key,
            detail: "the recorded locator names an inconsistent manifest key".into(),
        });
    }
    let (bytes, fetched) = store
        .fetch_bounded(&manifest_key, MAX_PIN_MANIFEST_BYTES)
        .await
        .map_err(|error| PinError::ManifestDamaged {
            key: manifest_key.clone(),
            detail: format!("recorded pin manifest is unreadable: {error}"),
        })?;
    if fetched.sha256 != locator.manifest_sha256 || fetched.size != locator.manifest_size {
        return Err(PinError::ManifestDamaged {
            key: manifest_key,
            detail: "the stored manifest no longer matches the journal locator".into(),
        });
    }
    if fetched.header_map() != super::export::store::header_map(&manifest_headers()) {
        return Err(PinError::ManifestDamaged {
            key: manifest_key,
            detail: "the stored manifest headers changed".into(),
        });
    }
    let manifest: PinManifest =
        serde_json::from_slice(&bytes).map_err(|error| PinError::ManifestDamaged {
            key: manifest_key.clone(),
            detail: format!("stored manifest does not parse: {error}"),
        })?;
    if manifest.format != PIN_FORMAT
        || manifest.operation_id != locator.operation_id
        || manifest.app_id != locator.app_id
        || manifest.app_id != app.id
        || manifest.slug != locator.slug
        || locator.slug != op.slug
        || manifest.destination.endpoint != locator.endpoint
        || manifest.destination.bucket != locator.bucket
        || manifest.destination.prefix != locator.prefix
        || manifest.metadata.key != destination_key(&locator.namespace, "metadata.json.enc")
    {
        return Err(PinError::ManifestDamaged {
            key: manifest_key,
            detail: "the stored pin names a different format, operation, app or namespace".into(),
        });
    }
    if manifest.fence.admission_operation_id != locator.operation_id
        || manifest.fence.stop_exit_code != op.stop_exit_code
        || manifest.fence.stop_completed_at != op.stop_completed_at
    {
        return Err(PinError::ManifestDamaged {
            key: manifest_key,
            detail: "the stored pin names a different operation or certified stop".into(),
        });
    }
    let mut bytes = 0_u64;
    let mut protected = 0_u64;
    for entry in &manifest.objects {
        bytes = bytes
            .checked_add(entry.size)
            .ok_or_else(|| PinError::ManifestDamaged {
                key: manifest_key.clone(),
                detail: "the stored pin byte total overflows u64".into(),
            })?;
        if entry.protection.is_some() {
            protected += 1;
        }
    }
    if manifest.counts.objects != manifest.objects.len() as u64
        || manifest.counts.bytes != bytes
        || manifest.counts.protected != protected
    {
        return Err(PinError::ManifestDamaged {
            key: manifest_key,
            detail: "the stored pin counts do not match its objects".into(),
        });
    }
    // Verify every object and the metadata entry the manifest promises.
    let mut entries = manifest.objects.clone();
    if !entries
        .iter()
        .any(|entry| entry.key == manifest.metadata.key)
    {
        entries.push(manifest.metadata.clone());
    }
    for entry in &entries {
        verify_entry(ctx, store, entry).await?;
    }
    verify_git_wal(store, &manifest.git, &entries).await?;
    Ok(receipt_from_manifest(&manifest, &manifest_key, &fetched))
}

async fn verify_entry(
    ctx: &PinContext<'_>,
    store: &TransferStore,
    entry: &PinObject,
) -> Result<(), PinError> {
    if entry.size > MAX_PROTECTED_BLOB_BYTES as u64 && entry.protection.is_some() {
        return Err(PinError::ProtectedMismatch {
            key: entry.key.clone(),
            detail: "protected object exceeds the bounded read limit".into(),
        });
    }
    if let Some(protection) = entry.protection.as_ref() {
        if entry.size > MAX_PROTECTED_BLOB_BYTES as u64 {
            return Err(PinError::ProtectedMismatch {
                key: entry.key.clone(),
                detail: "protected object exceeds the bounded read limit".into(),
            });
        }
        let (bytes, fetched) = store
            .fetch_bounded_memory(&entry.key, MAX_PROTECTED_BLOB_BYTES)
            .await
            .map_err(|error| PinError::ProtectedMismatch {
                key: entry.key.clone(),
                detail: format!("{error}"),
            })?;
        if fetched.size != entry.size || fetched.sha256 != entry.sha256 {
            return Err(PinError::ProtectedMismatch {
                key: entry.key.clone(),
                detail: "the protected object size/SHA-256 changed".into(),
            });
        }
        if fetched.header_map() != entry.headers {
            return Err(PinError::ProtectedMismatch {
                key: entry.key.clone(),
                detail: "the protected object headers changed".into(),
            });
        }
        let plaintext = crate::secrets::decrypt(
            ctx.secrets_key,
            &protection.app_id,
            &protection.aad_name,
            &bytes,
        )
        .map_err(|error| PinError::ProtectedMismatch {
            key: entry.key.clone(),
            detail: format!("{error}"),
        })?;
        if plaintext.len() as u64 != protection.plaintext_size
            || super::export::store::sha256_hex(&plaintext) != protection.plaintext_sha256
        {
            return Err(PinError::ProtectedMismatch {
                key: entry.key.clone(),
                detail: "the decrypted plaintext does not match its recorded digest".into(),
            });
        }
        return Ok(());
    }
    let spool = spool_path(ctx.spool_dir, "verify");
    let fetched = store.fetch_to_file(&entry.key, &spool).await?;
    let _ = tokio::fs::remove_file(&spool).await;
    if fetched.size != entry.size || fetched.sha256 != entry.sha256 {
        return Err(PinError::ManifestDamaged {
            key: entry.key.clone(),
            detail: "the object size/SHA-256 changed".into(),
        });
    }
    if fetched.header_map() != entry.headers {
        return Err(PinError::ManifestDamaged {
            key: entry.key.clone(),
            detail: "the object headers changed".into(),
        });
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Typed logical metadata snapshot
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Metadata {
    format: String,
    operation_id: String,
    app_id: String,
    slug: String,
    captured_at: String,
    source: PinSource,
    app: AppRecord,
    owner: OwnerRecord,
    collaborators: Vec<CollaboratorRecord>,
    domains: Vec<DomainRecord>,
    secrets: Vec<SecretRecord>,
    cells: Vec<CellRecord>,
    lifecycle: LifecycleRecord,
    deploy: DeployRecord,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LifecycleRecord {
    hosted_policy: Option<HostedPolicyRecord>,
    cron: Vec<CronRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct HostedPolicyRecord {
    generation: i64,
    ready_generation: i64,
    applied_index: Option<String>,
    demote_domains: bool,
    last_attempt_at: Option<i64>,
    last_error: Option<String>,
    updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CronRecord {
    expr: String,
    next_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AppRecord {
    id: String,
    slug: String,
    owner_id: String,
    name: Option<String>,
    uid: u32,
    port: u16,
    internal_port: u16,
    visibility: String,
    moderation_state: String,
    desired_state: String,
    paused_reason: Option<String>,
    created_at: i64,
    last_deploy_sha: Option<String>,
    expired_at: Option<i64>,
    downgraded_stopped_at: Option<i64>,
    inactivity_notices: i64,
    downgrade_purge_warned_at: Option<i64>,
    storage_frozen_at: Option<i64>,
    storage_frozen_detail: Option<String>,
    always_on: bool,
    access_mode: String,
    access_hash: Option<String>,
    access_version: i64,
    adults_only: bool,
    notify_owner: bool,
    notify_token_gen: i64,
    preview_sha: Option<String>,
    preview_updated_at: Option<i64>,
    preview_port: Option<u16>,
    preview_internal_port: Option<u16>,
    browser_telemetry: bool,
    platform: String,
    noite_project_id: Option<String>,
    migration_state: String,
    migration_operation_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OwnerRecord {
    id: String,
    email: String,
    plan: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CollaboratorRecord {
    email: String,
    notify: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DomainRecord {
    hostname: String,
    cf_custom_hostname_id: String,
    status: String,
    created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SecretRecord {
    name: String,
    /// The existing `app_secret.value_enc` AES-GCM ciphertext, base64. The
    /// pin never sees or writes the plaintext.
    value_enc_b64: String,
    updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DeployRecord {
    pointer_key: String,
    pointer_sha256: Option<String>,
    pointer_size: Option<u64>,
    pointer_prefix: Option<String>,
    manifest_key: Option<String>,
    manifest_sha256: Option<String>,
    manifest_size: Option<u64>,
    last_successful_deploy_sha: Option<String>,
    d1: Vec<D1Record>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CellRecord {
    cell: String,
    own_key: String,
    node: String,
    epoch: u64,
    own_size: u64,
    own_sha256: String,
    data_objects: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct D1Record {
    binding: String,
    database: String,
    identity: String,
    cell: String,
}

fn bind_copied_bytes(metadata: &Metadata, objects: &[PinObject]) -> Result<(), PinError> {
    fn entry<'a>(objects: &'a [PinObject], source_key: &str) -> Option<&'a PinObject> {
        objects
            .iter()
            .find(|object| object.source_key.as_deref() == Some(source_key))
    }
    if let Some(sha) = metadata.deploy.pointer_sha256.as_deref() {
        let object =
            entry(objects, &metadata.deploy.pointer_key).ok_or_else(|| PinError::ByteMismatch {
                what: metadata.deploy.pointer_key.clone(),
            })?;
        if object.protection.is_some() || object.sha256 != sha {
            return Err(PinError::ByteMismatch {
                what: metadata.deploy.pointer_key.clone(),
            });
        }
        if let Some(size) = metadata.deploy.pointer_size {
            if object.size != size {
                return Err(PinError::ByteMismatch {
                    what: metadata.deploy.pointer_key.clone(),
                });
            }
        }
    }
    if let (Some(key), Some(sha)) = (
        metadata.deploy.manifest_key.as_deref(),
        metadata.deploy.manifest_sha256.as_deref(),
    ) {
        let object = entry(objects, key).ok_or_else(|| PinError::ByteMismatch {
            what: key.to_string(),
        })?;
        let copied_sha = object
            .protection
            .as_ref()
            .map(|protection| protection.plaintext_sha256.as_str())
            .unwrap_or(object.sha256.as_str());
        if copied_sha != sha {
            return Err(PinError::ByteMismatch {
                what: key.to_string(),
            });
        }
        let copied_size = object
            .protection
            .as_ref()
            .map(|protection| protection.plaintext_size)
            .unwrap_or(object.size);
        if metadata
            .deploy
            .manifest_size
            .is_some_and(|size| copied_size != size)
        {
            return Err(PinError::ByteMismatch {
                what: key.to_string(),
            });
        }
    }
    for cell in &metadata.cells {
        let object = entry(objects, &cell.own_key).ok_or_else(|| PinError::ByteMismatch {
            what: cell.own_key.clone(),
        })?;
        if object.sha256 != cell.own_sha256 || object.size != cell.own_size {
            return Err(PinError::ByteMismatch {
                what: cell.own_key.clone(),
            });
        }
    }
    Ok(())
}

#[derive(Debug, sqlx::FromRow)]
struct AppSqlRow {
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
    created_at: i64,
    last_deploy_sha: Option<String>,
    expired_at: Option<i64>,
    downgraded_stopped_at: Option<i64>,
    inactivity_notices: i64,
    downgrade_purge_warned_at: Option<i64>,
    storage_frozen_at: Option<i64>,
    storage_frozen_detail: Option<String>,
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
    migration_state: String,
    migration_operation_id: Option<String>,
}

async fn build_metadata(
    ctx: &PinContext<'_>,
    app_id: &str,
    op: &migration::Operation,
    inventory: &BTreeMap<String, &'static str>,
) -> Result<Metadata, PinError> {
    // Read the whole app row at metadata-build time. The caller's `App` is a
    // pre-claim snapshot and must never be the source of recovery truth.
    let row: AppSqlRow = sqlx::query_as(
        "SELECT id, slug, owner_id, name, uid, port, internal_port, visibility, \
                moderation_state, desired_state, paused_reason, created_at, \
                last_deploy_sha, expired_at, downgraded_stopped_at, \
                inactivity_notices, downgrade_purge_warned_at, storage_frozen_at, \
                storage_frozen_detail, always_on, access_mode, access_hash, \
                access_version, adults_only, notify_owner, notify_token_gen, \
                preview_sha, preview_updated_at, preview_port, \
                preview_internal_port, browser_telemetry, platform, \
                noite_project_id, migration_state, migration_operation_id \
         FROM app WHERE id = ?1",
    )
    .bind(app_id)
    .fetch_one(ctx.pool)
    .await?;
    let owner: (String, String, String) =
        sqlx::query_as("SELECT id, email, plan FROM user WHERE id = ?1")
            .bind(&row.owner_id)
            .fetch_one(ctx.pool)
            .await?;
    let collaborators: Vec<(String, i64)> = sqlx::query_as(
        "SELECT email, notify FROM app_collaborator WHERE app_id = ?1 ORDER BY email",
    )
    .bind(&row.id)
    .fetch_all(ctx.pool)
    .await?;
    let domains: Vec<(String, String, String, i64)> = sqlx::query_as(
        "SELECT hostname, cf_custom_hostname_id, status, created_at \
         FROM app_domain WHERE app_id = ?1 ORDER BY hostname",
    )
    .bind(&row.id)
    .fetch_all(ctx.pool)
    .await?;
    let secrets: Vec<(String, Vec<u8>, i64)> = sqlx::query_as(
        "SELECT name, value_enc, updated_at FROM app_secret WHERE app_id = ?1 ORDER BY name",
    )
    .bind(&row.id)
    .fetch_all(ctx.pool)
    .await?;
    for (name, value_enc, _) in &secrets {
        // Prove the row is restorable under the current key/AAD before it is
        // recorded. A corrupt or old-key ciphertext must fail the pin.
        crate::secrets::decrypt(ctx.secrets_key, &row.id, name, value_enc)
            .map_err(|_| PinError::SecretUnreadable { name: name.clone() })?;
    }
    let last_success: Option<String> = sqlx::query_scalar(
        "SELECT sha FROM deploy WHERE app_id = ?1 AND status = 'success' \
         ORDER BY created_at DESC, rowid DESC LIMIT 1",
    )
    .bind(&row.id)
    .fetch_optional(ctx.pool)
    .await?;

    let port = row
        .port
        .ok_or_else(|| PinError::Internal(anyhow::anyhow!("app row has no port")))?;
    let internal_port = row
        .internal_port
        .ok_or_else(|| PinError::Internal(anyhow::anyhow!("app row has no internal_port")))?;
    let app = AppRecord {
        id: row.id.clone(),
        slug: row.slug.clone(),
        owner_id: row.owner_id.clone(),
        name: row.name.clone(),
        uid: u32::try_from(row.uid.ok_or_else(|| {
            PinError::Internal(anyhow::anyhow!("app row has no uid (hosted app)"))
        })?)
        .map_err(|_| PinError::Internal(anyhow::anyhow!("app uid out of range")))?,
        port: u16::try_from(port)
            .map_err(|_| PinError::Internal(anyhow::anyhow!("app port out of range")))?,
        internal_port: u16::try_from(internal_port)
            .map_err(|_| PinError::Internal(anyhow::anyhow!("app internal_port out of range")))?,
        visibility: row.visibility,
        moderation_state: row.moderation_state,
        desired_state: row.desired_state,
        paused_reason: row.paused_reason,
        created_at: row.created_at,
        last_deploy_sha: row.last_deploy_sha,
        expired_at: row.expired_at,
        downgraded_stopped_at: row.downgraded_stopped_at,
        inactivity_notices: row.inactivity_notices,
        downgrade_purge_warned_at: row.downgrade_purge_warned_at,
        storage_frozen_at: row.storage_frozen_at,
        storage_frozen_detail: row.storage_frozen_detail,
        always_on: row.always_on != 0,
        access_mode: row.access_mode,
        access_hash: row.access_hash,
        access_version: row.access_version,
        adults_only: row.adults_only != 0,
        notify_owner: row.notify_owner != 0,
        notify_token_gen: row.notify_token_gen,
        preview_sha: row.preview_sha,
        preview_updated_at: row.preview_updated_at,
        preview_port: row
            .preview_port
            .map(|value| {
                u16::try_from(value)
                    .map_err(|_| PinError::Internal(anyhow::anyhow!("preview port out of range")))
            })
            .transpose()?,
        preview_internal_port: row
            .preview_internal_port
            .map(|value| {
                u16::try_from(value)
                    .map_err(|_| PinError::Internal(anyhow::anyhow!("preview port out of range")))
            })
            .transpose()?,
        browser_telemetry: row.browser_telemetry != 0,
        platform: row.platform,
        noite_project_id: row.noite_project_id,
        migration_state: row.migration_state,
        migration_operation_id: row.migration_operation_id,
    };

    let pointer_key = format!("fleets/{}/deploy/current.json", app.slug);
    let pointer = ctx
        .source_store
        .fetch_bounded_memory(&pointer_key, 1024 * 1024)
        .await;
    let (pointer_sha, pointer_size, pointer_prefix, manifest_key, manifest_sha, manifest_size, d1) =
        match pointer {
            Ok((bytes, fetched)) => {
                let value: serde_json::Value = serde_json::from_slice(&bytes)
                    .map_err(|error| PinError::Internal(error.into()))?;
                let prefix = value
                    .get("prefix")
                    .and_then(|value| value.as_str())
                    .ok_or_else(|| {
                        PinError::Internal(anyhow::anyhow!("deploy pointer has no prefix"))
                    })?;
                crate::deploy::manifest::validate_prefix(prefix).map_err(PinError::Internal)?;
                let manifest_key = format!("fleets/{}/{prefix}/manifest.json", app.slug);
                let manifest = ctx
                    .source_store
                    .fetch_bounded_memory(&manifest_key, 16 * 1024 * 1024)
                    .await?;
                let manifest_value: serde_json::Value = serde_json::from_slice(&manifest.0)
                    .map_err(|error| PinError::Internal(error.into()))?;
                let dbs = crate::deploy::manifest::manifest_dbs(&manifest_value)
                    .map_err(PinError::Internal)?;
                let d1 = dbs
                    .into_iter()
                    .map(|db| {
                        let identity = db
                            .database_id
                            .clone()
                            .filter(|id| !id.is_empty())
                            .unwrap_or_else(|| db.database_name.clone());
                        let cell = super::export::artifact::d1_cell_scope(&identity);
                        D1Record {
                            binding: db.binding,
                            database: db.database_name,
                            identity,
                            cell,
                        }
                    })
                    .collect();
                (
                    Some(fetched.sha256),
                    Some(fetched.size),
                    Some(prefix.to_string()),
                    Some(manifest_key),
                    Some(manifest.1.sha256),
                    Some(manifest.1.size),
                    d1,
                )
            }
            Err(TransferError::MissingSource { .. }) => {
                (None, None, None, None, None, None, Vec::new())
            }
            Err(error) => return Err(error.into()),
        };

    let hosted_policy: Option<HostedPolicyRecord> = sqlx::query_as(
        "SELECT generation, ready_generation, applied_index, demote_domains, \
         last_attempt_at, last_error, updated_at FROM app_hosted_policy WHERE app_id = ?1",
    )
    .bind(app_id)
    .fetch_optional(ctx.pool)
    .await?;
    let cron: Vec<CronRecord> =
        sqlx::query_as("SELECT expr, next_at FROM app_cron WHERE app_id = ?1 ORDER BY expr")
            .bind(app_id)
            .fetch_all(ctx.pool)
            .await?;
    let lifecycle = LifecycleRecord {
        hosted_policy,
        cron,
    };

    let fleet_prefix = format!("fleets/{}/", app.slug);
    let cells_prefix = format!("{fleet_prefix}cells/");
    let mut by_cell: BTreeMap<String, Vec<&String>> = BTreeMap::new();
    for key in inventory.keys() {
        if let Some(rest) = key.strip_prefix(&cells_prefix) {
            if let Some((cell, _)) = rest.split_once('/') {
                by_cell.entry(cell.to_string()).or_default().push(key);
            }
        }
    }
    let mut cells = Vec::new();
    for (cell, keys) in by_cell {
        let own_key = format!("{cells_prefix}{cell}/own.json");
        let data_objects = keys.iter().filter(|key| ***key != own_key).count() as u64;
        let own = ctx
            .source_store
            .fetch_bounded_memory(&own_key, 64 * 1024)
            .await;
        match own {
            Ok((bytes, fetched)) => {
                #[derive(serde::Deserialize)]
                struct OwnerWire {
                    #[serde(default)]
                    node: String,
                    epoch: u64,
                }
                let owner: OwnerWire =
                    serde_json::from_slice(&bytes).map_err(|error| PinError::OwnerInvalid {
                        cell: cell.clone(),
                        detail: error.to_string(),
                    })?;
                if owner.node.len() > 256 || owner.node.contains(char::is_control) {
                    return Err(PinError::OwnerInvalid {
                        cell: cell.clone(),
                        detail: "the owner node is not a bounded string".into(),
                    });
                }
                cells.push(CellRecord {
                    cell,
                    own_key,
                    node: owner.node,
                    epoch: owner.epoch,
                    own_size: fetched.size,
                    own_sha256: fetched.sha256,
                    data_objects,
                });
            }
            Err(TransferError::MissingSource { .. }) if data_objects == 0 => {}
            Err(TransferError::MissingSource { .. }) => {
                return Err(PinError::OwnerMissing { cell });
            }
            Err(error) => return Err(error.into()),
        }
    }
    // A declared D1 identity with no cell is valid: it was never materialized.
    // If any bytes/owner exist for its derived cell, the owner rules above
    // already required a valid own.json; this check makes the correspondence
    // explicit.
    for db in &d1 {
        let prefix = format!("{cells_prefix}{}/", db.cell);
        let durable = inventory.keys().any(|key| key.starts_with(&prefix));
        if durable && !cells.iter().any(|cell| cell.cell == db.cell) {
            return Err(PinError::OwnerMissing {
                cell: db.cell.clone(),
            });
        }
    }
    cells.sort_by(|a, b| a.cell.cmp(&b.cell));

    Ok(Metadata {
        format: METADATA_FORMAT.to_string(),
        operation_id: op.operation_id.clone(),
        app_id: app.id.clone(),
        slug: app.slug.clone(),
        captured_at: millis_iso(op.stop_completed_at.unwrap_or(op.created_at)),
        source: PinSource {
            endpoint: ctx.source_store.locator().endpoint.clone(),
            bucket: ctx.source_store.locator().bucket.clone(),
            fleet_prefix: format!("fleets/{}/", app.slug),
        },
        app,
        owner: OwnerRecord {
            id: owner.0,
            email: owner.1,
            plan: owner.2,
        },
        collaborators: collaborators
            .into_iter()
            .map(|(email, notify)| CollaboratorRecord {
                email,
                notify: notify != 0,
            })
            .collect(),
        domains: domains
            .into_iter()
            .map(|(hostname, cf, status, created_at)| DomainRecord {
                hostname,
                cf_custom_hostname_id: cf,
                status,
                created_at,
            })
            .collect(),
        secrets: secrets
            .into_iter()
            .map(|(name, value_enc, updated_at)| SecretRecord {
                name,
                value_enc_b64: base64::engine::general_purpose::STANDARD.encode(value_enc),
                updated_at,
            })
            .collect(),
        cells,
        lifecycle,
        deploy: DeployRecord {
            pointer_key,
            pointer_sha256: pointer_sha,
            pointer_size,
            pointer_prefix,
            manifest_key,
            manifest_sha256: manifest_sha,
            manifest_size,
            last_successful_deploy_sha: last_success,
            d1,
        },
    })
}
