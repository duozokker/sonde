//! `sonde mcp` next to a daemon: stdio on this side, the daemon's `/mcp` on the other, so
//! every client shares the daemon's sessions, crawls and takeover links.
//!
//! The daemon answers each POST with one JSON object, which makes this a plain relay.

use base64::{Engine, prelude::BASE64_STANDARD};
use serde_json::{Value, json};
use sonde_egress::DefaultEgressGuard;
use sonde_fetch::WreqFetcher;
use sonde_mcp::{MCP_MODE_HEADER, SESSION_HEADER};
use sonde_proto::{
    BrowserProfile, EgressTrust, FetchRequest, FetchResponse, Fetcher, HttpMethod, McpClientMode,
    SondeError, SondeResult, Url,
};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    sync::{Semaphore, mpsc},
    task::{AbortHandle, JoinSet},
};

const VERSION: &str = "io.modelcontextprotocol/protocolVersion";
/// The daemon has its own, shorter limits; this only ends a dead connection.
const TIMEOUT_MS: u64 = 15 * 60_000;
const MAX_ANSWER: usize = 64 << 20;
/// Requests on their way at the same time; more wait their turn.
const MAX_RUNNING: usize = 32;
const DRAIN: Duration = Duration::from_secs(5);

struct Daemon {
    fetcher: WreqFetcher,
    url: Url,
    token: Option<String>,
    mode: Option<McpClientMode>,
    /// From the answer to `initialize`; newer clients have none.
    session: Mutex<Option<String>>,
}

