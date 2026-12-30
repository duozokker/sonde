//! `wreq`-backed [`Fetcher`].

use crate::{
    budget::Budget,
    challenge,
    dns::{Pin, PinnedResolver},
    error::{proxy_auth_error, transport_error, unreachable_through_proxy},
    headers::{request_headers, response_headers, strip_body_headers, strip_credentials},
    rest::{Resting, Shown},
};
use futures_util::StreamExt;
use sonde_egress::{ERROR_HEADER, LocalEgressProxy, is_public};
use sonde_proto::{
    BrowserProfile, Bytes, ChallengeVerdict, EgressGuard, EgressProxy, EgressTrust, ErrorCode,
    FetchRequest, FetchResponse, Fetcher, HeaderList, HttpMethod, ProxyConfig, ProxyRoute,
    SondeConfig, SondeError, SondeResult, Url, async_trait,
};
use std::{
    collections::HashMap,
    hash::{BuildHasher, Hash, Hasher, RandomState},
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};
use wreq::{
    Client, Method, Proxy, Response,
    cookie::Jar,
    header::{HeaderMap, HeaderValue, LOCATION},
    tls::TlsVersion,
};
use wreq_util::{Emulation, Platform, Profile};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_IDLE_PER_HOST: usize = 128;
/// Maximum cached `(profile, proxy)` clients; keeps ad-hoc per-request proxies bounded.
const MAX_CLIENT_SLOTS: usize = 128;
/// How long a host that refused a direct request is asked through the fallback proxy.
const WALL_MEMORY: Duration = Duration::from_secs(600);
const MAX_WALLED: usize = 4096;
/// How many fallback proxies one request tries. The next request goes on from there.
const MAX_PROXIES: usize = 3;
/// A proxy that says nothing for this long is not waited for again. Whoever gives up sooner,
/// however little time they had, has not seen enough to tell.
const STUCK: Duration = Duration::from_secs(1);
/// Redirect bodies up to this size are read so the connection can be reused.
const REDIRECT_DRAIN_BYTES: usize = 16 * 1024;
const REDIRECT_DRAIN_TIME: Duration = Duration::from_millis(250);

/// Hashable identity of a proxy exit. Never logged.
#[derive(Clone, PartialEq, Eq)]
struct ProxyKey(ProxyConfig);

impl Hash for ProxyKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.scheme.as_str().hash(state);
        self.0.host.hash(state);
        self.0.port.hash(state);
        self.0.username.as_ref().map(|s| s.expose()).hash(state);
        self.0.password.as_ref().map(|s| s.expose()).hash(state);
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct ClientKey {
    profile: BrowserProfile,
    proxy: Option<ProxyKey>,
}

impl ClientKey {
    fn new(profile: BrowserProfile, proxy: Option<&ProxyConfig>) -> Self {
        Self {
            profile,
            proxy: proxy.cloned().map(ProxyKey),
        }
    }
}

/// One pooled client per `(BrowserProfile, proxy exit)`, built lazily.
///
/// Isolating each proxy exit from direct traffic and from other proxies keeps warm
/// HTTP/2 connections alive when one tunnel stalls and has to be renewed.
struct Clients {
    resolver: Option<PinnedResolver>,
    slots: Mutex<HashMap<ClientKey, ClientSlot>>,
}

struct ClientSlot {
    age: u64,
    client: Option<Client>,
    last_used: Instant,
}

impl Clients {
    fn new(resolver: Option<PinnedResolver>) -> Self {
        Self {
            resolver,
            slots: Mutex::default(),
        }
    }

    fn get(
        &self,
        profile: BrowserProfile,
        proxy: Option<&ProxyConfig>,
    ) -> SondeResult<(u64, Client)> {
        let key = ClientKey::new(profile, proxy);
        let now = Instant::now();
        {
            let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(slot) = slots.get_mut(&key)
                && let Some(client) = &slot.client
            {
                slot.last_used = now;
                return Ok((slot.age, client.clone()));
            }
        }
        // Build outside the lock so BoringSSL/client setup never blocks concurrent lookups.
        let built = client(profile, self.resolver.as_ref(), proxy)?;
        let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        if slots.len() >= MAX_CLIENT_SLOTS
            && !slots.contains_key(&key)
            && let Some(oldest) = slots
                .iter()
                .filter(|(k, _)| k.proxy.is_some())
                .min_by_key(|(_, v)| v.last_used)
                .map(|(k, _)| k.clone())
        {
            slots.remove(&oldest);
        }
        let slot = slots.entry(key).or_insert(ClientSlot {
            age: 0,
            client: None,
            last_used: now,
        });
        slot.last_used = now;
        if let Some(existing) = &slot.client {
            return Ok((slot.age, existing.clone()));
        }
        let client = slot.client.insert(built).clone();
        Ok((slot.age, client))
    }

