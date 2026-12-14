//! The `noite-transfer-manifest-v1` artifact wire format, produced for a
//! native Outer app.
//!
//! Noite's importer verifies this exact shape (`service/transfer_artifact.rs`
//! and `service/transfer_import.rs` at Noite #452). Every key, id and digest
//! below is derived here, not copied from the source store. Tests pin the
//! derivation to the verifier's rules; a change here needs the matching
//! Noite change.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub const MANIFEST_FORMAT: &str = "noite-transfer-manifest-v1";
pub const PROJECT_FORMAT: &str = "noite-transfer-project-v1";
pub const SNAPSHOT_DETAIL: &str = "fence-bound object reads, not an atomic snapshot: a write admitted before the certified fence can land while the copy runs; re-verify the destination before cutover";

/// Every caveat a manifest must state. The importer refuses a manifest that
/// drops or reorders one.
pub const EXCLUDED: &[&str] = &[
    "fleets/{slug}/wake/** (wake data is re-seeded from cells/)",
    "fleets/{slug}/cells/{cell}/own.json (source owner record; a blank record is written instead)",
    "fleets/{slug}/nodes/** (node leases are not tenant data)",
    "fleets/{slug}/kv/** outside kv/blobs/ and kv/blobs-v2/ (only the portable KV large-value namespaces are exported)",
    "deploy, runtime, telemetry and grant objects (never project data)",
    "cello d1 export dumps (D1 bytes ride in the cells/__D1Database:* cell objects; a detached restored copy is verified at import, never by waking the fenced source)",
    "sealed secret values (names are listed; the destination must re-set them)",
];

/// The fleet-wide D1 namespace key and reserved class name, byte-identical
/// to Cello 0.3.9 (`engine_api::D1_NAMESPACE_KEY`, `deploy::D1_CLASS`).
const D1_NAMESPACE_KEY: &str = "cells:v1:d1:__D1Database";
const D1_CLASS: &str = "__D1Database";

pub const MAX_OPERATION_KEY_BYTES: usize = 128;
pub const MAX_FENCE_ID_BYTES: usize = 64;
pub const MAX_MANIFEST_BYTES: usize = 16 * 1024 * 1024;

/// S3 rejects an object key over 1024 UTF-8 bytes.
pub const MAX_OBJECT_KEY_BYTES: usize = 1024;

/// Typed transfer failure. Never carries a URL or a credential.
#[derive(Debug, thiserror::Error)]
pub enum TransferError {
    #[error("object store {op} failed with status {status}")]
    Store { op: &'static str, status: u16 },
    #[error("object store transport failed during {op}")]
    Transport { op: &'static str },
    #[error("source object {key} is missing")]
    MissingSource { key: String },
    #[error("object {key} size mismatch: expected {expected}, got {actual}")]
    SizeMismatch {
        key: String,
        expected: u64,
        actual: u64,
    },
    #[error("object {key} sha256 mismatch: expected {expected}, got {actual}")]
    Sha256Mismatch {
        key: String,
        expected: String,
        actual: String,
    },
    #[error("object {key} metadata mismatch: {detail}")]
    MetadataMismatch { key: String, detail: String },
    #[error("object {key} metadata cannot be represented: {detail}")]
    MetadataInvalid { key: String, detail: String },
    #[error("object {key} is {size} bytes; the export supports at most 5 GiB per object")]
    TooLarge { key: String, size: u64 },
    #[error("object {key} exceeds the {limit}-byte read limit")]
    ReadLimit { key: String, limit: u64 },
    #[error("listing {prefix} failed: {detail}")]
    Listing { prefix: String, detail: String },
    #[error("listing {prefix} exceeds the {limit}-object bound")]
    InventoryLimit { prefix: String, limit: u64 },
    #[error("local export spool failed: {detail}")]
    Spool { detail: String },
}

impl TransferError {
    /// A store outage is retryable; every other variant is a data mismatch
    /// that must fail the export.
    pub fn is_store_failure(&self) -> bool {
        matches!(
            self,
            TransferError::Store { .. }
                | TransferError::Transport { .. }
                | TransferError::Spool { .. }
                | TransferError::Listing { .. }
        )
    }
}

/// Cello 0.3.9 `d1_cell_scope`: the cell a database's bytes live at, from
/// its canonical identity (never a binding name) by two HMAC-SHA256 rounds.
pub fn d1_cell_scope(database_identity: &str) -> String {
    use hmac::{Hmac, KeyInit, Mac};
    use sha2::{Digest, Sha256};

    let key: [u8; 32] = Sha256::digest(D1_NAMESPACE_KEY.as_bytes()).into();
    let mut id = [0_u8; 32];
    let mut mac = Hmac::<Sha256>::new_from_slice(&key).expect("HMAC accepts any key size");
    mac.update(database_identity.as_bytes());
    let first = mac.finalize().into_bytes();
    id[..16].copy_from_slice(&first.as_slice()[..16]);
    let mut mac = Hmac::<Sha256>::new_from_slice(&key).expect("HMAC accepts any key size");
    mac.update(&id[..16]);
    let second = mac.finalize().into_bytes();
    id[16..].copy_from_slice(&second.as_slice()[..16]);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut hex = String::with_capacity(64);
    for byte in id {
        hex.push(HEX[(byte >> 4) as usize] as char);
        hex.push(HEX[(byte & 0x0f) as usize] as char);
    }
    format!("{D1_CLASS}:{hex}")
}

/// A bare origin: scheme, host and port only, no userinfo/path/query/fragment.
pub fn canonical_endpoint(raw: &str) -> Result<String, String> {
    let url = reqwest::Url::parse(raw.trim()).map_err(|_| "is not a URL".to_string())?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("must be http(s)".to_string());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("must not carry userinfo".to_string());
    }
    if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
        return Err("must be a bare origin".to_string());
    }
    Ok(url.origin().ascii_serialization())
}

