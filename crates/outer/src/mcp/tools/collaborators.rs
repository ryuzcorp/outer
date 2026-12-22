//! The collaborator tool (Pro, spec §7.4): `set_collaborators` adds
//! and removes collaborators in one call and returns the resulting list.
//! Owner only: a collaborator's call answers `forbidden`, and a slug with
//! no role answers `not_found`, exactly like a missing one.

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{json, Value};

use super::{internal, ok, owner_app, Ctx};
use crate::collaborators::{self, AddError};
use crate::mcp::error::ToolError;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SetCollaboratorsInput {
    /// The app slug.
    pub app: String,
    /// Emails to invite: each gets an invite email and sees the app once
    /// they sign in. Owner only; collaborators are a Pro feature (up to 10
    /// per app). Collaborators can change and deploy the code, and every
    /// deploy makes the app's secrets available to that code as env vars.
    #[serde(default)]
    pub add: Option<Vec<String>>,
    /// Emails to remove: their access ends immediately, and the removal
    /// bumps the notify token generation so issued tokens go stale.
    #[serde(default)]
    pub remove: Option<Vec<String>>,
}

fn collaborator_json(collaborator: &collaborators::Collaborator) -> Value {
    json!({
        "email": collaborator.email,
        "status": if collaborator.joined { "joined" } else { "pending" },
        "added_at": collaborator.added_at,
    })
}

pub(crate) async fn list_data(ctx: &Ctx<'_>, app: &crate::apps::App) -> Result<Value, ToolError> {
    let rows = collaborators::list(&ctx.state.pool, &app.id)
        .await
        .map_err(internal)?;
    let out: Vec<Value> = rows.iter().map(collaborator_json).collect();
    Ok(ok(
        format!("{} collaborator(s) on {}.", out.len(), app.slug),
        json!({
            "app": app.slug,
            "collaborators": out,
        }),
    ))
}

/// The collaborator-cap refusal both the pre-check and the apply path
/// report: same code, message and extras either way.
fn quota_error(ctx: &Ctx<'_>, app: &crate::apps::App, limit: u64, used: u64) -> ToolError {
    super::with_plans(
        ToolError::quota_exceeded(
            format!("app quota: {limit} collaborator(s) allowed on {}", app.slug),
            if limit == crate::limits::FREE_COLLABORATORS {
                format!(
                    "Collaborators are a Pro feature, not included on the Free plan — plans: {plans_url}.",
                    plans_url = ctx.state.plans_url(),
                )
            } else {
                format!(
                    "{} already has the maximum {} collaborators. Plans: {plans_url}.",
                    app.slug,
                    limit,
                    plans_url = ctx.state.plans_url(),
                )
            },
            "collaborators",
            limit,
            used,
            None,
        ),
        &ctx.state.plans_url(),
    )
}

async fn add_one(ctx: &Ctx<'_>, app: &crate::apps::App, email: &str) -> Result<Value, ToolError> {
    let caller = super::authed(ctx)?;
    let mcp_url = ctx.state.mcp_url();
    let invite_mail = collaborators::InviteMail {
        sender: &ctx.state.auth.config.email,
        issuer: &ctx.state.auth.config.issuer,
        key: &ctx.state.unsub_key,
        mcp_url: &mcp_url,
    };
    match collaborators::add(&ctx.state.pool, &invite_mail, app, &caller.email, email).await {
        Ok(collaborator) => Ok(json!({
            "app": app.slug,
            "collaborator": collaborator_json(&collaborator),
        })),
        Err(AddError::LimitReached { limit }) => Err(quota_error(ctx, app, limit, limit)),
        Err(AddError::InvalidEmail(_)) => Err(ToolError::invalid_argument(format!(
            "{email:?} is not an address that can be invited to {}",
            app.slug
        ))),
        Err(AddError::SelfInvite) => Err(ToolError::invalid_argument(format!(
            "you already own {}; invite someone else's address",
            app.slug
        ))),
        Err(AddError::Duplicate) => Err(ToolError::invalid_argument(format!(
            "{:?} is already a collaborator on {}",
            crate::auth::normalize_email(email),
            app.slug
        ))),
        Err(AddError::Internal(err)) => Err(internal(err)),
    }
}

