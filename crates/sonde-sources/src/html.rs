//! The tags of a page as written, for matching that needs no document tree.

use regex::Regex;
use scraper::Html;
use std::sync::LazyLock;

static TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"<([a-zA-Z][\w:-]*)((?:[^>"']|"[^"]*"|'[^']*')*)>"#).expect("constant pattern")
});
static ATTRIBUTE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"([^\s"'<>/=]+)(?:\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'>]+)))?"#)
        .expect("constant pattern")
});

pub(crate) struct Tag<'a> {
    pub name: &'a str,
    inside: &'a str,
    /// The content of a `<script>` that has any.
    pub script: Option<&'a str>,
}

impl<'a> Tag<'a> {
    pub fn attributes(&self) -> impl Iterator<Item = (&'a str, &'a str)> + use<'a> {
        ATTRIBUTE.captures_iter(self.inside).map(|c| {
            let value = c
                .get(2)
                .or(c.get(3))
                .or(c.get(4))
                .map_or("", |m| m.as_str());
            (c.get(1).map_or("", |m| m.as_str()), value)
        })
    }

    pub fn attr(&self, name: &str) -> Option<&'a str> {
        self.attributes()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v)
    }
}

/// Every opening tag outside comments and scripts.
pub(crate) fn tags(html: &str) -> impl Iterator<Item = Tag<'_>> {
    let mut at = 0;
    std::iter::from_fn(move || {
        loop {
            let found = TAG.captures_at(html, at)?;
            let whole = found.get(0)?;
            if let Some(comment) = html[at..whole.start()].find("<!--") {
                let start = at + comment;
                let end = html[start..].find("-->")?;
                at = start + end + 3;
                continue;
            }
            at = whole.end();
            let name = found.get(1)?.as_str();
            let mut script = None;
            for raw in ["script", "style"] {
                if name.eq_ignore_ascii_case(raw) {
                    let rest = &html[at..];
                    let end = closing(rest, raw).unwrap_or(rest.len());
                    script = Some(&rest[..end]).filter(|s| raw == "script" && !s.trim().is_empty());
                    at += end;
                }
            }
            return Some(Tag {
                name,
                inside: found.get(2)?.as_str(),
                script,
            });
        }
    })
}

/// Where `</name` starts.
fn closing(text: &str, name: &str) -> Option<usize> {
    let same = |i: &usize| {
        text.as_bytes()[i + 2..]
            .get(..name.len())
            .is_some_and(|t| t.eq_ignore_ascii_case(name.as_bytes()))
    };
    text.match_indices("</").map(|(i, _)| i).find(same)
}

/// The words of a piece of markup with their line breaks, as `white-space: pre-wrap` shows them.
pub(crate) fn text(html: &str) -> String {
    let html = html.replace("<br", "\n<br");
    let page = Html::parse_fragment(&html);
    page.root_element().text().collect()
}
