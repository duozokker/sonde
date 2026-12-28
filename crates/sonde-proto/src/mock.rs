//! Deterministic in-memory runtime (feature `mock`). No network, disk or Chromium.
//!
//! It honours the contract's state rules, takeover isolation included, so gateway
//! tests written against it exercise real error paths:
//! - Pages: every URL returns [`PAGE_HTML`]; a path of `/challenge` returns a Turnstile
//!   verdict, `/error` fails with `Timeout`, `/status/404` returns that status.
//! - DNS: every hostname resolves to 93.184.215.14.

use crate::*;
use serde_json::json;
use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{Arc, Mutex, MutexGuard},
};
use tokio::sync::{broadcast, watch};

pub const PAGE_HTML: &str = "<!doctype html><html><head><title>Mock page</title></head>\
<body><main><h1>Mock page</h1><p>Hello from Sonde.</p>\
<a href=\"/next\">Next</a></main></body></html>";
pub const PAGE_MARKDOWN: &str = "# Mock page\n\nHello from Sonde.\n\n[Next](/next)";

#[derive(Clone)]
pub struct MockRuntime {
    config: SondeConfig,
    engine: Arc<MockEngine>,
}

impl MockRuntime {
    pub fn new(config: SondeConfig) -> Self {
        Self {
            engine: Arc::new(MockEngine::new(config.clone())),
            config,
        }
    }
    /// Publish a frame to whoever is allowed to see the session.
    pub fn push_frame(&self, session_id: &str, frame: ScreenFrame) {
        let sessions = self.engine.sessions();
        if let Some(s) = sessions.get(session_id) {
            let tx = if s.info.state == SessionState::InTakeover {
                &s.takeover
            } else {
                &s.live
            };
            let _ = tx.send(frame);
        }
    }
    /// Human input delivered so far.
    pub fn received_input(&self, session_id: &str) -> Vec<InputEvent> {
        self.engine
            .sessions()
            .get(session_id)
            .map(|s| s.input.clone())
            .unwrap_or_default()
    }
}

impl Default for MockRuntime {
    fn default() -> Self {
        Self::new(SondeConfig::default())
    }
}

impl SondeRuntime for MockRuntime {
    fn config(&self) -> &SondeConfig {
        &self.config
    }
    fn egress(&self) -> Arc<dyn EgressGuard> {
        self.engine.clone()
    }
    fn fetcher(&self) -> Arc<dyn Fetcher> {
        self.engine.clone()
    }
    fn extractor(&self) -> Arc<dyn Extractor> {
        self.engine.clone()
    }
    fn crawler(&self) -> Arc<dyn Crawler> {
        self.engine.clone()
    }
    fn search(&self) -> Arc<dyn SearchEngine> {
        self.engine.clone()
    }
    fn browser(&self) -> Arc<dyn BrowserPool> {
        self.engine.clone()
    }
    fn takeover(&self) -> Arc<dyn TakeoverController> {
        self.engine.clone()
    }
}

struct Session {
    info: SessionInfo,
    revoked: watch::Sender<bool>,
    live: broadcast::Sender<ScreenFrame>,
    takeover: broadcast::Sender<ScreenFrame>,
    input: Vec<InputEvent>,
}

struct Handoff {
    info: TakeoverInfo,
    ticket: Option<String>,
    control: Option<String>,
}

