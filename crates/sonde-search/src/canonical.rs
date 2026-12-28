//! URL cleaning, the deduplication key, and domain filters.

use sonde_proto::{SondeError, SondeResult, Url};

const TRACKING_PREFIXES: [&str; 6] = ["utm_", "pk_", "mtm_", "piwik_", "_hs", "__hs"];
const TRACKING_PARAMS: [&str; 26] = [
    "_ga",
    "_gl",
    "_openstat",
    "dclid",
    "epik",
    "fbclid",
    "gbraid",
    "gclid",
    "gclsrc",
    "hsctatracking",
    "igsh",
    "igshid",
    "mc_cid",
    "mc_eid",
    "mkt_tok",
    "msclkid",
    "oly_anon_id",
    "oly_enc_id",
    "ref_src",
    "ref_url",
    "srsltid",
    "ttclid",
    "twclid",
    "vero_id",
    "wbraid",
    "yclid",
];

fn is_tracking(pair: &str) -> bool {
    let name = pair.split('=').next().unwrap_or(pair).to_ascii_lowercase();
    TRACKING_PREFIXES.iter().any(|p| name.starts_with(p))
        || TRACKING_PARAMS.contains(&name.as_str())
}

/// The link to show: absolute http(s), without credentials, tracking parameters or
/// text fragments. Everything else stays as the site published it.
pub fn clean_url(raw: &str) -> Option<Url> {
    let mut url = Url::parse(raw.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none_or(str::is_empty) {
        return None;
    }
    url.set_username("").ok()?;
    url.set_password(None).ok()?;
    if let Some(query) = url.query() {
        let kept: Vec<&str> = query.split('&').filter(|p| !is_tracking(p)).collect();
        let kept = kept.join("&");
        url.set_query((!kept.is_empty()).then_some(kept.as_str()));
    }
    if url.fragment().is_some_and(|f| f.contains(":~:")) {
        url.set_fragment(None);
    }
    Some(url)
}

/// Decode escapes of characters that never need one and uppercase the rest, so
/// `Rust_%28language%29` equals `Rust_(language)`.
fn normalize_escapes(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(at) = rest.find('%') {
        out.push_str(&rest[..at]);
        let tail = &rest[at + 1..];
        match tail
            .get(..2)
            .filter(|h| h.bytes().all(|b| b.is_ascii_hexdigit()))
            .and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            Some(byte) => {
                let c = char::from(byte);
                if c.is_ascii_alphanumeric() || "-._~()!*',:@".contains(c) {
                    out.push(c);
                } else {
                    out.push_str(&format!("%{byte:02X}"));
                }
                rest = &tail[2..];
            }
            None => {
                // Escaped itself, or it could form a new escape with what follows.
                out.push_str("%25");
                rest = tail;
            }
        }
    }
    out.push_str(rest);
    out
}

fn strip_www(mut host: &str) -> &str {
    while let Some(rest) = host.strip_prefix("www.").filter(|r| r.contains('.')) {
        host = rest;
    }
    host
}

/// Deduplication key: equal for links that lead to the same page. Ignores scheme,
/// `www.`, trailing slashes, tracking parameters, parameter order and in-page anchors.
/// Idempotent. Use [`clean_url`] for the link to show.
pub fn canonicalize_url(raw: &str) -> Option<String> {
    clean_url(raw).map(|url| canonical_key(&url))
}

pub(crate) fn canonical_key(url: &Url) -> String {
    let host = url
        .host_str()
        .unwrap_or_default()
        .trim_end_matches('.')
        .replace(".m.wikipedia.org", ".wikipedia.org");
    let mut key = format!("https://{}", strip_www(&host));
    if let Some(port) = url.port().filter(|p| !matches!(p, 80 | 443)) {
        key.push_str(&format!(":{port}"));
    }
    key.push_str(normalize_escapes(url.path()).trim_end_matches('/'));
    if let Some(query) = url.query() {
        let query = normalize_escapes(query).replace("%20", "+");
        let mut pairs: Vec<&str> = query
            .split('&')
            .filter(|p| !p.is_empty() && !is_tracking(p))
            .collect();
        pairs.sort_by_key(|p| p.split('=').next());
        if !pairs.is_empty() {
            key.push('?');
            key.push_str(&pairs.join("&"));
        }
    }
    // Hash-routed apps keep the page identity in the fragment.
    if let Some(route) = url
        .fragment()
        .filter(|f| f.starts_with('/') || f.starts_with('!'))
    {
        key.push('#');
        key.push_str(route);
    }
    key
}

