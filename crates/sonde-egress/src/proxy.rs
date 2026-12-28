//! [`LocalEgressProxy`]: one loopback listener per route.

use crate::{
    guard::proxy_url,
    http::{self, Request, Stop},
    ip, owner,
    upstream::{self, Conn, Target, Upstream},
};
use async_trait::async_trait;
use sonde_proto::{
    EgressGuard, EgressProxy, EgressProxyEndpoint, ErrorCode, ProxyConfig, ProxyRoute, ProxyScheme,
    SondeError, SondeResult, new_id,
};
use std::{
    collections::HashMap,
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4},
    pin::pin,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{mpsc, oneshot},
    task::{JoinHandle, JoinSet},
};
use url::{Host, Position, Url};

/// Marks an answer of the proxy itself, as opposed to one of the site.
pub const ERROR_HEADER: &str = "sonde-egress-error";

const MAX_CONNECTIONS: usize = 1024;
/// Generous, because Chromium opens sockets ahead of need.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(300);
/// How long one direction of a tunnel may outlive the other.
const HALF_CLOSE_GRACE: Duration = Duration::from_secs(60);

type RouteChange = (Route, oneshot::Sender<()>);

/// Loopback HTTP proxy for Chromium. Speaks `CONNECT` and plain HTTP forwarding.
///
/// Each [`EgressProxy::open`] starts its own `127.0.0.1` port with its own route. To
/// give sessions in one warm Chromium different upstreams, pass each its own port as
/// `proxyServer` in `Target.createBrowserContext`, or keep the port and call
/// [`LocalEgressProxy::set_route`]. See the crate docs for the required Chromium flags.
///
/// On Linux only processes of the user it runs as may use it: a route can carry the
/// operator's proxy login. Other systems cannot tell, so keep other users off them.
///
/// Dropping it closes every listener.
pub struct LocalEgressProxy {
    guard: Arc<dyn EgressGuard>,
    trusted: Vec<ProxyConfig>,
    endpoints: Mutex<HashMap<String, Endpoint>>,
    may_resolve: fn(IpAddr) -> bool,
    may_connect: MayConnect,
}

/// Judges a connection by its client and server address.
type MayConnect = fn(SocketAddrV4, SocketAddrV4) -> bool;

/// The listener task ends when `changes` is dropped.
struct Endpoint {
    changes: mpsc::Sender<RouteChange>,
    task: JoinHandle<()>,
}

#[derive(Clone)]
enum Route {
    Direct,
    Upstream(Arc<Upstream>),
}

impl LocalEgressProxy {
    pub fn new(guard: Arc<dyn EgressGuard>) -> Self {
        Self {
            guard,
            trusted: Vec::new(),
            endpoints: Mutex::default(),
            may_resolve: ip::is_public,
            may_connect: owner::is_ours,
        }
    }

    /// Upstreams the operator configured, usually `config.default_proxy.clone()`.
    /// Only these may live on private addresses; any other upstream must pass
    /// [`EgressGuard::validate_proxy`], again on every connection.
    #[must_use]
    pub fn with_trusted_proxies(mut self, proxies: impl IntoIterator<Item = ProxyConfig>) -> Self {
        self.trusted.extend(proxies);
        self
    }

    /// Switch an open endpoint to another route. Its current connections are dropped, so
    /// nothing keeps using the old exit address; Chromium reconnects by itself.
    pub async fn set_route(&self, id: &str, route: ProxyRoute) -> SondeResult<()> {
        let gone = || SondeError::not_found("egress proxy", id);
        let changes = self
            .endpoints()
            .get(id)
            .map(|e| e.changes.clone())
            .ok_or_else(gone)?;
        let route = self.prepare(route).await?;
        let (done, applied) = oneshot::channel();
        changes.send((route, done)).await.map_err(|_| gone())?;
        applied.await.map_err(|_| gone())
    }

