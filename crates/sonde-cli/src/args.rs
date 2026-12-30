//! Command line shape and the `SondeConfig` it produces.

use clap::{ArgAction, Args, Parser, Subcommand, ValueEnum};
use sonde_proto::{
    ExtractFormat, McpClientMode, ProxyConfig, ScrapeOptions, SearchDepth, SearchTopic, Secret,
    Signal, SondeConfig, SondeError, SondeResult, TimeRange, Url,
};
use std::{convert::Infallible, net::SocketAddr, path::PathBuf, sync::Arc};

/// Port `sonde serve` listens on and `sonde status` asks when nothing else is set.
pub const DEFAULT_PORT: u16 = 7317;

/// Environment lookup, injectable so tests never touch the process environment.
pub type EnvLookup = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Unset and empty are the same: Compose passes `VAR=` for unset variables.
pub(crate) fn var(env: &EnvLookup, name: &str) -> Option<String> {
    env(name).filter(|v| !v.trim().is_empty())
}

const HELP: &str = "\
sonde scrape <url>

Search, scrape, crawl and drive browsers from one binary.

Usage: {usage}

Commands:
{subcommands}

Options:
{options}

Add --json to any command for machine-readable output on stdout.
";

/// Secrets are held as `Secret`, so `Debug` never prints them, and they are parsed
/// later so a clap error never echoes them.
fn secret(s: &str) -> Result<Secret, Infallible> {
    Ok(Secret::new(s))
}

/// `Acme=acme,link:portal.acme.com`; a name alone is its own term.
fn signal(s: &str) -> Result<Signal, String> {
    let (name, terms) = s.split_once('=').unwrap_or((s, s));
    let terms = terms.split(',').map(str::trim).filter(|t| !t.is_empty());
    Ok(Signal {
        name: name.trim().to_owned(),
        look_for: terms.map(str::to_owned).collect(),
    })
}

fn positive(s: &str) -> Result<usize, String> {
    match s.parse() {
        Ok(n) if n > 0 => Ok(n),
        _ => Err("expected a whole number of at least 1".into()),
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "sonde",
    version,
    help_template = HELP,
    subcommand_required = true,
    arg_required_else_help = true,
    disable_help_subcommand = true
)]
pub struct Cli {
    /// Print only JSON on stdout.
    #[arg(long, global = true)]
    pub json: bool,
    /// Run against a daemon instead of in this process (env: SONDE_URL).
    #[arg(long, global = true, value_name = "URL")]
    pub remote: Option<String>,
    /// API token; prefer the SONDE_API_TOKEN variable, flags show up in `ps`.
    #[arg(long, global = true, value_parser = secret)]
    pub token: Option<Secret>,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Start the HTTP, WebSocket and MCP daemon.
    Serve(ServeArgs),
    /// Search the web.
    Search(SearchArgs),
    /// Check an email address, or find a person's: `Erika Mustermann@example.de`.
    Email {
        /// erika@example.de, or a full name and the company's domain.
        question: String,
    },
    /// Read one page.
    Scrape(ScrapeArgs),
    /// Scrape a site by following its links.
    Crawl(CrawlArgs),
    /// List a site's URLs.
    Map(MapArgs),
    /// Drive long-lived browser sessions.
    #[command(subcommand)]
    Session(SessionCommand),
    /// Run the MCP server on stdio.
    Mcp {
        /// Tool surface; chosen from the client's name when omitted.
        #[arg(long, value_enum)]
        mode: Option<McpMode>,
    },
    /// Register `sonde mcp` with the coding agents on this machine.
    Install(InstallArgs),
    /// Check whether a daemon is up.
    Status {
        /// Daemon origin.
        #[arg(long)]
        url: Option<String>,
    },
    /// Measure this build and write the results file.
    Bench {
        #[arg(long, default_value = "bench/results.json")]
        output: PathBuf,
    },
}

