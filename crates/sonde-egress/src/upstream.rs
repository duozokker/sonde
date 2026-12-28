//! Opening connections: directly, or through an HTTP CONNECT / SOCKS5 upstream.

use crate::{
    guard::{SystemResolver, proxy_url, resolve},
    http,
};
use base64::{Engine as _, prelude::BASE64_STANDARD};
use sonde_proto::{EgressGuard, ErrorCode, ProxyConfig, ProxyScheme, SondeError, SondeResult};
use std::{
    fmt, io,
    net::{IpAddr, SocketAddr},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, BufReader},
    net::{
        TcpStream,
        tcp::{OwnedReadHalf, OwnedWriteHalf},
    },
};
use url::Host;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
/// Head start of each address over the next one.
const STAGGER: Duration = Duration::from_millis(250);

/// A TCP connection with a buffered read side, so bytes read past a head are kept.
pub(crate) struct Conn {
    pub rd: BufReader<OwnedReadHalf>,
    pub wr: OwnedWriteHalf,
}

impl Conn {
    pub(crate) fn new(stream: TcpStream) -> Self {
        let _ = stream.set_nodelay(true);
        let (rd, wr) = stream.into_split();
        Self {
            rd: BufReader::with_capacity(16 * 1024, rd),
            wr,
        }
    }
}

/// A destination that passed the guard.
pub(crate) struct Target {
    pub host: Host<String>,
    pub port: u16,
    /// Never empty.
    pub addrs: Vec<SocketAddr>,
}

/// What an upstream is told to connect to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Dest {
    Name(String, u16),
    Addr(SocketAddr),
}

impl fmt::Display for Dest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Name(name, port) => write!(f, "{name}:{port}"),
            Self::Addr(addr) => addr.fmt(f),
        }
    }
}

impl Target {
    fn dest(&self, by_name: bool) -> Dest {
        match &self.host {
            Host::Domain(name) if by_name => Dest::Name(name.clone(), self.port),
            // Upstreams reach IPv4 more reliably than IPv6.
            _ => Dest::Addr(
                *self
                    .addrs
                    .iter()
                    .find(|a| a.is_ipv4())
                    .unwrap_or(&self.addrs[0]),
            ),
        }
    }
}

pub(crate) struct Upstream {
    pub config: ProxyConfig,
    /// Operator-configured: may live on a private address.
    pub trusted: bool,
    /// Whether an upstream at this address may resolve names itself.
    pub may_resolve: fn(IpAddr) -> bool,
}

impl Upstream {
    /// Connect to the proxy itself. The flag says whether it may be given hostnames.
    async fn dial(&self, guard: &dyn EgressGuard) -> SondeResult<(Conn, bool)> {
        // Checked on every dial: DNS may have changed since `open`.
        let addrs = if self.trusted {
            resolve(&SystemResolver, &proxy_url(&self.config)?).await?
        } else {
            guard.validate_proxy(&self.config).await?.addrs
        };
        let (stream, peer) = dial(&addrs)
            .await
            .map_err(|_| failed("upstream proxy is unreachable"))?;
        Ok((Conn::new(stream), (self.may_resolve)(peer.ip())))
    }

    /// A byte tunnel to `target`.
    pub(crate) async fn tunnel(
        &self,
        guard: &dyn EgressGuard,
        target: &Target,
    ) -> SondeResult<Conn> {
        let (conn, may_resolve) = self.dial(guard).await?;
        self.tunnel_over(conn, may_resolve, target).await
    }

    async fn tunnel_over(
        &self,
        mut conn: Conn,
        may_resolve: bool,
        target: &Target,
    ) -> SondeResult<Conn> {
        let by_name = may_resolve && self.config.scheme != ProxyScheme::Socks5;
        let dest = target.dest(by_name);
        let handshake = async {
            match self.config.scheme {
                ProxyScheme::Http => http_connect(&mut conn, &dest, &self.config).await,
                ProxyScheme::Socks5 | ProxyScheme::Socks5h => {
                    socks5_connect(&mut conn, &dest, &self.config).await
                }
                // Never fall back to sending credentials in the clear.
                ProxyScheme::Https => Err(https_unsupported()),
            }
        };
        tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake)
            .await
            .map_err(|_| SondeError::new(ErrorCode::Timeout, "upstream proxy did not answer"))??;
        Ok(conn)
    }

    /// A connection for one plain HTTP request. With `true` the peer is an HTTP proxy
    /// that expects the absolute URL and [`basic_auth`]; otherwise it is the origin.
    pub(crate) async fn plain(
        &self,
        guard: &dyn EgressGuard,
        target: &Target,
    ) -> SondeResult<(Conn, bool)> {
        let (conn, may_resolve) = self.dial(guard).await?;
        if self.config.scheme == ProxyScheme::Http && may_resolve {
            return Ok((conn, true));
        }
        Ok((self.tunnel_over(conn, may_resolve, target).await?, false))
    }
}

pub(crate) fn https_unsupported() -> SondeError {
    SondeError::invalid(
        "https:// upstream proxies are not supported for browser sessions or on internal addresses",
    )
    .with_fix("Use the provider's http:// or socks5:// endpoint.")
}

pub(crate) async fn direct(target: &Target) -> SondeResult<Conn> {
    let (stream, _) = dial(&target.addrs).await?;
    Ok(Conn::new(stream))
}

