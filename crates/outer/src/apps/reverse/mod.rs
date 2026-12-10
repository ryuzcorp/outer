//! Reverse transfer intake (stack spec §7 step 8): verify a Noite-produced
//! `noite-transfer-manifest-v1` artifact and derive a bounded, read-only
//! native-install plan.
//!
//! This is the inverse of [`crate::apps::export`]. That module certifies a
//! native app and copies it to an operator artifact store. This one consumes
//! an artifact Noite's exporter produced under a certified `quiesced` fence,
//! and answers one question: *what exactly would installing these bytes into
//! Outer's native store do, and has every declared byte been proven?*
//!
//! It never installs. There is no route, MCP tool, CLI command or journal
//! write; the returned plan is the only output. A caller that later installs
//! must do so under its own journal, and only after it has the detached D1
//! proof this plan explicitly reports as missing.
//!
//! Trust boundary:
//!
//! - The artifact endpoint, bucket, prefix, region and credentials come from
//!   [`ArtifactAuthority`] (operator environment), never from the receipt, the
//!   manifest or a request body.
//! - The receipt must be authenticated on another channel and supplied by the
//!   operator. It is the only authority for the manifest's key, length and
//!   SHA-256, which are checked before the bytes are parsed.
//! - The expected Noite project id, slug, fence id, operation key and Outer
//!   target app id are supplied by the operator; the receipt and manifest must
//!   agree with every one of them.
//! - Intake does not contact Noite. A fence is never re-proven by a network
//!   probe, and a `quiesced` string in a manifest is not upgraded into a
//!   drain proof: the receipt is the operator's durable evidence, and the
//!   manifest's own snapshot caveat is preserved in the plan.
//!
//! What is verified before a plan exists:
//!
//! - Receipt identity: operation key, project id, fence id, destination,
//!   manifest key/size/SHA-256, counts, cells, D1, git and secret names.
//! - Manifest shape (`deny_unknown_fields`), the exact `MANIFEST_FORMAT`, the
//!   fence-held project state, cells, D1 mappings, git view, wake/snapshot
//!   caveats, exclusions and inventory totals.
//! - Every object envelope (bounded key, digest, size, lower-case preserved
//!   headers with a `content-type`) and its normalized family: cell, blank
//!   owner, R2, both portable KV namespaces, git bundle, project document.
//! - The project document and every blank owner record, byte-for-byte against
//!   their manifest entries, before their content is used.
//! - Every object body: bounded stream, exact size, SHA-256 and header set.
//! - The artifact prefix inventory: no object exists that the manifest does
//!   not name (a dedicated non-empty prefix is required so this is meaningful).
//!
//! What the plan deliberately has no field for:
//!
//! - Logical D1 state. [`IntakePlan`] contains only bytes it read and identities
//!   it recomputed; there is no boolean or enum that could claim a database is
//!   logically sound. Declared databases may be declared-but-unmaterialized;
//!   even materialized bytes are only copied. A detached restore, `cello d1
//!   export` and `PRAGMA integrity_check` produce the separate typed proof a
//!   future install stage must consume as a parameter, not a flag set here.
//! - Recoverability. The same applies: the seven-day safety net needs its own
//!   typed, reserved detached proof. Intake cannot express "recoverable", so no
//!   caller can read such a claim out of this plan.
//! - That the source drained at export time. A fence blocks admission, it is
//!   not a barrier; the plan carries the manifest caveat verbatim in
//!   [`IntakePlan::warnings`].
//!
//! Staging: every artifact object gets a `staging_key` under
//! `imports/{target_app_id}/{operation_key}/`, never under a live
//! `fleets/{slug}/` prefix, so two targets can never share a staging root, so
//! an interrupted install can never expose a half-written tenant. The plan
//! also names the final `install_key`; intake writes neither.

pub mod noite;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::Serialize;

use super::export::artifact::{
    canonical_endpoint, d1_cell_scope, destination_key, normalize_prefix, valid_cell,
    valid_identifier, valid_object_key, valid_sha256, valid_slug, valid_text, CellView, D1View,
    DestinationView, ExportReceipt, GitView, LimitsView, Manifest, ObjectEntry, ProjectDoc,
    ProjectHead, EXCLUDED, MANIFEST_FORMAT, MAX_FENCE_ID_BYTES, MAX_MANIFEST_BYTES,
    MAX_OPERATION_KEY_BYTES, PROJECT_FORMAT, SNAPSHOT_DETAIL,
};
use super::export::store::{
    header_map, keeps_header, sha256_hex, Keys, StoreLocator, TransferError, TransferStore,
    MAX_HEADER_VALUE_BYTES, MAX_OBJECT_KEY_BYTES, MAX_PUT_BYTES,
};

/// Hard cap on the project document read into memory (limits, env names and
/// secret names only).
pub const MAX_PROJECT_BYTES: u64 = 4 * 1024 * 1024;
/// Hard cap on one blank owner record.
pub const MAX_OWNER_BYTES: u64 = 64 * 1024;
/// One object may not exceed what the exporter's single-PUT path can write.
pub const MAX_OBJECT_BYTES: u64 = MAX_PUT_BYTES;
/// Hard ceiling on one artifact inventory.
pub const HARD_MAX_OBJECTS: u64 = 1_000_000;
/// Hard ceiling on the sum of object sizes (100 TiB).
pub const HARD_MAX_BYTES: u64 = 100 * 1024 * 1024 * 1024 * 1024;
/// Every staged byte lives here, never under a live tenant prefix.
pub const STAGING_ROOT: &str = "imports";
/// The edge state a certified quiesce leaves the exported project in.
pub const QUIESCED_STATE: &str = "held";
/// Noite's valid edge states (`db::PROJECT_STATES` at the pinned revision).
const PROJECT_STATES: &[&str] = &["active", "sleeping", "held", "suspended", "expired"];

/// The operator-owned artifact store and the credentials scoped to it.
/// Request-only: never journaled, printed or carried in a plan.
#[derive(Clone)]
pub struct ArtifactAuthority {
    endpoint: String,
    bucket: String,
    prefix: String,
    region: String,
    keys: Keys,
}

impl std::fmt::Debug for ArtifactAuthority {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ArtifactAuthority")
            .field("endpoint", &self.endpoint)
            .field("bucket", &self.bucket)
            .field("prefix", &self.prefix)
            .field("region", &self.region)
            .field("keys", &"[redacted]")
            .finish()
    }
}

impl ArtifactAuthority {
    /// A dedicated non-empty prefix is mandatory: intake lists the prefix to
    /// prove no unlisted object exists, which is only meaningful (and only
    /// safe for a scoped credential) when the artifact does not share the
    /// bucket root.
    pub fn new(
        endpoint: &str,
        bucket: &str,
        prefix: Option<&str>,
        region: &str,
        keys: Keys,
    ) -> Result<Self, IntakeError> {
        let endpoint = canonical_endpoint(endpoint)
            .map_err(|detail| IntakeError::Source(format!("artifact endpoint {detail}")))?;
        if !valid_bucket(bucket) {
            return Err(IntakeError::Source(
                "artifact bucket is not a bucket name".into(),
            ));
        }
        if !valid_identifier(region, 64) || region.contains(char::is_whitespace) {
            return Err(IntakeError::Source(
                "artifact region is not a bounded name".into(),
            ));
        }
        if keys.access_key_id().is_empty() || keys.secret_access_key().is_empty() {
            return Err(IntakeError::Source("artifact credentials are empty".into()));
        }
        let prefix = normalize_prefix(prefix)
            .map_err(|detail| IntakeError::Source(format!("artifact prefix {detail}")))?;
        if prefix.is_empty() {
            return Err(IntakeError::Source(
                "artifact prefix is empty; intake needs a dedicated non-empty prefix".into(),
            ));
        }
        Ok(Self {
            endpoint,
            bucket: bucket.to_string(),
            prefix,
            region: region.to_string(),
            keys,
        })
    }

