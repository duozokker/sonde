//! Live tests: real sockets on loopback, scripted DNS.

use super::*;
use crate::guard::{DefaultEgressGuard, Resolve};
use std::{
    net::SocketAddr,
    sync::atomic::{AtomicUsize, Ordering},
};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

const PAGE: &str = "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: keep-alive\r\n\r\nhello";

/// `origin.test` is the local test server, `rebind.test` turns bad on the second lookup.
struct FakeDns(AtomicUsize);

#[async_trait]
impl Resolve for FakeDns {
    async fn lookup(&self, host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        let ip = match host {
            "origin.test" => [127, 0, 0, 1],
            "metadata.test" => [169, 254, 169, 254],
            "rebind.test" if self.0.fetch_add(1, Ordering::SeqCst) == 0 => [127, 0, 0, 1],
            "rebind.test" => [127, 0, 0, 2],
            _ => return Err(io::Error::other("no such host")),
        };
        Ok(vec![(ip, port).into()])
    }
}

/// A server that records what it receives. `reply` runs once per request head.
struct Server {
    addr: SocketAddr,
    seen: UnboundedReceiver<String>,
}

impl Server {
    /// Answers every request with `reply` and leaves the connection open.
    async fn start(reply: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, seen) = unbounded_channel();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let tx = tx.clone();
                tokio::spawn(async move {
                    let mut c = Conn::new(stream);
                    while let Ok(Some(head)) = http::read_head(&mut c.rd).await {
                        let _ = tx.send(String::from_utf8(head).unwrap());
                        c.wr.write_all(reply.as_bytes()).await.unwrap();
                    }
                });
            }
        });
        Self { addr, seen }
    }
    async fn next(&mut self) -> String {
        let next = tokio::time::timeout(Duration::from_secs(5), self.seen.recv());
        next.await.expect("server saw nothing").unwrap()
    }
    fn untouched(&mut self) -> bool {
        self.seen.try_recv().is_err()
    }
}

/// An upstream proxy that accepts CONNECT and then tunnels to `origin`, recording heads.
async fn http_upstream(origin: SocketAddr) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, seen) = unbounded_channel();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let tx = tx.clone();
            tokio::spawn(async move {
                let mut c = Conn::new(stream);
                let head = http::read_head(&mut c.rd).await.unwrap().unwrap();
                let connect = head.starts_with(b"CONNECT");
                let _ = tx.send(String::from_utf8(head).unwrap());
                if !connect {
                    return c.wr.write_all(PAGE.as_bytes()).await.unwrap();
                }
                c.wr.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
                let mut o = Conn::new(TcpStream::connect(origin).await.unwrap());
                tokio::select! {
                    _ = pipe(&mut c.rd, &mut o.wr) => {}
                    _ = pipe(&mut o.rd, &mut c.wr) => {}
                }
            });
        }
    });
    Server { addr, seen }
}

fn proxy_allowing(addrs: &[SocketAddr]) -> LocalEgressProxy {
    let guard = DefaultEgressGuard::default().with_resolver(FakeDns(AtomicUsize::new(0)));
    let guard = addrs.iter().fold(guard, |g, a| g.allow_addr(*a));
    LocalEgressProxy::new(Arc::new(guard))
}
fn upstream_url(addr: SocketAddr) -> ProxyConfig {
    ProxyConfig::parse(&format!("http://user:hunter2@{addr}")).unwrap()
}

