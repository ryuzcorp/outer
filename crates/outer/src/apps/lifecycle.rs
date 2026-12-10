//! Durable admission for destructive app lifecycle operations (stack spec §7).
//!
//! Delete, rename and platform switch move prefixes, local dirs and external
//! claims that the migration journal may still need. They take a row in
//! [`app_lifecycle_op`] and `app.lifecycle_operation_id` in one immediate
//! transaction, after checking the app's migration marker and journal — and
//! migration creation/fence check the same identity inside their own immediate
//! transaction. Neither side can slip in after the other has admitted.
//!
//! This module does **not** certify a purge and does not replace the migration
//! fence's Preserve stop, leases or data/Git intent gates. It supplies the
//! cross-process exclusion and the held/retention refusals a destructive
//! caller must pass before its first effect, plus the exact retry identity
//! that lets a crashed operation resume without a TTL or a broad manual clear.
//!
//! Source retention is fail-closed in this slice: every app named by a
//! completed journal row (and every live or uncertain incident) refuses
//! destructive purge/rename/switch. There is no per-app expiry and no manual
//! waiver. True source-retention finalization — every app moved and verified,
//! seven quiet days after the last move or incident, and the ingress handoff —
//! is phase-4 gating work, not this slice.

use sqlx::{SqliteConnection, SqlitePool};

const TERMINAL_PHASES: [&str; 3] = ["completed", "rolled_back", "failed"];

/// One admitted destructive operation. The row is deleted with the terminal
/// app effect; a surviving row is a suspended operation to resume.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct Operation {
    pub operation_id: String,
    pub app_id: String,
    pub kind: String,
    pub slug: String,
    pub source_key: String,
    pub target_slug: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Cross-process execution guard for one admitted operation.
///
/// The durable row says the operation is suspended and resumable; this local
/// file lock says one process is currently executing it. It is not a TTL: the
/// kernel releases it when the process exits or crashes, so an exact-key retry
/// resumes immediately after a crash while two live retries cannot both delete
/// prefixes. Outer's SQLite and bucket work run on one host, so a local lock
/// is the same scope as the journal.
///
/// The lock lives under `<data_dir>/lifecycle/`; an operator CLI must run as
/// the service user (or a user that can write that directory). A root-run CLI
/// can create a root-owned lock directory the server cannot use.
///
/// The lock bounds one executing process, not remote effect settlement. Its
/// release (normal exit, crash or `SIGKILL`) neither cancels nor waits for an
/// already-sent hosted/CF/prefix effect, and it is never read as proof that one
/// completed. The durable lifecycle row survives and the exact-key retry
/// re-runs the operation's idempotent effects; an uncertain result is settled
/// by that retry, not by the lock's disappearance. Late remote effects and any
/// slug quarantine window remain separate documented gaps; this lock gives no
/// guarantee about them.
#[derive(Debug)]
pub struct RunGuard {
    #[cfg(unix)]
    _file: std::fs::File,
}

impl RunGuard {
    pub fn acquire(lock_dir: &std::path::Path, operation_id: &str) -> Result<Self, Refusal> {
        #[cfg(not(unix))]
        {
            let _ = (lock_dir, operation_id);
            return Ok(Self {});
        }
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            let dir = lock_dir.join("lifecycle");
            std::fs::create_dir_all(&dir).map_err(anyhow::Error::from)?;
            let path = dir.join(format!("{operation_id}.run"));
            let file = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(&path)
                .map_err(anyhow::Error::from)?;
            // SAFETY: `file` owns the descriptor for the duration of the call
            // and for as long as the returned guard lives.
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc != 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EWOULDBLOCK)
                    || err.raw_os_error() == Some(libc::EAGAIN)
                {
                    return Err(Refusal::OperationLive {
                        operation_id: operation_id.to_string(),
                    });
                }
                return Err(Refusal::Internal(anyhow::Error::from(err)));
            }
            Ok(Self { _file: file })
        }
    }
}

/// What a destructive caller is about to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Purge,
    Rename,
    Switch,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Purge => "purge",
            Kind::Rename => "rename",
            Kind::Switch => "switch",
        }
    }
}

