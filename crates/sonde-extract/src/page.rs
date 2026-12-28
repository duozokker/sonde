//! DOM work: metadata, links, URL resolution, boilerplate and main content.

use std::collections::{BTreeMap, HashSet};

use dom_smoothie::dom_query::{Document, NodeRef};
use dom_smoothie::{Config, Extracted, Readability};
use sonde_proto::PageLink;
use url::Url;

const MAX_LINKS: usize = 20_000;
const MAX_META_ENTRIES: usize = 200;
const MAX_META_VALUE: usize = 4096;
const MAX_JSON_LD: usize = 128 * 1024;
/// Beyond this, readability's scoring is too slow to be worth it.
const MAX_ARTICLE_ELEMENTS: usize = 30_000;

/// Every element with its tag name, collected so the tree may be edited.
pub(crate) fn collect<'a>(root: &NodeRef<'a>) -> Vec<(NodeRef<'a>, String)> {
    root.descendants()
        .into_iter()
        .filter(NodeRef::is_element)
        .map(|n| {
            let name = n.node_name().map(|s| s.to_string()).unwrap_or_default();
            (n, name)
        })
        .collect()
}

fn attr(n: &NodeRef<'_>, name: &str) -> Option<String> {
    n.attr(name).map(|v| v.trim().to_string())
}

