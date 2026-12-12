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

async fn read_path<T: serde::de::DeserializeOwned>(
    (client, project): &data::NoiteBackend,
    path: &str,
    label: &str,
    what: &str,
) -> Result<T, PlatformError> {
    let id = NoitePlatform::hosted_id(project)?;
    let grant = client.mint_grant(project, &["project:read"], label).await?;
    let response = client
        .http()
        .get(format!("{}/v2/projects/{id}/{path}", client.api_base()))
        .bearer_auth(&grant.bearer)
        .send()
        .await
        .map_err(|error| PlatformError::Transport(error.without_url().to_string()))?;
    let bytes = data::read_bounded(noite::check_ok(response).await?, 8 * 1024 * 1024, what).await?;
    serde_json::from_slice(&bytes).map_err(|_| PlatformError::Transport(format!("invalid {what}")))
}

async fn read<T: serde::de::DeserializeOwned>(
    backend: &data::NoiteBackend,
    suffix: &str,
    label: &str,
) -> Result<T, PlatformError> {
    read_path(backend, &format!("errors{suffix}"), label, "error history").await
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

/// One fleet journal line as Noite's `/logs/entries` serves it
/// (`GET /v2/projects/{id}/logs/entries`): the `tsUs` capture stamp and
/// the raw `body`; the level is a query filter there, never a field.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HostedLogEntry {
    seq: i64,
    ts_us: i64,
    stream: String,
    body: String,
}

impl HostedLogEntry {
    fn into_line(self) -> crate::observe::logs::LogLine {
        crate::observe::logs::LogLine {
            seq: self.seq.max(0) as u64,
            // Native storage and the MCP shape carry unix seconds;
            // `LogLine::to_json` widens back to ms for the console.
            ts: self.ts_us / 1_000_000,
            stream: self.stream,
            line: self.body,
            fingerprint: None,
            mapped: None,
        }
    }
}

/// One page of a hosted app's journal through the same filter/cursor
/// contract the native reader serves: `sinceSeq` forward from a cursor,
/// `beforeSeq` (or no cursor) the newest `limit` lines back, returned
/// oldest first either way.
pub(crate) async fn log_entries(
    backend: &data::NoiteBackend,
    filter: &crate::observe::logs::LogFilter,
    cursor: crate::observe::logs::LogCursor,
    limit: usize,
    label: &str,
) -> Result<Vec<crate::observe::logs::LogLine>, PlatformError> {
    use crate::observe::logs::LogCursor;
    let suffix = {
        let mut query = url::form_urlencoded::Serializer::for_suffix(String::from("?"), 1);
        match cursor {
            LogCursor::Since(seq) => {
                query.append_pair("sinceSeq", &seq.to_string());
            }
            LogCursor::Before(seq) => {
                query.append_pair("beforeSeq", &seq.to_string());
            }
            LogCursor::Tail => {}
        }
        if let Some(q) = &filter.q {
            query.append_pair("q", q);
        }
        if let Some(stream) = &filter.stream {
            query.append_pair("stream", stream);
        }
        if let Some(level) = &filter.level {
            query.append_pair("level", level);
        }
        if let Some(from) = filter.from {
            query.append_pair("fromMs", &from.to_string());
        }
        if let Some(to) = filter.to {
            query.append_pair("toMs", &to.to_string());
        }
        query.append_pair("limit", &limit.clamp(1, 500).to_string());
        query.finish()
    };
    let entries: Vec<HostedLogEntry> = read_path(
        backend,
        &format!("logs/entries{suffix}"),
        label,
        "log entries",
    )
    .await?;
    Ok(entries.into_iter().map(HostedLogEntry::into_line).collect())
}

/// Noite's `metrics/summary` wire shape (`camelCase`); converted field by
/// field into Outer's native [`crate::observe::metrics::Summary`] so both
/// surfaces keep serving byte-identical JSON.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HostedSummary {
    requests: i64,
    visitors: i64,
    s4xx: i64,
    s5xx: i64,
    p50_ms: u64,
    p95_ms: u64,
    #[serde(default)]
    buckets: Vec<HostedHourBucket>,
    top_paths: Vec<HostedPathStat>,
    traffic: HostedTrafficSummary,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HostedHourBucket {
    hour: i64,
    requests: i64,
    s4xx: i64,
    s5xx: i64,
}

#[derive(Deserialize)]
struct HostedPathStat {
    path: String,
    requests: i64,
    s5xx: i64,
}

