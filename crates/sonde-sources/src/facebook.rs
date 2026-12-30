//! Public Facebook pages and their latest posts, from the data embedded in the page and in the
//! plugin that shows a page on other sites.

use crate::embedded::{
    find, first, headline, host, json_after, landed, meta, number, open, path, send, unix, upstream,
};
use crate::web::{self, fields, text as str_at};
use futures_util::join;
use serde_json::{Value, json};
use sonde_proto::{
    ErrorCode, FetchRequest, Fetcher, Record, SearchTopic, SondeError, SondeResult, Source, Url,
    async_trait,
};
use std::time::Duration;
use tokio::time::timeout;

/// A proxy that stalls must not cost the posts of the plugin.
const PATIENCE: Duration = Duration::from_secs(15);

/// Short, as some pages always want a login, and nothing tells the two apart.
const PAUSE: Duration = Duration::from_secs(60);

pub(crate) struct Facebook;

/// Parts of the site that look like the name of a page.
const PARTS: [&str; 14] = [
    "ads",
    "events",
    "gaming",
    "groups",
    "hashtag",
    "help",
    "login",
    "marketplace",
    "pages",
    "photo",
    "policies",
    "reel",
    "search",
    "watch",
];

fn name(url: &Url) -> Option<&str> {
    let mut path = path(url).into_iter();
    let name = path
        .next()
        .filter(|_| matches!(host(url), "facebook.com" | "fb.com"))?;
    let page = path.next().is_none() && !name.ends_with(".php") && !PARTS.contains(&name);
    page.then_some(name)
}

fn read_page(html: &str, url: &Url) -> SondeResult<Vec<Record>> {
    let title = meta(html, "og:title");
    let data = json_after(html, "data-sjs>");
    // "Siemens, Munich. 1,719,038 followers · 1,680 talking about this. What it does."
    let about = meta(html, "og:description");
    // A login has none, while a page always does, in whatever language it tells its numbers.
    let login = SondeError::new(
        ErrorCode::LoginRequired,
        "Facebook shows this page only after a login",
    );
    if title.is_empty() {
        return Err(login);
    }
    let followers = about
        .split_once(" followers")
        .and_then(|(s, _)| s.split_whitespace().last())
        .and_then(number);
    let text = about
        .split_once("talking about this. ")
        .map_or("", |(_, text)| text);
    let text = if followers.is_none() { &about } else { text };
    let mut site = Value::Null;
    let mut lines = vec![text.to_owned()];
    for item in data.iter().flat_map(|d| find(d, "timeline_context_item")) {
        let label = ["title", "plaintext_title"].map(|k| str_at(first(item, k), "/text"));
        let label = label
            .into_iter()
            .find(|l| !l.is_empty())
            .unwrap_or_default();
        let kind = &item["timeline_context_list_item_type"];
        if kind == "INTRO_CARD_WEBSITE" && !label.contains("facebook.com") {
            site = label.into();
        }
        let line = format!("- {label}");
        if !label.is_empty() && !lines.contains(&line) {
            lines.push(line);
        }
    }
    let mut out = vec![Record {
        title: title.trim().to_owned(),
        url: url.to_string(),
        text: lines.join("\n"),
        fields: fields([("followers", followers.into()), ("website", site)]),
        ..Record::default()
    }];
    for story in data.iter().flat_map(|d| find(d, "comet_sections")) {
        let text = find(story, "message")
            .into_iter()
            .map(|m| str_at(m, "/text"));
        let Some(text) = text.into_iter().find(|t| !t.is_empty()) else {
            continue;
        };
        if out.iter().any(|r| r.text == text) {
            continue;
        }
        out.push(Record {
            topic: SearchTopic::Post,
            title: headline(text),
            url: find(story, "wwwURL")
                .into_iter()
                .chain(find(story, "url"))
                .filter_map(Value::as_str)
                .find(|u| {
                    ["/posts/", "/reel/", "/videos/", "/photo"]
                        .iter()
                        .any(|p| u.contains(p))
                })
                .unwrap_or(url.as_str())
                .to_owned(),
            text: text.to_owned(),
            published_date: unix(first(story, "creation_time")),
            fields: fields([
                ("author", title.trim().into()),
                ("author_url", url.as_str().into()),
            ]),
            ..Record::default()
        });
    }
    // "Log into Facebook", unless it is the name of a page that shows something.
    if title.to_lowercase().starts_with("log in") && followers.is_none() && out.len() == 1 {
        return Err(login);
    }
    Ok(out)
}

