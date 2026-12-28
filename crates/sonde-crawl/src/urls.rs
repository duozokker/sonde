//! URL canonicalization, deduplication keys and crawl scope.

use crate::scrape::Pipeline;
use sonde_proto::CrawlRequest;
use std::fmt::Write as _;
use url::Url;

const TRACKING_PARAMS: [&str; 6] = ["fbclid", "gclid", "msclkid", "mc_cid", "mc_eid", "yclid"];

/// Extensions that never contain a page worth scraping.
const ASSET_EXTENSIONS: [&str; 34] = [
    "7z", "apk", "avi", "avif", "bin", "bmp", "bz2", "css", "dmg", "eot", "exe", "gif", "gz",
    "ico", "iso", "jpeg", "jpg", "js", "mjs", "mov", "mp3", "mp4", "msi", "ogg", "otf", "png",
    "svg", "tar", "tif", "ttf", "wav", "webm", "webp", "woff",
];

/// Whether the fragment is a client-side route (`#/products`, `#!/x`), a page of its own
/// that only a browser can show.
pub(crate) fn is_hash_route(url: &Url) -> bool {
    url.fragment()
        .is_some_and(|f| f.starts_with('/') || f.starts_with("!/"))
}

/// The form of a URL that gets fetched and reported: no credentials, no trailing host
/// dot, no tracking parameters and no fragment unless it is a hash route such as
/// `#/products`. Idempotent.
pub fn normalize_url(url: &Url) -> Url {
    let mut out = url.clone();
    if !is_hash_route(&out) {
        out.set_fragment(None);
    }
    // Both fail only for URLs that cannot carry credentials at all.
    let _ = out.set_username("");
    let _ = out.set_password(None);
    if let Some(host) = out.host_str().filter(|h| h.ends_with('.')) {
        let trimmed = host.trim_end_matches('.').to_owned();
        let _ = out.set_host(Some(&trimmed));
    }
    if let Some(query) = out.query() {
        let kept = query
            .split('&')
            .filter(|pair| !pair.is_empty() && !is_tracking(pair))
            .collect::<Vec<_>>()
            .join("&");
        out.set_query((!kept.is_empty()).then_some(kept.as_str()));
    }
    out
}

fn is_tracking(pair: &str) -> bool {
    let name = pair.split('=').next().unwrap_or_default();
    let name = name.to_ascii_lowercase();
    name.starts_with("utm_") || TRACKING_PARAMS.contains(&name.as_str())
}

/// Identity of a page for deduplication. Ignores the scheme, `www.`, trailing
/// slashes, query parameter order and percent-encoding spelling.
pub fn dedup_key(url: &Url) -> String {
    let url = normalize_url(url);
    let mut key = bare_host(&url).to_owned();
    if let Some(port) = url.port() {
        let _ = write!(key, ":{port}");
    }
    let path = normalize_percent(url.path());
    let trimmed = path.trim_end_matches('/');
    key.push_str(if trimmed.is_empty() { "/" } else { trimmed });
    let mut params: Vec<String> = url
        .query()
        .unwrap_or_default()
        .split('&')
        .filter(|p| !p.is_empty())
        .map(normalize_percent)
        .collect();
    params.sort_unstable();
    if !params.is_empty() {
        key.push('?');
        key.push_str(&params.join("&"));
    }
    if let Some(route) = url.fragment() {
        key.push('#');
        key.push_str(&normalize_percent(route));
    }
    key
}

