//! Typed answers from single sites, registers and public APIs.
//!
//! One file per source, listed in [`Sources::new`]. `search` asks the sources of a topic,
//! `scrape` asks the one that knows the site.

mod company;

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
        let list = company::sources();
        Self { list, http, web }
    }

    /// `None` when no source knows the site or the one that does failed.
    pub async fn read(&self, url: &Url) -> Option<Vec<Record>> {
        let source = self.list.iter().find(|s| s.reads(url))?;
        match timeout(PATIENCE, source.read(url, &*self.http)).await {
            Ok(Ok(records)) if !records.is_empty() => Some(records),
            Ok(Err(e)) => {
                tracing::debug!(source = source.name(), code = %e.code, "falling back to the page");
                None
            }
            _ => None,
        }
    }

    async fn find(&self, req: &SearchRequest) -> SondeResult<SearchResponse> {
        let started = Instant::now();
        if req.query.trim().is_empty() {
            return Err(SondeError::invalid("query is empty").with_fix("Pass a non-empty query."));
        }
        let asked = self
            .list
            .iter()
            .filter(|s| wanted(s.as_ref(), req))
            .map(|s| async {
                let answer = timeout(PATIENCE, s.find(req, &*self.http)).await;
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

fn wanted(source: &dyn Source, req: &SearchRequest) -> bool {
    source.topics().contains(&req.topic)
        && (req.engines.is_empty() || req.engines.iter().any(|e| e == source.name()))
}

/// Takes the best of each source in turn. The same URL twice becomes one hit that keeps
/// the first value of every field, and so does the same firm under two URLs: the others
/// are listed in its field `also_at`.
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
        let firm = firm(&record);
        let same = known.get(&record.url);
        let same = same.or_else(|| known.get(firm.as_ref()?)).copied();
        let i = same.unwrap_or(hits.len());
        known.entry(record.url.clone()).or_insert(i);
        if let Some(firm) = firm {
            known.entry(firm).or_insert(i);
        }
        if let Some(hit) = hits.get_mut(i) {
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

/// Name and postal code of a company or place, the same however a directory spells it:
/// "Albrecht Lutz Steuerberater" is "Dr. Lutz Albrecht". `None` when either is missing.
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
    let fits = matches!(topic, SearchTopic::Company | SearchTopic::Place)
        && !name.is_empty()
        && !code.is_empty();
    fits.then(|| format!("{topic:?} {} {code}", name.join(" ")))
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
