//! The native export: certify one app's source, copy its portable state into
//! a `noite-transfer-manifest-v1` artifact, and record the receipt in the
//! durable journal (stack spec §7 phase 4, native source).
//!
//! This module never imports into a destination, never activates anything and
//! never deletes the source. It is driven only by the operator command
//! `outer admin app export`; no request path, MCP tool or console route calls
//! it, and an app with no journal row is untouched.
//!
//! Invariants:
//!
//! - The operation journal is the only state machine. Every step is entered
//!   from the recorded phase, and a resumed run continues from that phase.
//! - Before the first destination PUT the source is fenced, its fleet has
//!   exited 0 from Cello's Preserve stop (`--require-drain-proof`), every
//!   admitted write lease has drained, every source data/Git intent has a
//!   definitive outcome (a `cello r2 put|delete` whose result was uncertain
//!   stays armed and blocks certification), and no deploy or prefix cleanup is
//!   in flight. Any failed gate fails the journal; the fence stays until an
//!   operator clears it (the runbook's decision, not this command's).
//! - The destination prefix must be empty for a fresh operation. A resumed
//!   operation may find only objects this operation planned, verifies each
//!   before reusing it, and never re-uploads an object that still matches.
//! - Secret values are never read, copied or logged. Only names travel.
//! - The source stays fenced after a successful export: every request answers
//!   503 until an importer activates it or an operator aborts the operation
//!   (`outer admin app rollback`). The export releases its journal claim on
//!   exit so that abort does not wait out the claim TTL.
//! - A terminal receipt is returned verbatim on replay after the destination
//!   manifest is fetched and verified against it; a replay reads no source
//!   object and uploads nothing.

pub mod agent;
pub mod artifact;
pub mod source;
pub mod store;

use std::path::{Path, PathBuf};
use std::time::Duration;

use artifact::{ArtifactError, ExportReceipt, GitView, Manifest, ObjectEntry, WakeView};
use store::{Fetched, Keys, StoreLocator, TransferError, TransferStore};

/// How long one export operation's owner lease stays live between heartbeats.
const CLAIM_TTL: Duration = Duration::from_secs(30 * 60);
/// The serving process polls pending stop requests every second; give it a
/// full stop budget plus slack before failing the export.
const STOP_WAIT: Duration = Duration::from_secs(180);
/// Every admitted writer must be done before the copy.
const DRAIN_WAIT: Duration = Duration::from_secs(120);
const STOP_POLL: Duration = Duration::from_millis(500);
const MAX_OBJECTS: u64 = 1_000_000;

/// Where the artifact goes and the credentials to write it. Read from the
/// operator environment only; never stored in the journal, a receipt or a log.
#[derive(Clone)]
pub struct DestinationConfig {
    pub endpoint: String,
    pub bucket: String,
    pub prefix: String,
    pub region: String,
    pub keys: Keys,
}

impl std::fmt::Debug for DestinationConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DestinationConfig")
            .field("endpoint", &self.endpoint)
            .field("bucket", &self.bucket)
            .field("prefix", &self.prefix)
            .field("region", &self.region)
            .field("keys", &"[redacted]")
            .finish()
    }
}

