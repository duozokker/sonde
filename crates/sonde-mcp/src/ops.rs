//! Engine operations. Typed tools, compact tools and scripts all go through [`run`], so
//! validation and result shapes cannot drift apart.

use crate::output::{ToolOutput, read_slice, with_fix};
use futures_util::{StreamExt, stream};
use serde_json::{Map, Value, json};
use sonde_proto::{
    ChallengeKind, CrawlItem, CrawlJob, CrawlJobStatus, Crawler, ExtractFormat, McpClientMode,
    PageActionRequest, PageSnapshot, ScrapeRequest, ScrapeResponse, SearchRequest, SessionInfo,
    SondeError, SondeResult, SondeRuntime, TakeoverInfo, TakeoverRequest, Url,
};
use std::{fmt::Write, sync::LazyLock, time::Duration};
use tokio::{sync::broadcast, time::Instant};

/// Stays below the 60 s after which common MCP clients give up on a call.
pub(crate) const MAX_WAIT_MS: u64 = 50_000;
pub(crate) const CRAWL_WAIT_MS: u64 = 20_000;
pub(crate) const HANDOFF_WAIT_MS: u64 = 45_000;
const CRAWL_PAGE: usize = 20;
const RAW_CONTENT_CONCURRENCY: usize = 5;
/// For a whole search with raw content. Ends before `MAX_WAIT_MS`, so there is an answer.
const RAW_CONTENT_BUDGET: Duration = Duration::from_secs(45);
const READ_DEFAULT: u64 = 32 * 1024;

type Args = Map<String, Value>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Op {
    Search,
    Scrape,
    Crawl,
    Map,
    SessionCreate,
    SessionList,
    SessionAct,
    SessionHandoff,
    SessionClose,
    Status,
    Read,
}

impl Op {
    /// The operation behind a typed tool.
    pub(crate) fn for_tool(name: &str) -> Option<Self> {
        Some(match name {
            "sonde_search" => Self::Search,
            "sonde_scrape" => Self::Scrape,
            "sonde_crawl" => Self::Crawl,
            "sonde_map" => Self::Map,
            "sonde_session_create" => Self::SessionCreate,
            "sonde_session_act" => Self::SessionAct,
            "sonde_session_handoff" => Self::SessionHandoff,
            "sonde_session_close" => Self::SessionClose,
            "sonde_status" => Self::Status,
            _ => return None,
        })
    }

    /// `op` of the compact `sonde_session` tool.
    pub(crate) fn for_session(op: &str) -> Option<Self> {
        Some(match op {
            "create" => Self::SessionCreate,
            "list" => Self::SessionList,
            "act" => Self::SessionAct,
            "handoff" => Self::SessionHandoff,
            "close" => Self::SessionClose,
            _ => return None,
        })
    }

    /// Name inside a script, used in failure reports.
    pub(crate) const fn script_name(self) -> &'static str {
        match self {
            Self::Search => "search",
            Self::Scrape => "scrape",
            Self::Crawl => "crawl",
            Self::Map => "map",
            Self::SessionCreate => "session.create",
            Self::SessionList => "session.list",
            Self::SessionAct => "session.act",
            Self::SessionHandoff => "handoff",
            Self::SessionClose => "session.close",
            Self::Status => "status",
            Self::Read => "read",
        }
    }

    fn schema(self) -> &'static Value {
        static LIST: LazyLock<Value> =
            LazyLock::new(|| json!({ "type": "object", "properties": {} }));
        static READ: LazyLock<Value> = LazyLock::new(|| {
            json!({
                "type": "object",
                "properties": {
                    "file": { "type": "string" },
                    "offset": { "type": "integer", "minimum": 0 },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 1_048_576 },
                },
                "required": ["file"],
            })
        });
        let tool = match self {
            Self::SessionList => return &LIST,
            Self::Read => return &READ,
            Self::Search => "sonde_search",
            Self::Scrape => "sonde_scrape",
            Self::Crawl => "sonde_crawl",
            Self::Map => "sonde_map",
            Self::SessionCreate => "sonde_session_create",
            Self::SessionAct => "sonde_session_act",
            Self::SessionHandoff => "sonde_session_handoff",
            Self::SessionClose => "sonde_session_close",
            Self::Status => "sonde_status",
        };
        crate::surface::input_schema(McpClientMode::FullTyped, tool).unwrap_or(&LIST)
    }
}

