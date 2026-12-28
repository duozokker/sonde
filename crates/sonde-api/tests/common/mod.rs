//! `MockRuntime`, with CDP leases redirected to a real fake DevTools socket.

#![allow(dead_code)]

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{HeaderMap, Method, Request, StatusCode, header},
};
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use sonde_api::{ApiState, build_router, serve_with_shutdown};
use sonde_proto::{mock::MockRuntime, *};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{broadcast, mpsc},
    time::timeout,
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, accept_async, connect_async,
    tungstenite::{Error, Message, client::IntoClientRequest},
};
use tower::ServiceExt;

pub const TOKEN: &str = "test-token-0123456789";

pub struct TestRuntime {
    pub mock: MockRuntime,
    cdp_url: Option<String>,
    script: Option<Arc<Script>>,
}

/// Fixed search results and crawl items; everything else is the mock's.
pub struct Script {
    pub inner: Arc<dyn Crawler>,
    pub urls: Vec<(&'static str, Option<&'static str>)>,
    pub items: Vec<CrawlItem>,
    /// What `list` returns.
    pub jobs: Vec<CrawlJob>,
    /// Items per page, whatever the caller asks for.
    pub page_size: usize,
    /// How long a scrape of a path that starts with `/slow` takes.
    pub delay: Duration,
}

#[async_trait]
impl SearchEngine for Script {
    fn name(&self) -> &str {
        "script"
    }
    async fn search(&self, req: &SearchRequest) -> SondeResult<SearchResponse> {
        let hits = self.urls.iter().map(|(url, date)| SearchHit {
            url: (*url).into(),
            published_date: date.map(Into::into),
            ..SearchHit::default()
        });
        Ok(SearchResponse {
            query: req.query.clone(),
            results: hits.take(req.max_results).collect(),
            ..SearchResponse::default()
        })
    }
}

#[async_trait]
impl Crawler for Script {
    async fn scrape(&self, req: ScrapeRequest) -> SondeResult<ScrapeResponse> {
        if req.url.path().starts_with("/slow") {
            tokio::time::sleep(self.delay).await;
        }
        self.inner.scrape(req).await
    }
    async fn start(&self, req: CrawlRequest) -> SondeResult<CrawlJob> {
        self.inner.start(req).await
    }
    async fn job(&self, id: &str) -> SondeResult<CrawlJob> {
        let failed = self.items.iter().filter(|i| i.error.is_some()).count();
        Ok(CrawlJob {
            id: id.into(),
            status: CrawlJobStatus::Completed,
            url: "https://example.com/".into(),
            total: self.items.len(),
            completed: self.items.len() - failed,
            failed,
            created_at: Utc::now(),
            finished_at: None,
            error: None,
        })
    }
    async fn list(&self, limit: usize) -> SondeResult<Vec<CrawlJob>> {
        Ok(self.jobs.iter().take(limit).cloned().collect())
    }
    async fn changes(&self, _: &str, cursor: Option<&str>, _: usize) -> SondeResult<CrawlChanges> {
        Ok(CrawlChanges {
            previous: Some("crawl_before".into()),
            changed: 1,
            next_cursor: cursor.map(Into::into),
            ..CrawlChanges::default()
        })
    }
    async fn pages(&self, _: &str, cursor: Option<&str>, limit: usize) -> SondeResult<CrawlPage> {
        let from: usize = cursor.map_or(0, |c| c.parse().expect("cursor"));
        let end = self.items.len().min(from + limit.min(self.page_size));
        Ok(CrawlPage {
            items: self.items[from..end].to_vec(),
            next_cursor: (end < self.items.len()).then(|| end.to_string()),
        })
    }
    async fn cancel(&self, id: &str) -> SondeResult<CrawlJob> {
        self.inner.cancel(id).await
    }
    fn subscribe(&self) -> broadcast::Receiver<CrawlJob> {
        self.inner.subscribe()
    }
    async fn map(&self, req: MapRequest) -> SondeResult<MapResponse> {
        self.inner.map(req).await
    }
}

impl SondeRuntime for TestRuntime {
    fn config(&self) -> &SondeConfig {
        self.mock.config()
    }
    fn egress(&self) -> Arc<dyn EgressGuard> {
        self.mock.egress()
    }
    fn fetcher(&self) -> Arc<dyn Fetcher> {
        self.mock.fetcher()
    }
    fn extractor(&self) -> Arc<dyn Extractor> {
        self.mock.extractor()
    }
    fn crawler(&self) -> Arc<dyn Crawler> {
        match &self.script {
            Some(script) => script.clone(),
            None => self.mock.crawler(),
        }
    }
    fn search(&self) -> Arc<dyn SearchEngine> {
        match &self.script {
            Some(script) => script.clone(),
            None => self.mock.search(),
        }
    }
    fn browser(&self) -> Arc<dyn BrowserPool> {
        Arc::new(Pool {
            inner: self.mock.browser(),
            cdp_url: self.cdp_url.clone(),
        })
    }
    fn takeover(&self) -> Arc<dyn TakeoverController> {
        self.mock.takeover()
    }
}

struct Pool {
    inner: Arc<dyn BrowserPool>,
    cdp_url: Option<String>,
}