/// `a//b/` -> `a/b`, refusing `.`/`..` segments and control characters.
pub fn normalize_prefix(raw: Option<&str>) -> Result<String, String> {
    let raw = raw.unwrap_or("").trim();
    if raw.is_empty() {
        return Ok(String::new());
    }
    if raw.chars().any(|c| c.is_control() || c == '\\') {
        return Err("contains a control character".to_string());
    }
    let parts: Vec<&str> = raw
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    if parts
        .iter()
        .any(|segment| *segment == "." || *segment == "..")
    {
        return Err("must not contain `.` or `..` segments".to_string());
    }
    Ok(parts.join("/"))
}

pub fn destination_key(prefix: &str, relative: &str) -> String {
    if prefix.is_empty() {
        relative.to_string()
    } else {
        format!("{prefix}/{relative}")
    }
}

pub fn valid_object_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= MAX_OBJECT_KEY_BYTES
        && !key.starts_with('/')
        && !key.ends_with('/')
        && !key.contains('\0')
        && !key.contains('\\')
        && !key.contains(char::is_control)
        && key
            .split('/')
            .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
}

pub fn valid_identifier(value: &str, max: usize) -> bool {
    !value.is_empty()
        && value.len() <= max
        && !value.contains('/')
        && !value.contains(char::is_control)
}

pub fn valid_slug(value: &str) -> bool {
    valid_identifier(value, 128) && !value.contains(char::is_whitespace)
}

pub fn valid_cell(cell: &str) -> bool {
    !cell.is_empty()
        && cell.len() <= 256
        && cell != "."
        && cell != ".."
        && !cell.contains('/')
        && !cell.contains(char::is_control)
}

pub fn valid_text(value: &str, max: usize) -> bool {
    !value.is_empty() && value.len() <= max && !value.contains(char::is_control)
}

pub fn valid_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// RFC 3339 with milliseconds, the bounded timestamp Noite accepts.
pub fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

