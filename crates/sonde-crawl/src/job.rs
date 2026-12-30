//! The coordinator of one crawl job: polite, concurrent, breadth-first.

use crate::{
    Inner, MAX_PAGES,
    discovery::{Net, RobotsState, SITEMAP_BACKLOG},
    politeness::Pace,
    scrape::{Known, Scraped, is_credential_header},
    signals,
    store::{Change, NewPage, PageRecord, PageRow, PageState, Previous, Stamp, StoredPage},
    urls::{Identity, Scope, Section, bare_host, is_asset, origin_of},
};
use chrono::{DateTime, NaiveDate, Utc};
use dashmap::DashMap;
use regex::Regex;
use sonde_proto::{
    ChallengeKind, CrawlJobStatus, CrawlRequest, ErrorCode, RenderMode, ScrapeRequest,
    SitemapEntry, SondeError, SondeResult,
};
use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};
use tokio::{
    sync::{OnceCell, mpsc},
    task::{Id, JoinSet},
    time::{Instant, sleep},
};
use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};
use url::Url;

const MAX_LINKS_PER_PAGE: usize = 10_000;
const RATE_LIMIT_RETRIES: u32 = 2;
/// Once the pause of a site that does not say how long, and a little.
const PATIENCE: Duration = Duration::from_secs(61);
const MAX_PATTERNS: usize = 100;
const MAX_PATTERN_LEN: usize = 1000;
const MAX_FINISH_PAUSE: Duration = Duration::from_secs(30);

/// Compiled `include_paths` / `exclude_paths`.
#[derive(Debug, Default)]
pub(crate) struct PathFilter {
    include: Vec<Regex>,
    exclude: Vec<Regex>,
    full_url: bool,
}

impl PathFilter {
    pub fn new(req: &CrawlRequest) -> SondeResult<Self> {
        let compile = |patterns: &[String]| {
            if patterns.len() > MAX_PATTERNS || patterns.iter().any(|p| p.len() > MAX_PATTERN_LEN) {
                return Err(SondeError::invalid("too many or too long path patterns"));
            }
            patterns
                .iter()
                .map(|p| {
                    Regex::new(p).map_err(|_| {
                        SondeError::invalid(format!("invalid path pattern `{p}`"))
                            .with_fix("Use a regular expression such as ^/docs/.")
                    })
                })
                .collect::<SondeResult<Vec<_>>>()
        };
        Ok(Self {
            include: compile(&req.include_paths)?,
            exclude: compile(&req.exclude_paths)?,
            full_url: req.match_full_url,
        })
    }

    fn allows(&self, url: &Url) -> bool {
        let path = if self.full_url {
            url.as_str()
        } else {
            url.path()
        };
        !self.exclude.iter().any(|r| r.is_match(path))
            && (self.include.is_empty() || self.include.iter().any(|r| r.is_match(path)))
    }
}

/// State shared by the page tasks of one job.
struct Context {
    inner: Arc<Inner>,
    request: CrawlRequest,
    identity: Identity,
    seed: Url,
    robots: DashMap<String, Arc<OnceCell<RobotsState>>>,
    /// The crawl this one is compared with.
    previous: Option<Previous>,
    /// How much longer the job may wait for sites that want a pause, and until when it does.
    patience: Mutex<(Duration, Instant)>,
}

impl Context {
    /// Wait until the site may be asked again, unless the job has waited enough. Pages that
    /// wait at the same time count once.
    async fn rest(&self, refusal: &SondeError) -> bool {
        let pause = Duration::from_millis(refusal.retry_after_ms.unwrap_or(1000));
        {
            let mut patience = self.patience.lock().unwrap_or_else(PoisonError::into_inner);
            let (left, until) = *patience;
            let end = Instant::now() + pause;
            let Some(left) = left.checked_sub(end - until.max(Instant::now())) else {
                return false;
            };
            *patience = (left, until.max(end));
        }
        sleep(pause).await;
        true
    }

    /// The request lists its pages.
    fn is_batch(&self) -> bool {
        !self.request.urls.is_empty()
    }

