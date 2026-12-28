#![allow(dead_code)] // Each test binary uses a different part.

use sonde_proto::{mock::MockRuntime, *};
use sonde_takeover::DefaultTakeoverController;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::broadcast;

/// What a faked browser call does instead of reaching the mock.
pub enum Fault {
    Fail(ErrorCode),
    Hang,
}

/// The mock browser, with takeover calls recorded and optionally sabotaged.
pub struct SpyPool {
    inner: Arc<dyn BrowserPool>,
    pub calls: Mutex<Vec<String>>,
    pub begin_faults: Mutex<VecDeque<Fault>>,
    pub end_faults: Mutex<VecDeque<Fault>>,
    pub begin_delay: Mutex<Duration>,
}

impl SpyPool {
    fn record(&self, call: &str, id: &str) {
        self.calls.lock().unwrap().push(format!("{call} {id}"));
    }
    pub fn count(&self, call: &str) -> usize {
        let calls = self.calls.lock().unwrap();
        calls.iter().filter(|c| c.starts_with(call)).count()
    }
    async fn fault(queue: &Mutex<VecDeque<Fault>>) -> SondeResult<()> {
        let fault = queue.lock().unwrap().pop_front();
        match fault {
            None => Ok(()),
            Some(Fault::Fail(code)) => Err(SondeError::new(code, "injected")),
            Some(Fault::Hang) => std::future::pending().await,
        }
    }
}

#[async_trait]
impl BrowserPool for SpyPool {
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
        self.record("close", id);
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
    async fn render(&self, req: RenderRequest) -> SondeResult<FetchResponse> {
        self.inner.render(req).await
    }
    async fn begin_takeover(&self, id: &str) -> SondeResult<()> {
        self.record("begin", id);
        let delay = *self.begin_delay.lock().unwrap();
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        Self::fault(&self.begin_faults).await?;
        self.inner.begin_takeover(id).await
    }
    async fn end_takeover(&self, id: &str) -> SondeResult<()> {
        self.record("end", id);
        Self::fault(&self.end_faults).await?;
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
        self.record(&format!("frames:{viewer:?}"), id);
        self.inner.subscribe_frames(id, viewer).await
    }
}

pub struct Rig {
    pub mock: MockRuntime,
    pub pool: Arc<SpyPool>,
    pub takeover: DefaultTakeoverController,
}

impl Rig {
    pub fn new() -> Self {
        let mock = MockRuntime::new(SondeConfig {
            public_url: Some("https://sonde.example.com".parse().unwrap()),
            ..SondeConfig::default()
        });
        let pool = Arc::new(SpyPool {
            inner: mock.browser(),
            calls: Mutex::default(),
            begin_faults: Mutex::default(),
            end_faults: Mutex::default(),
            begin_delay: Mutex::default(),
        });
        let takeover = DefaultTakeoverController::new(mock.config().clone(), pool.clone());
        Self {
            mock,
            pool,
            takeover,
        }
    }
    pub async fn session(&self) -> String {
        let created = self.pool.create(CreateSessionRequest::default()).await;
        created.unwrap().id
    }
    pub async fn session_state(&self, id: &str) -> SessionState {
        self.pool.get(id).await.unwrap().state
    }
    pub async fn ticket(&self, session_id: &str) -> TakeoverTicket {
        let req = TakeoverRequest::new(session_id, "2FA login required");
        self.takeover.request(req).await.unwrap()
    }
    pub async fn grant(&self, session_id: &str) -> TakeoverGrant {
        let t = self.ticket(session_id).await;
        let redeemed = self.takeover.redeem(&t.takeover_id, t.token.expose()).await;
        redeemed.unwrap()
    }
    pub async fn state(&self, takeover_id: &str) -> TakeoverState {
        self.takeover.info(takeover_id).await.unwrap().state
    }
}

pub fn code<T>(result: SondeResult<T>) -> ErrorCode {
    result.err().expect("expected an error").code
}

pub fn text(s: &str) -> InputEvent {
    InputEvent::Text { text: s.into() }
}

pub fn frame(seq: u64) -> ScreenFrame {
    ScreenFrame {
        jpeg: Bytes::from_static(b"\xff\xd8jpeg"),
        width: 1280,
        height: 800,
        seq,
    }
}

/// Let background tasks run. With a paused clock this costs no real time.
pub async fn settle() {
    tokio::time::sleep(Duration::from_millis(1)).await;
}
