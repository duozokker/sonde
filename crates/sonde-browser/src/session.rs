//! One browser session. A single task owns its browser from launch to teardown.

use crate::{
    cdp::{CdpTransport, EventFilter, crashed},
    input,
    lifecycle::{Lease, Lifecycle, Transition},
    lock,
    page::{self, Refs, Tab, str_field},
    pool::Inner,
    resources::{OwnedBrowser, private_dir},
    uploads,
};
use base64::{Engine, prelude::BASE64_STANDARD};
use serde_json::{Value, json};
use sonde_proto::{
    Bytes, CreateSessionRequest, ErrorCode, FrameViewer, InputEvent, PageAction, PageActionRequest,
    PageDialog, PageSnapshot, PageTab, ScreenFrame, Sensitive, SessionInfo, SessionState,
    SondeError, SondeResult, Viewport,
};
use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{RwLock, broadcast, watch},
    time::{Instant, sleep, timeout},
};
use tokio_util::sync::CancellationToken;

/// Per action, on top of what a `WaitFor` asks for.
const ACTION_LIMIT: Duration = Duration::from_secs(60);
const FRAME_INTERVAL: Duration = Duration::from_millis(50);
/// Dialogs remembered for the next snapshot, and how much of each message.
const MAX_DIALOGS: usize = 10;
const MAX_MESSAGE: usize = 1000;

pub(crate) struct Session {
    base: SessionInfo,
    pub keep_alive: bool,
    viewport: Viewport,
    ttl: Duration,
    created: Instant,

    life: Mutex<Lifecycle>,
    state: watch::Sender<SessionState>,
    events: broadcast::Sender<SessionInfo>,
    failure: Mutex<Option<SondeError>>,
    /// Cancelled to end the session.
    pub closing: CancellationToken,

    /// Every agent path holds a read guard while it can reach the browser. Writing
    /// therefore waits until a revocation has taken effect everywhere.
    pub gate: Arc<RwLock<()>>,
    /// Human input (read) against the end of a takeover (write).
    control: RwLock<()>,
    /// Agent actions run one at a time.
    acting: tokio::sync::Mutex<()>,

    browser: Mutex<Option<Live>>,
    /// The last one is active: the newest, or the one switched to.
    tabs: Mutex<Vec<Arc<Tab>>>,
    next_tab: AtomicU64,
    refs: Arc<Refs>,
    /// Not reported yet.
    dialogs: Mutex<Vec<PageDialog>>,
    /// For the next dialog: accept it, and what to enter.
    answer: Mutex<Option<(bool, Option<Sensitive>)>>,
    stream: Mutex<Option<CancellationToken>>,
    frame_seq: AtomicU64,

    /// Connected CDP clients.
    pub clients: AtomicUsize,
    /// Changes whenever an agent or human does something.
    pub activity: AtomicU64,
}

#[derive(Clone)]
pub(crate) struct Live {
    pub transport: Arc<dyn CdpTransport>,
    pub downloads: PathBuf,
}

impl Session {
    pub fn new(
        base: SessionInfo,
        req: &CreateSessionRequest,
        events: broadcast::Sender<SessionInfo>,
        closing: CancellationToken,
    ) -> Arc<Self> {
        let _ = events.send(base.clone());
        Arc::new(Self {
            state: watch::Sender::new(base.state),
            base,
            keep_alive: req.keep_alive,
            viewport: req.viewport,
            ttl: Duration::from_secs(req.timeout_secs),
            created: Instant::now(),
            life: Mutex::new(Lifecycle::new()),
            events,
            failure: Mutex::default(),
            closing,
            gate: Arc::default(),
            control: RwLock::default(),
            acting: tokio::sync::Mutex::default(),
            browser: Mutex::default(),
            tabs: Mutex::default(),
            next_tab: AtomicU64::new(1),
            refs: Arc::default(),
            dialogs: Mutex::default(),
            answer: Mutex::default(),
            stream: Mutex::default(),
            frame_seq: AtomicU64::new(0),
            clients: AtomicUsize::new(0),
            activity: AtomicU64::new(0),
        })
    }

