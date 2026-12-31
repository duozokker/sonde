mod common;

use common::{Reply, Seen, Server, TestGuard};
use futures_util::future::join_all;
use sonde_fetch::WreqFetcher;
use sonde_proto::{
    BrowserProfile, ChallengeKind, EgressTrust, ErrorCode, FetchRequest, Fetcher, HeaderList,
    HttpMethod, ProxyConfig, Url,
};
use std::{sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

fn fetcher(guard: Arc<TestGuard>) -> WreqFetcher {
    WreqFetcher::new(guard, None).unwrap()
}

/// A guarded fetcher that sees `server` as the public site `site.test`.
fn site(server: &Server) -> (WreqFetcher, Arc<TestGuard>) {
    let guard = TestGuard::with(&[("site.test", server.addr)]);
    (fetcher(guard.clone()), guard)
}

#[tokio::test]
async fn fetches_with_a_browser_fingerprint_and_fills_the_response() {
    let server = Server::start(|_| Reply::html("<h1>Hi</h1>").header("X-A", "1")).await;
    let (fetcher, _) = site(&server);
    let url = server.url_for("site.test", "/p?q=1#frag");
    let got = fetcher.fetch(FetchRequest::new(url.clone())).await.unwrap();

    assert_eq!((got.status, &got.final_url), (200, &url));
    assert_eq!(got.body, "<h1>Hi</h1>");
    assert_eq!(got.content_type(), Some("text/html"));
    assert_eq!(got.headers.get("x-a"), Some("1"));
    assert!(!got.truncated && got.redirects.is_empty() && !got.challenge.is_blocked());

    let seen = &server.seen()[0];
    assert_eq!(
        (seen.method.as_str(), seen.target.as_str()),
        ("GET", "/p?q=1")
    );
    assert!(seen.header("user-agent").unwrap().contains("Chrome/149"));
    assert_eq!(
        seen.header("accept-encoding"),
        Some("gzip, deflate, br, zstd")
    );
    assert_eq!(seen.header("cookie"), None);
}

#[tokio::test]
async fn every_profile_works_and_reuses_its_connection() {
    let server = Server::start(|_| Reply::html("ok")).await;
    let (fetcher, _) = site(&server);
    for (profile, agent) in [
        (BrowserProfile::Chrome149, "Chrome/149"),
        (BrowserProfile::Firefox151, "Firefox/151"),
        (BrowserProfile::Safari26, "Version/26"),
        (BrowserProfile::Raw, "sonde/"),
    ] {
        for _ in 0..2 {
            let mut req = FetchRequest::new(server.url_for("site.test", "/"));
            req.profile = profile;
            assert_eq!(fetcher.fetch(req).await.unwrap().status, 200);
        }
        let seen = server.seen();
        let [.., first, second] = seen.as_slice() else {
            panic!()
        };
        assert!(first.header("user-agent").unwrap().contains(agent));
        assert_eq!(first.connection, second.connection, "{agent}");
    }
}

#[tokio::test]
async fn sends_method_body_and_overriding_headers() {
    let server = Server::start(|_| Reply::new(201, "{}")).await;
    let (fetcher, _) = site(&server);
    let mut req = FetchRequest::new(server.url_for("site.test", "/api"));
    req.method = HttpMethod::Post;
    req.body = Some("{\"a\":1}".into());
    req.headers = HeaderList::from_iter([
        ("Content-Type", "application/json"),
        ("User-Agent", "custom"),
        ("Host", "other.test"),
        ("Content-Length", "1"),
    ]);
    assert_eq!(fetcher.fetch(req).await.unwrap().status, 201);

    let seen = &server.seen()[0];
    assert_eq!(
        (seen.method.as_str(), seen.body.as_str()),
        ("POST", "{\"a\":1}")
    );
    assert_eq!(seen.header("user-agent"), Some("custom"));
    assert_eq!(seen.header("content-type"), Some("application/json"));
    assert!(seen.header("host").unwrap().starts_with("site.test"));
}

#[tokio::test]
async fn decompresses_gzip_brotli_and_zstd() {
    const GZIP: &str =
        "1f8b08000000000000034bcecf2d284a2d2e4e4d512848acccc94f4c0100241ad8d512000000";
    const BROTLI: &str = "8b0880636f6d70726573736564207061796c6f616403";
    const ZSTD: &str = "28b52ffd2412910000636f6d70726573736564207061796c6f6164ea65b8a9";
    let server = Server::start(|seen| {
        let (hex, encoding) = match seen.target.as_str() {
            "/gzip" => (GZIP, "gzip"),
            "/br" => (BROTLI, "br"),
            _ => (ZSTD, "zstd"),
        };
        let bytes = (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect::<Vec<_>>();
        Reply::new(200, bytes).header("Content-Encoding", encoding)
    })
    .await;
    let (fetcher, _) = site(&server);
    for path in ["/gzip", "/br", "/zstd"] {
        let req = FetchRequest::new(server.url_for("site.test", path));
        let got = fetcher.fetch(req).await.unwrap();
        assert_eq!(got.body, "compressed payload", "{path}");
        // The limit counts decompressed bytes.
        let mut req = FetchRequest::new(server.url_for("site.test", path));
        req.max_bytes = 10;
        let got = fetcher.fetch(req).await.unwrap();
        assert_eq!(
            (got.body.as_ref(), got.truncated),
            (&b"compressed"[..], true)
        );
    }
    // A HEAD reply names an encoding but has no body to decode.
    let mut req = FetchRequest::new(server.url_for("site.test", "/gzip"));
    req.method = HttpMethod::Head;
    assert!(fetcher.fetch(req).await.unwrap().body.is_empty());
}

#[tokio::test]
async fn caps_the_body() {
    let server = Server::start(|_| Reply::new(200, vec![b'x'; 300_000])).await;
    let (fetcher, _) = site(&server);
    for (max, len, truncated) in [
        (1000, 1000, true),
        (0, 0, true),
        (299_999, 299_999, true),
        (300_000, 300_000, false),
        (usize::MAX, 300_000, false),
    ] {
        let mut req = FetchRequest::new(server.url_for("site.test", "/big"));
        req.max_bytes = max;
        let got = fetcher.fetch(req).await.unwrap();
        assert_eq!((got.body.len(), got.truncated), (len, truncated), "{max}");
    }
}

#[tokio::test]
async fn times_out_as_a_whole() {
    let slow = Duration::from_secs(30);
    let server = Server::start(move |_| Reply::html("late").delayed(slow)).await;
    let (fetcher, _) = site(&server);
    let mut req = FetchRequest::new(server.url_for("site.test", "/"));
    req.timeout_ms = 100;
    let error = fetcher.fetch(req).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::Timeout);
}

#[tokio::test]
async fn refuses_private_targets_and_other_schemes() {
    let server = Server::start(|_| Reply::html("secret")).await;
    let fetcher = fetcher(TestGuard::with(&[]));
    for url in [server.url("/"), Url::parse("file:///etc/passwd").unwrap()] {
        let error = fetcher.fetch(FetchRequest::new(url)).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::EgressBlocked);
    }
    assert!(server.seen().is_empty());
}

#[tokio::test]
async fn refuses_a_redirect_to_a_private_address() {
    let internal = Server::start(|_| Reply::html("secret")).await;
    let target = internal.url("/admin").to_string();
    let server = Server::start(move |seen| match seen.target.as_str() {
        "/direct" => Reply::redirect(302, &target),
        "/scheme" => Reply::redirect(302, "gopher://127.0.0.1/"),
        _ => Reply::redirect(302, "/direct"),
    })
    .await;
    let (fetcher, guard) = site(&server);
    for path in ["/direct", "/two-hops", "/scheme"] {
        let req = FetchRequest::new(server.url_for("site.test", path));
        let error = fetcher.fetch(req).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::EgressBlocked, "{path}");
    }
    assert!(internal.seen().is_empty());
    let calls = guard.calls.lock().unwrap();
    assert_eq!(
        *calls,
        [
            "site.test",
            "127.0.0.1",
            "site.test",
            "site.test",
            "127.0.0.1",
            "site.test"
        ]
    );
}

