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

/// The Cloudflare custom-hostname mutation an intent admits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DomainOperation {
    Add,
    Remove,
}

impl DomainOperation {
    fn as_str(self) -> &'static str {
        match self {
            DomainOperation::Add => "add",
            DomainOperation::Remove => "remove",
        }
    }
}

/// One armed custom-domain mutation. The caller clears exactly this row only
/// after a Cloudflare acknowledgement and the exact `app_domain` insert or
/// delete committed in one immediate transaction. Dropping the value clears
/// nothing.
#[derive(Debug, Clone)]
pub struct DomainIntent {
    app_id: String,
    intent_id: String,
    hostname: String,
    cf_custom_hostname_id: Option<String>,
    resumed: bool,
}

impl DomainIntent {
    /// The app this intent belongs to (safe to log; never a secret).
    pub fn app_id(&self) -> &str {
        &self.app_id
    }

    pub fn hostname(&self) -> &str {
        &self.hostname
    }

    pub fn cf_custom_hostname_id(&self) -> Option<&str> {
        self.cf_custom_hostname_id.as_deref()
    }

    /// True when an exact intent already existed: a retry may re-issue the
    /// remote call, but must look the hostname up first rather than assume
    /// the first request was never sent.
    pub fn resumed(&self) -> bool {
        self.resumed
    }

    pub(crate) fn intent_id(&self) -> &str {
        &self.intent_id
    }
}

/// Why a custom-domain mutation could not be armed.
#[derive(Debug, thiserror::Error)]
pub enum DomainArmError {
    #[error(transparent)]
    Denied(#[from] WriteDenied),
    #[error(
        "app {app_id:?} already has an unresolved custom-domain intent {intent_id:?} \
         for {hostname:?}"
    )]
    Held {
        app_id: String,
        intent_id: String,
        hostname: String,
    },
    #[error("internal: {0}")]
    Internal(#[from] anyhow::Error),
}

impl From<sqlx::Error> for DomainArmError {
    fn from(err: sqlx::Error) -> Self {
        DomainArmError::Internal(err.into())
    }
}

/// Arm one native custom-domain mutation under the app's durable fence
/// ordering.
///
/// One immediate transaction re-reads the app and its admission markers, then
/// either resumes the exact `(operation, hostname, cf id)` intent or inserts
/// a new one. Any other intent for the app refuses before a Cloudflare call.
/// The caller must not issue the CF request before this returns.
pub async fn arm_domain(
    pool: &SqlitePool,
    app_id: &str,
    operation: DomainOperation,
    hostname: &str,
    cf_custom_hostname_id: Option<&str>,
) -> Result<DomainIntent, DomainArmError> {
    check_domain_shape(operation, cf_custom_hostname_id)?;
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
        return Err(DomainArmError::Denied(WriteDenied::UnknownApp(
            app_id.to_string(),
        )));
    };
    if state != "none" || lifecycle_operation_id.is_some() {
        tx.rollback().await?;
        return Err(DomainArmError::Denied(WriteDenied::Migrating {
            app_id: app_id.to_string(),
            operation_id: lifecycle_operation_id.or(migration_operation_id),
        }));
    }
    let existing: Vec<(String, String, Option<String>, String)> = sqlx::query_as(
        "SELECT intent_id, operation, cf_custom_hostname_id, hostname \
         FROM app_domain_intent WHERE app_id = ?1 ORDER BY armed_at, rowid",
    )
    .bind(app_id)
    .fetch_all(&mut *tx)
    .await?;
    if let Some((intent_id, existing_operation, existing_cf, existing_hostname)) = existing.first()
    {
        if existing_operation == operation.as_str()
            && existing_hostname == hostname
            && existing_cf.as_deref() == cf_custom_hostname_id
        {
            let intent = DomainIntent {
                app_id: app_id.to_string(),
                intent_id: intent_id.clone(),
                hostname: hostname.to_string(),
                cf_custom_hostname_id: cf_custom_hostname_id.map(str::to_string),
                resumed: true,
            };
            tx.commit().await?;
            return Ok(intent);
        }
        tx.rollback().await?;
        return Err(DomainArmError::Held {
            app_id: app_id.to_string(),
            intent_id: intent_id.clone(),
            hostname: existing_hostname.clone(),
        });
    }
    let intent = insert_domain_intent(
        &mut tx,
        app_id,
        operation,
        hostname,
        cf_custom_hostname_id,
        false,
    )
    .await?;
    tx.commit().await?;
    Ok(intent)
}

