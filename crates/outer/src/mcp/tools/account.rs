//! Public tools (`docs`) and the account tools (`whoami`, API keys,
//! OAuth connections).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{
    app_limit, apps_owned, authed, change_limit, changes_used_today, internal, ok, plan_of,
    resets_at_utc, Ctx, NoArgs,
};
use crate::auth;
use crate::mcp::docs;
use crate::mcp::error::ToolError;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DocsInput {
    /// Which agent guide to read: omit for the Outer overview plus the
    /// topic list, or pick quickstart, templates, ilha, void, website,
    /// cello, d1, storage, backups, kv, auth, cron, queues, websockets,
    /// sse, email, sandboxes, limits, moderation, deploy, custom-domains,
    /// export, previews, look, coatx or ui-sdk. `coatx` and `ui-sdk` are
    /// the component API references from the vendored VICE bundle
    /// (`coatx/<name>` reads one component page). The ilha guide covers
    /// writing code; deploy covers the build pipeline and adding
    /// dependencies.
    #[serde(default)]
    pub topic: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RevokeAccessInput {
    /// The key prefix shown by `whoami` (the key's first characters).
    /// Exactly one of `key_prefix`, `connection_id`.
    #[serde(default)]
    pub key_prefix: Option<String>,
    /// The grant id shown by `whoami`. Exactly one of `key_prefix`,
    /// `connection_id`.
    #[serde(default)]
    pub connection_id: Option<String>,
}

/// The about overview, shared by `docs` without a topic.
fn about_structured(ctx: &Ctx<'_>) -> Value {
    let keys_url = format!("{}/keys", ctx.state.platform_url());
    json!({
        "what": "Outer is an agent's app cloud, built on Ilha. An agent talks to Outer, Outer builds the app and serves it at https://<slug>.outer.now.",
        "connect": format!(
            "MCP clients that support OAuth sign in automatically. Clients without OAuth: sign in at {keys_url} and send `Authorization: Bearer <key>`."
        ),
        "rules": [
            "The ilha guide covers writing code for these apps.",
            "create_app seeds an app and deploys it; add_example adds a ready feature; commit changes files and deploys.",
            "New apps are empty shells until built.",
            "Every app builds on ilha components and state, @ilha/ui-sdk widgets, and coatx recipes for surfaces and controls, with StyleX for layout: component APIs at docs {topic: \"coatx\"} and {topic: \"ui-sdk\"}.",
        ],
        "plans": "Free: 2 apps, 40 code changes and 30 build minutes/day. Pro: 20 apps, 1,000 changes and 300 build minutes/day. See docs {topic: \"limits\"}.",
    })
}
/// The topics the caller may read: every guide plus `studio` for
/// `studio_exec`-allowed callers only.
fn visible_topics(ctx: &Ctx<'_>) -> Vec<&'static str> {
    let mut topics = docs::topic_list();
    if super::studio::studio_visible(
        &ctx.state.auth.config,
        ctx.principal.as_ref().map(|p| p.account_id.as_str()),
    )
    .is_some()
    {
        topics.push("studio");
    }
    topics
}

pub async fn docs(input: DocsInput, ctx: &Ctx<'_>) -> Result<Value, ToolError> {
    let topic = input.topic.clone().map(|t| t.trim().to_ascii_lowercase());
    let Some(topic) = topic else {
        let mut structured = about_structured(ctx);
        structured["topics"] = json!(visible_topics(ctx));
        return Ok(ok(
            format!(
                "Outer hosts Ilha apps at https://<slug>.outer.now. OAuth sign-in is automatic (or get a key at {}/keys); create_app seeds an app, commit changes it. Pick a docs topic for more.",
                ctx.state.platform_url(),
            ),
            structured,
        ));
    };
    if topic == "studio"
        && super::studio::studio_visible(
            &ctx.state.auth.config,
            ctx.principal.as_ref().map(|p| p.account_id.as_str()),
        )
        .is_some()
    {
        return Ok(ok(
            "Outer guide: studio".to_string(),
            json!({"topic": "studio", "markdown": docs::STUDIO_MARKDOWN}),
        ));
    }
    if let Some(markdown) = docs::get(&topic) {
        return Ok(ok(
            format!("Outer guide: {topic}"),
            json!({"topic": topic, "markdown": markdown}),
        ));
    }
    if let Some((scope, name)) = docs::reference_parts(&topic) {
        return reference_doc(scope, name, ctx).await;
    }
    Err(ToolError::invalid_argument(format!(
        "unknown docs topic {topic:?}; omit topic for the overview, or pick one of: {}",
        visible_topics(ctx).join(", ")
    )))
}

/// A `coatx`/`ui-sdk` reference topic, served from the vendored VICE
/// bundle's `reference/` dir (cached per pin, like the examples). Stays
/// cheap and side-effect free per request: one cache-dir read, no network.
async fn reference_doc(scope: &str, name: Option<&str>, ctx: &Ctx<'_>) -> Result<Value, ToolError> {
    let data_dir = &ctx.state.delete_cfg.data_dir;
    match crate::examples::reference(&ctx.state.store, data_dir, scope, name)
        .await
        .map_err(internal)?
    {
        crate::examples::Reference::Found(markdown) => Ok(ok(
            format!("Outer guide: {topic}", topic = display_topic(scope, name)),
            json!({"topic": display_topic(scope, name), "markdown": markdown}),
        )),
        crate::examples::Reference::NoReference => Err(ToolError::invalid_argument(
            "the vendored VICE templates carry no reference/ docs at this pin; run `outer templates sync` after repinning to a VICE commit that carries reference/, then read the guides instead".to_string(),
        )),
        crate::examples::Reference::UnknownName { scope, valid } => {
            let list = if valid.is_empty() {
                "no entries".to_string()
            } else {
                valid.join(", ")
            };
            let topic = display_topic(&scope, name);
            Err(ToolError::invalid_argument(format!(
                "unknown docs topic {topic:?} in {scope}; pick one of: {list}"
            )))
        }
    }
}

/// The `docs` topic spelling for a scope plus optional entry.
fn display_topic(scope: &str, name: Option<&str>) -> String {
    match name {
        None => scope.to_string(),
        Some(name) => format!("{scope}/{name}"),
    }
}

#[derive(Debug, Serialize)]
struct Usage {
    apps_owned: u64,
    code_changes_today: u64,
    build_minutes_today: u64,
    requests_month: u64,
}

#[derive(Debug, Serialize)]
struct Limits {
    apps_owned_max: u64,
    code_changes_per_day: u64,
    build_minutes_per_day: u64,
    requests_per_month: u64,
    collaborators_per_app: u64,
    d1_bytes_max: u64,
    r2_bytes_max: u64,
}

async fn api_keys_data(ctx: &Ctx<'_>, account_id: &str) -> Result<Vec<Value>, ToolError> {
    let keys = auth::list_api_keys(&ctx.state.pool, account_id)
        .await
        .map_err(internal)?;
    Ok(keys
        .iter()
        .map(|k| {
            let client = match (&k.client_name, &k.client_version) {
                (Some(name), Some(version)) => Some(format!("{name}/{version}")),
                (Some(name), None) => Some(name.clone()),
                _ => None,
            };
            json!({
                "id": k.id,
                "name": k.name,
                "prefix": k.prefix,
                "created_at": k.created_at,
                "last_used_at": k.last_used_at,
                "client": client,
            })
        })
        .collect())
}

async fn connections_data(ctx: &Ctx<'_>, account_id: &str) -> Result<Vec<Value>, ToolError> {
    let grants = auth::list_connections(
        &ctx.state.pool,
        ctx.state.auth.config.studio_origin(),
        account_id,
    )
    .await
    .map_err(internal)?;
    Ok(grants
        .iter()
        .map(|g| {
            json!({
                "id": g.grant_id,
                "client_id": g.client_id,
                "client_name": g.client_name,
                "host": g.client_host,
                "scope": g.scope,
                "product": g.product,
                "created_at": g.created_at,
                "last_used_at": g.last_used_at,
            })
        })
        .collect())
}

pub async fn whoami(_input: NoArgs, ctx: &Ctx<'_>) -> Result<Value, ToolError> {
    let caller = authed(ctx)?;
    let plan = plan_of(&ctx.state.pool, &caller.account_id).await?;
    let (_, owner_last) = crate::inactivity::owner_clock(&ctx.state.pool, &caller.account_id).await;
    // One instant for the day and month so a boundary cannot split them.
    let now = chrono::Utc::now();
    let month_key = now.format("%Y-%m").to_string();
    // Native plus hosted build time: the `usage_day` charge plus Noite
    // attempts (measured `builderMs`, else wall-clock value) — the same
    // total `check_build_quota` enforces.
    let build_ms = crate::limits::build_ms_used_total_today(&ctx.state.pool, &caller.account_id)
        .await
        .map_err(internal)?;
    let month: Option<i64> =
        sqlx::query_scalar("SELECT requests FROM usage_month WHERE userId = ?1 AND month = ?2")
            .bind(&caller.account_id)
            .bind(&month_key)
            .fetch_optional(&ctx.state.pool)
            .await
            .map_err(internal)?;
    let hosted_requests =
        crate::platform::usage::requests_month_by_owner(&ctx.state.pool, &month_key)
            .await
            .map_err(internal)?
            .get(&caller.account_id)
            .copied()
            .unwrap_or(0);
    let usage = Usage {
        apps_owned: apps_owned(&ctx.state.pool, &caller.account_id).await?,
        code_changes_today: changes_used_today(&ctx.state.pool, &caller.account_id).await?,
        build_minutes_today: build_ms / 60_000,
        requests_month: month.unwrap_or(0).max(0) as u64 + hosted_requests,
    };
    let limits = Limits {
        apps_owned_max: app_limit(&plan),
        code_changes_per_day: change_limit(&plan),
        build_minutes_per_day: crate::limits::build_minutes_limit(&plan),
        requests_per_month: crate::limits::requests_cap(&plan),
        collaborators_per_app: crate::limits::collaborator_limit(&plan),
        d1_bytes_max: crate::limits::d1_cap_bytes(&plan),
        r2_bytes_max: crate::limits::r2_cap_bytes(&plan),
    };
    // Soonest inactivity deadline across owned apps (spec §7.8); null on
    // Pro (exempt) or with no owned apps.
    let deletes_at = crate::inactivity::account_deletes_at(
        &ctx.state.pool,
        &caller.account_id,
        &plan,
        owner_last,
        ctx.state.inactivity,
    )
    .await;
    let keys = api_keys_data(ctx, &caller.account_id).await?;
    let connections = connections_data(ctx, &caller.account_id).await?;
    Ok(ok(
        format!("{} on the {} plan.", caller.email, plan),
        json!({
            "email": caller.email,
            "plan": plan,
            "usage": usage,
            "limits": limits,
            "resets_at": resets_at_utc(),
            "stopped_apps": [],
            "deletes_at": deletes_at,
            "api_keys": keys,
            "connections": connections,
        }),
    ))
}

/// Revoke one credential: an API key by prefix, or an OAuth grant by id.
/// Exactly one of the two.
pub async fn revoke_access(input: RevokeAccessInput, ctx: &Ctx<'_>) -> Result<Value, ToolError> {
    match (input.key_prefix, input.connection_id) {
        (Some(prefix), None) => {
            let caller = authed(ctx)?;
            let revoked =
                auth::revoke_api_key(&ctx.state.pool, &caller.account_id, &prefix)
                    .await
                    .map_err(ToolError::from_auth)?;
            if !revoked {
                return Err(ToolError::not_found(format!(
                    "no API key with prefix {prefix:?}"
                )));
            }
            Ok(ok(
                "API key revoked.".to_string(),
                json!({"revoked": true}),
            ))
        }
        (None, Some(id)) => {
            let caller = authed(ctx)?;
            let revoked = auth::revoke_connection(&ctx.state.pool, &caller.account_id, &id)
                .await
                .map_err(ToolError::from_auth)?;
            if !revoked {
                return Err(ToolError::not_found(format!("no connection {id:?}")));
            }
            Ok(ok(
                "OAuth connection revoked.".to_string(),
                json!({"revoked": true}),
            ))
        }
        (Some(_), Some(_)) => Err(ToolError::invalid_argument(
            "pass exactly one of key_prefix, connection_id: a key and a connection cannot be revoked in one call",
        )),
        (None, None) => Err(ToolError::invalid_argument(
            "pass exactly one of key_prefix (from whoami api_keys) or connection_id (from whoami connections)",
        )),
    }
}
