//! Delete an app (spec §7.6): stop the fleet, drop its custom domains at
//! Cloudflare (spec §7.7), wipe its bucket prefixes and local state, drop
//! its rows (the slug is claimable again immediately), and purge its edge
//! cache (app host plus every custom hostname).
//!
//! One function serves the MCP `delete_app` tool, `delete_account` (which
//! deletes owned apps through this same path) and the operator CLI, so all
//! three delete exactly the same way. The caller holds the app's deploy lock
//! (and, on the MCP path, the rollback and wake locks) across the call: the
//! [`DeleteLocks`] references prove it. The row goes LAST, after every
//! bucket and local step, and every earlier step is idempotent — a failure
//! keeps the row, so a retried `delete_app` finishes the job.
//!
//! Custom domains delete through the durable per-domain intent: each
//! Cloudflare delete must be acknowledged (a 404 is success) and its exact
//! row plus intent settle together. A failure keeps the row and intent and
//! fails the delete, so the same purge resumes instead of orphaning a claim;
//! collaborator notices (Pro, M2) don't exist yet: there is nothing to
//! notify.

use std::path::PathBuf;

use sqlx::SqlitePool;

use crate::cloudflare::purge_host_cache;
use crate::fleet::manager::FleetManager;
use crate::git::{manifest, GitConfig, GitSync};
use crate::store::Store;

/// What deletion needs beyond the app row: dirs, the edge host, and the
/// optional Cloudflare zone for the cache purge.
#[derive(Debug, Clone)]
pub struct DeleteConfig {
    /// Platform data dir: worktrees, caches and fleet state live under it.
    pub data_dir: PathBuf,
    /// Cgroup anchor when containment is active, else `None` (dev).
    pub cgroups: Option<PathBuf>,
    /// Apps live at `<slug>.<apps_domain>`; the purge targets that host.
    pub apps_domain: String,
    /// Edge cache purge. `None` skips the purge with a warn (localhost dev).
    pub cache_purge: Option<CachePurge>,
}

/// Cloudflare zone purge credentials (spec §4.5, §7.6). Shared with the
/// deploy pipeline; see [`crate::cloudflare::CachePurge`].
pub use crate::cloudflare::CachePurge;

/// Proof the caller serialized this deletion against deploys, rollbacks and
/// wakes. The MCP path holds all three; the operator CLI (its own process)
/// holds only the deploy lock — cross-process races converge through the
/// idempotent steps and the sleep sweep's orphan-fleet stop.
pub struct DeleteLocks<'g> {
    /// The app's deploy mutex: no pipeline run can start mid-delete.
    pub deploy: &'g tokio::sync::OwnedMutexGuard<()>,
    /// The app's rollback guard (MCP only): no rollback can commit mid-delete.
    pub rollback: Option<&'g tokio::sync::OwnedMutexGuard<()>>,
    /// The slug's wake lock (MCP only): no wake can start mid-delete.
    pub wake: Option<&'g tokio::sync::OwnedMutexGuard<()>>,
}

/// What a finished deletion hands back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteOutput {
    pub slug: String,
}

