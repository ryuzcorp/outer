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

use super::{internal, ok, owner_app, Ctx};
use crate::mcp::error::ToolError;
use crate::secrets;

#[derive(Deserialize, JsonSchema)]
pub struct SetSecretInput {
    /// The app slug.
    pub app: String,
    /// Worker-env name: uppercase letters, digits and `_`, at most 64
    /// characters; platform-reserved names refused.
    pub key: String,
    /// The secret value (at most 4 KiB). Encrypted at rest, never shown
    /// again. Null unsets the key.
    #[serde(default)]
    pub value: Option<String>,
}

/// Never formats the value: tool inputs can land in logs and error reports.
impl std::fmt::Debug for SetSecretInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SetSecretInput")
            .field("app", &self.app)
            .field("key", &self.key)
            .field("value", &self.value.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// The secrets list output for the `open_app` secrets include: names and
/// set times, never values.
pub(crate) async fn list_data(ctx: &Ctx<'_>, app: &crate::apps::App) -> Result<Value, ToolError> {
    let metas = secrets::list(&ctx.state.pool, &app.id)
        .await
        .map_err(internal)?;
    let out: Vec<Value> = metas
        .iter()
        .map(|m| json!({"name": m.name, "updated_at": m.updated_at}))
        .collect();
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
    let blob = secrets::encrypt(&ctx.state.secrets_key, &app.id, key, value.as_bytes());
    let capped = secrets::set(&ctx.state.pool, &app.id, key, &blob, crate::apps::now_ms())
        .await
        .map_err(internal)?;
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
    let removed = secrets::unset(&ctx.state.pool, &app.id, key)
        .await
        .map_err(internal)?;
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
    match input.value.as_deref() {
        Some(value) => set_one(ctx, &app, &input.key, value).await,
        None => unset_one(ctx, &app, &input.key).await,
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
            value: Some("super-secret-value".to_string()),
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
    }
}
