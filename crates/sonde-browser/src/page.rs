//! One browser tab: navigation, actions and snapshots.

use crate::{
    cdp::{CdpEvent, CdpTransport, EventFilter, EventReceiver},
    input, lock, settle,
};
use futures_util::future::BoxFuture;
use serde::Deserialize;
use serde_json::{Value, json};
use sonde_proto::{
    ErrorCode, MouseButton, PageAction, PageSnapshot, SnapshotElement, SondeError, SondeResult,
    Url, Viewport,
};
use std::{
    collections::HashMap,
    fmt::Write,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::time::{Instant, sleep, timeout, timeout_at};

/// Installed on first use as `__sonde` in our isolated world.
const LIBRARY: &str = include_str!("page.js");
const WORLD: &str = "sonde";
/// What a snapshot shows, and what `find` searches.
const SNAPSHOT: Limits = Limits {
    elements: 1000,
    text: 20_000,
};
const SEARCH: Limits = Limits {
    elements: 20_000,
    text: 2_000_000,
};
const MAX_MATCHES: usize = 50;
/// A larger diff says less than the page itself.
const MAX_CHANGES: usize = 6_000;
/// For a tab that an action just opened.
const LOAD_MAX: Duration = Duration::from_secs(15);
const MAX_WAIT_MS: u64 = 120_000;
/// Encloses the key of a frame in the text from `page.js`, which keeps it out of page text.
const FRAME_MARK: char = '\u{E000}';
const MAX_FRAMES: usize = 20;
const FRAMES_MAX: Duration = Duration::from_secs(3);

#[derive(Clone, Copy)]
struct Limits {
    elements: usize,
    text: usize,
}

pub(crate) struct Tab {
    pub target: String,
    /// Unique in its session.
    pub number: u64,
    /// Our own flat CDP session on the target.
    pub cdp: String,
    pub transport: Arc<dyn CdpTransport>,
    /// Shared by all tabs of a session.
    pub refs: Arc<Refs>,
    /// The page asked for a file since this was last cleared.
    pub wants_file: AtomicBool,
    /// Frames that hold elements with these refs. All others are in the main frame's reach.
    owners: Mutex<HashMap<u64, Arc<Frame>>>,
    /// CDP sessions of frames by frame id.
    frame_sessions: Mutex<HashMap<String, String>>,
    /// What the agent last saw here.
    shown: Mutex<Option<Shown>>,
}

struct Shown {
    /// Changes with the document.
    loader: Value,
    text: String,
}

/// A frame of another origin. The page script of its parent cannot look inside.
struct Frame {
    id: String,
    cdp: String,
    parent: Option<Arc<Frame>>,
    /// Names the `<iframe>` to the page script of the parent.
    key: String,
}

/// Counts out refs, so that none is used twice in a session.
#[derive(Default)]
pub(crate) struct Refs(AtomicU64);

impl Refs {
    /// Set `n` numbers aside and return the first. If the answer of the page script gets
    /// lost, they stay unused: some element may bear them by now.
    fn reserve(&self, n: usize) -> u64 {
        self.0.fetch_add(n as u64, Ordering::Relaxed) + 1
    }
    /// Give back those from `next` on. Snapshots of a session never overlap.
    fn give_back(&self, first: u64, n: usize, next: u64) {
        let end = first + n as u64;
        if (first..=end).contains(&next) {
            let _ =
                self.0
                    .compare_exchange(end - 1, next - 1, Ordering::Relaxed, Ordering::Relaxed);
        }
    }
}

/// Answer of `snapshot` in `page.js`.
#[derive(Deserialize)]
struct Outline {
    url: String,
    title: String,
    text: String,
    elements: Vec<SnapshotElement>,
    #[serde(default)]
    truncated: bool,
    #[serde(default)]
    next: u64,
}

/// What is left for reading frames of other origins.
struct Budget {
    frames: usize,
    until: Instant,
}
impl Budget {
    fn new() -> Self {
        Self {
            frames: MAX_FRAMES,
            until: Instant::now() + FRAMES_MAX,
        }
    }
}

/// Whether an element is changing its place.
enum Motion {
    None,
    /// A CSS animation that is over in a few seconds.
    Ending,
    Endless,
}

/// Lets go of the mouse button even if the action is aborted.
struct Held<'a>(Option<&'a Tab>, (f64, f64));
impl Drop for Held<'_> {
    fn drop(&mut self) {
        if let (Some(tab), Ok(rt)) = (self.0, tokio::runtime::Handle::try_current()) {
            let (transport, cdp, (x, y)) = (tab.transport.clone(), tab.cdp.clone(), self.1);
            rt.spawn(async move {
                let (method, up) = input::mouse("mouseReleased", x, y, MouseButton::Left, 1);
                let _ = transport.call(Some(&cdp), method, up).await;
                let off = json!({"enabled": false});
                let _ = transport
                    .call(Some(&cdp), "Input.setInterceptDrags", off)
                    .await;
            });
        }
    }
}

