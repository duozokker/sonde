//! [`DefaultEgressGuard`]: URL, address and DNS checks.

use crate::ip::{IpClass, classify};
use async_trait::async_trait;
use sonde_proto::{
    EgressGuard, EgressPolicy, ErrorCode, ProxyConfig, ProxyScheme, SondeConfig, SondeError,
    SondeResult, ValidatedAddr,
};
use std::{
    io,
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use url::{Host, Url};

const DNS_TIMEOUT: Duration = Duration::from_secs(10);

/// Name lookup, replaceable so tests can script DNS answers.
#[async_trait]
pub(crate) trait Resolve: Send + Sync {
    async fn lookup(&self, host: &str, port: u16) -> io::Result<Vec<SocketAddr>>;
}

pub(crate) struct SystemResolver;

#[async_trait]
impl Resolve for SystemResolver {
    async fn lookup(&self, host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        Ok(tokio::net::lookup_host((host, port)).await?.collect())
    }
}

/// The SSRF guard used by every engine.
pub struct DefaultEgressGuard {
    policy: EgressPolicy,
    /// Normalised form of `policy.denied_hosts`.
    denied_names: Vec<String>,
    denied_ips: Vec<IpAddr>,
    allowed_addrs: Vec<SocketAddr>,
    resolver: Arc<dyn Resolve>,
}

impl Default for DefaultEgressGuard {
    fn default() -> Self {
        Self::new(EgressPolicy::default())
    }
}

impl From<&SondeConfig> for DefaultEgressGuard {
    fn from(config: &SondeConfig) -> Self {
        Self::new(EgressPolicy::from(config))
    }
}

impl DefaultEgressGuard {
    pub fn new(policy: EgressPolicy) -> Self {
        let (mut denied_names, mut denied_ips) = (Vec::new(), Vec::new());
        for entry in &policy.denied_hosts {
            let entry = entry.trim();
            if let Ok(ip) = entry.parse::<IpAddr>() {
                denied_ips.push(ip.to_canonical());
                continue;
            }
            let name = entry.trim_start_matches("*.").trim_matches('.');
            match Host::parse(name) {
                Ok(Host::Domain(name)) => denied_names.push(name),
                Ok(Host::Ipv4(ip)) => denied_ips.push(ip.into()),
                Ok(Host::Ipv6(ip)) => denied_ips.push(IpAddr::from(ip).to_canonical()),
                Err(_) => tracing::warn!("ignoring a denied_hosts entry that is not a hostname"),
            }
        }
        Self {
            policy,
            denied_names,
            denied_ips,
            allowed_addrs: Vec::new(),
            resolver: Arc::new(SystemResolver),
        }
    }

    /// Open one exact private `ip:port`, e.g. an operator's intranet service.
    ///
    /// Other ports on that address stay closed, and so do metadata endpoints and
    /// `denied_hosts`. [`EgressGuard::validate_ip`] knows no port and keeps refusing it.
    #[must_use]
    pub fn allow_addr(mut self, addr: SocketAddr) -> Self {
        self.allowed_addrs.push(canonical(addr));
        self
    }

    #[cfg(test)]
    pub(crate) fn with_resolver(mut self, resolver: impl Resolve + 'static) -> Self {
        self.resolver = Arc::new(resolver);
        self
    }

    fn validate_name(&self, name: &str, port: u16) -> SondeResult<()> {
        // The URL parser has already lowercased and punycoded it.
        let name = name.trim_end_matches('.');
        if self.denied_names.iter().any(|d| is_within(name, d)) {
            return Err(denied());
        }
        let loopback_open = self.policy.allow_private
            || self
                .allowed_addrs
                .iter()
                .any(|a| a.port() == port && a.ip().is_loopback());
        if is_within(name, "localhost") && !loopback_open {
            return Err(private("loopback"));
        }
        if name == "metadata.google.internal" && !self.policy.allow_metadata {
            return Err(metadata());
        }
        Ok(())
    }

    fn validate_addr(&self, addr: SocketAddr) -> SondeResult<()> {
        let ip = addr.ip().to_canonical();
        let exempt = matches!(classify(ip), IpClass::Private(_))
            && self.allowed_addrs.contains(&canonical(addr))
            && !self.denied_ips.contains(&ip);
        if exempt { Ok(()) } else { self.validate_ip(ip) }
    }
}

#[async_trait]
impl EgressGuard for DefaultEgressGuard {
    fn policy(&self) -> &EgressPolicy {
        &self.policy
    }

    fn validate_url(&self, url: &Url) -> SondeResult<()> {
        if !matches!(url.scheme(), "http" | "https" | "ws" | "wss") {
            return Err(blocked("URL scheme refused").with_fix("Use an http or https URL."));
        }
        let host = url
            .host()
            .ok_or_else(|| SondeError::invalid("URL has no host"))?;
        let port = port_of(url);
        let port_allowed = match &self.policy.allowed_ports {
            Some(ports) => ports.contains(&port),
            None => true,
        };
        if port == 0 || !port_allowed {
            return Err(blocked("port refused by the egress policy")
                .with_fix("Use a port the operator allows, usually 80 or 443."));
        }
        match host {
            Host::Domain(name) => self.validate_name(name, port),
            Host::Ipv4(ip) => self.validate_addr((ip, port).into()),
            Host::Ipv6(ip) => self.validate_addr((ip, port).into()),
        }
    }

    fn validate_ip(&self, ip: IpAddr) -> SondeResult<()> {
        let ip = ip.to_canonical();
        if self.denied_ips.contains(&ip) {
            return Err(denied());
        }
        match classify(ip) {
            IpClass::Public => Ok(()),
            IpClass::Metadata if self.policy.allow_metadata => Ok(()),
            IpClass::Metadata => Err(metadata()),
            IpClass::Private(_) if self.policy.allow_private => Ok(()),
            IpClass::Private(kind) => Err(private(kind)),
            IpClass::Reserved(kind) => Err(blocked(format!("{kind} address refused"))
                .with_fix("Use a publicly reachable host.")),
        }
    }

    async fn resolve_and_validate(&self, url: &Url) -> SondeResult<ValidatedAddr> {
        self.validate_url(url)?;
        let addrs = resolve(&*self.resolver, url).await?;
        // One bad address refuses the whole answer: a mix is what rebinding looks like.
        for addr in &addrs {
            self.validate_addr(*addr)?;
        }
        Ok(ValidatedAddr {
            host: url.host_str().unwrap_or_default().to_owned(),
            port: port_of(url),
            addrs,
        })
    }

    async fn validate_proxy(&self, proxy: &ProxyConfig) -> SondeResult<ValidatedAddr> {
        self.resolve_and_validate(&proxy_url(proxy)?).await
    }
}

/// The proxy's address as a URL, after checking that the config can be used at all.
/// Errors never repeat any part of the config: a mangled one may hold a password anywhere.
pub(crate) fn proxy_url(proxy: &ProxyConfig) -> SondeResult<Url> {
    let bad = |why: &str| {
        SondeError::invalid(format!("invalid proxy: {why}"))
            .with_fix("Use http://user:pass@host:port or socks5://user:pass@host:port.")
    };
    let url = Url::parse(&format!("http://{}:{}/", proxy.host, proxy.port))
        .map_err(|_| bad("host is not valid"))?;
    // `host` is a public field, so it can hold more than a host.
    if !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(bad("host is not valid"));
    }
    let username = proxy.username.as_ref().map_or("", |s| s.expose());
    let password = proxy.password.as_ref().map_or("", |s| s.expose());
    match proxy.scheme {
        ProxyScheme::Http | ProxyScheme::Https if username.contains(':') => {
            Err(bad("the username must not contain a colon"))
        }
        ProxyScheme::Socks5 | ProxyScheme::Socks5h
            if username.len() > 255 || password.len() > 255 =>
        {
            Err(bad("SOCKS5 credentials are limited to 255 bytes each"))
        }
        ProxyScheme::Socks5 | ProxyScheme::Socks5h
            if username.is_empty() && !password.is_empty() =>
        {
            Err(bad("SOCKS5 needs a username next to the password"))
        }
        _ => Ok(url),
    }
}