#[async_trait]
impl BrowserPool for Pool {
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
        let mut lease = self.inner.acquire_cdp(id).await?;
        if let Some(url) = &self.cdp_url {
            lease.upstream_ws_url = url.as_str().into();
        }
        Ok(lease)
    }
    async fn render(&self, req: RenderRequest) -> SondeResult<FetchResponse> {
        self.inner.render(req).await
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

pub fn config(token: Option<&str>) -> SondeConfig {
    SondeConfig {
        api_token: token.map(Secret::from),
        ..SondeConfig::default()
    }
}

pub fn runtime(config: SondeConfig, cdp_url: Option<String>) -> Arc<TestRuntime> {
    Arc::new(TestRuntime {
        mock: MockRuntime::new(config),
        cdp_url,
        script: None,
    })
}

/// An authenticated app whose search and crawler follow a script.
pub fn scripted(edit: impl FnOnce(&mut Script)) -> Router {
    let mock = MockRuntime::new(config(Some(TOKEN)));
    let mut script = Script {
        inner: mock.crawler(),
        urls: Vec::new(),
        items: Vec::new(),
        jobs: Vec::new(),
        page_size: usize::MAX,
        delay: Duration::ZERO,
    };
    edit(&mut script);
    build_router(ApiState::new(Arc::new(TestRuntime {
        mock,
        cdp_url: None,
        script: Some(Arc::new(script)),
    })))
}

/// An authenticated app plus the runtime behind it.
pub fn app() -> (Router, Arc<TestRuntime>) {
    let rt = runtime(config(Some(TOKEN)), None);
    (build_router(ApiState::new(rt.clone())), rt)
}

pub struct Reply {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub text: String,
}

impl Reply {
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.text).unwrap_or_else(|e| panic!("{e}: {}", self.text))
    }
}

pub async fn send(app: &Router, request: Request<Body>) -> Reply {
    let response = app.clone().oneshot(request).await.expect("infallible");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), 1 << 22).await.expect("body");
    Reply {
        status,
        headers,
        text: String::from_utf8_lossy(&bytes).into_owned(),
    }
}

pub fn request(method: Method, path: &str, body: Option<Value>) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"));
    let body = match body {
        Some(v) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(v.to_string())
        }
        None => Body::empty(),
    };
    builder.body(body).expect("request")
}

/// Without the API token.
pub fn anonymous(method: Method, path: &str, body: Option<Value>) -> Request<Body> {
    let mut req = request(method, path, body);
    req.headers_mut().remove(header::AUTHORIZATION);
    req
}

pub async fn get(app: &Router, path: &str) -> Reply {
    send(app, request(Method::GET, path, None)).await
}

pub async fn post(app: &Router, path: &str, body: Value) -> Reply {
    send(app, request(Method::POST, path, Some(body))).await
}

pub async fn delete(app: &Router, path: &str) -> Reply {
    send(app, request(Method::DELETE, path, None)).await
}

pub async fn create_session(app: &Router, body: Value) -> String {
    let reply = post(app, "/v1/sessions", body).await;
    assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.text);
    reply.json()["id"].as_str().expect("id").to_owned()
}

pub async fn listen(state: ApiState) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(serve_with_shutdown(listener, state, std::future::pending()));
    addr
}

pub type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub async fn ws(addr: SocketAddr, path: &str, token: Option<&str>) -> Result<Client, Error> {
    open(addr, path, token, None).await
}

/// As a page of `origin` would.
pub async fn ws_from(
    addr: SocketAddr,
    path: &str,
    token: Option<&str>,
    origin: &str,
) -> Result<Client, Error> {
    open(addr, path, token, Some(origin)).await
}

async fn open(
    addr: SocketAddr,
    path: &str,
    token: Option<&str>,
    origin: Option<&str>,
) -> Result<Client, Error> {
    let mut request = format!("ws://{addr}{path}").into_client_request()?;
    if let Some(origin) = origin {
        let origin = origin.parse().expect("header");
        request.headers_mut().insert(header::ORIGIN, origin);
    }
    if let Some(token) = token {
        request.headers_mut().insert(
            header::AUTHORIZATION,
            format!("Bearer {token}").parse().expect("header"),
        );
    }
    connect_async(request).await.map(|(socket, _)| socket)
}

pub async fn next(socket: &mut Client) -> Option<Message> {
    timeout(Duration::from_secs(5), socket.next())
        .await
        .expect("timed out waiting for a message")
        .and_then(Result::ok)
}

pub async fn next_json(socket: &mut Client) -> Value {
    match next(socket).await {
        Some(Message::Text(t)) => serde_json::from_str(t.as_str()).expect("json"),
        other => panic!("expected text, got {other:?}"),
    }
}

/// Read until the peer closes; returns the close code if it sent one.
pub async fn until_closed(socket: &mut Client) -> Option<u16> {
    loop {
        match next(socket).await {
            Some(Message::Close(frame)) => return frame.map(|f| f.code.into()),
            Some(_) => {}
            None => return None,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum CdpEvent {
    Received(String),
    Disconnected,
}

/// A DevTools stand-in: echoes text as `echo:<text>`; `flood` makes it send
/// large messages for as long as the socket accepts them.
pub async fn fake_cdp() -> (String, mpsc::UnboundedReceiver<CdpEvent>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let url = format!(
        "ws://{}/devtools/browser/fake",
        listener.local_addr().expect("addr")
    );
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let tx = tx.clone();
            tokio::spawn(async move {
                let Ok(mut socket) = accept_async(stream).await else {
                    return;
                };
                while let Some(Ok(message)) = socket.next().await {
                    let Message::Text(text) = message else {
                        continue;
                    };
                    let _ = tx.send(CdpEvent::Received(text.to_string()));
                    if text.as_str() == "flood" {
                        let big = Message::text("x".repeat(1 << 20));
                        while socket.send(big.clone()).await.is_ok() {}
                        break;
                    }
                    if socket
                        .send(Message::text(format!("echo:{text}")))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                let _ = tx.send(CdpEvent::Disconnected);
            });
        }
    });
    (url, rx)
}

pub async fn cdp_event(rx: &mut mpsc::UnboundedReceiver<CdpEvent>) -> CdpEvent {
    timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timed out waiting for the fake browser")
        .expect("fake browser gone")
}
