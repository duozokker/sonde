//! Google Maps places and their reviews without a browser. Places ported from
//! gosom/google-maps-scraper (MIT), reviews from YasogaN/google-maps-review-scraper (MIT).

use crate::embedded::{headline, prose, unix, upstream};
use crate::web;
use base64::{Engine as _, prelude::BASE64_URL_SAFE_NO_PAD};
use futures_util::future::join_all;
use serde_json::{Value, json};
use sonde_proto::{
    ErrorCode, FetchRequest, Fetcher, Record, SearchRequest, SearchTopic, SondeError, SondeResult,
    Source, Url, async_trait,
};
use std::collections::HashSet;

const PER_PAGE: usize = 20;
/// Google takes four seconds for each answer, however long the list is.
const REVIEWS: usize = 50;
const REVIEW_PAGES: usize = 4;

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
        url: link(id),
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
        is_shared(url) || number(url).is_some() || shown(url).is_some()
    }
    async fn read(
        &self,
        url: &Url,
        limit: Option<usize>,
        http: &dyn Fetcher,
    ) -> SondeResult<Vec<Record>> {
        let landed = if is_shared(url) {
            http.fetch(FetchRequest::new(url.clone())).await?.final_url
        } else {
            url.clone()
        };
        let wanted = limit.unwrap_or(0);
        if let Some(id) = number(&landed) {
            let (place, list) = tokio::join!(
                self.numbered(id, http),
                reviews(id, order(url), wanted, http)
            );
            return Ok(with_reviews(place?, list));
        }
        let query =
            shown(&landed).ok_or_else(|| SondeError::new(ErrorCode::NotFound, "no place"))?;
        let mut found = self.find(&SearchRequest::new(query), http).await?;
        // A search for the name also finds its neighbours.
        if landed.path().starts_with("/maps/place") && !found.is_empty() {
            let place = found.swap_remove(0);
            let id = Url::parse(&place.url).ok().and_then(|u| number(&u));
            let list = reviews(id.unwrap_or_default(), order(url), wanted, http).await;
            return Ok(with_reviews(place, list));
        }
        Ok(found)
    }
}

impl GoogleMaps {
    /// The place with this number, by way of its name and address.
    async fn numbered(&self, id: u64, http: &dyn Fetcher) -> SondeResult<Record> {
        let number = id.to_string();
        let map = [("cid", number.as_str()), ("hl", "en"), ("output", "embed")];
        let map = web::with_query("https://www.google.com/maps", &map)?;
        let html = web::page(http, map).await?.body;
        let (name, known) = embedded(&String::from_utf8_lossy(&html), id)
            .ok_or_else(|| SondeError::new(ErrorCode::NotFound, "no place"))?;
        let found = self.find(&SearchRequest::new(name), http).await;
        // Another branch may come first.
        let same = found.unwrap_or_default().into_iter();
        Ok({ same }.find(|r| r.url == known.url).unwrap_or(known))
    }
}

/// The public link to a place.
fn link(id: u64) -> String {
    format!("https://www.google.com/maps?cid={id}")
}

fn with_reviews(mut place: Record, list: SondeResult<(Vec<Record>, bool)>) -> Vec<Record> {
    let (mut list, more) = list.unwrap_or_else(|e| {
        place.text += &format!("\n\nThe reviews did not load, ask again: {}.", e.message);
        (Vec::new(), false)
    });
    place.cut = more;
    list.insert(0, place);
    list
}

/// `sort=lowest`, `highest` or `relevant` in the address of the place; newest first without.
fn order(url: &Url) -> u8 {
    let sort = url.query_pairs().find(|(k, _)| k == "sort");
    match sort.as_ref().map(|(_, v)| &**v) {
        Some("relevant") => 1,
        Some("highest") => 3,
        Some("lowest") => 4,
        _ => 2,
    }
}

type Listed = (Vec<(String, Record)>, Option<String>);

