//! `robots.txt` and sitemap retrieval.

use crate::{
    politeness::{HostLimiter, Slot},
    robots::Robots,
    scrape::{MAX_TIMEOUT_MS, Pipeline},
    urls::origin_of,
};
use futures_util::future::join_all;
use sonde_proto::{
    ErrorCode, FetchRequest, FetchResponse, ScrapeOptions, SitemapEntry, SondeError, SondeResult,
    pause_after_429,
};
use std::{
    collections::{HashSet, VecDeque},
    time::Duration,
};
use tokio::{
    sync::{Semaphore, mpsc},
    time::{Instant, timeout_at},
};
use url::Url;

/// The largest sites have some hundred.
pub(crate) const MAX_SITEMAP_FILES: usize = 500;
/// Batches of entries read ahead.
pub(crate) const SITEMAP_BACKLOG: usize = 50;
const USUAL_SITEMAP: &str = "/sitemap.xml";
/// Tried when that one and `robots.txt` lead nowhere.
const OTHER_SITEMAPS: [&str; 3] = [
    "/sitemap_index.xml",
    "/wp-sitemap.xml",
    "/sitemap-index.xml",
];
const MAX_INDEX_DEPTH: u8 = 3;
const PARALLEL_SITEMAPS: usize = 4;
const ROBOTS_MAX_BYTES: usize = 512 * 1024;
/// Limit of the sitemap protocol, and what the parser accepts.
const SITEMAP_MAX_BYTES: usize = 50 * 1024 * 1024;
/// Few are larger. Those are loaded again in full, taking turns.
const SITEMAP_USUAL_BYTES: usize = 4 * 1024 * 1024;

// For the whole process: together they bound the memory that sitemaps can take, however
// many jobs meet sites that send as much as they can.
static LARGE_SITEMAPS: Semaphore = Semaphore::const_new(2);
/// Parsing one may unpack it to its full size first.
static PARSED_SITEMAPS: Semaphore = Semaphore::const_new(4);

/// What `robots.txt` of one origin told us.
#[derive(Debug, Clone)]
pub(crate) enum RobotsState {
    Rules(Robots),
    /// Server error or no response: nothing may be crawled (RFC 9309).
    Unreachable(SondeError),
}

struct SitemapFile {
    url: Url,
    /// Indexes that led here.
    depth: u8,
    guessed: bool,
}

