use super::{Client, RawHit, page_request, query_with_sites, selector, static_url, unreadable};
use crate::text::Language;
use scraper::{Html, Selector};
use sonde_proto::{
    Fetcher, SearchEngine, SearchRequest, SearchResponse, SondeResult, TimeRange, async_trait,
};
use std::sync::{Arc, LazyLock};

const NAME: &str = "startpage";
const MAX_QUERY_CHARS: usize = 480;

/// Startpage's result page. It answers home connections only, so it needs a proxy.
#[derive(Debug, Clone)]
pub struct StartpageHtmlEngine {
    client: Client,
}

impl StartpageHtmlEngine {
    pub fn new(fetcher: Arc<dyn Fetcher>) -> Self {
        Self {
            client: Client::new(NAME, fetcher),
        }
    }
}

fn parse(body: &[u8]) -> SondeResult<Vec<RawHit>> {
    static PAGE: LazyLock<Selector> = LazyLock::new(|| selector("section#main"));
    static RESULT: LazyLock<Selector> = LazyLock::new(|| selector("section#main div.result"));
    static LINK: LazyLock<Selector> = LazyLock::new(|| selector("a.result-title[href]"));
    static TITLE: LazyLock<Selector> = LazyLock::new(|| selector(".wgl-title"));
    static SNIPPET: LazyLock<Selector> = LazyLock::new(|| selector("p.description"));

    let page = Html::parse_document(&String::from_utf8_lossy(body));
    if page.select(&PAGE).next().is_none() {
        return Err(unreadable(NAME));
    }
    Ok(page
        .select(&RESULT)
        .filter_map(|result| {
            let link = result.select(&LINK).next()?;
            // The first result is shown twice, once behind a click tracker.
            let url = link.attr("href").filter(|href| href.starts_with("http"))?;
            let snippet: String = result
                .select(&SNIPPET)
                .next()
                .map(|s| s.text().collect())
                .unwrap_or_default();
            // "19 Oct 2026 ... The text"
            let (published, snippet) = match snippet.split_once(" ... ") {
                Some((date, rest))
                    if date.len() <= 14 && date.starts_with(|c: char| c.is_ascii_digit()) =>
                {
                    (Some(date.replace("Sept", "Sep")), rest.to_owned())
                }
                _ => (None, snippet),
            };
            Some(RawHit {
                title: link.select(&TITLE).next()?.text().collect(),
                url: url.to_owned(),
                snippet,
                published,
                ..RawHit::default()
            })
        })
        .collect())
}

#[async_trait]
impl SearchEngine for StartpageHtmlEngine {
    fn name(&self) -> &str {
        NAME
    }
    async fn search(&self, req: &SearchRequest) -> SondeResult<SearchResponse> {
        let mut url = static_url("https://www.startpage.com/sp/search");
        {
            let mut query = url.query_pairs_mut();
            query
                .append_pair("query", &query_with_sites(req, MAX_QUERY_CHARS)?)
                .append_pair("cat", "web");
            if Language::detect(&req.query) == Language::German {
                query.append_pair("language", "deutsch");
            }
            if let Some(range) = req.time_range {
                query.append_pair(
                    "with_date",
                    match range {
                        TimeRange::Day => "d",
                        TimeRange::Week => "w",
                        TimeRange::Month => "m",
                        TimeRange::Year => "y",
                    },
                );
            }
        }
        self.client.run(req, page_request(url), parse).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{MockFetcher, reply};
    use proptest::prelude::*;
    use sonde_proto::ErrorCode;

    const PAGE: &str = include_str!("../../fixtures/startpage.html");

    #[tokio::test]
    async fn result_page() {
        let mock = MockFetcher::new().on("www.startpage.com", reply(200, PAGE));
        let mut req = SearchRequest::new("crm für kleine agenturen");
        req.time_range = Some(TimeRange::Year);
        let r = StartpageHtmlEngine::new(mock.shared())
            .search(&req)
            .await
            .unwrap();
        let urls: Vec<_> = r.results.iter().map(|h| h.url.as_str()).collect();
        assert_eq!(
            urls,
            ["https://crm.example/agencies", "https://b.example/crm?id=1"],
            "the tracked copy of the first result is dropped"
        );
        assert_eq!(r.results[0].title, "Best CRM & tools");
        assert_eq!(r.results[0].snippet, "The best CRM software.");
        assert_eq!(r.results[0].published_date.as_deref(), Some("2026-09-16"));
        assert_eq!(r.results[1].published_date, None);
        let sent = mock.requests()[0].url.to_string();
        assert!(sent.contains("with_date=y") && sent.contains("language=deutsch"));
    }

    #[tokio::test]
    async fn pages_without_results() {
        let run = |body: &'static str| async move {
            let mock = MockFetcher::new().on("startpage", reply(200, body));
            StartpageHtmlEngine::new(mock.shared())
                .search(&SearchRequest::new("x"))
                .await
        };
        let none =
            "<section id=main><h2>Uh-oh, there are no results for this search.</h2></section>";
        assert!(run(none).await.unwrap().results.is_empty());
        let other = run("<title>Verifying your request...</title>").await;
        assert_eq!(other.unwrap_err().code, ErrorCode::UpstreamFailed);
    }

    proptest! {
        #[test]
        fn never_panics(body in ".{0,400}") {
            let _ = parse(format!("<section id=main><div class=result>{body}</div>").as_bytes());
        }
    }
}
