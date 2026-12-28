//! Human takeover over REST and WebSocket, and the read-only live view.
//!
//! # Viewer WebSocket protocol
//!
//! `GET /v1/takeover/{id}/ws` (control) and `GET /live/{id}/ws` (watch only).
//!
//! - Client first sends `{"type":"auth","control_token":"…"}` (live view:
//!   `"token"` = the one in the link's fragment, or the API token), unless it sent
//!   `Authorization: Bearer`.
//! - Server answers `{"type":"ready"}`.
//! - Each frame is `{"type":"frame","seq","width","height"}` followed by one binary
//!   message holding the JPEG.
//! - Takeover only: each further client message is one [`InputEvent`] as JSON.
//! - Server ends with `{"type":"ended","reason":"…"}` and closes. Failed auth closes
//!   with code 4401.

use crate::{
    ApiError, ApiResult, ApiState,
    auth::{api_token, bearer, constant_time_eq, is_operator, unauthorized},
    error::ApiJson,
    metrics::Gauge,
};
use axum::{
    Json,
    extract::{
        Path, State,
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, StatusCode, header},
    response::{Html, IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use futures_util::{SinkExt, StreamExt, stream::SplitSink};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sonde_proto::{
    ErrorCode, FrameViewer, InputEvent, ScreenFrame, Sensitive, SondeError, TakeoverEvent,
    TakeoverGrant, TakeoverInfo, TakeoverRequest,
};
use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
use tokio::{
    sync::{
        OwnedSemaphorePermit,
        broadcast::{self, error::RecvError},
    },
    time::timeout,
};

const AUTH_TIMEOUT: Duration = Duration::from_secs(10);
/// A viewer that cannot take a message for this long is gone.
const SEND_TIMEOUT: Duration = Duration::from_secs(15);
/// Room for a large paste.
const MAX_VIEWER_MESSAGE: usize = 1 << 20;
/// The live view only ever sends its token.
const MAX_LIVE_MESSAGE: usize = 4 << 10;
const UNAUTHORIZED_CLOSE: u16 = 4401;

pub(crate) const LIVE_HTML: &str = include_str!("live.html");

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct CreateTakeover {
    reason: Option<String>,
    #[serde(alias = "ticketTtlSecs")]
    ticket_ttl_secs: Option<u64>,
    #[serde(alias = "controlTtlSecs")]
    control_ttl_secs: Option<u64>,
}

/// The ticket travels only in `url`'s fragment; the bare token is not repeated.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TakeoverLink {
    pub takeover_id: String,
    pub session_id: String,
    pub url: Sensitive,
    pub expires_at: DateTime<Utc>,
}

pub(crate) async fn request(
    State(state): State<ApiState>,
    Path(session_id): Path<String>,
    ApiJson(body): ApiJson<CreateTakeover>,
) -> ApiResult<(StatusCode, Json<TakeoverLink>)> {
    let mut req = TakeoverRequest::new(
        session_id,
        body.reason
            .unwrap_or_else(|| "Please take over this browser session.".into()),
    );
    if let Some(v) = body.ticket_ttl_secs {
        req.ticket_ttl_secs = v;
    }
    if let Some(v) = body.control_ttl_secs {
        req.control_ttl_secs = v;
    }
    let ticket = state.runtime().takeover().request(req).await?;
    if let Some(meta) = state.sessions().get_mut(&ticket.session_id) {
        meta.takeovers.push(ticket.takeover_id.clone());
    }
    Ok((
        StatusCode::CREATED,
        Json(TakeoverLink {
            takeover_id: ticket.takeover_id,
            session_id: ticket.session_id,
            url: ticket.url,
            expires_at: ticket.expires_at,
        }),
    ))
}

pub(crate) async fn info(
    State(state): State<ApiState>,
    Path(id): Path<String>,
) -> ApiResult<Json<TakeoverInfo>> {
    Ok(Json(state.runtime().takeover().info(&id).await?))
}

/// Self-contained pages: nothing external, not frameable, not cached.
fn page(html: &str) -> Response {
    (
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::REFERRER_POLICY, "no-referrer"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::X_FRAME_OPTIONS, "DENY"),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; \
                 img-src 'self' blob: data:; connect-src 'self'; base-uri 'none'; \
                 form-action 'none'; frame-ancestors 'none'",
            ),
        ],
        Html(html.to_owned()),
    )
        .into_response()
}

pub(crate) async fn takeover_page(State(state): State<ApiState>) -> Response {
    page(state.takeover_html())
}

pub(crate) async fn live_page() -> Response {
    page(LIVE_HTML)
}

#[derive(Deserialize)]
pub(crate) struct Redeem {
    #[serde(alias = "token")]
    ticket: Sensitive,
}

pub(crate) async fn redeem(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    ApiJson(body): ApiJson<Redeem>,
) -> ApiResult<([(header::HeaderName, &'static str); 1], Json<TakeoverGrant>)> {
    let grant = state
        .runtime()
        .takeover()
        .redeem(&id, body.ticket.expose())
        .await?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(grant)))
}