impl Daemon {
    fn session(&self) -> Option<String> {
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    async fn send(
        &self,
        method: HttpMethod,
        message: Option<&Value>,
    ) -> SondeResult<FetchResponse> {
        let mut req = FetchRequest::new(self.url.clone());
        req.method = method;
        req.profile = BrowserProfile::Raw;
        // The operator named this address, and the token must not follow a redirect.
        req.trust = EgressTrust::Operator;
        req.max_redirects = 0;
        req.max_bytes = MAX_ANSWER;
        req.timeout_ms = TIMEOUT_MS;
        let headers = &mut req.headers;
        headers.push("accept", "application/json, text/event-stream");
        if let Some(token) = &self.token {
            headers.push("authorization", format!("Bearer {token}"));
        }
        if let Some(session) = self.session() {
            headers.push(SESSION_HEADER, session);
        }
        match self.mode {
            Some(McpClientMode::CompactExecute) => headers.push(MCP_MODE_HEADER, "execute"),
            Some(McpClientMode::FullTyped) => headers.push(MCP_MODE_HEADER, "tools"),
            None => {}
        }
        if let Some(message) = message {
            headers.push("content-type", "application/json");
            for (name, value) in mirrored(message) {
                headers.push(name, value);
            }
            req.body = Some(message.to_string().into());
        }
        self.fetcher.fetch(req).await
    }

    /// `None`: nothing to tell the client.
    async fn relay(&self, message: &Value) -> Option<Value> {
        let id = message.get("id")?;
        let failed = |text: String, fix: &str| {
            json!({"jsonrpc": "2.0", "id": id, "error": {
                "code": -32603, "message": text, "data": {"fix": fix}}})
        };
        let got = match self.send(HttpMethod::Post, Some(message)).await {
            Ok(got) => got,
            Err(e) => {
                return Some(failed(
                    format!("The Sonde daemon did not answer: {}", e.message),
                    "Start it with `sonde serve`, correct SONDE_URL, or unset SONDE_URL to work without a daemon.",
                ));
            }
        };
        if message["method"] == "initialize"
            && let Some(session) = got.headers.get(SESSION_HEADER)
        {
            *self.session.lock().unwrap_or_else(|e| e.into_inner()) = Some(session.to_owned());
        }
        // A cancelled request has no answer.
        if got.status == 202 {
            return None;
        }
        match serde_json::from_slice::<Value>(&got.body) {
            Ok(answer) if answer["jsonrpc"] == "2.0" => {
                let mut answer = answer;
                // Refused before the daemon read the request, e.g. for a wrong token.
                if answer["id"].is_null() {
                    answer["id"] = id.clone();
                }
                Some(answer)
            }
            _ => Some(failed(
                format!("The daemon answered HTTP {}.", got.status),
                "Check SONDE_URL and SONDE_API_TOKEN.",
            )),
        }
    }
}

/// `2026-07-28` wants parts of the body repeated in headers.
fn mirrored(message: &Value) -> Vec<(&'static str, String)> {
    let params = &message["params"];
    let mut headers = Vec::new();
    if let Some(version) = params["_meta"][VERSION].as_str() {
        headers.push(("mcp-protocol-version", version.to_owned()));
        let method = message["method"].as_str().unwrap_or_default();
        headers.push(("mcp-method", method.to_owned()));
        let name = if method == "resources/read" {
            "uri"
        } else {
            "name"
        };
        if let Some(name) = params[name].as_str() {
            let plain = name.bytes().all(|b| (0x21..0x7f).contains(&b)) && !name.starts_with("=?");
            headers.push((
                "mcp-name",
                if plain {
                    name.to_owned()
                } else {
                    format!("=?base64?{}?=", BASE64_STANDARD.encode(name))
                },
            ));
        }
    }
    headers
}

/// Relay until `input` ends.
pub(crate) async fn run(
    base: &Url,
    token: Option<&str>,
    mode: Option<McpClientMode>,
    input: impl AsyncRead + Unpin,
    mut output: impl AsyncWrite + Send + Unpin + 'static,
) -> SondeResult<()> {
    let mut url = base.clone();
    url.set_query(None);
    url.path_segments_mut()
        .map_err(|()| SondeError::invalid("the daemon URL is not valid"))?
        .pop_if_empty()
        .push("mcp");
    let daemon = Arc::new(Daemon {
        // No default proxy: it is for the web, not for the way to the daemon.
        fetcher: WreqFetcher::new(Arc::new(DefaultEgressGuard::default()), None)?,
        url,
        token: token.map(str::to_owned),
        mode,
        session: Mutex::default(),
    });
    let (out, mut answers) = mpsc::channel::<Value>(64);
    let writer = tokio::spawn(async move {
        while let Some(answer) = answers.recv().await {
            // Compact JSON has no raw newline, so one message is one line.
            let line = format!("{answer}\n");
            if output.write_all(line.as_bytes()).await.is_err() || output.flush().await.is_err() {
                break;
            }
        }
    });
    let slots = Arc::new(Semaphore::new(MAX_RUNNING));
    let mut calls = JoinSet::new();
    let mut running: HashMap<String, AbortHandle> = HashMap::new();
    let mut lines = BufReader::new(input).lines();
    while let Some(line) = lines.next_line().await? {
        while calls.try_join_next().is_some() {}
        running.retain(|_, call| !call.is_finished());
        if line.trim().is_empty() {
            continue;
        }
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            let error = json!({"code": -32700, "message": "Invalid JSON."});
            let _ = out
                .send(json!({"jsonrpc": "2.0", "id": null, "error": error}))
                .await;
            continue;
        };
        // Everything after the handshake depends on it.
        if message["method"] == "initialize" {
            if let Some(answer) = daemon.relay(&message).await {
                let _ = out.send(answer).await;
            }
            continue;
        }
        let Some(id) = message.get("id").map(Value::to_string) else {
            if message["method"] == "notifications/cancelled" {
                let request = message["params"]["requestId"].to_string();
                // Closing the connection is how newer versions cancel; older ones read
                // the notification.
                if let Some(call) = running.remove(&request) {
                    call.abort();
                }
            }
            let _ = daemon.send(HttpMethod::Post, Some(&message)).await;
            continue;
        };
        let (daemon, out, slots) = (daemon.clone(), out.clone(), slots.clone());
        let call = calls.spawn(async move {
            // The semaphore is never closed.
            let _slot = slots.acquire().await;
            if let Some(answer) = daemon.relay(&message).await {
                let _ = out.send(answer).await;
            }
        });
        running.insert(id, call);
    }
    let _ = tokio::time::timeout(DRAIN, async { while calls.join_next().await.is_some() {} }).await;
    drop(calls);
    if daemon.session().is_some() {
        let _ = tokio::time::timeout(DRAIN, daemon.send(HttpMethod::Delete, None)).await;
    }
    drop(out);
    let _ = tokio::time::timeout(DRAIN, writer).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newer_requests_are_mirrored_into_headers() {
        let call = |name: &str| {
            json!({"id": 1, "method": "tools/call", "params": {"name": name,
                "_meta": {VERSION: "2026-07-28"}}})
        };
        assert_eq!(
            mirrored(&call("sonde_search")),
            [
                ("mcp-protocol-version", "2026-07-28".to_owned()),
                ("mcp-method", "tools/call".to_owned()),
                ("mcp-name", "sonde_search".to_owned()),
            ]
        );
        assert_eq!(mirrored(&call("ü"))[2].1, "=?base64?w7w=?=");
        assert!(mirrored(&json!({"id": 1, "method": "tools/list"})).is_empty());
    }
}
