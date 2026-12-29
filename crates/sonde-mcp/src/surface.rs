//! Which tools a client sees. Everything here is a constant: no page title, host name or
//! session id is ever put into a listing.

use serde_json::{Value, json};
use sonde_proto::McpClientMode;
use std::sync::LazyLock;

pub const COMPACT_TOOLS: [&str; 5] = [
    "sonde_execute",
    "sonde_search",
    "sonde_scrape",
    "sonde_session",
    "sonde_status",
];

pub const FULL_TOOLS: [&str; 9] = [
    "sonde_search",
    "sonde_scrape",
    "sonde_crawl",
    "sonde_map",
    "sonde_session_create",
    "sonde_session_act",
    "sonde_session_handoff",
    "sonde_session_close",
    "sonde_status",
];

/// Hosts with their own code mode get plain typed tools: a script runner inside a script
/// runner only wastes tokens. Everyone else gets the compact set.
///
/// The name is self-reported, so it only picks a presentation, never a permission.
pub fn mode_for_client(client_name: Option<&str>) -> McpClientMode {
    match client_name {
        Some(name) if name.to_ascii_lowercase().contains("opencode") => McpClientMode::FullTyped,
        _ => McpClientMode::CompactExecute,
    }
}

/// The `tools` array of `tools/list`.
pub fn tools(mode: McpClientMode) -> &'static Value {
    static COMPACT: LazyLock<Value> = LazyLock::new(compact);
    static FULL: LazyLock<Value> = LazyLock::new(full);
    match mode {
        McpClientMode::CompactExecute => &COMPACT,
        McpClientMode::FullTyped => &FULL,
    }
}

/// Input schema of a tool in a given mode.
pub(crate) fn input_schema(mode: McpClientMode, tool: &str) -> Option<&'static Value> {
    tools(mode)
        .as_array()?
        .iter()
        .find(|t| t["name"] == tool)
        .map(|t| &t["inputSchema"])
}

const EXECUTE: &str = "Run a JavaScript program against the web engine. Prefer this over many single calls: \
search, fetch in parallel, filter, and return only what you need. The program body may use top-level await and \
must `return` a JSON value. Only the `sonde` object is available: no fetch, filesystem, process or modules.
API (all async; options are the trailing object):
sonde.search(query, {max_results, search_depth, topic, location, time_range, include_domains, exclude_domains, include_raw_content, include_suggestions, rank_of}) -> {results:[{title,url,snippet,score,fields}],suggestions,questions,rank}; topic company, person, job, place, post, product or ad asks registers and platforms and fills fields
sonde.email('erika@example.de' or 'Erika Mustermann@example.de') -> same shape; asks the mail server without sending, fields.email_status is valid, invalid, accept_all or unknown
sonde.scrape(url, {formats, only_main_content, include_tags, exclude_tags, render, wait_ms, timeout_ms, max_items, tech, signals:[{name, look_for}]}) -> {url,title,status,markdown,records:[{url,title,fields}],tech,signals:[{name,answer,url,snippet}]}; answer is yes, no or unclear; fields.missing names what X or Instagram did not show, such as replies to others
sonde.map(url, {search, limit, include_subdomains}) -> {links:[{url,title}]}
sonde.crawl(url, {limit, max_depth, include_paths, exclude_paths, wait_ms}), or sonde.crawl({urls, tech, signals}) for a list of sites -> {job_id,state,pages,next_cursor}; while there is a next_cursor, get more pages with sonde.crawl({job_id, cursor: next_cursor})
sonde.session.create({profile_id, timeout_secs, keep_alive}) -> {session_id}; .list() -> {sessions}; .act(session_id, {action, ref, text, url, ...}) -> {url,title,text,changes,elements:[{ref,role,name,value}]}; .close(session_id)
sonde.handoff(session_id, {reason}) -> {takeover_id,url}; show the url to the user, then sonde.handoff({takeover_id, wait_ms})
sonde.read({file, offset, limit}) -> {text,next_offset} reads an offloaded result
sonde.status()
Example: const {results} = await sonde.search('rust 2024 edition', {max_results: 3}); const pages = await Promise.all(results.map(r => sonde.scrape(r.url))); return pages.map(p => ({url: p.url, start: p.markdown.slice(0, 500)}));
Errors are catchable and carry code and fix. Steps, memory, time, calls and output are limited.";

