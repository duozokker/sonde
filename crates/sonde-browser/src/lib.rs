//! Chromium session pool: [`ChromiumBrowserPool`] implements [`sonde_proto::BrowserPool`].
//!
//! One Chromium process per session, each behind its own loopback egress proxy, plus a
//! few warm spares and one shared process for throwaway renders.
//!
//! How the security rules are kept:
//! - **Takeover isolation.** Chromium has no DevTools port: only this process is connected,
//!   over a pipe. A
//!   [`CdpLease`](sonde_proto::CdpLease) points at a loopback relay in this crate, which
//!   checks the lease on connect and cuts the sockets itself on revocation, whether or
//!   not the gateway does. State, leases and frame channels change under one lock
//!   (`lifecycle`), so no frame or lease can slip through between them.
//! - **Egress.** Chromium's proxy covers loopback too, WebRTC may not send UDP around it
//!   and hostnames are never resolved locally. The relay refuses the CDP commands that
//!   would sidestep this, or that touch files on this host (`filter`).
//! - **Cleanup.** Every Chromium runs in its own process group, killed on close, expiry,
//!   crash or drop. Survivors of a killed server are reaped at the next start.
//!
//! Known limit: an agent can leave a script in the page before a human takes over, and
//! read what it recorded afterwards. Hand over a session only if you trust the agent
//! that drove it.

mod cdp;
mod challenge;
mod chromium;
mod filter;
mod input;
mod lifecycle;
#[cfg(any(test, feature = "mock"))]
mod mock;
mod page;
mod pool;
mod relay;
mod render;
mod resources;
mod session;
mod settle;
mod uploads;

pub use cdp::{
    CdpClient, CdpEvent, CdpTransport, ChromiumBackend, EventFilter, EventHub, LaunchSpec,
};
pub use chromium::{DisplayMode, RealChromiumBackend, discover_chromium};
#[cfg(any(test, feature = "mock"))]
pub use mock::{MockCdpBackend, MockCdpTransport};
pub use pool::{BrowserOptions, ChromiumBrowserPool};
pub use render::RenderedPage;

use std::sync::{Mutex, MutexGuard};

/// Lock, ignoring poisoning: every critical section here leaves consistent data behind.
pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}
