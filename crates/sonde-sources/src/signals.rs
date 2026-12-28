//! Does a page show a product, and which pages of a site are likely to?

use crate::{
    html::{Tag, tags},
    tech::DnsRecord,
};
use regex::{Regex, RegexBuilder};
use sonde_proto::{PageLink, Signal, SondeError, SondeResult, Url};
use std::sync::LazyLock;

const MAX_TERMS: usize = 200;
const MAX_TERM: usize = 200;
/// Characters of context on each side of a word found in the text.
const CONTEXT: usize = 80;
/// Bytes between two words that are near each other.
const NEAR: usize = 150;
/// How far a list of picture credits runs on after its heading.
const CREDIT_LIST: usize = 3000;

/// "We do not use X" is no sign of X. Only right before it and in the same clause.
static NEGATION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:kein\p{L}*|nicht|ohne|weder|statt|not|no|without|never|instead of)\b[^.!?;,\n]{0,60}$")
        .expect("constant pattern")
});

/// Whose pictures a page shows says nothing about what the firm uses.
static CREDITS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:(?:bild|foto)(?:nachweise?|quellen?|rechte|credits)|bild- und textquellen|(?:image|photo|picture) (?:credits?|sources?))\b",
    )
    .expect("constant pattern")
});

/// Pages that name products, suppliers, memberships and portals, best first. German and
/// English, and words other languages share.
const TELLING: [&str; 29] = [
    "portal",
    "login",
    "software",
    "digital",
    "partner",
    "mandant",
    "kunden",
    "client",
    "customer",
    "termin",
    "booking",
    "appointment",
    "service",
    "leistung",
    "marken",
    "brand",
    "produkt",
    "product",
    "integrat",
    "technolog",
    "impressum",
    "imprint",
    "about",
    "ueber-uns",
    "download",
    "datenschutz",
    "privacy",
    "karriere",
    "links",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    Script,
    Link,
    Image,
    Text,
    Dns,
}

impl Place {
    /// Hardest proof first.
    const ALL: [(Self, &'static str); 5] = [
        (Self::Script, "script"),
        (Self::Link, "link"),
        (Self::Image, "image"),
        (Self::Text, "text"),
        (Self::Dns, "dns"),
    ];
}

/// One compiled [`Signal`].
pub struct Matcher {
    terms: Vec<Term>,
    /// Pictures of what to look for.
    pub logos: Vec<Url>,
}

struct Term {
    place: Option<Place>,
    /// Looks like a host, so that a mention in code is a use of it.
    host: bool,
    word: Regex,
    near: Option<Regex>,
}

impl Term {
    /// Where the word itself stands in `text`.
    fn find(&self, text: &str) -> Option<(usize, usize)> {
        let words = self.word.captures_iter(text).filter_map(|c| c.get(1));
        words.map(|m| (m.start(), m.end())).find(|(start, end)| {
            let (from, to) = (
                floor(text, start.saturating_sub(NEAR)),
                floor(text, end + NEAR),
            );
            !NEGATION.is_match(&text[from..*start])
                && self
                    .near
                    .as_ref()
                    .is_none_or(|n| n.is_match(&text[from..to]))
        })
    }
}

/// The same text with blanks for picture credits, so that places stay the same.
fn without_credits(text: &str) -> String {
    let mut left = String::with_capacity(text.len());
    for heading in CREDITS.find_iter(text) {
        if heading.start() >= left.len() {
            left.push_str(&text[left.len()..heading.start()]);
            let end = floor(text, heading.end() + CREDIT_LIST);
            left.push_str(&" ".repeat(end - heading.start()));
        }
    }
    left.push_str(&text[left.len()..]);
    left
}

/// The closest character boundary at or before `at`.
fn floor(text: &str, at: usize) -> usize {
    (0..=at.min(text.len()))
        .rev()
        .find(|i| text.is_char_boundary(*i))
        .unwrap_or(0)
}

/// `*` at an end lets the word go on there. A space also stands for how file names and
/// URLs write it.
fn compile(word: &str) -> SondeResult<Regex> {
    let bad = || {
        SondeError::invalid("signal: a term to look for is too short or too long")
            .with_fix("Pass words, hosts or file names of 2 to 200 characters.")
    };
    let core = word.trim_matches('*');
    if core.chars().filter(|c| c.is_alphanumeric()).count() < 2 || word.len() > MAX_TERM {
        return Err(bad());
    }
    let core = core
        .split_whitespace()
        .map(regex::escape)
        .collect::<Vec<_>>()
        .join(r"[\s_+-]*");
    let edge = |open: bool| if open { "" } else { r"(?:^|$|[^\p{L}\p{N}])" };
    let pattern = format!(
        "{}({core}){}",
        edge(word.starts_with('*')),
        edge(word.ends_with('*'))
    );
    RegexBuilder::new(&pattern)
        .case_insensitive(true)
        .build()
        .map_err(|_| bad())
}

#[derive(Debug, PartialEq, Eq)]
pub struct Hit {
    pub place: &'static str,
    pub snippet: String,
}

pub struct Page<'a> {
    pub url: &'a Url,
    /// What a visitor reads.
    pub text: &'a str,
    pub html: &'a str,
}

