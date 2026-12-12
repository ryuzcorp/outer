//! Console and MCP operations on the app's production telemetry.

use super::{data, noite, NoitePlatform, Platform, PlatformError};
use crate::{apps::App, mcp::McpState};
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HostedIssue {
    fingerprint: String,
    message: String,
    culprit: String,
    source: String,
    count: i64,
    first_seen_us: i64,
    last_seen_us: i64,
    status: String,
    regressed: bool,
    status_at_us: Option<i64>,
}

impl HostedIssue {
    fn into_issue(self) -> crate::observe::logs::Issue {
        // On regression Noite's status stamp is the new occurrence, not
        // the prior resolution. Don't present it as a resolution date.
        let resolved_at = self
            .status_at_us
            .filter(|_| self.status != "open")
            .map(|us| us / 1000);
        crate::observe::logs::Issue {
            fingerprint: self.fingerprint,
            message: self.message,
            frame: (!self.culprit.is_empty()).then_some(self.culprit),
            count: self.count,
            first_seen: self.first_seen_us / 1000,
            last_seen: self.last_seen_us / 1000,
            status: self.status,
            source: if self.source == "browser" {
                self.source
            } else {
                "server".into()
            },
            resolved_at,
        }
    }

    fn console(self, mapped_frame: Option<&str>) -> Value {
        let regressed = self.regressed;
        let issue = self.into_issue();
        json!({
            "fingerprint": issue.fingerprint, "message": issue.message, "frame": issue.frame,
            "mapped_frame": mapped_frame, "count": issue.count, "first_seen": issue.first_seen,
            "last_seen": issue.last_seen, "status": issue.status, "resolved_at": issue.resolved_at,
            "source": issue.source, "regressed": regressed,
        })
    }
}

#[derive(Deserialize, serde::Serialize)]
struct Counts {
    open: i64,
    resolved: i64,
    ignored: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Overview {
    issues: Vec<HostedIssue>,
    counts: Counts,
    total_counts: Option<Counts>,
    s5xx_last_hour: i64,
}

impl Overview {
    pub(crate) fn console(self) -> Value {
        json!({
            "issues": self.issues.into_iter().map(|issue| issue.console(None)).collect::<Vec<_>>(),
            "counts": self.total_counts.unwrap_or(self.counts),
            "s5xx_last_hour": self.s5xx_last_hour,
        })
    }

