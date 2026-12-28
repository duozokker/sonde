//! The takeover state machine.
//!
//! Each takeover has a `gate`. State changes hold it exclusively for their whole
//! duration, browser calls included; input and frame subscriptions share it. So once a
//! takeover is over, none of its input is still in flight, and the session only becomes
//! free for the next takeover after `end_takeover` has completed.

use crate::token::{self, TokenHash};
use chrono::{TimeDelta, Utc};
use sonde_proto::{
    BrowserPool, ErrorCode, FrameViewer, InputEvent, ScreenFrame, SessionState, SondeConfig,
    SondeError, SondeResult, TakeoverController, TakeoverEvent, TakeoverGrant, TakeoverInfo,
    TakeoverRequest, TakeoverState, TakeoverTicket, async_trait, new_id,
};
use std::{
    collections::HashMap,
    future::Future,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};
use tokio::{
    sync::{RwLock, broadcast, watch},
    time::{Instant, sleep, sleep_until, timeout},
};

const MAX_TTL_SECS: u64 = 24 * 60 * 60;
/// Applies to the agent's reason and the human's note.
const MAX_TEXT_CHARS: usize = 2000;
/// Upper bound for one browser call, so a hung browser cannot block expiry.
const BROWSER_TIMEOUT: Duration = Duration::from_secs(20);
const EXPIRY_RETRY: Duration = Duration::from_secs(2);
/// How long `info` keeps answering for a takeover that is over.
const KEEP_FINISHED: Duration = Duration::from_secs(60 * 60);
/// `HumanInput` is sent at most this often, so mouse moves cannot push a `Finished`
/// event out of a slow subscriber's queue.
const ACTIVITY_INTERVAL: Duration = Duration::from_secs(1);

/// Production [`TakeoverController`]. Tokens exist in memory only as SHA-256 hashes.
/// Clones share their state.
#[derive(Clone)]
pub struct DefaultTakeoverController {
    inner: Arc<Inner>,
}

struct Inner {
    config: SondeConfig,
    browser: Arc<dyn BrowserPool>,
    registry: Mutex<Registry>,
    events: broadcast::Sender<TakeoverEvent>,
}

#[derive(Default)]
struct Registry {
    by_id: HashMap<String, Arc<Entry>>,
    /// The one pending or active takeover of each session.
    open: HashMap<String, Arc<Entry>>,
}

struct Entry {
    id: String,
    session_id: String,
    control_ttl: Duration,
    gate: RwLock<()>,
    state: Mutex<EntryState>,
    /// Turns `true` once, when the takeover is over.
    over: watch::Sender<bool>,
}

struct EntryState {
    info: TakeoverInfo,
    ticket: Option<TokenHash>,
    control: Option<TokenHash>,
    /// Monotonic twin of `info.expires_at`; this one decides.
    deadline: Instant,
    /// `begin_takeover` was attempted and `end_takeover` has not succeeded since.
    session_locked: bool,
    last_activity: Option<Instant>,
    ended_at: Option<Instant>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn ticket_invalid() -> SondeError {
    SondeError::new(
        ErrorCode::TicketInvalid,
        "takeover ticket or control token is invalid, used or expired",
    )
    .with_fix("Request a new takeover.")
}

fn already_open(session_id: &str) -> SondeError {
    SondeError::new(
        ErrorCode::Conflict,
        format!("session `{session_id}` already has an open takeover"),
    )
    .with_fix("Wait for its `handoff.finished` event, or cancel it first.")
}

fn checked_ttl(name: &str, secs: u64) -> SondeResult<Duration> {
    if (1..=MAX_TTL_SECS).contains(&secs) {
        Ok(Duration::from_secs(secs))
    } else {
        Err(
            SondeError::invalid(format!("{name} must be between 1 and {MAX_TTL_SECS}"))
                .with_fix(format!("Omit {name} to use the default.")),
        )
    }
}

fn wall_clock_in(ttl: Duration) -> chrono::DateTime<Utc> {
    Utc::now() + TimeDelta::from_std(ttl).unwrap_or(TimeDelta::zero())
}

async fn bounded<T>(what: &str, call: impl Future<Output = SondeResult<T>>) -> SondeResult<T> {
    timeout(BROWSER_TIMEOUT, call).await.unwrap_or_else(|_| {
        Err(SondeError::timeout(
            what,
            BROWSER_TIMEOUT.as_millis() as u64,
        ))
    })
}

/// Runs to completion even if the caller goes away, e.g. because a tab was closed
/// halfway through a state change.
async fn detached<T: Send + 'static>(
    work: impl Future<Output = SondeResult<T>> + Send + 'static,
) -> SondeResult<T> {
    tokio::spawn(work)
        .await
        .unwrap_or_else(|_| Err(SondeError::internal("takeover task failed")))
}

