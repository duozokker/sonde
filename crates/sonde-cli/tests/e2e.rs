//! The real binary with the real engine, against a site on this machine.
//!
//! Browser tests print `SKIPPED` when no Chromium is installed.

use axum::{Router, response::Html, routing::get};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use sonde_browser::discover_chromium;
use std::{
    process::{Output, Stdio},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, Command},
    time::{sleep, timeout},
};
use tokio_tungstenite::{connect_async, tungstenite::Message};

const TOKEN: &str = "e2e-token-0123456789";
const LIMIT: Duration = Duration::from_secs(60);

const HOME: &str = "<!doctype html><title>Home</title><main><h1>Willkommen</h1>\
    <p>Diese Praxis hat einen langen Absatz, damit die Seite als Inhalt zählt.</p>\
    <a href='/two'>Zwei</a></main>";
const TWO: &str = "<!doctype html><title>Two</title><main><h1>Seite zwei</h1><p>Text.</p></main>";
const APP: &str = "<!doctype html><title>App</title><div id=root></div><script>\
    document.getElementById('root').innerHTML='<h1>Rendered by script</h1>'</script>";
const LOGIN: &str = "<!doctype html><title>Login</title>\
    <input id=code aria-label=Code autofocus style='position:fixed;left:0;top:0;width:300px;height:80px'>";

async fn site() -> String {
    let page = |html: &'static str| get(move || async move { Html(html) });
    let app = Router::new()
        .route("/", page(HOME))
        .route("/two", page(TWO))
        .route("/app", page(APP))
        .route("/login", page(LOGIN))
        .route("/slow", page("<!doctype html><a href=/never>next</a>"))
        .route(
            "/never",
            get(|| async { std::future::pending::<Html<&str>>().await }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await });
    format!("http://{addr}")
}

struct Sonde {
    data: tempfile::TempDir,
    port: u16,
    daemon: Child,
}

fn command(data: &std::path::Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_sonde"));
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("SONDE_") && name != "SONDE_CHROMIUM_PATH" {
            c.env_remove(name);
        }
    }
    c.env("SONDE_DATA_DIR", data)
        .env("SONDE_ALLOW_PRIVATE_EGRESS", "1")
        .env("SONDE_BROWSER_DISPLAY", "headless")
        // Many CI hosts have no user namespaces; the pages here are ours.
        .env("SONDE_CHROMIUM_NO_SANDBOX", "1")
        .kill_on_drop(true);
    c
}

impl Sonde {
    async fn start() -> Self {
        let data = tempfile::tempdir().unwrap();
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = free.local_addr().unwrap().port();
        drop(free);
        let daemon = command(data.path())
            .args(["serve", "--bind", &format!("127.0.0.1:{port}")])
            .env("SONDE_API_TOKEN", TOKEN)
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let sonde = Self { data, port, daemon };
        for _ in 0..600 {
            let status = sonde.cli(&["status", "--url", &sonde.url("")]).await;
            if status.status.success() {
                return sonde;
            }
            sleep(Duration::from_millis(100)).await;
        }
        panic!("the daemon did not start");
    }
    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }
    async fn cli(&self, args: &[&str]) -> Output {
        let run = command(self.data.path()).args(args).output();
        timeout(LIMIT, run).await.expect("in time").unwrap()
    }
    /// `sonde --json --remote <daemon> …`
    async fn remote(&self, args: &[&str]) -> Value {
        let url = self.url("");
        let base = ["--json", "--remote", &url, "--token", TOKEN];
        ok(self.cli(&[&base, args].concat()).await)
    }
    /// Raw HTTP, so no client library papers over a wrong response.
    async fn http(&self, method: &str, path: &str, head: &[(&str, &str)], body: &Value) -> Reply {
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", self.port))
            .await
            .unwrap();
        let body = if body.is_null() {
            String::new()
        } else {
            body.to_string()
        };
        let mut request = format!(
            "{method} {path} HTTP/1.0\r\nhost: 127.0.0.1:{}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n",
            self.port,
            body.len()
        );
        for (k, v) in head {
            request.push_str(&format!("{k}: {v}\r\n"));
        }
        request.push_str(&format!("\r\n{body}"));
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut raw = Vec::new();
        let read = tokio::io::AsyncReadExt::read_to_end(&mut stream, &mut raw);
        timeout(LIMIT, read).await.expect("in time").unwrap();
        let text = String::from_utf8(raw).unwrap();
        let (head, body) = text.split_once("\r\n\r\n").unwrap();
        Reply {
            status: head.split(' ').nth(1).unwrap().parse().unwrap(),
            body: body.to_owned(),
        }
    }
    async fn post(&self, path: &str, body: Value) -> Value {
        let auth = format!("Bearer {TOKEN}");
        let reply = self
            .http("POST", path, &[("authorization", &auth)], &body)
            .await;
        assert!(
            reply.status < 300,
            "{path}: {} {}",
            reply.status,
            reply.body
        );
        reply.json()
    }
    async fn stop(mut self) {
        let pid = self.daemon.id().unwrap().to_string();
        assert!(
            std::process::Command::new("kill")
                .args(["-TERM", &pid])
                .status()
                .unwrap()
                .success()
        );
        let status = timeout(LIMIT, self.daemon.wait()).await.expect("stops");
        assert!(status.unwrap().success(), "a clean exit on SIGTERM");
        let runs = std::fs::read_dir(self.data.path().join("browser/run")).unwrap();
        assert_eq!(runs.count(), 0, "nothing left behind");
    }
}

