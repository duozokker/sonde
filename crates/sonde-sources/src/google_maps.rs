//! Google Maps places and their reviews without a browser. Places ported from
//! gosom/google-maps-scraper (MIT), reviews from YasogaN/google-maps-review-scraper (MIT).

use crate::embedded::{headline, prose, unix, upstream};
use crate::web;
use base64::{Engine as _, prelude::BASE64_URL_SAFE_NO_PAD};
use futures_util::future::join_all;
use serde_json::{Value, json};
use sonde_proto::{
    ChallengeVerdict, ErrorCode, FetchRequest, FetchResponse, Fetcher, HeaderList, Record,
    SearchRequest, SearchTopic, SondeError, SondeResult, Source, Url, async_trait,
};
use std::{
    cmp::Reverse,
    collections::HashSet,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::time::{Instant, timeout_at};

const PER_PAGE: usize = 20;
/// Google takes four seconds for each answer, however long the list is, and stops at this.
const REVIEWS: usize = 60;
const REVIEW_PAGES: usize = 4;
/// More pages of the newest, read at once when too few of the first have the stars asked for.
const STRETCHES: i64 = 4;
/// Antarctica. Google leaves out the country of an address and of a phone number where it is the
/// reader's own, which is otherwise the country of the server.
const NOWHERE: &str = "aq";
const NEWEST: u8 = 2;
const HIGHEST: u8 = 3;
const LOWEST: u8 = 4;
/// Between the keys of the first and the second, and of the second and the third, of the five
/// ratings in an order by rating.
const SECOND: u64 = 0x3fbf_a9a0_0000_0000;
const THIRD: u64 = 0x3fbf_af80_0000_0000;

/// Less than a source may take, so that a page that hangs does not cost those already there.
const PATIENCE: Duration = Duration::from_secs(19);

pub(crate) struct GoogleMaps;

/// Fails what is not there in time.
struct Hurried<'a>(&'a dyn Fetcher, Instant);

impl<'a> Hurried<'a> {
    fn new(http: &'a dyn Fetcher) -> Self {
        Self(http, Instant::now() + PATIENCE)
    }
}

#[async_trait]
impl Fetcher for Hurried<'_> {
    async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
        let late = |_| SondeError::timeout("Google Maps", PATIENCE.as_millis() as u64);
        timeout_at(self.1, self.0.fetch(req)).await.map_err(late)?
    }
    fn classify(&self, status: u16, headers: &HeaderList, body: &[u8]) -> ChallengeVerdict {
        self.0.classify(status, headers, body)
    }
    fn has_fallback_proxy(&self) -> bool {
        self.0.has_fallback_proxy()
    }
}

/// Width in metres, longitude and latitude of what the map shows.
type View = [f64; 3];
/// The town in the query decides.
const WORLD: View = [30_000_000.0, 0.0, 0.0];

fn search_url(query: &str, [width, lon, lat]: View, offset: usize, lang: &str) -> SondeResult<Url> {
    let view = format!(
        "!4m12!1m3!1d{width}!2d{lon}!3d{lat}!2m3!1f0!2f0!3f0!3m2!1i600!2i800!4f13.1!7i{PER_PAGE}\
         !8i{offset}!10b1!12m22!1m3!18b1!30b1!34e1!2m3!5m1!6e2!20e3!4b0!10b1!12b1!13b1!16b1!17m1\
         !3e1!20m3!5e2!6b1!14b1!46m1!1b0!96b1!19m4!2m3!1i360!2i120!4i8"
    );
    let query = [
        ("tbm", "map"),
        ("authuser", "0"),
        ("hl", lang),
        ("gl", NOWHERE),
        ("q", query),
        ("pb", &view),
    ];
    web::with_query("https://www.google.com/search", &query)
}

fn place_url(id: u64, lang: &str) -> SondeResult<Url> {
    let view = format!("!1m7!1s0x0:{id:#x}!3m4!1m3!1d1000!2d0!3d0!4m0");
    let query = [
        ("authuser", "0"),
        ("hl", lang),
        ("gl", NOWHERE),
        ("pb", &view),
    ];
    web::with_query("https://www.google.com/maps/preview/place", &query)
}

/// Google's JSON. The first line keeps other sites from loading it as a script.
async fn ask(http: &dyn Fetcher, url: Url) -> SondeResult<Value> {
    let got = web::page(http, url).await.map_err(|mut e| {
        // No page at this address says nothing about the place.
        if e.code == ErrorCode::NotFound {
            e.code = ErrorCode::UpstreamFailed;
        }
        e
    })?;
    let body = String::from_utf8_lossy(&got.body);
    let json = body.split_once('\n').map_or("", |(_, json)| json);
    Ok(unpacked(web::parse(json.as_bytes())?))
}

/// Google moves the rare fields at the end of a list into an object, by their number from 1.
fn unpacked(value: Value) -> Value {
    let Value::Array(mut list) = value else {
        return value;
    };
    if let Some(Value::Object(rare)) = list.pop_if(|last| last.is_object()) {
        for (number, value) in rare {
            let at = number.parse().ok().and_then(|n: usize| n.checked_sub(1));
            let Some(at) = at.filter(|at| *at < 1_000) else {
                continue;
            };
            if list.len() <= at {
                list.resize(at + 1, Value::Null);
            }
            list[at] = value;
        }
    }
    list.into_iter().map(unpacked).collect()
}

/// The language of the signs in the street, where that is not written in Latin letters.
fn script(country: &str) -> Option<&'static str> {
    Some(match country {
        "JP" => "ja",
        "KR" => "ko",
        "CN" => "zh-CN",
        "TW" => "zh-TW",
        "HK" | "MO" => "zh-HK",
        "TH" => "th",
        "GR" | "CY" => "el",
        "BG" => "bg",
        "RU" | "BY" | "KZ" | "KG" => "ru",
        "UA" => "uk",
        "RS" => "sr",
        "MK" => "mk",
        "GE" => "ka",
        "AM" => "hy",
        "IL" => "iw",
        "IR" => "fa",
        "AE" | "BH" | "DZ" | "EG" | "IQ" | "JO" | "KW" | "LB" | "LY" | "MA" | "OM" | "PS"
        | "QA" | "SA" | "SD" | "SY" | "TN" | "YE" => "ar",
        _ => return None,
    })
}

fn place(b: &Value) -> Option<Record> {
    let at = |pointer: &str| b.pointer(pointer).cloned().unwrap_or_default();
    let title = b.get(11)?.as_str()?;
    let lines = b[2].as_array().into_iter().flatten();
    let lines: Vec<_> = lines.filter_map(Value::as_str).collect();
    let address = match web::text(b, "/39") {
        "" => lines.join(", "),
        address => address.to_owned(),
    };
    let kinds = b[13].as_array().into_iter().flatten();
    let kinds: Vec<_> = kinds.filter_map(Value::as_str).collect();
    // `0x<area>:0x<place>`; the public link wants the second half as a decimal number.
    let id = web::text(b, "/10").split_once(":0x")?.1;
    let id = u64::from_str_radix(id, 16).ok()?;
    // The next seven days, from today.
    let mut days: Vec<_> = b
        .pointer("/203/0")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .collect();
    days.sort_by_key(|day| day[1].as_u64());
    let slots = |day: &Value| {
        let slots = day.get(3)?.as_array()?.iter();
        let slots: Vec<_> = slots.map(|s| web::text(s, "/0")).collect();
        Some(slots.join(", ").replace('\u{202f}', " "))
    };
    let hours = days
        .iter()
        .filter_map(|day| Some(format!("{} {}", web::text(day, "/0"), slots(day)?)));
    // Holidays among them. Some places have said what is true then, of others Google does not know.
    let special = days.iter().filter_map(|day| {
        let [year, month, date] = [0, 1, 2].map(|i| day[2][i].as_u64());
        Some(json!({
            "date": format!("{}-{:02}-{:02}", year?, month?, date?),
            "name": day.pointer("/6/1")?.as_str()?,
            "hours": slots(day)?,
            "confirmed": day[6][2] == 1,
        }))
    });
    let closed = match (web::text(b, "/88/0"), b.pointer("/160/0")) {
        ("CLOSED", _) => "permanently",
        (_, Some(flag)) if flag == 1 => "temporarily",
        _ => "",
    };
    Some(Record {
        topic: SearchTopic::Place,
        title: title.into(),
        url: link(id),
        text: web::text(b, "/32/1/1").into(),
        published_date: None,
        fields: web::fields([
            ("place_id", at("/78")),
            ("address", address.into()),
            ("postal_code", at("/183/1/4")),
            ("city", at("/183/1/3")),
            ("country", at("/183/1/6")),
            ("local_name", at("/101")),
            ("phone", at("/178/0/0")),
            ("website", at("/7/0")),
            ("lat", at("/9/2")),
            ("lon", at("/9/3")),
            ("rating", at("/4/7")),
            ("reviews", at("/4/8")),
            ("category", kinds.join(", ").into()),
            ("closed", closed.into()),
            ("hours", json!(hours.collect::<Vec<_>>())),
            ("special_hours", json!(special.collect::<Vec<_>>())),
        ]),
        ..Record::default()
    })
}

