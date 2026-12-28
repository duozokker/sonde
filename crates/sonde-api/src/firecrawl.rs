//! Firecrawl v2: `camelCase` on the wire, `sonde-proto` behind it.

use crate::{ApiError, ApiResult, ApiState, error::ApiJson};
use axum::{
    Json,
    extract::{Path, RawQuery, State},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sonde_proto::{
    BrowserProfile, CrawlJob, CrawlJobStatus, CrawlRequest, ErrorCode, ExtractFormat, HeaderList,
    MapLink, MapRequest, ProxyConfig, RenderMode, ScrapeOptions, ScrapeRequest, ScrapeResponse,
    Sensitive, SondeError, SondeResult, Url,
};
use std::collections::BTreeMap;

const MAX_TIMEOUT_MS: u64 = 300_000;
const MAX_WAIT_MS: u64 = 60_000;
const MAX_CRAWL_LIMIT: usize = 100_000;
const MAX_CONCURRENCY: usize = 32;
const MAX_MAP_LIMIT: usize = 100_000;
const DEFAULT_PAGE_SIZE: usize = 100;
const MAX_PAGE_SIZE: usize = 1000;

/// `"markdown"` or `{"type":"markdown"}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum FormatSpec {
    Name(String),
    Object {
        #[serde(rename = "type")]
        kind: String,
    },
}

/// Scrape options. Firecrawl options Sonde has no use for (`maxAge`, `mobile`,
/// `blockAds`, …) are ignored.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct FirecrawlScrapeOptions {
    pub formats: Option<Vec<FormatSpec>>,
    pub only_main_content: Option<bool>,
    pub include_tags: Option<Vec<String>>,
    pub exclude_tags: Option<Vec<String>>,
    pub headers: Option<HeaderList>,
    /// Milliseconds. Implies rendering unless `render` says otherwise.
    pub wait_for: Option<u64>,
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
}

fn format_of(name: &str) -> SondeResult<ExtractFormat> {
    Ok(match name {
        "markdown" => ExtractFormat::Markdown,
        "html" => ExtractFormat::Html,
        "rawHtml" => ExtractFormat::RawHtml,
        "text" => ExtractFormat::Text,
        "links" => ExtractFormat::Links,
        "metadata" => ExtractFormat::Metadata,
        _ => {
            return Err(SondeError::invalid("unsupported scrape format")
                .with_fix("Use markdown, html, rawHtml, text, links or metadata."));
        }
    })
}

