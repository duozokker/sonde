use super::*;
use proptest::prelude::*;
use sonde_proto::{SondeRuntime, TimeRange, mock::MockRuntime};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

struct Fixed(&'static str, Result<Vec<Record>, ErrorCode>);

#[async_trait]
impl Source for Fixed {
    fn name(&self) -> &'static str {
        self.0
    }
    fn topics(&self) -> &'static [SearchTopic] {
        &[SearchTopic::Company]
    }
    async fn find(&self, _: &SearchRequest, _: &dyn Fetcher) -> SondeResult<Vec<Record>> {
        self.1.clone().map_err(|code| SondeError::new(code, "down"))
    }
    fn reads(&self, url: &Url) -> bool {
        url.host_str() == Some(self.0)
    }
    async fn read(&self, _: &Url, _: Option<usize>, _: &dyn Fetcher) -> SondeResult<Vec<Record>> {
        self.1.clone().map_err(|code| SondeError::new(code, "down"))
    }
}

fn record(url: &str, field: (&str, &str)) -> Record {
    Record {
        url: url.into(),
        title: url.into(),
        fields: [(field.0.to_owned(), field.1.into())].into_iter().collect(),
        ..Record::default()
    }
}

fn sources(list: Vec<Fixed>) -> Sources {
    let rt = MockRuntime::default();
    let mut s = Sources::new(rt.fetcher(), rt.search());
    s.list = list.into_iter().map(|f| Box::new(f) as _).collect();
    s
}

fn company() -> SearchRequest {
    let mut req = SearchRequest::new("example");
    req.topic = SearchTopic::Company;
    req
}

#[tokio::test]
async fn sources_complete_each_other_and_one_failure_is_reported() {
    let a = Fixed(
        "a",
        Ok(vec![
            record("x", ("city", "Bonn")),
            record("y", ("city", "Ulm")),
        ]),
    );
    let b = Fixed("b", Ok(vec![record("x", ("vat_id", "DE1"))]));
    let c = Fixed("c", Err(ErrorCode::UpstreamFailed));
    let found = sources(vec![a, b, c]).search(&company()).await.unwrap();
    assert_eq!(found.results.len(), 2);
    assert_eq!(found.results[0].fields["city"], "Bonn");
    assert_eq!(found.results[0].fields["vat_id"], "DE1");
    assert_eq!(found.engines_used, ["a", "b"]);
    assert_eq!(found.engines_failed[0].engine, "c");
}

#[test]
fn a_place_is_known_by_its_phone_and_a_colleague_is_not() {
    let hits = |topic| {
        let mut a = record("a", ("phone", "0761 000 1234"));
        let mut b = record("b", ("phone", "+49 761 0001234"));
        (a.topic, b.topic) = (topic, topic);
        b.fields.insert("email".into(), "info@a.example".into());
        merged(vec![("x", vec![a]), ("y", vec![b])])
    };
    let place = hits(SearchTopic::Place);
    assert_eq!(place.len(), 1);
    assert_eq!(place[0].fields["email"], "info@a.example");
    assert_eq!(hits(SearchTopic::Person).len(), 2);
}

#[test]
fn branches_that_share_a_hotline_are_all_listed() {
    let place = |url: &str, phone: &str| Record {
        topic: SearchTopic::Place,
        ..record(url, ("phone", phone))
    };
    let chain = ["a/1", "a/2", "a/3"].map(|url| place(url, "+49 6192 9399999"));
    let mut maps = chain.to_vec();
    maps.push(place("a/4", "0761 0001234"));
    let other = vec![
        place("b/1", "06192 9399999"),
        place("b/2", "+49 761 0001234"),
    ];
    let got = merged(vec![("a", maps), ("b", other)]);
    let urls: Vec<_> = got.iter().map(|h| h.url.as_str()).collect();
    assert_eq!(urls, ["a/1", "b/1", "a/2", "b/2", "a/3"]);
    assert_eq!(got[3].fields["also_at"], json!(["a/4"]));
}

