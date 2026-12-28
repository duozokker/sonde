//! Against a real Chromium, if one is installed; otherwise these tests say so and pass.
//!
//! The sandbox is off because CI hosts often lack user namespaces. Only pages served by
//! the test itself are opened.

mod support;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use sonde_browser::{
    BrowserOptions, ChromiumBrowserPool, DisplayMode, RealChromiumBackend, discover_chromium,
};
use sonde_proto::*;
use std::{
    net::SocketAddr,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use support::{FakeEgress, action, guard, site};
use tokio::{net::UdpSocket, time::sleep};
use tokio_tungstenite::{connect_async, tungstenite::Message};

struct World {
    pool: ChromiumBrowserPool,
    egress: Arc<FakeEgress>,
    data: tempfile::TempDir,
}

async fn start(data: tempfile::TempDir, target: SocketAddr, display: DisplayMode) -> Option<World> {
    let Ok(chromium) = discover_chromium(None) else {
        eprintln!("SKIPPED: no Chromium installed");
        return None;
    };
    let config = SondeConfig {
        data_dir: data.path().to_owned(),
        warm_pool_size: 0,
        ..SondeConfig::default()
    };
    let egress = Arc::new(FakeEgress::forward(target));
    let backend = RealChromiumBackend::new(Some(chromium), display).without_sandbox();
    let pool = ChromiumBrowserPool::with_backend(
        config.clone(),
        guard(&config),
        egress.clone(),
        Arc::new(backend),
        BrowserOptions::default(),
    )
    .await
    .unwrap();
    Some(World { pool, egress, data })
}

async fn world(handler: support::Handler) -> Option<World> {
    let target = site(handler).await;
    start(tempfile::tempdir().unwrap(), target, DisplayMode::Headless).await
}

/// Processes that still mention `dir` on their command line.
fn processes(dir: &Path) -> usize {
    let needle = dir.to_str().unwrap();
    let ps = std::process::Command::new("ps")
        .args(["-axww", "-o", "command="])
        .output()
        .unwrap();
    String::from_utf8_lossy(&ps.stdout)
        .lines()
        .filter(|c| c.contains(needle))
        .count()
}

impl World {
    async fn session(&self) -> String {
        self.pool
            .create(CreateSessionRequest::default())
            .await
            .unwrap()
            .id
    }
    async fn act(&self, id: &str, a: PageAction) -> PageSnapshot {
        let what = format!("{a:?}");
        let r = self.pool.act(id, action(a)).await;
        r.unwrap_or_else(|e| panic!("{what}: {e}"))
    }
    async fn go(&self, id: &str, url: &str) -> PageSnapshot {
        let url = Url::parse(url).unwrap();
        self.act(id, PageAction::Navigate { url }).await
    }
    async fn eval(&self, id: &str, expression: &str) -> Value {
        let expression = expression.to_owned();
        let snap = self.act(id, PageAction::Evaluate { expression }).await;
        snap.eval_result.unwrap()
    }
    async fn finish(self) {
        self.pool.shutdown().await;
        assert!(self.egress.open_ids().is_empty());
        assert_eq!(
            processes(self.data.path()),
            0,
            "Chromium processes survived"
        );
    }
}

fn r#ref(snap: &PageSnapshot, name: &str) -> String {
    let found = snap.elements.iter().find(|e| e.name == name);
    found
        .unwrap_or_else(|| panic!("no {name:?} in {snap:#?}"))
        .r#ref
        .clone()
}

fn html(body: &str) -> (String, String) {
    (
        "content-type: text/html; charset=utf-8\r\n".into(),
        body.into(),
    )
}