const SEARCH: &str = "Search the web and get ranked results with title, URL and snippet.";
const SCRAPE: &str = "Fetch one URL and return clean Markdown. Renders in a browser automatically when the page needs it.";
const CRAWL: &str = "Crawl a site and return its pages as Markdown. A crawl that outlasts wait_ms keeps running: \
the result has state \"running\" and a job_id; call again with job_id to wait, page through results with cursor, or cancel.";
const MAP: &str = "List the URLs of a site without fetching every page.";
const CREATE: &str = "Start a browser session. Returns its id. Close it when done.";
const ACT: &str = "Act on the page in a browser session and get what changed, or the page if it is new. Elements are \
addressed by the ref shown in the page text; a ref stays valid while its element exists. On long pages use find. If a human has control the call is refused until they finish.";
const HANDOFF: &str = "Hand a browser session to a human for logins, 2FA or captchas. With session_id and reason: \
returns a single-use url to show to the user. With takeover_id: waits for the human to finish.";
const CLOSE: &str = "Close a browser session.";
const SESSION: &str = "Control a real browser. op=create starts a session (profile_id, timeout_secs, keep_alive); \
list shows sessions; act performs `action` in session_id and returns what changed, or the page if it is new. Elements are \
addressed by the ref shown in the page text, which stays valid while the element exists; on long pages use find; handoff gives the session to a human for logins, 2FA or captchas: pass session_id and reason, \
show the returned url to the user, then pass takeover_id to wait; close ends it.";
const STATUS: &str = "Engine health, active browser sessions, recent crawl jobs. With job_id or takeover_id: \
the state of that job or handoff.";

const ACTIONS: [&str; 20] = [
    "navigate",
    "click",
    "fill",
    "select",
    "hover",
    "drag",
    "upload",
    "answer_dialog",
    "press",
    "scroll",
    "wait_for",
    "evaluate",
    "back",
    "forward",
    "reload",
    "snapshot",
    "find",
    "list_tabs",
    "switch_tab",
    "close_tab",
];

fn string(description: &str) -> Value {
    json!({ "type": "string", "description": description })
}
fn strings(description: &str) -> Value {
    json!({ "type": "array", "items": { "type": "string" }, "description": description })
}
fn boolean(description: &str) -> Value {
    json!({ "type": "boolean", "description": description })
}
fn int(min: u64, max: u64, description: &str) -> Value {
    json!({ "type": "integer", "minimum": min, "maximum": max, "description": description })
}
fn one_of(values: &[&str], description: &str) -> Value {
    json!({ "type": "string", "enum": values, "description": description })
}
fn object(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}
/// Join property maps.
fn merge(parts: &[Value]) -> Value {
    let all = parts.iter().filter_map(Value::as_object).flatten();
    Value::Object(all.map(|(k, v)| (k.clone(), v.clone())).collect())
}

fn wait_ms(default: u64) -> Value {
    int(
        0,
        crate::ops::MAX_WAIT_MS,
        &format!("How long to wait before returning state \"running\". Default {default}."),
    )
}

