//! SSRF guard and filtering egress proxy.
//!
//! [`DefaultEgressGuard`] decides which destinations are reachable.
//! [`LocalEgressProxy`] is the loopback proxy Chromium is pointed at, so everything a
//! page loads obeys the same guard.
//!
//! # Wiring Chromium
//!
//! Chromium never sends loopback and link-local destinations to a proxy unless told
//! to, which would skip the guard for exactly the addresses it exists for. Always pass
//! `--proxy-bypass-list=<-loopback>` (or `proxyBypassList: "<-loopback>"` in
//! `Target.createBrowserContext`). WebRTC uses UDP and ignores HTTP proxies: also pass
//! `--force-webrtc-ip-handling-policy=disable_non_proxied_udp`.
//!
//! # Who resolves names
//!
//! Every destination is resolved and checked here first. Direct connections and
//! `socks5://` upstreams then use only the checked addresses. `http://` and
//! `socks5h://` upstreams on the public internet receive the hostname and resolve it
//! again on their side. If such an upstream sits inside our own network, a second lookup
//! could be rebound to an internal address, so it receives the checked address instead.

mod guard;
mod http;
mod ip;
mod owner;
mod proxy;
mod upstream;

pub use guard::DefaultEgressGuard;
pub use ip::is_public;
pub use proxy::{ERROR_HEADER, LocalEgressProxy};
