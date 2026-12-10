//! Durable journal, fence and lease primitives for moving one app between
//! platforms (stack spec §7 phase 4). This slice changes no behavior: it adds
//! the database state and the functions a later slice will call from every
//! writer, the hold page and the fleet stop path.
//!
//! Invariants:
//!
//! - One row per operation (`operation_id` is a UUID). At most one nonterminal
//!   operation per app, enforced by a partial unique index. Creating again
//!   with the same id (or by app) resumes that row; a different id on an app
//!   that already has a live operation is refused with [`CreateError::Conflict`].
//! - `app.migration_state` is the durable admission marker. [`set_fence`]
//!   flips it to `migrating` in the same transaction that records the phase
//!   event; every writer surface checks it through [`require_writable`] or
//!   takes a lease through [`acquire_write_lease`]. Both read the same SQLite
//!   file, so the server, the CLI and background loops see one fence.
//! - Phase transitions are a machine: only the next phase (or a terminal
//!   `rolled_back`/`failed`) is accepted, both in Rust and by a database
//!   trigger. Terminal rows never leave their phase.
//! - Only the owning server operation transitions a row. The claim carries an
//!   instance id and a generation; an expired owner is replaced only by an
//!   explicit [`takeover`] CAS, and takeover never advances a phase.
//! - External effects are recorded once per `(operation_id, key)` in
//!   [`record_effect`]; a resumed operation checks [`has_effect`] instead of
//!   repeating a completed effect.
//!
//! No column or event stores env values, ciphertext, object bodies or
//! presigned URLs.

use std::time::Duration;

use serde_json::Value;
use sqlx::SqlitePool;

use super::now_ms;

const OPERATION_COLS: &str = "operation_id, app_id, slug, destination, dest_project_id, \
    dest_labels, phase, source_epoch, fence_epoch, manifest_digest, manifest_size, \
    receipt_json, stop_requested_at, stop_exit_code, stop_detail, stop_completed_at, \
    destination_activated_at, destination_write_uncertain_at, actor_uid, actor_host, \
    last_error, owner_instance_id, owner_generation, owner_heartbeat_at, owner_expires_at, \
    created_at, updated_at, import_receipt_json, import_operation_key, move_host, \
    dest_created";

const TERMINAL_PHASES: &str = "'completed', 'rolled_back', 'failed'";

/// Where one operation is in the move. `started`..`activated` are active;
/// `completed`, `rolled_back` and `failed` are terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Started,
    Fenced,
    Stopped,
    Exported,
    Imported,
    Activated,
    Completed,
    RolledBack,
    Failed,
}

impl Phase {
    pub fn as_str(self) -> &'static str {
        match self {
            Phase::Started => "started",
            Phase::Fenced => "fenced",
            Phase::Stopped => "stopped",
            Phase::Exported => "exported",
            Phase::Imported => "imported",
            Phase::Activated => "activated",
            Phase::Completed => "completed",
            Phase::RolledBack => "rolled_back",
            Phase::Failed => "failed",
        }
    }

    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        Ok(match raw {
            "started" => Phase::Started,
            "fenced" => Phase::Fenced,
            "stopped" => Phase::Stopped,
            "exported" => Phase::Exported,
            "imported" => Phase::Imported,
            "activated" => Phase::Activated,
            "completed" => Phase::Completed,
            "rolled_back" => Phase::RolledBack,
            "failed" => Phase::Failed,
            other => anyhow::bail!("unknown migration phase {other:?}"),
        })
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Phase::Completed | Phase::RolledBack | Phase::Failed)
    }

    /// The state machine, mirrored by `app_migration_transition_guard` in
    /// migration 0014. Forward edges move one phase at a time; `rolled_back`
    /// and `failed` are reachable from every active phase.
    pub fn can_advance_to(self, next: Phase) -> bool {
        matches!(
            (self, next),
            (
                Phase::Started,
                Phase::Fenced | Phase::RolledBack | Phase::Failed
            ) | (
                Phase::Fenced,
                Phase::Stopped | Phase::RolledBack | Phase::Failed
            ) | (
                Phase::Stopped,
                Phase::Exported | Phase::RolledBack | Phase::Failed
            ) | (
                Phase::Exported,
                Phase::Imported | Phase::RolledBack | Phase::Failed
            ) | (
                Phase::Imported,
                Phase::Activated | Phase::RolledBack | Phase::Failed
            ) | (
                Phase::Activated,
                Phase::Completed | Phase::RolledBack | Phase::Failed
            )
        )
    }
}

impl std::fmt::Display for Phase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One journal row, as the server and the CLI read it.
#[derive(Debug, Clone, PartialEq)]
pub struct Operation {
    pub operation_id: String,
    pub app_id: String,
    pub slug: String,
    pub destination: String,
    pub dest_project_id: Option<String>,
    pub dest_labels: Value,
    pub phase: Phase,
    pub source_epoch: Option<i64>,
    pub fence_epoch: Option<i64>,
    pub manifest_digest: Option<String>,
    pub manifest_size: Option<i64>,
    /// The exact export receipt a destination importer consumes. Never a
    /// credential: identifiers, counts and hashes only.
    pub receipt_json: Option<String>,
    pub stop_requested_at: Option<i64>,
    /// The source child's exit code; only 0 certifies a Preserve stop.
    pub stop_exit_code: Option<i64>,
    pub stop_detail: Option<String>,
    pub stop_completed_at: Option<i64>,
    /// When the destination was observed/known activated. Persisted before
    /// the `activated` phase so a crash cannot hide that it may have written.
    pub destination_activated_at: Option<i64>,
    /// When activation was first attempted. Written **before** the external
    /// `active` request, so a lost response, timeout or kill leaves durable
    /// evidence that the destination may already accept writes.
    pub destination_write_uncertain_at: Option<i64>,
    pub actor_uid: i64,
    pub actor_host: String,
    pub last_error: Option<String>,
    pub owner_instance_id: Option<String>,
    pub owner_generation: i64,
    pub owner_heartbeat_at: Option<i64>,
    pub owner_expires_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
    /// The exact `ImportReceipt` JSON Noite returned, once verified. Only
    /// identifiers, counts and hashes; never an artifact credential.
    pub import_receipt_json: Option<String>,
    /// The stable import operation key (`outer-import-<operation uuid>`).
    pub import_operation_key: Option<String>,
    /// The host the destination must serve on, probed through Noite's edge.
    pub move_host: Option<String>,
    /// True when this operation's create produced the destination. A rollback
    /// never deletes an adopted project.
    pub dest_created: bool,
}

impl Operation {
    pub fn is_terminal(&self) -> bool {
        self.phase.is_terminal()
    }
}

#[derive(Debug, sqlx::FromRow)]
struct OperationRow {
    operation_id: String,
    app_id: String,
    slug: String,
    destination: String,
    dest_project_id: Option<String>,
    dest_labels: String,
    phase: String,
    source_epoch: Option<i64>,
    fence_epoch: Option<i64>,
    manifest_digest: Option<String>,
    manifest_size: Option<i64>,
    receipt_json: Option<String>,
    stop_requested_at: Option<i64>,
    stop_exit_code: Option<i64>,
    stop_detail: Option<String>,
    stop_completed_at: Option<i64>,
    destination_activated_at: Option<i64>,
    destination_write_uncertain_at: Option<i64>,
    actor_uid: i64,
    actor_host: String,
    last_error: Option<String>,
    owner_instance_id: Option<String>,
    owner_generation: i64,
    owner_heartbeat_at: Option<i64>,
    owner_expires_at: Option<i64>,
    created_at: i64,
    updated_at: i64,
    import_receipt_json: Option<String>,
    import_operation_key: Option<String>,
    move_host: Option<String>,
    dest_created: bool,
}

impl OperationRow {
    fn into_operation(self) -> anyhow::Result<Operation> {
        Ok(Operation {
            operation_id: self.operation_id,
            app_id: self.app_id,
            slug: self.slug,
            destination: self.destination,
            dest_project_id: self.dest_project_id,
            dest_labels: serde_json::from_str(&self.dest_labels)?,
            phase: Phase::parse(&self.phase)?,
            source_epoch: self.source_epoch,
            fence_epoch: self.fence_epoch,
            manifest_digest: self.manifest_digest,
            manifest_size: self.manifest_size,
            receipt_json: self.receipt_json,
            stop_requested_at: self.stop_requested_at,
            stop_exit_code: self.stop_exit_code,
            stop_detail: self.stop_detail,
            stop_completed_at: self.stop_completed_at,
            destination_activated_at: self.destination_activated_at,
            destination_write_uncertain_at: self.destination_write_uncertain_at,
            actor_uid: self.actor_uid,
            actor_host: self.actor_host,
            last_error: self.last_error,
            owner_instance_id: self.owner_instance_id,
            owner_generation: self.owner_generation,
            owner_heartbeat_at: self.owner_heartbeat_at,
            owner_expires_at: self.owner_expires_at,
            created_at: self.created_at,
            updated_at: self.updated_at,
            import_receipt_json: self.import_receipt_json,
            import_operation_key: self.import_operation_key,
            move_host: self.move_host,
            dest_created: self.dest_created,
        })
    }
}

async fn fetch_operation<'e, E>(
    executor: E,
    operation_id: &str,
) -> anyhow::Result<Option<Operation>>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let row: Option<OperationRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {OPERATION_COLS} FROM app_migration WHERE operation_id = ?1"
    )))
    .bind(operation_id)
    .fetch_optional(executor)
    .await?;
    row.map(OperationRow::into_operation).transpose()
}

async fn insert_event<'e, E>(
    executor: E,
    operation_id: &str,
    phase: Phase,
    at: i64,
    detail: Option<&str>,
) -> anyhow::Result<()>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    sqlx::query(
        "INSERT INTO app_migration_event (operation_id, phase, at_ms, detail) \
         VALUES (?1, ?2, ?3, ?4)",
    )
    .bind(operation_id)
    .bind(phase.as_str())
    .bind(at)
    .bind(detail)
    .execute(executor)
    .await?;
    Ok(())
}

fn is_unique_violation(err: &sqlx::Error) -> bool {
    err.as_database_error()
        .is_some_and(|d| d.message().contains("UNIQUE constraint failed"))
}

/// What [`create`] needs to start an operation. The slug and app existence
/// come from the `app` row, never from the caller.
#[derive(Debug, Clone, Copy)]
pub struct NewOperation<'a> {
    pub app_id: &'a str,
    pub destination: &'a str,
    pub dest_project_id: Option<&'a str>,
    /// Destination labels verified at import (`outer.owner`, `outer.app`).
    pub dest_labels: &'a Value,
    pub actor_uid: i64,
    pub actor_host: &'a str,
}

#[derive(Debug, thiserror::Error)]
pub enum CreateError {
    #[error("operation id {0:?} is not a uuid")]
    InvalidOperationId(String),
    #[error("destination labels must be a JSON object")]
    InvalidLabels,
    #[error("app {0:?} does not exist")]
    UnknownApp(String),
    #[error("app {app_id:?} already has live migration operation {operation_id:?}")]
    Conflict {
        app_id: String,
        operation_id: String,
    },
    #[error("operation {operation_id:?} belongs to app {existing_app_id:?}, not {app_id:?}")]
    OperationMismatch {
        operation_id: String,
        app_id: String,
        existing_app_id: String,
    },
    #[error(
        "app {app_id:?} has migration operation {operation_id:?} fenced; \
         resume that operation by id or clear its fence first"
    )]
    Fenced {
        app_id: String,
        operation_id: Option<String>,
    },
    #[error("app {app_id:?} is held by lifecycle operation {operation_id:?}")]
    LifecycleHeld {
        app_id: String,
        operation_id: String,
    },
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

impl From<sqlx::Error> for CreateError {
    fn from(err: sqlx::Error) -> Self {
        CreateError::Internal(err.into())
    }
}

/// Start an operation, or return the one that already exists. Passing the
/// same `operation_id` is a replay and returns the stored row (whatever its
/// phase); passing `None` resumes the app's live operation if there is one.
/// A new id on an app that already has a live operation is refused.
pub async fn create(
    pool: &SqlitePool,
    spec: &NewOperation<'_>,
    operation_id: Option<&str>,
) -> Result<Operation, CreateError> {
    if !spec.dest_labels.is_object() {
        return Err(CreateError::InvalidLabels);
    }
    if let Some(id) = operation_id {
        uuid::Uuid::parse_str(id).map_err(|_| CreateError::InvalidOperationId(id.to_string()))?;
        if let Some(existing) = get(pool, id).await? {
            if existing.app_id != spec.app_id {
                return Err(CreateError::OperationMismatch {
                    operation_id: id.to_string(),
                    app_id: spec.app_id.to_string(),
                    existing_app_id: existing.app_id,
                });
            }
            return Ok(existing);
        }
    }
    let id = match operation_id {
        Some(id) => id.to_string(),
        None => uuid::Uuid::new_v4().to_string(),
    };
    let now = now_ms();
    let labels = serde_json::to_string(spec.dest_labels).map_err(anyhow::Error::from)?;
    // The journal creation is an immediate transaction: the app marker, a
    // suspended lifecycle operation and the one-live-row rule are all read
    // and enforced under the same write lock that inserts the row. A delete
    // or rename admitted first is visible here; a move created first is
    // visible to lifecycle admission. Neither can slip in after the other.
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let app: Option<(String, String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT slug, migration_state, migration_operation_id, lifecycle_operation_id \
         FROM app WHERE id = ?1",
    )
    .bind(spec.app_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((slug, marker_state, marker_operation, lifecycle_operation)) = app else {
        tx.rollback().await?;
        return Err(CreateError::UnknownApp(spec.app_id.to_string()));
    };
    // A replay by id above is idempotent even while fenced; anything else must
    // not start while the admission marker is set. A marker of `none` allows a
    // live unfenced draft to be resumed even when a terminal row also exists.
    if marker_state != "none" {
        tx.rollback().await?;
        return Err(CreateError::Fenced {
            app_id: spec.app_id.to_string(),
            operation_id: marker_operation,
        });
    }
    if let Some(operation_id) = lifecycle_operation {
        tx.rollback().await?;
        return Err(CreateError::LifecycleHeld {
            app_id: spec.app_id.to_string(),
            operation_id,
        });
    }
    if let Some(existing) = live_by_app(&mut *tx, spec.app_id).await? {
        if let Some(id) = operation_id {
            if existing.operation_id != id {
                tx.rollback().await?;
                return Err(CreateError::Conflict {
                    app_id: spec.app_id.to_string(),
                    operation_id: existing.operation_id,
                });
            }
        }
        tx.rollback().await?;
        return Ok(existing);
    }
    let inserted = sqlx::query(
        "INSERT INTO app_migration (operation_id, app_id, slug, destination, \
         dest_project_id, dest_labels, phase, actor_uid, actor_host, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'started', ?7, ?8, ?9, ?9)",
    )
    .bind(&id)
    .bind(spec.app_id)
    .bind(&slug)
    .bind(spec.destination)
    .bind(spec.dest_project_id)
    .bind(&labels)
    .bind(spec.actor_uid)
    .bind(spec.actor_host)
    .bind(now)
    .execute(&mut *tx)
    .await;
    if let Err(err) = inserted {
        tx.rollback().await?;
        if !is_unique_violation(&err) {
            return Err(err.into());
        }
        // A concurrent create won. Replay it when it is ours, otherwise the
        // app already has its one live operation.
        if let Some(existing) = get(pool, &id).await? {
            if existing.app_id != spec.app_id {
                return Err(CreateError::OperationMismatch {
                    operation_id: id,
                    app_id: spec.app_id.to_string(),
                    existing_app_id: existing.app_id,
                });
            }
            return Ok(existing);
        }
        if let Some(existing) = resume_by_app(pool, spec.app_id).await? {
            return Err(CreateError::Conflict {
                app_id: spec.app_id.to_string(),
                operation_id: existing.operation_id,
            });
        }
        return Err(CreateError::Internal(anyhow::anyhow!(
            "app_migration insert raced without a visible row"
        )));
    }
    insert_event(&mut *tx, &id, Phase::Started, now, None).await?;
    tx.commit().await?;
    get(pool, &id).await?.ok_or_else(|| {
        CreateError::Internal(anyhow::anyhow!("app_migration row vanished after insert"))
    })
}

/// The operation with `operation_id`, if any.
pub async fn get(pool: &SqlitePool, operation_id: &str) -> anyhow::Result<Option<Operation>> {
    fetch_operation(pool, operation_id).await
}

/// The app's live (nonterminal) operation, if any. This is how a rerun without
/// `--operation` finds what to resume.
pub async fn resume_by_app(pool: &SqlitePool, app_id: &str) -> anyhow::Result<Option<Operation>> {
    live_by_app(pool, app_id).await
}

/// [`resume_by_app`] on an open transaction, so journal creation can enforce
/// the one-live rule and the lifecycle admission under the same write lock.
async fn live_by_app<'e, E>(executor: E, app_id: &str) -> anyhow::Result<Option<Operation>>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let row: Option<OperationRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {OPERATION_COLS} FROM app_migration \
         WHERE app_id = ?1 AND phase NOT IN ({TERMINAL_PHASES}) \
         ORDER BY created_at DESC, rowid DESC LIMIT 1"
    )))
    .bind(app_id)
    .fetch_optional(executor)
    .await?;
    row.map(OperationRow::into_operation).transpose()
}

/// The app's most recent operation, terminal or not (for a receipt).
pub async fn latest_by_app(pool: &SqlitePool, app_id: &str) -> anyhow::Result<Option<Operation>> {
    let row: Option<OperationRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {OPERATION_COLS} FROM app_migration \
         WHERE app_id = ?1 ORDER BY created_at DESC, rowid DESC LIMIT 1"
    )))
    .bind(app_id)
    .fetch_optional(pool)
    .await?;
    row.map(OperationRow::into_operation).transpose()
}

/// The admission marker every writer consults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Admission {
    Open,
    /// New mutations are refused. `operation_id` is the app's live lifecycle
    /// operation when one is admitted, else the latest migration journal row
    /// (absent only if a marker was set outside this module). The id is always
    /// a real row id from `app_lifecycle_op` or `app_migration`; it is never a
    /// value written into `migration_operation_id` by a non-migration caller.
    Fenced {
        operation_id: Option<String>,
    },
}