fn search_schema() -> Value {
    object(
        json!({
            "query": string("What to search for."),
        "max_results": int(1, 1000, "Default 5. Web topics stop at 20."),
            "search_depth": one_of(&["basic", "advanced"], "advanced reads the best pages and quotes what they say about the query. Slower."),
            "topic": one_of(&["general", "news", "finance", "company", "person", "job", "place", "post", "product", "ad"], "Default general. From company on, results come from registers and platforms and carry fields."),
            "location": string("Town, region or country."),
            "time_range": one_of(&["day", "week", "month", "year"], "Only results this recent."),
            "include_domains": strings("Only these domains and their subdomains."),
            "exclude_domains": strings("Never these domains."),
            "include_suggestions": boolean("Also list keywords and questions people search for around the query."),
            "rank_of": string("A domain: also report where it ranks for the query on Google."),
            "include_raw_content": boolean("Also scrape each result. Slower. Pages that fail, are blocked or take too long come without raw_content."),
        }),
        &["query"],
    )
}
fn scrape_schema() -> Value {
    object(
        json!({
            "url": string("Absolute http(s) URL."),
            "formats": {
                "type": "array",
                "items": { "type": "string", "enum": ["markdown", "html", "raw_html", "text", "links", "metadata"] },
                "description": "Default markdown.",
            },
            "only_main_content": boolean("Drop navigation and boilerplate. Default true."),
            "include_tags": strings("CSS selectors to keep."),
            "exclude_tags": strings("CSS selectors to remove."),
            "render": one_of(&["auto", "never", "always"], "Browser rendering. Default auto."),
            "wait_ms": int(0, 30_000, "Extra settle time after load when rendering."),
            "timeout_ms": int(1_000, 120_000, "Default 30000."),
            "max_items": int(0, 200, "How many posts, comments or reviews to list from a profile, post or place on a large platform. fields.missing names what X or Instagram did not show."),
            "tech": boolean("List what the site is built with and runs on: CMS, shop, analytics, booking, chat, mail, hosting."),
            "signals": signals(),
            "solve_challenges": boolean("Solve a captcha in the browser. Needs a configured solver; costs money. Set timeout_ms to 120000."),
        }),
        &["url"],
    )
}
fn signals() -> Value {
    json!({
        "type": "array",
        "items": object(
            json!({
                "name": string("What it is called in the answer."),
                "look_for": strings("Any of: a word, host or file name; `acme*`; `acme ~ payroll` for words near each other; `link:`, `image:`, `script:`, `text:` or `dns:` before it to look only there; `logo:<image URL>` compares pictures."),
            }),
            &["name", "look_for"],
        ),
        "description": "Does the site use these products? Reads the page and the likeliest others of the site. Answers yes with proof, no, or unclear.",
    })
}
fn crawl_schema() -> Value {
    object(
        json!({
            "url": string("Start URL of a new crawl."),
            "urls": strings("Instead of url: read exactly these pages, e.g. a list of sites with signals or tech."),
            "tech": boolean("As in scrape."),
            "signals": { "type": "array", "items": { "type": "object" }, "description": "As in scrape: [{name, look_for}]." },
            "job_id": string("Existing crawl to wait for or read."),
            "cursor": string("next_cursor of the previous result. Without a next_cursor there are no more pages for now."),
            "cancel": boolean("Stop the crawl in job_id."),
            "limit": int(1, 1_000, "Maximum pages. Default 100."),
            "max_depth": int(0, 20, "Link hops from url. Default 5."),
            "include_paths": strings("Regexes the URL path must match."),
            "exclude_paths": strings("Regexes that exclude a URL path."),
            "allow_subdomains": boolean("Follow links to subdomains."),
            "wait_ms": wait_ms(crate::ops::CRAWL_WAIT_MS),
        }),
        &[],
    )
}
fn map_schema() -> Value {
    object(
        json!({
            "url": string("Absolute http(s) URL of the site."),
            "search": string("Only links that mention any of these words, best match first."),
            "limit": int(1, 5_000, "Default 500."),
            "include_subdomains": boolean("Default false."),
        }),
        &["url"],
    )
}
fn create_properties() -> Value {
    json!({
        "profile_id": string("Reuse saved cookies and logins under this name. One live session per profile."),
        "timeout_secs": int(60, 86_400, "Session lifetime. Default 3600."),
        "keep_alive": boolean("Survive client disconnects until the timeout."),
    })
}
fn act_properties() -> Value {
    json!({
        "action": one_of(&ACTIONS, "What to do. snapshot shows the whole page, find only matching lines."),
        "ref": string("Element, e.g. e12 (click, fill, select, hover, drag, upload)."),
        "to": string("Ref to drop on (drag)."),
        "text": string("Text to enter (fill), wait for (wait_for), look for (find) or answer a prompt with (answer_dialog)."),
        "files": strings("Files in the session's upload folder (upload)."),
        "accept": boolean("Accept or dismiss the next dialog (answer_dialog). Unanswered ones are dismissed."),
        "tab": string("Tab id, e.g. t2 (switch_tab, close_tab)."),
        "value": string("Option to choose (select)."),
        "url": string("Where to go (navigate)."),
        "key": string("Key or chord such as Enter or Control+A (press)."),
        "delta_x": { "type": "number", "description": "Pixels (scroll)." },
        "delta_y": { "type": "number", "description": "Pixels (scroll)." },
        "timeout_ms": int(0, 60_000, "Longest wait (wait_for). Default 10000."),
        "expression": string("JavaScript to run in the page (evaluate)."),
        "screenshot": boolean("Attach a PNG."),
    })
}
fn handoff_properties() -> Value {
    json!({
        "reason": string("Shown to the human, e.g. \"Please complete the 2FA prompt\"."),
        "takeover_id": string("Handoff to wait for."),
        "wait_ms": wait_ms(crate::ops::HANDOFF_WAIT_MS),
    })
}
fn session_id() -> Value {
    json!({ "session_id": string("Browser session id.") })
}
fn create_schema() -> Value {
    object(create_properties(), &[])
}
fn act_schema() -> Value {
    object(
        merge(&[session_id(), act_properties()]),
        &["session_id", "action"],
    )
}
fn handoff_schema() -> Value {
    object(merge(&[session_id(), handoff_properties()]), &[])
}
fn close_schema() -> Value {
    object(session_id(), &["session_id"])
}
fn status_schema() -> Value {
    object(
        json!({
            "job_id": string("Crawl job to look up."),
            "takeover_id": string("Handoff to look up."),
        }),
        &[],
    )
}
fn session_schema() -> Value {
    let op = json!({ "op": one_of(&["create", "list", "act", "handoff", "close"], "What to do.") });
    object(
        merge(&[
            op,
            session_id(),
            create_properties(),
            act_properties(),
            handoff_properties(),
        ]),
        &["op"],
    )
}

