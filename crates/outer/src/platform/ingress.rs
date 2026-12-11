//! Hosted ingress attestation (stack spec §4.1/§4.5): before Outer serves a
//! hosted route, Noite's external-ingress edge must prove on `/ready` that it
//! still carries the strict loopback owner allowlist. The proof is Noite's
//! live nft read — not a config flag — so a missing, widened or reordered
//! chain, a different bind, a different trusted uid or a different network
//! namespace all fail closed here.
//!
//! Trust boundary:
//!   - `/ready` is dialled on the loopback `/v2` base only, on a bounded
//!     interval (never per visitor), with a short timeout, no redirects and
//!     a bounded body.
//!   - A successful answer is cached for at most [`PROOF_MAX_AGE`]; every
//!     failed probe clears it immediately, so the window cannot outlive the
//!     guard it attests.
//!   - The reported bind must equal the configured edge origin, the trusted
//!     uid (`trusted_uids` when present, else `trusted_uid`) must admit this
//!     process's configured non-root euid, the reported
//!     netns inode must equal this process's netns (a loopback hop without
//!     port mapping is only possible in one namespace), and the policy must
//!     be `owner-match` with `mode=external` on a hosted install.
//!   - No proof, an unreadable proof or a stale proof denies; native apps
//!     never consult this module (it is wired only with `OUTER_NOITE_EDGE`).

use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use serde::Deserialize;

/// How often the background prober refreshes the proof.
pub const PROBE_INTERVAL: Duration = Duration::from_secs(5);
/// The longest a proof may be trusted after it was read. The probe runs
/// three times inside this window, so one slow/timed-out refresh still
/// leaves a live proof while two failures invalidate it.
pub const PROOF_MAX_AGE: Duration = Duration::from_secs(15);
/// Per-probe HTTP bound: readiness must never hold a hosted request or boot.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// `/ready` is a JSON status document; anything larger is not it.
const MAX_READY_BODY: usize = 64 * 1024;
/// The connector's own upstream connect deadline is 5 s; the proof waits just
/// past it so a dead endpoint is reported, not mistaken for an unresponsive
/// probe.
const CONNECTOR_PROBE_TIMEOUT: Duration = Duration::from_secs(6);

/// The exact authority (`host:port`) Outer forwards to. Noite reports the
/// same canonical form.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EdgeIngressConfig {
    /// `{OUTER_NOITE_API}/ready` on the loopback Noite API.
    pub ready_url: String,
    /// Canonical `host:port` of `OUTER_NOITE_EDGE`.
    pub expected_bind: String,
    /// `OUTER_NOITE_EDGE_TRUSTED_UID` (the forwarded euid, or the connector
    /// uid when [`Self::socket`] is set).
    pub trusted_uid: u32,
    /// `OUTER_NOITE_EDGE_SOCKET`: root Outer reaches the edge through the
    /// verified connector socket instead of dialing TCP itself. Every probe
    /// re-dials it, so a fresh kernel peer check backs the proof.
    pub socket: Option<crate::platform::edge_client::EdgeSocket>,
}

impl EdgeIngressConfig {
    /// Build the preflight from the configured loopback API base and edge
    /// origin. Both are validated at config parse time, so a failure here
    /// is a programming error and refuses the boot.
    pub fn from_noite(
        api_base: &str,
        edge_base: &str,
        trusted_uid: u32,
        socket: Option<crate::platform::edge_client::EdgeSocket>,
    ) -> Result<Self, String> {
        let origin = crate::platform::edge_client::parse_edge_origin(edge_base)?;
        if let Some(socket) = &socket {
            if socket.peer_uid != trusted_uid {
                return Err(format!(
                    "OUTER_NOITE_EDGE_SOCKET peer uid {} must equal OUTER_NOITE_EDGE_TRUSTED_UID {trusted_uid}",
                    socket.peer_uid
                ));
            }
            if socket.expected != origin.addr {
                return Err(format!(
                    "OUTER_NOITE_EDGE_SOCKET expected endpoint {} does not match OUTER_NOITE_EDGE {}",
                    socket.expected, origin.addr
                ));
            }
        }
        Ok(Self {
            ready_url: format!("{}/ready", api_base.trim_end_matches('/')),
            expected_bind: origin.authority,
            trusted_uid,
            socket,
        })
    }
}