    /// Build from `OUTER_INTAKE_*`. A half-configured authority is a refusal,
    /// never a silent fallback to another store.
    pub fn from_env() -> anyhow::Result<Self> {
        fn get(name: &str) -> Option<String> {
            std::env::var(name)
                .ok()
                .filter(|value| !value.trim().is_empty())
        }
        let first = [
            "OUTER_INTAKE_ENDPOINT",
            "OUTER_INTAKE_BUCKET",
            "OUTER_INTAKE_ACCESS_KEY_ID",
            "OUTER_INTAKE_SECRET_ACCESS_KEY",
        ]
        .iter()
        .any(|name| get(name).is_some());
        if !first {
            anyhow::bail!(
                "set OUTER_INTAKE_ENDPOINT, OUTER_INTAKE_BUCKET, \
                 OUTER_INTAKE_PREFIX, OUTER_INTAKE_ACCESS_KEY_ID and \
                 OUTER_INTAKE_SECRET_ACCESS_KEY (optional: OUTER_INTAKE_REGION, \
                 OUTER_INTAKE_SESSION_TOKEN)"
            );
        }
        let endpoint = get("OUTER_INTAKE_ENDPOINT")
            .ok_or_else(|| anyhow::anyhow!("OUTER_INTAKE_ENDPOINT is not set"))?;
        let bucket = get("OUTER_INTAKE_BUCKET")
            .ok_or_else(|| anyhow::anyhow!("OUTER_INTAKE_BUCKET is not set"))?;
        let region = get("OUTER_INTAKE_REGION").unwrap_or_else(|| "auto".to_string());
        let prefix = get("OUTER_INTAKE_PREFIX")
            .ok_or_else(|| anyhow::anyhow!("OUTER_INTAKE_PREFIX is not set"))?;
        let access_key_id = get("OUTER_INTAKE_ACCESS_KEY_ID")
            .ok_or_else(|| anyhow::anyhow!("OUTER_INTAKE_ACCESS_KEY_ID is not set"))?;
        let secret_access_key = get("OUTER_INTAKE_SECRET_ACCESS_KEY")
            .ok_or_else(|| anyhow::anyhow!("OUTER_INTAKE_SECRET_ACCESS_KEY is not set"))?;
        Self::new(
            &endpoint,
            &bucket,
            Some(&prefix),
            &region,
            Keys::new(
                access_key_id,
                secret_access_key,
                get("OUTER_INTAKE_SESSION_TOKEN"),
            ),
        )
        .map_err(|error| anyhow::anyhow!("{error}"))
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

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    pub fn bucket(&self) -> &str {
        &self.bucket
    }

    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    /// The destination the receipt must name exactly.
    pub fn view(&self) -> DestinationView {
        DestinationView {
            endpoint: self.endpoint.clone(),
            bucket: self.bucket.clone(),
            prefix: self.prefix.clone(),
        }
    }
}

/// The exact source identity the operator expects the artifact to belong to.
#[derive(Debug, Clone)]
pub struct ExpectedSource {
    /// The hosted Noite project id the artifact's manifest must name.
    pub noite_project_id: String,
    /// The project slug both stores share.
    pub slug: String,
    /// Outer's native app id the plan installs for. Never written here.
    pub target_app_id: String,
    /// The operation key the export was admitted under.
    pub operation_key: String,
    /// The certified `quiesced` fence the export was made under.
    pub fence_id: String,
}

/// Bounds on one intake inventory.
#[derive(Debug, Clone, Copy)]
pub struct IntakeLimits {
    pub max_objects: u64,
    pub max_bytes: u64,
}

impl Default for IntakeLimits {
    fn default() -> Self {
        Self {
            max_objects: HARD_MAX_OBJECTS,
            max_bytes: HARD_MAX_BYTES,
        }
    }
}

/// The artifact plane, the target database and the local spool root one
/// intake reads through.
pub struct IntakeContext<'a> {
    pub store: &'a TransferStore,
    pub authority: &'a ArtifactAuthority,
    /// Where the target app row and its migration journal live. Read-only.
    pub pool: &'a sqlx::SqlitePool,
    /// Optional base for a fresh private spool subdirectory. `None` uses the
    /// OS temporary directory. Intake never chmods a caller's path, and the
    /// subdirectory is removed when the guard drops.
    pub spool_base: Option<&'a Path>,
    pub limits: IntakeLimits,
}

/// One object the install would write into the native store.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct InstallObject {
    /// `cell`, `owner`, `r2`, `kv-blob` or `kv-blob-v2`.
    pub kind: String,
    /// The exact key in the artifact store.
    pub artifact_key: String,
    /// The artifact-relative key (`fleets/{slug}/...`), preserved byte for
    /// byte from the source fleet layout.
    pub relative: String,
    /// Where intake would land the exact bytes first: `imports/{op}/...`,
    /// never under a live `fleets/{slug}/` prefix.
    pub staging_key: String,
    /// The final native key the staged bytes would be copied to.
    pub install_key: String,
    pub size: u64,
    pub sha256: String,
    pub headers: BTreeMap<String, String>,
}

/// One materialized cell: its source epoch, the destination writer's start
/// epoch and its verified blank owner record.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CellPlan {
    pub cell: String,
    /// The source owner node recorded in the manifest (informational only;
    /// the installed record is blank).
    pub source_node: String,
    /// The source epoch; the destination writer starts at `epoch + 1`.
    pub epoch: u64,
    /// The artifact key of the blank owner record.
    pub owner_key: String,
}

/// One declared D1 database. Its bytes ride in `<cell>/` objects; logical
/// state is never proven here.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct D1Plan {
    pub binding: Option<String>,
    pub database: String,
    pub identity: String,
    pub cell: String,
    pub key_prefix: String,
    /// True when the manifest carries objects for this database's cell.
    /// Declared-but-unmaterialized is accepted and still unproven.
    pub materialized: bool,
    /// The manifest's declared contract, observed verbatim
    /// (`required_at_import`): a detached restore, `cello d1 export` and
    /// `PRAGMA integrity_check` are still required. It is not a claim that the
    /// logical database is sound.
    pub verification: String,
}

/// The optional git bundle.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GitInstall {
    /// `exported` or `empty`.
    pub state: String,
    pub artifact_key: Option<String>,
    pub relative: Option<String>,
    pub staging_key: Option<String>,
    pub head: Option<String>,
    pub refs: BTreeMap<String, String>,
    pub size: Option<u64>,
    pub sha256: Option<String>,
}

/// The project document is applied to Outer's database, not copied as an
/// object. Only names travel; env values never enter a plan.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ProjectFilePlan {
    pub artifact_key: String,
    pub relative: String,
    pub staging_key: String,
    pub size: u64,
    pub sha256: String,
    pub exported_at: String,
}

/// One env name. `provisioned` rows carry no value and must be re-minted.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct EnvPlan {
    pub name: String,
    pub provisioned: bool,
}

/// The resolved Outer app this artifact installs for. The receipt and
/// manifest never carry this id; it is read from the app row and checked here.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TargetApp {
    pub app_id: String,
    pub slug: String,
    pub platform: String,
}

/// The stable identity a replay must reproduce exactly.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct IntakeIdentity {
    pub operation_key: String,
    pub fence_id: String,
    pub noite_project_id: String,
    pub slug: String,
    pub target_app_id: String,
    pub destination: DestinationView,
    pub manifest_key: String,
    pub manifest_sha256: String,
    pub manifest_size: u64,
}

impl IntakeIdentity {
    /// The canonical digest an idempotent replay must reproduce. It covers
    /// every fact the plan is bound to, so two intakes of the same receipt
    /// yield the same digest and no second state machine exists here.
    pub fn digest(&self) -> String {
        let bytes = serde_json::to_vec(self).unwrap_or_default();
        sha256_hex(&bytes)
    }
}

/// The verified, read-only install plan.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct IntakePlan {
    pub identity: IntakeIdentity,
    pub identity_digest: String,
    /// The resolved Outer target app this plan would install for.
    pub target: TargetApp,
    /// The manifest's project head (Noite identity and held state).
    pub project: ProjectHead,
    /// The artifact destination, equal to the operator authority.
    pub artifact: DestinationView,
    /// Fleet objects only: cells, owner records, R2 and KV blobs.
    pub objects: Vec<InstallObject>,
    pub cells: Vec<CellPlan>,
    pub d1: Vec<D1Plan>,
    pub git: GitInstall,
    pub project_file: ProjectFilePlan,
    pub env: Vec<EnvPlan>,
    pub secrets: Vec<String>,
    pub counts: super::export::artifact::Counts,
    pub excluded: Vec<String>,
    /// Caveats the install must carry; never a success claim.
    pub warnings: Vec<String>,
}

