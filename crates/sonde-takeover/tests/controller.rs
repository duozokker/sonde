mod common;

use common::*;
use sonde_proto::*;
use std::time::Duration;
use tokio::{sync::broadcast::error::TryRecvError, time::sleep};

#[tokio::test(start_paused = true)]
async fn ticket_is_in_the_fragment_and_never_in_debug_output() {
    let rig = Rig::new();
    let session = rig.session().await;
    let ticket = rig.ticket(&session).await;
    let token = ticket.token.expose();
    let url: Url = ticket.url.expose().parse().unwrap();

    assert_eq!(url.fragment(), Some(format!("ticket={token}").as_str()));
    assert_eq!(url.query(), None);
    assert_eq!(url.path(), format!("/takeover/{}", ticket.takeover_id));
    let (sent_to_server, _) = ticket.url.expose().split_once('#').unwrap();
    assert!(!sent_to_server.contains(token));
    assert!(token.len() >= 43, "256 bits need 43 base64 characters");
    assert!(!format!("{ticket:?}").contains(token));

    let info = rig.takeover.info(&ticket.takeover_id).await.unwrap();
    assert!(!serde_json::to_string(&info).unwrap().contains(token));
}

#[tokio::test(start_paused = true)]
async fn redeem_works_once_and_revokes_agents_first() {
    let rig = Rig::new();
    let session = rig.session().await;
    let lease = rig.pool.acquire_cdp(&session).await.unwrap();
    let ticket = rig.ticket(&session).await;
    let (id, token) = (ticket.takeover_id.as_str(), ticket.token.expose());
    assert_eq!(rig.session_state(&session).await, SessionState::Ready);

    // A wrong guess neither works nor spends the ticket.
    let wrong = rig.takeover.redeem(id, "wrong").await;
    assert_eq!(code(wrong), ErrorCode::TicketInvalid);
    assert_eq!(rig.pool.count("begin"), 0);

    let grant = rig.takeover.redeem(id, token).await.unwrap();
    assert!(*lease.revoked.borrow());
    assert_eq!(
        code(rig.pool.acquire_cdp(&session).await),
        ErrorCode::TakeoverActive
    );
    assert_ne!(grant.control_token.expose(), token);
    assert_eq!(grant.reason, "2FA login required");

    let replay = rig.takeover.redeem(id, token).await;
    assert_eq!(code(replay), ErrorCode::TicketInvalid);
    let unknown = rig.takeover.redeem("take_unknown", token).await;
    assert_eq!(code(unknown), ErrorCode::TicketInvalid);
    assert_eq!(rig.pool.count("begin"), 1);
    assert_eq!(
        rig.state(id).await,
        TakeoverState::Active,
        "replay must not disturb it"
    );
}

#[tokio::test(start_paused = true)]
async fn concurrent_redeems_have_one_winner() {
    let rig = Rig::new();
    let session = rig.session().await;
    let ticket = rig.ticket(&session).await;
    *rig.pool.begin_delay.lock().unwrap() = Duration::from_millis(50);
    let attempts = (0..16).map(|_| {
        rig.takeover
            .redeem(&ticket.takeover_id, ticket.token.expose())
    });
    let results = futures_util::future::join_all(attempts).await;
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
    assert_eq!(rig.pool.count("begin"), 1);
}

