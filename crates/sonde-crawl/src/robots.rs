//! `robots.txt` parsing and matching (RFC 9309, plus `Crawl-delay` and `Sitemap`).

use crate::urls::normalize_percent;
use std::time::Duration;
use url::Url;

/// Product token matched against `User-agent` lines.
pub const ROBOTS_AGENT: &str = "sonde";

const MAX_BYTES: usize = 512 * 1024;
const MAX_RULES: usize = 4096;
const MAX_PATTERN: usize = 2048;
const MAX_SITEMAPS: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Rule {
    allow: bool,
    pattern: String,
}

#[derive(Debug, Clone, Default)]
struct Group {
    rules: Vec<Rule>,
    crawl_delay: Option<Duration>,
}

/// The rules of one `robots.txt` that apply to us.
#[derive(Debug, Clone, Default)]
pub struct Robots {
    group: Group,
    sitemaps: Vec<String>,
}

impl Robots {
    /// Never fails: unknown lines are ignored.
    pub fn parse(body: &[u8]) -> Self {
        let body = &body[..body.len().min(MAX_BYTES)];
        let text = String::from_utf8_lossy(body);
        let text = text.trim_start_matches('\u{feff}');

        let (mut ours, mut star) = (Group::default(), Group::default());
        let mut has_ours = false;
        let (mut for_us, mut for_all) = (false, false);
        let mut reading_agents = false;
        let mut sitemaps = Vec::new();

        for line in text.split(['\n', '\r']) {
            let line = line.split('#').next().unwrap_or_default();
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            let value = value.trim();
            match key.trim().to_ascii_lowercase().as_str() {
                "user-agent" => {
                    if !reading_agents {
                        (for_us, for_all) = (false, false);
                        reading_agents = true;
                    }
                    let token: String = value
                        .chars()
                        .take_while(|c| c.is_ascii_alphabetic() || matches!(c, '-' | '_'))
                        .collect();
                    if value.starts_with('*') {
                        for_all = true;
                    } else if token.eq_ignore_ascii_case(ROBOTS_AGENT)
                        || token.eq_ignore_ascii_case("sondebot")
                    {
                        for_us = true;
                        has_ours = true;
                    }
                }
                kind @ ("allow" | "disallow") => {
                    reading_agents = false;
                    if value.is_empty() || value.len() > MAX_PATTERN {
                        continue;
                    }
                    let rule = Rule {
                        allow: kind == "allow",
                        pattern: normalize_percent(value),
                    };
                    for (applies, group) in [(for_us, &mut ours), (for_all, &mut star)] {
                        if applies && group.rules.len() < MAX_RULES {
                            group.rules.push(rule.clone());
                        }
                    }
                }
                "crawl-delay" => {
                    reading_agents = false;
                    let delay = value
                        .parse::<f64>()
                        .ok()
                        .and_then(|s| Duration::try_from_secs_f64(s).ok());
                    for (applies, group) in [(for_us, &mut ours), (for_all, &mut star)] {
                        if applies {
                            group.crawl_delay = delay.or(group.crawl_delay);
                        }
                    }
                }
                "sitemap" if !value.is_empty() && sitemaps.len() < MAX_SITEMAPS => {
                    sitemaps.push(value.to_owned());
                }
                _ => {}
            }
        }
        Self {
            group: if has_ours { ours } else { star },
            sitemaps,
        }
    }

    /// Whether the path and query of `url` may be fetched.
    pub fn is_allowed(&self, url: &Url) -> bool {
        match url.query() {
            Some(q) => self.allows_path(&format!("{}?{q}", url.path())),
            None => self.allows_path(url.path()),
        }
    }

    /// The longest matching pattern wins; `Allow` wins a tie.
    pub fn allows_path(&self, path: &str) -> bool {
        if path == "/robots.txt" {
            return true;
        }
        let path = normalize_percent(path);
        self.group
            .rules
            .iter()
            .filter(|r| pattern_matches(&r.pattern, &path))
            .max_by_key(|r| (r.pattern.len(), r.allow))
            .is_none_or(|r| r.allow)
    }

    pub fn crawl_delay(&self) -> Option<Duration> {
        self.group.crawl_delay
    }

    /// `Sitemap:` values as written.
    pub fn sitemaps(&self) -> &[String] {
        &self.sitemaps
    }
}

/// Prefix match where `*` is any run of characters and a final `$` anchors the end.
pub(crate) fn pattern_matches(pattern: &str, path: &str) -> bool {
    let (pattern, anchored) = match pattern.strip_suffix('$') {
        Some(p) => (p, true),
        None => (pattern, false),
    };
    let mut parts = pattern.split('*');
    let Some(mut rest) = path.strip_prefix(parts.next().unwrap_or_default()) else {
        return false;
    };
    let mut parts = parts.peekable();
    if parts.peek().is_none() {
        return !anchored || rest.is_empty();
    }
    while let Some(part) = parts.next() {
        if anchored && parts.peek().is_none() {
            return rest.ends_with(part);
        }
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    true
}
