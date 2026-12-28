use super::{Client, RawHit, page_request, query_with_sites, selector, static_url, unreadable};
use crate::text::Language;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use scraper::{ElementRef, Html, Selector};
use sonde_proto::{
    Fetcher, SearchEngine, SearchRequest, SearchResponse, SearchTopic, SondeError, SondeResult,
    TimeRange, Url, async_trait,
};
use std::sync::{Arc, LazyLock};

const NAME: &str = "bing";
const MAX_QUERY_CHARS: usize = 1000;

/// Bing web and news result pages.
#[derive(Debug, Clone)]
pub struct BingHtmlEngine {
    client: Client,
}

impl BingHtmlEngine {
    pub fn new(fetcher: Arc<dyn Fetcher>) -> Self {
        Self {
            client: Client::new(NAME, fetcher),
        }
    }
}

fn request_url(req: &SearchRequest, today: i64) -> SondeResult<Url> {
    let news = req.topic == SearchTopic::News;
    if news && req.time_range == Some(TimeRange::Year) {
        return Err(
            SondeError::invalid("bing cannot limit news to the past year")
                .with_fix("Use a time_range of month or less, or another topic or engine."),
        );
    }
    let mut url = static_url(if news {
        "https://www.bing.com/news/search"
    } else {
        "https://www.bing.com/search"
    });
    let (language, country, market) = match Language::detect(&req.query) {
        Language::English => ("en", "US", "en-US"),
        Language::German => ("de", "DE", "de-DE"),
    };
    let time = match (req.time_range, news) {
        (None, _) => None,
        (Some(TimeRange::Day), true) => Some("interval=\"7\"".to_owned()),
        (Some(TimeRange::Week), true) => Some("interval=\"8\"".to_owned()),
        // Longer ranges were refused above.
        (Some(TimeRange::Month | TimeRange::Year), true) => Some("interval=\"9\"".to_owned()),
        (Some(TimeRange::Day), false) => Some("ex1:\"ez1\"".to_owned()),
        (Some(TimeRange::Week), false) => Some("ex1:\"ez2\"".to_owned()),
        (Some(TimeRange::Month), false) => Some("ex1:\"ez3\"".to_owned()),
        // Days since 1970.
        (Some(TimeRange::Year), false) => Some(format!("ex1:\"ez5_{}_{today}\"", today - 365)),
    };
    {
        let mut q = url.query_pairs_mut();
        q.append_pair("q", &query_with_sites(req, MAX_QUERY_CHARS)?)
            .append_pair("setlang", language)
            .append_pair("cc", country)
            .append_pair("mkt", market);
        if let Some(time) = time {
            q.append_pair(if news { "qft" } else { "filters" }, &time);
        }
    }
    Ok(url)
}

/// Undo the click tracker: `/ck/a?…&u=a1<base64url>` or `apiclick.aspx?…&url=<url>`.
/// `None` for links that stay on Bing.
fn target(href: &str) -> Option<String> {
    let url = static_url("https://www.bing.com/").join(href).ok()?;
    let host = url.host_str()?;
    if host != "bing.com" && !host.ends_with(".bing.com") {
        return Some(url.into());
    }
    let param = |name: &str| {
        url.query_pairs()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.into_owned())
    };
    let decoded = if url.path().starts_with("/ck/") {
        let encoded = param("u")?;
        let encoded = encoded.strip_prefix("a1")?.trim_end_matches('=');
        String::from_utf8(URL_SAFE_NO_PAD.decode(encoded).ok()?).ok()?
    } else {
        param("url")?
    };
    decoded.starts_with("http").then_some(decoded)
}

/// Text of `el` without the parts that match `skip`.
fn text_without(el: ElementRef<'_>, skip: &Selector) -> String {
    let skipped: Vec<_> = el.select(skip).map(|e| e.id()).collect();
    el.descendants()
        .filter(|n| !n.ancestors().any(|a| skipped.contains(&a.id())))
        .filter_map(|n| n.value().as_text().map(|t| &**t))
        .collect()
}

