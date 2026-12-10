//! Typed contract for the Noite `/v2` calls a reverse mover makes: quiesce a
//! project's source, export it under the certified fence, and resume only on
//! the rollback path.
//!
//! This module is deliberately not wired to `platform::noite` yet. It pins the
//! request shapes, the grant scopes, the exactly-once semantics and the
//! conflict vocabulary, so the future client adapter cannot invent a retry
//! that would waive a proof:
//!
//! - A replay is only ever the *identical* `operation_key`, `fence_id` and
//!   destination. Noite binds those into its idempotency hash; a different
//!   value under the same key is `idempotency_key_mismatch`, never a new
//!   identity.
//! - A failed export is not retried under the same key. A new key also needs a
//!   fence re-certified as `quiesced`; a stale fence is never exported.
//! - A transport failure with no response is not success. The caller replays
//!   the identical body until Noite returns its stored receipt.
//! - No `/ready`, wake, resume or store probe is used to argue that the source
//!   drained. Only the fence receipt's `quiesced` + `certified` evidence is
//!   accepted, and [`crate::apps::reverse`] re-verifies the artifact itself.
//!
//! Nothing here opens a socket; the trait is the seam the client lands on.
//!
//! # Concrete next step (native writer stays disabled)
//!
//! 1. In a later PR, implement [`NoiteTransferClient`] on `NoitePlatform` in
//!    the shared client module (not before the migration journal exists): mint
//!    `instance:state`, POST `/quiesce` with one stable key, and require
//!    [`FenceVerdict::Quiesced`] from [`fence_verdict`] before any export. The
//!    returned `fence_id` and receipt are journaled by the mover, never by this
//!    module.
//! 2. POST `/transfer/export` with [`ExportRequest`] built from
//!    [`ExportRequest::new`]. Replay the *identical* key/fence/destination only
//!    on [`ExportReplay::InProgress`] or a transport failure with no answer.
//!    Every other code is terminal for that key (see
//!    [`classify_export_refusal`]).
//! 3. Hand the returned receipt plus the operator authority to
//!    [`crate::apps::reverse::intake`], which resolves the Outer target row and
//!    refuses it unless it is the expected slug, still native, and has no live
//!    fence or operation. The resulting plan names exact
//!    `imports/{target_app_id}/{operation_key}/...` staging keys; a future
//!    staging writer may
//!    copy verified bytes there using the same bounded store reads, but it
//!    must not write a live `fleets/{slug}/` object, change `app.platform`,
//!    start a fleet or touch the ingress until the migration journal and the
//!    separate detached D1/recovery proof types exist.

use std::future::Future;

use serde::{Deserialize, Serialize};

use crate::apps::export::artifact::{DestinationView, ExportReceipt};
use crate::platform::PlatformError;

/// The narrowest grant that starts or reads a quiesce. Noite accepts
/// `instance:state` (or `instance:admin`) for this route.
pub const QUIESCE_SCOPE: &str = "instance:state";
/// The export route is instance-level: `instance:state` or `instance:admin`.
pub const EXPORT_SCOPE: &str = "instance:state";
/// Resume is rollback-only and instance-level.
pub const RESUME_SCOPE: &str = "instance:state";

pub const MAX_QUIESCE_KEY_BYTES: usize = 200;
pub const MAX_PROJECT_ID_BYTES: usize = 128;

/// `POST /v2/projects/{id}/quiesce`. `idempotency_key` is the mover's stable
/// operation identity: a retry with the same key reconciles one fence, a
/// different key while a fence is live is refused by Noite.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct QuiesceRequest {
    pub idempotency_key: String,
}

/// One project's durable fence, as `/v2/projects/{id}/quiesce` and `/resume`
/// serve it. Mirrors Noite's `FenceReceipt`; unknown fields are tolerated so a
/// newer Noite can add detail without breaking the mover.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FenceReceipt {
    pub project_id: String,
    pub fence_id: String,
    /// `quiescing | quiesced | resuming | resumed`.
    pub state: String,
    pub prior_state: String,
    pub prior_desired: String,
    /// The edge state the fence holds (`held`).
    pub hold_state: String,
    pub started_at: String,
    pub updated_at: String,
    pub quiesced_at: Option<String>,
    pub resumed_at: Option<String>,
    /// `running | exited | killed | absent | blocked`.
    pub process: String,
    /// `certified | unverified`.
    pub durability: String,
    /// A machine code for a non-200 answer (`fence_incomplete`,
    /// `fence_pending`); absent on a certified receipt.
    pub code: Option<String>,
    /// Whether a retry with the same idempotency key can change the answer.
    pub retryable: bool,
    pub detail: String,
    pub principal_id: String,
}

