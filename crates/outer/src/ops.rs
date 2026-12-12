//! App operations: the units the CLI runs today and the MCP tools will run
//! in M1. Each one composes the registry, the git WAL, the template and the
//! deploy pipeline.

use anyhow::Context as _;
use sqlx::SqlitePool;

use crate::apps::{self, Allocation, App};
use crate::deploy::{DeployOutcome, Deployer};
use crate::git::{manifest, GitConfig, GitSync};
use crate::platform::commit::Author;
use crate::store::Store;
use crate::templates;

/// Everything an app operation touches.
pub struct Platform {
    pub pool: SqlitePool,
    pub store: Store,
    pub git: GitConfig,
    pub sync: GitSync,
    pub deployer: Deployer,
    pub alloc: Allocation,
    /// Local state lives here (`work/`, `cache/`, `fleets/`, mirrors): the
    /// create path wipes a claimed slug's orphans before writing any.
    pub data_dir: std::path::PathBuf,
    /// Cgroup anchor when containment is active, else `None` (dev).
    pub cgroups: Option<std::path::PathBuf>,
    /// Commit identities are `<account-id>@users.noreply.<domain>`.
    pub domain: String,
    /// The installed per-app egress policy: create/delete refreshes it.
    pub egress: crate::fleet::egress::EgressFirewall,
    /// Hosted Noite client (`OUTER_NOITE_*`); `None` is native-only. The
    /// dogfood create path provisions through it (see
    /// [`crate::platform::provision_dogfood_project`]).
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

/// Create `slug` for `owner_email` from the vendored `template` starter and
/// deploy it. The template is materialized before the app row exists, so a
/// missing `outer templates sync` fails without leaving anything behind; a
/// failure after the row exists removes the row and the repo again (the slug
/// was never visible, so it stays claimable). The seed commit carries the
/// app's `brand.json`, and the app row keeps the same display name.
pub async fn create_app(
    p: &Platform,
    owner_email: &str,
    slug: &str,
    name: Option<&str>,
    description: Option<&str>,
    template: templates::Template,
) -> anyhow::Result<(App, DeployOutcome)> {
    // Hosted-only mode creates every new app on Noite, and a hosted
    // create must seed the hosted repo and join its single production
    // deploy (the MCP `create_app` path). The operator CLI has no such
    // join, so refuse it outright instead of provisioning an empty
    // hosted project or silently creating a native one.
    if p.hosted_only {
        anyhow::bail!(
            "{slug:?} cannot be created by the operator CLI while OUTER_HOSTED_ONLY is on: hosted-only mode creates every new app on Noite; use the MCP create_app tool (or the console), which seeds the hosted repo and joins its production deploy; the operator CLI cannot do that yet"
        );
    }
    let scratch = tempfile::tempdir().context("template scratch dir")?;
    let tree = scratch.path().join("tree");
    let reference = templates::materialize(&p.store, template, &tree).await?;
    // Cheap checks first (shape, reserved, brand), then the Jev name check:
    // Jev never runs for a name the wordlists already refused, and a
    // missing client on localhost dev logs a warning and passes — exactly
    // like the gate. Failures here abort before the app row exists.
    apps::validate_slug(slug)?;
    // The seed commit carries the brand: it overwrites the template's own
    // `brand.json` with the new app's values, resolved here so the row
    // below keeps the same display name.
    let display_name = crate::brand::resolve_brand(slug, name, description)
        .map(|brand| brand.name)
        .context("resolving the app brand")?;
    crate::templates::write_brand(&tree, slug, name, description)?;
    apps::check_slug_profanity(p.deployer.settings().jev.as_ref(), slug, name, description).await?;
    let owner_id = apps::ensure_account(&p.pool, owner_email).await?;
    // Hosted creation must seed the hosted repo and join its single
    // production deploy (the MCP `create_app` path). The operator CLI has
    // no such join, so refuse it instead of provisioning an empty hosted
    // project and deploying the local mirror sha.
    if crate::platform::dogfood_client(p.noite.as_ref(), &owner_id).is_some() {
        anyhow::bail!(
            "{slug:?} is a dogfood (hosted) account: create it through the MCP create_app tool, which seeds the hosted repo and joins its production deploy; the operator CLI cannot do that yet"
        );
    }
    let plan: Option<String> = sqlx::query_scalar("SELECT plan FROM user WHERE id = ?1")
        .bind(&owner_id)
        .fetch_optional(&p.pool)
        .await?;
    let mut app = apps::create(
        &p.pool,
        &owner_id,
        slug,
        Some(&display_name),
        &p.alloc,
        apps::app_limit_for_plan(&plan.clone().unwrap_or_default()),
    )
    .await?;
    // Same Pro default as the MCP path: new Pro apps keep warm. Best
    // effort: the row already exists here, so a flag write that fails must
    // not abort creation and orphan it (the app stays usable; the flag can
    // be set later). Seeding failures below still remove the row.
    if plan.as_deref() == Some("pro") {
        match apps::always_on::set_always_on(&p.pool, &app.id, true, "pro").await {
            Ok(()) => app.always_on = true,
            Err(err) => tracing::warn!(
                slug = %slug,
                error = %format!("{err:#}"),
                "pro default keep-warm flag not set; set it later"
            ),
        }
    }
    let author = noreply_author(&owner_id, owner_email, &p.domain);
    let seeded = async {
        // The seed is this app's first source write: admit before the wipe,
        // repo init and import, so a fenced app is never seeded or re-wiped.
        let admitted = p.sync.admit(&p.pool, &app.id, "create-seed").await?;
        // Claim-point wipe: a crashed delete can leave local orphans behind
        // under this now-unclaimed slug. The row insert above is the claim
        // and nothing local is written yet, so wipe before `init_repo`. A
        // wipe failure lands in the row-removing cleanup below (nobody ever
        // saw the slug). The stale in-memory manifest seq goes too, or the
        // sync could read it as already-applied.
        crate::apps::local::remove_local_state(&p.data_dir, &p.git, p.cgroups.as_deref(), slug)
            .await?;
        p.sync.forget(slug).await;
        manifest::init_repo(&p.store, &p.git, &admitted, slug).await?;
        let message = template.seed_message(&reference.sha);
        let sha = crate::git::commit::import_dir(
            &p.store, &p.git, &admitted, slug, &tree, &message, &author,
        )
        .await?;
        anyhow::Ok(sha)
    }
    .await;
    let sha = match seeded {
        Ok(sha) => sha,
        Err(err) => {
            if let Err(cleanup) = crate::apps::delete::cleanup_failed_create(
                &p.pool,
                &p.store,
                &p.git,
                &p.sync,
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
    // The uid set changed: reinstall at once (best-effort; the sweep tick
    // is the backstop).
    p.egress.refresh(&p.pool).await;
    let outcome = p
        .deployer
        .deploy(&p.pool, &p.store, &p.git, &p.sync, &app, &sha)
        .await?;
    Ok((app, outcome))
}

/// Deploy the current tip of `slug`'s `main`.
pub async fn deploy_app(p: &Platform, slug: &str) -> anyhow::Result<DeployOutcome> {
    let app = apps::get_by_slug(&p.pool, slug)
        .await?
        .with_context(|| format!("no app {slug:?}"))?;
    let bare = manifest::ensure_synced(&p.store, &p.git, &p.sync, slug).await?;
    let sha = manifest::head_of(&bare)
        .await?
        .with_context(|| format!("{slug} has no commits on main"))?;
    p.deployer
        .deploy(&p.pool, &p.store, &p.git, &p.sync, &app, &sha)
        .await
}

/// Delete `slug`: the operator CLI's path to the same core the MCP
/// `delete_app` tool runs. `confirm` is the slug itself there (the operator
/// typed the command). No fleet manager runs in this process: the serve
/// loop's sleep sweep stops the orphaned fleet once its row is gone (it
/// already does for missing rows).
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
        git: &p.git,
        sync: &p.sync,
        fleets: None,
        noite: p.noite.as_ref(),
    };
    let out = crate::apps::delete::delete_app(&deps, cfg, slug, confirm, locks)
        .await
        .map_err(|err| anyhow::anyhow!("{err:#}"))?;
    // The uid set changed: reinstall at once (best-effort; the sweep tick
    // is the backstop).
    p.egress.refresh(&p.pool).await;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deploy::DeploySettings;
    use crate::fleet::manager::FleetStorage;

    /// The operator CLI path gives a Pro owner's new app `always_on`: the
    /// plan lookup must bind the owner, or every Pro create starts cold.
    #[tokio::test]
    async fn pro_create_defaults_to_keep_warm() {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("outer.sqlite"))
            .await
            .unwrap();
        let owner = apps::ensure_account(&pool, "pro@example.com")
            .await
            .unwrap();
        sqlx::query("UPDATE user SET plan = 'pro' WHERE id = ?1")
            .bind(&owner)
            .execute(&pool)
            .await
            .unwrap();

        // A minimal deployable template: no package.json (install and build
        // skip), no D1 (migrate skips), a valid deploy root for the upload.
        let store = Store::memory();
        crate::templates::vendor_test_templates(
            &store,
            &[
                (
                    "dist/wrangler.json",
                    "{\"name\":\"t\",\"main\":\"index.js\",\"compatibility_date\":\"2026-01-01\"}",
                ),
                ("pages/index.tsx", "<h1>hi</h1>\n"),
            ],
        )
        .await;

        // A fake cello that answers the upload; no other step runs cello.
        let state = tempfile::tempdir().unwrap();
        let script = state.path().join("fake-cello");
        let tmp = script.with_extension("tmp");
        std::fs::write(
            &tmp,
            "#!/bin/sh\nprintf '{\"version\":\"fake-v1\"}\\n'\nexit 0\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::rename(&tmp, &script).unwrap();

        let data = tempfile::tempdir().unwrap();
        let settings = DeploySettings {
            data_dir: data.path().to_path_buf(),
            cello_bin: script.to_string_lossy().into_owned(),
            esbuild_bin: None,
            bun_bin: "/bin/true".to_string(),
            storage: FleetStorage {
                endpoint: "http://127.0.0.1:19000".to_string(),
                region: "us-east-1".to_string(),
                bucket: state.path().to_string_lossy().into_owned(),
                credentials: crate::store::credentials::CredentialSource::Static {
                    access_key_id: "outeraccess".to_string(),
                    secret_access_key: "outersecretoutersecretoutersecret12".to_string(),
                },
            },
            step_timeout: std::time::Duration::from_secs(120),
            cgroups: None,
            build_cpu_max: "200000 100000".to_string(),
            apps_domain: "outer.localhost".to_string(),
            domain: "outer.localhost".to_string(),
            cache_purge: None,
            jev: None,
            wake: None,
            secrets_key: crate::secrets::SecretsKey::test_key(),
            notify_platform_url: None,
        };
        let p = Platform {
            pool: pool.clone(),
            store,
            git: GitConfig::new(data.path().join("git"), None),
            sync: GitSync::default(),
            deployer: Deployer::new(settings, 1),
            alloc: Allocation {
                uid_range: (210000, 210003),
                port_range: (18000, 18003),
            },
            data_dir: data.path().to_path_buf(),
            cgroups: None,
            domain: "outer.localhost".to_string(),
            egress: crate::fleet::egress::EgressFirewall::disabled(),
            noite: None,
            hosted_only: false,
        };
        let (app, outcome) = create_app(
            &p,
            "pro@example.com",
            "warmshop",
            None,
            None,
            crate::templates::Template::App,
        )
        .await
        .unwrap();
        assert_eq!(outcome.status, "success", "error: {:?}", outcome.error);
        assert!(app.always_on, "a Pro owner's new app keeps warm");
        let flag: i64 = sqlx::query_scalar("SELECT always_on FROM app WHERE id = ?1")
            .bind(&app.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(flag, 1);
        drop(p);
        pool.close().await;
    }

    /// Hosted-only mode refuses the operator CLI create outright: the CLI
    /// cannot seed the hosted repo and join its production deploy, so it
    /// must never fall back to a native row (and leaves nothing behind).
    #[tokio::test]
    async fn hosted_only_refuses_cli_create() {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("outer.sqlite"))
            .await
            .unwrap();
        let data = tempfile::tempdir().unwrap();
        let settings = DeploySettings {
            data_dir: data.path().to_path_buf(),
            cello_bin: "/bin/true".to_string(),
            esbuild_bin: None,
            bun_bin: "/bin/true".to_string(),
            storage: FleetStorage {
                endpoint: "http://127.0.0.1:19000".to_string(),
                region: "us-east-1".to_string(),
                bucket: "outer-hosted-only-test".to_string(),
                credentials: crate::store::credentials::CredentialSource::Static {
                    access_key_id: "outeraccess".to_string(),
                    secret_access_key: "outersecretoutersecretoutersecret12".to_string(),
                },
            },
            step_timeout: std::time::Duration::from_secs(120),
            cgroups: None,
            build_cpu_max: "200000 100000".to_string(),
            apps_domain: "outer.localhost".to_string(),
            domain: "outer.localhost".to_string(),
            cache_purge: None,
            jev: None,
            wake: None,
            secrets_key: crate::secrets::SecretsKey::test_key(),
            notify_platform_url: None,
        };
        let p = Platform {
            pool: pool.clone(),
            store: Store::memory(),
            git: GitConfig::new(data.path().join("git"), None),
            sync: GitSync::default(),
            deployer: Deployer::new(settings, 1),
            alloc: Allocation {
                uid_range: (210000, 210003),
                port_range: (18000, 18003),
            },
            data_dir: data.path().to_path_buf(),
            cgroups: None,
            domain: "outer.localhost".to_string(),
            egress: crate::fleet::egress::EgressFirewall::disabled(),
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
