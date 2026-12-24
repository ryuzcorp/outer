//! Client identification: CIMD documents, DCR rows and known clients.
//!
//! The `client_id` is either an HTTPS URL (a client-instance metadata
//! document, fetched with HTTPS only to public IPs only, 3 s timeout,
//! ≤ 16 KiB, cached in `oauthClient`) or a `dcr_…` id from `POST
//! /oauth/register`. Known clients only get a friendlier label; their
//! redirects always come from their own document.

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sqlx::SqlitePool;
use url::Url;

use super::{now_ms, tokens, AuthConfig};

/// ≤ 16 KiB per spec.
///
/// Trust model (owner, 2026-10-23: every popular chat app must connect
/// without a scary warning): a CIMD client's identity is its HTTPS domain —
/// Outer fetched the document from that domain and only redirects to the
/// URIs it lists — so it is shown by name and host like any known app. Only
/// self-registered (DCR) clients, whose name nobody vouches for, get a
/// neutral note. Nothing is refused for being unfamiliar.
pub const MAX_DOC_BYTES: usize = 16 * 1024;
/// Cache TTL for a fetched document without a shorter `Cache-Control`.
const DOC_TTL_MS: i64 = 86_400_000;
/// CIMD fetch timeout.
const FETCH_TIMEOUT: Duration = Duration::from_secs(3);
/// Bound on cached resolve-pinned clients so attacker-chosen client_ids
/// cannot grow the cache without limit.
const PINNED_CLIENTS_MAX: usize = 32;

/// Bounded cache of HTTP clients pinned to a vetted address, keyed by
/// `(host, port, ip)`. The SSRF guard pins the connection with
/// `ClientBuilder::resolve`, so a client cannot be shared across hosts or
/// addresses; this cache reuses the client for a repeated fetch of the same
/// pinned target instead of rebuilding one per request.
#[derive(Clone)]
pub struct PinnedClients {
    inner: Arc<Mutex<PinnedClientsInner>>,
}

#[derive(Default)]
struct PinnedClientsInner {
    clients: HashMap<(String, u16, IpAddr), reqwest::Client>,
    order: VecDeque<(String, u16, IpAddr)>,
}

impl Default for PinnedClients {
    fn default() -> Self {
        Self {
            inner: Arc::new(Mutex::new(PinnedClientsInner::default())),
        }
    }
}

impl std::fmt::Debug for PinnedClients {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PinnedClients").finish_non_exhaustive()
    }
}

impl PinnedClients {
    /// Return the client pinned to `ip:port` for `host`, building it on a
    /// miss and evicting the oldest entry at the cap.
    fn client(&self, host: &str, port: u16, ip: IpAddr) -> Result<reqwest::Client, String> {
        let key = (host.to_string(), port, ip);
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(cached) = inner.clients.get(&key) {
            return Ok(cached.clone());
        }
        let client = reqwest::Client::builder()
            .timeout(FETCH_TIMEOUT)
            // A redirect would leave the vetted, pinned address (SSRF): CIMD
            // documents are served directly or not at all.
            .redirect(reqwest::redirect::Policy::none())
            .resolve(host, SocketAddr::new(ip, port))
            .build()
            .map_err(|err| format!("client failed: {err}"))?;
        if inner.clients.len() >= PINNED_CLIENTS_MAX {
            if let Some(oldest) = inner.order.pop_front() {
                inner.clients.remove(&oldest);
            }
        }
        inner.order.push_back(key.clone());
        inner.clients.insert(key, client.clone());
        Ok(client)
    }
}

/// The name a client chose for itself, made safe to show in a sentence: one
/// line, at most 60 characters, and nothing invisible, so it can neither
/// reorder the words around it nor push the host out of sight. `None` when
/// nothing readable is left.
pub(crate) fn display_name(raw: &str) -> Option<String> {
    let visible: String = raw
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .filter(|c| !c.is_control() && !is_invisible(*c))
        .collect();
    let name: String = visible
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(60)
        .collect();
    let name = name.trim_end();
    (!name.is_empty()).then(|| name.to_string())
}

