//! JSON-RPC 2.0 framing, protocol versions and error codes.

use serde_json::{Map, Value, json};

/// Stateless protocol: every request carries its version in `_meta`.
pub const MODERN_VERSION: &str = "2026-07-28";
/// Offered to `initialize` clients that ask for a version we do not speak.
pub const LATEST_LEGACY_VERSION: &str = "2025-11-25";
pub const SUPPORTED_VERSIONS: [&str; 3] = [MODERN_VERSION, LATEST_LEGACY_VERSION, "2025-06-18"];

pub(crate) const META_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
pub(crate) const META_CLIENT_INFO: &str = "io.modelcontextprotocol/clientInfo";
pub(crate) const META_SERVER_INFO: &str = "io.modelcontextprotocol/serverInfo";

/// Largest accepted message on either transport.
pub(crate) const MAX_MESSAGE_BYTES: usize = 4 * 1024 * 1024;

pub(crate) const PARSE_ERROR: i64 = -32700;
pub(crate) const INVALID_REQUEST: i64 = -32600;
pub(crate) const METHOD_NOT_FOUND: i64 = -32601;
pub(crate) const INVALID_PARAMS: i64 = -32602;
pub(crate) const INTERNAL_ERROR: i64 = -32603;
/// `resources/read` of an unknown URI before `2026-07-28`; later it is `INVALID_PARAMS`.
pub(crate) const LEGACY_RESOURCE_NOT_FOUND: i64 = -32002;
pub(crate) const HEADER_MISMATCH: i64 = -32020;
pub(crate) const UNSUPPORTED_VERSION: i64 = -32022;
pub(crate) const NOT_FOUND: i64 = -32023;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Era {
    Modern,
    Legacy,
}

/// A protocol-level failure. Failures inside a tool are tool results instead, so the
/// model can see and fix them.
#[derive(Debug, Clone, PartialEq)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    pub data: Value,
}

impl RpcError {
    /// `fix` goes into both the message and `data`: many hosts only show the message.
    pub fn new(code: i64, message: impl AsRef<str>, fix: &str) -> Self {
        Self {
            code,
            message: format!("{} fix: {fix}", message.as_ref()),
            data: json!({ "fix": fix }),
        }
    }
    pub(crate) fn with_data(mut self, key: &str, value: Value) -> Self {
        self.data[key] = value;
        self
    }
    pub(crate) fn unsupported_version(requested: &str) -> Self {
        Self::new(
            UNSUPPORTED_VERSION,
            "Unsupported protocol version.",
            "Retry with a version from data.supported.",
        )
        .with_data("supported", json!(SUPPORTED_VERSIONS))
        .with_data("requested", json!(clip(requested)))
    }
    pub(crate) fn header_mismatch(detail: &str) -> Self {
        Self::new(
            HEADER_MISMATCH,
            format!("Header mismatch: {detail}."),
            "Send MCP-Protocol-Version, Mcp-Method and, where required, Mcp-Name with the same values as the body.",
        )
    }
    pub(crate) fn method_not_found(method: &str) -> Self {
        Self::new(
            METHOD_NOT_FOUND,
            format!("Method not found: {}.", clip(method)),
            "Call server/discover (2026-07-28) or initialize (2025-11-25) to see what this server offers.",
        )
    }
    pub(crate) fn invalid_params(message: impl AsRef<str>, fix: &str) -> Self {
        Self::new(INVALID_PARAMS, message, fix)
    }
    pub fn to_response(&self, id: &Value) -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": self.code, "message": self.message, "data": self.data },
        })
    }
}

/// Client-supplied text echoed in an error stays short.
pub(crate) fn clip(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).take(80).collect()
}

/// One parsed JSON-RPC message.
#[derive(Debug, Clone, PartialEq)]
pub enum Incoming {
    Request {
        id: Value,
        method: String,
        params: Map<String, Value>,
    },
    Notification {
        method: String,
        params: Map<String, Value>,
    },
    /// This server sends no requests, so answers are ignored.
    Response,
}

/// Parse one message. On failure the ready-to-send error response is returned.
pub fn parse_message(bytes: &[u8]) -> Result<Incoming, Value> {
    let value: Value = serde_json::from_slice(bytes).map_err(|_| {
        RpcError::new(
            PARSE_ERROR,
            "Parse error.",
            "Send one UTF-8 JSON-RPC 2.0 object per message.",
        )
        .to_response(&Value::Null)
    })?;
    let id = match value.get("id") {
        Some(id) if id.is_string() || id.is_i64() || id.is_u64() => Some(id.clone()),
        _ => None,
    };
    let invalid = |why: &str, fix: &str| {
        Err(RpcError::new(INVALID_REQUEST, why, fix)
            .to_response(id.as_ref().unwrap_or(&Value::Null)))
    };
    let Value::Object(mut msg) = value else {
        return invalid(
            "Message is not an object.",
            "Send a single JSON-RPC object; batches are not supported.",
        );
    };
    if msg.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return invalid("Missing jsonrpc version.", "Set \"jsonrpc\": \"2.0\".");
    }
    let method = match msg.remove("method") {
        Some(Value::String(m)) => m,
        None if msg.contains_key("result") || msg.contains_key("error") => {
            return Ok(Incoming::Response);
        }
        _ => return invalid("Missing method.", "Set \"method\" to a string."),
    };
    let params = match msg.remove("params") {
        None => Map::new(),
        Some(Value::Object(p)) => p,
        Some(_) => return invalid("params is not an object.", "Pass params by name."),
    };
    match (msg.contains_key("id"), &id) {
        (true, Some(id)) => Ok(Incoming::Request {
            id: id.clone(),
            method,
            params,
        }),
        (false, _) => Ok(Incoming::Notification { method, params }),
        (true, None) => invalid(
            "id is neither a string nor an integer.",
            "Use a string or integer id.",
        ),
    }
}
