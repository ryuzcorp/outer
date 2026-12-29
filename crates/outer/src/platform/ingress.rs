//! Noite edge ingress attestation (stack spec §4.1/§4.5): before Outer serves
//! an app route, Noite's external-ingress edge must prove on `/ready` that it
//! still carries the strict loopback owner allowlist. The proof is Noite's
//! live nft read — not a config flag — so a missing, widened or reordered
//! chain, a different bind, a different trusted uid or a different network
//! namespace all fail closed here.
//!
//! Trust boundary:
//!   - `/ready` is dialled on the loopback `/api/v1` base only, on a bounded
//!     interval (never per visitor), with a short timeout, no redirects and
//!     a bounded body.
//!   - Only a probe with no answer in time keeps the cached proof: a send
//!     or body timeout, or a connector handshake timeout. Anything else is
//!     a bad answer and clears the proof at once, even on the heels of a
//!     silence: a refused or reset connection, a cut-off body (another
//!     local process could take the port, so these mean Noite is not
//!     running), any status, body, mismatch, netns, uid, policy, bind or
//!     connector identity failure. Absence of evidence is not evidence;
//!     evidence beats age. The price: when Noite dies and another local
//!     process takes its port and stalls the probe on purpose, routes stay
//!     open until the last proof is [`PROOF_MAX_AGE`] old, never longer.
//!   - Every probe stamps its proof with the instant BEFORE the request is
//!     sent, so a slow success can never look younger than what it saw
//!     (staleness arithmetic lives on [`PROOF_MAX_AGE`]).
//!   - The reported bind must equal the configured edge origin, the trusted
//!     uid (`trusted_uids` when present, else `trusted_uid`) must admit this
//!     process's configured non-root euid, the reported
//!     netns inode must equal this process's netns (a loopback hop without
//!     port mapping is only possible in one namespace), and the policy must
//!     be `owner-match` with `mode=external` on the `cloud` Noite profile.
//!   - No proof, an unreadable proof or a stale proof denies; apps never
//!     consult this module without `OUTER_NOITE_EDGE`.
//!   - One log line marks the outage (answers missing, or the proof
//!     cleared) and one marks the recovery, never one per interval.

use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use serde::Deserialize;

/// How often the background prober refreshes the proof. Two silent probes
/// in a row must still serve and the third must close: silent at 4 and 8,
/// the third is sent at 12 and answers by 14 at the latest, so with a 2 s
/// timeout and a 15 s [`PROOF_MAX_AGE`] there is no instant at which the
/// pre-silence proof is already stale while the third answer is still on
/// its way.
pub const PROBE_INTERVAL: Duration = Duration::from_secs(4);
/// The longest a proof may be trusted after its probe was sent. Raised
/// only by lengthening the interval math, never to paper over a slow
/// endpoint.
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