impl DefaultTakeoverController {
    /// Must be called inside a Tokio runtime: it starts watching `browser` for sessions
    /// that end. `config` supplies the public URL used in ticket links.
    pub fn new(config: SondeConfig, browser: Arc<dyn BrowserPool>) -> Self {
        let inner = Arc::new(Inner {
            config,
            browser,
            registry: Mutex::default(),
            events: broadcast::channel(256).0,
        });
        Inner::watch_sessions(&inner);
        Self { inner }
    }
}

impl Entry {
    fn info(&self) -> TakeoverInfo {
        lock(&self.state).info.clone()
    }

    fn authorize(&self, control_token: &str) -> SondeResult<()> {
        let s = lock(&self.state);
        let matches = s.control.as_ref().is_some_and(|h| h.matches(control_token));
        if matches && s.info.state == TakeoverState::Active && Instant::now() < s.deadline {
            Ok(())
        } else {
            Err(ticket_invalid())
        }
    }

    /// Whether this input is worth an activity event.
    fn note_activity(&self) -> bool {
        let mut s = lock(&self.state);
        let now = Instant::now();
        let due = s
            .last_activity
            .is_none_or(|t| now.duration_since(t) >= ACTIVITY_INTERVAL);
        if due {
            s.last_activity = Some(now);
        }
        due
    }
}

/// Withdraws a new takeover unless `request` got far enough to return its ticket.
struct Reservation<'a> {
    inner: &'a Inner,
    entry: &'a Arc<Entry>,
    keep: bool,
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        if !self.keep {
            self.entry.over.send_replace(true);
            let mut registry = lock(&self.inner.registry);
            registry.by_id.remove(&self.entry.id);
            registry.release_session(self.entry);
        }
    }
}

impl Registry {
    fn release_session(&mut self, entry: &Arc<Entry>) {
        if self
            .open
            .get(&entry.session_id)
            .is_some_and(|e| Arc::ptr_eq(e, entry))
        {
            self.open.remove(&entry.session_id);
        }
    }
}

impl Inner {
    fn entry(&self, id: &str) -> Option<Arc<Entry>> {
        lock(&self.registry).by_id.get(id).cloned()
    }

    fn known(&self, id: &str) -> SondeResult<Arc<Entry>> {
        self.entry(id)
            .ok_or_else(|| SondeError::not_found("takeover", id))
    }

    /// The session exists and an agent could use it right now.
    async fn check_ready(&self, session_id: &str) -> SondeResult<()> {
        match self.browser.get(session_id).await?.state {
            SessionState::Ready => Ok(()),
            SessionState::InTakeover => Err(SondeError::takeover_active(session_id)),
            _ => Err(SondeError::new(
                ErrorCode::Conflict,
                format!("session `{session_id}` is not running"),
            )
            .with_fix("Create a new session.")),
        }
    }

    async fn session_is_gone(&self, session_id: &str) -> bool {
        match bounded("session lookup", self.browser.get(session_id)).await {
            Ok(info) => info.state.is_terminal(),
            Err(e) => e.code == ErrorCode::NotFound,
        }
    }