/// The list below a place on Google's search page, and whether it goes on.
async fn reviews(
    place: u64,
    order: u8,
    wanted: usize,
    http: &dyn Fetcher,
) -> SondeResult<(Vec<Record>, bool)> {
    let mut found: Vec<Record> = Vec::new();
    let (mut seen, mut marks) = (HashSet::new(), HashSet::new());
    let mut next = Value::Null;
    for _ in 0..REVIEW_PAGES {
        if found.len() >= wanted {
            return Ok((found, false));
        }
        let count = (wanted - found.len()).min(REVIEWS);
        let mut ask = vec![Value::Null; 20];
        ask[1] = order.into();
        ask[9] = count.into();
        ask[11] = json!([format!("0x0:{place:#x}")]);
        ask[19] = next;
        let mut outer = vec![Value::Null; 9];
        outer.push(ask.into());
        let ask = json!([null, outer]).to_string();
        let query = [("msc", "gwsrpc"), ("hl", "en"), ("reqpld", &ask)];
        let url = web::with_query(
            "https://www.google.com/httpservice/web/PrivateLocalSearchUiDataService/GetLocalBoqProxy",
            &query,
        )?;
        let ask = || async {
            let got = web::page(http, url.clone()).await?;
            review_list(&String::from_utf8_lossy(&got.body), place)
        };
        // Google drops one now and then.
        let got = match ask().await {
            Err(_) => ask().await,
            got => got,
        };
        let (mut list, more) = match got {
            // What is there already counts more than a page that fails.
            Err(_) if !found.is_empty() => return Ok((found, true)),
            got => got?,
        };
        list.retain(|(id, _)| id.is_empty() || seen.insert(id.clone()));
        found.extend(list.into_iter().map(|(_, review)| review));
        // Without a mark Google starts again at the first review.
        let Some(more) = more else {
            return Ok((found, false));
        };
        // One that was there already leads in a circle, not to the end.
        if !marks.insert(more.clone()) {
            return Ok((found, true));
        }
        next = more.into();
    }
    Ok((found, true))
}

/// The reviews in one answer, each with its id, and the mark of the next.
fn review_list(body: &str, place: u64) -> SondeResult<Listed> {
    let json = body.split_once('\n').map_or("", |(_, json)| json);
    let answer = web::parse(json.as_bytes())?;
    // A place without reviews has the list too, with nothing in it.
    let list = answer.pointer("/1/10").filter(|l| l.is_array());
    let list = list.ok_or_else(|| upstream("the answer holds no list of reviews"))?;
    let found = list[2].as_array().into_iter().flatten();
    let found = found.filter_map(|r| Some((web::text(r, "/5").to_owned(), review(r, place)?)));
    // Empty after the last one.
    let more = Some(web::text(list, "/6")).filter(|m| !m.is_empty());
    Ok((found.collect(), more.map(str::to_owned)))
}

fn review(r: &Value, place: u64) -> Option<Record> {
    let rating = r[1].as_u64()?;
    let millis: i64 = web::text(r, "/2/2").parse().ok()?;
    let text = prose(web::text(r, "/27"));
    let images = r[14].as_array().into_iter().flatten();
    let images: Vec<_> = images
        .filter_map(|i| Some(json!({"type": "image", "url": i[0].as_str()?})))
        .collect();
    Some(Record {
        topic: SearchTopic::Post,
        title: match headline(&text) {
            line if line.is_empty() => format!("{rating} of 5 stars"),
            line => line,
        },
        url: match web::text(r, "/12") {
            "" => link(place),
            url => url.to_owned(),
        },
        text,
        published_date: unix(&json!(millis / 1000)),
        fields: web::fields([
            ("parent_url", link(place).into()),
            ("author", r[3][0].clone()),
            ("rating", rating.into()),
            ("owner_reply", prose(web::text(r, "/4/2")).into()),
            ("lang", r[26].clone()),
            ("media", images.into()),
        ]),
        ..Record::default()
    })
}

