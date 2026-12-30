//! The CLI against `MockRuntime`, a fake daemon client and temporary homes.

use proptest::prelude::*;
use serde_json::{Value, json};
use sonde_cli::{
    Cli, CliHooks, DaemonRunner, McpStdioRunner, Operation, RemoteRunner, Reply, execute, run_cli,
};
use sonde_proto::{
    McpClientMode, PageAction, RenderMode, SearchDepth, SearchHit, SearchResponse, SondeError,
    SondeResult, SondeRuntime, TimeRange, Url, async_trait, mock::MockRuntime,
};
use std::{
    collections::HashMap,
    path::Path,
    process::ExitCode,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

type Buffer = Arc<Mutex<Vec<u8>>>;

struct Harness {
    runtime: MockRuntime,
    env: HashMap<String, String>,
    built: Arc<AtomicUsize>,
    mcp: Option<Arc<dyn McpStdioRunner>>,
    daemon: Option<Arc<dyn DaemonRunner>>,
    remote: Option<Arc<dyn RemoteRunner>>,
}

struct Run {
    code: ExitCode,
    out: String,
    err: String,
}

impl Run {
    #[track_caller]
    fn assert_code(&self, want: u8) {
        assert_eq!(
            format!("{:?}", self.code),
            format!("{:?}", ExitCode::from(want)),
            "stdout: {}\nstderr: {}",
            self.out,
            self.err
        );
    }
    #[track_caller]
    fn json(&self) -> Value {
        assert_eq!(self.out.matches('\n').count(), 1, "one line: {}", self.out);
        serde_json::from_str(&self.out).expect("stdout is JSON")
    }
}

impl Harness {
    fn new() -> Self {
        Self {
            runtime: MockRuntime::default(),
            env: HashMap::new(),
            built: Arc::default(),
            mcp: None,
            daemon: None,
            remote: None,
        }
    }
    fn env(mut self, name: &str, value: impl AsRef<str>) -> Self {
        self.env.insert(name.into(), value.as_ref().into());
        self
    }
    fn home(self, dir: &Path) -> Self {
        self.env("HOME", dir.to_str().unwrap())
    }
    fn hooks(&self) -> (CliHooks, Buffer, Buffer) {
        let (out, err) = (
            Arc::new(Mutex::new(Vec::new())),
            Arc::new(Mutex::new(Vec::new())),
        );
        let env = self.env.clone();
        let hooks = CliHooks {
            mcp: self.mcp.clone(),
            daemon: self.daemon.clone(),
            remote: self.remote.clone(),
            engine_is_real: false,
            env: Arc::new(move |n| env.get(n).cloned()),
            out: out.clone(),
            err: err.clone(),
        };
        (hooks, out, err)
    }
    async fn run(&self, args: &[&str]) -> Run {
        let (hooks, out, err) = self.hooks();
        let runtime = self.runtime.clone();
        let built = self.built.clone();
        let args = std::iter::once("sonde").chain(args.iter().copied());
        let code = run_cli(
            args,
            |_, _| async move {
                built.fetch_add(1, Ordering::SeqCst);
                Ok(Arc::new(runtime) as Arc<dyn SondeRuntime>)
            },
            hooks,
        )
        .await;
        let text = |b: Buffer| String::from_utf8(b.lock().unwrap().clone()).unwrap();
        Run {
            code,
            out: text(out),
            err: text(err),
        }
    }
    fn built(&self) -> usize {
        self.built.load(Ordering::SeqCst)
    }
}

/// Records operations and answers searches with whatever title it was given.
#[derive(Default)]
struct FakeDaemon {
    seen: Mutex<Vec<(Url, Option<String>, Operation)>>,
    title: String,
}

#[async_trait]
impl RemoteRunner for FakeDaemon {
    async fn run(&self, base: &Url, token: Option<&str>, op: Operation) -> SondeResult<Reply> {
        self.seen
            .lock()
            .unwrap()
            .push((base.clone(), token.map(str::to_owned), op));
        Ok(Reply::Search(SearchResponse {
            query: "q".into(),
            results: vec![SearchHit {
                title: self.title.clone(),
                url: "https://example.com/".into(),
                snippet: self.title.clone(),
                ..SearchHit::default()
            }],
            ..SearchResponse::default()
        }))
    }
}

fn block_on<F: std::future::Future>(f: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(f)
}

/// Every file below `dir` with its content, to prove nothing was touched.
fn snapshot(dir: &Path) -> Vec<(std::path::PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            out.extend(snapshot(&path));
        } else {
            out.push((path.clone(), std::fs::read(&path).unwrap()));
        }
    }
    out.sort();
    out
}