struct Reply {
    status: u16,
    body: String,
}
impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|e| panic!("{e}: {}", self.body))
    }
}

#[track_caller]
fn ok(out: Output) -> Value {
    let (stdout, stderr) = (
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert!(out.status.success(), "stdout: {stdout}\nstderr: {stderr}");
    serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{e}: {stdout}"))
}

fn no_chromium() -> bool {
    let missing = discover_chromium(None).is_err();
    if missing {
        eprintln!("SKIPPED: no Chromium");
    }
    missing
}

#[tokio::test]
async fn cli_works_alone_and_through_the_daemon() {
    let site = site().await;
    let s = Sonde::start().await;
    let scrape = ["scrape", &site];
    let remote = s.remote(&scrape).await;
    let markdown = remote["page"]["markdown"].as_str().unwrap();
    assert!(markdown.contains("# Willkommen"), "{markdown}");
    // Same data directory, daemon still running.
    let local = ok(s.cli(&[&["--json"], &scrape[..]].concat()).await);
    assert_eq!(local["page"]["markdown"], remote["page"]["markdown"]);

    let crawl = s.remote(&["crawl", &site, "--wait"]).await;
    let text = crawl.to_string();
    assert!(
        text.contains("Willkommen") && text.contains("Seite zwei"),
        "{text}"
    );
    let map = s.remote(&["map", &site]).await;
    assert!(map.to_string().contains("/two"), "{map}");

    let refused = s
        .cli(&["--json", "--remote", &s.url(""), "scrape", &site])
        .await;
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stdout).contains("unauthorized"));
    s.stop().await;
}

#[tokio::test]
async fn private_addresses_are_refused_by_default() {
    let site = site().await;
    let data = tempfile::tempdir().unwrap();
    let mut c = command(data.path());
    c.env_remove("SONDE_ALLOW_PRIVATE_EGRESS");
    let out = c.args(["--json", "scrape", &site]).output().await.unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("egress_blocked"));
}