/// Characters without a glyph: direction marks, joiners, fillers and tags.
fn is_invisible(c: char) -> bool {
    matches!(
        c,
        '\u{ad}'
            | '\u{34f}'
            | '\u{61c}'
            | '\u{115f}'..='\u{1160}'
            | '\u{17b4}'..='\u{17b5}'
            | '\u{180b}'..='\u{180f}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{2800}'
            | '\u{3164}'
            | '\u{fe00}'..='\u{fe0f}'
            | '\u{feff}'
            | '\u{ffa0}'
            | '\u{fff9}'..='\u{fffb}'
            | '\u{e0000}'..='\u{e0fff}'
    )
}

/// A resolved client: what the consent page labels and where it may return.
#[derive(Debug, Clone)]
pub struct ClientDoc {
    /// The `client_id` as sent: an https URL or a `dcr_…` id.
    pub client_id: String,
    /// Consent-page label: a known name, the document's `client_name`, or
    /// the host.
    pub name: String,
    /// Redirect host shown on the consent page.
    pub host: String,
    /// Allowed redirect URIs (CIMD doc, DCR row or pinned table).
    pub redirect_uris: Vec<String>,
    /// Identity bound to an HTTPS domain (CIMD, known or not). False only
    /// for self-registered (DCR) clients.
    pub verified: bool,
    /// Every allowed redirect is loopback: extra warning on the consent page.
    pub loopback_only: bool,
}

/// Why a client or its redirect was refused. The authorize page renders
/// these as 400 error pages (the redirect target is untrusted, so Outer
/// never redirects a validation failure).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientError {
    UnknownClient,
    NonHttps,
    PrivateIp,
    Fetch(String),
    Oversize,
    BadDocument(String),
    ClientIdMismatch,
    RedirectMismatch,
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownClient => write!(f, "unknown client"),
            Self::NonHttps => write!(f, "client_id must be an https URL"),
            Self::PrivateIp => write!(f, "client_id resolves to a non-public IP"),
            Self::Fetch(detail) => write!(f, "client metadata fetch failed: {detail}"),
            Self::Oversize => write!(f, "client metadata exceeds 16 KiB"),
            Self::BadDocument(detail) => write!(f, "client metadata is not usable: {detail}"),
            Self::ClientIdMismatch => write!(f, "document client_id does not match the URL"),
            Self::RedirectMismatch => write!(f, "redirect_uri is not registered for this client"),
        }
    }
}

/// Pinned clients: metadata URL → (display name, redirect URIs).
pub fn known_client(client_id: &str) -> Option<&'static str> {
    match client_id {
        "https://claude.ai/oauth/mcp-oauth-client-metadata" => Some("Claude"),
        "https://claude.ai/oauth/claude-code-client-metadata" => Some("Claude Code"),
        "https://chatgpt.com/oauth/client.json" => Some("ChatGPT"),
        "https://www.perplexity.ai/.well-known/mcp-client.json" => Some("Perplexity"),
        _ => None,
    }
}

/// Loopback hosts match with the port ignored (ephemeral CLI ports).
pub fn is_loopback_host(host: Option<&str>) -> bool {
    matches!(
        host.map(str::to_ascii_lowercase).as_deref(),
        Some("localhost" | "127.0.0.1" | "::1" | "[::1]")
    )
}

