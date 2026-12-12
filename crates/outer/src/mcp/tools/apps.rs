//! The app tools: `create_app`, `list_apps`, `delete_app`, plus the
//! `configure_app` field handlers (visibility, keep-warm, visitor gate,
//! adults-only, rename, review) and the `open_app` views
//! (`app_summary`, the share card). Reads and the share card admit
//! collaborators; configure fields and delete stay owner-only (spec §8.2
//! table).

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{json, Value};

use super::{
    authed, check_app_quota, internal, latest_deploy, latest_preview_deploy, ok, owner_app,
    platform_err, run_deploy, Ctx, NoArgs,
};
use crate::apps::{self, App, ModerationState, Visibility};
use crate::collaborators::Role;
use crate::mcp::error::ToolError;
use crate::moderation::crawl::{self, EffectDeps};
use crate::platform::settings;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CreateAppInput {
    /// URL name: lowercase letters, digits and dashes, 1-48 chars. Brand and
    /// account-page names (paypal, apple, bank, login, …) and names flagged
    /// by the content check are refused.
    pub slug: String,
    /// Display name, 1–60 chars, no control chars (defaults to the slug
    /// title-cased: `kalkulator-pizzy` → `Kalkulator Pizzy`). Written to the
    /// repo's `brand.json` with the accent; the app row keeps the same name.
    /// Checked by the same content check as the slug.
    pub name: Option<String>,
    /// One-line pitch, 1–160 chars, no control chars (defaults to the name).
    /// Written to the repo's `brand.json`. Checked by the same content
    /// check as the slug, with the same refusal.
    pub description: Option<String>,
    /// Which starter to seed from: "app" (interactive Ilha + Void app) or
    /// "website" (Astro + Ilha-islands content site). Defaults to "app";
    /// any other value is refused. Pick "website" for landing pages,
    /// portfolios, blogs and event pages; "app" for anything with accounts,
    /// live state or dashboards.
    pub template: Option<String>,
    /// Ready features to seed in the first commit: applied onto the empty
    /// template before it, so the app is born with working pages. Unknown
    /// names are refused before anything is created.
    pub examples: Option<Vec<String>>,
    /// Wait for the first deploy (default true). False returns immediately;
    /// poll deploy_status.
    pub wait: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SetVisibilityInput {
    /// The app slug.
    pub app: String,
    /// unlisted (default, kept out of search engines) or public.
    pub visibility: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SetAlwaysOnInput {
    /// The app slug.
    pub app: String,
    /// true keeps the fleet awake (Pro only); false lets it sleep on idle.
    pub on: bool,
}
#[derive(Debug, Deserialize, JsonSchema)]
pub struct DeleteAppInput {
    /// The app slug.
    pub app: String,
    /// Type the slug again to confirm: must equal `app` exactly.
    pub confirm: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RenameAppInput {
    /// The app's current slug.
    pub app: String,
    /// The new slug: lowercase letters, digits and dashes, 1-48 chars. The
    /// old name redirects to the new one until someone claims it. Brand
    /// and account-page names and flagged names are refused like at
    /// creation.
    pub slug: String,
}

/// Seed `slug` from the vendored template and create its repo. Mirrors
/// `ops::create_app` without the deploy: the MCP layer runs deploys through
/// its own [`super::Deploys`] so tests can substitute a fake.
/// Everything `seed_app` needs beyond the shared state.
struct SeedRequest<'a> {
    owner_id: &'a str,
    owner_email: &'a str,
    slug: &'a str,
    name: Option<&'a str>,
    description: Option<&'a str>,
    template: crate::templates::Template,
    examples: &'a [crate::examples::Example],
}

async fn seed_app(
    ctx: &Ctx<'_>,
    seed: SeedRequest<'_>,
) -> Result<(App, String, Vec<String>, Vec<String>), ToolError> {
    let SeedRequest {
        owner_id,
        owner_email,
        slug,
        name,
        description,
        template,
        examples,
    } = seed;
    // so a refused name or description costs nothing.
    let display_name = crate::brand::resolve_brand(slug, name, description)
        .map(|brand| brand.name)
        .map_err(|err| ToolError::invalid_argument(err.to_string()))?;
    let scratch = tempfile::tempdir().map_err(internal)?;
    let tree = scratch.path().join("tree");
    let reference = crate::templates::materialize(&ctx.state.store, template, &tree)
        .await
        .map_err(internal)?;
    // The seed commit carries the brand: it overwrites the template's own
    // `brand.json` with the new app's values.
    crate::templates::write_brand(&tree, slug, name, description)
        .map_err(|err| ToolError::invalid_argument(err.to_string()))?;
    // Optional examples apply into the seed tree before the first commit,
    // so the app is born with working features: one commit, one deploy.
    let mut added = Vec::new();
    let mut nav = Vec::new();
    if !examples.is_empty() {
        let inputs: Vec<crate::examples::apply::ExampleInput> = examples
            .iter()
            .map(|example| example.apply_input())
            .collect();
        let requested: Vec<&str> = examples
            .iter()
            .map(|example| example.name.as_str())
            .collect();
        let seed = read_tree(&tree).map_err(internal)?;
        let applied = crate::examples::apply::plan_apply(&seed, template.id(), &inputs, &requested)
            .map_err(|refusal| ToolError::invalid_argument(refusal.to_string()))?;
        for (path, text) in &applied.writes {
            let dest = tree.join(path);
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent).map_err(internal)?;
            }
            std::fs::write(&dest, text).map_err(internal)?;
        }
        added = applied.added;
        nav = applied.nav;
    }
    let plan = super::plan_of(&ctx.state.pool, owner_id).await?;
    // Hosted accounts (`OUTER_NOITE_DOGFOOD`, `*` for every account) never
    // take a native identity: no uid, no ports, and no native git mirror or
    // fleet below. Unflagged accounts take the native path unchanged —
    // unless hosted-only mode is on, which puts every account on Noite and
    // refuses any native fallback outright.
    let hosted =
        crate::platform::hosted_client(ctx.state.noite.as_ref(), ctx.state.hosted_only, owner_id);
    if ctx.state.hosted_only && hosted.is_none() {
        return Err(ToolError::internal(format!(
            "hosted-only mode is on but no Noite client is configured: refusing to create a native app for {slug:?}"
        )));
    }
    let mut app = if hosted.is_some() {
        apps::create_hosted(
            &ctx.state.pool,
            owner_id,
            slug,
            Some(&display_name),
            super::app_limit(&plan),
        )
        .await
    } else {
        apps::create(
            &ctx.state.pool,
            owner_id,
            slug,
            Some(&display_name),
            &ctx.state.alloc,
            super::app_limit(&plan),
        )
        .await
    }
    .map_err(|err| ToolError::from_create(err, &plan, &ctx.state.plans_url()))?;
    let author = crate::ops::noreply_author(owner_id, owner_email, &ctx.state.domain);
    let seeded = async {
        let message = template.seed_message(&reference.sha);
        // A hosted create is the Noite project plus one seed commit; it
        // never admits a native git write, wipes local state, initializes a
        // mirror or imports into one, so `/srv/outer/data/git/<slug>` and
        // `fleets/<slug>` stay untouched.
        if let Some(noite) = hosted {
            // The seed is this app's first hosted write, exactly as it is the
            // first source write on the native path: take the app's migration
            // write lease before provisioning. A Purge/rename admitted first
            // holds `lifecycle_operation_id`, so this refuses before any
            // project exists (owner delete racing the create); a Purge that
            // starts later refuses its hosted effect while this lease is live
            // (see `apps::delete`). The clone lives to the end of the branch,
            // so the lease covers provisioning and the seed commit.
            let _admitted = ctx
                .state
                .sync
                .admit(&ctx.state.pool, &app.id, "create-seed")
                .await?;
            // Provision first: on failure the cleanup below removes the row
            // (and the project, once its id is known) and the slug stays
            // claimable. The project create is idempotent on the owner and
            // slug (Noite's `outer-create-{owner}-{slug}` key), so a retried
            // attempt adopts the project the first one created.
            crate::platform::provision_dogfood_project(&ctx.state.pool, noite, owner_id, &mut app)
                .await?;
            let hosted_id = app.noite_project_id.as_deref().ok_or_else(|| {
                anyhow::anyhow!("the hosted project has no id after provisioning")
            })?;
            let project = crate::platform::ProjectRef {
                app_id: app.id.clone(),
                slug: app.slug.clone(),
                noite_project_id: Some(hosted_id.to_string()),
            };
            // The project starts empty: push the seed to its `main` now,
            // before the first deploy and before the row can serve. A
            // failure lands in the seed-failure cleanup below, so no app is
            // left with an empty hosted repo (which would make the first
            // `stage` fail and the first commit a root without the
            // template). Deterministic idempotency keys make a retry replay
            // rather than duplicate the root commit.
            let hosted_sha =
                crate::platform::seed_hosted_project(noite, &project, &tree, &message).await?;
            return anyhow::Ok(Some(hosted_sha));
        }
        // The seed is this app's first source write: admit before the wipe,
        // repo init and import, so a fenced app is never seeded or re-wiped.
        let admitted = ctx
            .state
            .sync
            .admit(&ctx.state.pool, &app.id, "create-seed")
            .await?;
        // Claim-point wipe: a crashed delete can leave local orphans behind
        // under this now-unclaimed slug. The row insert above is the claim
        // and nothing local is written yet, so wipe before `init_repo`. A
        // wipe failure lands in the row-removing cleanup below (nobody ever
        // saw the slug). The stale in-memory manifest seq goes too, or
        // `ensure_synced` could read it as already-applied.
        crate::apps::local::remove_local_state(
            &ctx.state.delete_cfg.data_dir,
            &ctx.state.git,
            ctx.state.delete_cfg.cgroups.as_deref(),
            slug,
        )
        .await?;
        ctx.state.sync.forget(slug).await;
        crate::git::manifest::init_repo(&ctx.state.store, &ctx.state.git, &admitted, slug).await?;
        crate::git::commit::import_dir(
            &ctx.state.store,
            &ctx.state.git,
            &admitted,
            slug,
            &tree,
            &message,
            &author,
        )
        .await?;
        anyhow::Ok(None)
    }
    .await;
    let hosted_sha = match seeded {
        Ok(hosted_sha) => hosted_sha,
        Err(err) => {
            if let Err(cleanup) = crate::apps::delete::cleanup_failed_create(
                &ctx.state.pool,
                &ctx.state.store,
                &ctx.state.git,
                &ctx.state.sync,
                &ctx.state.delete_cfg.data_dir,
                ctx.state.noite.as_ref(),
                &app,
            )
            .await
            {
                return Err(internal(err.context(format!(
                    "seeding {slug} from the template; create cleanup refused: {cleanup:#}"
                ))));
            }
            return Err(internal(
                err.context(format!("seeding {slug} from the template")),
            ));
        }
    };
    // A hosted app's identity is the Noite seed commit, never the local
    // mirror: the deploy join and the returned sha must name an object the
    // hosted repo actually has.
    let sha = match hosted_sha {
        Some(sha) => sha,
        None => {
            let bare = crate::git::manifest::ensure_synced(
                &ctx.state.store,
                &ctx.state.git,
                &ctx.state.sync,
                slug,
            )
            .await
            .map_err(internal)?;
            crate::git::manifest::head_of(&bare)
                .await
                .map_err(internal)?
                .ok_or_else(|| ToolError::internal(format!("seeded {slug} has no commits")))?
        }
    };
    Ok((app, sha, added, nav))
}

