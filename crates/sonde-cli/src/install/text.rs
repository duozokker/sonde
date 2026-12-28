//! Line-based edits of TOML (Codex) and YAML (Hermes), verified by a real parser.

use super::{Edit, NAME, is_ours, manual};
use serde_json::Value as Json;
use sonde_proto::SondeResult;
use yaml_rust2::{Yaml, YamlLoader};

fn indent_of(line: &str) -> usize {
    line.len() - line.trim_start_matches(' ').len()
}

fn is_blank(line: &str) -> bool {
    let t = line.trim();
    t.is_empty() || t.starts_with('#')
}

fn quoted(s: &str) -> String {
    // A JSON string is a valid TOML basic string and YAML double-quoted scalar.
    Json::from(s).to_string()
}

fn ensure_newline(s: &mut String) {
    if !s.is_empty() && !s.ends_with('\n') {
        s.push('\n');
    }
}

// ── TOML ───────────────────────────────────────────────────────────────────────

fn toml_parse(text: &str) -> SondeResult<toml::Table> {
    text.parse().map_err(|_| manual("it is not valid TOML"))
}

fn toml_entry(doc: &toml::Table) -> Option<&toml::Value> {
    doc.get("mcp_servers")?.as_table()?.get(NAME)
}

fn toml_without(mut doc: toml::Table) -> toml::Table {
    if let Some(map) = doc
        .get_mut("mcp_servers")
        .and_then(toml::Value::as_table_mut)
    {
        map.remove(NAME);
        if map.is_empty() {
            doc.remove("mcp_servers");
        }
    }
    doc
}

fn toml_registered(entry: &toml::Value, ours: &str) -> Option<String> {
    let command = entry.get("command")?.as_str()?;
    let args: Vec<&str> = entry
        .get("args")?
        .as_array()?
        .iter()
        .filter_map(toml::Value::as_str)
        .collect();
    is_ours(command, &args, ours).then(|| command.to_owned())
}

/// `[mcp_servers.sonde]` or one of its sub-tables.
fn is_our_header(line: &str) -> bool {
    let Some(inner) = line.trim().strip_prefix('[') else {
        return false;
    };
    let name: String = inner
        .split(']')
        .next()
        .unwrap_or_default()
        .chars()
        .filter(|c| !matches!(c, ' ' | '"' | '\''))
        .collect();
    name == "mcp_servers.sonde" || name.starts_with("mcp_servers.sonde.")
}

/// Cut our tables, leaving comments that precede the next table.
fn toml_cut(text: &str) -> String {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let mut keep = vec![true; lines.len()];
    let mut i = 0;
    while i < lines.len() {
        if !is_our_header(lines[i]) {
            i += 1;
            continue;
        }
        let mut last = i;
        let mut j = i + 1;
        while j < lines.len() && !lines[j].trim_start().starts_with('[') {
            if !is_blank(lines[j]) {
                last = j;
            }
            j += 1;
        }
        keep[i..=last].fill(false);
        // The separator line added on install.
        if i > 0 && lines[i - 1].trim().is_empty() {
            keep[i - 1] = false;
        }
        i = last + 1;
    }
    lines
        .iter()
        .zip(keep)
        .filter_map(|(l, k)| k.then_some(*l))
        .collect()
}

pub(super) fn toml_edit(text: &str, command: &str, remove: bool) -> SondeResult<Edit> {
    let before = toml_parse(text)?;
    let present = toml_entry(&before);
    let (new_text, entry) = match (present, remove) {
        (None, true) => return Ok(Edit::Absent),
        (Some(found), false) => {
            return Ok(toml_registered(found, command).map_or(Edit::Foreign, Edit::Present));
        }
        (Some(found), true) => {
            if toml_registered(found, command).is_none() {
                return Ok(Edit::Foreign);
            }
            (toml_cut(text), String::new())
        }
        (None, false) => {
            let entry = format!(
                "[mcp_servers.sonde]\ncommand = {}\nargs = [\"mcp\"]\n",
                quoted(command)
            );
            let mut out = text.to_owned();
            ensure_newline(&mut out);
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&entry);
            (out, entry)
        }
    };
    let after = toml_parse(&new_text)?;
    if toml_entry(&after).is_some() == remove || toml_without(after) != toml_without(before) {
        return Err(manual("unsupported TOML layout for mcp_servers"));
    }
    Ok(Edit::Change {
        text: new_text,
        entry,
    })
}

// ── YAML ───────────────────────────────────────────────────────────────────────

fn yaml_parse(text: &str) -> SondeResult<Yaml> {
    let mut docs = YamlLoader::load_from_str(text).map_err(|_| manual("it is not valid YAML"))?;
    if docs.len() > 1 {
        return Err(manual("it holds several YAML documents"));
    }
    match docs.pop() {
        None | Some(Yaml::Null) => Ok(Yaml::Hash(Default::default())),
        Some(doc @ Yaml::Hash(_)) => Ok(doc),
        Some(_) => Err(manual("its top level is not a mapping")),
    }
}

fn key(s: &str) -> Yaml {
    Yaml::String(s.to_owned())
}

