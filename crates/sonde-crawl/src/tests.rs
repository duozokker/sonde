use crate::{
    CrawlerBuilder, DATABASE_FILE, DefaultCrawler, Robots, dedup_key, normalize_url,
    politeness::Pace,
    store::{Change, NewPage, PageRecord, PageState, Store},
};
use proptest::prelude::*;
use regex::Regex;
use sonde_proto::mock::MockRuntime;
use sonde_proto::*;
use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::broadcast;

#[derive(Clone)]
struct Reply {
    status: u16,
    body: String,
    challenge: ChallengeKind,
    delay: Duration,
    headers: Vec<(String, String)>,
    final_url: Option<String>,
}

fn reply(body: impl Into<String>) -> Reply {
    Reply {
        status: 200,
        body: body.into(),
        challenge: ChallengeKind::None,
        delay: Duration::ZERO,
        headers: Vec::new(),
        final_url: None,
    }
}

fn status(code: u16) -> Reply {
    Reply {
        status: code,
        ..reply("")
    }
}

fn page(links: &[&str]) -> Reply {
    let anchors: String = links
        .iter()
        .map(|l| format!("<a href=\"{l}\">link to {l}</a>"))
        .collect();
    reply(format!("<title>T</title><body>{anchors}</body>"))
}

/// Serves a fixed site; unknown URLs are 404.
#[derive(Default)]
struct Web {
    pages: Mutex<HashMap<String, Reply>>,
    log: Mutex<Vec<(FetchRequest, Instant)>>,
    active: AtomicUsize,
    /// Most requests in progress at the same time.
    peak: AtomicUsize,
}

impl Web {
    fn new(pages: impl IntoIterator<Item = (&'static str, Reply)>) -> Arc<Self> {
        let web = Self::default();
        web.pages
            .lock()
            .unwrap()
            .extend(pages.into_iter().map(|(u, r)| (u.to_owned(), r)));
        Arc::new(web)
    }
    fn fetched(&self) -> Vec<String> {
        let log = self.log.lock().unwrap();
        log.iter().map(|(r, _)| r.url.to_string()).collect()
    }
    fn count(&self, url: &str) -> usize {
        self.fetched().iter().filter(|u| *u == url).count()
    }
}

#[async_trait]
impl Fetcher for Web {
    async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
        self.log.lock().unwrap().push((req.clone(), Instant::now()));
        let mut asked = req.url.clone();
        asked.set_fragment(None);
        let found = self.pages.lock().unwrap().get(asked.as_str()).cloned();
        let found = found.unwrap_or_else(|| status(404));
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(active, Ordering::SeqCst);
        tokio::time::sleep(found.delay).await;
        self.active.fetch_sub(1, Ordering::SeqCst);
        if found.body == "resting" {
            let error = SondeError::new(ErrorCode::RateLimited, "not asked");
            return Err(error.with_retry_after_ms(30_000));
        }
        // Like any server that has given out an ETag.
        let etag = found.headers.iter().find(|(k, _)| k == "ETag");
        if etag.is_some_and(|(_, v)| req.headers.get("if-none-match") == Some(v)) {
            return Ok(FetchResponse {
                final_url: req.url,
                status: 304,
                headers: HeaderList::default(),
                body: Bytes::new(),
                truncated: false,
                redirects: Vec::new(),
                challenge: ChallengeVerdict::default(),
                elapsed_ms: 1,
            });
        }
        let final_url = match &found.final_url {
            Some(u) => Url::parse(u).unwrap(),
            None => req.url,
        };
        let mut body = Bytes::from(found.body);
        let truncated = body.len() > req.max_bytes;
        body.truncate(req.max_bytes);
        Ok(FetchResponse {
            final_url,
            status: found.status,
            headers: found.headers.into_iter().collect(),
            body,
            truncated,
            redirects: Vec::new(),
            challenge: ChallengeVerdict {
                kind: found.challenge,
                ..ChallengeVerdict::default()
            },
            elapsed_ms: 1,
        })
    }
    fn may_ask(&self, url: &Url) -> SondeResult<()> {
        match self.pages.lock().unwrap().get(url.as_str()) {
            Some(found) if found.body == "resting" => {
                Err(SondeError::slow_down(Duration::from_secs(30)))
            }
            _ => Ok(()),
        }
    }
    fn classify(&self, _: u16, _: &HeaderList, body: &[u8]) -> ChallengeVerdict {
        let kind = if body.starts_with(b"still-blocked") {
            ChallengeKind::CloudflareTurnstile
        } else if body.starts_with(b"too-many") {
            ChallengeKind::RateLimited
        } else {
            ChallengeKind::None
        };
        ChallengeVerdict {
            kind,
            ..ChallengeVerdict::default()
        }
    }
}

/// Counts its runs.
#[derive(Default)]
struct Extract(AtomicUsize);

