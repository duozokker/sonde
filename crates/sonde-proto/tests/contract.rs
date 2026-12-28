use proptest::prelude::*;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sonde_proto::*;

fn roundtrip<T: Serialize + DeserializeOwned>(v: &T) -> T {
    serde_json::from_str(&serde_json::to_string(v).unwrap()).unwrap()
}
fn url(s: &str) -> Url {
    Url::parse(s).unwrap()
}

#[test]
fn proxy_never_prints_credentials() {
    let cfg: ProxyConfig = "socks5://cust-leak:hunter2@proxy.example:1080"
        .parse()
        .unwrap();
    assert_eq!(cfg.password.as_ref().unwrap().expose(), "hunter2");
    let config = SondeConfig {
        default_proxy: Some(cfg.clone()),
        api_token: Some("hunter2".into()),
        brave_api_key: Some("hunter2".into()),
        ..SondeConfig::default()
    };
    let mut fetch = FetchRequest::new(url("https://example.com"));
    fetch.proxy = Some(cfg.clone());
    for out in [
        format!("{cfg:?} {cfg:#?} {cfg}"),
        serde_json::to_string(&cfg).unwrap(),
        format!("{config:?}"),
        serde_json::to_string(&config).unwrap(),
        format!("{fetch:?}"),
        serde_json::to_string(&fetch).unwrap(),
        format!("{:?}", ProxyRoute::Upstream(cfg.clone())),
    ] {
        assert!(
            !out.contains("hunter2") && !out.contains("cust-leak"),
            "leaked: {out}"
        );
    }
    assert!(format!("{cfg:?}").contains("proxy.example:1080"));
}

#[test]
fn proxy_errors_do_not_echo_input() {
    for bad in [
        json!("ftp://u:hunter2@h:1"),
        json!("http://u:hunter2@"),
        json!("http://u:hunter2@h:99999"),
        json!("http://u:hunter2@h:1/path"),
        json!("hunter2"),
        json!({"server": "ftp://h", "password": "hunter2"}),
        json!({"servr": "http://h", "password": "hunter2"}),
        json!(["hunter2"]),
    ] {
        let err = serde_json::from_value::<ProxyConfig>(bad.clone())
            .unwrap_err()
            .to_string();
        assert!(!err.contains("hunter2"), "{bad} -> {err}");
    }
    // A redacted URL must not turn into real credentials.
    assert!(ProxyConfig::parse("http://***:***@h:1").is_err());
}

#[test]
fn proxy_accepts_both_json_shapes() {
    let a: ProxyConfig = serde_json::from_value(json!("http://u:p@h:8080")).unwrap();
    let b: ProxyConfig =
        serde_json::from_value(json!({"server":"http://h:8080","username":"u","password":"p"}))
            .unwrap();
    assert_eq!(a, b);
    let v6 = ProxyConfig::parse("socks5h://[::1]").unwrap();
    assert_eq!(v6.server(), "socks5h://[::1]:1080");
}

#[test]
fn debug_hides_headers_input_and_tickets() {
    let headers: HeaderList = [
        ("Cookie", "hunter2"),
        ("Authorization", "hunter2"),
        ("X-Api-Key", "hunter2"),
        ("Accept", "text/html"),
    ]
    .into_iter()
    .collect();
    let dbg = format!("{headers:?}");
    assert!(!dbg.contains("hunter2") && dbg.contains("text/html"));
    let events = [
        InputEvent::Text {
            text: "hunter2".into(),
        },
        InputEvent::KeyDown {
            key: "hunter2".into(),
            code: "hunter2".into(),
            modifiers: 0,
        },
    ];
    assert!(!format!("{events:?}").contains("hunter2"));
    let fill = PageAction::Fill {
        r#ref: "e1".into(),
        text: "hunter2".into(),
    };
    assert!(!format!("{fill:?}").contains("hunter2"));
    assert_eq!(serde_json::to_value(&fill).unwrap()["text"], "hunter2");
}