/// Race the addresses with a small head start each; the first to connect wins.
async fn dial(addrs: &[SocketAddr]) -> SondeResult<(TcpStream, SocketAddr)> {
    let attempts = addrs.iter().zip(0u32..8).map(|(addr, i)| {
        Box::pin(async move {
            tokio::time::sleep(STAGGER * i).await;
            TcpStream::connect(addr).await.map(|s| (s, *addr))
        })
    });
    match tokio::time::timeout(CONNECT_TIMEOUT, futures_util::future::select_ok(attempts)).await {
        Ok(Ok((connected, _))) => Ok(connected),
        Ok(Err(_)) => Err(SondeError::new(
            ErrorCode::ConnectFailed,
            "destination is unreachable",
        )),
        Err(_) => Err(SondeError::new(
            ErrorCode::Timeout,
            "connecting to the destination timed out",
        )),
    }
}

/// `Proxy-Authorization` value. A secret.
pub(crate) fn basic_auth(proxy: &ProxyConfig) -> Option<String> {
    proxy.has_credentials().then(|| {
        let (user, pass) = credentials(proxy);
        format!("Basic {}", BASE64_STANDARD.encode(format!("{user}:{pass}")))
    })
}

fn credentials(proxy: &ProxyConfig) -> (&str, &str) {
    (
        proxy.username.as_ref().map_or("", |s| s.expose()),
        proxy.password.as_ref().map_or("", |s| s.expose()),
    )
}

async fn http_connect(conn: &mut Conn, dest: &Dest, proxy: &ProxyConfig) -> SondeResult<()> {
    let auth = basic_auth(proxy)
        .map(|v| format!("Proxy-Authorization: {v}\r\n"))
        .unwrap_or_default();
    let request = format!("CONNECT {dest} HTTP/1.1\r\nHost: {dest}\r\n{auth}\r\n");
    conn.wr
        .write_all(request.as_bytes())
        .await
        .map_err(hung_up)?;
    let head = http::read_head(&mut conn.rd).await.map_err(hung_up)?;
    match head.as_deref().and_then(http::response_status) {
        Some(200..=299) => Ok(()),
        Some(407) => Err(bad_credentials()),
        Some(status) => Err(failed(format!(
            "upstream proxy answered CONNECT with {status}"
        ))),
        None => Err(failed("upstream proxy sent no valid HTTP response")),
    }
}

/// RFC 1928 with RFC 1929 username/password.
async fn socks5_connect(conn: &mut Conn, dest: &Dest, proxy: &ProxyConfig) -> SondeResult<()> {
    let with_auth = proxy.has_credentials();
    let greeting: &[u8] = if with_auth { &[5, 2, 0, 2] } else { &[5, 1, 0] };
    conn.wr.write_all(greeting).await.map_err(hung_up)?;
    match read_array(conn).await? {
        [5, 0] => {}
        [5, 2] if with_auth => {
            let (user, pass) = credentials(proxy);
            let mut auth = vec![1];
            push_short(&mut auth, user.as_bytes())?;
            push_short(&mut auth, pass.as_bytes())?;
            conn.wr.write_all(&auth).await.map_err(hung_up)?;
            let [_, status] = read_array(conn).await?;
            if status != 0 {
                return Err(bad_credentials());
            }
        }
        [5, _] => return Err(bad_credentials()),
        _ => return Err(failed("upstream proxy does not speak SOCKS5")),
    }

    let mut request = vec![5, 1, 0];
    let port = match dest {
        Dest::Name(name, port) => {
            request.push(3);
            push_short(&mut request, name.as_bytes())?;
            *port
        }
        Dest::Addr(addr) => {
            match addr.ip() {
                IpAddr::V4(ip) => {
                    request.push(1);
                    request.extend(ip.octets());
                }
                IpAddr::V6(ip) => {
                    request.push(4);
                    request.extend(ip.octets());
                }
            }
            addr.port()
        }
    };
    request.extend(port.to_be_bytes());
    conn.wr.write_all(&request).await.map_err(hung_up)?;

    let [version, reply, _, kind] = read_array(conn).await?;
    match (version, reply) {
        (5, 0) => {}
        (5, 3..=6) => {
            return Err(SondeError::new(
                ErrorCode::ConnectFailed,
                "upstream proxy could not reach the destination",
            ));
        }
        (5, code) => {
            return Err(failed(format!(
                "upstream proxy refused (SOCKS5 code {code})"
            )));
        }
        _ => return Err(failed("upstream proxy does not speak SOCKS5")),
    }
    // The bound address is of no use, but must be consumed.
    let len = match kind {
        1 => 4,
        4 => 16,
        3 => usize::from(read_array::<1>(conn).await?[0]),
        _ => return Err(failed("upstream proxy does not speak SOCKS5")),
    };
    let mut bound = vec![0; len + 2];
    conn.rd.read_exact(&mut bound).await.map_err(hung_up)?;
    Ok(())
}

async fn read_array<const N: usize>(conn: &mut Conn) -> SondeResult<[u8; N]> {
    let mut buf = [0; N];
    conn.rd.read_exact(&mut buf).await.map_err(hung_up)?;
    Ok(buf)
}

fn push_short(out: &mut Vec<u8>, bytes: &[u8]) -> SondeResult<()> {
    let len = u8::try_from(bytes.len())
        .map_err(|_| SondeError::invalid("value too long for a SOCKS5 proxy"))?;
    out.push(len);
    out.extend_from_slice(bytes);
    Ok(())
}

pub(crate) fn failed(message: impl Into<String>) -> SondeError {
    SondeError::new(ErrorCode::ProxyFailed, message)
        .with_fix("Retry, or use a different upstream proxy.")
}
pub(crate) fn bad_credentials() -> SondeError {
    SondeError::new(
        ErrorCode::ProxyFailed,
        "upstream proxy rejected the credentials",
    )
    .with_fix("Check the proxy username and password.")
}
fn hung_up(_: io::Error) -> SondeError {
    failed("upstream proxy closed the connection")
}

#[cfg(test)]
#[path = "upstream_tests.rs"]
mod tests;