/// Read the durable marker. `Ok(None)` means the app does not exist.
pub async fn admission(pool: &SqlitePool, app_id: &str) -> anyhow::Result<Option<Admission>> {
    let marker: Option<(String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT migration_state, migration_operation_id, lifecycle_operation_id \
         FROM app WHERE id = ?1",
    )
    .bind(app_id)
    .fetch_optional(pool)
    .await?;
    let Some((state, marker_operation, lifecycle_operation)) = marker else {
        return Ok(None);
    };
    if let Some(operation_id) = lifecycle_operation {
        return Ok(Some(Admission::Fenced {
            operation_id: Some(operation_id),
        }));
    }
    if state == "none" {
        return Ok(Some(Admission::Open));
    }
    let operation_id = match marker_operation {
        Some(id) => Some(id),
        // Defensive fallback for a marker written outside this module.
        None => {
            sqlx::query_scalar(
                "SELECT operation_id FROM app_migration WHERE app_id = ?1 \
                 ORDER BY created_at DESC, rowid DESC LIMIT 1",
            )
            .bind(app_id)
            .fetch_optional(pool)
            .await?
        }
    };
    Ok(Some(Admission::Fenced { operation_id }))
}

/// Why a writer was refused.
#[derive(Debug, thiserror::Error)]
pub enum WriteDenied {
    #[error("app {0:?} does not exist")]
    UnknownApp(String),
    #[error("app {app_id:?} is being moved; mutations are refused until the operation ends")]
    Migrating {
        app_id: String,
        operation_id: Option<String>,
    },
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

impl From<sqlx::Error> for WriteDenied {
    fn from(err: sqlx::Error) -> Self {
        WriteDenied::Internal(err.into())
    }
}

/// The cheap admission check every short mutation calls before touching an
/// app. It is advisory: it reads the marker once and is not a lease, so a
/// fence committed immediately after the read admits that one write. Long
/// writes call [`acquire_write_lease`], whose insert and marker read are one
/// statement, or use a caller-side lock. Returns a typed refusal once a fence
/// is set.
pub async fn require_writable(pool: &SqlitePool, app_id: &str) -> Result<(), WriteDenied> {
    match admission(pool, app_id).await? {
        None => Err(WriteDenied::UnknownApp(app_id.to_string())),
        Some(Admission::Open) => Ok(()),
        Some(Admission::Fenced { operation_id }) => Err(WriteDenied::Migrating {
            app_id: app_id.to_string(),
            operation_id,
        }),
    }
}

/// An operation-scoped claim: only this instance and generation may transition
/// the journal row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claim {
    pub instance_id: String,
    pub generation: i64,
    pub expires_at: i64,
}

#[derive(Debug, thiserror::Error)]
pub enum ClaimError {
    #[error("operation {0:?} does not exist")]
    NotFound(String),
    #[error("operation is terminal ({phase}) and cannot be claimed")]
    Terminal { phase: Phase },
    #[error("operation is held by live instance {owner:?}")]
    Held { owner: String },
    #[error("operation is not owned by {instance_id:?}")]
    NotOwner { instance_id: String },
    #[error(
        "operation's owner lease expired at generation {generation}; \
         take it over with an explicit CAS"
    )]
    StaleOwner { generation: i64 },
    #[error("operation generation is {current}, not the expected {expected}")]
    StaleGeneration { current: i64, expected: i64 },
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

impl From<sqlx::Error> for ClaimError {
    fn from(err: sqlx::Error) -> Self {
        ClaimError::Internal(err.into())
    }
}

fn ttl_ms(ttl: Duration) -> i64 {
    i64::try_from(ttl.as_millis()).unwrap_or(i64::MAX)
}

fn classify_claim(op: &Operation, instance_id: &str, now: i64) -> ClaimError {
    if op.phase.is_terminal() {
        return ClaimError::Terminal { phase: op.phase };
    }
    match op.owner_instance_id.as_deref() {
        None => ClaimError::StaleOwner {
            generation: op.owner_generation,
        },
        Some(owner) if owner != instance_id => match op.owner_expires_at {
            Some(expires) if expires > now => ClaimError::Held {
                owner: owner.to_string(),
            },
            _ => ClaimError::StaleOwner {
                generation: op.owner_generation,
            },
        },
        Some(_) => ClaimError::NotOwner {
            instance_id: instance_id.to_string(),
        },
    }
}

/// Claim (or refresh) the operation for `instance_id`. A live foreign owner
/// refuses with [`ClaimError::Held`]; an expired one refuses with
/// [`ClaimError::StaleOwner`] and requires [`takeover`].
pub async fn claim(
    pool: &SqlitePool,
    operation_id: &str,
    instance_id: &str,
    ttl: Duration,
) -> Result<Claim, ClaimError> {
    let op = get(pool, operation_id)
        .await?
        .ok_or_else(|| ClaimError::NotFound(operation_id.to_string()))?;
    if op.phase.is_terminal() {
        return Err(ClaimError::Terminal { phase: op.phase });
    }
    let now = now_ms();
    let expires_at = now.saturating_add(ttl_ms(ttl));
    let owned = op.owner_instance_id.as_deref() == Some(instance_id);
    let update = if owned {
        sqlx::query(
            "UPDATE app_migration SET owner_heartbeat_at = ?1, owner_expires_at = ?2 \
             WHERE operation_id = ?3 AND owner_instance_id = ?4 AND owner_generation = ?5 \
             AND phase NOT IN ('completed', 'rolled_back', 'failed')",
        )
        .bind(now)
        .bind(expires_at)
        .bind(operation_id)
        .bind(instance_id)
        .bind(op.owner_generation)
        .execute(pool)
        .await?
    } else if op.owner_instance_id.is_none() {
        sqlx::query(
            "UPDATE app_migration SET owner_instance_id = ?1, owner_generation = 1, \
             owner_heartbeat_at = ?2, owner_expires_at = ?3 \
             WHERE operation_id = ?4 AND owner_instance_id IS NULL \
             AND phase NOT IN ('completed', 'rolled_back', 'failed')",
        )
        .bind(instance_id)
        .bind(now)
        .bind(expires_at)
        .bind(operation_id)
        .execute(pool)
        .await?
    } else {
        return Err(classify_claim(&op, instance_id, now));
    };
    if update.rows_affected() == 1 {
        return Ok(Claim {
            instance_id: instance_id.to_string(),
            generation: if owned { op.owner_generation } else { 1 },
            expires_at,
        });
    }
    // The row changed under the CAS. Classify the current state; no claim is
    // granted on a guess.
    let op = get(pool, operation_id)
        .await?
        .ok_or_else(|| ClaimError::NotFound(operation_id.to_string()))?;
    Err(classify_claim(&op, instance_id, now))
}

/// Replace an expired owner. `expected_generation` is the generation the caller
/// observed; a live owner or a bumped generation refuses. This never advances
/// a phase: the new owner must call [`transition`] itself.
pub async fn takeover(
    pool: &SqlitePool,
    operation_id: &str,
    instance_id: &str,
    expected_generation: i64,
    ttl: Duration,
) -> Result<Claim, ClaimError> {
    let op = get(pool, operation_id)
        .await?
        .ok_or_else(|| ClaimError::NotFound(operation_id.to_string()))?;
    if op.phase.is_terminal() {
        return Err(ClaimError::Terminal { phase: op.phase });
    }
    if op.owner_generation != expected_generation {
        return Err(ClaimError::StaleGeneration {
            current: op.owner_generation,
            expected: expected_generation,
        });
    }
    let now = now_ms();
    let expires_at = now.saturating_add(ttl_ms(ttl));
    let updated = sqlx::query(
        "UPDATE app_migration SET owner_instance_id = ?1, owner_generation = ?2, \
         owner_heartbeat_at = ?3, owner_expires_at = ?4 \
         WHERE operation_id = ?5 AND owner_generation = ?6 \
         AND phase NOT IN ('completed', 'rolled_back', 'failed') \
         AND (owner_instance_id IS NULL OR owner_expires_at <= ?3)",
    )
    .bind(instance_id)
    .bind(expected_generation + 1)
    .bind(now)
    .bind(expires_at)
    .bind(operation_id)
    .bind(expected_generation)
    .execute(pool)
    .await?;
    if updated.rows_affected() == 1 {
        return Ok(Claim {
            instance_id: instance_id.to_string(),
            generation: expected_generation + 1,
            expires_at,
        });
    }
    let op = get(pool, operation_id)
        .await?
        .ok_or_else(|| ClaimError::NotFound(operation_id.to_string()))?;
    if op.owner_generation != expected_generation {
        return Err(ClaimError::StaleGeneration {
            current: op.owner_generation,
            expected: expected_generation,
        });
    }
    Err(classify_claim(&op, instance_id, now))
}

/// Extend a live claim. An expired or foreign claim must not be refreshed
/// blindly.
pub async fn heartbeat(
    pool: &SqlitePool,
    operation_id: &str,
    claim: &Claim,
    ttl: Duration,
) -> Result<Claim, ClaimError> {
    let now = now_ms();
    let expires_at = now.saturating_add(ttl_ms(ttl));
    let updated = sqlx::query(
        "UPDATE app_migration SET owner_heartbeat_at = ?1, owner_expires_at = ?2 \
         WHERE operation_id = ?3 AND owner_instance_id = ?4 AND owner_generation = ?5 \
         AND phase NOT IN ('completed', 'rolled_back', 'failed') \
         AND owner_expires_at > ?1",
    )
    .bind(now)
    .bind(expires_at)
    .bind(operation_id)
    .bind(&claim.instance_id)
    .bind(claim.generation)
    .execute(pool)
    .await?;
    if updated.rows_affected() == 1 {
        return Ok(Claim {
            instance_id: claim.instance_id.clone(),
            generation: claim.generation,
            expires_at,
        });
    }
    let op = get(pool, operation_id)
        .await?
        .ok_or_else(|| ClaimError::NotFound(operation_id.to_string()))?;
    if op.phase.is_terminal() {
        return Err(ClaimError::Terminal { phase: op.phase });
    }
    if op.owner_instance_id.as_deref() != Some(claim.instance_id.as_str())
        || op.owner_generation != claim.generation
    {
        return Err(ClaimError::NotOwner {
            instance_id: claim.instance_id.clone(),
        });
    }
    Err(ClaimError::StaleOwner {
        generation: claim.generation,
    })
}

#[derive(Debug, thiserror::Error)]
pub enum TransitionError {
    #[error("operation {0:?} does not exist")]
    NotFound(String),
    #[error("operation is terminal ({phase})")]
    Terminal { phase: Phase },
    #[error("the claim does not own this operation")]
    NotOwner,
    #[error("the owner lease expired; take the operation over first")]
    LeaseExpired,
    #[error("the operation moved to {actual} while the caller expected {expected}")]
    PhaseMismatch { expected: Phase, actual: Phase },
    #[error("cannot move from {from} to {to}")]
    InvalidTransition { from: Phase, to: Phase },
    #[error("the fence can only be cleared from rolled_back or failed (phase {phase})")]
    FenceNotClearable { phase: Phase },
    #[error(
        "operation {operation_id:?} cannot reopen the native source: {detail}; {NATIVE_RESTORE_GATE}"
    )]
    NativeRestoreUnsafe {
        operation_id: String,
        detail: String,
    },
    #[error("the app fence now belongs to another operation or is already open")]
    FenceSuperseded,
    #[error("manifest digest must be 64 hex characters")]
    InvalidDigest,
    #[error("destination project is already {current:?}, not the requested {requested:?}")]
    DestinationMismatch { current: String, requested: String },
    #[error("expected route is already {current:?}, not the requested {requested:?}")]
    MoveHostMismatch { current: String, requested: String },
    #[error("import operation key is already {current:?}, not the requested {requested:?}")]
    ImportKeyMismatch { current: String, requested: String },
    #[error("the journal already holds a different import receipt")]
    ImportReceiptConflict,
    #[error("app {app_id:?} is held by lifecycle operation {operation_id:?}")]
    LifecycleHeld {
        app_id: String,
        operation_id: String,
    },
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

impl From<sqlx::Error> for TransitionError {
    fn from(err: sqlx::Error) -> Self {
        TransitionError::Internal(err.into())
    }
}

fn ensure_claim(op: &Operation, claim: &Claim, now: i64) -> Result<(), TransitionError> {
    if op.phase.is_terminal() {
        return Err(TransitionError::Terminal { phase: op.phase });
    }
    if op.owner_instance_id.as_deref() != Some(claim.instance_id.as_str())
        || op.owner_generation != claim.generation
    {
        return Err(TransitionError::NotOwner);
    }
    if op.owner_expires_at.is_none_or(|expires| expires <= now) {
        return Err(TransitionError::LeaseExpired);
    }
    Ok(())
}

/// Move the operation to `next`. The caller must hold a live claim; the update
/// is a compare-and-swap on owner, generation and the phase it read, so a
/// stale caller can never skip or repeat a step. `detail` is a short operator
/// string; it is also stored as `last_error` when `next` is `failed`.
pub async fn transition(
    pool: &SqlitePool,
    operation_id: &str,
    claim: &Claim,
    next: Phase,
    detail: Option<&str>,
) -> Result<Operation, TransitionError> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let op = fetch_operation(&mut *tx, operation_id)
        .await?
        .ok_or_else(|| TransitionError::NotFound(operation_id.to_string()))?;
    let now = now_ms();
    ensure_claim(&op, claim, now)?;
    if !op.phase.can_advance_to(next) {
        return Err(TransitionError::InvalidTransition {
            from: op.phase,
            to: next,
        });
    }
    let updated = sqlx::query(
        "UPDATE app_migration SET phase = ?1, updated_at = ?2, \
         last_error = CASE WHEN ?1 = 'failed' THEN ?3 ELSE last_error END, \
         destination_activated_at = \
           CASE WHEN ?1 = 'activated' THEN ?2 ELSE destination_activated_at END \
         WHERE operation_id = ?4 AND phase = ?5 AND owner_instance_id = ?6 \
         AND owner_generation = ?7 AND owner_expires_at > ?2",
    )
    .bind(next.as_str())
    .bind(now)
    .bind(detail)
    .bind(operation_id)
    .bind(op.phase.as_str())
    .bind(&claim.instance_id)
    .bind(claim.generation)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if updated != 1 {
        return Err(TransitionError::Internal(anyhow::anyhow!(
            "transition CAS lost for {operation_id}"
        )));
    }
    match next {
        Phase::Completed => {
            sqlx::query("UPDATE app SET migration_state = 'complete' WHERE id = ?1")
                .bind(&op.app_id)
                .execute(&mut *tx)
                .await?;
        }
        Phase::Failed if op.fence_epoch.is_some() => {
            // A failure before the fence leaves the source writable; one after
            // the fence keeps it fenced until an operator clears it.
            sqlx::query("UPDATE app SET migration_state = 'failed' WHERE id = ?1")
                .bind(&op.app_id)
                .execute(&mut *tx)
                .await?;
        }
        _ => {}
    }
    insert_event(&mut *tx, operation_id, next, now, detail).await?;
    tx.commit().await?;
    get(pool, operation_id)
        .await?
        .ok_or_else(|| TransitionError::NotFound(operation_id.to_string()))
}

/// Fail the operation with a short operator reason. Equivalent to
/// [`transition`] to [`Phase::Failed`], and terminal from then on.
pub async fn fail(
    pool: &SqlitePool,
    operation_id: &str,
    claim: &Claim,
    reason: &str,
) -> Result<Operation, TransitionError> {
    transition(pool, operation_id, claim, Phase::Failed, Some(reason)).await
}

/// Set the fence: `started` -> `fenced`, in one transaction that also flips
/// `app.migration_state` to `migrating`. New admission leases fail from this
/// commit; leases admitted earlier keep running and must drain.
pub async fn set_fence(
    pool: &SqlitePool,
    operation_id: &str,
    claim: &Claim,
) -> Result<Operation, TransitionError> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let op = fetch_operation(&mut *tx, operation_id)
        .await?
        .ok_or_else(|| TransitionError::NotFound(operation_id.to_string()))?;
    let now = now_ms();
    ensure_claim(&op, claim, now)?;
    if op.phase != Phase::Started {
        return Err(TransitionError::PhaseMismatch {
            expected: Phase::Started,
            actual: op.phase,
        });
    }
    let fence_epoch: i64 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(fence_epoch), 0) + 1 FROM app_migration WHERE app_id = ?1",
    )
    .bind(&op.app_id)
    .fetch_one(&mut *tx)
    .await?;
    let updated = sqlx::query(
        "UPDATE app_migration SET phase = 'fenced', fence_epoch = ?1, updated_at = ?2 \
         WHERE operation_id = ?3 AND phase = 'started' AND owner_instance_id = ?4 \
         AND owner_generation = ?5 AND owner_expires_at > ?2",
    )
    .bind(fence_epoch)
    .bind(now)
    .bind(operation_id)
    .bind(&claim.instance_id)
    .bind(claim.generation)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if updated != 1 {
        return Err(TransitionError::Internal(anyhow::anyhow!(
            "fence CAS lost for {operation_id}"
        )));
    }
    // A delete, rename or switch admitted before this fence owns the app until
    // its exact operation completes. Refuse inside the same immediate
    // transaction instead of fencing under it; the caller can resume the move
    // only after the lifecycle operation finishes.
    let lifecycle: Option<String> = sqlx::query_scalar(
        "SELECT lifecycle_operation_id FROM app WHERE id = ?1 AND lifecycle_operation_id IS NOT NULL",
    )
    .bind(&op.app_id)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(operation_id) = lifecycle {
        return Err(TransitionError::LifecycleHeld {
            app_id: op.app_id.clone(),
            operation_id,
        });
    }
    let marked = sqlx::query(
        "UPDATE app SET migration_state = 'migrating', migration_operation_id = ?1 \
         WHERE id = ?2 AND migration_state = 'none' AND lifecycle_operation_id IS NULL",
    )
    .bind(operation_id)
    .bind(&op.app_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if marked != 1 {
        return Err(TransitionError::Internal(anyhow::anyhow!(
            "app {} could not be fenced (missing or already marked)",
            op.app_id
        )));
    }
    insert_event(
        &mut *tx,
        operation_id,
        Phase::Fenced,
        now,
        Some("admission fence set"),
    )
    .await?;
    tx.commit().await?;
    get(pool, operation_id)
        .await?
        .ok_or_else(|| TransitionError::NotFound(operation_id.to_string()))
}

/// What an unfence/rollback must do before the native source may serve again
/// once the destination could have accepted writes (stack spec §7 step 8).
pub const NATIVE_RESTORE_GATE: &str = "fence and certify the destination, export \
    its current data and complete a verified reverse movement, or present a \
    durable interlocked Noite never-writable proof, before the native source \
    serves again; neither exists in this slice, so the source stays fenced";

