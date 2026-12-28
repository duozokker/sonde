//! Talking to a browser over the Chrome DevTools Protocol.

use crate::lock;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json, value::RawValue};
use sonde_proto::{ErrorCode, SondeError, SondeResult, Viewport};
use std::{
    borrow::Cow,
    collections::HashMap,
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{
        AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt,
        BufReader,
    },
    sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch},
};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

/// Longest any single command may take. Callers add tighter limits of their own.
const CALL_TIMEOUT: Duration = Duration::from_secs(120);
/// Screenshots and rendered pages arrive as one message.
const MAX_MESSAGE: usize = 256 << 20;
/// What may wait for a client that does not read.
const MAX_QUEUED: usize = if cfg!(test) { 1 << 20 } else { 2 * MAX_MESSAGE };
/// Commands of one client that wait for Chromium to read them.
const MAX_UNSENT: usize = 64;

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
    /// A raw CDP client next to the pool's own use of the browser.
    async fn client(&self) -> SondeResult<CdpClient>;
    /// Turns `true` once the browser is gone.
    fn closed(&self) -> watch::Receiver<bool>;
    /// Stop the browser and wait until it is gone. `graceful` lets it flush its profile.
    async fn shutdown(&self, graceful: bool);
}

/// How to start one browser.
#[derive(Debug, Clone)]
pub struct LaunchSpec {
    pub user_data_dir: PathBuf,
    /// Where files go that a page saves, unless a client is told otherwise.
    pub downloads: PathBuf,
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

/// A CDP client of its own at the browser's top level, as if connected by itself.
///
/// Unfiltered: screen what an agent sends. Dropping it ends its CDP sessions.
pub struct CdpClient {
    pub(crate) to_browser: Box<dyn ClientSink>,
    pub(crate) from_browser: ClientStream,
}

#[async_trait]
pub(crate) trait ClientSink: Send + Sync {
    /// Waits while Chromium is behind. `false` once the browser is gone.
    async fn send(&self, message: String) -> bool;
}

/// Messages for a client, up to `MAX_QUEUED` bytes of them.
pub(crate) struct ClientStream {
    messages: mpsc::UnboundedReceiver<String>,
    queued: Arc<AtomicUsize>,
}

impl ClientStream {
    /// `None` when the browser is gone or the client reads too slowly.
    pub async fn next(&mut self) -> Option<String> {
        let message = self.messages.recv().await?;
        self.queued.fetch_sub(message.len(), Ordering::Relaxed);
        Some(message)
    }
}

/// The sending side of a [`ClientStream`].
pub(crate) struct Mailbox {
    messages: Mutex<Option<mpsc::UnboundedSender<String>>>,
    queued: Arc<AtomicUsize>,
}

impl Mailbox {
    pub fn new() -> (Self, ClientStream) {
        let (tx, messages) = mpsc::unbounded_channel();
        let queued = Arc::<AtomicUsize>::default();
        let mailbox = Self {
            messages: Mutex::new(Some(tx)),
            queued: queued.clone(),
        };
        (mailbox, ClientStream { messages, queued })
    }
    pub fn put(&self, message: String) {
        let mut messages = lock(&self.messages);
        let queued = self.queued.fetch_add(message.len(), Ordering::Relaxed) + message.len();
        let delivered = messages.as_ref().is_some_and(|tx| tx.send(message).is_ok());
        if !delivered || queued > MAX_QUEUED {
            *messages = None;
        }
    }
    fn close(&self) {
        *lock(&self.messages) = None;
    }
}

/// Whoever waits for the answer to a command.
enum Waiting {
    Call {
        session: Option<String>,
        reply: oneshot::Sender<SondeResult<Value>>,
    },
    Client {
        client: Arc<ClientRoute>,
        /// The client's own id for the command.
        id: Box<RawValue>,
        session: String,
    },
}

/// A client's place on the shared connection.
struct ClientRoute {
    /// Its browser-level CDP session. The client itself sees that as no session at all.
    root: String,
    mailbox: Mailbox,
}

/// A command on its way out, and what frees its place in the client's queue.
type Outgoing = (String, Option<OwnedSemaphorePermit>);

struct Shared {
    out: mpsc::UnboundedSender<Outgoing>,
    pending: Mutex<HashMap<u64, Waiting>>,
    next_id: AtomicU64,
    hub: EventHub,
    /// By CDP session: the client that opened it.
    clients: Mutex<HashMap<String, Arc<ClientRoute>>>,
    closed: watch::Sender<bool>,
}

/// Multiplexed connection to a browser: NUL-terminated messages over a pair of pipes.
pub(crate) struct CdpConnection {
    shared: Arc<Shared>,
    tasks: [tokio::task::JoinHandle<()>; 2],
}

/// A message with its parts left as they came.
#[derive(Deserialize)]
struct Envelope<'a> {
    #[serde(borrow)]
    id: Option<&'a RawValue>,
    #[serde(borrow)]
    method: Option<Cow<'a, str>>,
    #[serde(borrow)]
    params: Option<&'a RawValue>,
    #[serde(borrow)]
    result: Option<&'a RawValue>,
    #[serde(borrow)]
    error: Option<&'a RawValue>,
    #[serde(borrow, rename = "sessionId")]
    session: Option<Cow<'a, str>>,
}