#[test]
fn one_firm_under_two_addresses_is_one_hit() {
    let firm = |url: &str, title: &str, code: &str| Record {
        topic: SearchTopic::Company,
        title: title.into(),
        ..record(url, ("postal_code", code))
    };
    let staff = |name: &str, mut firm: Record| {
        firm.fields.insert("people".into(), json!([name]));
        firm
    };
    let a = vec![
        staff("Kim", firm("a/1", "Muster & Co. GmbH", "68159")),
        firm("a/2", "Ohne Ort", ""),
    ];
    let b = vec![
        staff("Jo", firm("b/1", "MUSTER & Co GmbH", "68159")),
        firm("b/2", "Ohne Ort", ""),
    ];
    let c = vec![firm("c/1", "Muster & Co. GmbH", "10115")];
    let branch = |address: &str| {
        let mut branch = firm("", "Muster Markt", "68159");
        branch.topic = SearchTopic::Place;
        branch.fields.insert("address".into(), address.into());
        super::firm(&branch)
    };
    assert_eq!(branch("Musterstr. 5"), branch("Musterstraße 5"));
    assert_ne!(branch("Musterstr. 5"), branch("Musterstr. 7"));
    assert_eq!(branch(""), None);
    let one = |name: &str| super::firm(&firm("", name, "68159"));
    assert_eq!(one("Dr. Erika Muster"), one("Muster Erika Steuerberaterin"));
    assert_ne!(one("Muster Steuerberater"), one("Muster Rechtsanwälte"));
    let got = merged(vec![("a", a), ("b", b), ("c", c)]);
    let urls: Vec<_> = got.iter().map(|h| h.url.as_str()).collect();
    assert_eq!(urls, ["a/1", "c/1", "a/2", "b/2"]);
    assert_eq!(got[0].fields["also_at"][0], "b/1");
    assert_eq!(got[0].fields["people"], json!(["Kim", "Jo"]));
    assert_eq!(got[0].engines_matched, ["a", "b"]);
}

#[tokio::test]
async fn web_topics_go_to_the_web_and_empty_topics_say_so() {
    let s = sources(vec![Fixed("a", Err(ErrorCode::UpstreamFailed))]);
    let web = s.search(&SearchRequest::new("rust")).await.unwrap();
    assert_eq!(web.engines_used, ["mock"]);
    let mut job = company();
    assert_eq!(
        s.search(&job).await.unwrap_err().code,
        ErrorCode::UpstreamFailed
    );
    job.topic = SearchTopic::Job;
    assert_eq!(
        s.search(&job).await.unwrap_err().code,
        ErrorCode::NotConfigured
    );
}

#[tokio::test]
async fn a_failed_or_unknown_site_falls_back_to_the_page() {
    let url = |host: &str| Url::parse(&format!("https://{host}/1")).unwrap();
    let ok = Fixed("a.example", Ok(vec![record("x", ("author", "Kim"))]));
    let gone = || Err(ErrorCode::NotFound);
    let s = sources(vec![
        ok,
        Fixed("b.example", Err(ErrorCode::UpstreamFailed)),
        Fixed("d.example", gone()),
        Fixed("linkedin", gone()),
    ]);
    assert!(s.read(&url("a.example"), None).await.unwrap().is_some());
    for host in ["b.example", "c.example", "d.example"] {
        assert!(s.read(&url(host), None).await.unwrap().is_none(), "{host}");
    }
    // A source that is sure of it is believed.
    let gone = s.read(&url("linkedin"), None).await.unwrap_err();
    assert_eq!(gone.code, ErrorCode::NotFound);
}

#[tokio::test]
async fn a_limit_counts_what_the_page_lists() {
    let list = ["page", "1", "2", "3"].map(|u| record(u, ("author", "Kim")));
    let s = sources(vec![Fixed("a.example", Ok(list.to_vec()))]);
    let url = Url::parse("https://a.example/").unwrap();
    for (limit, want) in [(None, 4), (Some(2), 3), (Some(0), 1), (Some(usize::MAX), 4)] {
        assert_eq!(s.read(&url, limit).await.unwrap().unwrap().1.len(), want);
    }
}

/// Knows posts at `x.com/<name>/status/<id>`; only the first can be read, the second is gone.
struct Closed;