/// Name and address as people there write them, from the same place in their language.
fn localise(place: &mut Record, local: &Record) {
    place
        .fields
        .insert("local_name".into(), local.title.clone().into());
    if let Some(address) = local.fields.get("address") {
        place.fields.insert("local_address".into(), address.clone());
    }
}

/// What Google found, and what it made of the question.
#[derive(Default)]
struct Answer {
    places: Vec<Record>,
    view: Option<View>,
    /// Words that no result has.
    ignored: Vec<String>,
    /// The words as asked and as Google read them.
    corrected: Option<(String, String)>,
    /// A page that did not come.
    gap: Option<SondeError>,
}

impl Answer {
    /// Google rather answers another question than none: it drops the words that no place has,
    /// corrects a spelling, and without a town looks around the reader.
    fn is_about(&self, query: &str, has_town: bool) -> bool {
        let far = |(asked, read): &(String, String)| {
            5 * distance(asked, read) > 2 * asked.chars().count()
        };
        if !self.ignored.is_empty() || self.corrected.as_ref().is_some_and(far) {
            return false;
        }
        // One place alone is the one that was named, and a corrected word is in no result.
        if has_town || self.places.len() < 2 || self.corrected.is_some() {
            return true;
        }
        let known = |field: &str| {
            let said = |p: &Record| match field {
                "title" => p.title.to_lowercase(),
                _ => web::text(&json!(p.fields), &format!("/{field}")).to_lowercase(),
            };
            self.places.iter().map(said).collect::<Vec<_>>().join(" ")
        };
        let addresses = known("address");
        let all = [
            known("title"),
            known("local_name"),
            known("category"),
            addresses.clone(),
        ]
        .join(" ");
        let words = web::words(query);
        // Beginnings, since hotels is listed as hotel.
        let start = |w: &String| w.chars().take(5).collect::<String>();
        let strange = words.iter().filter(|w| !all.contains(&start(w))).count();
        strange * 2 <= words.len() || words.iter().any(|w| addresses.contains(&start(w)))
    }
}

/// Whether Google took the name of the town for another one than when asked for the town alone.
fn is_misread(town: &str, known: &Record, corrected: Option<&(String, String)>) -> bool {
    let Some((asked, read)) = corrected else {
        return false;
    };
    let is_in = |text: &str, part: &str| text.to_lowercase().contains(&part.to_lowercase());
    let field = |name| known.fields.get(name).and_then(Value::as_str);
    let named = [Some(&*known.title), field("local_name"), field("address")];
    is_in(town, asked)
        && !named.into_iter().flatten().any(|name| is_in(name, read))
        && 3 * distance(asked, read) > asked.chars().count()
}

/// How many letters to change, add or leave out to get from one to the other.
fn distance(a: &str, b: &str) -> usize {
    let [a, b] = [a, b].map(str::to_lowercase);
    let mut row: Vec<usize> = (0..=b.chars().count()).collect();
    for (i, x) in a.chars().enumerate() {
        let mut corner = std::mem::replace(&mut row[0], i + 1);
        for (j, y) in b.chars().enumerate() {
            let change = corner + usize::from(x != y);
            corner = row[j + 1];
            row[j + 1] = change.min(row[j] + 1).min(corner + 1);
        }
    }
    row[row.len() - 1]
}

/// In metres.
fn from_centre(place: &Record, [_, lon, lat]: View) -> Option<f64> {
    let at = |field: &str| place.fields.get(field).and_then(Value::as_f64);
    let east = (at("lon")? - lon + 540.0).rem_euclid(360.0) - 180.0;
    Some(111_200.0 * (at("lat")? - lat).hypot(east * lat.to_radians().cos()))
}

/// Whether the place lies in what the map shows, or just beside it.
fn is_within(place: &Record, view: View) -> bool {
    from_centre(place, view).is_none_or(|metres| metres <= view[0].max(50_000.0))
}

fn answer(answer: &Value) -> SondeResult<Answer> {
    let list = answer.pointer("/0/1").and_then(Value::as_array);
    let list = list.ok_or_else(|| upstream("the answer holds no list of places"))?;
    let places = list.iter().filter_map(|entry| place(entry.get(14)?));
    let head = list.first().unwrap_or(&Value::Null);
    let ignored = head.pointer("/24/0").and_then(Value::as_array);
    let ignored = ignored.into_iter().flatten();
    let view = answer.pointer("/1/0");
    let view = view.and_then(|v| Some([v[0].as_f64()?, v[1].as_f64()?, v[2].as_f64()?]));
    // Only the words that it changed are marked.
    let changed = |html: &str| {
        let words = html.split("<i>").skip(1);
        let words = words.map(|w| w.split("</i>").next().unwrap_or_default());
        words.collect::<Vec<_>>().join(" ")
    };
    let [asked, read] = ["/13/0", "/13/1"].map(|side| changed(web::text(head, side)));
    Ok(Answer {
        places: places.collect(),
        view,
        ignored: ignored.map(|w| web::text(w, "/0").to_owned()).collect(),
        corrected: (!asked.is_empty()).then_some((asked, read)),
        gap: None,
    })
}

/// The places on the first pages of a search, each once.
async fn search(
    query: &str,
    view: View,
    wanted: usize,
    lang: &str,
    http: &dyn Fetcher,
) -> SondeResult<Answer> {
    // Some entries are no places.
    let pages = (wanted + wanted / 4).div_ceil(PER_PAGE).clamp(1, 6);
    let page = |i| async move {
        let url = search_url(query, view, i * PER_PAGE, lang)?;
        answer(&ask(http, url).await?)
    };
    let mut pages = join_all((0..pages).map(page)).await.into_iter();
    let mut found = pages.next().unwrap_or_else(|| Ok(Answer::default()))?;
    // Up to the first page that fails: what comes after it would hide that better ones are missing.
    for page in pages {
        match page {
            Ok(page) => found.places.extend(page.places),
            Err(gap) => {
                found.gap = Some(gap);
                break;
            }
        }
    }
    let mut seen = HashSet::new();
    found.places.retain(|p| seen.insert(p.url.clone()));
    Ok(found)
}

