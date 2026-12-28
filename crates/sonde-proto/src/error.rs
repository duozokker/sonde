//! The one error type every crate returns.

use serde::{Deserialize, Serialize};

pub type SondeResult<T> = Result<T, SondeError>;

macro_rules! error_codes {
    ($($(#[$doc:meta])* $variant:ident = $name:literal, $status:literal, $retry:literal;)*) => {
        /// Stable machine-readable error code.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        pub enum ErrorCode { $($(#[$doc])* #[serde(rename = $name)] $variant,)* }

        impl ErrorCode {
            pub const ALL: &'static [ErrorCode] = &[$(ErrorCode::$variant,)*];
            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $name,)* }
            }
            /// Status `sonde-api` answers with.
            pub const fn http_status(self) -> u16 {
                match self { $(Self::$variant => $status,)* }
            }
            /// Whether repeating the identical call later can succeed.
            pub const fn is_retryable(self) -> bool {
                match self { $(Self::$variant => $retry,)* }
            }
        }
    };
}

error_codes! {
    InvalidRequest = "invalid_request", 400, false;
    Unauthorized = "unauthorized", 401, false;
    Forbidden = "forbidden", 403, false;
    /// The SSRF guard refused the destination.
    EgressBlocked = "egress_blocked", 403, false;
    /// The target shows the page only to people who are logged in there.
    LoginRequired = "login_required", 403, false;
    NotFound = "not_found", 404, false;
    /// E.g. browser profile already in use.
    Conflict = "conflict", 409, false;
    Cancelled = "cancelled", 409, false;
    /// Takeover ticket already used, expired or unknown.
    TicketInvalid = "ticket_invalid", 410, false;
    PayloadTooLarge = "payload_too_large", 413, false;
    ExtractFailed = "extract_failed", 422, false;
    /// A human controls the session; agent access is closed until they finish.
    TakeoverActive = "takeover_active", 423, true;
    RateLimited = "rate_limited", 429, true;
    Internal = "internal", 500, false;
    Storage = "storage", 500, false;
    /// Feature needs configuration, e.g. a captcha key.
    NotConfigured = "not_configured", 501, false;
    /// Target answered with a bot wall that could not be passed.
    ChallengeBlocked = "challenge_blocked", 502, false;
    CaptchaFailed = "captcha_failed", 502, true;
    DnsFailed = "dns_failed", 502, true;
    ConnectFailed = "connect_failed", 502, true;
    ProxyFailed = "proxy_failed", 502, true;
    /// A provider API (search engine, captcha service) answered unusably.
    UpstreamFailed = "upstream_failed", 502, true;
    BrowserCrashed = "browser_crashed", 502, true;
    BrowserUnavailable = "browser_unavailable", 503, true;
    CapacityExhausted = "capacity_exhausted", 503, true;
    Timeout = "timeout", 504, true;
}

impl std::fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Structured error. `message` and `fix` reach agents and logs:
/// never put credentials or raw page text into them.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, Serialize, Deserialize)]
#[error("{code}: {message}")]
pub struct SondeError {
    pub code: ErrorCode,
    pub message: String,
    /// The next step that would make the call succeed, written for an agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
}

impl SondeError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            fix: None,
            retry_after_ms: None,
        }
    }
    #[must_use]
    pub fn with_fix(mut self, fix: impl Into<String>) -> Self {
        self.fix = Some(fix.into());
        self
    }
    #[must_use]
    pub fn with_retry_after_ms(mut self, ms: u64) -> Self {
        self.retry_after_ms = Some(ms);
        self
    }
    pub fn http_status(&self) -> u16 {
        self.code.http_status()
    }
    pub fn is_retryable(&self) -> bool {
        self.code.is_retryable()
    }
    /// REST error envelope: `{"error":{"code","message","fix","retryable","retry_after_ms"}}`.
    pub fn to_body(&self) -> serde_json::Value {
        serde_json::json!({ "error": {
            "code": self.code,
            "message": self.message,
            "fix": self.fix,
            "retryable": self.is_retryable(),
            "retry_after_ms": self.retry_after_ms,
        }})
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidRequest, message)
    }
    pub fn not_found(what: &str, id: &str) -> Self {
        Self::new(ErrorCode::NotFound, format!("{what} `{id}` does not exist"))
    }
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Internal, message)
    }
    pub fn timeout(what: &str, ms: u64) -> Self {
        Self::new(ErrorCode::Timeout, format!("{what} exceeded {ms} ms"))
    }
    pub fn takeover_active(session_id: &str) -> Self {
        Self::new(
            ErrorCode::TakeoverActive,
            format!("a human controls session `{session_id}`"),
        )
        .with_fix("Wait for the `handoff.finished` event, then retry.")
    }
}

impl From<url::ParseError> for SondeError {
    fn from(e: url::ParseError) -> Self {
        Self::invalid(format!("invalid URL: {e}"))
            .with_fix("Pass an absolute URL such as https://example.com/path.")
    }
}
impl From<serde_json::Error> for SondeError {
    fn from(e: serde_json::Error) -> Self {
        Self::invalid(format!("invalid JSON: {e}"))
    }
}
impl From<std::io::Error> for SondeError {
    fn from(e: std::io::Error) -> Self {
        Self::new(ErrorCode::Storage, format!("I/O error: {e}"))
    }
}
