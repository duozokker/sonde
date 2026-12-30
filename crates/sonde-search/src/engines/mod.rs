//! One adapter per search backend. All traffic goes through the shared [`Fetcher`].

mod arxiv;
mod bing;
mod brave;
mod duckduckgo;
mod github;
mod parallel;
mod searxng;
mod serper;
mod startpage;
pub(crate) mod tonline;
mod wikipedia;
mod yahoo;

pub use arxiv::ArxivEngine;
pub use bing::BingHtmlEngine;
pub use brave::BraveApiEngine;
pub use duckduckgo::DuckDuckGoHtmlEngine;
pub use github::GitHubSearchEngine;
pub use parallel::ParallelEngine;
pub use searxng::SearxngEngine;
pub use serper::SerperApiEngine;
pub use startpage::StartpageHtmlEngine;
pub use tonline::TonlineEngine;
pub use wikipedia::WikipediaEngine;
pub use yahoo::YahooHtmlEngine;

use crate::{
    canonical::{DomainFilter, canonicalize_url, clean_url},
    passage,
    relevance::Coverage,
    text,
};
use scraper::Selector;
use serde::de::DeserializeOwned;
use sonde_proto::{
    BrowserProfile, Bytes, ChallengeKind, Citation, ErrorCode, FetchRequest, FetchResponse,
    Fetcher, SearchHit, SearchRequest, SearchResponse, SondeError, SondeResult, TimeRange, Url,
};
use std::{
    collections::HashSet,
    fmt,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;

const TIMEOUT_MS: u64 = 10_000;
const MAX_BYTES: usize = 4 * 1024 * 1024;
/// A page with fewer new results than this is the last one.
const FULL_PAGE: usize = 5;
const MAX_PAGES: u32 = 3;
/// Time for a further page, and how early the page before it has to be there. Together
/// well below the time limit of a basic search, which would discard the first page too.
const NEXT_PAGE: Duration = Duration::from_millis(1500);
/// Larger answers take milliseconds to parse, which would stall an async worker.
const MAX_INLINE_PARSE: usize = 32 * 1024;
/// Keeps a burst of searches from claiming a thread per answer.
static PARSERS: Semaphore = Semaphore::const_new(4);
const API_USER_AGENT: &str = concat!("sonde/", env!("CARGO_PKG_VERSION"), " (self-hosted search)");

/// What an engine's page or JSON says about one result, before cleaning.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct RawHit {
    title: String,
    url: String,
    snippet: String,
    published: Option<String>,
    /// For an engine that asks others: who found it, and at which rank.
    sources: Vec<Citation>,
}

#[derive(Clone)]
struct Client {
    engine: &'static str,
    fetcher: Arc<dyn Fetcher>,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.engine)
    }
}

/// Request for an HTML page, sent like a browser would.
fn page_request(url: Url) -> FetchRequest {
    FetchRequest {
        timeout_ms: TIMEOUT_MS,
        max_bytes: MAX_BYTES,
        max_redirects: 3,
        ..FetchRequest::new(url)
    }
}

/// Request for a documented API. Does not follow redirects, so keys stay with their host.
fn api_request(url: Url, accept: &str) -> FetchRequest {
    let mut req = page_request(url);
    req.profile = BrowserProfile::Raw;
    req.max_redirects = 0;
    req.headers.push("Accept", accept);
    req.headers.push("User-Agent", API_USER_AGENT);
    req
}

impl Client {
    fn new(engine: &'static str, fetcher: Arc<dyn Fetcher>) -> Self {
        Self { engine, fetcher }
    }

    /// Fetch, parse, clean and filter.
    async fn run(
        &self,
        req: &SearchRequest,
        fetch: FetchRequest,
        parse: Parser,
    ) -> SondeResult<SearchResponse> {
        let started = Instant::now();
        let raw = self.raw_hits(fetch, parse).await?;
        self.response(req, raw, started)
    }

