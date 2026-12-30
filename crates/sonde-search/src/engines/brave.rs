use super::{Client, RawHit, api_request, json, query_with_sites, static_url};
use crate::text::{Language, strip_html};
use serde::Deserialize;
use sonde_proto::{
    EgressTrust, ErrorCode, Fetcher, SearchEngine, SearchRequest, SearchResponse, SearchTopic,
    Secret, SondeResult, TimeRange, Url, async_trait,
};
use std::sync::Arc;

const NAME: &str = "brave";
/// Limits of the API.
const MAX_QUERY_CHARS: usize = 400;
const MAX_RESULTS: usize = 20;

/// Brave Search API. Needs a key.
#[derive(Debug, Clone)]
pub struct BraveApiEngine {
    client: Client,
    key: Secret,
}

impl BraveApiEngine {
    pub fn new(fetcher: Arc<dyn Fetcher>, key: Secret) -> Self {
        Self {
            client: Client::new(NAME, fetcher),
            key,
        }
    }
}

fn request_url(req: &SearchRequest) -> SondeResult<Url> {
    let mut url = static_url(if req.topic == SearchTopic::News {
        "https://api.search.brave.com/res/v1/news/search"
    } else {
        "https://api.search.brave.com/res/v1/web/search"
    });
    {
        let mut q = url.query_pairs_mut();
        q.append_pair("q", &query_with_sites(req, MAX_QUERY_CHARS)?)
            .append_pair("count", &req.max_results.clamp(1, MAX_RESULTS).to_string())
            .append_pair("search_lang", Language::detect(&req.query).code());
        if let Some(range) = req.time_range {
            q.append_pair(
                "freshness",
                match range {
                    TimeRange::Day => "pd",
                    TimeRange::Week => "pw",
                    TimeRange::Month => "pm",
                    TimeRange::Year => "py",
                },
            );
        }
    }
    Ok(url)
}

/// Web results sit in `web.results`, news results at the top level.
#[derive(Deserialize)]
struct Answer {
    web: Option<Results>,
    #[serde(default)]
    results: Vec<Item>,
}
#[derive(Deserialize)]
struct Results {
    #[serde(default)]
    results: Vec<Item>,
}
#[derive(Deserialize)]
struct Item {
    title: String,
    url: String,
    description: Option<String>,
    page_age: Option<String>,
    age: Option<String>,
}

fn parse(body: &[u8]) -> SondeResult<Vec<RawHit>> {
    let answer: Answer = json(NAME, body)?;
    let items = answer.web.map_or(answer.results, |w| w.results);
    Ok(items
        .into_iter()
        .map(|i| RawHit {
            title: strip_html(&i.title),
            url: i.url,
            snippet: strip_html(&i.description.unwrap_or_default()),
            published: i.page_age.or(i.age),
            ..RawHit::default()
        })
        .collect())
}

#[async_trait]
impl SearchEngine for BraveApiEngine {
    fn name(&self) -> &str {
        NAME
    }
    async fn search(&self, req: &SearchRequest) -> SondeResult<SearchResponse> {
        let mut request = api_request(request_url(req)?, "application/json");
        request
            .headers
            .push("X-Subscription-Token", self.key.expose());
        // Counted by the key, not with what is asked for as a visitor.
        request.trust = EgressTrust::Operator;
        self.client.run(req, request, parse).await.map_err(|e| {
            if matches!(e.code, ErrorCode::Unauthorized | ErrorCode::Forbidden) {
                e.with_fix("Check SONDE_BRAVE_API_KEY.")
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

    const WEB: &str = include_str!("../../fixtures/brave.json");
    const NEWS: &str = r#"{"type":"news","results":[{"title":"Rust 2.0","url":"https://news.com/r",
        "description":"Out now","age":"2 hours ago","page_age":"2026-12-28T08:00:00"}]}"#;

    #[tokio::test]
    async fn web_results_and_key_handling() {
        let mock = MockFetcher::new().on("api.search.brave.com/res/v1/web", reply(200, WEB));
        let engine = BraveApiEngine::new(mock.shared(), "sk-brave".into());
        let mut req = SearchRequest::new("tokio");
        req.time_range = Some(TimeRange::Year);
        let r = engine.search(&req).await.unwrap();
        assert_eq!(r.results[0].title, "Tokio - An asynchronous Rust runtime");
        assert_eq!(
            r.results[0].snippet,
            "Tokio is a runtime for writing reliable & fast apps."
        );
        assert_eq!(
            r.results[0].published_date.as_deref(),
            Some("2025-11-05T13:21:09")
        );
        let sent = &mock.requests()[0];
        assert_eq!(sent.headers.get("x-subscription-token"), Some("sk-brave"));
        assert_eq!(sent.max_redirects, 0, "the key must not follow redirects");
        assert_eq!(sent.trust, EgressTrust::Operator);
        assert!(sent.url.as_str().contains("freshness=py"));
        assert!(!format!("{engine:?} {sent:?}").contains("sk-brave"));
    }

    #[tokio::test]
    async fn news_and_bad_keys() {
        let mock = MockFetcher::new().on("/res/v1/news/search", reply(200, NEWS));
        let mut req = SearchRequest::new("rust");
        req.topic = SearchTopic::News;
        let r = BraveApiEngine::new(mock.shared(), "k".into())
            .search(&req)
            .await
            .unwrap();
        assert_eq!(r.results[0].url, "https://news.com/r");

        let mock = MockFetcher::new().on("brave", reply(401, "{}"));
        let e = BraveApiEngine::new(mock.shared(), "k".into())
            .search(&req)
            .await
            .unwrap_err();
        assert_eq!(e.code, ErrorCode::Unauthorized);
        assert!(e.fix.unwrap().contains("SONDE_BRAVE_API_KEY"));
    }
}