#[tokio::test]
async fn operator_trust_covers_only_the_configured_origin() {
    let other = Server::start(|_| Reply::html("other")).await;
    let elsewhere = other.url("/").to_string();
    let server = Server::start(move |seen| match seen.target.as_str() {
        "/away" => Reply::redirect(302, &elsewhere),
        "/moved" => Reply::redirect(302, "/search"),
        _ => Reply::html("results"),
    })
    .await;
    // The guard refuses everything, and a default proxy must not capture localhost.
    let dead_proxy = ProxyConfig::parse("http://127.0.0.1:1").unwrap();
    let fetcher = WreqFetcher::new(TestGuard::with(&[]), Some(dead_proxy)).unwrap();
    for host in ["127.0.0.1", "localhost"] {
        let mut req = FetchRequest::new(server.url_for(host, "/moved"));
        req.trust = EgressTrust::Operator;
        req.profile = BrowserProfile::Raw;
        assert_eq!(fetcher.fetch(req).await.unwrap().body, "results");
    }
    let mut req = FetchRequest::new(server.url("/away"));
    req.trust = EgressTrust::Operator;
    let error = fetcher.fetch(req).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::EgressBlocked);
    assert!(other.seen().is_empty());
}

#[tokio::test]
async fn untrusted_requests_cannot_reuse_operator_connections() {
    let server = Server::start(|_| Reply::html("ok")).await;
    let fetcher = fetcher(TestGuard::with(&[]));
    let mut req = FetchRequest::new(server.url("/"));
    req.trust = EgressTrust::Operator;
    fetcher.fetch(req).await.unwrap();
    let error = fetcher
        .fetch(FetchRequest::new(server.url("/")))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::EgressBlocked);
    assert_eq!(server.seen().len(), 1);
}

#[tokio::test]
async fn follows_redirects_up_to_the_limit() {
    let server = Server::start(|seen| {
        let hop: u32 = seen.target[1..].parse().unwrap();
        Reply::redirect(302, &format!("/{}", hop + 1))
    })
    .await;
    let (fetcher, _) = site(&server);
    for limit in [0, 3] {
        let mut req = FetchRequest::new(server.url_for("site.test", "/0"));
        req.max_redirects = limit;
        let got = fetcher.fetch(req).await.unwrap();
        assert_eq!(got.status, 302);
        assert_eq!(got.redirects.len(), usize::from(limit));
        assert_eq!(got.final_url.path(), format!("/{limit}"));
    }
    // Redirect bodies are drained, so one connection serves the whole chain.
    assert!(server.seen().iter().all(|s| s.connection == 0));
}

#[tokio::test]
async fn cross_origin_redirects_drop_credentials_and_post_becomes_get() {
    let target = Server::start(|_| Reply::html("done")).await;
    let next = target.url_for("other.test", "/in").to_string();
    let server = Server::start(move |seen| match seen.target.as_str() {
        "/same" => Reply::redirect(307, "/hop"),
        _ => Reply::redirect(302, &next),
    })
    .await;
    let guard = TestGuard::with(&[("site.test", server.addr), ("other.test", target.addr)]);
    let mut url = server.url_for("site.test", "/same");
    url.set_username("me").unwrap();
    url.set_password(Some("hunter2")).unwrap();
    let mut req = FetchRequest::new(url);
    req.method = HttpMethod::Post;
    req.body = Some("x=1".into());
    req.headers = HeaderList::from_iter([
        ("Cookie", "session=1"),
        ("X-Api-Key", "k"),
        ("X-Trace", "t"),
        ("Content-Type", "text/plain"),
    ]);
    let got = fetcher(guard).fetch(req).await.unwrap();
    assert!(!format!("{got:?}").contains("hunter2"));

    let first = server.seen();
    assert_eq!(first.len(), 2);
    for seen in &first {
        assert_eq!((seen.method.as_str(), seen.body.as_str()), ("POST", "x=1"));
        assert_eq!(seen.header("cookie"), Some("session=1"));
        assert_eq!(seen.header("authorization"), Some("Basic bWU6aHVudGVyMg=="));
    }
    let last = &target.seen()[0];
    assert_eq!((last.method.as_str(), last.body.as_str()), ("GET", ""));
    for gone in ["cookie", "authorization", "x-api-key", "content-type"] {
        assert_eq!(last.header(gone), None, "{gone}");
    }
    assert_eq!(last.header("x-trace"), Some("t"));
}

#[tokio::test]
async fn redirect_cookies_are_opt_in_and_never_shared() {
    let server = Server::start(|seen| match seen.target.as_str() {
        "/in" => Reply::redirect(302, "/out").header("Set-Cookie", "gate=1; Path=/"),
        _ => Reply::html("ok"),
    })
    .await;
    let (plain, guard) = site(&server);
    let keeping = fetcher(guard).with_redirect_cookies(true);
    let fetch = |f, path| Fetcher::fetch(f, FetchRequest::new(server.url_for("site.test", path)));
    fetch(&plain, "/in").await.unwrap();
    fetch(&keeping, "/in").await.unwrap();
    fetch(&keeping, "/out").await.unwrap();
    let cookies: Vec<_> = server
        .seen()
        .iter()
        .filter(|s| s.target == "/out")
        .map(|s| s.header("cookie").map(str::to_owned))
        .collect();
    assert_eq!(cookies, [None, Some("gate=1".to_owned()), None]);
}

#[tokio::test]
async fn http_proxy_receives_credentials_and_errors_hide_them() {
    let proxy = Server::start(|seen| match seen.header("proxy-authorization") {
        Some("Basic dXNlcjpwQHNzOncvcmQ=") => Reply::html("via proxy"),
        _ => Reply::new(407, ""),
    })
    .await;
    let guard = TestGuard::with(&[("site.test", proxy.addr), ("proxy.test", proxy.addr)]);
    let fetcher = fetcher(guard);
    let port = proxy.addr.port();
    let fetch = |proxy: String, url: &str| {
        let mut req = FetchRequest::new(Url::parse(url).unwrap());
        req.proxy = Some(ProxyConfig::parse(&proxy).unwrap());
        fetcher.fetch(req)
    };

    let good = format!("http://user:p%40ss%3Aw%2Frd@proxy.test:{port}");
    let got = fetch(good, "http://site.test/x").await.unwrap();
    assert_eq!(got.body, "via proxy");
    assert_eq!(proxy.seen()[0].target, "http://site.test/x");

    // Plain HTTP gets a 407 response, HTTPS a refused CONNECT.
    for url in ["http://site.test/", "https://site.test/"] {
        let bad = format!("http://user:hunter2@proxy.test:{port}");
        let error = fetch(bad, url).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::ProxyFailed, "{url}");
        assert!(!format!("{error:?}{error}").contains("hunter2"));
    }
    let connect = proxy.seen().pop().unwrap();
    assert_eq!(
        (connect.method.as_str(), connect.target.as_str()),
        ("CONNECT", "site.test:443")
    );

    // A proxy named by the request passes the guard as well.
    let error = fetch(format!("http://127.0.0.1:{port}"), "http://site.test/")
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::EgressBlocked);
}

/// Given the name, it could look it up again and be led somewhere else.
#[tokio::test]
async fn an_internal_default_proxy_is_told_the_checked_address() {
    let proxy = Server::start(tunnel_to(|_| Reply::html("via default"))).await;
    let config = ProxyConfig::parse(&format!("http://localhost:{}", proxy.addr.port())).unwrap();
    let guard = TestGuard::with(&[("site.test", "192.0.2.1:80".parse().unwrap())]);
    let fetcher = WreqFetcher::new(guard, Some(config)).unwrap();
    for _ in 0..2 {
        let req = FetchRequest::new(Url::parse("http://site.test/").unwrap());
        assert_eq!(fetcher.fetch(req).await.unwrap().body, "via default");
    }
    for seen in proxy.seen() {
        match seen.method.as_str() {
            "CONNECT" => assert_eq!(seen.target, "192.0.2.1:80"),
            _ => assert_eq!(seen.header("host"), Some("site.test")),
        }
    }
    assert!(proxy.seen().iter().any(|s| s.method == "CONNECT"));

    // The operator's own services are not checked, and an internal proxy may resolve them.
    let mut own = FetchRequest::new(Url::parse("http://api.operator.example/").unwrap());
    own.trust = EgressTrust::Operator;
    fetcher.fetch(own).await.unwrap();
    let last = proxy.seen().pop().unwrap();
    assert_eq!(last.target, "http://api.operator.example/");
}