impl Extractor for Extract {
    fn extract(&self, req: &ExtractRequest) -> SondeResult<ExtractedPage> {
        let body = String::from_utf8_lossy(&req.body);
        let anchor = Regex::new(r#"<a href="([^"]*)">([^<]*)</a>"#).unwrap();
        self.0.fetch_add(1, Ordering::Relaxed);
        if req.content_type.as_deref() == Some("application/pdf") {
            return Err(SondeError::new(ErrorCode::ExtractFailed, "not a PDF"));
        }
        // Like the real extractor: all links, whatever content was selected.
        let links = anchor
            .captures_iter(&body)
            .filter(|_| req.options.formats.contains(&ExtractFormat::Links))
            .filter_map(|c| {
                Some(PageLink {
                    url: req.final_url.join(&c[1]).ok()?.into(),
                    text: c[2].to_owned(),
                })
            })
            .collect();
        Ok(ExtractedPage {
            url: req.url.to_string(),
            final_url: req.final_url.to_string(),
            title: Some("Title".into()),
            html: Some(body.clone().into_owned()),
            raw_html: Some(body.clone().into_owned()),
            text: Some(body.clone().into_owned()),
            markdown: Some(body.into_owned()),
            links,
            ..ExtractedPage::default()
        })
    }
    fn parse_sitemap(&self, body: &[u8]) -> SondeResult<Vec<SitemapEntry>> {
        let body = String::from_utf8_lossy(body);
        let loc = Regex::new("<loc>([^<]*)</loc>(?:<lastmod>([^<]*)</lastmod>)?").unwrap();
        let is_index = body.contains("<sitemapindex");
        Ok(loc
            .captures_iter(&body)
            .map(|c| SitemapEntry {
                loc: c[1].to_owned(),
                lastmod: c.get(2).map(|day| day.as_str().to_owned()),
                priority: None,
                is_index,
            })
            .collect())
    }
}

/// Only `render` matters to the crawler.
struct Chromium {
    html: SondeResult<String>,
    renders: Mutex<Vec<RenderRequest>>,
    inner: Arc<dyn BrowserPool>,
}

impl Chromium {
    fn new(html: SondeResult<&str>) -> Arc<Self> {
        Arc::new(Self {
            html: html.map(str::to_owned),
            renders: Mutex::default(),
            inner: MockRuntime::default().browser(),
        })
    }
    fn renders(&self) -> usize {
        self.renders.lock().unwrap().len()
    }
}

#[async_trait]
impl BrowserPool for Chromium {
    async fn render(&self, req: RenderRequest) -> SondeResult<FetchResponse> {
        self.renders.lock().unwrap().push(req.clone());
        let mut html = self.html.clone()?;
        if html == "too-many by proxy" && !req.via_fallback {
            html = "still-blocked".into();
        }
        Ok(FetchResponse {
            final_url: req.url,
            status: if html.starts_with("too-many") {
                429
            } else {
                200
            },
            headers: HeaderList::default(),
            body: html.into(),
            truncated: false,
            redirects: Vec::new(),
            challenge: ChallengeVerdict::default(),
            elapsed_ms: 1,
        })
    }
    async fn create(&self, req: CreateSessionRequest) -> SondeResult<SessionInfo> {
        self.inner.create(req).await
    }
    async fn get(&self, id: &str) -> SondeResult<SessionInfo> {
        self.inner.get(id).await
    }
    async fn list(&self) -> SondeResult<Vec<SessionInfo>> {
        self.inner.list().await
    }
    async fn close(&self, id: &str) -> SondeResult<SessionInfo> {
        self.inner.close(id).await
    }
    async fn stats(&self) -> PoolStats {
        self.inner.stats().await
    }
    fn subscribe(&self) -> broadcast::Receiver<SessionInfo> {
        self.inner.subscribe()
    }
    async fn put_file(&self, id: &str, name: &str, content: Bytes) -> SondeResult<()> {
        self.inner.put_file(id, name, content).await
    }
    async fn act(&self, id: &str, req: PageActionRequest) -> SondeResult<PageSnapshot> {
        self.inner.act(id, req).await
    }
    async fn acquire_cdp(&self, id: &str) -> SondeResult<CdpLease> {
        self.inner.acquire_cdp(id).await
    }
    async fn begin_takeover(&self, id: &str) -> SondeResult<()> {
        self.inner.begin_takeover(id).await
    }
    async fn end_takeover(&self, id: &str) -> SondeResult<()> {
        self.inner.end_takeover(id).await
    }
    async fn dispatch_input(&self, id: &str, event: InputEvent) -> SondeResult<()> {
        self.inner.dispatch_input(id, event).await
    }
    async fn subscribe_frames(
        &self,
        id: &str,
        viewer: FrameViewer,
    ) -> SondeResult<broadcast::Receiver<ScreenFrame>> {
        self.inner.subscribe_frames(id, viewer).await
    }
}

fn builder(web: &Arc<Web>) -> CrawlerBuilder {
    DefaultCrawler::builder(web.clone(), Arc::<Extract>::default()).host_delay(Duration::ZERO)
}

fn crawler(web: &Arc<Web>) -> DefaultCrawler {
    builder(web).build().unwrap()
}

fn url(s: &str) -> Url {
    Url::parse(s).unwrap()
}

fn request(seed: &str) -> CrawlRequest {
    let mut req = CrawlRequest::new(url(seed));
    req.ignore_sitemap = true;
    req
}

async fn finished(crawler: &DefaultCrawler, id: &str) -> CrawlJob {
    tokio::time::timeout(Duration::from_secs(90), async {
        loop {
            let job = crawler.job(id).await.unwrap();
            if job.status.is_terminal() {
                return job;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("job did not finish")
}

/// Crawl to the end and return `url -> item`.
async fn crawl(
    crawler: &DefaultCrawler,
    req: CrawlRequest,
) -> (CrawlJob, BTreeMap<String, CrawlItem>) {
    let job = crawler.start(req).await.unwrap();
    let job = finished(crawler, &job.id).await;
    let mut items = BTreeMap::new();
    let mut cursor = None;
    loop {
        let page = crawler.pages(&job.id, cursor.as_deref(), 2).await.unwrap();
        for item in page.items {
            assert!(item.result.is_some() != item.error.is_some());
            assert!(items.insert(item.url.clone(), item).is_none());
        }
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(items.len(), job.completed + job.failed);
    assert_eq!(job.total, items.len());
    (job, items)
}

fn keys(items: &BTreeMap<String, CrawlItem>) -> Vec<&str> {
    items.keys().map(String::as_str).collect()
}

// --- scrape -----------------------------------------------------------------

#[tokio::test]
async fn scrape_escalates_on_spa_shell_and_cloudflare() {
    for kind in [
        ChallengeKind::EmptySpaShell,
        ChallengeKind::CloudflareInterstitial,
    ] {
        let web = Web::new([(
            "https://a.test/",
            Reply {
                challenge: kind,
                status: 403,
                ..reply("shell")
            },
        )]);
        let chromium = Chromium::new(Ok("rendered content"));
        let crawler = builder(&web).browser(chromium.clone()).build().unwrap();
        let got = crawler
            .scrape(ScrapeRequest::new(url("https://a.test/")))
            .await
            .unwrap();
        assert!(got.rendered, "{kind:?}");
        assert_eq!(got.status, 200);
        assert_eq!(got.page.markdown.as_deref(), Some("rendered content"));
        assert!(!got.challenge.is_blocked());
        assert_eq!(chromium.renders(), 1);
    }
}

#[tokio::test]
async fn a_login_is_reported_and_not_rendered() {
    let web = Web::new([
        (
            "https://a.test/profile",
            Reply {
                challenge: ChallengeKind::EmptySpaShell,
                final_url: Some("https://a.test/accounts/login/?next=profile".into()),
                ..reply("shell")
            },
        ),
        (
            "https://a.test/login",
            reply("<title>Sign in</title><form><input type=password></form>"),
        ),
    ]);
    let chromium = Chromium::new(Ok("rendered"));
    let c = builder(&web).browser(chromium.clone()).build().unwrap();
    for (path, kind) in [
        ("profile", ChallengeKind::LoginRequired),
        ("login", ChallengeKind::None),
    ] {
        let page = url(&format!("https://a.test/{path}"));
        let got = c.scrape(ScrapeRequest::new(page)).await.unwrap();
        assert_eq!(got.challenge.kind, kind, "{path}");
    }
    assert_eq!(chromium.renders(), 0);
}

#[tokio::test]
async fn a_source_reads_what_the_browser_got() {
    let page = "https://www.trustpilot.com/review/example.com";
    let wall = Reply {
        challenge: ChallengeKind::AwsWaf,
        ..status(403)
    };
    let web = Web::new([(page, wall)]);
    let html = include_str!("../../sonde-sources/fixtures/trustpilot.html");
    let chromium = Chromium::new(Ok(html));
    let sources = sonde_sources::Sources::new(web.clone(), MockRuntime::default().search());
    let c = builder(&web)
        .browser(chromium.clone())
        .sources(Arc::new(sources))
        .build()
        .unwrap();
    let got = c.scrape(ScrapeRequest::new(url(page))).await.unwrap();
    assert!(got.rendered);
    assert_eq!(got.page.metadata["source"], "trustpilot");
    let (first, markdown) = (&got.page.records[0], got.page.markdown.unwrap());
    let start = format!("# {}\n\n{} · rating: ", first.title, first.url);
    assert!(markdown.starts_with(&start), "{markdown}");
    assert!(!markdown.contains("\n\n\n"));
    // Such a check lets a browser through, so the paid proxy is not the first try.
    assert!(!chromium.renders.lock().unwrap()[0].via_fallback);
}

#[tokio::test]
async fn a_site_that_refuses_its_source_is_not_asked_in_another_way() {
    let page = "https://www.linkedin.com/company/example";
    let company = "https://www.linkedin.com/organization-guest/company/example";
    let school = "https://www.linkedin.com/organization-guest/school/example";
    // The fetcher answers for a site that it leaves alone after a 429.
    let web = Web::new([(company, status(429)), (page, reply("resting"))]);
    let chromium = Chromium::new(Ok("rendered"));
    let sources = sonde_sources::Sources::new(web.clone(), MockRuntime::default().search());
    let c = builder(&web)
        .browser(chromium.clone())
        .sources(Arc::new(sources))
        .build()
        .unwrap();
    let error = c.scrape(ScrapeRequest::new(url(page))).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::RateLimited);
    let asked = [company, school, page].map(|at| web.count(at));
    assert_eq!((asked, chromium.renders()), ([1, 0, 1], 0));
}

#[tokio::test]
async fn scrape_stays_on_http_when_a_browser_would_not_help() {
    let web = Web::new([
        ("https://a.test/", reply("plain")),
        (
            "https://a.test/limited",
            Reply {
                status: 429,
                challenge: ChallengeKind::RateLimited,
                headers: vec![
                    ("Retry-After".into(), "7".into()),
                    ("Content-Type".into(), "application/pdf".into()),
                ],
                ..reply("slow down")
            },
        ),
        (
            "https://a.test/spa",
            Reply {
                challenge: ChallengeKind::EmptySpaShell,
                ..reply("shell")
            },
        ),
    ]);
    let chromium = Chromium::new(Ok("rendered"));
    let with = builder(&web).browser(chromium.clone()).build().unwrap();
    let plain = ScrapeRequest::new(url("https://a.test/"));
    assert!(!with.scrape(plain).await.unwrap().rendered);
    let limited = ScrapeRequest::new(url("https://a.test/limited"));
    let error = with.scrape(limited.clone()).await.unwrap_err();
    assert_eq!(error, SondeError::slow_down(Duration::from_secs(7)));
    let map = MapRequest::new(limited.url.clone());
    assert_eq!(with.map(map).await.unwrap_err(), error);
    // An answer for every site, also where there is none.
    let mut signals = limited;
    signals.options.signals = acme();
    let got = with.scrape(signals).await.unwrap().page.signals;
    assert_eq!(
        got[0].reason.as_deref(),
        Some("the site asked to slow down")
    );
    let mut never = ScrapeRequest::new(url("https://a.test/spa"));
    never.options.render = RenderMode::Never;
    assert!(!with.scrape(never).await.unwrap().rendered);
    assert_eq!(chromium.renders(), 0);

    // Without a browser the verdict is reported instead.
    let without = crawler(&web);
    let got = without
        .scrape(ScrapeRequest::new(url("https://a.test/spa")))
        .await
        .unwrap();
    assert_eq!(got.challenge.kind, ChallengeKind::EmptySpaShell);
    let mut always = ScrapeRequest::new(url("https://a.test/"));
    always.options.render = RenderMode::Always;
    let err = without.scrape(always).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::NotConfigured);
}

#[tokio::test]
async fn scrape_render_always_and_failed_escalation() {
    let web = Web::new([(
        "https://a.test/",
        Reply {
            challenge: ChallengeKind::EmptySpaShell,
            ..reply("shell")
        },
    )]);
    let chromium = Chromium::new(Ok("still-blocked"));
    let c = builder(&web).browser(chromium.clone()).build().unwrap();
    let mut always = ScrapeRequest::new(url("https://a.test/"));
    always.options.render = RenderMode::Always;
    let got = c.scrape(always).await.unwrap();
    assert!(got.rendered);
    assert_eq!(got.challenge.kind, ChallengeKind::CloudflareTurnstile);
    assert!(web.fetched().is_empty());

    let broken = Chromium::new(Err(SondeError::new(ErrorCode::BrowserUnavailable, "down")));
    let c = builder(&web).browser(broken.clone()).build().unwrap();
    let got = c
        .scrape(ScrapeRequest::new(url("https://a.test/")))
        .await
        .unwrap();
    assert!(!got.rendered);
    assert_eq!(got.challenge.kind, ChallengeKind::EmptySpaShell);
    assert_eq!(broken.renders(), 1);
}

#[tokio::test]
async fn nobody_can_hold_a_slot_for_hours() {
    let web = Web::new([("https://a.test/", page(&[]))]);
    let chromium = Chromium::new(Ok("rendered"));
    let c = builder(&web).browser(chromium.clone()).build().unwrap();
    let mut req = ScrapeRequest::new(url("https://a.test/"));
    req.options.timeout_ms = u64::MAX;
    req.options.wait_ms = u64::MAX;
    c.scrape(req.clone()).await.unwrap();
    req.options.render = RenderMode::Always;
    c.scrape(req).await.unwrap();
    let mut map = MapRequest::new(url("https://a.test/"));
    map.timeout_ms = u64::MAX;
    c.map(map).await.unwrap();

    let log = web.log.lock().unwrap();
    assert!(log.len() > 2, "page, robots.txt and sitemaps");
    assert!(log.iter().all(|(r, _)| r.timeout_ms <= 300_000));
    let renders = chromium.renders.lock().unwrap();
    assert!(renders[0].timeout_ms <= 300_000 && renders[0].wait_ms == 60_000);
}

#[tokio::test]
async fn refused_renders_go_through_the_fallback_proxy() {
    let run = async |kind, html, available, own_proxy: bool| {
        let limited = html == "slow-down";
        let web = Web::new([(
            "https://a.test/",
            Reply {
                status: if limited { 429 } else { 200 },
                challenge: kind,
                ..reply("shell")
            },
        )]);
        let chromium = Chromium::new(Ok(html));
        let c = builder(&web)
            .browser(chromium.clone())
            .fallback_proxy(available)
            .build()
            .unwrap();
        let mut req = ScrapeRequest::new(url("https://a.test/"));
        req.options.proxy = own_proxy.then(|| "http://93.184.215.14:1".parse().unwrap());
        let got = c.scrape(req).await;
        let renders = chromium.renders.lock().unwrap();
        if limited || html.starts_with("too-many") {
            assert_eq!(got.unwrap_err().code, ErrorCode::RateLimited);
        } else {
            assert!(got.unwrap().rendered);
        }
        renders.iter().map(|r| r.via_fallback).collect::<Vec<_>>()
    };
    let (shell, wall) = (
        ChallengeKind::EmptySpaShell,
        ChallengeKind::CloudflareInterstitial,
    );
    assert_eq!(run(shell, "fine", true, false).await, [false]);
    assert_eq!(
        run(shell, "still-blocked", true, false).await,
        [false, true]
    );
    assert_eq!(run(shell, "still-blocked", false, false).await, [false]);
    assert_eq!(run(shell, "still-blocked", true, true).await, [false]);
    assert_eq!(run(wall, "fine", true, false).await, [true]);
    // A 429 with such a page asks us to slow down, also from the browser.
    assert!(run(wall, "slow-down", true, false).await.is_empty());
    assert_eq!(run(shell, "too-many", true, false).await, [false]);
    assert_eq!(
        run(shell, "too-many by proxy", true, false).await,
        [false, true]
    );
}

#[tokio::test]
async fn scrape_refuses_private_targets_and_url_credentials() {
    let web = Web::new([]);
    let chromium = Chromium::new(Ok("x"));
    let c = builder(&web)
        .browser(chromium.clone())
        .egress(MockRuntime::default().egress())
        .build()
        .unwrap();
    for bad in ["http://127.0.0.1/", "http://169.254.169.254/"] {
        let mut req = ScrapeRequest::new(url(bad));
        req.options.render = RenderMode::Always;
        assert_eq!(
            c.scrape(req).await.unwrap_err().code,
            ErrorCode::EgressBlocked
        );
        assert_eq!(
            c.start(request(bad)).await.unwrap_err().code,
            ErrorCode::EgressBlocked
        );
        assert_eq!(
            c.map(MapRequest::new(url(bad))).await.unwrap_err().code,
            ErrorCode::EgressBlocked
        );
    }
    for bad in ["ftp://a.test/", "https://user:pw@a.test/"] {
        let err = c.scrape(ScrapeRequest::new(url(bad))).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidRequest);
    }
    assert!(web.fetched().is_empty());
    assert_eq!(chromium.renders(), 0);
}

#[tokio::test]
async fn cache_serves_repeats_but_never_credentialed_requests() {
    let web = Web::new([("https://a.test/", reply("hi"))]);
    let c = builder(&web)
        .cache_ttl(Duration::from_secs(60))
        .build()
        .unwrap();
    let plain = ScrapeRequest::new(url("https://a.test/"));
    let first = c.scrape(plain.clone()).await.unwrap();
    let second = c.scrape(plain).await.unwrap();
    assert_eq!(first.page, second.page);
    assert_eq!(web.fetched().len(), 1);

    let mut private = ScrapeRequest::new(url("https://a.test/"));
    private.options.headers.push("Cookie", "s=1");
    c.scrape(private.clone()).await.unwrap();
    c.scrape(private).await.unwrap();
    assert_eq!(web.fetched().len(), 3);
}

// --- crawl ------------------------------------------------------------------

fn tree() -> Arc<Web> {
    Web::new([
        (
            "https://a.test/",
            page(&["/a", "/b", "/a#top", "https://other.test/", "/logo.png"]),
        ),
        ("https://a.test/a", page(&["/", "/a/deep", "/b/"])),
        (
            "https://a.test/b",
            page(&["/nav-only", "https://docs.a.test/"]),
        ),
        ("https://a.test/a/deep", page(&["/a/deeper"])),
        ("https://a.test/nav-only", page(&[])),
        ("https://a.test/a/deeper", page(&[])),
        ("https://docs.a.test/", page(&[])),
    ])
}

#[tokio::test]
async fn crawl_is_breadth_first_deduplicated_and_scoped() {
    let web = tree();
    let c = crawler(&web);
    let mut events = c.subscribe();
    let (job, items) = crawl(&c, request("https://a.test/")).await;
    assert_eq!(job.status, CrawlJobStatus::Completed);
    assert_eq!(
        keys(&items),
        [
            "https://a.test/",
            "https://a.test/a",
            "https://a.test/a/deep",
            "https://a.test/a/deeper",
            "https://a.test/b",
            "https://a.test/nav-only",
        ]
    );
    assert_eq!(items["https://a.test/a/deeper"].depth, 3);
    assert_eq!(web.count("https://a.test/a"), 1);
    assert_eq!(web.count("https://a.test/robots.txt"), 1);
    // Links are followed although the caller did not ask for them.
    let seed = items["https://a.test/"].result.as_ref().unwrap();
    assert!(seed.page.links.is_empty());
    // Announced exactly once.
    assert_eq!(events.recv().await.unwrap().id, job.id);
    assert!(events.try_recv().is_err());
    assert_eq!(c.list(10).await.unwrap(), [job]);
}

#[tokio::test]
async fn crawl_honours_depth_limit_filters_and_subdomains() {
    let web = tree();
    let c = crawler(&web);
    let mut req = request("https://a.test/");
    req.max_depth = 1;
    let (_, items) = crawl(&c, req).await;
    assert_eq!(
        keys(&items),
        ["https://a.test/", "https://a.test/a", "https://a.test/b"]
    );

    let mut req = request("https://a.test/");
    req.limit = 2;
    let (job, items) = crawl(&c, req).await;
    assert_eq!((job.total, items.len()), (2, 2));

    let mut req = request("https://a.test/");
    req.max_depth = 0;
    assert_eq!(crawl(&c, req).await.1.len(), 1);

    let mut req = request("https://a.test/");
    req.include_paths = vec!["^/a".into()];
    req.exclude_paths = vec!["deeper".into()];
    let (_, items) = crawl(&c, req).await;
    assert_eq!(
        keys(&items),
        [
            "https://a.test/",
            "https://a.test/a",
            "https://a.test/a/deep"
        ]
    );

    let mut req = request("https://a.test/");
    req.allow_subdomains = true;
    assert!(crawl(&c, req).await.1.contains_key("https://docs.a.test/"));

    let mut bad = request("https://a.test/");
    bad.include_paths = vec!["(".into()];
    assert_eq!(
        c.start(bad).await.unwrap_err().code,
        ErrorCode::InvalidRequest
    );
}

#[tokio::test]
async fn crawl_respects_robots() {
    let web = Web::new([
        (
            "https://a.test/robots.txt",
            reply("User-agent: *\nDisallow: /private\n"),
        ),
        (
            "https://a.test/",
            page(&["/private/x", "/public", "/private"]),
        ),
        ("https://a.test/public", page(&["/private/y"])),
        ("https://a.test/private", page(&[])),
    ]);
    let c = crawler(&web);
    let (_, items) = crawl(&c, request("https://a.test/")).await;
    assert_eq!(keys(&items), ["https://a.test/", "https://a.test/public"]);
    assert!(!web.fetched().iter().any(|u| u.contains("/private")));

    let mut req = request("https://a.test/");
    req.ignore_robots = true;
    assert_eq!(crawl(&c, req).await.1.len(), 5);

    let (job, items) = crawl(&c, request("https://a.test/private")).await;
    assert_eq!(job.status, CrawlJobStatus::Failed);
    assert_eq!(job.error.unwrap().code, ErrorCode::Forbidden);
    assert_eq!(items.len(), 1);
}

#[tokio::test]
async fn unreachable_robots_blocks_the_host() {
    let web = Web::new([
        ("https://a.test/robots.txt", status(503)),
        ("https://a.test/", page(&[])),
    ]);
    let (job, _) = crawl(&crawler(&web), request("https://a.test/")).await;
    assert_eq!(job.status, CrawlJobStatus::Failed);
    assert_eq!(web.count("https://a.test/"), 0);
}

#[tokio::test]
async fn crawl_delay_and_job_delay_space_requests() {
    let web = Web::new([
        (
            "https://a.test/robots.txt",
            reply("User-agent: *\nCrawl-delay: 0.08\n"),
        ),
        ("https://a.test/", page(&["/1", "/2", "/3"])),
    ]);
    let (job, _) = crawl(&crawler(&web), request("https://a.test/")).await;
    assert_eq!(job.completed, 4);
    let log = web.log.lock().unwrap();
    let times: Vec<Instant> = log
        .iter()
        .filter(|(r, _)| r.url.path() != "/robots.txt")
        .map(|(_, at)| *at)
        .collect();
    assert_eq!(times.len(), 4);
    for pair in times.windows(2) {
        assert!(pair[1] - pair[0] >= Duration::from_millis(60), "{times:?}");
    }
}

#[tokio::test]
async fn slow_host_does_not_block_others() {
    let slow = Reply {
        delay: Duration::from_secs(30),
        ..page(&[])
    };
    let web = Web::new([
        (
            "https://a.test/",
            page(&["https://slow.test/1", "https://slow.test/2", "/x", "/y"]),
        ),
        ("https://slow.test/1", slow.clone()),
        ("https://slow.test/2", slow),
    ]);
    let c = builder(&web).per_host_concurrency(1).build().unwrap();
    let mut req = request("https://a.test/");
    req.allow_external = true;
    req.concurrency = 2;
    let job = c.start(req).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while c.job(&job.id).await.unwrap().completed < 3 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("fast host was starved");
    c.cancel(&job.id).await.unwrap();
}

#[tokio::test]
async fn cancel_stops_the_job_and_is_idempotent() {
    let web = Web::new([
        ("https://a.test/", page(&["/slow", "/later"])),
        (
            "https://a.test/slow",
            Reply {
                delay: Duration::from_secs(30),
                ..page(&["/never"])
            },
        ),
        (
            "https://a.test/later",
            Reply {
                delay: Duration::from_secs(30),
                ..page(&[])
            },
        ),
    ]);
    let c = crawler(&web);
    let mut events = c.subscribe();
    let job = c.start(request("https://a.test/")).await.unwrap();
    while web.count("https://a.test/slow") == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let cancelled = c.cancel(&job.id).await.unwrap();
    assert_eq!(cancelled.status, CrawlJobStatus::Cancelled);
    assert!(cancelled.finished_at.is_some());
    assert_eq!(c.cancel(&job.id).await.unwrap(), cancelled);
    assert_eq!(
        events.recv().await.unwrap().status,
        CrawlJobStatus::Cancelled
    );
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(events.try_recv().is_err());
    assert_eq!(c.job(&job.id).await.unwrap(), cancelled);
    assert_eq!(web.count("https://a.test/never"), 0);
    assert_eq!(
        c.cancel("nope").await.unwrap_err().code,
        ErrorCode::NotFound
    );
    assert_eq!(c.job("nope").await.unwrap_err().code, ErrorCode::NotFound);
}

#[tokio::test]
async fn crawl_retries_rate_limits_and_reports_bot_walls() {
    let limited = Reply {
        status: 429,
        headers: vec![("Retry-After".into(), "0".into())],
        ..reply("")
    };
    let wall = Reply {
        status: 403,
        challenge: ChallengeKind::DataDome,
        ..reply("")
    };
    let web = Web::new([
        ("https://a.test/", page(&["/limited", "/wall", "/gone"])),
        ("https://a.test/limited", limited),
        ("https://a.test/wall", wall),
    ]);
    let (job, items) = crawl(&crawler(&web), request("https://a.test/")).await;
    assert_eq!((job.completed, job.failed), (2, 2));
    assert_eq!(web.count("https://a.test/limited"), 3);
    let code = |u: &str| items[u].error.as_ref().unwrap().code;
    assert_eq!(code("https://a.test/limited"), ErrorCode::RateLimited);
    assert_eq!(code("https://a.test/wall"), ErrorCode::ChallengeBlocked);
    let gone = items["https://a.test/gone"].result.as_ref().unwrap();
    assert_eq!(gone.status, 404);
}

#[tokio::test]
async fn redirects_follow_the_seed_and_drop_duplicates() {
    let to = |target: &str, links: &[&str]| Reply {
        final_url: Some(target.to_owned()),
        ..page(links)
    };
    let web = Web::new([
        (
            "https://a.test/",
            to("https://new.test/", &["/one", "/two", "/out"]),
        ),
        ("https://new.test/one", page(&[])),
        ("https://new.test/two", to("https://new.test/one", &[])),
        ("https://new.test/out", to("https://evil.test/", &[])),
    ]);
    let c = builder(&web).per_host_concurrency(1).build().unwrap();
    let (job, items) = crawl(&c, request("https://a.test/")).await;
    assert_eq!((job.completed, job.failed), (2, 1));
    assert_eq!(
        items["https://new.test/out"].error.as_ref().unwrap().code,
        ErrorCode::Forbidden
    );
}

#[tokio::test]
async fn credential_headers_stay_on_the_seed_host() {
    let web = Web::new([("https://a.test/", page(&["https://b.test/"]))]);
    let c = crawler(&web);
    let mut req = request("https://a.test/");
    req.allow_external = true;
    req.scrape.headers.push("Authorization", "Bearer x");
    req.scrape.headers.push("Accept-Language", "de");
    crawl(&c, req).await;
    for (sent, _) in web.log.lock().unwrap().iter() {
        let page = sent.url.path() != "/robots.txt";
        let on_seed = sent.url.host_str() == Some("a.test");
        assert_eq!(sent.headers.get("authorization").is_some(), page && on_seed);
        assert_eq!(sent.headers.get("accept-language").is_some(), page);
    }
}

#[tokio::test]
async fn crawl_seeds_from_sitemaps() {
    let web = Web::new([
        ("https://a.test/", page(&[])),
        (
            "https://a.test/sitemap.xml",
            reply("<urlset><loc>https://a.test/hidden</loc><loc>https://else.test/</loc></urlset>"),
        ),
        ("https://a.test/hidden", page(&[])),
    ]);
    let c = crawler(&web);
    let mut req = request("https://a.test/");
    req.ignore_sitemap = false;
    let (_, items) = crawl(&c, req).await;
    assert_eq!(keys(&items), ["https://a.test/", "https://a.test/hidden"]);
    assert_eq!(items["https://a.test/hidden"].depth, 1);
}

#[tokio::test]
async fn jobs_resume_after_restart_without_persisting_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let slow = Reply {
        delay: Duration::from_secs(30),
        ..page(&[])
    };
    let web = Web::new([
        ("https://a.test/", page(&["/slow"])),
        ("https://a.test/slow", slow),
    ]);
    let open = || builder(&web).data_dir(dir.path()).build().unwrap();

    let first = open();
    let plain = first.start(request("https://a.test/")).await.unwrap();
    let mut req = request("https://a.test/");
    req.scrape.headers.push("Cookie", "session=hunter2");
    req.scrape.proxy = Some(ProxyConfig::parse("http://bob:s3cret@proxy.test:8080").unwrap());
    let secret = first.start(req).await.unwrap();
    // Both jobs are stuck on their second page.
    while web.count("https://a.test/slow") < 2 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    for id in [&plain.id, &secret.id] {
        assert_eq!(first.job(id).await.unwrap().completed, 1);
    }
    drop(first);
    tokio::time::sleep(Duration::from_millis(50)).await;

    for entry in std::fs::read_dir(dir.path()).unwrap() {
        let bytes = std::fs::read(entry.unwrap().path()).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(!text.contains("hunter2") && !text.contains("s3cret"));
    }

    web.pages
        .lock()
        .unwrap()
        .insert("https://a.test/slow".into(), page(&[]));
    let second = open();
    let done = finished(&second, &plain.id).await;
    assert_eq!(done.status, CrawlJobStatus::Completed);
    assert_eq!((done.total, done.completed), (2, 2));
    assert_eq!(web.count("https://a.test/slow"), 3);

    let lost = finished(&second, &secret.id).await;
    assert_eq!(lost.status, CrawlJobStatus::Failed);
    assert_eq!(lost.error.unwrap().code, ErrorCode::NotConfigured);
}

// --- map --------------------------------------------------------------------

#[tokio::test]
async fn map_merges_sitemaps_and_links() {
    let web = Web::new([
        (
            "https://a.test/robots.txt",
            reply("Sitemap: https://a.test/index.xml\n"),
        ),
        (
            "https://a.test/index.xml",
            reply("<sitemapindex><loc>https://a.test/posts.xml</loc></sitemapindex>"),
        ),
        (
            "https://a.test/posts.xml",
            reply(
                "<urlset><loc>https://a.test/post/rust</loc><loc>https://a.test/about</loc></urlset>",
            ),
        ),
        (
            "https://a.test/sitemap.xml",
            reply(
                "<urlset><loc>https://a.test/about#x</loc><loc>https://b.a.test/sub</loc></urlset>",
            ),
        ),
        (
            "https://a.test/",
            page(&["/about", "/nav-contact", "https://else.test/", "/x.css"]),
        ),
    ]);
    let c = crawler(&web);
    let all = c
        .map(MapRequest::new(url("https://a.test/")))
        .await
        .unwrap();
    let urls: Vec<&str> = all.links.iter().map(|l| l.url.as_str()).collect();
    assert_eq!(
        urls,
        [
            "https://a.test/",
            "https://a.test/about",
            "https://a.test/nav-contact",
            "https://a.test/post/rust",
        ]
    );
    assert!(!all.truncated);
    assert_eq!(all.links[1].title.as_deref(), Some("link to /about"));

    let mut req = MapRequest::new(url("https://a.test/"));
    req.include_subdomains = true;
    req.limit = 2;
    let some = c.map(req).await.unwrap();
    assert_eq!(some.links.len(), 2);
    assert!(some.truncated);

    let mut req = MapRequest::new(url("https://a.test/"));
    req.search = Some("RUST".into());
    // The match is far down the sitemap: a small limit must not hide it.
    req.limit = 1;
    let hits = c.map(req).await.unwrap();
    assert_eq!(hits.links.len(), 1);
    assert_eq!(hits.links[0].url, "https://a.test/post/rust");

    let mut req = MapRequest::new(url("https://a.test/"));
    req.ignore_sitemap = true;
    assert_eq!(c.map(req).await.unwrap().links.len(), 3);
}

#[tokio::test]
async fn map_reports_failure_when_nothing_is_found() {
    let wall = Reply {
        status: 403,
        challenge: ChallengeKind::Akamai,
        ..reply("")
    };
    let web = Web::new([("https://a.test/", wall)]);
    let err = crawler(&web)
        .map(MapRequest::new(url("https://a.test/")))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ChallengeBlocked);

    let hang = Reply {
        delay: Duration::from_secs(30),
        ..page(&[])
    };
    let web = Web::new([("https://a.test/", hang)]);
    let mut req = MapRequest::new(url("https://a.test/"));
    req.timeout_ms = 50;
    let err = crawler(&web).map(req).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Timeout);
}

