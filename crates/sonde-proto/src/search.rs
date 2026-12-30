//! Metasearch. Field names follow Tavily.

use crate::{DateTime, SondeError, SondeResult, Utc};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchDepth {
    #[default]
    Basic,
    /// More engines, and snippets quoted from the pages. Slower.
    Advanced,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchTopic {
    #[default]
    General,
    News,
    Finance,
    Company,
    Person,
    Job,
    Place,
    Post,
    Product,
    Ad,
}

impl SearchTopic {
    /// Answered by web search engines; the others by a [`Source`](crate::Source).
    pub fn is_web(self) -> bool {
        matches!(self, Self::General | Self::News | Self::Finance)
    }
    /// The most results a request may ask for. Registers list whole trades of a town.
    pub fn max_results(self) -> usize {
        if self.is_web() { 20 } else { 1000 }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimeRange {
    Day,
    Week,
    Month,
    Year,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchRequest {
    pub query: String,
    #[serde(default = "default_max_results")]
    pub max_results: usize,
    #[serde(default)]
    pub search_depth: SearchDepth,
    /// Match the domain and its subdomains.
    #[serde(default)]
    pub include_domains: Vec<String>,
    #[serde(default)]
    pub exclude_domains: Vec<String>,
    #[serde(default)]
    pub topic: SearchTopic,
    #[serde(default)]
    pub time_range: Option<TimeRange>,
    /// Ask supporting post sources for their newest results first.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub newest_first: bool,
    /// Inclusive lower bound for supporting post sources, as an RFC 3339 instant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_after: Option<DateTime<Utc>>,
    /// Town, region or country.
    #[serde(default)]
    pub location: Option<String>,
    /// The search engine leaves `raw_content` empty; `sonde-api` and `sonde-mcp`
    /// fill it through `Crawler::scrape`.
    #[serde(default)]
    pub include_raw_content: bool,
    /// Also return what people search for around the query.
    #[serde(default)]
    pub include_suggestions: bool,
    /// Also report where this domain ranks for the query on Google.
    #[serde(default)]
    pub rank_of: Option<String>,
    /// Engine names; empty selects every configured one.
    #[serde(default)]
    pub engines: Vec<String>,
}

fn default_max_results() -> usize {
    5
}

impl SearchRequest {
    pub fn new(query: impl Into<String>) -> Self {
        Self {
            query: query.into(),
            max_results: default_max_results(),
            search_depth: SearchDepth::default(),
            include_domains: Vec::new(),
            exclude_domains: Vec::new(),
            topic: SearchTopic::default(),
            time_range: None,
            newest_first: false,
            published_after: None,
            location: None,
            include_raw_content: false,
            include_suggestions: false,
            rank_of: None,
            engines: Vec::new(),
        }
    }
}

/// Where one engine ranked the hit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Citation {
    pub engine: String,
    /// 1-based.
    pub rank: u32,
}

/// Titles and snippets are untrusted.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SearchHit {
    pub title: String,
    pub url: String,
    pub snippet: String,
    /// Fused relevance, 0.0 to 1.0.
    pub score: f64,
    /// Engine that ranked it best.
    pub engine: String,
    pub engines_matched: Vec<String>,
    /// As reported by the engine; ISO 8601 when parseable.
    pub published_date: Option<String>,
    pub citations: Vec<Citation>,
    pub raw_content: Option<String>,
    /// See [`Record`](crate::Record); empty for web pages.
    #[serde(skip_serializing_if = "serde_json::Map::is_empty")]
    pub fields: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineFailure {
    pub engine: String,
    pub error: SondeError,
}

/// Answer to `SearchRequest::rank_of`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DomainRank {
    pub domain: String,
    /// 1-based; `None` when the domain is not among the first `checked` results.
    pub position: Option<u32>,
    pub url: Option<String>,
    pub checked: usize,
}

impl std::fmt::Display for DomainRank {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            domain, checked, ..
        } = self;
        match (self.position, &self.url) {
            (Some(at), Some(url)) => write!(f, "{domain} is number {at} on Google with {url}"),
            _ => write!(f, "{domain} is not among the first {checked} on Google"),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SearchResponse {
    pub query: String,
    /// Best first.
    pub results: Vec<SearchHit>,
    pub engines_used: Vec<String>,
    /// Engines that failed while others answered.
    pub engines_failed: Vec<EngineFailure>,
    pub response_time_ms: u64,
    /// Longer searches that start with the query. This and the next two are only filled on
    /// request.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub suggestions: Vec<String>,
    /// Questions people ask about it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub questions: Vec<String>,
    /// `None` also when the rank could not be determined.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rank: Option<DomainRank>,
}

/// Implemented by each backend and by the fusing metasearch that
/// `SondeRuntime::search` returns. Errors only when every engine failed.
#[async_trait]
pub trait SearchEngine: Send + Sync {
    /// Stable lowercase name, e.g. `brave`.
    fn name(&self) -> &str;
    async fn search(&self, req: &SearchRequest) -> SondeResult<SearchResponse>;
}
