//! One-shot rendering in a throwaway browser context.
//!
//! All renders share one browser process. Each gets its own context (no shared cookies or
//! cache) and its own egress listener, hence its own proxy route.

use crate::{
    cdp::{CdpTransport, EventFilter, EventReceiver, crashed},
    challenge, lock,
    page::{Tab, dismiss_dialog, str_field},
    pool::Inner,
    resources::{Egress, OwnedBrowser},
};
use base64::{Engine, prelude::BASE64_STANDARD};
use serde_json::{Value, json};
use sonde_proto::{
    Bytes, ChallengeVerdict, ErrorCode, FetchResponse, HeaderList, ProxyRoute, RenderRequest,
    SondeError, SondeResult, Url, Viewport,
};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::time::{Instant, sleep, timeout_at};

const MAX_BODY: usize = 16 << 20;
/// Pages that poll or stream never go idle; take them as they are.
const IDLE_MAX: Duration = Duration::from_secs(10);
/// A fresh process now and then keeps a 24/7 server's memory flat.
const RECYCLE_AFTER: usize = 300;
const IDLE_SHUTDOWN: Duration = Duration::from_secs(300);

/// What [`ChromiumBrowserPool::render_page`](crate::ChromiumBrowserPool::render_page) returns.
#[derive(Debug, Clone, PartialEq)]
pub struct RenderedPage {
    /// The body is the DOM after scripts ran, as UTF-8 HTML.
    pub response: FetchResponse,
    /// Untrusted.
    pub title: String,
    pub screenshot_png: Option<Bytes>,
}

/// The process behind all renders. Disposed of when the last user lets go.
pub(crate) struct Shared {
    browser: Option<OwnedBrowser>,
    transport: Arc<dyn CdpTransport>,
    uses: AtomicUsize,
    last_used: Mutex<Instant>,
    tasks: tokio_util::task::TaskTracker,
}

impl Drop for Shared {
    fn drop(&mut self) {
        if let Some(b) = self.browser.take()
            && tokio::runtime::Handle::try_current().is_ok()
        {
            self.tasks.spawn(b.dispose());
        }
    }
}

impl Shared {
    pub fn is_stale(self: &Arc<Self>) -> bool {
        *self.transport.closed().borrow()
            || (Arc::strong_count(self) == 1 && lock(&self.last_used).elapsed() > IDLE_SHUTDOWN)
    }
}

async fn shared(pool: &Inner) -> SondeResult<Arc<Shared>> {
    let mut slot = pool.renderer.lock().await;
    if let Some(s) = &*slot
        && !s.is_stale()
        && s.uses.fetch_add(1, Ordering::Relaxed) < RECYCLE_AFTER
    {
        return Ok(s.clone());
    }
    *slot = None;
    let route = pool.route(None);
    let browser = pool
        .launch(None, route, Viewport::default(), true, None)
        .await?;
    let fresh = Arc::new(Shared {
        transport: browser.transport.clone(),
        browser: Some(browser),
        uses: AtomicUsize::new(1),
        last_used: Mutex::new(Instant::now()),
        tasks: pool.tasks.clone(),
    });
    *slot = Some(fresh.clone());
    Ok(fresh)
}

/// A browser context that is disposed of even if the render is abandoned.
struct Context {
    transport: Arc<dyn CdpTransport>,
    id: Option<String>,
}

impl Context {
    async fn dispose(transport: Arc<dyn CdpTransport>, id: String) {
        let gone = json!({ "browserContextId": id });
        let _ = transport
            .call(None, "Target.disposeBrowserContext", gone)
            .await;
    }
    async fn close(mut self) {
        if let Some(id) = self.id.take() {
            Self::dispose(self.transport.clone(), id).await;
        }
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        if let Some(id) = self.id.take()
            && let Ok(rt) = tokio::runtime::Handle::try_current()
        {
            rt.spawn(Self::dispose(self.transport.clone(), id));
        }
    }
}