#[derive(Serialize)]
struct Message<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<&'a RawValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    method: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    params: Option<&'a RawValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<&'a RawValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'a RawValue>,
    #[serde(rename = "sessionId", skip_serializing_if = "Option::is_none")]
    session: Option<&'a str>,
}

impl Message<'_> {
    fn text(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }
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

fn value(raw: Option<&RawValue>) -> Value {
    raw.and_then(|r| serde_json::from_str(r.get()).ok())
        .unwrap_or_default()
}

/// The next message, or `None` at the end or if one is too long.
async fn read_message(from: &mut (impl AsyncBufRead + Unpin), into: &mut Vec<u8>) -> Option<()> {
    into.clear();
    let mut limited = from.take(MAX_MESSAGE as u64);
    limited.read_until(0, into).await.ok()?;
    (into.pop() == Some(0)).then_some(())
}

impl CdpConnection {
    /// Must run inside a Tokio runtime.
    pub fn new(
        reader: impl AsyncRead + Send + Unpin + 'static,
        mut writer: impl AsyncWrite + Send + Unpin + 'static,
    ) -> Self {
        let (out, mut outgoing) = mpsc::unbounded_channel::<Outgoing>();
        let shared = Arc::new(Shared {
            out,
            pending: Mutex::default(),
            next_id: AtomicU64::new(1),
            hub: EventHub::default(),
            clients: Mutex::default(),
            closed: watch::Sender::new(false),
        });
        let write = tokio::spawn(async move {
            while let Some((message, _place)) = outgoing.recv().await {
                let mut bytes = message.into_bytes();
                bytes.push(0);
                if writer.write_all(&bytes).await.is_err() {
                    break;
                }
            }
        });
        let read = tokio::spawn({
            let shared = shared.clone();
            async move {
                let mut reader = BufReader::with_capacity(64 << 10, reader);
                let mut bytes = Vec::new();
                while read_message(&mut reader, &mut bytes).await.is_some() {
                    shared.dispatch(&String::from_utf8_lossy(&bytes));
                    // One huge screenshot must not hold its memory forever.
                    if bytes.capacity() > 1 << 20 {
                        bytes = Vec::new();
                    }
                }
                shared.end();
            }
        });
        Self {
            shared,
            tasks: [write, read],
        }
    }

