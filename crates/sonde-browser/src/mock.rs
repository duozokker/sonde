//! A Chromium stand-in: answers the commands this crate sends, runs no JavaScript.

use crate::{
    cdp::{CdpEvent, CdpTransport, ChromiumBackend, EventFilter, EventHub, LaunchSpec, crashed},
    lock,
};
use async_trait::async_trait;
use base64::{Engine, prelude::BASE64_STANDARD};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use sonde_proto::{ErrorCode, Sensitive, SondeError, SondeResult};
use std::{
    collections::HashSet,
    net::SocketAddr,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
};
use tokio::{
    net::TcpListener,
    sync::{Notify, mpsc, watch},
};
use tokio_tungstenite::tungstenite::Message;

/// Expression that never finishes, for testing how actions are aborted.
const HANG: &str = "sonde.hang";

/// Launches [`MockCdpTransport`]s and keeps track of them.
#[derive(Default)]
pub struct MockCdpBackend {
    launched: Mutex<Vec<Arc<MockCdpTransport>>>,
    specs: Mutex<Vec<LaunchSpec>>,
    failing: Mutex<bool>,
    alive: Arc<AtomicUsize>,
}

impl MockCdpBackend {
    pub fn new() -> Arc<Self> {
        Arc::default()
    }
    /// Expression for `PageAction::Evaluate` that never finishes.
    pub fn hanging_expression() -> String {
        HANG.to_owned()
    }
    /// Make later launches fail.
    pub fn fail_launches(&self, fail: bool) {
        *lock(&self.failing) = fail;
    }
    /// All browsers so far, oldest first.
    pub fn browsers(&self) -> Vec<Arc<MockCdpTransport>> {
        lock(&self.launched).clone()
    }
    pub fn specs(&self) -> Vec<LaunchSpec> {
        lock(&self.specs).clone()
    }
    /// Browsers that were not shut down.
    pub fn alive(&self) -> usize {
        self.alive.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl ChromiumBackend for MockCdpBackend {
    async fn launch(&self, spec: LaunchSpec) -> SondeResult<Arc<dyn CdpTransport>> {
        if *lock(&self.failing) {
            return Err(SondeError::new(
                ErrorCode::BrowserUnavailable,
                "mock launch failure",
            ));
        }
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let browser = Arc::new(MockCdpTransport {
            hub: EventHub::default(),
            closed: watch::Sender::new(false),
            calls: Mutex::default(),
            called: Notify::new(),
            casting: Mutex::default(),
            pages: Mutex::new(vec!["page-1".into()]),
            next: AtomicU64::new(2),
            addr: listener.local_addr()?,
            alive: self.alive.clone(),
        });
        self.alive.fetch_add(1, Ordering::SeqCst);
        tokio::spawn(devtools(listener, Arc::downgrade(&browser)));
        lock(&self.launched).push(browser.clone());
        lock(&self.specs).push(spec);
        Ok(browser)
    }
}

/// One pretend browser.
pub struct MockCdpTransport {
    hub: EventHub,
    closed: watch::Sender<bool>,
    calls: Mutex<Vec<(String, Value)>>,
    called: Notify,
    /// CDP sessions with a running screencast.
    casting: Mutex<HashSet<String>>,
    pages: Mutex<Vec<String>>,
    next: AtomicU64,
    addr: SocketAddr,
    alive: Arc<AtomicUsize>,
}

impl MockCdpTransport {
    /// Commands received so far, relayed ones excluded.
    pub fn calls(&self) -> Vec<(String, Value)> {
        lock(&self.calls).clone()
    }
    pub fn count(&self, method: &str) -> usize {
        lock(&self.calls).iter().filter(|c| c.0 == method).count()
    }
    /// Wait until `method` was called `times` times in total.
    pub async fn wait_for(&self, method: &str, times: usize) {
        loop {
            let called = self.called.notified();
            tokio::pin!(called);
            called.as_mut().enable();
            if self.count(method) >= times {
                return;
            }
            called.await;
        }
    }
    /// The page paints. Every running screencast reports it.
    pub fn paint(&self, jpeg: &[u8]) {
        for session in lock(&self.casting).iter() {
            self.emit(
                Some(session),
                "Page.screencastFrame",
                json!({"data": BASE64_STANDARD.encode(jpeg), "sessionId": 1,
                       "metadata": {"deviceWidth": 1280, "deviceHeight": 800}}),
            );
        }
    }
    pub fn emit(&self, session: Option<&str>, method: &str, params: Value) {
        self.hub.publish(&CdpEvent {
            session: session.map(str::to_owned),
            method: method.to_owned(),
            params: Arc::new(params),
        });
    }
    /// A page opens a popup. Returns its target id.
    pub fn open_page(&self) -> String {
        let id = format!("page-{}", self.next.fetch_add(1, Ordering::Relaxed));
        lock(&self.pages).push(id.clone());
        self.announce(&id);
        id
    }
    pub fn close_page(&self, id: &str) {
        lock(&self.pages).retain(|p| p != id);
        self.emit(None, "Target.targetDestroyed", json!({ "targetId": id }));
    }
    /// The process dies on its own.
    pub fn crash(&self) {
        if !self.closed.send_replace(true) {
            self.alive.fetch_sub(1, Ordering::SeqCst);
            self.hub.clear();
        }
    }
    fn announce(&self, id: &str) {
        self.emit(
            None,
            "Target.targetCreated",
            json!({"targetInfo": {"targetId": id, "type": "page", "url": "about:blank"}}),
        );
    }

    fn evaluate(&self, expression: &str) -> Value {
        let library =
            |call: &str| expression.starts_with("(globalThis.__sonde") && expression.contains(call);
        if library(")()).snapshot(") {
            return json!({"url": "https://example.com/", "title": "Mock", "text": "# Mock",
                "elements": [{"ref": "e1", "role": "button", "name": "Go", "value": null}]});
        }
        if library(")()).html(") {
            return json!({"url": "https://example.com/", "title": "Mock",
                "html": "<!DOCTYPE html><html><body>Mock</body></html>"});
        }
        if library(")()).locate(") {
            return json!({"x": 10, "y": 20});
        }
        json!(true)
    }
}

#[async_trait]
impl CdpTransport for MockCdpTransport {
    async fn call(
        &self,
        session: Option<&str>,
        method: &'static str,
        params: Value,
    ) -> SondeResult<Value> {
        if *self.closed.borrow() {
            return Err(crashed());
        }
        lock(&self.calls).push((method.to_owned(), params.clone()));
        self.called.notify_waiters();
        let main = json!({"frameId": "main", "loaderId": "L"});
        Ok(match method {
            "Target.setDiscoverTargets" => {
                let pages = lock(&self.pages).clone();
                pages.iter().for_each(|p| self.announce(p));
                json!({})
            }
            "Target.createTarget" => json!({"targetId": self.open_page()}),
            "Target.createBrowserContext" => json!({"browserContextId": "context"}),
            "Target.attachToTarget" => {
                let n = self.next.fetch_add(1, Ordering::Relaxed);
                json!({"sessionId": format!("cdp-{n}")})
            }
            "Target.detachFromTarget" => {
                lock(&self.casting).remove(params["sessionId"].as_str().unwrap_or(""));
                json!({})
            }
            "Page.startScreencast" => {
                lock(&self.casting).insert(session.unwrap_or("").to_owned());
                json!({})
            }
            "Page.getFrameTree" => json!({"frameTree": {"frame": {"id": "main"}}}),
            "Page.createIsolatedWorld" => json!({"executionContextId": 7}),
            "Page.navigate" => {
                let response = json!({"type": "Document", "frameId": "main",
                    "response": {"url": params["url"], "status": 200, "headers": {"server": "mock"}}});
                self.emit(session, "Network.responseReceived", response);
                self.emit(session, "Page.frameStartedLoading", main.clone());
                self.emit(session, "Page.frameStoppedLoading", main.clone());
                let mut idle = main.clone();
                idle["name"] = "networkAlmostIdle".into();
                self.emit(session, "Page.lifecycleEvent", idle);
                main
            }
            "Page.captureScreenshot" => json!({"data": "iVBORw0KGgo="}),
            "Runtime.evaluate" => {
                let expression = params["expression"].as_str().unwrap_or("");
                if expression == HANG {
                    std::future::pending::<()>().await;
                }
                json!({"result": {"value": self.evaluate(expression)}})
            }
            _ => json!({}),
        })
    }
    fn subscribe(&self, filter: EventFilter) -> mpsc::UnboundedReceiver<CdpEvent> {
        self.hub.subscribe(filter)
    }
    fn ws_url(&self) -> Sensitive {
        format!("ws://{}/devtools/browser/mock", self.addr).into()
    }
    fn closed(&self) -> watch::Receiver<bool> {
        self.closed.subscribe()
    }
    async fn shutdown(&self, _graceful: bool) {
        self.crash();
    }
}

/// The browser's own WebSocket, as the relay sees it: echoes each command back.
async fn devtools(listener: TcpListener, browser: Weak<MockCdpTransport>) {
    let Some(mut closed) = browser.upgrade().map(|b| b.closed.subscribe()) else {
        return;
    };
    let mut clients = tokio::task::JoinSet::new();
    loop {
        let tcp = tokio::select! {
            _ = closed.wait_for(|c| *c) => return,
            a = listener.accept() => match a {
                Ok((tcp, _)) => tcp,
                Err(_) => return,
            },
        };
        clients.spawn(async move {
            let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
                return;
            };
            while let Some(Ok(m)) = ws.next().await {
                let Message::Text(text) = m else { continue };
                let command: Value = serde_json::from_str(&text).unwrap_or_default();
                let reply = json!({"id": command["id"], "result": {"echo": command}});
                if ws.send(Message::text(reply.to_string())).await.is_err() {
                    return;
                }
            }
        });
    }
}
