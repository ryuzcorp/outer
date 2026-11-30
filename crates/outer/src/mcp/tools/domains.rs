//! The custom-domain tool: `set_domain` (spec §7.7, §8.2; Pro, one
//! per app, owner only in M1).
//!
//! The handler runs [`owner_app`] first (a foreign slug answers
//! `not_found`, exactly like a missing one), then the shared functions in
//! [`crate::apps::domains`] — the same functions the console endpoints call.

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{json, Value};

use super::{ok, owner_app, plan_of, Ctx};
use crate::apps::domains;
use crate::mcp::error::ToolError;

#[derive(Debug, Deserialize)]
pub struct SetDomainInput {
    /// The app slug.
    pub app: String,
    /// The full domain name, e.g. `groceries.silva.family`. Required:
    /// pass a string to add, null to remove. A string while a different
    /// domain is set is refused: set null first, then add the new one.
    #[serde(default, deserialize_with = "super::opt_opt_string")]
    pub hostname: Option<Option<String>>,
}

/// Manual schema: `hostname` stays required (a missing field is the
/// caller's bug) but nullable. The derive would mark any
/// `#[serde(default)]` field optional, which would let agents omit the
/// field and remove domains.
impl JsonSchema for SetDomainInput {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "SetDomainInput".into()
    }
    fn json_schema(_generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "object",
            "properties": {
                "app": {
                    "type": "string",
                    "description": "The app slug.",
                },
                "hostname": {
                    "type": ["string", "null"],
                    "description": "The full domain name, e.g. `groceries.silva.family`. Required: pass a string to add, null to remove. A string while a different domain is set is refused: set null first, then add the new one.",
                },
            },
            "required": ["app", "hostname"],
        })
    }
}

/// A [`domains::DomainError`] as the MCP [`ToolError`] the tool and the
/// console endpoint report (same codes, same user message).
/// `plans_url` is the informational plans page the Pro refusal links to.
pub(crate) fn tool_error(err: domains::DomainError, plans_url: &str) -> ToolError {
    let code = err.code();
    let message = err.to_string();
    let user = err.user_message(plans_url);
    match code {
        "not_found" => ToolError::not_found(message),
        "payment_required" => {
            super::with_plans(ToolError::new(code, message).with_user(user), plans_url)
        }
        "internal" => ToolError::internal(message).with_user(user),
        _ => ToolError::invalid_argument(message).with_user(user),
    }
}

fn cf(ctx: &Ctx<'_>) -> Option<crate::cloudflare::CustomHostnames> {
    crate::cloudflare::CustomHostnames::from_purge(ctx.state.delete_cfg.cache_purge.as_ref())
}

fn domain_json(view: &domains::DomainView) -> Value {
    json!({
        "hostname": view.hostname,
        "status": view.status,
        "ssl_status": view.ssl_status,
        "cname_target": view.cname_target,
        "txt_records": view.txt_records.iter().map(|r| json!({"name": r.name, "value": r.value})).collect::<Vec<_>>(),
        "reason": view.reason,
    })
}

fn dns_help(view: &domains::DomainView) -> String {
    let mut out = format!(
        "Point a CNAME from {} to {}.",
        view.hostname, view.cname_target
    );
    for txt in &view.txt_records {
        out.push_str(&format!(" Also add TXT {} with {:?}.", txt.name, txt.value));
    }
    out
}

/// The live domain row, shared by `set_domain` and the `open_app` include:
/// the GET endpoint is the source of truth, so the agent sees `active` as
/// soon as Cloudflare finishes (or the failure reason). A Cloudflare
/// outage falls back to the stored status.
pub(crate) async fn domain_data(ctx: &Ctx<'_>, app: &crate::apps::App) -> Result<Value, ToolError> {
    let view =
        match domains::refresh_domain(&ctx.state.pool, cf(ctx).as_ref(), &ctx.state.domain, app)
            .await
        {
            Ok(view) => Some(view),
            Err(domains::DomainError::NotFound(_, _)) => None,
            Err(domains::DomainError::Unavailable(_)) => {
                match domains::list_domains(&ctx.state.pool, &ctx.state.domain, app).await {
                    Ok(rows) => rows.into_iter().next(),
                    Err(err) => return Err(tool_error(err, &ctx.state.plans_url())),
                }
            }
            Err(err) => return Err(tool_error(err, &ctx.state.plans_url())),
        };
    let out: Vec<Value> = view.iter().map(domain_json).collect();
    let summary = match view.as_ref() {
        None => format!("{} has no custom domain.", app.slug),
        Some(v) => format!(
            "{}: {} ({}). {}",
            app.slug,
            v.hostname,
            v.status,
            dns_help(v)
        ),
    };
    Ok(ok(summary, json!({"domains": out})))
}