/// Send raw bytes, return everything until the proxy closes.
async fn exchange(proxy: SocketAddr, raw: &str) -> String {
    let mut s = TcpStream::connect(proxy).await.unwrap();
    s.write_all(raw.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    let read = tokio::time::timeout(Duration::from_secs(10), async {
        // Stop at the end of the page: a tunnelled origin keeps the connection open.
        while !out.ends_with(b"hello") {
            if s.read_buf(&mut out).await.unwrap_or(0) == 0 {
                break;
            }
        }
    });
    read.await.expect("proxy did not answer");
    String::from_utf8(out).unwrap()
}
async fn get(proxy: SocketAddr, url: &str) -> String {
    exchange(proxy, &format!("GET {url} HTTP/1.1\r\nHost: x\r\n\r\n")).await
}
/// CONNECT, then a request through the tunnel.
async fn tunnel(proxy: SocketAddr, authority: &str) -> String {
    let raw =
        format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\nGET / HTTP/1.1\r\n\r\n");
    exchange(proxy, &raw).await
}

#[tokio::test]
async fn internal_destinations_are_refused_and_never_contacted() {
    let mut secret = Server::start(PAGE).await;
    let port = secret.addr.port();
    let egress = proxy_allowing(&[]);
    let addr = egress.open(ProxyRoute::Direct).await.unwrap().addr;
    assert!(addr.ip().is_loopback());

    for host in [
        "127.0.0.1",
        "localhost",
        "0.0.0.0",
        "0x7f.1",
        "2130706433",
        "[::1]",
        "[::ffff:127.0.0.1]",
        "[::ffff:7f00:1]",
        "169.254.169.254",
        "[::ffff:169.254.169.254]",
        "origin.test",
        "metadata.test",
        "10.0.0.1",
        "[fd00:ec2::254]",
    ] {
        let connect = tunnel(addr, &format!("{host}:{port}")).await;
        assert!(
            connect.starts_with("HTTP/1.1 403 "),
            "CONNECT {host}: {connect}"
        );
        assert!(connect.contains("egress_blocked"));
        let plain = get(addr, &format!("http://{host}:{port}/latest/meta-data/")).await;
        assert!(plain.starts_with("HTTP/1.1 403 "), "GET {host}: {plain}");
    }
    let own_port = get(addr, &format!("http://{addr}/")).await;
    assert!(own_port.starts_with("HTTP/1.1 403 "));
    assert!(secret.untouched());
}

#[tokio::test]
async fn allowlisted_server_is_reachable_both_ways() {
    let mut origin = Server::start(PAGE).await;
    let egress = proxy_allowing(&[origin.addr]);
    let addr = egress.open(ProxyRoute::Direct).await.unwrap().addr;
    let port = origin.addr.port();

    for host in ["127.0.0.1", "origin.test"] {
        let out = tunnel(addr, &format!("{host}:{port}")).await;
        assert_eq!(
            out,
            format!("HTTP/1.1 200 Connection Established\r\n\r\n{PAGE}")
        );
        assert_eq!(origin.next().await, "GET / HTTP/1.1\r\n\r\n");
    }
    let out = get(addr, &format!("http://origin.test:{port}/a?b=1#c")).await;
    // The origin asked for keep-alive; the browser must be told to close.
    assert_eq!(
        out,
        "HTTP/1.1 200 OK\r\ncontent-length: 5\r\nconnection: close\r\n\r\nhello"
    );
    let seen = origin.next().await;
    assert_eq!(
        seen,
        format!("GET /a?b=1 HTTP/1.1\r\nHost: origin.test:{port}\r\nconnection: close\r\n\r\n")
    );
}

#[tokio::test]
async fn second_request_on_a_connection_goes_nowhere() {
    let mut origin = Server::start(PAGE).await;
    let egress = proxy_allowing(&[origin.addr]);
    let addr = egress.open(ProxyRoute::Direct).await.unwrap().addr;
    let first = format!("GET http://{}/1 HTTP/1.1\r\n\r\n", origin.addr);
    let second = "GET http://other.example/2 HTTP/1.1\r\nCookie: for-other\r\n\r\n";
    let out = exchange(addr, &format!("{first}{second}")).await;
    assert_eq!(out.matches("HTTP/1.1 200").count(), 1);
    assert!(origin.next().await.starts_with("GET /1 "));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(origin.untouched());
}

#[tokio::test]
async fn dns_answers_are_checked_per_connection() {
    let mut origin = Server::start(PAGE).await;
    let egress = proxy_allowing(&[origin.addr]);
    let addr = egress.open(ProxyRoute::Direct).await.unwrap().addr;
    let authority = format!("rebind.test:{}", origin.addr.port());
    assert!(tunnel(addr, &authority).await.ends_with("hello"));
    origin.next().await;
    assert!(tunnel(addr, &authority).await.starts_with("HTTP/1.1 403 "));
}

#[tokio::test]
async fn malformed_and_foreign_requests_are_refused() {
    let egress = proxy_allowing(&[]);
    let addr = egress.open(ProxyRoute::Direct).await.unwrap().addr;
    for (raw, status) in [
        ("GET / HTTP/1.1\r\n\r\n", 400),
        ("GET https://example.com/ HTTP/1.1\r\n\r\n", 400),
        ("GET file:///etc/passwd HTTP/1.1\r\n\r\n", 403),
        ("GET ftp://example.com/ HTTP/1.1\r\n\r\n", 403),
        ("CONNECT example.com HTTP/1.1\r\n\r\n", 400),
        ("CONNECT 8.8.8.8:80@127.0.0.1:80 HTTP/1.1\r\n\r\n", 400),
        ("CONNECT http://127.0.0.1:80 HTTP/1.1\r\n\r\n", 400),
        ("CONNECT 8.8.8.8:0 HTTP/1.1\r\n\r\n", 403),
        ("CONNECT unknown.test:443 HTTP/1.1\r\n\r\n", 502),
        ("\u{16}\u{3}\u{1} tls hello\r\n\r\n", 400),
        ("GET http://a/ HTTP/1.1\r\nHost: a\r\nBro", 0),
    ] {
        if status == 0 {
            // Client gives up mid-head: nothing to answer, and the proxy lives on.
            let mut s = TcpStream::connect(addr).await.unwrap();
            s.write_all(raw.as_bytes()).await.unwrap();
            continue;
        }
        let out = exchange(addr, raw).await;
        assert!(
            out.starts_with(&format!("HTTP/1.1 {status} ")),
            "{raw:?}: {out}"
        );
    }
}

#[tokio::test]
async fn request_bodies_arrive_and_origin_logins_do_not_come_back() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut c = Conn::new(listener.accept().await.unwrap().0);
        let head = http::read_head(&mut c.rd).await.unwrap().unwrap();
        assert!(
            String::from_utf8(head)
                .unwrap()
                .contains("transfer-encoding: chunked")
        );
        c.wr.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
            .await
            .unwrap();
        let mut body = [0; 13];
        c.rd.read_exact(&mut body).await.unwrap();
        assert_eq!(&body, b"3\r\nabc\r\n0\r\n\r\n");
        c.wr.write_all(PAGE.as_bytes()).await.unwrap();
        let mut c = Conn::new(listener.accept().await.unwrap().0);
        let challenge = b"HTTP/1.1 407 Login\r\nProxy-Authenticate: Basic realm=x\r\n\r\n";
        c.wr.write_all(challenge).await.unwrap();
        let _ = c.rd.read_to_end(&mut Vec::new()).await;
    });
    let egress = proxy_allowing(&[origin]);
    let addr = egress.open(ProxyRoute::Direct).await.unwrap().addr;
    let post = format!(
        "POST http://{origin}/ HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n"
    );
    let out = exchange(addr, &post).await;
    assert!(
        out.starts_with("HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK") && out.ends_with("hello")
    );
    let out = get(addr, &format!("http://{origin}/")).await;
    assert!(
        out.starts_with("HTTP/1.1 502 ") && !out.contains("realm"),
        "{out}"
    );
    server.await.unwrap();
}