#[derive(Deserialize)]
struct HostedTrafficEntry {
    key: String,
    pageviews: i64,
    visitors: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HostedTrafficTop {
    #[serde(default)]
    page: Vec<HostedTrafficEntry>,
    #[serde(default)]
    referrer: Vec<HostedTrafficEntry>,
    utm_source: Vec<HostedTrafficEntry>,
    #[serde(default)]
    country: Vec<HostedTrafficEntry>,
    #[serde(default)]
    device: Vec<HostedTrafficEntry>,
    #[serde(default)]
    browser: Vec<HostedTrafficEntry>,
}

#[derive(Deserialize)]
struct HostedTrafficSummary {
    pageviews: i64,
    visitors: i64,
    top: HostedTrafficTop,
}

fn traffic_entries(entries: Vec<HostedTrafficEntry>) -> Vec<crate::observe::metrics::TrafficEntry> {
    entries
        .into_iter()
        .map(|e| crate::observe::metrics::TrafficEntry {
            key: e.key,
            pageviews: e.pageviews,
            visitors: e.visitors,
        })
        .collect()
}

impl HostedSummary {
    fn into_summary(self) -> crate::observe::metrics::Summary {
        crate::observe::metrics::Summary {
            requests: self.requests,
            visitors: self.visitors,
            s4xx: self.s4xx,
            s5xx: self.s5xx,
            p50_ms: self.p50_ms,
            p95_ms: self.p95_ms,
            buckets: self
                .buckets
                .into_iter()
                .map(|b| crate::observe::metrics::HourBucket {
                    hour: b.hour,
                    requests: b.requests,
                    s4xx: b.s4xx,
                    s5xx: b.s5xx,
                })
                .collect(),
            top_paths: self
                .top_paths
                .into_iter()
                .map(|p| crate::observe::metrics::PathStat {
                    path: p.path,
                    requests: p.requests,
                    s5xx: p.s5xx,
                })
                .collect(),
            traffic: crate::observe::metrics::TrafficSummary {
                pageviews: self.traffic.pageviews,
                visitors: self.traffic.visitors,
                top: crate::observe::metrics::TrafficTop {
                    page: traffic_entries(self.traffic.top.page),
                    referrer: traffic_entries(self.traffic.top.referrer),
                    utm_source: traffic_entries(self.traffic.top.utm_source),
                    country: traffic_entries(self.traffic.top.country),
                    device: traffic_entries(self.traffic.top.device),
                    browser: traffic_entries(self.traffic.top.browser),
                },
            },
        }
    }
}

/// The hosted metrics window (`hours` already validated by the caller to
/// 24, 168 or 720), shaped exactly like the native summary.
pub(crate) async fn metrics_summary(
    backend: &data::NoiteBackend,
    hours: i64,
    label: &str,
) -> Result<crate::observe::metrics::Summary, PlatformError> {
    let summary: HostedSummary = read_path(
        backend,
        &format!("metrics/summary?hours={hours}"),
        label,
        "metrics summary",
    )
    .await?;
    Ok(summary.into_summary())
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

    #[test]
    fn hosted_summary_and_entry_map_to_the_native_shapes() {
        let entry: HostedLogEntry = serde_json::from_value(json!({
            "seq": 12, "tsUs": 1700000000123456i64, "stream": "stderr", "body": "ERROR boom"
        }))
        .unwrap();
        let line = entry.into_line();
        assert_eq!(line.seq, 12);
        assert_eq!(line.ts, 1700000000);
        assert_eq!(line.line, "ERROR boom");
        assert_eq!(line.to_json()["ts"], 1700000000000i64);

        let summary = serde_json::from_value::<HostedSummary>(json!({
            "requests": 120, "visitors": 30, "s4xx": 5, "s5xx": 6,
            "p50Ms": 42, "p95Ms": 180,
            "buckets": [{"hour": 1700000000000i64, "requests": 120, "s4xx": 5, "s5xx": 6}],
            "topPaths": [{"path": "/", "requests": 100, "s5xx": 6}],
            "traffic": {"pageviews": 90, "visitors": 25, "top": {
                "page": [{"key": "/", "pageviews": 50, "visitors": 10}],
                "referrer": [], "utmSource": [{"key": "news", "pageviews": 3, "visitors": 2}],
                "country": [], "device": [], "browser": []
            }}
        }))
        .unwrap()
        .into_summary();
        let value = serde_json::to_value(&summary).unwrap();
        assert_eq!(value["p50_ms"], 42);
        assert_eq!(value["p95_ms"], 180);
        assert_eq!(value["top_paths"][0]["s5xx"], 6);
        assert_eq!(value["traffic"]["top"]["utm_source"][0]["key"], "news");
        assert_eq!(value["traffic"]["top"]["page"][0]["pageviews"], 50);
    }
}
