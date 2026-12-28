//! Tavily-compatible search.

use crate::{ApiError, ApiResult, ApiState, error::ApiJson};
use axum::{Json, extract::State};
use chrono::{NaiveDate, TimeDelta, Utc};
use futures_util::{StreamExt, stream};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sonde_proto::{
    ExtractFormat, ScrapeRequest, SearchDepth, SearchHit, SearchRequest, SearchResponse,
    SearchTopic, SondeError, SondeResult, TimeRange, Url, new_id,
};
use std::time::Duration;
use tokio::time::{Instant, timeout_at};

const RAW_CONTENT_CONCURRENCY: usize = 4;
const RAW_CONTENT_TIMEOUT_MS: u64 = 20_000;
/// For the search and all its pages. Tavily's SDKs give up after 60 seconds.
const RAW_CONTENT_BUDGET: Duration = Duration::from_secs(45);
const NO_ANSWER: &str =
    "No answer was generated: Sonde has no language model. Write one from `results`.";
const NO_FINANCE: &str = "There is no finance index: `topic: finance` searches the general web.";

/// A Tavily request body. Options that only add something to the response
/// (`include_images`, `include_favicon`, …) are accepted and ignored.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TavilySearchRequest {
    pub query: String,
    pub max_results: Option<usize>,
    /// `basic`, `advanced`, `fast` or `ultra-fast`.
    pub search_depth: Option<String>,
    pub topic: Option<SearchTopic>,
    /// `day`, `week`, `month`, `year` or their first letters.
    pub time_range: Option<String>,
    /// Look back this many days.
    pub days: Option<u32>,
    /// `YYYY-MM-DD`, inclusive. As with Tavily, results without a known date stay.
    pub start_date: Option<String>,
    /// `YYYY-MM-DD`, inclusive.
    pub end_date: Option<String>,
    /// Not supported: nobody knows how old a search engine's copy of a page is.
    pub max_age_hours: Option<i64>,
    /// `true`, `basic` or `advanced`. Answered with a warning.
    pub include_answer: Option<Value>,
    pub include_domains: Option<Vec<String>>,
    pub exclude_domains: Option<Vec<String>>,
    pub include_raw_content: Option<RawContent>,
    /// Sonde extension, for topics other than general, news and finance.
    pub location: Option<String>,
    /// Sonde extension.
    pub engines: Option<Vec<String>>,
}

/// Tavily takes `true`, `false`, `"markdown"` or `"text"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RawContent {
    Flag(bool),
    Format(String),
}

impl RawContent {
    fn format(&self) -> Option<ExtractFormat> {
        match self {
            Self::Flag(false) => None,
            Self::Format(f) if f == "text" => Some(ExtractFormat::Text),
            _ => Some(ExtractFormat::Markdown),
        }
    }
}

/// Days a result may have been published on, both ends included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Window {
    start: Option<NaiveDate>,
    end: Option<NaiveDate>,
}

impl Window {
    fn allows(&self, date: Option<&str>, today: NaiveDate) -> bool {
        date.and_then(|d| published(d, today)).is_none_or(|day| {
            self.start.is_none_or(|start| day >= start) && self.end.is_none_or(|end| day <= end)
        })
    }
}

/// The day of an ISO 8601 date, or of an engine's `3 days ago`.
fn published(raw: &str, today: NaiveDate) -> Option<NaiveDate> {
    if let Some(day) = raw.get(..10).and_then(|d| d.parse().ok()) {
        return Some(day);
    }
    let mut words = raw.split_whitespace();
    let (count, unit) = (words.next()?.parse::<i64>().ok()?, words.next()?);
    if words.next() != Some("ago") {
        return None;
    }
    let hours = match unit.trim_end_matches('s') {
        "minute" => 0,
        "hour" => 1,
        "day" => 24,
        "week" => 7 * 24,
        "month" => 30 * 24,
        "year" => 365 * 24,
        _ => return None,
    };
    let ago = TimeDelta::try_hours(count.checked_mul(hours)?)?;
    today.checked_sub_signed(ago)
}

fn parse_day(name: &str, value: Option<&str>) -> SondeResult<Option<NaiveDate>> {
    let day = value.map(|v| NaiveDate::parse_from_str(v, "%Y-%m-%d"));
    day.transpose().map_err(|_| {
        SondeError::invalid(format!("`{name}` is not a date"))
            .with_fix("Use YYYY-MM-DD, for example 2026-01-31.")
    })
}

impl TavilySearchRequest {
    fn window(&self, today: NaiveDate) -> SondeResult<Option<Window>> {
        let since = self.days.and_then(|days| {
            today.checked_sub_signed(TimeDelta::try_days(i64::from(days.max(1)))?)
        });
        let start = parse_day("start_date", self.start_date.as_deref())?.max(since);
        let end = parse_day("end_date", self.end_date.as_deref())?;
        // The caller's today can be tomorrow here.
        let latest = end.or(today.succ_opt());
        if start
            .zip(latest)
            .is_some_and(|(start, latest)| start > latest)
        {
            return Err(SondeError::invalid("the date range is empty")
                .with_fix("Use a start_date in the past and not after end_date."));
        }
        Ok((start.is_some() || end.is_some()).then_some(Window { start, end }))
    }

