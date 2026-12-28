use super::{Client, RawHit, api_request, json, static_url};
use crate::text;
use serde::Deserialize;
use sonde_proto::{
    Fetcher, SearchEngine, SearchRequest, SearchResponse, SondeResult, TimeRange, Url, async_trait,
};
use std::sync::Arc;

const NAME: &str = "github";
/// GitHub rejects longer searches.
const MAX_QUERY_CHARS: usize = 200;

/// GitHub repository search. Works without a key, at ten requests per minute.
/// `published_date` is the last push.
#[derive(Debug, Clone)]
pub struct GitHubSearchEngine {
    client: Client,
}

impl GitHubSearchEngine {
    pub fn new(fetcher: Arc<dyn Fetcher>) -> Self {
        Self {
            client: Client::new(NAME, fetcher),
        }
    }
}

fn request_url(req: &SearchRequest, today: chrono::NaiveDate) -> Url {
    // GitHub requires every word, so filler words would hide good matches.
    let terms = text::terms(&req.query).join(" ");
    let mut query: String = if terms.is_empty() { &req.query } else { &terms }
        .chars()
        .take(MAX_QUERY_CHARS)
        .collect();
    if let Some(range) = req.time_range {
        let days = match range {
            TimeRange::Day => 1,
            TimeRange::Week => 7,
            TimeRange::Month => 31,
            TimeRange::Year => 366,
        };
        let since = today - chrono::Duration::days(days);
        query.push_str(&format!(" pushed:>={since}"));
    }
    let mut url = static_url("https://api.github.com/search/repositories");
    url.query_pairs_mut()
        .append_pair("q", &query)
        .append_pair("per_page", &req.max_results.clamp(1, 100).to_string());
    url
}

#[derive(Deserialize)]
struct Answer {
    items: Vec<Repository>,
}
#[derive(Deserialize)]
struct Repository {
    full_name: String,
    html_url: String,
    description: Option<String>,
    language: Option<String>,
    #[serde(default)]
    stargazers_count: u64,
    pushed_at: Option<String>,
    #[serde(default)]
    archived: bool,
    #[serde(default)]
    topics: Vec<String>,
}

fn parse(body: &[u8]) -> SondeResult<Vec<RawHit>> {
    let answer: Answer = json(NAME, body)?;
    Ok(answer
        .items
        .into_iter()
        .map(|r| {
            let mut facts = vec![format!("{} stars", r.stargazers_count)];
            facts.extend(r.language);
            if r.archived {
                facts.push("archived".to_owned());
            }
            if !r.topics.is_empty() {
                facts.push(format!("topics: {}", r.topics.join(", ")));
            }
            let about = r.description.unwrap_or_default();
            RawHit {
                title: r.full_name,
                url: r.html_url,
                snippet: format!("{about} ({})", facts.join("; ")),
                published: r.pushed_at,
                ..RawHit::default()
            }
        })
        .collect())
}

#[async_trait]
impl SearchEngine for GitHubSearchEngine {
    fn name(&self) -> &str {
        NAME
    }
    async fn search(&self, req: &SearchRequest) -> SondeResult<SearchResponse> {
        let url = request_url(req, chrono::Utc::now().date_naive());
        let mut request = api_request(url, "application/vnd.github+json");
        request.headers.push("X-GitHub-Api-Version", "2022-11-28");
        self.client.run(req, request, parse).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{MockFetcher, reply};
    use sonde_proto::ErrorCode;

    const REPOS: &str = include_str!("../../fixtures/github.json");

    #[tokio::test]
    async fn repositories() {
        let mock = MockFetcher::new().on("api.github.com", reply(200, REPOS));
        let r = GitHubSearchEngine::new(mock.shared())
            .search(&SearchRequest::new("what is the tokio runtime"))
            .await
            .unwrap();
        assert_eq!(r.results[0].title, "tokio-rs/tokio");
        assert_eq!(r.results[0].url, "https://github.com/tokio-rs/tokio");
        assert!(r.results[0].snippet.contains("31000 stars; Rust; topics:"));
        assert_eq!(r.results.len(), 2, "null description is fine");
        let sent = mock.requests();
        assert!(sent[0].url.as_str().contains("q=tokio+runtime&"));
        assert!(sent[0].headers.get("user-agent").is_some());
    }

    #[tokio::test]
    async fn spent_quota_is_a_rate_limit_with_a_wait() {
        let mut spent = reply(403, "{}");
        let reset = chrono::Utc::now().timestamp() + 30;
        spent.headers.push("X-RateLimit-Remaining", "0");
        spent.headers.push("X-RateLimit-Reset", reset.to_string());
        let mock = MockFetcher::new().on("api.github.com", spent);
        let e = GitHubSearchEngine::new(mock.shared())
            .search(&SearchRequest::new("x"))
            .await
            .unwrap_err();
        assert_eq!(e.code, ErrorCode::RateLimited);
        assert!((25_000..=30_000).contains(&e.retry_after_ms.unwrap()));
    }

    #[test]
    fn time_range() {
        let mut req = SearchRequest::new("tokio");
        req.time_range = Some(TimeRange::Week);
        let day = chrono::NaiveDate::from_ymd_opt(2026, 1, 8).unwrap();
        let url = request_url(&req, day);
        assert_eq!(
            url.query_pairs().next().unwrap().1,
            "tokio pushed:>=2026-01-01"
        );
    }
}