    /// Start over with new connections for this `(profile, proxy)` only, unless already renewed.
    fn renew(&self, profile: BrowserProfile, proxy: Option<&ProxyConfig>, age: u64) {
        let key = ClientKey::new(profile, proxy);
        let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(slot) = slots.get_mut(&key)
            && slot.age == age
        {
            slot.age = age + 1;
            slot.client = None;
        }
    }
}

fn client(
    profile: BrowserProfile,
    resolver: Option<&PinnedResolver>,
    proxy: Option<&ProxyConfig>,
) -> SondeResult<Client> {
    let mut builder = Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .pool_max_idle_per_host(MAX_IDLE_PER_HOST);
    builder = match proxy {
        Some(proxy) => {
            // The error text would contain the proxy URL.
            let proxy = Proxy::all(proxy.expose_url())
                .map_err(|_| SondeError::invalid("invalid proxy address"))?;
            builder.proxy(proxy)
        }
        // Ignore HTTP_PROXY and friends: proxies come from SondeConfig only.
        None => builder.no_proxy(),
    };
    if let Some(resolver) = resolver {
        builder = builder.dns_resolver(resolver.clone());
    }
    let emulated = match profile {
        BrowserProfile::Chrome149 => Some(Profile::Chrome149),
        BrowserProfile::Firefox151 => Some(Profile::Firefox151),
        BrowserProfile::Safari26 => Some(Profile::Safari26),
        BrowserProfile::Raw => None,
    };
    let builder = match emulated {
        Some(profile) => {
            // Chromium takes over on pages that need it and cannot hide its system.
            let platform = match std::env::consts::OS {
                _ if matches!(profile, Profile::Safari26) => Platform::MacOS,
                "macos" => Platform::MacOS,
                "windows" => Platform::Windows,
                _ => Platform::Linux,
            };
            builder.emulation(
                Emulation::builder()
                    .profile(profile)
                    .platform(platform)
                    .build(),
            )
        }
        None => {
            let mut headers = HeaderMap::new();
            headers.insert("accept", HeaderValue::from_static("*/*"));
            builder
                .default_headers(headers)
                .user_agent(concat!("sonde/", env!("CARGO_PKG_VERSION")))
                .tls_min_version(TlsVersion::TLS_1_2)
        }
    };
    builder
        .build()
        .map_err(|_| SondeError::internal("could not initialise the HTTP client"))
}

/// Client for operator-configured APIs, without the SSRF guard.
pub(crate) fn operator_client() -> SondeResult<Client> {
    client(BrowserProfile::Raw, None, None)
}

/// Pooled, browser-fingerprinted HTTP client behind the SSRF guard.
///
/// Guarded and operator-trusted traffic use separate connection pools, so an
/// untrusted URL can never ride on a connection opened to an internal service.
///
/// Captchas are recognised but not solved here: a token has to be submitted by the page
/// that asked for it, which needs a browser. The verdict carries the `site_key` and
/// `action` a `CaptchaSolver` wants.
pub struct WreqFetcher {
    guard: Arc<dyn EgressGuard>,
    default_proxy: Option<ProxyConfig>,
    fallback_proxies: Vec<ProxyConfig>,
    budget: Budget,
    walled: Mutex<HashMap<String, Wall>>,
    resting: Resting,
    shown: Shown,
    spread: RandomState,
    redirect_cookies: bool,
    resolver: PinnedResolver,
    guarded: Clients,
    operator: Clients,
    /// Our own way to proxies on internal addresses, see [`Self::checked_route`].
    checked: tokio::sync::Mutex<Vec<CheckedRoute>>,
}

/// What is known about the way to a host.
#[derive(Clone)]
struct Wall {
    /// When it turned a direct request away.
    since: Option<Instant>,
    /// The fallback proxy to ask it through.
    proxy: usize,
    /// Those it did not let in, the latest last.
    refused: Vec<(usize, Instant)>,
}

/// Waits for a proxy to answer with response headers. Whoever gives up while silent for at
/// least `STUCK` leaves it behind for the next request too. The clock runs only during an
/// active `send` attempt, never during DNS/route setup or after response headers arrive.
struct Waiting<'a> {
    fetcher: &'a WreqFetcher,
    host: &'a str,
    proxy: usize,
    sent: Option<Instant>,
}

impl Waiting<'_> {
    fn start(&mut self) {
        self.sent = Some(Instant::now());
    }

    fn stop(&mut self) {
        self.sent = None;
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        if self.sent.is_some_and(|since| since.elapsed() >= STUCK) {
            self.fetcher.after(self.host, self.proxy);
        }
    }
}