pub(crate) fn squash(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for word in s.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

fn clip(mut s: String, max: usize) -> String {
    if s.len() > max {
        let mut end = max;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
    }
    s
}

#[derive(Default)]
pub(crate) struct Head {
    pub title: Option<String>,
    pub description: Option<String>,
    pub h1: Option<String>,
    pub metadata: BTreeMap<String, String>,
    pub base: Option<Url>,
    pub looks_like_article: bool,
}

pub(crate) fn head(doc: &Document, final_url: &Url, json_ld: &[String]) -> Head {
    let mut head = Head::default();
    let meta = &mut head.metadata;
    let mut canonical = None;
    let mut language = None;
    let mut has_article = false;

    for (n, name) in collect(&doc.root()) {
        match name.as_str() {
            "html" => {
                if let Some(lang) = attr(&n, "lang").or_else(|| attr(&n, "xml:lang"))
                    && !lang.is_empty()
                {
                    meta.insert("lang".into(), clip(lang, 64));
                }
            }
            "base" if head.base.is_none() => {
                head.base = attr(&n, "href")
                    .and_then(|h| final_url.join(&h).ok())
                    .filter(|u| matches!(u.scheme(), "http" | "https"));
            }
            "title" if head.title.is_none() => {
                head.title = Some(squash(&n.text())).filter(|t| !t.is_empty());
            }
            "h1" if head.h1.is_none() => {
                head.h1 = Some(squash(&n.text())).filter(|t| !t.is_empty());
            }
            "article" => has_article = true,
            "link" => {
                if attr(&n, "rel").is_some_and(|r| {
                    r.split_ascii_whitespace()
                        .any(|x| x.eq_ignore_ascii_case("canonical"))
                }) {
                    canonical = canonical.or_else(|| attr(&n, "href"));
                }
            }
            "meta" => {
                let Some(content) = attr(&n, "content").filter(|c| !c.is_empty()) else {
                    continue;
                };
                if attr(&n, "http-equiv")
                    .is_some_and(|v| v.eq_ignore_ascii_case("content-language"))
                {
                    language = Some(content);
                    continue;
                }
                let Some(key) = attr(&n, "property")
                    .or_else(|| attr(&n, "name"))
                    .map(|k| k.to_ascii_lowercase())
                else {
                    continue;
                };
                let wanted = ["og:", "twitter:", "article:"]
                    .iter()
                    .any(|p| key.starts_with(p))
                    || matches!(
                        key.as_str(),
                        "description" | "keywords" | "author" | "robots"
                    );
                if wanted && key.len() <= 128 && meta.len() < MAX_META_ENTRIES {
                    meta.entry(key)
                        .or_insert_with(|| clip(content, MAX_META_VALUE));
                }
            }
            _ => {}
        }
    }

    if let Some(language) = language {
        meta.entry("lang".into())
            .or_insert_with(|| clip(language, 64));
    }
    let base = head.base.as_ref().unwrap_or(final_url);
    if let Some(url) = canonical.and_then(|c| base.join(&c).ok()) {
        meta.insert("canonical".into(), url.into());
    }

    let mut blocks = Vec::new();
    let mut size = 0;
    let mut article_type = false;
    for raw in json_ld {
        let raw = raw
            .trim()
            .trim_start_matches("<!--")
            .trim_end_matches("-->")
            .trim()
            .trim_start_matches("//<![CDATA[")
            .trim_start_matches("<![CDATA[")
            .trim_end_matches("//]]>")
            .trim_end_matches("]]>");
        let Ok(value) = serde_json::from_str::<serde_json::Value>(raw.trim()) else {
            continue;
        };
        let text = value.to_string();
        if size + text.len() > MAX_JSON_LD {
            continue;
        }
        size += text.len();
        article_type |= ["Article\"", "BlogPosting\""]
            .iter()
            .any(|t| text.contains(t));
        blocks.push(text);
    }
    if !blocks.is_empty() {
        meta.insert("json_ld".into(), format!("[{}]", blocks.join(",")));
    }

    let first = |keys: &[&str]| keys.iter().find_map(|k| meta.get(*k).map(|v| squash(v)));
    head.title = head
        .title
        .take()
        .or_else(|| first(&["og:title", "twitter:title"]))
        .or_else(|| head.h1.clone())
        .map(|t| clip(t, MAX_META_VALUE));
    head.description = first(&["description", "og:description", "twitter:description"]);
    head.looks_like_article =
        has_article || article_type || meta.get("og:type").is_some_and(|t| t == "article");
    head
}

/// Rewrites `href`/`src` to absolute URLs and removes what cannot be followed.
pub(crate) fn resolve_urls(doc: &Document, base: &Url) {
    let join = |raw: &str| base.join(raw.trim()).ok();
    for (n, name) in collect(&doc.root()) {
        match name.as_str() {
            "a" | "area" => {
                let Some(href) = attr(&n, "href") else {
                    continue;
                };
                match join(&href) {
                    Some(u) if matches!(u.scheme(), "javascript" | "vbscript" | "data") => {
                        n.remove_attr("href");
                    }
                    Some(u) => n.set_attr("href", u.as_str()),
                    None => {}
                }
            }
            "img" => {
                if ["width", "height"]
                    .iter()
                    .any(|a| attr(&n, a).is_some_and(|v| v == "0" || v == "1"))
                {
                    n.remove_from_parent();
                    continue;
                }
                let usable = |s: &String| !s.is_empty() && !s.starts_with("data:");
                let src = attr(&n, "src")
                    .filter(usable)
                    .or_else(|| attr(&n, "data-src").filter(usable))
                    .or_else(|| attr(&n, "data-lazy-src").filter(usable));
                match src.and_then(|s| join(&s)) {
                    Some(u) if u.scheme() != "data" => n.set_attr("src", u.as_str()),
                    _ => n.remove_from_parent(),
                }
            }
            _ => {}
        }
    }
    // Icon-only links would render as `[](url)`, their list items as bare `-`.
    for wanted in ["a", "li"] {
        for (n, name) in collect(&doc.root()) {
            if name == wanted
                && n.text().trim().is_empty()
                && !collect(&n).iter().any(|(_, t)| t == "img")
            {
                n.remove_from_parent();
            }
        }
    }
}

fn link_text(n: &NodeRef<'_>) -> String {
    let mut text = squash(&n.formatted_text());
    if text.is_empty() {
        text = attr(n, "aria-label")
            .or_else(|| attr(n, "title"))
            .or_else(|| {
                collect(n)
                    .iter()
                    .find(|(_, t)| t == "img")
                    .and_then(|(img, _)| attr(img, "alt"))
            })
            .map(|s| squash(&s))
            .unwrap_or_default();
    }
    clip(text, 512)
}

/// Distinct web links in document order.
pub(crate) fn links(doc: &Document, base: &Url) -> Vec<PageLink> {
    let mut out: Vec<PageLink> = Vec::new();
    let mut seen = std::collections::HashMap::new();
    for (n, name) in collect(&doc.root()) {
        if name != "a" && name != "area" {
            continue;
        }
        let Some(href) = attr(&n, "href").filter(|h| !h.is_empty()) else {
            continue;
        };
        let Ok(mut url) = base.join(&href) else {
            continue;
        };
        if !matches!(url.scheme(), "http" | "https") {
            continue;
        }
        // `#section` is the same page; `#/route` is not.
        if url.fragment().is_some_and(|f| !f.starts_with(['/', '!'])) {
            url.set_fragment(None);
        }
        let url = String::from(url);
        if let Some(&i) = seen.get(&url) {
            let known: &mut PageLink = &mut out[i];
            if known.text.is_empty() {
                known.text = link_text(&n);
            }
        } else if out.len() < MAX_LINKS {
            seen.insert(url.clone(), out.len());
            out.push(PageLink {
                url,
                text: link_text(&n),
            });
        }
    }
    out
}

/// Non-whitespace characters below `n`.
pub(crate) fn text_len(n: &NodeRef<'_>) -> usize {
    n.text().chars().filter(|c| !c.is_whitespace()).count()
}

fn is_consent_banner(n: &NodeRef<'_>, name: &str) -> bool {
    if !matches!(name, "div" | "section" | "aside" | "form" | "dialog") {
        return false;
    }
    let mut key = attr(n, "id").unwrap_or_default();
    key.push(' ');
    key.push_str(&attr(n, "class").unwrap_or_default());
    let key = key.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| key.contains(w));
    has(&[
        "onetrust",
        "cookiebot",
        "borlabs",
        "usercentrics",
        "cc-window",
        "cookiebar",
        "klaro",
    ]) || key.split_ascii_whitespace().any(|token| {
        let has = |words: &[&str]| words.iter().any(|w| token.contains(w));
        has(&["cookie", "consent", "gdpr", "dsgvo"])
            && has(&[
                "banner", "notice", "consent", "popup", "modal", "overlay", "layer", "hint", "law",
                "dialog", "box",
            ])
    })
}