/// The control token comes in the body or as a bearer token.
#[derive(Default, Deserialize)]
#[serde(default)]
pub(crate) struct Control {
    control_token: Option<Sensitive>,
    note: Option<String>,
}

fn control_token<'a>(body: &'a Control, headers: &'a HeaderMap) -> Option<&'a str> {
    body.control_token
        .as_ref()
        .map(Sensitive::expose)
        .or_else(|| bearer(headers))
}

pub(crate) async fn finish(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    ApiJson(body): ApiJson<Control>,
) -> ApiResult<Json<TakeoverInfo>> {
    let token = control_token(&body, &headers).ok_or_else(missing_control)?;
    let info = state
        .runtime()
        .takeover()
        .finish(&id, token, body.note.clone())
        .await?;
    Ok(Json(info))
}

fn missing_control() -> ApiError {
    SondeError::new(ErrorCode::Unauthorized, "missing control token")
        .with_fix("Send the `control_token` returned by redeem.")
        .into()
}

/// Operators (API token) may abort any takeover; a human only their own. Takeover
/// ids are not secret, so the id alone is never enough.
pub(crate) async fn cancel(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    ApiJson(body): ApiJson<Control>,
) -> ApiResult<Json<TakeoverInfo>> {
    let takeover = state.runtime().takeover();
    if !is_operator(state.config(), &headers) {
        let token = control_token(&body, &headers).ok_or_else(|| ApiError::from(unauthorized()))?;
        // Succeeds only for the holder of an active takeover.
        takeover.frames(&id, token).await?;
    }
    Ok(Json(takeover.cancel(&id).await?))
}

#[derive(Deserialize)]
struct Hello {
    #[serde(rename = "type")]
    kind: String,
    #[serde(alias = "control_token")]
    token: Sensitive,
}

/// The token from the header, else from the first message.
async fn authenticate(socket: &mut WebSocket, header: Option<Sensitive>) -> Option<Sensitive> {
    if header.is_some() {
        return header;
    }
    let first = timeout(AUTH_TIMEOUT, async {
        loop {
            match socket.recv().await {
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                other => return other,
            }
        }
    })
    .await;
    let Ok(Some(Ok(Message::Text(text)))) = first else {
        return None;
    };
    let hello: Hello = serde_json::from_str(text.as_str()).ok()?;
    (hello.kind == "auth").then_some(hello.token)
}

type Sink = SplitSink<WebSocket, Message>;

async fn send(sink: &mut Sink, message: Message) -> bool {
    matches!(timeout(SEND_TIMEOUT, sink.send(message)).await, Ok(Ok(())))
}

async fn send_json(sink: &mut Sink, value: Value) -> bool {
    send(sink, Message::text(value.to_string())).await
}

async fn send_frame(sink: &mut Sink, frame: ScreenFrame) -> bool {
    let meta = json!({
        "type": "frame",
        "seq": frame.seq,
        "width": frame.width,
        "height": frame.height,
    });
    send_json(sink, meta).await && send(sink, Message::Binary(frame.jpeg)).await
}

async fn end(sink: &mut Sink, reason: &str) {
    if send_json(sink, json!({ "type": "ended", "reason": reason })).await {
        send(sink, close(1000, "ended")).await;
    }
}

fn close(code: u16, reason: &'static str) -> Message {
    Message::Close(Some(CloseFrame {
        code,
        reason: reason.into(),
    }))
}

/// A place among the sockets that still have to prove something. It is free again once
/// they have, so strangers cannot open any number of them.
fn unproven(state: &ApiState) -> ApiResult<OwnedSemaphorePermit> {
    Arc::clone(&state.unproven)
        .try_acquire_owned()
        .map_err(|_| {
            SondeError::new(ErrorCode::CapacityExhausted, "too many viewers connecting")
                .with_fix("Retry in a few seconds.")
                .into()
        })
}

async fn reject(state: &ApiState, mut socket: WebSocket) {
    state
        .metrics()
        .auth_failures
        .fetch_add(1, Ordering::Relaxed);
    let _ = timeout(
        SEND_TIMEOUT,
        socket.send(close(UNAUTHORIZED_CLOSE, "unauthorized")),
    )
    .await;
}