#[tokio::test]
async fn an_internal_proxy_that_fails_is_an_error_and_not_a_page() {
    let proxy = Server::start(|_| Reply::new(403, "no")).await;
    let config = ProxyConfig::parse(&format!("http://localhost:{}", proxy.addr.port())).unwrap();
    let guard = TestGuard::with(&[("site.test", "192.0.2.1:80".parse().unwrap())]);
    let fetcher = WreqFetcher::new(guard, Some(config)).unwrap();
    let req = FetchRequest::new(Url::parse("http://site.test/").unwrap());
    let error = fetcher.fetch(req).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::ProxyFailed);
}

/// An HTTP proxy whose tunnels end at `site` itself.
fn tunnel_to(site: impl Fn(&Seen) -> Reply + Send + Sync + 'static) -> impl Fn(&Seen) -> Reply {
    move |seen| match seen.method.as_str() {
        "CONNECT" => Reply::new(200, ""),
        _ => site(seen),
    }
}

/// SOCKS5 server with user/password auth that forwards one connection to `upstream`
/// and returns the destination address bytes it was asked for.
async fn socks5(upstream: std::net::SocketAddr) -> (u16, tokio::task::JoinHandle<Vec<u8>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        let count = [s.read_u8().await.unwrap(), s.read_u8().await.unwrap()][1];
        let mut methods = vec![0; count.into()];
        s.read_exact(&mut methods).await.unwrap();
        assert!(methods.contains(&2));
        s.write_all(&[5, 2]).await.unwrap();
        assert_eq!(s.read_u8().await.unwrap(), 1);
        for want in ["user", "p@ss"] {
            let mut got = vec![0; s.read_u8().await.unwrap().into()];
            s.read_exact(&mut got).await.unwrap();
            assert_eq!(got, want.as_bytes());
        }
        s.write_all(&[1, 0]).await.unwrap();
        let mut head = [0; 4];
        s.read_exact(&mut head).await.unwrap();
        let len = match head[3] {
            1 => 4,
            _ => s.read_u8().await.unwrap().into(),
        };
        let mut destination = vec![0; len];
        s.read_exact(&mut destination).await.unwrap();
        s.read_u16().await.unwrap();
        s.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await.unwrap();
        let mut target = tokio::net::TcpStream::connect(upstream).await.unwrap();
        let _ = tokio::io::copy_bidirectional(&mut s, &mut target).await;
        destination
    });
    (port, task)
}

#[tokio::test]
async fn socks5_proxies_authenticate_and_resolve_where_asked() {
    let server = Server::start(|_| Reply::html("tunnelled")).await;
    for (scheme, destination) in [("socks5", &[192, 0, 2, 7][..]), ("socks5h", b"site.test")] {
        let (port, proxy) = socks5(server.addr).await;
        let guard = TestGuard::with(&[
            ("site.test", "192.0.2.7:80".parse().unwrap()),
            ("proxy.test", ([127, 0, 0, 1], port).into()),
        ]);
        let fetcher = fetcher(guard);
        let mut req = FetchRequest::new(Url::parse("http://site.test/").unwrap());
        let proxy_url = format!("{scheme}://user:p%40ss@proxy.test:{port}");
        req.proxy = Some(ProxyConfig::parse(&proxy_url).unwrap());
        assert_eq!(fetcher.fetch(req).await.unwrap().body, "tunnelled");
        drop(fetcher); // closes the pooled tunnel
        assert_eq!(proxy.await.unwrap(), destination, "{scheme}");
    }
}

#[tokio::test]
async fn unreachable_hosts_are_retryable_errors() {
    let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = closed.local_addr().unwrap();
    drop(closed);
    let fetcher = fetcher(TestGuard::with(&[("site.test", addr)]));
    let url = format!("http://site.test:{}/", addr.port());
    let error = fetcher
        .fetch(FetchRequest::new(Url::parse(&url).unwrap()))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ConnectFailed);
    assert!(error.message.contains("connection refused"), "{error}");
}