struct MockEngine {
    config: SondeConfig,
    policy: EgressPolicy,
    sessions: Mutex<HashMap<String, Session>>,
    handoffs: Mutex<HashMap<String, Handoff>>,
    jobs: Mutex<Vec<(CrawlJob, Vec<CrawlItem>)>>,
    session_tx: broadcast::Sender<SessionInfo>,
    handoff_tx: broadcast::Sender<TakeoverEvent>,
    job_tx: broadcast::Sender<CrawlJob>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl MockEngine {
    fn new(config: SondeConfig) -> Self {
        Self {
            policy: EgressPolicy::from(&config),
            config,
            sessions: Mutex::default(),
            handoffs: Mutex::default(),
            jobs: Mutex::default(),
            session_tx: broadcast::channel(64).0,
            handoff_tx: broadcast::channel(64).0,
            job_tx: broadcast::channel(64).0,
        }
    }
    fn sessions(&self) -> MutexGuard<'_, HashMap<String, Session>> {
        lock(&self.sessions)
    }
    fn with_session<T>(
        &self,
        id: &str,
        f: impl FnOnce(&mut Session) -> SondeResult<T>,
    ) -> SondeResult<T> {
        f(self
            .sessions()
            .get_mut(id)
            .ok_or_else(|| SondeError::not_found("session", id))?)
    }
    /// Live session an agent may use.
    fn with_agent_session<T>(
        &self,
        id: &str,
        f: impl FnOnce(&mut Session) -> SondeResult<T>,
    ) -> SondeResult<T> {
        self.with_session(id, |s| match s.info.state {
            SessionState::InTakeover => Err(SondeError::takeover_active(id)),
            SessionState::Ready => f(s),
            _ => Err(SondeError::new(ErrorCode::Conflict, "session is closed")),
        })
    }
    fn set_state(&self, s: &mut Session, state: SessionState) {
        s.info.state = state;
        let _ = self.session_tx.send(s.info.clone());
    }
    fn with_handoff<T>(
        &self,
        id: &str,
        f: impl FnOnce(&mut Handoff) -> SondeResult<T>,
    ) -> SondeResult<T> {
        f(lock(&self.handoffs)
            .get_mut(id)
            .ok_or_else(|| SondeError::not_found("takeover", id))?)
    }
    fn controlled_session(&self, id: &str, control: &str) -> SondeResult<String> {
        self.with_handoff(id, |h| {
            if h.info.state == TakeoverState::Active && h.control.as_deref() == Some(control) {
                Ok(h.info.session_id.clone())
            } else {
                Err(ticket_invalid())
            }
        })
    }
    /// Also reports whether a human was in control until now.
    fn cancel_takeover(&self, id: &str) -> SondeResult<(TakeoverInfo, bool)> {
        self.with_handoff(id, |h| {
            let was_active = h.info.state == TakeoverState::Active;
            if !h.info.state.is_terminal() {
                h.info.state = TakeoverState::Cancelled;
                h.ticket = None;
                h.control = None;
                let _ = self.handoff_tx.send(TakeoverEvent::Finished {
                    takeover_id: h.info.id.clone(),
                    session_id: h.info.session_id.clone(),
                    note: None,
                });
            }
            Ok((h.info.clone(), was_active))
        })
    }
    fn page(&self, url: &Url) -> ExtractedPage {
        ExtractedPage {
            url: url.to_string(),
            final_url: url.to_string(),
            title: Some("Mock page".into()),
            markdown: Some(PAGE_MARKDOWN.into()),
            html: Some(PAGE_HTML.into()),
            text: Some("Mock page Hello from Sonde. Next".into()),
            links: url
                .join("/next")
                .map(|u| {
                    vec![PageLink {
                        url: u.into(),
                        text: "Next".into(),
                    }]
                })
                .unwrap_or_default(),
            word_count: 6,
            charset: "utf-8".into(),
            ..ExtractedPage::default()
        }
    }
}

fn ticket_invalid() -> SondeError {
    SondeError::new(
        ErrorCode::TicketInvalid,
        "takeover ticket is invalid, used or expired",
    )
    .with_fix("Request a new takeover.")
}

#[async_trait]
impl EgressGuard for MockEngine {
    fn policy(&self) -> &EgressPolicy {
        &self.policy
    }
    fn validate_url(&self, url: &Url) -> SondeResult<()> {
        if !matches!(url.scheme(), "http" | "https" | "ws" | "wss") {
            return Err(SondeError::new(
                ErrorCode::EgressBlocked,
                "scheme not allowed",
            ));
        }
        match url.host() {
            Some(url::Host::Ipv4(ip)) => self.validate_ip(ip.into()),
            Some(url::Host::Ipv6(ip)) => self.validate_ip(ip.into()),
            Some(url::Host::Domain("localhost")) => self.validate_ip(Ipv4Addr::LOCALHOST.into()),
            Some(url::Host::Domain(_)) => Ok(()),
            None => Err(SondeError::invalid("URL has no host")),
        }
    }
    fn validate_ip(&self, ip: IpAddr) -> SondeResult<()> {
        let private = match ip.to_canonical() {
            IpAddr::V4(v4) => {
                v4.is_loopback() || v4.is_private() || v4.is_link_local() || v4.is_unspecified()
            }
            IpAddr::V6(v6) => v6.is_loopback() || v6.is_unspecified() || v6.is_unique_local(),
        };
        if private && !self.policy.allow_private {
            return Err(
                SondeError::new(ErrorCode::EgressBlocked, "private address refused")
                    .with_fix("Use a public URL, or set allow_private_egress."),
            );
        }
        Ok(())
    }
    async fn resolve_and_validate(&self, url: &Url) -> SondeResult<ValidatedAddr> {
        self.validate_url(url)?;
        let port = url.port_or_known_default().unwrap_or(443);
        let ip = match url.host() {
            Some(url::Host::Ipv4(ip)) => ip.into(),
            Some(url::Host::Ipv6(ip)) => ip.into(),
            _ => IpAddr::from([93, 184, 215, 14]),
        };
        Ok(ValidatedAddr {
            host: url.host_str().unwrap_or_default().to_owned(),
            port,
            addrs: vec![SocketAddr::new(ip, port)],
        })
    }
}

