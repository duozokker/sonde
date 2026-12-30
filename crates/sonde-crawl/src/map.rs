//! Fast site mapper: sitemaps plus the links of the given page.

use crate::{
    discovery::{Net, RobotsState, SITEMAP_BACKLOG},
    politeness::HostLimiter,
    scrape::{MAX_TIMEOUT_MS, Pipeline, Scraped, millis, net_options},
    sitemap_conflict,
    urls::{Scope, Section, dedup_key, is_asset, normalize_url},
};
use sonde_proto::{
    ExtractFormat, MapLink, MapRequest, MapResponse, ScrapeRequest, SondeError, SondeResult,
};
use std::{collections::HashMap, time::Duration};
use tokio::{
    sync::mpsc,
    time::{Instant, timeout_at},
};
use url::Url;

const MAX_LINKS: usize = 100_000;

/// Order of the links without a search.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Rank {
    /// Below the path of the start URL.
    Section,
    /// Linked from the start page.
    Linked,
    /// Elsewhere on the site.
    Site,
}

struct Collector {
    scope: Scope,
    section: Section,
    ignore_query: bool,
    /// Keyed by deduplication key.
    links: HashMap<String, (Rank, MapLink)>,
    /// Links that rank above `Site`.
    preferred: usize,
}

impl Collector {
    fn add(&mut self, url: &str, on_page: bool, title: Option<String>, about: Option<String>) {
        let Ok(url) = Url::parse(url) else { return };
        let url = normalize_url(&url);
        if !self.scope.contains(&url) || is_asset(&url) {
            return;
        }
        if self.ignore_query && url.query().is_some() {
            return;
        }
        let rank = if self.section.contains(&url) {
            Rank::Section
        } else if on_page {
            Rank::Linked
        } else {
            Rank::Site
        };
        let (known, link) = self.links.entry(dedup_key(&url)).or_insert_with(|| {
            let link = MapLink {
                url: url.into(),
                ..MapLink::default()
            };
            (Rank::Site, link)
        });
        if rank < *known {
            self.preferred += usize::from(*known == Rank::Site);
            *known = rank;
        }
        if link.title.is_none() {
            link.title = title.filter(|t| !t.trim().is_empty());
        }
        if link.description.is_none() {
            link.description = about;
        }
    }

    /// Returns why the page is of no use, if so.
    fn add_page(&mut self, page: SondeResult<Scraped>) -> Option<SondeError> {
        let page = match page {
            Ok(page) => page,
            Err(e) => return Some(e),
        };
        // `example.com` -> `docs.example.com` must not filter out every link.
        self.scope.add(&page.final_url);
        self.section.add(&page.final_url);
        let status = page.response.status;
        let mut failure = None;
        if page.response.challenge.is_blocked() && page.links.is_empty() {
            failure = Some(page.response.challenge.to_error());
        } else if (200..300).contains(&status) {
            self.add(
                page.final_url.as_str(),
                true,
                page.response.page.title,
                page.response.page.description,
            );
        }
        for link in page.links {
            self.add(&link.url, true, Some(link.text), None);
        }
        failure
    }
}