#[tokio::test]
async fn mcp_over_http_accepts_the_token_and_over_stdio_runs_a_script() {
    let site = site().await;
    let s = Sonde::start().await;
    let hello = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
        "protocolVersion": "2025-11-25", "capabilities": {},
        "clientInfo": {"name": "claude-code", "version": "1"}}});
    let auth = format!("Bearer {TOKEN}");
    let reply = s
        .http("POST", "/mcp", &[("authorization", &auth)], &hello)
        .await;
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(reply.json()["result"]["protocolVersion"], "2025-11-25");
    assert_eq!(s.http("POST", "/mcp", &[], &hello).await.status, 401);

    // Next to the daemon, on its data directory.
    let mut mcp = command(s.data.path())
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = mcp.stdin.take().unwrap();
    let mut lines = BufReader::new(mcp.stdout.take().unwrap()).lines();
    let code = format!(
        "const p = await sonde.scrape({{url: {site:?}}}); return p.markdown.includes('Willkommen');"
    );
    let call = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {"name": "sonde_execute", "arguments": {"code": code}}});
    let ready = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    for message in [&hello, &ready, &call] {
        let line = format!("{message}\n");
        stdin.write_all(line.as_bytes()).await.unwrap();
    }
    let answer = loop {
        let line = timeout(LIMIT, lines.next_line()).await.expect("in time");
        let v: Value = serde_json::from_str(&line.unwrap().expect("an answer")).unwrap();
        if v["id"] == 2 {
            break v;
        }
    };
    assert_ne!(answer["result"]["isError"], true, "{answer}");
    assert!(answer.to_string().contains("true"), "{answer}");
    drop(stdin);
    let ended = timeout(LIMIT, mcp.wait()).await.expect("ends with stdin");
    assert!(ended.unwrap().success());
    s.stop().await;
}

#[tokio::test]
async fn pages_that_need_scripts_are_rendered() {
    if no_chromium() {
        return;
    }
    let site = site().await;
    let data = tempfile::tempdir().unwrap();
    let out = command(data.path())
        .args(["--json", "scrape", &format!("{site}/app"), "--js"])
        .output();
    let page = ok(timeout(LIMIT, out).await.expect("in time").unwrap());
    assert_eq!(page["rendered"], true);
    assert!(
        page["page"]["markdown"]
            .as_str()
            .unwrap()
            .contains("Rendered by script")
    );
}

/// The whole promise: an agent drives over CDP, a human takes over through the link and
/// types, the agent is locked out meanwhile and continues afterwards.
#[tokio::test]
async fn a_human_takes_over_and_hands_back() {
    if no_chromium() {
        return;
    }
    let site = site().await;
    let s = Sonde::start().await;
    let session = s.post("/v1/sessions", json!({ "keepAlive": true })).await;
    let id = session["id"].as_str().unwrap();

    // Exactly what `connectOverCDP(session.connectUrl)` does: no header.
    let connect = session["connectUrl"].as_str().unwrap();
    let (mut agent, _) = connect_async(connect).await.expect("agent connects");
    let ask = json!({"id": 1, "method": "Browser.getVersion"});
    agent.send(Message::text(ask.to_string())).await.unwrap();
    let version = agent.next().await.unwrap().unwrap().to_string();
    assert!(version.contains("Chrome"), "{version}");

    let act = format!("/v1/sessions/{id}/act");
    let login = json!({"action": "navigate", "url": format!("{site}/login")});
    assert_eq!(s.post(&act, login).await["title"], "Login");

    let auth = format!("Bearer {TOKEN}");
    let handoff = format!("/v1/sessions/{id}/takeover");
    let link = s.post(&handoff, json!({"reason": "2FA"})).await["url"]
        .as_str()
        .unwrap()
        .to_owned();
    let (page, ticket) = link.split_once("#ticket=").unwrap();
    let path = page.strip_prefix(&s.url("")).expect("on this server");
    let html = s.http("GET", path, &[], &Value::Null).await;
    assert_eq!(html.status, 200);
    assert!(html.body.contains("Return to Agent"), "the real page");

    // What the page's script does.
    let (mut human, _) = connect_async(format!("ws://127.0.0.1:{}{path}/ws", s.port))
        .await
        .expect("the page's socket");
    let redeem = json!({"type": "redeem", "ticket": ticket});
    human.send(Message::text(redeem.to_string())).await.unwrap();
    let granted: Value = match human.next().await.unwrap().unwrap() {
        Message::Text(t) => serde_json::from_str(&t).unwrap(),
        other => panic!("{other:?}"),
    };
    assert_eq!(granted["type"], "granted", "{granted}");
    let frame = async {
        loop {
            if let Message::Binary(b) = human.next().await.unwrap().unwrap() {
                break b;
            }
        }
    };
    let frame = timeout(LIMIT, frame)
        .await
        .expect("a frame of a static page");
    assert_eq!(&frame[16..18], [0xff, 0xd8], "JPEG after the header");

    // The agent's socket is cut and it cannot come back.
    let cut = async {
        loop {
            match agent.next().await {
                None | Some(Err(_) | Ok(Message::Close(_))) => break,
                Some(Ok(_)) => {}
            }
        }
    };
    timeout(LIMIT, cut).await.expect("agent cut off");
    assert!(connect_async(connect).await.is_err());

    for event in [
        json!({"type": "mouse_down", "x": 50, "y": 40, "button": "left", "click_count": 1}),
        json!({"type": "mouse_up", "x": 50, "y": 40, "button": "left", "click_count": 1}),
        json!({"type": "text", "text": "123456"}),
    ] {
        let input = json!({"type": "input", "event": event});
        human.send(Message::text(input.to_string())).await.unwrap();
    }
    let finish = json!({"type": "finish", "note": "done"});
    human.send(Message::text(finish.to_string())).await.unwrap();
    let ended = async {
        loop {
            match human.next().await {
                Some(Ok(Message::Text(t))) if t.contains("ended") => break,
                Some(Ok(Message::Text(t))) => panic!("{t}"),
                Some(Ok(_)) => {}
                other => panic!("{other:?}"),
            }
        }
    };
    timeout(LIMIT, ended).await.expect("handed back");

    let look = json!({"action": "evaluate", "expression": "document.querySelector('#code').value"});
    assert_eq!(s.post(&act, look).await["eval_result"], "123456");
    assert!(
        connect_async(connect).await.is_err(),
        "the takeover ended it"
    );
    let head = [("authorization", auth.as_str())];
    let path = format!("/v1/sessions/{id}");
    let session = s.http("GET", &path, &head, &Value::Null).await.json();
    let connect = session["connectUrl"].as_str().unwrap();
    connect_async(connect).await.expect("agent is back");
    s.stop().await;
}