#[tokio::test(start_paused = true)]
async fn finish_returns_the_session_and_tells_agents() {
    let rig = Rig::new();
    let session = rig.session().await;
    let mut events = rig.takeover.subscribe();
    let grant = rig.grant(&session).await;
    let (id, control) = (grant.takeover_id.as_str(), grant.control_token.expose());

    let wrong = rig.takeover.finish(id, "wrong", None).await;
    assert_eq!(code(wrong), ErrorCode::TicketInvalid);
    assert_eq!(rig.pool.count("end"), 0);

    let info = rig
        .takeover
        .finish(id, control, Some(" logged in ".into()))
        .await
        .unwrap();
    assert_eq!(info.state, TakeoverState::Finished);
    assert_eq!(info.note.as_deref(), Some("logged in"));
    assert_eq!((rig.pool.count("begin"), rig.pool.count("end")), (1, 1));
    assert_eq!(rig.session_state(&session).await, SessionState::Ready);
    rig.pool.acquire_cdp(&session).await.unwrap();

    assert!(matches!(
        events.recv().await.unwrap(),
        TakeoverEvent::Started { .. }
    ));
    let finished = events.recv().await.unwrap();
    assert_eq!(
        finished,
        TakeoverEvent::Finished {
            takeover_id: id.into(),
            session_id: session.clone(),
            note: Some("logged in".into()),
        }
    );

    // The old token is dead and the session is free for another takeover.
    for result in [
        rig.takeover.input(id, control, text("x")).await,
        rig.takeover.finish(id, control, None).await.map(drop),
        rig.takeover.frames(id, control).await.map(drop),
    ] {
        assert_eq!(code(result), ErrorCode::TicketInvalid);
    }
    rig.ticket(&session).await;
}

#[tokio::test(start_paused = true)]
async fn cancelling_a_finished_takeover_does_not_touch_the_session() {
    let rig = Rig::new();
    let session = rig.session().await;
    let first = rig.grant(&session).await;
    let finished = rig
        .takeover
        .finish(&first.takeover_id, first.control_token.expose(), None)
        .await
        .unwrap();
    // The next human is already in control of the same session.
    let second = rig.grant(&session).await;
    let calls = rig.pool.calls.lock().unwrap().clone();
    let mut events = rig.takeover.subscribe();

    for _ in 0..3 {
        let info = rig.takeover.cancel(&first.takeover_id).await.unwrap();
        assert_eq!(info, finished);
    }
    assert_eq!(*rig.pool.calls.lock().unwrap(), calls);
    assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
    assert_eq!(rig.session_state(&session).await, SessionState::InTakeover);
    assert_eq!(rig.state(&second.takeover_id).await, TakeoverState::Active);
}

#[tokio::test(start_paused = true)]
async fn cancel_ends_pending_and_active_takeovers() {
    let rig = Rig::new();
    let session = rig.session().await;
    let ticket = rig.ticket(&session).await;
    let info = rig.takeover.cancel(&ticket.takeover_id).await.unwrap();
    assert_eq!(info.state, TakeoverState::Cancelled);
    assert_eq!(
        rig.pool.count("end"),
        0,
        "a pending takeover never locked the session"
    );
    let late = rig
        .takeover
        .redeem(&ticket.takeover_id, ticket.token.expose())
        .await;
    assert_eq!(code(late), ErrorCode::TicketInvalid);

    let grant = rig.grant(&session).await;
    rig.takeover.cancel(&grant.takeover_id).await.unwrap();
    assert_eq!(rig.session_state(&session).await, SessionState::Ready);
    assert_eq!(rig.pool.count("close"), 0);
    assert_eq!(code(rig.takeover.cancel("nope").await), ErrorCode::NotFound);
}

#[tokio::test(start_paused = true)]
async fn cancel_during_redeem_leaves_the_session_unlocked() {
    let rig = Rig::new();
    let session = rig.session().await;
    let ticket = rig.ticket(&session).await;
    *rig.pool.begin_delay.lock().unwrap() = Duration::from_millis(50);
    let (redeemed, cancelled) = tokio::join!(
        rig.takeover
            .redeem(&ticket.takeover_id, ticket.token.expose()),
        async {
            sleep(Duration::from_millis(10)).await;
            rig.takeover.cancel(&ticket.takeover_id).await
        }
    );
    assert_eq!(cancelled.unwrap().state, TakeoverState::Cancelled);
    assert_eq!(rig.session_state(&session).await, SessionState::Ready);
    let control = redeemed.unwrap().control_token;
    let input = rig
        .takeover
        .input(&ticket.takeover_id, control.expose(), text("x"))
        .await;
    assert_eq!(code(input), ErrorCode::TicketInvalid);
}

