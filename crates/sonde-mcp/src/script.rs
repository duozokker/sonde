//! `sonde_execute`: a confined PsychoScript program whose only capability is `sonde`.
//!
//! The program itself runs elsewhere, see [`crate::worker`]. This side makes its calls,
//! with every limit on them, and reports what became of it.

use crate::{
    ops::{self, Op},
    output::ToolOutput,
    worker::{self, Args, Ended},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sonde_proto::{ErrorCode, SondeError, SondeResult, SondeRuntime};
use std::{
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};
use tokio::sync::Semaphore;

pub(crate) const MAX_TIMEOUT_MS: u64 = 55_000;
/// Host calls of one program that run at the same time.
const PARALLEL_CALLS: usize = 8;

/// How long a program waits for a free slot.
const SLOT_WAIT: Duration = Duration::from_secs(10);

/// Hard limits on one program.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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

    async fn call(&self, op: Op, args: Args) -> SondeResult<Value> {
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
    let caller = run.clone();
    let call: worker::Caller = Arc::new(move |op, args| {
        let run = caller.clone();
        Box::pin(async move { run.call(op, args).await })
    });
    // The interpreter enforces its own timeout; this catches what it cannot interrupt.
    let grace = Duration::from_millis(limits.timeout_ms.saturating_add(1_000));
    let ended = match worker::run(code, limits, call, slot, grace).await {
        Ok(ended) => ended,
        Err(e) => return failure(&run, e, &[]),
    };
    let Ended {
        result,
        logs,
        logs_truncated,
    } = ended;
    match result {
        Ok(result) => {
            let mut v = json!({ "result": result });
            if !logs.is_empty() {
                v["logs"] = json!(logs);
            }
            if logs_truncated {
                v["logs_truncated"] = true.into();
            }
            let calls = run.log().calls;
            let mut out = ToolOutput::untrusted(v);
            out.result = out.result.with_metadata(json!({ "calls": calls }));
            out
        }
        Err(e) => failure(&run, e, &logs),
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
