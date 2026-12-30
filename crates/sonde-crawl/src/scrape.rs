//! The one scrape path: fetch, escalate to Chromium if needed, extract.

use crate::{
    elements::{self, Wanted},
    login,
    politeness::{Slot, Slots},
    signals,
    urls::{is_hash_route, is_web},
};
use chrono::{DateTime, NaiveDateTime, Utc};
use sonde_proto::{
    BrowserPool, Bytes, ChallengeKind, EgressGuard, ErrorCode, ExtractFormat, ExtractOptions,
    ExtractRequest, ExtractedPage, Extractor, FetchRequest, FetchResponse, Fetcher, PageLink,
    ProxyConfig, RenderMode, RenderRequest, ScrapeOptions, ScrapeRequest, ScrapeResponse,
    SondeError, SondeResult,
};
use std::{sync::Arc, time::Duration};
use tokio::time::{Instant, timeout};
use url::Url;

/// Slack on top of the fetcher's own timeout before we give up on it.
const FETCH_GRACE: Duration = Duration::from_secs(1);
const MAX_RETRY_AFTER: Duration = Duration::from_secs(30);
/// Whatever a caller asks for: a page holds one of few slots meanwhile.
pub(crate) const MAX_TIMEOUT_MS: u64 = 300_000;
const MAX_WAIT_MS: u64 = 60_000;

pub(crate) struct Pipeline {
    pub fetcher: Arc<dyn Fetcher>,
    pub extractor: Arc<dyn Extractor>,
    pub browser: Option<Arc<dyn BrowserPool>>,
    pub egress: Option<Arc<dyn EgressGuard>>,
    /// Whether the browser has a proxy for pages that turn direct requests away.
    pub fallback_proxy: bool,
    /// Pages fetched or extracted at the same time, whoever asked for them.
    pub slots: Slots,
}

pub(crate) struct Scraped {
    pub response: ScrapeResponse,
    /// Every link on the page; only filled when discovery was asked for.
    pub links: Vec<PageLink>,
    pub final_url: Url,
    /// As received, or as Chromium left it.
    pub body: Bytes,
    pub retry_after: Option<Duration>,
    pub validators: Validators,
}

/// What a server gave us to ask whether a page is still the same.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Validators {
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

impl Validators {
    fn of(got: &FetchResponse) -> Self {
        let header = |name| got.headers.get(name).map(str::to_owned);
        Self {
            etag: header("etag"),
            last_modified: header("last-modified"),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.etag.is_none() && self.last_modified.is_none()
    }
}

/// A page as an earlier crawl got it, to be used again if the server says so.
pub(crate) struct Known {
    pub validators: Validators,
    pub response: ScrapeResponse,
    pub links: Vec<String>,
}

impl Pipeline {
    /// Reject what can be rejected without any I/O. The fetcher and the browser resolve
    /// and check the target and an explicit proxy before they connect.
    pub fn check(&self, url: &Url, options: &ScrapeOptions) -> SondeResult<()> {
        self.check_url(url)?;
        elements::check(&options.attributes)?;
        signals::matchers(&options.signals)?;
        if options.render == RenderMode::Always && self.browser.is_none() {
            return Err(SondeError::new(
                ErrorCode::NotConfigured,
                "rendering was requested but no browser is configured",
            )
            .with_fix("Set render to `auto` or `never`, or configure Chromium."));
        }
        Ok(())
    }

    pub fn check_url(&self, url: &Url) -> SondeResult<()> {
        if !is_web(url) {
            return Err(
                SondeError::invalid("only http and https URLs can be scraped")
                    .with_fix("Pass an absolute URL such as https://example.com/path."),
            );
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(SondeError::invalid("URL must not contain credentials")
                .with_fix("Send an Authorization header instead."));
        }
        match &self.egress {
            Some(guard) => guard.validate_url(url),
            None => Ok(()),
        }
    }

    /// Whether hash routes can be told apart: over HTTP they all are the same document.
    pub fn shows_routes(&self, render: RenderMode) -> bool {
        render != RenderMode::Never && self.browser.is_some()
    }

