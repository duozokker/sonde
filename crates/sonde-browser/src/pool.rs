//! The pool: capacity, warm spares, and the `BrowserPool` contract.

use crate::{
    cdp::{ChromiumBackend, LaunchSpec},
    challenge::ChallengeSolver,
    chromium::RealChromiumBackend,
    lock, relay,
    render::{self, RenderedPage, Shared},
    resources::{Dir, Egress, OwnedBrowser, private_dir},
    session::Session,
};
use async_trait::async_trait;
use chrono::TimeDelta;
use sonde_proto::{
    BrowserPool, Bytes, CaptchaSolver, CdpLease, CreateSessionRequest, EgressGuard, EgressProxy,
    ErrorCode, FetchResponse, Fetcher, FrameViewer, InputEvent, PageActionRequest, PageSnapshot,
    PoolStats, ProxyRoute, RenderRequest, ScreenFrame, SessionInfo, SessionState, SondeConfig,
    SondeError, SondeResult, Utc, Viewport, new_id,
};
use std::{
    collections::HashMap,
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};
use tokio::{
    net::TcpListener,
    sync::{Notify, Semaphore, broadcast},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

const MAX_TTL_SECS: u64 = 30 * 24 * 3600;
/// Ended sessions stay visible through `get` and `list` up to this many.
const KEEP_ENDED: usize = 200;
const MAINTENANCE: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub struct BrowserOptions {
    /// How long a session without `keep_alive` survives its last CDP client.
    pub disconnect_grace: Duration,
    pub max_concurrent_renders: usize,
}

impl Default for BrowserOptions {
    fn default() -> Self {
        Self {
            disconnect_grace: Duration::from_secs(10),
            max_concurrent_renders: 8,
        }
    }
}

pub(crate) struct Inner {
    pub config: SondeConfig,
    pub options: BrowserOptions,
    pub guard: Arc<dyn EgressGuard>,
    pub egress: Arc<dyn EgressProxy>,
    backend: Arc<dyn ChromiumBackend>,

    pub sessions: Mutex<HashMap<String, Arc<Session>>>,
    events: broadcast::Sender<SessionInfo>,
    warm: Mutex<Vec<OwnedBrowser>>,
    pub refill: Notify,
    pub renderer: tokio::sync::Mutex<Option<Arc<Shared>>>,
    pub render_slots: Semaphore,
    /// Chromium starts on several threads. Too many at once, and all of them time out.
    launch_slots: Semaphore,
    pub solver: OnceLock<ChallengeSolver>,

    relay: SocketAddr,
    /// `data_dir/browser`, shared with other processes.
    root: PathBuf,
    /// Temporary profiles and downloads of this process.
    run: Dir,
    pub shutdown: CancellationToken,
    pub tasks: TaskTracker,
}

/// [`BrowserPool`] on real Chromium processes.
///
/// Dropping it ends every session in the background; [`shutdown`](Self::shutdown) also waits.
pub struct ChromiumBrowserPool {
    inner: Arc<Inner>,
}

impl ChromiumBrowserPool {
    /// `guard` checks proxies and render URLs that come from requests, `egress` carries all
    /// browser traffic. Succeeds without Chromium installed; browser calls then fail with
    /// `BrowserUnavailable`.
    pub async fn start(
        config: SondeConfig,
        guard: Arc<dyn EgressGuard>,
        egress: Arc<dyn EgressProxy>,
    ) -> SondeResult<Self> {
        let backend = Arc::new(RealChromiumBackend::from_config(&config)?);
        Self::with_backend(config, guard, egress, backend, BrowserOptions::default()).await
    }

    pub async fn with_backend(
        config: SondeConfig,
        guard: Arc<dyn EgressGuard>,
        egress: Arc<dyn EgressProxy>,
        backend: Arc<dyn ChromiumBackend>,
        options: BrowserOptions,
    ) -> SondeResult<Self> {
        private_dir(&config.data_dir.join("browser"))?;
        // Absolute: Chromium has its own idea of relative paths, and orphans are found by it.
        let root = config.data_dir.join("browser").canonicalize()?;
        let run = Dir::run(&root)?;

        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let inner = Arc::new(Inner {
            relay: listener.local_addr()?,
            render_slots: Semaphore::new(options.max_concurrent_renders.max(1)),
            launch_slots: Semaphore::new(
                std::thread::available_parallelism().map_or(2, |n| n.get().max(2)),
            ),
            config,
            options,
            guard,
            egress,
            backend,
            sessions: Mutex::default(),
            events: broadcast::channel(256).0,
            warm: Mutex::default(),
            refill: Notify::new(),
            renderer: tokio::sync::Mutex::default(),
            solver: OnceLock::new(),
            root,
            run,
            shutdown: CancellationToken::new(),
            tasks: TaskTracker::new(),
        });
        inner.tasks.spawn(relay::serve(inner.clone(), listener));
        inner.tasks.spawn(maintain(inner.clone()));
        Ok(Self { inner })
    }

    /// For renders with `solve_challenges`. `fetcher` classifies pages, and knows which sites
    /// want a pause.
    #[must_use]
    pub fn solving(self, fetcher: Arc<dyn Fetcher>, captcha: Arc<dyn CaptchaSolver>) -> Self {
        let solver = ChallengeSolver { fetcher, captcha };
        self.inner.solver.get_or_init(|| solver);
        self
    }

    /// End all sessions and wait until every browser is gone.
    pub async fn shutdown(&self) {
        self.inner.shutdown.cancel();
        self.inner.tasks.close();
        if tokio::time::timeout(Duration::from_secs(25), self.inner.tasks.wait())
            .await
            .is_err()
        {
            tracing::warn!("some browsers did not stop in time");
            return;
        }
        // A caller that still holds the pool, such as a crawl worker at process exit, would
        // keep the directory from being dropped.
        let _ = tokio::fs::remove_dir_all(&self.inner.run.path).await;
    }

    /// Like [`BrowserPool::render`], plus the title and an optional PNG of the viewport.
    pub async fn render_page(
        &self,
        req: RenderRequest,
        screenshot: bool,
    ) -> SondeResult<RenderedPage> {
        render::render(&self.inner, req, screenshot).await
    }

    fn session(&self, id: &str) -> SondeResult<Arc<Session>> {
        let found = lock(&self.inner.sessions).get(id).cloned();
        found.ok_or_else(|| SondeError::not_found("session", id))
    }
}

impl Drop for ChromiumBrowserPool {
    fn drop(&mut self) {
        self.inner.shutdown.cancel();
    }
}

fn count_active(sessions: &HashMap<String, Arc<Session>>) -> usize {
    let live = sessions.values().filter(|s| !s.state().is_terminal());
    live.count()
}

impl Inner {
    /// Start a browser. `profile` names a persistent profile, `None` a temporary one.
    pub async fn launch(
        &self,
        profile: Option<&str>,
        route: ProxyRoute,
        viewport: Viewport,
        stealth: bool,
        user_agent: Option<String>,
    ) -> SondeResult<OwnedBrowser> {
        let name = new_id("b");
        let profile = match profile {
            Some(p) => Dir::profile(&self.root, p)?,
            None => Dir::create(self.run.path.join("temp").join(&name), true)?,
        };
        let downloads = Dir::create(self.run.path.join("downloads").join(&name), true)?;
        let egress = Egress::open(&self.egress, route).await?;
        let spec = LaunchSpec {
            user_data_dir: profile.path.clone(),
            downloads: downloads.path.clone(),
            proxy: egress.addr,
            viewport,
            stealth,
            user_agent,
        };
        let launched = {
            let _slot = self.launch_slots.acquire().await;
            self.backend.launch(spec).await
        };
        match launched {
            Ok(transport) => Ok(OwnedBrowser {
                transport,
                egress,
                profile,
                downloads,
            }),
            Err(e) => {
                egress.close().await;
                Err(e)
            }
        }
    }

    fn take_warm(&self) -> Option<OwnedBrowser> {
        let mut warm = lock(&self.warm);
        while let Some(b) = warm.pop() {
            if !b.is_gone() {
                return Some(b);
            }
            self.tasks.spawn(b.dispose());
        }
        None
    }

    /// A browser for a session: a warm one if its fixed launch settings fit.
    pub async fn checkout(&self, req: &CreateSessionRequest) -> SondeResult<OwnedBrowser> {
        let generic = req.profile_id.is_none()
            && req.proxy.is_none()
            && req.user_agent.is_none()
            && req.stealth;
        if generic && let Some(b) = self.take_warm() {
            self.refill.notify_one();
            return Ok(b);
        }
        // Spares never push the process count past the limit.
        while count_active(&lock(&self.sessions)) + lock(&self.warm).len()
            > self.config.max_sessions
        {
            let Some(b) = self.take_warm() else { break };
            b.dispose().await;
        }
        self.launch(
            req.profile_id.as_deref(),
            self.route(req.proxy.as_ref()),
            req.viewport,
            req.stealth,
            req.user_agent.clone(),
        )
        .await
    }

    fn wants_spare(&self) -> bool {
        let active = count_active(&lock(&self.sessions));
        let warm = lock(&self.warm).len();
        warm < self.config.warm_pool_size && active + warm < self.config.max_sessions
    }
}

/// Keeps the spares stocked and idle processes away, until shutdown.
async fn maintain(pool: Arc<Inner>) {
    while !pool.shutdown.is_cancelled() {
        let dead: Vec<_> = lock(&pool.warm).extract_if(.., |b| b.is_gone()).collect();
        for b in dead {
            b.dispose().await;
        }
        {
            let mut renderer = pool.renderer.lock().await;
            if renderer.as_ref().is_some_and(Shared::is_stale) {
                *renderer = None;
            }
        }
        while pool.wants_spare() {
            let launch = pool.launch(None, pool.route(None), Viewport::default(), true, None);
            match pool.shutdown.run_until_cancelled(launch).await {
                Some(Ok(b)) => lock(&pool.warm).push(b),
                Some(Err(e)) => {
                    // Without Chromium this is normal; `create` reports it.
                    tracing::debug!(code = %e.code, "no spare browser: {}", e.message);
                    break;
                }
                None => break,
            }
        }
        tokio::select! {
            () = pool.shutdown.cancelled() => {}
            () = pool.refill.notified() => {}
            () = tokio::time::sleep(MAINTENANCE) => {}
        }
    }
    *pool.renderer.lock().await = None;
    let spares = std::mem::take(&mut *lock(&pool.warm));
    futures_util::future::join_all(spares.into_iter().map(OwnedBrowser::dispose)).await;
}

fn check_request(req: &CreateSessionRequest) -> SondeResult<()> {
    if !(1..=MAX_TTL_SECS).contains(&req.timeout_secs) {
        return Err(SondeError::invalid("timeout_secs is out of range")
            .with_fix("Use 1 second to 30 days (2592000)."));
    }
    let side = 1..=7680;
    if !side.contains(&req.viewport.width) || !side.contains(&req.viewport.height) {
        return Err(SondeError::invalid("viewport is out of range").with_fix("Use 1 to 7680."));
    }
    // Becomes a directory name.
    if let Some(p) = &req.profile_id {
        let safe = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
        if p.is_empty() || p.len() > 64 || !p.bytes().all(safe) {
            return Err(SondeError::invalid("invalid profile_id")
                .with_fix("Use 1 to 64 letters, digits, `-` or `_`."));
        }
    }
    if let Some(ua) = &req.user_agent
        && (ua.is_empty() || ua.len() > 1024 || !ua.bytes().all(|b| (b' '..=b'~').contains(&b)))
    {
        return Err(SondeError::invalid("invalid user_agent"));
    }
    Ok(())
}

/// Ends a session whose creator stopped waiting for it.
struct Abandoned(Option<Arc<Session>>);
impl Drop for Abandoned {
    fn drop(&mut self) {
        if let Some(s) = &self.0 {
            s.closing.cancel();
        }
    }
}

#[async_trait]
impl BrowserPool for ChromiumBrowserPool {
    async fn create(&self, req: CreateSessionRequest) -> SondeResult<SessionInfo> {
        let pool = &self.inner;
        check_request(&req)?;
        if let Some(proxy) = &req.proxy {
            pool.guard.validate_proxy(proxy).await?;
        }
        let session = {
            let mut sessions = lock(&pool.sessions);
            if pool.shutdown.is_cancelled() {
                return Err(SondeError::new(
                    ErrorCode::BrowserUnavailable,
                    "the browser pool is shutting down",
                ));
            }
            if count_active(&sessions) >= pool.config.max_sessions {
                return Err(SondeError::new(
                    ErrorCode::CapacityExhausted,
                    "no free browser session",
                )
                .with_fix("Close a session and retry, or raise max_sessions."));
            }
            if req.profile_id.is_some()
                && sessions.values().any(|s| {
                    s.profile_id() == req.profile_id.as_deref() && !s.state().is_terminal()
                })
            {
                return Err(
                    SondeError::new(ErrorCode::Conflict, "profile is already in use")
                        .with_fix("Close the session that uses it first."),
                );
            }
            let id = new_id("sess");
            let now = Utc::now();
            let info = SessionInfo {
                state: SessionState::Starting,
                cdp_ws_url: pool.config.cdp_ws_url(&id),
                live_view_url: pool.config.live_view_url(&id),
                created_at: now,
                expires_at: now + TimeDelta::seconds(req.timeout_secs as i64),
                profile_id: req.profile_id.clone(),
                has_proxy: pool.route(req.proxy.as_ref()) != ProxyRoute::Direct,
                id: id.clone(),
            };
            let closing = pool.shutdown.child_token();
            let session = Session::new(info, &req, pool.events.clone(), closing);
            forget_old(&mut sessions);
            sessions.insert(id, session.clone());
            session
        };
        let mut waiting = Abandoned(Some(session.clone()));
        pool.tasks.spawn(session.clone().run(pool.clone(), req));
        let info = session.started().await?;
        waiting.0 = None;
        Ok(info)
    }

    async fn get(&self, id: &str) -> SondeResult<SessionInfo> {
        Ok(self.session(id)?.info())
    }

    async fn list(&self) -> SondeResult<Vec<SessionInfo>> {
        let mut all: Vec<_> = lock(&self.inner.sessions)
            .values()
            .map(|s| s.info())
            .collect();
        // Ids are time-ordered.
        all.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(all)
    }

    async fn close(&self, id: &str) -> SondeResult<SessionInfo> {
        Ok(self.session(id)?.close().await)
    }

    async fn stats(&self) -> PoolStats {
        PoolStats {
            active: count_active(&lock(&self.inner.sessions)),
            warm: lock(&self.inner.warm).len(),
            max: self.inner.config.max_sessions,
        }
    }

    fn subscribe(&self) -> broadcast::Receiver<SessionInfo> {
        self.inner.events.subscribe()
    }

    async fn act(&self, id: &str, req: PageActionRequest) -> SondeResult<PageSnapshot> {
        let session = self.session(id)?;
        if let sonde_proto::PageAction::Navigate { url } = &req.action
            && matches!(url.scheme(), "http" | "https")
        {
            self.inner.guard.validate_url(url)?;
        }
        session.act(req).await
    }

    async fn put_file(&self, id: &str, name: &str, content: Bytes) -> SondeResult<()> {
        self.session(id)?.put_file(name, content).await
    }

    async fn acquire_cdp(&self, id: &str) -> SondeResult<CdpLease> {
        let session = self.session(id)?;
        let lease = session.lease()?;
        session.touch();
        Ok(CdpLease {
            upstream_ws_url: relay::url(self.inner.relay, id, &lease).into(),
            revoked: lease.revoked,
        })
    }

    async fn render(&self, req: RenderRequest) -> SondeResult<FetchResponse> {
        Ok(self.render_page(req, false).await?.response)
    }

    async fn begin_takeover(&self, id: &str) -> SondeResult<()> {
        self.session(id)?.begin_takeover().await
    }

    async fn end_takeover(&self, id: &str) -> SondeResult<()> {
        self.session(id)?.end_takeover().await
    }

    async fn dispatch_input(&self, id: &str, event: InputEvent) -> SondeResult<()> {
        self.session(id)?.dispatch_input(&event).await
    }

    async fn subscribe_frames(
        &self,
        id: &str,
        viewer: FrameViewer,
    ) -> SondeResult<broadcast::Receiver<ScreenFrame>> {
        self.session(id)?.subscribe_frames(viewer)
    }
}

fn forget_old(sessions: &mut HashMap<String, Arc<Session>>) {
    let mut ended: Vec<String> = sessions
        .iter()
        .filter(|(_, s)| s.state().is_terminal())
        .map(|(id, _)| id.clone())
        .collect();
    if ended.len() > KEEP_ENDED {
        ended.sort();
        for id in &ended[..ended.len() - KEEP_ENDED] {
            sessions.remove(id);
        }
    }
}