/// Why admission or a held check refused.
#[derive(Debug, thiserror::Error)]
pub enum Refusal {
    #[error("app {0:?} does not exist")]
    UnknownApp(String),
    #[error("app {app_id:?} is no longer {slug:?} (it is {actual:?})")]
    StaleKey {
        app_id: String,
        slug: String,
        actual: String,
    },
    #[error("app {app_id:?} already has suspended lifecycle operation {operation_id:?}")]
    LifecycleHeld {
        app_id: String,
        operation_id: String,
    },
    #[error("app {app_id:?} already has a different lifecycle operation {operation_id:?}")]
    Conflict {
        app_id: String,
        operation_id: String,
    },
    #[error("rename for app {app_id:?} names no target slug")]
    TargetMissing { app_id: String },
    #[error("rename target {slug:?} already names a live app")]
    TargetTaken { slug: String },
    #[error("rename target {slug:?} is reserved by {holder}")]
    TargetReserved { slug: String, holder: String },
    #[error("app {app_id:?} has live migration operation {operation_id:?}")]
    LiveMigration {
        app_id: String,
        operation_id: Option<String>,
    },
    #[error("app {app_id:?} is fenced by migration operation {operation_id:?}")]
    Fenced {
        app_id: String,
        operation_id: Option<String>,
    },
    #[error(
        "app {app_id:?} is retained: source-retention finalization is not available in this \
         slice, so a completed move's source stays fail-closed"
    )]
    RetentionLocked { app_id: String },
    #[error("app {app_id:?} has an open migration incident {operation_id:?}: {detail}")]
    IncidentOpen {
        app_id: String,
        operation_id: Option<String>,
        detail: String,
    },
    #[error(
        "app {app_id:?} cannot be renamed: a completed move keeps its source fenced and owned"
    )]
    UnsupportedRename { app_id: String },
    #[error(
        "app {app_id:?} cannot be switched back: a completed move is purged after the global \
         retention finalization, never routed against stale source data"
    )]
    UnsupportedSwitch { app_id: String },
    #[error("lifecycle operation {operation_id:?} is running in another process")]
    OperationLive { operation_id: String },
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

impl From<sqlx::Error> for Refusal {
    fn from(err: sqlx::Error) -> Self {
        Refusal::Internal(err.into())
    }
}

type AppAdmissionRow = (String, String, String, Option<String>, Option<String>);

#[derive(Debug, sqlx::FromRow)]
struct MigrationRow {
    operation_id: String,
    phase: String,
    dest_project_id: Option<String>,
    destination_activated_at: Option<i64>,
    destination_write_uncertain_at: Option<i64>,
    import_operation_key: Option<String>,
    import_receipt_json: Option<String>,
}

impl MigrationRow {
    fn is_live(&self) -> bool {
        !TERMINAL_PHASES.contains(&self.phase.as_str())
    }

    /// The journal facts that say the destination may already have accepted
    /// writes. A held edge state is not proof of the opposite.
    fn destination_evidence(&self) -> bool {
        self.dest_project_id.is_some()
            || self.destination_activated_at.is_some()
            || self.destination_write_uncertain_at.is_some()
            || self.import_operation_key.is_some()
            || self.import_receipt_json.is_some()
    }
}

/// The exact resume key. A unit separator keeps the fields unambiguous; slugs
/// cannot contain control characters.
pub fn source_key(app_id: &str, slug: &str, kind: Kind, target_slug: Option<&str>) -> String {
    format!(
        "{app_id}\u{1f}{slug}\u{1f}{}\u{1f}{}",
        kind.as_str(),
        target_slug.unwrap_or("")
    )
}

