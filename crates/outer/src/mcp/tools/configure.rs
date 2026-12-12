//! The app-settings tool: `configure_app` validates every field first,
//! then applies the set fields in a fixed order (rename last) and returns
//! per-field results. Owner only: a collaborator's call answers
//! `forbidden`, like every field's old tool did (spec §8.2 table).

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{json, Value};

use super::{
    access as access_inputs, age as age_inputs, apps as app_inputs, ok, owner_app, plan_of, Ctx,
};
use crate::access::AccessMode;
use crate::apps::Visibility;
use crate::mcp::error::ToolError;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AccessSetting {
    /// open (default, everyone walks in), pin (4-8 digits) or password
    /// (8-128 chars, no control characters).
    pub mode: String,
    /// Required for pin/password, refused for open. Never echoed back.
    #[serde(default)]
    pub secret: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct ConfigureAppInput {
    /// The app slug.
    pub app: String,
    /// unlisted (default, kept out of search engines) or public (public
    /// is a Pro feature).
    #[serde(default)]
    pub visibility: Option<String>,
    /// true keeps the fleet awake (Pro only); false lets it sleep on idle.
    #[serde(default)]
    pub always_on: Option<bool>,
    /// The visitor gate: {mode, secret?}. pin/password are a Pro feature;
    /// opening is always allowed.
    #[serde(default)]
    pub access: Option<AccessSetting>,
    /// true marks the app 18+: visitors confirm they are an adult before
    /// the app serves them. false removes the confirmation.
    #[serde(default)]
    pub adults_only: Option<bool>,
    /// The new slug: lowercase letters, digits and dashes, 1-48 chars.
    /// Applied last, after every other field. The old name redirects to
    /// the new one until someone claims it. Counts one code change; a
    /// running app redeploys. Hosted apps keep their slug: a rename
    /// there is refused during validation (nothing in the call applies).
    #[serde(default)]
    pub slug: Option<String>,
    /// Re-crawl a held app and lift the hold when it is clean, or put a
    /// blocked deploy or suspended app in the admin review queue. Only
    /// takes true.
    #[serde(default)]
    pub request_review: Option<bool>,
}

/// Never formats the gate secret: tool inputs can land in logs and reports.
impl std::fmt::Debug for ConfigureAppInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConfigureAppInput")
            .field("app", &self.app)
            .field("visibility", &self.visibility)
            .field("always_on", &self.always_on)
            .field(
                "access",
                &self.access.as_ref().map(|a| {
                    format!(
                        "{{mode: {}, secret: {}}}",
                        a.mode,
                        if a.secret.is_some() {
                            "<redacted>"
                        } else {
                            "none"
                        }
                    )
                }),
            )
            .field("adults_only", &self.adults_only)
            .field("slug", &self.slug)
            .field("request_review", &self.request_review)
            .finish()
    }
}

fn parse_visibility(value: &str) -> Result<Visibility, ToolError> {
    match value {
        "unlisted" => Ok(Visibility::Unlisted),
        "public" => Ok(Visibility::Public),
        other => Err(ToolError::invalid_argument(format!(
            "visibility must be unlisted or public, got {other:?}"
        ))),
    }
}

fn parse_mode(value: &str) -> Result<AccessMode, ToolError> {
    match value {
        "open" => Ok(AccessMode::Open),
        "pin" => Ok(AccessMode::Pin),
        "password" => Ok(AccessMode::Password),
        other => Err(ToolError::invalid_argument(format!(
            "mode must be open, pin or password, got {other:?}"
        ))),
    }
}