/// From the share button. Says nothing about the place until it is followed.
fn is_shared(url: &Url) -> bool {
    match url.host_str() {
        Some("maps.app.goo.gl") => true,
        Some("goo.gl") => url.path().starts_with("/maps/"),
        _ => false,
    }
}

fn is_google(url: &Url) -> bool {
    let host = url.host_str().unwrap_or_default();
    let host = host.trim_start_matches("www.");
    host.starts_with("maps.google.")
        || host.starts_with("google.") && url.path().starts_with("/maps")
}

/// The number of the place, which every link to a single one holds in some form: `cid=255`,
/// `0x<area>:0xff` in the path or `ftid`, or a place id that encodes both halves.
fn number(url: &Url) -> Option<u64> {
    let local = url.host_str() == Some("search.google.com") && url.path().starts_with("/local/");
    if !local && !is_google(url) {
        return None;
    }
    let hex = |text: &str| u64::from_str_radix(text.split_once(":0x")?.1, 16).ok();
    let named = url.query_pairs().find_map(|(key, value)| match &*key {
        "cid" => value.parse().ok(),
        "ftid" => hex(&value),
        "q" => place_id(value.strip_prefix("place_id:")?),
        "query_place_id" | "placeid" | "place_id" => place_id(&value),
        _ => None,
    });
    named.or_else(|| {
        let path = percent_encoding::percent_decode_str(url.as_str()).decode_utf8_lossy();
        let id = path.split_once("!1s0x")?.1;
        hex(id.split(['!', '?', '&', '/']).next()?)
    })
}

/// `ChIJ…` is a message with two fixed numbers; the second one is the place.
fn place_id(id: &str) -> Option<u64> {
    let bytes = BASE64_URL_SAFE_NO_PAD.decode(id).ok()?;
    match bytes.get(..20)? {
        [10, 18, 9, area_and_place @ ..] if area_and_place[8] == 17 => {
            let place = area_and_place[9..].try_into().ok()?;
            Some(u64::from_le_bytes(place))
        }
        _ => None,
    }
}

/// Name and address in the small map for other sites, and the little that it says itself.
fn embedded(html: &str, id: u64) -> Option<(String, Record)> {
    let map = web::between(html, "initEmbed(", ");\n")?;
    let map = web::parse(map.as_bytes()).ok()?;
    let place = map.pointer("/21/3")?;
    let lines = place[2].as_array().into_iter().flatten();
    let address: Vec<_> = lines.filter_map(Value::as_str).collect();
    let known = Record {
        topic: SearchTopic::Place,
        title: web::text(place, "/1").to_owned(),
        url: link(id),
        fields: web::fields([
            ("address", address.join(", ").into()),
            ("lat", place[0][2][0].clone()),
            ("lon", place[0][2][1].clone()),
        ]),
        ..Record::default()
    };
    Some((place[0][1].as_str()?.to_owned(), known))
}

