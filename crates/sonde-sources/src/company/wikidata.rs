//! Wikidata: the better known company behind a website anywhere in the world, with size,
//! industry and head office.

use super::{Ask, Value, api, ask, company, json, link, str_at};
use sonde_proto::{
    Fetcher, Record, SearchRequest, SearchTopic, SondeResult, Source, Url, async_trait,
};

pub(super) struct Wikidata;

fn query(site: &Url) -> String {
    let host = site
        .host_str()
        .unwrap_or_default()
        .trim_start_matches("www.");
    let mut urls = String::new();
    for scheme in ["https", "http"] {
        for www in ["www.", ""] {
            for end in ["/", ""] {
                urls += &format!("<{scheme}://{www}{host}{end}> ");
            }
        }
    }
    let several = [("industry", "P452"), ("ceo", "P169")];
    let one = [("hq", "P159"), ("country", "P17"), ("form", "P1454")];
    let labels = |list: &[(&str, &str)]| {
        let part = |(name, id): &(&str, &str)| {
            format!(
                "OPTIONAL {{ ?c wdt:{id}/rdfs:label ?{name}. FILTER(LANG(?{name}) = \"en\") }} "
            )
        };
        list.iter().map(part).collect::<String>()
    };
    format!(
        "SELECT ?c (SAMPLE(?n) AS ?name) (GROUP_CONCAT(DISTINCT ?industry; separator=\", \") AS ?industries) \
(GROUP_CONCAT(DISTINCT ?ceo; separator=\"|\") AS ?ceos) (SAMPLE(?hq) AS ?city) (SAMPLE(?country) AS ?land) (SAMPLE(?form) AS ?legal) \
(MAX(?e) AS ?employees) (MIN(?f) AS ?founded) (SAMPLE(?l) AS ?lei) WHERE {{ VALUES ?u {{ {urls}}} ?c wdt:P856 ?u. \
?c rdfs:label ?n. FILTER(LANG(?n) IN (\"en\", \"mul\")) {}{}\
OPTIONAL {{ ?c wdt:P1128 ?e }} OPTIONAL {{ ?c wdt:P571 ?f }} OPTIONAL {{ ?c wdt:P1278 ?l }} \
FILTER(BOUND(?e) || BOUND(?l) || BOUND(?hq)) }} GROUP BY ?c ORDER BY DESC(?employees) LIMIT 3",
        labels(&several),
        labels(&one),
    )
}

fn parse(found: &Value, site: &Url) -> Vec<Record> {
    let rows = found["results"]["bindings"]
        .as_array()
        .into_iter()
        .flatten();
    rows.map(|row| {
        let at = |name: &str| str_at(&row[name], "/value");
        let ceos: Vec<_> = at("ceos").split('|').filter(|c| !c.is_empty()).collect();
        company(
            at("name"),
            &at("c").replace(
                "http://www.wikidata.org/entity/",
                "https://www.wikidata.org/wiki/",
            ),
            &[
                ("website", site.origin().ascii_serialization().into()),
                ("legal_form", at("legal").into()),
                ("city", at("city").into()),
                ("country", at("land").into()),
                ("industry", at("industries").into()),
                ("managers", ceos.into()),
                ("employees", at("employees").into()),
                ("founded", at("founded").get(..10).into()),
                ("lei", at("lei").into()),
            ],
        )
    })
    .collect()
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
        let mut url = link("https://query.wikidata.org/sparql?format=json")?;
        url.query_pairs_mut().append_pair("query", &query(&site));
        Ok(parse(&json(http, api(url)).await?, &site))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asks_for_every_spelling_and_reads_the_answer() {
        let site = Url::parse("https://www.muster.example/").unwrap();
        assert!(query(&site).contains("<http://muster.example>"));
        let got = parse(
            &serde_json::json!({"results": {"bindings": [{"c": {"value": "http://www.wikidata.org/entity/Q1"},
            "name": {"value": "Muster"}, "ceos": {"value": "Erika Muster|Max Beispiel"}, "employees": {"value": "130"},
            "founded": {"value": "1976-04-01T00:00:00Z"}}]}}),
            &site,
        );
        assert_eq!(got[0].url, "https://www.wikidata.org/wiki/Q1");
        assert_eq!(got[0].fields["managers"].as_array().unwrap().len(), 2);
        assert_eq!(got[0].fields["founded"], "1976-04-01");
    }
}