    /// Like [`Self::run`], for engines whose first page can be too short for
    /// `max_results`. `page` gets the 1-based page number.
    async fn run_pages(
        &self,
        req: &SearchRequest,
        page: impl Fn(u32) -> SondeResult<FetchRequest>,
        parse: Parser,
    ) -> SondeResult<SearchResponse> {
        let started = Instant::now();
        let mut raw = self.raw_hits(page(1)?, parse).await?;
        let mut seen: HashSet<_> = raw
            .iter()
            .filter_map(|h| canonicalize_url(&h.url))
            .collect();
        let mut new = raw.len();
        for number in 2..=MAX_PAGES {
            if raw.len() >= req.max_results || new < FULL_PAGE || started.elapsed() > NEXT_PAGE {
                break;
            }
            let mut fetch = page(number)?;
            fetch.timeout_ms = u64::try_from(NEXT_PAGE.as_millis()).unwrap_or(TIMEOUT_MS);
            // What is there already is worth more than the reason why there is no more.
            let Ok(more) = self.raw_hits(fetch, parse).await else {
                break;
            };
            let before = raw.len();
            let offset = u32::try_from(before).unwrap_or(u32::MAX);
            raw.extend(more.into_iter().filter_map(|mut hit| {
                for source in &mut hit.sources {
                    source.rank = source.rank.saturating_add(offset);
                }
                seen.insert(canonicalize_url(&hit.url)?).then_some(hit)
            }));
            new = raw.len() - before;
        }
        self.response(req, raw, started)
    }

    async fn raw_hits(&self, fetch: FetchRequest, parse: Parser) -> SondeResult<Vec<RawHit>> {
        let resp = self.fetcher.fetch(fetch).await?;
        if !(200..300).contains(&resp.status) {
            return Err(self.status_error(&resp));
        }
        // Result pages about captchas can look like one, so readable results win over
        // the verdict.
        match parse_answer(resp.body.clone(), parse).await {
            Ok(raw) if !raw.is_empty() => Ok(raw),
            _ if resp.challenge.is_blocked()
                && resp.challenge.kind != ChallengeKind::EmptySpaShell =>
            {
                Err(resp.challenge.to_error())
            }
            other => other,
        }
    }

    /// Clean, filter and number what an engine found.
    fn response(
        &self,
        req: &SearchRequest,
        raw: Vec<RawHit>,
        started: Instant,
    ) -> SondeResult<SearchResponse> {
        let filter = DomainFilter::new(&req.include_domains, &req.exclude_domains)?;
        let words = Coverage::of(&req.query);
        let results: Vec<SearchHit> = raw
            .into_iter()
            .filter_map(|raw| Some((clean_url(&raw.url)?, raw)))
            .zip(1u32..)
            .filter(|((url, _), _)| filter.allows(url))
            .take(req.max_results)
            .map(|((url, raw), rank)| SearchHit {
                title: match text::title(&raw.title) {
                    t if t.is_empty() => url.host_str().unwrap_or_default().to_owned(),
                    t => t,
                },
                url: url.into(),
                snippet: passage::best(&words, &raw.snippet, "", text::SNIPPET_CHARS)
                    .filter(|_| raw.snippet.chars().count() > text::SNIPPET_CHARS)
                    .unwrap_or_else(|| text::snippet(&raw.snippet)),
                score: 1.0 / f64::from(rank),
                engine: self.engine.to_owned(),
                engines_matched: vec![self.engine.to_owned()],
                published_date: raw.published.as_deref().and_then(text::date),
                citations: std::iter::once(Citation {
                    engine: self.engine.to_owned(),
                    rank,
                })
                .chain(raw.sources)
                .collect(),
                ..SearchHit::default()
            })
            .collect();
        Ok(SearchResponse {
            query: req.query.clone(),
            results,
            engines_used: vec![self.engine.to_owned()],
            engines_failed: Vec::new(),
            response_time_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            ..SearchResponse::default()
        })
    }

    fn status_error(&self, resp: &FetchResponse) -> SondeError {
        let number = |name: &str| {
            resp.headers
                .get(name)
                .and_then(|v| v.trim().parse::<i64>().ok())
        };
        let quota_spent = number("x-ratelimit-remaining") == Some(0);
        let status = resp.status;
        if status == 429 || (status == 403 && quota_spent) {
            let reset = number("x-ratelimit-reset").filter(|_| quota_spent);
            let left = reset.map(|at| at.saturating_sub(chrono::Utc::now().timestamp()));
            let left = left.and_then(|s| u64::try_from(s).ok());
            let said = sonde_proto::retry_after(&resp.headers).or(left.map(Duration::from_secs));
            let wait = said.unwrap_or_else(|| sonde_proto::pause_after_429(&resp.headers));
            let mut error = SondeError::slow_down(wait);
            error.message = format!("{} is rate limiting", self.engine);
            return error;
        }
        if resp.challenge.is_blocked() && resp.challenge.kind != ChallengeKind::EmptySpaShell {
            return resp.challenge.to_error();
        }
        let code = match status {
            401 => ErrorCode::Unauthorized,
            403 => ErrorCode::Forbidden,
            _ => ErrorCode::UpstreamFailed,
        };
        SondeError::new(code, format!("{} answered HTTP {status}", self.engine))
    }
}