#[async_trait]
impl Source for Closed {
    fn name(&self) -> &'static str {
        "x"
    }
    fn reads(&self, url: &Url) -> bool {
        url.host_str() == Some("x.com")
    }
    async fn read(&self, url: &Url, _: Option<usize>, _: &dyn Fetcher) -> SondeResult<Vec<Record>> {
        match url.path() {
            "/a/status/1" => Ok(vec![Record {
                topic: SearchTopic::Post,
                published_date: Some("2020-01-01T10:00:00Z".into()),
                text: "Two examples".into(),
                ..record(url.as_str(), ("author", "Kim"))
            }]),
            "/a/status/2" => Err(SondeError::not_found("post", "2")),
            _ => Err(SondeError::new(ErrorCode::UpstreamFailed, "down")),
        }
    }
}

/// The addresses it finds, and the engines that answered; one more is always blocked.
struct Web(Vec<&'static str>, Vec<&'static str>);

#[async_trait]
impl SearchEngine for Web {
    fn name(&self) -> &str {
        "web"
    }
    async fn search(&self, req: &SearchRequest) -> SondeResult<SearchResponse> {
        let quoted = req.query.contains(r#""x.com" "status""#);
        assert!(quoted || req.engines == ["yahoo"], "{}", req.query);
        // Only the parts of a time window ask one engine alone.
        if quoted && !req.engines.is_empty() && self.1 == ["tonline", "not its parts"] {
            return Err(SondeError::new(ErrorCode::ChallengeBlocked, "blocked"));
        }
        let hit = |url: &&str| SearchHit {
            url: (*url).to_owned(),
            snippet: "an example".into(),
            ..SearchHit::default()
        };
        Ok(SearchResponse {
            results: self.0.iter().map(hit).collect(),
            engines_used: self.1.iter().map(|e| (*e).to_owned()).collect(),
            engines_failed: vec![EngineFailure {
                engine: "other".into(),
                error: SondeError::new(ErrorCode::Forbidden, "blocked"),
            }],
            ..SearchResponse::default()
        })
    }
}

#[tokio::test]
async fn posts_of_a_site_without_search_come_from_the_web() {
    let mut s = sources(Vec::new());
    s.list = vec![Box::new(Closed)];
    s.web = Arc::new(Web(
        vec![
            "https://x.com/a",
            "https://x.com/a/status/2",
            "https://x.com/a/status/1",
            "https://x.com/a/status/3",
            "https://other.example/a/status/1",
        ],
        Vec::new(),
    ));
    let mut req = SearchRequest::new("example");
    req.topic = SearchTopic::Post;
    assert_eq!(
        s.search(&req).await.unwrap_err().code,
        ErrorCode::NotConfigured
    );
    req.include_domains = vec!["www.X.com".into()];
    let found = s.search(&req).await.unwrap();
    let urls: Vec<_> = found.results.iter().map(|h| h.url.as_str()).collect();
    assert_eq!(
        urls,
        ["https://x.com/a/status/1", "https://x.com/a/status/3"]
    );
    assert_eq!(found.results[0].fields["author"], "Kim");
    assert_eq!(found.results[1].snippet, "an example");
    // Never without saying that there is more.
    assert_eq!(found.engines_failed[0].engine, "x");
    // The old name of a site finds what is under the new one.
    req.include_domains = vec!["twitter.com".into()];
    assert_eq!(s.search(&req).await.unwrap().results.len(), 2);
    req.time_range = Some(TimeRange::Year);
    assert_eq!(s.search(&req).await.unwrap().results.len(), 1);
    for (answered, want) in [
        (vec!["bing"], Err(ErrorCode::Forbidden)),
        (vec!["tonline"], Ok(0)),
        (
            vec!["tonline", "not its parts"],
            Err(ErrorCode::ChallengeBlocked),
        ),
    ] {
        s.web = Arc::new(Web(Vec::new(), answered));
        let got = s.search(&req).await;
        assert_eq!(got.map(|r| r.results.len()).map_err(|e| e.code), want);
    }
}

/// Finds 40 posts of X, reads each as `.0` has it, and counts how many were started.
#[derive(Clone)]
struct Some40(
    fn(usize) -> Result<&'static str, ErrorCode>,
    Arc<AtomicUsize>,
);

#[async_trait]
impl Source for Some40 {
    fn name(&self) -> &'static str {
        "x"
    }
    fn reads(&self, _: &Url) -> bool {
        true
    }
    async fn read(&self, url: &Url, _: Option<usize>, _: &dyn Fetcher) -> SondeResult<Vec<Record>> {
        self.1.fetch_add(1, Relaxed);
        let number = url.path().rsplit('/').next().unwrap().parse().unwrap();
        // One after the other, so that all that may be read ahead is.
        tokio::time::sleep(Duration::from_millis(10 + number as u64)).await;
        let text = (self.0)(number).map_err(|code| SondeError::new(code, "no"))?;
        Ok(vec![Record {
            topic: SearchTopic::Post,
            published_date: Some("2026-12-01T10:00:00Z".into()),
            text: text.into(),
            ..record(url.as_str(), ("author", "Kim"))
        }])
    }
}

