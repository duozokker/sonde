//! `/api/*`: `sonde-proto`'s own types as JSON, without a vendor's shape in between.
//! `sonde --remote` speaks this.

use crate::{ApiResult, ApiState, error::ApiJson, tavily::add_raw_content};
use axum::{
    Json, Router,
    extract::{Path, RawQuery, State},
    routing::{delete, get, post},
};
use sonde_proto::{
    CrawlJob, CrawlPage, CrawlRequest, CreateSessionRequest, ExtractFormat, MapRequest,
    MapResponse, PageActionRequest, PageSnapshot, ScrapeRequest, ScrapeResponse, SearchRequest,
    SearchResponse, SessionInfo, SondeError, TakeoverRequest, TakeoverTicket,
};
use tokio::time::Instant;

const PAGE_LIMIT: usize = 50;

pub(crate) fn routes() -> Router<ApiState> {
    Router::new()
        .route("/api/search", post(search))
        .route("/api/scrape", post(scrape))
        .route("/api/map", post(map))
        .route("/api/crawl", post(start))
        .route("/api/crawl/{id}", get(job).delete(cancel))
        .route("/api/crawl/{id}/pages", get(pages))
        .route("/api/sessions", get(list).post(create))
        .route("/api/sessions/{id}", delete(close))
        .route("/api/sessions/{id}/act", post(act))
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

/// `?cursor=` continues where the last page ended, `?limit=` is at most 50.
async fn pages(
    State(s): State<ApiState>,
    Path(id): Path<String>,
    RawQuery(query): RawQuery,
) -> ApiResult<Json<CrawlPage>> {
    let (mut cursor, mut limit) = (None, PAGE_LIMIT);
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
    let crawler = s.runtime().crawler();
    let page = crawler.pages(&id, cursor.as_deref(), limit.clamp(1, PAGE_LIMIT));
    Ok(Json(page.await?))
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

async fn takeover(
    State(s): State<ApiState>,
    ApiJson(req): ApiJson<TakeoverRequest>,
) -> ApiResult<Json<TakeoverTicket>> {
    Ok(Json(s.runtime().takeover().request(req).await?))
}