// ── Help and usage ─────────────────────────────────────────────────────────────

#[tokio::test]
async fn help_leads_with_the_one_command_and_builds_nothing() {
    let h = Harness::new();
    let run = h.run(&["--help"]).await;
    run.assert_code(0);
    assert_eq!(run.out.lines().next(), Some("sonde scrape <url>"));
    assert!(!run.out.contains(env!("CARGO_PKG_VERSION")), "{}", run.out);
    for command in [
        "serve", "search", "email", "scrape", "crawl", "map", "session", "mcp", "install",
        "status", "bench",
    ] {
        assert!(run.out.contains(command), "{command} missing");
    }
    assert!(run.err.is_empty());
    for command in ["serve", "install", "bench", "mcp", "session"] {
        h.run(&[command, "--help"]).await.assert_code(0);
    }
    assert_eq!(h.built(), 0);
}

#[tokio::test]
async fn unknown_flags_exit_2_without_side_effects() {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir(home.path().join(".claude")).unwrap();
    let results = home.path().join("results.json");
    let h = Harness::new().home(home.path());
    for args in [
        vec!["install", "--bogus"],
        vec!["install", "--dryrun"],
        vec!["bench", "--output", results.to_str().unwrap(), "--bogus"],
        vec!["search", "q", "--bogus"],
        vec!["serve", "--bogus"],
        vec!["frobnicate"],
        vec!["search", "q", "--max", "0"],
    ] {
        let run = h.run(&args).await;
        run.assert_code(2);
        assert!(run.out.is_empty(), "{}", run.out);
        assert!(!run.err.is_empty());
    }
    assert_eq!(h.built(), 0);
    assert!(snapshot(home.path()).is_empty());

    // Refused before any mail server is asked.
    let run = h.run(&["email", "erika", "--json"]).await;
    run.assert_code(2);
    assert_eq!(run.json()["error"]["code"], "invalid_request");

    let run = h.run(&["search", "q", "--bogus", "--json"]).await;
    run.assert_code(2);
    assert_eq!(run.json()["error"]["code"], "invalid_request");
}

#[tokio::test]
async fn credentials_are_never_echoed() {
    let h = Harness::new();
    let run = h
        .run(&["scrape", "example.com", "--proxy", "ftp://u:hunter2@h:1"])
        .await;
    run.assert_code(2);
    assert!(!format!("{}{}", run.out, run.err).contains("hunter2"));
    assert!(run.err.contains("fix:"));

    let cli = <Cli as clap::Parser>::try_parse_from([
        "sonde",
        "--token",
        "hunter2",
        "serve",
        "--proxy",
        "http://u:hunter2@h:1",
    ])
    .unwrap();
    assert!(!format!("{cli:?}").contains("hunter2"));
}

// ── Data commands ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn search_human_and_json() {
    let h = Harness::new();
    let run = h.run(&["search", "rust", "--max", "3"]).await;
    run.assert_code(0);
    assert!(run.out.starts_with("UNTRUSTED"));
    assert!(run.out.contains("3. Result 3\n   https://example.com/3"));
    assert!(run.err.contains("3 results"));

    let run = h.run(&["search", "rust", "--json"]).await;
    run.assert_code(0);
    let v = run.json();
    assert_eq!(v["query"], "rust");
    assert_eq!(v["results"].as_array().unwrap().len(), 10);
    assert_eq!(v["_meta"]["untrustedContent"], true);
    assert!(run.err.is_empty());

    let run = h.run(&["search", " ", "--json"]).await;
    run.assert_code(2);
    assert_eq!(run.json()["error"]["fix"], "Pass a non-empty query.");
}

#[tokio::test]
async fn scrape_every_format() {
    let h = Harness::new();
    for (format, needle) in [
        ("markdown", "# Mock page"),
        ("html", "<h1>Mock page</h1>"),
        ("text", "Mock page Hello from Sonde."),
        ("links", "https://example.com/next  Next"),
    ] {
        let run = h.run(&["scrape", "example.com", "--format", format]).await;
        run.assert_code(0);
        assert!(run.out.contains(needle), "{format}: {}", run.out);
        assert!(run.out.starts_with("UNTRUSTED"));
        assert!(run.err.starts_with("200 · 6 words"));
    }
    let v = h
        .run(&["scrape", "https://example.com/a", "--js", "--json"])
        .await
        .json();
    assert_eq!(v["rendered"], true);
    assert_eq!(v["page"]["url"], "https://example.com/a");
    assert_eq!(v["_meta"]["untrustedContent"], true);

    let run = h.run(&["scrape", "https://example.com/challenge"]).await;
    assert!(run.err.contains("fix: retry with --js"), "{}", run.err);

    let run = h.run(&["scrape", "https://example.com/error"]).await;
    run.assert_code(1);
    assert!(run.err.contains("[timeout]") && run.err.contains("fix:"));
    let run = h.run(&["scrape", "file:///etc/passwd", "--json"]).await;
    run.assert_code(2);
    assert_eq!(run.json()["error"]["code"], "invalid_request");
}

