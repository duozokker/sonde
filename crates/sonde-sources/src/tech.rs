//! What a site runs on, from its HTML, headers and DNS, each finding with its evidence.
//!
//! The rules are Wappalyzer's last MIT release, see `data/refresh-tech.py`. Like
//! wappalyzergo (MIT, Copyright ProjectDiscovery), one pass looks for the literal text
//! every rule needs, and only rules whose text occurs run their regex.

use crate::html::{Tag, tags};
use aho_corasick::AhoCorasick;
use futures_util::future::join4;
use regex::{Regex, RegexBuilder};
use regex_syntax::hir::{Hir, HirKind};
use serde_json::Value;
use sonde_proto::{BrowserProfile, FetchRequest, Fetcher, HeaderList, Tech, Url};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{LazyLock, OnceLock},
};

/// Larger pages are cut: what a site is built with shows early.
const MAX_HTML: usize = 2 * 1024 * 1024;
/// Shorter literals occur everywhere and save nothing.
const MIN_LITERAL: usize = 3;
/// Sum of a technology's matching rules, in percent, below which it is a guess.
const MIN_CONFIDENCE: u32 = 50;

#[derive(Clone, Copy, PartialEq)]
enum Place {
    Html,
    Src,
    Script,
    Url,
    Header,
    Cookie,
    Meta,
    Dns,
}

struct Rule {
    tech: usize,
    place: Place,
    /// Lowercase name of the header, cookie, meta tag or DNS record type.
    key: String,
    pattern: String,
    /// Empty when the presence of `key` is enough.
    regex: OnceLock<Option<Regex>>,
    version: Option<String>,
    confidence: u32,
}

struct Known {
    name: String,
    categories: Vec<String>,
    implies: Vec<String>,
    requires: Vec<String>,
    excludes: Vec<String>,
}

struct Rules {
    techs: Vec<Known>,
    rules: Vec<Rule>,
    literals: AhoCorasick,
    /// The rules that need the literal of the same index.
    by_literal: Vec<Vec<usize>>,
    always: Vec<usize>,
}

static RULES: LazyLock<Rules> = LazyLock::new(|| Rules::parse(include_str!("../data/tech.jsonl")));

fn strings(v: &Value) -> Vec<String> {
    let list = v.as_array().into_iter().flatten();
    list.filter_map(Value::as_str).map(str::to_owned).collect()
}

/// The part of an `implies` or `requires` entry before its options.
fn bare(names: &Value) -> Vec<String> {
    let name = |s: String| s.split("\\;").next().unwrap_or_default().to_owned();
    strings(names).into_iter().map(name).collect()
}

/// The longest text every match contains, lowercase.
fn literal(hir: &Hir) -> String {
    let longest = |parts: Vec<String>| {
        parts
            .into_iter()
            .max_by_key(String::len)
            .unwrap_or_default()
    };
    match hir.kind() {
        HirKind::Literal(l) => String::from_utf8_lossy(&l.0).to_ascii_lowercase(),
        HirKind::Capture(c) => literal(&c.sub),
        HirKind::Repetition(r) if r.min > 0 => literal(&r.sub),
        HirKind::Concat(parts) => longest(parts.iter().map(literal).collect()),
        _ => String::new(),
    }
}