struct CheckedRoute {
    to: ProxyConfig,
    through: ProxyConfig,
    /// Closes the port when dropped.
    _egress: LocalEgressProxy,
}

impl WreqFetcher {
    /// `default_proxy` serves requests without their own.
    pub fn new(
        guard: Arc<dyn EgressGuard>,
        default_proxy: Option<ProxyConfig>,
    ) -> SondeResult<Self> {
        let resolver = PinnedResolver::default();
        Ok(Self {
            guarded: Clients::new(Some(resolver.clone())),
            operator: Clients::new(None),
            guard,
            default_proxy,
            fallback_proxies: Vec::new(),
            budget: Budget::default(),
            walled: Mutex::default(),
            resting: Resting::default(),
            shown: Shown::default(),
            spread: RandomState::new(),
            redirect_cookies: false,
            resolver,
            checked: tokio::sync::Mutex::default(),
        })
    }

    pub fn from_config(config: &SondeConfig, guard: Arc<dyn EgressGuard>) -> SondeResult<Self> {
        let new = Self::new(guard, config.default_proxy.clone())?;
        Ok(new
            .with_fallback_proxies(config.fallback_proxies.clone())
            .with_fallback_budget(config.fallback_proxy_max_mb))
    }

    /// Do without the fallback proxies for the rest of the day (UTC) after so many megabytes.
    /// 0 is unlimited.
    #[must_use]
    pub fn with_fallback_budget(mut self, mb: u64) -> Self {
        self.budget = Budget::of_mb(mb);
        self
    }

    /// Repeat a `GET` through one of `proxies` when the site turned the direct request away,
    /// and go there first for ten minutes. Without effect next to a default proxy.
    #[must_use]
    pub fn with_fallback_proxies(mut self, proxies: impl IntoIterator<Item = ProxyConfig>) -> Self {
        self.fallback_proxies = proxies.into_iter().collect();
        self
    }

    /// Carry cookies set by one redirect hop to the next. Each fetch gets its own jar,
    /// which is discarded afterwards. Off by default. An explicit `Cookie` header wins.
    #[must_use]
    pub fn with_redirect_cookies(mut self, enabled: bool) -> Self {
        self.redirect_cookies = enabled;
        self
    }

    async fn fetch_any_way(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
        let default = self.default_proxy.as_ref();
        let eligible = req.proxy.is_none()
            && default.is_none()
            && req.trust == EgressTrust::Untrusted
            && !req.by_key
            && (req.only_asks
                || req.via_fallback
                || matches!(req.method, HttpMethod::Get | HttpMethod::Head));
        if self.fallback_proxies.is_empty() || !eligible || self.budget.is_spent() {
            return self.run(req, default, None).await;
        }
        let host = req.url.host_str().unwrap_or_default();
        let known = self.wall(host);
        if req.via_fallback || known.since.is_some_and(|t| t.elapsed() < WALL_MEMORY) {
            return match self.run_fallbacks(&req, known.proxy).await {
                Err(e)
                    if e.code != ErrorCode::RateLimited
                        && self.budget.is_spent()
                        && harmless(&req) =>
                {
                    self.run(req, None, None).await
                }
                other => other,
            };
        }
        let direct = self.run(req.clone(), None, None).await?;
        // Others may have used up the rest in the meantime.
        if !refused(&direct) || self.budget.is_spent() {
            return Ok(direct);
        }
        match self.run_fallbacks(&req, known.proxy).await {
            Ok(mut got) if !refused(&got) => {
                // A site that has enough of us did not show that it lets the proxy in.
                if got.status != 429 {
                    self.update(host, |wall| wall.since = Some(Instant::now()));
                }
                got.elapsed_ms += direct.elapsed_ms;
                Ok(got)
            }
            Ok(_) => Ok(direct),
            Err(e) if e.code == ErrorCode::RateLimited => Err(e),
            Err(e) => {
                tracing::warn!(code = %e.code, "no fallback proxy helped");
                Ok(direct)
            }
        }
    }

