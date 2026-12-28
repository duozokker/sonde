//! Firecrawl v2: `camelCase` on the wire, `sonde-proto` behind it. Options without an
//! equivalent are refused, never dropped.

mod formats;
mod screenshot;
mod search;

pub use formats::{FirecrawlDocument, FormatSpec};
pub(crate) use formats::{Wanted, document};
pub(crate) use search::search;
pub use search::{FirecrawlSearchRequest, SourceSpec};

use crate::{ApiError, ApiResult, ApiState, Unknown, error::ApiJson};
use axum::{
    Json,
    extract::{Path, RawQuery, State},
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sonde_proto::{
    BrowserProfile, CrawlJob, CrawlJobStatus, CrawlRequest, ErrorCode, HeaderList, MapLink,
    MapRequest, ProxyConfig, RenderMode, ScrapeOptions, ScrapeRequest, Sensitive, SondeError,
    SondeResult, Url,
};
use std::sync::Arc;

const MAX_TIMEOUT_MS: u64 = 300_000;
const MAX_WAIT_MS: u64 = 60_000;
const MAX_CRAWL_LIMIT: usize = 100_000;
const MAX_CONCURRENCY: usize = 32;
const MAX_MAP_LIMIT: usize = 100_000;
const DEFAULT_PAGE_SIZE: usize = 100;
const MAX_PAGE_SIZE: usize = 1000;

/// Firecrawl's finished and expired crawls are not "active"; this many jobs are looked at.
const LISTED_CRAWLS: usize = 10_000;

/// These say who is asking and change nothing.
const NOTES: &[&str] = &["origin", "integration"];
const NO_WEBHOOKS: &str = "Poll the job's status instead.";
const SCRAPE_FIXES: &[(&str, &str)] = &[
    (
        "mobile",
        "Drop it, or create a session with a small viewport and a mobile userAgent.",
    ),
    ("webhook", NO_WEBHOOKS),
    ("appendToId", "Start another batch."),
    ("minAge", "Use `maxAge`."),
    ("lockdown", "The cache alone cannot answer. Use `maxAge`."),
    (
        "skipTlsVerification",
        "Certificates are always checked. Drop it.",
    ),
    (
        "timeoutBehavior",
        "Only `fail` is supported, which is the default.",
    ),
];
const CRAWL_FIXES: &[(&str, &str)] = &[(
    "robotsUserAgent",
    "Drop it, or set `ignoreRobotsTxt` if you may crawl the site.",
)];
const MAP_FIXES: &[(&str, &str)] = &[("location", "Drop it.")];

/// Milliseconds, or a CSS selector.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum WaitFor {
    Ms(u64),
    /// Not supported.
    Selector(String),
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Location {
    /// Not supported: that takes a proxy there.
    pub country: Option<String>,
    /// Sent as `Accept-Language`.
    pub languages: Option<Vec<String>>,
    #[serde(flatten)]
    pub unknown: Unknown,
}

impl Location {
    /// The `Accept-Language` header.
    fn languages(&self) -> SondeResult<Option<String>> {
        self.unknown.refuse(&[])?;
        if self.country.is_some() {
            return Err(SondeError::invalid("`location.country` is not supported")
                .with_fix("Pass the URL of a proxy in that country as `proxy`."));
        }
        let languages = self.languages.as_deref().unwrap_or_default();
        let is_tag = |tag: &String| {
            (1..=35).contains(&tag.len())
                && tag.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        };
        if languages.len() > 10 || !languages.iter().all(is_tag) {
            return Err(SondeError::invalid("invalid `location.languages`")
                .with_fix("Use up to ten tags such as `de-DE`."));
        }
        // The first one counts most: q=1, 0.9, … 0.1.
        let header = languages.iter().zip((1..=10).rev()).map(|(tag, weight)| {
            if weight == 10 {
                tag.clone()
            } else {
                format!("{tag};q=0.{weight}")
            }
        });
        let header = header.collect::<Vec<_>>().join(",");
        Ok(Some(header).filter(|h| !h.is_empty()))
    }
}

fn check_parsers(parsers: &[Value]) -> SondeResult<()> {
    let is_plain_pdf = |parser: &Value| match parser {
        Value::String(name) => name == "pdf",
        Value::Object(options) => options.iter().all(|(name, value)| match name.as_str() {
            "type" => value == "pdf",
            "mode" => value == "auto" || value == "fast",
            _ => value.is_null() || *value == false,
        }),
        _ => false,
    };
    if !parsers.is_empty() && parsers.iter().all(is_plain_pdf) {
        return Ok(());
    }
    Err(SondeError::invalid("unsupported `parsers`").with_fix(
        "Drop it. The text of documents is always read, that of images and scans never is.",
    ))
}

/// Scrape options. `blockAds` and `removeBase64Images` are accepted because every SDK sends
/// them: ads are part of what `onlyMainContent` removes, and long embedded images never
/// reach the Markdown.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct FirecrawlScrapeOptions {
    pub formats: Option<Vec<FormatSpec>>,
    pub only_main_content: Option<bool>,
    pub include_tags: Option<Vec<String>>,
    pub exclude_tags: Option<Vec<String>>,
    pub headers: Option<HeaderList>,
    /// Implies rendering unless `render` says otherwise.
    pub wait_for: Option<WaitFor>,
    /// Milliseconds.
    pub timeout: Option<u64>,
    /// Not supported; a non-empty list is rejected.
    pub actions: Option<Vec<Value>>,
    /// A proxy URL, or Firecrawl's `basic`, `auto`, `stealth` or `enhanced`.
    pub proxy: Option<Sensitive>,
    /// Sonde extension.
    pub render: Option<RenderMode>,
    /// Sonde extension.
    pub profile: Option<BrowserProfile>,
    /// Sonde extension.
    pub solve_challenges: Option<bool>,
    /// Milliseconds. Crawls and batches always load their pages, which is never older.
    pub max_age: Option<u64>,
    pub store_in_cache: Option<bool>,
    pub location: Option<Location>,
    /// Only `pdf` and without options, which is what happens anyway.
    pub parsers: Option<Vec<Value>>,
    /// The page is not stored.
    pub zero_data_retention: Option<bool>,
    #[serde(rename = "removeBase64Images")]
    pub remove_base64_images: Option<bool>,
    #[serde(flatten)]
    pub unknown: Unknown,
}

