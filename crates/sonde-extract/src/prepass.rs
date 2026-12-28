//! One linear pass over the decoded HTML before any tree is built.
//!
//! It drops what never becomes content (scripts, styles, SVG, comments) and
//! bounds the shapes that make HTML tree building quadratic or recursive:
//! nesting depth, open formatting elements, attributes per tag. That is what
//! keeps hostile input from hanging the parser or overflowing the stack.

/// Open elements kept; real pages stay far below this.
const MAX_DEPTH: usize = 128;
/// Formatting elements the parser may carry over (and re-create per block).
const MAX_FORMATTING: usize = 8;
/// Nested lists and quotes: Markdown re-indents every line once per level.
const MAX_INDENT: usize = 24;
const INDENTING: &[&str] = &["blockquote", "dl", "menu", "ol", "ul"];
const MAX_ATTRS: usize = 64;
/// `data:` attribute values longer than this are noise for an agent.
const MAX_DATA_URI: usize = 128;

pub(crate) struct Cleaned {
    pub html: String,
    /// Bodies of `<script type="application/ld+json">`.
    pub json_ld: Vec<String>,
}

pub(crate) struct Tag<'a> {
    pub name: &'a str,
    /// Raw source of each attribute with its lowercase-insensitive name and value.
    pub attrs: Vec<Attr<'a>>,
    /// Attributes past [`MAX_ATTRS`] were discarded.
    truncated: bool,
    pub self_closing: bool,
    /// Byte offset just past `>`.
    pub end: usize,
}

pub(crate) struct Attr<'a> {
    pub name: &'a str,
    pub value: &'a str,
    raw: &'a str,
}

impl Tag<'_> {
    pub(crate) fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|a| a.name.eq_ignore_ascii_case(name))
            .map(|a| a.value)
    }
}

/// Parses the tag whose name starts at `from` (just past `<` or `</`).
/// `None` when the input ends inside the tag.
pub(crate) fn parse_tag(s: &str, from: usize) -> Option<Tag<'_>> {
    let b = s.as_bytes();
    let space = |c: u8| c.is_ascii_whitespace();
    let mut i = from;
    while i < b.len() && !space(b[i]) && b[i] != b'/' && b[i] != b'>' {
        i += 1;
    }
    let name = &s[from..i];
    let mut attrs = Vec::new();
    let mut truncated = false;
    let mut self_closing = false;
    loop {
        while i < b.len() && (space(b[i]) || b[i] == b'/') {
            self_closing = b[i] == b'/';
            i += 1;
        }
        if i >= b.len() {
            return None;
        }
        if b[i] == b'>' {
            return Some(Tag {
                name,
                attrs,
                truncated,
                self_closing,
                end: i + 1,
            });
        }
        self_closing = false;
        let start = i;
        i += 1;
        while i < b.len() && !space(b[i]) && !matches!(b[i], b'/' | b'>' | b'=') {
            i += 1;
        }
        // `start + 1` may sit inside a multi-byte char, but `i` never stops there.
        let attr_name = &s[start..i];
        let mut j = i;
        while j < b.len() && space(b[j]) {
            j += 1;
        }
        let mut value = "";
        if j < b.len() && b[j] == b'=' {
            j += 1;
            while j < b.len() && space(b[j]) {
                j += 1;
            }
            if j >= b.len() {
                return None;
            }
            if b[j] == b'"' || b[j] == b'\'' {
                let quote = b[j] as char;
                let close = s[j + 1..].find(quote)? + j + 1;
                value = &s[j + 1..close];
                i = close + 1;
            } else {
                let mut k = j;
                while k < b.len() && !space(b[k]) && b[k] != b'>' {
                    k += 1;
                }
                value = &s[j..k];
                i = k;
            }
        }
        if attrs.len() < MAX_ATTRS {
            attrs.push(Attr {
                name: attr_name,
                value,
                raw: &s[start..i],
            });
        } else {
            truncated = true;
        }
    }
}

