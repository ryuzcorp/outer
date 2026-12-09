//! The platform backend behind each app (stack spec §7 phase 3).
//!
//! Slice 1 is the scaffold plus the project lifecycle: [`Platform`] names
//! one method per effect cluster, starting with the lifecycle methods
//! (`create`/`list`/`delete` project, [`Platform::mint_grant`] with
//! caching). [`native`] runs today's implementation against the local
//! database; [`noite`] talks to the hosted Noite `/v2` API. Call sites
//! switch on [`PlatformKind`]; unflagged apps never touch
//! the Noite client.

pub mod native;
pub mod noite;
use sqlx::SqlitePool;
use std::future::Future;

pub use native::NativePlatform;
pub use noite::NoitePlatform;

/// Where one app's platform effects run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlatformKind {
    Native,
    Noite,
}

impl PlatformKind {
    /// The `app.platform` column value.
    pub fn as_str(self) -> &'static str {
        match self {
            PlatformKind::Native => "native",
            PlatformKind::Noite => "noite",
        }
    }

    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        match raw {
            "native" => Ok(PlatformKind::Native),
            "noite" => Ok(PlatformKind::Noite),
            other => anyhow::bail!("unknown platform {other:?}"),
        }
    }
}

/// What [`Platform::create_project`] needs: the owner and the slug.
/// (Plan enforcement stays in the caller: `apps::create` rechecks the
/// quota under the lock for native; Noite limits are set in slice 4.)
pub struct CreateProject<'a> {
    pub owner_id: &'a str,
    pub slug: &'a str,
    pub name: Option<&'a str>,
}

/// One project on either backend: the Outer app id and slug plus, on
/// Noite, the hosted project id every later call addresses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectRef {
    pub app_id: String,
    pub slug: String,
    /// `None` on native (the app id is the project); `Some` on Noite.
    pub noite_project_id: Option<String>,
}

/// A minted project-scoped bearer. Native calls carry no bearer: the
/// value exists so later slices thread one type through both backends.
#[derive(Debug, Clone)]
pub struct ProjectGrant {
    pub bearer: String,
    pub expires_at: std::time::Instant,
}

impl ProjectGrant {
    /// The native marker: local calls authenticate nothing per project.
    /// Never sent anywhere; never logged (it carries nothing).
    pub fn local() -> Self {
        Self {
            bearer: String::new(),
            expires_at: std::time::Instant::now(),
        }
    }
}