impl Rules {
    fn parse(data: &str) -> Self {
        let mut lines = data
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok());
        let categories = lines.next().unwrap_or_default();
        let (mut techs, mut rules) = (Vec::new(), Vec::new());
        for t in lines {
            let mut add = |place, key: &str, patterns: &Value| {
                for raw in strings(patterns) {
                    let mut parts = raw.split("\\;");
                    let pattern = parts.next().unwrap_or_default().to_owned();
                    let options: HashMap<_, _> = parts.filter_map(|p| p.split_once(':')).collect();
                    rules.push(Rule {
                        tech: techs.len(),
                        place,
                        key: key.to_ascii_lowercase(),
                        pattern,
                        regex: OnceLock::new(),
                        version: options.get("version").map(|v| (*v).to_owned()),
                        confidence: options
                            .get("confidence")
                            .and_then(|c| c.parse().ok())
                            .unwrap_or(100),
                    });
                }
            };
            for (name, place) in [
                ("html", Place::Html),
                ("src", Place::Src),
                ("script", Place::Script),
                ("url", Place::Url),
            ] {
                add(place, "", &t[name]);
            }
            for (name, place) in [
                ("headers", Place::Header),
                ("cookies", Place::Cookie),
                ("meta", Place::Meta),
                ("dns", Place::Dns),
            ] {
                for (key, patterns) in t[name].as_object().into_iter().flatten() {
                    add(place, key, patterns);
                }
            }
            let cats = t["cats"].as_array().into_iter().flatten();
            techs.push(Known {
                name: t["name"].as_str().unwrap_or_default().to_owned(),
                categories: cats
                    .filter_map(|c| categories[c.to_string()].as_str().map(str::to_owned))
                    .collect(),
                implies: bare(&t["implies"]),
                requires: bare(&t["requires"]),
                excludes: bare(&t["excludes"]),
            });
        }
        let mut wanted: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        let mut always = Vec::new();
        for (i, rule) in rules.iter().enumerate() {
            if !matches!(rule.place, Place::Html | Place::Src | Place::Script) {
                continue;
            }
            match regex_syntax::parse(&rule.pattern).map(|hir| literal(&hir)) {
                Ok(l) if l.len() >= MIN_LITERAL => wanted.entry(l).or_default().push(i),
                _ => always.push(i),
            }
        }
        let (texts, by_literal): (Vec<_>, Vec<_>) = wanted.into_iter().unzip();
        let literals = AhoCorasick::builder()
            .ascii_case_insensitive(true)
            .build(texts)
            .expect("a few thousand short literals");
        Self {
            techs,
            rules,
            literals,
            by_literal,
            always,
        }
    }
}

impl Rule {
    /// The match in `text` and the version it tells.
    fn find<'t>(&self, text: &'t str) -> Option<(&'t str, Option<String>)> {
        let regex = self.regex.get_or_init(|| {
            let built = RegexBuilder::new(&self.pattern)
                .case_insensitive(true)
                .build();
            built.ok()
        });
        let found = regex.as_ref()?.captures(text)?;
        let version = self.version.as_ref().map(|template| {
            // `\1?a:b` is a choice on whether the group matched; only plain groups are used.
            let mut version = template.clone();
            for i in 1..found.len().max(4) {
                let value = found.get(i).map_or("", |m| m.as_str());
                version = version.replace(&format!("\\{i}"), value);
            }
            version
        });
        let version =
            version.filter(|v| v.starts_with(|c: char| c.is_ascii_digit()) && !v.contains('?'));
        Some((found.get(0).map_or("", |m| m.as_str()), version))
    }
}

/// What the detection looks at.
pub struct Site<'a> {
    pub url: &'a Url,
    /// Decoded, as the server or the browser delivered it.
    pub html: &'a str,
    pub headers: &'a HeaderList,
    pub dns: &'a [DnsRecord],
}