/// The places for a query, in a town or in what the map of a link shows.
async fn look(
    query: &str,
    town: Option<&str>,
    shown: Option<View>,
    count: usize,
    http: &dyn Fetcher,
) -> SondeResult<Vec<Record>> {
    // Where the map goes for the town. Without that Google may prefer a firm that has the
    // town in its name, anywhere.
    let known = match town {
        Some(town) => {
            let known = search(town, WORLD, 1, "en", http).await?;
            // Google finds something for every description of a region that exists.
            if known.places.is_empty() {
                return Ok(Vec::new());
            }
            let sure = known.places.len() == 1 && known.is_about(town, true);
            let view = known.view.filter(|_| sure);
            view.zip(known.places.into_iter().next())
        }
        None => None,
    };
    let view = known.as_ref().map(|(view, _)| *view).or(shown);
    let map = view.unwrap_or(WORLD);
    let whole = town.map_or(query.to_owned(), |town| format!("{query} in {town}"));
    let found = search(&whole, map, count, "en", http).await?;
    let misread = town
        .zip(known.as_ref())
        .is_some_and(|(town, (_, known))| is_misread(town, known, found.corrected.as_ref()));
    if misread || !found.is_about(query, town.is_some() || shown.is_some()) {
        return found.gap.map_or(Ok(Vec::new()), Err);
    }
    let mut places = found.places;
    let any = !places.is_empty();
    let mut gap = found.gap;
    if view.is_some() {
        places.retain(|p| is_within(p, map));
    }
    // Namesakes of the town took part of the list, or Google has no more like that.
    if let Some((_, known)) = known.filter(|_| any && places.len() < count) {
        // The map of a country shows its neighbours too.
        let abroad = |p: &Record| {
            let [here, there] = [&known, p].map(|p| p.fields.get("country"));
            here.is_some() && there.is_some() && here != there
        };
        match search(query, map, count, "en", http).await {
            Ok(more) => {
                gap = gap.or(more.gap);
                for place in more.places {
                    let new = places.iter().all(|p| p.url != place.url);
                    if new && is_within(&place, map) && !abroad(&place) {
                        places.push(place);
                    }
                }
            }
            Err(e) => gap = Some(e),
        }
    }
    // A street of that name, where there are shops too.
    let is_shop = |p: &Record| p.fields.contains_key("category");
    if places.iter().any(is_shop) {
        places.retain(is_shop);
    }
    match (places.first_mut(), gap) {
        (None, Some(gap)) => return Err(gap),
        (Some(first), Some(_)) => first.cut = true,
        _ => {}
    }
    let country = places.first().and_then(|p| p.fields.get("country"));
    if let Some(lang) = country.and_then(|c| script(c.as_str()?)) {
        let local = search(&whole, map, count, lang, http).await;
        for local in local.unwrap_or_default().places {
            if let Some(place) = places.iter_mut().find(|p| p.url == local.url) {
                localise(place, &local);
            }
        }
    }
    Ok(places)
}

/// Every word and number, however short.
fn parts(text: &str) -> Vec<String> {
    let text = text.to_lowercase().replace('ß', "ss");
    let parts = text.split(|c: char| !c.is_alphanumeric());
    let parts = parts.filter(|w| !w.is_empty());
    parts.map(str::to_owned).collect()
}

/// A link with the name of a place, after which some have its address.
struct Label(Vec<Vec<String>>);

impl Label {
    fn new(label: &str) -> Self {
        Self(label.split(',').map(parts).collect())
    }

    /// Whether the place goes by this name. The address may follow without a comma.
    fn names(&self, p: &Record) -> bool {
        let local = p.fields.get("local_name").and_then(Value::as_str);
        let names = [parts(&p.title), parts(local.unwrap_or_default())];
        let holds = |all: &[String], some: &[String]| some.iter().all(|w| all.contains(w));
        holds(&names.concat(), &self.0[0])
            || names.iter().any(|n| !n.is_empty() && holds(&self.0[0], n))
    }

    /// Whether what is left after the name is the place's address: street and house number, and
    /// every other number. Towns and countries may be written in another language.
    fn leads_to(&self, p: &Record) -> bool {
        let field = |name| p.fields.get(name).and_then(Value::as_str);
        let [local, address, there] = ["local_name", "address", "local_address"].map(field);
        let known = [address, there].map(|a| parts(a.unwrap_or_default()));
        let known = known.concat();
        let is_number = |w: &str| w.contains(|c: char| c.is_numeric());
        // "St" and "Street", "Hauptstr" and "Hauptstrasse".
        let short = |a: &str, b: &str| a.chars().count() > 1 && b.starts_with(a);
        let is_known = |w: &String| {
            let same = |k: &String| k == w || !is_number(w) && (short(k, w) || short(w, k));
            known.iter().any(same)
        };
        let mut left = self.0.clone();
        if self.names(p) {
            let own: HashSet<_> = [Some(&*p.title), local]
                .into_iter()
                .flatten()
                .flat_map(parts)
                .collect();
            for word in own {
                // Once: "7-Eleven, 7 Main St".
                for part in &mut left {
                    if let Some(at) = part.iter().position(|w| *w == word) {
                        part.remove(at);
                        break;
                    }
                }
            }
        } else {
            // The name in another language.
            left.remove(0);
            return left.concat().iter().all(|w| !is_number(w) || is_known(w));
        }
        left.retain(|part| !part.is_empty());
        let street = left
            .first()
            .is_none_or(|street| street.iter().all(is_known));
        street && left.concat().iter().all(|w| !is_number(w) || is_known(w))
    }
}

/// The one place that a link means which has only its name, and perhaps its address and the map
/// around it. Rather none than another branch of the same chain.
fn meant(label: &str, view: Option<View>, mut found: Vec<Record>) -> SondeResult<Record> {
    let label = Label::new(label);
    let cut = found.iter().any(|p| p.cut);
    // Neighbours with other names are on the map too. One place alone, or the first where
    // there is no map, may be written in another language than the link.
    let named = match view {
        Some(_) => found.len() > 1,
        None => found.first().is_some_and(|p| label.names(p)),
    };
    if named {
        found.retain(|p| label.names(p) && label.leads_to(p));
    } else if found.first().is_some_and(|p| !label.leads_to(p)) {
        found.clear();
    }
    if let Some(view) = view {
        let far = |p: &Record| from_centre(p, view).unwrap_or(f64::MAX);
        found.retain(|p| far(p) <= view[0].max(1_000.0));
        found.sort_by(|a, b| far(a).total_cmp(&far(b)));
    } else if found.iter().skip(1).any(|p| p.title == found[0].title) {
        found.clear();
    }
    let none = || {
        SondeError::invalid("the link does not say which place it means")
            .with_fix("Use the link from the share button, or search for the name and the town.")
    };
    let place = found.into_iter().next().ok_or_else(none)?;
    Ok(Record { cut, ..place })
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
        let town = req.location.as_deref().map(str::trim);
        let town = town.filter(|t| !t.is_empty());
        let http = &Hurried::new(http);
        look(req.query.trim(), town, None, req.max_results, http).await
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
        let http = &Hurried::new(http);
        let landed = if is_shared(url) {
            http.fetch(FetchRequest::new(url.clone())).await?.final_url
        } else {
            url.clone()
        };
        let wanted = limit.unwrap_or(0);
        if let Some(id) = number(&landed) {
            let (place, list) = tokio::join!(numbered(id, http), reviews(id, url, wanted, http));
            return Ok(with_reviews(place?, list));
        }
        let query = shown(&landed).ok_or_else(|| SondeError::invalid("the link names no place"))?;
        let view = centre(&landed);
        let found = look(&query, None, view, PER_PAGE, http).await?;
        if landed.path().starts_with("/maps/place") {
            let place = meant(&query, view, found)?;
            let id = Url::parse(&place.url).ok().and_then(|u| number(&u));
            let list = reviews(id.unwrap_or_default(), url, wanted, http).await;
            return Ok(with_reviews(place, list));
        }
        Ok(found)
    }
}