#[tokio::test]
async fn challenges_are_attached_to_the_response() {
    let server = Server::start(|seen| match seen.target.as_str() {
        "/cf" => Reply::new(403, "").header("cf-mitigated", "challenge"),
        "/limit" => Reply::new(429, "").header("Retry-After", "9"),
        _ => Reply::html(r#"<div class="cf-turnstile" data-sitekey="0x4AAAAAAA"></div>"#),
    })
    .await;
    let (fetcher, _) = site(&server);
    for (path, kind, browser) in [
        ("/cf", ChallengeKind::CloudflareInterstitial, true),
        ("/widget", ChallengeKind::CloudflareTurnstile, true),
        // Last, as the site is left alone after it.
        ("/limit", ChallengeKind::RateLimited, false),
    ] {
        let req = FetchRequest::new(server.url_for("site.test", path));
        let got = fetcher.fetch(req).await.unwrap();
        assert_eq!(
            (got.challenge.kind, got.challenge.needs_browser()),
            (kind, browser)
        );
        assert_eq!(
            got.challenge,
            fetcher.classify(got.status, &got.headers, &got.body)
        );
    }
}

/// Real TLS and HTTP/2. Run with `cargo test -p sonde-fetch -- --ignored`.
#[tokio::test]
#[ignore = "needs internet access"]
async fn live_https() {
    use std::net::ToSocketAddrs;
    let addr = "www.cloudflare.com:443"
        .to_socket_addrs()
        .unwrap()
        .next()
        .unwrap();
    let fetcher = fetcher(TestGuard::with(&[("www.cloudflare.com", addr)]));
    for profile in [
        BrowserProfile::Chrome149,
        BrowserProfile::Firefox151,
        BrowserProfile::Safari26,
        BrowserProfile::Raw,
    ] {
        let mut req =
            FetchRequest::new(Url::parse("https://www.cloudflare.com/cdn-cgi/trace").unwrap());
        req.profile = profile;
        let got = fetcher.fetch(req).await.unwrap();
        assert_eq!((got.status, got.challenge.kind), (200, ChallengeKind::None));
        // The endpoint reports what was negotiated.
        let trace = String::from_utf8_lossy(&got.body);
        for want in ["http=http/2", "tls=TLSv1.3"] {
            assert!(trace.contains(want), "{profile:?} did not negotiate {want}");
        }
    }
}

#[tokio::test]
async fn the_fallback_proxy_serves_only_sites_that_refuse() {
    fn site(seen: &Seen) -> Reply {
        match seen.target.as_str() {
            "/open" => Reply::html("open"),
            "/down" => Reply::new(503, "try later"),
            _ => Reply::new(403, "no").header("cf-mitigated", "challenge"),
        }
    }
    let direct = Server::start(site).await;
    let proxy = Server::start(tunnel_to(|seen| match seen.target.as_str() {
        "/both" => Reply::new(403, "no"),
        _ => Reply::html("via proxy"),
    }))
    .await;
    let config = ProxyConfig::parse(&format!("http://localhost:{}", proxy.addr.port())).unwrap();
    let guard = TestGuard::with(&[
        ("wall.test", direct.addr),
        ("both.test", direct.addr),
        ("down.test", direct.addr),
        ("post.test", direct.addr),
    ]);
    let fetcher = WreqFetcher::new(guard, None)
        .unwrap()
        .with_fallback_proxies([config]);
    let port = direct.addr.port();
    let get = |host: &str, path: &str| {
        FetchRequest::new(Url::parse(&format!("http://{host}:{port}{path}")).unwrap())
    };
    let fetch = async |req| fetcher.fetch(req).await.unwrap();

    assert_eq!(fetch(get("wall.test", "/open")).await.body, "open");
    assert!(proxy.seen().is_empty(), "nothing paid for an open page");

    let got = fetch(get("wall.test", "/x")).await;
    assert_eq!((got.status, &got.body[..]), (200, &b"via proxy"[..]));
    let asked = direct.seen().len();
    assert_eq!(fetch(get("wall.test", "/y")).await.body, "via proxy");
    assert_eq!(direct.seen().len(), asked, "the site is not asked twice");

    // A refusal that does not say so.
    assert_eq!(fetch(get("down.test", "/down")).await.body, "via proxy");
    let asked = direct.seen().len();

    // Refused both ways: the direct answer stands, and the next try starts there again.
    for _ in 0..2 {
        assert_eq!(fetch(get("both.test", "/both")).await.status, 403);
    }
    assert_eq!(direct.seen().len(), asked + 2);

    let paid = proxy.seen().len();
    let mut post = get("post.test", "/form");
    post.method = HttpMethod::Post;
    assert_eq!(fetch(post.clone()).await.status, 403);
    assert_eq!(proxy.seen().len(), paid, "a form is never sent twice");
    post.only_asks = true;
    assert_eq!(fetch(post).await.body, "via proxy");

    let asked = direct.seen().len();
    let mut open = get("wall.test", "/open");
    open.via_fallback = true;
    assert_eq!(fetch(open).await.body, "via proxy");
    assert_eq!(direct.seen().len(), asked, "goes to the proxy at once");
}

#[tokio::test]
async fn the_fallback_proxy_is_not_used_past_its_budget() {
    let site = Server::start(|seen| match seen.target.as_str() {
        "/open" => Reply::html(&"x".repeat(2_000_000)),
        _ => Reply::new(403, "no"),
    })
    .await;
    let proxy = Server::start(tunnel_to(|_| Reply::html(&"x".repeat(600_000)))).await;
    let config = ProxyConfig::parse(&format!("http://localhost:{}", proxy.addr.port())).unwrap();
    for (mb, through) in [(1, 2), (0, 4)] {
        let fetcher = WreqFetcher::new(TestGuard::with(&[("wall.test", site.addr)]), None)
            .unwrap()
            .with_fallback_proxies([config.clone()])
            .with_fallback_budget(mb);
        let ask = async |path: &str, via_fallback| {
            let mut req = FetchRequest::new(site.url_for("wall.test", path));
            req.via_fallback = via_fallback;
            fetcher.fetch(req).await.unwrap().status
        };
        assert_eq!(ask("/open", false).await, 200, "direct traffic is free");
        let mut got = Vec::new();
        for via_fallback in [false, false, false, true] {
            got.push(ask("/x", via_fallback).await);
        }
        let past = vec![403; 4 - through];
        assert_eq!(got, [vec![200; through], past].concat(), "{mb} MB");
    }
}

#[tokio::test]
async fn a_spent_budget_stops_what_is_under_way() {
    let site = Server::start(|seen| match seen.target.as_str() {
        "/slow" => Reply::new(403, "no").delayed(Duration::from_secs(1)),
        _ => Reply::new(403, "no"),
    })
    .await;
    let proxy = Server::start(tunnel_to(|seen| match seen.target.as_str() {
        "/refused" => Reply::new(403, "x".repeat(1_000_000)),
        "/hop/0" => Reply::html("there"),
        "/slow" => Reply::html("never"),
        hop => {
            let left: u8 = hop.trim_start_matches("/hop/").parse().unwrap();
            let mut moved = Reply::redirect(302, &format!("/hop/{}", left - 1));
            moved.body = vec![b'x'; 16 * 1024];
            moved
        }
    }))
    .await;
    let port = proxy.addr.port();
    let config = ProxyConfig::parse(&format!("http://localhost:{port}")).unwrap();
    let fetcher = || {
        WreqFetcher::new(TestGuard::with(&[("wall.test", site.addr)]), None)
            .unwrap()
            .with_fallback_proxies([config.clone(), config.clone()])
            .with_fallback_budget(1)
    };
    let ask = async |fetcher: &WreqFetcher, path: &str| {
        let req = FetchRequest::new(site.url_for("wall.test", path));
        fetcher.fetch(req).await.unwrap().status
    };
    let paid = |path: &str| proxy.seen().iter().filter(|s| s.target == path).count();

    let one = fetcher();
    let (slow, refused) = tokio::join!(ask(&one, "/slow"), ask(&one, "/refused"));
    assert_eq!((slow, refused), (403, 403));
    assert_eq!(paid("/refused"), 1, "the second proxy is not asked");
    assert_eq!(paid("/slow"), 0, "nor the first, once it is spent");

    // Six full nine-hop chains stay under 1 MB; the seventh spends the rest mid-chain
    // and stops before the next hop goes through the proxy.
    let two = fetcher();
    for _ in 0..6 {
        assert_eq!(ask(&two, "/hop/9").await, 200);
    }
    assert_eq!(ask(&two, "/hop/9").await, 403, "stops mid-chain once spent");
    assert_eq!(ask(&two, "/hop/9").await, 403, "they cost too");
    assert_eq!(
        paid("/hop/0"),
        6,
        "no redirect hop goes out after the budget is spent"
    );
}

#[tokio::test]
async fn too_many_requests_is_no_reason_to_take_another_address() {
    let site = Server::start(|seen| match seen.target.as_str() {
        "/busy" => Reply::new(429, "").header("Retry-After", "1"),
        "/busy-page" => Reply::new(429, "").header("cf-mitigated", "challenge"),
        "/query" => {
            let at = chrono::Utc::now().timestamp() + 900;
            Reply::new(429, "").header("x-rate-limit-reset", &at.to_string())
        }
        "/refused" => Reply::new(403, "no"),
        "/captcha" => Reply::new(403, "no").header("cf-mitigated", "challenge"),
        "/down" => Reply::new(503, "").header("Retry-After", "9"),
        "/late" => Reply::html("open").delayed(Duration::from_millis(300)),
        _ => Reply::html("open"),
    })
    .await;
    let limited = || {
        Server::start(tunnel_to(|_| {
            Reply::new(429, "").header("Retry-After", "1")
        }))
    };
    let all = [
        limited().await,
        limited().await,
        limited().await,
        limited().await,
    ];
    let proxies = all
        .each_ref()
        .map(|p| ProxyConfig::parse(&format!("http://localhost:{}", p.addr.port())).unwrap());
    let hosts = ["busy.test", "page.test", "api.x.com", "refused.test"];
    let fetcher = WreqFetcher::new(TestGuard::with(&hosts.map(|h| (h, site.addr))), None)
        .unwrap()
        .with_fallback_proxies(proxies.clone());
    let ask = |host: &str, path: &str| FetchRequest::new(site.url_for(host, path));
    let sent = || all.iter().map(|p| p.seen().len()).sum::<usize>();

    // What was asked for before may still arrive, and does not end the pause.
    let (late, got) = tokio::join!(
        fetcher.fetch(ask("busy.test", "/late")),
        fetcher.fetch(ask("busy.test", "/busy"))
    );
    assert_eq!((late.unwrap().status, got.unwrap().status), (200, 429));
    // Nor is the site asked for anything else, by whatever way.
    let mut by_proxy = ask("busy.test", "/other");
    by_proxy.via_fallback = true;
    let asked = std::time::Instant::now();
    for req in [ask("busy.test", "/other"), by_proxy] {
        let error = fetcher.fetch(req).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::RateLimited);
        assert!((1..=1_000).contains(&error.retry_after_ms.unwrap()));
    }
    assert!(asked.elapsed() < Duration::from_millis(200), "at once");
    assert_eq!((site.seen().len(), sent()), (2, 0));
    // Somebody's own proxy is another matter.
    let mut own = ask("busy.test", "/other");
    own.proxy = Some(proxies[0].clone());
    own.trust = EgressTrust::Untrusted;
    let _ = fetcher.fetch(own).await;
    let own = sent();
    tokio::time::sleep(Duration::from_millis(1_050)).await;
    let got = fetcher.fetch(ask("busy.test", "/other")).await.unwrap();
    assert_eq!(got.body, "open", "after the pause");

    // Even if it comes with a page that looks like a wall.
    let got = fetcher.fetch(ask("page.test", "/busy-page")).await.unwrap();
    assert_eq!((got.status, sent()), (429, own));

    // Neither a captcha nor a site that is down asks to slow down.
    let plain = WreqFetcher::new(TestGuard::with(&[("down.test", site.addr)]), None).unwrap();
    for (path, status) in [("/captcha", 403), ("/down", 503), ("/other", 200)] {
        let got = plain.fetch(ask("down.test", path)).await.unwrap();
        assert_eq!(got.status, status, "{path}");
    }

    // X counts every query on its own.
    fetcher.fetch(ask("api.x.com", "/query")).await.unwrap();
    let error = fetcher.fetch(ask("api.x.com", "/query")).await;
    let left = error.unwrap_err().retry_after_ms.unwrap();
    assert!((890_000..=900_000).contains(&left), "{left}");
    let got = fetcher.fetch(ask("api.x.com", "/other")).await.unwrap();
    assert_eq!(got.body, "open");

    // A refusal still goes through a proxy, and a 429 there ends it.
    let got = fetcher.fetch(ask("refused.test", "/refused")).await;
    assert_eq!(got.unwrap().status, 429);
    let through = || {
        let seen = all.iter().map(|p| p.seen());
        seen.filter(|seen| seen.iter().any(|seen| seen.target == "/refused"))
            .count()
    };
    assert_eq!(through(), 1, "the next proxy is not tried");
    // Asking during the pause tells nothing about the proxies.
    let error = fetcher.fetch(ask("refused.test", "/refused")).await;
    assert_eq!(error.unwrap_err().code, ErrorCode::RateLimited);
    tokio::time::sleep(Duration::from_millis(1_050)).await;
    let got = fetcher.fetch(ask("refused.test", "/refused")).await;
    // It did not let us in, so the site itself is asked first again.
    assert_eq!((got.unwrap().status, through()), (429, 1), "the same one");
    let direct = site.seen();
    assert_eq!(direct.iter().filter(|s| s.target == "/refused").count(), 2);
}

