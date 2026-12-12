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

use crate::apps::App;

/// The host suffix marking a preview: `<slug>--preview.<apps_domain>`.
/// One DNS label, so `*.outer.now` covers `<slug>--preview.outer.now`.
/// (`preview.<slug>.outer.now` would be two labels and is NOT covered.)
/// Single source: [`outer_guards::PREVIEW_HOST_SUFFIX`].
pub use outer_guards::PREVIEW_HOST_SUFFIX;

/// A preview with no request for this long is discarded by the sweep.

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

/// The public URL of `slug`'s preview.
pub fn preview_url(scheme: &str, slug: &str, apps_domain: &str, port_suffix: &str) -> String {
    format!("{scheme}://{slug}{PREVIEW_HOST_SUFFIX}.{apps_domain}{port_suffix}")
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apps;

    #[test]
    fn host_shapes_are_single_label() {
        assert_eq!(preview_key("grocery"), "grocery--preview");
        assert_eq!(
            preview_url("https", "grocery", "outer.now", ""),
            "https://grocery--preview.outer.now"
        );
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

        set_preview(&pool, &app_id, &"b".repeat(40), 1000, 18005, 18006)
            .await
            .unwrap();
        assert_eq!(count_previews(&pool).await.unwrap(), 1);
        let app = apps::get_by_id(&pool, &app_id).await.unwrap().unwrap();
        let preview = preview_of(&app).unwrap();
        assert_eq!(preview.port, 18005);

        clear_preview_row(&pool, &app_id).await.unwrap();
        assert_eq!(count_previews(&pool).await.unwrap(), 0);
        let app = apps::get_by_id(&pool, &app_id).await.unwrap().unwrap();
        assert!(preview_of(&app).is_none());
    }
}
