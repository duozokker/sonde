//! Streamable HTTP for both eras on one endpoint. Every answer is a single JSON object.

use crate::protocol::*;
use crate::server::{Connection, McpServer, Transport};
use axum::{
    body::{Body, to_bytes},
    extract::Request,
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use base64::{Engine, prelude::BASE64_STANDARD};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use sonde_proto::{McpClientMode, SondeConfig, Url};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard},
};
use tokio::task::AbortHandle;
use uuid::Uuid;

/// Set to `tools` or `execute` to choose the surface regardless of the client's name.
pub const MCP_MODE_HEADER: &str = "x-sonde-mcp-mode";
/// Handshake clients get their surface remembered in this header. The server itself
/// keeps only the calls a session has running, so nothing is lost on restart and nothing
/// piles up.
pub const SESSION_HEADER: &str = "mcp-session-id";

/// Running calls by session and request id. Every client has the same API token, so the
/// random session id is all that tells them apart. A call without one is not in here:
/// request ids repeat between clients, and cancelling it could hit somebody else's.
#[derive(Default)]
pub(crate) struct HttpCalls(Mutex<HashMap<(Uuid, String), AbortHandle>>);

impl HttpCalls {
    fn lock(&self) -> MutexGuard<'_, HashMap<(Uuid, String), AbortHandle>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn cancel(&self, session: Uuid, request: &Value) {
        if let Some(call) = self.lock().remove(&(session, request.to_string())) {
            call.abort();
        }
    }
    fn end_session(&self, session: Uuid) {
        self.lock().retain(|(owner, _), call| {
            if *owner == session {
                call.abort();
            }
            *owner != session
        });
    }
}

impl McpServer {
    /// Serve the MCP endpoint. Mount it for every method; checks origin and bearer token
    /// itself, so it is safe even without outer middleware. A gateway that has already
    /// authenticated the request calls [`Self::handle_authenticated_http`] instead.
    pub async fn handle_http_request(&self, req: Request) -> Response {
        let config = self.runtime().config();
        if origin_allowed(config, req.headers()) && !authorized(config, req.headers()) {
            let mut response = error(
                StatusCode::UNAUTHORIZED,
                &RpcError::new(
                    INVALID_REQUEST,
                    "Missing or wrong API token.",
                    "Send Authorization: Bearer <Sonde API token>.",
                ),
            );
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
            return response;
        }
        self.handle_authenticated_http(req).await
    }