#[tokio::test]
async fn a_429_counts_without_its_page() {
    let site = Server::start(|_| Reply::new(403, "no")).await;
    let limited = || {
        let reply = |seen: &Seen| match seen.target.as_str() {
            "/broken" => Reply::new(429, "junk").header("Content-Encoding", "gzip"),
            _ => Reply::new(429, "").header("Content-Length", "9"),
        };
        Server::start(tunnel_to(move |seen| {
            reply(seen).header("Retry-After", "0")
        }))
    };
    let all = [limited().await, limited().await];
    let proxies = all
        .each_ref()
        .map(|p| ProxyConfig::parse(&format!("http://localhost:{}", p.addr.port())).unwrap());
    let fetcher = WreqFetcher::new(TestGuard::with(&[("a.test", site.addr)]), None)
        .unwrap()
        .with_fallback_proxies(proxies);
    for (n, path) in ["/broken", "/stalled"].into_iter().enumerate() {
        let mut req = FetchRequest::new(site.url_for("a.test", path));
        req.timeout_ms = 1_500;
        let got = fetcher.fetch(req).await.unwrap();
        assert_eq!((got.status, got.truncated), (429, true), "{path}");
        let asked = all.iter().flat_map(Server::seen);
        let asked = asked.filter(|seen| seen.method != "CONNECT").count();
        assert_eq!(asked, n + 1, "{path}: one proxy each");
    }
}

#[tokio::test]
async fn a_pause_holds_for_who_is_on_the_way_already() {
    let site = Server::start(|_| Reply::new(429, "")).await;
    let guard = TestGuard::with(&[("a.test", site.addr)]);
    let fetcher = WreqFetcher::new(guard.clone(), None).unwrap();
    let ask = |path| fetcher.fetch(FetchRequest::new(site.url_for("a.test", path)));
    // The second one still looks up the name when the first has its answer.
    guard.waits.lock().unwrap().push(Duration::from_millis(400));
    guard.waits.lock().unwrap().push(Duration::ZERO);
    let (first, second) = tokio::join!(ask("/1"), ask("/2"));
    assert_eq!(first.unwrap().status, 429);
    assert_eq!(second.unwrap_err().code, ErrorCode::RateLimited);
    assert_eq!(site.seen().len(), 1);

    // Nor is a refusal handed on when the pause came before the try through the proxy.
    let site = Server::start(|seen| match seen.target.as_str() {
        "/refused" => Reply::new(403, "no"),
        _ => Reply::new(429, ""),
    })
    .await;
    let proxy = Server::start(tunnel_to(|_| Reply::html("in"))).await;
    let guard = TestGuard::with(&[("a.test", site.addr)]);
    let fetcher = WreqFetcher::new(guard.clone(), None)
        .unwrap()
        .with_fallback_proxies([ProxyConfig::parse(&format!(
            "http://localhost:{}",
            proxy.addr.port()
        ))
        .unwrap()]);
    let ask = |path| fetcher.fetch(FetchRequest::new(site.url_for("a.test", path)));
    let waits = [0, 600, 0].map(Duration::from_millis);
    guard.waits.lock().unwrap().extend(waits);
    let (refused, limited) = tokio::join!(ask("/refused"), async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        ask("/").await
    });
    assert_eq!(limited.unwrap().status, 429);
    assert_eq!(refused.unwrap_err().code, ErrorCode::RateLimited);
    assert!(proxy.seen().is_empty());
}

#[tokio::test]
async fn a_key_is_counted_apart_but_not_after_a_redirect() {
    let site = Server::start(|seen| match seen.target.as_str() {
        "/away" => {
            let host = seen.header("host").unwrap().replace("a.test", "b.test");
            Reply::redirect(302, &format!("http://{host}/"))
        }
        "/ok" => Reply::html("ok"),
        "/refused" => Reply::new(403, "no"),
        _ => Reply::new(429, ""),
    })
    .await;
    let proxy = Server::start(tunnel_to(|_| Reply::html("in"))).await;
    let guard = TestGuard::with(&[("a.test", site.addr), ("b.test", site.addr)]);
    let proxies = [ProxyConfig::parse(&format!("http://localhost:{}", proxy.addr.port())).unwrap()];
    let fetcher = WreqFetcher::new(guard, None)
        .unwrap()
        .with_fallback_proxies(proxies);
    let ask = |host: &str, path: &str, by_key| {
        let mut req = FetchRequest::new(site.url_for(host, path));
        req.by_key = by_key;
        fetcher.fetch(req)
    };
    let (key, visitor) = (true, false);
    let private = ask("localhost", "/ok", key).await.unwrap_err();
    assert_eq!(private.code, ErrorCode::EgressBlocked);
    assert_eq!(ask("a.test", "/refused", key).await.unwrap().status, 403);
    assert!(proxy.seen().is_empty(), "nobody else sees the key");
    assert_eq!(ask("a.test", "/", key).await.unwrap().status, 429);
    assert_eq!(ask("a.test", "/ok", visitor).await.unwrap().body, "ok");
    assert_eq!(ask("a.test", "/", visitor).await.unwrap().status, 429);
    assert_eq!(ask("a.test", "/ok", key).await.unwrap().body, "ok");

    assert_eq!(ask("b.test", "/", visitor).await.unwrap().status, 429);
    let error = ask("a.test", "/away", key).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::RateLimited);
}

#[tokio::test]
async fn a_blocked_fallback_proxy_gives_way_to_the_next() {
    let wall = Server::start(|_| Reply::new(403, "no")).await;
    let blocked = Server::start(tunnel_to(|_| Reply::new(403, "no"))).await;
    let open = Server::start(tunnel_to(|_| Reply::html("in"))).await;
    let proxies = [&blocked, &open, &blocked]
        .map(|p| ProxyConfig::parse(&format!("http://localhost:{}", p.addr.port())).unwrap());
    let guard = TestGuard::with(&[("wall.test", wall.addr), ("form.test", wall.addr)]);
    let fetcher = WreqFetcher::new(guard, None)
        .unwrap()
        .with_fallback_proxies(proxies);
    let ask = |host: &str| {
        let url = format!("http://{host}:{}/", wall.addr.port());
        FetchRequest::new(Url::parse(&url).unwrap())
    };
    for _ in 0..2 {
        assert_eq!(fetcher.fetch(ask("wall.test")).await.unwrap().body, "in");
    }
    assert_eq!(wall.seen().len(), 1);
    let tried = blocked.seen().len();
    fetcher.fetch(ask("wall.test")).await.unwrap();
    assert_eq!(blocked.seen().len(), tried, "the one that works is kept");

    let mut form = ask("form.test");
    (form.method, form.via_fallback) = (HttpMethod::Post, true);
    fetcher.fetch(form).await.unwrap();
    let all = [blocked.seen(), open.seen()].concat();
    let sent = all.iter().filter(|seen| seen.method == "POST").count();
    assert_eq!(sent, 1, "a form is never sent twice");
}

