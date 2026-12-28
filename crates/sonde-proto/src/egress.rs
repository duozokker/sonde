//! SSRF guard. Every outbound connection passes through here, Chromium's included.

use crate::{ProxyConfig, SondeConfig, SondeError, SondeResult};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, SocketAddr};
use url::Url;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EgressPolicy {
    /// Allow loopback, private (RFC 1918, ULA), CGNAT and link-local ranges.
    pub allow_private: bool,
    /// Allow cloud metadata endpoints (169.254.169.254, fd00:ec2::254, …).
    /// Independent of `allow_private`; no configuration turns it on.
    pub allow_metadata: bool,
    /// `None` allows every port.
    pub allowed_ports: Option<Vec<u16>>,
    /// Hostnames refused outright, subdomains included.
    pub denied_hosts: Vec<String>,
}

#[allow(clippy::derivable_impls)] // the security defaults should be readable
impl Default for EgressPolicy {
    fn default() -> Self {
        Self {
            allow_private: false,
            allow_metadata: false,
            allowed_ports: None,
            denied_hosts: Vec::new(),
        }
    }
}

impl From<&SondeConfig> for EgressPolicy {
    fn from(c: &SondeConfig) -> Self {
        Self {
            allow_private: c.allow_private_egress,
            ..Self::default()
        }
    }
}

/// A destination whose every address passed the policy.
///
/// Connect only to `addrs`. Resolving `host` again reopens DNS rebinding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidatedAddr {
    pub host: String,
    pub port: u16,
    /// Never empty.
    pub addrs: Vec<SocketAddr>,
}

/// How traffic leaves after validation.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ProxyRoute {
    #[default]
    Direct,
    Upstream(ProxyConfig),
}

impl ProxyRoute {
    /// Request proxy first, then the configured default, then direct.
    pub fn select(request: Option<&ProxyConfig>, default: Option<&ProxyConfig>) -> Self {
        request
            .or(default)
            .cloned()
            .map_or(Self::Direct, Self::Upstream)
    }
}

/// Failures use `ErrorCode::EgressBlocked` (policy) or `DnsFailed` (resolution).
#[async_trait]
pub trait EgressGuard: Send + Sync {
    fn policy(&self) -> &EgressPolicy;

    /// Scheme (http/https/ws/wss), port, host list and literal IPs, including
    /// alternative notations such as `0x7f.1`. Does not touch the network.
    fn validate_url(&self, url: &Url) -> SondeResult<()>;

    /// Must unwrap IPv4-mapped, NAT64 and 6to4 addresses before deciding.
    fn validate_ip(&self, ip: IpAddr) -> SondeResult<()>;

    /// `validate_url`, then resolve; fails if **any** resolved address is refused.
    /// Call again for each redirect hop.
    async fn resolve_and_validate(&self, url: &Url) -> SondeResult<ValidatedAddr>;

    /// Check a proxy that came from a request. Operator-configured proxies skip this.
    async fn validate_proxy(&self, proxy: &ProxyConfig) -> SondeResult<ValidatedAddr> {
        let url = Url::parse(&format!("http://{}:{}/", proxy.host, proxy.port))
            .map_err(|_| SondeError::invalid("invalid proxy host"))?;
        self.resolve_and_validate(&url).await
    }
}

/// Loopback proxy that Chromium is pointed at, so page subresources, WebSockets and
/// redirects obey the same policy. Implemented in `sonde-egress`, used by `sonde-browser`.
#[async_trait]
pub trait EgressProxy: Send + Sync {
    /// Start a listener on 127.0.0.1 that validates each destination, then uses `route`.
    async fn open(&self, route: ProxyRoute) -> SondeResult<EgressProxyEndpoint>;
    /// Stop the listener and drop its connections. Unknown ids are not an error.
    async fn close(&self, id: &str) -> SondeResult<()>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EgressProxyEndpoint {
    pub id: String,
    /// Speaks HTTP proxy with CONNECT, without authentication.
    pub addr: SocketAddr,
}