/// Why a platform call refused. The bearer never appears here.
#[derive(Debug, thiserror::Error)]
pub enum PlatformError {
    /// Transport failure reaching Noite.
    #[error("noite request failed: {0}")]
    Transport(String),
    /// Noite answered 4xx/5xx. The message comes from Noite's `{code,
    /// message}` body; the bearer is never part of it.
    #[error("noite refused ({status}): {message}")]
    Api { status: u16, message: String },
    /// The local database or pool failed.
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

/// One method per platform effect cluster, lifecycle first. Later slices
/// add the read/write/config/data/observe clusters; each addition lands
/// with its fail-before probe. Methods desugar to `impl Future` (not
/// `async fn`) so the `Send` bound is explicit: the lint `async_fn_in_trait`
/// is deny-by-default under this repo's clippy flags.
pub trait Platform: Send + Sync {
    /// Create the project (Noite: `POST /v2/projects` with the labels
    /// `outer.owner`/`outer.app` and an idempotency key, so a retry after
    /// a crash returns the same project instead of a second one).
    fn create_project(
        &self,
        req: CreateProject<'_>,
    ) -> impl Future<Output = Result<ProjectRef, PlatformError>> + Send;
    /// Projects visible to `owner_id` (Noite: `GET /v2/projects` filtered
    /// by the `outer.owner` label).
    fn list_projects(
        &self,
        owner_id: &str,
    ) -> impl Future<Output = Result<Vec<ProjectRef>, PlatformError>> + Send;
    /// Delete the project and everything under it (Noite: `DELETE
    /// /v2/projects/{id}` stops fleets, purges git/data/domains/cache).
    fn delete_project(
        &self,
        project: &ProjectRef,
    ) -> impl Future<Output = Result<(), PlatformError>> + Send;
    /// A short-lived project-scoped bearer for one user action
    /// (`label` names it in Noite's audit trail, e.g. `mcp:commit`).
    /// Noite caches the mint to ~80% of the grant TTL per
    /// project/scope-set/label, so one action mints at most once.
    fn mint_grant(
        &self,
        project: &ProjectRef,
        scopes: &[&str],
        label: &str,
    ) -> impl Future<Output = Result<ProjectGrant, PlatformError>> + Send;
}
pub fn dogfood_for(noite: Option<&NoitePlatform>, owner_id: &str) -> bool {
    match noite {
        Some(n) => n.dogfood_for(owner_id),
        None => false,
    }
}

/// The configured Noite client when `owner_id` is in the dogfood set
/// (`OUTER_NOITE_DOGFOOD`), else `None`: one call that both create paths
/// and the admin override share, so native stays untouched without it.
pub fn dogfood_client<'a>(
    noite: Option<&'a NoitePlatform>,
    owner_id: &str,
) -> Option<&'a NoitePlatform> {
    noite.filter(|n| n.dogfood_for(owner_id))
}
/// True when the app has deploy history: any row in `deploy` for it, or a
/// recorded tip sha. The phase-4 mover is the only path that switches such
/// an app, so `outer admin platform` refuses them (see [`refuse_switch`]).
pub async fn has_deploys(pool: &SqlitePool, app_id: &str) -> anyhow::Result<bool> {
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM deploy WHERE app_id = ?1")
        .bind(app_id)
        .fetch_one(pool)
        .await?;
    if rows > 0 {
        return Ok(true);
    }
    let tip: Option<String> = sqlx::query_scalar("SELECT last_deploy_sha FROM app WHERE id = ?1")
        .bind(app_id)
        .fetch_optional(pool)
        .await?
        .flatten();
    Ok(tip.is_some())
}

/// Refuse a platform switch for an app with deploy history: without the
/// phase-4 mover the switch would orphan its fleets, git history and data.
pub fn refuse_switch(slug: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "refusing to switch {slug:?}: it has deploys; move it with the phase-4 mover (`outer admin migrate-app`), not by flipping the flag"
    )
}

/// Provision the Noite project for a dogfood app created natively first.
///
/// The row already exists (platform `native`); on success the row flips to
/// `noite` with the hosted id. The create carries `outer.owner` plus a
/// deterministic idempotency key, so a retry after a crash adopts the
/// project the first attempt created; the `outer.app` label is then set to
/// the app id (spec §4.3), which names the row for label-filtered lookups.
/// Callers run this inside their seed-failure cleanup: any error removes
/// the row again and the slug stays claimable.
pub async fn provision_dogfood_project(
    pool: &SqlitePool,
    noite: &NoitePlatform,
    owner_id: &str,
    app: &mut crate::apps::App,
) -> anyhow::Result<()> {
    let project = noite
        .create_project(CreateProject {
            owner_id,
            slug: &app.slug,
            name: app.name.as_deref(),
        })
        .await
        .map_err(|err| anyhow::anyhow!("provisioning the hosted project: {err:#}"))?;
    let Some(hosted_id) = project.noite_project_id.clone() else {
        anyhow::bail!("provisioning the hosted project: the backend returned no project id");
    };
    noite
        .set_labels(
            &hosted_id,
            std::collections::HashMap::from([("outer.app".to_string(), app.id.clone())]),
        )
        .await
        .map_err(|err| anyhow::anyhow!("recording the outer.app label: {err:#}"))?;
    sqlx::query("UPDATE app SET platform = 'noite', noite_project_id = ?1 WHERE id = ?2")
        .bind(project.noite_project_id.as_deref())
        .bind(&app.id)
        .execute(pool)
        .await?;
    app.platform = PlatformKind::Noite;
    app.noite_project_id = project.noite_project_id;
    Ok(())
}
