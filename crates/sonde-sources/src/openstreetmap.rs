//! Places from OpenStreetMap: free, no key, no cap on a whole region. Photon turns the words
//! into a kind of place, Nominatim the town into an area, Overpass lists all of that kind.

use crate::{
    company::{Ask, ask, trade::trade, words},
    place::{self, Place},
    web,
};
use serde_json::Value;
use sonde_proto::{
    ErrorCode, Fetcher, Record, SearchRequest, SearchTopic, SondeError, SondeResult, Source,
    async_trait,
};
use std::collections::HashMap;

const KINDS: [&str; 7] = [
    "amenity",
    "craft",
    "healthcare",
    "leisure",
    "office",
    "shop",
    "tourism",
];

/// How German and English name the doctors that the map tells apart by specialty.
const SPECIALTIES: [(&str, &str); 29] = [
    ("hausarzt", "general"),
    ("hausärzt", "general"),
    ("allgemeinmed", "general"),
    ("general pract", "general"),
    ("hautarzt", "dermatology"),
    ("hautärzt", "dermatology"),
    ("dermatolog", "dermatology"),
    ("augenarzt", "ophthalmology"),
    ("augenärzt", "ophthalmology"),
    ("ophthalm", "ophthalmology"),
    ("kinderarzt", "paediatrics"),
    ("kinderärzt", "paediatrics"),
    ("pediatric", "paediatrics"),
    ("frauenarzt", "gynaecology"),
    ("frauenärzt", "gynaecology"),
    ("gyn", "gynaecology"),
    ("orthopäde", "orthopaedics"),
    ("orthopaedi", "orthopaedics"),
    ("orthopedi", "orthopaedics"),
    ("kardiolog", "cardiology"),
    ("cardiolog", "cardiology"),
    ("internist", "internal"),
    ("hno", "otolaryngology"),
    ("radiolog", "radiology"),
    ("urolog", "urology"),
    ("neurolog", "neurology"),
    ("psychiat", "psychiatry"),
    ("kieferorthop", "orthodontics"),
    ("orthodont", "orthodontics"),
];

pub(crate) struct OpenStreetMap;

/// The Overpass filter for a doctor of this kind.
fn doctors(query: &str) -> Option<String> {
    let query = query.to_lowercase();
    let named = SPECIALTIES.iter().filter(|(word, _)| query.contains(word));
    // "Kieferorthopäde" also holds "orthopäde".
    let (_, specialty) = named.max_by_key(|(word, _)| word.len())?;
    Some(format!(
        "[\"healthcare:speciality\"~\"(^|;){specialty}(;|$)\"]"
    ))
}

fn record(kind: &str, id: &Value, tags: &Value, lat: &Value, lon: &Value) -> Record {
    let tag = |keys: &[&str]| {
        let mut said = keys.iter().filter_map(|k| tags.get(*k));
        said.next().cloned().unwrap_or_default()
    };
    let street = [
        tag(&["addr:street", "street"]),
        tag(&["addr:housenumber", "housenumber"]),
    ];
    let street = street
        .each_ref()
        .map(|v| v.as_str().unwrap_or_default())
        .join(" ");
    let category = KINDS.iter().find_map(|k| tags.get(*k)).cloned();
    Record {
        topic: SearchTopic::Place,
        title: web::text(tags, "/name").into(),
        url: format!("https://www.openstreetmap.org/{kind}/{id}"),
        text: "© OpenStreetMap contributors".into(),
        published_date: None,
        fields: web::fields([
            ("address", street.trim().into()),
            ("postal_code", tag(&["addr:postcode", "postcode"])),
            ("city", tag(&["addr:city", "city"])),
            ("country", tag(&["addr:country", "countrycode"])),
            ("phone", tag(&["phone", "contact:phone"])),
            ("email", tag(&["email", "contact:email"])),
            ("website", tag(&["website", "contact:website", "url"])),
            ("lat", lat.clone()),
            ("lon", lon.clone()),
            (
                "category",
                category.or_else(|| tags.get("osm_value").cloned()).into(),
            ),
            ("specialty", tag(&["healthcare:speciality"])),
            ("hours", tag(&["opening_hours"])),
        ]),
        ..Record::default()
    }
}