#[tokio::test(start_paused = true)]
async fn abandoned_ticket_expires() {
    let rig = Rig::new();
    let session = rig.session().await;
    let mut events = rig.takeover.subscribe();
    let ticket = rig.ticket(&session).await;
    sleep(Duration::from_secs(601)).await;
    assert_eq!(rig.state(&ticket.takeover_id).await, TakeoverState::Expired);
    assert!(matches!(
        events.try_recv(),
        Ok(TakeoverEvent::Expired { .. })
    ));
    let late = rig
        .takeover
        .redeem(&ticket.takeover_id, ticket.token.expose())
        .await;
    assert_eq!(code(late), ErrorCode::TicketInvalid);
    assert_eq!(rig.pool.count("begin") + rig.pool.count("end"), 0);
    rig.ticket(&session).await;
}

#[tokio::test(start_paused = true)]
async fn abandoned_control_expires_and_unlocks_the_session() {
    let rig = Rig::new();
    let session = rig.session().await;
    // Control ends long before the ticket would have.
    let mut req = TakeoverRequest::new(&session, "2FA");
    req.control_ttl_secs = 30;
    let ticket = rig.takeover.request(req).await.unwrap();
    let id = ticket.takeover_id.as_str();
    let grant = rig
        .takeover
        .redeem(id, ticket.token.expose())
        .await
        .unwrap();
    sleep(Duration::from_secs(29)).await;
    assert_eq!(rig.session_state(&session).await, SessionState::InTakeover);
    sleep(Duration::from_secs(2)).await;
    assert_eq!(rig.session_state(&session).await, SessionState::Ready);
    assert_eq!(rig.state(id).await, TakeoverState::Expired);
    let late = rig
        .takeover
        .input(id, grant.control_token.expose(), text("x"))
        .await;
    assert_eq!(code(late), ErrorCode::TicketInvalid);
}

#[tokio::test(start_paused = true)]
async fn control_outlives_the_ticket_deadline() {
    let rig = Rig::new();
    let session = rig.session().await;
    let ticket = rig.ticket(&session).await;
    sleep(Duration::from_secs(599)).await;
    let redeemed = rig
        .takeover
        .redeem(&ticket.takeover_id, ticket.token.expose())
        .await;
    redeemed.unwrap();
    sleep(Duration::from_secs(60)).await;
    assert_eq!(rig.state(&ticket.takeover_id).await, TakeoverState::Active);
}

#[tokio::test(start_paused = true)]
async fn expiry_retries_until_the_browser_unlocks() {
    let rig = Rig::new();
    let session = rig.session().await;
    let grant = rig.grant(&session).await;
    rig.pool.end_faults.lock().unwrap().extend([
        Fault::Fail(ErrorCode::BrowserUnavailable),
        Fault::Hang,
        Fault::Fail(ErrorCode::Timeout),
    ]);
    // Even with every controller handle gone.
    let mut events = rig.takeover.subscribe();
    let pool = rig.pool.clone();
    drop(rig);
    sleep(Duration::from_secs(1000)).await;
    assert_eq!(pool.count("end"), 4);
    assert_eq!(pool.get(&session).await.unwrap().state, SessionState::Ready);
    assert_eq!(
        events.try_recv(),
        Ok(TakeoverEvent::Expired {
            takeover_id: grant.takeover_id,
            session_id: session
        })
    );
}

