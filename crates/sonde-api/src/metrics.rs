//! `/health` and `/metrics`.

use crate::ApiState;
use axum::{
    Json,
    extract::{RawQuery, Request, State},
    http::{HeaderMap, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde_json::json;
use std::{
    sync::atomic::{AtomicU64, Ordering::Relaxed},
    time::Instant,
};

pub(crate) struct Metrics {
    started: Instant,
    requests: AtomicU64,
    /// Index is the status class minus one.
    responses: [AtomicU64; 5],
    pub auth_failures: AtomicU64,
    pub cdp_connections: AtomicU64,
    pub viewer_connections: AtomicU64,
}

impl Default for Metrics {
    fn default() -> Self {
        Self {
            started: Instant::now(),
            requests: AtomicU64::new(0),
            responses: Default::default(),
            auth_failures: AtomicU64::new(0),
            cdp_connections: AtomicU64::new(0),
            viewer_connections: AtomicU64::new(0),
        }
    }
}

/// Counts one open connection until dropped.
pub(crate) struct Gauge {
    state: ApiState,
    pick: fn(&Metrics) -> &AtomicU64,
}

impl Gauge {
    pub fn new(state: &ApiState, pick: fn(&Metrics) -> &AtomicU64) -> Self {
        pick(state.metrics()).fetch_add(1, Relaxed);
        Self {
            state: state.clone(),
            pick,
        }
    }
}

impl Drop for Gauge {
    fn drop(&mut self) {
        (self.pick)(self.state.metrics()).fetch_sub(1, Relaxed);
    }
}

pub(crate) async fn count(State(state): State<ApiState>, req: Request, next: Next) -> Response {
    let metrics = state.metrics();
    metrics.requests.fetch_add(1, Relaxed);
    let response = next.run(req).await;
    let class = usize::from(response.status().as_u16() / 100);
    if let Some(counter) = class.checked_sub(1).and_then(|i| metrics.responses.get(i)) {
        counter.fetch_add(1, Relaxed);
    }
    response
}

pub(crate) async fn health() -> impl IntoResponse {
    Json(json!({
        "status": "ok",
        "service": "sonde",
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

/// Prometheus text; JSON with `?format=json` or `Accept: application/json`.
pub(crate) async fn metrics(
    State(state): State<ApiState>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Response {
    let pool = state.runtime().browser().stats().await;
    let m = state.metrics();
    let load = |a: &AtomicU64| a.load(Relaxed);
    let as_json = query.is_some_and(|q| q.split('&').any(|p| p == "format=json"))
        || headers
            .get(header::ACCEPT)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.contains("application/json"));
    if as_json {
        return Json(json!({
            "uptime_seconds": m.started.elapsed().as_secs(),
            "requests_total": load(&m.requests),
            "responses": {
                "1xx": load(&m.responses[0]),
                "2xx": load(&m.responses[1]),
                "3xx": load(&m.responses[2]),
                "4xx": load(&m.responses[3]),
                "5xx": load(&m.responses[4]),
            },
            "auth_failures_total": load(&m.auth_failures),
            "cdp_connections": load(&m.cdp_connections),
            "viewer_connections": load(&m.viewer_connections),
            "sessions": { "active": pool.active, "warm": pool.warm, "max": pool.max },
        }))
        .into_response();
    }
    let mut out = String::new();
    let mut add = |name: &str, kind: &str, rows: &[(&str, u64)]| {
        out.push_str(&format!("# TYPE sonde_{name} {kind}\n"));
        for (labels, value) in rows {
            out.push_str(&format!("sonde_{name}{labels} {value}\n"));
        }
    };
    add(
        "uptime_seconds",
        "gauge",
        &[("", m.started.elapsed().as_secs())],
    );
    add("http_requests_total", "counter", &[("", load(&m.requests))]);
    add(
        "http_responses_total",
        "counter",
        &[
            ("{class=\"1xx\"}", load(&m.responses[0])),
            ("{class=\"2xx\"}", load(&m.responses[1])),
            ("{class=\"3xx\"}", load(&m.responses[2])),
            ("{class=\"4xx\"}", load(&m.responses[3])),
            ("{class=\"5xx\"}", load(&m.responses[4])),
        ],
    );
    add(
        "auth_failures_total",
        "counter",
        &[("", load(&m.auth_failures))],
    );
    add(
        "cdp_connections",
        "gauge",
        &[("", load(&m.cdp_connections))],
    );
    add(
        "viewer_connections",
        "gauge",
        &[("", load(&m.viewer_connections))],
    );
    add("sessions_active", "gauge", &[("", pool.active as u64)]);
    add("sessions_warm", "gauge", &[("", pool.warm as u64)]);
    add("sessions_max", "gauge", &[("", pool.max as u64)]);
    ([(header::CONTENT_TYPE, "text/plain; version=0.0.4")], out).into_response()
}