/// Durable journal facts that the destination may already accept writes.
/// Checked by the fence clear/unfence CAS, never inferred from a `held` edge
/// state: Noite's deploy, migration and data APIs are not gated by `held`,
/// and no reads serialize with writes. A managed destination therefore fails
/// closed until Noite can issue a positive, durable never-writable barrier
/// proof (not present today).
pub fn destination_write_evidence(op: &Operation) -> Option<String> {
    if matches!(op.phase, Phase::Imported | Phase::Activated) {
        return Some(format!("the operation reached `{}`", op.phase));
    }
    if op.dest_project_id.is_some() {
        return Some(
            "the journal records a managed destination that may contain imported or \
             externally written data"
                .to_string(),
        );
    }
    if op.destination_write_uncertain_at.is_some() {
        return Some(
            "an import or activation may have been requested; a lost response could have \
             written the destination"
                .to_string(),
        );
    }
    if op.destination_activated_at.is_some() {
        return Some("the destination was recorded as activated".to_string());
    }
    if op.import_operation_key.is_some() || op.import_receipt_json.is_some() {
        return Some(
            "the journal records an import request or receipt; the destination may have \
             been written"
                .to_string(),
        );
    }
    None
}

/// The external-effect half of [`destination_write_evidence`], for rows that
/// predate the managed-destination and uncertainty checks.
async fn destination_write_effect_recorded<'c, E>(
    executor: E,
    operation_id: &str,
) -> Result<bool, sqlx::Error>
where
    E: sqlx::Executor<'c, Database = sqlx::Sqlite>,
{
    let found: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM app_migration_effect WHERE operation_id = ?1 \
         AND effect_key IN ('dest:create', 'import:requested', 'activation:performed', \
                            'activation:attempted') LIMIT 1",
    )
    .bind(operation_id)
    .fetch_optional(executor)
    .await?;
    Ok(found.is_some())
}

/// The full durable refusal reason, or `None` when the journal has no
/// destination-write evidence at all. This never contacts Noite: an empty
/// deployment list or a `held` state is not a never-writable proof.
pub async fn destination_write_evidence_db(
    pool: &SqlitePool,
    op: &Operation,
) -> Result<Option<String>, sqlx::Error> {
    if let Some(reason) = destination_write_evidence(op) {
        return Ok(Some(reason));
    }
    if destination_write_effect_recorded(pool, &op.operation_id).await? {
        return Ok(Some(
            "the journal recorded a destination write effect".to_string(),
        ));
    }
    Ok(None)
}

/// Clear the fence after a rollback or a failed operation. Only an explicit
/// operator decision does this; a terminal phase by itself never reopens
/// writers. `completed` keeps the source fenced (the destination is live).
pub async fn clear_fence(
    pool: &SqlitePool,
    operation_id: &str,
    claim: &Claim,
) -> Result<Operation, TransitionError> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let op = fetch_operation(&mut *tx, operation_id)
        .await?
        .ok_or_else(|| TransitionError::NotFound(operation_id.to_string()))?;
    let now = now_ms();
    if op.owner_instance_id.as_deref() != Some(claim.instance_id.as_str())
        || op.owner_generation != claim.generation
    {
        return Err(TransitionError::NotOwner);
    }
    if op.owner_expires_at.is_none_or(|expires| expires <= now) {
        return Err(TransitionError::LeaseExpired);
    }
    if !matches!(op.phase, Phase::RolledBack | Phase::Failed) {
        return Err(TransitionError::FenceNotClearable { phase: op.phase });
    }
    // The common clearance CAS refuses once the destination could have
    // accepted writes. This is checked on durable journal facts, not on the
    // current Noite edge state: `held` does not gate deploy/migration/data
    // APIs, so a held project is not proof of a read-only destination.
    if let Some(detail) = destination_write_evidence(&op) {
        return Err(TransitionError::NativeRestoreUnsafe {
            operation_id: operation_id.to_string(),
            detail,
        });
    }
    if destination_write_effect_recorded(&mut *tx, operation_id).await? {
        return Err(TransitionError::NativeRestoreUnsafe {
            operation_id: operation_id.to_string(),
            detail: "the journal recorded the activation effect".to_string(),
        });
    }
    let marker: (String, Option<String>) =
        sqlx::query_as("SELECT migration_state, migration_operation_id FROM app WHERE id = ?1")
            .bind(&op.app_id)
            .fetch_one(&mut *tx)
            .await?;
    if marker.0 == "none" {
        // Nothing is fenced: a terminal op clearing again is an idempotent
        // no-op, including when an unfenced live draft exists alongside it.
        tx.commit().await?;
        return get(pool, operation_id)
            .await?
            .ok_or_else(|| TransitionError::NotFound(operation_id.to_string()));
    }
    // One compare-and-swap on the exact operation that owns the marker. A
    // retried clear from an older operation fails here once a newer operation
    // has fenced the app, so it can never reopen admission. Another live op
    // that has not fenced yet does not block the clear (it cannot own the
    // marker until it fences).
    let cleared = sqlx::query(
        "UPDATE app SET migration_state = 'none', migration_operation_id = NULL \
         WHERE id = ?1 AND migration_state <> 'none' \
         AND migration_operation_id = ?2 \
         AND EXISTS (SELECT 1 FROM app_migration m WHERE m.operation_id = ?2 \
                     AND m.app_id = app.id AND m.phase IN ('rolled_back', 'failed')) \
         AND NOT EXISTS (SELECT 1 FROM app_migration other WHERE other.app_id = app.id \
                         AND other.phase NOT IN ('completed', 'rolled_back', 'failed') \
                         AND other.fence_epoch IS NOT NULL)",
    )
    .bind(&op.app_id)
    .bind(operation_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if cleared != 1 {
        return Err(TransitionError::FenceSuperseded);
    }
    insert_event(
        &mut *tx,
        operation_id,
        op.phase,
        now,
        Some("admission fence cleared"),
    )
    .await?;
    tx.commit().await?;
    get(pool, operation_id)
        .await?
        .ok_or_else(|| TransitionError::NotFound(operation_id.to_string()))
}

/// Why an operator unfence was refused. Each variant names the fact that
/// failed so the CLI can print an actionable sentence.
#[derive(Debug, thiserror::Error)]
pub enum UnfenceError {
    #[error("operation {0:?} does not exist")]
    NotFound(String),
    #[error("operation {operation_id:?} is {phase}; only a failed or rolled-back operation can be unfenced")]
    NotTerminal { operation_id: String, phase: Phase },
    #[error("operation {0:?} completed; the source stays fenced for good")]
    SourceMoved(String),
    #[error("app {app_id:?} is not fenced")]
    NotFenced { app_id: String },
    #[error("app {app_id:?} is fenced by operation {operation_id:?}, not this one")]
    FencedByAnother {
        app_id: String,
        operation_id: String,
    },
    #[error("app {app_id:?} still has live operation {operation_id:?} holding a fence")]
    OtherOperationLive {
        app_id: String,
        operation_id: String,
    },
    #[error("app {app_id:?} still has {count} live write lease(s); wait for the drain")]
    LeasesActive { app_id: String, count: u64 },
    #[error(
        "app {app_id:?} cannot unfence operation {operation_id:?}: {detail}; {NATIVE_RESTORE_GATE}"
    )]
    DestinationMayHaveWrites {
        app_id: String,
        operation_id: String,
        detail: String,
    },
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

impl From<sqlx::Error> for UnfenceError {
    fn from(err: sqlx::Error) -> Self {
        UnfenceError::Internal(err.into())
    }
}

/// Operator recovery for a fence that outlived its operation. An export can
/// fail after [`set_fence`] (stop timeout, undrained lease, store error
/// mid-copy) and leave the app fenced with no live claim to clear it, so a
/// terminal operation may be unfenced explicitly and durably:
///
/// - the phase must be `failed` or `rolled_back` (`completed` keeps the
///   source fenced; an active operation must use [`clear_fence`] under its
///   own claim, which this path never bypasses);
/// - the journal must hold no evidence that the destination could have
///   accepted writes (an activation attempt, an activation marker, an
///   `activated` phase or the activation effect). Noite's deploy, migration
///   and data APIs are not gated by `held`, so a held project is not proof
///   of a read-only destination;
/// - the durable marker must name this operation, no other operation may
///   hold a live fence, and the admission lease table must be drained;
/// - an uncompleted stop request is abandoned in the same transaction, so
///   the serving process never wakes the app for a stop that no longer
///   belongs to a migration.
///
/// Records a journal event on the operation; idempotent only in the sense
/// that a second call after success reports [`UnfenceError::NotFenced`].
pub async fn unfence_terminal(
    pool: &SqlitePool,
    operation_id: &str,
) -> Result<Operation, UnfenceError> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let op = fetch_operation(&mut *tx, operation_id)
        .await?
        .ok_or_else(|| UnfenceError::NotFound(operation_id.to_string()))?;
    match op.phase {
        Phase::Failed | Phase::RolledBack => {}
        Phase::Completed => return Err(UnfenceError::SourceMoved(operation_id.to_string())),
        phase => {
            return Err(UnfenceError::NotTerminal {
                operation_id: operation_id.to_string(),
                phase,
            })
        }
    }
    let evidence = match destination_write_evidence(&op) {
        Some(detail) => Some(detail),
        None => destination_write_effect_recorded(&mut *tx, operation_id)
            .await?
            .then(|| "the journal recorded the activation effect".to_string()),
    };
    if let Some(detail) = evidence {
        return Err(UnfenceError::DestinationMayHaveWrites {
            app_id: op.app_id.clone(),
            operation_id: operation_id.to_string(),
            detail,
        });
    }
    let marker: (String, Option<String>) =
        sqlx::query_as("SELECT migration_state, migration_operation_id FROM app WHERE id = ?1")
            .bind(&op.app_id)
            .fetch_one(&mut *tx)
            .await?;
    if marker.0 == "none" {
        return Err(UnfenceError::NotFenced {
            app_id: op.app_id.clone(),
        });
    }
    if marker.0 == "complete" {
        return Err(UnfenceError::SourceMoved(operation_id.to_string()));
    }
    match marker.1.as_deref() {
        Some(owner) if owner == operation_id => {}
        Some(owner) => {
            return Err(UnfenceError::FencedByAnother {
                app_id: op.app_id.clone(),
                operation_id: owner.to_string(),
            })
        }
        None => {
            return Err(UnfenceError::NotFenced {
                app_id: op.app_id.clone(),
            })
        }
    }
    let other: Option<String> = sqlx::query_scalar(
        "SELECT operation_id FROM app_migration WHERE app_id = ?1 AND operation_id <> ?2 \
         AND phase NOT IN ('completed', 'rolled_back', 'failed') \
         AND fence_epoch IS NOT NULL LIMIT 1",
    )
    .bind(&op.app_id)
    .bind(operation_id)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(other) = other {
        return Err(UnfenceError::OtherOperationLive {
            app_id: op.app_id.clone(),
            operation_id: other,
        });
    }
    let now = now_ms();
    let (count,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM app_write_lease WHERE app_id = ?1 AND expires_at > ?2",
    )
    .bind(&op.app_id)
    .bind(now)
    .fetch_one(&mut *tx)
    .await?;
    if count > 0 {
        return Err(UnfenceError::LeasesActive {
            app_id: op.app_id.clone(),
            count: count.max(0) as u64,
        });
    }
    // Abandon a stop request that never got a result: the operation is
    // terminal, so `complete_stop` can never write one, and the serving
    // process must never wake the app again for this operation.
    sqlx::query(
        "UPDATE app_migration SET stop_completed_at = ?1, stop_exit_code = NULL, \
         stop_detail = 'stop request abandoned: operation unfenced by an operator', \
         updated_at = ?1 WHERE operation_id = ?2 AND stop_requested_at IS NOT NULL \
         AND stop_completed_at IS NULL",
    )
    .bind(now)
    .bind(operation_id)
    .execute(&mut *tx)
    .await?;
    let cleared = sqlx::query(
        "UPDATE app SET migration_state = 'none', migration_operation_id = NULL \
         WHERE id = ?1 AND migration_state NOT IN ('none', 'complete') \
         AND migration_operation_id = ?2",
    )
    .bind(&op.app_id)
    .bind(operation_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if cleared != 1 {
        // The marker moved between the read and the CAS (another operation
        // fenced the app, or an operator already cleared it).
        return Err(UnfenceError::NotFenced {
            app_id: op.app_id.clone(),
        });
    }
    insert_event(
        &mut *tx,
        operation_id,
        op.phase,
        now,
        Some("admission fence cleared by operator unfence of a terminal operation"),
    )
    .await?;
    tx.commit().await?;
    get(pool, operation_id)
        .await?
        .ok_or_else(|| UnfenceError::NotFound(operation_id.to_string()))
}

/// Give up this instance's claim without a takeover: the operation becomes
/// unowned (its generation stays, so a later [`claim`] reports
/// [`ClaimError::StaleOwner`] and an explicit [`takeover`] can proceed). The
/// export CLI calls this when it stops driving an operation, so an operator
/// does not have to wait out the claim TTL before a rollback.
pub async fn release_claim(
    pool: &SqlitePool,
    operation_id: &str,
    claim: &Claim,
) -> anyhow::Result<bool> {
    let updated = sqlx::query(
        "UPDATE app_migration SET owner_instance_id = NULL, owner_heartbeat_at = NULL, \
         owner_expires_at = NULL WHERE operation_id = ?1 AND owner_instance_id = ?2 \
         AND owner_generation = ?3",
    )
    .bind(operation_id)
    .bind(&claim.instance_id)
    .bind(claim.generation)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(updated == 1)
}

/// Why an exported abort was refused.
#[derive(Debug, thiserror::Error)]
pub enum RollbackError {
    #[error("operation {0:?} does not exist")]
    NotFound(String),
    #[error("operation {0:?} completed; the source was moved and cannot roll back")]
    SourceMoved(String),
    #[error("operation {operation_id:?} is {phase}; only an exported operation can roll back")]
    NotExported { operation_id: String, phase: Phase },
    #[error("app {app_id:?} is fenced by operation {operation_id:?}, not this one")]
    FencedByAnother {
        app_id: String,
        operation_id: String,
    },
    #[error(
        "operation {operation_id:?} is a move operation ({slug}); use \
         `outer admin app move {slug} --rollback --operation {operation_id}` instead"
    )]
    MoveOwned { operation_id: String, slug: String },
    #[error(
        "operation {0:?} is still owned by a live process; release it or retry after its lease expires"
    )]
    OperationLive(String),
    #[error("app {app_id:?} still has {count} live write lease(s); wait for the drain")]
    LeasesActive { app_id: String, count: u64 },
    #[error(transparent)]
    Claim(#[from] ClaimError),
    #[error(transparent)]
    Transition(#[from] TransitionError),
    #[error(transparent)]
    Unfence(#[from] UnfenceError),
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

impl From<sqlx::Error> for RollbackError {
    fn from(err: sqlx::Error) -> Self {
        RollbackError::Internal(err.into())
    }
}

/// Abort a **pure** successful export: `exported -> rolled_back`, then clear
/// the fence so the source serves again. This is the shipped way back from a
/// certified artifact that will not be imported. A move-owned operation (any
/// recorded destination, import key or receipt) is refused with
/// [`RollbackError::MoveOwned`]; it must go through the move command's
/// fail-closed rollback. `completed` stays fenced for good and is refused.
///
/// The transition stays the journal's one-step machine. The caller's own
/// claim is used when free; an expired owner is replaced by the explicit
/// [`takeover`] CAS (which never advances a phase). The fence clear is the
/// same marker CAS [`clear_fence`] uses, under that live claim, with its
/// event. Retrying after a crash between the two steps finds the operation
/// `rolled_back` and finishes the clear through [`unfence_terminal`].
pub async fn rollback_exported(
    pool: &SqlitePool,
    operation_id: &str,
    instance_id: &str,
) -> Result<Operation, RollbackError> {
    const TTL: Duration = Duration::from_secs(60);
    let op = get(pool, operation_id)
        .await?
        .ok_or_else(|| RollbackError::NotFound(operation_id.to_string()))?;
    // This convenience command only aborts a pure export. A move-owned row
    // can carry a destination, import key or receipt; aborting it here would
    // bypass the destination guard. Send it to the move command, whose
    // rollback applies the fail-closed check.
    if op.dest_project_id.is_some()
        || op.import_operation_key.is_some()
        || op.import_receipt_json.is_some()
    {
        return Err(RollbackError::MoveOwned {
            operation_id: operation_id.to_string(),
            slug: op.slug.clone(),
        });
    }
    match op.phase {
        Phase::Completed => return Err(RollbackError::SourceMoved(operation_id.to_string())),
        Phase::RolledBack => {
            // A retry after a crash between the transition and the clear:
            // finish the clear (idempotent when the marker is already open).
            return match unfence_terminal(pool, operation_id).await {
                Ok(op) => Ok(op),
                Err(UnfenceError::NotFenced { .. }) => get(pool, operation_id)
                    .await?
                    .ok_or_else(|| RollbackError::NotFound(operation_id.to_string())),
                Err(error) => Err(error.into()),
            };
        }
        Phase::Exported => {}
        phase => {
            return Err(RollbackError::NotExported {
                operation_id: operation_id.to_string(),
                phase,
            })
        }
    }
    let marker: (String, Option<String>) =
        sqlx::query_as("SELECT migration_state, migration_operation_id FROM app WHERE id = ?1")
            .bind(&op.app_id)
            .fetch_optional(pool)
            .await?
            .ok_or_else(|| RollbackError::NotFound(operation_id.to_string()))?;
    if marker.0 == "complete" {
        return Err(RollbackError::SourceMoved(operation_id.to_string()));
    }
    if marker.0 != "none" && marker.1.as_deref() != Some(operation_id) {
        return Err(RollbackError::FencedByAnother {
            app_id: op.app_id.clone(),
            operation_id: marker.1.unwrap_or_default(),
        });
    }
    let count = active_lease_count(pool, &op.app_id).await?;
    if count > 0 {
        return Err(RollbackError::LeasesActive {
            app_id: op.app_id.clone(),
            count,
        });
    }
    let claim = match claim(pool, operation_id, instance_id, TTL).await {
        Ok(claim) => claim,
        // The export process released its claim, or died before it expired:
        // take it over explicitly and then use the normal one-step machine.
        Err(ClaimError::StaleOwner { generation }) => {
            takeover(pool, operation_id, instance_id, generation, TTL).await?
        }
        Err(ClaimError::Held { .. }) => {
            return Err(RollbackError::OperationLive(operation_id.to_string()))
        }
        Err(error) => return Err(error.into()),
    };
    transition(
        pool,
        operation_id,
        &claim,
        Phase::RolledBack,
        Some("exported artifact abandoned by the operator; the source serves again"),
    )
    .await?;
    // The fence clear is the same CAS and event as a normal rollback clear;
    // the claim is live and the phase is now terminal-but-owned.
    let cleared = clear_fence(pool, operation_id, &claim).await?;
    Ok(cleared)
}

/// Record the staged manifest digest (64 hex characters, typically SHA-256)
/// before the operation imports it. Refused on terminal rows.
pub async fn set_manifest_digest(
    pool: &SqlitePool,
    operation_id: &str,
    claim: &Claim,
    digest: &str,
) -> Result<Operation, TransitionError> {
    if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(TransitionError::InvalidDigest);
    }
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let op = fetch_operation(&mut *tx, operation_id)
        .await?
        .ok_or_else(|| TransitionError::NotFound(operation_id.to_string()))?;
    let now = now_ms();
    ensure_claim(&op, claim, now)?;
    let updated = sqlx::query(
        "UPDATE app_migration SET manifest_digest = ?1, updated_at = ?2 \
         WHERE operation_id = ?3 AND owner_instance_id = ?4 AND owner_generation = ?5 \
         AND phase NOT IN ('completed', 'rolled_back', 'failed') \
         AND owner_expires_at > ?2",
    )
    .bind(digest)
    .bind(now)
    .bind(operation_id)
    .bind(&claim.instance_id)
    .bind(claim.generation)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if updated != 1 {
        return Err(TransitionError::Internal(anyhow::anyhow!(
            "manifest digest CAS lost for {operation_id}"
        )));
    }
    tx.commit().await?;
    get(pool, operation_id)
        .await?
        .ok_or_else(|| TransitionError::NotFound(operation_id.to_string()))
}

/// Ask the serving process (the only owner of a fleet child) to stop this
/// app's source with Cello's Preserve drain. Idempotent: a second request
/// leaves the first timestamp alone. Refused unless the operation is
/// `fenced` and this claim is still live.
pub async fn request_stop(
    pool: &SqlitePool,
    operation_id: &str,
    claim: &Claim,
) -> Result<Operation, TransitionError> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let op = fetch_operation(&mut *tx, operation_id)
        .await?
        .ok_or_else(|| TransitionError::NotFound(operation_id.to_string()))?;
    let now = now_ms();
    ensure_claim(&op, claim, now)?;
    if op.phase != Phase::Fenced {
        return Err(TransitionError::PhaseMismatch {
            expected: Phase::Fenced,
            actual: op.phase,
        });
    }
    if op.stop_requested_at.is_none() {
        let updated = sqlx::query(
            "UPDATE app_migration SET stop_requested_at = ?1, updated_at = ?1 \
             WHERE operation_id = ?2 AND phase = 'fenced' \
             AND stop_requested_at IS NULL AND stop_completed_at IS NULL \
             AND owner_instance_id = ?3 AND owner_generation = ?4 \
             AND owner_expires_at > ?1",
        )
        .bind(now)
        .bind(operation_id)
        .bind(&claim.instance_id)
        .bind(claim.generation)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if updated != 1 {
            return Err(TransitionError::Internal(anyhow::anyhow!(
                "stop request CAS lost for {operation_id}"
            )));
        }
        insert_event(
            &mut *tx,
            operation_id,
            Phase::Fenced,
            now,
            Some("fleet Preserve stop requested"),
        )
        .await?;
    }
    tx.commit().await?;
    get(pool, operation_id)
        .await?
        .ok_or_else(|| TransitionError::NotFound(operation_id.to_string()))
}

/// One source stop the serving process must perform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingStop {
    pub operation_id: String,
    pub app_id: String,
    pub slug: String,
}

