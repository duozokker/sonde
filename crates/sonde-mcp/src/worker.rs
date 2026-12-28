//! Runs the programs of `sonde_execute`, each in a process of its own.
//!
//! The interpreter cannot interrupt a single regular-expression match, but a process can
//! be killed at any time. It holds nothing worth stealing either: no environment, no
//! engine, only a pipe on which it asks for calls.
//!
//! Only a program that calls [`run_worker`] can provide that process, see [`use_worker`].
//! Without it a thread has to do. A stuck one cannot be stopped and keeps its slot until
//! the match ends, which bounds how many there can be.

use crate::{ops::Op, output::with_fix, script::ScriptLimits};
use futures_util::{StreamExt, future::BoxFuture, stream::FuturesUnordered};
use psychoscript::{
    DiagnosticKind, HostError, HostFunction, HostResult, HostValue, LimitNames, Limits,
    ProgramOptions, Runtime,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sonde_proto::{ErrorCode, SondeError, SondeResult};
use std::{
    collections::HashMap,
    io::{BufRead, Write},
    path::{Path, PathBuf},
    process::{ExitCode, Stdio},
    sync::{Arc, Mutex, OnceLock, PoisonError},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    sync::{OwnedSemaphorePermit, oneshot},
    time::timeout,
};

pub(crate) type Args = Map<String, Value>;
/// Makes one call to `sonde.*`.
pub(crate) type Caller =
    Arc<dyn Fn(Op, Args) -> BoxFuture<'static, SondeResult<Value>> + Send + Sync>;

/// Address space of a worker process, far above what the interpreter's own limits allow.
const MAX_MEMORY: u64 = 1 << 30;
/// All that one program may say, its calls included.
const MAX_SAID: u64 = 64 << 20;
/// `serde_json` reads 128 levels, and a message adds some.
const MAX_VALUE_DEPTH: usize = 100;

/// What became of a program.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Ended {
    pub result: Result<Value, SondeError>,
    pub logs: Vec<String>,
    pub logs_truncated: bool,
}

// One JSON value per line. To the worker: `Start`, then an `Answer` for each `Call`.

#[derive(Serialize, Deserialize)]
struct Start {
    code: String,
    limits: ScriptLimits,
}

#[derive(Serialize, Deserialize)]
struct Answer {
    id: u64,
    result: Result<Value, SondeError>,
}

#[derive(Serialize, Deserialize)]
enum Said {
    Call { id: u64, op: Op, args: Args },
    Ended(Ended),
}

fn line(message: &impl Serialize) -> Vec<u8> {
    let mut line = serde_json::to_vec(message).unwrap_or_default();
    line.push(b'\n');
    line
}

static WORKER: OnceLock<PathBuf> = OnceLock::new();

/// First and only argument of a worker process.
pub const WORKER_ARGUMENT: &str = "__run-program";

/// Run programs in processes of `program`, which must call [`run_worker`] when its first
/// argument is [`WORKER_ARGUMENT`]. Holds for the whole process; the first call counts.
pub fn use_worker(program: PathBuf) {
    let _ = WORKER.set(program);
}

/// Run `code` for at most `limit`. `slot` is free again when nothing of it runs any more.
pub(crate) async fn run(
    code: &str,
    limits: ScriptLimits,
    call: Caller,
    slot: OwnedSemaphorePermit,
    limit: Duration,
) -> SondeResult<Ended> {
    let ended = match WORKER.get() {
        Some(program) => {
            // Dropping the work, here or by a caller that hangs up, kills the process.
            let ended = timeout(limit, in_process(program, code, limits, call)).await;
            drop(slot);
            ended
        }
        None => timeout(limit, in_thread(code, limits, call, slot)).await,
    };
    ended.unwrap_or_else(|_| {
        Err(
            SondeError::timeout("the program", limits.timeout_ms).with_fix(
                "Simplify any regular expression with nested repetition, or do less per program.",
            ),
        )
    })
}

fn interrupted() -> SondeError {
    SondeError::internal("the program was interrupted")
}

