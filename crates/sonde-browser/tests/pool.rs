//! The `BrowserPool` contract against `MockCdpBackend`: no Chromium involved.

mod support;

use futures_util::{SinkExt, StreamExt};
use proptest::prelude::*;
use serde_json::{Value, json};
use sonde_browser::{BrowserOptions, ChromiumBrowserPool, MockCdpBackend, MockCdpTransport};
use sonde_proto::{FrameViewer::*, *};
use std::{sync::Arc, time::Duration};
use support::{FakeEgress, action, guard};
use tokio::{
    sync::broadcast::error::TryRecvError,
    time::{sleep, timeout},
};
use tokio_tungstenite::{connect_async, tungstenite::Message};

struct World {
    pool: Arc<ChromiumBrowserPool>,
    backend: Arc<MockCdpBackend>,
    egress: Arc<FakeEgress>,
    data: tempfile::TempDir,
}

async fn world(max_sessions: usize, warm_pool_size: usize) -> World {
    let data = tempfile::tempdir().unwrap();
    let config = SondeConfig {
        data_dir: data.path().to_owned(),
        max_sessions,
        warm_pool_size,
        fallback_proxies: vec!["http://93.184.215.14:8080".parse().unwrap()],
        ..SondeConfig::default()
    };
    let backend = MockCdpBackend::new();
    let egress = Arc::new(FakeEgress::default());
    let options = BrowserOptions {
        disconnect_grace: Duration::from_millis(50),
        ..BrowserOptions::default()
    };
    let pool = ChromiumBrowserPool::with_backend(
        config.clone(),
        guard(&config),
        egress.clone(),
        backend.clone(),
        options,
    )
    .await
    .unwrap();
    World {
        pool: Arc::new(pool),
        backend,
        egress,
        data,
    }
}

impl World {
    async fn create(&self) -> SessionInfo {
        self.with(CreateSessionRequest::default()).await
    }
    async fn with(&self, req: CreateSessionRequest) -> SessionInfo {
        self.pool.create(req).await.unwrap()
    }
    fn browser(&self) -> Arc<MockCdpTransport> {
        self.backend.browsers().pop().unwrap()
    }
    fn temp_dirs(&self) -> usize {
        let runs = std::fs::read_dir(self.data.path().join("browser/run")).unwrap();
        let count = |d: std::path::PathBuf| std::fs::read_dir(d).map_or(0, |d| d.count());
        runs.flatten()
            .map(|run| count(run.path().join("temp")) + count(run.path().join("downloads")))
            .sum()
    }
}

async fn eventually(what: &str, mut check: impl AsyncFnMut() -> bool) {
    for _ in 0..500 {
        if check().await {
            return;
        }
        sleep(Duration::from_millis(5)).await;
    }
    panic!("never happened: {what}");
}

fn code<T: std::fmt::Debug>(r: SondeResult<T>) -> ErrorCode {
    r.unwrap_err().code
}

// ---- takeover isolation ----

#[tokio::test]
async fn takeover_revokes_leases_and_blocks_new_ones() {
    let w = world(2, 0).await;
    let s = w.create().await;
    let lease = w.pool.acquire_cdp(&s.id).await.unwrap();
    assert!(!*lease.revoked.borrow());

    w.pool.begin_takeover(&s.id).await.unwrap();
    // Already true when `begin_takeover` returns; nothing to wait for.
    assert!(*lease.revoked.borrow());
    assert_eq!(
        code(w.pool.acquire_cdp(&s.id).await),
        ErrorCode::TakeoverActive
    );
    assert_eq!(
        code(w.pool.act(&s.id, action(PageAction::Snapshot)).await),
        ErrorCode::TakeoverActive
    );
    assert_eq!(
        code(w.pool.put_file(&s.id, "a.txt", "a".into()).await),
        ErrorCode::TakeoverActive
    );
    assert_eq!(
        code(w.pool.begin_takeover(&s.id).await),
        ErrorCode::Conflict
    );

    w.pool.end_takeover(&s.id).await.unwrap();
    w.pool.end_takeover(&s.id).await.unwrap();
    let fresh = w.pool.acquire_cdp(&s.id).await.unwrap();
    assert!(!*fresh.revoked.borrow());
    assert!(*lease.revoked.borrow(), "an old lease must stay dead");
    assert_ne!(fresh.upstream_ws_url, lease.upstream_ws_url);
    w.pool
        .act(&s.id, action(PageAction::Snapshot))
        .await
        .unwrap();
}

