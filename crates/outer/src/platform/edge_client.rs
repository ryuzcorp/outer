//! The one HTTP client Outer uses to reach Noite's loopback edge.
//!
//! The proxy forward, the hosted after-live crawl and the move route probe all
//! build a request through [`EdgeHttpClient`], so they share one typed
//! transport and one authority check. Today the transport is direct TCP to
//! the configured loopback `OUTER_NOITE_EDGE`; the Unix connector will add its
//! verified variant here without changing callers.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::Body;
use hyper::body::Incoming;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::UnixStream;
use tower::Service;

/// The exact loopback destination of `OUTER_NOITE_EDGE`. `authority` is
/// Noite's canonical `host:port` proof form; `addr` is the loopback socket
/// address the transport dials, so no name resolution is involved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EdgeOrigin {
    /// Normalized request base (`http://127.0.0.1:<port>` or
    /// `http://[::1]:<port>`).
    pub base: String,
    /// Canonical `host:port` as Noite reports it in `/ready`.
    pub authority: String,
    /// The loopback socket address the transport connects to.
    pub addr: SocketAddr,
}

/// Parse and normalize `OUTER_NOITE_EDGE`: an `http://` origin with an
/// explicit port whose host is a loopback IP literal or `localhost`.
pub fn parse_edge_origin(raw: &str) -> Result<EdgeOrigin, String> {
    let url = url::Url::parse(raw.trim()).map_err(|err| format!("not an http URL: {err}"))?;
    if url.scheme() != "http" {
        return Err("scheme must be http".to_string());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("credentials are not allowed".to_string());
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err("query and fragment are not allowed".to_string());
    }
    if !matches!(url.path(), "" | "/") {
        return Err("path must be empty".to_string());
    }
    let port = url.port().ok_or("an explicit port is required")?;
    let ip = match url.host() {
        Some(url::Host::Ipv4(ip)) if ip == std::net::Ipv4Addr::LOCALHOST => {
            std::net::IpAddr::V4(ip)
        }
        Some(url::Host::Ipv6(ip)) if ip == std::net::Ipv6Addr::LOCALHOST => {
            std::net::IpAddr::V6(ip)
        }
        Some(url::Host::Domain(host)) if host.eq_ignore_ascii_case("localhost") => {
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
        }
        _ => return Err("host must be 127.0.0.1, ::1 or localhost".to_string()),
    };
    let authority = match ip {
        std::net::IpAddr::V4(ip) => format!("{ip}:{port}"),
        std::net::IpAddr::V6(ip) => format!("[{ip}]:{port}"),
    };
    Ok(EdgeOrigin {
        base: format!("http://{authority}"),
        authority,
        addr: SocketAddr::new(ip, port),
    })
}

/// Fixed-size, versioned bind handshake exchanged on every new Unix
/// connection before any HTTP byte. The client's expected address is only an
/// assertion: the connector always dials its own configured loopback
/// endpoint, then reports the kernel peer address it actually connected to.
/// Outer accepts the stream only after both the configured match and the live
/// peer match; otherwise hyper never sees the connection.
pub(crate) const BIND_REQUEST_MAGIC: [u8; 8] = *b"OEDBIND1";
pub(crate) const BIND_REPLY_MAGIC: [u8; 8] = *b"OEDBNDR1";
pub(crate) const BIND_VERSION: u8 = 1;
/// magic + version + code/status + family + 16-byte address + big-endian port
/// + big-endian network-namespace inode.
pub(crate) const BIND_FRAME_LEN: usize = 8 + 1 + 1 + 1 + 16 + 2 + 8;
pub(crate) const BIND_STATUS_OK: u8 = 0;
pub(crate) const BIND_STATUS_CONFIG: u8 = 1;
pub(crate) const BIND_STATUS_CONNECT: u8 = 2;
pub(crate) const BIND_STATUS_PEER: u8 = 3;
pub(crate) const BIND_STATUS_NETNS: u8 = 5;
pub(crate) const BIND_STATUS_BAD: u8 = 4;
/// The connector's own upstream connect deadline is 5 s; both sides bound the
/// whole handshake just past it.
pub(crate) const BIND_TIMEOUT: Duration = Duration::from_secs(6);
/// A short attempt to tell a live same-uid listener from a stale socket
/// before startup unlinks it. Timeout is treated as live/uncertain.
pub(crate) const LIVE_SOCKET_PROBE: Duration = Duration::from_millis(250);
/// One verified connector endpoint: the socket path the connector owns, the
/// non-root uid whose kernel peer credential Outer requires, and the exact
/// loopback address Outer expects the connector to have dialed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EdgeSocket {
    pub path: PathBuf,
    pub peer_uid: u32,
    pub expected: SocketAddr,
}