#[derive(Default)]
struct SitemapRead {
    entries: Vec<SitemapEntry>,
    truncated: bool,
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
        request.timeout_ms = self.options.timeout_ms.min(MAX_TIMEOUT_MS);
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
            429 => {
                RobotsState::Unreachable(SondeError::slow_down(pause_after_429(&response.headers)))
            }
            status @ 500.. => RobotsState::Unreachable(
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

    /// Send the page entries of the `declared` sitemaps, the usual ones and their indexes to
    /// `out` as they arrive. Stops at `max_entries`, at `deadline` or when `out` is closed.
    /// Returns whether that was everything.
    pub async fn sitemaps(
        self,
        seed: &Url,
        declared: &[String],
        max_entries: usize,
        deadline: Instant,
        out: mpsc::Sender<Vec<SitemapEntry>>,
    ) -> bool {
        let origin = origin_of(seed);
        let guess = |path: &&str| {
            let url = origin.join(path).ok()?;
            Some(SitemapFile {
                url,
                depth: 0,
                guessed: true,
            })
        };
        let mut queue: VecDeque<SitemapFile> = declared
            .iter()
            .filter_map(|s| origin.join(s).ok())
            .map(|url| SitemapFile {
                url,
                depth: 0,
                guessed: false,
            })
            .chain([USUAL_SITEMAP].iter().filter_map(guess))
            .collect();
        let mut others = OTHER_SITEMAPS.iter().filter_map(guess).collect::<Vec<_>>();
        let mut seen = HashSet::new();
        let mut room = max_entries;
        let mut complete = true;
        let mut found_any = false;

        loop {
            let mut batch = Vec::new();
            while batch.len() < PARALLEL_SITEMAPS && seen.len() < MAX_SITEMAP_FILES {
                let Some(file) = queue.pop_front() else {
                    break;
                };
                if seen.insert(file.url.as_str().to_owned()) {
                    batch.push(file);
                }
            }
            if batch.is_empty() && queue.is_empty() && !found_any && !others.is_empty() {
                queue.extend(std::mem::take(&mut others));
                continue;
            }
            if batch.is_empty() {
                complete &= queue.is_empty();
                break;
            }
            if room == 0 || Instant::now() >= deadline {
                complete = false;
                break;
            }
            let read = join_all(batch.into_iter().map(|file| async move {
                let read = timeout_at(deadline, self.sitemap(file.url.clone())).await;
                let read = read.unwrap_or_else(|_| Err(SondeError::timeout("sitemap", 0)));
                (read, file)
            }))
            .await;
            let mut entries = Vec::new();
            for (read, file) in read {
                let read = match read {
                    Ok(read) => read,
                    // Nobody said that there is one.
                    Err(e)
                        if file.guessed
                            && !matches!(e.code, ErrorCode::Timeout | ErrorCode::RateLimited) =>
                    {
                        continue;
                    }
                    Err(e) => {
                        let host = file.url.host_str().unwrap_or_default();
                        tracing::warn!(host, code = %e.code, "sitemap not read, entries are missing");
                        complete = false;
                        continue;
                    }
                };
                complete &= !read.truncated;
                found_any |= !read.entries.is_empty();
                for entry in read.entries {
                    if !entry.is_index {
                        if entries.len() < room {
                            entries.push(entry);
                        } else {
                            complete = false;
                        }
                    } else if let Ok(url) = origin.join(&entry.loc) {
                        // One more than can be read tells that some are left out.
                        if file.depth < MAX_INDEX_DEPTH && queue.len() <= MAX_SITEMAP_FILES {
                            queue.push_back(SitemapFile {
                                url,
                                depth: file.depth + 1,
                                guessed: false,
                            });
                        } else {
                            complete = false;
                        }
                    }
                }
            }
            room -= entries.len();
            if !entries.is_empty() && out.send(entries).await.is_err() {
                return false;
            }
        }
        if !complete {
            let host = origin.host_str().unwrap_or_default();
            tracing::warn!(host, files = seen.len(), "not every sitemap entry was read");
        }
        complete
    }

    async fn sitemap(self, url: Url) -> SondeResult<SitemapRead> {
        let host = url.host_str().unwrap_or_default().to_owned();
        let (mut response, mut slot) = self.fetch(url.clone(), SITEMAP_USUAL_BYTES).await?;
        let mut large = None;
        if response.truncated {
            // Holds neither memory nor a slot while it waits.
            drop((response, slot));
            large = LARGE_SITEMAPS.acquire().await.ok();
            (response, slot) = self.fetch(url, SITEMAP_MAX_BYTES).await?;
        }
        match response.status {
            200..=299 => {}
            429 => return Err(SondeError::slow_down(pause_after_429(&response.headers))),
            status @ 500.. => {
                return Err(SondeError::new(
                    ErrorCode::UpstreamFailed,
                    format!("sitemap answered {status}"),
                ));
            }
            _ => return Ok(SitemapRead::default()),
        }
        let truncated = response.truncated;
        if truncated {
            tracing::warn!(%host, limit = SITEMAP_MAX_BYTES, "sitemap truncated, entries are missing");
        }
        let extractor = self.pipeline.extractor.clone();
        let parsed = PARSED_SITEMAPS.acquire().await.ok();
        tokio::task::spawn_blocking(move || {
            let _held = (slot, large, parsed);
            let entries = extractor.parse_sitemap(&response.body)?;
            Ok(SitemapRead { entries, truncated })
        })
        .await
        .map_err(|_| SondeError::new(ErrorCode::ExtractFailed, "sitemap parser crashed"))?
    }
}
