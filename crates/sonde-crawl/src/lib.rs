//! Scrape pipeline, crawl jobs and site maps.
//!
//! [`DefaultCrawler`] implements [`sonde_proto::Crawler`] on top of the engine
//! traits. [`Crawler::scrape`] is the single scrape path: REST, MCP, the CLI and
//! crawl jobs all go through the same fetch → escalate → extract pipeline.
//!
//! Jobs and their frontier live in SQLite (WAL). Proxy credentials and credential
//! headers are kept in memory only; a job that needs them fails after a restart.
//! Processes may share the database: each job is run by the one that holds its lease.
//!
//! ```no_run
//! # fn build(fetcher: std::sync::Arc<dyn sonde_proto::Fetcher>,
//! #          extractor: std::sync::Arc<dyn sonde_proto::Extractor>)
//! #          -> sonde_proto::SondeResult<()> {
//! let crawler = sonde_crawl::DefaultCrawler::builder(fetcher, extractor)
//!     .data_dir("./data")
//!     .build()?;
//! # let _ = crawler; Ok(())
//! # }
//! ```

mod discovery;
mod elements;
mod job;
mod login;
mod map;
mod politeness;
mod robots;
mod scrape;
mod signals;
mod store;
#[cfg(test)]
mod tests;
mod urls;

pub use robots::{ROBOTS_AGENT, Robots};
pub use urls::{dedup_key, normalize_url};

use dashmap::DashMap;
use politeness::{HostLimiter, Slots};
use scrape::{Pipeline, millis};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sonde_proto::{
    BrowserPool, ChallengeVerdict, CrawlChanges, CrawlJob, CrawlJobStatus, CrawlPage, CrawlRequest,
    Crawler, EgressGuard, ErrorCode, ExtractFormat, ExtractedPage, Extractor, Fetcher, MapRequest,
    MapResponse, Record, RenderMode, ScrapeRequest, ScrapeResponse, SondeError, SondeResult,
    async_trait, new_id,
};
use sonde_sources::Sources;
use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{Arc, Once},
    time::{Duration, Instant},
};
use store::{NewPage, Store};
use tokio::{
    runtime::Handle,
    sync::broadcast,
    time::{MissedTickBehavior, interval, timeout},
};
use tokio_util::sync::CancellationToken;
use urls::Identity;

/// Database file inside the data directory.
pub const DATABASE_FILE: &str = "crawl.db";

const MAX_PAGES: usize = 100_000;

/// Also how soon a job cancelled by another process stops. Far below the lease, so that
/// a busy machine does not lose its jobs.
const HEARTBEAT: Duration = Duration::from_secs(2);
const EVICT_EVERY: Duration = Duration::from_secs(600);
/// No copy of a page is served or kept beyond this, whatever a request accepts.
const MAX_CACHE_AGE: Duration = Duration::from_secs(7 * 24 * 3600);

#[derive(Debug, Clone)]
struct Settings {
    cache_ttl: Duration,
    cache_max_bytes: u64,
    host_delay: Duration,
    max_crawl_delay: Duration,
    per_host_concurrency: usize,
    max_concurrency: usize,
    max_pages: usize,
    max_jobs: usize,
    retention: Option<Duration>,
    store_max_bytes: Option<u64>,
}

/// Bounded concurrent DOM extractions so a burst of scrapes stays inside a small server's RAM.
const MAX_CONCURRENT_EXTRACTS: usize = 16;

impl Default for Settings {
    fn default() -> Self {
        Self {
            cache_ttl: Duration::ZERO,
            cache_max_bytes: 256 * 1024 * 1024,
            host_delay: Duration::from_millis(100),
            max_crawl_delay: Duration::from_secs(30),
            per_host_concurrency: 4,
            max_concurrency: 64,
            max_pages: 64,
            max_jobs: 8,
            retention: None,
            store_max_bytes: None,
        }
    }
}

/// Configures a [`DefaultCrawler`].
#[must_use]
pub struct CrawlerBuilder {
    pipeline: Pipeline,
    database: Option<PathBuf>,
    settings: Settings,
    sources: Option<Arc<Sources>>,
    resume: bool,
}