impl FirecrawlScrapeOptions {
    pub fn to_scrape_options(&self) -> SondeResult<ScrapeOptions> {
        if self.actions.as_ref().is_some_and(|a| !a.is_empty()) {
            return Err(SondeError::invalid("`actions` are not supported")
                .with_fix("Create a browser session and use POST /v1/sessions/{id}/act."));
        }
        let mut out = ScrapeOptions::default();
        if let Some(specs) = &self.formats {
            let mut formats = Vec::new();
            for spec in specs {
                let format = format_of(match spec {
                    FormatSpec::Name(n) => n,
                    FormatSpec::Object { kind } => kind,
                })?;
                if !formats.contains(&format) {
                    formats.push(format);
                }
            }
            if !formats.contains(&ExtractFormat::Metadata) {
                formats.push(ExtractFormat::Metadata);
            }
            out.extract.formats = formats;
        }
        if let Some(v) = self.only_main_content {
            out.extract.only_main_content = v;
        }
        out.extract.include_tags = self.include_tags.clone().unwrap_or_default();
        out.extract.exclude_tags = self.exclude_tags.clone().unwrap_or_default();
        out.headers = self.headers.clone().unwrap_or_default();
        out.wait_ms = self.wait_for.unwrap_or(0).min(MAX_WAIT_MS);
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

/// One scraped page. Every string is untrusted web content.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct FirecrawlDocument {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub markdown: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub html: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_html: Option<String>,
    /// Sonde extension.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub links: Option<Vec<String>>,
    pub metadata: BTreeMap<String, Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

impl From<ScrapeResponse> for FirecrawlDocument {
    fn from(r: ScrapeResponse) -> Self {
        let page = r.page;
        let mut metadata: BTreeMap<String, Value> = page
            .metadata
            .into_iter()
            .map(|(k, v)| (k, Value::String(v)))
            .collect();
        if let Some(lang) = metadata.get("lang").cloned() {
            metadata.insert("language".into(), lang);
        }
        if let Some(title) = page.title {
            metadata.insert("title".into(), title.into());
        }
        if let Some(description) = page.description {
            metadata.insert("description".into(), description.into());
        }
        metadata.insert("sourceURL".into(), page.url.into());
        metadata.insert("url".into(), page.final_url.into());
        metadata.insert("statusCode".into(), r.status.into());
        metadata.insert("rendered".into(), r.rendered.into());
        Self {
            markdown: page.markdown,
            html: page.html,
            raw_html: page.raw_html,
            text: page.text,
            links: (!page.links.is_empty())
                .then(|| page.links.into_iter().map(|l| l.url).collect()),
            metadata,
            warning: r.challenge.is_blocked().then(|| {
                "The target answered with a bot wall; this is not the page's content.".into()
            }),
        }
    }
}

/// Keep only what was asked for, whatever the engine returned.
fn document(response: ScrapeResponse, formats: &[ExtractFormat]) -> FirecrawlDocument {
    let mut doc = FirecrawlDocument::from(response);
    let wants = |f| formats.contains(&f);
    if !wants(ExtractFormat::Markdown) {
        doc.markdown = None;
    }
    if !wants(ExtractFormat::Html) {
        doc.html = None;
    }
    if !wants(ExtractFormat::RawHtml) {
        doc.raw_html = None;
    }
    if !wants(ExtractFormat::Text) {
        doc.text = None;
    }
    if !wants(ExtractFormat::Links) {
        doc.links = None;
    } else if doc.links.is_none() {
        doc.links = Some(Vec::new());
    }
    doc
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
        if self.webhook.as_ref().is_some_and(|w| !w.is_null()) {
            return Err(SondeError::invalid("webhooks are not supported")
                .with_fix("Poll GET /v2/crawl/{id} instead."));
        }
        if self.prompt.is_some() {
            return Err(SondeError::invalid("`prompt` is not supported")
                .with_fix("Set includePaths, excludePaths and limit directly."));
        }
        if self.zero_data_retention == Some(true) {
            return Err(SondeError::invalid(
                "`zeroDataRetention` is not supported: crawl results are stored",
            )
            .with_fix("Drop it, or fetch pages one by one with POST /v2/scrape."));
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
        Ok(out)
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
}

impl FirecrawlMapRequest {
    pub fn to_map_request(&self) -> SondeResult<MapRequest> {
        let mut out = MapRequest::new(parse_url(&self.url)?);
        out.search = self.search.clone();
        if let Some(v) = self.limit {
            out.limit = v.min(MAX_MAP_LIMIT);
        }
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
    let formats = request.options.extract.formats.clone();
    let response = compat(state.runtime().crawler().scrape(request).await)?;
    Ok(Json(Success {
        success: true,
        data: document(response, &formats),
    }))
}

pub(crate) async fn start_crawl(
    State(state): State<ApiState>,
    ApiJson(body): ApiJson<FirecrawlCrawlRequest>,
) -> ApiResult<Json<CrawlStarted>> {
    let request = compat(body.to_crawl_request())?;
    let formats = request.scrape.extract.formats.clone();
    let job = compat(state.runtime().crawler().start(request).await)?;
    state.remember_crawl(&job.id, formats);
    Ok(Json(CrawlStarted {
        success: true,
        url: crawl_url(&state, &job.id),
        id: job.id,
    }))
}

fn crawl_url(state: &ApiState, id: &str) -> String {
    format!("{}/v2/crawl/{id}", state.config().base_url())
}

/// `?cursor=` continues where `next` left off; `?limit=` sizes the page.
pub(crate) async fn crawl_status(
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
            let mut url = Url::parse(&crawl_url(&state, &id)).ok()?;
            url.query_pairs_mut().append_pair("cursor", &c);
            if explicit_limit {
                url.query_pairs_mut()
                    .append_pair("limit", &limit.to_string());
            }
            Some(url.into())
        });
    let formats = state.crawl_formats(&id);
    let mut data = Vec::new();
    let mut errors = Vec::new();
    for item in page.items {
        if let Some(result) = item.result {
            data.push(match &formats {
                Some(formats) => document(result, formats),
                // Started elsewhere or before a restart: pass through.
                None => result.into(),
            });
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
        }))
        .expect("translate");
        assert!(out.ignore_query && out.match_full_url && out.sitemap_only);
        assert!(!out.ignore_sitemap);

        let refused = crawl(json!({ "url": "https://a.com/", "zeroDataRetention": true }));
        assert!(refused.expect_err("refused").message.contains("stored"));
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
