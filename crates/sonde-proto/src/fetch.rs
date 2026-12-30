//! HTTP fetching, bot-wall detection and captcha solving.

use crate::{ProxyConfig, REDACTED, Sensitive, SondeError, SondeResult};
use async_trait::async_trait;
use bytes::Bytes;
use serde::{Deserialize, Deserializer, Serialize};
use std::{collections::BTreeMap, fmt, time::Duration};
use url::Url;

/// Ordered, repeatable headers. Lookups ignore case. JSON accepts an object or a
/// list of pairs and emits pairs. `Debug` hides credential headers.
#[derive(Clone, Default, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct HeaderList(pub Vec<(String, String)>);

impl HeaderList {
    pub fn get(&self, name: &str) -> Option<&str> {
        self.get_all(name).next()
    }
    pub fn get_all<'a>(&'a self, name: &str) -> impl Iterator<Item = &'a str> {
        self.0
            .iter()
            .filter(move |(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
    pub fn push(&mut self, name: impl Into<String>, value: impl Into<String>) {
        self.0.push((name.into(), value.into()));
    }
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}
impl<K: Into<String>, V: Into<String>> FromIterator<(K, V)> for HeaderList {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(iter: I) -> Self {
        Self(
            iter.into_iter()
                .map(|(k, v)| (k.into(), v.into()))
                .collect(),
        )
    }
}
impl fmt::Debug for HeaderList {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const HINTS: [&str; 6] = ["auth", "cookie", "token", "key", "secret", "password"];
        f.debug_map()
            .entries(self.iter().map(|(k, v)| {
                let lower = k.to_ascii_lowercase();
                (
                    k,
                    if HINTS.iter().any(|h| lower.contains(h)) {
                        REDACTED
                    } else {
                        v
                    },
                )
            }))
            .finish()
    }
}
impl<'de> Deserialize<'de> for HeaderList {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(
            untagged,
            expecting = "expected a header object or a list of [name, value] pairs"
        )]
        enum Raw {
            Pairs(Vec<(String, String)>),
            Map(BTreeMap<String, String>),
        }
        Ok(match Raw::deserialize(d)? {
            Raw::Pairs(p) => Self(p),
            Raw::Map(m) => m.into_iter().collect(),
        })
    }
}

/// TLS + HTTP/2 fingerprint to present.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserProfile {
    #[default]
    Chrome149,
    Firefox151,
    Safari26,
    /// No impersonation; use for JSON APIs.
    Raw,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum HttpMethod {
    #[default]
    Get,
    Head,
    Post,
    Put,
    Patch,
    Delete,
}

impl HttpMethod {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Head => "HEAD",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
        }
    }
}

/// Who chose the destination.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum EgressTrust {
    /// Users, agents or pages chose it: the SSRF guard applies.
    #[default]
    Untrusted,
    /// The operator configured this exact origin (e.g. a SearXNG on localhost), so
    /// private addresses are fine. A redirect to another origin is `Untrusted` again.
    Operator,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FetchRequest {
    pub url: Url,
    #[serde(default)]
    pub method: HttpMethod,
    /// Override the profile's own headers by name.
    #[serde(default)]
    pub headers: HeaderList,
    #[serde(default)]
    pub body: Option<Sensitive>,
    #[serde(default)]
    pub profile: BrowserProfile,
    /// Falls back to `SondeConfig::default_proxy`, or to `fallback_proxies` once blocked.
    #[serde(default)]
    pub proxy: Option<ProxyConfig>,
    /// Whole request, redirects and solving included.
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    /// Decompressed bytes kept; the rest is dropped and `truncated` set.
    #[serde(default = "default_max_bytes")]
    pub max_bytes: usize,
    /// 0 disables following.
    #[serde(default = "default_max_redirects")]
    pub max_redirects: u8,
    /// A `POST` that only asks, as many APIs want it. Like a `GET`, it may be sent again
    /// through `fallback_proxies`; a form never is.
    #[serde(skip)]
    pub only_asks: bool,
    /// Go through `SondeConfig::fallback_proxies` at once, for sites that refuse in a way
    /// nobody can recognise in general. Without one, or with a proxy of its own, the
    /// request goes its normal way.
    #[serde(skip)]
    pub via_fallback: bool,
    /// Carries the operator's own key, by which the API counts: neither shares the pause after
    /// a `429` nor goes through `fallback_proxies`. Ends with a redirect to another origin.
    #[serde(skip)]
    pub by_key: bool,
    /// Never through `fallback_proxies`: the site refuses what is asked for, not who asks.
    #[serde(skip)]
    pub no_fallback: bool,
    /// Not settable through JSON.
    #[serde(skip)]
    pub trust: EgressTrust,
}

pub(crate) fn default_timeout_ms() -> u64 {
    30_000
}
fn default_max_bytes() -> usize {
    16 * 1024 * 1024
}
fn default_max_redirects() -> u8 {
    10
}

impl FetchRequest {
    pub fn new(url: Url) -> Self {
        Self {
            url,
            method: HttpMethod::default(),
            headers: HeaderList::default(),
            body: None,
            profile: BrowserProfile::default(),
            proxy: None,
            timeout_ms: default_timeout_ms(),
            max_bytes: default_max_bytes(),
            max_redirects: default_max_redirects(),
            only_asks: false,
            via_fallback: false,
            by_key: false,
            no_fallback: false,
            trust: EgressTrust::Untrusted,
        }
    }
}

