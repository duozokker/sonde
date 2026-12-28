use super::*;
use proptest::prelude::*;
use sonde_proto::SondeRuntime;
use sonde_proto::mock::MockRuntime;

fn run(html: &str, headers: &[(&str, &str)], dns: &[DnsRecord]) -> Vec<Tech> {
    let url = Url::parse("https://shop.example/").unwrap();
    let headers = headers.iter().copied().collect();
    detect(&Site {
        url: &url,
        html,
        headers: &headers,
        dns,
    })
}

fn names(found: &[Tech]) -> Vec<&str> {
    found.iter().map(|t| t.name.as_str()).collect()
}

fn record(kind: &'static str, value: &str) -> DnsRecord {
    DnsRecord {
        name: "shop.example".into(),
        kind,
        value: value.into(),
    }
}

#[test]
fn every_rule_compiles_and_finds_a_place() {
    let rules = &*RULES;
    assert!(rules.techs.len() > 3000);
    let broken: Vec<_> = rules
        .rules
        .iter()
        .filter(|r| Regex::new(&r.pattern).is_err())
        .map(|r| &r.pattern)
        .collect();
    assert!(
        broken.is_empty(),
        "drop these in refresh-tech.py: {broken:?}"
    );
    assert!(rules.techs.iter().all(|t| !t.categories.is_empty()));
}

#[test]
fn a_shop_shows_its_parts_with_evidence() {
    let html = r#"<html><head><meta name="generator" content="WordPress 6.4.2">
        <script src="/wp-content/plugins/woocommerce/assets/js/woocommerce.min.js?ver=8.5.1"></script>
        <script async src="https://www.googletagmanager.com/gtag/js?id=G-ABC1234567"></script></head>
        <body class="home woocommerce"><a href="https://calendly.com/x" target="_blank">Book</a></body></html>"#;
    let dns = [
        record("MX", "10 aspmx.l.google.com."),
        record("AS", "HETZNER-AS, DE"),
    ];
    let found = run(
        html,
        &[
            ("Server", "nginx/1.24.0"),
            ("Set-Cookie", "PHPSESSID=secret; path=/"),
        ],
        &dns,
    );
    let get = |name: &str| {
        found
            .iter()
            .find(|t| t.name == name)
            .unwrap_or_else(|| panic!("{name}: {found:?}"))
    };
    assert_eq!(get("WordPress").version.as_deref(), Some("6.4.2"));
    assert_eq!(get("WordPress").evidence, "meta generator: WordPress 6.4.2");
    assert_eq!(get("WooCommerce").categories[0], "Ecommerce");
    assert_eq!(get("Nginx").version.as_deref(), Some("1.24.0"));
    assert_eq!(
        get("Google Workspace").evidence,
        "dns mx: 10 aspmx.l.google.com."
    );
    assert_eq!(get("HETZNER-AS, DE").categories, ["Hosting"]);
    assert!(get("Calendly").evidence.contains("calendly.com/"));
    assert!(names(&found).contains(&"Google Analytics"));
    assert!(found.iter().all(|t| !t.evidence.contains("secret")));
}

#[test]
fn a_mail_server_without_a_rule_is_named_by_its_domain() {
    let found = run("<p>Hi", &[], &[record("MX", "10 mx1.mail.example.net.")]);
    assert_eq!(names(&found), ["example.net"]);
    assert!(run("<p>We like WordPress and Shopify.</p>", &[], &[]).is_empty());
}

#[tokio::test]
async fn dns_that_does_not_answer_is_left_out() {
    let rt = MockRuntime::default();
    let url = Url::parse("https://shop.example/").unwrap();
    assert!(dns(&url, &*rt.fetcher()).await.is_empty());
}

proptest! {
    #[test]
    fn hostile_pages_are_safe(html in "[<>a-z\"'=/ é!-]{0,400}") {
        run(&html, &[], &[]);
    }
}
