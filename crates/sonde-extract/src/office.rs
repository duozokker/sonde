//! DOCX, XLSX and PPTX to Markdown: headings, paragraphs, lists, links and tables.
//!
//! Headers, footers, notes, comments, hidden sheets and slides, and text marked as
//! deleted are left out.

use std::collections::HashMap;
use std::io::{Cursor, Read};

use chrono::{Duration, NaiveDate, NaiveDateTime};
use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};
use sonde_proto::SondeResult;
use zip::ZipArchive;

use crate::document::{Converted, MAX_DECOMPRESSED, MAX_OUTPUT, failed, too_large};

/// Cells of all tables of a file; each costs memory even when empty.
const MAX_CELLS: usize = 200_000;
const MAX_COLUMNS: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Docx,
    Xlsx,
    Pptx,
}

impl Kind {
    pub(crate) fn of(body: &[u8]) -> Option<Self> {
        if !body.starts_with(b"PK\x03\x04") {
            return None;
        }
        let main = Package::open(body)?.main_part().ok()?;
        match main.split('/').next()? {
            "word" => Some(Self::Docx),
            "xl" => Some(Self::Xlsx),
            "ppt" => Some(Self::Pptx),
            _ => None,
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Docx => "docx",
            Self::Xlsx => "xlsx",
            Self::Pptx => "pptx",
        }
    }
}

pub(crate) fn convert(kind: Kind, body: &[u8]) -> SondeResult<Converted> {
    let mut package = Package::open(body).ok_or_else(damaged)?;
    let main = package.main_part()?;
    let mut out = Output::default();
    match kind {
        Kind::Docx => docx(&mut package, &main, &mut out)?,
        Kind::Xlsx => xlsx(&mut package, &main, &mut out)?,
        Kind::Pptx => pptx(&mut package, &main, &mut out)?,
    }
    let mut title = String::new();
    if let Some(xml) = package.read("docProps/core.xml")? {
        let mut inside = false;
        walk(&xml, |node| {
            match node {
                Node::Open("title", _) => inside = true,
                Node::Close("title") => inside = false,
                Node::Text(text) if inside => title.push_str(text),
                _ => {}
            }
            Next::Go
        });
    }
    let title = title.trim().to_string();
    Ok(Converted {
        markdown: out.text,
        title: Some(title).filter(|t| !t.is_empty()),
        truncated: out.full,
        ..Converted::default()
    })
}

fn damaged() -> sonde_proto::SondeError {
    failed("the Office file is damaged")
}

struct Package<'a> {
    zip: ZipArchive<Cursor<&'a [u8]>>,
    /// Decompressed bytes that may still be read.
    budget: usize,
}

impl<'a> Package<'a> {
    fn open(body: &'a [u8]) -> Option<Self> {
        Some(Self {
            zip: ZipArchive::new(Cursor::new(body)).ok()?,
            budget: MAX_DECOMPRESSED,
        })
    }

    /// `None` when there is no such part.
    fn read(&mut self, path: &str) -> SondeResult<Option<String>> {
        let Ok(file) = self.zip.by_name(path) else {
            return Ok(None);
        };
        let mut data = Vec::new();
        file.take(self.budget as u64 + 1)
            .read_to_end(&mut data)
            .map_err(|_| damaged())?;
        self.budget = self
            .budget
            .checked_sub(data.len())
            .ok_or_else(|| too_large("the decompressed Office file"))?;
        Ok(Some(String::from_utf8_lossy(&data).into_owned()))
    }

    /// Office names the main part in `_rels/.rels`; it is not always `document.xml`.
    fn main_part(&mut self) -> SondeResult<String> {
        self.relations("")?
            .into_values()
            .find(|r| r.kind.ends_with("/officeDocument"))
            .map(|r| r.target)
            .ok_or_else(damaged)
    }

