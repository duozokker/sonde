//! Companies: official registers, professional directories and the imprint of a website.

mod companies_house;
mod dasoertliche;
mod edgar;
mod gleif;
mod handelsregister;
mod imprint;
mod ksw;
mod sirene;
mod tax_advisers;
pub(crate) mod trade;
mod wikidata;
mod wko;
mod zefix;

use crate::web;
use futures_util::{Stream, StreamExt};
use regex::Regex;
use scraper::Html;
use serde_json::Value;
use sonde_proto::{
    BrowserProfile, FetchRequest, Fetcher, HttpMethod, Record, SearchRequest, SearchTopic,
    SondeResult, Source, Url,
};
use std::{sync::LazyLock, time::Duration};
use tokio::time::{Instant, timeout_at};

pub(crate) fn sources() -> Vec<Box<dyn Source>> {
    vec![
        Box::new(imprint::Imprint),
        Box::new(tax_advisers::TaxAdvisers),
        Box::new(ksw::Ksw),
        Box::new(wko::Wko),
        Box::new(zefix::Zefix),
        Box::new(sirene::Sirene),
        Box::new(companies_house::CompaniesHouse),
        Box::new(handelsregister::Handelsregister::default()),
        Box::new(dasoertliche::DasOertliche),
        Box::new(gleif::Gleif),
        Box::new(edgar::Edgar),
        Box::new(wikidata::Wikidata),
    ]
}

/// What a query is after.
#[derive(Debug, PartialEq)]
pub(crate) enum Ask {
    /// "Who is behind example.com".
    Site(Url),
    /// A trade or a name, and where. "tax firms in Mannheim" is the same as a location.
    Named { what: String, place: Option<String> },
}

pub(crate) fn ask(req: &SearchRequest) -> Ask {
    static HOST: LazyLock<Regex> =
        LazyLock::new(|| re(r"(?i)\b(?:https?://)?((?:[\p{L}\d-]+\.)+\p{L}{2,24})(?:/\S*)?$"));
    let query = req.query.trim();
    // "Müller.Bau" is one word as well, but no one types only that.
    let site = HOST.captures(query).filter(|c| {
        c.get(0).is_some_and(|m| m.start() == 0) || query.to_lowercase().contains("behind")
    });
    if let Some(url) = site.and_then(|c| Url::parse(&format!("https://{}/", &c[1])).ok()) {
        return Ask::Site(url);
    }
    let what = |s: &str| {
        let s = s.trim();
        s.strip_prefix("all ")
            .or(s.strip_prefix("alle "))
            .unwrap_or(s)
            .to_owned()
    };
    match (&req.location, query.rsplit_once(" in ")) {
        (Some(place), _) if !place.trim().is_empty() => Ask::Named {
            what: what(query),
            place: Some(place.trim().to_owned()),
        },
        (_, Some((left, place))) => Ask::Named {
            what: what(left),
            place: Some(place.trim().to_owned()),
        },
        _ => Ask::Named {
            what: what(query),
            place: None,
        },
    }
}

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("constant pattern")
}

fn sparql(url: Url) -> FetchRequest {
    accepting(url, "application/sparql-results+json")
}

/// Asks under Sonde's own name.
pub(crate) fn accepting(url: Url, kind: &str) -> FetchRequest {
    let mut req = FetchRequest::new(url);
    req.profile = BrowserProfile::Raw;
    req.headers.push("accept", kind);
    req
}

fn form<'a>(
    mut req: FetchRequest,
    pairs: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> FetchRequest {
    // `Url` brings the encoder.
    let mut form = req.url.clone();
    form.query_pairs_mut().clear().extend_pairs(pairs);
    req.method = HttpMethod::Post;
    req.headers
        .push("content-type", "application/x-www-form-urlencoded");
    req.body = Some(form.query().unwrap_or_default().to_owned().into());
    req
}

async fn body(http: &dyn Fetcher, req: FetchRequest) -> SondeResult<String> {
    let got = web::good(http.fetch(req).await?)?;
    Ok(String::from_utf8_lossy(&got.body).into_owned())
}