/// Validate the *shape* of `OUTER_NOITE_EDGE_SOCKET` at config time. The
/// path need not exist yet (the connector creates it), but it must be
/// absolute and fit a Unix socket address so boot never succeeds on a path
/// the kernel cannot bind or dial.
pub fn validate_socket_path(path: &Path) -> Result<(), String> {
    if !path.is_absolute() {
        return Err("must be an absolute path".to_string());
    }
    std::os::unix::net::SocketAddr::from_pathname(path)
        .map(|_| ())
        .map_err(|err| format!("is not a usable Unix socket path: {err}"))
}

impl EdgeSocket {
    /// Dial the connector for one pooled HTTP connection. Every call
    /// re-validates the path and parent and then demands the kernel peer uid
    /// equal `peer_uid`; nothing here trusts an earlier stat or probe.
    pub async fn connect(&self) -> io::Result<UnixStream> {
        let before = std::fs::symlink_metadata(&self.path)?;
        verify_socket_file(&before, self.peer_uid)?;
        verify_private_parent(&self.path, self.peer_uid)?;
        let stream = UnixStream::connect(&self.path).await?;
        let cred = stream.peer_cred()?;
        if cred.uid() != self.peer_uid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "edge connector peer uid {} is not the configured {}",
                    cred.uid(),
                    self.peer_uid
                ),
            ));
        }
        // A path swap between the first stat and connect is refused even
        // though the kernel peer check above is the authority.
        let after = std::fs::symlink_metadata(&self.path)?;
        if before.dev() != after.dev()
            || before.ino() != after.ino()
            || !after.file_type().is_socket()
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "edge connector socket changed while dialing",
            ));
        }
        Ok(stream)
    }

    /// Dial the connector and complete the fixed bind handshake. Returns the
    /// stream only when the connector's configured endpoint and the kernel
    /// peer it actually connected to both equal `expected`. Every new HTTP
    /// connection and every readiness probe goes through this; nothing is
    /// cached.
    pub async fn bind(&self) -> io::Result<UnixStream> {
        let mut stream = self.connect().await?;
        let netns = netns_inode().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "this authority's network namespace is unreadable",
            )
        })?;
        let request = encode_bind(&BIND_REQUEST_MAGIC, 0, self.expected, netns);
        tokio::time::timeout(BIND_TIMEOUT, async {
            stream.write_all(&request).await?;
            stream.flush().await?;
            let mut reply = [0u8; BIND_FRAME_LEN];
            stream.read_exact(&mut reply).await?;
            let (status, actual, reply_netns) = decode_bind(&reply, &BIND_REPLY_MAGIC)?;
            match status {
                BIND_STATUS_OK => {}
                BIND_STATUS_CONFIG => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "edge connector is configured for a different endpoint",
                    ))
                }
                BIND_STATUS_CONNECT => {
                    return Err(io::Error::new(
                        io::ErrorKind::ConnectionRefused,
                        "edge connector could not reach its configured endpoint",
                    ))
                }
                BIND_STATUS_PEER => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "edge connector connected to an unexpected peer",
                    ))
                }
                BIND_STATUS_NETNS => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "edge connector is in a different network namespace",
                    ))
                }
                BIND_STATUS_BAD => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "edge connector rejected the bind frame",
                    ))
                }
                other => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("edge connector bind answered status {other}"),
                    ))
                }
            }
            if actual != self.expected {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "edge connector reached {actual}, not the expected {}",
                        self.expected
                    ),
                ));
            }
            if reply_netns != netns {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("edge connector is in netns {reply_netns}, this authority in {netns}"),
                ));
            }
            Ok::<(), io::Error>(())
        })
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "edge connector bind timed out"))??;
        Ok(stream)
    }

    /// Readiness variant: prove the connector and its endpoint are live, then
    /// close. The connector sees the EOF and drops its upstream instead of
    /// relaying an empty request.
    pub async fn probe(&self) -> io::Result<()> {
        self.bind().await.map(|_| ())
    }
}