    /// Through the proxy that worked last, then through the others until one is let in.
    async fn run_fallbacks(&self, req: &FetchRequest, first: usize) -> SondeResult<FetchResponse> {
        let all = &self.fallback_proxies;
        // A form must not be sent twice.
        let tries = if harmless(req) { MAX_PROXIES } else { 1 };
        let host = req.url.host_str().unwrap_or_default();
        let mut proxy = first;
        let mut tried = Vec::with_capacity(tries.min(all.len()));
        let mut answer = Err(SondeError::internal("no fallback proxy"));
        for _ in 0..tries.min(all.len()) {
            tried.push(proxy);
            let mut waiting = Waiting {
                fetcher: self,
                host,
                proxy,
                sent: None,
            };
            let got = self
                .run(req.clone(), all.get(proxy), Some(&mut waiting))
                .await;
            waiting.stop();
            let slow_down = |e: &SondeError| e.code == ErrorCode::RateLimited;
            if got.as_ref().map_or_else(slow_down, |got| !refused(got)) {
                return got;
            }
            // A refusal says more than a proxy that is down.
            if got.is_ok() || answer.is_err() {
                answer = got;
            }
            if self.budget.is_spent() {
                break;
            }
            let next = self.after(host, proxy);
            let Some(untried) = (0..all.len())
                .map(|step| (next + step) % all.len())
                .find(|p| !tried.contains(p))
            else {
                break;
            };
            proxy = untried;
        }
        answer
    }

    /// Every host starts at a proxy of its own, and at another one after a restart: those that
    /// come first in the list would be worn out while the rest is never used.
    fn unknown(&self, host: &str) -> Wall {
        let all = self.fallback_proxies.len().max(1);
        Wall {
            since: None,
            proxy: self.spread.hash_one(host) as usize % all,
            refused: Vec::new(),
        }
    }

    /// The next proxy for a host that did not let this one in. Those it refused lately come
    /// last.
    fn after(&self, host: &str, refused: usize) -> usize {
        let all = self.fallback_proxies.len();
        self.update(host, |wall| {
            let old = |(p, t): &(usize, Instant)| *p != refused && t.elapsed() < WALL_MEMORY;
            wall.refused.retain(old);
            wall.refused.push((refused, Instant::now()));
            let mut others = (1..all).map(|step| (refused + step) % all);
            let free = others.find(|p| wall.refused.iter().all(|(r, _)| r != p));
            // Somebody else may have found one that works in the meantime.
            if wall.proxy == refused {
                wall.proxy = free.unwrap_or(wall.refused[0].0);
            }
        });
        self.wall(host).proxy
    }

    /// Whether the site turned away direct requests lately, so that others are asked for it.
    fn goes_by_proxy(&self, url: &Url) -> bool {
        let since = self.wall(url.host_str().unwrap_or_default()).since;
        since.is_some_and(|t| t.elapsed() < WALL_MEMORY)
    }

    fn wall(&self, host: &str) -> Wall {
        let walled = self.walled.lock().unwrap_or_else(PoisonError::into_inner);
        walled
            .get(host)
            .cloned()
            .unwrap_or_else(|| self.unknown(host))
    }

    fn update(&self, host: &str, change: impl FnOnce(&mut Wall)) {
        let mut walled = self.walled.lock().unwrap_or_else(PoisonError::into_inner);
        if walled.len() >= MAX_WALLED {
            walled.retain(|_, w| w.since.is_some_and(|t| t.elapsed() < WALL_MEMORY));
        }
        if walled.len() < MAX_WALLED {
            let wall = walled.entry(host.to_owned());
            change(wall.or_insert_with(|| self.unknown(host)));
        }
    }