#[tokio::test(start_paused = true)]
async fn failed_finish_can_be_repeated() {
    let rig = Rig::new();
    let session = rig.session().await;
    let grant = rig.grant(&session).await;
    let (id, control) = (grant.takeover_id.as_str(), grant.control_token.expose());
    let fault = Fault::Fail(ErrorCode::BrowserUnavailable);
    rig.pool.end_faults.lock().unwrap().push_back(fault);
    let failed = rig.takeover.finish(id, control, None).await;
    assert_eq!(code(failed), ErrorCode::BrowserUnavailable);
    assert_eq!(rig.state(id).await, TakeoverState::Active);
    rig.takeover.finish(id, control, None).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn failed_or_hung_begin_never_leaves_the_session_locked() {
    for fault in [Fault::Fail(ErrorCode::Internal), Fault::Hang] {
        let rig = Rig::new();
        let session = rig.session().await;
        let ticket = rig.ticket(&session).await;
        rig.pool.begin_faults.lock().unwrap().push_back(fault);
        // Unlocking fails at first, too.
        let end_fault = Fault::Fail(ErrorCode::Internal);
        rig.pool.end_faults.lock().unwrap().push_back(end_fault);
        let id = ticket.takeover_id.as_str();
        rig.takeover
            .redeem(id, ticket.token.expose())
            .await
            .unwrap_err();
        sleep(Duration::from_secs(5)).await;
        assert!(rig.state(id).await.is_terminal());
        assert_eq!(rig.pool.count("end"), 2);
        rig.grant(&session).await;
    }
}

#[tokio::test(start_paused = true)]
async fn begin_conflict_leaves_the_other_takeover_alone() {
    let rig = Rig::new();
    let session = rig.session().await;
    let ticket = rig.ticket(&session).await;
    rig.pool.begin_takeover(&session).await.unwrap();
    let refused = rig
        .takeover
        .redeem(&ticket.takeover_id, ticket.token.expose())
        .await;
    assert_eq!(code(refused), ErrorCode::Conflict);
    assert_eq!(
        rig.state(&ticket.takeover_id).await,
        TakeoverState::Cancelled
    );
    assert_eq!(rig.pool.count("end"), 0);
    assert_eq!(rig.session_state(&session).await, SessionState::InTakeover);
}

#[tokio::test(start_paused = true)]
async fn abandoned_redeem_call_still_completes_and_expires() {
    let rig = Rig::new();
    let session = rig.session().await;
    let ticket = rig.ticket(&session).await;
    *rig.pool.begin_delay.lock().unwrap() = Duration::from_secs(5);
    // The tab closes while `begin_takeover` is still running.
    let redeem = rig
        .takeover
        .redeem(&ticket.takeover_id, ticket.token.expose());
    tokio::time::timeout(Duration::from_secs(1), redeem)
        .await
        .unwrap_err();
    sleep(Duration::from_secs(10)).await;
    assert_eq!(rig.state(&ticket.takeover_id).await, TakeoverState::Active);
    sleep(Duration::from_secs(900)).await;
    assert_eq!(rig.state(&ticket.takeover_id).await, TakeoverState::Expired);
    assert_eq!(rig.session_state(&session).await, SessionState::Ready);
}

#[tokio::test(start_paused = true)]
async fn closing_the_session_cancels_its_takeover() {
    let rig = Rig::new();
    let (pending, active) = (rig.session().await, rig.session().await);
    let ticket = rig.ticket(&pending).await;
    let grant = rig.grant(&active).await;
    let mut events = rig.takeover.subscribe();
    rig.pool.close(&pending).await.unwrap();
    rig.pool.close(&active).await.unwrap();
    settle().await;
    assert_eq!(
        rig.state(&ticket.takeover_id).await,
        TakeoverState::Cancelled
    );
    assert_eq!(
        rig.state(&grant.takeover_id).await,
        TakeoverState::Cancelled
    );
    assert_eq!(rig.pool.count("end"), 0);
    for _ in 0..2 {
        assert!(matches!(
            events.try_recv(),
            Ok(TakeoverEvent::Finished { .. })
        ));
    }
}

#[tokio::test(start_paused = true)]
async fn request_is_validated() {
    let rig = Rig::new();
    let session = rig.session().await;
    let base = TakeoverRequest::new(&session, "2FA");
    for (ticket_ttl, control_ttl) in [(0, 60), (60, 0), (u64::MAX, 60), (60, u64::MAX)] {
        let mut req = base.clone();
        (req.ticket_ttl_secs, req.control_ttl_secs) = (ticket_ttl, control_ttl);
        assert_eq!(
            code(rig.takeover.request(req).await),
            ErrorCode::InvalidRequest
        );
    }
    let long = TakeoverRequest::new(&session, "x".repeat(2001));
    assert_eq!(
        code(rig.takeover.request(long).await),
        ErrorCode::InvalidRequest
    );
    let unknown = TakeoverRequest::new("nope", "2FA");
    assert_eq!(
        code(rig.takeover.request(unknown).await),
        ErrorCode::NotFound
    );

    let grant = rig.grant(&session).await;
    assert_eq!(
        code(rig.takeover.request(base.clone()).await),
        ErrorCode::Conflict
    );
    rig.takeover.cancel(&grant.takeover_id).await.unwrap();
    rig.ticket(&session).await;
    assert_eq!(
        code(rig.takeover.request(base.clone()).await),
        ErrorCode::Conflict
    );

    rig.pool.close(&session).await.unwrap();
    settle().await;
    assert_eq!(code(rig.takeover.request(base).await), ErrorCode::Conflict);
}

#[tokio::test(start_paused = true)]
async fn input_reaches_the_browser_but_not_the_events() {
    let rig = Rig::new();
    let session = rig.session().await;
    let ticket = rig.ticket(&session).await;
    let id = ticket.takeover_id.as_str();
    // The ticket itself never grants control.
    let early = rig
        .takeover
        .input(id, ticket.token.expose(), text("x"))
        .await;
    assert_eq!(code(early), ErrorCode::TicketInvalid);

    let grant = rig
        .takeover
        .redeem(id, ticket.token.expose())
        .await
        .unwrap();
    let control = grant.control_token.expose();
    let mut events = rig.takeover.subscribe();
    assert_eq!(
        code(rig.takeover.input(id, "wrong", text("x")).await),
        ErrorCode::TicketInvalid
    );
    for _ in 0..500 {
        rig.takeover
            .input(id, control, text("hunter2"))
            .await
            .unwrap();
    }
    assert_eq!(
        rig.mock.received_input(&session),
        vec![text("hunter2"); 500]
    );
    let event = events.try_recv().unwrap();
    assert!(matches!(event, TakeoverEvent::HumanInput { .. }));
    assert!(!serde_json::to_string(&event).unwrap().contains("hunter2"));
    assert_eq!(
        events.try_recv(),
        Err(TryRecvError::Empty),
        "activity is throttled"
    );
}

#[tokio::test(start_paused = true)]
async fn frames_stop_with_the_takeover() {
    let rig = Rig::new();
    let session = rig.session().await;
    let first = rig.grant(&session).await;
    let (id, control) = (first.takeover_id.as_str(), first.control_token.expose());
    assert_eq!(
        code(rig.takeover.frames(id, "wrong").await),
        ErrorCode::TicketInvalid
    );

    let mut frames = rig.takeover.frames(id, control).await.unwrap();
    assert_eq!(rig.pool.count("frames:Takeover"), 1);
    assert_eq!(rig.pool.count("frames"), 1);
    rig.mock.push_frame(&session, frame(1));
    assert_eq!(frames.recv().await.unwrap(), frame(1));

    rig.takeover.finish(id, control, None).await.unwrap();
    // The mock keeps one frame channel per session, so this is the leak to prevent.
    let _second = rig.grant(&session).await;
    rig.mock.push_frame(&session, frame(2));
    settle().await;
    assert!(
        frames.recv().await.is_err(),
        "the first human must not see the second one"
    );
}
