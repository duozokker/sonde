//! Process configuration and proxies.

use crate::{ErrorCode, Secret, SondeError, SondeResult};
use percent_encoding::{NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use std::{fmt, net::SocketAddr, path::PathBuf, str::FromStr};
use url::Url;

/// Secrets are redacted in `Debug` and in serialized output, so a serialized
/// config is for display only. `sonde-cli` fills this from flags and environment.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SondeConfig {
    pub bind_addr: SocketAddr,
    /// Origin clients reach this server at, e.g. `https://sonde.example.com`.
    /// Defaults to `http://{bind_addr}`.
    pub public_url: Option<Url>,
    pub api_token: Option<Secret>,
    pub data_dir: PathBuf,
    /// `None` means search the usual install locations.
    pub chromium_path: Option<PathBuf>,
    pub max_sessions: usize,
    pub warm_pool_size: usize,
    /// For all traffic without a proxy of its own.
    pub default_proxy: Option<ProxyConfig>,
    /// Only for pages that turned a direct request away. Suits proxies billed by traffic. A site
    /// that turns one away as well is asked through the next. Unused while `default_proxy` is set.
    pub fallback_proxies: Vec<ProxyConfig>,
    /// Megabytes a day (UTC) after which the HTTP client does without them. 0 is unlimited.
    pub fallback_proxy_max_mb: u64,
    pub searxng_url: Option<Url>,
    pub brave_api_key: Option<Secret>,
    pub serper_api_key: Option<Secret>,
    /// Also ask Parallel's hosted search, which needs no key, when the web engines are
    /// blocked or come up short. Off by default: those queries leave for a third party that
    /// may log them, under its own terms (<https://parallel.ai/customer-terms>) and rate
    /// limits. Its results never enter the offline search index.
    pub parallel_search: bool,
    pub twocaptcha_api_key: Option<Secret>,
    /// Allow loopback, private and link-local destinations.
    pub allow_private_egress: bool,
    /// Tool output larger than this goes to a file and is returned as an `OffloadRef`.
    pub file_offload_bytes: usize,
    /// Finished crawls are deleted after this many hours. 0 keeps them.
    pub crawl_retention_hours: u64,
    /// The oldest finished crawls go when stored results exceed this. 0 is unlimited.
    pub crawl_store_max_mb: u64,
}

impl Default for SondeConfig {
    fn default() -> Self {
        Self {
            bind_addr: SocketAddr::from(([127, 0, 0, 1], 7317)),
            public_url: None,
            api_token: None,
            data_dir: PathBuf::from("./data"),
            chromium_path: None,
            max_sessions: 10,
            warm_pool_size: 1,
            default_proxy: None,
            fallback_proxies: Vec::new(),
            fallback_proxy_max_mb: 0,
            searxng_url: None,
            brave_api_key: None,
            serper_api_key: None,
            parallel_search: false,
            twocaptcha_api_key: None,
            allow_private_egress: false,
            file_offload_bytes: 8192,
            crawl_retention_hours: 7 * 24,
            crawl_store_max_mb: 5 * 1024,
        }
    }
}

impl SondeConfig {
    /// Call once at startup.
    pub fn validate(&self) -> SondeResult<()> {
        let bad =
            |m: &str, fix: &str| Err(SondeError::new(ErrorCode::NotConfigured, m).with_fix(fix));
        let has_token = self.api_token.as_ref().is_some_and(|t| !t.is_empty());
        if !has_token && !self.bind_addr.ip().is_loopback() {
            return bad(
                "refusing to listen on a public address without an API token",
                "Set api_token, or bind to 127.0.0.1.",
            );
        }
        if self
            .public_url
            .as_ref()
            .is_some_and(|u| !matches!(u.scheme(), "http" | "https"))
        {
            return bad(
                "public_url must be http or https",
                "Set it to e.g. https://sonde.example.com.",
            );
        }
        if self.max_sessions == 0 || self.warm_pool_size > self.max_sessions {
            return bad(
                "max_sessions must be at least 1 and at least warm_pool_size",
                "Raise max_sessions or lower warm_pool_size.",
            );
        }
        Ok(())
    }

    /// Public origin without a trailing slash.
    pub fn base_url(&self) -> String {
        match &self.public_url {
            Some(u) => u.as_str().trim_end_matches('/').to_owned(),
            None => format!("http://{}", self.bind_addr),
        }
    }
    fn ws_base_url(&self) -> String {
        // http -> ws, https -> wss
        self.base_url().replacen("http", "ws", 1)
    }
    /// CDP gateway served by `sonde-api`. Carries no credential: callers send the bearer token.
    pub fn cdp_ws_url(&self, session_id: &str) -> String {
        format!("{}/v1/sessions/{session_id}/cdp", self.ws_base_url())
    }
    /// Read-only live view, made once per session. With an `api_token` the link carries a
    /// token of its own that opens this view and nothing else, so it can be shared with
    /// someone who must not have the API token. It sits in the fragment, see
    /// [`Self::takeover_url`].
    pub fn live_view_url(&self, session_id: &str) -> String {
        let view = format!("{}/live/{session_id}", self.base_url());
        match self.api_token.as_ref().filter(|t| !t.is_empty()) {
            Some(_) => format!("{view}#token={}", uuid::Uuid::new_v4().simple()),
            None => view,
        }
    }
    /// Takeover page. The ticket sits in the fragment, so it never reaches access
    /// logs or referrers and link previews cannot consume it.
    pub fn takeover_url(&self, takeover_id: &str, token: &str) -> String {
        format!("{}/takeover/{takeover_id}#ticket={token}", self.base_url())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProxyScheme {
    Http,
    Https,
    /// Hostnames are resolved locally.
    Socks5,
    /// Hostnames are resolved by the proxy.
    Socks5h,
}

impl ProxyScheme {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Https => "https",
            Self::Socks5 => "socks5",
            Self::Socks5h => "socks5h",
        }
    }
    const fn default_port(self) -> u16 {
        match self {
            Self::Http => 80,
            Self::Https => 443,
            Self::Socks5 | Self::Socks5h => 1080,
        }
    }
}