/// `host` is `domain` or one of its subdomains.
pub(crate) fn host_matches(host: &str, domain: &str) -> bool {
    host.strip_suffix(domain)
        .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
}

/// `include_domains` / `exclude_domains`. Exclusion wins.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DomainFilter {
    include: Vec<String>,
    exclude: Vec<String>,
}

fn parse_domain(raw: &str) -> SondeResult<String> {
    let bad = || {
        SondeError::invalid("invalid entry in include_domains or exclude_domains")
            .with_fix("Pass bare domains such as `docs.rs`, without a path.")
    };
    let trimmed = raw.trim();
    let bare = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(trimmed)
        .trim_start_matches("*.")
        .trim_start_matches('.')
        .trim_end_matches('/');
    if bare.is_empty() || bare.contains(|c: char| c.is_whitespace() || "/\\?#@:\"*".contains(c)) {
        return Err(bad());
    }
    // Lowercases and converts international names to punycode.
    let url = Url::parse(&format!("https://{bare}/")).map_err(|_| bad())?;
    let host = url.host_str().unwrap_or_default().trim_end_matches('.');
    if host.is_empty() {
        return Err(bad());
    }
    Ok(host.to_owned())
}

fn parse_domains(raw: &[String]) -> SondeResult<Vec<String>> {
    let mut all = raw
        .iter()
        .map(|d| parse_domain(d))
        .collect::<SondeResult<Vec<_>>>()?;
    all.sort_unstable();
    all.dedup();
    Ok(all)
}