    /// What `part` refers to, by relation id.
    fn relations(&mut self, part: &str) -> SondeResult<HashMap<String, Relation>> {
        let (dir, file) = part.rsplit_once('/').unwrap_or(("", part));
        let path = format!("{dir}/_rels/{file}.rels");
        let mut found = HashMap::new();
        if let Some(xml) = self.read(path.trim_start_matches('/'))? {
            walk(&xml, |node| {
                if let Node::Open("Relationship", e) = node
                    && let (Some(id), Some(target)) = (attr(e, "Id"), attr(e, "Target"))
                {
                    let external = attr(e, "TargetMode").is_some_and(|m| m == "External");
                    let target = if external {
                        target
                    } else {
                        resolve(dir, &target)
                    };
                    let kind = attr(e, "Type").unwrap_or_default();
                    found.insert(id, Relation { kind, target });
                }
                Next::Go
            });
        }
        Ok(found)
    }
}

struct Relation {
    kind: String,
    /// A URL or the path of another part.
    target: String,
}

fn resolve(dir: &str, target: &str) -> String {
    let base = if target.starts_with('/') { "" } else { dir };
    let mut path: Vec<&str> = Vec::new();
    for step in base.split('/').chain(target.split('/')) {
        match step {
            "" | "." => {}
            ".." => {
                path.pop();
            }
            _ => path.push(step),
        }
    }
    path.join("/")
}