/// Offset just past the comment that opens at `at` (`<!--`).
pub(crate) fn comment_end(s: &str, at: usize) -> usize {
    s[at + 2..].find("-->").map_or(s.len(), |i| at + 2 + i + 3)
}

fn name_at(b: &[u8], at: usize, name: &str) -> bool {
    let n = name.len();
    b.len() >= at + n
        && b[at..at + n].eq_ignore_ascii_case(name.as_bytes())
        && b.get(at + n)
            .is_none_or(|c| c.is_ascii_whitespace() || *c == b'/' || *c == b'>')
}

/// For raw-text elements: `(content_end, after_end_tag)`.
fn raw_text_end(s: &str, from: usize, name: &str) -> (usize, usize) {
    let b = s.as_bytes();
    let mut i = from;
    while let Some(off) = s[i..].find("</") {
        let at = i + off;
        if name_at(b, at + 2, name) {
            let after = s[at..].find('>').map_or(s.len(), |g| at + g + 1);
            return (at, after);
        }
        i = at + 2;
    }
    (s.len(), s.len())
}

/// Offset past the end tag matching an already-opened `name`, honouring nesting.
fn subtree_end(s: &str, from: usize, name: &str) -> Option<usize> {
    let b = s.as_bytes();
    let mut i = from;
    let mut depth = 1usize;
    while let Some(off) = s[i..].find('<') {
        let at = i + off;
        if s[at..].starts_with("<!--") {
            i = comment_end(s, at);
        } else if s[at..].starts_with("</") && name_at(b, at + 2, name) {
            let tag = parse_tag(s, at + 2)?;
            depth -= 1;
            if depth == 0 {
                return Some(tag.end);
            }
            i = tag.end;
        } else if b.get(at + 1).is_some_and(u8::is_ascii_alphabetic) {
            let tag = parse_tag(s, at + 1)?;
            if tag.name.eq_ignore_ascii_case(name) && !tag.self_closing {
                depth += 1;
            }
            i = tag.end;
        } else {
            i = at + 1;
        }
    }
    None
}

fn is_one_of(name: &str, set: &[&str]) -> bool {
    set.iter().any(|x| name.eq_ignore_ascii_case(x))
}

const VOID: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "keygen", "link", "meta", "param",
    "source", "track", "wbr",
];
/// Dropped together with their text.
const DROP_RAW: &[&str] = &[
    "script", "style", "noscript", "iframe", "noembed", "noframes", "xmp",
];
const KEEP_RAW: &[&str] = &["textarea", "title"];
const FORMATTING: &[&str] = &[
    "b", "big", "code", "em", "font", "i", "nobr", "s", "small", "strike", "strong", "tt", "u",
];
const HEADINGS: &[&str] = &["h1", "h2", "h3", "h4", "h5", "h6"];
const CLOSES_P: &[&str] = &[
    "address",
    "article",
    "aside",
    "blockquote",
    "details",
    "div",
    "dl",
    "fieldset",
    "figure",
    "footer",
    "form",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "header",
    "hr",
    "main",
    "nav",
    "ol",
    "p",
    "pre",
    "section",
    "table",
    "ul",
];

/// The HTML standard's "special" elements: they stop most implied closing.
const SPECIAL: &[&str] = &[
    "address",
    "applet",
    "article",
    "aside",
    "blockquote",
    "button",
    "caption",
    "center",
    "colgroup",
    "dd",
    "details",
    "dir",
    "div",
    "dl",
    "dt",
    "fieldset",
    "figcaption",
    "figure",
    "footer",
    "form",
    "frameset",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "header",
    "hgroup",
    "li",
    "listing",
    "main",
    "marquee",
    "menu",
    "nav",
    "object",
    "ol",
    "p",
    "pre",
    "search",
    "section",
    "select",
    "summary",
    "table",
    "tbody",
    "td",
    "tfoot",
    "th",
    "thead",
    "tr",
    "ul",
];
/// Elements an end tag cannot reach across.
const SCOPE: &[&str] = &[
    "applet", "caption", "marquee", "object", "table", "td", "th",
];
/// Ignored by the parser unless a table is open.
const TABLE_PARTS: &[&str] = &[
    "caption", "colgroup", "tbody", "td", "tfoot", "th", "thead", "tr",
];

