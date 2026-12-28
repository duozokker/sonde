//! From an engine result to a bounded, framed MCP tool result.

use crate::protocol::Era;
use serde_json::{Map, Value, json};
use sonde_proto::{
    ErrorCode, McpToolResult, OffloadRef, SondeConfig, SondeError, SondeResult, UNTRUSTED_PREFIX,
};
use std::{
    io::SeekFrom,
    path::{Path, PathBuf},
};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use uuid::Uuid;

/// `resources/read` serves an offloaded file under this prefix plus its file name.
pub const OFFLOAD_URI_PREFIX: &str = "sonde://offload/";

const PREVIEW_BYTES: usize = 1024;
/// A larger screenshot is dropped rather than sent.
const MAX_IMAGE_BASE64: usize = 2 * 1024 * 1024;

/// One tool result before it is bounded and framed.
#[derive(Debug, Clone)]
pub struct ToolOutput {
    pub result: McpToolResult,
    /// Fields that must survive offloading, such as ids and cursors.
    pub keep: Map<String, Value>,
    /// PNG shown as an image block, never as text.
    pub image_base64: Option<String>,
    /// How much of an offloaded result to show anyway.
    pub preview_bytes: usize,
    /// For MCP clients in place of `result.output`, which scripts get in full.
    pub brief: Option<Value>,
}

impl ToolOutput {
    fn new(result: McpToolResult) -> Self {
        Self {
            result,
            keep: Map::new(),
            image_base64: None,
            preview_bytes: PREVIEW_BYTES,
            brief: None,
        }
    }
    /// Data from this server only.
    pub fn trusted(output: Value) -> Self {
        let text = output.to_string();
        Self::new(McpToolResult::trusted(output, text))
    }
    /// Data a web page can influence.
    pub fn untrusted(output: Value) -> Self {
        let text = output.to_string();
        Self::new(McpToolResult::untrusted(output, text))
    }
    pub fn error(e: SondeError) -> Self {
        let e = with_fix(e);
        Self::new(McpToolResult::error(&e)).keeping("error", e.to_body()["error"].clone())
    }
    #[must_use]
    pub fn with_text(mut self, text: String) -> Self {
        self.result.content = text;
        self
    }
    #[must_use]
    pub fn keeping(mut self, key: &str, value: Value) -> Self {
        self.keep.insert(key.into(), value);
        self
    }
    #[must_use]
    pub fn mark_untrusted(mut self) -> Self {
        self.result.untrusted = true;
        self
    }
}

/// Every error an agent sees says what to do next.
pub(crate) fn with_fix(mut e: SondeError) -> SondeError {
    if e.fix.as_ref().is_none_or(|f| f.trim().is_empty()) {
        e.fix = Some(default_fix(e.code).into());
    }
    e
}

fn default_fix(code: ErrorCode) -> &'static str {
    use ErrorCode::*;
    match code {
        InvalidRequest => "Correct the arguments to match the tool's inputSchema, then retry.",
        Unauthorized | Forbidden => "Ask the user to check the Sonde API token.",
        EgressBlocked => "Use a public http(s) URL. Private and local addresses are refused.",
        NotFound => "Check the id. sonde_status lists active sessions and recent crawl jobs.",
        Conflict => "Something else is using it. Call sonde_status, then wait for it or close it.",
        Cancelled => "It was cancelled. Start it again if it is still needed.",
        TicketInvalid => "Request a new handoff for the session.",
        PayloadTooLarge => "Ask for less: a lower limit, fewer formats, or a more specific URL.",
        ExtractFailed => "Retry with formats [\"raw_html\"], or with render \"always\".",
        TakeoverActive => {
            "Wait for the human to finish: pass takeover_id to the handoff, then retry."
        }
        RateLimited => "Wait before retrying, or use another source.",
        Internal | Storage => {
            "Retry once. If it fails again, tell the user to check the Sonde server log."
        }
        NotConfigured => {
            "Ask the user to configure this feature on the Sonde server, or do without it."
        }
        ChallengeBlocked | CaptchaFailed => {
            "Open the page in a browser session and hand it to the user, or use another source."
        }
        LoginRequired => {
            "Open a session with a saved profile that is signed in, or use another source."
        }
        DnsFailed => "Check the host name for typos.",
        ConnectFailed | UpstreamFailed => "Retry once, then use another source.",
        ProxyFailed => "Retry once. If it fails again, ask the user to check the configured proxy.",
        BrowserCrashed => "Create a new session and repeat the steps.",
        BrowserUnavailable => "Retry shortly, or scrape with render \"never\".",
        CapacityExhausted => "Close a session that is no longer needed, or retry later.",
        Timeout => "Retry with a larger timeout_ms, or a lighter page.",
    }
}

