//! The preview tool: `preview {action: promote|discard}`. Promoting is Pro;
//! discarding never is.
//!
//! Hosted previews live on Noite: `commit {preview: true}` lands on the
//! per-(app, account) preview draft ref
//! ([`crate::platform::NoitePlatform::preview_draft_id_for`]) and queues a
//! preview deploy of its tip. Promote moves `main` to that draft tip
//! (fast-forward only) and joins the production deploy Noite queues for
//! the moved tip; discard deletes the draft ref. Both share their domain
//! path with the console endpoints, so the plan checks and the
//! success-deploy gate behave identically from MCP and the Deploys view.

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{json, Value};

use super::{authed, ok, plan_of, visible_app, Ctx, MCP_COMMIT_LABEL};
use crate::mcp::error::ToolError;
use crate::mcp::McpState;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PreviewInput {
    /// The app slug.
    pub app: String,
    /// `promote` fast-forwards main to the preview commit and deploys it
    /// (Pro; needs a successful preview deploy). `discard` stops the
    /// preview fleet and removes its trial state; live is untouched, and
    /// cleanup is always allowed, even off Pro.
    pub action: String,
    /// Wait for the live deploy (default true). False returns immediately;
    /// poll deploy_status. Ignored when discarding.
    pub wait: Option<bool>,
}
/// The Pro gate for preview creation and promotion: the owner's plan pays,
/// whoever calls. A plan-lookup failure propagates as `internal`: a transient
/// DB error must never read as a Free plan refusing with `payment_required`.
/// `feature` is the lowercase noun ("preview deploys") and `verb` its
/// agreeing form ("are").
pub(crate) async fn require_pro(
    ctx: &Ctx<'_>,
    owner_id: &str,
    slug: &str,
    feature: &str,
    verb: &str,
) -> Result<(), ToolError> {
    require_pro_state(ctx.state, owner_id, slug, feature, verb).await
}

pub(crate) async fn require_pro_state(
    state: &McpState,
    owner_id: &str,
    slug: &str,
    feature: &str,
    verb: &str,
) -> Result<(), ToolError> {
    let plan = plan_of(&state.pool, owner_id).await?;
    if plan != "pro" {
        let plans_url = state.plans_url();
        return Err(super::with_plans(
            ToolError::payment_required(
                format!("{slug} is on a Free account; {feature} {verb} a Pro feature"),
                format!(
                    "{} {verb} a Pro feature, not included on the Free plan — plans: {plans_url}.",
                    capitalize(feature)
                ),
            ),
            &plans_url,
        ));
    }
    Ok(())
}

fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}
/// Promote the app's preview to live, or discard it. The Pro gate applies
/// to promotion only.
pub async fn preview(input: PreviewInput, ctx: &Ctx<'_>) -> Result<Value, ToolError> {
    let (app, _) = visible_app(ctx, &input.app).await?;
    let caller = authed(ctx)?;
    match input.action.as_str() {
        "promote" => {
            promote_preview_to(
                ctx.state,
                &app,
                &caller.account_id,
                input.wait.unwrap_or(true),
            )
            .await
        }
        "discard" => discard_preview_for(ctx.state, &app, &caller.account_id).await,
        other => Err(ToolError::invalid_argument(format!(
            "unknown preview action {other:?}: expected promote or discard"
        ))),
    }
}