#[derive(Debug, Args)]
pub struct ServeArgs {
    /// Listen address [default: 127.0.0.1:7317] (env: SONDE_BIND_ADDR).
    #[arg(long)]
    pub bind: Option<SocketAddr>,
    /// Default upstream proxy (env: SONDE_DEFAULT_PROXY).
    #[arg(long, value_parser = secret)]
    pub proxy: Option<Secret>,
    /// Chromium binary (env: SONDE_CHROMIUM_PATH).
    #[arg(long)]
    pub chromium: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct SearchArgs {
    pub query: String,
    /// Maximum results.
    #[arg(long, default_value_t = 10, value_parser = positive)]
    pub max: usize,
    /// advanced reads the best pages and quotes what they say about the query.
    #[arg(long, value_enum, default_value_t = Depth::Basic)]
    pub depth: Depth,
    /// Also list what people search for around the query.
    #[arg(long)]
    pub suggest: bool,
    /// Also report where this domain ranks for the query on Google.
    #[arg(long, value_name = "DOMAIN")]
    pub rank_of: Option<String>,
    /// general, news, finance, company, person, job, place, post, product or ad.
    #[arg(long, default_value = "general", value_parser = topic)]
    pub topic: SearchTopic,
    /// Nothing older: day, week, month or year.
    #[arg(long, value_parser = time_range)]
    pub time_range: Option<TimeRange>,
    /// Town, region or country.
    #[arg(long)]
    pub location: Option<String>,
    /// Keep only this domain and its subdomains; repeatable.
    #[arg(long, value_name = "DOMAIN", action = ArgAction::Append)]
    pub include_domain: Vec<String>,
    /// Drop this domain and its subdomains; repeatable.
    #[arg(long, value_name = "DOMAIN", action = ArgAction::Append)]
    pub exclude_domain: Vec<String>,
}

#[derive(Debug, Args)]
pub struct ScrapeArgs {
    /// Several are read at once; `-` takes them from stdin, one per line.
    #[arg(required = true, value_name = "URL")]
    pub urls: Vec<String>,
    /// Does the site use this? A name and what gives it away, looked for on the page and
    /// the likeliest others of the site; repeatable. See `Signal` in the docs for places
    /// (`link:portal.acme.com`), `acme*` and `acme ~ payroll`.
    #[arg(long, value_name = "NAME=TERM,TERM", value_parser = signal, action = ArgAction::Append)]
    pub signal: Vec<Signal>,
    #[arg(long, value_enum, default_value_t = Format::Markdown)]
    pub format: Format,
    /// Render with Chromium.
    #[arg(long)]
    pub js: bool,
    /// Solve a captcha with SONDE_TWOCAPTCHA_KEY. Costs money and up to two minutes.
    #[arg(long)]
    pub solve_captcha: bool,
    #[arg(long, value_parser = secret)]
    pub proxy: Option<Secret>,
    /// Accept a stored copy up to this many seconds old, and store the page.
    #[arg(long, value_name = "SECONDS")]
    pub max_age: Option<u64>,
    /// How many posts, comments or reviews to list from a profile, post or place on a large
    /// platform.
    #[arg(long, value_name = "COUNT")]
    pub max_items: Option<usize>,
}

#[derive(Debug, Args)]
pub struct CrawlArgs {
    pub url: String,
    #[arg(long, default_value_t = 20, value_parser = positive)]
    pub max_pages: usize,
    /// Link hops from the start URL.
    #[arg(long, default_value_t = 2)]
    pub max_depth: u32,
    /// Wait for the job and print its pages; always on without a daemon.
    #[arg(long)]
    pub wait: bool,
    /// Report what changed since the last crawl with this option and the same arguments.
    #[arg(long)]
    pub incremental: bool,
}

#[derive(Debug, Args)]
pub struct MapArgs {
    pub url: String,
    /// Rank links by relevance to these words.
    #[arg(long)]
    pub search: Option<String>,
    #[arg(long, default_value_t = 100, value_parser = positive)]
    pub limit: usize,
}

#[derive(Debug, Subcommand)]
pub enum SessionCommand {
    /// Open a browser session.
    Create {
        /// Persistent profile for cookies and storage.
        #[arg(long)]
        profile: Option<String>,
        #[arg(long, value_parser = secret)]
        proxy: Option<Secret>,
        /// Lifetime in seconds.
        #[arg(long, default_value_t = 3600)]
        timeout: u64,
        #[arg(long)]
        no_stealth: bool,
        /// Survive client disconnects.
        #[arg(long)]
        keep_alive: bool,
    },
    /// List sessions.
    List,
    /// Act on the page and print the resulting snapshot.
    Act {
        id: String,
        #[command(subcommand)]
        action: Action,
        /// Save a PNG of the page to this file.
        #[arg(long, global = true, value_name = "FILE")]
        screenshot: Option<PathBuf>,
    },
    /// Ask a human to take over, e.g. for a login or 2FA.
    Handoff {
        id: String,
        /// Shown to the human.
        reason: String,
        /// Seconds the link stays valid.
        #[arg(long, default_value_t = 600)]
        ticket_ttl: u64,
    },
    /// Close a session.
    Close { id: String },
}

/// Elements are addressed by a `ref` from a snapshot, e.g. `e12`.
#[derive(Debug, Subcommand)]
pub enum Action {
    /// Open a URL.
    Navigate { url: String },
    /// Click an element.
    Click { r#ref: String },
    /// Replace a field's content.
    Fill {
        r#ref: String,
        #[arg(value_parser = secret)]
        text: Secret,
    },
    /// Choose an option of a select element.
    Select { r#ref: String, value: String },
    /// Move the mouse over an element, as for menus and tooltips.
    Hover { r#ref: String },
    /// Drag one element onto another.
    Drag { r#ref: String, to: String },
    /// Choose local files for a file field, or for the button that opens its dialog.
    Upload {
        r#ref: String,
        #[arg(required = true, value_name = "FILE")]
        files: Vec<PathBuf>,
    },
    /// Decide how the next dialog is answered. Others are dismissed.
    Dialog {
        #[arg(value_enum)]
        answer: DialogAnswer,
        /// Input for a prompt.
        #[arg(long, value_parser = secret)]
        text: Option<Secret>,
    },
    /// A key or chord such as Enter or Control+A.
    Press { key: String },
    /// Scroll by pixels.
    #[command(allow_negative_numbers = true)]
    Scroll { delta_x: f64, delta_y: f64 },
    /// Wait for text or a fixed time.
    Wait {
        /// Return as soon as this text appears.
        #[arg(long)]
        text: Option<String>,
        #[arg(long, default_value_t = 5000)]
        timeout_ms: u64,
    },
    /// Run JavaScript in the page.
    Eval { expression: String },
    /// Go back in history.
    Back,
    /// Go forward in history.
    Forward,
    /// Reload the page.
    Reload,
    /// Only print the current page.
    Snapshot,
    /// Print only the lines of the page with this text.
    Find { text: String },
    /// List the tabs.
    Tabs,
    /// Make a tab the active one, e.g. t2.
    SwitchTab { tab: String },
    /// Close a tab.
    CloseTab { tab: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum DialogAnswer {
    Accept,
    Dismiss,
}

#[derive(Debug, Args)]
pub struct InstallArgs {
    /// `all` touches only agents found on this machine.
    #[arg(long, value_enum, default_value_t = AgentChoice::All)]
    pub agent: AgentChoice,
    /// Show what would change without writing.
    #[arg(long)]
    pub dry_run: bool,
    /// Remove the entry again.
    #[arg(long)]
    pub uninstall: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum AgentChoice {
    Claude,
    Codex,
    Opencode,
    Hermes,
    Cursor,
    Gemini,
    All,
}

fn time_range(text: &str) -> Result<TimeRange, String> {
    serde_json::from_value(text.into()).map_err(|_| "use day, week, month or year".to_owned())
}

fn topic(name: &str) -> Result<SearchTopic, String> {
    serde_json::from_value(name.into()).map_err(|_| "unknown topic".into())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Depth {
    Basic,
    Advanced,
}

impl From<Depth> for SearchDepth {
    fn from(d: Depth) -> Self {
        match d {
            Depth::Basic => Self::Basic,
            Depth::Advanced => Self::Advanced,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Format {
    Markdown,
    Html,
    Text,
    Links,
    Images,
    /// E-mail addresses, phone numbers, social profiles and the imprint.
    Contacts,
    /// What the site is built with and runs on, with the evidence.
    Tech,
}

impl Format {
    pub(crate) fn request(self, options: &mut ScrapeOptions) {
        let extract = match self {
            Self::Markdown => Some(ExtractFormat::Markdown),
            Self::Html => Some(ExtractFormat::Html),
            Self::Text => Some(ExtractFormat::Text),
            Self::Links => Some(ExtractFormat::Links),
            Self::Images | Self::Contacts | Self::Tech => None,
        };
        options.images = self == Self::Images;
        options.contacts = self == Self::Contacts;
        options.tech = self == Self::Tech;
        options.extract.formats = extract.into_iter().collect();
        options.extract.formats.push(ExtractFormat::Metadata);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum McpMode {
    Compact,
    Full,
}

impl From<McpMode> for McpClientMode {
    fn from(m: McpMode) -> Self {
        match m {
            McpMode::Compact => Self::CompactExecute,
            McpMode::Full => Self::FullTyped,
        }
    }
}

impl Cli {
    /// The daemon to talk to, from `--remote` or `SONDE_URL`.
    pub fn remote_url(&self, env: &EnvLookup) -> SondeResult<Option<Url>> {
        self.remote
            .clone()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| var(env, "SONDE_URL"))
            .map(|raw| web_url(&raw))
            .transpose()
    }

    /// Flags win over environment variables, which win over defaults.
    pub fn config(&self, env: &EnvLookup) -> SondeResult<SondeConfig> {
        let serve = match &self.command {
            Command::Serve(args) => Some(args),
            _ => None,
        };
        let bind_addr = match serve.and_then(|s| s.bind) {
            Some(addr) => addr,
            None => match var(env, "SONDE_BIND_ADDR") {
                Some(raw) => parse_env("SONDE_BIND_ADDR", &raw)?,
                None => SocketAddr::from(([127, 0, 0, 1], DEFAULT_PORT)),
            },
        };
        let mut c = SondeConfig {
            bind_addr,
            ..SondeConfig::default()
        };
        let secret_var = |name| var(env, name).map(Secret::new);
        c.api_token = self
            .token
            .clone()
            .filter(|t| !t.is_empty())
            .or_else(|| secret_var("SONDE_API_TOKEN"));
        c.default_proxy = serve
            .and_then(|s| s.proxy.clone())
            .or_else(|| secret_var("SONDE_DEFAULT_PROXY"))
            .map(|p| ProxyConfig::parse(p.expose()))
            .transpose()?;
        if let Some(list) = secret_var("SONDE_FALLBACK_PROXY") {
            c.fallback_proxies = ProxyConfig::parse_list(list.expose())?;
        }
        if let Some(raw) = var(env, "SONDE_FALLBACK_PROXY_MAX_MB") {
            c.fallback_proxy_max_mb = parse_env("SONDE_FALLBACK_PROXY_MAX_MB", &raw)?;
        }
        c.chromium_path = serve
            .and_then(|s| s.chromium.clone())
            .or_else(|| var(env, "SONDE_CHROMIUM_PATH").map(PathBuf::from));
        // A one-shot command must not drop a `./data` directory wherever it runs.
        if let Some(dir) = var(env, "SONDE_DATA_DIR")
            .map(PathBuf::from)
            .or_else(|| var(env, "XDG_DATA_HOME").map(|d| PathBuf::from(d).join("sonde")))
            .or_else(|| var(env, "HOME").map(|h| PathBuf::from(h).join(".local/share/sonde")))
        {
            c.data_dir = dir;
        }
        let url_var = |name: &str| {
            var(env, name)
                .map(|raw| parse_env::<Url>(name, &raw))
                .transpose()
        };
        c.public_url = url_var("SONDE_PUBLIC_URL")?;
        c.searxng_url = url_var("SONDE_SEARXNG_URL")?;
        c.brave_api_key = secret_var("SONDE_BRAVE_API_KEY");
        c.serper_api_key = secret_var("SONDE_SERPER_API_KEY");
        c.twocaptcha_api_key = secret_var("SONDE_TWOCAPTCHA_KEY");
        if let Some(raw) = var(env, "SONDE_MAX_SESSIONS") {
            c.max_sessions = parse_env("SONDE_MAX_SESSIONS", &raw)?;
        }
        if let Some(raw) = var(env, "SONDE_CRAWL_RETENTION_HOURS") {
            c.crawl_retention_hours = parse_env("SONDE_CRAWL_RETENTION_HOURS", &raw)?;
        }
        if let Some(raw) = var(env, "SONDE_CRAWL_STORE_MAX_MB") {
            c.crawl_store_max_mb = parse_env("SONDE_CRAWL_STORE_MAX_MB", &raw)?;
        }
        // Sends queries to a third party; see `SondeConfig::parallel_search`.
        c.parallel_search = match var(env, "SONDE_PARALLEL_SEARCH").as_deref() {
            None | Some("0" | "false") => false,
            Some("1" | "true") => true,
            Some(_) => {
                return Err(SondeError::invalid("SONDE_PARALLEL_SEARCH is not valid")
                    .with_fix("Use 1 to allow Parallel's hosted search, or unset it."));
            }
        };
        c.allow_private_egress = match var(env, "SONDE_ALLOW_PRIVATE_EGRESS").as_deref() {
            None | Some("0" | "false") => false,
            Some("1" | "true") => true,
            Some(_) => {
                return Err(
                    SondeError::invalid("SONDE_ALLOW_PRIVATE_EGRESS is not valid")
                        .with_fix("Use 1 to reach private addresses, or unset it."),
                );
            }
        };
        // Only the daemon benefits from a pre-launched browser.
        c.warm_pool_size = if serve.is_some() {
            c.warm_pool_size.min(c.max_sessions)
        } else {
            0
        };
        Ok(c)
    }
}

/// The value is left out of the error: it may hold a credential.
fn parse_env<T: std::str::FromStr>(name: &str, raw: &str) -> SondeResult<T> {
    raw.trim().parse().map_err(|_| {
        SondeError::invalid(format!("{name} is not valid"))
            .with_fix(format!("Correct or unset {name}."))
    })
}

/// `-` stands for the lines of `stdin`. Never empty.
pub(crate) fn web_urls(inputs: &[String], stdin: impl std::io::Read) -> SondeResult<Vec<Url>> {
    let mut stdin = Some(stdin);
    let mut urls = Vec::new();
    for input in inputs {
        if input != "-" {
            urls.push(web_url(input)?);
        } else if let Some(stdin) = stdin.take() {
            let lines = std::io::read_to_string(stdin)
                .map_err(|_| SondeError::invalid("cannot read URLs from stdin"))?;
            let lines = lines.lines().map(str::trim).filter(|l| !l.is_empty());
            urls.extend(lines.map(web_url).collect::<SondeResult<Vec<_>>>()?);
        }
    }
    if urls.is_empty() {
        return Err(SondeError::invalid("no URL given").with_fix("Pass a URL such as example.com."));
    }
    Ok(urls)
}

/// An http(s) URL; a bare host such as `example.com` gets `https://`.
pub(crate) fn web_url(input: &str) -> SondeResult<Url> {
    let input = input.trim();
    let full = if input.contains("://") {
        input.to_owned()
    } else {
        format!("https://{input}")
    };
    let url = Url::parse(&full)?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(
            SondeError::invalid("only http and https URLs are supported")
                .with_fix("Pass a URL such as https://example.com/path."),
        );
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signals_and_url_lists_are_read_as_written() {
        let acme = signal("Acme = acme*, link:portal.acme.com").unwrap();
        assert_eq!((acme.name.as_str(), acme.look_for.len()), ("Acme", 2));
        assert_eq!(acme.look_for[1], "link:portal.acme.com");
        assert_eq!(signal("Acme").unwrap().look_for, ["Acme"]);
        let list = ["a.example".to_owned(), "-".to_owned()];
        let urls = web_urls(&list, "http://b.example\n\n c.example \n".as_bytes()).unwrap();
        let hosts: Vec<_> = urls.iter().filter_map(Url::host_str).collect();
        assert_eq!(hosts, ["a.example", "b.example", "c.example"]);
        assert!(web_urls(&list[1..], &b""[..]).is_err());
    }
}
