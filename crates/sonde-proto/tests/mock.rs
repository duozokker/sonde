//! The mock must obey the same state rules the real engines are held to.
#![cfg(feature = "mock")]

use sonde_proto::{mock::MockRuntime, *};

#[tokio::test]
async fn takeover_closes_agent_access() {
    let mock = MockRuntime::default();
    let rt: &dyn SondeRuntime = &mock;
    let (pool, takeover) = (rt.browser(), rt.takeover());
    let id = pool
        .create(CreateSessionRequest::default())
        .await
        .unwrap()
        .id;
    let snapshot = || PageActionRequest {
        action: PageAction::Snapshot,
        screenshot: false,
    };

    let mut lease = pool.acquire_cdp(&id).await.unwrap();
    let mut live = pool
        .subscribe_frames(&id, FrameViewer::LiveView)
        .await
        .unwrap();
    let mut events = takeover.subscribe();

    let ticket = takeover
        .request(TakeoverRequest::new(&id, "2FA"))
        .await
        .unwrap();
    pool.act(&id, snapshot())
        .await
        .expect("pending does not block the agent");
    let wrong = takeover
        .redeem(&ticket.takeover_id, "wrong")
        .await
        .unwrap_err();
    assert_eq!(wrong.code, ErrorCode::TicketInvalid);

    let grant = takeover
        .redeem(&ticket.takeover_id, ticket.token.expose())
        .await
        .unwrap();
    let reuse = takeover
        .redeem(&ticket.takeover_id, ticket.token.expose())
        .await
        .unwrap_err();
    assert_eq!(reuse.code, ErrorCode::TicketInvalid);

    assert!(*lease.revoked.borrow_and_update());
    for code in [
        pool.act(&id, snapshot()).await.unwrap_err().code,
        pool.acquire_cdp(&id).await.unwrap_err().code,
    ] {
        assert_eq!(code, ErrorCode::TakeoverActive);
    }

    let control = grant.control_token.expose();
    let mut frames = takeover.frames(&grant.takeover_id, control).await.unwrap();
    mock.push_frame(
        &id,
        ScreenFrame {
            jpeg: Bytes::new(),
            width: 1,
            height: 1,
            seq: 1,
        },
    );
    assert_eq!(frames.try_recv().unwrap().seq, 1);
    assert!(
        live.try_recv().is_err(),
        "live view must not see takeover frames"
    );

    let typed = InputEvent::Text { text: "pw".into() };
    takeover
        .input(&grant.takeover_id, control, typed.clone())
        .await
        .unwrap();
    assert_eq!(mock.received_input(&id), [typed]);

    takeover
        .finish(&grant.takeover_id, control, Some("done".into()))
        .await
        .unwrap();
    pool.act(&id, snapshot())
        .await
        .expect("agent access reopens");
    assert!(*lease.revoked.borrow(), "an old lease stays revoked");
    assert!(!*pool.acquire_cdp(&id).await.unwrap().revoked.borrow());

    assert!(matches!(
        events.recv().await.unwrap(),
        TakeoverEvent::Started { .. }
    ));
    assert!(matches!(
        events.recv().await.unwrap(),
        TakeoverEvent::HumanInput { .. }
    ));
    assert!(matches!(
        events.recv().await.unwrap(),
        TakeoverEvent::Finished { .. }
    ));
}

#[tokio::test]
async fn cancel_and_close_end_a_takeover() {
    let rt = MockRuntime::default();
    let (pool, takeover) = (rt.browser(), rt.takeover());
    let id = pool
        .create(CreateSessionRequest::default())
        .await
        .unwrap()
        .id;

    let first = takeover
        .request(TakeoverRequest::new(&id, "a"))
        .await
        .unwrap();
    takeover
        .redeem(&first.takeover_id, first.token.expose())
        .await
        .unwrap();
    takeover.cancel(&first.takeover_id).await.unwrap();
    // A second cancel must not disturb the next takeover, only report the first.
    let second = takeover
        .request(TakeoverRequest::new(&id, "b"))
        .await
        .unwrap();
    takeover
        .redeem(&second.takeover_id, second.token.expose())
        .await
        .unwrap();
    let again = takeover.cancel(&first.takeover_id).await.unwrap();
    assert_eq!(again.state, TakeoverState::Cancelled);
    assert_eq!(pool.get(&id).await.unwrap().state, SessionState::InTakeover);

    pool.close(&id).await.unwrap();
    let info = takeover.info(&second.takeover_id).await.unwrap();
    assert_eq!(info.state, TakeoverState::Cancelled);
}

#[tokio::test]
async fn engines_answer_through_dyn_runtime() {
    let rt: Box<dyn SondeRuntime> = Box::new(MockRuntime::default());
    let url = |s: &str| Url::parse(s).unwrap();

    let blocked = rt
        .fetcher()
        .fetch(FetchRequest::new(url("http://127.0.0.1/")))
        .await;
    assert_eq!(blocked.unwrap_err().code, ErrorCode::EgressBlocked);
    let proxy = ProxyConfig::parse("http://10.0.0.1:3128").unwrap();
    assert_eq!(
        rt.egress().validate_proxy(&proxy).await.unwrap_err().code,
        ErrorCode::EgressBlocked
    );

    let page = rt
        .crawler()
        .scrape(ScrapeRequest::new(url("https://e.com/")))
        .await
        .unwrap();
    assert_eq!(page.page.links[0].url, "https://e.com/next");

    let job = rt
        .crawler()
        .start(CrawlRequest::new(url("https://e.com/error")))
        .await
        .unwrap();
    let pages = rt.crawler().pages(&job.id, None, 10).await.unwrap();
    assert_eq!(
        pages.items[0].error.as_ref().unwrap().code,
        ErrorCode::Timeout
    );

    let hits = rt
        .search()
        .search(&SearchRequest::new("rust"))
        .await
        .unwrap();
    assert_eq!(hits.results.len(), 5);
}

#[tokio::test]
async fn pool_enforces_capacity_and_profiles() {
    let rt = MockRuntime::new(SondeConfig {
        max_sessions: 2,
        ..SondeConfig::default()
    });
    let pool = rt.browser();
    let with_profile = || CreateSessionRequest {
        profile_id: Some("p".into()),
        ..Default::default()
    };
    let first = pool.create(with_profile()).await.unwrap();
    assert_eq!(
        pool.create(with_profile()).await.unwrap_err().code,
        ErrorCode::Conflict
    );
    pool.create(CreateSessionRequest::default()).await.unwrap();
    let full = pool
        .create(CreateSessionRequest::default())
        .await
        .unwrap_err();
    assert_eq!(full.code, ErrorCode::CapacityExhausted);
    pool.close(&first.id).await.unwrap();
    pool.create(with_profile()).await.unwrap();
}