/// The place with this number.
async fn numbered(id: u64, http: &dyn Fetcher) -> SondeResult<Record> {
    let answer = ask(http, place_url(id, "en")?).await?;
    let Some(mut found) = place(&answer[6]) else {
        // For a number that no place has, Google fills in everything but the place.
        return Err(match answer[6][11] {
            Value::Null if answer[6].is_array() => SondeError::new(
                ErrorCode::NotFound,
                "Google Maps has no place with this number",
            ),
            _ => upstream("the answer holds no place"),
        });
    };
    if let Some(lang) = found
        .fields
        .get("country")
        .and_then(|c| script(c.as_str()?))
    {
        let local = ask(http, place_url(id, lang)?).await;
        if let Some(local) = local.ok().and_then(|local| place(&local[6])) {
            localise(&mut found, &local);
        }
    }
    Ok(found)
}

/// The public link to a place.
fn link(id: u64) -> String {
    format!("https://www.google.com/maps?cid={id}")
}

fn with_reviews(mut place: Record, list: SondeResult<Reviews>) -> Vec<Record> {
    let list = list.unwrap_or_else(|e| {
        tracing::debug!(code = %e.code, "no reviews");
        web::lacks(&mut place, &["reviews"]);
        Reviews::default()
    });
    if let Some(read) = list.read {
        place.fields.insert("reviews_read".into(), read.into());
    }
    if let Some(since) = list.since {
        place.fields.insert("reviews_since".into(), since.into());
    }
    if list.unread {
        web::lacks(&mut place, &["some reviews"]);
    }
    place.cut |= list.more;
    [place].into_iter().chain(list.found).collect()
}

/// `sort=lowest`, `highest` or `relevant` in the address of the place; newest first without.
fn order(url: &Url) -> u8 {
    let sort = url.query_pairs().find(|(k, _)| k == "sort");
    match sort.as_ref().map(|(_, v)| &**v) {
        Some("relevant") => 1,
        Some("highest") => HIGHEST,
        Some("lowest") => LOWEST,
        _ => NEWEST,
    }
}

/// `stars=3` in the address of the place.
fn stars(url: &Url) -> Option<u64> {
    let stars = url.query_pairs().find(|(k, _)| k == "stars")?.1;
    stars.parse().ok().filter(|stars| (1..=5).contains(stars))
}

#[derive(Default)]
struct Reviews {
    found: Vec<Record>,
    /// Whether Google has more of what was asked for.
    more: bool,
    /// Whether Google listed one that is in a form we do not know.
    unread: bool,
    /// How many were looked through for the stars asked for.
    read: Option<usize>,
    /// From then on none with these stars is missing. Older ones may be. `None` when none is.
    since: Option<String>,
}

async fn reviews(place: u64, url: &Url, wanted: usize, http: &dyn Fetcher) -> SondeResult<Reviews> {
    match stars(url) {
        _ if wanted == 0 => Ok(Reviews::default()),
        Some(stars) => rated(place, order(url), stars, wanted, http).await,
        None => listed(place, order(url), wanted, http).await,
    }
}

/// One review, with what Google sorts by.
struct Review {
    id: String,
    stars: u64,
    millis: i64,
    record: Record,
}

#[derive(Default)]
struct Page {
    list: Vec<Review>,
    unread: bool,
    /// The mark of the next page.
    next: Option<String>,
}

/// A part of the list below a place on Google's search page.
async fn page(
    place: u64,
    order: u8,
    count: usize,
    from: Option<&str>,
    http: &dyn Fetcher,
) -> SondeResult<Page> {
    let mut wish = vec![Value::Null; 20];
    wish[1] = order.into();
    wish[9] = count.into();
    wish[11] = json!([format!("0x0:{place:#x}")]);
    wish[19] = from.into();
    let mut outer = vec![Value::Null; 9];
    outer.push(wish.into());
    let wish = json!([null, outer]).to_string();
    let query = [("msc", "gwsrpc"), ("hl", "en"), ("reqpld", &wish)];
    let url = web::with_query(
        "https://www.google.com/httpservice/web/PrivateLocalSearchUiDataService/GetLocalBoqProxy",
        &query,
    )?;
    let load = || async { review_list(&ask(http, url.clone()).await?, place) };
    // Google drops one now and then.
    match load().await {
        Err(_) => load().await,
        got => got,
    }
}

/// The reviews in this order, page by page.
async fn listed(place: u64, order: u8, wanted: usize, http: &dyn Fetcher) -> SondeResult<Reviews> {
    let mut found: Vec<Record> = Vec::new();
    let (mut seen, mut marks) = (HashSet::new(), HashSet::new());
    let mut next: Option<String> = None;
    let mut unread = false;
    let so_far = |found, more, unread| Reviews {
        found,
        more,
        unread,
        ..Reviews::default()
    };
    for _ in 0..REVIEW_PAGES {
        if found.len() >= wanted {
            return Ok(so_far(found, false, unread));
        }
        let got = page(place, order, REVIEWS, next.as_deref(), http).await;
        let got = match got {
            // What is there already counts more than a page that fails.
            Err(_) if !found.is_empty() => return Ok(so_far(found, true, unread)),
            got => got?,
        };
        unread |= got.unread;
        let new = got.list.into_iter();
        let new = new.filter(|r| r.id.is_empty() || seen.insert(r.id.clone()));
        found.extend(new.map(|r| r.record));
        // Without a mark Google starts again at the first review.
        let Some(more) = got.next else {
            return Ok(so_far(found, false, unread));
        };
        // One that was there already leads in a circle, not to the end.
        if !marks.insert(more.clone()) {
            return Ok(so_far(found, true, unread));
        }
        next = Some(more);
    }
    Ok(so_far(found, true, unread))
}

/// Reviews with these stars, the newest of those looked through first. Google sorts by stars but
/// does not filter, so the list by rating is entered where they begin.
async fn rated(
    place: u64,
    order: u8,
    stars: u64,
    wanted: usize,
    http: &dyn Fetcher,
) -> SondeResult<Reviews> {
    let (end, start) = match stars {
        1 => (LOWEST, None),
        2 => (LOWEST, Some(SECOND)),
        3 => (LOWEST, Some(THIRD)),
        4 => (HIGHEST, Some(SECOND)),
        _ => (HIGHEST, None),
    };
    let start = start.map(mark);
    let ranked = page(place, end, REVIEWS, start.as_deref(), http);
    let newest = async {
        match order {
            NEWEST => page(place, NEWEST, REVIEWS, None, http).await,
            _ => Ok(Page::default()),
        }
    };
    let (ranked, newest) = tokio::join!(ranked, newest);
    // One of the two is still worth having.
    let (ranked, mut newest, lost) = match (ranked, newest) {
        (Ok(ranked), Ok(newest)) => (ranked, newest, None),
        (Ok(ranked), Err(e)) => (ranked, Page::default(), Some(e)),
        (Err(e), Ok(newest)) => (Page::default(), newest, Some(e)),
        (Err(e), Err(_)) => return Err(e),
    };
    let fit = |r: &&Review| r.stars == stars;
    // It holds them all when it goes on to other stars, and none of the newest is missing.
    let past = |r: &Review| r.stars != stars && (r.stars > stars) == (end == LOWEST);
    let known: HashSet<_> = ranked.list.iter().map(|r| r.id.clone()).collect();
    let mut all = lost.is_none()
        && (ranked.next.is_none() || ranked.list.last().is_some_and(past))
        && newest
            .list
            .iter()
            .filter(fit)
            .all(|r| known.contains(&r.id));
    if order == NEWEST && !all {
        all = newest.next.is_none() && !newest.list.is_empty();
        if !all && newest.list.iter().filter(fit).count() < wanted {
            all = older(place, &mut newest, http).await;
        }
    }
    // Without the newest, nothing is known about the time before now.
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    let now = now.map_or(0, |now| now.as_millis() as i64);
    let since = newest.list.iter().map(|r| r.millis).min().unwrap_or(now);
    let unread = newest.unread || ranked.unread;
    let mut found = newest.list;
    found.extend(ranked.list);
    let mut seen = HashSet::new();
    found.retain(|r| r.id.is_empty() || seen.insert(r.id.clone()));
    let read = found.len();
    found.retain(|r| r.stars == stars);
    // None among those that came does not mean that there is none.
    if let Some(lost) = lost.filter(|_| found.is_empty() && !all) {
        return Err(lost);
    }
    found.sort_by_key(|r| Reverse(r.millis));
    Ok(Reviews {
        more: !all || found.len() > wanted,
        unread,
        found: found.into_iter().map(|r| r.record).collect(),
        read: Some(read),
        since: (!all).then(|| unix(&json!(since / 1000))).flatten(),
    })
}

