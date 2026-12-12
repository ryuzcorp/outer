//! The secret tool: `set_secret` sets (or, with a null value, unsets) one
//! app secret. Owner only: a collaborator's call answers `forbidden`; a
//! slug with no role answers `not_found`, exactly like a missing one.
//! Listing secret names is `open_app {include: ["secrets"]}` only: reads
//! and writes never merge, so the destructive hint never covers a read.
//!
//! Values are never returned, logged or put in an action-log summary: only
//! names travel. What a set changes takes effect at the next deploy, when
//! the pipeline decrypts the values into the deploy-root config `vars`.

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{json, Value};

use super::{internal, ok, opt_opt_string, owner_app, platform_err, Ctx};
use crate::mcp::error::ToolError;
use crate::platform::settings;
use crate::secrets;

#[derive(Deserialize)]
pub struct SetSecretInput {
    /// The app slug.
    pub app: String,
    /// Worker-env name: uppercase letters, digits and `_`, at most 64
    /// characters; platform-reserved names refused.
    pub key: String,
    /// The secret value (at most 4 KiB). Encrypted at rest, never shown
    /// again. Required: pass a string to set, null to unset.
    #[serde(default, deserialize_with = "opt_opt_string")]
    pub value: Option<Option<String>>,
}

/// Manual schema: `value` stays required (a missing field is the caller's
/// bug) but nullable. The derive would mark any `#[serde(default)]` field
/// optional, which would let agents omit the field and delete secrets.
impl JsonSchema for SetSecretInput {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "SetSecretInput".into()
    }
    fn json_schema(_generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "object",
            "properties": {
                "app": {
                    "type": "string",
                    "description": "The app slug.",
                },
                "key": {
                    "type": "string",
                    "description": "Worker-env name: uppercase letters, digits and `_`, at most 64 characters; platform-reserved names refused.",
                },
                "value": {
                    "type": ["string", "null"],
                    "description": "The secret value (at most 4 KiB). Encrypted at rest, never shown again. Required: pass a string to set, null to unset.",
                },
            },
            "required": ["app", "key", "value"],
        })
    }
}

/// Never formats the value: tool inputs can land in logs and error reports.
impl std::fmt::Debug for SetSecretInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SetSecretInput")
            .field("app", &self.app)
            .field("key", &self.key)
            .field(
                "value",
                &match &self.value {
                    None => "absent",
                    Some(None) => "unset",
                    Some(Some(_)) => "<redacted>",
                },
            )
            .finish()
    }
}

/// The secrets list output for the `open_app` secrets include: names and
/// set times, never values.
pub(crate) async fn list_data(ctx: &Ctx<'_>, app: &crate::apps::App) -> Result<Value, ToolError> {
    let out: Vec<Value> = match settings::for_app(ctx.state, app).map_err(platform_err)? {
        Some(hosted) => hosted
            .list_env("mcp:open_app")
            .await
            .map_err(platform_err)?
            .iter()
            .map(|v| json!({"name": v.name, "updated_at": v.updated_at}))
            .collect(),
        None => secrets::list(&ctx.state.pool, &app.id)
            .await
            .map_err(internal)?
            .iter()
            .map(|m| json!({"name": m.name, "updated_at": m.updated_at}))
            .collect(),
    };
    Ok(ok(
        format!("{} secret(s) on {}.", out.len(), app.slug),
        json!({"secrets": out}),
    ))
}

async fn set_one(
    ctx: &Ctx<'_>,
    app: &crate::apps::App,
    key: &str,
    value: &str,
) -> Result<Value, ToolError> {
    secrets::check_name(key).map_err(ToolError::invalid_argument)?;
    secrets::check_platform_notify(key).map_err(ToolError::invalid_argument)?;
    secrets::check_reserved(key).map_err(ToolError::invalid_argument)?;
    if value.len() > secrets::MAX_VALUE_BYTES {
        return Err(ToolError::invalid_argument(format!(
            "value is {} bytes; at most {} bytes",
            value.len(),
            secrets::MAX_VALUE_BYTES
        )));
    }
    if let Some(hosted) = settings::for_app(ctx.state, app).map_err(platform_err)? {
        // The migration fence refuses hosted writes exactly like the
        // native sealed-store path below (admission lease held to return).
        let _admitted = crate::apps::migration::WriteLeaseGuard::acquire(
            &ctx.state.pool,
            &app.id,
            &format!("outer-set-secret-{}", std::process::id()),
            "set-secret",
            std::time::Duration::from_secs(300),
        )
        .await
        .map_err(super::source_refusal)?;
        // Noite caps nothing per app, so the product cap is enforced here;
        // the adapter serializes check-and-set per project (native's insert
        // is atomic the same way).
        let written = hosted
            .set_secret_capped(key, value, secrets::MAX_SECRETS_PER_APP, "mcp:set_secret")
            .await
            .map_err(platform_err)?;
        if written.is_none() {
            return Err(ToolError::invalid_argument(format!(
                "{} already has the maximum {} secrets; unset one first",
                app.slug,
                secrets::MAX_SECRETS_PER_APP
            )));
        }
        return Ok(ok(
            format!(
                "Secret {key:?} set on {}. Applies on next deploy.",
                app.slug
            ),
            json!({"ok": true, "applies": "next deploy"}),
        ));
    }
    let blob = secrets::encrypt(&ctx.state.secrets_key, &app.id, key, value.as_bytes());
    let capped = match secrets::set(&ctx.state.pool, &app.id, key, &blob, crate::apps::now_ms())
        .await
        .map_err(super::source_refusal)?
    {
        secrets::SetOutcome::Stored => false,
        secrets::SetOutcome::Capped => true,
    };
    if capped {
        return Err(ToolError::invalid_argument(format!(
            "{} already has the maximum {} secrets; unset one first",
            app.slug,
            secrets::MAX_SECRETS_PER_APP
        )));
    }
    Ok(ok(
        format!(
            "Secret {key:?} set on {}. Applies on next deploy.",
            app.slug
        ),
        json!({"ok": true, "applies": "next deploy"}),
    ))
}

