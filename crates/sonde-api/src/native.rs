//! `/api/*`: `sonde-proto`'s own types as JSON, without a vendor's shape in between.
//! `sonde --remote` speaks this.

use crate::{ApiResult, ApiState, error::ApiJson, tavily::add_raw_content};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, RawQuery, State},
    routing::{delete, get, post},
};
use base64::{Engine as _, prelude::BASE64_STANDARD};
use serde::Deserialize;
use serde_json::{Value, json};
use sonde_proto::{
    CrawlChanges, CrawlJob, CrawlPage, CrawlRequest, CreateSessionRequest, ExtractFormat,
    MapRequest, MapResponse, PageActionRequest, PageSnapshot, ScrapeRequest, ScrapeResponse,
    SearchRequest, SearchResponse, SessionInfo, SondeError, SondeResult, TakeoverRequest,
    TakeoverTicket,
};
use tokio::time::Instant;

const PAGE_LIMIT: usize = 50;
/// Room for a file of 64 MB as base64.
const MAX_FILE_BYTES: usize = 90 << 20;
/// These carry no content.
const CHANGES_LIMIT: usize = 1000;

pub(crate) fn routes() -> Router<ApiState> {
    Router::new()
        .route("/api/search", post(search))
        .route("/api/email", post(email))
        .route("/api/scrape", post(scrape))
        .route("/api/map", post(map))
        .route("/api/crawl", post(start))
        .route("/api/crawl/{id}", get(job).delete(cancel))
        .route("/api/crawl/{id}/pages", get(pages))
        .route("/api/crawl/{id}/changes", get(changes))
        .route("/api/sessions", get(list).post(create))
        .route("/api/sessions/{id}", delete(close))
        .route("/api/sessions/{id}/act", post(act))
        .route(
            "/api/sessions/{id}/files",
            post(put_file).layer(DefaultBodyLimit::max(MAX_FILE_BYTES)),
        )
        .route("/api/takeover", post(takeover))
}

async fn search(
    State(s): State<ApiState>,
    ApiJson(req): ApiJson<SearchRequest>,
) -> ApiResult<Json<SearchResponse>> {
    let started = Instant::now();
    let mut found = s.runtime().search().search(&req).await?;
    if req.include_raw_content {
        add_raw_content(&s, &mut found.results, ExtractFormat::Markdown, started).await;
        found.response_time_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    }
    Ok(Json(found))
}

#[derive(Deserialize)]
struct EmailQuestion {
    question: String,
}

async fn email(
    State(s): State<ApiState>,
    ApiJson(req): ApiJson<EmailQuestion>,
) -> ApiResult<Json<SearchResponse>> {
    let rt = s.runtime();
    Ok(Json(
        sonde_sources::email(&req.question, &*rt.fetcher(), &*rt.egress()).await?,
    ))
}

async fn scrape(
    State(s): State<ApiState>,
    ApiJson(req): ApiJson<ScrapeRequest>,
) -> ApiResult<Json<ScrapeResponse>> {
    Ok(Json(s.runtime().crawler().scrape(req).await?))
}

async fn map(
    State(s): State<ApiState>,
    ApiJson(req): ApiJson<MapRequest>,
) -> ApiResult<Json<MapResponse>> {
    Ok(Json(s.runtime().crawler().map(req).await?))
}

async fn start(
    State(s): State<ApiState>,
    ApiJson(req): ApiJson<CrawlRequest>,
) -> ApiResult<Json<CrawlJob>> {
    Ok(Json(s.runtime().crawler().start(req).await?))
}

async fn job(State(s): State<ApiState>, Path(id): Path<String>) -> ApiResult<Json<CrawlJob>> {
    Ok(Json(s.runtime().crawler().job(&id).await?))
}

async fn cancel(State(s): State<ApiState>, Path(id): Path<String>) -> ApiResult<Json<CrawlJob>> {
    Ok(Json(s.runtime().crawler().cancel(&id).await?))
}

/// `?cursor=` continues where the last page ended, `?limit=` is at most `max`.
fn position(query: Option<String>, max: usize) -> SondeResult<(Option<String>, usize)> {
    let (mut cursor, mut limit) = (None, max);
    for (key, value) in url::form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
        match &*key {
            "cursor" => cursor = Some(value.into_owned()),
            "limit" => {
                limit = value
                    .parse()
                    .map_err(|_| SondeError::invalid("limit must be a whole number"))?;
            }
            _ => {}
        }
    }
    Ok((cursor, limit.clamp(1, max)))
}

async fn pages(
    State(s): State<ApiState>,
    Path(id): Path<String>,
    RawQuery(query): RawQuery,
) -> ApiResult<Json<CrawlPage>> {
    let (cursor, limit) = position(query, PAGE_LIMIT)?;
    let crawler = s.runtime().crawler();
    Ok(Json(crawler.pages(&id, cursor.as_deref(), limit).await?))
}

/// What a crawl with `incremental` found out.
async fn changes(
    State(s): State<ApiState>,
    Path(id): Path<String>,
    RawQuery(query): RawQuery,
) -> ApiResult<Json<CrawlChanges>> {
    let (cursor, limit) = position(query, CHANGES_LIMIT)?;
    let crawler = s.runtime().crawler();
    Ok(Json(crawler.changes(&id, cursor.as_deref(), limit).await?))
}

async fn list(State(s): State<ApiState>) -> ApiResult<Json<Vec<SessionInfo>>> {
    Ok(Json(s.runtime().browser().list().await?))
}

async fn create(
    State(s): State<ApiState>,
    ApiJson(req): ApiJson<CreateSessionRequest>,
) -> ApiResult<Json<SessionInfo>> {
    Ok(Json(s.runtime().browser().create(req).await?))
}

async fn close(State(s): State<ApiState>, Path(id): Path<String>) -> ApiResult<Json<SessionInfo>> {
    Ok(Json(s.runtime().browser().close(&id).await?))
}

async fn act(
    State(s): State<ApiState>,
    Path(id): Path<String>,
    ApiJson(req): ApiJson<PageActionRequest>,
) -> ApiResult<Json<PageSnapshot>> {
    Ok(Json(s.runtime().browser().act(&id, req).await?))
}

#[derive(Deserialize)]
struct SessionFile {
    name: String,
    content_base64: String,
}

/// Stores a file for the `upload` action.
async fn put_file(
    State(s): State<ApiState>,
    Path(id): Path<String>,
    ApiJson(file): ApiJson<SessionFile>,
) -> ApiResult<Json<Value>> {
    let content = BASE64_STANDARD
        .decode(file.content_base64)
        .map_err(|_| SondeError::invalid("content_base64 is not valid base64"))?;
    let stored = json!({ "name": file.name, "bytes": content.len() });
    let browser = s.runtime().browser();
    browser.put_file(&id, &file.name, content.into()).await?;
    Ok(Json(stored))
}

async fn takeover(
    State(s): State<ApiState>,
    ApiJson(req): ApiJson<TakeoverRequest>,
) -> ApiResult<Json<TakeoverTicket>> {
    Ok(Json(s.runtime().takeover().request(req).await?))
}