#[async_trait]
impl SearchEngine for Some40 {
    fn name(&self) -> &str {
        "web"
    }
    async fn search(&self, _: &SearchRequest) -> SondeResult<SearchResponse> {
        let hit = |n| SearchHit {
            url: format!("https://x.com/a/status/{n}"),
            // Enough to be read, and too little to be listed for it.
            snippet: if n == 7 { "tea" } else { "an example of tea" }.into(),
            ..SearchHit::default()
        };
        Ok(SearchResponse {
            results: (0..40).map(hit).collect(),
            engines_used: vec!["tonline".into()],
            ..SearchResponse::default()
        })
    }
}

/// Of ten posts, how many come with their text, the last that is listed, and how many reads were
/// started for them.
async fn ten(posts: fn(usize) -> Result<&'static str, ErrorCode>) -> (usize, usize, usize) {
    let some = Some40(posts, Arc::default());
    let mut s = sources(Vec::new());
    s.list = vec![Box::new(some.clone())];
    s.web = Arc::new(some.clone());
    let mut req = SearchRequest::new("example tea");
    // In the order in which they are found.
    req.newest_first = true;
    (req.topic, req.max_results) = (SearchTopic::Post, 10);
    req.include_domains = vec!["x.com".into()];
    let got = s.search(&req).await.unwrap();
    assert_eq!(got.results.len(), 10);
    assert_eq!(got.engines_failed[0].error.code, ErrorCode::LoginRequired);
    let whole = |h: &&SearchHit| h.fields.get("missing") != Some(&json!(["text"]));
    let whole = got.results.iter().filter(whole).count();
    let numbers = got.results.iter().map(|h| h.url.rsplit('/').next());
    let last = numbers.map(|n| n.unwrap().parse().unwrap()).max();
    (whole, last.unwrap(), some.1.load(Relaxed))
}

const GOOD: Result<&str, ErrorCode> = Ok("an example of tea");

#[tokio::test(start_paused = true)]
async fn other_posts_take_the_place_of_withheld_ones_without_more_reads() {
    use ErrorCode::{Forbidden, UpstreamFailed};
    // Ten, and nine read ahead.
    assert_eq!(ten(|_| GOOD).await, (10, 9, 19));
    let two = |n| {
        if n == 1 || n == 4 {
            Err(Forbidden)
        } else {
            GOOD
        }
    };
    assert_eq!(ten(two).await, (10, 11, 19));
    // Too few are left, so the others still say what is missing.
    let most = |n| if n > 3 { Err(Forbidden) } else { GOOD };
    assert_eq!(ten(most).await, (4, 10, 20));
    // One more for each that is about something else, but only until ten are found.
    let other = |n| if n < 3 { Ok("other") } else { GOOD };
    assert_eq!(ten(other).await, (10, 12, 22));
    let late = |n| match n {
        1 => Err(Forbidden),
        10 => Ok("other"),
        _ => GOOD,
    };
    assert_eq!(ten(late).await, (10, 11, 19));
    // A failure is not the post's.
    let down = |n| if n == 1 { Err(UpstreamFailed) } else { GOOD };
    assert_eq!(ten(down).await, (9, 9, 19));
}