/// Removes navigation, footers, sidebars and consent banners, unless that
/// would leave (almost) nothing.
pub(crate) fn strip_boilerplate(doc: &Document) {
    let Some(body) = doc.body() else { return };
    let total = text_len(&body);
    let mut doomed = Vec::new();
    let mut inside = HashSet::new();
    let mut removed = 0;
    for (n, name) in collect(&body) {
        if inside.contains(&n.id) {
            continue;
        }
        let role = attr(&n, "role").unwrap_or_default();
        let class = attr(&n, "class").unwrap_or_default();
        let boilerplate = matches!(
            name.as_str(),
            "nav" | "footer" | "aside" | "dialog" | "select"
        ) || matches!(
            role.as_str(),
            "navigation" | "banner" | "contentinfo" | "complementary" | "dialog" | "search"
        ) || n.has_attr("hidden")
            || attr(&n, "aria-hidden").is_some_and(|v| v == "true")
            || class
                .split_ascii_whitespace()
                .any(|c| matches!(c, "sidebar" | "breadcrumb" | "breadcrumbs" | "skip-link"))
            || (name == "header"
                && !n.ancestors_it(None).any(|a| {
                    a.node_name()
                        .is_some_and(|t| matches!(&*t, "article" | "main" | "section"))
                }))
            || (is_consent_banner(&n, &name) && text_len(&n) * 10 < total * 6);
        if boilerplate && !matches!(name.as_str(), "main" | "article") {
            removed += text_len(&n);
            inside.extend(n.descendants().iter().map(|d| d.id));
            doomed.push(n);
        }
    }
    if total.saturating_sub(removed) < 100.min(total / 10 + 1) {
        return;
    }
    for n in doomed {
        n.remove_from_parent();
    }
}

