//! Measures search quality on `queries.json`. See README.md.

use futures_util::{StreamExt, stream::FuturesUnordered};
use sonde_egress::DefaultEgressGuard;
use sonde_fetch::WreqFetcher;
use sonde_proto::{
    ErrorCode, Fetcher, ProxyConfig, SearchEngine, SearchHit, SearchRequest, SearchResponse,
    SondeConfig, SondeError, SondeResult, Url, async_trait,
};
use sonde_search::{EngineRole, MetaSearchEngine};
use std::{
    collections::{BTreeMap, HashSet},
    error::Error,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

/// Before each question to a live engine.
const PAUSE: Duration = Duration::from_secs(2);
/// An engine that refuses this often in a row is left alone.
const MAX_REFUSALS: usize = 2;
/// Results asked for and looked at.
const RESULTS: usize = 10;

#[derive(serde::Deserialize)]
struct Query {
    query: String,
    language: String,
    expect: Vec<String>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Answer {
    ms: u64,
    hits: Result<Vec<SearchHit>, SondeError>,
}

/// Answers by engine, then by query.
type Recording = BTreeMap<String, BTreeMap<String, Answer>>;

struct Replay {
    engine: String,
    answers: BTreeMap<String, Answer>,
}

#[async_trait]
impl SearchEngine for Replay {
    fn name(&self) -> &str {
        &self.engine
    }
    async fn search(&self, req: &SearchRequest) -> SondeResult<SearchResponse> {
        let Some(answer) = self.answers.get(&req.query) else {
            return Err(SondeError::new(ErrorCode::NotConfigured, "not recorded"));
        };
        // The clock is paused, so this only moves it forward.
        tokio::time::sleep(Duration::from_millis(answer.ms)).await;
        Ok(SearchResponse {
            results: answer.hits.clone()?,
            ..SearchResponse::default()
        })
    }
}

fn request(query: &str) -> SearchRequest {
    let mut req = SearchRequest::new(query);
    req.max_results = RESULTS;
    req
}

fn fetcher(config: &SondeConfig) -> SondeResult<Arc<dyn Fetcher>> {
    let guard = Arc::new(DefaultEgressGuard::from(config));
    Ok(Arc::new(WreqFetcher::from_config(config, guard)?))
}

/// Ask every engine of a basic search, or only those named, and keep what they say.
async fn record(queries: &[Query], file: &Path, only: &[String]) -> Result<(), Box<dyn Error>> {
    let var = |name| std::env::var(name).ok().filter(|v| !v.is_empty());
    let config = SondeConfig {
        fallback_proxies: ProxyConfig::parse_list(
            &var("SONDE_FALLBACK_PROXY").unwrap_or_default(),
        )?,
        searxng_url: var("SONDE_SEARXNG_URL")
            .map(|u| Url::parse(&u))
            .transpose()?,
        brave_api_key: var("SONDE_BRAVE_API_KEY").map(Into::into),
        serper_api_key: var("SONDE_SERPER_API_KEY").map(Into::into),
        parallel_search: var("SONDE_PARALLEL_SEARCH").as_deref() == Some("1"),
        ..SondeConfig::default()
    };
    let builder = MetaSearchEngine::with_engines(&config, fetcher(&config)?);
    let mut engines: Vec<_> = builder
        .engines()
        .iter()
        .filter(|(e, profile)| match only {
            [] => profile.role != EngineRole::Specialist,
            _ => only.iter().any(|name| name == e.name()),
        })
        .map(|(e, _)| Arc::clone(e))
        .collect();
    // All of them together, as a caller meets them. Without a cache.
    if only.iter().any(|name| name == "sonde") {
        engines.push(Arc::new(builder.build()));
    }
    let mut recording: Recording = match std::fs::read(file) {
        Ok(old) => serde_json::from_slice(&old)?,
        Err(_) => Recording::new(),
    };
    let mut runs: FuturesUnordered<_> = engines
        .iter()
        .map(|engine| {
            let known = recording.get(engine.name()).filter(|_| only.is_empty());
            let known = known.cloned().unwrap_or_default();
            async {
                (
                    engine.name(),
                    ask_all(engine.as_ref(), queries, known).await,
                )
            }
        })
        .collect();
    // Saved each time, so that stopping a slow engine costs nothing but its answers.
    while let Some((name, answers)) = runs.next().await {
        recording.insert(name.to_owned(), answers);
        std::fs::write(file, serde_json::to_vec_pretty(&recording)?)?;
    }
    Ok(())
}

/// Ask one engine whatever it has not answered yet, one query after the other. Queries it
/// was never asked stay out of the recording.
async fn ask_all(
    engine: &dyn SearchEngine,
    queries: &[Query],
    mut answers: BTreeMap<String, Answer>,
) -> BTreeMap<String, Answer> {
    let mut refusals = 0;
    for q in queries {
        if answers.get(&q.query).is_some_and(|a| a.hits.is_ok()) {
            continue;
        }
        let answer = loop {
            tokio::time::sleep(PAUSE).await;
            let started = Instant::now();
            let hits = engine.search(&request(&q.query)).await.map(|r| r.results);
            let ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            match &hits {
                Err(e) if e.code == ErrorCode::RateLimited && refusals < MAX_REFUSALS => {
                    refusals += 1;
                    let wait = e.retry_after_ms.unwrap_or(60_000).min(120_000);
                    eprintln!("{} wants a break of {wait} ms", engine.name());
                    tokio::time::sleep(Duration::from_millis(wait)).await;
                }
                _ => break Answer { ms, hits },
            }
        };
        refusals = if answer.hits.is_ok() { 0 } else { refusals + 1 };
        answers.insert(q.query.clone(), answer);
        if refusals >= MAX_REFUSALS {
            eprintln!("{} refuses, not asked any further", engine.name());
            break;
        }
    }
    eprintln!(
        "{}: {} of {} recorded",
        engine.name(),
        answers.len(),
        queries.len()
    );
    answers
}

/// 1-based position of the first expected domain.
fn first_expected(hits: &[SearchHit], expect: &[String]) -> Option<usize> {
    let expected = |hit: &SearchHit| {
        let url = Url::parse(&hit.url).ok()?;
        let host = url.host_str()?.to_owned();
        let on = |domain: &String| {
            host.strip_suffix(domain.as_str())
                .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
        };
        Some(expect.iter().any(on))
    };
    hits.iter()
        .take(RESULTS)
        .position(|hit| expected(hit) == Some(true))
        .map(|i| i + 1)
}

/// Different sites among the first five.
fn sites(hits: &[SearchHit]) -> usize {
    let host = |hit: &SearchHit| Some(Url::parse(&hit.url).ok()?.host_str()?.to_owned());
    let hosts: HashSet<_> = hits.iter().take(5).filter_map(host).collect();
    hosts.len()
}

fn print_scores(name: &str, language: &str, rows: &[(&Query, &Answer)]) {
    let rows: Vec<_> = rows
        .iter()
        .filter(|(q, _)| language == "all" || q.language == language)
        .collect();
    if rows.is_empty() {
        return;
    }
    let n = rows.len() as f64;
    let (mut at_5, mut reciprocal, mut different, mut empty) = (0.0, 0.0, 0.0, 0.0);
    let mut times: Vec<u64> = rows.iter().map(|(_, a)| a.ms).collect();
    times.sort_unstable();
    for (q, answer) in &rows {
        let hits = answer.hits.as_deref().unwrap_or_default();
        empty += f64::from(u8::from(hits.is_empty()));
        different += sites(hits) as f64;
        if let Some(rank) = first_expected(hits, &q.expect) {
            at_5 += f64::from(u8::from(rank <= 5));
            reciprocal += 1.0 / rank as f64;
        }
    }
    println!(
        "{name:<12} {language:<4} {:>3} {:>6.3} {:>6.3} {:>6.2} {:>5.0}% {:>6}",
        rows.len(),
        at_5 / n,
        reciprocal / n,
        different / n,
        100.0 * empty / n,
        times[times.len() / 2],
    );
}

/// Score the recorded answers, and what the metasearch makes of them.
async fn replay(queries: &[Query], file: &Path, verbose: bool) -> Result<(), Box<dyn Error>> {
    let raw = std::fs::read(file).map_err(|e| format!("{}: {e}; run `record`", file.display()))?;
    let recording: Recording = serde_json::from_slice(&raw)?;
    // Every engine there is, for its profile; none of them is asked.
    let config = SondeConfig {
        fallback_proxies: vec![ProxyConfig::parse("http://127.0.0.1:9")?],
        searxng_url: Some(Url::parse("http://127.0.0.1:9")?),
        brave_api_key: Some("none".into()),
        serper_api_key: Some("none".into()),
        parallel_search: true,
        ..SondeConfig::default()
    };
    let all = MetaSearchEngine::with_engines(&config, fetcher(&config)?);

    let mut merged = Vec::new();
    for q in queries {
        // A new one per query: pauses after failures would depend on the order.
        let mut builder = MetaSearchEngine::builder();
        for (engine, profile) in all.engines() {
            if let Some(answers) = recording.get(engine.name()) {
                let replay = Replay {
                    engine: engine.name().to_owned(),
                    answers: answers.clone(),
                };
                builder = builder.engine(Arc::new(replay), profile.clone());
            }
        }
        let started = tokio::time::Instant::now();
        let hits = builder.build().search(&request(&q.query)).await;
        let ms = u64::try_from(started.elapsed().as_millis())?;
        merged.push(Answer {
            ms,
            hits: hits.map(|r| r.results),
        });
    }

    println!("engine       lang   n  hit@5    MRR  sites  empty     ms");
    let mut engines: Vec<(&str, Vec<_>)> = Vec::new();
    for (engine, answers) in &recording {
        let rows = queries
            .iter()
            .filter_map(|q| Some((q, answers.get(&q.query)?)));
        engines.push((engine, rows.collect()));
    }
    engines.push(("merged", queries.iter().zip(&merged).collect()));
    for (name, rows) in &engines {
        for language in ["all", "de", "en"] {
            print_scores(name, language, rows);
        }
    }
    if verbose {
        for (q, answer) in queries.iter().zip(&merged) {
            let hits = answer.hits.as_deref().unwrap_or_default();
            println!("\n{} -> {:?}", q.query, first_expected(hits, &q.expect));
            for hit in hits {
                println!("  {:.3} {} {:?}", hit.score, hit.url, hit.engines_matched);
            }
        }
    }
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    let dir = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../bench/search"));
    let path = |var, name| std::env::var_os(var).map_or_else(|| dir.join(name), PathBuf::from);
    let queries: Vec<Query> =
        serde_json::from_slice(&std::fs::read(path("QUERIES", "queries.json"))?)?;
    let file = path("RECORDING", "recorded.json");
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.split_first() {
        Some((mode, engines)) if mode == "record" => tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?
            .block_on(record(&queries, &file, engines)),
        Some((mode, rest)) if mode == "replay" => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()?
            .block_on(replay(&queries, &file, rest.iter().any(|a| a == "-v"))),
        _ => Err("usage: search_bench record [engine…] | replay [-v]".into()),
    }
}