/// Encode one fixed bind frame. `code` is the request's 0 or a reply status;
/// the address is always the client's expected endpoint or the connector's
/// kernel-reported peer.
pub(crate) fn encode_bind(
    magic: &[u8; 8],
    code: u8,
    addr: SocketAddr,
    netns: u64,
) -> [u8; BIND_FRAME_LEN] {
    let mut frame = [0u8; BIND_FRAME_LEN];
    frame[..8].copy_from_slice(magic);
    frame[8] = BIND_VERSION;
    frame[9] = code;
    match addr {
        SocketAddr::V4(addr) => {
            frame[10] = 4;
            frame[11..15].copy_from_slice(&addr.ip().octets());
        }
        SocketAddr::V6(addr) => {
            frame[10] = 6;
            frame[11..27].copy_from_slice(&addr.ip().octets());
        }
    }
    frame[27..29].copy_from_slice(&addr.port().to_be_bytes());
    frame[29..37].copy_from_slice(&netns.to_be_bytes());
    frame
}

pub(crate) fn decode_bind(
    frame: &[u8; BIND_FRAME_LEN],
    magic: &[u8; 8],
) -> io::Result<(u8, SocketAddr, u64)> {
    if frame[..8] != *magic {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "edge connector bind magic mismatch",
        ));
    }
    if frame[8] != BIND_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "edge connector bind version {} is not {BIND_VERSION}",
                frame[8]
            ),
        ));
    }
    let family = frame[10];
    let ip: std::net::IpAddr = match family {
        4 => {
            if frame[15..27].iter().any(|byte| *byte != 0) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "edge connector bind has non-zero IPv4 padding",
                ));
            }
            std::net::Ipv4Addr::new(frame[11], frame[12], frame[13], frame[14]).into()
        }
        6 => {
            let mut octets = [0u8; 16];
            octets.copy_from_slice(&frame[11..27]);
            std::net::Ipv6Addr::from(octets).into()
        }
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("edge connector bind family {other} is not 4 or 6"),
            ))
        }
    };
    let port = u16::from_be_bytes([frame[27], frame[28]]);
    let netns = u64::from_be_bytes(frame[29..37].try_into().expect("fixed frame slice"));
    Ok((frame[9], SocketAddr::new(ip, port), netns))
}

/// This process's network-namespace inode. The connector and Outer must see
/// the same value; a same-address listener in another namespace is a
/// different host stack and is never accepted.
pub fn netns_inode() -> Option<u64> {
    std::fs::metadata("/proc/self/ns/net")
        .ok()
        .map(|meta| meta.ino())
}

pub(crate) fn verify_socket_file(meta: &std::fs::Metadata, uid: u32) -> io::Result<()> {
    let file_type = meta.file_type();
    if file_type.is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "edge connector path is a symbolic link",
        ));
    }
    if !file_type.is_socket() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "edge connector path is not a Unix socket",
        ));
    }
    if meta.uid() != uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "edge connector socket is owned by uid {}, not {uid}",
                meta.uid()
            ),
        ));
    }
    if meta.mode() & 0o777 != 0o600 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "edge connector socket mode {:o} is not 0600",
                meta.mode() & 0o777
            ),
        ));
    }
    Ok(())
}

fn verify_private_parent(path: &Path, uid: u32) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "edge connector socket has no parent directory",
        )
    })?;
    verify_private_dir(parent, uid)
}

pub(crate) fn verify_private_dir(dir: &Path, uid: u32) -> io::Result<()> {
    let meta = std::fs::symlink_metadata(dir)?;
    if !meta.file_type().is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "edge connector parent is not a directory",
        ));
    }
    if meta.uid() != uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "edge connector parent is owned by uid {}, not {uid}",
                meta.uid()
            ),
        ));
    }
    if meta.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "edge connector parent mode {:o} admits group/other",
                meta.mode() & 0o777
            ),
        ));
    }
    Ok(())
}

type TcpEdgeClient = Client<HttpConnector, Body>;
type SocketEdgeClient = Client<UnixEdgeConnector, Body>;

/// Hyper connector for the socket transport: it ignores the request URI and
/// dials the one verified connector socket. The forward still builds the URI
/// from `OUTER_NOITE_EDGE`, so a request cannot choose an authority.
#[derive(Clone)]
pub struct UnixEdgeConnector {
    socket: EdgeSocket,
}

impl UnixEdgeConnector {
    pub fn new(socket: EdgeSocket) -> Self {
        Self { socket }
    }
}

