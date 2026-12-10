//! The unprivileged Unix connector process (`outer edge-connector`).
//!
//! L1 ships the connector, protocol/handshake and its real-wire tests; no
//! Outer caller or configuration selects this transport yet. Startup takes an
//! exclusive lock, never unlinks a live listener, publishes a private 0600
//! socket atomically, accepts only kernel uid 0, completes the versioned
//! endpoint/netns bind handshake and relays to its one configured loopback
//! endpoint. L2 adds the shared client transport and wires all callers.

use std::fs::{File, OpenOptions};
use std::io;
use std::net::SocketAddr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::io::{copy_bidirectional, AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpStream, UnixListener, UnixStream};

use crate::platform::edge_client::{
    decode_bind, encode_bind, netns_inode, validate_socket_path, verify_private_dir,
    verify_socket_file, BIND_FRAME_LEN, BIND_REPLY_MAGIC, BIND_REQUEST_MAGIC, BIND_STATUS_BAD,
    BIND_STATUS_CONFIG, BIND_STATUS_CONNECT, BIND_STATUS_NETNS, BIND_STATUS_OK, BIND_STATUS_PEER,
    BIND_TIMEOUT, LIVE_SOCKET_PROBE,
};

/// Per-dial upstream connect budget. A dead edge fails one connection; it
/// never queues accepted peers behind an unbounded connect.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Accepted connectors that may be in flight at once.
pub const MAX_CONNECTIONS: usize = 512;
/// How long a new connection may stay silent after the handshake before it is
/// treated as an ordinary relay. A probe closes instead and the upstream is
/// dropped.
const HTTP_FIRST_BYTE_TIMEOUT: Duration = Duration::from_secs(1);

/// What the connector process needs: where its listener lives, where the one
/// edge is, and which peer uid may use it. The CLI pins `allowed_peer_uid`
/// to 0; the field is visible so tests can exercise the accept path without
/// root.
#[derive(Clone, Debug)]
pub struct ConnectorConfig {
    pub socket: PathBuf,
    pub upstream: SocketAddr,
    pub allowed_peer_uid: u32,
    /// In-flight cap. Over-cap connections are refused immediately rather
    /// than queued in the listener backlog; a fair admission quota is a
    /// separate policy.
    pub max_connections: usize,
}

/// Lock file beside the socket, opened O_NOFOLLOW and held for the listener
/// lifetime. It serializes same-uid startup so stale cleanup and bind cannot
/// race between two candidates.
fn lock_path(socket: &Path) -> io::Result<PathBuf> {
    let name = socket.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "edge connector socket has no file name",
        )
    })?;
    let mut lock_name = name.to_os_string();
    lock_name.push(".lock");
    Ok(socket.with_file_name(lock_name))
}

fn acquire_lock(socket: &Path) -> io::Result<File> {
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    let path = lock_path(socket)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&path)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "edge connector lock is not a regular file",
        ));
    }
    if meta.uid() != uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "edge connector lock is owned by another uid",
        ));
    }
    if meta.mode() & 0o777 != 0o600 {
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    // SAFETY: flock has no memory-safety preconditions; the fd stays open for
    // the returned file's lifetime, which is the listener lifetime here.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::WouldBlock {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                "another edge connector already holds this socket",
            ));
        }
        return Err(err);
    }
    Ok(file)
}

/// Tell a live same-uid listener from a stale socket path. A timeout or any
/// unexpected error is treated as live/uncertain so startup never unlinks a
/// server it cannot prove dead.
async fn socket_is_live(path: &Path) -> io::Result<bool> {
    match tokio::time::timeout(LIVE_SOCKET_PROBE, UnixStream::connect(path)).await {
        Ok(Ok(stream)) => {
            drop(stream);
            Ok(true)
        }
        Ok(Err(err))
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            Ok(false)
        }
        Ok(Err(err)) => Err(err),
        Err(_) => Ok(true),
    }
}

fn ensure_private_parent(path: &Path, uid: u32) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "edge connector socket has no parent directory",
        )
    })?;
    match std::fs::symlink_metadata(parent) {
        Ok(_) => verify_private_dir(parent, uid),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            std::fs::create_dir_all(parent)?;
            std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
            verify_private_dir(parent, uid)
        }
        Err(err) => Err(err),
    }
}