/// What the client can open directly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FileAccess {
    /// Same machine: show the full path.
    Local,
    /// Remote: never reveal where the server keeps its data.
    Remote,
}

/// Build the `tools/call` result object.
pub(crate) async fn render(
    out: ToolOutput,
    config: &SondeConfig,
    access: FileAccess,
    era: Era,
) -> Value {
    let ToolOutput {
        mut result,
        keep,
        image_base64,
        preview_bytes,
        brief,
    } = out;
    if let Some(brief) = brief {
        result.output = brief;
    }
    let size = result.content.len().max(result.output.to_string().len());
    if size > config.file_offload_bytes {
        result = offload(result, keep, preview_bytes, config, access).await;
    }
    if !result.output.is_object() {
        result.output = json!({ "result": result.output });
    }
    let mut meta = Map::new();
    if result.untrusted {
        meta.insert("untrustedContent".into(), true.into());
        // Some hosts show the model only `structuredContent`; the frame must be there too.
        result.output["_untrusted"] = UNTRUSTED_PREFIX.into();
    }
    if !result.metadata.is_null() {
        meta.insert("sonde/ui".into(), result.metadata.clone());
    }
    let mut content = vec![json!({ "type": "text", "text": result.framed_content() })];
    match image_base64 {
        Some(data) if data.len() <= MAX_IMAGE_BASE64 => {
            content.push(json!({ "type": "image", "data": data, "mimeType": "image/png" }));
        }
        Some(_) => content.push(json!({
            "type": "text",
            "text": "The screenshot was too large to attach. fix: Use the page text and elements instead.",
        })),
        None => {}
    }
    let mut wire = json!({
        "content": content,
        "structuredContent": result.output,
        "isError": result.is_error,
    });
    if era == Era::Modern {
        wire["resultType"] = "complete".into();
    }
    if !meta.is_empty() {
        wire["_meta"] = Value::Object(meta);
    }
    wire
}

async fn offload(
    result: McpToolResult,
    keep: Map<String, Value>,
    preview_bytes: usize,
    config: &SondeConfig,
    access: FileAccess,
) -> McpToolResult {
    let long = preview_bytes > PREVIEW_BYTES;
    let share = config.file_offload_bytes / 4 * if long { 3 } else { 2 };
    let mut preview = head(&result.content, preview_bytes.min(share));
    // A long one is meant to be read, so it ends with a whole line.
    if long && let Some(end) = preview.rfind('\n') {
        preview = &preview[..end];
    }
    let preview = preview.to_owned();
    let mut output = match write_file(&config.data_dir, &result.framed_content()).await {
        Ok((file, bytes)) => {
            let name = file.rsplit('/').next().unwrap_or_default();
            let find = if long {
                "Action find looks through the whole page. "
            } else {
                ""
            };
            let mut hint = format!(
                "{find}The full result is in a file. Read only what you need: sonde.read({{file, offset, limit}}) in sonde_execute, or resources/read {OFFLOAD_URI_PREFIX}{name}"
            );
            if access == FileAccess::Local {
                let path = absolute(&config.data_dir).join(&file);
                hint.push_str(&format!(", or open {}", path.display()));
            }
            let mut o = json!(OffloadRef {
                file,
                bytes,
                preview
            });
            o["hint"] = hint.into();
            o
        }
        Err(e) => {
            // The work itself is done, so this must not look like a failed call.
            tracing::warn!(error = %e, "could not write offload file");
            json!({
                "completed": true,
                "response_truncated": true,
                "bytes": result.content.len(),
                "preview": preview,
                "hint": "The call succeeded but its full result could not be stored. Do not repeat an action; ask for less data instead.",
            })
        }
    };
    if let Some(o) = output.as_object_mut() {
        for (k, v) in keep {
            o.entry(k).or_insert(v);
        }
    }
    McpToolResult {
        content: if long {
            let hint = output["hint"].as_str().unwrap_or_default();
            format!(
                "{}\n\n[cut here] {hint}",
                output["preview"].as_str().unwrap_or_default()
            )
        } else {
            output.to_string()
        },
        output,
        ..result
    }
}

