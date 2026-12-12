//! The deploy and runtime tools: `deploy_status {log?}`, `app_logs`,
//! `app_errors`, `triage_error`.

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{json, Value};

use super::{await_row, deploy_by, latest_deploy, ok, ok_untrusted, visible_app, Ctx};
use crate::mcp::error::ToolError;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DeployStatusInput {
    /// The app slug.
    pub app: String,
    /// A deploy id (default: the latest deploy).
    pub deploy_id: Option<String>,
    /// Wait for a terminal state (default false).
    pub wait: Option<bool>,
    /// Look at preview runs instead of live ones (default false).
    pub preview: Option<bool>,
    /// Also return the build log (untrusted: the log may hold visitor
    /// text).
    pub log: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AppLogsInput {
    /// The app slug.
    pub app: String,
    /// Most recent lines to return (default 100, max 500).
    pub limit: Option<u64>,
    /// Only lines after this sequence number (exclusive); pass back next_since to poll.
    pub since: Option<u64>,
}

/// The `deploy_status` branch for Noite apps: attempt ids resolve on their
/// own (the `preview` flag only scopes native rows), and a missing id
/// serves the latest deployment plus the recent five — the same keys as
/// the native answer.
async fn noite_deploy_status(
    ctx: &Ctx<'_>,
    app: &crate::apps::App,
    backend: &crate::platform::Backend,
    noite: &crate::platform::NoitePlatform,
    project: &crate::platform::ProjectRef,
    input: &DeployStatusInput,
) -> Result<Value, ToolError> {
    use super::MCP_READ_LABEL;
    let wait = input.wait.unwrap_or(false);
    let preview = input.preview.unwrap_or(false);
    if let Some(deploy_id) = input.deploy_id.as_deref() {
        let info = match noite.deployment(project, deploy_id, MCP_READ_LABEL).await {
            Ok(info) => info,
            Err(err) if err.is_not_found() => {
                return Err(ToolError::not_found(format!("no deploy {deploy_id:?}")));
            }
            Err(err) => return Err(super::platform_err(err)),
        };
        // A deploy id resolves on its own; the surface flag still decides
        // which history the caller asked for, exactly like the native
        // `deploy_by(..., kind)` check.
        match noite
            .deployment_source_ref(project, deploy_id, MCP_READ_LABEL)
            .await
        {
            Ok(Some(source_ref)) if (source_ref != "production") != preview => {
                return Err(ToolError::not_found(format!(
                    "no {} deploy {deploy_id:?}",
                    if preview { "preview" } else { "live" }
                )));
            }
            Ok(_) => {}
            Err(err) => return Err(super::platform_err(err)),
        }
        return noite_deploy_answer(
            ctx,
            app,
            backend,
            noite,
            project,
            info,
            wait,
            input.log.unwrap_or(false),
        )
        .await;
    }
    // No id: the latest deployment on the requested surface, waiting for
    // the first one to appear when `wait` holds — the same shape
    // `await_row` answers natively.
    let deadline = tokio::time::Instant::now() + ctx.state.tool_wait;
    let latest = loop {
        let latest = noite
            .latest_deployment_for(project, preview, MCP_READ_LABEL)
            .await
            .map_err(super::platform_err)?;
        match latest {
            Some(info) if crate::platform::is_terminal_deploy_status(&info.status) || !wait => {
                break Some(info);
            }
            Some(info) => {
                if tokio::time::Instant::now() >= deadline {
                    break Some(info);
                }
            }
            None => {
                if !wait || tokio::time::Instant::now() >= deadline {
                    break None;
                }
            }
        }
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    };
    let Some(info) = latest else {
        return Ok(json!({
            "status": "building",
            "next": "call deploy_status with wait: true",
        }));
    };
    let mut deploy = noite_deploy_answer(
        ctx,
        app,
        backend,
        noite,
        project,
        info,
        wait,
        input.log.unwrap_or(false),
    )
    .await?;
    // The recent five ride with the no-id answer, like the native branch,
    // and they come from the same surface the question named.
    let recent = noite
        .deployments_for(project, input.preview.unwrap_or(false), 5, MCP_READ_LABEL)
        .await
        .map_err(super::platform_err)?;
    let recent_json = json!(recent
        .iter()
        .map(|info| json!({
            "deploy_id": info.deploy_id,
            "sha": info.sha,
            "status": info.status,
        }))
        .collect::<Vec<_>>());
    if let Some(structured) = deploy.get_mut("structuredContent") {
        structured["recent"] = recent_json;
    } else {
        deploy["recent"] = recent_json;
    }
    Ok(deploy)
}

/// One Noite deployment in the `deploy_json` keys: full detail at a
/// terminal state, `{status, deploy_id, sha, next}` while it is still
/// running. The `log` branch merges the full build log behind the §8.4
/// notice, like the native branch.
#[allow(clippy::too_many_arguments)]
async fn noite_deploy_answer(
    ctx: &Ctx<'_>,
    app: &crate::apps::App,
    backend: &crate::platform::Backend,
    noite: &crate::platform::NoitePlatform,
    project: &crate::platform::ProjectRef,
    info: crate::platform::DeploymentInfo,
    wait: bool,
    log: bool,
) -> Result<Value, ToolError> {
    use super::MCP_READ_LABEL;
    let info = if wait && !crate::platform::is_terminal_deploy_status(&info.status) {
        super::poll_noite_deploy(
            noite,
            project,
            &info.deploy_id,
            ctx.state.tool_wait,
            MCP_READ_LABEL,
        )
        .await?
    } else {
        info
    };
    if !crate::platform::is_terminal_deploy_status(&info.status) {
        return Ok(json!({
            "status": info.status,
            "deploy_id": info.deploy_id,
            "sha": info.sha,
            "next": "call deploy_status with wait: true",
        }));
    }
    let mut deploy = super::noite_deploy_value(Some(ctx.state.app_url(&app.slug)), &info, None, 0);
    if info.status == "failed" || log {
        let body = backend
            .deployment_log(&info.deploy_id, false, MCP_READ_LABEL)
            .await
            .map_err(super::platform_err)?;
        if info.status == "failed" {
            deploy["log_tail"] = json!(super::tail_8k(&body));
            let diagnostics = super::diagnostics::parse_diagnostics(&body);
            deploy["diagnostics"] = json!(diagnostics.iter().map(|d| d.json()).collect::<Vec<_>>());
        }
        if log {
            deploy["log"] = json!(body);
        }
    }
    if log {
        let status = deploy["status"].as_str().unwrap_or("").to_string();
        let log_text = deploy["log"].as_str().unwrap_or("");
        return Ok(super::ok_untrusted(
            format!("Deploy is {status}."),
            if log_text.is_empty() {
                "(empty log)".to_string()
            } else {
                log_text.to_string()
            },
            deploy,
        ));
    }
    Ok(super::ok_deploy(
        format!("Deploy is {}.", deploy["status"].as_str().unwrap_or("")),
        &deploy.clone(),
        deploy,
    ))
}

pub async fn deploy_status(input: DeployStatusInput, ctx: &Ctx<'_>) -> Result<Value, ToolError> {
    let (app, _) = visible_app(ctx, &input.app).await?;
    let kind = kind_for(input.preview);
    let backend = super::backend_for(ctx, &app)?;
    if let crate::platform::Backend::Noite(noite, project) = &backend {
        return noite_deploy_status(ctx, &app, &backend, noite, project, &input).await;
    }
    if let Some(deploy_id) = input.deploy_id.as_deref() {
        if deploy_by(&ctx.state.pool, &app.id, Some(deploy_id), kind)
            .await?
            .is_none()
        {
            return Err(ToolError::not_found(format!("no deploy {deploy_id:?}")));
        }
    }
    let deploy = await_row(
        ctx.state,
        &app,
        input.deploy_id.as_deref(),
        input.wait.unwrap_or(false),
        kind,
    )
    .await?;
    let status = deploy["status"].as_str().unwrap_or("").to_string();
    if input.log.unwrap_or(false) {
        return deploy_status_with_log(ctx, &app, &deploy, &status, kind).await;
    }
    Ok(super::ok_deploy(
        format!("Deploy is {status}."),
        &deploy.clone(),
        deploy,
    ))
}

/// The `log` branch: the resolved deploy plus its full build log. The log
/// may hold visitor text, so the answer rides behind the §8.4 notice.
async fn deploy_status_with_log(
    ctx: &Ctx<'_>,
    app: &crate::apps::App,
    deploy: &Value,
    status: &str,
    kind: crate::deploy::DeployKind,
) -> Result<Value, ToolError> {
    let deploy_id = deploy["deploy_id"].as_str();
    let row = deploy_by(&ctx.state.pool, &app.id, deploy_id, kind).await?;
    let Some(row) = row else {
        return Err(ToolError::not_found("no deploys for this app yet"));
    };
    let log = row.log_tail.unwrap_or_default();
    let mut merged = deploy.clone();
    merged["log"] = json!(log);
    Ok(ok_untrusted(
        format!("Deploy is {status}."),
        if log.is_empty() {
            "(empty log)".to_string()
        } else {
            log.clone()
        },
        merged,
    ))
}

/// Live or preview runs, from the tool input flag.
fn kind_for(preview: Option<bool>) -> crate::deploy::DeployKind {
    if preview.unwrap_or(false) {
        crate::deploy::DeployKind::Preview
    } else {
        crate::deploy::DeployKind::Main
    }
}

/// Lines from the persisted `app_log` merged with the fleet's live ring on
/// one `seq` cursor: the newest `limit` tail, or — when `since` is set —
/// the OLDEST `limit` after that sequence number, so the next poll from the
/// last returned seq continues without a gap. Persisted lines survive sleep
/// and restart; the ring covers what the sweep has not flushed yet.
/// Shared by the MCP `app_logs` tool and the console logs endpoint.
pub async fn log_lines(
    pool: &sqlx::SqlitePool,
    fleets: &crate::fleet::manager::FleetManager,
    app_id: &str,
    slug: &str,
    since: Option<u64>,
    limit: usize,
) -> Vec<Value> {
    crate::observe::logs::read_merged(pool, fleets, app_id, slug, since, limit).await
}

pub async fn app_logs(input: AppLogsInput, ctx: &Ctx<'_>) -> Result<Value, ToolError> {
    let (app, _) = visible_app(ctx, &input.app).await?;
    let limit = input.limit.unwrap_or(100).clamp(1, 500) as usize;
    // Hosted apps read Noite's journal, never the local native tables: a
    // Noite failure is a tool error, not a silent stale read.
    let lines: Vec<Value> = if let Some(backend) =
        crate::platform::data::backend(ctx.state, &app).map_err(super::platform_err)?
    {
        let cursor = match input.since {
            Some(seq) => crate::observe::logs::LogCursor::Since(seq),
            None => crate::observe::logs::LogCursor::Tail,
        };
        crate::platform::observe::log_entries(
            &backend,
            &crate::observe::logs::LogFilter::default(),
            cursor,
            limit,
            super::MCP_READ_LABEL,
        )
        .await
        .map_err(super::platform_err)?
        .iter()
        .map(|l| json!({"seq": l.seq, "ts": l.ts, "stream": l.stream, "line": l.line}))
        .collect()
    } else {
        log_lines(
            &ctx.state.pool,
            &ctx.state.fleets,
            &app.id,
            &app.slug,
            input.since,
            limit,
        )
        .await
    };
    let next_since = lines.last().and_then(|l| l["seq"].as_u64());
    let data = lines
        .iter()
        .map(|l| l["line"].as_str().unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n");
    Ok(ok_untrusted(
        format!("{} log line(s).", lines.len()),
        if data.is_empty() {
            "(no lines)".to_string()
        } else {
            data
        },
        json!({"lines": lines, "next_since": next_since}),
    ))
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AppErrorsInput {
    /// The app slug.
    pub app: String,
    /// Only issues with this status (`open`, `resolved` or `ignored`);
    /// unset returns every status.
    pub status: Option<String>,
    /// Only issues from this capture source (`server` or `browser`);
    /// unset returns every source.
    pub source: Option<String>,
}

/// The app's grouped runtime errors, newest first: `ERROR` lines and
/// uncaught-exception stacks from the fleet log stream, grouped by
/// fingerprint, plus the page beacon's browser-captured issues (`source`
/// tells them apart) and the proxy 5xx count over the trailing hour.
/// Untrusted like `app_logs`:
/// messages and frames can hold app or visitor text.
pub async fn app_errors(input: AppErrorsInput, ctx: &Ctx<'_>) -> Result<Value, ToolError> {
    let (app, _) = visible_app(ctx, &input.app).await?;
    if let Some(status) = input.status.as_deref() {
        if !matches!(status, "open" | "resolved" | "ignored") {
            return Err(ToolError::invalid_argument(format!(
                "unknown status {status:?}: expected open, resolved or ignored"
            )));
        }
    }
    if let Some(source) = input.source.as_deref() {
        if !matches!(source, "server" | "browser") {
            return Err(ToolError::invalid_argument(format!(
                "unknown source {source:?}: expected server or browser"
            )));
        }
    }
    let (found, s5xx, last_deploy_sha) = if let Some(backend) =
        crate::platform::data::backend(ctx.state, &app).map_err(super::platform_err)?
    {
        let (page, deploy) = tokio::try_join!(
            crate::platform::observe::overview(
                &backend,
                input.status.as_deref(),
                input.source.as_deref(),
                super::MCP_READ_LABEL
            ),
            backend
                .0
                .latest_deployment_for(&backend.1, false, super::MCP_READ_LABEL),
        )
        .map_err(super::platform_err)?;
        let (found, s5xx) = page.into_issues();
        (found, s5xx, deploy.map(|info| info.sha))
    } else {
        let found = crate::observe::logs::issues(
            &ctx.state.pool,
            &app.id,
            input.status.as_deref(),
            input.source.as_deref(),
        )
        .await
        .map_err(super::internal)?;
        let s5xx =
            crate::observe::logs::s5xx_last_hour(&ctx.state.pool, &app.id, crate::apps::now_ms())
                .await
                .map_err(super::internal)?;
        let sha = latest_deploy(&ctx.state.pool, &app.id)
            .await
            .map_err(super::internal)?
            .map(|row| row.sha);
        (found, s5xx, sha)
    };
    let items: Vec<Value> = found
        .iter()
        .map(|issue| {
            json!({
                "fingerprint": issue.fingerprint,
                "message": issue.message,
                "frame": issue.frame,
                "count": issue.count,
                "first_seen": issue.first_seen,
                "last_seen": issue.last_seen,
                "status": issue.status,
                "source": issue.source,
                "last_deploy_sha": last_deploy_sha,
            })
        })
        .collect();
    let data = items
        .iter()
        .map(|item| {
            format!(
                "{} (x{}, {})",
                item["message"].as_str().unwrap_or(""),
                item["count"].as_i64().unwrap_or(0),
                item["status"].as_str().unwrap_or(""),
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    Ok(ok_untrusted(
        format!(
            "{} error issue(s), {} proxy 5xx in the last hour.",
            items.len(),
            s5xx
        ),
        if data.is_empty() {
            "(no issues)".to_string()
        } else {
            data
        },
        json!({"issues": items, "s5xx_last_hour": s5xx}),
    ))
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TriageErrorInput {
    /// The app slug.
    pub app: String,
    /// The issue fingerprint from `app_errors`.
    pub fingerprint: String,
    /// The new status: `open` reopens a resolved or ignored issue as a
    /// fresh triage; `resolved` leaves the open list (a recurrence
    /// reopens it as a regression); `ignored` keeps counting but stays
    /// out of the open list and never reopens automatically.
    pub status: String,
}

/// Move one grouped error issue to a new status. Shared with the console
/// triage buttons: the same [`crate::platform::observe::triage`] operation
/// updates issues on the owning platform. Collaborators may triage:
/// spec §7.4 keeps
/// owner-only for membership, visibility, secrets and destructive actions,
/// while collaborators already make operational writes (`commit`,
/// `rollback`) — triage is in that second class. The answer carries no
/// message or frame text, so the tool stays trusted (`Hints::ADDITIVE`):
/// read the issue through `app_errors` instead.
pub(crate) async fn set_issue_status(
    ctx: &Ctx<'_>,
    app_slug: &str,
    fingerprint: &str,
    status: &'static str,
) -> Result<Value, ToolError> {
    let (app, _) = visible_app(ctx, app_slug).await?;
    if fingerprint.is_empty() || fingerprint.len() > 64 {
        return Err(ToolError::invalid_argument(format!(
            "bad fingerprint {fingerprint:?}: expected the app_errors fingerprint"
        )));
    }
    let updated = crate::platform::observe::triage(
        ctx.state,
        &app,
        &[fingerprint],
        status,
        "mcp:triage_error",
    )
    .await
    .map_err(super::platform_err)?;
    if updated == 0 {
        return Err(ToolError::not_found(format!(
            "no such error {fingerprint:?}"
        )));
    }
    Ok(ok(
        format!("error {status}: {fingerprint}"),
        json!({"fingerprint": fingerprint, "status": status}),
    ))
}

/// Move one grouped error issue to `open`, `resolved` or `ignored`.
pub async fn triage_error(input: TriageErrorInput, ctx: &Ctx<'_>) -> Result<Value, ToolError> {
    match input.status.as_str() {
        "open" | "resolved" | "ignored" => {
            set_issue_status(
                ctx,
                &input.app,
                &input.fingerprint,
                status_of(&input.status),
            )
            .await
        }
        other => Err(ToolError::invalid_argument(format!(
            "unknown status {other:?}: expected open, resolved or ignored"
        ))),
    }
}

/// The `&'static str` the domain function takes for a validated status.
fn status_of(status: &str) -> &'static str {
    match status {
        "open" => "open",
        "resolved" => "resolved",
        _ => "ignored",
    }
}
