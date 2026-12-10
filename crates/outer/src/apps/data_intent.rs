//! Durable per-app console mutation intents (stack spec §7 phase 4).
//!
//! The console R2 panel mutates app data through bucket-direct `cello r2 put`
//! / `cello r2 delete` calls, and the D1 panel mutates it through `cello d1
//! execute`, which sends the SQL to a live fleet node. Neither the migration
//! fence's admission check nor a stopped fleet settles a request that was
//! already admitted: a client disconnect, a timed-out child, a killed server
//! or a lost acknowledgement can still let that remote write settle after an
//! export certified the source snapshot. A Certifed Preserve stop drains the
//! requests a node already accepted, but Outer never learns whether its child
//! request was accepted, so it is not a positive settlement of an admitted
//! child on its own.
//!
//! The same seam exists for native Git publication: a commit, preview
//! publish, promote, preview clear or repo init can issue an authoritative
//! manifest PUT after the request is gone. [`GitIntent`] is the durable
//! barrier for that write, stored in `app_git_intent` (migration 0019).
//!
//! One create-only row is armed in the same immediate transaction that
//! re-reads `app.migration_state`, immediately before the first authoritative
//! mutation, and it is deleted only on a direct PUT success or an outcome
//! that proves no authoritative effect (no request was issued and local refs
//! are verified restored). Every other outcome (lost response, cancellation,
//! restart) leaves the row armed on purpose; no time delay, list/latest-read,
//! process death or unfence clears it. A manifest read that happens to name
//! the intended tip is not a request-unique acknowledgement and must not
//! settle a Git intent.
//!
//! Ordering with [`crate::apps::migration::set_fence`]: both arm functions
//! use one `BEGIN IMMEDIATE` transaction and admit only the marker `none`.
//! Whichever commits first orders the other — a fence committed first refuses
//! the arm before any mutation, and an arm committed first is visible to the
//! export's zero-intent certification read. Because the fence is durable
//! before that read, no new intent can appear after it.
//!
//! Rows carry no key, bucket, object body, credential or destination:
//! certification only needs an operator-safe count. There is deliberately no
//! TTL cleanup and no force-forget path; an ambiguous intent is a hard cutover
//! block until its remote outcome is resolved.

use sqlx::SqlitePool;

use super::migration::WriteDenied;
use super::now_ms;

/// The backend resource an admitted mutation writes.
///
/// `put` always means "apply/overwrite" and `delete` means "remove", whether
/// the resource is an R2 object or D1 rows. `asset` names which one, so an
/// operator reading unresolved rows can tell what still has to be settled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Asset {
    R2,
    D1,
}

impl Asset {
    fn as_str(self) -> &'static str {
        match self {
            Asset::R2 => "r2",
            Asset::D1 => "d1",
        }
    }
}

/// The two mutation verbs the console can launch against app data. A D1
/// restore is a `Put`: it rewrites the visible tables.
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
    arm_for(pool, app_id, Asset::R2, operation).await
}

/// Arm one native console D1 mutation under the same durable fence ordering.
///
/// The caller must not start the `cello d1 execute` child before this
/// returns. A missing app or a committed fence refuses without a child, so a
/// fenced database mutation has no side effect at all.
pub async fn arm_d1(
    pool: &SqlitePool,
    app_id: &str,
    operation: Operation,
) -> Result<Intent, WriteDenied> {
    arm_for(pool, app_id, Asset::D1, operation).await
}

async fn arm_for(
    pool: &SqlitePool,
    app_id: &str,
    asset: Asset,
    operation: Operation,
) -> Result<Intent, WriteDenied> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let row: Option<(String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT migration_state, migration_operation_id, lifecycle_operation_id \
         FROM app WHERE id = ?1",
    )
    .bind(app_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((state, migration_operation_id, lifecycle_operation_id)) = row else {
        tx.rollback().await?;
        return Err(WriteDenied::UnknownApp(app_id.to_string()));
    };
    if state != "none" || lifecycle_operation_id.is_some() {
        tx.rollback().await?;
        return Err(WriteDenied::Migrating {
            app_id: app_id.to_string(),
            operation_id: lifecycle_operation_id.or(migration_operation_id),
        });
    }
    let intent_id = uuid::Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO app_data_intent (intent_id, app_id, asset, operation, armed_at) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )
    .bind(&intent_id)
    .bind(app_id)
    .bind(asset.as_str())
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