impl Service<http::Uri> for UnixEdgeConnector {
    type Response = TokioIo<UnixStream>;
    type Error = io::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, io::Error>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, _dst: http::Uri) -> Self::Future {
        let socket = self.socket.clone();
        Box::pin(async move { socket.bind().await.map(TokioIo::new) })
    }
}

/// Shared, cheap-to-clone edge HTTP client. Its requests must address the
/// configured authority, so no caller can choose a different destination.
/// TCP and socket are mutually exclusive; selecting a socket never falls back
/// to TCP on a dial, handshake or endpoint error.
#[derive(Clone)]
pub struct EdgeHttpClient {
    authority: String,
    tcp: Option<TcpEdgeClient>,
    socket: Option<SocketEdgeClient>,
}

impl std::fmt::Debug for EdgeHttpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EdgeHttpClient")
            .field("authority", &self.authority)
            .field(
                "transport",
                &if self.socket.is_some() { "unix" } else { "tcp" },
            )
            .finish()
    }
}

impl EdgeHttpClient {
    /// Direct TCP to the configured loopback origin.
    pub fn new(edge_base: &str) -> Result<Self, String> {
        let origin = parse_edge_origin(edge_base)?;
        let mut connector = HttpConnector::new();
        connector.enforce_http(true);
        let tcp = Client::builder(TokioExecutor::new())
            .pool_idle_timeout(Duration::from_secs(90))
            .build(connector);
        Ok(Self {
            authority: origin.authority,
            tcp: Some(tcp),
            socket: None,
        })
    }

    /// The verified Unix connector transport. This is an explicit choice:
    /// a mismatched target or any dial/handshake error is returned, never
    /// translated into a direct TCP client.
    pub fn with_socket(edge_base: &str, socket: EdgeSocket) -> Result<Self, String> {
        let origin = parse_edge_origin(edge_base)?;
        if socket.expected != origin.addr {
            return Err(format!(
                "edge socket expects {}, not {}",
                socket.expected, origin.addr
            ));
        }
        let client = Client::builder(TokioExecutor::new())
            .pool_idle_timeout(Duration::from_secs(90))
            .build(UnixEdgeConnector::new(socket));
        Ok(Self {
            authority: origin.authority,
            tcp: None,
            socket: Some(client),
        })
    }

    /// Canonical `http://host:port` base for callers that build a request URI.
    pub fn base(&self) -> String {
        format!("http://{}", self.authority)
    }

    pub async fn request(
        &self,
        request: hyper::Request<Body>,
    ) -> Result<hyper::Response<Incoming>, String> {
        if request.uri().scheme_str() != Some("http")
            || request.uri().authority().map(|a| a.as_str()) != Some(self.authority.as_str())
        {
            return Err(format!(
                "edge request authority {:?} is not the configured {}{}",
                request.uri().authority(),
                if request.uri().scheme_str() == Some("http") {
                    ""
                } else {
                    "(not http) "
                },
                self.authority
            ));
        }
        match (&self.tcp, &self.socket) {
            (Some(client), None) => client.request(request).await.map_err(|err| err.to_string()),
            (None, Some(client)) => client.request(request).await.map_err(|err| err.to_string()),
            _ => Err("edge client has no single transport".to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_is_exact_loopback_with_an_explicit_port() {
        let origin = parse_edge_origin("http://localhost:8091").unwrap();
        assert_eq!(origin.base, "http://127.0.0.1:8091");
        assert_eq!(origin.authority, "127.0.0.1:8091");
        assert_eq!(origin.addr, "127.0.0.1:8091".parse().unwrap());
        assert_eq!(
            parse_edge_origin("http://[::1]:8091").unwrap().authority,
            "[::1]:8091"
        );
        for bad in [
            "https://127.0.0.1:8091",
            "http://127.0.0.1",
            "http://example.com:8091",
            "http://127.0.0.1:8091/app",
        ] {
            assert!(parse_edge_origin(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn request_authority_must_match_the_configured_origin() {
        let client = EdgeHttpClient::new("http://127.0.0.1:8091").unwrap();
        assert_eq!(client.base(), "http://127.0.0.1:8091");
        let foreign = hyper::Request::builder()
            .uri("http://127.0.0.1:8092/")
            .body(Body::empty())
            .unwrap();
        let error = futures::executor::block_on(client.request(foreign)).unwrap_err();
        assert!(error.contains("not the configured"), "{error}");
    }
}