#[async_trait]
impl Fetcher for MockEngine {
    async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
        if req.trust == EgressTrust::Untrusted {
            self.resolve_and_validate(&req.url).await?;
        }
        let path = req.url.path().to_owned();
        if path == "/error" {
            return Err(SondeError::timeout("fetch", req.timeout_ms));
        }
        let status = match path.strip_prefix("/status/").and_then(|s| s.parse().ok()) {
            Some(code) => code,
            None if path == "/challenge" => 403,
            None => 200,
        };
        let mut challenge = ChallengeVerdict::default();
        if path == "/challenge" {
            challenge.kind = ChallengeKind::CloudflareTurnstile;
            challenge.confidence = 1.0;
        }
        Ok(FetchResponse {
            final_url: req.url,
            status,
            headers: [("content-type", "text/html; charset=utf-8")]
                .into_iter()
                .collect(),
            body: Bytes::from_static(PAGE_HTML.as_bytes()),
            truncated: false,
            redirects: Vec::new(),
            challenge,
            elapsed_ms: 1,
        })
    }
    fn classify(&self, status: u16, _: &HeaderList, _: &[u8]) -> ChallengeVerdict {
        let kind = if status == 429 {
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

impl Extractor for MockEngine {
    fn extract(&self, req: &ExtractRequest) -> SondeResult<ExtractedPage> {
        let mut page = self.page(&req.final_url);
        page.url = req.url.to_string();
        Ok(page)
    }
    fn parse_sitemap(&self, _: &[u8]) -> SondeResult<Vec<SitemapEntry>> {
        Ok(Vec::new())
    }
}

#[async_trait]
impl Crawler for MockEngine {
    async fn scrape(&self, req: ScrapeRequest) -> SondeResult<ScrapeResponse> {
        let got = self.fetch(FetchRequest::new(req.url.clone())).await?;
        Ok(ScrapeResponse {
            page: self.page(&req.url),
            status: got.status,
            challenge: got.challenge,
            rendered: req.options.render == RenderMode::Always,
            elapsed_ms: 1,
        })
    }
    async fn start(&self, req: CrawlRequest) -> SondeResult<CrawlJob> {
        let mut scrape = ScrapeRequest::new(req.url.clone());
        scrape.options = req.scrape;
        let (result, error) = match self.scrape(scrape).await {
            Ok(r) => (Some(r), None),
            Err(e) => (None, Some(e)),
        };
        let failed = usize::from(error.is_some());
        let now = Utc::now();
        let job = CrawlJob {
            id: new_id("crawl"),
            status: CrawlJobStatus::Completed,
            url: req.url.to_string(),
            total: 1,
            completed: 1 - failed,
            failed,
            created_at: now,
            finished_at: Some(now),
            error: None,
        };
        let item = CrawlItem {
            url: job.url.clone(),
            depth: 0,
            result,
            error,
        };
        lock(&self.jobs).push((job.clone(), vec![item]));
        let _ = self.job_tx.send(job.clone());
        Ok(job)
    }
    async fn job(&self, id: &str) -> SondeResult<CrawlJob> {
        let jobs = lock(&self.jobs);
        let found = jobs.iter().find(|(j, _)| j.id == id);
        found
            .map(|(j, _)| j.clone())
            .ok_or_else(|| SondeError::not_found("crawl", id))
    }
    async fn list(&self, limit: usize) -> SondeResult<Vec<CrawlJob>> {
        Ok(lock(&self.jobs)
            .iter()
            .rev()
            .take(limit)
            .map(|(j, _)| j.clone())
            .collect())
    }
    async fn pages(&self, id: &str, cursor: Option<&str>, limit: usize) -> SondeResult<CrawlPage> {
        let from: usize = match cursor {
            Some(c) => c
                .parse()
                .map_err(|_| SondeError::invalid("unknown cursor"))?,
            None => 0,
        };
        let jobs = lock(&self.jobs);
        let (_, items) = jobs
            .iter()
            .find(|(j, _)| j.id == id)
            .ok_or_else(|| SondeError::not_found("crawl", id))?;
        let page: Vec<_> = items.iter().skip(from).take(limit).cloned().collect();
        let end = from + page.len();
        Ok(CrawlPage {
            items: page,
            next_cursor: (end < items.len()).then(|| end.to_string()),
        })
    }
    async fn cancel(&self, id: &str) -> SondeResult<CrawlJob> {
        self.job(id).await
    }
    fn subscribe(&self) -> broadcast::Receiver<CrawlJob> {
        self.job_tx.subscribe()
    }
    async fn map(&self, req: MapRequest) -> SondeResult<MapResponse> {
        self.validate_url(&req.url)?;
        let all = [req.url.clone(), req.url.join("/next")?];
        Ok(MapResponse {
            truncated: req.limit < all.len(),
            links: all
                .into_iter()
                .take(req.limit)
                .map(|u| MapLink {
                    url: u.into(),
                    ..MapLink::default()
                })
                .collect(),
            elapsed_ms: 1,
        })
    }
}

#[async_trait]
impl SearchEngine for MockEngine {
    fn name(&self) -> &str {
        "mock"
    }
    async fn search(&self, req: &SearchRequest) -> SondeResult<SearchResponse> {
        if req.query.trim().is_empty() {
            return Err(SondeError::invalid("query is empty").with_fix("Pass a non-empty query."));
        }
        let results = (1..=req.max_results.min(req.topic.max_results()) as u32)
            .map(|rank| SearchHit {
                title: format!("Result {rank}"),
                url: format!("https://example.com/{rank}"),
                snippet: format!("Snippet for {}", req.query),
                score: 1.0 / f64::from(rank),
                engine: "mock".into(),
                engines_matched: vec!["mock".into()],
                citations: vec![Citation {
                    engine: "mock".into(),
                    rank,
                }],
                ..SearchHit::default()
            })
            .collect();
        Ok(SearchResponse {
            query: req.query.clone(),
            results,
            engines_used: vec!["mock".into()],
            engines_failed: Vec::new(),
            response_time_ms: 1,
            ..SearchResponse::default()
        })
    }
}

#[async_trait]
impl BrowserPool for MockEngine {
    async fn create(&self, req: CreateSessionRequest) -> SondeResult<SessionInfo> {
        let mut sessions = self.sessions();
        let live = || sessions.values().filter(|s| !s.info.state.is_terminal());
        if live().count() >= self.config.max_sessions {
            return Err(
                SondeError::new(ErrorCode::CapacityExhausted, "no free browser session")
                    .with_fix("Close a session and retry."),
            );
        }
        if req.profile_id.is_some() && live().any(|s| s.info.profile_id == req.profile_id) {
            return Err(SondeError::new(
                ErrorCode::Conflict,
                "profile is already in use",
            ));
        }
        let id = new_id("sess");
        let now = Utc::now();
        let ttl = i64::try_from(req.timeout_secs)
            .ok()
            .and_then(chrono::TimeDelta::try_seconds);
        let expires_at = ttl
            .and_then(|t| now.checked_add_signed(t))
            .ok_or_else(|| SondeError::invalid("timeout_secs is too large"))?;
        let info = SessionInfo {
            state: SessionState::Ready,
            cdp_ws_url: self.config.cdp_ws_url(&id),
            live_view_url: self.config.live_view_url(&id),
            created_at: now,
            expires_at,
            profile_id: req.profile_id,
            has_proxy: req.proxy.is_some(),
            id: id.clone(),
        };
        let session = Session {
            info: info.clone(),
            revoked: watch::Sender::new(false),
            live: broadcast::channel(8).0,
            takeover: broadcast::channel(8).0,
            input: Vec::new(),
        };
        sessions.insert(id, session);
        let _ = self.session_tx.send(info.clone());
        Ok(info)
    }
    async fn get(&self, id: &str) -> SondeResult<SessionInfo> {
        self.with_session(id, |s| Ok(s.info.clone()))
    }
    async fn list(&self) -> SondeResult<Vec<SessionInfo>> {
        let mut all: Vec<_> = self.sessions().values().map(|s| s.info.clone()).collect();
        all.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(all)
    }
    async fn close(&self, id: &str) -> SondeResult<SessionInfo> {
        let info = self.with_session(id, |s| {
            if !s.info.state.is_terminal() {
                s.revoked.send_replace(true);
                self.set_state(s, SessionState::Closed);
            }
            Ok(s.info.clone())
        })?;
        let open: Vec<String> = lock(&self.handoffs)
            .values()
            .filter(|h| h.info.session_id == id && !h.info.state.is_terminal())
            .map(|h| h.info.id.clone())
            .collect();
        for takeover_id in open {
            self.cancel_takeover(&takeover_id)?;
        }
        Ok(info)
    }
    async fn stats(&self) -> PoolStats {
        let active = self
            .sessions()
            .values()
            .filter(|s| !s.info.state.is_terminal())
            .count();
        PoolStats {
            active,
            warm: 0,
            max: self.config.max_sessions,
        }
    }
    fn subscribe(&self) -> broadcast::Receiver<SessionInfo> {
        self.session_tx.subscribe()
    }
    async fn put_file(&self, id: &str, _name: &str, _content: Bytes) -> SondeResult<()> {
        self.with_agent_session(id, |_| Ok(()))
    }

    async fn act(&self, id: &str, req: PageActionRequest) -> SondeResult<PageSnapshot> {
        self.with_agent_session(id, |_| {
            let mut snap = PageSnapshot {
                url: "https://example.com/".into(),
                title: "Mock page".into(),
                text: format!("{PAGE_MARKDOWN}\n[e1 link \"Next\"]"),
                elements: vec![SnapshotElement {
                    r#ref: "e1".into(),
                    role: "link".into(),
                    name: "Next".into(),
                    ..SnapshotElement::default()
                }],
                screenshot_png_base64: req.screenshot.then(|| "iVBORw0KGgo=".into()),
                ..PageSnapshot::default()
            };
            match req.action {
                PageAction::Navigate { url } => {
                    self.validate_url(&url)?;
                    snap.url = url.into();
                }
                PageAction::Evaluate { .. } => snap.eval_result = Some(json!(null)),
                _ => {}
            }
            Ok(snap)
        })
    }
    async fn acquire_cdp(&self, id: &str) -> SondeResult<CdpLease> {
        self.with_agent_session(id, |s| {
            Ok(CdpLease {
                upstream_ws_url: "ws://127.0.0.1:9/devtools/browser/mock".into(),
                revoked: s.revoked.subscribe(),
            })
        })
    }
    async fn render(&self, req: RenderRequest) -> SondeResult<FetchResponse> {
        let mut got = self.fetch(FetchRequest::new(req.url)).await?;
        got.challenge = ChallengeVerdict::default();
        Ok(got)
    }
    async fn begin_takeover(&self, id: &str) -> SondeResult<()> {
        self.with_session(id, |s| {
            if s.info.state != SessionState::Ready {
                return Err(SondeError::new(
                    ErrorCode::Conflict,
                    "session cannot be taken over",
                ));
            }
            s.revoked.send_replace(true);
            self.set_state(s, SessionState::InTakeover);
            Ok(())
        })
    }
    async fn end_takeover(&self, id: &str) -> SondeResult<()> {
        self.with_session(id, |s| {
            if s.info.state == SessionState::InTakeover {
                // Old leases stay revoked; new ones watch a new channel.
                s.revoked = watch::Sender::new(false);
                self.set_state(s, SessionState::Ready);
            }
            Ok(())
        })
    }
    async fn dispatch_input(&self, id: &str, event: InputEvent) -> SondeResult<()> {
        self.with_session(id, |s| {
            if s.info.state != SessionState::InTakeover {
                return Err(SondeError::new(
                    ErrorCode::Conflict,
                    "no takeover is active",
                ));
            }
            s.input.push(event);
            Ok(())
        })
    }
    async fn subscribe_frames(
        &self,
        id: &str,
        viewer: FrameViewer,
    ) -> SondeResult<broadcast::Receiver<ScreenFrame>> {
        self.with_session(id, |s| {
            Ok(match viewer {
                FrameViewer::LiveView => s.live.subscribe(),
                FrameViewer::Takeover => s.takeover.subscribe(),
            })
        })
    }
}

#[async_trait]
impl TakeoverController for MockEngine {
    async fn request(&self, req: TakeoverRequest) -> SondeResult<TakeoverTicket> {
        self.with_agent_session(&req.session_id, |_| Ok(()))?;
        let mut handoffs = lock(&self.handoffs);
        if handoffs
            .values()
            .any(|h| h.info.session_id == req.session_id && !h.info.state.is_terminal())
        {
            return Err(SondeError::new(
                ErrorCode::Conflict,
                "a takeover is already pending",
            ));
        }
        let id = new_id("take");
        let token = uuid::Uuid::new_v4().simple().to_string();
        let created_at = Utc::now();
        let expires_at = created_at + chrono::TimeDelta::minutes(10);
        let info = TakeoverInfo {
            id: id.clone(),
            session_id: req.session_id.clone(),
            state: TakeoverState::Pending,
            reason: req.reason,
            created_at,
            expires_at,
            note: None,
        };
        handoffs.insert(
            id.clone(),
            Handoff {
                info,
                ticket: Some(token.clone()),
                control: None,
            },
        );
        Ok(TakeoverTicket {
            url: self.config.takeover_url(&id, &token).into(),
            takeover_id: id,
            session_id: req.session_id,
            token: token.into(),
            expires_at,
        })
    }
    async fn info(&self, takeover_id: &str) -> SondeResult<TakeoverInfo> {
        self.with_handoff(takeover_id, |h| Ok(h.info.clone()))
    }
    async fn cancel(&self, takeover_id: &str) -> SondeResult<TakeoverInfo> {
        let (info, was_active) = self.cancel_takeover(takeover_id)?;
        if was_active {
            self.end_takeover(&info.session_id).await?;
        }
        Ok(info)
    }
    async fn redeem(&self, takeover_id: &str, token: &str) -> SondeResult<TakeoverGrant> {
        let control = uuid::Uuid::new_v4().simple().to_string();
        let info = self.with_handoff(takeover_id, |h| {
            if h.ticket.as_deref() != Some(token) {
                return Err(ticket_invalid());
            }
            h.ticket = None;
            h.control = Some(control.clone());
            h.info.state = TakeoverState::Active;
            Ok(h.info.clone())
        })?;
        self.begin_takeover(&info.session_id).await?;
        let _ = self.handoff_tx.send(TakeoverEvent::Started {
            takeover_id: info.id.clone(),
            session_id: info.session_id.clone(),
        });
        Ok(TakeoverGrant {
            takeover_id: info.id,
            session_id: info.session_id,
            reason: info.reason,
            control_token: control.into(),
            expires_at: info.expires_at,
        })
    }
    async fn input(&self, id: &str, control_token: &str, event: InputEvent) -> SondeResult<()> {
        let session_id = self.controlled_session(id, control_token)?;
        self.dispatch_input(&session_id, event).await?;
        let _ = self.handoff_tx.send(TakeoverEvent::HumanInput {
            takeover_id: id.to_owned(),
            session_id,
        });
        Ok(())
    }
    async fn frames(
        &self,
        id: &str,
        control_token: &str,
    ) -> SondeResult<broadcast::Receiver<ScreenFrame>> {
        let session_id = self.controlled_session(id, control_token)?;
        self.subscribe_frames(&session_id, FrameViewer::Takeover)
            .await
    }
    async fn finish(
        &self,
        id: &str,
        control_token: &str,
        note: Option<String>,
    ) -> SondeResult<TakeoverInfo> {
        let session_id = self.controlled_session(id, control_token)?;
        self.end_takeover(&session_id).await?;
        let info = self.with_handoff(id, |h| {
            h.info.state = TakeoverState::Finished;
            h.info.note = note.clone();
            h.control = None;
            Ok(h.info.clone())
        })?;
        let _ = self.handoff_tx.send(TakeoverEvent::Finished {
            takeover_id: id.to_owned(),
            session_id,
            note,
        });
        Ok(info)
    }
    fn subscribe(&self) -> broadcast::Receiver<TakeoverEvent> {
        self.handoff_tx.subscribe()
    }
}
