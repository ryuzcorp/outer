//! Operator-CLI app operations. Create and deploy run the hosted Noite
//! path (provision, seed and production-deploy join, mirroring the MCP
//! `create_app`/`commit` tools); delete runs the shared core. There is
//! no native fallback: without a configured Noite client, or for a
//! native-flagged row, create/deploy refuse instead.

use anyhow::Context as _;
use sqlx::SqlitePool;

use crate::apps::{self, App};
use crate::platform::commit::Author;
use crate::store::Store;
use crate::templates;

/// Operator-CLI deploy outcome summary: the hosted attempt's terminal
/// (or tool-wait-capped) status in the Outer deploy vocabulary, and
/// whether a local fleet was reloaded (never, on the hosted path).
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
    /// Hosted Noite client (`OUTER_NOITE_*`), when configured. Every
    /// create/deploy runs through it; `None` refuses (see [`create_app`]).
    pub noite: Option<crate::platform::NoitePlatform>,
    /// Hosted-only creation (`OUTER_HOSTED_ONLY`): named in the refusal
    /// when no Noite client is configured under it. The hosted path
    /// itself does not branch on it: with the native backend gone, a
    /// configured client creates hosted for every account, exactly like
    /// the MCP tools.
    pub hosted_only: bool,
    /// Platform data dir: the lifecycle run-guard dir the failed-create
    /// cleanup takes (the same dir `serve` passes as `delete_cfg.data_dir`).
    pub data_dir: std::path::PathBuf,
    /// Jev client for the slug/name check on create; `None` is localhost
    /// dev without the Cloudflare pair (warns and passes, like the gate).
    pub jev: Option<crate::moderation::JevClient>,
    /// How long a hosted deploy join polls for a terminal status
    /// (`OUTER_TOOL_WAIT_S`); on expiry the outcome reports the
    /// still-running status, like the MCP tools' `building` answer.
    pub tool_wait: std::time::Duration,
    /// The informational plans page quota refusals link to
    /// (`{platform_url}/account/plans`).
    pub plans_url: String,
}

pub fn noreply_author(account_id: &str, email: &str, domain: &str) -> Author {
    let name = email.split('@').next().unwrap_or(email).to_string();
    Author {
        name,
        email: format!("{account_id}@users.noreply.{domain}"),
    }
}

