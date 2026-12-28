//! `--remote` and `SONDE_URL`: the data commands over a daemon's `/api/*` routes.

use crate::{
    Operation, RemoteRunner, Reply,
    ops::{add_changes, cursor_of, trim},
};
use base64::{Engine as _, prelude::BASE64_STANDARD};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sonde_egress::DefaultEgressGuard;
use sonde_fetch::WreqFetcher;
use sonde_proto::{
    BrowserProfile, CrawlJob, CrawlJobStatus, CrawlPage, EgressTrust, ErrorCode, FetchRequest,
    Fetcher, HttpMethod, ProxyConfig, SondeError, SondeResult, Url, async_trait,
};
use std::{sync::Arc, time::Duration};

const POLL: Duration = Duration::from_millis(500);
/// On top of the time the daemon itself may take.
const GRACE_MS: u64 = 15_000;
const DEFAULT_MS: u64 = 60_000;
/// Room for one very long document as JSON.
const MAX_BYTES: usize = 256 << 20;

pub struct RestClient;

struct Call<'a> {
    fetcher: WreqFetcher,
    base: &'a Url,
    token: Option<&'a str>,
}

/// `ProxyConfig` serializes without its credentials; the daemon needs them.
fn put_proxy(body: &mut Value, proxy: Option<&ProxyConfig>) {
    if let Some(p) = proxy {
        body["proxy"] = p.expose_url().into();
    }
}

fn body_of(value: &impl Serialize) -> SondeResult<Value> {
    Ok(serde_json::to_value(value)?)
}

impl Call<'_> {
    async fn send<T: DeserializeOwned>(
        &self,
        method: HttpMethod,
        path: &[&str],
        query: &[(&str, &str)],
        body: Option<Value>,
        timeout_ms: u64,
    ) -> SondeResult<T> {
        let mut url = self.base.clone();
        url.set_query(None);
        url.path_segments_mut()
            .map_err(|()| SondeError::invalid("the daemon URL cannot have a path"))?
            .pop_if_empty()
            .push("api")
            .extend(path);
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }
        let mut req = FetchRequest::new(url);
        req.method = method;
        req.profile = BrowserProfile::Raw;
        // The operator named this address, and the token must not follow a redirect.
        req.trust = EgressTrust::Operator;
        req.max_redirects = 0;
        req.max_bytes = MAX_BYTES;
        req.timeout_ms = timeout_ms.saturating_add(GRACE_MS);
        if let Some(token) = self.token {
            req.headers.push("authorization", format!("Bearer {token}"));
        }
        if let Some(body) = body {
            req.headers.push("content-type", "application/json");
            req.body = Some(body.to_string().into());
        }
        let got = self.fetcher.fetch(req).await.map_err(|e| match e.code {
            ErrorCode::ConnectFailed => {
                e.with_fix("Start the daemon with `sonde serve`, or correct SONDE_URL.")
            }
            _ => e,
        })?;
        if got.truncated {
            return Err(SondeError::new(
                ErrorCode::UpstreamFailed,
                "the daemon's answer is too large",
            )
            .with_fix("Ask for fewer results at once."));
        }
        if (200..300).contains(&got.status) {
            return serde_json::from_slice(&got.body).map_err(|_| not_sonde(got.status));
        }
        #[derive(Deserialize)]
        struct Envelope {
            error: SondeError,
        }
        Err(serde_json::from_slice::<Envelope>(&got.body)
            .map_or_else(|_| not_sonde(got.status), |e| e.error))
    }

    async fn get<T: DeserializeOwned>(
        &self,
        path: &[&str],
        query: &[(&str, &str)],
    ) -> SondeResult<T> {
        self.send(HttpMethod::Get, path, query, None, DEFAULT_MS)
            .await
    }

    async fn post<T: DeserializeOwned>(
        &self,
        path: &[&str],
        body: Value,
        ms: u64,
    ) -> SondeResult<T> {
        self.send(HttpMethod::Post, path, &[], Some(body), ms).await
    }
}

fn not_sonde(status: u16) -> SondeError {
    SondeError::new(
        ErrorCode::UpstreamFailed,
        format!("the daemon answered HTTP {status} in an unexpected form"),
    )
    .with_fix("Check that SONDE_URL points at a sonde daemon of this version.")
}