/// Typed intake refusal. A store/transport failure is kept separate from an
/// artifact mismatch so a caller can retry the read without treating the
/// artifact as wrong.
#[derive(Debug, thiserror::Error)]
pub enum IntakeError {
    #[error(transparent)]
    Store(#[from] TransferError),
    #[error("reverse intake source is invalid: {0}")]
    Source(String),
    #[error("trusted export receipt is invalid: {0}")]
    Receipt(String),
    #[error("transfer manifest is invalid: {0}")]
    Manifest(String),
    #[error("transfer project document is invalid: {0}")]
    Project(String),
    #[error("cell {cell} owner record is invalid: {detail}")]
    Owner { cell: String, detail: String },
    #[error("object {key} is invalid: {detail}")]
    Object { key: String, detail: String },
    #[error("object {key} is a wake object; wake data is never exported")]
    WakeNotExported { key: String },
    #[error("object {key} is in the artifact store but not in the manifest")]
    ExtraObject { key: String },
    #[error("transfer artifact exceeds its inventory limit: {0}")]
    Limit(String),
}

impl IntakeError {
    /// A store outage says nothing about the artifact. A missing or tampered
    /// object is a data mismatch, not an outage.
    pub fn is_store_outage(&self) -> bool {
        match self {
            IntakeError::Store(error) => matches!(
                error,
                TransferError::Store { .. }
                    | TransferError::Transport { .. }
                    | TransferError::Spool { .. }
                    | TransferError::Listing { .. }
            ),
            _ => false,
        }
    }
}

fn refuse_source<T>(detail: impl Into<String>) -> Result<T, IntakeError> {
    Err(IntakeError::Source(detail.into()))
}

fn refuse_receipt<T>(detail: impl Into<String>) -> Result<T, IntakeError> {
    Err(IntakeError::Receipt(detail.into()))
}

fn refuse_manifest<T>(detail: impl Into<String>) -> Result<T, IntakeError> {
    Err(IntakeError::Manifest(detail.into()))
}

fn refuse_project<T>(detail: impl Into<String>) -> Result<T, IntakeError> {
    Err(IntakeError::Project(detail.into()))
}

fn refuse_object<T>(key: &str, detail: impl Into<String>) -> Result<T, IntakeError> {
    Err(IntakeError::Object {
        key: key.to_string(),
        detail: detail.into(),
    })
}

/// The normalized artifact layout every check derives from. No string in a
/// manifest grants authority; the layout is built from the authority and the
/// operator's expectations alone.
struct Layout {
    root: String,
    fleet_prefix: String,
    slug: String,
    noite_project_id: String,
    target_app_id: String,
    operation_key: String,
    fence_id: String,
    limits: IntakeLimits,
}

impl Layout {
    fn build(
        authority: &ArtifactAuthority,
        expected: &ExpectedSource,
        receipt: &ExportReceipt,
        limits: IntakeLimits,
    ) -> Result<Self, IntakeError> {
        let operation_key = expected.operation_key.trim();
        if operation_key.is_empty()
            || operation_key.len() > MAX_OPERATION_KEY_BYTES
            || operation_key != expected.operation_key
            || operation_key.chars().any(char::is_control)
        {
            return refuse_source(format!(
                "operation key must be 1..={MAX_OPERATION_KEY_BYTES} trimmed bytes"
            ));
        }
        let fence_id = expected.fence_id.trim();
        if fence_id.is_empty()
            || fence_id.len() > MAX_FENCE_ID_BYTES
            || fence_id != expected.fence_id
            || fence_id.chars().any(char::is_control)
        {
            return refuse_source(format!(
                "fence id must be 1..={MAX_FENCE_ID_BYTES} trimmed bytes"
            ));
        }
        if !valid_identifier(&expected.noite_project_id, 128) {
            return refuse_source("expected project id is not a bounded identifier");
        }
        if !valid_slug(&expected.slug) {
            return refuse_source("expected project slug is not a bounded identifier");
        }
        if !valid_identifier(&expected.target_app_id, 128) {
            return refuse_source("expected target app id is not a bounded identifier");
        }
        if limits.max_objects == 0 || limits.max_objects > HARD_MAX_OBJECTS {
            return refuse_source(format!("max objects must be 1..={HARD_MAX_OBJECTS}"));
        }
        if limits.max_bytes == 0 || limits.max_bytes > HARD_MAX_BYTES {
            return refuse_source(format!("max bytes must be 1..={HARD_MAX_BYTES}"));
        }

        if receipt.manifest_size == 0 || receipt.manifest_size > MAX_MANIFEST_BYTES as u64 {
            return refuse_receipt(format!(
                "manifest length {} is outside 1..={MAX_MANIFEST_BYTES}",
                receipt.manifest_size
            ));
        }
        if !valid_sha256(&receipt.manifest_sha256) {
            return refuse_receipt("manifest SHA-256 is not 64 lower-case hex characters");
        }
        if receipt.project_id != expected.noite_project_id {
            return refuse_receipt("receipt names a different project id");
        }
        if receipt.operation_key != operation_key {
            return refuse_receipt("receipt names a different operation key");
        }
        if receipt.fence_id != fence_id {
            return refuse_receipt("receipt names a different certified fence");
        }
        if receipt.objects > limits.max_objects || receipt.bytes > limits.max_bytes {
            return Err(IntakeError::Limit(
                "receipt inventory is past the configured limits".into(),
            ));
        }

        let authority_view = authority.view();
        let receipt_endpoint = canonical_endpoint(&receipt.destination.endpoint)
            .map_err(|detail| IntakeError::Receipt(format!("receipt endpoint {detail}")))?;
        if receipt_endpoint != authority_view.endpoint {
            return refuse_receipt("receipt endpoint is not the configured artifact store");
        }
        if !valid_bucket(&receipt.destination.bucket) {
            return refuse_receipt("receipt bucket is not a valid bucket name");
        }
        if receipt.destination.bucket != authority_view.bucket {
            return refuse_receipt("receipt names a different artifact bucket");
        }
        let root = normalize_prefix(Some(&receipt.destination.prefix))
            .map_err(|detail| IntakeError::Receipt(format!("receipt prefix {detail}")))?;
        if root != authority_view.prefix {
            return refuse_receipt("receipt names a different artifact root");
        }

        let layout = Self {
            root,
            fleet_prefix: format!("fleets/{}/", expected.slug),
            slug: expected.slug.clone(),
            noite_project_id: expected.noite_project_id.clone(),
            target_app_id: expected.target_app_id.clone(),
            operation_key: operation_key.to_string(),
            fence_id: fence_id.to_string(),
            limits,
        };
        if receipt.manifest_key != layout.manifest_key() {
            return refuse_receipt("receipt manifest key is not <root>/manifest.json");
        }
        Ok(layout)
    }

    fn dest(&self, relative: &str) -> String {
        destination_key(&self.root, relative)
    }

    fn manifest_key(&self) -> String {
        self.dest("manifest.json")
    }

    fn project_key(&self) -> String {
        self.dest("project.json")
    }

    fn git_key(&self) -> String {
        self.dest(&format!("git/{}.bundle", self.slug))
    }

    fn cells_prefix(&self) -> String {
        format!("{}cells/", self.fleet_prefix)
    }

    fn owner_key(&self, cell: &str) -> String {
        self.dest(&format!("{}cells/{cell}/own.json", self.fleet_prefix))
    }

    fn owner_source_key(&self, cell: &str) -> String {
        format!("{}cells/{cell}/own.json", self.fleet_prefix)
    }

    /// The artifact-relative key, or a refusal when the key is outside the
    /// authority root.
    fn relative<'a>(&self, key: &'a str) -> Option<&'a str> {
        if self.root.is_empty() {
            Some(key)
        } else {
            key.strip_prefix(&format!("{}/", self.root))
        }
    }

    /// First landing place for exact bytes: always outside `fleets/{slug}`,
    /// and bound to the resolved target so two apps cannot share a root.
    fn staging_key(&self, relative: &str) -> Result<String, IntakeError> {
        let key = format!(
            "{}/{}/{}/{}",
            STAGING_ROOT, self.target_app_id, self.operation_key, relative
        );
        if !valid_object_key(&key) {
            return refuse_source(format!(
                "operation key or object path cannot form a staging key: {key:?}"
            ));
        }
        Ok(key)
    }
}