    pub fn id(&self) -> &str {
        &self.base.id
    }
    pub fn profile_id(&self) -> Option<&str> {
        self.base.profile_id.as_deref()
    }
    pub fn info(&self) -> SessionInfo {
        SessionInfo {
            state: lock(&self.life).state(),
            ..self.base.clone()
        }
    }
    pub fn state(&self) -> SessionState {
        lock(&self.life).state()
    }
    pub fn lease(&self) -> SondeResult<Lease> {
        lock(&self.life).lease(self.id())
    }
    pub fn live(&self) -> SondeResult<Live> {
        lock(&self.browser).clone().ok_or_else(crashed)
    }
    pub fn touch(&self) -> u64 {
        self.activity.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn apply(&self, t: Transition) -> SondeResult<bool> {
        let mut life = lock(&self.life);
        let changed = life.apply(t)?;
        if changed {
            let state = life.state();
            // Under the lock, so subscribers see changes in order.
            let _ = self.events.send(SessionInfo {
                state,
                ..self.base.clone()
            });
            self.state.send_replace(state);
        }
        Ok(changed)
    }

    /// Resolves once the session is usable or has failed.
    pub async fn started(&self) -> SondeResult<SessionInfo> {
        let mut state = self.state.subscribe();
        let _ = state.wait_for(|s| *s != SessionState::Starting).await;
        if matches!(self.state(), SessionState::Ready | SessionState::InTakeover) {
            return Ok(self.info());
        }
        self.ended().await;
        Err(lock(&self.failure).clone().unwrap_or_else(|| {
            SondeError::new(
                ErrorCode::Cancelled,
                "the session was closed while starting",
            )
        }))
    }

    async fn ended(&self) {
        let mut state = self.state.subscribe();
        let _ = state.wait_for(|s| s.is_terminal()).await;
    }

    /// Revokes at once, then waits until the browser is gone.
    pub async fn close(&self) -> SessionInfo {
        let _ = self.apply(Transition::BeginClose);
        self.closing.cancel();
        self.ended().await;
        self.info()
    }

    // ---- owner task ----

    pub async fn run(self: Arc<Self>, pool: Arc<Inner>, req: CreateSessionRequest) {
        // Even a panic below must not leave a session that never ends.
        let _last = Last(&self);
        let browser = tokio::select! {
            biased;
            () = self.closing.cancelled() => None,
            r = pool.checkout(&req) => match r {
                Ok(b) => Some(b),
                Err(e) => {
                    *lock(&self.failure) = Some(e);
                    None
                }
            },
        };
        let mut crashed = lock(&self.failure).is_some();
        if let Some(browser) = browser {
            crashed = self.serve(&browser).await;
            let _ = self.apply(Transition::BeginClose);
            self.closing.cancel();
            *lock(&self.browser) = None;
            lock(&self.tabs).clear();
            drop(self.gate.write().await);
            browser.dispose().await;
        }
        let _ = self.apply(Transition::BeginClose);
        let _ = self.apply(Transition::Finish { crashed });
        pool.refill.notify_one();
    }

    /// Run until the session ends. `true` means the browser died.
    async fn serve(self: &Arc<Self>, browser: &OwnedBrowser) -> bool {
        *lock(&self.browser) = Some(Live {
            transport: browser.transport.clone(),
            downloads: browser.downloads.path.clone(),
        });
        let mut gone = browser.transport.closed();
        let expiry = self.created + self.ttl;
        tokio::select! {
            biased;
            () = self.closing.cancelled() => false,
            () = tokio::time::sleep_until(expiry) => {
                tracing::debug!(session = self.id(), "session expired");
                false
            }
            _ = gone.wait_for(|g| *g) => {
                lock(&self.failure).get_or_insert_with(crashed);
                true
            }
            e = self.drive(&browser.transport) => {
                tracing::warn!(session = self.id(), code = %e.code, "session failed");
                lock(&self.failure).get_or_insert(e);
                true
            }
        }
    }

    /// Track tabs. Returns only on failure.
    async fn drive(self: &Arc<Self>, transport: &Arc<dyn CdpTransport>) -> SondeError {
        let mut events = transport.subscribe(EventFilter {
            session: None,
            methods: &[
                "Target.targetCreated",
                "Target.targetDestroyed",
                "Target.targetCrashed",
                "Page.javascriptDialogOpening",
            ],
        });
        let start = async {
            // Off until a CDP client asks for them; pages must not fill the disk.
            let deny = json!({"behavior": "deny"});
            let discover = json!({"discover": true, "filter": [{"type": "page"}]});
            tokio::try_join!(
                transport.call(None, "Browser.setDownloadBehavior", deny),
                transport.call(None, "Target.setDiscoverTargets", discover),
            )?;
            while lock(&self.tabs).is_empty() {
                let ev = events.recv().await.ok_or_else(crashed)?;
                self.on_target(transport, &ev).await?;
            }
            Ok(())
        };
        match timeout(Duration::from_secs(20), start).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return e,
            Err(_) => return SondeError::timeout("opening the first tab", 20_000),
        }
        if let Err(e) = self.apply(Transition::Launched) {
            return e;
        }
        self.restart_stream();
        loop {
            let next = if lock(&self.tabs).is_empty() {
                // A replacement is on its way. Should it fail to show up, ask again.
                let Ok(next) = timeout(Duration::from_secs(3), events.recv()).await else {
                    let _ = timeout(Duration::from_secs(3), open_blank(&**transport)).await;
                    continue;
                };
                next
            } else {
                events.recv().await
            };
            let Some(ev) = next else { break };
            if ev.method == "Page.javascriptDialogOpening" {
                // A connected client decides for itself.
                let ours = lock(&self.tabs)
                    .iter()
                    .any(|t| Some(&t.cdp) == ev.session.as_ref());
                if ours && self.clients.load(Ordering::Relaxed) == 0 {
                    self.on_dialog(&**transport, &ev).await;
                }
            } else if let Err(e) = self.on_target(transport, &ev).await {
                // Usually a tab that closed again right away.
                tracing::debug!(session = self.id(), code = %e.code, "tab event failed");
            }
        }
        // The connection is lost; `closed` reports it.
        std::future::pending().await
    }