fn tool(name: &str, title: &str, description: &str, schema: Value, read_only: bool) -> Value {
    json!({
        "name": name,
        "title": title,
        "description": description,
        "inputSchema": schema,
        "annotations": { "readOnlyHint": read_only, "openWorldHint": true },
    })
}

fn compact() -> Value {
    let execute = object(
        json!({
            "code": string("Program body. Must return a JSON value."),
            "timeout_ms": int(1_000, crate::script::MAX_TIMEOUT_MS, "Default 50000."),
        }),
        &["code"],
    );
    json!([
        tool(
            "sonde_execute",
            "Run a web program",
            EXECUTE,
            execute,
            false
        ),
        tool("sonde_search", "Web search", SEARCH, search_schema(), true),
        tool(
            "sonde_scrape",
            "Scrape a page",
            SCRAPE,
            scrape_schema(),
            true
        ),
        tool(
            "sonde_session",
            "Browser session",
            SESSION,
            session_schema(),
            false
        ),
        tool("sonde_status", "Status", STATUS, status_schema(), true),
    ])
}

fn full() -> Value {
    json!([
        tool("sonde_search", "Web search", SEARCH, search_schema(), true),
        tool(
            "sonde_scrape",
            "Scrape a page",
            SCRAPE,
            scrape_schema(),
            true
        ),
        tool("sonde_crawl", "Crawl a site", CRAWL, crawl_schema(), false),
        tool("sonde_map", "Map a site", MAP, map_schema(), true),
        tool(
            "sonde_session_create",
            "Open a browser",
            CREATE,
            create_schema(),
            false
        ),
        tool(
            "sonde_session_act",
            "Act in a browser",
            ACT,
            act_schema(),
            false
        ),
        tool(
            "sonde_session_handoff",
            "Hand to a human",
            HANDOFF,
            handoff_schema(),
            false
        ),
        tool(
            "sonde_session_close",
            "Close a browser",
            CLOSE,
            close_schema(),
            false
        ),
        tool("sonde_status", "Status", STATUS, status_schema(), true),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listed_names_match_the_constants() {
        for (mode, names) in [
            (McpClientMode::CompactExecute, &COMPACT_TOOLS[..]),
            (McpClientMode::FullTyped, &FULL_TOOLS[..]),
        ] {
            let got: Vec<_> = tools(mode)
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t["name"].as_str().unwrap())
                .collect();
            assert_eq!(got, names);
        }
    }

    #[test]
    fn both_listings_stay_small() {
        for mode in [McpClientMode::CompactExecute, McpClientMode::FullTyped] {
            let bytes = tools(mode).to_string().len();
            assert!(bytes < 15 * 1024, "{mode:?}: {bytes}");
        }
    }

    #[test]
    fn only_opencode_gets_typed_tools() {
        for name in ["opencode", "OpenCode"] {
            assert_eq!(mode_for_client(Some(name)), McpClientMode::FullTyped);
        }
        for name in [
            Some("claude-code"),
            Some("codex-mcp-client"),
            Some("hermes"),
            Some("cursor-vscode"),
            Some(""),
            None,
        ] {
            assert_eq!(mode_for_client(name), McpClientMode::CompactExecute);
        }
    }
}