/// The deploy behind `create_app`: hosted apps use Noite's production
/// attempt only (the seed push already queued it), native apps keep the
/// existing pipeline. The hosted branch joins the attempt driving the seed
/// sha instead of triggering independently, so creation never deploys twice
/// and never touches the local process/Cloudflare/store deploy path.
async fn seed_deploy(ctx: &Ctx<'_>, app: &App, sha: &str, wait: bool) -> Result<Value, ToolError> {
    use crate::platform::Backend;
    let backend = super::backend_for(ctx, app)?;
    if let Backend::Noite(noite, project) = &backend {
        super::check_build_quota(&ctx.state.pool, &ctx.state.plans_url(), &app.owner_id).await?;
        super::check_no_drain(ctx.state)?;
        super::check_storage_writable(&ctx.state.pool, &ctx.state.plans_url(), app).await?;
        let started = std::time::Instant::now();
        let key = super::write_key_for("seed-deploy", &[&app.id, sha]);
        let info = noite
            .ensure_production_deploy(project, sha, &key, "mcp:create")
            .await
            .map_err(super::platform_err)?;
        return super::await_noite_deploy(
            ctx.state,
            &backend,
            noite,
            project,
            Some(ctx.state.app_url(&app.slug)),
            sha,
            &info.deploy_id,
            wait,
            "mcp:create",
            started,
        )
        .await;
    }
    run_deploy(ctx.state, app, sha, wait).await
}