    /// The page as the previous crawl got it, if the server can tell whether it changed.
    async fn known(&self, page: &PageRow) -> Option<Known> {
        let previous = self.previous.as_ref()?;
        // What one account got to see is no answer for another, and a rendered page is
        // more than its document.
        let headers = &self.request.scrape.headers;
        if headers.iter().any(|(k, _)| is_credential_header(k))
            || self.request.scrape.render == RenderMode::Always
        {
            return None;
        }
        let known = self.inner.store.known_page(&previous.id, &page.key).await;
        known.unwrap_or_else(|e| {
            tracing::warn!(code = %e.code, "cannot read the previous crawl");
            None
        })
    }

    fn job_delay(&self) -> Duration {
        self.inner
            .settings
            .host_delay
            .max(Duration::from_millis(self.request.delay_ms))
    }

    fn net<'a>(&'a self, delay: Duration) -> Net<'a> {
        Net {
            pipeline: &self.inner.pipeline,
            limiter: &self.inner.limiter,
            options: &self.request.scrape,
            delay,
        }
    }

    /// `robots.txt` of the URL's origin, fetched once per job.
    async fn robots(&self, url: &Url) -> RobotsState {
        let cell = self
            .robots
            .entry(origin_of(url).into())
            .or_default()
            .clone();
        cell.get_or_init(async || {
            let mut attempt = 0;
            loop {
                match self.net(self.job_delay()).robots(url).await {
                    // Every page of the site depends on it.
                    RobotsState::Unreachable(e)
                        if e.code == ErrorCode::RateLimited
                            && attempt < RATE_LIMIT_RETRIES
                            && self.rest(&e).await =>
                    {
                        attempt += 1;
                    }
                    known => return known,
                }
            }
        })
        .await
        .clone()
    }

    /// Without any I/O: is this URL known to be disallowed?
    fn known_disallowed(&self, url: &Url) -> bool {
        if self.request.ignore_robots {
            return false;
        }
        let cell = self.robots.get(origin_of(url).as_str()).map(|c| c.clone());
        matches!(
            cell.as_deref().and_then(OnceCell::get),
            Some(RobotsState::Rules(r)) if !r.is_allowed(url)
        )
    }
}

enum Outcome {
    Done(Box<Scraped>),
    Failed(SondeError),
    Skipped,
}

struct PageDone {
    outcome: Outcome,
    /// The host refused at least one request for being too many.
    throttled: bool,
    /// `robots.txt` asks for a pause between requests.
    spaced: bool,
}

/// A batch that looks for signals has an answer for every site, also for one that failed.
async fn run_page(
    ctx: Arc<Context>,
    scope: Arc<Scope>,
    page: PageRow,
    url: Url,
    gap: Duration,
) -> PageDone {
    let mut done = load_page(ctx.clone(), scope, page, url.clone(), gap).await;
    let wanted = &ctx.request.scrape.signals;
    if let Outcome::Failed(e) = &done.outcome
        && ctx.is_batch()
        && !wanted.is_empty()
    {
        done.outcome = Outcome::Done(Box::new(signals::unanswered(&url, wanted, e)));
    }
    done
}

