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

/// Lazy loaders put a stand-in into `src`; these words give it away.
const PLACEHOLDER: &[&str] = &[
    "1x1",
    "blank",
    "lazy",
    "loading",
    "pixel",
    "placeholder",
    "spacer",
    "transparent",
];

/// The largest candidate of a `srcset`. URLs may contain commas themselves.
fn largest_in_srcset(srcset: &str) -> Option<String> {
    let mut best: Option<(f64, &str)> = None;
    let mut rest = srcset;
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == ',');
        if rest.is_empty() {
            return best.map(|(_, url)| url.to_string());
        }
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let url = rest[..end].trim_end_matches(',');
        let mut size = 1.0;
        if url.len() == end {
            let descriptor;
            (descriptor, rest) = rest[end..].split_once(',').unwrap_or((&rest[end..], ""));
            // `640w` or `2x`; pages do not mix the two.
            size = descriptor
                .trim()
                .trim_end_matches(['w', 'x'])
                .parse()
                .unwrap_or(1.0);
        } else {
            rest = &rest[end..];
        }
        if !url.starts_with("data:") && best.is_none_or(|(known, _)| size > known) {
            best = Some((size, url));
        }
    }
}

/// Where the real image is: lazy loaders leave it outside `src`.
fn image_source(img: &NodeRef<'_>) -> Option<String> {
    // `{width}` marks a template that a script fills in.
    let get = |n: &NodeRef<'_>, name: &str| {
        attr(n, name).filter(|s| !s.is_empty() && !s.starts_with("data:") && !s.contains('{'))
    };
    let lazy = ["data-src", "data-lazy-src", "data-original", "data-lazy"]
        .iter()
        .find_map(|name| get(img, name).filter(|s| s.contains(['/', '.'])));
    if lazy.is_some() {
        return lazy;
    }
    let src = get(img, "src");
    let is_placeholder = |src: &String| {
        let path = src.split(['?', '#']).next().unwrap_or_default();
        let file = path.rsplit('/').next().unwrap_or_default();
        let file = file.to_ascii_lowercase();
        PLACEHOLDER.iter().any(|word| file.contains(word))
    };
    if src.as_ref().is_some_and(|s| !is_placeholder(s)) {
        return src;
    }
    let from_srcset = |n: &NodeRef<'_>| {
        ["data-srcset", "data-lazy-srcset", "srcset"]
            .iter()
            .find_map(|name| get(n, name).and_then(|s| largest_in_srcset(&s)))
    };
    from_srcset(img)
        .or_else(|| {
            let picture = img.parent()?;
            picture
                .element_children()
                .iter()
                .filter(|n| n.node_name().is_some_and(|t| &*t == "source"))
                .find_map(from_srcset)
        })
        .or(src)
}

/// Languages that highlighters name in a bare class such as `hljs python`.
const LANGUAGES: &[&str] = &[
    "bash",
    "c",
    "c#",
    "c++",
    "clojure",
    "cmake",
    "cpp",
    "cs",
    "csharp",
    "css",
    "dart",
    "diff",
    "dockerfile",
    "elixir",
    "elm",
    "erlang",
    "fortran",
    "fsharp",
    "go",
    "golang",
    "graphql",
    "groovy",
    "haskell",
    "html",
    "ini",
    "java",
    "javascript",
    "js",
    "json",
    "jsx",
    "julia",
    "kotlin",
    "latex",
    "less",
    "lisp",
    "lua",
    "makefile",
    "markdown",
    "matlab",
    "nginx",
    "nix",
    "objc",
    "ocaml",
    "pascal",
    "perl",
    "php",
    "powershell",
    "protobuf",
    "py",
    "python",
    "r",
    "rb",
    "ruby",
    "rust",
    "scala",
    "scheme",
    "scss",
    "sh",
    "shell",
    "solidity",
    "sql",
    "swift",
    "tcl",
    "terraform",
    "toml",
    "ts",
    "tsx",
    "typescript",
    "vb",
    "verilog",
    "vhdl",
    "vue",
    "wasm",
    "xml",
    "yaml",
    "yml",
    "zig",
    "zsh",
];