/// Reads on from the newest reviews, several pages at once, and says whether that was the end.
/// Each starts a little before the one above should end, going by the time the first took.
async fn older(place: u64, recent: &mut Page, http: &dyn Fetcher) -> bool {
    let (Some(first), Some(last)) = (recent.list.first(), recent.list.last()) else {
        return false;
    };
    let mut reached = last.millis;
    let step = (first.millis - last.millis) * 7 / 10;
    let starts = (0..STRETCHES).map(|i| reached - i * step);
    let pages = starts.map(|start| async move {
        let from = mark(key(start));
        (start, page(place, NEWEST, REVIEWS, Some(&from), http).await)
    });
    for (start, page) in join_all(pages).await {
        // A gap, or not the part asked for: what lies beyond is not the next.
        let Ok(page) = page else { return false };
        let fits = page.list.first().is_none_or(|r| r.millis <= start);
        if start < reached || !fits {
            return false;
        }
        reached = page.list.last().map_or(reached, |r| r.millis.min(reached));
        recent.unread |= page.unread;
        recent.list.extend(page.list);
        if page.next.is_none() {
            return true;
        }
    }
    false
}

/// The key of a time in the list of the newest, which counts backwards.
fn key(millis: i64) -> u64 {
    (0x3_fbd8 << 44) | ((!millis.cast_unsigned() & 0xff_ffff_ffff) << 4) | 0xf
}

/// The mark of the page that starts at this key: a message with the key and an empty id.
fn mark(key: u64) -> String {
    let mut start = vec![10, 10, 0];
    start.extend(key.to_be_bytes());
    start.extend([0xff, 18, 16]);
    start.extend([0; 16]);
    let mut mark = vec![10, start.len() as u8 + 4, 8, 1, 18, start.len() as u8];
    mark.extend(start);
    mark.extend([24, 0, 34, 0]);
    BASE64_URL_SAFE_NO_PAD.encode(mark)
}

/// The reviews in one answer.
fn review_list(answer: &Value, place: u64) -> SondeResult<Page> {
    // A place without reviews has the list too, with nothing in it.
    let list = answer.pointer("/1/10").filter(|l| l.is_array());
    let list = list.ok_or_else(|| upstream("the answer holds no list of reviews"))?;
    if !(list[2].is_null() || list[2].is_array()) {
        return Err(upstream("the reviews are in a form we do not know"));
    }
    let found: Vec<_> = list[2].as_array().into_iter().flatten().collect();
    let read: Vec<_> = found.iter().filter_map(|r| review(r, place)).collect();
    // Empty after the last one.
    let next = Some(web::text(list, "/6")).filter(|m| !m.is_empty());
    Ok(Page {
        unread: read.len() < found.len(),
        list: read,
        next: next.map(str::to_owned),
    })
}

