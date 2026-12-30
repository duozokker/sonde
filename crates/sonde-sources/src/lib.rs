//! Typed answers from single sites, registers and public APIs.
//!
//! One file per source, listed in [`Sources::new`]. `search` asks the sources of a topic,
//! `scrape` asks the one that knows the site.

mod arbeitsagentur;
mod ats;
mod bluesky;
mod budget;
mod by_web;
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
mod linkedin_visitor;
pub mod logo;
mod mastodon;
mod names;
mod openstreetmap;
mod page;
mod person;
mod place;
mod reddit;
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
mod x;
mod youtube;

pub use email::email;

use futures_util::{StreamExt as _, future::join_all, stream::FuturesOrdered};
use serde_json::{Value, json};
use sonde_proto::{
    Citation, DateTime, EngineFailure, ErrorCode, Fetcher, Record, SearchEngine, SearchHit,
    SearchRequest, SearchResponse, SearchTopic, SondeError, SondeResult, Source, Url, Utc,
    async_trait,
};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::time::timeout;

/// The slowest source must not hold up the others for longer.
const PATIENCE: Duration = Duration::from_secs(20);

/// The sites of the sources of posts, by source, and what the address of a single post there
/// contains. Where a source cannot search its site itself, web search looks for these.
const SITES: [(&str, &[&str], &[&str]); 12] = [
    ("bluesky", &["bsky.app"], &["/post/"]),
    (
        "facebook",
        &["facebook.com"],
        &["/posts/", "/videos/", "/reel/"],
    ),
    ("hackernews", &["news.ycombinator.com"], &["/item"]),
    ("instagram", &["instagram.com"], &["/p/", "/reel/"]),
    ("linkedin", &["linkedin.com"], &["/posts/", "/feed/update/"]),
    ("mastodon", &["mastodon.social"], &["/@"]),
    ("reddit", &["reddit.com"], &["/comments/"]),
    ("telegram", &["t.me"], &["/"]),
    ("threads", &["threads.com", "threads.net"], &["/post/"]),
    ("tiktok", &["tiktok.com"], &["/video/"]),
    ("x", &["x.com", "twitter.com"], &["/status/"]),
    (
        "youtube",
        &["youtube.com", "youtu.be"],
        &["/watch", "/shorts/"],
    ),
];
/// Sources that say `not_found` only when the platform itself does, at every address it has for
/// the page, never when something did not load. Then there is no page to fall back to.
const SURE: [&str; 1] = ["linkedin"];
/// Posts read at once, and how long their list waits for them.
const READERS: usize = 10;
const READING: Duration = Duration::from_millis(2_500);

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
            Box::new(linkedin::LinkedIn::default()),
            Box::new(reddit::Reddit),
            Box::new(x::X::default()),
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

    /// The name of the source and what it found: the page, then at most `limit` of what it
    /// lists. `None` when no source knows the site or the one that does failed. An error only
    /// when the platform says that there is no such page.
    pub async fn read(
        &self,
        url: &Url,
        limit: Option<usize>,
    ) -> SondeResult<Option<(&'static str, Vec<Record>)>> {
        let Some(source) = self.list.iter().find(|s| s.reads(url)) else {
            return Ok(None);
        };
        match timeout(PATIENCE, source.read(url, limit, &*self.http)).await {
            Ok(Ok(mut records)) if !records.is_empty() => {
                // The page itself comes first and does not count.
                records.truncate(limit.map_or(usize::MAX, |n| n.saturating_add(1)));
                Ok(Some((source.name(), records)))
            }
            Ok(Err(e)) if e.code == ErrorCode::NotFound && SURE.contains(&source.name()) => Err(e),
            Ok(Err(e)) => {
                tracing::debug!(source = source.name(), code = %e.code, "falling back to the page");
                Ok(None)
            }
            _ => Ok(None),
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
                let answer = timeout(PATIENCE, self.ask(s.as_ref(), plain)).await;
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
                Ok((records, gaps)) if !gaps.is_empty() => {
                    let failed = gaps.into_iter().map(|error| EngineFailure {
                        engine: name.to_owned(),
                        error,
                    });
                    response.engines_failed.extend(failed);
                    response.engines_used.push(name.to_owned());
                    lists.push((name, records));
                }
                Ok((records, _)) => {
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
        if req.topic == SearchTopic::Post {
            for (_, records) in &mut lists {
                records.retain(|r| is_new_enough(r, req));
            }
        }
        response.results = merged(lists);
        response
            .results
            .truncate(req.max_results.min(req.topic.max_results()));
        response.response_time_ms = started.elapsed().as_millis() as u64;
        Ok(response)
    }

    /// What the source finds, and what is missing if that came from web search because its site
    /// has no search for visitors.
    async fn ask(
        &self,
        source: &dyn Source,
        req: &SearchRequest,
    ) -> SondeResult<(Vec<Record>, Vec<SondeError>)> {
        let own = if source.topics().contains(&req.topic) {
            Some(source.find(req, &*self.http).await)
        } else {
            None
        };
        match own {
            Some(Ok(records)) if !records.is_empty() || req.topic != SearchTopic::Post => {
                Ok((records, Vec::new()))
            }
            Some(Err(e)) if req.topic != SearchTopic::Post => Err(e),
            // Without a site to look at, the other sources answer.
            Some(answer) if req.include_domains.is_empty() => answer.map(|r| (r, Vec::new())),
            _ => self.posts_by_web(source, req).await,
        }
    }

    /// Posts that web search knows of, each read from its own page. One that cannot be read
    /// keeps what the search engine said about it. Never all there are, as the first error says;
    /// another one means that a part of the search failed.
    async fn posts_by_web(
        &self,
        source: &dyn Source,
        req: &SearchRequest,
    ) -> SondeResult<(Vec<Record>, Vec<SondeError>)> {
        let (name, sites, marks) =
            site_of(source).ok_or_else(|| SondeError::internal("no site"))?;
        let now = Utc::now().timestamp();
        let known = by_web::questions(name, req, now);
        let ranked = known.is_some();
        let asks = known.unwrap_or_else(|| {
            let mut ask = SearchRequest::new(&req.query);
            ask.max_results = SearchTopic::General.max_results();
            ask.include_domains = sites.iter().map(|s| (*s).to_owned()).collect();
            ask.exclude_domains.clone_from(&req.exclude_domains);
            ask.time_range = req.time_range;
            vec![ask]
        });
        let mut lists = Vec::new();
        let mut refused = None;
        let mut answers = join_all(asks.iter().map(|ask| self.web.search(ask))).await;
        let open = asks.iter().zip(&answers).enumerate();
        let open = open.filter_map(|(i, (ask, answer))| Some((i, by_web::again(ask, answer)?)));
        let open: Vec<_> = open.filter(|_| ranked).collect();
        if open.len() <= by_web::AGAIN {
            let more = join_all(open.iter().map(|(_, ask)| self.web.search(ask))).await;
            for ((i, _), more) in open.into_iter().zip(more) {
                if more.is_ok()
                    && let Ok(first) = std::mem::replace(&mut answers[i], more)
                {
                    lists.push(first.results);
                }
            }
        }
        for (ask, answer) in asks.iter().zip(answers) {
            match answer {
                Ok(found) => {
                    // Google knows the posts of these sites. With its answer it does not matter
                    // who else was blocked. Of other sites, one engine's nothing is no proof.
                    if !(ranked && by_web::from_google(&found)) {
                        let failed = found.engines_failed.into_iter().next();
                        refused = refused.or(failed.map(|f| f.error));
                    }
                    lists.push(found.results);
                }
                // An index of its own adds what it can. A missing part of the time does matter.
                Err(_) if by_web::is_extra(ask) => {}
                Err(error) => refused = refused.or(Some(error)),
            }
        }
        for hits in &mut lists {
            hits.retain(|hit| {
                Url::parse(&hit.url).is_ok_and(|url| {
                    marks.iter().any(|m| url.path().contains(m)) && source.reads(&url)
                })
            });
        }
        let mut posts = by_web::candidates(lists, req, now);
        // The rest fits even less.
        posts.truncate(req.max_results.saturating_mul(3));
        let read = |(url, hit): (Url, SearchHit)| async move {
            // The post alone, not what others say about it.
            let read = source.read(&url, ranked.then_some(0), &*self.http);
            let read = timeout(READING, read).await;
            match read {
                Ok(Ok(records)) => {
                    let post = records.into_iter().next()?;
                    Some((by_web::whole(Some(post), hit, &url), None))
                }
                Ok(Err(e)) if e.code == ErrorCode::NotFound => None,
                Ok(Err(e)) => Some((by_web::whole(None, hit, &url), Some(e.code))),
                Err(_) => Some((by_web::whole(None, hit, &url), Some(ErrorCode::Timeout))),
            }
        };
        let fits = |found: &by_web::Found| {
            found.0.topic == SearchTopic::Post
                && is_new_enough(&found.0, req)
                && (!ranked || by_web::fits(found, req))
        };
        let mut waiting = posts.into_iter();
        let mut reading = FuturesOrdered::new();
        // No more are started than a list without gaps takes, which reads ahead.
        let mut starts = req.max_results.saturating_add(READERS - 1);
        let (mut found, mut full, mut limited) = (Vec::new(), 0, false);
        while full < req.max_results {
            while reading.len() < READERS
                && starts > 0
                && let Some(next) = waiting.next()
            {
                starts -= 1;
                reading.push_back(read(next));
            }
            let Some(next) = reading.next().await else {
                break;
            };
            let error = next.as_ref().and_then(|(_, error)| *error);
            limited |= error == Some(ErrorCode::RateLimited);
            let Some(((post, _), _)) = next.filter(|(found, _)| fits(found)) else {
                starts += usize::from(found.len() < req.max_results);
                continue;
            };
            // Shown to nobody without an account, so another post may take the place.
            let withheld = error == Some(ErrorCode::Forbidden);
            full += usize::from(!withheld);
            found.push((post, withheld));
        }
        // A site that has enough of us withholds nothing. Then the list stays as it came.
        if limited {
            found.truncate(req.max_results);
        }
        let mut spare = found.len().saturating_sub(req.max_results);
        let mut posts = Vec::new();
        for (post, withheld) in found.into_iter().rev() {
            if withheld && spare > 0 {
                spare -= 1;
            } else {
                posts.push(post);
            }
        }
        posts.reverse();
        let mut gaps = vec![
            SondeError::new(
                ErrorCode::LoginRequired,
                "found by web search, not by the site's own; there are more",
            )
            .with_fix("For the newest, scrape a profile, community or hashtag."),
        ];
        match refused {
            // What was not asked may have some.
            Some(error) if posts.is_empty() => return Err(error),
            refused => gaps.extend(refused.filter(|_| ranked)),
        }
        if ranked {
            by_web::in_order(&mut posts, req);
        }
        Ok((source.follow(req, posts, &*self.http).await?, gaps))
    }
}

type Site = (
    &'static str,
    &'static [&'static str],
    &'static [&'static str],
);