async fn load_page(
    ctx: Arc<Context>,
    scope: Arc<Scope>,
    page: PageRow,
    url: Url,
    gap: Duration,
) -> PageDone {
    let is_seed = page.depth == 0;
    let mut delay = ctx.job_delay().max(gap);
    let mut throttled = false;
    let mut spaced = false;
    let done = |outcome, throttled, spaced| PageDone {
        outcome,
        throttled,
        spaced,
    };
    let disallowed = || {
        SondeError::new(ErrorCode::Forbidden, "disallowed by robots.txt")
            .with_fix("Set ignore_robots if you are allowed to crawl this site.")
    };

    let mut rules = None;
    if !ctx.request.ignore_robots {
        match ctx.robots(&url).await {
            RobotsState::Rules(r) => rules = Some(r),
            RobotsState::Unreachable(e) => return done(Outcome::Failed(e), false, false),
        }
    }
    if let Some(rules) = &rules {
        if !rules.is_allowed(&url) {
            let outcome = if is_seed {
                Outcome::Failed(disallowed())
            } else {
                Outcome::Skipped
            };
            return done(outcome, false, false);
        }
        if let Some(asked) = rules.crawl_delay() {
            delay = delay.max(asked.min(ctx.inner.settings.max_crawl_delay));
            spaced = !asked.is_zero();
        }
    }

    let host = url.host_str().unwrap_or_default().to_owned();
    let mut options = ctx.request.scrape.clone();
    // Credentials meant for the seed site must not travel to other hosts. The caller named
    // every page of a batch, and what to send there.
    if !ctx.is_batch() && bare_host(&url) != bare_host(&ctx.seed) {
        options.headers.0.retain(|(k, _)| !is_credential_header(k));
    }

    let mut attempt = 0;
    loop {
        let slots = &ctx.inner.pipeline.slots;
        let slot = ctx.inner.limiter.wait(&host, delay, slots).await;
        let request = ScrapeRequest {
            url: url.clone(),
            options: options.clone(),
        };
        let known = ctx.known(&page).await;
        let loaded = if ctx.is_batch() && !options.signals.is_empty() {
            let allowed = |u: &Url| rules.as_ref().is_none_or(|r| r.is_allowed(u));
            ctx.inner.look(request, known, slot, delay, allowed).await
        } else {
            ctx.inner.pipeline.scrape(request, true, known, slot).await
        };
        match loaded {
            Ok(scraped) => {
                let response = &scraped.response;
                let landed = ctx.identity.normalize(&scraped.final_url);
                if !is_seed && landed != url {
                    if !scope.contains(&landed) {
                        let error = SondeError::new(
                            ErrorCode::Forbidden,
                            "redirected outside the crawl scope",
                        );
                        return done(Outcome::Failed(error), throttled, spaced);
                    }
                    if origin_of(&landed) == origin_of(&url)
                        && rules.as_ref().is_some_and(|r| !r.is_allowed(&landed))
                    {
                        return done(Outcome::Skipped, throttled, spaced);
                    }
                }
                // An empty SPA shell is a real (if thin) page; bot walls are not.
                let outcome = if response.challenge.is_blocked()
                    && response.challenge.kind != ChallengeKind::EmptySpaShell
                {
                    Outcome::Failed(response.challenge.to_error())
                } else {
                    Outcome::Done(Box::new(scraped))
                };
                return done(outcome, throttled, spaced);
            }
            Err(e) if e.code == ErrorCode::RateLimited => {
                throttled = true;
                if attempt == RATE_LIMIT_RETRIES || !ctx.rest(&e).await {
                    return done(Outcome::Failed(e), throttled, spaced);
                }
                attempt += 1;
            }
            Err(e) if e.is_retryable() && attempt == 0 => attempt += 1,
            Err(e) => return done(Outcome::Failed(e), throttled, spaced),
        }
    }
}

/// Send what the sitemaps of the seed's site list to `out`.
async fn read_sitemaps(ctx: Arc<Context>, out: mpsc::Sender<Vec<SitemapEntry>>) {
    let declared = match ctx.robots(&ctx.seed).await {
        RobotsState::Rules(r) => r.sitemaps().to_vec(),
        RobotsState::Unreachable(_) => return,
    };
    let timeout = Duration::from_millis(ctx.request.scrape.timeout_ms);
    let Some(deadline) = Instant::now().checked_add(timeout) else {
        return;
    };
    ctx.net(ctx.job_delay())
        // Filters and duplicates discard entries, so read more than `limit`.
        .sitemaps(&ctx.seed, &declared, MAX_PAGES, deadline, out)
        .await;
}

#[derive(Default)]
struct HostQueue {
    waiting: VecDeque<i64>,
    active: usize,
    spaced: bool,
    pace: Pace,
}

enum Step {
    Waiting(PageRow),
    Running,
    /// Finished, with the links to follow again should the page turn out to be closer.
    Done(Vec<Url>),
}

struct Visited {
    depth: u32,
    step: Step,
}

/// Sitemap entries outside the crawled section, for when nothing else is left.
#[derive(Default)]
struct Reserve {
    order: VecDeque<(String, Url)>,
    keys: HashSet<String>,
}

