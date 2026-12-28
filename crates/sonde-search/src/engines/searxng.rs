use super::{Client, RawHit, api_request, json, query_with_sites};
use crate::{fusion::rrf_score, text::Language};
use serde::Deserialize;
use sonde_proto::{
    Citation, EgressTrust, ErrorCode, FetchRequest, Fetcher, SearchEngine, SearchRequest,
    SearchResponse, SearchTopic, SondeError, SondeResult, TimeRange, Url, async_trait,
};
use std::sync::Arc;

const NAME: &str = "searxng";
const MAX_QUERY_CHARS: usize = 480;

/// A SearXNG instance the operator runs. Its address comes from the configuration, so
/// it may be on localhost; the links it returns get no such trust.
#[derive(Debug, Clone)]
pub struct SearxngEngine {
    client: Client,
    endpoint: Url,
}

impl SearxngEngine {
    /// `base` is the instance's address, with or without `/search`.
    pub fn new(fetcher: Arc<dyn Fetcher>, base: &Url) -> Self {
        let mut endpoint = base.clone();
        endpoint.set_query(None);
        endpoint.set_fragment(None);
        let path = base.path().trim_end_matches('/');
        let path = path.strip_suffix("/search").unwrap_or(path);
        endpoint.set_path(&format!("{path}/search"));
        Self {
            client: Client::new(NAME, fetcher),
            endpoint,
        }
    }

    fn request(&self, req: &SearchRequest, page: u32) -> SondeResult<FetchRequest> {
        let mut url = self.endpoint.clone();
        {
            let mut q = url.query_pairs_mut();
            q.append_pair("q", &query_with_sites(req, MAX_QUERY_CHARS)?)
                .append_pair("format", "json")
                .append_pair(
                    "language",
                    match Language::detect(&req.query) {
                        Language::German => "de",
                        // English is only the lack of German markers. SearXNG can tell more.
                        Language::English => "auto",
                    },
                )
                .append_pair(
                    "categories",
                    match req.topic {
                        SearchTopic::News => "news",
                        SearchTopic::General | SearchTopic::Finance => "general",
                    },
                );
            if page > 1 {
                q.append_pair("pageno", &page.to_string());
            }
            if let Some(range) = req.time_range {
                q.append_pair(
                    "time_range",
                    match range {
                        TimeRange::Day => "day",
                        TimeRange::Week => "week",
                        TimeRange::Month => "month",
                        TimeRange::Year => "year",
                    },
                );
            }
        }
        let mut request = api_request(url, "application/json");
        request.trust = EgressTrust::Operator;
        Ok(request)
    }
}

#[derive(Deserialize)]
struct Answer {
    results: Vec<Item>,
    /// Pairs of name and reason.
    #[serde(default)]
    unresponsive_engines: Vec<Vec<serde_json::Value>>,
}
#[derive(Deserialize)]
struct Item {
    url: Option<String>,
    title: Option<String>,
    content: Option<String>,
    #[serde(rename = "publishedDate")]
    published: Option<String>,
    /// Who found it, and at which rank each.
    #[serde(default)]
    engines: Vec<String>,
    #[serde(default)]
    positions: Vec<u32>,
}

impl Item {
    fn sources(&self) -> Vec<Citation> {
        let found = self.engines.iter().zip(&self.positions);
        found
            .map(|(name, rank)| Citation {
                engine: format!("{NAME}/{name}"),
                rank: *rank,
            })
            .collect()
    }
}

/// SearXNG answers normally when its own engines are blocked, just without results.
fn nobody_answered(unresponsive: &[Vec<serde_json::Value>]) -> SondeError {
    let engines: Vec<_> = unresponsive
        .iter()
        .map(|e| {
            let part = |i: usize| e.get(i).and_then(|v| v.as_str()).unwrap_or("?");
            format!("{} ({})", part(0), part(1))
        })
        .collect();
    SondeError::new(
        ErrorCode::UpstreamFailed,
        format!(
            "SearXNG found nothing, and these of its engines did not answer: {}",
            engines.join(", ")
        ),
    )
    .with_fix("Enable other engines in the SearXNG settings.yml, or give it a proxy.")
}

fn parse(body: &[u8]) -> SondeResult<Vec<RawHit>> {
    let answer: Answer = json(NAME, body)?;
    if answer.results.is_empty() && !answer.unresponsive_engines.is_empty() {
        return Err(nobody_answered(&answer.unresponsive_engines));
    }
    let mut hits: Vec<_> = answer
        .results
        .into_iter()
        .zip(1..)
        .filter_map(|(i, listed_at)| {
            let sources = i.sources();
            // The list is grouped for display: rank 2 can come tenth.
            let votes: f64 = if sources.is_empty() {
                rrf_score(1.0, listed_at)
            } else {
                sources.iter().map(|s| rrf_score(1.0, s.rank)).sum()
            };
            let hit = RawHit {
                url: i.url?,
                title: i.title.unwrap_or_default(),
                snippet: i.content.unwrap_or_default(),
                published: i.published,
                sources,
            };
            Some((votes, hit))
        })
        .collect();
    hits.sort_by(|a, b| b.0.total_cmp(&a.0));
    Ok(hits.into_iter().map(|(_, hit)| hit).collect())
}