pub fn millis_iso(ms: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms)
        .unwrap_or_else(chrono::Utc::now)
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DestinationView {
    pub endpoint: String,
    pub bucket: String,
    pub prefix: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SourceView {
    pub endpoint: String,
    pub bucket: String,
    pub fleet_prefix: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProjectHead {
    pub id: String,
    pub slug: String,
    pub name: String,
    pub subdomain: String,
    pub state: String,
    pub last_deploy_sha: Option<String>,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EnvRecord {
    pub name: String,
    pub value: String,
    pub updated_at: String,
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SecretsView {
    pub exported: bool,
    pub reset_required: bool,
    pub names: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LimitDefaults {
    pub client_rpm: u32,
    pub app_rpm: u32,
    pub memory_mb: u32,
    pub memory_max_mb: Option<u32>,
    pub cpu_max_percent: Option<u32>,
    pub cpu_max_percent_max: u32,
    pub pids_max: u64,
    pub pids_max_max: u64,
    pub default_sleep_after_s: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LimitsView {
    pub client_rpm: Option<i64>,
    pub app_rpm: Option<i64>,
    pub memory_mb: Option<i64>,
    pub cpu_max_percent: Option<i64>,
    pub pids_max: Option<i64>,
    pub sleep_after_s: Option<i64>,
    pub index_policy: String,
    pub monthly_cap: Option<i64>,
    pub log_retention_days: Option<i64>,
    pub backups_keep: Option<i64>,
    pub per_client: bool,
    pub defaults: LimitDefaults,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProjectDoc {
    pub format: String,
    pub exported_at: String,
    pub project: ProjectHead,
    pub limits: LimitsView,
    pub env: Vec<EnvRecord>,
    pub secrets: SecretsView,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ObjectEntry {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_key: Option<String>,
    pub key: String,
    pub size: u64,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CellView {
    pub cell: String,
    pub node: String,
    pub epoch: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct D1View {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<String>,
    pub database: String,
    pub identity: String,
    pub cell: String,
    pub key_prefix: String,
    pub verification: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GitView {
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub refs: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WakeView {
    pub exported: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SnapshotView {
    pub atomic: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Counts {
    pub objects: u64,
    pub bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Manifest {
    pub format: String,
    pub operation_key: String,
    pub fence_id: String,
    pub created_at: String,
    pub source: SourceView,
    pub destination: DestinationView,
    pub project: ProjectHead,
    pub objects: Vec<ObjectEntry>,
    pub cells: Vec<CellView>,
    pub d1: Vec<D1View>,
    pub git: GitView,
    pub wake: WakeView,
    pub snapshot: SnapshotView,
    pub secrets: SecretsView,
    pub counts: Counts,
    pub excluded: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ExportReceipt {
    pub operation_key: String,
    pub project_id: String,
    pub fence_id: String,
    pub destination: DestinationView,
    pub manifest_key: String,
    pub manifest_sha256: String,
    pub manifest_size: u64,
    pub objects: u64,
    pub bytes: u64,
    pub cells: Vec<CellView>,
    pub d1: Vec<D1View>,
    pub git: GitView,
    pub secrets: SecretsView,
}

/// The artifact store and credentials a destination importer reads from.
/// Request-only: never journaled, printed or included in a receipt.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ImportSource {
    pub endpoint: String,
    pub bucket: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    pub access_key_id: String,
    pub secret_access_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
}

/// Never let an artifact credential reach a `Debug` line.
impl std::fmt::Debug for ImportSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImportSource")
            .field("endpoint", &self.endpoint)
            .field("bucket", &self.bucket)
            .field("prefix", &self.prefix)
            .field("region", &self.region)
            .field("access_key_id", &"[redacted]")
            .field("secret_access_key", &"[redacted]")
            .field(
                "session_token",
                &self.session_token.as_ref().map(|_| "[redacted]"),
            )
            .finish()
    }
}

/// `POST /api/v1/projects/{id}/transfer/import` body. The receipt is the exact
/// certified export receipt the journal stored; the source credentials are
/// request-only.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportRequest {
    pub operation_key: String,
    pub receipt: ExportReceipt,
    pub source: ImportSource,
}

/// What Noite's importer installed. The destination stays `held`; the caller
/// must deploy and verify before activating. No field carries a credential.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ImportReceipt {
    pub operation_key: String,
    /// Destination project id.
    pub project_id: String,
    /// Source project id carried by the artifact (Outer's app id).
    pub source_project_id: String,
    /// The project slug both sides share.
    pub source_slug: String,
    pub fence_id: String,
    pub manifest_sha256: String,
    pub manifest_size: u64,
    pub project_sha256: String,
    /// Every installed object except the manifest and the git bundle.
    pub objects: u64,
    pub bytes: u64,
    pub cells: Vec<CellView>,
    pub d1: Vec<D1View>,
    pub git: GitView,
    /// Secret names installed as name-only rows; values are never exported.
    pub secrets_required: Vec<String>,
    pub env: Vec<String>,
    /// Always `held`: an import never activates the project.
    pub state: String,
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// The artifact-level refusal. Every variant names the fact that failed; a
/// caller never has to guess which object or declaration is unsupported.
#[derive(Debug, thiserror::Error)]
pub enum ArtifactError {
    #[error(transparent)]
    Transfer(#[from] TransferError),
    #[error("app {slug:?} is not on the native platform; there is no native source to export")]
    NotNative { slug: String },
    #[error("app {slug:?} has an in-flight deploy; stop it or wait before exporting")]
    DeployInFlight { slug: String },
    #[error("app {slug:?} has a pending prefix cleanup; finish it before exporting")]
    CleanupInFlight { slug: String },
    #[error("app {slug:?} has {count} unsurrendered write lease(s); the source did not drain")]
    LeaseNotDrained { slug: String, count: u64 },
    #[error(
        "app {slug:?} has {count} unsettled source mutation(s); their remote outcome must be resolved before certification"
    )]
    DataIntentUnsettled { slug: String, count: u64 },
    #[error("the source fleet was not certified stopped: {detail}")]
    StopNotCertified { detail: String },
    #[error("the export destination is not empty; use a fresh prefix")]
    DestinationNotEmpty,
    #[error("the export destination holds object {key:?} from another operation")]
    DestinationConflict { key: String },
    #[error("cell {cell:?} has data but no own.json owner record; cannot certify its epoch")]
    OwnerMissing { cell: String },
    #[error("cell {cell:?} has an unreadable own.json owner record: {detail}")]
    OwnerInvalid { cell: String, detail: String },
    #[error("the deployed D1 config is not exportable: {detail}")]
    D1Config { detail: String },
    #[error("D1 binding {binding:?} is declared twice")]
    D1DuplicateBinding { binding: String },
    #[error("D1 cells map inconsistently: cell {cell:?} is claimed by two identities")]
    D1CellConflict { cell: String },
    #[error("the export would write {key:?}, which is not a bounded S3 key")]
    UnsafeKey { key: String },
    #[error("the app field {field:?} cannot be represented in the artifact")]
    UnsupportedProjectField { field: &'static str },
    #[error("secret name {name:?} cannot be represented in the artifact")]
    UnsupportedSecretName { name: String },
    #[error("the source object tree changed during the export: {detail}")]
    SourceChanged { detail: String },
    #[error("the artifact is too large: {detail}")]
    TooLarge { detail: String },
    #[error("the journal refused the export: {detail}")]
    Journal { detail: String },
    #[error("reading the source git mirror failed: {detail}")]
    Git { detail: String },
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}
