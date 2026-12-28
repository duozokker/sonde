//! CDP relay, takeover and live view over a real TCP listener.

mod common;

use axum::http::StatusCode;
use common::*;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use sonde_api::{ApiState, build_router};
use sonde_proto::{Bytes, InputEvent, ScreenFrame, SondeRuntime};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio_tungstenite::tungstenite::{Error, Message};

struct Server {
    app: axum::Router,
    addr: SocketAddr,
    rt: Arc<TestRuntime>,
    cdp: UnboundedReceiver<CdpEvent>,
}

async fn server() -> Server {
    let (url, cdp) = fake_cdp().await;
    let rt = runtime(config(Some(TOKEN)), Some(url));
    let state = ApiState::new(rt.clone());
    Server {
        app: build_router(state.clone()),
        addr: listen(state).await,
        rt,
        cdp,
    }
}

impl Server {
    async fn session(&self, keep_alive: bool) -> String {
        create_session(&self.app, json!({ "keepAlive": keep_alive })).await
    }

    async fn state_of(&self, id: &str) -> String {
        get(&self.app, &format!("/v1/sessions/{id}")).await.json()["state"]
            .as_str()
            .expect("state")
            .to_owned()
    }

    /// An agent connected through the relay, proven live by a round trip.
    async fn agent(&mut self, id: &str) -> Client {
        let mut agent = ws(self.addr, &format!("/cdp/{id}"), Some(TOKEN))
            .await
            .expect("connect");
        agent.send(Message::text("ping")).await.expect("send");
        assert_eq!(next(&mut agent).await, Some(Message::text("echo:ping")));
        assert_eq!(
            cdp_event(&mut self.cdp).await,
            CdpEvent::Received("ping".into())
        );
        agent
    }

    /// Request and redeem; returns (takeover id, control token).
    async fn take_over(&self, session: &str) -> (String, String) {
        let reply = post(
            &self.app,
            &format!("/v1/sessions/{session}/takeover"),
            json!({ "reason": "2FA please" }),
        )
        .await;
        assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.text);
        let link = reply.json();
        let id = link["takeover_id"].as_str().expect("id").to_owned();
        let url = link["url"].as_str().expect("url");
        let (page, ticket) = url.split_once("#ticket=").expect("fragment");
        assert_eq!(page, format!("http://127.0.0.1:7317/takeover/{id}"));
        assert!(link.get("token").is_none(), "{link}");

        let body = Some(json!({ "ticket": ticket }));
        let path = format!("/v1/takeover/{id}/redeem");
        let grant = send(
            &self.app,
            anonymous(axum::http::Method::POST, &path, body.clone()),
        )
        .await;
        assert_eq!(grant.status, StatusCode::OK, "{}", grant.text);
        assert_eq!(grant.json()["reason"], "2FA please");
        let again = send(&self.app, anonymous(axum::http::Method::POST, &path, body)).await;
        assert_eq!(again.status, StatusCode::GONE, "single use");
        let control = grant.json()["control_token"]
            .as_str()
            .expect("control token")
            .to_owned();
        (id, control)
    }
}

fn handshake_status(result: Result<Client, Error>) -> u16 {
    match result {
        Err(Error::Http(response)) => response.status().as_u16(),
        other => panic!("expected a refused handshake, got {:?}", other.map(|_| ())),
    }
}

#[tokio::test]
async fn cdp_relays_both_directions_on_both_paths() {
    let mut s = server().await;
    let id = s.session(true).await;
    let mut agent = s.agent(&id).await;
    agent.close(None).await.expect("close");
    assert_eq!(cdp_event(&mut s.cdp).await, CdpEvent::Disconnected);

    let path = format!("/v1/sessions/{id}/cdp");
    let mut agent = ws(s.addr, &path, Some(TOKEN)).await.expect("connect");
    agent.send(Message::text("hi")).await.expect("send");
    assert_eq!(next(&mut agent).await, Some(Message::text("echo:hi")));

    let unauthorized = ws(s.addr, &path, None).await;
    assert_eq!(handshake_status(unauthorized), 401);
    let unknown = ws(s.addr, "/cdp/sess_none", Some(TOKEN)).await;
    assert_eq!(handshake_status(unknown), 404);
}

#[tokio::test]
async fn connect_url_opens_its_own_session_only() {
    let s = server().await;
    let id = s.session(true).await;
    let other = s.session(true).await;
    let session = get(&s.app, &format!("/v1/sessions/{id}")).await.json();
    let url = session["connectUrl"].as_str().expect("url").to_owned();
    let (_, key) = url.split_once("?signingKey=").expect("key");

    let own = ws(s.addr, &format!("/cdp/{id}?signingKey={key}"), None).await;
    assert!(own.is_ok(), "no header needed");
    for path in [
        format!("/cdp/{other}?signingKey={key}"),
        format!("/cdp/{id}?signingKey={}", "0".repeat(64)),
        format!("/cdp/{id}?signingKey="),
    ] {
        assert_eq!(handshake_status(ws(s.addr, &path, None).await), 401);
    }
    // A human in control locks the key out too.
    s.rt.browser().begin_takeover(&id).await.expect("takeover");
    let refused = ws(s.addr, &format!("/cdp/{id}?signingKey={key}"), None).await;
    assert_eq!(handshake_status(refused), 423);
}