/// Every fenced operation that asked for a Preserve stop and has not
/// received its result yet. The serving process polls this; it never
/// transitions the journal row.
pub async fn pending_stops(pool: &SqlitePool) -> anyhow::Result<Vec<PendingStop>> {
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT operation_id, app_id, slug FROM app_migration \
         WHERE phase = 'fenced' AND stop_requested_at IS NOT NULL \
         AND stop_completed_at IS NULL ORDER BY stop_requested_at LIMIT 16",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(operation_id, app_id, slug)| PendingStop {
            operation_id,
            app_id,
            slug,
        })
        .collect())
}

/// The fenced operation that asked this instance to stop `app_id`'s source,
/// if any. This is the stop executor's wake permit: a fenced app is never
/// woken for traffic, only to answer the journal's own stop request.
pub async fn pending_stop_for(
    pool: &SqlitePool,
    app_id: &str,
) -> anyhow::Result<Option<PendingStop>> {
    let row: Option<(String, String, String)> = sqlx::query_as(
        "SELECT operation_id, app_id, slug FROM app_migration \
         WHERE app_id = ?1 AND phase = 'fenced' AND stop_requested_at IS NOT NULL \
         AND stop_completed_at IS NULL ORDER BY stop_requested_at LIMIT 1",
    )
    .bind(app_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(operation_id, app_id, slug)| PendingStop {
        operation_id,
        app_id,
        slug,
    }))
}

/// Record the source stop's outcome. Only the serving process calls this:
/// it is the fleet child's owner. It never advances the phase and only
/// writes a request that is still `fenced`, so a `failed`/`rolled_back` row
/// is left alone. Returns whether the result was written.
pub async fn complete_stop(
    pool: &SqlitePool,
    operation_id: &str,
    exit_code: Option<i32>,
    detail: &str,
) -> anyhow::Result<bool> {
    let detail: String = detail.chars().take(300).collect();
    let now = now_ms();
    let updated = sqlx::query(
        "UPDATE app_migration SET stop_exit_code = ?1, stop_detail = ?2, \
         stop_completed_at = ?3, updated_at = ?3 \
         WHERE operation_id = ?4 AND phase = 'fenced' \
         AND stop_requested_at IS NOT NULL AND stop_completed_at IS NULL",
    )
    .bind(exit_code.map(i64::from))
    .bind(&detail)
    .bind(now)
    .bind(operation_id)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(updated == 1)
}

/// Record the certified artifact receipt. `receipt_json` is the exact
/// `ExportReceipt` a Noite importer consumes; it is bounded and never
/// carries a credential. Refused on terminal rows or without the owner.
pub async fn set_receipt(
    pool: &SqlitePool,
    operation_id: &str,
    claim: &Claim,
    manifest_size: i64,
    receipt_json: &str,
) -> Result<Operation, TransitionError> {
    if manifest_size <= 0 {
        return Err(TransitionError::Internal(anyhow::anyhow!(
            "manifest size must be positive"
        )));
    }
    if receipt_json.is_empty() || receipt_json.len() > 1024 * 1024 {
        return Err(TransitionError::Internal(anyhow::anyhow!(
            "receipt must be 1..=1 MiB"
        )));
    }
    // It must parse as a JSON object; a receipt is an authenticated document,
    // never free text.
    match serde_json::from_str::<Value>(receipt_json) {
        Ok(Value::Object(_)) => {}
        _ => {
            return Err(TransitionError::Internal(anyhow::anyhow!(
                "receipt is not a JSON object"
            )))
        }
    }
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let op = fetch_operation(&mut *tx, operation_id)
        .await?
        .ok_or_else(|| TransitionError::NotFound(operation_id.to_string()))?;
    let now = now_ms();
    ensure_claim(&op, claim, now)?;
    let updated = sqlx::query(
        "UPDATE app_migration SET manifest_size = ?1, receipt_json = ?2, updated_at = ?3 \
         WHERE operation_id = ?4 AND owner_instance_id = ?5 AND owner_generation = ?6 \
         AND phase NOT IN ('completed', 'rolled_back', 'failed') \
         AND owner_expires_at > ?3",
    )
    .bind(manifest_size)
    .bind(receipt_json)
    .bind(now)
    .bind(operation_id)
    .bind(&claim.instance_id)
    .bind(claim.generation)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if updated != 1 {
        return Err(TransitionError::Internal(anyhow::anyhow!(
            "receipt CAS lost for {operation_id}"
        )));
    }
    tx.commit().await?;
    get(pool, operation_id)
        .await?
        .ok_or_else(|| TransitionError::NotFound(operation_id.to_string()))
}

fn valid_journal_text(value: &str, max: usize) -> bool {
    !value.is_empty() && value.len() <= max && !value.chars().any(|ch| ch.is_control())
}

/// Record the destination project once. A resume may repeat the same id (and
/// a later `created = true` upgrades an earlier adoption marker), but it can
/// never point the operation at a second project.
pub async fn set_destination(
    pool: &SqlitePool,
    operation_id: &str,
    claim: &Claim,
    dest_project_id: &str,
    created: bool,
) -> Result<Operation, TransitionError> {
    if !valid_journal_text(dest_project_id, 128) {
        return Err(TransitionError::Internal(anyhow::anyhow!(
            "destination project id must be 1..=128 printable bytes"
        )));
    }
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let op = fetch_operation(&mut *tx, operation_id)
        .await?
        .ok_or_else(|| TransitionError::NotFound(operation_id.to_string()))?;
    let now = now_ms();
    ensure_claim(&op, claim, now)?;
    if let Some(current) = op.dest_project_id.as_deref() {
        if current != dest_project_id {
            return Err(TransitionError::DestinationMismatch {
                current: current.to_string(),
                requested: dest_project_id.to_string(),
            });
        }
    }
    let updated = sqlx::query(
        "UPDATE app_migration SET dest_project_id = ?1, \
         dest_created = MAX(dest_created, ?2), updated_at = ?3 \
         WHERE operation_id = ?4 AND owner_instance_id = ?5 AND owner_generation = ?6 \
         AND phase NOT IN ('completed', 'rolled_back', 'failed') AND owner_expires_at > ?3",
    )
    .bind(dest_project_id)
    .bind(i64::from(created))
    .bind(now)
    .bind(operation_id)
    .bind(&claim.instance_id)
    .bind(claim.generation)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if updated != 1 {
        return Err(TransitionError::Internal(anyhow::anyhow!(
            "destination CAS lost for {operation_id}"
        )));
    }
    tx.commit().await?;
    get(pool, operation_id)
        .await?
        .ok_or_else(|| TransitionError::NotFound(operation_id.to_string()))
}

/// Record the expected public host once, so a resume verifies the same route
/// that was journaled before activation.
pub async fn set_move_host(
    pool: &SqlitePool,
    operation_id: &str,
    claim: &Claim,
    host: &str,
) -> Result<Operation, TransitionError> {
    if !valid_journal_text(host, 253) {
        return Err(TransitionError::Internal(anyhow::anyhow!(
            "expected route host must be 1..=253 printable bytes"
        )));
    }
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let op = fetch_operation(&mut *tx, operation_id)
        .await?
        .ok_or_else(|| TransitionError::NotFound(operation_id.to_string()))?;
    let now = now_ms();
    ensure_claim(&op, claim, now)?;
    if let Some(current) = op.move_host.as_deref() {
        if current != host {
            return Err(TransitionError::MoveHostMismatch {
                current: current.to_string(),
                requested: host.to_string(),
            });
        }
    }
    let updated = sqlx::query(
        "UPDATE app_migration SET move_host = ?1, updated_at = ?2 \
         WHERE operation_id = ?3 AND owner_instance_id = ?4 AND owner_generation = ?5 \
         AND phase NOT IN ('completed', 'rolled_back', 'failed') AND owner_expires_at > ?2",
    )
    .bind(host)
    .bind(now)
    .bind(operation_id)
    .bind(&claim.instance_id)
    .bind(claim.generation)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if updated != 1 {
        return Err(TransitionError::Internal(anyhow::anyhow!(
            "move host CAS lost for {operation_id}"
        )));
    }
    tx.commit().await?;
    get(pool, operation_id)
        .await?
        .ok_or_else(|| TransitionError::NotFound(operation_id.to_string()))
}

/// Record the one stable import key. A resume with another key is refused
/// instead of silently importing the same source twice.
pub async fn set_import_key(
    pool: &SqlitePool,
    operation_id: &str,
    claim: &Claim,
    key: &str,
) -> Result<Operation, TransitionError> {
    if !valid_journal_text(key, 128) {
        return Err(TransitionError::Internal(anyhow::anyhow!(
            "import operation key must be 1..=128 printable bytes"
        )));
    }
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let op = fetch_operation(&mut *tx, operation_id)
        .await?
        .ok_or_else(|| TransitionError::NotFound(operation_id.to_string()))?;
    let now = now_ms();
    ensure_claim(&op, claim, now)?;
    if let Some(current) = op.import_operation_key.as_deref() {
        if current != key {
            return Err(TransitionError::ImportKeyMismatch {
                current: current.to_string(),
                requested: key.to_string(),
            });
        }
    }
    let updated = sqlx::query(
        "UPDATE app_migration SET import_operation_key = ?1, updated_at = ?2 \
         WHERE operation_id = ?3 AND owner_instance_id = ?4 AND owner_generation = ?5 \
         AND phase NOT IN ('completed', 'rolled_back', 'failed') AND owner_expires_at > ?2",
    )
    .bind(key)
    .bind(now)
    .bind(operation_id)
    .bind(&claim.instance_id)
    .bind(claim.generation)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if updated != 1 {
        return Err(TransitionError::Internal(anyhow::anyhow!(
            "import key CAS lost for {operation_id}"
        )));
    }
    tx.commit().await?;
    get(pool, operation_id)
        .await?
        .ok_or_else(|| TransitionError::NotFound(operation_id.to_string()))
}

/// Record the verified `ImportReceipt` JSON. The same receipt may be written
/// again on a replay; a different one is never accepted on the same
/// operation, because it would silently move the destination identity.
pub async fn set_import_receipt(
    pool: &SqlitePool,
    operation_id: &str,
    claim: &Claim,
    receipt_json: &str,
) -> Result<Operation, TransitionError> {
    if receipt_json.is_empty() || receipt_json.len() > 1024 * 1024 {
        return Err(TransitionError::Internal(anyhow::anyhow!(
            "import receipt must be 1..=1 MiB"
        )));
    }
    if !matches!(
        serde_json::from_str::<Value>(receipt_json),
        Ok(Value::Object(_))
    ) {
        return Err(TransitionError::Internal(anyhow::anyhow!(
            "import receipt is not a JSON object"
        )));
    }
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let op = fetch_operation(&mut *tx, operation_id)
        .await?
        .ok_or_else(|| TransitionError::NotFound(operation_id.to_string()))?;
    let now = now_ms();
    ensure_claim(&op, claim, now)?;
    if let Some(current) = op.import_receipt_json.as_deref() {
        if current != receipt_json {
            return Err(TransitionError::ImportReceiptConflict);
        }
    }
    let updated = sqlx::query(
        "UPDATE app_migration SET import_receipt_json = ?1, updated_at = ?2 \
         WHERE operation_id = ?3 AND owner_instance_id = ?4 AND owner_generation = ?5 \
         AND phase NOT IN ('completed', 'rolled_back', 'failed') AND owner_expires_at > ?2",
    )
    .bind(receipt_json)
    .bind(now)
    .bind(operation_id)
    .bind(&claim.instance_id)
    .bind(claim.generation)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if updated != 1 {
        return Err(TransitionError::Internal(anyhow::anyhow!(
            "import receipt CAS lost for {operation_id}"
        )));
    }
    tx.commit().await?;
    get(pool, operation_id)
        .await?
        .ok_or_else(|| TransitionError::NotFound(operation_id.to_string()))
}

/// Persist write uncertainty **before** the first potentially mutating remote
/// operation: the import request (phase `exported`) and the activation
/// `PUT .../state active` (phase `imported`). The write is committed in its
/// own transaction, so a lost response, a timeout or a killed process leaves
/// the uncertainty durable instead of looking like a destination that was
/// never written. A failure here must abort before the remote request.
pub async fn mark_destination_write_uncertain(
    pool: &SqlitePool,
    operation_id: &str,
    claim: &Claim,
) -> Result<Operation, TransitionError> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let op = fetch_operation(&mut *tx, operation_id)
        .await?
        .ok_or_else(|| TransitionError::NotFound(operation_id.to_string()))?;
    let now = now_ms();
    ensure_claim(&op, claim, now)?;
    if !matches!(
        op.phase,
        Phase::Exported | Phase::Imported | Phase::Activated
    ) {
        return Err(TransitionError::PhaseMismatch {
            expected: Phase::Exported,
            actual: op.phase,
        });
    }
    let updated = sqlx::query(
        "UPDATE app_migration SET destination_write_uncertain_at = \
         COALESCE(destination_write_uncertain_at, ?1), updated_at = ?1 \
         WHERE operation_id = ?2 AND owner_instance_id = ?3 AND owner_generation = ?4 \
         AND phase NOT IN ('completed', 'rolled_back', 'failed') AND owner_expires_at > ?1",
    )
    .bind(now)
    .bind(operation_id)
    .bind(&claim.instance_id)
    .bind(claim.generation)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if updated != 1 {
        return Err(TransitionError::Internal(anyhow::anyhow!(
            "destination write-uncertainty marker CAS lost for {operation_id}"
        )));
    }
    tx.commit().await?;
    get(pool, operation_id)
        .await?
        .ok_or_else(|| TransitionError::NotFound(operation_id.to_string()))
}