/// The newest posts with their counts, for a frame on another site. In English, because the
/// number of followers is in words.
async fn plugin(http: &dyn Fetcher, name: &str) -> SondeResult<Value> {
    let page = format!("https://www.facebook.com/{name}");
    let query = [
        ("href", &*page),
        ("tabs", "timeline"),
        ("width", "500"),
        ("height", "800"),
        ("locale", "en_US"),
    ];
    let url = web::with_query("https://www.facebook.com/plugins/page.php", &query)?;
    let mut req = FetchRequest::new(url);
    req.headers = [("Sec-Fetch-Dest", "iframe")].into_iter().collect();
    // The page itself does not need it.
    req.timeout_ms = 4_000;
    embedded(&send(http, req).await?).ok_or_else(|| upstream("the plugin shows no such page"))
}

fn embedded(html: &str) -> Option<Value> {
    let mut data = json_after(html, "\"props\":").into_iter();
    data.find(|d| d["pageName"].is_string())
}

/// Used when the page itself wants a login.
fn account(plugin: &Value, url: &Url) -> Record {
    let followers = number(str_at(plugin, "/followerCountFormatted"));
    Record {
        title: str_at(plugin, "/pageName").to_owned(),
        url: url.to_string(),
        text: str_at(plugin, "/pageDescription").trim().to_owned(),
        fields: fields([
            ("followers", followers.into()),
            ("category", str_at(plugin, "/pageCategory").into()),
            ("verified", plugin["isVerified"].clone()),
        ]),
        ..Record::default()
    }
}

/// The plugin does not tell the address of a post, so it has that of its page. Some pages have
/// only old posts there: one without a date is left out.
fn post(p: &Value, author: &str, url: &Url) -> Option<Record> {
    let shared = &p["attachedStory"];
    let (own, quoted) = (str_at(p, "/message"), str_at(shared, "/message"));
    let original = str_at(shared, "/actorName");
    let mut text = own.to_owned();
    if !quoted.is_empty() {
        text += &format!("\n\n> {original}: {}", quoted.trim().replace('\n', "\n> "));
    }
    let title = [own, quoted, author].map(headline);
    let photo = (p["attachmentType"] == "photo").then(|| &p["photoURL"]);
    let album = p["albumPhotoURLs"].as_array().into_iter().flatten();
    let images = photo.into_iter().chain(album).filter(|i| i.is_string());
    let images = images.map(|i| json!({ "type": "image", "url": i }));
    Some(Record {
        topic: SearchTopic::Post,
        title: title.into_iter().find(|t| !t.is_empty())?,
        url: url.to_string(),
        text: text.trim().to_owned(),
        published_date: Some(unix(&p["createdTime"])?),
        fields: fields([
            ("author", author.into()),
            ("author_url", url.as_str().into()),
            ("original_author", original.into()),
            ("likes", p["reactionCount"].clone()),
            ("comments", p["commentCount"].clone()),
            ("shares", p["shareCount"].clone()),
            ("media", images.collect::<Vec<_>>().into()),
        ]),
        ..Record::default()
    })
}