    /// Tavily's own cap for its topics.
    fn most(&self) -> usize {
        self.topic.unwrap_or_default().max_results()
    }

    fn wanted(&self) -> usize {
        self.max_results
            .map_or(SearchRequest::new("").max_results, |n| n.min(self.most()))
    }

    /// Engines only know whole ranges, so a search for other dates asks for the next
    /// larger one and for more results; the response is then cut to the exact dates.
    pub fn to_search_request(&self, today: NaiveDate) -> SondeResult<SearchRequest> {
        if self.max_age_hours.is_some() {
            return Err(SondeError::invalid("`max_age_hours` is not supported").with_fix(
                "Use time_range for recent results. include_raw_content always loads pages live.",
            ));
        }
        let mut out = SearchRequest::new(self.query.clone());
        out.max_results = self.wanted();
        if self.search_depth.as_deref() == Some("advanced") {
            out.search_depth = SearchDepth::Advanced;
        }
        out.topic = self.topic.unwrap_or_default();
        out.location.clone_from(&self.location);
        let window = self.window(today)?;
        out.time_range = match self.time_range.as_deref() {
            Some("day" | "d") => Some(TimeRange::Day),
            Some("week" | "w") => Some(TimeRange::Week),
            Some("month" | "m") => Some(TimeRange::Month),
            Some("year" | "y") => Some(TimeRange::Year),
            Some(_) => {
                return Err(SondeError::invalid("unknown `time_range`")
                    .with_fix("Use day, week, month or year."));
            }
            None => window.and_then(|w| w.start).and_then(|start| {
                // Ranges count back from this moment, but `start_date` from midnight.
                let midnight = i64::from(self.start_date.is_some());
                match (today - start).num_days() + midnight {
                    ..=1 => Some(TimeRange::Day),
                    2..=7 => Some(TimeRange::Week),
                    8..=31 => Some(TimeRange::Month),
                    32..=366 => Some(TimeRange::Year),
                    _ => None,
                }
            }),
        };
        if window.is_some() {
            out.max_results = self.most();
        }
        out.include_domains = self.include_domains.clone().unwrap_or_default();
        out.exclude_domains = self.exclude_domains.clone().unwrap_or_default();
        out.include_raw_content = self
            .include_raw_content
            .as_ref()
            .is_some_and(|r| r.format().is_some());
        out.engines = self.engines.clone().unwrap_or_default();
        Ok(out)
    }
}

/// A [`SearchHit`] plus Tavily's `content`.
#[derive(Debug, Serialize)]
pub struct TavilyResult {
    #[serde(flatten)]
    pub hit: SearchHit,
    pub content: String,
}

/// A superset of [`SearchResponse`] and Tavily's response.
#[derive(Debug, Serialize)]
pub struct TavilySearchResponse {
    pub query: String,
    pub results: Vec<TavilyResult>,
    pub engines_used: Vec<String>,
    pub engines_failed: Vec<sonde_proto::EngineFailure>,
    pub response_time_ms: u64,
    /// Seconds, as Tavily reports it.
    pub response_time: f64,
    pub answer: Option<String>,
    pub follow_up_questions: Option<Vec<String>>,
    pub images: Vec<String>,
    pub request_id: String,
    /// Sonde extension: what was asked for and could not be done.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<&'static str>,
}

impl From<SearchResponse> for TavilySearchResponse {
    fn from(r: SearchResponse) -> Self {
        Self {
            query: r.query,
            results: r
                .results
                .into_iter()
                .map(|hit| TavilyResult {
                    content: hit.snippet.clone(),
                    hit,
                })
                .collect(),
            engines_used: r.engines_used,
            engines_failed: r.engines_failed,
            response_time_ms: r.response_time_ms,
            response_time: r.response_time_ms as f64 / 1000.0,
            answer: None,
            follow_up_questions: None,
            images: Vec::new(),
            request_id: new_id("search"),
            warnings: Vec::new(),
        }
    }
}

pub(crate) async fn search(
    State(state): State<ApiState>,
    ApiJson(body): ApiJson<TavilySearchRequest>,
) -> ApiResult<Json<TavilySearchResponse>> {
    respond(&state, &body)
        .await
        .map(Json)
        .map_err(|e| ApiError::from(e).tavily())
}

async fn respond(
    state: &ApiState,
    body: &TavilySearchRequest,
) -> SondeResult<TavilySearchResponse> {
    let started = Instant::now();
    let today = Utc::now().date_naive();
    let window = body.window(today)?;
    let request = body.to_search_request(today)?;
    let mut response = state.runtime().search().search(&request).await?;
    if let Some(window) = window {
        response
            .results
            .retain(|hit| window.allows(hit.published_date.as_deref(), today));
    }
    response.results.truncate(body.wanted());
    if let Some(format) = body
        .include_raw_content
        .as_ref()
        .and_then(RawContent::format)
    {
        add_raw_content(state, &mut response.results, format, started).await;
    }
    response.response_time_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let mut out = TavilySearchResponse::from(response);
    let wants_answer = |v: &Value| !matches!(v, Value::Null | Value::Bool(false));
    if body.include_answer.as_ref().is_some_and(wants_answer) {
        out.warnings.push(NO_ANSWER);
    }
    if body.topic == Some(SearchTopic::Finance) {
        out.warnings.push(NO_FINANCE);
    }
    Ok(out)
}

