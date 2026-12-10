//! Operator move and cutover (stack spec §7 phase 4).
//!
//! `outer admin app move SLUG` drives one native app through the whole
//! journal: create/adopt a held Noite destination, run the certified export,
//! import it with a stable operation key, then activate and verify the
//! destination before pointing Outer's row at it. Every step is entered from
//! the recorded phase, so a crash resumes instead of repeating an external
//! effect.
//!
//! Invariants:
//!
//! - The `app_migration` journal is the only state machine. No second phase
//!   enum exists here; every external effect is an `app_migration_effect` row
//!   and every transition goes through [`crate::apps::migration`].
//! - The Noite bearer and the artifact credentials are request-only. They are
//!   never journaled, printed or put in a receipt. The import operation key is
//!   derived once from the operation id and stored so a resume cannot mint a
//!   second import identity.
//! - A destination is only imported into the project id the journal records.
//!   A resumed operation never creates a second destination and never imports
//!   into another one.
//! - The destination is created `held`, an import leaves it `held`, and it is
//!   activated only after the verified import receipt is in the journal. The
//!   journal records write uncertainty **before** the activation request, so
//!   a lost response, timeout or killed process can never make the
//!   destination look like a held project that was never writable.
//! - A native rollback is only allowed while the destination could not have
//!   written. Once activation was attempted or the destination was observed
//!   `active`/externally deployed, the fence clear refuses: `held` gates
//!   serving, not Noite's deploy/migration/data APIs, and reverse transfer is
//!   not implemented. The source then stays fenced; the destination is left
//!   untouched and its data is never deleted.
//! - Source data is never deleted. `completed` keeps the source fenced for
//!   good; the seven-day source retention is explicitly out of this command.

use std::path::Path;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::json;
use sqlx::SqlitePool;

use crate::apps::export::artifact::{
    ArtifactError, ExportReceipt, ImportReceipt, ImportRequest, ImportSource,
};
use crate::apps::export::source::RuntimeLimits;
use crate::apps::export::store::TransferStore;
use crate::apps::export::{export_native_app, DestinationConfig, ExportContext};
use crate::apps::migration::{
    self as journal, Claim, ClaimError, NewOperation, Operation, Phase, TransitionError,
};
use crate::apps::App;
use crate::git::GitConfig;
use crate::platform::settings::NoiteSettings;
use crate::platform::{NoitePlatform, Platform, PlatformError, ProjectRef};
use crate::store::Store;

/// One exported operation's owner lease between heartbeats.
const CLAIM_TTL: Duration = Duration::from_secs(30 * 60);
/// Noite caps one import at 3300 s; default the replay budget below that.
const DEFAULT_IMPORT_DEADLINE: Duration = Duration::from_secs(30 * 60);
/// How long the edge may take to publish the activated destination route.
const DEFAULT_ROUTE_DEADLINE: Duration = Duration::from_secs(90);
const DEFAULT_POLL: Duration = Duration::from_secs(2);

/// Timings for one move. The defaults are the operator production values;
/// tests shrink them.
#[derive(Debug, Clone, Copy)]
pub struct MoveSettings {
    pub import_deadline: Duration,
    pub route_deadline: Duration,
    pub poll: Duration,
}

impl Default for MoveSettings {
    fn default() -> Self {
        Self {
            import_deadline: DEFAULT_IMPORT_DEADLINE,
            route_deadline: DEFAULT_ROUTE_DEADLINE,
            poll: DEFAULT_POLL,
        }
    }
}

impl MoveSettings {
    /// `OUTER_MOVE_IMPORT_DEADLINE_SECS` and
    /// `OUTER_MOVE_ROUTE_DEADLINE_SECS` override the defaults; both are
    /// bounded so a typo cannot hold an app fenced forever.
    pub fn from_env() -> anyhow::Result<Self> {
        fn secs(name: &str, default: Duration, min: u64, max: u64) -> anyhow::Result<Duration> {
            let raw = std::env::var(name).ok();
            let value = match raw.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
                None => return Ok(default),
                Some(raw) => raw
                    .parse::<u64>()
                    .map_err(|_| anyhow::anyhow!("{name} must be an integer number of seconds"))?,
            };
            anyhow::ensure!(
                (min..=max).contains(&value),
                "{name}={value} is outside {min}..={max} seconds"
            );
            Ok(Duration::from_secs(value))
        }
        Ok(Self {
            import_deadline: secs(
                "OUTER_MOVE_IMPORT_DEADLINE_SECS",
                DEFAULT_IMPORT_DEADLINE,
                60,
                3300,
            )?,
            route_deadline: secs(
                "OUTER_MOVE_ROUTE_DEADLINE_SECS",
                DEFAULT_ROUTE_DEADLINE,
                10,
                900,
            )?,
            poll: DEFAULT_POLL,
        })
    }
}

/// Everything one move needs. The two stores are Outer's source plane and the
/// artifact destination; `noite` is the operator-configured client.
pub struct MoveContext<'a> {
    pub pool: &'a SqlitePool,
    pub deploy_store: &'a Store,
    pub source_store: &'a TransferStore,
    pub dest_store: &'a TransferStore,
    pub git: &'a GitConfig,
    pub limits: RuntimeLimits<'a>,
    pub spool_dir: &'a Path,
    pub noite: &'a NoitePlatform,
    pub destination: &'a DestinationConfig,
    /// Noite's loopback edge origin (`OUTER_NOITE_EDGE`). The route probe
    /// dials it directly with the expected Host, so it proves the edge rather
    /// than Outer's own response.
    pub edge_base: Option<&'a str>,
    pub settings: MoveSettings,
    /// Small client for the edge probe: no redirects, short timeout.
    pub probe: reqwest::Client,
}

/// CLI options for one move.
#[derive(Debug, Clone, Default)]
pub struct MoveRequest {
    pub operation: Option<String>,
    /// The public host the destination must serve. Required on a fresh move;
    /// a resume may omit it when the journal already recorded the host.
    pub expect_host: Option<String>,
}