impl CrawlerBuilder {
    /// Chromium for pages that need it. Without one, `render: auto` stays on HTTP.
    pub fn browser(mut self, pool: Arc<dyn BrowserPool>) -> Self {
        self.pipeline.browser = Some(pool);
        self
    }

    /// Tell whether `SondeConfig::fallback_proxies` is set for the browser. Pages that turn
    /// a direct render away are then rendered through it. Default false.
    pub fn fallback_proxy(mut self, available: bool) -> Self {
        self.pipeline.fallback_proxy = available;
        self
    }

    /// Refuse forbidden targets before any work. The fetcher and the browser enforce
    /// the SSRF policy themselves; this is the extra, early check.
    pub fn egress(mut self, guard: Arc<dyn EgressGuard>) -> Self {
        self.pipeline.egress = Some(guard);
        self
    }

    /// Ask these first for a site they know.
    pub fn sources(mut self, sources: Arc<Sources>) -> Self {
        self.sources = Some(sources);
        self
    }

    /// Persist to `dir/crawl.db`. The default is an in-memory database.
    pub fn data_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.database = Some(dir.into().join(DATABASE_FILE));
        self
    }

    /// Reuse successful scrapes for `ttl` when a request does not set `max_age_ms` itself.
    /// Requests with custom headers or a proxy are never cached, and crawl jobs always
    /// fetch fresh. Off by default.
    pub fn cache_ttl(mut self, ttl: Duration) -> Self {
        self.settings.cache_ttl = ttl;
        self
    }

    /// The oldest copies go when all together exceed this many MiB. Default 256.
    pub fn cache_max_mb(mut self, mb: u64) -> Self {
        self.settings.cache_max_bytes = mb.saturating_mul(1024 * 1024);
        self
    }

    /// Minimum pause between crawl requests to one host. Default 100 ms.
    pub fn host_delay(mut self, delay: Duration) -> Self {
        self.settings.host_delay = delay;
        self
    }

    /// Parallel requests per host in one job. Default 4.
    pub fn per_host_concurrency(mut self, n: usize) -> Self {
        self.settings.per_host_concurrency = n.max(1);
        self
    }

    /// Pages fetched or extracted at the same time, by scrapes and all jobs together.
    /// Default 64.
    pub fn max_concurrent_pages(mut self, n: usize) -> Self {
        self.settings.max_pages = n;
        self
    }

    /// Jobs running at the same time; more stay `queued`. Default 8.
    pub fn max_running_jobs(mut self, n: usize) -> Self {
        self.settings.max_jobs = n;
        self
    }

    /// Delete finished jobs after this many hours. 0, the default, keeps them. Only a
    /// crawler that resumes jobs deletes any.
    pub fn retention_hours(mut self, hours: u64) -> Self {
        self.settings.retention =
            (hours > 0).then(|| Duration::from_secs(hours.saturating_mul(3600)));
        self
    }

    /// Delete the oldest finished jobs while all stored results together exceed this
    /// many MiB. 0, the default, is unlimited. Only a crawler that resumes jobs deletes
    /// any.
    pub fn store_max_mb(mut self, mb: u64) -> Self {
        self.settings.store_max_bytes = (mb > 0).then(|| mb.saturating_mul(1024 * 1024));
        self
    }

    /// Whether to run unfinished jobs whose process is gone, now and later. Default true;
    /// turn it off in one-shot processes that share a data directory with a server.
    pub fn resume(mut self, resume: bool) -> Self {
        self.resume = resume;
        self
    }

    /// Open the database and resume unfinished jobs.
    ///
    /// Resuming needs a Tokio runtime.
    pub fn build(mut self) -> SondeResult<DefaultCrawler> {
        if self.resume && Handle::try_current().is_err() {
            return Err(SondeError::internal(
                "resuming crawl jobs needs a Tokio runtime",
            ));
        }
        let store = Store::open(self.database.as_deref())?;
        self.pipeline.slots = Slots::new(self.settings.max_pages);
        self.pipeline.extract_slots =
            Slots::new(self.settings.max_pages.min(MAX_CONCURRENT_EXTRACTS));
        let inner = Arc::new(Inner {
            pipeline: self.pipeline,
            store,
            job_slots: Slots::new(self.settings.max_jobs),
            limiter: HostLimiter::default(),
            settings: self.settings,
            sources: self.sources,
            logos: DashMap::new(),
            active: DashMap::new(),
            events: broadcast::channel(256).0,
            shutdown: CancellationToken::new(),
            heartbeat: Once::new(),
        });
        if self.resume {
            inner.spawn_until_shutdown(Inner::adopt_jobs);
            inner.spawn_until_shutdown(Inner::evict_old);
        }
        Ok(DefaultCrawler { inner })
    }
}

