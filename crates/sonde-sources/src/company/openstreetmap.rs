//! OpenStreetMap through Overpass: businesses of a trade in any town or region of the
//! world, often with website and email.

use super::{
    Ask, Value, api, ask, company, form, json, link, place, place::Place, str_at, trade, words,
};
use sonde_proto::{Fetcher, Record, SearchRequest, SearchTopic, SondeResult, Source, async_trait};
pub(super) struct OpenStreetMap;

async fn overpass(http: &dyn Fetcher, query: &str) -> SondeResult<Value> {
    let url = link("https://overpass-api.de/api/interpreter")?;
    json(http, form(api(url), [("data", query)])).await
}

/// A district or state: its postal codes, some of which cross the border, and its towns.
#[derive(Default)]
pub(super) struct Region {
    pub postcodes: Vec<String>,
    towns: Vec<String>,
}

impl Region {
    /// "Neustadt an der Weinstraße" and "Neustadt" are the same town here.
    pub fn has(&self, town: &str) -> bool {
        let town = words(town).join(" ") + " ";
        self.towns
            .iter()
            .any(|t| town.starts_with(t) || t.starts_with(&town))
    }
}

/// Overpass answers two requests at a time, so the sources of a search share this one.
pub(super) async fn region<'a>(http: &dyn Fetcher, place: &'a Place) -> SondeResult<&'a Region> {
    place
        .region
        .get_or_try_init(|| load_region(http, place))
        .await
}

async fn load_region(http: &dyn Fetcher, place: &Place) -> SondeResult<Region> {
    let Some(area) = place.area else {
        return Ok(Region::default());
    };
    let query = format!(
        "[out:json][timeout:15];area({area})->.a;(rel[boundary=postal_code](area.a);node[place~\"^(city|town|village|suburb)$\"](area.a););out tags;"
    );
    let found = overpass(http, &query).await?;
    let mut codes: Vec<_> = found["elements"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|e| str_at(e, "/tags/postal_code").to_owned())
        .filter(|c| !c.is_empty())
        .collect();
    codes.sort();
    codes.dedup();
    let towns = found["elements"].as_array().into_iter().flatten();
    let towns = towns.filter(|e| str_at(e, "/type") == "node");
    let towns = towns.map(|e| words(str_at(e, "/tags/name")).join(" ") + " ");
    Ok(Region {
        postcodes: codes,
        towns: towns.collect(),
    })
}

fn parse(found: &Value, trade: &str) -> Vec<Record> {
    let elements = found["elements"].as_array().into_iter().flatten();
    elements
        .filter(|e| !str_at(e, "/tags/name").is_empty())
        .map(|e| {
            let tag = |name: &str| str_at(&e["tags"], &format!("/{name}"));
            let either =
                |a: &str, b: &str| if tag(a).is_empty() { tag(b) } else { tag(a) }.to_owned();
            let name = tag("name");
            let url = format!(
                "https://www.openstreetmap.org/{}/{}",
                str_at(e, "/type"),
                e["id"]
            );
            company(
                name,
                &url,
                &[
                    ("website", either("website", "contact:website").into()),
                    ("email", either("email", "contact:email").into()),
                    ("phone", either("phone", "contact:phone").into()),
                    ("legal_form", super::legal_form(name).into()),
                    (
                        "address",
                        format!("{} {}", tag("addr:street"), tag("addr:housenumber"))
                            .trim()
                            .into(),
                    ),
                    ("postal_code", tag("addr:postcode").into()),
                    ("city", tag("addr:city").into()),
                    ("country", tag("addr:country").into()),
                    ("industry", trade.into()),
                ],
            )
        })
        .collect()
}

#[async_trait]
impl Source for OpenStreetMap {
    fn name(&self) -> &'static str {
        "openstreetmap"
    }
    fn topics(&self) -> &'static [SearchTopic] {
        &[SearchTopic::Company]
    }
    async fn find(&self, req: &SearchRequest, http: &dyn Fetcher) -> SondeResult<Vec<Record>> {
        let Ask::Named {
            what,
            place: Some(town),
        } = ask(req)
        else {
            return Ok(Vec::new());
        };
        let Some(trade) = trade::trade(&what) else {
            return Ok(Vec::new());
        };
        let place = place::locate(http, &town).await?;
        let Some(area) = place.filter(|p| !p.is_country).and_then(|p| p.area) else {
            return Ok(Vec::new());
        };
        let query = format!(
            "[out:json][timeout:15];area({area})->.a;nwr[{}][name](area.a);out tags {};",
            trade.osm.replace('=', "=\"") + "\"",
            req.max_results
        );
        Ok(parse(
            &overpass(http, &query).await?,
            &trade
                .osm
                .split('=')
                .next_back()
                .unwrap_or_default()
                .replace('_', " "),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_tags_of_both_spellings() {
        let found = serde_json::json!({"elements": [
            {"type": "node", "id": 7, "tags": {"name": "Muster GmbH", "contact:website": "https://muster.example", "addr:street": "Musterweg", "addr:housenumber": "5"}},
            {"type": "node", "id": 8, "tags": {"office": "tax_advisor"}}
        ]});
        let got = parse(&found, "tax_advisor");
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].url, "https://www.openstreetmap.org/node/7");
        assert_eq!(got[0].fields["website"], "https://muster.example");
        assert_eq!(got[0].fields["address"], "Musterweg 5");
        assert!(!got[0].fields.contains_key("email"));
    }
}