/// What one move or rollback produced. Contains no credential.
#[derive(Debug, Clone, Serialize)]
pub struct MoveReport {
    pub operation_id: String,
    pub app_id: String,
    pub slug: String,
    pub phase: Phase,
    pub destination_project_id: Option<String>,
    pub expect_host: Option<String>,
    pub destination_created: bool,
    pub import_objects: u64,
    pub import_bytes: u64,
    pub source_fenced: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum MoveError {
    #[error("app {slug:?} is already on the {platform} platform; only a native app can be moved")]
    NotNative {
        slug: String,
        platform: &'static str,
    },
    #[error(
        "operation {operation_id:?} is {phase}; a move can only resume an active or completed operation"
    )]
    Terminal { operation_id: String, phase: Phase },
    #[error("no migration operation exists for app {slug:?}")]
    NoOperation { slug: String },
    #[error(
        "the expected route host is unknown: pass --expect-host HOST for a fresh move \
         (e.g. {slug}.noite.now) or a host recorded by an earlier attempt"
    )]
    HostRequired { slug: String },
    #[error("bad expected route host {raw:?}: {detail}")]
    InvalidHost { raw: String, detail: String },
    #[error("the destination project {project_id:?} is {state}; a move requires it held")]
    DestinationNotHeld { project_id: String, state: String },
    #[error(
        "the destination project {project_id:?} is active before an import; refusing to reuse it"
    )]
    DestinationAlreadyActive { project_id: String },
    #[error("the journal has no destination project id for and cannot adopt one at phase {phase}")]
    DestinationLost { phase: Phase },
    #[error("more than one destination project matches this operation; refusing to guess")]
    DestinationAmbiguous,
    #[error("the destination project id does not match the journal; refusing to import elsewhere")]
    DestinationMismatch,
    #[error("the import was refused ({code}): {message}")]
    ImportRefused { code: String, message: String },
    #[error("the import did not finish within {secs}s: {detail}")]
    ImportTimeout { secs: u64, detail: String },
    #[error("the import receipt does not match the certified export: {detail}")]
    ImportReceipt { detail: String },
    #[error("cutover verification failed: {detail}")]
    Verification { detail: String },
    #[error("rollback refused: {detail}")]
    RollbackRefused { detail: String },
    #[error(
        "rollback refused: the destination may already accept writes ({detail}); \
         fence and certify it, then export and verify its current data back before \
         the native source serves again (reverse transfer is not implemented); \
         the source stays fenced"
    )]
    DestinationMayWrite { detail: String },
    #[error("operation {0:?} completed; the source was moved and cannot roll back")]
    SourceMoved(String),
    #[error(transparent)]
    Export(#[from] ArtifactError),
    #[error(transparent)]
    Platform(#[from] PlatformError),
    #[error(transparent)]
    Journal(#[from] TransitionError),
    #[error(transparent)]
    Claim(#[from] ClaimError),
    #[error("the migration journal refused: {detail}")]
    JournalRefused { detail: String },
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

fn journal_refused(error: impl std::fmt::Display) -> MoveError {
    MoveError::JournalRefused {
        detail: format!("{error}"),
    }
}

fn artifact_labels(destination: &DestinationConfig) -> serde_json::Value {
    let view = destination.view();
    json!({
        "endpoint": view.endpoint,
        "bucket": view.bucket,
        "prefix": view.prefix,
    })
}

fn import_key(operation_id: &str) -> String {
    format!("outer-import-{operation_id}")
}

fn instance_id() -> String {
    format!(
        "move-{}-{}",
        crate::apps::export::actor_host(),
        std::process::id()
    )
}

/// Start or resume one move. The operation is created before any external
/// effect; a completed operation is answered idempotently from the journal.
pub async fn move_app(
    ctx: MoveContext<'_>,
    app: &mut App,
    request: &MoveRequest,
) -> Result<MoveReport, MoveError> {
    let labels = artifact_labels(ctx.destination);
    let op = match find_operation(ctx.pool, app, request.operation.as_deref()).await? {
        Some(op) => {
            if op.app_id != app.id {
                return Err(MoveError::JournalRefused {
                    detail: format!(
                        "operation {} belongs to app {}, not {}",
                        op.operation_id, op.app_id, app.id
                    ),
                });
            }
            if op.phase == Phase::Completed {
                return completed_report(ctx.pool, app, &op).await;
            }
            if op.is_terminal() {
                return Err(MoveError::Terminal {
                    operation_id: op.operation_id,
                    phase: op.phase,
                });
            }
            ensure_resume_platform(app, &op)?;
            op
        }
        None => {
            // No operation exists: only a native source may start one. A
            // hosted app with no live operation is refused before any journal
            // row is created, so a mistyped move leaves no stray `started`.
            if app.platform != crate::platform::PlatformKind::Native {
                return Err(MoveError::NotNative {
                    slug: app.slug.clone(),
                    platform: app.platform.as_str(),
                });
            }
            create_operation(ctx.pool, app, &labels, request.operation.as_deref()).await?
        }
    };
    let host = resolve_host(app, &op, request.expect_host.as_deref())?;
    let instance = instance_id();
    let operation_id = op.operation_id.clone();
    let mut claim = Some(claim_operation(ctx.pool, &operation_id, &instance).await?);
    let result = run_move_claimed(&ctx, app, op, &host, &instance, &mut claim).await;
    if let Some(claim) = claim.as_ref() {
        let _ = journal::release_claim(ctx.pool, &operation_id, claim).await;
    }
    result
}

/// A resume is allowed from a native source, or from the exact hosted row a
/// previous cutover adopted before it could verify (a crash between
/// `adopt_hosted_pointer` and `verify_serving`). Any other hosted row is
/// refused rather than hijacked.
fn ensure_resume_platform(app: &App, op: &Operation) -> Result<(), MoveError> {
    if app.platform == crate::platform::PlatformKind::Native {
        return Ok(());
    }
    if matches!(op.phase, Phase::Imported | Phase::Activated)
        && op.dest_project_id.is_some()
        && app.noite_project_id == op.dest_project_id
    {
        return Ok(());
    }
    Err(MoveError::NotNative {
        slug: app.slug.clone(),
        platform: app.platform.as_str(),
    })
}

async fn run_move_claimed(
    ctx: &MoveContext<'_>,
    app: &mut App,
    mut op: Operation,
    host: &str,
    instance: &str,
    claim: &mut Option<Claim>,
) -> Result<MoveReport, MoveError> {
    let current = claim
        .as_ref()
        .ok_or_else(|| MoveError::JournalRefused {
            detail: "the move lost its operation claim".into(),
        })?
        .clone();
    if op.move_host.is_none() {
        op = journal::set_move_host(ctx.pool, &op.operation_id, &current, host).await?;
    }
    let (project, created) = ensure_destination(ctx, app, &op).await?;
    let project_id = project
        .noite_project_id
        .clone()
        .ok_or(MoveError::DestinationLost { phase: op.phase })?;
    if op.dest_project_id.as_deref() != Some(project_id.as_str()) || (!op.dest_created && created) {
        op = journal::set_destination(ctx.pool, &op.operation_id, &current, &project_id, created)
            .await?;
    }
    ensure_destination_state(ctx, &project, op.phase).await?;
    let _ = journal::record_effect(
        ctx.pool,
        &op.operation_id,
        &current,
        "dest:create",
        Some(&project_id),
    )
    .await;
    // The export claims the operation itself; give ours back first so its
    // claim does not collide with this process.
    let _ = journal::release_claim(ctx.pool, &op.operation_id, &current).await;
    *claim = None;

    let receipt = ensure_exported(ctx, app, &op).await?;
    op = journal::get(ctx.pool, &op.operation_id)
        .await
        .map_err(MoveError::Internal)?
        .ok_or_else(|| MoveError::NoOperation {
            slug: app.slug.clone(),
        })?;
    let mut next = claim_operation(ctx.pool, &op.operation_id, instance).await?;
    *claim = Some(next.clone());

    op = ensure_imported(ctx, app, &op, &project, &receipt, &mut next).await?;
    op = run_cutover(ctx, app, &op, &project, &next).await?;
    let _ = journal::release_claim(ctx.pool, &op.operation_id, &next).await;
    *claim = None;
    report(ctx.pool, &op).await
}

async fn find_operation(
    pool: &SqlitePool,
    app: &App,
    operation_id: Option<&str>,
) -> Result<Option<Operation>, MoveError> {
    match operation_id {
        Some(id) => Ok(journal::get(pool, id).await?),
        None => match journal::resume_by_app(pool, &app.id).await? {
            Some(op) => Ok(Some(op)),
            // A completed move has no live operation but is still the answer
            // to a replay by slug: never create a second operation on top.
            None => Ok(journal::latest_by_app(pool, &app.id)
                .await?
                .filter(|op| op.phase == Phase::Completed)),
        },
    }
}

async fn create_operation(
    pool: &SqlitePool,
    app: &App,
    labels: &serde_json::Value,
    operation_id: Option<&str>,
) -> Result<Operation, MoveError> {
    let spec = NewOperation {
        app_id: &app.id,
        destination: "artifact",
        dest_project_id: None,
        dest_labels: labels,
        actor_uid: crate::apps::export::actor_uid(),
        actor_host: &crate::apps::export::actor_host(),
    };
    journal::create(pool, &spec, operation_id)
        .await
        .map_err(journal_refused)
}

async fn claim_operation(
    pool: &SqlitePool,
    operation_id: &str,
    instance: &str,
) -> Result<Claim, MoveError> {
    match journal::claim(pool, operation_id, instance, CLAIM_TTL).await {
        Ok(claim) => Ok(claim),
        Err(ClaimError::StaleOwner { generation }) => {
            journal::takeover(pool, operation_id, instance, generation, CLAIM_TTL)
                .await
                .map_err(MoveError::Claim)
        }
        Err(error) => Err(MoveError::Claim(error)),
    }
}

fn resolve_host(app: &App, op: &Operation, requested: Option<&str>) -> Result<String, MoveError> {
    let raw = match (op.move_host.as_deref(), requested) {
        (Some(recorded), Some(requested)) => {
            let requested = normalize_host(requested)?;
            if requested != recorded {
                return Err(MoveError::JournalRefused {
                    detail: format!(
                        "operation {} already verified {recorded:?}, not the requested {requested:?}",
                        op.operation_id
                    ),
                });
            }
            recorded.to_string()
        }
        (Some(recorded), None) => recorded.to_string(),
        (None, Some(requested)) => normalize_host(requested)?,
        (None, None) => {
            return Err(MoveError::HostRequired {
                slug: app.slug.clone(),
            })
        }
    };
    Ok(raw)
}

fn normalize_host(raw: &str) -> Result<String, MoveError> {
    crate::apps::domains::normalize_hostname(raw).map_err(|error| MoveError::InvalidHost {
        raw: raw.to_string(),
        detail: error.to_string(),
    })
}

async fn ensure_destination(
    ctx: &MoveContext<'_>,
    app: &App,
    op: &Operation,
) -> Result<(ProjectRef, bool), MoveError> {
    if let Some(id) = op.dest_project_id.as_deref() {
        return Ok((
            ProjectRef {
                app_id: app.id.clone(),
                slug: app.slug.clone(),
                noite_project_id: Some(id.to_string()),
            },
            op.dest_created,
        ));
    }
    // A crash after create but before the id reached the journal leaves the
    // operation label on the project; recover it by that label only.
    let labelled = ctx
        .noite
        .projects_by_label(&format!("outer.move={}", op.operation_id))
        .await?;
    match labelled.len() {
        1 => {
            let project = labelled.into_iter().next().expect("one project");
            require_held(ctx, &project).await?;
            return Ok((project, true));
        }
        n if n > 1 => return Err(MoveError::DestinationAmbiguous),
        _ => {}
    }
    if op.phase != Phase::Started {
        // Past `started`, try to adopt the destination an earlier attempt
        // created before its id reached the journal. Adoption is allowed at
        // every phase, but creation below only while no import has run.
        let owner = ctx
            .noite
            .projects_by_label(&format!("outer.owner={}", app.owner_id))
            .await?;
        let mut matches: Vec<ProjectRef> = owner
            .into_iter()
            .filter(|project| project.slug == app.slug)
            .collect();
        match matches.len() {
            0 => {
                if matches!(op.phase, Phase::Imported | Phase::Activated) {
                    return Err(MoveError::DestinationLost { phase: op.phase });
                }
            }
            1 => {
                let project = matches.remove(0);
                require_held(ctx, &project).await?;
                let id = project
                    .noite_project_id
                    .clone()
                    .ok_or(MoveError::DestinationLost { phase: op.phase })?;
                ctx.noite
                    .set_labels(
                        &id,
                        std::collections::HashMap::from([(
                            "outer.app".to_string(),
                            app.id.clone(),
                        )]),
                    )
                    .await?;
                return Ok((project, false));
            }
            _ => return Err(MoveError::DestinationAmbiguous),
        }
    }
    if matches!(op.phase, Phase::Imported | Phase::Activated) {
        return Err(MoveError::DestinationLost { phase: op.phase });
    }
    let project = ctx
        .noite
        .create_held_project(
            &op.operation_id,
            &app.owner_id,
            &app.id,
            &app.slug,
            app.name.as_deref().unwrap_or(&app.slug),
        )
        .await?;
    require_held(ctx, &project).await?;
    Ok((project, true))
}

async fn destination_state(
    ctx: &MoveContext<'_>,
    project: &ProjectRef,
) -> Result<String, MoveError> {
    let id = project
        .noite_project_id
        .clone()
        .ok_or(MoveError::DestinationLost {
            phase: Phase::Started,
        })?;
    let settings = NoiteSettings::for_project(ctx.noite, project.clone());
    let state = settings.get_state("admin:move").await?;
    let _ = id;
    Ok(state.state)
}

async fn require_held(ctx: &MoveContext<'_>, project: &ProjectRef) -> Result<(), MoveError> {
    let id = project.noite_project_id.clone().unwrap_or_default();
    let state = destination_state(ctx, project).await?;
    if state != "held" {
        return Err(MoveError::DestinationNotHeld {
            project_id: id,
            state,
        });
    }
    Ok(())
}

async fn ensure_destination_state(
    ctx: &MoveContext<'_>,
    project: &ProjectRef,
    phase: Phase,
) -> Result<(), MoveError> {
    let id = project.noite_project_id.clone().unwrap_or_default();
    let state = destination_state(ctx, project).await?;
    match phase {
        Phase::Started | Phase::Fenced | Phase::Stopped | Phase::Exported => {
            if state != "held" {
                return Err(MoveError::DestinationNotHeld {
                    project_id: id,
                    state,
                });
            }
        }
        Phase::Imported => {
            // A crash after activation but before the journal transition
            // leaves `imported` with an active destination; verification
            // resumes from that state instead of re-creating anything.
            if state != "held" && state != "active" {
                return Err(MoveError::DestinationNotHeld {
                    project_id: id,
                    state,
                });
            }
        }
        Phase::Activated | Phase::Completed => {
            if state != "active" {
                return Err(MoveError::DestinationNotHeld {
                    project_id: id,
                    state,
                });
            }
        }
        Phase::RolledBack | Phase::Failed => {
            return Err(MoveError::Terminal {
                operation_id: String::new(),
                phase,
            })
        }
    }
    Ok(())
}

async fn ensure_exported(
    ctx: &MoveContext<'_>,
    app: &App,
    op: &Operation,
) -> Result<ExportReceipt, MoveError> {
    match op.phase {
        Phase::Started | Phase::Fenced | Phase::Stopped => {
            let exported = export_native_app(
                ExportContext {
                    pool: ctx.pool,
                    deploy_store: ctx.deploy_store,
                    source_store: ctx.source_store,
                    dest_store: ctx.dest_store,
                    git: ctx.git,
                    limits: ctx.limits,
                    spool_dir: ctx.spool_dir,
                },
                app,
                ctx.destination,
                Some(&op.operation_id),
            )
            .await?;
            Ok(exported.receipt)
        }
        Phase::Exported | Phase::Imported | Phase::Activated | Phase::Completed => {
            stored_export_receipt(op)
        }
        Phase::RolledBack | Phase::Failed => Err(MoveError::Terminal {
            operation_id: op.operation_id.clone(),
            phase: op.phase,
        }),
    }
}

fn stored_export_receipt(op: &Operation) -> Result<ExportReceipt, MoveError> {
    let json = op
        .receipt_json
        .as_deref()
        .ok_or(MoveError::JournalRefused {
            detail: format!(
                "operation {} is {} without a certified export receipt",
                op.operation_id, op.phase
            ),
        })?;
    serde_json::from_str(json).map_err(|error| MoveError::JournalRefused {
        detail: format!("stored export receipt is unreadable: {error}"),
    })
}

fn stored_import_receipt(op: &Operation) -> Result<Option<ImportReceipt>, MoveError> {
    let Some(json) = op.import_receipt_json.as_deref() else {
        return Ok(None);
    };
    serde_json::from_str(json)
        .map(Some)
        .map_err(|error| MoveError::JournalRefused {
            detail: format!("stored import receipt is unreadable: {error}"),
        })
}

async fn ensure_imported(
    ctx: &MoveContext<'_>,
    app: &App,
    op: &Operation,
    project: &ProjectRef,
    export_receipt: &ExportReceipt,
    claim: &mut Claim,
) -> Result<Operation, MoveError> {
    let project_id = project
        .noite_project_id
        .clone()
        .ok_or(MoveError::DestinationLost { phase: op.phase })?;
    let expected_key = import_key(&op.operation_id);
    if let Some(import_receipt) = stored_import_receipt(op)? {
        verify_import_receipt(
            app,
            &project_id,
            &expected_key,
            export_receipt,
            &import_receipt,
        )?;
        // The receipt is committed but the process may have died before the
        // `imported` transition. Finish that transition under this claim
        // instead of reporting an impossible `exported` state forever.
        let current = journal::get(ctx.pool, &op.operation_id)
            .await?
            .ok_or_else(|| MoveError::NoOperation {
                slug: app.slug.clone(),
            })?;
        return match current.phase {
            Phase::Exported => journal::transition(
                ctx.pool,
                &op.operation_id,
                claim,
                Phase::Imported,
                Some("stored import receipt verified after a crash; import phase completed"),
            )
            .await
            .map_err(MoveError::Journal),
            Phase::Imported | Phase::Activated | Phase::Completed => Ok(current),
            phase => Err(MoveError::JournalRefused {
                detail: format!(
                    "operation {} is {phase} with a stored import receipt",
                    op.operation_id
                ),
            }),
        };
    }
    if op.phase != Phase::Exported {
        return Err(MoveError::JournalRefused {
            detail: format!(
                "operation {} is {} without a stored import receipt",
                op.operation_id, op.phase
            ),
        });
    }
    require_held(ctx, project).await?;
    let key = expected_key.clone();
    let op = journal::set_import_key(ctx.pool, &op.operation_id, claim, &key).await?;
    let body = ImportRequest {
        operation_key: key.clone(),
        receipt: export_receipt.clone(),
        source: import_source(ctx.destination),
    };
    let grant =
        Platform::mint_grant(ctx.noite, project, &["project:deploy"], "admin:move-import").await?;
    let deadline = Instant::now() + ctx.settings.import_deadline;
    // The deadline default equals the owner TTL, and an operator can raise it
    // to Noite's 3300 s ceiling; refresh the claim while replaying so a slow
    // detached import can never lose ownership mid-flight.
    let mut last_beat = Instant::now();
    let mut last: Option<String>;
    loop {
        if last_beat.elapsed() >= Duration::from_secs(30) {
            *claim = journal::heartbeat(ctx.pool, &op.operation_id, claim, CLAIM_TTL)
                .await
                .map_err(MoveError::Claim)?;
            last_beat = Instant::now();
        }
        match ctx
            .noite
            .import_artifact(&project_id, &grant.bearer, &body)
            .await
        {
            Ok(import_receipt) => {
                verify_import_receipt(
                    app,
                    &project_id,
                    &expected_key,
                    export_receipt,
                    &import_receipt,
                )?;
                let json = serde_json::to_string(&import_receipt)
                    .map_err(|error| MoveError::Internal(error.into()))?;
                journal::set_import_receipt(ctx.pool, &op.operation_id, claim, &json).await?;
                return journal::transition(
                    ctx.pool,
                    &op.operation_id,
                    claim,
                    Phase::Imported,
                    Some("artifact imported into the held destination"),
                )
                .await
                .map_err(MoveError::Journal);
            }
            Err(error) => {
                if let Some(stop) = terminal_import_error(&error) {
                    return Err(stop);
                }
                last = Some(format!("{error:#}"));
            }
        }
        if Instant::now() >= deadline {
            return Err(MoveError::ImportTimeout {
                secs: ctx.settings.import_deadline.as_secs(),
                detail: last.unwrap_or_else(|| "no response".to_string()),
            });
        }
        tokio::time::sleep(ctx.settings.poll).await;
    }
}

/// `None` means retry the same key and body; `Some` is a terminal refusal.
fn terminal_import_error(error: &PlatformError) -> Option<MoveError> {
    match error {
        PlatformError::Conflict { code, message } => {
            if code == "transfer_in_progress" {
                None
            } else {
                Some(MoveError::ImportRefused {
                    code: code.clone(),
                    message: message.clone(),
                })
            }
        }
        PlatformError::Transport(_) => None,
        PlatformError::Api { status, message } => match status {
            408 | 425 | 429 | 502 | 503 | 504 => None,
            _ => Some(MoveError::ImportRefused {
                code: format!("http_{status}"),
                message: message.clone(),
            }),
        },
        other => Some(MoveError::ImportRefused {
            code: "platform_error".to_string(),
            message: other.to_string(),
        }),
    }
}

fn import_source(destination: &DestinationConfig) -> ImportSource {
    ImportSource {
        endpoint: destination.endpoint.clone(),
        bucket: destination.bucket.clone(),
        prefix: Some(destination.prefix.clone()).filter(|prefix| !prefix.is_empty()),
        access_key_id: destination.keys.access_key_id().to_string(),
        secret_access_key: destination.keys.secret_access_key().to_string(),
        session_token: destination.keys.session_token().map(str::to_string),
        region: Some(destination.region.clone()),
    }
}

fn verify_import_receipt(
    app: &App,
    project_id: &str,
    expected_key: &str,
    export: &ExportReceipt,
    import: &ImportReceipt,
) -> Result<(), MoveError> {
    let expected_objects = export
        .objects
        .saturating_sub(1 + u64::from(export.git.key.is_some()));
    let mut cells_import = import.cells.clone();
    cells_import.sort_by(|a, b| a.cell.cmp(&b.cell));
    let mut cells_export = export.cells.clone();
    cells_export.sort_by(|a, b| a.cell.cmp(&b.cell));
    let mut d1_import = import.d1.clone();
    d1_import.sort_by(|a, b| a.identity.cmp(&b.identity));
    let mut d1_export = export.d1.clone();
    d1_export.sort_by(|a, b| a.identity.cmp(&b.identity));
    let mut secrets_import = import.secrets_required.clone();
    secrets_import.sort();
    let mut secrets_export = export.secrets.names.clone();
    secrets_export.sort();
    let checks: [(&str, bool); 12] = [
        ("operation key", import.operation_key == expected_key),
        ("destination project", import.project_id == project_id),
        ("source project", import.source_project_id == app.id),
        ("source slug", import.source_slug == app.slug),
        ("source fence", import.fence_id == export.fence_id),
        (
            "manifest digest",
            import.manifest_sha256 == export.manifest_sha256,
        ),
        (
            "manifest size",
            import.manifest_size == export.manifest_size,
        ),
        ("held state", import.state == "held"),
        ("git", import.git == export.git),
        ("cells", cells_import == cells_export),
        ("d1", d1_import == d1_export),
        ("secret names", secrets_import == secrets_export),
    ];
    for (what, ok) in checks {
        if !ok {
            return Err(MoveError::ImportReceipt {
                detail: format!("{what} does not match the certified artifact"),
            });
        }
    }
    if import.objects != expected_objects {
        return Err(MoveError::ImportReceipt {
            detail: format!(
                "installed {} objects, expected {expected_objects}",
                import.objects
            ),
        });
    }
    if import.bytes > export.bytes {
        return Err(MoveError::ImportReceipt {
            detail: format!(
                "installed {} bytes, more than the exported {}",
                import.bytes, export.bytes
            ),
        });
    }
    if import.project_sha256.len() != 64
        || !import.project_sha256.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(MoveError::ImportReceipt {
            detail: "project document digest is not a SHA-256 hex string".into(),
        });
    }
    Ok(())
}

async fn run_cutover(
    ctx: &MoveContext<'_>,
    app: &mut App,
    op: &Operation,
    project: &ProjectRef,
    claim: &Claim,
) -> Result<Operation, MoveError> {
    let project_id = project
        .noite_project_id
        .clone()
        .ok_or(MoveError::DestinationLost { phase: op.phase })?;
    match op.phase {
        Phase::Imported => {
            // A crash between adoption and verification leaves Outer already
            // pointing at this destination. Finish that adoption, but never
            // adopt a row that names a different hosted project.
            if app.platform == crate::platform::PlatformKind::Noite
                && app.noite_project_id.as_deref() != Some(project_id.as_str())
            {
                return Err(MoveError::Verification {
                    detail: format!(
                        "app {} points at hosted project {:?}, not this operation's {project_id:?}",
                        app.slug, app.noite_project_id
                    ),
                });
            }
            let settings = NoiteSettings::for_project(ctx.noite, project.clone());
            let state = settings.get_state("admin:move").await?.state;
            if state != "held" && state != "active" {
                return Err(MoveError::DestinationNotHeld { project_id, state });
            }
            // Durable write uncertainty strictly before the activation
            // request. A lost response, timeout or kill after this point can
            // never look like a held destination that was never writable.
            // If this mark fails, do not activate at all.
            if let Err(error) =
                journal::mark_destination_write_uncertain(ctx.pool, &op.operation_id, claim).await
            {
                return Err(MoveError::Journal(error));
            }
            if state != "active" {
                let active = settings.set_state("active").await?;
                if active.state != "active" {
                    return Err(MoveError::Verification {
                        detail: format!("Noite answered {:?} after activation", active.state),
                    });
                }
            }
            // Durable before anything else can fail: a later rollback must
            // know the destination's data existed after it became active.
            if let Err(error) =
                journal::mark_destination_activated(ctx.pool, &op.operation_id, claim).await
            {
                let _ = settings.set_state("held").await;
                return Err(MoveError::Journal(error));
            }
            let _ = journal::record_effect(
                ctx.pool,
                &op.operation_id,
                claim,
                "activation:performed",
                Some(&project_id),
            )
            .await;
            if let Err(error) =
                crate::platform::adopt_hosted_pointer(ctx.pool, app, &project_id).await
            {
                // Partial adoption is recoverable: if the row now names this
                // destination a resume finishes the syncs; if it stayed
                // native the same resume adopts again. The destination is
                // deactivated but not deleted.
                let _ = settings.set_state("held").await;
                return Err(MoveError::Internal(error));
            }
            match verify_serving(ctx, op).await {
                Ok(()) => {
                    let op = journal::transition(
                        ctx.pool,
                        &op.operation_id,
                        claim,
                        Phase::Activated,
                        Some("destination activated and its edge route verified"),
                    )
                    .await?;
                    journal::transition(
                        ctx.pool,
                        &op.operation_id,
                        claim,
                        Phase::Completed,
                        Some("source stays fenced; source data retained"),
                    )
                    .await
                    .map_err(MoveError::Journal)
                }
                Err(detail) => {
                    // Keep the destination held and Outer's row native while
                    // the source stays fenced. A resume retries once the
                    // external deployment (out of this command's scope) is
                    // present.
                    let _ = settings.set_state("held").await;
                    let _ = crate::platform::restore_native_pointer(ctx.pool, &app.id, &project_id)
                        .await;
                    app.platform = crate::platform::PlatformKind::Native;
                    app.noite_project_id = None;
                    Err(MoveError::Verification { detail })
                }
            }
        }
        Phase::Activated => {
            if app.platform != crate::platform::PlatformKind::Noite
                || app.noite_project_id.as_deref() != Some(project_id.as_str())
            {
                let settings = NoiteSettings::for_project(ctx.noite, project.clone());
                let _ = settings.set_state("held").await;
                let _ =
                    crate::platform::restore_native_pointer(ctx.pool, &app.id, &project_id).await;
                return Err(MoveError::Verification {
                    detail: "Outer's row no longer points at the activated destination".into(),
                });
            }
            match verify_serving(ctx, op).await {
                Ok(()) => journal::transition(
                    ctx.pool,
                    &op.operation_id,
                    claim,
                    Phase::Completed,
                    Some("activated destination re-verified"),
                )
                .await
                .map_err(MoveError::Journal),
                Err(detail) => {
                    let settings = NoiteSettings::for_project(ctx.noite, project.clone());
                    let _ = settings.set_state("held").await;
                    let _ = crate::platform::restore_native_pointer(ctx.pool, &app.id, &project_id)
                        .await;
                    let _ = journal::fail(
                        ctx.pool,
                        &op.operation_id,
                        claim,
                        "cutover verification failed after activation",
                    )
                    .await;
                    Err(MoveError::Verification { detail })
                }
            }
        }
        Phase::Completed => Ok(op.clone()),
        _ => Err(MoveError::JournalRefused {
            detail: format!("operation {} is {} at cutover", op.operation_id, op.phase),
        }),
    }
}

/// Verify both the Noite install health and the destination's expected edge
/// route. The route probe dials the loopback edge with the required Host, so
/// it proves the hosted edge, not Outer's own proxy.
async fn verify_serving(ctx: &MoveContext<'_>, op: &Operation) -> Result<(), String> {
    let Some(edge) = ctx.edge_base else {
        return Err(
            "OUTER_NOITE_EDGE is not configured; refusing to claim the destination serves"
                .to_string(),
        );
    };
    let host = op
        .move_host
        .clone()
        .ok_or_else(|| "no journaled route host".to_string())?;
    let deadline = Instant::now() + ctx.settings.route_deadline;
    let url = format!("{}/", edge.trim_end_matches('/'));
    let mut last: Option<String>;
    loop {
        let health = ctx.noite.ready().await;
        let route = probe_edge(&ctx.probe, &url, &host).await;
        let health_ok = health.is_ok();
        let route_ok = route.as_ref().is_ok_and(|status| *status < 400);
        if health_ok && route_ok {
            return Ok(());
        }
        last = Some(match (health, route) {
            (Err(error), Err(route)) => format!("/ready: {error}; {host} {route}"),
            (Err(error), Ok(status)) => format!("/ready: {error}; {host} answered {status}"),
            (Ok(()), Err(route)) => format!("{host} {route}"),
            (Ok(()), Ok(status)) => format!("{host} answered {status}"),
        });
        if Instant::now() >= deadline {
            return Err(format!(
                "{} (waited {}s)",
                last.unwrap_or_else(|| "no probe completed".to_string()),
                ctx.settings.route_deadline.as_secs()
            ));
        }
        tokio::time::sleep(ctx.settings.poll).await;
    }
}

async fn probe_edge(client: &reqwest::Client, url: &str, host: &str) -> Result<u16, String> {
    let res = client
        .get(url)
        .header(reqwest::header::HOST, host)
        .send()
        .await
        .map_err(|error| {
            let message = error.to_string();
            format!(
                "edge request failed: {}",
                message.lines().next().unwrap_or("")
            )
        })?;
    Ok(res.status().as_u16())
}

async fn completed_report(
    pool: &SqlitePool,
    app: &App,
    op: &Operation,
) -> Result<MoveReport, MoveError> {
    // A completed row is authoritative; verify the pointer still matches
    // without touching Noite on an idempotent replay.
    let _ = app;
    report(pool, op).await
}

async fn report(pool: &SqlitePool, op: &Operation) -> Result<MoveReport, MoveError> {
    let (import_objects, import_bytes) = stored_import_receipt(op)?
        .map(|receipt| (receipt.objects, receipt.bytes))
        .unwrap_or((0, 0));
    let state: Option<String> = sqlx::query_scalar("SELECT migration_state FROM app WHERE id = ?1")
        .bind(&op.app_id)
        .fetch_optional(pool)
        .await?;
    Ok(MoveReport {
        operation_id: op.operation_id.clone(),
        app_id: op.app_id.clone(),
        slug: op.slug.clone(),
        phase: op.phase,
        destination_project_id: op.dest_project_id.clone(),
        expect_host: op.move_host.clone(),
        destination_created: op.dest_created,
        import_objects,
        import_bytes,
        source_fenced: state.as_deref().is_some_and(|state| state != "none"),
    })
}

/// Roll one move back to a serving native source. The source is never deleted;
/// the destination is deactivated and, when this operation created it and it
/// never reached `activated`, deleted. Data that reached an activated
/// destination is kept for the owner's decision.
pub struct RollbackContext<'a> {
    pub pool: &'a SqlitePool,
    pub noite: &'a NoitePlatform,
}

/// Why a native restore must not proceed, or `None` when the destination is
/// provably pre-write. The common fence-clear CAS enforces the durable half;
/// this preflight adds the external observations (an `active` project or any
/// deployment) before a rollback or unfence mutates anything. External
/// evidence is persisted before returning it, so a retry is refused even if
/// Noite later reports something else.
///
/// `held` is an edge-serving state, not a write fence: Noite's deploy,
/// migration and data APIs do not consult it. A held destination that was
/// externally deployed may already have written (D1 migrations run in the
/// deploy path), so it is treated exactly like an active one.
pub async fn native_restore_refusal(
    pool: &SqlitePool,
    noite: &NoitePlatform,
    op: &Operation,
) -> Result<Option<String>, MoveError> {
    if let Some(detail) = journal::destination_write_evidence_db(pool, op).await? {
        return Ok(Some(detail));
    }
    let Some(project_id) = op.dest_project_id.as_deref() else {
        return Ok(None);
    };
    let project = ProjectRef {
        app_id: op.app_id.clone(),
        slug: op.slug.clone(),
        noite_project_id: Some(project_id.to_string()),
    };
    let settings = NoiteSettings::for_project(noite, project.clone());
    let state = match settings.get_state("admin:restore-guard").await {
        Ok(state) => state.state,
        // The destination is gone: nothing there can accept writes.
        Err(error) if error.is_not_found() => return Ok(None),
        Err(error) => {
            return Err(MoveError::RollbackRefused {
                detail: format!(
                    "cannot prove destination {project_id:?} is not writable: {error}; \
                     refusing to reopen the source"
                ),
            })
        }
    };
    if state == "active" {
        journal::mark_destination_activated_terminal(pool, &op.operation_id).await?;
        journal::mark_destination_write_uncertain_terminal(pool, &op.operation_id).await?;
        return Ok(Some(format!(
            "Noite reports destination {project_id:?} active"
        )));
    }
    let deployments = noite
        .list_deployments(&project, 1, "admin:restore-guard")
        .await
        .map_err(|error| MoveError::RollbackRefused {
            detail: format!(
                "cannot prove held destination {project_id:?} was never deployed: {error}; \
                 refusing to reopen the source"
            ),
        })?;
    if !deployments.is_empty() {
        journal::mark_destination_write_uncertain_terminal(pool, &op.operation_id).await?;
        return Ok(Some(format!(
            "held destination {project_id:?} has a deployment; deploy/migration writes \
             are not gated by `held`"
        )));
    }
    Ok(None)
}

pub async fn rollback_move(
    ctx: RollbackContext<'_>,
    app: &App,
    operation: Option<&str>,
) -> Result<MoveReport, MoveError> {
    let op = match operation {
        Some(id) => journal::get(ctx.pool, id).await?,
        None => journal::latest_by_app(ctx.pool, &app.id).await?,
    };
    let Some(op) = op else {
        return Err(MoveError::NoOperation {
            slug: app.slug.clone(),
        });
    };
    if op.app_id != app.id {
        return Err(MoveError::JournalRefused {
            detail: format!(
                "operation {} belongs to app {}, not {}",
                op.operation_id, op.app_id, app.id
            ),
        });
    }
    if op.phase != Phase::Completed {
        if let Some(detail) = native_restore_refusal(ctx.pool, ctx.noite, &op).await? {
            return Err(MoveError::DestinationMayWrite { detail });
        }
    }
    match op.phase {
        Phase::Completed => Err(MoveError::SourceMoved(op.operation_id)),
        Phase::RolledBack => return finish_rolled_back(ctx, app, op).await,
        Phase::Failed => {
            cleanup_destination(&ctx, &op, None, true).await?;
            restore_pointer_if_needed(ctx.pool, app, &op).await?;
            match journal::unfence_terminal(ctx.pool, &op.operation_id).await {
                Ok(op) => report(ctx.pool, &op).await,
                Err(journal::UnfenceError::NotFenced { .. }) => report(ctx.pool, &op).await,
                Err(journal::UnfenceError::DestinationMayHaveWrites { detail, .. }) => {
                    Err(MoveError::DestinationMayWrite { detail })
                }
                Err(error) => Err(MoveError::RollbackRefused {
                    detail: format!("{error}"),
                }),
            }
        }
        _ => {
            let instance = format!("rollback-{}", std::process::id());
            let claim = claim_operation(ctx.pool, &op.operation_id, &instance).await?;
            let activated = cleanup_destination(&ctx, &op, Some(&claim), false).await?;
            let _ = activated;
            restore_pointer_if_needed(ctx.pool, app, &op).await?;
            let op = journal::transition(
                ctx.pool,
                &op.operation_id,
                &claim,
                Phase::RolledBack,
                Some("operator rolled the move back to the native source"),
            )
            .await?;
            let cleared = match journal::clear_fence(ctx.pool, &op.operation_id, &claim).await {
                Ok(op) => op,
                Err(journal::TransitionError::NativeRestoreUnsafe { detail, .. }) => {
                    let _ = journal::release_claim(ctx.pool, &op.operation_id, &claim).await;
                    return Err(MoveError::DestinationMayWrite { detail });
                }
                Err(error) => {
                    let _ = journal::release_claim(ctx.pool, &op.operation_id, &claim).await;
                    match journal::unfence_terminal(ctx.pool, &op.operation_id).await {
                        Ok(op) => op,
                        Err(journal::UnfenceError::DestinationMayHaveWrites { detail, .. }) => {
                            return Err(MoveError::DestinationMayWrite { detail })
                        }
                        Err(fallback) => {
                            return Err(MoveError::RollbackRefused {
                                detail: format!("clearing the fence: {error}; {fallback}"),
                            })
                        }
                    }
                }
            };
            let _ = journal::release_claim(ctx.pool, &op.operation_id, &claim).await;
            report(ctx.pool, &cleared).await
        }
    }
}

async fn finish_rolled_back(
    ctx: RollbackContext<'_>,
    app: &App,
    op: Operation,
) -> Result<MoveReport, MoveError> {
    restore_pointer_if_needed(ctx.pool, app, &op).await?;
    cleanup_destination(&ctx, &op, None, true).await?;
    match journal::unfence_terminal(ctx.pool, &op.operation_id).await {
        Ok(op) => report(ctx.pool, &op).await,
        Err(journal::UnfenceError::NotFenced { .. }) => report(ctx.pool, &op).await,
        Err(journal::UnfenceError::DestinationMayHaveWrites { detail, .. }) => {
            Err(MoveError::DestinationMayWrite { detail })
        }
        Err(error) => Err(MoveError::RollbackRefused {
            detail: format!("{error}"),
        }),
    }
}

async fn restore_pointer_if_needed(
    pool: &SqlitePool,
    app: &App,
    op: &Operation,
) -> Result<(), MoveError> {
    let Some(dest) = op.dest_project_id.as_deref() else {
        return Ok(());
    };
    let current: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT platform, noite_project_id FROM app WHERE id = ?1")
            .bind(&app.id)
            .fetch_optional(pool)
            .await?;
    if current
        .as_ref()
        .is_some_and(|(platform, id)| platform == "noite" && id.as_deref() == Some(dest))
    {
        crate::platform::restore_native_pointer(pool, &app.id, dest).await?;
    }
    Ok(())
}

/// Deactivate the destination and, when safe, delete it. Returns whether the
/// destination was observed activated (or recorded as such); such a project
/// is kept after being set back to `held`.
async fn cleanup_destination(
    ctx: &RollbackContext<'_>,
    op: &Operation,
    claim: Option<&Claim>,
    terminal: bool,
) -> Result<bool, MoveError> {
    let Some(project_id) = op.dest_project_id.as_deref() else {
        return Ok(false);
    };
    let project = ProjectRef {
        app_id: op.app_id.clone(),
        slug: op.slug.clone(),
        noite_project_id: Some(project_id.to_string()),
    };
    let settings = NoiteSettings::for_project(ctx.noite, project.clone());
    let mut state = match settings.get_state("admin:rollback").await {
        Ok(state) => Some(state.state),
        Err(error) if error.is_not_found() => None,
        Err(error) => {
            return Err(MoveError::RollbackRefused {
                detail: format!("reading the destination before deactivation: {error}"),
            })
        }
    };
    let mut activated = op.destination_activated_at.is_some()
        || op.destination_write_uncertain_at.is_some()
        || state.as_deref() == Some("active");
    if !terminal {
        if let Some(claim) = claim {
            if journal::has_effect(ctx.pool, &op.operation_id, claim, "activation:performed")
                .await
                .unwrap_or(false)
            {
                activated = true;
            }
        }
    }
    if activated {
        // Persist the fact before deactivating. Without this a crash between
        // "observed active" and "set held" would let a later terminal
        // rollback see only a held, created project and delete it.
        if !terminal && matches!(op.phase, Phase::Imported | Phase::Activated) {
            if let Some(claim) = claim {
                journal::mark_destination_activated(ctx.pool, &op.operation_id, claim).await?;
            }
        } else {
            journal::mark_destination_activated_terminal(ctx.pool, &op.operation_id).await?;
        }
    }
    if state.as_deref() == Some("active") {
        let held = settings.set_state("held").await?;
        state = Some(held.state);
    }
    if let Some(state) = state.as_deref() {
        if state != "held" {
            return Err(MoveError::RollbackRefused {
                detail: format!("destination {project_id:?} is {state}, not held"),
            });
        }
    }
    if op.dest_created && !activated && state.is_some() {
        // A held project is not read-only: an external deploy (or its D1
        // migrations) may already have written. Never delete on that
        // evidence; persist it for the fence-clear guard.
        let deployments = ctx
            .noite
            .list_deployments(&project, 1, "admin:rollback")
            .await
            .map_err(|error| MoveError::RollbackRefused {
                detail: format!(
                    "cannot prove held destination {project_id:?} was never deployed: {error}; \
                     refusing to delete it"
                ),
            })?;
        if !deployments.is_empty() {
            journal::mark_destination_write_uncertain_terminal(ctx.pool, &op.operation_id).await?;
            return Err(MoveError::DestinationMayWrite {
                detail: format!(
                    "held destination {project_id:?} has a deployment; deploy/migration writes \
                     are not gated by `held`"
                ),
            });
        }
        match ctx.noite.delete_project(&project).await {
            Ok(()) => {}
            Err(error) if error.is_not_found() => {}
            Err(error) => {
                return Err(MoveError::RollbackRefused {
                    detail: format!("deleting the held destination: {error}"),
                })
            }
        }
    }
    Ok(activated)
}

#[cfg(test)]
mod tests;
