//! Durable per-app console R2 mutation intents (stack spec §7 phase 4).
//!
//! The console R2 panel mutates app data through bucket-direct `cello r2 put`
//! / `cello r2 delete` calls. Neither the migration fence's admission check
//! nor a stopped fleet settles a request that was already admitted: a client
//! disconnect, a timed-out child, a killed server or a lost acknowledgement
//! can still let that remote write settle after an export certified the
//! source snapshot.
//!
//! This module is the restart-durable barrier for that seam. One create-only
//! row is armed in the same immediate transaction that re-reads
//! `app.migration_state`, immediately before the child starts, and it is
//! deleted only on a definitive positive acknowledgement or a spawn failure
//! that proves nothing was sent. Every other outcome (timeout, signal,
//! non-zero exit, cancellation, restart) leaves the row armed on purpose; no
//! time delay, list/HEAD read, process death or unfence clears it.
//!
//! Ordering with [`crate::apps::migration::set_fence`]: both use one
//! `BEGIN IMMEDIATE` transaction, and [`arm`] admits only the marker `none`.
//! Whichever commits first orders the other — a fence committed first refuses
//! the arm without starting a child, and an arm committed first is visible to
//! the export's zero-intent certification read. Because the fence is durable
//! before that read, no new intent can appear after it.
//!
//! The row carries no key, bucket, object body, credential or destination:
//! certification only needs an operator-safe count. There is deliberately no
//! TTL cleanup and no force-forget path; an ambiguous intent is a hard cutover
//! block until its remote outcome is resolved against the certified snapshot.

use sqlx::SqlitePool;

use super::migration::WriteDenied;
use super::now_ms;

/// The two R2 backend verbs the console can launch against app data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Put,
    Delete,
}

impl Operation {
    fn as_str(self) -> &'static str {
        match self {
            Operation::Put => "put",
            Operation::Delete => "delete",
        }
    }
}

/// One armed backend write. The caller clears exactly this row after a
/// definitive acknowledgement; dropping the value clears nothing.
#[derive(Debug, Clone)]
pub struct Intent {
    app_id: String,
    intent_id: String,
}

impl Intent {
    /// The app this intent belongs to (safe to log; never a key).
    pub fn app_id(&self) -> &str {
        &self.app_id
    }
}

/// Arm one console R2 mutation under the app's durable fence ordering.
///
/// One immediate transaction re-reads the app and its admission marker, then
/// inserts the intent. A missing app is [`WriteDenied::UnknownApp`]; any
/// marker other than `none` (including a malformed value) is
/// [`WriteDenied::Migrating`] and refuses before a child exists. The caller
/// starts the `cello r2` child only after this returns.
pub async fn arm(
    pool: &SqlitePool,
    app_id: &str,
    operation: Operation,
) -> Result<Intent, WriteDenied> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let row: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT migration_state, migration_operation_id FROM app WHERE id = ?1")
            .bind(app_id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some((state, migration_operation_id)) = row else {
        tx.rollback().await?;
        return Err(WriteDenied::UnknownApp(app_id.to_string()));
    };
    if state != "none" {
        tx.rollback().await?;
        return Err(WriteDenied::Migrating {
            app_id: app_id.to_string(),
            operation_id: migration_operation_id,
        });
    }
    let intent_id = uuid::Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO app_data_intent (intent_id, app_id, operation, armed_at) \
         VALUES (?1, ?2, ?3, ?4)",
    )
    .bind(&intent_id)
    .bind(app_id)
    .bind(operation.as_str())
    .bind(now_ms())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Intent {
        app_id: app_id.to_string(),
        intent_id,
    })
}