/// Why deletion refused, or what broke mid-way. `NotFound` and
/// `ConfirmMismatch` are the caller's to fix; `Internal` keeps the row, so
/// a retry finishes the job.
#[derive(Debug, thiserror::Error)]
pub enum DeleteError {
    #[error("no app named {0:?}")]
    NotFound(String),
    #[error("confirm {1:?} does not match the slug {0:?}: pass the slug exactly to delete it")]
    ConfirmMismatch(String, String),
    /// A live move, a completed source under the global retention lock, an
    /// open incident, or another suspended lifecycle operation refuses this
    /// delete before any prefix, local or external effect.
    #[error(transparent)]
    Refused(#[from] crate::apps::lifecycle::Refusal),
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

fn internal(err: impl Into<anyhow::Error>) -> DeleteError {
    DeleteError::Internal(err.into())
}

/// Every app-scoped table keyed by `app_id`, including the ones whose
/// foreign key already cascades: explicit deletes are idempotent, and they
/// keep working if a cascade is ever dropped. The `slug_redirect` rows
/// touching the slug go in [`crate::apps::delete_row`], not here.
const CHILD_TABLES: &[&str] = &[
    "deploy",
    "app_secret",
    "app_domain",
    "app_collaborator",
    "moderation_text",
    "moderation_check",
    "app_cron",
    "rollback_day",
    "metric_minute",
    "path_hour",
    "visitor_day",
    "app_log",
    "error_issue",
    "agent_action",
    "app_export",
    "d1_backup",
    // RESTRICT on the app row: every live claim intent goes through the
    // explicit scrub, never a silent FK cascade.
    "app_domain_intent",
];

/// The live handles deletion touches: the row, the bucket, the repo mirror
/// and (on the MCP path) the tracked fleets.
pub struct DeleteDeps<'a> {
    pub pool: &'a SqlitePool,
    pub store: &'a Store,
    pub git: &'a GitConfig,
    pub sync: &'a GitSync,
    pub fleets: Option<&'a FleetManager>,
    /// Hosted backend for `platform = 'noite'` rows: deleted best-effort
    /// (warn, never fail) once local state is gone. `None` deletes the
    /// local row anyway and warns that the hosted project may linger.
    pub noite: Option<&'a crate::platform::NoitePlatform>,
}

/// Delete `slug` after `confirm` proves intent. See the module docs for the
/// order and the retry contract.
pub async fn delete_app(
    deps: &DeleteDeps<'_>,
    cfg: &DeleteConfig,
    slug: &str,
    confirm: &str,
    _locks: DeleteLocks<'_>,
) -> Result<DeleteOutput, DeleteError> {
    let DeleteDeps {
        pool,
        store,
        git,
        sync,
        fleets,
        noite,
    } = deps;
    let (pool, store, git, sync, fleets, noite) = (*pool, *store, *git, *sync, *fleets, *noite);
    let app = crate::apps::get_by_slug(pool, slug)
        .await
        .map_err(internal)?
        .ok_or_else(|| DeleteError::NotFound(slug.to_string()))?;
    if confirm != slug {
        return Err(DeleteError::ConfirmMismatch(
            slug.to_string(),
            confirm.to_string(),
        ));
    }
    // Before the first effect — even the preview-row clear or fleet stop —
    // take the durable lifecycle identity and refuse a live move, a completed
    // source under the global retention lock, or an open incident. A retry
    // after a crash resumes this exact app+slug+kind; it is never a TTL or a
    // manual lock clear.
    let operation = match crate::apps::lifecycle::admit(
        pool,
        &app.id,
        &app.slug,
        crate::apps::lifecycle::Kind::Purge,
        None,
        None,
    )
    .await
    {
        Ok(operation) => operation,
        Err(crate::apps::lifecycle::Refusal::UnknownApp(_)) => {
            return Err(DeleteError::NotFound(slug.to_string()))
        }
        Err(err) => return Err(DeleteError::Refused(err)),
    };
    // One live process executes the operation. A second exact-key retry is
    // refused while this one runs; a crash releases the kernel lock and the
    // next retry resumes the same durable row.
    let _run = crate::apps::lifecycle::RunGuard::acquire(&cfg.data_dir, &operation.operation_id)
        .map_err(DeleteError::Refused)?;
    // Clear the preview columns before stopping anything: a preview request
    // that queued behind the stop re-reads the row under the preview wake
    // lock and bails once no preview is named, instead of respawning the
    // fleet from stale row data mid-delete. Independent of the fleet
    // manager below (the CLI path has none); the row itself goes LAST.
    crate::preview::clear_preview_row(pool, &app.id)
        .await
        .map_err(internal)?;
    // 1. Stop the fleet first: nothing may serve or write while its state
    // goes away. Missing is a no-op (already asleep or never woken); the
    // cached scoped credentials for the prefix go with it.
    if let Some(fleets) = fleets {
        fleets.stop_tracked(slug).await;
        // The preview fleet (if any) tracks under its own key with its own
        // cached prefix grant; the row (and its preview columns) goes away
        // below, so stop it here while the slug still names it.
        fleets.stop_preview(slug).await;
    }

    // 1b. Custom domains (spec §7.7): delete the Cloudflare custom
    // hostnames, drop the rows, and purge each host's edge cache — before
    // the app row goes, while the app id still resolves them. Each row's
    // Cloudflare delete must be acknowledged and its exact row + intent
    // settle together; an unresolved row keeps the app and its lifecycle
    // operation, so a retry resumes the same purge.
    let custom = crate::cloudflare::CustomHostnames::from_purge(cfg.cache_purge.as_ref());
    super::domains::remove_all_for_app(
        pool,
        custom.as_ref(),
        cfg.cache_purge.as_ref(),
        &app.id,
        &operation.operation_id,
    )
    .await
    .map_err(|err| internal(anyhow::anyhow!("custom domains: {err}")))?;
    // 2. Bucket: the repo WAL under `git/{slug}/`, and deploys, D1 data and
    // assets under `fleets/{slug}/`, Pro code exports under
    // `outer/exports/{slug}/` (spec §7.5), and the D1 dumps under
    // `outer/backups/{slug}/`. Trailing slashes keep a sibling slug
    // (`{slug}-2`) out of the prefix. `manifest::purge` also drops the local
    // bare mirror and the sync generation marker.
    store
        .delete_prefix(&format!("fleets/{slug}/"))
        .await
        .map_err(internal)?;
    // The preview fleet's fresh namespace (`fleets/{slug}--preview/`): the
    // trailing slash that protects `{slug}-2` would also protect this, so
    // it is deleted explicitly. Preview bundles live under `git/{slug}/`
    // and go away with the manifest purge below.
    store
        .delete_prefix(&format!("fleets/{}/", crate::preview::preview_key(slug)))
        .await
        .map_err(internal)?;
    store
        .delete_prefix(&format!("outer/exports/{slug}/"))
        .await
        .map_err(internal)?;
    store
        .delete_prefix(&crate::d1_backup::backup_prefix(slug))
        .await
        .map_err(internal)?;
    manifest::purge(store, git, sync, slug)
        .await
        .map_err(internal)?;

    // 3. Local state: the mirror, the worktree and its sidecars, the
    // install cache, the fleet's state dir, the secret sidecars, and the
    // fleet cgroup leaf. All idempotent (missing is done). The preview
    // fleet owns the same shapes under its own key, removed the same way.
    crate::apps::local::remove_local_state(&cfg.data_dir, git, cfg.cgroups.as_deref(), slug)
        .await
        .map_err(internal)?;
    crate::apps::local::remove_local_state(
        &cfg.data_dir,
        git,
        cfg.cgroups.as_deref(),
        &crate::preview::preview_key(slug),
    )
    .await
    .map_err(internal)?;

    // 3b. Hosted project: `platform = 'noite'` rows name a Noite project.
    // Delete it best-effort once local state is gone: a failure (or a
    // missing client) warns instead of failing, and the local row still goes
    // away below. A 404 (already gone, e.g. retried delete) counts as done.
    // A row that claims `noite` without an id warns: nothing to address.
    if app.platform == crate::platform::PlatformKind::Noite {
        // The purge's one hosted effect must not race a hosted create seed.
        // That seed takes the app's migration write lease before its first
        // hosted effect (`acquire_write_lease` is one statement that also
        // refuses once this purge admitted, so no new lease can appear after
        // `lifecycle_operation_id` is set here). A lease still live therefore
        // belongs to a seed that started first. Refuse before reading or
        // deleting the project: no project delete, no row delete; the
        // operation stays suspended and the same delete retry resumes it
        // once the seed finishes. This is the mirror of the seed's own
        // admission, so both orderings are guarded without a wait or a new
        // lease model.
        let leases = crate::apps::migration::active_lease_count(pool, &app.id)
            .await
            .map_err(internal)?;
        if leases > 0 {
            return Err(internal(anyhow::anyhow!(
                "app {slug:?} has {leases} live write lease(s) from an in-flight seed; \
                 the delete is refused before its hosted effect and can be retried when it finishes"
            )));
        }
        // Re-read under the admitted purge: a create that committed its
        // project id before this purge won the lifecycle column is visible
        // now (a create starting later cannot take a lease), so the id
        // deleted is the row's, not this call's pre-admission snapshot.
        let hosted = crate::apps::get_by_id(pool, &app.id)
            .await
            .map_err(internal)?
            .map(|row| row.noite_project_id)
            .unwrap_or_else(|| app.noite_project_id.clone());
        match (noite, hosted.as_deref()) {
            (Some(backend), Some(hosted_id)) => {
                use crate::platform::{Platform as _, PlatformError};
                match backend
                    .delete_project(&crate::platform::ProjectRef {
                        app_id: app.id.clone(),
                        slug: app.slug.clone(),
                        noite_project_id: Some(hosted_id.to_string()),
                    })
                    .await
                {
                    Ok(()) => {}
                    // Already gone (retried delete, or removed out of band):
                    // done, not a warning.
                    Err(PlatformError::Api { status: 404, .. }) => {}
                    Err(err) => {
                        tracing::warn!(
                            slug = %slug,
                            error = %format!("{err:#}"),
                            "hosted project {hosted_id:?} would not delete; it lingers under its outer.owner label"
                        );
                    }
                }
            }
            (None, Some(hosted_id)) => {
                tracing::warn!(
                    slug = %slug,
                    "deleting a hosted app with no Noite client; project {hosted_id:?} may linger under its outer.owner label"
                );
            }
            (_, None) => {
                tracing::warn!(
                    slug = %slug,
                    "app row claims platform 'noite' with no hosted id; nothing to delete on Noite"
                );
            }
        }
    }

    // 4. Rows: every app-scoped child explicitly, then the app row itself —
    // LAST, so a failure above keeps the row and a retry finishes the job.
    // `CHILD_TABLES` is a compile-time list, never agent input: the table
    // name cannot inject. `AssertSqlSafe` records that audit.
    for table in CHILD_TABLES {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {table} WHERE app_id = ?1"
        )))
        .bind(&app.id)
        .execute(pool)
        .await
        .map_err(internal)?;
    }
    if !crate::apps::delete_row_admitted(pool, &app.id, &operation.operation_id)
        .await
        .map_err(internal)?
    {
        // The row vanished between lookup and delete: a concurrent delete
        // won. Report it as gone, not as deleted.
        return Err(DeleteError::NotFound(slug.to_string()));
    }

    // 5. Edge cache: a cached page must not outlive the deletion. Best
    // effort — the row is already gone, so a failure warns instead of
    // failing; the entry expires on its own.
    purge_host_cache(
        cfg.cache_purge.as_ref(),
        &format!("{slug}.{}", cfg.apps_domain),
    )
    .await;

    Ok(DeleteOutput {
        slug: slug.to_string(),
    })
}

