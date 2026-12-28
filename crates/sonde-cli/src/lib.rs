//! The `sonde` command line.
//!
//! [`run_cli`] parses, builds the engine only when a command needs it, and calls
//! [`execute`]. Everything that varies between builds is in [`CliHooks`].
//!
//! Output contract: results on stdout, notes and logs on stderr. With `--json`,
//! stdout is exactly one JSON value, errors included. Exit codes: 0 success,
//! 1 failure, 2 bad usage.

mod args;
mod bench;
mod bridge;
pub mod engine;
mod install;
mod ops;
pub mod remote;
mod render;
pub mod serve;
mod status;

pub use args::{
    Action, AgentChoice, Cli, Command, CrawlArgs, DEFAULT_PORT, Depth, DialogAnswer, EnvLookup,
    Format, InstallArgs, MapArgs, McpMode, ScrapeArgs, SearchArgs, ServeArgs, SessionCommand,
};
pub use bench::{BenchReport, Measurement};
pub use install::{AgentKind, InstallAction, InstallReport};
pub use ops::{Operation, RemoteRunner, Reply};
pub use status::Health;

use base64::Engine as _;
use clap::Parser as _;
use serde_json::json;
use sonde_proto::{
    Bytes, CrawlJobStatus, CrawlRequest, CreateSessionRequest, ErrorCode, ExtractFormat,
    MapRequest, McpClientMode, PageAction, PageActionRequest, ProxyConfig, RenderMode,
    ScrapeRequest, SearchRequest, Secret, SondeConfig, SondeError, SondeResult, SondeRuntime,
    TakeoverRequest, async_trait,
};
use std::{
    ffi::OsString,
    future::Future,
    io::Write,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::{Arc, Mutex},
};

/// What the engine is built for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// `sonde serve`: owns the crawl jobs in the data directory.
    Daemon,
    /// `sonde mcp`: its takeover links need an address of their own.
    Stdio,
    /// Everything else, possibly next to a daemon on the same data directory.
    Command,
}

/// Serves MCP on stdin and stdout until the client disconnects.
#[async_trait]
pub trait McpStdioRunner: Send + Sync {
    /// `None`: pick the tool surface from the client's name.
    async fn run(
        &self,
        runtime: Arc<dyn SondeRuntime>,
        mode: Option<McpClientMode>,
    ) -> SondeResult<()>;
}

/// Serves HTTP, WebSocket and MCP on `runtime.config().bind_addr` until shut down.
#[async_trait]
pub trait DaemonRunner: Send + Sync {
    async fn serve(&self, runtime: Arc<dyn SondeRuntime>) -> SondeResult<()>;
}

pub type SharedWriter = Arc<Mutex<dyn Write + Send>>;

/// What the binary (or a test) plugs in.
#[derive(Clone)]
pub struct CliHooks {
    pub mcp: Option<Arc<dyn McpStdioRunner>>,
    pub daemon: Option<Arc<dyn DaemonRunner>>,
    pub remote: Option<Arc<dyn RemoteRunner>>,
    /// Lets `sonde bench` label its numbers as measured.
    pub engine_is_real: bool,
    pub env: EnvLookup,
    pub out: SharedWriter,
    pub err: SharedWriter,
}

impl Default for CliHooks {
    fn default() -> Self {
        Self {
            mcp: None,
            daemon: None,
            remote: None,
            engine_is_real: false,
            env: Arc::new(|name| std::env::var(name).ok()),
            out: Arc::new(Mutex::new(std::io::stdout())),
            err: Arc::new(Mutex::new(std::io::stderr())),
        }
    }
}

/// A closed pipe (`sonde scrape … | head`) is not an error.
fn emit(to: &SharedWriter, text: &str) {
    let mut w = to.lock().unwrap_or_else(|e| e.into_inner());
    let _ = w.write_all(text.as_bytes()).and_then(|()| w.flush());
}