/// Create `slug` for `owner_email` from the vendored `template` starter
/// and deploy it, on the hosted path. Mirrors the MCP `create_app` tool:
/// cheap checks (slug shape, brand, app quota, Jev) first, the template
/// materialized before the app row exists, then a hosted row, the
/// migration write lease, project provisioning and the hosted seed
/// commit; a seeding failure removes the row and the just-created
/// project again (`cleanup_failed_create`), so the slug stays claimable.
/// The seed push already queued Noite's production attempt, so the
/// deploy joins that attempt instead of triggering a second one. A
/// failed or still-running first deploy comes back in the outcome (the
/// app row stays), exactly like the MCP tool's deploy object.
///
/// Activation is the configured Noite client, as on the MCP path: with
/// the native backend gone there is no native create to fall back to, so
/// a missing client refuses (naming hosted-only mode when it is on)
/// before anything is materialized or inserted.
pub async fn create_app(
    p: &Platform,
    owner_email: &str,
    slug: &str,
    name: Option<&str>,
    description: Option<&str>,
    template: templates::Template,
) -> anyhow::Result<(App, DeployOutcome)> {
    apps::validate_slug(slug)?;
    // The seed commit carries the brand: it overwrites the template's own
    // `brand.json` with the new app's values, resolved here so the row
    // below keeps the same display name.
    let display_name = crate::brand::resolve_brand(slug, name, description)
        .map(|brand| brand.name)
        .context("resolving the app brand")?;
    let owner_id = apps::ensure_account(&p.pool, owner_email).await?;
    let Some(noite) = p.noite.as_ref() else {
        anyhow::bail!(no_noite_client_message(slug, p.hosted_only));
    };
    // The app-slot quota and the Jev name check run before any row
    // exists, in the MCP tool's order, so refused text costs nothing and
    // Jev never sees a name the cheap checks already refused.
    crate::mcp::tools::check_app_quota(&p.pool, &p.plans_url, &owner_id)
        .await
        .map_err(|err| anyhow::anyhow!("{err}"))?;
    apps::check_slug_profanity(p.jev.as_ref(), slug, name, description).await?;
    let scratch = tempfile::tempdir().context("template scratch dir")?;
    let tree = scratch.path().join("tree");
    let reference = templates::materialize(&p.store, template, &tree).await?;
    crate::templates::write_brand(&tree, slug, name, description)?;
    let plan = crate::mcp::tools::plan_of(&p.pool, &owner_id)
        .await
        .map_err(|err| anyhow::anyhow!("{err}"))?;
    // `create_hosted` rechecks the quota under the write lock; the early
    // check above only refuses before the template work.
    let mut app = apps::create_hosted(
        &p.pool,
        &owner_id,
        slug,
        Some(&display_name),
        crate::mcp::tools::app_limit(&plan),
    )
    .await?;
    let message = template.seed_message(&reference.sha);
    let seeded = async {
        // The seed is this app's first hosted write: take the app's
        // migration write lease before provisioning. A Purge/rename admitted
        // first holds `lifecycle_operation_id`, so this refuses before any
        // project exists (owner delete racing the create); a Purge that
        // starts later refuses its hosted effect while this lease is live.
        // The clone lives to the end of the block, so the lease covers
        // provisioning and the seed commit.
        let _admitted = crate::apps::migration::WriteLeaseGuard::acquire(
            &p.pool,
            &app.id,
            &format!("outer-create-seed-{}", std::process::id()),
            "create-seed",
            std::time::Duration::from_secs(300),
        )
        .await?;
        // Provision first: on failure the cleanup below removes the row
        // (and the project, once its id is known) and the slug stays
        // claimable. The project create is idempotent on the owner and
        // slug, so a retried attempt adopts the first attempt's project.
        crate::platform::provision_dogfood_project(&p.pool, noite, &owner_id, &mut app).await?;
        let hosted_id = app
            .noite_project_id
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("the hosted project has no id after provisioning"))?;
        let project = crate::platform::ProjectRef {
            app_id: app.id.clone(),
            slug: app.slug.clone(),
            noite_project_id: Some(hosted_id.to_string()),
        };
        // The project starts empty: push the seed to its `main` now,
        // before the first deploy and before the row can serve. A failure
        // lands in the seed-failure cleanup below, so no app is left with
        // an empty hosted repo. Deterministic idempotency keys make a
        // retry replay rather than duplicate the root commit.
        crate::platform::seed_hosted_project(noite, &project, &tree, &message).await
    }
    .await;
    let sha = match seeded {
        Ok(sha) => sha,
        Err(err) => {
            if let Err(cleanup) = crate::apps::delete::cleanup_failed_create(
                &p.pool,
                &p.store,
                &p.data_dir,
                p.noite.as_ref(),
                &app,
            )
            .await
            {
                return Err(err.context(format!(
                    "seeding {slug} from the template; create cleanup refused: {cleanup:#}"
                )));
            }
            return Err(err.context(format!("seeding {slug} from the template")));
        }
    };
    // Join the production attempt the seed push queued (never a second
    // deploy), with the same admission gates as the MCP seed deploy.
    let project = crate::platform::project_ref(&app).map_err(|err| anyhow::anyhow!("{err}"))?;
    let outcome =
        hosted_deploy(p, noite, &app, &project, &sha, "seed-deploy", "cli:create").await?;
    // New Pro apps default to keep-warm only once the seed is in place
    // and its deploy admitted; a failed seed removed the row above, so
    // there is nothing to flag early. Best effort: the app stays usable.
    if plan == "pro" {
        match apps::always_on::set_always_on(&p.pool, &app.id, true, &plan).await {
            Ok(()) => app.always_on = true,
            Err(err) => tracing::warn!(
                slug = %slug,
                error = %format!("{err:#}"),
                "pro default keep-warm flag not set; set it later"
            ),
        }
    }
    Ok((app, outcome))
}

/// The missing-client refusal for create, before any row or project
/// exists. Hosted-only mode is named when on (the boot config refuses
/// that combination too; this keeps the CLI honest on its own).
fn no_noite_client_message(slug: &str, hosted_only: bool) -> String {
    if hosted_only {
        format!(
            "{slug:?} cannot be created: hosted-only mode is on but no Noite client is configured (OUTER_NOITE_*): refusing to create a native app"
        )
    } else {
        format!(
            "{slug:?} cannot be created by the operator CLI: no hosted Noite client is configured (OUTER_NOITE_*), and the native backend was removed; configure Noite or use the MCP create_app tool (or the console), which seeds the hosted repo and joins its production deploy"
        )
    }
}

/// Join (and, when Noite queued none, trigger) the production deploy of
/// `sha`, behind the shared build-quota and storage-freeze gates, then
/// poll to a terminal status or the tool wait. A failed or still-running
/// attempt is reported in the outcome, not as an error — the caller
/// (main's `end_outcome`, or the MCP-shaped answer) decides what it means.
async fn hosted_deploy(
    p: &Platform,
    noite: &crate::platform::NoitePlatform,
    app: &App,
    project: &crate::platform::ProjectRef,
    sha: &str,
    key_prefix: &str,
    label: &str,
) -> anyhow::Result<DeployOutcome> {
    crate::mcp::tools::check_build_quota(&p.pool, &p.plans_url, &app.owner_id)
        .await
        .map_err(|err| anyhow::anyhow!("{err}"))?;
    crate::mcp::tools::check_storage_writable(&p.pool, &p.plans_url, app)
        .await
        .map_err(|err| anyhow::anyhow!("{err}"))?;
    let key = crate::mcp::tools::write_key_for(key_prefix, &[&app.id, sha]);
    let info = noite
        .ensure_production_deploy(project, sha, &key, label)
        .await
        .map_err(|err| anyhow::anyhow!("{err}"))?;
    let info =
        crate::mcp::tools::poll_noite_deploy(noite, project, &info.deploy_id, p.tool_wait, label)
            .await
            .map_err(|err| anyhow::anyhow!("{err}"))?;
    Ok(DeployOutcome {
        status: outcome_status(&info.status),
        reloaded: false,
    })
}