/// Verify one artifact and derive its install plan. Read-only: no native
/// object is written and no journal row is touched.
pub async fn intake(
    ctx: IntakeContext<'_>,
    expected: &ExpectedSource,
    receipt: &ExportReceipt,
) -> Result<IntakePlan, IntakeError> {
    // The store is the operator authority, not a second source of truth: a
    // store whose locator differs from the configured authority is refused
    // before any read, so a caller cannot point intake at another endpoint.
    ensure_store_is_authority(ctx.store, ctx.authority)?;
    let layout = Layout::build(ctx.authority, expected, receipt, ctx.limits)?;
    let target = resolve_target(ctx.pool, expected).await?;

    // The receipt is the only authority for the manifest's key, length and
    // digest. Check all three before parsing a single byte.
    let manifest_limit = MAX_MANIFEST_BYTES;
    let (manifest_bytes, manifest_fetched) = ctx
        .store
        .fetch_bounded(&layout.manifest_key(), manifest_limit)
        .await?;
    if manifest_fetched.size != receipt.manifest_size {
        return refuse_receipt(format!(
            "manifest length {} does not match the receipt's {}",
            manifest_fetched.size, receipt.manifest_size
        ));
    }
    if manifest_fetched.sha256 != receipt.manifest_sha256 {
        return refuse_receipt("manifest SHA-256 does not match the trusted receipt");
    }
    compare_headers(
        &layout.manifest_key(),
        &header_map(&manifest_fetched.headers),
        &generated_headers("application/json", &[("x-amz-meta-noite-kind", "manifest")]),
    )?;

    let manifest: Manifest = serde_json::from_slice(&manifest_bytes).map_err(|error| {
        IntakeError::Manifest(format!(
            "manifest is not a valid {MANIFEST_FORMAT} document: {error}"
        ))
    })?;
    let classification = validate_manifest(&layout, receipt, &manifest)?;

    // Small documents are compared with their manifest entry before parsing.
    let project_entry = &manifest.objects[classification.project];
    let project = read_project(ctx.store, &layout, &manifest, project_entry).await?;
    let mut cell_plans = Vec::with_capacity(manifest.cells.len());
    for view in &manifest.cells {
        let owner_index = classification
            .owners
            .get(&view.cell)
            .copied()
            .ok_or_else(|| IntakeError::Owner {
                cell: view.cell.clone(),
                detail: "no owner record in the manifest object list".into(),
            })?;
        let owner_entry = &manifest.objects[owner_index];
        read_blank_owner(ctx.store, owner_entry, view).await?;
        cell_plans.push(CellPlan {
            cell: view.cell.clone(),
            source_node: view.node.clone(),
            epoch: view.epoch,
            owner_key: owner_entry.key.clone(),
        });
    }
    cell_plans.sort_by(|a, b| a.cell.cmp(&b.cell));

    let git = build_git(&layout, &manifest, &classification)?;

    // An exact inventory is only meaningful on a dedicated prefix; the
    // authority already refuses an empty one.
    ensure_no_extra_objects(ctx.store, &layout, &manifest).await?;

    // Only after the receipt, layout and manifest are accepted is a private
    // spool created; the guard removes it on return, error and cancellation.
    let spool = intake_spool(ctx.spool_base)?;

    // Every body whose bytes were not already read above (the project
    // document and blank owner records were compared while they were parsed):
    // bounded stream, exact size/SHA-256/headers.
    let mut objects = Vec::new();
    for (index, entry) in manifest.objects.iter().enumerate() {
        let already_read = index == classification.project
            || classification.owners.values().any(|owner| *owner == index);
        if !already_read {
            verify_object_body(
                ctx.store,
                entry,
                &spool_file(spool.path(), index, &entry.key),
            )
            .await?;
        }
        if !matches!(
            entry.kind.as_str(),
            "cell" | "owner" | "r2" | "kv-blob" | "kv-blob-v2"
        ) {
            continue;
        }
        let relative = layout
            .relative(&entry.key)
            .ok_or_else(|| IntakeError::Object {
                key: entry.key.clone(),
                detail: "object key is outside the artifact root".into(),
            })?;
        let install_key = entry
            .source_key
            .clone()
            .unwrap_or_else(|| relative.to_string());
        objects.push(InstallObject {
            kind: entry.kind.clone(),
            artifact_key: entry.key.clone(),
            relative: relative.to_string(),
            staging_key: layout.staging_key(relative)?,
            install_key,
            size: entry.size,
            sha256: entry.sha256.clone(),
            headers: entry.headers.clone(),
        });
    }
    objects.sort_by(|a, b| a.relative.cmp(&b.relative));

    // D1 declarations: mapped by the pinned Cello cell, never by the binding.
    let mut d1 = Vec::with_capacity(manifest.d1.len());
    for view in &manifest.d1 {
        let materialized = classification
            .cell_data
            .get(&view.cell)
            .is_some_and(|data| !data.is_empty());
        d1.push(D1Plan {
            binding: view.binding.clone(),
            database: view.database.clone(),
            identity: view.identity.clone(),
            cell: view.cell.clone(),
            key_prefix: view.key_prefix.clone(),
            materialized,
            verification: view.verification.clone(),
        });
    }

    let identity = IntakeIdentity {
        operation_key: layout.operation_key.clone(),
        fence_id: layout.fence_id.clone(),
        noite_project_id: layout.noite_project_id.clone(),
        slug: layout.slug.clone(),
        target_app_id: layout.target_app_id.clone(),
        destination: ctx.authority.view(),
        manifest_key: receipt.manifest_key.clone(),
        manifest_sha256: receipt.manifest_sha256.clone(),
        manifest_size: receipt.manifest_size,
    };
    let identity_digest = identity.digest();

    let mut warnings = vec![
        manifest.snapshot.detail.clone(),
        format!(
            "the receipt is the operator-supplied durable fence evidence for {}; intake does \
             not contact Noite and cannot re-prove that every admitted source writer drained",
            layout.fence_id
        ),
    ];
    if !d1.is_empty() {
        warnings.push(
            "declared D1 databases are not logically verified: restore a detached copy of the \
             exact cell bytes, run `cello d1 export` and `PRAGMA integrity_check` there, and \
             consume that typed proof before any install; this plan has no D1 or recoverability \
             claim"
                .into(),
        );
        for db in &d1 {
            if !db.materialized {
                warnings.push(format!(
                    "D1 database {:?} is declared but has no cell objects; it is accepted as an \
                     empty declaration, never as a verified database",
                    db.database
                ));
            }
        }
    }
    if git.state == "exported" && git.head.is_some() {
        let head = git.head.as_deref().unwrap_or_default();
        if !git.refs.values().any(|sha| sha == head) {
            warnings.push(format!(
                "git HEAD {head} is detached and not named by any exported ref; the install must \
                 set it explicitly"
            ));
        }
    }

    Ok(IntakePlan {
        identity,
        identity_digest,
        target,
        project: manifest.project.clone(),
        artifact: ctx.authority.view(),
        objects,
        cells: cell_plans,
        d1,
        git,
        project_file: ProjectFilePlan {
            artifact_key: project_entry.key.clone(),
            relative: "project.json".into(),
            staging_key: layout.staging_key("project.json")?,
            size: project_entry.size,
            sha256: project_entry.sha256.clone(),
            exported_at: project.exported_at,
        },
        env: project
            .env
            .into_iter()
            .map(|record| EnvPlan {
                name: record.name,
                provisioned: !record.source.is_empty(),
            })
            .collect(),
        secrets: project.secrets.names,
        counts: manifest.counts.clone(),
        excluded: manifest.excluded.clone(),
        warnings,
    })
}

/// One cell-like object family in the manifest, by index.
struct Classification {
    project: usize,
    owners: BTreeMap<String, usize>,
    cell_data: BTreeMap<String, Vec<usize>>,
    git: Option<usize>,
}

fn validate_manifest(
    layout: &Layout,
    receipt: &ExportReceipt,
    manifest: &Manifest,
) -> Result<Classification, IntakeError> {
    if manifest.format != MANIFEST_FORMAT {
        return refuse_manifest(format!(
            "format is {:?}, expected {MANIFEST_FORMAT:?}",
            manifest.format
        ));
    }
    if manifest.operation_key != layout.operation_key {
        return refuse_manifest("manifest names a different operation key");
    }
    if manifest.fence_id != layout.fence_id {
        return refuse_manifest("manifest names a different certified fence");
    }
    if !valid_timestamp(&manifest.created_at) {
        return refuse_manifest("createdAt is not a bounded timestamp");
    }
    if manifest.destination != receipt.destination {
        return refuse_manifest("manifest destination is not the trusted receipt's destination");
    }
    validate_source(layout, &manifest.source)?;
    validate_project_head(layout, &manifest.project)?;
    if manifest.project.id != layout.noite_project_id {
        return refuse_manifest("manifest project id does not match the expected project");
    }
    // A certified quiesce sets the edge state to `held`; the export is made
    // under that hold. Anything else is not a quiesced source.
    if manifest.project.state != QUIESCED_STATE {
        return refuse_manifest(format!(
            "manifest project state is {:?}; a reverse intake requires the fence-held state {:?}",
            manifest.project.state, QUIESCED_STATE
        ));
    }
    validate_secrets(&manifest.secrets)?;
    validate_wake_and_snapshot(manifest)?;
    if receipt.fence_id != manifest.fence_id
        || receipt.operation_key != manifest.operation_key
        || receipt.project_id != manifest.project.id
    {
        return refuse_receipt("receipt identity does not match the manifest");
    }
    if receipt.cells != manifest.cells {
        return refuse_manifest("manifest cells do not match the trusted receipt");
    }
    if receipt.d1 != manifest.d1 {
        return refuse_manifest("manifest D1 inventory does not match the trusted receipt");
    }
    if receipt.git != manifest.git {
        return refuse_manifest("manifest git inventory does not match the trusted receipt");
    }
    if receipt.secrets != manifest.secrets {
        return refuse_manifest("manifest secret names do not match the trusted receipt");
    }

    validate_cells(manifest)?;
    validate_d1(layout, &manifest.d1)?;
    let classification = classify_objects(layout, manifest)?;

    let objects = u64::try_from(manifest.objects.len())
        .map_err(|_| IntakeError::Limit("object inventory is too large".into()))?;
    if manifest.counts.objects != objects {
        return refuse_manifest("counts.objects does not equal the object list length");
    }
    let mut bytes = 0_u64;
    for entry in &manifest.objects {
        bytes = bytes
            .checked_add(entry.size)
            .ok_or_else(|| IntakeError::Limit("object byte total overflows u64".into()))?;
    }
    if manifest.counts.bytes != bytes {
        return refuse_manifest("counts.bytes does not equal the sum of object sizes");
    }
    if receipt.objects != objects || receipt.bytes != bytes {
        return refuse_receipt("receipt inventory totals do not match the manifest");
    }
    if objects > layout.limits.max_objects {
        return Err(IntakeError::Limit(format!(
            "{objects} objects exceed the {} object limit",
            layout.limits.max_objects
        )));
    }
    if bytes > layout.limits.max_bytes {
        return Err(IntakeError::Limit(format!(
            "{bytes} bytes exceed the {} byte limit",
            layout.limits.max_bytes
        )));
    }
    validate_git(layout, manifest)?;
    Ok(classification)
}