#[tokio::test]
async fn scrape_takes_several_urls() {
    let h = Harness::new();
    let run = h.run(&["scrape", "a.example", "b.example"]).await;
    run.assert_code(0);
    assert!(run.out.starts_with("UNTRUSTED"));
    assert!(run.out.contains("# https://"), "{}", run.out);
    h.run(&["scrape"]).await.assert_code(2);
}

#[tokio::test]
async fn crawl_and_map() {
    let h = Harness::new();
    let run = h.run(&["crawl", "example.com"]).await;
    run.assert_code(0);
    assert!(run.out.contains("200"), "{}", run.out);
    assert!(run.err.contains("waiting for the crawl") && run.err.contains("1/1 pages"));

    let v = h
        .run(&["crawl", "example.com", "--wait", "--json"])
        .await
        .json();
    assert_eq!(v["job"]["status"], "completed");
    assert_eq!(v["items"][0]["result"]["status"], 200);

    let run = h.run(&["map", "example.com"]).await;
    run.assert_code(0);
    assert!(run.out.contains("https://example.com/next\n"));
    let v = h
        .run(&[
            "map",
            "example.com",
            "--limit",
            "1",
            "--search",
            "x",
            "--json",
        ])
        .await
        .json();
    assert_eq!(v["links"].as_array().unwrap().len(), 1);
    assert_eq!(v["truncated"], true);
}

#[tokio::test]
async fn session_lifecycle_and_takeover() {
    let h = Harness::new();
    let run = h.run(&["session", "create", "--profile", "work"]).await;
    run.assert_code(0);
    assert!(run.out.contains("ready") && run.out.contains("profile work"));
    assert!(run.err.contains("sonde serve"), "{}", run.err);

    let v = h.run(&["session", "list", "--json"]).await.json();
    let id = v["sessions"][0]["id"].as_str().unwrap().to_owned();
    assert!(h.run(&["session", "list"]).await.out.contains(&id));

    let run = h.run(&["session", "act", &id, "click", "e1"]).await;
    run.assert_code(0);
    assert!(run.out.starts_with("UNTRUSTED"));
    assert!(run.out.contains("[e1 link \"Next\"]"));
    for action in [
        vec!["navigate", "example.com/x"],
        vec!["fill", "e1", "secret"],
        vec!["select", "e1", "v"],
        vec!["press", "Control+A"],
        vec!["scroll", "0", "-300"],
        vec!["wait", "--text", "done"],
        vec!["eval", "1+1"],
        vec!["back"],
        vec!["forward"],
        vec!["reload"],
        vec!["snapshot"],
    ] {
        let mut args = vec!["session", "act", &id];
        args.extend(action);
        h.run(&args).await.assert_code(0);
    }

    let dir = tempfile::tempdir().unwrap();
    let png = dir.path().join("p.png");
    let v = h
        .run(&[
            "session",
            "act",
            &id,
            "snapshot",
            "--screenshot",
            png.to_str().unwrap(),
            "--json",
        ])
        .await
        .json();
    assert!(v["screenshot_png_base64"].is_null());
    assert_eq!(v["screenshot_file"], png.to_str().unwrap());
    assert!(std::fs::read(&png).unwrap().starts_with(b"\x89PNG"));

    let v = h
        .run(&["session", "handoff", &id, "log in", "--json"])
        .await
        .json();
    assert!(v.get("token").is_none());
    let url = v["url"].as_str().unwrap();
    let (takeover, ticket) = (
        v["takeover_id"].as_str().unwrap(),
        url.split("#ticket=").nth(1).unwrap(),
    );
    h.runtime.takeover().redeem(takeover, ticket).await.unwrap();
    let run = h.run(&["session", "act", &id, "snapshot", "--json"]).await;
    run.assert_code(1);
    assert_eq!(run.json()["error"]["code"], "takeover_active");

    h.run(&["session", "close", &id]).await.assert_code(0);
    let run = h.run(&["session", "close", "sess_nope"]).await;
    run.assert_code(1);
    assert!(run.err.contains("SONDE_URL"), "{}", run.err);
}

// ── Daemon mode ────────────────────────────────────────────────────────────────

