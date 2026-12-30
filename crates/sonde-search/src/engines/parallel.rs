use super::{Client, RawHit, api_request, json, query_with_sites, static_url};
use crate::canonical::DomainFilter;
use serde::Deserialize;
use sonde_proto::{
    DateTime, ErrorCode, Fetcher, HttpMethod, SearchEngine, SearchRequest, SearchResponse,
    SearchTopic, SondeError, SondeResult, Utc, async_trait,
};
use std::sync::Arc;

const NAME: &str = "parallel";
const MAX_QUERY_CHARS: usize = 400;
const MAX_QUERIES: usize = 3;

/// Parallel's hosted search, through the MCP endpoint that works without a key:
/// <https://docs.parallel.ai/integrations/mcp/programmatic-use.md>.
///
/// Every query goes to that company, under its terms and rate limits.
#[derive(Debug, Clone)]
pub struct ParallelEngine {
    client: Client,
}

impl ParallelEngine {
    pub fn new(fetcher: Arc<dyn Fetcher>) -> Self {
        Self {
            client: Client::new(NAME, fetcher),
        }
    }
}

/// What to look for, and three wordings of it that find more posts of a site than one.
fn posts(req: &SearchRequest, site: &str, now: DateTime<Utc>) -> (String, Vec<String>) {
    let query = &req.query;
    let days = req.published_after.map(|since| (now - since).num_days());
    let when = match days {
        Some(..=1) => "today".into(),
        Some(2..=7) => "this week".into(),
        Some(8..=31) => now.format("%B %Y").to_string(),
        _ => now.format("%Y").to_string(),
    };
    let window = days.map_or_else(String::new, |days| {
        format!(", published in the last {} days", days.max(1))
    });
    let objective = format!("Posts on {site} about {query}{window}. Only individual posts.");
    let year = now.format("%Y");
    let queries = ["".into(), format!(" {when}"), format!(" post {year}")];
    let queries = queries.map(|more| format!("{query}{more} site:{site}"));
    (objective, queries.into())
}

fn payload(req: &SearchRequest, now: DateTime<Utc>) -> SondeResult<String> {
    let filter = DomainFilter::new(&req.include_domains, &req.exclude_domains)?;
    let mut objective = req.query.clone();
    let mut queries: Vec<_> = filter
        .include()
        .iter()
        .take(MAX_QUERIES)
        .map(|domain| format!("{} site:{domain}", req.query))
        .collect();
    if queries.is_empty() {
        queries.push(query_with_sites(req, MAX_QUERY_CHARS)?);
    }
    if let (SearchTopic::Post, [site]) = (req.topic, filter.include()) {
        (objective, queries) = posts(req, site, now);
    }
    let call = serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {
            "name": "web_search",
            "arguments": { "objective": objective, "search_queries": queries },
        },
    });
    Ok(call.to_string())
}

