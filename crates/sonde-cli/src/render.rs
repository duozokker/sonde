//! Human and JSON output. Web content is always marked and stripped of terminal
//! control sequences.

use crate::{args::Format, ops::Reply};
use serde_json::{Value, json};
use sonde_proto::{
    Answer, ChallengeKind, Contacts, CrawlItem, ErrorCode, ExtractedPage, PageChange, PageLink,
    SessionInfo, SignalAnswer, SondeError, SondeResult, Tech, UNTRUSTED_PREFIX,
};
use std::fmt::Write as _;

/// Drop control characters (ANSI escapes and the like) but keep newlines and tabs.
pub(crate) fn clean(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

/// `clean` on a single line, so page text cannot forge extra output lines.
pub(crate) fn line(s: &str) -> String {
    clean(s).split_whitespace().collect::<Vec<_>>().join(" ")
}

/// One line of JSON. serde escapes C0 controls; this also escapes DEL and C1,
/// which some terminals obey.
pub(crate) fn json_line(value: &Value) -> String {
    let raw = value.to_string();
    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
        if ('\u{7f}'..='\u{9f}').contains(&c) {
            let _ = write!(out, "\\u{:04x}", u32::from(c));
        } else {
            out.push(c);
        }
    }
    out
}

/// The next step for errors that arrive without one.
fn default_fix(code: ErrorCode) -> &'static str {
    match code {
        ErrorCode::InvalidRequest => "Run `sonde <command> --help` and correct the arguments.",
        ErrorCode::Unauthorized | ErrorCode::Forbidden => {
            "Set SONDE_API_TOKEN to the daemon's token."
        }
        ErrorCode::EgressBlocked => "Use a public http(s) URL; private addresses are blocked.",
        ErrorCode::NotFound => "Check the id with `sonde session list`.",
        ErrorCode::NotConfigured => "Set the missing option; see `sonde serve --help`.",
        ErrorCode::BrowserUnavailable => "Install Chromium or set SONDE_CHROMIUM_PATH.",
        ErrorCode::Storage => "Check that the path exists and is writable.",
        ErrorCode::ConnectFailed => "Check the address, or start the daemon with `sonde serve`.",
        c if c.is_retryable() => "Retry in a moment.",
        _ => "Rerun with SONDE_LOG=debug for details.",
    }
}

pub(crate) fn with_default_fix(mut e: SondeError) -> SondeError {
    if e.fix.is_none() {
        e.fix = Some(default_fix(e.code).into());
    }
    e
}

pub(crate) fn error_text(e: &SondeError) -> String {
    format!(
        "error: {} [{}]\nfix: {}\n",
        line(&e.message),
        e.code,
        line(e.fix.as_deref().unwrap_or_else(|| default_fix(e.code)))
    )
}

/// What one command prints.
pub(crate) struct Rendered {
    /// stdout.
    pub out: String,
    /// stderr: summaries that must not pollute piped content.
    pub err: String,
}

fn value<T: serde::Serialize>(v: &T) -> SondeResult<Value> {
    Ok(serde_json::to_value(v)?)
}

fn untrusted(mut v: Value) -> Value {
    if let Value::Object(map) = &mut v {
        map.insert("_meta".into(), json!({ "untrustedContent": true }));
    }
    v
}

pub(crate) fn reply_json(reply: &Reply) -> SondeResult<Value> {
    Ok(match reply {
        Reply::Search(r) => untrusted(value(r)?),
        Reply::Scrape(r) => untrusted(value(r)?),
        Reply::Crawl {
            job,
            items,
            changes,
        } => {
            let mut v = json!({ "job": job, "items": items });
            if let Some(changes) = changes {
                v["changes"] = value(changes)?;
            }
            untrusted(v)
        }
        Reply::Map(r) => untrusted(value(r)?),
        Reply::Session(s) => value(s)?,
        Reply::Sessions(s) => json!({ "sessions": s }),
        Reply::Snapshot(s) => untrusted(value(s)?),
        // The URL carries the ticket; repeating the bare token adds nothing.
        Reply::Handoff(t) => json!({
            "takeover_id": t.takeover_id,
            "session_id": t.session_id,
            "url": t.url,
            "expires_at": t.expires_at,
        }),
    })
}

fn framed(body: &str) -> String {
    format!("{UNTRUSTED_PREFIX}\n\n{body}")
}

fn session_row(s: &SessionInfo) -> String {
    // Serialized name (`in_takeover`), not the Rust variant.
    let state = serde_json::to_value(s.state)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default();
    format!(
        "{}  {state:<11}  expires {}{}{}\n",
        s.id,
        s.expires_at.format("%Y-%m-%d %H:%M:%SZ"),
        s.profile_id
            .as_deref()
            .map(|p| format!("  profile {}", line(p)))
            .unwrap_or_default(),
        if s.has_proxy { "  proxy" } else { "" },
    )
}

