//! The fusing metasearch: picks engines, queries them in parallel, merges the answers.

use crate::{
    ArxivEngine, BingHtmlEngine, BraveApiEngine, BreakerConfig, CacheConfig, DuckDuckGoHtmlEngine,
    EngineHealth, GitHubSearchEngine, ParallelEngine, RankedList, SearchCache, SearxngEngine,
    SerperApiEngine, StartpageHtmlEngine, TonlineEngine, WikipediaEngine, YahooHtmlEngine,
    canonical::{DomainFilter, canonical_key, canonicalize_url, clean_url},
    fusion::fuse_allowed,
    health::Breaker,
    passage,
    relevance::{Coverage, Relevance},
    suggest::suggest,
    text,
};
use futures_util::{StreamExt, stream::FuturesUnordered};
use sonde_proto::{
    DomainRank, EngineFailure, ErrorCode, ExtractOptions, ExtractRequest, Extractor, FetchRequest,
    Fetcher, ProxyConfig, SearchDepth, SearchEngine, SearchHit, SearchRequest, SearchResponse,
    SearchTopic, Secret, SondeConfig, SondeError, SondeResult, TimeRange, Url, async_trait,
};
use std::{
    collections::HashSet,
    future::Future,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::time::{self, timeout, timeout_at};

/// Name of the metasearch itself.
const NAME: &str = "sonde";
/// Reported in `engines_used` when only the local index could answer.
const LOCAL_INDEX: &str = "cache";
const MAX_RESULTS: usize = 50;
const MAX_QUERY_CHARS: usize = 1000;
/// For answers that another try could improve.
const PARTIAL_TTL: Duration = Duration::from_secs(60);
/// Results of general engines that make an answer good, whoever else failed.
const GOOD_ANSWER: usize = 5;
const NEWS_TTL: Duration = Duration::from_secs(120);
/// Below what a web engine's tenth result scores, so that single-site engines add to web
/// results and confirm them but do not outrank them.
const SITE_WEIGHT: f64 = 0.4;
/// Hits of an advanced search whose pages are read, and the time for that.
const QUOTED_HITS: usize = 5;
const QUOTE_CHARS: usize = 900;
const QUOTE_TIME: Duration = Duration::from_millis(1500);
/// Results looked at for the rank of a domain.
const RANKED_RESULTS: usize = 30;
/// Google's order is worth more than that of the others: see `bench/search`.
const TRUSTED_WEIGHT: f64 = 3.0;
/// For the weight of a web engine that has nothing in common with those that agree.
const OFF_FACTOR: f64 = 0.3;
const NO_WEB_ENGINE: &str = "No general web engine answered, so results are missing or thin. \
    Search engines often refuse datacenter addresses: set SONDE_BRAVE_API_KEY, \
    SONDE_SERPER_API_KEY, SONDE_SEARXNG_URL or SONDE_FALLBACK_PROXY.";

/// When an engine is queried. Naming it in `SearchRequest::engines` always works.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineRole {
    /// General web engine: every search.
    Web,
    /// Costs money or proxy traffic: when the web engines are blocked, slow or come up short,
    /// and in advanced searches.
    Fallback,
    /// Fast single-site engine: every search its site can contribute to.
    Reference,
    /// Slow or tightly limited single-site engine: advanced searches, or when
    /// `include_domains` asks for its site.
    Specialist,
    /// Only when a request names it.
    Named,
}