/// One spelling per percent-encoded string: unreserved characters decoded, other
/// escapes upper-cased, non-ASCII and stray `%` encoded.
pub(crate) fn normalize_percent(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let hex = |i: usize| bytes.get(i).and_then(|b| char::from(*b).to_digit(16));
    let mut i = 0;
    while i < bytes.len() {
        let byte = bytes[i];
        if byte == b'%' {
            if let (Some(hi), Some(lo)) = (hex(i + 1), hex(i + 2)) {
                // Two hex digits always fit in a byte.
                let value = (hi * 16 + lo) as u8;
                if value.is_ascii_alphanumeric() || b"-._~".contains(&value) {
                    out.push(char::from(value));
                } else {
                    let _ = write!(out, "%{value:02X}");
                }
                i += 3;
                continue;
            }
            out.push_str("%25");
        } else if byte.is_ascii() {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
        i += 1;
    }
    out
}

pub(crate) fn is_web(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https") && url.host_str().is_some()
}

pub(crate) fn bare_host(url: &Url) -> &str {
    let host = url.host_str().unwrap_or_default().trim_end_matches('.');
    host.strip_prefix("www.").unwrap_or(host)
}

/// `scheme://host:port/` of a web URL.
pub(crate) fn origin_of(url: &Url) -> Url {
    let mut origin = normalize_url(url);
    origin.set_path("/");
    origin.set_query(None);
    origin.set_fragment(None);
    origin
}

pub(crate) fn is_asset(url: &Url) -> bool {
    let file = url.path().rsplit('/').next().unwrap_or_default();
    file.rsplit_once('.')
        .is_some_and(|(_, ext)| ASSET_EXTENSIONS.iter().any(|a| a.eq_ignore_ascii_case(ext)))
}

/// Which URLs are the same page to one job.
pub(crate) struct Identity {
    /// Without a browser every hash route shows the same document.
    routes: bool,
    ignore_query: bool,
}

impl Identity {
    pub fn new(pipeline: &Pipeline, request: &CrawlRequest) -> Self {
        Self {
            routes: pipeline.shows_routes(request.scrape.render),
            ignore_query: request.ignore_query,
        }
    }

    pub fn normalize(&self, url: &Url) -> Url {
        let mut url = normalize_url(url);
        if !self.routes {
            url.set_fragment(None);
        }
        url
    }

    pub fn key(&self, url: &Url) -> String {
        let mut url = self.normalize(url);
        if self.ignore_query {
            url.set_query(None);
        }
        dedup_key(&url)
    }
}

/// The part of a site that a start URL points at: everything below its path. Used to
/// spend a page limit there first.
#[derive(Debug, Clone)]
pub(crate) struct Section {
    /// Host and path without trailing slashes.
    roots: Vec<(String, String)>,
}

impl Section {
    pub fn new(start: &Url) -> Self {
        Self {
            roots: vec![Self::root(start)],
        }
    }

    fn root(url: &Url) -> (String, String) {
        let path = normalize_percent(url.path());
        (
            bare_host(url).to_owned(),
            path.trim_end_matches('/').to_owned(),
        )
    }

    /// Also accept what is below `url`, e.g. where the start URL redirected to.
    pub fn add(&mut self, url: &Url) {
        let root = Self::root(url);
        // A redirect to the front page must not turn the section into the whole site.
        if !root.1.is_empty() {
            self.roots.push(root);
        }
    }

    /// The start URL has no path, so there is nothing to prefer.
    pub fn is_whole_site(&self) -> bool {
        self.roots.iter().any(|(_, path)| path.is_empty())
    }

    pub fn contains(&self, url: &Url) -> bool {
        let path = normalize_percent(url.path());
        self.is_whole_site()
            || self.roots.iter().any(|(host, root)| {
                bare_host(url) == host
                    && path
                        .strip_prefix(root.as_str())
                        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            })
    }
}

/// Which hosts belong to a crawl or map.
#[derive(Debug, Clone)]
pub(crate) struct Scope {
    bases: Vec<(String, Option<u16>)>,
    subdomains: bool,
    external: bool,
}

impl Scope {
    pub fn new(seed: &Url, subdomains: bool, external: bool) -> Self {
        let mut scope = Self {
            bases: Vec::new(),
            subdomains,
            external,
        };
        scope.add(seed);
        scope
    }

    /// Also accept the host of `url`, e.g. where the seed redirected to.
    pub fn add(&mut self, url: &Url) {
        self.bases.push((bare_host(url).to_owned(), url.port()));
    }

    pub fn contains(&self, url: &Url) -> bool {
        if !is_web(url) {
            return false;
        }
        let host = bare_host(url);
        self.external
            || self.bases.iter().any(|(base, port)| {
                url.port() == *port
                    && (host == base
                        || self.subdomains
                            && host
                                .strip_suffix(base.as_str())
                                .is_some_and(|sub| sub.ends_with('.')))
            })
    }
}