enum Node<'a> {
    Open(&'a str, &'a BytesStart<'a>),
    Close(&'a str),
    Text(&'a str),
}

enum Next {
    Go,
    /// Pass over what the element just opened contains, and its end.
    Skip,
    Stop,
}

/// Feeds the elements of `xml` to `on`, by local name. Stops at the first syntax error.
fn walk(xml: &str, mut on: impl FnMut(Node<'_>) -> Next) {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().expand_empty_elements = true;
    // Depth inside a skipped element.
    let mut skipped = 0usize;
    while let Ok(event) = reader.read_event() {
        let next = match &event {
            Event::Eof => return,
            Event::Start(_) if skipped > 0 => {
                skipped += 1;
                continue;
            }
            Event::End(_) if skipped > 0 => {
                skipped -= 1;
                continue;
            }
            _ if skipped > 0 => continue,
            Event::Start(e) => {
                let name = e.local_name();
                on(Node::Open(name.as_ref(), e))
            }
            Event::End(e) => {
                let name = e.local_name();
                on(Node::Close(name.as_ref()))
            }
            Event::Text(t) => on(Node::Text(t)),
            Event::CData(t) => on(Node::Text(t)),
            Event::GeneralRef(r) => {
                if let Ok(Some(c)) = r.resolve_char_ref() {
                    on(Node::Text(c.encode_utf8(&mut [0; 4])))
                } else {
                    let text = quick_xml::escape::resolve_predefined_entity(r);
                    text.map_or(Next::Go, |t| on(Node::Text(t)))
                }
            }
            _ => Next::Go,
        };
        match next {
            Next::Go => {}
            Next::Skip => skipped = 1,
            Next::Stop => return,
        }
    }
}

/// By local name, or by the whole name when `name` has a prefix.
fn attr(e: &BytesStart<'_>, name: &str) -> Option<String> {
    e.attributes().with_checks(false).flatten().find_map(|a| {
        let key = if name.contains(':') {
            a.key.into_inner()
        } else {
            a.key.local_name().into_inner()
        };
        (key == name).then(|| {
            a.normalized_value(quick_xml::XmlVersion::Implicit1_0)
                .ok()
                .map(|v| v.into_owned())
        })?
    })
}

/// `<w:b/>` and the like are on unless they say otherwise.
fn is_on(value: Option<String>) -> bool {
    value.is_none_or(|v| !matches!(v.as_str(), "0" | "false"))
}

#[derive(Default)]
struct Output {
    text: String,
    after_list: bool,
    cells: usize,
    full: bool,
}

impl Output {
    fn block(&mut self, text: &str, list: bool) {
        if text.trim().is_empty() || self.full {
            return;
        }
        if !self.text.is_empty() {
            self.text.push_str(if list && self.after_list {
                "\n"
            } else {
                "\n\n"
            });
        }
        self.text.push_str(text);
        self.after_list = list;
        self.full = self.text.len() > MAX_OUTPUT;
    }

    fn heading(&mut self, level: usize, text: &str) {
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if !text.is_empty() {
            self.block(&format!("{} {text}", "#".repeat(level.clamp(1, 6))), false);
        }
    }

    fn item(&mut self, level: usize, ordered: bool, text: &str) {
        let marker = if ordered { "1." } else { "-" };
        let indent = "   ".repeat(level.min(8));
        if !text.trim().is_empty() {
            let text = text.trim().replace('\n', " ");
            self.block(&format!("{indent}{marker} {text}"), true);
        }
    }

    /// Room for `n` more cells. A table that runs out of it ends there.
    fn reserve(&mut self, n: usize) -> bool {
        self.cells += n;
        self.full |= self.cells > MAX_CELLS;
        !self.full
    }

    /// A table that was cut short because the output is full is still shown.
    fn last_table(&mut self, rows: &[Vec<String>]) {
        let full = std::mem::take(&mut self.full);
        self.table(rows);
        self.full |= full;
    }

    /// The first row becomes the header, which Markdown requires.
    fn table(&mut self, rows: &[Vec<String>]) {
        let filled = |row: &&Vec<String>| row.iter().any(|c| !c.trim().is_empty());
        let mut rows = rows.iter().filter(filled).peekable();
        let width = rows.clone().map(Vec::len).max().unwrap_or(0);
        let Some(header) = rows.next() else { return };
        let mut text = String::new();
        push_row(&mut text, header, width);
        text.push_str("\n|");
        text.push_str(&" --- |".repeat(width));
        for row in rows {
            if text.len() > MAX_OUTPUT {
                break;
            }
            text.push('\n');
            push_row(&mut text, row, 0);
        }
        self.block(&text, false);
    }
}

/// Cells missing at the end are allowed, except in the header.
fn push_row(text: &mut String, row: &[String], width: usize) {
    text.push('|');
    for i in 0..width.max(row.len()) {
        let cell = row.get(i).map_or("", String::as_str);
        let words: Vec<_> = cell.split_whitespace().collect();
        text.push(' ');
        text.push_str(&words.join(" ").replace('|', "\\|"));
        text.push_str(" |");
    }
}

#[derive(Default, Clone)]
struct Style {
    heading: Option<usize>,
    list: Option<String>,
}

#[derive(Default)]
struct Paragraph {
    text: String,
    style: Style,
    level: usize,
}

/// Paragraph styles by id. Ids are translated, names such as `heading 1` are not.
fn docx_styles(xml: &str) -> HashMap<String, Style> {
    let mut styles: HashMap<String, Style> = HashMap::new();
    let mut id = String::new();
    walk(xml, |node| {
        if let Node::Open(name, e) = node {
            let value = || attr(e, "val").unwrap_or_default();
            let style = || Style::default();
            match name {
                "style" => id = attr(e, "styleId").unwrap_or_default(),
                "name" => {
                    let name = value().to_ascii_lowercase();
                    let heading = match name.strip_prefix("heading ") {
                        Some(level) => level.parse().ok(),
                        None => (name == "title").then_some(1),
                    };
                    styles.entry(id.clone()).or_insert_with(style).heading = heading;
                }
                "numId" => {
                    styles.entry(id.clone()).or_insert_with(style).list = Some(value());
                }
                _ => {}
            }
        }
        Next::Go
    });
    styles
}

/// The levels of each list that are numbered rather than bulleted.
fn docx_numbered(xml: &str) -> HashMap<String, Vec<usize>> {
    let mut kinds: HashMap<String, Vec<usize>> = HashMap::new();
    let mut lists = HashMap::new();
    let (mut id, mut level) = (String::new(), 0);
    walk(xml, |node| {
        if let Node::Open(name, e) = node {
            match name {
                "abstractNum" => id = attr(e, "abstractNumId").unwrap_or_default(),
                "lvl" => level = number(attr(e, "ilvl")),
                "numFmt" if attr(e, "val").is_some_and(|v| v != "bullet" && v != "none") => {
                    kinds.entry(id.clone()).or_default().push(level);
                }
                "num" => id = attr(e, "numId").unwrap_or_default(),
                "abstractNumId" => {
                    lists.insert(id.clone(), attr(e, "val").unwrap_or_default());
                }
                _ => {}
            }
        }
        Next::Go
    });
    lists
        .into_iter()
        .filter_map(|(list, kind)| Some((list, kinds.get(&kind)?.clone())))
        .collect()
}

fn number(value: Option<String>) -> usize {
    value.and_then(|v| v.parse().ok()).unwrap_or(0)
}

fn docx(package: &mut Package<'_>, main: &str, out: &mut Output) -> SondeResult<()> {
    let relations = package.relations(main)?;
    let mut part = |kind: &str| -> SondeResult<String> {
        let found = relations.values().find(|r| r.kind.ends_with(kind));
        let xml = found.map(|r| package.read(&r.target)).transpose()?;
        Ok(xml.flatten().unwrap_or_default())
    };
    let styles = docx_styles(&part("/styles")?);
    let numbered = docx_numbered(&part("/numbering")?);
    let xml = package.read(main)?.ok_or_else(damaged)?;

    // Text boxes put paragraphs inside paragraphs.
    let mut paragraphs: Vec<Paragraph> = Vec::new();
    let mut link: Option<(usize, String)> = None;
    let mut rows: Vec<Vec<String>> = Vec::new();
    // Tables inside a table become text of its cell.
    let mut tables = 0usize;
    // Columns a merged cell covers besides its own.
    let mut merged = 0;
    let mut in_text = false;
    walk(&xml, |node| {
        match node {
            // `Fallback` repeats `Choice` for old readers.
            Node::Open("Fallback" | "del" | "moveFrom", _) => return Next::Skip,
            Node::Open("p", _) => paragraphs.push(Paragraph::default()),
            Node::Open("tbl", _) => tables += 1,
            Node::Open("tr", _) if tables == 1 => rows.push(Vec::new()),
            Node::Open("tc", _) if tables == 1 && out.reserve(1) => {
                rows.last_mut()
                    .into_iter()
                    .for_each(|r| r.push(String::new()));
            }
            Node::Open("gridSpan", e) if tables == 1 => {
                merged = number(attr(e, "val")).clamp(1, MAX_COLUMNS) - 1;
            }
            Node::Close("tc") if tables == 1 => {
                let empty = std::mem::take(&mut merged);
                if let Some(row) = rows.last_mut()
                    && out.reserve(empty)
                {
                    row.extend(std::iter::repeat_n(String::new(), empty));
                }
            }
            Node::Open("t", _) => in_text = true,
            Node::Close("t") => in_text = false,
            Node::Text(text) if in_text => {
                paragraphs
                    .last_mut()
                    .into_iter()
                    .for_each(|p| p.text.push_str(text));
            }
            Node::Open(name, e) => {
                let Some(p) = paragraphs.last_mut() else {
                    return Next::Go;
                };
                match name {
                    "tab" => p.text.push(' '),
                    "br" | "cr" => p.text.push('\n'),
                    "noBreakHyphen" => p.text.push('-'),
                    "pStyle" => {
                        let known = attr(e, "val").and_then(|id| styles.get(&id));
                        p.style = known.cloned().unwrap_or_default();
                    }
                    "outlineLvl" => {
                        let level = number(attr(e, "val"));
                        p.style.heading = (level < 6).then_some(level + 1);
                    }
                    "numId" => p.style.list = attr(e, "val"),
                    "ilvl" => p.level = number(attr(e, "val")),
                    "hyperlink" => {
                        link = attr(e, "r:id")
                            .and_then(|id| relations.get(&id))
                            .filter(|r| r.target.starts_with("http"))
                            .map(|r| (p.text.len(), r.target.replace(['(', ')', ' '], "")));
                    }
                    _ => {}
                }
            }
            Node::Close("hyperlink") => {
                if let (Some((start, url)), Some(p)) = (link.take(), paragraphs.last_mut())
                    && p.text.get(start..).is_some_and(|t| !t.trim().is_empty())
                {
                    p.text.insert(start, '[');
                    p.text.push_str(&format!("]({url})"));
                }
            }
            Node::Close("p") => {
                let Some(p) = paragraphs.pop() else {
                    return Next::Go;
                };
                if tables > 0 {
                    if let Some(cell) = rows.last_mut().and_then(|r| r.last_mut()) {
                        cell.push_str(&p.text);
                        cell.push(' ');
                    }
                } else if let Some(level) = p.style.heading {
                    out.heading(level, &p.text);
                } else if let Some(list) = p.style.list.filter(|id| id != "0") {
                    let ordered = numbered.get(&list).is_some_and(|l| l.contains(&p.level));
                    out.item(p.level, ordered, &p.text);
                } else {
                    out.block(p.text.trim(), false);
                }
            }
            Node::Close("tbl") => {
                tables = tables.saturating_sub(1);
                if tables == 0 {
                    out.table(&std::mem::take(&mut rows));
                }
            }
            _ => {}
        }
        if out.full { Next::Stop } else { Next::Go }
    });
    out.last_table(&rows);
    Ok(())
}

fn pptx(package: &mut Package<'_>, main: &str, out: &mut Output) -> SondeResult<()> {
    let relations = package.relations(main)?;
    let xml = package.read(main)?.ok_or_else(damaged)?;
    let mut slides = Vec::new();
    walk(&xml, |node| {
        if let Node::Open("sldId", e) = node {
            let slide = attr(e, "r:id").and_then(|id| relations.get(&id));
            slides.extend(slide.map(|r| r.target.clone()));
        }
        Next::Go
    });
    for path in slides {
        if out.full {
            break;
        }
        if let Some(xml) = package.read(&path)? {
            slide(&xml, out);
        }
    }
    Ok(())
}

fn slide(xml: &str, out: &mut Output) {
    let mut kind = None;
    let mut in_text = false;
    let mut text = String::new();
    let mut level = 0;
    let mut in_table = false;
    let mut rows: Vec<Vec<String>> = Vec::new();
    walk(xml, |node| {
        match node {
            Node::Open("sld", e) if !is_on(attr(e, "show")) => return Next::Stop,
            Node::Open("Fallback", _) => return Next::Skip,
            Node::Open("sp", _) => kind = None,
            Node::Open("ph", e) => kind = Some(attr(e, "type").unwrap_or_default()),
            Node::Open("tbl", _) => in_table = true,
            Node::Open("tr", _) => rows.push(Vec::new()),
            Node::Open("tc", _) if out.reserve(1) => {
                rows.last_mut()
                    .into_iter()
                    .for_each(|r| r.push(String::new()));
            }
            Node::Open("p", _) => level = 0,
            Node::Open("pPr", e) => level = number(attr(e, "lvl")),
            Node::Open("br", _) => text.push(' '),
            Node::Open("t", _) => in_text = true,
            Node::Close("t") => in_text = false,
            Node::Text(t) if in_text => text.push_str(t),
            Node::Close("p") => {
                let line = std::mem::take(&mut text);
                if in_table {
                    if let Some(cell) = rows.last_mut().and_then(|r| r.last_mut()) {
                        cell.push_str(&line);
                        cell.push(' ');
                    }
                    return Next::Go;
                }
                match kind.as_deref() {
                    Some("title" | "ctrTitle") => out.heading(2, &line),
                    Some("sldNum" | "ftr" | "dt") => {}
                    Some("body" | "obj" | "") => out.item(level, false, &line),
                    _ => out.block(line.trim(), false),
                }
            }
            Node::Close("tbl") => {
                in_table = false;
                out.table(&std::mem::take(&mut rows));
            }
            _ => {}
        }
        if out.full { Next::Stop } else { Next::Go }
    });
}

fn xlsx(package: &mut Package<'_>, main: &str, out: &mut Output) -> SondeResult<()> {
    let relations = package.relations(main)?;
    let mut part = |kind: &str| -> SondeResult<String> {
        let found = relations.values().find(|r| r.kind.ends_with(kind));
        let xml = found.map(|r| package.read(&r.target)).transpose()?;
        Ok(xml.flatten().unwrap_or_default())
    };
    let strings = shared_strings(&part("/sharedStrings")?);
    let dates = date_styles(&part("/styles")?);
    let xml = package.read(main)?.ok_or_else(damaged)?;
    let mut since_1904 = false;
    let mut sheets = Vec::new();
    walk(&xml, |node| {
        match node {
            Node::Open("workbookPr", e) => {
                since_1904 = attr(e, "date1904").is_some_and(|v| is_on(Some(v)));
            }
            Node::Open("sheet", e) if attr(e, "state").is_none_or(|s| s == "visible") => {
                let sheet = attr(e, "r:id").and_then(|id| relations.get(&id));
                let name = attr(e, "name").unwrap_or_default();
                sheets.extend(sheet.map(|r| (name, r.target.clone())));
            }
            _ => {}
        }
        Next::Go
    });
    let workbook = Workbook {
        strings,
        dates,
        since_1904,
    };
    for (name, path) in sheets {
        if out.full {
            break;
        }
        if let Some(xml) = package.read(&path)? {
            let rows = workbook.rows(&xml, out);
            if !rows.is_empty() {
                let full = std::mem::take(&mut out.full);
                out.heading(2, &name);
                out.full |= full;
                out.last_table(&rows);
            }
        }
    }
    Ok(())
}

fn shared_strings(xml: &str) -> Vec<String> {
    let mut strings = Vec::new();
    let mut in_text = false;
    walk(xml, |node| {
        match node {
            // Pronunciation of the text before it.
            Node::Open("rPh", _) => return Next::Skip,
            Node::Open("si", _) => strings.push(String::new()),
            Node::Open("t", _) => in_text = true,
            Node::Close("t") => in_text = false,
            Node::Text(t) if in_text => {
                strings.last_mut().into_iter().for_each(|s| s.push_str(t));
            }
            _ => {}
        }
        Next::Go
    });
    strings
}

/// For each cell style, whether it shows a number as a date.
fn date_styles(xml: &str) -> Vec<bool> {
    let mut custom = HashMap::new();
    let mut styles = Vec::new();
    let mut in_cells = false;
    walk(xml, |node| {
        match node {
            Node::Open("numFmt", e) => {
                let code = attr(e, "formatCode").unwrap_or_default();
                custom.insert(number(attr(e, "numFmtId")), is_date_format(&code));
            }
            Node::Open("cellXfs", _) => in_cells = true,
            Node::Close("cellXfs") => in_cells = false,
            Node::Open("xf", e) if in_cells => {
                let id = number(attr(e, "numFmtId"));
                let built_in = matches!(id, 14..=22 | 27..=36 | 45..=47 | 50..=58);
                styles.push(custom.get(&id).copied().unwrap_or(built_in));
            }
            _ => {}
        }
        Next::Go
    });
    styles
}

/// `dd.mm.yyyy`, but not `0.00" days"`, `[Red]0` or `General`.
fn is_date_format(code: &str) -> bool {
    let mut closing = None;
    let mut chars = code.chars();
    while let Some(c) = chars.next() {
        match (closing, c) {
            (Some(end), _) => {
                if c == end {
                    closing = None;
                }
            }
            (None, '"') => closing = Some('"'),
            (None, '[') => closing = Some(']'),
            (None, '\\' | '_' | '*') => {
                chars.next();
            }
            (None, 'y' | 'Y' | 'd' | 'D' | 'm' | 'M' | 'h' | 'H' | 's' | 'S') => return true,
            _ => {}
        }
    }
    false
}

struct Workbook {
    strings: Vec<String>,
    dates: Vec<bool>,
    since_1904: bool,
}

impl Workbook {
    fn rows(&self, xml: &str, out: &mut Output) -> Vec<Vec<String>> {
        let mut rows: Vec<Vec<String>> = Vec::new();
        let mut first_column = MAX_COLUMNS;
        let mut size = 0;
        let (mut kind, mut is_date, mut column) = (String::new(), false, 0);
        let mut value = String::new();
        let mut in_value = false;
        walk(xml, |node| {
            match node {
                Node::Open("rPh", _) => return Next::Skip,
                Node::Open("row", _) => {
                    rows.push(Vec::new());
                    column = 0;
                }
                Node::Open("c", e) => {
                    kind = attr(e, "t").unwrap_or_default();
                    let style = number(attr(e, "s"));
                    is_date = self.dates.get(style).copied().unwrap_or(false);
                    column = attr(e, "r").and_then(|r| column_of(&r)).unwrap_or(column);
                    value.clear();
                }
                Node::Open("v" | "t", _) => in_value = true,
                Node::Close("v" | "t") => in_value = false,
                Node::Text(t) if in_value => value.push_str(t),
                Node::Close("c") => {
                    let text = self.show(&kind, is_date, &value);
                    if let Some(row) = rows.last_mut()
                        && !text.trim().is_empty()
                        && (row.len()..MAX_COLUMNS).contains(&column)
                    {
                        size += text.len();
                        // One shared string can fill a million cells.
                        out.full |= size > MAX_OUTPUT;
                        if !out.reserve(column + 1 - row.len()) {
                            return Next::Stop;
                        }
                        row.resize(column, String::new());
                        row.push(text);
                        first_column = first_column.min(column);
                    }
                    column += 1;
                }
                _ => {}
            }
            Next::Go
        });
        rows.retain(|r| !r.is_empty());
        for row in &mut rows {
            row.drain(..first_column.min(row.len()));
        }
        rows
    }

    fn show(&self, kind: &str, is_date: bool, value: &str) -> String {
        match kind {
            "s" => {
                let index: Option<usize> = value.trim().parse().ok();
                let text = index.and_then(|i| self.strings.get(i));
                text.cloned().unwrap_or_default()
            }
            "b" => if value.trim() == "1" { "TRUE" } else { "FALSE" }.into(),
            "" | "n" => match value.trim().parse::<f64>() {
                Ok(n) if is_date => self.date(n).unwrap_or_else(|| value.to_string()),
                // Excel shows 15 digits: 0.1 + 0.2 is stored as 0.30000000000000004.
                Ok(n) if n.abs() < 1e15 => format!("{n:.14e}")
                    .parse::<f64>()
                    .map_or_else(|_| value.to_string(), |n| n.to_string()),
                _ => value.to_string(),
            },
            _ => value.to_string(),
        }
    }

    /// Days since the epoch, the time of day as a fraction.
    fn date(&self, serial: f64) -> Option<String> {
        let epoch = if self.since_1904 {
            NaiveDate::from_ymd_opt(1904, 1, 1)?
        } else {
            NaiveDate::from_ymd_opt(1899, 12, 30)?
        };
        // The year 9999 is where Excel ends.
        if !(0.0..2_958_466.0).contains(&serial) {
            return None;
        }
        let time = Duration::seconds((serial * 86_400.0).round() as i64);
        let at: NaiveDateTime = epoch.and_hms_opt(0, 0, 0)?.checked_add_signed(time)?;
        let format = match (serial < 1.0, serial.fract() == 0.0) {
            (true, false) => "%H:%M:%S",
            (_, true) => "%Y-%m-%d",
            _ => "%Y-%m-%d %H:%M:%S",
        };
        Some(at.format(format).to_string())
    }
}

/// `C7` is in column 2.
fn column_of(reference: &str) -> Option<usize> {
    let letters = reference.bytes().take_while(u8::is_ascii_alphabetic);
    letters
        .map(|b| usize::from(b.to_ascii_uppercase() - b'A') + 1)
        .try_fold(0usize, |n, digit| n.checked_mul(26)?.checked_add(digit))?
        .checked_sub(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cell_references_and_formats() {
        assert_eq!(column_of("A1"), Some(0));
        assert_eq!(column_of("AB12"), Some(27));
        assert_eq!(column_of("12"), None);
        assert_eq!(column_of(&"Z".repeat(50)), None);
        for (code, want) in [
            ("dd.mm.yyyy", true),
            ("[$-407]h:mm", true),
            ("0.00\" days\"", false),
            ("[Red]0;\\d0", false),
            ("#,##0", false),
        ] {
            assert_eq!(is_date_format(code), want, "{code}");
        }
    }

    #[test]
    fn numbers_and_dates_read_as_in_excel() {
        let mut book = Workbook {
            strings: Vec::new(),
            dates: Vec::new(),
            since_1904: false,
        };
        assert_eq!(book.show("", false, "0.30000000000000004"), "0.3");
        assert_eq!(book.show("n", false, "1250"), "1250");
        assert_eq!(book.show("", true, "45658"), "2025-01-01");
        assert_eq!(book.show("", true, "45658.75"), "2025-01-01 18:00:00");
        assert_eq!(book.show("", true, "0.5"), "12:00:00");
        assert_eq!(book.show("", true, "1e300"), "1e300");
        assert_eq!(book.show("b", false, "1"), "TRUE");
        book.since_1904 = true;
        assert_eq!(book.show("", true, "0"), "1904-01-01");
    }

    #[test]
    fn targets_resolve_inside_the_package() {
        assert_eq!(resolve("ppt", "slides/slide1.xml"), "ppt/slides/slide1.xml");
        assert_eq!(resolve("xl", "/xl/styles.xml"), "xl/styles.xml");
        assert_eq!(resolve("a/b", "../../../c.xml"), "c.xml");
    }
}