#[tokio::test]
async fn http_upstream_gets_login_and_name_or_pinned_address() {
    let mut origin = Server::start(PAGE).await;
    let mut up = http_upstream(origin.addr).await;
    let port = origin.addr.port();
    let login = "Basic dXNlcjpodW50ZXIy";

    // An upstream inside our network must not resolve names itself.
    let egress = proxy_allowing(&[origin.addr]).with_trusted_proxies([upstream_url(up.addr)]);
    let route = ProxyRoute::Upstream(upstream_url(up.addr));
    let addr = egress.open(route.clone()).await.unwrap().addr;
    assert!(
        tunnel(addr, &format!("origin.test:{port}"))
            .await
            .ends_with("hello")
    );
    let seen = up.next().await;
    assert!(seen.starts_with(&format!("CONNECT 127.0.0.1:{port} ")) && seen.contains(login));
    assert!(
        get(addr, &format!("http://origin.test:{port}/x"))
            .await
            .ends_with("hello")
    );
    assert!(
        up.next()
            .await
            .starts_with(&format!("CONNECT 127.0.0.1:{port} "))
    );
    assert_eq!(origin.next().await, "GET / HTTP/1.1\r\n\r\n");
    let seen = origin.next().await;
    assert!(seen.contains(&format!("Host: origin.test:{port}")));
    assert!(!seen.to_lowercase().contains("proxy-authorization"));

    // A public one gets the hostname and absolute URLs.
    let mut egress = proxy_allowing(&[origin.addr]).with_trusted_proxies([upstream_url(up.addr)]);
    egress.may_resolve = |_| true;
    let addr = egress.open(route).await.unwrap().addr;
    assert!(
        tunnel(addr, &format!("origin.test:{port}"))
            .await
            .ends_with("hello")
    );
    assert!(
        up.next()
            .await
            .starts_with(&format!("CONNECT origin.test:{port} "))
    );
    assert!(
        get(addr, &format!("http://origin.test:{port}/x?y"))
            .await
            .ends_with("hello")
    );
    let seen = up.next().await;
    assert!(seen.starts_with(&format!("GET http://origin.test:{port}/x?y HTTP/1.1\r\n")));
    assert!(seen.contains(login));

    // The guard still comes first: the upstream never hears of refused destinations.
    for host in ["127.0.0.1:1", "169.254.169.254:80", "metadata.test:80"] {
        assert!(tunnel(addr, host).await.starts_with("HTTP/1.1 403 "));
        assert!(
            get(addr, &format!("http://{host}/"))
                .await
                .starts_with("HTTP/1.1 403 ")
        );
    }
    assert!(up.untouched());
}