fn validate_source(
    layout: &Layout,
    source: &super::export::artifact::SourceView,
) -> Result<(), IntakeError> {
    if canonical_endpoint(&source.endpoint).is_err() {
        return refuse_manifest("source endpoint is not a bare origin");
    }
    if !valid_bucket(&source.bucket) {
        return refuse_manifest("source bucket is not a valid bucket name");
    }
    if source.fleet_prefix != layout.fleet_prefix {
        return refuse_manifest(format!(
            "source fleet prefix {:?} does not match {:?}",
            source.fleet_prefix, layout.fleet_prefix
        ));
    }
    Ok(())
}

fn validate_project_head(layout: &Layout, head: &ProjectHead) -> Result<(), IntakeError> {
    if !valid_identifier(&head.id, 128) {
        return refuse_manifest("project id is not a bounded identifier");
    }
    if !valid_slug(&head.slug) {
        return refuse_manifest("project slug is not a bounded identifier");
    }
    if head.slug != layout.slug {
        return refuse_manifest("manifest project slug does not match the expected project");
    }
    if !valid_text(&head.name, 256) {
        return refuse_manifest("project name is not a bounded string");
    }
    if !valid_text(&head.subdomain, 253) || head.subdomain.contains('/') {
        return refuse_manifest("project subdomain is not a bounded host label");
    }
    if !PROJECT_STATES.contains(&head.state.as_str()) {
        return refuse_manifest(format!(
            "project state {:?} is not a known state",
            head.state
        ));
    }
    if let Some(sha) = &head.last_deploy_sha {
        if sha.len() < 4 || sha.len() > 64 || !sha.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return refuse_manifest("lastDeploySha is not a git object id");
        }
    }
    if !valid_timestamp(&head.updated_at) {
        return refuse_manifest("project updatedAt is not a bounded timestamp");
    }
    Ok(())
}

fn validate_wake_and_snapshot(manifest_doc: &Manifest) -> Result<(), IntakeError> {
    if manifest_doc.wake.exported {
        return refuse_manifest(
            "manifest claims wake data was exported; wake data is re-seeded from cells",
        );
    }
    if manifest_doc.snapshot.atomic {
        return refuse_manifest(
            "manifest claims an atomic snapshot; the export is fence-bound reads",
        );
    }
    if manifest_doc.snapshot.detail != SNAPSHOT_DETAIL {
        return refuse_manifest("manifest does not carry the exact source-snapshot caveat");
    }
    if manifest_doc.excluded.len() != EXCLUDED.len()
        || manifest_doc
            .excluded
            .iter()
            .zip(EXCLUDED)
            .any(|(actual, expected)| actual != expected)
    {
        return refuse_manifest("manifest does not carry the exact export exclusions");
    }
    Ok(())
}

fn validate_cells(manifest_doc: &Manifest) -> Result<(), IntakeError> {
    let mut seen = BTreeSet::new();
    for view in &manifest_doc.cells {
        if !valid_cell(&view.cell) {
            return refuse_manifest(format!(
                "cell name {:?} is not a bounded cell address",
                view.cell
            ));
        }
        if !seen.insert(view.cell.as_str()) {
            return refuse_manifest(format!("cell {:?} is listed twice", view.cell));
        }
        if view.node.len() > 256 || view.node.contains(char::is_control) {
            return refuse_manifest(format!(
                "cell {:?} source node is not a bounded string",
                view.cell
            ));
        }
    }
    // A D1-shaped cell with no declaration would install bytes the plan
    // cannot attribute; the exporter always declares the cells it derives.
    for cell in seen {
        if cell.starts_with("__D1Database:") && !manifest_doc.d1.iter().any(|db| db.cell == cell) {
            return refuse_manifest(format!(
                "D1-shaped cell {cell:?} has no declared database identity"
            ));
        }
    }
    Ok(())
}

fn validate_d1(layout: &Layout, d1: &[D1View]) -> Result<(), IntakeError> {
    let mut bindings: BTreeSet<&str> = BTreeSet::new();
    // Two bindings may address the same database. Without a binding there is
    // no address distinguishing a repeated declaration, so one identity may
    // appear only once that way.
    let mut bindingless_identities: BTreeSet<&str> = BTreeSet::new();
    let mut cells: BTreeMap<&str, &str> = BTreeMap::new();
    for view in d1 {
        if let Some(binding) = &view.binding {
            if !valid_text(binding, 128) || binding.contains(char::is_whitespace) {
                return refuse_manifest("D1 binding is not a bounded name");
            }
            if !bindings.insert(binding.as_str()) {
                return refuse_manifest(format!("D1 binding {binding:?} is declared twice"));
            }
        } else if !bindingless_identities.insert(view.identity.as_str()) {
            return refuse_manifest(format!(
                "D1 identity {:?} is declared twice without a binding",
                view.identity
            ));
        }
        if !valid_text(&view.database, 256) || view.database.contains('/') {
            return refuse_manifest("D1 display name is not a bounded name");
        }
        if !valid_text(&view.identity, 1024) {
            return refuse_manifest("D1 identity is not a bounded string");
        }
        if !valid_cell(&view.cell) {
            return refuse_manifest("D1 cell is not a bounded cell address");
        }
        // Recompute the pinned Cello address: the manifest cannot choose which
        // cell the install opens.
        if d1_cell_scope(&view.identity) != view.cell {
            return refuse_manifest(format!(
                "D1 identity {:?} does not map to cell {:?}",
                view.identity, view.cell
            ));
        }
        if view.key_prefix != layout.dest(&format!("{}cells/{}", layout.fleet_prefix, view.cell)) {
            return refuse_manifest(
                "D1 key prefix does not derive from the artifact root and cell",
            );
        }
        if view.verification != "required_at_import" {
            return refuse_manifest("D1 verification is not required_at_import");
        }
        if let Some(existing) = cells.insert(view.cell.as_str(), view.identity.as_str()) {
            if existing != view.identity {
                return refuse_manifest("one D1 cell is mapped to two identities");
            }
        }
    }
    Ok(())
}