struct Active {
    stop: CancellationToken,
    /// The request as submitted, only when it holds credentials the database omits.
    secrets: Option<CrawlRequest>,
}

struct Inner {
    pipeline: Pipeline,
    store: Store,
    limiter: HostLimiter,
    job_slots: Slots,
    settings: Settings,
    sources: Option<Arc<Sources>>,
    /// Pictures that signals look for, by URL.
    logos: DashMap<String, sonde_sources::logo::Logo>,
    active: DashMap<String, Active>,
    events: broadcast::Sender<CrawlJob>,
    shutdown: CancellationToken,
    /// Started with the first job.
    heartbeat: Once,
}

impl Inner {
    fn spawn(self: &Arc<Self>, id: String, secrets: Option<CrawlRequest>) {
        let stop = self.shutdown.child_token();
        self.active.insert(
            id.clone(),
            Active {
                stop: stop.clone(),
                secrets,
            },
        );
        tokio::spawn(job::run(self.clone(), id, stop));
        self.heartbeat
            .call_once(|| self.spawn_until_shutdown(Self::keep_leases));
    }

    fn spawn_until_shutdown<F: Future<Output = ()> + Send + 'static>(
        self: &Arc<Self>,
        work: impl FnOnce(Arc<Self>) -> F,
    ) {
        tokio::spawn(
            self.shutdown
                .clone()
                .run_until_cancelled_owned(work(self.clone())),
        );
    }

    /// Keep our jobs ours, and stop those that somebody else ended or took over.
    async fn keep_leases(self: Arc<Self>) {
        let mut tick = interval(HEARTBEAT);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let ids: Vec<String> = self.active.iter().map(|a| a.key().clone()).collect();
            if ids.is_empty() {
                continue;
            }
            match self.store.renew(ids).await {
                Ok(lost) => lost.iter().for_each(|id| self.stop(id)),
                Err(e) => tracing::warn!(code = %e.code, "cannot renew crawl leases"),
            }
        }
    }

    /// Run the jobs that other processes left behind.
    async fn adopt_jobs(self: Arc<Self>) {
        let mut tick = interval(HEARTBEAT);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            match self.store.claim().await {
                Ok(ids) => ids.into_iter().for_each(|id| self.spawn(id, None)),
                Err(e) => tracing::warn!(code = %e.code, "cannot look for crawls to resume"),
            }
        }
    }

    async fn evict_old(self: Arc<Self>) {
        let mut tick = interval(EVICT_EVERY);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let Settings {
            retention,
            store_max_bytes,
            ..
        } = self.settings;
        loop {
            tick.tick().await;
            if let Err(e) = self.store.cache_expire(MAX_CACHE_AGE).await {
                tracing::warn!(code = %e.code, "cannot delete old copies of pages");
            }
            if retention.is_none() && store_max_bytes.is_none() {
                continue;
            }
            if let Err(e) = self.store.evict(retention, store_max_bytes).await {
                tracing::warn!(code = %e.code, "cannot delete old crawls");
            }
        }
    }

    fn stop(&self, id: &str) {
        if let Some(active) = self.active.get(id) {
            active.stop.cancel();
        }
    }

    fn holds_secrets(&self, id: &str) -> bool {
        self.active.get(id).is_some_and(|a| a.secrets.is_some())
    }

    fn secrets(&self, id: &str) -> Option<CrawlRequest> {
        self.active.get(id).and_then(|a| a.secrets.clone())
    }

    fn forget(&self, id: &str) {
        self.active.remove(id);
    }
}