    async fn on_dialog(&self, transport: &dyn CdpTransport, ev: &crate::CdpEvent) {
        // What a human is shown stays with them, and the agent's answer was not for them.
        if self.state() == SessionState::InTakeover {
            return page::dismiss_dialog(transport, ev).await;
        }
        let text = |key: &str| {
            let t = ev.params[key].as_str().unwrap_or("");
            t.chars().take(MAX_MESSAGE).collect::<String>()
        };
        let kind = text("type");
        let (accept, input) = if kind == "beforeunload" {
            // Refusing it would block navigation.
            (true, None)
        } else {
            lock(&self.answer).take().unwrap_or((false, None))
        };
        {
            let mut dialogs = lock(&self.dialogs);
            if dialogs.len() < MAX_DIALOGS {
                dialogs.push(PageDialog {
                    kind,
                    message: text("message"),
                    accepted: accept,
                });
            }
        }
        let input = input.as_ref().map(Sensitive::expose);
        page::answer_dialog(transport, ev, accept, input).await;
    }

    async fn on_target(
        self: &Arc<Self>,
        transport: &Arc<dyn CdpTransport>,
        ev: &crate::CdpEvent,
    ) -> SondeResult<()> {
        const LIMIT: Duration = Duration::from_secs(10);
        if ev.method == "Target.targetCreated" {
            let info = &ev.params["targetInfo"];
            let id = str_field(info, "targetId")?;
            let internal = info["url"]
                .as_str()
                .is_some_and(|u| u.starts_with("devtools:") || u.starts_with("chrome-extension:"));
            if info["type"] != "page" || internal || lock(&self.tabs).iter().any(|t| t.target == id)
            {
                return Ok(());
            }
            let open = Tab::open(transport.clone(), id, self.viewport);
            let mut tab = timeout(LIMIT, open)
                .await
                .map_err(|_| SondeError::timeout("opening a tab", 10_000))??;
            tab.number = self.next_tab.fetch_add(1, Ordering::Relaxed);
            tab.refs = self.refs.clone();
            lock(&self.tabs).push(Arc::new(tab));
            self.restart_stream();
            return Ok(());
        }
        let id = str_field(&ev.params, "targetId")?;
        let (was_active, empty) = {
            let mut tabs = lock(&self.tabs);
            let was_active = tabs.last().is_some_and(|t| t.target == id);
            tabs.retain(|t| t.target != id);
            (was_active, tabs.is_empty())
        };
        if ev.method == "Target.targetCrashed" {
            let close = transport.call(None, "Target.closeTarget", json!({ "targetId": id }));
            let _ = timeout(LIMIT, close).await;
        }
        if empty {
            open_blank(&**transport).await?;
        } else if was_active {
            self.restart_stream();
        }
        Ok(())
    }

