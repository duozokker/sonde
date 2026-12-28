//! REST + WebSocket gateway over a [`SondeRuntime`].
//!
//! | Area | Routes |
//! |---|---|
//! | Health | `GET /health`, `/healthz` (open), `GET /metrics` |
//! | Native | `/api/*`: `sonde-proto` types as they are |
//! | Tavily | `POST /search`, `/tavily/search` |
//! | Firecrawl v2 | `POST /v2/scrape`, `/v2/search`, `/v2/map`, `/v2/crawl`, `/v2/batch/scrape`; `GET`, `DELETE /v2/{crawl,batch/scrape}/{id}`; `GET …/errors`, `/v2/crawl/active` |
//! | Browserbase v1 | `GET`, `POST /v1/sessions`; `GET`, `POST`, `DELETE /v1/sessions/{id}`; `GET …/debug`; `POST …/act`; `POST /v1/contexts` |
//! | CDP | `GET /v1/sessions/{id}/cdp`, `/cdp/{id}` (WebSocket; API token or the session's `signingKey`) |
//! | Takeover | `POST /v1/sessions/{id}/takeover`, `GET /v1/takeover/{id}` |
//! | Takeover (ticket) | `GET /takeover/{id}`; `POST /v1/takeover/{id}/{redeem,finish,cancel}`; `GET …/ws` |
//! | Live view | `GET /live/{id}`, `/live/{id}/ws` (the link's token is checked on the socket) |
//! | MCP | `GET`, `POST`, `DELETE /mcp` through [`McpHttpHandler`] |
//!
//! With `api_token` set, everything except health, the two HTML shells and the
//! takeover/live routes needs `Authorization: Bearer`, `x-api-key` or
//! `x-bb-api-key`. Without it, requests with a foreign `Origin` or `Host` are refused.
//! WebSockets with a foreign `Origin` always are.
//!
//! The viewer WebSocket protocol is documented in [`takeover`].

mod auth;
pub mod browserbase;
mod cdp;
mod error;
pub mod firecrawl;
mod mcp;
mod metrics;
mod native;
pub mod takeover;
pub mod tavily;
mod unknown;

pub use error::{ApiError, ApiResult};
pub use mcp::{McpHttpHandler, McpHttpRequest};
pub use unknown::Unknown;

use axum::{
    Router,
    extract::DefaultBodyLimit,
    middleware::from_fn_with_state,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use chrono::{DateTime, Utc};
use serde_json::Value;
use sonde_proto::{ErrorCode, Sensitive, SondeConfig, SondeError, SondeResult, SondeRuntime};
use std::{
    collections::{HashMap, VecDeque},
    future::Future,
    sync::{Arc, Mutex, MutexGuard, atomic::AtomicBool},
    time::{Duration, Instant},
};
use tokio::{
    net::TcpListener,
    sync::{Semaphore, watch},
};

/// The bundled takeover viewer, used unless [`ApiState::with_takeover_html`] replaces it.
pub const DEFAULT_TAKEOVER_HTML: &str = include_str!("takeover.html");

const DEFAULT_MAX_BODY_BYTES: usize = 2 << 20;
/// Takeover bodies are a token and a note.
const MAX_PUBLIC_BODY_BYTES: usize = 16 << 10;
const REMEMBERED_CRAWLS: usize = 1024;
/// Viewer sockets that have not proven anything yet, each for a few seconds at most.
const UNPROVEN_SOCKETS: usize = 64;
/// Leaves most of a container's usual 30 second grace period to the browsers.
const DRAIN: Duration = Duration::from_secs(5);

/// What the gateway knows about a session it created, beyond the pool's view.
#[derive(Debug, Clone, Default)]
pub(crate) struct SessionMeta {
    pub project_id: Option<String>,
    pub keep_alive: bool,
    pub user_metadata: Option<Value>,
    pub cdp_clients: usize,
    pub takeovers: Vec<String>,
    pub created: Option<Instant>,
    /// Opens this session's CDP socket and nothing else. Browserbase SDKs pass
    /// `connectUrl` on without any header, so it has to travel in the URL.
    pub signing_key: Option<SigningKey>,
}

/// A copied `connectUrl` must not outlive a human's takeover, so a key ends with the
/// lease it was made under.
#[derive(Debug, Clone)]
pub(crate) struct SigningKey {
    pub key: Sensitive,
    pub revoked: watch::Receiver<bool>,
}

impl SigningKey {
    pub(crate) fn is_valid(&self) -> bool {
        !cdp::is_revoked(&self.revoked)
    }
}

/// When a session last changed, seen from here.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct SessionTimes {
    pub updated: Option<DateTime<Utc>>,
    pub ended: Option<DateTime<Utc>>,
    /// Ended through this API rather than by itself.
    pub released: bool,
}