/// `crawl_started` gets the job id as soon as there is one: the crawl goes on even if the
/// rest of the call fails or is dropped.
pub(crate) async fn run(
    rt: &dyn SondeRuntime,
    op: Op,
    mut args: Args,
    crawl_started: &(dyn Fn(&str) + Sync),
) -> SondeResult<ToolOutput> {
    // An explicit null means "not given".
    args.retain(|_, v| !v.is_null());
    crate::args::check(op.schema(), &args)?;
    match op {
        Op::Search => search(rt, args).await,
        Op::Scrape => scrape(rt, args).await,
        Op::Crawl => crawl(rt, args, crawl_started).await,
        Op::Map => map(rt, args).await,
        Op::SessionCreate => {
            let req = serde_json::from_value(Value::Object(args)).map_err(bad_args)?;
            let info = rt.browser().create(req).await?;
            Ok(ToolOutput::trusted(session_value(&info)))
        }
        Op::SessionList => {
            let all = rt.browser().list().await?;
            let sessions: Vec<_> = all.iter().map(session_value).collect();
            Ok(ToolOutput::trusted(json!({ "sessions": sessions })))
        }
        Op::SessionAct => act(rt, args).await,
        Op::SessionHandoff => handoff(rt, args).await,
        Op::SessionClose => {
            let info = rt.browser().close(text(&args, "session_id")).await?;
            Ok(ToolOutput::trusted(
                json!({ "session_id": info.id, "state": info.state }),
            ))
        }
        Op::Status => status(rt, &args).await,
        Op::Read => read(rt, &args).await,
    }
}

fn bad_args(e: serde_json::Error) -> SondeError {
    SondeError::invalid(format!("arguments do not fit together: {e}")).with_fix(
        "Pass the field named in the message; URLs must be absolute, e.g. https://example.com.",
    )
}

fn text<'a>(args: &'a Args, key: &str) -> &'a str {
    args.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn take_ms(args: &mut Args, default: u64) -> u64 {
    args.remove("wait_ms")
        .and_then(|v| v.as_u64())
        .unwrap_or(default)
        .min(MAX_WAIT_MS)
}

fn default_arg(args: &mut Args, key: &str, value: Value) {
    args.entry(key).or_insert(value);
}

/// The engine checks every hop again; this only fails early with a clear message.
fn check_url(rt: &dyn SondeRuntime, url: &Url) -> SondeResult<()> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(
            SondeError::invalid("only http and https URLs are supported")
                .with_fix("Pass an absolute URL such as https://example.com/path."),
        );
    }
    rt.egress().validate_url(url)
}

/// Fetch until `done` or the deadline, waking early on every event.
async fn poll_until<T, E: Clone, F: Future<Output = SondeResult<T>>>(
    mut events: broadcast::Receiver<E>,
    wait_ms: u64,
    done: impl Fn(&T) -> bool,
    fetch: impl Fn() -> F,
) -> SondeResult<T> {
    let deadline = Instant::now() + Duration::from_millis(wait_ms);
    loop {
        let value = fetch().await?;
        let left = deadline.saturating_duration_since(Instant::now());
        if done(&value) || left.is_zero() {
            return Ok(value);
        }
        let event = async {
            if let Err(broadcast::error::RecvError::Closed) = events.recv().await {
                std::future::pending::<()>().await;
            }
        };
        let _ = tokio::time::timeout(left.min(Duration::from_secs(1)), event).await;
    }
}

// ---- search ----------------------------------------------------------------

