//! Raw CDP relay between an agent and Chromium, cut the instant its lease is revoked.

use crate::{
    ApiResult, ApiState, SigningKey,
    auth::{constant_time_eq, is_operator, unauthorized},
    metrics::Gauge,
};
use axum::{
    extract::{
        Path, RawQuery, State,
        ws::{
            CloseFrame, Message, WebSocket, WebSocketUpgrade, rejection::WebSocketUpgradeRejection,
        },
    },
    http::HeaderMap,
    response::{IntoResponse, Response},
};
use futures_util::{SinkExt, StreamExt};
use sonde_proto::{ErrorCode, SessionState, SondeError};
use std::{sync::atomic::Ordering, time::Duration};
use tokio::{net::TcpStream, sync::watch, time::timeout};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async_with_config,
    tungstenite::{Message as Upstream, protocol::WebSocketConfig},
};

/// Screenshots and DOM dumps are large, and Chromium does not fragment them.
const MAX_FROM_CHROMIUM: usize = 256 << 20;
const MAX_FROM_AGENT: usize = 64 << 20;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

type UpstreamSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ended {
    Revoked,
    Client,
    Upstream,
}

/// A closed channel means revoked, as `CdpLease` specifies.
pub(crate) fn is_revoked(rx: &watch::Receiver<bool>) -> bool {
    *rx.borrow() || rx.has_changed().is_err()
}

async fn until_revoked(rx: &mut watch::Receiver<bool>) {
    // An error means the sender is gone, which also revokes.
    let _ = rx.wait_for(|revoked| *revoked).await;
}

fn revoked_error() -> SondeError {
    SondeError::new(ErrorCode::TakeoverActive, "agent access was revoked")
        .with_fix("Wait for the takeover to finish, then reconnect.")
}

/// The key from `connectUrl` of session `id`, if the query carries it.
fn signing_key(state: &ApiState, id: &str, query: &str) -> Option<SigningKey> {
    let expected = state.sessions().get(id)?.signing_key.clone()?;
    url::form_urlencoded::parse(query.as_bytes())
        .find(|(k, _)| k == "signingKey")
        .is_some_and(|(_, v)| constant_time_eq(v.as_bytes(), expected.key.expose().as_bytes()))
        .then_some(expected)
}

pub(crate) async fn connect(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
    ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> ApiResult<Response> {
    let is_operator = is_operator(state.config(), &headers);
    let key = signing_key(&state, &id, query.as_deref().unwrap_or_default());
    if !is_operator && key.is_none() {
        state
            .metrics()
            .auth_failures
            .fetch_add(1, Ordering::Relaxed);
        return Err(unauthorized().into());
    }
    // Only now: a stranger learns nothing but that a token is missing.
    let ws = match ws {
        Ok(ws) => ws,
        Err(rejection) => return Ok(rejection.into_response()),
    };
    let lease = state.runtime().browser().acquire_cdp(&id).await?;
    // Checked only now, so that a takeover in progress is reported as such.
    if !is_operator && !key.is_some_and(|key| key.is_valid()) {
        return Err(
            SondeError::new(ErrorCode::Unauthorized, "a takeover ended this connectUrl")
                .with_fix("Read the new one with GET /v1/sessions/{id}.")
                .into(),
        );
    }
    let mut revoked = lease.revoked;
    if is_revoked(&revoked) {
        return Err(revoked_error().into());
    }
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_FROM_CHROMIUM))
        .max_frame_size(Some(MAX_FROM_CHROMIUM));
    // The URL and the library's error stay out of logs and responses.
    let connecting = timeout(
        CONNECT_TIMEOUT,
        connect_async_with_config(lease.upstream_ws_url.expose(), Some(config), true),
    );
    let upstream = tokio::select! {
        biased;
        () = until_revoked(&mut revoked) => return Err(revoked_error().into()),
        connected = connecting => match connected {
            Ok(Ok((socket, _))) => socket,
            _ => {
                return Err(SondeError::new(
                    ErrorCode::BrowserUnavailable,
                    "could not reach the browser's DevTools socket",
                )
                .with_fix("Retry, or create a new session.")
                .into());
            }
        },
    };
    Ok(ws
        .max_message_size(MAX_FROM_AGENT)
        .max_frame_size(MAX_FROM_AGENT)
        .on_upgrade(move |client| async move {
            let gauge = Gauge::new(&state, |m| &m.cdp_connections);
            if let Some(meta) = state.sessions().get_mut(&id) {
                meta.cdp_clients += 1;
            }
            let ended = relay(client, upstream, revoked.clone()).await;
            drop(gauge);
            disconnected(&state, &id, ended == Ended::Client && !is_revoked(&revoked)).await;
        }))
}

