//! Typed answers from single sites, registers and public APIs.
//!
//! One file per source, listed in [`Sources::new`]. `search` asks the sources of a topic,
//! `scrape` asks the one that knows the site.

mod arbeitsagentur;
mod ats;
mod bluesky;
mod company;
pub mod contacts;
mod email;
mod embedded;
mod facebook;
mod google_ads;
mod google_maps;
mod hackernews;
mod html;
mod idealo;
mod instagram;
mod linkedin;
mod linkedin_jobs;
pub mod logo;
mod mastodon;
mod names;
mod oembed;
mod openstreetmap;
mod page;
mod person;
mod place;
mod shopify;
pub mod signals;
mod smtp;
pub mod structured;
pub mod tech;
mod telegram;
mod threads;
mod tiktok;
mod trustpilot;
mod web;
mod youtube;

pub use email::email;

use futures_util::future::join_all;
use serde_json::{Value, json};
use sonde_proto::{
    Citation, EngineFailure, ErrorCode, Fetcher, Record, SearchEngine, SearchHit, SearchRequest,
    SearchResponse, SearchTopic, SondeError, SondeResult, Source, Url, async_trait,
};
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::time::timeout;

/// The slowest source must not hold up the others for longer.
const PATIENCE: Duration = Duration::from_secs(20);

pub struct Sources {
    list: Vec<Box<dyn Source>>,
    http: Arc<dyn Fetcher>,
    web: Arc<dyn SearchEngine>,
}

impl Sources {
    /// `web` answers the topics that are plain web search.
    pub fn new(http: Arc<dyn Fetcher>, web: Arc<dyn SearchEngine>) -> Self {
        let mut list: Vec<Box<dyn Source>> = vec![
            Box::new(arbeitsagentur::Arbeitsagentur),
            Box::new(linkedin_jobs::LinkedInJobs),
            Box::new(ats::Ats),
            Box::new(google_maps::GoogleMaps),
            Box::new(openstreetmap::OpenStreetMap),
            Box::new(google_ads::GoogleAds),
            Box::new(idealo::Idealo),
            Box::new(shopify::Shopify),
            Box::new(person::Website),
            Box::new(bluesky::Bluesky),
            Box::new(facebook::Facebook),
            Box::new(hackernews::HackerNews),
            Box::new(instagram::Instagram),
            Box::new(linkedin::LinkedIn),
            Box::new(oembed::Reddit),
            Box::new(oembed::X),
            Box::new(telegram::Telegram),
            Box::new(threads::Threads),
            Box::new(tiktok::TikTok),
            Box::new(trustpilot::Trustpilot),
            Box::new(youtube::YouTube),
            // Takes `/@name` on any host, so after the sites that use it too.
            Box::new(mastodon::Mastodon),
        ];
        list.extend(company::sources());
        Self { list, http, web }
    }

    /// The name of the source and what it found. `None` when no source knows the site or
    /// the one that does failed.
    pub async fn read(&self, url: &Url) -> Option<(&'static str, Vec<Record>)> {
        let source = self.list.iter().find(|s| s.reads(url))?;
        match timeout(PATIENCE, source.read(url, &*self.http)).await {
            Ok(Ok(records)) if !records.is_empty() => Some((source.name(), records)),
            Ok(Err(e)) => {
                tracing::debug!(source = source.name(), code = %e.code, "falling back to the page");
                None
            }
            _ => None,
        }
    }

    /// The same from the HTML of a page that was loaded the normal way.
    pub fn parse(&self, url: &Url, html: &[u8]) -> Option<(&'static str, Vec<Record>)> {
        let source = self.list.iter().find(|s| s.reads(url))?;
        let records = source.parse(url, &String::from_utf8_lossy(html));
        (!records.is_empty()).then(|| (source.name(), records))
    }