async fn search(rt: &dyn SondeRuntime, args: Args) -> SondeResult<ToolOutput> {
    let deadline = Instant::now() + RAW_CONTENT_BUDGET;
    let req: SearchRequest = serde_json::from_value(Value::Object(args)).map_err(bad_args)?;
    let mut found = rt.search().search(&req).await?;
    if req.include_raw_content {
        let crawler = rt.crawler();
        let urls: Vec<String> = found.results.iter().map(|hit| hit.url.clone()).collect();
        let out_of_time = std::pin::pin!(tokio::time::sleep_until(deadline));
        let mut pages = stream::iter(urls.into_iter().enumerate())
            .map(|(i, url)| {
                let crawler = crawler.clone();
                async move { (i, raw_content(&*crawler, &url).await) }
            })
            .buffer_unordered(RAW_CONTENT_CONCURRENCY)
            // Pages that are not done by then stay without content.
            .take_until(out_of_time);
        while let Some((i, page)) = pages.next().await {
            found.results[i].raw_content = page;
        }
    }
    let mut body = String::new();
    let mut results = Vec::with_capacity(found.results.len());
    for (i, hit) in found.results.iter().enumerate() {
        let _ = write!(
            body,
            "{}. {}\n{}\n{}\n",
            i + 1,
            hit.title,
            hit.url,
            hit.snippet
        );
        let mut r = json!({ "title": hit.title, "url": hit.url, "snippet": hit.snippet, "score": hit.score });
        if let Some(date) = &hit.published_date {
            let _ = writeln!(body, "Published: {date}");
            r["published_date"] = date.as_str().into();
        }
        if let Some(raw) = &hit.raw_content {
            let _ = writeln!(body, "\n{raw}");
            r["raw_content"] = raw.as_str().into();
        }
        body.push('\n');
        results.push(r);
    }
    let blocked = found
        .engines_failed
        .iter()
        .find_map(|f| f.error.fix.as_deref());
    if let (true, Some(fix)) = (results.is_empty(), blocked) {
        // Other words would not help, and the caller should not conclude "nothing exists".
        let _ = writeln!(body, "No results, because search engines failed. {fix}");
    } else if results.is_empty() {
        body.push_str(
            "No results. Try fewer or different words, or drop the domain and time filters.\n",
        );
    }
    let mut value = json!({ "query": req.query, "results": results });
    if !found.engines_failed.is_empty() {
        let failed: Vec<_> = found
            .engines_failed
            .iter()
            .map(|f| json!({ "engine": f.engine, "code": f.error.code, "fix": f.error.fix }))
            .collect();
        value["engines_failed"] = failed.into();
    }
    let count = found.results.len();
    let mut out = ToolOutput::untrusted(value).with_text(body);
    out.result = out
        .result
        .with_metadata(json!({ "results": count, "ms": found.response_time_ms }));
    Ok(out)
}

/// Error pages and bot walls are not the content of the search result.
async fn raw_content(crawler: &dyn Crawler, url: &str) -> Option<String> {
    let request = ScrapeRequest::new(Url::parse(url).ok()?);
    let got = crawler.scrape(request).await.ok()?;
    let real = (200..300).contains(&got.status) && !got.challenge.is_blocked();
    got.page.markdown.filter(|_| real)
}

// ---- pages -----------------------------------------------------------------

/// Only the requested formats, without empty fields.
fn page_value(got: &ScrapeResponse, formats: &[ExtractFormat]) -> Value {
    let page = &got.page;
    let mut v = json!({ "url": page.final_url, "status": got.status });
    let mut put = |key: &str, value: Option<&String>| {
        if let Some(s) = value {
            v[key] = s.as_str().into();
        }
    };
    put("title", page.title.as_ref());
    put("description", page.description.as_ref());
    for format in formats {
        match format {
            ExtractFormat::Markdown => put("markdown", page.markdown.as_ref()),
            ExtractFormat::Html => put("html", page.html.as_ref()),
            ExtractFormat::RawHtml => put("raw_html", page.raw_html.as_ref()),
            ExtractFormat::Text => put("text", page.text.as_ref()),
            ExtractFormat::Links | ExtractFormat::Metadata => {}
        }
    }
    if formats.contains(&ExtractFormat::Links) {
        v["links"] = json!(page.links);
    }
    if formats.contains(&ExtractFormat::Metadata) {
        v["metadata"] = json!(page.metadata);
    }
    if page.url != page.final_url {
        v["requested_url"] = page.url.as_str().into();
    }
    if got.challenge.kind != ChallengeKind::None {
        v["challenge"] = json!(got.challenge.kind);
        v["hint"] = match got.challenge.kind {
            ChallengeKind::RateLimited => "The site is rate limiting. Wait before retrying, or use another source.",
            ChallengeKind::EmptySpaShell => "Scripts fill this page in and did not run. Retry with render \"always\".",
            _ => "This is a bot wall, not the page. Retry with render \"always\", or open a browser session and hand it to the user.",
        }
        .into();
    }
    v
}

/// Readable form of [`page_value`]: short fields as lines, bodies as sections.
fn page_text(v: &Value) -> String {
    let mut out = String::new();
    for (key, label) in [
        ("title", "Title"),
        ("url", "URL"),
        ("status", "Status"),
        ("description", "Description"),
        ("challenge", "Challenge"),
        ("hint", "Hint"),
    ] {
        match &v[key] {
            Value::Null => {}
            Value::String(s) => _ = writeln!(out, "{label}: {s}"),
            other => _ = writeln!(out, "{label}: {other}"),
        }
    }
    for key in ["markdown", "text", "html", "raw_html"] {
        if let Some(s) = v[key].as_str() {
            let _ = write!(out, "\n{s}\n");
        }
    }
    for key in ["links", "metadata"] {
        if !v[key].is_null() {
            let _ = write!(out, "\n{key}: {}\n", v[key]);
        }
    }
    out
}

