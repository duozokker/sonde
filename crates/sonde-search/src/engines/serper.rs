use super::{Client, RawHit, api_request, json, query_with_sites, static_url};
use crate::text::Language;
use serde::Deserialize;
use sonde_proto::{
    EgressTrust, ErrorCode, Fetcher, HttpMethod, SearchEngine, SearchRequest, SearchResponse,
    SearchTopic, Secret, SondeResult, TimeRange, async_trait,
};
use std::sync::Arc;

const NAME: &str = "serper";
const MAX_QUERY_CHARS: usize = 1000;

/// Google results through serper.dev. Needs a key.
#[derive(Debug, Clone)]
pub struct SerperApiEngine {
    client: Client,
    key: Secret,
}

impl SerperApiEngine {
    pub fn new(fetcher: Arc<dyn Fetcher>, key: Secret) -> Self {
        Self {
            client: Client::new(NAME, fetcher),
            key,
        }
    }
}

fn payload(req: &SearchRequest) -> SondeResult<String> {
    let (language, country) = match Language::detect(&req.query) {
        Language::English => ("en", "us"),
        Language::German => ("de", "de"),
    };
    let mut body = serde_json::json!({
        "q": query_with_sites(req, MAX_QUERY_CHARS)?,
        // More than ten results cost extra credits.
        "num": req.max_results.clamp(10, 100),
        "hl": language,
        "gl": country,
    });
    if let Some(range) = req.time_range {
        body["tbs"] = match range {
            TimeRange::Day => "qdr:d",
            TimeRange::Week => "qdr:w",
            TimeRange::Month => "qdr:m",
            TimeRange::Year => "qdr:y",
        }
        .into();
    }
    Ok(body.to_string())
}

#[derive(Deserialize)]
struct Answer {
    #[serde(default)]
    organic: Vec<Item>,
    #[serde(default)]
    news: Vec<Item>,
}
#[derive(Deserialize)]
struct Item {
    title: String,
    link: String,
    snippet: Option<String>,
    date: Option<String>,
}

fn parse(body: &[u8]) -> SondeResult<Vec<RawHit>> {
    let answer: Answer = json(NAME, body)?;
    Ok(answer
        .organic
        .into_iter()
        .chain(answer.news)
        .map(|i| RawHit {
            title: i.title,
            url: i.link,
            snippet: i.snippet.unwrap_or_default(),
            published: i.date,
            ..RawHit::default()
        })
        .collect())
}

#[async_trait]
impl SearchEngine for SerperApiEngine {
    fn name(&self) -> &str {
        NAME
    }
    async fn search(&self, req: &SearchRequest) -> SondeResult<SearchResponse> {
        let url = static_url(if req.topic == SearchTopic::News {
            "https://google.serper.dev/news"
        } else {
            "https://google.serper.dev/search"
        });
        let mut request = api_request(url, "application/json");
        request.method = HttpMethod::Post;
        request.body = Some(payload(req)?.into());
        request.headers.push("Content-Type", "application/json");
        request.headers.push("X-API-KEY", self.key.expose());
        // Counted by the key, not with what is asked for as a visitor.
        request.trust = EgressTrust::Operator;
        self.client.run(req, request, parse).await.map_err(|e| {
            if matches!(e.code, ErrorCode::Unauthorized | ErrorCode::Forbidden) {
                e.with_fix("Check SONDE_SERPER_API_KEY and its remaining credits.")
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

    const RESULTS: &str = include_str!("../../fixtures/serper.json");

    #[tokio::test]
    async fn organic_results_and_key_handling() {
        let mock = MockFetcher::new().on("google.serper.dev/search", reply(200, RESULTS));
        let engine = SerperApiEngine::new(mock.shared(), "sk-serper".into());
        let mut req = SearchRequest::new("tokio \"runtime\"");
        req.exclude_domains = vec!["reddit.com".into()];
        req.time_range = Some(TimeRange::Day);
        let r = engine.search(&req).await.unwrap();
        assert_eq!(r.results.len(), 2, "excluded even if the engine returns it");
        assert_eq!(r.results[0].published_date.as_deref(), Some("2026-01-05"));
        assert_eq!(r.results[1].citations[0].rank, 3, "original position");

        let sent = &mock.requests()[0];
        assert_eq!(sent.headers.get("x-api-key"), Some("sk-serper"));
        assert_eq!(sent.max_redirects, 0);
        assert_eq!(sent.trust, EgressTrust::Operator);
        let body: serde_json::Value =
            serde_json::from_str(sent.body.as_ref().unwrap().expose()).unwrap();
        assert_eq!(body["q"], "tokio \"runtime\" -site:reddit.com");
        assert_eq!(body["tbs"], "qdr:d");
        assert!(!format!("{engine:?} {sent:?}").contains("sk-serper"));
    }

    #[tokio::test]
    async fn news() {
        let body = r#"{"news":[{"title":"T","link":"https://n.com/1","date":"3 hours ago"}]}"#;
        let mock = MockFetcher::new().on("google.serper.dev/news", reply(200, body));
        let mut req = SearchRequest::new("x");
        req.topic = SearchTopic::News;
        let r = SerperApiEngine::new(mock.shared(), "k".into())
            .search(&req)
            .await
            .unwrap();
        assert_eq!(r.results[0].published_date.as_deref(), Some("3 hours ago"));
    }
}