/// Arm one purge-batch custom-domain remove under the app's own admitted
/// lifecycle operation.
///
/// This is the one admission that deliberately coexists with
/// `app.lifecycle_operation_id` (a `purge`), and it allows one row per stored
/// hostname so a partially removed set resumes under the same operation. Any
/// other lifecycle kind, a migration marker, a missing op row or a different
/// intent for the same hostname refuses before the Cloudflare call.
pub async fn arm_domain_purge(
    pool: &SqlitePool,
    app_id: &str,
    hostname: &str,
    cf_custom_hostname_id: &str,
    operation_id: &str,
) -> Result<DomainIntent, DomainArmError> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let row: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT migration_state, lifecycle_operation_id FROM app WHERE id = ?1")
            .bind(app_id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some((state, lifecycle_operation_id)) = row else {
        tx.rollback().await?;
        return Err(DomainArmError::Denied(WriteDenied::UnknownApp(
            app_id.to_string(),
        )));
    };
    if state != "none" || lifecycle_operation_id.as_deref() != Some(operation_id) {
        tx.rollback().await?;
        return Err(DomainArmError::Denied(WriteDenied::Migrating {
            app_id: app_id.to_string(),
            operation_id: lifecycle_operation_id,
        }));
    }
    let kind: Option<String> = sqlx::query_scalar(
        "SELECT kind FROM app_lifecycle_op WHERE operation_id = ?1 AND app_id = ?2",
    )
    .bind(operation_id)
    .bind(app_id)
    .fetch_optional(&mut *tx)
    .await?;
    if kind.as_deref() != Some("purge") {
        tx.rollback().await?;
        return Err(DomainArmError::Internal(anyhow::anyhow!(
            "app {app_id:?} lifecycle operation {operation_id:?} is {kind:?}, not a purge"
        )));
    }
    let existing: Option<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT intent_id, operation, cf_custom_hostname_id \
         FROM app_domain_intent WHERE app_id = ?1 AND hostname = ?2",
    )
    .bind(app_id)
    .bind(hostname)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some((intent_id, existing_operation, existing_cf)) = existing {
        if existing_operation == DomainOperation::Remove.as_str()
            && existing_cf.as_deref() == Some(cf_custom_hostname_id)
        {
            let intent = DomainIntent {
                app_id: app_id.to_string(),
                intent_id,
                hostname: hostname.to_string(),
                cf_custom_hostname_id: Some(cf_custom_hostname_id.to_string()),
                resumed: true,
            };
            tx.commit().await?;
            return Ok(intent);
        }
        tx.rollback().await?;
        return Err(DomainArmError::Held {
            app_id: app_id.to_string(),
            intent_id,
            hostname: hostname.to_string(),
        });
    }
    let intent = insert_domain_intent(
        &mut tx,
        app_id,
        DomainOperation::Remove,
        hostname,
        Some(cf_custom_hostname_id),
        false,
    )
    .await?;
    tx.commit().await?;
    Ok(intent)
}