#[tokio::test(start_paused = true)]
async fn nothing_is_replaced_once_x_has_enough_of_us() {
    use ErrorCode::{Forbidden, RateLimited};
    let limited = |n| if n == 1 { Err(RateLimited) } else { GOOD };
    assert_eq!(ten(limited).await, (9, 9, 19));
    let both = |n| match n {
        1 => Err(Forbidden),
        4 => Err(RateLimited),
        _ => GOOD,
    };
    assert_eq!(ten(both).await, (8, 9, 19));
    // Also when the post itself would not have been listed.
    let unfit = |n| match n {
        1 => Err(Forbidden),
        7 => Err(RateLimited),
        _ => GOOD,
    };
    assert_eq!(ten(unfit).await, (9, 10, 20));
    // Told only by the post that was to take the place.
    let late = |n| match n {
        1 => Err(Forbidden),
        10 => Err(RateLimited),
        _ => GOOD,
    };
    assert_eq!(ten(late).await, (9, 9, 19));
}

#[test]
fn only_the_sites_asked_for_are_asked() {
    let all = sources(Vec::new());
    let all = Sources::new(all.http, all.web);
    let asked = |include: &[&str], exclude: &[&str]| {
        let own = |l: &[&str]| l.iter().map(|d| (*d).to_owned()).collect();
        let mut req = SearchRequest::new("example");
        req.topic = SearchTopic::Post;
        (req.include_domains, req.exclude_domains) = (own(include), own(exclude));
        let asked = all.list.iter().filter(|s| wanted(s.as_ref(), &req));
        asked.map(|s| s.name()).collect::<Vec<_>>()
    };
    assert_eq!(asked(&["linkedin.com"], &[]), ["linkedin"]);
    assert_eq!(
        asked(&["twitter.com", "youtube.com"], &[]),
        ["x", "youtube"]
    );
    assert_eq!(asked(&["x.com"], &["x.com"]), [""; 0]);
    let open = asked(&[], &["youtube.com"]);
    assert!(open.contains(&"bluesky") && !open.contains(&"youtube"));
    // Every site has a source that reads it.
    for (name, ..) in SITES {
        assert!(all.list.iter().any(|s| s.name() == name), "{name}");
    }
}

#[test]
fn the_town_is_no_part_of_the_trade() {
    let ask = |query: &str, town: Option<&str>| {
        let mut req = SearchRequest::new(query);
        req.topic = SearchTopic::Company;
        req.location = town.map(str::to_owned);
        let got = town_apart(&req);
        (got.query, got.location.unwrap_or_default())
    };
    let is = |a: (String, String), b: (&str, &str)| assert_eq!((&*a.0, &*a.1), b);
    is(ask("plumber bonn", Some("Bonn")), ("plumber", "Bonn"));
    is(ask("plumber in Bonn", Some("Bonn")), ("plumber", "Bonn"));
    is(
        ask("plumber in Bad Homburg", None),
        ("plumber", "Bad Homburg"),
    );
    is(ask("Bonn", Some("Bonn")), ("Bonn", "Bonn"));
    is(
        ask("Made in Germany GmbH", Some("Bonn")),
        ("Made in Germany GmbH", "Bonn"),
    );
    is(
        ask("Made in Germany GmbH", None),
        ("Made in Germany GmbH", ""),
    );
    is(
        ask("Plumbers Bonn GmbH", Some("Bonn")),
        ("Plumbers Bonn GmbH", "Bonn"),
    );
    is(ask("example.de", None), ("example.de", ""));
    is(ask("plumber in", None), ("plumber in", ""));
}

proptest! {
    #[test]
    fn any_question_survives(query in "(in|bonn|[a-z ,.]){0,6}", town in proptest::option::of("[a-z ]{0,8}")) {
        let mut req = SearchRequest::new(&query);
        req.topic = SearchTopic::Place;
        req.location = town;
        prop_assert!(query.trim().is_empty() || !town_apart(&req).query.trim().is_empty());
    }

    #[test]
    fn merging_keeps_every_url_once(lists in prop::collection::vec(prop::collection::vec("[a-e]", 0..6), 0..5)) {
        let mut urls: Vec<_> = lists.iter().flatten().cloned().collect();
        urls.sort();
        urls.dedup();
        let records = |l: &Vec<String>| l.iter().map(|u| record(u, ("k", u))).collect();
        let mut got: Vec<_> = merged(lists.iter().map(|l| ("s", records(l))).collect())
            .into_iter().map(|h| h.url).collect();
        got.sort();
        prop_assert_eq!(got, urls);
    }
}