async fn scrape(rt: &dyn SondeRuntime, mut args: Args) -> SondeResult<ToolOutput> {
    default_arg(&mut args, "formats", json!(["markdown"]));
    let req: ScrapeRequest = serde_json::from_value(Value::Object(args)).map_err(bad_args)?;
    check_url(rt, &req.url)?;
    let formats = req.options.extract.formats.clone();
    let got = rt.crawler().scrape(req).await?;
    let value = page_value(&got, &formats);
    let body = page_text(&value);
    let mut out = ToolOutput::untrusted(value)
        .with_text(body)
        .keeping("status", json!(got.status));
    out.result = out.result.with_metadata(json!({
        "status": got.status, "rendered": got.rendered, "words": got.page.word_count, "ms": got.elapsed_ms,
    }));
    Ok(out)
}

fn job_state(status: CrawlJobStatus) -> Value {
    if status.is_terminal() {
        json!(status)
    } else {
        "running".into()
    }
}

fn job_value(job: &CrawlJob) -> Value {
    let mut v = json!({
        "job_id": job.id, "state": job_state(job.status), "url": job.url,
        "completed": job.completed, "failed": job.failed, "total": job.total,
    });
    if let Some(e) = &job.error {
        v["error"] = with_fix(e.clone()).to_body()["error"].take();
    }
    v
}

fn item_value(item: &CrawlItem) -> Value {
    match (&item.result, &item.error) {
        (Some(got), _) => page_value(got, &[ExtractFormat::Markdown]),
        (None, error) => json!({
            "url": item.url,
            "error": error.as_ref().map(|e| with_fix(e.clone()).to_body()["error"].take()),
        }),
    }
}

async fn crawl(
    rt: &dyn SondeRuntime,
    mut args: Args,
    started: &(dyn Fn(&str) + Sync),
) -> SondeResult<ToolOutput> {
    let wait_ms = take_ms(&mut args, CRAWL_WAIT_MS);
    let cursor = args
        .remove("cursor")
        .and_then(|c| c.as_str().map(str::to_owned));
    let cancel = args.remove("cancel") == Some(true.into());
    let job_id = args
        .remove("job_id")
        .and_then(|j| j.as_str().map(str::to_owned));
    let crawler = rt.crawler();
    let events = crawler.subscribe();
    let id = match (args.contains_key("url"), job_id) {
        (true, None) if cursor.is_none() && !cancel => {
            let req: sonde_proto::CrawlRequest =
                serde_json::from_value(Value::Object(args)).map_err(bad_args)?;
            check_url(rt, &req.url)?;
            let id = crawler.start(req).await?.id;
            started(&id);
            id
        }
        (false, Some(id)) => id,
        _ => {
            return Err(SondeError::invalid("ambiguous crawl call").with_fix(
                "Pass url to start a crawl, or job_id (with optional cursor or cancel) to continue one.",
            ));
        }
    };
    let job = if cancel {
        crawler.cancel(&id).await?
    } else {
        // With a cursor the caller wants pages now, not the end of the job.
        let wait = if cursor.is_some() { 0 } else { wait_ms };
        poll_until(
            events,
            wait,
            |j: &CrawlJob| j.status.is_terminal(),
            || crawler.job(&id),
        )
        .await?
    };
    let mut value = job_value(&job);
    let meta = json!({ "state": value["state"], "completed": job.completed, "total": job.total });
    let done = job.status.is_terminal();
    if !done {
        value["hint"] = "Still running. Call again with this job_id to keep waiting, or subscribe to the crawl.completed event. Do not start it again.".into();
    }
    if !done && cursor.is_none() {
        let mut out = ToolOutput::trusted(value);
        out.result = out.result.with_metadata(meta);
        return Ok(out);
    }
    let page = crawler.pages(&id, cursor.as_deref(), CRAWL_PAGE).await?;
    value["pages"] = page.items.iter().map(item_value).collect();
    if let Some(next) = &page.next_cursor {
        value["next_cursor"] = next.as_str().into();
        value["hint"] = "More pages: call again with job_id and cursor = next_cursor, until there is no next_cursor.".into();
    } else if !done {
        // Without the cursor the caller would start over at the first page.
        value["hint"] = "Still running, and these are the last pages so far. Call again later with this job_id and the same cursor: it returns these pages and newer ones.".into();
    }
    let mut out = ToolOutput::untrusted(value.clone());
    for key in [
        "job_id",
        "state",
        "completed",
        "failed",
        "total",
        "next_cursor",
        "error",
    ] {
        if !value[key].is_null() {
            out = out.keeping(key, value[key].take());
        }
    }
    out.result = out.result.with_metadata(meta);
    Ok(out)
}

