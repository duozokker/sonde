//! Every company in the Swiss commercial register, from the federal open data service
//! LINDAS. Its purpose clause makes trades searchable.

use super::{Ask, Value, ask, company, form, names, sparql, trade, words};
use crate::{place, web};
use sonde_proto::{Fetcher, Record, SearchRequest, SearchTopic, SondeResult, Source, async_trait};

pub(super) struct Zefix;

fn query(what: &str, town: Option<&str>, limit: usize) -> String {
    // `words` leaves letters and digits only, so nothing can end the literal.
    let spelled = |w: &str| {
        w.replace("ae", "(ae|ä)")
            .replace("oe", "(oe|ö)")
            .replace("ue", "(ue|ü)")
    };
    let has = |field: &str| {
        let all = words(what)
            .iter()
            .map(|w| format!(r#"REGEX({field},"{}","i")"#, spelled(w)))
            .collect::<Vec<_>>();
        all.join(" && ")
    };
    let town = town.map_or(String::new(), |t| {
        let t: String = t
            .chars()
            .filter(|c| c.is_alphanumeric() || " .-'()".contains(*c))
            .collect();
        format!(r#"FILTER(?town = "{t}")"#)
    });
    let named = has("?name");
    let wanted = if town.is_empty() {
        has("?name")
    } else {
        format!("({}) || ({})", has("?name"), has("?purpose"))
    };
    format!(
        r#"PREFIX s: <http://schema.org/>
SELECT ?c ?name ?purpose ?street ?code ?town ?uid (SAMPLE(?f) AS ?form) WHERE {{ GRAPH <https://lindas.admin.ch/foj/zefix> {{
?c a <https://schema.ld.admin.ch/ZefixOrganisation>; s:legalName ?name; s:address ?a.
?a s:addressLocality ?town. {town}
OPTIONAL {{ ?a s:streetAddress ?street }} OPTIONAL {{ ?a s:postalCode ?code }} OPTIONAL {{ ?c s:description ?purpose }}
OPTIONAL {{ ?c s:identifier ?i. ?i s:name "CompanyUID"; s:value ?uid }}
FILTER({wanted}) }}
OPTIONAL {{ ?c s:additionalType/s:name ?f FILTER(LANG(?f) = "de") }}
}} GROUP BY ?c ?name ?purpose ?street ?code ?town ?uid ORDER BY DESC({named}) STRLEN(?name) LIMIT {limit}"#
    )
}

fn parse(found: &Value) -> Vec<Record> {
    let rows = found["results"]["bindings"]
        .as_array()
        .into_iter()
        .flatten();
    rows.map(|row| {
        let at = |name: &str| web::text(&row[name], "/value");
        let uid = at("uid");
        let mut record = company(
            at("name"),
            &format!("https://www.zefix.ch/de/search/entity/list?name={uid}"),
            [
                ("legal_form", at("form").into()),
                ("address", at("street").into()),
                ("postal_code", at("code").into()),
                ("city", at("town").into()),
                ("country", "CH".into()),
                ("register", uid.into()),
            ],
        );
        record.text = at("purpose").to_owned();
        record
    })
    .collect()
}

#[async_trait]
impl Source for Zefix {
    fn name(&self) -> &'static str {
        "zefix"
    }
    fn topics(&self) -> &'static [SearchTopic] {
        &[SearchTopic::Company]
    }
    async fn find(&self, req: &SearchRequest, http: &dyn Fetcher) -> SondeResult<Vec<Record>> {
        let Ask::Named { what, place: town } = ask(req) else {
            return Ok(Vec::new());
        };
        let place = match town {
            Some(town) => match place::locate(http, &town)
                .await?
                .filter(|p| p.country == "ch")
            {
                Some(place) => Some(place),
                None => return Ok(Vec::new()),
            },
            None => None,
        };
        let town = place.as_ref().filter(|p| !p.is_country).map(|p| &*p.name);
        // Swiss advisers call themselves trustees.
        let what = match trade::trade(&what).map(|t| t.german) {
            Some("Steuerberater" | "Wirtschaftsprüfer") => "treuhand",
            Some(german) => german.trim_end_matches("en"),
            None => &what,
        };
        let query = query(what, town, req.max_results.min(1000));
        let req = form(
            sparql(web::url("https://lindas.admin.ch/query")?),
            [("query", &*query)],
        );
        let mut found = parse(&web::json(http, req).await?);
        if place.is_none() {
            // "Kappler" is no answer to "Apple".
            found.retain(|r| names(what, &r.title));
        }
        Ok(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_query_cannot_break_out_of_its_literals() {
        let q = query(r#"muster" } DROP"#, Some(r#"Z" }"#), 5);
        assert!(q.contains(r#"REGEX(?name,"muster","i") && REGEX(?name,"drop","i")"#));
        assert!(q.contains(r#"?town = "Z ""#));
    }

    #[test]
    fn reads_rows() {
        let got = parse(&serde_json::json!({"results": {"bindings": [{
            "name": {"value": "Muster Treuhand AG"}, "uid": {"value": "CHE101000000"}, "town": {"value": "Kriens"},
            "purpose": {"value": "Führung eines Treuhandbüros"}}]}}));
        assert_eq!(got[0].fields["register"], "CHE101000000");
        assert_eq!(got[0].text, "Führung eines Treuhandbüros");
    }
}