/// Joins the posts of the plugin to those of the page, which know their address, newest first.
fn add(out: &mut Vec<Record>, plugin: &Value, url: &Url) {
    let author = out[0].title.clone();
    let posts = plugin["timelinePosts"].as_array().into_iter().flatten();
    for new in posts.filter_map(|p| post(p, &author, url)) {
        let mut old = out.iter_mut();
        let same =
            |old: &Record| old.published_date == new.published_date && old.title == new.title;
        match old.find(|old| same(old)) {
            Some(same) => same.fields.extend(new.fields),
            None => out.push(new),
        }
    }
    out[1..].sort_by(|a, b| b.published_date.cmp(&a.published_date));
}

#[async_trait]
impl Source for Facebook {
    fn name(&self) -> &'static str {
        "facebook"
    }
    fn reads(&self, url: &Url) -> bool {
        name(url).is_some()
    }
    async fn read(
        &self,
        url: &Url,
        limit: Option<usize>,
        http: &dyn Fetcher,
    ) -> SondeResult<Vec<Record>> {
        let name = name(url).ok_or_else(|| SondeError::invalid("not a page"))?;
        let whole = async {
            let html = open(http, url.clone()).await;
            let direct = html.and_then(|html| read_page(&html, url));
            let site = web::url("https://www.facebook.com/")?;
            if !matches!(&direct, Err(e) if e.code == ErrorCode::LoginRequired) {
                if direct.is_ok() {
                    http.shown(&site);
                }
                return direct;
            }
            // After a few pages, Facebook asks an address for a login. One that never sees any is
            // not welcome, while others are.
            http.login(&site, PAUSE)?;
            let mut again = FetchRequest::new(url.clone());
            again.via_fallback = true;
            read_page(&landed(web::good(http.fetch(again).await?)?)?, url)
        };
        let (whole, plugin) = join!(timeout(PATIENCE, whole), plugin(http, name));
        let late = |_| Err(SondeError::timeout("page", PATIENCE.as_millis() as u64));
        let mut out = match (whole.unwrap_or_else(late), &plugin) {
            (Err(e), Ok(plugin)) if e.code != ErrorCode::NotFound => vec![account(plugin, url)],
            (whole, _) => whole?,
        };
        if !out[0].fields.contains_key("followers") {
            let count = plugin.as_ref().ok().map(|p| account(p, url));
            let count = count.and_then(|mut a| a.fields.remove("followers"));
            let told = count.map_or(("missing", json!(["followers"])), |n| ("followers", n));
            out[0].fields.insert(told.0.into(), told.1);
        }
        match &plugin {
            Ok(plugin) => add(&mut out, plugin, url),
            Err(e) => tracing::debug!(code = %e.code, "no plugin"),
        }
        // The plugin has five posts or more, unless the page has fewer.
        let posts = out.len() - 1;
        out[0].cut = posts >= 5 && limit > Some(posts);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sonde_proto::mock::MockRuntime;
    use sonde_proto::{ChallengeVerdict, FetchResponse, HeaderList, SondeRuntime};

    const PAGE: &str = include_str!("../fixtures/facebook.html");

    #[test]
    fn a_page_and_its_latest_post() {
        let url = Url::parse("https://www.facebook.com/example").unwrap();
        let got = read_page(PAGE, &url).unwrap();
        assert_eq!(got[0].title, "Example | Munich");
        assert_eq!(got[0].fields["followers"], 1_719_038);
        assert_eq!(got[0].fields["website"], "example.com");
        assert_eq!(
            got[0].text,
            "Makes examples.\n- Page · Industrial Company\n- example.com"
        );
        assert_eq!(got.len(), 2);
        assert_eq!(
            got[1].url,
            "https://www.facebook.com/reel/1744067533976152/"
        );
        let login = read_page("<title>Log in</title>", &url).unwrap_err();
        assert_eq!(login.code, ErrorCode::LoginRequired);
        assert!(!Facebook.reads(&Url::parse("https://www.facebook.com/groups").unwrap()));
    }

    const PLUGIN: &str = include_str!("../fixtures/facebook_plugin.html");

    #[test]
    fn the_plugin_adds_posts_and_counts() {
        let url = Url::parse("https://www.facebook.com/example").unwrap();
        let plugin = embedded(PLUGIN).unwrap();
        let mut got = read_page(PAGE, &url).unwrap();
        // The page knows the address of its post, and here its date too.
        add(&mut got, &plugin, &url);
        let day = |r: &Record| r.published_date.as_deref().unwrap_or_default()[..10].to_owned();
        let days: Vec<_> = got[1..].iter().map(day).collect();
        assert_eq!(days, ["2026-12-28", "2026-12-27", "2025-03-31"]);
        assert_eq!(got[1].text, "> Example Labs: One\n> \n> two");
        assert_eq!(got[1].fields["original_author"], "Example Labs");
        assert_eq!(
            got[2].url,
            "https://www.facebook.com/reel/1744067533976152/"
        );
        assert_eq!(got[2].fields["likes"], 104);
        // Neither an address nor a count is made up.
        assert_eq!(got[3].url, url.as_str());
        assert_eq!(got[3].title, "Example | Munich");
        assert!(!got[3].fields.contains_key("comments"));
        assert_eq!(got[3].fields["media"][0]["url"], "https://a.example/1.jpg");
    }

    #[test]
    fn the_plugin_stands_in_for_a_page_behind_a_login() {
        let url = Url::parse("https://www.facebook.com/example").unwrap();
        let got = account(&embedded(PLUGIN).unwrap(), &url);
        assert_eq!(
            (got.title.as_str(), got.text.as_str()),
            ("Example | Munich", "Makes “examples”.")
        );
        assert_eq!(got.fields["followers"], 1_700_000);
        assert!(embedded("<script>{\"props\":{}}</script>").is_none());
    }

    /// The plugin always answers. The page has this status, or wants a login and its proxy stalls.
    struct Site(MockRuntime, u16);

    #[async_trait]
    impl Fetcher for Site {
        async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
            if req.via_fallback {
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
            let plugin = req.url.path().starts_with("/plugins/");
            let mut got = self.0.fetcher().fetch(req).await?;
            got.status = if plugin { 200 } else { self.1 };
            got.body = if plugin { PLUGIN } else { "Log in" }.into();
            Ok(got)
        }
        fn classify(&self, _: u16, _: &HeaderList, _: &[u8]) -> ChallengeVerdict {
            ChallengeVerdict::default()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_plugin_survives_a_stalled_proxy_and_hides_no_missing_page() {
        let url = Url::parse("https://www.facebook.com/example").unwrap();
        let read = async |status| {
            let site = Site(MockRuntime::default(), status);
            Facebook.read(&url, Some(10), &site).await
        };
        let got = read(200).await.unwrap();
        // Three posts are all there are, so nothing is cut.
        assert_eq!((got.len(), got[0].cut), (4, false));
        assert_eq!(read(404).await.unwrap_err().code, ErrorCode::NotFound);
    }

    /// Shows this page, at the path where the request ended. Nobody may ask through the proxy.
    #[derive(Default)]
    struct Known {
        page: &'static str,
        end: &'static str,
        plugin: bool,
        told: std::sync::Mutex<Vec<&'static str>>,
    }

    #[async_trait]
    impl Fetcher for Known {
        async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
            assert!(!req.via_fallback);
            let plugin = req.url.path().starts_with("/plugins/");
            let mut got = MockRuntime::default().fetcher().fetch(req).await?;
            got.status = if plugin && !self.plugin { 500 } else { 200 };
            got.body = if plugin { PLUGIN } else { self.page }.into();
            got.final_url = got.final_url.join(self.end).unwrap();
            Ok(got)
        }
        fn classify(&self, _: u16, _: &HeaderList, _: &[u8]) -> ChallengeVerdict {
            ChallengeVerdict::default()
        }
        fn shown(&self, _: &Url) {
            self.told.lock().unwrap().push("shown");
        }
        fn login(&self, _: &Url, pause: Duration) -> SondeResult<()> {
            self.told.lock().unwrap().push("login");
            Err(SondeError::slow_down(pause))
        }
    }

    const ENGLISH: &str = r#"<meta property="og:title" content="Example"><meta property="og:description" content="Example. 9 followers · 1 talking about this. Tea.">"#;
    const TITLED: &str = r#"<meta property="og:title" content="Log in or sign up to view"><meta property="og:description" content="See posts, photos and more on Facebook.">"#;
    const GERMAN: &str = r#"<meta property="og:title" content="Example"><meta property="og:description" content="Example. 1,719,038 Follower · 1 Person spricht darüber. Tea.">"#;

    #[tokio::test]
    async fn a_login_after_pages_means_asked_too_often() {
        let url = Url::parse("https://www.facebook.com/example").unwrap();
        for (page, end, want) in [
            (ENGLISH, "", "shown"),
            (GERMAN, "", "shown"),
            ("Log in", "", "login"),
            (TITLED, "", "login"),
            (ENGLISH, "/login/?next=example", "login"),
        ] {
            let site = Known {
                page,
                end,
                ..Known::default()
            };
            let got = Facebook.read(&url, Some(0), &site).await;
            assert_eq!(*site.told.lock().unwrap(), [want]);
            match got {
                Ok(_) => assert_eq!(want, "shown"),
                Err(e) => assert_eq!((want, e.code), ("login", ErrorCode::RateLimited)),
            }
        }
    }

    #[test]
    fn a_page_may_be_named_like_the_login() {
        let url = Url::parse("https://www.facebook.com/example").unwrap();
        let named = ENGLISH.replacen("Example", "Log Into Nature", 1);
        assert_eq!(read_page(&named, &url).unwrap()[0].fields["followers"], 9);
        let post = r#"<script data-sjs>{"comet_sections":{"message":{"text":"Tea"}}}</script>"#;
        let posts = TITLED.to_owned() + post;
        assert_eq!(read_page(&posts, &url).unwrap().len(), 2);
    }

    /// Shows this address its login, and the proxy a page that ended there.
    struct Away;

    #[async_trait]
    impl Fetcher for Away {
        async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
            let (proxy, plugin) = (req.via_fallback, req.url.path().starts_with("/plugins/"));
            let mut got = MockRuntime::default().fetcher().fetch(req).await?;
            got.status = if plugin { 500 } else { 200 };
            got.body = if proxy { ENGLISH } else { "Log in" }.into();
            got.final_url = got.final_url.join("/login/?next=example").unwrap();
            Ok(got)
        }
        fn classify(&self, _: u16, _: &HeaderList, _: &[u8]) -> ChallengeVerdict {
            ChallengeVerdict::default()
        }
    }

    #[tokio::test]
    async fn a_login_at_the_proxy_is_not_a_page() {
        let url = Url::parse("https://www.facebook.com/example").unwrap();
        let got = Facebook.read(&url, Some(0), &Away).await;
        assert_eq!(got.unwrap_err().code, ErrorCode::LoginRequired);
    }

    #[tokio::test]
    async fn a_page_whose_numbers_are_unreadable_is_still_a_page() {
        let url = Url::parse("https://www.facebook.com/example").unwrap();
        // The count of the plugin is rounded, so it only stands in.
        for (page, plugin, count) in [
            (GERMAN, false, None),
            (GERMAN, true, Some(1_700_000)),
            (ENGLISH, true, Some(9)),
        ] {
            let site = Known {
                page,
                plugin,
                ..Known::default()
            };
            let got = Facebook.read(&url, Some(0), &site).await.unwrap();
            assert!(got[0].text.ends_with("Tea."));
            let fields = &got[0].fields;
            assert_eq!(fields.get("followers").and_then(Value::as_u64), count);
            let missing = count.is_none().then(|| json!(["followers"]));
            assert_eq!(fields.get("missing"), missing.as_ref());
        }
    }
}
