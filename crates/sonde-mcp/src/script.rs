//! `sonde_execute`: a confined PsychoScript program whose only capability is `sonde`.
//!
//! The interpreter cannot interrupt a single regular-expression match. Each program
//! therefore runs on its own thread, so the call still returns on time. A stuck thread
//! keeps its slot until the match ends, which bounds how many there can be.

use crate::{
    ops::{self, Op},
    output::{ToolOutput, with_fix},
};
use psychoscript::{
    DiagnosticKind, HostError, HostFunction, HostResult, HostValue, LimitNames, Limits,
    ProgramOptions, Runtime,
};
use serde_json::{Map, Value, json};
use sonde_proto::{ErrorCode, SondeError, SondeResult, SondeRuntime};
use std::{
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};
use tokio::sync::{Semaphore, oneshot};

pub(crate) const MAX_TIMEOUT_MS: u64 = 55_000;
/// Host calls of one program that run at the same time.
const PARALLEL_CALLS: usize = 8;

/// How long a program waits for a free slot.
const SLOT_WAIT: Duration = Duration::from_secs(10);

/// Hard limits on one program.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScriptLimits {
    /// Wall clock, waiting for the engine included.
    pub timeout_ms: u64,
    /// Longest stretch of pure computation.
    pub slice_ms: u64,
    pub max_steps: u64,
    pub max_heap_bytes: u64,
    pub max_source_bytes: usize,
    /// JSON size of the returned value.
    pub max_result_bytes: usize,
    pub max_log_bytes: usize,
    /// Calls to `sonde.*`.
    pub max_calls: usize,
}

impl Default for ScriptLimits {
    fn default() -> Self {
        Self {
            timeout_ms: 50_000,
            slice_ms: 2_000,
            max_steps: 5_000_000,
            max_heap_bytes: 64 * 1024 * 1024,
            max_source_bytes: 64 * 1024,
            max_result_bytes: 256 * 1024,
            max_log_bytes: 8 * 1024,
            max_calls: 50,
        }
    }
}

/// What one program did, for the failure report.
struct Run {
    runtime: Arc<dyn SondeRuntime>,
    max_calls: usize,
    slots: Semaphore,
    log: Mutex<Log>,
}

#[derive(Default)]
struct Log {
    calls: usize,
    /// Things that outlive the program.
    created: Vec<Value>,
}

impl Run {
    fn log(&self) -> MutexGuard<'_, Log> {
        self.log.lock().unwrap_or_else(|e| e.into_inner())
    }

    async fn call(&self, op: Op, args: SondeResult<Map<String, Value>>) -> SondeResult<Value> {
        let args = args?;
        if args.contains_key("screenshot") {
            return Err(
                SondeError::invalid("screenshots are not available in scripts")
                    .with_fix("Use the page text and elements, or call the session tool directly."),
            );
        }
        {
            let mut log = self.log();
            if log.calls >= self.max_calls {
                return Err(SondeError::new(
                    ErrorCode::PayloadTooLarge,
                    format!("a program may make {} sonde calls", self.max_calls),
                )
                .with_fix("Return what you have and continue in another program."));
            }
            log.calls += 1;
        }
        let _slot = self
            .slots
            .acquire()
            .await
            .map_err(|_| SondeError::internal("run ended"))?;
        let created = |id: Value| {
            let entry = json!({ "by": op.script_name(), "id": id });
            self.log().created.push(entry);
        };
        let out = ops::run(&*self.runtime, op, args, &|job| created(job.into())).await?;
        let value = out.result.output;
        let id = match op {
            Op::SessionCreate => value.get("session_id"),
            Op::SessionHandoff if value.get("url").is_some() => value.get("takeover_id"),
            _ => None,
        };
        if let Some(id) = id {
            created(id.clone());
        }
        Ok(value)
    }
}