/// Known pages. Pending ones are queued per host so that a slow host never blocks the
/// others.
#[derive(Default)]
struct Frontier {
    /// Page id of every key ever accepted. The target of a redirect belongs to the page
    /// that led there.
    seen: HashMap<String, i64>,
    /// Unfinished pages, and finished ones while a shorter path to them may turn up.
    pages: HashMap<i64, Visited>,
    /// Number of unfinished pages per depth.
    open: BTreeMap<u32, usize>,
    hosts: HashMap<String, HostQueue>,
    rotation: VecDeque<String>,
    reserve: Reserve,
    /// Sitemaps are still being read. Their entries count as links of the seed.
    sitemap_open: bool,
    /// Pages that count towards the limit: all but the skipped ones.
    total: usize,
}

impl Frontier {
    fn queue(&mut self, page: PageRow) {
        self.seen.insert(page.key.clone(), page.id);
        let Ok(url) = Url::parse(&page.url) else {
            return;
        };
        let host = url.host_str().unwrap_or_default().to_owned();
        if !self.hosts.contains_key(&host) {
            self.rotation.push_back(host.clone());
        }
        let queue = self.hosts.entry(host).or_default();
        queue.waiting.push_back(page.id);
        *self.open.entry(page.depth).or_default() += 1;
        self.pages.insert(
            page.id,
            Visited {
                depth: page.depth,
                step: Step::Waiting(page),
            },
        );
    }

    fn restore(&mut self, StoredPage { row, state }: StoredPage) {
        self.total += usize::from(!matches!(state, PageState::Skipped));
        match state {
            PageState::Queued => self.queue(row),
            PageState::Done(Some(links)) => {
                let links = links.iter().filter_map(|l| Url::parse(l).ok()).collect();
                self.seen.insert(row.key, row.id);
                self.pages.insert(
                    row.id,
                    Visited {
                        depth: row.depth,
                        step: Step::Done(links),
                    },
                );
            }
            PageState::Done(None) | PageState::Skipped => {
                self.seen.insert(row.key, row.id);
            }
        }
    }

    /// Next page of the first host that has room, rotating between hosts.
    /// Also returns the gap to keep to the host's other requests.
    fn next(&mut self, per_host: usize) -> Option<(String, PageRow, Url, Duration)> {
        for _ in 0..self.rotation.len() {
            let host = self.rotation.pop_front()?;
            self.rotation.push_back(host.clone());
            let Some(queue) = self.hosts.get_mut(&host) else {
                continue;
            };
            let cap = if queue.spaced {
                1
            } else {
                queue.pace.slots(per_host)
            };
            while queue.active < cap {
                let Some(id) = queue.waiting.pop_front() else {
                    break;
                };
                // Entries dropped as redirect duplicates are gone.
                let Some(known) = self.pages.get_mut(&id) else {
                    continue;
                };
                if let Step::Waiting(page) = std::mem::replace(&mut known.step, Step::Running)
                    && let Ok(url) = Url::parse(&page.url)
                {
                    queue.active += 1;
                    return Some((host, page, url, queue.pace.gap()));
                }
            }
        }
        None
    }

    fn release(&mut self, host: &str, done: &PageDone, per_host: usize) {
        if let Some(queue) = self.hosts.get_mut(host) {
            queue.active = queue.active.saturating_sub(1);
            queue.spaced |= done.spaced;
            if done.throttled {
                queue.pace.refused();
            } else if matches!(done.outcome, Outcome::Done(_)) {
                queue.pace.answered(per_host);
            }
        }
    }

    fn leave_open(&mut self, depth: u32) {
        if let Some(n) = self.open.get_mut(&depth) {
            *n -= 1;
            if *n == 0 {
                self.open.remove(&depth);
            }
        }
    }

    /// Take a page out and return its current depth.
    fn close(&mut self, id: i64) -> Option<u32> {
        let known = self.pages.remove(&id)?;
        self.leave_open(known.depth);
        Some(known.depth)
    }

    fn is_waiting(&self, id: i64) -> bool {
        matches!(self.pages.get(&id), Some(k) if matches!(k.step, Step::Waiting(_)))
    }

    /// Whether an unfinished page could still link to one at `depth` on a shorter path.
    fn may_get_closer(&self, depth: u32) -> bool {
        let nearest = if self.sitemap_open {
            Some(0)
        } else {
            self.open.keys().next().copied()
        };
        nearest.is_some_and(|open| depth > open.saturating_add(1))
    }