// The stack below must never be shallower than the parser's: an element is
// only taken off it when the parser certainly closes it too.

/// Index of the nearest open `targets` element above any `barrier`.
fn open(stack: &[&str], targets: &[&str], barrier: impl Fn(&str) -> bool) -> Option<usize> {
    for (i, el) in stack.iter().enumerate().rev() {
        if is_one_of(el, targets) {
            return Some(i);
        }
        if barrier(el) {
            break;
        }
    }
    None
}

/// Mirrors the end tags the parser infers, so unclosed `<li>`/`<p>`/`<td>`
/// runs do not count as nesting.
fn implied_end(stack: &mut Vec<&str>, name: &str) {
    if is_one_of(name, CLOSES_P)
        && let Some(i) = open(stack, &["p"], |e| {
            is_one_of(e, SCOPE) || is_one_of(e, &["button", "div", "li"])
        })
    {
        stack.truncate(i);
    }
    let stops_item = |e: &str| is_one_of(e, SPECIAL) && !is_one_of(e, &["address", "div", "p"]);
    let table = |e: &str| e.eq_ignore_ascii_case("table");
    let top = |set: &[&str]| {
        stack
            .len()
            .checked_sub(1)
            .filter(|i| is_one_of(stack[*i], set))
    };
    let found = if name.eq_ignore_ascii_case("li") {
        open(stack, &["li"], stops_item)
    } else if is_one_of(name, &["dt", "dd"]) {
        open(stack, &["dt", "dd"], stops_item)
    } else if name.eq_ignore_ascii_case("tr") {
        open(stack, &["tr"], table)
    } else if is_one_of(name, &["td", "th"]) {
        open(stack, &["td", "th"], |e| {
            table(e) || e.eq_ignore_ascii_case("tr")
        })
    } else if is_one_of(name, &["tbody", "thead", "tfoot"]) {
        open(stack, &["tbody", "thead", "tfoot"], table)
    } else if name.eq_ignore_ascii_case("option") {
        top(&["option"])
    } else if is_one_of(name, HEADINGS) {
        top(HEADINGS)
    } else {
        None
    };
    if let Some(i) = found {
        stack.truncate(i);
    }
    // A second `<a>` ends the first without closing what is inside it.
    if name.eq_ignore_ascii_case("a")
        && let Some(i) = open(stack, &["a"], |e| is_one_of(e, SCOPE))
    {
        stack.remove(i);
    }
}

/// Applies an end tag to the mirror of the parser's stack and formatting list.
fn end_tag(stack: &mut Vec<&str>, formatting: &mut Vec<&str>, name: &str) {
    let is_formatting = is_one_of(name, FORMATTING);
    if let Some(j) = stack.iter().rposition(|x| x.eq_ignore_ascii_case(name)) {
        let above = &stack[j + 1..];
        let crosses = |set: &[&str]| above.iter().any(|e| is_one_of(e, set));
        if is_formatting || is_one_of(name, &["a", "form"]) {
            // Only this element leaves; blocks opened inside it stay open.
            if crosses(SCOPE) {
                return;
            }
            stack.remove(j);
        } else if is_one_of(name, SPECIAL) {
            let blocked = !name.eq_ignore_ascii_case("table")
                && (crosses(SCOPE) || (name.eq_ignore_ascii_case("li") && crosses(&["ul", "ol"])));
            if blocked {
                return;
            }
            stack.truncate(j);
        } else {
            if crosses(SPECIAL) {
                return;
            }
            stack.truncate(j);
        }
    }
    if is_formatting
        && let Some(j) = formatting
            .iter()
            .rposition(|x| x.eq_ignore_ascii_case(name))
    {
        formatting.remove(j);
    }
}