#[tokio::test]
async fn takeover_cuts_connected_clients_even_if_the_gateway_does_nothing() {
    let w = world(2, 0).await;
    let s = w.create().await;
    let lease = w.pool.acquire_cdp(&s.id).await.unwrap();
    let url = lease.upstream_ws_url.expose();
    assert!(!url.contains("devtools"), "Chromium's own URL leaked");
    let mut clients = Vec::new();
    for _ in 0..3 {
        clients.push(connect_async(url).await.unwrap().0);
    }
    for c in &mut clients {
        let hello = json!({"id": 1, "method": "Browser.getVersion"}).to_string();
        c.send(Message::text(hello)).await.unwrap();
        let answer = c.next().await.unwrap().unwrap().into_text().unwrap();
        assert!(answer.contains("Browser.getVersion"));
    }

    w.pool.begin_takeover(&s.id).await.unwrap();
    for c in &mut clients {
        let _ = c
            .send(Message::text(
                r#"{"id":2,"method":"Page.captureScreenshot"}"#,
            ))
            .await;
        let rest = timeout(Duration::from_secs(5), async {
            let mut texts = 0;
            while let Some(Ok(m)) = c.next().await {
                texts += usize::from(m.is_text());
            }
            texts
        });
        assert_eq!(rest.await.expect("still connected"), 0);
    }
    assert!(connect_async(url).await.is_err());
    // The old URL stays useless after the takeover.
    w.pool.end_takeover(&s.id).await.unwrap();
    assert!(connect_async(url).await.is_err());
    let fresh = w.pool.acquire_cdp(&s.id).await.unwrap();
    connect_async(fresh.upstream_ws_url.expose()).await.unwrap();
}

#[tokio::test]
async fn takeover_aborts_a_running_action_before_returning() {
    let w = world(1, 0).await;
    let s = w.create().await;
    let (pool, id) = (w.pool.clone(), s.id.clone());
    let running = tokio::spawn(async move {
        let expression = MockCdpBackend::hanging_expression();
        pool.act(&id, action(PageAction::Evaluate { expression }))
            .await
    });
    w.browser().wait_for("Runtime.evaluate", 1).await;
    timeout(Duration::from_secs(5), w.pool.begin_takeover(&s.id))
        .await
        .expect("takeover must not wait for the agent")
        .unwrap();
    assert_eq!(code(running.await.unwrap()), ErrorCode::TakeoverActive);
}

#[tokio::test]
async fn live_view_gets_no_frames_during_a_takeover() {
    let w = world(1, 0).await;
    let s = w.create().await;
    let browser = w.browser();
    let mut live = w.pool.subscribe_frames(&s.id, LiveView).await.unwrap();
    assert_eq!(
        code(w.pool.subscribe_frames(&s.id, Takeover).await),
        ErrorCode::Conflict
    );
    browser.wait_for("Page.startScreencast", 1).await;
    browser.paint(b"before");
    assert_eq!(&live.recv().await.unwrap().jpeg[..], b"before");

    w.pool.begin_takeover(&s.id).await.unwrap();
    let mut control = w.pool.subscribe_frames(&s.id, Takeover).await.unwrap();
    let mut late = w.pool.subscribe_frames(&s.id, LiveView).await.unwrap();
    browser.wait_for("Page.startScreencast", 2).await;
    for _ in 0..5 {
        browser.paint(b"secret");
        assert_eq!(&control.recv().await.unwrap().jpeg[..], b"secret");
    }
    assert_eq!(live.try_recv(), Err(TryRecvError::Empty));
    assert_eq!(late.try_recv(), Err(TryRecvError::Empty));

    // A frame painted under control but still queued must not surface afterwards.
    browser.paint(b"secret");
    w.pool.end_takeover(&s.id).await.unwrap();
    let casts = browser.count("Page.startScreencast");
    browser.wait_for("Page.startScreencast", casts.max(3)).await;
    loop {
        browser.paint(b"after");
        if let Ok(frame) = timeout(Duration::from_millis(50), live.recv()).await {
            assert_eq!(&frame.unwrap().jpeg[..], b"after");
            break;
        }
    }
    while let Ok(frame) = control.recv().await {
        assert_eq!(&frame.jpeg[..], b"secret");
    }
    // Typed secrets are wiped before agents return.
    let calls = browser.calls();
    assert!(calls.iter().any(|(_, p)| {
        p["expression"]
            .as_str()
            .is_some_and(|e| e.ends_with("scrub()"))
    }));
}