/// `redirect_uri` checks exactly against the registered URIs, except
/// loopback URIs match with the port ignored.
pub fn redirect_matches(registered: &str, requested: &str) -> bool {
    if registered == requested {
        return true;
    }
    let (Ok(reg), Ok(req)) = (Url::parse(registered), Url::parse(requested)) else {
        return false;
    };
    if reg.scheme() != req.scheme() {
        return false;
    }
    if reg.host_str() != req.host_str() {
        return false;
    }
    if !is_loopback_host(reg.host_str()) {
        return false;
    }
    reg.path() == req.path() && reg.query() == req.query()
}
/// Public IPs only: no loopback, private, link-local, multicast, CGNAT,
/// documentation or reserved ranges.
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => {
            let o = v.octets();
            !(v.is_private()
                || v.is_loopback()
                || v.is_link_local()
                || v.is_broadcast()
                || v.is_documentation()
                || v.is_unspecified()
                || v.is_multicast()
                || (o[0] == 100 && o[1] & 0xC0 == 0x40)
                || (o[0] == 198 && (o[1] == 18 || o[1] == 19))
                || (o[0] == 192 && o[1] == 0 && (o[2] == 0 || o[2] == 2))
                || (o[0] == 203 && o[1] == 0 && o[2] == 113)
                || o[0] >= 240)
        }
        IpAddr::V6(v) => {
            // IPv4-mapped (::ffff:a.b.c.d) is judged as the IPv4 it names.
            if let Some(v4) = v.to_ipv4_mapped() {
                return is_public_ip(IpAddr::V4(v4));
            }
            let s = v.segments();
            // Transition and translation prefixes can tunnel to private
            // IPv4 space: 6to4 2002::/16, Teredo 2001::/32, NAT64
            // 64:ff9b::/96 (+ local-use 64:ff9b:1::/48), discard 100::/64,
            // benchmarking 2001:2::/48.
            if s[0] == 0x2002
                || (s[0] == 0x2001 && s[1] == 0)
                || (s[0] == 0x2001 && s[1] == 2 && s[2] == 0)
                || (s[0] == 0x64 && s[1] == 0xff9b)
                || (s[0] == 0x100 && s[1] == 0 && s[2] == 0 && s[3] == 0)
            {
                return false;
            }
            !(v.is_loopback()
                || v.is_unspecified()
                || v.is_multicast()
                || (s[0] & 0xFFC0) == 0xFE80
                || (s[0] & 0xFE00) == 0xFC00
                || (s[0] == 0x2001 && s[1] == 0xDB8))
        }
    }
}

/// Resolve `client_id` and check `redirect_uri` against it.
pub async fn resolve_client(
    pool: &SqlitePool,
    cfg: &AuthConfig,
    client_id: &str,
    redirect_uri: &str,
) -> Result<ClientDoc, ClientError> {
    let now = now_ms();
    if let Some(row) = dcr_client(pool, client_id)
        .await
        .map_err(|err| ClientError::Fetch(err.to_string()))?
    {
        return check_redirect(row, redirect_uri);
    }
    let url = Url::parse(client_id).map_err(|_| ClientError::UnknownClient)?;
    // Tests run a fake CIMD on loopback over plain HTTP; production always
    // requires https. The flag never comes from the environment.
    let loopback_test = cfg.allow_loopback_fetch
        && url
            .host_str()
            .is_some_and(|host| is_loopback_host(Some(host)));
    if url.scheme() != "https" && !(loopback_test && url.scheme() == "http") {
        return Err(ClientError::NonHttps);
    }
    let mut doc = fetch_cimd(pool, cfg, client_id, &url, now).await?;
    if let Some(label) = known_client(client_id) {
        doc.name = label.to_string();
    }
    check_redirect(doc, redirect_uri)
}

fn check_redirect(mut doc: ClientDoc, redirect_uri: &str) -> Result<ClientDoc, ClientError> {
    if !doc
        .redirect_uris
        .iter()
        .any(|uri| redirect_matches(uri, redirect_uri))
    {
        return Err(ClientError::RedirectMismatch);
    }
    // The consent page shows the redirect host the user is returning to.
    if let Ok(requested) = Url::parse(redirect_uri) {
        if let Some(host) = requested.host_str() {
            doc.host = host.to_string();
        }
    }
    Ok(doc)
}

