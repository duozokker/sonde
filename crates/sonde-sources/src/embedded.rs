//! What the readers of social platforms share: data that a page carries for its own scripts,
//! and numbers and dates in words.

use crate::web::{self, between, markdown, plain};
use serde_json::{Deserializer, Value};
use sonde_proto::{
    DateTime, ErrorCode, FetchRequest, FetchResponse, Fetcher, Record, SondeError, SondeResult,
    Url, Utc,
};

pub(crate) async fn send(http: &dyn Fetcher, req: FetchRequest) -> SondeResult<String> {
    let got = web::good(http.fetch(req).await?)?;
    Ok(String::from_utf8_lossy(&got.body).into_owned())
}

pub(crate) async fn page(http: &dyn Fetcher, url: Url) -> SondeResult<String> {
    let got = web::page(http, url).await?;
    Ok(String::from_utf8_lossy(&got.body).into_owned())
}

pub(crate) async fn open(http: &dyn Fetcher, url: Url) -> SondeResult<String> {
    landed(web::page(http, url).await?)
}

/// A page, and not the login that Facebook and Threads send a visitor to instead. They do so for
/// names that do not exist too.
pub(crate) fn landed(got: FetchResponse) -> SondeResult<String> {
    if path(&got.final_url).first() == Some(&"login") {
        return Err(SondeError::new(
            ErrorCode::LoginRequired,
            "the site shows this page only after a login, or has no such page",
        ));
    }
    Ok(String::from_utf8_lossy(&got.body).into_owned())
}

pub(crate) fn upstream(message: &str) -> SondeError {
    SondeError::new(ErrorCode::UpstreamFailed, message)
}

/// The host without `www.`, `m.` or `mobile.`.
pub(crate) fn host(url: &Url) -> &str {
    let host = url.host_str().unwrap_or_default();
    ["www.", "m.", "mobile."]
        .iter()
        .find_map(|p| host.strip_prefix(p))
        .unwrap_or(host)
}

/// The path without empty segments.
pub(crate) fn path(url: &Url) -> Vec<&str> {
    let segments = url.path_segments().into_iter().flatten();
    segments.filter(|s| !s.is_empty()).collect()
}

/// The first JSON value after each `marker`, as in `var data = {…};` or
/// `<script id="data" type="application/json">{…}</script>`.
pub(crate) fn json_after(html: &str, marker: &str) -> Vec<Value> {
    html.match_indices(marker)
        .filter_map(|(at, _)| {
            let rest = &html[at + marker.len()..];
            let start = rest.find(['{', '['])?;
            // A tag or an assignment may lie in between, but no other data.
            let near = start <= 200 && !rest[..start].contains(';');
            near.then(|| {
                Deserializer::from_str(&rest[start..])
                    .into_iter()
                    .next()?
                    .ok()
            })?
        })
        .collect()
}

/// Every value stored under `key`, at any depth, in document order.
pub(crate) fn find<'a>(value: &'a Value, key: &str) -> Vec<&'a Value> {
    fn walk<'a>(value: &'a Value, key: &str, out: &mut Vec<&'a Value>) {
        match value {
            Value::Object(map) => {
                for (name, inner) in map {
                    if name == key {
                        out.push(inner);
                    }
                    walk(inner, key, out);
                }
            }
            Value::Array(list) => list.iter().for_each(|inner| walk(inner, key, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(value, key, &mut out);
    out
}

pub(crate) fn first<'a>(value: &'a Value, key: &str) -> &'a Value {
    find(value, key).first().copied().unwrap_or(&Value::Null)
}