pub(crate) async fn attach(transport: &Arc<dyn CdpTransport>, target: &str) -> SondeResult<String> {
    let attached = transport
        .call(
            None,
            "Target.attachToTarget",
            json!({"targetId": target, "flatten": true}),
        )
        .await?;
    str_field(&attached, "sessionId").map(str::to_owned)
}

pub(crate) fn str_field<'a>(v: &'a Value, key: &str) -> SondeResult<&'a str> {
    v[key]
        .as_str()
        .ok_or_else(|| SondeError::internal(format!("DevTools reply lacks `{key}`")))
}

/// Answer a native dialog, which would otherwise freeze its page.
pub(crate) async fn dismiss_dialog(transport: &dyn CdpTransport, ev: &CdpEvent) {
    // Refusing `beforeunload` would block navigation.
    let accept = ev.params["type"] == "beforeunload";
    answer_dialog(transport, ev, accept, None).await;
}

pub(crate) async fn answer_dialog(
    transport: &dyn CdpTransport,
    ev: &CdpEvent,
    accept: bool,
    text: Option<&str>,
) {
    let mut answer = json!({ "accept": accept });
    if let Some(text) = text {
        answer["promptText"] = text.into();
    }
    let _ = transport
        .call(ev.session.as_deref(), "Page.handleJavaScriptDialog", answer)
        .await;
}

fn net_error(text: &str) -> SondeError {
    // `text` is Chromium's constant, e.g. net::ERR_CONNECTION_REFUSED.
    let code = match text {
        "net::ERR_NAME_NOT_RESOLVED" => ErrorCode::DnsFailed,
        "net::ERR_TIMED_OUT" | "net::ERR_CONNECTION_TIMED_OUT" => ErrorCode::Timeout,
        "net::ERR_ABORTED" => {
            return SondeError::invalid("the URL is a download or has no content")
                .with_fix("Fetch it over HTTP instead of opening it in a browser.");
        }
        t if t.contains("PROXY") => ErrorCode::ProxyFailed,
        _ => ErrorCode::ConnectFailed,
    };
    let e = SondeError::new(code, format!("navigation failed: {text}"));
    if text == "net::ERR_TUNNEL_CONNECTION_FAILED" {
        return e.with_fix(
            "The host is unreachable, or a private address that this server refuses to open.",
        );
    }
    e
}

/// Turn the static error names of `page.js` into errors.
fn check(result: Value, r: &str) -> SondeResult<Value> {
    let Some(error) = result["error"].as_str() else {
        return Ok(result);
    };
    Err(match error {
        "stale" => stale(r),
        "hidden" => SondeError::new(ErrorCode::Conflict, "the element is not visible")
            .with_fix("Open whatever contains it, then take a new snapshot."),
        "covered" => covered(&result),
        "one_file" => SondeError::invalid("this field takes a single file"),
        "disabled" => SondeError::new(ErrorCode::Conflict, "the element is disabled"),
        "not_fillable" => {
            SondeError::invalid("the element takes no text").with_fix("Use click or select for it.")
        }
        "not_select" => {
            SondeError::invalid("the element is not a <select>").with_fix("Use click instead.")
        }
        "no_option" => SondeError::invalid("no option has this value or label"),
        "bad_value" => SondeError::invalid("the field rejects this value")
            .with_fix("Use its native format, e.g. 2026-01-31 for a date."),
        _ => SondeError::internal("unexpected page script result"),
    })
}

fn stale(r: &str) -> SondeError {
    SondeError::not_found("element", r)
        .with_fix("It is no longer on the page. Take a new snapshot and use a ref from it.")
}

fn covered(by: &Value) -> SondeError {
    let mut message = String::from("another element covers this one: <");
    message.push_str(by["tag"].as_str().unwrap_or("element"));
    if let Some(role) = by["role"].as_str() {
        let _ = write!(message, " role={role}");
    }
    message.push('>');
    let inside: Vec<_> = by["refs"].as_array().into_iter().flatten().collect();
    let inside: Vec<_> = inside.iter().filter_map(|v| v.as_str()).collect();
    let fix = if inside.is_empty() {
        "Take a new snapshot, then close the dialog or banner on top of it.".to_owned()
    } else {
        let _ = write!(message, " with {}", inside.join(", "));
        format!("Close it first, perhaps with {}.", inside.join(" or "))
    };
    SondeError::new(ErrorCode::Conflict, message).with_fix(fix)
}

fn check_ref(r: &str) -> SondeResult<u64> {
    let digits = r
        .strip_prefix('e')
        .filter(|n| (1..=12).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit()));
    digits.and_then(|n| n.parse().ok()).ok_or_else(|| {
        SondeError::invalid("malformed element ref")
            .with_fix("Use a ref from the snapshot, e.g. e12.")
    })
}

fn point(v: &Value) -> SondeResult<(f64, f64)> {
    match (v["x"].as_f64(), v["y"].as_f64()) {
        (Some(x), Some(y)) => Ok((x, y)),
        _ => Err(SondeError::internal("unexpected page script result")),
    }
}