/// Resume one existing purge-batch add intent so the teardown can resolve
/// its Cloudflare claim. No row is inserted: an add intent is only cleared
/// after the claim lookup/deletion settles.
pub async fn resume_domain_add_purge(
    pool: &SqlitePool,
    app_id: &str,
    hostname: &str,
    operation_id: &str,
) -> Result<DomainIntent, DomainArmError> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let row: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT migration_state, lifecycle_operation_id FROM app WHERE id = ?1")
            .bind(app_id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some((state, lifecycle_operation_id)) = row else {
        tx.rollback().await?;
        return Err(DomainArmError::Denied(WriteDenied::UnknownApp(
            app_id.to_string(),
        )));
    };
    if state != "none" || lifecycle_operation_id.as_deref() != Some(operation_id) {
        tx.rollback().await?;
        return Err(DomainArmError::Denied(WriteDenied::Migrating {
            app_id: app_id.to_string(),
            operation_id: lifecycle_operation_id,
        }));
    }
    let kind: Option<String> = sqlx::query_scalar(
        "SELECT kind FROM app_lifecycle_op WHERE operation_id = ?1 AND app_id = ?2",
    )
    .bind(operation_id)
    .bind(app_id)
    .fetch_optional(&mut *tx)
    .await?;
    if kind.as_deref() != Some("purge") {
        tx.rollback().await?;
        return Err(DomainArmError::Internal(anyhow::anyhow!(
            "app {app_id:?} lifecycle operation {operation_id:?} is {kind:?}, not a purge"
        )));
    }
    let existing: Option<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT intent_id, operation, cf_custom_hostname_id \
         FROM app_domain_intent WHERE app_id = ?1 AND hostname = ?2",
    )
    .bind(app_id)
    .bind(hostname)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((intent_id, operation, cf_custom_hostname_id)) = existing else {
        tx.rollback().await?;
        return Err(DomainArmError::Internal(anyhow::anyhow!(
            "app {app_id:?} has no armed add intent for {hostname:?}"
        )));
    };
    if operation != DomainOperation::Add.as_str() || cf_custom_hostname_id.is_some() {
        tx.rollback().await?;
        return Err(DomainArmError::Internal(anyhow::anyhow!(
            "app {app_id:?} intent for {hostname:?} is {operation:?}, not an add"
        )));
    }
    tx.commit().await?;
    Ok(DomainIntent {
        app_id: app_id.to_string(),
        intent_id,
        hostname: hostname.to_string(),
        cf_custom_hostname_id: None,
        resumed: true,
    })
}

fn check_domain_shape(
    operation: DomainOperation,
    cf_custom_hostname_id: Option<&str>,
) -> Result<(), DomainArmError> {
    match (operation, cf_custom_hostname_id) {
        (DomainOperation::Add, None) | (DomainOperation::Remove, Some(_)) => Ok(()),
        _ => Err(DomainArmError::Internal(anyhow::anyhow!(
            "domain intent {operation:?} carries cf id {cf_custom_hostname_id:?}"
        ))),
    }
}

async fn insert_domain_intent(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    app_id: &str,
    operation: DomainOperation,
    hostname: &str,
    cf_custom_hostname_id: Option<&str>,
    resumed: bool,
) -> Result<DomainIntent, DomainArmError> {
    let intent_id = uuid::Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO app_domain_intent \
         (intent_id, app_id, operation, hostname, cf_custom_hostname_id, armed_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )
    .bind(&intent_id)
    .bind(app_id)
    .bind(operation.as_str())
    .bind(hostname)
    .bind(cf_custom_hostname_id)
    .bind(now_ms())
    .execute(&mut **tx)
    .await?;
    Ok(DomainIntent {
        app_id: app_id.to_string(),
        intent_id,
        hostname: hostname.to_string(),
        cf_custom_hostname_id: cf_custom_hostname_id.map(str::to_string),
        resumed,
    })
}

/// Delete exactly the caller's own domain row inside a caller's transaction.
/// Returns whether one row was deleted; the caller must roll back (and keep
/// the intent) when it is false.
pub async fn clear_domain_conn(
    conn: &mut sqlx::SqliteConnection,
    intent: &DomainIntent,
) -> anyhow::Result<bool> {
    let deleted = sqlx::query("DELETE FROM app_domain_intent WHERE intent_id = ?1 AND app_id = ?2")
        .bind(&intent.intent_id)
        .bind(&intent.app_id)
        .execute(&mut *conn)
        .await?
        .rows_affected();
    Ok(deleted == 1)
}