pub async fn create_app(input: CreateAppInput, ctx: &Ctx<'_>) -> Result<Value, ToolError> {
    let caller = authed(ctx)?;
    apps::validate_slug(&input.slug).map_err(|e| ToolError::invalid_argument(e.to_string()))?;
    let template = match input.template.as_deref() {
        None => crate::templates::Template::App,
        Some(id) => crate::templates::Template::from_id(id).ok_or_else(|| {
            ToolError::invalid_argument(format!(
                "unknown template {id:?}: want \"app\" or \"website\""
            ))
        })?,
    };
    // Requested examples load before anything is created: an unknown name
    // refuses before any row exists.
    let wanted: Vec<String> = input.examples.clone().unwrap_or_default();
    let examples = if wanted.is_empty() {
        Vec::new()
    } else {
        super::examples::load_closure(&ctx.state.store, &ctx.state.delete_cfg.data_dir, &wanted)
            .await?
    };
    check_app_quota(&ctx.state.pool, &ctx.state.plans_url(), &caller.account_id).await?;
    // The name and description checks run before any row exists and before
    // the quota claim, so refused text costs nothing and Jev never sees a
    // name the cheap checks already refused.
    apps::check_slug_profanity(
        ctx.state.jev.as_ref(),
        &input.slug,
        input.name.as_deref(),
        input.description.as_deref(),
    )
    .await
    .map_err(ToolError::from_profanity)?;
    let (app, sha, added, nav) = seed_app(
        ctx,
        SeedRequest {
            owner_id: &caller.account_id,
            owner_email: &caller.email,
            slug: &input.slug,
            name: input.name.as_deref(),
            description: input.description.as_deref(),
            template,
            examples: &examples,
        },
    )
    .await?;
    // A native uid set changed: reinstall so the new uid's per-uid rules
    // exist at once (best-effort; the sweep tick is the backstop). Hosted
    // rows take no uid, so there is nothing to cover and nothing to read.
    if app.platform == crate::platform::PlatformKind::Native {
        ctx.state.egress.refresh(&ctx.state.pool).await;
    }
    // The seed deploy carries the shared admission gate: a capped or frozen
    // app refuses here with the quota shape, and the `?` leaves the seeded
    // app row in place — the agent retries the deploy after the reset.
    // Hosted apps deploy on Noite only: the seed push already moved `main`
    // and Noite queued the production attempt, so this joins that attempt
    // (never triggering a second one) and never runs the native
    // process/Cloudflare/store pipeline.
    let deploy = seed_deploy(ctx, &app, &sha, input.wait.unwrap_or(true)).await?;
    // New Pro apps default to keep-warm (feature #6) only once the seed is
    // in place and its deploy has been admitted; a failed seed removes the
    // row, so there is nothing to flag early. Free apps start cold.
    let plan = super::plan_of(&ctx.state.pool, &caller.account_id).await?;
    if plan == "pro" {
        if let Err(err) =
            apps::always_on::set_always_on(&ctx.state.pool, &app.id, true, &plan).await
        {
            tracing::warn!(
                slug = %app.slug,
                error = %format!("{err:#}"),
                "pro default keep-warm flag not set; set it later"
            );
        }
    }
    // Name this template's ready features from the live examples list; a
    // missing or empty list falls back to a plain pointer. Never fails the
    // creation: examples are a hint, not the app.
    let hint = match crate::examples::list(
        &ctx.state.store,
        &ctx.state.delete_cfg.data_dir,
        Some(template),
    )
    .await
    {
        Ok(examples) if !examples.is_empty() => {
            let names = examples
                .iter()
                .map(|example| example.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            format!("For ready features ({names}) call add_example {{app, name}}.")
        }
        _ => "For ready features call add_example {app, name}.".to_string(),
    };
    let url = ctx.state.app_url(&app.slug);
    let lead = seed_deploy_lead(&app.slug, &url, &deploy);
    let summary = if added.is_empty() {
        let shell = match template {
            crate::templates::Template::App => format!(
                "{lead} It's an empty app shell: build what your user asked for. Pages go in pages/ (list them in pages/_nav.ts). {hint}",
            ),
            crate::templates::Template::Website => format!(
                "{lead} It's an empty website shell: build what your user asked for. Content lives in Astro pages (islands for interactive parts). {hint}",
            ),
        };
        format!(
            "{shell} Nothing the user asked for exists yet: add_example or commit before telling them it's built."
        )
    } else {
        let live = if nav.is_empty() {
            "working files".to_string()
        } else {
            nav.join(", ")
        };
        match deploy["status"].as_str().unwrap_or("unknown") {
            "success" => format!(
                "{} is live at {} with {}: {} are live. Customise the copy with commit; check with look_at_app. {}",
                app.slug,
                url,
                added.join(", "),
                live,
                hint,
            ),
            _ => format!("{lead} with {}. {hint}", added.join(", ")),
        }
    };
    let structured = json!({
        "app": {"slug": app.slug, "url": ctx.state.app_url(&app.slug), "visibility": app.visibility.as_str()},
        "deploy": deploy,
        "added": added,
        "next": "open_app {app} to orient, then read_files (batched ranges), search_code, add_example for ready features, commit edits",
    });
    Ok(super::ok_deploy(
        summary,
        &structured["deploy"].clone(),
        structured,
    ))
}

/// The seed tree as path → full text, app-relative with `/` separators.
fn read_tree(dir: &std::path::Path) -> anyhow::Result<std::collections::BTreeMap<String, String>> {
    fn visit(
        dir: &std::path::Path,
        base: &std::path::Path,
        out: &mut std::collections::BTreeMap<String, String>,
    ) -> anyhow::Result<()> {
        let mut entries: Vec<_> = std::fs::read_dir(dir)?.collect::<Result<_, _>>()?;
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            if path.is_dir() {
                visit(&path, base, out)?;
            } else if path.is_file() {
                let rel = path
                    .strip_prefix(base)
                    .map_err(|err| anyhow::anyhow!("{err:#}"))?
                    .to_string_lossy()
                    .replace('\\', "/");
                out.insert(rel, std::fs::read_to_string(&path)?);
            }
        }
        Ok(())
    }
    let mut out = std::collections::BTreeMap::new();
    visit(dir, dir, &mut out)?;
    Ok(out)
}