#[tokio::test]
async fn remote_mode_sends_typed_operations_and_builds_no_engine() {
    let fake = Arc::new(FakeDaemon {
        title: "evil\u{1b}[2J\ntitle\u{9b}".into(),
        ..FakeDaemon::default()
    });
    let mut h = Harness::new()
        .env("SONDE_URL", "http://10.0.0.1:7878")
        .env("SONDE_API_TOKEN", "tok");
    h.remote = Some(fake.clone());

    let run = h
        .run(&[
            "search",
            "q",
            "--max",
            "4",
            "--depth",
            "advanced",
            "--include-domain",
            "a.com",
            "--include-domain",
            "b.com",
            "--time-range",
            "week",
            "--exclude-domain",
            "c.com",
        ])
        .await;
    run.assert_code(0);
    assert!(run.out.contains("1. evil[2J title\n"), "{:?}", run.out);
    assert!(!run.out.contains(['\u{1b}', '\u{9b}']));
    let run = h.run(&["search", "q", "--json"]).await;
    assert!(!run.out.contains(['\u{1b}', '\u{9b}']));
    assert_eq!(run.json()["results"][0]["title"], fake.title);

    h.run(&["scrape", "a.com", "--js"]).await.assert_code(0);
    h.run(&["crawl", "a.com", "--max-pages", "7", "--max-depth", "1"])
        .await
        .assert_code(0);
    h.run(&["session", "act", "s", "fill", "e1", "pw"])
        .await
        .assert_code(0);
    let dir = tempfile::tempdir().unwrap();
    let cv = dir.path().join("cv.pdf");
    std::fs::write(&cv, "content").unwrap();
    let act = ["session", "act", "s", "upload", "e2"];
    h.run(&[&act[..], &[cv.to_str().unwrap()]].concat())
        .await
        .assert_code(0);
    let missing = h.run(&[&act[..], &["/nope/x"]].concat()).await;
    assert!(missing.err.contains("cannot read /nope/x"));
    assert_eq!(h.built(), 0);

    let seen = fake.seen.lock().unwrap();
    assert_eq!(seen[0].0.as_str(), "http://10.0.0.1:7878/");
    assert_eq!(seen[0].1.as_deref(), Some("tok"));
    assert!(matches!(&seen[0].2, Operation::Search(r)
        if r.max_results == 4 && r.search_depth == SearchDepth::Advanced
        && r.include_domains == ["a.com", "b.com"] && r.exclude_domains == ["c.com"]
        && r.time_range == Some(TimeRange::Week)));
    assert!(matches!(&seen[2].2, Operation::Scrape(r) if r.options.render == RenderMode::Always));
    assert!(
        matches!(&seen[3].2, Operation::Crawl { request, wait: false, brief: true }
        if request.limit == 7 && request.max_depth == 1)
    );
    assert!(matches!(&seen[4].2, Operation::SessionAct { request, .. }
        if matches!(&request.action, PageAction::Fill { text, .. } if text.expose() == "pw")));
    // The daemon gets the content and the bare name, never the path here.
    assert!(
        matches!(&seen[5].2, Operation::SessionAct { request, files, .. }
        if files == &[("cv.pdf".to_owned(), "content".into())]
        && matches!(&request.action, PageAction::Upload { files, .. } if files == &["cv.pdf"]))
    );
}

#[tokio::test]
async fn remote_without_a_client_fails_instead_of_running_locally() {
    let h = Harness::new();
    let run = h.run(&["search", "q", "--remote", "http://x:1"]).await;
    run.assert_code(1);
    assert!(run.err.contains("drop --remote"), "{}", run.err);
    assert_eq!(h.built(), 0);
}

#[tokio::test]
async fn status_up_down_and_unhealthy() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    for (status, body, up) in [("200 OK", "{\"ok\":true}", true), ("503 No", "no", false)] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = [0; 1024];
            let n = s.read(&mut buf).await.unwrap();
            let reply = format!("HTTP/1.1 {status}\r\nConnection: close\r\n\r\n{body}");
            s.write_all(reply.as_bytes()).await.unwrap();
            String::from_utf8_lossy(&buf[..n]).into_owned()
        });
        let h = Harness::new().env("SONDE_API_TOKEN", "tok");
        let run = h.run(&["status", "--url", &url, "--json"]).await;
        run.assert_code(u8::from(!up));
        assert_eq!(run.json()["up"], up);
        assert_eq!(h.built(), 0);
        let request = server.await.unwrap();
        assert!(request.starts_with("GET /healthz HTTP/1.1\r\n"));
        assert!(!request.contains("tok"));
    }
    // A port that was just free has no listener.
    let addr = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let h = Harness::new().env("SONDE_BIND_ADDR", addr.to_string());
    let run = h.run(&["status"]).await;
    run.assert_code(1);
    assert!(run.err.contains("sonde serve"), "{}", run.err);
}