/// How `new` differs from `old`, if that is worth more than `new` itself.
fn changes(old: &str, new: &str) -> Option<String> {
    if old == new {
        return Some(String::new());
    }
    let diff = similar::TextDiff::configure()
        .timeout(Duration::from_millis(200))
        .diff_lines(old, new);
    let text = diff
        .unified_diff()
        .context_radius(1)
        .missing_newline_hint(false)
        .to_string();
    (text.len() <= MAX_CHANGES && text.len() < new.len() / 2).then_some(text)
}

/// The part of `line` around `needle`, which is in lower case.
fn excerpt<'a>(line: &'a str, needle: &str) -> Option<&'a str> {
    const BEFORE: usize = 150;
    const AFTER: usize = 350;
    // Only close to the place in `line` where lower case has another length.
    let at = line.to_lowercase().find(needle)?;
    let start = line.floor_char_boundary(at.saturating_sub(BEFORE));
    let end = line.ceil_char_boundary((at + needle.len() + AFTER).min(line.len()));
    Some(line.get(start..end).unwrap_or(line))
}

/// JSON is valid JavaScript, so this quotes any text safely.
fn quote(s: &str) -> String {
    Value::from(s).to_string()
}

pub(crate) fn is_lost_context(e: &SondeError) -> bool {
    e.code == ErrorCode::Internal
        && ["context", "No frame", "navigated or closed"]
            .iter()
            .any(|s| e.message.contains(s))
}

impl Tab {
    pub async fn open(
        transport: Arc<dyn CdpTransport>,
        target: &str,
        viewport: Viewport,
    ) -> SondeResult<Self> {
        let cdp = attach(&transport, target).await?;
        let tab = Self {
            target: target.to_owned(),
            number: 1,
            cdp,
            transport,
            refs: Arc::default(),
            wants_file: AtomicBool::default(),
            owners: Mutex::default(),
            frame_sessions: Mutex::default(),
            shown: Mutex::default(),
        };
        // Runtime stays off: pages can detect it.
        tokio::try_join!(
            tab.call("Page.enable", json!({})),
            tab.call("Page.setLifecycleEventsEnabled", json!({"enabled": true})),
            tab.call(
                "Emulation.setDeviceMetricsOverride",
                json!({"width": viewport.width, "height": viewport.height,
                       "deviceScaleFactor": 1, "mobile": false}),
            ),
            tab.call(
                "Page.setInterceptFileChooserDialog",
                json!({"enabled": true})
            ),
            // Only to know when requests end, so keep no bodies.
            tab.call(
                "Network.enable",
                json!({"maxTotalBufferSize": 100_000, "maxResourceBufferSize": 10_000})
            ),
        )?;
        Ok(tab)
    }

    pub fn id(&self) -> String {
        format!("t{}", self.number)
    }

    pub async fn call(&self, method: &'static str, params: Value) -> SondeResult<Value> {
        self.transport.call(Some(&self.cdp), method, params).await
    }
    async fn send(&self, (method, params): (&'static str, Value)) -> SondeResult<()> {
        self.call(method, params).await.map(drop)
    }
    fn events(&self, methods: &'static [&'static str]) -> EventReceiver {
        self.transport.subscribe(EventFilter {
            session: Some(self.cdp.clone()),
            methods,
        })
    }

    pub async fn main_frame(&self) -> SondeResult<String> {
        let tree = self.call("Page.getFrameTree", json!({})).await?;
        str_field(&tree["frameTree"]["frame"], "id").map(str::to_owned)
    }

    /// Call into `page.js`, e.g. `html()`. Retries while the page is replaced.
    pub async fn library(&self, call: &str) -> SondeResult<Value> {
        let mut result = self.script(None, call, true).await?;
        Ok(result["value"].take())
    }

    /// Call into the `page.js` of a frame; `None` is the main frame. Returns a DevTools
    /// object with either the `value` or, for elements, an `objectId`.
    async fn script(
        &self,
        frame: Option<&Frame>,
        call: &str,
        by_value: bool,
    ) -> SondeResult<Value> {
        let expression = format!("(globalThis.__sonde ??= ({LIBRARY})()).{call}");
        // A main frame is always there again; others may be gone for good.
        let attempts = if frame.is_some() { 1 } else { 5 };
        let mut attempt = 0;
        loop {
            let result = async {
                let (cdp, id) = match frame {
                    Some(f) => (&f.cdp, f.id.clone()),
                    None => (&self.cdp, self.main_frame().await?),
                };
                let call = |method, params| self.transport.call(Some(cdp), method, params);
                let world = json!({"frameId": id, "worldName": WORLD});
                let world = call("Page.createIsolatedWorld", world).await?;
                call(
                    "Runtime.evaluate",
                    json!({
                        "expression": expression,
                        "contextId": world["executionContextId"],
                        "returnByValue": by_value,
                        "awaitPromise": true,
                        "objectGroup": WORLD,
                    }),
                )
                .await
            }
            .await;
            match result {
                Ok(mut v) if v.get("exceptionDetails").is_none() => return Ok(v["result"].take()),
                Ok(_) => return Err(SondeError::internal("the page script failed")),
                Err(e) if is_lost_context(&e) && attempt < attempts => attempt += 1,
                Err(e) => return Err(e),
            }
            sleep(Duration::from_millis(100 * attempt)).await;
        }
    }