/// Without a daemon the link has to lead to the `sonde mcp` process itself.
#[tokio::test]
async fn stdio_mcp_serves_its_own_takeover_links() {
    if no_chromium() {
        return;
    }
    let data = tempfile::tempdir().unwrap();
    let mut mcp = command(data.path())
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = mcp.stdin.take().unwrap();
    let mut lines = BufReader::new(mcp.stdout.take().unwrap()).lines();
    let code = "const s = await sonde.session.create({}); \
        const t = await sonde.handoff(s.session_id, {reason: '2FA'}); return t;";
    for message in [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-11-25", "capabilities": {},
            "clientInfo": {"name": "claude-code", "version": "1"}}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"name": "sonde_execute", "arguments": {"code": code}}}),
    ] {
        let line = format!("{message}\n");
        stdin.write_all(line.as_bytes()).await.unwrap();
    }
    let answer = loop {
        let line = timeout(LIMIT, lines.next_line()).await.expect("in time");
        let line = line.unwrap().expect("an answer");
        if serde_json::from_str::<Value>(&line).unwrap()["id"] == 2 {
            break line;
        }
    };
    let start = answer
        .find("http://127.0.0.1:")
        .unwrap_or_else(|| panic!("{answer}"));
    let link: String = answer[start..]
        .chars()
        .take_while(|c| !matches!(c, '"' | '\\' | ' ' | '\n'))
        .collect();
    let (page, ticket) = link.split_once("#ticket=").unwrap();
    let socket = format!("{}/ws", page.replacen("http", "ws", 1));
    let (mut human, _) = connect_async(socket).await.expect("the page's socket");
    let redeem = json!({"type": "redeem", "ticket": ticket});
    human.send(Message::text(redeem.to_string())).await.unwrap();
    let granted = human.next().await.unwrap().unwrap().to_string();
    assert!(granted.contains("granted"), "{granted}");

    // The rest of the gateway is closed to others on this machine.
    let origin = page.split("/takeover/").next().unwrap();
    let list = command(data.path())
        .args(["--json", "--remote", origin, "session", "list"])
        .output();
    let list = timeout(LIMIT, list).await.expect("in time").unwrap();
    assert!(String::from_utf8_lossy(&list.stdout).contains("unauthorized"));
    drop(stdin);
    timeout(LIMIT, mcp.wait())
        .await
        .expect("ends with stdin")
        .unwrap();
}

