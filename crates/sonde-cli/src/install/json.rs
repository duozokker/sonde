//! Byte-preserving edits of JSON and JSONC: only our member is inserted or cut, so
//! comments, key order and formatting survive.

use super::{AgentKind, Edit, NAME, is_ours, manual};
use serde_json::{Value, json};
use sonde_proto::SondeResult;
use std::ops::Range;

const MAX_DEPTH: usize = 128;

struct Member {
    key: String,
    key_start: usize,
    value: Range<usize>,
}

/// Index of the next byte that is neither whitespace nor part of a comment.
fn skip(s: &[u8], mut i: usize) -> usize {
    loop {
        match s.get(i..) {
            Some([c, ..]) if c.is_ascii_whitespace() => i += 1,
            Some([b'/', b'/', ..]) => {
                while i < s.len() && s[i] != b'\n' {
                    i += 1;
                }
            }
            Some([b'/', b'*', ..]) => {
                i += 2;
                while i < s.len() && !s[i..].starts_with(b"*/") {
                    i += 1;
                }
                i = (i + 2).min(s.len());
            }
            _ => return i,
        }
    }
}

/// End of the string starting at `i`.
fn string_end(s: &[u8], mut i: usize) -> Option<usize> {
    i += 1;
    while let Some(&c) = s.get(i) {
        match c {
            b'\\' => i += 2,
            b'"' => return Some(i + 1),
            _ => i += 1,
        }
    }
    None
}

fn value_end(s: &[u8], i: usize, depth: usize) -> Option<usize> {
    if depth > MAX_DEPTH {
        return None;
    }
    match *s.get(i)? {
        b'"' => string_end(s, i),
        open @ (b'{' | b'[') => {
            let close = if open == b'{' { b'}' } else { b']' };
            let mut j = skip(s, i + 1);
            loop {
                match *s.get(j)? {
                    c if c == close => return Some(j + 1),
                    b',' | b':' => j = skip(s, j + 1),
                    _ => j = skip(s, value_end(s, j, depth + 1)?),
                }
            }
        }
        _ => {
            let mut j = i;
            while s
                .get(j)
                .is_some_and(|c| c.is_ascii_alphanumeric() || b"+-.".contains(c))
            {
                j += 1;
            }
            (j > i).then_some(j)
        }
    }
}

/// Members of the object whose `{` is at `open`.
fn members(text: &str, open: usize) -> Option<Vec<Member>> {
    let s = text.as_bytes();
    let mut out = Vec::new();
    let mut i = skip(s, open + 1);
    loop {
        match *s.get(i)? {
            b'}' => return Some(out),
            b',' => i = skip(s, i + 1),
            b'"' => {
                let end = string_end(s, i)?;
                let key = serde_json::from_str(text.get(i..end)?).ok()?;
                let colon = skip(s, end);
                if *s.get(colon)? != b':' {
                    return None;
                }
                let start = skip(s, colon + 1);
                let stop = value_end(s, start, 0)?;
                out.push(Member {
                    key,
                    key_start: i,
                    value: start..stop,
                });
                i = skip(s, stop);
            }
            _ => return None,
        }
    }
}