    /// Caller holds the gate exclusively. No-op when the takeover is already over. On
    /// error the takeover stays open and its expiry task will try again.
    async fn settle(
        &self,
        entry: &Arc<Entry>,
        outcome: TakeoverState,
        note: Option<String>,
    ) -> SondeResult<TakeoverInfo> {
        let session_locked = {
            let s = lock(&entry.state);
            if s.info.state.is_terminal() {
                return Ok(s.info.clone());
            }
            s.session_locked
        };
        if session_locked {
            let ended = bounded(
                "end of takeover",
                self.browser.end_takeover(&entry.session_id),
            )
            .await;
            if let Err(e) = ended
                && !self.session_is_gone(&entry.session_id).await
            {
                return Err(e);
            }
        }
        let info = {
            let mut s = lock(&entry.state);
            s.info.state = outcome;
            s.info.note = note.clone();
            s.ticket = None;
            s.control = None;
            s.session_locked = false;
            s.ended_at = Some(Instant::now());
            s.info.clone()
        };
        entry.over.send_replace(true);
        // Before the event, so an agent reacting to it can request again at once.
        lock(&self.registry).release_session(entry);
        let (takeover_id, session_id) = (entry.id.clone(), entry.session_id.clone());
        tracing::info!(takeover_id, session_id, ?outcome, "takeover ended");
        let _ = self.events.send(if outcome == TakeoverState::Expired {
            TakeoverEvent::Expired {
                takeover_id,
                session_id,
            }
        } else {
            TakeoverEvent::Finished {
                takeover_id,
                session_id,
                note,
            }
        });
        Ok(info)
    }

    async fn expire_if_due(&self, entry: &Arc<Entry>) -> SondeResult<()> {
        let _gate = entry.gate.write().await;
        if Instant::now() < lock(&entry.state).deadline {
            return Ok(()); // Redeemed meanwhile; the control deadline has its own task.
        }
        self.settle(entry, TakeoverState::Expired, None).await?;
        Ok(())
    }

    /// Holds a strong reference: a session must be unlocked even if every controller
    /// handle has been dropped.
    fn watch_deadline(self: &Arc<Self>, entry: &Arc<Entry>) {
        let (inner, entry) = (self.clone(), entry.clone());
        let deadline = lock(&entry.state).deadline;
        tokio::spawn(async move {
            let mut over = entry.over.subscribe();
            let ended = async {
                let _ = over.wait_for(|over| *over).await;
            };
            tokio::select! {
                () = ended => return,
                () = sleep_until(deadline) => {}
            }
            while let Err(error) = inner.expire_if_due(&entry).await {
                tracing::warn!(takeover_id = entry.id, %error, "could not end expired takeover, retrying");
                sleep(EXPIRY_RETRY).await;
            }
        });
    }

    fn watch_sessions(self: &Arc<Self>) {
        let mut sessions = self.browser.subscribe();
        // Weak: `Inner` keeps the pool, and thereby this channel, alive.
        let inner = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                let ended = match sessions.recv().await {
                    Ok(info) if info.state.is_terminal() => vec![info.id],
                    Ok(_) => continue,
                    Err(broadcast::error::RecvError::Closed) => return,
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        // An end may have been missed: look at every open takeover.
                        let Some(inner) = inner.upgrade() else { return };
                        let open: Vec<String> =
                            lock(&inner.registry).open.keys().cloned().collect();
                        let mut ended = Vec::new();
                        for id in open {
                            if inner.session_is_gone(&id).await {
                                ended.push(id);
                            }
                        }
                        ended
                    }
                };
                let Some(inner) = inner.upgrade() else { return };
                for id in ended {
                    let entry = lock(&inner.registry).open.get(&id).cloned();
                    if let Some(entry) = entry {
                        let inner = inner.clone();
                        tokio::spawn(async move { inner.session_ended(&entry).await });
                    }
                }
            }
        });
    }

    async fn session_ended(&self, entry: &Arc<Entry>) {
        let _gate = entry.gate.write().await;
        // Nothing left to unlock.
        lock(&entry.state).session_locked = false;
        let _ = self.settle(entry, TakeoverState::Cancelled, None).await;
    }

    async fn redeem(
        self: &Arc<Self>,
        entry: &Arc<Entry>,
        token: &str,
    ) -> SondeResult<TakeoverGrant> {
        let _gate = entry.gate.write().await;
        let (control_token, control_hash) = token::generate()?;
        {
            let mut s = lock(&entry.state);
            let matches = s.ticket.as_ref().is_some_and(|h| h.matches(token));
            if !matches || Instant::now() >= s.deadline {
                return Err(ticket_invalid());
            }
            s.ticket = None;
            s.session_locked = true;
        }
        let begun = bounded(
            "start of takeover",
            self.browser.begin_takeover(&entry.session_id),
        )
        .await;
        if let Err(error) = begun {
            // These mean the session is not ours to unlock. After any other error it may
            // be half locked, and `settle` unlocks it.
            if matches!(
                error.code,
                ErrorCode::Conflict | ErrorCode::TakeoverActive | ErrorCode::NotFound
            ) {
                lock(&entry.state).session_locked = false;
            }
            if self
                .settle(entry, TakeoverState::Cancelled, None)
                .await
                .is_err()
            {
                lock(&entry.state).deadline = Instant::now();
                self.watch_deadline(entry);
            }
            return Err(error);
        }
        let info = {
            let mut s = lock(&entry.state);
            s.info.state = TakeoverState::Active;
            s.info.expires_at = wall_clock_in(entry.control_ttl);
            s.deadline = Instant::now() + entry.control_ttl;
            s.control = Some(control_hash);
            s.info.clone()
        };
        self.watch_deadline(entry);
        tracing::info!(
            takeover_id = entry.id,
            session_id = entry.session_id,
            "takeover started"
        );
        let _ = self.events.send(TakeoverEvent::Started {
            takeover_id: info.id.clone(),
            session_id: info.session_id.clone(),
        });
        Ok(TakeoverGrant {
            takeover_id: info.id,
            session_id: info.session_id,
            reason: info.reason,
            control_token,
            expires_at: info.expires_at,
        })
    }
}

