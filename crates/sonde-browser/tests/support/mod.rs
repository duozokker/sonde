#![allow(dead_code)] // each test binary uses a part

use async_trait::async_trait;
use sonde_proto::{mock::MockRuntime, *};
use std::{
    collections::BTreeMap,
    net::SocketAddr,
    sync::{Arc, Mutex},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};

/// Records `open` and `close`. With `forward`, it is a working HTTP proxy that sends every
/// connection to `target`, whatever host was asked for.
#[derive(Default)]
pub struct FakeEgress {
    pub opened: Mutex<Vec<(String, ProxyRoute)>>,
    pub closed: Mutex<Vec<String>>,
    pub requested: Arc<Mutex<Vec<String>>>,
    target: Option<SocketAddr>,
    listeners: Mutex<BTreeMap<String, JoinHandle<()>>>,
}

impl FakeEgress {
    pub fn forward(target: SocketAddr) -> Self {
        Self {
            target: Some(target),
            ..Self::default()
        }
    }
    pub fn open_ids(&self) -> Vec<String> {
        let closed = self.closed.lock().unwrap();
        let opened = self.opened.lock().unwrap();
        let open = opened.iter().map(|(id, _)| id.clone());
        open.filter(|id| !closed.contains(id)).collect()
    }
}

#[async_trait]
impl EgressProxy for FakeEgress {
    async fn open(&self, route: ProxyRoute) -> SondeResult<EgressProxyEndpoint> {
        let id = new_id("egress");
        self.opened.lock().unwrap().push((id.clone(), route));
        let mut addr = SocketAddr::from(([127, 0, 0, 1], 9));
        if let Some(target) = self.target {
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            addr = listener.local_addr()?;
            let task = tokio::spawn(proxy(listener, target, self.requested.clone()));
            self.listeners.lock().unwrap().insert(id.clone(), task);
        }
        Ok(EgressProxyEndpoint { id, addr })
    }
    async fn close(&self, id: &str) -> SondeResult<()> {
        self.closed.lock().unwrap().push(id.to_owned());
        if let Some(t) = self.listeners.lock().unwrap().remove(id) {
            t.abort();
        }
        Ok(())
    }
}

async fn head(tcp: &mut TcpStream) -> Option<String> {
    let mut buffer = Vec::new();
    while !buffer.ends_with(b"\r\n\r\n") {
        buffer.push(tcp.read_u8().await.ok()?);
    }
    String::from_utf8(buffer).ok()
}

async fn proxy(listener: TcpListener, target: SocketAddr, requested: Arc<Mutex<Vec<String>>>) {
    while let Ok((mut client, _)) = listener.accept().await {
        let requested = requested.clone();
        tokio::spawn(async move {
            let request = head(&mut client).await?;
            let line = request.lines().next()?.to_owned();
            requested.lock().unwrap().push(line.clone());
            if line.starts_with("CONNECT") {
                let refusal = b"HTTP/1.1 403 Forbidden\r\ncontent-length: 0\r\n\r\n";
                client.write_all(refusal).await.ok()?;
                return None;
            }
            let mut upstream = TcpStream::connect(target).await.ok()?;
            upstream.write_all(request.as_bytes()).await.ok()?;
            copy_bidirectional(&mut client, &mut upstream).await.ok()
        });
    }
}

/// `(path, whole request head)` to `(extra header lines, body)`.
pub type Handler = fn(&str, &str) -> (String, String);

/// A web server that closes each connection after one answer.
pub async fn site(handler: Handler) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut tcp, _)) = listener.accept().await {
            tokio::spawn(async move {
                let request = head(&mut tcp).await?;
                let target = request.split(' ').nth(1)?;
                let path = match target.strip_prefix("http://") {
                    Some(rest) => rest.find('/').map_or("/", |i| &rest[i..]),
                    None => target,
                };
                let (extra, body) = handler(path, &request);
                let status = if extra.contains("location:") {
                    "302 Found"
                } else if extra.contains("retry-after:") {
                    "429 Too Many Requests"
                } else {
                    "200 OK"
                };
                let answer = format!(
                    "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n{extra}\r\n{body}",
                    body.len()
                );
                tcp.write_all(answer.as_bytes()).await.ok()
            });
        }
    });
    addr
}

pub fn guard(config: &SondeConfig) -> Arc<dyn EgressGuard> {
    use sonde_proto::runtime::SondeRuntime;
    MockRuntime::new(config.clone()).egress()
}

pub fn action(action: PageAction) -> PageActionRequest {
    PageActionRequest {
        action,
        screenshot: false,
    }
}