/// With `SONDE_URL` set, `sonde mcp` is a window onto the daemon.
#[tokio::test]
async fn stdio_mcp_relays_to_a_daemon() {
    let site = site().await;
    let s = Sonde::start().await;
    let own_data = tempfile::tempdir().unwrap();
    let mut mcp = command(own_data.path())
        .arg("mcp")
        .env("SONDE_URL", s.url(""))
        .env("SONDE_API_TOKEN", TOKEN)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = mcp.stdin.take().unwrap();
    let mut lines = BufReader::new(mcp.stdout.take().unwrap()).lines();
    let meta = json!({"io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": {"name": "claude-code", "version": "1"},
        "io.modelcontextprotocol/clientCapabilities": {}});
    let code =
        format!("const c = await sonde.crawl({site:?}, {{wait_ms: 20000}}); return c.job_id;");
    let call = |id: u32| {
        json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": "sonde_execute", "arguments": {"code": code}}})
    };
    let mut modern = call(3);
    modern["params"]["_meta"] = meta;
    for message in [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-11-25", "capabilities": {},
            "clientInfo": {"name": "claude-code", "version": "1"}}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        call(2),
        modern,
    ] {
        let line = format!("{message}\n");
        stdin.write_all(line.as_bytes()).await.unwrap();
    }
    let mut seen = std::collections::HashMap::new();
    while seen.len() < 3 {
        let line = timeout(LIMIT, lines.next_line()).await.expect("in time");
        let v: Value = serde_json::from_str(&line.unwrap().expect("an answer")).unwrap();
        seen.insert(v["id"].as_u64().unwrap(), v);
    }
    assert_eq!(seen[&1]["result"]["protocolVersion"], "2025-11-25");
    for id in [2, 3] {
        let text = seen[&id].to_string();
        let start = text.find("crawl_").unwrap_or_else(|| panic!("{text}"));
        let job: String = text[start..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        // The job is the daemon's, not one of this process.
        let auth = format!("Bearer {TOKEN}");
        let path = format!("/api/crawl/{job}");
        let found = s
            .http("GET", &path, &[("authorization", &auth)], &Value::Null)
            .await;
        assert_eq!(found.status, 200, "{job}");
    }
    assert!(
        !own_data.path().join("crawl.db").exists(),
        "no engine of its own"
    );
    drop(stdin);
    let ended = timeout(LIMIT, mcp.wait()).await.expect("ends with stdin");
    assert!(ended.unwrap().success());
    s.stop().await;
}

#[tokio::test]
async fn interrupting_a_crawl_cancels_it_for_the_daemon_too() {
    let site = site().await;
    let s = Sonde::start().await;
    let crawl = command(s.data.path())
        .args(["crawl", &format!("{site}/slow")])
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let db = s.data.path().join("crawl.db");
    let ask = |sql: &str| -> Option<String> {
        let db = rusqlite::Connection::open(&db).ok()?;
        db.query_row(sql, [], |row| row.get(0)).ok()
    };
    // The start page is done and the one that never answers is being fetched.
    let begun = async {
        while ask("SELECT id FROM crawl_jobs WHERE completed = 1").is_none() {
            sleep(Duration::from_millis(100)).await;
        }
    };
    timeout(LIMIT, begun).await.expect("started");
    let id = ask("SELECT id FROM crawl_jobs").unwrap();
    let pid = crawl.id().unwrap().to_string();
    let killed = std::process::Command::new("kill")
        .args(["-INT", &pid])
        .status();
    assert!(killed.unwrap().success());
    let out = timeout(LIMIT, crawl.wait_with_output())
        .await
        .expect("ends");
    assert_eq!(out.unwrap().status.code(), Some(130));
    let auth = format!("Bearer {TOKEN}");
    let auth = [("authorization", auth.as_str())];
    let path = format!("/api/crawl/{id}");
    let job = s.http("GET", &path, &auth, &Value::Null).await;
    assert_eq!(job.json()["status"], "cancelled", "{}", job.body);
    s.stop().await;
}