/// Compensate a failed create without bypassing lifecycle ownership. The
/// transient row is admitted as an ordinary purge first (so a move/rename that
/// started in the interim refuses), then the hosted project, Git prefix and
/// row are removed under that exact operation and process run lock. The row
/// and operation are deleted together; the FK cascade then leaves no orphan
/// operation if anything else ever removes the row.
pub async fn cleanup_failed_create(
    pool: &SqlitePool,
    store: &Store,
    git: &GitConfig,
    sync: &GitSync,
    data_dir: &std::path::Path,
    noite: Option<&crate::platform::NoitePlatform>,
    app: &crate::apps::App,
) -> anyhow::Result<()> {
    // A create compensation never adopts an existing suspension, even the
    // same app+slug+purge key: the owner's full delete must finish that
    // operation with its complete effect set. A fresh requested id makes an
    // existing key a Conflict and leaves its row/op untouched.
    let requested = uuid::Uuid::new_v4().to_string();
    let operation = match crate::apps::lifecycle::admit(
        pool,
        &app.id,
        &app.slug,
        crate::apps::lifecycle::Kind::Purge,
        None,
        Some(&requested),
    )
    .await
    {
        Ok(operation) => operation,
        // The row is already gone: compensation is done, not a cleanup error.
        Err(crate::apps::lifecycle::Refusal::UnknownApp(_)) => return Ok(()),
        Err(err) => return Err(anyhow::Error::from(err)),
    };
    let _run = crate::apps::lifecycle::RunGuard::acquire(data_dir, &operation.operation_id)?;
    crate::platform::cleanup_hosted_project(noite, app).await;
    // A hosted create never initialized a native mirror, wrote a `git/`
    // prefix or touched the local git dir, so its compensation must not
    // either: the Noite project above is its whole footprint. A native
    // failed create keeps the best-effort prefix purge (never before
    // admission).
    if app.platform == crate::platform::PlatformKind::Native {
        let _ = manifest::purge(store, git, sync, &app.slug).await;
    }
    crate::apps::delete_row_admitted(pool, &app.id, &operation.operation_id).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn setup() -> (tempfile::TempDir, SqlitePool, Store, GitConfig, GitSync) {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("outer.sqlite"))
            .await
            .unwrap();
        let store = Store::memory();
        let git = GitConfig::new(dir.path().join("git"), None);
        let sync = GitSync::default();
        (dir, pool, store, git, sync)
    }

    async fn make_app(pool: &SqlitePool, slug: &str) -> crate::apps::App {
        let owner = crate::apps::ensure_account(pool, "ana@example.com")
            .await
            .unwrap();
        let alloc = crate::apps::Allocation {
            uid_range: (210_000, 210_009),
            port_range: (18_000, 18_099),
        };
        crate::apps::create(
            pool,
            &owner,
            slug,
            None,
            &alloc,
            crate::limits::app_limit(""),
        )
        .await
        .unwrap()
    }

    /// A completed move keeps its source under the global retention lock:
    /// delete refuses before the preview clear, stop or prefix deletion, and
    /// leaves the source object and row untouched. The sweep sees the same
    /// typed refusal and skips instead of purging.
    #[tokio::test]
    async fn delete_refuses_retained_source_before_any_effect() {
        let (dir, pool, store, git, sync) = setup().await;
        let app = make_app(&pool, "groceries").await;
        store
            .put("fleets/groceries/cell/1", b"state".to_vec())
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO app_migration \
             (operation_id, app_id, slug, destination, dest_project_id, phase, actor_uid, \
              actor_host, created_at, updated_at, destination_activated_at) \
             VALUES ('op-done', ?1, 'groceries', 'noite', 'h-1', 'completed', 1, 'test', 1, 1, 1)",
        )
        .bind(&app.id)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE app SET migration_state = 'complete', migration_operation_id = 'op-done', \
             platform = 'noite', noite_project_id = 'h-1' WHERE id = ?1",
        )
        .bind(&app.id)
        .execute(&pool)
        .await
        .unwrap();
        let deploy = std::sync::Arc::new(tokio::sync::Mutex::new(()))
            .lock_owned()
            .await;
        let deps = DeleteDeps {
            pool: &pool,
            store: &store,
            git: &git,
            sync: &sync,
            fleets: None,
            noite: None,
        };
        let cfg = DeleteConfig {
            data_dir: dir.path().to_path_buf(),
            cgroups: None,
            apps_domain: "outer.localhost".to_string(),
            cache_purge: None,
        };
        let err = delete_app(
            &deps,
            &cfg,
            "groceries",
            "groceries",
            DeleteLocks {
                deploy: &deploy,
                rollback: None,
                wake: None,
            },
        )
        .await
        .unwrap_err();
        assert!(
            matches!(
                err,
                DeleteError::Refused(crate::apps::lifecycle::Refusal::RetentionLocked { .. })
            ),
            "{err}"
        );
        assert!(store
            .get("fleets/groceries/cell/1")
            .await
            .unwrap()
            .is_some());
        assert!(crate::apps::get_by_slug(&pool, "groceries")
            .await
            .unwrap()
            .is_some());
        assert!(crate::apps::lifecycle::operation_for(&pool, &app.id)
            .await
            .unwrap()
            .is_none());
    }

    /// A purge must not delete the hosted project under a live create seed:
    /// the seed's migration write lease is the mirror of its own admission,
    /// so the delete refuses before its hosted effect and the same retry
    /// finishes the job once the seed ends.
    #[tokio::test]
    async fn delete_refuses_a_live_seed_before_the_hosted_effect_and_resumes() {
        let (dir, pool, store, git, sync) = setup().await;
        let owner = crate::apps::ensure_account(&pool, "ana@example.com")
            .await
            .unwrap();
        let app =
            crate::apps::create_hosted(&pool, &owner, "hosted", None, crate::limits::app_limit(""))
                .await
                .unwrap();
        sqlx::query("UPDATE app SET noite_project_id = 'h-1' WHERE id = ?1")
            .bind(&app.id)
            .execute(&pool)
            .await
            .unwrap();
        let stub = crate::platform::noite_stub::spawn().await;
        stub.state.seed_project("h-1").await;
        let noite = crate::platform::NoitePlatform::for_tests(&stub.base);
        // A seed that started first holds the admission lease.
        let lease = crate::apps::migration::acquire_write_lease(
            &pool,
            &app.id,
            None,
            "test-seed",
            "create-seed",
            std::time::Duration::from_secs(60),
        )
        .await
        .unwrap();
        let deploy = std::sync::Arc::new(tokio::sync::Mutex::new(()))
            .lock_owned()
            .await;
        let deps = DeleteDeps {
            pool: &pool,
            store: &store,
            git: &git,
            sync: &sync,
            fleets: None,
            noite: Some(&noite),
        };
        let cfg = DeleteConfig {
            data_dir: dir.path().to_path_buf(),
            cgroups: None,
            apps_domain: "outer.localhost".to_string(),
            cache_purge: None,
        };
        let err = delete_app(
            &deps,
            &cfg,
            "hosted",
            "hosted",
            DeleteLocks {
                deploy: &deploy,
                rollback: None,
                wake: None,
            },
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("live write lease"),
            "the refusal must name the seed lease: {err}"
        );
        assert!(
            stub.state.deleted().await.is_empty(),
            "the purge must not delete the project under a live seed"
        );
        let row = crate::apps::get_by_slug(&pool, "hosted")
            .await
            .unwrap()
            .expect("refused means the row stays");
        assert_eq!(row.noite_project_id.as_deref(), Some("h-1"));
        assert!(
            crate::apps::lifecycle::operation_for(&pool, &row.id)
                .await
                .unwrap()
                .is_some(),
            "the suspended purge is resumable by the same delete"
        );

        // Once the seed ends, the same delete resumes and removes the project
        // and the row.
        crate::apps::migration::release_write_lease(&pool, &lease.id)
            .await
            .unwrap();
        let out = delete_app(
            &deps,
            &cfg,
            "hosted",
            "hosted",
            DeleteLocks {
                deploy: &deploy,
                rollback: None,
                wake: None,
            },
        )
        .await
        .expect("the retry resumes the suspended purge");
        assert_eq!(out.slug, "hosted");
        assert_eq!(stub.state.deleted().await, vec!["h-1".to_string()]);
        assert!(crate::apps::get_by_slug(&pool, "hosted")
            .await
            .unwrap()
            .is_none());
    }

    /// A suspended delete is resumed by the same app+slug+kind, not by a TTL
    /// or a broad lock clear, and its late row effect cannot hit a reused
    /// slug because the row is still present until the operation completes.
    #[tokio::test]
    async fn delete_resumes_the_exact_suspended_operation() {
        let (dir, pool, store, git, sync) = setup().await;
        let app = make_app(&pool, "groceries").await;
        let admitted = crate::apps::lifecycle::admit(
            &pool,
            &app.id,
            "groceries",
            crate::apps::lifecycle::Kind::Purge,
            None,
            None,
        )
        .await
        .unwrap();
        let deploy = std::sync::Arc::new(tokio::sync::Mutex::new(()))
            .lock_owned()
            .await;
        let deps = DeleteDeps {
            pool: &pool,
            store: &store,
            git: &git,
            sync: &sync,
            fleets: None,
            noite: None,
        };
        let cfg = DeleteConfig {
            data_dir: dir.path().to_path_buf(),
            cgroups: None,
            apps_domain: "outer.localhost".to_string(),
            cache_purge: None,
        };
        delete_app(
            &deps,
            &cfg,
            "groceries",
            "groceries",
            DeleteLocks {
                deploy: &deploy,
                rollback: None,
                wake: None,
            },
        )
        .await
        .unwrap();
        assert!(crate::apps::get_by_slug(&pool, "groceries")
            .await
            .unwrap()
            .is_none());
        assert!(crate::apps::lifecycle::operation_for(&pool, &app.id)
            .await
            .unwrap()
            .is_none());
        assert_ne!(admitted.source_key, "");
    }

    /// A second live retry is refused before any effect. Only the process
    /// holding the kernel lock runs; dropping it (a crash) lets the exact
    /// durable key resume.
    #[tokio::test]
    async fn concurrent_delete_retry_is_refused_until_the_run_guard_drops() {
        let (dir, pool, store, git, sync) = setup().await;
        let app = make_app(&pool, "groceries").await;
        store
            .put("fleets/groceries/cell/1", b"state".to_vec())
            .await
            .unwrap();
        let operation = crate::apps::lifecycle::admit(
            &pool,
            &app.id,
            "groceries",
            crate::apps::lifecycle::Kind::Purge,
            None,
            None,
        )
        .await
        .unwrap();
        let run =
            crate::apps::lifecycle::RunGuard::acquire(dir.path(), &operation.operation_id).unwrap();
        let deploy = std::sync::Arc::new(tokio::sync::Mutex::new(()))
            .lock_owned()
            .await;
        let deps = DeleteDeps {
            pool: &pool,
            store: &store,
            git: &git,
            sync: &sync,
            fleets: None,
            noite: None,
        };
        let cfg = DeleteConfig {
            data_dir: dir.path().to_path_buf(),
            cgroups: None,
            apps_domain: "outer.localhost".to_string(),
            cache_purge: None,
        };
        let err = delete_app(
            &deps,
            &cfg,
            "groceries",
            "groceries",
            DeleteLocks {
                deploy: &deploy,
                rollback: None,
                wake: None,
            },
        )
        .await
        .unwrap_err();
        assert!(
            matches!(
                err,
                DeleteError::Refused(crate::apps::lifecycle::Refusal::OperationLive { .. })
            ),
            "{err}"
        );
        assert!(store
            .get("fleets/groceries/cell/1")
            .await
            .unwrap()
            .is_some());
        drop(run);
        delete_app(
            &deps,
            &cfg,
            "groceries",
            "groceries",
            DeleteLocks {
                deploy: &deploy,
                rollback: None,
                wake: None,
            },
        )
        .await
        .unwrap();
        assert!(store
            .get("fleets/groceries/cell/1")
            .await
            .unwrap()
            .is_none());
    }

    /// A create compensation takes a purge admission before touching the
    /// hosted project, prefix or row. A rename that already owns the row makes
    /// it refuse instead of bypassing that ownership with a raw delete.
    #[tokio::test]
    async fn create_compensation_refuses_another_lifecycle_owner() {
        let (dir, pool, store, git, sync) = setup().await;
        let app = make_app(&pool, "groceries").await;
        store
            .put("fleets/groceries/cell/1", b"state".to_vec())
            .await
            .unwrap();
        crate::apps::lifecycle::admit(
            &pool,
            &app.id,
            "groceries",
            crate::apps::lifecycle::Kind::Rename,
            Some("pantry"),
            None,
        )
        .await
        .unwrap();
        let err = cleanup_failed_create(&pool, &store, &git, &sync, dir.path(), None, &app)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("different lifecycle operation"));
        assert!(store
            .get("fleets/groceries/cell/1")
            .await
            .unwrap()
            .is_some());
        assert!(crate::apps::get_by_slug(&pool, "groceries")
            .await
            .unwrap()
            .is_some());
    }

    /// Even the same app+slug+purge key is not adopted by create
    /// compensation: that suspended operation belongs to the owner's full
    /// delete, which has the complete effect set. The compensation refuses
    /// and leaves the row, op and prefix untouched.
    #[tokio::test]
    async fn create_compensation_never_adopts_a_suspended_purge() {
        let (dir, pool, store, git, sync) = setup().await;
        let app = make_app(&pool, "groceries").await;
        store
            .put("fleets/groceries/cell/1", b"state".to_vec())
            .await
            .unwrap();
        let suspended = crate::apps::lifecycle::admit(
            &pool,
            &app.id,
            "groceries",
            crate::apps::lifecycle::Kind::Purge,
            None,
            None,
        )
        .await
        .unwrap();
        let before = crate::apps::lifecycle::operation_for(&pool, &app.id)
            .await
            .unwrap()
            .unwrap();
        let err = cleanup_failed_create(&pool, &store, &git, &sync, dir.path(), None, &app)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("different lifecycle operation"));
        let after = crate::apps::lifecycle::operation_for(&pool, &app.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after.operation_id, suspended.operation_id);
        assert_eq!(after.source_key, before.source_key);
        assert!(store
            .get("fleets/groceries/cell/1")
            .await
            .unwrap()
            .is_some());
        assert!(crate::apps::get_by_slug(&pool, "groceries")
            .await
            .unwrap()
            .is_some());
    }

    /// A native failed create keeps its compensation unchanged: the row goes
    /// and the best-effort git prefix purge runs.
    #[tokio::test]
    async fn native_create_compensation_still_purges_the_native_prefix() {
        let (dir, pool, store, git, sync) = setup().await;
        let app = make_app(&pool, "groceries").await;
        store
            .put("git/groceries/MANIFEST.json", b"manifest".to_vec())
            .await
            .unwrap();
        cleanup_failed_create(&pool, &store, &git, &sync, dir.path(), None, &app)
            .await
            .unwrap();
        assert!(
            store.list("git/").await.unwrap().is_empty(),
            "a native compensation still purges its git prefix"
        );
        assert!(crate::apps::get_by_slug(&pool, "groceries")
            .await
            .unwrap()
            .is_none());
    }

    /// A hosted failed create's compensation deletes the row and the Noite
    /// project only: it never initialized a native mirror, so there is no
    /// `git/` prefix to purge and no local git dir to touch.
    #[tokio::test]
    async fn hosted_create_compensation_leaves_native_paths_alone() {
        let (dir, pool, store, git, sync) = setup().await;
        let owner = crate::apps::ensure_account(&pool, "ana@example.com")
            .await
            .unwrap();
        let mut app = crate::apps::create_hosted(&pool, &owner, "hosted", None, 10)
            .await
            .unwrap();
        app.noite_project_id = Some("h-1".to_string());
        // A pre-existing native prefix under the same slug must survive: the
        // hosted compensation has no business purging it.
        store
            .put("git/hosted/MANIFEST.json", b"irrelevant".to_vec())
            .await
            .unwrap();
        cleanup_failed_create(&pool, &store, &git, &sync, dir.path(), None, &app)
            .await
            .unwrap();
        assert_eq!(
            store.list("git/").await.unwrap(),
            vec!["git/hosted/MANIFEST.json".to_string()],
            "the native git prefix is untouched"
        );
        assert!(
            !git.repos_dir.join("hosted.git").exists(),
            "the compensation must not initialize or remove a native mirror"
        );
        assert!(crate::apps::get_by_slug(&pool, "hosted")
            .await
            .unwrap()
            .is_none());
    }

    /// A `noite` row whose hosted project is unreachable still deletes
    /// locally: the hosted delete is best-effort and never fails the app
    /// delete. No client at all warns and moves on.
    #[tokio::test]
    async fn delete_app_removes_a_hosted_row_without_a_client() {
        let (dir, pool, store, git, sync) = setup().await;
        let app = make_app(&pool, "groceries").await;
        sqlx::query("UPDATE app SET platform = 'noite', noite_project_id = 'h-1' WHERE id = ?1")
            .bind(&app.id)
            .execute(&pool)
            .await
            .unwrap();
        let deploy = std::sync::Arc::new(tokio::sync::Mutex::new(()))
            .lock_owned()
            .await;
        let deps = DeleteDeps {
            pool: &pool,
            store: &store,
            git: &git,
            sync: &sync,
            fleets: None,
            noite: None,
        };
        let cfg = DeleteConfig {
            data_dir: dir.path().to_path_buf(),
            cgroups: None,
            apps_domain: "outer.localhost".to_string(),
            cache_purge: None,
        };
        let out = delete_app(
            &deps,
            &cfg,
            "groceries",
            "groceries",
            DeleteLocks {
                deploy: &deploy,
                rollback: None,
                wake: None,
            },
        )
        .await
        .expect("hosted row must delete locally without a client");
        assert_eq!(out.slug, "groceries");
        assert!(crate::apps::get_by_slug(&pool, "groceries")
            .await
            .unwrap()
            .is_none());
    }

    /// A delete with an armed add intent resolves the tagged claim and
    /// clears the intent before the app row (and the explicit child scrub)
    /// goes away.
    #[tokio::test]
    async fn delete_resolves_an_armed_add_intent_and_its_tagged_claim() {
        let (dir, pool, store, git, sync) = setup().await;
        let app = make_app(&pool, "groceries").await;
        let fake = crate::cloudflare::fake_saas::FakeSaaS::start().await;
        let purge = CachePurge::new("zone-1".to_string(), "token-1".to_string())
            .with_api_base(fake.base_url.clone());
        let cf = fake.cf();
        let _intent = crate::apps::data_intent::arm_domain(
            &pool,
            &app.id,
            crate::apps::data_intent::DomainOperation::Add,
            "shop.example.com",
            None,
        )
        .await
        .unwrap();
        cf.create("shop.example.com", &app.id).await.unwrap();
        let deploy = std::sync::Arc::new(tokio::sync::Mutex::new(()))
            .lock_owned()
            .await;
        let deps = DeleteDeps {
            pool: &pool,
            store: &store,
            git: &git,
            sync: &sync,
            fleets: None,
            noite: None,
        };
        let cfg = DeleteConfig {
            data_dir: dir.path().to_path_buf(),
            cgroups: None,
            apps_domain: "outer.localhost".to_string(),
            cache_purge: Some(purge),
        };
        delete_app(
            &deps,
            &cfg,
            "groceries",
            "groceries",
            DeleteLocks {
                deploy: &deploy,
                rollback: None,
                wake: None,
            },
        )
        .await
        .unwrap();
        assert!(crate::apps::get_by_slug(&pool, "groceries")
            .await
            .unwrap()
            .is_none());
        assert_eq!(
            crate::apps::data_intent::unsettled_domain(&pool, &app.id)
                .await
                .unwrap(),
            0
        );
        assert_eq!(fake.calls("DELETE").len(), 1);
    }
}