async fn in_process(
    program: &Path,
    code: &str,
    limits: ScriptLimits,
    call: Caller,
) -> SondeResult<Ended> {
    // The server's own environment holds API tokens.
    let mut child = tokio::process::Command::new(program)
        .arg(WORKER_ARGUMENT)
        .env_clear()
        .envs(std::env::var_os("TZ").map(|zone| ("TZ", zone)))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| SondeError::internal("cannot start a process for the program"))?;
    let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        return Err(interrupted());
    };
    let mut said = BufReader::new(stdout.take(MAX_SAID)).lines();
    let mut calls = FuturesUnordered::new();
    let code = code.to_owned();
    let mut next = Some(line(&Start { code, limits }));
    loop {
        if let Some(message) = next.take() {
            // The worker always reads, whatever the program does.
            let sent = stdin.write_all(&message).await;
            sent.map_err(|_| interrupted())?;
        }
        tokio::select! {
            said = said.next_line() => {
                let said = said.ok().flatten().ok_or_else(interrupted)?;
                match serde_json::from_str(&said).map_err(|_| interrupted())? {
                    Said::Ended(ended) => return Ok(ended),
                    Said::Call { id, op, args } => {
                        let answer = call(op, args);
                        calls.push(async move { line(&Answer { id, result: answer.await }) });
                    }
                }
            }
            Some(answer) = calls.next() => next = Some(answer),
        }
    }
}

async fn in_thread(
    code: &str,
    limits: ScriptLimits,
    call: Caller,
    slot: OwnedSemaphorePermit,
) -> SondeResult<Ended> {
    let (mut tx, rx) = oneshot::channel();
    let engine = tokio::runtime::Handle::current();
    let code = code.to_owned();
    // Not `spawn_blocking`: a stuck program would keep the process from shutting down.
    std::thread::Builder::new()
        .name("sonde-script".into())
        .spawn(move || {
            let _slot = slot;
            let ended = engine.block_on(async {
                tokio::select! {
                    ended = interpret(&code, limits, call) => Some(ended),
                    // The caller gave up or disconnected.
                    () = tx.closed() => None,
                }
            });
            if let Some(ended) = ended {
                let _ = tx.send(ended);
            }
        })
        .map_err(|_| SondeError::internal("could not start a thread"))?;
    rx.await.map_err(|_| interrupted())
}