fn review(r: &Value, place: u64) -> Option<Review> {
    let stars = r[1].as_u64()?;
    let millis: i64 = web::text(r, "/2/2").parse().ok()?;
    // Null where nobody wrote anything. Words in another form would be lost without a word.
    let known = |words: &Value| words.is_null() || words.is_string();
    if !known(&r[27]) || !known(&r[4][2]) {
        return None;
    }
    let text = prose(web::text(r, "/27"));
    let shown = r[14].as_array().into_iter().flatten();
    let images: Vec<_> = shown
        .clone()
        .map(|i| web::text(i, "/0"))
        .filter(|url| !url.is_empty())
        .map(|url| json!({"type": "image", "url": url}))
        .collect();
    let unread = images.len() < shown.count();
    let mut record = Record {
        topic: SearchTopic::Post,
        title: match headline(&text) {
            line if line.is_empty() => format!("{stars} of 5 stars"),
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
            ("rating", stars.into()),
            ("owner_reply", prose(web::text(r, "/4/2")).into()),
            ("lang", r[26].clone()),
            ("media", images.into()),
        ]),
        ..Record::default()
    };
    if unread {
        web::lacks(&mut record, &["media"]);
    }
    Some(Review {
        id: web::text(r, "/5").to_owned(),
        stars,
        millis,
        record,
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

/// What the map of a link shows: `@47.61,-122.34,17z`, or a height in metres instead of the zoom.
fn centre(url: &Url) -> Option<View> {
    let part = url.path_segments()?.find_map(|p| p.strip_prefix('@'))?;
    let mut parts = part.split(',');
    let mut next = || parts.next()?.parse::<f64>().ok();
    let (lat, lon) = (next()?, next()?);
    if !(-85.0..=85.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
        return None;
    }
    let size = |unit| part.rsplit(',').next()?.strip_suffix(unit)?.parse().ok();
    // The whole world is 256 pixels wide at zoom 0, and a window has about a thousand.
    let zoomed = |zoom: f64| 160_000_000.0 * lat.to_radians().cos() / zoom.exp2();
    let width = size('z').map(zoomed).or_else(|| size('m'));
    Some([width.unwrap_or(2_000.0).clamp(100.0, WORLD[0]), lon, lat])
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::sync::Mutex;

    #[test]
    fn a_place_with_everything_and_one_without() {
        let body = include_str!("../fixtures/google_maps.txt");
        let json = body.split_once('\n').unwrap().1;
        let found = answer(&unpacked(web::parse(json.as_bytes()).unwrap()));
        let found = found.unwrap().places;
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
        full[27] = json!("Gute Lage ~<br>und ruhig, 50 $");
        let mut bare = full.clone();
        (bare[1], bare[27]) = (json!(1), json!(""));
        let mut strange = full.clone();
        strange[27] = json!(["words", "in another form"]);
        let mut unseen = full.clone();
        unseen[14] = json!([["https://images.example/1"], [""]]);
        let unseen = review(&json!(unseen), 255).unwrap().record;
        assert_eq!(unseen.fields["missing"], json!(["media"]));
        let mut answered = full.clone();
        answered[4] = json!([null, null, ["an", "answer"]]);
        assert!(review(&json!(answered), 255).is_none());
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
                [null, null, [full, bare, strange], 0, 0, 0, "next"]
            ]
        ]);
        let got = review_list(&list, 255).unwrap();
        assert_eq!((got.list.len(), got.next.as_deref()), (2, Some("next")));
        assert!(got.unread, "the third is in no form we know");
        assert_eq!(got.list[0].id, "Ci9");
        let got: Vec<_> = got.list.into_iter().map(|r| r.record).collect();
        assert_eq!(got[0].text, "Gute Lage ~\nund ruhig, 50 $");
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
        let holds =
            |list: Value| review_list(&json!([[], [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, list]]), 1);
        let none = holds(json!([null, null, null, null, null, null, ""])).unwrap();
        assert!(none.list.is_empty() && none.next.is_none() && !none.unread);
        assert!(holds(Value::Null).is_err());
        assert!(holds(json!([null, null, { "a": 1 }])).is_err());
        assert!(review_list(&json!([null, []]), 1).is_err());
        assert!(review_list(&json!({"error": {"code": 500}}), 1).is_err());
    }

    /// Answers with what the function makes of the address, or not at all. "hangs" never comes.
    struct Site<F>(F, Mutex<Vec<String>>);

    impl<F: Fn(&str) -> Option<Value> + Send + Sync> Site<F> {
        fn new(answers: F) -> Self {
            Self(answers, Mutex::default())
        }
        fn asked(&self) -> usize {
            self.1.lock().unwrap().len()
        }
    }

    #[async_trait]
    impl<F: Fn(&str) -> Option<Value> + Send + Sync> Fetcher for Site<F> {
        async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
            let pairs = req.url.query_pairs();
            let asked = pairs.map(|(k, v)| format!("{k}={v}\n")).collect::<String>();
            self.1.lock().unwrap().push(asked.clone());
            let answer = (self.0)(&asked);
            if answer.as_ref().is_some_and(|a| a == "hangs") {
                std::future::pending::<()>().await;
            }
            Ok(FetchResponse {
                final_url: req.url,
                status: if answer.is_some() { 200 } else { 404 },
                headers: HeaderList::default(),
                body: format!(")]}}'\n{}", answer.unwrap_or_default()).into(),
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

    /// A page of reviews: the id, the stars and the time of each, and the mark of the next.
    fn below(reviews: &[(String, u64, i64)], next: &str) -> Value {
        let list = reviews.iter().map(|(id, stars, millis)| {
            let mut review = vec![Value::Null; 28];
            review[1] = json!(stars);
            review[2] = json!([null, null, millis.to_string()]);
            review[5] = json!(id);
            Value::from(review)
        });
        let list: Vec<_> = list.collect();
        let list = json!([null, null, list, null, null, null, next]);
        json!([null, [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, list]])
    }

    #[tokio::test]
    async fn the_list_of_reviews_ends_and_repeats_nothing() {
        type Pages = &'static [(&'static str, &'static str)];
        let cases: [(Pages, usize, usize, bool); 5] = [
            (&[("a", "")], 1, 1, false),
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
        ];
        for (pages, asked, found, more) in cases {
            let count = Mutex::new(0);
            let site = Site::new(|_: &str| {
                let mut count = count.lock().unwrap();
                *count += 1;
                let (id, next) = pages.get(*count - 1)?;
                Some(below(&[((*id).to_owned(), 5, 1_791_273_245_143)], next))
            });
            let got = listed(1, NEWEST, 50, &site).await.unwrap();
            assert_eq!((got.found.len(), got.more), (found, more), "{pages:?}");
            assert_eq!(site.asked(), asked, "{pages:?}");
        }
    }

    /// The list of a place with one review an hour, as Google hands it out: 60 at once, in the
    /// order asked for, the newest from the time in the mark.
    fn hourly(stars: impl Fn(i64) -> u64, count: i64) -> impl Fn(&str) -> Option<Value> {
        const NOW: i64 = 1_798_000_000_000;
        let bytes = |mark: &str| BASE64_URL_SAFE_NO_PAD.decode(mark).unwrap();
        let all: Vec<_> = (0..count)
            .map(|i| (i.to_string(), stars(i), NOW - i * 3_600_000))
            .collect();
        move |asked| {
            let wish = asked.split("reqpld=").nth(1)?;
            let wish: Value = serde_json::from_str(wish.trim()).ok()?;
            let (order, from) = (wish[1][9][1].as_u64()?, wish[1][9][19].as_str());
            let mut all = all.clone();
            let place = |r: &(String, u64, i64)| if order == 4 { r.1 } else { 6 - r.1 };
            if order != 2 {
                all.sort_by_key(place);
            }
            let rest = all.into_iter().filter(|r| match from {
                Some(from) if order == 2 => bytes(&mark(key(r.2))) > bytes(from),
                Some(from) if from == mark(SECOND) => place(r) > 1,
                Some(from) => from == mark(THIRD) && place(r) > 2,
                None => true,
            });
            let rest: Vec<_> = rest.collect();
            let page = &rest[..rest.len().min(60)];
            let next = page.last().filter(|_| rest.len() > 60);
            Some(below(
                page,
                &next.map(|r| mark(key(r.2))).unwrap_or_default(),
            ))
        }
    }

    #[tokio::test]
    async fn reviews_with_the_stars_asked_for() {
        let mixed = |i: i64| if i % 25 == 3 { 3 } else { 5 };
        for (count, wanted, stars, found, more, read, asked) in [
            // The place has fewer than one page.
            (50, 10, 3, 2, false, 50, 2),
            // The list by rating held them all.
            (500, 10, 3, 20, true, 77, 2),
            (500, 30, 3, 20, false, 77, 2),
            (500, 30, 1, 0, false, 77, 2),
            // The first page of the newest was enough.
            (9_000, 2, 3, 60, true, 117, 2),
            // And here the next ones too, with not one left out.
            (9_000, 10, 3, 60, true, 293, 6),
            (9_000, 10, 5, 60, true, 63, 2),
        ] {
            let site = Site::new(hourly(mixed, count));
            let got = rated(1, NEWEST, stars, wanted, &site).await.unwrap();
            let times: Vec<_> = got.found.iter().map(|r| &r.published_date).collect();
            assert!(times.is_sorted_by(|a, b| a > b), "{count} {stars}");
            assert!(got.found.iter().all(|r| r.fields["rating"] == stars));
            assert_eq!(
                (got.found.len(), got.more, got.read, site.asked()),
                (found, more, Some(read), asked),
                "{count} {wanted} {stars}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_page_that_hangs_costs_only_itself() {
        let count = Mutex::new(0);
        let site = Site::new(|asked: &str| {
            if !asked.contains("reqpld=") {
                let place = found(1, "Tor", "Ring 1", 1.0, 2.0);
                return Some(json!([null, null, null, null, null, null, place]));
            }
            let mut count = count.lock().unwrap();
            *count += 1;
            let ids = (0..60).map(|i| (format!("{count} {i}"), 5, 1_791_273_245_143));
            let ids: Vec<_> = ids.collect();
            Some(if *count < 3 {
                below(&ids, &count.to_string())
            } else {
                json!("hangs")
            })
        });
        let url = Url::parse("https://www.google.com/maps?cid=1").unwrap();
        let started = Instant::now();
        let got = GoogleMaps.read(&url, Some(180), &site).await.unwrap();
        assert_eq!((got.len(), got[0].cut), (121, true));
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    #[tokio::test]
    async fn stars_from_the_list_that_came() {
        let mixed = |i: i64| if i % 25 == 3 { 3 } else { 5 };
        let list = hourly(mixed, 9_000);
        let without = |lost: &'static [u64]| {
            let list = &list;
            Site::new(move |asked: &str| {
                let wish = asked.split("reqpld=").nth(1)?;
                let wish: Value = serde_json::from_str(wish.trim()).ok()?;
                let order = wish[1][9][1].as_u64()?;
                list(asked).filter(|_| !lost.contains(&order))
            })
        };
        let site = without(&[4]);
        let got = rated(1, NEWEST, 3, 2, &site).await.unwrap();
        assert_eq!((got.found.len(), got.more), (3, true));
        assert_eq!(got.since.as_deref(), Some("2026-12-20T17:26:40Z"));
        let got = rated(1, NEWEST, 3, 2, &without(&[2])).await.unwrap();
        assert_eq!((got.found.len(), got.more), (60, true));
        assert!(
            got.since
                .is_some_and(|since| since > got.found[0].published_date.clone().unwrap())
        );
        // None among the newest does not mean that there is none.
        assert!(rated(1, NEWEST, 1, 2, &site).await.is_err());
        assert!(rated(1, NEWEST, 3, 2, &without(&[2, 4])).await.is_err());
    }

    #[test]
    fn a_mark_is_one_that_google_took() {
        let zeros = "0".repeat(32);
        let taken = format!("0a220801121e0a0a003fbd85da4dd8160fff1210{zeros}18002200");
        let mark = BASE64_URL_SAFE_NO_PAD.decode(mark(key(1_796_825_317_023)));
        assert_eq!(hex::encode(mark.unwrap()), taken);
    }

    fn found(id: u64, name: &str, address: &str, lat: f64, lon: f64) -> Value {
        let mut b = vec![Value::Null; 40];
        b[9] = json!([null, null, lat, lon]);
        b[10] = json!(format!("0x1:{id:#x}"));
        b[11] = json!(name);
        if name != "Ramen Street" {
            b[13] = json!(["Shop"]);
        }
        b[39] = json!(address);
        b.push(json!({"184": [null, [null, null, null, null, null, null, "JP"]]}));
        b.into()
    }

    /// What Google answers, with the head of the list that tells how it read the question.
    fn list(head: Value, places: &[Value], view: Value) -> Value {
        let mut entries = vec![head];
        entries.extend(places.iter().map(|b| {
            let mut entry = vec![Value::Null; 14];
            entry.push(b.clone());
            Value::from(entry)
        }));
        json!([["q", entries], [view]])
    }

    fn asking(query: &str, town: Option<&str>) -> SearchRequest {
        let mut req = SearchRequest::new(query);
        req.location = town.map(str::to_owned);
        req
    }

    #[tokio::test]
    async fn a_search_stays_in_its_town() {
        let site = Site::new(|asked: &str| {
            let town = json!([50_000, 139.7, 35.7]);
            let here = |name| found(1, name, "1 Kabukicho", 35.69, 139.70);
            Some(if asked.contains("q=Shinjuku\n") {
                let known = found(9, "Shinjuku City", "Tokyo", 35.69, 139.70);
                list(json!([]), &[known], json!([54_000, 139.7, 35.7]))
            } else if asked.contains("hl=ja") {
                list(json!([]), &[here("凪")], town)
            } else if asked.contains("q=ramen in Shinjuku\n") {
                assert!(asked.contains("!1d54000!2d139.7!3d35.7!"), "{asked}");
                let far = found(2, "Shinjuku Ramen", "Oakland", 37.8, -122.2);
                list(
                    json!([]),
                    &[
                        here("Nagi"),
                        far,
                        found(3, "Kamo", "", 35.7, 139.6),
                        found(5, "Ramen Street", "", 35.7, 139.7),
                    ],
                    town,
                )
            } else {
                let next = found(4, "Fuunji", "2 Yoyogi", 35.68, 139.69);
                list(json!([]), &[here("Nagi"), next], town)
            })
        });
        let got = GoogleMaps
            .find(&asking("ramen", Some("Shinjuku")), &site)
            .await;
        let got = got.unwrap();
        let names: Vec<_> = got.iter().map(|p| &*p.title).collect();
        assert_eq!(names, ["Nagi", "Kamo", "Fuunji"]);
        assert_eq!(got[0].fields["local_name"], "凪");
        assert_eq!(got[0].fields["local_address"], "1 Kabukicho");
    }

    #[tokio::test]
    async fn a_page_of_places_that_fails_is_reported() {
        let page = |first: u64| {
            let ids = first..first + 20;
            let places: Vec<_> = ids.map(|i| found(i, "Cafe", "", 1.0, 2.0)).collect();
            list(json!([]), &places, Value::Null)
        };
        for (lost, left) in [("!8i20!", 20), ("!8i40!", 40), ("!8i0!", 0), ("!8i", 0)] {
            let site = Site::new(|asked: &str| {
                let first = [1, 21, 41][["!8i0!", "!8i20!", "!8i40!"]
                    .iter()
                    .position(|page| asked.contains(page))?];
                (!asked.contains(lost)).then_some(page(first))
            });
            let mut ask = asking("cafe", None);
            ask.max_results = 45;
            let got = GoogleMaps.find(&ask, &site).await;
            assert_eq!(got.as_ref().map_or(0, Vec::len), left, "{lost}");
            // The best ones, and none from behind the gap.
            assert!(got.as_ref().is_ok_and(|_| left > 0) || got.is_err());
            if let Ok(got) = got {
                assert!(got[0].cut, "{lost}");
                assert_eq!(got[left - 1].url, link(left as u64), "{lost}");
            }
        }
    }

    #[tokio::test]
    async fn nothing_that_fits_and_a_page_that_failed_is_an_error() {
        // None of the words is in any of these, so they answer another question.
        let places = [
            found(1, "Coffee", "", 1.0, 2.0),
            found(2, "Tea", "", 1.0, 2.0),
        ];
        for whole in [true, false] {
            let site = Site::new(|asked: &str| {
                let there = whole || !asked.contains("!8i20!");
                there.then(|| list(json!([]), &places, Value::Null))
            });
            let mut ask = asking("Xqzznolm Brwtk", None);
            ask.max_results = 30;
            let got = GoogleMaps.find(&ask, &site).await;
            assert_eq!(got.is_ok_and(|got| got.is_empty()), whole);
        }
    }

    #[test]
    fn what_was_known_to_be_missing_stays_known() {
        for (known, more) in [(true, false), (false, true), (false, false)] {
            let place = Record {
                cut: known,
                ..Record::default()
            };
            let list = Reviews {
                more,
                ..Reviews::default()
            };
            assert_eq!(with_reviews(place, Ok(list))[0].cut, known || more);
        }
        let mut found = ["A", "B"].map(|title| Record {
            title: title.into(),
            ..Record::default()
        });
        found[0].cut = true;
        assert!(meant("B", Some([1e3, 0.0, 0.0]), found.to_vec()).is_err());
        found[1].fields = web::fields([("lat", json!(0.0)), ("lon", json!(0.0))]);
        assert!(
            meant("B", Some([1e3, 0.0, 0.0]), found.to_vec())
                .unwrap()
                .cut
        );
    }

    #[tokio::test]
    async fn a_town_that_google_reads_in_two_ways_is_none() {
        for (town, known, read, left) in [
            ("Vqorxhaven", "Bosporushaven", "Fairhaven", 0),
            ("Pairs", "Paris", "Paris", 1),
            // Nothing at all under this name.
            ("Blyxtorpen", "", "Blyxtorpen", 0),
        ] {
            let site = Site::new(|asked: &str| {
                let place = |name| found(1, name, "", 52.0, 4.0);
                let view = json!([10_000, 4.0, 52.0]);
                Some(if asked.contains(" in ") {
                    let mut head = vec![Value::Null; 13];
                    head.push(json!([format!("<i>{town}</i>"), format!("<i>{read}</i>")]));
                    list(head.into(), &[place("Diner")], view)
                } else {
                    let known = (!known.is_empty()).then(|| place(known));
                    list(json!([]), known.as_slice(), view)
                })
            });
            let got = GoogleMaps.find(&asking("diner", Some(town)), &site).await;
            assert_eq!(got.unwrap().len(), left, "{town}");
        }
    }

    #[test]
    fn a_link_shows_a_part_of_the_map() {
        let view = |at: &str| {
            let url = format!("https://www.google.com/maps/place/Starbucks/{at}");
            let [width, lon, lat] = centre(&Url::parse(&url).unwrap())?;
            Some((width.round(), lon, lat))
        };
        assert_eq!(
            view("@47.6101,-122.3421,17z"),
            Some((823.0, -122.3421, 47.6101))
        );
        assert_eq!(view("@47.5,8,350m/data=!3m1"), Some((350.0, 8.0, 47.5)));
        assert_eq!(view("@47.5,8,3a,75y"), Some((2_000.0, 8.0, 47.5)));
        for none in ["", "@", "@47.5", "@x,8,17z", "@97.5,8,17z", "@NaN,8,17z"] {
            assert_eq!(view(none), None, "{none}");
        }
    }

    #[tokio::test]
    async fn a_link_with_a_name_means_the_branch_on_its_map() {
        let shops = [
            found(1, "Starbucks", "1 Way, Reno", 39.5, -119.8),
            found(2, "Starbucks", "9 Pine St", 47.6125, -122.3400),
            found(3, "Pike Fish", "2 Pike Pl", 47.6101, -122.3421),
            found(4, "Starbucks", "1912 Pike Pl", 47.6100, -122.3425),
        ];
        let site = Site::new(|_: &str| Some(list(json!([]), &shops, Value::Null)));
        let read = async |path: &str| {
            let url = Url::parse(&format!("https://www.google.com/maps/place/{path}")).unwrap();
            GoogleMaps
                .read(&url, None, &site)
                .await
                .map(|got| got[0].url.clone())
        };
        let near = read("Starbucks/@47.6101,-122.3421,17z").await;
        assert_eq!(near.unwrap(), link(4));
        assert!(site.1.lock().unwrap()[0].contains("!2d-122.3421!3d47.6101!"));
        let near = read("Starbucks,+1912+Pike+Pl/@47.6101,-122.3421,17z").await;
        assert_eq!(near.unwrap(), link(4));
        // The address counts more than the middle of the map, and one that no branch has fits none.
        for path in [
            "Starbucks,+9+Pine+Street,+Seattle,+WA/@47.6101,-122.3421,17z",
            "Starbucks+9+Pine+St/@47.6101,-122.3421,17z",
            "Starbucks,+9+Pine+St",
        ] {
            assert_eq!(read(path).await.unwrap(), link(2), "{path}");
        }
        for path in [
            "Starbucks,+7+Pine+St/@47.6101,-122.3421,17z",
            "Starbucks,+9+Pike+Pl/@47.6101,-122.3421,17z",
            "Starbucks,+9+Pine+St,+98101+Seattle/@47.6101,-122.3421,17z",
        ] {
            assert!(read(path).await.is_err(), "{path}");
        }
        // Another town, and no town at all.
        assert!(read("Starbucks/@52.5,13.4,17z").await.is_err());
        assert!(read("Starbucks").await.is_err());
    }

    #[test]
    fn addresses_after_the_name() {
        let place = |title: &str, address: &str| Record {
            title: title.into(),
            fields: web::fields([("address", address.into())]),
            ..Record::default()
        };
        let main = place("7-Eleven", "7 Main St, Reno, NV 89501, United States");
        let tor = place("Brandenburg Gate", "Pariser Platz, 10117 Berlin, Germany");
        let muster = place("Muster", "Hauptstraße 12, 79098 Freiburg, Germany");
        for (label, place, fits) in [
            ("7-Eleven", &main, true),
            ("7-Eleven, 7 Main Street, Reno", &main, true),
            ("7-Eleven, 8 Main St", &main, false),
            ("7-Eleven, 11 Main St", &main, false),
            (
                "Muster, Hauptstr. 12, 79098 Freiburg, Allemagne",
                &muster,
                true,
            ),
            ("Muster, Hauptstrasse 12", &muster, true),
            ("Muster, Hauptstraße 1", &muster, false),
            ("Muster, Hauptstraße 12, 10115 Berlin", &muster, false),
            ("Brandenburger Tor, Pariser Platz, 10117 Berlin", &tor, true),
            (
                "Brandenburger Tor, Pariser Platz, 10115 Berlin",
                &tor,
                false,
            ),
        ] {
            assert_eq!(Label::new(label).leads_to(place), fits, "{label}");
        }
    }

    #[test]
    fn holidays_with_their_date() {
        let mut b = found(1, "Tor", "", 1.0, 2.0);
        b[40] = json!({"184": [null, [null, null, null, null, null, null, "TR"]], "204": [[
            ["Friday", 5, [2027, 1, 1], [["Closed"]], 1, 1, ["New Year's Day hours", "New Year's Day", 1]],
            ["Wednesday", 3, [2026, 12, 30], [["8\u{202f}AM–5 PM"]], 0, 1],
        ]]});
        let place = place(&unpacked(b)).unwrap();
        assert_eq!(
            place.fields["hours"],
            json!(["Wednesday 8 AM–5 PM", "Friday Closed"])
        );
        assert_eq!(
            place.fields["special_hours"],
            json!([{"date": "2027-01-01", "name": "New Year's Day", "hours": "Closed", "confirmed": true}])
        );
    }

    #[tokio::test]
    async fn another_question_answered_is_no_answer() {
        let pub_ = || {
            vec![
                found(1, "Coffee & Cakes", "Amsterdam", 52.0, 4.0),
                found(2, "Coffee Room", "Amsterdam", 52.0, 4.0),
            ]
        };
        let corrected = |a: &str, b: &str| {
            let mut head = vec![Value::Null; 13];
            head.push(json!([
                format!("x <b><i>{a}</i></b>"),
                format!("x <b><i>{b}</i></b>")
            ]));
            Value::from(head)
        };
        let mut ignored = vec![Value::Null; 24];
        ignored.push(json!([[["Qxzvrblk", 0, 8]]]));
        for (head, query, left) in [
            (json!([]), "coffee", 2),
            (json!([]), "quiet coffee rooms amsterdam", 2),
            (json!([]), "Xqzznolm Brwtk Cafe 8837192", 0),
            (corrected("Cofee", "Coffee"), "Cofee", 2),
            (
                corrected("Xqzznolmtown", "Zoomtown"),
                "coffee Xqzznolmtown",
                0,
            ),
            (Value::from(ignored), "Qxzvrblk Cafe", 0),
        ] {
            let site = Site::new(|_: &str| Some(list(head.clone(), &pub_(), Value::Null)));
            let got = GoogleMaps.find(&asking(query, None), &site).await.unwrap();
            assert_eq!(got.len(), left, "{query}");
        }
    }

    #[tokio::test]
    async fn only_google_says_that_there_is_no_place() {
        let url = Url::parse("https://www.google.com/maps?cid=255").unwrap();
        let code = async |answer: Option<Value>| {
            let site = Site::new(move |_: &str| answer.clone());
            GoogleMaps.read(&url, None, &site).await.unwrap_err().code
        };
        let empty = json!([null, [], null, null, null, null, ["a", "b"]]);
        assert_eq!(code(Some(empty)).await, ErrorCode::NotFound);
        assert_eq!(code(Some(json!([]))).await, ErrorCode::UpstreamFailed);
        assert_eq!(code(None).await, ErrorCode::UpstreamFailed);
        let site = Site::new(|asked: &str| {
            assert!(asked.contains("!1s0x0:0xff!"));
            let place = found(255, "Tor", "Ring 1", 1.0, 2.0);
            Some(json!([null, null, null, null, null, null, place]))
        });
        let got = GoogleMaps.read(&url, None, &site).await.unwrap();
        assert_eq!(got[0].title, "Tor");
        assert_eq!(got[0].fields["country"], "JP");
    }

    proptest! {
        #[test]
        fn any_list_is_unpacked(numbers in proptest::collection::vec("[0-9a-z]{0,12}", 0..5)) {
            let rare = numbers.iter().map(|n| (n.clone(), json!([1])));
            let rare: serde_json::Map<_, _> = rare.collect();
            let got = unpacked(json!([0, rare]));
            prop_assert!(got.as_array().unwrap().len() <= 1_000);
        }
        #[test]
        fn letters_apart(a in "[a-c]{0,6}", b in "[a-c]{0,6}") {
            let far = distance(&a, &b);
            prop_assert_eq!(far, distance(&b, &a));
            prop_assert!(far >= a.len().abs_diff(b.len()) && far <= a.len().max(b.len()));
            prop_assert_eq!(far == 0, a == b);
        }
    }

    #[test]
    fn the_address_asks_for_an_order() {
        let order =
            |q: &str| order(&Url::parse(&format!("https://google.com/maps?cid=1{q}")).unwrap());
        assert_eq!(["", "&sort=lowest", "&sort=highest"].map(order), [2, 4, 3]);
        let stars =
            |q: &str| stars(&Url::parse(&format!("https://google.com/maps?cid=1{q}")).unwrap());
        assert_eq!(
            ["", "&stars=3", "&stars=9"].map(stars),
            [None, Some(3), None]
        );
    }
}