/// Create the private parent if the connector uid has not done so yet, clean
/// only a provably stale socket, then bind the Unix listener with mode 0600.
/// Refuses links, foreign owners, live same-uid listeners, non-sockets and a
/// non-private parent. No process-wide umask is changed: the parent is 0700
/// and owned by this uid, so only this uid can observe the brief bind/chmod
/// window.
pub async fn prepare(config: &ConnectorConfig) -> io::Result<UnixListener> {
    validate_socket_path(&config.socket)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    ensure_private_parent(&config.socket, uid)?;
    match std::fs::symlink_metadata(&config.socket) {
        Ok(meta) => {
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
                    "edge connector path exists and is not a socket",
                ));
            }
            if meta.uid() != uid {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "edge connector path is owned by another uid",
                ));
            }
            if socket_is_live(&config.socket).await? {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    "a live edge connector already owns this socket",
                ));
            }
            // Re-check the inode immediately before unlinking: a
            // non-cooperating same-uid process must not make us delete a
            // freshly bound path.
            let again = std::fs::symlink_metadata(&config.socket)?;
            if again.dev() != meta.dev() || again.ino() != meta.ino() {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    "edge connector socket changed while checking staleness",
                ));
            }
            std::fs::remove_file(&config.socket)?;
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    // Bind and chmod a private temporary path, then atomically publish it at
    // the final name with RENAME_NOREPLACE. The final path therefore never
    // exposes a socket created under the process umask, and a path another
    // same-uid process created in the meantime is never replaced.
    let temp = temp_socket_path(&config.socket)?;
    match std::fs::symlink_metadata(&temp) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_socket() || meta.uid() != uid {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "edge connector temporary path is not a stale socket owned by this uid",
                ));
            }
            if socket_is_live(&temp).await? {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    "a live edge connector owns the temporary path",
                ));
            }
            let again = std::fs::symlink_metadata(&temp)?;
            if again.dev() != meta.dev() || again.ino() != meta.ino() {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    "edge connector temporary socket changed while checking",
                ));
            }
            std::fs::remove_file(&temp)?;
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    let listener = UnixListener::bind(&temp)?;
    let published = (|| -> io::Result<()> {
        std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o600))?;
        let meta = std::fs::symlink_metadata(&temp)?;
        verify_socket_file(&meta, uid)?;
        rename_noreplace(&temp, &config.socket)
    })();
    if let Err(err) = published {
        let _ = std::fs::remove_file(&temp);
        return Err(err);
    }
    let meta = std::fs::symlink_metadata(&config.socket)?;
    if let Err(err) = verify_socket_file(&meta, uid) {
        let _ = std::fs::remove_file(&config.socket);
        return Err(err);
    }
    Ok(listener)
}

/// A short sibling name: `.e<pid>` is shorter than any accepted final socket
/// path, so it cannot introduce a new sun_path limit. The exclusive lock and
/// private parent make a PID collision with a live connector impossible in
/// normal operation; a leftover stale temp is cleaned above.
fn temp_socket_path(socket: &Path) -> io::Result<PathBuf> {
    Ok(socket.with_file_name(format!(".e{}", std::process::id())))
}

fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    let from = std::ffi::CString::new(from.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "temporary path has NUL"))?;
    let to = std::ffi::CString::new(to.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "socket path has NUL"))?;
    // SAFETY: both paths are valid NUL-terminated C strings; renameat2 only
    // reads them.
    let rc = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EEXIST) {
            Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                "edge connector path was created by another process",
            ))
        } else {
            Err(err)
        }
    }
}

