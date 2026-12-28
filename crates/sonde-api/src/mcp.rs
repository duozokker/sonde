//! `/mcp`: the Streamable HTTP endpoint, forwarded to a plugged-in handler.

use crate::{ApiError, ApiState, auth::KEY_HEADERS};
use async_trait::async_trait;
use axum::{
    body::Bytes,
    extract::State,
    http::{HeaderMap, Method, header},
    response::{IntoResponse, Response},
};
use sonde_proto::{ErrorCode, SondeError};
use std::fmt;

/// One Streamable HTTP exchange, already authenticated.
pub struct McpHttpRequest {
    /// `POST` carries JSON-RPC, `GET` opens a stream, `DELETE` ends a session.
    pub method: Method,
    /// Credential headers are removed.
    pub headers: HeaderMap,
    /// The raw JSON-RPC payload. Empty for `GET` and `DELETE`.
    pub body: Bytes,
}

/// Shows the body's size only: it may hold typed secrets.
impl fmt::Debug for McpHttpRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("McpHttpRequest")
            .field("method", &self.method)
            .field("body_bytes", &self.body.len())
            .finish_non_exhaustive()
    }
}

/// The MCP server behind `/mcp`. The handler owns the protocol: status codes,
/// session headers, and whether the answer is JSON or an SSE stream.
#[async_trait]
pub trait McpHttpHandler: Send + Sync {
    async fn handle(&self, request: McpHttpRequest) -> Response;
}

pub(crate) async fn endpoint(
    State(state): State<ApiState>,
    method: Method,
    mut headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(handler) = state.mcp_handler() else {
        return ApiError::from(
            SondeError::new(ErrorCode::NotConfigured, "this server has no MCP handler")
                .with_fix("Start Sonde with MCP enabled, or use the REST API."),
        )
        .into_response();
    };
    headers.remove(header::AUTHORIZATION);
    headers.remove(header::PROXY_AUTHORIZATION);
    headers.remove(header::COOKIE);
    for name in KEY_HEADERS {
        headers.remove(name);
    }
    handler
        .handle(McpHttpRequest {
            method,
            headers,
            body,
        })
        .await
}