    /// Like [`Self::handle_http_request`] for a request whose credentials were checked,
    /// and possibly removed, by the caller. The origin is still checked here.
    pub async fn handle_authenticated_http(&self, req: Request) -> Response {
        let config = self.runtime().config();
        let (parts, body) = req.into_parts();
        if !origin_allowed(config, &parts.headers) {
            return error(
                StatusCode::FORBIDDEN,
                &RpcError::new(
                    INVALID_REQUEST,
                    "Origin not allowed.",
                    "Call from the Sonde origin (public_url) or from outside a browser.",
                ),
            );
        }
        match parts.method {
            Method::POST => {}
            // Ends a legacy session, and with it what it still has running.
            Method::DELETE => {
                if let Some(session) = session(&parts.headers) {
                    self.http_calls().end_session(session);
                }
                return StatusCode::NO_CONTENT.into_response();
            }
            _ => {
                return (
                    StatusCode::METHOD_NOT_ALLOWED,
                    [(header::ALLOW, "POST, DELETE")],
                )
                    .into_response();
            }
        }
        let Ok(bytes) = to_bytes(body, MAX_MESSAGE_BYTES).await else {
            return error(
                StatusCode::PAYLOAD_TOO_LARGE,
                &RpcError::new(
                    INVALID_REQUEST,
                    "Message too large.",
                    "Send messages of at most 4 MiB.",
                ),
            );
        };
        let msg = match parse_message(&bytes) {
            Ok(msg) => msg,
            Err(response) => return reply(StatusCode::BAD_REQUEST, &response),
        };
        let (id, method, params) = match &msg {
            Incoming::Request { id, method, params } => (id, method.clone(), params),
            Incoming::Notification { method, params } => (&Value::Null, method.clone(), params),
            Incoming::Response => return StatusCode::ACCEPTED.into_response(),
        };
        if let Err(e) = check_headers(&parts.headers, &method, params) {
            return reply(StatusCode::BAD_REQUEST, &e.to_response(id));
        }
        let modern = is_modern(params);
        if matches!(msg, Incoming::Notification { .. }) {
            // `2026-07-28` has no sessions; its clients cancel by closing the connection.
            if !modern
                && method == "notifications/cancelled"
                && let Some(session) = session(&parts.headers)
                && let Some(request) = params.get("requestId")
            {
                self.http_calls().cancel(session, request);
            }
            return StatusCode::ACCEPTED.into_response();
        }
        let mode = requested_mode(&parts.headers);
        let conn = Arc::new(Connection::with_mode(Transport::Http, mode));
        // A closed connection drops this future. That stops a modern call, but before
        // `2026-07-28` it must not count as a cancellation. `initialize` cannot be cancelled.
        let answer = if modern || method == "initialize" {
            self.handle(&conn, msg).await
        } else {
            let key = session(&parts.headers).map(|session| (session, id.to_string()));
            self.handle_detached(key, conn.clone(), msg).await
        };
        // A cancelled request gets no JSON-RPC answer; this only ends the exchange.
        let Some(answer) = answer else {
            return StatusCode::ACCEPTED.into_response();
        };
        let status = match answer["error"]["code"].as_i64() {
            Some(UNSUPPORTED_VERSION | HEADER_MISMATCH) => StatusCode::BAD_REQUEST,
            Some(METHOD_NOT_FOUND) if modern => StatusCode::NOT_FOUND,
            _ => StatusCode::OK,
        };
        let mut response = reply(status, &answer);
        if method == "initialize"
            && answer.get("result").is_some()
            && let Some(mode) = conn.mode()
            && let Ok(id) =
                HeaderValue::from_str(&format!("{}.{}", mode_name(mode), Uuid::new_v4()))
        {
            response.headers_mut().insert(SESSION_HEADER, id);
        }
        response
    }

    /// Answer a request in a task of its own, which goes on without the caller. `None` if
    /// it was cancelled.
    async fn handle_detached(
        &self,
        key: Option<(Uuid, String)>,
        conn: Arc<Connection>,
        msg: Incoming,
    ) -> Option<Value> {
        let (server, own_key) = (self.clone(), key.clone());
        let work = async move {
            let answer = server.handle(&conn, msg).await;
            if let Some(key) = own_key {
                let mut calls = server.http_calls().lock();
                // A client may have used the id again meanwhile.
                if calls.get(&key).map(AbortHandle::id) == tokio::task::try_id() {
                    calls.remove(&key);
                }
            }
            answer
        };
        let call = {
            // Held until the call is listed, so that it cannot unlist itself before.
            let mut calls = self.http_calls().lock();
            let call = tokio::spawn(work);
            if let Some(key) = key {
                calls.insert(key, call.abort_handle());
            }
            call
        };
        call.await.ok().flatten()
    }
}

fn reply(status: StatusCode, body: &Value) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        Body::from(body.to_string()),
    )
        .into_response()
}

fn error(status: StatusCode, e: &RpcError) -> Response {
    reply(status, &e.to_response(&Value::Null))
}

fn text<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name)?.to_str().ok()
}

const fn mode_name(mode: McpClientMode) -> &'static str {
    match mode {
        McpClientMode::CompactExecute => "execute",
        McpClientMode::FullTyped => "tools",
    }
}

/// The random part of the session id this server hands out.
fn session(headers: &HeaderMap) -> Option<Uuid> {
    let (_, id) = text(headers, SESSION_HEADER)?.split_once('.')?;
    Uuid::try_parse(id).ok()
}