    /// Forget the links of finished pages whose depth is final.
    fn settle(&mut self) {
        let mut pages = std::mem::take(&mut self.pages);
        pages.retain(|_, k| !matches!(k.step, Step::Done(_)) || self.may_get_closer(k.depth));
        self.pages = pages;
    }

    /// A page was found at `depth`. If that is closer than before, returns the links that
    /// have to be followed again from there.
    fn lower(&mut self, id: i64, depth: u32, change: &mut Change) -> Option<Vec<Url>> {
        let known = self.pages.get_mut(&id)?;
        if depth >= known.depth {
            return None;
        }
        let before = std::mem::replace(&mut known.depth, depth);
        change.moved.push((id, depth));
        let links = match &mut known.step {
            Step::Done(links) => return Some(links.clone()),
            Step::Waiting(page) => {
                page.depth = depth;
                None
            }
            Step::Running => None,
        };
        self.leave_open(before);
        *self.open.entry(depth).or_default() += 1;
        links
    }
}

struct Crawl {
    id: String,
    ctx: Arc<Context>,
    filter: PathFilter,
    scope: Arc<Scope>,
    section: Section,
    frontier: Frontier,
    revisited: bool,
}

impl Crawl {
    /// The URLs among `found` that this job may visit.
    fn relevant<'a>(&self, found: impl Iterator<Item = &'a str>) -> Vec<Url> {
        found
            .filter_map(|url| Url::parse(url).ok())
            .map(|url| self.ctx.identity.normalize(&url))
            .filter(|url| self.scope.contains(url) && !is_asset(url) && self.filter.allows(url))
            .collect()
    }

    /// Queue `links`, found at the given depths, up to the page limit. A known page that
    /// turns out to be closer to the seed hands its new depth on to its own links.
    fn discover(&mut self, links: Vec<(Vec<Url>, u32)>, change: &mut Change) {
        let request = &self.ctx.request;
        // Added pages get their id, and with it their place in `seen`, once stored.
        let mut fresh: HashMap<String, usize> = HashMap::new();
        let mut work = VecDeque::from(links);
        while let Some((links, depth)) = work.pop_front() {
            if depth > request.max_depth {
                continue;
            }
            for url in links {
                let key = self.ctx.identity.key(&url);
                if let Some(&id) = self.frontier.seen.get(&key) {
                    if let Some(links) = self.frontier.lower(id, depth, change) {
                        work.push_back((links, depth.saturating_add(1)));
                    }
                } else if let Some(&at) = fresh.get(&key) {
                    let page = &mut change.added[at];
                    page.depth = page.depth.min(depth);
                } else if self.frontier.total < request.limit && !self.ctx.known_disallowed(&url) {
                    // Held back so far, but the sitemap lists it: one hop from the seed.
                    let listed = self.frontier.reserve.keys.remove(&key);
                    self.frontier.total += 1;
                    fresh.insert(key.clone(), change.added.len());
                    change.added.push(NewPage {
                        key,
                        url: url.into(),
                        depth: if listed { 1 } else { depth },
                    });
                }
            }
        }
    }

    /// Queue what a sitemap lists. The limit goes to the crawled section first: entries
    /// elsewhere wait until nothing else is left.
    fn discover_listed(&mut self, mut entries: Vec<SitemapEntry>, change: &mut Change) {
        if let Some(previous) = &self.ctx.previous {
            // Dates in sitemaps are often wrong, so they only decide who gets the limit first.
            entries.sort_by_key(|e| !is_newer(e.lastmod.as_deref(), previous.created_at));
        }
        let mut now = Vec::new();
        for url in self.relevant(entries.iter().map(|e| e.loc.as_str())) {
            let key = self.ctx.identity.key(&url);
            if self.section.contains(&url) || self.frontier.seen.contains_key(&key) {
                now.push(url);
            } else if self.frontier.reserve.keys.insert(key.clone()) {
                self.frontier.reserve.order.push_back((key, url));
            }
        }
        self.discover(vec![(now, 1)], change);
    }

    /// Queue held back sitemap entries, as many as the limit allows.
    fn use_reserve(&mut self, change: &mut Change) {
        while self.frontier.total < self.ctx.request.limit
            && let Some((key, url)) = self.frontier.reserve.order.pop_front()
        {
            if self.frontier.reserve.keys.remove(&key) {
                self.discover(vec![(vec![url], 1)], change);
            }
        }
    }

    /// Queue the pages of the previous crawl that this one did not come across: they may be
    /// gone, or just no longer linked.
    async fn revisit(&mut self, change: &mut Change) -> SondeResult<()> {
        let Some(previous) = self.ctx.previous.as_ref().filter(|_| !self.revisited) else {
            return Ok(());
        };
        self.revisited = true;
        let pages = self.ctx.inner.store.stamped_pages(&previous.id).await?;
        for page in pages {
            if !self.frontier.seen.contains_key(&page.landed_key) {
                let url = self.relevant(std::iter::once(page.url.as_str()));
                self.discover(vec![(url, page.depth)], change);
            }
        }
        Ok(())
    }

    /// Store `change`. `false` once the job has ended or runs elsewhere.
    async fn apply(&mut self, change: Change) -> SondeResult<bool> {
        if change.is_empty() {
            return Ok(true);
        }
        let Some(added) = self.ctx.inner.store.apply(&self.id, change).await? else {
            return Ok(false);
        };
        for page in added {
            self.frontier.queue(page);
        }
        Ok(true)
    }

    /// Persist one finished page together with what it links to.
    async fn record(&mut self, page: PageRow, outcome: Outcome) -> SondeResult<bool> {
        let is_seed = page.depth == 0;
        let is_batch = self.ctx.is_batch();
        let incremental = self.ctx.request.incremental;
        // Keep the links of pages that may be answered with "not modified" next time.
        let mut keep_links = false;
        let mut change = Change::default();
        let mut depth = self.frontier.close(page.id).unwrap_or(page.depth);
        let mut found = Vec::new();
        let mut links = Vec::new();
        let record = match outcome {
            Outcome::Failed(e) => PageRecord::Error(e),
            Outcome::Skipped => PageRecord::Skipped,
            Outcome::Done(scraped) => {
                let landed = self.ctx.identity.normalize(&scraped.final_url);
                let key = self.ctx.identity.key(&landed);
                let mut original = None;
                if key != page.key && !is_batch {
                    let known = self.frontier.seen.get(&key).copied();
                    let twin = known.filter(|id| self.frontier.is_waiting(*id));
                    if let Some(closer) = twin.and_then(|id| self.frontier.close(id)) {
                        // This page is what the waiting one would have fetched.
                        change
                            .finished
                            .extend(twin.map(|id| (id, PageRecord::Skipped)));
                        if incremental {
                            change.stamps.extend(twin.map(|id| (id, Stamp::Gone)));
                        }
                        self.frontier.total = self.frontier.total.saturating_sub(1);
                        if closer < depth {
                            depth = closer;
                            change.moved.push((page.id, depth));
                        }
                    }
                    if known.is_none() || twin.is_some() {
                        self.frontier.seen.insert(key.clone(), page.id);
                    } else if !is_seed {
                        original = known;
                    }
                }
                if is_seed {
                    let mut scope = (*self.scope).clone();
                    scope.add(&landed);
                    self.scope = Arc::new(scope);
                    self.section.add(&landed);
                }
                if let Some(original) = original {
                    // From now on, links to this page are links to the original.
                    self.frontier.seen.insert(page.key, original);
                    if let Some(again) = self.frontier.lower(original, depth, &mut change) {
                        found.push((again, depth.saturating_add(1)));
                    }
                    if incremental {
                        change.stamps.push((page.id, Stamp::Gone));
                    }
                    PageRecord::Skipped
                } else {
                    let ok = (200..300).contains(&scraped.response.status);
                    if incremental && let Some(stamp) = Stamp::of(&scraped, key) {
                        keep_links = stamp.can_ask_again();
                        change.stamps.push((page.id, stamp));
                    }
                    let follow = ok && !is_batch && !self.ctx.request.sitemap_only;
                    if follow {
                        let all = scraped.links.iter().take(MAX_LINKS_PER_PAGE);
                        links = self.relevant(all.map(|l| l.url.as_str()));
                    }
                    PageRecord::Result(Box::new(scraped.response))
                }
            }
        };
        if matches!(record, PageRecord::Skipped) {
            self.frontier.total = self.frontier.total.saturating_sub(1);
        } else {
            let may_get_closer = self.frontier.may_get_closer(depth);
            if may_get_closer || keep_links {
                let stored = links.iter().map(|l| l.as_str().to_owned()).collect();
                change.links.push((page.id, stored));
            }
            if may_get_closer {
                self.frontier.pages.insert(
                    page.id,
                    Visited {
                        depth,
                        step: Step::Done(links.clone()),
                    },
                );
            }
        }
        change.finished.push((page.id, record));
        found.push((links, depth.saturating_add(1)));
        self.discover(found, &mut change);
        self.apply(change).await
    }

    /// Visit pages until none are left. `false` once the job has ended or runs elsewhere.
    async fn drive(&mut self) -> SondeResult<bool> {
        let ctx = self.ctx.clone();
        let request = &ctx.request;
        let concurrency = request
            .concurrency
            .clamp(1, ctx.inner.settings.max_concurrency);
        let per_host = if request.delay_ms > 0 {
            1
        } else {
            ctx.inner.settings.per_host_concurrency
        };

        let (listed, mut sitemaps) = mpsc::channel(SITEMAP_BACKLOG);
        let mut reader = None;
        if !request.ignore_sitemap
            && !ctx.is_batch()
            && request.max_depth > 0
            && self.frontier.total < request.limit
        {
            let read = tokio::spawn(read_sitemaps(ctx.clone(), listed));
            reader = Some(AbortOnDropHandle::new(read));
            self.frontier.sitemap_open = true;
        }

        let mut tasks: JoinSet<PageDone> = JoinSet::new();
        let mut running: HashMap<Id, (String, PageRow)> = HashMap::new();
        let mut nearest = None;
        loop {
            while tasks.len() < concurrency {
                let Some((host, page, url, gap)) = self.frontier.next(per_host) else {
                    break;
                };
                let run = run_page(ctx.clone(), self.scope.clone(), page.clone(), url, gap);
                let task = tasks.spawn(run);
                running.insert(task.id(), (host, page));
            }
            if self.frontier.total >= request.limit && reader.take().is_some() {
                self.frontier.sitemap_open = false;
            }
            let open = self.frontier.open.keys().next().copied();
            if nearest != Some((open, self.frontier.sitemap_open)) {
                nearest = Some((open, self.frontier.sitemap_open));
                self.frontier.settle();
            }
            if tasks.is_empty() && reader.is_none() {
                let mut change = Change::default();
                self.revisit(&mut change).await?;
                self.use_reserve(&mut change);
                if change.is_empty() {
                    return Ok(true);
                }
                if !self.apply(change).await? {
                    return Ok(false);
                }
                continue;
            }

            // Only the finished seed tells which entries are in scope.
            let seed_done = self.frontier.open.keys().next() != Some(&0);
            let ours = tokio::select! {
                biased;
                Some(joined) = tasks.join_next_with_id() => {
                    let (id, done) = match joined {
                        Ok((id, done)) => (id, done),
                        Err(e) => (
                            e.id(),
                            PageDone {
                                outcome: Outcome::Failed(SondeError::internal("page task crashed")),
                                throttled: false,
                                spaced: false,
                            },
                        ),
                    };
                    let Some((host, page)) = running.remove(&id) else {
                        continue;
                    };
                    self.frontier.release(&host, &done, per_host);
                    self.record(page, done.outcome).await?
                }
                entries = sitemaps.recv(), if reader.is_some() && seed_done => match entries {
                    Some(entries) => {
                        let mut change = Change::default();
                        self.discover_listed(entries, &mut change);
                        self.apply(change).await?
                    }
                    None => {
                        reader = None;
                        self.frontier.sitemap_open = false;
                        true
                    }
                },
            };
            if !ours {
                return Ok(false);
            }
        }
    }
}

