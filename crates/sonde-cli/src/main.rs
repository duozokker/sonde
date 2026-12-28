//! The `sonde` binary. All behaviour lives in the library; this file only plugs the
//! real engine in and makes sure no browser outlives the process.

use sonde_cli::{
    CliHooks, Role,
    engine::Engine,
    remote::RestClient,
    serve::{Daemon, StdioMcp},
};
use sonde_proto::SondeRuntime;
use std::{
    process::ExitCode,
    sync::{Arc, OnceLock},
};
use tokio::signal::unix::{SignalKind, signal};
use tracing_subscriber::EnvFilter;

fn main() -> ExitCode {
    let first = std::env::args_os().nth(1);
    let worker = match first.as_ref().and_then(|a| a.to_str()) {
        Some(sonde_extract::WORKER_ARGUMENT) => Some(sonde_extract::run_worker as fn() -> _),
        Some(sonde_mcp::WORKER_ARGUMENT) => Some(sonde_mcp::run_worker as fn() -> _),
        _ => None,
    };
    if let Some(run) = worker {
        // If memory runs out, Linux should end this process and not the server.
        let _ = std::fs::write("/proc/self/oom_score_adj", "1000");
        return run();
    }
    // Still this very program after an update replaced the file.
    let program = std::path::PathBuf::from("/proc/self/exe");
    let program = if program.exists() {
        Ok(program)
    } else {
        std::env::current_exe()
    };
    if let Ok(program) = program {
        sonde_extract::use_worker(program.clone());
        sonde_mcp::use_worker(program);
    }
    // Logs go to stderr only: stdout carries results, JSON and MCP frames.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            EnvFilter::try_from_env("SONDE_LOG").unwrap_or_else(|_| EnvFilter::new("warn")),
        )
        .init();
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("error: cannot start: {e}");
            return ExitCode::FAILURE;
        }
    };
    let code = runtime.block_on(run());
    // `sonde mcp` leaves a thread blocked on stdin; do not wait for it.
    runtime.shutdown_background();
    code
}

async fn run() -> ExitCode {
    let running: Arc<OnceLock<Arc<Engine>>> = Arc::default();
    let serving: Arc<OnceLock<()>> = Arc::default();
    let mcp = Arc::new(StdioMcp::new(running.clone()));
    let hooks = CliHooks {
        mcp: Some(mcp.clone()),
        daemon: Some(Arc::new(Daemon(running.clone()))),
        remote: Some(Arc::new(RestClient)),
        engine_is_real: true,
        ..CliHooks::default()
    };
    let engine = {
        let (running, serving) = (running.clone(), serving.clone());
        async move |mut config, role| {
            match role {
                Role::Daemon => {
                    let _ = serving.set(());
                }
                Role::Stdio => mcp.open_gateway(&mut config)?,
                Role::Command => {}
            }
            let engine = Engine::start(config, role).await?;
            let _ = running.set(engine.clone());
            Ok(engine as Arc<dyn SondeRuntime>)
        }
    };
    let code = tokio::select! {
        code = sonde_cli::run_cli(std::env::args_os(), engine, hooks) => code,
        code = interrupted(&serving) => code,
    };
    if let Some(engine) = running.get() {
        engine.shutdown().await;
    }
    code
}

/// Ctrl-C or SIGTERM during a command. The daemon handles both itself, to finish
/// running requests first.
async fn interrupted(serving: &OnceLock<()>) -> ExitCode {
    let (Ok(mut int), Ok(mut term)) = (
        signal(SignalKind::interrupt()),
        signal(SignalKind::terminate()),
    ) else {
        return std::future::pending().await;
    };
    let code = tokio::select! {
        _ = int.recv() => 130,
        _ = term.recv() => 143,
    };
    if serving.get().is_some() {
        std::future::pending::<()>().await;
    }
    ExitCode::from(code)
}