fn yaml_entry(doc: &Yaml) -> Option<&Yaml> {
    doc.as_hash()?
        .get(&key("mcp_servers"))?
        .as_hash()?
        .get(&key(NAME))
}

fn yaml_without(mut doc: Yaml) -> Yaml {
    let Yaml::Hash(root) = &mut doc else {
        return doc;
    };
    let empty = match root.get_mut(&key("mcp_servers")) {
        Some(Yaml::Hash(map)) => {
            map.remove(&key(NAME));
            map.is_empty()
        }
        Some(Yaml::Null) => true,
        _ => false,
    };
    if empty {
        root.remove(&key("mcp_servers"));
    }
    doc
}

fn yaml_registered(entry: &Yaml, ours: &str) -> Option<String> {
    let map = entry.as_hash()?;
    let command = map.get(&key("command"))?.as_str()?;
    let args: Vec<&str> = map
        .get(&key("args"))?
        .as_vec()?
        .iter()
        .filter_map(Yaml::as_str)
        .collect();
    is_ours(command, &args, ours).then(|| command.to_owned())
}

/// The top-level `mcp_servers:` line and what follows its colon.
fn yaml_map_line(lines: &[String]) -> Option<(usize, &str)> {
    lines.iter().enumerate().find_map(|(i, l)| {
        let rest = l.strip_prefix("mcp_servers:")?;
        Some((i, rest.split(" #").next().unwrap_or_default().trim()))
    })
}

/// Indent of the server entries under `mcp_servers`.
fn child_indent(lines: &[String], map: usize) -> Option<usize> {
    lines[map + 1..]
        .iter()
        .find(|l| !is_blank(l))
        .map(|l| indent_of(l))
        .filter(|n| *n > 0)
}

fn yaml_insert(text: &str, command: &str) -> SondeResult<(String, String)> {
    let mut lines: Vec<String> = text.split_inclusive('\n').map(str::to_owned).collect();
    let found = yaml_map_line(&lines).map(|(i, rest)| (i, rest.to_owned()));
    let indent = found
        .as_ref()
        .and_then(|(i, _)| child_indent(&lines, *i))
        .unwrap_or(2);
    let pad = " ".repeat(indent);
    let entry = format!(
        "{pad}sonde:\n{pad}{pad}command: {}\n{pad}{pad}args: [\"mcp\"]\n",
        quoted(command)
    );
    let out = match found {
        None => {
            let mut out = text.to_owned();
            ensure_newline(&mut out);
            out.push_str("mcp_servers:\n");
            out.push_str(&entry);
            out
        }
        Some((i, rest)) => {
            match rest.as_str() {
                "" | "#" => {}
                "{}" => lines[i] = lines[i].replacen(" {}", "", 1),
                r if r.starts_with('#') => {}
                _ => return Err(manual("mcp_servers is written inline")),
            }
            ensure_newline(&mut lines[i]);
            lines.insert(i + 1, entry.clone());
            lines.concat()
        }
    };
    Ok((out, format!("mcp_servers:\n{entry}")))
}

fn yaml_cut(text: &str) -> SondeResult<String> {
    let mut lines: Vec<String> = text.split_inclusive('\n').map(str::to_owned).collect();
    let unsupported = || manual("unsupported YAML layout for mcp_servers");
    let map = yaml_map_line(&lines).ok_or_else(unsupported)?.0;
    let indent = child_indent(&lines, map).ok_or_else(unsupported)?;
    let start = (map + 1..lines.len())
        .take_while(|&i| is_blank(&lines[i]) || indent_of(&lines[i]) >= indent)
        .find(|&i| {
            let t = lines[i].trim_start();
            indent_of(&lines[i]) == indent
                && ["sonde:", "\"sonde\":", "'sonde':"]
                    .iter()
                    .any(|p| t.starts_with(p))
        })
        .ok_or_else(unsupported)?;
    let mut last = start;
    for (i, l) in lines.iter().enumerate().skip(start + 1) {
        if l.trim().is_empty() {
            continue;
        }
        if indent_of(l) <= indent {
            break;
        }
        last = i;
    }
    lines.drain(start..=last);
    // An entry-less `mcp_servers:` would read as null.
    if child_indent(&lines, map).is_none() {
        lines[map] = lines[map].replacen("mcp_servers:", "mcp_servers: {}", 1);
    }
    Ok(lines.concat())
}

pub(super) fn yaml_edit(text: &str, command: &str, remove: bool) -> SondeResult<Edit> {
    let before = yaml_parse(text)?;
    let present = yaml_entry(&before);
    let (new_text, entry) = match (present, remove) {
        (None, true) => return Ok(Edit::Absent),
        (Some(found), false) => {
            return Ok(yaml_registered(found, command).map_or(Edit::Foreign, Edit::Present));
        }
        (Some(found), true) => {
            if yaml_registered(found, command).is_none() {
                return Ok(Edit::Foreign);
            }
            (yaml_cut(text)?, String::new())
        }
        (None, false) => yaml_insert(text, command)?,
    };
    let after = yaml_parse(&new_text)?;
    if yaml_entry(&after).is_some() == remove || yaml_without(after) != yaml_without(before) {
        return Err(manual("the edit would change other settings"));
    }
    Ok(Edit::Change {
        text: new_text,
        entry,
    })
}
