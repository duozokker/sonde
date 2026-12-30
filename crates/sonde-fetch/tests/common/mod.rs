//! Loopback HTTP/1.1 server and a scriptable egress guard.
#![allow(dead_code)] // each test binary uses its own subset

use sonde_proto::{
    EgressGuard, EgressPolicy, ErrorCode, SondeError, SondeResult, Url, ValidatedAddr, async_trait,
};
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};

#[derive(Debug, Clone)]
pub struct Seen {
    pub method: String,
    /// Origin form, or absolute form when the server acts as a proxy.
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
    /// Which TCP connection carried it.
    pub connection: usize,
}

impl Seen {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
    pub fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.body).unwrap()
    }
}

#[derive(Clone)]
pub struct Reply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub delay: Duration,
}

impl Reply {
    pub fn new(status: u16, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            headers: vec![],
            body: body.into(),
            delay: Duration::ZERO,
        }
    }
    pub fn html(body: &str) -> Self {
        Self::new(200, body).header("Content-Type", "text/html")
    }
    pub fn redirect(status: u16, location: &str) -> Self {
        Self::new(status, "moved").header("Location", location)
    }
    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }
    pub fn delayed(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }
}

pub struct Server {
    pub addr: SocketAddr,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Server {
    pub async fn start(handler: impl Fn(&Seen) -> Reply + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let handler = Arc::new(handler);
        let log = seen.clone();
        tokio::spawn(async move {
            for connection in 0.. {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(serve(stream, connection, handler.clone(), log.clone()));
            }
        });
        Self { addr, seen }
    }
    pub fn url(&self, path: &str) -> Url {
        self.url_for("127.0.0.1", path)
    }
    pub fn url_for(&self, host: &str, path: &str) -> Url {
        Url::parse(&format!("http://{host}:{}{path}", self.addr.port())).unwrap()
    }
    pub fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
}

async fn serve(
    stream: TcpStream,
    connection: usize,
    handler: Arc<impl Fn(&Seen) -> Reply>,
    log: Arc<Mutex<Vec<Seen>>>,
) -> Option<()> {
    let mut stream = BufReader::new(stream);
    loop {
        let mut line = String::new();
        if stream.read_line(&mut line).await.ok()? == 0 {
            return None;
        }
        let mut parts = line.split_whitespace();
        let (method, target) = (parts.next()?.to_owned(), parts.next()?.to_owned());
        let mut headers = vec![];
        loop {
            let mut line = String::new();
            stream.read_line(&mut line).await.ok()?;
            let Some((name, value)) = line.trim_end().split_once(':') else {
                break;
            };
            headers.push((name.to_owned(), value.trim().to_owned()));
        }
        let mut seen = Seen {
            method,
            target,
            headers,
            body: String::new(),
            connection,
        };
        let length = seen
            .header("content-length")
            .map_or(0, |v| v.parse().unwrap());
        let mut body = vec![0; length];
        stream.read_exact(&mut body).await.ok()?;
        seen.body = String::from_utf8(body).unwrap();

        log.lock().unwrap().push(seen.clone());
        let reply = handler(&seen);
        tokio::time::sleep(reply.delay).await;
        let mut head = format!("HTTP/1.1 {} X\r\n", reply.status);
        for (name, value) in &reply.headers {
            head += &format!("{name}: {value}\r\n");
        }
        // A reply that names a length itself never gets there.
        if !head.contains("Content-Length") {
            head += &format!("Content-Length: {}\r\n", reply.body.len());
        }
        head += "\r\n";
        stream.write_all(head.as_bytes()).await.ok()?;
        if seen.method != "HEAD" {
            stream.write_all(&reply.body).await.ok()?;
        }
    }
}

/// Resolves only the names it was given. Loopback is refused unless listed: tests
/// play "public" hosts by mapping names to the mock server.
#[derive(Default)]
pub struct TestGuard {
    pub policy: EgressPolicy,
    pub hosts: HashMap<String, SocketAddr>,
    pub calls: Mutex<Vec<String>>,
    /// How long the next answers take.
    pub waits: Mutex<Vec<Duration>>,
}

impl TestGuard {
    pub fn with(hosts: &[(&str, SocketAddr)]) -> Arc<Self> {
        Arc::new(Self {
            hosts: hosts.iter().map(|(h, a)| ((*h).to_owned(), *a)).collect(),
            ..Self::default()
        })
    }
}

#[async_trait]
impl EgressGuard for TestGuard {
    fn policy(&self) -> &EgressPolicy {
        &self.policy
    }
    fn validate_url(&self, _: &Url) -> SondeResult<()> {
        Ok(())
    }
    fn validate_ip(&self, _: IpAddr) -> SondeResult<()> {
        Ok(())
    }
    async fn resolve_and_validate(&self, url: &Url) -> SondeResult<ValidatedAddr> {
        let host = url.host_str().unwrap();
        self.calls.lock().unwrap().push(host.to_owned());
        let wait = self.waits.lock().unwrap().pop();
        tokio::time::sleep(wait.unwrap_or_default()).await;
        let addr = self
            .hosts
            .get(host)
            .ok_or_else(|| SondeError::new(ErrorCode::EgressBlocked, "private address refused"))?;
        Ok(ValidatedAddr {
            host: host.to_owned(),
            port: url.port_or_known_default().unwrap(),
            addrs: vec![*addr],
        })
    }
}
