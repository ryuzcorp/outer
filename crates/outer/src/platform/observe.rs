//! Console and MCP operations on the app's production telemetry.

use super::{data, noite, NoitePlatform, Platform, PlatformError};
use crate::{apps::App, mcp::McpState};

#[derive(serde::Serialize)]
struct Triage<'a> {
    fingerprints: &'a [&'a str],
    status: &'a str,
}

#[derive(serde::Deserialize)]
struct TriageResult {
    updated: u64,
}

/// One selection, one write. Never replay a partial or unconfirmed update
/// against local history: hosted fingerprints belong to Noite alone.
pub(crate) async fn triage(
    state: &McpState,
    app: &App,
    fingerprints: &[&str],
    status: &str,
    label: &str,
) -> Result<u64, PlatformError> {
    let Some((client, project)) = data::backend(state, app)? else {
        return crate::observe::logs::set_status(
            &state.pool,
            &app.id,
            fingerprints,
            status,
            crate::apps::now_ms(),
        )
        .await
        .map_err(PlatformError::Internal);
    };
    let id = NoitePlatform::hosted_id(&project)?;
    let grant = client
        .mint_grant(&project, &["project:deploy"], label)
        .await?;
    let response = client
        .http()
        .patch(format!("{}/v2/projects/{id}/errors", client.api_base()))
        .bearer_auth(&grant.bearer)
        .header("idempotency-key", data::idempotency_key(label))
        .json(&Triage {
            fingerprints,
            status,
        })
        .send()
        .await
        .map_err(|error| PlatformError::Transport(error.without_url().to_string()))?;
    let bytes = data::read_bounded(noite::check_ok(response).await?, 1024, "triage result").await?;
    let result: TriageResult = serde_json::from_slice(&bytes)
        .map_err(|_| PlatformError::Transport("invalid triage result".into()))?;
    Ok(result.updated)
}