fn classify_objects(
    layout: &Layout,
    manifest_doc: &Manifest,
) -> Result<Classification, IntakeError> {
    let mut seen_keys: BTreeSet<&str> = BTreeSet::new();
    let mut project: Option<usize> = None;
    let mut owners: BTreeMap<String, usize> = BTreeMap::new();
    let mut cell_data: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let mut git: Option<usize> = None;

    for (index, entry) in manifest_doc.objects.iter().enumerate() {
        validate_object_envelope(entry)?;
        if !seen_keys.insert(entry.key.as_str()) {
            return refuse_object(&entry.key, "the same object key appears twice");
        }
        let source_key = entry.source_key.as_deref();
        if source_key.is_some_and(|key| key.starts_with(&format!("{}wake/", layout.fleet_prefix)))
            || entry
                .key
                .starts_with(&layout.dest(&format!("{}wake/", layout.fleet_prefix)))
        {
            return Err(IntakeError::WakeNotExported {
                key: entry.key.clone(),
            });
        }
        if source_key.is_some_and(|key| key.starts_with(&format!("{}nodes/", layout.fleet_prefix)))
        {
            return refuse_object(&entry.key, "node lease objects are not tenant data");
        }
        match entry.kind.as_str() {
            "project" => {
                if entry.key != layout.project_key() {
                    return refuse_object(
                        &entry.key,
                        "project object is not at <root>/project.json",
                    );
                }
                if source_key.is_some() {
                    return refuse_object(&entry.key, "project object cannot name a source key");
                }
                if project.replace(index).is_some() {
                    return refuse_object(&entry.key, "more than one project object");
                }
                compare_headers(
                    &entry.key,
                    &entry.headers,
                    &generated_headers("application/json", &[("x-amz-meta-noite-kind", "project")]),
                )?;
                if entry.size == 0 || entry.size > MAX_PROJECT_BYTES {
                    return refuse_object(
                        &entry.key,
                        format!(
                            "project object size {} is outside 1..={MAX_PROJECT_BYTES}",
                            entry.size
                        ),
                    );
                }
            }
            "owner" => {
                let cell = owner_cell(layout, entry)?;
                if owners.insert(cell.clone(), index).is_some() {
                    return refuse_object(
                        &entry.key,
                        format!("cell {cell:?} has more than one owner record"),
                    );
                }
                let expected_source = layout.owner_source_key(&cell);
                if source_key != Some(expected_source.as_str()) {
                    return refuse_object(
                        &entry.key,
                        "owner source key does not derive from the fleet prefix",
                    );
                }
                compare_headers(
                    &entry.key,
                    &entry.headers,
                    &generated_headers("application/json", &[]),
                )?;
                if entry.size == 0 || entry.size > MAX_OWNER_BYTES {
                    return refuse_object(
                        &entry.key,
                        format!(
                            "owner record size {} is outside 1..={MAX_OWNER_BYTES}",
                            entry.size
                        ),
                    );
                }
            }
            "cell" => {
                let source = source_key.ok_or_else(|| IntakeError::Object {
                    key: entry.key.clone(),
                    detail: "cell object has no source key".into(),
                })?;
                let relative = source
                    .strip_prefix(&layout.fleet_prefix)
                    .and_then(|rest| rest.strip_prefix("cells/"))
                    .ok_or_else(|| IntakeError::Object {
                        key: entry.key.clone(),
                        detail: "cell source key is outside the fleet cells prefix".into(),
                    })?;
                let (cell, tail) = relative
                    .split_once('/')
                    .ok_or_else(|| IntakeError::Object {
                        key: entry.key.clone(),
                        detail: "cell source key has no object path".into(),
                    })?;
                if !valid_cell(cell) || tail.is_empty() {
                    return refuse_object(
                        &entry.key,
                        "cell source key has a malformed cell address",
                    );
                }
                if entry.key != layout.dest(source) {
                    return refuse_object(
                        &entry.key,
                        "cell key does not derive from the source key and artifact root",
                    );
                }
                cell_data.entry(cell.to_string()).or_default().push(index);
            }
            "r2" => {
                let source = source_key.ok_or_else(|| IntakeError::Object {
                    key: entry.key.clone(),
                    detail: "R2 object has no source key".into(),
                })?;
                let tail = source
                    .strip_prefix(&layout.fleet_prefix)
                    .and_then(|rest| rest.strip_prefix("r2/"))
                    .ok_or_else(|| IntakeError::Object {
                        key: entry.key.clone(),
                        detail: "R2 source key is outside the fleet r2 prefix".into(),
                    })?;
                if tail.is_empty() {
                    return refuse_object(&entry.key, "R2 source key has no object path");
                }
                if entry.key != layout.dest(source) {
                    return refuse_object(
                        &entry.key,
                        "R2 key does not derive from the source key and artifact root",
                    );
                }
            }
            kind @ ("kv-blob" | "kv-blob-v2") => {
                let source = source_key.ok_or_else(|| IntakeError::Object {
                    key: entry.key.clone(),
                    detail: "KV blob has no source key".into(),
                })?;
                let tail = source
                    .strip_prefix(&layout.fleet_prefix)
                    .and_then(|rest| match kind {
                        "kv-blob" => rest.strip_prefix("kv/blobs/"),
                        _ => rest.strip_prefix("kv/blobs-v2/"),
                    })
                    .ok_or_else(|| IntakeError::Object {
                        key: entry.key.clone(),
                        detail: format!("{kind} source key is outside its portable namespace"),
                    })?;
                if tail.is_empty() {
                    return refuse_object(
                        &entry.key,
                        format!("{kind} source key has no object path"),
                    );
                }
                if entry.key != layout.dest(source) {
                    return refuse_object(
                        &entry.key,
                        format!("{kind} key does not derive from the source key and artifact root"),
                    );
                }
            }
            "git" => {
                if entry.key != layout.git_key() {
                    return refuse_object(
                        &entry.key,
                        "git bundle is not at <root>/git/<slug>.bundle",
                    );
                }
                if source_key.is_some() {
                    return refuse_object(&entry.key, "git bundle cannot name a source key");
                }
                if git.replace(index).is_some() {
                    return refuse_object(&entry.key, "more than one git bundle");
                }
            }
            other => {
                return refuse_object(&entry.key, format!("unsupported object kind {other:?}"));
            }
        }
    }

    let project = project
        .ok_or_else(|| IntakeError::Manifest("manifest has no project document object".into()))?;

    // Every materialized cell has exactly one blank owner; an owner or a cell
    // object for an undeclared cell is out of scope. This also keeps a
    // declared-but-absent D1 database accepted: it has no owner and no cell
    // objects, so nothing is left over here.
    for view in &manifest_doc.cells {
        if !owners.contains_key(&view.cell) {
            return refuse_manifest(format!(
                "cell {:?} is materialized but has no blank owner record",
                view.cell
            ));
        }
    }
    if let Some(cell) = owners
        .keys()
        .find(|cell| !manifest_doc.cells.iter().any(|view| &view.cell == *cell))
    {
        return refuse_manifest(format!(
            "owner record for cell {cell:?} is not in the manifest cells"
        ));
    }
    if let Some(cell) = cell_data
        .keys()
        .next()
        .filter(|cell| !manifest_doc.cells.iter().any(|view| &view.cell == *cell))
    {
        return refuse_manifest(format!(
            "cell objects for {cell:?} have no owner record; no LTX without an owner"
        ));
    }

    Ok(Classification {
        project,
        owners,
        cell_data,
        git,
    })
}

/// Key syntax, digest, size and header-name checks shared by every object.
fn validate_object_envelope(entry: &ObjectEntry) -> Result<(), IntakeError> {
    if !valid_object_key(&entry.key) {
        return refuse_object(&entry.key, "object key is not a bounded relative S3 key");
    }
    if let Some(source) = &entry.source_key {
        if !valid_object_key(source) {
            return refuse_object(&entry.key, "source key is not a bounded relative S3 key");
        }
    }
    if !valid_sha256(&entry.sha256) {
        return refuse_object(&entry.key, "SHA-256 is not 64 lower-case hex characters");
    }
    if entry.size > MAX_OBJECT_BYTES {
        return refuse_object(
            &entry.key,
            format!("object size {} exceeds {MAX_OBJECT_BYTES}", entry.size),
        );
    }
    if entry.kind.is_empty() || entry.kind.len() > 32 || entry.kind.contains(char::is_control) {
        return refuse_object(&entry.key, "object kind is not a bounded token");
    }
    for (name, value) in &entry.headers {
        if name.bytes().any(|byte| byte.is_ascii_uppercase()) {
            return refuse_object(&entry.key, format!("header {name:?} is not lower-case"));
        }
        if !keeps_header(name) {
            return refuse_object(&entry.key, format!("unsupported preserved header {name:?}"));
        }
        if value.len() > MAX_HEADER_VALUE_BYTES {
            return refuse_object(&entry.key, format!("header {name:?} is too large"));
        }
        if value.chars().any(|c| c.is_control() && c != '\t') {
            return refuse_object(
                &entry.key,
                format!("header {name:?} contains a control character"),
            );
        }
    }
    if !entry.headers.contains_key("content-type") {
        return refuse_object(&entry.key, "object has no content-type");
    }
    Ok(())
}

fn owner_cell(layout: &Layout, entry: &ObjectEntry) -> Result<String, IntakeError> {
    let relative = entry
        .key
        .strip_prefix(&layout.dest(&layout.cells_prefix()))
        .and_then(|rest| rest.strip_suffix("/own.json"))
        .ok_or_else(|| IntakeError::Object {
            key: entry.key.clone(),
            detail: "owner object is not under <root>/<fleet>/cells/<cell>/own.json".into(),
        })?;
    if !valid_cell(relative) {
        return refuse_object(&entry.key, "owner object has a malformed cell address");
    }
    if entry.key != layout.owner_key(relative) {
        return refuse_object(
            &entry.key,
            "owner key does not derive from the artifact root and cell",
        );
    }
    Ok(relative.to_string())
}

