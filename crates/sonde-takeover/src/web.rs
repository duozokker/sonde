//! The takeover page and the WebSocket behind it.
//!
//! `GET /takeover/{id}` serves [`TAKEOVER_HTML`], the same for every id. The page opens
//! `GET /takeover/{id}/ws` and must authenticate with its first message, so no token ever
//! appears in a request line. Text messages are JSON ([`ClientMessage`],
//! [`ServerMessage`]); binary messages are frames ([`encode_frame`]).

use axum::{
    Router,
    extract::{
        Path, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderValue, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::get,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use chrono::{DateTime, Utc};
use futures_util::{SinkExt, StreamExt, stream::SplitStream};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sonde_proto::{
    ErrorCode, InputEvent, ScreenFrame, Sensitive, SondeError, SondeResult, TakeoverController,
    TakeoverEvent, TakeoverState,
};
use std::{
    sync::{Arc, LazyLock},
    time::Duration,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, broadcast, mpsc};

/// The whole viewer: one file, no external resources.
pub const TAKEOVER_HTML: &str = include_str!("takeover.html");

/// Bytes before the image in a binary message: width `u32`, height `u32`, seq `u64`,
/// all big endian.
pub const FRAME_HEADER_BYTES: usize = 16;

const AUTH_TIMEOUT: Duration = Duration::from_secs(10);
/// Keeps idle connections open through reverse proxies.
const PING_INTERVAL: Duration = Duration::from_secs(20);
/// Sockets that have not redeemed anything yet, each for a few seconds at most.
const UNPROVEN_SOCKETS: usize = 64;
/// Room for pasted text.
const MAX_MESSAGE_BYTES: usize = 256 * 1024;

/// From the page. The first message must be `Redeem` or `Resume`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMessage {
    Redeem {
        ticket: Sensitive,
    },
    /// Reconnect after a dropped connection.
    Resume {
        control_token: Sensitive,
    },
    Input {
        event: InputEvent,
    },
    Finish {
        #[serde(default)]
        note: Option<String>,
    },
}

/// To the page.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMessage {
    Granted {
        control_token: Sensitive,
        reason: String,
        /// Relative, because the human's clock may be wrong.
        expires_in_ms: u64,
    },
    /// The takeover is over; the socket closes next.
    Ended {
        state: TakeoverState,
    },
    Error {
        code: ErrorCode,
        message: String,
    },
}

impl From<SondeError> for ServerMessage {
    fn from(e: SondeError) -> Self {
        Self::Error {
            code: e.code,
            message: e.message,
        }
    }
}

impl ServerMessage {
    fn encode(&self) -> Message {
        Message::Text(serde_json::to_string(self).unwrap_or_default().into())
    }
}

pub fn encode_frame(frame: &ScreenFrame) -> Vec<u8> {
    let mut out = Vec::with_capacity(FRAME_HEADER_BYTES + frame.jpeg.len());
    out.extend_from_slice(&frame.width.to_be_bytes());
    out.extend_from_slice(&frame.height.to_be_bytes());
    out.extend_from_slice(&frame.seq.to_be_bytes());
    out.extend_from_slice(&frame.jpeg);
    out
}

/// Only the page's own inline script and style may run, pinned by hash.
static CONTENT_SECURITY_POLICY: LazyLock<String> = LazyLock::new(|| {
    let hash_of = |tag: &str| {
        let body = TAKEOVER_HTML
            .split_once(&format!("<{tag}>"))
            .and_then(|(_, rest)| rest.split_once(&format!("</{tag}>")))
            .map_or("", |(body, _)| body);
        STANDARD.encode(Sha256::digest(body))
    };
    format!(
        "default-src 'none'; script-src 'sha256-{}'; style-src 'sha256-{}'; \
         connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
        hash_of("script"),
        hash_of("style"),
    )
});