/// Look the URL's host up. Applies no policy. Never returns an empty list.
pub(crate) async fn resolve(resolver: &dyn Resolve, url: &Url) -> SondeResult<Vec<SocketAddr>> {
    let port = port_of(url);
    let name = match url.host() {
        Some(Host::Ipv4(ip)) => return Ok(vec![(ip, port).into()]),
        Some(Host::Ipv6(ip)) => return Ok(vec![canonical((ip, port).into())]),
        Some(Host::Domain(name)) => name,
        None => return Err(SondeError::invalid("URL has no host")),
    };
    let failed = |why: &str| {
        SondeError::new(ErrorCode::DnsFailed, why).with_fix("Check the hostname, then retry.")
    };
    let answer = tokio::time::timeout(DNS_TIMEOUT, resolver.lookup(name, port))
        .await
        .map_err(|_| failed("DNS lookup timed out"))?
        .map_err(|_| failed("host could not be resolved"))?;
    let mut addrs: Vec<SocketAddr> = Vec::with_capacity(answer.len());
    for addr in answer.into_iter().map(canonical) {
        if !addrs.contains(&addr) {
            addrs.push(addr);
        }
    }
    if addrs.is_empty() {
        return Err(failed("host has no addresses"));
    }
    Ok(addrs)
}

fn port_of(url: &Url) -> u16 {
    url.port_or_known_default().unwrap_or(0)
}

/// Rewrite an IPv4-mapped address to plain IPv4; leave the rest, scope ids included.
fn canonical(addr: SocketAddr) -> SocketAddr {
    match addr.ip().to_canonical() {
        ip @ IpAddr::V4(_) => SocketAddr::new(ip, addr.port()),
        IpAddr::V6(_) => addr,
    }
}

/// Whether `name` is `domain` or a subdomain of it.
fn is_within(name: &str, domain: &str) -> bool {
    name.strip_suffix(domain)
        .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
}

fn blocked(message: impl Into<String>) -> SondeError {
    SondeError::new(ErrorCode::EgressBlocked, message)
}
fn denied() -> SondeError {
    blocked("host is on the operator's deny list").with_fix("Use a different host.")
}
fn metadata() -> SondeError {
    blocked("cloud metadata address refused").with_fix("Use a publicly reachable host.")
}
fn private(kind: &str) -> SondeError {
    blocked(format!("{kind} address refused"))
        .with_fix("Use a public URL, or have the operator set allow_private_egress.")
}

#[cfg(test)]
#[path = "guard_tests.rs"]
mod tests;
