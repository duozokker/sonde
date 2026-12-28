//! Dual-era MCP server over a [`SondeRuntime`](sonde_proto::SondeRuntime).
//!
//! One dispatcher serves the stateless `2026-07-28` protocol and the `initialize`
//! handshake of `2025-11-25` / `2025-06-18`, over stdio and Streamable HTTP.
//!
//! Security rules this crate enforces:
//! - Tool, resource and event listings are static; nothing from a page reaches them.
//! - Results holding web content start with `UNTRUSTED_PREFIX` and set
//!   `_meta.untrustedContent: true`.
//! - Large results go to a file instead of the model's context.
//! - Scripts reach only the `sonde` object: no filesystem, network or process access.

mod args;
mod events;
mod http;
mod ops;
mod output;
mod protocol;
mod script;
mod server;
mod skill;
mod stdio;
mod surface;
mod worker;

pub use events::EventLog;
pub use http::{MCP_MODE_HEADER, SESSION_HEADER};
pub use output::{OFFLOAD_URI_PREFIX, ToolOutput};
pub use protocol::{
    Incoming, LATEST_LEGACY_VERSION, MODERN_VERSION, RpcError, SUPPORTED_VERSIONS, parse_message,
};
pub use script::ScriptLimits;
pub use server::{Connection, McpServer, Transport};
pub use skill::SKILL_URI;
pub use surface::{COMPACT_TOOLS, FULL_TOOLS, mode_for_client, tools};
pub use worker::{WORKER_ARGUMENT, run_worker, use_worker};
