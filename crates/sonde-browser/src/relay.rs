//! The WebSocket relay that agents' CDP clients actually connect to.
//!
//! `ws://127.0.0.1:<port>/cdp/<session>/<token>`, one token per lease period. It enforces
//! revocation itself and screens every command (see `filter`).

use crate::{
    cdp::ws_config,
    filter::{Verdict, screen},
    lifecycle::Lease,
    lock,
    pool::Inner,
    session::{Client, Session},
};
use futures_util::{SinkExt, StreamExt};
use std::{
    net::SocketAddr,
    path::Path,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
use subtle::ConstantTimeEq;
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{OwnedRwLockReadGuard, mpsc},
    time::timeout,
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, accept_hdr_async_with_config, connect_async_with_config,
    tungstenite::{
        Message,
        handshake::server::{ErrorResponse, Request, Response},
        http::StatusCode,
        protocol::{CloseFrame, frame::coding::CloseCode},
    },
};

const HANDSHAKE: Duration = Duration::from_secs(10);

pub(crate) fn url(addr: SocketAddr, session: &str, lease: &Lease) -> String {
    format!("ws://{addr}/cdp/{session}/{}", lease.token)
}

pub(crate) async fn serve(pool: Arc<Inner>, listener: TcpListener) {
    loop {
        let accepted = tokio::select! {
            () = pool.shutdown.cancelled() => return,
            a = listener.accept() => a,
        };
        match accepted {
            Ok((tcp, _)) => {
                let handler = connection(pool.clone(), tcp);
                pool.tasks.spawn(handler);
            }
            // Out of file descriptors, most likely.
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
}

struct Admitted {
    session: Arc<Session>,
    lease: Lease,
    in_use: OwnedRwLockReadGuard<()>,
}

fn admit(pool: &Inner, request: &Request) -> Result<Admitted, StatusCode> {
    // Browsers always send an Origin; no web page has business here.
    if request.headers().contains_key("origin") {
        return Err(StatusCode::FORBIDDEN);
    }
    let path = request.uri().path().strip_prefix("/cdp/");
    let (id, token) = path
        .and_then(|p| p.split_once('/'))
        .ok_or(StatusCode::NOT_FOUND)?;
    let session = lock(&pool.sessions)
        .get(id)
        .cloned()
        .ok_or(StatusCode::NOT_FOUND)?;
    let lease = session.lease().map_err(|_| StatusCode::LOCKED)?;
    if !bool::from(lease.token.as_bytes().ct_eq(token.as_bytes())) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    // Taken only by a takeover or teardown in progress.
    let in_use = session
        .gate
        .clone()
        .try_read_owned()
        .map_err(|_| StatusCode::LOCKED)?;
    Ok(Admitted {
        session,
        lease,
        in_use,
    })
}

async fn connection(pool: Arc<Inner>, tcp: TcpStream) {
    let _ = tcp.set_nodelay(true);
    let mut admitted = None;
    // The closure's signature is set by tungstenite.
    #[allow(clippy::result_large_err)]
    let on_request = |request: &Request, response: Response| match admit(&pool, request) {
        Ok(a) => {
            admitted = Some(a);
            Ok(response)
        }
        Err(status) => {
            let mut refusal = ErrorResponse::new(None);
            *refusal.status_mut() = status;
            Err(refusal)
        }
    };
    let accept = accept_hdr_async_with_config(tcp, on_request, Some(ws_config()));
    let Ok(Ok(mut agent)) = timeout(HANDSHAKE, accept).await else {
        return;
    };
    let Some(Admitted {
        session,
        mut lease,
        in_use,
    }) = admitted
    else {
        return;
    };

    let client = Client::connect(&session);
    let end = tokio::select! {
        biased;
        _ = lease.revoked.wait_for(|r| *r) => End::Revoked,
        end = relay(&session, &mut agent) => end,
    };
    // The browser side is closed by now; let a waiting takeover proceed.
    drop(in_use);
    drop(client);
    let (code, reason) = match end {
        End::Revoked => (CloseCode::Library(4001), "agent access was revoked"),
        End::AgentLeft | End::CloseRequested => (CloseCode::Normal, ""),
        End::BrowserLeft => (CloseCode::Error, "the browser went away"),
    };
    let frame = CloseFrame {
        code,
        reason: reason.into(),
    };
    let _ = timeout(Duration::from_millis(500), agent.close(Some(frame))).await;
    drop(agent);
    match end {
        End::CloseRequested => session.closing.cancel(),
        End::AgentLeft if !session.keep_alive => {
            let seen = session.activity.load(Ordering::Relaxed);
            tokio::select! {
                () = session.closing.cancelled() => return,
                () = tokio::time::sleep(pool.options.disconnect_grace) => {}
            }
            // Anything since then, a takeover included, means it is still in use.
            if session.activity.load(Ordering::Relaxed) == seen
                && session.clients.load(Ordering::Relaxed) == 0
                && session.lease().is_ok()
            {
                session.closing.cancel();
            }
        }
        _ => {}
    }
}

enum End {
    Revoked,
    AgentLeft,
    /// The agent sent `Browser.close`.
    CloseRequested,
    BrowserLeft,
}

async fn relay(session: &Session, agent: &mut WebSocketStream<TcpStream>) -> End {
    let Ok(live) = session.live() else {
        return End::BrowserLeft;
    };
    let url = live.transport.ws_url();
    let connect = connect_async_with_config(url.expose(), Some(ws_config()), true);
    let Ok(Ok((browser, _))) = timeout(HANDSHAKE, connect).await else {
        return End::BrowserLeft;
    };
    let (mut to_agent, from_agent) = agent.split();
    let (to_browser, mut from_browser) = browser.split();
    let (reply, mut replies) = mpsc::channel::<Message>(16);

    let outbound = async {
        loop {
            let message = tokio::select! {
                Some(m) = replies.recv() => m,
                m = from_browser.next() => match m {
                    Some(Ok(m @ Message::Text(_))) => m,
                    Some(Ok(Message::Close(_)) | Err(_)) | None => return End::BrowserLeft,
                    Some(Ok(_)) => continue,
                },
            };
            if to_agent.send(message).await.is_err() {
                return End::AgentLeft;
            }
        }
    };
    tokio::select! {
        end = outbound => end,
        end = inbound(from_agent, to_browser, reply, &live.downloads) => end,
    }
}

type Browser = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn inbound(
    mut agent: impl futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>>
    + Unpin,
    mut browser: futures_util::stream::SplitSink<Browser, Message>,
    reply: mpsc::Sender<Message>,
    downloads: &Path,
) -> End {
    loop {
        let text = match agent.next().await {
            Some(Ok(Message::Text(t))) => t,
            Some(Ok(Message::Close(_)) | Err(_)) | None => return End::AgentLeft,
            // Chromium speaks text only; pings are answered by tungstenite.
            Some(Ok(_)) => continue,
        };
        match screen(&text, downloads) {
            Verdict::Forward(m) => {
                if browser.send(Message::text(m)).await.is_err() {
                    return End::BrowserLeft;
                }
            }
            Verdict::Refuse(m) => {
                let _ = reply.send(Message::text(m)).await;
            }
            Verdict::Close(m) => {
                let _ = reply.send(Message::text(m)).await;
                // Let the answer out first.
                tokio::time::sleep(Duration::from_millis(50)).await;
                return End::CloseRequested;
            }
        }
    }
}