    async fn prepare(&self, route: ProxyRoute) -> SondeResult<Route> {
        let ProxyRoute::Upstream(config) = route else {
            return Ok(Route::Direct);
        };
        if config.scheme == ProxyScheme::Https {
            return Err(upstream::https_unsupported());
        }
        let trusted = self.trusted.contains(&config);
        if trusted {
            proxy_url(&config)?;
        } else {
            self.guard.validate_proxy(&config).await?;
        }
        Ok(Route::Upstream(Arc::new(Upstream {
            config,
            trusted,
            may_resolve: self.may_resolve,
        })))
    }

    fn endpoints(&self) -> MutexGuard<'_, HashMap<String, Endpoint>> {
        self.endpoints.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[async_trait]
impl EgressProxy for LocalEgressProxy {
    async fn open(&self, route: ProxyRoute) -> SondeResult<EgressProxyEndpoint> {
        let route = self.prepare(route).await?;
        let no_port =
            |e: io::Error| SondeError::internal(format!("cannot open the egress proxy: {e}"));
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(no_port)?;
        let addr = listener.local_addr().map_err(no_port)?;
        let id = new_id("egress");
        let (changes, rx) = mpsc::channel(1);
        let task = tokio::spawn(accept_loop(
            listener,
            self.guard.clone(),
            route,
            rx,
            self.may_connect,
        ));
        self.endpoints()
            .insert(id.clone(), Endpoint { changes, task });
        Ok(EgressProxyEndpoint { id, addr })
    }

    async fn close(&self, id: &str) -> SondeResult<()> {
        let endpoint = self.endpoints().remove(id);
        if let Some(Endpoint { changes, task }) = endpoint {
            drop(changes);
            let _ = task.await;
        }
        Ok(())
    }
}

async fn accept_loop(
    listener: TcpListener,
    guard: Arc<dyn EgressGuard>,
    mut route: Route,
    mut changes: mpsc::Receiver<RouteChange>,
    may_connect: MayConnect,
) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            change = changes.recv() => {
                let Some((new_route, done)) = change else { break };
                connections.shutdown().await;
                route = new_route;
                let _ = done.send(());
            }
            Some(_) = connections.join_next() => {}
            accepted = listener.accept(), if connections.len() < MAX_CONNECTIONS => match accepted {
                Ok((stream, client)) => {
                    let ours = match (client, stream.local_addr()) {
                        (SocketAddr::V4(client), Ok(SocketAddr::V4(server))) => {
                            may_connect(client, server)
                        }
                        _ => false,
                    };
                    if !ours {
                        tracing::debug!("egress proxy refused another user's connection");
                        continue;
                    }
                    connections.spawn(serve(stream, guard.clone(), route.clone()));
                }
                Err(error) => {
                    // Usually out of file descriptors; retrying at once would spin.
                    tracing::warn!(%error, "egress proxy cannot accept");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
    }
    drop(listener);
    connections.shutdown().await;
}

/// Handle the one request a connection carries.
async fn serve(stream: TcpStream, guard: Arc<dyn EgressGuard>, route: Route) {
    let mut client = Conn::new(stream);
    let head = match tokio::time::timeout(REQUEST_TIMEOUT, http::read_head(&mut client.rd)).await {
        Ok(Ok(Some(head))) => head,
        Ok(Err(e)) if e.kind() == io::ErrorKind::InvalidData => {
            return refuse(client, &SondeError::invalid(e.to_string())).await;
        }
        _ => return,
    };
    let request = match Request::parse(&head) {
        Ok(request) => request,
        Err(why) => return refuse(client, &SondeError::invalid(why)).await,
    };
    if request.method == "CONNECT" {
        connect(client, &request, &*guard, &route).await;
    } else {
        forward(client, &request, &*guard, &route).await;
    }
}

async fn connect(mut client: Conn, request: &Request, guard: &dyn EgressGuard, route: &Route) {
    let opened = async {
        let url = parse_authority(&request.target)?;
        let target = check(guard, &url).await?;
        match route {
            Route::Direct => upstream::direct(&target).await,
            Route::Upstream(up) => up.tunnel(guard, &target).await,
        }
    };
    let mut origin = match opened.await {
        Ok(origin) => origin,
        Err(error) => return refuse(client, &error).await,
    };
    let established = b"HTTP/1.1 200 Connection Established\r\n\r\n";
    if client.wr.write_all(established).await.is_err() {
        return;
    }
    let mut up = pin!(pipe(&mut client.rd, &mut origin.wr));
    let mut down = pin!(pipe(&mut origin.rd, &mut client.wr));
    // An error ends both directions; a clean end leaves the other one time to finish.
    tokio::select! {
        ended = &mut up => if ended.is_ok() {
            let _ = tokio::time::timeout(HALF_CLOSE_GRACE, down).await;
        },
        ended = &mut down => if ended.is_ok() {
            let _ = tokio::time::timeout(HALF_CLOSE_GRACE, up).await;
        },
    }
}

async fn pipe<R, W>(rd: &mut R, wr: &mut W) -> io::Result<()>
where
    R: tokio::io::AsyncBufRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    tokio::io::copy_buf(rd, wr).await?;
    wr.shutdown().await
}