impl FirecrawlScrapeOptions {
    pub(crate) fn wanted(&self) -> SondeResult<Wanted> {
        Wanted::new(self.formats.as_deref())
    }

    pub fn to_scrape_options(&self) -> SondeResult<ScrapeOptions> {
        self.unknown
            .without(NOTES)
            .without(&["blockAds"])
            .without_value("timeoutBehavior", "fail")
            .refuse(SCRAPE_FIXES)?;
        if let Some(parsers) = &self.parsers {
            check_parsers(parsers)?;
        }
        if self.remove_base64_images == Some(false) {
            return Err(
                SondeError::invalid("`removeBase64Images: false` is not supported")
                    .with_fix("Ask for `rawHtml`, which has the images."),
            );
        }
        if self.actions.as_ref().is_some_and(|a| !a.is_empty()) {
            return Err(SondeError::invalid("`actions` are not supported")
                .with_fix("Create a browser session and use POST /v1/sessions/{id}/act."));
        }
        let mut out = ScrapeOptions::default();
        self.wanted()?.apply(&mut out);
        if let Some(v) = self.only_main_content {
            out.extract.only_main_content = v;
        }
        out.extract.include_tags = self.include_tags.clone().unwrap_or_default();
        out.extract.exclude_tags = self.exclude_tags.clone().unwrap_or_default();
        out.headers = self.headers.clone().unwrap_or_default();
        let languages = self.location.as_ref().map(Location::languages);
        if let Some(languages) = languages.transpose()?.flatten() {
            if out.headers.get("accept-language").is_some() {
                return Err(SondeError::invalid(
                    "`location.languages` contradicts the Accept-Language header",
                )
                .with_fix("Drop one of them."));
            }
            out.headers.0.push(("Accept-Language".into(), languages));
        }
        out.wait_ms = match &self.wait_for {
            None => 0,
            Some(WaitFor::Ms(ms)) => (*ms).min(MAX_WAIT_MS),
            Some(WaitFor::Selector(_)) => {
                return Err(
                    SondeError::invalid("`waitFor` with a selector is not supported").with_fix(
                        "Use milliseconds, or create a session and wait with \
                         POST /v1/sessions/{id}/act.",
                    ),
                );
            }
        };
        out.max_age_ms = self.max_age;
        out.store_in_cache =
            self.store_in_cache.unwrap_or(true) && self.zero_data_retention != Some(true);
        if let Some(ms) = self.timeout {
            out.timeout_ms = ms.min(MAX_TIMEOUT_MS);
        }
        out.profile = self.profile.unwrap_or_default();
        out.render = self.render.unwrap_or(if out.wait_ms > 0 {
            RenderMode::Always
        } else {
            RenderMode::Auto
        });
        match self.proxy.as_ref().map(Sensitive::expose) {
            // Firecrawl's own pools. Every fetch here looks like a browser anyway, and
            // paying for captchas takes an explicit `solveChallenges`.
            None | Some("" | "basic" | "auto" | "stealth" | "enhanced") => {}
            Some(url) => out.proxy = Some(ProxyConfig::parse(url)?),
        }
        if let Some(v) = self.solve_challenges {
            out.solve_challenges = v;
        }
        Ok(out)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct FirecrawlScrapeRequest {
    pub url: String,
    #[serde(flatten)]
    pub options: FirecrawlScrapeOptions,
}

/// Firecrawl accepts `example.com` without a scheme.
fn parse_url(input: &str) -> SondeResult<Url> {
    match Url::parse(input) {
        Err(url::ParseError::RelativeUrlWithoutBase) if !input.starts_with('/') => {
            Ok(Url::parse(&format!("https://{input}"))?)
        }
        other => Ok(other?),
    }
}

impl FirecrawlScrapeRequest {
    pub fn to_scrape_request(&self) -> SondeResult<ScrapeRequest> {
        let mut out = ScrapeRequest::new(parse_url(&self.url)?);
        out.options = self.options.to_scrape_options()?;
        Ok(out)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct FirecrawlCrawlRequest {
    pub url: String,
    pub include_paths: Option<Vec<String>>,
    pub exclude_paths: Option<Vec<String>>,
    #[serde(alias = "maxDepth")]
    pub max_discovery_depth: Option<u32>,
    pub limit: Option<usize>,
    /// `include`, `skip` or `only`.
    pub sitemap: Option<String>,
    pub ignore_sitemap: Option<bool>,
    /// Unless `true`, only pages below the path of `url` are crawled.
    pub crawl_entire_domain: Option<bool>,
    pub ignore_query_parameters: Option<bool>,
    /// Always the case: scheme, `www.` and trailing slashes make no other page.
    #[serde(rename = "deduplicateSimilarURLs")]
    pub deduplicate_similar_urls: Option<bool>,
    #[serde(rename = "regexOnFullURL")]
    pub regex_on_full_url: Option<bool>,
    pub allow_external_links: Option<bool>,
    pub allow_subdomains: Option<bool>,
    pub ignore_robots_txt: Option<bool>,
    /// Seconds, unlike every other duration here.
    pub delay: Option<f64>,
    pub max_concurrency: Option<usize>,
    pub scrape_options: Option<FirecrawlScrapeOptions>,
    /// Not supported; rejected so nobody waits for a callback.
    pub webhook: Option<Value>,
    /// Not supported.
    pub prompt: Option<String>,
    /// Not supported: results are stored until the crawl expires.
    pub zero_data_retention: Option<bool>,
    /// Sonde extension: compare with the last such crawl, see `GET /api/crawl/{id}/changes`.
    pub incremental: Option<bool>,
    #[serde(flatten)]
    pub unknown: Unknown,
}

const NO_RETENTION: &str = "Drop it, or fetch pages one by one with POST /v2/scrape.";

fn stored(what: &str) -> SondeError {
    SondeError::invalid(format!(
        "`zeroDataRetention` is not supported: {what} results are stored"
    ))
    .with_fix(NO_RETENTION)
}

/// `(ignore_sitemap, sitemap_only)`
fn sitemap_mode(sitemap: Option<&str>, ignore: Option<bool>) -> SondeResult<(bool, bool)> {
    match sitemap {
        None => Ok((ignore.unwrap_or(false), false)),
        Some("include") => Ok((false, false)),
        Some("skip") => Ok((true, false)),
        Some("only") => Ok((false, true)),
        Some(_) => Err(SondeError::invalid("unsupported `sitemap` mode")
            .with_fix("Use `include`, `skip` or `only`.")),
    }
}

/// Pattern for the pages Firecrawl crawls without `crawlEntireDomain`: `/docs` and what
/// is below it, or the directory of a start page such as `/docs/index.html`. `None` when
/// that is the whole site.
fn below(start: &Url, full_url: bool) -> Option<String> {
    let path = start.path().trim_end_matches('/');
    let (parent, last) = path.rsplit_once('/')?;
    let is_file = !start.path().ends_with('/')
        && last.rsplit_once('.').is_some_and(|(_, extension)| {
            extension.len() >= 2 && extension.bytes().all(|b| b.is_ascii_alphanumeric())
        });
    let base = if is_file { parent } else { path };
    if base.is_empty() {
        return None;
    }
    let mut pattern = String::from(if full_url { "^[a-z]+://[^/]+" } else { "^" });
    for c in base.chars() {
        // Paths of a parsed URL are ASCII, where every punctuation mark may be escaped.
        if !c.is_ascii_alphanumeric() {
            pattern.push('\\');
        }
        pattern.push(c);
    }
    pattern.push_str(if is_file { "/" } else { "(?:[/?]|$)" });
    Some(pattern)
}

impl FirecrawlCrawlRequest {
    pub fn to_crawl_request(&self) -> SondeResult<CrawlRequest> {
        self.unknown.without(NOTES).refuse(CRAWL_FIXES)?;
        if self.webhook.as_ref().is_some_and(|w| !w.is_null()) {
            return Err(SondeError::invalid("webhooks are not supported").with_fix(NO_WEBHOOKS));
        }
        if self.deduplicate_similar_urls == Some(false) {
            return Err(
                SondeError::invalid("`deduplicateSimilarURLs: false` is not supported")
                    .with_fix("Scrape the variants with POST /v2/batch/scrape."),
            );
        }
        if self.prompt.is_some() {
            return Err(SondeError::invalid("`prompt` is not supported")
                .with_fix("Set includePaths, excludePaths and limit directly."));
        }
        let of_pages = self.scrape_options.as_ref();
        let of_pages = of_pages.and_then(|o| o.zero_data_retention);
        if self.zero_data_retention == Some(true) || of_pages == Some(true) {
            return Err(stored("crawl"));
        }
        let mut out = CrawlRequest::new(parse_url(&self.url)?);
        out.include_paths = self.include_paths.clone().unwrap_or_default();
        out.ignore_query = self.ignore_query_parameters.unwrap_or(false);
        out.match_full_url = self.regex_on_full_url.unwrap_or(false);
        if self.crawl_entire_domain != Some(true)
            && let Some(below) = below(&out.url, out.match_full_url)
        {
            if out.include_paths.is_empty() {
                out.include_paths.push(below);
            } else if self.crawl_entire_domain == Some(false) {
                // A page has to match any one pattern, so both limits cannot be combined.
                return Err(SondeError::invalid(
                    "`crawlEntireDomain: false` cannot be combined with `includePaths`",
                )
                .with_fix("Drop `crawlEntireDomain`; `includePaths` alone decides then."));
            }
        }
        out.exclude_paths = self.exclude_paths.clone().unwrap_or_default();
        if let Some(v) = self.max_discovery_depth {
            out.max_depth = v;
        }
        if let Some(v) = self.limit {
            out.limit = v.min(MAX_CRAWL_LIMIT);
        }
        (out.ignore_sitemap, out.sitemap_only) =
            sitemap_mode(self.sitemap.as_deref(), self.ignore_sitemap)?;
        out.allow_external = self.allow_external_links.unwrap_or(false);
        out.allow_subdomains = self.allow_subdomains.unwrap_or(false);
        out.ignore_robots = self.ignore_robots_txt.unwrap_or(false);
        if let Some(seconds) = self.delay.filter(|d| d.is_finite() && *d > 0.0) {
            // Saturating cast; one minute between requests is already extreme.
            out.delay_ms = ((seconds * 1000.0).round() as u64).min(MAX_WAIT_MS);
        }
        if let Some(v) = self.max_concurrency {
            out.concurrency = v.clamp(1, MAX_CONCURRENCY);
        }
        if let Some(options) = &self.scrape_options {
            out.scrape = options.to_scrape_options()?;
        }
        out.incremental = self.incremental.unwrap_or(false);
        Ok(out)
    }

    fn wanted(&self) -> SondeResult<Wanted> {
        match &self.scrape_options {
            Some(options) => options.wanted()?.without_screenshot(),
            None => Wanted::new(None),
        }
    }
}

/// The scrape options stand beside `urls`, not below `scrapeOptions`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct FirecrawlBatchRequest {
    pub urls: Vec<String>,
    pub max_concurrency: Option<usize>,
    /// Report URLs that are none in `invalidURLs` instead of refusing the batch.
    #[serde(rename = "ignoreInvalidURLs")]
    pub ignore_invalid_urls: Option<bool>,
    /// Not supported: results are stored until the batch expires.
    pub zero_data_retention: Option<bool>,
    #[serde(flatten)]
    pub options: FirecrawlScrapeOptions,
}

impl FirecrawlBatchRequest {
    /// The batch, and the URLs left out of it.
    pub fn to_crawl_request(&self) -> SondeResult<(CrawlRequest, Vec<String>)> {
        if self.zero_data_retention == Some(true) {
            return Err(stored("batch"));
        }
        let mut urls = Vec::new();
        let mut invalid = Vec::new();
        for input in &self.urls {
            match parse_url(input) {
                Ok(url) if matches!(url.scheme(), "http" | "https") => urls.push(url),
                _ => invalid.push(input.clone()),
            }
        }
        if !invalid.is_empty() && self.ignore_invalid_urls != Some(true) {
            return Err(SondeError::invalid(format!(
                "{} of the `urls` are not http(s) URLs",
                invalid.len()
            ))
            .with_fix("Correct them, or set `ignoreInvalidURLs`."));
        }
        let Some(first) = urls.first() else {
            return Err(SondeError::invalid("`urls` has no valid URL"));
        };
        if urls.len() > MAX_CRAWL_LIMIT {
            return Err(SondeError::invalid("too many `urls`")
                .with_fix(format!("Use at most {MAX_CRAWL_LIMIT} per batch.")));
        }
        let mut out = CrawlRequest::new(first.clone());
        out.urls = urls;
        // As for single scrapes: whoever names a page wants that page.
        out.ignore_robots = true;
        if let Some(v) = self.max_concurrency {
            out.concurrency = v.clamp(1, MAX_CONCURRENCY);
        }
        out.scrape = self.options.to_scrape_options()?;
        Ok((out, invalid))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct FirecrawlMapRequest {
    pub url: String,
    pub search: Option<String>,
    pub limit: Option<usize>,
    /// Firecrawl's default is `true`.
    pub include_subdomains: Option<bool>,
    pub sitemap: Option<String>,
    pub ignore_sitemap: Option<bool>,
    /// Milliseconds.
    pub timeout: Option<u64>,
    /// Leave out URLs with a query. Firecrawl's default is `true`.
    pub ignore_query_parameters: Option<bool>,
    #[serde(flatten)]
    pub unknown: Unknown,
}

impl FirecrawlMapRequest {
    pub fn to_map_request(&self) -> SondeResult<MapRequest> {
        // Sitemaps are never cached, so `ignoreCache` is always the case.
        self.unknown
            .without(NOTES)
            .without(&["ignoreCache"])
            .refuse(MAP_FIXES)?;
        let mut out = MapRequest::new(parse_url(&self.url)?);
        out.search = self.search.clone();
        if let Some(v) = self.limit {
            out.limit = v.min(MAX_MAP_LIMIT);
        }
        out.ignore_query = self.ignore_query_parameters.unwrap_or(true);
        out.include_subdomains = self.include_subdomains.unwrap_or(true);
        (out.ignore_sitemap, out.sitemap_only) =
            sitemap_mode(self.sitemap.as_deref(), self.ignore_sitemap)?;
        if let Some(ms) = self.timeout {
            out.timeout_ms = ms.min(MAX_TIMEOUT_MS);
        }
        Ok(out)
    }
}

#[derive(Debug, Serialize)]
pub struct Success<T> {
    pub success: bool,
    pub data: T,
}

#[derive(Debug, Serialize)]
pub struct CrawlStarted {
    pub success: bool,
    pub id: String,
    pub url: String,
    /// Batches with `ignoreInvalidURLs` only.
    #[serde(rename = "invalidURLs", skip_serializing_if = "Option::is_none")]
    pub invalid_urls: Option<Vec<String>>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveCrawl {
    pub id: String,
    pub team_id: &'static str,
    pub url: String,
    pub status: &'static str,
    /// Always `null`: a job does not tell its options.
    pub options: Option<()>,
}

#[derive(Debug, Serialize)]
pub struct ActiveCrawls {
    pub success: bool,
    pub crawls: Vec<ActiveCrawl>,
}

#[derive(Debug, Serialize)]
pub struct CrawlError {
    pub url: String,
    pub error: SondeError,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CrawlStatus {
    pub success: bool,
    pub status: &'static str,
    pub total: usize,
    pub completed: usize,
    pub failed: usize,
    pub credits_used: usize,
    pub created_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
    pub next: Option<String>,
    pub data: Vec<FirecrawlDocument>,
    pub errors: Vec<CrawlError>,
    pub error: Option<String>,
}

/// Like Firecrawl's, this carries no `success`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CrawlErrors {
    pub errors: Vec<PageError>,
    /// These are in `errors` as well.
    pub robots_blocked: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct PageError {
    pub id: String,
    pub url: String,
    pub code: ErrorCode,
    pub error: String,
}

#[derive(Debug, Serialize)]
pub struct CrawlCancelled {
    pub success: bool,
    pub status: &'static str,
}

#[derive(Debug, Serialize)]
pub struct MapLinks {
    pub success: bool,
    pub links: Vec<MapLink>,
    pub truncated: bool,
}

pub const fn status_name(status: CrawlJobStatus) -> &'static str {
    match status {
        CrawlJobStatus::Queued | CrawlJobStatus::Running => "scraping",
        CrawlJobStatus::Completed => "completed",
        CrawlJobStatus::Failed => "failed",
        CrawlJobStatus::Cancelled => "cancelled",
    }
}

fn compat<T>(result: SondeResult<T>) -> ApiResult<T> {
    result.map_err(|e| ApiError::from(e).firecrawl())
}

pub(crate) async fn scrape(
    State(state): State<ApiState>,
    ApiJson(body): ApiJson<FirecrawlScrapeRequest>,
) -> ApiResult<Json<Success<FirecrawlDocument>>> {
    let request = compat(body.to_scrape_request())?;
    let wanted = compat(body.options.wanted())?;
    let crawler = state.runtime().crawler();
    let data = match wanted.screenshot {
        None => document(compat(crawler.scrape(request).await)?, Some(&wanted)),
        Some(viewport) => {
            compat(screenshot::check(&request))?;
            let runtime = Arc::clone(&state.runtime);
            let (page, shot) = tokio::join!(
                crawler.scrape(request.clone()),
                screenshot::take(runtime, &request, viewport)
            );
            let mut data = document(compat(page)?, Some(&wanted));
            data.screenshot = Some(compat(shot)?);
            data
        }
    };
    Ok(Json(Success {
        success: true,
        data,
    }))
}

pub(crate) async fn start_crawl(
    State(state): State<ApiState>,
    ApiJson(body): ApiJson<FirecrawlCrawlRequest>,
) -> ApiResult<Json<CrawlStarted>> {
    let request = compat(body.to_crawl_request())?;
    let wanted = compat(body.wanted())?;
    start(&state, Jobs::Crawls, request, wanted, None).await
}

pub(crate) async fn start_batch(
    State(state): State<ApiState>,
    ApiJson(body): ApiJson<FirecrawlBatchRequest>,
) -> ApiResult<Json<CrawlStarted>> {
    let (request, invalid) = compat(body.to_crawl_request())?;
    let wanted = compat(body.options.wanted().and_then(Wanted::without_screenshot))?;
    let invalid = body.ignore_invalid_urls.map(|_| invalid);
    start(&state, Jobs::Batches, request, wanted, invalid).await
}

async fn start(
    state: &ApiState,
    jobs: Jobs,
    request: CrawlRequest,
    wanted: Wanted,
    invalid_urls: Option<Vec<String>>,
) -> ApiResult<Json<CrawlStarted>> {
    let job = compat(state.runtime().crawler().start(request).await)?;
    state.remember_crawl(&job.id, wanted);
    Ok(Json(CrawlStarted {
        success: true,
        url: jobs.url(state, &job.id),
        id: job.id,
        invalid_urls,
    }))
}

/// A batch is a crawl of given pages, below a path of its own.
#[derive(Clone, Copy)]
enum Jobs {
    Crawls,
    Batches,
}

impl Jobs {
    fn url(self, state: &ApiState, id: &str) -> String {
        let path = match self {
            Self::Crawls => "crawl",
            Self::Batches => "batch/scrape",
        };
        format!("{}/v2/{path}/{id}", state.config().base_url())
    }
}

/// Crawls that are not finished; batches have no such list.
pub(crate) async fn active_crawls(State(state): State<ApiState>) -> ApiResult<Json<ActiveCrawls>> {
    let jobs = compat(state.runtime().crawler().list(LISTED_CRAWLS).await)?;
    let crawls = jobs
        .into_iter()
        .filter(|job| !job.status.is_terminal() && !job.id.starts_with("batch_"))
        .map(|job| ActiveCrawl {
            id: job.id,
            team_id: "sonde",
            url: job.url,
            status: status_name(job.status),
            options: None,
        })
        .collect();
    Ok(Json(ActiveCrawls {
        success: true,
        crawls,
    }))
}

pub(crate) async fn crawl_status(
    state: State<ApiState>,
    id: Path<String>,
    query: RawQuery,
) -> ApiResult<Json<CrawlStatus>> {
    job_status(Jobs::Crawls, state, id, query).await
}

pub(crate) async fn batch_status(
    state: State<ApiState>,
    id: Path<String>,
    query: RawQuery,
) -> ApiResult<Json<CrawlStatus>> {
    job_status(Jobs::Batches, state, id, query).await
}

/// `?cursor=` continues where `next` left off; `?limit=` sizes the page.
async fn job_status(
    jobs: Jobs,
    State(state): State<ApiState>,
    Path(id): Path<String>,
    RawQuery(query): RawQuery,
) -> ApiResult<Json<CrawlStatus>> {
    let mut cursor = None;
    let mut limit = DEFAULT_PAGE_SIZE;
    let mut explicit_limit = false;
    for (key, value) in url::form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
        match &*key {
            "cursor" => cursor = Some(value.into_owned()),
            "limit" => {
                limit = value
                    .parse()
                    .map_or(DEFAULT_PAGE_SIZE, |n: usize| n.clamp(1, MAX_PAGE_SIZE));
                explicit_limit = true;
            }
            _ => {}
        }
    }
    let crawler = state.runtime().crawler();
    // Job first: a terminal status then implies the pages read after it are final.
    let job: CrawlJob = compat(crawler.job(&id).await)?;
    let page = compat(crawler.pages(&id, cursor.as_deref(), limit).await)?;

    let next = page
        .next_cursor
        .filter(|_| !page.items.is_empty())
        .and_then(|c| {
            let mut url = Url::parse(&jobs.url(&state, &id)).ok()?;
            url.query_pairs_mut().append_pair("cursor", &c);
            if explicit_limit {
                url.query_pairs_mut()
                    .append_pair("limit", &limit.to_string());
            }
            Some(url.into())
        });
    let wanted = state.crawl_formats(&id);
    let mut data = Vec::new();
    let mut errors = Vec::new();
    for item in page.items {
        if let Some(result) = item.result {
            data.push(document(result, wanted.as_ref()));
        } else if let Some(error) = item.error {
            errors.push(CrawlError {
                url: item.url,
                error,
            });
        }
    }
    Ok(Json(CrawlStatus {
        success: true,
        status: status_name(job.status),
        total: job.total,
        completed: job.completed,
        failed: job.failed,
        credits_used: job.completed,
        created_at: job.created_at,
        completed_at: job.finished_at,
        next,
        data,
        errors,
        error: job.error.map(|e| e.message),
    }))
}

/// Every page that failed so far. Reads the crawl page by page and keeps only the errors.
pub(crate) async fn crawl_errors(
    State(state): State<ApiState>,
    Path(id): Path<String>,
) -> ApiResult<Json<CrawlErrors>> {
    let crawler = state.runtime().crawler();
    let failed = compat(crawler.job(&id).await)?.failed;
    let mut errors = Vec::new();
    let mut robots_blocked = Vec::new();
    let mut cursor: Option<String> = None;
    while errors.len() < failed {
        let page = compat(
            crawler
                .pages(&id, cursor.as_deref(), DEFAULT_PAGE_SIZE)
                .await,
        )?;
        for item in page.items {
            let Some(error) = item.error else { continue };
            if error.code == ErrorCode::Forbidden && error.message.contains("robots.txt") {
                robots_blocked.push(item.url.clone());
            }
            errors.push(PageError {
                id: format!("{id}-{}", errors.len()),
                url: item.url,
                code: error.code,
                error: error.message,
            });
        }
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    Ok(Json(CrawlErrors {
        errors,
        robots_blocked,
    }))
}

pub(crate) async fn cancel_crawl(
    State(state): State<ApiState>,
    Path(id): Path<String>,
) -> ApiResult<Json<CrawlCancelled>> {
    let job = compat(state.runtime().crawler().cancel(&id).await)?;
    Ok(Json(CrawlCancelled {
        success: true,
        status: status_name(job.status),
    }))
}

pub(crate) async fn map(
    State(state): State<ApiState>,
    ApiJson(body): ApiJson<FirecrawlMapRequest>,
) -> ApiResult<Json<MapLinks>> {
    let request = compat(body.to_map_request())?;
    let response = compat(state.runtime().crawler().map(request).await)?;
    Ok(Json(MapLinks {
        success: true,
        links: response.links,
        truncated: response.truncated,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn crawl(body: Value) -> SondeResult<CrawlRequest> {
        let body: FirecrawlCrawlRequest = serde_json::from_value(body).expect("body");
        body.to_crawl_request()
    }

    #[test]
    fn options_the_python_sdk_sends() {
        let out = crawl(json!({
            "url": "https://a.com/", "ignoreQueryParameters": true, "regexOnFullURL": true,
            "crawlEntireDomain": true, "zeroDataRetention": false, "sitemap": "only",
            "deduplicateSimilarURLs": true,
        }))
        .expect("translate");
        assert!(out.ignore_query && out.match_full_url && out.sitemap_only);
        assert!(!out.ignore_sitemap);

        let refused = crawl(json!({ "url": "https://a.com/", "zeroDataRetention": true }));
        assert!(refused.expect_err("refused").message.contains("stored"));
        let nested = json!({ "url": "a.com", "scrapeOptions": { "zeroDataRetention": true } });
        assert!(crawl(nested).is_err());
        let map = |sitemap: &str| {
            let body = FirecrawlMapRequest {
                url: "a.com".into(),
                sitemap: Some(sitemap.into()),
                ..FirecrawlMapRequest::default()
            };
            body.to_map_request()
                .map(|r| (r.ignore_sitemap, r.sitemap_only))
        };
        assert_eq!(map("only"), Ok((false, true)));
        assert_eq!(map("skip"), Ok((true, false)));
        assert_eq!(map("include"), Ok((false, false)));
        assert!(map("first").is_err());
    }

    #[test]
    fn scrape_options_are_honoured_or_refused() {
        let read = |body: Value| {
            let body: FirecrawlScrapeRequest = serde_json::from_value(body).expect("body");
            body.to_scrape_request().map(|r| r.options)
        };
        // What firecrawl-py 4.63 sends with every scrape that has any option.
        let out = read(json!({
            "url": "a.com", "onlyMainContent": true, "mobile": false, "removeBase64Images": true,
            "fastMode": false, "blockAds": true, "maxAge": 14_400_000, "storeInCache": true,
            "origin": "python-sdk@4.63.0", "integration": "x", "actions": [],
            "parsers": ["pdf", { "type": "pdf", "mode": "auto", "maxPages": null }],
            "timeoutBehavior": "fail", "location": { "languages": ["de-DE", "en"] },
        }))
        .expect("translate");
        assert_eq!(out.max_age_ms, Some(14_400_000));
        assert!(out.store_in_cache);
        assert_eq!(out.headers.get("accept-language"), Some("de-DE,en;q=0.9"));
        let fresh = read(json!({ "url": "a.com", "maxAge": 0, "zeroDataRetention": true }));
        let fresh = fresh.expect("translate");
        assert_eq!((fresh.max_age_ms, fresh.store_in_cache), (Some(0), false));

        for (option, value) in [
            ("waitFor", json!("#content")),
            ("mobile", json!(true)),
            ("parsers", json!([])),
            ("parsers", json!(["pdf", "image"])),
            ("parsers", json!([{ "type": "pdf", "mode": "ocr" }])),
            ("parsers", json!([{ "type": "pdf", "maxPages": 2 }])),
            ("minAge", json!(5)),
            ("lockdown", json!(true)),
            ("skipTlsVerification", json!(true)),
            ("removeBase64Images", json!(false)),
            ("timeoutBehavior", json!("partial")),
            ("location", json!({ "country": "DE" })),
            ("location", json!({ "languages": ["de\r\nX: y"] })),
            ("onlyMainContnet", json!(true)),
            ("actions", json!([{ "type": "wait" }])),
        ] {
            let mut body = json!({ "url": "a.com" });
            body[option] = value;
            let error = read(body).expect_err(option);
            assert!(error.fix.is_some(), "{option}");
        }
        let twice = json!({
            "url": "a.com", "headers": { "Accept-Language": "fr" },
            "location": { "languages": ["de"] },
        });
        assert!(read(twice).is_err());
    }

    #[test]
    fn unknown_crawl_and_map_options_are_refused() {
        for (option, value) in [
            ("deduplicateSimilarURLs", json!(false)),
            ("robotsUserAgent", json!("x")),
            ("maxPages", json!(3)),
        ] {
            let body = json!({ "url": "https://a.com/", option: value });
            assert!(crawl(body).is_err(), "{option}");
        }
        let map = |body: Value| {
            let body: FirecrawlMapRequest = serde_json::from_value(body).expect("body");
            body.to_map_request()
        };
        let out = map(json!({ "url": "a.com", "ignoreCache": true, "integration": "x" }));
        assert!(out.expect("translate").ignore_query, "Firecrawl's default");
        let keep = map(json!({ "url": "a.com", "ignoreQueryParameters": false }));
        assert!(!keep.expect("translate").ignore_query);
        assert!(map(json!({ "url": "a.com", "location": { "country": "DE" } })).is_err());
    }

    #[test]
    fn batches() {
        let batch = |body: Value| {
            let body: FirecrawlBatchRequest = serde_json::from_value(body).expect("body");
            body.to_crawl_request()
        };
        let urls = json!(["https://a.com/1", "b.com", "mailto:x@y.z", "http://"]);
        let (request, invalid) = batch(json!({
            "urls": urls, "ignoreInvalidURLs": true, "maxConcurrency": 3,
            "formats": ["markdown"], "integration": "x",
        }))
        .expect("translate");
        let taken: Vec<_> = request.urls.iter().map(Url::as_str).collect();
        assert_eq!(taken, ["https://a.com/1", "https://b.com/"]);
        assert_eq!(invalid, ["mailto:x@y.z", "http://"]);
        assert_eq!(request.concurrency, 3);

        let good = json!(["https://a.com/"]);
        for bad in [
            json!({ "urls": urls }),
            json!({ "urls": [] }),
            json!({ "urls": good, "webhook": "https://b.com" }),
            json!({ "urls": good, "appendToId": "x" }),
            json!({ "urls": good, "zeroDataRetention": true }),
            json!({ "urls": good, "maxConcurency": 3 }),
        ] {
            assert!(batch(bad.clone()).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_crawl_stays_below_its_start_unless_told_otherwise() {
        for (url, pattern) in [
            ("https://a.com", None),
            ("https://a.com/index.html", None),
            ("https://a.com/docs", Some(r"^\/docs(?:[/?]|$)")),
            ("https://a.com/docs/", Some(r"^\/docs(?:[/?]|$)")),
            ("https://a.com/v1.2/", Some(r"^\/v1\.2(?:[/?]|$)")),
            ("https://a.com/docs/index.html?x=1", Some(r"^\/docs/")),
        ] {
            let paths = |body| crawl(body).expect("translate").include_paths;
            let expected: Vec<String> = pattern.map(str::to_owned).into_iter().collect();
            assert_eq!(paths(json!({ "url": url })), expected, "{url}");
            assert_eq!(
                paths(json!({ "url": url, "crawlEntireDomain": false })),
                expected
            );
            let entire = json!({ "url": url, "crawlEntireDomain": true });
            assert!(paths(entire).is_empty());
        }
        let full = crawl(json!({ "url": "https://a.com/docs", "regexOnFullURL": true }));
        assert_eq!(
            full.expect("translate").include_paths,
            [r"^[a-z]+://[^/]+\/docs(?:[/?]|$)"]
        );

        let mut body = json!({ "url": "https://a.com/docs", "includePaths": ["^/blog"] });
        assert_eq!(
            crawl(body.clone()).expect("translate").include_paths,
            ["^/blog"]
        );
        body["crawlEntireDomain"] = false.into();
        assert!(
            crawl(body).is_err(),
            "both limits at once cannot be expressed"
        );
    }
}