async fn map(rt: &dyn SondeRuntime, mut args: Args) -> SondeResult<ToolOutput> {
    default_arg(&mut args, "limit", json!(500));
    let req: sonde_proto::MapRequest =
        serde_json::from_value(Value::Object(args)).map_err(bad_args)?;
    check_url(rt, &req.url)?;
    let got = rt.crawler().map(req).await?;
    let mut body = String::new();
    let mut links = Vec::with_capacity(got.links.len());
    for link in &got.links {
        let mut v = json!({ "url": link.url });
        body.push_str(&link.url);
        if let Some(title) = &link.title {
            v["title"] = title.as_str().into();
            let _ = write!(body, " | {title}");
        }
        if let Some(d) = &link.description {
            v["description"] = d.as_str().into();
        }
        body.push('\n');
        links.push(v);
    }
    if got.truncated {
        body.push_str("More URLs exist. Raise limit or narrow with search.\n");
    }
    let count = links.len();
    let mut out = ToolOutput::untrusted(json!({ "links": links, "truncated": got.truncated }))
        .with_text(body)
        .keeping("truncated", got.truncated.into());
    out.result = out
        .result
        .with_metadata(json!({ "links": count, "ms": got.elapsed_ms }));
    Ok(out)
}

// ---- browser sessions ------------------------------------------------------

fn session_value(info: &SessionInfo) -> Value {
    let mut v = json!({
        "session_id": info.id,
        "state": info.state,
        "live_view_url": info.live_view_url,
        "cdp_ws_url": info.cdp_ws_url,
        "expires_at": info.expires_at,
    });
    if let Some(p) = &info.profile_id {
        v["profile_id"] = p.as_str().into();
    }
    v
}

async fn act(rt: &dyn SondeRuntime, mut args: Args) -> SondeResult<ToolOutput> {
    let id = args
        .remove("session_id")
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default();
    match text(&args, "action") {
        "scroll" => {
            default_arg(&mut args, "delta_x", json!(0.0));
            default_arg(&mut args, "delta_y", json!(0.0));
        }
        "wait_for" => default_arg(&mut args, "timeout_ms", json!(10_000)),
        _ => {}
    }
    let req: PageActionRequest = serde_json::from_value(Value::Object(args)).map_err(bad_args)?;
    if let sonde_proto::PageAction::Navigate { url } = &req.action {
        check_url(rt, url)?;
    }
    let snap = rt.browser().act(&id, req).await?;
    Ok(snapshot_output(&id, snap))
}