fn site_of(source: &dyn Source) -> Option<Site> {
    SITES.into_iter().find(|(name, ..)| *name == source.name())
}

fn host_of(site: &str) -> &str {
    site.split('/').next().unwrap_or_default()
}

/// `host` is one of the domains, or below one.
fn is_at(host: &str, domains: &[String]) -> bool {
    domains.iter().any(|d| {
        let d = d.trim().trim_start_matches("www.").to_lowercase();
        host.strip_suffix(&*d)
            .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
    })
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
    let named = req.engines.is_empty() || req.engines.iter().any(|e| e == source.name());
    let answers = source.topics().contains(&req.topic);
    if req.topic != SearchTopic::Post {
        return named && answers;
    }
    let sites = site_of(source).map_or(&[][..], |(_, sites, _)| sites);
    let asked = |domains: &[String]| sites.iter().any(|s| is_at(host_of(s), domains));
    let here = match req.include_domains[..] {
        [] => answers || !req.engines.is_empty(),
        _ => asked(&req.include_domains),
    };
    named && here && !asked(&req.exclude_domains)
}

/// The moment of a date. A day counts from its start, as nothing else is known.
fn began(date: &str) -> Option<DateTime<Utc>> {
    let start = match date.len() {
        10 => format!("{date}T00:00:00Z"),
        _ => date.to_owned(),
    };
    let start = DateTime::parse_from_rfc3339(&start).ok()?;
    Some(start.to_utc())
}