async fn relay(
    client: WebSocket,
    upstream: UpstreamSocket,
    revoked: watch::Receiver<bool>,
) -> Ended {
    let (mut client_tx, mut client_rx) = client.split();
    let (mut upstream_tx, mut upstream_rx) = upstream.split();

    let ended = {
        // The select arm cancels a blocked send; the checks inside cover a pump
        // that drains several messages without yielding.
        let to_upstream = async {
            while let Some(Ok(message)) = client_rx.next().await {
                if is_revoked(&revoked) {
                    return Ended::Revoked;
                }
                let out = match message {
                    Message::Text(t) => Upstream::text(t.as_str()),
                    Message::Binary(b) => Upstream::Binary(b),
                    Message::Close(_) => break,
                    Message::Ping(_) | Message::Pong(_) => continue,
                };
                if upstream_tx.send(out).await.is_err() {
                    return Ended::Upstream;
                }
            }
            Ended::Client
        };
        let to_client = async {
            while let Some(Ok(message)) = upstream_rx.next().await {
                if is_revoked(&revoked) {
                    return Ended::Revoked;
                }
                let out = match message {
                    Upstream::Text(t) => Message::text(t.as_str()),
                    Upstream::Binary(b) => Message::Binary(b),
                    Upstream::Close(_) => break,
                    Upstream::Ping(_) | Upstream::Pong(_) | Upstream::Frame(_) => continue,
                };
                if client_tx.send(out).await.is_err() {
                    return Ended::Client;
                }
            }
            Ended::Upstream
        };
        let mut watcher = revoked.clone();
        tokio::select! {
            biased;
            () = until_revoked(&mut watcher) => Ended::Revoked,
            ended = to_upstream => ended,
            ended = to_client => ended,
        }
    };

    // A pump can see its socket fail just as the lease is revoked.
    let ended = if is_revoked(&revoked) {
        Ended::Revoked
    } else {
        ended
    };
    let close = match ended {
        Ended::Revoked => {
            // Drop Chromium's side without flushing: queued agent commands must not
            // reach a page a human is now typing into.
            drop((upstream_tx, upstream_rx));
            Some((1008, "agent access revoked"))
        }
        Ended::Upstream => {
            drop((upstream_tx, upstream_rx));
            Some((1011, "browser closed the connection"))
        }
        Ended::Client => {
            let _ = timeout(CLOSE_TIMEOUT, upstream_tx.close()).await;
            None
        }
    };
    if let Some((code, reason)) = close {
        let frame = Message::Close(Some(CloseFrame {
            code,
            reason: reason.into(),
        }));
        let _ = timeout(CLOSE_TIMEOUT, client_tx.send(frame)).await;
    }
    ended
}

/// `keep_alive: false` means the session ends with its last CDP client, unless a
/// takeover requested through this gateway is still open.
async fn disconnected(state: &ApiState, id: &str, by_client: bool) {
    let takeovers = {
        let mut sessions = state.sessions();
        let Some(meta) = sessions.get_mut(id) else {
            return; // Not created through this API: leave it to its owner.
        };
        meta.cdp_clients = meta.cdp_clients.saturating_sub(1);
        if !by_client || meta.keep_alive || meta.cdp_clients > 0 {
            return;
        }
        meta.takeovers.clone()
    };
    for takeover_id in takeovers {
        let open = state.runtime().takeover().info(&takeover_id).await;
        if open.is_ok_and(|t| !t.state.is_terminal()) {
            return;
        }
    }
    let pool = state.runtime().browser();
    if pool
        .get(id)
        .await
        .is_ok_and(|s| s.state == SessionState::Ready)
    {
        let _ = pool.close(id).await;
    }
}