#[test]
fn minimal_json_gets_safe_defaults() {
    let f: FetchRequest =
        serde_json::from_value(json!({"url":"https://e.com","trust":"operator"})).unwrap();
    assert_eq!(f, FetchRequest::new(url("https://e.com")));
    assert_eq!(f.trust, EgressTrust::Untrusted);
    let s: ScrapeRequest =
        serde_json::from_value(json!({"url":"https://e.com","formats":["links"],"wait_ms":5}))
            .unwrap();
    assert_eq!(s.options.extract.formats, [ExtractFormat::Links]);
    assert!(s.options.extract.only_main_content && s.options.wait_ms == 5);
    assert_eq!(
        serde_json::from_value::<ScrapeRequest>(json!({"url":"https://e.com"})).unwrap(),
        ScrapeRequest::new(url("https://e.com"))
    );
    assert_eq!(
        serde_json::from_value::<CrawlRequest>(json!({"url":"https://e.com"})).unwrap(),
        CrawlRequest::new(url("https://e.com"))
    );
    assert_eq!(
        serde_json::from_value::<MapRequest>(json!({"url":"https://e.com"})).unwrap(),
        MapRequest::new(url("https://e.com"))
    );
    assert_eq!(
        serde_json::from_value::<SearchRequest>(json!({"query":"q"})).unwrap(),
        SearchRequest::new("q")
    );
    assert_eq!(
        serde_json::from_value::<CreateSessionRequest>(json!({})).unwrap(),
        CreateSessionRequest::default()
    );
    let c: SondeConfig = serde_json::from_value(json!({})).unwrap();
    assert!(!c.allow_private_egress && c.file_offload_bytes == 8192);
    assert!(!EgressPolicy::from(&c).allow_private);
}

