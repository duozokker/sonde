//! One adapter per search backend. All traffic goes through the shared [`Fetcher`].

mod arxiv;
mod bing;
mod brave;
mod duckduckgo;
mod github;
mod searxng;
mod serper;
mod startpage;
mod wikipedia;

pub use arxiv::ArxivEngine;
pub use bing::BingHtmlEngine;
pub use brave::BraveApiEngine;
pub use duckduckgo::DuckDuckGoHtmlEngine;
pub use github::GitHubSearchEngine;
pub use searxng::SearxngEngine;
pub use serper::SerperApiEngine;
pub use startpage::StartpageHtmlEngine;
pub use wikipedia::WikipediaEngine;

use crate::{
    canonical::{DomainFilter, clean_url},
    text,
};
use scraper::Selector;
use serde::de::DeserializeOwned;
use sonde_proto::{
    BrowserProfile, Bytes, ChallengeKind, Citation, ErrorCode, FetchRequest, FetchResponse,
    Fetcher, SearchHit, SearchRequest, SearchResponse, SondeError, SondeResult, Url,
};
use std::{fmt, sync::Arc, time::Instant};
use tokio::sync::Semaphore;

const TIMEOUT_MS: u64 = 10_000;
const MAX_BYTES: usize = 4 * 1024 * 1024;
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
        let filter = DomainFilter::new(&req.include_domains, &req.exclude_domains)?;
        let resp = self.fetcher.fetch(fetch).await?;
        if !(200..300).contains(&resp.status) {
            return Err(self.status_error(&resp));
        }
        // Result pages about captchas can look like one, so readable results win over
        // the verdict.
        let raw = match parse_answer(resp.body.clone(), parse).await {
            Ok(raw) if !raw.is_empty() => raw,
            _ if resp.challenge.is_blocked()
                && resp.challenge.kind != ChallengeKind::EmptySpaShell =>
            {
                return Err(resp.challenge.to_error());
            }
            other => other?,
        };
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
                snippet: text::snippet(&raw.snippet),
                score: 1.0 / f64::from(rank),
                engine: self.engine.to_owned(),
                engines_matched: vec![self.engine.to_owned()],
                published_date: raw.published.as_deref().and_then(text::date),
                citations: vec![Citation {
                    engine: self.engine.to_owned(),
                    rank,
                }],
                raw_content: None,
            })
            .collect();
        Ok(SearchResponse {
            query: req.query.clone(),
            results,
            engines_used: vec![self.engine.to_owned()],
            engines_failed: Vec::new(),
            response_time_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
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
            let wait_s = number("retry-after").or_else(|| {
                let reset = number("x-ratelimit-reset").filter(|_| quota_spent)?;
                Some(reset.saturating_sub(chrono::Utc::now().timestamp()))
            });
            let error = SondeError::new(
                ErrorCode::RateLimited,
                format!("{} is rate limiting", self.engine),
            );
            return match wait_s.and_then(|s| u64::try_from(s).ok()) {
                Some(s) => error.with_retry_after_ms(s.saturating_mul(1000)),
                None => error,
            };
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

fn static_url(url: &str) -> Url {
    Url::parse(url).expect("static URL")
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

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
        req.include_domains = vec!["a.com OR site:evil.com".into()];
        assert!(query_with_sites(&req, 400).is_err());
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
        }
    }
}