fn parse_web(body: &[u8]) -> SondeResult<Vec<RawHit>> {
    static PAGE: LazyLock<Selector> = LazyLock::new(|| selector("#b_results"));
    static RESULT: LazyLock<Selector> = LazyLock::new(|| selector("#b_results > li.b_algo"));
    static LINK: LazyLock<Selector> = LazyLock::new(|| selector("h2 a[href]"));
    static SNIPPET: LazyLock<Selector> =
        LazyLock::new(|| selector(".b_caption p, p.b_algoSlug, .b_lineclamp2, .b_lineclamp3"));
    static DATE: LazyLock<Selector> = LazyLock::new(|| selector(".news_dt"));
    static NOISE: LazyLock<Selector> =
        LazyLock::new(|| selector(".b_algoReadMore, .news_dt, .algoSlug_icon"));

    let page = Html::parse_document(&String::from_utf8_lossy(body));
    if page.select(&PAGE).next().is_none() {
        return Err(unreadable(NAME));
    }
    Ok(page
        .select(&RESULT)
        .filter_map(|result| {
            let link = result.select(&LINK).next()?;
            let snippet = result
                .select(&SNIPPET)
                .next()
                .map(|p| text_without(p, &NOISE))
                .unwrap_or_default();
            Some(RawHit {
                title: link.text().collect(),
                url: target(link.attr("href")?)?,
                snippet: snippet
                    .trim_start_matches(|c: char| c.is_whitespace() || c == '·')
                    .to_owned(),
                published: result.select(&DATE).next().map(|d| d.text().collect()),
                ..RawHit::default()
            })
        })
        .collect())
}

fn parse_news(body: &[u8]) -> SondeResult<Vec<RawHit>> {
    static CARD: LazyLock<Selector> = LazyLock::new(|| selector("div.news-card"));
    static TITLE: LazyLock<Selector> = LazyLock::new(|| selector("a.title"));
    static SNIPPET: LazyLock<Selector> = LazyLock::new(|| selector(".snippet"));
    static DATE: LazyLock<Selector> = LazyLock::new(|| selector(".source span[aria-label]"));
    static PAGE: LazyLock<Selector> =
        LazyLock::new(|| selector("#algocore, #news, .news-container, .no_results, .empty"));

    let page = Html::parse_document(&String::from_utf8_lossy(body));
    let hits: Vec<RawHit> = page
        .select(&CARD)
        .filter_map(|card| {
            let link = card.select(&TITLE).next()?;
            let href = card.attr("url").or_else(|| link.attr("href"))?;
            Some(RawHit {
                title: link.text().collect(),
                url: target(href)?,
                snippet: card
                    .select(&SNIPPET)
                    .next()
                    .map(|s| s.text().collect())
                    .unwrap_or_default(),
                published: card
                    .select(&DATE)
                    .next()
                    .and_then(|d| d.attr("aria-label"))
                    .map(str::to_owned),
                ..RawHit::default()
            })
        })
        .collect();
    if hits.is_empty() && page.select(&PAGE).next().is_none() {
        return Err(unreadable(NAME));
    }
    Ok(hits)
}