    fn active_tab(&self) -> Option<Arc<Tab>> {
        lock(&self.tabs).last().cloned()
    }

    /// The active tab once it answers. Tabs close at any time, and the last one takes a
    /// moment to be replaced.
    async fn usable_tab(&self) -> SondeResult<Arc<Tab>> {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(tab) = self.active_tab() {
                match tab.main_frame().await {
                    Ok(_) => return Ok(tab),
                    Err(e) if e.code != ErrorCode::Internal || Instant::now() > end => {
                        return Err(e);
                    }
                    Err(_) => {}
                }
            } else if Instant::now() > end {
                return Err(SondeError::new(
                    ErrorCode::BrowserUnavailable,
                    "no tab is open right now",
                )
                .with_retry_after_ms(1000));
            }
            sleep(Duration::from_millis(50)).await;
        }
    }

    /// `None` when the work closed its own tab, as the last click in a login popup does.
    /// Its outstanding commands fail in that case.
    async fn unless_closed<T>(
        &self,
        tab: &Tab,
        work: impl Future<Output = SondeResult<T>>,
    ) -> SondeResult<Option<T>> {
        let closed = async {
            while lock(&self.tabs).iter().any(|t| t.target == tab.target) {
                sleep(Duration::from_millis(50)).await;
            }
        };
        tokio::pin!(closed);
        let result = tokio::select! {
            r = work => r,
            () = &mut closed => return Ok(None),
        };
        match result {
            // The news of the closed tab can trail the error.
            Err(e) if e.code == ErrorCode::Internal => {
                match timeout(Duration::from_millis(500), closed).await {
                    Ok(()) => Ok(None),
                    Err(_) => Err(e),
                }
            }
            other => other.map(Some),
        }
    }

    // ---- agent ----

    pub async fn act(self: &Arc<Self>, req: PageActionRequest) -> SondeResult<PageSnapshot> {
        self.touch();
        if let PageAction::Navigate { url } = &req.action
            && !(matches!(url.scheme(), "http" | "https") || url.as_str() == "about:blank")
        {
            return Err(SondeError::invalid(
                "only http and https URLs can be opened",
            ));
        }
        let mut lease = self.lease()?;
        let extra = match req.action {
            PageAction::WaitFor { timeout_ms, .. } => Duration::from_millis(timeout_ms),
            _ => Duration::ZERO,
        };
        let limit = ACTION_LIMIT.saturating_add(extra);
        let work = async {
            let _in_use = self.gate.read().await;
            let _turn = self.acting.lock().await;
            timeout(limit, self.perform(&req))
                .await
                .unwrap_or_else(|_| {
                    Err(SondeError::timeout("the action", limit.as_millis() as u64))
                })
        };
        let result = tokio::select! {
            biased;
            _ = lease.revoked.wait_for(|r| *r) => Err(self.lease().err().unwrap_or_else(|| {
                // A takeover came and went meanwhile.
                SondeError::takeover_active(self.id())
            })),
            r = work => r,
        };
        self.touch();
        result
    }

    async fn perform(self: &Arc<Self>, req: &PageActionRequest) -> SondeResult<PageSnapshot> {
        let before = self.usable_tab().await?;
        let mut value = None;
        match &req.action {
            PageAction::AnswerDialog { accept, text } => {
                *lock(&self.answer) = Some((*accept, text.clone()));
            }
            PageAction::SwitchTab { tab } => self.switch_tab(tab).await?,
            PageAction::CloseTab { tab } => self.close_tab(tab).await?,
            PageAction::Upload { r#ref, files } => {
                let folder = uploads::dir(&self.live()?.downloads);
                let action = PageAction::Upload {
                    r#ref: r#ref.clone(),
                    files: uploads::resolve(&folder, files)?,
                };
                let work = before.perform(&action);
                self.unless_closed(&before, work).await?;
            }
            action => {
                let work = before.perform(action);
                value = self.unless_closed(&before, work).await?.flatten();
            }
        }
        let tab = self.usable_tab().await?;
        if tab.target != before.target {
            tab.wait_ready().await;
        }
        let mut snapshot = match &req.action {
            PageAction::Find { text } => tab.find(text).await?,
            action => {
                let compare = !matches!(
                    action,
                    PageAction::Snapshot
                        | PageAction::SwitchTab { .. }
                        | PageAction::CloseTab { .. }
                );
                tab.snapshot(compare && tab.target == before.target).await?
            }
        };
        snapshot.eval_result = value;
        snapshot.dialogs = std::mem::take(&mut *lock(&self.dialogs));
        if tab.wants_file.swap(false, Ordering::Relaxed) {
            snapshot.upload_dir = Some(self.upload_dir()?);
        }
        snapshot.tabs = self.list_tabs(&tab, &req.action).await;
        if req.screenshot {
            snapshot.screenshot_png_base64 = Some(tab.screenshot().await?);
        }
        Ok(snapshot)
    }

    pub async fn put_file(&self, name: &str, content: Bytes) -> SondeResult<()> {
        self.touch();
        self.lease()?;
        let folder = uploads::dir(&self.live()?.downloads);
        let name = name.to_owned();
        tokio::task::spawn_blocking(move || uploads::store(&folder, &name, &content))
            .await
            .map_err(|_| SondeError::internal("storing the file failed"))?
    }

    /// Creates the folder, so that files can be put there.
    fn upload_dir(&self) -> SondeResult<String> {
        let folder = uploads::dir(&self.live()?.downloads);
        private_dir(&folder)?;
        Ok(uploads::shown(&folder))
    }

    fn tab_by_id(&self, id: &str) -> SondeResult<Arc<Tab>> {
        let tabs = lock(&self.tabs);
        let found = tabs.iter().find(|t| t.id() == id).cloned();
        found.ok_or_else(|| {
            SondeError::not_found("tab", id).with_fix("Use an id from list_tabs, e.g. t2.")
        })
    }

    async fn switch_tab(self: &Arc<Self>, id: &str) -> SondeResult<()> {
        let tab = self.tab_by_id(id)?;
        tab.call("Page.bringToFront", json!({})).await?;
        {
            let mut tabs = lock(&self.tabs);
            // It may have closed meanwhile.
            if let Some(i) = tabs.iter().position(|t| t.target == tab.target) {
                let tab = tabs.remove(i);
                tabs.push(tab);
            }
        }
        self.restart_stream();
        Ok(())
    }

    async fn close_tab(&self, id: &str) -> SondeResult<()> {
        self.close_target(&*self.tab_by_id(id)?).await
    }

    async fn close_target(&self, tab: &Tab) -> SondeResult<()> {
        const LIMIT: Duration = Duration::from_secs(5);
        let target = json!({"targetId": tab.target});
        tab.transport
            .call(None, "Target.closeTarget", target)
            .await?;
        let gone = async {
            while lock(&self.tabs).iter().any(|t| t.target == tab.target) {
                sleep(Duration::from_millis(20)).await;
            }
        };
        timeout(LIMIT, gone)
            .await
            .map_err(|_| SondeError::timeout("closing the tab", 5_000))
    }

    /// Empty unless there are several tabs or the action was about them.
    async fn list_tabs(&self, active: &Tab, action: &PageAction) -> Vec<PageTab> {
        let asked = matches!(
            action,
            PageAction::ListTabs | PageAction::SwitchTab { .. } | PageAction::CloseTab { .. }
        );
        let mut tabs = lock(&self.tabs).clone();
        if tabs.len() < 2 && !asked {
            return Vec::new();
        }
        tabs.sort_by_key(|t| t.number);
        let about = futures_util::future::join_all(tabs.iter().map(|t| t.about())).await;
        let listed = tabs.iter().zip(about).filter_map(|(tab, about)| {
            // It fails for a tab that has just closed.
            let (url, title) = about.ok()?;
            Some(PageTab {
                id: tab.id(),
                url,
                title,
                active: tab.target == active.target,
            })
        });
        listed.collect()
    }

    // ---- human ----

    pub async fn begin_takeover(self: &Arc<Self>) -> SondeResult<()> {
        self.touch();
        // Leases, new agent calls and live-view frames all end inside this call.
        self.apply(Transition::BeginTakeover)?;
        self.restart_stream();
        // Now wait for running actions and CDP connections to let go.
        drop(self.gate.write().await);
        Ok(())
    }

    pub async fn end_takeover(self: &Arc<Self>) -> SondeResult<()> {
        let _exclusive = self.control.write().await;
        if self.state() != SessionState::InTakeover {
            return Ok(());
        }
        self.touch();
        // Agents get access next, so typed secrets must be gone from the forms.
        let tabs = lock(&self.tabs).clone();
        let clean = futures_util::future::join_all(tabs.iter().map(|t| self.clean(t)));
        if clean.await.contains(&false) {
            tracing::warn!(
                session = self.id(),
                "could not clear or close a tab after a takeover, ending the session"
            );
            self.closing.cancel();
            return Ok(());
        }
        // The agent knows neither the pages nor the dialogs of the human.
        tabs.iter().for_each(|t| t.forget_shown());
        *lock(&self.answer) = None;
        self.apply(Transition::EndTakeover)?;
        self.restart_stream();
        Ok(())
    }

    /// Clear the password fields of a tab, or close it if that cannot be confirmed.
    async fn clean(&self, tab: &Tab) -> bool {
        const LIMIT: Duration = Duration::from_secs(5);
        let scrub = async {
            // A frame that goes away meanwhile counts as missed, so look again.
            for _ in 0..3 {
                if matches!(tab.scrub().await, Ok(true)) {
                    return true;
                }
            }
            false
        };
        if timeout(LIMIT, scrub).await == Ok(true) {
            return true;
        }
        if !lock(&self.tabs).iter().any(|t| t.target == tab.target) {
            return true;
        }
        tracing::warn!(
            session = self.id(),
            "closing a tab that could not be cleared"
        );
        let closed = timeout(LIMIT, self.close_target(tab)).await;
        closed.is_ok_and(|r| r.is_ok())
    }

    pub async fn dispatch_input(&self, event: &InputEvent) -> SondeResult<()> {
        let _controlling = self.control.read().await;
        if self.state() != SessionState::InTakeover {
            return Err(SondeError::new(
                ErrorCode::Conflict,
                "no takeover is active",
            ));
        }
        let (method, params) = input::command(event)?;
        let send = async {
            let tab = self.usable_tab().await?;
            self.unless_closed(&tab, tab.call(method, params)).await
        };
        let sent = timeout(Duration::from_secs(10), send).await;
        sent.map_err(|_| SondeError::timeout("the page's reaction to input", 10_000))?
            .map(drop)
    }

    // ---- frames ----

    pub fn subscribe_frames(
        self: &Arc<Self>,
        viewer: FrameViewer,
    ) -> SondeResult<broadcast::Receiver<ScreenFrame>> {
        let rx = lock(&self.life).subscribe(viewer)?;
        // A static page paints nothing new, so start over to show it to the newcomer.
        self.restart_stream();
        Ok(rx)
    }

    /// Replace the frame stream by one for the current state and tab, if anyone watches.
    fn restart_stream(self: &Arc<Self>) {
        let mut slot = lock(&self.stream);
        if let Some(old) = slot.take() {
            old.cancel();
        }
        let (epoch, wanted) = {
            let life = lock(&self.life);
            (life.epoch(), life.has_viewers())
        };
        if let (true, Some(tab)) = (wanted, self.active_tab()) {
            let stop = self.closing.child_token();
            *slot = Some(stop.clone());
            let this = self.clone();
            tokio::spawn(async move {
                let stream = this.stream_frames(&tab, epoch);
                if let Some(Err(e)) = stop.run_until_cancelled(stream).await {
                    tracing::debug!(session = this.id(), code = %e.code, "frame stream ended");
                }
            });
        }
    }

    /// Each stream has its own CDP session, so a frame captured in one state can never
    /// be mistaken for one of the next.
    async fn stream_frames(&self, tab: &Tab, epoch: u64) -> SondeResult<()> {
        let cdp = page::attach(&tab.transport, &tab.target).await?;
        let _detach = Detach {
            transport: tab.transport.clone(),
            cdp: cdp.clone(),
        };
        let mut frames = tab.transport.subscribe(EventFilter {
            session: Some(cdp.clone()),
            methods: &["Page.screencastFrame"],
        });
        let call = |method, params: Value| tab.transport.call(Some(&cdp), method, params);
        call("Page.enable", json!({})).await?;
        // Background tabs do not paint.
        call("Page.bringToFront", json!({})).await?;
        call(
            "Page.startScreencast",
            json!({"format": "jpeg", "quality": 70,
                   "maxWidth": self.viewport.width, "maxHeight": self.viewport.height}),
        )
        .await?;
        while let Some(ev) = frames.recv().await {
            let p = &ev.params;
            let jpeg = p["data"]
                .as_str()
                .and_then(|d| BASE64_STANDARD.decode(d).ok());
            let size = |key: &str, default: u32| {
                let v = p["metadata"][key].as_f64();
                v.filter(|v| *v >= 1.0).map_or(default, |v| v as u32)
            };
            if let Some(jpeg) = jpeg {
                let frame = ScreenFrame {
                    jpeg: jpeg.into(),
                    width: size("deviceWidth", self.viewport.width),
                    height: size("deviceHeight", self.viewport.height),
                    seq: self.frame_seq.fetch_add(1, Ordering::Relaxed),
                };
                if !lock(&self.life).publish(epoch, frame) {
                    break;
                }
            }
            // Chromium holds the next frame back until this one is acknowledged.
            sleep(FRAME_INTERVAL).await;
            let ack = json!({"sessionId": p["sessionId"]});
            call("Page.screencastFrameAck", ack).await?;
        }
        Ok(())
    }
}

