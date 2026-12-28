use super::*;
use proptest::prelude::*;
use sonde_proto::Secret;
use std::{
    net::{Ipv4Addr, Ipv6Addr},
    sync::atomic::{AtomicUsize, Ordering},
};

/// Answers every lookup from a script, one entry per call; the last one repeats.
struct Script(Vec<Vec<&'static str>>, AtomicUsize);

#[async_trait]
impl Resolve for Script {
    async fn lookup(&self, _: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        let i = self.1.fetch_add(1, Ordering::SeqCst).min(self.0.len() - 1);
        let parse = |ip: &&str| SocketAddr::new(ip.parse().unwrap(), port);
        Ok(self.0[i].iter().map(parse).collect())
    }
}

fn scripted(answers: &[&[&'static str]]) -> DefaultEgressGuard {
    let answers = answers.iter().map(|a| a.to_vec()).collect();
    DefaultEgressGuard::default().with_resolver(Script(answers, AtomicUsize::new(0)))
}
fn url(s: &str) -> Url {
    Url::parse(s).unwrap()
}
fn ip(s: &str) -> IpAddr {
    s.parse().unwrap()
}
fn private_ok() -> DefaultEgressGuard {
    DefaultEgressGuard::new(EgressPolicy {
        allow_private: true,
        ..EgressPolicy::default()
    })
}
#[track_caller]
fn assert_blocked<T: std::fmt::Debug>(result: SondeResult<T>, what: &str) {
    match result {
        Err(e) => assert_eq!(e.code, ErrorCode::EgressBlocked, "{what}"),
        Ok(v) => panic!("{what} was allowed: {v:?}"),
    }
}

/// Everything that must be refused by default, as first and last address of each block.
const BLOCKED: &[&str] = &[
    "0.0.0.0",
    "0.255.255.255",
    "10.0.0.0",
    "10.255.255.255",
    "100.64.0.0",
    "100.127.255.255",
    "127.0.0.0",
    "127.0.0.1",
    "127.255.255.255",
    "169.254.0.0",
    "169.254.169.254",
    "169.254.170.2",
    "169.254.255.255",
    "172.16.0.0",
    "172.31.255.255",
    "192.0.0.0",
    "192.0.0.255",
    "192.0.2.0",
    "192.0.2.255",
    "192.88.99.1",
    "192.168.0.0",
    "192.168.255.255",
    "198.18.0.0",
    "198.19.255.255",
    "198.51.100.0",
    "198.51.100.255",
    "203.0.113.0",
    "203.0.113.255",
    "224.0.0.0",
    "239.255.255.255",
    "240.0.0.0",
    "255.255.255.255",
    "168.63.129.16",
    "::",
    "::1",
    "::2",
    "::127.0.0.1",
    "100::1",
    "64:ff9b:1::1",
    "::ffff:0:127.0.0.1",
    "fc00::",
    "fdff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
    "fd00:ec2::254",
    "fd20:ce::254",
    "fe80::1",
    "febf::1",
    "fec0::1",
    "ff02::1",
    "ff0e::1",
    "2001::1",
    "2001:2::1",
    "2001:20::1",
    "2001:db8::1",
    "3fff::1",
    "5f00::1",
    "4000::1",
];

/// Neighbours just outside those blocks.
const PUBLIC: &[&str] = &[
    "1.1.1.1",
    "8.8.8.8",
    "9.255.255.255",
    "11.0.0.0",
    "100.63.255.255",
    "100.128.0.0",
    "126.255.255.255",
    "128.0.0.0",
    "169.253.255.255",
    "169.255.0.0",
    "172.15.255.255",
    "172.32.0.0",
    "192.0.1.0",
    "192.167.255.255",
    "192.169.0.0",
    "198.17.255.255",
    "198.20.0.0",
    "223.255.255.255",
    "2606:4700:4700::1111",
    "2001:4860:4860::8888",
    "2a00:1450::1",
    "::ffff:8.8.8.8",
    "64:ff9b::808:808",
    "2002:808:808::1",
];

#[test]
fn blocks_and_allows_the_right_ranges() {
    let guard = DefaultEgressGuard::default();
    for s in BLOCKED {
        assert_blocked(guard.validate_ip(ip(s)), s);
    }
    for s in PUBLIC {
        assert_eq!(guard.validate_ip(ip(s)), Ok(()), "{s}");
    }
}

#[test]
fn ipv4_hidden_in_ipv6_is_unwrapped() {
    let guard = DefaultEgressGuard::default();
    for s in [
        "::ffff:127.0.0.1",
        "::ffff:169.254.169.254",
        "::ffff:10.0.0.1",
        "::ffff:0.0.0.0",
        "64:ff9b::7f00:1",
        "64:ff9b::a9fe:a9fe",
        "2002:7f00:1::",
        "2002:a9fe:a9fe::1",
        "2a00:1450::5efe:7f00:1",
        "2a00:1450::200:5efe:a9fe:a9fe",
    ] {
        assert_blocked(guard.validate_ip(ip(s)), s);
        assert_blocked(guard.validate_url(&url(&format!("http://[{s}]/"))), s);
    }
}

#[test]
fn every_notation_of_loopback_and_metadata_is_blocked() {
    let guard = DefaultEgressGuard::default();
    for host in [
        "127.0.0.1",
        "127.1",
        "0x7f.1",
        "0177.0.0.1",
        "2130706433",
        "0x7f000001",
        "127.0.0.1.",
        "%31%32%37.0.0.1",
        "127。0。0。1",
        "①②⑦.0.0.1",
        "0",
        "0.0.0.0",
        "[::1]",
        "[::]",
        "[0:0:0:0:0:ffff:7f00:0001]",
        "169.254.169.254",
        "2852039166",
        "0xa9fea9fe",
        "localhost",
        "LOCALHOST",
        "localhost.",
        "api.localhost",
        "metadata.google.internal",
        "metadata.google.internal.",
    ] {
        for scheme in ["http", "https", "ws", "wss"] {
            let u = format!("{scheme}://{host}/latest");
            assert_blocked(guard.validate_url(&url(&u)), &u);
        }
    }
    assert!(guard.validate_url(&url("https://notlocalhost/")).is_ok());
}

#[test]
fn only_web_schemes_pass() {
    let guard = private_ok();
    for u in [
        "file:///etc/passwd",
        "file://example.com/x",
        "gopher://example.com:70/_x",
        "ftp://example.com/",
        "data:text/html,hi",
        "javascript:alert(1)",
        "about:blank",
        "blob:https://example.com/1",
        "chrome://settings",
        "dict://example.com:11211/",
        "ldap://example.com/",
        "view-source:http://example.com/",
        "socks5://example.com:1/",
    ] {
        assert_blocked(guard.validate_url(&url(u)), u);
    }
    for u in [
        "http://example.com",
        "https://example.com",
        "ws://example.com",
        "wss://example.com",
    ] {
        assert_eq!(guard.validate_url(&url(u)), Ok(()), "{u}");
    }
}

#[test]
fn allow_private_opens_neither_metadata_nor_reserved() {
    let guard = private_ok();
    for s in [
        "127.0.0.1",
        "10.1.2.3",
        "169.254.1.1",
        "100.64.0.1",
        "::1",
        "fd12::1",
        "fe80::1",
    ] {
        assert_eq!(guard.validate_ip(ip(s)), Ok(()), "{s}");
    }
    for s in [
        "169.254.169.254",
        "169.254.170.2",
        "100.100.100.200",
        "168.63.129.16",
        "fd00:ec2::254",
        "::ffff:169.254.169.254",
        "64:ff9b::a9fe:a9fe",
        "0.0.0.0",
        "224.0.0.1",
        "255.255.255.255",
    ] {
        assert_blocked(guard.validate_ip(ip(s)), s);
    }
    assert!(guard.validate_url(&url("http://localhost:3000/")).is_ok());
    assert_blocked(
        guard.validate_url(&url("http://metadata.google.internal/")),
        "metadata name",
    );
    let metadata_only = DefaultEgressGuard::new(EgressPolicy {
        allow_metadata: true,
        ..EgressPolicy::default()
    });
    assert!(metadata_only.validate_ip(ip("169.254.169.254")).is_ok());
    assert_blocked(metadata_only.validate_ip(ip("127.0.0.1")), "loopback");
}

#[tokio::test]
async fn deny_list_covers_subdomains_spelling_and_addresses() {
    let denied_hosts = [
        "Evil.com",
        "*.bücher.example.",
        "1.1.1.1",
        "https://nonsense/",
    ];
    let guard = DefaultEgressGuard::new(EgressPolicy {
        denied_hosts: denied_hosts.map(String::from).to_vec(),
        ..EgressPolicy::default()
    })
    .with_resolver(Script(vec![vec!["1.1.1.1"]], AtomicUsize::new(0)));
    for u in [
        "http://evil.com/",
        "http://EVIL.com./",
        "http://a.b.evil.com/",
        "http://xn--bcher-kva.example/",
        "http://www.bücher.example/",
        "http://1.1.1.1/",
        "http://[::ffff:1.1.1.1]/",
    ] {
        assert_blocked(guard.validate_url(&url(u)), u);
    }
    for u in [
        "http://notevil.com/",
        "http://evil.com.example/",
        "http://1.0.0.1/",
    ] {
        assert_eq!(guard.validate_url(&url(u)), Ok(()), "{u}");
    }
    let other_name = url("http://other.example/");
    assert_blocked(
        guard.resolve_and_validate(&other_name).await,
        "denied address",
    );
}

#[test]
fn ports_follow_the_policy() {
    let guard = DefaultEgressGuard::new(EgressPolicy {
        allowed_ports: Some(vec![80, 443]),
        ..EgressPolicy::default()
    });
    assert!(guard.validate_url(&url("https://example.com/")).is_ok());
    assert_blocked(guard.validate_url(&url("http://example.com:6379/")), "6379");
    let any = DefaultEgressGuard::default();
    assert!(any.validate_url(&url("http://example.com:8443/")).is_ok());
    assert_blocked(any.validate_url(&url("http://example.com:0/")), "port 0");
}

#[test]
fn allow_addr_opens_exactly_one_port() {
    let guard = DefaultEgressGuard::default()
        .allow_addr("127.0.0.1:8080".parse().unwrap())
        .allow_addr("169.254.169.254:80".parse().unwrap());
    for u in [
        "http://127.0.0.1:8080/",
        "http://[::ffff:127.0.0.1]:8080/",
        "http://localhost:8080/",
    ] {
        assert_eq!(guard.validate_url(&url(u)), Ok(()), "{u}");
    }
    for u in [
        "http://127.0.0.1/",
        "http://127.0.0.2:8080/",
        "http://localhost:81/",
        "http://169.254.169.254/",
    ] {
        assert_blocked(guard.validate_url(&url(u)), u);
    }
}

#[tokio::test]
async fn one_bad_address_refuses_the_whole_answer() {
    let target = url("https://rebind.example/");
    for bad in ["127.0.0.1", "169.254.169.254", "::ffff:10.0.0.1", "fe80::1"] {
        let guard = scripted(&[&["93.184.215.14", bad]]);
        assert_blocked(guard.resolve_and_validate(&target).await, bad);
    }
}

#[tokio::test]
async fn result_is_pinned_and_each_call_checks_again() {
    let guard = scripted(&[&["93.184.215.14", "::ffff:93.184.215.14"], &["127.0.0.1"]]);
    let target = url("https://rebind.example:8443/");
    let first = guard.resolve_and_validate(&target).await.unwrap();
    assert_eq!(first.host, "rebind.example");
    assert_eq!(first.port, 8443);
    assert_eq!(first.addrs, ["93.184.215.14:8443".parse().unwrap()]);
    assert_blocked(guard.resolve_and_validate(&target).await, "second answer");
}

#[tokio::test]
async fn failed_lookups_are_dns_errors() {
    let empty = scripted(&[&[]])
        .resolve_and_validate(&url("http://a.example/"))
        .await;
    assert_eq!(empty.unwrap_err().code, ErrorCode::DnsFailed);
    // RFC 6761 reserves .invalid, so the real resolver cannot find it.
    let real = DefaultEgressGuard::default();
    let missing = real
        .resolve_and_validate(&url("http://sonde.invalid/"))
        .await;
    assert_eq!(missing.unwrap_err().code, ErrorCode::DnsFailed);
}

#[tokio::test]
async fn proxies_are_checked_like_destinations() {
    let guard = scripted(&[&["10.0.0.7"]]);
    for p in [
        "http://127.0.0.1:3128",
        "socks5://0x7f.1:1080",
        "socks5h://[::ffff:127.0.0.1]:1080",
        "http://169.254.169.254",
        "socks5://localhost:1080",
        "http://internal.example:8080",
    ] {
        assert_blocked(
            guard.validate_proxy(&ProxyConfig::parse(p).unwrap()).await,
            p,
        );
    }
    let ok = ProxyConfig::parse("socks5h://u:p@8.8.8.8:1080").unwrap();
    let addrs = guard.validate_proxy(&ok).await.unwrap().addrs;
    assert_eq!(addrs, ["8.8.8.8:1080".parse().unwrap()]);
}

fn proxy(scheme: ProxyScheme, host: &str, user: &str, pass: &str) -> ProxyConfig {
    ProxyConfig {
        scheme,
        host: host.into(),
        port: 1080,
        username: Some(Secret::new(user)),
        password: Some(Secret::new(pass)),
    }
}

#[tokio::test]
async fn unusable_proxies_are_invalid_requests() {
    let (guard, long) = (DefaultEgressGuard::default(), "x".repeat(256));
    for p in [
        proxy(ProxyScheme::Http, "8.8.8.8", "a:b", "p"),
        proxy(ProxyScheme::Socks5, "8.8.8.8", &long, "p"),
        proxy(ProxyScheme::Socks5h, "8.8.8.8", "u", &long),
        proxy(ProxyScheme::Socks5, "8.8.8.8", "", "p"),
        proxy(ProxyScheme::Http, "u:hunter2@8.8.8.8", "u", "p"),
        proxy(ProxyScheme::Http, "8.8.8.8/hunter2", "u", "p"),
        proxy(ProxyScheme::Http, "8.8.8.8?hunter2", "u", "p"),
        proxy(ProxyScheme::Http, "8.8.8.8#hunter2", "u", "p"),
        proxy(ProxyScheme::Http, "hunter2 x", "u", "p"),
        proxy(ProxyScheme::Http, "", "u", "p"),
    ] {
        let error = guard.validate_proxy(&p).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidRequest);
        assert!(!format!("{error:?}").contains("hunter2"));
    }
}

/// CIDR blocks refused by default, written independently of the implementation.
const V4_BLOCKS: &[(u32, u32)] = &[
    (0x0000_0000, 8),
    (0x0a00_0000, 8),
    (0x6440_0000, 10),
    (0x7f00_0000, 8),
    (0xa9fe_0000, 16),
    (0xac10_0000, 12),
    (0xc000_0000, 24),
    (0xc000_0200, 24),
    (0xc058_6300, 24),
    (0xc0a8_0000, 16),
    (0xc612_0000, 15),
    (0xc633_6400, 24),
    (0xcb00_7100, 24),
    (0xe000_0000, 4),
    (0xf000_0000, 4),
    (0xa83f_8110, 32),
];

fn in_v4_block(ip: u32) -> bool {
    V4_BLOCKS
        .iter()
        .any(|(net, len)| (ip ^ net).checked_shr(32 - len).unwrap_or(0) == 0)
}

/// Uniform addresses rarely hit a block, so half are drawn from inside one.
fn any_v4() -> impl Strategy<Value = u32> {
    let inside = (0..V4_BLOCKS.len(), any::<u32>()).prop_map(|(i, noise)| {
        let (net, len) = V4_BLOCKS[i];
        net | noise.checked_shr(len).unwrap_or(0)
    });
    prop_oneof![any::<u32>(), inside]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2000))]

    #[test]
    fn v4_verdict_matches_the_cidr_table_in_every_wrapping(bits in any_v4()) {
        let guard = DefaultEgressGuard::default();
        let v4 = Ipv4Addr::from(bits);
        let expected = !in_v4_block(bits);
        let (hi, lo) = ((bits >> 16) as u16, bits as u16);
        for ip in [
            IpAddr::from(v4),
            v4.to_ipv6_mapped().into(),
            Ipv6Addr::new(0x64, 0xff9b, 0, 0, 0, 0, hi, lo).into(),
            Ipv6Addr::new(0x2002, hi, lo, 0, 0, 0, 0, 1).into(),
        ] {
            prop_assert_eq!(guard.validate_ip(ip).is_ok(), expected, "{}", ip);
        }
    }

    #[test]
    fn urls_agree_with_addresses_in_every_notation(bits in any_v4(), port in 1u16..) {
        let guard = DefaultEgressGuard::default();
        let [a, b, c, d] = bits.to_be_bytes();
        let expected = !in_v4_block(bits);
        for host in [
            format!("{a}.{b}.{c}.{d}"),
            format!("{bits}"),
            format!("{bits:#x}"),
            format!("{a:#o}.{b:#x}.{c}.{d}").replace("0o", "0"),
            format!("[::ffff:{a}.{b}.{c}.{d}]"),
        ] {
            let u = url(&format!("http://{host}:{port}/"));
            prop_assert_eq!(guard.validate_url(&u).is_ok(), expected, "{}", u);
        }
    }

    #[test]
    fn v6_outside_global_unicast_is_refused(bits in any::<u128>()) {
        let v6 = Ipv6Addr::from(bits);
        let wrapped = v6.to_ipv4_mapped().is_some() || v6.segments()[..6] == [0x64, 0xff9b, 0, 0, 0, 0];
        if bits >> 125 != 1 && !wrapped {
            prop_assert!(DefaultEgressGuard::default().validate_ip(v6.into()).is_err());
        }
    }

    #[test]
    fn metadata_stays_closed_whatever_the_url(
        private in any::<bool>(), port in 1u16.., path in "[a-z/]{0,12}", user in "[a-z]{0,5}",
    ) {
        let guard = DefaultEgressGuard::new(EgressPolicy { allow_private: private, ..EgressPolicy::default() });
        for host in ["169.254.169.254", "[::ffff:a9fe:a9fe]", "[fd00:ec2::254]", "2852039166"] {
            let u = url(&format!("http://{user}@{host}:{port}/{path}"));
            prop_assert!(guard.validate_url(&u).is_err());
        }
    }

    #[test]
    fn other_schemes_are_refused(scheme in "[a-z][a-z0-9+.-]{0,10}", rest in "[a-z0-9./:]{0,20}") {
        prop_assume!(!matches!(scheme.as_str(), "http" | "https" | "ws" | "wss"));
        if let Ok(u) = Url::parse(&format!("{scheme}://{rest}")) {
            prop_assert!(private_ok().validate_url(&u).is_err());
        }
    }

    #[test]
    fn arbitrary_urls_never_panic(s in "\\PC{0,60}") {
        for s in [s.clone(), format!("http://{s}")] {
            if let Ok(u) = Url::parse(&s) {
                let _ = DefaultEgressGuard::default().validate_url(&u);
            }
        }
    }

    #[test]
    fn proxy_errors_never_contain_the_password(
        pass in "QZ[A-Za-z0-9@:/?#]{6,20}", in_host in any::<bool>(), socks in any::<bool>(),
    ) {
        let scheme = if socks { ProxyScheme::Socks5 } else { ProxyScheme::Http };
        let host = if in_host { format!("u:{pass}@127.0.0.1") } else { "127.0.0.1".into() };
        let result = proxy_url(&proxy(scheme, &host, "u", &pass))
            .and_then(|u| DefaultEgressGuard::default().validate_url(&u));
        let error = result.unwrap_err();
        let shown = format!("{error} {error:?} {}", error.to_body());
        prop_assert!(!shown.contains(&pass));
    }
}