/// The authoritative Git WAL operations that can leave a remote PUT
/// unresolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitOperation {
    PublishMain,
    PublishPreview,
    PromotePreview,
    ClearPreview,
    InitRepo,
}

impl GitOperation {
    fn as_str(self) -> &'static str {
        match self {
            GitOperation::PublishMain => "publish_main",
            GitOperation::PublishPreview => "publish_preview",
            GitOperation::PromotePreview => "promote_preview",
            GitOperation::ClearPreview => "clear_preview",
            GitOperation::InitRepo => "init_repo",
        }
    }
}

/// One armed native Git publication. The caller clears exactly this row only
/// after a direct PUT success or a proven no-effect outcome; dropping the
/// value clears nothing.
#[derive(Debug, Clone)]
pub struct GitIntent {
    app_id: String,
    intent_id: String,
}

impl GitIntent {
    /// The app this intent belongs to (safe to log; never a key or body).
    pub fn app_id(&self) -> &str {
        &self.app_id
    }
}

/// Arm one native Git publication under the app's durable fence ordering.
///
/// `slug` is checked against the app row so a lease/intent for one app can
/// never cover another slug. One immediate transaction re-reads the marker,
/// so a fence committed first refuses before any ref or WAL mutation. The
/// caller must not touch an authoritative ref or manifest before this
/// returns.
pub async fn arm_git(
    pool: &SqlitePool,
    app_id: &str,
    operation: GitOperation,
    slug: &str,
) -> Result<GitIntent, WriteDenied> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let row: Option<(String, String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT slug, migration_state, migration_operation_id, lifecycle_operation_id \
         FROM app WHERE id = ?1",
    )
    .bind(app_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((app_slug, state, migration_operation_id, lifecycle_operation_id)) = row else {
        tx.rollback().await?;
        return Err(WriteDenied::UnknownApp(app_id.to_string()));
    };
    if app_slug != slug {
        tx.rollback().await?;
        return Err(WriteDenied::Internal(anyhow::anyhow!(
            "git intent app {app_id:?} has slug {app_slug:?}, not {slug:?}"
        )));
    }
    if state != "none" || lifecycle_operation_id.is_some() {
        tx.rollback().await?;
        return Err(WriteDenied::Migrating {
            app_id: app_id.to_string(),
            operation_id: lifecycle_operation_id.or(migration_operation_id),
        });
    }
    let intent_id = uuid::Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO app_git_intent (intent_id, app_id, operation, slug, armed_at) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )
    .bind(&intent_id)
    .bind(app_id)
    .bind(operation.as_str())
    .bind(slug)
    .bind(now_ms())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(GitIntent {
        app_id: app_id.to_string(),
        intent_id,
    })
}