impl Matcher {
    pub fn new(signal: &Signal) -> SondeResult<Self> {
        if signal.look_for.is_empty() || signal.look_for.len() > MAX_TERMS {
            return Err(
                SondeError::invalid("signal: nothing or too much to look for")
                    .with_fix("Pass 1 to 200 words, hosts or file names in look_for."),
            );
        }
        let term = |raw: &String| {
            let split = raw.split_once(':').and_then(|(prefix, rest)| {
                let place = Place::ALL.iter().find(|(_, name)| *name == prefix.trim())?;
                Some((Some(place.0), rest))
            });
            let (place, rest) = split.unwrap_or((None, raw));
            let (word, near) = rest
                .split_once('~')
                .map_or((rest, None), |(w, n)| (w, Some(n)));
            Ok(Term {
                place,
                host: word.contains('.'),
                word: compile(word.trim())?,
                near: near.map(|n| compile(n.trim())).transpose()?,
            })
        };
        let (logos, words): (Vec<_>, Vec<_>) =
            signal.look_for.iter().partition(|t| t.starts_with("logo:"));
        Ok(Self {
            terms: words.into_iter().map(term).collect::<SondeResult<_>>()?,
            logos: logos
                .iter()
                .map(|l| Ok(Url::parse(l[5..].trim())?))
                .collect::<SondeResult<_>>()?,
        })
    }

    /// DNS is asked only for terms that say so.
    pub fn wants_dns(&self) -> bool {
        self.terms.iter().any(|t| t.place == Some(Place::Dns))
    }

    pub fn find_dns(&self, records: &[DnsRecord]) -> Option<Hit> {
        let wanted: Vec<&Term> = self
            .terms
            .iter()
            .filter(|t| t.place == Some(Place::Dns))
            .collect();
        let shows = |r: &&DnsRecord| wanted.iter().any(|t| t.find(&r.value).is_some());
        let found = records.iter().find(shows)?;
        Some(Hit {
            place: "dns",
            snippet: format!("{} {} {}", found.name, found.kind, found.value),
        })
    }

    fn first(&self, place: Place, text: &str) -> Option<(usize, usize)> {
        let mine = self
            .terms
            .iter()
            .filter(|t| t.place.is_none_or(|p| p == place));
        mine.filter_map(|t| t.find(text)).min()
    }

    pub fn find(&self, page: &Page<'_>) -> Option<Hit> {
        let own = page
            .url
            .host_str()
            .unwrap_or_default()
            .trim_start_matches("www.");
        let tags: Vec<Tag<'_>> = tags(page.html).collect();
        let shown = Place::ALL.iter().find_map(|(place, name)| {
            let snippet = match place {
                Place::Dns => return None,
                Place::Text => {
                    let (start, end) = self.first(*place, &without_credits(page.text))?;
                    around(page.text, start, end)
                }
                _ => tags.iter().find_map(|t| self.in_tag(*place, t, own))?,
            };
            Some(Hit {
                place: name,
                snippet,
            })
        });
        shown.or_else(|| {
            tags.iter()
                .filter_map(|t| t.script)
                .find_map(|c| self.in_code(c))
        })
    }

    /// Code of site builders lists products nobody chose, so a word in it proves nothing
    /// unless the caller asked for scripts.
    fn in_code(&self, code: &str) -> Option<Hit> {
        let in_script = |t: &&Term| t.place == Some(Place::Script) || t.place.is_none() && t.host;
        let found = self
            .terms
            .iter()
            .filter(in_script)
            .find_map(|t| t.find(code));
        found.map(|(start, end)| Hit {
            place: "script",
            snippet: around(code, start, end),
        })
    }

