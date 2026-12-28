use super::{Client, RawHit, api_request, json, static_url};
use crate::text::Language;
use serde::Deserialize;
use sonde_proto::{
    ErrorCode, Fetcher, SearchEngine, SearchRequest, SearchResponse, SondeError, SondeResult, Url,
    async_trait,
};
use std::sync::Arc;

const NAME: &str = "wikipedia";
/// MediaWiki returns at most 20 article intros per request.
const MAX_RESULTS: usize = 20;
/// MediaWiki rejects longer searches.
const MAX_QUERY_CHARS: usize = 300;

/// Full-text search of the English or German Wikipedia through the MediaWiki API.
/// Snippets are article intros.
#[derive(Debug, Clone)]
pub struct WikipediaEngine {
    client: Client,
    language: Option<Language>,
}

impl WikipediaEngine {
    /// Picks the edition by query language and tries the other one when it has nothing.
    pub fn new(fetcher: Arc<dyn Fetcher>) -> Self {
        Self {
            client: Client::new(NAME, fetcher),
            language: None,
        }
    }
    /// Only use this edition.
    #[must_use]
    pub fn with_language(mut self, language: Language) -> Self {
        self.language = Some(language);
        self
    }

    async fn search_in(
        &self,
        req: &SearchRequest,
        language: Language,
    ) -> SondeResult<SearchResponse> {
        self.client
            .run(
                req,
                api_request(request_url(req, language), "application/json"),
                parse,
            )
            .await
    }
}

fn request_url(req: &SearchRequest, language: Language) -> Url {
    let limit = req.max_results.clamp(1, MAX_RESULTS).to_string();
    let query: String = req.query.chars().take(MAX_QUERY_CHARS).collect();
    let mut url = static_url(match language {
        Language::English => "https://en.wikipedia.org/w/api.php",
        Language::German => "https://de.wikipedia.org/w/api.php",
    });
    url.query_pairs_mut().extend_pairs([
        ("action", "query"),
        ("format", "json"),
        ("formatversion", "2"),
        ("generator", "search"),
        ("gsrsearch", &query),
        ("gsrlimit", &limit),
        ("prop", "extracts|info"),
        ("inprop", "url"),
        ("exintro", "1"),
        ("explaintext", "1"),
        ("exchars", "400"),
        ("exlimit", "max"),
    ]);
    url
}

#[derive(Deserialize)]
struct Answer {
    error: Option<serde::de::IgnoredAny>,
    /// Absent when nothing matched.
    query: Option<Pages>,
}
#[derive(Deserialize)]
struct Pages {
    #[serde(default)]
    pages: Vec<Page>,
}
#[derive(Deserialize)]
struct Page {
    title: String,
    index: u32,
    fullurl: String,
    #[serde(default)]
    extract: String,
}

fn parse(body: &[u8]) -> SondeResult<Vec<RawHit>> {
    let answer: Answer = json(NAME, body)?;
    if answer.error.is_some() {
        return Err(SondeError::new(
            ErrorCode::UpstreamFailed,
            "wikipedia rejected the search",
        ));
    }
    let mut pages = answer.query.map(|q| q.pages).unwrap_or_default();
    // Pages arrive in arbitrary order.
    pages.sort_by_key(|p| p.index);
    Ok(pages
        .into_iter()
        .map(|p| RawHit {
            title: p.title,
            url: p.fullurl,
            snippet: p.extract,
            published: None,
            ..RawHit::default()
        })
        .collect())
}

#[async_trait]
impl SearchEngine for WikipediaEngine {
    fn name(&self) -> &str {
        NAME
    }
    async fn search(&self, req: &SearchRequest) -> SondeResult<SearchResponse> {
        if req.time_range.is_some() {
            return Err(SondeError::invalid("wikipedia cannot filter by time")
                .with_fix("Drop time_range, or leave wikipedia out of `engines`."));
        }
        if let Some(language) = self.language {
            return self.search_in(req, language).await;
        }
        let language = Language::detect(&req.query);
        let first = self.search_in(req, language).await?;
        if first.results.is_empty() {
            // The empty answer stands if the second edition is unreachable.
            return Ok(self.search_in(req, language.other()).await.unwrap_or(first));
        }
        Ok(first)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{MockFetcher, reply};

    const PAGES: &str = include_str!("../../fixtures/wikipedia.json");
    const NOTHING: &str = r#"{"batchcomplete":true}"#;

    #[tokio::test]
    async fn articles_in_search_order() {
        let mock = MockFetcher::new().on("en.wikipedia.org", reply(200, PAGES));
        let r = WikipediaEngine::new(mock.shared())
            .search(&SearchRequest::new("rust tokio async"))
            .await
            .unwrap();
        let titles: Vec<_> = r.results.iter().map(|h| h.title.as_str()).collect();
        assert_eq!(
            titles,
            ["Rust (programming language)", "Channel (programming)"]
        );
        assert_eq!(
            r.results[0].url,
            "https://en.wikipedia.org/wiki/Rust_(programming_language)"
        );
        assert!(
            r.results[0]
                .snippet
                .starts_with("Rust is a general-purpose")
        );
    }

    #[tokio::test]
    async fn german_queries_use_the_german_edition_first() {
        let mock = MockFetcher::new()
            .on("de.wikipedia.org", reply(200, NOTHING))
            .on("en.wikipedia.org", reply(200, PAGES));
        let engine = WikipediaEngine::new(mock.shared());
        let req = SearchRequest::new("Bundesdatenschutzgesetz");
        assert_eq!(engine.search(&req).await.unwrap().results.len(), 2);
        let hosts: Vec<_> = mock
            .requests()
            .iter()
            .map(|r| r.url.host_str().unwrap().to_owned())
            .collect();
        assert_eq!(hosts, ["de.wikipedia.org", "en.wikipedia.org"]);

        let german = engine.with_language(Language::German);
        assert!(german.search(&req).await.unwrap().results.is_empty());
    }

    #[test]
    fn api_errors() {
        assert!(parse(br#"{"error":{"code":"badvalue"}}"#).is_err());
        assert!(parse(b"<html>").is_err());
    }
}