async fn forward(mut client: Conn, request: &Request, guard: &dyn EgressGuard, route: &Route) {
    let opened = async {
        let url = Url::parse(&request.target)
            .map_err(|_| SondeError::invalid("this is a proxy: send an absolute http:// URL"))?;
        guard.validate_url(&url)?;
        if url.scheme() != "http" {
            return Err(SondeError::invalid("use CONNECT for anything but http://"));
        }
        let target = check(guard, &url).await?;
        let (conn, to_proxy) = match route {
            Route::Direct => (upstream::direct(&target).await?, None),
            Route::Upstream(up) => {
                let (conn, is_proxy) = up.plain(guard, &target).await?;
                (conn, is_proxy.then_some(up))
            }
        };
        let host = &url[Position::BeforeHost..Position::AfterPort];
        let path = &url[Position::BeforePath..Position::AfterQuery];
        let head = match to_proxy {
            Some(up) => {
                let auth = upstream::basic_auth(&up.config);
                request.encode(&format!("http://{host}{path}"), host, auth.as_deref())
            }
            None => request.encode(path, host, None),
        };
        Ok((conn, head, to_proxy.is_some()))
    };
    let (mut origin, head, via_proxy) = match opened.await {
        Ok(opened) => opened,
        Err(error) => return refuse(client, &error).await,
    };

    let mut failure = None;
    {
        let (client_rd, client_wr) = (&mut client.rd, &mut client.wr);
        let (origin_rd, origin_wr) = (&mut origin.rd, &mut origin.wr);
        // Completes only when the client is gone.
        let mut upload = pin!(async {
            let sent = match origin_wr.write_all(&head).await {
                Ok(()) => http::relay_body(client_rd, origin_wr, request.body).await,
                Err(_) => Err(Stop::Origin),
            };
            let client_gone = match sent {
                Err(Stop::Client) => true,
                Err(Stop::Origin) => false,
                Ok(()) => client_rd.fill_buf().await.map_or(true, <[u8]>::is_empty),
            };
            if !client_gone {
                std::future::pending::<()>().await;
            }
        });
        let answer = tokio::select! {
            answer = read_answer(origin_rd, client_wr, via_proxy) => answer,
            () = &mut upload => return,
        };
        match answer {
            Ok(head) => {
                let download = async {
                    client_wr.write_all(&head).await?;
                    tokio::io::copy_buf(origin_rd, client_wr).await
                };
                tokio::select! {
                    result = download => if result.is_err() { return },
                    () = &mut upload => return,
                }
            }
            Err(error) => failure = Some(error),
        }
    }
    match failure {
        Some(error) => refuse(client, &error).await,
        None => finish(client).await,
    }
}