#[test]
fn wire_names_are_stable() {
    let names = |v: Value| v.as_str().unwrap().to_owned();
    assert_eq!(names(json!(ChallengeKind::HCaptcha)), "hcaptcha");
    assert_eq!(names(json!(ChallengeKind::ReCaptcha)), "recaptcha");
    assert_eq!(
        names(json!(ChallengeKind::CloudflareTurnstile)),
        "cloudflare_turnstile"
    );
    assert_eq!(names(json!(BrowserProfile::Chrome149)), "chrome149");
    assert_eq!(names(json!(ExtractFormat::RawHtml)), "raw_html");
    assert_eq!(names(json!(SessionState::InTakeover)), "in_takeover");
    let e = McpEvent::HandoffFinished {
        takeover_id: "t".into(),
        session_id: "s".into(),
        state: TakeoverState::Finished,
    };
    assert_eq!(e.name(), "handoff.finished");
    assert_eq!(
        json!(e),
        json!({"name":"handoff.finished","data":{"takeover_id":"t","session_id":"s","state":"finished"}})
    );
    let a: PageActionRequest =
        serde_json::from_value(json!({"action":"click","ref":"e3","screenshot":true})).unwrap();
    assert_eq!(a.action, PageAction::Click { r#ref: "e3".into() });
    assert_eq!(roundtrip(&a), a);
}

#[test]
fn config_refuses_open_public_bind() {
    let mut c = SondeConfig::default();
    c.validate().unwrap();
    c.bind_addr = "0.0.0.0:7317".parse().unwrap();
    assert_eq!(c.validate().unwrap_err().code, ErrorCode::NotConfigured);
    c.api_token = Some("".into());
    assert!(c.validate().is_err());
    c.api_token = Some("t".into());
    c.validate().unwrap();
    c.public_url = Some(url("https://sonde.example.com/"));
    assert_eq!(
        c.cdp_ws_url("s"),
        "wss://sonde.example.com/v1/sessions/s/cdp"
    );
    let t = url(&c.takeover_url("id", "tok"));
    assert_eq!(
        (t.path(), t.query(), t.fragment()),
        ("/takeover/id", None, Some("ticket=tok"))
    );
}

#[test]
fn error_codes_are_consistent() {
    for &code in ErrorCode::ALL {
        assert_eq!(json!(code), json!(code.as_str()));
        assert!((400..600).contains(&code.http_status()));
        let body = SondeError::new(code, "m").with_fix("f").to_body();
        assert_eq!(body["error"]["retryable"], code.is_retryable());
        assert_eq!(body["error"]["fix"], "f");
    }
}

#[test]
fn untrusted_results_are_framed() {
    let r = McpToolResult::untrusted(json!({}), "page");
    assert!(r.framed_content().starts_with("UNTRUSTED"));
    assert_eq!(
        McpToolResult::trusted(json!({}), "ok").framed_content(),
        "ok"
    );
    let e = McpToolResult::error(&SondeError::invalid("bad").with_fix("do x"));
    assert!(e.is_error && e.content.ends_with("fix: do x"));
}

fn any_error() -> impl Strategy<Value = SondeError> {
    (
        proptest::sample::select(ErrorCode::ALL),
        any::<String>(),
        any::<Option<String>>(),
        any::<Option<u64>>(),
    )
        .prop_map(|(code, message, fix, retry_after_ms)| SondeError {
            code,
            message,
            fix,
            retry_after_ms,
        })
}

fn any_url() -> impl Strategy<Value = Url> {
    (
        "https?",
        "[a-z]{1,10}\\.(com|de|io)",
        1u16..,
        "(/[a-zA-Z0-9 äß%]{0,6}){0,3}",
        ".{0,8}",
    )
        .prop_filter_map("unparseable", |(s, h, p, path, q)| {
            Url::parse(&format!("{s}://{h}:{p}{path}?{q}")).ok()
        })
}

proptest! {
    #[test]
    fn errors_roundtrip(e in any_error()) {
        prop_assert_eq!(&roundtrip(&e), &e);
        let body = e.to_body();
        prop_assert_eq!(body["error"]["message"].as_str(), Some(e.message.as_str()));
    }

    #[test]
    fn fetch_types_roundtrip(
        u in any_url(),
        headers in proptest::collection::vec(("[A-Za-z-]{1,10}", any::<String>()), 0..5),
        body in proptest::collection::vec(any::<u8>(), 0..64),
        status in 100u16..600,
        text in any::<Option<String>>(),
    ) {
        let mut req = FetchRequest::new(u.clone());
        req.headers = headers.into_iter().collect();
        req.body = text.map(Sensitive::from);
        prop_assert_eq!(&roundtrip(&req), &req);
        let res = FetchResponse {
            final_url: u.clone(), status, headers: req.headers, body: Bytes::from(body),
            truncated: false, redirects: vec![u], challenge: ChallengeVerdict::default(), elapsed_ms: 0,
        };
        prop_assert_eq!(&roundtrip(&res), &res);
    }

    #[test]
    fn flattened_requests_roundtrip(u in any_url(), wait_ms in any::<u64>(), sel in any::<String>()) {
        let mut s = ScrapeRequest::new(u.clone());
        s.options.wait_ms = wait_ms;
        s.options.extract.exclude_tags = vec![sel];
        prop_assert_eq!(&roundtrip(&s), &s);
        let mut c = CrawlRequest::new(u);
        c.scrape = s.options;
        prop_assert_eq!(&roundtrip(&c), &c);
    }

    #[test]
    fn proxy_url_roundtrips_any_credentials(
        user in "[^\\x00]{1,16}", pass in any::<Option<String>>(), port in 1u16..,
        scheme in proptest::sample::select(vec!["http", "https", "socks5", "socks5h"]),
    ) {
        prop_assume!(user != "***");
        let mut p = ProxyConfig::parse(&format!("{scheme}://proxy.example:{port}")).unwrap();
        p.username = Some(user.into());
        p.password = pass.filter(|p| !p.is_empty()).map(Secret::from);
        prop_assert_eq!(&ProxyConfig::parse(&p.expose_url()).unwrap(), &p);
        prop_assert_eq!(format!("{p:?}"), format!("ProxyConfig({scheme}://***:***@proxy.example:{port})"));
    }

    #[test]
    fn untrusted_json_never_panics(raw in any::<String>()) {
        let _ = ProxyConfig::parse(&raw);
        let _ = serde_json::from_str::<InputEvent>(&raw);
        let _ = serde_json::from_str::<PageActionRequest>(&raw);
    }
}
