//! Preview deploys (Pro): try a change at a temporary URL before it goes live.
//!
//! A preview is one extra git ref (`refs/heads/preview`) plus a short-lived
//! fleet served at `<slug>--preview.<apps_domain>`. The `--preview` suffix
//! is a single DNS label, so the existing wildcard cert covers it; a
//! sub-label (`preview.<slug>...`) would need a second cert level and is
//! refused by design. Previews get the live secrets: the preview deploy
//! injects the app's secrets as env vars exactly like a live deploy, so
//! preview code can read every secret. What stays separate is the data: the
//! preview fleet's bucket prefix (`fleets/{slug}--preview/`) is fresh and
//! empty, D1 migrations run into it from scratch, and the same pre-live
//! moderation gate that guards main deploys guards preview deploys.
//!
//! State is four columns on the app row (set or cleared together): the
//! preview commit, when it was last touched, and the preview fleet's two
//! loopback ports. One preview per app; a host-wide cap ([`MAX_PREVIEWS`]
//! default, `OUTER_PREVIEW_MAX` in config) bounds total preview fleets, and
//! previews idle longer than [`PREVIEW_IDLE_TTL`] are discarded by the
//! sleep sweep (same tick as the fleet sleep, so no new task is needed).

use sqlx::SqlitePool;

use crate::apps::{self, App};

/// The host suffix marking a preview: `<slug>--preview.<apps_domain>`.
/// One DNS label, so `*.outer.now` covers `<slug>--preview.outer.now`.
/// (`preview.<slug>.outer.now` would be two labels and is NOT covered.)
/// Single source: [`outer_guards::PREVIEW_HOST_SUFFIX`].
pub use outer_guards::PREVIEW_HOST_SUFFIX;

/// A preview with no request for this long is discarded by the sweep.
pub const PREVIEW_IDLE_TTL_MS: i64 = 24 * 60 * 60 * 1000;

/// Default cap on apps with preview state at once (host memory budget).
pub const DEFAULT_PREVIEW_MAX: usize = 20;

/// One app's active preview, resolved from its row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preview {
    pub sha: String,
    pub updated_at_ms: i64,
    pub port: u16,
    pub internal_port: u16,
}

/// The app's preview, if one is active. All four columns are set or cleared
/// together; a partially-set row (only possible after a crashed write)
/// reads as no preview rather than a broken one.
pub fn preview_of(app: &App) -> Option<Preview> {
    Some(Preview {
        sha: app.preview_sha.clone()?,
        updated_at_ms: app.preview_updated_at?,
        port: app.preview_port?,
        internal_port: app.preview_internal_port?,
    })
}

/// The fleet/bucket/workdir identity for `slug`'s preview. Distinct from the
/// live slug in every namespaced surface (bucket prefix, state dir, cgroup
/// leaf, fleet map key) while sharing the app uid (same trust domain).
pub fn preview_key(slug: &str) -> String {
    format!("{slug}{PREVIEW_HOST_SUFFIX}")
}

/// Strip the preview suffix off a fleet key or host label: `Some("grocery")`
/// for `grocery--preview`, `None` otherwise. Slugs cannot end in `-`
/// ([`crate::platform::git::manifest::validate_slug`]), so a `--preview` tail is
/// unambiguous — except a slug ending in `-preview` (`x-preview--preview`
/// strips to `x-preview`, correctly).
pub fn strip_preview_key(key: &str) -> Option<&str> {
    key.strip_suffix(PREVIEW_HOST_SUFFIX)
}

/// The public URL of `slug`'s preview.
pub fn preview_url(scheme: &str, slug: &str, apps_domain: &str, port_suffix: &str) -> String {
    format!("{scheme}://{slug}{PREVIEW_HOST_SUFFIX}.{apps_domain}{port_suffix}")
}