#[tokio::test]
async fn many_concurrent_jobs_finish() {
    let web = tree();
    let c = Arc::new(crawler(&web));
    let done = Arc::new(AtomicUsize::new(0));
    let mut set = tokio::task::JoinSet::new();
    for _ in 0..8 {
        let (c, done) = (c.clone(), done.clone());
        set.spawn(async move {
            let (job, _) = crawl(&c, request("https://a.test/")).await;
            assert_eq!(job.completed, 6);
            done.fetch_add(1, Ordering::Relaxed);
        });
    }
    while let Some(joined) = set.join_next().await {
        joined.unwrap();
    }
    assert_eq!(done.load(Ordering::Relaxed), 8);
}

// --- shared databases, crashes and limits -----------------------------------

fn delayed(secs: u64, reply: Reply) -> Reply {
    Reply {
        delay: Duration::from_secs(secs),
        ..reply
    }
}

async fn until(what: &str, done: impl Fn() -> bool) {
    tokio::time::timeout(Duration::from_secs(200), async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("never happened: {what}"));
}

fn open_db(dir: &tempfile::TempDir) -> rusqlite::Connection {
    let db = rusqlite::Connection::open(dir.path().join(DATABASE_FILE)).unwrap();
    db.busy_timeout(Duration::from_secs(10)).unwrap();
    db
}

fn open_store(dir: &tempfile::TempDir) -> Store {
    Store::open(Some(&dir.path().join(DATABASE_FILE))).unwrap()
}

/// A stored job that nobody runs, and the id of its seed page.
async fn stored_job(store: &Store, id: &str) -> i64 {
    let job = CrawlJob {
        id: id.into(),
        status: CrawlJobStatus::Queued,
        url: "https://a.test/".into(),
        total: 1,
        completed: 0,
        failed: 0,
        created_at: chrono::Utc::now(),
        finished_at: None,
        error: None,
    };
    let req = request("https://a.test/");
    let seed = NewPage::seed("a.test/".into(), &req.url);
    store.create_job(job, &req, vec![seed]).await.unwrap();
    store.frontier(id).await.unwrap()[0].row.id
}