fn sitemap_conflict() -> SondeError {
    SondeError::invalid("sitemap_only and ignore_sitemap exclude each other")
        .with_fix("Set only one of them.")
}

/// The crawler behind `sonde`. Dropping it stops running jobs; they resume the next
/// time a crawler opens the same database.
pub struct DefaultCrawler {
    inner: Arc<Inner>,
}

impl Drop for DefaultCrawler {
    fn drop(&mut self) {
        self.inner.shutdown.cancel();
        if !self.inner.active.is_empty() {
            self.inner.store.release();
        }
    }
}

impl DefaultCrawler {
    /// Cancel every job this process is running. Without it, another process on the same
    /// data directory finishes them.
    pub async fn cancel_own(&self) {
        let own: Vec<String> = self.inner.active.iter().map(|j| j.key().clone()).collect();
        for id in own {
            if let Err(e) = self.cancel(&id).await {
                tracing::warn!(job = id, code = %e.code, "could not cancel a crawl");
            }
        }
    }

    pub fn builder(fetcher: Arc<dyn Fetcher>, extractor: Arc<dyn Extractor>) -> CrawlerBuilder {
        CrawlerBuilder {
            pipeline: Pipeline {
                fallback_proxy: false,
                fetcher,
                extractor,
                browser: None,
                egress: None,
                slots: Slots::new(Settings::default().max_pages),
                extract_slots: Slots::new(MAX_CONCURRENT_EXTRACTS),
            },
            database: None,
            settings: Settings::default(),
            sources: None,
            resume: true,
        }
    }

    /// How old a copy may be and its key, or `None` when the request must not be cached.
    fn cache_key(&self, req: &ScrapeRequest) -> Option<(Duration, String)> {
        let options = &req.options;
        let max_age = match options.max_age_ms {
            Some(ms) => Duration::from_millis(ms).min(MAX_CACHE_AGE),
            None if self.inner.settings.cache_ttl.is_zero() => return None,
            None => self.inner.settings.cache_ttl.min(MAX_CACHE_AGE),
        };
        // Whatever a header says, the answer may be meant for this caller alone.
        if !options.headers.is_empty() || options.proxy.is_some() {
            return None;
        }
        let mut same = req.clone();
        same.options.max_age_ms = None;
        same.options.store_in_cache = true;
        same.options.timeout_ms = 0;
        let encoded = serde_json::to_vec(&same).ok()?;
        Some((max_age, hex::encode(Sha256::digest(encoded))))
    }
}

/// Only a plain request for the content: whoever asks for the page itself gets the page.
fn reads_site(req: &ScrapeRequest) -> bool {
    let o = &req.options;
    let content = |f| matches!(f, &ExtractFormat::Markdown | &ExtractFormat::Metadata);
    o.extract.formats.iter().all(content)
        && o.extract.include_tags.is_empty()
        && o.extract.exclude_tags.is_empty()
        && o.headers.is_empty()
        && o.proxy.is_none()
        && o.render == RenderMode::Auto
        && o.attributes.is_empty()
        && !o.images
        && !o.contacts
        && !o.tech
        && o.signals.is_empty()
}

/// Heading, a line with what is known, then the text.
fn section(record: &Record, level: &str) -> String {
    fn plain(value: &Value) -> String {
        match value {
            Value::String(s) => s.clone(),
            Value::Array(all) => all.iter().map(plain).collect::<Vec<_>>().join("; "),
            other => other.to_string(),
        }
    }
    let known = record
        .fields
        .iter()
        // Long addresses that only a program needs, which reads the fields.
        .filter(|(k, _)| *k != "media")
        .map(|(k, v)| format!("{k}: {}", plain(v)));
    let known: Vec<_> = [record.url.clone()]
        .into_iter()
        .chain(record.published_date.clone())
        .chain(known)
        .collect();
    let (title, known) = (&record.title, known.join(" · "));
    format!("{level} {title}\n\n{known}\n\n{}", record.text)
        .trim_end()
        .to_owned()
}