#[tokio::test]
async fn socks5_upstream_carries_a_tunnel() {
    let origin = Server::start(PAGE).await;
    for (scheme, by_name) in [("socks5", false), ("socks5h", true)] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = format!("{scheme}://u:p@{}", listener.local_addr().unwrap());
        let config = ProxyConfig::parse(&config).unwrap();
        let (target, port) = (origin.addr, origin.addr.port());
        let server = tokio::spawn(async move {
            let mut c = Conn::new(listener.accept().await.unwrap().0);
            let mut expect = async |bytes: &[u8], reply: &[u8]| {
                let mut got = vec![0; bytes.len()];
                c.rd.read_exact(&mut got).await.unwrap();
                assert_eq!(got, bytes);
                c.wr.write_all(reply).await.unwrap();
            };
            expect(&[5, 2, 0, 2], &[5, 2]).await;
            expect(b"\x01\x01u\x01p", &[1, 0]).await;
            let mut request = if by_name {
                b"\x05\x01\x00\x03\x0borigin.test".to_vec()
            } else {
                vec![5, 1, 0, 1, 127, 0, 0, 1]
            };
            request.extend(port.to_be_bytes());
            expect(&request, &[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await;
            let mut o = Conn::new(TcpStream::connect(target).await.unwrap());
            tokio::select! {
                _ = pipe(&mut c.rd, &mut o.wr) => {}
                _ = pipe(&mut o.rd, &mut c.wr) => {}
            }
        });
        let mut egress = proxy_allowing(&[origin.addr]).with_trusted_proxies([config.clone()]);
        egress.may_resolve = |_| true;
        let addr = egress
            .open(ProxyRoute::Upstream(config))
            .await
            .unwrap()
            .addr;
        // Plain HTTP goes through the same SOCKS tunnel.
        let out = get(addr, &format!("http://origin.test:{port}/")).await;
        assert!(out.ends_with("hello"), "{scheme}: {out}");
        server.await.unwrap();
    }
}

#[tokio::test]
async fn untrusted_upstreams_must_be_public_and_errors_stay_clean() {
    let up = Server::start("HTTP/1.1 407 Login\r\n\r\n").await;
    let egress = proxy_allowing(&[]);
    let route = ProxyRoute::Upstream(upstream_url(up.addr));
    let error = egress.open(route.clone()).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::EgressBlocked);
    assert!(!format!("{error:?}").contains("hunter2"));

    let tls = ProxyConfig::parse("https://u:hunter2@8.8.8.8:443").unwrap();
    let error = egress.open(ProxyRoute::Upstream(tls)).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    assert!(!format!("{error:?}").contains("hunter2"));

    let egress = egress.with_trusted_proxies([upstream_url(up.addr)]);
    let addr = egress.open(route).await.unwrap().addr;
    let out = tunnel(addr, "8.8.8.8:443").await;
    assert!(out.starts_with("HTTP/1.1 502 ") && out.contains("rejected the credentials"));
    assert!(!out.contains("hunter2") && !out.contains("dXNlcjpodW50ZXIy"));
}