fn stored_page(size: usize) -> PageRecord {
    PageRecord::Result(Box::new(ScrapeResponse {
        page: ExtractedPage {
            markdown: Some("x".repeat(size)),
            ..ExtractedPage::default()
        },
        status: 200,
        challenge: ChallengeVerdict::default(),
        rendered: false,
        elapsed_ms: 1,
    }))
}

fn new_page(path: &str) -> NewPage {
    NewPage {
        key: format!("a.test{path}"),
        url: format!("https://a.test{path}"),
        depth: 1,
    }
}

#[tokio::test]
async fn a_page_is_never_done_without_its_links() {
    let dir = tempfile::tempdir().unwrap();
    let store = open_store(&dir);
    let seed = stored_job(&store, "j").await;
    open_db(&dir)
        .execute_batch(
            "CREATE TRIGGER crash BEFORE INSERT ON crawl_pages WHEN NEW.key = 'a.test/2'
             BEGIN SELECT RAISE(ABORT, 'crash'); END",
        )
        .unwrap();
    let change = Change {
        finished: vec![(seed, stored_page(1))],
        added: vec![new_page("/1"), new_page("/2")],
        ..Change::default()
    };
    assert!(store.apply("j", change).await.is_err());
    let pages = store.frontier("j").await.unwrap();
    assert_eq!(pages.len(), 1);
    assert!(matches!(pages[0].state, PageState::Queued));
    let job = store.job("j").await.unwrap();
    assert_eq!((job.total, job.completed), (1, 0));
}

#[tokio::test(start_paused = true)]
async fn the_limit_holds_across_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let web = Web::new([
        ("https://a.test/", page(&["/1", "/2"])),
        ("https://a.test/1", page(&[])),
        ("https://a.test/2", delayed(3600, page(&[]))),
    ]);
    let first = builder(&web).data_dir(dir.path()).build().unwrap();
    let mut req = request("https://a.test/");
    req.limit = 3;
    let id = first.start(req).await.unwrap().id;
    while first.job(&id).await.unwrap().completed < 2 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    drop(first);
    web.pages
        .lock()
        .unwrap()
        .insert("https://a.test/2".into(), page(&["/3", "/4", "/5"]));
    let second = builder(&web).data_dir(dir.path()).build().unwrap();
    let job = finished(&second, &id).await;
    assert_eq!((job.total, job.completed), (3, 3));
}

#[tokio::test(start_paused = true)]
async fn a_live_job_stays_with_its_process() {
    let dir = tempfile::tempdir().unwrap();
    let web = Web::new([
        ("https://a.test/", page(&["/slow"])),
        ("https://a.test/slow", delayed(15, page(&[]))),
    ]);
    let one_shot = builder(&web)
        .data_dir(dir.path())
        .resume(false)
        .build()
        .unwrap();
    let mut req = request("https://a.test/");
    req.scrape.headers.push("Cookie", "s=1");
    let id = one_shot.start(req).await.unwrap().id;
    let daemon = builder(&web).data_dir(dir.path()).build().unwrap();
    let job = finished(&daemon, &id).await;
    assert_eq!(job.status, CrawlJobStatus::Completed);
    assert_eq!(web.count("https://a.test/"), 1);
    assert_eq!(web.count("https://a.test/slow"), 1);
}

#[tokio::test(start_paused = true)]
async fn a_crashed_owner_loses_its_job_when_the_lease_expires() {
    let dir = tempfile::tempdir().unwrap();
    let web = Web::new([("https://a.test/", page(&[]))]);
    let crashed = open_store(&dir);
    let seed = stored_job(&crashed, "j").await;
    let daemon = builder(&web).data_dir(dir.path()).build().unwrap();
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert_eq!(
        daemon.job("j").await.unwrap().status,
        CrawlJobStatus::Queued
    );
    open_db(&dir)
        .execute("UPDATE crawl_jobs SET lease_ms = 1", [])
        .unwrap();
    let job = finished(&daemon, "j").await;
    assert_eq!((job.status, job.completed), (CrawlJobStatus::Completed, 1));

    // Should the old owner wake up again, it has no say any more.
    assert_eq!(crashed.renew(vec!["j".into()]).await.unwrap(), ["j"]);
    let late = Change {
        finished: vec![(seed, stored_page(1))],
        ..Change::default()
    };
    assert!(crashed.apply("j", late).await.unwrap().is_none());
}

#[tokio::test(start_paused = true)]
async fn cancelling_from_another_process_stops_the_crawl() {
    let dir = tempfile::tempdir().unwrap();
    let web = Web::new([
        ("https://a.test/", page(&["/slow"])),
        ("https://a.test/slow", delayed(3600, page(&["/never"]))),
    ]);
    let daemon = builder(&web).data_dir(dir.path()).build().unwrap();
    let mut events = daemon.subscribe();
    let id = daemon.start(request("https://a.test/")).await.unwrap().id;
    until("the slow page", || web.count("https://a.test/slow") == 1).await;
    let other = builder(&web)
        .data_dir(dir.path())
        .resume(false)
        .build()
        .unwrap();
    let cancelled = other.cancel(&id).await.unwrap();
    assert_eq!(cancelled.status, CrawlJobStatus::Cancelled);
    until("the crawl stops", || daemon.inner.active.is_empty()).await;
    assert_eq!(events.recv().await.unwrap(), cancelled);
    assert!(events.try_recv().is_err());
}

#[tokio::test]
async fn an_ended_job_takes_no_more_pages() {
    let store = Store::open(None).unwrap();
    let seed = stored_job(&store, "j").await;
    assert!(store.cancel_job("j").await.unwrap());
    let before = store.job("j").await.unwrap();
    for change in [
        Change {
            added: vec![new_page("/1")],
            ..Change::default()
        },
        Change {
            finished: vec![(seed, stored_page(1))],
            ..Change::default()
        },
    ] {
        assert!(store.apply("j", change).await.unwrap().is_none());
    }
    assert_eq!(store.job("j").await.unwrap(), before);
    assert_eq!(store.frontier("j").await.unwrap().len(), 1);
}

#[tokio::test]
async fn writes_outlast_a_lock_held_elsewhere() {
    let dir = tempfile::tempdir().unwrap();
    let store = open_store(&dir);
    stored_job(&store, "j").await;
    let blocker = open_db(&dir);
    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
    let (ended, ()) = tokio::join!(
        store.finish_job("j", CrawlJobStatus::Completed, None),
        async {
            // Longer than SQLite itself waits.
            tokio::time::sleep(Duration::from_millis(900)).await;
            blocker.execute_batch("COMMIT").unwrap();
        }
    );
    ended.unwrap();
    let job = store.job("j").await.unwrap();
    assert_eq!(job.status, CrawlJobStatus::Completed);
}

#[tokio::test(start_paused = true)]
async fn the_final_status_is_stored_however_long_it_takes() {
    let dir = tempfile::tempdir().unwrap();
    let web = Web::new([("https://a.test/", page(&[]))]);
    let c = builder(&web).data_dir(dir.path()).build().unwrap();
    let db = open_db(&dir);
    db.execute_batch(
        "CREATE TRIGGER broken BEFORE UPDATE ON crawl_jobs WHEN NEW.status = 'completed'
         BEGIN SELECT RAISE(ABORT, 'disk trouble'); END",
    )
    .unwrap();
    let id = c.start(request("https://a.test/")).await.unwrap().id;
    tokio::time::sleep(Duration::from_secs(120)).await;
    let job = c.job(&id).await.unwrap();
    assert_eq!((job.status, job.completed), (CrawlJobStatus::Running, 1));
    db.execute_batch("DROP TRIGGER broken").unwrap();
    until("the job ends", || c.inner.active.is_empty()).await;
    let job = c.job(&id).await.unwrap();
    assert_eq!(job.status, CrawlJobStatus::Completed);
}

#[tokio::test]
async fn eviction_shrinks_the_file_and_spares_unfinished_jobs() {
    const MIB: usize = 1024 * 1024;
    let dir = tempfile::tempdir().unwrap();
    let store = open_store(&dir);
    for id in ["running", "old", "mid", "new"] {
        let seed = stored_job(&store, id).await;
        let change = Change {
            finished: vec![(seed, stored_page(3 * MIB))],
            added: vec![new_page("/1")],
            ..Change::default()
        };
        store.apply(id, change).await.unwrap().unwrap();
        if id != "running" {
            store
                .finish_job(id, CrawlJobStatus::Completed, None)
                .await
                .unwrap();
        }
    }
    let db = open_db(&dir);
    let pages = |job: &str| -> i64 {
        db.query_row(
            "SELECT COUNT(*) FROM crawl_pages WHERE job_id = ?1",
            [job],
            |r| r.get(0),
        )
        .unwrap()
    };
    let ids = || async {
        let jobs = store.list(10).await.unwrap();
        jobs.into_iter().map(|j| j.id).collect::<Vec<_>>()
    };
    let size = || {
        std::fs::metadata(dir.path().join(DATABASE_FILE))
            .unwrap()
            .len()
    };

    // Nothing is due.
    store
        .evict(Some(Duration::from_secs(3600)), Some(100 * MIB as u64))
        .await
        .unwrap();
    assert_eq!(ids().await, ["new", "mid", "old", "running"]);

    // 12 MiB are stored: the two oldest finished jobs have to go.
    store.evict(None, Some(7 * MIB as u64)).await.unwrap();
    assert_eq!(ids().await, ["new", "running"]);
    assert_eq!((pages("old"), pages("mid"), pages("running")), (0, 0, 2));
    assert_eq!(
        store.pages("old", None, 1).await.unwrap_err().code,
        ErrorCode::NotFound
    );
    assert!(size() < 7 * MIB as u64, "{}", size());

    db.execute("UPDATE crawl_jobs SET created_at = '2020-01-01T00:00:00.000000Z', finished_at = CASE id WHEN 'new' THEN '2020-01-01T00:00:00.000000Z' END", [])
        .unwrap();
    store
        .evict(Some(Duration::from_secs(3600)), None)
        .await
        .unwrap();
    assert_eq!(ids().await, ["running"]);
}