/// What a quiesce receipt proves. Only [`FenceVerdict::Quiesced`] permits an
/// export; everything else is a refusal, never a "wait and guess".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FenceVerdict {
    /// `quiesced` with `certified` durability and no pending code.
    Quiesced,
    /// `quiescing`: the stop has not completed. A retry with the *same* key
    /// may observe it complete.
    Pending,
    /// The fence is live but the stop/durability evidence is not certified.
    Incomplete,
    /// The fence is `resuming`/`resumed`; the source is not held.
    Released,
    /// Any other state: fail closed.
    Unknown,
}

/// Judge a quiesce receipt without contacting Noite. A `held` page alone is
/// not a fence, and a `quiesced` string alone is not a certified stop.
pub fn fence_verdict(receipt: &FenceReceipt) -> FenceVerdict {
    match receipt.state.as_str() {
        "quiesced" => {
            if receipt.durability == "certified"
                && receipt.code.is_none()
                && !receipt.retryable
                && receipt.hold_state == "held"
            {
                FenceVerdict::Quiesced
            } else {
                FenceVerdict::Incomplete
            }
        }
        "quiescing" => FenceVerdict::Pending,
        "resuming" | "resumed" => FenceVerdict::Released,
        _ => FenceVerdict::Unknown,
    }
}

/// `POST /v2/projects/{id}/resume` body. Only the exact live fence id releases
/// the hold; resume is the rollback path, never part of a forward move.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ResumeRequest {
    pub fence_id: String,
}

/// The release as the API serves it. A replay (row already resumed) is
/// `replay: true` and restores nothing twice.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ResumeReceipt {
    pub project_id: String,
    pub fence_id: String,
    pub state: String,
    pub restored_state: String,
    pub restored_desired: String,
    pub resumed_at: String,
    pub replay: bool,
}

/// The destination a reverse export writes to. Copied from
/// [`DestinationView`] so the request can never name a store that is not the
/// authority the intake verifies later.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ExportDestination {
    pub endpoint: String,
    pub bucket: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub prefix: String,
}

/// `POST /v2/projects/{id}/transfer/export` body. Noite binds
/// `destination`+`fence_id` into its idempotency hash, so the same
/// `operation_key` with a different body is refused.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ExportRequest {
    pub operation_key: String,
    pub fence_id: String,
    pub destination: ExportDestination,
}

impl ExportRequest {
    /// Same bounds the intake and Noite enforce, checked before a request.
    pub fn new(
        operation_key: &str,
        fence_id: &str,
        destination: DestinationView,
    ) -> Result<Self, String> {
        let operation_key = operation_key.trim();
        if operation_key.is_empty()
            || operation_key.len() > crate::apps::export::artifact::MAX_OPERATION_KEY_BYTES
        {
            return Err("operationKey must be 1..=128 bytes".into());
        }
        if operation_key.chars().any(char::is_control) {
            return Err("operationKey must not contain control characters".into());
        }
        let fence_id = fence_id.trim();
        if fence_id.is_empty() || fence_id.len() > crate::apps::export::artifact::MAX_FENCE_ID_BYTES
        {
            return Err("fenceId must be 1..=64 chars".into());
        }
        if fence_id.chars().any(char::is_control) {
            return Err("fenceId must not contain control characters".into());
        }
        if destination.prefix.is_empty() {
            return Err(
                "the intake authority requires a dedicated non-empty artifact prefix".into(),
            );
        }
        Ok(Self {
            operation_key: operation_key.to_string(),
            fence_id: fence_id.to_string(),
            destination: ExportDestination {
                endpoint: destination.endpoint,
                bucket: destination.bucket,
                prefix: destination.prefix,
            },
        })
    }
}