pub(crate) async fn render(
    pool: &Inner,
    req: RenderRequest,
    screenshot: bool,
) -> SondeResult<RenderedPage> {
    if !matches!(req.url.scheme(), "http" | "https") {
        return Err(SondeError::invalid(
            "only http and https URLs can be rendered",
        ));
    }
    pool.guard.validate_url(&req.url)?;
    if let Some(proxy) = &req.proxy {
        pool.guard.validate_proxy(proxy).await?;
    }
    let started = Instant::now();
    // A day is as good as forever, and cannot overflow.
    let limit = Duration::from_millis(req.timeout_ms.clamp(1, 86_400_000));
    let deadline = started + limit;
    let late = || SondeError::timeout("rendering", req.timeout_ms);

    let (_slot, shared) = timeout_at(deadline, async {
        let slot = pool.render_slots.acquire().await;
        let slot = slot.map_err(|_| SondeError::internal("the pool is shut down"))?;
        Ok::<_, SondeError>((slot, shared(pool).await?))
    })
    .await
    .map_err(|_| late())??;

    let egress = Egress::open(&pool.egress, pool.render_route(&req)).await?;
    let transport = shared.transport.clone();
    let work = async {
        let made = transport
            .call(
                None,
                "Target.createBrowserContext",
                json!({
                    "disposeOnDetach": true,
                    "proxyServer": format!("http://{}", egress.addr),
                    "proxyBypassList": "<-loopback>",
                }),
            )
            .await?;
        let context = Context {
            transport: transport.clone(),
            id: Some(str_field(&made, "browserContextId")?.to_owned()),
        };
        let result = in_context(pool, &context, &req, started, limit, screenshot).await;
        context.close().await;
        result
    };
    let result = timeout_at(deadline, work)
        .await
        .unwrap_or_else(|_| Err(late()));
    egress.close().await;
    *lock(&shared.last_used) = Instant::now();
    result
}

/// Main-document requests as the network stack saw them.
#[derive(Default)]
struct Documents {
    visited: Vec<Url>,
    last: Option<Value>,
}

impl Documents {
    fn read(&mut self, events: &mut EventReceiver, frame: &str) {
        while let Ok(ev) = events.try_recv() {
            let p = &ev.params;
            if p["type"] != "Document" || p["frameId"] != frame {
                continue;
            }
            if ev.method == "Network.responseReceived" {
                self.last = Some(p["response"].clone());
                continue;
            }
            // A new request: whatever answered before was only a stop on the way.
            let previous = match p.get("redirectResponse") {
                Some(r) => Some(r.clone()),
                None => self.last.take(),
            };
            let url = previous.and_then(|r| Url::parse(r["url"].as_str()?).ok());
            self.visited.extend(url);
        }
    }
}

