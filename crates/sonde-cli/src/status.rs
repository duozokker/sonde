//! `sonde status`: one `GET /healthz`. No token is sent, so a mistyped URL leaks nothing.

use serde::Serialize;
use serde_json::Value;
use sonde_egress::DefaultEgressGuard;
use sonde_fetch::WreqFetcher;
use sonde_proto::{
    BrowserProfile, EgressTrust, ErrorCode, FetchRequest, Fetcher, SondeResult, Url,
};
use std::sync::Arc;

const TIMEOUT_MS: u64 = 5_000;
const MAX_RESPONSE: usize = 64 * 1024;

#[derive(Debug, Serialize)]
pub struct Health {
    pub url: String,
    pub up: bool,
    pub status: u16,
    pub latency_ms: u64,
    /// The body when it is JSON.
    pub health: Option<Value>,
}

pub(crate) async fn probe(base: &Url) -> SondeResult<Health> {
    let mut url = base.clone();
    url.set_path(&format!("{}/healthz", base.path().trim_end_matches('/')));
    url.set_query(None);
    let mut req = FetchRequest::new(url);
    req.profile = BrowserProfile::Raw;
    // The operator named this address.
    req.trust = EgressTrust::Operator;
    req.max_redirects = 0;
    req.max_bytes = MAX_RESPONSE;
    req.timeout_ms = TIMEOUT_MS;
    let fetcher = WreqFetcher::new(Arc::new(DefaultEgressGuard::default()), None)?;
    let got = fetcher.fetch(req).await.map_err(|e| match e.code {
        ErrorCode::ConnectFailed => e.with_fix("Start it with `sonde serve`, or pass --url."),
        _ => e,
    })?;
    Ok(Health {
        url: base.as_str().trim_end_matches('/').to_owned(),
        up: got.status == 200,
        status: got.status,
        latency_ms: got.elapsed_ms,
        health: serde_json::from_slice(&got.body).ok(),
    })
}