fn exit_code(e: &SondeError) -> ExitCode {
    ExitCode::from(if e.code == ErrorCode::InvalidRequest {
        2
    } else {
        1
    })
}

fn report_error(hooks: &CliHooks, json: bool, e: SondeError) -> ExitCode {
    let e = render::with_default_fix(e);
    if json {
        emit(
            &hooks.out,
            &format!("{}\n", render::json_line(&e.to_body())),
        );
    } else {
        emit(&hooks.err, &render::error_text(&e));
    }
    exit_code(&e)
}

fn not_linked(what: &str, fix: &str) -> SondeError {
    SondeError::new(
        ErrorCode::NotConfigured,
        format!("{what} is not available in this build"),
    )
    .with_fix(fix)
}

/// Fails before the engine is built when a command cannot run anyway.
fn preflight(cli: &Cli, hooks: &CliHooks) -> SondeResult<bool> {
    Ok(match &cli.command {
        Command::Install(_) | Command::Status { .. } => false,
        Command::Bench { .. } => true,
        Command::Serve(_) => {
            cli.config(&hooks.env)?.validate()?;
            if hooks.daemon.is_none() {
                return Err(not_linked(
                    "the daemon",
                    "Use a build with sonde-api linked.",
                ));
            }
            true
        }
        Command::Mcp { .. } => {
            if cli.remote_url(&hooks.env)?.is_some() {
                return Ok(false);
            }
            if hooks.mcp.is_none() {
                return Err(not_linked(
                    "the MCP server",
                    "Use a build with sonde-mcp linked.",
                ));
            }
            true
        }
        _ => {
            let remote = cli.remote_url(&hooks.env)?.is_some();
            if remote && hooks.remote.is_none() {
                return Err(not_linked(
                    "daemon (remote) mode",
                    "Unset SONDE_URL or drop --remote to run in this process.",
                ));
            }
            !remote
        }
    })
}

/// Parse `args` (program name first) and run. `engine` is called at most once, and
/// never for help, usage errors, `status`, `install` or daemon-mode commands.
pub async fn run_cli<I, T, F, Fut>(args: I, engine: F, hooks: CliHooks) -> ExitCode
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
    F: FnOnce(SondeConfig, Role) -> Fut,
    Fut: Future<Output = SondeResult<Arc<dyn SondeRuntime>>>,
{
    let args: Vec<OsString> = args.into_iter().map(Into::into).collect();
    let cli = match Cli::try_parse_from(&args) {
        Ok(cli) => cli,
        Err(e) => return usage(&hooks, &args, &e),
    };
    // stdout belongs to the protocol under `mcp`, so its errors never go there.
    let json = cli.json && !matches!(cli.command, Command::Mcp { .. } | Command::Serve(_));
    let result = async {
        let runtime = match preflight(&cli, &hooks)? {
            true => {
                let role = match cli.command {
                    Command::Serve(_) => Role::Daemon,
                    Command::Mcp { .. } => Role::Stdio,
                    _ => Role::Command,
                };
                Some(engine(cli.config(&hooks.env)?, role).await?)
            }
            false => None,
        };
        dispatch(cli, runtime, &hooks).await
    }
    .await;
    result.unwrap_or_else(|e| report_error(&hooks, json, e))
}

/// Of a list of URLs; nearly all are different hosts.
const SITES_AT_ONCE: usize = 32;

/// Help, version and usage errors: print, and do nothing else.
fn usage(hooks: &CliHooks, args: &[OsString], e: &clap::Error) -> ExitCode {
    let text = e.render().to_string();
    let code = ExitCode::from(u8::try_from(e.exit_code()).unwrap_or(2));
    if !e.use_stderr() {
        emit(&hooks.out, &text);
    } else if args.iter().any(|a| a == "--json") {
        let message = text.lines().next().unwrap_or_default();
        let error = SondeError::invalid(message.trim_start_matches("error: "))
            .with_fix("Run `sonde --help` or `sonde <command> --help`.");
        emit(
            &hooks.out,
            &format!("{}\n", render::json_line(&error.to_body())),
        );
    } else {
        emit(&hooks.err, &text);
    }
    code
}