/// What one `/ready` probe found wrong: [`ProbeError::NoAnswer`] keeps the
/// cached proof (no answer in time), [`ProbeError::BadAnswer`] clears it at
/// once (anything else).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProbeError {
    /// No answer in time: the send or body timed out, or the connector
    /// handshake timed out.
    #[error("{0}")]
    NoAnswer(String),
    /// Anything else is evidence that Noite is not running or not itself.
    #[error("{0}")]
    BadAnswer(String),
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

    /// Probe `/ready` once. On success the proof is stored, stamped with
    /// the instant before the request was sent. A probe with no answer
    /// keeps the cached proof; a probe with a bad answer clears it at
    /// once. One line is logged when answers go missing (or the proof is
    /// cleared) and one when they return, never one per interval.
    pub async fn probe(&self) -> Result<IngressProof, ProbeError> {
        let sent_at = Instant::now();
        match self.fetch(sent_at).await {
            Ok(proof) => {
                *self.proof.write().unwrap() = Some(proof.clone());
                let restored = self.last_error.lock().unwrap().take().is_some();
                if restored {
                    tracing::info!("hosted ingress proof restored; hosted routes resume");
                }
                Ok(proof)
            }
            Err(err @ ProbeError::NoAnswer(_)) => {
                // No answer is not evidence: the proof stays and keeps its
                // own expiry. Only the outage's first line is a warn; while
                // answers stay missing further probes are debug.
                let mut last = self.last_error.lock().unwrap();
                if last.is_none() {
                    tracing::warn!(reason = %err, "Noite /ready answers missing; keeping the last proof");
                } else if last.as_deref() != Some(&err.to_string()) {
                    tracing::debug!(reason = %err, "Noite /ready still unanswered");
                }
                *last = Some(err.to_string());
                Err(err)
            }
            Err(err @ ProbeError::BadAnswer(_)) => {
                // A bad answer is evidence: clear at once, even on the
                // heels of a silence. The first line (or the escalation
                // from a silence that was still serving) is a warn.
                let had = self.proof.write().unwrap().take().is_some();
                let mut last = self.last_error.lock().unwrap();
                if last.is_none() || had {
                    tracing::warn!(reason = %err, "hosted ingress proof unavailable; hosted routes fail closed");
                } else if last.as_deref() != Some(&err.to_string()) {
                    tracing::debug!(reason = %err, "Noite /ready still refused");
                }
                *last = Some(err.to_string());
                Err(err)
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
                        // The probe itself logs the outage's first line and
                        // the recovery; every tick here is only debug.
                        tracing::debug!(reason = %reason, "Noite external ingress not proven")
                    }
                }
                ticker.tick().await;
            }
        })
    }

    async fn fetch(&self, sent_at: Instant) -> Result<IngressProof, ProbeError> {
        self.check_authority()?;
        self.fetch_ready(sent_at).await
    }

    /// The uid/root rules only. The socket handshake lives in
    /// [`Self::fetch_ready`] so tests can exercise an endpoint mismatch
    /// without pretending this process is root. Every rule here is
    /// evidence about the gate itself, so every failure is a bad answer.
    fn check_authority(&self) -> Result<(), ProbeError> {
        if self.config.trusted_uid == 0 {
            return Err(ProbeError::BadAnswer(
                "configured ingress trusted uid is root".to_string(),
            ));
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
                        return Err(ProbeError::BadAnswer(format!(
                            "OUTER_NOITE_EDGE_SOCKET requires the root Outer authority, not uid {euid}"
                        )));
                    }
                    if socket.peer_uid != self.config.trusted_uid {
                        return Err(ProbeError::BadAnswer(format!(
                            "edge connector peer uid {} does not match the configured {}",
                            socket.peer_uid, self.config.trusted_uid
                        )));
                    }
                }
                None => {
                    if euid != self.config.trusted_uid {
                        return Err(ProbeError::BadAnswer(format!(
                            "this process runs as uid {euid}, not the configured ingress uid {}",
                            self.config.trusted_uid
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    /// A fresh connector bind handshake (when a socket is configured) plus the
    /// loopback `/ready` fetch. The handshake proves the connector's own
    /// configured endpoint and its live peer before any proof is cached.
    async fn fetch_ready(&self, sent_at: Instant) -> Result<IngressProof, ProbeError> {
        if let Some(socket) = &self.config.socket {
            // Fresh dial and upstream connect on every probe: the kernel peer
            // credential, private parent, 0600 socket and endpoint
            // reachability are re-checked, never cached. A handshake that
            // times out says nothing about the edge (absence of evidence);
            // one that answers wrongly is evidence against it.
            match tokio::time::timeout(CONNECTOR_PROBE_TIMEOUT, socket.probe()).await {
                Err(_) => {
                    return Err(ProbeError::NoAnswer(
                        "hosted-edge connector probe timed out".to_string(),
                    ));
                }
                Ok(Err(err)) => {
                    return Err(ProbeError::BadAnswer(format!(
                        "hosted-edge connector probe failed: {err}"
                    )));
                }
                Ok(Ok(())) => {}
            }
        }
        let res = self.client.get(&self.config.ready_url).send().await;
        let res = match res {
            Ok(res) => res,
            // Only a timeout is silence; a refused or reset connection
            // means Noite is not running, which is evidence.
            Err(err) if err.is_timeout() => {
                return Err(ProbeError::NoAnswer(format!(
                    "Noite /ready unreachable: {err}"
                )));
            }
            Err(err) => {
                return Err(ProbeError::BadAnswer(format!(
                    "Noite /ready unreachable: {err}"
                )));
            }
        };
        let status = res.status();
        if !status.is_success() {
            return Err(ProbeError::BadAnswer(format!(
                "Noite /ready answered {status}"
            )));
        }
        if let Some(len) = res.content_length() {
            if len > MAX_READY_BODY as u64 {
                return Err(ProbeError::BadAnswer(format!(
                    "Noite /ready body is {len} bytes"
                )));
            }
        }
        // Stream with a hard cap: a chunked body without Content-Length must
        // not buffer past the bound either. Only a stalled body (a read
        // timeout) is silence; a cut-off body or one that arrives too big
        // is a bad answer.
        use futures::StreamExt;
        let mut bytes = Vec::new();
        let mut stream = res.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|err| {
                if err.is_timeout() {
                    ProbeError::NoAnswer(format!("Noite /ready body unreadable: {err}"))
                } else {
                    ProbeError::BadAnswer(format!("Noite /ready body unreadable: {err}"))
                }
            })?;
            if bytes.len() + chunk.len() > MAX_READY_BODY {
                return Err(ProbeError::BadAnswer(format!(
                    "Noite /ready body exceeds {MAX_READY_BODY} bytes"
                )));
            }
            bytes.extend_from_slice(&chunk);
        }
        let body: ReadyBody = serde_json::from_slice(&bytes).map_err(|err| {
            ProbeError::BadAnswer(format!("Noite /ready is not the expected JSON: {err}"))
        })?;
        if !body.ok {
            return Err(ProbeError::BadAnswer(format!(
                "Noite reports not ready: {}",
                serde_json::to_string(&body.failing).unwrap_or_default()
            )));
        }
        if body.tenancy != "cloud" {
            return Err(ProbeError::BadAnswer(format!(
                "Noite tenancy is {:?}, not the cloud profile",
                body.tenancy
            )));
        }
        let ingress = body.edge_ingress.ok_or_else(|| {
            ProbeError::BadAnswer(
                "Noite /ready carries no edge_ingress proof (external ingress is off)".to_string(),
            )
        })?;
        if ingress.mode != "external" {
            return Err(ProbeError::BadAnswer(format!(
                "Noite edge_ingress mode is {:?}, not external",
                ingress.mode
            )));
        }
        if ingress.policy != "owner-match" {
            return Err(ProbeError::BadAnswer(format!(
                "Noite edge_ingress policy is {:?}, not owner-match",
                ingress.policy
            )));
        }
        let bind = canonical_authority(&ingress.bind).ok_or_else(|| {
            ProbeError::BadAnswer(format!(
                "Noite edge_ingress bind {:?} is unreadable",
                ingress.bind
            ))
        })?;
        if bind != self.config.expected_bind {
            return Err(ProbeError::BadAnswer(format!(
                "Noite edge bind {bind:?} does not match the configured {:?}",
                self.config.expected_bind
            )));
        }
        let uid = match &ingress.trusted_uids {
            Some(trusted_uids) => {
                if !trusted_uids.contains(&self.config.trusted_uid) {
                    return Err(ProbeError::BadAnswer(format!(
                        "Noite edge trusted_uids {trusted_uids:?} does not contain the configured {}",
                        self.config.trusted_uid
                    )));
                }
                self.config.trusted_uid
            }
            None => {
                let uid = ingress.trusted_uid.ok_or_else(|| {
                    ProbeError::BadAnswer("Noite edge_ingress carries no trusted_uid".to_string())
                })?;
                if uid != self.config.trusted_uid {
                    return Err(ProbeError::BadAnswer(format!(
                        "Noite edge trusted_uid {uid} does not match the configured {}",
                        self.config.trusted_uid
                    )));
                }
                uid
            }
        };
        let netns = ingress.netns.trim();
        if netns.is_empty() || netns == "unknown" {
            return Err(ProbeError::BadAnswer(
                "Noite edge_ingress carries no network namespace".to_string(),
            ));
        }
        let own = netns_inode();
        if own == "unknown" {
            return Err(ProbeError::BadAnswer(
                "this process's network namespace is unreadable".to_string(),
            ));
        }
        if netns != own {
            return Err(ProbeError::BadAnswer(format!(
                "Noite edge runs in netns {netns}, this authority in {own}: not one loopback hop"
            )));
        }
        Ok(IngressProof {
            bind,
            trusted_uid: uid,
            netns: netns.to_string(),
            // Stamped at send, not at parse: a slow success ages from when
            // Noite was asked, so it can never rejuvenate the proof past
            // what it saw.
            checked_at: sent_at,
        })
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

    /// What the stub answers: at once, after a delay (to exercise the probe
    /// timeout and the send-stamped proof age), or mid-body — a first chunk
    /// then a stall (a read timeout: silence), all through one response
    /// shape so every arm stays comparable.
    #[derive(Clone)]
    enum StubReply {
        AtOnce(u16, String),
        After(Duration, u16, String),
        StallMidBody,
    }

    struct Stub {
        state: Arc<RwLock<StubReply>>,
        url: String,
        _task: tokio::task::JoinHandle<()>,
    }

    impl Stub {
        fn set(&self, status: u16, body: String) {
            *self.state.write().unwrap() = StubReply::AtOnce(status, body);
        }

        fn set_delayed(&self, delay: Duration, status: u16, body: String) {
            *self.state.write().unwrap() = StubReply::After(delay, status, body);
        }

        fn set_stall_mid_body(&self) {
            *self.state.write().unwrap() = StubReply::StallMidBody;
        }
    }

    impl Drop for Stub {
        fn drop(&mut self) {
            self._task.abort();
        }
    }

    async fn stub() -> Stub {
        let state = Arc::new(RwLock::new(StubReply::AtOnce(200u16, String::new())));
        let shared = state.clone();
        let app = axum::Router::new().route(
            "/ready",
            axum::routing::get(move || {
                let shared = shared.clone();
                async move {
                    use futures::StreamExt as _;
                    let reply = shared.read().unwrap().clone();
                    if let StubReply::After(delay, _, _) = reply {
                        tokio::time::sleep(delay).await;
                    }
                    let (status, body) = match reply {
                        StubReply::AtOnce(status, body) => (status, axum::body::Body::from(body)),
                        StubReply::After(_, status, body) => (status, axum::body::Body::from(body)),
                        StubReply::StallMidBody => {
                            // Headers plus one chunk go out, then nothing:
                            // the client's read times out mid-body.
                            let first = futures::stream::once(async {
                                Ok::<_, std::io::Error>(axum::body::Bytes::from_static(
                                    b"{\"ok\": true,",
                                ))
                            });
                            let stalled = first.chain(futures::stream::pending());
                            (200, axum::body::Body::from_stream(stalled))
                        }
                    };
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

    /// A one-shot server that answers with a truncated body and closes:
    /// headers promise more bytes than ever arrive (a cut-off body, i.e.
    /// evidence that Noite is not running).
    async fn truncated_server() -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/ready", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let mut head = Vec::new();
            let mut buf = vec![0u8; 1024];
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                let Ok(n) = sock.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                head.extend_from_slice(&buf[..n]);
            }
            let _ = sock
                .write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 100\r\nconnection: close\r\n\r\n{\"ok\": true,",
                )
                .await;
            // Close with the body cut off: only 12 of the promised 100
            // bytes ever arrive.
        });
        url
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
            "tenancy": "cloud",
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
                "cloud profile",
            ),
            (
                200,
                ready_json(|b| b["tenancy"] = "hosted".into()),
                "cloud profile",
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
            assert!(
                matches!(err, ProbeError::BadAnswer(_)),
                "{needle}: a wrong answer must be evidence, not silence"
            );
            assert!(err.to_string().contains(needle), "{needle}: {err}");
            assert!(
                ingress.is_ready().is_err(),
                "a bad answer must clear the cached proof ({needle})"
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
        assert!(matches!(err, ProbeError::BadAnswer(_)), "{err}");
        assert!(err.to_string().contains("trusted_uids"), "{err}");
        assert!(ingress.is_ready().is_err());

        // An empty list admits nobody.
        server.set(
            200,
            ready_json(|b| {
                b["edge_ingress"]["trusted_uids"] = serde_json::json!([]);
            }),
        );
        let err = ingress.probe().await.expect_err("empty trusted_uids");
        assert!(matches!(err, ProbeError::BadAnswer(_)), "{err}");
        assert!(err.to_string().contains("trusted_uids"), "{err}");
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
        assert!(matches!(err, ProbeError::BadAnswer(_)), "{err}");
        assert!(err.to_string().contains("trusted_uid"), "{err}");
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
        assert!(matches!(err, ProbeError::BadAnswer(_)), "{err}");
        assert!(err.to_string().contains("root Outer authority"), "{err}");
        assert!(ingress.is_ready().is_err());
    }

    #[test]
    fn two_silences_then_a_third_success_never_closes() {
        // The 4 s / 2 s / 15 s arithmetic as instants, without waiting:
        // silences at +4 and +8 still serve on the +0 proof, and the third
        // probe, sent at +12, answers by +14 — so no instant in between
        // ever fails, and the refreshed proof then lives its own 15 s.
        let ingress = EdgeIngress::new(
            EdgeIngressConfig::from_noite(
                "http://127.0.0.1:8080",
                "http://127.0.0.1:8091",
                1000,
                None,
            )
            .unwrap(),
        );
        let t0 = Instant::now();
        *ingress.proof.write().unwrap() = Some(proof_at(t0));
        for secs in [0, 4, 8, 12, 14] {
            assert!(
                ingress.is_ready_at(t0 + Duration::from_secs(secs)).is_ok(),
                "the pre-silence proof still serves at +{secs}s"
            );
        }
        // The third answer lands at +14, stamped at its +12 send.
        *ingress.proof.write().unwrap() = Some(proof_at(t0 + Duration::from_secs(12)));
        assert!(ingress.is_ready_at(t0 + Duration::from_secs(14)).is_ok());
        assert!(ingress.is_ready_at(t0 + Duration::from_secs(27)).is_ok());
        assert!(ingress
            .is_ready_at(t0 + Duration::from_millis(27_001))
            .is_err());
    }

    #[tokio::test]
    async fn refused_connection_is_evidence_and_clears_at_once() {
        // A port with no listener: Noite is not running, so the refusal
        // clears the proof instead of keeping it.
        let closed_url = {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            drop(listener);
            format!("http://{addr}/ready")
        };
        let ingress = EdgeIngress::new(cfg(&closed_url));
        // Seed a fresh proof the way a successful probe would.
        ingress.attest_for_tests();
        let err = ingress.probe().await.expect_err("refused");
        assert!(matches!(err, ProbeError::BadAnswer(_)), "{err}");
        assert!(err.to_string().contains("unreachable"), "{err}");
        assert!(
            ingress.is_ready().is_err(),
            "a refused connection clears the cached proof"
        );
    }

    #[tokio::test]
    async fn cut_off_body_is_evidence_and_clears_at_once() {
        // Headers promise 100 bytes but the connection closes after 12:
        // Noite is not running, so the cut-off body clears the proof.
        let ingress = EdgeIngress::new(cfg(&truncated_server().await));
        ingress.attest_for_tests();
        let err = ingress.probe().await.expect_err("cut off");
        assert!(matches!(err, ProbeError::BadAnswer(_)), "{err}");
        assert!(
            ingress.is_ready().is_err(),
            "a cut-off body clears the cached proof"
        );
    }

    #[tokio::test]
    async fn stalled_mid_body_is_silence_and_keeps_the_proof() {
        // Headers plus one chunk arrive, then nothing: the read times out
        // mid-body, which is no answer in time, so the proof stays.
        let server = stub().await;
        server.set_stall_mid_body();
        let ingress = EdgeIngress::new(cfg(&server.url));
        ingress.attest_for_tests();
        let err = ingress.probe().await.expect_err("stalled");
        assert!(matches!(err, ProbeError::NoAnswer(_)), "{err}");
        assert!(
            ingress.is_ready().is_ok(),
            "a mid-body stall keeps the fresh proof"
        );
    }

    #[tokio::test]
    async fn a_true_timeout_is_a_missing_answer_not_evidence() {
        let server = stub().await;
        let ingress = EdgeIngress::new(cfg(&server.url));
        server.set(200, ready_json(|_| {}));
        ingress.probe().await.expect("seed");
        // The server takes longer than PROBE_TIMEOUT to answer: the probe
        // times out, but the proof stays.
        server.set_delayed(
            PROBE_TIMEOUT + Duration::from_millis(500),
            200,
            ready_json(|_| {}),
        );
        let before = Instant::now();
        let err = ingress.probe().await.expect_err("slow answer");
        assert!(
            matches!(err, ProbeError::NoAnswer(_)),
            "a timeout is silence: {err}"
        );
        assert!(
            before.elapsed() < PROBE_TIMEOUT + Duration::from_secs(2),
            "the probe gave up at the timeout instead of waiting out the server"
        );
        assert!(
            ingress.is_ready().is_ok(),
            "a timed-out probe keeps the fresh proof"
        );
    }

    #[tokio::test]
    async fn bad_answers_clear_at_once_even_right_after_a_silence() {
        let server = stub().await;
        let ingress = EdgeIngress::new(cfg(&server.url));
        server.set(200, ready_json(|_| {}));
        ingress.probe().await.expect("seed");
        // First a silence: the proof stays.
        server.set_delayed(
            PROBE_TIMEOUT + Duration::from_millis(500),
            200,
            ready_json(|_| {}),
        );
        let err = ingress.probe().await.expect_err("silence");
        assert!(matches!(err, ProbeError::NoAnswer(_)), "{err}");
        assert!(ingress.is_ready().is_ok());

        // Then evidence, without any fresh success between: every one of
        // these clears immediately.
        for (status, body, needle) in [
            (503u16, ready_json(|b| b["ok"] = false.into()), "503"),
            (200u16, ready_json(|b| b["ok"] = false.into()), "not ready"),
            (
                200u16,
                ready_json(|b| b["edge_ingress"]["bind"] = "127.0.0.1:9999".into()),
                "does not match",
            ),
            (
                200u16,
                ready_json(|b| b["edge_ingress"]["netns"] = "999".into()),
                "netns",
            ),
        ] {
            server.set(status, body);
            let err = ingress.probe().await.expect_err(needle);
            assert!(matches!(err, ProbeError::BadAnswer(_)), "{needle}: {err}");
            assert!(err.to_string().contains(needle), "{needle}: {err}");
            assert!(
                ingress.is_ready().is_err(),
                "a bad answer clears at once, even right after a silence ({needle})"
            );
            // Re-seed so the next case starts from a ready state, then go
            // silent again so every clear lands on the heels of a silence.
            server.set(200, ready_json(|_| {}));
            ingress.probe().await.expect("re-seed");
            server.set_delayed(
                PROBE_TIMEOUT + Duration::from_millis(500),
                200,
                ready_json(|_| {}),
            );
            let err = ingress.probe().await.expect_err("silence");
            assert!(matches!(err, ProbeError::NoAnswer(_)), "{err}");
        }
    }

    #[tokio::test]
    async fn recovery_after_silence_serves_again() {
        let server = stub().await;
        let ingress = EdgeIngress::new(cfg(&server.url));
        server.set(200, ready_json(|_| {}));
        ingress.probe().await.expect("seed");
        server.set_delayed(
            PROBE_TIMEOUT + Duration::from_millis(500),
            200,
            ready_json(|_| {}),
        );
        let err = ingress.probe().await.expect_err("silence");
        assert!(matches!(err, ProbeError::NoAnswer(_)), "{err}");
        assert!(ingress.is_ready().is_ok());
        server.set(200, ready_json(|_| {}));
        ingress.probe().await.expect("recovery");
        assert!(ingress.is_ready().is_ok());
    }

    #[tokio::test]
    async fn proof_age_counts_from_before_the_request_was_sent() {
        let server = stub().await;
        let ingress = EdgeIngress::new(cfg(&server.url));
        // A slow but successful answer: it arrives before the timeout, so
        // the probe succeeds — yet the proof is already as old as the
        // round trip, not newborn.
        let delay = PROBE_TIMEOUT
            .checked_sub(Duration::from_millis(500))
            .unwrap();
        server.set_delayed(delay, 200, ready_json(|_| {}));
        let sent = Instant::now();
        let proof = ingress.probe().await.expect("slow success");
        assert!(ingress.is_ready().is_ok());
        assert!(
            proof.checked_at.duration_since(sent) < Duration::from_millis(500),
            "the proof is stamped at send, not at parse"
        );
        assert!(
            proof.checked_at.elapsed() >= delay,
            "a slow success cannot rejuvenate the proof past what it saw"
        );
    }
}