/// The new tab announces itself through `targetCreated`.
async fn open_blank(transport: &dyn CdpTransport) -> SondeResult<()> {
    let blank = json!({"url": "about:blank"});
    let opened = transport.call(None, "Target.createTarget", blank).await;
    opened.map(drop)
}

/// Makes sure a session reaches a final state.
struct Last<'a>(&'a Session);
impl Drop for Last<'_> {
    fn drop(&mut self) {
        let _ = self.0.apply(Transition::BeginClose);
        let _ = self.0.apply(Transition::Finish { crashed: true });
    }
}

struct Detach {
    transport: Arc<dyn CdpTransport>,
    cdp: String,
}
impl Drop for Detach {
    fn drop(&mut self) {
        let (transport, cdp) = (self.transport.clone(), std::mem::take(&mut self.cdp));
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                let detach = json!({ "sessionId": cdp });
                let _ = transport
                    .call(None, "Target.detachFromTarget", detach)
                    .await;
            });
        }
    }
}

/// Counts a connected CDP client for as long as it lives.
pub(crate) struct Client<'a>(&'a Session);
impl<'a> Client<'a> {
    pub fn connect(session: &'a Session) -> Self {
        session.clients.fetch_add(1, Ordering::Relaxed);
        session.touch();
        Self(session)
    }
}
impl Drop for Client<'_> {
    fn drop(&mut self) {
        self.0.clients.fetch_sub(1, Ordering::Relaxed);
        self.0.touch();
    }
}
