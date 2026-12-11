//! Reverse proxy: `<slug>.<apps_domain>` → the app's fleet on loopback.
//!
//! A sleeping fleet wakes on its first request; the request then forwards
//! over HTTP/1 with a streaming body, WebSocket upgrades splice both halves,
//! and activity is recorded (throttled) for the sleep sweep.
//! Apps with no successful deploy get a 503 building page instead: a first
//! deploy uploads before its migrations apply, so its code must never be
//! forwarded until the migrate step succeeds.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{ConnectInfo, Request};
use axum::http::{HeaderMap, HeaderName, StatusCode};
use axum::response::{IntoResponse, Response};

use crate::apps;
use crate::auth::limits;
use crate::browser::MAX_LOOK_HTML_BYTES;
use crate::config::CrawlConfig;
use crate::fleet::manager::FleetManager;
use crate::http::badge;
use crate::http::client_ip::{cf_connecting_ip, client_ip};
use crate::look_tokens::{LookTokens, LOOK_HEADER};
use crate::moderation::crawl::{self, EffectDeps};
use crate::moderation::JevClient;
use crate::observe::logs;
use crate::observe::metrics::{
    browser_of, classify_pageview, country_of, device_of, is_bot_ua, is_pageview_status,
    referrer_of, truncate_bytes, utm_source_of, MetricsAgg, PageviewDims, PageviewHeaders,
    RequestRecord, MAX_TRAFFIC_KEY_BYTES,
};
/// other than the platform host.
#[derive(Clone)]
pub struct ProxyState {
    pub pool: sqlx::SqlitePool,
    pub fleets: FleetManager,
    pub apps_domain: String,
    /// Behind the Cloudflare Tunnel: trust the `CF-Connecting-IP` header
    /// Cloudflare attests and report `https`. Otherwise the header is
    /// spoofable and the peer address is used.
    pub behind_tunnel: bool,
    /// Upstream HTTP/1 client: idle pool entries recycled. Per state, never
    /// global, so tests cannot share connections or throttle entries.
    pub client: UpstreamClient,
    /// The centralized edge client (`OUTER_NOITE_EDGE`, direct TCP or the
    /// verified Unix connector). `None` means the edge origin failed to parse
    /// and every noite forward fails closed.
    edge_client: Option<crate::platform::edge_client::EdgeHttpClient>,
    /// Last `touch_request` write per app: `touch_request` writes at most
    /// [`TOUCH_EVERY_MS`] often per app.
    pub last_touch_ms: Arc<Mutex<HashMap<String, i64>>>,
    /// Per-app request metrics (spec §13): owned here, flushed to SQLite by
    /// the sweep task. Cloning shares the same counters, never global.
    pub metrics: MetricsAgg,
    /// Single-use console-capture tokens `look_at_app` mints: only a live
    /// token for the request's own host arms the recorder injection below.
    /// Shared with the MCP state, never global.
    pub look_tokens: LookTokens,
    /// After-live moderation hooks (spec §15.2): the Jev client, crawl
    /// config and effect deps the `/.outer/report` path crawls with.
    /// `None` on localhost dev without the Cloudflare pair and in tests
    /// that only assert the queued row: the report still records, and the
    /// crawl sweep picks the app up within minutes.
    pub crawl_hooks: Option<CrawlHooks>,
    /// Unlock-cookie HMAC key for the access gate (`OUTER_SECRET`-derived,
    /// wired by the integration owner). `None` in tests that never lock an
    /// app: a gated app fails closed without it.
    pub access_key: Option<crate::access::AccessKey>,
    /// Age-confirmation cookie HMAC key (derived from `OUTER_SECRET`, wired
    /// by the integration owner). `None` in tests that never flag an app
    /// adults-only: such an app fails closed at confirm time, like the
    /// access gate without its key.
    pub age_key: Option<crate::age::AgeKey>,
    /// Process-wide Argon2 verify budget (8 permits): `unlock_submit` takes
    /// one before hashing and fails fast with 429 when none is free, so a
    /// burst of unlocks never stacks blocking-pool threads. From state, never
    /// global, so tests scope their own budget.
    pub verify_permits: Arc<tokio::sync::Semaphore>,
    /// Noite edge origin for phase-3 forwarding
    /// (`OUTER_NOITE_EDGE`, loopback HTTP only): a noite-flagged app's live
    /// requests are forwarded here with the app's Host preserved. `None`
    /// fails closed (503), never falling back to a native fleet.
    pub noite_edge: Option<String>,
    /// Live Noite external-ingress proof (`OUTER_NOITE_EDGE` only): the
    /// forward refuses until the edge's owner allowlist, bind, uid and
    /// netns are attested. `None` on native installs and on a noite app
    /// without the edge origin (already 503 above).
    pub edge_ready: Option<std::sync::Arc<crate::platform::ingress::EdgeIngress>>,
    /// Platform domain (`OUTER_DOMAIN`), when it differs from the apps
    /// domain: the second base a Noite flat preview host may use.
    pub platform_domain: String,
    /// Time to wait for the Noite edge's response headers (the body keeps
    /// streaming after). Production 10 s; tests shorten it.
    pub edge_headers_timeout: Duration,
    /// True when Outer itself serves the edge decision socket
    /// (`OUTER_EDGE_AUTH_*`). A visitor-gated noite app is never forwarded
    /// without it: an unarmed hook on Noite would otherwise serve a private
    /// app ungated.
    pub edge_policy: bool,
}
impl ProxyState {
    /// Build the per-state upstream client and the per-state touch-throttle
    /// map alongside the state the integration owner already mounts.
    pub fn new(
        pool: sqlx::SqlitePool,
        fleets: FleetManager,
        apps_domain: String,
        behind_tunnel: bool,
        metrics: MetricsAgg,
    ) -> Self {
        let connector = hyper_util::client::legacy::connect::HttpConnector::new();
        let client =
            hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
                .pool_idle_timeout(Duration::from_secs(90))
                .build(connector);
        Self {
            pool,
            fleets,
            apps_domain: apps_domain.clone(),
            behind_tunnel,
            client,
            edge_client: None,
            last_touch_ms: Arc::new(Mutex::new(HashMap::new())),
            metrics,
            look_tokens: LookTokens::new(),
            crawl_hooks: None,
            access_key: None,
            age_key: None,
            verify_permits: Arc::new(tokio::sync::Semaphore::new(8)),
            noite_edge: None,
            edge_ready: None,
            platform_domain: apps_domain,
            edge_headers_timeout: Duration::from_secs(10),
            edge_policy: false,
        }
    }

    /// Record whether the decision socket is armed for this process.
    pub fn with_edge_policy(mut self, armed: bool) -> Self {
        self.edge_policy = armed;
        self
    }

    /// Shorten the edge header timeout (tests only).
    pub fn with_edge_headers_timeout(mut self, timeout: Duration) -> Self {
        self.edge_headers_timeout = timeout;
        self
    }

    /// Wire the platform domain when it differs from the apps domain (the
    /// integration owner passes `OUTER_DOMAIN`). Tests keep the apps domain.
    pub fn with_platform_domain(mut self, domain: String) -> Self {
        self.platform_domain = domain;
        self
    }

    /// Record the phase-3 Noite edge origin (loopback HTTP origin, already
    /// validated by config). No call site switches an app to it: the app's
    /// own `platform` flag decides, and a noite app without this origin
    /// fails closed with 503. The transport is selected separately by
    /// [`Self::with_edge_client`] or [`Self::with_edge_socket`]; recording
    /// only the origin leaves hosted routes closed.
    pub fn with_noite_edge(mut self, edge: Option<String>) -> Self {
        self.noite_edge = edge;
        self
    }

    /// Select the shared edge transport (main builds one for the proxy, the
    /// crawl and the move probe). Call after [`Self::with_noite_edge`]; this
    /// is the only transport selector for the shared client, and `None`
    /// leaves hosted routes closed.
    pub fn with_edge_client(
        mut self,
        client: Option<crate::platform::edge_client::EdgeHttpClient>,
    ) -> Self {
        self.edge_client = client;
        self
    }

    /// Wire the verified Unix connector (`OUTER_NOITE_EDGE_SOCKET`). Setting
    /// it switches the edge transport for this state: a failed dial is a 502,
    /// never a TCP retry against the configured origin. A socket without a
    /// recorded origin also leaves the transport closed instead of reusing
    /// any previously built client.
    pub fn with_edge_socket(
        mut self,
        socket: Option<crate::platform::edge_client::EdgeSocket>,
    ) -> Self {
        if let Some(socket) = socket {
            self.edge_client = match self.noite_edge.as_deref() {
                Some(base) => {
                    match crate::platform::edge_client::EdgeHttpClient::with_socket(base, socket) {
                        Ok(client) => Some(client),
                        Err(err) => {
                            tracing::error!(error = %err, "edge socket client refused; hosted routes stay closed");
                            None
                        }
                    }
                }
                None => {
                    tracing::error!(
                        "edge socket is set without an edge origin; hosted routes stay closed"
                    );
                    None
                }
            };
        }
        self
    }

    /// Wire the hosted-ingress proof handle (present exactly when the
    /// phase-3 edge origin is configured). A missing or stale proof makes
    /// every noite forward fail closed, so a tenant uid that could reach the
    /// loopback edge can never be trusted with forged forwarding headers.
    pub fn with_edge_ready(
        mut self,
        ready: Option<std::sync::Arc<crate::platform::ingress::EdgeIngress>>,
    ) -> Self {
        self.edge_ready = ready;
        self
    }

    /// Wire the access-gate cookie key (the integration owner derives it
    /// from `OUTER_SECRET` once; tests that lock an app pass
    /// [`crate::access::AccessKey::test_key`]).
    pub fn with_access_key(mut self, key: crate::access::AccessKey) -> Self {
        self.access_key = Some(key);
        self
    }

    /// Wire the age-gate cookie key (the integration owner derives it from
    /// `OUTER_SECRET` once; tests for the age gate pass
    /// [`crate::age::AgeKey::test_key`]).
    pub fn with_age_key(mut self, key: crate::age::AgeKey) -> Self {
        self.age_key = Some(key);
        self
    }

    /// Wire the after-live moderation hooks (the integration owner calls this
    /// once, like [`ProxyState::with_look_tokens`]).
    pub fn with_crawl_hooks(mut self, hooks: CrawlHooks) -> Self {
        self.crawl_hooks = Some(hooks);
        self
    }

    /// Share one console-capture token table with the MCP state (the
    /// integration owner calls this once; tests that need tokens do too).
    pub fn with_look_tokens(mut self, look_tokens: LookTokens) -> Self {
        self.look_tokens = look_tokens;
        self
    }
}

/// What the `/.outer/report` path needs to crawl the reported app right
/// away: the Jev client (or `None` to record heuristic-only), the crawl
/// config and the effect deps. Clone shares the pools and handles.
#[derive(Clone)]
pub struct CrawlHooks {
    pub jev: Option<JevClient>,
    pub cfg: CrawlConfig,
    pub effects: EffectDeps,
    /// Hosted crawl path (`OUTER_CRAWL_HOSTED` + a configured Noite edge).
    /// `None` records the report and leaves the hosted app to the admin
    /// queue instead of scanning a native loopback port that has no fleet.
    pub hosted: Option<crawl::HostedCrawl>,
}

type UpstreamClient =
    hyper_util::client::legacy::Client<hyper_util::client::legacy::connect::HttpConnector, Body>;

/// `touch_request` writes at most this often per app.
const TOUCH_EVERY_MS: i64 = 30_000;
/// Requests whose headers total more than this are refused with 431.
const MAX_HEADER_BYTES: usize = 16 * 1024;

fn text(status: StatusCode, body: &str) -> Response {
    (status, body.to_string()).into_response()
}

/// Strip a trailing `:port` off a bare hostname or IPv4 address. Bracketed
/// or unbracketed IPv6 literals are left alone: they never match an app.
fn strip_port(host: &str) -> &str {
    match host.rsplit_once(':') {
        Some((bare, port))
            if !bare.contains(':')
                && !port.is_empty()
                && port.bytes().all(|b| b.is_ascii_digit()) =>
        {
            bare
        }
        _ => host,
    }
}

/// The single label in front of the apps domain, if the host is exactly
/// `<slug>.<apps_domain>`.
fn slug_for(host: &str, apps_domain: &str) -> Option<String> {
    outer_guards::slug_for(host, apps_domain)
}

/// A 308 to the renamed app's hostname, preserving any dev port on the
/// authority and the request's path + query. The redirect row never blocks
/// a claim: a live app on the slug is served before this lookup runs, and
/// claiming the slug drops the redirect.
fn redirect_to_slug(state: &ProxyState, raw_host: &str, target: &str, req: &Request) -> Response {
    let rest = raw_host
        .split_once('.')
        .map(|(_, rest)| rest)
        .unwrap_or(&state.apps_domain);
    let scheme = if state.behind_tunnel { "https" } else { "http" };
    let path = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/");
    let location = format!("{scheme}://{target}.{rest}{path}");
    Response::builder()
        .status(StatusCode::PERMANENT_REDIRECT)
        .header("location", location)
        .body(Body::from(format!("this app moved to {target}")))
        .unwrap()
}

fn header_bytes(headers: &HeaderMap) -> usize {
    headers
        .iter()
        .map(|(name, value)| name.as_str().len() + value.len())
        .sum()
}

/// Hop-by-hop headers (RFC 9110 §7.6.1) plus the nonstandard
/// `proxy-connection`: stripped both ways so neither hyper side sees them.
fn is_hop_by_hop(name: &str) -> bool {
    matches!(
        name,
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "proxy-connection"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
    )
}

/// Header names nominated by `Connection` (RFC 9110 §7.6.1): comma-separated,
/// case-insensitive (`Connection: keep-alive, x-internal` nominates both).
/// Stripped alongside the fixed list in both directions.
fn connection_tokens(headers: &HeaderMap) -> Vec<String> {
    headers
        .get_all(axum::http::header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(|token| token.trim().to_ascii_lowercase())
        .filter(|token| !token.is_empty())
        .collect()
}

/// Client-supplied forwarding headers: the proxy sets its own values below,
/// so anything the client sent is dropped. Otherwise upstream sees two
/// values with the client's first (a spoofed scheme, host or client IP).
fn is_forwarded_spoof(name: &HeaderName) -> bool {
    matches!(
        name.as_str(),
        "x-forwarded-for" | "x-forwarded-host" | "x-forwarded-proto" | "forwarded"
    )
}

fn wants_upgrade(headers: &HeaderMap) -> bool {
    headers
        .get(axum::http::header::CONNECTION)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .split(',')
                .any(|token| token.trim().eq_ignore_ascii_case("upgrade"))
        })
}

async fn touch_once(state: &ProxyState, app_id: &str) {
    let now = apps::now_ms();
    {
        let mut last = state.last_touch_ms.lock().unwrap();
        match last.get(app_id) {
            Some(prev) if now.saturating_sub(*prev) < TOUCH_EVERY_MS => return,
            _ => {
                last.insert(app_id.to_string(), now);
            }
        }
    }
    if let Err(err) = apps::touch_request(&state.pool, app_id, now).await {
        tracing::warn!(app = app_id, error = %err, "touch_request failed");
    }
}

/// The preview counterpart: throttled the same way (keyed by the preview
/// fleet key so live and preview traffic throttle independently), but the
/// write lands on the preview columns — preview traffic never extends the
/// live app's idle window, and the TTL measures from the last request.
async fn touch_preview_once(state: &ProxyState, key: &str, app_id: &str) {
    let now = apps::now_ms();
    {
        let mut last = state.last_touch_ms.lock().unwrap();
        match last.get(key) {
            Some(prev) if now.saturating_sub(*prev) < TOUCH_EVERY_MS => return,
            _ => {
                last.insert(key.to_string(), now);
            }
        }
    }
    if let Err(err) = crate::preview::touch_preview(&state.pool, app_id, now).await {
        tracing::warn!(app = app_id, error = %err, "preview touch failed");
    }
}

/// The synthetic fleet identity for the `slug` label when it names a live
/// preview (`foo--preview` while `foo` holds preview state), else `None`.
/// The base visibility rides along, so preview responses get exactly the
/// live app's robots treatment (unlisted → noindex).
async fn resolve_preview(
    pool: &sqlx::SqlitePool,
    slug: &str,
) -> anyhow::Result<Option<crate::apps::App>> {
    let Some(base) = crate::preview::strip_preview_key(slug) else {
        return Ok(None);
    };
    let Some(base_app) = apps::get_by_slug(pool, base).await? else {
        return Ok(None);
    };
    Ok(crate::preview::preview_app(&base_app))
}

/// Bytes the upstream claims in `Content-Length`, else 0. Chunked/streamed
/// bodies are never buffered to count them (see `observe::metrics`).
fn response_bytes(res: &hyper::Response<hyper::body::Incoming>) -> u64 {
    res.headers()
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|text| text.parse::<u64>().ok())
        .unwrap_or(0)
}
/// Map an upstream response back onto the downstream connection: status,
/// end-to-end headers, streaming body. Hop-by-hop headers go both ways,
/// including any the upstream nominates through `Connection`;
/// on a 101 the upgrade pair stays so the handshake completes.
///
/// A gated app's responses never cache on the edge: the upstream
/// `Cache-Control` is replaced with `private, no-store` (Cloudflare caches
/// static extensions by default regardless of app headers, so the origin
/// must refuse caching itself) and `Cookie` joins `Vary`, merged with any
/// upstream `Vary` the app sent. `ETag`/`Last-Modified` stay: validators are
/// harmless once nothing stores the response. An open app keeps every
/// upstream header untouched.
///
/// On a shared-domain host (`isolate`) every `Set-Cookie` is rewritten into
/// its host-locked form first (see [`crate::cookies`]); custom-domain hosts
/// pass the upstream headers through byte-identical.
fn from_upstream(
    res: hyper::Response<hyper::body::Incoming>,
    is_unlisted: bool,
    gated: bool,
    isolate: bool,
) -> Response {
    let keep_upgrade = res.status() == StatusCode::SWITCHING_PROTOCOLS;
    let (mut parts, body) = res.into_parts();
    if isolate {
        crate::cookies::rewrite_set_cookie_headers(&mut parts.headers);
    }
    // Collected before the drain: every name this response's `Connection`
    // nominates goes with the fixed hop-by-hop list.
    let nominated = connection_tokens(&parts.headers);
    let mut out = Response::builder().status(parts.status);
    let mut vary: Vec<String> = Vec::new();
    let mut last_name: Option<HeaderName> = None;
    for (name, value) in parts.headers.drain() {
        if let Some(name) = name {
            last_name = Some(name);
        }
        let name = last_name.clone().expect("header value without a name");
        if (is_hop_by_hop(name.as_str()) || nominated.iter().any(|t| t == name.as_str()))
            && !(keep_upgrade
                && (name == axum::http::header::UPGRADE || name == axum::http::header::CONNECTION))
        {
            continue;
        }
        if gated && (name == axum::http::header::CACHE_CONTROL || name == axum::http::header::VARY)
        {
            if name == axum::http::header::VARY {
                if let Ok(text) = value.to_str() {
                    vary.push(text.to_string());
                }
            }
            continue;
        }
        out = out.header(name, value);
    }
    if is_unlisted {
        out = out.header("x-robots-tag", "noindex, nofollow");
    }
    if gated {
        vary.push("Cookie".to_string());
        out = out
            .header("cache-control", "private, no-store")
            .header("vary", vary.join(", "));
    }
    out.body(Body::new(body)).unwrap()
}

/// Largest body Outer will stream to Noite's edge. A larger upload is cut
/// mid-stream and the edge sees an aborted request; nothing is buffered.
const MAX_EDGE_REQUEST_BYTES: usize = 64 * 1024 * 1024;

/// Phase 3: forward one live noite-flagged app request to the configured
/// Noite edge, preserving the original `Host` so Noite's route table picks
/// the same app. The body streams both ways and WebSocket upgrades splice.
///
/// The client address is overwritten, never passed through: both
/// `CF-Connecting-IP` and `X-Forwarded-For` carry the attested address from
/// this hop, and every inbound forwarding/spoof header is dropped. The
/// gate cookies travel untouched — Noite's hook needs the reserved pair —
/// and Noite's own cookie isolation handles the app jar.
async fn forward_to_edge(
    state: &ProxyState,
    app: &apps::App,
    mut req: Request,
    raw_host: &str,
    _bare: &str,
) -> Response {
    if app.noite_project_id.is_none() {
        tracing::warn!(slug = %app.slug, "noite app has no hosted project id; refusing to forward");
        return text(StatusCode::SERVICE_UNAVAILABLE, "this app is unavailable");
    }
    if state.noite_edge.is_none() {
        tracing::warn!(slug = %app.slug, "noite app has no configured edge origin; refusing to forward");
        return text(StatusCode::SERVICE_UNAVAILABLE, "this app is unavailable");
    }
    match state.edge_ready.as_ref() {
        Some(ready) => {
            if let Err(reason) = ready.is_ready() {
                tracing::warn!(slug = %app.slug, reason = %reason, "noite edge ingress not proven; refusing to forward");
                return Response::builder()
                    .status(StatusCode::SERVICE_UNAVAILABLE)
                    .header("cache-control", "no-store")
                    .header("content-type", "text/plain; charset=utf-8")
                    .body(Body::from("this app is unavailable"))
                    .unwrap();
            }
        }
        None => {
            // Wiring a noite edge without its proof handle is a boot bug;
            // fail closed rather than forward on an unattested hop.
            tracing::warn!(slug = %app.slug, "noite edge origin has no ingress proof handle; refusing to forward");
            return text(StatusCode::SERVICE_UNAVAILABLE, "this app is unavailable");
        }
    }
    let gated = app.access_mode != crate::access::AccessMode::Open || app.adults_only;
    if gated && !state.edge_policy {
        tracing::warn!(
            slug = %app.slug,
            "visitor-gated noite app cannot be forwarded without the edge decision socket"
        );
        return text(StatusCode::SERVICE_UNAVAILABLE, "this app is unavailable");
    }
    if header_bytes(req.headers()) > MAX_HEADER_BYTES {
        return text(
            StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE,
            "headers too large",
        );
    }
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0);
    let Some(ip) = client_ip(req.headers(), state.behind_tunnel, peer) else {
        return text(StatusCode::BAD_REQUEST, "no client address");
    };
    let upgrade = wants_upgrade(req.headers());
    let server_upgrade = if upgrade {
        Some(hyper::upgrade::on(&mut req))
    } else {
        None
    };
    let (parts, body) = req.into_parts();
    let path = parts
        .uri
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/");
    // Use the client's canonical base, not the raw env spelling: `localhost`
    // and an uppercase scheme normalize to the same loopback authority that
    // the client validates. The raw value still gates "no edge configured".
    let Some(client) = state.edge_client.as_ref() else {
        tracing::warn!(slug = %app.slug, "noite edge has no usable transport; refusing to forward");
        return text(StatusCode::SERVICE_UNAVAILABLE, "this app is unavailable");
    };
    let uri = format!("{}{path}", client.base());
    let mut outbound = hyper::Request::builder()
        .method(parts.method)
        .uri(uri)
        .version(axum::http::Version::HTTP_11)
        .header(axum::http::header::HOST, raw_host);
    let nominated = connection_tokens(&parts.headers);
    for (name, value) in parts.headers.iter() {
        if *name == axum::http::header::HOST {
            continue;
        }
        if is_forwarded_spoof(name) {
            continue;
        }
        if matches!(name.as_str(), "cf-connecting-ip" | "x-real-ip") {
            continue;
        }
        if name.as_str() == LOOK_HEADER {
            continue;
        }
        if (is_hop_by_hop(name.as_str()) || nominated.iter().any(|t| t == name.as_str()))
            && !(upgrade
                && (*name == axum::http::header::UPGRADE
                    || *name == axum::http::header::CONNECTION))
        {
            continue;
        }
        outbound = outbound.header(name, value);
    }
    outbound = outbound
        .header("x-forwarded-for", &ip)
        .header("cf-connecting-ip", &ip)
        .header("x-forwarded-host", raw_host)
        .header(
            "x-forwarded-proto",
            if state.behind_tunnel { "https" } else { "http" },
        );
    let limited = http_body_util::Limited::new(body, MAX_EDGE_REQUEST_BYTES);
    let outbound = match outbound.body(Body::new(limited)) {
        Ok(req) => req,
        Err(_) => return text(StatusCode::BAD_GATEWAY, "edge unavailable"),
    };
    let Some(client) = state.edge_client.as_ref() else {
        tracing::warn!(slug = %app.slug, "noite edge has no usable transport; refusing to forward");
        return text(StatusCode::SERVICE_UNAVAILABLE, "this app is unavailable");
    };
    let mut upstream =
        match tokio::time::timeout(state.edge_headers_timeout, client.request(outbound)).await {
            Ok(Ok(res)) => res,
            Ok(Err(err)) => {
                tracing::warn!(slug = %app.slug, error = %err, "noite edge connect failed");
                return text(StatusCode::BAD_GATEWAY, "edge unavailable");
            }
            Err(_) => {
                tracing::warn!(slug = %app.slug, "noite edge response timed out");
                return text(StatusCode::GATEWAY_TIMEOUT, "edge unavailable");
            }
        };
    if upgrade && upstream.status() == StatusCode::SWITCHING_PROTOCOLS {
        if let Some(server_upgrade) = server_upgrade {
            let client_upgrade = hyper::upgrade::on(&mut upstream);
            tokio::spawn(async move {
                let (server, client) = tokio::join!(server_upgrade, client_upgrade);
                let (Ok(server), Ok(client)) = (server, client) else {
                    return;
                };
                let mut server = hyper_util::rt::TokioIo::new(server);
                let mut client = hyper_util::rt::TokioIo::new(client);
                let _ = tokio::io::copy_bidirectional(&mut server, &mut client).await;
            });
        }
    }
    let is_unlisted = app.visibility == apps::Visibility::Unlisted;
    from_edge_upstream(upstream, is_unlisted, gated)
}

/// Map a Noite edge response downstream: status, end-to-end headers and a
/// streaming body. Outer does not rewrite Noite's cookies (Noite owns its
/// host-prefix isolation), and a gated app's response is forced
/// `private, no-store` here as a second line of defence behind the edge.
fn from_edge_upstream(
    res: hyper::Response<hyper::body::Incoming>,
    is_unlisted: bool,
    gated: bool,
) -> Response {
    let keep_upgrade = res.status() == StatusCode::SWITCHING_PROTOCOLS;
    let (parts, body) = res.into_parts();
    let nominated = connection_tokens(&parts.headers);
    let mut out = Response::builder().status(parts.status);
    for (name, value) in parts.headers {
        let Some(name) = name else {
            continue;
        };
        if (is_hop_by_hop(name.as_str()) || nominated.iter().any(|t| t == name.as_str()))
            && !(keep_upgrade
                && (name == axum::http::header::UPGRADE || name == axum::http::header::CONNECTION))
        {
            continue;
        }
        out = out.header(name, value);
    }
    if is_unlisted || gated {
        out = out.header("x-robots-tag", "noindex, nofollow");
    }
    if gated {
        out = out
            .header("cache-control", "private, no-store")
            .header("vary", "Cookie");
    }
    out.body(Body::new(body)).unwrap()
}

/// Console capture for `look_at_app`: Cloudflare's REST render cannot stream
/// console logs, so when the navigation carries a live [`LOOK_HEADER`]
/// token for this host the proxy injects a tiny inline recorder as the
/// first child of `<head>` (or prepends it when the page has none). The
/// recorder mirrors `window.onerror`, `unhandledrejection`,
/// `console.error`/`console.warn`, resource load failures and failed
/// `fetch`/XHR into a `<script type="application/json" id="__outer_look">`
/// data element, which Cloudflare's returned HTML carries back to the tool.
/// Without a valid token this whole path is skipped and the response is
/// byte-for-byte what the upstream sent.
///
/// Skip markers (HTML comments, so no CSP can block them) tell the tool why
/// a tokened page carries no recorder. Only tokened requests ever gain one.
/// `csp` means an enforced policy blocks inline scripts; `oversize` means
/// the HTML exceeded [`MAX_LOOK_HTML_BYTES`].
const LOOK_SKIP_CSP: &[u8] = b"<!--__outer_look:csp-->";
const LOOK_SKIP_OVERSIZE: &[u8] = b"<!--__outer_look:oversize-->";

/// The page-side recorder: no external `src`, no dependencies. At most 50
/// console entries and 50 failed requests, each at most 500 chars, mirrored
/// into `#__outer_look` on every record so the serialized DOM Cloudflare
/// returns carries the log. `<` escapes to `\u003c` in that JSON, so a
/// logged `</script>` cannot truncate the element (still valid JSON, so
/// [`crate::browser::parse_look_capture`] decodes it back).
const LOOK_RECORDER_JS: &str = "!function(){if(window.__outerLook)return;window.__outerLook=1;var N=null,C=[],F=[];function T(s){s=String(s);return s.length>500?s.slice(0,500):s}function S(){try{var I=\"__outer_look\";N=document.getElementById(I);if(!N){N=document.createElement(\"script\");N.type=\"application/json\";N.id=I;(document.body||document.documentElement).appendChild(N)}N.textContent=JSON.stringify({console:C,failed:F}).replace(/</g,\"\\\\u003c\")}catch(e){}}function c(l,m,s){if(C.length>=50)return;var o={level:l,message:T(m)};if(s)o.source=T(s);C.push(o);S()}function f(u,st,er){if(F.length>=50)return;var o={url:T(u||\"(unknown)\")};if(st)o.status=st;else o.error=T(er||\"failed\");F.push(o);S()}window.addEventListener(\"error\",function(e){var t=e.target;if(t&&t!==window){f(t.src||t.href||\"\",0,\"load failed\");return}c(\"error\",e.message||\"script error\",e.filename)},true);window.addEventListener(\"unhandledrejection\",function(e){var r=e.reason,m=r&&r.stack?String(r.stack).split(\"\\n\")[0]:(r&&r.message?r.message:String(r));c(\"error\",\"unhandled rejection: \"+m)});[\"error\",\"warn\"].forEach(function(k){try{var o=console[k];console[k]=function(){try{c(k,Array.prototype.map.call(arguments,function(a){try{return typeof a===\"string\"?a:JSON.stringify(a)}catch(_){return String(a)}}).join(\" \"))}catch(_){}return o.apply(console,arguments)}}catch(_){}});if(window.fetch){var of=window.fetch;window.fetch=function(u,o){var s=typeof u===\"string\"?u:(u&&u.url)||\"\";return of(u,o).then(function(r){if(!r.ok)f(s,r.status,\"failed\");return r},function(e){f(s,0,\"fetch failed\");throw e})}}if(window.XMLHttpRequest){try{var op=XMLHttpRequest.prototype.open,sd=XMLHttpRequest.prototype.send;XMLHttpRequest.prototype.open=function(m,u){this._olu=u;return op.apply(this,arguments)};XMLHttpRequest.prototype.send=function(b){var x=this;try{x.addEventListener(\"loadend\",function(){try{var s=x.status;if((s<200||s>=300||s===0)&&x._olu!==undefined)f(x._olu,s,\"request failed\")}catch(_){}})}catch(_){}return sd.call(this,b)}}catch(_){}}S()}();";

/// The injected head: the recorder plus the data element it mirrors into.
fn look_snippet() -> Vec<u8> {
    let mut out = Vec::with_capacity(LOOK_RECORDER_JS.len() + 128);
    out.extend_from_slice(b"<script>");
    out.extend_from_slice(LOOK_RECORDER_JS.as_bytes());
    out.extend_from_slice(
        b"</script><script type=\"application/json\" id=\"__outer_look\">{\"console\":[],\"failed\":[]}</script>",
    );
    out
}

/// Insert the recorder as the first child of `<head>` (case-insensitive,
/// attributes allowed, never matching `<header>`), or prepend it when the
/// page has no head element.
fn inject_look_snippet(html: &[u8]) -> Vec<u8> {
    let snippet = look_snippet();
    let mut out = Vec::with_capacity(html.len() + snippet.len());
    if html.len() > 6 {
        let mut i = 0;
        while i + 5 < html.len() {
            let is_head = html[i] == b'<'
                && (html[i + 1] == b'h' || html[i + 1] == b'H')
                && (html[i + 2] == b'e' || html[i + 2] == b'E')
                && (html[i + 3] == b'a' || html[i + 3] == b'A')
                && (html[i + 4] == b'd' || html[i + 4] == b'D')
                && matches!(html[i + 5], b'>' | b' ' | b'\t' | b'\n' | b'\r' | b'/');
            if is_head {
                if let Some(rel) = html[i..].iter().position(|&byte| byte == b'>') {
                    let end = i + rel + 1;
                    out.extend_from_slice(&html[..end]);
                    out.extend_from_slice(&snippet);
                    out.extend_from_slice(&html[end..]);
                    return out;
                }
                break;
            }
            i += 1;
        }
    }
    out.extend_from_slice(&snippet);
    out.extend_from_slice(html);
    out
}

/// Whether any enforced content-security-policy on this response would block
/// the recorder's inline script, in which case injection is skipped. The
/// first of `script-src-elem`, `script-src`, `default-src` wins; without
/// `'unsafe-inline'` our script cannot run (no nonce or hash can cover a
/// proxy-injected script), so the tool reports `csp-blocked` instead.
fn csp_blocks_inline(headers: &HeaderMap) -> bool {
    headers
        .get_all("content-security-policy")
        .iter()
        .any(|value| value.to_str().is_ok_and(csp_policy_blocks_inline))
}

fn csp_policy_blocks_inline(policy: &str) -> bool {
    let mut script_src = None;
    let mut script_elem = None;
    let mut default_src = None;
    for directive in policy.split(';') {
        let mut words = directive.split_whitespace();
        match words.next().map(str::to_ascii_lowercase).as_deref() {
            Some("script-src-elem") => script_elem = Some(directive),
            Some("script-src") => script_src = Some(directive),
            Some("default-src") => default_src = Some(directive),
            _ => {}
        }
    }
    let Some(active) = script_elem.or(script_src).or(default_src) else {
        return false;
    };
    !active
        .split_whitespace()
        .skip(1)
        .any(|token| token == "'unsafe-inline'")
}

/// Copy end-to-end response headers onto a rebuilt look response: the same
/// hop-by-hop filtering as [`from_upstream`] (look responses never upgrade,
/// so no 101 pair is kept). `content-length` must already be removed by the
/// caller when the body changes; oversize streams set their own. A gated
/// app's look render carries the same `private, no-store` + `Vary: Cookie`
/// as every other gated response.
fn copy_response_headers(
    out: http::response::Builder,
    headers: &mut HeaderMap,
    is_unlisted: bool,
    gated: bool,
) -> http::response::Builder {
    let nominated = connection_tokens(headers);
    let mut rebuilt = out;
    let mut vary: Vec<String> = Vec::new();
    let mut last_name: Option<HeaderName> = None;
    for (name, value) in headers.drain() {
        if let Some(name) = name {
            last_name = Some(name);
        }
        let name = last_name.clone().expect("header value without a name");
        if is_hop_by_hop(name.as_str()) || nominated.iter().any(|t| t == name.as_str()) {
            continue;
        }
        if gated && (name == axum::http::header::CACHE_CONTROL || name == axum::http::header::VARY)
        {
            if name == axum::http::header::VARY {
                if let Ok(text) = value.to_str() {
                    vary.push(text.to_string());
                }
            }
            continue;
        }
        rebuilt = rebuilt.header(name, value);
    }
    if is_unlisted {
        rebuilt = rebuilt.header("x-robots-tag", "noindex, nofollow");
    }
    if gated {
        vary.push("Cookie".to_string());
        rebuilt = rebuilt
            .header("cache-control", "private, no-store")
            .header("vary", vary.join(", "));
    }
    rebuilt
}

