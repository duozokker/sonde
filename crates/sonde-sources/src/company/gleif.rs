//! GLEIF, the global register of legal entity identifiers: three million companies with
//! their legal name, address and register number. Free, CC0.

use super::{Ask, Value, ask, company, names, trade, words};
use crate::{place, web};
use sonde_proto::{Fetcher, Record, SearchRequest, SearchTopic, SondeResult, Source, async_trait};

const API: &str = "https://api.gleif.org/api/v1/lei-records";

pub(super) struct Gleif;

fn parse(found: &Value) -> Vec<Record> {
    let records = found["data"].as_array().into_iter().flatten();
    records
        .map(|r| {
            let entity = &r["attributes"]["entity"];
            let at = |pointer: &str| -> Value { web::text(entity, pointer).into() };
            let street = entity["legalAddress"]["addressLines"]
                .as_array()
                .into_iter()
                .flatten();
            let street: Vec<_> = street.filter_map(Value::as_str).collect();
            let lei = web::text(r, "/id");
            company(
                web::text(entity, "/legalName/name"),
                &format!("https://search.gleif.org/#/record/{lei}"),
                [
                    ("lei", lei.into()),
                    (
                        "legal_form",
                        super::legal_form(web::text(entity, "/legalName/name")).into(),
                    ),
                    ("address", street.join(", ").into()),
                    ("postal_code", at("/legalAddress/postalCode")),
                    ("city", at("/legalAddress/city")),
                    ("country", at("/legalAddress/country")),
                    ("register", at("/registeredAs")),
                    (
                        "founded",
                        web::text(entity, "/creationDate").get(..10).into(),
                    ),
                    ("status", web::text(entity, "/status").to_lowercase().into()),
                ],
            )
        })
        .collect()
}

/// The record of the company with this register number, if the name agrees: every
/// court counts its own numbers.
pub(super) async fn by_register(http: &dyn Fetcher, name: &str, register: &str) -> Option<Record> {
    let start = ["HRB", "HRA", "GnR", "PR", "VR", "FN"]
        .iter()
        .find_map(|k| register.find(k))?;
    let number = register[start..].trim_start_matches("FN ");
    let url = web::with_query(API, &[("filter[entity.registeredAs]", number)]).ok()?;
    let found = parse(&web::api(http, url).await.ok()?);
    found
        .into_iter()
        .find(|r| words(&r.title).first() == words(name).first())
}

#[async_trait]
impl Source for Gleif {
    fn name(&self) -> &'static str {
        "gleif"
    }
    fn topics(&self) -> &'static [SearchTopic] {
        &[SearchTopic::Company]
    }
    async fn find(&self, req: &SearchRequest, http: &dyn Fetcher) -> SondeResult<Vec<Record>> {
        let Ask::Named { what, place: town } = ask(req) else {
            return Ok(Vec::new());
        };
        if trade::trade(&what).is_some() {
            return Ok(Vec::new());
        }
        let mut url = web::url(API)?;
        url.query_pairs_mut()
            .append_pair("filter[entity.names]", &what)
            .append_pair("page[size]", &req.max_results.clamp(10, 100).to_string());
        if let Some(town) = town {
            let Some(place) = place::locate(http, &town).await? else {
                return Ok(Vec::new());
            };
            url.query_pairs_mut().append_pair(
                "filter[entity.legalAddress.country]",
                &place.country.to_uppercase(),
            );
            if !place.is_country {
                url.query_pairs_mut()
                    .append_pair("filter[entity.legalAddress.city]", &place.name);
            }
        }
        let mut found = parse(&web::api(http, url).await?);
        found.retain(|r| names(&what, &r.title));
        // The company itself before its funds and subsidiaries.
        found.sort_by_key(|r| words(&r.title).len());
        Ok(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_records() {
        let got = parse(
            &serde_json::json!({"data": [{"id": "5299MUSTER", "attributes": {"entity": {
                "legalName": {"name": "Muster eG"}, "registeredAs": "GnR 70", "status": "ACTIVE",
                "creationDate": "2003-01-07T23:00:00Z",
                "legalAddress": {"addressLines": ["Musterweg 6"], "city": "Nürnberg", "postalCode": "90329", "country": "DE"}
            }}}]}),
        );
        assert_eq!(got[0].title, "Muster eG");
        assert_eq!(got[0].fields["register"], "GnR 70");
        assert_eq!(got[0].fields["founded"], "2003-01-07");
    }
}