    /// `standard` is the operator's proxy for requests without their own.
    async fn run(
        &self,
        req: FetchRequest,
        standard: Option<&ProxyConfig>,
        mut waiting: Option<&mut Waiting<'_>>,
    ) -> SondeResult<FetchResponse> {
        let started = Instant::now();
        let mut headers = request_headers(&req.headers)?;
        let mut method = method(req.method);
        let mut body = req.body.as_ref().map(|b| b.expose().to_owned());
        let mut url = req.url.clone();
        let mut redirects = Vec::new();
        let jar = self.redirect_cookies.then(|| Arc::new(Jar::default()));
        let mut proxy_pin = None;
        // Without a default proxy, `standard` is a fallback proxy.
        let paid = standard.is_some() && self.default_proxy.is_none();
        let count = |bytes: usize| {
            if paid {
                self.budget.add(bytes);
            }
        };

        let (response, shared) = loop {
            require_http(&url)?;
            let host = url.host_str().unwrap_or_default().to_owned();
            // Trust covers the configured origin only, not wherever it redirects.
            let trusted = req.trust == EgressTrust::Operator && url.origin() == req.url.origin();
            let keyed = req.by_key && url.origin() == req.url.origin();
            // Who brings a proxy or a key is counted by the site on their own.
            let shared = req.proxy.is_none() && !trusted && !keyed;
            let _target_pin = if trusted {
                None
            } else {
                let approved = self.guard.resolve_and_validate(&url).await?;
                Some(self.resolver.pin(&host, approved.addrs))
            };

            let proxy = match &req.proxy {
                Some(proxy) => Some((proxy, req.trust)),
                // A remote proxy cannot reach a SearXNG on this machine.
                None if trusted && is_local(&url) => None,
                None => standard.map(|proxy| (proxy, EgressTrust::Operator)),
            };
            if let (None, Some((proxy, chosen_by))) = (&proxy_pin, proxy) {
                proxy_pin = Some(self.approve_proxy(proxy, chosen_by).await?);
            }

            let checked = match (proxy, &proxy_pin) {
                (Some((proxy, EgressTrust::Operator)), Some((_, true))) if !trusted => {
                    Some(self.checked_route(proxy).await?)
                }
                _ => None,
            };

            let clients = if trusted {
                &self.operator
            } else {
                &self.guarded
            };
            let effective_proxy = checked.as_ref().or(proxy.map(|(proxy, _)| proxy));
            let (age, client) = clients.get(req.profile, effective_proxy)?;
            if shared {
                self.resting.check(&url)?;
            }
            if paid && self.budget.is_spent() {
                return Err(budget_spent());
            }
            let sent = headers.iter().map(|(k, v)| k.as_str().len() + v.len());
            count(url.as_str().len() + sent.sum::<usize>() + body.as_ref().map_or(0, |b| b.len()));
            if let Some(waiting) = waiting.as_deref_mut() {
                waiting.start();
            }
            let mut guard = RenewOnDrop {
                clients,
                profile: req.profile,
                proxy: effective_proxy,
                age,
                since: Instant::now(),
                after: STUCK,
                armed: effective_proxy.is_some(),
            };
            let attempt = send(
                &client,
                &url,
                &method,
                &headers,
                body.as_deref(),
                effective_proxy.is_some(),
                jar.as_ref(),
            )
            .await;
            guard.armed = false;
            if let Some(waiting) = waiting.as_deref_mut() {
                waiting.stop();
            }
            let response = attempt?;
            if checked.is_some() && response.headers().contains_key(ERROR_HEADER) {
                return Err(unreachable_through_proxy(&host));
            }

            let got = response.headers().iter();
            count(got.map(|(k, v)| k.as_str().len() + v.len()).sum());
            let status = response.status().as_u16();
            let next = if redirects.len() < usize::from(req.max_redirects) {
                redirect_target(status, response.headers(), &url)
            } else {
                None
            };
            let Some(next) = next else {
                break (response, shared);
            };
            drain(response, count).await;

            if rewrites_to_get(status, &method) {
                method = Method::GET;
                body = None;
                strip_body_headers(&mut headers);
            }
            if !keeps_credentials(&url, &next) {
                strip_credentials(&mut headers);
            }
            redirects.push(without_userinfo(url));
            url = next;
        };

        let status = response.status().as_u16();
        let headers = response_headers(response.headers());
        if status == 429 && shared {
            self.resting.add(&url, &headers);
        }
        let has_body = method != Method::HEAD && !matches!(status, 204 | 304);
        let (body, truncated) = if status == 429 {
            // An answer already, and its page says nothing more.
            (Bytes::new(), has_body)
        } else if has_body {
            let host = url.host_str().unwrap_or_default();
            read_body(response, req.max_bytes, host, count).await?
        } else {
            (Bytes::new(), false)
        };
        let challenge = challenge::classify_unrendered(status, &headers, &body);
        let elapsed_ms = millis(started.elapsed());
        tracing::debug!(
            host = url.host_str(),
            status,
            redirects = redirects.len(),
            bytes = body.len(),
            truncated,
            challenge = ?challenge.kind,
            elapsed_ms,
            "fetched"
        );
        Ok(FetchResponse {
            final_url: without_userinfo(url),
            status,
            headers,
            body,
            truncated,
            redirects,
            challenge,
            elapsed_ms,
        })
    }

    /// A proxy inside our own network that looks a hostname up again could be led to an
    /// internal address. The egress proxy hands it the address the guard has approved.
    async fn checked_route(&self, to: &ProxyConfig) -> SondeResult<ProxyConfig> {
        let mut routes = self.checked.lock().await;
        if let Some(route) = routes.iter().find(|r| r.to == *to) {
            return Ok(route.through.clone());
        }
        let egress = LocalEgressProxy::new(self.guard.clone()).with_trusted_proxies([to.clone()]);
        let opened = egress.open(ProxyRoute::Upstream(to.clone())).await?;
        let through = ProxyConfig::parse(&format!("http://{}", opened.addr))?;
        routes.push(CheckedRoute {
            to: to.clone(),
            through: through.clone(),
            _egress: egress,
        });
        Ok(through)
    }