/// Plain JSON: comments and trailing commas removed.
fn strict(text: &str) -> Option<Value> {
    let s = text.strip_prefix('\u{feff}').unwrap_or(text).as_bytes();
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        match s[i] {
            b'"' => {
                let end = string_end(s, i)?;
                out.extend_from_slice(&s[i..end]);
                i = end;
            }
            b'/' if matches!(s.get(i + 1), Some(b'/' | b'*')) => {
                i = skip(s, i);
                out.push(b' ');
            }
            b',' if matches!(s.get(skip(s, i + 1)), Some(b'}' | b']')) => i += 1,
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    serde_json::from_slice(&out).ok()
}

/// The document with our entry, and a then-empty server map, removed.
fn without_ours(mut doc: Value, container: &str) -> Value {
    if let Some(root) = doc.as_object_mut()
        && let Some(map) = root.get_mut(container).and_then(Value::as_object_mut)
    {
        map.remove(NAME);
        if map.is_empty() {
            root.remove(container);
        }
    }
    doc
}

/// Put `member` first in the object at `open`, matching the surrounding style.
fn insert(text: &str, open: usize, existing: &[Member], key: &str, value: &Value) -> String {
    let line_start = text[..open].rfind('\n').map_or(0, |p| p + 1);
    let parent: String = text[line_start..]
        .chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect();
    let inner = existing.first().and_then(|m| {
        let start = text[..m.key_start].rfind('\n')? + 1;
        let lead = &text[start..m.key_start];
        lead.trim().is_empty().then(|| lead.to_owned())
    });
    let quoted = Value::from(key).to_string();
    let close = value_end(text.as_bytes(), open, 0).unwrap_or(text.len());
    let one_line = !existing.is_empty() && !text[open..close].contains('\n');
    let insertion = if one_line {
        format!("{quoted}: {value}, ")
    } else {
        let indent = inner.unwrap_or_else(|| format!("{parent}  "));
        let body = serde_json::to_string_pretty(value)
            .unwrap_or_else(|_| value.to_string())
            .replace('\n', &format!("\n{indent}"));
        let tail = if !existing.is_empty() {
            ",".to_owned()
        } else if text[open + 1..].starts_with('}') {
            format!("\n{parent}")
        } else {
            String::new()
        };
        format!("\n{indent}{quoted}: {body}{tail}")
    };
    format!("{}{insertion}{}", &text[..=open], &text[open + 1..])
}

/// Cut member `i`, with its comma.
fn remove_member(text: &str, open: usize, all: &[Member], i: usize) -> String {
    let s = text.as_bytes();
    let m = &all[i];
    let mut start = m.key_start;
    while start > open + 1 && s[start - 1].is_ascii_whitespace() {
        start -= 1;
    }
    let mut end = m.value.end;
    let after = skip(s, end);
    if s.get(after) == Some(&b',') {
        end = after + 1;
        // Nothing was skipped before the key: also drop the separating spaces.
        while start == m.key_start && s.get(end) == Some(&b' ') {
            end += 1;
        }
    } else if i > 0 {
        let comma = skip(s, all[i - 1].value.end);
        if s.get(comma) == Some(&b',') {
            start = comma;
        }
    }
    if all.len() == 1 {
        // `{ <ours> }` collapses back to `{}` unless a comment remains.
        let mut rest = end;
        while s.get(rest).is_some_and(u8::is_ascii_whitespace) {
            rest += 1;
        }
        if start == open + 1 && s.get(rest) == Some(&b'}') {
            end = rest;
        }
    }
    format!("{}{}", &text[..start], &text[end..])
}

fn entry(agent: AgentKind, command: &str) -> Value {
    match agent {
        AgentKind::Opencode => {
            json!({ "type": "local", "command": [command, "mcp"], "enabled": true })
        }
        AgentKind::Claude => json!({ "type": "stdio", "command": command, "args": ["mcp"] }),
        _ => json!({ "command": command, "args": ["mcp"] }),
    }
}

/// The registered command when the value is a `sonde mcp` entry.
fn registered(value: &Value, ours: &str) -> Option<String> {
    let strings = |v: &Value| -> Vec<String> {
        v.as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    };
    let (command, args) = match value.get("command")? {
        Value::String(c) => (c.clone(), strings(value.get("args")?)),
        list => {
            let mut all = strings(list).into_iter();
            (all.next()?, all.collect())
        }
    };
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    is_ours(&command, &args, ours).then_some(command)
}

pub(super) fn edit(
    agent: AgentKind,
    container: &str,
    original: &str,
    command: &str,
    remove: bool,
) -> SondeResult<Edit> {
    let text = if original.trim().is_empty() {
        "{}\n"
    } else {
        original
    };
    let before = strict(text)
        .filter(Value::is_object)
        .ok_or_else(|| manual("it is not a JSON object"))?;
    let existing = before.get(container);
    if existing.is_some_and(|v| !v.is_object()) {
        return Err(manual("the server map is not an object"));
    }
    let present = existing.and_then(|m| m.get(NAME));
    let unsupported = || manual("unsupported JSON layout");
    let root = skip(
        text.as_bytes(),
        usize::from(text.starts_with('\u{feff}')) * 3,
    );
    let top = members(text, root).ok_or_else(unsupported)?;
    // Duplicate keys: the last one wins, as in every JSON reader.
    let map = top.iter().rfind(|m| m.key == container);

    let (new_text, snippet) = match (present, remove) {
        (None, true) => return Ok(Edit::Absent),
        (Some(found), false) => {
            return Ok(registered(found, command).map_or(Edit::Foreign, Edit::Present));
        }
        (Some(found), true) => {
            if registered(found, command).is_none() {
                return Ok(Edit::Foreign);
            }
            let open = map.ok_or_else(unsupported)?.value.start;
            let inner = members(text, open).ok_or_else(unsupported)?;
            let i = inner
                .iter()
                .rposition(|m| m.key == NAME)
                .ok_or_else(unsupported)?;
            (remove_member(text, open, &inner, i), String::new())
        }
        (None, false) => {
            let value = entry(agent, command);
            let new_text = match map {
                Some(m) => {
                    let inner = members(text, m.value.start).ok_or_else(unsupported)?;
                    insert(text, m.value.start, &inner, NAME, &value)
                }
                None => insert(text, root, &top, container, &json!({ NAME: value.clone() })),
            };
            (new_text, json!({ NAME: value }).to_string())
        }
    };

    let after = strict(&new_text).ok_or_else(unsupported)?;
    let entry_is_there = after.get(container).and_then(|m| m.get(NAME)).is_some();
    if entry_is_there == remove || without_ours(after, container) != without_ours(before, container)
    {
        return Err(manual("the edit would change other settings"));
    }
    Ok(Edit::Change {
        text: new_text,
        entry: snippet,
    })
}