/// Requested formats per crawl job, oldest first.
type CrawlFormats = VecDeque<(String, firecrawl::Wanted)>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Everything the handlers share. Cheap to clone.
#[derive(Clone)]
pub struct ApiState {
    runtime: Arc<dyn SondeRuntime>,
    mcp: Option<Arc<dyn McpHttpHandler>>,
    takeover_html: Arc<str>,
    takeover_router: Option<Router>,
    max_body_bytes: usize,
    metrics: Arc<metrics::Metrics>,
    sessions: Arc<Mutex<HashMap<String, SessionMeta>>>,
    times: Arc<Mutex<HashMap<String, SessionTimes>>>,
    /// Whether something fills `times` yet.
    watching: Arc<AtomicBool>,
    crawls: Arc<Mutex<CrawlFormats>>,
    unproven: Arc<Semaphore>,
}

impl ApiState {
    pub fn new(runtime: Arc<dyn SondeRuntime>) -> Self {
        Self {
            runtime,
            mcp: None,
            takeover_html: DEFAULT_TAKEOVER_HTML.into(),
            takeover_router: None,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
            metrics: Arc::default(),
            sessions: Arc::default(),
            times: Arc::default(),
            watching: Arc::default(),
            crawls: Arc::default(),
            unproven: Arc::new(Semaphore::new(UNPROVEN_SOCKETS)),
        }
    }

    /// Serve `/mcp` with this handler.
    #[must_use]
    pub fn with_mcp_handler(mut self, handler: Arc<dyn McpHttpHandler>) -> Self {
        self.mcp = Some(handler);
        self
    }

    /// A self-contained page speaking the protocol in [`takeover`].
    #[must_use]
    pub fn with_takeover_html(mut self, html: impl Into<Arc<str>>) -> Self {
        self.takeover_html = html.into();
        self
    }

    /// Serve `/takeover/{id}` and what its page needs from this router, instead of the
    /// bundled page. It must check the takeover ticket itself.
    #[must_use]
    pub fn with_takeover_router(mut self, router: Router) -> Self {
        self.takeover_router = Some(router);
        self
    }

    /// Limit for authenticated request bodies. 2 MiB by default.
    #[must_use]
    pub fn with_max_body_bytes(mut self, bytes: usize) -> Self {
        self.max_body_bytes = bytes;
        self
    }

    pub fn runtime(&self) -> &dyn SondeRuntime {
        &*self.runtime
    }

    pub fn config(&self) -> &SondeConfig {
        self.runtime.config()
    }

    pub(crate) fn mcp_handler(&self) -> Option<&Arc<dyn McpHttpHandler>> {
        self.mcp.as_ref()
    }

    pub(crate) fn takeover_html(&self) -> &str {
        &self.takeover_html
    }

    pub(crate) fn metrics(&self) -> &metrics::Metrics {
        &self.metrics
    }

    pub(crate) fn sessions(&self) -> MutexGuard<'_, HashMap<String, SessionMeta>> {
        lock(&self.sessions)
    }

    pub(crate) fn remember_crawl(&self, id: &str, formats: firecrawl::Wanted) {
        let mut crawls = lock(&self.crawls);
        if crawls.len() >= REMEMBERED_CRAWLS {
            crawls.pop_front();
        }
        crawls.push_back((id.to_owned(), formats));
    }

    pub(crate) fn crawl_formats(&self, id: &str) -> Option<firecrawl::Wanted> {
        lock(&self.crawls)
            .iter()
            .find(|(job, _)| job == id)
            .map(|(_, formats)| formats.clone())
    }
}

async fn not_found() -> Response {
    ApiError::from(SondeError::new(ErrorCode::NotFound, "no such route")).into_response()
}

async fn method_not_allowed() -> Response {
    let mut response = ApiError::from(SondeError::invalid("method not allowed")).into_response();
    *response.status_mut() = axum::http::StatusCode::METHOD_NOT_ALLOWED;
    response
}