/// Read heads until the final one, passing `100 Continue` on. Returns it rewritten.
async fn read_answer<R, W>(origin: &mut R, client: &mut W, via_proxy: bool) -> SondeResult<Vec<u8>>
where
    R: tokio::io::AsyncBufRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    let bad = || {
        SondeError::new(
            ErrorCode::ConnectFailed,
            "destination sent no valid HTTP response",
        )
    };
    let read = async {
        for _ in 0..16 {
            let head = http::read_head(origin).await.ok().flatten();
            let (status, head) =
                http::rewrite_response(&head.ok_or_else(bad)?).map_err(|_| bad())?;
            match status {
                100 => client
                    .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
                    .await
                    .map_err(|_| bad())?,
                102..=199 => {}
                // `Upgrade` was never forwarded.
                101 => return Err(bad()),
                // This proxy has no login. Passing 407 on would let a site ask for one.
                407 if via_proxy => return Err(upstream::bad_credentials()),
                407 => return Err(bad()),
                _ => return Ok(head),
            }
        }
        Err(bad())
    };
    tokio::time::timeout(RESPONSE_TIMEOUT, read)
        .await
        .map_err(|_| SondeError::new(ErrorCode::Timeout, "destination did not answer in time"))?
}

/// The one way to a destination: every request passes the guard here.
async fn check(guard: &dyn EgressGuard, url: &Url) -> SondeResult<Target> {
    let checked = guard.resolve_and_validate(url).await.inspect_err(|e| {
        tracing::debug!(host = url.host_str(), code = %e.code, "egress refused");
    })?;
    let host = url
        .host()
        .ok_or_else(|| SondeError::invalid("URL has no host"))?;
    if checked.addrs.is_empty() {
        return Err(SondeError::new(
            ErrorCode::DnsFailed,
            "host has no addresses",
        ));
    }
    Ok(Target {
        host: match host {
            Host::Domain(name) => Host::Domain(name.to_owned()),
            Host::Ipv4(ip) => Host::Ipv4(ip),
            Host::Ipv6(ip) => Host::Ipv6(ip),
        },
        port: checked.port,
        addrs: checked.addrs,
    })
}

/// `host:port` of a CONNECT request.
fn parse_authority(authority: &str) -> SondeResult<Url> {
    let bad = || SondeError::invalid("CONNECT needs host:port");
    let has_port = authority
        .rsplit_once(':')
        .is_some_and(|(_, port)| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()));
    if !has_port || authority.contains(['/', '\\', '?', '#', '@']) {
        return Err(bad());
    }
    Url::parse(&format!("https://{authority}/")).map_err(|_| bad())
}

/// Answer with an error instead of the page.
async fn refuse(mut client: Conn, error: &SondeError) {
    let reason = match error.http_status() {
        400 => "400 Bad Request",
        403 => "403 Forbidden",
        504 => "504 Gateway Timeout",
        _ => "502 Bad Gateway",
    };
    let body = format!("sonde egress: {error}\n");
    let response = format!(
        "HTTP/1.1 {reason}\r\nContent-Type: text/plain; charset=utf-8\r\n\
         {ERROR_HEADER}: {}\r\n\
         Content-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        error.code.as_str(),
        body.len()
    );
    if client.wr.write_all(response.as_bytes()).await.is_ok() {
        finish(client).await;
    }
}

/// Closing with unread input resets the connection and can destroy the response in
/// flight, so take in what the client is still sending for a moment.
async fn finish(mut client: Conn) {
    if client.wr.shutdown().await.is_ok() {
        let mut rest = client.rd.take(1024 * 1024);
        let mut sink = tokio::io::sink();
        let drain = tokio::io::copy_buf(&mut rest, &mut sink);
        let _ = tokio::time::timeout(Duration::from_secs(1), drain).await;
    }
}

#[cfg(test)]
#[path = "proxy_tests.rs"]
mod tests;