fn snapshot_output(id: &str, snap: PageSnapshot) -> ToolOutput {
    let mut body = format!(
        "Title: {}\nURL: {}\n\n{}\n",
        snap.title, snap.url, snap.text
    );
    let mut elements = Vec::with_capacity(snap.elements.len());
    if !snap.elements.is_empty() {
        body.push_str("\nElements:\n");
    }
    for e in &snap.elements {
        let _ = write!(body, "[{}] {} {:?}", e.r#ref, e.role, e.name);
        let mut v = json!({ "ref": e.r#ref, "role": e.role, "name": e.name });
        if let Some(value) = &e.value {
            let _ = write!(body, " = {value:?}");
            v["value"] = value.as_str().into();
        }
        body.push('\n');
        elements.push(v);
    }
    let mut value = json!({
        "session_id": id, "url": snap.url, "title": snap.title, "text": snap.text, "elements": elements,
    });
    if let Some(result) = snap.eval_result {
        let _ = writeln!(body, "\nEvaluate result: {result}");
        value["eval_result"] = result;
    }
    let count = snap.elements.len();
    let mut out = ToolOutput::untrusted(value)
        .with_text(body)
        .keeping("session_id", id.into());
    out.image_base64 = snap.screenshot_png_base64;
    out.result = out.result.with_metadata(json!({ "elements": count }));
    out
}

fn takeover_value(info: &TakeoverInfo) -> Value {
    let mut v = json!({
        "takeover_id": info.id,
        "session_id": info.session_id,
        "state": if info.state.is_terminal() { json!(info.state) } else { "running".into() },
    });
    if let Some(note) = &info.note {
        v["note"] = note.as_str().into();
    }
    if !info.state.is_terminal() {
        v["phase"] = json!(info.state);
        v["expires_at"] = json!(info.expires_at);
        v["hint"] = "The human is not done. Make sure they have the url, then call again with this takeover_id to keep waiting, or subscribe to the handoff.finished event.".into();
    }
    v
}

async fn handoff(rt: &dyn SondeRuntime, mut args: Args) -> SondeResult<ToolOutput> {
    let wait_ms = take_ms(&mut args, HANDOFF_WAIT_MS);
    let takeover = rt.takeover();
    let has = |key: &str| args.contains_key(key);
    if has("takeover_id") && !has("session_id") && !has("reason") {
        let id = text(&args, "takeover_id");
        let events = takeover.subscribe();
        let info = poll_until(
            events,
            wait_ms,
            |i: &TakeoverInfo| i.state.is_terminal(),
            || takeover.info(id),
        )
        .await?;
        return Ok(ToolOutput::trusted(takeover_value(&info)));
    }
    if has("takeover_id") || !has("session_id") || text(&args, "reason").trim().is_empty() {
        return Err(SondeError::invalid("ambiguous handoff call").with_fix(
            "Pass session_id and reason to start a handoff, or only takeover_id to wait for one.",
        ));
    }
    // Returns at once: the human needs the link before anyone can wait for them.
    let ticket = takeover
        .request(TakeoverRequest::new(
            text(&args, "session_id"),
            text(&args, "reason"),
        ))
        .await?;
    Ok(ToolOutput::trusted(json!({
        "takeover_id": ticket.takeover_id,
        "session_id": ticket.session_id,
        "state": "running",
        "phase": "pending",
        "url": ticket.url.expose(),
        "expires_at": ticket.expires_at,
        "hint": "Show url to the user now. It works once. Then call the handoff again with only takeover_id to wait for them.",
    })))
}

// ---- status and files ------------------------------------------------------

async fn status(rt: &dyn SondeRuntime, args: &Args) -> SondeResult<ToolOutput> {
    let mut v = json!({});
    if args.contains_key("job_id") {
        v["crawl"] = job_value(&rt.crawler().job(text(args, "job_id")).await?);
    }
    if args.contains_key("takeover_id") {
        v["handoff"] = takeover_value(&rt.takeover().info(text(args, "takeover_id")).await?);
    }
    if !args.is_empty() {
        return Ok(ToolOutput::trusted(v));
    }
    let (pool, sessions, jobs) = (
        rt.browser().stats().await,
        rt.browser().list().await,
        rt.crawler().list(10).await,
    );
    let mut healthy = true;
    // One broken part must not hide the state of the others.
    let mut part = |key: &str, r: SondeResult<Vec<Value>>| match r {
        Ok(list) => v[key] = list.into(),
        Err(e) => {
            healthy = false;
            v[key] = with_fix(e).to_body();
        }
    };
    part(
        "sessions",
        sessions.map(|all| {
            all.iter()
                .filter(|s| !s.state.is_terminal())
                .map(session_value)
                .collect()
        }),
    );
    part(
        "crawls",
        jobs.map(|all| all.iter().map(job_value).collect()),
    );
    let config = rt.config();
    v["status"] = if healthy { "ok" } else { "degraded" }.into();
    v["version"] = env!("CARGO_PKG_VERSION").into();
    v["browser"] = json!(pool);
    v["search"] = json!({
        "engine": rt.search().name(),
        "searxng": config.searxng_url.is_some(),
        "brave": config.brave_api_key.is_some(),
        "serper": config.serper_api_key.is_some(),
    });
    v["captcha_solver"] = config.twocaptcha_api_key.is_some().into();
    Ok(ToolOutput::trusted(v))
}

async fn read(rt: &dyn SondeRuntime, args: &Args) -> SondeResult<ToolOutput> {
    let number = |key: &str, default: u64| args.get(key).and_then(Value::as_u64).unwrap_or(default);
    let slice = read_slice(
        rt.config(),
        text(args, "file"),
        number("offset", 0),
        number("limit", READ_DEFAULT),
    )
    .await?;
    let mut v = json!({ "text": slice.text, "bytes": slice.file_bytes });
    if slice.end < slice.file_bytes {
        v["next_offset"] = slice.end.into();
    }
    Ok(ToolOutput::untrusted(v))
}