impl EngineRole {
    /// Searches the whole web.
    const fn is_general(self) -> bool {
        matches!(self, Self::Web | Self::Fallback)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct EngineProfile {
    pub role: EngineRole,
    /// Influence on the ranking; 1.0 is a general web engine.
    pub weight: f64,
    /// Set when every result comes from this domain.
    pub site: Option<&'static str>,
    pub supports_time_range: bool,
    pub supports_news: bool,
    /// News of the past year; shorter ranges fall under `supports_time_range`.
    pub supports_news_year: bool,
    /// Shows Google's results: its order counts most, it honours quotes, and domains are
    /// ranked by it.
    pub trusted: bool,
    /// Whether its results may go into the offline index, which keeps them for days.
    pub may_index: bool,
}

impl EngineProfile {
    pub const fn new(role: EngineRole) -> Self {
        Self {
            role,
            weight: 1.0,
            site: None,
            supports_time_range: true,
            supports_news: true,
            supports_news_year: true,
            trusted: false,
            may_index: true,
        }
    }
    const fn site(role: EngineRole, site: &'static str) -> Self {
        Self {
            role,
            weight: SITE_WEIGHT,
            site: Some(site),
            supports_time_range: true,
            supports_news: false,
            supports_news_year: false,
            trusted: false,
            may_index: true,
        }
    }

    fn honours_time_range(&self, req: &SearchRequest) -> bool {
        match req.time_range {
            None => true,
            Some(TimeRange::Year) if req.topic == SearchTopic::News && self.supports_news => {
                self.supports_news_year
            }
            Some(_) => self.supports_time_range,
        }
    }
}

struct Member {
    engine: Arc<dyn SearchEngine>,
    profile: EngineProfile,
    breaker: Breaker,
    /// Where other processes find out about trouble with the engine, and under which setup.
    shared: Option<(SearchCache, String)>,
}

/// One search, shared with the tasks that query the engines.
struct Question {
    req: SearchRequest,
    relevance: Relevance,
    limit: Duration,
}

impl Member {
    fn is(&self, role: EngineRole) -> bool {
        self.profile.role == role
    }

    async fn answer(&self, question: &Question) -> SondeResult<Vec<SearchHit>> {
        let Question {
            req,
            relevance,
            limit,
        } = question;
        let name = self.engine.name();
        let permit = self.breaker.acquire(Instant::now(), *limit * 2)?;
        let outcome = match timeout(*limit, self.engine.search(req)).await {
            Ok(Ok(response))
                // Who asks for posts puts the address of the site into the question, and
                // looks at the answers without it.
                if self.is(EngineRole::Web)
                    && req.topic != SearchTopic::Post
                    && relevance.is_unrelated(&response.results) =>
            {
                Err(SondeError::new(
                    ErrorCode::UpstreamFailed,
                    format!("{name} answered with results unrelated to the query"),
                ))
            }
            Ok(answer) => answer.map(|response| response.results),
            Err(_) => Err(SondeError::timeout(name, millis(*limit))),
        };
        let before = self.breaker.trouble(Instant::now());
        match &outcome {
            Ok(_) => self.breaker.success(permit),
            Err(error) => {
                tracing::debug!(engine = name, code = %error.code, "search engine failed");
                self.breaker.failure(permit, Instant::now(), error);
            }
        }
        let after = self.breaker.trouble(Instant::now());
        if (before.is_some() || after.is_some())
            && let Some((cache, setup)) = &self.shared
            && let Err(error) = cache.set_trouble(name.into(), setup.clone(), after).await
        {
            tracing::warn!(%error, "could not remember the state of a search engine");
        }
        outcome
    }
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

pub struct MetaSearchBuilder {
    engines: Vec<(Arc<dyn SearchEngine>, EngineProfile)>,
    basic_timeout: Duration,
    advanced_timeout: Duration,
    breaker: BreakerConfig,
    cache: Option<SearchCache>,
    /// Identifies the configuration: a pause ends when a key or proxy changes.
    setup: String,
    fetcher: Option<Arc<dyn Fetcher>>,
}

impl MetaSearchBuilder {
    /// Names must be unique; a later engine replaces an earlier one of the same name.
    #[must_use]
    pub fn engine(mut self, engine: Arc<dyn SearchEngine>, profile: EngineProfile) -> Self {
        self.engines.retain(|(e, _)| e.name() != engine.name());
        self.engines.push((engine, profile));
        self
    }
    /// Longest wait for all engines together, per search depth.
    #[must_use]
    pub fn timeouts(mut self, basic: Duration, advanced: Duration) -> Self {
        self.basic_timeout = basic;
        self.advanced_timeout = advanced;
        self
    }
    #[must_use]
    pub fn breaker(mut self, config: BreakerConfig) -> Self {
        self.breaker = config;
        self
    }
    #[must_use]
    pub fn cache(mut self, cache: SearchCache) -> Self {
        self.cache = Some(cache);
        self
    }
    /// The engines so far, in the order they are reported.
    pub fn engines(&self) -> &[(Arc<dyn SearchEngine>, EngineProfile)] {
        &self.engines
    }
    pub fn build(self) -> MetaSearchEngine {
        let breaker = self.breaker;
        let known = match &self.cache {
            Some(cache) => cache.troubles(&self.setup).unwrap_or_else(|error| {
                tracing::warn!(%error, "could not read the state of the search engines");
                Vec::new()
            }),
            None => Vec::new(),
        };
        let shared = self.cache.clone().map(|cache| (cache, self.setup));
        let resume = |name: &str| {
            let breaker = Breaker::new(breaker.clone());
            if let Some((_, trouble)) = known.iter().find(|(engine, _)| engine == name) {
                breaker.restore(trouble, Instant::now());
            }
            breaker
        };
        MetaSearchEngine {
            members: self
                .engines
                .into_iter()
                .map(|(engine, profile)| {
                    Arc::new(Member {
                        breaker: resume(engine.name()),
                        shared: shared.clone(),
                        engine,
                        profile,
                    })
                })
                .collect(),
            basic_timeout: self.basic_timeout,
            advanced_timeout: self.advanced_timeout,
            cache: self.cache,
            fetcher: self.fetcher,
            extractor: None,
        }
    }
}

/// Implements [`SearchEngine`] on top of all the others.
pub struct MetaSearchEngine {
    members: Vec<Arc<Member>>,
    basic_timeout: Duration,
    advanced_timeout: Duration,
    cache: Option<SearchCache>,
    /// For suggestions, and with an extractor for passages.
    fetcher: Option<Arc<dyn Fetcher>>,
    extractor: Option<Arc<dyn Extractor>>,
}

/// Engines for one request, as indexes into `members`.
#[derive(Debug, Default, PartialEq, Eq)]
struct Plan {
    first: Vec<usize>,
    /// Queried when the first ones are slow or not good enough on their own.
    later: Vec<usize>,
    /// Only queried when the first wave comes up short.
    fallback: Vec<usize>,
}

/// What the engines returned so far, by index into `members`.
#[derive(Default)]
struct Collected {
    lists: Vec<(usize, Vec<SearchHit>)>,
    failed: Vec<(usize, SondeError)>,
}

impl Collected {
    fn distinct_pages(&self) -> usize {
        let hits = self.lists.iter().flat_map(|(_, hits)| hits);
        let pages: HashSet<_> = hits.filter_map(|h| canonicalize_url(&h.url)).collect();
        pages.len()
    }
}

impl MetaSearchEngine {
    /// No engines, no cache.
    pub fn builder() -> MetaSearchBuilder {
        MetaSearchBuilder {
            engines: Vec::new(),
            basic_timeout: Duration::from_secs(4),
            advanced_timeout: Duration::from_secs(8),
            breaker: BreakerConfig::default(),
            cache: None,
            setup: String::new(),
            fetcher: None,
        }
    }

    /// Every engine the configuration allows, cached in `data_dir/search_cache.db`.
    /// Brave, Serper and SearXNG join when their key or address is set.
    pub fn from_config(config: &SondeConfig, fetcher: Arc<dyn Fetcher>) -> Self {
        let on_disk = CacheConfig {
            path: Some(config.data_dir.join("search_cache.db")),
            ..CacheConfig::default()
        };
        // A read-only disk or a damaged file costs persistence, not search.
        let cache = SearchCache::open(on_disk).or_else(|error| {
            tracing::warn!(%error, "keeping the search cache in memory");
            SearchCache::open(CacheConfig::default())
        });
        let mut builder = Self::with_engines(config, fetcher);
        builder.cache = cache.ok();
        builder.build()
    }

    /// The engines of [`Self::from_config`], without a cache.
    pub fn with_engines(config: &SondeConfig, fetcher: Arc<dyn Fetcher>) -> MetaSearchBuilder {
        use EngineRole::{Fallback, Named, Reference, Specialist, Web};
        let f = || Arc::clone(&fetcher);
        // With more addresses the next try more likely comes from one that is let in.
        let addresses = u32::try_from(config.fallback_proxies.len()).unwrap_or(u32::MAX);
        let mut breaker = BreakerConfig::default();
        breaker.block_backoff /= addresses.max(1);
        let mut b = Self::builder()
            .breaker(breaker)
            .engine(
                Arc::new(TonlineEngine::new(f())),
                EngineProfile {
                    supports_news: false,
                    trusted: true,
                    weight: TRUSTED_WEIGHT,
                    ..EngineProfile::new(Web)
                },
            )
            .engine(
                Arc::new(BingHtmlEngine::new(f())),
                EngineProfile {
                    supports_news_year: false,
                    ..EngineProfile::new(Web)
                },
            )
            .engine(
                Arc::new(DuckDuckGoHtmlEngine::new(f())),
                EngineProfile {
                    supports_news: false,
                    ..EngineProfile::new(Web)
                },
            )
            .engine(
                Arc::new(WikipediaEngine::new(f())),
                EngineProfile {
                    supports_time_range: false,
                    ..EngineProfile::site(Reference, "wikipedia.org")
                },
            )
            .engine(
                Arc::new(GitHubSearchEngine::new(f())),
                EngineProfile::site(Specialist, "github.com"),
            )
            .engine(
                Arc::new(ArxivEngine::new(f())),
                EngineProfile::site(Specialist, "arxiv.org"),
            )
            .engine(
                Arc::new(YahooHtmlEngine::new(f())),
                EngineProfile::new(Named),
            );
        if config.default_proxy.is_some() || !config.fallback_proxies.is_empty() {
            b = b.engine(
                Arc::new(StartpageHtmlEngine::new(f())),
                EngineProfile {
                    supports_news: false,
                    trusted: true,
                    weight: TRUSTED_WEIGHT,
                    ..EngineProfile::new(Fallback)
                },
            );
        }
        if let Some(url) = &config.searxng_url {
            b = b.engine(
                Arc::new(SearxngEngine::new(f(), url)),
                EngineProfile::new(Web),
            );
        }
        if let Some(key) = config.brave_api_key.as_ref().filter(|k| !k.is_empty()) {
            b = b.engine(
                Arc::new(BraveApiEngine::new(f(), key.clone())),
                EngineProfile::new(Fallback),
            );
        }
        if let Some(key) = config.serper_api_key.as_ref().filter(|k| !k.is_empty()) {
            b = b.engine(
                Arc::new(SerperApiEngine::new(f(), key.clone())),
                EngineProfile::new(Fallback),
            );
        }
        if config.parallel_search {
            b = b.engine(
                Arc::new(ParallelEngine::new(f())),
                EngineProfile {
                    supports_time_range: false,
                    supports_news: false,
                    may_index: false,
                    ..EngineProfile::new(Fallback)
                },
            );
        }
        b.setup = setup(config);
        b.fetcher = Some(fetcher);
        b
    }

    /// Let advanced searches quote the pages themselves instead of the engines' snippets.
    #[must_use]
    pub fn with_passages(mut self, extractor: Arc<dyn Extractor>) -> Self {
        self.extractor = Some(extractor);
        self
    }

    /// Replace the snippets of the first hits by what their pages say about the query.
    async fn quote_pages(&self, query: &str, hits: &mut [SearchHit]) {
        let (Some(fetcher), Some(extractor)) = (&self.fetcher, &self.extractor) else {
            return;
        };
        let deadline = time::Instant::now() + QUOTE_TIME;
        let mut pages: FuturesUnordered<_> = hits
            .iter()
            .take(QUOTED_HITS)
            .enumerate()
            .filter_map(|(i, hit)| Some((i, Url::parse(&hit.url).ok()?, hit.snippet.clone())))
            .map(|(i, url, snippet)| {
                let extractor = Arc::clone(extractor);
                let query = Coverage::of(query);
                async move {
                    let request = FetchRequest {
                        timeout_ms: millis(QUOTE_TIME),
                        ..FetchRequest::new(url.clone())
                    };
                    let page = fetcher.fetch(request).await.ok()?;
                    if !(200..300).contains(&page.status) || page.challenge.is_blocked() {
                        return None;
                    }
                    let request = ExtractRequest {
                        url,
                        content_type: page.content_type().map(str::to_owned),
                        final_url: page.final_url,
                        body: page.body,
                        options: ExtractOptions::default(),
                    };
                    let quote = move || {
                        let text = extractor.extract(&request).ok()?.markdown?;
                        passage::best(&query, &text, &snippet, QUOTE_CHARS)
                    };
                    Some((i, tokio::task::spawn_blocking(quote).await.ok()??))
                }
            })
            .collect();
        while let Ok(Some(quoted)) = timeout_at(deadline, pages.next()).await {
            if let Some((i, passage)) = quoted {
                hits[i].snippet = passage;
            }
        }
    }

    /// Where `domain` stands in the results of the first trusted engine that answers.
    async fn rank(&self, req: &SearchRequest, domain: &str) -> SondeResult<Option<DomainRank>> {
        let wanted = DomainFilter::new(&[domain.to_owned()], &[])?;
        let question = Question {
            relevance: Relevance::new(&req.query),
            limit: self.basic_timeout,
            req: SearchRequest {
                max_results: RANKED_RESULTS,
                time_range: req.time_range,
                ..SearchRequest::new(normalized(req)?.query)
            },
        };
        for member in self.members.iter().filter(|m| m.profile.trusted) {
            let Ok(hits) = member.answer(&question).await else {
                continue;
            };
            let on_domain = |h: &&SearchHit| clean_url(&h.url).is_some_and(|u| wanted.allows(&u));
            let found = hits.iter().find(on_domain);
            return Ok(Some(DomainRank {
                domain: domain.to_owned(),
                position: found.and_then(|h| h.citations.first()).map(|c| c.rank),
                url: found.map(|h| h.url.clone()),
                checked: hits.len(),
            }));
        }
        Ok(None)
    }

    /// Circuit-breaker state of every engine, for status pages.
    pub fn health(&self) -> Vec<EngineHealth> {
        let now = Instant::now();
        self.members
            .iter()
            .map(|m| m.breaker.snapshot(m.engine.name(), now))
            .collect()
    }

    fn plan(&self, req: &SearchRequest, filter: &DomainFilter) -> SondeResult<Plan> {
        let mut plan = Plan::default();
        if !req.engines.is_empty() {
            for name in &req.engines {
                let at = self
                    .members
                    .iter()
                    .position(|m| m.engine.name().eq_ignore_ascii_case(name.trim()))
                    .ok_or_else(|| self.unknown_engine(name))?;
                if !plan.first.contains(&at) {
                    plan.first.push(at);
                }
            }
            return Ok(plan);
        }
        let advanced = req.search_depth == SearchDepth::Advanced;
        for (i, member) in self.members.iter().enumerate() {
            let profile = &member.profile;
            if !profile.honours_time_range(req)
                || profile.site.is_some_and(|s| !filter.may_match(s))
            {
                continue;
            }
            if req.topic == SearchTopic::News && !profile.supports_news {
                // Ordinary web results are better than none.
                if profile.role == EngineRole::Web {
                    plan.fallback.push(i);
                }
                continue;
            }
            let first = match profile.role {
                EngineRole::Web | EngineRole::Reference => true,
                EngineRole::Fallback if advanced => true,
                EngineRole::Fallback => {
                    plan.fallback.push(i);
                    false
                }
                EngineRole::Specialist => advanced || !filter.include().is_empty(),
                EngineRole::Named => false,
            };
            if first {
                plan.first.push(i);
            }
        }
        // With every web engine paused, waiting for a second wave is wasted time.
        let now = Instant::now();
        let web_available = plan.first.iter().any(|&i| {
            let m = &self.members[i];
            m.profile.role == EngineRole::Web && !m.breaker.is_open(now)
        });
        if !web_available {
            plan.first.append(&mut plan.fallback);
        }
        // Google's results are as good by themselves as with the others, and faster.
        let ready = |i: &usize| {
            let m = &self.members[*i];
            m.profile.trusted && !m.breaker.is_open(now)
        };
        if !advanced && plan.first.iter().any(ready) {
            (plan.first, plan.later) = plan.first.iter().partition(|i| ready(i));
        }
        if plan.first.is_empty() {
            return Err(SondeError::new(
                ErrorCode::NotConfigured,
                "no configured search engine supports this combination of filters",
            )
            .with_fix("Drop time_range, topic or the domain filters."));
        }
        Ok(plan)
    }

    fn unknown_engine(&self, name: &str) -> SondeError {
        let setting = match name.trim().to_ascii_lowercase().as_str() {
            "brave" => Some("SONDE_BRAVE_API_KEY"),
            "serper" => Some("SONDE_SERPER_API_KEY"),
            "searxng" => Some("SONDE_SEARXNG_URL"),
            "startpage" => Some("SONDE_FALLBACK_PROXY"),
            "parallel" => Some("SONDE_PARALLEL_SEARCH"),
            _ => None,
        };
        if let Some(setting) = setting {
            return SondeError::new(
                ErrorCode::NotConfigured,
                "a requested search engine is not configured",
            )
            .with_fix(format!("Set {setting}, or leave `engines` empty."));
        }
        let names: Vec<_> = self.members.iter().map(|m| m.engine.name()).collect();
        SondeError::invalid("unknown search engine in `engines`").with_fix(format!(
            "Use any of: {}. Leave it empty for all.",
            names.join(", ")
        ))
    }

    /// Query one engine in a task of its own: an answer that arrives after the search has
    /// moved on still reaches the engine's breaker.
    fn ask(
        &self,
        at: usize,
        question: &Arc<Question>,
    ) -> impl Future<Output = (usize, SondeResult<Vec<SearchHit>>)> + use<> {
        let member = Arc::clone(&self.members[at]);
        let question = Arc::clone(question);
        let task = tokio::spawn(async move { member.answer(&question).await });
        async move {
            let crashed = |_| Err(SondeError::internal("the search engine adapter crashed"));
            (at, task.await.unwrap_or_else(crashed))
        }
    }

    /// Query the planned engines until all have answered, the time is up, or enough has
    /// arrived and the rest had a moment to catch up.
    async fn collect(&self, plan: Plan, question: &Arc<Question>) -> Collected {
        let (req, limit) = (&question.req, question.limit);
        let started = time::Instant::now();
        let mut stop_at = started + limit;
        // Late enough for an engine that is not stuck, early enough to go unnoticed.
        let impatient_at = started + limit / 5;
        let hedge_at = started + limit / 8;
        let Plan {
            first: mut waiting,
            mut later,
            mut fallback,
        } = plan;
        let mut answers: FuturesUnordered<_> =
            waiting.iter().map(|&i| self.ask(i, question)).collect();
        let mut got = Collected::default();
        let mut enough = false;
        let mut settled;
        loop {
            let late = time::Instant::now() >= hedge_at;
            settled = self.is_settled(&got, question);
            if settled {
                break;
            }
            if waiting.is_empty() || late {
                for i in later.drain(..) {
                    waiting.push(i);
                    answers.push(self.ask(i, question));
                }
            }
            let impatient = time::Instant::now() >= impatient_at;
            let dubious = (impatient || waiting.is_empty())
                && fallback.iter().any(|i| self.members[*i].profile.trusted)
                && self.is_dubious(&got);
            if dubious || !enough && self.needs_fallback(&got, &waiting, req, impatient) {
                for i in fallback.drain(..) {
                    waiting.push(i);
                    answers.push(self.ask(i, question));
                }
            }
            if waiting.is_empty() {
                break;
            }
            let wake_at = if !later.is_empty() {
                hedge_at
            } else if impatient || fallback.is_empty() {
                stop_at
            } else {
                stop_at.min(impatient_at)
            };
            let Ok(Some((at, answer))) = timeout_at(wake_at, answers.next()).await else {
                if time::Instant::now() >= stop_at {
                    break;
                }
                continue;
            };
            waiting.retain(|i| *i != at);
            match answer {
                Ok(mut hits) => {
                    if req.engines.is_empty() && self.members[at].profile.site.is_some() {
                        hits.retain(|h| question.relevance.supports(h));
                    }
                    got.lists.push((at, hits));
                }
                Err(error) => got.failed.push((at, error)),
            }
            if !enough && self.is_enough(&got, req) {
                enough = true;
                stop_at = stop_at.min(time::Instant::now() + limit / 4);
            }
        }
        // Whoever was not needed did not fail.
        if settled {
            waiting.clear();
        }
        let waited = millis(started.elapsed());
        got.failed.extend(waiting.into_iter().map(|i| {
            let name = self.members[i].engine.name();
            (i, SondeError::timeout(name, waited))
        }));
        // Answers arrive in any order; the response should not depend on it.
        got.lists.sort_unstable_by_key(|(i, _)| *i);
        got.failed.sort_unstable_by_key(|(i, _)| *i);
        got
    }

    /// No engine to rely on has answered, and no two others found the same.
    fn is_dubious(&self, got: &Collected) -> bool {
        got.lists.iter().all(|(i, hits)| {
            let known = self.members[*i].profile.trusted && !hits.is_empty();
            !known && !self.is_confirmed(&got.lists, *i)
        })
    }

    /// The web engines have nothing, or some are missing and the others came up short.
    /// `impatient`: do not wait any longer to find out.
    fn needs_fallback(
        &self,
        got: &Collected,
        waiting: &[usize],
        req: &SearchRequest,
        impatient: bool,
    ) -> bool {
        let web = |i: usize| self.members[i].is(EngineRole::Web);
        let web_waiting = waiting.iter().any(|&i| web(i));
        if !got
            .lists
            .iter()
            .any(|(i, hits)| web(*i) && !hits.is_empty())
        {
            return impatient || !web_waiting;
        }
        let web_missing = web_waiting || got.failed.iter().any(|(i, _)| web(*i));
        // `req` holds the size of the cache entry. Deciding by the size the caller asked
        // for would leave a short answer behind for callers who want more.
        web_missing && (impatient || waiting.is_empty()) && got.distinct_pages() < req.max_results
    }

    /// A full page of results that more than one engine had a say in. Engines the caller
    /// named are always waited for.
    fn is_enough(&self, got: &Collected, req: &SearchRequest) -> bool {
        req.engines.is_empty()
            && got.lists.len() >= 2
            && got
                .lists
                .iter()
                .any(|(i, hits)| self.members[*i].profile.role.is_general() && !hits.is_empty())
            && got.lists.iter().map(|(_, hits)| hits.len()).sum::<usize>() >= req.max_results
    }

    /// Google has about as many as were asked for, and most have the words of the query.
    fn is_settled(&self, got: &Collected, question: &Question) -> bool {
        let Question { req, relevance, .. } = question;
        req.engines.is_empty()
            && req.search_depth == SearchDepth::Basic
            && got.lists.iter().any(|(i, hits)| {
                let fitting = hits.iter().filter(|h| relevance.supports(h)).count();
                self.members[*i].profile.trusted
                    && hits.len() * 5 >= req.max_results * 4
                    && fitting * 2 > hits.len()
            })
    }

    /// Another web engine has one of the same pages.
    fn is_confirmed(&self, lists: &[(usize, Vec<SearchHit>)], at: usize) -> bool {
        let pages = |wanted: &dyn Fn(usize) -> bool| -> HashSet<String> {
            let lists = lists.iter().filter(|(i, _)| wanted(*i));
            let hits = lists.flat_map(|(_, hits)| hits);
            hits.filter_map(|h| Some(canonical_key(&clean_url(&h.url)?)))
                .collect()
        };
        let general = |i: usize| self.members[i].profile.role.is_general();
        let own = pages(&|i| i == at);
        !own.is_disjoint(&pages(&|i| i != at && general(i)))
    }

    /// Whether another try soon is unlikely to bring more. An engine that always fails
    /// says nothing about that.
    fn is_good(&self, got: &Collected) -> bool {
        let general = |i: &usize| self.members[*i].profile.role.is_general();
        let found = got.lists.iter().filter(|(i, _)| general(i));
        let found: usize = found.map(|(_, hits)| hits.len()).sum();
        found >= GOOD_ANSWER || got.failed.is_empty()
    }

    /// Google honours quotes; the others may ignore them, so what they found has to show the
    /// phrase. Without an answer from Google, theirs is better than none.
    fn honour_phrases(&self, lists: &mut [(usize, Vec<SearchHit>)], query: &str) {
        let phrases = text::phrases(query);
        let trusted = |i: usize| self.members[i].profile.trusted;
        if phrases.is_empty()
            || !lists
                .iter()
                .any(|(i, hits)| trusted(*i) && !hits.is_empty())
        {
            return;
        }
        for (_, hits) in lists.iter_mut().filter(|(i, _)| !trusted(*i)) {
            hits.retain(|h| {
                let shown = format!("{} {}", h.title, h.snippet).to_lowercase();
                phrases.iter().all(|p| shown.contains(p))
            });
        }
    }

    fn fuse(
        &self,
        lists: Vec<(usize, Vec<SearchHit>)>,
        query: &str,
        filter: &DomainFilter,
    ) -> Vec<SearchHit> {
        // Engines that distrust an address answer it with something else than others get.
        // Two that agree show what the web has on the query, a third with none of it is off.
        let general = |i: usize| self.members[i].profile.role.is_general();
        let alone = |i: usize| general(i) && !self.is_confirmed(&lists, i);
        let off: Vec<usize> = lists
            .iter()
            .map(|(i, _)| *i)
            .filter(|i| alone(*i))
            .collect();
        let agree = lists.iter().any(|(i, _)| general(*i) && !off.contains(i));
        let lists = lists
            .into_iter()
            .map(|(i, hits)| {
                let profile = &self.members[i].profile;
                let doubt = if agree && off.contains(&i) {
                    OFF_FACTOR
                } else {
                    1.0
                };
                RankedList {
                    engine: self.members[i].engine.name().to_owned(),
                    weight: profile.weight * doubt,
                    hits,
                }
            })
            .collect();
        fuse_allowed(lists, query, filter)
    }

    /// Pages from earlier searches, for when every engine is down.
    async fn search_local_index(
        &self,
        req: &SearchRequest,
        filter: &DomainFilter,
    ) -> Option<Vec<SearchHit>> {
        let cache = self.cache.as_ref()?;
        if !req.engines.is_empty() || req.time_range.is_some() || req.topic == SearchTopic::News {
            return None;
        }
        let hits = cache.search_pages(&req.query, 200).await.ok()?;
        let list = RankedList {
            engine: LOCAL_INDEX.to_owned(),
            weight: 1.0,
            hits,
        };
        let hits = fuse_allowed(vec![list], &req.query, filter);
        (!hits.is_empty()).then_some(hits)
    }

    fn may_index(&self, engine: &str) -> bool {
        let member = self.members.iter().find(|m| m.engine.name() == engine);
        member.is_some_and(|m| m.profile.may_index)
    }

    fn cache_key(&self, req: &SearchRequest, filter: &DomainFilter) -> SondeResult<String> {
        // Results depend on what is configured, and the file outlives a restart.
        let configured: Vec<_> = self.members.iter().map(|m| m.engine.name()).collect();
        let mut engines: Vec<_> = req
            .engines
            .iter()
            .map(|e| e.trim().to_ascii_lowercase())
            .collect();
        engines.sort_unstable();
        engines.dedup();
        SearchCache::key(&(
            env!("CARGO_PKG_VERSION"),
            configured,
            engines,
            (&req.query, req.max_results),
            (req.search_depth, req.topic, req.time_range),
            req.published_after,
            (filter.include(), filter.exclude()),
        ))
    }
}

/// Hash of everything that decides how engines are reached.
fn setup(config: &SondeConfig) -> String {
    let proxies = config.default_proxy.iter().chain(&config.fallback_proxies);
    let proxies: Vec<_> = proxies.map(ProxyConfig::expose_url).collect();
    let key = |k: &Option<Secret>| k.as_ref().map(|k| k.expose().to_owned());
    SearchCache::key(&(
        (config.default_proxy.is_some(), proxies),
        [key(&config.brave_api_key), key(&config.serper_api_key)],
        &config.searxng_url,
    ))
    .unwrap_or_default()
}

fn normalized(req: &SearchRequest) -> SondeResult<SearchRequest> {
    let mut query = req.query.split_whitespace().collect::<Vec<_>>().join(" ");
    if query.is_empty() {
        return Err(SondeError::invalid("query is empty").with_fix("Pass a non-empty query."));
    }
    let place = req.location.as_deref().unwrap_or_default().trim();
    if !query.to_lowercase().contains(&place.to_lowercase()) {
        query = format!("{query} {place}");
    }
    if query.chars().count() > MAX_QUERY_CHARS {
        return Err(SondeError::invalid(format!(
            "query is longer than {MAX_QUERY_CHARS} characters"
        ))
        .with_fix("Shorten it to the key terms."));
    }
    if req.max_results == 0 {
        return Err(
            SondeError::invalid("max_results is 0").with_fix(format!("Use 1 to {MAX_RESULTS}."))
        );
    }
    Ok(SearchRequest {
        query,
        // Whole tens: engines answer in pages of ten, and requests that differ only a
        // little share a cache entry.
        max_results: req.max_results.min(MAX_RESULTS).div_ceil(10) * 10,
        ..req.clone()
    })
}

fn all_failed(failed: &[EngineFailure]) -> SondeError {
    if let [only] = failed {
        return only.error.clone();
    }
    let codes: Vec<_> = failed
        .iter()
        .map(|f| format!("{} ({})", f.engine, f.error.code))
        .collect();
    let code = match failed.first().map(|f| f.error.code) {
        Some(code) if failed.iter().all(|f| f.error.code == code) => code,
        _ => ErrorCode::UpstreamFailed,
    };
    let mut error = SondeError::new(
        code,
        format!("every search engine failed: {}", codes.join(", ")),
    )
    .with_fix(NO_WEB_ENGINE);
    error.retry_after_ms = failed.iter().filter_map(|f| f.error.retry_after_ms).min();
    error
}

#[async_trait]
impl SearchEngine for MetaSearchEngine {
    fn name(&self) -> &str {
        NAME
    }

    async fn search(&self, req: &SearchRequest) -> SondeResult<SearchResponse> {
        let started = Instant::now();
        let suggestions = async {
            match self.fetcher.as_deref().filter(|_| req.include_suggestions) {
                Some(fetcher) => suggest(fetcher, req.query.trim()).await,
                None => Default::default(),
            }
        };
        let rank = async {
            match req.rank_of.as_deref().filter(|d| !d.trim().is_empty()) {
                Some(domain) => self.rank(req, domain.trim()).await,
                None => Ok(None),
            }
        };
        let (found, (suggestions, questions), rank) =
            tokio::join!(self.search_web(req), suggestions, rank);
        Ok(SearchResponse {
            suggestions,
            questions,
            rank: rank?,
            response_time_ms: millis(started.elapsed()),
            ..found?
        })
    }
}

impl MetaSearchEngine {
    async fn search_web(&self, original: &SearchRequest) -> SondeResult<SearchResponse> {
        let started = Instant::now();
        let req = normalized(original)?;
        let filter = DomainFilter::new(&req.include_domains, &req.exclude_domains)?;
        let finish = |mut response: SearchResponse| {
            response.query.clone_from(&original.query);
            response.results.truncate(original.max_results);
            response.response_time_ms = millis(started.elapsed());
            Ok(response)
        };

        let key = self.cache_key(&req, &filter)?;
        if let Some(cache) = &self.cache {
            match cache.get(key.clone()).await {
                Ok(Some(hit)) => return finish(hit),
                Ok(None) => {}
                Err(error) => tracing::warn!(%error, "search cache read failed"),
            }
        }

        let plan = self.plan(&req, &filter)?;
        let question = Arc::new(Question {
            relevance: Relevance::new(&req.query),
            limit: match req.search_depth {
                SearchDepth::Basic => self.basic_timeout,
                SearchDepth::Advanced => self.advanced_timeout,
            },
            req,
        });
        let req = &question.req;
        let got = self.collect(plan, &question).await;
        let good = self.is_good(&got);
        let Collected {
            mut lists,
            mut failed,
        } = got;

        let general = |i: usize| self.members[i].profile.role.is_general();
        let web_answered = lists.iter().any(|(i, _)| general(*i));
        if !web_answered {
            // On their own, single-site engines have to be to the point: a list of
            // biographies is no answer to a search for a local business.
            if req.engines.is_empty() && filter.include().is_empty() {
                for (_, hits) in &mut lists {
                    hits.retain(|h| question.relevance.is_about(h));
                }
            }
            for (i, error) in &mut failed {
                // These two come with a remedy of their own.
                let specific =
                    matches!(error.code, ErrorCode::InvalidRequest | ErrorCode::Forbidden);
                if self.members[*i].is(EngineRole::Web) && !(specific && error.fix.is_some()) {
                    error.fix = Some(NO_WEB_ENGINE.to_owned());
                }
            }
        }
        let name = |i: usize| self.members[i].engine.name().to_owned();
        let engines_used: Vec<_> = lists.iter().map(|(i, _)| name(*i)).collect();
        let engines_failed: Vec<_> = failed
            .into_iter()
            .map(|(i, error)| EngineFailure {
                engine: name(i),
                error,
            })
            .collect();
        self.honour_phrases(&mut lists, &req.query);
        let mut results = self.fuse(lists, &req.query, &filter);
        if req.search_depth == SearchDepth::Advanced {
            self.quote_pages(&req.query, &mut results).await;
        }

        if results.is_empty() && !web_answered {
            if let Some(results) = self.search_local_index(req, &filter).await {
                return finish(SearchResponse {
                    results,
                    engines_used: vec![LOCAL_INDEX.to_owned()],
                    engines_failed,
                    ..SearchResponse::default()
                });
            }
            if engines_used.is_empty() {
                return Err(all_failed(&engines_failed));
            }
        }

        let mut response = SearchResponse {
            query: req.query.clone(),
            results,
            engines_used,
            engines_failed,
            ..SearchResponse::default()
        };
        if let Some(cache) = &self.cache {
            let fresh = req.topic == SearchTopic::News || req.time_range == Some(TimeRange::Day);
            let ttl = if !good || response.results.is_empty() {
                cache.ttl().min(PARTIAL_TTL)
            } else if fresh {
                cache.ttl().min(NEWS_TTL)
            } else {
                cache.ttl()
            };
            if let Err(error) = cache.put(key, &response, ttl).await {
                tracing::warn!(%error, "search cache write failed");
            }
            let shown = response.results.iter().take(original.max_results);
            let shown = shown.cloned().collect();
            let mut pages = std::mem::replace(&mut response.results, shown);
            pages.retain(|hit| hit.engines_matched.iter().all(|name| self.may_index(name)));
            let cache = cache.clone();
            tokio::spawn(async move {
                if let Err(error) = cache.index(pages).await {
                    tracing::warn!(%error, "search index write failed");
                }
            });
        }
        finish(response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        EngineStatus,
        testing::{DENTISTS_ELSEWHERE, FIRMS_IN_MAINZ, MockFetcher, bing_page, blocked, reply},
    };
    use sonde_proto::{ChallengeKind, FetchResponse, Url};

    const BING: &str = include_str!("../fixtures/bing.html");
    const BING_NEWS: &str = include_str!("../fixtures/bing_news.html");
    const DDG: &str = include_str!("../fixtures/duckduckgo.html");
    const WIKI: &str = include_str!("../fixtures/wikipedia.json");
    const GITHUB: &str = include_str!("../fixtures/github.json");
    const ARXIV: &str = include_str!("../fixtures/arxiv.xml");
    const SEARXNG: &str = include_str!("../fixtures/searxng.json");
    const BRAVE: &str = include_str!("../fixtures/brave.json");
    const SERPER: &str = include_str!("../fixtures/serper.json");

    const TONLINE: &str = include_str!("../fixtures/tonline.html");

    fn web() -> MockFetcher {
        MockFetcher::new()
            .on("suche.t-online.de", reply(200, TONLINE))
            .on("www.bing.com/search", reply(200, BING))
            .on("www.bing.com/news", reply(200, BING_NEWS))
            .on("html.duckduckgo.com", reply(200, DDG))
            .on("wikipedia.org", reply(200, WIKI))
            .on("api.github.com", reply(200, GITHUB))
            .on("export.arxiv.org", reply(200, ARXIV))
            .on("localhost", reply(200, SEARXNG))
            .on("api.search.brave.com", reply(200, BRAVE))
            .on("google.serper.dev", reply(200, SERPER))
    }
    fn full_config() -> SondeConfig {
        SondeConfig {
            searxng_url: Some(Url::parse("http://localhost:8888").unwrap()),
            brave_api_key: Some("b".into()),
            serper_api_key: Some("s".into()),
            ..SondeConfig::default()
        }
    }
    fn with_brave() -> SondeConfig {
        SondeConfig {
            brave_api_key: Some("b".into()),
            ..SondeConfig::default()
        }
    }
    fn memory_cache() -> SearchCache {
        SearchCache::open(CacheConfig::default()).unwrap()
    }
    /// Without the one that leads: these are about how engines that refuse, hang or
    /// disagree are combined.
    fn engines(config: &SondeConfig, fetcher: Arc<dyn Fetcher>) -> MetaSearchBuilder {
        let mut b = MetaSearchEngine::with_engines(config, fetcher);
        b.engines.retain(|(e, _)| e.name() != "tonline");
        b
    }
    fn engine(config: &SondeConfig, mock: &MockFetcher) -> MetaSearchEngine {
        engines(config, mock.shared()).build()
    }
    fn query() -> SearchRequest {
        SearchRequest::new("rust tokio tutorial")
    }
    fn failed(r: &SearchResponse) -> Vec<(&str, ErrorCode)> {
        r.engines_failed
            .iter()
            .map(|f| (f.engine.as_str(), f.error.code))
            .collect()
    }

    #[tokio::test]
    async fn fuses_the_free_engines_by_default() {
        let mock = web();
        let r = engine(&with_brave(), &mock).search(&query()).await.unwrap();
        assert_eq!(r.engines_used, ["bing", "duckduckgo", "wikipedia"]);
        assert_eq!(mock.requests().len(), 3, "paid and slow engines stay idle");
        assert_eq!(r.results.len(), 4, "articles on other topics are left out");
        let top = &r.results[0];
        assert_eq!(top.engines_matched, ["bing", "duckduckgo"]);
        assert!(top.url.starts_with("https://tokio.rs/tokio/tutorial"));
        assert_eq!(top.citations.len(), 2);
        assert!(r.results.windows(2).all(|w| w[0].score >= w[1].score));
        assert!(r.results.iter().all(|h| h.raw_content.is_none()));
    }

    #[tokio::test]
    async fn advanced_uses_everything() {
        let mock = web();
        let mut req = query();
        req.search_depth = SearchDepth::Advanced;
        req.max_results = 50;
        let r = engine(&full_config(), &mock).search(&req).await.unwrap();
        assert_eq!(r.engines_used.len(), 8);
        let tokio = r
            .results
            .iter()
            .find(|h| h.url == "https://tokio.rs/")
            .unwrap();
        assert_eq!(tokio.engines_matched, ["searxng", "brave", "serper"]);
    }

    #[tokio::test]
    async fn a_captcha_fails_over_and_pauses_the_engine() {
        let mock = web().on("bing.com", blocked(ChallengeKind::CloudflareTurnstile));
        let meta = engine(&with_brave(), &mock);
        let r = meta.search(&query()).await.unwrap();
        assert_eq!(failed(&r), [("bing", ErrorCode::ChallengeBlocked)]);
        assert_eq!(r.engines_used, ["duckduckgo", "wikipedia", "brave"]);
        assert!(!r.results.is_empty());

        let bing = &meta.health()[0];
        assert_eq!(bing.status, EngineStatus::CoolingDown);
        assert_eq!(bing.last_error, Some(ErrorCode::ChallengeBlocked));

        let r = meta.search(&query()).await.unwrap();
        assert_eq!(mock.count("bing.com"), 1, "not asked again while paused");
        assert!(r.engines_failed[0].error.retry_after_ms.unwrap() > 50_000);
    }

    #[tokio::test]
    async fn paid_engines_join_at_once_when_all_web_engines_are_paused() {
        let mock = web()
            .on("bing.com", blocked(ChallengeKind::CloudflareTurnstile))
            .on("duckduckgo.com", reply(429, ""));
        let meta = engine(&with_brave(), &mock);
        let filter = DomainFilter::default();
        assert_eq!(meta.plan(&query(), &filter).unwrap().fallback.len(), 1);
        meta.search(&query()).await.unwrap();
        assert!(meta.plan(&query(), &filter).unwrap().fallback.is_empty());
        let r = meta.search(&query()).await.unwrap();
        assert_eq!(r.engines_used, ["wikipedia", "brave"]);
    }

    #[tokio::test]
    async fn an_engine_recovers_after_the_pause() {
        let pause = Duration::from_millis(30);
        let breaker = BreakerConfig {
            block_backoff: pause,
            ..BreakerConfig::default()
        };
        let mock = web().on("bing.com", blocked(ChallengeKind::HCaptcha));
        let meta = engines(&SondeConfig::default(), mock.shared())
            .breaker(breaker)
            .build();
        meta.search(&query()).await.unwrap();
        let _ = mock.on("www.bing.com/search", reply(200, BING));
        tokio::time::sleep(pause * 2).await;
        let r = meta.search(&query()).await.unwrap();
        assert!(r.engines_failed.is_empty());
        assert_eq!(meta.health()[0].status, EngineStatus::Healthy);
    }

    #[tokio::test]
    async fn a_hanging_engine_is_cut_off() {
        let mock = web().slow("bing.com", Duration::from_secs(60), reply(200, BING));
        let meta = engines(&SondeConfig::default(), mock.shared())
            .timeouts(Duration::from_millis(100), Duration::from_millis(100))
            .build();
        let started = Instant::now();
        let r = meta.search(&query()).await.unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(failed(&r), [("bing", ErrorCode::Timeout)]);
    }

    /// `n` pages that fit [`query`].
    fn many(site: &str, n: usize) -> String {
        let pages: Vec<_> = (0..n)
            .map(|i| format!("https://{site}{i}.example/"))
            .collect();
        let found: Vec<_> = pages
            .iter()
            .map(|url| ("Rust Tokio tutorial", url.as_str(), "Learn the runtime"))
            .collect();
        bing_page(&found)
    }

    #[tokio::test(start_paused = true)]
    async fn a_straggler_gets_a_moment_but_does_not_set_the_pace() {
        let secs = Duration::from_secs;
        for (delay, waited, used) in [
            (secs(60), Duration::from_secs(1), &["bing", "wikipedia"][..]),
            (
                Duration::from_millis(900),
                Duration::from_millis(900),
                &["bing", "duckduckgo", "wikipedia"],
            ),
        ] {
            let mock = web()
                .on("www.bing.com/search", reply(200, &many("a", 10)))
                .slow("duckduckgo.com", delay, reply(200, DDG));
            let meta = engine(&with_brave(), &mock);
            let started = time::Instant::now();
            let r = meta.search(&query()).await.unwrap();
            let took = started.elapsed();
            assert!(
                took >= waited && took < waited + Duration::from_millis(50),
                "{took:?}"
            );
            assert_eq!(r.engines_used, used);
            assert_eq!(r.engines_failed.len(), 3 - used.len());
            assert_eq!(mock.count("brave"), 0, "enough without the paid engine");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn one_answer_alone_is_not_enough_and_named_engines_are_waited_for() {
        let slow = Duration::from_secs(3);
        let mock = web()
            .on("www.bing.com/search", reply(200, &many("a", 10)))
            .slow("duckduckgo.com", slow, reply(200, DDG))
            .slow("wikipedia.org", slow, reply(200, WIKI));
        let meta = engine(&SondeConfig::default(), &mock);
        let r = meta.search(&query()).await.unwrap();
        assert_eq!(r.engines_used.len(), 3);

        let mock = mock.on("wikipedia.org", reply(200, WIKI));
        let mut req = query();
        req.engines = vec!["bing".into(), "wikipedia".into(), "duckduckgo".into()];
        let r = engine(&SondeConfig::default(), &mock)
            .search(&req)
            .await
            .unwrap();
        assert_eq!(r.engines_used.len(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn the_fallback_shares_the_deadline() {
        let forever = Duration::from_secs(60);
        let mock = web()
            .slow("bing.com", forever, reply(200, BING))
            .slow("duckduckgo.com", forever, reply(200, DDG))
            .slow("brave.com", Duration::from_millis(500), reply(200, BRAVE));
        let started = time::Instant::now();
        let r = engine(&with_brave(), &mock).search(&query()).await.unwrap();
        assert!(started.elapsed() <= Duration::from_millis(4050));
        assert_eq!(r.engines_used, ["wikipedia", "brave"]);
        assert_eq!(
            failed(&r),
            [
                ("bing", ErrorCode::Timeout),
                ("duckduckgo", ErrorCode::Timeout)
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_engine_that_was_not_waited_for_still_reports_its_health() {
        let mock = web()
            .on("www.bing.com/search", reply(200, &many("a", 10)))
            .slow("duckduckgo.com", Duration::from_secs(2), reply(429, ""));
        let meta = engine(&SondeConfig::default(), &mock);
        meta.search(&query()).await.unwrap();
        assert_eq!(meta.health()[1].status, EngineStatus::Healthy);
        time::sleep(Duration::from_secs(2)).await;
        assert_eq!(meta.health()[1].last_error, Some(ErrorCode::RateLimited));
    }

    #[tokio::test]
    async fn the_size_of_the_first_request_does_not_limit_later_ones() {
        let mock = web().on("duckduckgo.com", reply(500, ""));
        let meta = engines(&with_brave(), mock.shared())
            .cache(memory_cache())
            .build();
        let mut req = query();
        req.max_results = 1;
        let r = meta.search(&req).await.unwrap();
        assert_eq!(r.results.len(), 1);
        assert_eq!(r.engines_used, ["bing", "wikipedia", "brave"]);
        req.max_results = 10;
        let cached = meta.search(&req).await.unwrap();
        assert_eq!(mock.count("bing.com"), 1);
        let fresh = engine(&with_brave(), &mock).search(&req).await.unwrap();
        assert_eq!(cached.results, fresh.results);
    }

    #[tokio::test]
    async fn unrelated_answers_count_as_a_failure() {
        for (text, answer) in [
            ("zahnarzt hamburg altona", DENTISTS_ELSEWHERE),
            ("steuerberater münchen", FIRMS_IN_MAINZ),
        ] {
            let mock = web()
                .on("www.bing.com/search", reply(200, &bing_page(answer)))
                .on("duckduckgo.com", reply(429, ""));
            let r = engine(&with_brave(), &mock)
                .search(&SearchRequest::new(text))
                .await
                .unwrap();
            assert_eq!(r.engines_used, ["wikipedia", "brave"], "{text}");
            assert_eq!(r.engines_failed[0].engine, "bing");
            let error = &r.engines_failed[0].error;
            assert!(error.message.contains("unrelated to the query"));
            assert!(r.results.iter().all(|h| h.engines_matched == ["brave"]));
        }
    }

    /// Two articles in the shape of MediaWiki's answer.
    fn articles(found: [(&str, &str); 2]) -> FetchResponse {
        let pages: Vec<_> = found
            .iter()
            .zip(1..)
            .map(|((title, extract), index)| {
                serde_json::json!({
                    "title": title, "index": index, "extract": extract,
                    "fullurl": format!("https://de.wikipedia.org/wiki/{index}"),
                })
            })
            .collect();
        reply(
            200,
            &serde_json::json!({ "query": { "pages": pages } }).to_string(),
        )
    }

    #[tokio::test]
    async fn without_web_engines_an_empty_answer_beats_nonsense() {
        let biographies = articles([
            (
                "Max Huber",
                "Max Huber ist ein Politiker und Steuerberater aus München.",
            ),
            ("Deckname", "Liste von Decknamen des Zweiten Weltkriegs."),
        ]);
        let mock = web()
            .on(
                "www.bing.com/search",
                reply(200, &bing_page(FIRMS_IN_MAINZ)),
            )
            .on("duckduckgo.com", reply(429, ""))
            .on("wikipedia.org", biographies);
        let mut req = SearchRequest::new("steuerberater münchen");
        let meta = engine(&SondeConfig::default(), &mock);
        let r = meta.search(&req).await.unwrap();
        assert_eq!(r.results, []);
        assert_eq!(
            failed(&r),
            [
                ("bing", ErrorCode::UpstreamFailed),
                ("duckduckgo", ErrorCode::RateLimited)
            ]
        );
        for f in &r.engines_failed {
            let fix = f.error.fix.as_deref().unwrap();
            for setting in [
                "BRAVE_API_KEY",
                "SERPER_API_KEY",
                "SEARXNG_URL",
                "FALLBACK_PROXY",
            ] {
                assert!(fix.contains(&format!("SONDE_{setting}")), "{fix}");
            }
        }

        // Asking for Wikipedia gets whatever Wikipedia says.
        req.engines = vec!["wikipedia".into()];
        assert_eq!(meta.search(&req).await.unwrap().results.len(), 2);
    }

    #[tokio::test]
    async fn an_article_on_the_topic_survives_without_web_engines() {
        let mock = web()
            .on("bing.com", blocked(ChallengeKind::HCaptcha))
            .on("duckduckgo.com", reply(429, ""))
            .on(
                "wikipedia.org",
                articles([
                    ("Hamburg-Altona", "Altona ist ein Bezirk von Hamburg."),
                    ("Operation Gomorrha", "Luftangriffe auf Hamburg."),
                ]),
            );
        let r = engine(&SondeConfig::default(), &mock)
            .search(&SearchRequest::new("hamburg altona"))
            .await
            .unwrap();
        assert_eq!(r.results.len(), 1);
        assert_eq!(r.results[0].title, "Hamburg-Altona");
    }

    #[tokio::test]
    async fn single_site_engines_do_not_outrank_the_web() {
        let mock = web()
            .on("www.bing.com/search", reply(200, &many("a", 10)))
            .on(
                "wikipedia.org",
                articles([
                    ("Tokio (Rust)", "A runtime for Rust, with a tutorial."),
                    ("Rust", "Tutorial for Tokio."),
                ]),
            );
        let mut req = query();
        req.max_results = 20;
        let r = engine(&SondeConfig::default(), &mock)
            .search(&req)
            .await
            .unwrap();
        let first = r
            .results
            .iter()
            .position(|h| h.engine == "wikipedia")
            .unwrap();
        assert!(first >= 10, "{first}");
    }

    #[tokio::test]
    async fn engines_run_in_parallel() {
        let delay = Duration::from_millis(50);
        let mock = MockFetcher::new()
            .slow("bing.com", delay, reply(200, BING))
            .slow("duckduckgo.com", delay, reply(200, DDG))
            .slow("wikipedia.org", delay, reply(200, WIKI));
        engine(&SondeConfig::default(), &mock)
            .search(&query())
            .await
            .unwrap();
        assert_eq!(mock.peak_in_flight(), 3);
    }

    #[tokio::test]
    async fn domain_filters_are_strict() {
        let mock = web();
        let meta = engine(&full_config(), &mock);
        let mut req = query();
        req.max_results = 50;
        req.search_depth = SearchDepth::Advanced;
        req.include_domains = vec!["tokio.rs".into(), "github.com".into()];
        req.exclude_domains = vec!["gist.github.com".into()];
        let r = meta.search(&req).await.unwrap();
        assert!(r.results.len() >= 3);
        let filter = DomainFilter::new(&req.include_domains, &[]).unwrap();
        for h in &r.results {
            assert!(filter.allows(&Url::parse(&h.url).unwrap()), "{}", h.url);
        }
        assert_eq!(mock.count("wikipedia.org"), 0, "cannot contribute");

        let mut req = query();
        req.max_results = 50;
        req.exclude_domains = vec!["tokio.rs".into(), "wikipedia.org".into()];
        let r = meta.search(&req).await.unwrap();
        assert!(!r.results.is_empty());
        assert!(
            r.results
                .iter()
                .all(|h| !h.url.contains("tokio.rs/") && !h.url.contains("wikipedia.org"))
        );
    }

    #[tokio::test]
    async fn include_domains_wakes_the_matching_specialist() {
        let mock = web();
        let mut req = query();
        req.include_domains = vec!["github.com".into()];
        let r = engine(&SondeConfig::default(), &mock)
            .search(&req)
            .await
            .unwrap();
        assert!(r.engines_used.contains(&"github".to_owned()));
        assert_eq!(mock.count("arxiv"), 0);
    }

    #[tokio::test]
    async fn news_and_time_range_skip_engines_that_cannot_filter() {
        let mock = web();
        let meta = engine(&SondeConfig::default(), &mock);
        let mut req = query();
        req.topic = SearchTopic::News;
        assert_eq!(meta.search(&req).await.unwrap().engines_used, ["bing"]);
        assert_eq!(mock.count("bing.com/news"), 1);

        let mut req = query();
        req.time_range = Some(TimeRange::Week);
        let r = meta.search(&req).await.unwrap();
        assert_eq!(r.engines_used, ["bing", "duckduckgo"]);

        // Bing has no filter for a year of news; web results of the past year do.
        let news = mock.count("bing.com/news");
        req.topic = SearchTopic::News;
        req.time_range = Some(TimeRange::Year);
        let r = meta.search(&req).await.unwrap();
        assert_eq!(r.engines_used, ["duckduckgo"]);
        assert_eq!(mock.count("bing.com/news"), news);

        // Named engines that cannot filter say so.
        req.engines = vec!["bing".into(), "wikipedia".into(), "duckduckgo".into()];
        let r = meta.search(&req).await.unwrap();
        assert_eq!(r.engines_used, ["duckduckgo"]);
        assert_eq!(
            failed(&r),
            [
                ("bing", ErrorCode::InvalidRequest),
                ("wikipedia", ErrorCode::InvalidRequest)
            ]
        );
    }

    #[tokio::test]
    async fn explicit_engines() {
        let mock = web();
        let meta = engine(&SondeConfig::default(), &mock);
        let mut req = query();
        req.engines = vec!["GitHub".into(), "arxiv".into(), "github".into()];
        let r = meta.search(&req).await.unwrap();
        assert_eq!(r.engines_used, ["github", "arxiv"]);
        assert_eq!(mock.requests().len(), 2);

        req.engines = vec!["brave".into()];
        let e = meta.search(&req).await.unwrap_err();
        assert_eq!(e.code, ErrorCode::NotConfigured);
        req.engines = vec!["altavista".into()];
        let e = meta.search(&req).await.unwrap_err();
        assert_eq!(e.code, ErrorCode::InvalidRequest);
        assert!(e.fix.unwrap().contains("duckduckgo"));
    }

    #[tokio::test]
    async fn repeated_searches_come_from_the_cache_in_under_a_millisecond() {
        let mock = web();
        let meta = engines(&SondeConfig::default(), mock.shared())
            .cache(memory_cache())
            .build();
        let fresh = meta.search(&query()).await.unwrap();
        let sent = mock.requests().len();
        let mut fastest = Duration::MAX;
        for _ in 0..100 {
            let started = Instant::now();
            let cached = meta.search(&query()).await.unwrap();
            fastest = fastest.min(started.elapsed());
            assert_eq!(cached.results, fresh.results);
        }
        assert_eq!(mock.requests().len(), sent, "no traffic");
        assert!(fastest < Duration::from_millis(1), "{fastest:?}");

        // Same entry for a smaller page or untidy spacing, another one for new filters.
        let mut req = SearchRequest::new("  rust   tokio tutorial ");
        req.max_results = 2;
        assert_eq!(meta.search(&req).await.unwrap().results, fresh.results[..2]);
        assert_eq!(mock.requests().len(), sent);
        req.exclude_domains = vec!["tokio.rs".into()];
        meta.search(&req).await.unwrap();
        assert!(mock.requests().len() > sent);
    }

    /// How long the only cached answer lives, in seconds.
    fn lifetime(dir: &std::path::Path) -> i64 {
        let db = rusqlite::Connection::open(dir.join("search_cache.db")).unwrap();
        let until: i64 = db
            .query_row("SELECT expires_at FROM responses", [], |r| r.get(0))
            .unwrap();
        (until - chrono::Utc::now().timestamp_millis()) / 1000
    }

    #[tokio::test]
    async fn a_good_answer_is_kept_whoever_else_failed() {
        for (results, minutes) in [(10, 14..16), (2, 0..2)] {
            let dir = tempfile::tempdir().unwrap();
            let config = SondeConfig {
                data_dir: dir.path().to_owned(),
                ..SondeConfig::default()
            };
            let mock = web()
                .on("www.bing.com/search", reply(200, &many("a", results)))
                .on("duckduckgo.com", blocked(ChallengeKind::HCaptcha));
            let meta = {
                let cache = SearchCache::open(CacheConfig {
                    path: Some(config.data_dir.join("search_cache.db")),
                    ..CacheConfig::default()
                });
                engines(&config, mock.shared())
                    .cache(cache.unwrap())
                    .build()
            };
            let r = meta.search(&query()).await.unwrap();
            assert_eq!(failed(&r), [("duckduckgo", ErrorCode::ChallengeBlocked)]);
            let kept = (lifetime(dir.path()) + 5) / 60;
            assert!(minutes.contains(&kept), "{results} results, {kept} min");
        }
    }

    #[tokio::test]
    async fn the_next_process_does_not_ask_a_blocked_engine_again() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = SondeConfig {
            data_dir: dir.path().to_owned(),
            ..SondeConfig::default()
        };
        let mock = web().on("duckduckgo.com", blocked(ChallengeKind::HCaptcha));
        let search = async |config: &SondeConfig, text: &str| {
            let meta = MetaSearchEngine::from_config(config, mock.shared());
            meta.search(&SearchRequest::new(text)).await.unwrap()
        };
        search(&config, "rust tokio tutorial").await;
        let r = search(&config, "rust tokio runtime").await;
        assert_eq!(mock.count("duckduckgo.com"), 1);
        assert!(r.engines_failed[0].error.retry_after_ms.unwrap() > 50_000);

        // A proxy may be all it takes, so new settings start over.
        config.brave_api_key = Some("b".into());
        search(&config, "rust tokio basics").await;
        assert_eq!(mock.count("duckduckgo.com"), 2);
    }

    #[tokio::test]
    async fn parallel_is_opt_in_and_stays_out_of_the_offline_index() {
        let results = serde_json::json!({ "results": [
            { "url": "https://hosted.example/", "title": "Rust Tokio tutorial hosted" },
        ]});
        let call =
            serde_json::json!({ "result": { "content": [{ "text": results.to_string() }] } });
        let mock = web()
            .on("bing.com", blocked(ChallengeKind::HCaptcha))
            .on("duckduckgo.com", reply(429, ""))
            .on("mcp.parallel.ai", reply(200, &call.to_string()));
        let mut config = with_brave();
        engine(&config, &mock).search(&query()).await.unwrap();
        assert_eq!(mock.count("parallel"), 0);

        config.parallel_search = true;
        let cache = memory_cache();
        let meta = engines(&config, mock.shared()).cache(cache.clone()).build();
        let r = meta.search(&query()).await.unwrap();
        assert_eq!(r.engines_used, ["wikipedia", "brave", "parallel"]);
        assert!(r.results.iter().any(|h| h.url.contains("hosted.example")));
        while cache.search_pages("tokio", 9).await.unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
        assert!(cache.search_pages("hosted", 9).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_local_index_answers_when_nothing_else_does() {
        let cache = memory_cache();
        let config = SondeConfig::default();
        let mock = web();
        engines(&config, mock.shared())
            .cache(cache.clone())
            .build()
            .search(&query())
            .await
            .unwrap();
        // Written in the background, after the answer.
        while cache.search_pages("tokio", 1).await.unwrap().is_empty() {
            tokio::task::yield_now().await;
        }

        let down = MockFetcher::new().fails("", SondeError::timeout("fetch", 1));
        let meta = engines(&config, down.shared()).cache(cache).build();
        let r = meta
            .search(&SearchRequest::new("tokio runtime"))
            .await
            .unwrap();
        assert_eq!(r.engines_used, ["cache"]);
        assert_eq!(r.engines_failed.len(), 3);
        assert!(r.results.iter().any(|h| h.url.contains("tokio")));

        let e = meta
            .search(&SearchRequest::new("zebra crossing"))
            .await
            .unwrap_err();
        assert_eq!(e.code, ErrorCode::Timeout);
        assert!(e.message.contains("bing (timeout)"));
        assert!(e.fix.unwrap().contains("SONDE_BRAVE_API_KEY"));
    }

    #[tokio::test]
    async fn config_decides_engines_and_a_bad_cache_path_is_survivable() {
        let dir = tempfile::tempdir().unwrap();
        let mock = web();
        let names =
            |m: &MetaSearchEngine| m.health().into_iter().map(|h| h.engine).collect::<Vec<_>>();
        let mut config = SondeConfig {
            data_dir: dir.path().to_owned(),
            serper_api_key: Some("".into()),
            ..with_brave()
        };
        let meta = MetaSearchEngine::from_config(&config, mock.shared());
        assert_eq!(
            names(&meta),
            [
                "tonline",
                "bing",
                "duckduckgo",
                "wikipedia",
                "github",
                "arxiv",
                "yahoo",
                "brave"
            ]
        );
        meta.search(&query()).await.unwrap();
        assert!(dir.path().join("search_cache.db").exists());

        let file = dir.path().join("file");
        std::fs::write(&file, "x").unwrap();
        config.data_dir = file;
        let meta = MetaSearchEngine::from_config(&config, mock.shared());
        meta.search(&query()).await.unwrap();
    }

    #[tokio::test]
    async fn bad_requests_never_reach_an_engine() {
        let mock = web();
        let meta = engine(&SondeConfig::default(), &mock);
        let mut zero = query();
        zero.max_results = 0;
        let mut path = query();
        path.include_domains = vec!["docs.rs/tokio".into()];
        for req in [
            SearchRequest::new("  "),
            SearchRequest::new("x".repeat(1001)),
            zero,
            path,
        ] {
            let e = meta.search(&req).await.unwrap_err();
            assert_eq!(e.code, ErrorCode::InvalidRequest);
            assert!(e.fix.is_some());
        }
        assert!(mock.requests().is_empty());
    }

    fn found(urls: &[&str]) -> String {
        let doc = |url: &&str| {
            format!(
                "<div class=doc><a class=tMMRes href='{url}'><i class=tMMReshl>Rust Tokio tutorial</i></a><p class=tMMRest>Learn the runtime</p></div>"
            )
        };
        let docs: String = urls.iter().map(doc).collect();
        format!("<form name=tsc_topsrch></form><div id=google_re>{docs}</div>")
    }

    fn all_engines(mock: &MockFetcher) -> MetaSearchEngine {
        let config = SondeConfig {
            fallback_proxies: vec![ProxyConfig::parse("http://127.0.0.1:9").unwrap()],
            ..SondeConfig::default()
        };
        MetaSearchEngine::with_engines(&config, mock.shared()).build()
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_page_from_a_trusted_engine_is_enough() {
        let urls: Vec<_> = (0..10).map(|i| format!("https://a{i}.example/")).collect();
        let urls: Vec<_> = urls.iter().map(String::as_str).collect();
        let good = web().on("suche.t-online.de", reply(200, &found(&urls)));
        let r = all_engines(&good).search(&query()).await.unwrap();
        assert_eq!(
            (r.results.len(), r.engines_used),
            (5, vec!["tonline".to_owned()])
        );
        assert_eq!(good.requests().len(), 1, "nobody else is bothered");

        let more = SearchRequest {
            max_results: 20,
            ..query()
        };
        let r = all_engines(&good).search(&more).await.unwrap();
        assert!(
            r.engines_used.len() > 1,
            "one page is not enough for twenty"
        );

        // Too few, or late: the free engines join, the proxy stays out of it.
        let late = Duration::from_millis(600);
        for mock in [
            web(),
            web().slow("suche.t-online.de", late, reply(200, &found(&urls))),
        ] {
            let r = all_engines(&mock).search(&query()).await.unwrap();
            assert!(r.engines_used.len() > 2, "{:?}", r.engines_used);
            assert_eq!(mock.count("startpage"), 0);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_proxy_steps_in_for_a_slow_trusted_engine() {
        let forever = Duration::from_secs(60);
        let page = include_str!("../fixtures/startpage.html");
        let mock = web()
            .slow("suche.t-online.de", forever, reply(200, TONLINE))
            .slow("bing.com", forever, reply(200, BING))
            .slow("duckduckgo.com", forever, reply(200, DDG))
            .on("www.startpage.com", reply(200, page));
        let r = all_engines(&mock).search(&query()).await.unwrap();
        assert!(r.engines_used.contains(&"startpage".to_owned()));
        assert!(!r.results.is_empty());

        // Bing alone may be off, which nobody can tell.
        let mock = mock
            .on("suche.t-online.de", reply(429, ""))
            .on("duckduckgo.com", reply(429, ""))
            .on("www.bing.com/search", reply(200, &many("a", 10)));
        let r = all_engines(&mock).search(&query()).await.unwrap();
        assert_eq!(r.engines_used, ["bing", "wikipedia", "startpage"]);
    }

    #[tokio::test]
    async fn an_engine_that_agrees_with_nobody_counts_less() {
        let meta = all_engines(&web());
        let at = |name: &str| {
            meta.members
                .iter()
                .position(|m| m.engine.name() == name)
                .unwrap()
        };
        let hits = |urls: &[&str]| -> Vec<SearchHit> {
            let hit = |u: &&str| SearchHit {
                url: (*u).into(),
                title: (*u).into(),
                ..SearchHit::default()
            };
            urls.iter().map(hit).collect()
        };
        let lists = vec![
            (at("tonline"), hits(&["https://a.com/", "https://b.com/"])),
            (
                at("duckduckgo"),
                hits(&["https://b.com/", "https://a.com/"]),
            ),
            (at("bing"), hits(&["https://junk.com/"])),
        ];
        let fused = meta.fuse(lists, "x", &DomainFilter::default());
        assert!(fused[2].url.contains("junk") && fused[2].score < fused[1].score / 4.0);
    }

    #[tokio::test]
    async fn quoted_phrases_are_required_of_engines_that_ignore_quotes() {
        let meta = all_engines(&web());
        let hit = |url: &str, snippet: &str| SearchHit {
            url: url.into(),
            snippet: snippet.into(),
            ..SearchHit::default()
        };
        let mut lists = vec![
            (0, vec![hit("https://a.com/", "")]),
            (
                1,
                vec![
                    hit("https://b.com/", "Unser Mandanten Portal"),
                    hit("https://c.com/", "Portal"),
                ],
            ),
        ];
        let google_failed = lists[1..].to_vec();
        meta.honour_phrases(&mut lists, "\"mandanten portal\" kassel");
        assert_eq!((lists[0].1.len(), lists[1].1.len()), (1, 1));
        let mut lists = google_failed;
        meta.honour_phrases(&mut lists, "\"mandanten portal\" kassel");
        assert_eq!(lists[0].1.len(), 2);
    }

    #[tokio::test]
    async fn rank_suggestions_and_location_on_request() {
        let mock = web()
            .on(
                "suche.t-online.de",
                reply(200, &found(&["https://a.com/", "https://www.b.com/x"])),
            )
            .on(
                "suggestqueries.google.com",
                reply(200, r#"["x",["rust tokio tutorial pdf"]]"#),
            );
        let mut req = query();
        req.include_suggestions = true;
        req.rank_of = Some("b.com".into());
        req.location = Some("Kassel".into());
        let meta = all_engines(&mock);
        let r = meta.search(&req).await.unwrap();
        assert_eq!(r.suggestions, ["rust tokio tutorial pdf"]);
        assert_eq!(
            r.rank.unwrap().to_string(),
            "b.com is number 2 on Google with https://www.b.com/x"
        );
        let located = |r: &FetchRequest| r.url.as_str().contains("tutorial+Kassel");
        assert!(mock.requests().iter().any(located));
        req.rank_of = Some("c.com".into());
        let rank = meta.search(&req).await.unwrap().rank.unwrap();
        assert_eq!((rank.position, rank.checked), (None, 2));
    }
}