async fn in_context(
    pool: &Inner,
    context: &Context,
    req: &RenderRequest,
    started: Instant,
    limit: Duration,
    screenshot: bool,
) -> SondeResult<RenderedPage> {
    let transport = &context.transport;
    let id = context.id.as_deref();
    let (_, made) = tokio::try_join!(
        transport.call(
            None,
            "Browser.setDownloadBehavior",
            json!({"behavior": "deny", "browserContextId": id}),
        ),
        transport.call(
            None,
            "Target.createTarget",
            json!({"url": "about:blank", "browserContextId": id}),
        ),
    )?;
    let target = str_field(&made, "targetId")?;
    let tab = Tab::open(transport.clone(), target, Viewport::default()).await?;
    let subscribe = |methods| {
        transport.subscribe(EventFilter {
            session: Some(tab.cdp.clone()),
            methods,
        })
    };
    let mut dialogs = subscribe(&["Page.javascriptDialogOpening"]);
    let mut paused = subscribe(&["Fetch.requestPaused"]);
    let mut lifecycle = subscribe(&["Page.lifecycleEvent"]);
    let mut network = subscribe(&["Network.requestWillBeSent", "Network.responseReceived"]);
    tab.call("Network.enable", json!({})).await?;
    let extra = apply_headers(&tab, req).await?;
    // Widgets may show their captcha as an image.
    let skip_media = !screenshot && !req.solve_challenges;
    intercept(&tab, !extra.is_empty(), skip_media).await?;
    let frame = tab.main_frame().await?;

    let dismiss = async {
        while let Some(ev) = dialogs.recv().await {
            dismiss_dialog(&**transport, &ev).await;
        }
        std::future::pending::<()>().await
    };
    let answer_paused = async {
        while let Some(ev) = paused.recv().await {
            let (method, answer) = match ev.params["resourceType"].as_str() {
                Some("Document") => (
                    "Fetch.continueRequest",
                    continue_request(&ev.params, &frame, &req.url, &extra),
                ),
                Some("Image") => ("Fetch.fulfillRequest", empty_image(&ev.params)),
                _ => (
                    "Fetch.failRequest",
                    json!({"requestId": ev.params["requestId"], "errorReason": "BlockedByClient"}),
                ),
            };
            let _ = tab.call(method, answer).await;
        }
        std::future::pending::<()>().await
    };
    // Who brings a proxy is counted by the site on their own.
    let fetcher = pool.solver.get().filter(|_| req.proxy.is_none());
    let fetcher = fetcher.map(|solver| &solver.fetcher);
    let work = async {
        if let Some(fetcher) = fetcher {
            fetcher.may_ask(&req.url)?;
        }
        let mut loader = tab.navigate(&req.url).await?["loaderId"].clone();
        // Leave a fifth of the time for reading the page.
        let settle = (started + limit.mul_f32(0.8)).min(Instant::now() + IDLE_MAX);
        let mut documents = Documents::default();
        let mut page = loop {
            let _ = timeout_at(settle, network_idle(&mut lifecycle, &frame, &mut loader)).await;
            let _ = timeout_at(settle, tab.library("quiet(200, 2000)")).await;
            if req.wait_ms > 0 {
                sleep(Duration::from_millis(req.wait_ms)).await;
            }
            let page = tab.library("html()").await?;
            documents.read(&mut network, &frame);
            if let Some(last) = documents.last.as_ref().filter(|r| status(r) == 429) {
                let asked = last["url"].as_str().and_then(|u| Url::parse(u).ok());
                if let Some(fetcher) = fetcher {
                    let asked = asked.as_ref().unwrap_or(&req.url);
                    fetcher.rest(asked, &response_headers(&last["headers"]));
                }
                break page;
            }
            // A bot check that lets us through loads the page again: this is then the check
            // itself, or the first half of the page behind it.
            let moved = replaced(&mut lifecycle, &frame, &mut loader) || documents.last.is_none();
            if !moved || Instant::now() >= settle {
                break page;
            }
        };
        let limited = documents.last.as_ref().is_some_and(|r| status(r) == 429);
        if req.solve_challenges && !limited {
            // Leave a tenth of the time for the page behind the captcha.
            let deadline = started + limit.mul_f32(0.9);
            let (status, headers) = documents.last.as_ref().map_or_else(
                || (200, HeaderList::default()),
                |r| (status(r), response_headers(&r["headers"])),
            );
            let solver = pool.solver.get();
            if challenge::solve(solver, &tab, status, &headers, &page, deadline).await? {
                let _ = timeout_at(deadline, tab.library("quiet(200, 2000)")).await;
                page = tab.library("html()").await?;
            }
        }
        let screenshot_png = if screenshot {
            let png = BASE64_STANDARD.decode(tab.screenshot().await?);
            Some(png.map_err(|_| SondeError::internal("unreadable screenshot"))?)
        } else {
            None
        };
        documents.read(&mut network, &frame);
        let answer = documents.last.ok_or_else(|| {
            SondeError::new(ErrorCode::UpstreamFailed, "the page sent no response")
        })?;

        let Value::String(mut html) = page["html"].take() else {
            return Err(SondeError::internal("unexpected page script result"));
        };
        let truncated = html.len() > MAX_BODY;
        if truncated {
            html.truncate(html.floor_char_boundary(MAX_BODY));
        }
        let shown = page["url"].as_str().and_then(|u| Url::parse(u).ok());
        Ok(RenderedPage {
            response: FetchResponse {
                final_url: shown.unwrap_or_else(|| req.url.clone()),
                status: status(&answer),
                headers: response_headers(&answer["headers"]),
                body: html.into(),
                truncated,
                redirects: documents.visited,
                challenge: ChallengeVerdict::default(),
                elapsed_ms: started.elapsed().as_millis() as u64,
            },
            title: page["title"].as_str().unwrap_or_default().to_owned(),
            screenshot_png: screenshot_png.map(Bytes::from),
        })
    };
    let mut gone = transport.closed();
    tokio::select! {
        r = work => r,
        _ = gone.wait_for(|g| *g) => Err(crashed()),
        () = dismiss => unreachable!("never ends"),
        () = answer_paused => unreachable!("never ends"),
    }
}