fn from_records(
    req: &ScrapeRequest,
    (source, records): (&str, Vec<Record>),
    started: Instant,
) -> ScrapeResponse {
    let level = ["#"].into_iter().chain(std::iter::repeat("##"));
    let sections = records
        .iter()
        .zip(level)
        .map(|(r, level)| section(r, level));
    let mut markdown = sections.collect::<Vec<_>>().join("\n\n");
    let all = req.options.max_items.is_some_and(|n| records.len() > n);
    if !all && records.iter().any(|r| r.cut) {
        markdown += "\n\nThe platform has more, but shows visitors without an account only this.";
    }
    ScrapeResponse {
        page: ExtractedPage {
            url: req.url.to_string(),
            final_url: req.url.to_string(),
            title: records.first().map(|r| r.title.clone()),
            word_count: markdown.split_whitespace().count(),
            markdown: Some(markdown),
            charset: "utf-8".into(),
            records,
            metadata: [("source".to_owned(), source.to_owned())].into(),
            ..ExtractedPage::default()
        },
        status: 200,
        challenge: ChallengeVerdict::default(),
        rendered: false,
        elapsed_ms: millis(started.elapsed()),
    }
}

#[async_trait]
impl Crawler for DefaultCrawler {
    async fn scrape(&self, mut req: ScrapeRequest) -> SondeResult<ScrapeResponse> {
        let started = Instant::now();
        let inner = &self.inner;
        inner.pipeline.check(&req.url, &req.options)?;
        let cached = self.cache_key(&req);
        let store = req.options.store_in_cache;
        if let Some((max_age, key)) = cached.as_ref().filter(|(age, _)| !age.is_zero()) {
            match inner.store.cache_get(key, *max_age).await {
                Ok(Some(mut hit)) => {
                    hit.elapsed_ms = millis(started.elapsed());
                    return Ok(hit);
                }
                Ok(None) => {}
                Err(e) => tracing::warn!(code = %e.code, "scrape cache read failed"),
            }
        }
        let budget = Duration::from_millis(req.options.timeout_ms);
        let queued = Instant::now();
        let slot = timeout(budget, inner.pipeline.slots.take())
            .await
            .map_err(|_| {
                SondeError::new(ErrorCode::CapacityExhausted, "too many pages in progress")
                    .with_fix("Retry later, or raise timeout_ms.")
            })?;
        let known = match &inner.sources {
            Some(sources) if reads_site(&req) => {
                sources.read(&req.url, req.options.max_items).await?
            }
            _ => None,
        };
        let response = match known {
            Some(found) => from_records(&req, found, started),
            None => {
                let spent = millis(queued.elapsed());
                req.options.timeout_ms = millis(budget).saturating_sub(spent).max(1);
                let sources = inner.sources.as_ref().filter(|_| reads_site(&req));
                if req.options.signals.is_empty() {
                    let page = inner
                        .pipeline
                        .scrape(req.clone(), false, None, slot)
                        .await?;
                    match sources.and_then(|s| s.parse(&req.url, &page.body)) {
                        Some(found) => ScrapeResponse {
                            rendered: page.response.rendered,
                            ..from_records(&req, found, started)
                        },
                        None => page.response,
                    }
                } else {
                    let (url, signals) = (req.url.clone(), req.options.signals.clone());
                    let delay = inner.settings.host_delay;
                    let done = inner.look(req, None, slot, delay, |_| true).await;
                    let done = done.unwrap_or_else(|e| signals::unanswered(&url, &signals, &e));
                    done.response
                }
            }
        };
        if let Some((_, key)) = cached.filter(|_| store)
            && (200..300).contains(&response.status)
            && !response.challenge.is_blocked()
            && let Err(e) = inner
                .store
                .cache_put(key, response.clone(), inner.settings.cache_max_bytes)
                .await
        {
            tracing::warn!(code = %e.code, "scrape cache write failed");
        }
        Ok(response)
    }