fn is_ld_json(tag: &Tag<'_>) -> bool {
    tag.attr("type")
        .is_some_and(|t| t.to_ascii_lowercase().contains("ld+json"))
}

/// A page showing at least this much text does not need its `<noscript>` copy.
const ENOUGH_TEXT: usize = 1500;
/// Shorter `<noscript>` text is a notice or a link. `sonde-fetch` (`challenge.rs`)
/// uses the same rules to decide whether a page needs a browser.
const MIN_NOSCRIPT_TEXT: usize = 500;
/// "Please enable JavaScript" stands at the start of a notice; forum threads
/// mention JavaScript later on.
const NOTICE_START: usize = 300;

/// Non-whitespace characters outside tags, for HTML that went through [`run`].
fn visible_text(html: &str) -> impl Iterator<Item = char> {
    let mut in_tag = false;
    html.chars().filter(move |c| {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            c => return !in_tag && !c.is_whitespace(),
        }
        false
    })
}

/// The text length of a `<noscript>` body that stands in for the page.
fn fallback_text(noscript: &str) -> Option<usize> {
    let html = run(noscript, false).cleaned.html;
    let len = visible_text(&html).count();
    let start: String = visible_text(&html).take(NOTICE_START).collect();
    let notice = len < ENOUGH_TEXT && start.to_ascii_lowercase().contains("javascript");
    (len >= MIN_NOSCRIPT_TEXT && !notice).then_some(len)
}

/// Forums such as Discourse send the readable page only inside `<noscript>`:
/// it is kept when it says much more than the rest of the page.
pub(crate) fn prepass(s: &str) -> Cleaned {
    let Pass { cleaned, noscript } = run(s, false);
    if noscript.is_empty() {
        return cleaned;
    }
    let shown = visible_text(&cleaned.html).take(ENOUGH_TEXT).count();
    if shown == ENOUGH_TEXT {
        return cleaned;
    }
    let hidden: usize = noscript.iter().filter_map(|n| fallback_text(n)).sum();
    if hidden > shown * 2 {
        run(s, true).cleaned
    } else {
        cleaned
    }
}

struct Pass<'a> {
    cleaned: Cleaned,
    /// Bodies of the dropped `<noscript>` elements.
    noscript: Vec<&'a str>,
}