    async fn find(&self, req: &SearchRequest) -> SondeResult<SearchResponse> {
        let started = Instant::now();
        if req.query.trim().is_empty() {
            return Err(SondeError::invalid("query is empty").with_fix("Pass a non-empty query."));
        }
        let plain = &town_apart(req);
        let asked = self
            .list
            .iter()
            .filter(|s| wanted(s.as_ref(), req))
            .map(|s| async {
                let answer = timeout(PATIENCE, s.find(plain, &*self.http)).await;
                let late = || Err(SondeError::timeout(s.name(), PATIENCE.as_millis() as u64));
                (s.name(), answer.unwrap_or_else(|_| late()))
            });
        let mut response = SearchResponse {
            query: req.query.clone(),
            ..SearchResponse::default()
        };
        let mut lists = Vec::new();
        for (name, answer) in join_all(asked).await {
            match answer {
                Ok(records) => {
                    if records.len() < req.max_results && records.iter().any(|r| r.cut) {
                        response.engines_failed.push(EngineFailure {
                            engine: name.to_owned(),
                            error: SondeError::new(ErrorCode::Timeout, "listed only a part")
                                .with_fix(
                                    "Narrow the question, e.g. to one postal code or one person.",
                                ),
                        });
                    }
                    response.engines_used.push(name.to_owned());
                    lists.push((name, records));
                }
                Err(error) => response.engines_failed.push(EngineFailure {
                    engine: name.to_owned(),
                    error,
                }),
            }
        }
        if lists.is_empty() {
            return Err(match response.engines_failed.into_iter().next() {
                Some(failure) => failure.error,
                None => SondeError::new(ErrorCode::NotConfigured, "no source for this topic")
                    .with_fix("Use another topic, or drop the engine names."),
            });
        }
        response.results = merged(lists);
        response
            .results
            .truncate(req.max_results.min(req.topic.max_results()));
        response.response_time_ms = started.elapsed().as_millis() as u64;
        Ok(response)
    }
}

/// `plumber Bonn` in Bonn, and `plumber in Bonn`, ask for plumbers. Registers would look for
/// the town in the name of a firm.
fn town_apart(req: &SearchRequest) -> SearchRequest {
    let mut req = req.clone();
    if !matches!(req.topic, SearchTopic::Company | SearchTopic::Place) {
        return req;
    }
    let mut words: Vec<&str> = req.query.split_whitespace().collect();
    // "Made in Germany GmbH" is a name.
    let form = |w: &&str| ["gmbh", "ag", "kg", "ug", "ltd", "inc"].contains(&&*w.to_lowercase());
    if words.last().is_some_and(form) {
        return req;
    }
    let is = |word: &str, other: &str| {
        let bare = |w: &str| {
            w.trim_matches(|c: char| !c.is_alphanumeric())
                .to_lowercase()
        };
        bare(word) == bare(other)
    };
    let town = match &req.location {
        Some(town) => town.clone(),
        None => match words.iter().rposition(|w| is(w, "in")) {
            Some(at) if at > 0 && at + 1 < words.len() => words[at + 1..].join(" "),
            _ => return req,
        },
    };
    let parts: Vec<&str> = town.split_whitespace().collect();
    let same = |w: &[&str]| w.iter().zip(&parts).all(|(a, b)| is(a, b));
    let at = words.windows(parts.len().max(1)).rposition(same);
    if let Some(at) = at.filter(|_| !parts.is_empty()) {
        words.drain(at..at + parts.len());
        if at > 0 && is(words[at - 1], "in") {
            words.remove(at - 1);
        }
        if !words.is_empty() {
            req.query = words.join(" ");
            req.location = Some(town);
        }
    }
    req
}

fn wanted(source: &dyn Source, req: &SearchRequest) -> bool {
    source.topics().contains(&req.topic)
        && (req.engines.is_empty() || req.engines.iter().any(|e| e == source.name()))
}

/// What two sources call the same thing by: its URL, a firm also by its name and postal code,
/// and a place by its phone number, whatever way the country code is written.
fn keys(record: &Record) -> Vec<String> {
    let phone = record.fields.get("phone").and_then(|p| p.as_str());
    let phone = phone.filter(|_| record.topic == SearchTopic::Place);
    let digits: Vec<_> = phone
        .unwrap_or_default()
        .chars()
        .rev()
        .filter(char::is_ascii_digit)
        .collect();
    let phone = digits.get(..9).map(String::from_iter);
    std::iter::once(record.url.clone())
        .chain(phone)
        .chain(firm(record))
        .collect()
}