#[tokio::test(start_paused = true)]
async fn a_tab_that_cannot_be_cleared_never_reaches_the_agent() {
    let w = world(1, 0).await;
    let s = w.create().await;
    let browser = w.browser();
    w.pool.begin_takeover(&s.id).await.unwrap();
    browser.hang_on("scrub");
    w.pool.end_takeover(&s.id).await.unwrap();
    assert!(
        browser
            .calls()
            .contains(&("Target.closeTarget".into(), json!({"targetId": "page-1"})))
    );
    // The session goes on with an empty tab.
    let snapshot = w.pool.act(&s.id, action(PageAction::Snapshot)).await;
    snapshot.unwrap();

    // Not even closing it works: then nobody gets the session.
    w.pool.begin_takeover(&s.id).await.unwrap();
    browser.hang_on("Target.closeTarget");
    w.pool.end_takeover(&s.id).await.unwrap();
    assert!(w.pool.acquire_cdp(&s.id).await.is_err());
    eventually("the session ends", async || {
        w.pool.get(&s.id).await.unwrap().state == SessionState::Closed
    })
    .await;
}

#[tokio::test]
async fn input_works_only_during_a_takeover() {
    let w = world(1, 0).await;
    let s = w.create().await;
    let text = || InputEvent::Text {
        text: "hunter2".into(),
    };
    assert_eq!(
        code(w.pool.dispatch_input(&s.id, text()).await),
        ErrorCode::Conflict
    );
    w.pool.begin_takeover(&s.id).await.unwrap();
    w.pool.dispatch_input(&s.id, text()).await.unwrap();
    let calls = w.browser().calls();
    assert!(calls.contains(&("Input.insertText".into(), json!({"text": "hunter2"}))));
    w.pool.end_takeover(&s.id).await.unwrap();
    assert_eq!(
        code(w.pool.dispatch_input(&s.id, text()).await),
        ErrorCode::Conflict
    );
}

// ---- lifecycle ----

#[tokio::test]
async fn capacity_profiles_and_validation() {
    let w = world(2, 0).await;
    let profile = |p: &str| CreateSessionRequest {
        profile_id: Some(p.into()),
        ..CreateSessionRequest::default()
    };
    let a = w.with(profile("work")).await;
    assert_eq!(
        code(w.pool.create(profile("work")).await),
        ErrorCode::Conflict
    );
    w.create().await;
    let full = w.pool.create(CreateSessionRequest::default()).await;
    assert_eq!(code(full), ErrorCode::CapacityExhausted);
    assert_eq!(
        w.pool.stats().await,
        PoolStats {
            active: 2,
            warm: 0,
            max: 2
        }
    );

    let closed = w.pool.close(&a.id).await.unwrap();
    assert_eq!(closed.state, SessionState::Closed);
    assert_eq!(w.pool.close(&a.id).await.unwrap(), closed);
    assert!(w.data.path().join("browser/profiles/work").is_dir());
    w.with(profile("work")).await;

    for bad in ["", "../up", "a/b", ".", "ü"] {
        assert_eq!(
            code(w.pool.create(profile(bad)).await),
            ErrorCode::InvalidRequest
        );
    }
    let never = CreateSessionRequest {
        timeout_secs: 0,
        ..Default::default()
    };
    assert_eq!(code(w.pool.create(never).await), ErrorCode::InvalidRequest);
    let ssrf = CreateSessionRequest {
        proxy: Some("http://169.254.169.254:80".parse().unwrap()),
        ..Default::default()
    };
    assert_eq!(code(w.pool.create(ssrf).await), ErrorCode::EgressBlocked);
    assert_eq!(code(w.pool.get("sess_nope").await), ErrorCode::NotFound);
}