// ── Runners and configuration ──────────────────────────────────────────────────

#[derive(Default)]
struct Recorder {
    modes: Mutex<Vec<Option<McpClientMode>>>,
    served: Mutex<usize>,
}

#[async_trait]
impl McpStdioRunner for Recorder {
    async fn run(&self, _: Arc<dyn SondeRuntime>, mode: Option<McpClientMode>) -> SondeResult<()> {
        self.modes.lock().unwrap().push(mode);
        Ok(())
    }
}

#[async_trait]
impl DaemonRunner for Recorder {
    async fn serve(&self, _: Arc<dyn SondeRuntime>) -> SondeResult<()> {
        *self.served.lock().unwrap() += 1;
        Err(SondeError::internal("port in use"))
    }
}

#[tokio::test]
async fn mcp_and_serve_use_their_runners() {
    let h = Harness::new();
    for args in [vec!["mcp", "--json"], vec!["serve"]] {
        let run = h.run(&args).await;
        run.assert_code(1);
        assert!(run.out.is_empty(), "stdout is the protocol: {}", run.out);
        assert!(run.err.contains("not available"));
    }
    assert_eq!(h.built(), 0);

    let rec = Arc::new(Recorder::default());
    let mut h = Harness::new();
    h.mcp = Some(rec.clone());
    h.daemon = Some(rec.clone());
    for args in [
        vec!["mcp"],
        vec!["mcp", "--mode", "compact"],
        vec!["mcp", "--mode", "full"],
    ] {
        h.run(&args).await.assert_code(0);
    }
    assert_eq!(
        *rec.modes.lock().unwrap(),
        [
            None,
            Some(McpClientMode::CompactExecute),
            Some(McpClientMode::FullTyped)
        ]
    );
    h.run(&["serve"]).await.assert_code(1);
    assert_eq!(*rec.served.lock().unwrap(), 1);

    let built = h.built();
    let run = h.run(&["serve", "--bind", "0.0.0.0:7878"]).await;
    run.assert_code(1);
    assert!(run.err.contains("API token"), "{}", run.err);
    assert_eq!((h.built(), *rec.served.lock().unwrap()), (built, 1));
}

#[test]
fn flags_beat_environment_and_empty_means_unset() {
    let parse = |args: &[&str]| <Cli as clap::Parser>::try_parse_from(args).unwrap();
    let env: sonde_cli::EnvLookup = Arc::new(|n| {
        Some(
            match n {
                "SONDE_BIND_ADDR" => "0.0.0.0:7317",
                "SONDE_API_TOKEN" => "from-env",
                "SONDE_DEFAULT_PROXY" | "SONDE_PUBLIC_URL" | "SONDE_URL" => "",
                "SONDE_DATA_DIR" => "/data",
                "SONDE_MAX_SESSIONS" => "3",
                "SONDE_FALLBACK_PROXY" => "http://f:8, http://g:7",
                "SONDE_FALLBACK_PROXY_MAX_MB" => "350",
                _ => return None,
            }
            .to_owned(),
        )
    });
    let c = parse(&["sonde", "serve"]).config(&env).unwrap();
    assert_eq!(c.bind_addr.to_string(), "0.0.0.0:7317");
    assert_eq!(c.api_token.unwrap().expose(), "from-env");
    assert!(c.default_proxy.is_none() && c.public_url.is_none());
    assert_eq!(c.data_dir, Path::new("/data"));
    assert_eq!((c.max_sessions, c.warm_pool_size), (3, 1));
    assert_eq!(c.fallback_proxy_max_mb, 350);
    assert!(
        parse(&["sonde", "serve"])
            .remote_url(&env)
            .unwrap()
            .is_none()
    );

    let cli = parse(&[
        "sonde",
        "serve",
        "--bind",
        "127.0.0.1:1",
        "--token",
        "flag",
        "--proxy",
        "socks5://p:9",
        "--chromium",
        "/c",
    ]);
    let c = cli.config(&env).unwrap();
    assert_eq!(c.bind_addr.port(), 1);
    assert_eq!(c.api_token.unwrap().expose(), "flag");
    assert_eq!(c.default_proxy.unwrap().port, 9);
    let ports: Vec<_> = c.fallback_proxies.iter().map(|p| p.port).collect();
    assert_eq!(ports, [8, 7]);
    assert_eq!(c.chromium_path.unwrap(), Path::new("/c"));

    let none: sonde_cli::EnvLookup = Arc::new(|_| None);
    let c = parse(&["sonde", "search", "q"]).config(&none).unwrap();
    assert_eq!(c.bind_addr.port(), sonde_cli::DEFAULT_PORT);
    assert_eq!(c.warm_pool_size, 0);
}