type Parser = fn(&[u8]) -> SondeResult<Vec<RawHit>>;

/// Run `parse` here, or on the blocking pool if the answer is large.
async fn parse_answer(body: Bytes, parse: Parser) -> SondeResult<Vec<RawHit>> {
    if body.len() <= MAX_INLINE_PARSE {
        return parse(&body);
    }
    let gone = || SondeError::internal("could not parse a search answer");
    let turn = PARSERS.acquire().await.map_err(|_| gone())?;
    tokio::task::spawn_blocking(move || {
        let _turn = turn;
        parse(&body)
    })
    .await
    .map_err(|_| gone())?
}

/// Split off the date some result pages put before the text: `19 Oct 2026 ... The text`.
fn dated(snippet: String) -> (Option<String>, String) {
    let snippet = snippet.replace('\u{a0}', " ");
    let parts = [" ... ", " · "].iter().find_map(|s| snippet.split_once(s));
    if let Some((head, rest)) = parts.filter(|(head, _)| head.trim().len() <= 14) {
        let head = head.trim().replace("Sept", "Sep");
        let date = text::date(&head.replacen(". ", " ", 1)).unwrap_or_default();
        if chrono::NaiveDate::parse_from_str(&date, "%Y-%m-%d").is_ok() {
            return (Some(date), rest.to_owned());
        }
    }
    (None, snippet)
}

fn unreadable(engine: &str) -> SondeError {
    SondeError::new(
        ErrorCode::UpstreamFailed,
        format!("{engine} answered with an unknown page layout"),
    )
}

/// The parser's own message can quote the input, so only the position is kept.
fn json<T: DeserializeOwned>(engine: &str, body: &[u8]) -> SondeResult<T> {
    serde_json::from_slice(body).map_err(|e| {
        SondeError::new(
            ErrorCode::UpstreamFailed,
            format!(
                "{engine} answered with unexpected JSON (line {}, column {})",
                e.line(),
                e.column()
            ),
        )
    })
}

fn selector(css: &str) -> Selector {
    Selector::parse(css).expect("static selector")
}

/// The query plus `site:` operators, at most `max_chars` long. Filters that do not fit
/// are still applied to the results.
fn query_with_sites(req: &SearchRequest, max_chars: usize) -> SondeResult<String> {
    let filter = DomainFilter::new(&req.include_domains, &req.exclude_domains)?;
    let mut query: String = req.query.chars().take(max_chars).collect();
    let mut left = max_chars - query.chars().count();
    let mut sites = String::new();
    for domain in filter.include() {
        let part = if sites.is_empty() {
            format!("site:{domain}")
        } else {
            format!(" OR site:{domain}")
        };
        // Three more for the space and the parentheses.
        if part.len() + 3 > left {
            break;
        }
        left -= part.len();
        sites.push_str(&part);
    }
    if sites.contains(" OR ") {
        query.push_str(&format!(" ({sites})"));
    } else if !sites.is_empty() {
        query.push_str(&format!(" {sites}"));
    }
    left = max_chars.saturating_sub(query.chars().count());
    for domain in filter.exclude() {
        let part = format!(" -site:{domain}");
        if part.len() > left {
            break;
        }
        left -= part.len();
        query.push_str(&part);
    }
    Ok(query)
}

/// The same for engines that pass a question on to Google and refuse an address that sends
/// `site:` twice: a domain in quotes finds its pages too, since Google shows the address with
/// every result. Others that come along are dropped later, as are excluded domains.
fn query_with_quoted_sites(req: &SearchRequest, max_chars: usize) -> SondeResult<String> {
    let filter = DomainFilter::new(&req.include_domains, &[])?;
    let mut query: String = req.query.chars().take(max_chars).collect();
    let mut sites = String::new();
    for domain in filter.include() {
        let or = if sites.is_empty() { "" } else { " OR " };
        let part = format!("{or}\"{domain}\"");
        // Three more for the space and the parentheses.
        if query.chars().count() + sites.len() + part.len() + 3 > max_chars {
            break;
        }
        sites.push_str(&part);
    }
    if sites.contains(" OR ") {
        query.push_str(&format!(" ({sites})"));
    } else if !sites.is_empty() {
        query.push_str(&format!(" {sites}"));
    }
    Ok(query)
}

