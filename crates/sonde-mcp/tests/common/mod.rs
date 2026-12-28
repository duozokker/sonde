//! Shared by the integration tests; each binary uses a part of it.
#![allow(dead_code)]

use serde_json::{Value, json};
use sonde_mcp::{Connection, McpServer, Transport, parse_message};
use sonde_proto::{mock::MockRuntime, *};
use std::{collections::HashMap, sync::Arc};
use tempfile::TempDir;
use tokio::sync::Notify;

pub struct Fixture {
    pub server: McpServer,
    pub runtime: MockRuntime,
    pub dir: TempDir,
}

pub fn fixture() -> Fixture {
    fixture_with(|_| {})
}

pub fn fixture_with(change: impl FnOnce(&mut SondeConfig)) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let mut config = SondeConfig {
        data_dir: dir.path().to_owned(),
        ..SondeConfig::default()
    };
    change(&mut config);
    let runtime = MockRuntime::new(config);
    Fixture {
        server: McpServer::new(Arc::new(runtime.clone())),
        runtime,
        dir,
    }
}

/// A `2026-07-28` request from the named client.
pub fn modern(client: &str, method: &str, mut params: Value) -> Value {
    params["_meta"] = json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": { "name": client, "version": "1" },
        "io.modelcontextprotocol/clientCapabilities": {},
    });
    json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params })
}

pub fn legacy(method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params })
}

impl Fixture {
    pub async fn send(&self, conn: &Connection, msg: Value) -> Value {
        let msg = parse_message(msg.to_string().as_bytes()).unwrap();
        self.server.handle(conn, msg).await.unwrap()
    }
    /// One stateless request.
    pub async fn ask(&self, client: &str, method: &str, params: Value) -> Value {
        self.send(
            &Connection::new(Transport::Stdio),
            modern(client, method, params),
        )
        .await
    }
    pub async fn tool_as(&self, client: &str, name: &str, args: Value) -> Value {
        let got = self
            .ask(
                client,
                "tools/call",
                json!({ "name": name, "arguments": args }),
            )
            .await;
        assert!(got["result"].is_object(), "{got}");
        got["result"].clone()
    }
    /// Call a compact tool.
    pub async fn tool(&self, name: &str, args: Value) -> Value {
        self.tool_as("claude-code", name, args).await
    }
    /// Run a program and return its value.
    pub async fn js(&self, code: &str) -> Value {
        let got = self.tool("sonde_execute", json!({ "code": code })).await;
        assert_eq!(got["isError"], false, "{got}");
        got["structuredContent"]["result"].clone()
    }
}

pub fn text(result: &Value) -> &str {
    result["content"][0]["text"].as_str().unwrap()
}

pub fn names(response: &Value) -> Vec<&str> {
    let tools = response["result"]["tools"].as_array().unwrap();
    tools.iter().map(|t| t["name"].as_str().unwrap()).collect()
}

/// How [`FakeCrawler`] answers a scrape.
#[derive(Clone, Copy)]
pub enum Scripted {
    /// Never.
    Hang,
    Status(u16),
    /// Status 200, but a bot wall.
    Blocked,
}

/// The mock crawler with some answers replaced.
pub struct FakeCrawler {
    inner: Arc<dyn Crawler>,
    /// By URL path.
    pub scripted: HashMap<&'static str, Scripted>,
    /// Jobs never end on their own.
    pub endless: bool,
    /// So many results per job, handed out one at a time whatever the limit.
    pub single_items: Option<usize>,
    /// A hanging scrape began.
    pub started: Arc<Notify>,
    /// A hanging scrape was dropped.
    pub stopped: Arc<Notify>,
}

impl FakeCrawler {
    pub fn new(runtime: &MockRuntime) -> Self {
        Self {
            inner: runtime.crawler(),
            scripted: HashMap::new(),
            endless: false,
            single_items: None,
            started: Arc::default(),
            stopped: Arc::default(),
        }
    }
}