#[tokio::test]
async fn a_list_cut_short_says_so() {
    let mut part = record("x", ("city", "Bonn"));
    part.cut = true;
    let list = vec![Fixed("a", Ok(vec![part]))];
    let sources = sources(list);
    let found = sources.search(&company()).await.unwrap();
    assert_eq!(found.results.len(), 1);
    assert_eq!(found.engines_failed[0].engine, "a");
    // As many as asked for: nothing is missing.
    let mut one = company();
    one.max_results = 1;
    assert!(
        sources
            .search(&one)
            .await
            .unwrap()
            .engines_failed
            .is_empty()
    );
}

/// A site without a search whose pages refuse to be read.
struct Shut(&'static str);

#[async_trait]
impl Source for Shut {
    fn name(&self) -> &'static str {
        self.0
    }
    fn reads(&self, _: &Url) -> bool {
        true
    }
    async fn read(&self, _: &Url, _: Option<usize>, _: &dyn Fetcher) -> SondeResult<Vec<Record>> {
        Err(SondeError::new(ErrorCode::UpstreamFailed, "down"))
    }
}

/// Finds one page. Google answers all questions or none; without it another engine answers
/// those that any engine may.
struct Page {
    url: &'static str,
    google: bool,
}

#[async_trait]
impl SearchEngine for Page {
    fn name(&self) -> &str {
        "web"
    }
    async fn search(&self, req: &SearchRequest) -> SondeResult<SearchResponse> {
        let error = SondeError::new(ErrorCode::RateLimited, "enough");
        if !self.google && !req.engines.is_empty() {
            return Err(error);
        }
        let failed = EngineFailure {
            engine: if self.google { "bing" } else { "tonline" }.into(),
            error,
        };
        Ok(SearchResponse {
            results: vec![SearchHit {
                url: self.url.into(),
                snippet: "an example".into(),
                published_date: Some("2026-12-19".into()),
                ..SearchHit::default()
            }],
            engines_used: vec![if self.google { "tonline" } else { "bing" }.into()],
            engines_failed: vec![failed],
            ..SearchResponse::default()
        })
    }
}

#[tokio::test]
async fn no_usable_post_and_a_failure_is_an_error() {
    let foreign = "https://other.example/a";
    for (name, site, post) in [
        ("x", "x.com", "https://x.com/a/status/2137233076199588299"),
        (
            "linkedin",
            "linkedin.com",
            "https://www.linkedin.com/posts/a-activity-7536361547238092800-x",
        ),
        (
            "reddit",
            "reddit.com",
            "https://www.reddit.com/r/a/comments/1abc/b/",
        ),
    ] {
        // With one question only, and with parts of a month.
        for range in [None, Some(TimeRange::Day), Some(TimeRange::Month)] {
            for (url, google, want) in [
                (foreign, false, Err(ErrorCode::RateLimited)),
                (foreign, true, Ok(0)),
                (post, false, Ok(1)),
                (post, true, Ok(1)),
            ] {
                let mut s = sources(Vec::new());
                s.list = vec![Box::new(Shut(name))];
                s.web = Arc::new(Page { url, google });
                let mut req = SearchRequest::new("example");
                req.topic = SearchTopic::Post;
                req.include_domains = vec![site.into()];
                req.time_range = range.filter(|_| url == foreign);
                let got = s.search(&req).await;
                if let Ok(Some(hit)) = got.as_ref().map(|got| got.results.first()) {
                    assert_eq!(hit.fields["missing"], json!(["text"]), "{name}");
                    let failed = got.as_ref().unwrap().engines_failed.iter();
                    let failed: Vec<_> = failed.map(|f| f.error.code).collect();
                    let mut want = vec![ErrorCode::LoginRequired];
                    want.extend((!google).then_some(ErrorCode::RateLimited));
                    assert_eq!(failed, want, "{name}: a failed part is told");
                }
                let got = got.map(|got| got.results.len()).map_err(|e| e.code);
                assert_eq!(got, want, "{name} {range:?} {url} {google}");
            }
        }
    }
}

