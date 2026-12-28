//! Wikidata: the better known company behind a website anywhere in the world, with size,
//! industry and head office. Asked through the open QLever service of the University of
//! Freiburg, because Wikimedia's own turns away clients that name no contact.

use super::{Ask, Value, ask, company, sparql};
use crate::web;
use sonde_proto::{
    Fetcher, Record, SearchRequest, SearchTopic, SondeResult, Source, Url, async_trait,
};
use std::collections::BTreeMap;

pub(super) struct Wikidata;

fn query(site: &Url) -> String {
    let host = site
        .host_str()
        .unwrap_or_default()
        .trim_start_matches("www.");
    let mut urls = String::new();
    for start in ["https://www.", "https://", "http://www.", "http://"] {
        urls += &format!("<{start}{host}/> <{start}{host}> ");
    }
    format!(
        r#"PREFIX wdt: <http://www.wikidata.org/prop/direct/> PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
SELECT ?c ?p ?v ?en ?mul WHERE {{ VALUES ?u {{ {urls}}} ?c wdt:P856 ?u.
VALUES ?p {{ rdfs:label wdt:P159 wdt:P17 wdt:P1454 wdt:P452 wdt:P169 wdt:P1128 wdt:P571 wdt:P1278 }} ?c ?p ?v.
OPTIONAL {{ ?v @en@rdfs:label ?en }} OPTIONAL {{ ?v @mul@rdfs:label ?mul }}
FILTER(!isLiteral(?v) || LANG(?v) IN ("", "en", "mul")) }} LIMIT 300"#
    )
}

/// Rows are single statements. Of several entries for one website, such as a product or
/// a department store, the one that says most is the company.
fn parse(found: &Value, site: &Url) -> Option<Record> {
    let mut entries: BTreeMap<&str, BTreeMap<&str, Vec<&str>>> = BTreeMap::new();
    for row in found["results"]["bindings"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let at = |name: &str| web::text(&row[name], "/value");
        let value = ["en", "mul", "v"]
            .into_iter()
            .map(at)
            .find(|v| !v.is_empty())?;
        let property = at("p").rsplit(['/', '#']).next()?;
        let values = entries
            .entry(at("c"))
            .or_default()
            .entry(property)
            .or_default();
        if !values.contains(&value) {
            values.push(value);
        }
    }
    let (entry, facts) = entries.into_iter().max_by_key(|(_, facts)| facts.len())?;
    let all = |property: &str| facts.get(property).cloned().unwrap_or_default();
    let one = |property: &str| all(property).first().copied();
    // A name and a founding date have many things; these only organisations.
    ["P159", "P1128", "P1278", "P1454"]
        .iter()
        .find(|p| facts.contains_key(*p))?;
    Some(company(
        one("label")?,
        &entry.replace(
            "http://www.wikidata.org/entity/",
            "https://www.wikidata.org/wiki/",
        ),
        [
            ("website", site.origin().ascii_serialization().into()),
            ("legal_form", one("P1454").into()),
            ("city", one("P159").into()),
            ("country", one("P17").into()),
            ("industry", all("P452").join(", ").into()),
            ("managers", all("P169").into()),
            (
                "employees",
                one("P1128").map(|n| n.trim_end_matches(".0")).into(),
            ),
            ("founded", one("P571").and_then(|d| d.get(..10)).into()),
            ("lei", one("P1278").into()),
        ],
    ))
}

#[async_trait]
impl Source for Wikidata {
    fn name(&self) -> &'static str {
        "wikidata"
    }
    fn topics(&self) -> &'static [SearchTopic] {
        &[SearchTopic::Company]
    }
    async fn find(&self, req: &SearchRequest, http: &dyn Fetcher) -> SondeResult<Vec<Record>> {
        let Ask::Site(site) = ask(req) else {
            return Ok(Vec::new());
        };
        let query = [("query", &*query(&site))];
        let url = web::with_query("https://qlever.dev/api/wikidata", &query)?;
        let mut req = sparql(url);
        // The imprint is there by then, and this only adds to it.
        req.timeout_ms = 5_000;
        let found = web::json(http, req).await?;
        Ok(parse(&found, &site).into_iter().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asks_for_every_spelling_and_takes_the_company() {
        let site = Url::parse("https://www.muster.example/").unwrap();
        assert!(query(&site).contains("<http://muster.example>"));
        let row = |c: &str, p: &str, v: &str, en: &str| serde_json::json!({"c": {"value": format!("http://www.wikidata.org/entity/{c}")}, "p": {"value": p}, "v": {"value": v}, "en": {"value": en}});
        let wdt = |p: &str| format!("http://www.wikidata.org/prop/direct/{p}");
        let rows = [
            row(
                "Q2",
                "http://www.w3.org/2000/01/rdf-schema#label",
                "Muster Player",
                "",
            ),
            row(
                "Q1",
                "http://www.w3.org/2000/01/rdf-schema#label",
                "Muster Inc.",
                "",
            ),
            row("Q1", &wdt("P1128"), "130.0", ""),
            row(
                "Q1",
                &wdt("P159"),
                "http://www.wikidata.org/entity/Q9",
                "Musterstadt",
            ),
        ];
        let got = parse(&serde_json::json!({"results": {"bindings": rows}}), &site).unwrap();
        assert_eq!(
            (&*got.title, &*got.url),
            ("Muster Inc.", "https://www.wikidata.org/wiki/Q1")
        );
        assert_eq!(got.fields["employees"], "130");
        assert_eq!(got.fields["city"], "Musterstadt");
    }
}