fn absolute(dir: &Path) -> PathBuf {
    std::path::absolute(dir).unwrap_or_else(|_| dir.to_owned())
}

/// Longest prefix of at most `max` bytes that ends on a character boundary.
pub(crate) fn head(s: &str, max: usize) -> &str {
    &s[..s.floor_char_boundary(max)]
}

/// Write to a temporary name and rename, so a reader never sees half a file.
///
/// `offload/<uuid>.txt` and, if the process dies in between, `offload/<uuid>.tmp` are the
/// only names used here. The cleanup in `sonde-cli` relies on that.
async fn write_file(data_dir: &Path, text: &str) -> SondeResult<(String, u64)> {
    let dir = data_dir.join("offload");
    let file = format!("offload/{}.txt", Uuid::new_v4());
    let target = data_dir.join(&file);
    let (text, bytes) = (text.to_owned(), text.len() as u64);
    tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        use std::io::Write;
        create_private_dir(&dir)?;
        let tmp = target.with_extension("tmp");
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        // Pages from a logged-in session are private.
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let written = options
            .open(&tmp)
            .and_then(|mut f| f.write_all(text.as_bytes()))
            .and_then(|()| std::fs::rename(&tmp, &target));
        if written.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        written
    })
    .await
    .map_err(|_| SondeError::internal("offload task failed"))??;
    Ok((file, bytes))
}

fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

/// Path of an offloaded file, given its bare name or `offload/<name>`. Only names this
/// server generates are accepted, so no other file is reachable.
fn offload_path(config: &SondeConfig, file: &str) -> SondeResult<PathBuf> {
    let name = file.strip_prefix("offload/").unwrap_or(file);
    let id = name
        .strip_suffix(".txt")
        .and_then(|stem| Uuid::try_parse(stem).ok())
        .filter(|id| name == format!("{id}.txt"))
        .ok_or_else(|| {
            SondeError::invalid("not an offloaded file")
                .with_fix("Pass the `file` value of an earlier result, e.g. offload/<uuid>.txt.")
        })?;
    Ok(config.data_dir.join(format!("offload/{id}.txt")))
}

fn read_error(e: std::io::Error, file: &str) -> SondeError {
    match e.kind() {
        std::io::ErrorKind::NotFound => {
            let name = file.strip_prefix("offload/").unwrap_or(file);
            SondeError::not_found("file", name).with_fix("Repeat the call that produced it.")
        }
        _ => e.into(),
    }
}

/// A whole offloaded file.
pub(crate) async fn read_file(config: &SondeConfig, file: &str) -> SondeResult<String> {
    tokio::fs::read_to_string(offload_path(config, file)?)
        .await
        .map_err(|e| read_error(e, file))
}

/// Part of an offloaded file, cut at character boundaries.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Slice {
    pub text: String,
    /// Offset of the first byte after `text`.
    pub end: u64,
    pub file_bytes: u64,
}