fn validate_git(layout: &Layout, manifest_doc: &Manifest) -> Result<(), IntakeError> {
    let git: &GitView = &manifest_doc.git;
    match git.state.as_str() {
        "empty" => {
            if git.key.is_some()
                || git.head.is_some()
                || git.size.is_some()
                || git.sha256.is_some()
                || !git.refs.is_empty()
            {
                return refuse_manifest("git state is empty but the view carries a bundle");
            }
        }
        "exported" => {
            let key = git.key.as_deref().ok_or_else(|| {
                IntakeError::Manifest("git state is exported without a key".into())
            })?;
            if key != layout.git_key() {
                return refuse_manifest("git bundle key does not derive from the artifact root");
            }
            let size = git
                .size
                .ok_or_else(|| IntakeError::Manifest("git bundle has no size".into()))?;
            if size == 0 || size > MAX_OBJECT_BYTES {
                return refuse_manifest("git bundle size is outside the object bound");
            }
            let sha = git
                .sha256
                .as_deref()
                .ok_or_else(|| IntakeError::Manifest("git bundle has no SHA-256".into()))?;
            if !valid_sha256(sha) {
                return refuse_manifest("git bundle SHA-256 is not 64 lower-case hex characters");
            }
            if git.refs.is_empty() {
                return refuse_manifest("git state is exported with no refs");
            }
            for (name, value) in &git.refs {
                if !name.starts_with("refs/")
                    || name.len() > MAX_OBJECT_KEY_BYTES
                    || name.contains(char::is_control)
                {
                    return refuse_manifest("git ref name is not a bounded refs/ name");
                }
                if !valid_hex(value, &[40, 64]) {
                    return refuse_manifest(format!("git ref {name:?} is not a git object id"));
                }
            }
            if let Some(head) = &git.head {
                if !valid_hex(head, &[40, 64]) {
                    return refuse_manifest("git HEAD is not a git object id");
                }
            }
        }
        other => return refuse_manifest(format!("unsupported git state {other:?}")),
    }
    Ok(())
}

fn build_git(
    layout: &Layout,
    manifest_doc: &Manifest,
    classification: &Classification,
) -> Result<GitInstall, IntakeError> {
    let entry = classification
        .git
        .map(|index| manifest_doc.objects[index].clone());
    if manifest_doc.git.state == "exported" {
        let entry = entry.ok_or_else(|| {
            IntakeError::Manifest("git state is exported but no bundle object exists".into())
        })?;
        let sha = manifest_doc.git.sha256.as_deref().unwrap_or_default();
        if entry.size != manifest_doc.git.size.unwrap_or_default() || entry.sha256 != sha {
            return refuse_object(
                &entry.key,
                "git bundle entry does not match the manifest git view",
            );
        }
        let mut expected = generated_headers(
            "application/x-git-bundle",
            &[
                ("x-amz-meta-noite-kind", "git-bundle"),
                ("x-amz-meta-noite-sha256", sha),
            ],
        );
        if let Some(head) = manifest_doc.git.head.as_deref().filter(|head| {
            !head.is_empty()
                && head.len() <= 1024
                && head.bytes().all(|byte| (0x20..=0x7e).contains(&byte))
        }) {
            expected.insert("x-amz-meta-noite-head".into(), head.into());
        }
        compare_headers(&entry.key, &entry.headers, &expected)?;
        let relative = layout
            .relative(&entry.key)
            .ok_or_else(|| IntakeError::Object {
                key: entry.key.clone(),
                detail: "git bundle key is outside the artifact root".into(),
            })?
            .to_string();
        let staging_key = layout.staging_key(&relative)?;
        return Ok(GitInstall {
            state: manifest_doc.git.state.clone(),
            artifact_key: Some(entry.key),
            relative: Some(relative),
            staging_key: Some(staging_key),
            head: manifest_doc.git.head.clone(),
            refs: manifest_doc.git.refs.clone(),
            size: manifest_doc.git.size,
            sha256: manifest_doc.git.sha256.clone(),
        });
    }
    if entry.is_some() {
        return refuse_manifest("git state is empty but a git object exists");
    }
    Ok(GitInstall::empty())
}

impl GitInstall {
    fn empty() -> Self {
        Self {
            state: "empty".into(),
            artifact_key: None,
            relative: None,
            staging_key: None,
            head: None,
            refs: BTreeMap::new(),
            size: None,
            sha256: None,
        }
    }
}

async fn read_project(
    store: &TransferStore,
    layout: &Layout,
    manifest_doc: &Manifest,
    entry: &ObjectEntry,
) -> Result<ProjectDoc, IntakeError> {
    let limit = usize::try_from(MAX_PROJECT_BYTES).unwrap_or(usize::MAX);
    // The project document carries plaintext env values: read it in memory so
    // no protected value ever reaches a spool file.
    let (bytes, fetched) = store.fetch_bounded_memory(&entry.key, limit).await?;
    compare_entry(entry, &fetched)?;
    let doc: ProjectDoc = serde_json::from_slice(&bytes).map_err(|error| {
        IntakeError::Project(format!(
            "project document is not a valid {PROJECT_FORMAT} document: {error}"
        ))
    })?;
    validate_project_doc(layout, manifest_doc, &doc)?;
    Ok(doc)
}

async fn read_blank_owner(
    store: &TransferStore,
    entry: &ObjectEntry,
    view: &CellView,
) -> Result<(), IntakeError> {
    let limit = usize::try_from(MAX_OWNER_BYTES).unwrap_or(usize::MAX);
    let (bytes, fetched) = store.fetch_bounded(&entry.key, limit).await?;
    compare_entry(entry, &fetched)?;
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct BlankOwner {
        node: String,
        epoch: u64,
    }
    let owner: BlankOwner = serde_json::from_slice(&bytes).map_err(|error| IntakeError::Owner {
        cell: view.cell.clone(),
        detail: format!("owner record is not a blank owner document: {error}"),
    })?;
    if !owner.node.is_empty() {
        return Err(IntakeError::Owner {
            cell: view.cell.clone(),
            detail: "owner record names a node; the export must write a blank record".into(),
        });
    }
    if owner.epoch != view.epoch {
        return Err(IntakeError::Owner {
            cell: view.cell.clone(),
            detail: format!(
                "owner epoch {} does not match the manifest epoch {}",
                owner.epoch, view.epoch
            ),
        });
    }
    Ok(())
}

fn validate_project_doc(
    layout: &Layout,
    manifest_doc: &Manifest,
    doc: &ProjectDoc,
) -> Result<(), IntakeError> {
    if doc.format != PROJECT_FORMAT {
        return refuse_project(format!(
            "format is {:?}, expected {PROJECT_FORMAT:?}",
            doc.format
        ));
    }
    if !valid_timestamp(&doc.exported_at) {
        return refuse_project("exportedAt is not a bounded timestamp");
    }
    if doc.project != manifest_doc.project {
        return refuse_project("project head differs from the manifest's project head");
    }
    if doc.project.id != layout.noite_project_id || doc.project.slug != layout.slug {
        return refuse_project("project head is not the expected project");
    }
    validate_project_head(layout, &doc.project)?;
    if doc.secrets != manifest_doc.secrets {
        return refuse_project("secret names differ from the manifest");
    }
    validate_secrets(&doc.secrets)?;
    validate_limits(&doc.limits)?;

    if doc.env.len() > 10_000 {
        return refuse_project("env inventory is too large");
    }
    let mut names: BTreeSet<&str> = BTreeSet::new();
    for record in &doc.env {
        if !valid_text(&record.name, 256) {
            return refuse_project("env name is not a bounded string");
        }
        if !names.insert(record.name.as_str()) {
            return refuse_project(format!("env name {:?} appears twice", record.name));
        }
        let provisioned = match record.source.as_str() {
            "" => false,
            "auth-default" | "void-proxy-token" | "void-sandbox-admission" => true,
            other => return refuse_project(format!("env source {other:?} is not a known source")),
        };
        if provisioned && !record.value.is_empty() {
            return refuse_project(format!(
                "provisioned env {:?} carries a value; the destination must re-mint it",
                record.name
            ));
        }
        if !valid_timestamp(&record.updated_at) {
            return refuse_project("env updatedAt is not a bounded timestamp");
        }
    }
    // A name is either a secret or a plaintext var, never both.
    for name in &doc.secrets.names {
        if names.contains(name.as_str()) {
            return refuse_project(format!(
                "name {name:?} is both a plaintext env value and a secret"
            ));
        }
    }
    Ok(())
}