#[tokio::test(start_paused = true)]
async fn sessions_expire_and_leave_nothing_behind() {
    let w = world(1, 0).await;
    let mut events = w.pool.subscribe();
    let s = w
        .with(CreateSessionRequest {
            timeout_secs: 60,
            ..Default::default()
        })
        .await;
    assert_eq!((s.expires_at - s.created_at).num_seconds(), 60);
    let lease = w.pool.acquire_cdp(&s.id).await.unwrap();
    let mut frames = w.pool.subscribe_frames(&s.id, LiveView).await.unwrap();
    sleep(Duration::from_secs(55)).await;
    assert_eq!(w.pool.get(&s.id).await.unwrap().state, SessionState::Ready);
    sleep(Duration::from_secs(10)).await;
    let mut seen = Vec::new();
    while !seen.contains(&SessionState::Closed) {
        seen.push(events.recv().await.unwrap().state);
    }
    use SessionState::*;
    assert_eq!(seen, [Starting, Ready, Closing, Closed]);
    assert!(*lease.revoked.borrow());
    assert!(frames.recv().await.is_err());
    assert_eq!(w.backend.alive(), 0);
    assert_eq!(w.egress.open_ids(), Vec::<String>::new());
    assert_eq!(w.temp_dirs(), 0);
    // Its slot is free again.
    w.create().await;
}

#[tokio::test]
async fn egress_is_opened_and_closed_with_each_session() {
    let w = world(3, 0).await;
    let direct = w.create().await;
    let proxy: ProxyConfig = "http://u:p@93.184.215.14:8080".parse().unwrap();
    let proxied = w
        .with(CreateSessionRequest {
            proxy: Some(proxy.clone()),
            ..Default::default()
        })
        .await;
    assert!(!direct.has_proxy && proxied.has_proxy);
    let opened = w.egress.opened.lock().unwrap().clone();
    assert_eq!(opened[0].1, ProxyRoute::Direct);
    assert_eq!(opened[1].1, ProxyRoute::Upstream(proxy));
    assert!(w.egress.closed.lock().unwrap().is_empty());

    w.pool.close(&proxied.id).await.unwrap();
    assert_eq!(*w.egress.closed.lock().unwrap(), [opened[1].0.clone()]);
    w.pool.close(&direct.id).await.unwrap();
    assert_eq!(
        *w.egress.closed.lock().unwrap(),
        [opened[1].0.clone(), opened[0].0.clone()]
    );

    // A failed launch gives its listener back as well.
    w.backend.fail_launches(true);
    let failed = w.pool.create(CreateSessionRequest::default()).await;
    assert_eq!(code(failed), ErrorCode::BrowserUnavailable);
    assert!(w.egress.open_ids().is_empty());
    assert_eq!((w.temp_dirs(), w.pool.stats().await.active), (0, 0));
}

#[tokio::test]
async fn a_crash_ends_the_session_and_frees_its_slot() {
    let w = world(1, 0).await;
    let s = w.create().await;
    let lease = w.pool.acquire_cdp(&s.id).await.unwrap();
    w.browser().crash();
    eventually("crashed", async || {
        w.pool.get(&s.id).await.unwrap().state == SessionState::Crashed
    })
    .await;
    assert!(*lease.revoked.borrow());
    assert_eq!(code(w.pool.acquire_cdp(&s.id).await), ErrorCode::Conflict);
    assert!(w.egress.open_ids().is_empty());
    assert_eq!(
        w.pool.close(&s.id).await.unwrap().state,
        SessionState::Crashed
    );
    w.create().await;
}

#[tokio::test]
async fn warm_browsers_are_used_once_and_only_when_they_fit() {
    let w = world(3, 1).await;
    let warm = async |n: usize| w.pool.stats().await.warm == n;
    eventually("a spare", async || warm(1).await).await;
    assert_eq!(w.backend.browsers().len(), 1);
    let a = w.create().await;
    // Taken from stock, then restocked.
    eventually("a new spare", async || {
        w.backend.browsers().len() == 2 && warm(1).await
    })
    .await;
    w.with(CreateSessionRequest {
        user_agent: Some("X".into()),
        ..Default::default()
    })
    .await;
    assert_eq!(w.backend.browsers().len(), 3);
    assert_eq!(w.backend.specs()[2].user_agent.as_deref(), Some("X"));
    // At the limit, the spare makes room for a session that cannot use it.
    let b = CreateSessionRequest {
        stealth: false,
        ..Default::default()
    };
    w.with(b).await;
    assert_eq!(
        w.pool.stats().await,
        PoolStats {
            active: 3,
            warm: 0,
            max: 3
        }
    );
    assert_eq!(w.backend.alive(), 3);

    w.pool.close(&a.id).await.unwrap();
    eventually("restocked", async || warm(1).await).await;
    w.pool.shutdown().await;
    assert_eq!(w.backend.alive(), 0);
    assert!(w.egress.open_ids().is_empty());
    assert_eq!(w.temp_dirs(), 0);
    let after = w.pool.create(CreateSessionRequest::default()).await;
    assert_eq!(code(after), ErrorCode::BrowserUnavailable);
}

