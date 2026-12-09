//! The native platform: today's implementation against the local
//! database. Zero behaviour change for unflagged apps — these are the same
//! primitives the existing call sites already use, behind the
//! [`Platform`](super::Platform) trait so later slices can switch on
//! [`PlatformKind`](super::PlatformKind).

use sqlx::SqlitePool;

use super::{CreateProject, Platform, PlatformError, ProjectGrant, ProjectRef};

/// Native backend state: the pool plus the uid/port allocation ranges.
/// The plan cap is read per owner at create time, exactly like
/// [`crate::apps::create`] callers do today.
pub struct NativePlatform {
    pool: SqlitePool,
    alloc: crate::apps::Allocation,
}

impl NativePlatform {
    pub fn new(pool: SqlitePool, alloc: crate::apps::Allocation) -> Self {
        Self { pool, alloc }
    }
}

impl Platform for NativePlatform {
    async fn create_project(&self, req: CreateProject<'_>) -> Result<ProjectRef, PlatformError> {
        let plan: Option<String> = sqlx::query_scalar("SELECT plan FROM user WHERE id = ?1")
            .bind(req.owner_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|err| PlatformError::Internal(err.into()))?;
        let app = crate::apps::create(
            &self.pool,
            req.owner_id,
            req.slug,
            req.name,
            &self.alloc,
            crate::limits::app_limit(&plan.unwrap_or_default()),
        )
        .await
        .map_err(|err| PlatformError::Internal(err.into()))?;
        Ok(ProjectRef {
            app_id: app.id,
            slug: app.slug,
            noite_project_id: None,
        })
    }

    async fn list_projects(&self, owner_id: &str) -> Result<Vec<ProjectRef>, PlatformError> {
        let apps = crate::apps::list(&self.pool)
            .await
            .map_err(|err| PlatformError::Internal(err.into()))?;
        Ok(apps
            .into_iter()
            .filter(|app| app.owner_id == owner_id)
            .map(|app| ProjectRef {
                app_id: app.id,
                slug: app.slug,
                noite_project_id: None,
            })
            .collect())
    }

    async fn delete_project(&self, project: &ProjectRef) -> Result<(), PlatformError> {
        let removed = crate::apps::delete_row(&self.pool, &project.app_id)
            .await
            .map_err(|err| PlatformError::Internal(err.into()))?;
        if removed {
            Ok(())
        } else {
            Err(PlatformError::Internal(anyhow::anyhow!(
                "native project {} is gone",
                project.slug
            )))
        }
    }

    async fn mint_grant(
        &self,
        _project: &ProjectRef,
        _scopes: &[&str],
        _label: &str,
    ) -> Result<ProjectGrant, PlatformError> {
        Ok(ProjectGrant::local())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn setup() -> (tempfile::TempDir, SqlitePool, crate::apps::Allocation) {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("outer.sqlite"))
            .await
            .unwrap();
        let alloc = crate::apps::Allocation {
            uid_range: (210_000, 210_009),
            port_range: (18_000, 18_099),
        };
        (dir, pool, alloc)
    }

    #[tokio::test]
    async fn native_round_trips_create_list_delete() {
        let (_dir, pool, alloc) = setup().await;
        let owner = crate::apps::ensure_account(&pool, "ana@example.com")
            .await
            .unwrap();
        let backend = NativePlatform::new(pool.clone(), alloc);
        let created = backend
            .create_project(CreateProject {
                owner_id: &owner,
                slug: "groceries",
                name: Some("Groceries"),
            })
            .await
            .unwrap();
        assert_eq!(created.slug, "groceries");
        assert!(created.noite_project_id.is_none());
        // The new row reads back native with no hosted id: the migration
        // default covers every pre-existing row, and new native rows keep it.
        let row = crate::apps::get_by_slug(&pool, "groceries")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.platform, crate::platform::PlatformKind::Native);
        assert_eq!(row.noite_project_id, None);
        let listed = backend.list_projects(&owner).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].app_id, created.app_id);
        backend.delete_project(&created).await.unwrap();
        assert!(backend.list_projects(&owner).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn native_create_is_scoped_to_owner() {
        let (_dir, pool, alloc) = setup().await;
        let ana = crate::apps::ensure_account(&pool, "ana@example.com")
            .await
            .unwrap();
        let bob = crate::apps::ensure_account(&pool, "bob@example.com")
            .await
            .unwrap();
        let backend = NativePlatform::new(pool.clone(), alloc);
        backend
            .create_project(CreateProject {
                owner_id: &ana,
                slug: "ana-app",
                name: None,
            })
            .await
            .unwrap();
        assert!(backend.list_projects(&bob).await.unwrap().is_empty());
        assert_eq!(backend.list_projects(&ana).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn native_mint_grant_is_local() {
        let (_dir, pool, alloc) = setup().await;
        let backend = NativePlatform::new(pool, alloc);
        let project = ProjectRef {
            app_id: "x".to_string(),
            slug: "x".to_string(),
            noite_project_id: None,
        };
        let grant = backend
            .mint_grant(&project, &["project:read"], "test")
            .await
            .unwrap();
        assert!(grant.bearer.is_empty());
    }
}