fn contact_rows(c: &Contacts) -> String {
    let mut rows: Vec<String> = Vec::new();
    rows.extend(c.emails.iter().map(|e| format!("email    {}", line(e))));
    rows.extend(c.phones.iter().map(|p| format!("phone    {}", line(p))));
    for s in &c.socials {
        rows.push(format!("{:<8} {}", line(&s.network), line(&s.url)));
    }
    rows.extend(
        c.imprint_url
            .iter()
            .map(|u| format!("imprint  {}", line(u))),
    );
    rows.join("\n")
}

fn crawl_row(item: &CrawlItem) -> String {
    match (&item.result, &item.error) {
        (Some(r), _) => format!(
            "{:<4} {:>6}w  {}\n",
            r.status,
            r.page.word_count,
            line(&item.url)
        ),
        (None, e) => format!(
            "ERR          {}  {}\n",
            line(&item.url),
            e.as_ref().map(|e| line(&e.message)).unwrap_or_default()
        ),
    }
}

/// What was asked of this page: its signals, or else one format.
fn content(page: &ExtractedPage, format: Format) -> Option<String> {
    if !page.signals.is_empty() {
        return Some(signal_rows(page));
    }
    match format {
        Format::Html => page.html.clone(),
        Format::Text => page.text.clone(),
        Format::Links => {
            let row = |l: &PageLink| format!("{}  {}", line(&l.url), line(&l.text));
            Some(page.links.iter().map(row).collect::<Vec<_>>().join("\n"))
        }
        Format::Images => Some(page.images.join("\n")),
        Format::Contacts => page.contacts.as_ref().map(contact_rows),
        Format::Tech => Some(
            page.tech
                .iter()
                .map(tech_row)
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        Format::Markdown => page.markdown.clone(),
    }
}

fn tech_row(t: &Tech) -> String {
    let version = t
        .version
        .as_ref()
        .map(|v| format!(" {}", line(v)))
        .unwrap_or_default();
    let category = t.categories.first().map_or("Other", String::as_str);
    format!(
        "{category:<24} {}{}  ({})",
        line(&t.name),
        version,
        line(&t.evidence)
    )
}

fn signal_rows(page: &ExtractedPage) -> String {
    let row = |a: &SignalAnswer| {
        let text = |o: &Option<String>| line(o.as_deref().unwrap_or_default());
        let (answer, why) = match a.answer {
            Answer::Yes => (
                "yes",
                format!(
                    "{}: {}  on {}",
                    text(&a.place),
                    text(&a.snippet),
                    text(&a.url)
                ),
            ),
            Answer::No if a.mute_images.is_empty() => ("no", format!("{} pages read", a.pages)),
            Answer::No => (
                "no",
                format!(
                    "{} pages read, {} images without a name",
                    a.pages,
                    a.mute_images.len()
                ),
            ),
            Answer::Unclear => ("unclear", text(&a.reason)),
        };
        format!("{answer:<7}  {}  {}  {why}", line(&a.name), line(&page.url))
    };
    page.signals.iter().map(row).collect::<Vec<_>>().join("\n")
}

pub(crate) fn reply_human(reply: &Reply, format: Format) -> Rendered {
    let (mut out, mut err) = (String::new(), String::new());
    match reply {
        Reply::Search(r) => {
            let mut body = String::new();
            for (i, hit) in r.results.iter().enumerate() {
                let _ = writeln!(body, "{}. {}", i + 1, line(&hit.title));
                let _ = writeln!(body, "   {}", line(&hit.url));
                if !hit.snippet.is_empty() {
                    let _ = writeln!(body, "   {}", line(&hit.snippet));
                }
                for (name, value) in &hit.fields {
                    let text = value
                        .as_str()
                        .map_or_else(|| value.to_string(), str::to_owned);
                    let _ = writeln!(body, "   {}: {}", line(name), line(&text));
                }
            }
            for (name, found) in [("Suggestions", &r.suggestions), ("Questions", &r.questions)] {
                if !found.is_empty() {
                    let _ = writeln!(body, "{name}: {}", line(&found.join("; ")));
                }
            }
            if let Some(rank) = &r.rank {
                let _ = writeln!(body, "{}", line(&rank.to_string()));
            }
            out = if body.is_empty() {
                "No results.\n".into()
            } else {
                framed(&body)
            };
            let _ = writeln!(
                err,
                "{} results · {} · {} ms",
                r.results.len(),
                line(&r.engines_used.join(", ")),
                r.response_time_ms
            );
            for f in &r.engines_failed {
                let _ = writeln!(
                    err,
                    "note: {} failed: {}",
                    line(&f.engine),
                    line(&f.error.message)
                );
            }
            // Several engines usually fail for one reason.
            let fixes: std::collections::BTreeSet<_> = r
                .engines_failed
                .iter()
                .filter_map(|f| f.error.fix.as_deref())
                .collect();
            for fix in fixes {
                let _ = writeln!(err, "fix: {}", line(fix));
            }
        }
        Reply::Scrape(r) => {
            let page = &r.page;
            let content = content(page, format);
            out = match content.filter(|c| !c.is_empty()) {
                Some(c) => framed(&format!("{}\n", clean(&c).trim_end())),
                None => "No content in this format.\n".into(),
            };
            let _ = writeln!(
                err,
                "{} · {} words · {} ms{} · {}",
                r.status,
                page.word_count,
                r.elapsed_ms,
                if r.rendered { " · rendered" } else { "" },
                line(&page.final_url)
            );
            if r.challenge.kind == ChallengeKind::EmptySpaShell {
                let _ = writeln!(
                    err,
                    "note: this page seems to be filled in by scripts, which did not run\nfix: install Chromium, then retry with --js"
                );
            } else if r.challenge.kind == ChallengeKind::RateLimited {
                err.push_str("note: the target is rate limiting this address\nfix: wait before retrying, or use --proxy\n");
            } else if matches!(
                r.challenge.kind,
                ChallengeKind::LoginRequired | ChallengeKind::Refused
            ) {
                let e = r.challenge.to_error();
                let _ = writeln!(
                    err,
                    "note: {}\nfix: {}",
                    e.message,
                    e.fix.unwrap_or_default()
                );
            } else if r.challenge.kind != ChallengeKind::None {
                let _ = writeln!(
                    err,
                    "note: the target showed a bot wall ({:?})\nfix: retry with --js or --proxy",
                    r.challenge.kind
                );
            }
        }
        Reply::Crawl {
            job,
            items,
            changes,
        } => {
            if !items.is_empty() {
                let row = |item: &CrawlItem| {
                    let page = item.result.as_ref().map(|r| &r.page);
                    match page.and_then(|p| Some((p, content(p, format)?))) {
                        Some((p, c)) if !p.signals.is_empty() => format!("{}\n", clean(&c)),
                        Some((_, c)) if !c.is_empty() => {
                            format!("# {}\n{}\n\n", line(&item.url), clean(&c).trim_end())
                        }
                        _ => crawl_row(item),
                    }
                };
                out = framed(&items.iter().map(row).collect::<String>());
            }
            let summary = format!(
                "{:?} · {}/{} pages · {} failed · job {}\n",
                job.status, job.completed, job.total, job.failed, job.id
            );
            // Without pages the job line is the result.
            if items.is_empty() {
                out = summary;
            } else {
                err = summary;
            }
            if let Some(c) = changes {
                let since = if c.previous.is_some() {
                    "since the last crawl"
                } else {
                    "in the first crawl"
                };
                let _ = writeln!(
                    err,
                    "{} new · {} changed · {} removed · {} same · {} unchecked {since}",
                    c.new, c.changed, c.removed, c.same, c.unchecked
                );
                // On a first crawl that is every page above.
                let news = c.pages.iter().filter(|_| c.previous.is_some());
                for page in news.filter(|p| p.change != PageChange::Same) {
                    let _ = writeln!(err, "{:?}  {}", page.change, line(&page.url));
                }
            }
            if let Some(e) = &job.error {
                err.push_str(&error_text(e));
            }
        }
        Reply::Map(r) => {
            let body: String = r
                .links
                .iter()
                .map(|l| match &l.title {
                    Some(t) => format!("{}  {}\n", line(&l.url), line(t)),
                    None => format!("{}\n", line(&l.url)),
                })
                .collect();
            out = if r.links.is_empty() {
                "No links found.\n".into()
            } else {
                framed(&body)
            };
            let _ = writeln!(
                err,
                "{} links · {} ms{}",
                r.links.len(),
                r.elapsed_ms,
                if r.truncated {
                    " · truncated, raise --limit"
                } else {
                    ""
                }
            );
        }
        Reply::Session(s) => out = session_row(s),
        Reply::Sessions(all) => {
            out = if all.is_empty() {
                "No sessions.\n".into()
            } else {
                all.iter().map(session_row).collect()
            };
        }
        Reply::Snapshot(s) => {
            let mut body = format!(
                "{}\n{}\n\n{}\n",
                line(&s.title),
                line(&s.url),
                clean(&s.text)
            );
            for t in &s.tabs {
                let active = if t.active { " (active)" } else { "" };
                let (title, url) = (line(&t.title), line(&t.url));
                let _ = writeln!(body, "tab {}{active}: {title}  {url}", line(&t.id));
            }
            for d in &s.dialogs {
                let done = if d.accepted { "accepted" } else { "dismissed" };
                let _ = writeln!(body, "{done} {}: {}", line(&d.kind), line(&d.message));
            }
            if let Some(result) = &s.eval_result {
                let _ = writeln!(body, "\neval: {}", json_line(result));
            }
            out = framed(&body);
            if s.upload_dir.is_some() {
                err.push_str("note: the page asks for a file\nfix: choose one with `sonde session act <id> upload <ref> <file>`\n");
            }
        }
        Reply::Handoff(t) => {
            out = format!(
                "Open this single-use link to take over session {}:\n{}\n",
                t.session_id,
                t.url.expose()
            );
            let _ = writeln!(
                err,
                "takeover {} · link expires {}",
                t.takeover_id,
                t.expires_at.format("%Y-%m-%d %H:%M:%SZ")
            );
        }
    }
    Rendered { out, err }
}