#[tokio::test]
async fn a_takeover_ends_the_connect_url_and_the_api_token_gets_a_new_one() {
    let s = server().await;
    let made = post(&s.app, "/v1/sessions", json!({ "keepAlive": true })).await;
    let id = made.json()["id"].as_str().expect("id").to_owned();
    let path = |reply: Value| {
        let url = reply["connectUrl"].as_str().expect("url").to_owned();
        url.strip_prefix("ws://127.0.0.1:7317")
            .expect("base")
            .to_owned()
    };
    let read = async || path(get(&s.app, &format!("/v1/sessions/{id}")).await.json());
    let old = path(made.json());
    assert_eq!(read().await, old, "the same until something happens");
    ws(s.addr, &old, None).await.expect("connect");

    s.rt.browser().begin_takeover(&id).await.expect("takeover");
    assert!(!read().await.contains("signingKey"));
    s.rt.browser().end_takeover(&id).await.expect("end");
    assert_eq!(handshake_status(ws(s.addr, &old, None).await), 401);
    let listed = get(&s.app, "/v1/sessions").await;
    assert!(!listed.text.contains("signingKey"), "{}", listed.text);

    let new = read().await;
    assert_ne!(new, old);
    ws(s.addr, &new, None).await.expect("connect");
    assert_eq!(read().await, new);
    assert_eq!(handshake_status(ws(s.addr, &old, None).await), 401);
}

/// Browsers let any page open a WebSocket to any host and only name the page.
#[tokio::test]
async fn sockets_of_foreign_pages_are_refused() {
    let s = server().await;
    let id = s.session(true).await;
    let (takeover, _) = s.take_over(&s.session(true).await).await;
    let own = format!("http://{}", s.addr);
    for path in [
        format!("/cdp/{id}"),
        format!("/v1/sessions/{id}/cdp"),
        format!("/live/{id}/ws"),
        format!("/v1/takeover/{takeover}/ws"),
    ] {
        for foreign in ["https://evil.example", "null"] {
            let refused = ws_from(s.addr, &path, Some(TOKEN), foreign).await;
            assert_eq!(handshake_status(refused), 403, "{path} {foreign}");
        }
        let ours = ws_from(s.addr, &path, Some(TOKEN), &own).await;
        assert!(ours.is_ok(), "{path}");
    }
}

/// Follow a live view link as its page does.
async fn watch(s: &Server, id: &str, token: &str) -> Client {
    let mut socket = ws(s.addr, &format!("/live/{id}/ws"), None)
        .await
        .expect("connect");
    let auth = json!({ "type": "auth", "token": token });
    socket
        .send(Message::text(auth.to_string()))
        .await
        .expect("send");
    socket
}

