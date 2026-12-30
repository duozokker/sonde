//! Browser-fingerprinted HTTP fetcher, challenge detection and captcha solving.
//!
//! - [`WreqFetcher`] implements `sonde_proto::Fetcher`. The SSRF guard runs on the
//!   initial URL and on every redirect hop, and connections go only to the addresses
//!   it approved, so DNS rebinding cannot slip in between check and connect.
//! - [`classify`] recognises bot walls and unrendered SPA shells without any I/O.
//! - [`TwoCaptchaSolver`] implements `sonde_proto::CaptchaSolver`.

mod captcha;
mod challenge;
mod dns;
mod error;
mod fetcher;
mod headers;
mod rest;
mod retry_after;

pub use captcha::{TWOCAPTCHA_BASE_URL, TwoCaptchaSolver, TwoCaptchaTiming};
pub use challenge::classify;
pub use fetcher::WreqFetcher;
pub use retry_after::{MAX_RETRY_AFTER, parse_retry_after, retry_after};