#[async_trait]
impl RemoteRunner for RestClient {
    async fn run(&self, base: &Url, token: Option<&str>, op: Operation) -> SondeResult<Reply> {
        let call = Call {
            // No default proxy: it is for the web, not for the way to the daemon.
            fetcher: WreqFetcher::new(Arc::new(DefaultEgressGuard::default()), None)?,
            base,
            token,
        };
        Ok(match op {
            Operation::Search(req) => {
                Reply::Search(call.post(&["search"], body_of(&req)?, DEFAULT_MS).await?)
            }
            Operation::Scrape(req) => {
                let mut body = body_of(&req)?;
                put_proxy(&mut body, req.options.proxy.as_ref());
                let page = call.post(&["scrape"], body, req.options.timeout_ms);
                Reply::Scrape(Box::new(page.await?))
            }
            Operation::Email(question) => Reply::Search(
                call.post(&["email"], json!({ "question": question }), DEFAULT_MS)
                    .await?,
            ),
            Operation::Map(req) => {
                Reply::Map(call.post(&["map"], body_of(&req)?, req.timeout_ms).await?)
            }
            Operation::Crawl {
                request,
                wait,
                brief,
            } => {
                let mut body = body_of(&request)?;
                put_proxy(&mut body["scrape"], request.scrape.proxy.as_ref());
                let mut job: CrawlJob = call.post(&["crawl"], body, DEFAULT_MS).await?;
                let mut items = Vec::new();
                let mut changes = None;
                if wait {
                    while !job.status.is_terminal() {
                        tokio::time::sleep(POLL).await;
                        job = call.get(&["crawl", &job.id], &[]).await?;
                    }
                    let mut cursor = None::<String>;
                    loop {
                        let query: Vec<_> = cursor.iter().map(|c| ("cursor", &**c)).collect();
                        let page: CrawlPage =
                            call.get(&["crawl", &job.id, "pages"], &query).await?;
                        let done = page.items.is_empty() || page.next_cursor.is_none();
                        items.extend(page.items.into_iter().map(|i| trim(i, brief)));
                        if done {
                            break;
                        }
                        cursor = page.next_cursor;
                    }
                    if request.incremental && job.status == CrawlJobStatus::Completed {
                        loop {
                            let next = cursor_of(changes.as_ref());
                            let query: Vec<_> = next.iter().map(|c| ("cursor", &**c)).collect();
                            let more = call.get(&["crawl", &job.id, "changes"], &query).await?;
                            if !add_changes(&mut changes, more) {
                                break;
                            }
                        }
                    }
                }
                Reply::Crawl {
                    job,
                    items,
                    changes,
                }
            }
            Operation::SessionCreate(req) => {
                let mut body = body_of(&req)?;
                put_proxy(&mut body, req.proxy.as_ref());
                Reply::Session(call.post(&["sessions"], body, DEFAULT_MS).await?)
            }
            Operation::SessionList => Reply::Sessions(call.get(&["sessions"], &[]).await?),
            Operation::SessionAct { id, request, files } => {
                for (name, content) in files {
                    let content = BASE64_STANDARD.encode(content);
                    let body = json!({ "name": name, "content_base64": content });
                    let path = ["sessions", &id, "files"];
                    let _: Value = call.post(&path, body, DEFAULT_MS).await?;
                }
                let path = ["sessions", &id, "act"];
                Reply::Snapshot(call.post(&path, body_of(&request)?, DEFAULT_MS).await?)
            }
            Operation::SessionHandoff(req) => {
                Reply::Handoff(call.post(&["takeover"], body_of(&req)?, DEFAULT_MS).await?)
            }
            Operation::SessionClose { id } => {
                let path = ["sessions", &id];
                let closed = call.send(HttpMethod::Delete, &path, &[], None, DEFAULT_MS);
                Reply::Session(closed.await?)
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sonde_proto::CreateSessionRequest;

    #[test]
    fn proxy_credentials_reach_the_daemon() {
        let req = CreateSessionRequest {
            proxy: Some("http://user:p%40ss@proxy.example:8080".parse().unwrap()),
            ..CreateSessionRequest::default()
        };
        let mut body = body_of(&req).unwrap();
        assert!(!body.to_string().contains("user:"), "redacted by default");
        put_proxy(&mut body, req.proxy.as_ref());
        let back: CreateSessionRequest = serde_json::from_value(body).unwrap();
        assert_eq!(back.proxy, req.proxy);
    }
}
