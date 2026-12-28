//! Companies: official registers, professional directories and the imprint of a website.

mod companies_house;
mod dasoertliche;
mod edgar;
mod gleif;
mod handelsregister;
mod imprint;
mod ksw;
mod openstreetmap;
mod place;
mod sirene;
mod tax_advisers;
mod trade;
mod wikidata;
mod wko;
mod zefix;

use futures_util::{Stream, StreamExt};
use regex::Regex;
use serde_json::Value;
use sonde_proto::{
    BrowserProfile, ChallengeVerdict, FetchRequest, FetchResponse, Fetcher, HttpMethod, Record,
    SearchRequest, SearchTopic, SondeError, SondeResult, Source, Url,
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
        Box::new(openstreetmap::OpenStreetMap),
        Box::new(gleif::Gleif),
        Box::new(edgar::Edgar),
        Box::new(wikidata::Wikidata),
    ]
}

/// What a query is after.
#[derive(Debug, PartialEq)]
enum Ask {
    /// "Who is behind example.com".
    Site(Url),
    /// A trade or a name, and where. "tax firms in Mannheim" is the same as a location.
    Named { what: String, place: Option<String> },
}

fn ask(req: &SearchRequest) -> Ask {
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

fn link(url: &str) -> SondeResult<Url> {
    Url::parse(url).map_err(|_| SondeError::internal("a source built a wrong URL"))
}

/// A JSON API, which gets an honest client name.
fn api(url: Url) -> FetchRequest {
    accepting(url, "application/json")
}

fn sparql(url: Url) -> FetchRequest {
    accepting(url, "application/sparql-results+json")
}

fn accepting(url: Url, kind: &str) -> FetchRequest {
    let mut req = FetchRequest::new(url);
    req.profile = BrowserProfile::Raw;
    req.headers.push("user-agent", "sonde (self-hosted search)");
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

async fn send(http: &dyn Fetcher, req: FetchRequest) -> SondeResult<FetchResponse> {
    let got = http.fetch(req).await?;
    if ChallengeVerdict::is_wall(&got.challenge) {
        return Err(got.challenge.to_error());
    }
    match got.status {
        200..300 => Ok(got),
        404 | 410 => Err(SondeError::not_found("page", got.final_url.path())),
        status => Err(SondeError::new(
            sonde_proto::ErrorCode::UpstreamFailed,
            format!(
                "{} answered {status}",
                got.final_url.host_str().unwrap_or("it")
            ),
        )),
    }
}

async fn text(http: &dyn Fetcher, req: FetchRequest) -> SondeResult<String> {
    Ok(String::from_utf8_lossy(&send(http, req).await?.body).into_owned())
}

async fn json(http: &dyn Fetcher, req: FetchRequest) -> SondeResult<Value> {
    let got = send(http, req).await?;
    serde_json::from_slice(&got.body).map_err(|_| SondeError::internal("the answer is not JSON"))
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
                tracing::warn!(found = found.len(), "a list of companies is incomplete");
                break;
            }
        }
    }
    Ok(found)
}

/// "Not found" is an answer: this source knows nothing.
fn or_empty<T: Default>(got: SondeResult<T>) -> SondeResult<T> {
    match got {
        Err(e) if e.http_status() == 404 => Ok(T::default()),
        got => got,
    }
}

fn str_at<'a>(value: &'a Value, pointer: &str) -> &'a str {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .unwrap_or_default()
}

/// Empty values are left out.
fn company(title: &str, url: &str, fields: &[(&str, Value)]) -> Record {
    let filled = |v: &Value| match v {
        Value::Null => false,
        Value::String(s) => !s.trim().is_empty(),
        Value::Array(a) => !a.is_empty(),
        _ => true,
    };
    Record {
        topic: SearchTopic::Company,
        title: title.trim().to_owned(),
        url: url.to_owned(),
        fields: fields
            .iter()
            .filter(|(_, v)| filled(v))
            .map(|(k, v)| ((*k).to_owned(), v.clone()))
            .collect(),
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
    static ENTITY: LazyLock<Regex> =
        LazyLock::new(|| re(r"&(?:#(\d{1,7})|#[xX]([\da-fA-F]{1,6})|(\w{2,8}));"));
    const NAMED: [(&str, &str); 22] = [
        ("amp", "&"),
        ("lt", "<"),
        ("gt", ">"),
        ("quot", "\""),
        ("apos", "'"),
        ("nbsp", " "),
        ("auml", "ä"),
        ("ouml", "ö"),
        ("uuml", "ü"),
        ("Auml", "Ä"),
        ("Ouml", "Ö"),
        ("Uuml", "Ü"),
        ("szlig", "ß"),
        ("eacute", "é"),
        ("egrave", "è"),
        ("agrave", "à"),
        ("ccedil", "ç"),
        ("sect", "§"),
        ("ndash", "–"),
        ("mdash", "—"),
        ("shy", ""),
        ("middot", "·"),
    ];
    let char = |code: Result<u32, _>| code.ok().and_then(char::from_u32).map(String::from);
    let text = ENTITY.replace_all(text, |c: &regex::Captures| {
        let found = match (c.get(1), c.get(2), c.get(3)) {
            (Some(n), ..) => char(n.as_str().parse()),
            (_, Some(n), _) => char(u32::from_str_radix(n.as_str(), 16)),
            (.., Some(n)) => NAMED
                .iter()
                .find(|(k, _)| *k == n.as_str())
                .map(|(_, v)| (*v).to_owned()),
            _ => None,
        };
        found.unwrap_or_else(|| c[0].to_owned())
    });
    text.replace(['\u{ad}', '\u{200b}', '\u{feff}'], "")
        .replace('\u{a0}', " ")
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
fn legal_form(name: &str) -> Option<&str> {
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
