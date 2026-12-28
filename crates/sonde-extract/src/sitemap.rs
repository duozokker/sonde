//! Sitemaps and sitemap indexes: XML or plain text, optionally gzipped.
//! Damaged documents yield every entry read before the damage.

use std::borrow::Cow;
use std::io::Read;

use quick_xml::Reader;
use quick_xml::events::Event;
use sonde_proto::{ErrorCode, SitemapEntry, SondeError, SondeResult};

use crate::charset;

/// Largest sitemap the protocol allows, applied after decompression.
pub(crate) const MAX_SITEMAP_BYTES: usize = 50 * 1024 * 1024;
/// Entry limit of the sitemap protocol; further entries are ignored.
pub const MAX_SITEMAP_ENTRIES: usize = 50_000;
const MAX_FIELD: usize = 8 * 1024;

fn not_a_sitemap(why: &str) -> SondeError {
    SondeError::new(ErrorCode::ExtractFailed, format!("not a sitemap: {why}"))
        .with_fix("Fetch a sitemap URL such as /sitemap.xml or the one listed in /robots.txt.")
}

fn gunzip(body: &[u8]) -> SondeResult<Vec<u8>> {
    let mut out = Vec::new();
    let read = flate2::read::MultiGzDecoder::new(body)
        // One more, to notice that something is missing.
        .take(MAX_SITEMAP_BYTES as u64 + 1)
        .read_to_end(&mut out);
    match read {
        Err(_) if out.is_empty() => Err(not_a_sitemap("corrupt gzip data")),
        _ => Ok(out),
    }
}

pub(crate) fn parse(body: &[u8]) -> SondeResult<Vec<SitemapEntry>> {
    let body = if body.starts_with(&[0x1f, 0x8b]) {
        Cow::Owned(gunzip(body)?)
    } else {
        Cow::Borrowed(body)
    };
    if body.len() > MAX_SITEMAP_BYTES {
        tracing::warn!(
            limit = MAX_SITEMAP_BYTES,
            "sitemap truncated, entries are missing"
        );
    }
    let body = &body[..body.len().min(MAX_SITEMAP_BYTES)];
    let (text, _) = charset::decode(body, None);
    let text = text.trim_start();
    if text.starts_with('<') {
        parse_xml(text)
    } else {
        parse_plain(text)
    }
}

fn web_url(s: &str) -> Option<&str> {
    let s = s.trim();
    let url = url::Url::parse(s).ok()?;
    matches!(url.scheme(), "http" | "https").then_some(s)
}