/// Collects pages until there are enough or time runs out: a long list cut short is worth
/// more than none.
async fn gather(
    pages: impl Stream<Item = SondeResult<Vec<Record>>>,
    mut found: Vec<Record>,
    enough: usize,
) -> SondeResult<Vec<Record>> {
    let end = Instant::now() + Duration::from_secs(15);
    let mut pages = std::pin::pin!(pages);
    while found.len() < enough {
        match timeout_at(end, pages.next()).await {
            Ok(Some(Ok(page))) => found.extend(page),
            Ok(Some(Err(e))) if found.is_empty() => return Err(e),
            Ok(None) => break,
            _ => {
                mark_cut(&mut found);
                break;
            }
        }
    }
    Ok(found)
}

/// Says that the source knows more than these.
fn mark_cut(found: &mut [Record]) {
    if let Some(last) = found.last_mut() {
        last.cut = true;
    }
}

/// "Not found" is an answer: this source knows nothing.
fn or_empty<T: Default>(got: SondeResult<T>) -> SondeResult<T> {
    match got {
        Err(e) if e.http_status() == 404 => Ok(T::default()),
        got => got,
    }
}

fn company<const N: usize>(title: &str, url: &str, fields: [(&str, Value); N]) -> Record {
    Record {
        topic: SearchTopic::Company,
        title: title.trim().to_owned(),
        url: url.to_owned(),
        fields: web::fields(fields),
        ..Record::default()
    }
}

/// The visible text, one line per block, entities decoded.
fn visible(html: &str) -> String {
    static HIDDEN: LazyLock<Regex> = LazyLock::new(|| {
        re(
            r"(?is)<!--.*?-->|<script\b.*?</script>|<style\b.*?</style>|<svg\b.*?</svg>|<noscript\b.*?</noscript>|<template\b.*?</template>",
        )
    });
    static BLOCK: LazyLock<Regex> = LazyLock::new(|| {
        re(
            r"(?i)</?(?:br|p|div|li|ul|ol|h\d|tr|td|th|dd|dt|dl|address|section|article|table|header|footer|nav|main|option|label|strong class)\b[^>]*>",
        )
    });
    static TAG: LazyLock<Regex> = LazyLock::new(|| re(r"(?s)<[^>]*>"));
    let html = HIDDEN.replace_all(html, " ").replace(['\n', '\r'], " ");
    let html = BLOCK.replace_all(&html, "\n");
    let text = decoded(&TAG.replace_all(&html, ""));
    let lines = text
        .lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "));
    lines
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn decoded(text: &str) -> String {
    let text: String = Html::parse_fragment(text).root_element().text().collect();
    text.replace(['\u{ad}', '\u{200b}', '\u{feff}'], "")
}

/// Lowercase words without punctuation, umlauts spelled out.
pub(crate) fn words(text: &str) -> Vec<String> {
    let text = text.to_lowercase();
    let text = text
        .replace('ä', "ae")
        .replace('ö', "oe")
        .replace('ü', "ue")
        .replace('ß', "ss");
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Every word of the query starts a word of the name.
fn names(query: &str, name: &str) -> bool {
    let name = words(name);
    let query = words(query);
    !query.is_empty()
        && query
            .iter()
            .all(|q| name.iter().any(|n| n.starts_with(q.as_str())))
}

/// The legal form a name ends with, longest first.
pub(crate) fn legal_form(name: &str) -> Option<&str> {
    static FORM: LazyLock<Regex> = LazyLock::new(|| {
        re(concat!(
            r"(?:^|[\s(-])((?:(?:g?GmbH|UG(?: ?\(haftungsbeschränkt\))?|AG|SE|Ges\.?m\.?b\.?H\.?) ?(?:&|und|\+) ?Co\.? ?(?:KGaA|KG|OHG|OG))",
            r"|gGmbH|GmbH|mbH|Ges\.?m\.?b\.?H\.?|UG ?\(haftungsbeschränkt\)|UG|KGaA|AG|SE|KG|OHG|OG|GbR|eGbR|eG|e\. ?G\.|e\. ?V\.|e\. ?K\.|e\. ?Kfm\.|e\. ?U\.",
            r"|Part(?:G|nerschaftsgesellschaft|nerschaft)? ?mbB|PartGmbB|mbB|PartG|Partnerschaft|FlexCo",
            r"|Sàrl|Sarl|SARL|SAS|SA|S\.A\.|GmbH in Liquidation|Ltd\.?|Limited|LLP|PLC|plc|Inc\.?|LLC|Corp\.?|B\.V\.|S\.r\.l\.)(?:$|[\s,;:.)])",
        ))
    });
    FORM.captures_iter(name)
        .last()
        .and_then(|c| c.get(1))
        .map(|m| m.as_str())
}

#[cfg(test)]
mod tests;