/// Run a parsed command against `runtime`. Errors are returned, not printed.
pub async fn execute(
    cli: Cli,
    runtime: Arc<dyn SondeRuntime>,
    hooks: CliHooks,
) -> Result<ExitCode, SondeError> {
    preflight(&cli, &hooks)?;
    dispatch(cli, Some(runtime), &hooks).await
}

fn engine_of(runtime: Option<Arc<dyn SondeRuntime>>) -> SondeResult<Arc<dyn SondeRuntime>> {
    runtime.ok_or_else(|| SondeError::internal("command needs an engine but none was built"))
}

async fn dispatch(
    cli: Cli,
    runtime: Option<Arc<dyn SondeRuntime>>,
    hooks: &CliHooks,
) -> SondeResult<ExitCode> {
    let json = cli.json;
    let env = &hooks.env;
    let remote = cli.remote_url(env);
    let token = cli
        .token
        .clone()
        .filter(|t| !t.is_empty())
        .or_else(|| args::var(env, "SONDE_API_TOKEN").map(Secret::new));
    let proxy = |p: Option<Secret>| -> SondeResult<Option<ProxyConfig>> {
        p.map(|p| ProxyConfig::parse(p.expose())).transpose()
    };
    let mut format = Format::Markdown;
    let mut screenshot: Option<PathBuf> = None;
    let mut session_scoped = false;

    let op = match cli.command {
        Command::Serve(_) => {
            let daemon = hooks
                .daemon
                .as_ref()
                .ok_or_else(|| not_linked("the daemon", "Use a build with sonde-api linked."))?;
            daemon.serve(engine_of(runtime)?).await?;
            return Ok(ExitCode::SUCCESS);
        }
        Command::Mcp { mode } => {
            let mode = mode.map(Into::into);
            if let Some(base) = remote? {
                let token = token.as_ref().map(Secret::expose);
                bridge::run(&base, token, mode, tokio::io::stdin(), tokio::io::stdout()).await?;
                return Ok(ExitCode::SUCCESS);
            }
            let mcp = hooks.mcp.as_ref().ok_or_else(|| {
                not_linked("the MCP server", "Use a build with sonde-mcp linked.")
            })?;
            mcp.run(engine_of(runtime)?, mode).await?;
            return Ok(ExitCode::SUCCESS);
        }
        Command::Install(a) => return run_install(&a, json, hooks),
        Command::Status { url } => {
            let base = match url.map(|u| args::web_url(&with_scheme(&u))).transpose()? {
                Some(u) => u,
                None => match remote? {
                    Some(u) => u,
                    None => local_daemon(env)?,
                },
            };
            return run_status(&base, json, hooks).await;
        }
        Command::Bench { output } => {
            let report = bench::run(engine_of(runtime)?.as_ref(), hooks.engine_is_real).await;
            return run_bench(&report, &output, json, hooks);
        }
        Command::Search(a) => {
            let mut req = SearchRequest::new(a.query);
            req.max_results = a.max;
            req.search_depth = a.depth.into();
            req.topic = a.topic;
            req.time_range = a.time_range;
            req.location = a.location;
            req.include_suggestions = a.suggest;
            req.rank_of = a.rank_of;
            req.include_domains = a.include_domain;
            req.exclude_domains = a.exclude_domain;
            Operation::Search(req)
        }
        Command::Email { question } => Operation::Email(question),
        Command::Scrape(a) => {
            format = a.format;
            let mut urls = args::web_urls(&a.urls, std::io::stdin())?;
            let mut req = ScrapeRequest::new(urls[0].clone());
            format.request(&mut req.options);
            if !a.signal.is_empty() {
                req.options.signals = a.signal;
                req.options.extract.formats = vec![ExtractFormat::Metadata];
                // In a list, dead sites should not set the pace.
                req.options.timeout_ms = 15_000;
            }
            req.options.max_age_ms = a.max_age.map(|s| s.saturating_mul(1000));
            req.options.max_items = a.max_items;
            req.options.proxy = proxy(a.proxy)?;
            if a.js {
                req.options.render = RenderMode::Always;
            }
            if a.solve_captcha {
                req.options.solve_challenges = true;
                req.options.timeout_ms = 150_000;
            }
            if urls.len() == 1 {
                Operation::Scrape(req)
            } else {
                let mut request = CrawlRequest::new(req.url);
                request.urls = std::mem::take(&mut urls);
                request.concurrency = SITES_AT_ONCE;
                request.scrape = req.options;
                Operation::Crawl {
                    request,
                    wait: true,
                    brief: false,
                }
            }
        }
        Command::Crawl(a) => {
            let mut request = CrawlRequest::new(args::web_url(&a.url)?);
            request.limit = a.max_pages;
            request.max_depth = a.max_depth;
            request.incremental = a.incremental;
            // Without a daemon the job dies with this process, so always wait.
            let local = remote.as_ref().is_ok_and(Option::is_none);
            if local && !a.wait {
                emit(
                    &hooks.err,
                    "note: no daemon, so waiting for the crawl to finish\n",
                );
            }
            Operation::Crawl {
                request,
                wait: a.wait || local,
                brief: !json,
            }
        }
        Command::Map(a) => {
            let mut req = MapRequest::new(args::web_url(&a.url)?);
            req.limit = a.limit;
            req.search = a.search;
            Operation::Map(req)
        }
        Command::Session(command) => {
            session_scoped = true;
            match command {
                SessionCommand::Create {
                    profile,
                    proxy: p,
                    timeout,
                    no_stealth,
                    keep_alive,
                } => Operation::SessionCreate(CreateSessionRequest {
                    profile_id: profile,
                    proxy: proxy(p)?,
                    timeout_secs: timeout,
                    stealth: !no_stealth,
                    keep_alive,
                    ..CreateSessionRequest::default()
                }),
                SessionCommand::List => Operation::SessionList,
                SessionCommand::Act {
                    id,
                    action,
                    screenshot: file,
                } => {
                    let files = match &action {
                        Action::Upload { files, .. } => read_files(files)?,
                        _ => Vec::new(),
                    };
                    let request = PageActionRequest {
                        action: page_action(action)?,
                        screenshot: file.is_some(),
                    };
                    screenshot = file;
                    Operation::SessionAct { id, request, files }
                }
                SessionCommand::Handoff {
                    id,
                    reason,
                    ticket_ttl,
                } => {
                    let mut req = TakeoverRequest::new(id, reason);
                    req.ticket_ttl_secs = ticket_ttl;
                    Operation::SessionHandoff(req)
                }
                SessionCommand::Close { id } => Operation::SessionClose { id },
            }
        }
    };

    let daemon = remote?;
    let ephemeral = daemon.is_none()
        && matches!(
            op,
            Operation::SessionCreate(_) | Operation::SessionHandoff(_)
        );
    let result = match &daemon {
        Some(base) => {
            let client = hooks.remote.as_ref().ok_or_else(|| {
                not_linked("daemon (remote) mode", "Unset SONDE_URL or drop --remote.")
            })?;
            client
                .run(base, token.as_ref().map(Secret::expose), op)
                .await
        }
        None => ops::run_local(engine_of(runtime)?.as_ref(), op).await,
    };
    let mut reply = match result {
        Err(e) if session_scoped && daemon.is_none() && e.code == ErrorCode::NotFound => {
            return Err(e.with_fix(format!(
                "Sessions live in the daemon: run `sonde serve` and set SONDE_URL=http://127.0.0.1:{DEFAULT_PORT}."
            )));
        }
        other => other?,
    };

    let mut saved = None;
    if let (Some(path), Reply::Snapshot(snapshot)) = (screenshot, &mut reply) {
        let data = snapshot
            .screenshot_png_base64
            .take()
            .ok_or_else(|| SondeError::internal("the browser returned no screenshot"))?;
        let png = base64::engine::general_purpose::STANDARD
            .decode(data)
            .map_err(|_| SondeError::internal("the screenshot is not valid base64"))?;
        std::fs::write(&path, png)?;
        saved = Some(path);
    }

    if json {
        let mut value = render::reply_json(&reply)?;
        if let (Some(path), Some(map)) = (&saved, value.as_object_mut()) {
            map.insert("screenshot_file".into(), json!(path));
        }
        emit(&hooks.out, &format!("{}\n", render::json_line(&value)));
    } else {
        let text = render::reply_human(&reply, format);
        emit(&hooks.out, &text.out);
        emit(&hooks.err, &text.err);
        if let Some(path) = saved {
            emit(
                &hooks.err,
                &format!("screenshot saved to {}\n", path.display()),
            );
        }
    }
    if ephemeral {
        emit(
            &hooks.err,
            "note: no daemon, so this session ends when the command exits; run `sonde serve` to keep sessions\n",
        );
    }
    Ok(match reply {
        Reply::Crawl { job, .. } if job.status == CrawlJobStatus::Failed => ExitCode::FAILURE,
        _ => ExitCode::SUCCESS,
    })
}