/// Google fails to answer the first `down` questions, the one for all engines among them.
struct Tired {
    down: usize,
    code: ErrorCode,
    asked: AtomicUsize,
}

#[async_trait]
impl SearchEngine for Tired {
    fn name(&self) -> &str {
        "web"
    }
    async fn search(&self, req: &SearchRequest) -> SondeResult<SearchResponse> {
        let all = req.engines.is_empty();
        if !all && req.engines != ["tonline"] {
            return Ok(SearchResponse::default());
        }
        let down = self.asked.fetch_add(1, Relaxed) < self.down;
        // Two posts of an hour ago.
        let ago = Utc::now().timestamp_millis() - 3_600_000 - 1_288_834_974_657;
        let hit = |n: i64| SearchHit {
            url: format!(
                "https://x.com/a/status/{}",
                ((ago / 3_600_000 * 3_600_000) << 22) + n
            ),
            snippet: "an example".into(),
            ..SearchHit::default()
        };
        let error = SondeError::new(self.code, "no answer");
        Ok(match (down, all) {
            (true, false) => return Err(error),
            (true, true) => SearchResponse {
                results: vec![hit(1)],
                engines_used: vec!["bing".into()],
                engines_failed: vec![EngineFailure {
                    engine: "tonline".into(),
                    error,
                }],
                ..SearchResponse::default()
            },
            (false, _) => SearchResponse {
                results: vec![hit(2)],
                engines_used: vec!["tonline".into()],
                ..SearchResponse::default()
            },
        })
    }
}

#[tokio::test]
async fn google_is_asked_once_more_where_it_did_not_answer() {
    use ErrorCode::{LoginRequired, RateLimited, Timeout};
    // A month is one question for all engines and ten for Google.
    for (down, code, asked, posts, failed) in [
        (0, Timeout, 11, 1, vec![LoginRequired]),
        (1, Timeout, 12, 2, vec![LoginRequired]),
        (3, Timeout, 14, 2, vec![LoginRequired]),
        (4, Timeout, 11, 2, vec![LoginRequired, Timeout]),
        (1, RateLimited, 11, 2, vec![LoginRequired, RateLimited]),
    ] {
        let web = Arc::new(Tired {
            down,
            code,
            asked: AtomicUsize::new(0),
        });
        let mut s = sources(Vec::new());
        s.list = vec![Box::new(Shut("x"))];
        s.web = web.clone();
        let mut req = SearchRequest::new("example");
        req.topic = SearchTopic::Post;
        req.include_domains = vec!["x.com".into()];
        req.published_after = DateTime::from_timestamp(Utc::now().timestamp() - 30 * 86_400, 0);
        let got = s.search(&req).await;
        assert_eq!(web.asked.load(Relaxed), asked, "{down} {code}");
        let got = got.unwrap();
        let codes: Vec<_> = got.engines_failed.iter().map(|f| f.error.code).collect();
        assert_eq!((got.results.len(), codes), (posts, failed), "{down} {code}");
    }
}

#[test]
fn after_an_exact_time_only_what_proves_it() {
    let dated = |date: Option<&str>| Record {
        published_date: date.map(str::to_owned),
        ..Record::default()
    };
    let mut req = SearchRequest::new("a");
    req.published_after = Some("2026-12-29T18:00:00Z".parse().unwrap());
    for (date, want) in [
        (None, false),
        (Some("2026-12-29"), false),
        (Some("2026-12-30"), true),
        (Some("2026-12-29T17:59:59Z"), false),
        (Some("2026-12-29T19:00:00+01:00"), true),
        (Some("soon"), false),
    ] {
        assert_eq!(is_new_enough(&dated(date), &req), want, "{date:?}");
    }
    req.published_after = Some("2026-12-29T00:00:00Z".parse().unwrap());
    assert!(is_new_enough(&dated(Some("2026-12-29")), &req));
    // A range is a rough wish.
    req.published_after = None;
    req.time_range = Some(TimeRange::Month);
    assert!(is_new_enough(&dated(None), &req));
}