/// Readability's result, only when it kept enough of the page to be trusted.
pub(crate) fn article(doc: &Document, looks_like_article: bool) -> Option<Extracted> {
    let body = doc.body()?;
    let mut count = 0;
    let mut prose = 0;
    for (n, name) in collect(&body) {
        count += 1;
        if name == "p" {
            prose += text_len(&n);
        }
    }
    // Directories, price lists and imprints have little running text.
    if count > MAX_ARTICLE_ELEMENTS || (prose < 250 && !looks_like_article) {
        return None;
    }
    let total = text_len(&body);
    let config = Config {
        max_elements_to_parse: MAX_ARTICLE_ELEMENTS * 2,
        // Code fences take their language from `class="language-…"`.
        keep_classes: true,
        ..Config::default()
    };
    let extracted = Readability::with_document(doc.clone(), None, Some(config))
        .ok()?
        .extract()
        .ok()?;
    let kept = text_len(&extracted.root());
    let percent = if looks_like_article { 20 } else { 60 };
    (kept >= 200 && kept * 100 >= total * percent).then_some(extracted)
}

/// `<main>` when it holds most of the text, otherwise `<body>`.
pub(crate) fn fallback_root(doc: &Document) -> Option<NodeRef<'_>> {
    let body = doc.body()?;
    let total = text_len(&body);
    collect(&body)
        .into_iter()
        .find(|(n, name)| name == "main" || attr(n, "role").is_some_and(|r| r == "main"))
        .map(|(n, _)| n)
        .filter(|n| text_len(n) * 2 >= total)
        .or(Some(body))
}

/// Reshapes the selection where Markdown would otherwise come out badly.
pub(crate) fn prepare_for_markdown(root: &NodeRef<'_>) {
    for (n, name) in collect(root) {
        match name.as_str() {
            "img" => n.remove_attr("title"),
            "a" => {
                // Tooltips repeat the link text; they only cost tokens.
                n.remove_attr("title");
                // A "card" link around blocks cannot be a Markdown link as is.
                let blocks = collect(&n).iter().any(|(_, t)| {
                    matches!(
                        t.as_str(),
                        "br" | "div" | "p" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "ul" | "li"
                    )
                });
                let text = squash(&n.formatted_text());
                if blocks && !text.is_empty() {
                    n.set_text(text);
                }
            }
            _ => {}
        }
    }
    promote_table_headers(root);
}

/// Gives plain data tables a header row so they survive as Markdown tables.
fn promote_table_headers(root: &NodeRef<'_>) {
    let mut tables: Vec<NodeRef<'_>> = collect(root)
        .into_iter()
        .filter(|(_, name)| name == "table")
        .map(|(n, _)| n)
        .collect();
    if root.node_name().is_some_and(|n| &*n == "table") {
        tables.push(*root);
    }
    for table in tables {
        let inner = collect(&table);
        let layout = inner.iter().any(|(_, t)| {
            matches!(
                t.as_str(),
                "th" | "thead" | "table" | "div" | "p" | "ul" | "ol" | "h1" | "h2" | "h3" | "pre"
            )
        });
        if layout {
            continue;
        }
        let rows: Vec<Vec<NodeRef<'_>>> = inner
            .iter()
            .filter(|(_, t)| t == "tr")
            .map(|(row, _)| {
                row.element_children()
                    .into_iter()
                    .filter(|c| c.node_name().is_some_and(|n| &*n == "td"))
                    .collect()
            })
            .collect();
        if rows.len() >= 2 && rows.iter().all(|r| r.len() >= 2) {
            for cell in &rows[0] {
                cell.rename("th");
            }
        }
    }
}