    /// Call [`Self::check`] first.
    pub async fn scrape(
        &self,
        req: ScrapeRequest,
        discover_links: bool,
        known: Option<Known>,
        slot: Slot,
    ) -> SondeResult<Scraped> {
        let started = Instant::now();
        let ScrapeRequest { url, mut options } = req;
        options.timeout_ms = options.timeout_ms.min(MAX_TIMEOUT_MS);
        options.wait_ms = options.wait_ms.min(MAX_WAIT_MS);
        let budget = Duration::from_millis(options.timeout_ms);

        let (got, rendered) = if options.render == RenderMode::Always {
            (self.render_past_walls(&url, &options, budget).await?, true)
        } else {
            let mut fetch = FetchRequest::new(url.clone());
            fetch.headers = options.headers.clone();
            fetch.profile = options.profile;
            fetch.proxy = options.proxy.clone();
            fetch.timeout_ms = options.timeout_ms;
            if let Some(known) = &known {
                let Validators {
                    etag,
                    last_modified,
                } = &known.validators;
                for (name, value) in [
                    ("If-None-Match", etag),
                    ("If-Modified-Since", last_modified),
                ] {
                    if let Some(value) = value {
                        fetch.headers.push(name, value);
                    }
                }
            }
            let mut got = timeout(
                budget.saturating_add(FETCH_GRACE),
                self.fetcher.fetch(fetch),
            )
            .await
            .map_err(|_| SondeError::timeout("fetch", options.timeout_ms))??;
            if got.status == 304
                && let Some(known) = known
            {
                return Ok(known.again(got.final_url, started));
            }

            // Chromium would be sent to the same login.
            if login::redirected(&url, &got.final_url) {
                login::mark(&mut got.challenge, "url:login");
            }
            let remaining = budget.saturating_sub(started.elapsed());
            let route = is_hash_route(&url)
                && !matches!(
                    got.challenge.kind,
                    ChallengeKind::RateLimited | ChallengeKind::LoginRequired
                );
            let escalate = options.render == RenderMode::Auto
                && (got.challenge.needs_browser() || route)
                && self.browser.is_some()
                && !remaining.is_zero();
            if escalate {
                // The fetcher tried the fallback proxy already, so a wall is still there. Where
                // a browser often passes by itself, it need not pay for the proxy.
                let rendered = if got.status == 429 {
                    // Asks us to slow down, which another address would get around.
                    self.render(&url, &options, remaining, false).await
                } else if got.challenge.is_wall() && !got.challenge.is_for_scripts() {
                    self.render(&url, &options, remaining, true).await
                } else {
                    self.render_past_walls(&url, &options, remaining).await
                };
                match rendered {
                    Ok(page) => (page, true),
                    // The caller paid for a solution and should learn why there is none.
                    Err(e)
                        if options.solve_challenges
                            && matches!(
                                e.code,
                                ErrorCode::NotConfigured
                                    | ErrorCode::CaptchaFailed
                                    | ErrorCode::Timeout
                            ) =>
                    {
                        return Err(e);
                    }
                    // The plain response is another page and does not say so.
                    Err(e) if !got.challenge.is_blocked() => return Err(e),
                    // The plain response still carries its verdict, so nothing is hidden.
                    Err(e) => {
                        tracing::warn!(code = %e.code, "browser escalation failed");
                        (got, false)
                    }
                }
            } else {
                (got, false)
            }
        };

        let retry_after = got
            .headers
            .get("retry-after")
            .and_then(|v| parse_retry_after(v, Utc::now()))
            .map(|pause| pause.min(MAX_RETRY_AFTER));
        // A rendered page is more than the document they stand for.
        let validators = if rendered {
            Validators::default()
        } else {
            Validators::of(&got)
        };
        let status = got.status;
        let mut challenge = got.challenge.clone();
        let body = got.body.clone();
        let final_url = got.final_url.clone();
        let mut wanted = Wanted::new(&options);
        if options.tech {
            let dns = sonde_sources::tech::dns(&final_url, &*self.fetcher).await;
            wanted.tech = Some((got.headers.clone(), dns));
        }
        let (page, links) = self
            .extract(
                url.clone(),
                got,
                options.extract,
                wanted,
                discover_links,
                slot,
            )
            .await?;
        if login::is_form(&url, &page, &body) {
            login::mark(&mut challenge, "body:login-form");
        }

        Ok(Scraped {
            response: ScrapeResponse {
                page,
                status,
                challenge,
                rendered,
                elapsed_ms: millis(started.elapsed()),
            },
            links,
            final_url,
            body,
            retry_after,
            validators,
        })
    }

    /// Render directly, and again through the fallback proxy if the site refuses.
    async fn render_past_walls(
        &self,
        url: &Url,
        options: &ScrapeOptions,
        budget: Duration,
    ) -> SondeResult<FetchResponse> {
        let started = Instant::now();
        let direct = self.render(url, options, budget, false).await?;
        let left = budget.saturating_sub(started.elapsed());
        if !direct.challenge.is_wall()
            || direct.status == 429
            || !self.fallback_proxy
            || options.proxy.is_some()
            || left.is_zero()
        {
            return Ok(direct);
        }
        match self.render(url, options, left, true).await {
            Ok(page) if !page.challenge.is_wall() => Ok(page),
            _ => Ok(direct),
        }
    }