/// Whether a post is as new as was asked for. After an exact time only one that proves it, in
/// a range also one without a date.
fn is_new_enough(record: &Record, req: &SearchRequest) -> bool {
    let date = record.published_date.as_deref();
    if let Some(after) = req.published_after
        && date.and_then(began).is_none_or(|time| time < after)
    {
        return false;
    }
    let oldest = req.time_range.and_then(web::since);
    date.zip(oldest)
        .is_none_or(|(date, oldest)| *date >= *oldest)
}

/// What two sources call the same thing by: its URL, a firm also by its name and postal code,
/// and a place by its phone number, whatever way the country code is written.
fn keys(record: &Record) -> Vec<String> {
    std::iter::once(record.url.clone())
        .chain(phone(record))
        .chain(firm(record))
        .collect()
}

/// The last nine digits of a place's number.
fn phone(record: &Record) -> Option<String> {
    let phone = record.fields.get("phone").and_then(|p| p.as_str());
    let phone = phone.filter(|_| record.topic == SearchTopic::Place);
    let digits: Vec<_> = phone
        .unwrap_or_default()
        .chars()
        .rev()
        .filter(char::is_ascii_digit)
        .collect();
    digits.get(..9).map(String::from_iter)
}

/// Takes the best of each source in turn. The same thing twice becomes one hit that keeps
/// the first value of every field, and lists the other URLs in `also_at`.
fn merged(lists: Vec<(&'static str, Vec<Record>)>) -> Vec<SearchHit> {
    // A number that one source gives for several places is the hotline of a chain.
    let mut hotlines = HashSet::new();
    for (_, records) in &lists {
        let mut places = HashMap::new();
        for (phone, record) in records.iter().filter_map(|r| Some((phone(r)?, r))) {
            if *places.entry(phone.clone()).or_insert(&record.url) != &record.url {
                hotlines.insert(phone);
            }
        }
    }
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
        let mut keys = keys(&record);
        keys.retain(|k| !hotlines.contains(k));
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
