//! Talking to a browser over the Chrome DevTools Protocol.

use crate::lock;
use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use sonde_proto::{ErrorCode, Sensitive, SondeError, SondeResult, Viewport};
use std::{
    collections::HashMap,
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_tungstenite::{
    connect_async_with_config,
    tungstenite::{Message, protocol::WebSocketConfig},
};

/// Longest any single command may take. Callers add tighter limits of their own.
const CALL_TIMEOUT: Duration = Duration::from_secs(120);
/// Screenshots and rendered pages arrive as one message.
const MAX_MESSAGE: usize = 256 << 20;

#[derive(Debug, Clone)]
pub struct CdpEvent {
    /// Flat session the event belongs to; `None` is the browser itself.
    pub session: Option<String>,
    pub method: String,
    pub params: Arc<Value>,
}

/// Selects events. Keep it narrow: delivery is unbounded.
#[derive(Debug, Clone)]
pub struct EventFilter {
    /// `None` accepts every session.
    pub session: Option<String>,
    pub methods: &'static [&'static str],
}

impl EventFilter {
    fn accepts(&self, ev: &CdpEvent) -> bool {
        self.methods.contains(&ev.method.as_str())
            && (self.session.is_none() || self.session == ev.session)
    }
}

pub(crate) type EventReceiver = mpsc::UnboundedReceiver<CdpEvent>;
type Subscriber = (EventFilter, mpsc::UnboundedSender<CdpEvent>);

/// Fan-out of protocol events to filtered subscribers.
#[derive(Default)]
pub struct EventHub {
    subscribers: Mutex<Vec<Subscriber>>,
}

impl EventHub {
    pub fn subscribe(&self, filter: EventFilter) -> mpsc::UnboundedReceiver<CdpEvent> {
        let (tx, rx) = mpsc::unbounded_channel();
        lock(&self.subscribers).push((filter, tx));
        rx
    }
    pub fn publish(&self, ev: &CdpEvent) {
        lock(&self.subscribers)
            .retain(|(f, tx)| !tx.is_closed() && (!f.accepts(ev) || tx.send(ev.clone()).is_ok()));
    }
    /// Ends every subscription.
    pub fn clear(&self) {
        lock(&self.subscribers).clear();
    }
}

/// One running browser. Dropping it must kill the browser.
#[async_trait]
pub trait CdpTransport: Send + Sync {
    /// Send a command to a flat session, or to the browser when `session` is `None`.
    async fn call(
        &self,
        session: Option<&str>,
        method: &'static str,
        params: Value,
    ) -> SondeResult<Value>;
    fn subscribe(&self, filter: EventFilter) -> mpsc::UnboundedReceiver<CdpEvent>;
    /// Browser-level DevTools WebSocket on loopback. Unfiltered: never hand it out.
    fn ws_url(&self) -> Sensitive;
    /// Turns `true` once the browser is gone.
    fn closed(&self) -> watch::Receiver<bool>;
    /// Stop the browser and wait until it is gone. `graceful` lets it flush its profile.
    async fn shutdown(&self, graceful: bool);
}

/// How to start one browser.
#[derive(Debug, Clone)]
pub struct LaunchSpec {
    pub user_data_dir: PathBuf,
    /// Loopback egress proxy that carries all of the browser's traffic.
    pub proxy: SocketAddr,
    pub viewport: Viewport,
    pub stealth: bool,
    pub user_agent: Option<String>,
}

/// Starts browsers.
#[async_trait]
pub trait ChromiumBackend: Send + Sync {
    async fn launch(&self, spec: LaunchSpec) -> SondeResult<Arc<dyn CdpTransport>>;
}

pub(crate) fn crashed() -> SondeError {
    SondeError::new(ErrorCode::BrowserCrashed, "the browser went away")
        .with_fix("Create a new session.")
}

/// A command waiting for its answer, and the session it went to.
type Waiting = (Option<String>, oneshot::Sender<SondeResult<Value>>);
type Pending = Mutex<HashMap<u64, Waiting>>;