/// Serve until the future is dropped: one exclusive startup lock, bounded
/// concurrency, a root-only peer check, the fixed bind handshake, then a
/// fixed-upstream relay. A failed peer, endpoint or upstream closes that one
/// connection; the listener keeps accepting.
pub async fn serve(config: ConnectorConfig) -> io::Result<()> {
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    // Validate/create the private parent before opening anything in it.
    ensure_private_parent(&config.socket, uid)?;
    // Held for the listener lifetime; released by close on drop/abort.
    let _lock = acquire_lock(&config.socket)?;
    let listener = prepare(&config).await?;
    let _guard = SocketGuard::new(&config.socket);
    let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(config.max_connections.max(1)));
    loop {
        let (stream, _) = listener.accept().await?;
        let permit = match sem.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                // Fail fast instead of blocking the accept loop: a saturated
                // connector closes the new peer and keeps existing relays
                // alive. Proxy callers see a transport error, never a stall.
                drop(stream);
                tracing::warn!(
                    cap = config.max_connections,
                    "hosted-edge connector at capacity; refusing a new connection"
                );
                continue;
            }
        };
        let upstream = config.upstream;
        let allowed = config.allowed_peer_uid;
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(err) = relay(stream, upstream, allowed).await {
                tracing::debug!(error = %err, "hosted-edge connector closed a connection");
            }
        });
    }
}

async fn write_bind_reply(
    stream: &mut UnixStream,
    status: u8,
    addr: SocketAddr,
    netns: u64,
) -> io::Result<()> {
    let frame = encode_bind(&BIND_REPLY_MAGIC, status, addr, netns);
    stream.write_all(&frame).await?;
    stream.flush().await
}

async fn relay(
    mut stream: UnixStream,
    upstream: SocketAddr,
    allowed_peer_uid: u32,
) -> io::Result<()> {
    let cred = stream.peer_cred()?;
    if cred.uid() != allowed_peer_uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "connector peer uid {} is not the configured peer",
                cred.uid()
            ),
        ));
    }
    let own_netns = netns_inode().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "connector network namespace is unreadable",
        )
    })?;
    let mut request = [0u8; BIND_FRAME_LEN];
    let read = tokio::time::timeout(BIND_TIMEOUT, stream.read_exact(&mut request)).await;
    let (expected, request_netns) = match read {
        Ok(Ok(_)) => match decode_bind(&request, &BIND_REQUEST_MAGIC) {
            Ok((0, expected, request_netns)) => (expected, request_netns),
            Ok((code, _, request_netns)) => {
                let _ =
                    write_bind_reply(&mut stream, BIND_STATUS_BAD, upstream, request_netns).await;
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("edge connector bind request code {code}"),
                ));
            }
            Err(err) => {
                let _ = write_bind_reply(&mut stream, BIND_STATUS_BAD, upstream, own_netns).await;
                return Err(err);
            }
        },
        Ok(Err(err)) => return Err(err),
        Err(_) => {
            let _ = write_bind_reply(&mut stream, BIND_STATUS_BAD, upstream, own_netns).await;
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "edge connector bind request timed out",
            ));
        }
    };
    if request_netns != own_netns {
        let _ = write_bind_reply(&mut stream, BIND_STATUS_NETNS, upstream, own_netns).await;
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("client netns {request_netns} is not connector netns {own_netns}"),
        ));
    }
    if expected != upstream {
        let _ = write_bind_reply(&mut stream, BIND_STATUS_CONFIG, upstream, own_netns).await;
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("client expects {expected}, connector is configured for {upstream}"),
        ));
    }
    let mut tcp = match connect_upstream(upstream).await {
        Ok(tcp) => tcp,
        Err(err) => {
            let _ = write_bind_reply(&mut stream, BIND_STATUS_CONNECT, upstream, own_netns).await;
            return Err(err);
        }
    };
    let actual = match tcp.peer_addr() {
        Ok(actual) if actual == upstream => actual,
        Ok(actual) => {
            let _ = write_bind_reply(&mut stream, BIND_STATUS_PEER, actual, own_netns).await;
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("edge connector connected to {actual}, not {upstream}"),
            ));
        }
        Err(err) => {
            let _ = write_bind_reply(&mut stream, BIND_STATUS_PEER, upstream, own_netns).await;
            return Err(err);
        }
    };
    write_bind_reply(&mut stream, BIND_STATUS_OK, actual, own_netns).await?;
    // Only after a verified handshake may HTTP bytes flow. A readiness probe
    // closes here; the EOF drops the upstream instead of relaying nothing.
    let mut first = [0u8; 1];
    let read = tokio::time::timeout(HTTP_FIRST_BYTE_TIMEOUT, stream.read(&mut first)).await;
    let n = match read {
        Ok(Ok(0)) => return Ok(()),
        Ok(Ok(n)) => n,
        Ok(Err(err)) => return Err(err),
        // A silent client is still relayed; the upstream connect already
        // happened, and the copy holds the connection as needed.
        Err(_) => 0,
    };
    tcp.set_nodelay(true)?;
    if n > 0 {
        tcp.write_all(&first[..n]).await?;
    }
    copy_bidirectional(&mut stream, &mut tcp).await?;
    Ok(())
}