    /// Make a proxy's hostname resolvable. Only operators may name an internal one, which
    /// the flag reports.
    async fn approve_proxy(
        &self,
        proxy: &ProxyConfig,
        trust: EgressTrust,
    ) -> SondeResult<(Pin, bool)> {
        let addrs: Vec<SocketAddr> = match trust {
            EgressTrust::Untrusted => self.guard.validate_proxy(proxy).await?.addrs,
            EgressTrust::Operator => {
                let host = proxy.host.trim_matches(['[', ']']);
                tokio::net::lookup_host((host, proxy.port))
                    .await
                    .map_err(|_| {
                        SondeError::new(ErrorCode::ProxyFailed, "could not resolve the proxy host")
                            .with_fix("Check the proxy hostname.")
                    })?
                    .collect()
            }
        };
        let internal = !addrs.iter().all(|addr| is_public(addr.ip()));
        Ok((self.resolver.pin(&proxy.host, addrs), internal))
    }
}

#[async_trait]
impl Fetcher for WreqFetcher {
    async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
        let ms = req.timeout_ms;
        tokio::time::timeout(Duration::from_millis(ms), self.fetch_any_way(req))
            .await
            .unwrap_or_else(|_| {
                // `Waiting` inside `run_fallbacks` leaves a silent proxy, and `RenewOnDrop`
                // inside `run` drops only that proxy exit's client.
                Err(SondeError::timeout("fetch", ms).with_fix("Raise timeout_ms, or retry later."))
            })
    }

    fn classify(&self, status: u16, headers: &HeaderList, body: &[u8]) -> ChallengeVerdict {
        challenge::classify(status, headers, body)
    }
    fn has_fallback_proxy(&self) -> bool {
        self.default_proxy.is_none() && !self.fallback_proxies.is_empty() && !self.budget.is_spent()
    }
    fn may_ask(&self, url: &Url) -> SondeResult<()> {
        self.resting.check(url)
    }
    fn rest(&self, url: &Url, headers: &HeaderList) {
        self.resting.add(url, headers);
    }
    fn shown(&self, url: &Url) {
        if !self.goes_by_proxy(url) {
            self.shown.add(url, Instant::now());
        }
    }
    fn login(&self, url: &Url, pause: Duration) -> SondeResult<()> {
        if self.goes_by_proxy(url) || !self.shown.within_an_hour(url, Instant::now()) {
            return Ok(());
        }
        self.resting.hold(url, pause);
        self.shown.add(url, Instant::now() + pause);
        Err(SondeError::slow_down(pause))
    }
}

/// Drops only this proxy exit's client if a request is cancelled after waiting on a dead tunnel.
/// Short cancellations (such as racing two requests) and healthy proxy exits stay warm.
struct RenewOnDrop<'a> {
    clients: &'a Clients,
    profile: BrowserProfile,
    proxy: Option<&'a ProxyConfig>,
    age: u64,
    since: Instant,
    after: Duration,
    armed: bool,
}

impl Drop for RenewOnDrop<'_> {
    fn drop(&mut self) {
        if self.armed && self.since.elapsed() >= self.after {
            self.clients.renew(self.profile, self.proxy, self.age);
        }
    }
}

/// Hosting companies refuse addresses they dislike without a word about it. A `429` is meant
/// for us and not for the address: asking on from another one would only get around it.
fn refused(answer: &FetchResponse) -> bool {
    answer.status != 429 && (answer.challenge.is_wall() || matches!(answer.status, 403 | 503))
}

async fn send(
    client: &Client,
    url: &Url,
    method: &Method,
    headers: &HeaderMap,
    body: Option<&str>,
    proxied: bool,
    jar: Option<&Arc<Jar>>,
) -> SondeResult<Response> {
    let host = url.host_str().unwrap_or_default();
    let mut target = url.clone();
    target.set_fragment(None);
    let mut request = client
        .request(method.clone(), target.as_str())
        .headers(headers.clone());
    if let Some(body) = body {
        request = request.body(body.to_owned());
    }
    if let Some(jar) = jar {
        request = request.cookie_provider(Arc::clone(jar));
    }
    let request = request
        .build()
        .map_err(|e| transport_error(&e, host, proxied))?;
    // The guard judged `url`. Refuse to connect if the client parsed another host.
    if request.uri().host() != Some(host) {
        return Err(SondeError::invalid("the URL host is ambiguous"));
    }
    let response = client
        .execute(request)
        .await
        .map_err(|e| transport_error(&e, host, proxied))?;
    // Plain HTTP is forwarded, not tunnelled, so the proxy itself answers.
    if proxied && response.status().as_u16() == 407 {
        return Err(proxy_auth_error());
    }
    Ok(response)
}