fn validate_secrets(secrets: &super::export::artifact::SecretsView) -> Result<(), IntakeError> {
    if secrets.exported {
        return refuse_manifest("secrets are marked exported; values never leave the instance");
    }
    if !secrets.reset_required {
        return refuse_manifest("secrets are not marked reset_required");
    }
    if secrets.names.len() > 10_000 {
        return refuse_manifest("secret name inventory is too large");
    }
    let mut seen = BTreeSet::new();
    for name in &secrets.names {
        if !valid_text(name, 256) {
            return refuse_manifest("secret name is not a bounded string");
        }
        if !seen.insert(name.as_str()) {
            return refuse_manifest(format!("secret name {name:?} appears twice"));
        }
    }
    Ok(())
}

fn validate_limits(limits: &LimitsView) -> Result<(), IntakeError> {
    let nonnegative = [
        limits.client_rpm,
        limits.app_rpm,
        limits.memory_mb,
        limits.cpu_max_percent,
        limits.pids_max,
        limits.sleep_after_s,
        limits.monthly_cap,
        limits.log_retention_days,
        limits.backups_keep,
    ];
    if nonnegative
        .iter()
        .any(|value| value.is_some_and(|value| value < 0))
    {
        return refuse_project("limits contain a negative value");
    }
    if !matches!(limits.index_policy.as_str(), "index" | "noindex") {
        return refuse_project("index policy is not `index` or `noindex`");
    }
    Ok(())
}

async fn ensure_no_extra_objects(
    store: &TransferStore,
    layout: &Layout,
    manifest_doc: &Manifest,
) -> Result<(), IntakeError> {
    let prefix = format!("{}/", layout.root);
    let max = layout.limits.max_objects.saturating_add(2);
    let listed = store
        .list_bounded(&prefix, max)
        .await
        .map_err(|error| match error {
            TransferError::InventoryLimit { prefix, limit } => IntakeError::Limit(format!(
                "artifact prefix {prefix:?} holds more than {limit} objects"
            )),
            other => other.into(),
        })?;
    let manifest_key = layout.manifest_key();
    let mut allowed: BTreeSet<&str> = manifest_doc
        .objects
        .iter()
        .map(|entry| entry.key.as_str())
        .collect();
    allowed.insert(manifest_key.as_str());
    for key in listed {
        if !allowed.contains(key.as_str()) {
            return Err(IntakeError::ExtraObject { key });
        }
    }
    Ok(())
}

async fn verify_object_body(
    store: &TransferStore,
    entry: &ObjectEntry,
    spool: &Path,
) -> Result<(), IntakeError> {
    let fetched = store
        .fetch_to_file_bounded(&entry.key, spool, entry.size)
        .await;
    let fetched = match fetched {
        Ok(fetched) => fetched,
        Err(error) => {
            let _ = std::fs::remove_file(spool);
            return match error {
                TransferError::ReadLimit { .. } => {
                    refuse_object(&entry.key, "body is larger than the manifest size")
                }
                other => Err(other.into()),
            };
        }
    };
    let compared = compare_entry(entry, &fetched);
    let _ = std::fs::remove_file(spool);
    compared
}

fn compare_entry(
    entry: &ObjectEntry,
    fetched: &super::export::store::Fetched,
) -> Result<(), IntakeError> {
    if fetched.size != entry.size {
        return refuse_object(
            &entry.key,
            format!(
                "size mismatch: manifest says {}, store returned {}",
                entry.size, fetched.size
            ),
        );
    }
    if fetched.sha256 != entry.sha256 {
        return refuse_object(
            &entry.key,
            "SHA-256 mismatch between the manifest and the store",
        );
    }
    if header_map(&fetched.headers) != entry.headers {
        return refuse_object(&entry.key, "header set differs from the manifest");
    }
    Ok(())
}

fn compare_headers(
    key: &str,
    actual: &BTreeMap<String, String>,
    expected: &BTreeMap<String, String>,
) -> Result<(), IntakeError> {
    if actual == expected {
        return Ok(());
    }
    let missing: Vec<&str> = expected
        .keys()
        .filter(|name| !actual.contains_key(*name))
        .map(String::as_str)
        .collect();
    let extra: Vec<&str> = actual
        .keys()
        .filter(|name| !expected.contains_key(*name))
        .map(String::as_str)
        .collect();
    refuse_object(
        key,
        format!(
            "header set differs from the generated object: missing {missing:?}, extra {extra:?}"
        ),
    )
}

fn generated_headers(content_type: &str, extra: &[(&str, &str)]) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    headers.insert("content-type".to_string(), content_type.to_string());
    for (name, value) in extra {
        headers.insert(name.to_ascii_lowercase(), value.to_string());
    }
    headers
}

/// Prove the store handed to intake is the configured authority. The
/// receipt, the manifest and the caller can otherwise name different stores;
/// only the operator's authority is trusted, and the store must be that same
/// endpoint, bucket and region.
fn ensure_store_is_authority(
    store: &TransferStore,
    authority: &ArtifactAuthority,
) -> Result<(), IntakeError> {
    let locator = store.locator();
    let endpoint = canonical_endpoint(&locator.endpoint)
        .map_err(|detail| IntakeError::Source(format!("artifact store endpoint {detail}")))?;
    if endpoint != authority.endpoint
        || locator.bucket != authority.bucket
        || locator.region != authority.region
    {
        return refuse_source("the artifact store is not the configured authority");
    }
    Ok(())
}

/// Resolve the Outer app this artifact would install for. The manifest cannot
/// name it, so the row is the only authority: it must exist, be the expected
/// slug, still be native, and have no live fence or nonterminal operation.
async fn resolve_target(
    pool: &sqlx::SqlitePool,
    expected: &ExpectedSource,
) -> Result<TargetApp, IntakeError> {
    let row: Option<(String, String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT id, slug, platform, migration_state, migration_operation_id \
         FROM app WHERE id = ?1",
    )
    .bind(&expected.target_app_id)
    .fetch_optional(pool)
    .await
    .map_err(|_| IntakeError::Source("cannot read the target app row".into()))?;
    let Some((app_id, slug, platform, migration_state, migration_operation_id)) = row else {
        return refuse_source("target app does not exist");
    };
    if slug != expected.slug {
        return refuse_source("target app slug does not match the expected project");
    }
    if platform != "native" {
        return refuse_source("target app is not on the native platform");
    }
    if migration_state != "none" || migration_operation_id.is_some() {
        return refuse_source("target app has a live migration fence");
    }
    let active: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM app_migration WHERE app_id = ?1 \
         AND phase NOT IN ('completed', 'rolled_back', 'failed')",
    )
    .bind(&expected.target_app_id)
    .fetch_one(pool)
    .await
    .map_err(|_| IntakeError::Source("cannot read the target migration journal".into()))?;
    if active > 0 {
        return refuse_source("target app has an active migration operation");
    }
    Ok(TargetApp {
        app_id,
        slug,
        platform,
    })
}

/// A fresh, random, owner-only spool directory for one intake. The guard
/// removes it (and any partial tenant bytes) on return, error and
/// cancellation; the mode is verified, never chmodded.
fn intake_spool(base: Option<&Path>) -> Result<tempfile::TempDir, IntakeError> {
    let builder = super::export::store::private_dir_builder("outer-intake-");
    let dir = match base {
        Some(base) => builder.tempdir_in(base),
        None => builder.tempdir(),
    }
    .map_err(|_| IntakeError::Source("cannot create a private intake spool directory".into()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(dir.path())
            .map_err(|_| IntakeError::Source("cannot inspect the intake spool directory".into()))?
            .permissions()
            .mode()
            & 0o777;
        if mode != 0o700 {
            return refuse_source("the intake spool directory is not owner-only");
        }
    }
    Ok(dir)
}

fn spool_file(dir: &Path, index: usize, key: &str) -> PathBuf {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let name = key
        .rsplit('/')
        .next()
        .unwrap_or("object")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .take(64)
        .collect::<String>();
    dir.join(format!("{index:05}-{stamp}-{name}"))
}

fn valid_bucket(bucket: &str) -> bool {
    !bucket.is_empty()
        && bucket.len() <= 255
        && !bucket.contains('/')
        && !bucket.contains(char::is_control)
}

fn valid_hex(value: &str, lengths: &[usize]) -> bool {
    lengths.contains(&value.len())
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn valid_timestamp(value: &str) -> bool {
    !value.is_empty() && value.len() <= 64 && !value.contains(char::is_control)
}
