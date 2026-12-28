//! Where a place is, by OpenStreetMap's Nominatim. Every source of a search asks for the
//! same place, so the answer is kept.

use crate::{openstreetmap::Region, web};
use serde_json::Value;
use sonde_proto::{Fetcher, SondeResult};
use std::sync::{Arc, LazyLock};
use tokio::sync::{Mutex, OnceCell};

const KEPT: usize = 64;

#[derive(Default)]
pub(crate) struct Place {
    /// ISO 3166-1 alpha-2, lowercase.
    pub country: String,
    /// The town as people there write it, or the region.
    pub name: String,
    pub is_country: bool,
    /// The Overpass filter for what is in it: its area, or a box around it.
    pub within: String,
    /// Filled by `openstreetmap::region`.
    pub region: OnceCell<Region>,
}

type Known = Mutex<Vec<(String, Arc<Place>)>>;
static KNOWN: LazyLock<Known> = LazyLock::new(Known::default);

/// `None` for a place that does not exist.
pub(crate) async fn locate(http: &dyn Fetcher, name: &str) -> SondeResult<Option<Arc<Place>>> {
    // Held while asking, so the others wait for the answer.
    let mut known = KNOWN.lock().await;
    if let Some((_, place)) = known.iter().find(|(k, _)| k == name) {
        return Ok(Some(place.clone()));
    }
    // A bare postal code exists in many countries.
    let near = match name.len() {
        _ if !name.bytes().all(|b| b.is_ascii_digit()) => "",
        4 => "at,ch",
        _ => "de",
    };
    let query = [
        ("q", name),
        ("countrycodes", near),
        ("format", "jsonv2"),
        ("addressdetails", "1"),
        ("limit", "1"),
    ];
    let url = web::with_query("https://nominatim.openstreetmap.org/search", &query)?;
    let Some(place) = parse(&web::api(http, url).await?) else {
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
    let within = match (web::text(hit, "/osm_type"), hit["osm_id"].as_u64()) {
        ("relation", Some(id)) => format!("area:{}", 3_600_000_000 + id),
        _ => ["/0", "/2", "/1", "/3"]
            .map(|side| web::text(&hit["boundingbox"], side))
            .join(","),
    };
    Some(Place {
        country: web::text(hit, "/address/country_code").to_owned(),
        name: web::text(hit, "/name").to_owned(),
        is_country: web::text(hit, "/addresstype") == "country",
        within,
        region: OnceCell::new(),
    })
}
