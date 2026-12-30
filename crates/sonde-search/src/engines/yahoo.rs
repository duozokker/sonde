use super::{
    Client, RawHit, dated, page_request, query_with_sites, selector, static_url, unreadable,
};
use scraper::{Html, Selector};
use sonde_proto::{
    Fetcher, SearchEngine, SearchRequest, SearchResponse, SondeResult, TimeRange, async_trait,
};
use std::sync::{Arc, LazyLock};
use url::form_urlencoded;

const NAME: &str = "yahoo";
const MAX_QUERY_CHARS: usize = 480;
const PER_PAGE: u32 = 7;

/// Yahoo's result page, which shows Bing's index, also to data centres. It knows posts of
/// today that Google does not have.
#[derive(Debug, Clone)]
pub struct YahooHtmlEngine {
    client: Client,
}

impl YahooHtmlEngine {
    pub fn new(fetcher: Arc<dyn Fetcher>) -> Self {
        Self {
            client: Client::new(NAME, fetcher),
        }
    }
}

/// The page behind the click counter `…/RU=https%3a%2f%2fx.com%2f…/RK=0/…`.
fn target(href: &str) -> Option<String> {
    let Some((_, rest)) = href.split_once("/RU=") else {
        return href.starts_with("http").then(|| href.to_owned());
    };
    let query = format!("u={}", rest.split('/').next()?);
    let (_, url) = form_urlencoded::parse(query.as_bytes()).next()?;
    Some(url.into_owned())
}

fn parse(body: &[u8]) -> SondeResult<Vec<RawHit>> {
    static PAGE: LazyLock<Selector> = LazyLock::new(|| selector("#web"));
    static RESULT: LazyLock<Selector> = LazyLock::new(|| selector("#web div.algo"));
    static LINK: LazyLock<Selector> = LazyLock::new(|| selector(".compTitle a[href]"));
    static TITLE: LazyLock<Selector> = LazyLock::new(|| selector("h3"));
    static SNIPPET: LazyLock<Selector> = LazyLock::new(|| selector(".compText"));

    let page = Html::parse_document(&String::from_utf8_lossy(body));
    if page.select(&PAGE).next().is_none() {
        return Err(unreadable(NAME));
    }
    Ok(page
        .select(&RESULT)
        .filter_map(|result| {
            let link = result.select(&LINK).next()?;
            let snippet = result.select(&SNIPPET).next();
            let (published, snippet) =
                dated(snippet.map(|s| s.text().collect()).unwrap_or_default());
            Some(RawHit {
                title: link.select(&TITLE).next()?.text().collect(),
                url: target(link.attr("href")?)?,
                snippet,
                published,
                ..RawHit::default()
            })
        })
        .collect())
}

#[async_trait]
impl SearchEngine for YahooHtmlEngine {
    fn name(&self) -> &str {
        NAME
    }
    async fn search(&self, req: &SearchRequest) -> SondeResult<SearchResponse> {
        let mut url = static_url("https://search.yahoo.com/search");
        url.query_pairs_mut()
            .append_pair("p", &query_with_sites(req, MAX_QUERY_CHARS)?);
        let age = match req.time_range {
            Some(TimeRange::Day) => Some(("1d", "d")),
            Some(TimeRange::Week) => Some(("1w", "w")),
            Some(TimeRange::Month) => Some(("1m", "m")),
            _ => None,
        };
        if let Some((age, unit)) = age {
            url.query_pairs_mut()
                .append_pair("fr2", "time")
                .append_pair("age", age)
                .append_pair("btf", unit);
        }
        let page = |number: u32| {
            let mut url = url.clone();
            if number > 1 {
                let first = (number - 1) * PER_PAGE + 1;
                url.query_pairs_mut().append_pair("b", &first.to_string());
            }
            Ok(page_request(url))
        };
        self.client.run_pages(req, page, parse).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{MockFetcher, reply};
    use proptest::prelude::*;
    use sonde_proto::ErrorCode;

    const PAGE: &str = include_str!("../../fixtures/yahoo.html");

    #[tokio::test]
    async fn result_page() {
        let mock = MockFetcher::new().on("search.yahoo.com", reply(200, PAGE));
        let mut req = SearchRequest::new("cold email");
        req.time_range = Some(TimeRange::Week);
        req.include_domains = vec!["social.example".into()];
        let r = YahooHtmlEngine::new(mock.shared())
            .search(&req)
            .await
            .unwrap();
        let urls: Vec<_> = r.results.iter().map(|h| h.url.as_str()).collect();
        assert_eq!(
            urls,
            [
                "https://social.example/kim/status/1?a=b",
                "https://social.example/lee/status/2"
            ],
            "the pages behind the click counter"
        );
        assert_eq!(r.results[0].title, "Kim on Social: \"Cold email in 2026\"");
        assert_eq!(
            r.results[0].snippet,
            "1 day ago · If your cold email setup is old, start here."
        );
        assert_eq!(r.results[1].published_date.as_deref(), Some("2026-12-04"));
        let sent = mock.requests()[0].url.to_string();
        assert!(sent.contains("age=1w") && sent.contains("site%3Asocial.example"));
    }

    #[tokio::test]
    async fn an_unknown_page_is_an_error() {
        let mock = MockFetcher::new().on("yahoo", reply(200, "<p>Consent</p>"));
        let engine = YahooHtmlEngine::new(mock.shared());
        let e = engine.search(&SearchRequest::new("x")).await.unwrap_err();
        assert_eq!(e.code, ErrorCode::UpstreamFailed);
    }

    proptest! {
        #[test]
        fn never_panics(body in ".{0,400}") {
            let _ = parse(format!("<div id=web><div class=algo>{body}").as_bytes());
            let _ = target(&body);
        }
    }
}