/// The engine leaves `raw_content` empty. Pages that fail, answer with an error or a bot
/// wall, or are not done [`RAW_CONTENT_BUDGET`] after `started` stay empty.
pub(crate) async fn add_raw_content(
    state: &ApiState,
    hits: &mut [SearchHit],
    format: ExtractFormat,
    started: Instant,
) {
    let deadline = started + RAW_CONTENT_BUDGET;
    let crawler = state.runtime().crawler();
    let jobs: Vec<(usize, Url)> = hits
        .iter()
        .enumerate()
        .filter_map(|(i, h)| Some((i, Url::parse(&h.url).ok()?)))
        .collect();
    let mut pages = stream::iter(jobs)
        .map(|(i, url)| {
            let crawler = crawler.clone();
            async move {
                let mut request = ScrapeRequest::new(url);
                request.options.extract.formats = vec![format];
                request.options.timeout_ms = RAW_CONTENT_TIMEOUT_MS;
                let page = crawler.scrape(request).await.ok();
                let page = page
                    .filter(|r| (200..300).contains(&r.status) && !r.challenge.is_blocked())?
                    .page;
                let text = if format == ExtractFormat::Text {
                    page.text
                } else {
                    page.markdown
                };
                Some((i, text?))
            }
        })
        .buffer_unordered(RAW_CONTENT_CONCURRENCY);
    while let Ok(Some(page)) = timeout_at(deadline, pages.next()).await {
        if let Some((i, text)) = page
            && let Some(hit) = hits.get_mut(i)
        {
            hit.raw_content = Some(text);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn day(s: &str) -> NaiveDate {
        s.parse().expect("date")
    }

    #[test]
    fn publication_dates() {
        let today = day("2026-12-28");
        for (raw, want) in [
            ("2026-12-01", Some("2026-12-01")),
            ("2026-12-01T10:00:00Z", Some("2026-12-01")),
            ("3 days ago", Some("2026-12-25")),
            ("1 day ago", Some("2026-12-27")),
            ("5 hours ago", Some("2026-12-28")),
            ("2 weeks ago", Some("2026-12-14")),
            ("2 months ago", Some("2026-10-29")),
            ("yesterday-ish", None),
            ("99999999999999999999 days ago", None),
            ("9999999999 days ago", None),
            ("für immer", None),
        ] {
            assert_eq!(published(raw, today), want.map(day), "{raw}");
        }
    }

    #[test]
    fn windows() {
        let today = day("2026-12-28");
        let read =
            |body: Value| -> TavilySearchRequest { serde_json::from_value(body).expect("request") };
        for (body, range, inside, outside) in [
            (
                json!({ "days": 2 }),
                Some(TimeRange::Week),
                "2026-12-26",
                "2026-12-25",
            ),
            (
                json!({ "days": 1 }),
                Some(TimeRange::Day),
                "2026-12-27",
                "2026-12-26",
            ),
            (
                json!({ "days": 30 }),
                Some(TimeRange::Month),
                "2026-11-28",
                "2026-11-27",
            ),
            (json!({ "days": 1000 }), None, "2024-12-28", "2020-01-01"),
            (
                json!({ "start_date": "2026-12-01" }),
                Some(TimeRange::Month),
                "2026-12-01",
                "2026-11-30",
            ),
            (
                json!({ "start_date": "2020-01-01" }),
                None,
                "2020-01-01",
                "2019-12-31",
            ),
            (
                json!({ "end_date": "2026-06-30" }),
                None,
                "2026-06-30",
                "2026-07-01",
            ),
            (
                json!({ "time_range": "year", "start_date": "2026-12-27" }),
                Some(TimeRange::Year),
                "2026-12-27",
                "2026-12-26",
            ),
        ] {
            let mut body = body;
            body["query"] = "q".into();
            let request = read(body.clone());
            let out = request.to_search_request(today).expect("translate");
            assert_eq!(out.time_range, range, "{body}");
            assert_eq!(out.max_results, 20, "spares for what the dates remove");
            let window = request.window(today).expect("valid").expect("window");
            assert!(window.allows(Some(inside), today), "{body}");
            assert!(!window.allows(Some(outside), today), "{body}");
            assert!(
                window.allows(None, today),
                "undated results stay, as in Tavily"
            );
        }
        for bad in [
            json!({ "start_date": "01.02.2026" }),
            json!({ "end_date": "soon" }),
            json!({ "start_date": "2026-12-02", "end_date": "2026-12-01" }),
            json!({ "start_date": "2027-01-01" }),
            json!({ "time_range": "decade" }),
            json!({ "max_age_hours": 24 }),
            json!({ "max_age_hours": -1 }),
        ] {
            assert!(read(bad.clone()).to_search_request(today).is_err(), "{bad}");
        }
    }
}