async fn dcr_client(pool: &SqlitePool, client_id: &str) -> anyhow::Result<Option<ClientDoc>> {
    let row: Option<DcrDoc> = sqlx::query_as(
        "SELECT clientId, name, host, redirectUris, verified FROM oauthClient \
         WHERE clientId = ? AND kind = 'dcr'",
    )
    .bind(client_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(client_id, name, host, redirect_uris, verified)| {
        let redirect_uris: Vec<String> = serde_json::from_str(&redirect_uris).unwrap_or_default();
        let host = host.unwrap_or_else(|| {
            redirect_host(
                redirect_uris
                    .first()
                    .map(String::as_str)
                    .unwrap_or(&client_id),
            )
        });
        let loopback_only =
            !redirect_uris.is_empty() && redirect_uris.iter().all(|uri| is_loopback_uri(uri));
        ClientDoc {
            name: name
                .as_deref()
                .and_then(display_name)
                .unwrap_or_else(|| host.clone()),
            host,
            redirect_uris,
            // Only operator-created rows carry `verified = 1`: DCR clients
            // registered themselves and keep the neutral note.
            verified: verified != 0,
            client_id,
            loopback_only,
        }
    }))
}

/// Fetch the CIMD document, or reuse the `oauth_client` cache entry. The
/// effective TTL is `min(max-age, 24 h)`, persisted by backdating
/// `fetched_at` (the schema has no TTL column): `fetched_at + 24 h` is the
/// exact expiry.
async fn fetch_cimd(
    pool: &SqlitePool,
    cfg: &AuthConfig,
    client_id: &str,
    url: &Url,
    now: i64,
) -> Result<ClientDoc, ClientError> {
    if let Some(cached) = cached_doc(pool, client_id, now)
        .await
        .map_err(|err| ClientError::Fetch(err.to_string()))?
    {
        return Ok(cached);
    }
    let host = url
        .host_str()
        .ok_or(ClientError::BadDocument("no host".to_string()))?
        .to_string();
    let port = url.port_or_known_default().unwrap_or(443);
    // Resolve first and pin the connection to the vetted address (no DNS
    // rebinding between the check and the fetch).
    let vetted = tokio::net::lookup_host((host.as_str(), port))
        .await
        .map_err(|err| ClientError::Fetch(format!("dns failed: {err}")))?
        .map(|addr| addr.ip())
        .find(|ip| cfg.allow_loopback_fetch || is_public_ip(*ip))
        .ok_or(ClientError::PrivateIp)?;
    // SSRF guard: the client pins DNS to the vetted address via `.resolve`,
    // so it is cached per (host, port, ip) rather than shared across hosts.
    let client = cfg
        .cimd_clients
        .client(&host, port, vetted)
        .map_err(ClientError::Fetch)?;
    let response = client
        .get(client_id)
        .header("accept", "application/json")
        .send()
        .await
        .map_err(|err| ClientError::Fetch(scrubbed(&err)))?;
    if !response.status().is_success() {
        return Err(ClientError::Fetch(format!("http {}", response.status())));
    }
    let ttl_ms = cache_ttl(response.headers());
    if response
        .content_length()
        .is_some_and(|len| len > MAX_DOC_BYTES as u64)
    {
        return Err(ClientError::Oversize);
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|err| ClientError::Fetch(scrubbed(&err)))?;
    if bytes.len() > MAX_DOC_BYTES {
        return Err(ClientError::Oversize);
    }
    let doc: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|_| ClientError::BadDocument("not JSON".to_string()))?;
    let doc_id = doc
        .get("client_id")
        .and_then(|id| id.as_str())
        .unwrap_or("");
    if doc_id != client_id {
        return Err(ClientError::ClientIdMismatch);
    }
    let redirect_uris = doc
        .get("redirect_uris")
        .and_then(|uris| uris.as_array())
        .map(|uris| {
            uris.iter()
                .filter_map(|uri| uri.as_str().map(str::to_string))
                .collect::<Vec<_>>()
        })
        .filter(|uris| !uris.is_empty())
        .ok_or_else(|| ClientError::BadDocument("redirect_uris missing".to_string()))?;
    let name = doc
        .get("client_name")
        .and_then(|name| name.as_str())
        .and_then(display_name)
        .unwrap_or_else(|| host.clone());
    let loopback_only = redirect_uris.iter().all(|uri| is_loopback_uri(uri));
    // Backdate so `fetched_at + 24 h` is the exact expiry.
    let fetched_at = now - (DOC_TTL_MS - ttl_ms);
    sqlx::query(
        "INSERT INTO oauthClient (id, clientId, kind, name, host, redirectUris, verified, fetchedAt, createdAt, updatedAt) \
         VALUES (?, ?, 'cimd', ?, ?, ?, 0, ?, ?, ?) \
         ON CONFLICT(clientId) DO UPDATE SET name = excluded.name, host = excluded.host, \
           redirectUris = excluded.redirectUris, fetchedAt = excluded.fetchedAt, \
           updatedAt = excluded.updatedAt",
    )
    .bind(tokens::new_id())
    .bind(client_id)
    .bind(&name)
    .bind(&host)
    .bind(serde_json::to_string(&redirect_uris).unwrap_or_default())
    .bind(fetched_at)
    .bind(now)
    .bind(now)
    .execute(pool)
    .await
    .map_err(|err| ClientError::Fetch(err.to_string()))?;
    Ok(ClientDoc {
        client_id: client_id.to_string(),
        name,
        host,
        redirect_uris,
        verified: true,
        loopback_only,
    })
}