/// `f("x", {a})`, `f({x, a})` and `f()` all become `{x, a}`.
fn call_args(args: &[HostValue], positional: Option<&str>) -> SondeResult<Map<String, Value>> {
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

fn host_function(run: &Arc<Run>, op: Op, positional: Option<&'static str>) -> HostValue {
    let run = run.clone();
    HostFunction::new_async(move |args, _| {
        let run = run.clone();
        let args = call_args(&args, positional);
        async move {
            match run.call(op, args).await {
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

fn sonde_object(run: &Arc<Run>) -> HostValue {
    let f = |op, positional| host_function(run, op, positional);
    HostValue::object([
        ("search", f(Op::Search, Some("query"))),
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

/// Run `code`. Always untrusted: whatever it returns, logs or throws may quote a page.
pub(crate) async fn execute(
    runtime: Arc<dyn SondeRuntime>,
    limits: ScriptLimits,
    slots: &Arc<Semaphore>,
    code: &str,
) -> ToolOutput {
    let Ok(Ok(slot)) = tokio::time::timeout(SLOT_WAIT, slots.clone().acquire_owned()).await else {
        let busy = SondeError::new(ErrorCode::CapacityExhausted, "every program slot is busy");
        return ToolOutput::error(
            busy.with_fix("Retry shortly, or call sonde_search and sonde_scrape directly."),
        );
    };
    let run = Arc::new(Run {
        runtime,
        max_calls: limits.max_calls,
        slots: Semaphore::new(PARALLEL_CALLS),
        log: Mutex::default(),
    });
    let globals = run.clone();
    let vm = Runtime::make()
        // It already has a thread of its own.
        .offload(false)
        .globals(move |_| [("sonde", sonde_object(&globals))])
        .limits(Limits {
            timeout_ms: Some(limits.timeout_ms.max(1)),
            slice_ms: Some(limits.slice_ms.max(1)),
            max_steps: Some(limits.max_steps.max(1)),
            max_heap_bytes: Some(limits.max_heap_bytes.max(1)),
            max_source_bytes: Some(limits.max_source_bytes.max(1)),
            max_result_bytes: Some(limits.max_result_bytes.max(1)),
            max_output_bytes: Some(limits.max_log_bytes),
            max_array_length: Some(1_000_000),
            names: LimitNames {
                max_result_bytes: Some("the result size"),
                ..LimitNames::default()
            },
            ..Limits::default()
        });
    let program = vm.program(code, &ProgramOptions::new());
    let (mut tx, rx) = oneshot::channel();
    let engine = tokio::runtime::Handle::current();
    // Not `spawn_blocking`: a stuck program would keep the process from shutting down.
    let thread = std::thread::Builder::new()
        .name("sonde-script".into())
        .spawn(move || {
            let _slot = slot;
            let outcome = engine.block_on(async {
                tokio::select! {
                    outcome = program.run_async() => Some(outcome),
                    // The caller gave up or disconnected.
                    () = tx.closed() => None,
                }
            });
            if let Some(outcome) = outcome {
                let _ = tx.send(outcome);
            }
        });
    if thread.is_err() {
        return ToolOutput::error(SondeError::internal("could not start a thread"));
    }
    // The interpreter enforces its own timeout; this catches what it cannot interrupt.
    let grace = Duration::from_millis(limits.timeout_ms.saturating_add(1_000));
    let outcome = match tokio::time::timeout(grace, rx).await {
        Ok(Ok(Ok(outcome))) => outcome,
        Ok(_) => {
            return failure(
                &run,
                SondeError::internal("the program was interrupted"),
                &[],
            );
        }
        Err(_) => {
            let e = SondeError::timeout("the program", limits.timeout_ms).with_fix(
                "Simplify any regular expression with nested repetition, or do less per program.",
            );
            return failure(&run, e, &[]);
        }
    };
    let logs = outcome.log_lines();
    match outcome.json() {
        Ok(result) => {
            let mut v = json!({ "result": result });
            if !logs.is_empty() {
                v["logs"] = json!(logs);
            }
            if outcome.truncated {
                v["logs_truncated"] = true.into();
            }
            let calls = run.log().calls;
            let mut out = ToolOutput::untrusted(v);
            out.result = out.result.with_metadata(json!({ "calls": calls }));
            out
        }
        Err(d) => {
            let (code, fix) = explain(&d.kind);
            let at = d.location.map_or(String::new(), |(line, col)| {
                format!(" at line {line}, column {col}")
            });
            let message = format!("{}{at}: {}", d.kind, d.message_lossy());
            failure(&run, SondeError::new(code, message).with_fix(fix), &logs)
        }
    }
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

/// Reports what still exists, so a retry does not create it twice.
fn failure(run: &Run, e: SondeError, logs: &[String]) -> ToolOutput {
    let mut out = ToolOutput::error(e).mark_untrusted();
    let created = std::mem::take(&mut run.log().created);
    if !created.is_empty() {
        out.result.content.push_str(&format!(
            "\nStill open from this program, reuse or close them: {}",
            json!(created)
        ));
        out.result.output["created"] = json!(created);
        out = out.keeping("created", json!(created));
    }
    if !logs.is_empty() {
        out.result
            .content
            .push_str(&format!("\nlogs:\n{}", logs.join("\n")));
        out.result.output["logs"] = json!(logs);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use sonde_proto::mock::MockRuntime;

    #[tokio::test(start_paused = true)]
    async fn a_full_server_answers_instead_of_queueing_forever() {
        let slots = Arc::new(Semaphore::new(0));
        let runtime = Arc::new(MockRuntime::default());
        let out = execute(runtime, ScriptLimits::default(), &slots, "return 1").await;
        assert!(out.result.is_error);
        assert!(out.result.content.starts_with("capacity_exhausted"));
    }
}