#[tokio::test(start_paused = true)]
async fn only_a_resuming_crawler_evicts() {
    let dir = tempfile::tempdir().unwrap();
    let web = Web::new([]);
    let store = open_store(&dir);
    stored_job(&store, "j").await;
    assert!(store.cancel_job("j").await.unwrap());
    open_db(&dir)
        .execute(
            "UPDATE crawl_jobs SET finished_at = '2020-01-01T00:00:00.000000Z'",
            [],
        )
        .unwrap();
    let open = |resume| {
        builder(&web)
            .data_dir(dir.path())
            .retention_hours(1)
            .store_max_mb(1)
            .resume(resume)
            .build()
            .unwrap()
    };
    let one_shot = open(false);
    tokio::time::sleep(Duration::from_secs(1300)).await;
    assert_eq!(one_shot.list(10).await.unwrap().len(), 1);
    let daemon = open(true);
    tokio::time::sleep(Duration::from_secs(1300)).await;
    assert!(daemon.list(10).await.unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn databases_from_before_leases_still_open() {
    let dir = tempfile::tempdir().unwrap();
    let web = Web::new([("https://a.test/1", page(&[]))]);
    let db = open_db(&dir);
    db.execute_batch(
        "PRAGMA journal_mode=WAL;
         CREATE TABLE crawl_jobs (
            seq INTEGER PRIMARY KEY AUTOINCREMENT, id TEXT NOT NULL UNIQUE,
            status TEXT NOT NULL, url TEXT NOT NULL, request TEXT NOT NULL, proxy TEXT,
            lost_secret INTEGER NOT NULL, total INTEGER NOT NULL DEFAULT 0,
            completed INTEGER NOT NULL DEFAULT 0, failed INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL, finished_at TEXT, error TEXT);
         CREATE TABLE crawl_pages (
            id INTEGER PRIMARY KEY AUTOINCREMENT, job_id TEXT NOT NULL, key TEXT NOT NULL,
            url TEXT NOT NULL, depth INTEGER NOT NULL, state INTEGER NOT NULL DEFAULT 0,
            done_seq INTEGER, result TEXT, error TEXT, UNIQUE (job_id, key));",
    )
    .unwrap();
    let request = serde_json::to_string(&request("https://a.test/")).unwrap();
    db.execute(
        "INSERT INTO crawl_jobs (id, status, url, request, lost_secret, total, failed, created_at)
         VALUES ('j', 'running', 'https://a.test/', ?1, 0, 2, 1, '2026-01-01T00:00:00.000000Z')",
        [request],
    )
    .unwrap();
    db.execute_batch(
        r#"INSERT INTO crawl_pages (job_id, key, url, depth, state, done_seq, error) VALUES
             ('j', 'a.test/', 'https://a.test/', 0, 1, 1, '{"code":"timeout","message":"x"}'),
             ('j', 'a.test/1', 'https://a.test/1', 1, 0, NULL, NULL);"#,
    )
    .unwrap();
    let c = builder(&web).data_dir(dir.path()).build().unwrap();
    let job = finished(&c, "j").await;
    assert_eq!((job.total, job.completed, job.failed), (2, 1, 1));
    let bytes: i64 = db
        .query_row("SELECT bytes FROM crawl_jobs", [], |r| r.get(0))
        .unwrap();
    assert!(bytes > 32, "{bytes}");
    // And once more, now that it is upgraded.
    drop(open_store(&dir));
}

#[tokio::test]
async fn result_pages_are_bounded_in_bytes() {
    const MIB: usize = 1024 * 1024;
    let store = Store::open(None).unwrap();
    let seed = stored_job(&store, "j").await;
    let added = (1..6).map(|i| new_page(&format!("/{i}"))).collect();
    let change = Change {
        added,
        ..Change::default()
    };
    let rows = store.apply("j", change).await.unwrap().unwrap();
    let ids = std::iter::once(seed).chain(rows.iter().map(|r| r.id));
    // The second alone is more than fits.
    let sizes = [1, 9, 3, 3, 3, 1].map(|n| n * MIB);
    let change = Change {
        finished: ids.zip(sizes.map(stored_page)).collect(),
        ..Change::default()
    };
    store.apply("j", change).await.unwrap().unwrap();

    let mut counts = Vec::new();
    let mut urls = Vec::new();
    let mut cursor = None;
    loop {
        let page = store.pages("j", cursor.as_deref(), 1000).await.unwrap();
        counts.push(page.items.len());
        urls.extend(page.items.into_iter().map(|i| i.url));
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(counts, [1, 1, 2, 2]);
    urls.dedup();
    assert_eq!(urls.len(), 6);
}

fn detour() -> Arc<Web> {
    // `/target` is found three hops away before the slow page shows that it is two.
    Web::new([
        ("https://a.test/", page(&["/slow", "/a"])),
        ("https://a.test/a", page(&["/b"])),
        ("https://a.test/b", page(&["/target"])),
        ("https://a.test/target", page(&["/leaf"])),
        ("https://a.test/leaf", page(&["/too-deep"])),
        ("https://a.test/slow", delayed(5, page(&["/target"]))),
        ("https://a.test/too-deep", page(&[])),
    ])
}

fn check_detour(web: &Web, items: &BTreeMap<String, CrawlItem>) {
    assert_eq!(items["https://a.test/target"].depth, 2);
    assert_eq!(items["https://a.test/leaf"].depth, 3);
    assert!(!items.contains_key("https://a.test/too-deep"));
    assert_eq!(web.count("https://a.test/target"), 1);
}

#[tokio::test(start_paused = true)]
async fn a_shorter_path_found_later_reaches_deeper_pages() {
    let web = detour();
    let mut req = request("https://a.test/");
    req.max_depth = 3;
    let (_, items) = crawl(&crawler(&web), req).await;
    check_detour(&web, &items);
}

#[tokio::test(start_paused = true)]
async fn a_shorter_path_found_after_a_restart_reaches_deeper_pages() {
    let dir = tempfile::tempdir().unwrap();
    let web = detour();
    let first = builder(&web).data_dir(dir.path()).build().unwrap();
    let mut req = request("https://a.test/");
    req.max_depth = 3;
    let id = first.start(req).await.unwrap().id;
    while first.job(&id).await.unwrap().completed < 4 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    drop(first);
    let second = builder(&web).data_dir(dir.path()).build().unwrap();
    finished(&second, &id).await;
    let page = second.pages(&id, None, 100).await.unwrap();
    let items = page.items.into_iter().map(|i| (i.url.clone(), i)).collect();
    check_detour(&web, &items);
}

#[tokio::test(start_paused = true)]
async fn page_and_job_limits_hold_across_the_process() {
    let slow = || delayed(1, page(&["/1", "/2", "/3", "/4"]));
    let web = Web::new([
        ("https://a.test/", slow()),
        ("https://b.test/", slow()),
        ("https://c.test/", slow()),
        ("https://a.test/1", slow()),
        ("https://a.test/2", slow()),
        ("https://b.test/1", slow()),
        ("https://b.test/2", slow()),
    ]);
    let c = builder(&web)
        .max_concurrent_pages(3)
        .max_running_jobs(2)
        .build()
        .unwrap();
    let mut ids = Vec::new();
    for seed in ["https://a.test/", "https://b.test/", "https://c.test/"] {
        ids.push(c.start(request(seed)).await.unwrap().id);
    }
    until("two jobs run", || web.fetched().len() >= 2).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut states = Vec::new();
    for id in &ids {
        states.push(c.job(id).await.unwrap().status);
    }
    let queued = states.iter().filter(|s| **s == CrawlJobStatus::Queued);
    assert_eq!(queued.count(), 1, "{states:?}");
    let scrapes = (0..4).map(|_| c.scrape(ScrapeRequest::new(url("https://a.test/1"))));
    for got in futures_util::future::join_all(scrapes).await {
        got.unwrap();
    }
    for id in &ids {
        assert_eq!(finished(&c, id).await.status, CrawlJobStatus::Completed);
    }
    assert_eq!(web.peak.load(Ordering::SeqCst), 3);

    let busy = builder(&web).max_concurrent_pages(1).build().unwrap();
    let mut hurried = ScrapeRequest::new(url("https://a.test/1"));
    hurried.options.timeout_ms = 200;
    let first = busy.scrape(ScrapeRequest::new(url("https://a.test/1")));
    let (first, second) = tokio::join!(first, busy.scrape(hurried));
    first.unwrap();
    assert_eq!(second.unwrap_err().code, ErrorCode::CapacityExhausted);
}

#[tokio::test(start_paused = true)]
async fn slow_sitemaps_do_not_hold_up_links() {
    let sitemap = reply("<urlset><loc>https://a.test/listed</loc></urlset>");
    let web = Web::new([
        ("https://a.test/", page(&["/linked"])),
        ("https://a.test/linked", page(&["/deeper"])),
        ("https://a.test/deeper", page(&[])),
        ("https://a.test/listed", page(&[])),
        ("https://a.test/sitemap.xml", delayed(10, sitemap)),
    ]);
    let c = crawler(&web);
    let start = tokio::time::Instant::now();
    let mut req = request("https://a.test/");
    req.ignore_sitemap = false;
    let id = c.start(req).await.unwrap().id;
    until("links are followed", || {
        web.count("https://a.test/deeper") == 1
    })
    .await;
    assert!(start.elapsed() < Duration::from_secs(5));
    assert_eq!(finished(&c, &id).await.completed, 4);
}

#[tokio::test]
async fn sitemap_only_follows_no_links() {
    let web = Web::new([
        ("https://a.test/", page(&["/linked"])),
        ("https://a.test/listed", page(&["/linked"])),
        (
            "https://a.test/sitemap.xml",
            reply("<urlset><loc>https://a.test/listed</loc></urlset>"),
        ),
    ]);
    let c = crawler(&web);
    let mut req = CrawlRequest::new(url("https://a.test/"));
    req.sitemap_only = true;
    let (_, items) = crawl(&c, req.clone()).await;
    assert_eq!(keys(&items), ["https://a.test/", "https://a.test/listed"]);
    req.ignore_sitemap = true;
    let err = c.start(req).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidRequest);

    let before = web.count("https://a.test/");
    let mut req = MapRequest::new(url("https://a.test/"));
    req.sitemap_only = true;
    let got = c.map(req.clone()).await.unwrap();
    let urls: Vec<&str> = got.links.iter().map(|l| l.url.as_str()).collect();
    assert_eq!(urls, ["https://a.test/listed"]);
    assert_eq!(web.count("https://a.test/"), before);
    req.ignore_sitemap = true;
    let err = c.map(req).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidRequest);
}

#[tokio::test]
async fn queries_can_be_ignored_and_filters_can_see_them() {
    let web = Web::new([(
        "https://a.test/",
        page(&["/p?x=1", "/p?x=2", "/p", "/q?lang=de", "/q?lang=en"]),
    )]);
    let c = crawler(&web);
    let mut req = request("https://a.test/");
    assert_eq!(crawl(&c, req.clone()).await.1.len(), 6);
    req.include_paths = vec!["lang=de$".into()];
    assert_eq!(crawl(&c, req.clone()).await.1.len(), 1);
    req.match_full_url = true;
    let (_, items) = crawl(&c, req.clone()).await;
    assert_eq!(
        keys(&items),
        ["https://a.test/", "https://a.test/q?lang=de"]
    );
    req.include_paths.clear();
    req.ignore_query = true;
    let (_, items) = crawl(&c, req).await;
    assert_eq!(
        keys(&items),
        [
            "https://a.test/",
            "https://a.test/p?x=1",
            "https://a.test/q?lang=de"
        ]
    );
}

#[tokio::test]
async fn hash_routes_are_pages_only_a_browser_can_tell_apart() {
    let shell = Reply {
        challenge: ChallengeKind::EmptySpaShell,
        ..page(&["#/a", "#!/b", "#top"])
    };
    let web = Web::new([("https://a.test/", shell)]);
    let nav = "<a href=\"#/a\">a</a><a href=\"#!/b\">b</a><a href=\"#top\">top</a>";
    let chromium = Chromium::new(Ok(nav));
    let c = builder(&web).browser(chromium.clone()).build().unwrap();
    let (_, items) = crawl(&c, request("https://a.test/")).await;
    assert_eq!(
        keys(&items),
        [
            "https://a.test/",
            "https://a.test/#!/b",
            "https://a.test/#/a"
        ]
    );
    assert!(items.values().all(|i| i.result.as_ref().unwrap().rendered));
    assert_eq!(chromium.renders(), 3);

    // Over HTTP they are all the same document.
    let mut never = request("https://a.test/#/a");
    never.scrape.render = RenderMode::Never;
    let (_, items) = crawl(&c, never).await;
    assert_eq!(keys(&items), ["https://a.test/"]);
    let (_, items) = crawl(&crawler(&web), request("https://a.test/")).await;
    assert_eq!(keys(&items), ["https://a.test/"]);
}

#[tokio::test]
async fn a_hash_route_is_rendered_even_if_the_document_looks_fine() {
    let web = Web::new([("https://a.test/", reply("start page"))]);
    let chromium = Chromium::new(Ok("the route"));
    let c = builder(&web).browser(chromium).build().unwrap();
    let route = ScrapeRequest::new(url("https://a.test/#/a"));
    let got = c.scrape(route.clone()).await.unwrap();
    assert_eq!(got.page.markdown.as_deref(), Some("the route"));

    // The start page must not pass for the route.
    let broken = Chromium::new(Err(SondeError::new(ErrorCode::BrowserUnavailable, "down")));
    let c = builder(&web).browser(broken).build().unwrap();
    let err = c.scrape(route).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::BrowserUnavailable);
}

#[tokio::test]
async fn discovering_links_takes_one_extraction() {
    let web = Web::new([("https://a.test/", page(&["/nav-a"]))]);
    let extract = Arc::<Extract>::default();
    let c = DefaultCrawler::builder(web, extract.clone())
        .build()
        .unwrap();
    let mut req = request("https://a.test/");
    req.limit = 1;
    crawl(&c, req).await;
    assert_eq!(extract.0.load(Ordering::Relaxed), 1);
    let mut req = MapRequest::new(url("https://a.test/"));
    req.ignore_sitemap = true;
    assert_eq!(c.map(req).await.unwrap().links.len(), 2);
    assert_eq!(extract.0.load(Ordering::Relaxed), 2);
}

/// Counts proxy lookups.
struct Guard {
    inner: Arc<dyn EgressGuard>,
    proxies: AtomicUsize,
}

#[async_trait]
impl EgressGuard for Guard {
    fn policy(&self) -> &EgressPolicy {
        self.inner.policy()
    }
    fn validate_url(&self, url: &Url) -> SondeResult<()> {
        self.inner.validate_url(url)
    }
    fn validate_ip(&self, ip: std::net::IpAddr) -> SondeResult<()> {
        self.inner.validate_ip(ip)
    }
    async fn resolve_and_validate(&self, url: &Url) -> SondeResult<ValidatedAddr> {
        self.inner.resolve_and_validate(url).await
    }
    async fn validate_proxy(&self, proxy: &ProxyConfig) -> SondeResult<ValidatedAddr> {
        self.proxies.fetch_add(1, Ordering::Relaxed);
        self.inner.validate_proxy(proxy).await
    }
}

#[tokio::test]
async fn the_fetcher_and_the_browser_get_to_check_the_proxy() {
    let web = Web::new([("https://a.test/", reply("hi"))]);
    let guard = Arc::new(Guard {
        inner: MockRuntime::default().egress(),
        proxies: AtomicUsize::new(0),
    });
    let chromium = Chromium::new(Ok("rendered"));
    let c = builder(&web)
        .browser(chromium.clone())
        .egress(guard.clone())
        .build()
        .unwrap();
    let proxy = ProxyConfig::parse("http://127.0.0.1:8080").unwrap();
    let mut req = ScrapeRequest::new(url("https://a.test/"));
    req.options.proxy = Some(proxy.clone());
    c.scrape(req.clone()).await.unwrap();
    req.options.render = RenderMode::Always;
    c.scrape(req).await.unwrap();
    assert_eq!(guard.proxies.load(Ordering::Relaxed), 0);
    assert_eq!(web.log.lock().unwrap()[0].0.proxy, Some(proxy.clone()));
    assert_eq!(
        chromium.renders.lock().unwrap()[0].proxy,
        Some(proxy.clone())
    );

    // A job would only find out later.
    let mut req = request("https://a.test/");
    req.scrape.proxy = Some(proxy);
    let err = c.start(req).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::EgressBlocked);
}

fn urlset(urls: &[&str]) -> Reply {
    let locs: String = urls.iter().map(|u| format!("<loc>{u}</loc>")).collect();
    reply(format!("<urlset>{locs}</urlset>"))
}

/// A large site around `/docs/x/`, which its sitemap lists last.
fn crowded() -> Arc<Web> {
    let index: String = (0..20)
        .map(|i| format!("<loc>https://a.test/s{i}.xml</loc>"))
        .collect();
    let web = Web::new([
        (
            "https://a.test/sitemap.xml",
            reply(format!("<sitemapindex>{index}</sitemapindex>")),
        ),
        (
            "https://a.test/docs/x/",
            page(&["/docs/x/b", "/zebra", "/docs/x/a"]),
        ),
    ]);
    let mut pages = web.pages.lock().unwrap();
    for i in 0..20 {
        let (a, b) = (
            format!("https://a.test/a{i}"),
            format!("https://a.test/b{i}"),
        );
        let mut listed = vec![a.as_str(), b.as_str()];
        if i == 19 {
            listed.push("https://a.test/docs/x/listed");
        }
        pages.insert(format!("https://a.test/s{i}.xml"), urlset(&listed));
    }
    drop(pages);
    web
}