/// Multiplexed WebSocket connection to a browser endpoint.
pub(crate) struct CdpConnection {
    out: mpsc::UnboundedSender<Message>,
    pending: Arc<Pending>,
    next_id: AtomicU64,
    hub: Arc<EventHub>,
    closed: watch::Receiver<bool>,
    tasks: [tokio::task::JoinHandle<()>; 2],
}

#[derive(Deserialize)]
struct Incoming {
    id: Option<u64>,
    method: Option<String>,
    #[serde(default)]
    params: Value,
    #[serde(default)]
    result: Value,
    error: Option<CdpFailure>,
    #[serde(rename = "sessionId")]
    session: Option<String>,
}

#[derive(Deserialize)]
struct CdpFailure {
    code: i64,
    #[serde(default)]
    message: String,
}

pub(crate) fn ws_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE))
        .max_frame_size(Some(MAX_MESSAGE))
}

impl CdpConnection {
    pub async fn connect(url: &str) -> SondeResult<Self> {
        let (ws, _) = connect_async_with_config(url, Some(ws_config()), true)
            .await
            .map_err(|_| {
                SondeError::new(ErrorCode::BrowserUnavailable, "DevTools connection failed")
            })?;
        let (mut sink, mut stream) = ws.split();
        let (out, mut outgoing) = mpsc::unbounded_channel::<Message>();
        let pending: Arc<Pending> = Arc::default();
        let hub = Arc::new(EventHub::default());
        let (closed_tx, closed) = watch::channel(false);

        let writer = tokio::spawn(async move {
            while let Some(m) = outgoing.recv().await {
                if sink.send(m).await.is_err() {
                    break;
                }
            }
        });
        let reader = tokio::spawn({
            let (pending, hub) = (pending.clone(), hub.clone());
            async move {
                while let Some(Ok(m)) = stream.next().await {
                    let Message::Text(text) = m else { continue };
                    let Ok(m) = serde_json::from_str::<Incoming>(&text) else {
                        tracing::debug!("unreadable DevTools message");
                        continue;
                    };
                    dispatch(m, &pending, &hub);
                }
                // Order matters: `call` checks `closed` after registering.
                closed_tx.send_replace(true);
                lock(&pending).clear();
                hub.clear();
            }
        });
        Ok(Self {
            out,
            pending,
            next_id: AtomicU64::new(1),
            hub,
            closed,
            tasks: [writer, reader],
        })
    }

    pub async fn call(
        &self,
        session: Option<&str>,
        method: &'static str,
        params: Value,
    ) -> SondeResult<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        lock(&self.pending).insert(id, (session.map(str::to_owned), tx));
        // Forget the reply slot if the caller stops waiting.
        let _slot = Slot(&self.pending, id);
        if *self.closed.borrow() {
            return Err(crashed());
        }
        let mut message = json!({ "id": id, "method": method, "params": params });
        if let Some(s) = session {
            message["sessionId"] = s.into();
        }
        self.out
            .send(Message::text(message.to_string()))
            .map_err(|_| crashed())?;
        match tokio::time::timeout(CALL_TIMEOUT, rx).await {
            Ok(Ok(Err(e))) => Err(SondeError::new(e.code, format!("{method}: {}", e.message))),
            Ok(Ok(ok)) => ok,
            Ok(Err(_)) => Err(crashed()),
            Err(_) => Err(SondeError::timeout(method, CALL_TIMEOUT.as_millis() as u64)),
        }
    }

    pub fn subscribe(&self, filter: EventFilter) -> mpsc::UnboundedReceiver<CdpEvent> {
        self.hub.subscribe(filter)
    }
    pub fn closed(&self) -> watch::Receiver<bool> {
        self.closed.clone()
    }
}

impl Drop for CdpConnection {
    fn drop(&mut self) {
        self.tasks.iter().for_each(|t| t.abort());
    }
}

struct Slot<'a>(&'a Pending, u64);
impl Drop for Slot<'_> {
    fn drop(&mut self) {
        lock(self.0).remove(&self.1);
    }
}