/// Read at most `max` decompressed bytes. The flag tells whether more followed.
pub(crate) async fn read_body(
    response: Response,
    max: usize,
    host: &str,
    count: impl Fn(usize),
) -> SondeResult<(Bytes, bool)> {
    let expected = response.content_length().unwrap_or(0);
    let capacity = usize::try_from(expected)
        .unwrap_or(max)
        .min(max)
        .min(1 << 20);
    let mut body = Vec::with_capacity(capacity);
    let mut stream = std::pin::pin!(response.bytes_stream());
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| transport_error(&e, host, false))?;
        count(chunk.len());
        let room = max - body.len();
        if chunk.len() > room {
            body.extend_from_slice(&chunk[..room]);
            return Ok((body.into(), true));
        }
        body.extend_from_slice(&chunk);
    }
    Ok((body.into(), false))
}

async fn drain(response: Response, count: impl Fn(usize)) {
    let small = response
        .content_length()
        .is_some_and(|n| n <= REDIRECT_DRAIN_BYTES as u64);
    if small {
        let read = read_body(response, REDIRECT_DRAIN_BYTES, "", count);
        let _ = tokio::time::timeout(REDIRECT_DRAIN_TIME, read).await;
    }
}

fn harmless(req: &FetchRequest) -> bool {
    req.only_asks || matches!(req.method, HttpMethod::Get | HttpMethod::Head)
}

fn budget_spent() -> SondeError {
    SondeError::new(
        ErrorCode::ProxyFailed,
        "daily fallback proxy budget is spent",
    )
}

fn method(method: HttpMethod) -> Method {
    match method {
        HttpMethod::Get => Method::GET,
        HttpMethod::Head => Method::HEAD,
        HttpMethod::Post => Method::POST,
        HttpMethod::Put => Method::PUT,
        HttpMethod::Patch => Method::PATCH,
        HttpMethod::Delete => Method::DELETE,
    }
}

fn require_http(url: &Url) -> SondeResult<()> {
    if matches!(url.scheme(), "http" | "https") {
        return Ok(());
    }
    Err(SondeError::new(
        ErrorCode::EgressBlocked,
        "only http and https can be fetched",
    )
    .with_fix("Pass an http:// or https:// URL."))
}

/// Where a redirect leads. `None` means the response is final.
fn redirect_target(status: u16, headers: &HeaderMap, base: &Url) -> Option<Url> {
    if !matches!(status, 301 | 302 | 303 | 307 | 308) {
        return None;
    }
    let location = String::from_utf8_lossy(headers.get(LOCATION)?.as_bytes());
    let mut next = base.join(&location).ok()?;
    if next.fragment().is_none() {
        next.set_fragment(base.fragment());
    }
    Some(next)
}

/// Fetch standard: 303 drops the body, 301 and 302 do so for POST.
fn rewrites_to_get(status: u16, method: &Method) -> bool {
    match status {
        303 => !matches!(*method, Method::GET | Method::HEAD),
        301 | 302 => *method == Method::POST,
        _ => false,
    }
}

/// Same origin, or the same host upgraded from http to https on default ports.
fn keeps_credentials(from: &Url, to: &Url) -> bool {
    from.origin() == to.origin()
        || (from.host() == to.host()
            && (from.scheme(), from.port()) == ("http", None)
            && (to.scheme(), to.port()) == ("https", None))
}

/// Loopback, private address or a name only this network knows, such as `searxng` or
/// `host.docker.internal` in Docker.
fn is_local(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(name)) => {
            !name.contains('.') || name.ends_with(".localhost") || name.ends_with(".internal")
        }
        Some(url::Host::Ipv4(ip)) => is_private(ip.into()),
        Some(url::Host::Ipv6(ip)) => is_private(ip.into()),
        None => false,
    }
}

fn is_private(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => ip.is_loopback() || ip.is_private() || ip.is_link_local(),
        IpAddr::V6(ip) => ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local(),
    }
}

/// Reported URLs reach agents and logs, so credentials are cut out.
pub(crate) fn without_userinfo(mut url: Url) -> Url {
    // Both only fail for URLs without a host, which cannot hold credentials.
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url
}

