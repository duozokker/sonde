use super::*;
use proptest::prelude::*;
use sonde_proto::{ChallengeVerdict, FetchResponse, HeaderList};
use std::sync::Mutex;
use std::time::Duration;

const COMPANY: &str = include_str!("../fixtures/linkedin_company.html");
const POST: &str = include_str!("../fixtures/linkedin_post.html");

#[test]
fn a_company_and_its_posts() {
    let got = records(COMPANY);
    assert_eq!(got.len(), 5);
    let said = &got[0].fields;
    assert_eq!(
        (got[0].title.as_str(), &said["kind"]),
        ("Example", &json!("company"))
    );
    assert_eq!(got[0].url, "https://www.linkedin.com/company/example");
    assert_eq!(
        (&said["city"], &said["location"]),
        (&json!("Munich"), &json!("Munich, DE"))
    );
    assert_eq!(said["industry"], "Automation Machinery Manufacturing");
    assert_eq!(
        (&said["employees"], &said["followers"]),
        (&json!(283_719), &json!(9_697_168))
    );

    assert_eq!(got[1].text, "An invented post\n\nwith #tags & two lines.");
    assert_eq!(
        got[1].published_date.as_deref(),
        Some("2026-12-26T13:00:01Z")
    );
    assert_eq!(
        (&got[1].fields["likes"], &got[1].fields["comments"]),
        (&json!(136), &json!(27))
    );
    assert_eq!(
        got[1].fields["media"],
        json!([{ "type": "image", "url": "https://media.licdn.com/dms/image/v2/a/1?e=2&v=beta" }])
    );
    assert_eq!(
        got[2].text,
        "Look at this.\n\n> Partner GmbH: We make\n> parts."
    );
    assert_eq!(
        (&got[2].fields["kind"], &got[2].fields["comments"]),
        (&json!("post"), &json!(0))
    );
    assert!(!got[2].fields.contains_key("original_author"));
    assert_eq!(
        (&got[3].fields["author"], &got[3].fields["original_author"]),
        (&json!("Example"), &json!("Ada Example"))
    );
    assert_eq!(
        got[3].fields["media"][0]["url"],
        "https://www.linkedin.com/pulse/how-we-work-example-abcd"
    );
    // Passed on without a word and without a link of its own.
    assert_eq!(
        got[4].url,
        "https://www.linkedin.com/feed/update/urn:li:activity:7540038229333368832"
    );
    assert_eq!(got[4].text, "> Partner GmbH: We make parts.");
    assert_eq!(
        (&got[4].fields["kind"], &got[4].fields["original_author"]),
        (&json!("repost"), &json!("Partner GmbH"))
    );
}

#[test]
fn a_person_with_the_name_of_the_company_is_someone_else() {
    let shared = |by: &str| {
        let card = format!(
            "<article data-activity-urn=\"urn:li:activity:7540038229333368832\" \
             data-id=\"main-feed-card\"><a href=\"https://de.linkedin.com/{by}?trk=x\" \
             data-tracking-control-name=\"feed-actor-name\">Ada Example</a>\
             <p data-test-id=\"main-feed-activity-card__commentary\">Hi</p></article>"
        );
        let home = "https://www.linkedin.com/company/example";
        cards(&card, Some(("Example", home))).remove(0).fields
    };
    assert_eq!(shared("in/example")["original_author"], "Ada Example");
    assert_eq!(shared("in/example")["kind"], "repost");
    assert_eq!(shared("company/example")["kind"], "post");
}

#[test]
fn pictures_behind_the_last_one_count() {
    let picture = "<li class=\"feed-images-content__list-item\"><img data-delayed-url=\"https://a.example/1\">";
    let more = "<div data-test-id=\"feed-images-content__overlay\"> +3 </div></li>";
    assert_eq!(images(&format!("{picture}</li>{picture}{more}")), Some(5));
    assert_eq!(images(picture), None);
}

#[test]
fn marks_outside_of_a_card_cost_no_time() {
    let marks = "data-id=\"main-feed-card\" ".repeat(200_000);
    let started = std::time::Instant::now();
    assert!(cards(&marks, None).is_empty());
    assert!(cards(&format!("<article {marks}"), None).is_empty());
    assert!(started.elapsed().as_secs() < 5, "{:?}", started.elapsed());
}