/// Rebuild a buffered look response: same end-to-end headers, fresh
/// `Content-Length` for the new body.
fn rebuild_look_body(
    mut parts: http::response::Parts,
    is_unlisted: bool,
    gated: bool,
    body: &[u8],
) -> Response {
    parts.headers.remove(axum::http::header::CONTENT_LENGTH);
    let out = copy_response_headers(
        Response::builder().status(parts.status),
        &mut parts.headers,
        is_unlisted,
        gated,
    );
    out.header("content-length", body.len())
        .body(Body::from(body.to_vec()))
        .unwrap()
}

/// Prepend `prefix` (a skip marker, plus any bytes already read) to the
/// still-open remainder: the oversize path never holds a huge page fully in
/// memory. The caller drops `content-length` so the body chunks.
fn prepend_look_stream(
    prefix: Vec<u8>,
    rest: http_body_util::combinators::BoxBody<bytes::Bytes, hyper::Error>,
) -> Body {
    use futures::{StreamExt as _, TryStreamExt as _};
    let head = futures::stream::iter([Ok::<bytes::Bytes, std::io::Error>(bytes::Bytes::from(
        prefix,
    ))]);
    let tail = http_body_util::BodyDataStream::new(rest).map_err(std::io::Error::other);
    Body::from_stream(head.chain(tail))
}

/// Append `suffix` bytes to the end of an already-streaming body: trailer
/// bytes (the Free badge) ride the open stream without buffering it. The
/// caller drops or fixes `content-length` so the framing stays honest.
fn chain_suffix(body: Body, suffix: Vec<u8>) -> Body {
    use futures::{StreamExt as _, TryStreamExt as _};
    let head = body.into_data_stream().map_err(std::io::Error::other);
    let tail = futures::stream::iter([Ok::<bytes::Bytes, std::io::Error>(bytes::Bytes::from(
        suffix,
    ))]);
    Body::from_stream(head.chain(tail))
}

/// The Free-badge path (Contract 2): plain HTML only, streamed — the badge
/// is chained after the last upstream byte, so the first chunk leaves before
/// upstream finishes. Anything else (non-HTML, still-encoded bodies, HEAD,
/// and bodyless statuses) passes through untouched with the normal header
/// filtering.
async fn badge_response(
    upstream: hyper::Response<hyper::body::Incoming>,
    is_unlisted: bool,
    gated: bool,
    badge: &[u8],
    head: bool,
) -> Response {
    let (mut parts, body) = upstream.into_parts();
    let is_html = parts
        .headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|content_type| {
            content_type
                .split(';')
                .next()
                .is_some_and(|media| media.trim().eq_ignore_ascii_case("text/html"))
        });
    // The request asked for identity above; anything still encoded means
    // upstream encoded anyway, and encoded bytes must never be edited.
    let encoded = parts
        .headers
        .get(axum::http::header::CONTENT_ENCODING)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|encoding| {
            !encoding.is_empty() && !encoding.trim().eq_ignore_ascii_case("identity")
        });
    let bodyless = head
        || parts.status.is_informational()
        || matches!(
            parts.status,
            StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED | StatusCode::PARTIAL_CONTENT
        );
    if !is_html || encoded || bodyless {
        return from_upstream(
            hyper::Response::from_parts(parts, body),
            is_unlisted,
            gated,
            false,
        );
    }
    // A declared length grows by exactly the badge: the framing stays exact
    // and keep-alive survives. Undeclared lengths chunk, as before.
    let declared = parts
        .headers
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|text| text.parse::<usize>().ok());
    parts.headers.remove(axum::http::header::CONTENT_LENGTH);
    // The badge depends on the owner's plan, not the page: no validators, and
    // every reuse revalidates, so an upgrade never keeps showing a cached
    // badged page (the request side drops conditionals for the same reason).
    parts.headers.remove(axum::http::header::ETAG);
    parts.headers.remove(axum::http::header::LAST_MODIFIED);
    parts.headers.insert(
        axum::http::header::CACHE_CONTROL,
        // A gated page must never sit in the edge cache: `no-store` wins
        // over the badge's usual `no-cache`.
        axum::http::HeaderValue::from_static(if gated {
            "private, no-store"
        } else {
            "private, no-cache"
        }),
    );
    let mut out = copy_response_headers(
        Response::builder().status(parts.status),
        &mut parts.headers,
        is_unlisted,
        gated,
    );
    if let Some(len) = declared {
        out = out.header("content-length", len + badge.len());
    }
    out.body(chain_suffix(Body::new(body), badge.to_vec()))
        .unwrap()
}

/// The custom-domain response path: plain-HTML identity bodies gain the
/// telemetry tag (with a `'self'` allowance on the winning script
/// directive) and/or the Free badge, through the same bounded head prefix
/// as the shared-domain path so large pages keep streaming. Headers and
/// cookies otherwise pass through untouched: no `Set-Cookie` rewriting, no
/// client shim. Without either decoration this is [`badge_response`]
/// byte-for-byte, so the legacy path keeps its exact framing.
///
/// `badge` is plan-dependent (validators stripped, `private, no-cache`
/// like [`badge_response`]); with telemetry alone the upstream cache
/// headers survive and only the stale validators go.
async fn custom_response(
    upstream: hyper::Response<hyper::body::Incoming>,
    is_unlisted: bool,
    gated: bool,
    badge: Option<&[u8]>,
    telemetry: Option<&[u8]>,
    head: bool,
) -> Response {
    if let (Some(snippet), None) = (badge, telemetry) {
        return badge_response(upstream, is_unlisted, gated, snippet, head).await;
    }
    let (mut parts, body) = upstream.into_parts();
    // A non-UTF-8 or `strict-dynamic` policy fails the tag closed: the tag
    // stays out and the headers (and the page) pass through untouched.
    let telemetry = telemetry.filter(|_| csp_allows_telemetry_tag(&parts.headers));
    let bodyless = head
        || parts.status.is_informational()
        || matches!(
            parts.status,
            StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED | StatusCode::PARTIAL_CONTENT
        );
    if !is_html_body(&parts.headers) || is_encoded_body(&parts.headers) || bodyless {
        return from_upstream(
            hyper::Response::from_parts(parts, body),
            is_unlisted,
            gated,
            false,
        );
    }
    if badge.is_some() {
        parts.headers.remove(axum::http::header::ETAG);
        parts.headers.remove(axum::http::header::LAST_MODIFIED);
        parts.headers.insert(
            axum::http::header::CACHE_CONTROL,
            axum::http::HeaderValue::from_static(if gated {
                "private, no-store"
            } else {
                "private, no-cache"
            }),
        );
    }
    match read_shim_prefix(body).await {
        Err(_) => text(StatusCode::BAD_GATEWAY, "app unavailable"),
        Ok((buf, None)) => {
            parts.headers.remove(axum::http::header::CONTENT_LENGTH);
            parts.headers.remove(axum::http::header::ETAG);
            parts.headers.remove(axum::http::header::LAST_MODIFIED);
            let mut page = match telemetry {
                Some(tag) => inject_telemetry_tag(&buf, tag),
                None => buf,
            };
            if telemetry.is_some() {
                allow_self_for_telemetry(&mut parts.headers);
            }
            if let Some(suffix) = badge {
                page.extend_from_slice(suffix);
            }
            let out = copy_response_headers(
                Response::builder().status(parts.status),
                &mut parts.headers,
                is_unlisted,
                gated,
            );
            out.header("content-length", page.len())
                .body(Body::from(page))
                .unwrap()
        }
        Ok((buf, Some(rest))) => match crate::cookies::find_head_insert(&buf) {
            Some(pos) => {
                let mut prefix =
                    Vec::with_capacity(buf.len() + telemetry.map_or(0, |tag| tag.len()));
                prefix.extend_from_slice(&buf[..pos]);
                if let Some(tag) = telemetry {
                    prefix.extend_from_slice(tag);
                }
                prefix.extend_from_slice(&buf[pos..]);
                if telemetry.is_some() {
                    allow_self_for_telemetry(&mut parts.headers);
                }
                parts.headers.remove(axum::http::header::CONTENT_LENGTH);
                parts.headers.remove(axum::http::header::ETAG);
                parts.headers.remove(axum::http::header::LAST_MODIFIED);
                let out = copy_response_headers(
                    Response::builder().status(parts.status),
                    &mut parts.headers,
                    is_unlisted,
                    gated,
                );
                let mut streamed = prepend_look_stream(prefix, rest);
                if let Some(suffix) = badge {
                    streamed = chain_suffix(streamed, suffix.to_vec());
                }
                out.body(streamed).unwrap()
            }
            None => {
                tracing::debug!(
                    "telemetry skipped: no head element in the first {} bytes",
                    COOKIE_SHIM_SCAN_CAP,
                );
                if badge.is_some() {
                    parts.headers.remove(axum::http::header::CONTENT_LENGTH);
                }
                let out = copy_response_headers(
                    Response::builder().status(parts.status),
                    &mut parts.headers,
                    is_unlisted,
                    gated,
                );
                let mut streamed = prepend_look_stream(buf, rest);
                if let Some(suffix) = badge {
                    streamed = chain_suffix(streamed, suffix.to_vec());
                }
                out.body(streamed).unwrap()
            }
        },
    }
}

/// How far into a streaming HTML body the cookie shim looks for the head
/// element: a normal page carries `<head>` in its first bytes, so injection
/// rarely waits on the network, and a huge headless page never buffers
/// fully just to place the shim.
const COOKIE_SHIM_SCAN_CAP: usize = 16 * 1024;

/// Buffer an HTML body up to one byte past [`COOKIE_SHIM_SCAN_CAP`]: the
/// bytes plus `None` fit (inject into the whole page), the bytes plus `Some`
/// overflowed (inject into the prefix when it already holds the head
/// element, else skip the shim and stream the bytes through untouched).
/// Returns `Err` when the upstream breaks mid-body. Stops reading as soon
/// as the buffered prefix holds the head close, so a slow upstream never
/// waits on the cap.
async fn read_shim_prefix(
    body: hyper::body::Incoming,
) -> Result<
    (
        Vec<u8>,
        Option<http_body_util::combinators::BoxBody<bytes::Bytes, hyper::Error>>,
    ),
    hyper::Error,
> {
    use http_body::Body as _;
    use http_body_util::BodyExt as _;
    let mut body = body.boxed();
    let mut buf = Vec::new();
    loop {
        // A complete small page (the common case: hyper already counted it
        // ended) injects into the whole body with an exact length below;
        // a still-open body injects into the prefix and streams the rest,
        // so a slow upstream never waits on the cap.
        if buf.len() > COOKIE_SHIM_SCAN_CAP {
            return Ok((buf, Some(body)));
        }
        if crate::cookies::find_head_insert(&buf).is_some() {
            if body.is_end_stream() {
                return Ok((buf, None));
            }
            return Ok((buf, Some(body)));
        }
        match body.frame().await {
            None => return Ok((buf, None)),
            Some(Err(err)) => return Err(err),
            Some(Ok(frame)) => match frame.into_data() {
                // Trailers carry no document bytes; the loop ends next.
                Err(_) => {}
                Ok(data) => {
                    buf.extend_from_slice(&data);
                }
            },
        }
    }
}

/// Whether `headers` claims an HTML document: the only content type the
/// cookie shim ever edits.
fn is_html_body(headers: &HeaderMap) -> bool {
    headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|content_type| {
            content_type
                .split(';')
                .next()
                .is_some_and(|media| media.trim().eq_ignore_ascii_case("text/html"))
        })
}

/// Whether `headers` claims a content encoding: encoded bytes must never be
/// edited, so an encoded response skips the shim (the proxy never forces
/// identity encoding upstream — compression keeps working, and an encoded
/// HTML page simply keeps server-side isolation only).
fn is_encoded_body(headers: &HeaderMap) -> bool {
    headers
        .get(axum::http::header::CONTENT_ENCODING)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|encoding| {
            !encoding.is_empty() && !encoding.trim().eq_ignore_ascii_case("identity")
        })
}

/// The shared-domain response path (cookie isolation): `Set-Cookie`
/// rewriting always applies, and plain-HTML identity bodies additionally
/// gain the client shim (with its CSP hash) plus — when `telemetry` holds
/// the cached [`c_js_tag`] bytes — the telemetry script tag (with a
/// `'self'` allowance on the winning script directive). Both inject into a
/// bounded head prefix so large pages keep streaming: when the prefix
/// already holds the head element they land there and the rest streams;
/// when a streamed page carries no head element in its first
/// [`COOKIE_SHIM_SCAN_CAP`] bytes both are skipped (logged at debug) and
/// the bytes pass through untouched. Non-HTML, encoded and bodyless
/// responses keep the [`from_upstream`] framing exactly.
///
/// `badge` is the Free badge (plan-dependent, so validators are stripped
/// and the cache treatment matches [`badge_response`]); without one the
/// upstream cache headers survive and only the stale validators go (the
/// body changed under them).
async fn isolated_response(
    upstream: hyper::Response<hyper::body::Incoming>,
    is_unlisted: bool,
    gated: bool,
    badge: Option<&[u8]>,
    telemetry: Option<&[u8]>,
    head: bool,
) -> Response {
    let (mut parts, body) = upstream.into_parts();
    crate::cookies::rewrite_set_cookie_headers(&mut parts.headers);
    // A non-UTF-8 or `strict-dynamic` policy fails the tag closed: the tag
    // stays out and the headers (and the page) pass through untouched.
    let telemetry = telemetry.filter(|_| csp_allows_telemetry_tag(&parts.headers));
    let bodyless = head
        || parts.status.is_informational()
        || matches!(
            parts.status,
            StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED | StatusCode::PARTIAL_CONTENT
        );
    if !is_html_body(&parts.headers) || is_encoded_body(&parts.headers) || bodyless {
        return from_upstream(
            hyper::Response::from_parts(parts, body),
            is_unlisted,
            gated,
            true,
        );
    }
    if badge.is_some() {
        // Plan-dependent body: no validators, and every reuse revalidates,
        // so an upgrade never keeps showing a cached badged page.
        parts.headers.remove(axum::http::header::ETAG);
        parts.headers.remove(axum::http::header::LAST_MODIFIED);
        parts.headers.insert(
            axum::http::header::CACHE_CONTROL,
            axum::http::HeaderValue::from_static(if gated {
                "private, no-store"
            } else {
                "private, no-cache"
            }),
        );
    }
    match read_shim_prefix(body).await {
        Err(_) => text(StatusCode::BAD_GATEWAY, "app unavailable"),
        Ok((buf, None)) => {
            // The whole page fit: inject after `<head>` (or prepend when
            // headless) and fix the length. The body changed under any
            // upstream validators, so they go.
            parts.headers.remove(axum::http::header::CONTENT_LENGTH);
            parts.headers.remove(axum::http::header::ETAG);
            parts.headers.remove(axum::http::header::LAST_MODIFIED);
            let mut page = crate::cookies::inject_cookie_shim(&buf);
            crate::cookies::append_shim_csp_hash(&mut parts.headers);
            if let Some(tag) = telemetry {
                page = inject_telemetry_tag(&page, tag);
                allow_self_for_telemetry(&mut parts.headers);
            }
            if let Some(suffix) = badge {
                page.extend_from_slice(suffix);
            }
            let out = copy_response_headers(
                Response::builder().status(parts.status),
                &mut parts.headers,
                is_unlisted,
                gated,
            );
            out.header("content-length", page.len())
                .body(Body::from(page))
                .unwrap()
        }
        Ok((buf, Some(rest))) => {
            match crate::cookies::find_head_insert(&buf) {
                Some(pos) => {
                    // Head element in the prefix: inject there, stream the
                    // rest. The length is unknowable up front, so framing
                    // chunks and validators go.
                    let mut prefix = Vec::with_capacity(
                        buf.len()
                            + crate::cookies::cookie_shim_snippet().len()
                            + telemetry.map_or(0, |tag| tag.len()),
                    );
                    prefix.extend_from_slice(&buf[..pos]);
                    prefix.extend_from_slice(&crate::cookies::cookie_shim_snippet());
                    if let Some(tag) = telemetry {
                        prefix.extend_from_slice(tag);
                    }
                    prefix.extend_from_slice(&buf[pos..]);
                    parts.headers.remove(axum::http::header::CONTENT_LENGTH);
                    parts.headers.remove(axum::http::header::ETAG);
                    parts.headers.remove(axum::http::header::LAST_MODIFIED);
                    crate::cookies::append_shim_csp_hash(&mut parts.headers);
                    if telemetry.is_some() {
                        allow_self_for_telemetry(&mut parts.headers);
                    }
                    let out = copy_response_headers(
                        Response::builder().status(parts.status),
                        &mut parts.headers,
                        is_unlisted,
                        gated,
                    );
                    let mut streamed = prepend_look_stream(prefix, rest);
                    if let Some(suffix) = badge {
                        streamed = chain_suffix(streamed, suffix.to_vec());
                    }
                    out.body(streamed).unwrap()
                }
                None => {
                    // No head element in the first bytes of a streamed page:
                    // placing the shim would need the whole body, so skip it
                    // (server-side isolation still holds) and pass the bytes
                    // through. A badged skip keeps the badge contract (no
                    // validators, plan-dependent cache treatment) but drops
                    // the declared length — the badge changed the tail.
                    tracing::debug!(
                        "cookie shim skipped: no head element in the first {} bytes",
                        COOKIE_SHIM_SCAN_CAP,
                    );
                    if badge.is_some() {
                        parts.headers.remove(axum::http::header::CONTENT_LENGTH);
                    }
                    let out = copy_response_headers(
                        Response::builder().status(parts.status),
                        &mut parts.headers,
                        is_unlisted,
                        gated,
                    );
                    let mut streamed = prepend_look_stream(buf, rest);
                    if let Some(suffix) = badge {
                        streamed = chain_suffix(streamed, suffix.to_vec());
                    }
                    out.body(streamed).unwrap()
                }
            }
        }
    }
}

/// Buffer the upstream body up to one byte past [`MAX_LOOK_HTML_BYTES`]:
/// the bytes plus `None` fit; the bytes plus `Some` overflowed and carry
/// the still-open remainder for the streaming oversize path. `Err` means
/// the upstream broke mid-body.
async fn read_look_body(
    body: hyper::body::Incoming,
) -> Result<
    (
        Vec<u8>,
        Option<http_body_util::combinators::BoxBody<bytes::Bytes, hyper::Error>>,
    ),
    hyper::Error,
> {
    use http_body_util::BodyExt as _;
    let mut body = body.boxed();
    let mut buf = Vec::new();
    loop {
        match body.frame().await {
            None => return Ok((buf, None)),
            Some(Err(err)) => return Err(err),
            Some(Ok(frame)) => match frame.into_data() {
                // Trailers carry no document bytes; the loop ends next.
                Err(_) => {}
                Ok(data) => {
                    buf.extend_from_slice(&data);
                    if buf.len() > MAX_LOOK_HTML_BYTES + 1 {
                        return Ok((buf, Some(body)));
                    }
                }
            },
        }
    }
}

/// The look-token path: buffer HTML (bounded), inject the recorder or a
/// skip marker, and fix `Content-Length`. Non-HTML and unexpectedly encoded
/// bodies pass through untouched with the normal header filtering; oversize
/// HTML streams with a marker prepended. `badge` (the Free badge, if the
/// app's owner is not on Pro) rides along and lands after the injected
/// page, so screenshots of Free apps show it — which is accurate.
async fn look_response(
    upstream: hyper::Response<hyper::body::Incoming>,
    is_unlisted: bool,
    gated: bool,
    badge: Option<&[u8]>,
    isolate: bool,
) -> Response {
    let (mut parts, body) = upstream.into_parts();
    if isolate {
        crate::cookies::rewrite_set_cookie_headers(&mut parts.headers);
    }
    let is_html = parts
        .headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|content_type| {
            content_type
                .split(';')
                .next()
                .is_some_and(|media| media.trim().eq_ignore_ascii_case("text/html"))
        });
    // The tokened request asks for identity below; anything else here means
    // upstream encoded anyway, and encoded bytes must never be edited.
    let encoded = parts
        .headers
        .get(axum::http::header::CONTENT_ENCODING)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|encoding| {
            !encoding.is_empty() && !encoding.trim().eq_ignore_ascii_case("identity")
        });
    if !is_html || encoded {
        return from_upstream(
            hyper::Response::from_parts(parts, body),
            is_unlisted,
            gated,
            isolate,
        );
    }
    // Everything below rewrites the page for one browser render. The edge
    // must never store it: Cloudflare's cache key ignores the look header,
    // so a cached copy would serve the recorder to real visitors.
    parts.headers.insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store, private"),
    );
    let declared = parts
        .headers
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|text| text.parse::<usize>().ok());
    if declared.is_some_and(|len| len > MAX_LOOK_HTML_BYTES) {
        // Oversize on paper: never buffer, stream the body with the marker
        // in front and a corrected length.
        use http_body_util::BodyExt as _;
        let shim: Vec<u8> = if isolate {
            crate::cookies::cookie_shim_snippet()
        } else {
            Vec::new()
        };
        if isolate {
            crate::cookies::append_shim_csp_hash(&mut parts.headers);
        }
        let total = declared.unwrap_or(0)
            + LOOK_SKIP_OVERSIZE.len()
            + shim.len()
            + badge.map_or(0, <[u8]>::len);
        parts.headers.remove(axum::http::header::CONTENT_LENGTH);
        let out = copy_response_headers(
            Response::builder().status(parts.status),
            &mut parts.headers,
            is_unlisted,
            gated,
        );
        let mut marker = LOOK_SKIP_OVERSIZE.to_vec();
        marker.extend_from_slice(&shim);
        let streamed = prepend_look_stream(marker, body.boxed());
        let streamed = match badge {
            Some(suffix) => chain_suffix(streamed, suffix.to_vec()),
            None => streamed,
        };
        return out.header("content-length", total).body(streamed).unwrap();
    }
    match read_look_body(body).await {
        Err(_) => text(StatusCode::BAD_GATEWAY, "app unavailable"),
        Ok((buf, None)) => {
            if csp_blocks_inline(&parts.headers) {
                let mut marked = LOOK_SKIP_CSP.to_vec();
                marked.extend_from_slice(&buf);
                if isolate {
                    marked = crate::cookies::inject_cookie_shim(&marked);
                    crate::cookies::append_shim_csp_hash(&mut parts.headers);
                }
                if let Some(suffix) = badge {
                    marked.extend_from_slice(suffix);
                }
                rebuild_look_body(parts, is_unlisted, gated, &marked)
            } else {
                let mut page = inject_look_snippet(&buf);
                if isolate {
                    page = crate::cookies::inject_cookie_shim(&page);
                    crate::cookies::append_shim_csp_hash(&mut parts.headers);
                }
                if let Some(suffix) = badge {
                    page.extend_from_slice(suffix);
                }
                rebuild_look_body(parts, is_unlisted, gated, &page)
            }
        }
        Ok((buf, Some(rest))) => {
            // Overflow discovered mid-read: marker, what was read, the rest.
            parts.headers.remove(axum::http::header::CONTENT_LENGTH);
            if isolate {
                crate::cookies::append_shim_csp_hash(&mut parts.headers);
            }
            let out = copy_response_headers(
                Response::builder().status(parts.status),
                &mut parts.headers,
                is_unlisted,
                gated,
            );
            let mut prefix = LOOK_SKIP_OVERSIZE.to_vec();
            if isolate {
                prefix.extend_from_slice(&crate::cookies::cookie_shim_snippet());
            }
            prefix.extend_from_slice(&buf);
            let streamed = prepend_look_stream(prefix, rest);
            let streamed = match badge {
                Some(suffix) => chain_suffix(streamed, suffix.to_vec()),
                None => streamed,
            };
            out.body(streamed).unwrap()
        }
    }
}

/// The host a request is for: the `Host` header (HTTP/1.1), else the URI
/// authority, which is where HTTP/2 carries it (`:authority`, no `Host`
/// header). Cloudflare speaks HTTP/2 to the origin.
pub fn request_host(req: &Request) -> Option<String> {
    req.headers()
        .get(axum::http::header::HOST)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
        .or_else(|| req.uri().authority().map(|a| a.as_str().to_owned()))
}

/// What a visitor sees on a custom domain that isn't serving yet: pending
/// (create the DNS records, then wait for validation) vs failed (fix DNS,
/// refresh in the console). Never proxied, never metered: the caller
/// returns before the metering closure exists.
fn domain_setup_page(host: &str, status: &str) -> Response {
    let body = if status == "failed" {
        format!(
            "this custom domain ({host}) failed validation — check its DNS records, \
             then refresh it in the console (Settings → Custom domain)"
        )
    } else {
        format!(
            "this custom domain ({host}) is verifying — create its CNAME and TXT records, \
             then wait a little and refresh"
        )
    };
    Response::builder()
        .status(StatusCode::SERVICE_UNAVAILABLE)
        .header("retry-after", "30")
        .body(Body::from(body))
        .unwrap()
}

/// The browser telemetry script (F2 slice A): static, dependency-free,
/// minified. Catches `error`/`unhandledrejection` (deduped, at most 10 per
/// page load) and reports SPA navigations — never the initial load, which
/// the proxy already counts — to `/_outer/b` via `sendBeacon`.
const C_JS: &str = include_str!("c_js.js");

/// sha256 of [`C_JS`], hex-encoded (the cache-busting query value).
static C_JS_HASH: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| crate::auth::tokens::sha256_hex(C_JS)[..12].to_string());

/// The injected tag, cached whole (the hash above is fixed for the binary):
/// navigation responses copy these bytes without formatting per request.
static C_JS_TAG: std::sync::LazyLock<Vec<u8>> = std::sync::LazyLock::new(|| {
    format!(
        "<script src=\"/_outer/c.js?v={}\" defer></script>",
        &C_JS_HASH[..12]
    )
    .into_bytes()
});

fn c_js_tag() -> &'static [u8] {
    &C_JS_TAG
}

/// Serve [`C_JS`]: same bytes for every app host, any `v` value accepted
/// (the tag pins the deployed hash; stale pages keep working). Long-lived
/// and immutable: the bytes change only with the binary.
fn c_js_response() -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/javascript; charset=utf-8")
        .header("cache-control", "public, max-age=31536000, immutable")
        .body(Body::from(C_JS))
        .unwrap()
}

/// Insert the telemetry tag as the first child of `<head>` (or prepend it
/// when the page has none), mirroring [`crate::cookies::inject_cookie_shim`].
fn inject_telemetry_tag(html: &[u8], tag: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(html.len() + tag.len());
    match crate::cookies::find_head_insert(html) {
        Some(pos) => {
            out.extend_from_slice(&html[..pos]);
            out.extend_from_slice(tag);
            out.extend_from_slice(&html[pos..]);
        }
        None => {
            out.extend_from_slice(tag);
            out.extend_from_slice(html);
        }
    }
    out
}

/// Whether a script-directive token already allows an external script:
/// `'self'`, a host/scheme/wildcard source, or a nonce/hash source. Only
/// quoted `'self'`/nonce/hash keywords cover; `'unsafe-inline'` alone does
/// not (it gates inline scripts, never `src` loads), and neither does
/// `'strict-dynamic'` (handled by skipping the tag: without a matching
/// nonce our script can never run under it).
fn token_covers_external_script(token: &str) -> bool {
    if token.starts_with('\'') {
        let lower = token.to_ascii_lowercase();
        return lower == "'self'"
            || lower.starts_with("'nonce-")
            || lower.starts_with("'sha256-")
            || lower.starts_with("'sha384-")
            || lower.starts_with("'sha512-");
    }
    // Bare source: host, scheme, `*` or `data:`/`blob:` — all allow an
    // external script load.
    true
}

/// Whether any enforced `content-security-policy` on this response fails
/// the telemetry tag closed: a `strict-dynamic` token in the winning
/// script directive. Our tag carries no nonce, so under such a policy it
/// could never run; the proxy skips the tag and the page is untouched.
fn csp_blocks_telemetry(headers: &HeaderMap) -> bool {
    headers
        .get_all("content-security-policy")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .any(|policy| {
            let mut tokens: Option<Vec<String>> = None;
            for name in ["script-src-elem", "script-src", "default-src"] {
                let mut found = None;
                for dir in policy.split(';') {
                    let mut words = dir.split_whitespace();
                    if words
                        .next()
                        .is_some_and(|word| word.eq_ignore_ascii_case(name))
                    {
                        found = Some(words.map(str::to_string).collect());
                        break;
                    }
                }
                if found.is_some() {
                    tokens = found;
                    break;
                }
            }
            tokens.is_some_and(|tokens| {
                tokens
                    .iter()
                    .any(|token| token.eq_ignore_ascii_case("'strict-dynamic'"))
            })
        })
}

/// Whether the telemetry tag may land on this response: every enforced
/// CSP header must be valid UTF-8 (a non-UTF-8 policy is left byte-alone,
/// so the tag stays out rather than risk dropping the header), and no
/// policy may fail the tag closed under `strict-dynamic`.
fn csp_allows_telemetry_tag(headers: &HeaderMap) -> bool {
    headers
        .get_all("content-security-policy")
        .iter()
        .all(|value| value.to_str().is_ok())
        && !csp_blocks_telemetry(headers)
}

/// Append `'self'` to the winning script directive of one enforced policy,
/// or add `script-src 'self'` when the policy names no script directive.
/// The first of `script-src-elem`, `script-src`, `default-src` wins;
/// policies that already allow an external script stay untouched, and
/// nothing else is loosened.
fn allow_self_in_policy(policy: &str) -> String {
    let mut dirs: Vec<(String, Vec<String>)> = policy
        .split(';')
        .map(|dir| {
            let mut words = dir.split_whitespace();
            (
                words.next().unwrap_or("").to_string(),
                words.map(str::to_string).collect(),
            )
        })
        .collect();
    let mut winner: Option<usize> = None;
    for name in ["script-src-elem", "script-src", "default-src"] {
        if let Some(idx) = dirs
            .iter()
            .position(|(dir, _)| dir.eq_ignore_ascii_case(name))
        {
            winner = Some(idx);
            break;
        }
    }
    match winner {
        Some(idx) if dirs[idx].1.iter().any(|t| token_covers_external_script(t)) => {
            policy.to_string()
        }
        // Appending `'self'` to `default-src` would loosen `img-src`,
        // `connect-src`, `frame-src` and the rest: mint a `script-src`
        // instead and leave `default-src` byte-identical.
        Some(idx) if dirs[idx].0.eq_ignore_ascii_case("default-src") => {
            dirs.push(("script-src".to_string(), vec!["'self'".to_string()]));
            join_policy(&dirs)
        }
        Some(idx) => {
            dirs[idx].1.push("'self'".to_string());
            join_policy(&dirs)
        }
        None => {
            dirs.push(("script-src".to_string(), vec!["'self'".to_string()]));
            join_policy(&dirs)
        }
    }
}