/// Relays frames until the takeover is over. The browser's own channel may outlive it and
/// carry the next human's frames, so callers never get that channel directly.
async fn relay_frames(
    entry: Arc<Entry>,
    mut source: broadcast::Receiver<ScreenFrame>,
    sink: broadcast::Sender<ScreenFrame>,
) {
    let mut over = entry.over.subscribe();
    loop {
        let frame = tokio::select! {
            biased;
            _ = async { over.wait_for(|over| *over).await.is_ok() } => return,
            () = sink.closed() => return,
            frame = source.recv() => frame,
        };
        match frame {
            // Checked again: it may have ended while this frame arrived.
            Ok(_) if *entry.over.borrow() => return,
            Ok(frame) => {
                let _ = sink.send(frame);
            }
            Err(broadcast::error::RecvError::Lagged(_)) => {}
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}

#[async_trait]
impl TakeoverController for DefaultTakeoverController {
    async fn request(&self, req: TakeoverRequest) -> SondeResult<TakeoverTicket> {
        let inner = &self.inner;
        let ticket_ttl = checked_ttl("ticket_ttl_secs", req.ticket_ttl_secs)?;
        let control_ttl = checked_ttl("control_ttl_secs", req.control_ttl_secs)?;
        if req.reason.chars().count() > MAX_TEXT_CHARS {
            return Err(SondeError::invalid(format!(
                "reason is longer than {MAX_TEXT_CHARS} characters"
            ))
            .with_fix("Tell the human in one or two sentences what to do."));
        }
        if lock(&inner.registry).open.contains_key(&req.session_id) {
            return Err(already_open(&req.session_id));
        }
        inner.check_ready(&req.session_id).await?;

        let (token, hash) = token::generate()?;
        let id = new_id("take");
        let expires_at = wall_clock_in(ticket_ttl);
        let entry = Arc::new(Entry {
            id: id.clone(),
            session_id: req.session_id.clone(),
            control_ttl,
            gate: RwLock::new(()),
            state: Mutex::new(EntryState {
                info: TakeoverInfo {
                    id: id.clone(),
                    session_id: req.session_id.clone(),
                    state: TakeoverState::Pending,
                    reason: req.reason,
                    created_at: Utc::now(),
                    expires_at,
                    note: None,
                },
                ticket: Some(hash),
                control: None,
                deadline: Instant::now() + ticket_ttl,
                session_locked: false,
                last_activity: None,
                ended_at: None,
            }),
            over: watch::Sender::new(false),
        });
        {
            let mut registry = lock(&inner.registry);
            if registry.open.contains_key(&req.session_id) {
                return Err(already_open(&req.session_id));
            }
            registry.by_id.retain(|_, e| {
                lock(&e.state)
                    .ended_at
                    .is_none_or(|t| t.elapsed() < KEEP_FINISHED)
            });
            registry.by_id.insert(id.clone(), entry.clone());
            registry.open.insert(req.session_id.clone(), entry.clone());
        }
        let mut reservation = Reservation {
            inner,
            entry: &entry,
            keep: false,
        };
        // Again: had the session ended before the insert, nobody would cancel this.
        inner.check_ready(&req.session_id).await?;
        reservation.keep = true;
        inner.watch_deadline(&entry);
        tracing::info!(
            takeover_id = id,
            session_id = req.session_id,
            "takeover requested"
        );
        Ok(TakeoverTicket {
            url: inner.config.takeover_url(&id, token.expose()).into(),
            takeover_id: id,
            session_id: req.session_id,
            token,
            expires_at,
        })
    }

    async fn info(&self, takeover_id: &str) -> SondeResult<TakeoverInfo> {
        Ok(self.inner.known(takeover_id)?.info())
    }

    async fn cancel(&self, takeover_id: &str) -> SondeResult<TakeoverInfo> {
        let (inner, entry) = (self.inner.clone(), self.inner.known(takeover_id)?);
        detached(async move {
            let _gate = entry.gate.write().await;
            inner.settle(&entry, TakeoverState::Cancelled, None).await
        })
        .await
    }

    async fn redeem(&self, takeover_id: &str, token: &str) -> SondeResult<TakeoverGrant> {
        let inner = self.inner.clone();
        // Same answer as for a wrong token, so ids cannot be probed.
        let entry = inner.entry(takeover_id).ok_or_else(ticket_invalid)?;
        let token = token.to_owned();
        detached(async move { inner.redeem(&entry, &token).await }).await
    }

    async fn input(
        &self,
        takeover_id: &str,
        control_token: &str,
        event: InputEvent,
    ) -> SondeResult<()> {
        let entry = self.inner.entry(takeover_id).ok_or_else(ticket_invalid)?;
        let _gate = entry.gate.read().await;
        entry.authorize(control_token)?;
        let sent = self.inner.browser.dispatch_input(&entry.session_id, event);
        bounded("input", sent).await?;
        if entry.note_activity() {
            let _ = self.inner.events.send(TakeoverEvent::HumanInput {
                takeover_id: entry.id.clone(),
                session_id: entry.session_id.clone(),
            });
        }
        Ok(())
    }

    /// The receiver closes when the takeover is over.
    async fn frames(
        &self,
        takeover_id: &str,
        control_token: &str,
    ) -> SondeResult<broadcast::Receiver<ScreenFrame>> {
        let entry = self.inner.entry(takeover_id).ok_or_else(ticket_invalid)?;
        let _gate = entry.gate.read().await;
        entry.authorize(control_token)?;
        let source = self
            .inner
            .browser
            .subscribe_frames(&entry.session_id, FrameViewer::Takeover);
        let source = bounded("frame subscription", source).await?;
        // Small on purpose: a slow viewer should skip to the newest frame, not fall behind.
        let (sink, frames) = broadcast::channel(2);
        tokio::spawn(relay_frames(entry.clone(), source, sink));
        Ok(frames)
    }

    async fn finish(
        &self,
        takeover_id: &str,
        control_token: &str,
        note: Option<String>,
    ) -> SondeResult<TakeoverInfo> {
        let inner = self.inner.clone();
        let entry = inner.entry(takeover_id).ok_or_else(ticket_invalid)?;
        let control_token = control_token.to_owned();
        // Cut rather than refuse: a long note must not keep the human from finishing.
        let note = note
            .map(|n| n.trim().chars().take(MAX_TEXT_CHARS).collect::<String>())
            .filter(|n| !n.is_empty());
        detached(async move {
            let _gate = entry.gate.write().await;
            entry.authorize(&control_token)?;
            inner.settle(&entry, TakeoverState::Finished, note).await
        })
        .await
    }

    fn subscribe(&self) -> broadcast::Receiver<TakeoverEvent> {
        self.inner.events.subscribe()
    }
}
