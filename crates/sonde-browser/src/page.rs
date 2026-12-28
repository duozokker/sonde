//! One browser tab: navigation, actions and snapshots.

use crate::{
    cdp::{CdpEvent, CdpTransport, EventFilter, EventReceiver},
    input,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sonde_proto::{
    ErrorCode, MouseButton, PageAction, PageSnapshot, SnapshotElement, SondeError, SondeResult,
    Url, Viewport,
};
use std::{sync::Arc, time::Duration};
use tokio::time::{Instant, sleep, timeout, timeout_at};

/// Installed on first use as `__sonde` in our isolated world.
const LIBRARY: &str = include_str!("page.js");
const WORLD: &str = "sonde";
const MAX_ELEMENTS: usize = 400;
const MAX_TEXT: usize = 20_000;
/// Longest a page may keep loading after an action before we report what is there.
const SETTLE_MAX: Duration = Duration::from_secs(15);
const MAX_WAIT_MS: u64 = 120_000;

pub(crate) struct Tab {
    pub target: String,
    /// Our own flat CDP session on the target.
    pub cdp: String,
    pub transport: Arc<dyn CdpTransport>,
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
    let _ = transport
        .call(
            ev.session.as_deref(),
            "Page.handleJavaScriptDialog",
            json!({ "accept": accept }),
        )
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
        "stale" => SondeError::not_found("element", r)
            .with_fix("Take a new snapshot and use a ref from it."),
        "hidden" => SondeError::new(ErrorCode::Conflict, "the element is not visible")
            .with_fix("Open whatever contains it, then take a new snapshot."),
        "covered" => SondeError::new(ErrorCode::Conflict, "another element covers this one")
            .with_fix("Close the dialog or banner on top of it first."),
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

fn check_ref(r: &str) -> SondeResult<()> {
    let valid = r
        .strip_prefix('e')
        .is_some_and(|n| (1..=6).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit()));
    if valid {
        return Ok(());
    }
    Err(SondeError::invalid("malformed element ref")
        .with_fix("Use a ref from the snapshot, e.g. e12."))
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
            cdp,
            transport,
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
        )?;
        Ok(tab)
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

    /// Call into `page.js`, e.g. `snapshot(10, 100)`. Retries while the page is replaced.
    pub async fn library(&self, call: &str) -> SondeResult<Value> {
        let expression = format!("(globalThis.__sonde ??= ({LIBRARY})()).{call}");
        let mut attempt = 0;
        loop {
            let result = async {
                let frame = self.main_frame().await?;
                let world = self
                    .call(
                        "Page.createIsolatedWorld",
                        json!({"frameId": frame, "worldName": WORLD}),
                    )
                    .await?;
                self.call(
                    "Runtime.evaluate",
                    json!({
                        "expression": expression,
                        "contextId": world["executionContextId"],
                        "returnByValue": true,
                        "awaitPromise": true,
                    }),
                )
                .await
            }
            .await;
            match result {
                Ok(mut v) if v.get("exceptionDetails").is_none() => {
                    return Ok(v["result"]["value"].take());
                }
                Ok(_) => return Err(SondeError::internal("the page script failed")),
                Err(e) if is_lost_context(&e) && attempt < 5 => attempt += 1,
                Err(e) => return Err(e),
            }
            sleep(Duration::from_millis(100 * attempt)).await;
        }
    }

    /// Wait until the main frame has stopped loading and the DOM is calm.
    async fn settle(&self, events: &mut EventReceiver, frame: &str, mut loading: bool) {
        let limit = Instant::now() + SETTLE_MAX;
        let mut calm = Duration::from_millis(150);
        loop {
            let wait = if loading {
                limit
            } else {
                limit.min(Instant::now() + calm)
            };
            match timeout_at(wait, events.recv()).await {
                Ok(Some(ev)) if ev.params["frameId"] == frame => {
                    loading = ev.method == "Page.frameStartedLoading";
                    calm = Duration::from_millis(50);
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }
        // Late rendering by scripts. Best effort: the page may be busy or gone.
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

    async fn click(&self, r: &str) -> SondeResult<()> {
        check_ref(r)?;
        // Give animations and overlays a moment to clear.
        let end = Instant::now() + Duration::from_secs(2);
        let at = loop {
            match check(self.library(&format!("locate({})", quote(r))).await?, r) {
                Err(e) if e.code == ErrorCode::Conflict && Instant::now() < end => {
                    sleep(Duration::from_millis(100)).await;
                }
                other => break other?,
            }
        };
        let (Some(x), Some(y)) = (at["x"].as_f64(), at["y"].as_f64()) else {
            return Err(SondeError::internal("unexpected page script result"));
        };
        self.send(input::mouse("mouseMoved", x, y, MouseButton::None, 0))
            .await?;
        // Sent back to back, so an abort cannot leave the button held down.
        tokio::try_join!(
            self.send(input::mouse("mousePressed", x, y, MouseButton::Left, 1)),
            self.send(input::mouse("mouseReleased", x, y, MouseButton::Left, 1)),
        )?;
        Ok(())
    }

    async fn fill(&self, r: &str, text: &str) -> SondeResult<()> {
        check_ref(r)?;
        let call = format!("fill({}, {})", quote(r), quote(text));
        let next = check(self.library(&call).await?, r)?;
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
            while self.library(&call).await? != Value::Bool(true) {
                sleep(Duration::from_millis(150)).await;
            }
            Ok(())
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
        let mut events = self.events(&["Page.frameStartedLoading", "Page.frameStoppedLoading"]);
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
                check_ref(r#ref)?;
                let call = format!("select({}, {})", quote(r#ref), quote(value));
                check(self.library(&call).await?, r#ref)?;
            }
            PageAction::Press { key } => self.press(key).await?,
            PageAction::Scroll { delta_x, delta_y } => {
                let at = self.library("centre()").await?;
                let (x, y) = (at["x"].as_f64(), at["y"].as_f64());
                let (x, y) = (x.unwrap_or(1.0), y.unwrap_or(1.0));
                self.send(input::wheel(x, y, *delta_x, *delta_y)).await?;
            }
            PageAction::WaitFor { text, timeout_ms } => {
                self.wait_for(text.as_deref(), *timeout_ms).await?;
            }
            PageAction::Evaluate { expression } => {
                value = Some(self.evaluate(expression).await?);
            }
            PageAction::Back => self.history(-1).await?,
            PageAction::Forward => self.history(1).await?,
            PageAction::Reload => self.call("Page.reload", json!({})).await.map(drop)?,
            PageAction::Snapshot => return Ok(None),
        }
        self.settle(&mut events, &frame, loading).await;
        Ok(value)
    }

    /// For a tab that an action just opened.
    pub async fn wait_ready(&self) {
        let ready = async {
            while self.library("ready()").await.is_ok_and(|s| s != "complete") {
                sleep(Duration::from_millis(100)).await;
            }
        };
        let _ = timeout(SETTLE_MAX, ready).await;
    }

    pub async fn snapshot(&self) -> SondeResult<PageSnapshot> {
        #[derive(Deserialize)]
        struct Raw {
            url: String,
            title: String,
            text: String,
            elements: Vec<SnapshotElement>,
        }
        let raw = self
            .library(&format!("snapshot({MAX_ELEMENTS}, {MAX_TEXT})"))
            .await?;
        let raw: Raw = serde_json::from_value(raw)
            .map_err(|_| SondeError::internal("unexpected page script result"))?;
        Ok(PageSnapshot {
            url: raw.url,
            title: raw.title,
            text: raw.text,
            elements: raw.elements,
            ..PageSnapshot::default()
        })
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

    #[test]
    fn refs_are_validated_before_they_reach_a_script() {
        for ok in ["e1", "e400"] {
            check_ref(ok).unwrap();
        }
        for bad in ["", "e", "1", "e1x", "e-1", "e1234567", "e1);alert(1"] {
            assert!(check_ref(bad).is_err(), "{bad}");
        }
        assert_eq!(quote("a\"b\n"), r#""a\"b\n""#);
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