/// Until at most two connections were open for half a second, following redirects by script.
async fn network_idle(events: &mut EventReceiver, frame: &str, loader: &mut Value) {
    while let Some(ev) = events.recv().await {
        let p = &ev.params;
        if p["frameId"] != frame {
            continue;
        }
        if p["name"] == "init" {
            *loader = p["loaderId"].clone();
        } else if p["name"] == "networkAlmostIdle" && p["loaderId"] == *loader {
            return;
        }
    }
}

/// Whether another document has begun to load since.
fn replaced(events: &mut EventReceiver, frame: &str, loader: &mut Value) -> bool {
    let mut replaced = false;
    while let Ok(ev) = events.try_recv() {
        let p = &ev.params;
        if p["frameId"] != frame {
            continue;
        }
        if p["name"] == "init" {
            *loader = p["loaderId"].clone();
            replaced = true;
        } else if p["name"] == "networkAlmostIdle" && p["loaderId"] == *loader {
            replaced = false;
        }
    }
    replaced
}

/// Cookies and user agent have their own commands. Returns the headers left to add.
async fn apply_headers(tab: &Tab, req: &RenderRequest) -> SondeResult<Vec<(String, String)>> {
    let mut extra = Vec::new();
    for (name, value) in req.headers.iter() {
        match name.to_ascii_lowercase().as_str() {
            "cookie" => {
                let cookies: Vec<Value> = value
                    .split(';')
                    .filter_map(|c| c.trim().split_once('='))
                    .map(|(n, v)| json!({"name": n, "value": v, "url": req.url.as_str()}))
                    .collect();
                tab.call("Network.setCookies", json!({ "cookies": cookies }))
                    .await?;
            }
            "user-agent" => {
                tab.call(
                    "Emulation.setUserAgentOverride",
                    json!({ "userAgent": value }),
                )
                .await?;
            }
            // Owned by the network stack.
            "host" | "connection" | "content-length" | "transfer-encoding" | "accept-encoding" => {}
            n if n.starts_with("proxy-") => {}
            _ => extra.push((name.to_owned(), value.to_owned())),
        }
    }
    Ok(extra)
}

/// Pause what [`in_context`] answers itself: documents that get extra headers, and files
/// that are heavy and never reach the HTML.
async fn intercept(tab: &Tab, documents: bool, media: bool) -> SondeResult<()> {
    let kinds = documents.then_some("Document").into_iter().chain(
        media
            .then_some(["Image", "Media", "Font"])
            .into_iter()
            .flatten(),
    );
    let patterns: Vec<Value> = kinds
        .map(|kind| json!({"urlPattern": "*", "resourceType": kind}))
        .collect();
    if !patterns.is_empty() {
        tab.call("Fetch.enable", json!({ "patterns": patterns }))
            .await?;
    }
    Ok(())
}