    fn in_tag(&self, place: Place, tag: &Tag<'_>, own: &str) -> Option<String> {
        let name = tag.name.to_ascii_lowercase();
        let wanted: &[&str] = match (place, name.as_str()) {
            (Place::Script, "script" | "iframe" | "embed" | "object") => {
                &["src", "data-src", "data"]
            }
            (Place::Link, "a" | "area" | "form") => &["href", "action", "title", "aria-label"],
            (Place::Image, "img" | "source" | "image" | "use" | "svg" | "input") => &[
                "src",
                "data-src",
                "srcset",
                "data-srcset",
                "href",
                "xlink:href",
                "alt",
                "title",
                "aria-label",
            ],
            // A background picture.
            (Place::Image, _) => &["style"],
            _ => return None,
        };
        tag.attributes().find_map(|(key, value)| {
            let relevant = wanted.iter().any(|w| w.eq_ignore_ascii_case(key))
                && (key != "style" || value.contains("url("));
            if !relevant {
                return None;
            }
            // The site's own address is no sign, whatever its name.
            let (start, end) = self.first(place, &value.replace(own, &" ".repeat(own.len())))?;
            Some(format!("<{name} {key}=\"{}\">", around(value, start, end)))
        })
    }
}

/// The same-site links worth a look, likeliest first.
pub fn likely(links: &[PageLink], page: &Url, matchers: &[&Matcher], max: usize) -> Vec<Url> {
    let bare = |u: &Url| {
        u.host_str()
            .map(|h| h.trim_start_matches("www.").to_owned())
    };
    let mut ranked: Vec<(usize, Url)> = Vec::new();
    for link in links {
        let Ok(mut url) = Url::parse(&link.url) else {
            continue;
        };
        url.set_fragment(None);
        let path = url.path().to_lowercase();
        let file = path.rsplit('/').next().and_then(|f| f.rsplit_once('.'));
        let is_page =
            file.is_none_or(|(_, ext)| matches!(ext, "html" | "htm" | "php" | "aspx" | "jsp"));
        let known = url.path() == page.path() || ranked.iter().any(|(_, u)| *u == url);
        if bare(&url) != bare(page) || !url.scheme().starts_with("http") || !is_page || known {
            continue;
        }
        let label = format!("{path} {}", link.text.to_lowercase());
        let named = matchers
            .iter()
            .any(|m| m.terms.iter().any(|t| t.find(&label).is_some()));
        // Pages that promise nothing still beat not looking.
        let telling = TELLING.iter().position(|w| label.contains(w));
        let rank = if named {
            0
        } else {
            telling.unwrap_or(TELLING.len()) + 1
        };
        ranked.push((rank, url));
    }
    // Of two pages about the same, the one further up tells more.
    ranked.sort_by_key(|(rank, url)| (*rank, url.path().matches('/').count()));
    // One page per word first, so that ten login links do not hide the partners.
    let mut order: Vec<(usize, usize, Url)> = Vec::new();
    for (rank, url) in ranked {
        let nth = if rank == 0 {
            0
        } else {
            order.iter().filter(|(_, r, _)| *r == rank).count()
        };
        order.push((nth, rank, url));
    }
    order.sort_by_key(|(nth, rank, _)| (*nth, *rank));
    order.into_iter().map(|(.., url)| url).take(max).collect()
}

/// Images that tell nothing about what they show: no alt text or title, and a file name
/// without a word.
pub fn mute_images(page: &Page<'_>) -> Vec<String> {
    let mut found = Vec::new();
    for tag in tags(page.html).filter(|t| t.name.eq_ignore_ascii_case("img")) {
        let says = |name| tag.attr(name).is_some_and(|v| v.trim().len() > 2);
        let Some(src) = tag.attr("data-src").or_else(|| tag.attr("src")) else {
            continue;
        };
        let Ok(url) = page.url.join(src) else {
            continue;
        };
        let file = url
            .path()
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .to_lowercase();
        let stem = file.rsplit_once('.').map_or(file.as_str(), |(s, _)| s);
        let words = stem
            .split(|c: char| !c.is_alphabetic())
            .filter(|w| w.chars().count() > 3);
        let generic = [
            "image",
            "bild",
            "logo",
            "icon",
            "badge",
            "siegel",
            "partner",
            "foto",
            "scaled",
            "unbenannt",
        ];
        let mute = words.clone().all(|w| generic.contains(&w))
            || stem.len() > 24 && !stem.contains(['-', '_']);
        if mute
            && !says("alt")
            && !says("title")
            && url.scheme().starts_with("http")
            && !found.contains(&url.to_string())
        {
            found.push(url.into());
        }
    }
    found
}

fn around(text: &str, start: usize, end: usize) -> String {
    let before: Vec<char> = text[..start].chars().rev().take(CONTEXT).collect();
    let before: String = before.into_iter().rev().collect();
    let after: String = text[end..].chars().take(CONTEXT).collect();
    let whole = format!("{before}{}{after}", &text[start..end]);
    whole.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
#[path = "signals_tests.rs"]
mod tests;