fn requested_mode(headers: &HeaderMap) -> Option<McpClientMode> {
    let session = text(headers, SESSION_HEADER).and_then(|s| s.split('.').next());
    match text(headers, MCP_MODE_HEADER).or(session)? {
        "tools" => Some(McpClientMode::FullTyped),
        "execute" => Some(McpClientMode::CompactExecute),
        _ => None,
    }
}

/// Browsers always send `Origin` on POST, so this stops DNS rebinding and other sites.
fn origin_allowed(config: &SondeConfig, headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN) else {
        return true;
    };
    let Some(origin) = origin.to_str().ok().and_then(|o| Url::parse(o).ok()) else {
        return false;
    };
    let port = config.bind_addr.port();
    std::iter::once(config.base_url())
        .chain(["localhost", "127.0.0.1", "[::1]"].map(|host| format!("http://{host}:{port}")))
        .filter_map(|allowed| Url::parse(&allowed).ok())
        .any(|allowed| allowed.origin() == origin.origin())
}

fn authorized(config: &SondeConfig, headers: &HeaderMap) -> bool {
    let Some(token) = config.api_token.as_ref().filter(|t| !t.is_empty()) else {
        return true;
    };
    let given = text(headers, "authorization").and_then(|h| h.split_once(' '));
    // Comparing digests leaks nothing useful through timing.
    given.is_some_and(|(scheme, value)| {
        scheme.eq_ignore_ascii_case("bearer")
            && Sha256::digest(value.trim()) == Sha256::digest(token.expose())
    })
}

fn body_version(params: &Map<String, Value>) -> Option<&str> {
    params.get("_meta")?.get(META_VERSION)?.as_str()
}

fn is_modern(params: &Map<String, Value>) -> bool {
    body_version(params) == Some(MODERN_VERSION)
}

/// `2026-07-28` mirrors parts of the body into headers; proxies route on them, so a
/// difference is refused.
fn check_headers(
    headers: &HeaderMap,
    method: &str,
    params: &Map<String, Value>,
) -> Result<(), RpcError> {
    let sent = text(headers, "mcp-protocol-version");
    let Some(version) = body_version(params) else {
        return match sent {
            Some(MODERN_VERSION) => Err(RpcError::header_mismatch(
                "the body has no protocol version",
            )),
            Some(v) if !SUPPORTED_VERSIONS.contains(&v) => Err(RpcError::unsupported_version(v)),
            _ => Ok(()),
        };
    };
    if sent != Some(version) {
        return Err(RpcError::header_mismatch(
            "MCP-Protocol-Version differs from the body",
        ));
    }
    if version != MODERN_VERSION {
        return Ok(());
    }
    if text(headers, "mcp-method") != Some(method) {
        return Err(RpcError::header_mismatch(
            "Mcp-Method differs from the body",
        ));
    }
    let source = match method {
        "tools/call" | "prompts/get" | "events/poll" => "name",
        "resources/read" => "uri",
        _ => return Ok(()),
    };
    let want = params.get(source).and_then(Value::as_str);
    let got = text(headers, "mcp-name").and_then(decode_header);
    if got.as_deref() != want {
        return Err(RpcError::header_mismatch("Mcp-Name differs from the body"));
    }
    Ok(())
}

/// Plain ASCII, or `=?base64?…?=` for everything else.
fn decode_header(value: &str) -> Option<String> {
    match value
        .strip_prefix("=?base64?")
        .and_then(|v| v.strip_suffix("?="))
    {
        Some(encoded) => String::from_utf8(BASE64_STANDARD.decode(encoded).ok()?).ok(),
        None => Some(value.to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use sonde_proto::mock::MockRuntime;

    #[tokio::test]
    async fn an_answered_call_is_no_longer_listed() {
        let server = McpServer::new(Arc::new(MockRuntime::default()));
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" });
        let req = Request::post("/mcp")
            .header(SESSION_HEADER, format!("execute.{}", Uuid::new_v4()))
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = server.handle_http_request(req).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(server.http_calls().lock().is_empty());
    }
}
