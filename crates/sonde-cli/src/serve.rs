//! `sonde serve` and `sonde mcp` on the real engine.

use crate::{DaemonRunner, McpStdioRunner, engine::Engine};
use sonde_api::{ApiState, McpHttpHandler, McpHttpRequest};
use sonde_mcp::McpServer;
use sonde_proto::{McpClientMode, Secret, SondeConfig, SondeResult, SondeRuntime, async_trait};
use std::{
    net::{Ipv4Addr, TcpListener},
    sync::{Arc, Mutex, OnceLock},
};

/// MCP on stdin and stdout. A person still needs an address to open a takeover link at,
/// so a gateway of its own runs next to it on a free loopback port.
pub struct StdioMcp {
    gateway: Mutex<Option<TcpListener>>,
    engine: Arc<OnceLock<Arc<Engine>>>,
}

impl StdioMcp {
    pub fn new(engine: Arc<OnceLock<Arc<Engine>>>) -> Self {
        Self {
            gateway: Mutex::default(),
            engine,
        }
    }

    /// Call before the engine starts: links are made from `config`.
    pub fn open_gateway(&self, config: &mut SondeConfig) -> SondeResult<()> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        config.bind_addr = listener.local_addr()?;
        // Those are the daemon's.
        config.public_url = None;
        // Nobody asked for an open API, so other users of this machine get none.
        config.api_token = Some(Secret::new(format!("{:032x}", rand::random::<u128>())));
        *self.gateway.lock().unwrap_or_else(|e| e.into_inner()) = Some(listener);
        Ok(())
    }
}

#[async_trait]
impl McpStdioRunner for StdioMcp {
    async fn run(
        &self,
        runtime: Arc<dyn SondeRuntime>,
        mode: Option<McpClientMode>,
    ) -> SondeResult<()> {
        let mut server = McpServer::new(runtime.clone());
        if let Some(mode) = mode {
            server = server.with_mode(mode);
        }
        let listener = self
            .gateway
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let gateway = async {
            if let Some(listener) = listener {
                let listener = tokio::net::TcpListener::from_std(listener)?;
                let state = api_state(runtime);
                sonde_api::serve_with_shutdown(listener, state, std::future::pending()).await?;
            }
            std::future::pending::<SondeResult<()>>().await
        };
        tokio::select! {
            ended = server.run_stdio() => ended,
            failed = gateway => failed,
            () = upkeep(&self.engine) => Ok(()),
        }
    }
}

/// `/mcp`. The gateway has checked the token and taken it out of the headers.
struct HttpMcp(McpServer);

#[async_trait]
impl McpHttpHandler for HttpMcp {
    async fn handle(&self, request: McpHttpRequest) -> axum::response::Response {
        let mut inner = axum::extract::Request::new(axum::body::Body::from(request.body));
        *inner.method_mut() = request.method;
        *inner.headers_mut() = request.headers;
        self.0.handle_authenticated_http(inner).await
    }
}

/// Everything `sonde serve` answers over HTTP.
pub fn api_state(runtime: Arc<dyn SondeRuntime>) -> ApiState {
    ApiState::new(runtime.clone())
        .with_mcp_handler(Arc::new(HttpMcp(McpServer::new(runtime.clone()))))
        .with_takeover_router(sonde_takeover::takeover_router(runtime.takeover()))
}

/// The engine is passed separately because its upkeep is not part of `SondeRuntime`.
pub struct Daemon(pub Arc<OnceLock<Arc<Engine>>>);

async fn upkeep(engine: &OnceLock<Arc<Engine>>) {
    match engine.get() {
        Some(engine) => engine.clean_up_forever().await,
        None => std::future::pending().await,
    }
}

#[async_trait]
impl DaemonRunner for Daemon {
    async fn serve(&self, runtime: Arc<dyn SondeRuntime>) -> SondeResult<()> {
        let c = runtime.config();
        eprintln!(
            "sonde listens on {} (MCP at {}/mcp)",
            c.bind_addr,
            c.base_url()
        );
        tokio::select! {
            served = sonde_api::serve(api_state(runtime.clone())) => served,
            () = upkeep(&self.0) => Ok(()),
        }
    }
}