impl DomainFilter {
    pub fn new(include: &[String], exclude: &[String]) -> SondeResult<Self> {
        Ok(Self {
            include: parse_domains(include)?,
            exclude: parse_domains(exclude)?,
        })
    }
    /// Normalized, sorted.
    pub fn include(&self) -> &[String] {
        &self.include
    }
    /// Normalized, sorted.
    pub fn exclude(&self) -> &[String] {
        &self.exclude
    }
    pub fn allows(&self, url: &Url) -> bool {
        let host = url.host_str().unwrap_or_default().trim_end_matches('.');
        // `www.example.com` in a filter also covers the bare domain.
        let hit = |d: &String| host_matches(host, d) || d.strip_prefix("www.") == Some(host);
        !self.exclude.iter().any(hit) && (self.include.is_empty() || self.include.iter().any(hit))
    }
    /// Whether an engine that only returns pages of `site` can contribute.
    pub(crate) fn may_match(&self, site: &str) -> bool {
        !self.exclude.iter().any(|d| host_matches(site, d))
            && (self.include.is_empty()
                || self
                    .include
                    .iter()
                    .any(|d| host_matches(site, d) || host_matches(d, site)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn key(s: &str) -> String {
        canonicalize_url(s).unwrap()
    }
    fn filter(include: &[&str], exclude: &[&str]) -> DomainFilter {
        let own = |l: &[&str]| l.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        DomainFilter::new(&own(include), &own(exclude)).unwrap()
    }

    #[test]
    fn equal_pages_share_a_key() {
        let want = "https://example.com/a?b=1&c=2";
        for same in [
            "http://www.example.com/a/?c=2&b=1",
            "https://EXAMPLE.com:443/a?b=1&utm_source=x&c=2&fbclid=y&gclid=z#section",
            "https://user:pw@example.com./a/?b=1&&c=2",
        ] {
            assert_eq!(key(same), want, "{same}");
        }
        assert_eq!(
            key("https://en.m.wikipedia.org/wiki/Rust_%28language%29"),
            key("https://en.wikipedia.org/wiki/Rust_(language)")
        );
    }

    #[test]
    fn different_pages_do_not() {
        assert_ne!(key("https://a.com/x?id=1"), key("https://a.com/x?id=2"));
        assert_ne!(key("https://a.com/#/one"), key("https://a.com/#/two"));
        assert_ne!(key("https://a.com:8080/"), key("https://a.com/"));
        assert_ne!(key("https://a.com/a%2Fb"), key("https://a.com/a/b"));
        assert_eq!(key("https://www.com/"), "https://www.com");
    }

    #[test]
    fn cleaning_keeps_the_published_form() {
        let clean = |s: &str| clean_url(s).unwrap().to_string();
        assert_eq!(
            clean("https://www.a.com/x/?z=%20&utm_medium=m&a=1#part"),
            "https://www.a.com/x/?z=%20&a=1#part"
        );
        assert_eq!(clean("http://a.com/?utm_id=1#:~:text=hi"), "http://a.com/");
        for bad in [
            "javascript:alert(1)",
            "/relative",
            "ftp://a.com/",
            "data:,x",
        ] {
            assert_eq!(clean_url(bad), None, "{bad}");
        }
    }

    #[test]
    fn domain_filter_is_strict() {
        let f = filter(&["https://Example.com/", ".gov"], &["ads.example.com"]);
        let allows = |s: &str| f.allows(&Url::parse(s).unwrap());
        assert!(allows("https://example.com/x"));
        assert!(allows("https://docs.example.com/x"));
        assert!(allows("https://www.nasa.gov/"));
        assert!(!allows("https://notexample.com/"));
        assert!(!allows("https://example.com.evil.net/"));
        assert!(!allows("https://x.ads.example.com/"));

        let www = filter(&["www.example.com"], &[]);
        assert!(www.allows(&Url::parse("https://example.com/").unwrap()));
        assert!(!www.allows(&Url::parse("https://blog.example.com/").unwrap()));
        assert_eq!(
            filter(&["münchen.de"], &[]).include(),
            ["xn--mnchen-3ya.de"]
        );

        assert!(filter(&["en.wikipedia.org"], &[]).may_match("wikipedia.org"));
        assert!(!filter(&["docs.rs"], &[]).may_match("wikipedia.org"));
        assert!(!filter(&[], &["wikipedia.org"]).may_match("wikipedia.org"));
        assert!(filter(&[], &["en.wikipedia.org"]).may_match("wikipedia.org"));
    }

    #[test]
    fn a_stray_percent_sign_does_not_make_new_escapes() {
        let once = canonicalize_url("https://a.com/?%2%31").unwrap();
        assert_eq!(canonicalize_url(&once).unwrap(), once);
    }

    #[test]
    fn malformed_domains_are_rejected() {
        for bad in ["", "  ", "a.com/path", "a.com OR site:b.com", "a\"b", "*"] {
            assert!(DomainFilter::new(&[bad.to_owned()], &[]).is_err(), "{bad}");
        }
    }

    proptest! {
        #[test]
        fn canonicalization_is_idempotent(
            scheme in "https?", www in "(www\\.){0,2}", host in "[a-z]{1,8}\\.(com|de|org)",
            port in prop::option::of(1u16..), path in "(/[a-zA-Z0-9%._~() -]{0,8}){0,4}/{0,2}",
            query in "([a-z%+ ]{0,4}=?[a-zA-Z0-9%+' ]{0,6}&?){0,4}", frag in "(#[/!a-z]{0,5})?",
        ) {
            let port = port.map(|p| format!(":{p}")).unwrap_or_default();
            let raw = format!("{scheme}://{www}{host}{port}{path}?{query}{frag}");
            let once = canonicalize_url(&raw).unwrap();
            prop_assert_eq!(canonicalize_url(&once).unwrap(), once);
        }

        #[test]
        fn noise_never_changes_the_key(
            host in "[a-z]{1,8}\\.(com|de)", path in "(/[a-z0-9]{1,6}){0,3}",
            mut params in prop::collection::btree_map("q[a-z]{0,4}", "[a-z0-9]{0,5}", 0..4),
            tracker in "(utm_[a-z]{1,8}|fbclid|GCLID|msclkid)", value in "[a-zA-Z0-9]{0,8}",
        ) {
            let join = |p: Vec<String>| if p.is_empty() { String::new() } else { format!("?{}", p.join("&")) };
            let plain: Vec<_> = params.iter().map(|(k, v)| format!("{k}={v}")).collect();
            params.insert(tracker, value);
            let noisy: Vec<_> = params.iter().rev().map(|(k, v)| format!("{k}={v}")).collect();
            prop_assert_eq!(
                canonicalize_url(&format!("https://{host}{path}{}", join(plain))),
                canonicalize_url(&format!("http://www.{host}{path}/{}#top", join(noisy)))
            );
        }

        #[test]
        fn arbitrary_input_never_panics(raw in ".{0,80}") {
            let _ = canonicalize_url(&raw);
            let _ = canonicalize_url(&format!("https://a.com/{raw}"));
            let _ = DomainFilter::new(std::slice::from_ref(&raw), &[]);
        }
    }
}