fn parse_plain(text: &str) -> SondeResult<Vec<SitemapEntry>> {
    let entries: Vec<_> = text
        .lines()
        .filter(|l| !l.trim().contains(char::is_whitespace))
        .filter_map(web_url)
        .take(MAX_SITEMAP_ENTRIES)
        .map(|loc| SitemapEntry {
            loc: loc.to_string(),
            lastmod: None,
            priority: None,
            is_index: false,
        })
        .collect();
    if entries.is_empty() {
        Err(not_a_sitemap("neither XML nor a list of URLs"))
    } else {
        Ok(entries)
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Field {
    Loc,
    Lastmod,
    Priority,
}

impl Field {
    fn from_name(name: &[u8]) -> Option<Self> {
        match name {
            b"loc" => Some(Self::Loc),
            b"lastmod" => Some(Self::Lastmod),
            b"priority" => Some(Self::Priority),
            _ => None,
        }
    }
}

#[derive(Default)]
struct Pending {
    /// Namespace prefix of `<url>`/`<sitemap>`; fields of other namespaces
    /// (`image:loc`) are not the page's.
    prefix: Vec<u8>,
    loc: Option<String>,
    lastmod: Option<String>,
    priority: Option<f32>,
    is_index: bool,
}

impl Pending {
    fn finish(self, out: &mut Vec<SitemapEntry>) {
        if let Some(loc) = self.loc.as_deref().and_then(web_url)
            && out.len() < MAX_SITEMAP_ENTRIES
        {
            out.push(SitemapEntry {
                loc: loc.to_string(),
                lastmod: self.lastmod,
                priority: self.priority,
                is_index: self.is_index,
            });
        }
    }
}

fn parse_xml(text: &str) -> SondeResult<Vec<SitemapEntry>> {
    let mut reader = Reader::from_str(text);
    let config = reader.config_mut();
    config.check_end_names = false;
    config.allow_unmatched_ends = true;
    config.allow_dangling_amp = true;

    let mut out = Vec::new();
    let mut root_seen = false;
    let mut pending: Option<Pending> = None;
    let mut field: Option<Field> = None;
    let mut value = String::new();

    while out.len() < MAX_SITEMAP_ENTRIES {
        let Ok(event) = reader.read_event() else {
            break;
        };
        let append = |value: &mut String, s: &str| {
            if value.len() + s.len() <= MAX_FIELD {
                value.push_str(s);
            }
        };
        match event {
            Event::Start(e) => {
                let name = e.name();
                let local = name.local_name();
                let local = local.as_ref();
                let prefix = name.prefix().map_or(&b""[..], |p| p.into_inner());
                if !root_seen {
                    if local.eq_ignore_ascii_case(b"html") {
                        return Err(not_a_sitemap("this is an HTML page"));
                    }
                    if matches!(local, b"urlset" | b"sitemapindex") {
                        root_seen = true;
                        continue;
                    }
                }
                if matches!(local, b"url" | b"sitemap") {
                    if let Some(open) = pending.take() {
                        open.finish(&mut out);
                    }
                    pending = Some(Pending {
                        prefix: prefix.to_vec(),
                        is_index: local == b"sitemap",
                        ..Pending::default()
                    });
                    field = None;
                } else if pending.as_ref().is_some_and(|p| p.prefix == prefix) {
                    field = Field::from_name(local);
                    value.clear();
                }
            }
            Event::Text(t) if field.is_some() => {
                if let Ok(s) = t.decode() {
                    append(&mut value, &s);
                }
            }
            Event::CData(t) if field.is_some() => {
                if let Ok(s) = t.decode() {
                    append(&mut value, &s);
                }
            }
            Event::GeneralRef(r) if field.is_some() => {
                if let Ok(Some(c)) = r.resolve_char_ref() {
                    append(&mut value, c.encode_utf8(&mut [0; 4]));
                } else if let Ok(name) = r.decode() {
                    match quick_xml::escape::resolve_predefined_entity(&name) {
                        Some(s) => append(&mut value, s),
                        // A raw `&` in a query string, not an entity.
                        None => append(&mut value, &format!("&{name};")),
                    }
                }
            }
            Event::End(e) => {
                let name = e.name();
                let local = name.local_name();
                let local = local.as_ref();
                if matches!(local, b"url" | b"sitemap") {
                    if let Some(open) = pending.take() {
                        open.finish(&mut out);
                    }
                    field = None;
                } else if let Some(f) = field
                    && Field::from_name(local) == Some(f)
                    && let Some(p) = pending.as_mut()
                {
                    let v = value.trim();
                    if !v.is_empty() {
                        match f {
                            Field::Loc => p.loc = Some(v.to_string()),
                            Field::Lastmod => p.lastmod = Some(v.to_string()),
                            Field::Priority => {
                                p.priority = v
                                    .parse::<f32>()
                                    .ok()
                                    .filter(|x| x.is_finite())
                                    .map(|x| x.clamp(0.0, 1.0));
                            }
                        }
                    }
                    field = None;
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    // A document cut off inside an entry still has that entry's complete fields.
    if let Some(open) = pending {
        open.finish(&mut out);
    }
    if out.is_empty() && !root_seen {
        return Err(not_a_sitemap("no <urlset> or <sitemapindex>"));
    }
    Ok(out)
}