/// Test-only attested handle: a recorded proof without a Noite process, for
/// proxy/edge unit tests that exercise the forwarding or decision path.
#[cfg(test)]
impl EdgeIngress {
    pub(crate) fn attested_for_tests(bind: &str, trusted_uid: u32) -> Arc<Self> {
        let ingress = Self::new(EdgeIngressConfig {
            ready_url: "http://127.0.0.1:9/ready".to_string(),
            expected_bind: bind.to_string(),
            trusted_uid,
            socket: None,
        });
        *ingress.proof.write().unwrap() = Some(IngressProof {
            bind: bind.to_string(),
            trusted_uid,
            netns: netns_inode(),
            checked_at: Instant::now(),
        });
        ingress
    }

    /// Record a fresh proof on an already-created handle, the way a
    /// successful background probe restores readiness after a refusal.
    pub(crate) fn attest_for_tests(&self) {
        *self.proof.write().unwrap() = Some(IngressProof {
            bind: self.config.expected_bind.clone(),
            trusted_uid: self.config.trusted_uid,
            netns: netns_inode(),
            checked_at: Instant::now(),
        });
    }
}

/// One live `/ready` proof, kept only while fresh.
#[derive(Clone, Debug)]
pub struct IngressProof {
    bind: String,
    trusted_uid: u32,
    netns: String,
    checked_at: Instant,
}

impl IngressProof {
    /// The attested edge authority (`host:port`).
    pub fn bind(&self) -> &str {
        &self.bind
    }

    /// The attested loopback-dialing uid.
    pub fn trusted_uid(&self) -> u32 {
        self.trusted_uid
    }
}

/// Shared, cheap-to-clone attestation handle. The proxy/edge request path
/// only reads the cached proof; the background task is the sole writer
/// (besides the boot probe).
pub struct EdgeIngress {
    config: EdgeIngressConfig,
    proof: RwLock<Option<IngressProof>>,
    /// Last failure reason, so an outage logs a transition once instead of
    /// every probe interval.
    last_error: std::sync::Mutex<Option<String>>,
    client: reqwest::Client,
}

impl std::fmt::Debug for EdgeIngress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EdgeIngress")
            .field("config", &self.config)
            .field("ready", &self.is_ready().is_ok())
            .finish()
    }
}