/// Photon's hits, and the Overpass filter for the kind of place most of them are.
fn hits(answer: &Value) -> (Vec<Record>, Option<String>) {
    let mut records = Vec::new();
    let mut counts: HashMap<String, usize> = HashMap::new();
    for hit in answer["features"].as_array().into_iter().flatten() {
        let tags = &hit["properties"];
        let (key, value) = (web::text(tags, "/osm_key"), web::text(tags, "/osm_value"));
        if !KINDS.contains(&key) || web::text(tags, "/name").is_empty() {
            continue;
        }
        *counts.entry(format!("[{key:?}={value:?}]")).or_default() += 1;
        let kind = match web::text(tags, "/osm_type") {
            "N" => "node",
            "W" => "way",
            _ => "relation",
        };
        let at = &hit["geometry"]["coordinates"];
        records.push(record(kind, &tags["osm_id"], tags, &at[1], &at[0]));
    }
    // A name finds one or two places, a trade many of the same kind.
    let most = counts.into_iter().max_by_key(|(_, n)| *n);
    let kind = most.filter(|(_, n)| *n > 2 && 2 * n >= records.len());
    (records, kind.map(|(kind, _)| kind))
}

async fn overpass(http: &dyn Fetcher, ask: &str) -> SondeResult<Value> {
    let ask = format!("[out:json][timeout:12];{ask}");
    let url = web::with_query("https://overpass-api.de/api/interpreter", &[("data", &ask)])?;
    web::api(http, url).await
}

/// A district or state: its postal codes, some of which cross the border, and its towns.
#[derive(Default)]
pub(crate) struct Region {
    pub postcodes: Vec<String>,
    towns: Vec<String>,
}

impl Region {
    /// "Neustadt an der Weinstraße" and "Neustadt" are the same town here.
    pub fn has(&self, town: &str) -> bool {
        let town = spelled(town);
        let mut towns = self.towns.iter();
        towns.any(|t| town.starts_with(t) || t.starts_with(&town))
    }
}

fn spelled(town: &str) -> String {
    words(town).join(" ") + " "
}

/// Overpass answers two requests at a time, so the sources of a search share this one.
pub(crate) async fn region<'a>(http: &dyn Fetcher, place: &'a Place) -> SondeResult<&'a Region> {
    place
        .region
        .get_or_try_init(async || {
            let within = &place.within;
            if !within.starts_with("area") {
                return Ok(Region::default());
            }
            let found = overpass(http, &format!("(rel[boundary=postal_code]({within});node[place~\"^(city|town|village|suburb)$\"]({within}););out tags;")).await?;
            let mut region = Region::default();
            for e in found["elements"].as_array().into_iter().flatten() {
                match web::text(e, "/tags/postal_code") {
                    _ if e["type"] == "node" => region.towns.push(spelled(web::text(e, "/tags/name"))),
                    "" => {}
                    code => region.postcodes.push(code.to_owned()),
                }
            }
            region.postcodes.sort();
            region.postcodes.dedup();
            Ok(region)
        })
        .await
}

async fn all_of_kind(
    http: &dyn Fetcher,
    kind: &str,
    town: &str,
    max: usize,
) -> SondeResult<Vec<Record>> {
    let place = place::locate(http, town).await?;
    // Too many in a whole country.
    let Some(place) = place.filter(|p| !p.is_country) else {
        return Ok(Vec::new());
    };
    let ask = format!("nwr{kind}[name]({});out center tags {max};", place.within);
    let answer = overpass(http, &ask).await?;
    let found = answer["elements"].as_array();
    let found = found.ok_or_else(|| SondeError::new(ErrorCode::UpstreamFailed, "no places"))?;
    let mut records: Vec<_> = found.iter().map(element).collect();
    // The order is by number, so the best described come first.
    records.sort_by_key(|r| std::cmp::Reverse(r.fields.len()));
    Ok(records)
}

