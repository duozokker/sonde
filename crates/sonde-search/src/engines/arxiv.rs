use super::{Client, RawHit, api_request, static_url};
use crate::text;
use chrono::{DateTime, Duration, Utc};
use quick_xml::{
    Reader,
    escape::resolve_predefined_entity,
    events::{BytesRef, Event},
};
use sonde_proto::{
    ErrorCode, Fetcher, SearchEngine, SearchRequest, SearchResponse, SondeError, SondeResult,
    TimeRange, Url, async_trait,
};
use std::sync::Arc;

const NAME: &str = "arxiv";
const MAX_TERMS: usize = 12;

/// arXiv papers through the official Atom API. Snippets are abstracts.
#[derive(Debug, Clone)]
pub struct ArxivEngine {
    client: Client,
}

impl ArxivEngine {
    pub fn new(fetcher: Arc<dyn Fetcher>) -> Self {
        Self {
            client: Client::new(NAME, fetcher),
        }
    }
}

/// `None` when the query has no searchable word.
fn request_url(req: &SearchRequest, now: DateTime<Utc>) -> Option<Url> {
    let terms = text::terms(&req.query);
    if terms.is_empty() {
        return None;
    }
    let mut query = terms
        .iter()
        .take(MAX_TERMS)
        .map(|t| format!("all:{t}"))
        .collect::<Vec<_>>()
        .join(" AND ");
    if let Some(range) = req.time_range {
        let days = match range {
            TimeRange::Day => 1,
            TimeRange::Week => 7,
            TimeRange::Month => 31,
            TimeRange::Year => 366,
        };
        let stamp = |t: DateTime<Utc>| t.format("%Y%m%d%H%M").to_string();
        query.push_str(&format!(
            " AND submittedDate:[{} TO {}]",
            stamp(now - Duration::days(days)),
            stamp(now)
        ));
    }
    let mut url = static_url("https://export.arxiv.org/api/query");
    url.query_pairs_mut()
        .append_pair("search_query", &query)
        .append_pair("start", "0")
        .append_pair("max_results", &req.max_results.clamp(1, 50).to_string())
        .append_pair("sortBy", "relevance");
    Some(url)
}

/// `http://arxiv.org/abs/1706.03762v7` → the link to the latest version.
fn latest(id: &str) -> String {
    let id = id.trim().replacen("http://", "https://", 1);
    match id.rsplit_once('v') {
        Some((base, version))
            if !version.is_empty() && version.bytes().all(|b| b.is_ascii_digit()) =>
        {
            base.to_owned()
        }
        _ => id,
    }
}

fn resolve(entity: &BytesRef<'_>) -> Option<String> {
    if let Ok(Some(c)) = entity.resolve_char_ref() {
        return Some(c.to_string());
    }
    resolve_predefined_entity(&entity.decode().ok()?).map(str::to_owned)
}