fn run(s: &str, unwrap_noscript: bool) -> Pass<'_> {
    let b = s.as_bytes();
    let mut noscript = Vec::new();
    // Start tags up to here belong to an unwrapped `<noscript>`.
    let mut unwrapped = 0;
    let mut out = String::with_capacity(s.len() / 2);
    let mut json_ld = Vec::new();
    let mut stack: Vec<&str> = Vec::new();
    // Start tags dropped for depth; their end tags must be dropped too.
    let mut overflow: Vec<&str> = Vec::new();
    let mut formatting: Vec<&str> = Vec::new();
    let (mut seen_html, mut seen_body) = (false, false);
    // Once an unclosed subtree is found, do not rescan to the end again.
    let (mut svg_unclosed, mut template_unclosed) = (false, false);
    let mut i = 0;

    while i < s.len() {
        let Some(off) = s[i..].find('<') else {
            out.push_str(&s[i..]);
            break;
        };
        let lt = i + off;
        out.push_str(&s[i..lt]);
        let next = b.get(lt + 1).copied();

        if s[lt..].starts_with("<!--") {
            i = comment_end(s, lt);
            continue;
        }
        if matches!(next, Some(b'!' | b'?')) {
            let end = s[lt..].find('>').map_or(s.len(), |g| lt + g + 1);
            if name_at(b, lt + 2, "doctype") {
                out.push_str(&s[lt..end]);
            }
            i = end;
            continue;
        }
        if next == Some(b'/') {
            if !b.get(lt + 2).is_some_and(u8::is_ascii_alphabetic) {
                // Bogus comment such as `</ >`.
                i = s[lt..].find('>').map_or(s.len(), |g| lt + g + 1);
                continue;
            }
            let Some(tag) = parse_tag(s, lt + 2) else {
                break;
            };
            i = tag.end;
            let name = tag.name;
            if name.eq_ignore_ascii_case("noscript") {
                continue;
            }
            if let Some(j) = overflow
                .iter()
                .rev()
                .take(8)
                .position(|x| x.eq_ignore_ascii_case(name))
            {
                overflow.truncate(overflow.len() - 1 - j);
                continue;
            }
            end_tag(&mut stack, &mut formatting, name);
            out.push_str("</");
            out.push_str(name);
            out.push('>');
            continue;
        }
        if !next.is_some_and(|c| c.is_ascii_alphabetic()) {
            out.push('<');
            i = lt + 1;
            continue;
        }

        let Some(tag) = parse_tag(s, lt + 1) else {
            break;
        };
        i = tag.end;
        let name = tag.name;

        if is_one_of(name, DROP_RAW) {
            let is_noscript = name.eq_ignore_ascii_case("noscript");
            if is_noscript && lt < unwrapped {
                continue;
            }
            let (content_end, after) = raw_text_end(s, tag.end, name);
            if is_noscript && content_end < s.len() {
                let body = &s[tag.end..content_end];
                if unwrap_noscript && fallback_text(body).is_some() {
                    unwrapped = after;
                    continue;
                }
                noscript.push(body);
            }
            if name.eq_ignore_ascii_case("script") && is_ld_json(&tag) && json_ld.len() < 32 {
                json_ld.push(s[tag.end..content_end].to_string());
            }
            i = after;
            continue;
        }
        let subtree = if name.eq_ignore_ascii_case("svg") {
            Some(&mut svg_unclosed)
        } else if name.eq_ignore_ascii_case("template") {
            Some(&mut template_unclosed)
        } else {
            None
        };
        if let Some(unclosed) = subtree {
            if tag.self_closing {
                continue;
            }
            if !*unclosed {
                match subtree_end(s, tag.end, name) {
                    Some(end) => {
                        i = end;
                        continue;
                    }
                    None => *unclosed = true,
                }
            }
        }
        // Repeated `<html>`/`<body>` tags merge attributes quadratically.
        let repeated = (name.eq_ignore_ascii_case("html")
            && std::mem::replace(&mut seen_html, true))
            || (name.eq_ignore_ascii_case("body") && std::mem::replace(&mut seen_body, true));
        if repeated {
            continue;
        }

        let structural = is_one_of(name, &["html", "head", "body"]);
        if is_one_of(name, TABLE_PARTS) && !stack.iter().any(|e| e.eq_ignore_ascii_case("table")) {
            continue;
        }
        if !structural && !is_one_of(name, VOID) && !is_one_of(name, KEEP_RAW) {
            implied_end(&mut stack, name);
            let is_formatting = is_one_of(name, FORMATTING);
            if is_formatting && formatting.len() >= MAX_FORMATTING {
                continue;
            }
            let too_indented = is_one_of(name, INDENTING)
                && stack.iter().filter(|e| is_one_of(e, INDENTING)).count() >= MAX_INDENT;
            if stack.len() >= MAX_DEPTH || too_indented {
                overflow.push(name);
                continue;
            }
            stack.push(name);
            if is_formatting {
                formatting.push(name);
            }
        }

        let bloated = |a: &Attr<'_>| {
            a.value.len() > MAX_DATA_URI
                && a.value
                    .get(..5)
                    .is_some_and(|p| p.eq_ignore_ascii_case("data:"))
        };
        if tag.truncated || tag.attrs.iter().any(bloated) {
            out.push('<');
            out.push_str(name);
            for a in tag.attrs.iter().filter(|a| !bloated(a)) {
                out.push(' ');
                out.push_str(a.raw);
            }
            out.push('>');
        } else {
            out.push_str(&s[lt..tag.end]);
        }

        if is_one_of(name, KEEP_RAW) {
            let (content_end, after) = raw_text_end(s, tag.end, name);
            out.push_str(&s[tag.end..content_end]);
            out.push_str("</");
            out.push_str(name);
            out.push('>');
            i = after;
        } else if name.eq_ignore_ascii_case("plaintext") {
            out.push_str(&s[tag.end..]);
            break;
        }
    }
    Pass {
        cleaned: Cleaned { html: out, json_ld },
        noscript,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drops_noise_and_keeps_json_ld() {
        let c = prepass(
            "<!-- c --><p>a<script>x='</p>'</script><style>p{}</style><svg><svg></svg>\
             <title>icon</title></svg>b</p><script type='application/ld+json'>{\"a\":1}</script>",
        );
        assert_eq!(c.html, "<p>ab</p>");
        assert_eq!(c.json_ld, ["{\"a\":1}"]);
    }

    #[test]
    fn noscript_counts_only_when_it_is_the_page() {
        let post = "Ein Beitrag im Forum, den nur dieser Block enthält. ".repeat(20);
        let page = |shown: &str, noscript: &str| {
            prepass(&format!(
                "<body><p>{shown}</p><noscript><div>{noscript}</div></noscript><i>end</i></body>"
            ))
            .html
        };
        assert!(page("Lädt", &post).contains("Ein Beitrag"));
        // Discourse closes with this line; it does not make the page a notice.
        let footer = format!("{post} Best viewed with JavaScript enabled");
        assert!(page("", &footer).contains("Ein Beitrag"));
        assert!(!page(&post.repeat(3), &post).contains("<div>"));
        for notice in [
            "Please enable JavaScript.".to_string(),
            format!(
                "Please enable JavaScript. {}",
                "Follow the steps. ".repeat(40)
            ),
        ] {
            assert_eq!(page("x", &notice), "<body><p>x</p><i>end</i></body>");
        }
    }

    #[test]
    fn unclosed_list_items_are_not_nesting() {
        let html = format!("<ul>{}</ul>", "<li>x".repeat(1000));
        assert_eq!(prepass(&html).html.matches("<li>").count(), 1000);
    }

    #[test]
    fn depth_and_attributes_are_bounded() {
        let html = prepass(&"<div>".repeat(10_000)).html;
        assert_eq!(html.matches("<div>").count(), MAX_DEPTH);
        let attrs: String = (0..5000).map(|i| format!(" a{i}=1")).collect();
        let html = prepass(&format!("<div{attrs}>x</div>")).html;
        assert_eq!(html.matches('=').count(), MAX_ATTRS);
    }

    #[test]
    fn end_tags_the_parser_ignores_do_not_reset_the_depth() {
        for unit in [
            "<span><div></span>",
            "<li><section></li><li>",
            "<form><div></form>",
            "<table><tr><td><div></span></div></table><tr><div>",
            "<a><blockquote><a>",
        ] {
            let html = prepass(&unit.repeat(5000)).html;
            let doc = dom_smoothie::dom_query::Document::from(html.as_str());
            let depth = doc
                .root()
                .descendants()
                .iter()
                .map(|n| n.ancestors(None).len())
                .max()
                .unwrap_or(0);
            // The DOM may be twice as deep as the open-element stack (implied
            // `<tbody>`, a `<form>` closed early), but no deeper.
            assert!(depth <= 2 * (MAX_DEPTH + MAX_FORMATTING), "{unit}: {depth}");
        }
    }

    #[test]
    fn unclosed_svg_keeps_the_rest_of_the_page() {
        assert!(
            prepass("<svg><p>still here</p>")
                .html
                .contains("still here")
        );
    }

    #[test]
    fn multibyte_attribute_names_do_not_panic() {
        prepass("<a ü=1 €€ =\"ä\">ß</a><ü></ü>");
    }
}