/// Clear exactly the caller's own Git row after a direct PUT success or a
/// proven no-authoritative-effect outcome.
///
/// Never call this on an uncertain PUT: a failed clear is reported and leaves
/// the row armed, so export refuses instead of claiming the write settled.
pub async fn clear_git(pool: &SqlitePool, intent: &GitIntent) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM app_git_intent WHERE intent_id = ?1 AND app_id = ?2")
        .bind(&intent.intent_id)
        .bind(&intent.app_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// How many native Git publications for this app still have an unsettled
/// outcome.
pub async fn unsettled_git(pool: &SqlitePool, app_id: &str) -> anyhow::Result<u64> {
    let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM app_git_intent WHERE app_id = ?1")
        .bind(app_id)
        .fetch_one(pool)
        .await?;
    Ok(count.max(0) as u64)
}

/// All durable source-mutation intents for this app (console R2/D1 + native
/// Git). This is the one zero read export certification uses.
pub async fn unsettled(pool: &SqlitePool, app_id: &str) -> anyhow::Result<u64> {
    Ok(unsettled_git(pool, app_id).await? + unsettled_data(pool, app_id).await?)
}

/// How many console mutations (R2 objects or D1 writes/restores) for this app
/// still have an unsettled outcome. Only a count is returned; no key, bucket,
/// SQL or body is exposed.
pub async fn unsettled_data(pool: &SqlitePool, app_id: &str) -> anyhow::Result<u64> {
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
    #[tokio::test]
    async fn git_arm_clears_and_shares_the_single_zero_read() {
        let fx = fixture().await;
        let git = arm_git(&fx.pool, "app1", GitOperation::PublishMain, "app1")
            .await
            .unwrap();
        assert_eq!(unsettled_git(&fx.pool, "app1").await.unwrap(), 1);
        assert_eq!(unsettled_data(&fx.pool, "app1").await.unwrap(), 0);
        assert_eq!(
            unsettled(&fx.pool, "app1").await.unwrap(),
            1,
            "the shared certification read counts the Git intent"
        );
        let r2 = arm(&fx.pool, "app1", Operation::Put).await.unwrap();
        assert_eq!(unsettled(&fx.pool, "app1").await.unwrap(), 2);
        clear_git(&fx.pool, &git).await.unwrap();
        clear(&fx.pool, &r2).await.unwrap();
        assert_eq!(unsettled(&fx.pool, "app1").await.unwrap(), 0);
    }

    #[tokio::test]
    async fn a_committed_fence_refuses_git_arm_before_mutation() {
        let fx = fixture().await;
        fence(&fx.pool, "app1").await;
        let error = arm_git(&fx.pool, "app1", GitOperation::PublishPreview, "app1")
            .await
            .unwrap_err();
        assert!(
            matches!(error, WriteDenied::Migrating { .. }),
            "a fenced app must refuse the Git arm: {error:?}"
        );
        assert_eq!(unsettled_git(&fx.pool, "app1").await.unwrap(), 0);
    }

    #[tokio::test]
    async fn an_armed_git_intent_survives_a_later_fence() {
        let fx = fixture().await;
        let intent = arm_git(&fx.pool, "app1", GitOperation::PromotePreview, "app1")
            .await
            .unwrap();
        fence(&fx.pool, "app1").await;
        assert_eq!(
            unsettled(&fx.pool, "app1").await.unwrap(),
            1,
            "an armed Git publication remains a hard export block"
        );
        clear_git(&fx.pool, &intent).await.unwrap();
        assert_eq!(unsettled(&fx.pool, "app1").await.unwrap(), 0);
    }

    #[tokio::test]
    async fn git_arm_refuses_a_mismatched_slug() {
        let fx = fixture().await;
        let error = arm_git(&fx.pool, "app1", GitOperation::PublishMain, "other")
            .await
            .unwrap_err();
        assert!(
            matches!(error, WriteDenied::Internal(_)),
            "the app/slug binding must be checked before a row is armed: {error:?}"
        );
        assert_eq!(unsettled_git(&fx.pool, "app1").await.unwrap(), 0);
    }

    #[tokio::test]
    async fn d1_and_r2_intents_are_counted_together_and_name_their_asset() {
        let fx = fixture().await;
        let r2 = arm(&fx.pool, "app1", Operation::Put).await.unwrap();
        let d1 = arm_d1(&fx.pool, "app1", Operation::Delete).await.unwrap();
        assert_eq!(
            unsettled(&fx.pool, "app1").await.unwrap(),
            2,
            "certification counts every resource on the app"
        );
        let assets: Vec<(String, String)> = sqlx::query_as(
            "SELECT asset, operation FROM app_data_intent WHERE app_id = 'app1' ORDER BY asset",
        )
        .fetch_all(&fx.pool)
        .await
        .unwrap();
        assert_eq!(
            assets,
            vec![
                ("d1".to_string(), "delete".to_string()),
                ("r2".to_string(), "put".to_string()),
            ]
        );
        clear(&fx.pool, &r2).await.unwrap();
        clear(&fx.pool, &d1).await.unwrap();
        assert_eq!(unsettled(&fx.pool, "app1").await.unwrap(), 0);
    }
}
