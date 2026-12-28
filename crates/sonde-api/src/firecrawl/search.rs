//! `POST /v2/search`.

use super::{FirecrawlDocument, FirecrawlScrapeOptions, MAX_TIMEOUT_MS, compat, document};
use crate::{ApiResult, ApiState, Unknown, error::ApiJson};
use axum::{Json, extract::State};
use futures_util::{StreamExt, future::try_join_all, stream};
use serde::{Deserialize, Serialize};
use sonde_proto::{
    ScrapeRequest, SearchHit, SearchRequest, SearchTopic, SondeError, SondeResult, TimeRange, Url,
};
use std::time::Duration;
use tokio::time::{Instant, timeout_at};

const DEFAULT_LIMIT: usize = 10;
const MAX_LIMIT: usize = 100;
/// What the search engines return at most.
const ENGINE_LIMIT: usize = 50;
const DEFAULT_TIMEOUT_MS: u64 = 60_000;
const SCRAPE_CONCURRENCY: usize = 4;

const FIXES: &[(&str, &str)] = &[
    (
        "categories",
        "Use `includeDomains`, or name the category in the query.",
    ),
    ("country", "Name the place in the query."),
    ("location", "Name the place in the query."),
    ("date", "Use `tbs`, e.g. `qdr:w`."),
    (
        "highlights",
        "Descriptions come from the search engines. Drop it.",
    ),
];

