//! Metasearch with result fusion.
//!
//! [`MetaSearchEngine::from_config`] is the entry point. It queries the engines in
//! parallel through the shared [`Fetcher`](sonde_proto::Fetcher), merges their rankings
//! with [`fuse`], pauses engines that block us, and caches answers in SQLite.
//!
//! Titles and snippets are untrusted text.

mod cache;
mod canonical;
mod engines;
mod fusion;
mod health;
mod meta;
mod passage;
mod quality;
mod relevance;
mod suggest;
#[cfg(test)]
mod testing;
mod text;

pub use cache::{CacheConfig, SearchCache};
pub use canonical::{DomainFilter, canonicalize_url, clean_url};
pub use engines::{
    ArxivEngine, BingHtmlEngine, BraveApiEngine, DuckDuckGoHtmlEngine, GitHubSearchEngine,
    ParallelEngine, SearxngEngine, SerperApiEngine, StartpageHtmlEngine, TonlineEngine,
    WikipediaEngine, YahooHtmlEngine,
};
pub use fusion::{RRF_K, RankedList, fuse, rrf_score};
pub use health::{BreakerConfig, EngineHealth, EngineStatus};
pub use meta::{EngineProfile, EngineRole, MetaSearchBuilder, MetaSearchEngine};
pub use quality::domain_quality;
pub use text::Language;