/// At most `limit` bytes from `offset` on, but at least one character, or a tiny limit
/// would never advance. An offset inside a character moves to the next one.
pub(crate) async fn read_slice(
    config: &SondeConfig,
    file: &str,
    offset: u64,
    limit: u64,
) -> SondeResult<Slice> {
    let path = offload_path(config, file)?;
    read_slice_at(&path, offset, limit)
        .await
        .map_err(|e| read_error(e, file))
}

async fn read_slice_at(path: &Path, offset: u64, limit: u64) -> std::io::Result<Slice> {
    /// Longest UTF-8 character.
    const CHAR: u64 = 4;
    let mut file = tokio::fs::File::open(path).await?;
    let file_bytes = file.metadata().await?.len();
    let offset = offset.min(file_bytes);
    file.seek(SeekFrom::Start(offset)).await?;
    // Enough to finish a character at either end.
    let wanted = limit.saturating_add(2 * CHAR);
    let mut bytes = Vec::new();
    file.take(wanted).read_to_end(&mut bytes).await?;
    let at_end = (bytes.len() as u64) < wanted;

    // Continuation bytes belong to a character that began before `offset`.
    let skipped = bytes.iter().take_while(|b| **b & 0xC0 == 0x80).count();
    let rest = match std::str::from_utf8(&bytes[skipped..]) {
        Ok(rest) => rest,
        // Only the last character is cut off, by `wanted`.
        Err(e) if e.error_len().is_none() && !at_end => {
            std::str::from_utf8(&bytes[skipped..skipped + e.valid_up_to()]).unwrap_or_default()
        }
        Err(e) => return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, e)),
    };
    let first = rest.chars().next().map_or(0, char::len_utf8);
    let text = head(
        rest,
        usize::try_from(limit).unwrap_or(usize::MAX).max(first),
    )
    .to_owned();
    Ok(Slice {
        end: offset + (skipped + text.len()) as u64,
        text,
        file_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn config(dir: &Path, limit: usize) -> SondeConfig {
        SondeConfig {
            data_dir: dir.to_owned(),
            file_offload_bytes: limit,
            ..SondeConfig::default()
        }
    }

    #[test]
    fn every_error_code_has_a_fix() {
        for code in ErrorCode::ALL {
            let out = ToolOutput::error(SondeError::new(*code, "x"));
            assert!(out.result.content.contains("\nfix: "), "{code}");
        }
    }

    #[tokio::test]
    async fn read_file_refuses_everything_but_generated_names() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("secret.txt"), "secret").unwrap();
        let cfg = config(dir.path(), 10);
        for bad in [
            "../secret.txt",
            "offload/../secret.txt",
            "secret.txt",
            "/etc/passwd",
            "",
            "{67e55044-10b1-426f-9247-bb680e5fe0c8}.txt",
        ] {
            let e = read_file(&cfg, bad).await.unwrap_err();
            assert_eq!(e.code, ErrorCode::InvalidRequest, "{bad}");
        }
    }

    #[tokio::test]
    async fn failed_write_still_reports_success() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("file");
        std::fs::write(&blocker, "").unwrap();
        let out =
            ToolOutput::trusted(json!({ "text": "x".repeat(100) })).keeping("id", json!("sess_1"));
        let wire = render(out, &config(&blocker, 10), FileAccess::Local, Era::Modern).await;
        assert_eq!(wire["isError"], false);
        assert_eq!(wire["structuredContent"]["response_truncated"], true);
        assert_eq!(wire["structuredContent"]["id"], "sess_1");
    }

    fn stored(bytes: &[u8]) -> (tempfile::TempDir, SondeConfig, String) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("offload")).unwrap();
        let file = format!("offload/{}.txt", Uuid::new_v4());
        std::fs::write(dir.path().join(&file), bytes).unwrap();
        let cfg = config(dir.path(), 10);
        (dir, cfg, file)
    }

    /// The rest of the file is not valid text, so reading it would fail.
    #[tokio::test]
    async fn a_slice_reads_only_its_part_of_the_file() {
        let mut bytes = vec![0xFF; 100_000];
        bytes[50_000..50_100].fill(b'x');
        let (_dir, cfg, file) = stored(&bytes);
        let got = read_slice(&cfg, &file, 50_000, 50).await.unwrap();
        assert_eq!(
            got,
            Slice {
                text: "x".repeat(50),
                end: 50_050,
                file_bytes: 100_000
            }
        );
    }

    #[tokio::test]
    async fn a_slice_of_a_damaged_or_missing_file_is_an_error() {
        // Ends inside a character: returning nothing would make the caller loop.
        let (dir, cfg, file) = stored(b"ab\xE2\x82");
        assert!(read_slice(&cfg, &file, 2, 10).await.is_err());
        std::fs::remove_file(dir.path().join(&file)).unwrap();
        let e = read_slice(&cfg, &file, 0, 10).await.unwrap_err();
        assert_eq!(e.code, ErrorCode::NotFound);
        let e = read_slice(&cfg, "../secret.txt", 0, 10).await.unwrap_err();
        assert_eq!(e.code, ErrorCode::InvalidRequest);
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]
        /// The same as cutting the whole text, wherever the cuts fall.
        #[test]
        fn slices_match_the_whole_file(text in "[a\u{e9}\u{20ac}\u{1f600}]{0,24}", offset in 0u64..100, limit in 1u64..40) {
            let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
            let (_dir, cfg, file) = stored(text.as_bytes());
            let start = text.ceil_char_boundary((offset as usize).min(text.len()));
            let first = text[start..].chars().next().map_or(0, char::len_utf8);
            let want = head(&text[start..], (limit as usize).max(first));
            let got = rt.block_on(read_slice(&cfg, &file, offset, limit)).unwrap();
            prop_assert_eq!(&got.text, want);
            prop_assert_eq!(got.end, (start + want.len()) as u64);
            prop_assert_eq!(got.file_bytes, text.len() as u64);
        }

        /// Whatever the page says and whatever the limit, both frames are present, the
        /// model sees a bounded text, and an offloaded file holds the full framed text.
        #[test]
        fn untrusted_output_is_always_framed_and_bounded(text in any::<String>(), repeat in 1usize..60, limit in 64usize..4096) {
            let text = text.repeat(repeat);
            let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
            let dir = tempfile::tempdir().unwrap();
            let cfg = config(dir.path(), limit);
            let out = ToolOutput::untrusted(json!({ "t": text })).with_text(text.clone());
            let over = out.result.output.to_string().len().max(text.len()) > limit;
            let wire = rt.block_on(render(out, &cfg, FileAccess::Remote, Era::Modern));

            let shown = wire["content"][0]["text"].as_str().unwrap();
            prop_assert!(shown.starts_with(UNTRUSTED_PREFIX));
            prop_assert_eq!(&wire["_meta"]["untrustedContent"], &json!(true));
            prop_assert_eq!(&wire["structuredContent"]["_untrusted"], &json!(UNTRUSTED_PREFIX));
            match wire["structuredContent"]["file"].as_str() {
                Some(file) => {
                    prop_assert!(over);
                    let stored = rt.block_on(read_file(&cfg, file)).unwrap();
                    prop_assert_eq!(&stored, &format!("{UNTRUSTED_PREFIX}\n\n{text}"));
                    prop_assert_eq!(wire["structuredContent"]["bytes"].as_u64().unwrap(), stored.len() as u64);
                    // JSON escaping expands a character at most sixfold.
                    prop_assert!(shown.len() < 6 * limit + 1024);
                }
                None => {
                    prop_assert!(!over);
                    prop_assert!(shown.ends_with(&text));
                }
            }
        }

        #[test]
        fn head_is_a_bounded_prefix(s in any::<String>(), max in 0usize..64) {
            let h = head(&s, max);
            prop_assert!(h.len() <= max && s.starts_with(h));
        }
    }
}