    pub async fn call(
        &self,
        session: Option<&str>,
        method: &'static str,
        params: Value,
    ) -> SondeResult<Value> {
        let shared = &*self.shared;
        let id = shared.next_id.fetch_add(1, Ordering::Relaxed);
        let (reply, answer) = oneshot::channel();
        let waiting = Waiting::Call {
            session: session.map(str::to_owned),
            reply,
        };
        lock(&shared.pending).insert(id, waiting);
        // Forget the reply slot if the caller stops waiting.
        let _slot = Slot(&shared.pending, id);
        if *shared.closed.borrow() {
            return Err(crashed());
        }
        let mut message = json!({ "id": id, "method": method, "params": params });
        if let Some(s) = session {
            message["sessionId"] = s.into();
        }
        let sent = shared.out.send((message.to_string(), None));
        sent.map_err(|_| crashed())?;
        match tokio::time::timeout(CALL_TIMEOUT, answer).await {
            Ok(Ok(Err(e))) => Err(SondeError::new(e.code, format!("{method}: {}", e.message))),
            Ok(Ok(ok)) => ok,
            Ok(Err(_)) => Err(crashed()),
            Err(_) => Err(SondeError::timeout(method, CALL_TIMEOUT.as_millis() as u64)),
        }
    }

    /// Share the connection with a client that speaks raw CDP. It sees only its own CDP
    /// sessions, and nothing of the calls made here.
    pub async fn client(&self) -> SondeResult<CdpClient> {
        let attached = self.call(None, "Target.attachToBrowserTarget", json!({}));
        let root = match attached.await?["sessionId"].as_str() {
            Some(id) => id.to_owned(),
            None => return Err(SondeError::internal("Chromium gave no session")),
        };
        let (mailbox, from_browser) = Mailbox::new();
        let route = Arc::new(ClientRoute {
            root: root.clone(),
            mailbox,
        });
        lock(&self.shared.clients).insert(root, route.clone());
        // `end` clears the map after setting this.
        if *self.shared.closed.borrow() {
            route.mailbox.close();
        }
        Ok(CdpClient {
            to_browser: Box::new(SharedSink {
                shared: self.shared.clone(),
                route,
                places: Arc::new(Semaphore::new(MAX_UNSENT)),
            }),
            from_browser,
        })
    }

    pub fn subscribe(&self, filter: EventFilter) -> mpsc::UnboundedReceiver<CdpEvent> {
        self.shared.hub.subscribe(filter)
    }
    pub fn closed(&self) -> watch::Receiver<bool> {
        self.shared.closed.subscribe()
    }
}

impl Drop for CdpConnection {
    fn drop(&mut self) {
        self.tasks.iter().for_each(|t| t.abort());
        self.shared.end();
    }
}

struct Slot<'a>(&'a Mutex<HashMap<u64, Waiting>>, u64);
impl Drop for Slot<'_> {
    fn drop(&mut self) {
        lock(self.0).remove(&self.1);
    }
}

impl Shared {
    fn end(&self) {
        // Order matters: `call` and `client` check `closed` after registering.
        self.closed.send_replace(true);
        lock(&self.pending).clear();
        for (_, client) in lock(&self.clients).drain() {
            client.mailbox.close();
        }
        self.hub.clear();
    }

    fn dispatch(&self, text: &str) {
        let Ok(m) = serde_json::from_str::<Envelope>(text) else {
            tracing::debug!("unreadable DevTools message");
            return;
        };
        if let Some(id) = m.id {
            let waiting = id.get().parse().ok();
            let waiting = waiting.and_then(|id: u64| lock(&self.pending).remove(&id));
            match waiting {
                Some(Waiting::Call { reply, .. }) => {
                    let _ = reply.send(match m.error {
                        // Chromium's own static text, e.g. "Cannot find context with
                        // specified id".
                        Some(e) => Err(failure(e)),
                        None => Ok(value(m.result)),
                    });
                }
                Some(Waiting::Client {
                    client,
                    id,
                    session,
                }) => client.mailbox.put(
                    Message {
                        id: Some(&id),
                        method: None,
                        params: None,
                        result: m.result,
                        error: m.error,
                        session: client.seen(&session),
                    }
                    .text(),
                ),
                None => {}
            }
            return;
        }
        let Some(method) = m.method else { return };
        let session = m.session.as_deref();
        let client = session.and_then(|s| lock(&self.clients).get(s).cloned());
        let about = |key: &str| value(m.params)[key].as_str().map(str::to_owned);
        if method == "Target.detachedFromTarget"
            && let Some(gone) = about("sessionId")
        {
            self.forget(&gone);
        }
        let (Some(client), Some(session)) = (client, session) else {
            self.hub.publish(&CdpEvent {
                session: session.map(str::to_owned),
                method: method.into_owned(),
                params: Arc::new(value(m.params)),
            });
            return;
        };
        // Comes before the client can know the id.
        if method == "Target.attachedToTarget"
            && let Some(child) = about("sessionId")
        {
            lock(&self.clients).insert(child, client.clone());
        }
        client.mailbox.put(
            Message {
                id: None,
                method: Some(&method),
                params: m.params,
                result: None,
                error: None,
                session: client.seen(session),
            }
            .text(),
        );
    }