/// The first day that `published_after` or `time_range` allows, for engines that take a date.
fn after(req: &SearchRequest) -> Option<chrono::NaiveDate> {
    let days = req.time_range.map(|range| match range {
        TimeRange::Day => 1,
        TimeRange::Week => 7,
        TimeRange::Month => 31,
        TimeRange::Year => 366,
    });
    let range = days.map(|days| chrono::Utc::now() - chrono::Duration::days(days));
    let first = range.max(req.published_after)?;
    Some(first.date_naive())
}

fn static_url(url: &str) -> Url {
    Url::parse(url).expect("static URL")
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn a_429_says_how_long_to_wait() {
        let client = Client::new("some", crate::testing::MockFetcher::new().shared());
        let wait = |headers: &[(&str, &str)]| {
            let mut resp = crate::testing::reply(429, "");
            resp.headers = headers.iter().copied().collect();
            let error = client.status_error(&resp);
            assert_eq!(error.code, ErrorCode::RateLimited);
            error.retry_after_ms.unwrap()
        };
        assert_eq!(wait(&[]), 60_000);
        assert_eq!(
            wait(&[("Retry-After", "soon"), ("Retry-After", "7")]),
            7_000
        );
        let reset = (chrono::Utc::now().timestamp() + 900).to_string();
        let spent = [
            ("x-ratelimit-remaining", "0"),
            ("x-ratelimit-reset", &reset),
        ];
        assert!((890_000..=900_000).contains(&wait(&spent)));
        assert_eq!(wait(&[spent[0], spent[1], ("Retry-After", "7")]), 7_000);
        let date = (chrono::Utc::now() + chrono::TimeDelta::seconds(90)).to_rfc2822();
        assert!((80_000..=90_000).contains(&wait(&[("Retry-After", &date)])));
    }

    #[tokio::test]
    async fn only_large_answers_leave_the_async_worker() {
        fn thread(_: &[u8]) -> SondeResult<Vec<RawHit>> {
            let title = format!("{:?}", std::thread::current().id());
            Ok(vec![RawHit {
                title,
                ..RawHit::default()
            }])
        }
        let here = thread(b"").unwrap();
        for (size, inline) in [(MAX_INLINE_PARSE, true), (MAX_INLINE_PARSE + 1, false)] {
            let got = parse_answer(vec![b' '; size].into(), thread).await.unwrap();
            assert_eq!(got == here, inline, "{size} bytes");
        }
    }

    #[test]
    fn site_operators() {
        let mut req = SearchRequest::new("tokio");
        assert_eq!(query_with_sites(&req, 400).unwrap(), "tokio");
        req.include_domains = vec!["docs.rs".into()];
        assert_eq!(query_with_sites(&req, 400).unwrap(), "tokio site:docs.rs");
        req.include_domains.push("tokio.rs".into());
        req.exclude_domains = vec!["old.docs.rs".into()];
        assert_eq!(
            query_with_sites(&req, 400).unwrap(),
            "tokio (site:docs.rs OR site:tokio.rs) -site:old.docs.rs"
        );
        assert_eq!(
            query_with_quoted_sites(&req, 400).unwrap(),
            r#"tokio ("docs.rs" OR "tokio.rs")"#
        );
        req.include_domains = vec!["a.com OR site:evil.com".into()];
        assert!(query_with_sites(&req, 400).is_err());
        assert!(query_with_quoted_sites(&req, 400).is_err());
    }

    proptest! {
        #[test]
        fn query_never_exceeds_the_budget(
            query in ".{0,60}", sites in prop::collection::vec("[a-z]{1,20}\\.com", 0..8), max in 1usize..120,
        ) {
            let mut req = SearchRequest::new(query);
            req.exclude_domains = sites.iter().map(|s| format!("x{s}")).collect();
            req.include_domains = sites;
            prop_assert!(query_with_sites(&req, max).unwrap().chars().count() <= max);
            prop_assert!(query_with_quoted_sites(&req, max).unwrap().chars().count() <= max);
        }
    }
}