/// The first sentence of `create_app`'s result, true to the seed deploy:
/// only a `success` says "live". A failed or blocked first deploy names the
/// step and error so the agent fixes it instead of reporting a dead link;
/// one still running (`wait: false` or the wait cap) says how to follow it.
fn seed_deploy_lead(slug: &str, url: &str, deploy: &Value) -> String {
    let status = deploy["status"].as_str().unwrap_or("unknown");
    match status {
        "success" => format!("{slug} is live at {url}."),
        "failed" | "blocked" => {
            let step = deploy["failed_step"]
                .as_str()
                .map(|step| format!(" at {step}"))
                .unwrap_or_default();
            let error = deploy["error"]
                .as_str()
                .map(|error| format!(": {error}"))
                .unwrap_or_default();
            format!(
                "{slug} was created, but its first deploy {status}{step}{error}. It is not live yet: fix it and commit (deploy_log {{app}} has the full log)."
            )
        }
        _ => format!(
            "{slug} was created; its first deploy is {status}. Call deploy_status {{app, wait: true}} until it reports success at {url}."
        ),
    }
}

pub(crate) fn app_status(app: &App, last_status: Option<&str>) -> &'static str {
    if app.expired_at.is_some() {
        return "expired";
    }
    if app.desired_state == crate::apps::serving::DesiredState::Stopped {
        return "stopped";
    }
    if app.asleep_since.is_some() {
        return "sleeping";
    }
    match last_status {
        Some("queued") | Some("building") | Some("reviewing") | Some("deploying") => "building",
        Some("failed") => "failed",
        _ => "running",
    }
}

pub async fn app_summary(ctx: &Ctx<'_>, app: &App, role: Role) -> Result<Value, ToolError> {
    let last = latest_deploy(&ctx.state.pool, &app.id).await?;
    let status = app_status(app, last.as_ref().map(|r| r.status.as_str()));
    let mut v = json!({
        "slug": app.slug,
        "url": ctx.state.app_url(&app.slug),
        "role": match role {
            Role::Owner => "owner",
            Role::Collaborator => "collaborator",
        },
        "visibility": app.visibility.as_str(),
        // The visitor gate: open, pin or password. Never the hash.
        "access": app.access_mode.as_str(),
        // Pro keep-warm flag (feature #6); Free owners see it stored but
        // ignored until they upgrade.
        "always_on": app.always_on,
        // Adults-only flag (18+): confirmed visitors only.
        "adults_only": app.adults_only,
        "status": status,
    });
    // Inactivity deadline (spec §7.8) when it applies: Free owners see when
    // the app goes away without activity; Pro owners are exempt (no key).
    let (owner_plan, owner_last) =
        crate::inactivity::owner_clock(&ctx.state.pool, &app.owner_id).await;
    if let Some(deletes_at) = crate::inactivity::deletes_at_ms(
        app.last_activity_at,
        owner_last,
        &owner_plan,
        app.expired_at,
        app.downgraded_stopped_at,
        ctx.state.inactivity,
    ) {
        v["deletes_at"] = json!(deletes_at);
    }
    if let Some(last) = last {
        v["last_deploy"] = json!({"sha": last.sha, "status": last.status});
    }
    if let Some(preview) = crate::preview::preview_of(app) {
        let preview_status = latest_preview_deploy(&ctx.state.pool, &app.id)
            .await?
            .map(|row| row.status)
            .unwrap_or_else(|| "building".to_string());
        v["preview"] = json!({
            "url": crate::preview::preview_url(
                &ctx.state.app_scheme,
                &app.slug,
                &ctx.state.apps_domain,
                &ctx.state.app_port_suffix,
            ),
            "sha": preview.sha,
            "status": preview_status,
            "updated_at": preview.updated_at_ms,
        });
    }
    Ok(v)
}

pub async fn list_apps(_input: NoArgs, ctx: &Ctx<'_>) -> Result<Value, ToolError> {
    let caller = authed(ctx)?;
    let all = apps::list(&ctx.state.pool).await.map_err(internal)?;
    let mut out = Vec::new();
    for app in &all {
        // One role lookup per app: owners match inline, collaborators read
        // their row (Pro-gated, so a downgrade hides the app again).
        let role = crate::collaborators::role(
            &ctx.state.pool,
            &app.id,
            &app.owner_id,
            &caller.account_id,
            &caller.email,
        )
        .await
        .map_err(internal)?;
        if let Some(role) = role {
            out.push(app_summary(ctx, app, role).await?);
        }
    }
    Ok(ok(format!("{} app(s).", out.len()), json!({"apps": out})))
}