/// Every format, role and plan check, before anything is applied: a refused
/// field changes nothing, whatever valid fields came with it.
async fn validate(
    ctx: &Ctx<'_>,
    input: &ConfigureAppInput,
) -> Result<(crate::apps::App, String), ToolError> {
    if input.visibility.is_none()
        && input.always_on.is_none()
        && input.access.is_none()
        && input.adults_only.is_none()
        && input.slug.is_none()
        && input.request_review.is_none()
    {
        return Err(ToolError::invalid_argument(
            "pass at least one of visibility, always_on, access, adults_only, slug, request_review: there is nothing to change",
        ));
    }
    // Role first: a foreign slug answers `not_found`, a collaborator's
    // call `forbidden` — exactly like every old field tool.
    let app = owner_app(ctx, &input.app).await?;
    let plan = plan_of(&ctx.state.pool, &app.owner_id).await?;
    let plans_url = ctx.state.plans_url();
    if let Some(visibility) = input.visibility.as_deref() {
        let visibility = parse_visibility(visibility)?;
        if visibility == Visibility::Public && plan != "pro" {
            return Err(app_inputs::visibility_tool_error(
                &app.slug,
                crate::apps::VisibilityError::ProOnly,
                &plans_url,
            ));
        }
    }
    if let Some(true) = input.always_on {
        if plan != "pro" {
            return Err(app_inputs::always_on_tool_error(
                &app.slug,
                crate::apps::always_on::AlwaysOnError::ProOnly {
                    slug: app.slug.clone(),
                },
                &plans_url,
            ));
        }
    }
    if let Some(access) = input.access.as_ref() {
        let mode = parse_mode(&access.mode)?;
        crate::access::check_secret(mode, access.secret.as_deref())
            .map_err(|err| access_inputs::access_tool_error(&app.slug, err, &plans_url))?;
        if mode != AccessMode::Open && plan != "pro" {
            return Err(access_inputs::access_tool_error(
                &app.slug,
                crate::access::AccessError::ProOnly,
                &plans_url,
            ));
        }
    }
    if let Some(target) = input.slug.as_deref() {
        if target == input.app {
            return Err(ToolError::invalid_argument(format!(
                "the app is already named {:?}; nothing to rename",
                input.app
            )));
        }
        if crate::apps::get_by_slug(&ctx.state.pool, target)
            .await
            .map_err(super::internal)?
            .is_some()
        {
            return Err(ToolError::invalid_argument(format!(
                "slug {target:?} is already taken; pick another name"
            )));
        }
        crate::apps::validate_slug(target)
            .map_err(|e| ToolError::invalid_argument(e.to_string()))?;
        crate::apps::check_slug_profanity(ctx.state.jev.as_ref(), target, None, None)
            .await
            .map_err(ToolError::from_profanity)?;
        // Hosted apps keep their slug: refuse here, in validation, so a
        // mixed request applies nothing. The domain rename refuses too;
        // this check keeps the refusal ahead of every other field.
        if app.platform == crate::platform::PlatformKind::Noite {
            return Err(ToolError::from_rename(
                crate::apps::rename::RenameError::HostedNotRenamable(app.slug.clone()),
            ));
        }
        // The rename's quota and drain gates, read-only here: the apply
        // re-checks and claims exactly once.
        super::check_no_drain(ctx.state)?;
        super::check_build_quota(&ctx.state.pool, &plans_url, &app.owner_id).await?;
        super::check_storage_writable(&ctx.state.pool, &plans_url, &app).await?;
    }
    if let Some(review) = input.request_review {
        if !review {
            return Err(ToolError::invalid_argument(
                "request_review only takes true: omit it to skip the review",
            ));
        }
        app_inputs::check_reviewable(ctx, &app).await?;
    }
    Ok((app, plan))
}

fn field_error(field: &str, applied: &[&str], err: ToolError) -> ToolError {
    let done = if applied.is_empty() {
        "nothing was applied".to_string()
    } else {
        format!("already applied: {}", applied.join(", "))
    };
    let message = format!("configure_app stopped at {field} ({done}): {}", err.message);
    let mut out = ToolError::new(err.code, message);
    out.user_message = err.user_message;
    out.extra = err.extra;
    out
}

fn structured(result: &Value) -> Value {
    result
        .get("structuredContent")
        .cloned()
        .unwrap_or(Value::Null)
}