#[derive(Deserialize)]
struct Message {
    result: Option<CallResult>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CallResult {
    #[serde(default)]
    content: Vec<Content>,
    #[serde(default)]
    is_error: bool,
}
#[derive(Deserialize)]
struct Content {
    text: Option<String>,
}
#[derive(Deserialize)]
struct Answer {
    results: Vec<Item>,
}
#[derive(Deserialize)]
struct Item {
    url: String,
    title: Option<String>,
    publish_date: Option<String>,
    #[serde(default)]
    excerpts: Vec<String>,
}

fn parse(body: &[u8]) -> SondeResult<Vec<RawHit>> {
    let refused = || SondeError::new(ErrorCode::UpstreamFailed, "parallel refused the search");
    // Either plain JSON or an event stream whose last message is the answer.
    let events = body.split(|b| *b == b'\n');
    let last = events
        .filter_map(|line| line.strip_prefix(b"data:"))
        .next_back();
    let message: Message = json(NAME, last.unwrap_or(body))?;
    let result = message.result.filter(|r| !r.is_error).ok_or_else(refused)?;
    let text = result.content.into_iter().find_map(|c| c.text);
    let answer: Answer = json(NAME, text.ok_or_else(refused)?.as_bytes())?;
    Ok(answer
        .results
        .into_iter()
        .map(|i| RawHit {
            title: i.title.unwrap_or_default(),
            url: i.url,
            snippet: i.excerpts.join(" … "),
            published: i.publish_date,
            ..RawHit::default()
        })
        .collect())
}

#[async_trait]
impl SearchEngine for ParallelEngine {
    fn name(&self) -> &str {
        NAME
    }
    async fn search(&self, req: &SearchRequest) -> SondeResult<SearchResponse> {
        let url = static_url("https://mcp.parallel.ai/mcp");
        let mut request = api_request(url, "application/json, text/event-stream");
        request.method = HttpMethod::Post;
        request.body = Some(payload(req, Utc::now())?.into());
        request.headers.push("Content-Type", "application/json");
        self.client.run(req, request, parse).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{MockFetcher, reply};
    use proptest::prelude::*;

    /// The answer's results are JSON inside JSON.
    fn stream(text: &str, is_error: bool) -> String {
        let message = serde_json::json!({
            "jsonrpc": "2.0", "id": 1,
            "result": { "content": [{ "type": "text", "text": text }], "isError": is_error },
        });
        format!("event: message\ndata: {message}\n\n")
    }

    #[tokio::test]
    async fn event_stream_and_request() {
        let text = r##"{"search_id":"s","results":[
            {"url":"https://tokio.rs/","title":"Tokio","publish_date":null,"excerpts":["a","b"]},
            {"url":"https://b.com/","title":null,"publish_date":"2026-12-16"}]}"##;
        let mock = MockFetcher::new().on("mcp.parallel.ai/mcp", reply(200, &stream(text, false)));
        let mut req = SearchRequest::new("rust tokio");
        req.include_domains = vec!["tokio.rs".into(), "b.com".into()];
        let engine = ParallelEngine::new(mock.shared());
        let r = engine.search(&req).await.unwrap();
        assert_eq!(r.results[0].snippet, "a … b");
        assert_eq!(r.results[1].title, "b.com");
        assert_eq!(r.results[1].published_date.as_deref(), Some("2026-12-16"));

        let sent = &mock.requests()[0];
        assert_eq!(sent.method, HttpMethod::Post);
        let body: serde_json::Value =
            serde_json::from_str(sent.body.as_ref().unwrap().expose()).unwrap();
        let arguments = &body["params"]["arguments"];
        assert_eq!(arguments["objective"], "rust tokio");
        assert_eq!(
            arguments["search_queries"],
            serde_json::json!(["rust tokio site:b.com", "rust tokio site:tokio.rs"])
        );
    }

    #[test]
    fn posts_of_a_site_are_asked_for_in_three_wordings() {
        let now = "2026-12-30T12:00:00Z".parse().unwrap();
        let mut req = SearchRequest::new("onboarding checklist");
        req.topic = SearchTopic::Post;
        req.include_domains = vec!["linkedin.com".into()];
        let sent = |req: &SearchRequest| -> serde_json::Value {
            let body: serde_json::Value =
                serde_json::from_str(&payload(req, now).unwrap()).unwrap();
            body["params"]["arguments"].clone()
        };
        assert_eq!(
            sent(&req)["search_queries"][1],
            "onboarding checklist 2026 site:linkedin.com"
        );
        req.published_after = Some("2026-11-30T12:00:00Z".parse().unwrap());
        let sent = sent(&req);
        assert_eq!(
            sent["objective"],
            "Posts on linkedin.com about onboarding checklist, published in the last 30 days. \
             Only individual posts."
        );
        assert_eq!(
            sent["search_queries"],
            serde_json::json!([
                "onboarding checklist site:linkedin.com",
                "onboarding checklist December 2026 site:linkedin.com",
                "onboarding checklist post 2026 site:linkedin.com"
            ])
        );
    }

    #[test]
    fn refusals_are_errors() {
        assert!(parse(stream("rate limited", true).as_bytes()).is_err());
        assert!(parse(br#"{"jsonrpc":"2.0","id":1,"error":{"code":1,"message":"x"}}"#).is_err());
    }

    proptest! {
        #[test]
        fn never_panics(text in ".{0,200}") {
            let _ = parse(text.as_bytes());
            let _ = parse(stream(&text, false).as_bytes());
        }
    }
}
