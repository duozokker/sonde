//! What every source needs: ask, check, tidy.

use serde_json::{Map, Value};
use sonde_proto::{
    BrowserProfile, DateTime, ErrorCode, FetchRequest, FetchResponse, Fetcher, Record,
    SearchRequest, SondeError, SondeResult, TimeRange, Url, Utc,
};

pub(crate) fn url(text: &str) -> SondeResult<Url> {
    Url::parse(text).map_err(|_| SondeError::invalid("not a URL"))
}

pub(crate) fn with_query(base: &str, pairs: &[(&str, &str)]) -> SondeResult<Url> {
    Url::parse_with_params(base, pairs).map_err(|_| SondeError::invalid("not a URL"))
}

/// A page, asked for as a browser.
pub(crate) async fn page(http: &dyn Fetcher, url: Url) -> SondeResult<FetchResponse> {
    let mut req = FetchRequest::new(url);
    // A page that takes longer must not use up what the other steps need.
    req.timeout_ms = 8_000;
    good(http.fetch(req).await?)
}

/// A public API, asked under Sonde's own name.
pub(crate) async fn api(http: &dyn Fetcher, url: Url) -> SondeResult<Value> {
    let mut req = FetchRequest::new(url);
    req.profile = BrowserProfile::Raw;
    json(http, req).await
}

pub(crate) async fn json(http: &dyn Fetcher, req: FetchRequest) -> SondeResult<Value> {
    parse(&good(http.fetch(req).await?)?.body)
}

pub(crate) fn parse(body: &[u8]) -> SondeResult<Value> {
    serde_json::from_slice(body)
        .map_err(|_| SondeError::new(ErrorCode::UpstreamFailed, "the answer is not JSON"))
}

pub(crate) fn good(got: FetchResponse) -> SondeResult<FetchResponse> {
    match got.status {
        429 => Err(SondeError::slow_down(sonde_proto::pause_after_429(
            &got.headers,
        ))),
        200..300 if !got.challenge.is_wall() => Ok(got),
        _ if got.challenge.is_wall() => Err(got.challenge.to_error()),
        404 | 410 => Err(SondeError::new(
            ErrorCode::NotFound,
            "the site has no such page",
        )),
        status => Err(SondeError::new(
            ErrorCode::UpstreamFailed,
            format!("the site answered {status}"),
        )),
    }
}

/// Leaves out what is null or empty.
pub(crate) fn fields<const N: usize>(pairs: [(&str, Value); N]) -> Map<String, Value> {
    let said = |v: &Value| !v.is_null() && v != "" && v.as_array().is_none_or(|a| !a.is_empty());
    let kept = pairs.into_iter().filter(|(_, v)| said(v));
    kept.map(|(k, v)| (k.to_owned(), v)).collect()
}

/// Names what the platform did not show.
pub(crate) fn lacks(record: &mut Record, what: &[&str]) {
    let missing = record.fields.entry("missing");
    let missing = missing.or_insert_with(|| Value::Array(Vec::new()));
    if let Some(all) = missing.as_array_mut() {
        for what in what {
            if all.iter().all(|known| known != what) {
                all.push((*what).into());
            }
        }
    }
}

/// The string at a JSON pointer, or "".
pub(crate) fn text<'a>(value: &'a Value, pointer: &str) -> &'a str {
    value.pointer(pointer).and_then(Value::as_str).unwrap_or("")
}

pub(crate) fn markdown(html: &str) -> String {
    let text = htmd::convert(html).unwrap_or_default();
    // Escaped only in case it starts an entity, which readers of plain text just stumble over.
    text.trim().replace("\\&", "&")
}

/// Markup to one line of text, for names and titles.
pub(crate) fn plain(html: &str) -> String {
    let text = markdown(html).replace('\\', "");
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The part of `html` between two marks.
pub(crate) fn between<'a>(html: &'a str, start: &str, end: &str) -> Option<&'a str> {
    let from = html.find(start)? + start.len();
    let len = html[from..].find(end)?;
    Some(&html[from..from + len])
}

/// Words of a query that say something.
pub(crate) fn words(query: &str) -> Vec<String> {
    let parts = query.split(|c: char| !c.is_alphanumeric());
    parts
        .filter(|w| w.chars().count() > 2)
        .map(str::to_lowercase)
        .collect()
}

/// About 300 characters around the query's rarest word, on one line.
pub(crate) fn excerpt(text: &str, query: &str) -> String {
    let flat: Vec<&str> = text.split_whitespace().collect();
    let lower = text.to_lowercase();
    let wanted = words(query).into_iter();
    let wanted = wanted.map(|w| (lower.matches(&w).count(), w));
    let rarest = wanted.filter(|(n, _)| *n > 0).min();
    let hit = rarest.and_then(|(_, w)| flat.iter().position(|f| f.to_lowercase().contains(&w)));
    let start = hit.map_or(0, |i| i.saturating_sub(15));
    let mut out = String::new();
    for word in &flat[start..] {
        if out.len() + word.len() > 300 {
            out.push('…');
            break;
        }
        out.push_str(word);
        out.push(' ');
    }
    out.trim_end().to_owned()
}

/// `example.com`, for sources that can look at one company or shop. Not `Node.js`.
pub(crate) fn domain(req: &SearchRequest) -> Option<&str> {
    let named = req.include_domains.first().map(String::as_str);
    let query = req.query.trim();
    let is_host = query.contains('.')
        && !query.contains([' ', '/', '@'])
        && ![".", ".js"]
            .iter()
            .any(|end| query.to_lowercase().ends_with(end));
    named.or(is_host.then_some(query))
}

pub(crate) fn days(range: TimeRange) -> u32 {
    match range {
        TimeRange::Day => 1,
        TimeRange::Week => 7,
        TimeRange::Month => 30,
        TimeRange::Year => 365,
    }
}

/// The first day of the range.
pub(crate) fn since(range: TimeRange) -> Option<String> {
    day(Utc::now().timestamp() - i64::from(days(range)) * 86_400)
}

/// `2026-01-31` for a Unix time in seconds.
pub(crate) fn day(seconds: i64) -> Option<String> {
    let time: DateTime<Utc> = DateTime::from_timestamp(seconds, 0)?;
    Some(time.format("%Y-%m-%d").to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_gap_is_named_once() {
        let mut record = Record::default();
        lacks(&mut record, &["text"]);
        lacks(&mut record, &["text", "media"]);
        assert_eq!(record.fields["missing"], json!(["text", "media"]));
    }

    #[test]
    fn domains_and_other_queries() {
        let named = |query: &str| domain(&SearchRequest::new(query)).map(str::to_owned);
        assert_eq!(named(" acme.example ").as_deref(), Some("acme.example"));
        for query in ["Node.js", "tax clerk", "a.b c", "kim@acme.example", "etc."] {
            assert_eq!(named(query), None, "{query}");
        }
    }

    #[test]
    fn an_excerpt_shows_the_rare_word() {
        let text = format!(
            "{} clerk uses ADDISON daily {}",
            "clerk ".repeat(100),
            "x ".repeat(300)
        );
        let short = excerpt(&text, "Clerk Addison");
        assert!(
            short.contains("ADDISON daily") && short.len() < 310,
            "{short}"
        );
        assert_eq!(excerpt("", "x"), "");
    }
}
