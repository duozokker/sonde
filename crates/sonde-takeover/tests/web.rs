mod common;

use axum::{body::Body, http::Request};
use common::*;
use futures_util::{SinkExt, StreamExt};
use http_body_util::BodyExt;
use proptest::prelude::*;
use sonde_proto::*;
use sonde_takeover::*;
use std::{sync::Arc, time::Duration};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};
use tower::ServiceExt;

#[test]
fn page_reads_the_ticket_only_from_the_fragment() {
    assert!(TAKEOVER_HTML.contains("window.location.hash"));
    let read = TAKEOVER_HTML.find("window.location.hash").unwrap();
    let cleared = TAKEOVER_HTML.find("history.replaceState").unwrap();
    let connected = TAKEOVER_HTML.find("new WebSocket").unwrap();
    assert!(read < cleared && cleared < connected);
    assert!(!TAKEOVER_HTML.contains("searchParams"));
    for storage in [
        "localStorage",
        "sessionStorage",
        "document.cookie",
        "console.",
    ] {
        assert!(!TAKEOVER_HTML.contains(storage), "{storage}");
    }
    // The reason comes from an agent: text only, never markup.
    for sink in [
        "innerHTML",
        "outerHTML",
        "insertAdjacentHTML",
        "document.write",
        "eval(",
    ] {
        assert!(!TAKEOVER_HTML.contains(sink), "{sink}");
    }
}

#[test]
fn page_is_one_self_contained_file() {
    for external in ["http://", "https://", " src=", "<link", "@import", "url("] {
        assert!(!TAKEOVER_HTML.contains(external), "{external}");
    }
    assert_eq!(TAKEOVER_HTML.matches("<script>").count(), 1);
    assert_eq!(TAKEOVER_HTML.matches("<style>").count(), 1);
    assert!(TAKEOVER_HTML.contains("Done — Return to Agent"));
}

#[tokio::test]
async fn page_has_strict_headers_and_no_secrets() {
    let rig = Rig::new();
    let app = takeover_router(Arc::new(rig.takeover));
    let request = Request::get("/takeover/take_1")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), 200);
    let header = |name: &str| response.headers()[name].to_str().unwrap().to_owned();
    let csp = header("content-security-policy");
    assert!(csp.contains("default-src 'none'") && csp.contains("frame-ancestors 'none'"));
    assert!(csp.contains("script-src 'sha256-") && !csp.contains("unsafe"));
    assert_eq!(header("referrer-policy"), "no-referrer");
    assert_eq!(header("cache-control"), "no-store");
    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(body, TAKEOVER_HTML.as_bytes());
}

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn serve(rig: &Rig) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = takeover_router(Arc::new(rig.takeover.clone()));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("ws://{address}")
}

async fn open(base: &str, takeover_id: &str, first: ClientMessage) -> Socket {
    let url = format!("{base}/takeover/{takeover_id}/ws");
    let (mut socket, _) = connect_async(url).await.unwrap();
    say(&mut socket, first).await;
    socket
}

async fn say(socket: &mut Socket, message: ClientMessage) {
    let json = serde_json::to_string(&message).unwrap();
    socket.send(Message::text(json)).await.unwrap();
}

async fn next(socket: &mut Socket) -> Message {
    loop {
        let message = tokio::time::timeout(Duration::from_secs(5), socket.next()).await;
        match message.expect("no message within 5 s").unwrap().unwrap() {
            Message::Ping(_) => {}
            message => return message,
        }
    }
}

async fn hear(socket: &mut Socket) -> ServerMessage {
    serde_json::from_str(next(socket).await.to_text().unwrap()).unwrap()
}

fn is_error(message: ServerMessage, expected: ErrorCode) -> bool {
    matches!(message, ServerMessage::Error { code, .. } if code == expected)
}