/// The inner tool's one-line text, so the merged summary still says what
/// each field did (e.g. the review lift or the rename redirect).
fn summary_text(result: &Value) -> Option<String> {
    result
        .get("content")?
        .get(0)?
        .get("text")?
        .as_str()
        .map(str::to_string)
}

/// Apply the validated fields in fixed order — visibility, keep-warm,
/// visitor gate, adults-only, review, rename last — and return per-field
/// results. A failure stops the later fields; the error names the field
/// and what already applied.
pub async fn configure_app(input: ConfigureAppInput, ctx: &Ctx<'_>) -> Result<Value, ToolError> {
    let (app, _plan) = validate(ctx, &input).await?;
    let slug = app.slug.clone();
    let mut results = serde_json::Map::new();
    let mut applied: Vec<&str> = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    if let Some(visibility) = input.visibility {
        let out = app_inputs::apply_visibility(
            app_inputs::SetVisibilityInput {
                app: slug.clone(),
                visibility,
            },
            ctx,
        )
        .await
        .map_err(|err| field_error("visibility", &applied, err))?;
        if let Some(text) = summary_text(&out) {
            notes.push(text);
        }
        results.insert("visibility".to_string(), structured(&out));
        applied.push("visibility");
    }
    if let Some(on) = input.always_on {
        let out = app_inputs::apply_always_on(
            app_inputs::SetAlwaysOnInput {
                app: slug.clone(),
                on,
            },
            ctx,
        )
        .await
        .map_err(|err| field_error("always_on", &applied, err))?;
        if let Some(text) = summary_text(&out) {
            notes.push(text);
        }
        results.insert("always_on".to_string(), structured(&out));
        applied.push("always_on");
    }
    if let Some(access) = input.access {
        let out = access_inputs::apply_access(
            access_inputs::SetAccessInput {
                app: slug.clone(),
                mode: access.mode,
                secret: access.secret,
            },
            ctx,
        )
        .await
        .map_err(|err| field_error("access", &applied, err))?;
        if let Some(text) = summary_text(&out) {
            notes.push(text);
        }
        results.insert("access".to_string(), structured(&out));
        applied.push("access");
    }
    if let Some(adults_only) = input.adults_only {
        let out = age_inputs::apply_adults_only(
            age_inputs::SetAdultsOnlyInput {
                app: slug.clone(),
                adults_only,
            },
            ctx,
        )
        .await
        .map_err(|err| field_error("adults_only", &applied, err))?;
        if let Some(text) = summary_text(&out) {
            notes.push(text);
        }
        results.insert("adults_only".to_string(), structured(&out));
        applied.push("adults_only");
    }
    if let Some(true) = input.request_review {
        let out = app_inputs::request_review_inner(
            app_inputs::RequestReviewInput { app: slug.clone() },
            ctx,
        )
        .await
        .map_err(|err| field_error("request_review", &applied, err))?;
        if let Some(text) = summary_text(&out) {
            notes.push(text);
        }
        results.insert("request_review".to_string(), structured(&out));
        applied.push("request_review");
    }
    let mut final_slug = slug.clone();
    // Rename last: every other field is already applied, and the target
    // was checked free in validation — but a concurrent claim can still
    // win the race, so the apply refusal names the taken slug.
    if let Some(target) = input.slug {
        let out = app_inputs::rename_inner(
            app_inputs::RenameAppInput {
                app: slug.clone(),
                slug: target,
            },
            ctx,
        )
        .await
        .map_err(|err| field_error("slug", &applied, err))?;
        if let Some(slug) = out
            .pointer("/structuredContent/slug")
            .and_then(|v| v.as_str())
        {
            final_slug = slug.to_string();
        }
        if let Some(text) = summary_text(&out) {
            notes.push(text);
        }
        results.insert("rename".to_string(), structured(&out));
        applied.push("rename");
    }
    Ok(ok(
        format!(
            "{} configured ({}). {}",
            final_slug,
            applied.join(", "),
            notes.join(" "),
        ),
        json!({"app": final_slug, "results": results}),
    ))
}