async fn add_one(
    ctx: &Ctx<'_>,
    app: &crate::apps::App,
    hostname: &str,
) -> Result<Value, ToolError> {
    let plan = plan_of(&ctx.state.pool, &app.owner_id).await?;
    let view = match domains::add_domain(
        &ctx.state.pool,
        cf(ctx).as_ref(),
        &ctx.state.domain,
        &ctx.state.apps_domain,
        &plan,
        app,
        hostname,
    )
    .await
    {
        Ok(view) => view,
        Err(err) => return Err(tool_error(err, &ctx.state.plans_url())),
    };
    // The POST may omit validation records, so one GET fills them in: the
    // agent relays the full DNS setup word for word.
    let summary = format!(
        "{} now points at {} ({}). {}",
        view.hostname,
        app.slug,
        view.status,
        dns_help(&view)
    );
    Ok(ok(
        summary.clone(),
        json!({"domains": [domain_json(&view)], "user_message": summary}),
    ))
}

async fn remove_one(ctx: &Ctx<'_>, app: &crate::apps::App) -> Result<Value, ToolError> {
    let hostname = match domains::remove_domain(
        &ctx.state.pool,
        cf(ctx).as_ref(),
        ctx.state.delete_cfg.cache_purge.as_ref(),
        app,
        None,
    )
    .await
    {
        Ok(hostname) => hostname,
        Err(err) => return Err(tool_error(err, &ctx.state.plans_url())),
    };
    let message = format!("{hostname} no longer serves {}.", app.slug);
    Ok(ok(
        message.clone(),
        json!({"removed": hostname, "user_message": message}),
    ))
}

pub async fn set_domain(input: SetDomainInput, ctx: &Ctx<'_>) -> Result<Value, ToolError> {
    let app = owner_app(ctx, &input.app).await?;
    let Some(hostname) = input.hostname else {
        return Err(ToolError::invalid_argument(
            "pass hostname to add, null to remove",
        ));
    };
    let Some(hostname) = hostname else {
        return remove_one(ctx, &app).await;
    };
    // One domain per app: a string while a different hostname is set is
    // refused before anything is applied — set null first.
    let current =
        match domains::refresh_domain(&ctx.state.pool, cf(ctx).as_ref(), &ctx.state.domain, &app)
            .await
        {
            Ok(view) => Some(view),
            Err(domains::DomainError::NotFound(_, _)) => None,
            Err(domains::DomainError::Unavailable(_)) => {
                match domains::list_domains(&ctx.state.pool, &ctx.state.domain, &app).await {
                    Ok(rows) => rows.into_iter().next(),
                    Err(err) => return Err(tool_error(err, &ctx.state.plans_url())),
                }
            }
            Err(err) => return Err(tool_error(err, &ctx.state.plans_url())),
        };
    if let Some(view) = current {
        if view.hostname != hostname {
            return Err(ToolError::invalid_argument(format!(
                "{} already serves {:?}: set hostname to null first to remove it, then add {:?}",
                app.slug, view.hostname, hostname
            )));
        }
        return domain_data(ctx, &app).await;
    }
    add_one(ctx, &app, &hostname).await
}

#[cfg(test)]
mod tests {
    use super::SetDomainInput;

    #[test]
    fn set_input_requires_hostname_nullable() {
        // `hostname` is required in the schema (missing is the caller's
        // bug) but nullable: a string adds, an explicit null removes.
        let schema = serde_json::to_value(schemars::schema_for!(SetDomainInput)).unwrap();
        let names: Vec<&str> = schema
            .pointer("/required")
            .and_then(serde_json::Value::as_array)
            .map(|items| items.iter().filter_map(serde_json::Value::as_str).collect())
            .unwrap_or_default();
        assert!(
            names.contains(&"hostname"),
            "hostname must be required: {names:?}"
        );
        assert!(names.contains(&"app"), "app must be required: {names:?}");
        assert_eq!(
            schema.pointer("/properties/hostname/type"),
            Some(&serde_json::json!(["string", "null"])),
            "hostname must be a nullable string: {}",
            schema.pointer("/properties/hostname").unwrap()
        );
    }
}