#[tokio::test]
async fn full_takeover_over_websocket() {
    let rig = Rig::new();
    let base = serve(&rig).await;
    let session = rig.session().await;
    let ticket = rig.ticket(&session).await;
    let id = ticket.takeover_id.as_str();
    let redeem = ClientMessage::Redeem {
        ticket: ticket.token.clone(),
    };

    let mut socket = open(&base, id, redeem.clone()).await;
    let ServerMessage::Granted {
        control_token,
        reason,
        expires_in_ms,
    } = hear(&mut socket).await
    else {
        panic!("expected a grant")
    };
    assert_eq!(reason, "2FA login required");
    assert!((890_000..=900_000).contains(&expires_in_ms));

    // The link is spent.
    let mut replay = open(&base, id, redeem).await;
    assert!(is_error(hear(&mut replay).await, ErrorCode::TicketInvalid));

    rig.mock.push_frame(&session, frame(7));
    let picture = next(&mut socket).await.into_data();
    assert_eq!(picture[..], encode_frame(&frame(7)));

    say(
        &mut socket,
        ClientMessage::Input {
            event: text("123456"),
        },
    )
    .await;
    // A malformed message is refused without quoting it.
    let bad = Message::text(r#"{"type":"input","event":"hunter2"}"#);
    socket.send(bad).await.unwrap();
    let refused = next(&mut socket).await;
    assert!(!refused.to_text().unwrap().contains("hunter2"));
    assert_eq!(rig.mock.received_input(&session), vec![text("123456")]);

    // The connection drops; the tab resumes with its control token.
    drop(socket);
    let mut socket = open(&base, id, ClientMessage::Resume { control_token }).await;
    assert!(matches!(
        hear(&mut socket).await,
        ServerMessage::Granted { .. }
    ));

    say(
        &mut socket,
        ClientMessage::Finish {
            note: Some("done".into()),
        },
    )
    .await;
    let ended = ServerMessage::Ended {
        state: TakeoverState::Finished,
    };
    assert_eq!(hear(&mut socket).await, ended);
    assert!(matches!(next(&mut socket).await, Message::Close(_)));
    let info = rig.takeover.info(id).await.unwrap();
    assert_eq!(info.note.as_deref(), Some("done"));
    assert_eq!(rig.session_state(&session).await, SessionState::Ready);
}

#[tokio::test]
async fn socket_requires_a_token_first_and_reports_cancellation() {
    let rig = Rig::new();
    let base = serve(&rig).await;
    let session = rig.session().await;
    let ticket = rig.ticket(&session).await;
    let id = ticket.takeover_id.as_str();

    let mut stranger = open(&base, id, ClientMessage::Input { event: text("x") }).await;
    assert!(is_error(hear(&mut stranger).await, ErrorCode::Unauthorized));
    // The ticket is not a control token.
    let as_control = ClientMessage::Resume {
        control_token: ticket.token.clone(),
    };
    let mut stranger = open(&base, id, as_control).await;
    assert!(is_error(
        hear(&mut stranger).await,
        ErrorCode::TicketInvalid
    ));

    let mut socket = open(
        &base,
        id,
        ClientMessage::Redeem {
            ticket: ticket.token.clone(),
        },
    )
    .await;
    hear(&mut socket).await;
    rig.takeover.cancel(id).await.unwrap();
    let ended = ServerMessage::Ended {
        state: TakeoverState::Cancelled,
    };
    assert_eq!(hear(&mut socket).await, ended);
}

proptest! {
    #[test]
    fn frame_header_round_trips(
        width: u32, height: u32, seq: u64,
        image in prop::collection::vec(any::<u8>(), 0..64),
    ) {
        let bytes = encode_frame(&ScreenFrame { jpeg: image.clone().into(), width, height, seq });
        prop_assert_eq!(&bytes[..4], &width.to_be_bytes());
        prop_assert_eq!(&bytes[4..8], &height.to_be_bytes());
        prop_assert_eq!(&bytes[8..16], &seq.to_be_bytes());
        prop_assert_eq!(&bytes[FRAME_HEADER_BYTES..], &image[..]);
    }
}

#[tokio::test]
async fn strangers_cannot_open_any_number_of_sockets() {
    let rig = Rig::new();
    let base = serve(&rig).await;
    let ticket = rig.ticket(&rig.session().await).await;
    let url = format!("{base}/takeover/{}/ws", ticket.takeover_id);
    let mut idle = Vec::new();
    for _ in 0..64 {
        idle.push(connect_async(&url).await.unwrap().0);
    }
    assert!(connect_async(&url).await.is_err());
    // Redeeming the ticket frees the place for the next one.
    let mut human = idle.pop().unwrap();
    let ticket = ticket.token.clone();
    say(&mut human, ClientMessage::Redeem { ticket }).await;
    assert!(matches!(
        hear(&mut human).await,
        ServerMessage::Granted { .. }
    ));
    connect_async(&url).await.unwrap();
}