/// Sorted by category and name.
pub fn detect(site: &Site<'_>) -> Vec<Tech> {
    let rules = &*RULES;
    let mut end = site.html.len().min(MAX_HTML);
    while !site.html.is_char_boundary(end) {
        end -= 1;
    }
    let html = &site.html[..end];
    let tags: Vec<Tag<'_>> = tags(html).collect();
    let attr = |tag: &str, name: &str| -> Vec<&str> {
        let of = tags.iter().filter(|t| t.name.eq_ignore_ascii_case(tag));
        of.filter_map(|t| t.attr(name)).collect()
    };
    let src = attr("script", "src");
    let inline: Vec<&str> = tags.iter().filter_map(|t| t.script).collect();
    let mut meta: Vec<(String, &str)> = Vec::new();
    for tag in tags.iter().filter(|t| t.name.eq_ignore_ascii_case("meta")) {
        if let (Some(name), Some(content)) = (
            tag.attr("name").or_else(|| tag.attr("property")),
            tag.attr("content"),
        ) {
            meta.push((name.to_ascii_lowercase(), content));
        }
    }
    let cookies: Vec<(String, &str)> = site
        .headers
        .get_all("set-cookie")
        .filter_map(|c| c.split(';').next()?.split_once('='))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value))
        .collect();

    let mut hit = HashSet::new();
    let literals = rules.literals.find_overlapping_iter(html);
    hit.extend(literals.map(|m| m.pattern().as_usize()));
    let mut active: Vec<usize> = hit
        .iter()
        .flat_map(|l| &rules.by_literal[*l])
        .copied()
        .collect();
    active.extend(&rules.always);
    let keyed = |r: &Rule| !matches!(r.place, Place::Html | Place::Src | Place::Script);
    active.extend((0..rules.rules.len()).filter(|i| keyed(&rules.rules[*i])));
    active.sort_unstable();

    struct Found {
        confidence: u32,
        version: Option<String>,
        evidence: String,
    }
    let mut found: BTreeMap<usize, Found> = BTreeMap::new();
    for rule in active.into_iter().map(|i| &rules.rules[i]) {
        let named = |list: &[(String, &str)]| {
            let of = list.iter().filter(|(k, _)| *k == rule.key);
            of.map(|(_, v)| (*v).to_owned()).collect::<Vec<_>>()
        };
        let one = |texts: &[&str]| {
            texts
                .iter()
                .find_map(|t| rule.find(t).map(|f| (excerpt(f.0, t), f.1)))
        };
        let owned = |texts: Vec<String>, label: &str| {
            texts.iter().find_map(|t| {
                let (part, version) = rule.find(t)?;
                // Of a long SPF record, only the part that counts.
                let shown = if t.len() > 120 { part } else { t };
                Some((
                    format!("{label} {}: {}", rule.key, excerpt(shown, t)),
                    version,
                ))
            })
        };
        let got = match rule.place {
            Place::Html => one(&[html]).map(|(e, v)| (format!("html {e}"), v)),
            Place::Src => one(&src).map(|(e, v)| (format!("script src {e}"), v)),
            Place::Script => one(&inline).map(|(e, v)| (format!("inline script {e}"), v)),
            Place::Url => one(&[site.url.as_str()]).map(|(e, v)| (format!("url {e}"), v)),
            Place::Header => owned(
                site.headers.get_all(&rule.key).map(str::to_owned).collect(),
                "header",
            ),
            // The value of a cookie may identify a visitor.
            Place::Cookie => {
                owned(named(&cookies), "cookie").map(|(_, v)| (format!("cookie {}", rule.key), v))
            }
            Place::Meta => owned(named(&meta), "meta"),
            Place::Dns => {
                let of = site
                    .dns
                    .iter()
                    .filter(|r| r.kind.eq_ignore_ascii_case(&rule.key));
                owned(of.map(|r| r.value.clone()).collect(), "dns")
            }
        };
        if let Some((evidence, version)) = got {
            let entry = found.entry(rule.tech).or_insert_with(|| Found {
                confidence: 0,
                version: None,
                evidence: evidence.clone(),
            });
            entry.confidence += rule.confidence;
            if entry.version.is_none() && version.is_some() {
                (entry.version, entry.evidence) = (version, evidence);
            }
        }
    }
    found.retain(|_, f| f.confidence >= MIN_CONFIDENCE);

    let index: HashMap<&str, usize> = rules
        .techs
        .iter()
        .enumerate()
        .map(|(i, t)| (t.name.as_str(), i))
        .collect();
    let mut queue: Vec<usize> = found.keys().copied().collect();
    while let Some(tech) = queue.pop() {
        for implied in rules.techs[tech]
            .implies
            .iter()
            .filter_map(|n| index.get(n.as_str()))
        {
            found.entry(*implied).or_insert_with(|| {
                queue.push(*implied);
                let evidence = format!("implied by {}", rules.techs[tech].name);
                Found {
                    confidence: 100,
                    version: None,
                    evidence,
                }
            });
        }
    }
    let present: HashSet<&str> = found
        .keys()
        .map(|t| rules.techs[*t].name.as_str())
        .collect();
    let excluded: HashSet<&str> = found
        .keys()
        .flat_map(|t| &rules.techs[*t].excludes)
        .map(String::as_str)
        .collect();
    let mut out: Vec<Tech> = found
        .into_iter()
        .map(|(i, f)| (&rules.techs[i], f))
        .filter(|(t, _)| !excluded.contains(t.name.as_str()))
        .filter(|(t, _)| t.requires.iter().all(|r| present.contains(r.as_str())))
        .map(|(t, f)| Tech {
            name: t.name.clone(),
            categories: t.categories.clone(),
            version: f.version,
            evidence: f.evidence,
        })
        .collect();
    out.extend(hosts(site.dns, &out));
    out.sort_by(|a, b| (&a.categories, &a.name).cmp(&(&b.categories, &b.name)));
    out
}

/// Where the mail goes and who runs the server, when no rule has a name for them.
fn hosts(dns: &[DnsRecord], known: &[Tech]) -> Vec<Tech> {
    let has = |category: &str| {
        known
            .iter()
            .any(|t| t.categories.iter().any(|c| c == category))
    };
    let first = |kind: &str| dns.iter().find(|r| r.kind == kind);
    let mut out = Vec::new();
    if let Some(mx) = first("MX").filter(|_| !has("Email")) {
        let host = mx
            .value
            .split_whitespace()
            .last()
            .unwrap_or_default()
            .trim_end_matches('.');
        let labels: Vec<&str> = host.rsplitn(3, '.').take(2).collect();
        let name = labels.into_iter().rev().collect::<Vec<_>>().join(".");
        if !name.is_empty() {
            out.push(("Email", name, format!("dns mx: {}", mx.value)));
        }
    }
    if let Some(network) = first("AS") {
        out.push((
            "Hosting",
            network.value.clone(),
            format!("network of {}", network.name),
        ));
    }
    let tech = |(category, name, evidence): (&str, String, String)| Tech {
        name,
        categories: vec![category.to_owned()],
        version: None,
        evidence,
    };
    out.into_iter().map(tech).collect()
}