#[tokio::test]
async fn pools_share_a_data_directory_but_not_a_profile() {
    let w = world(2, 1).await;
    let work = || CreateSessionRequest {
        profile_id: Some("work".into()),
        ..CreateSessionRequest::default()
    };
    w.with(work()).await;
    let World {
        pool,
        backend,
        egress,
        data,
    } = w;
    // What a killed process leaves behind.
    let leftover = data.path().join("browser/run/run_dead");
    std::fs::create_dir_all(leftover.join("temp/b_x")).unwrap();

    let config = SondeConfig {
        data_dir: data.path().to_owned(),
        warm_pool_size: 0,
        ..Default::default()
    };
    let second = ChromiumBrowserPool::with_backend(
        config.clone(),
        guard(&config),
        Arc::new(FakeEgress::default()),
        MockCdpBackend::new(),
        BrowserOptions::default(),
    )
    .await
    .unwrap();
    assert!(!leftover.exists());
    assert!(backend.alive() > 0, "the first pool keeps its browsers");
    second
        .create(CreateSessionRequest::default())
        .await
        .unwrap();
    assert_eq!(code(second.create(work()).await), ErrorCode::Conflict);

    drop(pool);
    eventually("all stopped", async || {
        backend.alive() == 0 && egress.open_ids().is_empty()
    })
    .await;
    eventually("profile released", async || {
        second.create(work()).await.is_ok()
    })
    .await;
    second.shutdown().await;
    drop(second);
    eventually("run directories gone", async || {
        std::fs::read_dir(data.path().join("browser/run"))
            .unwrap()
            .count()
            == 0
    })
    .await;
}

#[tokio::test]
async fn an_abandoned_create_frees_its_slot() {
    let w = world(1, 0).await;
    for _ in 0..20 {
        let create = w.pool.create(CreateSessionRequest::default());
        let _ = timeout(Duration::from_micros(300), create).await;
        for s in w.pool.list().await.unwrap() {
            if s.state == SessionState::Ready {
                w.pool.close(&s.id).await.unwrap();
            }
        }
        eventually("slot free", async || w.pool.stats().await.active == 0).await;
    }
    eventually("no leaks", async || {
        w.backend.alive() == 0 && w.egress.open_ids().is_empty() && w.temp_dirs() == 0
    })
    .await;
}

// ---- CDP clients ----

#[tokio::test]
async fn relay_screens_commands_and_rejects_strangers() {
    let w = world(1, 0).await;
    let s = w.create().await;
    let lease = w.pool.acquire_cdp(&s.id).await.unwrap();
    let url = lease.upstream_ws_url.expose();
    let (base, _) = url.rsplit_once('/').unwrap();
    assert!(
        connect_async(format!("{base}/{}", "0".repeat(64)))
            .await
            .is_err()
    );
    assert!(
        connect_async(url.replace(&s.id, "sess_other"))
            .await
            .is_err()
    );
    // A web page that somehow knows the URL.
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut page = url.into_client_request().unwrap();
    page.headers_mut()
        .insert("origin", "http://evil.example".parse().unwrap());
    assert!(connect_async(page).await.is_err());

    let (mut c, _) = connect_async(url).await.unwrap();
    let mut ask = async |m: Value| -> Value {
        c.send(Message::text(m.to_string())).await.unwrap();
        let answer = c.next().await.unwrap().unwrap();
        serde_json::from_str(answer.to_text().unwrap()).unwrap()
    };
    let refused = ask(json!({"id": 1, "method": "Page.navigate",
                             "params": {"url": "file:///etc/passwd"}}))
    .await;
    assert!(refused["error"].is_object());
    let moved = ask(json!({"id": 2, "method": "Browser.setDownloadBehavior",
                           "params": {"behavior": "allow", "downloadPath": "/etc"}}))
    .await;
    let path = moved["result"]["echo"]["params"]["downloadPath"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        path.contains("/browser/run/") && path.contains("/downloads/"),
        "{path}"
    );
    // Puppeteer's `browser.close()` ends the session, not just the process.
    assert_eq!(
        ask(json!({"id": 3, "method": "Browser.close"})).await["result"],
        json!({})
    );
    eventually("closed", async || {
        w.pool.get(&s.id).await.unwrap().state == SessionState::Closed
    })
    .await;
}

