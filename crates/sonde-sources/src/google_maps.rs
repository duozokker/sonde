//! Google Maps places without a browser. Ported from gosom/google-maps-scraper (MIT).

use crate::web;
use futures_util::future::join_all;
use serde_json::{Value, json};
use sonde_proto::{
    ErrorCode, Fetcher, Record, SearchRequest, SearchTopic, SondeError, SondeResult, Source, Url,
    async_trait,
};

const PER_PAGE: usize = 20;

pub(crate) struct GoogleMaps;

/// The map view is the whole world, so the town in the query decides.
fn search_url(query: &str, offset: usize) -> SondeResult<Url> {
    let view = format!(
        "!4m12!1m3!1d30000000!2d0!3d0!2m3!1f0!2f0!3f0!3m2!1i600!2i800!4f13.1!7i{PER_PAGE}!8i{offset}\
         !10b1!12m22!1m3!18b1!30b1!34e1!2m3!5m1!6e2!20e3!4b0!10b1!12b1!13b1!16b1!17m1!3e1!20m3!5e2\
         !6b1!14b1!46m1!1b0!96b1!19m4!2m3!1i360!2i120!4i8"
    );
    let query = [
        ("tbm", "map"),
        ("authuser", "0"),
        ("hl", "en"),
        ("q", query),
        ("pb", &view),
    ];
    web::with_query("https://www.google.com/search", &query)
}

fn places(body: &str) -> SondeResult<Vec<Record>> {
    // The first line keeps other sites from loading this as a script.
    let json = body.split_once('\n').map_or("", |(_, json)| json);
    let answer = web::parse(json.as_bytes())?;
    let list = answer.pointer("/0/1").and_then(Value::as_array);
    let found = list
        .into_iter()
        .flatten()
        .filter_map(|entry| place(entry.get(14)?));
    Ok(found.collect())
}

fn place(b: &Value) -> Option<Record> {
    let at = |pointer: &str| b.pointer(pointer).cloned().unwrap_or_default();
    let title = b.get(11)?.as_str()?;
    let lines = b[2].as_array().into_iter().flatten();
    let address: Vec<_> = lines.filter_map(Value::as_str).collect();
    let kinds = b[13].as_array().into_iter().flatten();
    let kinds: Vec<_> = kinds.filter_map(Value::as_str).collect();
    // `0x<area>:0x<place>`; the public link wants the second half as a decimal number.
    let id = web::text(b, "/10").split_once(":0x")?.1;
    let id = u64::from_str_radix(id, 16).ok()?;
    let days = b.pointer("/203/0").and_then(Value::as_array);
    let hours = days.into_iter().flatten().filter_map(|day| {
        let slots = day.get(3)?.as_array()?.iter();
        let slots: Vec<_> = slots.map(|s| web::text(s, "/0")).collect();
        Some(format!("{} {}", web::text(day, "/0"), slots.join(", ")))
    });
    Some(Record {
        topic: SearchTopic::Place,
        title: title.into(),
        url: format!("https://www.google.com/maps?cid={id}"),
        text: web::text(b, "/32/1/1").into(),
        published_date: None,
        fields: web::fields([
            ("address", address.join(", ").into()),
            ("postal_code", at("/183/1/4")),
            ("city", at("/183/1/3")),
            ("country", at("/183/1/6")),
            ("phone", at("/178/0/0")),
            ("website", at("/7/0")),
            ("lat", at("/9/2")),
            ("lon", at("/9/3")),
            ("rating", at("/4/7")),
            ("reviews", at("/4/8")),
            ("category", kinds.join(", ").into()),
            ("hours", json!(hours.collect::<Vec<_>>())),
        ]),
        ..Record::default()
    })
}

#[async_trait]
impl Source for GoogleMaps {
    fn name(&self) -> &'static str {
        "google_maps"
    }
    fn topics(&self) -> &'static [SearchTopic] {
        &[SearchTopic::Place]
    }
    async fn find(&self, req: &SearchRequest, http: &dyn Fetcher) -> SondeResult<Vec<Record>> {
        let query = format!(
            "{} {}",
            req.query,
            req.location.as_deref().unwrap_or_default()
        );
        let query = query.trim();
        let pages = req.max_results.div_ceil(PER_PAGE).clamp(1, 6);
        let page = |i| async move {
            let got = web::page(http, search_url(query, i * PER_PAGE)?).await?;
            places(&String::from_utf8_lossy(&got.body))
        };
        let mut found: Vec<Record> = Vec::new();
        let mut failed = None;
        for page in join_all((0..pages).map(page)).await {
            match page {
                Ok(page) => found.extend(page),
                Err(e) => failed = failed.or(Some(e)),
            }
        }
        match failed {
            Some(e) if found.is_empty() => Err(e),
            _ => Ok(found),
        }
    }
    fn reads(&self, url: &Url) -> bool {
        shown(url).is_some()
    }
    async fn read(&self, url: &Url, http: &dyn Fetcher) -> SondeResult<Vec<Record>> {
        let query = shown(url).ok_or_else(|| SondeError::new(ErrorCode::NotFound, "no place"))?;
        self.find(&SearchRequest::new(query), http).await
    }
}

/// What `/maps/search/<query>` and `/maps/place/<name>` show.
fn shown(url: &Url) -> Option<String> {
    let google = url
        .host_str()?
        .trim_start_matches("www.")
        .starts_with("google.");
    let mut path = url.path_segments()?;
    let ours = google && path.next() == Some("maps") && matches!(path.next()?, "search" | "place");
    let query = path.next().filter(|q| ours && !q.is_empty())?;
    // `+` is a space here, and the query parser undoes both that and the escapes.
    let plain = Url::parse(&format!("https://google.com/?q={query}")).ok()?;
    plain.query_pairs().next().map(|(_, q)| q.into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_place_with_everything_and_one_without() {
        let found = places(include_str!("../fixtures/google_maps.txt")).unwrap();
        assert_eq!(found.len(), 2);
        let first = &found[0];
        assert_eq!(first.title, "Muster Treuhand GmbH");
        assert_eq!(first.url, "https://www.google.com/maps?cid=255");
        for (field, value) in [
            (
                "address",
                json!("Musterstraße 1, 79098 Freiburg im Breisgau"),
            ),
            ("postal_code", json!("79098")),
            ("phone", json!("0761 000000")),
            ("website", json!("https://muster.example/")),
            ("rating", json!(4.7)),
            ("reviews", json!(70)),
            (
                "hours",
                json!(["Monday 8 AM–12 PM, 1–5 PM", "Sunday Closed"]),
            ),
        ] {
            assert_eq!(first.fields[field], value, "{field}");
        }
        assert!(!found[1].fields.contains_key("website"));
    }

    #[test]
    fn addresses_that_show_a_search() {
        let shown = |u: &str| shown(&Url::parse(u).unwrap());
        assert_eq!(
            shown("https://www.google.de/maps/search/Caf%C3%A9+Bonn/@50.7,7.1,13z").as_deref(),
            Some("Café Bonn")
        );
        assert_eq!(shown("https://www.google.com/maps?cid=255"), None);
        assert_eq!(shown("https://maps.example/maps/search/x"), None);
    }
}