/// An upstream proxy.
///
/// JSON accepts `"socks5://user:pass@host:1080"` or
/// `{"server":"http://host:8080","username":"…","password":"…"}`.
/// `Debug`, `Display` and `Serialize` all emit the redacted URL. The username is
/// hidden too because residential providers encode account data in it.
#[derive(Clone, PartialEq, Eq)]
pub struct ProxyConfig {
    pub scheme: ProxyScheme,
    /// Hostname or IP; IPv6 keeps its brackets.
    pub host: String,
    pub port: u16,
    pub username: Option<Secret>,
    pub password: Option<Secret>,
}

impl ProxyConfig {
    /// Several of them, separated by commas.
    pub fn parse_list(text: &str) -> SondeResult<Vec<Self>> {
        let list = text.split(',').map(str::trim);
        list.filter(|p| !p.is_empty()).map(Self::parse).collect()
    }

    /// Parse a proxy URL. Errors never repeat the input.
    pub fn parse(input: &str) -> SondeResult<Self> {
        let bad = |why: &str| {
            SondeError::invalid(format!("invalid proxy URL: {why}"))
                .with_fix("Use http://user:pass@host:port or socks5://user:pass@host:port.")
        };
        let url = Url::parse(input.trim()).map_err(|e| bad(&e.to_string()))?;
        let scheme = match url.scheme() {
            "http" => ProxyScheme::Http,
            "https" => ProxyScheme::Https,
            "socks5" => ProxyScheme::Socks5,
            "socks5h" => ProxyScheme::Socks5h,
            _ => return Err(bad("unsupported scheme")),
        };
        let host = url
            .host_str()
            .filter(|h| !h.is_empty())
            .ok_or_else(|| bad("missing host"))?;
        if !matches!(url.path(), "" | "/") || url.query().is_some() || url.fragment().is_some() {
            return Err(bad("unexpected path, query or fragment"));
        }
        let decode = |s: &str| {
            percent_decode_str(s)
                .decode_utf8()
                .map(|v| Secret::new(v.into_owned()))
                .map_err(|_| bad("credentials are not valid UTF-8"))
        };
        let username = match url.username() {
            "" => None,
            // The redacted form must not silently become real credentials.
            "***" => return Err(bad("credentials are redacted")),
            u => Some(decode(u)?),
        };
        Ok(Self {
            scheme,
            host: host.to_owned(),
            port: url.port().unwrap_or(scheme.default_port()),
            username,
            password: url.password().map(decode).transpose()?,
        })
    }

    /// `scheme://host:port`, for clients that take credentials separately.
    pub fn server(&self) -> String {
        format!("{}://{}:{}", self.scheme.as_str(), self.host, self.port)
    }

    pub fn has_credentials(&self) -> bool {
        self.username.is_some() || self.password.is_some()
    }

    /// Full URL **with** credentials, for the HTTP client only. Never log it.
    pub fn expose_url(&self) -> String {
        if !self.has_credentials() {
            return self.server();
        }
        let enc = |s: &Option<Secret>| {
            let raw = s.as_ref().map_or("", |s| s.expose());
            utf8_percent_encode(raw, NON_ALPHANUMERIC).to_string()
        };
        let password = if self.password.is_some() {
            format!(":{}", enc(&self.password))
        } else {
            String::new()
        };
        format!(
            "{}://{}{password}@{}:{}",
            self.scheme.as_str(),
            enc(&self.username),
            self.host,
            self.port
        )
    }

    /// Safe to log.
    pub fn redacted_url(&self) -> String {
        if self.has_credentials() {
            format!(
                "{}://***:***@{}:{}",
                self.scheme.as_str(),
                self.host,
                self.port
            )
        } else {
            self.server()
        }
    }
}

impl fmt::Debug for ProxyConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ProxyConfig({})", self.redacted_url())
    }
}
impl fmt::Display for ProxyConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.redacted_url())
    }
}
impl FromStr for ProxyConfig {
    type Err = SondeError;
    fn from_str(s: &str) -> SondeResult<Self> {
        Self::parse(s)
    }
}
impl Serialize for ProxyConfig {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.redacted_url())
    }
}
impl<'de> Deserialize<'de> for ProxyConfig {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        // The untagged error text is static, so a type mismatch cannot echo a credential.
        #[derive(Deserialize)]
        #[serde(
            untagged,
            expecting = "expected a proxy URL or {server, username, password}"
        )]
        enum Raw {
            Url(String),
            Parts {
                server: String,
                username: Option<Secret>,
                password: Option<Secret>,
            },
        }
        match Raw::deserialize(d)? {
            Raw::Url(u) => Self::parse(&u).map_err(de::Error::custom),
            Raw::Parts {
                server,
                username,
                password,
            } => {
                let mut p = Self::parse(&server).map_err(de::Error::custom)?;
                p.username = username.or(p.username);
                p.password = password.or(p.password);
                Ok(p)
            }
        }
    }
}
