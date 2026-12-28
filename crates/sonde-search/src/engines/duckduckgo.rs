use super::{Client, RawHit, page_request, query_with_sites, selector, static_url, unreadable};
use crate::text::Language;
use scraper::{Html, Selector};
use sonde_proto::{
    ErrorCode, Fetcher, HttpMethod, SearchEngine, SearchRequest, SearchResponse, SondeError,
    SondeResult, TimeRange, async_trait,
};
use std::sync::{Arc, LazyLock};
use url::form_urlencoded;

const NAME: &str = "duckduckgo";
const MAX_QUERY_CHARS: usize = 480;

/// DuckDuckGo's page for browsers without JavaScript.
#[derive(Debug, Clone)]
pub struct DuckDuckGoHtmlEngine {
    client: Client,
}

impl DuckDuckGoHtmlEngine {
    pub fn new(fetcher: Arc<dyn Fetcher>) -> Self {
        Self {
            client: Client::new(NAME, fetcher),
        }
    }
}

/// Undo the click tracker `/l/?uddg=<url>`. `None` for ads and other internal links.
fn target(href: &str) -> Option<String> {
    let url = static_url("https://duckduckgo.com/").join(href).ok()?;
    let host = url.host_str()?;
    if host != "duckduckgo.com" && !host.ends_with(".duckduckgo.com") {
        return Some(url.into());
    }
    if url.path() != "/l/" {
        return None;
    }
    let target = url.query_pairs().find(|(k, _)| k == "uddg")?.1.into_owned();
    // Ads hide a second tracker inside the first.
    (!target.contains("duckduckgo.com/y.js")).then_some(target)
}

fn parse(body: &[u8]) -> SondeResult<Vec<RawHit>> {
    static BLOCKED: LazyLock<Selector> =
        LazyLock::new(|| selector("#challenge-form, .anomaly-modal__modal"));
    static PAGE: LazyLock<Selector> = LazyLock::new(|| selector("#links, .no-results"));
    static RESULT: LazyLock<Selector> =
        LazyLock::new(|| selector(".result:not(.result--ad):not(.result--no-result)"));
    static LINK: LazyLock<Selector> = LazyLock::new(|| selector("a.result__a[href]"));
    static SNIPPET: LazyLock<Selector> = LazyLock::new(|| selector(".result__snippet"));
    static DATE: LazyLock<Selector> = LazyLock::new(|| selector(".result__extras__url > span"));

    let page = Html::parse_document(&String::from_utf8_lossy(body));
    if page.select(&BLOCKED).next().is_some() {
        return Err(SondeError::new(
            ErrorCode::ChallengeBlocked,
            "duckduckgo asked for a captcha",
        ));
    }
    if page.select(&PAGE).next().is_none() {
        return Err(unreadable(NAME));
    }
    Ok(page
        .select(&RESULT)
        .filter_map(|result| {
            let link = result.select(&LINK).next()?;
            Some(RawHit {
                title: link.text().collect(),
                url: target(link.attr("href")?)?,
                snippet: result
                    .select(&SNIPPET)
                    .next()
                    .map(|s| s.text().collect())
                    .unwrap_or_default(),
                published: result
                    .select(&DATE)
                    .map(|d| d.text().collect::<String>())
                    .find(|d| d.contains(|c: char| c.is_ascii_digit())),
                ..RawHit::default()
            })
        })
        .collect())
}

fn form(req: &SearchRequest) -> SondeResult<String> {
    let mut form = form_urlencoded::Serializer::new(String::new());
    form.append_pair("q", &query_with_sites(req, MAX_QUERY_CHARS)?)
        .append_pair(
            "kl",
            match Language::detect(&req.query) {
                Language::English => "us-en",
                Language::German => "de-de",
            },
        );
    if let Some(range) = req.time_range {
        form.append_pair(
            "df",
            match range {
                TimeRange::Day => "d",
                TimeRange::Week => "w",
                TimeRange::Month => "m",
                TimeRange::Year => "y",
            },
        );
    }
    Ok(form.finish())
}

#[async_trait]
impl SearchEngine for DuckDuckGoHtmlEngine {
    fn name(&self) -> &str {
        NAME
    }
    async fn search(&self, req: &SearchRequest) -> SondeResult<SearchResponse> {
        let mut request = page_request(static_url("https://html.duckduckgo.com/html/"));
        request.method = HttpMethod::Post;
        request.body = Some(form(req)?.into());
        request
            .headers
            .push("Content-Type", "application/x-www-form-urlencoded");
        request
            .headers
            .push("Referer", "https://html.duckduckgo.com/");
        self.client.run(req, request, parse).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{MockFetcher, reply};
    use proptest::prelude::*;

    const PAGE: &str = include_str!("../../fixtures/duckduckgo.html");
    const CAPTCHA: &str = include_str!("../../fixtures/duckduckgo_captcha.html");

    #[tokio::test]
    async fn result_page() {
        let mock = MockFetcher::new().on("html.duckduckgo.com", reply(200, PAGE));
        let mut req = SearchRequest::new("rust tokio tutorial");
        req.time_range = Some(TimeRange::Month);
        let r = DuckDuckGoHtmlEngine::new(mock.shared())
            .search(&req)
            .await
            .unwrap();
        let urls: Vec<_> = r.results.iter().map(|h| h.url.as_str()).collect();
        assert_eq!(
            urls,
            [
                "https://tokio.rs/tokio/tutorial",
                "https://github.com/tokio-rs/tokio"
            ]
        );
        assert_eq!(r.results[0].title, "Tutorial | Tokio");
        assert!(r.results[0].snippet.contains("asynchronous runtime"));
        assert_eq!(
            r.results[1].published_date.as_deref(),
            Some("2026-11-02T00:00:00")
        );
        let sent = mock.requests();
        assert_eq!(sent[0].method, HttpMethod::Post);
        assert_eq!(
            sent[0].body.as_ref().unwrap().expose(),
            "q=rust+tokio+tutorial&kl=us-en&df=m"
        );
    }

    #[tokio::test]
    async fn captcha_page_is_detected_without_a_verdict() {
        let mock = MockFetcher::new().on("html.duckduckgo.com", reply(202, CAPTCHA));
        let got = DuckDuckGoHtmlEngine::new(mock.shared())
            .search(&SearchRequest::new("x"))
            .await;
        assert_eq!(got.unwrap_err().code, ErrorCode::ChallengeBlocked);
    }

    #[test]
    fn empty_and_unknown_pages() {
        let none = br#"<div id="links"><div class="result results_links result--no-result">
            <div class="no-results">No results.</div></div></div>"#;
        assert_eq!(parse(none).unwrap(), []);
        assert_eq!(
            parse(b"<html>").unwrap_err().code,
            ErrorCode::UpstreamFailed
        );
    }

    proptest! {
        #[test]
        fn hostile_pages_never_panic(body in prop::collection::vec(any::<u8>(), 0..200), href in ".{0,60}") {
            let _ = parse(&body);
            let _ = target(&href);
        }
    }
}
