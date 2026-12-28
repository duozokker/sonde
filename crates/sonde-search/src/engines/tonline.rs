use super::{
    Client, RawHit, dated, page_request, query_with_sites, selector, static_url, unreadable,
};
use scraper::{ElementRef, Html, Selector};
use sonde_proto::{
    Fetcher, SearchEngine, SearchRequest, SearchResponse, SondeResult, TimeRange, async_trait,
};
use std::sync::{Arc, LazyLock};

pub(crate) const NAME: &str = "tonline";
const MAX_QUERY_CHARS: usize = 480;

/// The web search of the German portal t-online, which shows Google's results. Answers
/// data centres, in any language.
#[derive(Debug, Clone)]
pub struct TonlineEngine {
    client: Client,
}

impl TonlineEngine {
    pub fn new(fetcher: Arc<dyn Fetcher>) -> Self {
        Self {
            client: Client::new(NAME, fetcher),
        }
    }
}

fn parse(body: &[u8]) -> SondeResult<Vec<RawHit>> {
    static PAGE: LazyLock<Selector> = LazyLock::new(|| selector("form[name=tsc_topsrch]"));
    static RESULT: LazyLock<Selector> = LazyLock::new(|| selector("#google_re .doc"));
    static LINK: LazyLock<Selector> = LazyLock::new(|| selector("a.tMMRes[href]"));
    static TITLE: LazyLock<Selector> = LazyLock::new(|| selector(".tMMReshl"));
    static SNIPPET: LazyLock<Selector> = LazyLock::new(|| selector(".tMMRest"));

    let page = Html::parse_document(&String::from_utf8_lossy(body));
    if page.select(&PAGE).next().is_none() {
        return Err(unreadable(NAME));
    }
    let text = |e: ElementRef<'_>, css: &Selector| -> String {
        e.select(css)
            .next()
            .map_or_else(String::new, |e| e.text().collect())
    };
    let hit = |result: ElementRef<'_>| {
        let link = result.select(&LINK).next()?;
        let (published, snippet) = dated(text(result, &SNIPPET));
        Some(RawHit {
            title: text(link, &TITLE),
            url: link.attr("href")?.to_owned(),
            snippet,
            published,
            ..RawHit::default()
        })
    };
    Ok(page.select(&RESULT).filter_map(hit).collect())
}

#[async_trait]
impl SearchEngine for TonlineEngine {
    fn name(&self) -> &str {
        NAME
    }
    async fn search(&self, req: &SearchRequest) -> SondeResult<SearchResponse> {
        let mut url = static_url("https://suche.t-online.de/web");
        url.query_pairs_mut()
            .append_pair("q", &query_with_sites(req, MAX_QUERY_CHARS)?);
        if let Some(range) = req.time_range {
            let age = match range {
                TimeRange::Day => "d",
                TimeRange::Week => "w",
                TimeRange::Month => "m",
                TimeRange::Year => "y",
            };
            url.query_pairs_mut().append_pair("age", age);
        }
        let page = |number: u32| {
            let mut url = url.clone();
            if number > 1 {
                url.query_pairs_mut()
                    .append_pair("page", &number.to_string());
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

    const PAGE: &str = include_str!("../../fixtures/tonline.html");

    #[tokio::test]
    async fn result_page() {
        let mock = MockFetcher::new().on("suche.t-online.de/web", reply(200, PAGE));
        let mut req = SearchRequest::new("elterngeld beantragen");
        req.time_range = Some(TimeRange::Year);
        req.include_domains = vec![
            "amt.example".into(),
            "recht.example".into(),
            "blog.example".into(),
        ];
        let r = TonlineEngine::new(mock.shared())
            .search(&req)
            .await
            .unwrap();
        assert_eq!(r.results.len(), 3, "the portal's own news are no results");
        assert_eq!(r.results[0].url, "https://amt.example/elterngeld?id=1&b=2");
        assert_eq!(r.results[0].title, "Elterngeld beantragen & mehr - Amt");
        assert_eq!(r.results[1].published_date.as_deref(), Some("2026-03-16"));
        assert_eq!(
            r.results[1].snippet,
            "Das Elterngeld beantragen Sie schriftlich."
        );
        assert_eq!(r.results[2].published_date.as_deref(), Some("2026-12-24"));
        let sent = mock.requests()[0].url.to_string();
        assert!(
            sent.contains("age=y") && sent.contains("site%3Aamt.example"),
            "{sent}"
        );
    }

    #[tokio::test]
    async fn an_unknown_page_is_an_error() {
        let mock = MockFetcher::new().on("t-online.de", reply(200, "<p>Wartung</p>"));
        let engine = TonlineEngine::new(mock.shared());
        let e = engine.search(&SearchRequest::new("x")).await.unwrap_err();
        assert_eq!(e.code, ErrorCode::UpstreamFailed);
    }

    proptest! {
        #[test]
        fn never_panics(body in ".{0,400}") {
            let _ = parse(format!("<form name=tsc_topsrch></form><div id=google_re><div class=doc>{body}").as_bytes());
        }
    }
}