struct NotifyOnDrop(Arc<Notify>);
impl Drop for NotifyOnDrop {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

#[async_trait]
impl Crawler for FakeCrawler {
    async fn scrape(&self, req: ScrapeRequest) -> SondeResult<ScrapeResponse> {
        let scripted = self.scripted.get(req.url.path()).copied();
        let mut got = self.inner.scrape(req).await?;
        match scripted {
            None => {}
            Some(Scripted::Hang) => {
                let _guard = NotifyOnDrop(self.stopped.clone());
                self.started.notify_one();
                std::future::pending::<()>().await;
            }
            Some(Scripted::Status(status)) => got.status = status,
            Some(Scripted::Blocked) => got.challenge.kind = ChallengeKind::DataDome,
        }
        Ok(got)
    }
    async fn start(&self, req: CrawlRequest) -> SondeResult<CrawlJob> {
        self.inner.start(req).await
    }
    async fn job(&self, id: &str) -> SondeResult<CrawlJob> {
        let mut job = self.inner.job(id).await?;
        if self.endless {
            job.status = CrawlJobStatus::Running;
            job.total = 9;
        }
        Ok(job)
    }
    async fn list(&self, limit: usize) -> SondeResult<Vec<CrawlJob>> {
        self.inner.list(limit).await
    }
    async fn pages(&self, id: &str, cursor: Option<&str>, limit: usize) -> SondeResult<CrawlPage> {
        let Some(count) = self.single_items else {
            return self.inner.pages(id, cursor, limit).await;
        };
        let at: usize = cursor.map_or(0, |c| c.parse().unwrap());
        let mut page = self.inner.pages(id, None, 1).await?;
        page.items.truncate(count.saturating_sub(at));
        for item in &mut page.items {
            item.result.as_mut().unwrap().page.final_url = format!("https://example.com/{at}");
        }
        page.next_cursor = (at + 1 < count).then(|| (at + 1).to_string());
        Ok(page)
    }
    async fn cancel(&self, id: &str) -> SondeResult<CrawlJob> {
        let mut job = self.inner.job(id).await?;
        job.status = CrawlJobStatus::Cancelled;
        Ok(job)
    }
    fn subscribe(&self) -> tokio::sync::broadcast::Receiver<CrawlJob> {
        self.inner.subscribe()
    }
    async fn map(&self, req: MapRequest) -> SondeResult<MapResponse> {
        self.inner.map(req).await
    }
}

struct WithCrawler(MockRuntime, Arc<FakeCrawler>);

impl SondeRuntime for WithCrawler {
    fn config(&self) -> &SondeConfig {
        self.0.config()
    }
    fn egress(&self) -> Arc<dyn EgressGuard> {
        self.0.egress()
    }
    fn fetcher(&self) -> Arc<dyn Fetcher> {
        self.0.fetcher()
    }
    fn extractor(&self) -> Arc<dyn Extractor> {
        self.0.extractor()
    }
    fn crawler(&self) -> Arc<dyn Crawler> {
        self.1.clone()
    }
    fn search(&self) -> Arc<dyn SearchEngine> {
        self.0.search()
    }
    fn browser(&self) -> Arc<dyn BrowserPool> {
        self.0.browser()
    }
    fn takeover(&self) -> Arc<dyn TakeoverController> {
        self.0.takeover()
    }
}

/// A fixture whose crawler was changed by `change`.
pub fn fixture_with_crawler(change: impl FnOnce(&mut FakeCrawler)) -> (Fixture, Arc<FakeCrawler>) {
    let mut f = fixture();
    let mut crawler = FakeCrawler::new(&f.runtime);
    change(&mut crawler);
    let crawler = Arc::new(crawler);
    f.server = McpServer::new(Arc::new(WithCrawler(f.runtime.clone(), crawler.clone())));
    (f, crawler)
}