/// The shared remove path: the same domain function the old tool ran,
/// including the notify-token bump that stales issued tokens.
async fn remove_one(
    ctx: &Ctx<'_>,
    app: &crate::apps::App,
    email: &str,
) -> Result<Value, ToolError> {
    let removed = collaborators::remove(&ctx.state.pool, &app.id, email)
        .await
        .map_err(internal)?;
    if !removed {
        return Err(ToolError::invalid_argument(format!(
            "{:?} is not a collaborator on {}",
            crate::auth::normalize_email(email),
            app.slug
        )));
    }
    Ok(json!({
        "app": app.slug,
        "email": crate::auth::normalize_email(email),
        "removed": true,
    }))
}

pub async fn set_collaborators(
    input: SetCollaboratorsInput,
    ctx: &Ctx<'_>,
) -> Result<Value, ToolError> {
    let app = owner_app(ctx, &input.app).await?;
    let caller = super::authed(ctx)?;
    let adds = input.add.unwrap_or_default();
    let removes = input.remove.unwrap_or_default();
    if adds.is_empty() && removes.is_empty() {
        return Err(ToolError::invalid_argument(
            "pass at least one of add, remove: there is nothing to change",
        ));
    }
    // A repeated address would half-apply (the first add invites before
    // the second fails Duplicate), so duplicates refuse up front.
    for list in [&adds, &removes] {
        let mut seen = std::collections::HashSet::new();
        for email in list {
            let normalized = crate::auth::normalize_email(email);
            if !seen.insert(normalized.clone()) {
                return Err(ToolError::invalid_argument(format!(
                    "{normalized:?} is listed twice"
                )));
            }
        }
    }
    // Validate every address (format, no self-invite, no overlap) before
    // applying any: a bad entry changes nothing.
    for email in adds.iter().chain(removes.iter()) {
        let normalized = crate::auth::normalize_email(email);
        if !crate::auth::valid_email(&normalized) {
            return Err(ToolError::invalid_argument(format!(
                "{email:?} is not an address that can be invited to {}",
                app.slug
            )));
        }
        if normalized == crate::auth::normalize_email(&caller.email) {
            return Err(ToolError::invalid_argument(format!(
                "you already own {}; invite someone else's address",
                app.slug
            )));
        }
    }
    for email in &adds {
        if removes
            .iter()
            .any(|r| crate::auth::normalize_email(r) == crate::auth::normalize_email(email))
        {
            return Err(ToolError::invalid_argument(format!(
                "{email:?} is in both add and remove: pick one"
            )));
        }
    }
    // Membership pre-checks, same messages as the apply path: an add that
    // is already a member, or a remove that is not, refuses before
    // anything is applied.
    let current = collaborators::list(&ctx.state.pool, &app.id)
        .await
        .map_err(internal)?;
    for email in &adds {
        let normalized = crate::auth::normalize_email(email);
        if current.iter().any(|c| c.email == normalized) {
            return Err(ToolError::invalid_argument(format!(
                "{normalized:?} is already a collaborator on {}",
                app.slug
            )));
        }
    }
    for email in &removes {
        let normalized = crate::auth::normalize_email(email);
        if !current.iter().any(|c| c.email == normalized) {
            return Err(ToolError::invalid_argument(format!(
                "{normalized:?} is not a collaborator on {}",
                app.slug
            )));
        }
    }
    // Net capacity before applying anything: an add over capacity sends
    // no invite at all, and removes land first so a swap on a full Free
    // app fits.
    let plan = super::plan_of(&ctx.state.pool, &app.owner_id).await?;
    let limit = crate::limits::collaborator_limit(&plan);
    if current.len() + adds.len() > removes.len() + limit as usize {
        return Err(quota_error(ctx, &app, limit, current.len() as u64));
    }
    let mut removed = Vec::with_capacity(removes.len());
    for email in &removes {
        let one = remove_one(ctx, &app, email).await?;
        removed.push(one["email"].clone());
    }
    let mut added = Vec::with_capacity(adds.len());
    for email in &adds {
        let one = add_one(ctx, &app, email).await?;
        let address = one["collaborator"]["email"].clone();
        added.push(address);
    }
    let list = list_data(ctx, &app).await?;
    let members = list
        .pointer("/structuredContent/collaborators")
        .cloned()
        .unwrap_or(Value::Null);
    let n = members.as_array().map(Vec::len).unwrap_or(0);
    Ok(ok(
        format!("{} collaborator(s) on {}.", n, app.slug),
        json!({"app": app.slug, "added": added, "removed": removed, "collaborators": members}),
    ))
}