#[test]
fn a_person_and_what_they_shared() {
    let got = records(include_str!("../fixtures/linkedin_person.html"));
    let said = &got[0].fields;
    assert_eq!(
        (&said["role"], &said["company"]),
        (&json!("Co-chair"), &json!("Example Foundation"))
    );
    assert_eq!(said["headline"], "Co-chair of the Example Foundation");
    assert!(
        got[0].text.contains("- Example University 1973–1975"),
        "{}",
        got[0].text
    );
    assert!(got[0].cut);
    assert_eq!(
        (&said["connections"], &said["influencer"]),
        (&json!("500+"), &json!(true))
    );
    // Not the post they only liked.
    let kinds: Vec<_> = got[1..]
        .iter()
        .map(|r| r.fields["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["post", "article", "repost"]);
    assert_eq!(got[1].text, "First line\n\nand & second.");
    assert_eq!(
        (&got[1].fields["likes"], &got[1].fields["comments"]),
        (&json!(8404), &json!(7))
    );
    assert_eq!(got[3].fields["original_author"], "example");
}

#[test]
fn a_post_and_its_comments() {
    let (data, card) = POST.split_once("<article").unwrap();
    for html in [POST.to_owned(), data.to_owned()] {
        let got = records(&html);
        assert_eq!((got.len(), got[0].cut), (3, true));
        assert_eq!(got[0].text, "An invented post.");
        assert_eq!(
            got[0].published_date.as_deref(),
            Some("2026-12-26T13:00:01Z")
        );
        assert_eq!(
            (&got[0].fields["likes"], &got[0].fields["duration_s"]),
            (&json!(138), &json!(93))
        );
        assert_eq!(got[1].fields["parent_url"], got[0].url);
        assert_eq!(
            (&got[1].fields["author"], &got[1].fields["likes"]),
            (&json!("Ada Example"), &json!(2))
        );
    }
    assert!(card.contains("comment__author"));
    let got = records(POST);
    assert_eq!(
        got[0].fields["media"][0]["url"],
        "https://dms.licdn.com/a/720"
    );
    assert_eq!(got[1].fields["handle"], "ada-example");
    assert!(!got[2].fields.contains_key("handle"));
}

#[test]
fn addresses() {
    let to = |url: &str| target(&Url::parse(url).unwrap());
    let post = |kind: &str| Some(Target::Post(format!("urn:li:{kind}:7542574946422579201")));
    assert_eq!(
        to("https://www.linkedin.com/posts/a_top-10-activity-7542574946422579201-EVE-"),
        post("activity")
    );
    assert_eq!(
        to("https://de.linkedin.com/feed/update/urn:li:share:7542574946422579201/"),
        post("share")
    );
    assert_eq!(
        to("https://linkedin.com/feed/update/urn%3Ali%3AugcPost%3A7542574946422579201"),
        post("ugcPost")
    );
    let company = Some(Target::Organization("school".into(), "x".into()));
    assert_eq!(
        to("https://www.linkedin.com/school/x/posts/?feedView=all"),
        company
    );
    assert_eq!(
        to("https://www.linkedin.com/in/x/recent-activity/all/"),
        Some(Target::Person("x".into()))
    );
    for other in [
        "https://www.linkedin.com/feed/",
        "https://www.linkedin.com/company/x/jobs",
        "https://linkedin.example/in/x",
    ] {
        assert_eq!(to(other), None, "{other}");
    }
}

/// Answers with the company page, one further page of posts, then refuses.
struct Site(Mutex<Vec<String>>);

impl Site {
    fn answer(url: Url, status: u16, body: String) -> SondeResult<FetchResponse> {
        Ok(FetchResponse {
            final_url: url,
            status,
            headers: HeaderList::default(),
            body: body.into(),
            truncated: false,
            redirects: Vec::new(),
            challenge: ChallengeVerdict::default(),
            elapsed_ms: 0,
        })
    }
}

#[async_trait]
impl Fetcher for Site {
    async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
        self.0.lock().unwrap().push(req.url.to_string());
        let start = req.url.query_pairs().find(|(k, _)| k == "paginationStart");
        let (status, body) = match start.as_ref().map(|(_, v)| &**v) {
            None => (200, COMPANY.to_owned()),
            Some("10") => (200, COMPANY.replace("754", "753")),
            Some(_) => (400, String::new()),
        };
        Site::answer(req.url, status, body)
    }
    fn classify(&self, _: u16, _: &HeaderList, _: &[u8]) -> ChallengeVerdict {
        ChallengeVerdict::default()
    }
}

#[tokio::test]
async fn more_posts_come_page_by_page() {
    let site = Site(Mutex::default());
    let url = Url::parse("https://www.linkedin.com/company/example").unwrap();
    let first = LinkedIn::default().read(&url, None, &site).await.unwrap();
    // The page after it was not asked for.
    assert_eq!((first.len(), first[0].cut), (5, true));
    assert_eq!(
        *site.0.lock().unwrap(),
        ["https://www.linkedin.com/organization-guest/company/example"]
    );
    let all = LinkedIn::default()
        .read(&url, Some(20), &site)
        .await
        .unwrap();
    assert_eq!((all.len(), all[0].cut), (9, true));
    let asked = site.0.lock().unwrap()[2].clone();
    assert!(
        asked.ends_with("/feedUpdates/1?paginationToken=0-1-a&paginationStart=10"),
        "{asked}"
    );
}

/// Every fifth new visitor gets the app, and whoever comes back the design of the first time.
#[derive(Default)]
struct Post {
    asked: Mutex<Vec<Option<String>>>,
    /// Nobody gets the app.
    classic_only: bool,
    /// The classic page comes without data.
    bare: bool,
    /// Only the first new visitor gets an answer in time.
    slow: bool,
    /// The second new visitor gets this instead of a page.
    fails: Option<u16>,
}

#[async_trait]
impl Fetcher for Post {
    async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
        let cookie = req.headers.get("cookie").filter(|c| c.contains("bcookie"));
        let cookie = cookie.map(str::to_owned);
        let fresh = {
            let mut asked = self.asked.lock().unwrap();
            asked.push(cookie.clone());
            asked.iter().filter(|c| c.is_none()).count()
        };
        if self.slow && cookie.is_none() && fresh > 1 {
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
        if let Some(status) = self.fails.filter(|_| cookie.is_none() && fresh == 2) {
            return Site::answer(req.url, status, String::new());
        }
        let app = match &cookie {
            Some(cookie) => cookie.contains("bcookie=app"),
            None => fresh % 5 == 0 && !self.classic_only,
        };
        let (_, shown) = POST.split_once("<article").unwrap();
        let body = match (app, self.bare) {
            (true, _) => include_str!("../fixtures/linkedin_app.html").to_owned(),
            (_, true) => format!("<article{shown}"),
            _ => POST.to_owned(),
        };
        let mut got = Site::answer(req.url, 200, body)?;
        let own = if app { "app" } else { "classic" };
        got.headers
            .push("set-cookie", format!("bcookie={own}; Path=/"));
        Ok(got)
    }
    fn classify(&self, _: u16, _: &HeaderList, _: &[u8]) -> ChallengeVerdict {
        ChallengeVerdict::default()
    }
}

fn post_url() -> Url {
    Url::parse("https://www.linkedin.com/feed/update/urn:li:activity:7542574946422579201").unwrap()
}

#[tokio::test]
async fn both_designs_make_one_answer_and_their_visitors_are_kept() {
    let (site, reader) = (Post::default(), LinkedIn::default());
    let got = reader.read(&post_url(), None, &site).await.unwrap();
    assert_eq!(got[0].fields["shares"], 1314);
    assert!(!got[0].fields.contains_key("missing"));
    assert_eq!(got.len(), 3);
    let before = site.asked.lock().unwrap().len();
    assert_eq!(reader.read(&post_url(), None, &site).await.unwrap(), got);
    let asked = site.asked.lock().unwrap()[before..].to_vec();
    assert_eq!(asked.len(), 2);
    assert!(asked.iter().all(Option::is_some), "{asked:?}");
}

#[tokio::test]
async fn a_post_without_data_is_read_as_it_is_shown() {
    let site = Post {
        bare: true,
        ..Post::default()
    };
    let got = LinkedIn::default()
        .read(&post_url(), None, &site)
        .await
        .unwrap();
    assert_eq!((got.len(), got[0].cut), (2, true));
    assert_eq!(got[0].text, "An invented post.");
    assert_eq!(
        got[0].published_date.as_deref(),
        Some("2026-12-26T13:00:01Z")
    );
    let comment = &got[1].fields;
    assert_eq!(got[1].text, "An invented comment.");
    assert_eq!(
        got[1].published_date.as_deref(),
        Some("2026-12-26T13:00:08Z")
    );
    assert_eq!(
        (&comment["author"], &comment["likes"], &comment["replies"]),
        (&json!("Ada Example"), &json!(2), &json!(11))
    );
}

#[tokio::test]
async fn what_the_app_would_say_is_missing_and_the_search_for_it_rests() {
    let site = Post {
        classic_only: true,
        ..Post::default()
    };
    let reader = LinkedIn::default();
    let got = reader.read(&post_url(), None, &site).await.unwrap();
    assert_eq!(got[0].fields["missing"], json!(["shares"]));
    assert_eq!(got[1].fields["missing"], json!(["replies"]));
    let before = site.asked.lock().unwrap().len();
    assert!(before <= 26, "{before}");
    reader.read(&post_url(), None, &site).await.unwrap();
    assert_eq!(site.asked.lock().unwrap().len(), before + 1);
}

/// Answers 404, but the addresses that contain the text with 500.
struct Gone(&'static str);

#[async_trait]
impl Fetcher for Gone {
    async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
        let broken = !self.0.is_empty() && req.url.path().contains(self.0);
        Site::answer(req.url, if broken { 500 } else { 404 }, String::new())
    }
    fn classify(&self, _: u16, _: &HeaderList, _: &[u8]) -> ChallengeVerdict {
        ChallengeVerdict::default()
    }
}

#[tokio::test]
async fn a_company_is_gone_only_when_no_address_has_it() {
    let code = async |path: &str, broken| {
        let url = Url::parse(&format!("https://www.linkedin.com/{path}")).unwrap();
        let read = LinkedIn::default().read(&url, None, &Gone(broken)).await;
        read.unwrap_err().code
    };
    assert_eq!(code("company/none", "").await, ErrorCode::NotFound);
    for one in ["guest/company", "guest/school", "/company/none"] {
        let code = code("company/none", one).await;
        assert_eq!(code, ErrorCode::UpstreamFailed, "{one}");
    }
    // One address only: no proof.
    for path in ["in/none", "feed/update/urn:li:activity:7542574946422579201"] {
        assert_eq!(code(path, "").await, ErrorCode::LoginRequired, "{path}");
    }
}

proptest! {
    #[test]
    fn a_page_cut_anywhere_is_survived(at in 0usize..6000, from in 0usize..200) {
        for html in [COMPANY, POST, include_str!("../fixtures/linkedin_app.html")] {
            let cut: String = html.chars().skip(from).take(at).collect();
            records(&cut);
            counts(&cut, "1", &[]);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_slow_search_for_the_app_does_not_cost_the_post() {
    let site = Post {
        slow: true,
        ..Post::default()
    };
    let start = tokio::time::Instant::now();
    let got = LinkedIn::default()
        .read(&post_url(), None, &site)
        .await
        .unwrap();
    assert_eq!(got[0].fields["missing"], json!(["shares"]));
    assert!(start.elapsed() < Duration::from_secs(10));
}

/// Answers by address, and `slow` addresses never.
struct Script(fn(&str) -> (u16, String), fn(&str) -> bool);

#[async_trait]
impl Fetcher for Script {
    async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
        if self.1(req.url.as_str()) {
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
        let (status, body) = self.0(req.url.as_str());
        Site::answer(req.url, status, body)
    }
    fn classify(&self, _: u16, _: &HeaderList, _: &[u8]) -> ChallengeVerdict {
        ChallengeVerdict::default()
    }
}

async fn read(url: &str, limit: Option<usize>, site: &Script) -> SondeResult<Vec<Record>> {
    let url = Url::parse(url).unwrap();
    LinkedIn::default().read(&url, limit, site).await
}

const LOGIN: &str = "<html><body><form>Sign in</form></body></html>";

#[tokio::test]
async fn only_three_addresses_without_a_page_prove_that_there_is_none() {
    let at_once = |_: &str| false;
    let code = async |url: &str, site: Script| read(url, None, &site).await.unwrap_err().code;
    // The page asks for a login, and only the embedded one is missing.
    let embed = |url: &str| match url.contains("/embed/") {
        true => (404, String::new()),
        false => (200, LOGIN.to_owned()),
    };
    let got = code(post_url().as_str(), Script(embed, at_once)).await;
    assert_eq!(got, ErrorCode::LoginRequired);
    let nowhere = |_: &str| (404, String::new());
    // The search for the name of a number.
    let number = "https://www.linkedin.com/company/1035";
    let got = code(number, Script(nowhere, at_once)).await;
    assert_eq!(got, ErrorCode::LoginRequired);
    let school = "https://www.linkedin.com/school/x";
    let got = code(school, Script(nowhere, at_once)).await;
    assert_eq!(got, ErrorCode::NotFound);
    // The third address of a school is another one, not the first again.
    let as_company = |url: &str| match url.contains("/organization-guest/company/") {
        true => (200, LOGIN.to_owned()),
        false => (404, String::new()),
    };
    let got = code(school, Script(as_company, at_once)).await;
    assert_eq!(got, ErrorCode::LoginRequired);
}

/// The first post of the company, passed on from another one.
fn passed_on(html: &str) -> String {
    let own = "data-activity-urn=\"urn:li:activity:7542574946422579201\"";
    assert!(html.contains(own));
    let original = "data-featured-activity-urn=\"urn:li:activity:7540441598204186624\"";
    html.replacen(own, &format!("{own} {original}"), 1)
}

#[test]
fn a_repost_does_not_pass_for_the_original() {
    let counts = || Counts {
        shares: Some(1315),
        ..Counts::default()
    };
    // In a list it is of the day it was passed on, and the count is not its own.
    let mut listed = records(&passed_on(COMPANY)).remove(1);
    assert_eq!(listed.fields["kind"], "repost");
    assert_eq!(
        listed.published_date.as_deref(),
        Some("2026-12-26T13:00:01Z")
    );
    complete(&mut listed, &counts());
    assert_eq!(
        listed.fields["missing"],
        json!(["likes", "comments", "shares"])
    );
    assert_eq!(listed.fields["original_shares"], 1315);
    assert_eq!(
        (
            &listed.fields["original_likes"],
            &listed.fields["original_comments"]
        ),
        (&json!(136), &json!(27))
    );
    assert!(!listed.fields.contains_key("likes") && !listed.fields.contains_key("comments"));
    // Who quotes without a word has numbers of their own.
    let quote = &records(COMPANY)[4].fields;
    assert_eq!(
        (&quote["kind"], &quote["likes"]),
        (&json!("repost"), &json!(2))
    );
    // Its own page is no different: what is the original's is called so, and the rest is missing.
    let line = "<p class=\"main-feed-activity-card__header\">\
                <a href=\"https://www.linkedin.com/company/partner?trk=x\">Partner GmbH</a> \
                reposted this </p>";
    let tag = "data-id=\"main-feed-card\">";
    let on_its_page = |html: &str| {
        let html = html.replacen(tag, &format!("{tag}{line}"), 1);
        let mut own = records(&html).remove(0);
        complete(&mut own, &counts());
        assert_eq!(own.fields["kind"], "repost");
        assert_eq!(own.fields["author"], "Partner GmbH");
        assert_eq!(own.fields["handle"], "partner");
        assert_eq!(own.fields["original_author"], "Example");
        assert_eq!(
            own.fields["original_author_url"],
            "https://www.linkedin.com/company/example"
        );
        // The number in the address is that of the repost, and says when it was made.
        assert_eq!(own.published_date, born("7542574946422579201"));
        for (key, number) in [("likes", 138), ("comments", 27), ("shares", 1315)] {
            assert!(!own.fields.contains_key(key));
            assert_eq!(own.fields[&format!("original_{key}")], number);
        }
        assert_eq!(
            own.fields["missing"],
            json!(["likes", "comments", "shares"])
        );
        assert!(own.cut);
        own.fields
    };
    let own = on_its_page(&passed_on(POST));
    assert_eq!(
        own["original_url"],
        "https://www.linkedin.com/feed/update/urn:li:activity:7540441598204186624"
    );
    assert_eq!(
        own["original_published_date"].as_str(),
        born("7540441598204186624").as_deref()
    );
    // Neither its text decides whose numbers they are, nor the date in the data when it was made.
    let like_a_quote = passed_on(POST)
        .replace("An invented post.", "&gt; Example: An invented post.")
        .replacen("2026-12-26T13:00:01.492Z", "2026-12-20T17:35:51.000Z", 1);
    let own = on_its_page(&like_a_quote);
    assert!(own["original_likes"] == 138 && like_a_quote.contains("2026-12-20"));
    // Between two pages of one owner only the line above says so.
    let older = format!("data-attributed-urn=\"urn:li:ugcPost:7536068661476913153\" {tag}");
    let planned = POST.replacen(tag, &older, 1);
    assert_ne!(planned, POST);
    assert_eq!(records(&planned)[0], records(POST)[0]);
    let own = on_its_page(&planned);
    assert_eq!(
        own["original_published_date"].as_str(),
        born("7536068661476913153").as_deref()
    );
    // The address on the page of a person is the original's, so nobody knows when.
    let person = records(include_str!("../fixtures/linkedin_person.html"));
    assert_eq!(person[3].published_date, None);
    assert_eq!(
        person[3].fields["missing"],
        json!(["likes", "comments", "published_date"])
    );
    assert_eq!(person[3].fields["original_likes"], 8404);
    assert_eq!(person[3].fields["original_url"], person[3].url);
}

#[test]
fn a_card_without_numbers_does_not_undo_those_of_the_data() {
    let bare = POST
        .replace("data-num-reactions=\"138\"", "")
        .replace("data-num-comments=\"27\"", "");
    let own = records(&bare).remove(0).fields;
    assert_eq!((&own["likes"], &own["comments"]), (&json!(138), &json!(27)));
}

#[test]
fn the_start_of_a_text_is_not_the_text() {
    let shown = "__commentary\">An invented post.</p>";
    assert!(POST.contains(shown));
    let start = POST.replace(shown, "__commentary\">An invented… see more</p>");
    let own = records(&start).remove(0);
    assert_eq!(own.text, "An invented post.");
    assert!(!own.fields.contains_key("missing"));
    // Nothing else has the whole.
    let (_, card) = start.split_once("<article").unwrap();
    let own = super::card(&format!("href=\"x\" {card}"), None, "").unwrap();
    assert_eq!(own.text, "An invented");
    assert_eq!(own.fields["missing"], json!(["text"]));
    assert_eq!(preview("I want to see more"), None);
}

#[tokio::test]
async fn a_list_that_ends_at_a_login_is_not_whole() {
    let url = "https://www.linkedin.com/company/example";
    let to_login = |url: &str| match url.contains("paginationStart") {
        true => (200, LOGIN.to_owned()),
        false => (200, COMPANY.to_owned()),
    };
    let site = Script(to_login, |_| false);
    assert!(read(url, Some(20), &site).await.unwrap()[0].cut);
    // As many as were asked for, or no more to come.
    assert!(!read(url, Some(2), &site).await.unwrap()[0].cut);
    let to_end = |url: &str| match url.contains("paginationStart") {
        true => (200, "<!DOCTYPE html>".to_owned()),
        false => (200, COMPANY.to_owned()),
    };
    let site = Script(to_end, |_| false);
    assert!(!read(url, Some(20), &site).await.unwrap()[0].cut);
}

#[tokio::test(start_paused = true)]
async fn what_comes_late_does_not_cost_the_list() {
    let url = "https://www.linkedin.com/company/example";
    let site = |_: &str| (200, COMPANY.to_owned());
    for late in [
        |url: &str| url.contains("/feed/update/"),
        |url: &str| url.contains("/feed/update/") || url.contains("paginationStart"),
    ] {
        let start = tokio::time::Instant::now();
        let got = read(url, Some(20), &Script(site, late)).await.unwrap();
        assert!(start.elapsed() < Duration::from_secs(15));
        assert!(got.len() >= 5);
        let unsaid = |p: &Record| {
            let all = p.fields["missing"].as_array().unwrap();
            all.contains(&json!("shares"))
        };
        assert!(got[1..].iter().all(unsaid));
    }
}

#[tokio::test]
async fn replies_go_to_the_comment_of_that_author_and_time() {
    // As many cards as comments, but the first card is somebody else's.
    let other = POST.replacen("Ada Example\n</a>", "Eve Example\n</a>", 1);
    assert_ne!(other, POST);
    let read = async |classic: String| {
        let reader = LinkedIn::default();
        for (design, cookie) in [(Design::Classic, "classic"), (Design::App, "app")] {
            reader.visitors.keep(design, cookie).await;
        }
        let site = Two(classic);
        reader.read(&post_url(), None, &site).await.unwrap()
    };
    assert_eq!(read(POST.to_owned()).await[1].fields["replies"], 11);
    let got = read(other).await;
    assert_eq!(got[1].fields["missing"], json!(["replies"]));
}

/// The classic page to one visitor, the app to the other.
struct Two(String);

#[async_trait]
impl Fetcher for Two {
    async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
        let app = req
            .headers
            .get("cookie")
            .is_some_and(|c| c.contains("bcookie=app"));
        let app = app.then(|| include_str!("../fixtures/linkedin_app.html").to_owned());
        Site::answer(req.url, 200, app.unwrap_or_else(|| self.0.clone()))
    }
    fn classify(&self, _: u16, _: &HeaderList, _: &[u8]) -> ChallengeVerdict {
        ChallengeVerdict::default()
    }
}

#[test]
fn a_video_without_a_text_on_its_card_has_that_of_the_data() {
    let shown = "<p class=\"whitespace-pre-wrap\" \
                 data-test-id=\"main-feed-activity-card__commentary\">An invented post.</p>";
    assert!(POST.contains(shown));
    for card in ["", &shown.replace("An invented post.", " ")] {
        let own = records(&POST.replace(shown, card)).remove(0);
        assert_eq!(own.text, "An invented post.");
        assert_eq!(own.fields["media"][0]["type"], "video");
        assert!(!own.fields.contains_key("missing"));
    }
}

#[test]
fn the_card_knows_of_more_comments_than_the_data() {
    let count = "\"commentCount\": 27,";
    assert!(POST.contains(count));
    let own = records(&POST.replace(count, "")).remove(0);
    assert_eq!((&own.fields["comments"], own.cut), (&json!(27), true));
}

#[test]
fn a_card_leaves_out_a_zero_only_beside_the_other_number() {
    let first = |html: &str| records(html).remove(1).fields;
    let (likes, comments) = ("data-num-reactions=\"136\"", "data-num-comments=\"27\"");
    assert!(COMPANY.contains(likes) && COMPANY.contains(comments));
    let liked = COMPANY.replacen(comments, "", 1);
    let got = first(&liked);
    assert_eq!((&got["likes"], &got["comments"]), (&json!(136), &json!(0)));
    assert!(!got.contains_key("missing"));
    let got = first(&liked.replacen(likes, "", 1));
    assert_eq!(got["missing"], json!(["likes", "comments"]));
    assert!(!got.contains_key("likes") && !got.contains_key("comments"));
}

#[tokio::test]
async fn two_comments_of_one_second_share_no_count() {
    // The data has the comment twice, the page shows it once.
    let start = POST.find("\"comment\": [").unwrap() + "\"comment\": [".len();
    let end = start
        + POST[start..]
            .find("},\n  {\n   \"@type\": \"Comment\"")
            .unwrap()
        + 2;
    let one = &POST[start..end];
    assert!(one.contains("Ada Example"));
    let twice = format!("{}{one}{}", &POST[..start], &POST[start..]);
    let reader = LinkedIn::default();
    for (design, cookie) in [(Design::Classic, "classic"), (Design::App, "app")] {
        reader.visitors.keep(design, cookie).await;
    }
    let got = reader.read(&post_url(), None, &Two(twice)).await.unwrap();
    assert_eq!(got.len(), 4);
    for comment in &got[1..3] {
        assert_eq!(comment.fields["author"], "Ada Example");
        assert_eq!(comment.fields["missing"], json!(["replies"]));
    }
}

#[test]
fn a_number_nobody_can_read_is_not_zero() {
    for said in ["viele", "1.3K"] {
        let said = format!("data-num-comments=\"{said}\"");
        let odd = COMPANY.replacen("data-num-comments=\"27\"", &said, 1);
        assert_ne!(odd, COMPANY);
        let got = records(&odd).remove(1).fields;
        assert_eq!(
            (&got["likes"], &got["missing"]),
            (&json!(136), &json!(["comments"]))
        );
        assert!(!got.contains_key("comments"));
        // Nor does it make a zero of the one that is not there.
        let alone = odd.replacen("data-num-reactions=\"136\"", "", 1);
        let got = records(&alone).remove(1).fields;
        assert_eq!(got["missing"], json!(["likes", "comments"]));
        assert!(!got.contains_key("likes"));
    }
}

#[test]
fn the_larger_number_of_comments_counts_and_each_comment_once() {
    let count = |card: &str, data: &str| {
        let html = POST.replace(
            "data-num-comments=\"27\"",
            &format!("data-num-comments=\"{card}\""),
        );
        let html = html.replace("\"commentCount\": 27", &format!("\"commentCount\": {data}"));
        let own = records(&html).remove(0);
        (own.fields["comments"].as_u64().unwrap(), own.cut)
    };
    assert_eq!(count("1", "27"), (27, true));
    assert_eq!(count("27", "1"), (27, true));
    // Two are there.
    assert_eq!(count("2", "2"), (2, false));
    let mut twice = records(&POST.replace("27", "2"));
    twice.pop();
    let same = twice[1].clone();
    twice.push(same);
    assert!(lacks_comments(&twice));
}

#[test]
fn a_quote_without_words_on_its_card_has_those_of_the_data() {
    let quote_of = |quoted: &str, said: &str| {
        let shared = "<article data-test-id=\"feed-reshare-content\">\
             <a href=\"https://www.linkedin.com/company/partner?trk=x\" data-x=\"feed-actor-name\">\
             Partner GmbH</a><p data-test-id=\"feed-reshare-content__commentary\">We make parts.</p>\
             </article>"
            .replace("We make parts.", quoted);
        let (tag, by) = (
            "data-id=\"main-feed-card\">",
            "data-x=\"feed-actor-name\">Example</a>",
        );
        let html = format!(
            "<article {tag}<a href=\"https://www.linkedin.com/company/example?trk=x\" {by}{shared}"
        );
        let (_, html) = html.split_once("<article").unwrap();
        super::card(&format!("href=\"x\" {html}"), None, said).unwrap()
    };
    let quote = |said: &str| quote_of("We make parts.", said);
    // A quoted picture says nothing, so the words can only be those of the post itself.
    let own = quote_of("", "Our words, all of them.");
    assert!(
        own.text.starts_with("Our words, all of them."),
        "{}",
        own.text
    );
    assert_eq!(own.fields["kind"], "post");
    let own = quote("Our words, all of them.");
    assert_eq!(
        own.text,
        "Our words, all of them.\n\n> Partner GmbH: We make parts."
    );
    assert_eq!(own.fields["kind"], "post");
    // The data has only the quoted one: nothing was said.
    let own = quote("We make parts.");
    assert_eq!(
        (&*own.text, &own.fields["kind"]),
        ("> Partner GmbH: We make parts.", &json!("repost"))
    );
    let own = quote("Our words… see more");
    assert_eq!(own.fields["missing"][0], "likes");
    assert!(
        own.fields["missing"]
            .as_array()
            .unwrap()
            .contains(&json!("text"))
    );
}

#[test]
fn two_people_of_one_name_keep_their_own_addresses() {
    // Both comments are by an Ada Example, and the page shows them the other way round.
    let html = POST.replace("\"name\": \"Someone Else\"", "\"name\": \"Ada Example\"");
    assert_ne!(html, POST);
    let other = "<a class=\"comment__author\" href=\"https://de.linkedin.com/in/ada-the-other?trk=x\">\
                 Ada Example</a>";
    let start = html.find("<a class=\"link comment__author").unwrap();
    let html = format!("{}{other}{}", &html[..start], &html[start..]);
    let got = records(&html);
    assert_eq!(got[1].fields["handle"], "ada-example");
    assert!(!got[2].fields.contains_key("author_url"));
}

#[test]
fn a_name_alone_is_no_proof_when_the_times_differ() {
    let handle = |html: &str| records(html)[1].fields.get("handle").cloned();
    let (id, time) = (",7542574975000000001)", "\"2026-12-26T13:00:08.217Z\"");
    assert!(POST.contains(id) && POST.contains(time));
    let known = Some(json!("ada-example"));
    assert_eq!(handle(POST), known);
    // One of the two does not say when.
    assert_eq!(handle(&POST.replace(id, ")")), known);
    assert_eq!(handle(&POST.replace(time, "null")), known);
    let later = POST.replace(time, "\"2026-12-26T15:00:00.000Z\"");
    assert_eq!(handle(&later), None);
}

#[test]
fn more_pictures_than_can_be_counted_are_no_number() {
    let picture = "<li class=\"feed-images-content__list-item\"><img data-delayed-url=\"https://a.example/1\">";
    let more =
        "<div data-test-id=\"feed-images-content__overlay\"> +18446744073709551615 </div></li>";
    assert_eq!(images(&format!("{picture}{more}")), None);
}

/// Answers by address and remembers what was asked.
struct Log(fn(&str) -> (u16, String), Mutex<Vec<String>>);

#[async_trait]
impl Fetcher for Log {
    async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
        self.1.lock().unwrap().push(req.url.to_string());
        let (status, body) = self.0(req.url.as_str());
        Site::answer(req.url, status, body)
    }
    fn classify(&self, _: u16, _: &HeaderList, _: &[u8]) -> ChallengeVerdict {
        ChallengeVerdict::default()
    }
}

#[tokio::test]
async fn a_site_that_has_enough_is_not_asked_again() {
    let read = async |url: &str, limit, answer| {
        let site = Log(answer, Mutex::default());
        let url = Url::parse(url).unwrap();
        let got = LinkedIn::default().read(&url, limit, &site).await;
        (got, site.1.into_inner().unwrap())
    };
    let enough = |_: &str| (429, String::new());
    let company = "https://www.linkedin.com/company/example";
    // Neither the other addresses of a company nor the embedded page of a post.
    let (got, asked) = read(company, Some(20), enough).await;
    assert_eq!(got.unwrap_err().code, ErrorCode::RateLimited);
    assert_eq!(asked.len(), 1, "{asked:?}");
    let (got, asked) = read(post_url().as_str(), None, enough).await;
    assert_eq!(got.unwrap_err().code, ErrorCode::RateLimited);
    assert!(!asked.iter().any(|u| u.contains("/embed/")), "{asked:?}");
    // What came before stays. The page is not asked for twice, and no post for its count.
    let later = |url: &str| match url.contains("paginationStart") {
        true => (429, String::new()),
        false => (200, COMPANY.to_owned()),
    };
    let (got, asked) = read(company, Some(20), later).await;
    let got = got.unwrap();
    assert_eq!((got.len(), got[0].cut), (5, true));
    assert_eq!(got[0].fields["missing"], json!(["posts"]));
    assert_eq!(got[1].fields["missing"], json!(["shares"]));
    let twice = asked.iter().filter(|u| u.ends_with("paginationStart=10"));
    assert_eq!(twice.count(), 1, "{asked:?}");
    assert!(
        !asked.iter().any(|u| u.contains("/feed/update/")),
        "{asked:?}"
    );
}

#[tokio::test]
async fn one_lost_answer_does_not_end_the_search_but_a_refusal_does() {
    for (status, shares) in [(502, Some(1314)), (429, None)] {
        let site = Post {
            fails: Some(status),
            ..Post::default()
        };
        let got = LinkedIn::default().read(&post_url(), None, &site).await;
        let shown = got.unwrap()[0].fields.get("shares").and_then(Value::as_u64);
        assert_eq!(shown, shares, "{status}");
    }
}

/// Every answer takes a second and is the classic page.
#[derive(Default)]
struct Slow(Mutex<usize>);

#[async_trait]
impl Fetcher for Slow {
    async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
        *self.0.lock().unwrap() += 1;
        tokio::time::sleep(Duration::from_secs(1)).await;
        Site::answer(req.url, 200, POST.to_owned())
    }
    fn classify(&self, _: u16, _: &HeaderList, _: &[u8]) -> ChallengeVerdict {
        ChallengeVerdict::default()
    }
}

#[tokio::test(start_paused = true)]
async fn a_search_ends_when_another_page_of_the_read_is_refused() {
    let asked = async |refused_after: Option<u64>, budget: Budget| {
        let (site, reader, url) = (Slow::default(), LinkedIn::default(), post_url());
        let search = reader.visitors.page(&url, Design::App, &budget, &site);
        let other = budget.step(async {
            tokio::time::sleep(Duration::from_millis(refused_after.unwrap_or(0))).await;
            match refused_after {
                Some(_) => Err(SondeError::slow_down(Duration::from_secs(30))),
                None => Ok(()),
            }
        });
        let (found, _) = tokio::join!(search, other);
        (found.unwrap_err().code, site.0.into_inner().unwrap())
    };
    let long = || Budget::new(Duration::from_secs(60));
    assert_eq!(asked(None, long()).await, (ErrorCode::UpstreamFailed, 24));
    // Four are on the way already when the other page is refused, and four came before.
    let got = asked(Some(1_500), long()).await;
    assert_eq!(got, (ErrorCode::RateLimited, 8));
    // Nor is anything asked when the time is over.
    let got = asked(None, Budget::new(Duration::ZERO)).await;
    assert_eq!(got, (ErrorCode::Timeout, 0));
}

#[test]
fn a_picture_comes_in_its_widest_form() {
    let at = "https://media.licdn.com/dms/image/v2";
    let picture = |name: &str| {
        format!(
            "<li class=\"feed-images-content__list-item\"> <img \
             data-delayed-url=\"{at}/{name}/feedshare-shrink_800/B4Ag-/0/17?e=1&amp;t=x\">"
        )
    };
    let shown =
        "<p class=\"whitespace-pre-wrap\" data-test-id=\"main-feed-activity-card__commentary\">";
    let (before, after) = POST.split_once(shown).unwrap();
    let cards = format!("{}{}{shown}", picture("D4a"), picture("D4b"));
    let classic = format!("{before}{cards}{after}");
    let app = include_str!("../fixtures/linkedin_app.html");
    let state = format!(
        r#"[ '{{"rootUrl":"{at}/D4a/feedshare-","imageRenditions":[{{"width":800,"suffixUrl":"shrink_800/B4Ag-/0/18?e=1&t=y"}},{{"width":1280,"suffixUrl":"shrink_1280/B4AI-/0/17?e=1&t=z"}}]}}"#
    );
    let app = app.replacen("[ '", &state, 1);
    let mut own = records(&classic).remove(0);
    complete(&mut own, &counts(&app, "7542574946422579201", &[]));
    let media = own.fields["media"].as_array().unwrap();
    let urls: Vec<_> = media.iter().filter(|m| m["type"] == "image").collect();
    assert_eq!(urls.len(), 2);
    assert_eq!(
        urls[0]["url"],
        format!("{at}/D4a/feedshare-shrink_1280/B4AI-/0/17?e=1&t=z")
    );
    // The app does not show the other one.
    assert_eq!(
        urls[1]["url"],
        format!("{at}/D4b/feedshare-shrink_800/B4Ag-/0/17?e=1&t=x")
    );
    assert_eq!(own.fields["shares"], 1314);
}

#[tokio::test]
async fn who_passed_a_post_on_is_named_in_the_head_when_the_card_does_not() {
    // Such a page has no data, and its card shows only the original.
    let number = "7542574946422579201";
    let read = async |title: &str, number: &str| {
        let (_, card) = POST.split_once("<article").unwrap();
        let head = format!(
            "<meta property=\"og:title\" content=\"{title}\">\
             <meta property=\"og:url\" content=\"https://www.linkedin.com/posts/\
             partner_activity-{number}-aB1c\">"
        );
        let site = Two(passed_on(&format!("{head}<article{card}")));
        let reader = LinkedIn::default();
        for (design, cookie) in [(Design::Classic, "classic"), (Design::App, "app")] {
            reader.visitors.keep(design, cookie).await;
        }
        let got = reader.read(&post_url(), None, &site).await;
        got.unwrap().remove(0)
    };
    let title = "See Partner &amp; Sons’s activity on LinkedIn";
    let own = read(title, number).await;
    assert_eq!(own.title, "Partner & Sons: An invented post.");
    assert_eq!(
        (&own.fields["author"], &own.fields["handle"]),
        (&json!("Partner & Sons"), &json!("partner"))
    );
    assert_eq!(own.fields["original_author"], "Example");
    assert_eq!(
        own.fields["missing"],
        json!(["likes", "comments", "shares"])
    );
    // Any other title names nobody, and neither does the head of the original.
    let empty = "See ’s activity on LinkedIn";
    let original = "7540441598204186624";
    for (title, number) in [
        ("An invented post.", number),
        (empty, number),
        (title, original),
    ] {
        let own = read(title, number).await;
        assert!(!own.fields.contains_key("author") && !own.fields.contains_key("handle"));
        let missing = own.fields["missing"].as_array().unwrap();
        assert!(missing.contains(&json!("author")), "{missing:?}");
    }
}

#[test]
fn a_link_names_the_page_behind_the_redirect() {
    let link = |href: &str| {
        let card = format!("<a href=\"{href}\"><div data-test-id=\"article-content\">");
        media(&card)[0]["url"].clone()
    };
    let redirect = "https://www.linkedin.com/redir/redirect";
    let to = "https%3A%2F%2Fexample%2Ecom%2Fa%3Fb%3D1";
    assert_eq!(
        link(&format!("{redirect}?url={to}&amp;urlhash=x&amp;trk=y")),
        "https://example.com/a?b=1"
    );
    // Without a page to go to it stays what it was.
    for query in ["url=javascript%3Aa&amp;trk=y", "trk=y"] {
        assert_eq!(link(&format!("{redirect}?{query}")), redirect);
    }
    let own = "https://www.linkedin.com/pulse/tea";
    assert_eq!(link(&format!("{own}?trk=y")), own);
    let elsewhere = format!("https://example.com/redir/redirect?url={to}");
    assert_eq!(link(&elsewhere), elsewhere);
}