#[test]
fn documents_are_converted_by_a_process_of_their_own() {
    use std::io::Write;
    let mut worker = std::process::Command::new(env!("CARGO_BIN_EXE_sonde"))
        .arg(sonde_extract::WORKER_ARGUMENT)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = worker.stdin.take().unwrap();
    stdin.write_all(b"%PDF-1.4 and then nothing").unwrap();
    drop(stdin);
    let said = worker.wait_with_output().unwrap();
    assert!(said.status.success());
    let said: Value = serde_json::from_slice(&said.stdout).unwrap();
    assert_eq!(said["Done"]["Err"]["message"], "the PDF is damaged");
}

/// Children of `parent` that were started with `argument`.
fn workers(parent: u32, argument: &str) -> Vec<u32> {
    let ps = std::process::Command::new("ps")
        .args(["-axww", "-o", "pid=,ppid=,command="])
        .output()
        .unwrap();
    String::from_utf8_lossy(&ps.stdout)
        .lines()
        .filter(|line| line.ends_with(argument))
        .filter_map(|line| {
            let mut fields = line.split_whitespace().map(str::parse::<u32>);
            let pid = fields.next()?.ok()?;
            (fields.next()?.ok()? == parent).then_some(pid)
        })
        .collect()
}

/// A stopped process stands for one that is busy with something nobody can interrupt.
#[tokio::test]
async fn programs_that_get_stuck_are_ended_and_leave_room_for_others() {
    let site = site().await;
    let s = Sonde::start().await;
    let daemon = s.daemon.id().unwrap();
    let auth = format!("Bearer {TOKEN}");
    let run = async |code: &str| {
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
            "name": "sonde_execute", "arguments": {"code": code, "timeout_ms": 5000}}});
        let head = [
            ("authorization", auth.as_str()),
            ("mcp-protocol-version", "2025-11-25"),
        ];
        s.http("POST", "/mcp", &head, &call).await.json()["result"].take()
    };
    let waits = format!("return await sonde.scrape({:?})", format!("{site}/never"));
    // As many as may run at once.
    let batch = futures_util::future::join_all((0..4).map(|_| run(&waits)));
    let stop = async {
        let mut stopped = Vec::new();
        while stopped.len() < 4 {
            sleep(Duration::from_millis(20)).await;
            for pid in workers(daemon, sonde_mcp::WORKER_ARGUMENT) {
                if stopped.contains(&pid) {
                    continue;
                }
                // Out of memory, the kernel should pick this one and not the server. The process
                // says so itself, a moment after it is there.
                #[cfg(target_os = "linux")]
                {
                    let score = format!("/proc/{pid}/oom_score_adj");
                    let read = || std::fs::read_to_string(&score).unwrap();
                    for _ in 0..100 {
                        if read().trim() == "1000" {
                            break;
                        }
                        sleep(Duration::from_millis(20)).await;
                    }
                    assert_eq!(read().trim(), "1000");
                }
                let stop = std::process::Command::new("kill")
                    .args(["-STOP", &pid.to_string()])
                    .status();
                assert!(stop.unwrap().success());
                stopped.push(pid);
            }
        }
    };
    let (answers, ()) = timeout(LIMIT, async { tokio::join!(batch, stop) })
        .await
        .expect("every program ends");
    for answer in &answers {
        assert_eq!(answer["isError"], true, "{answer}");
        assert!(answer.to_string().contains("timeout"), "{answer}");
    }
    let fine = run("return 6 * 7").await;
    assert!(fine.to_string().contains("42"), "{fine}");
    assert!(workers(daemon, sonde_mcp::WORKER_ARGUMENT).is_empty());
    s.stop().await;
}