/// The synthetic app identity a preview fleet, deploy and proxy upstream
/// run under: the base app's id (deploy rows, secrets, moderation and D1
/// pin checks stay app-scoped) with the preview key, ports and visibility.
pub fn preview_app(app: &App) -> Option<App> {
    let preview = preview_of(app)?;
    Some(App {
        id: app.id.clone(),
        slug: preview_key(&app.slug),
        owner_id: app.owner_id.clone(),
        name: app.name.clone(),
        uid: app.uid,
        port: Some(preview.port),
        internal_port: Some(preview.internal_port),
        visibility: app.visibility,
        moderation_state: app.moderation_state,
        desired_state: app.desired_state,
        paused_reason: app.paused_reason.clone(),
        asleep_since: None,
        last_request_at: Some(preview.updated_at_ms),
        last_deploy_sha: None,
        last_activity_at: app.last_activity_at,
        expired_at: app.expired_at,
        downgraded_stopped_at: app.downgraded_stopped_at,
        created_at: app.created_at,
        always_on: false,
        access_mode: app.access_mode,
        access_hash: app.access_hash.clone(),
        access_version: app.access_version,
        adults_only: app.adults_only,
        notify_owner: app.notify_owner,
        notify_token_gen: app.notify_token_gen,
        preview_sha: None,
        preview_updated_at: None,
        preview_port: None,
        preview_internal_port: None,
        browser_telemetry: app.browser_telemetry,
        // Previews are local fleet renders, never hosted projects: a
        // synthetic preview row must not inherit the source app's backend,
        // or proxy and delete paths would address a Noite project id that
        // names the app's live project (or nothing at all).
        platform: crate::platform::PlatformKind::Native,
        noite_project_id: None,
    })
}

