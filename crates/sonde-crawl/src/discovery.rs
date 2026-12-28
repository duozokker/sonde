//! `robots.txt` and sitemap retrieval.

use crate::{
    politeness::{HostLimiter, Slot},
    robots::Robots,
    scrape::Pipeline,
    urls::origin_of,
};
use futures_util::future::join_all;
use sonde_proto::{
    ErrorCode, FetchRequest, FetchResponse, ScrapeOptions, SitemapEntry, SondeError, SondeResult,
};
use std::{
    collections::{HashSet, VecDeque},
    time::Duration,
};
use tokio::{
    sync::mpsc,
    time::{Instant, timeout_at},
};
use url::Url;

pub(crate) const MAX_SITEMAP_FILES: usize = 50;
const MAX_INDEX_DEPTH: u8 = 3;
const PARALLEL_SITEMAPS: usize = 4;
const ROBOTS_MAX_BYTES: usize = 512 * 1024;
/// Limit of the sitemap protocol, and what the parser accepts.
const SITEMAP_MAX_BYTES: usize = 50 * 1024 * 1024;

/// What `robots.txt` of one origin told us.
#[derive(Debug, Clone)]
pub(crate) enum RobotsState {
    Rules(Robots),
    /// Server error or no response: nothing may be crawled (RFC 9309).
    Unreachable(SondeError),
}

#[derive(Clone, Copy)]
pub(crate) struct Net<'a> {
    pub pipeline: &'a Pipeline,
    pub limiter: &'a HostLimiter,
    /// Profile, proxy and timeout; custom headers are deliberately not sent.
    pub options: &'a ScrapeOptions,
    pub delay: Duration,
}

impl Net<'_> {
    async fn fetch(self, url: Url, max_bytes: usize) -> SondeResult<(FetchResponse, Slot)> {
        self.pipeline.check_url(&url)?;
        let host = url.host_str().unwrap_or_default().to_owned();
        let slots = &self.pipeline.slots;
        let slot = self.limiter.wait(&host, self.delay, slots).await;
        let mut request = FetchRequest::new(url);
        request.profile = self.options.profile;
        request.proxy = self.options.proxy.clone();
        request.timeout_ms = self.options.timeout_ms;
        request.max_bytes = max_bytes;
        Ok((self.pipeline.fetcher.fetch(request).await?, slot))
    }

    pub async fn robots(self, url: &Url) -> RobotsState {
        let Ok(target) = origin_of(url).join("/robots.txt") else {
            return RobotsState::Rules(Robots::default());
        };
        let response = match self.fetch(target, ROBOTS_MAX_BYTES).await {
            Ok((response, _)) => response,
            Err(e) => return RobotsState::Unreachable(e),
        };
        match response.status {
            200..=299 => RobotsState::Rules(Robots::parse(&response.body)),
            status @ (429 | 500..) => RobotsState::Unreachable(
                SondeError::new(
                    ErrorCode::UpstreamFailed,
                    format!("robots.txt answered {status}"),
                )
                .with_fix("Retry later, or set ignore_robots."),
            ),
            // Missing or forbidden: no restrictions.
            _ => RobotsState::Rules(Robots::default()),
        }
    }

    /// Send the page entries of `/sitemap.xml`, the `declared` sitemaps and their indexes
    /// to `out` as they arrive. Stops at `max_entries`, at `deadline` or when `out` is
    /// closed.
    pub async fn sitemaps(
        self,
        seed: &Url,
        declared: &[String],
        max_entries: usize,
        deadline: Instant,
        out: mpsc::Sender<Vec<SitemapEntry>>,
    ) {
        let origin = origin_of(seed);
        let mut queue: VecDeque<(Url, u8)> = declared
            .iter()
            .map(String::as_str)
            .chain(["/sitemap.xml"])
            .filter_map(|s| origin.join(s).ok())
            .map(|u| (u, 0))
            .collect();
        let mut seen = HashSet::new();
        let mut room = max_entries;

        while room > 0 && Instant::now() < deadline {
            let mut batch = Vec::new();
            while batch.len() < PARALLEL_SITEMAPS && seen.len() < MAX_SITEMAP_FILES {
                let Some((url, depth)) = queue.pop_front() else {
                    break;
                };
                if seen.insert(url.as_str().to_owned()) {
                    batch.push((url, depth));
                }
            }
            if batch.is_empty() {
                break;
            }
            let parsed = join_all(batch.into_iter().map(|(url, depth)| async move {
                let found = timeout_at(deadline, self.sitemap(url)).await;
                (found.ok().and_then(Result::ok), depth)
            }))
            .await;
            let mut entries = Vec::new();
            for (found, depth) in parsed {
                for entry in found.into_iter().flatten() {
                    if !entry.is_index {
                        if entries.len() < room {
                            entries.push(entry);
                        }
                    } else if depth < MAX_INDEX_DEPTH
                        && queue.len() < MAX_SITEMAP_FILES
                        && let Ok(child) = origin.join(&entry.loc)
                    {
                        queue.push_back((child, depth + 1));
                    }
                }
            }
            room -= entries.len();
            if !entries.is_empty() && out.send(entries).await.is_err() {
                break;
            }
        }
    }

    async fn sitemap(self, url: Url) -> SondeResult<Vec<SitemapEntry>> {
        let host = url.host_str().unwrap_or_default().to_owned();
        let (response, slot) = self.fetch(url, SITEMAP_MAX_BYTES).await?;
        if !(200..300).contains(&response.status) {
            return Ok(Vec::new());
        }
        if response.truncated {
            tracing::warn!(%host, limit = SITEMAP_MAX_BYTES, "sitemap truncated, entries are missing");
        }
        let extractor = self.pipeline.extractor.clone();
        tokio::task::spawn_blocking(move || {
            let _slot = slot;
            extractor.parse_sitemap(&response.body)
        })
        .await
        .map_err(|_| SondeError::new(ErrorCode::ExtractFailed, "sitemap parser crashed"))?
    }
}