impl DestinationConfig {
    /// Build from `OUTER_EXPORT_*`. Missing variables are a typed refusal; a
    /// half-configured destination never silently writes to another store.
    pub fn from_env() -> anyhow::Result<Self> {
        fn get(name: &str) -> Option<String> {
            std::env::var(name)
                .ok()
                .filter(|value| !value.trim().is_empty())
        }
        let first = [
            "OUTER_EXPORT_ENDPOINT",
            "OUTER_EXPORT_BUCKET",
            "OUTER_EXPORT_ACCESS_KEY_ID",
            "OUTER_EXPORT_SECRET_ACCESS_KEY",
        ]
        .iter()
        .any(|name| get(name).is_some());
        if !first {
            anyhow::bail!(
                "set OUTER_EXPORT_ENDPOINT, OUTER_EXPORT_BUCKET, \
                 OUTER_EXPORT_ACCESS_KEY_ID and OUTER_EXPORT_SECRET_ACCESS_KEY \
                 (optional: OUTER_EXPORT_PREFIX, OUTER_EXPORT_REGION, \
                 OUTER_EXPORT_SESSION_TOKEN)"
            );
        }
        let endpoint = get("OUTER_EXPORT_ENDPOINT")
            .ok_or_else(|| anyhow::anyhow!("OUTER_EXPORT_ENDPOINT is not set"))?;
        let endpoint = artifact::canonical_endpoint(&endpoint)
            .map_err(|detail| anyhow::anyhow!("OUTER_EXPORT_ENDPOINT {detail}"))?;
        let bucket = get("OUTER_EXPORT_BUCKET")
            .ok_or_else(|| anyhow::anyhow!("OUTER_EXPORT_BUCKET is not set"))?;
        if bucket.contains('/') || bucket.chars().any(char::is_control) {
            anyhow::bail!("OUTER_EXPORT_BUCKET is not a bucket name");
        }
        let prefix = artifact::normalize_prefix(get("OUTER_EXPORT_PREFIX").as_deref())
            .map_err(|detail| anyhow::anyhow!("OUTER_EXPORT_PREFIX {detail}"))?;
        let access_key_id = get("OUTER_EXPORT_ACCESS_KEY_ID")
            .ok_or_else(|| anyhow::anyhow!("OUTER_EXPORT_ACCESS_KEY_ID is not set"))?;
        let secret_access_key = get("OUTER_EXPORT_SECRET_ACCESS_KEY")
            .ok_or_else(|| anyhow::anyhow!("OUTER_EXPORT_SECRET_ACCESS_KEY is not set"))?;
        Ok(Self {
            endpoint,
            bucket,
            region: get("OUTER_EXPORT_REGION").unwrap_or_else(|| "auto".to_string()),
            prefix,
            keys: Keys::new(
                access_key_id,
                secret_access_key,
                get("OUTER_EXPORT_SESSION_TOKEN"),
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

    /// The destination identity recorded in the journal and the artifact.
    pub fn view(&self) -> artifact::DestinationView {
        artifact::DestinationView {
            endpoint: self.endpoint.clone(),
            bucket: self.bucket.clone(),
            prefix: self.prefix.clone(),
        }
    }
}

/// What one export produced.
#[derive(Debug, Clone)]
pub struct Exported {
    pub operation_id: String,
    pub receipt: ExportReceipt,
    /// True when the journal already held this receipt and nothing was copied.
    pub replay: bool,
}

/// The source and deployment stores plus the git/runtime config a plan needs.
pub struct ExportContext<'a> {
    pub pool: &'a sqlx::SqlitePool,
    /// Outer's ordinary store: deploy pointer and manifest JSON only.
    pub deploy_store: &'a crate::store::Store,
    /// The metadata-capable source plane over Outer's own bucket.
    pub source_store: &'a TransferStore,
    /// The artifact destination plane.
    pub dest_store: &'a TransferStore,
    pub git: &'a crate::platform::git::GitConfig,
    pub limits: source::RuntimeLimits<'a>,
    /// Large-object spool on the data volume, never the OS tmpfs.
    pub spool_dir: &'a Path,
}

/// Export one native app's certified source artifact.
///
/// `app` is the loaded row (the caller resolved the slug). The command is
/// idempotent: the same journal operation returns its stored receipt; a
/// crashed run resumes from its recorded phase; a fresh run refuses a dirty
/// destination prefix before the source is fenced.
pub async fn export_native_app(
    ctx: ExportContext<'_>,
    app: &crate::apps::App,
    destination: &DestinationConfig,
    operation_id: Option<&str>,
) -> Result<Exported, ArtifactError> {
    if app.platform != crate::platform::PlatformKind::Native {
        return Err(ArtifactError::NotNative {
            slug: app.slug.clone(),
        });
    }
    let dest_store = ctx.dest_store;
    let source_store = ctx.source_store;

    let view = destination.view();
    let labels = serde_json::json!({
        "endpoint": view.endpoint,
        "bucket": view.bucket,
        "prefix": view.prefix,
    });
    let operation = open_operation(ctx.pool, app, &labels, operation_id).await?;
    let op_id = operation.operation_id.clone();

    // A replay is answered from the journal, with one destination GET to
    // verify the recorded manifest still matches its receipt.
    if operation.phase == crate::apps::migration::Phase::Completed
        || operation.phase == crate::apps::migration::Phase::Exported
    {
        let receipt = stored_receipt(&operation)?;
        verify_receipt_binding(&receipt, &view, app)?;
        verify_manifest_at_destination(dest_store, &receipt).await?;
        return Ok(Exported {
            operation_id: op_id,
            receipt,
            replay: true,
        });
    }
    if operation.is_terminal() {
        return Err(ArtifactError::Journal {
            detail: format!(
                "operation {op_id} is {}: {}",
                operation.phase,
                operation.last_error.as_deref().unwrap_or("no detail")
            ),
        });
    }
    verify_destination_binding(&operation, &labels)?;

    let instance = instance_id();
    let claim = claim_operation(ctx.pool, &op_id, &instance).await?;

    match run(
        &ctx,
        app,
        destination,
        dest_store,
        source_store,
        &op_id,
        &claim,
    )
    .await
    {
        Ok(receipt) => {
            // Stop owning the operation: the CLI exits after this call, and
            // an operator must not have to wait out the claim TTL before
            // `admin app rollback` (or a resume) can take it over.
            let _ = crate::apps::migration::release_claim(ctx.pool, &op_id, &claim).await;
            Ok(Exported {
                operation_id: op_id,
                receipt,
                replay: false,
            })
        }
        Err(error) => {
            // A failed phase must be recorded while the claim is live. The
            // fence is deliberately not cleared here: the runbook owns that.
            let reason = error.to_string();
            if let Err(fail_error) =
                crate::apps::migration::fail(ctx.pool, &op_id, &claim, &reason).await
            {
                tracing::warn!(
                    operation = %op_id,
                    error = %fail_error,
                    "could not record the failed export phase"
                );
            }
            let _ = crate::apps::migration::release_claim(ctx.pool, &op_id, &claim).await;
            Err(error)
        }
    }
}

async fn run(
    ctx: &ExportContext<'_>,
    app: &crate::apps::App,
    destination: &DestinationConfig,
    dest_store: &TransferStore,
    source_store: &TransferStore,
    op_id: &str,
    claim: &crate::apps::migration::Claim,
) -> Result<ExportReceipt, ArtifactError> {
    let mut op = crate::apps::migration::get(ctx.pool, op_id)
        .await
        .map_err(ArtifactError::Internal)?
        .ok_or_else(|| ArtifactError::Journal {
            detail: format!("operation {op_id} vanished"),
        })?;

    // 1. Started -> Fenced: the durable admission fence, before any source
    //    read that could race a writer.
    if op.phase == crate::apps::migration::Phase::Started {
        refuse_in_flight_deploy(ctx.pool, app).await?;
        refuse_pending_cleanup(ctx.pool, app).await?;
        // A fresh operation must target an empty prefix. Checking it here,
        // before the fence, means a mistyped destination never stops a
        // serving app; copy_artifact re-checks after the stop.
        refuse_dirty_destination(ctx.pool, op_id, claim, dest_store, destination).await?;
        op = crate::apps::migration::set_fence(ctx.pool, op_id, claim)
            .await
            .map_err(journal)?;
    }

    // 2. Fenced -> Stopped: ask the serving process for the Preserve stop.
    if op.phase == crate::apps::migration::Phase::Fenced {
        op = wait_for_preserve_stop(ctx.pool, app, op, claim).await?;
    }

    // 3. Stopped: certify the drain and gates, then copy.
    if op.phase == crate::apps::migration::Phase::Stopped {
        // The fence is durable before this read, and `data_intent::arm` admits
        // only a `none` marker, so no new source data/Git intent can appear after
        // this zero. An armed row means an admitted `cello r2 put|delete` may
        // still settle remotely; refuse before the receipt path and before
        // the first destination PUT.
        certify_data_intents(ctx.pool, app).await?;
        if let Some(receipt) =
            maybe_finish_from_receipt(ctx.pool, op_id, claim, &op, dest_store).await?
        {
            return Ok(receipt);
        }
        certify_drain(ctx.pool, app, op_id).await?;
        let receipt = copy_artifact(
            ctx,
            app,
            destination,
            dest_store,
            source_store,
            op_id,
            claim,
        )
        .await?;
        return Ok(receipt);
    }

    // Exported/Completed were handled before the claim; anything else is an
    // impossible state for this slice.
    Err(ArtifactError::Journal {
        detail: format!("operation {op_id} is in phase {}", op.phase),
    })
}

async fn open_operation(
    pool: &sqlx::SqlitePool,
    app: &crate::apps::App,
    labels: &serde_json::Value,
    operation_id: Option<&str>,
) -> Result<crate::apps::migration::Operation, ArtifactError> {
    let existing = match operation_id {
        Some(id) => crate::apps::migration::get(pool, id).await?,
        None => crate::apps::migration::resume_by_app(pool, &app.id).await?,
    };
    if let Some(op) = existing {
        if op.app_id != app.id {
            return Err(ArtifactError::Journal {
                detail: format!(
                    "operation {} belongs to app {}, not {}",
                    op.operation_id, op.app_id, app.id
                ),
            });
        }
        return Ok(op);
    }
    let spec = crate::apps::migration::NewOperation {
        app_id: &app.id,
        destination: "artifact",
        dest_project_id: None,
        dest_labels: labels,
        actor_uid: actor_uid(),
        actor_host: &actor_host(),
    };
    crate::apps::migration::create(pool, &spec, operation_id)
        .await
        .map_err(|error| ArtifactError::Journal {
            detail: format!("{error}"),
        })
}

fn verify_destination_binding(
    op: &crate::apps::migration::Operation,
    labels: &serde_json::Value,
) -> Result<(), ArtifactError> {
    if op.dest_labels != *labels {
        return Err(ArtifactError::Journal {
            detail: format!(
                "operation {} is bound to a different artifact destination; \
                 resume with that endpoint/bucket/prefix",
                op.operation_id
            ),
        });
    }
    Ok(())
}

fn verify_receipt_binding(
    receipt: &ExportReceipt,
    view: &artifact::DestinationView,
    app: &crate::apps::App,
) -> Result<(), ArtifactError> {
    if &receipt.destination != view {
        return Err(ArtifactError::Journal {
            detail: "the stored receipt names a different artifact destination".into(),
        });
    }
    if receipt.project_id != app.id {
        return Err(ArtifactError::Journal {
            detail: "the stored receipt names a different app".into(),
        });
    }
    Ok(())
}

async fn verify_manifest_at_destination(
    dest_store: &TransferStore,
    receipt: &ExportReceipt,
) -> Result<(), ArtifactError> {
    let (_, fetched) = dest_store
        .fetch_bounded(&receipt.manifest_key, artifact::MAX_MANIFEST_BYTES)
        .await
        .map_err(|error| ArtifactError::Journal {
            detail: format!(
                "the recorded artifact manifest is not readable at {}: {error}",
                receipt.manifest_key
            ),
        })?;
    if fetched.size != receipt.manifest_size || fetched.sha256 != receipt.manifest_sha256 {
        return Err(ArtifactError::Journal {
            detail: "the recorded artifact manifest no longer matches its receipt".into(),
        });
    }
    Ok(())
}

fn stored_receipt(op: &crate::apps::migration::Operation) -> Result<ExportReceipt, ArtifactError> {
    let json = op
        .receipt_json
        .as_deref()
        .ok_or_else(|| ArtifactError::Journal {
            detail: format!(
                "operation {} is {} without a stored receipt",
                op.operation_id, op.phase
            ),
        })?;
    serde_json::from_str(json).map_err(|error| ArtifactError::Journal {
        detail: format!("stored receipt is unreadable: {error}"),
    })
}

async fn claim_operation(
    pool: &sqlx::SqlitePool,
    op_id: &str,
    instance: &str,
) -> Result<crate::apps::migration::Claim, ArtifactError> {
    match crate::apps::migration::claim(pool, op_id, instance, CLAIM_TTL).await {
        Ok(claim) => Ok(claim),
        Err(crate::apps::migration::ClaimError::StaleOwner { generation }) => {
            // A crashed exporter left an expired lease. The operator command
            // is the explicit takeover; it never advances a phase by itself.
            crate::apps::migration::takeover(pool, op_id, instance, generation, CLAIM_TTL)
                .await
                .map_err(|error| ArtifactError::Journal {
                    detail: format!("{error}"),
                })
        }
        Err(error) => Err(ArtifactError::Journal {
            detail: format!("{error}"),
        }),
    }
}

async fn refuse_dirty_destination(
    pool: &sqlx::SqlitePool,
    op_id: &str,
    claim: &crate::apps::migration::Claim,
    dest_store: &TransferStore,
    destination: &DestinationConfig,
) -> Result<(), ArtifactError> {
    let resumed = crate::apps::migration::has_effect(pool, op_id, claim, "preflight")
        .await
        .map_err(journal)?;
    if resumed {
        return Ok(());
    }
    let list_prefix = if destination.prefix.is_empty() {
        String::new()
    } else {
        format!("{}/", destination.prefix)
    };
    let listed = dest_store.list(&list_prefix).await?;
    if !listed.is_empty() {
        return Err(ArtifactError::DestinationNotEmpty);
    }
    Ok(())
}

async fn refuse_in_flight_deploy(
    pool: &sqlx::SqlitePool,
    app: &crate::apps::App,
) -> Result<(), ArtifactError> {
    let inflight: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM deploy WHERE app_id = ?1 \
         AND status NOT IN ('success', 'failed', 'blocked')",
    )
    .bind(&app.id)
    .fetch_one(pool)
    .await
    .map_err(|error| ArtifactError::Internal(error.into()))?;
    if inflight > 0 {
        return Err(ArtifactError::DeployInFlight {
            slug: app.slug.clone(),
        });
    }
    Ok(())
}

async fn refuse_pending_cleanup(
    pool: &sqlx::SqlitePool,
    app: &crate::apps::App,
) -> Result<(), ArtifactError> {
    let prefixes = crate::apps::cleanup_prefixes(&app.slug);
    for prefix in prefixes {
        let found: Option<String> =
            sqlx::query_scalar("SELECT prefix FROM prefix_cleanup WHERE prefix = ?1")
                .bind(&prefix)
                .fetch_optional(pool)
                .await
                .map_err(|error| ArtifactError::Internal(error.into()))?;
        if found.is_some() {
            return Err(ArtifactError::CleanupInFlight {
                slug: app.slug.clone(),
            });
        }
    }
    Ok(())
}

async fn wait_for_preserve_stop(
    pool: &sqlx::SqlitePool,
    app: &crate::apps::App,
    mut op: crate::apps::migration::Operation,
    claim: &crate::apps::migration::Claim,
) -> Result<crate::apps::migration::Operation, ArtifactError> {
    if op.stop_completed_at.is_none() {
        op = crate::apps::migration::request_stop(pool, &op.operation_id, claim)
            .await
            .map_err(journal)?;
    }
    let deadline = std::time::Instant::now() + STOP_WAIT;
    let mut last_beat = std::time::Instant::now();
    while op.stop_completed_at.is_none() {
        if std::time::Instant::now() >= deadline {
            return Err(ArtifactError::StopNotCertified {
                detail:
                    "the serving process did not complete the Preserve stop before the deadline"
                        .into(),
            });
        }
        tokio::time::sleep(STOP_POLL).await;
        if last_beat.elapsed() >= Duration::from_secs(10) {
            let claim = crate::apps::migration::heartbeat(pool, &op.operation_id, claim, CLAIM_TTL)
                .await
                .map_err(journal)?;
            let _ = claim;
            last_beat = std::time::Instant::now();
        }
        op = crate::apps::migration::get(pool, &op.operation_id)
            .await
            .map_err(ArtifactError::Internal)?
            .ok_or_else(|| ArtifactError::Journal {
                detail: "the operation vanished while waiting for the stop".into(),
            })?;
        if op.phase != crate::apps::migration::Phase::Fenced {
            return Err(ArtifactError::Journal {
                detail: format!("the operation left fenced ({}) during the stop", op.phase),
            });
        }
    }
    let detail = op.stop_detail.clone().unwrap_or_default();
    if op.stop_exit_code != Some(0) {
        return Err(ArtifactError::StopNotCertified { detail });
    }
    tracing::info!(operation = %op.operation_id, slug = %app.slug, "source Preserve stop certified");
    let _ = crate::apps::migration::record_effect(
        pool,
        &op.operation_id,
        claim,
        "stop:preserve",
        Some(&detail),
    )
    .await;
    crate::apps::migration::transition(
        pool,
        &op.operation_id,
        claim,
        crate::apps::migration::Phase::Stopped,
        Some("source Preserve stop certified"),
    )
    .await
    .map_err(journal)
}

/// Refuse certification while any source mutation (console R2/D1 or native
/// Git publication) still has an unsettled remote outcome.
///
/// The durable fence (`app.migration_state` != `none`) was committed before
/// this phase, and the intent arm functions (`data_intent::arm` /
/// `data_intent::arm_git`) re-read that marker in the same immediate
/// transaction as their insert. A zero read here is therefore stable through
/// the first destination PUT: no new intent can be armed, and a concurrent
/// clear only means that an already-admitted write got its definitive
/// acknowledgement. An armed row is a hard block: the slice has no TTL,
/// retry or force-forget that could guess what the store did.
async fn certify_data_intents(
    pool: &sqlx::SqlitePool,
    app: &crate::apps::App,
) -> Result<(), ArtifactError> {
    let count = crate::apps::data_intent::unsettled(pool, &app.id)
        .await
        .map_err(ArtifactError::Internal)?;
    if count > 0 {
        return Err(ArtifactError::DataIntentUnsettled {
            slug: app.slug.clone(),
            count,
        });
    }
    Ok(())
}

async fn certify_drain(
    pool: &sqlx::SqlitePool,
    app: &crate::apps::App,
    op_id: &str,
) -> Result<(), ArtifactError> {
    let drained = crate::apps::migration::wait_for_drain(pool, &app.id, DRAIN_WAIT)
        .await
        .map_err(ArtifactError::Internal)?;
    let count = crate::apps::migration::active_lease_count(pool, &app.id)
        .await
        .map_err(ArtifactError::Internal)?;
    if !drained || count > 0 {
        return Err(ArtifactError::LeaseNotDrained {
            slug: app.slug.clone(),
            count,
        });
    }
    // A deploy admitted just before the fence can still be running. The
    // journal's lease drain cannot see it (the deploy pipeline gates on the
    // fence now), so re-check after the drain too.
    refuse_in_flight_deploy(pool, app).await?;
    // Re-certify the stop on the far side of the drain: every wake path is
    // gated while the fence is set (proxy, cron, always-on warm, the deploy
    // migrate step; the stop permit is the only exception), so the certified
    // stop must still be the journal's last word. A raced rewrite or an
    // operator edit fails the export before the first PUT rather than
    // copying under a process the exporter believes is stopped.
    let current = crate::apps::migration::get(pool, op_id)
        .await
        .map_err(ArtifactError::Internal)?
        .ok_or_else(|| ArtifactError::Journal {
            detail: format!("operation {op_id} vanished during the drain"),
        })?;
    if current.phase != crate::apps::migration::Phase::Stopped
        || current.stop_exit_code != Some(0)
        || current.stop_completed_at.is_none()
    {
        return Err(ArtifactError::StopNotCertified {
            detail: format!(
                "the stopped source lost its certified stop during the drain \
                 (phase {}, exit {:?})",
                current.phase, current.stop_exit_code
            ),
        });
    }
    Ok(())
}

/// If the journal already holds a receipt for a `stopped` operation (a crash
/// after the manifest upload), verify the manifest object in the destination
/// and finish the phase instead of copying again.
async fn maybe_finish_from_receipt(
    pool: &sqlx::SqlitePool,
    op_id: &str,
    claim: &crate::apps::migration::Claim,
    op: &crate::apps::migration::Operation,
    dest_store: &TransferStore,
) -> Result<Option<ExportReceipt>, ArtifactError> {
    let Some(json) = op.receipt_json.as_deref() else {
        return Ok(None);
    };
    let receipt: ExportReceipt =
        serde_json::from_str(json).map_err(|error| ArtifactError::Journal {
            detail: format!("stored receipt is unreadable: {error}"),
        })?;
    let (bytes, fetched) = dest_store
        .fetch_bounded(&receipt.manifest_key, artifact::MAX_MANIFEST_BYTES)
        .await?;
    if fetched.size != receipt.manifest_size || fetched.sha256 != receipt.manifest_sha256 {
        // The manifest is missing or corrupt: re-run the copy, which repairs
        // it from the same fenced source snapshot.
        return Ok(None);
    }
    let _ = bytes;
    crate::apps::migration::transition(
        pool,
        op_id,
        claim,
        crate::apps::migration::Phase::Exported,
        Some("receipt verified at the destination"),
    )
    .await
    .map_err(journal)?;
    Ok(Some(receipt))
}

async fn copy_artifact(
    ctx: &ExportContext<'_>,
    app: &crate::apps::App,
    destination: &DestinationConfig,
    dest_store: &TransferStore,
    source_store: &TransferStore,
    op_id: &str,
    claim: &crate::apps::migration::Claim,
) -> Result<ExportReceipt, ArtifactError> {
    let plan = source::plan(
        ctx.pool,
        app,
        destination.view(),
        source_store,
        ctx.deploy_store,
        ctx.git,
        ctx.limits,
    )
    .await?;
    let planned = source::planned_keys(&plan);
    // Bound the inventory before the first PUT: the count is fixed by the
    // plan, so an oversized export is refused while the destination is still
    // untouched instead of after a partial copy.
    let planned_objects = plan.objects.len() as u64
        + plan.owner_objects.len() as u64
        + u64::from(plan.git.exported())
        + 1; // project.json
    if planned_objects > MAX_OBJECTS {
        return Err(ArtifactError::TooLarge {
            detail: format!("{planned_objects} objects exceeds the {MAX_OBJECTS} bound"),
        });
    }

    // A fresh operation writes into an empty prefix; a resumed one may only
    // find objects this operation planned. Both checks happen before a PUT.
    let list_prefix = if destination.prefix.is_empty() {
        String::new()
    } else {
        format!("{}/", destination.prefix)
    };
    let listed = dest_store.list(&list_prefix).await?;
    let resumed = crate::apps::migration::has_effect(ctx.pool, op_id, claim, "preflight")
        .await
        .map_err(|error| ArtifactError::Journal {
            detail: format!("{error}"),
        })?;
    if !listed.is_empty() {
        if !resumed {
            return Err(ArtifactError::DestinationNotEmpty);
        }
        for key in &listed {
            if !planned.contains(key) {
                return Err(ArtifactError::DestinationConflict { key: key.clone() });
            }
        }
    }
    if !resumed {
        let _ = crate::apps::migration::record_effect(
            ctx.pool,
            op_id,
            claim,
            "preflight",
            Some("destination prefix verified at the journal operation"),
        )
        .await
        .map_err(|error| ArtifactError::Journal {
            detail: format!("{error}"),
        })?;
    }

    let fence_id = fence_id(op_id);
    let operation_key = operation_key(op_id);
    let mut objects: Vec<ObjectEntry> = Vec::new();
    let mut bytes_total: u64 = 0;

    // Source data: read once, reuse a verified destination object on resume.
    for (index, object) in plan.objects.iter().enumerate() {
        let spool = spool_path(ctx.spool_dir, "object");
        let fetched = source::fetch(source_store, object, &spool).await?;
        let exists = if resumed {
            destination_object_ok(dest_store, &object.dest_key, &fetched).await?
        } else {
            false
        };
        if !exists {
            dest_store
                .put_file(&object.dest_key, &spool, fetched.size, &fetched.headers)
                .await?;
            dest_store.verify(&object.dest_key, &fetched).await?;
        }
        let _ = tokio::fs::remove_file(&spool).await;
        let entry = ObjectEntry {
            kind: object.kind.to_string(),
            source_key: Some(object.source_key.clone()),
            key: object.dest_key.clone(),
            size: fetched.size,
            sha256: fetched.sha256.clone(),
            headers: fetched.header_map(),
        };
        bytes_total = checked_bytes(bytes_total, entry.size)?;
        objects.push(entry);
        let _ = crate::apps::migration::record_effect(
            ctx.pool,
            op_id,
            claim,
            &format!("obj:{}", object.source_key),
            Some(&object.dest_key),
        )
        .await;
        if index % 50 == 49 {
            let _ = crate::apps::migration::heartbeat(ctx.pool, op_id, claim, CLAIM_TTL).await;
        }
    }

    // Blank owner records: the destination claims its own node at epoch + 1.
    for (cell, epoch) in &plan.owner_objects {
        let key = artifact::destination_key(
            &destination.prefix,
            &format!("{}cells/{cell}/own.json", plan.source.fleet_prefix),
        );
        let bytes = serde_json::to_vec(&serde_json::json!({"node": "", "epoch": epoch}))
            .map_err(|error| ArtifactError::Internal(error.into()))?;
        let headers = generated_headers("application/json", &[]);
        let fetched = dest_store.put_bytes(&key, &bytes, &headers).await?;
        let source_key = format!("{}cells/{cell}/own.json", plan.source.fleet_prefix);
        bytes_total = checked_bytes(bytes_total, fetched.size)?;
        objects.push(ObjectEntry {
            kind: "owner".to_string(),
            source_key: Some(source_key),
            key: key.clone(),
            size: fetched.size,
            sha256: fetched.sha256.clone(),
            headers: fetched.header_map(),
        });
        let _ = crate::apps::migration::record_effect(
            ctx.pool,
            op_id,
            claim,
            &format!("owner:{cell}"),
            Some(&key),
        )
        .await;
    }

    // Git bundle of every ref in the native mirror.
    let git = if plan.git.exported() {
        export_git(
            ctx.git,
            app,
            &plan.git,
            dest_store,
            destination,
            ctx.spool_dir,
        )
        .await?
    } else {
        GitView {
            state: "empty".into(),
            key: None,
            head: None,
            refs: plan.git.refs.clone(),
            size: None,
            sha256: None,
        }
    };
    if let (Some(key), Some(size), Some(sha256)) = (git.key.clone(), git.size, git.sha256.clone()) {
        let headers = git_headers(&plan.git, &sha256);
        bytes_total = checked_bytes(bytes_total, size)?;
        objects.push(ObjectEntry {
            kind: "git".to_string(),
            source_key: None,
            key,
            size,
            sha256,
            headers,
        });
    }

    // Project document (names and identities only).
    let project_key = artifact::destination_key(&destination.prefix, "project.json");
    let project_headers =
        generated_headers("application/json", &[("x-amz-meta-noite-kind", "project")]);
    let project = dest_store
        .put_bytes(&project_key, &plan.project_doc_bytes, &project_headers)
        .await?;
    bytes_total = checked_bytes(bytes_total, project.size)?;
    objects.push(ObjectEntry {
        kind: "project".to_string(),
        source_key: None,
        key: project_key,
        size: project.size,
        sha256: project.sha256.clone(),
        headers: project.header_map(),
    });

    objects.sort_by(|a, b| a.key.cmp(&b.key));
    let objects_count = objects.len() as u64;

    let manifest = Manifest {
        format: artifact::MANIFEST_FORMAT.to_string(),
        operation_key: operation_key.clone(),
        fence_id: fence_id.clone(),
        created_at: artifact::now_iso(),
        source: plan.source.clone(),
        destination: plan.destination.clone(),
        project: plan.project.clone(),
        objects,
        cells: plan.cells.clone(),
        d1: plan.d1.clone(),
        git: git.clone(),
        wake: WakeView { exported: false },
        snapshot: artifact::SnapshotView {
            atomic: false,
            detail: artifact::SNAPSHOT_DETAIL.to_string(),
        },
        secrets: artifact::SecretsView {
            exported: false,
            reset_required: true,
            names: project_secret_names(&plan),
        },
        counts: artifact::Counts {
            objects: objects_count,
            bytes: bytes_total,
        },
        excluded: artifact::EXCLUDED.iter().map(|c| c.to_string()).collect(),
    };
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)
        .map_err(|error| ArtifactError::Internal(error.into()))?;
    if manifest_bytes.len() > artifact::MAX_MANIFEST_BYTES {
        return Err(ArtifactError::TooLarge {
            detail: "manifest exceeds its 16 MiB read limit".into(),
        });
    }
    let manifest_key = artifact::destination_key(&destination.prefix, "manifest.json");
    let manifest_headers =
        generated_headers("application/json", &[("x-amz-meta-noite-kind", "manifest")]);
    let manifest_fetched = dest_store
        .put_bytes(&manifest_key, &manifest_bytes, &manifest_headers)
        .await?;

    let receipt = ExportReceipt {
        operation_key,
        project_id: app.id.clone(),
        fence_id,
        destination: plan.destination.clone(),
        manifest_key,
        manifest_sha256: manifest_fetched.sha256.clone(),
        manifest_size: manifest_fetched.size,
        objects: objects_count,
        bytes: bytes_total,
        cells: plan.cells,
        d1: plan.d1,
        git,
        secrets: manifest.secrets.clone(),
    };
    let receipt_json =
        serde_json::to_string(&receipt).map_err(|error| ArtifactError::Internal(error.into()))?;

    crate::apps::migration::set_manifest_digest(ctx.pool, op_id, claim, &manifest_fetched.sha256)
        .await
        .map_err(journal)?;
    crate::apps::migration::set_receipt(
        ctx.pool,
        op_id,
        claim,
        i64::try_from(manifest_fetched.size).unwrap_or(i64::MAX),
        &receipt_json,
    )
    .await
    .map_err(journal)?;
    crate::apps::migration::transition(
        ctx.pool,
        op_id,
        claim,
        crate::apps::migration::Phase::Exported,
        Some("artifact manifest written and verified"),
    )
    .await
    .map_err(journal)?;
    Ok(receipt)
}

fn project_secret_names(plan: &source::SourcePlan) -> Vec<String> {
    // The project document carries the same list; parse it back so the
    // manifest and project.json can never disagree.
    serde_json::from_slice::<artifact::ProjectDoc>(&plan.project_doc_bytes)
        .map(|doc| doc.secrets.names)
        .unwrap_or_default()
}

async fn destination_object_ok(
    dest_store: &TransferStore,
    key: &str,
    fetched: &Fetched,
) -> Result<bool, ArtifactError> {
    match dest_store.verify(key, fetched).await {
        Ok(()) => Ok(true),
        Err(TransferError::MissingSource { .. }) => Ok(false),
        Err(error) if error.is_store_failure() => {
            // A 404 from the memory backend is "missing", not an outage.
            if matches!(error, TransferError::Store { status: 404, .. }) {
                Ok(false)
            } else {
                Err(error.into())
            }
        }
        // A size/hash/metadata mismatch is a damaged prior copy: repair it.
        Err(_) => Ok(false),
    }
}

async fn export_git(
    git_cfg: &crate::platform::git::GitConfig,
    app: &crate::apps::App,
    plan: &source::GitPlan,
    dest_store: &TransferStore,
    destination: &DestinationConfig,
    spool_dir: &Path,
) -> Result<GitView, ArtifactError> {
    let bare = crate::platform::git::manifest::mirror_path(git_cfg, &app.slug);
    let bundle = spool_path(spool_dir, "project.bundle");
    let bundle_str = bundle.to_string_lossy().into_owned();
    let bare_str = bare.to_string_lossy().into_owned();
    let mut args: Vec<&str> = vec!["-C", &bare_str, "bundle", "create", &bundle_str];
    if plan.head.is_some() {
        args.push("HEAD");
    }
    args.push("--all");
    if let Err(error) =
        crate::platform::git::manifest::run_git(&args, &[], std::time::Duration::from_secs(300))
            .await
    {
        let _ = tokio::fs::remove_file(&bundle).await;
        return Err(ArtifactError::Git {
            detail: format!("{error:#}"),
        });
    }
    let size = tokio::fs::metadata(&bundle)
        .await
        .map_err(|error| ArtifactError::Internal(error.into()))?
        .len();
    let sha256 = file_sha256(&bundle).await?;
    let key = artifact::destination_key(&destination.prefix, &format!("git/{}.bundle", app.slug));
    let extra = git_meta(&plan.head, &sha256);
    let headers = generated_headers_owned("application/x-git-bundle", &extra);
    dest_store.put_file(&key, &bundle, size, &headers).await?;
    let expected = Fetched {
        size,
        sha256: sha256.clone(),
        headers: headers.clone(),
    };
    dest_store.verify(&key, &expected).await?;
    let _ = tokio::fs::remove_file(&bundle).await;
    Ok(GitView {
        state: "exported".into(),
        key: Some(key),
        head: plan.head.clone(),
        refs: plan.refs.clone(),
        size: Some(size),
        sha256: Some(sha256),
    })
}

/// Add one object's size to the artifact total, refusing an overflow instead
/// of wrapping (the manifest `counts.bytes` and the receipt must agree
/// exactly).
fn checked_bytes(total: u64, size: u64) -> Result<u64, ArtifactError> {
    total
        .checked_add(size)
        .ok_or_else(|| ArtifactError::TooLarge {
            detail: "the artifact byte total overflows u64".into(),
        })
}

fn git_meta(head: &Option<String>, sha256: &str) -> Vec<(String, String)> {
    let mut extra = vec![
        (
            "x-amz-meta-noite-kind".to_string(),
            "git-bundle".to_string(),
        ),
        ("x-amz-meta-noite-sha256".to_string(), sha256.to_string()),
    ];
    if let Some(head) = head.as_deref().filter(|head| {
        !head.is_empty() && head.len() <= 1024 && head.bytes().all(|b| (0x20..=0x7e).contains(&b))
    }) {
        extra.push(("x-amz-meta-noite-head".to_string(), head.to_string()));
    }
    extra
}

fn git_headers(plan: &source::GitPlan, sha256: &str) -> std::collections::BTreeMap<String, String> {
    let mut pairs = vec![(
        "content-type".to_string(),
        "application/x-git-bundle".to_string(),
    )];
    pairs.extend(git_meta(&plan.head, sha256));
    store::header_map(&pairs)
}

fn generated_headers(content_type: &str, extra: &[(&str, &str)]) -> Vec<(String, String)> {
    let mut headers = vec![("content-type".to_string(), content_type.to_string())];
    for (name, value) in extra {
        headers.push((name.to_string(), value.to_string()));
    }
    headers
}

fn generated_headers_owned(
    content_type: &str,
    extra: &[(String, String)],
) -> Vec<(String, String)> {
    let mut headers = vec![("content-type".to_string(), content_type.to_string())];
    headers.extend(extra.iter().cloned());
    headers
}

async fn file_sha256(path: &Path) -> Result<String, ArtifactError> {
    use tokio::io::AsyncReadExt as _;
    let mut file = tokio::fs::File::open(path)
        .await
        .map_err(|error| ArtifactError::Internal(error.into()))?;
    let mut hasher = <sha2::Sha256 as sha2::Digest>::new();
    let mut buf = vec![0_u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buf)
            .await
            .map_err(|error| ArtifactError::Internal(error.into()))?;
        if read == 0 {
            break;
        }
        sha2::Digest::update(&mut hasher, &buf[..read]);
    }
    Ok(sha2::Digest::finalize(hasher)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

fn spool_path(dir: &Path, name: &str) -> PathBuf {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    dir.join(format!("{stamp}-{name}"))
}

fn fence_id(operation_id: &str) -> String {
    format!("outer:{operation_id}")
}

fn operation_key(operation_id: &str) -> String {
    format!("outer-export-{operation_id}")
}

fn instance_id() -> String {
    format!("export-{}-{}", actor_host(), std::process::id())
}

pub(crate) fn actor_host() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|host| host.trim().to_string())
        .ok()
        .filter(|host| !host.is_empty())
        .unwrap_or_else(|| "outer-operator".to_string())
}

pub(crate) fn actor_uid() -> i64 {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() as i64 }
}

fn journal<E: std::fmt::Display>(error: E) -> ArtifactError {
    ArtifactError::Journal {
        detail: format!("{error}"),
    }
}

/// Build the source plane from Outer's configured R2 bucket.
pub fn from_bucket(cfg: &crate::store::S3Config) -> anyhow::Result<TransferStore> {
    let endpoint = artifact::canonical_endpoint(&cfg.endpoint)
        .map_err(|detail| anyhow::anyhow!("the R2 endpoint {detail}"))?;
    TransferStore::new(
        StoreLocator {
            endpoint,
            bucket: cfg.bucket.clone(),
            region: cfg.region.clone(),
        },
        Keys::new(
            cfg.access_key_id.clone(),
            cfg.secret_access_key.clone(),
            cfg.session_token.clone(),
        ),
    )
}

#[cfg(test)]
mod tests;