#[tokio::test]
async fn a_live_view_link_opens_that_view_and_nothing_else() {
    let s = server().await;
    let (id, other) = (s.session(true).await, s.session(true).await);
    let session = get(&s.app, &format!("/v1/sessions/{id}")).await.json();
    let link = session["liveViewUrl"].as_str().expect("link");
    let (_, token) = link.split_once("#token=").expect("token");

    let mut own = watch(&s, &id, token).await;
    assert_eq!(next_json(&mut own).await["type"], "ready");
    let mut foreign = watch(&s, &other, token).await;
    assert_eq!(until_closed(&mut foreign).await, Some(4401));
    for path in [
        format!("/cdp/{id}"),
        format!("/cdp/{id}?signingKey={token}"),
    ] {
        assert_eq!(handshake_status(ws(s.addr, &path, Some(token)).await), 401);
    }
    let mut request = anonymous(axum::http::Method::GET, "/v1/sessions", None);
    let bearer = format!("Bearer {token}").parse().expect("header");
    request.headers_mut().insert("authorization", bearer);
    assert_eq!(send(&s.app, request).await.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn strangers_cannot_open_any_number_of_sockets() {
    let s = server().await;
    let id = s.session(true).await;
    let path = format!("/live/{id}/ws");
    let mut idle = Vec::new();
    for _ in 0..64 {
        idle.push(ws(s.addr, &path, None).await.expect("connect"));
    }
    for path in [&path, "/v1/takeover/take_1/ws"] {
        assert_eq!(handshake_status(ws(s.addr, path, None).await), 503);
    }
    // Those who send their token along are not affected, and a place is free again as
    // soon as someone leaves or has shown a token.
    let mut known = ws(s.addr, &path, Some(TOKEN)).await.expect("connect");
    assert_eq!(next_json(&mut known).await["type"], "ready");
    let mut shown = idle.pop().expect("socket");
    let auth = json!({ "type": "auth", "token": TOKEN });
    shown
        .send(Message::text(auth.to_string()))
        .await
        .expect("send");
    assert_eq!(next_json(&mut shown).await["type"], "ready");
    ws(s.addr, &path, None).await.expect("a free place");
}

#[tokio::test]
async fn takeover_revocation_drops_both_cdp_sockets() {
    let mut s = server().await;
    let id = s.session(false).await;
    let mut agent = s.agent(&id).await;

    s.rt.browser().begin_takeover(&id).await.expect("takeover");

    assert_eq!(until_closed(&mut agent).await, Some(1008));
    assert_eq!(cdp_event(&mut s.cdp).await, CdpEvent::Disconnected);
    let refused = ws(s.addr, &format!("/cdp/{id}"), Some(TOKEN)).await;
    assert_eq!(handshake_status(refused), 423);
    // Revocation is not a client disconnect: the session survives.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(s.state_of(&id).await, "in_takeover");
}

#[tokio::test]
async fn revocation_does_not_wait_for_a_stalled_agent() {
    let mut s = server().await;
    let id = s.session(true).await;
    let mut agent = s.agent(&id).await;
    // Chromium floods and the agent stops reading, so the relay blocks mid-send.
    agent.send(Message::text("flood")).await.expect("send");
    assert_eq!(
        cdp_event(&mut s.cdp).await,
        CdpEvent::Received("flood".into())
    );
    tokio::time::sleep(Duration::from_millis(300)).await;

    s.rt.browser().begin_takeover(&id).await.expect("takeover");
    assert_eq!(cdp_event(&mut s.cdp).await, CdpEvent::Disconnected);
}

#[tokio::test]
async fn closing_the_session_drops_cdp() {
    let mut s = server().await;
    let id = s.session(true).await;
    let mut agent = s.agent(&id).await;
    delete(&s.app, &format!("/v1/sessions/{id}")).await;
    assert_eq!(until_closed(&mut agent).await, Some(1008));
    assert_eq!(cdp_event(&mut s.cdp).await, CdpEvent::Disconnected);
}

#[tokio::test]
async fn keep_alive_decides_what_a_client_disconnect_does() {
    let mut s = server().await;
    for (keep_alive, expected) in [(true, "ready"), (false, "closed")] {
        let id = s.session(keep_alive).await;
        let mut agent = s.agent(&id).await;
        agent.close(None).await.expect("close");
        assert_eq!(cdp_event(&mut s.cdp).await, CdpEvent::Disconnected);
        // The gateway closes after the sockets; give it a moment either way.
        tokio::time::sleep(Duration::from_millis(100)).await;
        for _ in 0..100 {
            if s.state_of(&id).await == expected {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(s.state_of(&id).await, expected);
    }
    // An open takeover keeps the session for the human.
    let id = s.session(false).await;
    let mut agent = s.agent(&id).await;
    post(&s.app, &format!("/v1/sessions/{id}/takeover"), json!({})).await;
    agent.close(None).await.expect("close");
    assert_eq!(cdp_event(&mut s.cdp).await, CdpEvent::Disconnected);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(s.state_of(&id).await, "ready");
}

fn frame(seq: u64) -> ScreenFrame {
    ScreenFrame {
        jpeg: Bytes::from_static(b"\xff\xd8jpeg"),
        width: 1280,
        height: 800,
        seq,
    }
}

async fn expect_frame(socket: &mut Client, seq: u64) {
    let meta = next_json(socket).await;
    assert_eq!(
        meta,
        json!({"type":"frame","seq":seq,"width":1280,"height":800})
    );
    assert_eq!(
        next(socket).await,
        Some(Message::binary(Bytes::from_static(b"\xff\xd8jpeg")))
    );
}

#[tokio::test]
async fn takeover_redeem_control_finish() {
    let mut s = server().await;
    let id = s.session(false).await;
    let mut live = ws(s.addr, &format!("/live/{id}/ws"), Some(TOKEN))
        .await
        .expect("live");
    assert_eq!(next_json(&mut live).await["type"], "ready");
    s.rt.mock.push_frame(&id, frame(1));
    expect_frame(&mut live, 1).await;

    let mut agent = s.agent(&id).await;
    let (takeover, control) = s.take_over(&id).await;
    assert_eq!(until_closed(&mut agent).await, Some(1008));
    assert_eq!(cdp_event(&mut s.cdp).await, CdpEvent::Disconnected);
    let blocked = post(
        &s.app,
        &format!("/v1/sessions/{id}/act"),
        json!({ "action": "snapshot" }),
    )
    .await;
    assert_eq!(blocked.status.as_u16(), 423);

    // As a browser does it: no header, token in the first message.
    let path = format!("/v1/takeover/{takeover}/ws");
    let mut human = ws(s.addr, &path, None).await.expect("human");
    let auth = json!({ "type": "auth", "control_token": control });
    human
        .send(Message::text(auth.to_string()))
        .await
        .expect("auth");
    assert_eq!(next_json(&mut human).await["type"], "ready");
    s.rt.mock.push_frame(&id, frame(2));
    expect_frame(&mut human, 2).await;

    human
        .send(Message::text(r#"{"type":"text","text":"123456"}"#))
        .await
        .expect("input");
    human
        .send(Message::text(r#"{"type":"text","text":424242}"#))
        .await
        .expect("bad input");
    // The error for the second message proves the first was processed.
    let error = next_json(&mut human).await;
    assert_eq!(error, json!({"type":"error","code":"invalid_request"}));
    assert_eq!(
        s.rt.mock.received_input(&id),
        [InputEvent::Text {
            text: "123456".into()
        }]
    );

    let info = get(&s.app, &format!("/v1/takeover/{takeover}")).await;
    assert_eq!(info.json()["state"], "active");
    assert!(!info.text.contains(&control));

    let done = send(
        &s.app,
        anonymous(
            axum::http::Method::POST,
            &format!("/v1/takeover/{takeover}/finish"),
            Some(json!({ "control_token": control, "note": "done" })),
        ),
    )
    .await;
    assert_eq!(done.status, StatusCode::OK, "{}", done.text);
    assert_eq!(done.json()["state"], "finished");
    assert_eq!(done.json()["note"], "done");
    assert_eq!(
        next_json(&mut human).await,
        json!({"type":"ended","reason":"finished"})
    );
    assert_eq!(until_closed(&mut human).await, Some(1000));
    assert_eq!(s.state_of(&id).await, "ready");
    // Agent access is back.
    s.agent(&id).await;
    // The live view saw nothing of the takeover; its next frame is the new one.
    s.rt.mock.push_frame(&id, frame(3));
    expect_frame(&mut live, 3).await;
}

#[tokio::test]
async fn viewer_sockets_reject_bad_tokens() {
    let s = server().await;
    let id = s.session(true).await;
    let (takeover, _control) = s.take_over(&id).await;
    for (path, hello) in [
        (
            format!("/v1/takeover/{takeover}/ws"),
            json!({ "type": "auth", "control_token": "wrong" }),
        ),
        (
            format!("/v1/takeover/{takeover}/ws"),
            json!({ "type": "text", "text": "x" }),
        ),
        (
            format!("/live/{id}/ws"),
            json!({ "type": "auth", "token": "wrong" }),
        ),
    ] {
        let mut socket = ws(s.addr, &path, None).await.expect("connect");
        socket
            .send(Message::text(hello.to_string()))
            .await
            .expect("send");
        assert_eq!(until_closed(&mut socket).await, Some(4401), "{path}");
    }
    let mut live = ws(s.addr, &format!("/live/{id}/ws"), None)
        .await
        .expect("connect");
    let auth = json!({ "type": "auth", "token": TOKEN });
    live.send(Message::text(auth.to_string()))
        .await
        .expect("send");
    assert_eq!(next_json(&mut live).await["type"], "ready");
    delete(&s.app, &format!("/v1/sessions/{id}")).await;
    assert_eq!(next_json(&mut live).await["type"], "ended");
    assert!(matches!(
        live.next().await,
        Some(Ok(Message::Close(_))) | None
    ));
}

#[tokio::test]
async fn cancel_needs_the_api_token_or_control() {
    let s = server().await;
    let id = s.session(true).await;
    let (takeover, control) = s.take_over(&id).await;
    let path = format!("/v1/takeover/{takeover}/cancel");
    let cancel = |body: Value| {
        send(
            &s.app,
            anonymous(axum::http::Method::POST, &path, Some(body)),
        )
    };
    // The id alone is not a secret, so it is not enough.
    assert_eq!(cancel(json!({})).await.status, StatusCode::UNAUTHORIZED);
    let wrong = cancel(json!({ "control_token": "wrong" })).await;
    assert_eq!(wrong.status, StatusCode::GONE);
    assert_eq!(s.state_of(&id).await, "in_takeover");

    let ok = cancel(json!({ "control_token": control })).await;
    assert_eq!(ok.json()["state"], "cancelled");
    assert_eq!(s.state_of(&id).await, "ready");

    let (takeover, _) = s.take_over(&id).await;
    let operator = post(
        &s.app,
        &format!("/v1/takeover/{takeover}/cancel"),
        json!({}),
    )
    .await;
    assert_eq!(operator.json()["state"], "cancelled");
}