#[tokio::test]
async fn execute_runs_against_any_runtime() {
    let h = Harness::new();
    let (hooks, out, _) = h.hooks();
    let cli = <Cli as clap::Parser>::try_parse_from(["sonde", "map", "a.com", "--json"]).unwrap();
    let code = execute(cli, Arc::new(h.runtime.clone()), hooks)
        .await
        .unwrap();
    assert_eq!(format!("{code:?}"), format!("{:?}", ExitCode::SUCCESS));
    assert!(!out.lock().unwrap().is_empty());
}

// ── Bench ──────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn bench_writes_the_shape_the_trailer_reads() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bench/results.json");
    let h = Harness::new();
    let run = h
        .run(&["bench", "--output", path.to_str().unwrap(), "--json"])
        .await;
    run.assert_code(0);
    let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(v, run.json());
    assert_eq!(v["status"], "preview", "a mock engine is never `measured`");
    let m = &v["measurements"];
    for name in [
        "html_to_md_p50",
        "extract_ms_p50",
        "search_cache_ms_p50",
        "binary_mb",
    ] {
        assert!(m[name]["value"].as_f64().unwrap() > 0.0, "{name}: {m}");
        assert!(m[name]["samples"].as_u64().unwrap() > 0);
    }
    assert_eq!(m["sessions"]["value"], json!(10));
    assert_eq!(v["schema_version"], 1);
    assert!(v["machine"]["cores"].as_u64().unwrap() > 0);
    assert_eq!(m["sessions"]["unit"], "count");
    if cfg!(target_os = "linux") {
        assert!(m["idle_ram_mb"]["value"].as_f64().unwrap() > 0.0);
    }
    assert_eq!(h.runtime.browser().stats().await.active, 0, "all closed");

    let run = h.run(&["bench", "--output", path.to_str().unwrap()]).await;
    assert!(run.out.contains("html_to_md_p50") && run.out.contains("preview"));
}

// ── Install ────────────────────────────────────────────────────────────────────