    // ---- frames of other origins ----

    async fn enter(&self, parent: Option<Arc<Frame>>, key: &str) -> SondeResult<Arc<Frame>> {
        let call = format!("frame({})", quote(key));
        let handle = self.script(parent.as_deref(), &call, false).await?;
        let within = parent.as_ref().map_or(&self.cdp, |p| &p.cdp);
        let object = json!({"objectId": str_field(&handle, "objectId")?});
        let node = self
            .transport
            .call(Some(within), "DOM.describeNode", object)
            .await?;
        let id = str_field(&node["node"], "frameId")?.to_owned();
        let known = lock(&self.frame_sessions).get(&id).cloned();
        let cdp = match known {
            Some(cdp) => cdp,
            None => {
                // A frame of another site has its own process and target, named like the frame.
                let filter = json!({"filter": [{"type": "iframe"}]});
                let all = self
                    .transport
                    .call(None, "Target.getTargets", filter)
                    .await?;
                let mut targets = all["targetInfos"].as_array().into_iter().flatten();
                let cdp = if targets.any(|t| t["targetId"] == id.as_str()) {
                    attach(&self.transport, &id).await?
                } else {
                    within.clone()
                };
                lock(&self.frame_sessions).insert(id.clone(), cdp.clone());
                cdp
            }
        };
        Ok(Arc::new(Frame {
            id,
            cdp,
            parent,
            key: key.to_owned(),
        }))
    }

    /// Navigation can move a frame to another process.
    fn forget_session(&self, frame: &Frame) {
        lock(&self.frame_sessions).remove(&frame.id);
    }