/// Name and content of each file.
fn read_files(paths: &[PathBuf]) -> SondeResult<Vec<(String, Bytes)>> {
    let read = |path: &PathBuf| {
        let content = std::fs::read(path).map_err(|e| {
            SondeError::invalid(format!("cannot read {}: {e}", path.display()))
                .with_fix("Check the path.")
        })?;
        Ok((file_name(path)?, Bytes::from(content)))
    };
    paths.iter().map(read).collect()
}

fn file_name(path: &Path) -> SondeResult<String> {
    let name = path.file_name().and_then(|n| n.to_str());
    let name = name.ok_or_else(|| SondeError::invalid("this path has no usable file name"))?;
    Ok(name.to_owned())
}

fn page_action(action: Action) -> SondeResult<PageAction> {
    Ok(match action {
        Action::Navigate { url } => PageAction::Navigate {
            url: args::web_url(&url)?,
        },
        Action::Click { r#ref } => PageAction::Click { r#ref },
        Action::Fill { r#ref, text } => PageAction::Fill {
            r#ref,
            text: text.expose().into(),
        },
        Action::Select { r#ref, value } => PageAction::Select { r#ref, value },
        Action::Hover { r#ref } => PageAction::Hover { r#ref },
        Action::Drag { r#ref, to } => PageAction::Drag { r#ref, to },
        Action::Upload { r#ref, files } => PageAction::Upload {
            r#ref,
            files: files
                .iter()
                .map(|f| file_name(f))
                .collect::<Result<_, _>>()?,
        },
        Action::Dialog { answer, text } => PageAction::AnswerDialog {
            accept: answer == DialogAnswer::Accept,
            text: text.map(|t| t.expose().into()),
        },
        Action::Press { key } => PageAction::Press { key },
        Action::Scroll { delta_x, delta_y } => PageAction::Scroll { delta_x, delta_y },
        Action::Wait { text, timeout_ms } => PageAction::WaitFor { text, timeout_ms },
        Action::Eval { expression } => PageAction::Evaluate { expression },
        Action::Back => PageAction::Back,
        Action::Forward => PageAction::Forward,
        Action::Reload => PageAction::Reload,
        Action::Snapshot => PageAction::Snapshot,
        Action::Find { text } => PageAction::Find { text },
        Action::Tabs => PageAction::ListTabs,
        Action::SwitchTab { tab } => PageAction::SwitchTab { tab },
        Action::CloseTab { tab } => PageAction::CloseTab { tab },
    })
}

/// A daemon address without a scheme is plain http.
fn with_scheme(url: &str) -> String {
    if url.contains("://") {
        url.to_owned()
    } else {
        format!("http://{url}")
    }
}

/// Where a daemon started on this machine with the same environment listens.
fn local_daemon(env: &EnvLookup) -> SondeResult<sonde_proto::Url> {
    let addr = args::var(env, "SONDE_BIND_ADDR")
        .and_then(|a| a.trim().parse::<std::net::SocketAddr>().ok());
    let origin = match addr {
        Some(mut a) => {
            if a.ip().is_unspecified() {
                a.set_ip(std::net::Ipv4Addr::LOCALHOST.into());
            }
            format!("http://{a}")
        }
        None => format!("http://127.0.0.1:{DEFAULT_PORT}"),
    };
    args::web_url(&origin)
}

async fn run_status(
    base: &sonde_proto::Url,
    json: bool,
    hooks: &CliHooks,
) -> SondeResult<ExitCode> {
    let health = status::probe(base).await?;
    if json {
        let value = serde_json::to_value(&health)?;
        emit(&hooks.out, &format!("{}\n", render::json_line(&value)));
    } else {
        emit(
            &hooks.out,
            &format!(
                "{} · {} · HTTP {} · {} ms\n",
                if health.up { "up" } else { "unhealthy" },
                health.url,
                health.status,
                health.latency_ms
            ),
        );
        if !health.up {
            emit(
                &hooks.err,
                "fix: check the daemon's logs, and that --url points at sonde\n",
            );
        }
    }
    Ok(if health.up {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn run_install(a: &InstallArgs, json: bool, hooks: &CliHooks) -> SondeResult<ExitCode> {
    // Absolute, because agents often start servers without the user's PATH.
    let command = std::env::current_exe()?
        .to_str()
        .ok_or_else(|| SondeError::internal("the sonde binary path is not valid UTF-8"))?
        .to_owned();
    let reports = install::run(a.agent, a.dry_run, a.uninstall, &hooks.env, &command)?;
    let failed = reports.iter().any(InstallReport::failed);
    if json {
        let value = json!({ "dry_run": a.dry_run, "agents": reports });
        emit(&hooks.out, &format!("{}\n", render::json_line(&value)));
    } else {
        let mut text = String::new();
        for r in &reports {
            let action = serde_json::to_value(r.action)?;
            text.push_str(&format!(
                "{:<9} {:<13} {}\n",
                r.agent.name(),
                action.as_str().unwrap_or_default().replace('_', " "),
                r.path.display()
            ));
            if let Some(detail) = &r.detail {
                text.push_str(&format!("          {}\n", render::line(detail)));
            }
            if let Some(backup) = &r.backup {
                text.push_str(&format!("          backup: {}\n", backup.display()));
            }
            if a.dry_run
                && let Some(entry) = &r.entry
            {
                for l in entry.lines() {
                    text.push_str(&format!("          + {l}\n"));
                }
            }
        }
        if reports.iter().all(|r| r.action == InstallAction::Skipped) {
            text.push_str("fix: no agent found; name one with --agent, e.g. --agent claude\n");
        }
        emit(&hooks.out, &text);
    }
    Ok(if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

fn run_bench(
    report: &BenchReport,
    output: &std::path::Path,
    json: bool,
    hooks: &CliHooks,
) -> SondeResult<ExitCode> {
    bench::write(report, output)?;
    if json {
        let value = serde_json::to_value(report)?;
        emit(&hooks.out, &format!("{}\n", render::json_line(&value)));
    } else {
        let mut text = String::new();
        for (name, m) in &report.measurements {
            let value = if m.value.is_null() {
                "not measured".to_owned()
            } else {
                format!("{} {}", m.value, m.unit)
            };
            text.push_str(&format!("{name:<20} {value}\n"));
            if let Some(e) = &m.error {
                text.push_str(&format!("{:<20} {}\n", "", render::line(e)));
            }
        }
        text.push_str(&format!(
            "{} · {} build · written to {}\n",
            report.status,
            report.build,
            output.display()
        ));
        emit(&hooks.out, &text);
    }
    Ok(ExitCode::SUCCESS)
}