/// Asks 20 hosts, which start at either proxy by chance, first one that hangs and one that is
/// open, `rounds` times. How many got in, by round.
async fn in_by_round(fetch_ms: u64, caller_ms: u64, rounds: usize) -> Vec<usize> {
    let wall = Server::start(|_| Reply::new(403, "no")).await;
    let dead = Server::start(|_| Reply::html("").delayed(Duration::from_secs(60))).await;
    let open = Server::start(tunnel_to(|_| Reply::html("in"))).await;
    let proxies = [&dead, &open]
        .map(|p| ProxyConfig::parse(&format!("http://localhost:{}", p.addr.port())).unwrap());
    let hosts: Vec<_> = (0..20).map(|n| format!("{n}.test")).collect();
    let known: Vec<_> = hosts.iter().map(|host| (&**host, wall.addr)).collect();
    let fetcher = WreqFetcher::new(TestGuard::with(&known), None)
        .unwrap()
        .with_fallback_proxies(proxies);
    let ask = async |host: &str| {
        let url = format!("http://{host}:{}/", wall.addr.port());
        let mut req = FetchRequest::new(Url::parse(&url).unwrap());
        req.timeout_ms = fetch_ms;
        let got = tokio::time::timeout(Duration::from_millis(caller_ms), fetcher.fetch(req)).await;
        got.is_ok_and(|got| got.is_ok_and(|got| got.body == "in"))
    };
    let mut counts = Vec::new();
    for _ in 0..rounds {
        let got = join_all(hosts.iter().map(|host| ask(host))).await;
        counts.push(got.into_iter().filter(|got| *got).count());
    }
    counts
}

#[tokio::test]
async fn a_proxy_that_hangs_is_left_by_callers_who_give_up() {
    // As long as a search waits for one post.
    let got = in_by_round(10_000, 2_500, 2).await;
    assert!(got[0] < 20, "some start at the one that hangs");
    assert_eq!(got[1], 20, "none is asked there again");
}

#[tokio::test]
async fn a_request_that_runs_out_of_time_leaves_the_proxy_once() {
    let got = in_by_round(3_500, 5_000, 3).await;
    assert!(got[0] < 20, "some start at the one that hangs");
    assert_eq!(got[1..], [20, 20], "and none goes back to it");
}

#[tokio::test]
async fn a_caller_in_a_hurry_does_not_push_out_a_proxy_that_works() {
    let wall = Server::start(|_| Reply::new(403, "no")).await;
    let slow = || {
        Server::start(tunnel_to(|_| {
            Reply::html("in").delayed(Duration::from_millis(250))
        }))
    };
    let both = [slow().await, slow().await];
    let proxies = both
        .each_ref()
        .map(|p| ProxyConfig::parse(&format!("http://localhost:{}", p.addr.port())).unwrap());
    let fetcher = WreqFetcher::new(TestGuard::with(&[("wall.test", wall.addr)]), None)
        .unwrap()
        .with_fallback_proxies(proxies);
    let ask = |timeout_ms| {
        let url = format!("http://wall.test:{}/", wall.addr.port());
        let mut req = FetchRequest::new(Url::parse(&url).unwrap());
        (req.timeout_ms, req.via_fallback) = (timeout_ms, true);
        fetcher.fetch(req)
    };
    assert_eq!(ask(10_000).await.unwrap().body, "in");
    // Others give up while one is waiting: by the time of the request, and by their own.
    let hurried = async {
        for budget in [1, 75, 150] {
            assert!(ask(budget).await.is_err());
            let _ = tokio::time::timeout(Duration::from_millis(75), ask(10_000)).await;
        }
    };
    let (patient, ()) = tokio::join!(ask(10_000), hurried);
    assert_eq!(patient.unwrap().body, "in");
    assert_eq!(ask(10_000).await.unwrap().body, "in");
    let used = both.iter().filter(|p| !p.seen().is_empty()).count();
    assert_eq!(used, 1, "all stay at the one that answers");
}

#[tokio::test]
async fn chrome_names_the_system_the_browser_tier_runs_on() {
    let server = Server::start(|_| Reply::html("ok")).await;
    let guard = TestGuard::with(&[("site.test", server.addr)]);
    let fetcher = WreqFetcher::new(guard, None).unwrap();
    let url = Url::parse(&format!("http://site.test:{}/", server.addr.port())).unwrap();
    fetcher.fetch(FetchRequest::new(url)).await.unwrap();
    let seen = &server.seen()[0];
    let (agent, platform) = match std::env::consts::OS {
        "macos" => ("Macintosh", "\"macOS\""),
        "windows" => ("Windows NT", "\"Windows\""),
        _ => ("X11; Linux", "\"Linux\""),
    };
    assert!(seen.header("user-agent").unwrap().contains(agent));
    if let Some(hint) = seen.header("sec-ch-ua-platform") {
        assert_eq!(hint, platform);
    }
}

#[tokio::test]
async fn a_login_after_an_answer_means_asked_too_often() {
    let site = Server::start(|_| Reply::html("open")).await;
    let wall = Server::start(|_| Reply::new(403, "no")).await;
    let proxy = Server::start(tunnel_to(|_| Reply::html("in"))).await;
    let proxies = [ProxyConfig::parse(&format!("http://localhost:{}", proxy.addr.port())).unwrap()];
    let guard = TestGuard::with(&[("a.test", site.addr), ("wall.test", wall.addr)]);
    let fetcher = WreqFetcher::new(guard, None)
        .unwrap()
        .with_fallback_proxies(proxies);
    let hour = Duration::from_secs(3600 + 1800);

    // Never let in: a refusal like any other.
    let url = site.url_for("a.test", "/");
    fetcher.login(&url, hour).unwrap();
    assert_eq!(fetcher.may_ask(&url), Ok(()));
    fetcher.shown(&url);
    let error = fetcher.login(&url, hour).unwrap_err();
    assert_eq!(error.code, ErrorCode::RateLimited);
    let mut by_proxy = FetchRequest::new(url);
    by_proxy.via_fallback = true;
    let error = fetcher.fetch(by_proxy).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::RateLimited);
    assert!(error.retry_after_ms.unwrap() > 5_000_000);
    assert!(proxy.seen().is_empty());

    // What a proxy got says nothing about this address, and neither does its login.
    let url = wall.url_for("wall.test", "/");
    fetcher.shown(&url);
    let got = fetcher.fetch(FetchRequest::new(url.clone())).await.unwrap();
    assert_eq!(got.body, "in");
    fetcher.shown(&url);
    fetcher.login(&url, hour).unwrap();
}

#[tokio::test]
async fn stalled_proxy_renewal_leaves_direct_and_healthy_proxy_warm() {
    let origin = Server::start(|_| Reply::html("direct")).await;
    let good_proxy = Server::start(tunnel_to(|_| Reply::html("good"))).await;
    let hung_proxy = Server::start(|_| Reply::html("late").delayed(Duration::from_secs(60))).await;

    let guard = TestGuard::with(&[
        ("site.test", origin.addr),
        ("good.proxy", good_proxy.addr),
        ("hung.proxy", hung_proxy.addr),
    ]);
    let fetcher = WreqFetcher::new(guard, None).unwrap();
    let url = origin.url_for("site.test", "/");
    let good_cfg =
        ProxyConfig::parse(&format!("http://good.proxy:{}", good_proxy.addr.port())).unwrap();
    let hung_cfg =
        ProxyConfig::parse(&format!("http://hung.proxy:{}", hung_proxy.addr.port())).unwrap();

    // Warm direct and good_proxy pools.
    assert_eq!(
        fetcher
            .fetch(FetchRequest::new(url.clone()))
            .await
            .unwrap()
            .body,
        "direct"
    );
    let mut via_good = FetchRequest::new(url.clone());
    via_good.proxy = Some(good_cfg);
    assert_eq!(fetcher.fetch(via_good.clone()).await.unwrap().body, "good");

    let direct_conn_before = origin.seen().last().unwrap().connection;
    let good_conn_before = good_proxy.seen().last().unwrap().connection;

    // Timeout through hung_proxy (>= STUCK) renews ONLY hung_proxy's client slot.
    let mut via_hung = FetchRequest::new(url.clone());
    via_hung.proxy = Some(hung_cfg);
    via_hung.timeout_ms = 1_150;
    let err = fetcher.fetch(via_hung).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Timeout);

    // Direct and good_proxy connections stay warm and are reused.
    assert_eq!(
        fetcher.fetch(FetchRequest::new(url)).await.unwrap().body,
        "direct"
    );
    assert_eq!(fetcher.fetch(via_good).await.unwrap().body, "good");
    assert_eq!(origin.seen().last().unwrap().connection, direct_conn_before);
    assert_eq!(
        good_proxy.seen().last().unwrap().connection,
        good_conn_before
    );
}

