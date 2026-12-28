use super::{Client, RawHit, api_request, json, query_with_sites};
use serde::Deserialize;
use sonde_proto::{
    EgressTrust, ErrorCode, Fetcher, SearchEngine, SearchRequest, SearchResponse, SearchTopic,
    SondeResult, TimeRange, Url, async_trait,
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

    fn request_url(&self, req: &SearchRequest) -> SondeResult<Url> {
        let mut url = self.endpoint.clone();
        {
            let mut q = url.query_pairs_mut();
            q.append_pair("q", &query_with_sites(req, MAX_QUERY_CHARS)?)
                .append_pair("format", "json")
                .append_pair("language", "auto")
                .append_pair(
                    "categories",
                    match req.topic {
                        SearchTopic::News => "news",
                        SearchTopic::General | SearchTopic::Finance => "general",
                    },
                );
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
        Ok(url)
    }
}

#[derive(Deserialize)]
struct Answer {
    results: Vec<Item>,
}
#[derive(Deserialize)]
struct Item {
    url: Option<String>,
    title: Option<String>,
    content: Option<String>,
    #[serde(rename = "publishedDate")]
    published: Option<String>,
}

fn parse(body: &[u8]) -> SondeResult<Vec<RawHit>> {
    let answer: Answer = json(NAME, body)?;
    Ok(answer
        .results
        .into_iter()
        .filter_map(|i| {
            Some(RawHit {
                url: i.url?,
                title: i.title.unwrap_or_default(),
                snippet: i.content.unwrap_or_default(),
                published: i.published,
            })
        })
        .collect())
}

#[async_trait]
impl SearchEngine for SearxngEngine {
    fn name(&self) -> &str {
        NAME
    }
    async fn search(&self, req: &SearchRequest) -> SondeResult<SearchResponse> {
        let mut request = api_request(self.request_url(req)?, "application/json");
        request.trust = EgressTrust::Operator;
        self.client.run(req, request, parse).await.map_err(|e| {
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