/// Takes the best of each source in turn. The same thing twice becomes one hit that keeps
/// the first value of every field, and lists the other URLs in `also_at`.
fn merged(lists: Vec<(&'static str, Vec<Record>)>) -> Vec<SearchHit> {
    let mut ranked: Vec<_> = lists
        .into_iter()
        .flat_map(|(name, records)| (1u32..).zip(records).map(move |(rank, r)| (rank, name, r)))
        .collect();
    ranked.sort_by_key(|(rank, ..)| *rank);
    let mut hits: Vec<SearchHit> = Vec::new();
    let mut known: HashMap<String, usize> = HashMap::new();
    for (rank, name, record) in ranked {
        let citation = Citation {
            engine: name.to_owned(),
            rank,
        };
        let keys = keys(&record);
        let same = keys.iter().find_map(|k| known.get(k)).copied();
        known.extend(keys.into_iter().map(|k| (k, same.unwrap_or(hits.len()))));
        if let Some(i) = same {
            let hit = &mut hits[i];
            for (key, value) in record.fields {
                match (hit.fields.get_mut(&key), value) {
                    // The staff of one firm may be spread over several entries.
                    (Some(Value::Array(known)), Value::Array(more)) if key == "people" => {
                        let more: Vec<_> =
                            more.into_iter().filter(|p| !known.contains(p)).collect();
                        known.extend(more);
                    }
                    (Some(_), _) => {}
                    (None, value) => {
                        hit.fields.insert(key, value);
                    }
                }
            }
            if hit.url != record.url {
                let also = hit.fields.entry("also_at").or_insert_with(|| json!([]));
                if let Some(also) = also
                    .as_array_mut()
                    .filter(|a| !a.contains(&json!(record.url)))
                {
                    also.push(json!(record.url));
                }
            }
            if hit.engines_matched.iter().all(|e| e != name) {
                hit.engines_matched.push(name.to_owned());
                hit.citations.push(citation);
            }
            continue;
        }
        hits.push(SearchHit {
            title: record.title,
            url: record.url,
            snippet: record.text,
            score: 1.0 / f64::from(rank),
            engine: name.to_owned(),
            engines_matched: vec![name.to_owned()],
            published_date: record.published_date,
            citations: vec![citation],
            raw_content: None,
            fields: record.fields,
        });
    }
    hits
}

/// Name and postal code of a company or place, and the house number of a place, the same however
/// a directory spells them: "Albrecht Lutz Steuerberater" is "Dr. Lutz Albrecht". `None` when one
/// is missing.
fn firm(record: &Record) -> Option<String> {
    const TITLES: [&str; 9] = [
        "dr",
        "prof",
        "dipl",
        "kfm",
        "volksw",
        "betriebsw",
        "mag",
        "und",
        "u",
    ];
    const TRADES: [&str; 6] = [
        "steuerb",
        "steuerk",
        "wirtschaftspr",
        "rechtsanw",
        "zahnarzt",
        "zahnaerzt",
    ];
    let topic = record.topic;
    let code = record.fields.get("postal_code")?.as_str()?;
    let mut name = company::words(&record.title);
    name.retain(|w| !TITLES.contains(&&**w));
    let plain = |w: &&String| !TRADES.iter().any(|t| w.starts_with(t));
    // "Muster Steuerberater" alone could be any Muster.
    if name.iter().filter(plain).count() > 1 {
        name.retain(|w| plain(&w));
    }
    name.sort();
    // A chain may have two branches there, but not in the same house.
    let house = record.fields.get("address").and_then(|a| a.as_str());
    let house = house.filter(|_| topic == SearchTopic::Place);
    let house: String = house
        .unwrap_or_default()
        .chars()
        .filter(char::is_ascii_digit)
        .collect();
    let fits = matches!(topic, SearchTopic::Company | SearchTopic::Place)
        && (topic == SearchTopic::Company || !house.is_empty())
        && !name.is_empty()
        && !code.is_empty();
    fits.then(|| format!("{topic:?} {} {code} {house}", name.join(" ")))
}

#[async_trait]
impl SearchEngine for Sources {
    fn name(&self) -> &str {
        self.web.name()
    }
    async fn search(&self, req: &SearchRequest) -> SondeResult<SearchResponse> {
        if req.topic.is_web() {
            self.web.search(req).await
        } else {
            self.find(req).await
        }
    }
}

#[cfg(test)]
mod tests;
