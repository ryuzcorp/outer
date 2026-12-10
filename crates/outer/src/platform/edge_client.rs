//! The one HTTP client Outer uses to reach Noite's loopback edge.
//!
//! The proxy forward, the hosted after-live crawl and the move route probe all
//! build a request through [`EdgeHttpClient`], so they share one typed
//! transport and one authority check. Today the transport is direct TCP to
//! the configured loopback `OUTER_NOITE_EDGE`; the Unix connector will add its
//! verified variant here without changing callers.

use std::net::SocketAddr;
use std::time::Duration;

use axum::body::Body;
use hyper::body::Incoming;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;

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

type TcpEdgeClient = Client<HttpConnector, Body>;

/// Shared, cheap-to-clone edge HTTP client. Its requests must address the
/// configured authority, so no caller can choose a different destination.
#[derive(Clone)]
pub struct EdgeHttpClient {
    authority: String,
    tcp: TcpEdgeClient,
}

impl std::fmt::Debug for EdgeHttpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EdgeHttpClient")
            .field("authority", &self.authority)
            .finish()
    }
}

impl EdgeHttpClient {
    pub fn new(edge_base: &str) -> Result<Self, String> {
        let origin = parse_edge_origin(edge_base)?;
        let mut connector = HttpConnector::new();
        connector.enforce_http(true);
        let tcp = Client::builder(TokioExecutor::new())
            .pool_idle_timeout(Duration::from_secs(90))
            .build(connector);
        Ok(Self {
            authority: origin.authority,
            tcp,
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
        self.tcp
            .request(request)
            .await
            .map_err(|err| err.to_string())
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