#[async_trait]
impl SearchEngine for BingHtmlEngine {
    fn name(&self) -> &str {
        NAME
    }
    async fn search(&self, req: &SearchRequest) -> SondeResult<SearchResponse> {
        let today = chrono::Utc::now().timestamp() / 86_400;
        let parse = if req.topic == SearchTopic::News {
            parse_news
        } else {
            parse_web
        };
        let request = page_request(request_url(req, today)?);
        self.client.run(req, request, parse).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{MockFetcher, reply};
    use proptest::prelude::*;
    use sonde_proto::ErrorCode;

    const WEB: &str = include_str!("../../fixtures/bing.html");
    const NEWS: &str = include_str!("../../fixtures/bing_news.html");

    #[tokio::test]
    async fn web_page() {
        let mock = MockFetcher::new().on("www.bing.com/search", reply(200, WEB));
        let engine = BingHtmlEngine::new(mock.shared());
        let r = engine
            .search(&SearchRequest::new("rust tokio tutorial"))
            .await
            .unwrap();
        let urls: Vec<_> = r.results.iter().map(|h| h.url.as_str()).collect();
        assert_eq!(
            urls,
            [
                "https://rust-lang.org/",
                "https://tokio.rs/tokio/tutorial",
                "https://doc.rust-lang.org/book/",
            ],
            "ads, image links and tracking are gone"
        );
        assert_eq!(r.results[0].title, "Rust Programming Language");
        assert!(
            r.results[0]
                .snippet
                .ends_with("critical services, run on …")
        );
        assert_eq!(r.results[1].published_date.as_deref(), Some("2025-11-05"));
        assert_eq!(
            r.results[1].snippet,
            "Getting started with Tokio & async Rust."
        );
        assert_eq!(r.results[1].citations[0].rank, 2);
        assert_eq!(r.engines_used, ["bing"]);
    }

    #[tokio::test]
    async fn news_page() {
        let mock = MockFetcher::new().on("www.bing.com/news/search", reply(200, NEWS));
        let mut req = SearchRequest::new("rust language");
        req.topic = SearchTopic::News;
        let r = BingHtmlEngine::new(mock.shared())
            .search(&req)
            .await
            .unwrap();
        assert_eq!(r.results.len(), 2);
        assert_eq!(
            r.results[0].url,
            "https://hackernoon.com/rattle-vs-rust-anthropics-new-programming-language"
        );
        assert_eq!(r.results[0].published_date.as_deref(), Some("10 days ago"));
        assert!(r.results[0].snippet.starts_with("Anthropic's new Rattle"));
        assert_eq!(r.results[1].url, "https://www.zdnet.com/article/rust/");
    }

    #[tokio::test]
    async fn no_results_is_not_an_error_but_an_unknown_page_is() {
        let none = r#"<ol id="b_results"><li class="b_no"><h1>There are no results</h1></li></ol>"#;
        for (body, want) in [(none, None), ("<p>hi</p>", Some(ErrorCode::UpstreamFailed))] {
            let mock = MockFetcher::new().on("bing.com", reply(200, body));
            let got = BingHtmlEngine::new(mock.shared())
                .search(&SearchRequest::new("x"))
                .await;
            assert_eq!(got.err().map(|e| e.code), want);
        }
    }

    #[test]
    fn click_tracker() {
        let u = "a1aHR0cHM6Ly93d3cucnVzdC5kZS9zdGFydHNlaXRl";
        let want = Some("https://www.rust.de/startseite".to_owned());
        assert_eq!(
            target(&format!("https://www.bing.com/ck/a?!&&p=9&u={u}&ntb=1")),
            want
        );
        assert_eq!(target(&format!("/ck/a?!&&p=9&u={u}%3D&ntb=1")), want);
        assert_eq!(
            target("http://www.bing.com/news/apiclick.aspx?ref=x&url=https%3a%2f%2fa.com%2fb&c=1"),
            Some("https://a.com/b".to_owned())
        );
        assert_eq!(
            target("https://a.com/x"),
            Some("https://a.com/x".to_owned())
        );
        // Decodes to `/images/search?q=x`.
        for bing in [
            "/ck/a?u=a1L2ltYWdlcy9zZWFyY2g_cT14",
            "/ck/a?u=a1%%%",
            "/ck/a",
            "/search?q=x",
        ] {
            assert_eq!(target(bing), None, "{bing}");
        }
    }

    #[test]
    fn parameters() {
        let mut req = SearchRequest::new("mietrecht für anfänger");
        req.time_range = Some(TimeRange::Year);
        req.include_domains = vec!["gesetze-im-internet.de".into()];
        let url = request_url(&req, 20_815).unwrap();
        let get = |k: &str| url.query_pairs().find(|(n, _)| n == k).unwrap().1;
        assert_eq!(
            get("q"),
            "mietrecht für anfänger site:gesetze-im-internet.de"
        );
        assert_eq!(get("mkt"), "de-DE");
        assert_eq!(get("filters"), "ex1:\"ez5_20450_20815\"");

        // News has no such filter, and unfiltered results would break the promise.
        req.topic = SearchTopic::News;
        let refused = request_url(&req, 20_815).unwrap_err();
        assert_eq!(refused.code, ErrorCode::InvalidRequest);
        req.time_range = Some(TimeRange::Month);
        assert!(
            request_url(&req, 20_815)
                .unwrap()
                .as_str()
                .contains("interval")
        );
    }

    proptest! {
        #[test]
        fn tracked_links_round_trip(path in "[a-zA-Z0-9/?=&_-]{0,60}") {
            let link = format!("https://example.com/{path}");
            let encoded = URL_SAFE_NO_PAD.encode(&link);
            prop_assert_eq!(target(&format!("/ck/a?!&&p=1&u=a1{encoded}&ntb=1")), Some(link));
        }
        #[test]
        fn hostile_pages_never_panic(body in prop::collection::vec(any::<u8>(), 0..200), href in ".{0,60}") {
            let _ = parse_web(&body);
            let _ = parse_news(&body);
            let _ = target(&href);
        }
    }
}