/// At most 160 characters of `found`, on one line.
fn excerpt(found: &str, whole: &str) -> String {
    let text = if found.is_empty() { whole } else { found };
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    line.chars().take(160).collect()
}

#[derive(Debug, Clone)]
pub struct DnsRecord {
    pub name: String,
    /// `MX`, `NS`, `TXT`, `SOA`, or `AS` for the network the address belongs to.
    pub kind: &'static str,
    pub value: String,
}

/// Mail, name servers and network of a site. Asks a public resolver over HTTPS, because
/// the system's resolver only knows addresses. What fails is left out.
pub async fn dns(url: &Url, http: &dyn Fetcher) -> Vec<DnsRecord> {
    let Some(host) = url.domain() else {
        return Vec::new();
    };
    let bare = host.strip_prefix("www.").unwrap_or(host);
    // Mail and name servers belong to the zone, which the SOA record names.
    let zone = match lookup(bare, "SOA", http).await.first() {
        Some(soa) => soa.name.clone(),
        None => bare.to_owned(),
    };
    let (soa, mx, txt, ns) = join4(
        lookup(&zone, "SOA", http),
        lookup(&zone, "MX", http),
        lookup(&zone, "TXT", http),
        lookup(&zone, "NS", http),
    )
    .await;
    let mut all = [mx, soa, ns, txt].concat();
    all.extend(network(host, http).await);
    all
}

/// Who announces the address, from Team Cymru's public DNS zone.
async fn network(host: &str, http: &dyn Fetcher) -> Option<DnsRecord> {
    let address = lookup(host, "A", http).await.pop()?.value;
    let reversed = address.split('.').rev().collect::<Vec<_>>().join(".");
    let origin = lookup(&format!("{reversed}.origin.asn.cymru.com"), "TXT", http)
        .await
        .pop()?;
    let number = origin
        .value
        .split([' ', '|'])
        .find(|s| !s.is_empty())?
        .to_owned();
    let about = lookup(&format!("AS{number}.asn.cymru.com"), "TXT", http)
        .await
        .pop()?;
    Some(DnsRecord {
        name: address,
        kind: "AS",
        value: about.value.rsplit('|').next()?.trim().to_owned(),
    })
}

async fn lookup(name: &str, kind: &'static str, http: &dyn Fetcher) -> Vec<DnsRecord> {
    let query = [("name", name), ("type", kind)];
    let Ok(url) = Url::parse_with_params("https://dns.google/resolve", query) else {
        return Vec::new();
    };
    let mut request = FetchRequest::new(url);
    request.profile = BrowserProfile::Raw;
    request.timeout_ms = 5_000;
    let answer: Value = match http.fetch(request).await {
        Ok(r) => serde_json::from_slice(&r.body).unwrap_or_default(),
        Err(_) => Value::Null,
    };
    let number = match kind {
        "A" => 1,
        "NS" => 2,
        "SOA" => 6,
        "MX" => 15,
        _ => 16,
    };
    // Without a record of its own, a name gets its zone's SOA as the authority.
    let sections = [
        &answer["Answer"],
        if kind == "SOA" {
            &answer["Authority"]
        } else {
            &Value::Null
        },
    ];
    let records = sections.into_iter().filter_map(Value::as_array).flatten();
    let mut found: Vec<DnsRecord> = records
        .filter(|r| r["type"] == number)
        .filter_map(|r| {
            Some(DnsRecord {
                name: r["name"].as_str()?.trim_end_matches('.').to_owned(),
                kind,
                value: r["data"].as_str()?.trim_matches('"').to_owned(),
            })
        })
        .collect();
    if kind == "MX" {
        let priority = |r: &DnsRecord| {
            r.value
                .split(' ')
                .next()
                .and_then(|p| p.parse().ok())
                .unwrap_or(u32::MAX)
        };
        found.sort_by_key(priority);
    }
    found
}

#[cfg(test)]
#[path = "tech_tests.rs"]
mod tests;