/// What a refused export means for the mover. Only `InProgress` may be
/// replayed, and only with the identical key/fence/destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportReplay {
    /// A receipt was returned. It is authoritative only after the reverse
    /// intake verifies it; a receipt is never a success claim by itself.
    Receipt,
    /// The first export for this key is still running: replay the identical
    /// request (same key, fence and destination).
    InProgress,
    /// The key was used with a different body. Refuse; never re-key or
    /// re-fence to get past it.
    IdempotencyMismatch,
    /// A previous export for this key failed. A new key is required, and the
    /// fence must be re-certified first.
    Failed,
    /// The fence is missing, foreign, or not `quiesced`. Re-quiesce; never
    /// export a stale fence.
    FenceNotCertified,
    /// The destination already holds objects. A fresh prefix is required.
    DestinationNotEmpty,
    /// A receipt exists but is not bound to this project/key/fence.
    ReceiptUnbound,
    /// Anything else: a hard refusal, no retry policy is guessed.
    Refused,
}

/// Map an export refusal code onto the only safe retry policy. Noite's codes
/// are stable API surface (`transfer_*`, `idempotency_key_mismatch`).
pub fn classify_export_refusal(code: &str) -> ExportReplay {
    match code {
        "transfer_in_progress" => ExportReplay::InProgress,
        "idempotency_key_mismatch" => ExportReplay::IdempotencyMismatch,
        "transfer_failed" => ExportReplay::Failed,
        "transfer_fence_missing" | "transfer_fence_mismatch" | "transfer_fence_not_quiesced" => {
            ExportReplay::FenceNotCertified
        }
        "transfer_destination_not_empty" => ExportReplay::DestinationNotEmpty,
        "transfer_receipt_unbound" => ExportReplay::ReceiptUnbound,
        _ => ExportReplay::Refused,
    }
}

/// Whether a status+code pair can only be answered by replaying the identical
/// body. A transport failure has no code and is *not* mapped here: the caller
/// must replay the same request, not assume an outcome.
pub fn is_replayable_export_refusal(outcome: ExportReplay) -> bool {
    matches!(outcome, ExportReplay::InProgress)
}

fn project_path(project_id: &str, suffix: &str) -> Result<String, String> {
    if project_id.is_empty()
        || project_id.len() > MAX_PROJECT_ID_BYTES
        || project_id.contains('/')
        || project_id.contains(char::is_control)
    {
        return Err("project id is not a bounded identifier".into());
    }
    Ok(format!("/v2/projects/{project_id}/{suffix}"))
}

/// The exact route the quiesce call uses.
pub fn quiesce_path(project_id: &str) -> Result<String, String> {
    project_path(project_id, "quiesce")
}

/// The exact route the export call uses.
pub fn export_path(project_id: &str) -> Result<String, String> {
    project_path(project_id, "transfer/export")
}

/// The exact route the rollback resume uses.
pub fn resume_path(project_id: &str) -> Result<String, String> {
    project_path(project_id, "resume")
}

/// The client seam the reverse mover will implement against `NoitePlatform`.
/// Futures are spelled out (not `async fn`) to keep the explicit `Send` bound
/// the repo's trait style requires. No implementation lives here yet.
pub trait NoiteTransferClient: Send + Sync {
    fn quiesce(
        &self,
        project_id: &str,
        body: &QuiesceRequest,
    ) -> impl Future<Output = Result<FenceReceipt, PlatformError>> + Send;

    fn export(
        &self,
        project_id: &str,
        body: &ExportRequest,
    ) -> impl Future<Output = Result<ExportReceipt, PlatformError>> + Send;

    /// Rollback only. Never call it on the forward path.
    fn resume(
        &self,
        project_id: &str,
        body: &ResumeRequest,
    ) -> impl Future<Output = Result<ResumeReceipt, PlatformError>> + Send;
}

/// The scope a quiesce/export/resume needs, named for the grant request.
pub fn transfer_scopes() -> [&'static str; 3] {
    [QUIESCE_SCOPE, EXPORT_SCOPE, RESUME_SCOPE]
}