/// Persist write uncertainty on a row without a live claim. No phase
/// changes; this only makes the fact durable before a later unfence can
/// consult it.
pub async fn mark_destination_write_uncertain_terminal(
    pool: &SqlitePool,
    operation_id: &str,
) -> Result<(), sqlx::Error> {
    let now = now_ms();
    sqlx::query(
        "UPDATE app_migration SET destination_write_uncertain_at = \
         COALESCE(destination_write_uncertain_at, ?1) WHERE operation_id = ?2",
    )
    .bind(now)
    .bind(operation_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Record that the destination was actually activated, while the operation is
/// still `imported`. This is the durable fact rollback consults: a crash or a
/// failed verification after activation must never let a later rollback
/// delete the destination's data. The `activated` transition writes the same
/// column again; this only needs to be first. [`mark_destination_write_uncertain`]
/// must already have been committed before the activation request.
pub async fn mark_destination_activated(
    pool: &SqlitePool,
    operation_id: &str,
    claim: &Claim,
) -> Result<Operation, TransitionError> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let op = fetch_operation(&mut *tx, operation_id)
        .await?
        .ok_or_else(|| TransitionError::NotFound(operation_id.to_string()))?;
    let now = now_ms();
    ensure_claim(&op, claim, now)?;
    if !matches!(op.phase, Phase::Imported | Phase::Activated) {
        return Err(TransitionError::PhaseMismatch {
            expected: Phase::Imported,
            actual: op.phase,
        });
    }
    let updated = sqlx::query(
        "UPDATE app_migration SET destination_activated_at = \
         COALESCE(destination_activated_at, ?1), updated_at = ?1 \
         WHERE operation_id = ?2 AND owner_instance_id = ?3 AND owner_generation = ?4 \
         AND phase NOT IN ('completed', 'rolled_back', 'failed') AND owner_expires_at > ?1",
    )
    .bind(now)
    .bind(operation_id)
    .bind(&claim.instance_id)
    .bind(claim.generation)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if updated != 1 {
        return Err(TransitionError::Internal(anyhow::anyhow!(
            "activation marker CAS lost for {operation_id}"
        )));
    }
    tx.commit().await?;
    get(pool, operation_id)
        .await?
        .ok_or_else(|| TransitionError::NotFound(operation_id.to_string()))
}

/// Persist the activation marker on a terminal row. Only called after the
/// destination itself was observed `active`, so the journal records a fact
/// that already happened; it never advances a phase. This is what makes a
/// repeated rollback safe after a crash before the marker was written.
pub async fn mark_destination_activated_terminal(
    pool: &SqlitePool,
    operation_id: &str,
) -> Result<(), sqlx::Error> {
    let now = now_ms();
    sqlx::query(
        "UPDATE app_migration SET destination_activated_at = \
         COALESCE(destination_activated_at, ?1) WHERE operation_id = ?2",
    )
    .bind(now)
    .bind(operation_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// One external effect, recorded at most once per operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffectOutcome {
    Recorded,
    AlreadyRecorded,
}

/// Why an effect read/write was refused.
#[derive(Debug, thiserror::Error)]
pub enum EffectError {
    #[error("operation {0:?} does not exist")]
    NotFound(String),
    #[error("operation is terminal ({phase})")]
    Terminal { phase: Phase },
    #[error("the claim does not own this operation")]
    NotOwner,
    #[error("the owner lease expired; take the operation over first")]
    LeaseExpired,
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

impl From<sqlx::Error> for EffectError {
    fn from(err: sqlx::Error) -> Self {
        EffectError::Internal(err.into())
    }
}

fn ensure_effect_claim(op: &Operation, claim: &Claim, now: i64) -> Result<(), EffectError> {
    if op.phase.is_terminal() {
        return Err(EffectError::Terminal { phase: op.phase });
    }
    if op.owner_instance_id.as_deref() != Some(claim.instance_id.as_str())
        || op.owner_generation != claim.generation
    {
        return Err(EffectError::NotOwner);
    }
    if op.owner_expires_at.is_none_or(|expires| expires <= now) {
        return Err(EffectError::LeaseExpired);
    }
    Ok(())
}

/// Record an external effect before or after performing it. The key is the
/// idempotency key a resumed operation checks; it is opaque (`stage:<path>`,
/// `import:<name>`), never a secret or an object body. Only the live owner may
/// write the ledger: a stale claim cannot poison a resumed operation.
pub async fn record_effect(
    pool: &SqlitePool,
    operation_id: &str,
    claim: &Claim,
    key: &str,
    detail: Option<&str>,
) -> Result<EffectOutcome, EffectError> {
    if key.is_empty() || key.len() > 512 {
        return Err(EffectError::Internal(anyhow::anyhow!(
            "effect key must be 1..=512 bytes"
        )));
    }
    let now = now_ms();
    let recorded = sqlx::query(
        "INSERT INTO app_migration_effect (operation_id, effect_key, recorded_at, detail) \
         SELECT ?1, ?2, ?3, ?4 \
         WHERE EXISTS (SELECT 1 FROM app_migration m WHERE m.operation_id = ?1 \
                       AND m.owner_instance_id = ?5 AND m.owner_generation = ?6 \
                       AND m.phase NOT IN ('completed', 'rolled_back', 'failed') \
                       AND m.owner_expires_at > ?3) \
         ON CONFLICT (operation_id, effect_key) DO NOTHING",
    )
    .bind(operation_id)
    .bind(key)
    .bind(now)
    .bind(detail)
    .bind(&claim.instance_id)
    .bind(claim.generation)
    .execute(pool)
    .await?
    .rows_affected();
    if recorded == 1 {
        return Ok(EffectOutcome::Recorded);
    }
    // Either the key already exists or the claim lost its lease. Classify;
    // an idempotent replay is only valid for a live owner.
    let op = get(pool, operation_id)
        .await?
        .ok_or_else(|| EffectError::NotFound(operation_id.to_string()))?;
    ensure_effect_claim(&op, claim, now)?;
    let exists: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM app_migration_effect WHERE operation_id = ?1 AND effect_key = ?2",
    )
    .bind(operation_id)
    .bind(key)
    .fetch_optional(pool)
    .await?;
    if exists.is_some() {
        Ok(EffectOutcome::AlreadyRecorded)
    } else {
        Err(EffectError::Internal(anyhow::anyhow!(
            "effect insert lost with a live claim"
        )))
    }
}

/// Whether the live owner already recorded `key`. A stale owner reads nothing;
/// it gets a typed refusal instead of a misleading false.
pub async fn has_effect(
    pool: &SqlitePool,
    operation_id: &str,
    claim: &Claim,
    key: &str,
) -> Result<bool, EffectError> {
    let now = now_ms();
    let op = get(pool, operation_id)
        .await?
        .ok_or_else(|| EffectError::NotFound(operation_id.to_string()))?;
    ensure_effect_claim(&op, claim, now)?;
    let found: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM app_migration_effect WHERE operation_id = ?1 AND effect_key = ?2",
    )
    .bind(operation_id)
    .bind(key)
    .fetch_optional(pool)
    .await?;
    Ok(found.is_some())
}

/// The journal event log for one operation, oldest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub phase: Phase,
    pub at_ms: i64,
    pub detail: Option<String>,
}

pub async fn events(pool: &SqlitePool, operation_id: &str) -> anyhow::Result<Vec<Event>> {
    let rows: Vec<(String, i64, Option<String>)> = sqlx::query_as(
        "SELECT phase, at_ms, detail FROM app_migration_event \
         WHERE operation_id = ?1 ORDER BY id",
    )
    .bind(operation_id)
    .fetch_all(pool)
    .await?;
    rows.into_iter()
        .map(|(phase, at_ms, detail)| {
            Ok(Event {
                phase: Phase::parse(&phase)?,
                at_ms,
                detail,
            })
        })
        .collect()
}

/// One admitted write. Held until the writer's final write finishes; the fence
/// drains by waiting for these to expire or be released.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteLease {
    pub id: String,
    pub app_id: String,
    pub operation_id: Option<String>,
    pub expires_at: i64,
}

/// Take an admission lease. The insert and the marker read are one SQLite
/// statement, so a fence committed first denies the lease instead of racing
/// it; a lease committed first is visible to the fence's drain.
pub async fn acquire_write_lease(
    pool: &SqlitePool,
    app_id: &str,
    operation_id: Option<&str>,
    instance_id: &str,
    purpose: &str,
    ttl: Duration,
) -> Result<WriteLease, WriteDenied> {
    let now = now_ms();
    let expires_at = now.saturating_add(ttl_ms(ttl));
    let id = uuid::Uuid::new_v4().to_string();
    let inserted = sqlx::query(
        "INSERT INTO app_write_lease \
         (id, app_id, operation_id, instance_id, purpose, acquired_at, heartbeat_at, expires_at) \
         SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?6, ?7 \
         WHERE EXISTS (SELECT 1 FROM app WHERE id = ?2 AND migration_state = 'none' \
                       AND lifecycle_operation_id IS NULL)",
    )
    .bind(&id)
    .bind(app_id)
    .bind(operation_id)
    .bind(instance_id)
    .bind(purpose)
    .bind(now)
    .bind(expires_at)
    .execute(pool)
    .await?
    .rows_affected();
    if inserted == 1 {
        return Ok(WriteLease {
            id,
            app_id: app_id.to_string(),
            operation_id: operation_id.map(str::to_string),
            expires_at,
        });
    }
    match admission(pool, app_id).await? {
        None => Err(WriteDenied::UnknownApp(app_id.to_string())),
        Some(Admission::Open) => Err(WriteDenied::Internal(anyhow::anyhow!(
            "write lease insert lost against an open app"
        ))),
        Some(Admission::Fenced { operation_id }) => Err(WriteDenied::Migrating {
            app_id: app_id.to_string(),
            operation_id,
        }),
    }
}

/// An admitted writer's lease, refreshed in the background and released on
/// drop. The deploy pipeline holds one for its whole build/deploy, so a fence
/// either denies its admission or drains after it finishes — never copies
/// under a live writer. The heartbeat keeps the lease alive through long
/// builds; a crashed process stops heartbeating and the lease expires.
#[derive(Debug)]
pub struct WriteLeaseGuard {
    lease_id: String,
    pool: SqlitePool,
    heartbeat: tokio::task::JoinHandle<()>,
}

impl WriteLeaseGuard {
    /// Take a lease for `app_id`, or a typed refusal once the app is fenced.
    pub async fn acquire(
        pool: &SqlitePool,
        app_id: &str,
        instance_id: &str,
        purpose: &str,
        ttl: Duration,
    ) -> Result<Self, WriteDenied> {
        let lease = acquire_write_lease(pool, app_id, None, instance_id, purpose, ttl).await?;
        let lease_id = lease.id.clone();
        let beat_pool = pool.clone();
        let beat_id = lease_id.clone();
        let every = (ttl / 3).max(Duration::from_secs(1));
        let heartbeat = tokio::spawn(async move {
            loop {
                tokio::time::sleep(every).await;
                match heartbeat_write_lease(&beat_pool, &beat_id, ttl).await {
                    Ok(true) => {}
                    _ => break,
                }
            }
        });
        Ok(Self {
            lease_id,
            pool: pool.clone(),
            heartbeat,
        })
    }

    pub fn id(&self) -> &str {
        &self.lease_id
    }
}

impl Drop for WriteLeaseGuard {
    fn drop(&mut self) {
        self.heartbeat.abort();
        let pool = self.pool.clone();
        let id = std::mem::take(&mut self.lease_id);
        // Release off the caller's path: a dropped future (cancelled deploy)
        // must still free admission. A shutdown that beats this task leaves
        // the lease to expire, which the drain tolerates.
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = release_write_lease(&pool, &id).await;
            });
        }
    }
}

/// Release a lease (idempotent: a missing id is already released).
pub async fn release_write_lease(pool: &SqlitePool, lease_id: &str) -> anyhow::Result<bool> {
    let deleted = sqlx::query("DELETE FROM app_write_lease WHERE id = ?1")
        .bind(lease_id)
        .execute(pool)
        .await?
        .rows_affected();
    Ok(deleted > 0)
}

/// Extend a held lease. Expired leases cannot be revived; take a new one.
pub async fn heartbeat_write_lease(
    pool: &SqlitePool,
    lease_id: &str,
    ttl: Duration,
) -> anyhow::Result<bool> {
    let now = now_ms();
    let expires_at = now.saturating_add(ttl_ms(ttl));
    let updated = sqlx::query(
        "UPDATE app_write_lease SET heartbeat_at = ?1, expires_at = ?2 \
         WHERE id = ?3 AND expires_at > ?1",
    )
    .bind(now)
    .bind(expires_at)
    .bind(lease_id)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(updated == 1)
}

/// Leases for `app_id` that have not expired.
pub async fn active_lease_count(pool: &SqlitePool, app_id: &str) -> anyhow::Result<u64> {
    let (count,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM app_write_lease WHERE app_id = ?1 AND expires_at > ?2",
    )
    .bind(app_id)
    .bind(now_ms())
    .fetch_one(pool)
    .await?;
    Ok(count.max(0) as u64)
}

