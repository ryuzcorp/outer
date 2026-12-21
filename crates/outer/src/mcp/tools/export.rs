//! The `export_code` tool (spec §7.5): a zip download of the whole app tree
//! at a commit. Available on every plan; owner only: a collaborator's call
//! answers `forbidden` (via [`owner_app`]), and a slug with no role answers
//! `not_found`, exactly like a missing one.

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{json, Value};

use super::{check_rev, ok, owner_app, Ctx};
use crate::mcp::error::ToolError;
use crate::mcp::McpState;
use crate::platform::git::export;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ExportCodeInput {
    /// The app slug.
    pub app: String,
    /// A commit sha (full or short). Defaults to `main`.
    pub sha: Option<String>,
}

/// The zip build, shared by the `export_code` tool and the console
/// `POST /api/console/apps/:slug/export` endpoint (same caps, same
/// messages). Export is available on every plan (owner-only stays): the
/// caller checks the role first; this builds the zip. A plan-lookup failure
/// propagates as `internal`. Hosted apps export through the Noite archives
/// API (which mints `project:read`); the track row below is native
/// bookkeeping and is skipped for them.
pub(crate) async fn export_for_owner(
    state: &McpState,
    app: &crate::apps::App,
    rev: Option<&str>,
    now: chrono::DateTime<chrono::Utc>,
    label: &str,
) -> Result<export::ExportOutcome, ToolError> {
    if let Some(rev) = rev {
        check_rev("sha", rev)?;
    }
    let backend = crate::platform::backend_for(state, app).map_err(super::platform_err)?;
    let _ = now;
    let info = backend.archive(rev, label).await.map_err(|e| match &e {
        crate::platform::PlatformError::Api {
            status: 404,
            message,
            ..
        } if message.contains("no commits yet") => ToolError::not_found(format!(
            "{} has no commits yet; nothing to export",
            app.slug
        )),
        crate::platform::PlatformError::Internal(err)
            if crate::platform::git::local::is_unknown_rev(err) =>
        {
            ToolError::invalid_argument(format!("{rev:?} is not a commit on {}", app.slug))
        }
        _ => super::platform_err(e),
    })?;
    Ok(export::ExportOutcome {
        sha: info.sha,
        key: String::new(),
        bytes: info.size_bytes,
        url: info.url,
        expires_at: info.expires_at,
    })
}

pub async fn export_code(input: ExportCodeInput, ctx: &Ctx<'_>) -> Result<Value, ToolError> {
    let app = owner_app(ctx, &input.app).await?;
    let outcome = export_for_owner(
        ctx.state,
        &app,
        input.sha.as_deref(),
        chrono::Utc::now(),
        super::MCP_EXPORT_LABEL,
    )
    .await?;
    Ok(ok(
        format!(
            "Exported {} at {} ({} bytes, link good for one hour).",
            app.slug,
            &outcome.sha[..7.min(outcome.sha.len())],
            outcome.bytes,
        ),
        json!({
            "url": outcome.url,
            "expires_at": outcome.expires_at,
            "sha": outcome.sha,
            "bytes": outcome.bytes,
        }),
    ))
}