/// `25,922,284 views`, `1.2M` and `576 thousand likes` as numbers.
pub(crate) fn number(text: &str) -> Option<u64> {
    count(text).map(|n| n.value)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Count {
    pub value: u64,
    pub rounded: bool,
}

impl Count {
    pub fn exact(value: u64) -> Self {
        Self {
            value,
            rounded: false,
        }
    }
}

/// Keep the precision of counts abbreviated with a scale, even for an integer like 2K.
pub(crate) fn count(text: &str) -> Option<Count> {
    let text = text.trim();
    let end = text
        .find(|c: char| !c.is_ascii_digit() && c != '.' && c != ',')
        .unwrap_or(text.len());
    let (digits, rest) = text.split_at(end);
    let unit = rest.trim_start().to_ascii_lowercase();
    let factor = match unit.split(|c: char| !c.is_ascii_alphabetic()).next()? {
        "k" | "thousand" => 1e3,
        "m" | "million" => 1e6,
        "b" | "billion" => 1e9,
        _ => 1.0,
    };
    let digits = digits.replace(',', "");
    if factor == 1.0 && !digits.contains('.') {
        return digits.parse().ok().map(Count::exact);
    }
    let value: f64 = digits.parse().ok()?;
    Some(Count {
        value: (value * factor).round() as u64,
        rounded: factor != 1.0,
    })
}

/// `Oct 5, 2017` and `Premiered October 28, 2022` as `2017-10-05`.
pub(crate) fn date(text: &str) -> Option<String> {
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    let words: Vec<_> = text.split_whitespace().collect();
    let [.., month, day, year] = words[..] else {
        return None;
    };
    let month = month.get(..3)?.to_ascii_lowercase();
    let month = MONTHS.iter().position(|m| *m == month)? + 1;
    let day: u8 = day.trim_end_matches(',').parse().ok()?;
    let year: u16 = year.parse().ok()?;
    Some(format!("{year:04}-{month:02}-{day:02}"))
}

/// Seconds since 1970 as an ISO 8601 time.
pub(crate) fn unix(value: &Value) -> Option<String> {
    let seconds = value.as_i64().or_else(|| value.as_str()?.parse().ok())?;
    let time: DateTime<Utc> = DateTime::from_timestamp(seconds, 0)?;
    Some(time.format("%Y-%m-%dT%H:%M:%SZ").to_string())
}

/// First line of a post, short enough for a title.
/// A post that `author` passed on at `time`, which is when it entered their list.
pub(crate) fn reposted(mut post: Record, author: &str, home: &str, time: &Value) -> Record {
    let original = post.fields.remove("author").unwrap_or_default();
    post.title = format!("{author}: {}", headline(&post.text));
    post.published_date = time.as_str().map(str::to_owned);
    post.fields.extend(crate::web::fields([
        ("kind", "repost".into()),
        ("author", author.into()),
        ("author_url", home.into()),
        ("original_author", original),
    ]));
    post
}

pub(crate) fn headline(text: &str) -> String {
    let line = text
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or_default();
    let line = unlinked(line, |_| true);
    match line.char_indices().nth(100) {
        Some((end, _)) => format!("{}…", line[..end].trim_end()),
        None => line.trim().to_owned(),
    }
}

/// The text of a post. Hashtags and mentions stay words, other links stay links.
pub(crate) fn prose(html: &str) -> String {
    let text = unlinked(&markdown(html), |label| label.starts_with(['#', '@']));
    let lines: Vec<_> = text.lines().map(str::trim_end).collect();
    unescaped(&lines.join("\n"))
}

/// Without the backslashes that Markdown needs before `*`, `$` or `1.`: what somebody wrote.
fn unescaped(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let escaped = chars.next_if(|next| c == '\\' && next.is_ascii_punctuation());
        out.push(escaped.unwrap_or(c));
    }
    out
}

/// Markdown links whose label is `chosen` become that label.
fn unlinked(text: &str, chosen: fn(&str) -> bool) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(middle) = rest.find("](") {
        let open = rest[..middle].rfind('[');
        let close = rest[middle..].find(')').map(|i| middle + i + 1);
        let (Some(open), Some(close)) = (open, close) else {
            break;
        };
        let label = rest[open + 1..middle].trim_start_matches('\\');
        out.push_str(&rest[..open]);
        out.push_str(if chosen(label) {
            label
        } else {
            &rest[open..close]
        });
        rest = &rest[close..];
    }
    out + rest
}

/// `<meta property="NAME" content="…">`
pub(crate) fn meta(html: &str, name: &str) -> String {
    let tag = between(html, &format!("<meta property=\"{name}\""), ">");
    let content = tag.and_then(|t| between(t, "content=\"", "\""));
    content.map(plain).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use serde_json::json;

    #[test]
    fn numbers_and_dates_in_words() {
        assert_eq!(number("25,922,284 views"), Some(25_922_284));
        assert_eq!(number("1.2M"), Some(1_200_000));
        assert_eq!(number("576 thousand likes"), Some(576_000));
        assert_eq!(number("5 months"), Some(5));
        assert_eq!(number("No views"), None);
        assert_eq!(date("Premiered Oct 5, 2017").unwrap(), "2017-10-05");
        assert_eq!(date("2 days ago"), None);
        assert_eq!(unix(&json!(1_798_212_266)).unwrap(), "2026-12-25T15:24:26Z");
        assert_eq!(unix(&json!("951782400")).unwrap(), "2000-02-29T00:00:00Z");
    }

    #[test]
    fn data_is_cut_out_of_scripts() {
        let html = r#"<script>var a = {"n":1};</script><script id="b" type="x">[2]</script>"#;
        assert_eq!(json_after(html, "var a"), [json!({"n": 1})]);
        assert_eq!(json_after(html, "id=\"b\""), [json!([2])]);
        assert!(json_after(html, "missing").is_empty());
        assert_eq!(
            meta(
                r#"<meta property="og:title" content="A &#x26; B" />"#,
                "og:title"
            ),
            "A & B"
        );
    }

    #[test]
    fn posts_keep_real_links_only() {
        let html = r#"One<br>two <a href="/t/a">#a</a> <a href="https://b.example/">b</a>"#;
        assert_eq!(prose(html), "One\ntwo #a [b](https://b.example/)");
        assert_eq!(headline("[x](y) and [z](w"), "x and [z](w");
    }

    #[test]
    fn posts_stay_as_they_were_written() {
        for text in [
            "$50 entry ~~ really",
            "* one\n* two",
            "1. first\n2. second",
            "# no title",
            "¿Qué? ~50 % «bien» [sic]",
            "最高です〜！_本当_に。（また行く）",
            "رائع؟ * نعم، 5/5",
            "a_b_c [no link] `x` > y",
            r"C:\*.txt \\ \",
        ] {
            let html = text.replace('>', "&gt;").replace('\n', "<br>");
            assert_eq!(prose(&html), text);
        }
    }

    proptest! {
        #[test]
        fn any_markup_is_survived(html in "[<>&;#x/a-c =\"'é{\\[0-9]{0,80}") {
            meta(&html, "a");
            json_after(&html, "a");
            number(&html);
            date(&html);
            headline(&html);
            prose(&html);
        }
    }
}
