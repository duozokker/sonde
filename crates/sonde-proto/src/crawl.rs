//! Single-page scrape pipeline, multi-page crawl jobs and site maps.

use crate::{
    BrowserProfile, ChallengeVerdict, ExtractOptions, ExtractedPage, HeaderList, ProxyConfig,
    SondeError, SondeResult,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use url::Url;

/// When to use Chromium instead of plain HTTP.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RenderMode {
    /// HTTP first, Chromium when `ChallengeVerdict::needs_browser`.
    #[default]
    Auto,
    Never,
    Always,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ScrapeOptions {
    #[serde(flatten)]
    pub extract: ExtractOptions,
    pub headers: HeaderList,
    pub profile: BrowserProfile,
    pub proxy: Option<ProxyConfig>,
    pub render: RenderMode,
    /// Extra settle time after load when rendering.
    pub wait_ms: u64,
    pub timeout_ms: u64,
    /// Solve a captcha in the browser, which costs money and up to two minutes of
    /// `timeout_ms`. An error if that was needed and did not work out.
    pub solve_challenges: bool,
}

impl Default for ScrapeOptions {
    fn default() -> Self {
        Self {
            extract: ExtractOptions::default(),
            headers: HeaderList::default(),
            profile: BrowserProfile::default(),
            proxy: None,
            render: RenderMode::default(),
            wait_ms: 0,
            timeout_ms: crate::fetch::default_timeout_ms(),
            solve_challenges: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScrapeRequest {
    pub url: Url,
    #[serde(flatten)]
    pub options: ScrapeOptions,
}

impl ScrapeRequest {
    pub fn new(url: Url) -> Self {
        Self {
            url,
            options: ScrapeOptions::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScrapeResponse {
    pub page: ExtractedPage,
    /// HTTP status of the target.
    pub status: u16,
    /// Still set when the returned content is a challenge page.
    pub challenge: ChallengeVerdict,
    /// Chromium produced the content.
    pub rendered: bool,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CrawlRequest {
    pub url: Url,
    /// Maximum pages.
    #[serde(default = "default_crawl_limit")]
    pub limit: usize,
    /// Link hops from `url`.
    #[serde(default = "default_max_depth")]
    pub max_depth: u32,
    /// Regexes matched against the URL path; empty includes everything.
    #[serde(default)]
    pub include_paths: Vec<String>,
    /// Wins over `include_paths`.
    #[serde(default)]
    pub exclude_paths: Vec<String>,
    #[serde(default)]
    pub allow_subdomains: bool,
    #[serde(default)]
    pub allow_external: bool,
    #[serde(default)]
    pub ignore_robots: bool,
    #[serde(default)]
    pub ignore_sitemap: bool,
    /// Visit only what the sitemap lists; follow no links. Excludes `ignore_sitemap`.
    #[serde(default)]
    pub sitemap_only: bool,
    /// URLs that differ only in their query are one page.
    #[serde(default)]
    pub ignore_query: bool,
    /// Match `include_paths` and `exclude_paths` against the whole URL.
    #[serde(default)]
    pub match_full_url: bool,
    #[serde(default = "default_concurrency")]
    pub concurrency: usize,
    /// Pause between requests to one host.
    #[serde(default)]
    pub delay_ms: u64,
    #[serde(default)]
    pub scrape: ScrapeOptions,
}

fn default_crawl_limit() -> usize {
    100
}
fn default_max_depth() -> u32 {
    5
}
fn default_concurrency() -> usize {
    8
}

impl CrawlRequest {
    pub fn new(url: Url) -> Self {
        Self {
            url,
            limit: default_crawl_limit(),
            max_depth: default_max_depth(),
            include_paths: Vec::new(),
            exclude_paths: Vec::new(),
            allow_subdomains: false,
            allow_external: false,
            ignore_robots: false,
            ignore_sitemap: false,
            sitemap_only: false,
            ignore_query: false,
            match_full_url: false,
            concurrency: default_concurrency(),
            delay_ms: 0,
            scrape: ScrapeOptions::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CrawlJobStatus {
    Queued,
    Running,
    Completed,
    Failed,
    Cancelled,
}

impl CrawlJobStatus {
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CrawlJob {
    pub id: String,
    pub status: CrawlJobStatus,
    pub url: String,
    /// Pages discovered so far, capped at the limit.
    pub total: usize,
    pub completed: usize,
    pub failed: usize,
    pub created_at: DateTime<Utc>,
    #[serde(default)]
    pub finished_at: Option<DateTime<Utc>>,
    /// Why the whole job failed.
    #[serde(default)]
    pub error: Option<SondeError>,
}

/// One crawled URL: exactly one of `result` and `error` is set.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CrawlItem {
    pub url: String,
    pub depth: u32,
    #[serde(default)]
    pub result: Option<ScrapeResponse>,
    #[serde(default)]
    pub error: Option<SondeError>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CrawlPage {
    /// Can be fewer than the limit: a page of results is also bounded in bytes, but
    /// holds at least one item if there is any.
    pub items: Vec<CrawlItem>,
    /// Pass back to continue. `None`: nothing more right now; check the job
    /// status to know whether more will arrive.
    #[serde(default)]
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MapRequest {
    pub url: Url,
    #[serde(default = "default_map_limit")]
    pub limit: usize,
    /// Rank links by relevance to these words.
    #[serde(default)]
    pub search: Option<String>,
    #[serde(default)]
    pub include_subdomains: bool,
    #[serde(default)]
    pub ignore_sitemap: bool,
    /// List only what the sitemap has. Excludes `ignore_sitemap`.
    #[serde(default)]
    pub sitemap_only: bool,
    #[serde(default = "crate::fetch::default_timeout_ms")]
    pub timeout_ms: u64,
}

fn default_map_limit() -> usize {
    5000
}

impl MapRequest {
    pub fn new(url: Url) -> Self {
        Self {
            url,
            limit: default_map_limit(),
            search: None,
            include_subdomains: false,
            ignore_sitemap: false,
            sitemap_only: false,
            timeout_ms: crate::fetch::default_timeout_ms(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MapResponse {
    pub links: Vec<MapLink>,
    /// More links existed than `limit`.
    pub truncated: bool,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MapLink {
    pub url: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
}

/// Jobs survive a restart: `Queued` and `Running` jobs resume.
#[async_trait]
pub trait Crawler: Send + Sync {
    /// Fetch, escalate to Chromium if needed, extract. The one scrape path for REST,
    /// MCP, CLI and crawl jobs.
    async fn scrape(&self, req: ScrapeRequest) -> SondeResult<ScrapeResponse>;

    /// Returns at once with a `Queued` or `Running` job.
    async fn start(&self, req: CrawlRequest) -> SondeResult<CrawlJob>;
    async fn job(&self, id: &str) -> SondeResult<CrawlJob>;
    /// Newest first.
    async fn list(&self, limit: usize) -> SondeResult<Vec<CrawlJob>>;
    async fn pages(&self, id: &str, cursor: Option<&str>, limit: usize) -> SondeResult<CrawlPage>;
    /// Idempotent; a finished job is returned unchanged.
    async fn cancel(&self, id: &str) -> SondeResult<CrawlJob>;
    /// Emits each job once, when it reaches a terminal status.
    fn subscribe(&self) -> broadcast::Receiver<CrawlJob>;

    async fn map(&self, req: MapRequest) -> SondeResult<MapResponse>;
}