/// The language `n` declares. `own` is false for a wrapper of the code block, where
/// a bare word like `go` or `lang-cs` (Czech) says little.
/// Patterns after kepano/defuddle, `src/elements/code.ts` (MIT).
fn declared_language(n: &NodeRef<'_>, own: bool) -> Option<String> {
    let known = |s: &str| LANGUAGES.contains(&s).then(|| s.to_string());
    for name in ["data-lang", "data-language", "lang"] {
        let value = attr(n, name).map(|v| v.to_ascii_lowercase());
        // `lang` is a natural language on anything but a code block.
        if (own || name != "lang")
            && let Some(language) = value.and_then(|v| known(&v))
        {
            return Some(language);
        }
    }
    let class = attr(n, "class")?.to_ascii_lowercase();
    // SyntaxHighlighter: `class="brush: js; gutter: false"`.
    if let Some((_, brush)) = class.split_once("brush:") {
        let word = brush.trim_start().split([';', ' ']).next();
        if let Some(language) = word.and_then(known) {
            return Some(language);
        }
    }
    class.split_ascii_whitespace().find_map(|token| {
        if let Some(name) = ["highlight-source-", "highlight-text-"]
            .iter()
            .find_map(|p| token.strip_prefix(p))
        {
            // GitHub writes `highlight-text-html-basic`.
            return known(name.split('-').next()?);
        }
        let prefixed = [
            "language-",
            "highlight-",
            "code-snippet__",
            "syntax-",
            "code-",
        ]
        .iter()
        .find_map(|p| token.strip_prefix(p));
        let on_block = || {
            token
                .strip_prefix("lang-")
                .or_else(|| token.strip_suffix("-code"))
                .or_else(|| token.strip_suffix("-snippet"))
                .or(Some(token))
        };
        prefixed
            .and_then(known)
            .or_else(|| own.then(on_block).flatten().and_then(known))
    })
}

/// Puts the language of a code block where the Markdown converter looks for it.
fn mark_language(pre: &NodeRef<'_>) {
    let code = collect(pre).into_iter().find(|(_, name)| name == "code");
    let block = [Some(*pre), code.map(|(n, _)| n)];
    let block = || block.iter().flatten();
    let class = |n: &NodeRef<'_>| attr(n, "class").unwrap_or_default();
    if block().any(|n| {
        class(n)
            .split_ascii_whitespace()
            .any(|c| c.starts_with("language-"))
    }) {
        return;
    }
    let language = block()
        .find_map(|n| declared_language(n, true))
        .or_else(|| {
            pre.ancestors_it(Some(3))
                .take_while(|n| {
                    n.node_name().is_some_and(|t| {
                        matches!(&*t, "div" | "figure" | "td" | "tr" | "tbody" | "table")
                    })
                })
                .find_map(|n| declared_language(&n, false))
        });
    if let Some(language) = language {
        pre.set_attr(
            "class",
            format!("{} language-{language}", class(pre)).trim(),
        );
    }
}

/// Rewrites `href`/`src` to absolute URLs, removes what cannot be followed and
/// marks code blocks with their language.
pub(crate) fn normalize(doc: &Document, base: &Url) {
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
                match image_source(&n).and_then(|s| join(&s)) {
                    Some(u) if u.scheme() != "data" => n.set_attr("src", u.as_str()),
                    _ => n.remove_from_parent(),
                }
            }
            "pre" => mark_language(&n),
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

/// Words in `class` or `id` that name something around the content.
const EXTRA_WORDS: &[&str] = &[
    "breadcrumb",
    "breadcrumbs",
    "cart",
    "footer",
    "modal",
    "nav",
    "newsletter",
    "notices",
    "popup",
    "postprofile",
    "recommended",
    "related",
    "share",
    "sidebar",
    "signature",
    "signatures",
    "upsell",
    "upsells",
];
/// The same for shops and listings; in an article these may be the subject.
const EXTRA_WORDS_OUTSIDE_ARTICLES: &[&str] =
    &["filters", "refinement", "refinements", "review", "reviews"];
/// How headings of teaser blocks start.
const EXTRA_HEADINGS: &[&str] = &[
    "compare with",
    "complete the",
    "customers also",
    "customers who",
    "explore related",
    "frequently bought",
    "more from",
    "more like",
    "people also",
    "recently viewed",
    "recommended",
    "related ",
    "similar ",
    "sponsored",
    "you may also",
    "you might also",
    "das könnte",
    "kunden kauften",
    "zuletzt angesehen",
    "ähnliche ",
];
/// Finding the block of a heading reads text again; real pages have few of them.
const MAX_EXTRA_HEADINGS: usize = 50;