/// Clear exactly the caller's own row after a definitive backend success.
///
/// A failed clear is reported to the caller and never retried implicitly: the
/// row stays armed, so a later export conservatively refuses certification
/// instead of claiming no mutation is outstanding.
pub async fn clear(pool: &SqlitePool, intent: &Intent) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM app_data_intent WHERE intent_id = ?1 AND app_id = ?2")
        .bind(&intent.intent_id)
        .bind(&intent.app_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// How many console R2 mutations for this app still have an unsettled
/// outcome. Only a count is returned; no key, bucket or body is exposed.
pub async fn unsettled(pool: &SqlitePool, app_id: &str) -> anyhow::Result<u64> {
    let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM app_data_intent WHERE app_id = ?1")
        .bind(app_id)
        .fetch_one(pool)
        .await?;
    Ok(count.max(0) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Fixture {
        _dir: tempfile::TempDir,
        pool: SqlitePool,
    }

    async fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("intent.sqlite"))
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO user (id, email, lastActiveAt, createdAt, updatedAt) \
             VALUES ('u1', 'u1@example.com', 0, 0, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO app (id, slug, owner_id, uid, last_activity_at, created_at) \
             VALUES ('app1', 'app1', 'u1', 10001, 0, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        Fixture { _dir: dir, pool }
    }

    async fn fence(pool: &SqlitePool, app_id: &str) -> crate::apps::migration::Operation {
        use crate::apps::migration::{claim, create, set_fence, NewOperation};
        let labels = json!({ "outer.owner": "u1", "outer.app": app_id });
        let op = create(
            pool,
            &NewOperation {
                app_id,
                destination: "noite",
                dest_project_id: Some("project-1"),
                dest_labels: &labels,
                actor_uid: 1000,
                actor_host: "test-host",
            },
            None,
        )
        .await
        .unwrap();
        let claim = claim(
            pool,
            &op.operation_id,
            "server-a",
            std::time::Duration::from_secs(60),
        )
        .await
        .unwrap();
        set_fence(pool, &op.operation_id, &claim).await.unwrap()
    }

    #[tokio::test]
    async fn arm_clears_and_counts_only_its_own_app() {
        let fx = fixture().await;
        sqlx::query(
            "INSERT INTO app (id, slug, owner_id, uid, last_activity_at, created_at) \
             VALUES ('app2', 'app2', 'u1', 10002, 0, 0)",
        )
        .execute(&fx.pool)
        .await
        .unwrap();
        let first = arm(&fx.pool, "app1", Operation::Put).await.unwrap();
        let other = arm(&fx.pool, "app2", Operation::Delete).await.unwrap();
        assert_eq!(unsettled(&fx.pool, "app1").await.unwrap(), 1);
        clear(&fx.pool, &first).await.unwrap();
        assert_eq!(unsettled(&fx.pool, "app1").await.unwrap(), 0);
        assert_eq!(
            unsettled(&fx.pool, "app2").await.unwrap(),
            1,
            "another app's intent is untouched"
        );
        clear(&fx.pool, &other).await.unwrap();
    }

    #[tokio::test]
    async fn a_committed_fence_refuses_the_arm_before_the_child() {
        let fx = fixture().await;
        fence(&fx.pool, "app1").await;
        let error = arm(&fx.pool, "app1", Operation::Put).await.unwrap_err();
        assert!(
            matches!(error, WriteDenied::Migrating { .. }),
            "a fenced app must be a typed refusal: {error:?}"
        );
        assert_eq!(unsettled(&fx.pool, "app1").await.unwrap(), 0);
    }

    #[tokio::test]
    async fn a_missing_app_refuses_before_arming() {
        let fx = fixture().await;
        let error = arm(&fx.pool, "gone", Operation::Delete).await.unwrap_err();
        assert!(
            matches!(error, WriteDenied::UnknownApp(_)),
            "a missing app must be a typed refusal: {error:?}"
        );
        assert_eq!(unsettled(&fx.pool, "gone").await.unwrap(), 0);
    }

    #[tokio::test]
    async fn an_armed_intent_survives_a_later_fence() {
        let fx = fixture().await;
        let intent = arm(&fx.pool, "app1", Operation::Put).await.unwrap();
        assert_eq!(unsettled(&fx.pool, "app1").await.unwrap(), 1);
        fence(&fx.pool, "app1").await;
        // Setting the fence does not settle or clear the earlier write: its
        // remote outcome is still unknown, so certification must keep seeing it.
        assert_eq!(unsettled(&fx.pool, "app1").await.unwrap(), 1);
        clear(&fx.pool, &intent).await.unwrap();
        assert_eq!(unsettled(&fx.pool, "app1").await.unwrap(), 0);
    }
}