    /// The outline of a frame including the frames in it.
    fn outline<'a>(
        &'a self,
        frame: Option<Arc<Frame>>,
        limits: Limits,
        budget: &'a mut Budget,
    ) -> BoxFuture<'a, SondeResult<Outline>> {
        Box::pin(async move {
            let first = self.refs.reserve(limits.elements);
            let call = format!("snapshot({first}, {}, {})", limits.elements, limits.text);
            let mut raw = self.script(frame.as_deref(), &call, true).await?;
            let mut page: Outline = serde_json::from_value(raw["value"].take())
                .map_err(|_| SondeError::internal("unexpected page script result"))?;
            self.refs.give_back(first, limits.elements, page.next);
            if let Some(f) = &frame {
                let refs = page
                    .elements
                    .iter()
                    .filter_map(|e| check_ref(&e.r#ref).ok());
                lock(&self.owners).extend(refs.map(|r| (r, f.clone())));
            }
            let text = std::mem::take(&mut page.text);
            for (i, part) in text.split(FRAME_MARK).enumerate() {
                if i % 2 == 0 {
                    page.text.push_str(part);
                    continue;
                }
                match self.inner(frame.clone(), part, limits, budget).await {
                    Some(inner) => {
                        page.text.push_str(&inner.text);
                        page.elements.extend(inner.elements);
                        page.truncated |= inner.truncated;
                    }
                    None => page.text.push_str("[embedded frame]"),
                }
            }
            Ok(page)
        })
    }

    async fn inner(
        &self,
        parent: Option<Arc<Frame>>,
        key: &str,
        limits: Limits,
        budget: &mut Budget,
    ) -> Option<Outline> {
        budget.frames = budget.frames.checked_sub(1)?;
        let until = budget.until;
        let work = async {
            let frame = self.enter(parent, key).await?;
            let page = self.outline(Some(frame.clone()), limits, budget).await;
            page.inspect_err(|_| self.forget_session(&frame))
        };
        timeout_at(until, work).await.ok()?.ok()
    }

    /// Call into the `page.js` of every frame, up to one that answers `true`. Returns
    /// `false` if some could not be reached.
    fn everywhere<'a>(
        &'a self,
        frame: Option<Arc<Frame>>,
        call: &'a str,
        results: &'a mut Vec<Value>,
        budget: &'a mut Budget,
    ) -> BoxFuture<'a, SondeResult<bool>> {
        Box::pin(async move {
            let mut done = self.script(frame.as_deref(), call, true).await?;
            results.push(done["value"].take());
            let inner = self.script(frame.as_deref(), "otherFrames()", true).await?;
            let mut all = true;
            for key in inner["value"].as_array().into_iter().flatten() {
                if results.last() == Some(&Value::Bool(true)) {
                    break;
                }
                if budget.frames == 0 || Instant::now() > budget.until {
                    return Ok(false);
                }
                let until = budget.until;
                budget.frames -= 1;
                let key = key.as_str().unwrap_or_default();
                let visit = async {
                    let inner = self.enter(frame.clone(), key).await?;
                    self.everywhere(Some(inner.clone()), call, results, budget)
                        .await
                        .inspect_err(|_| self.forget_session(&inner))
                };
                // One frame that hangs must not hold up the others.
                all &= matches!(timeout_at(until, visit).await, Ok(Ok(true)));
            }
            Ok(all)
        })
    }

    /// Empty the password and code fields of all frames. `false` if some may be left.
    pub async fn scrub(&self) -> SondeResult<bool> {
        // More than for reading: a tab with a frame left out is closed.
        let mut budget = Budget {
            frames: 200,
            ..Budget::new()
        };
        self.everywhere(None, "scrub()", &mut Vec::new(), &mut budget)
            .await
    }

    /// Call into the `page.js` of the frame that holds the element.
    async fn on(&self, r: &str, call: &str) -> SondeResult<(Option<Arc<Frame>>, Value)> {
        let frame = lock(&self.owners).get(&check_ref(r)?).cloned();
        match self.script(frame.as_deref(), call, true).await {
            Ok(mut v) => Ok((frame, check(v["value"].take(), r)?)),
            // The frame went away or shows another page.
            Err(e) if frame.is_some() && e.code == ErrorCode::Internal => Err(stale(r)),
            Err(e) => Err(e),
        }
    }

    // ---- actions ----

    /// Wait until the page has reacted to an action.
    async fn settle(&self, events: &mut EventReceiver, frame: String, loading: bool) {
        let mut activity = settle::Activity::new(frame, loading, Instant::now());
        while Instant::now() < activity.until() {
            let Ok(Some(ev)) = timeout_at(activity.until(), events.recv()).await else {
                break;
            };
            if ev.method == "Page.fileChooserOpened" {
                self.wants_file.store(true, Ordering::Relaxed);
            }
            activity.on(&ev, Instant::now());
        }
        self.rendered().await;
    }

    /// Late rendering by scripts. Best effort: the page may be busy or gone.
    async fn rendered(&self) {
        let _ = timeout(Duration::from_secs(3), self.library("quiet(100, 1500)")).await;
    }

    pub async fn navigate(&self, url: &Url) -> SondeResult<Value> {
        let done = self
            .call("Page.navigate", json!({"url": url.as_str()}))
            .await?;
        match done["errorText"].as_str().filter(|t| !t.is_empty()) {
            Some(text) => Err(net_error(text)),
            None => Ok(done),
        }
    }

    async fn history(&self, step: i64) -> SondeResult<()> {
        let h = self.call("Page.getNavigationHistory", json!({})).await?;
        let index = h["currentIndex"].as_i64().unwrap_or(0) + step;
        let entry = usize::try_from(index)
            .ok()
            .and_then(|i| h["entries"].get(i))
            .ok_or_else(|| {
                SondeError::new(ErrorCode::Conflict, "there is no page in that direction")
            })?;
        self.call(
            "Page.navigateToHistoryEntry",
            json!({"entryId": entry["id"]}),
        )
        .await
        .map(drop)
    }

    /// Where to point the mouse for this element, once it rests and nothing covers it.
    async fn locate(&self, r: &str) -> SondeResult<(f64, f64)> {
        // Give animations and overlays a moment to clear.
        let start = Instant::now();
        let end = start + Duration::from_secs(2);
        loop {
            match self.locate_once(r).await {
                // Some elements never rest; then their current place has to do.
                Ok((_, Motion::Endless)) if Instant::now() < end => {}
                Ok((_, Motion::Ending)) if start.elapsed() < Duration::from_secs(8) => {}
                Err(e) if e.code == ErrorCode::Conflict && Instant::now() < end => {
                    sleep(Duration::from_millis(100)).await;
                }
                other => return other.map(|(at, _)| at),
            }
        }
    }

    async fn locate_once(&self, r: &str) -> SondeResult<((f64, f64), Motion)> {
        let (mut frame, found) = self.on(r, &format!("locate({})", quote(r))).await?;
        let mut at = point(&found)?;
        while let Some(inner) = frame {
            let call = format!("locateInFrame({}, {}, {})", quote(&inner.key), at.0, at.1);
            let mut outer = self.script(inner.parent.as_deref(), &call, true).await?;
            at = point(&check(outer["value"].take(), r)?)?;
            frame = inner.parent.clone();
        }
        let motion = match (&found["moving"], &found["ends"]) {
            (Value::Bool(true), Value::Bool(true)) => Motion::Ending,
            (Value::Bool(true), _) => Motion::Endless,
            _ => Motion::None,
        };
        Ok((at, motion))
    }

    async fn hover(&self, r: &str) -> SondeResult<(f64, f64)> {
        let (x, y) = self.locate(r).await?;
        self.send(input::mouse("mouseMoved", x, y, MouseButton::None, 0))
            .await?;
        Ok((x, y))
    }

    async fn click(&self, r: &str) -> SondeResult<()> {
        let (x, y) = self.hover(r).await?;
        // Sent back to back, so an abort cannot leave the button held down.
        tokio::try_join!(
            self.send(input::mouse("mousePressed", x, y, MouseButton::Left, 1)),
            self.send(input::mouse("mouseReleased", x, y, MouseButton::Left, 1)),
        )?;
        Ok(())
    }

    /// Works for pages that follow the mouse and for HTML drag and drop. The latter would
    /// start a drag of the desktop, so it is intercepted and played through DevTools.
    async fn drag(&self, r: &str, to: &str) -> SondeResult<()> {
        // A press on selected text would drag that text.
        self.library("unselect()").await?;
        let from = self.hover(r).await?;
        let mut started = self.events(&["Input.dragIntercepted"]);
        self.call("Input.setInterceptDrags", json!({"enabled": true}))
            .await?;
        let mut held = Held(Some(self), from);
        let moved = |x, y| self.send(input::mouse("mouseMoved", x, y, MouseButton::Left, 0));
        self.send(input::mouse(
            "mousePressed",
            from.0,
            from.1,
            MouseButton::Left,
            1,
        ))
        .await?;
        // A drag begins after a few pixels.
        for step in [4.0, 8.0] {
            moved(from.0 + step, from.1 + step).await?;
        }
        let data = timeout(Duration::from_millis(200), started.recv()).await;
        let (x, y) = self.locate(to).await?;
        if let Ok(Some(ev)) = data {
            for kind in ["dragEnter", "dragOver", "drop"] {
                let event = json!({"type": kind, "x": x, "y": y, "data": ev.params["data"]});
                self.call("Input.dispatchDragEvent", event).await?;
            }
            // The drop has ended it; there is no button left to release.
            held.0 = None;
            self.call("Input.setInterceptDrags", json!({"enabled": false}))
                .await?;
        } else {
            for step in 1..=5 {
                let part = f64::from(step) / 5.0;
                moved(from.0 + (x - from.0) * part, from.1 + (y - from.1) * part).await?;
            }
            held.1 = (x, y);
        }
        Ok(())
    }

    /// `files` are absolute paths that the session has checked.
    async fn upload(&self, r: &str, files: &[String]) -> SondeResult<()> {
        let call = format!("checkFiles({}, {})", quote(r), files.len());
        let (frame, found) = self.on(r, &call).await?;
        let (cdp, mut target) = if found["direct"] == true {
            let call = format!("fileField({})", quote(r));
            let field = self.script(frame.as_deref(), &call, false).await?;
            let cdp = frame.as_ref().map_or(&self.cdp, |f| &f.cdp);
            (cdp, json!({"objectId": str_field(&field, "objectId")?}))
        } else {
            // A button whose script opens the dialog of a hidden field.
            let mut opened = self.events(&["Page.fileChooserOpened"]);
            self.click(r).await?;
            let ev = timeout(Duration::from_secs(3), opened.recv()).await;
            let ev = ev.ok().flatten().map(|e| e.params);
            let node = ev.as_ref().map(|p| p["backendNodeId"].clone());
            let node = node.filter(|n| !n.is_null()).ok_or_else(|| {
                SondeError::invalid("this element does not ask for a file").with_fix(
                    "Use the ref of a file field, or of the button that opens the file dialog.",
                )
            })?;
            if files.len() > 1 && ev.is_some_and(|p| p["mode"] == "selectSingle") {
                return Err(SondeError::invalid("this field takes a single file"));
            }
            (&self.cdp, json!({"backendNodeId": node}))
        };
        target["files"] = json!(files);
        self.transport
            .call(Some(cdp), "DOM.setFileInputFiles", target)
            .await
            .map(drop)
    }

    async fn fill(&self, r: &str, text: &str) -> SondeResult<()> {
        let call = format!("fill({}, {})", quote(r), quote(text));
        let (_, next) = self.on(r, &call).await?;
        if next["type"] == true {
            self.send(input::insert_text(text)).await?;
        }
        Ok(())
    }

    async fn press(&self, chord: &str) -> SondeResult<()> {
        let c = input::parse_chord(chord)?;
        tokio::try_join!(
            self.send(input::key(true, &c.key, &c.code, c.modifiers)),
            self.send(input::key(false, &c.key, &c.code, c.modifiers)),
        )?;
        Ok(())
    }

    async fn wait_for(&self, text: Option<&str>, timeout_ms: u64) -> SondeResult<()> {
        let limit = Duration::from_millis(timeout_ms.min(MAX_WAIT_MS));
        let Some(text) = text else {
            sleep(limit).await;
            return Ok(());
        };
        let call = format!("hasText({})", quote(text));
        timeout(limit, async {
            loop {
                let (mut found, mut budget) = (Vec::new(), Budget::new());
                self.everywhere(None, &call, &mut found, &mut budget)
                    .await?;
                if found.contains(&Value::Bool(true)) {
                    return Ok(());
                }
                sleep(Duration::from_millis(150)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            Err(SondeError::timeout("waiting for the text", timeout_ms)
                .with_fix("Take a snapshot to see what the page shows instead."))
        })
    }

    async fn evaluate(&self, expression: &str) -> SondeResult<Value> {
        let mut v = self
            .call(
                "Runtime.evaluate",
                json!({
                    "expression": expression,
                    "returnByValue": true,
                    "awaitPromise": true,
                    "userGesture": true,
                    "replMode": true,
                }),
            )
            .await?;
        if let Some(d) = v.get("exceptionDetails") {
            return Err(script_error(d));
        }
        Ok(v["result"]["value"].take())
    }

    /// Run one action and wait for its effect. Returns the value of an `Evaluate`.
    pub async fn perform(&self, action: &PageAction) -> SondeResult<Option<Value>> {
        let frame = self.main_frame().await?;
        let mut events = self.events(settle::EVENTS);
        let mut loading = false;
        let mut value = None;
        match action {
            PageAction::Navigate { url } => {
                // Without a loader it stayed in the same document.
                loading = self.navigate(url).await?["loaderId"].is_string();
            }
            PageAction::Click { r#ref } => self.click(r#ref).await?,
            PageAction::Fill { r#ref, text } => self.fill(r#ref, text.expose()).await?,
            PageAction::Select { r#ref, value } => {
                let call = format!("select({}, {})", quote(r#ref), quote(value));
                self.on(r#ref, &call).await?;
            }
            PageAction::Hover { r#ref } => self.hover(r#ref).await.map(drop)?,
            PageAction::Drag { r#ref, to } => self.drag(r#ref, to).await?,
            PageAction::Upload { r#ref, files } => self.upload(r#ref, files).await?,
            PageAction::Press { key } => self.press(key).await?,
            PageAction::Scroll { delta_x, delta_y } => {
                let at = self.library("centre()").await?;
                let (x, y) = (at["x"].as_f64(), at["y"].as_f64());
                let (x, y) = (x.unwrap_or(1.0), y.unwrap_or(1.0));
                self.send(input::wheel(x, y, *delta_x, *delta_y)).await?;
            }
            PageAction::WaitFor { text, timeout_ms } => {
                self.wait_for(text.as_deref(), *timeout_ms).await?;
                self.rendered().await;
                return Ok(None);
            }
            PageAction::Evaluate { expression } => {
                value = Some(self.evaluate(expression).await?);
            }
            PageAction::Back => self.history(-1).await?,
            PageAction::Forward => self.history(1).await?,
            PageAction::Reload => self.call("Page.reload", json!({})).await.map(drop)?,
            // The session handles what concerns more than the page.
            PageAction::Snapshot
            | PageAction::Find { .. }
            | PageAction::AnswerDialog { .. }
            | PageAction::ListTabs
            | PageAction::SwitchTab { .. }
            | PageAction::CloseTab { .. } => return Ok(None),
        }
        self.settle(&mut events, frame, loading).await;
        if matches!(action, PageAction::Upload { .. }) {
            self.wants_file.store(false, Ordering::Relaxed);
        }
        Ok(value)
    }

    /// For a tab that an action just opened.
    pub async fn wait_ready(&self) {
        let ready = async {
            while self.library("ready()").await.is_ok_and(|s| s != "complete") {
                sleep(Duration::from_millis(100)).await;
            }
        };
        let _ = timeout(LOAD_MAX, ready).await;
    }

    /// `compare`: also say what changed since the last snapshot of this document.
    pub async fn snapshot(&self, compare: bool) -> SondeResult<PageSnapshot> {
        let tree = self.call("Page.getFrameTree", json!({})).await?;
        let loader = tree["frameTree"]["frame"]["loaderId"].clone();
        if lock(&self.shown)
            .as_ref()
            .is_some_and(|s| s.loader != loader)
        {
            lock(&self.owners).clear();
        }
        let mut page = self.outline(None, SNAPSHOT, &mut Budget::new()).await?;
        if page.truncated || page.text.len() > SNAPSHOT.text {
            let cut = page.text.floor_char_boundary(SNAPSHOT.text);
            page.text.truncate(cut);
            page.text
                .push_str("\n[truncated: find searches the whole page]");
        }
        let mut shown = lock(&self.shown);
        let changes = shown
            .as_ref()
            .filter(|s| compare && s.loader == loader)
            .and_then(|s| changes(&s.text, &page.text));
        *shown = Some(Shown {
            loader,
            text: page.text.clone(),
        });
        Ok(PageSnapshot {
            url: page.url,
            title: page.title,
            text: page.text,
            elements: page.elements,
            changes,
            ..PageSnapshot::default()
        })
    }

    /// The next snapshot has nothing to compare with.
    pub fn forget_shown(&self) {
        *lock(&self.shown) = None;
    }

    /// Lines of the whole page that contain `wanted`.
    pub async fn find(&self, wanted: &str) -> SondeResult<PageSnapshot> {
        let needle = wanted.split_whitespace().collect::<Vec<_>>().join(" ");
        if needle.is_empty() {
            return Err(SondeError::invalid("find needs a text"));
        }
        let needle = needle.to_lowercase();
        let page = self.outline(None, SEARCH, &mut Budget::new()).await?;
        let mut lines: Vec<&str> = page
            .text
            .lines()
            .filter_map(|l| excerpt(l, &needle))
            .collect();
        let more = lines.len().saturating_sub(MAX_MATCHES);
        lines.truncate(MAX_MATCHES);
        let mut text = lines.join("\n");
        let elements = page.elements.into_iter();
        let elements = elements
            .filter(|e| text.contains(&format!("[{} ", e.r#ref)))
            .collect();
        if more > 0 {
            let _ = write!(text, "\n[{more} more matching lines]");
        }
        Ok(PageSnapshot {
            url: page.url,
            title: page.title,
            text,
            elements,
            ..PageSnapshot::default()
        })
    }

    /// Address and title without a look at the page.
    pub async fn about(&self) -> SondeResult<(String, String)> {
        let id = json!({"targetId": self.target});
        let info = self
            .transport
            .call(None, "Target.getTargetInfo", id)
            .await?;
        let field = |k: &str| info["targetInfo"][k].as_str().unwrap_or("").to_owned();
        Ok((field("url"), field("title")))
    }

    /// Base64 PNG of the viewport.
    pub async fn screenshot(&self) -> SondeResult<String> {
        let mut shot = self
            .call("Page.captureScreenshot", json!({"format": "png"}))
            .await?;
        match shot["data"].take() {
            Value::String(s) => Ok(s),
            _ => Err(SondeError::internal("the screenshot is empty")),
        }
    }
}

/// An exception can carry page text, so only its built-in class and position are kept.
fn script_error(details: &Value) -> SondeError {
    const KNOWN: [&str; 7] = [
        "SyntaxError",
        "ReferenceError",
        "TypeError",
        "RangeError",
        "DOMException",
        "EvalError",
        "URIError",
    ];
    let class = details["exception"]["className"].as_str().unwrap_or("");
    let class = KNOWN.iter().find(|k| **k == class).unwrap_or(&"an error");
    let line = details["lineNumber"].as_u64().unwrap_or(0) + 1;
    let column = details["columnNumber"].as_u64().unwrap_or(0) + 1;
    SondeError::invalid(format!(
        "the expression threw {class} at line {line}, column {column}"
    ))
    .with_fix("Catch the error in the expression and return its message to read it.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn refs_are_validated_before_they_reach_a_script() {
        for ok in ["e1", "e400"] {
            check_ref(ok).unwrap();
        }
        for bad in ["", "e", "1", "e1x", "e-1", "e1234567890123", "e1);alert(1"] {
            assert!(check_ref(bad).is_err(), "{bad}");
        }
        assert_eq!(quote("a\"b\n"), r#""a\"b\n""#);
    }

    #[test]
    fn changes_are_short_or_left_out() {
        let page: String = (0..200).map(|i| format!("line {i}\n")).collect();
        assert_eq!(changes(&page, &page).as_deref(), Some(""));
        let new = page.replace("line 7\n", "line seven\n");
        let diff = changes(&page, &new).unwrap();
        assert!(diff.contains("-line 7\n+line seven\n"), "{diff}");
        assert_eq!(changes(&page, "something else"), None);
    }

    #[test]
    fn long_lines_are_cut_around_the_match() {
        let line = format!("{}Needle{}", "ä".repeat(500), "ö".repeat(500));
        let part = excerpt(&line, "needle").unwrap();
        assert!(part.contains("Needle") && part.len() < 600);
        assert_eq!(excerpt("short Needle", "needle"), Some("short Needle"));
        assert_eq!(excerpt("nothing", "needle"), None);
    }

    proptest! {
        /// Lost answers waste numbers but never repeat one.
        #[test]
        fn numbers_are_handed_out_once(rounds in prop::collection::vec((1usize..50, 0usize..50, any::<bool>()), 1..40)) {
            let refs = Refs::default();
            let mut seen = std::collections::HashSet::new();
            for (n, used, lost) in rounds {
                let first = refs.reserve(n);
                let used = used.min(n) as u64;
                for r in first..first + used {
                    prop_assert!(seen.insert(r));
                }
                if !lost {
                    refs.give_back(first, n, first + used);
                }
            }
        }

        #[test]
        fn every_new_line_is_in_the_changes(old in "[ab\n]{0,80}", new in "[abc\n]{0,80}") {
            if let Some(diff) = changes(&old, &new) {
                let kept: Vec<_> = old.lines().collect();
                for line in new.lines().filter(|l| !kept.contains(l)) {
                    let added = format!("+{line}");
                    prop_assert!(diff.lines().any(|d| d == added), "{diff}");
                }
            }
        }

        #[test]
        fn excerpts_hold_the_match(line in any::<String>(), needle in "[a-zé]{1,3}") {
            if let Some(part) = excerpt(&line, &needle) {
                prop_assert!(line.contains(part));
            }
        }
    }

    #[test]
    fn errors_carry_no_page_text() {
        let e = script_error(&json!({
            "exception": {"className": "MySecret", "description": "token=abc"},
            "lineNumber": 0, "columnNumber": 4
        }));
        assert_eq!(
            e.message,
            "the expression threw an error at line 1, column 5"
        );
        assert_eq!(
            net_error("net::ERR_NAME_NOT_RESOLVED").code,
            ErrorCode::DnsFailed
        );
        assert_eq!(
            net_error("net::ERR_PROXY_CONNECTION_FAILED").code,
            ErrorCode::ProxyFailed
        );
        assert!(
            check(json!({"error": "stale"}), "e3")
                .unwrap_err()
                .message
                .contains("e3")
        );
    }
}