/// An open tunnel, for watching it die.
async fn hold(proxy: SocketAddr, origin: SocketAddr) -> TcpStream {
    let mut s = TcpStream::connect(proxy).await.unwrap();
    s.write_all(format!("CONNECT {origin} HTTP/1.1\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut ok = [0; 39];
    s.read_exact(&mut ok).await.unwrap();
    assert!(ok.starts_with(b"HTTP/1.1 200 "));
    s
}
async fn is_closed(s: &mut TcpStream) -> bool {
    let mut byte = [0; 1];
    let read = tokio::time::timeout(Duration::from_secs(5), s.read(&mut byte));
    matches!(read.await, Ok(Ok(0) | Err(_)))
}

#[tokio::test]
async fn routes_switch_on_a_live_port_without_touching_others() {
    let origin = Server::start(PAGE).await;
    let mut up = http_upstream(origin.addr).await;
    let egress = proxy_allowing(&[origin.addr]).with_trusted_proxies([upstream_url(up.addr)]);
    let a = egress.open(ProxyRoute::Direct).await.unwrap();
    let b = egress.open(ProxyRoute::Direct).await.unwrap();
    assert!(a.id != b.id && a.addr != b.addr);
    let (mut on_a, mut on_b) = (
        hold(a.addr, origin.addr).await,
        hold(b.addr, origin.addr).await,
    );

    let route = ProxyRoute::Upstream(upstream_url(up.addr));
    egress.set_route(&a.id, route).await.unwrap();
    assert!(is_closed(&mut on_a).await);
    assert!(up.untouched());
    assert!(
        tunnel(a.addr, &origin.addr.to_string())
            .await
            .ends_with("hello")
    );
    assert!(up.next().await.starts_with("CONNECT "));

    on_b.write_all(b"GET / HTTP/1.1\r\n\r\n").await.unwrap();
    let mut page = vec![0; PAGE.len()];
    on_b.read_exact(&mut page).await.unwrap();
    assert!(up.untouched());

    // A refused route changes nothing.
    let bad = ProxyRoute::Upstream(ProxyConfig::parse("http://10.0.0.1:1").unwrap());
    assert!(egress.set_route(&b.id, bad).await.is_err());
    on_b.write_all(b"GET / HTTP/1.1\r\n\r\n").await.unwrap();
    on_b.read_exact(&mut page).await.unwrap();
    let missing = egress.set_route("nope", ProxyRoute::Direct).await;
    assert_eq!(missing.unwrap_err().code, ErrorCode::NotFound);
}

#[tokio::test]
async fn close_and_drop_end_everything() {
    let origin = Server::start(PAGE).await;
    let egress = proxy_allowing(&[origin.addr]);
    let a = egress.open(ProxyRoute::Direct).await.unwrap();
    let b = egress.open(ProxyRoute::Direct).await.unwrap();
    let (mut on_a, mut on_b) = (
        hold(a.addr, origin.addr).await,
        hold(b.addr, origin.addr).await,
    );
    egress.close(&a.id).await.unwrap();
    assert!(TcpStream::connect(a.addr).await.is_err());
    assert!(is_closed(&mut on_a).await);
    egress.close(&a.id).await.unwrap();
    egress.close("unknown").await.unwrap();
    drop(egress);
    assert!(is_closed(&mut on_b).await);
}

#[tokio::test]
async fn tunnels_move_a_lot_of_data_intact() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        let (mut rd, mut wr) = s.split();
        tokio::io::copy(&mut rd, &mut wr).await.unwrap();
    });
    let egress = proxy_allowing(&[origin]);
    let addr = egress.open(ProxyRoute::Direct).await.unwrap().addr;
    let (mut rd, mut wr) = hold(addr, origin).await.into_split();
    let data: Vec<u8> = (0..4_000_000u32).map(|i| (i % 251) as u8).collect();
    let sent = data.clone();
    tokio::spawn(async move {
        wr.write_all(&sent).await.unwrap();
        wr.shutdown().await.unwrap();
    });
    let mut echoed = Vec::new();
    // Ends only if the half-close travels through the proxy and back.
    rd.read_to_end(&mut echoed).await.unwrap();
    assert!(echoed == data);
}

#[tokio::test]
async fn connections_of_another_user_get_no_answer() {
    let mut origin = Server::start(PAGE).await;
    let mut egress = proxy_allowing(&[origin.addr]);
    let url = format!("http://{}/", origin.addr);
    let ours = egress.open(ProxyRoute::Direct).await.unwrap().addr;
    assert!(get(ours, &url).await.ends_with("hello"));
    origin.next().await;

    egress.may_connect = |_, _| false;
    let theirs = egress.open(ProxyRoute::Direct).await.unwrap().addr;
    let mut s = TcpStream::connect(theirs).await.unwrap();
    let _ = s
        .write_all(format!("GET {url} HTTP/1.1\r\n\r\n").as_bytes())
        .await;
    let mut out = Vec::new();
    let read = tokio::time::timeout(Duration::from_secs(10), s.read_to_end(&mut out));
    let _ = read.await.expect("closed at once");
    assert!(out.is_empty(), "{out:?}");
    assert!(origin.untouched());
}
