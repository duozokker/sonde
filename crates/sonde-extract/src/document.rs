//! PDF and Office files to Markdown.
//!
//! These formats let a small file ask for a lot of work, so every conversion runs in a
//! process of its own that is killed at a deadline and may use little memory, few run at
//! once, and input, decompressed size, pages and output are bounded.
//!
//! Only a program that calls [`run_worker`] can provide that process, see [`use_worker`].
//! Without it a thread has to do, which can be neither killed nor limited.

use std::io::{BufRead, BufReader, Read, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::{Condvar, Mutex, OnceLock, PoisonError, mpsc};
use std::time::{Duration, Instant};

use bytes::Bytes;
use pdf_inspector::{MarkdownOptions, PdfError, PdfOptions, PdfType};
use serde::{Deserialize, Serialize};
use sonde_proto::{ErrorCode, SondeError, SondeResult};

use crate::office;

/// Larger files are refused with `payload_too_large`. The fetcher stops there too.
pub const MAX_DOCUMENT_BYTES: usize = 16 * 1024 * 1024;
/// Further pages of a PDF are left out, and those the deadline leaves no time for.
pub const MAX_PDF_PAGES: u32 = 300;
/// Markdown beyond this is cut off.
pub(crate) const MAX_OUTPUT: usize = 4 * 1024 * 1024;
/// Decompressed bytes one file may ask for. PDF objects take many times that in memory.
pub(crate) const MAX_DECOMPRESSED: usize = 64 * 1024 * 1024;

/// Pages of the first step; each further step does twice as many. The steps before the
/// deadline are kept, and every step reads the file again.
const FIRST_PAGES: u32 = 10;

const MAX_PARALLEL: usize = 2;
/// Address space of a worker process.
const MAX_MEMORY: u64 = 2 << 30;
const MAX_WAIT: Duration = Duration::from_secs(20);
const DEADLINE: Duration = Duration::from_secs(20);
/// The parsers recurse; overflowing a stack would end the whole process.
const STACK: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Pdf,
    Office(office::Kind),
}