/// The shared promote path: the MCP tool and the console endpoint both run
/// here, so the plan gate and the success-deploy check are identical.
/// `app` must already be role-checked by the caller (MCP's `visible_app`
/// and the console's `mutation_app` refuse role-less slugs as `not_found`;
/// collaborators may promote). `caller_account_id` names whose preview
/// draft promotes: both callers hold the caller's account id (MCP's
/// authed principal, the console's session account), matching the
/// per-(app, account) draft the preview commit wrote.
pub async fn promote_preview_to(
    state: &McpState,
    app: &crate::apps::App,
    caller_account_id: &str,
    wait: bool,
) -> Result<Value, ToolError> {
    require_pro_state(state, &app.owner_id, &app.slug, "preview promotion", "is").await?;
    // Fail fast before the fast-forward: a capped or frozen app refuses
    // here with the quota shape.
    super::check_build_quota(&state.pool, &state.plans_url(), &app.owner_id).await?;
    super::check_storage_writable(&state.pool, &state.plans_url(), app).await?;
    super::check_no_drain(state)?;
    let backend = crate::platform::backend_for(state, app).map_err(super::platform_err)?;
    let project = backend.project();
    let noite = backend.noite();
    let draft = crate::platform::NoitePlatform::preview_draft_id_for(&app.id, caller_account_id);
    let tip = noite
        .draft_tip(&project, &draft, MCP_COMMIT_LABEL)
        .await
        .map_err(super::platform_err)?
        .ok_or_else(|| ToolError::not_found(format!("no active preview for {:?}", app.slug)))?;
    // The preview must have built successfully at this exact tip: the
    // newest preview attempt for the tip, terminal-success.
    let previews = noite
        .deployments_for(&project, true, 100, MCP_COMMIT_LABEL)
        .await
        .map_err(super::platform_err)?;
    if !previews
        .iter()
        .any(|info| info.sha == tip && info.status == "success")
    {
        return Err(ToolError::invalid_argument(
            "the preview has no successful deploy yet: run commit with preview: true and wait for success first",
        ));
    }
    let started = std::time::Instant::now();
    // Fast-forward `main` to the draft tip. Noite refuses a non-fast-forward
    // (a live commit landed after the preview branched) instead of
    // superseding it; the idempotency key replays a lost response.
    let key = super::write_key_for("preview-promote", &[&app.id, caller_account_id, &tip]);
    let sha = match noite
        .promote(&project, &draft, None, &key, MCP_COMMIT_LABEL)
        .await
    {
        Ok(sha) => sha,
        Err(err) => return Err(map_promote_err(&backend, err).await),
    };
    // Publishing `main` makes Noite deploy the moved tip itself; join that
    // attempt (triggering only when there is none) and poll it when asked.
    let info = noite
        .ensure_production_deploy(&project, &sha, &key, MCP_COMMIT_LABEL)
        .await
        .map_err(super::platform_err)?;
    let deploy = super::await_noite_deploy(
        state,
        &backend,
        noite,
        &project,
        Some(state.app_url(&app.slug)),
        &sha,
        &info.deploy_id,
        wait,
        MCP_COMMIT_LABEL,
        started,
    )
    .await?;
    Ok(super::ok_deploy(
        format!(
            "Promoted the preview to live ({}).",
            deploy["status"].as_str().unwrap_or("")
        ),
        &deploy.clone(),
        json!({"sha": sha, "deploy": deploy}),
    ))
}

async fn map_promote_err(
    backend: &crate::platform::Backend,
    err: crate::platform::PlatformError,
) -> ToolError {
    use crate::platform::PlatformError as E;
    match &err {
        E::Conflict { .. } | E::Api { status: 409, .. } => {
            // Name the live head the agent must rebase onto.
            let current = backend
                .history(None, None, 0, 1, MCP_COMMIT_LABEL)
                .await
                .ok()
                .and_then(|page| page.head)
                .unwrap_or_default();
            ToolError::conflict(
                format!("a live commit landed after the preview branched: {err}"),
                &current,
            )
            .with_user(
                "Someone committed to the live site after the preview branched. Run preview {action: \"discard\"}, then commit a fresh preview from the new live version and promote that.",
            )
        }
        _ => super::platform_err(err),
    }
}

/// The shared discard path: the MCP tool and the console endpoint both run
/// here. Cleanup is never plan-gated: a downgraded account can always shed
/// its preview. `app` must already be role-checked by the caller.
/// `caller_account_id` names whose preview draft is discarded (see
/// [`promote_preview_to`]).
pub async fn discard_preview_for(
    state: &McpState,
    app: &crate::apps::App,
    caller_account_id: &str,
) -> Result<Value, ToolError> {
    let backend = crate::platform::backend_for(state, app).map_err(super::platform_err)?;
    let project = backend.project();
    let draft = crate::platform::NoitePlatform::preview_draft_id_for(&app.id, caller_account_id);
    let tip = backend
        .noite()
        .draft_tip(&project, &draft, MCP_COMMIT_LABEL)
        .await
        .map_err(super::platform_err)?;
    if tip.is_none() {
        return Err(ToolError::not_found(format!(
            "no active preview for {:?}",
            app.slug
        )));
    }
    // Deleting the draft ref drops the preview's source; the preview
    // environment itself is keyed by that ref on Noite and is reclaimed
    // with it (the client carries no list-targets route to address it).
    backend
        .noite()
        .delete_draft(&project, &draft, MCP_COMMIT_LABEL)
        .await
        .map_err(super::platform_err)?;
    Ok(ok(
        format!("Discarded the preview for {}.", app.slug),
        json!({"app": app.slug}),
    ))
}
