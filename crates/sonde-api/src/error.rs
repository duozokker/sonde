//! `SondeError` on the wire, and a JSON extractor that never echoes values.

use axum::{
    Json,
    body::Bytes,
    extract::{FromRequest, OriginalUri, Request},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::de::DeserializeOwned;
use serde_json::json;
use sonde_proto::{ErrorCode, SondeError};

/// A [`SondeError`] as an HTTP response.
///
/// The body is the frozen REST envelope, `{"error":{"code","message","fix",…}}`.
/// The Firecrawl and Tavily routes use the shape their SDKs read.
#[derive(Debug)]
pub struct ApiError {
    error: SondeError,
    shape: Shape,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    Native,
    Firecrawl,
    Tavily,
}

pub type ApiResult<T> = Result<T, ApiError>;

impl ApiError {
    /// Firecrawl SDKs read `error` as a string next to `success: false`.
    #[must_use]
    pub fn firecrawl(mut self) -> Self {
        self.shape = Shape::Firecrawl;
        self
    }

    /// Tavily SDKs show `detail.error` and drop everything else.
    #[must_use]
    pub fn tavily(mut self) -> Self {
        self.shape = Shape::Tavily;
        self
    }

    /// In the shape of the API that `path` belongs to.
    pub(crate) fn for_path(self, path: &str) -> Self {
        if path.starts_with("/v2/") {
            self.firecrawl()
        } else if matches!(path, "/search" | "/tavily/search") {
            self.tavily()
        } else {
            self
        }
    }

    pub fn error(&self) -> &SondeError {
        &self.error
    }
}

impl From<SondeError> for ApiError {
    fn from(error: SondeError) -> Self {
        Self {
            error,
            shape: Shape::Native,
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let e = self.error;
        let status =
            StatusCode::from_u16(e.http_status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        if status.is_server_error() {
            // The code only: messages may name a destination.
            tracing::warn!(code = e.code.as_str(), "request failed");
        }
        let body = match self.shape {
            Shape::Firecrawl => json!({
                "success": false,
                "error": e.message,
                "code": e.code,
                "message": e.message,
                "fix": e.fix,
                "retryable": e.is_retryable(),
                "retry_after_ms": e.retry_after_ms,
            }),
            Shape::Native => e.to_body(),
            Shape::Tavily => {
                let mut body = e.to_body();
                let fix = e.fix.iter().flat_map(|fix| [" ", fix]);
                let detail: String = std::iter::once(e.message.as_str()).chain(fix).collect();
                body["detail"] = json!({ "error": detail });
                body
            }
        };
        let mut response = (status, Json(body)).into_response();
        if let Some(ms) = e.retry_after_ms {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from(ms.div_ceil(1000)));
        }
        if status == StatusCode::UNAUTHORIZED {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        response
    }
}

/// Like `axum::Json`, with structured errors that never repeat a submitted value.
/// An empty body reads as `{}`.
pub(crate) struct ApiJson<T>(pub T);

impl<S, T> FromRequest<S> for ApiJson<T>
where
    S: Send + Sync,
    T: DeserializeOwned,
{
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let path = req
            .extensions()
            .get::<OriginalUri>()
            .map_or(req.uri(), |u| &u.0)
            .path()
            .to_owned();
        read_json(req, state)
            .await
            .map(Self)
            .map_err(|e| e.for_path(&path))
    }
}

async fn read_json<S, T>(req: Request, state: &S) -> ApiResult<T>
where
    S: Send + Sync,
    T: DeserializeOwned,
{
    let is_json = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| {
            let mime = v.split(';').next().unwrap_or_default().trim();
            mime.eq_ignore_ascii_case("application/json")
                || mime.to_ascii_lowercase().ends_with("+json")
        });
    let body = Bytes::from_request(req, state).await.map_err(|rejection| {
        if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
            SondeError::new(ErrorCode::PayloadTooLarge, "request body is too large")
                .with_fix("Send a smaller body.")
        } else {
            SondeError::invalid("request body could not be read")
        }
    })?;
    if body.is_empty() {
        return parse(b"{}");
    }
    if is_json != Some(true) {
        return Err(SondeError::invalid("request body must be JSON")
            .with_fix("Send `Content-Type: application/json`.")
            .into());
    }
    parse(&body)
}

fn parse<T: DeserializeOwned>(body: &[u8]) -> ApiResult<T> {
    serde_json::from_slice(body).map_err(|e| {
        SondeError::invalid(format!("invalid JSON body: {}", scrub(&e.to_string())))
            .with_fix("Check field names and types against the API schema.")
            .into()
    })
}

/// serde and `url` repeat the offending value, which may be a password. Drop it.
pub(crate) fn scrub(message: &str) -> String {
    let mut out = message.to_owned();
    for marker in ["invalid type: ", "invalid value: ", "unknown variant "] {
        if let Some(found) = out.find(marker) {
            let start = found + marker.len();
            let end = out[start..]
                .rfind(", expected")
                .map_or(out.len(), |e| start + e);
            out.replace_range(start..end, "<redacted>");
            break;
        }
    }
    // First to last quote, so quotes inside the value cannot end it early.
    if let (Some(first), Some(last)) = (out.find('"'), out.rfind('"')) {
        out.replace_range(first..=last, "<redacted>");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[derive(Debug, serde::Deserialize)]
    struct Probe {
        #[allow(dead_code)]
        number: u64,
        #[allow(dead_code)]
        link: Option<url::Url>,
    }

    proptest! {
        #[test]
        fn errors_never_echo_string_values(secret in "zq[A-Za-z0-9 ,:\"`]{6,24}qz") {
            for body in [
                serde_json::json!({ "number": secret }),
                serde_json::json!({ "number": 1, "link": secret }),
            ] {
                // A secret with a colon can be a valid URL, so not every body fails.
                if let Err(err) = serde_json::from_value::<Probe>(body) {
                    let shown = scrub(&err.to_string());
                    prop_assert!(!shown.contains(&secret), "{shown}");
                }
            }
        }
    }
}