/// The complete gateway.
pub fn build_router(state: ApiState) -> Router {
    let protected = Router::new()
        .route("/metrics", get(metrics::metrics))
        .route("/search", post(tavily::search))
        .route("/tavily/search", post(tavily::search))
        .route("/v2/scrape", post(firecrawl::scrape))
        .route("/v2/search", post(firecrawl::search))
        .route("/v2/batch/scrape", post(firecrawl::start_batch))
        .route(
            "/v2/batch/scrape/{id}",
            get(firecrawl::batch_status).delete(firecrawl::cancel_crawl),
        )
        .route("/v2/batch/scrape/{id}/errors", get(firecrawl::crawl_errors))
        .route("/v2/crawl", post(firecrawl::start_crawl))
        .route("/v2/crawl/active", get(firecrawl::active_crawls))
        .route(
            "/v2/crawl/{id}",
            get(firecrawl::crawl_status).delete(firecrawl::cancel_crawl),
        )
        .route("/v2/crawl/{id}/errors", get(firecrawl::crawl_errors))
        .route("/v2/map", post(firecrawl::map))
        .route(
            "/v1/sessions",
            get(browserbase::list).post(browserbase::create),
        )
        .route(
            "/v1/sessions/{id}",
            get(browserbase::get)
                .post(browserbase::update)
                .delete(browserbase::release),
        )
        .route("/v1/contexts", post(browserbase::create_context))
        .route("/v1/sessions/{id}/debug", get(browserbase::debug))
        .route("/v1/sessions/{id}/act", post(browserbase::act))
        .route("/v1/sessions/{id}/takeover", post(takeover::request))
        .route("/v1/takeover/{id}", get(takeover::info))
        .route(
            "/mcp",
            get(mcp::endpoint).post(mcp::endpoint).delete(mcp::endpoint),
        )
        .merge(native::routes())
        .route_layer(from_fn_with_state(state.clone(), auth::require_token))
        .layer(DefaultBodyLimit::max(state.max_body_bytes));

    // Reachable without the API token; the takeover ticket or control token guards these.
    let public = Router::new()
        .route("/health", get(metrics::health))
        .route("/healthz", get(metrics::health))
        .route("/v1/takeover/{id}/redeem", post(takeover::redeem))
        .route("/v1/takeover/{id}/finish", post(takeover::finish))
        .route("/v1/takeover/{id}/cancel", post(takeover::cancel))
        .route("/v1/takeover/{id}/ws", get(takeover::control_ws))
        // `connect` checks the API token or the session's signing key.
        .route("/v1/sessions/{id}/cdp", get(cdp::connect))
        .route("/cdp/{id}", get(cdp::connect))
        .route("/live/{id}", get(takeover::live_page))
        .route("/live/{id}/ws", get(takeover::live_ws))
        .layer(DefaultBodyLimit::max(MAX_PUBLIC_BODY_BYTES));

    let takeover_page = match state.takeover_router.clone() {
        Some(router) => router.with_state(()),
        None => Router::new().route("/takeover/{id}", get(takeover::takeover_page)),
    };

    public
        .merge(takeover_page)
        .merge(protected)
        .fallback(not_found)
        .method_not_allowed_fallback(method_not_allowed)
        .layer(from_fn_with_state(state.clone(), auth::guard_local))
        .layer(from_fn_with_state(state.clone(), metrics::count))
        .with_state(state)
}

/// Bind `config.bind_addr` and serve until Ctrl-C or SIGTERM.
pub async fn serve(state: ApiState) -> SondeResult<()> {
    state.config().validate()?;
    let addr = state.config().bind_addr;
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|e| SondeError::internal(format!("cannot listen on {addr}: {e}")))?;
    serve_with_shutdown(listener, state, shutdown_signal()).await
}

/// Serve an already bound listener until `shutdown` resolves. Requests still running
/// then get [`DRAIN`] to finish.
pub async fn serve_with_shutdown(
    listener: TcpListener,
    state: ApiState,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> SondeResult<()> {
    state.config().validate()?;
    let addr = listener
        .local_addr()
        .map_err(|e| SondeError::internal(format!("listener has no address: {e}")))?;
    if auth::api_token(state.config()).is_none() && !addr.ip().is_loopback() {
        return Err(SondeError::new(
            ErrorCode::NotConfigured,
            "refusing to listen on a public address without an API token",
        )
        .with_fix("Set api_token, or bind to 127.0.0.1."));
    }
    tracing::info!(%addr, "sonde-api listening");
    let (stopping, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = axum::serve(listener, build_router(state)).with_graceful_shutdown(async move {
        shutdown.await;
        let _ = stopping.send(());
    });
    let out_of_time = async {
        if stopped.await.is_err() {
            std::future::pending::<()>().await;
        }
        tokio::time::sleep(DRAIN).await;
    };
    tokio::select! {
        served = server => served
            .map_err(|e| SondeError::internal(format!("server failed: {e}"))),
        () = out_of_time => Ok(()),
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        // Without a handler, never resolve rather than shut down at once.
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let terminate = async {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut stream) => {
                stream.recv().await;
            }
            Err(_) => std::future::pending().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
    }
}