    pub(crate) fn into_issues(self) -> (Vec<crate::observe::logs::Issue>, i64) {
        (
            self.issues
                .into_iter()
                .map(HostedIssue::into_issue)
                .collect(),
            self.s5xx_last_hour,
        )
    }
}

async fn read<T: serde::de::DeserializeOwned>(
    (client, project): &data::NoiteBackend,
    suffix: &str,
    label: &str,
) -> Result<T, PlatformError> {
    let id = NoitePlatform::hosted_id(project)?;
    let grant = client.mint_grant(project, &["project:read"], label).await?;
    let response = client
        .http()
        .get(format!(
            "{}/v2/projects/{id}/errors{suffix}",
            client.api_base()
        ))
        .bearer_auth(&grant.bearer)
        .send()
        .await
        .map_err(|error| PlatformError::Transport(error.without_url().to_string()))?;
    let bytes = data::read_bounded(
        noite::check_ok(response).await?,
        8 * 1024 * 1024,
        "error history",
    )
    .await?;
    serde_json::from_slice(&bytes)
        .map_err(|_| PlatformError::Transport("invalid error history".into()))
}

pub(crate) async fn overview(
    backend: &data::NoiteBackend,
    status: Option<&str>,
    source: Option<&str>,
    label: &str,
) -> Result<Overview, PlatformError> {
    let suffix = {
        let mut query = url::form_urlencoded::Serializer::for_suffix(String::from("?"), 1);
        query.append_pair("status", status.unwrap_or("all"));
        if let Some(source) = source {
            query.append_pair("source", source);
        }
        query.finish()
    };
    let mut page: Overview = read(backend, &suffix, label).await?;
    page.issues.truncate(crate::observe::logs::MAX_ISSUES);
    Ok(page)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Detail {
    issue: Series,
    events: Vec<Event>,
    hourly_start_ms: i64,
}

#[derive(Deserialize)]
struct Series {
    #[serde(flatten)]
    issue: HostedIssue,
    hourly: [i64; 24],
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Event {
    ts_us: i64,
    logs: Vec<String>,
    frames: Vec<Frame>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Frame {
    function: String,
    location: String,
    in_app: bool,
    mapped_location: Option<String>,
    mapped_function: Option<String>,
}

impl Detail {
    fn console(self) -> Value {
        let sparkline = self.issue.hourly.into_iter().enumerate().map(|(i, count)| {
            json!({"start": self.hourly_start_ms.saturating_add(i as i64 * 3_600_000), "count": count})
        }).collect::<Vec<_>>();
        let mut recent = Vec::new();
        let mut mapped_frame = None;
        if let Some(event) = self.events.first() {
            // These are display ordinals inside one occurrence, never log-tail
            // cursors. Noite retains the trace, not individual stream timestamps.
            let mut push = |line: &str, mapped: Option<&str>| {
                recent.push(json!({"seq": recent.len(), "ts": event.ts_us / 1000,
                    "stream": "event", "line": line, "mapped": mapped,
                    "fingerprint": self.issue.issue.fingerprint}));
            };
            let log_limit = 30usize.saturating_sub(event.frames.len());
            for line in event
                .logs
                .iter()
                .skip(event.logs.len().saturating_sub(log_limit))
            {
                push(line, None);
            }
            let mut first_in_app = true;
            for frame in event.frames.iter().take(30) {
                let raw = format!("at {} ({})", frame.function, frame.location);
                let mapped = frame.mapped_location.as_ref().map(|loc| {
                    format!(
                        "at {} ({loc})",
                        frame.mapped_function.as_ref().unwrap_or(&frame.function)
                    )
                });
                push(&raw, mapped.as_deref());
                if frame.in_app && first_in_app {
                    mapped_frame = mapped;
                    first_in_app = false;
                }
            }
        }
        json!({"issue": self.issue.issue.console(mapped_frame.as_deref()), "sparkline": sparkline, "recent": recent})
    }
}

pub(crate) async fn detail(
    backend: &data::NoiteBackend,
    fingerprint: &str,
) -> Result<Value, PlatformError> {
    // Both hash fingerprints and the bounded browser-overflow group are
    // single path segments. Reject dot traversal before URL normalization.
    if !fingerprint
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(PlatformError::Api {
            status: 404,
            message: "unknown issue".into(),
        });
    }
    let detail: Detail = read(backend, &format!("/{fingerprint}"), "console:error_detail").await?;
    Ok(detail.console())
}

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosted_detail_preserves_regression_and_uses_the_occurrences_own_map() {
        let detail: Detail = serde_json::from_value(json!({
            "hourlyStartMs": 3600000,
            "issue": {
                "fingerprint":"fp", "message":"boom", "culprit":"run (bundle.js:2)",
                "count":2, "source":"uncaught", "status":"open", "regressed":true,
                "statusAtUs":7300001, "firstSeenUs":2000001, "lastSeenUs":7300001, "hourly":vec![1;24]
            },
            "events":[{
                "tsUs":7300001, "logs":["before"], "frames":[
                    {"function":"run","location":"bundle.js:2:3","inApp":true,
                    "mappedFunction":"fetch","mappedLocation":"src/main.ts:7:8"}
                ]
            },{"tsUs":2000001,"logs":["stale"],"frames":[]}]
        })).unwrap();
        let page = detail.console();
        assert_eq!(page["issue"]["source"], "server");
        assert_eq!(page["issue"]["regressed"], true);
        assert!(page["issue"]["resolved_at"].is_null());
        assert_eq!(page["issue"]["last_seen"], 7300);
        assert_eq!(page["issue"]["mapped_frame"], "at fetch (src/main.ts:7:8)");
        assert_eq!(page["recent"][0]["line"], "before");
        assert_eq!(page["recent"][1]["mapped"], page["issue"]["mapped_frame"]);
        assert_eq!(page["recent"].as_array().unwrap().len(), 2);
        assert_eq!(page["sparkline"][23]["start"], 86_400_000);
    }
}