    /// A CDP session ended.
    fn forget(&self, session: &str) {
        let mut clients = lock(&self.clients);
        if let Some(client) = clients.remove(session)
            && client.root == session
        {
            // Everything it had opened ended with it.
            clients.retain(|_, c| !Arc::ptr_eq(c, &client));
        }
        drop(clients);
        // Chromium never answers what was still under way in a closed tab.
        let lost: Vec<_> = lock(&self.pending)
            .extract_if(|_, w| match w {
                Waiting::Call { session: s, .. } => s.as_deref() == Some(session),
                Waiting::Client { session: s, .. } => s == session,
            })
            .collect();
        for (_, waiting) in lost {
            if let Waiting::Call { reply, .. } = waiting {
                let _ = reply.send(Err(SondeError::internal("the tab was closed")));
            }
        }
    }
}

fn failure(raw: &RawValue) -> SondeError {
    match serde_json::from_str::<CdpFailure>(raw.get()) {
        Ok(e) => SondeError::internal(format!("{} ({})", e.message, e.code)),
        Err(_) => SondeError::internal("the browser refused"),
    }
}

impl ClientRoute {
    /// What the client calls this session.
    fn seen<'a>(&self, session: &'a str) -> Option<&'a str> {
        (session != self.root).then_some(session)
    }
}

struct SharedSink {
    shared: Arc<Shared>,
    route: Arc<ClientRoute>,
    places: Arc<Semaphore>,
}

impl SharedSink {
    /// The message as Chromium gets it, or the answer to one it must not get.
    fn translate(&self, text: &str) -> Result<String, String> {
        let refuse = |id: Option<&RawValue>, session: Option<&str>, code: i32, why: &str| {
            let mut answer = json!({ "error": { "code": code, "message": why } });
            if let Some(id) = id {
                answer["id"] = value(Some(id));
            }
            if let Some(s) = session {
                answer["sessionId"] = s.into();
            }
            answer.to_string()
        };
        let m: Envelope =
            serde_json::from_str(text).map_err(|_| refuse(None, None, -32700, "invalid JSON"))?;
        let seen = m.session.as_deref();
        let whole = m.id.filter(|id| id.get().parse::<i64>().is_ok());
        let id = whole.ok_or_else(|| {
            refuse(
                None,
                seen,
                -32600,
                "Message must have integer 'id' property",
            )
        })?;
        let session = seen.unwrap_or(&self.route.root);
        let mine = lock(&self.shared.clients)
            .get(session)
            .is_some_and(|c| Arc::ptr_eq(c, &self.route));
        if !mine {
            let why = "Session with given id not found.";
            return Err(refuse(Some(id), seen, -32001, why));
        }
        let number = self.shared.next_id.fetch_add(1, Ordering::Relaxed);
        let waiting = Waiting::Client {
            client: self.route.clone(),
            id: id.to_owned(),
            session: session.to_owned(),
        };
        lock(&self.shared.pending).insert(number, waiting);
        let number = RawValue::from_string(number.to_string()).map_err(|e| e.to_string())?;
        Ok(Message {
            id: Some(&number),
            method: m.method.as_deref(),
            params: m.params,
            result: None,
            error: None,
            session: Some(session),
        }
        .text())
    }
}