/// Whether a sitemap's `lastmod`, a date or a time, is not before `since`.
fn is_newer(lastmod: Option<&str>, since: DateTime<Utc>) -> bool {
    let Some(lastmod) = lastmod.map(str::trim) else {
        return false;
    };
    match DateTime::parse_from_rfc3339(lastmod) {
        Ok(at) => at >= since,
        Err(_) => lastmod
            .get(..10)
            .and_then(|day| day.parse::<NaiveDate>().ok())
            .is_some_and(|day| day >= since.date_naive()),
    }
}

/// `None` if the job is no longer ours to finish.
async fn crawl(
    inner: &Arc<Inner>,
    id: &str,
) -> SondeResult<Option<(CrawlJobStatus, Option<SondeError>)>> {
    let stored = inner.store.request(id).await?;
    if stored.lost_secret && !inner.holds_secrets(id) {
        return Err(SondeError::new(
            ErrorCode::NotConfigured,
            "the job's credentials are never stored and were lost on restart",
        )
        .with_fix("Start the crawl again."));
    }
    let request = inner.secrets(id).unwrap_or(stored.request);
    // Until then the job stays `queued`.
    let _slot = inner.job_slots.take().await;
    if !inner.store.set_running(id).await? {
        return Ok(None);
    }

    let identity = Identity::new(&inner.pipeline, &request);
    let seed = identity.normalize(&request.url);
    let filter = PathFilter::new(&request)?;
    let mut scope = Scope::new(&seed, request.allow_subdomains, request.allow_external);
    let mut section = Section::new(&seed);
    if let Some(landed) = inner.store.seed_final_url(id).await?
        && let Ok(url) = Url::parse(&landed)
    {
        scope.add(&url);
        section.add(&url);
    }
    let mut frontier = Frontier::default();
    for page in inner.store.frontier(id).await? {
        frontier.restore(page);
    }
    let mut job = Crawl {
        id: id.to_owned(),
        ctx: Arc::new(Context {
            inner: inner.clone(),
            request,
            identity,
            seed,
            robots: DashMap::new(),
            previous: stored.previous,
            patience: Mutex::new((PATIENCE, Instant::now())),
        }),
        filter,
        scope: Arc::new(scope),
        section,
        frontier,
        revisited: false,
    };
    if !job.drive().await? {
        return Ok(None);
    }

    // Whether any page of a batch worked says nothing about the others.
    if job.ctx.is_batch() {
        return Ok(Some((CrawlJobStatus::Completed, None)));
    }
    let summary = inner.store.job(id).await?;
    if summary.completed == 0 && summary.failed > 0 {
        let error = inner.store.seed_error(id).await?;
        let error = error.unwrap_or_else(|| {
            SondeError::new(ErrorCode::UpstreamFailed, "no page could be scraped")
        });
        return Ok(Some((CrawlJobStatus::Failed, Some(error))));
    }
    Ok(Some((CrawlJobStatus::Completed, None)))
}