pub(crate) async fn run(
    pipeline: &Pipeline,
    limiter: &HostLimiter,
    mut req: MapRequest,
) -> SondeResult<MapResponse> {
    let started = Instant::now();
    req.timeout_ms = req.timeout_ms.min(MAX_TIMEOUT_MS);
    pipeline.check_url(&req.url)?;
    if req.limit == 0 {
        return Err(SondeError::invalid("limit must be at least 1"));
    }
    let budget = Duration::from_millis(req.timeout_ms);
    let deadline = started
        .checked_add(budget)
        .ok_or_else(|| SondeError::invalid("timeout_ms is too large"))?;
    if req.sitemap_only && req.ignore_sitemap {
        return Err(sitemap_conflict());
    }
    let start = req.url.clone();
    let options = net_options(None, req.timeout_ms);
    let net = Net {
        pipeline,
        limiter,
        options: &options,
        delay: Duration::ZERO,
    };

    let (listed, mut sitemaps) = mpsc::channel(SITEMAP_BACKLOG);
    let read = async move {
        if req.ignore_sitemap {
            return true;
        }
        let declared = match timeout_at(deadline, net.robots(&start)).await {
            Ok(RobotsState::Rules(r)) => Some(r.sitemaps().to_vec()),
            // There may be sitemaps we do not know of.
            _ => None,
        };
        // Scope and search discard entries, so `limit` must not bound the read.
        let known = declared.as_deref().unwrap_or_default();
        let read_all = net.sitemaps(&start, known, MAX_LINKS, deadline, listed);
        read_all.await && declared.is_some()
    };
    let page = async {
        let mut request = ScrapeRequest::new(req.url.clone());
        request.options = options.clone();
        request.options.extract.formats = vec![ExtractFormat::Metadata];
        timeout_at(deadline, async {
            let slot = pipeline.slots.take().await;
            pipeline.scrape(request, true, None, slot).await
        })
        .await
        .unwrap_or_else(|_| Err(SondeError::timeout("map", req.timeout_ms)))
    };
    tokio::pin!(read, page);

    let limit = req.limit.min(MAX_LINKS);
    let words = search_words(req.search.as_deref());
    let mut found = Collector {
        scope: Scope::new(&req.url, req.include_subdomains, false),
        section: Section::new(&req.url),
        ignore_query: req.ignore_query,
        links: HashMap::new(),
        preferred: 0,
    };
    let mut failure = None;
    let mut early = Vec::new();
    let mut truncated = false;
    let (mut reading, mut page_pending) = (true, !req.sitemap_only);
    loop {
        tokio::select! {
            got = &mut page, if page_pending => {
                page_pending = false;
                failure = found.add_page(got);
            }
            Some(entries) = sitemaps.recv() => early.extend(entries),
            complete = &mut read, if reading => {
                reading = false;
                truncated |= !complete;
            }
            else => break,
        }
        // Only the page tells whether the site moved to another host.
        if page_pending {
            continue;
        }
        for entry in early.drain(..) {
            found.add(&entry.loc, false, None, None);
        }
        // With enough links from where the caller pointed, the rest of a large site is not
        // worth the wait. A search has to see everything.
        if words.is_empty() && !found.section.is_whole_site() && found.preferred >= limit {
            truncated |= reading || !sitemaps.is_empty();
            break;
        }
    }
    if let Some(e) = failure {
        if found.links.is_empty() {
            return Err(e);
        }
        truncated = true;
    }
    if req.sitemap_only && found.links.is_empty() && truncated {
        pipeline.fetcher.may_ask(&req.url)?;
    }

    let mut links = rank(found.links.into_values().collect(), &words);
    truncated |= links.len() > limit;
    links.truncate(limit);
    Ok(MapResponse {
        links,
        truncated,
        elapsed_ms: millis(started.elapsed()),
    })
}

fn search_words(search: Option<&str>) -> Vec<String> {
    search
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_lowercase)
        .collect()
}

/// Without a search: by rank, then URL. With one: only links mentioning a word, best first.
fn rank(mut links: Vec<(Rank, MapLink)>, words: &[String]) -> Vec<MapLink> {
    if words.is_empty() {
        links.sort_by(|(a, x), (b, y)| a.cmp(b).then_with(|| x.url.cmp(&y.url)));
        return links.into_iter().map(|(_, link)| link).collect();
    }
    let mut scored: Vec<(usize, MapLink)> = links
        .into_iter()
        .filter_map(|(_, link)| {
            let url = link.url.to_lowercase();
            let title = link.title.as_deref().unwrap_or_default().to_lowercase();
            let about = link
                .description
                .as_deref()
                .unwrap_or_default()
                .to_lowercase();
            let score: usize = words
                .iter()
                .map(|w| {
                    3 * usize::from(title.contains(w))
                        + 2 * usize::from(url.contains(w))
                        + usize::from(about.contains(w))
                })
                .sum();
            (score > 0).then_some((score, link))
        })
        .collect();
    scored.sort_by(|(a, x), (b, y)| b.cmp(a).then_with(|| x.url.cmp(&y.url)));
    scored.into_iter().map(|(_, link)| link).collect()
}