#[tokio::test]
async fn has_fallback_proxy_reflects_active_configuration() {
    let guard = TestGuard::with(&[]);
    let proxy = ProxyConfig::parse("http://proxy.test:8080").unwrap();
    let direct = WreqFetcher::new(guard.clone(), None).unwrap();
    assert!(!direct.has_fallback_proxy());
    let with_fb = WreqFetcher::new(guard.clone(), None)
        .unwrap()
        .with_fallback_proxies([proxy.clone()]);
    assert!(with_fb.has_fallback_proxy());
    let with_default = WreqFetcher::new(guard, Some(proxy.clone()))
        .unwrap()
        .with_fallback_proxies([proxy]);
    assert!(!with_default.has_fallback_proxy());
}

#[tokio::test]
async fn timeout_rotates_proxy_once_not_twice() {
    use std::sync::Mutex;

    let wall = Server::start(|_| Reply::new(403, "no")).await;
    let first_seen = Arc::new(Mutex::new(None::<usize>));
    let mut servers = Vec::new();
    for idx in 0..3usize {
        let first_seen = first_seen.clone();
        servers.push(
            Server::start(tunnel_to(move |seen| {
                if seen.target.ends_with("/probe") {
                    *first_seen.lock().unwrap() = Some(idx);
                    return Reply::html(&idx.to_string());
                }
                let first = first_seen.lock().unwrap().unwrap();
                if idx == first {
                    Reply::html("dead").delayed(Duration::from_secs(60))
                } else {
                    Reply::html(&idx.to_string())
                }
            }))
            .await,
        );
    }
    let proxies = servers
        .iter()
        .map(|p| ProxyConfig::parse(&format!("http://localhost:{}", p.addr.port())).unwrap());
    let fetcher = WreqFetcher::new(TestGuard::with(&[("wall.test", wall.addr)]), None)
        .unwrap()
        .with_fallback_proxies(proxies);
    let ask = |path: &str, timeout_ms: u64| {
        let url = format!("http://wall.test:{}{path}", wall.addr.port());
        let mut req = FetchRequest::new(Url::parse(&url).unwrap());
        (req.timeout_ms, req.via_fallback) = (timeout_ms, true);
        fetcher.fetch(req)
    };

    let first: usize = String::from_utf8(ask("/probe", 5_000).await.unwrap().body.to_vec())
        .unwrap()
        .parse()
        .unwrap();
    // Single timeout >= STUCK must rotate once from `first` to `(first + 1) % 3`, not twice.
    assert_eq!(
        ask("/hang", 1_150).await.unwrap_err().code,
        ErrorCode::Timeout
    );
    let next: usize = String::from_utf8(ask("/next", 5_000).await.unwrap().body.to_vec())
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(
        next,
        (first + 1) % 3,
        "timeout must rotate proxy once, not twice"
    );
}

#[tokio::test]
async fn slow_setup_before_send_does_not_blame_working_proxy() {
    use sonde_proto::{EgressGuard, EgressPolicy, SondeResult, ValidatedAddr, async_trait};
    use std::{
        net::{IpAddr, SocketAddr},
        sync::atomic::{AtomicBool, Ordering::SeqCst},
    };

    struct SlowOnceGuard {
        policy: EgressPolicy,
        addr: SocketAddr,
        sleep_next: AtomicBool,
    }

    #[async_trait]
    impl EgressGuard for SlowOnceGuard {
        fn policy(&self) -> &EgressPolicy {
            &self.policy
        }
        fn validate_url(&self, _: &Url) -> SondeResult<()> {
            Ok(())
        }
        fn validate_ip(&self, _: IpAddr) -> SondeResult<()> {
            Ok(())
        }
        async fn resolve_and_validate(&self, url: &Url) -> SondeResult<ValidatedAddr> {
            if self.sleep_next.swap(false, SeqCst) {
                // Exceeds STUCK (1s) before the request is ever sent to the proxy.
                tokio::time::sleep(Duration::from_millis(1_050)).await;
            }
            Ok(ValidatedAddr {
                host: url.host_str().unwrap_or_default().to_owned(),
                port: url.port_or_known_default().unwrap(),
                addrs: vec![self.addr],
            })
        }
    }

    let wall = Server::start(|_| Reply::new(403, "no")).await;
    let slow = || {
        Server::start(tunnel_to(|_| {
            Reply::html("in").delayed(Duration::from_millis(250))
        }))
    };
    let both = [slow().await, slow().await];
    let proxies = both
        .each_ref()
        .map(|p| ProxyConfig::parse(&format!("http://localhost:{}", p.addr.port())).unwrap());
    let guard = Arc::new(SlowOnceGuard {
        policy: EgressPolicy::default(),
        addr: wall.addr,
        sleep_next: AtomicBool::new(false),
    });
    let fetcher = WreqFetcher::new(guard.clone(), None)
        .unwrap()
        .with_fallback_proxies(proxies);
    let ask = |timeout_ms| {
        let url = format!("http://wall.test:{}/", wall.addr.port());
        let mut req = FetchRequest::new(Url::parse(&url).unwrap());
        (req.timeout_ms, req.via_fallback) = (timeout_ms, true);
        fetcher.fetch(req)
    };

    // Call 0 warms the first proxy.
    assert_eq!(ask(10_000).await.unwrap().body, "in");
    // Call 1 spends 1050ms in DNS setup and only ~150ms (< STUCK) waiting on the proxy.
    guard.sleep_next.store(true, SeqCst);
    assert_eq!(ask(1_200).await.unwrap_err().code, ErrorCode::Timeout);
    // Call 2 must still use the exact same working proxy.
    assert_eq!(ask(10_000).await.unwrap().body, "in");
    let used = both.iter().filter(|p| !p.seen().is_empty()).count();
    assert_eq!(
        used, 1,
        "slow pre-send setup must not rotate a healthy proxy"
    );
}