async fn cached_doc(
    pool: &SqlitePool,
    client_id: &str,
    now: i64,
) -> anyhow::Result<Option<ClientDoc>> {
    let row: Option<CachedDoc> = sqlx::query_as(
        "SELECT name, host, redirectUris, fetchedAt FROM oauthClient \
         WHERE clientId = ? AND kind = 'cimd'",
    )
    .bind(client_id)
    .fetch_optional(pool)
    .await?;
    let Some((name, host, redirect_uris, fetched_at)) = row else {
        return Ok(None);
    };
    if fetched_at.is_none_or(|fetched| now - fetched >= DOC_TTL_MS) {
        return Ok(None);
    }
    let redirect_uris: Vec<String> = serde_json::from_str(&redirect_uris).unwrap_or_default();
    let host = host.unwrap_or_else(|| {
        redirect_host(
            redirect_uris
                .first()
                .map(String::as_str)
                .unwrap_or(client_id),
        )
    });
    let loopback_only =
        !redirect_uris.is_empty() && redirect_uris.iter().all(|uri| is_loopback_uri(uri));
    Ok(Some(ClientDoc {
        client_id: client_id.to_string(),
        name: name
            .as_deref()
            .and_then(display_name)
            .unwrap_or_else(|| host.clone()),
        host,
        redirect_uris,
        verified: true,
        loopback_only,
    }))
}

/// `min(Cache-Control max-age, 24 h)` in milliseconds.
fn cache_ttl(headers: &reqwest::header::HeaderMap) -> i64 {
    let max_age = headers
        .get(reqwest::header::CACHE_CONTROL)
        .and_then(|value| value.to_str().ok())
        .and_then(|cache| {
            cache.split(',').find_map(|directive| {
                directive
                    .trim()
                    .strip_prefix("max-age=")
                    .and_then(|seconds| seconds.trim().parse::<i64>().ok())
            })
        })
        .unwrap_or(DOC_TTL_MS / 1000);
    max_age.clamp(0, DOC_TTL_MS / 1000) * 1000
}

/// One cached CIMD row: name, host, redirect_uris JSON, fetched_at.
type CachedDoc = (Option<String>, Option<String>, String, Option<i64>);

/// One `dcr`-kind client row: clientId, name, host, redirect_uris JSON,
/// `verified` (1 only for operator-created clients).
type DcrDoc = (String, Option<String>, Option<String>, String, i64);

fn redirect_host(uri: &str) -> String {
    Url::parse(uri)
        .ok()
        .and_then(|url| url.host_str().map(str::to_string))
        .unwrap_or_else(|| uri.to_string())
}

fn is_loopback_uri(uri: &str) -> bool {
    Url::parse(uri)
        .ok()
        .is_some_and(|url| is_loopback_host(url.host_str()))
}