/// Validate a review request without side effects: a held app inside its
/// re-crawl cooldown, or an app with nothing held, suspended or blocked,
/// refuses here — before `configure_app` applies any other field.
pub(crate) async fn check_reviewable(ctx: &Ctx<'_>, app: &App) -> Result<(), ToolError> {
    match app.moderation_state {
        ModerationState::Held => {
            let last_crawl_at: Option<i64> =
                sqlx::query_scalar("SELECT last_crawl_at FROM app WHERE id = ?1")
                    .bind(&app.id)
                    .fetch_optional(&ctx.state.pool)
                    .await
                    .map_err(internal)?;
            let now = crate::apps::now_ms();
            if let Some(last) = last_crawl_at {
                let elapsed = now.saturating_sub(last);
                if elapsed < crawl::REVIEW_COOLDOWN_MS {
                    let retry_after_s =
                        ((crawl::REVIEW_COOLDOWN_MS - elapsed) as u64).div_ceil(1000);
                    return Err(ToolError::rate_limited(
                        format!(
                            "{} was crawled {} s ago; try again in {} s",
                            app.slug,
                            elapsed / 1000,
                            retry_after_s
                        ),
                        retry_after_s,
                    ));
                }
            }
            Ok(())
        }
        ModerationState::Suspended => Ok(()),
        ModerationState::Ok => {
            let queue = crate::moderation::admin::queue(&ctx.state.pool)
                .await
                .map_err(internal)?;
            let blocked = queue
                .into_iter()
                .any(|item| item.kind == "blocked_deploy" && item.app_id == app.id);
            if !blocked {
                return Err(ToolError::invalid_argument(format!(
                    "nothing to review on {:?}",
                    app.slug
                )));
            }
            Ok(())
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RequestReviewInput {
    /// The app slug.
    pub app: String,
}

/// `request_review` (spec §15.2–15.3): the owner's appeal. A held app is
/// re-crawled now (woken first), a suspended app or a blocked deploy goes to
/// the admin queue that already lists it. Owner only: a collaborator's call
/// answers `forbidden` like every other owner-only tool.
pub(crate) async fn request_review_inner(
    input: RequestReviewInput,
    ctx: &Ctx<'_>,
) -> Result<Value, ToolError> {
    let app = owner_app(ctx, &input.app).await?;
    match app.moderation_state {
        ModerationState::Held => review_held(ctx, app).await,
        ModerationState::Suspended => Ok(ok(
            format!(
                "Outer restores a suspended app only after an admin reviews it. {} is in the admin review queue, which is worked daily.",
                app.slug
            ),
            json!({"state": "suspended", "queued": true}),
        )),
        ModerationState::Ok => {
            let queue = crate::moderation::admin::queue(&ctx.state.pool)
                .await
                .map_err(internal)?;
            let blocked = queue
                .into_iter()
                .find(|item| item.kind == "blocked_deploy" && item.app_id == app.id);
            let Some(item) = blocked else {
                return Err(ToolError::invalid_argument(format!(
                    "nothing to review on {:?}",
                    app.slug
                )));
            };
            let sha = item.sha.clone().unwrap_or_default();
            Ok(ok(
                format!(
                    "The blocked deploy {id} ({sha}) is in the admin review queue. Committing a fix and deploying again is faster: the new commit supersedes it.",
                    id = item.id,
                ),
                json!({
                    "state": "ok",
                    "blocked_deploy": format!("{}/{}", item.id, sha),
                    "queued": true,
                }),
            ))
        }
    }
}

/// The held branch: rate limit, wake (native only), crawl now, apply. The
/// crawl is bounded by `(1 + max_pages) × page_timeout` plus one Jev call, so
/// running it inline is cheaper than a poll loop. A clean result lifts a
/// native hold (the crawl's own `held → ok` edge) and the answer says the app
/// serves again. A hosted hold never lifts here: until Noite exposes a
/// look-token/internal content read, only an admin action can lift it, so the
/// answer says the app stays queued; anything else leaves it held with the
/// finding that keeps it queued.
async fn review_held(ctx: &Ctx<'_>, app: App) -> Result<Value, ToolError> {
    let last_crawl_at: Option<i64> =
        sqlx::query_scalar("SELECT last_crawl_at FROM app WHERE id = ?1")
            .bind(&app.id)
            .fetch_optional(&ctx.state.pool)
            .await
            .map_err(internal)?;
    let now = crate::apps::now_ms();
    if let Some(last) = last_crawl_at {
        let elapsed = now.saturating_sub(last);
        if elapsed < crawl::REVIEW_COOLDOWN_MS {
            let retry_after_s = ((crawl::REVIEW_COOLDOWN_MS - elapsed) as u64).div_ceil(1000);
            return Err(ToolError::rate_limited(
                format!(
                    "{} was crawled {} s ago; try again in {} s",
                    app.slug,
                    elapsed / 1000,
                    retry_after_s
                ),
                retry_after_s,
            ));
        }
    }
    if app.platform == crate::platform::PlatformKind::Native {
        ctx.state
            .fleets
            .ensure_awake(&ctx.state.pool, &app)
            .await
            .map_err(internal)?;
    }
    // The crawl's clock starts after the wake, so its watermark reflects
    // when the pages were actually read.
    let now = crate::apps::now_ms();
    let app = crate::apps::get_by_id(&ctx.state.pool, &app.id)
        .await
        .map_err(internal)?
        .ok_or_else(|| ToolError::not_found(format!("no app {:?}", app.slug)))?;
    // The same per-platform selection the sweep and report paths use: a
    // hosted app goes through the proven Noite edge, never an app port.
    let Some((fetch, page_root)) = crawl::fetch_for(
        &app,
        ctx.state.hosted_crawl.as_ref(),
        ctx.state.crawl.page_timeout,
    ) else {
        return Err(if app.platform == crate::platform::PlatformKind::Noite {
            ToolError::rate_limited(
                format!(
                    "{} was not re-crawled: its hosted edge has no fresh ingress proof (or OUTER_CRAWL_HOSTED is off). Retry once the edge is attested; a hosted hold still lifts only by admin review.",
                    app.slug
                ),
                30,
            )
        } else {
            ToolError::internal(format!("{} has no crawlable loopback port", app.slug))
        });
    };
    let (result, effects) = crawl::crawl_app_at(
        &ctx.state.pool,
        &app,
        &fetch,
        ctx.state.jev.as_ref(),
        &ctx.state.crawl,
        now,
        &page_root,
    )
    .await
    .map_err(internal)?;
    let deps = EffectDeps {
        sender: ctx.state.auth.config.email.clone(),
        apps_domain: ctx.state.apps_domain.clone(),
        fleets: ctx.state.fleets.clone(),
        purge: ctx.state.delete_cfg.cache_purge.clone(),
    };
    crawl::apply_effects(&deps, &app, &effects).await;
    let current = crate::apps::get_by_id(&ctx.state.pool, &app.id)
        .await
        .map_err(internal)?
        .unwrap_or(app);
    if current.moderation_state == ModerationState::Ok {
        return Ok(ok(
            format!(
                "The hold is lifted; {} serves again.",
                ctx.state.app_url(&current.slug)
            ),
            json!({"state": "ok", "lifted": true}),
        ));
    }
    let text = match result.findings.first() {
        Some(finding) => format!(
            "The hold stays: {} was flagged ({:?}). The app is in the admin review queue, which is worked daily.",
            finding.page, finding.excerpt
        ),
        None if current.platform == crate::platform::PlatformKind::Noite => format!(
            "The hold stays: {} is a hosted app, and hosted holds lift only by admin review; its re-crawl is not a lift signal. The app is in the admin review queue, which is worked daily.",
            current.slug
        ),
        None => format!(
            "The hold stays: the re-crawl of {} did not come back clean. The app is in the admin review queue, which is worked daily.",
            current.slug
        ),
    };
    Ok(ok(
        text,
        json!({"state": "held", "findings": result.findings}),
    ))
}

pub(crate) async fn apply_visibility(
    input: SetVisibilityInput,
    ctx: &Ctx<'_>,
) -> Result<Value, ToolError> {
    let app = owner_app(ctx, &input.app).await?;
    let visibility = match input.visibility.as_str() {
        "unlisted" => Visibility::Unlisted,
        "public" => Visibility::Public,
        other => {
            return Err(ToolError::invalid_argument(format!(
                "visibility must be unlisted or public, got {other:?}"
            )));
        }
    };
    // The Pro gate lives in the shared domain function, so the console
    // endpoint gating on the same function refuses identically.
    let plan = super::plan_of(&ctx.state.pool, &app.owner_id).await?;
    let hosted = settings::for_app(ctx.state, &app).map_err(platform_err)?;
    // Noite first: a refusal leaves the Outer row alone, so the reported
    // outcome is true (finding 3).
    settings::apply_visibility(
        &ctx.state.pool,
        hosted.as_ref(),
        &app,
        visibility,
        &plan,
        "mcp:configure_app",
    )
    .await
    .map_err(|err| match err {
        settings::ApplyError::Refused(err) => {
            visibility_tool_error(&app.slug, err, &ctx.state.plans_url())
        }
        settings::ApplyError::Platform(err) => platform_err(err),
    })?;
    // Visibility changes `X-Robots-Tag` and `/robots.txt`, which the edge
    // caches (robots.txt for hours): purge the host so the new answer is
    // what crawlers see. Outer's proxy still fronts hosted app hosts until
    // the ingress slice moves, so this stays for both backends.
    let host = format!("{}.{}", app.slug, ctx.state.delete_cfg.apps_domain);
    crate::cloudflare::purge_host_cache(ctx.state.delete_cfg.cache_purge.as_ref(), &host).await;
    Ok(ok(
        format!("{} is now {}.", app.slug, visibility.as_str()),
        json!({"visibility": visibility.as_str()}),
    ))
}

/// Map the shared visibility refusal to the error both surfaces return: the
/// MCP `isError` and the console HTTP body carry the same code and user
/// message. Free owners get `payment_required` with a user message pointing
/// to Pro; switching back to `unlisted` never reaches this gate.
/// `plans_url` is the informational plans page the refusal links to.
pub fn visibility_tool_error(
    slug: &str,
    err: crate::apps::VisibilityError,
    plans_url: &str,
) -> ToolError {
    match err {
        crate::apps::VisibilityError::ProOnly => super::with_plans(
            ToolError::new(
                "payment_required",
                format!("{slug} is on a Free account; public apps are a Pro feature"),
            )
            .with_user(format!(
                "Public apps are a Pro feature, not included on the Free plan — plans: {plans_url}. Switching back to unlisted is always free.",
            )),
            plans_url,
        ),
        crate::apps::VisibilityError::Internal(err) => internal(err),
    }
}

/// Set the keep-warm flag (feature #6, owner only): `on` keeps the fleet
/// awake on Pro (up to the host cap); a Free owner is refused with
/// `payment_required`, and `off` is always allowed.
pub(crate) async fn apply_always_on(
    input: SetAlwaysOnInput,
    ctx: &Ctx<'_>,
) -> Result<Value, ToolError> {
    let app = owner_app(ctx, &input.app).await?;
    // The Pro gate lives in the shared domain function, so the console
    // endpoint gating on the same function refuses identically.
    let plan = super::plan_of(&ctx.state.pool, &app.owner_id).await?;
    let hosted = settings::for_app(ctx.state, &app).map_err(platform_err)?;
    settings::apply_always_on(
        &ctx.state.pool,
        hosted.as_ref(),
        &app,
        input.on,
        &plan,
        "mcp:configure_app",
    )
    .await
    .map_err(|err| match err {
        settings::ApplyError::Refused(err) => {
            always_on_tool_error(&app.slug, err, &ctx.state.plans_url())
        }
        settings::ApplyError::Platform(err) => platform_err(err),
    })?;
    Ok(ok(
        if input.on {
            format!("{} stays awake from now on.", app.slug)
        } else {
            format!("{} sleeps on idle again.", app.slug)
        },
        json!({"always_on": input.on}),
    ))
}

/// Map the shared keep-warm refusal to the error both surfaces return:
/// Free owners get `payment_required`; turning the flag off never fails.
/// `plans_url` is the informational plans page the refusal links to.
pub fn always_on_tool_error(
    slug: &str,
    err: crate::apps::always_on::AlwaysOnError,
    plans_url: &str,
) -> ToolError {
    match err {
        crate::apps::always_on::AlwaysOnError::ProOnly { .. } => super::with_plans(
            ToolError::new(
                "payment_required",
                format!("{slug} is on a Free account; keeping apps warm is a Pro feature"),
            )
            .with_user(format!(
                "Keeping {slug} warm is a Pro feature, not included on the Free plan — plans: {plans_url}. Turning the flag off is always free.",
            )),
            plans_url,
        ),
        crate::apps::always_on::AlwaysOnError::Internal(err) => internal(err),
    }
}

/// The share card, shared by `open_app {share: true}`: the app's url, a
/// one-line share text and a QR code. Collaborators may share: it formats
/// a URL, and the annotation stays read-only.
pub(crate) async fn share_data(ctx: &Ctx<'_>, app: &App) -> Result<Value, ToolError> {
    let url = ctx.state.app_url(&app.slug);
    let name = app.name.as_deref().unwrap_or(&app.slug);
    let text = format!("{name} is live at {url}");
    let qr = qrcode::QrCode::new(&url)
        .map(|code| {
            code.render::<qrcode::render::unicode::Dense1x2>()
                .dark_color(qrcode::render::unicode::Dense1x2::Dark)
                .light_color(qrcode::render::unicode::Dense1x2::Light)
                .build()
        })
        .map_err(|e| ToolError::internal(format!("qr render failed: {e}")))?;
    Ok(ok(
        text.clone(),
        json!({"url": url, "text": text, "qr": qr}),
    ))
}

/// Delete an app forever (spec §7.6, owner only): stops the fleet, wipes
/// its bucket prefixes and local state, drops its rows (the slug is
/// claimable again immediately), and purges its edge cache. `confirm`
/// must equal the slug exactly; anything else is refused with what to
/// confirm. A slug the caller has no role on answers `not_found`, exactly
/// like a missing one.
pub async fn delete_app(input: DeleteAppInput, ctx: &Ctx<'_>) -> Result<Value, ToolError> {
    // `not_found` first: a foreign slug never reaches the confirm check.
    let app = owner_app(ctx, &input.app).await?;
    // Serialize against a racing rollback, deploy and wake: rollback waits
    // on its guard instead of failing, while a deploy or wake holds its own
    // lock and runs to a state the idempotent steps tolerate.
    let rollback = ctx.state.rollback_locks.lock(&app.id).await;
    let deploy = ctx.state.deploys.app_lock(&app.id).lock_owned().await;
    let wake_key = ctx.state.fleets.wake_lock(&app.slug).await;
    let wake = wake_key.lock_owned().await;
    let locks = crate::apps::delete::DeleteLocks {
        deploy: &deploy,
        rollback: Some(&rollback),
        wake: Some(&wake),
    };
    let deps = crate::apps::delete::DeleteDeps {
        pool: &ctx.state.pool,
        store: &ctx.state.store,
        git: &ctx.state.git,
        sync: &ctx.state.sync,
        fleets: Some(&ctx.state.fleets),
        noite: ctx.state.noite.as_ref(),
    };
    let out = crate::apps::delete::delete_app(
        &deps,
        &ctx.state.delete_cfg,
        &app.slug,
        &input.confirm,
        locks,
    )
    .await
    .map_err(|err| match err {
        crate::apps::delete::DeleteError::ConfirmMismatch(slug, _) => {
            ToolError::invalid_argument(format!(
                "confirm {input:?} does not match the slug {slug:?}",
                input = input.confirm,
            ))
            .with_user(format!(
                "To delete {slug}, call delete_app with confirm {slug:?} (the slug, exactly)."
            ))
        }
        crate::apps::delete::DeleteError::NotFound(slug) => {
            ToolError::not_found(format!("no app named {slug:?}"))
        }
        crate::apps::delete::DeleteError::Refused(err) => {
            ToolError::new("conflict", format!("{err}"))
        }
        crate::apps::delete::DeleteError::Internal(err) => internal(err),
    })?;
    let host = format!("{}.{}", out.slug, ctx.state.delete_cfg.apps_domain);
    // The uid set changed: reinstall so the deleted uid's per-uid rules go
    // away at once (best-effort; the sweep tick is the backstop).
    ctx.state.egress.refresh(&ctx.state.pool).await;
    let user_message = format!("{host} is deleted. The name is free to claim again.");
    Ok(ok(
        user_message.clone(),
        json!({
            "deleted": true,
            "slug": out.slug,
            "user_message": user_message,
        }),
    ))
}

/// Rename an app (owner only): move its slug, hostname, code, data and
/// files to `slug`; the old name redirects to the new hostname until
/// someone claims it. D1 and Durable Object data survive: the fleet's
/// bucket prefix moves with the app. Counts one code change; a running app
/// redeploys under the new name. A slug the caller has no role on answers
/// `not_found`, exactly like a missing one.
pub(crate) async fn rename_inner(input: RenameAppInput, ctx: &Ctx<'_>) -> Result<Value, ToolError> {
    // `not_found` first: a foreign slug never reaches validation or quota.
    let app = owner_app(ctx, &input.app).await?;
    let caller = authed(ctx)?;
    if input.app == input.slug {
        return Err(ToolError::invalid_argument(format!(
            "the app is already named {:?}; nothing to rename",
            input.app
        )));
    }
    apps::validate_slug(&input.slug).map_err(|e| ToolError::invalid_argument(e.to_string()))?;
    // After the cheap checks, before the quota claim: a refused name costs
    // nothing and Jev never runs for a malformed, reserved or brand slug.
    apps::check_slug_profanity(ctx.state.jev.as_ref(), &input.slug, None, None)
        .await
        .map_err(ToolError::from_profanity)?;
    // Claimed before the move; refunded on any error. The domain rename
    // never fails post-commit (post-commit steps are warn-and-continue, and
    // the maintenance drain finishes them), so an error always means the
    // rename never happened — while a committed rename counts even when
    // its redeploy fails or is blocked.
    // A handoff refuses before the claim, so a retry costs no quota.
    super::check_no_drain(ctx.state)?;
    let claim =
        super::claim_change(&ctx.state.pool, &ctx.state.plans_url(), &caller.account_id).await?;
    // The rename redeploys a running app, so the redeploy's plan admission
    // runs here too, before the move: a capped or frozen app refuses with
    // the quota shape and the rename never happens (the claimed change is
    // refunded). The inner `run_deploy` gate backstops the quota spent after
    // this check.
    if let Err(err) =
        super::check_build_quota(&ctx.state.pool, &ctx.state.plans_url(), &caller.account_id).await
    {
        let _ = super::refund_change(&ctx.state.pool, &caller.account_id).await;
        return Err(err);
    }
    if let Err(err) =
        super::check_storage_writable(&ctx.state.pool, &ctx.state.plans_url(), &app).await
    {
        let _ = super::refund_change(&ctx.state.pool, &caller.account_id).await;
        return Err(err);
    }
    // Serialize against a racing rollback, deploy and wake, on both slugs:
    // the wake pair sorts by slug so two renames can never ABBA.
    let rollback = ctx.state.rollback_locks.lock(&app.id).await;
    let deploy = ctx.state.deploys.app_lock(&app.id).lock_owned().await;
    let (first, second) = if input.app.as_str() <= input.slug.as_str() {
        (&input.app, &input.slug)
    } else {
        (&input.slug, &input.app)
    };
    let wake_first_key = ctx.state.fleets.wake_lock(first).await;
    let wake_first = wake_first_key.lock_owned().await;
    let wake_second_key = ctx.state.fleets.wake_lock(second).await;
    let wake_second = wake_second_key.lock_owned().await;
    let (wake_old, wake_new) = if first == &input.app {
        (&wake_first, &wake_second)
    } else {
        (&wake_second, &wake_first)
    };
    let locks = crate::apps::rename::RenameLocks {
        deploy: &deploy,
        rollback: &rollback,
        wake_old,
        wake_new,
    };
    let deps = crate::apps::rename::RenameDeps {
        pool: &ctx.state.pool,
        store: &ctx.state.store,
        git: &ctx.state.git,
        sync: &ctx.state.sync,
        fleets: Some(&ctx.state.fleets),
        data_dir: &ctx.state.delete_cfg.data_dir,
        cgroups: ctx.state.delete_cfg.cgroups.as_deref(),
        apps_domain: &ctx.state.delete_cfg.apps_domain,
        cache_purge: ctx.state.delete_cfg.cache_purge.as_ref(),
    };
    let out = match crate::apps::rename::rename_app(&deps, &input.app, &input.slug, locks).await {
        Ok(out) => out,
        Err(err) => {
            if let Err(refund) = super::refund_change(&ctx.state.pool, &caller.account_id).await {
                tracing::warn!("rename refund failed: {refund:#}");
            }
            return Err(ToolError::from_rename(err));
        }
    };
    let url = ctx.state.app_url(&out.app.slug);
    let quota =
        json!({"limit": claim.limit, "used": claim.used, "resets_at": super::resets_at_utc()});
    let summary = format!(
        "{} is now {} at {}. The old name redirects here until claimed.",
        out.old_slug, out.app.slug, url
    );
    let structured = json!({
        "slug": out.app.slug,
        "url": url,
        "old_slug": out.old_slug,
        "quota": quota,
    });
    match out.redeploy_sha {
        Some(sha) => {
            // The rename already committed (the quota counts): a redeploy
            // failure — infrastructure or a plan refusal from the shared
            // admission gate — still answers rename success, like the
            // console path, with the failure embedded in the deploy object.
            let deploy = match run_deploy(ctx.state, &out.app, &sha, true).await {
                Ok(deploy) => deploy,
                Err(err) => json!({"status": "failed", "sha": sha, "error": err.message}),
            };
            let mut structured = structured;
            structured["deploy"] = deploy;
            Ok(super::ok_deploy(
                summary,
                &structured["deploy"].clone(),
                structured,
            ))
        }
        None => Ok(ok(summary, structured)),
    }
}

#[cfg(test)]
mod tests {
    use super::{app_status, seed_deploy_lead};
    use serde_json::json;

    const URL: &str = "https://shop.outer.test";

    fn app() -> crate::apps::App {
        crate::apps::App {
            id: "app1".to_string(),
            slug: "shop".to_string(),
            owner_id: "a1".to_string(),
            name: None,
            uid: Some(10001),
            port: Some(18001),
            internal_port: Some(18002),
            visibility: crate::apps::Visibility::Unlisted,
            moderation_state: crate::apps::ModerationState::Ok,
            desired_state: crate::apps::serving::DesiredState::Running,
            paused_reason: None,
            asleep_since: None,
            last_request_at: None,
            last_deploy_sha: Some("a".repeat(40)),
            last_activity_at: 0,
            expired_at: None,
            downgraded_stopped_at: None,
            created_at: 0,
            always_on: false,
            access_mode: crate::access::AccessMode::Open,
            access_hash: None,
            access_version: 0,
            adults_only: false,
            notify_owner: true,
            notify_token_gen: 0,
            browser_telemetry: false,
            platform: crate::platform::PlatformKind::Native,
            noite_project_id: None,
            preview_sha: None,
            preview_updated_at: None,
            preview_port: None,
            preview_internal_port: None,
        }
    }

    /// A stopped app reads `stopped` (never `sleeping`, whatever its fleet
    /// state), and an expired app still wins.
    #[test]
    fn a_stopped_app_reports_stopped_before_sleeping() {
        let mut app = app();
        assert_eq!(app_status(&app, Some("success")), "running");
        app.asleep_since = Some(1);
        assert_eq!(app_status(&app, None), "sleeping");
        app.desired_state = crate::apps::serving::DesiredState::Stopped;
        assert_eq!(app_status(&app, Some("success")), "stopped");
        app.expired_at = Some(1);
        assert_eq!(app_status(&app, Some("success")), "expired");
    }

    #[test]
    fn only_a_successful_seed_deploy_is_reported_live() {
        let live = seed_deploy_lead("shop", URL, &json!({"status": "success"}));
        assert_eq!(live, "shop is live at https://shop.outer.test.");

        let failed = seed_deploy_lead(
            "shop",
            URL,
            &json!({
                "status": "failed",
                "failed_step": "deploy",
                "error": "Error: an asset-only project cannot declare Worker bindings",
            }),
        );
        assert!(!failed.contains("is live"), "{failed}");
        assert!(
            failed.contains("first deploy failed at deploy: Error: an asset-only project"),
            "{failed}"
        );

        let blocked = seed_deploy_lead("shop", URL, &json!({"status": "blocked"}));
        assert!(blocked.contains("first deploy blocked."), "{blocked}");
        assert!(!blocked.contains("is live"), "{blocked}");

        let building = seed_deploy_lead("shop", URL, &json!({"status": "building"}));
        assert!(building.contains("deploy_status"), "{building}");
        assert!(!building.contains("is live"), "{building}");
    }
}
