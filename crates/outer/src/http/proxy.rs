//! Reverse proxy: `<slug>.<apps_domain>` forwards to Noite's edge.
//!
//! A Live app's request forwards over HTTP/1 to the configured edge with a
//! streaming body and WebSocket upgrades spliced. Non-live serving states
//! (expired, suspended, held, stopped, paused) answer Outer's own pages and
//! never reach the edge. The native fleet wake/forward path is gone: a
//! native row has no hosted project id and refuses at the edge forward.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::{ConnectInfo, Request};
use axum::http::{HeaderMap, HeaderName, StatusCode};
use axum::response::{IntoResponse, Response};

use crate::apps;
use crate::auth::limits;
use crate::config::CrawlConfig;
use crate::http::client_ip::{cf_connecting_ip, client_ip};
use crate::look_tokens::{LookTokens, LOOK_HEADER};
use crate::moderation::crawl::{self, EffectDeps};
use crate::moderation::JevClient;
use crate::observe::logs;
use crate::observe::metrics::{
    browser_of, country_of, device_of, is_bot_ua, referrer_of, truncate_bytes, utm_source_of,
    MetricsAgg, PageviewDims, MAX_TRAFFIC_KEY_BYTES,
};
/// other than the platform host.
#[derive(Clone)]
pub struct ProxyState {
    pub pool: sqlx::SqlitePool,
    pub apps_domain: String,
    /// Behind the Cloudflare Tunnel: trust the `CF-Connecting-IP` header
    /// Cloudflare attests and report `https`. Otherwise the header is
    /// spoofable and the peer address is used.
    pub behind_tunnel: bool,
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
        apps_domain: String,
        behind_tunnel: bool,
        metrics: MetricsAgg,
    ) -> Self {
        Self {
            pool,
            apps_domain: apps_domain.clone(),
            behind_tunnel,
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
        ("GET", "report") => crate::http::report::response(crate::http::report::Reply::Form),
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

/// `POST /.outer/report`: the relay reads the same 16 KiB body it always
/// has, then hands it to the shared product handler (form validation,
/// per-client budget, queue row and crawl disposition).
async fn report_submit(state: &ProxyState, app: &apps::App, req: Request) -> Response {
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0);
    let client = client_ip(req.headers(), state.behind_tunnel, peer);
    let (_parts, body) = req.into_parts();
    let bytes = match axum::body::to_bytes(body, crate::http::report::MAX_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return crate::http::report::response(crate::http::report::Reply::TooLarge);
        }
    };
    match crate::http::report::submit(
        &state.pool,
        app,
        client.as_deref(),
        &bytes,
        state.crawl_hooks.as_ref(),
        apps::now_ms(),
    )
    .await
    {
        Ok(reply) => crate::http::report::response(reply),
        Err(err) => {
            tracing::warn!(slug = %app.slug, error = %format!("{err:#}"), "report handling failed");
            text(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }
    }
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

/// Route `<slug>.<apps_domain>` — and Pro custom hostnames from `app_domain`
/// (spec §7.7) — to Noite's edge. Only `active` custom domains forward; a
/// `pending`/`failed` one gets a setup page explaining what to do at its DNS
/// provider, and an unknown host gets a 404.
pub async fn handle(state: ProxyState, req: Request) -> Response {
    let Some(raw_host) = request_host(&req) else {
        return text(StatusCode::NOT_FOUND, "no such app");
    };
    let bare = strip_port(&raw_host);
    let app = match slug_for(bare, &state.apps_domain) {
        Some(slug) => match apps::get_by_slug(&state.pool, &slug).await {
            Ok(Some(app)) => app,
            // A Noite flat preview host (`<slug-prefix>-p-<hash8>`) is not an
            // app slug, so the row lookup misses; it maps through the
            // trusted noite-flagged app lookup, never an open proxy. The
            // native `<slug>--preview` fleet host is gone with the fleet.
            Ok(None) => {
                let bases =
                    crate::platform::edge::host_bases(&state.apps_domain, &state.platform_domain);
                match crate::platform::edge::resolve_preview_host(&state.pool, bare, &bases).await {
                    Ok(Some(preview)) => preview,
                    Ok(None) => match apps::redirect_lookup(&state.pool, &slug).await {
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
                tracing::warn!(slug = %slug, error = %err, "app lookup failed");
                return text(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
            }
        },
        // Not an app host: maybe a Pro custom domain.
        None => match crate::apps::domains::resolve_active(&state.pool, bare).await {
            Ok(Some(app)) => app,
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
    if serving == crate::apps::serving::Serving::Live {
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
    // Unreachable for a Live verdict (handled above); a native row that
    // reaches here refuses at the edge forward (no hosted project id).
    forward_to_edge(&state, &app, req, &raw_host, bare).await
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

    #[tokio::test]
    async fn preview_host_without_preview_state_is_a_404() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        let state = ProxyState::new(
            fix.pool.clone(),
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
        // The new hostname itself is untouched by the redirect row: it
        // routes to the app (the edge forward refuses with no edge wired).
        let (status, _, _) = get(&state, "new.outer.test", "/ok").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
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
        // The live app serves (the edge forward refuses with no edge wired);
        // it never 308s to the redirect target.
        let (status, _, _) = get(&state, "old.outer.test", "/ok").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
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
            "outer.test".to_string(),
            false,
            MetricsAgg::new(),
        );
        // Active: routes to the app and forwards to the edge, which refuses
        // here (no edge configured in this state).
        let req = Request::builder()
            .uri("/items")
            .header("host", "shop.example.com")
            .body(Body::empty())
            .unwrap();
        let (status, _, _) = body_text(router(state.clone()).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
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
            0,
            "no edge is configured: the active host refuses at the forward"
        );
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
        // The admin restore flips the row back to `ok`; the next request is
        // Live again and forwards to the edge (which refuses here: no edge
        // origin is configured in this state).
        sqlx::query("UPDATE app SET moderation_state = 'ok' WHERE id = 'app-shop'")
            .execute(&fix.pool)
            .await
            .unwrap();
        let (status, _, _) = outer_get(&state, "shop.outer.test", "/some/page").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(fleet.hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn paused_page_names_the_reason() {
        let fix = fixture().await;
        let fleet = start_fake_fleet().await;
        insert_app(&fix.pool, "app-shop", "shop", fleet.addr.port(), "public").await;
        let state = ProxyState::new(
            fix.pool.clone(),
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
        for host in ["shop.outer.test", "shop.example.com"] {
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
        _dir: &std::path::Path,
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
        _dir: &std::path::Path,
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