pub(crate) async fn control_ws(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> ApiResult<Response> {
    let header = bearer(&headers).map(Sensitive::from);
    let place = unproven(&state)?;
    let response = ws
        .max_message_size(MAX_VIEWER_MESSAGE)
        .max_frame_size(MAX_VIEWER_MESSAGE)
        .on_upgrade(move |socket| control(state, id, header, place, socket));
    Ok(response)
}

async fn control(
    state: ApiState,
    id: String,
    header: Option<Sensitive>,
    place: OwnedSemaphorePermit,
    mut socket: WebSocket,
) {
    let Some(token) = authenticate(&mut socket, header).await else {
        return reject(&state, socket).await;
    };
    let takeover = state.runtime().takeover();
    // Subscribe before validating, so an end in between is not missed.
    let mut events = takeover.subscribe();
    let Ok(mut frames) = takeover.frames(&id, token.expose()).await else {
        return reject(&state, socket).await;
    };
    drop(place);
    let _gauge = Gauge::new(&state, |m| &m.viewer_connections);
    let (mut sink, mut stream) = socket.split();
    if !send_json(&mut sink, json!({ "type": "ready" })).await {
        return;
    }
    loop {
        tokio::select! {
            biased;
            event = events.recv() => match event {
                Ok(TakeoverEvent::Finished { takeover_id, .. }) if takeover_id == id => {
                    return end(&mut sink, "finished").await;
                }
                Ok(TakeoverEvent::Expired { takeover_id, .. }) if takeover_id == id => {
                    return end(&mut sink, "expired").await;
                }
                Ok(_) => {}
                Err(RecvError::Lagged(_)) => {
                    let over = takeover.info(&id).await.map_or(true, |i| i.state.is_terminal());
                    if over {
                        return end(&mut sink, "finished").await;
                    }
                }
                Err(RecvError::Closed) => return end(&mut sink, "closed").await,
            },
            message = stream.next() => match message {
                Some(Ok(Message::Text(text))) => {
                    // Never report parser errors: they can quote what was typed.
                    let Ok(event) = serde_json::from_str::<InputEvent>(text.as_str()) else {
                        let error = json!({ "type": "error", "code": "invalid_request" });
                        if !send_json(&mut sink, error).await {
                            return;
                        }
                        continue;
                    };
                    if let Err(e) = takeover.input(&id, token.expose(), event).await {
                        if matches!(
                            e.code,
                            ErrorCode::TicketInvalid | ErrorCode::Conflict | ErrorCode::NotFound
                        ) {
                            return end(&mut sink, "finished").await;
                        }
                        let error = json!({ "type": "error", "code": e.code });
                        if !send_json(&mut sink, error).await {
                            return;
                        }
                    }
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Binary(_))) => {}
                Some(Ok(Message::Close(_)) | Err(_)) | None => return,
            },
            frame = frames.recv() => match frame {
                Ok(frame) => {
                    if !send_frame(&mut sink, frame).await {
                        return;
                    }
                }
                Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => return end(&mut sink, "closed").await,
            },
        }
    }
}

pub(crate) async fn live_ws(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> ApiResult<Response> {
    let is_operator = is_operator(state.config(), &headers);
    let place = (!is_operator).then(|| unproven(&state)).transpose()?;
    let response = ws
        .max_message_size(MAX_LIVE_MESSAGE)
        .max_frame_size(MAX_LIVE_MESSAGE)
        .on_upgrade(move |socket| live(state, id, place, socket));
    Ok(response)
}

/// Whether `token` opens the live view of session `id`: the one in its link, or the API
/// token.
async fn may_watch(state: &ApiState, id: &str, token: &Sensitive) -> bool {
    let is = |expected: &str| constant_time_eq(token.expose().as_bytes(), expected.as_bytes());
    if api_token(state.config()).is_some_and(is) {
        return true;
    }
    let session = state.runtime().browser().get(id).await;
    session.is_ok_and(|s| {
        let link = s.live_view_url.split_once("#token=");
        link.is_some_and(|(_, expected)| !expected.is_empty() && is(expected))
    })
}

/// With `place` the client has yet to say who it is.
async fn live(
    state: ApiState,
    id: String,
    place: Option<OwnedSemaphorePermit>,
    mut socket: WebSocket,
) {
    if place.is_some() {
        let ok = match authenticate(&mut socket, None).await {
            Some(token) => may_watch(&state, &id, &token).await,
            None => false,
        };
        if !ok {
            return reject(&state, socket).await;
        }
    }
    drop(place);
    let pool = state.runtime().browser();
    let mut changes = pool.subscribe();
    // Live viewers get nothing during a takeover; the pool enforces that.
    let frames: Option<broadcast::Receiver<ScreenFrame>> = match pool.get(&id).await {
        Ok(s) if !s.state.is_terminal() => {
            pool.subscribe_frames(&id, FrameViewer::LiveView).await.ok()
        }
        _ => None,
    };
    let _gauge = Gauge::new(&state, |m| &m.viewer_connections);
    let (mut sink, mut stream) = socket.split();
    let Some(mut frames) = frames else {
        return end(&mut sink, "no such session").await;
    };
    if !send_json(&mut sink, json!({ "type": "ready" })).await {
        return;
    }
    loop {
        tokio::select! {
            biased;
            change = changes.recv() => match change {
                Ok(s) if s.id == id && s.state.is_terminal() => {
                    return end(&mut sink, "session closed").await;
                }
                Ok(_) => {}
                Err(RecvError::Lagged(_)) => {
                    if pool.get(&id).await.map_or(true, |s| s.state.is_terminal()) {
                        return end(&mut sink, "session closed").await;
                    }
                }
                Err(RecvError::Closed) => return end(&mut sink, "closed").await,
            },
            message = stream.next() => match message {
                Some(Ok(Message::Close(_)) | Err(_)) | None => return,
                Some(Ok(_)) => {} // Watch only.
            },
            frame = frames.recv() => match frame {
                Ok(frame) => {
                    if !send_frame(&mut sink, frame).await {
                        return;
                    }
                }
                Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => return end(&mut sink, "closed").await,
            },
        }
    }
}