/// A transparent pixel. Failing the request instead would make pages swap in a
/// placeholder and change the image links in the result.
fn empty_image(p: &Value) -> Value {
    json!({
        "requestId": p["requestId"],
        "responseCode": 200,
        "responseHeaders": [
            {"name": "Content-Type", "value": "image/gif"},
            {"name": "Access-Control-Allow-Origin", "value": "*"},
        ],
        "body": "R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7",
    })
}

/// Caller headers can be credentials: they go to the requested origin's document only,
/// never to subresources or redirect targets elsewhere.
fn continue_request(p: &Value, frame: &str, url: &Url, extra: &[(String, String)]) -> Value {
    let mut answer = json!({"requestId": p["requestId"]});
    let same_origin = p["request"]["url"]
        .as_str()
        .and_then(|u| Url::parse(u).ok())
        .is_some_and(|u| u.origin() == url.origin());
    if same_origin && p["frameId"] == frame {
        let own = p["request"]["headers"].as_object();
        let kept = own
            .into_iter()
            .flatten()
            .filter(|(k, _)| !extra.iter().any(|(e, _)| e.eq_ignore_ascii_case(k)))
            .map(|(k, v)| json!({"name": k, "value": v}));
        let added = extra.iter().map(|(k, v)| json!({"name": k, "value": v}));
        answer["headers"] = kept.chain(added).collect();
    }
    answer
}

fn status(answer: &Value) -> u16 {
    let status = answer["status"].as_u64();
    status.and_then(|s| u16::try_from(s).ok()).unwrap_or(200)
}

fn response_headers(headers: &Value) -> HeaderList {
    let mut list = HeaderList::default();
    for (name, value) in headers.as_object().into_iter().flatten() {
        match name.to_ascii_lowercase().as_str() {
            // These describe the original bytes, not the rendered HTML.
            "content-type" | "content-length" | "content-encoding" | "transfer-encoding" => {}
            // Chromium joins repeated headers with newlines.
            _ => value
                .as_str()
                .into_iter()
                .flat_map(str::lines)
                .for_each(|v| list.push(name.clone(), v)),
        }
    }
    list.push("content-type", "text/html; charset=utf-8");
    list
}

impl Inner {
    fn render_route(&self, req: &RenderRequest) -> ProxyRoute {
        let config = &self.config;
        let fallback = config.fallback_proxies.first().filter(|_| req.via_fallback);
        ProxyRoute::select(
            req.proxy.as_ref(),
            config.default_proxy.as_ref().or(fallback),
        )
    }

    pub(crate) fn route(&self, proxy: Option<&sonde_proto::ProxyConfig>) -> ProxyRoute {
        ProxyRoute::select(proxy, self.config.default_proxy.as_ref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caller_headers_stay_on_their_origin() {
        let url = Url::parse("https://a.example/x").unwrap();
        let extra = vec![("Authorization".to_owned(), "t".to_owned())];
        let request = |url: &str, frame: &str| {
            json!({"requestId": "r", "frameId": frame,
                   "request": {"url": url, "headers": {"authorization": "old", "Accept": "*/*"}}})
        };
        let got = continue_request(&request("https://a.example/y", "f"), "f", &url, &extra);
        assert_eq!(
            got["headers"],
            json!([{"name": "Accept", "value": "*/*"}, {"name": "Authorization", "value": "t"}])
        );
        for (other, frame) in [("https://b.example/", "f"), ("https://a.example/", "ad")] {
            let got = continue_request(&request(other, frame), "f", &url, &extra);
            assert!(got.get("headers").is_none());
        }
    }

    #[test]
    fn response_headers_match_the_rendered_body() {
        let h = response_headers(&json!({
            "Content-Type": "text/html; charset=windows-1252",
            "content-encoding": "br",
            "Set-Cookie": "a=1\nb=2",
        }));
        assert_eq!(h.get("content-type"), Some("text/html; charset=utf-8"));
        assert_eq!(h.get("content-encoding"), None);
        assert_eq!(h.get_all("set-cookie").collect::<Vec<_>>(), ["a=1", "b=2"]);
    }
}