#[tokio::test(start_paused = true)]
async fn map_prefers_the_section_it_was_pointed_at() {
    let web = crowded();
    let c = builder(&web)
        .host_delay(Duration::from_millis(1))
        .build()
        .unwrap();
    let mut req = MapRequest::new(url("https://a.test/docs/x/"));
    let paths = |got: &MapResponse| -> Vec<String> {
        let urls = got.links.iter().map(|l| url(&l.url).path().to_owned());
        urls.collect()
    };
    req.limit = 6;
    let got = c.map(req.clone()).await.unwrap();
    assert!(got.truncated);
    assert_eq!(
        paths(&got),
        [
            "/docs/x/",
            "/docs/x/a",
            "/docs/x/b",
            "/docs/x/listed",
            "/zebra",
            "/a0"
        ]
    );

    // The page alone has enough, so the slow rest is not awaited.
    for (at, reply) in web.pages.lock().unwrap().iter_mut() {
        if at.ends_with(".xml") {
            reply.delay = Duration::from_secs(5);
        }
    }
    let start = tokio::time::Instant::now();
    req.limit = 3;
    let got = c.map(req.clone()).await.unwrap();
    assert_eq!(paths(&got), ["/docs/x/", "/docs/x/a", "/docs/x/b"]);
    assert!(got.truncated);
    assert!(start.elapsed() < Duration::from_secs(5));

    // A search has to see everything.
    req.search = Some("b17".into());
    req.timeout_ms = 60_000;
    assert_eq!(paths(&c.map(req).await.unwrap()), ["/b17"]);
}

#[tokio::test]
async fn crawl_spends_its_limit_on_its_section_first() {
    let web = crowded();
    web.pages
        .lock()
        .unwrap()
        .insert("https://a.test/docs/x/a".into(), page(&["/docs/x/a/deep"]));
    let c = crawler(&web);
    let mut req = CrawlRequest::new(url("https://a.test/docs/x/"));
    req.limit = 8;
    let (job, items) = crawl(&c, req).await;
    assert_eq!(job.total, 8);
    let first = [
        "https://a.test/docs/x/",
        "https://a.test/docs/x/a",
        "https://a.test/docs/x/a/deep",
        "https://a.test/docs/x/b",
        "https://a.test/docs/x/listed",
        "https://a.test/zebra",
    ];
    for page in first {
        assert!(items.contains_key(page), "{page} is missing");
    }
    // What is left goes to the rest of the site.
    assert_eq!(items.len(), 8);
}

// --- robots & URLs ----------------------------------------------------------

#[test]
fn robots_groups_and_precedence() {
    let robots = Robots::parse(
        b"\xef\xbb\xbfUser-agent: googlebot\nDisallow: /\n\n\
          User-agent: *\nDisallow: /star\n\n\
          User-agent: other\nUser-agent: Sonde/1.0 # us\nDisallow: /p\nAllow: /p/open\n\
          Disallow: /*.pdf$\nDisallow:\nCrawl-delay: 2\nSitemap: https://a.test/s.xml\n",
    );
    assert!(robots.allows_path("/star"));
    assert!(!robots.allows_path("/p/x"));
    assert!(robots.allows_path("/p/open/x"));
    assert!(!robots.allows_path("/a/b.pdf"));
    assert!(robots.allows_path("/a/b.pdf?x"));
    assert!(robots.allows_path("/robots.txt"));
    assert_eq!(robots.crawl_delay(), Some(Duration::from_secs(2)));
    assert_eq!(robots.sitemaps(), ["https://a.test/s.xml"]);

    let encoded =
        Robots::parse("User-agent: *\nDisallow: /caf\u{e9}\nDisallow: /%7ejoe".as_bytes());
    assert!(!encoded.is_allowed(&url("https://a.test/caf%c3%a9")));
    assert!(!encoded.is_allowed(&url("https://a.test/~joe")));
}

fn any_url() -> impl Strategy<Value = Url> {
    (
        "(https?)",
        "(www\\.)?[a-z]{1,8}\\.(com|test)\\.?",
        "(/([a-zA-Z0-9._~-]|%[0-9a-fA-F]{2}|%| |é){0,8}){0,4}/?",
        proptest::collection::vec("(utm_x|a|b|q|gclid)=([a-z0-9]|%[0-9A-F]{2}|%){0,4}", 0..4),
    )
        .prop_filter_map("unparseable", |(scheme, host, path, query)| {
            Url::parse(&format!("{scheme}://{host}{path}?{}", query.join("&"))).ok()
        })
}

proptest! {
    #[test]
    fn normalization_is_idempotent(url in any_url()) {
        let once = normalize_url(&url);
        prop_assert_eq!(&normalize_url(&once), &once);
        prop_assert_eq!(dedup_key(&once), dedup_key(&url));
        prop_assert!(once.fragment().is_none());
        prop_assert!(once.username().is_empty() && once.password().is_none());
    }

    #[test]
    fn only_hash_routes_survive(route in "!?/[a-z/]{0,8}", anchor in "[a-z!]?[a-z0-9=-]{0,8}") {
        let base = url("https://a.test/app");
        let with = |f: &str| url(&format!("{base}#{f}"));
        let (routed, anchored) = (with(&route), with(&anchor));
        prop_assert_eq!(normalize_url(&routed), routed.clone());
        prop_assert_ne!(dedup_key(&routed), dedup_key(&base));
        prop_assert_eq!(normalize_url(&anchored), base.clone());
        prop_assert_eq!(dedup_key(&anchored), dedup_key(&base));
    }

    #[test]
    fn dedup_key_ignores_fragment_tracking_order_and_slash(
        path in "(/[a-z]{1,5}){1,3}",
        mut params in proptest::collection::vec("[a-d]=[0-9]", 0..4),
        fragment in "[a-z]{0,5}",
    ) {
        let a = url(&format!("https://a.test{path}?{}", params.join("&")));
        params.reverse();
        let b = url(&format!(
            "http://www.a.test{path}/?{}&utm_source=x#{fragment}",
            params.join("&")
        ));
        prop_assert_eq!(dedup_key(&a), dedup_key(&b));
        let other = url(&format!("https://a.test{path}x?{}", params.join("&")));
        prop_assert_ne!(dedup_key(&a), dedup_key(&other));
    }

    #[test]
    fn normalizing_arbitrary_urls_never_panics(input in "\\PC{0,60}") {
        for candidate in [input.clone(), format!("http://{input}")] {
            if let Ok(u) = Url::parse(&candidate) {
                let _ = dedup_key(&u);
                let once = normalize_url(&u);
                prop_assert_eq!(normalize_url(&once), once);
            }
        }
    }

    /// The hand-written matcher agrees with a regex translation of the pattern.
    #[test]
    fn robots_matching_agrees_with_regex(
        rules in proptest::collection::vec((any::<bool>(), "/[ab/*]{0,6}\\$?"), 1..6),
        path in "/[ab/]{0,10}",
    ) {
        let mut text = String::from("User-agent: *\n");
        for (allow, pattern) in &rules {
            let kind = if *allow { "Allow" } else { "Disallow" };
            text.push_str(&format!("{kind}: {pattern}\n"));
        }
        let expected = rules
            .iter()
            .filter(|(_, pattern)| {
                let (body, end) = match pattern.strip_suffix('$') {
                    Some(body) => (body, "$"),
                    None => (pattern.as_str(), ""),
                };
                let parts: Vec<String> = body.split('*').map(regex::escape).collect();
                Regex::new(&format!("^{}{end}", parts.join(".*"))).unwrap().is_match(&path)
            })
            .max_by_key(|(allow, pattern)| (pattern.len(), *allow))
            .is_none_or(|(allow, _)| *allow);
        prop_assert_eq!(Robots::parse(text.as_bytes()).allows_path(&path), expected);
    }

    #[test]
    fn robots_parser_never_panics(body in proptest::collection::vec(any::<u8>(), 0..400), path in "\\PC{0,30}") {
        let _ = Robots::parse(&body).allows_path(&path);
    }

    #[test]
    fn disallow_prefix_blocks_every_extension(prefix in "/[a-z]{1,6}", rest in "[a-z/]{0,12}") {
        let robots = Robots::parse(format!("User-agent: *\nDisallow: {prefix}").as_bytes());
        let path = format!("{prefix}{rest}");
        prop_assert!(!robots.allows_path(&path));
    }
}

// --- cache per request ------------------------------------------------------

#[tokio::test]
async fn max_age_decides_per_request() {
    let web = Web::new([("https://a.test/", page(&[]))]);
    let crawler = crawler(&web);
    let scrape = async |max_age: Option<u64>, change: fn(&mut ScrapeRequest)| {
        let mut req = ScrapeRequest::new(url("https://a.test/"));
        req.options.max_age_ms = max_age;
        change(&mut req);
        crawler.scrape(req).await.unwrap();
        web.fetched().len()
    };
    assert_eq!(scrape(None, |_| ()).await, 1);
    assert_eq!(
        scrape(Some(60_000), |_| ()).await,
        2,
        "nothing was stored unasked"
    );
    assert_eq!(
        scrape(Some(60_000), |r| r.options.timeout_ms = 9_000).await,
        2
    );
    assert_eq!(scrape(None, |_| ()).await, 3, "no wish for a copy");
    assert_eq!(scrape(Some(0), |_| ()).await, 4, "0 is always fresh");
    assert_eq!(scrape(Some(60_000), |_| ()).await, 4);
    let other = |r: &mut ScrapeRequest| r.options.extract.only_main_content = false;
    assert_eq!(
        scrape(Some(60_000), other).await,
        5,
        "other options, other page"
    );

    let private: [fn(&mut ScrapeRequest); 3] = [
        |r| r.options.headers.push("Cookie", "id=1"),
        |r| r.options.headers.push("Authorization", "Bearer x"),
        |r| r.options.proxy = Some(ProxyConfig::parse("http://p.test:1").unwrap()),
    ];
    let mut fetches = 5;
    for change in private.into_iter().flat_map(|c| [c, c]) {
        fetches += 1;
        assert_eq!(scrape(Some(60_000), change).await, fetches);
    }
}

#[tokio::test]
async fn pages_can_stay_out_of_the_cache_and_it_is_bounded() {
    let big = "x".repeat(700_000);
    let web = Web::new([
        ("https://a.test/1", reply(big.clone())),
        ("https://a.test/2", reply(big)),
        ("https://a.test/3", page(&[])),
    ]);
    // A copy holds the text four times: as Markdown, HTML, text and once more as JSON.
    let crawler = builder(&web).cache_max_mb(3).build().unwrap();
    let scrape = async |path: &str, keep: bool| {
        let mut req = ScrapeRequest::new(url(&format!("https://a.test/{path}")));
        req.options.max_age_ms = Some(60_000);
        req.options.store_in_cache = keep;
        crawler.scrape(req).await.unwrap();
        web.count(&format!("https://a.test/{path}"))
    };
    assert_eq!(scrape("3", false).await, 1);
    assert_eq!(
        scrape("3", true).await,
        2,
        "the first one left nothing behind"
    );
    assert_eq!(scrape("3", false).await, 2, "reading is fine");
    assert_eq!(scrape("1", true).await, 1);
    assert_eq!(scrape("2", true).await, 1);
    assert_eq!(scrape("2", true).await, 1, "the newest is kept");
    assert_eq!(scrape("1", true).await, 2, "the oldest had to go");
}

// --- batches ----------------------------------------------------------------

#[tokio::test]
async fn a_batch_scrapes_exactly_the_listed_pages() {
    let web = Web::new([
        ("https://a.test/1", page(&["/never"])),
        (
            "https://a.test/old",
            Reply {
                final_url: Some("https://a.test/1".into()),
                ..page(&[])
            },
        ),
        ("https://b.test/?utm_source=x", page(&[])),
    ]);
    let crawler = crawler(&web);
    let mut req = CrawlRequest::new(url("https://a.test/old"));
    req.urls = [
        "https://a.test/old",
        "https://a.test/1",
        "https://b.test/?utm_source=x",
        "https://a.test/1",
        "https://a.test/gone",
    ]
    .map(url)
    .to_vec();
    req.scrape.headers.push("Cookie", "id=1");
    let (job, items) = crawl(&crawler, req.clone()).await;
    assert!(job.id.starts_with("batch_"));
    assert_eq!((job.status, job.total), (CrawlJobStatus::Completed, 4));
    assert_eq!(
        keys(&items),
        [
            "https://a.test/1",
            "https://a.test/gone",
            "https://a.test/old",
            "https://b.test/?utm_source=x",
        ],
        "a redirect to a listed page drops neither"
    );
    let log = web.log.lock().unwrap().clone();
    let pages = log.iter().filter(|(r, _)| r.url.path() != "/robots.txt");
    assert!(
        pages
            .clone()
            .all(|(r, _)| r.headers.get("cookie").is_some())
    );
    assert_eq!(pages.count(), 4);

    req.incremental = true;
    assert!(crawler.start(req.clone()).await.is_err());
    req.incremental = false;
    req.urls.push(url("ftp://a.test/"));
    assert!(crawler.start(req).await.is_err());
}

// --- pace -------------------------------------------------------------------

#[test]
fn a_refused_host_gets_its_pace_back() {
    let mut pace = Pace::default();
    assert_eq!((pace.slots(4), pace.gap()), (4, Duration::ZERO));
    pace.refused();
    pace.refused();
    let first = pace.gap();
    assert_eq!(pace.slots(4), 1);
    assert_eq!(
        first,
        Duration::from_millis(500),
        "parallel refusals are one"
    );
    (0..8).for_each(|_| pace.answered(4));
    assert_eq!(pace.slots(4), 2);
    assert!(pace.gap() < first);
    (0..16).for_each(|_| pace.answered(4));
    assert_eq!((pace.slots(4), pace.gap()), (4, Duration::from_millis(0)));

    pace.refused();
    (0..8).for_each(|_| pace.answered(4));
    assert_eq!(pace.slots(4), 1, "it takes longer the second time");
    let mut slow = Pace::default();
    for _ in 0..40 {
        slow.refused();
        slow.answered(4);
    }
    assert_eq!(slow.gap(), Duration::from_secs(30));
}