/// Wait, bounded, for every admitted lease on `app_id` to be released or
/// expire. Returns false on timeout; the caller fails the operation instead of
/// exporting over an admitted writer.
pub async fn wait_for_drain(
    pool: &SqlitePool,
    app_id: &str,
    deadline: Duration,
) -> anyhow::Result<bool> {
    let start = std::time::Instant::now();
    loop {
        if active_lease_count(pool, app_id).await? == 0 {
            return Ok(true);
        }
        if start.elapsed() >= deadline {
            return Ok(false);
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Drop every lease held by a dead server instance. Called at boot: the lease
/// owner does not survive a restart, but the fence and journal do.
pub async fn release_instance_leases(pool: &SqlitePool, instance_id: &str) -> anyhow::Result<u64> {
    let deleted = sqlx::query("DELETE FROM app_write_lease WHERE instance_id = ?1")
        .bind(instance_id)
        .execute(pool)
        .await?
        .rows_affected();
    Ok(deleted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use sqlx::Connection as _;

    const LEASE: Duration = Duration::from_secs(60);

    struct Fixture {
        _dir: tempfile::TempDir,
        pool: SqlitePool,
    }

    async fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("migration.sqlite"))
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO user (id, email, lastActiveAt, createdAt, updatedAt) \
             VALUES ('u1', 'u1@example.com', 0, 0, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        Fixture { _dir: dir, pool }
    }

    async fn seed_app(pool: &SqlitePool, id: &str, uid: i64) {
        sqlx::query(
            "INSERT INTO app (id, slug, owner_id, uid, last_activity_at, created_at) \
             VALUES (?1, ?1, 'u1', ?2, 0, 0)",
        )
        .bind(id)
        .bind(uid)
        .execute(pool)
        .await
        .unwrap();
    }

    fn spec<'a>(app_id: &'a str, labels: &'a Value) -> NewOperation<'a> {
        NewOperation {
            app_id,
            destination: "noite",
            dest_project_id: None,
            dest_labels: labels,
            actor_uid: 1000,
            actor_host: "test-host",
        }
    }

    async fn start(pool: &SqlitePool, app_id: &str) -> Operation {
        start_with(pool, app_id, None).await
    }

    async fn start_with(pool: &SqlitePool, app_id: &str, id: Option<&str>) -> Operation {
        let labels = json!({ "outer.owner": "u1", "outer.app": app_id });
        create(pool, &spec(app_id, &labels), id).await.unwrap()
    }

    async fn owned(pool: &SqlitePool, app_id: &str) -> (Operation, Claim) {
        let op = start(pool, app_id).await;
        let claim = claim(pool, &op.operation_id, "server-a", LEASE)
            .await
            .unwrap();
        (op, claim)
    }

    #[tokio::test]
    async fn create_is_idempotent_and_refuses_another_live_operation() {
        let fx = fixture().await;
        seed_app(&fx.pool, "app1", 10001).await;
        seed_app(&fx.pool, "app2", 10002).await;
        let labels = json!({ "outer.owner": "u1", "outer.app": "app1" });
        let id = uuid::Uuid::new_v4().to_string();

        let first = create(&fx.pool, &spec("app1", &labels), Some(&id))
            .await
            .unwrap();
        assert_eq!(first.phase, Phase::Started);
        assert_eq!(first.slug, "app1");
        assert_eq!(first.dest_project_id, None);
        assert_eq!(first.actor_uid, 1000);
        assert_eq!(first.actor_host, "test-host");

        // The same operation id is a replay, not a second row.
        let replay = create(&fx.pool, &spec("app1", &labels), Some(&id))
            .await
            .unwrap();
        assert_eq!(first, replay);
        // No id resumes the app's live operation.
        let resumed = create(&fx.pool, &spec("app1", &labels), None)
            .await
            .unwrap();
        assert_eq!(resumed.operation_id, id);

        let other = uuid::Uuid::new_v4().to_string();
        let err = create(&fx.pool, &spec("app1", &labels), Some(&other))
            .await
            .unwrap_err();
        assert!(matches!(err, CreateError::Conflict { .. }), "{err:?}");

        // An operation id already used by another app cannot be reused.
        let err = create(&fx.pool, &spec("app2", &labels), Some(&id))
            .await
            .unwrap_err();
        assert!(
            matches!(err, CreateError::OperationMismatch { .. }),
            "{err:?}"
        );

        let err = create(&fx.pool, &spec("app1", &labels), Some("not-a-uuid"))
            .await
            .unwrap_err();
        assert!(matches!(err, CreateError::InvalidOperationId(_)), "{err:?}");
        assert!(uuid::Uuid::parse_str(&first.operation_id).is_ok());
    }

    #[tokio::test]
    async fn one_nonterminal_operation_per_app_is_db_enforced() {
        let fx = fixture().await;
        seed_app(&fx.pool, "app1", 10001).await;
        let op = start(&fx.pool, "app1").await;

        let raw = sqlx::query(
            "INSERT INTO app_migration (operation_id, app_id, slug, destination, \
             dest_labels, phase, actor_uid, actor_host, created_at, updated_at) \
             VALUES ('00000000-0000-4000-8000-000000000001', 'app1', 'app1', \
             'noite', '{}', 'started', 0, 'raw', 0, 0)",
        )
        .execute(&fx.pool)
        .await;
        assert!(
            raw.is_err(),
            "the partial unique index must refuse a second live row"
        );

        // A terminal row no longer blocks the next operation.
        sqlx::query("UPDATE app_migration SET phase = 'failed' WHERE operation_id = ?1")
            .bind(&op.operation_id)
            .execute(&fx.pool)
            .await
            .unwrap();
        let next = start(&fx.pool, "app1").await;
        assert_ne!(next.operation_id, op.operation_id);
    }

    #[tokio::test]
    async fn fence_denies_new_writes_but_waits_for_admitted_leases() {
        let fx = fixture().await;
        seed_app(&fx.pool, "app1", 10001).await;
        let (op, claim) = owned(&fx.pool, "app1").await;
        let id = op.operation_id.clone();

        assert_eq!(
            admission(&fx.pool, "app1").await.unwrap(),
            Some(Admission::Open)
        );
        // An admitted writer before the fence keeps its lease and must drain.
        let lease = acquire_write_lease(&fx.pool, "app1", None, "writer-a", "deploy", LEASE)
            .await
            .unwrap();
        assert_eq!(active_lease_count(&fx.pool, "app1").await.unwrap(), 1);

        let fenced = set_fence(&fx.pool, &id, &claim).await.unwrap();
        assert_eq!(fenced.phase, Phase::Fenced);
        assert_eq!(fenced.fence_epoch, Some(1));

        assert_eq!(
            admission(&fx.pool, "app1").await.unwrap(),
            Some(Admission::Fenced {
                operation_id: Some(id.clone())
            })
        );
        assert!(matches!(
            require_writable(&fx.pool, "app1").await.unwrap_err(),
            WriteDenied::Migrating { .. }
        ));
        assert!(matches!(
            acquire_write_lease(&fx.pool, "app1", None, "writer-b", "deploy", LEASE)
                .await
                .unwrap_err(),
            WriteDenied::Migrating { .. }
        ));

        // The pre-fence lease still blocks the drain.
        assert!(!wait_for_drain(&fx.pool, "app1", Duration::from_millis(5))
            .await
            .unwrap());
        release_write_lease(&fx.pool, &lease.id).await.unwrap();
        assert!(wait_for_drain(&fx.pool, "app1", Duration::from_millis(5))
            .await
            .unwrap());

        // A crash resume reads the exact phase, not a replayed step.
        let resumed = resume_by_app(&fx.pool, "app1").await.unwrap().unwrap();
        assert_eq!(resumed.operation_id, id);
        assert_eq!(resumed.phase, Phase::Fenced);
        assert_eq!(resumed.fence_epoch, Some(1));

        // Rollback clears the marker only on an explicit call.
        let rolled = transition(&fx.pool, &id, &claim, Phase::RolledBack, Some("operator"))
            .await
            .unwrap();
        assert_eq!(rolled.phase, Phase::RolledBack);
        assert!(matches!(
            admission(&fx.pool, "app1").await.unwrap(),
            Some(Admission::Fenced { .. })
        ));
        let cleared = clear_fence(&fx.pool, &id, &claim).await.unwrap();
        assert_eq!(cleared.phase, Phase::RolledBack);
        assert_eq!(
            admission(&fx.pool, "app1").await.unwrap(),
            Some(Admission::Open)
        );
        assert!(
            acquire_write_lease(&fx.pool, "app1", None, "writer-b", "deploy", LEASE)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn clearing_an_old_fence_cannot_reopen_a_newer_operation() {
        let fx = fixture().await;
        seed_app(&fx.pool, "app1", 10001).await;

        let (op1, claim1) = owned(&fx.pool, "app1").await;
        set_fence(&fx.pool, &op1.operation_id, &claim1)
            .await
            .unwrap();
        transition(
            &fx.pool,
            &op1.operation_id,
            &claim1,
            Phase::RolledBack,
            None,
        )
        .await
        .unwrap();
        clear_fence(&fx.pool, &op1.operation_id, &claim1)
            .await
            .unwrap();
        assert_eq!(
            admission(&fx.pool, "app1").await.unwrap(),
            Some(Admission::Open)
        );

        // A newer operation fences the same app.
        let (op2, claim2) = owned(&fx.pool, "app1").await;
        set_fence(&fx.pool, &op2.operation_id, &claim2)
            .await
            .unwrap();

        // Retrying the old clear must not flip the marker back to `none`.
        let err = clear_fence(&fx.pool, &op1.operation_id, &claim1)
            .await
            .unwrap_err();
        assert!(matches!(err, TransitionError::FenceSuperseded), "{err:?}");
        assert_eq!(
            admission(&fx.pool, "app1").await.unwrap(),
            Some(Admission::Fenced {
                operation_id: Some(op2.operation_id.clone())
            })
        );
        assert!(matches!(
            require_writable(&fx.pool, "app1").await.unwrap_err(),
            WriteDenied::Migrating { .. }
        ));
        assert!(matches!(
            acquire_write_lease(&fx.pool, "app1", None, "writer-c", "deploy", LEASE)
                .await
                .unwrap_err(),
            WriteDenied::Migrating { .. }
        ));
    }

    #[tokio::test]
    async fn clearing_a_terminal_operation_ignores_an_unfenced_live_draft() {
        let fx = fixture().await;
        seed_app(&fx.pool, "app1", 10001).await;
        seed_app(&fx.pool, "app2", 10002).await;

        // A never fenced: clearing it is an idempotent no-op and must not
        // block a live unfenced draft.
        let (a, claim_a) = owned(&fx.pool, "app1").await;
        transition(&fx.pool, &a.operation_id, &claim_a, Phase::RolledBack, None)
            .await
            .unwrap();
        let (b, claim_b) = owned(&fx.pool, "app1").await;
        clear_fence(&fx.pool, &a.operation_id, &claim_a)
            .await
            .unwrap();
        assert_eq!(
            admission(&fx.pool, "app1").await.unwrap(),
            Some(Admission::Open)
        );
        set_fence(&fx.pool, &b.operation_id, &claim_b)
            .await
            .unwrap();

        // A fenced-and-rolled-back op with a live unfenced draft: the old
        // predicate dead-ended here (clear blocked by the draft, fence blocked
        // by A's marker).
        let (a2, claim_a2) = owned(&fx.pool, "app2").await;
        set_fence(&fx.pool, &a2.operation_id, &claim_a2)
            .await
            .unwrap();
        transition(
            &fx.pool,
            &a2.operation_id,
            &claim_a2,
            Phase::RolledBack,
            None,
        )
        .await
        .unwrap();
        let raw_b = "00000000-0000-4000-8000-0000000000bb";
        sqlx::query(
            "INSERT INTO app_migration (operation_id, app_id, slug, destination, \
             dest_labels, phase, actor_uid, actor_host, created_at, updated_at) \
             VALUES (?1, 'app2', 'app2', 'noite', '{}', 'started', 0, 'draft', 0, 0)",
        )
        .bind(raw_b)
        .execute(&fx.pool)
        .await
        .unwrap();
        clear_fence(&fx.pool, &a2.operation_id, &claim_a2)
            .await
            .unwrap();
        assert_eq!(
            admission(&fx.pool, "app2").await.unwrap(),
            Some(Admission::Open)
        );
        let claim_b2 = claim(&fx.pool, raw_b, "server-a", LEASE).await.unwrap();
        set_fence(&fx.pool, raw_b, &claim_b2).await.unwrap();
    }

    #[tokio::test]
    async fn stale_owner_requires_an_explicit_cas_and_never_advances_a_phase() {
        let fx = fixture().await;
        seed_app(&fx.pool, "app1", 10001).await;
        let op = start(&fx.pool, "app1").await;
        let id = op.operation_id.clone();

        let a = claim(&fx.pool, &id, "server-a", Duration::ZERO)
            .await
            .unwrap();
        assert_eq!(a.generation, 1);
        assert_eq!(
            get(&fx.pool, &id).await.unwrap().unwrap().phase,
            Phase::Started
        );

        // An expired owner is not silently replaced.
        assert!(matches!(
            claim(&fx.pool, &id, "server-b", LEASE).await.unwrap_err(),
            ClaimError::StaleOwner { generation: 1 }
        ));
        assert!(matches!(
            takeover(&fx.pool, &id, "server-b", 0, LEASE)
                .await
                .unwrap_err(),
            ClaimError::StaleGeneration { .. }
        ));
        // An expired claim cannot heartbeat or transition.
        assert!(matches!(
            heartbeat(&fx.pool, &id, &a, LEASE).await.unwrap_err(),
            ClaimError::StaleOwner { .. }
        ));
        assert!(matches!(
            transition(&fx.pool, &id, &a, Phase::Fenced, None)
                .await
                .unwrap_err(),
            TransitionError::LeaseExpired
        ));

        // The explicit CAS takes over and immediately still sits at `started`.
        let b = takeover(&fx.pool, &id, "server-b", 1, LEASE).await.unwrap();
        assert_eq!(b.generation, 2);
        assert_eq!(
            get(&fx.pool, &id).await.unwrap().unwrap().phase,
            Phase::Started
        );
        // The old generation is refused even with the right instance name.
        assert!(matches!(
            transition(&fx.pool, &id, &a, Phase::Fenced, None)
                .await
                .unwrap_err(),
            TransitionError::NotOwner
        ));
        // A live foreign owner is Held, and a forged claim is NotOwner.
        assert!(matches!(
            claim(&fx.pool, &id, "server-c", LEASE).await.unwrap_err(),
            ClaimError::Held { .. }
        ));
        let forged = Claim {
            instance_id: "server-c".into(),
            generation: 2,
            expires_at: now_ms() + 60_000,
        };
        assert!(matches!(
            transition(&fx.pool, &id, &forged, Phase::Fenced, None)
                .await
                .unwrap_err(),
            TransitionError::NotOwner
        ));
        let fenced = set_fence(&fx.pool, &id, &b).await.unwrap();
        assert_eq!(fenced.phase, Phase::Fenced);
    }

    #[tokio::test]
    async fn phases_move_one_step_at_a_time_and_terminal_rows_are_frozen() {
        let fx = fixture().await;
        seed_app(&fx.pool, "app1", 10001).await;
        seed_app(&fx.pool, "app2", 10002).await;
        let (op, claim) = owned(&fx.pool, "app1").await;
        let id = op.operation_id.clone();
        set_fence(&fx.pool, &id, &claim).await.unwrap();

        // No skipping fenced -> activated.
        assert!(matches!(
            transition(&fx.pool, &id, &claim, Phase::Activated, None)
                .await
                .unwrap_err(),
            TransitionError::InvalidTransition {
                from: Phase::Fenced,
                to: Phase::Activated
            }
        ));

        let digest = "a".repeat(64);
        let op = set_manifest_digest(&fx.pool, &id, &claim, &digest)
            .await
            .unwrap();
        assert_eq!(op.manifest_digest.as_deref(), Some(digest.as_str()));
        assert!(matches!(
            set_manifest_digest(&fx.pool, &id, &claim, "abc")
                .await
                .unwrap_err(),
            TransitionError::InvalidDigest
        ));

        let op = transition(&fx.pool, &id, &claim, Phase::Stopped, None)
            .await
            .unwrap();
        assert_eq!(op.phase, Phase::Stopped);
        let op = transition(&fx.pool, &id, &claim, Phase::Exported, None)
            .await
            .unwrap();
        assert_eq!(op.phase, Phase::Exported);
        let op = transition(&fx.pool, &id, &claim, Phase::Imported, None)
            .await
            .unwrap();
        assert_eq!(op.phase, Phase::Imported);
        let op = transition(&fx.pool, &id, &claim, Phase::Activated, None)
            .await
            .unwrap();
        assert_eq!(op.phase, Phase::Activated);
        assert!(op.destination_activated_at.is_some());
        let op = transition(&fx.pool, &id, &claim, Phase::Completed, None)
            .await
            .unwrap();
        assert_eq!(op.phase, Phase::Completed);
        assert!(op.is_terminal());
        assert_eq!(
            admission(&fx.pool, "app1").await.unwrap(),
            Some(Admission::Fenced {
                operation_id: Some(id.clone())
            })
        );
        assert!(matches!(
            transition(&fx.pool, &id, &claim, Phase::Failed, Some("late"))
                .await
                .unwrap_err(),
            TransitionError::Terminal {
                phase: Phase::Completed
            }
        ));
        assert!(matches!(
            clear_fence(&fx.pool, &id, &claim).await.unwrap_err(),
            TransitionError::FenceNotClearable {
                phase: Phase::Completed
            }
        ));
        // A terminal row's owner lease can neither be refreshed nor taken.
        assert!(matches!(
            heartbeat(&fx.pool, &id, &claim, LEASE).await.unwrap_err(),
            ClaimError::Terminal {
                phase: Phase::Completed
            }
        ));
        assert!(matches!(
            super::claim(&fx.pool, &id, "server-c", LEASE)
                .await
                .unwrap_err(),
            ClaimError::Terminal {
                phase: Phase::Completed
            }
        ));
        assert!(matches!(
            takeover(&fx.pool, &id, "server-c", claim.generation, LEASE)
                .await
                .unwrap_err(),
            ClaimError::Terminal {
                phase: Phase::Completed
            }
        ));

        // The database trigger refuses a phase the Rust machine would never
        // write, even for a caller bypassing this module.
        let err = sqlx::query("UPDATE app_migration SET phase = 'fenced' WHERE operation_id = ?1")
            .bind(&id)
            .execute(&fx.pool)
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("invalid app_migration phase transition"),
            "{err}"
        );

        // And a nonterminal row cannot be moved two steps either.
        let op2 = start(&fx.pool, "app2").await;
        let claim2 = super::claim(&fx.pool, &op2.operation_id, "server-a", LEASE)
            .await
            .unwrap();
        set_fence(&fx.pool, &op2.operation_id, &claim2)
            .await
            .unwrap();
        let err =
            sqlx::query("UPDATE app_migration SET phase = 'activated' WHERE operation_id = ?1")
                .bind(&op2.operation_id)
                .execute(&fx.pool)
                .await
                .unwrap_err();
        assert!(
            err.to_string()
                .contains("invalid app_migration phase transition"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn failure_before_the_fence_does_not_fence_the_source() {
        let fx = fixture().await;
        seed_app(&fx.pool, "app1", 10001).await;

        // A pre-flight failure leaves the app writable: no fence was set.
        let (op, claim) = owned(&fx.pool, "app1").await;
        let failed = fail(&fx.pool, &op.operation_id, &claim, "preflight failed")
            .await
            .unwrap();
        assert_eq!(failed.phase, Phase::Failed);
        assert_eq!(failed.last_error.as_deref(), Some("preflight failed"));
        assert_eq!(
            admission(&fx.pool, "app1").await.unwrap(),
            Some(Admission::Open)
        );
        assert!(require_writable(&fx.pool, "app1").await.is_ok());

        // A failure after the fence keeps the source denied until an explicit
        // clear.
        let (op, claim) = owned(&fx.pool, "app1").await;
        set_fence(&fx.pool, &op.operation_id, &claim).await.unwrap();
        let failed = fail(&fx.pool, &op.operation_id, &claim, "source stop failed")
            .await
            .unwrap();
        assert_eq!(failed.phase, Phase::Failed);
        assert!(matches!(
            require_writable(&fx.pool, "app1").await.unwrap_err(),
            WriteDenied::Migrating { .. }
        ));
        clear_fence(&fx.pool, &op.operation_id, &claim)
            .await
            .unwrap();
        assert!(require_writable(&fx.pool, "app1").await.is_ok());
    }

    #[tokio::test]
    async fn effects_are_idempotent_by_operation_and_key() {
        let fx = fixture().await;
        seed_app(&fx.pool, "app1", 10001).await;
        let op = start(&fx.pool, "app1").await;
        let id = op.operation_id.clone();
        let claim = claim(&fx.pool, &id, "server-a", LEASE).await.unwrap();

        assert_eq!(
            record_effect(&fx.pool, &id, &claim, "stage:cells/one", Some("12 bytes"))
                .await
                .unwrap(),
            EffectOutcome::Recorded
        );
        assert_eq!(
            record_effect(&fx.pool, &id, &claim, "stage:cells/one", None)
                .await
                .unwrap(),
            EffectOutcome::AlreadyRecorded
        );
        assert!(has_effect(&fx.pool, &id, &claim, "stage:cells/one")
            .await
            .unwrap());
        assert!(!has_effect(&fx.pool, &id, &claim, "stage:cells/two")
            .await
            .unwrap());

        let raw = sqlx::query(
            "UPDATE app_migration_effect SET detail = 'changed' \
             WHERE operation_id = ?1 AND effect_key = 'stage:cells/one'",
        )
        .bind(&id)
        .execute(&fx.pool)
        .await;
        assert!(raw.is_err(), "effect rows are append-only");
        let raw = sqlx::query("DELETE FROM app_migration_effect WHERE operation_id = ?1")
            .bind(&id)
            .execute(&fx.pool)
            .await;
        assert!(raw.is_err(), "effect rows are append-only");

        let events = events(&fx.pool, &id).await.unwrap();
        assert_eq!(events.first().unwrap().phase, Phase::Started);
    }

    #[tokio::test]
    async fn crash_resume_across_a_pool_reopen_keeps_phase_and_effects() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("migration.sqlite");
        let pool = crate::db::open(&path).await.unwrap();
        sqlx::query(
            "INSERT INTO user (id, email, lastActiveAt, createdAt, updatedAt) \
             VALUES ('u1', 'u1@example.com', 0, 0, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        seed_app(&pool, "app1", 10001).await;
        let op = start(&pool, "app1").await;
        let id = op.operation_id.clone();
        // Admitted before the fence, so its lease is the restart cleanup case.
        let lease = acquire_write_lease(&pool, "app1", None, "dead-server", "cron", LEASE)
            .await
            .unwrap();
        assert_eq!(lease.app_id, "app1");
        let claim = claim(&pool, &id, "server-a", LEASE).await.unwrap();
        set_fence(&pool, &id, &claim).await.unwrap();
        let digest = "b".repeat(64);
        set_manifest_digest(&pool, &id, &claim, &digest)
            .await
            .unwrap();
        assert_eq!(
            record_effect(&pool, &id, &claim, "export:object-1", None)
                .await
                .unwrap(),
            EffectOutcome::Recorded
        );
        // Simulate the crash: the owner lease is expired, the fence survives.
        heartbeat(&pool, &id, &claim, Duration::ZERO).await.unwrap();
        pool.close().await;

        let pool = crate::db::open(&path).await.unwrap();
        let resumed = resume_by_app(&pool, "app1").await.unwrap().unwrap();
        assert_eq!(resumed.operation_id, id);
        assert_eq!(resumed.phase, Phase::Fenced);
        assert_eq!(resumed.fence_epoch, Some(1));
        assert_eq!(resumed.manifest_digest.as_deref(), Some(digest.as_str()));

        // The prior instance's leases do not outlive a restart; the fence does.
        assert_eq!(
            release_instance_leases(&pool, "dead-server").await.unwrap(),
            1
        );
        assert!(matches!(
            super::claim(&pool, &id, "server-b", LEASE)
                .await
                .unwrap_err(),
            ClaimError::StaleOwner { generation: 1 }
        ));
        // A stale owner cannot read or poison the effect ledger.
        assert!(matches!(
            has_effect(&pool, &id, &claim, "export:object-1").await,
            Err(EffectError::LeaseExpired)
        ));
        assert!(matches!(
            record_effect(&pool, &id, &claim, "export:object-2", None).await,
            Err(EffectError::LeaseExpired)
        ));
        let claim = takeover(&pool, &id, "server-b", 1, LEASE).await.unwrap();
        assert!(has_effect(&pool, &id, &claim, "export:object-1")
            .await
            .unwrap());
        assert_eq!(
            record_effect(&pool, &id, &claim, "export:object-1", None)
                .await
                .unwrap(),
            EffectOutcome::AlreadyRecorded
        );
        let stopped = transition(&pool, &id, &claim, Phase::Stopped, None)
            .await
            .unwrap();
        assert_eq!(stopped.phase, Phase::Stopped);
        assert!(matches!(
            require_writable(&pool, "app1").await.unwrap_err(),
            WriteDenied::Migrating { .. }
        ));
    }

    #[tokio::test]
    async fn create_refuses_a_fenced_marker_but_allows_an_unfenced_draft() {
        let fx = fixture().await;
        seed_app(&fx.pool, "app1", 10001).await;
        seed_app(&fx.pool, "app2", 10002).await;
        let labels = json!({ "outer.owner": "u1", "outer.app": "test" });

        // A fenced operation refuses any new create; replaying its own id is
        // still idempotent.
        let (op, claim) = owned(&fx.pool, "app1").await;
        set_fence(&fx.pool, &op.operation_id, &claim).await.unwrap();
        let fresh = uuid::Uuid::new_v4().to_string();
        let err = create(&fx.pool, &spec("app1", &labels), Some(&fresh))
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                CreateError::Fenced {
                    operation_id: Some(ref id),
                    ..
                } if id == &op.operation_id
            ),
            "{err:?}"
        );
        let replay = create(&fx.pool, &spec("app1", &labels), Some(&op.operation_id))
            .await
            .unwrap();
        assert_eq!(replay.operation_id, op.operation_id);

        // A marker of `none` allows the live unfenced draft even though a
        // terminal operation sits alongside it.
        let (a, claim_a) = owned(&fx.pool, "app2").await;
        transition(&fx.pool, &a.operation_id, &claim_a, Phase::RolledBack, None)
            .await
            .unwrap();
        let (b, _claim_b) = owned(&fx.pool, "app2").await;
        let resumed = create(&fx.pool, &spec("app2", &labels), None)
            .await
            .unwrap();
        assert_eq!(resumed.operation_id, b.operation_id);
        let err = create(&fx.pool, &spec("app2", &labels), Some(&fresh))
            .await
            .unwrap_err();
        assert!(matches!(err, CreateError::Conflict { .. }), "{err:?}");
    }

    #[tokio::test]
    async fn replace_cannot_bypass_append_only_triggers() {
        let fx = fixture().await;
        seed_app(&fx.pool, "app1", 10001).await;
        seed_app(&fx.pool, "app2", 10002).await;
        let recursive: i64 = sqlx::query_scalar("PRAGMA recursive_triggers")
            .fetch_one(&fx.pool)
            .await
            .unwrap();
        assert_eq!(recursive, 1, "every pooled connection must enable it");

        // A bare journal row with no children: only the delete trigger can
        // refuse the REPLACE.
        let raw_id = "00000000-0000-4000-8000-0000000000aa";
        sqlx::query(
            "INSERT INTO app_migration (operation_id, app_id, slug, destination, \
             dest_labels, phase, actor_uid, actor_host, created_at, updated_at) \
             VALUES (?1, 'app2', 'app2', 'noite', '{}', 'started', 0, 'raw', 0, 0)",
        )
        .bind(raw_id)
        .execute(&fx.pool)
        .await
        .unwrap();
        let err = sqlx::query(
            "INSERT OR REPLACE INTO app_migration (operation_id, app_id, slug, destination, \
             dest_labels, phase, actor_uid, actor_host, created_at, updated_at) \
             VALUES (?1, 'app2', 'app2', 'noite', '{}', 'started', 0, 'raw', 0, 0)",
        )
        .bind(raw_id)
        .execute(&fx.pool)
        .await
        .unwrap_err();
        assert!(err.to_string().contains("append-only"), "{err}");

        let op = start(&fx.pool, "app1").await;
        let id = op.operation_id.clone();
        let claim = claim(&fx.pool, &id, "server-a", LEASE).await.unwrap();
        record_effect(&fx.pool, &id, &claim, "stage:one", None)
            .await
            .unwrap();

        let event_id: i64 = sqlx::query_scalar(
            "SELECT id FROM app_migration_event WHERE operation_id = ?1 ORDER BY id LIMIT 1",
        )
        .bind(&id)
        .fetch_one(&fx.pool)
        .await
        .unwrap();
        let err = sqlx::query(
            "INSERT OR REPLACE INTO app_migration_event (id, operation_id, phase, at_ms, detail) \
             VALUES (?1, ?2, 'started', 0, NULL)",
        )
        .bind(event_id)
        .bind(&id)
        .execute(&fx.pool)
        .await
        .unwrap_err();
        assert!(err.to_string().contains("append-only"), "{err}");

        let err = sqlx::query(
            "INSERT OR REPLACE INTO app_migration_effect \
             (operation_id, effect_key, recorded_at, detail) VALUES (?1, 'stage:one', 0, NULL)",
        )
        .bind(&id)
        .execute(&fx.pool)
        .await
        .unwrap_err();
        assert!(err.to_string().contains("append-only"), "{err}");

        let err = sqlx::query("DELETE FROM app_migration WHERE operation_id = ?1")
            .bind(&id)
            .execute(&fx.pool)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("append-only"), "{err}");

        let err = sqlx::query("UPDATE app_migration SET app_id = 'app2' WHERE operation_id = ?1")
            .bind(&id)
            .execute(&fx.pool)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("identity is immutable"), "{err}");

        let other = uuid::Uuid::new_v4().to_string();
        let err = sqlx::query("UPDATE app_migration SET operation_id = ?1 WHERE operation_id = ?2")
            .bind(&other)
            .bind(&id)
            .execute(&fx.pool)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("identity is immutable"), "{err}");

        let err =
            sqlx::query("UPDATE app_migration_event SET detail = 'x' WHERE operation_id = ?1")
                .bind(&id)
                .execute(&fx.pool)
                .await
                .unwrap_err();
        assert!(err.to_string().contains("append-only"), "{err}");

        let err = sqlx::query("DELETE FROM app_migration_event WHERE operation_id = ?1")
            .bind(&id)
            .execute(&fx.pool)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("append-only"), "{err}");
    }

    #[tokio::test]
    async fn recursive_triggers_is_on_for_every_pooled_connection() {
        let fx = fixture().await;
        let mut held = Vec::new();
        for _ in 0..8 {
            held.push(fx.pool.acquire().await.unwrap());
        }
        for conn in held.iter_mut() {
            let on: i64 = sqlx::query_scalar("PRAGMA recursive_triggers")
                .fetch_one(&mut **conn)
                .await
                .unwrap();
            assert_eq!(on, 1, "connection without recursive_triggers");
        }
    }

    #[tokio::test]
    async fn transition_waits_for_a_concurrent_writer_instead_of_busy_snapshot() {
        let fx = fixture().await;
        seed_app(&fx.pool, "app1", 10001).await;
        let (op, claim) = owned(&fx.pool, "app1").await;
        let id = op.operation_id.clone();

        // A second pool removes the unsound "did it take an idle connection?"
        // inference: the fixture pool never has to expose spare capacity for
        // the assertion. Open it before the blocker so its own migration
        // check is not competing for the write lock.
        let pool = crate::db::open(&fx._dir.path().join("migration.sqlite"))
            .await
            .unwrap();
        // Hold the single SQLite writer with an uncommitted lease insert, then
        // let a transition on that second pool try to start. An IMMEDIATE
        // transaction waits on busy_timeout; a deferred read-then-write would
        // fail with SQLITE_BUSY_SNAPSHOT once the blocker commits.
        let mut blocker = fx.pool.acquire().await.unwrap();
        let mut tx = blocker.begin_with("BEGIN IMMEDIATE").await.unwrap();
        sqlx::query(
            "INSERT INTO app_write_lease (id, app_id, instance_id, purpose, \
             acquired_at, heartbeat_at, expires_at) \
             VALUES ('blocker', 'app1', 'locker', 'test', 0, 0, ?1)",
        )
        .bind(now_ms() + 60_000)
        .execute(&mut *tx)
        .await
        .unwrap();

        let move_id = id.clone();
        let move_claim = claim.clone();
        let mut handle = tokio::spawn(async move {
            transition(&pool, &move_id, &move_claim, Phase::Fenced, None).await
        });

        // Small bounded settle: while the blocker holds the write lock the
        // transition must not complete. It may still be waiting for its first
        // poll on a loaded CI host; the real regression (a deferred
        // read-then-write surfacing SQLITE_BUSY_SNAPSHOT) is caught by the
        // final `Fenced` result after the commit.
        assert!(
            tokio::time::timeout(Duration::from_millis(250), &mut handle)
                .await
                .is_err(),
            "transition finished while the write lock was held"
        );
        tx.commit().await.unwrap();

        let fenced = handle.await.unwrap().unwrap();
        assert_eq!(fenced.phase, Phase::Fenced);
    }

    #[tokio::test]
    async fn journal_schema_has_no_secret_fields() {
        let fx = fixture().await;
        let columns: Vec<(i64, String, String, i64, Option<String>, i64)> =
            sqlx::query_as("PRAGMA table_info(app_migration)")
                .fetch_all(&fx.pool)
                .await
                .unwrap();
        let names: Vec<String> = columns.iter().map(|c| c.1.to_lowercase()).collect();
        for required in [
            "operation_id",
            "app_id",
            "slug",
            "dest_project_id",
            "dest_labels",
            "phase",
            "source_epoch",
            "fence_epoch",
            "manifest_digest",
            "destination_activated_at",
            "actor_uid",
            "actor_host",
            "created_at",
            "updated_at",
        ] {
            assert!(names.iter().any(|n| n == required), "missing {required}");
        }
        for banned in [
            "secret",
            "env",
            "cipher",
            "presign",
            "password",
            "token",
            "credential",
            "body",
        ] {
            assert!(
                !names.iter().any(|n| n.contains(banned)),
                "app_migration must not carry a {banned} column"
            );
        }
        let effect_columns: Vec<(i64, String, String, i64, Option<String>, i64)> =
            sqlx::query_as("PRAGMA table_info(app_migration_effect)")
                .fetch_all(&fx.pool)
                .await
                .unwrap();
        let effect_names: Vec<String> = effect_columns.iter().map(|c| c.1.to_lowercase()).collect();
        assert_eq!(
            effect_names,
            vec!["operation_id", "effect_key", "recorded_at", "detail"]
        );
    }

    #[tokio::test]
    async fn leases_expire_and_are_not_revived() {
        let fx = fixture().await;
        seed_app(&fx.pool, "app1", 10001).await;

        let lease = acquire_write_lease(&fx.pool, "app1", None, "server-a", "deploy", LEASE)
            .await
            .unwrap();
        assert_eq!(active_lease_count(&fx.pool, "app1").await.unwrap(), 1);
        assert!(heartbeat_write_lease(&fx.pool, &lease.id, LEASE)
            .await
            .unwrap());
        assert!(release_write_lease(&fx.pool, &lease.id).await.unwrap());
        assert!(!release_write_lease(&fx.pool, &lease.id).await.unwrap());

        let expired =
            acquire_write_lease(&fx.pool, "app1", None, "server-a", "cron", Duration::ZERO)
                .await
                .unwrap();
        assert_eq!(active_lease_count(&fx.pool, "app1").await.unwrap(), 0);
        assert!(!heartbeat_write_lease(&fx.pool, &expired.id, LEASE)
            .await
            .unwrap());
        assert!(wait_for_drain(&fx.pool, "app1", Duration::from_millis(0))
            .await
            .unwrap());

        // A fence epoch is monotonic across operations of the same app.
        let (op, claim) = owned(&fx.pool, "app1").await;
        let id = op.operation_id.clone();
        let fenced = set_fence(&fx.pool, &id, &claim).await.unwrap();
        assert_eq!(fenced.fence_epoch, Some(1));
        transition(&fx.pool, &id, &claim, Phase::RolledBack, None)
            .await
            .unwrap();
        clear_fence(&fx.pool, &id, &claim).await.unwrap();
        let (next, next_claim) = owned(&fx.pool, "app1").await;
        let next_fenced = set_fence(&fx.pool, &next.operation_id, &next_claim)
            .await
            .unwrap();
        assert_eq!(next_fenced.fence_epoch, Some(2));

        // An app that does not exist is a typed refusal, not a lease.
        assert!(matches!(
            acquire_write_lease(&fx.pool, "missing", None, "server-a", "deploy", LEASE)
                .await
                .unwrap_err(),
            WriteDenied::UnknownApp(_)
        ));
    }
    #[tokio::test]
    async fn stop_request_and_result_are_idempotent_and_fenced_only() {
        let fx = fixture().await;
        seed_app(&fx.pool, "app1", 10001).await;
        let (op, claim) = owned(&fx.pool, "app1").await;
        let id = op.operation_id.clone();

        // A stop cannot be requested before the fence.
        assert!(matches!(
            request_stop(&fx.pool, &id, &claim).await.unwrap_err(),
            TransitionError::PhaseMismatch { .. }
        ));
        set_fence(&fx.pool, &id, &claim).await.unwrap();

        let first = request_stop(&fx.pool, &id, &claim).await.unwrap();
        assert!(first.stop_requested_at.is_some());
        let second = request_stop(&fx.pool, &id, &claim).await.unwrap();
        assert_eq!(second.stop_requested_at, first.stop_requested_at);

        let pending = pending_stops(&fx.pool).await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].operation_id, id);
        assert_eq!(pending[0].slug, "app1");

        // Only exit 0 certifies; the result never advances the phase.
        assert!(
            complete_stop(&fx.pool, &id, Some(4), "Handoff, not a Preserve drain")
                .await
                .unwrap()
        );
        let done = get(&fx.pool, &id).await.unwrap().unwrap();
        assert_eq!(done.phase, Phase::Fenced);
        assert_eq!(done.stop_exit_code, Some(4));
        assert!(done.stop_completed_at.is_some());
        assert!(pending_stops(&fx.pool).await.unwrap().is_empty());
        // A second result is refused rather than overwriting the evidence.
        assert!(!complete_stop(&fx.pool, &id, Some(0), "late").await.unwrap());

        // A failed operation is not stamped by a late stop result.
        let (op2, claim2) = {
            let _ = fail(&fx.pool, &id, &claim, "rollback").await.unwrap();
            clear_fence(&fx.pool, &id, &claim).await.unwrap();
            owned(&fx.pool, "app1").await
        };
        set_fence(&fx.pool, &op2.operation_id, &claim2)
            .await
            .unwrap();
        request_stop(&fx.pool, &op2.operation_id, &claim2)
            .await
            .unwrap();
        fail(&fx.pool, &op2.operation_id, &claim2, "abort")
            .await
            .unwrap();
        assert!(!complete_stop(&fx.pool, &op2.operation_id, Some(0), "late")
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn receipt_is_bounded_and_carries_no_credentials() {
        let fx = fixture().await;
        seed_app(&fx.pool, "app1", 10001).await;
        let (op, claim) = owned(&fx.pool, "app1").await;
        let id = op.operation_id.clone();
        set_fence(&fx.pool, &id, &claim).await.unwrap();

        assert!(set_receipt(&fx.pool, &id, &claim, 0, "{}").await.is_err());
        assert!(set_receipt(&fx.pool, &id, &claim, 10, "not json")
            .await
            .is_err());
        assert!(set_receipt(&fx.pool, &id, &claim, 10, "[]").await.is_err());
        let receipt = serde_json::json!({
            "operationKey": "op-1",
            "projectId": "app1",
            "manifestKey": "exports/app1/manifest.json",
            "manifestSha256": "a".repeat(64),
            "objects": 1,
            "bytes": 10,
        });
        let stored = set_receipt(
            &fx.pool,
            &id,
            &claim,
            10,
            &serde_json::to_string(&receipt).unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(stored.manifest_size, Some(10));
        assert!(stored.receipt_json.is_some());
    }
    #[tokio::test]
    async fn a_writer_lease_guard_drains_the_fence_on_drop() {
        let fx = fixture().await;
        seed_app(&fx.pool, "app1", 10001).await;
        let guard = WriteLeaseGuard::acquire(
            &fx.pool,
            "app1",
            "deploy-test",
            "deploy",
            Duration::from_secs(60),
        )
        .await
        .unwrap();
        assert!(!guard.id().is_empty());
        let (op, claim) = owned(&fx.pool, "app1").await;
        set_fence(&fx.pool, &op.operation_id, &claim).await.unwrap();
        assert_eq!(active_lease_count(&fx.pool, "app1").await.unwrap(), 1);
        assert!(
            !wait_for_drain(&fx.pool, "app1", Duration::from_millis(50))
                .await
                .unwrap(),
            "the fence must wait for the admitted deploy"
        );
        assert!(matches!(
            WriteLeaseGuard::acquire(&fx.pool, "app1", "late", "deploy", Duration::from_secs(60))
                .await
                .unwrap_err(),
            WriteDenied::Migrating { .. }
        ));
        drop(guard);
        for _ in 0..50 {
            if active_lease_count(&fx.pool, "app1").await.unwrap() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            wait_for_drain(&fx.pool, "app1", Duration::from_secs(1))
                .await
                .unwrap(),
            "dropping the deploy lease must drain the fence"
        );
    }

    async fn failed_fenced(pool: &SqlitePool) -> (Operation, Claim) {
        let (op, claim) = owned(pool, "app1").await;
        let op = set_fence(pool, &op.operation_id, &claim).await.unwrap();
        // A stop request the exporter wrote before it failed; the serving
        // process never answered it (the failure is the stop timeout).
        let op = request_stop(pool, &op.operation_id, &claim).await.unwrap();
        assert!(pending_stop_for(pool, "app1").await.unwrap().is_some());
        let op = fail(pool, &op.operation_id, &claim, "the stop timed out")
            .await
            .unwrap();
        // These are export-only operations: no managed destination exists.
        sqlx::query("UPDATE app_migration SET dest_project_id = NULL WHERE operation_id = ?1")
            .bind(&op.operation_id)
            .execute(pool)
            .await
            .unwrap();
        (get(pool, &op.operation_id).await.unwrap().unwrap(), claim)
    }

    #[tokio::test]
    async fn operator_unfence_clears_a_terminal_operation_and_abandons_its_stop() {
        let fx = fixture().await;
        seed_app(&fx.pool, "app1", 10001).await;
        let (op, _claim) = failed_fenced(&fx.pool).await;
        let (completed_before,): (Option<i64>,) =
            sqlx::query_as("SELECT stop_completed_at FROM app_migration WHERE operation_id = ?1")
                .bind(&op.operation_id)
                .fetch_one(&fx.pool)
                .await
                .unwrap();
        assert_eq!(completed_before, None, "the stop was never answered");

        let cleared = unfence_terminal(&fx.pool, &op.operation_id).await.unwrap();
        assert_eq!(cleared.phase, Phase::Failed);
        let (state, marker): (String, Option<String>) = sqlx::query_as(
            "SELECT migration_state, migration_operation_id FROM app WHERE id = 'app1'",
        )
        .fetch_one(&fx.pool)
        .await
        .unwrap();
        assert_eq!(state, "none");
        assert_eq!(marker, None);
        assert!(
            pending_stop_for(&fx.pool, "app1").await.unwrap().is_none(),
            "the stop executor must never wake the app for an abandoned operation"
        );
        let (completed_after, detail): (Option<i64>, Option<String>) = sqlx::query_as(
            "SELECT stop_completed_at, stop_detail FROM app_migration WHERE operation_id = ?1",
        )
        .bind(&op.operation_id)
        .fetch_one(&fx.pool)
        .await
        .unwrap();
        assert!(completed_after.is_some(), "the abandoned stop is closed");
        assert!(detail.unwrap_or_default().contains("unfenced"));
        let events = events(&fx.pool, &op.operation_id).await.unwrap();
        assert!(
            events
                .last()
                .and_then(|event| event.detail.as_deref())
                .is_some_and(|detail| detail.contains("operator unfence")),
            "the clear is journaled: {events:?}"
        );
        // Admission is open again: a deploy could take a lease.
        assert!(matches!(
            admission(&fx.pool, "app1").await.unwrap(),
            Some(Admission::Open)
        ));

        // A second unfence reports the app is not fenced; it never reopens a
        // newer fence by accident.
        let err = unfence_terminal(&fx.pool, &op.operation_id)
            .await
            .unwrap_err();
        assert!(matches!(err, UnfenceError::NotFenced { .. }), "{err}");
    }

    #[tokio::test]
    async fn operator_unfence_refuses_when_the_destination_may_have_written() {
        let fx = fixture().await;
        seed_app(&fx.pool, "app1", 10001).await;
        let (op, _claim) = failed_fenced(&fx.pool).await;

        // A row shipped by #276 can have the activation marker without the
        // newer uncertainty column: it must still be refused.
        sqlx::query(
            "UPDATE app_migration SET destination_activated_at = 1 WHERE operation_id = ?1",
        )
        .bind(&op.operation_id)
        .execute(&fx.pool)
        .await
        .unwrap();
        let err = unfence_terminal(&fx.pool, &op.operation_id)
            .await
            .unwrap_err();
        assert!(
            matches!(err, UnfenceError::DestinationMayHaveWrites { .. }),
            "{err}"
        );
        let (state,): (String,) =
            sqlx::query_as("SELECT migration_state FROM app WHERE id = 'app1'")
                .fetch_one(&fx.pool)
                .await
                .unwrap();
        assert_eq!(state, "failed", "the source stays fenced");

        // The write-uncertainty marker alone is enough, even with no
        // activation marker (a lost activation response).
        sqlx::query(
            "UPDATE app_migration SET destination_activated_at = NULL, \
             destination_write_uncertain_at = 2 WHERE operation_id = ?1",
        )
        .bind(&op.operation_id)
        .execute(&fx.pool)
        .await
        .unwrap();
        let err = unfence_terminal(&fx.pool, &op.operation_id)
            .await
            .unwrap_err();
        assert!(
            matches!(err, UnfenceError::DestinationMayHaveWrites { .. }),
            "{err}"
        );
        let (state,): (String,) =
            sqlx::query_as("SELECT migration_state FROM app WHERE id = 'app1'")
                .fetch_one(&fx.pool)
                .await
                .unwrap();
        assert_eq!(state, "failed");

        // Any recorded managed destination is fail-closed even with no marker
        // and no deployment probe: it may hold imported or API-written data.
        sqlx::query(
            "UPDATE app_migration SET destination_activated_at = NULL, \
             destination_write_uncertain_at = NULL, dest_project_id = 'project-legacy' \
             WHERE operation_id = ?1",
        )
        .bind(&op.operation_id)
        .execute(&fx.pool)
        .await
        .unwrap();
        let err = unfence_terminal(&fx.pool, &op.operation_id)
            .await
            .unwrap_err();
        assert!(
            matches!(err, UnfenceError::DestinationMayHaveWrites { .. }),
            "{err}"
        );
    }

    #[tokio::test]
    async fn operator_unfence_refuses_a_live_or_completed_operation() {
        let fx = fixture().await;
        seed_app(&fx.pool, "app1", 10001).await;
        let (op, claim) = owned(&fx.pool, "app1").await;
        // Started: not terminal, marker open.
        let err = unfence_terminal(&fx.pool, &op.operation_id)
            .await
            .unwrap_err();
        assert!(matches!(err, UnfenceError::NotTerminal { .. }), "{err}");
        // Fenced: still live, still refused even with the marker set.
        set_fence(&fx.pool, &op.operation_id, &claim).await.unwrap();
        let err = unfence_terminal(&fx.pool, &op.operation_id)
            .await
            .unwrap_err();
        assert!(matches!(err, UnfenceError::NotTerminal { .. }), "{err}");
        let (state,): (String,) =
            sqlx::query_as("SELECT migration_state FROM app WHERE id = 'app1'")
                .fetch_one(&fx.pool)
                .await
                .unwrap();
        assert_eq!(state, "migrating", "a live fence is never cleared here");
        // Completed: the move happened; the source stays fenced for good.
        fail(&fx.pool, &op.operation_id, &claim, "cutover finished")
            .await
            .unwrap();
        sqlx::query("UPDATE app SET migration_state = 'complete' WHERE id = 'app1'")
            .execute(&fx.pool)
            .await
            .unwrap();
        let err = unfence_terminal(&fx.pool, &op.operation_id)
            .await
            .unwrap_err();
        assert!(matches!(err, UnfenceError::SourceMoved(_)), "{err}");
    }

    #[tokio::test]
    async fn operator_unfence_refuses_another_operation_and_live_leases() {
        let fx = fixture().await;
        seed_app(&fx.pool, "app1", 10001).await;
        let (op, claim) = failed_fenced(&fx.pool).await;

        // Another operation owns the marker (a newer fence replaced this one).
        sqlx::query("UPDATE app SET migration_operation_id = 'someone-else' WHERE id = 'app1'")
            .execute(&fx.pool)
            .await
            .unwrap();
        let err = unfence_terminal(&fx.pool, &op.operation_id)
            .await
            .unwrap_err();
        assert!(matches!(err, UnfenceError::FencedByAnother { .. }), "{err}");
        sqlx::query("UPDATE app SET migration_operation_id = ?1 WHERE id = 'app1'")
            .bind(&op.operation_id)
            .execute(&fx.pool)
            .await
            .unwrap();

        // A live lease holds admission open; unfencing would race it.
        sqlx::query(
            "INSERT INTO app_write_lease (id, app_id, operation_id, instance_id, purpose, \
             acquired_at, heartbeat_at, expires_at) VALUES ('lease1', 'app1', NULL, 'i', 'deploy', 0, 0, ?1)",
        )
        .bind(now_ms() + 60_000)
        .execute(&fx.pool)
        .await
        .unwrap();
        let err = unfence_terminal(&fx.pool, &op.operation_id)
            .await
            .unwrap_err();
        assert!(
            matches!(err, UnfenceError::LeasesActive { count: 1, .. }),
            "{err}"
        );
        sqlx::query("DELETE FROM app_write_lease WHERE id = 'lease1'")
            .execute(&fx.pool)
            .await
            .unwrap();
        unfence_terminal(&fx.pool, &op.operation_id).await.unwrap();
        let _ = claim;
    }

    async fn exported_op(pool: &SqlitePool) -> (Operation, Claim) {
        let (op, claim) = owned(pool, "app1").await;
        let op = set_fence(pool, &op.operation_id, &claim).await.unwrap();
        let op = request_stop(pool, &op.operation_id, &claim).await.unwrap();
        complete_stop(pool, &op.operation_id, Some(0), "certified stop")
            .await
            .unwrap();
        let op = transition(
            pool,
            &op.operation_id,
            &claim,
            Phase::Stopped,
            Some("stopped"),
        )
        .await
        .unwrap();
        let op = transition(
            pool,
            &op.operation_id,
            &claim,
            Phase::Exported,
            Some("exported"),
        )
        .await
        .unwrap();
        // `admin app export` never records a move destination.
        sqlx::query("UPDATE app_migration SET dest_project_id = NULL WHERE operation_id = ?1")
            .bind(&op.operation_id)
            .execute(pool)
            .await
            .unwrap();
        (get(pool, &op.operation_id).await.unwrap().unwrap(), claim)
    }

    async fn marker(pool: &SqlitePool) -> (String, Option<String>) {
        sqlx::query_as("SELECT migration_state, migration_operation_id FROM app WHERE id = 'app1'")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn rollback_from_exported_restores_serving_and_admission() {
        let fx = fixture().await;
        seed_app(&fx.pool, "app1", 10001).await;
        let (op, claim) = exported_op(&fx.pool).await;
        // The export CLI released its claim when it exited; the operator can
        // roll back without waiting out the TTL.
        assert!(release_claim(&fx.pool, &op.operation_id, &claim)
            .await
            .unwrap());

        let rolled = rollback_exported(&fx.pool, &op.operation_id, "operator-1")
            .await
            .unwrap();
        assert_eq!(rolled.phase, Phase::RolledBack);
        assert_eq!(marker(&fx.pool).await, ("none".to_string(), None));
        assert!(matches!(
            admission(&fx.pool, "app1").await.unwrap(),
            Some(Admission::Open)
        ));
        // A deploy could take a lease again: the source serves.
        assert!(acquire_write_lease(
            &fx.pool,
            "app1",
            None,
            "deploy",
            "deploy",
            Duration::from_secs(30)
        )
        .await
        .is_ok());
        let seen = events(&fx.pool, &op.operation_id).await.unwrap();
        let details: Vec<&str> = seen
            .iter()
            .filter_map(|event| event.detail.as_deref())
            .collect();
        assert!(
            details
                .iter()
                .any(|detail| detail.contains("abandoned by the operator")),
            "the rollback is journaled: {details:?}"
        );
        assert!(
            details
                .iter()
                .any(|detail| detail.contains("fence cleared")),
            "the clear is journaled: {details:?}"
        );
        assert_eq!(
            seen.last().map(|event| event.phase),
            Some(Phase::RolledBack)
        );
    }

    #[tokio::test]
    async fn rollback_exported_refuses_a_move_owned_exported_operation() {
        let fx = fixture().await;
        seed_app(&fx.pool, "app1", 10001).await;
        let (op, claim) = exported_op(&fx.pool).await;
        release_claim(&fx.pool, &op.operation_id, &claim)
            .await
            .unwrap();

        // Any move-owned fact refuses the convenience command, even while the
        // phase is still `exported`; it must not clear the fence.
        for update in [
            "dest_project_id = 'project-move'",
            "import_operation_key = 'outer-import-legacy'",
            "import_receipt_json = '{}'",
        ] {
            let sql = format!(
                "UPDATE app_migration SET destination_write_uncertain_at = NULL, \
                 destination_activated_at = NULL, dest_project_id = NULL, \
                 import_operation_key = NULL, import_receipt_json = NULL, {update} \
                 WHERE operation_id = ?1"
            );
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(&op.operation_id)
                .execute(&fx.pool)
                .await
                .unwrap();
            let err = rollback_exported(&fx.pool, &op.operation_id, "operator-1")
                .await
                .unwrap_err();
            assert!(
                matches!(err, RollbackError::MoveOwned { .. }),
                "{update}: {err}"
            );
            let stored = get(&fx.pool, &op.operation_id).await.unwrap().unwrap();
            assert_eq!(stored.phase, Phase::Exported);
            assert_eq!(marker(&fx.pool).await.0, "migrating");
        }
    }

    #[tokio::test]
    async fn common_cas_refuses_legacy_import_evidence_on_a_failed_row() {
        let fx = fixture().await;
        seed_app(&fx.pool, "app1", 10001).await;
        let (op, _claim) = failed_fenced(&fx.pool).await;
        for (column, value) in [
            ("import_operation_key", "outer-import-legacy"),
            ("import_receipt_json", "{}"),
        ] {
            let sql = format!(
                "UPDATE app_migration SET import_operation_key = NULL, \
                 import_receipt_json = NULL, {column} = ?1 WHERE operation_id = ?2"
            );
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(value)
                .bind(&op.operation_id)
                .execute(&fx.pool)
                .await
                .unwrap();
            let err = unfence_terminal(&fx.pool, &op.operation_id)
                .await
                .unwrap_err();
            assert!(
                matches!(err, UnfenceError::DestinationMayHaveWrites { .. }),
                "{column}: {err}"
            );
            assert_eq!(marker(&fx.pool).await.0, "failed");
        }
    }

    #[tokio::test]
    async fn rollback_refuses_completed_and_other_phases() {
        let fx = fixture().await;
        seed_app(&fx.pool, "app1", 10001).await;
        let (op, claim) = exported_op(&fx.pool).await;
        for next in [Phase::Imported, Phase::Activated, Phase::Completed] {
            transition(&fx.pool, &op.operation_id, &claim, next, Some("cutover"))
                .await
                .unwrap();
        }
        let err = rollback_exported(&fx.pool, &op.operation_id, "operator-1")
            .await
            .unwrap_err();
        assert!(matches!(err, RollbackError::SourceMoved(_)), "{err}");
        assert_eq!(marker(&fx.pool).await.0, "complete");

        // A failed operation is not an exported abort (unfence handles it).
        seed_app(&fx.pool, "app2", 10002).await;
        let (op2, claim2) = owned(&fx.pool, "app2").await;
        let op2 = set_fence(&fx.pool, &op2.operation_id, &claim2)
            .await
            .unwrap();
        fail(&fx.pool, &op2.operation_id, &claim2, "broke")
            .await
            .unwrap();
        let err = rollback_exported(&fx.pool, &op2.operation_id, "operator-1")
            .await
            .unwrap_err();
        assert!(matches!(err, RollbackError::NotExported { .. }), "{err}");
    }

    #[tokio::test]
    async fn rollback_refuses_a_live_owner_a_foreign_fence_and_live_leases() {
        let fx = fixture().await;
        seed_app(&fx.pool, "app1", 10001).await;
        let (op, _claim) = exported_op(&fx.pool).await;
        // The export process still owns the operation.
        let err = rollback_exported(&fx.pool, &op.operation_id, "operator-1")
            .await
            .unwrap_err();
        assert!(matches!(err, RollbackError::OperationLive(_)), "{err}");

        // Another fence owns the marker (a newer operation).
        release_claim(
            &fx.pool,
            &op.operation_id,
            &Claim {
                instance_id: String::new(),
                generation: 0,
                expires_at: 0,
            },
        )
        .await
        .unwrap();
        // The real release happened above; force the marker to another owner.
        sqlx::query("UPDATE app SET migration_operation_id = 'someone-else' WHERE id = 'app1'")
            .execute(&fx.pool)
            .await
            .unwrap();
        let err = rollback_exported(&fx.pool, &op.operation_id, "operator-1")
            .await
            .unwrap_err();
        assert!(
            matches!(err, RollbackError::FencedByAnother { .. }),
            "{err}"
        );
        sqlx::query("UPDATE app SET migration_operation_id = ?1 WHERE id = 'app1'")
            .bind(&op.operation_id)
            .execute(&fx.pool)
            .await
            .unwrap();

        // A live lease holds admission open.
        sqlx::query(
            "INSERT INTO app_write_lease (id, app_id, operation_id, instance_id, purpose, \
             acquired_at, heartbeat_at, expires_at) VALUES ('lease1', 'app1', NULL, 'i', 'deploy', 0, 0, ?1)",
        )
        .bind(now_ms() + 60_000)
        .execute(&fx.pool)
        .await
        .unwrap();
        let err = rollback_exported(&fx.pool, &op.operation_id, "operator-1")
            .await
            .unwrap_err();
        assert!(
            matches!(err, RollbackError::LeasesActive { count: 1, .. }),
            "{err}"
        );
    }

    #[tokio::test]
    async fn rollback_is_idempotent_and_finishes_a_crashed_clear() {
        let fx = fixture().await;
        seed_app(&fx.pool, "app1", 10001).await;
        let (op, claim) = exported_op(&fx.pool).await;
        release_claim(&fx.pool, &op.operation_id, &claim)
            .await
            .unwrap();
        rollback_exported(&fx.pool, &op.operation_id, "operator-1")
            .await
            .unwrap();
        // Retry after a successful rollback: same phase, no error, fence open.
        let again = rollback_exported(&fx.pool, &op.operation_id, "operator-1")
            .await
            .unwrap();
        assert_eq!(again.phase, Phase::RolledBack);
        assert_eq!(marker(&fx.pool).await, ("none".to_string(), None));

        // Crash between the transition and the clear: the retry finishes the
        // clear through the terminal unfence path (the owner is gone).
        seed_app(&fx.pool, "app2", 10002).await;
        let (op2, claim2) = owned(&fx.pool, "app2").await;
        let op2 = set_fence(&fx.pool, &op2.operation_id, &claim2)
            .await
            .unwrap();
        complete_stop(&fx.pool, &op2.operation_id, Some(0), "certified")
            .await
            .unwrap();
        let op2 = transition(&fx.pool, &op2.operation_id, &claim2, Phase::Stopped, None)
            .await
            .unwrap();
        let op2 = transition(&fx.pool, &op2.operation_id, &claim2, Phase::Exported, None)
            .await
            .unwrap();
        transition(
            &fx.pool,
            &op2.operation_id,
            &claim2,
            Phase::RolledBack,
            Some("crashed after the transition"),
        )
        .await
        .unwrap();
        release_claim(&fx.pool, &op2.operation_id, &claim2)
            .await
            .unwrap();
        let (state,): (String,) =
            sqlx::query_as("SELECT migration_state FROM app WHERE id = 'app2'")
                .fetch_one(&fx.pool)
                .await
                .unwrap();
        assert_eq!(state, "migrating", "the crash left the fence set");
        let finished = rollback_exported(&fx.pool, &op2.operation_id, "operator-1")
            .await
            .unwrap();
        assert_eq!(finished.phase, Phase::RolledBack);
        let (state,): (String,) =
            sqlx::query_as("SELECT migration_state FROM app WHERE id = 'app2'")
                .fetch_one(&fx.pool)
                .await
                .unwrap();
        assert_eq!(state, "none");
    }
}