#[tokio::test]
async fn keep_alive_decides_what_a_disconnect_means() {
    let w = world(3, 0).await;
    let visit = async |keep_alive: bool| {
        let s = w
            .with(CreateSessionRequest {
                keep_alive,
                ..Default::default()
            })
            .await;
        let lease = w.pool.acquire_cdp(&s.id).await.unwrap();
        drop(connect_async(lease.upstream_ws_url.expose()).await.unwrap());
        s.id
    };
    let (kept, dropped, taken) = (visit(true).await, visit(false).await, visit(false).await);
    // A takeover within the grace period keeps the session.
    w.pool.begin_takeover(&taken).await.unwrap();
    eventually("closed", async || {
        w.pool.get(&dropped).await.unwrap().state == SessionState::Closed
    })
    .await;
    sleep(Duration::from_millis(150)).await;
    assert_eq!(w.pool.get(&kept).await.unwrap().state, SessionState::Ready);
    assert_eq!(
        w.pool.get(&taken).await.unwrap().state,
        SessionState::InTakeover
    );
}

// ---- pages ----

#[tokio::test]
async fn actions_follow_the_newest_tab() {
    let w = world(1, 0).await;
    let s = w.create().await;
    let url = Url::parse("https://example.com/").unwrap();
    let snap = w
        .pool
        .act(
            &s.id,
            PageActionRequest {
                action: PageAction::Navigate { url },
                screenshot: true,
            },
        )
        .await
        .unwrap();
    assert_eq!(snap.elements[0].r#ref, "e1");
    assert!(snap.screenshot_png_base64.is_some());
    for (bad, want) in [
        ("file:///etc/passwd", ErrorCode::InvalidRequest),
        ("http://127.0.0.1/", ErrorCode::EgressBlocked),
    ] {
        let url = Url::parse(bad).unwrap();
        let r = w
            .pool
            .act(&s.id, action(PageAction::Navigate { url }))
            .await;
        assert_eq!(code(r), want);
    }

    let browser = w.browser();
    let mut live = w.pool.subscribe_frames(&s.id, LiveView).await.unwrap();
    browser.wait_for("Page.startScreencast", 1).await;
    let attached = |b: &MockCdpTransport, target: &str| {
        let calls = b.calls();
        let to = |(m, p): &&(String, Value)| m == "Page.startScreencast" || p["targetId"] == target;
        calls.iter().filter(to).count()
    };
    let popup = browser.open_page();
    // Own session plus frame stream.
    eventually("the stream moved", async || attached(&browser, &popup) >= 3).await;
    browser.close_page(&popup);
    browser.close_page("page-1");
    // The last tab is replaced, so the session stays usable.
    browser.wait_for("Target.createTarget", 1).await;
    w.pool
        .act(&s.id, action(PageAction::Snapshot))
        .await
        .unwrap();
    eventually("painting", async || {
        browser.paint(b"x");
        live.try_recv().is_ok()
    })
    .await;
}

#[tokio::test]
async fn renders_share_a_browser_but_not_a_route() {
    let w = world(1, 0).await;
    let request = |proxy: Option<&str>| RenderRequest {
        url: Url::parse("https://example.com/").unwrap(),
        headers: HeaderList::default(),
        profile: BrowserProfile::default(),
        proxy: proxy.map(|p| p.parse().unwrap()),
        wait_ms: 0,
        timeout_ms: 10_000,
        solve_challenges: false,
        via_fallback: false,
    };
    let page = w.pool.render_page(request(None), true).await.unwrap();
    assert_eq!(page.response.status, 200);
    assert_eq!(page.title, "Mock");
    assert!(page.response.body.starts_with(b"<!DOCTYPE html>"));
    assert!(page.screenshot_png.unwrap().starts_with(b"\x89PNG"));
    w.pool
        .render(request(Some("socks5://93.184.215.14:1080")))
        .await
        .unwrap();

    let mut refused_before = request(None);
    refused_before.via_fallback = true;
    w.pool.render(refused_before).await.unwrap();

    assert_eq!(w.backend.browsers().len(), 1);
    let browser = w.browser();
    assert_eq!(browser.count("Target.createBrowserContext"), 3);
    assert_eq!(browser.count("Target.disposeBrowserContext"), 3);
    // One listener for the process, one per render; only the former is still open.
    let routes: Vec<_> = w
        .egress
        .opened
        .lock()
        .unwrap()
        .iter()
        .map(|o| o.1.clone())
        .collect();
    assert_eq!(routes[..2], [ProxyRoute::Direct, ProxyRoute::Direct]);
    assert!(matches!(routes[2], ProxyRoute::Upstream(_)));
    assert!(matches!(&routes[3], ProxyRoute::Upstream(p) if p.port == 8080));
    assert_eq!(w.egress.open_ids().len(), 1);
    assert_eq!(w.pool.stats().await.active, 0);

    let mut local = request(None);
    local.url = Url::parse("http://10.0.0.1/").unwrap();
    assert_eq!(code(w.pool.render(local).await), ErrorCode::EgressBlocked);
    w.pool.shutdown().await;
    assert_eq!((w.backend.alive(), w.egress.open_ids().len()), (0, 0));
}

// ---- any order of calls ----

#[derive(Debug, Clone, Copy)]
enum Step {
    Create,
    Begin(usize),
    End(usize),
    Close(usize),
    Crash(usize),
    Act(usize),
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        3 => Just(Step::Create),
        4 => (0..4usize).prop_map(Step::Begin),
        4 => (0..4usize).prop_map(Step::End),
        1 => (0..4usize).prop_map(Step::Close),
        1 => (0..4usize).prop_map(Step::Crash),
        2 => (0..4usize).prop_map(Step::Act),
    ]
}