#[tokio::test]
async fn fallback_never_retries_same_exit_while_another_is_untried() {
    use std::sync::Mutex;

    let wall = Server::start(|_| Reply::new(403, "no")).await;
    let first_seen = Arc::new(Mutex::new(None::<usize>));
    let mut servers = Vec::new();
    for idx in 0..3usize {
        let first_seen = first_seen.clone();
        servers.push(
            Server::start(tunnel_to(move |seen| {
                if seen.target.ends_with("/probe") {
                    *first_seen.lock().unwrap() = Some(idx);
                    return Reply::html(&idx.to_string());
                }
                let a = first_seen.lock().unwrap().unwrap();
                let b = (a + 1) % 3;
                let c = (a + 2) % 3;
                if idx == a {
                    Reply::new(403, "refused-a")
                } else if idx == b {
                    if seen.target.ends_with("/slow") {
                        Reply::new(403, "refused-b").delayed(Duration::from_millis(250))
                    } else {
                        Reply::new(403, "refused-b")
                    }
                } else if idx == c && seen.target.ends_with("/slow") {
                    Reply::html("reached-c")
                } else {
                    Reply::new(403, "refused-c")
                }
            }))
            .await,
        );
    }
    let proxies = servers
        .iter()
        .map(|p| ProxyConfig::parse(&format!("http://localhost:{}", p.addr.port())).unwrap());
    let fetcher = Arc::new(
        WreqFetcher::new(TestGuard::with(&[("wall.test", wall.addr)]), None)
            .unwrap()
            .with_fallback_proxies(proxies),
    );
    let ask = |path: &str| {
        let fetcher = fetcher.clone();
        let url = format!("http://wall.test:{}{path}", wall.addr.port());
        async move {
            let mut req = FetchRequest::new(Url::parse(&url).unwrap());
            req.via_fallback = true;
            fetcher.fetch(req).await
        }
    };

    // Learn which exit starts first (`a`).
    assert_eq!(ask("/probe").await.unwrap().status, 200);

    // Req 1 (/slow): tries `a` (403 -> wall moves to `b`), then waits 250ms on `b`.
    // Req 2 (/fast, started at 60ms): tries `b` (403 -> `c`), `c` (403 -> wraps wall back to `a`).
    // When Req 1 finishes on `b`, `after(host, b)` returns `a`, which Req 1 already tried.
    // Req 1 must pick untried `c` and succeed instead of retrying `a`.
    let req1 = tokio::spawn(ask("/slow"));
    tokio::time::sleep(Duration::from_millis(60)).await;
    let _ = ask("/fast").await;
    let got = req1.await.unwrap().unwrap();
    assert_eq!(
        (got.status, got.body.as_ref()),
        (200, b"reached-c".as_slice()),
        "request must try the untried exit instead of repeating an already-tried one"
    );
}

#[tokio::test]
async fn proxy_that_sent_headers_is_not_rotated_when_body_stalls() {
    let wall = Server::start(|_| Reply::new(403, "no")).await;
    let stalling = || {
        Server::start(tunnel_to(|seen| {
            if seen.target.ends_with("/stall-body") {
                // Sends 200 headers immediately, then never sends the 100-byte body.
                Reply::new(200, "").header("Content-Length", "100")
            } else {
                Reply::html("in")
            }
        }))
    };
    let both = [stalling().await, stalling().await];
    let proxies = both
        .each_ref()
        .map(|p| ProxyConfig::parse(&format!("http://localhost:{}", p.addr.port())).unwrap());
    let fetcher = WreqFetcher::new(TestGuard::with(&[("wall.test", wall.addr)]), None)
        .unwrap()
        .with_fallback_proxies(proxies);
    let ask = |path: &str, timeout_ms: u64| {
        let url = format!("http://wall.test:{}{path}", wall.addr.port());
        let mut req = FetchRequest::new(Url::parse(&url).unwrap());
        (req.timeout_ms, req.via_fallback) = (timeout_ms, true);
        fetcher.fetch(req)
    };

    assert_eq!(ask("/ok", 5_000).await.unwrap().body, "in");
    // Body stalls past STUCK (1s), triggering timeout AFTER headers were received.
    assert_eq!(
        ask("/stall-body", 1_200).await.unwrap_err().code,
        ErrorCode::Timeout
    );
    assert_eq!(ask("/ok", 5_000).await.unwrap().body, "in");
    let used = both.iter().filter(|p| !p.seen().is_empty()).count();
    assert_eq!(
        used, 1,
        "a proxy that already sent its headers must not be rotated as silent"
    );
}

#[tokio::test]
async fn slow_dns_before_redirect_hop_does_not_blame_working_proxy() {
    use sonde_proto::{EgressGuard, EgressPolicy, SondeResult, ValidatedAddr, async_trait};
    use std::{
        net::{IpAddr, SocketAddr},
        sync::atomic::{AtomicBool, Ordering::SeqCst},
    };

    struct SlowHop2Guard {
        policy: EgressPolicy,
        addr: SocketAddr,
        sleep_hop2: AtomicBool,
    }

    #[async_trait]
    impl EgressGuard for SlowHop2Guard {
        fn policy(&self) -> &EgressPolicy {
            &self.policy
        }
        fn validate_url(&self, _: &Url) -> SondeResult<()> {
            Ok(())
        }
        fn validate_ip(&self, _: IpAddr) -> SondeResult<()> {
            Ok(())
        }
        async fn resolve_and_validate(&self, url: &Url) -> SondeResult<ValidatedAddr> {
            if url.path() == "/hop2" && self.sleep_hop2.swap(false, SeqCst) {
                tokio::time::sleep(Duration::from_millis(1_050)).await;
            }
            Ok(ValidatedAddr {
                host: url.host_str().unwrap_or_default().to_owned(),
                port: url.port_or_known_default().unwrap(),
                addrs: vec![self.addr],
            })
        }
    }

    let wall = Server::start(|_| Reply::new(403, "no")).await;
    let proxy = || {
        let port = wall.addr.port();
        Server::start(tunnel_to(move |seen| {
            if seen.target.ends_with("/hop1") {
                Reply::redirect(302, &format!("http://wall.test:{port}/hop2"))
            } else if seen.target.ends_with("/hop2") {
                Reply::html("in").delayed(Duration::from_millis(350))
            } else {
                Reply::html("in")
            }
        }))
    };
    let both = [proxy().await, proxy().await];
    let proxies = both
        .each_ref()
        .map(|p| ProxyConfig::parse(&format!("http://localhost:{}", p.addr.port())).unwrap());
    let guard = Arc::new(SlowHop2Guard {
        policy: EgressPolicy::default(),
        addr: wall.addr,
        sleep_hop2: AtomicBool::new(false),
    });
    let fetcher = WreqFetcher::new(guard.clone(), None)
        .unwrap()
        .with_fallback_proxies(proxies);
    let ask = |path: &str, timeout_ms: u64| {
        let url = format!("http://wall.test:{}{path}", wall.addr.port());
        let mut req = FetchRequest::new(Url::parse(&url).unwrap());
        (req.timeout_ms, req.via_fallback) = (timeout_ms, true);
        fetcher.fetch(req)
    };

    assert_eq!(ask("/ok", 5_000).await.unwrap().body, "in");
    guard.sleep_hop2.store(true, SeqCst);
    assert_eq!(
        ask("/hop1", 1_250).await.unwrap_err().code,
        ErrorCode::Timeout
    );
    assert_eq!(ask("/ok", 5_000).await.unwrap().body, "in");
    let used = both.iter().filter(|p| !p.seen().is_empty()).count();
    assert_eq!(
        used, 1,
        "slow DNS before a redirect hop must not count toward proxy silence"
    );
}

#[tokio::test]
async fn fallback_budget_counts_across_all_profile_and_proxy_pools() {
    let site = Server::start(|_| Reply::new(403, "no")).await;
    let p0 = Server::start(tunnel_to(|_| Reply::html(&"x".repeat(600_000)))).await;
    let p1 = Server::start(tunnel_to(|_| Reply::html(&"x".repeat(600_000)))).await;
    let proxies = [&p0, &p1]
        .map(|p| ProxyConfig::parse(&format!("http://localhost:{}", p.addr.port())).unwrap());
    let fetcher = WreqFetcher::new(
        TestGuard::with(&[("a.test", site.addr), ("b.test", site.addr)]),
        None,
    )
    .unwrap()
    .with_fallback_proxies(proxies)
    .with_fallback_budget(1);

    assert!(fetcher.has_fallback_proxy());
    let ask = |host: &str, profile: BrowserProfile| {
        let mut req = FetchRequest::new(site.url_for(host, "/"));
        req.profile = profile;
        req.via_fallback = true;
        fetcher.fetch(req)
    };
    // 600 KB on Chrome149 + 600 KB on Firefox151 across separate pools exceeds the 1 MB budget.
    assert_eq!(
        ask("a.test", BrowserProfile::Chrome149)
            .await
            .unwrap()
            .status,
        200
    );
    assert_eq!(
        ask("b.test", BrowserProfile::Firefox151)
            .await
            .unwrap()
            .status,
        200
    );
    assert!(
        !fetcher.has_fallback_proxy(),
        "has_fallback_proxy must become false once the daily budget is spent"
    );
    // Further requests bypass fallback proxies and hit direct (403).
    assert_eq!(
        ask("a.test", BrowserProfile::Safari26)
            .await
            .unwrap()
            .status,
        403
    );
}