impl EdgeIngress {
    pub fn new(config: EdgeIngressConfig) -> Arc<Self> {
        let client = reqwest::Client::builder()
            .timeout(PROBE_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("build the ingress probe client");
        Arc::new(Self {
            config,
            proof: RwLock::new(None),
            last_error: std::sync::Mutex::new(None),
            client,
        })
    }

    /// Probe `/ready` once. On success the proof is stored; on any failure
    /// (transport, status, body, any mismatch) the cached proof is cleared
    /// before the reason is returned.
    pub async fn probe(&self) -> Result<IngressProof, String> {
        match self.fetch().await {
            Ok(proof) => {
                *self.proof.write().unwrap() = Some(proof.clone());
                let restored = self.last_error.lock().unwrap().take().is_some();
                if restored {
                    tracing::info!("hosted ingress proof restored; hosted routes resume");
                }
                Ok(proof)
            }
            Err(reason) => {
                let had = self.proof.write().unwrap().take().is_some();
                let mut last = self.last_error.lock().unwrap();
                let changed = last.as_deref() != Some(reason.as_str());
                if had || changed {
                    tracing::warn!(reason = %reason, "hosted ingress proof unavailable; hosted routes fail closed");
                }
                *last = Some(reason.clone());
                Err(reason)
            }
        }
    }

    /// The cached proof if it is fresh, else the reason hosted routes must
    /// fail closed. Reads never refresh (no per-visitor `/ready` fetch).
    pub fn is_ready(&self) -> Result<IngressProof, String> {
        self.is_ready_at(Instant::now())
    }

    fn is_ready_at(&self, now: Instant) -> Result<IngressProof, String> {
        let guard = self.proof.read().unwrap();
        let Some(proof) = guard.as_ref() else {
            return Err("no successful Noite external-ingress probe".to_string());
        };
        match now.checked_duration_since(proof.checked_at) {
            Some(age) if age <= PROOF_MAX_AGE => Ok(proof.clone()),
            Some(age) => Err(format!(
                "Noite external-ingress proof is stale ({:.1}s old, limit {}s)",
                age.as_secs_f64(),
                PROOF_MAX_AGE.as_secs()
            )),
            // A clock that moved backwards cannot be trusted either.
            None => Err("Noite external-ingress proof timestamp is in the future".to_string()),
        }
    }

    /// Refresh interval loop. The first probe runs immediately so a restart
    /// never trusts the previous process's state; missed ticks are skipped
    /// rather than stacked behind a slow endpoint.
    pub fn spawn(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let ingress = self.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(PROBE_INTERVAL);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                match ingress.probe().await {
                    Ok(proof) => tracing::debug!(
                        bind = %proof.bind,
                        uid = proof.trusted_uid,
                        netns = %proof.netns,
                        "hosted ingress proof refreshed"
                    ),
                    Err(reason) => {
                        tracing::warn!(reason = %reason, "Noite external ingress not proven")
                    }
                }
                ticker.tick().await;
            }
        })
    }

    async fn fetch(&self) -> Result<IngressProof, String> {
        self.check_authority()?;
        self.fetch_ready().await
    }

    /// The uid/root rules only. The socket handshake lives in
    /// [`Self::fetch_ready`] so tests can exercise an endpoint mismatch
    /// without pretending this process is root.
    fn check_authority(&self) -> Result<(), String> {
        if self.config.trusted_uid == 0 {
            return Err("configured ingress trusted uid is root".to_string());
        }
        #[cfg(unix)]
        {
            // SAFETY: geteuid has no preconditions and cannot fail.
            let euid = unsafe { libc::geteuid() };
            match &self.config.socket {
                Some(socket) => {
                    // The connector admits only root; a non-root authority
                    // could never complete a forward, so keep hosted routes
                    // closed rather than vouch for a hop it cannot use.
                    if euid != 0 {
                        return Err(format!(
                            "OUTER_NOITE_EDGE_SOCKET requires the root Outer authority, not uid {euid}"
                        ));
                    }
                    if socket.peer_uid != self.config.trusted_uid {
                        return Err(format!(
                            "edge connector peer uid {} does not match the configured {}",
                            socket.peer_uid, self.config.trusted_uid
                        ));
                    }
                }
                None => {
                    if euid != self.config.trusted_uid {
                        return Err(format!(
                            "this process runs as uid {euid}, not the configured ingress uid {}",
                            self.config.trusted_uid
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    /// A fresh connector bind handshake (when a socket is configured) plus the
    /// loopback `/ready` fetch. The handshake proves the connector's own
    /// configured endpoint and its live peer before any proof is cached.
    async fn fetch_ready(&self) -> Result<IngressProof, String> {
        if let Some(socket) = &self.config.socket {
            // Fresh dial and upstream connect on every probe: the kernel peer
            // credential, private parent, 0600 socket and endpoint
            // reachability are re-checked, never cached.
            tokio::time::timeout(CONNECTOR_PROBE_TIMEOUT, socket.probe())
                .await
                .map_err(|_| "hosted-edge connector probe timed out".to_string())?
                .map_err(|err| format!("hosted-edge connector probe failed: {err}"))?;
        }
        let res = self
            .client
            .get(&self.config.ready_url)
            .send()
            .await
            .map_err(|err| format!("Noite /ready unreachable: {err}"))?;
        let status = res.status();
        if !status.is_success() {
            return Err(format!("Noite /ready answered {status}"));
        }
        if let Some(len) = res.content_length() {
            if len > MAX_READY_BODY as u64 {
                return Err(format!("Noite /ready body is {len} bytes"));
            }
        }
        // Stream with a hard cap: a chunked body without Content-Length must
        // not buffer past the bound either.
        use futures::StreamExt;
        let mut bytes = Vec::new();
        let mut stream = res.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|err| format!("Noite /ready body unreadable: {err}"))?;
            if bytes.len() + chunk.len() > MAX_READY_BODY {
                return Err(format!("Noite /ready body exceeds {MAX_READY_BODY} bytes"));
            }
            bytes.extend_from_slice(&chunk);
        }
        let body: ReadyBody = serde_json::from_slice(&bytes)
            .map_err(|err| format!("Noite /ready is not the expected JSON: {err}"))?;
        if !body.ok {
            return Err(format!(
                "Noite reports not ready: {}",
                serde_json::to_string(&body.failing).unwrap_or_default()
            ));
        }
        if body.tenancy != "hosted" {
            return Err(format!(
                "Noite tenancy is {:?}, not the hosted profile",
                body.tenancy
            ));
        }
        let ingress = body
            .edge_ingress
            .ok_or("Noite /ready carries no edge_ingress proof (external ingress is off)")?;
        if ingress.mode != "external" {
            return Err(format!(
                "Noite edge_ingress mode is {:?}, not external",
                ingress.mode
            ));
        }
        if ingress.policy != "owner-match" {
            return Err(format!(
                "Noite edge_ingress policy is {:?}, not owner-match",
                ingress.policy
            ));
        }
        let bind = canonical_authority(&ingress.bind)
            .ok_or_else(|| format!("Noite edge_ingress bind {:?} is unreadable", ingress.bind))?;
        if bind != self.config.expected_bind {
            return Err(format!(
                "Noite edge bind {bind:?} does not match the configured {:?}",
                self.config.expected_bind
            ));
        }
        let uid = match &ingress.trusted_uids {
            Some(trusted_uids) => {
                if !trusted_uids.contains(&self.config.trusted_uid) {
                    return Err(format!(
                        "Noite edge trusted_uids {trusted_uids:?} does not contain the configured {}",
                        self.config.trusted_uid
                    ));
                }
                self.config.trusted_uid
            }
            None => {
                let uid = ingress
                    .trusted_uid
                    .ok_or("Noite edge_ingress carries no trusted_uid")?;
                if uid != self.config.trusted_uid {
                    return Err(format!(
                        "Noite edge trusted_uid {uid} does not match the configured {}",
                        self.config.trusted_uid
                    ));
                }
                uid
            }
        };
        let netns = ingress.netns.trim();
        if netns.is_empty() || netns == "unknown" {
            return Err("Noite edge_ingress carries no network namespace".to_string());
        }
        let own = netns_inode();
        if own == "unknown" {
            return Err("this process's network namespace is unreadable".to_string());
        }
        if netns != own {
            return Err(format!(
                "Noite edge runs in netns {netns}, this authority in {own}: not one loopback hop"
            ));
        }
        Ok(IngressProof {
            bind,
            trusted_uid: uid,
            netns: netns.to_string(),
            checked_at: Instant::now(),
        })
    }
}

#[cfg(test)]
impl EdgeIngress {
    /// Test hook: the same connector handshake and `/ready` cross-check
    /// without the root-authority gate, for endpoint-mismatch tests that
    /// cannot run as uid 0.
    pub(crate) async fn fetch_without_authority_gate(&self) -> Result<IngressProof, String> {
        self.fetch_ready().await
    }
}

#[derive(Debug, Deserialize)]
struct ReadyBody {
    ok: bool,
    tenancy: String,
    #[serde(default)]
    edge_ingress: Option<ReadyIngress>,
    #[serde(default)]
    failing: serde_json::Value,
}

#[derive(Debug, Deserialize)]
struct ReadyIngress {
    mode: String,
    bind: String,
    #[serde(default)]
    trusted_uid: Option<u32>,
    #[serde(default)]
    trusted_uids: Option<Vec<u32>>,
    policy: String,
    netns: String,
}

/// Canonical `host:port` authority: `localhost` maps to `127.0.0.1` and
/// IPv6 is bracketed, exactly like Noite's edge bind (`host::tunnel`).
fn canonical_authority(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let authority = raw.strip_prefix("http://").unwrap_or(raw);
    if authority.is_empty() || authority.contains("://") {
        return None;
    }
    let url = url::Url::parse(&format!("http://{authority}")).ok()?;
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    if !matches!(url.path(), "" | "/") || url.query().is_some() || url.fragment().is_some() {
        return None;
    }
    let host = url.host_str()?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let host = if host.eq_ignore_ascii_case("localhost") {
        "127.0.0.1".to_string()
    } else {
        host.to_ascii_lowercase()
    };
    let port = url.port()?;
    if host.contains(':') {
        Some(format!("[{host}]:{port}"))
    } else {
        Some(format!("{host}:{port}"))
    }
}

/// This process's network-namespace inode, the identity Noite publishes in
/// its `/ready` proof. `unknown` is compared as a failure, never accepted.
fn netns_inode() -> String {
    crate::platform::edge_client::netns_inode()
        .map(|inode| inode.to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn canonical_authority_matches_noite_spellings() {
        assert_eq!(
            canonical_authority("127.0.0.1:8091").as_deref(),
            Some("127.0.0.1:8091")
        );
        assert_eq!(
            canonical_authority("localhost:8091").as_deref(),
            Some("127.0.0.1:8091")
        );
        assert_eq!(
            canonical_authority("[::1]:8091").as_deref(),
            Some("[::1]:8091")
        );
        assert_eq!(canonical_authority("127.0.0.1"), None);
        assert_eq!(
            canonical_authority("http://127.0.0.1:8091").as_deref(),
            Some("127.0.0.1:8091")
        );
        assert_eq!(canonical_authority("127.0.0.1:8091/x"), None);
        assert_eq!(canonical_authority(""), None);
    }

    #[test]
    fn config_derives_ready_url_and_exact_bind() {
        let cfg = EdgeIngressConfig::from_noite(
            "http://127.0.0.1:8080",
            "http://localhost:18091",
            1000,
            None,
        )
        .unwrap();
        assert_eq!(cfg.ready_url, "http://127.0.0.1:8080/ready");
        assert_eq!(cfg.expected_bind, "127.0.0.1:18091");
        assert!(EdgeIngressConfig::from_noite(
            "http://127.0.0.1:8080",
            "http://127.0.0.1",
            1000,
            None
        )
        .is_err());
    }

    #[test]
    fn socket_peer_must_match_the_proof_uid() {
        let socket = crate::platform::edge_client::EdgeSocket {
            path: std::path::PathBuf::from("/run/outer-edge/edge.sock"),
            peer_uid: 1001,
            expected: "127.0.0.1:8091".parse().unwrap(),
        };
        let cfg = EdgeIngressConfig::from_noite(
            "http://127.0.0.1:8080",
            "http://127.0.0.1:8091",
            1001,
            Some(socket.clone()),
        )
        .unwrap();
        assert_eq!(cfg.socket.as_ref().map(|s| s.peer_uid), Some(1001));
        let err = EdgeIngressConfig::from_noite(
            "http://127.0.0.1:8080",
            "http://127.0.0.1:8091",
            1002,
            Some(socket),
        )
        .unwrap_err();
        assert!(err.contains("must equal"), "{err}");
    }

    fn proof_at(checked_at: Instant) -> IngressProof {
        IngressProof {
            bind: "127.0.0.1:8091".to_string(),
            trusted_uid: 1000,
            netns: "1".to_string(),
            checked_at,
        }
    }

    #[test]
    fn missing_proof_fails_closed() {
        let ingress = EdgeIngress::new(
            EdgeIngressConfig::from_noite(
                "http://127.0.0.1:8080",
                "http://127.0.0.1:8091",
                1000,
                None,
            )
            .unwrap(),
        );
        assert!(ingress.is_ready().is_err());
    }

    #[test]
    fn proof_is_fresh_only_inside_the_bound() {
        let ingress = EdgeIngress::new(
            EdgeIngressConfig::from_noite(
                "http://127.0.0.1:8080",
                "http://127.0.0.1:8091",
                1000,
                None,
            )
            .unwrap(),
        );
        let now = Instant::now();
        *ingress.proof.write().unwrap() = Some(proof_at(now));
        assert!(ingress.is_ready_at(now).is_ok());
        assert!(ingress.is_ready_at(now + PROOF_MAX_AGE).is_ok());
        assert!(ingress
            .is_ready_at(now + PROOF_MAX_AGE + Duration::from_millis(1))
            .is_err());
        // A future timestamp is also untrusted.
        assert!(ingress
            .is_ready_at(now.checked_sub(Duration::from_secs(1)).unwrap())
            .is_err());
    }

    struct Stub {
        state: Arc<RwLock<(u16, String)>>,
        url: String,
        _task: tokio::task::JoinHandle<()>,
    }

    impl Stub {
        fn set(&self, status: u16, body: String) {
            *self.state.write().unwrap() = (status, body);
        }
    }

    impl Drop for Stub {
        fn drop(&mut self) {
            self._task.abort();
        }
    }

    async fn stub() -> Stub {
        let state = Arc::new(RwLock::new((200u16, String::new())));
        let shared = state.clone();
        let app = axum::Router::new().route(
            "/ready",
            axum::routing::get(move || {
                let shared = shared.clone();
                async move {
                    let (status, body) = shared.read().unwrap().clone();
                    (
                        axum::http::StatusCode::from_u16(status).unwrap(),
                        [("content-type", "application/json")],
                        body,
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Stub {
            state,
            url: format!("http://{addr}/ready"),
            _task: task,
        }
    }

    fn cfg(url: &str) -> EdgeIngressConfig {
        EdgeIngressConfig {
            ready_url: url.to_string(),
            expected_bind: "127.0.0.1:8091".to_string(),
            trusted_uid: unsafe { libc::geteuid() },
            socket: None,
        }
    }

    fn euid() -> u32 {
        // SAFETY: geteuid has no preconditions and cannot fail.
        unsafe { libc::geteuid() }
    }

    fn ready_json(patch: impl FnOnce(&mut serde_json::Value)) -> String {
        let mut body = serde_json::json!({
            "ok": true,
            "tenancy": "hosted",
            "failing": [],
            "edge_ingress": {
                "mode": "external",
                "bind": "127.0.0.1:8091",
                "trusted_uid": euid(),
                "policy": "owner-match",
                "netns": netns_inode(),
            }
        });
        patch(&mut body);
        serde_json::to_string(&body).unwrap()
    }

    #[tokio::test]
    async fn accepts_the_live_proof_and_invalidates_on_every_mismatch() {
        let server = stub().await;
        let ingress = EdgeIngress::new(cfg(&server.url));
        server.set(200, ready_json(|_| {}));
        let proof = ingress.probe().await.expect("live proof");
        assert_eq!(proof.bind, "127.0.0.1:8091");
        assert!(ingress.is_ready().is_ok());

        let cases: Vec<(u16, String, &str)> = vec![
            (200, ready_json(|b| b["ok"] = false.into()), "not ready"),
            (
                200,
                ready_json(|b| b["tenancy"] = "multi".into()),
                "hosted profile",
            ),
            (
                200,
                ready_json(|b| b["edge_ingress"]["mode"] = "tunnel".into()),
                "external",
            ),
            (
                200,
                ready_json(|b| b["edge_ingress"]["policy"] = "invalid".into()),
                "owner-match",
            ),
            (
                200,
                ready_json(|b| b["edge_ingress"]["bind"] = "127.0.0.1:9999".into()),
                "does not match",
            ),
            (
                200,
                ready_json(|b| b["edge_ingress"]["trusted_uid"] = serde_json::json!(1234)),
                "trusted_uid",
            ),
            (
                200,
                ready_json(|b| b["edge_ingress"]["netns"] = "999".into()),
                "netns",
            ),
            (
                200,
                ready_json(|b| b["edge_ingress"]["netns"] = "unknown".into()),
                "network namespace",
            ),
            (
                200,
                ready_json(|b| b["edge_ingress"] = serde_json::Value::Null),
                "no edge_ingress",
            ),
            (503, ready_json(|b| b["ok"] = false.into()), "503"),
            (200, "not json".to_string(), "expected JSON"),
        ];
        for (status, body, needle) in cases {
            server.set(status, body);
            let err = ingress.probe().await.expect_err(needle);
            assert!(err.contains(needle), "{needle}: {err}");
            assert!(
                ingress.is_ready().is_err(),
                "a failed probe must clear the cached proof ({needle})"
            );
            // Re-seed so the next case starts from a ready state.
            server.set(200, ready_json(|_| {}));
            ingress.probe().await.expect("re-seed");
        }
    }

    #[tokio::test]
    async fn trusted_uids_list_takes_precedence_over_the_singular_uid() {
        let server = stub().await;
        let ingress = EdgeIngress::new(cfg(&server.url));
        let trusted = euid();
        let other = if trusted == 1 { 2 } else { 1 };

        // List present and containing the configured uid: accepted even
        // though the singular (first-entry) uid is a different one, and the
        // recorded proof uid is the configured uid.
        server.set(
            200,
            ready_json(|b| {
                b["edge_ingress"]["trusted_uid"] = serde_json::json!(other);
                b["edge_ingress"]["trusted_uids"] = serde_json::json!([other, trusted]);
            }),
        );
        let proof = ingress
            .probe()
            .await
            .expect("list containing the connector");
        assert_eq!(proof.trusted_uid(), trusted);
        assert!(ingress.is_ready().is_ok());

        // List present with no singular at all: the list alone attests.
        server.set(
            200,
            ready_json(|b| {
                b["edge_ingress"]
                    .as_object_mut()
                    .unwrap()
                    .remove("trusted_uid");
                b["edge_ingress"]["trusted_uids"] = serde_json::json!([trusted]);
            }),
        );
        let proof = ingress.probe().await.expect("list-only proof");
        assert_eq!(proof.trusted_uid(), trusted);

        // List present but missing the configured uid: rejected even though
        // the singular uid matches, and the cached proof is cleared.
        server.set(
            200,
            ready_json(|b| {
                b["edge_ingress"]["trusted_uids"] = serde_json::json!([other]);
            }),
        );
        let err = ingress
            .probe()
            .await
            .expect_err("list missing the connector");
        assert!(err.contains("trusted_uids"), "{err}");
        assert!(ingress.is_ready().is_err());

        // An empty list admits nobody.
        server.set(
            200,
            ready_json(|b| {
                b["edge_ingress"]["trusted_uids"] = serde_json::json!([]);
            }),
        );
        let err = ingress.probe().await.expect_err("empty trusted_uids");
        assert!(err.contains("trusted_uids"), "{err}");
        assert!(ingress.is_ready().is_err());

        // List absent: the singular uid must still match exactly (also
        // covered by the mismatch table above, restated against `other`).
        server.set(
            200,
            ready_json(|b| {
                b["edge_ingress"]["trusted_uid"] = serde_json::json!(other);
            }),
        );
        let err = ingress.probe().await.expect_err("singular mismatch");
        assert!(err.contains("trusted_uid"), "{err}");
        assert!(ingress.is_ready().is_err());
    }

    #[tokio::test]
    async fn socket_mode_never_vouches_for_a_non_root_authority() {
        if euid() == 0 {
            return; // root is the covered production case
        }
        let ingress = EdgeIngress::new(EdgeIngressConfig {
            ready_url: "http://127.0.0.1:9/ready".to_string(),
            expected_bind: "127.0.0.1:8091".to_string(),
            trusted_uid: euid(),
            socket: Some(crate::platform::edge_client::EdgeSocket {
                path: std::path::PathBuf::from("/run/outer-edge/edge.sock"),
                peer_uid: euid(),
                expected: "127.0.0.1:8091".parse().unwrap(),
            }),
        });
        let err = ingress.probe().await.unwrap_err();
        assert!(err.contains("root Outer authority"), "{err}");
        assert!(ingress.is_ready().is_err());
    }

    #[tokio::test]
    async fn unreachable_ready_clears_the_cached_proof() {
        let server = stub().await;
        let ingress = EdgeIngress::new(cfg(&server.url));
        server.set(200, ready_json(|_| {}));
        ingress.probe().await.expect("seed");
        // Close the listener: the next probe is a transport failure.
        drop(server);
        assert!(ingress.probe().await.is_err());
        assert!(ingress.is_ready().is_err());
    }
}