pub(crate) fn millis(elapsed: Duration) -> u64 {
    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn redirect_targets_resolve_like_a_browser() {
        let base = url("https://a.test/x/y?q#frag");
        let target = |status, location: &'static str| {
            let mut headers = HeaderMap::new();
            headers.insert(LOCATION, HeaderValue::from_static(location));
            redirect_target(status, &headers, &base).map(String::from)
        };
        assert_eq!(target(302, "../z").unwrap(), "https://a.test/z#frag");
        assert_eq!(target(308, "//b.test/#new").unwrap(), "https://b.test/#new");
        assert_eq!(target(200, "/z"), None);
        assert_eq!(target(304, "/z"), None);
        assert_eq!(target(302, "http://[bad"), None);
        assert_eq!(redirect_target(302, &HeaderMap::new(), &base), None);
    }

    #[test]
    fn what_a_proxy_was_shown_says_nothing_about_this_address() {
        let guard = sonde_egress::DefaultEgressGuard::from(&SondeConfig::default());
        let fetcher = WreqFetcher::new(Arc::new(guard), None).unwrap();
        let site = url("https://a.test/");
        fetcher.update("a.test", |wall| wall.since = Some(Instant::now()));
        Fetcher::shown(&fetcher, &site);
        fetcher.update("a.test", |wall| wall.since = None);
        assert_eq!(fetcher.login(&site, STUCK), Ok(()));
    }

    #[test]
    fn a_login_right_after_the_pause_means_another_pause() {
        let guard = sonde_egress::DefaultEgressGuard::from(&SondeConfig::default());
        let fetcher = WreqFetcher::new(Arc::new(guard), None).unwrap();
        let site = url("https://a.test/");
        let pause = Duration::from_secs(5_400);
        Fetcher::shown(&fetcher, &site);
        assert!(fetcher.login(&site, pause).is_err());
        let ended = Instant::now() + pause;
        assert!(fetcher.shown.within_an_hour(&site, ended + STUCK));
    }

    #[test]
    fn clients_are_renewed_once_per_dead_connection_and_isolated_by_proxy() {
        let clients = Clients::new(None);
        let raw = BrowserProfile::Raw;
        let p1 = ProxyConfig::parse("http://127.0.0.1:8081").unwrap();
        let p2 = ProxyConfig::parse("http://127.0.0.1:8082").unwrap();
        let is_warm = |proxy: Option<&ProxyConfig>| {
            let key = ClientKey::new(raw, proxy);
            clients
                .slots
                .lock()
                .unwrap()
                .get(&key)
                .is_some_and(|slot| slot.client.is_some())
        };
        let (age_direct, _) = clients.get(raw, None).unwrap();
        let (age_p1, _) = clients.get(raw, Some(&p1)).unwrap();
        let (age_p2, _) = clients.get(raw, Some(&p2)).unwrap();
        assert!(is_warm(None) && is_warm(Some(&p1)) && is_warm(Some(&p2)));

        // Renewing proxy 1 leaves direct and proxy 2 warm.
        clients.renew(raw, Some(&p1), age_p1);
        assert!(is_warm(None));
        assert!(is_warm(Some(&p2)));
        assert!(!is_warm(Some(&p1)));
        assert_eq!(clients.get(raw, None).unwrap().0, age_direct);
        assert_eq!(clients.get(raw, Some(&p2)).unwrap().0, age_p2);
        assert_eq!(clients.get(raw, Some(&p1)).unwrap().0, age_p1 + 1);

        // Two requests that waited on the same dead direct client renew it only once.
        clients.renew(raw, None, age_direct);
        assert!(!is_warm(None));
        let (new_age, _) = clients.get(raw, None).unwrap();
        assert_eq!(new_age, age_direct + 1);
        assert!(is_warm(None));
        clients.renew(raw, None, age_direct);
        assert!(is_warm(None));
        assert_eq!(clients.get(raw, None).unwrap().0, new_age);
    }

    #[test]
    fn method_rewrites_follow_the_fetch_standard() {
        assert!(rewrites_to_get(302, &Method::POST));
        assert!(rewrites_to_get(303, &Method::PUT));
        assert!(!rewrites_to_get(302, &Method::PUT));
        assert!(!rewrites_to_get(303, &Method::HEAD));
        assert!(!rewrites_to_get(307, &Method::POST));
    }

    #[test]
    fn credentials_survive_only_safe_hops() {
        let keeps = |a, b| keeps_credentials(&url(a), &url(b));
        assert!(keeps("https://a.test/1", "https://a.test/2"));
        assert!(keeps("http://a.test/", "https://a.test/"));
        assert!(!keeps("https://a.test/", "http://a.test/"));
        assert!(!keeps("https://a.test/", "https://b.a.test/"));
        assert!(!keeps("http://a.test:8080/", "https://a.test/"));
    }

    #[test]
    fn local_hosts_are_recognised() {
        for local in [
            "http://localhost:8080",
            "http://searxng:8080",
            "http://host.docker.internal:8080",
            "http://127.0.0.1",
            "http://10.1.2.3",
            "http://[::1]:9",
            "http://[fd00::1]",
        ] {
            assert!(is_local(&url(local)), "{local}");
        }
        for remote in ["https://example.com", "http://8.8.8.8", "http://[2606::1]"] {
            assert!(!is_local(&url(remote)), "{remote}");
        }
    }

    #[test]
    fn userinfo_is_removed() {
        let clean = without_userinfo(url("https://me:pw@a.test/x"));
        assert_eq!(clean.as_str(), "https://a.test/x");
    }
}