async fn unset_one(ctx: &Ctx<'_>, app: &crate::apps::App, key: &str) -> Result<Value, ToolError> {
    secrets::check_name(key).map_err(ToolError::invalid_argument)?;
    if let Some(hosted) = settings::for_app(ctx.state, app).map_err(platform_err)? {
        let _admitted = crate::apps::migration::WriteLeaseGuard::acquire(
            &ctx.state.pool,
            &app.id,
            &format!("outer-set-secret-{}", std::process::id()),
            "set-secret",
            std::time::Duration::from_secs(300),
        )
        .await
        .map_err(super::source_refusal)?;
        let existing = hosted
            .list_env("mcp:set_secret")
            .await
            .map_err(platform_err)?;
        if !existing.iter().any(|row| row.name == key) {
            return Err(ToolError::not_found(format!(
                "no secret {key:?} on {}",
                app.slug
            )));
        }
        hosted
            .delete_secret(key, "mcp:set_secret")
            .await
            .map_err(platform_err)?;
        return Ok(ok(
            format!(
                "Secret {key:?} removed from {}. Applies on next deploy.",
                app.slug
            ),
            json!({"ok": true, "applies": "next deploy"}),
        ));
    }
    let removed = match secrets::unset(&ctx.state.pool, &app.id, key)
        .await
        .map_err(super::source_refusal)?
    {
        secrets::UnsetOutcome::Removed => true,
        secrets::UnsetOutcome::Absent => false,
    };
    if !removed {
        return Err(ToolError::not_found(format!(
            "no secret {key:?} on {}",
            app.slug
        )));
    }
    Ok(ok(
        format!(
            "Secret {key:?} removed from {}. Applies on next deploy.",
            app.slug
        ),
        json!({"ok": true, "applies": "next deploy"}),
    ))
}

pub async fn set_secret(input: SetSecretInput, ctx: &Ctx<'_>) -> Result<Value, ToolError> {
    let app = owner_app(ctx, &input.app).await?;
    match input.value {
        Some(Some(value)) => set_one(ctx, &app, &input.key, &value).await,
        Some(None) => unset_one(ctx, &app, &input.key).await,
        None => Err(ToolError::invalid_argument(
            "pass value to set, null to unset",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::SetSecretInput;

    #[test]
    fn set_input_debug_redacts_the_value() {
        let input = SetSecretInput {
            app: "grocery".to_string(),
            key: "API_KEY".to_string(),
            value: Some(Some("super-secret-value".to_string())),
        };
        let shown = format!("{input:?}");
        assert!(shown.contains("grocery"), "keeps context: {shown}");
        assert!(shown.contains("API_KEY"), "keeps the name: {shown}");
        assert!(!shown.contains("super-secret-value"), "redacts: {shown}");
    }

    #[test]
    fn set_input_requires_a_key() {
        // `key` is required in the schema: a missing key is the caller's
        // bug (JSON-RPC -32602), never a list call. Reads live only in
        // `open_app {include: ["secrets"]}`.
        let schema = serde_json::to_value(schemars::schema_for!(SetSecretInput)).unwrap();
        let names: Vec<&str> = schema
            .pointer("/required")
            .and_then(serde_json::Value::as_array)
            .map(|items| items.iter().filter_map(serde_json::Value::as_str).collect())
            .unwrap_or_default();
        assert!(names.contains(&"key"), "key must be required: {names:?}");
        assert!(names.contains(&"app"), "app must be required: {names:?}");
        assert!(
            names.contains(&"value"),
            "value must be required: {names:?}"
        );
        // Required but nullable: a string sets, an explicit null unsets.
        assert_eq!(
            schema.pointer("/properties/value/type"),
            Some(&serde_json::json!(["string", "null"])),
            "value must be a nullable string: {}",
            schema.pointer("/properties/value").unwrap()
        );
    }
}