/// Clear exactly the caller's own domain row after a definitive remote
/// acknowledgement and exact row mutation. A failed or empty clear is
/// reported, never retried implicitly: the row stays armed so a later export
/// refuses instead of claiming the write settled.
pub async fn clear_domain(pool: &SqlitePool, intent: &DomainIntent) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM app_domain_intent WHERE intent_id = ?1 AND app_id = ?2")
        .bind(&intent.intent_id)
        .bind(&intent.app_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// How many custom-domain mutations for this app still have an unsettled
/// outcome.
pub async fn unsettled_domain(pool: &SqlitePool, app_id: &str) -> anyhow::Result<u64> {
    let (count,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM app_domain_intent WHERE app_id = ?1")
            .bind(app_id)
            .fetch_one(pool)
            .await?;
    Ok(count.max(0) as u64)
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

/// All durable source-mutation intents for this app (console R2/D1, native
/// Git and native custom-domain Cloudflare calls). This is the one zero read
/// export certification uses.
pub async fn unsettled(pool: &SqlitePool, app_id: &str) -> anyhow::Result<u64> {
    Ok(unsettled_git(pool, app_id).await?
        + unsettled_data(pool, app_id).await?
        + unsettled_domain(pool, app_id).await?)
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

    #[tokio::test]
    async fn domain_intents_are_counted_and_resume_exactly() {
        let fx = fixture().await;
        let intent = arm_domain(
            &fx.pool,
            "app1",
            DomainOperation::Add,
            "shop.example.com",
            None,
        )
        .await
        .unwrap();
        assert_eq!(unsettled_domain(&fx.pool, "app1").await.unwrap(), 1);
        assert_eq!(
            unsettled(&fx.pool, "app1").await.unwrap(),
            1,
            "the single certification aggregate counts domain intents"
        );
        let again = arm_domain(
            &fx.pool,
            "app1",
            DomainOperation::Add,
            "shop.example.com",
            None,
        )
        .await
        .unwrap();
        assert!(again.resumed(), "an exact retry resumes, it does not add");
        let held = arm_domain(
            &fx.pool,
            "app1",
            DomainOperation::Remove,
            "shop.example.com",
            Some("cf-1"),
        )
        .await
        .unwrap_err();
        assert!(matches!(held, DomainArmError::Held { .. }), "{held:?}");
        clear_domain(&fx.pool, &intent).await.unwrap();
        assert_eq!(unsettled_domain(&fx.pool, "app1").await.unwrap(), 0);
    }

    #[tokio::test]
    async fn domain_arm_refuses_fenced_and_lifecycle_held_apps() {
        let fx = fixture().await;
        sqlx::query("UPDATE app SET migration_state = 'migrating' WHERE id = 'app1'")
            .execute(&fx.pool)
            .await
            .unwrap();
        let fenced = arm_domain(
            &fx.pool,
            "app1",
            DomainOperation::Add,
            "shop.example.com",
            None,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(
                fenced,
                DomainArmError::Denied(super::super::migration::WriteDenied::Migrating { .. })
            ),
            "{fenced:?}"
        );
        sqlx::query("UPDATE app SET migration_state = 'none' WHERE id = 'app1'")
            .execute(&fx.pool)
            .await
            .unwrap();
        crate::apps::lifecycle::admit(
            &fx.pool,
            "app1",
            "app1",
            crate::apps::lifecycle::Kind::Purge,
            None,
            None,
        )
        .await
        .unwrap();
        let held = arm_domain(
            &fx.pool,
            "app1",
            DomainOperation::Add,
            "shop.example.com",
            None,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(
                held,
                DomainArmError::Denied(super::super::migration::WriteDenied::Migrating { .. })
            ),
            "{held:?}"
        );
        assert_eq!(unsettled_domain(&fx.pool, "app1").await.unwrap(), 0);
    }

    #[tokio::test]
    async fn domain_intent_restricts_the_app_row() {
        let fx = fixture().await;
        let intent = arm_domain(
            &fx.pool,
            "app1",
            DomainOperation::Add,
            "shop.example.com",
            None,
        )
        .await
        .unwrap();
        let refused = sqlx::query("DELETE FROM app WHERE id = 'app1'")
            .execute(&fx.pool)
            .await;
        assert!(
            refused.is_err(),
            "a live claim intent must fail loudly, not cascade away"
        );
        clear_domain(&fx.pool, &intent).await.unwrap();
        sqlx::query("DELETE FROM app WHERE id = 'app1'")
            .execute(&fx.pool)
            .await
            .unwrap();
    }
}