async fn connect_upstream(upstream: SocketAddr) -> io::Result<TcpStream> {
    match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(upstream)).await {
        Ok(Ok(tcp)) => Ok(tcp),
        Ok(Err(err)) => Err(err),
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "edge connect timed out",
        )),
    }
}

/// Remove the socket on shutdown only when it is still the one this process
/// bound (same device and inode).
struct SocketGuard {
    path: PathBuf,
    dev: u64,
    ino: u64,
}

impl SocketGuard {
    fn new(path: &Path) -> Self {
        let meta = std::fs::symlink_metadata(path).ok();
        Self {
            path: path.to_path_buf(),
            dev: meta.as_ref().map(MetadataExt::dev).unwrap_or(0),
            ino: meta.as_ref().map(MetadataExt::ino).unwrap_or(0),
        }
    }
}

impl Drop for SocketGuard {
    fn drop(&mut self) {
        let Ok(meta) = std::fs::symlink_metadata(&self.path) else {
            return;
        };
        if meta.dev() == self.dev && meta.ino() == self.ino {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::platform::edge_client::{parse_edge_origin, EdgeSocket};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn euid() -> u32 {
        // SAFETY: geteuid has no preconditions and cannot fail.
        unsafe { libc::geteuid() }
    }

    fn private_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }

    async fn wait_for_socket(path: &Path) {
        for _ in 0..200 {
            if std::fs::symlink_metadata(path).is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("connector socket never appeared at {}", path.display());
    }

    /// A loopback echo server: every accepted connection is read to EOF and
    /// written back, then closed, so the test sees exact bytes and half-close.
    async fn echo_server() -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let _ = stream.read_to_end(&mut buf).await;
                    let _ = stream.write_all(&buf).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        addr
    }

    fn connector(socket: PathBuf, upstream: SocketAddr, allowed: u32) -> ConnectorConfig {
        ConnectorConfig {
            socket,
            upstream,
            allowed_peer_uid: allowed,
            max_connections: MAX_CONNECTIONS,
        }
    }

    #[test]
    fn edge_origin_is_exact_loopback_with_an_explicit_port() {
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

    #[tokio::test]
    async fn connector_transits_bytes_and_half_close() {
        let dir = private_dir();
        let socket = dir.path().join("edge.sock");
        let upstream = echo_server().await;
        let path = socket.clone();
        let task = tokio::spawn(async move {
            if let Err(err) = serve(connector(path, upstream, euid())).await {
                eprintln!("connector serve failed: {err}");
            }
        });
        wait_for_socket(&socket).await;
        let cfg = EdgeSocket {
            path: socket.clone(),
            peer_uid: euid(),
            expected: upstream,
        };
        let mut stream = cfg.bind().await.expect("verified connector dial");
        let payload =
            b"GET /ws HTTP/1.1\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n\x00\x01\x02";
        stream.write_all(payload).await.unwrap();
        stream.shutdown().await.unwrap();
        let mut got = Vec::new();
        stream.read_to_end(&mut got).await.unwrap();
        assert_eq!(got, payload);
        task.abort();
    }

    #[tokio::test]
    async fn probe_proves_transit_and_endpoint_reachability() {
        let upstream = echo_server().await;
        let dir = private_dir();
        let socket = dir.path().join("edge.sock");
        let path = socket.clone();
        let task = tokio::spawn(async move {
            if let Err(err) = serve(connector(path, upstream, euid())).await {
                eprintln!("connector serve failed: {err}");
            }
        });
        wait_for_socket(&socket).await;
        let live = EdgeSocket {
            path: socket.clone(),
            peer_uid: euid(),
            expected: upstream,
        };
        live.probe().await.expect("live connector and endpoint");
        task.abort();

        // A second connector whose fixed endpoint is closed answers the same
        // probe with a failure, so the caller cannot cache an earlier permit.
        let dead_dir = private_dir();
        let dead_socket = dead_dir.path().join("edge.sock");
        let path = dead_socket.clone();
        let dead_task = tokio::spawn(async move {
            let upstream: SocketAddr = "127.0.0.1:1".parse().unwrap();
            if let Err(err) = serve(connector(path, upstream, euid())).await {
                eprintln!("connector serve failed: {err}");
            }
        });
        wait_for_socket(&dead_socket).await;
        let dead = EdgeSocket {
            path: dead_socket,
            peer_uid: euid(),
            expected: "127.0.0.1:1".parse().unwrap(),
        };
        assert!(
            dead.probe().await.is_err(),
            "dead endpoint must fail the probe"
        );
        dead_task.abort();
    }

    #[tokio::test]
    async fn connector_fails_closed_when_the_endpoint_is_unreachable() {
        let dir = private_dir();
        let socket = dir.path().join("edge.sock");
        let upstream: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let path = socket.clone();
        let task = tokio::spawn(async move {
            if let Err(err) = serve(connector(path, upstream, euid())).await {
                eprintln!("connector serve failed: {err}");
            }
        });
        wait_for_socket(&socket).await;
        let cfg = EdgeSocket {
            path: socket.clone(),
            peer_uid: euid(),
            expected: upstream,
        };
        assert!(
            cfg.bind().await.is_err(),
            "a dead endpoint must fail the bind handshake"
        );
        task.abort();
    }

    #[tokio::test]
    async fn connector_refuses_a_non_root_peer_unless_configured() {
        let dir = private_dir();
        let socket = dir.path().join("edge.sock");
        let upstream = echo_server().await;
        let other = if euid() == 0 { 1 } else { euid() + 1 };
        let path = socket.clone();
        let task = tokio::spawn(async move {
            if let Err(err) = serve(connector(path, upstream, other)).await {
                eprintln!("connector serve failed: {err}");
            }
        });
        wait_for_socket(&socket).await;
        // The client's own path/peer checks pass (same uid); the connector
        // drops the accepted peer before any byte reaches the upstream.
        let cfg = EdgeSocket {
            path: socket.clone(),
            peer_uid: euid(),
            expected: upstream,
        };
        assert!(
            cfg.bind().await.is_err(),
            "the connector must refuse a non-root peer"
        );
        task.abort();
    }

    #[tokio::test]
    async fn kernel_peer_uid_mismatch_is_refused() {
        let (a, _b) = UnixStream::pair().unwrap();
        let cred = a.peer_cred().unwrap();
        let wrong = if cred.uid() == 0 { 1 } else { cred.uid() + 1 };
        // A fresh kernel read, not a cached path stat.
        let err = verify_peer_for_test(&a, wrong).unwrap_err();
        assert!(err.to_string().contains("peer uid"));
    }

    fn verify_peer_for_test(stream: &UnixStream, uid: u32) -> io::Result<()> {
        let cred = stream.peer_cred()?;
        if cred.uid() != uid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("peer uid {} is not {uid}", cred.uid()),
            ));
        }
        Ok(())
    }

    #[tokio::test]
    async fn open_modes_links_foreign_owners_and_missing_helpers_are_refused() {
        let dir = private_dir();
        let socket = dir.path().join("edge.sock");

        // A symlink is refused even when its target is a valid socket.
        let target = dir.path().join("target.sock");
        let _listener = UnixListener::bind(&target).unwrap();
        std::os::unix::fs::symlink(&target, &socket).unwrap();
        assert!(EdgeSocket {
            path: socket.clone(),
            peer_uid: euid(),
            expected: "127.0.0.1:1".parse().unwrap(),
        }
        .connect()
        .await
        .is_err());
        std::fs::remove_file(&socket).unwrap();

        // A live socket with group/other access is refused before dialing.
        let _listener = UnixListener::bind(&socket).unwrap();
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert!(EdgeSocket {
            path: socket.clone(),
            peer_uid: euid(),
            expected: "127.0.0.1:1".parse().unwrap(),
        }
        .connect()
        .await
        .is_err());
        std::fs::remove_file(&socket).unwrap();

        // Wrong owner (the test cannot chown, so it asks for a foreign uid).
        let _listener = UnixListener::bind(&socket).unwrap();
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
        let wrong = if euid() == 0 { 1 } else { euid() + 1 };
        assert!(EdgeSocket {
            path: socket.clone(),
            peer_uid: wrong,
            expected: "127.0.0.1:1".parse().unwrap(),
        }
        .connect()
        .await
        .is_err());

        // A missing helper is an error, never a fallback dial.
        assert!(EdgeSocket {
            path: dir.path().join("missing.sock"),
            peer_uid: euid(),
            expected: "127.0.0.1:1".parse().unwrap(),
        }
        .connect()
        .await
        .is_err());

        // A parent admitting group/other is refused by the server too.
        std::fs::remove_file(&socket).unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let upstream = echo_server().await;
        assert!(serve(connector(socket, upstream, euid())).await.is_err());
    }

    #[tokio::test]
    async fn bind_handshake_rejects_a_different_configured_endpoint() {
        let dir = private_dir();
        let socket = dir.path().join("edge.sock");
        // The connector's own endpoint is B; it must not accept a client
        // that expects A, and it must not dial B at all.
        let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = upstream.local_addr().unwrap();
        let path = socket.clone();
        let task = tokio::spawn(async move {
            if let Err(err) = serve(connector(path, upstream_addr, euid())).await {
                eprintln!("connector serve failed: {err}");
            }
        });
        wait_for_socket(&socket).await;
        let cfg = EdgeSocket {
            path: socket.clone(),
            peer_uid: euid(),
            expected: "127.0.0.1:9".parse().unwrap(),
        };
        let err = cfg.probe().await.unwrap_err();
        assert!(err.to_string().contains("different endpoint"), "{err}");
        assert!(
            tokio::time::timeout(Duration::from_millis(300), upstream.accept())
                .await
                .is_err(),
            "a mismatched expectation must not open the upstream"
        );
        task.abort();
    }

    #[tokio::test]
    async fn bind_rejects_a_mismatched_live_peer_reply() {
        let dir = private_dir();
        let socket = dir.path().join("edge.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
        let expected: SocketAddr = "127.0.0.1:8091".parse().unwrap();
        let other: SocketAddr = "127.0.0.1:8092".parse().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0u8; BIND_FRAME_LEN];
            stream.read_exact(&mut request).await.unwrap();
            let reply = encode_bind(
                &BIND_REPLY_MAGIC,
                BIND_STATUS_OK,
                other,
                netns_inode().unwrap(),
            );
            stream.write_all(&reply).await.unwrap();
        });
        let cfg = EdgeSocket {
            path: socket.clone(),
            peer_uid: euid(),
            expected,
        };
        let err = cfg.bind().await.unwrap_err();
        assert!(err.to_string().contains("not the expected"), "{err}");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn bind_rejects_a_foreign_netns_reply() {
        let dir = private_dir();
        let socket = dir.path().join("edge.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
        let expected: SocketAddr = "127.0.0.1:8091".parse().unwrap();
        let foreign_netns = netns_inode().unwrap() + 1;
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0u8; BIND_FRAME_LEN];
            stream.read_exact(&mut request).await.unwrap();
            let reply = encode_bind(&BIND_REPLY_MAGIC, BIND_STATUS_OK, expected, foreign_netns);
            stream.write_all(&reply).await.unwrap();
        });
        let cfg = EdgeSocket {
            path: socket.clone(),
            peer_uid: euid(),
            expected,
        };
        let err = cfg.bind().await.unwrap_err();
        assert!(err.to_string().contains("netns"), "{err}");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn connector_refuses_a_request_from_a_foreign_netns_without_dialing() {
        let dir = private_dir();
        let socket = dir.path().join("edge.sock");
        let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = upstream.local_addr().unwrap();
        let path = socket.clone();
        let cfg = connector(path, upstream_addr, euid());
        let task = tokio::spawn(async move {
            if let Err(err) = serve(cfg).await {
                eprintln!("connector serve failed: {err}");
            }
        });
        wait_for_socket(&socket).await;
        let mut client = UnixStream::connect(&socket).await.unwrap();
        let request = encode_bind(
            &BIND_REQUEST_MAGIC,
            0,
            upstream_addr,
            netns_inode().unwrap() + 1,
        );
        client.write_all(&request).await.unwrap();
        let mut reply = [0u8; BIND_FRAME_LEN];
        client.read_exact(&mut reply).await.unwrap();
        let (status, _, _) = decode_bind(&reply, &BIND_REPLY_MAGIC).unwrap();
        assert_eq!(status, BIND_STATUS_NETNS);
        assert!(
            tokio::time::timeout(Duration::from_millis(300), upstream.accept())
                .await
                .is_err(),
            "a foreign-netns request must not dial the upstream"
        );
        task.abort();
    }

    #[tokio::test]
    async fn a_saturated_connector_refuses_new_peers_fast() {
        let dir = private_dir();
        let socket = dir.path().join("edge.sock");
        let upstream = echo_server().await;
        let cfg = ConnectorConfig {
            socket: socket.clone(),
            upstream,
            allowed_peer_uid: euid(),
            max_connections: 1,
        };
        let task = tokio::spawn(async move {
            if let Err(err) = serve(cfg).await {
                eprintln!("connector serve failed: {err}");
            }
        });
        wait_for_socket(&socket).await;
        let client = EdgeSocket {
            path: socket.clone(),
            peer_uid: euid(),
            expected: upstream,
        };
        // Hold the only permit with a handshaken connection and keep it open.
        let first = client.bind().await.expect("first connection");
        let err = tokio::time::timeout(Duration::from_millis(500), client.bind())
            .await
            .expect("over-cap dial must finish quickly")
            .unwrap_err();
        assert!(
            matches!(
                err.kind(),
                io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::BrokenPipe
            ),
            "an over-cap peer must fail fast: {err}"
        );
        drop(first);
        task.abort();
    }

    #[tokio::test]
    async fn a_live_listener_is_never_unlinked_by_a_second_start() {
        let dir = private_dir();
        let socket = dir.path().join("edge.sock");
        let upstream = echo_server().await;
        let path = socket.clone();
        let task = tokio::spawn(async move {
            if let Err(err) = serve(connector(path, upstream, euid())).await {
                eprintln!("connector serve failed: {err}");
            }
        });
        wait_for_socket(&socket).await;

        // Bypass the lock: the direct prepare path must still probe liveness
        // and refuse to unlink a live server.
        let cfg = connector(socket.clone(), upstream, euid());
        let err = prepare(&cfg).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AddrInUse, "{err}");
        // The normal path fails even earlier, on the exclusive lock.
        let err = serve(connector(socket.clone(), upstream, euid()))
            .await
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AddrInUse, "{err}");

        // The original listener is still the one serving the path.
        let client = EdgeSocket {
            path: socket.clone(),
            peer_uid: euid(),
            expected: upstream,
        };
        client.probe().await.expect("live connector must survive");
        task.abort();
    }

    #[tokio::test]
    async fn a_stale_socket_is_replaced_under_the_lock() {
        let dir = private_dir();
        let socket = dir.path().join("edge.sock");
        // Bind and drop a plain listener: the path stays, no process listens.
        drop(UnixListener::bind(&socket).unwrap());
        let upstream = echo_server().await;
        let path = socket.clone();
        let task = tokio::spawn(async move {
            if let Err(err) = serve(connector(path, upstream, euid())).await {
                eprintln!("connector serve failed: {err}");
            }
        });
        let client = EdgeSocket {
            path: socket.clone(),
            peer_uid: euid(),
            expected: upstream,
        };
        // The stale path already exists, so wait for the replacement to be
        // proven by a successful bind handshake rather than by existence.
        let mut last = None;
        for _ in 0..200 {
            match client.probe().await {
                Ok(()) => {
                    last = None;
                    break;
                }
                Err(err) => last = Some(err),
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(last.is_none(), "stale path was replaced: {last:?}");
        task.abort();
    }

    #[tokio::test]
    async fn prepare_refuses_a_foreign_or_non_socket_path() {
        let dir = private_dir();
        let socket = dir.path().join("edge.sock");
        std::fs::write(&socket, b"not a socket").unwrap();
        let upstream = echo_server().await;
        assert!(prepare(&connector(socket.clone(), upstream, euid()))
            .await
            .is_err());
        assert!(std::fs::symlink_metadata(&socket).is_ok(), "never deleted");

        std::fs::remove_file(&socket).unwrap();
        let listed = std::fs::read_dir(dir.path()).unwrap().count();
        assert_eq!(listed, 0);
    }
}