fn dispatch(m: Incoming, pending: &Pending, hub: &EventHub) {
    if let Some(id) = m.id {
        if let Some((_, tx)) = lock(pending).remove(&id) {
            let _ = tx.send(match m.error {
                // Chromium's own static text, e.g. "Cannot find context with specified id".
                Some(e) => Err(SondeError::internal(format!("{} ({})", e.message, e.code))),
                None => Ok(m.result),
            });
        }
    } else if let Some(method) = m.method {
        if method == "Target.detachedFromTarget" {
            // Chromium never answers what was still under way in a closed tab.
            let gone = m.params["sessionId"].as_str();
            let lost = lock(pending)
                .extract_if(|_, (session, _)| session.is_some() && session.as_deref() == gone)
                .collect::<Vec<_>>();
            for (_, (_, tx)) in lost {
                let _ = tx.send(Err(SondeError::internal("the tab was closed")));
            }
        }
        hub.publish(&CdpEvent {
            session: m.session,
            method,
            params: Arc::new(m.params),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    /// Answers odd ids, ignores `Test.hang`, hangs up on `Test.bye`.
    async fn server() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            while let Some(Ok(Message::Text(t))) = ws.next().await {
                let m: Value = serde_json::from_str(&t).unwrap();
                let reply = match m["method"].as_str().unwrap() {
                    "Test.hang" => continue,
                    "Test.bye" => return,
                    "Test.closeTab" => {
                        let gone = json!({"method": "Target.detachedFromTarget",
                                          "params": {"sessionId": "a"}});
                        ws.send(Message::text(gone.to_string())).await.unwrap();
                        continue;
                    }
                    "Test.fail" => {
                        json!({"id": m["id"], "error": {"code": -32000, "message": "nope"}})
                    }
                    _ => {
                        json!({"id": m["id"], "result": {"echo": m["params"], "s": m["sessionId"]}})
                    }
                };
                let event = json!({"method": "Test.event", "sessionId": "a", "params": {"n": 1}});
                ws.send(Message::text(event.to_string())).await.unwrap();
                ws.send(Message::text(reply.to_string())).await.unwrap();
            }
        });
        format!("ws://{addr}/")
    }

    #[tokio::test]
    async fn multiplexes_calls_and_filters_events() {
        let c = CdpConnection::connect(&server().await).await.unwrap();
        let mut mine = c.subscribe(EventFilter {
            session: Some("a".into()),
            methods: &["Test.event"],
        });
        let mut other = c.subscribe(EventFilter {
            session: Some("b".into()),
            methods: &["Test.event"],
        });
        let (a, b) = tokio::join!(
            c.call(None, "Test.echo", json!(1)),
            c.call(Some("a"), "Test.echo", json!(2))
        );
        assert_eq!(a.unwrap(), json!({"echo": 1, "s": null}));
        assert_eq!(b.unwrap(), json!({"echo": 2, "s": "a"}));
        assert_eq!(mine.recv().await.unwrap().params["n"], 1);
        assert!(other.try_recv().is_err());
        let e = c.call(None, "Test.fail", json!({})).await.unwrap_err();
        assert_eq!(e.message, "Test.fail: nope (-32000)");
    }

    #[tokio::test]
    async fn a_closed_tab_fails_only_its_own_calls() {
        let c = CdpConnection::connect(&server().await).await.unwrap();
        let other = c.call(Some("b"), "Test.hang", json!({}));
        tokio::select! {
            _ = other => panic!("another tab's call ended"),
            r = async {
                tokio::join!(
                    c.call(Some("a"), "Test.hang", json!({})),
                    c.call(Some("a"), "Test.closeTab", json!({}))
                )
            } => {
                assert_eq!(r.0.unwrap_err().code, ErrorCode::Internal);
                assert_eq!(r.1.unwrap_err().code, ErrorCode::Internal);
            }
        }
    }

    #[tokio::test]
    async fn a_lost_connection_fails_waiting_and_later_calls() {
        let c = CdpConnection::connect(&server().await).await.unwrap();
        let (hung, _) = tokio::join!(
            c.call(None, "Test.hang", json!({})),
            c.call(None, "Test.bye", json!({}))
        );
        assert_eq!(hung.unwrap_err().code, ErrorCode::BrowserCrashed);
        assert!(*c.closed().borrow());
        let later = c.call(None, "Test.echo", json!({})).await.unwrap_err();
        assert_eq!(later.code, ErrorCode::BrowserCrashed);
        assert!(lock(&c.pending).is_empty());
    }
}