/// `"web"` or `{"type":"web"}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SourceSpec {
    Name(String),
    Object {
        #[serde(rename = "type")]
        kind: String,
        #[serde(flatten)]
        unknown: Unknown,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct FirecrawlSearchRequest {
    pub query: String,
    /// Per source.
    pub limit: Option<usize>,
    /// `web`, which is the default, and `news`.
    pub sources: Option<Vec<SourceSpec>>,
    pub include_domains: Option<Vec<String>>,
    pub exclude_domains: Option<Vec<String>>,
    /// `qdr:d`, `qdr:w`, `qdr:m` or `qdr:y`.
    pub tbs: Option<String>,
    /// Milliseconds, including the scrapes.
    pub timeout: Option<u64>,
    /// Scrape the results too, unless this is empty or its `formats` are.
    pub scrape_options: Option<FirecrawlScrapeOptions>,
    #[serde(flatten)]
    pub unknown: Unknown,
}

fn time_range(tbs: &str) -> SondeResult<TimeRange> {
    Ok(match tbs {
        "qdr:d" => TimeRange::Day,
        "qdr:w" => TimeRange::Week,
        "qdr:m" => TimeRange::Month,
        "qdr:y" => TimeRange::Year,
        _ => {
            return Err(SondeError::invalid("unsupported `tbs`")
                .with_fix("Use `qdr:d`, `qdr:w`, `qdr:m` or `qdr:y`."));
        }
    })
}

impl FirecrawlSearchRequest {
    /// One search per source, in the order they were asked for.
    pub fn to_search_requests(&self) -> SondeResult<Vec<SearchRequest>> {
        self.unknown
            .without(&["origin", "integration", "ignoreInvalidURLs"])
            .without_value("lane", "instant")
            .refuse(FIXES)?;
        if self.query.trim().is_empty() {
            return Err(SondeError::invalid("`query` is empty"));
        }
        let limit = self.limit.unwrap_or(DEFAULT_LIMIT);
        if !(1..=MAX_LIMIT).contains(&limit) {
            return Err(SondeError::invalid("`limit` is out of range").with_fix("Use 1 to 100."));
        }
        let mut request = SearchRequest::new(self.query.as_str());
        request.max_results = limit.min(ENGINE_LIMIT);
        request.include_domains = self.include_domains.clone().unwrap_or_default();
        request.exclude_domains = self.exclude_domains.clone().unwrap_or_default();
        let tbs = self.tbs.as_deref().filter(|tbs| !tbs.is_empty());
        request.time_range = tbs.map(time_range).transpose()?;

        let mut topics = Vec::new();
        for source in self.sources.iter().flatten() {
            let name = match source {
                SourceSpec::Name(name) => name,
                SourceSpec::Object { kind, unknown } => {
                    unknown.refuse(FIXES)?;
                    kind
                }
            };
            let topic = match name.as_str() {
                "web" => SearchTopic::General,
                "news" => SearchTopic::News,
                _ => {
                    return Err(SondeError::invalid("unsupported search source")
                        .with_fix("Use `web` or `news`."));
                }
            };
            if !topics.contains(&topic) {
                topics.push(topic);
            }
        }
        if topics.is_empty() {
            topics.push(SearchTopic::General);
        }
        Ok(topics
            .into_iter()
            .map(|topic| SearchRequest {
                topic,
                ..request.clone()
            })
            .collect())
    }

    fn scrape(&self) -> Option<&FirecrawlScrapeOptions> {
        self.scrape_options.as_ref().filter(|options| {
            **options != FirecrawlScrapeOptions::default()
                && options.formats.as_ref().is_none_or(|f| !f.is_empty())
        })
    }
}

/// A search result, with the page's content if that was asked for.
#[derive(Debug, Default, Serialize)]
pub struct FoundPage {
    pub title: String,
    pub url: String,
    pub position: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// News have this instead of `description`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snippet: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    #[serde(flatten)]
    pub document: Option<FirecrawlDocument>,
}

#[derive(Debug, Default, Serialize)]
pub struct Found {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub web: Option<Vec<FoundPage>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub news: Option<Vec<FoundPage>>,
}

#[derive(Debug, Serialize)]
pub struct SearchReply {
    pub success: bool,
    pub data: Found,
    pub warning: Option<String>,
}

pub(crate) async fn search(
    State(state): State<ApiState>,
    ApiJson(body): ApiJson<FirecrawlSearchRequest>,
) -> ApiResult<Json<SearchReply>> {
    compat(respond(&state, &body).await).map(Json)
}

async fn respond(state: &ApiState, body: &FirecrawlSearchRequest) -> SondeResult<SearchReply> {
    let requests = body.to_search_requests()?;
    let scrape = match body.scrape() {
        Some(options) => Some((
            options.to_scrape_options()?,
            options.wanted()?.without_screenshot()?,
        )),
        None => None,
    };
    let limit_ms = body
        .timeout
        .unwrap_or(DEFAULT_TIMEOUT_MS)
        .min(MAX_TIMEOUT_MS);
    let deadline = Instant::now() + Duration::from_millis(limit_ms);
    let engine = state.runtime().search();
    let searches = try_join_all(requests.iter().map(|request| engine.search(request)));
    let found = timeout_at(deadline, searches)
        .await
        .map_err(|_| SondeError::timeout("search", limit_ms))??;

    let mut warnings = Vec::new();
    if body.limit.is_some_and(|limit| limit > ENGINE_LIMIT) {
        warnings.push(format!(
            "At most {ENGINE_LIMIT} results per source are found."
        ));
    }
    let mut data = Found::default();
    for (request, response) in requests.iter().zip(found) {
        for failure in &response.engines_failed {
            warnings.push(format!(
                "{} failed: {}",
                failure.engine, failure.error.message
            ));
        }
        let is_news = request.topic == SearchTopic::News;
        let hits = response.results.into_iter().filter(|hit| {
            Url::parse(&hit.url).is_ok_and(|url| matches!(url.scheme(), "http" | "https"))
        });
        let pages = stream::iter(hits.enumerate())
            .map(|(i, hit)| {
                let scrape = scrape.as_ref();
                async move {
                    let mut page = found_page(i + 1, hit, is_news);
                    if let Some((options, wanted)) = scrape
                        && let Ok(url) = Url::parse(&page.url)
                    {
                        let mut request = ScrapeRequest::new(url);
                        request.options = options.clone();
                        let crawler = state.runtime().crawler();
                        let result = timeout_at(deadline, crawler.scrape(request))
                            .await
                            .unwrap_or_else(|_| Err(SondeError::timeout("search", limit_ms)));
                        page.document = Some(match result {
                            Ok(response) => document(response, Some(wanted)),
                            Err(error) => failed(&page.url, &error),
                        });
                    }
                    page
                }
            })
            .buffered(SCRAPE_CONCURRENCY)
            .collect()
            .await;
        if is_news {
            data.news = Some(pages);
        } else {
            data.web = Some(pages);
        }
    }
    Ok(SearchReply {
        success: true,
        data,
        warning: (!warnings.is_empty()).then(|| warnings.join(" ")),
    })
}

fn found_page(position: usize, hit: SearchHit, is_news: bool) -> FoundPage {
    let (snippet, description) = if is_news {
        (Some(hit.snippet), None)
    } else {
        (None, Some(hit.snippet))
    };
    FoundPage {
        title: hit.title,
        url: hit.url,
        position,
        description,
        snippet,
        date: hit.published_date.filter(|_| is_news),
        document: None,
    }
}

/// The result stays, and says why it has no content.
fn failed(url: &str, error: &SondeError) -> FirecrawlDocument {
    FirecrawlDocument {
        metadata: [
            ("sourceURL".into(), url.into()),
            ("error".into(), error.message.as_str().into()),
        ]
        .into(),
        ..FirecrawlDocument::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn requests(mut body: Value) -> SondeResult<Vec<SearchRequest>> {
        body["query"] = "q".into();
        let body: FirecrawlSearchRequest = serde_json::from_value(body).expect("body");
        body.to_search_requests()
    }

    #[test]
    fn searches_are_translated_or_refused() {
        let out = requests(json!({
            "limit": 80, "sources": ["web", { "type": "news" }, "web"], "tbs": "qdr:w",
            "excludeDomains": ["a.com"], "origin": "python-sdk@4", "lane": "instant",
            "ignoreInvalidURLs": true, "safe": false, "categories": [],
        }))
        .expect("translate");
        let topics: Vec<_> = out.iter().map(|r| r.topic).collect();
        assert_eq!(topics, [SearchTopic::General, SearchTopic::News]);
        assert!(out.iter().all(|r| r.time_range == Some(TimeRange::Week)));
        assert_eq!(
            (out[0].max_results, &*out[0].exclude_domains[0]),
            (50, "a.com")
        );
        assert_eq!(requests(json!({})).expect("default")[0].max_results, 10);

        for bad in [
            json!({ "limit": 0 }),
            json!({ "sources": ["images"] }),
            json!({ "sources": [{ "type": "web", "tbs": "qdr:d" }] }),
            json!({ "tbs": "qdr:h" }),
            json!({ "categories": ["github"] }),
            json!({ "country": "DE" }),
            json!({ "safe": true }),
            json!({ "lane": "ultra" }),
        ] {
            assert!(requests(bad.clone()).is_err(), "{bad}");
        }
    }

    #[test]
    fn results_are_scraped_only_on_request() {
        for (options, scraped) in [
            (Value::Null, false),
            (json!({}), false),
            (json!({ "formats": [], "onlyMainContent": true }), false),
            (json!({ "formats": ["markdown"] }), true),
            (json!({ "waitFor": 5 }), true),
        ] {
            let body = json!({ "query": "q", "scrapeOptions": options });
            let body: FirecrawlSearchRequest = serde_json::from_value(body).expect("body");
            assert_eq!(body.scrape().is_some(), scraped, "{options}");
        }
    }
}