/// Record a new (or refreshed) preview on the app row: the commit plus
/// freshly claimed fleet ports, with the touch timestamp. The caller holds
/// the app's deploy lock, so two racing previews serialize here.
pub async fn set_preview(
    pool: &SqlitePool,
    app_id: &str,
    sha: &str,
    now_ms: i64,
    port: u16,
    internal_port: u16,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE app SET preview_sha = ?1, preview_updated_at = ?2, \
         preview_port = ?3, preview_internal_port = ?4 WHERE id = ?5",
    )
    .bind(sha)
    .bind(now_ms)
    .bind(port as i64)
    .bind(internal_port as i64)
    .bind(app_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// A preview request counts as activity: the idle TTL measures from the
/// last request, not the last commit.
pub async fn touch_preview(pool: &SqlitePool, app_id: &str, now_ms: i64) -> anyhow::Result<()> {
    sqlx::query("UPDATE app SET preview_updated_at = ?1 WHERE id = ?2 AND preview_sha IS NOT NULL")
        .bind(now_ms)
        .bind(app_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Clear the preview columns. The fleet, bundles and manifest entry are the
/// caller's to clean (see [`discard_state`]).
pub async fn clear_preview_row(pool: &SqlitePool, app_id: &str) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE app SET preview_sha = NULL, preview_updated_at = NULL, \
         preview_port = NULL, preview_internal_port = NULL WHERE id = ?1",
    )
    .bind(app_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// How many apps hold preview state right now (the host-cap numerator).
pub async fn count_previews(pool: &SqlitePool) -> anyhow::Result<u64> {
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM app WHERE preview_sha IS NOT NULL")
        .fetch_optional(pool)
        .await?
        .unwrap_or(0);
    Ok(count.max(0) as u64)
}

/// The oldest preview touch on the host, for the host-cap refusal's
/// `retry_after_s`: the first moment a slot may free up (oldest expiry).
pub async fn oldest_preview_touch(pool: &SqlitePool) -> anyhow::Result<Option<i64>> {
    sqlx::query_scalar::<_, Option<i64>>(
        "SELECT MIN(preview_updated_at) FROM app WHERE preview_sha IS NOT NULL",
    )
    .fetch_one(pool)
    .await
    .map_err(anyhow::Error::from)
}

/// Apps whose preview outlived the idle TTL: `(app_id, slug)` in no
/// particular order. The sweep discards each (fleet stop, row clear,
/// bundle + manifest cleanup) and moves on; one app's failure warns.
pub async fn expired_previews(
    pool: &SqlitePool,
    now_ms: i64,
) -> anyhow::Result<Vec<(String, String)>> {
    sqlx::query_as::<_, (String, String)>(
        "SELECT id, slug FROM app WHERE preview_sha IS NOT NULL AND preview_updated_at < ?1",
    )
    .bind(now_ms - PREVIEW_IDLE_TTL_MS)
    .fetch_all(pool)
    .await
    .map_err(anyhow::Error::from)
}

/// Preview D1 migrations check their edited-after-apply pins against the
/// live pins, but are never recorded (see `Deployer::migrate`'s `record`
/// flag): the preview database is disposable (fresh prefix per preview
/// lineage), cello's own `d1_migrations` journal in the preview database
/// makes repeat applies idempotent, and the live gate still refuses an
/// edited migration on the next live deploy.
///
/// Whether `host` (a bare host, port already stripped, lowercased) is a
/// preview host, and if so the base slug: `grocery--preview` → `grocery`.
pub fn preview_slug_for(host: &str, apps_domain: &str) -> Option<String> {
    let domain = apps_domain.trim().trim_matches('.').to_lowercase();
    let host = host.trim().trim_matches('.').to_lowercase();
    let label = host.strip_suffix(&domain)?.strip_suffix('.')?;
    if label.is_empty() || label.contains('.') {
        return None;
    }
    strip_preview_key(label).map(str::to_string)
}

/// Drop an app's preview deploy rows. A discarded (or promoted) preview's
/// successes must not route the next preview's first deploy: the pipeline
/// uploads before migrating only when no successful preview run exists, and
/// old rows would flip it to migrate-first against an empty namespace.
/// Live (`kind = 'main'`) rows are untouched.
pub async fn delete_preview_deploys(pool: &SqlitePool, app_id: &str) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM deploy WHERE app_id = ?1 AND kind = 'preview'")
        .bind(app_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Stop the preview fleet and wipe its trial state: the data namespace
/// (`fleets/{slug}--preview/`), the preview key's local state, the preview
/// deploy rows, and the app row's preview columns. The manifest entry is the
/// caller's: discard clears it via [`crate::platform::git::manifest::clear_preview`],
/// promote via [`crate::platform::git::manifest::promote_preview`] (both already run
/// under the slug lock). Holds the preview key's wake lock throughout, so a
/// request that queued behind the stop re-reads the cleared row and bails
/// instead of respawning the fleet mid-cleanup. Idempotent: stopping and
/// wiping are no-ops when already gone; the row clear is the caller's to
/// order (discard clears it only after the manifest, promote after its
/// fast-forward).
pub async fn clear_preview_trial_state(
    pool: &SqlitePool,
    store: &crate::store::Store,
    git: &crate::platform::git::GitConfig,
    fleets: &crate::fleet::manager::FleetManager,
    app_id: &str,
    slug: &str,
) -> anyhow::Result<()> {
    let key = preview_key(slug);
    let wlock = fleets.wake_lock(&key).await;
    let _wake = wlock.lock().await;
    // Already holding the wake lock: `stop_tracked`, not `stop_preview`.
    fleets.stop_tracked(&key).await;
    // The preview's fresh namespace: D1/KV/R2 data plus the fleet's
    // `deploy/current.json`. Without this wipe the next preview would
    // inherit the discarded lineage's data.
    store.delete_prefix(&format!("fleets/{key}/")).await?;
    crate::apps::local::remove_local_state(
        &fleets.data_dir(),
        git,
        fleets.cgroups_anchor().as_deref(),
        &key,
    )
    .await?;
    delete_preview_deploys(pool, app_id).await?;
    clear_preview_row(pool, app_id).await?;
    Ok(())
}

/// Drop a preview completely: the manifest entry goes first (under the slug
/// lock, bundles included), then the fleet stops and the trial state is
/// wiped under the preview wake lock. A failure keeps the row, so a retried
/// discard finishes the job. Idempotent: discarding twice is a quiet
/// `false`. Shared by the discard tool and the expiry sweep.
pub async fn discard_state(
    pool: &SqlitePool,
    store: &crate::store::Store,
    git: &crate::platform::git::GitConfig,
    sync: &crate::platform::git::GitSync,
    fleets: &crate::fleet::manager::FleetManager,
    app_id: &str,
    slug: &str,
) -> anyhow::Result<bool> {
    let app = crate::apps::get_by_id(pool, app_id).await?;
    let Some(app) = app else {
        return Ok(false);
    };
    if app.slug != slug || preview_of(&app).is_none() {
        return Ok(false);
    }
    // The manifest clear is a native source mutation. Admission precedes it,
    // so a fenced app's preview survives the sweep until its move ends; the
    // clone is dropped before the fleet/row cleanup below.
    let admitted = sync.admit(pool, app_id, "preview-discard").await?;
    crate::platform::git::manifest::clear_preview(store, git, &admitted, slug).await?;
    drop(admitted);
    clear_preview_trial_state(pool, store, git, fleets, app_id, slug).await?;
    Ok(true)
}

/// Discard every preview idle past [`PREVIEW_IDLE_TTL_MS`]: the manifest
/// entry, fleet, namespace and row go away, so the next preview starts from
/// a clean slate. Returns the discarded slugs. One app's failure warns and
/// the rest still expire (the sweep retries the failed one next tick).
pub async fn expire_due(
    pool: &SqlitePool,
    store: &crate::store::Store,
    git: &crate::platform::git::GitConfig,
    sync: &crate::platform::git::GitSync,
    fleets: &crate::fleet::manager::FleetManager,
) -> anyhow::Result<Vec<String>> {
    let due = expired_previews(pool, apps::now_ms()).await?;
    let mut expired = Vec::new();
    for (app_id, slug) in due {
        match discard_state(pool, store, git, sync, fleets, &app_id, &slug).await {
            Ok(true) => expired.push(slug),
            Ok(false) => {}
            Err(err) => {
                tracing::warn!(slug = %slug, error = %format!("{err:#}"), "preview expiry failed");
            }
        }
    }
    Ok(expired)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app_with_preview() -> App {
        App {
            id: "app1".to_string(),
            slug: "grocery".to_string(),
            owner_id: "owner1".to_string(),
            name: None,
            uid: Some(10001),
            port: Some(18001),
            internal_port: Some(18002),
            visibility: apps::Visibility::Unlisted,
            moderation_state: apps::ModerationState::Ok,
            desired_state: apps::serving::DesiredState::Running,
            paused_reason: None,
            asleep_since: None,
            last_request_at: Some(1000),
            last_deploy_sha: Some("a".repeat(40)),
            last_activity_at: 0,
            expired_at: None,
            downgraded_stopped_at: None,
            access_mode: crate::access::AccessMode::Open,
            access_hash: None,
            access_version: 0,
            adults_only: false,
            notify_owner: true,
            notify_token_gen: 0,
            browser_telemetry: false,
            platform: crate::platform::PlatformKind::Native,
            noite_project_id: None,
            created_at: 500,
            always_on: false,
            preview_sha: Some("b".repeat(40)),
            preview_updated_at: Some(2000),
            preview_port: Some(18003),
            preview_internal_port: Some(18004),
        }
    }

    #[test]
    fn host_shapes_are_single_label() {
        assert_eq!(preview_key("grocery"), "grocery--preview");
        assert_eq!(strip_preview_key("grocery--preview"), Some("grocery"));
        assert_eq!(strip_preview_key("x-preview--preview"), Some("x-preview"));
        assert_eq!(strip_preview_key("grocery"), None);
        assert_eq!(strip_preview_key("grocery--other"), None);
        assert_eq!(
            preview_url("https", "grocery", "outer.now", ""),
            "https://grocery--preview.outer.now"
        );
        assert_eq!(
            preview_slug_for("grocery--preview.outer.now", "outer.now"),
            Some("grocery".to_string())
        );
        assert_eq!(preview_slug_for("grocery.outer.now", "outer.now"), None);
        assert_eq!(
            preview_slug_for("preview.grocery.outer.now", "outer.now"),
            None,
            "a sub-label is not a preview host"
        );
    }

    #[test]
    fn synthetic_app_shares_id_but_not_ports() {
        let app = app_with_preview();
        let fleet = preview_app(&app).unwrap();
        assert_eq!(fleet.slug, "grocery--preview");
        assert_eq!(fleet.id, app.id);
        assert_eq!(fleet.uid, app.uid);
        assert_eq!(fleet.port, Some(18003));
        assert_eq!(fleet.internal_port, Some(18004));
        assert_eq!(fleet.last_request_at, Some(2000));
        let mut partial = app.clone();
        partial.preview_port = None;
        assert!(preview_of(&partial).is_none());
        let mut cleared = app.clone();
        cleared.preview_sha = None;
        cleared.preview_updated_at = None;
        cleared.preview_port = None;
        cleared.preview_internal_port = None;
        assert!(preview_of(&cleared).is_none());
        // The synthetic preview is always a local fleet render, even when
        // the source app is hosted on Noite.
        let mut hosted = app.clone();
        hosted.platform = crate::platform::PlatformKind::Noite;
        hosted.noite_project_id = Some("h-1".to_string());
        let hosted_fleet = preview_app(&hosted).unwrap();
        assert_eq!(hosted_fleet.platform, crate::platform::PlatformKind::Native);
        assert_eq!(hosted_fleet.noite_project_id, None);
    }

    async fn pool() -> SqlitePool {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("test.sqlite"))
            .await
            .unwrap();
        std::mem::forget(dir);
        pool
    }

    async fn seed_app(pool: &SqlitePool) -> String {
        let owner = apps::ensure_account(pool, "ana@example.com").await.unwrap();
        let alloc = apps::Allocation {
            uid_range: (210000, 210003),
            port_range: (18000, 18009),
        };
        let app = apps::create(pool, &owner, "grocery", None, &alloc, 10)
            .await
            .unwrap();
        app.id
    }

    #[tokio::test]
    async fn preview_row_lifecycle() {
        let pool = pool().await;
        let app_id = seed_app(&pool).await;
        assert_eq!(count_previews(&pool).await.unwrap(), 0);
        assert!(oldest_preview_touch(&pool).await.unwrap().is_none());

        set_preview(&pool, &app_id, &"b".repeat(40), 1000, 18005, 18006)
            .await
            .unwrap();
        assert_eq!(count_previews(&pool).await.unwrap(), 1);
        assert_eq!(oldest_preview_touch(&pool).await.unwrap(), Some(1000));
        let app = apps::get_by_id(&pool, &app_id).await.unwrap().unwrap();
        let preview = preview_of(&app).unwrap();
        assert_eq!(preview.port, 18005);

        touch_preview(&pool, &app_id, 2000).await.unwrap();
        let app = apps::get_by_id(&pool, &app_id).await.unwrap().unwrap();
        assert_eq!(preview_of(&app).unwrap().updated_at_ms, 2000);
        assert!(expired_previews(&pool, 2000 + PREVIEW_IDLE_TTL_MS - 1)
            .await
            .unwrap()
            .is_empty());
        let due = expired_previews(&pool, 2000 + PREVIEW_IDLE_TTL_MS + 1)
            .await
            .unwrap();
        assert_eq!(due, vec![(app_id.clone(), "grocery".to_string())]);

        clear_preview_row(&pool, &app_id).await.unwrap();
        assert_eq!(count_previews(&pool).await.unwrap(), 0);
        let app = apps::get_by_id(&pool, &app_id).await.unwrap().unwrap();
        assert!(preview_of(&app).is_none());
    }

    #[tokio::test]
    async fn discard_and_expiry_clear_state() {
        let pool = pool().await;
        let app_id = seed_app(&pool).await;
        let dir = tempfile::tempdir().unwrap();
        let git = crate::platform::git::GitConfig::new(dir.path().join("git"), None);
        let sync = crate::platform::git::GitSync::default();
        let store = crate::store::Store::memory();
        let fleets =
            crate::fleet::manager::FleetManager::new(crate::fleet::manager::ManagerSettings {
                data_dir: dir.path().join("data"),
                cello_bin: "cello".to_string(),
                storage: crate::fleet::manager::FleetStorage {
                    endpoint: "http://127.0.0.1:1".to_string(),
                    region: "test".to_string(),
                    bucket: "b".to_string(),
                    credentials: crate::store::credentials::CredentialSource::Static {
                        access_key_id: "k".to_string(),
                        secret_access_key: "s".to_string(),
                    },
                },
                cgroups: None,
                memory_max_bytes: 0,
                cpu_max: "1".to_string(),
                sleep_after: std::time::Duration::from_secs(60),
                credential_refresh_after: std::time::Duration::from_secs(60),
                wake_timeout: std::time::Duration::from_secs(1),
                wake_concurrency: 1,
                secrets_key: crate::secrets::SecretsKey::test_key(),
                always_on_max: 10,
                preview_max: 20,
            });
        // No manifest and no fleet: discard still clears the row and
        // answers true once, then false.
        set_preview(&pool, &app_id, &"b".repeat(40), 1000, 18005, 18006)
            .await
            .unwrap();
        assert!(
            discard_state(&pool, &store, &git, &sync, &fleets, &app_id, "grocery")
                .await
                .unwrap()
        );
        assert!(preview_of(&apps::get_by_id(&pool, &app_id).await.unwrap().unwrap()).is_none());
        assert!(
            !discard_state(&pool, &store, &git, &sync, &fleets, &app_id, "grocery")
                .await
                .unwrap()
        );

        // A stale preview expires at once; a fresh one survives the sweep.
        set_preview(&pool, &app_id, &"b".repeat(40), 1000, 18005, 18006)
            .await
            .unwrap();
        assert_eq!(
            expire_due(&pool, &store, &git, &sync, &fleets)
                .await
                .unwrap(),
            vec!["grocery".to_string()]
        );
        assert!(preview_of(&apps::get_by_id(&pool, &app_id).await.unwrap().unwrap()).is_none());
        set_preview(
            &pool,
            &app_id,
            &"b".repeat(40),
            apps::now_ms(),
            18005,
            18006,
        )
        .await
        .unwrap();
        assert!(expire_due(&pool, &store, &git, &sync, &fleets)
            .await
            .unwrap()
            .is_empty());
        sqlx::query("UPDATE app SET preview_updated_at = ?1 WHERE id = ?2")
            .bind(1000)
            .bind(&app_id)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            expire_due(&pool, &store, &git, &sync, &fleets)
                .await
                .unwrap(),
            vec!["grocery".to_string()]
        );
        assert!(preview_of(&apps::get_by_id(&pool, &app_id).await.unwrap().unwrap()).is_none());
    }

    #[tokio::test]
    async fn discard_wipes_preview_namespace_and_deploy_signal() {
        let pool = pool().await;
        let app_id = seed_app(&pool).await;
        let dir = tempfile::tempdir().unwrap();
        let git = crate::platform::git::GitConfig::new(dir.path().join("git"), None);
        let sync = crate::platform::git::GitSync::default();
        let store = crate::store::Store::memory();
        let fleets =
            crate::fleet::manager::FleetManager::new(crate::fleet::manager::ManagerSettings {
                data_dir: dir.path().join("data"),
                cello_bin: "cello".to_string(),
                storage: crate::fleet::manager::FleetStorage {
                    endpoint: "http://127.0.0.1:1".to_string(),
                    region: "test".to_string(),
                    bucket: "b".to_string(),
                    credentials: crate::store::credentials::CredentialSource::Static {
                        access_key_id: "k".to_string(),
                        secret_access_key: "s".to_string(),
                    },
                },
                cgroups: None,
                memory_max_bytes: 0,
                cpu_max: "1".to_string(),
                sleep_after: std::time::Duration::from_secs(60),
                credential_refresh_after: std::time::Duration::from_secs(60),
                wake_timeout: std::time::Duration::from_secs(1),
                wake_concurrency: 1,
                secrets_key: crate::secrets::SecretsKey::test_key(),
                always_on_max: 10,
                preview_max: 20,
            });
        set_preview(&pool, &app_id, &"b".repeat(40), 1000, 18005, 18006)
            .await
            .unwrap();
        // Stale lineage state: the previous preview's data namespace plus
        // its successful deploy row (the first-deploy routing signal).
        store
            .put(
                "fleets/grocery--preview/deploy/current.json",
                b"{}".to_vec(),
            )
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO deploy (id, app_id, sha, status, kind, created_at) \
             VALUES ('d1', ?1, ?2, 'success', 'preview', 1000)",
        )
        .bind(&app_id)
        .bind("b".repeat(40))
        .execute(&pool)
        .await
        .unwrap();
        assert!(
            discard_state(&pool, &store, &git, &sync, &fleets, &app_id, "grocery")
                .await
                .unwrap()
        );
        assert!(
            store
                .list("fleets/grocery--preview/")
                .await
                .unwrap()
                .is_empty(),
            "discard wipes the preview namespace so the next preview starts clean"
        );
        let leftover: Vec<String> =
            sqlx::query_scalar("SELECT id FROM deploy WHERE app_id = ?1 AND kind = 'preview'")
                .bind(&app_id)
                .fetch_all(&pool)
                .await
                .unwrap();
        assert!(
            leftover.is_empty(),
            "discard drops preview deploy rows so the next preview routes as a first deploy: {leftover:?}"
        );
    }
}