#[async_trait]
impl ClientSink for SharedSink {
    async fn send(&self, message: String) -> bool {
        let Ok(place) = self.places.clone().acquire_owned().await else {
            return false;
        };
        match self.translate(&message) {
            Ok(m) => self.shared.out.send((m, Some(place))).is_ok(),
            Err(answer) => {
                self.route.mailbox.put(answer);
                true
            }
        }
    }
}

impl Drop for SharedSink {
    fn drop(&mut self) {
        self.route.mailbox.close();
        lock(&self.shared.pending).retain(
            |_, w| !matches!(w, Waiting::Client { client, .. } if Arc::ptr_eq(client, &self.route)),
        );
        // The route stays until Chromium confirms, so that nothing the client caused is
        // mistaken for an event of the pool's own.
        let id = self.shared.next_id.fetch_add(1, Ordering::Relaxed);
        let detach = json!({ "id": id, "method": "Target.detachFromTarget",
                             "params": { "sessionId": self.route.root } });
        let _ = self.shared.out.send((detach.to_string(), None));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::DuplexStream;

    async fn write(pipe: &mut (impl AsyncWrite + Unpin), m: Value) {
        let mut bytes = m.to_string().into_bytes();
        bytes.push(0);
        pipe.write_all(&bytes).await.unwrap();
    }

    /// Echoes commands after an event, ignores `Test.hang`, hangs up on `Test.bye`.
    async fn serve(commands: DuplexStream, mut answers: DuplexStream) {
        let mut commands = BufReader::new(commands);
        let mut bytes = Vec::new();
        while read_message(&mut commands, &mut bytes).await.is_some() {
            let m: Value = serde_json::from_slice(&bytes).unwrap();
            let session = &m["sessionId"];
            let attached = |child: &str| {
                json!({"method": "Target.attachedToTarget", "sessionId": session,
                       "params": {"sessionId": child}})
            };
            let reply = match m["method"].as_str().unwrap() {
                "Test.hang" => continue,
                "Test.bye" => return,
                "Test.closeTab" => {
                    let gone = json!({"method": "Target.detachedFromTarget",
                                      "params": {"sessionId": "a"}});
                    write(&mut answers, gone).await;
                    continue;
                }
                "Test.fail" => {
                    json!({"id": m["id"], "error": {"code": -32000, "message": "nope"}})
                }
                "Target.attachToBrowserTarget" => {
                    json!({"id": m["id"], "result": {"sessionId": format!("root{}", m["id"])}})
                }
                "Target.attachToTarget" => {
                    write(&mut answers, attached("child")).await;
                    json!({"id": m["id"], "sessionId": session, "result": {"sessionId": "child"}})
                }
                "Target.detachFromTarget" => {
                    json!({"method": "Target.detachedFromTarget", "params": m["params"]})
                }
                _ => json!({"id": m["id"], "sessionId": session,
                            "result": {"echo": m["params"], "s": session}}),
            };
            let on = if session.is_null() {
                &json!("a")
            } else {
                session
            };
            let event = json!({"method": "Test.event", "sessionId": on, "params": {"n": 1}});
            write(&mut answers, event).await;
            write(&mut answers, reply).await;
        }
    }

    fn browser() -> CdpConnection {
        let (to, commands) = tokio::io::duplex(1 << 16);
        let (answers, from) = tokio::io::duplex(1 << 16);
        tokio::spawn(serve(commands, answers));
        CdpConnection::new(from, to)
    }

    async fn next(client: &mut CdpClient) -> Value {
        serde_json::from_str(&client.from_browser.next().await.unwrap()).unwrap()
    }

    #[tokio::test]
    async fn multiplexes_calls_and_filters_events() {
        let c = browser();
        let mut mine = c.subscribe(EventFilter {
            session: Some("a".into()),
            methods: &["Test.event"],
        });
        let mut other = c.subscribe(EventFilter {
            session: Some("c".into()),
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
        let c = browser();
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
        let c = browser();
        let mut client = c.client().await.unwrap();
        let (hung, _) = tokio::join!(
            c.call(None, "Test.hang", json!({})),
            c.call(None, "Test.bye", json!({}))
        );
        assert_eq!(hung.unwrap_err().code, ErrorCode::BrowserCrashed);
        assert!(*c.closed().borrow());
        let later = c.call(None, "Test.echo", json!({})).await.unwrap_err();
        assert_eq!(later.code, ErrorCode::BrowserCrashed);
        assert!(lock(&c.shared.pending).is_empty());
        assert_eq!(client.from_browser.next().await, None);
        assert!(c.client().await.is_err());
    }

    #[tokio::test]
    async fn a_client_sees_its_own_sessions_only() {
        let c = browser();
        let mut events = c.subscribe(EventFilter {
            session: None,
            methods: &["Test.event", "Target.attachedToTarget"],
        });
        let mut one = c.client().await.unwrap();
        let mut two = c.client().await.unwrap();
        while events.try_recv().is_ok() {}

        // Both use the same id, and one that JavaScript's numbers can hold only just.
        let echo = json!({"id": 9007199254740991_u64, "method": "Test.echo", "params": {"x": 1}});
        one.to_browser.send(echo.to_string()).await;
        two.to_browser.send(echo.to_string()).await;
        for client in [&mut one, &mut two] {
            let event = json!({"method": "Test.event", "params": {"n": 1}});
            assert_eq!(next(client).await, event);
            let reply = next(client).await;
            assert_eq!(reply["id"], echo["id"]);
            assert_eq!(reply["result"]["echo"], json!({"x": 1}));
            assert_eq!(reply.get("sessionId"), None);
        }

        let attach = json!({"id": 2, "method": "Target.attachToTarget"});
        one.to_browser.send(attach.to_string()).await;
        assert_eq!(next(&mut one).await["params"]["sessionId"], "child");
        next(&mut one).await;
        next(&mut one).await;
        let inside = json!({"id": 3, "sessionId": "child", "method": "Test.echo"});
        one.to_browser.send(inside.to_string()).await;
        assert_eq!(next(&mut one).await["sessionId"], "child");
        assert_eq!(next(&mut one).await["result"]["s"], "child");
        // Neither another client's session nor one of the pool's own.
        for foreign in ["child", "a", "root1"] {
            let m = json!({"id": 4, "sessionId": foreign, "method": "Test.echo"});
            two.to_browser.send(m.to_string()).await;
            let refused = next(&mut two).await;
            assert_eq!(refused["error"]["code"], -32001, "{foreign}");
            assert_eq!(
                (&refused["id"], &refused["sessionId"]),
                (&json!(4), &json!(foreign))
            );
        }
        assert!(events.try_recv().is_err(), "clients' events stay with them");

        drop(one);
        c.call(None, "Test.echo", json!({})).await.unwrap();
        assert_eq!(lock(&c.shared.clients).len(), 1);
        assert!(lock(&c.shared.pending).is_empty());
    }

    #[tokio::test]
    async fn a_client_that_does_not_read_is_cut_off() {
        let (mailbox, mut stream) = Mailbox::new();
        let large = "x".repeat(MAX_QUEUED / 2);
        mailbox.put(large.clone());
        mailbox.put(large.clone());
        assert!(stream.next().await.is_some());
        mailbox.put("y".into());
        mailbox.put(large);
        mailbox.put("lost".into());
        for _ in 0..3 {
            assert_ne!(stream.next().await.unwrap(), "lost");
        }
        assert_eq!(stream.next().await, None);
    }

    #[tokio::test]
    async fn endless_messages_end_the_connection() {
        let (mut to, from) = tokio::io::duplex(1 << 16);
        let feed = async { while to.write_all(&[b'x'; 1 << 16]).await.is_ok() {} };
        let read = async move {
            let mut from = BufReader::new(from);
            read_message(&mut from, &mut Vec::new()).await
        };
        assert_eq!(tokio::join!(feed, read).1, None);
    }
}