/// Whether a word of `n`'s `class` or `id` satisfies `test`.
fn is_named(n: &NodeRef<'_>, test: impl Fn(&str) -> bool) -> bool {
    ["class", "id"]
        .iter()
        .filter_map(|name| attr(n, name))
        .any(|key| {
            key.to_ascii_lowercase()
                .split(|c: char| !c.is_ascii_alphanumeric())
                .any(&test)
        })
}

/// Removes teasers, reviews, filters and the like from the selected content.
/// The names are only hints: whatever holds much of the text or the headline stays,
/// and so does everything when the hints together would claim most of the text.
pub(crate) fn strip_extras(root: &NodeRef<'_>, looks_like_article: bool) {
    let total = text_len(root);
    let removable = |n: &NodeRef<'_>| {
        let len = text_len(n);
        let small = len * 10 < total * 4;
        let has_content = || {
            collect(n)
                .iter()
                .any(|(_, t)| matches!(t.as_str(), "h1" | "main" | "article"))
        };
        (small && !has_content()).then_some(len)
    };
    let mut inside = HashSet::new();
    let mut doomed = Vec::new();
    let mut removed = 0;
    let mut headings = 0;
    for (n, name) in collect(root) {
        if inside.contains(&n.id) {
            continue;
        }
        let mut found = None;
        if is_named(&n, |word| {
            EXTRA_WORDS.contains(&word)
                || (!looks_like_article && EXTRA_WORDS_OUTSIDE_ARTICLES.contains(&word))
        }) {
            found = removable(&n).map(|len| (n, len));
        } else if headings < MAX_EXTRA_HEADINGS
            && matches!(name.as_str(), "h2" | "h3" | "h4" | "h5")
        {
            let title = squash(&n.text()).to_lowercase();
            if title.len() < 80 && EXTRA_HEADINGS.iter().any(|h| title.starts_with(h)) {
                headings += 1;
                // The block is the largest element that starts with the heading.
                let mut block = n;
                while let Some(parent) = block.parent().filter(|p| p.id != root.id)
                    && leads(&block)
                    && let Some(len) = removable(&parent)
                {
                    block = parent;
                    found = Some((block, len));
                }
            }
        }
        if let Some((block, len)) = found {
            removed += len;
            inside.insert(block.id);
            inside.extend(block.descendants().iter().map(|d| d.id));
            doomed.push(block);
        }
    }
    if total.saturating_sub(removed) * 10 < total * 3 {
        return;
    }
    for n in doomed {
        n.remove_from_parent();
    }
}

/// Whether no text precedes `n` in its parent.
fn leads(n: &NodeRef<'_>) -> bool {
    let mut before = n.prev_sibling();
    while let Some(sibling) = before {
        if !sibling.text().trim().is_empty() {
            return false;
        }
        before = sibling.prev_sibling();
    }
    true
}

/// Readability's result, only when it kept enough of the page to be trusted.
pub(crate) fn article(doc: &Document, looks_like_article: bool) -> Option<Extracted> {
    let body = doc.body()?;
    let mut count = 0;
    let mut prose = 0;
    let mut comments = HashSet::new();
    let mut comment_prose = 0;
    for (n, name) in collect(&body) {
        count += 1;
        if name == "p" {
            let len = text_len(&n);
            prose += len;
            if comments.contains(&n.id) {
                comment_prose += len;
            }
        } else if !comments.contains(&n.id) && is_named(&n, |word| word == "comments") {
            comments.extend(n.descendants().iter().map(|d| d.id));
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
    if kept < 200 || kept * 100 < total * percent {
        return None;
    }
    // A small part of the page is the article only if it holds the running text,
    // readers' comments aside.
    if kept * 100 < total * 40 {
        let kept_prose: usize = collect(&extracted.root())
            .iter()
            .filter(|(_, name)| name == "p")
            .map(|(n, _)| text_len(n))
            .sum();
        if kept_prose * 100 < (prose - comment_prose) * 70 {
            return None;
        }
    }
    Some(extracted)
}

/// `<main>` unless it holds next to nothing, otherwise `<body>`.
pub(crate) fn fallback_root(doc: &Document) -> Option<NodeRef<'_>> {
    let body = doc.body()?;
    let total = text_len(&body);
    collect(&body)
        .into_iter()
        .find(|(n, name)| name == "main" || attr(n, "role").is_some_and(|r| r == "main"))
        .map(|(n, _)| n)
        .filter(|n| text_len(n) * 4 >= total)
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