    async fn start(&self, mut req: CrawlRequest) -> SondeResult<CrawlJob> {
        let inner = &self.inner;
        inner.pipeline.check(&req.url, &req.scrape)?;
        // Nobody waits for the first page to learn this, so tell now.
        if let (Some(guard), Some(proxy)) = (&inner.pipeline.egress, &req.scrape.proxy) {
            guard.validate_proxy(proxy).await?;
        }
        if req.limit == 0 {
            return Err(SondeError::invalid("limit must be at least 1"));
        }
        if req.sitemap_only && req.ignore_sitemap {
            return Err(sitemap_conflict());
        }
        let is_batch = !req.urls.is_empty();
        if is_batch && req.incremental {
            return Err(
                SondeError::invalid("`urls` cannot be crawled incrementally")
                    .with_fix("Drop `incremental`, or crawl the site from one `url`."),
            );
        }
        if req.urls.len() > MAX_PAGES {
            return Err(SondeError::invalid("too many `urls`")
                .with_fix(format!("Pass at most {MAX_PAGES}.")));
        }
        for url in &req.urls {
            inner.pipeline.check_url(url)?;
        }
        let formats = &mut req.scrape.extract.formats;
        if req.incremental && !formats.contains(&ExtractFormat::Markdown) {
            formats.push(ExtractFormat::Markdown);
        }
        req.limit = req.limit.min(MAX_PAGES);
        let identity = Identity::new(&inner.pipeline, &req);
        req.url = identity.normalize(&req.url);
        job::PathFilter::new(&req)?;

        let seeds: Vec<NewPage> = if is_batch {
            // Listed pages are taken as they are: the caller looks for exactly these.
            let mut seen = HashSet::new();
            let unique = std::mem::take(&mut req.urls).into_iter();
            let unique: Vec<_> = unique.filter(|u| seen.insert(u.clone())).collect();
            let pages = unique.iter().map(|url| NewPage::seed(url.to_string(), url));
            let pages = pages.collect();
            req.limit = unique.len();
            req.urls = unique;
            pages
        } else {
            vec![NewPage::seed(identity.key(&req.url), &req.url)]
        };
        let job = CrawlJob {
            id: new_id(if is_batch { "batch" } else { "crawl" }),
            status: CrawlJobStatus::Queued,
            url: seeds[0].url.clone(),
            total: seeds.len(),
            completed: 0,
            failed: 0,
            created_at: chrono::Utc::now(),
            finished_at: None,
            error: None,
        };
        inner.store.create_job(job.clone(), &req, seeds).await?;
        let has_secrets = req
            .scrape
            .proxy
            .as_ref()
            .is_some_and(|p| p.has_credentials())
            || req
                .scrape
                .headers
                .iter()
                .any(|(k, _)| scrape::is_credential_header(k));
        inner.spawn(job.id.clone(), has_secrets.then_some(req));
        Ok(job)
    }

    async fn job(&self, id: &str) -> SondeResult<CrawlJob> {
        self.inner.store.job(id).await
    }

    async fn list(&self, limit: usize) -> SondeResult<Vec<CrawlJob>> {
        self.inner.store.list(limit).await
    }

    async fn pages(&self, id: &str, cursor: Option<&str>, limit: usize) -> SondeResult<CrawlPage> {
        self.inner.store.pages(id, cursor, limit).await
    }

    async fn changes(
        &self,
        id: &str,
        cursor: Option<&str>,
        limit: usize,
    ) -> SondeResult<CrawlChanges> {
        self.inner.store.changes(id, cursor, limit).await
    }

    async fn cancel(&self, id: &str) -> SondeResult<CrawlJob> {
        let inner = &self.inner;
        // The coordinator announces its own jobs. It must find them terminal once it stops,
        // so store first.
        let ran_here = inner.active.contains_key(id);
        let cancelled = inner.store.cancel_job(id).await?;
        let job = inner.store.job(id).await?;
        inner.stop(id);
        if cancelled && !ran_here && !inner.active.contains_key(id) {
            let _ = inner.events.send(job.clone());
        }
        Ok(job)
    }

    fn subscribe(&self) -> broadcast::Receiver<CrawlJob> {
        self.inner.events.subscribe()
    }

    async fn map(&self, req: MapRequest) -> SondeResult<MapResponse> {
        map::run(&self.inner.pipeline, &self.inner.limiter, req).await
    }
}