#[async_trait]
impl SearchEngine for SearxngEngine {
    fn name(&self) -> &str {
        NAME
    }
    async fn search(&self, req: &SearchRequest) -> SondeResult<SearchResponse> {
        let page = |number| self.request(req, number);
        self.client.run_pages(req, page, parse).await.map_err(|e| {
            if e.code == ErrorCode::Forbidden {
                e.with_fix("Add `json` to `search.formats` in the SearXNG settings.yml.")
            } else {
                e
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{MockFetcher, reply};

    const RESULTS: &str = include_str!("../../fixtures/searxng.json");

    #[tokio::test]
    async fn trusted_localhost_instance() {
        let mock = MockFetcher::new().on("localhost/sx/search", reply(200, RESULTS));
        let base = Url::parse("http://localhost:8888/sx/").unwrap();
        let mut req = SearchRequest::new("rust tokio");
        req.time_range = Some(TimeRange::Week);
        let r = SearxngEngine::new(mock.shared(), &base)
            .search(&req)
            .await
            .unwrap();
        assert_eq!(r.results.len(), 2, "answers without a link are skipped");
        assert_eq!(r.results[0].url, "https://tokio.rs/");
        assert_eq!(
            r.results[1].published_date.as_deref(),
            Some("2026-03-01T00:00:00")
        );
        let sent = &mock.requests()[0];
        assert_eq!(sent.trust, EgressTrust::Operator);
        assert_eq!(sent.url.port(), Some(8888));
        assert!(sent.url.as_str().contains("format=json"));
        assert!(sent.url.as_str().contains("time_range=week"));
        assert!(sent.url.as_str().contains("language=auto"));
        let cited: Vec<_> = r.results[0].citations.iter().map(|c| &*c.engine).collect();
        assert_eq!(cited, ["searxng", "searxng/startpage", "searxng/mojeek"]);
    }

    fn page(found: &[(&str, &[&str], &[u32])]) -> String {
        let results: Vec<_> = found
            .iter()
            .map(|(url, engines, positions)| {
                serde_json::json!({
                    "url": url, "title": "t", "content": "c",
                    "engines": engines, "positions": positions,
                })
            })
            .collect();
        serde_json::json!({ "results": results, "unresponsive_engines": [["x", "CAPTCHA"]] })
            .to_string()
    }
    async fn ask(mock: &MockFetcher, req: &SearchRequest) -> SondeResult<SearchResponse> {
        let base = Url::parse("http://localhost:8888").unwrap();
        SearxngEngine::new(mock.shared(), &base).search(req).await
    }

    #[tokio::test]
    async fn results_are_ordered_by_rank_and_agreement() {
        let body = page(&[
            ("https://first.com/", &["a"], &[1]),
            ("https://fourth.com/", &["a"], &[4]),
            ("https://second.com/", &["a"], &[2]),
            ("https://both.com/", &["a", "b"], &[3, 5]),
        ]);
        let mock = MockFetcher::new().on("localhost", reply(200, &body));
        let mut req = SearchRequest::new("öffnungszeiten");
        req.max_results = 3;
        let r = ask(&mock, &req).await.unwrap();
        let urls: Vec<_> = r.results.iter().map(|h| h.url.as_str()).collect();
        assert_eq!(
            urls,
            [
                "https://both.com/",
                "https://first.com/",
                "https://second.com/"
            ]
        );
        assert!(mock.requests()[0].url.as_str().contains("language=de"));
    }

    #[tokio::test]
    async fn an_instance_without_a_working_engine_says_so() {
        let mock = MockFetcher::new().on("localhost", reply(200, &page(&[])));
        let e = ask(&mock, &SearchRequest::new("x")).await.unwrap_err();
        assert!(e.message.contains("x (CAPTCHA)"), "{}", e.message);
        assert!(e.fix.is_some());
        let mock = MockFetcher::new().on("localhost", reply(200, r#"{"results":[]}"#));
        let r = ask(&mock, &SearchRequest::new("x")).await.unwrap();
        assert!(r.results.is_empty());
    }

    #[tokio::test]
    async fn further_pages_only_when_the_first_is_too_short() {
        let urls: Vec<_> = (0..20).map(|i| format!("https://site{i}.com/")).collect();
        let found: Vec<_> = urls
            .iter()
            .zip(1..)
            .map(|(u, rank)| (u.as_str(), &["a"][..], [rank]))
            .collect();
        let found: Vec<_> = found.iter().map(|(u, e, r)| (*u, *e, &r[..])).collect();
        let mock = MockFetcher::new().on("localhost", reply(200, &page(&found)));
        let mut req = SearchRequest::new("x");
        req.max_results = 20;
        assert_eq!(ask(&mock, &req).await.unwrap().results.len(), 20);
        assert_eq!(mock.requests().len(), 1);

        // The same page again brings nothing new and ends it.
        req.max_results = 50;
        assert_eq!(ask(&mock, &req).await.unwrap().results.len(), 20);
        let sent = mock.requests();
        assert_eq!(sent.len(), 3);
        assert!(sent[2].url.as_str().contains("pageno=2"));
    }

    #[tokio::test]
    async fn disabled_json_explains_the_fix() {
        let mock = MockFetcher::new().on("localhost", reply(403, "Forbidden"));
        let base = Url::parse("http://localhost:8888/search").unwrap();
        let engine = SearxngEngine::new(mock.shared(), &base);
        assert_eq!(engine.endpoint.path(), "/search");
        let e = engine.search(&SearchRequest::new("x")).await.unwrap_err();
        assert!(e.fix.unwrap().contains("search.formats"));
    }
}