/// Run the program that arrives on stdin and report on stdout.
pub fn run_worker() -> ExitCode {
    limit_memory();
    let mut lines = std::io::BufReader::new(std::io::stdin()).lines();
    let start = lines.next().and_then(Result::ok);
    let start = start.and_then(|line| serde_json::from_str::<Start>(&line).ok());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build();
    let (Some(Start { code, limits }), Ok(runtime)) = (start, runtime) else {
        return ExitCode::FAILURE;
    };
    let say = |said: &Said| {
        let mut out = std::io::stdout().lock();
        out.write_all(&line(said)).and_then(|()| out.flush())
    };
    type Waiting = HashMap<u64, oneshot::Sender<SondeResult<Value>>>;
    let waiting = Arc::new(Mutex::new((0, Waiting::new())));
    let answered = waiting.clone();
    std::thread::spawn(move || {
        for line in lines.map_while(Result::ok) {
            let Ok(Answer { id, result }) = serde_json::from_str(&line) else {
                break;
            };
            let mut waiting = answered.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(call) = waiting.1.remove(&id) {
                let _ = call.send(result);
            }
        }
        // The server is gone, and nobody else would stop a stuck program.
        std::process::exit(1);
    });
    let call: Caller = Arc::new(move |op, args| {
        let (tx, rx) = oneshot::channel();
        let id = {
            let mut waiting = waiting.lock().unwrap_or_else(PoisonError::into_inner);
            waiting.0 += 1;
            let id = waiting.0;
            waiting.1.insert(id, tx);
            id
        };
        let asked = say(&Said::Call { id, op, args });
        Box::pin(async move {
            asked.map_err(|_| interrupted())?;
            rx.await.map_err(|_| interrupted())?
        })
    });
    let ended = runtime.block_on(interpret(&code, limits, call));
    match say(&Said::Ended(ended)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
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

async fn interpret(code: &str, limits: ScriptLimits, call: Caller) -> Ended {
    let vm = Runtime::make()
        // It already has a thread of its own.
        .offload(false)
        .globals(move |_| [("sonde", sonde_object(&call))])
        .limits(Limits {
            timeout_ms: Some(limits.timeout_ms.max(1)),
            slice_ms: Some(limits.slice_ms.max(1)),
            max_steps: Some(limits.max_steps.max(1)),
            max_heap_bytes: Some(limits.max_heap_bytes.max(1)),
            max_source_bytes: Some(limits.max_source_bytes.max(1)),
            max_result_bytes: Some(limits.max_result_bytes.max(1)),
            max_output_bytes: Some(limits.max_log_bytes),
            max_array_length: Some(1_000_000),
            max_value_depth: Some(MAX_VALUE_DEPTH),
            names: LimitNames {
                max_result_bytes: Some("the result size"),
                ..LimitNames::default()
            },
            ..Limits::default()
        });
    let Ok(outcome) = vm.program(code, &ProgramOptions::new()).run_async().await else {
        return Ended {
            result: Err(interrupted()),
            logs: Vec::new(),
            logs_truncated: false,
        };
    };
    let result = outcome.json().map(|v| serde_json::json!(v)).map_err(|d| {
        let (code, fix) = explain(&d.kind);
        let at = d.location.map_or(String::new(), |(line, col)| {
            format!(" at line {line}, column {col}")
        });
        let message = format!("{}{at}: {}", d.kind, d.message_lossy());
        SondeError::new(code, message).with_fix(fix)
    });
    Ended {
        result,
        logs: outcome.log_lines(),
        logs_truncated: outcome.truncated,
    }
}

/// `f("x", {a})`, `f({x, a})` and `f()` all become `{x, a}`.
fn call_args(args: &[HostValue], positional: Option<&str>) -> SondeResult<Args> {
    let mut out = Map::new();
    let mut rest = args;
    if let (Some(key), Some(HostValue::String(s))) = (positional, args.first()) {
        out.insert(key.into(), s.to_string_lossy().into());
        rest = &args[1..];
    }
    for arg in rest {
        match arg.to_json() {
            None | Some(Value::Null) => {}
            Some(Value::Object(o)) => out.extend(o),
            Some(_) => {
                let first = positional.map_or(String::new(), |p| format!("{p}, "));
                return Err(SondeError::invalid("unexpected argument")
                    .with_fix(format!("Call it as ({first}{{options}}).")));
            }
        }
    }
    Ok(out)
}

fn host_function(call: &Caller, op: Op, positional: Option<&'static str>) -> HostValue {
    let call = call.clone();
    HostFunction::new_async(move |args, _| {
        let answer = call_args(&args, positional).map(|args| call(op, args));
        async move {
            let answer = match answer {
                Ok(answer) => answer.await,
                Err(e) => Err(e),
            };
            match answer {
                Ok(v) => HostResult::Ok(HostValue::from_json(&v)),
                Err(e) => Err(thrown(with_fix(e))),
            }
        }
    })
    .named(op.script_name())
    .into()
}

/// A catchable `Error` with `code`, `fix` and `retryable`.
fn thrown(e: SondeError) -> HostValue {
    let fix = e.fix.clone().unwrap_or_default();
    HostError::new(format!("{e}\nfix: {fix}"))
        .with_field("code", e.code.as_str())
        .with_field("fix", fix)
        .with_field("retryable", e.is_retryable())
        .into()
}

fn sonde_object(call: &Caller) -> HostValue {
    let f = |op, positional| host_function(call, op, positional);
    HostValue::object([
        ("search", f(Op::Search, Some("query"))),
        ("email", f(Op::Email, Some("question"))),
        ("scrape", f(Op::Scrape, Some("url"))),
        ("crawl", f(Op::Crawl, Some("url"))),
        ("map", f(Op::Map, Some("url"))),
        ("handoff", f(Op::SessionHandoff, Some("session_id"))),
        ("status", f(Op::Status, None)),
        ("read", f(Op::Read, Some("file"))),
        (
            "session",
            HostValue::object([
                ("create", f(Op::SessionCreate, None)),
                ("list", f(Op::SessionList, None)),
                ("act", f(Op::SessionAct, Some("session_id"))),
                ("handoff", f(Op::SessionHandoff, Some("session_id"))),
                ("close", f(Op::SessionClose, Some("session_id"))),
            ]),
        ),
    ])
}

const TIMEOUT_FIX: &str =
    "Do less per program: fewer pages, or start a crawl and continue with its job_id.";

fn explain(kind: &DiagnosticKind) -> (ErrorCode, &'static str) {
    use DiagnosticKind::*;
    match kind {
        ParseError => (
            ErrorCode::InvalidRequest,
            "Fix the syntax. Pass a plain JavaScript program body, not a module or a function.",
        ),
        UnsupportedSyntax => (
            ErrorCode::InvalidRequest,
            "Rewrite that line with simpler JavaScript.",
        ),
        InvalidDataValue => (
            ErrorCode::InvalidRequest,
            "Return plain JSON data: await promises and leave out functions.",
        ),
        TimeoutExceeded => (ErrorCode::Timeout, TIMEOUT_FIX),
        SliceExceeded | StepExceeded => (
            ErrorCode::PayloadTooLarge,
            "Loop less: filter early and handle fewer items per program.",
        ),
        MemoryLimitExceeded | ObjectLimitExceeded | StringLimitExceeded => (
            ErrorCode::PayloadTooLarge,
            "Keep less in memory: slice page text as soon as it arrives.",
        ),
        ResultLimitExceeded => (
            ErrorCode::PayloadTooLarge,
            "Return less: pick fields and slice long text.",
        ),
        _ => (
            ErrorCode::InvalidRequest,
            "Read the message and correct the program. Wrap sonde calls in try/catch to keep partial results.",
        ),
    }
}