fn form(path: &str, _: &str) -> (String, String) {
    match path {
        "/" => html(
            r#"<!doctype html><title>Form</title><h1>Sign in</h1>
            <form action="/done"><label>Email <input name="email"></label>
            <label>Password <input type="password" name="pw" value="hunter2"></label>
            <label>Code <input name="otp" value="123456"></label>
            <label>Color <select name="color"><option>Red<option value="b">Blue</select></label>
            <button>Continue</button></form>
            <button style="display:none">Ghost</button>
            <div id="host"></div>
            <script>host.attachShadow({mode:'open'}).innerHTML =
              '<button onclick="document.title=`shadow`">In shadow</button>'</script>
            <iframe srcdoc="<button onclick='parent.document.title=`framed`'>In frame</button>"></iframe>"#,
        ),
        p if p.starts_with("/done") => {
            html("<title>Done</title><p>Welcome back</p><a href='/'>Home</a>")
        }
        "/popup" => html("<title>Popup</title><button onclick='window.close()'>Allow</button>"),
        _ => html("<title>Other</title>"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn popups_come_and_go() {
    let Some(w) = world(form).await else { return };
    let id = w.session().await;
    w.go(&id, "http://shop.example/").await;
    let open = "window.open('/popup'); 1";
    for _ in 0..2 {
        w.eval(&id, open).await;
        let mut snap = w.act(&id, PageAction::Snapshot).await;
        while snap.title != "Popup" {
            sleep(Duration::from_millis(50)).await;
            snap = w.act(&id, PageAction::Snapshot).await;
        }
        let allow = r#ref(&snap, "Allow");
        let started = std::time::Instant::now();
        assert_eq!(
            w.act(&id, PageAction::Click { r#ref: allow }).await.title,
            "Form"
        );
        assert!(started.elapsed() < Duration::from_secs(30));
    }
    w.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_can_use_a_page() {
    let Some(w) = world(form).await else { return };
    let id = w.session().await;
    let snap = w.go(&id, "http://shop.example/").await;
    assert_eq!(
        (snap.title.as_str(), snap.url.as_str()),
        ("Form", "http://shop.example/")
    );
    assert!(snap.text.contains("# Sign in"), "{}", snap.text);
    assert!(!snap.elements.iter().any(|e| e.name == "Ghost"));
    // Secrets never show up, neither as values nor in the text.
    for secret in ["Password", "Code"] {
        let e = snap
            .elements
            .iter()
            .find(|e| e.name.starts_with(secret))
            .unwrap();
        assert_eq!(e.value, None);
    }
    let all = format!("{snap:?}");
    assert!(!all.contains("hunter2") && !all.contains("123456"));

    let snap = w
        .act(
            &id,
            PageAction::Click {
                r#ref: r#ref(&snap, "In shadow"),
            },
        )
        .await;
    assert_eq!(snap.title, "shadow");
    let snap = w
        .act(
            &id,
            PageAction::Click {
                r#ref: r#ref(&snap, "In frame"),
            },
        )
        .await;
    assert_eq!(snap.title, "framed");

    let email = r#ref(&snap, "Email");
    w.act(
        &id,
        PageAction::Fill {
            r#ref: email.clone(),
            text: "old".into(),
        },
    )
    .await;
    let snap = w
        .act(
            &id,
            PageAction::Fill {
                r#ref: email,
                text: "a@b.example".into(),
            },
        )
        .await;
    let field = snap.elements.iter().find(|e| e.name == "Email").unwrap();
    assert_eq!(field.value.as_deref(), Some("a@b.example"));
    let color = snap
        .elements
        .iter()
        .find(|e| e.role == "combobox")
        .unwrap()
        .r#ref
        .clone();
    let snap = w
        .act(
            &id,
            PageAction::Select {
                r#ref: color,
                value: "Blue".into(),
            },
        )
        .await;

    let stale = r#ref(&snap, "Continue");
    let snap = w
        .act(
            &id,
            PageAction::Click {
                r#ref: stale.clone(),
            },
        )
        .await;
    assert_eq!(snap.title, "Done", "{snap:#?}");
    assert!(snap.url.contains("color=b") && snap.url.contains("email=a%40b.example"));
    assert!(snap.text.contains("Welcome back"));
    let missing = w
        .pool
        .act(
            &id,
            action(PageAction::Click {
                r#ref: "e99".into(),
            }),
        )
        .await;
    assert_eq!(missing.unwrap_err().code, ErrorCode::NotFound);

    let back = w.act(&id, PageAction::Back).await;
    assert!(back.text.contains("Sign in"), "{back:?}");
    assert_eq!(w.act(&id, PageAction::Forward).await.title, "Done");
    assert_eq!(w.act(&id, PageAction::Reload).await.title, "Done");

    // Keyboard: focus the link, press Enter.
    w.act(&id, PageAction::Press { key: "Tab".into() }).await;
    let snap = w
        .act(
            &id,
            PageAction::Press {
                key: "Enter".into(),
            },
        )
        .await;
    assert_eq!(snap.title, "Form");

    assert_eq!(
        w.eval(&id, "await Promise.resolve({a: [1]})").await,
        json!({"a": [1]})
    );
    // A dialog must not freeze the session.
    assert_eq!(w.eval(&id, "confirm('sure?')").await, json!(false));
    let thrown = PageAction::Evaluate {
        expression: "throw new TypeError('page text')".into(),
    };
    let e = w.pool.act(&id, action(thrown)).await.unwrap_err();
    assert!(
        e.message.contains("TypeError") && !e.message.contains("page text"),
        "{e}"
    );
    let shot = PageActionRequest {
        action: PageAction::Snapshot,
        screenshot: true,
    };
    let png = w
        .pool
        .act(&id, shot)
        .await
        .unwrap()
        .screenshot_png_base64
        .unwrap();
    assert!(png.starts_with("iVBORw0KGgo"));
    w.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_human_types_and_the_agent_learns_nothing() {
    let Some(w) = world(form).await else { return };
    let id = w.session().await;
    w.go(&id, "http://shop.example/").await;
    w.eval(&id, "document.querySelector('[name=pw]').value = ''; document.querySelector('[name=pw]').focus()").await;
    let lease = w.pool.acquire_cdp(&id).await.unwrap();
    let (mut spy, _) = connect_async(lease.upstream_ws_url.expose()).await.unwrap();
    let mut live = w
        .pool
        .subscribe_frames(&id, FrameViewer::LiveView)
        .await
        .unwrap();
    let first = live.recv().await.unwrap();
    assert!(first.jpeg.starts_with(&[0xff, 0xd8]));
    assert_eq!((first.width, first.height), (1280, 800));

    w.pool.begin_takeover(&id).await.unwrap();
    let gone = async { while let Some(Ok(_)) = spy.next().await {} };
    tokio::time::timeout(Duration::from_secs(5), gone)
        .await
        .unwrap();
    while live.try_recv().is_ok() {} // from before
    let mut control = w
        .pool
        .subscribe_frames(&id, FrameViewer::Takeover)
        .await
        .unwrap();
    control.recv().await.unwrap();
    for c in "s3cret".chars() {
        let key = c.to_string();
        let e = InputEvent::KeyDown {
            key: key.into(),
            code: "".into(),
            modifiers: 0,
        };
        w.pool.dispatch_input(&id, e).await.unwrap();
    }
    control.recv().await.unwrap();
    assert!(live.try_recv().is_err());
    w.pool.end_takeover(&id).await.unwrap();

    assert_eq!(
        w.eval(&id, "document.querySelector('[name=pw]').value")
            .await,
        json!("")
    );
    live.recv().await.unwrap();
    w.finish().await;
}

fn articles(path: &str, request: &str) -> (String, String) {
    match path {
        "/old" => ("location: /new\r\n".into(), String::new()),
        "/new" => (
            "content-type: text/html; charset=windows-1252\r\nset-cookie: seen=1\r\n".into(),
            format!(
                "<!doctype html><title>News</title><p id=a>loading</p><pre>{}</pre>
                 <script>alert(1); fetch('/data').then(r => r.text()).then(t => a.textContent = t)</script>",
                request.replace('<', "")
            ),
        ),
        "/data" => {
            let leaked = request.to_lowercase().contains("x-key");
            (String::new(), format!("fresh news, leaked={leaked}"))
        }
        _ => html("<title>?</title>"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn renders_run_scripts_in_a_clean_context() {
    let Some(w) = world(articles).await else {
        return;
    };
    let request = |headers: &[(&str, &str)]| RenderRequest {
        url: Url::parse("http://news.example/old").unwrap(),
        headers: headers.iter().copied().collect(),
        profile: BrowserProfile::default(),
        proxy: None,
        wait_ms: 0,
        timeout_ms: 30_000,
        solve_challenges: false,
        via_fallback: false,
    };
    let headers = [
        ("X-Key", "k1"),
        ("Cookie", "sid=42; b=c"),
        ("Accept-Language", "de"),
    ];
    let page = w.pool.render_page(request(&headers), true).await.unwrap();
    let r = &page.response;
    let body = std::str::from_utf8(&r.body).unwrap();
    assert!(body.contains("fresh news, leaked=false"), "{body}");
    assert!(
        body.contains("sid=42") && body.contains("Accept-Language: de"),
        "{body}"
    );
    assert!(!body.contains("Headless"));
    assert_eq!(
        (r.status, r.final_url.as_str()),
        (200, "http://news.example/new")
    );
    assert_eq!(
        r.redirects,
        [Url::parse("http://news.example/old").unwrap()]
    );
    assert_eq!(r.content_type(), Some("text/html; charset=utf-8"));
    assert_eq!(page.title, "News");
    assert!(page.screenshot_png.unwrap().starts_with(b"\x89PNG"));

    // No cookie survives into the next render.
    let again = w.pool.render(request(&[])).await.unwrap();
    let body = std::str::from_utf8(&again.body).unwrap();
    assert!(
        !body.contains("sid=42") && !body.contains("seen=1"),
        "{body}"
    );

    let mut refused = request(&[]);
    refused.url = Url::parse("https://news.example/").unwrap();
    let e = w.pool.render(refused).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::ConnectFailed, "{e}");
    w.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_goes_around_the_proxy() {
    let Some(w) = world(form).await else { return };
    let id = w.session().await;
    w.go(&id, "http://shop.example/").await;
    // Loopback is where Chromium would normally skip its proxy.
    let secret = site(|_, _| html("internal")).await;
    let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let stun = udp.local_addr().unwrap();
    let probe = format!(
        "fetch('http://{secret}/', {{mode: 'no-cors'}}).catch(() => 0);
         fetch('http://localhost:{port}/', {{mode: 'no-cors'}}).catch(() => 0);
         const pc = new RTCPeerConnection({{iceServers: [{{urls: 'stun:{stun}'}}]}});
         pc.createDataChannel('x');
         await pc.setLocalDescription(await pc.createOffer());
         await new Promise(r => setTimeout(r, 1500)); 1",
        port = secret.port()
    );
    w.eval(&id, &probe).await;
    let asked = w.egress.requested.lock().unwrap().join("\n");
    assert!(asked.contains(&format!("GET http://{secret}/")), "{asked}");
    assert!(
        asked.contains(&format!("GET http://localhost:{}/", secret.port())),
        "{asked}"
    );
    let mut buffer = [0; 64];
    assert!(
        udp.try_recv_from(&mut buffer).is_err(),
        "WebRTC sent UDP directly"
    );

    assert_eq!(w.eval(&id, "navigator.webdriver").await, json!(false));
    let ua = "navigator.userAgent + JSON.stringify(navigator.userAgentData ?? '')";
    let ua = w.eval(&id, ua).await.to_string();
    assert!(ua.contains("Chrome/") && !ua.contains("Headless"), "{ua}");
    w.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn raw_cdp_works_and_profiles_persist() {
    let target = site(form).await;
    let data = tempfile::tempdir().unwrap();
    let Some(w) = start(data, target, DisplayMode::Headless).await else {
        return;
    };
    let profile = || CreateSessionRequest {
        profile_id: Some("me".into()),
        keep_alive: true,
        ..Default::default()
    };
    let id = w.pool.create(profile()).await.unwrap().id;
    let lease = w.pool.acquire_cdp(&id).await.unwrap();
    let (mut ws, _) = connect_async(lease.upstream_ws_url.expose()).await.unwrap();
    let mut n = 0;
    let mut call = async |session: Option<String>, method: &str, params: Value| -> Value {
        n += 1;
        let mut m = json!({"id": n, "method": method, "params": params});
        if let Some(s) = session {
            m["sessionId"] = s.into();
        }
        ws.send(Message::text(m.to_string())).await.unwrap();
        loop {
            let m = ws.next().await.unwrap().unwrap();
            let v: Value = serde_json::from_str(m.to_text().unwrap()).unwrap();
            if v["id"] == n {
                return v;
            }
        }
    };
    let made = call(
        None,
        "Target.createTarget",
        json!({"url": "http://shop.example/"}),
    )
    .await;
    let target = made["result"]["targetId"].clone();
    let params = json!({"targetId": target, "flatten": true});
    let attached = call(None, "Target.attachToTarget", params).await;
    let page = attached["result"]["sessionId"].as_str().map(str::to_owned);
    let file = call(
        page.clone(),
        "Page.navigate",
        json!({"url": "file:///etc/passwd"}),
    )
    .await;
    assert!(file["error"].is_object(), "{file}");
    // The live tab follows the one the client opened.
    let mut title = String::new();
    for _ in 0..50 {
        title = w.act(&id, PageAction::Snapshot).await.title;
        if title == "Form" {
            break;
        }
        sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(title, "Form");
    let set = json!({"expression": "document.cookie = 'who=me; max-age=9999'"});
    call(page, "Runtime.evaluate", set).await;

    // Closing every tab must not end the session.
    let list = call(None, "Target.getTargets", json!({})).await;
    for t in list["result"]["targetInfos"].as_array().unwrap() {
        if t["type"] == "page" {
            call(
                None,
                "Target.closeTarget",
                json!({"targetId": t["targetId"]}),
            )
            .await;
        }
    }
    // Works at once, whether or not the replacement tab is there yet.
    let blank = w.act(&id, PageAction::Snapshot).await;
    assert_eq!(blank.url, "about:blank");
    w.pool.close(&id).await.unwrap();
    assert_eq!(processes(w.data.path()), 0);

    let id = w.pool.create(profile()).await.unwrap().id;
    w.go(&id, "http://shop.example/").await;
    assert_eq!(w.eval(&id, "document.cookie").await, json!("who=me"));
    w.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn headed_on_a_private_xvfb() {
    if !std::env::split_paths(&std::env::var_os("PATH").unwrap()).any(|d| d.join("Xvfb").exists()) {
        eprintln!("SKIPPED: no Xvfb installed");
        return;
    }
    let target = site(form).await;
    let data = tempfile::tempdir().unwrap();
    let Some(w) = start(data, target, DisplayMode::Xvfb).await else {
        return;
    };
    let id = w.session().await;
    assert_eq!(w.go(&id, "http://shop.example/").await.title, "Form");
    let mut live = w
        .pool
        .subscribe_frames(&id, FrameViewer::LiveView)
        .await
        .unwrap();
    live.recv().await.unwrap();
    assert_eq!(
        w.eval(&id, "[innerWidth, innerHeight]").await,
        json!([1280, 800])
    );
    w.finish().await;
}

/// Answers with a fixed token and remembers what it was asked.
#[derive(Default)]
struct FakeSolver(Mutex<Vec<CaptchaSolveRequest>>);

#[async_trait::async_trait]
impl CaptchaSolver for FakeSolver {
    fn supports(&self, kind: ChallengeKind) -> bool {
        kind != ChallengeKind::CloudflareInterstitial && kind != ChallengeKind::None
    }
    async fn solve(&self, req: CaptchaSolveRequest) -> SondeResult<CaptchaSolveResult> {
        self.0.lock().unwrap().push(req);
        Ok(CaptchaSolveResult {
            token: "tok\"en</script>".into(),
            user_agent: None,
            provider: "fake".into(),
            solve_ms: 1,
        })
    }
}

fn walls(path: &str, _: &str) -> (String, String) {
    let widget = |attributes: &str| {
        format!("<div class=cf-turnstile data-sitekey=0x4AAAAAAADnPIDROrmt1Wwj {attributes}></div>")
    };
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    match path {
        "/callback" => html(&format!(
            "{}<p id=a>wall</p><script>var app = {{done: t => a.textContent = 'open:' + t}}</script>",
            widget("data-callback=app.done")
        )),
        "/form" => html(&format!(
            "<form action=/inside><input type=hidden name=id value=7>{}<button>Go</button></form>",
            widget("")
        )),
        "/login" => html(&format!(
            "<form action=/inside><input name=user><input type=password name=pw>{}</form>",
            widget("")
        )),
        "/nowhere" => html(&widget("")),
        "/inside" => html(&format!("<p>inside {query}</p>")),
        _ => html("<p>no wall</p>"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn captcha_solutions_reach_the_page() {
    let Some(mut w) = world(walls).await else {
        return;
    };
    let request = |path: &str, solve_challenges| RenderRequest {
        url: Url::parse(&format!("http://wall.example{path}")).unwrap(),
        headers: HeaderList::default(),
        profile: BrowserProfile::default(),
        proxy: None,
        wait_ms: 0,
        timeout_ms: 30_000,
        solve_challenges,
        via_fallback: false,
    };
    let unconfigured = w.pool.render(request("/form", true)).await.unwrap_err();
    assert_eq!(unconfigured.code, ErrorCode::NotConfigured);

    let solver = Arc::new(FakeSolver::default());
    let fetcher = sonde_fetch::WreqFetcher::new(guard(&SondeConfig::default()), None).unwrap();
    w.pool = w.pool.solving(Arc::new(fetcher), solver.clone());
    let asked = || std::mem::take(&mut *solver.0.lock().unwrap());
    let body = async |path: &str, solve| {
        let page = w.pool.render(request(path, solve)).await.unwrap();
        String::from_utf8(page.body.to_vec()).unwrap()
    };

    assert!(body("/callback", false).await.contains("wall"));
    assert!(body("/other", true).await.contains("no wall"));
    assert!(asked().is_empty(), "only pay when asked and needed");

    let page = body("/callback?secret=1#x", true).await;
    assert!(page.contains("open:tok\"en&lt;/script&gt;"), "{page}");
    let sent = asked();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].page_url.as_str(), "http://wall.example/callback");
    assert_eq!(sent[0].site_key, "0x4AAAAAAADnPIDROrmt1Wwj");

    let page = body("/form", true).await;
    assert!(
        page.contains("inside id=7&amp;cf-turnstile-response=tok%22en"),
        "{page}"
    );
    let page = body("/login", true).await;
    assert!(page.contains("name=\"pw\""), "a login was sent: {page}");
    assert_eq!(asked().len(), 2);

    let nowhere = w.pool.render(request("/nowhere", true)).await.unwrap_err();
    assert_eq!(nowhere.code, ErrorCode::CaptchaFailed);
    assert!(asked().is_empty(), "nothing to hand a solution to");
    w.finish().await;
}

static HEAVY: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn gallery(path: &str, _: &str) -> (String, String) {
    if path != "/" {
        HEAVY.lock().unwrap().push(path.to_owned());
        return html("");
    }
    html(
        "<style>@font-face{font-family:f;src:url(/f.woff2)} p{font-family:f}</style>\
         <p id=p>text</p><video src=/v.mp4 autoplay muted></video>\
         <img src=/a.png onload=\"p.textContent='loaded'\" onerror=\"this.src='/none.png'\">",
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn renders_leave_out_images_media_and_fonts() {
    let Some(w) = world(gallery).await else {
        return;
    };
    let request = RenderRequest {
        url: Url::parse("http://gallery.example/").unwrap(),
        headers: HeaderList::default(),
        profile: BrowserProfile::default(),
        proxy: None,
        wait_ms: 0,
        timeout_ms: 30_000,
        solve_challenges: false,
        via_fallback: false,
    };
    let requested = || std::mem::take(&mut *HEAVY.lock().unwrap());
    let page = w.pool.render(request.clone()).await.unwrap();
    let body = std::str::from_utf8(&page.body).unwrap();
    assert!(
        body.contains("loaded") && body.contains("/a.png") && !body.contains("src=\"/none"),
        "the page does not notice: {body}"
    );
    // Chromium fetches the icon itself, outside of any page.
    let mut left = requested();
    left.retain(|p| p != "/favicon.ico");
    assert_eq!(left, [""; 0]);
    w.pool.render_page(request, true).await.unwrap();
    let shown = requested();
    for path in ["/a.png", "/v.mp4", "/f.woff2"] {
        assert!(shown.iter().any(|p| p == path), "{path}: {shown:?}");
    }
    w.finish().await;
}