#[tokio::test(start_paused = true)]
async fn a_crawl_waits_for_a_site_that_is_left_alone() {
    let limited = "https://a.test/p";
    let web = Web::new([
        ("https://a.test/", page(&["/p"])),
        (limited, reply("resting")),
    ]);
    let crawler = crawler(&web);
    let job = crawler.start(request("https://a.test/")).await.unwrap();
    until("the refusal", || web.count(limited) > 0).await;
    let asked = tokio::time::Instant::now();
    web.pages.lock().unwrap().insert(limited.into(), page(&[]));
    while !crawler.job(&job.id).await.unwrap().status.is_terminal() {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(crawler.job(&job.id).await.unwrap().completed, 2);
    assert_eq!(web.count(limited), 2);
    let waited = asked.elapsed();
    assert!(waited >= Duration::from_secs(29), "{waited:?}");
}

#[tokio::test(start_paused = true)]
async fn a_crawl_waits_for_a_minute_in_all() {
    let paths: Vec<String> = (0..20).map(|i| format!("/p{i}")).collect();
    let mut links: Vec<&str> = paths.iter().map(String::as_str).collect();
    links.push("https://b.test/");
    let after = |secs: &str| Reply {
        headers: vec![("Retry-After".into(), secs.into())],
        ..status(429)
    };
    // Pages that wait at the same time count once, and nobody waits for longer than that.
    for (limited, wait) in [(reply("resting"), 60), (after("30"), 60), (after("120"), 0)] {
        let web = Web::new([
            ("https://a.test/", page(&links)),
            ("https://b.test/", page(&[])),
        ]);
        for path in &paths {
            let at = format!("https://a.test{path}");
            web.pages.lock().unwrap().insert(at, limited.clone());
        }
        let mut req = request("https://a.test/");
        req.allow_external = true;
        let started = tokio::time::Instant::now();
        let (job, items) = crawl(&crawler(&web), req).await;
        let took = started.elapsed().as_secs();
        assert!((wait..=wait + 15).contains(&took), "{took}");
        assert_eq!((job.completed, job.failed), (2, 20));
        let error = items["https://a.test/p19"].error.as_ref().unwrap();
        assert_eq!(error.code, ErrorCode::RateLimited);
        assert!(error.retry_after_ms.is_some());
    }
}

#[tokio::test(start_paused = true)]
async fn a_pause_of_another_host_does_not_hold_up_this_one() {
    let refused = Reply {
        final_url: Some("https://b.test/".into()),
        headers: vec![("Retry-After".into(), "30".into())],
        ..status(429)
    };
    let paths: Vec<String> = (0..20).map(|i| format!("/p{i}")).collect();
    let links: Vec<&str> = paths.iter().map(String::as_str).collect();
    for limited in [reply("resting"), refused] {
        let web = Web::new([
            ("https://a.test/", page(&links)),
            ("https://a.test/p0", limited),
        ]);
        let started = tokio::time::Instant::now();
        let crawler = crawler(&web);
        crawler.start(request("https://a.test/")).await.unwrap();
        until("the last page", || web.count("https://a.test/p19") > 0).await;
        let took = started.elapsed();
        assert!(took < Duration::from_secs(20), "{took:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn robots_txt_that_was_put_off_is_asked_for_again() {
    let robots = "https://a.test/robots.txt";
    let refused = Reply {
        headers: vec![("Retry-After".into(), "30".into())],
        ..status(429)
    };
    for limited in [reply("resting"), refused] {
        let web = Web::new([("https://a.test/", page(&["/no"])), (robots, limited)]);
        let crawler = crawler(&web);
        let job = crawler.start(request("https://a.test/")).await.unwrap();
        until("the refusal", || web.count(robots) > 0).await;
        let rules = reply("User-agent: *\nDisallow: /no");
        web.pages.lock().unwrap().insert(robots.into(), rules);
        while !crawler.job(&job.id).await.unwrap().status.is_terminal() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(crawler.job(&job.id).await.unwrap().completed, 1);
        assert_eq!(web.count("https://a.test/no"), 0);
    }
}

#[tokio::test(start_paused = true)]
async fn one_429_does_not_slow_down_the_whole_crawl() {
    let paths: Vec<String> = (0..60).map(|i| format!("/p{i}")).collect();
    let links: Vec<&str> = paths.iter().map(String::as_str).collect();
    let web = Web::new([("https://a.test/", page(&links))]);
    for path in &paths {
        let page = delayed(1, page(&[]));
        web.pages
            .lock()
            .unwrap()
            .insert(format!("https://a.test{path}"), page);
    }
    let limited = "https://a.test/p0";
    let refused = Reply {
        headers: vec![("Retry-After".into(), "1".into())],
        ..status(429)
    };
    web.pages.lock().unwrap().insert(limited.into(), refused);
    let crawler = crawler(&web);
    let job = crawler.start(request("https://a.test/")).await.unwrap();
    until("the refusal", || web.count(limited) > 0).await;
    web.pages.lock().unwrap().insert(limited.into(), page(&[]));
    until("a slow start", || web.fetched().len() > 12).await;
    web.peak.store(0, Ordering::SeqCst);
    while !crawler.job(&job.id).await.unwrap().status.is_terminal() {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(crawler.job(&job.id).await.unwrap().completed, 61);
    assert_eq!(web.peak.load(Ordering::SeqCst), 4, "back at full speed");
}

// --- sitemaps ---------------------------------------------------------------

fn index(files: &[String]) -> Reply {
    let locs: String = files.iter().map(|f| format!("<loc>{f}</loc>")).collect();
    reply(format!("<sitemapindex>{locs}"))
}

async fn mapped(web: &Arc<Web>) -> MapResponse {
    crawler(web)
        .map(MapRequest::new(url("https://a.test/")))
        .await
        .unwrap()
}

#[tokio::test]
async fn sitemaps_beyond_fifty_are_read_and_missing_ones_reported() {
    let site = |files: usize| {
        let web = Web::new([("https://a.test/", page(&[]))]);
        let names: Vec<_> = (0..files)
            .map(|i| format!("https://a.test/s{i}.xml"))
            .collect();
        let mut pages = web.pages.lock().unwrap();
        pages.insert("https://a.test/sitemap.xml".into(), index(&names));
        for (i, name) in names.iter().enumerate() {
            pages.insert(name.clone(), urlset(&[&format!("https://a.test/p{i}")]));
        }
        drop(pages);
        web
    };
    let all = mapped(&site(60)).await;
    assert_eq!((all.links.len(), all.truncated), (61, false));
    let some = mapped(&site(520)).await;
    assert_eq!(
        some.links.len(),
        500,
        "499 files after the index, and the page"
    );
    assert!(some.truncated);

    let broken = site(3);
    let name = "https://a.test/s1.xml".to_owned();
    broken
        .pages
        .lock()
        .unwrap()
        .insert(name.clone(), status(503));
    assert!(mapped(&broken).await.truncated);
    broken.pages.lock().unwrap().insert(name, status(404));
    assert!(
        !mapped(&broken).await.truncated,
        "404: there is nothing to miss"
    );
    // Whether there is one is not known.
    for limited in [status(429), reply("resting")] {
        let web = Web::new([
            ("https://a.test/", page(&[])),
            ("https://a.test/sitemap.xml", limited),
        ]);
        assert!(mapped(&web).await.truncated);
    }
    let resting = ["", "robots.txt", "sitemap.xml"].map(|file| format!("https://a.test/{file}"));
    let web = Web::new([]);
    let pages = resting.map(|url| (url, reply("resting")));
    web.pages.lock().unwrap().extend(pages);
    let mut req = MapRequest::new(url("https://a.test/"));
    req.sitemap_only = true;
    let error = crawler(&web).map(req).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::RateLimited);
}

#[tokio::test]
async fn large_sitemaps_are_read_in_full_but_only_two_at_a_time() {
    const TAKES: Duration = Duration::from_millis(200);
    let web = Web::new([("https://a.test/", page(&[]))]);
    let names: Vec<_> = (0..4).map(|i| format!("https://a.test/s{i}.xml")).collect();
    {
        let mut pages = web.pages.lock().unwrap();
        pages.insert("https://a.test/sitemap.xml".into(), index(&names));
        for (i, name) in names.iter().enumerate() {
            let padding = " ".repeat(5 << 20);
            let body = format!("<urlset>{padding}<loc>https://a.test/p{i}</loc></urlset>");
            let sitemap = Reply {
                delay: TAKES,
                ..reply(body)
            };
            pages.insert(name.clone(), sitemap);
        }
    }
    let all = mapped(&web).await;
    assert_eq!((all.links.len(), all.truncated), (5, false));

    let log = web.log.lock().unwrap();
    let large = log.iter().filter(|(r, _)| r.max_bytes > 5 << 20);
    let starts: Vec<_> = large
        .filter(|(r, _)| r.url.path().starts_with("/s"))
        .map(|(_, at)| *at)
        .collect();
    assert_eq!(starts.len(), 4);
    for first in &starts {
        let during = starts.iter().filter(|at| *at >= first);
        assert!(during.filter(|at| **at - *first < TAKES).count() <= 2);
    }
}

#[tokio::test]
async fn other_usual_sitemaps_are_tried_when_the_first_is_missing() {
    let web = Web::new([
        ("https://a.test/", page(&[])),
        (
            "https://a.test/wp-sitemap.xml",
            urlset(&["https://a.test/x"]),
        ),
    ]);
    let found = mapped(&web).await;
    assert_eq!((found.links.len(), found.truncated), (2, false));
    let web = Web::new([
        ("https://a.test/", page(&[])),
        ("https://a.test/sitemap.xml", urlset(&["https://a.test/x"])),
    ]);
    mapped(&web).await;
    assert_eq!(web.count("https://a.test/wp-sitemap.xml"), 0);
}

#[tokio::test]
async fn map_can_leave_out_queries() {
    let web = Web::new([("https://a.test/", page(&["/a?x=1", "/b"]))]);
    let mut req = MapRequest::new(url("https://a.test/"));
    req.ignore_query = true;
    let found = crawler(&web).map(req).await.unwrap();
    let urls: Vec<_> = found.links.iter().map(|l| l.url.as_str()).collect();
    assert_eq!(urls, ["https://a.test/", "https://a.test/b"]);
}

// --- incremental crawls -----------------------------------------------------

fn tagged(etag: &str, reply: Reply) -> Reply {
    Reply {
        headers: vec![("ETag".into(), etag.into())],
        ..reply
    }
}

fn set(web: &Web, url: &str, reply: Reply) {
    web.pages.lock().unwrap().insert(url.into(), reply);
}

/// Crawl incrementally and return the changes as `(path, change)`.
async fn recrawl(
    crawler: &DefaultCrawler,
    change: impl FnOnce(&mut CrawlRequest),
) -> (CrawlChanges, Vec<(String, PageChange)>) {
    let mut req = request("https://a.test/");
    req.incremental = true;
    change(&mut req);
    let (job, _) = crawl(crawler, req).await;
    let mut all = crawler.changes(&job.id, None, 2).await.unwrap();
    while let Some(cursor) = all.next_cursor.take() {
        let more = crawler.changes(&job.id, Some(&cursor), 2).await.unwrap();
        all.pages.extend(more.pages);
        all.next_cursor = more.next_cursor;
    }
    let path = |p: &ChangedPage| (url(&p.url).path().to_owned(), p.change);
    let pages = all.pages.iter().map(path).collect();
    (all, pages)
}

fn news() -> Arc<Web> {
    Web::new([
        (
            "https://a.test/",
            tagged("home", page(&["/same", "/new-text", "/gone", "/moved"])),
        ),
        ("https://a.test/same", tagged("same", page(&["/deep"]))),
        ("https://a.test/deep", page(&[])),
        ("https://a.test/new-text", tagged("1", reply("before"))),
        ("https://a.test/gone", page(&[])),
        ("https://a.test/moved", page(&[])),
    ])
}

#[tokio::test]
async fn an_incremental_crawl_reports_what_changed() {
    use PageChange::{Changed, New, Removed, Same};
    let web = news();
    let crawler = crawler(&web);
    let (first, pages) = recrawl(&crawler, |_| ()).await;
    assert_eq!((first.previous, first.new), (None, 6));
    assert!(pages.iter().all(|(_, change)| *change == New));

    // The front page keeps its links, so `/gone` and `/moved` are asked for again.
    set(&web, "https://a.test/new-text", tagged("2", reply("after")));
    web.pages.lock().unwrap().remove("https://a.test/gone");
    let moved = Reply {
        final_url: Some("https://a.test/deep".into()),
        ..page(&[])
    };
    set(&web, "https://a.test/moved", moved);
    set(&web, "https://a.test/deep", page(&["/added"]));
    set(&web, "https://a.test/added", page(&[]));
    web.log.lock().unwrap().clear();
    let (second, pages) = recrawl(&crawler, |_| ()).await;
    assert_eq!(
        pages,
        [
            ("/", Same),
            ("/added", New),
            ("/deep", Changed),
            ("/gone", Removed),
            ("/moved", Removed),
            ("/new-text", Changed),
            ("/same", Same),
        ]
        .map(|(path, change)| (path.to_owned(), change))
    );
    assert_eq!(
        (
            second.new,
            second.same,
            second.changed,
            second.removed,
            second.unchecked
        ),
        (1, 2, 2, 2, 0)
    );
    assert!(second.previous.is_some());
    let conditional = |path: &str| {
        let log = web.log.lock().unwrap();
        let asked = log.iter().find(|(r, _)| r.url.path() == path).unwrap();
        asked.0.headers.get("if-none-match").map(str::to_owned)
    };
    assert_eq!(conditional("/same").as_deref(), Some("same"));
    assert_eq!(conditional("/new-text").as_deref(), Some("1"));
    assert_eq!(conditional("/deep"), None, "its server gave no ETag");

    let (third, _) = recrawl(&crawler, |_| ()).await;
    assert_eq!(
        (third.same, third.new + third.changed + third.removed),
        (5, 0)
    );
}

#[tokio::test]
async fn unlinked_pages_are_visited_and_the_limit_leaves_pages_unchecked() {
    let web = news();
    let crawler = crawler(&web);
    recrawl(&crawler, |_| ()).await;
    set(&web, "https://a.test/", tagged("home2", page(&["/same"])));
    web.pages.lock().unwrap().remove("https://a.test/gone");
    let (all, pages) = recrawl(&crawler, |_| ()).await;
    assert_eq!(
        (all.same, all.changed, all.removed, all.unchecked),
        (4, 1, 1, 0)
    );
    assert!(pages.contains(&("/gone".into(), PageChange::Removed)));

    let (cut, _) = recrawl(&crawler, |r| r.limit = 2).await;
    assert_eq!((cut.same, cut.removed, cut.unchecked), (2, 0, 3));
}

#[tokio::test]
async fn an_unmodified_page_keeps_its_content_and_failures_are_no_removals() {
    let web = news();
    let crawler = crawler(&web);
    recrawl(&crawler, |_| ()).await;
    set(&web, "https://a.test/gone", status(500));
    let mut req = request("https://a.test/");
    req.incremental = true;
    let (job, items) = crawl(&crawler, req).await;
    let page = items["https://a.test/new-text"].result.as_ref().unwrap();
    assert_eq!(
        (page.status, page.page.markdown.as_deref()),
        (200, Some("before"))
    );
    let changes = crawler.changes(&job.id, None, 100).await.unwrap();
    assert_eq!((changes.removed, changes.unchecked), (0, 1));
}

#[tokio::test]
async fn only_comparable_crawls_are_compared() {
    let web = news();
    let crawler = crawler(&web);
    recrawl(&crawler, |_| ()).await;
    let (other, _) = recrawl(&crawler, |r| r.scrape.extract.only_main_content = false).await;
    assert_eq!(other.previous, None);

    // With an account of its own, nothing of the public crawl may come back.
    let cookie = |r: &mut CrawlRequest| r.scrape.headers.push("Cookie", "id=1");
    recrawl(&crawler, cookie).await;
    web.log.lock().unwrap().clear();
    let (own, _) = recrawl(&crawler, cookie).await;
    assert!(own.previous.is_some() && own.same == 6);
    let log = web.log.lock().unwrap().clone();
    assert!(
        log.iter()
            .all(|(r, _)| r.headers.get("if-none-match").is_none())
    );

    let (job, _) = crawl(&crawler, request("https://a.test/")).await;
    let error = crawler.changes(&job.id, None, 10).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    let missing = crawler.changes("crawl_none", None, 10).await.unwrap_err();
    assert_eq!(missing.code, ErrorCode::NotFound);
}

#[tokio::test]
async fn sitemap_dates_only_set_the_order() {
    let entry = |path: &str, day: &str| format!("<loc>https://a.test{path}</loc>{day}");
    let web = Web::new([
        ("https://a.test/", page(&[])),
        ("https://a.test/a", page(&[])),
        ("https://a.test/b", page(&[])),
    ]);
    let map = [
        entry("/a", ""),
        entry("/b", "<lastmod>2999-01-01</lastmod>"),
    ]
    .concat();
    set(&web, "https://a.test/sitemap.xml", reply(map));
    let crawler = crawler(&web);
    let listed = |r: &mut CrawlRequest| r.ignore_sitemap = false;
    recrawl(&crawler, listed).await;
    let (cut, pages) = recrawl(&crawler, |r| {
        listed(r);
        r.limit = 2;
    })
    .await;
    assert_eq!(pages[1].0, "/b", "said to be newer, so it goes first");
    assert_eq!(cut.unchecked, 1);
    let (all, _) = recrawl(&crawler, listed).await;
    assert_eq!(all.same, 2, "the crawl before had two pages");
    assert_eq!(all.new, 1);
}

#[tokio::test]
async fn the_crawl_compared_with_is_not_evicted() {
    let dir = tempfile::tempdir().unwrap();
    let web = news();
    let crawler = builder(&web)
        .data_dir(dir.path())
        .resume(false)
        .build()
        .unwrap();
    let mut req = request("https://a.test/");
    req.incremental = true;
    let (first, _) = crawl(&crawler, req.clone()).await;
    set(&web, "https://a.test/deep", delayed(1, page(&[])));
    let second = crawler.start(req).await.unwrap();
    let store = open_store(&dir);
    store.evict(Some(Duration::ZERO), None).await.unwrap();
    assert!(store.job(&first.id).await.is_ok(), "still needed");
    assert_eq!(
        finished(&crawler, &second.id).await.status,
        CrawlJobStatus::Completed
    );
    assert_eq!(crawler.changes(&second.id, None, 9).await.unwrap().same, 6);
    store.evict(Some(Duration::ZERO), None).await.unwrap();
    assert!(store.job(&first.id).await.is_err());
    let left: i64 = open_db(&dir)
        .query_row("SELECT COUNT(*) FROM crawl_stamps", [], |r| r.get(0))
        .unwrap();
    assert_eq!(left, 0);
}

// --- elements and contacts --------------------------------------------------

#[tokio::test]
async fn images_attributes_and_contacts_come_from_the_whole_page() {
    let body = r##"<main><h1 data-id="7">Hi</h1><img src="/a.png"><img src="/a.png">
        <img src="data:image/png;base64,x"></main>
        <footer><a href="mailto:Info@a.test">Mail</a> <a href="tel:+49301234567">Tel</a>
        info2 (at) a.test <a href="/impressum">Impressum</a>
        <a href="https://www.linkedin.com/company/acme">in</a></footer>"##;
    let web = Web::new([("https://a.test/", reply(body))]);
    let crawler = crawler(&web);
    let mut req = ScrapeRequest::new(url("https://a.test/"));
    let plain = crawler.scrape(req.clone()).await.unwrap().page;
    assert!(plain.contacts.is_none() && plain.images.is_empty());

    req.options.images = true;
    req.options.contacts = true;
    req.options.attributes = vec![AttributeQuery {
        selector: "h1".into(),
        attribute: "Data-Id".into(),
    }];
    let page = crawler.scrape(req.clone()).await.unwrap().page;
    assert_eq!(page.images, ["https://a.test/a.png"]);
    assert_eq!(page.attributes[0].values, ["7"]);
    let contacts = page.contacts.unwrap();
    assert_eq!(contacts.emails, ["info@a.test", "info2@a.test"]);
    assert_eq!(contacts.phones, ["+49301234567"]);
    assert_eq!(
        contacts.imprint_url.as_deref(),
        Some("https://a.test/impressum")
    );
    assert_eq!(contacts.socials[0].network, "linkedin");

    req.options.attributes[0].selector = "h1[".into();
    let before = web.fetched().len();
    let error = crawler.scrape(req).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    assert_eq!(web.fetched().len(), before, "refused before any request");
}

// --- signals and technology -------------------------------------------------

fn acme() -> Vec<Signal> {
    vec![Signal {
        name: "Acme".into(),
        look_for: vec!["acme".into()],
    }]
}

fn words(more: &str) -> Reply {
    reply(format!("{more} {}", "we fix taps and pipes ".repeat(10)))
}

#[tokio::test]
async fn a_signal_is_found_on_a_likely_page_and_the_search_stops_there() {
    let home = r#"<a href="/way">Way</a> <a href="/partners">Partners</a> <a href="/privacy">Privacy</a> <a href="/zoo">Zoo</a>"#;
    let web = Web::new([
        ("https://a.test/", words(home)),
        // Not asked again at once.
        ("https://a.test/way", status(429)),
        (
            "https://a.test/partners",
            words(r#"<img src="/Acme_Logo.png">"#),
        ),
        ("https://a.test/privacy", words("")),
    ]);
    let mut req = ScrapeRequest::new(url("https://a.test/"));
    req.options.signals = acme();
    let page = crawler(&web).scrape(req).await.unwrap().page;
    let answer = &page.signals[0];
    assert_eq!((answer.answer, answer.pages), (Answer::Yes, 3));
    assert_eq!(answer.url.as_deref(), Some("https://a.test/partners"));
    assert_eq!(
        answer.snippet.as_deref(),
        Some(r#"<img src="/Acme_Logo.png">"#)
    );
    assert_eq!(web.count("https://a.test/way"), 1, "three at a time");
    assert_eq!(web.count("https://a.test/zoo"), 0);
}

#[tokio::test]
async fn a_list_has_an_answer_for_every_site_and_trouble_is_never_a_no() {
    let portal = r#"<a href="/portal">Portal</a>"#;
    let wall = Reply {
        challenge: ChallengeKind::CloudflareTurnstile,
        ..words("")
    };
    let web = Web::new([
        ("https://no.test/", words("")),
        ("https://gone.test/", words(portal)),
        ("https://thin.test/", reply("<img src='/1.png'>")),
        ("https://wall.test/", wall.clone()),
        ("https://down.test/", status(503)),
        ("https://part.test/", words(portal)),
        ("https://part.test/portal", wall),
        ("https://yes.test/", words("Acme")),
        (
            "https://menu.test/",
            words("<script src='/menu.js'></script>"),
        ),
        (
            "https://about.test/",
            words("<meta name='description' content='Pipes by Acme'>"),
        ),
    ]);
    let crawler = crawler(&web);
    let hosts = [
        "no", "gone", "thin", "wall", "down", "part", "yes", "menu", "about",
    ];
    let urls: Vec<Url> = hosts
        .iter()
        .map(|h| url(&format!("https://{h}.test/")))
        .collect();
    let mut req = CrawlRequest::new(urls[0].clone());
    req.urls = urls;
    req.scrape.signals = acme();
    let id = crawler.start(req).await.unwrap().id;
    finished(&crawler, &id).await;
    let items = crawler.pages(&id, None, 50).await.unwrap().items;
    let answers: BTreeMap<String, Answer> = items
        .iter()
        .map(|i| {
            (
                i.url.clone(),
                i.result.as_ref().unwrap().page.signals[0].answer,
            )
        })
        .collect();
    let answer = |host: &str| answers[&format!("https://{host}.test/")];
    for host in ["thin", "wall", "down", "part", "menu"] {
        assert_eq!(answer(host), Answer::Unclear, "{host}");
    }
    for host in ["no", "gone"] {
        assert_eq!(answer(host), Answer::No, "{host}");
    }
    for host in ["yes", "about"] {
        assert_eq!(answer(host), Answer::Yes, "{host}");
    }
}

#[tokio::test]
async fn a_dead_link_to_a_living_site_asks_its_front_page() {
    let web = Web::new([
        ("https://a.test/kontakt?id=1", status(404)),
        ("https://a.test/", words("Acme")),
    ]);
    let mut req = ScrapeRequest::new(url("https://a.test/kontakt?id=1"));
    req.options.signals = acme();
    let page = crawler(&web).scrape(req).await.unwrap().page;
    assert_eq!(page.signals[0].answer, Answer::Yes);
    assert_eq!(page.signals[0].url.as_deref(), Some("https://a.test/"));
}

#[tokio::test]
async fn technology_comes_with_a_scrape_that_asks_for_it() {
    let body = r#"<meta name="generator" content="WordPress 6.4.2">"#;
    let web = Web::new([("https://a.test/", reply(body))]);
    let mut req = ScrapeRequest::new(url("https://a.test/"));
    req.options.tech = true;
    let page = crawler(&web).scrape(req).await.unwrap().page;
    let cms = page.tech.iter().find(|t| t.name == "WordPress").unwrap();
    assert_eq!(cms.version.as_deref(), Some("6.4.2"));
}

#[tokio::test]
async fn extractions_are_bounded_separately_from_page_slots() {
    struct SlowExtractor {
        active: AtomicUsize,
        peak: AtomicUsize,
    }
    impl Extractor for SlowExtractor {
        fn extract(&self, req: &ExtractRequest) -> SondeResult<ExtractedPage> {
            let cur = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(cur, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(60));
            self.active.fetch_sub(1, Ordering::SeqCst);
            Ok(ExtractedPage {
                url: req.url.to_string(),
                ..ExtractedPage::default()
            })
        }
        fn parse_sitemap(&self, _: &[u8]) -> SondeResult<Vec<SitemapEntry>> {
            Ok(Vec::new())
        }
    }

    let web = Web::new([("https://a.test/", reply("<html><body>hi</body></html>"))]);
    let ext = Arc::new(SlowExtractor {
        active: AtomicUsize::new(0),
        peak: AtomicUsize::new(0),
    });
    let crawler = Arc::new(
        DefaultCrawler::builder(web.clone(), ext.clone())
            .build()
            .unwrap(),
    );
    let tasks: Vec<_> = (0..32)
        .map(|_| {
            let c = crawler.clone();
            tokio::spawn(async move { c.scrape(ScrapeRequest::new(url("https://a.test/"))).await })
        })
        .collect();
    for task in tasks {
        task.await.unwrap().unwrap();
    }
    assert!(
        ext.peak.load(Ordering::SeqCst) <= crate::MAX_CONCURRENT_EXTRACTS,
        "peak concurrent extractions {} exceeded cap {}",
        ext.peak.load(Ordering::SeqCst),
        crate::MAX_CONCURRENT_EXTRACTS
    );
}
