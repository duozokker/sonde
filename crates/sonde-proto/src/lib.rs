//! Frozen contracts shared by every Sonde crate.
//!
//! Engine crates implement these traits; `sonde-api` and `sonde-mcp` consume them
//! through [`runtime::SondeRuntime`] and never depend on an engine crate directly.
//!
//! Wire conventions: JSON fields and enum values are `snake_case`. Compatibility
//! layers (Firecrawl, Browserbase) translate their `camelCase` in `sonde-api`.
//!
//! Everything a page can influence (body, title, links, snapshots) is untrusted.

pub mod browser;
pub mod config;
pub mod crawl;
pub mod egress;
pub mod error;
pub mod extract;
pub mod fetch;
pub mod mcp;
#[cfg(feature = "mock")]
pub mod mock;
pub mod retry_after;
pub mod runtime;
pub mod search;
pub mod secret;
pub mod source;
pub mod takeover;

pub use browser::*;
pub use config::*;
pub use crawl::*;
pub use egress::*;
pub use error::*;
pub use extract::*;
pub use fetch::*;
pub use mcp::*;
pub use retry_after::*;
pub use runtime::*;
pub use search::*;
pub use secret::*;
pub use source::*;
pub use takeover::*;

// Types that appear in the public API, so implementers never mismatch versions.
pub use async_trait::async_trait;
pub use bytes::Bytes;
pub use chrono::{DateTime, Utc};
pub use url::Url;

/// Time-ordered unique id such as `sess_0198f0…`. Not a secret: never use as a credential.
pub fn new_id(prefix: &str) -> String {
    format!("{prefix}_{}", uuid::Uuid::now_v7().simple())
}