/// Runs the steps against a plain list of expected states.
async fn check_model(steps: Vec<Step>) {
    use SessionState::*;
    const MAX: usize = 2;
    let w = world(MAX, 0).await;
    let mut model: Vec<(String, SessionState, Arc<MockCdpTransport>)> = Vec::new();
    for step in steps {
        let active = model.iter().filter(|m| !m.1.is_terminal()).count();
        match step {
            Step::Create => {
                let made = w.pool.create(CreateSessionRequest::default()).await;
                assert_eq!(made.is_ok(), active < MAX);
                if let Ok(info) = made {
                    model.push((info.id, Ready, w.browser()));
                }
            }
            Step::Begin(i) => {
                if let Some((id, state, _)) = model.get_mut(i) {
                    let lease = w.pool.acquire_cdp(id).await;
                    let begun = w.pool.begin_takeover(id).await;
                    assert_eq!(begun.is_ok(), *state == Ready);
                    if begun.is_ok() {
                        assert!(*lease.unwrap().revoked.borrow());
                        *state = InTakeover;
                    }
                }
            }
            Step::End(i) => {
                if let Some((id, state, _)) = model.get_mut(i) {
                    w.pool.end_takeover(id).await.unwrap();
                    if *state == InTakeover {
                        *state = Ready;
                    }
                }
            }
            Step::Close(i) => {
                if let Some((id, state, _)) = model.get_mut(i) {
                    w.pool.close(id).await.unwrap();
                    if !state.is_terminal() {
                        *state = Closed;
                    }
                }
            }
            Step::Crash(i) => {
                if let Some((id, state, browser)) = model.get_mut(i)
                    && !state.is_terminal()
                {
                    browser.crash();
                    let id = id.clone();
                    eventually("crash noticed", async || {
                        w.pool.get(&id).await.unwrap().state == Crashed
                    })
                    .await;
                    *state = Crashed;
                }
            }
            Step::Act(i) => {
                if let Some((id, state, _)) = model.get(i) {
                    let done = w.pool.act(id, action(PageAction::Snapshot)).await;
                    assert_eq!(done.is_ok(), *state == Ready);
                }
            }
        }
        let mut live = 0;
        for (id, state, _) in &model {
            assert_eq!(w.pool.get(id).await.unwrap().state, *state);
            assert_eq!(w.pool.acquire_cdp(id).await.is_ok(), *state == Ready);
            let control = w.pool.subscribe_frames(id, Takeover).await;
            assert_eq!(control.is_ok(), *state == InTakeover);
            live += usize::from(!state.is_terminal());
        }
        // One process and one egress listener per live session, always.
        assert_eq!(w.pool.stats().await.active, live);
        assert_eq!(w.backend.alive(), live);
        assert_eq!(w.egress.open_ids().len(), live);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]
    #[test]
    fn any_order_of_calls_matches_the_model(steps in prop::collection::vec(step(), 1..24)) {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(check_model(steps));
    }
}
