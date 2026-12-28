//! The assembled engine that `sonde-api` and `sonde-mcp` run against.

use crate::{
    BrowserPool, Crawler, EgressGuard, Extractor, Fetcher, SearchEngine, SondeConfig,
    TakeoverController,
};
use std::sync::Arc;

/// `sonde-cli` builds the real one; tests use `mock::MockRuntime` (feature `mock`).
pub trait SondeRuntime: Send + Sync {
    fn config(&self) -> &SondeConfig;
    fn egress(&self) -> Arc<dyn EgressGuard>;
    fn fetcher(&self) -> Arc<dyn Fetcher>;
    fn extractor(&self) -> Arc<dyn Extractor>;
    fn crawler(&self) -> Arc<dyn Crawler>;
    fn search(&self) -> Arc<dyn SearchEngine>;
    fn browser(&self) -> Arc<dyn BrowserPool>;
    fn takeover(&self) -> Arc<dyn TakeoverController>;
}
