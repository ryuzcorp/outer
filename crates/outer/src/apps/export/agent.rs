//! The serving process's half of the Preserve-stop certification.
//!
//! The operator CLI cannot see a fleet child's exit status: the child belongs
//! to `serve`. The CLI therefore only writes a stop request into the journal
//! (`stop_requested_at`) and polls the result. This task, owned by `serve`,
//! is the only writer of `stop_exit_code`/`stop_completed_at`: it wakes the
//! source if needed, asks the live node for Cello's Preserve stop, and
//! records the exact exit code. It never transitions the journal phase.

use std::time::Duration;

use sqlx::SqlitePool;

use crate::fleet::manager::FleetManager;
use crate::fleet::supervisor::PreserveStop;

/// Poll interval for stop requests. A request is an operator action, not a
/// hot path; one second keeps the CLI's wait short without a busy loop.
pub const TICK: Duration = Duration::from_secs(1);

/// Execute every pending stop request once. Returns how many results were
/// written. One app's failure is recorded and never blocks another.
pub async fn tick(pool: &SqlitePool, fleets: &FleetManager) -> anyhow::Result<usize> {
    let pending = crate::apps::migration::pending_stops(pool).await?;
    let mut completed = 0;
    for request in pending {
        let outcome = stop_one(pool, fleets, &request.app_id, &request.slug).await;
        let (exit_code, detail) = match &outcome {
            PreserveStop::Exited { exit_code, detail } => (*exit_code, detail.clone()),
            PreserveStop::NotRequested { detail } => (None, detail.clone()),
        };
        if crate::apps::migration::complete_stop(pool, &request.operation_id, exit_code, &detail)
            .await?
        {
            completed += 1;
            tracing::info!(
                operation = %request.operation_id,
                slug = %request.slug,
                exit_code = ?exit_code,
                certified = outcome.certified(),
                "migration source stop recorded"
            );
        }
    }
    Ok(completed)
}

async fn stop_one(
    pool: &SqlitePool,
    fleets: &FleetManager,
    app_id: &str,
    slug: &str,
) -> PreserveStop {
    let app = match crate::apps::get_by_id(pool, app_id).await {
        Ok(Some(app)) => app,
        Ok(None) => {
            return PreserveStop::NotRequested {
                detail: format!("app {slug:?} no longer exists; no source can be certified"),
            }
        }
        Err(error) => {
            return PreserveStop::NotRequested {
                detail: format!("reading app {slug:?} failed: {error:#}"),
            }
        }
    };
    // Noite refuses to certify an absent child, and so do we: a parked
    // fleet is woken first, then stopped with the strict contract. Only the
    // stop permit wakes a fenced app.
    if let Err(error) = fleets.ensure_awake_for_stop(pool, &app).await {
        return PreserveStop::NotRequested {
            detail: format!("the source fleet could not be woken: {error:#}"),
        };
    }
    fleets.preserve_stop(&app.slug).await
}

/// Run the stop executor until the process exits.
pub fn spawn(pool: SqlitePool, fleets: FleetManager) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut timer = tokio::time::interval(TICK);
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            timer.tick().await;
            if let Err(error) = tick(&pool, &fleets).await {
                tracing::warn!(error = %format!("{error:#}"), "migration stop sweep failed");
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_missing_app_records_an_uncertified_result() {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("outer.sqlite"))
            .await
            .unwrap();
        // Seed a fenced operation whose app is already gone.
        sqlx::query(
            "INSERT INTO app_migration (operation_id, app_id, slug, destination, dest_labels, \
             phase, fence_epoch, actor_uid, actor_host, stop_requested_at, created_at, updated_at) \
             VALUES ('00000000-0000-4000-8000-000000000001', 'gone', 'gone', 'artifact', '{}', \
             'fenced', 1, 0, 'test', 1, 1, 1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        let settings = crate::fleet::manager::ManagerSettings {
            data_dir: dir.path().to_path_buf(),
            cello_bin: "/nonexistent/cello".to_string(),
            storage: crate::fleet::manager::FleetStorage {
                endpoint: "https://example.com".to_string(),
                region: "auto".to_string(),
                bucket: "outer-dev".to_string(),
                credentials: crate::store::credentials::CredentialSource::Static {
                    access_key_id: "key".to_string(),
                    secret_access_key: "secret".to_string(),
                },
            },
            cgroups: None,
            memory_max_bytes: 0,
            cpu_max: "50000 100000".to_string(),
            sleep_after: Duration::from_secs(60),
            credential_refresh_after: Duration::from_secs(6 * 86400),
            wake_timeout: Duration::from_secs(2),
            wake_concurrency: 1,
            secrets_key: crate::secrets::SecretsKey::test_key(),
            always_on_max: 0,
            preview_max: 0,
        };
        let fleets = FleetManager::new(settings);
        tick(&pool, &fleets).await.unwrap();
        let row: (Option<i64>, Option<i64>, Option<String>) = sqlx::query_as(
            "SELECT stop_exit_code, stop_completed_at, stop_detail FROM app_migration \
             WHERE operation_id = '00000000-0000-4000-8000-000000000001'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.0, None);
        assert!(row.1.is_some());
        assert!(row.2.unwrap().contains("no longer exists"));
        pool.close().await;
    }
}
