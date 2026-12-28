//! Where a place is, by OpenStreetMap's Nominatim. Every source of a search asks for the
//! same place, so the answer is kept.

use super::{Value, api, json, link, openstreetmap::Region, str_at};
use sonde_proto::{Fetcher, SondeResult};
use std::sync::{Arc, LazyLock};
use tokio::sync::{Mutex, OnceCell};

const KEPT: usize = 64;

#[derive(Default)]
pub(super) struct Place {
    /// ISO 3166-1 alpha-2, lowercase.
    pub country: String,
    /// The town as people there write it, or the region.
    pub name: String,
    pub is_country: bool,
    /// Overpass area.
    pub area: Option<u64>,
    /// Filled by `openstreetmap::region`.
    pub region: OnceCell<Region>,
}

type Known = Mutex<Vec<(String, Arc<Place>)>>;
static KNOWN: LazyLock<Known> = LazyLock::new(Known::default);

/// `None` for a place that does not exist.
pub(super) async fn locate(http: &dyn Fetcher, name: &str) -> SondeResult<Option<Arc<Place>>> {
    // Held while asking, so the others wait for the answer.
    let mut known = KNOWN.lock().await;
    if let Some((_, place)) = known.iter().find(|(k, _)| k == name) {
        return Ok(Some(place.clone()));
    }
    let mut url =
        link("https://nominatim.openstreetmap.org/search?format=jsonv2&addressdetails=1&limit=1")?;
    url.query_pairs_mut().append_pair("q", name);
    // A bare postal code exists in many countries.
    if name.bytes().all(|b| b.is_ascii_digit()) {
        let near = if name.len() == 4 { "at,ch" } else { "de" };
        url.query_pairs_mut().append_pair("countrycodes", near);
    }
    let Some(place) = parse(&json(http, api(url)).await?) else {
        return Ok(None);
    };
    let place = Arc::new(place);
    if known.len() == KEPT {
        known.remove(0);
    }
    known.push((name.to_owned(), place.clone()));
    Ok(Some(place))
}

fn parse(found: &Value) -> Option<Place> {
    let hit = found.get(0)?;
    let id = hit["osm_id"].as_u64();
    Some(Place {
        country: str_at(hit, "/address/country_code").to_owned(),
        name: str_at(hit, "/name").to_owned(),
        is_country: str_at(hit, "/addresstype") == "country",
        area: id
            .filter(|_| str_at(hit, "/osm_type") == "relation")
            .map(|id| id + 3_600_000_000),
        region: OnceCell::new(),
    })
}