/// A deploy status in the outcome vocabulary: the known Outer statuses
/// keep their literal, an unknown terminal status reads as failed, and
/// anything else is still running.
fn outcome_status(status: &str) -> &'static str {
    match status {
        "success" => "success",
        "failed" => "failed",
        "blocked" => "blocked",
        "cancelled" => "cancelled",
        "stalled" => "stalled",
        "building" => "building",
        "deploying" => "deploying",
        "queued" => "queued",
        _ if crate::platform::is_terminal_deploy_status(status) => "failed",
        _ => "building",
    }
}

/// Deploy the current tip of `slug`'s hosted `main`: join the production
/// attempt driving that sha (triggering one only when Noite queued
/// none), behind the shared gates. A native-flagged row or a missing
/// client refuses — no native deploy fallback remains.
pub async fn deploy_app(p: &Platform, slug: &str) -> anyhow::Result<DeployOutcome> {
    use crate::platform::Platform as _;
    let app = apps::get_by_slug(&p.pool, slug)
        .await?
        .with_context(|| format!("no app {slug:?}"))?;
    let project = crate::platform::project_ref(&app).map_err(|err| anyhow::anyhow!("{err}"))?;
    let Some(noite) = p.noite.as_ref() else {
        anyhow::bail!(
            "deploying {slug:?} through the operator CLI needs a hosted Noite client (OUTER_NOITE_*): none is configured"
        );
    };
    let page = noite
        .history(&project, None, None, 0, 1, "cli:deploy")
        .await
        .map_err(|err| anyhow::anyhow!("{err}"))?;
    let sha = page
        .head
        .or_else(|| page.commits.first().map(|commit| commit.sha.clone()))
        .with_context(|| format!("{slug} has no commits on main"))?;
    hosted_deploy(p, noite, &app, &project, &sha, "deploy", "cli:deploy").await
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

    fn test_platform(
        pool: SqlitePool,
        store: Store,
        data_dir: std::path::PathBuf,
        noite: Option<crate::platform::NoitePlatform>,
    ) -> Platform {
        Platform {
            pool,
            store,
            domain: "outer.localhost".to_string(),
            noite,
            hosted_only: true,
            data_dir,
            jev: None,
            tool_wait: std::time::Duration::from_secs(5),
            plans_url: "http://outer.localhost/account/plans".to_string(),
        }
    }

    /// Hosted-only mode with no Noite client configured refuses the
    /// operator CLI create: there is no native fallback left, so it must
    /// refuse (naming the missing client) and leave no app row behind.
    #[tokio::test]
    async fn hosted_only_without_noite_client_refuses_cli_create() {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("outer.sqlite"))
            .await
            .unwrap();
        let p = test_platform(
            pool.clone(),
            Store::memory(),
            dir.path().to_path_buf(),
            None,
        );
        let err = create_app(
            &p,
            "ana@example.com",
            "gated-shop",
            None,
            None,
            crate::templates::Template::App,
        )
        .await
        .expect_err("hosted-only without a Noite client must refuse the CLI create");
        let message = format!("{err:#}");
        assert!(
            message.contains("hosted-only") && message.contains("no Noite client"),
            "refusal must name hosted-only mode and the missing client: {message}"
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

    /// The hosted CLI path end to end against the Noite stub: create
    /// provisions one hosted project, seeds it and joins its production
    /// deploy; a follow-up `deploy` rejoins that same attempt instead of
    /// provisioning or deploying twice.
    #[tokio::test]
    async fn hosted_create_and_deploy_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("outer.sqlite"))
            .await
            .unwrap();
        let store = Store::memory();
        crate::templates::vendor_test_templates(&store, &[("pages/index.tsx", "<h1>hi</h1>\n")])
            .await;
        let stub = crate::platform::noite_stub::spawn_sync();
        let noite =
            crate::platform::NoitePlatform::for_tests(&stub.base).with_object_endpoint(&stub.base);
        let p = test_platform(pool.clone(), store, dir.path().to_path_buf(), Some(noite));
        let (app, outcome) = create_app(
            &p,
            "ana@example.com",
            "hosted-shop",
            None,
            None,
            crate::templates::Template::App,
        )
        .await
        .expect("the hosted CLI create succeeds against the stub");
        assert_eq!(outcome.status, "success", "create deploy: {outcome:?}");
        assert_eq!(app.platform, crate::platform::PlatformKind::Noite);
        assert!(
            app.noite_project_id.is_some(),
            "the hosted row names its project"
        );
        assert_eq!(
            stub.state.projects_created(),
            1,
            "create provisions exactly one hosted project"
        );
        let redeployed = deploy_app(&p, "hosted-shop")
            .await
            .expect("the hosted CLI deploy succeeds against the stub");
        assert_eq!(redeployed.status, "success", "deploy: {redeployed:?}");
        assert_eq!(
            stub.state.projects_created(),
            1,
            "deploy joins the existing project, never a second one"
        );
        drop(p);
        pool.close().await;
    }
}