    async fn render(
        &self,
        url: &Url,
        options: &ScrapeOptions,
        budget: Duration,
        via_fallback: bool,
    ) -> SondeResult<FetchResponse> {
        let browser = self
            .browser
            .as_ref()
            .ok_or_else(|| SondeError::new(ErrorCode::NotConfigured, "no browser is configured"))?;
        // Chromium has its own egress proxy; this refuses bad targets before a tab opens.
        if let Some(guard) = &self.egress {
            if options.proxy.is_none() {
                guard.resolve_and_validate(url).await?;
            } else {
                guard.validate_url(url)?;
            }
        }
        let request = RenderRequest {
            url: url.clone(),
            headers: options.headers.clone(),
            profile: options.profile,
            proxy: options.proxy.clone(),
            wait_ms: options.wait_ms,
            timeout_ms: millis(budget),
            solve_challenges: options.solve_challenges,
            via_fallback,
        };
        let mut page = timeout(budget, browser.render(request))
            .await
            .map_err(|_| SondeError::timeout("render", millis(budget)))??;
        page.challenge = self
            .fetcher
            .classify(page.status, &page.headers, &page.body);
        if login::redirected(url, &page.final_url) {
            login::mark(&mut page.challenge, "url:login");
        }
        Ok(page)
    }

    async fn extract(
        &self,
        url: Url,
        got: FetchResponse,
        mut options: ExtractOptions,
        wanted: Wanted,
        discover_links: bool,
        slot: Slot,
    ) -> SondeResult<(ExtractedPage, Vec<PageLink>)> {
        let extractor = self.extractor.clone();
        let content_type = got.content_type().map(str::to_owned);
        // The extractor lists the links of the whole page, whatever content was selected,
        // so one pass serves the caller and the crawl.
        let add_links = discover_links && !options.formats.contains(&ExtractFormat::Links);
        if add_links {
            options.formats.push(ExtractFormat::Links);
        }
        let request = ExtractRequest {
            url,
            final_url: got.final_url,
            body: got.body,
            content_type,
            options,
        };
        tokio::task::spawn_blocking(move || {
            // Extraction goes on when the caller gives up, and so does its claim on a slot.
            let _slot = slot;
            let mut page = extractor.extract(&request)?;
            if !wanted.is_empty() {
                elements::fill(&mut page, &wanted, &*extractor, &request)?;
            }
            let mut links = Vec::new();
            if add_links {
                links = std::mem::take(&mut page.links);
                page.metadata.remove("links_internal");
                page.metadata.remove("links_external");
            } else if discover_links {
                links.clone_from(&page.links);
            }
            Ok((page, links))
        })
        .await
        .map_err(|_| SondeError::new(ErrorCode::ExtractFailed, "extractor crashed"))?
    }
}

impl Known {
    fn again(self, final_url: Url, started: Instant) -> Scraped {
        let mut response = self.response;
        response.elapsed_ms = millis(started.elapsed());
        Scraped {
            response,
            links: self
                .links
                .into_iter()
                .map(|url| PageLink {
                    url,
                    text: String::new(),
                })
                .collect(),
            final_url,
            body: Bytes::new(),
            retry_after: None,
            validators: self.validators,
        }
    }
}

/// Seconds or any of the three HTTP date formats (RFC 9110). The past gives zero.
pub(crate) fn parse_retry_after(value: &str, now: DateTime<Utc>) -> Option<Duration> {
    let value = value.trim();
    if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        // Only overflow can fail here.
        return Some(Duration::from_secs(value.parse().unwrap_or(u64::MAX)));
    }
    let at = DateTime::parse_from_rfc2822(value)
        .map(|date| date.to_utc())
        .ok()
        .or_else(|| {
            ["%A, %d-%b-%y %H:%M:%S GMT", "%a %b %e %H:%M:%S %Y"]
                .iter()
                .find_map(|format| NaiveDateTime::parse_from_str(value, format).ok())
                .map(|date| date.and_utc())
        })?;
    Some((at - now).to_std().unwrap_or_default())
}

pub(crate) fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// Header names that carry credentials.
pub(crate) fn is_credential_header(name: &str) -> bool {
    const HINTS: [&str; 6] = ["auth", "cookie", "token", "key", "secret", "password"];
    let lower = name.to_ascii_lowercase();
    HINTS.iter().any(|h| lower.contains(h))
}

/// Proxy requests leave from the proxy the caller picked.
pub(crate) fn net_options(proxy: Option<ProxyConfig>, timeout_ms: u64) -> ScrapeOptions {
    ScrapeOptions {
        proxy,
        timeout_ms,
        ..ScrapeOptions::default()
    }
}