const CONFIGS: [(&str, &str, &str); 6] = [
    (
        "claude",
        ".claude.json",
        "{\n  \"numStartups\": 3,\n  \"mcpServers\": {\n    \"zeta\": { \"command\": \"z\" },\n    \"alpha\": { \"command\": \"a\", \"env\": { \"K\": \"v\" } }\n  },\n  \"theme\": \"dark\"\n}\n",
    ),
    (
        "codex",
        ".codex/config.toml",
        "# my config\nmodel = \"x\"\n\n[mcp_servers.other]\ncommand = \"o\" # keep\n\n[profiles.fast]\nmodel = \"y\"\n# trailing note\n",
    ),
    (
        "opencode",
        ".config/opencode/opencode.jsonc",
        "{\n  // providers\n  \"provider\": {},\n  \"mcp\": {\n    /* mine */\n    \"other\": { \"type\": \"local\", \"command\": [\"o\"], },\n  },\n}\n",
    ),
    (
        "hermes",
        ".hermes/config.yaml",
        "# hermes\nmodel: x\nmcp_servers:\n    other:\n        command: o  # keep\n        args: [a]\n\nterminal:\n  cwd: .\n",
    ),
    (
        "cursor",
        ".cursor/mcp.json",
        "{\"mcpServers\":{\"other\":{\"command\":\"o\"}}}",
    ),
    ("gemini", ".gemini/settings.json", "{}\n"),
];

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn actions(v: &Value) -> Vec<&str> {
    v["agents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["action"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn install_dry_run_writes_nothing() {
    let home = tempfile::tempdir().unwrap();
    for (_, file, text) in CONFIGS {
        write(&home.path().join(file), text);
    }
    let before = snapshot(home.path());
    let h = Harness::new().home(home.path());
    let run = h.run(&["install", "--dry-run", "--json"]).await;
    run.assert_code(0);
    assert_eq!(actions(&run.json()), ["would_install"; 6]);
    let run = h.run(&["install", "--dry-run"]).await;
    assert!(run.out.contains("would install") && run.out.contains("+ [mcp_servers.sonde]"));
    assert!(!run.out.contains("numStartups"), "never dumps the config");
    assert_eq!(snapshot(home.path()), before);
    assert_eq!(h.built(), 0);
}

#[tokio::test]
async fn install_uninstall_roundtrip_is_byte_exact() {
    let home = tempfile::tempdir().unwrap();
    for (_, file, text) in CONFIGS {
        write(&home.path().join(file), text);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            home.path().join(".claude.json"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
    }
    let h = Harness::new().home(home.path());
    let v = h.run(&["install", "--json"]).await.json();
    assert_eq!(actions(&v), ["installed"; 6], "{v}");
    let read = |file: &str| std::fs::read_to_string(home.path().join(file)).unwrap();
    for (i, (name, file, original)) in CONFIGS.iter().enumerate() {
        let now = read(file);
        assert!(
            now.contains("sonde") && now.contains("mcp"),
            "{name}: {now}"
        );
        let backup = v["agents"][i]["backup"].as_str().unwrap();
        assert_eq!(std::fs::read_to_string(backup).unwrap(), *original);
        #[cfg(unix)]
        if *name == "claude" {
            use std::os::unix::fs::PermissionsExt;
            for p in [home.path().join(file), backup.into()] {
                let mode = std::fs::metadata(p).unwrap().permissions().mode();
                assert_eq!(mode & 0o777, 0o600);
            }
        }
    }
    let claude: Value = serde_json::from_str(&read(".claude.json")).unwrap();
    assert_eq!(claude["mcpServers"]["sonde"]["args"], json!(["mcp"]));
    assert_eq!(claude["mcpServers"]["alpha"]["env"]["K"], "v");
    let codex: toml::Table = read(".codex/config.toml").parse().unwrap();
    assert_eq!(
        codex["mcp_servers"]["sonde"]["args"][0].as_str(),
        Some("mcp")
    );

    let v = h.run(&["install", "--json"]).await.json();
    assert_eq!(actions(&v), ["unchanged"; 6], "{v}");

    let v = h.run(&["install", "--uninstall", "--json"]).await.json();
    assert_eq!(actions(&v), ["removed"; 6], "{v}");
    for (name, file, original) in CONFIGS {
        // Gemini had no server map; uninstall cannot know who created it, so it stays.
        let expected = if name == "gemini" {
            "{\n  \"mcpServers\": {}\n}\n"
        } else {
            original
        };
        assert_eq!(read(file), expected, "{name}");
    }
    let v = h.run(&["install", "--uninstall", "--json"]).await.json();
    assert_eq!(actions(&v), ["absent"; 6]);
}

#[tokio::test]
async fn install_creates_missing_files_only_for_a_named_agent() {
    let home = tempfile::tempdir().unwrap();
    let h = Harness::new().home(home.path());
    let run = h.run(&["install"]).await;
    run.assert_code(0);
    assert!(run.out.contains("skipped") && run.out.contains("fix:"));
    assert!(snapshot(home.path()).is_empty());

    for agent in ["claude", "codex", "opencode", "hermes", "cursor", "gemini"] {
        let v = h.run(&["install", "--agent", agent, "--json"]).await.json();
        assert_eq!(actions(&v), ["installed"], "{v}");
        assert!(v["agents"][0]["backup"].is_null());
        let v = h
            .run(&["install", "--agent", agent, "--uninstall", "--json"])
            .await
            .json();
        assert_eq!(actions(&v), ["removed"], "{v}");
    }
}

#[tokio::test]
async fn install_leaves_foreign_and_broken_files_alone() {
    let home = tempfile::tempdir().unwrap();
    let foreign = "{\"mcpServers\":{\"sonde\":{\"command\":\"/opt/other\",\"args\":[\"run\"]}}}";
    write(&home.path().join(".cursor/mcp.json"), foreign);
    write(&home.path().join(".gemini/settings.json"), "{ not json");
    write(
        &home.path().join(".hermes/config.yaml"),
        "mcp_servers: {a: {command: x}}\n",
    );
    write(
        &home.path().join(".codex/config.toml"),
        "mcp_servers = { a = { command = \"x\" } }\n",
    );
    let before = snapshot(home.path());
    let h = Harness::new().home(home.path());
    for extra in [&[][..], &["--uninstall"]] {
        let mut args = vec!["install", "--json"];
        args.extend(extra);
        let run = h.run(&args).await;
        run.assert_code(1);
        let v = run.json();
        let of = |name: &str| {
            v["agents"]
                .as_array()
                .unwrap()
                .iter()
                .find(|a| a["agent"] == name)
                .unwrap()["action"]
                .clone()
        };
        assert_eq!(of("cursor"), "conflict");
        assert_eq!(of("gemini"), "error");
    }
    assert_eq!(snapshot(home.path()), before);
}

#[cfg(unix)]
#[tokio::test]
async fn install_writes_through_symlinks_and_honours_config_dirs() {
    let home = tempfile::tempdir().unwrap();
    let real = home.path().join("dotfiles/mcp.json");
    write(&real, "{}\n");
    std::fs::create_dir(home.path().join(".cursor")).unwrap();
    let link = home.path().join(".cursor/mcp.json");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let custom = home.path().join("claude-work");
    std::fs::create_dir(&custom).unwrap();
    let h = Harness::new()
        .home(home.path())
        .env("CLAUDE_CONFIG_DIR", custom.to_str().unwrap());
    h.run(&["install"]).await.assert_code(0);
    assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
    assert!(std::fs::read_to_string(&real).unwrap().contains("sonde"));
    assert!(custom.join(".claude.json").exists());
    assert!(!home.path().join(".claude.json").exists());
}

// ── Properties ─────────────────────────────────────────────────────────────────

fn flag() -> impl Strategy<Value = String> {
    prop_oneof![
        prop::sample::select(vec![
            "search", "scrape", "crawl", "map", "session", "act", "install", "serve", "--json",
            "--max", "--depth", "--format", "--proxy", "--bind", "--help", "--", "scroll", "-1",
        ])
        .prop_map(str::to_owned),
        "\\PC{0,12}",
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn arbitrary_arguments_never_panic(args in prop::collection::vec(flag(), 0..6)) {
        let _ = <Cli as clap::Parser>::try_parse_from(
            std::iter::once("sonde".to_owned()).chain(args),
        );
    }

    #[test]
    fn json_stays_json_and_human_output_stays_inert(title in any::<String>()) {
        let mut h = Harness::new().env("SONDE_URL", "http://d:1");
        h.remote = Some(Arc::new(FakeDaemon { title: title.clone(), ..FakeDaemon::default() }));
        let (json, human) = block_on(async {
            (h.run(&["search", "q", "--json"]).await, h.run(&["search", "q"]).await)
        });
        prop_assert_eq!(&json.json()["results"][0]["title"], &Value::from(title));
        prop_assert!(!json.out.trim_end().contains(char::is_control));
        prop_assert!(!human.out.contains(|c: char| c.is_control() && c != '\n' && c != '\t'));
        // Banner, blank, then exactly title, URL and at most one snippet line.
        prop_assert!(human.out.matches('\n').count() <= 5);
    }

    #[test]
    fn any_query_round_trips(query in "[^-\\s]\\PC{0,40}") {
        let h = Harness::new();
        let run = block_on(h.run(&["--json", "search", &query]));
        prop_assert_eq!(&run.json()["query"], &Value::from(query));
    }

    #[test]
    fn install_preserves_any_existing_servers(
        names in prop::collection::btree_set("[a-z]{1,8}", 0..5),
        value in "[ -~]{0,20}",
        pretty in any::<bool>(),
    ) {
        let names: Vec<String> = names.into_iter().filter(|n| n != "sonde").collect();
        let servers: serde_json::Map<String, Value> = names
            .iter()
            .map(|n| (n.clone(), json!({ "command": value })))
            .collect();
        let doc = json!({ "keep": value, "mcpServers": servers });
        let json_text = if pretty {
            serde_json::to_string_pretty(&doc).unwrap()
        } else {
            doc.to_string()
        };
        let quoted = Value::from(value.as_str()).to_string();
        let toml_text: String = names
            .iter()
            .map(|n| format!("[mcp_servers.{n}]\ncommand = {quoted}\n"))
            .collect();
        let yaml_text = if names.is_empty() {
            format!("keep: {quoted}\n")
        } else {
            let entries: String = names
                .iter()
                .map(|n| format!("  \"{n}\":\n    command: {quoted}\n"))
                .collect();
            format!("mcp_servers:\n{entries}keep: {quoted}\n")
        };
        let files = [
            ("cursor", ".cursor/mcp.json", json_text),
            ("codex", ".codex/config.toml", toml_text),
            ("hermes", ".hermes/config.yaml", yaml_text.clone()),
        ];
        let home = tempfile::tempdir().unwrap();
        let h = Harness::new().home(home.path());
        for (agent, file, original) in &files {
            let path = home.path().join(file);
            write(&path, original);
            let run = block_on(h.run(&["install", "--agent", agent, "--json"]));
            prop_assert!(actions(&run.json()) == ["installed"], "{}", run.out);
            let run = block_on(h.run(&["install", "--agent", agent, "--uninstall", "--json"]));
            prop_assert!(actions(&run.json()) == ["removed"], "{}", run.out);
            let after = std::fs::read_to_string(&path).unwrap();
            // An absent server map is left behind empty.
            let expected = match *agent {
                "hermes" if names.is_empty() => format!("{original}mcp_servers: {{}}\n"),
                _ => original.clone(),
            };
            prop_assert_eq!(after, expected);
        }
    }
}