fn element(e: &Value) -> Record {
    let at = if e["center"].is_object() {
        &e["center"]
    } else {
        e
    };
    record(
        web::text(e, "/type"),
        &e["id"],
        &e["tags"],
        &at["lat"],
        &at["lon"],
    )
}

#[async_trait]
impl Source for OpenStreetMap {
    fn name(&self) -> &'static str {
        "openstreetmap"
    }
    fn topics(&self) -> &'static [SearchTopic] {
        &[SearchTopic::Place, SearchTopic::Company]
    }
    async fn find(&self, req: &SearchRequest, http: &dyn Fetcher) -> SondeResult<Vec<Record>> {
        let Ask::Named { what, place: town } = ask(req) else {
            return Ok(Vec::new());
        };
        let town = town.unwrap_or_default();
        let known = doctors(&what).or_else(|| trade(&what).map(|t| t.osm.to_owned()));
        let (mut records, kind) = match known.filter(|_| !town.is_empty()) {
            Some(kind) => (Vec::new(), Some(kind)),
            // Registers know a company by its name.
            None if req.topic == SearchTopic::Company => return Ok(Vec::new()),
            None => {
                let query = format!("{what} {town}");
                let query = [("q", query.trim()), ("limit", "20")];
                let url = web::with_query("https://photon.komoot.io/api/", &query)?;
                hits(&web::api(http, url).await?)
            }
        };
        if let Some(kind) = kind.filter(|_| !town.is_empty()) {
            let max = req.max_results.clamp(20, 1000);
            match all_of_kind(http, &kind, &town, max).await {
                Ok(all) if !all.is_empty() => records = all,
                Err(e) if records.is_empty() => return Err(e),
                _ => {}
            }
        }
        records.iter_mut().for_each(|r| r.topic = req.topic);
        Ok(records)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn hit(id: u32, value: &str) -> Value {
        json!({"properties": {"osm_type": "N", "osm_id": id, "osm_key": "office", "osm_value": value,
            "name": "Muster", "street": "Weg", "housenumber": "1", "postcode": "53111", "city": "Bonn"},
            "geometry": {"coordinates": [7.1, 50.7]}})
    }

    #[test]
    fn a_trade_is_a_kind_and_a_name_is_not() {
        let trade: Vec<_> = (0..4).map(|i| hit(i, "tax_advisor")).collect();
        let (records, kind) = hits(&json!({ "features": trade }));
        assert_eq!(kind.as_deref(), Some(r#"["office"="tax_advisor"]"#));
        assert_eq!(records[1].url, "https://www.openstreetmap.org/node/1");
        assert_eq!(records[1].fields["address"], "Weg 1");
        assert_eq!(records[1].fields["lat"], 50.7);
        assert_eq!(hits(&json!({"features": [hit(1, "company")]})).1, None);
    }

    #[test]
    fn an_element_and_the_doctors() {
        let practice = element(
            &json!({"type": "way", "id": 5, "center": {"lat": 1.0, "lon": 2.0},
            "tags": {"name": "Praxis Muster", "amenity": "doctors", "contact:phone": "+49 228 000000",
                "healthcare:speciality": "dermatology;allergology"}}),
        );
        assert_eq!(practice.url, "https://www.openstreetmap.org/way/5");
        assert_eq!(practice.fields["phone"], "+49 228 000000");
        assert_eq!(practice.fields["specialty"], "dermatology;allergology");
        assert!(doctors("Kieferorthopäde").unwrap().contains("orthodontics"));
        assert_eq!(doctors("Augenoptiker"), None);
    }
}