/// [`TAKEOVER_HTML`] with its security headers.
pub fn takeover_page() -> Response {
    let mut response = Html(TAKEOVER_HTML).into_response();
    let headers = response.headers_mut();
    if let Ok(csp) = HeaderValue::from_str(&CONTENT_SECURITY_POLICY) {
        headers.insert(header::CONTENT_SECURITY_POLICY, csp);
    }
    for (name, value) in [
        (header::CACHE_CONTROL, "no-store"),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::X_FRAME_OPTIONS, "DENY"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    response
}

/// `GET /takeover/{id}` and `GET /takeover/{id}/ws`. Needs no API token: see the crate docs.
pub fn takeover_router(controller: Arc<dyn TakeoverController>) -> Router {
    Router::new()
        .route("/takeover/{id}", get(|| async { takeover_page() }))
        .route("/takeover/{id}/ws", get(upgrade))
        .with_state(Viewers {
            controller,
            unproven: Arc::new(Semaphore::new(UNPROVEN_SOCKETS)),
        })
}

#[derive(Clone)]
struct Viewers {
    controller: Arc<dyn TakeoverController>,
    unproven: Arc<Semaphore>,
}

async fn upgrade(
    State(viewers): State<Viewers>,
    Path(id): Path<String>,
    ws: WebSocketUpgrade,
) -> Response {
    // Strangers reach this route, so they must not be able to open any number of sockets.
    let Ok(place) = viewers.unproven.try_acquire_owned() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    ws.max_message_size(MAX_MESSAGE_BYTES)
        .max_frame_size(MAX_MESSAGE_BYTES)
        .on_upgrade(move |socket| serve(socket, viewers.controller, id, place))
}

/// `None` when the connection is gone.
async fn next_message(socket: &mut SplitStream<WebSocket>) -> Option<SondeResult<ClientMessage>> {
    loop {
        match socket.next().await?.ok()? {
            Message::Text(text) => {
                // The parser's own message could quote what the human typed.
                return Some(
                    serde_json::from_str(&text)
                        .map_err(|_| SondeError::invalid("message is not valid")),
                );
            }
            Message::Binary(_) => return Some(Err(SondeError::invalid("message is not valid"))),
            Message::Close(_) => return None,
            Message::Ping(_) | Message::Pong(_) => {}
        }
    }
}

struct Control {
    token: Sensitive,
    reason: String,
    expires_at: DateTime<Utc>,
    frames: broadcast::Receiver<ScreenFrame>,
}

async fn authenticate(
    controller: &dyn TakeoverController,
    id: &str,
    message: ClientMessage,
) -> SondeResult<Control> {
    match message {
        ClientMessage::Redeem { ticket } => {
            let grant = controller.redeem(id, ticket.expose()).await?;
            Ok(Control {
                frames: controller.frames(id, grant.control_token.expose()).await?,
                token: grant.control_token,
                reason: grant.reason,
                expires_at: grant.expires_at,
            })
        }
        ClientMessage::Resume { control_token } => {
            // Fails unless the token is the current one.
            let frames = controller.frames(id, control_token.expose()).await?;
            let info = controller.info(id).await?;
            Ok(Control {
                frames,
                token: control_token,
                reason: info.reason,
                expires_at: info.expires_at,
            })
        }
        _ => Err(SondeError::new(
            ErrorCode::Unauthorized,
            "send the ticket first",
        )),
    }
}

/// Resolves once takeover `id` is over.
async fn ended(
    controller: &dyn TakeoverController,
    id: &str,
    events: &mut broadcast::Receiver<TakeoverEvent>,
) -> TakeoverState {
    use broadcast::error::RecvError;
    loop {
        let relevant = match events.recv().await {
            Ok(
                TakeoverEvent::Finished { takeover_id, .. }
                | TakeoverEvent::Expired { takeover_id, .. },
            ) => takeover_id == id,
            Ok(_) => false,
            Err(RecvError::Lagged(_)) => true,
            Err(RecvError::Closed) => return TakeoverState::Cancelled,
        };
        if relevant {
            match controller.info(id).await {
                Ok(info) if !info.state.is_terminal() => {}
                Ok(info) => return info.state,
                Err(_) => return TakeoverState::Cancelled,
            }
        }
    }
}

async fn serve(
    socket: WebSocket,
    controller: Arc<dyn TakeoverController>,
    id: String,
    place: OwnedSemaphorePermit,
) {
    let controller = &*controller;
    let (mut sink, mut stream) = socket.split();
    // Subscribed first, so an early end is not missed.
    let mut events = controller.subscribe();

    let Ok(Some(first)) = tokio::time::timeout(AUTH_TIMEOUT, next_message(&mut stream)).await
    else {
        return;
    };
    let authenticated = match first {
        Ok(message) => authenticate(controller, &id, message).await,
        Err(e) => Err(e),
    };
    let Control {
        token,
        reason,
        expires_at,
        mut frames,
    } = match authenticated {
        Ok(control) => control,
        Err(e) => {
            let _ = sink.send(ServerMessage::from(e).encode()).await;
            let _ = sink.close().await;
            return;
        }
    };
    drop(place);
    let granted = ServerMessage::Granted {
        control_token: token.clone(),
        reason,
        expires_in_ms: (expires_at - Utc::now()).num_milliseconds().max(0) as u64,
    };
    if sink.send(granted.encode()).await.is_err() {
        return;
    }

    // Reading and writing are independent, so a slow download never delays a key press.
    let (replies, mut outbox) = mpsc::channel::<ServerMessage>(8);
    let write = async {
        let mut ping = tokio::time::interval(PING_INTERVAL);
        let mut over = std::pin::pin!(ended(controller, &id, &mut events));
        let mut has_frames = true;
        loop {
            let message = tokio::select! {
                biased;
                state = &mut over => {
                    let _ = sink.send(ServerMessage::Ended { state }.encode()).await;
                    break;
                }
                Some(reply) = outbox.recv() => reply.encode(),
                _ = ping.tick() => Message::Ping(Default::default()),
                frame = frames.recv(), if has_frames => match frame {
                    Ok(frame) => Message::Binary(encode_frame(&frame).into()),
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    // Either it is over, which `over` reports next, or the browser is gone.
                    Err(broadcast::error::RecvError::Closed) => {
                        has_frames = false;
                        continue;
                    }
                },
            };
            if sink.send(message).await.is_err() {
                break;
            }
        }
        let _ = sink.close().await;
    };
    let read = async {
        while let Some(message) = next_message(&mut stream).await {
            let result = match message {
                Ok(ClientMessage::Input { event }) => {
                    controller.input(&id, token.expose(), event).await
                }
                Ok(ClientMessage::Finish { note }) => controller
                    .finish(&id, token.expose(), note)
                    .await
                    .map(|_| ()),
                Ok(_) => Err(SondeError::invalid("already in control")),
                Err(e) => Err(e),
            };
            if let Err(e) = result
                && replies.send(e.into()).await.is_err()
            {
                return;
            }
        }
    };
    tokio::pin!(write);
    tokio::select! {
        () = &mut write => {}
        () = read => {}
    }
}