/// A fetch error must never carry request details that could leak tokens.
fn scrubbed(err: &reqwest::Error) -> String {
    if err.is_timeout() {
        return "timed out after 3 s".to_string();
    }
    if err.is_connect() {
        return "connection failed".to_string();
    }
    "fetch failed".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_client_name_cannot_hide_or_reorder_the_sentence_around_it() {
        assert_eq!(
            display_name("  Claude \n Code ").as_deref(),
            Some("Claude Code")
        );
        assert_eq!(
            display_name("Outer\u{202e}evil").as_deref(),
            Some("Outerevil")
        );
        assert_eq!(display_name("Café 日本").as_deref(), Some("Café 日本"));
        for blank in ["", " ", "\u{200b}", "\u{3164}\u{2060}", "\u{0}"] {
            assert_eq!(display_name(blank), None, "{blank:?}");
        }
        let long = display_name(&"a b".repeat(4000)).expect("a name");
        assert!(long.chars().count() <= 60);
    }

    #[test]
    fn redirect_exact_except_loopback_ignores_port() {
        assert!(redirect_matches(
            "https://claude.ai/api/mcp/auth_callback",
            "https://claude.ai/api/mcp/auth_callback"
        ));
        assert!(!redirect_matches(
            "https://claude.ai/api/mcp/auth_callback",
            "https://claude.ai/api/mcp/auth_callback?x=1"
        ));
        assert!(!redirect_matches(
            "https://claude.ai/api/mcp/auth_callback",
            "https://evil.com/api/mcp/auth_callback"
        ));
        assert!(redirect_matches(
            "http://localhost/callback",
            "http://localhost:43123/callback"
        ));
        assert!(redirect_matches(
            "http://127.0.0.1:9/cb?x=1",
            "http://127.0.0.1:8080/cb?x=1"
        ));
        assert!(!redirect_matches(
            "http://localhost/callback",
            "http://localhost:9/other"
        ));
        assert!(!redirect_matches(
            "http://localhost/callback",
            "https://localhost/callback"
        ));
        assert!(!redirect_matches(
            "https://example.com/cb",
            "https://example.com:8443/cb"
        ));
    }

    #[test]
    fn public_ip_rejects_everything_non_routable() {
        for ip in [
            "127.0.0.1",
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.1.1",
            "0.0.0.0",
            "224.0.0.1",
            "100.64.0.1",
            "192.0.2.1",
            "198.51.100.1",
            "203.0.113.1",
            "240.0.0.1",
            "::1",
            "::",
            "fe80::1",
            "fc00::1",
            "ff02::1",
            "2001:db8::1",
            // IPv4-mapped and transition prefixes that tunnel to private v4.
            "::ffff:10.0.0.1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "2002:a00:1::1",
            "2001:0:4136:e378::1",
            "64:ff9b::a00:1",
            "100::1",
        ] {
            assert!(
                !is_public_ip(ip.parse().unwrap()),
                "{ip} must not count as public"
            );
        }
        for ip in [
            "8.8.8.8",
            "1.1.1.1",
            "2606:4700:4700::1111",
            "::ffff:8.8.8.8",
        ] {
            assert!(
                is_public_ip(ip.parse().unwrap()),
                "{ip} must count as public"
            );
        }
    }

    #[test]
    fn pinned_clients_cache_reuses_pinned_target_and_stays_bounded() {
        let cache = PinnedClients::default();
        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        let _ = cache.client("example.test", 443, ip).unwrap();
        let _ = cache.client("example.test", 443, ip).unwrap();
        assert_eq!(cache.inner.lock().unwrap().clients.len(), 1);
        let _ = cache.client("example.test", 8443, ip).unwrap();
        assert_eq!(cache.inner.lock().unwrap().clients.len(), 2);
        for port in 0..(PINNED_CLIENTS_MAX as u16 + 8) {
            let _ = cache.client("flood.test", 1000 + port, ip).unwrap();
        }
        assert!(cache.inner.lock().unwrap().clients.len() <= PINNED_CLIENTS_MAX);
    }

    #[test]
    fn cache_ttl_caps_at_24h() {
        let headers = reqwest::header::HeaderMap::new();
        assert_eq!(cache_ttl(&headers), DOC_TTL_MS);
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("cache-control", "public, max-age=60".parse().unwrap());
        assert_eq!(cache_ttl(&headers), 60_000);
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("cache-control", "max-age=99999999".parse().unwrap());
        assert_eq!(cache_ttl(&headers), DOC_TTL_MS);
    }
}