impl Kind {
    /// By content: servers often send these files as `application/octet-stream`.
    pub(crate) fn of(body: &[u8]) -> Option<Self> {
        if body.starts_with(b"%PDF-") {
            return Some(Self::Pdf);
        }
        office::Kind::of(body).map(Self::Office)
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Pdf => "pdf",
            Self::Office(kind) => kind.name(),
        }
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub(crate) struct Converted {
    pub markdown: String,
    pub title: Option<String>,
    pub pages: Option<u32>,
    /// Pages of a PDF that are images or use fonts whose letters are unknown.
    pub pages_needing_ocr: Vec<u32>,
    pub truncated: bool,
}

pub(crate) fn failed(message: impl Into<String>) -> SondeError {
    SondeError::new(ErrorCode::ExtractFailed, message)
}

pub(crate) fn too_large(what: &str) -> SondeError {
    SondeError::new(ErrorCode::PayloadTooLarge, format!("{what} is too large"))
}

pub(crate) fn convert(kind: Kind, body: &Bytes) -> SondeResult<Converted> {
    if body.len() > MAX_DOCUMENT_BYTES {
        return Err(too_large("the document"));
    }
    let mut converted = match WORKER.get() {
        Some(program) => in_process(program, DEADLINE, body.clone())?,
        None => {
            let body = body.clone();
            isolated(DEADLINE, move |keep| read(kind, &body, keep))?
        }
    };
    if converted.markdown.len() > MAX_OUTPUT {
        let end = converted.markdown.floor_char_boundary(MAX_OUTPUT);
        converted.markdown.truncate(end);
        converted.truncated = true;
    }
    Ok(converted)
}

fn read(kind: Kind, body: &[u8], keep: &dyn Fn(&Converted) -> bool) -> SondeResult<Converted> {
    match kind {
        Kind::Pdf => pdf(body, keep),
        Kind::Office(kind) => office::convert(kind, body),
    }
}

static WORKER: OnceLock<PathBuf> = OnceLock::new();

/// First and only argument of a worker process.
pub const WORKER_ARGUMENT: &str = "__convert-document";

/// Convert documents in processes of `program`, which must call [`run_worker`] when its
/// first argument is [`WORKER_ARGUMENT`]. Holds for the whole process; the first call counts.
pub fn use_worker(program: PathBuf) {
    let _ = WORKER.set(program);
}

/// What a worker says, one JSON value per line.
#[derive(Serialize, Deserialize)]
enum Said {
    Partly(Converted),
    Done(Result<Converted, SondeError>),
}

/// Convert the document on stdin and report on stdout.
pub fn run_worker() -> ExitCode {
    limit_memory();
    let mut body = Vec::new();
    let input = std::io::stdin().lock().take(MAX_DOCUMENT_BYTES as u64);
    if { input }.read_to_end(&mut body).is_err() {
        return ExitCode::FAILURE;
    }
    let say = |said: &Said| {
        let mut out = std::io::stdout().lock();
        let line = serde_json::to_string(said).unwrap_or_default();
        writeln!(out, "{line}").and_then(|()| out.flush()).is_ok()
    };
    let work = || {
        let kind = Kind::of(&body).ok_or_else(|| failed("not a document"))?;
        read(kind, &body, &|partial| say(&Said::Partly(partial.clone())))
    };
    let result = std::thread::scope(|scope| {
        let thread = std::thread::Builder::new().stack_size(STACK);
        thread.spawn_scoped(scope, work).ok()?.join().ok()
    });
    // Its own message about a panic went nowhere, and the caller knows what silence means.
    if result.is_some_and(|result| say(&Said::Done(result))) {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn limit_memory() {
    let limit = libc::rlimit {
        rlim_cur: MAX_MEMORY,
        rlim_max: MAX_MEMORY,
    };
    // SAFETY: plain syscall that only reads `limit`. macOS ignores it.
    unsafe { libc::setrlimit(libc::RLIMIT_AS, &raw const limit) };
}

/// Kills the process when it goes out of scope.
struct Worker(Child);

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn in_process(program: &Path, deadline: Duration, body: Bytes) -> SondeResult<Converted> {
    let _slot = Slot::take()?;
    let broken = || SondeError::new(ErrorCode::Internal, "cannot start the document converter");
    // The server's own environment holds API tokens.
    let child = Command::new(program)
        .arg(WORKER_ARGUMENT)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let mut worker = Worker(child.map_err(|_| broken())?);
    let mut stdin = worker.0.stdin.take().ok_or_else(broken)?;
    let stdout = worker.0.stdout.take().ok_or_else(broken)?;
    let (sender, steps) = mpsc::channel();
    // Both end with the worker at the latest.
    std::thread::spawn(move || stdin.write_all(&body));
    std::thread::spawn(move || {
        // JSON can need six bytes for one, and every step repeats the ones before.
        let mut lines = BufReader::new(stdout.take(64 * MAX_OUTPUT as u64)).lines();
        while let Some(Ok(line)) = lines.next() {
            let Ok(said) = serde_json::from_str::<Said>(&line) else {
                return;
            };
            if sender.send(said).is_err() {
                return;
            }
        }
    });

    let started = Instant::now();
    let mut kept = None;
    loop {
        let why = match steps.recv_timeout(deadline.saturating_sub(started.elapsed())) {
            Ok(Said::Done(result)) => return result,
            Ok(Said::Partly(partial)) => {
                kept = Some(Converted {
                    truncated: true,
                    ..partial
                });
                continue;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => "converting the document takes too long",
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                "the document converter crashed or ran out of memory on this file"
            }
        };
        return kept.ok_or_else(|| failed(why));
    }
}

static RUNNING: Mutex<usize> = Mutex::new(0);
static FINISHED: Condvar = Condvar::new();

/// Held by the working thread, not its caller: work that missed its deadline still
/// counts, so stuck conversions cannot pile up.
struct Slot;

impl Slot {
    fn take() -> SondeResult<Self> {
        let running = RUNNING.lock().unwrap_or_else(PoisonError::into_inner);
        let (mut running, _) = FINISHED
            .wait_timeout_while(running, MAX_WAIT, |n| *n >= MAX_PARALLEL)
            .unwrap_or_else(PoisonError::into_inner);
        if *running >= MAX_PARALLEL {
            return Err(SondeError::new(
                ErrorCode::CapacityExhausted,
                "too many documents are being converted",
            ));
        }
        *running += 1;
        Ok(Self)
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        *RUNNING.lock().unwrap_or_else(PoisonError::into_inner) -= 1;
        FINISHED.notify_one();
    }
}

/// Runs `work` on its own thread. Past the deadline the last result it handed to `keep`
/// counts; `keep` returns false once nobody waits any more.
fn isolated(
    deadline: Duration,
    work: impl FnOnce(&dyn Fn(&Converted) -> bool) -> SondeResult<Converted> + Send + 'static,
) -> SondeResult<Converted> {
    let slot = Slot::take()?;
    let (sender, steps) = mpsc::channel();
    std::thread::Builder::new()
        .name("sonde-document".into())
        .stack_size(STACK)
        .spawn(move || {
            let _slot = slot;
            let keep = |partial: &Converted| sender.send((Ok(partial.clone()), false)).is_ok();
            let result = catch_unwind(AssertUnwindSafe(|| work(&keep))).unwrap_or_else(|_| {
                tracing::warn!("document converter panicked");
                Err(failed("the document converter crashed on this file"))
            });
            // The caller may have given up.
            let _ = sender.send((result, true));
        })
        .map_err(|_| SondeError::new(ErrorCode::Internal, "cannot start a thread"))?;

    let started = Instant::now();
    let mut kept = Err(failed("converting the document takes too long"));
    while let Ok((result, done)) = steps.recv_timeout(deadline.saturating_sub(started.elapsed())) {
        if done {
            return result;
        }
        kept = result.map(|partial| Converted {
            truncated: true,
            ..partial
        });
    }
    kept
}

fn pdf(body: &[u8], keep: &dyn Fn(&Converted) -> bool) -> SondeResult<Converted> {
    if !object_streams_fit(body, MAX_DECOMPRESSED) {
        return Err(too_large("the decompressed PDF"));
    }
    let mut out = Converted::default();
    let mut first = 1;
    let mut step = FIRST_PAGES;
    loop {
        let last = (first + step - 1).min(MAX_PDF_PAGES);
        let options = PdfOptions::new()
            .pages(first..=last)
            .markdown(MarkdownOptions {
                detect_underline: false,
                ..MarkdownOptions::default()
            });
        let got = match pdf_inspector::process_pdf_mem_with_options(body, options) {
            Ok(got) => got,
            Err(_) if first > 1 => {
                out.truncated = true;
                break;
            }
            Err(PdfError::Encrypted) => {
                return Err(failed("the PDF is protected by a password"));
            }
            Err(_) => return Err(failed("the PDF is damaged")),
        };
        if let Some(markdown) = got.markdown {
            out.markdown.push_str(markdown.trim());
            out.markdown.push_str("\n\n");
        }
        for page in got.pages_needing_ocr {
            if !out.pages_needing_ocr.contains(&page) {
                out.pages_needing_ocr.push(page);
            }
        }
        out.title = got.title;
        out.pages = Some(got.page_count);
        out.truncated = got.page_count > MAX_PDF_PAGES;
        let scanned = matches!(got.pdf_type, PdfType::Scanned | PdfType::ImageBased);
        let finished = last >= got.page_count.min(MAX_PDF_PAGES);
        if finished || scanned || out.markdown.len() > MAX_OUTPUT {
            break;
        }
        if out.markdown.contains(char::is_alphanumeric) && !keep(&out) {
            break;
        }
        first = last + 1;
        step *= 2;
    }
    out.markdown.truncate(out.markdown.trim_end().len());
    if !out.markdown.contains(char::is_alphanumeric) {
        return Err(
            failed("the PDF has no readable text; its pages are probably scans")
                .with_fix("Run OCR on the file; sonde does not read text from images."),
        );
    }
    Ok(out)
}

/// The parser limits each stream but keeps the objects of all of them.
fn object_streams_fit(body: &[u8], mut budget: usize) -> bool {
    const NAME: &[u8] = b"/ObjStm";
    const START: &[u8] = b"stream";
    let find = |from: usize, what: &[u8]| {
        body[from..]
            .windows(what.len())
            .position(|w| w == what)
            .map(|i| from + i + what.len())
    };
    let mut at = 0;
    while let Some(name) = find(at, NAME) {
        let Some(start) = find(name, START) else {
            return true;
        };
        let data = body[start..].trim_ascii_start();
        let mut inflated = flate2::read::ZlibDecoder::new(data).take(budget as u64 + 1);
        // An error only ends the stream, for the parser as well.
        let mut size = 0;
        let mut buffer = [0; 16 * 1024];
        while let Ok(n @ 1..) = inflated.read(&mut buffer) {
            size += n;
        }
        if size > budget {
            return false;
        }
        budget -= size;
        at = start;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panics_and_hangs_become_errors_and_free_their_slot() {
        for _ in 0..=MAX_PARALLEL {
            let got = isolated(DEADLINE, |_| panic!("parser bug"));
            assert_eq!(got.unwrap_err().code, ErrorCode::ExtractFailed);
        }
        let hang = || std::thread::sleep(Duration::from_millis(300));
        let got = isolated(Duration::from_millis(5), move |_| {
            hang();
            Ok(Converted::default())
        });
        assert!(got.unwrap_err().message.contains("too long"));
        assert!(isolated(DEADLINE, |_| Ok(Converted::default())).is_ok());
    }

    /// A stand-in for the worker.
    fn script(dir: &Path, lines: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("worker");
        std::fs::write(&path, format!("#!/bin/sh\n{lines}\n")).unwrap();
        std::fs::set_permissions(&path, PermissionsExt::from_mode(0o700)).unwrap();
        path
    }

    #[test]
    fn a_worker_is_killed_at_the_deadline_and_frees_its_slot() {
        let dir = tempfile::tempdir().unwrap();
        let partial = serde_json::to_string(&Said::Partly(Converted {
            markdown: "first pages".into(),
            ..Converted::default()
        }));
        let partial = partial.unwrap();
        let pid = dir.path().join("pid");
        let hangs = script(
            dir.path(),
            &format!(
                "echo $$ >'{}'; echo '{partial}'; exec /bin/sleep 60",
                pid.display()
            ),
        );
        // More than fits into the pipe, and nobody reads it.
        let body = Bytes::from(vec![0; 1 << 20]);
        for _ in 0..=MAX_PARALLEL {
            let got = in_process(&hangs, Duration::from_secs(2), body.clone()).unwrap();
            assert_eq!(got.markdown, "first pages");
            assert!(got.truncated);
        }
        let pid = std::fs::read_to_string(pid)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // SAFETY: signal 0 only asks whether the process exists.
        assert_ne!(unsafe { libc::kill(pid, 0) }, 0);

        for silent in ["exit 1", "echo nonsense", "kill -9 $$"] {
            let worker = script(dir.path(), silent);
            let e = in_process(&worker, DEADLINE, Bytes::new()).unwrap_err();
            assert_eq!(e.code, ErrorCode::ExtractFailed, "{silent}");
        }
    }

    #[test]
    fn a_deadline_keeps_the_finished_part() {
        let got = isolated(Duration::from_millis(500), |keep| {
            keep(&Converted {
                markdown: "first pages".into(),
                ..Converted::default()
            });
            std::thread::sleep(Duration::from_secs(1));
            Ok(Converted::default())
        })
        .unwrap();
        assert_eq!(
            (got.markdown.as_str(), got.truncated),
            ("first pages", true)
        );
    }

    #[test]
    fn object_streams_share_one_budget() {
        let mut zlib = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
        zlib.write_all(&[b' '; 100_000]).unwrap();
        let mut pdf = b"<</Type /ObjStm>>\nstream\r\n".to_vec();
        pdf.extend(zlib.finish().unwrap());
        let pdf = pdf.repeat(3);
        assert!(object_streams_fit(&pdf, 300_000));
        assert!(!object_streams_fit(&pdf, 299_999));
    }
}