/// Read the app's suspended lifecycle operation, if any.
pub async fn operation_for(pool: &SqlitePool, app_id: &str) -> anyhow::Result<Option<Operation>> {
    let row: Option<Operation> = sqlx::query_as(
        "SELECT operation_id, app_id, kind, slug, source_key, target_slug, created_at, updated_at \
         FROM app_lifecycle_op WHERE app_id = ?1",
    )
    .bind(app_id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

/// Admit one destructive operation, or resume the exact suspended one.
///
/// The caller must commit to one `kind` and one key for the operation's whole
/// life. A retry with the same app + slug + kind (+ target) returns the stored
/// row; any other key is a conflict and gets no effects. The optional
/// `requested` id lets an operator pin the id for a later retry.
pub async fn admit(
    pool: &SqlitePool,
    app_id: &str,
    slug: &str,
    kind: Kind,
    target_slug: Option<&str>,
    requested: Option<&str>,
) -> Result<Operation, Refusal> {
    if let Some(id) = requested {
        if uuid::Uuid::parse_str(id).is_err() {
            return Err(Refusal::Internal(anyhow::anyhow!(
                "lifecycle operation id {id:?} is not a uuid"
            )));
        }
    }
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let row: Option<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT slug, migration_state, lifecycle_operation_id FROM app WHERE id = ?1",
    )
    .bind(app_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((actual_slug, _state, lifecycle_op)) = row else {
        tx.rollback().await?;
        return Err(Refusal::UnknownApp(app_id.to_string()));
    };
    if actual_slug != slug {
        tx.rollback().await?;
        return Err(Refusal::StaleKey {
            app_id: app_id.to_string(),
            slug: slug.to_string(),
            actual: actual_slug,
        });
    }
    let key = source_key(app_id, slug, kind, target_slug);
    if let Some(existing_id) = lifecycle_op {
        let existing = operation_by_id_conn(&mut tx, &existing_id)
            .await?
            .ok_or_else(|| {
                Refusal::Internal(anyhow::anyhow!(
                    "app {app_id} names missing lifecycle operation {existing_id}"
                ))
            })?;
        if existing.app_id != app_id
            || existing.kind != kind.as_str()
            || existing.source_key != key
            || existing.target_slug.as_deref() != target_slug
            || requested.is_some_and(|id| id != existing.operation_id)
        {
            tx.rollback().await?;
            return Err(Refusal::Conflict {
                app_id: app_id.to_string(),
                operation_id: existing.operation_id,
            });
        }
        tx.commit().await?;
        return Ok(existing);
    }
    if let Some(id) = requested {
        if let Some(existing) = operation_by_id_conn(&mut tx, id).await? {
            tx.rollback().await?;
            if existing.app_id == app_id
                && existing.kind == kind.as_str()
                && existing.source_key == key
                && existing.target_slug.as_deref() == target_slug
            {
                return Ok(existing);
            }
            return Err(Refusal::Conflict {
                app_id: app_id.to_string(),
                operation_id: existing.operation_id,
            });
        }
    }
    screen_conn(&mut tx, app_id, slug, kind, None).await?;
    let now = crate::apps::now_ms();
    if kind == Kind::Rename {
        let target = target_slug.ok_or(Refusal::TargetMissing {
            app_id: app_id.to_string(),
        })?;
        if target == slug {
            return Err(Refusal::TargetReserved {
                slug: target.to_string(),
                holder: format!("app {app_id:?}'s current slug"),
            });
        }
        let live: Option<String> = sqlx::query_scalar("SELECT id FROM app WHERE slug = ?1")
            .bind(target)
            .fetch_optional(&mut *tx)
            .await?;
        if live.is_some() {
            return Err(Refusal::TargetTaken {
                slug: target.to_string(),
            });
        }
        let [fleets, git, backups] = super::cleanup_prefixes(target);
        let held: Option<String> = sqlx::query_scalar(
            "SELECT prefix FROM prefix_cleanup WHERE prefix IN (?1, ?2, ?3) ORDER BY prefix LIMIT 1",
        )
        .bind(&fleets)
        .bind(&git)
        .bind(&backups)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(prefix) = held {
            return Err(Refusal::TargetReserved {
                slug: target.to_string(),
                holder: format!("pending cleanup {prefix:?}"),
            });
        }
        let other: Option<String> = sqlx::query_scalar(
            "SELECT operation_id FROM app_lifecycle_op WHERE target_slug = ?1 LIMIT 1",
        )
        .bind(target)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(operation_id) = other {
            return Err(Refusal::TargetReserved {
                slug: target.to_string(),
                holder: format!("lifecycle operation {operation_id}"),
            });
        }
        // Reserve the target atomically with the operation identity. A create
        // or another rename that wins the race either sees these rows or
        // commits first and is seen by the live-app check above.
        for prefix in [&fleets, &git, &backups] {
            sqlx::query(
                "INSERT INTO prefix_cleanup (prefix, reason, created_at)                  VALUES (?1, 'rename-target', ?2)",
            )
            .bind(prefix)
            .bind(now)
            .execute(&mut *tx)
            .await?;
        }
    }
    let operation_id = requested
        .map(str::to_string)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    sqlx::query(
        "INSERT INTO app_lifecycle_op \
         (operation_id, app_id, kind, slug, source_key, target_slug, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
    )
    .bind(&operation_id)
    .bind(app_id)
    .bind(kind.as_str())
    .bind(slug)
    .bind(&key)
    .bind(target_slug)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    let marked = sqlx::query(
        "UPDATE app SET lifecycle_operation_id = ?1 \
         WHERE id = ?2 AND lifecycle_operation_id IS NULL AND slug = ?3",
    )
    .bind(&operation_id)
    .bind(app_id)
    .bind(slug)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if marked != 1 {
        tx.rollback().await?;
        return Err(Refusal::Conflict {
            app_id: app_id.to_string(),
            operation_id,
        });
    }
    tx.commit().await?;
    Ok(Operation {
        operation_id,
        app_id: app_id.to_string(),
        kind: kind.as_str().to_string(),
        slug: slug.to_string(),
        source_key: key,
        target_slug: target_slug.map(str::to_string),
        created_at: now,
        updated_at: now,
    })
}

/// Preflight a purge that may resume this app's own suspended purge. A
/// suspended rename or switch is still a hard refusal; only the exact
/// app+slug+purge identity is allowed through.
pub async fn precheck_purge(pool: &SqlitePool, app_id: &str, slug: &str) -> Result<(), Refusal> {
    let mut conn = pool.acquire().await?;
    let op: Option<(String, String, String)> = sqlx::query_as(
        "SELECT operation_id, kind, source_key FROM app_lifecycle_op WHERE app_id = ?1",
    )
    .bind(app_id)
    .fetch_optional(&mut *conn)
    .await?;
    let expected = source_key(app_id, slug, Kind::Purge, None);
    let allow = op
        .as_ref()
        .filter(|(_, kind, key)| kind == Kind::Purge.as_str() && *key == expected)
        .map(|(operation_id, _, _)| operation_id.as_str());
    screen_conn(&mut conn, app_id, slug, Kind::Purge, allow).await
}

/// Complete a lifecycle operation: remove the row and clear the app's
/// admission column. Idempotent; safe in the transaction that performs the
/// terminal app effect.
pub async fn finish_conn(
    conn: &mut SqliteConnection,
    operation_id: &str,
    app_id: &str,
) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM app_lifecycle_op WHERE operation_id = ?1 AND app_id = ?2")
        .bind(operation_id)
        .bind(app_id)
        .execute(&mut *conn)
        .await?;
    sqlx::query(
        "UPDATE app SET lifecycle_operation_id = NULL \
         WHERE id = ?1 AND lifecycle_operation_id = ?2",
    )
    .bind(app_id)
    .bind(operation_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Delete the app row for an admitted purge, in the caller's transaction.
/// Verifies the exact operation key and slug before touching the row, so a
/// retry cannot delete another owner that reused the slug.
pub(crate) async fn delete_admitted_conn(
    conn: &mut SqliteConnection,
    app_id: &str,
    operation_id: &str,
) -> anyhow::Result<bool> {
    let row: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT slug, lifecycle_operation_id FROM app WHERE id = ?1")
            .bind(app_id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some((slug, admitted)) = row else {
        // Nothing to delete; drop only this app's own suspended identity.
        sqlx::query("DELETE FROM app_lifecycle_op WHERE operation_id = ?1 AND app_id = ?2")
            .bind(operation_id)
            .bind(app_id)
            .execute(&mut *conn)
            .await?;
        return Ok(false);
    };
    if admitted.as_deref() != Some(operation_id) {
        anyhow::bail!("app {app_id:?} is not admitted by lifecycle operation {operation_id:?}");
    }
    let op = operation_by_id_conn(conn, operation_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("lifecycle operation {operation_id} vanished"))?;
    let expected = source_key(app_id, &slug, Kind::Purge, None);
    if op.app_id != app_id || op.kind != Kind::Purge.as_str() || op.source_key != expected {
        anyhow::bail!(
            "lifecycle operation {operation_id:?} does not own app {app_id:?} at {slug:?}"
        );
    }
    let deleted = sqlx::query("DELETE FROM app WHERE id = ?1")
        .bind(app_id)
        .execute(&mut *conn)
        .await?
        .rows_affected();
    sqlx::query("DELETE FROM slug_redirect WHERE slug = ?1 OR renamed_to = ?1")
        .bind(&slug)
        .execute(&mut *conn)
        .await?;
    finish_conn(conn, operation_id, app_id).await?;
    Ok(deleted > 0)
}

async fn operation_by_id_conn(
    conn: &mut SqliteConnection,
    operation_id: &str,
) -> anyhow::Result<Option<Operation>> {
    let row: Option<Operation> = sqlx::query_as(
        "SELECT operation_id, app_id, kind, slug, source_key, target_slug, created_at, updated_at \
         FROM app_lifecycle_op WHERE operation_id = ?1",
    )
    .bind(operation_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row)
}

/// The shared held/retention screen. `allow_lifecycle` is the caller's own
/// admitted id, if any; every other live lifecycle operation refuses.
pub(crate) async fn screen_conn(
    conn: &mut SqliteConnection,
    app_id: &str,
    slug: &str,
    kind: Kind,
    allow_lifecycle: Option<&str>,
) -> Result<(), Refusal> {
    let row: Option<AppAdmissionRow> = sqlx::query_as(
        "SELECT id, slug, migration_state, migration_operation_id, lifecycle_operation_id \
         FROM app WHERE id = ?1",
    )
    .bind(app_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((_, actual_slug, state, migration_op, lifecycle_op)) = row else {
        return Err(Refusal::UnknownApp(app_id.to_string()));
    };
    if actual_slug != slug {
        return Err(Refusal::StaleKey {
            app_id: app_id.to_string(),
            slug: slug.to_string(),
            actual: actual_slug,
        });
    }
    if let Some(live) = lifecycle_op {
        if allow_lifecycle != Some(live.as_str()) {
            return Err(Refusal::LifecycleHeld {
                app_id: app_id.to_string(),
                operation_id: live,
            });
        }
    }
    match state.as_str() {
        "none" => {}
        "complete" if kind == Kind::Purge => {}
        "complete" if kind == Kind::Rename => {
            return Err(Refusal::UnsupportedRename {
                app_id: app_id.to_string(),
            })
        }
        "complete" => {
            return Err(Refusal::UnsupportedSwitch {
                app_id: app_id.to_string(),
            })
        }
        "failed" => {
            return Err(Refusal::IncidentOpen {
                app_id: app_id.to_string(),
                operation_id: migration_op,
                detail: "the migration fence is failed; unfence or roll it back first".into(),
            })
        }
        _ => {
            return Err(Refusal::LiveMigration {
                app_id: app_id.to_string(),
                operation_id: migration_op,
            })
        }
    }

    let rows: Vec<MigrationRow> = sqlx::query_as(
        "SELECT operation_id, phase, dest_project_id, destination_activated_at, \
                destination_write_uncertain_at, import_operation_key, import_receipt_json \
         FROM app_migration WHERE app_id = ?1 ORDER BY created_at DESC",
    )
    .bind(app_id)
    .fetch_all(&mut *conn)
    .await?;
    if let Some(live) = rows.iter().find(|row| row.is_live()) {
        return Err(Refusal::LiveMigration {
            app_id: app_id.to_string(),
            operation_id: Some(live.operation_id.clone()),
        });
    }
    if state == "complete" && !rows.iter().any(|row| row.phase == "completed") {
        return Err(Refusal::IncidentOpen {
            app_id: app_id.to_string(),
            operation_id: migration_op.clone(),
            detail: "the complete marker has no completed journal row".into(),
        });
    }
    for row in &rows {
        match row.phase.as_str() {
            "completed" => {
                if kind != Kind::Purge {
                    return Err(match kind {
                        Kind::Rename => Refusal::UnsupportedRename {
                            app_id: app_id.to_string(),
                        },
                        Kind::Switch => Refusal::UnsupportedSwitch {
                            app_id: app_id.to_string(),
                        },
                        Kind::Purge => unreachable!("guarded above"),
                    });
                }
                return Err(Refusal::RetentionLocked {
                    app_id: app_id.to_string(),
                });
            }
            "failed" if row.destination_evidence() => {
                return Err(Refusal::IncidentOpen {
                    app_id: app_id.to_string(),
                    operation_id: Some(row.operation_id.clone()),
                    detail: "the destination may have accepted writes".into(),
                })
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn pool() -> (tempfile::TempDir, SqlitePool, String) {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("outer.sqlite"))
            .await
            .unwrap();
        let owner = crate::apps::ensure_account(&pool, "ana@example.com")
            .await
            .unwrap();
        let app = crate::apps::create(
            &pool,
            &owner,
            "groceries",
            None,
            &crate::apps::Allocation {
                uid_range: (210_000, 210_009),
                port_range: (18_000, 18_099),
            },
            crate::limits::app_limit(""),
        )
        .await
        .unwrap();
        (dir, pool, app.id)
    }

    #[tokio::test]
    async fn same_key_retry_resumes_and_other_keys_conflict() {
        let (_dir, pool, app_id) = pool().await;
        let first = admit(
            &pool,
            &app_id,
            "groceries",
            Kind::Purge,
            None,
            Some("11111111-1111-4111-8111-111111111111"),
        )
        .await
        .unwrap();
        let again = admit(
            &pool,
            &app_id,
            "groceries",
            Kind::Purge,
            None,
            Some("11111111-1111-4111-8111-111111111111"),
        )
        .await
        .unwrap();
        assert_eq!(first.operation_id, again.operation_id);
        let other = admit(
            &pool,
            &app_id,
            "groceries",
            Kind::Rename,
            Some("pantry"),
            None,
        )
        .await
        .unwrap_err();
        assert!(matches!(other, Refusal::Conflict { .. }), "{other}");
        let stale = admit(&pool, &app_id, "other", Kind::Purge, None, None)
            .await
            .unwrap_err();
        assert!(matches!(stale, Refusal::StaleKey { .. }), "{stale}");
        let _ = _dir;
    }

    #[tokio::test]
    async fn a_live_migration_refuses_lifecycle_admission() {
        let (_dir, pool, app_id) = pool().await;
        sqlx::query(
            "INSERT INTO app_migration \
             (operation_id, app_id, slug, destination, phase, actor_uid, actor_host, \
              created_at, updated_at) \
             VALUES ('op-live', ?1, 'groceries', 'artifact', 'started', 1, 'test', 1, 1)",
        )
        .bind(&app_id)
        .execute(&pool)
        .await
        .unwrap();
        let err = admit(&pool, &app_id, "groceries", Kind::Purge, None, None)
            .await
            .unwrap_err();
        assert!(matches!(err, Refusal::LiveMigration { .. }), "{err}");
    }

    #[tokio::test]
    async fn completed_source_stays_fail_closed() {
        let (_dir, pool, app_id) = pool().await;
        sqlx::query(
            "INSERT INTO app_migration \
             (operation_id, app_id, slug, destination, dest_project_id, phase, actor_uid, \
              actor_host, created_at, updated_at, destination_activated_at) \
             VALUES ('op-done', ?1, 'groceries', 'noite', 'h-1', 'completed', 1, 'test', 1, 1, 1)",
        )
        .bind(&app_id)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE app SET migration_state = 'complete', migration_operation_id = 'op-done', \
             platform = 'noite', noite_project_id = 'h-1' WHERE id = ?1",
        )
        .bind(&app_id)
        .execute(&pool)
        .await
        .unwrap();
        for _ in 0..2 {
            let err = admit(&pool, &app_id, "groceries", Kind::Purge, None, None)
                .await
                .unwrap_err();
            assert!(matches!(err, Refusal::RetentionLocked { .. }), "{err}");
        }
    }

    #[tokio::test]
    async fn preflight_allows_only_this_apps_exact_purge() {
        let (_dir, pool, app_id) = pool().await;
        let op = admit(&pool, &app_id, "groceries", Kind::Purge, None, None)
            .await
            .unwrap();
        precheck_purge(&pool, &app_id, "groceries").await.unwrap();
        let err = precheck_purge(&pool, &app_id, "other").await.unwrap_err();
        assert!(matches!(err, Refusal::StaleKey { .. }), "{err}");
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        finish_conn(&mut tx, &op.operation_id, &app_id)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        admit(
            &pool,
            &app_id,
            "groceries",
            Kind::Rename,
            Some("pantry"),
            None,
        )
        .await
        .unwrap();
        let err = precheck_purge(&pool, &app_id, "groceries")
            .await
            .unwrap_err();
        assert!(matches!(err, Refusal::LifecycleHeld { .. }), "{err}");
    }

    #[tokio::test]
    async fn preflight_purge_refuses_a_retained_source() {
        let (_dir, pool, app_id) = pool().await;
        sqlx::query(
            "INSERT INTO app_migration \
             (operation_id, app_id, slug, destination, dest_project_id, phase, actor_uid, \
              actor_host, created_at, updated_at, destination_activated_at) \
             VALUES ('op-done', ?1, 'groceries', 'noite', 'h-1', 'completed', 1, 'test', 1, 1, 1)",
        )
        .bind(&app_id)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE app SET migration_state = 'complete', migration_operation_id = 'op-done' \
             WHERE id = ?1",
        )
        .bind(&app_id)
        .execute(&pool)
        .await
        .unwrap();
        let err = precheck_purge(&pool, &app_id, "groceries")
            .await
            .unwrap_err();
        assert!(matches!(err, Refusal::RetentionLocked { .. }), "{err}");
    }

    #[tokio::test]
    async fn app_row_delete_cascades_its_lifecycle_row() {
        let (_dir, pool, app_id) = pool().await;
        admit(&pool, &app_id, "groceries", Kind::Purge, None, None)
            .await
            .unwrap();
        sqlx::query("DELETE FROM app WHERE id = ?1")
            .bind(&app_id)
            .execute(&pool)
            .await
            .unwrap();
        assert!(operation_for(&pool, &app_id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn move_creation_and_lifecycle_admission_exclude_each_other_both_ways() {
        let (_dir, pool, app_id) = pool().await;
        let spec = crate::apps::migration::NewOperation {
            app_id: &app_id,
            destination: "artifact",
            dest_project_id: None,
            dest_labels: &serde_json::json!({}),
            actor_uid: 1,
            actor_host: "test",
        };
        // Lifecycle first: journal creation refuses under the same immediate
        // transaction instead of inserting a live move row.
        admit(&pool, &app_id, "groceries", Kind::Purge, None, None)
            .await
            .unwrap();
        let err = crate::apps::migration::create(&pool, &spec, None)
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                crate::apps::migration::CreateError::LifecycleHeld { .. }
            ),
            "{err}"
        );
        // Finish the suspended operation, then create the move first: the
        // lifecycle admission sees the live journal row and refuses.
        let op = operation_for(&pool, &app_id).await.unwrap().unwrap();
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        finish_conn(&mut tx, &op.operation_id, &app_id)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        crate::apps::migration::create(&pool, &spec, None)
            .await
            .unwrap();
        let err = admit(&pool, &app_id, "groceries", Kind::Purge, None, None)
            .await
            .unwrap_err();
        assert!(matches!(err, Refusal::LiveMigration { .. }), "{err}");
    }
}