fn join_policy(dirs: &[(String, Vec<String>)]) -> String {
    dirs.iter()
        .map(|(name, tokens)| {
            if tokens.is_empty() {
                name.clone()
            } else {
                format!("{name} {}", tokens.join(" "))
            }
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// Extend every enforced `content-security-policy` for a telemetry-injected
/// response (see [`allow_self_in_policy`]). Report-only policies never
/// block, so they stay alone.
fn allow_self_for_telemetry(headers: &mut HeaderMap) {
    // Belt and braces behind the injection gate: a non-UTF-8 policy is
    // never valid to rewrite, so leave every header byte-alone.
    if headers
        .get_all("content-security-policy")
        .iter()
        .any(|value| value.to_str().is_err())
    {
        return;
    }
    let policies: Vec<String> = headers
        .get_all("content-security-policy")
        .iter()
        .filter_map(|value| value.to_str().ok().map(str::to_string))
        .collect();
    if policies.is_empty() {
        return;
    }
    headers.remove("content-security-policy");
    for policy in &policies {
        let updated = allow_self_in_policy(policy);
        match axum::http::HeaderValue::from_str(&updated) {
            Ok(value) => {
                headers.append("content-security-policy", value);
            }
            Err(_) => {
                if let Ok(original) = axum::http::HeaderValue::from_str(policy) {
                    headers.append("content-security-policy", original);
                }
            }
        }
    }
}

/// The beacon body cap: larger events are refused with 413 before buffering
/// in full (`to_bytes` errors once the cap plus one byte arrives).
const BEACON_MAX_BYTES: usize = 16 * 1024;
/// Beacon rate limits: 600 events per hour per client IP, 10,000 per hour
/// per app. A flood from one IP trips its own budget without starving the
/// app's other visitors; the app budget bounds the shared-subject fallback
/// (no validated IP) and fleet-wide floods alike.
const BEACON_IP_LIMIT: u32 = 600;
const BEACON_APP_LIMIT: u32 = 10_000;

/// The beacon's empty answer: 204, `no-store` so nothing caches it.
fn beacon_no_content() -> Response {
    Response::builder()
        .status(StatusCode::NO_CONTENT)
        .header("cache-control", "no-store")
        .body(Body::empty())
        .unwrap()
}

/// Whether `origin` names `bare_host`: `scheme://host`, port-insensitive,
/// case-insensitive. The scheme and any path are ignored; only the host
/// must match.
fn origin_host_matches(origin: &str, bare_host: &str) -> bool {
    let after_scheme = origin.split("://").nth(1).unwrap_or(origin);
    let authority = after_scheme.split('/').next().unwrap_or(after_scheme);
    strip_port(authority).eq_ignore_ascii_case(bare_host)
}

/// Strip `?...` and `#...` off every URL-looking token (anything holding
/// `://`): ids and tokens in messages and stacks must never carry the
/// query or fragment.
fn scrub_url_query(text: &str) -> String {
    text.split_whitespace()
        .map(|token| {
            if !token.contains("://") && !token.starts_with('/') {
                return token;
            }
            match token.find(|c| ['?', '#'].contains(&c)) {
                Some(cut) => &token[..cut],
                None => token,
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Keep the first `max` characters (never splitting mid-character).
fn truncate_chars(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

/// `POST /_outer/b`: the browser telemetry beacon. Answered by the proxy,
/// never forwarded, never metered. Returns 204 on every success path
/// (recorded or dropped); 403 on a foreign origin, 401 on a gated app
/// without the unlock cookie, 413 past the body cap, 429 past a budget.
async fn beacon_submit(state: &ProxyState, app: &apps::App, req: Request) -> Response {
    let bare = request_host(&req)
        .map(|host| strip_port(&host).to_string())
        .unwrap_or_default();
    let headers = req.headers().clone();
    // Same-origin proof: `Sec-Fetch-Site: same-origin`, else the `Origin`
    // host must equal the request host.
    let same_site = headers
        .get("sec-fetch-site")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|site| site.eq_ignore_ascii_case("same-origin"));
    let origin_ok = same_site
        || headers
            .get("origin")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|origin| origin_host_matches(origin, &bare));
    if !origin_ok {
        return text(StatusCode::FORBIDDEN, "foreign origin");
    }
    // Only the attested client IP keys the per-IP budget: off the tunnel
    // (or with an invalid header) every client shares one subject per app,
    // so one flood cannot evade the budget by spoofing the header.
    let validated_ip: Option<String> = if state.behind_tunnel {
        cf_connecting_ip(&headers)
    } else {
        None
    };
    let now = apps::now_ms();
    // Cheap drops first: a gated, bot, or opted-out beacon burns no rate
    // budget. The 16 KiB body cap stays where it is, at read time below.
    if app.access_mode != crate::access::AccessMode::Open
        && !has_access_cookie(state, &headers, app, &bare)
    {
        return locked_plain();
    }
    let user_agent = headers
        .get("user-agent")
        .and_then(|value| value.to_str().ok());
    if is_bot_ua(user_agent) {
        return beacon_no_content();
    }
    if !app.browser_telemetry {
        return beacon_no_content();
    }
    let ip_subject = format!(
        "beacon-ip:{}:{}",
        app.id,
        validated_ip.as_deref().unwrap_or("_shared")
    );
    match limits::check_and_record(
        &state.pool,
        &ip_subject,
        "beacon-ip",
        BEACON_IP_LIMIT,
        3_600_000,
        now,
    )
    .await
    {
        Err(err) => {
            tracing::warn!(error = %format!("{err:#}"), "beacon ip rate-limit lookup failed");
            return text(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
        }
        Ok(Some(retry_after)) => {
            return Response::builder()
                .status(StatusCode::TOO_MANY_REQUESTS)
                .header("retry-after", retry_after.to_string())
                .header("content-type", "text/plain; charset=utf-8")
                .body(Body::from("too many beacon events; try again later"))
                .unwrap();
        }
        Ok(None) => {}
    }
    let app_subject = format!("beacon-app:{}", app.id);
    match limits::check_and_record(
        &state.pool,
        &app_subject,
        "beacon-app",
        BEACON_APP_LIMIT,
        3_600_000,
        now,
    )
    .await
    {
        Err(err) => {
            tracing::warn!(error = %format!("{err:#}"), "beacon app rate-limit lookup failed");
            return text(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
        }
        Ok(Some(retry_after)) => {
            return Response::builder()
                .status(StatusCode::TOO_MANY_REQUESTS)
                .header("retry-after", retry_after.to_string())
                .header("content-type", "text/plain; charset=utf-8")
                .body(Body::from("too many beacon events; try again later"))
                .unwrap();
        }
        Ok(None) => {}
    }
    let (_parts, body) = req.into_parts();
    let bytes = match axum::body::to_bytes(body, BEACON_MAX_BYTES + 1).await {
        Ok(bytes) if bytes.len() <= BEACON_MAX_BYTES => bytes,
        _ => return text(StatusCode::PAYLOAD_TOO_LARGE, "beacon too large"),
    };
    let event: serde_json::Value = match serde_json::from_slice(&bytes) {
        Ok(event) => event,
        Err(_) => return text(StatusCode::BAD_REQUEST, "bad beacon"),
    };
    match event.get("type").and_then(|kind| kind.as_str()) {
        Some("error") => {
            let message = event
                .get("message")
                .and_then(|message| message.as_str())
                .unwrap_or("unknown error");
            let message = truncate_chars(&scrub_url_query(message), 1000);
            let frame = event
                .get("stack")
                .and_then(|stack| stack.as_str())
                .map(|stack| truncate_chars(&scrub_url_query(stack), 4000));
            if let Err(err) =
                logs::record_browser_error(&state.pool, &app.id, &message, frame.as_deref(), now)
                    .await
            {
                tracing::warn!(slug = %app.slug, error = %format!("{err:#}"), "browser error record failed");
                return text(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
            }
            beacon_no_content()
        }
        Some("pageview") => {
            let path = event
                .get("path")
                .and_then(|path| path.as_str())
                .unwrap_or("");
            if !path.starts_with('/') {
                return beacon_no_content();
            }
            let page = path.split(['?', '#']).next().unwrap_or("");
            if page.is_empty()
                || page == "/_outer"
                || page.starts_with("/_outer/")
                || page == "/.well-known/cello/health"
            {
                return beacon_no_content();
            }
            let referrer = referrer_of(
                event
                    .get("referrer")
                    .and_then(|referrer| referrer.as_str())
                    .filter(|referrer| !referrer.is_empty()),
                &bare,
            );
            let ua = user_agent.unwrap_or("");
            let dims = PageviewDims {
                page: truncate_bytes(page.to_string(), MAX_TRAFFIC_KEY_BYTES),
                referrer,
                utm_source: utm_source_of(path),
                country: country_of(
                    headers
                        .get("cf-ipcountry")
                        .and_then(|value| value.to_str().ok()),
                ),
                device: device_of(ua).to_string(),
                browser: browser_of(ua).to_string(),
            };
            state
                .metrics
                .record_pageview(&app.id, dims.with(now, validated_ip.as_deref()));
            beacon_no_content()
        }
        _ => beacon_no_content(),
    }
}
/// The `/.outer/` or `/_outer/` suffix of an app-host path, if any:
/// proxy-owned pages (spec §4.2) and the browser-telemetry endpoints (F2)
/// that never reach the fleet — apps cannot serve either prefix.
fn outer_suffix(path: &str) -> Option<&str> {
    path.strip_prefix("/.outer/")
        .or_else(|| path.strip_prefix("/_outer/"))
        .filter(|rest| !rest.is_empty() && !rest.contains('/'))
}

/// The one reserved page Outer owns end to end on a hosted live app that
/// otherwise forwards to Noite's edge: the abuse report (spec §15.2) —
/// form, validation, per-IP quota, admin queue and crawl. Every other
/// reserved suffix on that host (`/.outer/access`, the gate forms and the
/// state pages) belongs to Noite's edge and forwards, and native apps keep
/// serving the whole [`outer_page`] set themselves.
fn product_owned_page(method: &str, path: &str) -> Option<&'static str> {
    match (method, outer_suffix(path)?) {
        ("GET" | "POST", "report") => Some("report"),
        _ => None,
    }
}

/// One proxy-owned page (spec §4.2, §15.2): the abuse report form, the
/// moderation state pages. Never forwarded, never metered: the caller
/// returns before the metering closure exists, like the expired page.
async fn outer_page(state: &ProxyState, app: &apps::App, suffix: &str, req: Request) -> Response {
    match (req.method().as_str(), suffix) {
        ("GET", "report") => report_form_page(),
        ("POST", "report") => report_submit(state, app, req).await,
        // The access gate's own unlock form: reachable on a locked app, so
        // it answers here with the other proxy-owned pages, before the gate.
        ("POST", "unlock") => unlock_submit(state, app, req).await,
        // The age gate's own confirm form: reachable on an adults-only app
        // even while the gates block it, like the unlock form above.
        ("POST", "age") => age_confirm_submit(state, app, req).await,
        ("GET", "held") => held_page(),
        ("GET", "suspended") => suspended_page(),
        ("GET", "paused") => paused_page(app.paused_reason.as_deref()),
        ("GET", "expired") => expired_outer_page(),
        // Browser telemetry (F2): the script serves on every app host and
        // the beacon answers here, never forwarded to the fleet. Other
        // methods on those suffixes are 405.
        ("GET", "c.js") => c_js_response(),
        ("POST", "b") => beacon_submit(state, app, req).await,
        (_, "c.js") | (_, "b") => text(StatusCode::METHOD_NOT_ALLOWED, "method not allowed"),
        _ => text(StatusCode::NOT_FOUND, "no such page"),
    }
}

/// Render one proxy-owned HTML page: `no-store` so the edge cannot outlive
/// an admin restore, `noindex` so the state pages never get indexed.
fn outer_html(status: StatusCode, title: &str, heading: &str, body: &str) -> Response {
    let page = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <title>{title}</title></head>\
         <body><main><h1>{heading}</h1>{body}</main></body></html>"
    );
    Response::builder()
        .status(status)
        .header("cache-control", "no-store")
        .header("x-robots-tag", "noindex, nofollow")
        .header("content-type", "text/html; charset=utf-8")
        .body(Body::from(page))
        .unwrap()
}

fn html_escape(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// `/.outer/report`: the abuse report form (spec §15.2), rate-limited on
/// submit. Reports queue in `moderation_check` with stage `report` for the
/// admin queue, and trigger a re-crawl of the app.
fn report_form_page() -> Response {
    outer_html(
        StatusCode::OK,
        "Report this app",
        "Report this app",
        "<p>If this app is phishing, abusive or otherwise harmful, tell us. \
         A human reviews every report.</p>\
         <form method=\"post\" action=\"/.outer/report\">\
         <p><label>What is wrong?<br><select name=\"reason\">\
         <option value=\"phishing\">Phishing or fake login</option>\
         <option value=\"profanity\">Hate or severe profanity</option>\
         <option value=\"spam\">Spam or scam</option>\
         <option value=\"abuse\">Abuse or harassment</option>\
         <option value=\"other\">Something else</option>\
         </select></label></p>\
         <p><label>What did you see?<br>\
         <textarea name=\"details\" rows=\"6\" cols=\"48\" required></textarea></label></p>\
         <p><button type=\"submit\">Send report</button></p></form>\
         <p>Prefer email? Write to abuse@outer.now.</p>",
    )
}

/// `POST /.outer/report`: validate, rate-limit per client IP, record the
/// `report` row (the admin queue reads it immediately), and kick off a
/// re-crawl when the hooks are wired. The sweep is the backstop: it crawls
/// every app with an unreviewed report newer than its last crawl.
async fn report_submit(state: &ProxyState, app: &apps::App, req: Request) -> Response {
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0);
    let client = client_ip(req.headers(), state.behind_tunnel, peer);
    let (_parts, body) = req.into_parts();
    let bytes = match axum::body::to_bytes(body, 16 * 1024).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return text(StatusCode::PAYLOAD_TOO_LARGE, "report too large");
        }
    };
    let fields = crawl::parse_form(&bytes);
    let (reason, details) = match crawl::normalize_report(
        fields.get("reason").map(String::as_str).unwrap_or(""),
        fields.get("details").map(String::as_str).unwrap_or(""),
    ) {
        Ok(pair) => pair,
        Err(msg) => {
            return outer_html(
                StatusCode::BAD_REQUEST,
                "Report not sent",
                "Report not sent",
                &format!(
                    "<p>{}</p><p><a href=\"/.outer/report\">Back to the form</a></p>",
                    html_escape(msg)
                ),
            );
        }
    };
    let per_hour = state
        .crawl_hooks
        .as_ref()
        .map(|hooks| hooks.cfg.reports_per_hour)
        .unwrap_or_else(|| CrawlConfig::default().reports_per_hour);
    let now = apps::now_ms();
    let subject = format!("report-ip:{}", client.as_deref().unwrap_or("unknown"));
    match limits::check_and_record(&state.pool, &subject, "report", per_hour, 3_600_000, now).await
    {
        Err(err) => {
            tracing::warn!(error = %format!("{err:#}"), "report rate-limit lookup failed");
            return text(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
        }
        Ok(Some(retry_after)) => {
            return Response::builder()
                .status(StatusCode::TOO_MANY_REQUESTS)
                .header("retry-after", retry_after.to_string())
                .header("content-type", "text/plain; charset=utf-8")
                .body(Body::from("too many reports; try again later"))
                .unwrap();
        }
        Ok(None) => {}
    }
    if let Err(err) = crawl::record_report(
        &state.pool,
        &app.id,
        app.last_deploy_sha.as_deref(),
        &reason,
        &details,
        now,
    )
    .await
    {
        tracing::warn!(slug = %app.slug, error = %format!("{err:#}"), "report record failed");
        return text(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
    }
    // Crawl the reported app right away when the hooks are wired (failures
    // fail open; the sweep retries). Without hooks the row still queues for
    // the admin and the sweep.
    if let Some(hooks) = state.crawl_hooks.clone() {
        if app.moderation_state == apps::ModerationState::Ok {
            let pool = state.pool.clone();
            let owned = app.clone();
            tokio::spawn(async move {
                let Some((fetch, page_root)) =
                    crawl::fetch_for(&owned, hooks.hosted.as_ref(), hooks.cfg.page_timeout)
                else {
                    return;
                };
                match crawl::crawl_app_at(
                    &pool,
                    &owned,
                    &fetch,
                    hooks.jev.as_ref(),
                    &hooks.cfg,
                    now,
                    &page_root,
                )
                .await
                {
                    Ok((_result, effects)) => {
                        crawl::apply_effects(&hooks.effects, &owned, &effects).await;
                    }
                    Err(err) => {
                        tracing::warn!(slug = %owned.slug, error = %format!("{err:#}"), "report-triggered crawl failed");
                    }
                }
            });
        }
    }
    outer_html(
        StatusCode::OK,
        "Report received",
        "Thanks — report received",
        "<p>A human reviews every report. If the app is harmful, it will be \
         held or suspended soon.</p>",
    )
}

/// A fenced app is being moved: the fleet must not be woken or forwarded to,
/// so the request is answered before any fleet contact. `retry-after` keeps
/// clients from hammering while the export holds the fence.
fn migrating_plain() -> Response {
    Response::builder()
        .status(StatusCode::SERVICE_UNAVAILABLE)
        .header("retry-after", "30")
        .header("cache-control", "no-store")
        .header("x-robots-tag", "noindex, nofollow")
        .header("content-type", "text/plain; charset=utf-8")
        .body(Body::from(
            "This app is being moved to another instance. Try again later.",
        ))
        .unwrap()
}

/// The gate's plain answer for non-navigation locked requests (assets, API
/// calls, anything without a navigation `Accept`): 401 text, `no-store` so
/// nothing caches the refusal, `noindex` so it never gets indexed.
fn locked_plain() -> Response {
    Response::builder()
        .status(StatusCode::UNAUTHORIZED)
        .header("cache-control", "no-store")
        .header("x-robots-tag", "noindex, nofollow")
        .header("content-type", "text/plain; charset=utf-8")
        .body(Body::from("This app is private."))
        .unwrap()
}

/// The gate's HTML answer for locked navigations (GET/HEAD with a navigation
/// `Accept`): 401 with the Outer-served lock page — the app's name, "This
/// app is private", one secret input and Unlock. Same-origin, no external
/// assets, strict CSP (the page carries no styles or scripts).
fn locked_page(app: &apps::App, next: &str, error: Option<&str>) -> Response {
    let page = crate::access::render_lock_page(
        app.name.as_deref().unwrap_or(&app.slug),
        app.access_mode,
        next,
        error,
    );
    Response::builder()
        .status(StatusCode::UNAUTHORIZED)
        .header("cache-control", "no-store")
        .header("x-robots-tag", "noindex, nofollow")
        .header(
            "content-security-policy",
            "default-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'",
        )
        .header("content-type", "text/html; charset=utf-8")
        .body(Body::from(page))
        .unwrap()
}

/// Whether `req` is a locked-app navigation: GET/HEAD with a navigation
/// `Accept`, the shape that gets the HTML lock page instead of the plain
/// 401.
fn wants_lock_page(req: &Request) -> bool {
    matches!(req.method().as_str(), "GET" | "HEAD")
        && crate::http::badge::accepts_html(req.headers())
}

/// The request's unlock cookie, if it holds a live one for this app on this
/// host: the right app, the current version, the request's host, unexpired,
/// valid MAC. Anything else — missing, moved from another app or host, stale
/// after a secret change, expired, forged — is locked. Recognition shares
/// [`crate::access::is_access_pair`] with the forward strip, so every
/// spelling the gate accepts is stripped before the app sees it.
fn has_access_cookie(state: &ProxyState, headers: &HeaderMap, app: &apps::App, host: &str) -> bool {
    let Some(key) = state.access_key.as_ref() else {
        // Fail closed: a gated app without a wired key never unlocks.
        return false;
    };
    let now = apps::now_ms();
    crate::access::access_cookie_values(headers).any(|value| {
        crate::access::verify_cookie(key, value, &app.id, app.access_version, now, host)
    })
}

/// `POST /.outer/unlock` (form-encoded): check the same-origin proof, then
/// the failure budgets, verify the secret off the async runtime under the
/// process-wide permit cap, and on success set the unlock cookie and 303
/// back to `next` (a validated same-host relative path, never an open
/// redirect). Failures re-render the lock page with 401 ("Wrong PIN" /
/// "Wrong password") and count against the budgets; spent budgets answer
/// 429 with a plain wait time and never check the hash.
async fn unlock_submit(state: &ProxyState, app: &apps::App, req: Request) -> Response {
    // Same-origin proof: `Sec-Fetch-Site: same-origin`, or — when the
    // browser omits it — an `Origin` equal to the request's own scheme and
    // host. Browsers always send `Origin` on form POSTs, so a missing or
    // foreign value is a cross-site auto-POST driving the victim's browser:
    // refuse before it spends the budget, writes a ledger row or mints a
    // cookie. Curl (no headers at all) is refused too: the unlock form the
    // page serves always posts same-origin.
    let fetch_site = req
        .headers()
        .get("sec-fetch-site")
        .and_then(|value| value.to_str().ok());
    let raw_host = request_host(&req).unwrap_or_default();
    let scheme = if state.behind_tunnel { "https" } else { "http" };
    let origin_ok = req
        .headers()
        .get("origin")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|origin| {
            origin
                .trim()
                .eq_ignore_ascii_case(&format!("{scheme}://{raw_host}"))
        });
    if fetch_site != Some("same-origin") && !origin_ok {
        return Response::builder()
            .status(StatusCode::FORBIDDEN)
            .header("cache-control", "no-store")
            .header("content-type", "text/plain; charset=utf-8")
            .body(Body::from("same-origin requests only"))
            .unwrap();
    }
    let Some(key) = state.access_key.clone() else {
        return text(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
    };
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0);
    let client = client_ip(req.headers(), state.behind_tunnel, peer);
    let (_parts, body) = req.into_parts();
    let bytes = match axum::body::to_bytes(body, 16 * 1024).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return Response::builder()
                .status(StatusCode::PAYLOAD_TOO_LARGE)
                .header("cache-control", "no-store")
                .header("content-type", "text/plain; charset=utf-8")
                .body(Body::from("unlock too large"))
                .unwrap();
        }
    };
    let fields = crawl::parse_form(&bytes);
    let secret = fields.get("secret").map(String::as_str).unwrap_or("");
    let next = fields
        .get("next")
        .map(|raw| crate::access::sanitize_next(raw))
        .unwrap_or("/");
    let now = apps::now_ms();
    match crate::access::check_attempt(
        &state.pool,
        client.as_deref(),
        &app.id,
        app.access_mode,
        now,
    )
    .await
    {
        Err(err) => {
            tracing::warn!(slug = %app.slug, error = %format!("{err:#}"), "unlock ledger lookup failed");
            return text(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
        }
        Ok(Err(retry_after)) => {
            return limited_response(retry_after);
        }
        Ok(Ok(())) => {}
    }
    // An open app has nothing to unlock (the gate lifted mid-form): go back.
    let Some(expected) = app.access_hash.as_deref() else {
        return redirect_next(next);
    };
    // One Argon2 verify at a time per permit, burst-wide: fail fast with
    // 429 when the cap is spent rather than queueing blocking-pool work.
    // The refusal records nothing: no failure happened.
    let Ok(_permit) = state.verify_permits.try_acquire() else {
        return limited_response(1);
    };
    if crate::access::verify_secret(expected, secret).await {
        // The cookie binds the request host (port already stripped), so the
        // live, preview and custom-domain scopes stay separate.
        let host = strip_port(&raw_host);
        let value = crate::access::mint_cookie(&key, &app.id, app.access_version, now, host);
        let location = axum::http::HeaderValue::from_str(next)
            .unwrap_or_else(|_| axum::http::HeaderValue::from_static("/"));
        Response::builder()
            .status(StatusCode::SEE_OTHER)
            .header("location", location)
            .header(
                "set-cookie",
                format!(
                    "{}={value}; Secure; HttpOnly; SameSite=Lax; Path=/; Max-Age={}",
                    crate::access::COOKIE_NAME,
                    crate::access::COOKIE_TTL_MS / 1000,
                ),
            )
            .header("cache-control", "no-store")
            .body(Body::empty())
            .unwrap()
    } else {
        if let Err(err) =
            crate::access::record_failure(&state.pool, client.as_deref(), &app.id, now).await
        {
            tracing::warn!(slug = %app.slug, error = %format!("{err:#}"), "unlock ledger record failed");
        }
        locked_page(app, next, Some("wrong"))
    }
}

/// The spent-budget answer: 429 with `Retry-After` seconds for clients and
/// the wait in whole minutes for humans ("Too many tries. Try again in N
/// minutes."), `no-store` so the edge never caches the refusal.
fn limited_response(retry_after: u64) -> Response {
    Response::builder()
        .status(StatusCode::TOO_MANY_REQUESTS)
        .header("retry-after", retry_after.to_string())
        .header("cache-control", "no-store")
        .header("content-type", "text/plain; charset=utf-8")
        .body(Body::from(format!(
            "Too many tries. Try again in {} minutes.",
            crate::access::retry_minutes(retry_after)
        )))
        .unwrap()
}

/// Back to the validated same-host path, after an unlock (or when the gate
/// lifted mid-form). The 303 keeps the browser on GET. The `Location`
/// builds fallibly: `sanitize_next` already rejects control bytes, and a
/// bad value falls back to `/` instead of panicking the connection.
fn redirect_next(next: &str) -> Response {
    let location = axum::http::HeaderValue::from_str(next)
        .unwrap_or_else(|_| axum::http::HeaderValue::from_static("/"));
    Response::builder()
        .status(StatusCode::SEE_OTHER)
        .header("location", location)
        .header("cache-control", "no-store")
        .body(Body::empty())
        .unwrap()
}

/// The age gate's plain answer for non-navigation requests on an
/// adults-only app (assets, API calls, anything without a navigation
/// signal): 403 JSON, `no-store` so nothing caches the refusal, `noindex`
/// so it never gets indexed.
fn age_plain() -> Response {
    Response::builder()
        .status(StatusCode::FORBIDDEN)
        .header("cache-control", "no-store")
        .header("x-robots-tag", "noindex, nofollow")
        .header("content-type", "application/json")
        .body(Body::from(
            "{\"error\":\"adults_only\",\"message\":\"This app is for adults (18+).\"}",
        ))
        .unwrap()
}

/// The age gate's HTML answer for navigations (status 200, so the address
/// bar keeps the app's URL): the Outer-served interstitial — the app's
/// name, "This app is for adults (18+)", one confirm button and Leave.
/// Same-origin, no external assets, strict CSP (the page carries no styles
/// or scripts).
fn age_page(app: &apps::App, next: &str) -> Response {
    let page = crate::age::render_age_page(app.name.as_deref().unwrap_or(&app.slug), next);
    Response::builder()
        .status(StatusCode::OK)
        .header("cache-control", "no-store")
        .header("x-robots-tag", "noindex, nofollow")
        .header(
            "content-security-policy",
            "default-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'",
        )
        .header("content-type", "text/html; charset=utf-8")
        .body(Body::from(page))
        .unwrap()
}

/// Whether `req` is an age-gate navigation: a `Sec-Fetch-Mode: navigate`
/// request (top-level document loads carry it; nested frame loads do too,
/// and both render a document), or — when the browser omits the Fetch
/// Metadata headers — a GET/HEAD asking for HTML. Anything else is an
/// asset, API or prefetch call and gets the plain 403.
fn wants_age_page(req: &Request) -> bool {
    if let Some(mode) = req
        .headers()
        .get("sec-fetch-mode")
        .and_then(|value| value.to_str().ok())
    {
        return mode.eq_ignore_ascii_case("navigate");
    }
    matches!(req.method().as_str(), "GET" | "HEAD")
        && crate::http::badge::accepts_html(req.headers())
}

/// The request's age cookie, if it holds a live confirmation for this app
/// on this host: the right app, the request's host, unexpired, valid MAC.
/// Anything else — missing, moved from another app or host, expired,
/// forged — is unconfirmed. Recognition shares [`crate::age::is_age_pair`]
/// with the forward strip, so every spelling the gate accepts is stripped
/// before the app sees it.
fn has_age_cookie(state: &ProxyState, headers: &HeaderMap, app: &apps::App, host: &str) -> bool {
    let Some(key) = state.age_key.as_ref() else {
        // Fail closed: an adults-only app without a wired key never confirms.
        return false;
    };
    let now = apps::now_ms();
    crate::age::age_cookie_values(headers)
        .any(|value| crate::age::verify_cookie(key, value, &app.id, now, host))
}

/// `POST /.outer/age` (form-encoded): check the same-origin proof, mint
/// the confirmation cookie for this app on this host and 303 back to `next`
/// (a validated same-host relative path, never an open redirect). There is
/// no secret to guess, so no failure budgets: a cross-site POST is refused
/// before it mints, like the unlock form.
async fn age_confirm_submit(state: &ProxyState, app: &apps::App, req: Request) -> Response {
    // Same-origin proof: `Sec-Fetch-Site: same-origin`, or — when the
    // browser omits it — an `Origin` equal to the request's own scheme and
    // host. Browsers always send `Origin` on form POSTs, so a missing or
    // foreign value is a cross-site auto-POST driving the victim's browser:
    // refuse before minting a cookie. Curl (no headers at all) is refused
    // too: the interstitial form the page serves always posts same-origin.
    let fetch_site = req
        .headers()
        .get("sec-fetch-site")
        .and_then(|value| value.to_str().ok());
    let raw_host = request_host(&req).unwrap_or_default();
    let scheme = if state.behind_tunnel { "https" } else { "http" };
    let origin_ok = req
        .headers()
        .get("origin")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|origin| {
            origin
                .trim()
                .eq_ignore_ascii_case(&format!("{scheme}://{raw_host}"))
        });
    if fetch_site != Some("same-origin") && !origin_ok {
        return Response::builder()
            .status(StatusCode::FORBIDDEN)
            .header("cache-control", "no-store")
            .header("content-type", "text/plain; charset=utf-8")
            .body(Body::from("same-origin requests only"))
            .unwrap();
    }
    let Some(key) = state.age_key.clone() else {
        return text(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
    };
    let (_parts, body) = req.into_parts();
    let bytes = match axum::body::to_bytes(body, 16 * 1024).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return Response::builder()
                .status(StatusCode::PAYLOAD_TOO_LARGE)
                .header("cache-control", "no-store")
                .header("content-type", "text/plain; charset=utf-8")
                .body(Body::from("confirm too large"))
                .unwrap();
        }
    };
    let fields = crawl::parse_form(&bytes);
    let next = fields
        .get("next")
        .map(|raw| crate::access::sanitize_next(raw))
        .unwrap_or("/");
    // The confirmation binds the request host (port already stripped), so
    // the live, preview and custom-domain scopes stay separate.
    let host = strip_port(&raw_host);
    let now = apps::now_ms();
    let value = crate::age::mint_cookie(&key, &app.id, now, host);
    let location = axum::http::HeaderValue::from_str(next)
        .unwrap_or_else(|_| axum::http::HeaderValue::from_static("/"));
    Response::builder()
        .status(StatusCode::SEE_OTHER)
        .header("location", location)
        .header(
            "set-cookie",
            format!(
                "{}={value}; Secure; HttpOnly; SameSite=Lax; Path=/; Max-Age={}",
                crate::age::COOKIE_NAME,
                crate::age::COOKIE_TTL_MS / 1000,
            ),
        )
        .header("cache-control", "no-store")
        .body(Body::empty())
        .unwrap()
}

/// The held interstitial (spec §15.2): 503 while the app is being reviewed.
fn held_page() -> Response {
    outer_html(
        StatusCode::SERVICE_UNAVAILABLE,
        "App under review",
        "This app is being reviewed",
        "<p>Outer flagged content on one of this app's pages and held it for \
         review. The owner has been emailed. Check back soon.</p>",
    )
}

/// The suspended interstitial (spec §15.2): 451, fleet stopped.
fn suspended_page() -> Response {
    outer_html(
        StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS,
        "App suspended",
        "This app is suspended",
        "<p>Outer suspended this app after flagging phishing or harmful \
         content. The owner has been emailed.</p>",
    )
}

/// The paused interstitial (spec §4.2): 503 with the pause reason.
fn paused_page(reason: Option<&str>) -> Response {
    let detail = match reason {
        Some(reason) => format!("<p>{}</p>", html_escape(reason)),
        None => "<p>The owner paused this app.</p>".to_string(),
    };
    outer_html(
        StatusCode::SERVICE_UNAVAILABLE,
        "App paused",
        "This app is paused",
        &detail,
    )
}

/// The stopped page (spec §3): 503, plain text, and the fleet never wakes.
/// A plan stop is the owner's to undo by re-upgrading; an operator stop says
/// nothing more than unavailable.
fn stopped_page(cause: crate::apps::serving::StopCause) -> Response {
    let body = match cause {
        crate::apps::serving::StopCause::Plan => {
            "This app is stopped because its owner's plan covers fewer apps. \
             The owner can reactivate it from outer.now."
        }
        crate::apps::serving::StopCause::Operator => "This app is unavailable.",
    };
    Response::builder()
        .status(StatusCode::SERVICE_UNAVAILABLE)
        .header("cache-control", "no-store")
        .header("content-type", "text/plain; charset=utf-8")
        .body(Body::from(body))
        .unwrap()
}

fn expired_outer_page() -> Response {
    outer_html(
        StatusCode::SERVICE_UNAVAILABLE,
        "App removed",
        "This app was removed for inactivity",
        "<p>The owner can restore it by signing in.</p>",
    )
}

/// One request header as text, for pageview classification: missing and
/// non-ASCII values read as absent (a crafted encoding never becomes a
/// storage key; [`crate::observe::metrics`] truncates the rest).
fn header_str<'h>(headers: &'h HeaderMap, name: &'static str) -> Option<&'h str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

/// Route `<slug>.<apps_domain>` — and Pro custom hostnames from `app_domain`
/// (spec §7.7) — to the app's fleet on loopback. Only `active` custom
/// domains forward; a `pending`/`failed` one gets a setup page explaining
/// what to do at its DNS provider, and an unknown host gets a 404.
pub async fn handle(state: ProxyState, mut req: Request) -> Response {
    let Some(raw_host) = request_host(&req) else {
        return text(StatusCode::NOT_FOUND, "no such app");
    };
    let bare = strip_port(&raw_host);
    // The second element marks a preview fleet: its synthetic identity
    // (preview key, ports, base visibility) flows through every use below,
    // while the app id stays the base app's for metrics and audit.
    let (app, is_preview) = match slug_for(bare, &state.apps_domain) {
        Some(slug) => match apps::get_by_slug(&state.pool, &slug).await {
            Ok(Some(app)) => (app, false),
            // A live preview's key (`foo--preview`) is not an app slug, so
            // the row lookup misses: resolve it to the preview fleet before
            // falling through to the rename redirect below.
            Ok(None) => match resolve_preview(&state.pool, &slug).await {
                Ok(Some(preview)) => (preview, true),
                Ok(None) => {
                    // A Noite flat preview host (`<slug-prefix>-p-<hash8>`)
                    // maps through the trusted noite-flagged app lookup,
                    // never a native fleet and never an open proxy.
                    let bases = crate::platform::edge::host_bases(
                        &state.apps_domain,
                        &state.platform_domain,
                    );
                    match crate::platform::edge::resolve_preview_host(&state.pool, bare, &bases)
                        .await
                    {
                        Ok(Some(preview)) => (preview, true),
                        Ok(None) => match apps::redirect_lookup(&state.pool, &slug).await {
                            // A renamed-away slug redirects to its new host;
                            // a plain-deleted (or never-existing) slug 404s.
                            Ok(Some(target)) => {
                                return redirect_to_slug(&state, &raw_host, &target, &req);
                            }
                            Ok(None) => return text(StatusCode::NOT_FOUND, "no such app"),
                            Err(err) => {
                                tracing::warn!(slug = %slug, error = %err, "redirect lookup failed");
                                return text(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
                            }
                        },
                        Err(err) => {
                            tracing::warn!(slug = %slug, error = %err, "noite preview lookup failed");
                            return text(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
                        }
                    }
                }
                Err(err) => {
                    tracing::warn!(slug = %slug, error = %err, "preview lookup failed");
                    return text(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
                }
            },
            Err(err) => {
                tracing::warn!(slug = %slug, error = %err, "app lookup failed");
                return text(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
            }
        },
        // Not an app host: maybe a Pro custom domain.
        None => match crate::apps::domains::resolve_active(&state.pool, bare).await {
            Ok(Some(app)) => (app, false),
            Ok(None) => {
                // A known-but-not-active domain gets a setup page; anything
                // else is exactly like a missing app host (spec §8.2).
                match crate::apps::domains::pending_status(&state.pool, bare).await {
                    Ok(Some(status)) => return domain_setup_page(bare, &status),
                    Ok(None) => return text(StatusCode::NOT_FOUND, "no such app"),
                    Err(err) => {
                        tracing::warn!(host = %bare, error = %format!("{err:#}"), "domain lookup failed");
                        return text(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
                    }
                }
            }
            Err(err) => {
                tracing::warn!(host = %bare, error = %format!("{err:#}"), "domain lookup failed");
                return text(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
            }
        },
    };
    // Cookie isolation applies on shared-domain hosts only (`<slug>` labels
    // under the apps domain, previews included): one registrable domain
    // means one app's `Domain` cookie would otherwise reach every other
    // app. Custom domains are their own sites and stay untouched.
    let shared = slug_for(bare, &state.apps_domain).is_some();
    // The one serving rule (`apps::serving`): expired beats suspended beats
    // held beats stopped beats paused. Read once here so the operator pages
    // and the liveness gates below answer from the same verdict.
    let serving = crate::apps::serving::decide(&app);
    // Inactive past its deadline (spec §7.8): the app stopped at expiry and
    // the whole host serves the `expired` page until activity during grace
    // restores it or grace lapses and the row is purged. Before every other
    // gate, so an expired app never wakes its fleet or serves a stale build.
    // `no-store`: the page must not outlive the restore on the edge.
    if serving == crate::apps::serving::Serving::Expired {
        return Response::builder()
            .status(StatusCode::SERVICE_UNAVAILABLE)
            .header("cache-control", "no-store")
            .header("content-type", "text/plain; charset=utf-8")
            .body(Body::from("This app was removed for inactivity"))
            .unwrap();
    }
    // Phase 3: a noite-flagged app's live host forwards to Noite's edge,
    // before the visitor gate runs, so the edge's hook (which calls this
    // process's decision server) sees the original cookie/path. Outer's own
    // serving state stays authoritative: a non-live app falls through to
    // the state pages below and never reaches the edge. A noite app with no
    // configured edge fails closed.
    //
    // The abuse report is the exception, and the ownership line is explicit:
    // `/.outer/report` is product-owned on every platform, so its GET/POST
    // answers here with the same form, validation, quota, admin queue and
    // hosted crawl (`crawl::fetch_for`). The other reserved pages on this
    // host (`/.outer/access` and the gate forms) are Noite-owned and still
    // forward.
    if app.platform == crate::platform::PlatformKind::Noite
        && serving == crate::apps::serving::Serving::Live
    {
        if let Some(suffix) = product_owned_page(req.method().as_str(), req.uri().path()) {
            return outer_page(&state, &app, suffix, req).await;
        }
        return forward_to_edge(&state, &app, req, &raw_host, bare).await;
    }
    // Proxy-owned pages (spec §4.2, §15.2): the abuse report form and the
    // moderation state pages. They never reach the fleet — apps cannot serve
    // the `/.outer/` prefix — and they answer before the liveness gates so a
    // report lands even while the app is building, held or stopped.
    let outer = outer_suffix(req.uri().path()).map(str::to_string);
    if let Some(suffix) = outer {
        return outer_page(&state, &app, &suffix, req).await;
    }
    // After-live moderation (spec §15.2) and the owner's stops (spec §3): a
    // held, suspended, stopped or paused app never wakes its fleet and never
    // serves the build. The pages are `no-store` so the edge cannot outlive
    // an admin restore or a re-upgrade, which flips the row and the very
    // next request forwards again.
    match serving {
        crate::apps::serving::Serving::Suspended => return suspended_page(),
        crate::apps::serving::Serving::Held => return held_page(),
        crate::apps::serving::Serving::Stopped(cause) => return stopped_page(cause),
        crate::apps::serving::Serving::Paused(reason) => return paused_page(Some(&reason)),
        crate::apps::serving::Serving::Live | crate::apps::serving::Serving::Expired => {}
    }
    // No successful deploy yet: never forward. A first deploy uploads before
    // its migrations apply, so a fleet can be awake on unmigrated code while
    // the migrate step is still running — forwarding would serve it. The
    // deploy marks `last_deploy_sha` only after the migrations succeed, so
    // this gate makes the upload-then-migrate order safe, without waking a
    // fleet for an app with nothing live.
    //
    // Previews gate on their own history instead: a preview with no
    // successful run yet has nothing uploaded for a fleet to serve.
    if is_preview {
        let ready = match crate::mcp::tools::latest_preview_deploy(&state.pool, &app.id).await {
            Ok(Some(row)) => row.status == "success",
            Ok(None) => false,
            Err(err) => {
                tracing::warn!(slug = %app.slug, error = %format!("{err:#}"), "preview deploy lookup failed");
                return text(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
            }
        };
        if !ready {
            return Response::builder()
                .status(StatusCode::SERVICE_UNAVAILABLE)
                .header("retry-after", "2")
                .body(Body::from("this preview is being built, try again"))
                .unwrap();
        }
    } else if app.last_deploy_sha.is_none() {
        return Response::builder()
            .status(StatusCode::SERVICE_UNAVAILABLE)
            .header("retry-after", "2")
            .body(Body::from("this app is being built, try again"))
            .unwrap();
    }
    if header_bytes(req.headers()) > MAX_HEADER_BYTES {
        return text(
            StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE,
            "headers too large",
        );
    }
    let is_unlisted = app.visibility == apps::Visibility::Unlisted;
    // A gated app answers the disallowing robots.txt whatever its
    // visibility, and crawlers carry no cookie: serve it before the gate.
    let access_gated = app.access_mode != crate::access::AccessMode::Open;
    // Cookie-gated is access-locked or adults-only: both vary the response
    // by cookie, so the robots disallow, the noindex and the no-store
    // treatment below cover both.
    let gated = access_gated || app.adults_only;
    if req.method() == axum::http::Method::GET
        && req.uri().path() == "/robots.txt"
        && (is_unlisted || gated)
    {
        return Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/plain")
            .header("x-robots-tag", "noindex, nofollow")
            .body(Body::from("User-agent: *\nDisallow: /\n"))
            .unwrap();
    }
    // The fleet health gate answers synthetically on every app host, gated
    // or open, without waking or proxying: the path used to fall through to
    // the fleet, leaking app content and waking the fleet for anonymous
    // requests. Internal health checks go direct to loopback, like the
    // platform `/health` route (`ok`).
    if req.uri().path() == "/.well-known/cello/health" {
        return Response::builder()
            .status(StatusCode::OK)
            .header("cache-control", "no-store")
            .header("content-type", "text/plain; charset=utf-8")
            .body(Body::from("ok"))
            .unwrap();
    }
    // Console capture claims its single-use token up front: a live token
    // for this host unlocks the render below AND skips the gate, so
    // `look_at_app` screenshots see the unlocked app. The header never
    // reaches upstream either way (stripped in the forward loop).
    let look_armed = req
        .headers()
        .get(LOOK_HEADER)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|token| state.look_tokens.claim(bare, token));
    // Pro access gate: every host that serves the app (live, preview and
    // custom domains), every method and path, assets included. Outer's own
    // traffic skips it: the `/.outer/*` pages above (report, held/suspended
    // and unlock), the synthetic health gate above, a live look-token
    // render, and the robots answer above. Machine webhook calls skip it
    // too: Stripe POSTs to `/webhooks/stripe`, which cannot fill the unlock
    // form (see [`crate::access::is_webhook_bypass`]). The bypass only
    // forwards — no cookie is granted or minted, and the app must verify
    // the provider's signature itself. Locked requests never wake the
    // fleet: the gate answers before `ensure_awake`. The cookie binds the
    // request host, so live, preview and custom-domain scopes stay separate.
    let webhook_bypass = crate::access::is_webhook_bypass(req.method(), req.uri().path());
    if access_gated
        && !look_armed
        && !webhook_bypass
        && !has_access_cookie(&state, req.headers(), &app, bare)
    {
        if wants_lock_page(&req) {
            let raw = req
                .uri()
                .path_and_query()
                .map(|pq| pq.as_str())
                .unwrap_or("/");
            let next = crate::access::sanitize_next(raw);
            return locked_page(&app, next, None);
        }
        return locked_plain();
    }
    // Adults-only gate: after the access gate (a private app still unlocks
    // first), on every host that serves the app, with no bypass for preview
    // hosts, owner/collaborator views or console captures — one predictable
    // rule. Unconfirmed navigations get the interstitial (status 200, so
    // the address bar keeps the app's URL); anything else gets the plain
    // 403. Confirmed requests never wake the fleet here either: the gate
    // answers before `ensure_awake`.
    if app.adults_only && !has_age_cookie(&state, req.headers(), &app, bare) {
        if wants_age_page(&req) {
            let raw = req
                .uri()
                .path_and_query()
                .map(|pq| pq.as_str())
                .unwrap_or("/");
            let next = crate::access::sanitize_next(raw);
            return age_page(&app, next);
        }
        return age_plain();
    }
    // A gated response is never indexed either, whatever the visibility.
    let noindex = is_unlisted || gated;
    if is_preview {
        if let Err(err) = state.fleets.ensure_awake_preview(&state.pool, &app).await {
            if let Some(crate::apps::migration::WriteDenied::Migrating { .. }) =
                err.downcast_ref::<crate::apps::migration::WriteDenied>()
            {
                return migrating_plain();
            }
            tracing::warn!(slug = %app.slug, error = %err, "preview wake failed");
            return Response::builder()
                .status(StatusCode::SERVICE_UNAVAILABLE)
                .header("retry-after", "2")
                .body(Body::from("this preview is starting, try again"))
                .unwrap();
        }
        touch_preview_once(&state, &app.slug, &app.id).await;
    } else if let Err(err) = state.fleets.ensure_awake(&state.pool, &app).await {
        // A fence refuses the wake before any fleet contact; answer with the
        // migration notice instead of the generic starting page.
        if let Some(crate::apps::migration::WriteDenied::Migrating { .. }) =
            err.downcast_ref::<crate::apps::migration::WriteDenied>()
        {
            return migrating_plain();
        }
        tracing::warn!(slug = %app.slug, error = %err, "wake failed");
        return Response::builder()
            .status(StatusCode::SERVICE_UNAVAILABLE)
            .header("retry-after", "2")
            .body(Body::from("this app is starting, try again"))
            .unwrap();
    } else {
        touch_once(&state, &app.id).await;
    }

    // The Free badge (Contract 2): the owner's live plan, read from the same
    // `user` row every other Pro gate uses — no cache, so a plan change
    // (upgrade webhook, downgrade) flips the very next page. Only GETs that
    // accept HTML can get a badge, so assets and API calls skip the lookup.
    // A lookup failure serves without the badge rather than risking one on
    // a Pro page.
    let wants_page = req.method() == axum::http::Method::GET && badge::accepts_html(req.headers());
    let badge: Option<Vec<u8>> = if !wants_page {
        None
    } else {
        match crate::apps::always_on::owner_plan(&state.pool, &app.owner_id).await {
            Ok(plan) if plan != "pro" => Some(badge::badge_snippet(&app.slug)),
            Ok(_) => None,
            Err(err) => {
                tracing::warn!(slug = %app.slug, error = %format!("{err:#}"), "badge plan lookup failed; serving without badge");
                None
            }
        }
    };
    // Browser telemetry (F2): navigations on opted-in apps carry the cached
    // script tag; anything else (assets, API calls, opted-out apps) injects
    // nothing and keeps the legacy framing exactly.
    let telemetry_tag: Option<&[u8]> = if app.browser_telemetry && wants_page {
        Some(c_js_tag())
    } else {
        None
    };
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0);
    let upgrade = wants_upgrade(req.headers());
    let is_head = req.method() == axum::http::Method::HEAD;
    let cf_ip = cf_connecting_ip(req.headers());
    let client_ip = client_ip(req.headers(), state.behind_tunnel, peer);
    // Grabbed before the request is split: the future resolves once the
    // handshake completes, after the 101 goes back downstream.
    let server_upgrade = if upgrade {
        Some(hyper::upgrade::on(&mut req))
    } else {
        None
    };
    let (mut parts, body) = req.into_parts();
    let path = parts
        .uri
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/");
    // Outer's own traffic is never app usage: the cello health gate the
    // wake path probes directly is excluded even when it arrives here.
    let raw_path = parts.uri.path();
    let metered = raw_path != "/.well-known/cello/health";
    // A pageview candidate from the head just split off: the cheap checks
    // (method, document signal, path, bot) run once here, the 2xx gate at
    // record time. Non-candidates allocate nothing.
    let pageview = classify_pageview(
        parts.method.as_str(),
        path,
        &raw_host,
        PageviewHeaders {
            sec_fetch_dest: header_str(&parts.headers, "sec-fetch-dest"),
            accept: header_str(&parts.headers, "accept"),
            referer: header_str(&parts.headers, "referer"),
            user_agent: header_str(&parts.headers, "user-agent"),
            country: header_str(&parts.headers, "cf-ipcountry"),
        },
    );
    // Recorded iff forwarded: only requests that reach the fleet's port
    // (or fail connecting to it) count. Outer's synthetic answers above
    // return before this closure can run. Pageviews additionally need the
    // 2xx the classification could not see yet.
    let meter = |status: u16, latency_ms: u64, bytes_out: u64| {
        if !metered {
            return;
        }
        let now_ms = apps::now_ms();
        state.metrics.record(RequestRecord {
            now_ms,
            app_id: &app.id,
            path: raw_path,
            status,
            latency_ms,
            bytes_out,
            client_ip: client_ip.as_deref(),
        });
        if is_pageview_status(status) {
            if let Some(dims) = pageview.as_ref() {
                state
                    .metrics
                    .record_pageview(&app.id, dims.with(now_ms, client_ip.as_deref()));
            }
        }
    };
    // Hosted rows forward through Noite before this point; a native row
    // without a port is an internal routing bug, never a served request.
    let Some(port) = app.port else {
        return text(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
    };
    let uri = format!("http://127.0.0.1:{port}{path}");
    let mut outbound = hyper::Request::builder()
        .method(parts.method)
        .uri(uri)
        .version(axum::http::Version::HTTP_11);
    // Collected up front: every name this request's `Connection` nominates
    // is hop-by-hop for this hop, alongside the fixed list.
    let nominated = connection_tokens(&parts.headers);
    // Claimed up front (before the access gate): a live token additionally
    // asks for an identity body so the recorder can be injected below. The
    // header never reaches upstream either way (skipped in the loop).
    let badge_identity = badge.is_some() && badge::accepts_html(&parts.headers);
    // The gate cookies are Outer's, never the app's: drop those pairs. The
    // shared [`crate::access::forwarded_cookie`] plus the age strip below
    // recognize exactly the spellings the gates accept, so a cookie that
    // unlocks or confirms is always stripped before the app sees it.
    crate::age::strip_age_cookie(&mut parts.headers);
    let fwd_cookie: Option<String> = crate::access::forwarded_cookie(&parts.headers);
    // On a shared-domain host only `__Host-` cookies travel on: `__Host-o`
    // pairs map back to the names the app set, platform cookies stay
    // stripped, and everything else — including any `Domain` cookie another
    // app tossed, which can never carry a `__Host-` name — is dropped before
    // the app sees it. Custom-domain hosts forward the gate-stripped value
    // untouched.
    let fwd_cookie = if shared {
        fwd_cookie.and_then(|merged| crate::cookies::isolate_request_cookies(&merged))
    } else {
        fwd_cookie
    };
    for (name, value) in parts.headers.iter() {
        if *name == axum::http::header::HOST {
            continue;
        }
        if is_forwarded_spoof(name) {
            continue;
        }
        // Spoofable off the tunnel, attested on it (re-added below only
        // when valid): never forward what the client sent.
        if name.as_str() == "cf-connecting-ip" {
            continue;
        }
        // The console-capture token is ours: never forward it, valid or not.
        if name.as_str() == LOOK_HEADER {
            continue;
        }
        // The gate cookie is re-added below without its pair (see
        // `fwd_cookie`); skip every client `Cookie` header here.
        if *name == axum::http::header::COOKIE {
            continue;
        }
        // With a live token the recorder needs plain HTML below, as does
        // the Free badge on an HTML-accepting request, so the client's
        // encoding preference is replaced by identity.
        if (look_armed || badge_identity || telemetry_tag.is_some())
            && name == axum::http::header::ACCEPT_ENCODING
        {
            continue;
        }
        // A Free navigation's body is plan-dependent: a 304 would let the
        // client reuse a page decorated for an earlier plan (a Pro page
        // cached before a downgrade), so always fetch the full page. A
        // telemetry-injected navigation is decorated too (the tag lands in
        // the body), so conditionals go the same way. Shared-domain pages
        // carry the cookie shim, whose responses never keep upstream
        // validators; a validator the client still holds can only come from
        // an older proxy that kept them on a shimmed (and possibly
        // truncated) page, so a 304 must never revive that copy.
        if (badge_identity || telemetry_tag.is_some() || (shared && wants_page))
            && (*name == axum::http::header::IF_NONE_MATCH
                || *name == axum::http::header::IF_MODIFIED_SINCE)
        {
            continue;
        }
        if (is_hop_by_hop(name.as_str()) || nominated.iter().any(|t| t == name.as_str()))
            && !(upgrade
                && (*name == axum::http::header::UPGRADE
                    || *name == axum::http::header::CONNECTION))
        {
            continue;
        }
        outbound = outbound.header(name, value);
    }
    // Fresh chain: client-supplied `x-forwarded-for` was dropped above, so
    // upstream sees exactly one value: the attested client IP behind the
    // tunnel, else the real peer IP.
    if let Some(ip) = client_ip.as_deref() {
        outbound = outbound.header("x-forwarded-for", ip);
    }
    if state.behind_tunnel {
        if let Some(cf) = cf_ip {
            outbound = outbound.header("cf-connecting-ip", cf);
        }
    }
    outbound = outbound.header("x-forwarded-host", raw_host).header(
        "x-forwarded-proto",
        if state.behind_tunnel { "https" } else { "http" },
    );
    if look_armed || badge_identity || telemetry_tag.is_some() {
        outbound = outbound.header(axum::http::header::ACCEPT_ENCODING, "identity");
    }
    // The visitor's other cookies, without the gate pair (see `fwd_cookie`).
    if let Some(cookie) = fwd_cookie {
        outbound = outbound.header(axum::http::header::COOKIE, cookie);
    }
    let outbound = match outbound.body(body) {
        Ok(req) => req,
        Err(_) => return text(StatusCode::BAD_GATEWAY, "app unavailable"),
    };
    // Proxy-observed latency: time to response headers (or to the send
    // failing), excluding the fleet wake above.
    let upstream_start = Instant::now();
    let mut upstream = match state.client.request(outbound).await {
        Ok(res) => res,
        Err(err) => {
            tracing::warn!(slug = %app.slug, error = %err, "upstream connect failed");
            meter(
                StatusCode::BAD_GATEWAY.as_u16(),
                upstream_start.elapsed().as_millis() as u64,
                0,
            );
            return text(StatusCode::BAD_GATEWAY, "app unavailable");
        }
    };
    if upgrade && upstream.status() == StatusCode::SWITCHING_PROTOCOLS {
        if let Some(server_upgrade) = server_upgrade {
            let client_upgrade = hyper::upgrade::on(&mut upstream);
            tokio::spawn(async move {
                let (server, client) = tokio::join!(server_upgrade, client_upgrade);
                let (Ok(server), Ok(client)) = (server, client) else {
                    return;
                };
                let mut server = hyper_util::rt::TokioIo::new(server);
                let mut client = hyper_util::rt::TokioIo::new(client);
                let _ = tokio::io::copy_bidirectional(&mut server, &mut client).await;
            });
            meter(
                StatusCode::SWITCHING_PROTOCOLS.as_u16(),
                upstream_start.elapsed().as_millis() as u64,
                0,
            );
            return from_upstream(upstream, noindex, gated, shared);
        }
    }
    if look_armed {
        // A 101 took the upgrade branch above, so this is a plain response:
        // buffer it bounded, inject the recorder or a skip marker, fix the
        // length. The body only ever changes on this tokened request.
        let status = upstream.status();
        let bytes_out = response_bytes(&upstream);
        let latency_ms = upstream_start.elapsed().as_millis() as u64;
        let response = look_response(upstream, noindex, gated, badge.as_deref(), shared).await;
        meter(status.as_u16(), latency_ms, bytes_out);
        return response;
    }
    if shared {
        // Cookie isolation: host-locked `Set-Cookie` rewriting always, plus
        // the client shim on plain-HTML identity bodies. Custom-domain hosts
        // keep the badge path below byte-identical.
        let status = upstream.status();
        let bytes_out = response_bytes(&upstream);
        let latency_ms = upstream_start.elapsed().as_millis() as u64;
        let response = isolated_response(
            upstream,
            noindex,
            gated,
            badge.as_deref(),
            telemetry_tag,
            is_head,
        )
        .await;
        meter(status.as_u16(), latency_ms, bytes_out);
        return response;
    }
    if badge.is_some() || telemetry_tag.is_some() {
        // Custom-domain hosts: the badge and/or the telemetry tag ride a
        // bounded head prefix; headers and cookies otherwise pass through
        // untouched. Everything else passes through exactly as before.
        let status = upstream.status();
        let bytes_out = response_bytes(&upstream);
        let latency_ms = upstream_start.elapsed().as_millis() as u64;
        let response = custom_response(
            upstream,
            noindex,
            gated,
            badge.as_deref(),
            telemetry_tag,
            is_head,
        )
        .await;
        meter(status.as_u16(), latency_ms, bytes_out);
        return response;
    }
    let status = upstream.status();
    let bytes_out = response_bytes(&upstream);
    let latency_ms = upstream_start.elapsed().as_millis() as u64;
    let response = from_upstream(upstream, noindex, gated, false);
    meter(status.as_u16(), latency_ms, bytes_out);
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use axum::body::to_bytes;
    use axum::routing::Router;
    use tower::ServiceExt;

    struct FakeFleet {
        addr: SocketAddr,
        hits: Arc<AtomicUsize>,
    }

    /// Tiny axum app as the fake fleet: healthy at the cello gate (so the
    /// manager's pre-start probe passes and no cello spawns), echoing the
    /// request as JSON everywhere else.
    async fn start_fake_fleet() -> FakeFleet {
        let hits = Arc::new(AtomicUsize::new(0));
        let echoed = hits.clone();
        let app = Router::new()
            .route(
                "/.well-known/cello/health",
                axum::routing::get(|| async { "ok" }),
            )
            .route(
                "/nominated",
                axum::routing::get(|| async {
                    Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "text/plain")
                        .header("connection", "x-resp-secret")
                        .header("x-resp-secret", "leak")
                        .body(Body::from("nominated"))
                        .unwrap()
                }),
            )
            .route(
                "/look-html",
                axum::routing::get(|req: Request| async move {
                    // Tells the test what the proxy forwarded: the encoding
                    // it asked for, and whether the capture token leaked.
                    let encoding = req
                        .headers()
                        .get(axum::http::header::ACCEPT_ENCODING)
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or("");
                    let leaked = req.headers().contains_key(LOOK_HEADER);
                    let page = format!(
                        "<html><head><title>T</title></head><body>hi<!--ae:{encoding} leaked:{leaked}--></body></html>"
                    );
                    Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "text/html; charset=utf-8")
                        .body(Body::from(page))
                        .unwrap()
                }),
            )
            .route(
                "/look-csp",
                axum::routing::get(|| async {
                    Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "text/html")
                        .header("content-security-policy", "script-src 'self'")
                        .body(Body::from("<html><head></head><body>csp</body></html>"))
                        .unwrap()
                }),
            )
            .route(
                "/telemetry-csp",
                axum::routing::get(|| async {
                    Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "text/html")
                        .header("content-security-policy", "default-src 'none'")
                        .body(Body::from("<html><head></head><body>csp</body></html>"))
                        .unwrap()
                }),
            )
            .route(
                "/telemetry-strict",
                axum::routing::get(|| async {
                    Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "text/html")
                        .header(
                            "content-security-policy",
                            "script-src 'self' 'strict-dynamic'",
                        )
                        .body(Body::from("<html><head></head><body>strict</body></html>"))
                        .unwrap()
                }),
            )
            .route(
                "/telemetry-bin-csp",
                axum::routing::get(|| async {
                    Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "text/html")
                        .header(
                            "content-security-policy",
                            axum::http::HeaderValue::from_bytes(b"script-src \xff")
                                .unwrap(),
                        )
                        .body(Body::from("<html><head></head><body>bin</body></html>"))
                        .unwrap()
                }),
            )
            .route(
                "/look-csp-ok",
                axum::routing::get(|| async {
                    Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "text/html")
                        .header(
                            "content-security-policy",
                            "script-src 'self' 'unsafe-inline'",
                        )
                        .body(Body::from("<html><head></head><body>csp</body></html>"))
                        .unwrap()
                }),
            )
            .route(
                "/look-big",
                axum::routing::get(|| async {
                    let mut page =
                        String::with_capacity(MAX_LOOK_HTML_BYTES + 1024);
                    page.push_str("<html><head></head><body>");
                    while page.len() < MAX_LOOK_HTML_BYTES + 1000 {
                        page.push('x');
                    }
                    page.push_str("</body></html>");
                    Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "text/html")
                        .body(Body::from(page))
                        .unwrap()
                }),
            )
            .route(
                "/look-gzip",
                axum::routing::get(|| async {
                    // Opaque bytes under a content-encoding: the proxy must
                    // never edit encoded bodies, only pass them through.
                    Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "text/html")
                        .header("content-encoding", "gzip")
                        .body(Body::from("opaque-not-really-gzip"))
                        .unwrap()
                }),
            )
            .route(
                "/cookie-set",
                axum::routing::get(|| async {
                    // An app setting a cross-host cookie the old way: the
                    // proxy must host-lock it before it reaches the browser.
                    Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "text/html; charset=utf-8")
                        .header(
                            "set-cookie",
                            "sid=abc; Domain=outer.test; Path=/app; HttpOnly; SameSite=Lax",
                        )
                        .header("set-cookie", "__Host-x=1; Path=/; Secure")
                        .body(Body::from("<html><head><title>C</title></head><body>cook</body></html>"))
                        .unwrap()
                }),
            )
            .route(
                "/asset.css",
                axum::routing::get(|| async {
                    Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "text/css")
                        .body(Body::from("body{color:red}"))
                        .unwrap()
                }),
            )
            .route(
                // A cacheable asset AND page: the upstream claims a long
                // public max-age (plus an ETag and an upstream `Vary`), so
                // the gate tests can pin the no-store override downstream.
                "/cacheable",
                axum::routing::get(|| async {
                    Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "text/css")
                        .header("cache-control", "public, max-age=3600")
                        .header("etag", "\"css-v1\"")
                        .header("vary", "Accept-Encoding")
                        .body(Body::from("body{color:red}"))
                        .unwrap()
                }),
            )
            .route(
                "/cacheable-html",
                axum::routing::get(|| async {
                    Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "text/html; charset=utf-8")
                        .header("cache-control", "public, max-age=3600")
                        .header("etag", "\"html-v1\"")
                        .body(Body::from("<html><head></head><body>hi</body></html>"))
                        .unwrap()
                }),
            )
            .route(
                "/pixel.png",
                axum::routing::get(|| async {
                    Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "image/png")
                        .body(Body::from("PNG-DATA"))
                        .unwrap()
                }),
            )
            .route(
                "/slow-html",
                axum::routing::get(|| async {
                    // First chunk now, the rest after a beat: proves the
                    // response path streams instead of buffering the page.
                    // The head element lands in the first chunk, so the
                    // cookie shim injects into the prefix while the tail is
                    // still upstream.
                    use futures::stream::StreamExt as _;
                    let first = futures::stream::once(async {
                        Ok::<_, std::io::Error>(bytes::Bytes::from_static(
                            b"<html><head></head><body>slow-",
                        ))
                    });
                    let rest = futures::stream::once(async {
                        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
                        Ok::<_, std::io::Error>(bytes::Bytes::from_static(
                            b"-tail</body></html>",
                        ))
                    });
                    Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "text/html")
                        .body(Body::from_stream(first.chain(rest)))
                        .unwrap()
                }),
            )
            .route(
                "/sized-slow-html",
                axum::routing::get(|| async {
                    // `/slow-html` with a declared length and validators,
                    // like a static-asset server: the injected prefix must
                    // drop both, or clients stop reading at the old length.
                    use futures::stream::StreamExt as _;
                    let first = futures::stream::once(async {
                        Ok::<_, std::io::Error>(bytes::Bytes::from_static(
                            b"<html><head></head><body>slow-",
                        ))
                    });
                    let rest = futures::stream::once(async {
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                        Ok::<_, std::io::Error>(bytes::Bytes::from_static(
                            b"-tail</body></html>",
                        ))
                    });
                    Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "text/html")
                        .header("content-length", "49")
                        .header("etag", "\"v1\"")
                        .header("last-modified", "Mon, 07 Dec 2026 00:00:00 GMT")
                        .body(Body::from_stream(first.chain(rest)))
                        .unwrap()
                }),
            )
            .route(
                "/not-modified",
                axum::routing::get(|| async {
                    Response::builder()
                        .status(StatusCode::NOT_MODIFIED)
                        .body(Body::empty())
                        .unwrap()
                }),
            )
            .route(
                "/etag-html",
                // A cacheable page: 304 when the client's validator matches.
                axum::routing::get(|req: Request| async move {
                    if req.headers().get("if-none-match").is_some_and(|v| v == "\"v1\"") {
                        return Response::builder()
                            .status(StatusCode::NOT_MODIFIED)
                            .header("etag", "\"v1\"")
                            .body(Body::empty())
                            .unwrap();
                    }
                    Response::builder()
                        .header("content-type", "text/html")
                        .header("etag", "\"v1\"")
                        .header("last-modified", "Mon, 26 Oct 2026 10:00:00 GMT")
                        .header("cache-control", "public, max-age=600")
                        .body(Body::from("<html><body>cached</body></html>"))
                        .unwrap()
                }),
            )
            .fallback(move |req: Request| {
                let echoed = echoed.clone();
                async move {
                    echoed.fetch_add(1, Ordering::SeqCst);
                    let (parts, body) = req.into_parts();
                    let bytes = to_bytes(body, 1024 * 1024).await.unwrap();
                    // Joined per name: a proxied duplicate (e.g. a spoofed
                    // `x-forwarded-proto` next to the proxy's own) stays
                    // visible instead of collapsing last-wins.
                    let headers = parts
                        .headers
                        .keys()
                        .map(|name| {
                            let joined = parts
                                .headers
                                .get_all(name)
                                .iter()
                                .map(|value| value.to_str().unwrap_or(""))
                                .collect::<Vec<_>>()
                                .join(", ");
                            (name.to_string(), serde_json::Value::String(joined))
                        })
                        .collect::<serde_json::Map<String, serde_json::Value>>();
                    let payload = serde_json::json!({
                        "method": parts.method.to_string(),
                        "path": parts.uri.path(),
                        "query": parts.uri.query().unwrap_or(""),
                        "headers": headers,
                        "body": String::from_utf8_lossy(&bytes).into_owned(),
                    })
                    .to_string();
                    Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "application/json")
                        .header("connection", "close")
                        .body(Body::from(payload))
                        .unwrap()
                }
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        FakeFleet { addr, hits }
    }

    struct Fixture {
        pool: sqlx::SqlitePool,
        _dir: tempfile::TempDir,
    }

    async fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("outer.sqlite"))
            .await
            .unwrap();
        sqlx::query("INSERT INTO user (id, email, lastActiveAt, createdAt, updatedAt) VALUES ('a1', 'o@example.com', 0, 0, 0)")
            .execute(&pool)
            .await
            .unwrap();
        Fixture { pool, _dir: dir }
    }

    async fn insert_app(
        pool: &sqlx::SqlitePool,
        id: &str,
        slug: &str,
        port: u16,
        visibility: &str,
    ) {
        // Fixture apps are live: `last_deploy_sha` set, so the not-live
        // gate passes and requests forward. The new test below NULLs it to
        // pin the building-page behavior.
        sqlx::query(
        "INSERT INTO app (id, slug, owner_id, uid, port, internal_port, visibility, last_activity_at, created_at, last_deploy_sha) \
         VALUES (?, ?, 'a1', (SELECT COALESCE(MAX(uid), 200000) + 1 FROM app), ?, ?, ?, 0, 1000, '0123456789abcdef0123456789abcdef01234567')",
        )
        .bind(id)
        .bind(slug)
        .bind(i64::from(port))
        .bind(i64::from(port) + 10000)
        .bind(visibility)
        .execute(pool)
        .await
        .unwrap();
    }

    fn manager(data: &std::path::Path) -> FleetManager {
        FleetManager::new(crate::fleet::manager::ManagerSettings {
            data_dir: data.to_path_buf(),
            cello_bin: "cello".to_string(),
            storage: crate::fleet::manager::FleetStorage {
                endpoint: "https://example.com".to_string(),
                region: "auto".to_string(),
                bucket: "outer-dev".to_string(),
                credentials: crate::store::credentials::CredentialSource::Static {
                    access_key_id: "key".to_string(),
                    secret_access_key: "secret".to_string(),
                },
            },
            cgroups: None,
            memory_max_bytes: 0,
            cpu_max: "50000 100000".to_string(),
            sleep_after: Duration::from_secs(60),
            credential_refresh_after: Duration::from_secs(6 * 86400),
            wake_timeout: Duration::from_secs(5),
            wake_concurrency: 4,
            secrets_key: crate::secrets::SecretsKey::test_key(),
            always_on_max: 10,
            preview_max: 20,
        })
    }

    fn router(state: ProxyState) -> Router {
        Router::new().fallback(move |req: Request| handle(state.clone(), req))
    }

    async fn body_text(res: Response) -> (StatusCode, HeaderMap, String) {
        let (parts, body) = res.into_parts();
        let bytes = to_bytes(body, 1024 * 1024).await.unwrap();
        (
            parts.status,
            parts.headers,
            String::from_utf8(bytes.to_vec()).unwrap(),
        )
    }

    fn echo(body: &str) -> serde_json::Value {
        serde_json::from_str(body).unwrap()
    }

    /// HTTP/2 (Cloudflare to the origin) has no `Host` header: the host
    /// comes from the URI authority, both for app routing and the platform
    /// split.
    #[test]
    fn http2_requests_take_the_host_from_the_authority() {
        let h2 = Request::builder()
            .version(axum::http::Version::HTTP_2)
            .uri("https://shop.outer.test/items?page=2")
            .body(Body::empty())
            .unwrap();
        assert_eq!(request_host(&h2).as_deref(), Some("shop.outer.test"));
        let h1 = Request::builder()
            .uri("/items")
            .header("host", "shop.outer.test:8443")
            .body(Body::empty())
            .unwrap();
        assert_eq!(request_host(&h1).as_deref(), Some("shop.outer.test:8443"));
        let none = Request::builder().uri("/").body(Body::empty()).unwrap();
        assert_eq!(request_host(&none), None);
    }

    #[tokio::test]
    async fn host_routing_rejects_foreign_hosts_and_unknown_slugs() {
        let fix = fixture().await;
        let state = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        );
        for host in [
            "shop.other.com",
            "outer.test",
            "a.b.outer.test",
            ".outer.test",
        ] {
            let req = Request::builder()
                .uri("/")
                .header("host", host)
                .body(Body::empty())
                .unwrap();
            let (status, _, body) =
                body_text(router(state.clone()).oneshot(req).await.unwrap()).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "host {host}");
            assert_eq!(body, "no such app");
        }
        let req = Request::builder()
            .uri("/")
            .header("host", "ghost.outer.test")
            .body(Body::empty())
            .unwrap();
        let (status, _, _) = body_text(router(state).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn refuses_to_forward_before_first_success() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-new", "new", fleet.addr.port(), "public").await;
        // No successful deploy yet: the app is still being built.
        sqlx::query("UPDATE app SET last_deploy_sha = NULL WHERE id = 'app-new'")
            .execute(&fix.pool)
            .await
            .unwrap();
        let state = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        );
        let req = Request::builder()
            .uri("/items")
            .header("host", "new.outer.test")
            .body(Body::empty())
            .unwrap();
        let (status, headers, body) = body_text(router(state).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            headers.get("retry-after").and_then(|v| v.to_str().ok()),
            Some("2")
        );
        assert_eq!(body, "this app is being built, try again");
        assert_eq!(
            fleet.hits.load(Ordering::SeqCst),
            0,
            "an unmigrated first deploy is never forwarded, so the wake never runs"
        );
    }

    /// An expired app (spec §7.8) serves the `expired` page on its host
    /// instead of waking: 503 with the spec wording, `no-store` so the edge
    /// never caches it past a restore, and the fleet stays down.
    #[tokio::test]
    async fn expired_apps_serve_the_inactivity_page() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-old", "old", fleet.addr.port(), "public").await;
        sqlx::query("UPDATE app SET expired_at = ?1 WHERE id = 'app-old'")
            .bind(1_700_000_000_000i64)
            .execute(&fix.pool)
            .await
            .unwrap();
        let state = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        );
        let req = Request::builder()
            .uri("/items?page=2")
            .header("host", "old.outer.test")
            .body(Body::empty())
            .unwrap();
        let (status, headers, body) = body_text(router(state).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body, "This app was removed for inactivity");
        assert_eq!(
            headers.get("cache-control").and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        assert_eq!(
            fleet.hits.load(Ordering::SeqCst),
            0,
            "an expired app never wakes its fleet"
        );
    }

    /// Visitor traffic is not owner activity (spec §7.8, Q2): a proxied
    /// request advances `last_request_at` for the sleep sweep but leaves
    /// `last_activity_at` alone.
    #[tokio::test]
    async fn visitor_traffic_does_not_count_as_activity() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-visit", "visit", fleet.addr.port(), "public").await;
        let state = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        );
        let req = Request::builder()
            .uri("/")
            .header("host", "visit.outer.test")
            .body(Body::empty())
            .unwrap();
        let (status, _, _) = body_text(router(state).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        let row: (Option<i64>, i64) = sqlx::query_as(
            "SELECT last_request_at, last_activity_at FROM app WHERE id = 'app-visit'",
        )
        .fetch_one(&fix.pool)
        .await
        .unwrap();
        assert!(
            row.0.is_some(),
            "visitor traffic still feeds the sleep sweep"
        );
        assert_eq!(
            row.1, 0,
            "visitor traffic must not move the inactivity clock"
        );
    }

    #[tokio::test]
    async fn forwards_method_path_query_and_streaming_body() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        let state = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        );
        let req = Request::builder()
            .method("POST")
            .uri("/items?page=2")
            .header("host", "shop.outer.test:3473")
            .header("x-ff-test", "1")
            .body(Body::from("hello"))
            .unwrap();
        let (status, _, body) = body_text(router(state).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        let got = echo(&body);
        assert_eq!(got["method"], "POST");
        assert_eq!(got["path"], "/items");
        assert_eq!(got["query"], "page=2");
        assert_eq!(got["body"], "hello");
        assert_eq!(got["headers"]["x-ff-test"], "1");
        assert_eq!(got["headers"]["x-forwarded-host"], "shop.outer.test:3473");
        assert_eq!(got["headers"]["x-forwarded-proto"], "http");
    }

    #[tokio::test]
    async fn unlisted_apps_get_robots_tag_and_override() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(
            &fix.pool,
            "app-quiet",
            "quiet",
            fleet.addr.port(),
            "unlisted",
        )
        .await;
        let state = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        );
        let before = fleet.hits.load(Ordering::SeqCst);
        let req = Request::builder()
            .uri("/robots.txt")
            .header("host", "quiet.outer.test")
            .body(Body::empty())
            .unwrap();
        let (status, headers, body) =
            body_text(router(state.clone()).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "User-agent: *\nDisallow: /\n");
        assert_eq!(headers.get("x-robots-tag").unwrap(), "noindex, nofollow");
        assert_eq!(
            fleet.hits.load(Ordering::SeqCst),
            before,
            "robots override must not hit the app"
        );
        let req = Request::builder()
            .uri("/")
            .header("host", "quiet.outer.test")
            .body(Body::empty())
            .unwrap();
        let (_, headers, _) = body_text(router(state).oneshot(req).await.unwrap()).await;
        assert_eq!(headers.get("x-robots-tag").unwrap(), "noindex, nofollow");
    }

    /// A proxy state with the test access key wired, for the gate tests.
    fn gate_state(pool: sqlx::SqlitePool, dir: &std::path::Path) -> ProxyState {
        ProxyState::new(
            pool,
            manager(dir),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        )
        .with_access_key(crate::access::AccessKey::test_key())
        .with_age_key(crate::age::AgeKey::test_key())
    }

    /// Lock `id` behind `mode` with `secret`.
    async fn lock_app(pool: &sqlx::SqlitePool, id: &str, mode: &str, secret: &str) {
        let hash = crate::access::hash_secret(secret).await.unwrap();
        sqlx::query(
            "UPDATE app SET access_mode = ?1, access_hash = ?2, access_version = 1 WHERE id = ?3",
        )
        .bind(mode)
        .bind(hash)
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    }

    /// Flag `id` adults-only (18+).
    async fn flag_adults_only(pool: &sqlx::SqlitePool, id: &str) {
        sqlx::query("UPDATE app SET adults_only = 1 WHERE id = ?1")
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
    }

    fn age_nav(host: &str, path: &str, cookie: Option<&str>) -> Request {
        // A top-level document navigation: browsers attach
        // `Sec-Fetch-Mode: navigate`, which the age gate reads first.
        let mut req = Request::builder()
            .uri(path)
            .header("host", host)
            .header("sec-fetch-mode", "navigate")
            .header("accept", "text/html,application/xhtml+xml");
        if let Some(cookie) = cookie {
            req = req.header("cookie", cookie);
        }
        visitor(req.body(Body::empty()).unwrap())
    }

    fn age_post(host: &str, body: &str) -> Request {
        // The interstitial form posts same-origin: browsers attach `Origin`,
        // which the handler requires when `Sec-Fetch-Site` is absent.
        let req = Request::builder()
            .method("POST")
            .uri("/.outer/age")
            .header("host", host)
            .header("content-type", "application/x-www-form-urlencoded")
            .header("origin", format!("http://{host}"))
            .body(Body::from(body.to_string()))
            .unwrap();
        visitor(req)
    }

    /// A visitor request from one fixed client IP (so the per-IP failure
    /// budget trips deterministically).
    fn visitor(mut req: Request) -> Request {
        req.extensions_mut()
            .insert(ConnectInfo("9.9.9.9:1234".parse::<SocketAddr>().unwrap()));
        req
    }

    fn html_nav(host: &str, path: &str, cookie: Option<&str>) -> Request {
        let mut req = Request::builder()
            .uri(path)
            .header("host", host)
            .header("accept", "text/html,application/xhtml+xml");
        if let Some(cookie) = cookie {
            req = req.header("cookie", cookie);
        }
        visitor(req.body(Body::empty()).unwrap())
    }

    fn unlock_post(host: &str, body: &str) -> Request {
        // The unlock form posts same-origin: browsers attach `Origin`, which
        // the handler requires when `Sec-Fetch-Site` is absent.
        let req = Request::builder()
            .method("POST")
            .uri("/.outer/unlock")
            .header("host", host)
            .header("content-type", "application/x-www-form-urlencoded")
            .header("origin", format!("http://{host}"))
            .body(Body::from(body.to_string()))
            .unwrap();
        visitor(req)
    }

    /// A locked HTML navigation gets the Outer-served 401 page — "This app
    /// is private", one secret input and Unlock — with `no-store`,
    /// `noindex` and a strict CSP, before any wake or forward.
    #[tokio::test]
    async fn locked_html_get_serves_the_lock_page() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        lock_app(&fix.pool, "app-shop", "pin", "1234").await;
        let state = gate_state(fix.pool.clone(), fix._dir.path());
        let before = fleet.hits.load(Ordering::SeqCst);
        let (status, headers, body) = body_text(
            router(state)
                .oneshot(html_nav("shop.outer.test", "/items", None))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(body.contains("This app is private"), "{body}");
        assert!(body.contains("action=\"/.outer/unlock\""), "{body}");
        assert!(
            body.contains("inputmode=\"numeric\""),
            "PIN input mode: {body}"
        );
        assert_eq!(headers.get("cache-control").unwrap(), "no-store");
        assert_eq!(headers.get("x-robots-tag").unwrap(), "noindex, nofollow");
        assert!(
            headers
                .get("content-security-policy")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|csp| csp.contains("default-src 'none'")),
            "strict CSP: {headers:?}"
        );
        assert_eq!(
            fleet.hits.load(Ordering::SeqCst),
            before,
            "locked requests never wake or forward"
        );
    }

    /// A locked non-navigation (assets, API) gets the plain 401 text.
    #[tokio::test]
    async fn locked_asset_get_is_plain_401() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        lock_app(&fix.pool, "app-shop", "password", "correct horse!").await;
        let state = gate_state(fix.pool.clone(), fix._dir.path());
        let req = visitor(
            Request::builder()
                .uri("/asset.css")
                .header("host", "shop.outer.test")
                .body(Body::empty())
                .unwrap(),
        );
        let (status, headers, body) = body_text(router(state).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body, "This app is private.");
        assert_eq!(
            headers.get("content-type").unwrap(),
            "text/plain; charset=utf-8"
        );
        assert_eq!(headers.get("cache-control").unwrap(), "no-store");
        assert_eq!(headers.get("x-robots-tag").unwrap(), "noindex, nofollow");
    }

    /// A machine POST to a `/webhooks/` path passes a locked app and reaches
    /// the fleet (Stripe cannot fill the unlock form, so payments on a
    /// gated app could never be confirmed without it). GET on the same path
    /// and POSTs anywhere else stay locked and never forward.
    #[tokio::test]
    async fn webhook_post_passes_a_locked_app() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        lock_app(&fix.pool, "app-shop", "pin", "1234").await;
        let state = gate_state(fix.pool.clone(), fix._dir.path());
        let before = fleet.hits.load(Ordering::SeqCst);
        let req = visitor(
            Request::builder()
                .method("POST")
                .uri("/webhooks/stripe")
                .header("host", "shop.outer.test")
                .header("content-type", "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        );
        let (status, _, body) = body_text(router(state.clone()).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            fleet.hits.load(Ordering::SeqCst),
            before + 1,
            "the webhook reaches the fleet"
        );
        let got = echo(&body);
        assert_eq!(got["method"], "POST");
        assert_eq!(got["path"], "/webhooks/stripe");
        // GET on the webhook path stays gated: a navigation gets the lock
        // page, never app content.
        let (status, _, body) = body_text(
            router(state.clone())
                .oneshot(html_nav("shop.outer.test", "/webhooks/stripe", None))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(body.contains("This app is private"), "{body}");
        // A POST anywhere else stays locked too.
        let req = visitor(
            Request::builder()
                .method("POST")
                .uri("/items")
                .header("host", "shop.outer.test")
                .body(Body::empty())
                .unwrap(),
        );
        let (status, _, body) = body_text(router(state).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body, "This app is private.");
        assert_eq!(
            fleet.hits.load(Ordering::SeqCst),
            before + 1,
            "locked requests never forward"
        );
    }

    /// Evasion attempts through the webhook bypass stay locked and never
    /// reach the fleet: dot segments, encoded NUL/dots/slashes/backslashes,
    /// doubled slashes and backslashes are not canonical webhook paths, so
    /// the gate answers before any wake or forward. So do non-allowlisted
    /// methods (OPTIONS preflights, TRACE) on the real webhook path.
    #[tokio::test]
    async fn webhook_evasions_stay_gated() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        lock_app(&fix.pool, "app-shop", "pin", "1234").await;
        let state = gate_state(fix.pool.clone(), fix._dir.path());
        let before = fleet.hits.load(Ordering::SeqCst);
        for path in [
            "/webhooks/../admin",
            "/webhooks/%2e%2e/admin",
            "/webhooks/..%2fadmin",
            "/webhooks/x%00",
        ] {
            let req = visitor(
                Request::builder()
                    .method("POST")
                    .uri(path)
                    .header("host", "shop.outer.test")
                    .header("content-type", "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            );
            let (status, _, body) =
                body_text(router(state.clone()).oneshot(req).await.unwrap()).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
            assert_eq!(body, "This app is private.", "{path}");
        }
        for method in ["OPTIONS", "TRACE"] {
            let req = visitor(
                Request::builder()
                    .method(method)
                    .uri("/webhooks/stripe")
                    .header("host", "shop.outer.test")
                    .body(Body::empty())
                    .unwrap(),
            );
            let (status, _, _) = body_text(router(state.clone()).oneshot(req).await.unwrap()).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method}");
        }
        assert_eq!(
            fleet.hits.load(Ordering::SeqCst),
            before,
            "locked requests never forward"
        );
    }

    /// Outer's own pages stay reachable on a locked app: the report form
    /// and the disallowing robots answer (even for a public app), both
    /// `no-store` and never forwarded.
    #[tokio::test]
    async fn outer_pages_and_robots_stay_reachable_on_locked_app() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        lock_app(&fix.pool, "app-shop", "pin", "1234").await;
        let state = gate_state(fix.pool.clone(), fix._dir.path());
        let before = fleet.hits.load(Ordering::SeqCst);
        let req = Request::builder()
            .uri("/.outer/report")
            .header("host", "shop.outer.test")
            .body(Body::empty())
            .unwrap();
        let (status, _, body) = body_text(router(state.clone()).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("Report this app"), "{body}");
        let req = Request::builder()
            .uri("/robots.txt")
            .header("host", "shop.outer.test")
            .body(Body::empty())
            .unwrap();
        let (status, headers, body) = body_text(router(state).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "User-agent: *\nDisallow: /\n");
        assert_eq!(headers.get("x-robots-tag").unwrap(), "noindex, nofollow");
        assert_eq!(fleet.hits.load(Ordering::SeqCst), before);
    }

    /// The unlock round trip: a correct PIN sets the cookie and 303s to
    /// `next`; the next request forwards WITHOUT the gate cookie, mapping
    /// the visitor's `__Host-o` cookies back and dropping tossed ones.
    #[tokio::test]
    async fn unlock_sets_cookie_and_forwards_without_it() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        lock_app(&fix.pool, "app-shop", "pin", "1234").await;
        let state = gate_state(fix.pool.clone(), fix._dir.path());
        let req = unlock_post("shop.outer.test", "secret=1234&next=/items?page=2");
        let (status, headers, _) =
            body_text(router(state.clone()).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(headers.get("location").unwrap(), "/items?page=2");
        let set_cookie = headers
            .get("set-cookie")
            .and_then(|v| v.to_str().ok())
            .expect("unlock sets the cookie")
            .to_string();
        assert!(
            set_cookie.starts_with("__Host-outer-access="),
            "{set_cookie}"
        );
        assert!(set_cookie.contains("; Secure"), "{set_cookie}");
        assert!(set_cookie.contains("; HttpOnly"), "{set_cookie}");
        assert!(set_cookie.contains("; SameSite=Lax"), "{set_cookie}");
        assert!(set_cookie.contains("; Path=/"), "{set_cookie}");
        let value = set_cookie
            .split(';')
            .next()
            .unwrap()
            .strip_prefix("__Host-outer-access=")
            .unwrap();
        // The visitor's host-locked cookies map back to the names the app
        // set; the gate pair, the platform session, and any tossed cookie
        // never reach the app.
        let req = html_nav(
            "shop.outer.test",
            "/echo",
            Some(&format!(
                "__Host-o.session=abc; __Host-outer-access={value}; tossed=evil; \
                 __Host-x=1; __Host-outer_sid=s; __Host-o.theme=dark"
            )),
        );
        let (status, _, body) = body_text(router(state).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        let got = echo(&body);
        assert_eq!(
            got["headers"]["cookie"],
            "session=abc; __Host-x=1; theme=dark"
        );
    }

    /// A wrong PIN re-renders with 401 ("Wrong PIN") and records the
    /// failure; the 6th failure in the window gets 429 naming the wait in
    /// minutes, `no-store`, and never checks the hash (even the right PIN
    /// is refused).
    #[tokio::test]
    async fn wrong_secret_counts_and_trips_the_ip_budget() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        lock_app(&fix.pool, "app-shop", "pin", "1234").await;
        let state = gate_state(fix.pool.clone(), fix._dir.path());
        for _ in 0..5 {
            let req = unlock_post("shop.outer.test", "secret=0000&next=/");
            let (status, _, body) =
                body_text(router(state.clone()).oneshot(req).await.unwrap()).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
            assert!(body.contains("Wrong PIN"), "{body}");
        }
        // The 6th attempt — even with the RIGHT secret — is limited: the
        // gate never checked the hash.
        let req = unlock_post("shop.outer.test", "secret=1234&next=/");
        let (status, headers, body) = body_text(router(state).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert!(headers.contains_key("retry-after"), "{headers:?}");
        assert_eq!(headers.get("cache-control").unwrap(), "no-store");
        assert!(
            body.starts_with("Too many tries. Try again in "),
            "the limit reads plainly: {body}"
        );
        assert!(body.ends_with(" minutes."), "{body}");
        let rows: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM rate_limit_events WHERE action = 'access_fail'",
        )
        .fetch_one(&fix.pool)
        .await
        .unwrap();
        assert_eq!(
            rows, 10,
            "five failures on two budgets, nothing recorded past the limit"
        );
    }

    /// An adults-only navigation without the cookie gets the Outer-served
    /// interstitial (200, "This app is for adults (18+)"), `no-store`,
    /// `noindex` and a strict CSP — via `Sec-Fetch-Mode: navigate` and via
    /// the `Accept` fallback — before any wake or forward.
    #[tokio::test]
    async fn adults_only_nav_without_cookie_serves_interstitial() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        flag_adults_only(&fix.pool, "app-shop").await;
        let state = gate_state(fix.pool.clone(), fix._dir.path());
        let before = fleet.hits.load(Ordering::SeqCst);
        let (status, headers, body) = body_text(
            router(state.clone())
                .oneshot(age_nav("shop.outer.test", "/items?page=2", None))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("This app is for adults (18+)"), "{body}");
        assert!(body.contains("I am 18 or older"), "{body}");
        assert!(body.contains("action=\"/.outer/age\""), "{body}");
        assert!(body.contains("value=\"/items?page=2\""), "{body}");
        assert!(body.contains("Leave"), "{body}");
        assert_eq!(headers.get("cache-control").unwrap(), "no-store");
        assert_eq!(headers.get("x-robots-tag").unwrap(), "noindex, nofollow");
        assert!(
            headers
                .get("content-security-policy")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|csp| csp.contains("default-src 'none'")),
            "strict CSP: {headers:?}"
        );
        // No Fetch Metadata headers (old browser, curl with Accept): the
        // `Accept` fallback still serves the interstitial.
        let (status, _, fallback) = body_text(
            router(state.clone())
                .oneshot(html_nav("shop.outer.test", "/", None))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(fallback.contains("action=\"/.outer/age\""), "{fallback}");
        assert_eq!(
            fleet.hits.load(Ordering::SeqCst),
            before,
            "unconfirmed requests never wake or forward"
        );
    }

    /// Confirming sets the host-only age cookie and 303s back to `next`.
    #[tokio::test]
    async fn age_confirm_sets_cookie_and_redirects() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        flag_adults_only(&fix.pool, "app-shop").await;
        let state = gate_state(fix.pool.clone(), fix._dir.path());
        let req = age_post("shop.outer.test", "next=/items?page=2");
        let (status, headers, _) =
            body_text(router(state.clone()).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(headers.get("location").unwrap(), "/items?page=2");
        assert_eq!(headers.get("cache-control").unwrap(), "no-store");
        let set_cookie = headers
            .get("set-cookie")
            .and_then(|v| v.to_str().ok())
            .expect("confirm sets the cookie")
            .to_string();
        assert!(set_cookie.starts_with("__Host-outer-age="), "{set_cookie}");
        assert!(set_cookie.contains("; Secure"), "{set_cookie}");
        assert!(set_cookie.contains("; HttpOnly"), "{set_cookie}");
        assert!(set_cookie.contains("; SameSite=Lax"), "{set_cookie}");
        assert!(set_cookie.contains("; Path=/"), "{set_cookie}");
        assert!(set_cookie.contains("; Max-Age=2592000"), "{set_cookie}");
        // A cross-site POST mints nothing.
        let foreign = visitor(
            Request::builder()
                .method("POST")
                .uri("/.outer/age")
                .header("host", "shop.outer.test")
                .header("content-type", "application/x-www-form-urlencoded")
                .header("origin", "https://evil.example")
                .body(Body::from("next=/"))
                .unwrap(),
        );
        let (status, _, _) = body_text(router(state).oneshot(foreign).await.unwrap()).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    /// A confirmed navigation proxies with the age cookie stripped (host-locked
    /// cookies map back, tossed ones drop) and the response carries the
    /// no-store treatment.
    #[tokio::test]
    async fn confirmed_request_proxies_and_strips_age_cookie() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        flag_adults_only(&fix.pool, "app-shop").await;
        let state = gate_state(fix.pool.clone(), fix._dir.path());
        let before = fleet.hits.load(Ordering::SeqCst);
        let key = crate::age::AgeKey::test_key();
        let value =
            crate::age::mint_cookie(&key, "app-shop", crate::apps::now_ms(), "shop.outer.test");
        let req = age_nav(
            "shop.outer.test",
            "/echo",
            Some(&format!(
                "__Host-o.session=abc; __Host-outer-age={value}; tossed=evil; __Host-o.theme=dark"
            )),
        );
        let (status, headers, body) = body_text(router(state).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        let got = echo(&body);
        assert_eq!(got["headers"]["cookie"], "session=abc; theme=dark");
        assert_eq!(headers.get("cache-control").unwrap(), "private, no-store");
        assert_eq!(headers.get("vary").unwrap(), "Cookie");
        assert_eq!(headers.get("x-robots-tag").unwrap(), "noindex, nofollow");
        assert_eq!(fleet.hits.load(Ordering::SeqCst), before + 1);
    }

    /// Non-navigation requests on an adults-only app without the cookie
    /// (assets, API calls) get the plain 403 JSON, never the app.
    #[tokio::test]
    async fn age_non_navigation_without_cookie_is_403() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        flag_adults_only(&fix.pool, "app-shop").await;
        let state = gate_state(fix.pool.clone(), fix._dir.path());
        let before = fleet.hits.load(Ordering::SeqCst);
        // An asset fetch: `Sec-Fetch-Mode: no-cors`, no navigation Accept.
        let asset = visitor(
            Request::builder()
                .uri("/asset.css")
                .header("host", "shop.outer.test")
                .header("sec-fetch-mode", "no-cors")
                .header("accept", "text/css,*/*;q=0.1")
                .body(Body::empty())
                .unwrap(),
        );
        let (status, headers, body) =
            body_text(router(state.clone()).oneshot(asset).await.unwrap()).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(headers.get("cache-control").unwrap(), "no-store");
        assert_eq!(headers.get("x-robots-tag").unwrap(), "noindex, nofollow");
        let got: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(got["error"], "adults_only");
        // No headers at all (curl default): still the 403, never proxied.
        let bare = visitor(
            Request::builder()
                .uri("/asset.css")
                .header("host", "shop.outer.test")
                .body(Body::empty())
                .unwrap(),
        );
        let (status, _, _) = body_text(router(state).oneshot(bare).await.unwrap()).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(
            fleet.hits.load(Ordering::SeqCst),
            before,
            "unconfirmed assets never wake or forward"
        );
    }

    /// Access ordering: a private adults-only app asks for the unlock first
    /// (401), and only then for the age confirmation.
    #[tokio::test]
    async fn private_app_unlocks_before_age_gate() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        lock_app(&fix.pool, "app-shop", "pin", "1234").await;
        flag_adults_only(&fix.pool, "app-shop").await;
        let state = gate_state(fix.pool.clone(), fix._dir.path());
        let (status, _, body) = body_text(
            router(state)
                .oneshot(age_nav("shop.outer.test", "/items", None))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(body.contains("This app is private"), "{body}");
        assert!(!body.contains("adults (18+)"), "{body}");
    }

    /// A secret change (bumped version) signs old cookies out, a cookie
    /// minted for one app is rejected on another, and a cookie minted for
    /// one host is rejected on another (live vs preview scope).
    #[tokio::test]
    async fn stale_and_foreign_cookies_stay_locked() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        let fleet2 = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        insert_app(
            &fix.pool,
            "app-other",
            "other",
            fleet2.addr.port(),
            "public",
        )
        .await;
        lock_app(&fix.pool, "app-shop", "pin", "1234").await;
        lock_app(&fix.pool, "app-other", "pin", "1234").await;
        let key = crate::access::AccessKey::test_key();
        let now = crate::apps::now_ms();
        let state = gate_state(fix.pool.clone(), fix._dir.path());
        // Mint for the pre-change version, then rotate the secret.
        let stale = crate::access::mint_cookie(&key, "app-shop", 1, now, "shop.outer.test");
        crate::access::set_access(
            &fix.pool,
            "app-shop",
            crate::access::AccessMode::Pin,
            Some("9999"),
            "pro",
        )
        .await
        .unwrap();
        let (status, _, _) = body_text(
            router(state.clone())
                .oneshot(html_nav(
                    "shop.outer.test",
                    "/",
                    Some(&format!("__Host-outer-access={stale}")),
                ))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "bumped version rejects the old cookie"
        );
        // Fresh cookie for the new version passes.
        let fresh = crate::access::mint_cookie(&key, "app-shop", 2, now, "shop.outer.test");
        let (status, _, _) = body_text(
            router(state.clone())
                .oneshot(html_nav(
                    "shop.outer.test",
                    "/",
                    Some(&format!("__Host-outer-access={fresh}")),
                ))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        // A cookie for another app is rejected there.
        let foreign = crate::access::mint_cookie(&key, "app-shop", 2, now, "other.outer.test");
        let (status, _, _) = body_text(
            router(state.clone())
                .oneshot(html_nav(
                    "other.outer.test",
                    "/",
                    Some(&format!("__Host-outer-access={foreign}")),
                ))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "app-scoped cookie");
        // A live-host cookie is rejected on the preview host: same app, but
        // the cookie scope is the request host. The row carries preview
        // state so the preview host routes, plus a successful preview deploy
        // so the preview-ready gate passes; the access gate 401s before any
        // wake.
        sqlx::query(
            "UPDATE app SET preview_sha = 'b', preview_updated_at = ?1, \
             preview_port = 1, preview_internal_port = 1 WHERE id = 'app-shop'",
        )
        .bind(crate::apps::now_ms())
        .execute(&fix.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO deploy (id, app_id, sha, kind, status, created_at, finished_at) \
             VALUES ('dep-preview', 'app-shop', 'b', 'preview', 'success', 0, 1)",
        )
        .execute(&fix.pool)
        .await
        .unwrap();
        let before = fleet.hits.load(Ordering::SeqCst) + fleet2.hits.load(Ordering::SeqCst);
        let (status, _, body) = body_text(
            router(state)
                .oneshot(html_nav(
                    "shop--preview.outer.test",
                    "/",
                    Some(&format!("__Host-outer-access={fresh}")),
                ))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "host-scoped cookie: {body}"
        );
        assert_eq!(
            fleet.hits.load(Ordering::SeqCst) + fleet2.hits.load(Ordering::SeqCst),
            before,
            "a rejected cookie never wakes a fleet"
        );
    }

    /// `next` is a same-host relative path only: absolute URLs,
    /// protocol-relative hosts, backslash escapes, and any control or
    /// non-visible-ASCII byte fall back to `/` — without panicking the
    /// `Location` header build.
    #[tokio::test]
    async fn unlock_next_never_leaves_the_host() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        lock_app(&fix.pool, "app-shop", "pin", "1234").await;
        let state = gate_state(fix.pool.clone(), fix._dir.path());
        for evil in [
            "next=https%3A%2F%2Fevil.example",
            "next=%2F%2Fevil.example",
            "next=%2F%5Cevil",
            // CR/LF in the form value: `sanitize_next` falls back instead of
            // panicking `Builder::header`.
            "next=%2Fa%0D%0AB%3A+1",
            "next=%2Fa%7F",
        ] {
            let req = unlock_post("shop.outer.test", &format!("secret=1234&{evil}"));
            let (status, headers, _) =
                body_text(router(state.clone()).oneshot(req).await.unwrap()).await;
            assert_eq!(status, StatusCode::SEE_OTHER, "{evil}");
            assert_eq!(headers.get("location").unwrap(), "/", "{evil}");
        }
    }

    /// Bypasses that must keep working: a live look-token render sees the
    /// app with no cookie; a client-forged look token or "internal" header
    /// never bypasses the gate.
    #[tokio::test]
    async fn look_bypass_but_forged_headers_do_not() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        lock_app(&fix.pool, "app-shop", "pin", "1234").await;
        let tokens = crate::look_tokens::LookTokens::new();
        let token = tokens.mint("shop.outer.test");
        let state = gate_state(fix.pool.clone(), fix._dir.path()).with_look_tokens(tokens);
        // Live look token: unlocked render, no cookie.
        let req = look_html_request(Some(&token));
        let (status, _, _) = body_text(router(state.clone()).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        // A forged look token or "internal" header buys nothing.
        let req = Request::builder()
            .uri("/")
            .header("host", "shop.outer.test")
            .header("x-outer-look", "forged")
            .header("x-internal-bypass", "1")
            .body(Body::empty())
            .unwrap();
        let (status, _, body) = body_text(router(state).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body, "This app is private.");
    }

    /// The fleet health gate answers synthetically on gated AND open app
    /// hosts — `ok`, `no-store` — without waking or proxying: the path used
    /// to forward to the app, leaking whatever it serves and waking the
    /// fleet for anonymous requests.
    #[tokio::test]
    async fn health_gate_is_synthetic_and_never_wakes() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        let fleet_open = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        lock_app(&fix.pool, "app-shop", "pin", "1234").await;
        insert_app(
            &fix.pool,
            "app-open",
            "open",
            fleet_open.addr.port(),
            "public",
        )
        .await;
        let state = gate_state(fix.pool.clone(), fix._dir.path());
        for host in ["shop.outer.test", "open.outer.test"] {
            let before = fleet.hits.load(Ordering::SeqCst);
            let req = visitor(
                Request::builder()
                    .uri("/.well-known/cello/health")
                    .header("host", host)
                    .body(Body::empty())
                    .unwrap(),
            );
            let (status, headers, body) =
                body_text(router(state.clone()).oneshot(req).await.unwrap()).await;
            assert_eq!(status, StatusCode::OK, "host {host}");
            assert_eq!(body, "ok", "host {host}");
            assert_eq!(headers.get("cache-control").unwrap(), "no-store");
            assert_eq!(
                fleet.hits.load(Ordering::SeqCst),
                before,
                "the health gate never reaches the fleet: {host}"
            );
        }
        // An asleep app (nothing listening) stays asleep: the synthetic
        // answer never touches the fleet manager.
        let dead_port = {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            listener.local_addr().unwrap().port()
        };
        insert_app(&fix.pool, "app-dead", "dead", dead_port, "public").await;
        lock_app(&fix.pool, "app-dead", "pin", "1234").await;
        let req = visitor(
            Request::builder()
                .uri("/.well-known/cello/health")
                .header("host", "dead.outer.test")
                .body(Body::empty())
                .unwrap(),
        );
        let (status, _, body) = body_text(router(state).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "ok", "no wake, no forward, no 503");
    }

    /// A cross-site unlock POST is refused before it can spend the
    /// visitor's failure budget.
    #[tokio::test]
    async fn cross_site_unlock_is_refused_without_recording() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        lock_app(&fix.pool, "app-shop", "pin", "1234").await;
        let state = gate_state(fix.pool.clone(), fix._dir.path());
        let req = Request::builder()
            .method("POST")
            .uri("/.outer/unlock")
            .header("host", "shop.outer.test")
            .header("content-type", "application/x-www-form-urlencoded")
            .header("sec-fetch-site", "cross-site")
            .body(Body::from("secret=0000&next=/"))
            .unwrap();
        let (status, _, _) = body_text(router(state).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let rows: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM rate_limit_events WHERE action = 'access_fail'",
        )
        .fetch_one(&fix.pool)
        .await
        .unwrap();
        assert_eq!(rows, 0, "refused cross-site posts record nothing");
    }

    /// Unlocks need a same-origin proof: `Sec-Fetch-Site: same-origin`, or
    /// `Origin` equal to the request's own scheme+host. A missing or foreign
    /// proof is refused (403, no ledger row, no `Set-Cookie`), so a
    /// cross-site auto-POST cannot unlock a victim's browser.
    #[tokio::test]
    async fn unlock_needs_a_same_origin_proof() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        lock_app(&fix.pool, "app-shop", "pin", "1234").await;
        let state = gate_state(fix.pool.clone(), fix._dir.path());
        // No proof headers at all: refused.
        let bare = Request::builder()
            .method("POST")
            .uri("/.outer/unlock")
            .header("host", "shop.outer.test")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from("secret=1234&next=/"))
            .unwrap();
        let (status, headers, _) =
            body_text(router(state.clone()).oneshot(visitor(bare)).await.unwrap()).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(headers.get("cache-control").unwrap(), "no-store");
        assert!(headers.get("set-cookie").is_none());
        // A foreign `Origin`: refused.
        let foreign = Request::builder()
            .method("POST")
            .uri("/.outer/unlock")
            .header("host", "shop.outer.test")
            .header("content-type", "application/x-www-form-urlencoded")
            .header("origin", "https://evil.example")
            .body(Body::from("secret=1234&next=/"))
            .unwrap();
        let (status, _, _) = body_text(
            router(state.clone())
                .oneshot(visitor(foreign))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        // The request's own `Origin`: unlocks.
        let req = unlock_post("shop.outer.test", "secret=1234&next=/");
        let (status, _, _) = body_text(router(state).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        let rows: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM rate_limit_events WHERE action = 'access_fail'",
        )
        .fetch_one(&fix.pool)
        .await
        .unwrap();
        assert_eq!(rows, 0, "refused proofs record nothing");
    }

    /// An unlocked navigation to a gated app carries `noindex`, whatever
    /// the visibility.
    #[tokio::test]
    async fn gated_proxied_page_carries_noindex() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        lock_app(&fix.pool, "app-shop", "pin", "1234").await;
        let key = crate::access::AccessKey::test_key();
        let cookie = crate::access::mint_cookie(
            &key,
            "app-shop",
            1,
            crate::apps::now_ms(),
            "shop.outer.test",
        );
        let state = gate_state(fix.pool.clone(), fix._dir.path());
        // `/look-html` is upstream HTML, so the proxied response is a page.
        let req = html_nav(
            "shop.outer.test",
            "/look-html",
            Some(&format!("__Host-outer-access={cookie}")),
        );
        let (status, headers, _) = body_text(router(state).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers.get("x-robots-tag").unwrap(), "noindex, nofollow");
    }

    /// A gated app's proxied responses never cache: the upstream
    /// `Cache-Control: public, max-age=3600` becomes `private, no-store`
    /// and `Cookie` joins `Vary` (asset, page and look render alike), while
    /// `ETag` stays for validators. An open app keeps the upstream headers
    /// untouched.
    #[tokio::test]
    async fn gated_proxied_responses_carry_no_store_and_vary() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        let fleet_open = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        lock_app(&fix.pool, "app-shop", "pin", "1234").await;
        insert_app(
            &fix.pool,
            "app-open",
            "open",
            fleet_open.addr.port(),
            "public",
        )
        .await;
        let key = crate::access::AccessKey::test_key();
        let cookie = crate::access::mint_cookie(
            &key,
            "app-shop",
            1,
            crate::apps::now_ms(),
            "shop.outer.test",
        );
        let state = gate_state(fix.pool.clone(), fix._dir.path());
        // Asset on the gated app.
        let req = html_nav(
            "shop.outer.test",
            "/cacheable",
            Some(&format!("__Host-outer-access={cookie}")),
        );
        let (status, headers, _) =
            body_text(router(state.clone()).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers.get("cache-control").unwrap(), "private, no-store");
        let vary = headers.get("vary").and_then(|v| v.to_str().ok()).unwrap();
        assert!(
            vary.contains("Accept-Encoding"),
            "upstream Vary kept: {vary}"
        );
        assert!(vary.contains("Cookie"), "gate Vary added: {vary}");
        assert_eq!(
            headers.get("etag").unwrap(),
            "\"css-v1\"",
            "validators stay"
        );
        // HTML page on the gated app.
        let req = html_nav(
            "shop.outer.test",
            "/cacheable-html",
            Some(&format!("__Host-outer-access={cookie}")),
        );
        let (status, headers, _) =
            body_text(router(state.clone()).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers.get("cache-control").unwrap(), "private, no-store");
        assert!(
            headers
                .get("vary")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.contains("Cookie")),
            "{headers:?}"
        );
        // Look render on the gated app: the look path rebuilds headers, and
        // the same no-store override applies.
        let tokens = crate::look_tokens::LookTokens::new();
        let token = tokens.mint("shop.outer.test");
        let look_state = gate_state(fix.pool.clone(), fix._dir.path()).with_look_tokens(tokens);
        let mut req = Request::builder()
            .uri("/cacheable-html")
            .header("host", "shop.outer.test")
            .header("accept", "text/html,application/xhtml+xml")
            .header(LOOK_HEADER, token)
            .header("cookie", format!("__Host-outer-access={cookie}"))
            .body(Body::empty())
            .unwrap();
        req.extensions_mut()
            .insert(ConnectInfo("9.9.9.9:1234".parse::<SocketAddr>().unwrap()));
        let (status, headers, body) =
            body_text(router(look_state).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers.get("cache-control").unwrap(), "private, no-store");
        assert!(
            body.contains("__outer_look"),
            "the recorder was injected: {body}"
        );
        // Open app: the upstream headers pass through untouched.
        let req = html_nav("open.outer.test", "/cacheable", None);
        let (status, headers, _) = body_text(router(state).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers.get("cache-control").unwrap(),
            "public, max-age=3600"
        );
        assert_eq!(headers.get("vary").unwrap(), "Accept-Encoding");
    }

    /// A gate cookie with whitespace before the `=` unlocks AND is stripped:
    /// one shared recognition serves the gate check and the forward path.
    #[tokio::test]
    async fn spaced_gate_cookie_unlocks_but_never_reaches_the_app() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        lock_app(&fix.pool, "app-shop", "pin", "1234").await;
        let key = crate::access::AccessKey::test_key();
        let cookie = crate::access::mint_cookie(
            &key,
            "app-shop",
            1,
            crate::apps::now_ms(),
            "shop.outer.test",
        );
        let state = gate_state(fix.pool.clone(), fix._dir.path());
        let req = html_nav(
            "shop.outer.test",
            "/echo",
            Some(&format!(
                "__Host-o.session=abc; __Host-outer-access ={cookie}; tossed=1; __Host-o.theme=dark"
            )),
        );
        let (status, _, body) = body_text(router(state).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK, "the spaced spelling unlocks");
        let got = echo(&body);
        assert_eq!(got["headers"]["cookie"], "session=abc; theme=dark");
    }

    /// The per-app PIN budget is 30 failures per 24 h: the 31st attempt —
    /// even with the RIGHT secret — gets 429 without ever calling the
    /// verifier. Distinct client IPs spread the failures past the tighter
    /// per-IP budget.
    #[tokio::test]
    async fn thirty_first_pin_failure_is_limited_without_verifying() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        lock_app(&fix.pool, "app-shop", "pin", "1234").await;
        let state = gate_state(fix.pool.clone(), fix._dir.path());
        for n in 0..30 {
            // Six IPs, five failures each: under the per-IP budget of 5.
            let peer: SocketAddr = format!("10.9.0.{}:1234", n / 5 + 1).parse().unwrap();
            let mut req = Request::builder()
                .method("POST")
                .uri("/.outer/unlock")
                .header("host", "shop.outer.test")
                .header("content-type", "application/x-www-form-urlencoded")
                .header("origin", "http://shop.outer.test")
                .body(Body::from("secret=0000&next=/"))
                .unwrap();
            req.extensions_mut().insert(ConnectInfo(peer));
            let (status, _, _) = body_text(router(state.clone()).oneshot(req).await.unwrap()).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "failure {n}");
        }
        // The 31st attempt carries the RIGHT secret: a verify would 303, so
        // 429 proves the budget refused before the hash.
        let mut req = Request::builder()
            .method("POST")
            .uri("/.outer/unlock")
            .header("host", "shop.outer.test")
            .header("content-type", "application/x-www-form-urlencoded")
            .header("origin", "http://shop.outer.test")
            .body(Body::from("secret=1234&next=/"))
            .unwrap();
        req.extensions_mut()
            .insert(ConnectInfo("10.9.0.9:1234".parse::<SocketAddr>().unwrap()));
        let (status, headers, body) = body_text(router(state).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(headers.get("cache-control").unwrap(), "no-store");
        assert!(body.starts_with("Too many tries. Try again in "), "{body}");
    }

    /// The Argon2 permit cap refuses fast: with no permit free the unlock
    /// answers 429 without calling the verifier (the right secret still
    /// refuses) rather than queueing blocking-pool work.
    #[tokio::test]
    async fn exhausted_verify_permits_fail_fast() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        lock_app(&fix.pool, "app-shop", "pin", "1234").await;
        let state = gate_state(fix.pool.clone(), fix._dir.path());
        let permits = state.verify_permits.clone();
        let _held = permits.acquire_many(8).await.unwrap();
        let req = unlock_post("shop.outer.test", "secret=1234&next=/");
        let (status, headers, _) = body_text(router(state).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(headers.get("cache-control").unwrap(), "no-store");
        let rows: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM rate_limit_events WHERE action = 'access_fail'",
        )
        .fetch_one(&fix.pool)
        .await
        .unwrap();
        assert_eq!(rows, 0, "a refused attempt records no failure");
    }

    #[tokio::test]
    async fn preview_host_serves_the_preview_fleet_with_live_robots_rules() {
        let fix = fixture().await;
        let live_fleet = start_fake_fleet().await;
        let preview_fleet = start_fake_fleet().await;
        insert_app(
            &fix.pool,
            "app-shop",
            "shop",
            live_fleet.addr.port(),
            "unlisted",
        )
        .await;
        sqlx::query(
            "UPDATE app SET preview_sha = 'b', preview_updated_at = ?1, \
             preview_port = ?2, preview_internal_port = 1 WHERE id = 'app-shop'",
        )
        .bind(crate::apps::now_ms())
        .bind(i64::from(preview_fleet.addr.port()))
        .execute(&fix.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO deploy (id, app_id, sha, kind, status, created_at, finished_at) \
             VALUES ('dep-preview', 'app-shop', 'b', 'preview', 'success', 0, 1)",
        )
        .execute(&fix.pool)
        .await
        .unwrap();
        let state = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        );
        let req = Request::builder()
            .uri("/items?page=2")
            .header("host", "shop--preview.outer.test")
            .body(Body::empty())
            .unwrap();
        let (status, headers, body) =
            body_text(router(state.clone()).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(echo(&body)["path"], "/items");
        assert_eq!(echo(&body)["query"], "page=2");
        assert_eq!(preview_fleet.hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            live_fleet.hits.load(Ordering::SeqCst),
            0,
            "live fleet stays cold"
        );
        assert_eq!(headers.get("x-robots-tag").unwrap(), "noindex, nofollow");
        // The preview host answers the same robots override, without
        // touching either fleet.
        let req = Request::builder()
            .uri("/robots.txt")
            .header("host", "shop--preview.outer.test")
            .body(Body::empty())
            .unwrap();
        let (status, _, body) = body_text(router(state).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "User-agent: *\nDisallow: /\n");
        assert_eq!(preview_fleet.hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn preview_without_a_successful_run_is_a_503() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        sqlx::query(
            "UPDATE app SET preview_sha = 'b', preview_updated_at = ?1, \
             preview_port = ?2, preview_internal_port = 1 WHERE id = 'app-shop'",
        )
        .bind(crate::apps::now_ms())
        .bind(i64::from(fleet.addr.port()))
        .execute(&fix.pool)
        .await
        .unwrap();
        // A failed preview deploy uploaded nothing servable.
        sqlx::query(
            "INSERT INTO deploy (id, app_id, sha, kind, status, created_at, finished_at) \
             VALUES ('dep-preview', 'app-shop', 'b', 'preview', 'failed', 0, 1)",
        )
        .execute(&fix.pool)
        .await
        .unwrap();
        let state = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        );
        let req = Request::builder()
            .uri("/")
            .header("host", "shop--preview.outer.test")
            .body(Body::empty())
            .unwrap();
        let (status, _, body) = body_text(router(state).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body, "this preview is being built, try again");
        assert_eq!(fleet.hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn preview_host_without_preview_state_is_a_404() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        let state = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        );
        let req = Request::builder()
            .uri("/")
            .header("host", "shop--preview.outer.test")
            .body(Body::empty())
            .unwrap();
        let (status, _, body) = body_text(router(state).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, "no such app");
    }

    #[tokio::test]
    async fn public_apps_pass_robots_through_untagged() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-open", "open", fleet.addr.port(), "public").await;
        let state = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        );
        let req = Request::builder()
            .uri("/robots.txt")
            .header("host", "open.outer.test")
            .body(Body::empty())
            .unwrap();
        let (status, headers, body) = body_text(router(state).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        assert!(headers.get("x-robots-tag").is_none());
        let got = echo(&body);
        assert_eq!(got["path"], "/robots.txt", "public robots reach the app");
    }

    #[tokio::test]
    async fn hop_by_hop_headers_are_stripped_both_ways() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-hop", "hop", fleet.addr.port(), "public").await;
        let state = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        );
        let req = Request::builder()
            .uri("/")
            .header("host", "hop.outer.test")
            .header("connection", "keep-alive, x-internal")
            .header("keep-alive", "timeout=5")
            .header("x-internal", "1")
            .header("te", "trailers")
            .header("trailer", "x-t")
            .header("proxy-authorization", "Basic eA==")
            .body(Body::empty())
            .unwrap();
        let (status, headers, body) = body_text(router(state).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        let got = echo(&body);
        for name in [
            "connection",
            "keep-alive",
            // Nominated by `Connection`, not on the fixed list.
            "x-internal",
            "te",
            "trailer",
            "proxy-authorization",
        ] {
            assert!(
                got["headers"].get(name).is_none(),
                "{name} must not reach the app"
            );
        }
        // The fake fleet answers `connection: close`; it must not leak back.
        assert!(headers.get("connection").is_none());
    }

    #[tokio::test]
    async fn touch_request_records_activity() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-touch", "touch", fleet.addr.port(), "public").await;
        let state = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        );
        let (before,): (Option<i64>,) =
            sqlx::query_as("SELECT last_request_at FROM app WHERE id = 'app-touch'")
                .fetch_one(&fix.pool)
                .await
                .unwrap();
        assert_eq!(before, None);
        let req = Request::builder()
            .uri("/")
            .header("host", "touch.outer.test")
            .body(Body::empty())
            .unwrap();
        let (status, _, _) = body_text(router(state).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        let (after,): (Option<i64>,) =
            sqlx::query_as("SELECT last_request_at FROM app WHERE id = 'app-touch'")
                .fetch_one(&fix.pool)
                .await
                .unwrap();
        assert!(after.is_some(), "touch_request must write last_request_at");
    }

    #[tokio::test]
    async fn oversized_headers_are_rejected() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-big", "big", fleet.addr.port(), "public").await;
        let state = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        );
        let req = Request::builder()
            .uri("/")
            .header("host", "big.outer.test")
            .header("x-pad", "p".repeat(20 * 1024))
            .body(Body::empty())
            .unwrap();
        let (status, _, _) = body_text(router(state).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE);
    }

    #[tokio::test]
    async fn failed_wake_is_a_503_with_retry_after() {
        let fix = fixture().await;
        // A held-but-silent loopback listener, and a binary that does not
        // exist, so the wake fails without touching the network. Holding
        // the socket (rather than binding and dropping it) keeps the port
        // out of the ephemeral pool: under parallel load another test's
        // fake fleet could otherwise bind the freed port and answer the
        // wake probe, flaking the expected 503 into a proxied 200.
        let _held = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed = _held.local_addr().unwrap().port();
        insert_app(&fix.pool, "app-down", "down", closed, "public").await;
        let state = ProxyState::new(
            fix.pool.clone(),
            FleetManager::new(crate::fleet::manager::ManagerSettings {
                data_dir: fix._dir.path().to_path_buf(),
                cello_bin: "/nonexistent/cello".to_string(),
                storage: crate::fleet::manager::FleetStorage {
                    endpoint: "https://example.com".to_string(),
                    region: "auto".to_string(),
                    bucket: "outer-dev".to_string(),
                    credentials: crate::store::credentials::CredentialSource::Static {
                        access_key_id: "key".to_string(),
                        secret_access_key: "secret".to_string(),
                    },
                },
                cgroups: None,
                memory_max_bytes: 0,
                cpu_max: "50000 100000".to_string(),
                sleep_after: Duration::from_secs(60),
                credential_refresh_after: Duration::from_secs(6 * 86400),
                wake_timeout: Duration::from_secs(2),
                wake_concurrency: 4,
                secrets_key: crate::secrets::SecretsKey::test_key(),
                always_on_max: 10,
                preview_max: 20,
            }),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        );
        let req = Request::builder()
            .uri("/")
            .header("host", "down.outer.test")
            .body(Body::empty())
            .unwrap();
        let (status, headers, body) = body_text(router(state).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(headers.get("retry-after").unwrap(), "2");
        assert_eq!(body, "this app is starting, try again");
    }

    #[tokio::test]
    async fn a_fenced_app_is_answered_without_waking_its_fleet() {
        // The export stops the source, then copies. A request that arrives
        // while the fence is set must not spawn a fleet (which could write
        // into the cells being copied) and must answer with the migration
        // notice, not the generic starting page.
        let fix = fixture().await;
        let _held = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed = _held.local_addr().unwrap().port();
        insert_app(&fix.pool, "app-move", "moving", closed, "public").await;
        let spawns = fix._dir.path().join("proxy-spawns.log");
        let cello = fix._dir.path().join("proxy-cello");
        std::fs::write(
            &cello,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"{}\"\nexit 1\n",
                spawns.display()
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&cello, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let state = ProxyState::new(
            fix.pool.clone(),
            FleetManager::new(crate::fleet::manager::ManagerSettings {
                data_dir: fix._dir.path().to_path_buf(),
                cello_bin: cello.to_string_lossy().into_owned(),
                storage: crate::fleet::manager::FleetStorage {
                    endpoint: "https://example.com".to_string(),
                    region: "auto".to_string(),
                    bucket: "outer-dev".to_string(),
                    credentials: crate::store::credentials::CredentialSource::Static {
                        access_key_id: "key".to_string(),
                        secret_access_key: "secret".to_string(),
                    },
                },
                cgroups: None,
                memory_max_bytes: 0,
                cpu_max: "50000 100000".to_string(),
                sleep_after: Duration::from_secs(60),
                credential_refresh_after: Duration::from_secs(6 * 86400),
                wake_timeout: Duration::from_secs(2),
                wake_concurrency: 4,
                secrets_key: crate::secrets::SecretsKey::test_key(),
                always_on_max: 10,
                preview_max: 20,
            }),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        );
        sqlx::query(
            "UPDATE app SET migration_state = 'migrating', migration_operation_id = 'op-proxy' \
             WHERE id = 'app-move'",
        )
        .execute(&fix.pool)
        .await
        .unwrap();
        let req = Request::builder()
            .uri("/")
            .header("host", "moving.outer.test")
            .body(Body::empty())
            .unwrap();
        let (status, headers, body) = body_text(router(state).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(headers.get("retry-after").unwrap(), "30");
        assert!(
            body.contains("being moved to another instance"),
            "the migration notice, not the starting page: {body}"
        );
        assert!(
            !spawns.exists(),
            "a fenced app must never reach a spawn: {}",
            std::fs::read_to_string(&spawns).unwrap_or_default()
        );
    }

    #[test]
    fn connection_tokens_split_comma_separated_names_case_insensitively() {
        let mut headers = HeaderMap::new();
        let first: axum::http::HeaderValue = "Keep-Alive, X-Internal ".parse().unwrap();
        headers.insert("connection", first);
        let second: axum::http::HeaderValue = "x-extra".parse().unwrap();
        headers.append("connection", second);
        assert_eq!(
            connection_tokens(&headers),
            vec!["keep-alive", "x-internal", "x-extra"]
        );
        assert!(connection_tokens(&HeaderMap::new()).is_empty());
    }

    #[tokio::test]
    async fn connection_nominated_response_headers_are_stripped() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-nom", "nom", fleet.addr.port(), "public").await;
        let state = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        );
        let req = Request::builder()
            .uri("/nominated")
            .header("host", "nom.outer.test")
            .body(Body::empty())
            .unwrap();
        let (status, headers, _) = body_text(router(state).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        // The fake fleet answers `connection: x-resp-secret` alongside the
        // nominated header; neither may leak downstream.
        assert!(headers.get("connection").is_none());
        assert!(
            headers.get("x-resp-secret").is_none(),
            "a Connection-nominated response header must not reach the client"
        );
    }

    #[tokio::test]
    async fn client_forwarded_headers_never_reach_upstream() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-fwd", "fwd", fleet.addr.port(), "public").await;
        let state = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        );
        let mut req = Request::builder()
            .uri("/")
            .header("host", "fwd.outer.test")
            .header("x-forwarded-for", "evil")
            .header("x-forwarded-host", "evil.example")
            .header("x-forwarded-proto", "https")
            .header("forwarded", "for=1.2.3.4")
            .body(Body::empty())
            .unwrap();
        req.extensions_mut()
            .insert(ConnectInfo("9.9.9.9:1234".parse::<SocketAddr>().unwrap()));
        let (status, _, body) = body_text(router(state).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        let got = echo(&body);
        assert_eq!(
            got["headers"]["x-forwarded-for"], "9.9.9.9",
            "only the real peer IP reaches upstream, never the client's value"
        );
        assert_eq!(got["headers"]["x-forwarded-proto"], "http");
        assert_eq!(got["headers"]["x-forwarded-host"], "fwd.outer.test");
        assert!(
            got["headers"].get("forwarded").is_none(),
            "a client-sent forwarded header must not reach upstream"
        );
    }

    #[tokio::test]
    async fn behind_tunnel_uses_cf_connecting_ip() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-cf", "cf", fleet.addr.port(), "public").await;
        let state = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            true,
            MetricsAgg::new(),
        );
        let mut req = Request::builder()
            .uri("/")
            .header("host", "cf.outer.test")
            .header("cf-connecting-ip", "203.0.113.7")
            .body(Body::empty())
            .unwrap();
        req.extensions_mut()
            .insert(ConnectInfo("9.9.9.9:1234".parse::<SocketAddr>().unwrap()));
        let (status, _, body) = body_text(router(state).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        let got = echo(&body);
        assert_eq!(got["headers"]["x-forwarded-for"], "203.0.113.7");
        assert_eq!(got["headers"]["cf-connecting-ip"], "203.0.113.7");
        assert_eq!(got["headers"]["x-forwarded-proto"], "https");
    }

    #[tokio::test]
    async fn local_dev_strips_spoofable_cf_connecting_ip() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-plain", "plain", fleet.addr.port(), "public").await;
        let state = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        );
        let mut req = Request::builder()
            .uri("/")
            .header("host", "plain.outer.test")
            .header("cf-connecting-ip", "203.0.113.7")
            .body(Body::empty())
            .unwrap();
        req.extensions_mut()
            .insert(ConnectInfo("9.9.9.9:1234".parse::<SocketAddr>().unwrap()));
        let (status, _, body) = body_text(router(state).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        let got = echo(&body);
        assert_eq!(
            got["headers"]["x-forwarded-for"], "9.9.9.9",
            "off the tunnel the peer IP wins, never the spoofable header"
        );
        assert!(
            got["headers"].get("cf-connecting-ip").is_none(),
            "a client-sent cf-connecting-ip must not reach upstream when local"
        );
        assert_eq!(got["headers"]["x-forwarded-proto"], "http");
    }

    #[tokio::test]
    async fn invalid_cf_connecting_ip_falls_back_to_peer() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-badcf", "badcf", fleet.addr.port(), "public").await;
        let state = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            true,
            MetricsAgg::new(),
        );
        let mut req = Request::builder()
            .uri("/")
            .header("host", "badcf.outer.test")
            .header("cf-connecting-ip", "not-an-ip")
            .body(Body::empty())
            .unwrap();
        req.extensions_mut()
            .insert(ConnectInfo("9.9.9.9:1234".parse::<SocketAddr>().unwrap()));
        let (status, _, body) = body_text(router(state).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        let got = echo(&body);
        assert_eq!(got["headers"]["x-forwarded-for"], "9.9.9.9");
        assert!(
            got["headers"].get("cf-connecting-ip").is_none(),
            "an invalid cf-connecting-ip must not reach upstream"
        );
    }

    #[tokio::test]
    async fn forwarded_requests_count_for_that_app_only() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(
            &fix.pool,
            "app-metered",
            "metered",
            fleet.addr.port(),
            "public",
        )
        .await;
        // Idle rows only (never requested, so nothing wakes them): they
        // prove a flush attributes counts to exactly the hit app.
        insert_app(
            &fix.pool,
            "app-other",
            "other",
            fleet.addr.port() + 1,
            "public",
        )
        .await;
        insert_app(
            &fix.pool,
            "app-quiet2",
            "quiet2",
            fleet.addr.port() + 2,
            "unlisted",
        )
        .await;
        let state = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        );
        async fn get(state: &ProxyState, host: &str, uri: &str) -> (StatusCode, String) {
            let mut req = Request::builder()
                .uri(uri)
                .header("host", host)
                .body(Body::empty())
                .unwrap();
            req.extensions_mut()
                .insert(ConnectInfo("9.9.9.9:1234".parse::<SocketAddr>().unwrap()));
            let (status, _, body) =
                body_text(router(state.clone()).oneshot(req).await.unwrap()).await;
            (status, body)
        }
        for _ in 0..3 {
            let (status, _) = get(&state, "metered.outer.test", "/items/42").await;
            assert_eq!(status, StatusCode::OK);
        }
        // Excluded from metrics: the cello health gate, the unlisted
        // robots override Outer serves itself, and unknown hosts.
        let (status, _) = get(&state, "metered.outer.test", "/.well-known/cello/health").await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = get(&state, "quiet2.outer.test", "/robots.txt").await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = get(&state, "ghost.outer.test", "/").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        state.metrics.flush(&fix.pool).await.unwrap();
        let minutes: Vec<(String, i64, i64)> =
            sqlx::query_as("SELECT app_id, requests, visitors FROM metric_minute ORDER BY app_id")
                .fetch_all(&fix.pool)
                .await
                .unwrap();
        assert_eq!(
            minutes,
            [("app-metered".to_string(), 3, 1)],
            "three hits from one peer IP: 3 requests, 1 visitor; nothing else counts"
        );
        let paths: Vec<(String, i64)> =
            sqlx::query_as("SELECT path, requests FROM path_hour ORDER BY path")
                .fetch_all(&fix.pool)
                .await
                .unwrap();
        assert_eq!(paths, [("/items/:id".to_string(), 3)]);
    }

    #[tokio::test]
    async fn renamed_slug_redirects_to_the_new_host() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-new", "new", fleet.addr.port(), "public").await;
        sqlx::query("INSERT INTO slug_redirect (slug, renamed_to) VALUES ('old', 'new')")
            .execute(&fix.pool)
            .await
            .unwrap();
        let state = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        );
        async fn get(state: &ProxyState, host: &str, uri: &str) -> (StatusCode, HeaderMap, String) {
            let req = Request::builder()
                .uri(uri)
                .header("host", host)
                .body(Body::empty())
                .unwrap();
            body_text(router(state.clone()).oneshot(req).await.unwrap()).await
        }
        // Path and query survive; the dev port on the authority survives.
        let (status, headers, _) = get(&state, "old.outer.test", "/items/42?page=2").await;
        assert_eq!(status, StatusCode::PERMANENT_REDIRECT);
        assert_eq!(
            headers.get("location").and_then(|v| v.to_str().ok()),
            Some("http://new.outer.test/items/42?page=2")
        );
        let (status, headers, _) = get(&state, "old.outer.test:8080", "/").await;
        assert_eq!(status, StatusCode::PERMANENT_REDIRECT);
        assert_eq!(
            headers.get("location").and_then(|v| v.to_str().ok()),
            Some("http://new.outer.test:8080/")
        );
        // Deleted and unknown slugs still 404: a plain delete leaves no
        // redirect behind.
        let (status, _, body) = get(&state, "gone.outer.test", "/").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, "no such app");
        let (status, _, _) = get(&state, "ghost.outer.test", "/").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        // The new hostname itself is untouched by the redirect row.
        let (status, _, _) = get(&state, "new.outer.test", "/ok").await;
        assert_eq!(status, StatusCode::OK);
    }
    #[tokio::test]
    async fn live_app_wins_over_a_stale_redirect() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        let fleet_old = start_fake_fleet().await;
        insert_app(&fix.pool, "app-new", "new", fleet.addr.port(), "public").await;
        insert_app(&fix.pool, "app-old", "old", fleet_old.addr.port(), "public").await;
        // The redirect still names the rename target, but the slug is live
        // again (a claim normally deletes the row; this plants the stale
        // shape to prove the lookup order).
        sqlx::query("INSERT INTO slug_redirect (slug, renamed_to) VALUES ('old', 'new')")
            .execute(&fix.pool)
            .await
            .unwrap();
        let state = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        );
        async fn get(state: &ProxyState, host: &str, uri: &str) -> (StatusCode, HeaderMap, String) {
            let req = Request::builder()
                .uri(uri)
                .header("host", host)
                .body(Body::empty())
                .unwrap();
            body_text(router(state.clone()).oneshot(req).await.unwrap()).await
        }
        // The live app serves; it never 308s to the redirect target.
        let (status, _, _) = get(&state, "old.outer.test", "/ok").await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn custom_domains_route_only_when_active() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "unlisted").await;
        async fn add(pool: &sqlx::SqlitePool, host: &str, status: &str) {
            sqlx::query(
                "INSERT INTO app_domain (hostname, app_id, cf_custom_hostname_id, status, created_at) \
                 VALUES (?1, 'app-shop', 'cf-1', ?2, 0)",
            )
            .bind(host)
            .bind(status)
            .execute(pool)
            .await
            .unwrap();
        }
        add(&fix.pool, "shop.example.com", "active").await;
        add(&fix.pool, "soon.example.com", "pending").await;
        add(&fix.pool, "dead.example.com", "failed").await;
        let state = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        );
        // Active: forwards to the fleet, with the unlisted robots header.
        let req = Request::builder()
            .uri("/items")
            .header("host", "shop.example.com")
            .body(Body::empty())
            .unwrap();
        let (status, headers, body) =
            body_text(router(state.clone()).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers.get("x-robots-tag").and_then(|v| v.to_str().ok()),
            Some("noindex, nofollow"),
            "custom hosts keep the app's visibility headers"
        );
        assert_eq!(echo(&body)["path"], "/items");
        // Pending: a setup page, never the fleet.
        let req = Request::builder()
            .uri("/")
            .header("host", "soon.example.com")
            .body(Body::empty())
            .unwrap();
        let (status, _, body) = body_text(router(state.clone()).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(body.contains("verifying"), "{body}");
        // Failed: names the fix and the console card.
        let req = Request::builder()
            .uri("/")
            .header("host", "dead.example.com")
            .body(Body::empty())
            .unwrap();
        let (status, _, body) = body_text(router(state.clone()).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(body.contains("failed validation"), "{body}");
        // Unknown: exactly like a missing app host.
        let req = Request::builder()
            .uri("/")
            .header("host", "nope.example.com")
            .body(Body::empty())
            .unwrap();
        let (status, _, body) = body_text(router(state.clone()).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, "no such app");
        assert_eq!(
            fleet.hits.load(Ordering::SeqCst),
            1,
            "only the active host forwards"
        );
    }
    /// One proxy state whose token table the test also holds: mint here,
    /// the proxy claims on the request.
    fn look_state(
        pool: sqlx::SqlitePool,
        dir: &std::path::Path,
        tokens: crate::look_tokens::LookTokens,
    ) -> ProxyState {
        ProxyState::new(
            pool,
            manager(dir),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        )
        .with_look_tokens(tokens)
    }

    /// The screenshot browser's navigation, optionally carrying a token.
    fn look_html_request(token: Option<&str>) -> Request {
        let mut req = Request::builder()
            .uri("/look-html")
            .header("host", "shop.outer.test")
            .header("accept", "text/html,*/*;q=0.8");
        if let Some(token) = token {
            req = req.header(LOOK_HEADER, token);
        }
        req.body(Body::empty()).unwrap()
    }

    /// The isolation shim as text, for expected-body assembly.
    fn cookie_shim() -> String {
        String::from_utf8(crate::cookies::cookie_shim_snippet()).unwrap()
    }

    /// A live token injects the recorder right after `<head>`, asks
    /// upstream for identity, and never leaks the token upstream.
    #[tokio::test]
    async fn look_token_injects_recorder_and_hides_token_upstream() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        let tokens = crate::look_tokens::LookTokens::new();
        let token = tokens.mint("shop.outer.test");
        let state = look_state(fix.pool.clone(), fix._dir.path(), tokens);

        let (status, headers, body) = body_text(
            router(state)
                .oneshot(look_html_request(Some(&token)))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        // The shim lands right after `<head>`, ahead of the recorder and
        // every app script; the badge still closes the page on Free.
        let mut expected = String::from("<html><head>");
        expected.push_str(&cookie_shim());
        expected.push_str(&String::from_utf8(look_snippet()).unwrap());
        expected.push_str(
            "<title>T</title></head><body>hi<!--ae:identity leaked:false--></body></html>",
        );
        expected.push_str(&String::from_utf8(badge::badge_snippet("shop")).unwrap());
        assert_eq!(
            body, expected,
            "shim, then recorder injected; token stripped, identity asked"
        );
        assert_eq!(
            headers.get("content-type").and_then(|v| v.to_str().ok()),
            Some("text/html; charset=utf-8")
        );
        assert_eq!(
            headers
                .get("content-length")
                .and_then(|v| v.to_str().ok())
                .and_then(|text| text.parse::<usize>().ok()),
            Some(body.len()),
            "content-length fixed for the injected body"
        );
        assert!(body.contains("id=\"__outer_look\""), "{body}");
        assert_eq!(
            headers.get("cache-control").and_then(|v| v.to_str().ok()),
            Some("no-store, private"),
            "the edge must never cache the recorder page"
        );
    }

    /// What Cloudflare returns is the page's serialized DOM: the injected
    /// recorder script followed by the log element it filled. The parser
    /// must read the log element, never text inside the recorder itself.
    #[test]
    fn serialized_recorder_page_parses_to_the_recorded_log() {
        let page =
            inject_look_snippet(b"<html><head><title>T</title></head><body>hi</body></html>");
        let recorded = String::from_utf8(page).unwrap().replace(
            "{\"console\":[],\"failed\":[]}",
            "{\"console\":[{\"level\":\"error\",\"message\":\"boom\"}],\"failed\":[{\"url\":\"/x.png\",\"error\":\"load failed\"}]}",
        );
        let capture = crate::browser::parse_look_capture(&recorded).expect("log element found");
        assert_eq!(capture.console.len(), 1);
        assert_eq!(capture.console[0].message, "boom");
        assert_eq!(capture.failed.len(), 1);
    }

    /// A logged `</script>` survives inject → serialize → parse: the
    /// recorder escapes `<` as `\u003c` before assigning `textContent`
    /// (a literal close tag would truncate the data element and the tool
    /// would report `missing`), and the parser decodes the escape back.
    /// This pins the parser side of that contract — the recorder half is
    /// exercised by running the shipped JS in node (see the review reply).
    #[test]
    fn recorded_closing_script_tag_survives_serialize_and_parse() {
        let page =
            inject_look_snippet(b"<html><head><title>T</title></head><body>hi</body></html>");
        let escaped = serde_json::json!({
            "console": [{"level": "error", "message": "boom </script> bam"}],
            "failed": [],
        })
        .to_string()
        .replace('<', "\\u003c");
        let recorded = String::from_utf8(page)
            .unwrap()
            .replace("{\"console\":[],\"failed\":[]}", &escaped);
        // The serialized page carries no literal close tag inside the log
        // element: recorder script close plus the element close, nothing
        // more — the truncation the unescaped form caused cannot happen.
        assert_eq!(
            recorded.matches("</script>").count(),
            2,
            "unescaped close tag leaks into the serialized page"
        );
        let capture = crate::browser::parse_look_capture(&recorded).expect("log element found");
        assert_eq!(capture.console.len(), 1);
        assert_eq!(capture.console[0].message, "boom </script> bam");
    }

    /// Without any token the recorder never runs for real visitors — but the
    /// isolation shim still does: every shared-domain HTML page carries it.
    #[tokio::test]
    async fn look_without_token_skips_recorder_but_adds_cookie_shim() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        // Pro owner: isolates the look path from the Free badge.
        set_plan(&fix.pool, "pro").await;
        let state = look_state(
            fix.pool.clone(),
            fix._dir.path(),
            crate::look_tokens::LookTokens::new(),
        );

        let (status, headers, body) = body_text(
            router(state)
                .oneshot(look_html_request(None))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let shimmed = crate::cookies::inject_cookie_shim(
            b"<html><head><title>T</title></head><body>hi<!--ae:identity leaked:false--></body></html>",
        );
        let expected = String::from_utf8(inject_telemetry_tag(&shimmed, c_js_tag())).unwrap();
        assert_eq!(body, expected);
        assert_eq!(content_len(&headers), Some(body.len()));
    }

    /// Tokens are single-use and host-bound: a replay or a token minted for
    /// another host injects nothing.
    #[tokio::test]
    async fn look_token_replays_and_foreign_hosts_inject_nothing() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        let tokens = crate::look_tokens::LookTokens::new();
        let token = tokens.mint("shop.outer.test");
        let foreign = tokens.mint("other.outer.test");
        let state = look_state(fix.pool.clone(), fix._dir.path(), tokens);
        let (_, _, first) = body_text(
            router(state.clone())
                .oneshot(look_html_request(Some(&token)))
                .await
                .unwrap(),
        )
        .await;
        assert!(
            first.contains("id=\"__outer_look\""),
            "live token injects: {first}"
        );
        // Replay of the consumed token and a token minted for another host
        // both inject nothing.
        for attempt in [token, foreign] {
            let (_, _, body) = body_text(
                router(state.clone())
                    .oneshot(look_html_request(Some(&attempt)))
                    .await
                    .unwrap(),
            )
            .await;
            assert!(
                !body.contains("__outer_look"),
                "no recorder, no marker: {body}"
            );
        }
    }

    /// An expired token is exactly like no token: the recorder never runs —
    /// but the isolation shim still does.
    #[tokio::test]
    async fn look_expired_token_skips_recorder_but_adds_cookie_shim() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        // Pro owner: isolates the look path from the Free badge.
        set_plan(&fix.pool, "pro").await;
        let tokens = crate::look_tokens::LookTokens::new();
        let stale = tokens.mint_expired("shop.outer.test");
        let state = look_state(fix.pool.clone(), fix._dir.path(), tokens);

        let (status, _, body) = body_text(
            router(state)
                .oneshot(look_html_request(Some(&stale)))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let shimmed = crate::cookies::inject_cookie_shim(
            b"<html><head><title>T</title></head><body>hi<!--ae:identity leaked:false--></body></html>",
        );
        let expected = String::from_utf8(inject_telemetry_tag(&shimmed, c_js_tag())).unwrap();
        assert_eq!(body, expected);
    }

    /// A CSP blocking inline scripts skips the recorder but leaves a marker
    /// the tool reports; `'unsafe-inline'` allows the injection. Either way
    /// the isolation shim is injected with its hash allowlisted.
    #[tokio::test]
    async fn look_csp_block_skips_with_marker_and_allowance_injects() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        let tokens = crate::look_tokens::LookTokens::new();
        let state = look_state(fix.pool.clone(), fix._dir.path(), tokens.clone());

        let blocked = tokens.mint("shop.outer.test");
        let req = Request::builder()
            .uri("/look-csp")
            .header("host", "shop.outer.test")
            .header(LOOK_HEADER, blocked)
            .body(Body::empty())
            .unwrap();
        let (status, headers, body) =
            body_text(router(state.clone()).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!body.contains("id=\"__outer_look\""), "no recorder: {body}");
        assert!(
            body.starts_with("<!--__outer_look:csp-->"),
            "skip marker first: {body}"
        );
        assert!(
            body.matches("<script>").count() == 1,
            "exactly the shim script: {body}"
        );
        assert!(body.contains("__Host-o."), "shim injected: {body}");
        let hash = crate::cookies::shim_csp_hash();
        assert!(
            headers
                .get("content-security-policy")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|policy| policy.contains(&hash)),
            "shim hash allowlisted: {:?}",
            headers.get("content-security-policy")
        );
        assert_eq!(
            headers
                .get("content-length")
                .and_then(|v| v.to_str().ok())
                .and_then(|text| text.parse::<usize>().ok()),
            Some(body.len())
        );

        let allowed = tokens.mint("shop.outer.test");
        let req = Request::builder()
            .uri("/look-csp-ok")
            .header("host", "shop.outer.test")
            .header(LOOK_HEADER, allowed)
            .body(Body::empty())
            .unwrap();
        let (_, _, body) = body_text(router(state).oneshot(req).await.unwrap()).await;
        assert!(body.contains("id=\"__outer_look\""), "injected: {body}");
        assert!(!body.contains("__outer_look:csp"), "{body}");
        assert!(
            body.contains("__Host-o."),
            "shim alongside recorder: {body}"
        );
    }

    /// An oversize page streams with the marker prepended instead of
    /// sitting fully in memory, and the tail still arrives intact.
    #[tokio::test]
    async fn look_oversize_page_streams_with_marker() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        let tokens = crate::look_tokens::LookTokens::new();
        let token = tokens.mint("shop.outer.test");
        let state = look_state(fix.pool.clone(), fix._dir.path(), tokens);

        let req = Request::builder()
            .uri("/look-big")
            .header("host", "shop.outer.test")
            .header("accept", "text/html,*/*;q=0.8")
            .header(LOOK_HEADER, token)
            .body(Body::empty())
            .unwrap();
        // Past `body_text`'s 1 MiB helper cap: read the whole streamed page.
        let response = router(state).oneshot(req).await.unwrap();
        let (parts, body) = response.into_parts();
        let status = parts.status;
        let headers = parts.headers;
        let bytes = to_bytes(body, 4 * 1024 * 1024).await.unwrap();
        let body = String::from_utf8(bytes.to_vec()).unwrap();
        assert_eq!(status, StatusCode::OK);
        // The shim rides right behind the marker, ahead of the page: the
        // oversize path never buffers, so it cannot thread the head.
        let shim = cookie_shim();
        assert!(
            body.starts_with(&format!("<!--__outer_look:oversize-->{shim}")),
            "marker, then shim"
        );
        // The fixture owner is Free: the streamed tail ends with the badge.
        assert!(body.contains("</body></html>"), "page whole");
        assert!(
            body.ends_with(&String::from_utf8(badge::badge_snippet("shop")).unwrap()),
            "badge last"
        );
        assert!(
            !body.contains("id=\"__outer_look\""),
            "no recorder: oversize"
        );
        assert!(
            body.len() > MAX_LOOK_HTML_BYTES,
            "page still whole: {} bytes",
            body.len()
        );
        assert_eq!(
            headers
                .get("content-length")
                .and_then(|v| v.to_str().ok())
                .and_then(|text| text.parse::<usize>().ok()),
            Some(body.len())
        );
    }

    /// Encoded bodies and non-HTML responses pass through untouched with a
    /// live token: only plain HTML is ever edited.
    #[tokio::test]
    async fn look_encoded_and_non_html_bodies_pass_through() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        let tokens = crate::look_tokens::LookTokens::new();
        let state = look_state(fix.pool.clone(), fix._dir.path(), tokens.clone());

        let token = tokens.mint("shop.outer.test");
        let req = Request::builder()
            .uri("/look-gzip")
            .header("host", "shop.outer.test")
            .header(LOOK_HEADER, token)
            .body(Body::empty())
            .unwrap();
        let (status, headers, body) =
            body_text(router(state.clone()).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "opaque-not-really-gzip");
        assert!(!body.contains("__outer_look"), "{body}");
        assert_eq!(
            headers
                .get("content-encoding")
                .and_then(|v| v.to_str().ok()),
            Some("gzip")
        );

        // The JSON echo fallback is not HTML: identical to the untokened
        // render of the same request shape.
        let token = tokens.mint("shop.outer.test");
        let req = Request::builder()
            .uri("/items?page=2")
            .header("host", "shop.outer.test")
            .header(LOOK_HEADER, token)
            .body(Body::empty())
            .unwrap();
        let (_, _, tokened) = body_text(router(state.clone()).oneshot(req).await.unwrap()).await;
        let req = Request::builder()
            .uri("/items?page=2")
            .header("host", "shop.outer.test")
            .header("accept-encoding", "identity")
            .body(Body::empty())
            .unwrap();
        let (_, _, plain) = body_text(router(state).oneshot(req).await.unwrap()).await;
        assert_eq!(tokened, plain, "non-HTML untouched");
        assert!(!tokened.contains("__outer_look"), "{tokened}");
    }

    /// Flip the fixture owner's plan between requests.
    async fn set_plan(pool: &sqlx::SqlitePool, plan: &str) {
        sqlx::query("UPDATE user SET plan = ?1 WHERE id = 'a1'")
            .bind(plan)
            .execute(pool)
            .await
            .unwrap();
    }

    fn badge_state(pool: sqlx::SqlitePool, dir: &std::path::Path) -> ProxyState {
        ProxyState::new(
            pool,
            manager(dir),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        )
    }

    fn content_len(headers: &HeaderMap) -> Option<usize> {
        headers
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|text| text.parse().ok())
    }

    fn shop_badge() -> String {
        String::from_utf8(badge::badge_snippet("shop")).unwrap()
    }

    /// A browser navigation to `path` on the shop app.
    fn shop_html(path: &str) -> Request {
        Request::builder()
            .uri(path)
            .header("host", "shop.outer.test")
            .header(
                "accept",
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
            )
            .body(Body::empty())
            .unwrap()
    }

    /// The badge follows the plan, not the page: a Free navigation never
    /// revalidates into a 304 (which would reuse a page cached under another
    /// plan), and the badged page carries no validators and must revalidate.
    #[tokio::test]
    async fn badge_pages_never_reuse_a_cached_body() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        let state = badge_state(fix.pool.clone(), fix._dir.path());

        let mut req = shop_html("/etag-html");
        req.headers_mut().insert(
            "if-none-match",
            axum::http::HeaderValue::from_static("\"v1\""),
        );
        let (status, headers, body) = body_text(router(state).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK, "conditional dropped: full page");
        assert!(body.ends_with(&shop_badge()), "{body}");
        assert!(headers.get("etag").is_none());
        assert!(headers.get("last-modified").is_none());
        assert_eq!(
            headers.get("cache-control").and_then(|v| v.to_str().ok()),
            Some("private, no-cache")
        );
    }

    /// A Pro shared-domain navigation never revalidates into a 304 either:
    /// shimmed pages carry no validators, so a client validator can only
    /// belong to a copy an older proxy served (possibly truncated).
    #[tokio::test]
    async fn shared_pages_never_revalidate_a_cached_body() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        set_plan(&fix.pool, "pro").await;
        let state = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        );

        let mut req = shop_html("/etag-html");
        req.headers_mut().insert(
            "if-none-match",
            axum::http::HeaderValue::from_static("\"v1\""),
        );
        let (status, headers, body) = body_text(router(state).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK, "conditional dropped: full page");
        assert!(body.contains("__Host-o."), "{body}");
        assert!(body.ends_with("cached</body></html>"), "{body}");
        assert!(headers.get("etag").is_none());
    }

    /// A Free owner's HTML page gets exactly one badge at the end, with a
    /// corrected length, and upstream saw the identity request.
    #[tokio::test]
    async fn badge_free_page_gets_exactly_one_badge_at_end() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        let state = badge_state(fix.pool.clone(), fix._dir.path());

        let (status, headers, body) = body_text(
            router(state)
                .oneshot(shop_html("/look-html"))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.ends_with(&shop_badge()), "badge last: {body}");
        assert_eq!(
            body.matches("id=\"outer-badge\"").count(),
            1,
            "exactly one badge: {body}"
        );
        assert!(body.contains("?ref=shop"), "{body}");
        assert!(
            body.contains("<!--ae:identity leaked:false-->"),
            "identity asked so the page arrives plain: {body}"
        );
        assert_eq!(content_len(&headers), Some(body.len()));
    }

    /// A Pro owner's page carries no badge and keeps its own encoding — but
    /// the isolation shim and the telemetry tag still inject exactly once
    /// each, with a fixed length.
    #[tokio::test]
    async fn pro_owner_page_gets_shim_but_no_badge() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        set_plan(&fix.pool, "pro").await;
        let state = badge_state(fix.pool.clone(), fix._dir.path());

        let (status, headers, body) = body_text(
            router(state)
                .oneshot(shop_html("/look-html"))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let shimmed = crate::cookies::inject_cookie_shim(
            b"<html><head><title>T</title></head><body>hi<!--ae:identity leaked:false--></body></html>",
        );
        let expected = String::from_utf8(inject_telemetry_tag(&shimmed, c_js_tag())).unwrap();
        assert_eq!(body, expected);
        assert!(!body.contains("outer-badge"), "{body}");
        assert_eq!(content_len(&headers), Some(body.len()));
    }

    /// The plan is read per request, so an upgrade or downgrade flips the
    /// next response with nothing to invalidate.
    #[tokio::test]
    async fn badge_plan_flip_applies_on_next_request() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        let state = badge_state(fix.pool.clone(), fix._dir.path());

        let (_, _, free) = body_text(
            router(state.clone())
                .oneshot(shop_html("/look-html"))
                .await
                .unwrap(),
        )
        .await;
        assert!(free.ends_with(&shop_badge()), "{free}");
        set_plan(&fix.pool, "pro").await;
        let (_, _, pro) = body_text(
            router(state.clone())
                .oneshot(shop_html("/look-html"))
                .await
                .unwrap(),
        )
        .await;
        assert!(!pro.contains("outer-badge"), "{pro}");
        set_plan(&fix.pool, "free").await;
        let (_, _, free_again) = body_text(
            router(state)
                .oneshot(shop_html("/look-html"))
                .await
                .unwrap(),
        )
        .await;
        assert!(free_again.ends_with(&shop_badge()), "{free_again}");
    }

    /// CSS, images, and JSON pass through byte-identical: only `text/html`
    /// is ever touched, and API fetches keep their encoding.
    #[tokio::test]
    async fn badge_non_html_byte_identical() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        let state = badge_state(fix.pool.clone(), fix._dir.path());

        let req = Request::builder()
            .uri("/asset.css")
            .header("host", "shop.outer.test")
            .header("accept", "text/css")
            .body(Body::empty())
            .unwrap();
        let (status, headers, body) =
            body_text(router(state.clone()).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "body{color:red}");
        assert_eq!(content_len(&headers), Some(body.len()));

        let req = Request::builder()
            .uri("/pixel.png")
            .header("host", "shop.outer.test")
            .header("accept", "image/png")
            .body(Body::empty())
            .unwrap();
        let (_, _, body) = body_text(router(state.clone()).oneshot(req).await.unwrap()).await;
        assert_eq!(body, "PNG-DATA");
        assert!(!body.contains("outer-badge"), "{body}");

        let req = Request::builder()
            .uri("/items?page=2")
            .header("host", "shop.outer.test")
            .header("accept", "application/json")
            .header("accept-encoding", "gzip")
            .body(Body::empty())
            .unwrap();
        let (_, _, body) = body_text(router(state).oneshot(req).await.unwrap()).await;
        assert!(!body.contains("outer-badge"), "{body}");
        let echoed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(echoed["headers"]["accept-encoding"], "gzip");
    }

    /// Upstream may ignore the identity request and encode anyway: encoded
    /// bytes pass through untouched, badge or no badge.
    #[tokio::test]
    async fn badge_gzip_upstream_passes_through() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        let state = badge_state(fix.pool.clone(), fix._dir.path());

        let req = Request::builder()
            .uri("/look-gzip")
            .header("host", "shop.outer.test")
            .header("accept", "text/html")
            .body(Body::empty())
            .unwrap();
        let (status, headers, body) = body_text(router(state).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "opaque-not-really-gzip");
        assert!(!body.contains("outer-badge"), "{body}");
        assert_eq!(
            headers
                .get("content-encoding")
                .and_then(|v| v.to_str().ok()),
            Some("gzip")
        );
    }

    /// HEAD answers carry no badge and no shim (and skip the plan lookup, so
    /// the client's encoding goes upstream as-is); a 304 stays an empty 304.
    #[tokio::test]
    async fn badge_head_and_304_untouched() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        let state = badge_state(fix.pool.clone(), fix._dir.path());

        let (_, _, get_body) = body_text(
            router(state.clone())
                .oneshot(shop_html("/look-html"))
                .await
                .unwrap(),
        )
        .await;
        assert!(get_body.ends_with(&shop_badge()), "{get_body}");
        let head = Request::builder()
            .method("HEAD")
            .uri("/look-html")
            .header("host", "shop.outer.test")
            .body(Body::empty())
            .unwrap();
        let (status, headers, head_body) =
            body_text(router(state.clone()).oneshot(head).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        assert!(head_body.is_empty());
        // The fake page echoes the encoding asked for: GET was forced to
        // `identity`, HEAD forwards none, so its own length is 8 bytes less.
        // Neither HEAD nor the 304 carries the badge, the shim or the
        // telemetry tag (the tag rides the GET navigation only).
        assert_eq!(
            content_len(&headers),
            Some(
                get_body.len()
                    - shop_badge().len()
                    - cookie_shim().len()
                    - c_js_tag().len()
                    - "identity".len()
            ),
            "the page's own length, not the badged one"
        );

        let (status, _, body) = body_text(
            router(state)
                .oneshot(shop_html("/not-modified"))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_MODIFIED);
        assert!(body.is_empty());
    }

    /// The first chunk leaves before upstream finishes: the cookie shim
    /// injects into the head prefix and the badge chains onto the open
    /// stream, never buffered.
    #[tokio::test]
    async fn badge_first_chunk_streams_before_upstream_finishes() {
        use http_body_util::BodyExt as _;

        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        let state = badge_state(fix.pool.clone(), fix._dir.path());

        let response = router(state)
            .oneshot(shop_html("/slow-html"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            response.headers().get("content-length").is_none(),
            "no declared length: chunked"
        );
        let started = Instant::now();
        let mut body = response.into_body();
        let first = tokio::time::timeout(Duration::from_secs(5), body.frame())
            .await
            .expect("first chunk arrives while upstream still sleeps")
            .expect("upstream open")
            .expect("a frame, not the end")
            .into_data()
            .expect("data, not trailers");
        let first_elapsed = started.elapsed();
        // The socket may split the injected prefix; any non-empty prefix of
        // it arriving now proves the stream wasn't held back.
        let prefix = format!(
            "<html><head>{}{}</head><body>slow-",
            cookie_shim(),
            String::from_utf8_lossy(c_js_tag())
        );
        assert!(
            !first.is_empty() && prefix.as_bytes().starts_with(&first),
            "{first:?}"
        );
        let mut tail = Vec::new();
        while let Some(next) = body.frame().await {
            if let Ok(data) = next.expect("upstream open").into_data() {
                tail.extend_from_slice(&data);
            }
        }
        let gap = started.elapsed() - first_elapsed;
        let mut page = first.to_vec();
        page.extend_from_slice(&tail);
        assert_eq!(
            String::from_utf8(page).unwrap(),
            format!("{prefix}-tail</body></html>{}", shop_badge())
        );
        assert!(
            gap >= Duration::from_millis(300),
            "the tail waited on upstream: {gap:?}"
        );
    }

    /// With a live look token on a Free app, the shim, the recorder and the
    /// badge coexist: the shim runs first, the badge closes the page.
    #[tokio::test]
    async fn badge_coexists_with_look_recorder() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        let tokens = crate::look_tokens::LookTokens::new();
        let token = tokens.mint("shop.outer.test");
        let state = look_state(fix.pool.clone(), fix._dir.path(), tokens);

        let (status, headers, body) = body_text(
            router(state)
                .oneshot(look_html_request(Some(&token)))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("id=\"__outer_look\""), "{body}");
        assert!(body.contains("__Host-o."), "shim first: {body}");
        assert!(body.ends_with(&shop_badge()), "badge closes the page");
        assert_eq!(content_len(&headers), Some(body.len()));
    }

    /// Shared-domain HTML carries exactly one shim; assets and API JSON
    /// carry none.
    #[tokio::test]
    async fn shim_injects_once_into_html_only() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        set_plan(&fix.pool, "pro").await;
        let state = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        );

        let (_, _, html) = outer_get(&state, "shop.outer.test", "/look-html").await;
        assert_eq!(html.matches("<script>").count(), 1, "{html}");
        assert!(html.contains("__Host-o."), "{html}");
        assert!(html.starts_with("<html><head><script>"), "{html}");

        let (status, _, png) = outer_get(&state, "shop.outer.test", "/pixel.png").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(png, "PNG-DATA");

        let (status, _, json) = outer_get(&state, "shop.outer.test", "/echo").await;
        assert_eq!(status, StatusCode::OK);
        assert!(!json.contains("<script>"), "{json}");
    }

    /// A sized HTML page that arrives in several frames gets the shim in
    /// its head prefix and streams the rest: the upstream length and
    /// validators describe the unshimmed bytes, so none of them survive.
    #[tokio::test]
    async fn streamed_shim_drops_upstream_length_and_validators() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        set_plan(&fix.pool, "pro").await;
        let state = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        );

        let (status, headers, html) =
            outer_get(&state, "shop.outer.test", "/sized-slow-html").await;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains("__Host-o."), "{html}");
        assert!(html.ends_with("slow--tail</body></html>"), "{html}");
        assert!(
            content_len(&headers).is_none_or(|len| len == html.len()),
            "declared length must match the shimmed body: {headers:?}"
        );
        assert!(headers.get("etag").is_none(), "{headers:?}");
        assert!(headers.get("last-modified").is_none(), "{headers:?}");
    }

    /// A shared-domain CSP gains exactly the shim's hash on its effective
    /// script directive and nothing else changes.
    #[tokio::test]
    async fn shared_csp_gains_the_shim_hash() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        set_plan(&fix.pool, "pro").await;
        let state = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        );

        let (status, headers, body) = outer_get(&state, "shop.outer.test", "/look-csp").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.matches("<script>").count(), 1, "{body}");
        let hash = crate::cookies::shim_csp_hash();
        assert_eq!(
            headers
                .get("content-security-policy")
                .and_then(|v| v.to_str().ok()),
            Some(format!("script-src 'self' '{hash}'").as_str()),
        );
    }

    /// Custom domains are their own sites: no shim, no `Set-Cookie` rewrite,
    /// tossed cookies forwarded as-is — while the sibling shared-domain host
    /// isolates the same upstream bytes.
    #[tokio::test]
    async fn custom_domains_skip_cookie_isolation() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        set_plan(&fix.pool, "pro").await;
        sqlx::query(
            "INSERT INTO app_domain (hostname, app_id, cf_custom_hostname_id, status, created_at) \
             VALUES ('shop.example.com', 'app-shop', 'cf-1', 'active', 0)",
        )
        .execute(&fix.pool)
        .await
        .unwrap();
        let state = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        );

        // The custom host: everything upstream sent arrives byte-identical.
        let req = Request::builder()
            .uri("/cookie-set")
            .header("host", "shop.example.com")
            .header("cookie", "tossed=1; sid=abc; __Host-outer_sid=s")
            .body(Body::empty())
            .unwrap();
        let (status, headers, body) =
            body_text(router(state.clone()).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            !body.contains("<script>"),
            "no shim on custom hosts: {body}"
        );
        let set_cookies: Vec<_> = headers
            .get_all("set-cookie")
            .iter()
            .map(|value| value.to_str().unwrap().to_string())
            .collect();
        assert_eq!(
            set_cookies,
            [
                "sid=abc; Domain=outer.test; Path=/app; HttpOnly; SameSite=Lax",
                "__Host-x=1; Path=/; Secure",
            ],
        );
        // And the app's request view on the custom host: every pair
        // forwards, tossed or platform-named, exactly as sent.
        let req = Request::builder()
            .uri("/echo")
            .header("host", "shop.example.com")
            .header("cookie", "tossed=1; sid=abc; __Host-outer_sid=s")
            .body(Body::empty())
            .unwrap();
        let (status, _, body) = body_text(router(state.clone()).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            echo(&body)["headers"]["cookie"],
            "tossed=1; sid=abc; __Host-outer_sid=s"
        );

        // The same upstream bytes on the shared-domain host: host-locked,
        // shimmed, and tossed cookies mapped away.
        let (status, headers, body) = outer_get(&state, "shop.outer.test", "/cookie-set").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.matches("<script>").count(), 1, "{body}");
        let set_cookies: Vec<_> = headers
            .get_all("set-cookie")
            .iter()
            .map(|value| value.to_str().unwrap().to_string())
            .collect();
        assert_eq!(
            set_cookies,
            [
                "__Host-o.sid=abc; Path=/; Secure; HttpOnly; SameSite=Lax",
                "__Host-x=1; Path=/; Secure",
            ],
        );
    }

    /// The round trip: the app sets `sid`, the browser stores it host-locked,
    /// and the next request delivers `sid` back to the app — while a tossed
    /// `Domain` cookie from a sibling app never arrives.
    #[tokio::test]
    async fn shared_cookie_round_trip_survives_prefixing() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        set_plan(&fix.pool, "pro").await;
        let state = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        );

        // App B's server view of a request carrying its own host-locked
        // cookie plus a cookie tossed by sibling app A: only its own maps
        // back, exactly under the name it set.
        let req = Request::builder()
            .uri("/echo")
            .header("host", "shop.outer.test")
            .header("cookie", "__Host-o.sid=abc; sid=tossed-by-a")
            .body(Body::empty())
            .unwrap();
        let (status, _, body) = body_text(router(state).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(echo(&body)["headers"]["cookie"], "sid=abc");
    }

    async fn outer_get(
        state: &ProxyState,
        host: &str,
        uri: &str,
    ) -> (StatusCode, HeaderMap, String) {
        let req = Request::builder()
            .uri(uri)
            .header("host", host)
            .body(Body::empty())
            .unwrap();
        body_text(router(state.clone()).oneshot(req).await.unwrap()).await
    }

    async fn outer_post(
        state: &ProxyState,
        host: &str,
        uri: &str,
        form: &str,
    ) -> (StatusCode, HeaderMap, String) {
        let req = Request::builder()
            .method("POST")
            .uri(uri)
            .header("host", host)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(form.to_string()))
            .unwrap();
        body_text(router(state.clone()).oneshot(req).await.unwrap()).await
    }

    /// A held app serves the 503 review page without waking its fleet, a
    /// suspended app the 451 page, and an admin restore (`ok`) clears both:
    /// the very next request forwards again.
    #[tokio::test]
    async fn held_and_suspended_pages_are_served_and_restore_clears_them() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        let state = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        );
        sqlx::query("UPDATE app SET moderation_state = 'held' WHERE id = 'app-shop'")
            .execute(&fix.pool)
            .await
            .unwrap();
        let (status, headers, body) = outer_get(&state, "shop.outer.test", "/nominated").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(body.contains("being reviewed"), "{body}");
        assert_eq!(
            headers.get("x-robots-tag").and_then(|v| v.to_str().ok()),
            Some("noindex, nofollow")
        );
        assert_eq!(
            fleet.hits.load(Ordering::SeqCst),
            0,
            "a held app never wakes its fleet"
        );
        sqlx::query("UPDATE app SET moderation_state = 'suspended' WHERE id = 'app-shop'")
            .execute(&fix.pool)
            .await
            .unwrap();
        let (status, _, body) = outer_get(&state, "shop.outer.test", "/nominated").await;
        assert_eq!(status, StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS);
        assert!(body.contains("suspended"), "{body}");
        assert_eq!(fleet.hits.load(Ordering::SeqCst), 0);
        // The admin restore flips the row back to `ok`; the proxy forwards
        // the very next request with no restart.
        sqlx::query("UPDATE app SET moderation_state = 'ok' WHERE id = 'app-shop'")
            .execute(&fix.pool)
            .await
            .unwrap();
        let (status, _, _) = outer_get(&state, "shop.outer.test", "/some/page").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(fleet.hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn paused_page_names_the_reason() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        let state = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        );
        sqlx::query("UPDATE app SET paused_reason = 'over quota' WHERE id = 'app-shop'")
            .execute(&fix.pool)
            .await
            .unwrap();
        let (status, _, body) = outer_get(&state, "shop.outer.test", "/nominated").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(body.contains("over quota"), "{body}");
        assert_eq!(fleet.hits.load(Ordering::SeqCst), 0);
    }

    /// A downgrade-stopped app and a ban-stopped app both answer the plain,
    /// `no-store` stopped page on every host kind and never wake the fleet;
    /// the proxy-owned report page still lands.
    #[tokio::test]
    async fn stopped_pages_serve_every_host_without_waking_and_reports_still_land() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        let state = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        );
        // A plan stop carries the downgrade stamp; a preview fleet and an
        // active custom domain are set up to prove every host kind reaches
        // the same gate.
        sqlx::query(
            "UPDATE app SET desired_state = 'stopped', downgraded_stopped_at = 1, \
             preview_sha = ?1, preview_updated_at = 1, preview_port = ?2, \
             preview_internal_port = ?3 WHERE id = 'app-shop'",
        )
        .bind("b".repeat(40))
        .bind(i64::from(fleet.addr.port()) + 2)
        .bind(i64::from(fleet.addr.port()) + 3)
        .execute(&fix.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO app_domain (hostname, app_id, cf_custom_hostname_id, status, created_at) \
             VALUES ('shop.example.com', 'app-shop', 'cf-1', 'active', 0)",
        )
        .execute(&fix.pool)
        .await
        .unwrap();
        let plan_text = "This app is stopped because its owner's plan covers fewer apps. \
                         The owner can reactivate it from outer.now.";
        for host in [
            "shop.outer.test",
            "shop--preview.outer.test",
            "shop.example.com",
        ] {
            let (status, headers, body) = outer_get(&state, host, "/nominated").await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{host}");
            assert_eq!(
                headers.get("cache-control").and_then(|v| v.to_str().ok()),
                Some("no-store"),
                "{host}"
            );
            assert_eq!(
                headers.get("content-type").and_then(|v| v.to_str().ok()),
                Some("text/plain; charset=utf-8"),
                "{host}"
            );
            assert_eq!(body, plan_text, "{host}");
        }
        assert_eq!(
            fleet.hits.load(Ordering::SeqCst),
            0,
            "a stopped app never wakes its fleet"
        );
        // The abuse report form still answers on a stopped app.
        let (status, _, body) = outer_get(&state, "shop.outer.test", "/.outer/report").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("Report this app"), "{body}");
        assert_eq!(fleet.hits.load(Ordering::SeqCst), 0);
        // A ban stop (no downgrade stamp) says only that the app is
        // unavailable.
        sqlx::query("UPDATE app SET downgraded_stopped_at = NULL WHERE id = 'app-shop'")
            .execute(&fix.pool)
            .await
            .unwrap();
        let (status, headers, body) = outer_get(&state, "shop.outer.test", "/nominated").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            headers.get("cache-control").and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        assert_eq!(body, "This app is unavailable.");
        assert_eq!(fleet.hits.load(Ordering::SeqCst), 0);
    }

    /// `/.outer/report` serves its form, records `report` rows the admin
    /// queue reads, and rate-limits per client IP. The prefix never reaches
    /// the fleet.
    #[tokio::test]
    async fn report_creates_queue_row_and_rate_limits() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        let state = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        );
        let (status, _, body) = outer_get(&state, "shop.outer.test", "/.outer/report").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("Report this app"), "{body}");
        let (status, _, body) = outer_post(
            &state,
            "shop.outer.test",
            "/.outer/report",
            "reason=phishing&details=fake+login+page",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.contains("report received"), "{body}");
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT stage, verdict FROM moderation_check WHERE app_id = 'app-shop'")
                .fetch_all(&fix.pool)
                .await
                .unwrap();
        assert_eq!(rows, [("report".to_string(), "flag".to_string())]);
        // Unknown reasons are refused with the form to fix.
        let (status, _, _) = outer_post(
            &state,
            "shop.outer.test",
            "/.outer/report",
            "reason=hate&details=x",
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        // Five reports an hour per client: the sixth is refused with a
        // `retry-after`, and records nothing.
        for _ in 0..4 {
            let (status, _, _) = outer_post(
                &state,
                "shop.outer.test",
                "/.outer/report",
                "reason=spam&details=junk",
            )
            .await;
            assert_eq!(status, StatusCode::OK);
        }
        let (status, headers, _) = outer_post(
            &state,
            "shop.outer.test",
            "/.outer/report",
            "reason=spam&details=junk",
        )
        .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert!(headers.contains_key("retry-after"));
        let (count,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM moderation_check WHERE app_id = 'app-shop'")
                .fetch_one(&fix.pool)
                .await
                .unwrap();
        assert_eq!(count, 5, "the refused report records nothing");
        assert_eq!(
            fleet.hits.load(Ordering::SeqCst),
            0,
            "reports never reach the fleet"
        );
    }

    /// A live hosted app's abuse report is Outer's, before the edge forward:
    /// both reserved prefixes serve the form, a valid submit queues for the
    /// app, and the edge is never dialed. Noite's own reserved page
    /// (`/.outer/access`) still forwards.
    #[tokio::test]
    async fn hosted_report_is_product_owned_but_noite_pages_still_forward() {
        let fix = fixture().await;
        insert_noite_app(&fix.pool, "app-shop", "shop", "h-1", 9715).await;
        let edge = start_fake_edge().await;
        let state = edge_state(
            fix.pool.clone(),
            fix._dir.path(),
            Some(format!("http://{}", edge.addr)),
            false,
            Duration::from_secs(5),
        );
        for path in ["/.outer/report", "/_outer/report"] {
            let (status, _, body) = outer_get(&state, "shop.outer.test", path).await;
            assert_eq!(status, StatusCode::OK, "{path}");
            assert!(body.contains("Report this app"), "{path}: {body}");
        }
        assert_eq!(
            edge.hits.load(Ordering::SeqCst),
            0,
            "the report form never reaches the edge"
        );
        let (status, _, body) = outer_post(
            &state,
            "shop.outer.test",
            "/.outer/report",
            "reason=phishing&details=fake+login+page",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.contains("report received"), "{body}");
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT stage, verdict FROM moderation_check WHERE app_id = 'app-shop'")
                .fetch_all(&fix.pool)
                .await
                .unwrap();
        assert_eq!(rows, [("report".to_string(), "flag".to_string())]);
        assert_eq!(
            edge.hits.load(Ordering::SeqCst),
            0,
            "the report submit never reaches the edge"
        );

        // The rest of the reserved prefix is Noite-owned on a hosted host.
        let req = edge_request(
            "GET",
            "http://shop.outer.test/.outer/access",
            "shop.outer.test",
            &[],
            Vec::new(),
            "198.51.100.7:5555",
        );
        let (status, _, text) = body_text(handle(state, req).await).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(echo(&text)["path"], "/.outer/access");
        assert_eq!(edge.hits.load(Ordering::SeqCst), 1);
    }
    const BEACON_UA: &str =
        "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/120 Safari/537.36";

    fn beacon_post(host: &str, body: serde_json::Value) -> Request {
        Request::builder()
            .method("POST")
            .uri("/_outer/b")
            .header("host", host)
            .header("sec-fetch-site", "same-origin")
            .header("content-type", "application/json")
            .header("user-agent", BEACON_UA)
            .body(Body::from(serde_json::to_string(&body).unwrap()))
            .unwrap()
    }

    fn telemetry_nav(host: &str, path: &str) -> Request {
        Request::builder()
            .uri(path)
            .header("host", host)
            .header("accept", "text/html,application/xhtml+xml")
            .body(Body::empty())
            .unwrap()
    }

    /// The script serves on every app host, immutable and long-lived, with
    /// the sender and the SPA hooks inline. Any `v` value answers.
    #[tokio::test]
    async fn telemetry_script_served_with_long_cache() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        let state = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        );
        for uri in ["/_outer/c.js?v=deadbeef", "/_outer/c.js"] {
            let req = Request::builder()
                .uri(uri)
                .header("host", "shop.outer.test")
                .body(Body::empty())
                .unwrap();
            let (status, headers, body) =
                body_text(router(state.clone()).oneshot(req).await.unwrap()).await;
            assert_eq!(status, StatusCode::OK, "{uri}");
            assert_eq!(
                headers.get("content-type").and_then(|v| v.to_str().ok()),
                Some("application/javascript; charset=utf-8")
            );
            assert_eq!(
                headers.get("cache-control").and_then(|v| v.to_str().ok()),
                Some("public, max-age=31536000, immutable")
            );
            assert!(body.contains("sendBeacon"), "{uri}");
            assert!(body.contains("pushState"), "{uri}");
            assert!(body.contains("/_outer/b"), "{uri}");
            assert!(body.len() < 3 * 1024, "minified and tiny: {}", body.len());
        }
        assert_eq!(
            fleet.hits.load(Ordering::SeqCst),
            0,
            "the script never reaches the fleet"
        );
    }

    /// Other methods on the telemetry suffixes are 405, not 404.
    #[tokio::test]
    async fn telemetry_wrong_methods_rejected() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        let state = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        );
        let req = Request::builder()
            .method("POST")
            .uri("/_outer/c.js")
            .header("host", "shop.outer.test")
            .body(Body::empty())
            .unwrap();
        let (status, _, _) = body_text(router(state.clone()).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
        let req = Request::builder()
            .uri("/_outer/b")
            .header("host", "shop.outer.test")
            .body(Body::empty())
            .unwrap();
        let (status, _, _) = body_text(router(state).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    }

    /// Shared hosts inject the tag into navigations (shim stays first) and
    /// skip it entirely once the app opts out.
    #[tokio::test]
    async fn telemetry_injects_on_shared_host_and_skips_when_opted_out() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        set_plan(&fix.pool, "pro").await;
        let state = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        );
        let tag = String::from_utf8(c_js_tag().to_vec()).unwrap();
        let (status, _, body) = body_text(
            router(state.clone())
                .oneshot(telemetry_nav("shop.outer.test", "/look-html"))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains(&tag), "{body}");
        assert!(body.contains("defer"), "{body}");
        assert_eq!(body.matches("<script>").count(), 1, "the shim: {body}");
        assert!(body.contains("__Host-o."), "shim still first: {body}");
        sqlx::query("UPDATE app SET browser_telemetry = 0 WHERE id = 'app-shop'")
            .execute(&fix.pool)
            .await
            .unwrap();
        let (status, _, body) = body_text(
            router(state)
                .oneshot(telemetry_nav("shop.outer.test", "/look-html"))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(!body.contains("/_outer/c.js"), "{body}");
    }

    /// Custom hosts inject the tag too, while cookies and headers pass
    /// through untouched: no rewrite, no shim, no badge changes.
    #[tokio::test]
    async fn telemetry_injects_on_custom_host_untouched_headers() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        set_plan(&fix.pool, "pro").await;
        sqlx::query(
            "INSERT INTO app_domain (hostname, app_id, cf_custom_hostname_id, status, created_at) \
             VALUES ('shop.example.com', 'app-shop', 'cf-1', 'active', 0)",
        )
        .execute(&fix.pool)
        .await
        .unwrap();
        let state = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        );
        let (status, headers, body) = body_text(
            router(state)
                .oneshot(telemetry_nav("shop.example.com", "/cookie-set"))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("/_outer/c.js?v="), "{body}");
        assert!(
            !body.contains("__Host-o."),
            "no shim on custom hosts: {body}"
        );
        let set_cookies: Vec<_> = headers
            .get_all("set-cookie")
            .iter()
            .map(|value| value.to_str().unwrap().to_string())
            .collect();
        assert_eq!(
            set_cookies,
            [
                "sid=abc; Domain=outer.test; Path=/app; HttpOnly; SameSite=Lax",
                "__Host-x=1; Path=/; Secure",
            ],
            "cookies pass through byte-identical"
        );
    }

    /// A telemetry-injected response gains `'self'` on the winning script
    /// directive only when nothing there already allows an external script.
    #[tokio::test]
    async fn telemetry_csp_adds_self_only_when_missing() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        set_plan(&fix.pool, "pro").await;
        sqlx::query(
            "INSERT INTO app_domain (hostname, app_id, cf_custom_hostname_id, status, created_at) \
             VALUES ('shop.example.com', 'app-shop', 'cf-1', 'active', 0)",
        )
        .execute(&fix.pool)
        .await
        .unwrap();
        let state = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        );
        let (_, headers, _) = body_text(
            router(state.clone())
                .oneshot(telemetry_nav("shop.example.com", "/telemetry-csp"))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(
            headers
                .get("content-security-policy")
                .and_then(|v| v.to_str().ok()),
            Some("default-src 'none'; script-src 'self'"),
        );
        let (_, headers, _) = body_text(
            router(state)
                .oneshot(telemetry_nav("shop.example.com", "/look-csp"))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(
            headers
                .get("content-security-policy")
                .and_then(|v| v.to_str().ok()),
            Some("script-src 'self'"),
            "a policy that already covers an external script stays untouched",
        );
    }

    /// Oversize bodies and foreign origins never reach the recorder.
    #[tokio::test]
    async fn beacon_rejects_oversize_and_foreign_origin() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        let state = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        );
        let big =
            serde_json::json!({"type": "error", "message": "x".repeat(17 * 1024), "path": "/"});
        let (status, _, _) = body_text(
            router(state.clone())
                .oneshot(beacon_post("shop.outer.test", big))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        let req = Request::builder()
            .method("POST")
            .uri("/_outer/b")
            .header("host", "shop.outer.test")
            .header("origin", "https://evil.test")
            .header("content-type", "application/json")
            .header("user-agent", BEACON_UA)
            .body(Body::from(r#"{"type":"error","message":"x","path":"/"}"#))
            .unwrap();
        let (status, _, _) = body_text(router(state).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (count,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM error_issue WHERE app_id = 'app-shop'")
                .fetch_one(&fix.pool)
                .await
                .unwrap();
        assert_eq!(count, 0, "refused beacons record nothing");
    }

    /// A gated app's beacon needs the unlock cookie, like every other
    /// proxied request; unlocked, the error lands with `source = 'browser'`.
    #[tokio::test]
    async fn beacon_gated_app_needs_unlock() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        lock_app(&fix.pool, "app-shop", "pin", "1234").await;
        let state = gate_state(fix.pool.clone(), fix._dir.path());
        let event = serde_json::json!({
            "type": "error",
            "message": "TypeError: undefined is not a function at https://shop.outer.test/app.js?x=1#frag",
            "stack": "at https://shop.outer.test/app.js?x=1:10:5",
            "path": "/",
        });
        let (status, _, _) = body_text(
            router(state.clone())
                .oneshot(beacon_post("shop.outer.test", event.clone()))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let key = crate::access::AccessKey::test_key();
        let cookie = crate::access::mint_cookie(
            &key,
            "app-shop",
            1,
            crate::apps::now_ms(),
            "shop.outer.test",
        );
        let mut req = beacon_post("shop.outer.test", event);
        req.headers_mut().insert(
            "cookie",
            format!("__Host-outer-access={cookie}").parse().unwrap(),
        );
        let (status, _, _) = body_text(router(state).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let row: (String, String, Option<String>) = sqlx::query_as(
            "SELECT source, message, frame FROM error_issue WHERE app_id = 'app-shop'",
        )
        .fetch_one(&fix.pool)
        .await
        .unwrap();
        assert_eq!(row.0, "browser", "browser source");
        assert!(!row.1.contains("?x=1"), "query scrubbed: {}", row.1);
        assert!(!row.1.contains("#frag"), "fragment scrubbed: {}", row.1);
        assert!(
            row.2
                .as_deref()
                .is_some_and(|frame| !frame.contains("?x=1")),
            "stack scrubbed: {:?}",
            row.2
        );
    }

    /// Bots and opted-out apps get 204 without recording anything.
    #[tokio::test]
    async fn beacon_bot_and_opt_out_dropped() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        let state = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        );
        let mut bot = beacon_post(
            "shop.outer.test",
            serde_json::json!({"type": "error", "message": "bot noise", "path": "/"}),
        );
        bot.headers_mut()
            .insert("user-agent", "curl/8.0".parse().unwrap());
        let (status, _, _) = body_text(router(state.clone()).oneshot(bot).await.unwrap()).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        sqlx::query("UPDATE app SET browser_telemetry = 0 WHERE id = 'app-shop'")
            .execute(&fix.pool)
            .await
            .unwrap();
        let (status, _, _) = body_text(
            router(state)
                .oneshot(beacon_post(
                    "shop.outer.test",
                    serde_json::json!({"type": "error", "message": "opted out", "path": "/"}),
                ))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (count,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM error_issue WHERE app_id = 'app-shop'")
                .fetch_one(&fix.pool)
                .await
                .unwrap();
        assert_eq!(count, 0, "dropped beacons record nothing");
    }

    /// A beaconed SPA navigation lands in `traffic_day` through the same
    /// in-memory path as a proxied document navigation.
    #[tokio::test]
    async fn beacon_pageview_lands_in_traffic_day() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        let state = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        );
        let (status, _, _) = body_text(
            router(state.clone())
                .oneshot(beacon_post(
                    "shop.outer.test",
                    serde_json::json!({
                        "type": "pageview",
                        "path": "/pricing",
                        "referrer": "https://search.example/r",
                    }),
                ))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        state.metrics.flush(&fix.pool).await.unwrap();
        let day = crate::apps::now_ms().div_euclid(86_400_000);
        let (pageviews,): (i64,) = sqlx::query_as(
            "SELECT pageviews FROM traffic_day WHERE app_id = 'app-shop' AND day = ?1 AND dim = 'page' AND key = '/pricing'",
        )
        .bind(day)
        .fetch_one(&fix.pool)
        .await
        .unwrap();
        assert_eq!(pageviews, 1);
        let (ref_pages,): (i64,) = sqlx::query_as(
            "SELECT pageviews FROM traffic_day WHERE app_id = 'app-shop' AND day = ?1 AND dim = 'referrer' AND key = 'search.example'",
        )
        .bind(day)
        .fetch_one(&fix.pool)
        .await
        .unwrap();
        assert_eq!(ref_pages, 1);
    }

    /// Past 600 events per hour from one client the beacon answers 429 with
    /// a retry hint, and records nothing more.
    #[tokio::test]
    async fn beacon_rate_limit_trips() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        let state = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        );
        for _ in 0..600 {
            let (status, _, _) = body_text(
                router(state.clone())
                    .oneshot(beacon_post(
                        "shop.outer.test",
                        serde_json::json!({"type": "pageview", "path": "/"}),
                    ))
                    .await
                    .unwrap(),
            )
            .await;
            assert_eq!(status, StatusCode::NO_CONTENT);
        }
        let (status, headers, _) = body_text(
            router(state)
                .oneshot(beacon_post(
                    "shop.outer.test",
                    serde_json::json!({"type": "pageview", "path": "/"}),
                ))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert!(headers.contains_key("retry-after"));
    }

    #[test]
    fn beacon_origin_matching_ignores_scheme_case_port_and_path() {
        assert!(origin_host_matches(
            "https://shop.outer.test",
            "shop.outer.test"
        ));
        assert!(origin_host_matches(
            "http://SHOP.outer.test:8443/app",
            "shop.outer.test"
        ));
        assert!(!origin_host_matches("https://evil.test", "shop.outer.test"));
        assert!(!origin_host_matches(
            "https://shop.outer.test.evil.test",
            "shop.outer.test"
        ));
        assert!(!origin_host_matches("", "shop.outer.test"));
    }

    #[test]
    fn beacon_scrub_strips_query_and_fragment_from_url_tokens() {
        let scrubbed = scrub_url_query("TypeError x at https://a.test/app.js?k=1#frag plain?x=1");
        assert_eq!(scrubbed, "TypeError x at https://a.test/app.js plain?x=1");
        // Path-only tokens scrub too: query and fragment never persist.
        assert_eq!(
            scrub_url_query("at /app.js:10:5?k=1 and /img.png#frag ok"),
            "at /app.js:10:5 and /img.png ok"
        );
    }

    #[test]
    fn beacon_csp_policy_wins_and_loosens_nothing() {
        assert_eq!(
            allow_self_in_policy("default-src 'none'"),
            "default-src 'none'; script-src 'self'"
        );
        assert_eq!(
            allow_self_in_policy("script-src 'self'; style-src 'none'"),
            "script-src 'self'; style-src 'none'"
        );
        assert_eq!(
            allow_self_in_policy("script-src-elem 'nonce-abc'; script-src 'self'"),
            "script-src-elem 'nonce-abc'; script-src 'self'"
        );
        assert_eq!(
            allow_self_in_policy("style-src 'none'"),
            "style-src 'none'; script-src 'self'"
        );
        assert_eq!(allow_self_in_policy("script-src *"), "script-src *");
        // `'unsafe-inline'` alone never covers an external script: the tag
        // still needs `'self'`.
        assert_eq!(
            allow_self_in_policy("script-src 'unsafe-inline'"),
            "script-src 'unsafe-inline' 'self'"
        );
    }

    /// `strict-dynamic` fails the tag closed: the page passes through
    /// byte-identical and the policy is untouched.
    #[tokio::test]
    async fn telemetry_csp_strict_dynamic_skips_tag() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        set_plan(&fix.pool, "pro").await;
        sqlx::query(
            "INSERT INTO app_domain (hostname, app_id, cf_custom_hostname_id, status, created_at) \
             VALUES ('shop.example.com', 'app-shop', 'cf-1', 'active', 0)",
        )
        .execute(&fix.pool)
        .await
        .unwrap();
        let state = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        );
        let (_, headers, body) = body_text(
            router(state)
                .oneshot(telemetry_nav("shop.example.com", "/telemetry-strict"))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(body, "<html><head></head><body>strict</body></html>");
        assert_eq!(
            headers
                .get("content-security-policy")
                .and_then(|v| v.to_str().ok()),
            Some("script-src 'self' 'strict-dynamic'"),
        );
    }

    /// A non-UTF-8 policy is left byte-alone: no tag, no rewrite, the
    /// header passes through exactly as upstream sent it.
    #[tokio::test]
    async fn telemetry_csp_non_utf8_skips_tag_and_keeps_header() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        set_plan(&fix.pool, "pro").await;
        sqlx::query(
            "INSERT INTO app_domain (hostname, app_id, cf_custom_hostname_id, status, created_at) \
             VALUES ('shop.example.com', 'app-shop', 'cf-1', 'active', 0)",
        )
        .execute(&fix.pool)
        .await
        .unwrap();
        let state = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        );
        let (_, headers, body) = body_text(
            router(state)
                .oneshot(telemetry_nav("shop.example.com", "/telemetry-bin-csp"))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(body, "<html><head></head><body>bin</body></html>");
        assert_eq!(
            headers
                .get("content-security-policy")
                .map(|v| v.as_bytes().to_vec()),
            Some(b"script-src \xff".to_vec()),
        );
    }

    /// Dropped beacons burn no budget: bot, opted-out and gated beacons
    /// leave the rate-limit tables unchanged.
    #[tokio::test]
    async fn beacon_drops_burn_no_rate_budget() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        let state = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        );
        let event = serde_json::json!({"type": "error", "message": "x", "path": "/"});
        // Bot UA: dropped before any budget.
        let mut bot = beacon_post("shop.outer.test", event.clone());
        bot.headers_mut()
            .insert("user-agent", "curl/8.0".parse().unwrap());
        let (status, _, _) = body_text(router(state.clone()).oneshot(bot).await.unwrap()).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        // Opted-out app: dropped before any budget.
        sqlx::query("UPDATE app SET browser_telemetry = 0 WHERE id = 'app-shop'")
            .execute(&fix.pool)
            .await
            .unwrap();
        let (status, _, _) = body_text(
            router(state.clone())
                .oneshot(beacon_post("shop.outer.test", event.clone()))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        // Gated app without the unlock cookie: refused before any budget.
        sqlx::query(
            "UPDATE app SET browser_telemetry = 1, access_mode = 'pin' WHERE id = 'app-shop'",
        )
        .execute(&fix.pool)
        .await
        .unwrap();
        let (status, _, _) = body_text(
            router(state)
                .oneshot(beacon_post("shop.outer.test", event))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM rate_limit_events")
            .fetch_one(&fix.pool)
            .await
            .unwrap();
        assert_eq!(count, 0, "dropped beacons record no budget");
    }

    struct FakeEdge {
        addr: SocketAddr,
        hits: Arc<AtomicUsize>,
    }

    /// Fake Noite edge: reads the whole body (bounded generously), echoes
    /// method/path/query/headers/size as JSON.
    async fn start_fake_edge() -> FakeEdge {
        let hits = Arc::new(AtomicUsize::new(0));
        let counted = hits.clone();
        let app = Router::new().fallback(move |req: Request| {
            let counted = counted.clone();
            async move {
                counted.fetch_add(1, Ordering::SeqCst);
                let (parts, body) = req.into_parts();
                let bytes = to_bytes(body, 128 * 1024 * 1024).await.unwrap();
                let headers: serde_json::Map<String, serde_json::Value> = parts
                    .headers
                    .iter()
                    .map(|(name, value)| {
                        (
                            name.to_string(),
                            serde_json::json!(value.to_str().unwrap_or("")),
                        )
                    })
                    .collect();
                let payload = serde_json::json!({
                    "method": parts.method.to_string(),
                    "path": parts.uri.path(),
                    "query": parts.uri.query().unwrap_or(""),
                    "headers": headers,
                    "body_len": bytes.len(),
                    "body": String::from_utf8_lossy(&bytes),
                });
                Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "application/json")
                    .body(Body::from(payload.to_string()))
                    .unwrap()
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        FakeEdge { addr, hits }
    }

    async fn insert_noite_app(
        pool: &sqlx::SqlitePool,
        id: &str,
        slug: &str,
        project: &str,
        port: u16,
    ) {
        insert_app(pool, id, slug, port, "public").await;
        sqlx::query("UPDATE app SET platform = 'noite', noite_project_id = ? WHERE id = ?")
            .bind(project)
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
    }

    fn edge_state(
        pool: sqlx::SqlitePool,
        dir: &std::path::Path,
        edge: Option<String>,
        behind_tunnel: bool,
        timeout: Duration,
    ) -> ProxyState {
        let ready = edge.as_ref().map(|edge| {
            // Unit tests do not run Noite: record the proof the live probe
            // would have produced for this exact origin.
            crate::platform::ingress::EdgeIngress::attested_for_tests(
                edge.trim_start_matches("http://"),
                unsafe { libc::geteuid() },
            )
        });
        let client = edge
            .as_deref()
            .and_then(|edge| crate::platform::edge_client::EdgeHttpClient::new(edge).ok());
        ProxyState::new(
            pool,
            manager(dir),
            "outer.test".to_string(),
            behind_tunnel,
            MetricsAgg::new(),
        )
        .with_noite_edge(edge)
        .with_edge_client(client)
        .with_edge_ready(ready)
        .with_edge_headers_timeout(timeout)
    }

    fn edge_request(
        method: &str,
        uri: &str,
        host: &str,
        headers: &[(&str, &str)],
        body: Vec<u8>,
        peer: &str,
    ) -> Request {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", host);
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        let mut req = builder.body(Body::from(body)).unwrap();
        req.extensions_mut()
            .insert(ConnectInfo::<SocketAddr>(peer.parse().unwrap()));
        req
    }

    #[tokio::test]
    async fn noite_edge_forward_preserves_host_overwrites_client_ip_and_streams() {
        let fix = fixture().await;
        insert_noite_app(&fix.pool, "app-shop", "shop", "h-1", 9701).await;
        let edge = start_fake_edge().await;
        let state = edge_state(
            fix.pool.clone(),
            fix._dir.path(),
            Some(format!("http://{}", edge.addr)),
            true,
            Duration::from_secs(5),
        );
        let payload = vec![b'x'; 512 * 1024];
        let req = edge_request(
            "POST",
            "http://shop.outer.test/upload?q=1",
            "shop.outer.test",
            &[
                ("cf-connecting-ip", "6.6.6.6"),
                ("x-forwarded-for", "7.7.7.7"),
                ("x-real-ip", "8.8.8.8"),
                ("cookie", "session=app; __Host-outer-access=v1"),
                (LOOK_HEADER, "console-token"),
            ],
            payload.clone(),
            "198.51.100.7:5555",
        );
        let res = handle(state, req).await;
        let (status, _, text) = body_text(res).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let echo = echo(&text);
        assert_eq!(echo["method"], "POST");
        assert_eq!(echo["path"], "/upload");
        assert_eq!(echo["query"], "q=1");
        assert_eq!(echo["headers"]["host"], "shop.outer.test");
        assert_eq!(
            echo["headers"]["cf-connecting-ip"], "6.6.6.6",
            "the attested header is forwarded, the inbound spoof dropped"
        );
        assert_eq!(echo["headers"]["x-forwarded-for"], "6.6.6.6");
        assert!(
            echo["headers"].get("x-real-ip").is_none(),
            "no foreign forwarding header survives"
        );
        assert!(
            echo["headers"].get(LOOK_HEADER).is_none(),
            "the console token never reaches the edge"
        );
        assert_eq!(
            echo["headers"]["cookie"], "session=app; __Host-outer-access=v1",
            "both the app jar and the reserved gate cookie reach the edge"
        );
        assert_eq!(echo["body_len"], 512 * 1024, "the body streams through");
        assert_eq!(edge.hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn localhost_and_uppercase_edge_authorities_forward() {
        let fix = fixture().await;
        insert_noite_app(&fix.pool, "app-shop", "shop", "h-1", 9700).await;
        let edge = start_fake_edge().await;
        let port = edge.addr.port();
        for scheme in ["http", "HTTP"] {
            let state = edge_state(
                fix.pool.clone(),
                fix._dir.path(),
                Some(format!("{scheme}://localhost:{port}")),
                false,
                Duration::from_secs(2),
            );
            let req = edge_request(
                "GET",
                "http://shop.outer.test/",
                "shop.outer.test",
                &[],
                Vec::new(),
                "198.51.100.7:5555",
            );
            let (status, _, text) = body_text(handle(state, req).await).await;
            assert_eq!(status, StatusCode::OK, "{scheme}: {text}");
        }
        assert_eq!(edge.hits.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn noite_edge_forward_never_trusts_inbound_forwarding_headers() {
        let fix = fixture().await;
        insert_noite_app(&fix.pool, "app-shop", "shop", "h-1", 9702).await;
        let edge = start_fake_edge().await;
        let state = edge_state(
            fix.pool.clone(),
            fix._dir.path(),
            Some(format!("http://{}", edge.addr)),
            false,
            Duration::from_secs(5),
        );
        let req = edge_request(
            "GET",
            "http://shop.outer.test/",
            "shop.outer.test",
            &[
                ("cf-connecting-ip", "6.6.6.6"),
                ("x-forwarded-for", "7.7.7.7"),
            ],
            Vec::new(),
            "198.51.100.7:5555",
        );
        let (status, _, text) = body_text(handle(state, req).await).await;
        assert_eq!(status, StatusCode::OK);
        let echo = echo(&text);
        assert_eq!(echo["headers"]["cf-connecting-ip"], "198.51.100.7");
        assert_eq!(echo["headers"]["x-forwarded-for"], "198.51.100.7");
    }

    #[tokio::test]
    async fn noite_app_without_an_edge_fails_closed() {
        let fix = fixture().await;
        insert_noite_app(&fix.pool, "app-shop", "shop", "h-1", 9703).await;
        let state = edge_state(
            fix.pool.clone(),
            fix._dir.path(),
            None,
            false,
            Duration::from_secs(1),
        );
        let req = edge_request(
            "GET",
            "http://shop.outer.test/",
            "shop.outer.test",
            &[],
            Vec::new(),
            "198.51.100.7:5555",
        );
        let (status, _, text) = body_text(handle(state, req).await).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{text}");
    }

    #[tokio::test]
    async fn noite_forward_requires_a_live_ingress_proof() {
        let fix = fixture().await;
        insert_noite_app(&fix.pool, "app-shop", "shop", "h-1", 9709).await;
        let req = || {
            edge_request(
                "GET",
                "http://shop.outer.test/",
                "shop.outer.test",
                &[],
                Vec::new(),
                "198.51.100.7:5555",
            )
        };
        // No proof handle at all: a wired edge without attestation is a boot
        // bug and must not forward.
        let unarmed = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        )
        .with_noite_edge(Some("http://127.0.0.1:9701".to_string()));
        let (status, headers, text) = body_text(handle(unarmed, req()).await).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{text}");
        assert_eq!(
            headers.get("cache-control").and_then(|v| v.to_str().ok()),
            None,
            "the missing-handle refusal is a plain 503"
        );

        // A handle that has never seen a successful `/ready` probe cannot
        // vouch for the loopback guard either.
        let unprobed = crate::platform::ingress::EdgeIngress::new(
            crate::platform::ingress::EdgeIngressConfig {
                ready_url: "http://127.0.0.1:9/ready".to_string(),
                expected_bind: "127.0.0.1:9701".to_string(),
                trusted_uid: unsafe { libc::geteuid() },
                socket: None,
            },
        );
        let unproven = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        )
        .with_noite_edge(Some("http://127.0.0.1:9701".to_string()))
        .with_edge_ready(Some(unprobed));
        let (status, headers, text) = body_text(handle(unproven, req()).await).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{text}");
        assert_eq!(
            headers.get("cache-control").and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
    }

    #[tokio::test]
    async fn noite_edge_unreachable_and_header_timeout_are_bounded() {
        let fix = fixture().await;
        insert_noite_app(&fix.pool, "app-shop", "shop", "h-1", 9704).await;
        let unreachable = edge_state(
            fix.pool.clone(),
            fix._dir.path(),
            Some("http://127.0.0.1:1".to_string()),
            false,
            Duration::from_millis(500),
        );
        let req = edge_request(
            "GET",
            "http://shop.outer.test/",
            "shop.outer.test",
            &[],
            Vec::new(),
            "198.51.100.7:5555",
        );
        let (status, _, _) = body_text(handle(unreachable, req).await).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);

        // A peer that accepts and never answers is a 504 at the header
        // budget, never an unbounded wait.
        let hang = Router::new().fallback(|| async { std::future::pending::<Response>().await });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, hang).await.unwrap();
        });
        let timeout = edge_state(
            fix.pool.clone(),
            fix._dir.path(),
            Some(format!("http://{addr}")),
            false,
            Duration::from_millis(150),
        );
        let req = edge_request(
            "GET",
            "http://shop.outer.test/",
            "shop.outer.test",
            &[],
            Vec::new(),
            "198.51.100.7:5555",
        );
        let (status, _, _) = body_text(handle(timeout, req).await).await;
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
    }

    /// Start the real Unix connector in-process for the UDS transport tests.
    /// Tests are not root, so the accept path uses this uid instead of 0;
    /// production pins `allowed_peer_uid = 0` in the CLI.
    async fn start_connector(
        socket: &std::path::Path,
        upstream: SocketAddr,
    ) -> tokio::task::JoinHandle<()> {
        let config = crate::platform::edge_connector::ConnectorConfig {
            socket: socket.to_path_buf(),
            upstream,
            allowed_peer_uid: unsafe { libc::geteuid() },
            max_connections: crate::platform::edge_connector::MAX_CONNECTIONS,
        };
        let task = tokio::spawn(async move {
            let _ = crate::platform::edge_connector::serve(config).await;
        });
        for _ in 0..200 {
            if std::fs::symlink_metadata(socket).is_ok() {
                return task;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("edge connector never bound {}", socket.display());
    }

    fn uds_edge_state(
        pool: sqlx::SqlitePool,
        dir: &std::path::Path,
        edge: String,
        socket: std::path::PathBuf,
        behind_tunnel: bool,
    ) -> ProxyState {
        let ready = crate::platform::ingress::EdgeIngress::attested_for_tests(
            edge.trim_start_matches("http://"),
            unsafe { libc::geteuid() },
        );
        let expected = crate::platform::edge_client::parse_edge_origin(&edge)
            .expect("test edge origin")
            .addr;
        ProxyState::new(
            pool,
            manager(dir),
            "outer.test".to_string(),
            behind_tunnel,
            MetricsAgg::new(),
        )
        .with_noite_edge(Some(edge))
        .with_edge_ready(Some(ready))
        .with_edge_socket(Some(crate::platform::edge_client::EdgeSocket {
            path: socket,
            peer_uid: unsafe { libc::geteuid() },
            expected,
        }))
        .with_edge_headers_timeout(Duration::from_secs(5))
    }

    #[tokio::test]
    async fn noite_edge_socket_forwards_streams_and_attested_https_headers() {
        use std::os::unix::fs::PermissionsExt as _;
        let fix = fixture().await;
        insert_noite_app(&fix.pool, "app-shop", "shop", "h-1", 9711).await;
        let edge = start_fake_edge().await;
        let run_dir = fix._dir.path().join("edge-run");
        std::fs::create_dir(&run_dir).unwrap();
        std::fs::set_permissions(&run_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = run_dir.join("edge.sock");
        let connector = start_connector(&socket, edge.addr).await;
        let state = uds_edge_state(
            fix.pool.clone(),
            fix._dir.path(),
            format!("http://{}", edge.addr),
            socket,
            true,
        );
        let payload = vec![b'z'; 512 * 1024];
        let req = edge_request(
            "POST",
            "http://shop.outer.test/upload?q=2",
            "shop.outer.test",
            &[("x-forwarded-for", "7.7.7.7")],
            payload.clone(),
            "198.51.100.7:5555",
        );
        let (status, _, text) = body_text(handle(state, req).await).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let echo = echo(&text);
        assert_eq!(echo["headers"]["host"], "shop.outer.test");
        assert_eq!(
            echo["headers"]["x-forwarded-proto"], "https",
            "the tunnel scheme is what the connector carries"
        );
        assert_eq!(
            echo["headers"]["x-forwarded-for"], "198.51.100.7",
            "the connector changes no header; Outer still overwrites the spoof"
        );
        assert_eq!(echo["body_len"], 512 * 1024);
        assert_eq!(edge.hits.load(Ordering::SeqCst), 1);
        connector.abort();
    }

    #[tokio::test]
    async fn configured_edge_socket_never_retries_tcp() {
        let fix = fixture().await;
        insert_noite_app(&fix.pool, "app-shop", "shop", "h-1", 9712).await;
        let edge = start_fake_edge().await;
        // The proof is fresh and the TCP origin is live, but a configured
        // socket that cannot be dialed must still fail closed: no fallback.
        let state = uds_edge_state(
            fix.pool.clone(),
            fix._dir.path(),
            format!("http://{}", edge.addr),
            fix._dir.path().join("missing-connector.sock"),
            false,
        );
        let req = edge_request(
            "GET",
            "http://shop.outer.test/",
            "shop.outer.test",
            &[],
            Vec::new(),
            "198.51.100.7:5555",
        );
        let (status, _, _) = body_text(handle(state, req).await).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(
            edge.hits.load(Ordering::SeqCst),
            0,
            "the TCP edge origin is never dialed once the socket is configured"
        );
    }

    #[tokio::test]
    async fn wrong_target_edge_socket_fails_before_http_and_keeps_native_healthy() {
        use std::os::unix::fs::PermissionsExt as _;
        let fix = fixture().await;
        insert_noite_app(&fix.pool, "app-shop", "shop", "h-1", 9713).await;
        let fleet = start_fake_fleet().await;
        insert_app(
            &fix.pool,
            "app-native",
            "native",
            fleet.addr.port(),
            "public",
        )
        .await;
        let wrong = start_fake_edge().await;
        let run_dir = fix._dir.path().join("edge-wrong-target");
        std::fs::create_dir(&run_dir).unwrap();
        std::fs::set_permissions(&run_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = run_dir.join("edge.sock");
        let connector = start_connector(&socket, wrong.addr).await;
        let expected: SocketAddr = "127.0.0.1:9".parse().unwrap();

        // Readiness: the connector is configured for B while Outer expects A,
        // so the bind handshake fails before `/ready` is even fetched.
        let ingress = crate::platform::ingress::EdgeIngress::new(
            crate::platform::ingress::EdgeIngressConfig {
                ready_url: "http://127.0.0.1:9/ready".to_string(),
                expected_bind: "127.0.0.1:9".to_string(),
                trusted_uid: unsafe { libc::geteuid() },
                socket: Some(crate::platform::edge_client::EdgeSocket {
                    path: socket.clone(),
                    peer_uid: unsafe { libc::geteuid() },
                    expected,
                }),
            },
        );
        let err = ingress
            .fetch_without_authority_gate()
            .await
            .expect_err("wrong target must not attest");
        assert!(err.contains("different endpoint"), "{err}");
        assert!(ingress.is_ready().is_err());

        let state = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        )
        .with_noite_edge(Some("http://127.0.0.1:9".to_string()))
        .with_edge_ready(Some(ingress))
        .with_edge_socket(Some(crate::platform::edge_client::EdgeSocket {
            path: socket.clone(),
            peer_uid: unsafe { libc::geteuid() },
            expected,
        }));
        let noite = edge_request(
            "GET",
            "http://shop.outer.test/",
            "shop.outer.test",
            &[],
            Vec::new(),
            "198.51.100.7:5555",
        );
        let (status, _, text) = body_text(handle(state.clone(), noite).await).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{text}");

        // Even a state that still carries a fresh proof must fail before any
        // HTTP byte reaches the wrong connector endpoint.
        let fresh = ProxyState::new(
            fix.pool.clone(),
            manager(fix._dir.path()),
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        )
        .with_noite_edge(Some("http://127.0.0.1:9".to_string()))
        .with_edge_ready(Some(
            crate::platform::ingress::EdgeIngress::attested_for_tests("127.0.0.1:9", unsafe {
                libc::geteuid()
            }),
        ))
        .with_edge_socket(Some(crate::platform::edge_client::EdgeSocket {
            path: socket,
            peer_uid: unsafe { libc::geteuid() },
            expected,
        }));
        let noite = edge_request(
            "GET",
            "http://shop.outer.test/",
            "shop.outer.test",
            &[],
            Vec::new(),
            "198.51.100.7:5555",
        );
        let (status, _, _) = body_text(handle(fresh, noite).await).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);

        // Native apps never consult the edge and stay healthy on the same
        // database/state shape.
        let native = edge_request(
            "GET",
            "http://native.outer.test/",
            "native.outer.test",
            &[],
            Vec::new(),
            "198.51.100.7:5555",
        );
        let (status, _, _) = body_text(handle(state, native).await).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(fleet.hits.load(Ordering::SeqCst), 1, "native still serves");
        assert_eq!(
            wrong.hits.load(Ordering::SeqCst),
            0,
            "the wrong connector endpoint never receives HTTP"
        );
        connector.abort();
    }

    #[tokio::test]
    async fn native_apps_keep_the_local_fleet_when_an_edge_is_configured() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-native", "shop", fleet.addr.port(), "public").await;
        let edge = start_fake_edge().await;
        let state = edge_state(
            fix.pool.clone(),
            fix._dir.path(),
            Some(format!("http://{}", edge.addr)),
            false,
            Duration::from_secs(1),
        );
        let req = edge_request(
            "GET",
            "http://shop.outer.test/",
            "shop.outer.test",
            &[],
            Vec::new(),
            "198.51.100.7:5555",
        );
        let (status, _, _) = body_text(handle(state, req).await).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(fleet.hits.load(Ordering::SeqCst), 1, "native fleet serves");
        assert_eq!(edge.hits.load(Ordering::SeqCst), 0, "native never forwards");
    }

    #[tokio::test]
    async fn noite_preview_and_verified_custom_hosts_forward() {
        let fix = fixture().await;
        insert_noite_app(&fix.pool, "app-pizza", "pizza", "h-1", 9705).await;
        let edge = start_fake_edge().await;
        let state = edge_state(
            fix.pool.clone(),
            fix._dir.path(),
            Some(format!("http://{}", edge.addr)),
            false,
            Duration::from_secs(2),
        );
        let req = edge_request(
            "GET",
            "http://pizza-p-deadbeef.outer.test/menu",
            "pizza-p-deadbeef.outer.test",
            &[],
            Vec::new(),
            "198.51.100.7:5555",
        );
        let (status, _, text) = body_text(handle(state.clone(), req).await).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let seen = echo(&text);
        assert_eq!(seen["headers"]["host"], "pizza-p-deadbeef.outer.test");

        sqlx::query(
            "INSERT INTO app_domain (hostname, app_id, cf_custom_hostname_id, status, created_at) \
             VALUES ('pizza.example', 'app-pizza', 'cf-1', 'active', 0)",
        )
        .execute(&fix.pool)
        .await
        .unwrap();
        let req = edge_request(
            "GET",
            "http://pizza.example/menu",
            "pizza.example",
            &[],
            Vec::new(),
            "198.51.100.7:5555",
        );
        let (status, _, text) = body_text(handle(state.clone(), req).await).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(echo(&text)["headers"]["host"], "pizza.example");

        // A pending custom host still gets the setup page, never the edge.
        sqlx::query(
            "INSERT INTO app_domain (hostname, app_id, cf_custom_hostname_id, status, created_at) \
             VALUES ('pending.example', 'app-pizza', 'cf-2', 'pending', 0)",
        )
        .execute(&fix.pool)
        .await
        .unwrap();
        let req = edge_request(
            "GET",
            "http://pending.example/",
            "pending.example",
            &[],
            Vec::new(),
            "198.51.100.7:5555",
        );
        let (status, _, _) = body_text(handle(state, req).await).await;
        assert_eq!(
            status,
            StatusCode::SERVICE_UNAVAILABLE,
            "the domain setup page, not a forward"
        );
        assert_eq!(edge.hits.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn websocket_upgrade_is_spliced_to_the_edge() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let fix = fixture().await;
        insert_noite_app(&fix.pool, "app-shop", "shop", "h-1", 9706).await;
        // Raw edge: answer the handshake, then echo every byte.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let edge_addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let head = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
            assert!(head.contains("upgrade: websocket"), "{head}");
            assert!(head.contains("host: shop.outer.test"), "{head}");
            sock.write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n",
            )
            .await
            .unwrap();
            let mut chunk = [0u8; 4];
            loop {
                match sock.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        sock.write_all(&chunk[..n]).await.unwrap();
                    }
                }
            }
        });
        let state = edge_state(
            fix.pool.clone(),
            fix._dir.path(),
            Some(format!("http://{edge_addr}")),
            false,
            Duration::from_secs(2),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                router(state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        let mut client = tokio::net::TcpStream::connect(proxy_addr).await.unwrap();
        client
            .write_all(
                b"GET /socket HTTP/1.1\r\nHost: shop.outer.test\r\nConnection: Upgrade\r\n\
                  Upgrade: websocket\r\nSec-WebSocket-Version: 13\r\n\
                  Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
            )
            .await
            .unwrap();
        let mut response = Vec::new();
        let mut byte = [0u8; 1];
        while !response.ends_with(b"\r\n\r\n") {
            let n = client.read(&mut byte).await.unwrap();
            assert_eq!(n, 1, "connection closed during handshake");
            response.push(byte[0]);
        }
        let head = String::from_utf8_lossy(&response);
        assert!(head.starts_with("HTTP/1.1 101"), "{head}");
        client.write_all(b"ping").await.unwrap();
        let mut echoed = [0u8; 4];
        client.read_exact(&mut echoed).await.unwrap();
        assert_eq!(&echoed, b"ping", "the upgraded socket is spliced");
    }

    #[tokio::test]
    async fn websocket_upgrade_is_spliced_through_the_edge_socket() {
        use std::os::unix::fs::PermissionsExt as _;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let fix = fixture().await;
        insert_noite_app(&fix.pool, "app-shop", "shop", "h-1", 9714).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let edge_addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let head = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
            assert!(head.contains("upgrade: websocket"), "{head}");
            assert!(head.contains("host: shop.outer.test"), "{head}");
            sock.write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n",
            )
            .await
            .unwrap();
            let mut chunk = [0u8; 4];
            loop {
                match sock.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => sock.write_all(&chunk[..n]).await.unwrap(),
                }
            }
        });
        let run_dir = fix._dir.path().join("edge-ws");
        std::fs::create_dir(&run_dir).unwrap();
        std::fs::set_permissions(&run_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = run_dir.join("edge.sock");
        let connector = start_connector(&socket, edge_addr).await;
        let state = uds_edge_state(
            fix.pool.clone(),
            fix._dir.path(),
            format!("http://{edge_addr}"),
            socket,
            false,
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                router(state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        let mut client = tokio::net::TcpStream::connect(proxy_addr).await.unwrap();
        client
            .write_all(
                b"GET /socket HTTP/1.1\r\nHost: shop.outer.test\r\nConnection: Upgrade\r\n\
                  Upgrade: websocket\r\nSec-WebSocket-Version: 13\r\n\
                  Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
            )
            .await
            .unwrap();
        let mut response = Vec::new();
        let mut byte = [0u8; 1];
        while !response.ends_with(b"\r\n\r\n") {
            let n = client.read(&mut byte).await.unwrap();
            assert_eq!(n, 1, "connection closed during handshake");
            response.push(byte[0]);
        }
        let head = String::from_utf8_lossy(&response);
        assert!(head.starts_with("HTTP/1.1 101"), "{head}");
        client.write_all(b"ping").await.unwrap();
        let mut echoed = [0u8; 4];
        client.read_exact(&mut echoed).await.unwrap();
        assert_eq!(&echoed, b"ping", "the upgraded socket is spliced over UDS");
        connector.abort();
    }

    #[tokio::test]
    async fn noite_forward_without_a_peer_address_fails_closed() {
        let fix = fixture().await;
        insert_noite_app(&fix.pool, "app-shop", "shop", "h-1", 9707).await;
        let edge = start_fake_edge().await;
        let state = edge_state(
            fix.pool.clone(),
            fix._dir.path(),
            Some(format!("http://{}", edge.addr)),
            false,
            Duration::from_secs(1),
        );
        // No ConnectInfo extension and no trusted CF header: nothing
        // attested to overwrite the forwarding headers with.
        let req = Request::builder()
            .method("GET")
            .uri("http://shop.outer.test/")
            .header("host", "shop.outer.test")
            .body(Body::empty())
            .unwrap();
        let (status, _, _) = body_text(handle(state, req).await).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(edge.hits.load(Ordering::SeqCst), 0);
    }
    #[tokio::test]
    async fn gated_noite_app_never_forwards_without_the_decision_socket() {
        let fix = fixture().await;
        insert_noite_app(&fix.pool, "app-shop", "shop", "h-1", 9708).await;
        sqlx::query("UPDATE app SET access_mode = 'pin', access_hash = 'x' WHERE id = 'app-shop'")
            .execute(&fix.pool)
            .await
            .unwrap();
        let edge = start_fake_edge().await;
        let state = edge_state(
            fix.pool.clone(),
            fix._dir.path(),
            Some(format!("http://{}", edge.addr)),
            false,
            Duration::from_secs(1),
        );
        let req = edge_request(
            "GET",
            "http://shop.outer.test/",
            "shop.outer.test",
            &[],
            Vec::new(),
            "198.51.100.7:5555",
        );
        let (status, _, _) = body_text(handle(state.clone(), req).await).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(edge.hits.load(Ordering::SeqCst), 0);

        // With the decision socket armed the request reaches Noite's edge,
        // whose hook applies the Outer policy.
        let state = state.with_edge_policy(true);
        let req = edge_request(
            "GET",
            "http://shop.outer.test/",
            "shop.outer.test",
            &[],
            Vec::new(),
            "198.51.100.7:5555",
        );
        let (status, _, _) = body_text(handle(state, req).await).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(edge.hits.load(Ordering::SeqCst), 1);
    }
}
