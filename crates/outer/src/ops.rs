//! Operator-CLI app operations. The native backend is gone: create and
//! deploy refuse (hosted creation/deploys happen through the MCP tools,
//! which seed the hosted repo and join the production deploy); delete
//! runs the shared core.

use sqlx::SqlitePool;

use crate::apps::{self, App};
use crate::platform::commit::Author;
use crate::store::Store;
use crate::templates;

/// Operator-CLI deploy outcome summary. The CLI create/deploy paths
/// refuse before constructing one; the type remains for their
/// signatures and JSON printing.
#[derive(Debug, Clone, serde::Serialize)]
pub struct DeployOutcome {
    pub status: &'static str,
    pub reloaded: bool,
}

/// Everything an operator-CLI app operation touches.
pub struct Platform {
    pub pool: SqlitePool,
    pub store: Store,
    /// Commit identities are `<account-id>@users.noreply.<domain>`.
    pub domain: String,
    /// Hosted Noite client (`OUTER_NOITE_*`), when configured.
    pub noite: Option<crate::platform::NoitePlatform>,
    /// Hosted-only creation (`OUTER_HOSTED_ONLY`): when on, the operator
    /// CLI refuses every create (see [`create_app`]) rather than falling
    /// back to a native app.
    pub hosted_only: bool,
}

pub fn noreply_author(account_id: &str, email: &str, domain: &str) -> Author {
    let name = email.split('@').next().unwrap_or(email).to_string();
    Author {
        name,
        email: format!("{account_id}@users.noreply.{domain}"),
    }
}

/// Create `slug` for `owner_email`. The native backend was removed and a
/// hosted create must seed the hosted repo and join its production deploy
/// (the MCP `create_app` path), so the operator CLI refuses every create:
/// hosted-only mode first, then dogfood accounts, then the native removal.
pub async fn create_app(
    p: &Platform,
    owner_email: &str,
    slug: &str,
    _name: Option<&str>,
    _description: Option<&str>,
    _template: templates::Template,
) -> anyhow::Result<(App, DeployOutcome)> {
    if p.hosted_only {
        anyhow::bail!(
            "{slug:?} cannot be created by the operator CLI while OUTER_HOSTED_ONLY is on: hosted-only mode creates every new app on Noite; use the MCP create_app tool (or the console), which seeds the hosted repo and joins its production deploy; the operator CLI cannot do that yet"
        );
    }
    apps::validate_slug(slug)?;
    let owner_id = apps::ensure_account(&p.pool, owner_email).await?;
    if crate::platform::dogfood_client(p.noite.as_ref(), &owner_id).is_some() {
        anyhow::bail!(
            "{slug:?} is a dogfood (hosted) account: create it through the MCP create_app tool, which seeds the hosted repo and joins its production deploy; the operator CLI cannot do that yet"
        );
    }
    anyhow::bail!(
        "{slug:?} cannot be created by the operator CLI: the native backend was removed; use the MCP create_app tool (or the console), which seeds the hosted repo and joins its production deploy"
    );
}

/// Deploy `slug`. The operator CLI has no hosted deploy join (it cannot
/// read the hosted repo tip or seed commits), so it refuses outright:
/// commit and deploy through the MCP tools.
pub async fn deploy_app(_p: &Platform, slug: &str) -> anyhow::Result<DeployOutcome> {
    anyhow::bail!(
        "deploying {slug:?} through the operator CLI is removed: the native backend was removed and the CLI cannot deploy hosted apps; commit and deploy through the MCP deploy tools"
    );
}

/// Delete `slug`: the operator CLI's path to the same core the MCP
/// `delete_app` tool runs. `confirm` is the slug itself there (the operator
/// typed the command).
pub async fn delete_app(
    p: &Platform,
    cfg: &crate::apps::delete::DeleteConfig,
    slug: &str,
    confirm: &str,
    locks: crate::apps::delete::DeleteLocks<'_>,
) -> anyhow::Result<crate::apps::delete::DeleteOutput> {
    let deps = crate::apps::delete::DeleteDeps {
        pool: &p.pool,
        store: &p.store,
        noite: p.noite.as_ref(),
    };
    crate::apps::delete::delete_app(&deps, cfg, slug, confirm, locks)
        .await
        .map_err(|err| anyhow::anyhow!("{err:#}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Hosted-only mode refuses the operator CLI create outright: the CLI
    /// cannot seed the hosted repo and join its production deploy, so it
    /// must never fall back to a native row (and leaves nothing behind).
    #[tokio::test]
    async fn hosted_only_refuses_cli_create() {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("outer.sqlite"))
            .await
            .unwrap();
        let p = Platform {
            pool: pool.clone(),
            store: Store::memory(),
            domain: "outer.localhost".to_string(),
            noite: None,
            hosted_only: true,
        };
        let err = create_app(
            &p,
            "ana@example.com",
            "gated-shop",
            None,
            None,
            crate::templates::Template::App,
        )
        .await
        .expect_err("hosted-only must refuse the CLI create");
        let message = format!("{err:#}");
        assert!(
            message.contains("OUTER_HOSTED_ONLY") && message.contains("MCP create_app"),
            "refusal must name hosted-only mode and the MCP path: {message}"
        );
        assert!(
            crate::apps::get_by_slug(&pool, "gated-shop")
                .await
                .unwrap()
                .is_none(),
            "the refused create left no app row"
        );
        drop(p);
        pool.close().await;
    }
}