/// What `/maps/search/<query>`, `/maps/place/<name>` and `/maps?q=<query>` show.
fn shown(url: &Url) -> Option<String> {
    let google = is_google(url).then_some(url)?;
    let path: Vec<_> = google.path_segments()?.filter(|p| !p.is_empty()).collect();
    if let ["maps", "search" | "place", query, ..] = path[..] {
        // `+` is a space here, and the query parser undoes both that and the escapes.
        let plain = Url::parse(&format!("https://google.com/?q={query}")).ok()?;
        return plain.query_pairs().next().map(|(_, q)| q.into_owned());
    }
    let mut pairs = google.query_pairs();
    let query = pairs.find(|(k, _)| k == "q" || k == "query")?.1;
    Some(query.into_owned()).filter(|q| !q.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sonde_proto::{ChallengeVerdict, FetchResponse, HeaderList};
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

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
        assert_eq!(
            shown("https://www.google.com/maps/search/?api=1&query=a%20b").as_deref(),
            Some("a b")
        );
        assert_eq!(shown("https://maps.google.com/?q=x").as_deref(), Some("x"));
        assert_eq!(shown("https://www.google.com/search?q=x"), None);
        assert_eq!(shown("https://maps.example/maps/search/x"), None);
    }

    #[test]
    fn links_to_one_place() {
        for (link, reads) in [
            ("https://maps.app.goo.gl/2nWdWPR2gTpXpxqx6", true),
            ("https://www.google.com/maps?cid=255", true),
            ("https://maps.google.com/?cid=255", true),
            ("https://www.google.com/maps?cid=x", false),
            (
                "https://search.google.com/local/reviews?placeid=ChIJiQnyVcZRqEcRY0xnhE77uyY",
                true,
            ),
            ("https://goo.gl/abc", false),
        ] {
            assert_eq!(
                GoogleMaps.reads(&Url::parse(link).unwrap()),
                reads,
                "{link}"
            );
        }
        let place = r#"[["1", "Muster GmbH, Ring 1", [47.9, 7.8]], "Muster GmbH", ["Ring 1"]]"#;
        let html = format!("initEmbed([{}[0,0,0,{place}]]);\n", "0,".repeat(21));
        let (name, known) = embedded(&html, 255).unwrap();
        assert_eq!(name, "Muster GmbH, Ring 1");
        assert_eq!(known.fields["address"], "Ring 1");
        assert_eq!(known.fields["lat"], 47.9);
    }

    #[test]
    fn every_link_holds_the_number_of_the_place() {
        for link in [
            "https://www.google.com/maps?cid=2791100708733537379",
            "https://www.google.de/maps/place/Tor/@52.5,13.3,17z/data=!3m1!4b1!4m6!3m5!1s0x47a851c655f20989:0x26bbfb4e84674c63!8m2",
            "https://www.google.com/maps/place/Tor/data=!4m2!3m1!1s0x47a851c655f20989%3A0x26bbfb4e84674c63?hl=de",
            "https://maps.google.com/?ftid=0x47a851c655f20989:0x26bbfb4e84674c63",
            "https://www.google.com/maps/place/?q=place_id:ChIJiQnyVcZRqEcRY0xnhE77uyY",
            "https://www.google.com/maps/search/?api=1&query=Tor&query_place_id=ChIJiQnyVcZRqEcRY0xnhE77uyY",
        ] {
            let url = Url::parse(link).unwrap();
            assert_eq!(number(&url), Some(0x26bb_fb4e_8467_4c63), "{link}");
        }
        for id in [
            "",
            "ChIJ",
            "GhIJ_7BR6RwYSkARYDKfvE46G0A",
            "ChIJiQnyVcZRqEcRY0xnhE77",
        ] {
            assert_eq!(place_id(id), None, "{id}");
        }
    }

    #[test]
    fn reviews_with_and_without_a_text() {
        let mut full = vec![Value::Null; 49];
        full[1] = json!(4);
        full[2] = json!(["2 months ago", null, "1791273245143"]);
        full[3] = json!(["Kim M."]);
        full[4] = json!([null, "a month ago", "Danke!<br>Ihr Team"]);
        full[5] = json!("Ci9");
        full[14] = json!([["https://images.example/1"]]);
        full[26] = json!("de");
        full[27] = json!("Gute Lage<br>und ruhig");
        let mut bare = full.clone();
        (bare[1], bare[27]) = (json!(1), json!(""));
        let list = json!([
            null,
            [
                0,
                1,
                2,
                3,
                4,
                5,
                6,
                7,
                8,
                9,
                [null, null, [full, bare, [null]], 0, 0, 0, "next"]
            ]
        ]);
        let (got, next) = review_list(&format!(")]}}'\n{list}"), 255).unwrap();
        assert_eq!((got.len(), next.as_deref()), (2, Some("next")));
        let (ids, got): (Vec<_>, Vec<_>) = got.into_iter().unzip();
        assert_eq!(ids, ["Ci9", "Ci9"]);
        assert_eq!(got[0].text, "Gute Lage\nund ruhig");
        assert_eq!(
            got[0].published_date.as_deref(),
            Some("2026-10-06T07:54:05Z")
        );
        for (field, value) in [
            ("author", json!("Kim M.")),
            ("rating", json!(4)),
            ("owner_reply", json!("Danke!\nIhr Team")),
            ("parent_url", json!("https://www.google.com/maps?cid=255")),
            (
                "media",
                json!([{"type": "image", "url": "https://images.example/1"}]),
            ),
        ] {
            assert_eq!(got[0].fields[field], value, "{field}");
        }
        assert_eq!(got[1].title, "1 of 5 stars");
        assert!(review_list("<html>", 1).is_err());
        let holds = |list: Value| {
            let answer = json!([[], [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, list]]);
            review_list(&format!(")]}}'\n{answer}"), 1)
        };
        let none = holds(json!([null, null, null, null, null, null, ""])).unwrap();
        assert!(none.0.is_empty() && none.1.is_none());
        assert!(holds(Value::Null).is_err());
        assert!(review_list(")]}'\n[null,[]]", 1).is_err());
        assert!(review_list(")]}'\n{\"error\":{\"code\":500}}", 1).is_err());
    }

    /// Pages with the id of one review and the mark of the next. After them it fails.
    struct Site {
        pages: &'static [(&'static str, &'static str)],
        asked: AtomicUsize,
    }

    #[async_trait]
    impl Fetcher for Site {
        async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
            let mut review = vec![Value::Null; 28];
            review[1] = json!(5);
            review[2] = json!([null, null, "1791273245143"]);
            let page = self.pages.get(self.asked.fetch_add(1, Relaxed));
            let (id, mark) = page.copied().unwrap_or_default();
            review[5] = json!(id);
            let list = json!([null, null, [review], null, null, null, mark]);
            let answer = json!([null, [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, list]]);
            Ok(FetchResponse {
                final_url: req.url,
                status: if page.is_some() { 200 } else { 500 },
                headers: HeaderList::default(),
                body: format!(")]}}'\n{answer}").into(),
                truncated: false,
                redirects: Vec::new(),
                challenge: ChallengeVerdict::default(),
                elapsed_ms: 0,
            })
        }
        fn classify(&self, _: u16, _: &HeaderList, _: &[u8]) -> ChallengeVerdict {
            ChallengeVerdict::default()
        }
    }

    #[tokio::test]
    async fn the_list_of_reviews_ends_and_repeats_nothing() {
        for (pages, asked, found, more) in [
            (&[("a", "")][..], 1, 1, false),
            // A page of known ones may lie before new ones.
            (&[("a", "1"), ("a", "2"), ("b", "")], 3, 2, false),
            (&[("a", "1"), ("b", "1")], 2, 2, true),
            (
                &[("a", "1"), ("b", "2"), ("c", "3"), ("d", "4")],
                4,
                4,
                true,
            ),
            // Asked twice for the second page, which never came.
            (&[("a", "1")], 3, 1, true),
        ] {
            let site = Site {
                pages,
                asked: AtomicUsize::new(0),
            };
            let got = reviews(1, 2, 50, &site).await.unwrap();
            assert_eq!((got.0.len(), got.1), (found, more), "{pages:?}");
            assert_eq!(site.asked.load(Relaxed), asked, "{pages:?}");
        }
    }

    #[test]
    fn the_address_asks_for_an_order() {
        let order =
            |q: &str| order(&Url::parse(&format!("https://google.com/maps?cid=1{q}")).unwrap());
        assert_eq!(["", "&sort=lowest", "&sort=highest"].map(order), [2, 4, 3]);
    }
}