fn parse(body: &[u8]) -> SondeResult<Vec<RawHit>> {
    let bad = || {
        SondeError::new(
            ErrorCode::UpstreamFailed,
            "arxiv answered with an unreadable feed",
        )
    };
    let mut reader = Reader::from_reader(body);
    let mut buf = Vec::new();
    let mut path: Vec<Vec<u8>> = Vec::new();
    let mut is_feed = false;
    let mut entry = RawHit::default();
    let mut hits = Vec::new();
    loop {
        buf.clear();
        let text = match reader.read_event_into(&mut buf).map_err(|_| bad())? {
            Event::Eof => break,
            Event::Start(tag) => {
                path.push(tag.name().as_ref().to_vec());
                is_feed |= path.len() == 1 && path[0] == b"feed";
                if path.len() == 2 && path[1] == b"entry" {
                    entry = RawHit::default();
                }
                continue;
            }
            Event::End(_) => {
                if path.len() == 2 && path[1] == b"entry" {
                    let hit = std::mem::take(&mut entry);
                    // Errors arrive as an entry of a successful response.
                    if hit.url.contains("/api/errors") {
                        return Err(SondeError::new(
                            ErrorCode::UpstreamFailed,
                            "arxiv rejected the search",
                        ));
                    }
                    hits.push(RawHit {
                        url: latest(&hit.url),
                        ..hit
                    });
                }
                path.pop();
                continue;
            }
            Event::Text(t) => t.decode().map_err(|_| bad())?.into_owned(),
            Event::CData(t) => t.decode().map_err(|_| bad())?.into_owned(),
            Event::GeneralRef(r) => resolve(&r).unwrap_or_default(),
            _ => continue,
        };
        if path.len() != 3 || path[1] != b"entry" {
            continue;
        }
        match path[2].as_slice() {
            b"id" => entry.url.push_str(&text),
            b"title" => entry.title.push_str(&text),
            b"summary" => entry.snippet.push_str(&text),
            b"published" => entry
                .published
                .get_or_insert_with(String::new)
                .push_str(&text),
            _ => {}
        }
    }
    // A feed cut off in the middle ends with open elements.
    if is_feed && path.is_empty() {
        Ok(hits)
    } else {
        Err(bad())
    }
}

#[async_trait]
impl SearchEngine for ArxivEngine {
    fn name(&self) -> &str {
        NAME
    }
    async fn search(&self, req: &SearchRequest) -> SondeResult<SearchResponse> {
        let Some(url) = request_url(req, Utc::now()) else {
            return Ok(SearchResponse {
                query: req.query.clone(),
                engines_used: vec![NAME.to_owned()],
                ..SearchResponse::default()
            });
        };
        self.client
            .run(req, api_request(url, "application/atom+xml"), parse)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{MockFetcher, reply};
    use proptest::prelude::*;

    const FEED: &str = include_str!("../../fixtures/arxiv.xml");

    #[tokio::test]
    async fn papers() {
        let mock = MockFetcher::new().on("export.arxiv.org", reply(200, FEED));
        let r = ArxivEngine::new(mock.shared())
            .search(&SearchRequest::new("the attention transformer"))
            .await
            .unwrap();
        assert_eq!(r.results.len(), 2);
        let first = &r.results[0];
        assert_eq!(first.url, "https://arxiv.org/abs/2209.15001");
        assert_eq!(first.title, "Dilated Neighborhood Attention Transformer");
        assert_eq!(
            first.published_date.as_deref(),
            Some("2022-09-29T17:57:08Z")
        );
        assert!(first.snippet.contains("vision & language <tasks> – fast"));
        assert!(!first.snippet.contains("open-source our project"));
        let url = mock.requests()[0].url.clone();
        assert_eq!(
            url.query_pairs().next().unwrap().1,
            "all:attention AND all:transformer"
        );
    }

    #[test]
    fn error_and_broken_feeds() {
        let error = br#"<feed xmlns="http://www.w3.org/2005/Atom"><entry>
            <id>http://arxiv.org/api/errors#incorrect_id_format</id><title>Error</title></entry></feed>"#;
        assert!(parse(error).is_err());
        assert!(parse(&FEED.as_bytes()[..FEED.len() / 2]).is_err());
        assert!(parse(b"<html></html>").is_err());
        assert_eq!(parse(b"<feed></feed>").unwrap(), []);
    }

    #[test]
    fn old_style_ids_and_empty_queries() {
        assert_eq!(
            latest("http://arxiv.org/abs/solv-int/9901001v2"),
            "https://arxiv.org/abs/solv-int/9901001"
        );
        assert_eq!(
            latest("http://arxiv.org/abs/solv-int/9901001"),
            "https://arxiv.org/abs/solv-int/9901001"
        );
        assert!(request_url(&SearchRequest::new("the of"), Utc::now()).is_none());
    }

    proptest! {
        #[test]
        fn hostile_feeds_never_panic(body in prop::collection::vec(any::<u8>(), 0..200)) {
            let _ = parse(&body);
        }
    }
}
