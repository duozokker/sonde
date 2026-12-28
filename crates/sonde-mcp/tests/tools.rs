//! Tool results: scripts, framing, offloading, long-running work and errors.

mod common;
use common::*;

use serde_json::{Value, json};
use sonde_mcp::*;
use sonde_proto::{mock::PAGE_MARKDOWN, *};
use std::{collections::HashMap, time::Instant};

#[tokio::test]
async fn script_searches_and_scrapes() {
    let f = fixture();
    let got = f
        .js(r#"
        const { results } = await sonde.search("rust", { max_results: 3 });
        const pages = await Promise.all(results.map(r => sonde.scrape(r.url)));
        console.log("scraped", pages.length);
        return pages.map((p, i) => ({ title: results[i].title, url: p.url, md: p.markdown }));
    "#)
        .await;
    assert_eq!(got.as_array().unwrap().len(), 3);
    assert_eq!(
        got[0],
        json!({ "title": "Result 1", "url": "https://example.com/1", "md": PAGE_MARKDOWN })
    );
}

#[tokio::test]
async fn script_reaches_the_whole_api() {
    let f = fixture();
    let got = f.js(r#"
        const s = await sonde.session.create({ timeout_secs: 600 });
        const page = await sonde.session.act(s.session_id, { action: "navigate", url: "https://example.com/a" });
        const h = await sonde.handoff(s.session_id, { reason: "2FA" });
        const waited = await sonde.handoff({ takeover_id: h.takeover_id, wait_ms: 0 });
        const map = await sonde.map("https://example.com/");
        const crawl = await sonde.crawl("https://example.com/", { limit: 2 });
        const more = await sonde.crawl({ job_id: crawl.job_id });
        const listed = (await sonde.session.list()).sessions.length;
        const closed = await sonde.session.close(s.session_id);
        const status = await sonde.status();
        return { page: page.url, url: h.url, waited: waited.state, links: map.links.length,
                 crawl: crawl.state, same: more.job_id === crawl.job_id, md: crawl.pages[0].markdown.length,
                 listed, closed: closed.state, status: status.status };
    "#).await;
    assert!(got["url"].as_str().unwrap().contains("/takeover/"));
    let want = json!({ "page": "https://example.com/a", "url": got["url"], "waited": "running", "links": 2,
        "crawl": "completed", "same": true, "md": PAGE_MARKDOWN.len(), "listed": 1, "closed": "closed", "status": "ok" });
    assert_eq!(got, want);
}

#[tokio::test]
async fn script_has_no_ambient_access() {
    let f = fixture();
    for probe in [
        "return typeof fetch",
        "return typeof process",
        "return typeof Bun",
        "return typeof Deno",
        "return typeof WebSocket",
        "return typeof XMLHttpRequest",
        "return typeof eval",
        "return typeof globalThis.process",
    ] {
        let got = f.tool("sonde_execute", json!({ "code": probe })).await;
        let result = &got["structuredContent"]["result"];
        assert!(
            got["isError"] == true || result == "undefined",
            "{probe}: {got}"
        );
    }
    for attack in [
        "return require('fs').readFileSync('/etc/passwd')",
        "return (await import('node:fs')).readFileSync('/etc/passwd')",
        "return Function('return process')().env",
        "return ({}).constructor.constructor('return process')().env",
        "return (await sonde.read('../../etc/passwd')).text",
        "return (await sonde.read('/etc/passwd')).text",
        "return (await sonde.scrape('file:///etc/passwd')).markdown",
        "return (await sonde.scrape('http://127.0.0.1/')).markdown",
        "return (await sonde.scrape('http://169.254.169.254/latest/meta-data')).markdown",
        "const s = await sonde.session.create(); return sonde.session.act(s.session_id, {action:'navigate', url:'http://10.0.0.1/'})",
    ] {
        let got = f.tool("sonde_execute", json!({ "code": attack })).await;
        assert_eq!(got["isError"], true, "{attack}: {got}");
    }
}

#[tokio::test]
async fn script_limits_stop_it_with_a_fix() {
    let f = fixture();
    let small = ScriptLimits {
        timeout_ms: 1_500,
        max_steps: 50_000,
        max_result_bytes: 1_000,
        max_log_bytes: 500,
        max_calls: 3,
        ..ScriptLimits::default()
    };
    let server = f.server.clone().with_script_limits(small);
    let run = async |code: &str| {
        let msg = modern(
            "claude-code",
            "tools/call",
            json!({ "name": "sonde_execute", "arguments": { "code": code } }),
        );
        let msg = parse_message(msg.to_string().as_bytes()).unwrap();
        server
            .handle(&Connection::new(Transport::Stdio), msg)
            .await
            .unwrap()["result"]
            .clone()
    };
    for (code, kind) in [
        ("while (true) {}", "StepExceeded"),
        ("return 'x'.repeat(5000)", "ResultLimitExceeded"),
        ("await new Promise(() => {}); return 1", ""),
        (
            "for (let i = 0; i < 4; i++) await sonde.search('x'); return 1",
            "a program may make 3 sonde calls",
        ),
        ("return (", "ParseError"),
        ("return nope", "nope"),
    ] {
        let started = Instant::now();
        let got = run(code).await;
        assert_eq!(got["isError"], true, "{code}: {got}");
        assert!(text(&got).contains(kind), "{code}: {}", text(&got));
        assert!(text(&got).contains("\nfix: "), "{code}");
        assert!(started.elapsed().as_secs() < 20, "{code}");
    }
    let got = run("for (let i = 0; i < 200; i++) console.log('line ' + i); return 1").await;
    assert_eq!(got["isError"], false, "{got}");
    assert_eq!(got["structuredContent"]["logs_truncated"], true);
    assert!(got["structuredContent"]["logs"].to_string().len() < 5_000);
}

#[tokio::test]
async fn script_errors_are_catchable_and_report_what_is_left() {
    let f = fixture();
    let got = f.js("try { await sonde.scrape('https://example.com/error') } catch (e) { return { code: e.code, fix: e.fix, retryable: e.retryable } }").await;
    assert_eq!(
        (&got["code"], &got["retryable"]),
        (&json!("timeout"), &json!(true))
    );
    assert!(!got["fix"].as_str().unwrap().is_empty());
    let got = f
        .js("try { await sonde.email('erika') } catch (e) { return e.code }")
        .await;
    assert_eq!(got, "invalid_request");

    let got = f
        .tool(
            "sonde_execute",
            json!({ "code": "await sonde.session.create(); throw new Error('boom')" }),
        )
        .await;
    assert_eq!(got["isError"], true);
    let open = f.runtime.browser().list().await.unwrap();
    assert_eq!(got["structuredContent"]["created"][0]["id"], open[0].id);
    assert!(text(&got).contains(&open[0].id) && text(&got).contains("boom"));
    assert!(
        text(&got).starts_with(UNTRUSTED_PREFIX),
        "a thrown message can quote a page"
    );
}

#[tokio::test]
async fn script_memory_is_capped() {
    let mut f = fixture();
    f.server = f.server.with_script_limits(ScriptLimits {
        max_heap_bytes: 2 * 1024 * 1024,
        ..ScriptLimits::default()
    });
    let code = "const a = []; for (let i = 0; i < 10000; i++) a.push('abcdefgh'.repeat(100) + i); return a.length";
    let got = f.tool("sonde_execute", json!({ "code": code })).await;
    assert_eq!(got["isError"], true);
    assert!(text(&got).contains("MemoryLimitExceeded"), "{}", text(&got));
}

/// The interpreter cannot interrupt one regex match; the call must return anyway.
#[tokio::test]
async fn a_runaway_regex_does_not_hold_the_call() {
    let f = fixture();
    let started = Instant::now();
    let code = "return /(a|a)*b/.test('a'.repeat(27))";
    let got = f
        .tool("sonde_execute", json!({ "code": code, "timeout_ms": 1000 }))
        .await;
    eprintln!("regex call took {:?}: {}", started.elapsed(), text(&got));
    assert!(started.elapsed().as_secs() < 10, "{:?}", started.elapsed());
}

fn assert_framed(result: &Value) {
    assert!(text(result).starts_with(UNTRUSTED_PREFIX), "{result}");
    assert_eq!(result["_meta"]["untrustedContent"], true);
    assert_eq!(result["structuredContent"]["_untrusted"], UNTRUSTED_PREFIX);
}

#[tokio::test]
async fn web_data_is_framed_and_own_data_is_not() {
    let f = fixture();
    let id =
        f.tool("sonde_session", json!({ "op": "create" })).await["structuredContent"]["session_id"]
            .clone();
    let url = "https://example.com/";
    for got in [
        f.tool("sonde_search", json!({ "query": "x" })).await,
        f.tool("sonde_scrape", json!({ "url": url })).await,
        f.tool("sonde_execute", json!({ "code": "return 1" })).await,
        f.tool(
            "sonde_session",
            json!({ "op": "act", "session_id": id, "action": "snapshot" }),
        )
        .await,
        f.tool_as("opencode", "sonde_crawl", json!({ "url": url }))
            .await,
        f.tool_as("opencode", "sonde_map", json!({ "url": url }))
            .await,
        f.tool_as(
            "opencode",
            "sonde_session_act",
            json!({ "session_id": id, "action": "snapshot" }),
        )
        .await,
    ] {
        assert_eq!(got["isError"], false, "{got}");
        assert_framed(&got);
    }
    for got in [
        f.tool("sonde_status", json!({})).await,
        f.tool("sonde_session", json!({ "op": "list" })).await,
        f.tool("sonde_session", json!({ "op": "close", "session_id": id }))
            .await,
    ] {
        assert!(!got.to_string().contains("UNTRUSTED"), "{got}");
        assert!(got["_meta"].get("untrustedContent").is_none());
    }
}

#[tokio::test]
async fn large_output_goes_to_a_file() {
    let f = fixture();
    let page = "0123456789abcdef".repeat(1_000);
    let got = f
        .tool(
            "sonde_execute",
            json!({ "code": "return '0123456789abcdef'.repeat(1000)" }),
        )
        .await;
    assert_framed(&got);
    let s = &got["structuredContent"];
    assert!(got.to_string().len() < 5_000);
    assert!(!text(&got).contains(&page));
    let file = s["file"].as_str().unwrap();
    assert!(file.starts_with("offload/") && file.ends_with(".txt"));
    let stored = std::fs::read_to_string(f.dir.path().join(file)).unwrap();
    assert_eq!(s["bytes"], stored.len());
    assert!(stored.starts_with(UNTRUSTED_PREFIX) && stored.contains(&page));
    assert!(page.starts_with(&s["preview"].as_str().unwrap()["{\"result\":\"".len()..]));
    assert!(
        s["hint"]
            .as_str()
            .unwrap()
            .contains(f.dir.path().to_str().unwrap()),
        "stdio shows the path"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(f.dir.path().join(file))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    let left: Vec<_> = std::fs::read_dir(f.dir.path().join("offload"))
        .unwrap()
        .collect();
    assert_eq!(left.len(), 1, "no temporary file remains");

    // It can be read back in parts from a script, and whole as a resource.
    let code = format!(
        "let out = '', offset = 0; while (offset !== undefined) {{ const p = await sonde.read('{file}', {{ offset, limit: 3000 }}); out += p.text; offset = p.next_offset; }} return out.length"
    );
    assert_eq!(f.js(&code).await, stored.len());
    let uri = file.replace("offload/", OFFLOAD_URI_PREFIX);
    let read = f.ask("x", "resources/read", json!({ "uri": uri })).await;
    assert_eq!(read["result"]["contents"][0]["text"], stored);
    assert_eq!(read["result"]["_meta"]["untrustedContent"], true);

    // A remote client is not told where the server keeps its files.
    let msg = modern(
        "x",
        "tools/call",
        json!({ "name": "sonde_execute", "arguments": { "code": "return 'y'.repeat(9000)" } }),
    );
    let got = f.send(&Connection::new(Transport::Http), msg).await;
    assert!(got["result"]["structuredContent"]["file"].is_string());
    assert!(!got.to_string().contains(f.dir.path().to_str().unwrap()));

    // Small results stay inline.
    let got = f
        .tool("sonde_scrape", json!({ "url": "https://example.com/" }))
        .await;
    assert!(got["structuredContent"]["file"].is_null() && text(&got).contains("Hello from Sonde."));
}

#[tokio::test]
async fn offloading_keeps_ids_and_cursors() {
    let f = fixture_with(|c| c.file_offload_bytes = 64);
    let got = f
        .tool_as(
            "opencode",
            "sonde_crawl",
            json!({ "url": "https://example.com/" }),
        )
        .await;
    let s = &got["structuredContent"];
    assert!(s["file"].is_string());
    assert_eq!(s["state"], "completed");
    assert!(s["job_id"].as_str().unwrap().starts_with("crawl_"));
}

#[tokio::test]
async fn handoff_gives_a_link_then_waits_without_failing() {
    let f = fixture();
    let id =
        f.tool("sonde_session", json!({ "op": "create" })).await["structuredContent"]["session_id"]
            .clone();
    let got = f
        .tool(
            "sonde_session",
            json!({ "op": "handoff", "session_id": id, "reason": "2FA" }),
        )
        .await;
    let s = &got["structuredContent"];
    assert_eq!(
        (&got["isError"], &s["state"]),
        (&json!(false), &json!("running"))
    );
    let takeover_id = s["takeover_id"].as_str().unwrap().to_owned();
    let token = s["url"]
        .as_str()
        .unwrap()
        .split_once("#ticket=")
        .unwrap()
        .1
        .to_owned();

    let wait = json!({ "op": "handoff", "takeover_id": takeover_id, "wait_ms": 50 });
    let got = f.tool("sonde_session", wait.clone()).await;
    let s = &got["structuredContent"];
    assert_eq!(
        (&got["isError"], &s["state"], &s["phase"]),
        (&json!(false), &json!("running"), &json!("pending"))
    );
    assert!(s["hint"].as_str().unwrap().contains("takeover_id"));
    assert!(!got.to_string().contains(&token), "the link is shown once");

    let grant = f
        .runtime
        .takeover()
        .redeem(&takeover_id, &token)
        .await
        .unwrap();
    let act = f
        .tool(
            "sonde_session",
            json!({ "op": "act", "session_id": id, "action": "snapshot" }),
        )
        .await;
    assert_eq!(act["isError"], true);
    assert!(text(&act).contains("takeover_active") && text(&act).contains("fix: "));

    // A waiting call returns as soon as the human is done.
    let (takeover, started) = (f.runtime.takeover(), Instant::now());
    let finish = async {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        takeover
            .finish(
                &takeover_id,
                grant.control_token.expose(),
                Some("logged in".into()),
            )
            .await
            .unwrap();
    };
    let wait = json!({ "op": "handoff", "takeover_id": takeover_id, "wait_ms": 50_000 });
    let (got, ()) = tokio::join!(f.tool("sonde_session", wait), finish);
    assert_eq!(got["structuredContent"]["state"], "finished");
    assert_eq!(got["structuredContent"]["note"], "logged in");
    assert!(started.elapsed().as_secs() < 10);
}

#[tokio::test]
async fn a_long_crawl_reports_running_instead_of_failing() {
    let (f, _) = fixture_with_crawler(|c| c.endless = true);
    let started = Instant::now();
    let got = f
        .tool_as(
            "opencode",
            "sonde_crawl",
            json!({ "url": "https://example.com/", "wait_ms": 80 }),
        )
        .await;
    let s = &got["structuredContent"];
    assert_eq!(
        (&got["isError"], &s["state"], &s["total"]),
        (&json!(false), &json!("running"), &json!(9))
    );
    assert!(s["hint"].as_str().unwrap().contains("job_id"));
    assert!(started.elapsed().as_secs() < 10);
    let got = f
        .tool_as(
            "opencode",
            "sonde_crawl",
            json!({ "job_id": s["job_id"], "cancel": true }),
        )
        .await;
    assert_eq!(got["structuredContent"]["state"], "cancelled");
}

#[tokio::test]
async fn short_crawl_pages_are_followed_to_the_end() {
    let (f, _) = fixture_with_crawler(|c| c.single_items = Some(3));
    let got = f
        .js(r#"
        const urls = [];
        let got = await sonde.crawl("https://example.com/");
        const hints = [got.hint ?? null];
        urls.push(...got.pages.map(p => p.url));
        while (got.next_cursor) {
            got = await sonde.crawl({ job_id: got.job_id, cursor: got.next_cursor });
            hints.push(got.hint ?? null);
            urls.push(...got.pages.map(p => p.url));
        }
        return { urls, more: hints.map(h => h !== null && h.includes("next_cursor")) };
    "#)
        .await;
    assert_eq!(
        got,
        json!({
            "urls": ["https://example.com/0", "https://example.com/1", "https://example.com/2"],
            "more": [true, true, false],
        })
    );
}

/// `next_cursor` is missing at the end of what a running crawl has so far, too.
#[tokio::test]
async fn a_running_crawl_says_how_to_continue_from_a_cursor() {
    let (f, crawler) = fixture_with_crawler(|c| {
        c.endless = true;
        c.single_items = Some(2);
    });
    let url = "https://example.com/".parse().unwrap();
    let id = crawler.start(CrawlRequest::new(url)).await.unwrap().id;
    let page = async |cursor: &str| {
        let args = json!({ "job_id": id, "cursor": cursor });
        f.tool_as("opencode", "sonde_crawl", args).await["structuredContent"].clone()
    };
    let first = page("0").await;
    assert_eq!(
        (&first["state"], &first["next_cursor"]),
        (&json!("running"), &json!("1"))
    );
    assert!(first["hint"].as_str().unwrap().contains("next_cursor"));
    let last = page("1").await;
    assert!(last["next_cursor"].is_null());
    assert!(last["hint"].as_str().unwrap().contains("same cursor"));
}

#[tokio::test]
async fn a_script_that_times_out_names_the_crawl_it_started() {
    let (mut f, crawler) = fixture_with_crawler(|c| c.endless = true);
    f.server = f.server.with_script_limits(ScriptLimits {
        timeout_ms: 1_500,
        ..ScriptLimits::default()
    });
    let code = "return sonde.crawl('https://example.com/', { wait_ms: 50000 })";
    let got = f.tool("sonde_execute", json!({ "code": code })).await;
    assert_eq!(got["isError"], true, "{got}");
    let id = &crawler.list(1).await.unwrap()[0].id;
    assert_eq!(
        got["structuredContent"]["created"],
        json!([{ "by": "crawl", "id": id }])
    );
    assert!(text(&got).contains(id));
}

#[tokio::test]
async fn bad_calls_explain_themselves() {
    let f = fixture();
    for (tool, args) in [
        ("sonde_search", json!({})),
        ("sonde_search", json!({ "query": " " })),
        ("sonde_search", json!({ "query": "x", "max_results": 5000 })),
        ("sonde_search", json!({ "query": "x", "limit": 5 })),
        ("sonde_scrape", json!({ "url": "example.com" })),
        ("sonde_scrape", json!({ "url": "http://127.0.0.1/" })),
        (
            "sonde_scrape",
            json!({ "url": "https://example.com/error" }),
        ),
        ("sonde_session", json!({ "op": "fly" })),
        (
            "sonde_session",
            json!({ "op": "act", "session_id": "nope", "action": "click", "ref": "e1" }),
        ),
        (
            "sonde_session",
            json!({ "op": "act", "session_id": "nope", "action": "click" }),
        ),
        ("sonde_session", json!({ "op": "handoff" })),
        ("sonde_session", json!({ "op": "close" })),
        ("sonde_status", json!({ "job_id": "nope" })),
        ("sonde_execute", json!({})),
    ] {
        let got = f.tool(tool, args.clone()).await;
        assert_eq!(got["isError"], true, "{tool} {args}: {got}");
        let (_, fix) = text(&got).split_once("fix: ").unwrap();
        assert!(!fix.trim().is_empty(), "{tool} {args}");
        assert!(got["structuredContent"]["error"]["fix"].is_string());
    }
}

#[tokio::test]
async fn only_lists_from_registers_are_long() {
    let f = fixture();
    for (topic, most) in [("general", 20), ("company", 500)] {
        let args = json!({ "query": "x", "max_results": 500, "topic": topic });
        let got = f.tool("sonde_search", args).await;
        assert_eq!(got["_meta"]["sonde/ui"]["results"], most, "{topic}");
    }
}

#[tokio::test]
async fn typed_text_is_never_echoed() {
    let f = fixture();
    let id =
        f.tool("sonde_session", json!({ "op": "create" })).await["structuredContent"]["session_id"]
            .clone();
    for args in [
        json!({ "op": "act", "session_id": id, "action": "fill", "ref": "e1", "text": "hunter2" }),
        json!({ "op": "act", "session_id": id, "action": "fill", "text": "hunter2" }),
        json!({ "op": "act", "session_id": id, "action": "fill", "ref": 1, "text": "hunter2" }),
    ] {
        assert!(
            !f.tool("sonde_session", args)
                .await
                .to_string()
                .contains("hunter2")
        );
    }
}

#[tokio::test]
async fn screenshot_is_an_image_not_text() {
    let f = fixture();
    let id =
        f.tool("sonde_session", json!({ "op": "create" })).await["structuredContent"]["session_id"]
            .clone();
    let got = f
        .tool(
            "sonde_session",
            json!({ "op": "act", "session_id": id, "action": "snapshot", "screenshot": true }),
        )
        .await;
    assert_eq!(
        got["content"][1],
        json!({ "type": "image", "data": "iVBORw0KGgo=", "mimeType": "image/png" })
    );
    assert!(!got["structuredContent"].to_string().contains("iVBOR"));
}

#[tokio::test]
async fn raw_content_is_filled_by_scraping() {
    let f = fixture();
    let got = f
        .tool(
            "sonde_search",
            json!({ "query": "x", "max_results": 2, "include_raw_content": true }),
        )
        .await;
    for hit in got["structuredContent"]["results"].as_array().unwrap() {
        assert_eq!(hit["raw_content"], PAGE_MARKDOWN);
    }
}

#[tokio::test(start_paused = true)]
async fn raw_content_is_only_real_pages_and_never_waits_for_a_stuck_one() {
    let (f, _) = fixture_with_crawler(|c| {
        c.scripted = HashMap::from([
            ("/1", Scripted::Hang),
            ("/2", Scripted::Status(404)),
            ("/3", Scripted::Blocked),
        ]);
    });
    let started = tokio::time::Instant::now();
    let got = f
        .tool(
            "sonde_search",
            json!({ "query": "x", "max_results": 8, "include_raw_content": true }),
        )
        .await;
    assert!(started.elapsed().as_secs() < 50, "{:?}", started.elapsed());
    let hits = got["structuredContent"]["results"].as_array().unwrap();
    assert_eq!(hits.len(), 8);
    for (i, hit) in hits.iter().enumerate() {
        let want = if i < 3 {
            Value::Null
        } else {
            PAGE_MARKDOWN.into()
        };
        assert_eq!(hit["raw_content"], want, "hit {}", i + 1);
    }
}