/// Run a job until it is done, cancelled, or the crawler shuts down.
pub(crate) async fn run(inner: Arc<Inner>, id: String, stop: CancellationToken) {
    let work = async {
        let ended = match crawl(&inner, &id).await {
            Ok(Some(ended)) => ended,
            Ok(None) => return,
            Err(e) => (CrawlJobStatus::Failed, Some(e)),
        };
        // Callers wait for this status, so there is no giving up on it.
        let mut pause = Duration::from_millis(100);
        while let Err(e) = inner.store.finish_job(&id, ended.0, ended.1.as_ref()).await {
            tracing::error!(job = %id, code = %e.code, "cannot store the end of a crawl, retrying");
            sleep(pause).await;
            pause = (pause * 2).min(MAX_FINISH_PAUSE);
        }
    };
    tokio::select! {
        biased;
        // Cancelled or taken over; or shutting down, and the job resumes later.
        () = stop.cancelled() => {}
        () = work => {}
    }
    // Whoever ended the job, here is where it gets announced, once.
    match inner.store.job(&id).await {
        Ok(job) if job.status.is_terminal() => {
            let _ = inner.events.send(job);
        }
        Ok(_) => {}
        Err(e) => tracing::warn!(job = %id, code = %e.code, "cannot read a finished crawl"),
    }
    inner.forget(&id);
}