/// Any completed HTTP exchange, 4xx and 5xx included. Errors mean no response arrived.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FetchResponse {
    pub final_url: Url,
    pub status: u16,
    pub headers: HeaderList,
    /// Decompressed, original charset. Untrusted.
    pub body: Bytes,
    pub truncated: bool,
    /// URLs visited before `final_url`.
    pub redirects: Vec<Url>,
    pub challenge: ChallengeVerdict,
    pub elapsed_ms: u64,
}

impl FetchResponse {
    pub fn content_type(&self) -> Option<&str> {
        self.headers.get("content-type")
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChallengeKind {
    #[default]
    None,
    CloudflareTurnstile,
    CloudflareInterstitial,
    #[serde(rename = "hcaptcha")]
    HCaptcha,
    #[serde(rename = "recaptcha")]
    ReCaptcha,
    #[serde(rename = "datadome")]
    DataDome,
    Akamai,
    /// A proof-of-work page that a browser passes by itself.
    Anubis,
    /// A script that a browser often passes by itself, or a picture puzzle.
    AwsWaf,
    /// The site turned this address away and offers nothing to solve.
    Refused,
    /// The site shows its login instead of the page.
    LoginRequired,
    /// Content needs JavaScript; render it in a browser.
    EmptySpaShell,
    RateLimited,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChallengeVerdict {
    pub kind: ChallengeKind,
    /// 0.0 to 1.0.
    pub confidence: f32,
    pub site_key: Option<String>,
    pub action: Option<String>,
    /// Static names of the signals that matched. Never page text.
    pub evidence: Vec<String>,
}

impl ChallengeVerdict {
    pub fn is_blocked(&self) -> bool {
        self.kind != ChallengeKind::None
    }
    /// The site turned this address or client away, as opposed to a page that only needs
    /// its scripts to run.
    pub fn is_wall(&self) -> bool {
        !matches!(
            self.kind,
            ChallengeKind::None | ChallengeKind::EmptySpaShell | ChallengeKind::LoginRequired
        )
    }
    /// A wall against clients without scripts, more than against addresses.
    pub fn is_for_scripts(&self) -> bool {
        matches!(self.kind, ChallengeKind::Anubis | ChallengeKind::AwsWaf)
            || self.evidence.iter().any(|e| e == "body:akamai-reference")
    }
    /// Rendering in a real browser is the sensible next step.
    pub fn needs_browser(&self) -> bool {
        !matches!(
            self.kind,
            ChallengeKind::None
                | ChallengeKind::RateLimited
                | ChallengeKind::Refused
                | ChallengeKind::LoginRequired
        )
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CaptchaSolveRequest {
    pub kind: ChallengeKind,
    pub page_url: Url,
    pub site_key: String,
    #[serde(default)]
    pub action: Option<String>,
    /// Turnstile `cData`.
    #[serde(default)]
    pub cdata: Option<String>,
    /// Turnstile `chlPageData`.
    #[serde(default)]
    pub page_data: Option<String>,
    #[serde(default)]
    pub user_agent: Option<String>,
    #[serde(default)]
    pub proxy: Option<ProxyConfig>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CaptchaSolveResult {
    pub token: Sensitive,
    /// When set, the token is only valid with this user agent.
    pub user_agent: Option<String>,
    pub provider: String,
    pub solve_ms: u64,
}

#[async_trait]
pub trait Fetcher: Send + Sync {
    async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse>;

    /// Pure classification, also used on browser-rendered HTML.
    fn classify(&self, status: u16, headers: &HeaderList, body: &[u8]) -> ChallengeVerdict;

    /// `RateLimited` while the site is left alone after a `429`. For a browser, which asks by
    /// itself and reports a `429` to [`Self::rest`].
    fn may_ask(&self, _: &Url) -> SondeResult<()> {
        Ok(())
    }
    fn rest(&self, _: &Url, _: &HeaderList) {}

    /// The site showed what it was asked for, and not its login.
    fn shown(&self, _: &Url) {}
    /// The site wants a login instead. If it did show something within the last hour, or its last
    /// such pause ended within it, that means that it was asked too often: `RateLimited`, and it
    /// is left alone for `pause`.
    fn login(&self, _: &Url, _pause: Duration) -> SondeResult<()> {
        Ok(())
    }
}

/// `NotConfigured` without a key, `CaptchaFailed` when the provider gives up.
#[async_trait]
pub trait CaptchaSolver: Send + Sync {
    fn supports(&self, kind: ChallengeKind) -> bool;
    async fn solve(&self, req: CaptchaSolveRequest) -> SondeResult<CaptchaSolveResult>;
}

impl ChallengeVerdict {
    /// Error for callers that cannot proceed past this verdict.
    pub fn to_error(&self) -> SondeError {
        use crate::ErrorCode::{ChallengeBlocked, LoginRequired, RateLimited};
        match self.kind {
            ChallengeKind::RateLimited => SondeError::new(RateLimited, "target is rate limiting")
                .with_fix("Wait before retrying, or use another source."),
            ChallengeKind::LoginRequired => {
                SondeError::new(LoginRequired, "the site shows this page only after a login")
                    .with_fix(
                        "Open a browser session with a saved profile that is logged in, or hand a \
                         new session to the user for the login.",
                    )
            }
            ChallengeKind::Refused => {
                SondeError::new(ChallengeBlocked, "the site refuses this address")
                    .with_fix("Retry through a residential proxy, or use another source.")
            }
            kind => SondeError::new(ChallengeBlocked, format!("target answered with {kind:?}"))
                .with_fix("Open a browser session, or request a human takeover."),
        }
    }
}
