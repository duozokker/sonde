use super::*;
use sonde_proto::{ChallengeVerdict, FetchResponse, HeaderList};

/// YouTube's interface with invented answers. The player says nothing without `proxy`.
struct Site {
    proxy: bool,
}

fn page_of(id: &str) -> Value {
    json!({ "contents": [
        { "videoPrimaryInfoRenderer": {
            "title": { "runs": [{ "text": format!("Translated {id}") }] },
            "viewCount": { "videoViewCountRenderer": { "viewCount": { "simpleText": "25,922 views" } } },
            "videoActions": { "accessibilityText": "like this video along with 576,445 other people" },
            "dateText": { "simpleText": "Oct 5, 2017" },
        } },
        { "videoSecondaryInfoRenderer": {
            "owner": { "videoOwnerRenderer": {
                "title": { "runs": [{ "text": "Example Channel" }] },
                "navigationEndpoint": { "browseEndpoint": { "canonicalBaseUrl": "/@example" } },
                "subscriberCountText": { "simpleText": "8.86M subscribers" },
            } },
            "attributedDescription": { "content": "Short." },
        } },
        { "macroMarkersListItemRenderer": {
            "title": { "simpleText": "Introduction" }, "timeDescription": { "simpleText": "0:00" },
        } },
    ] })
}

fn comment_page(first: bool) -> Value {
    let id = if first { "a" } else { "b" };
    let entity = json!({
        "properties": { "commentId": id, "content": { "content": "Invented." }, "publishedTime": "2 years ago" },
        "author": { "displayName": "@somebody" },
        "toolbar": { "likeCountNotliked": "2.1K", "replyCount": "" },
    });
    json!({
        "countText": { "runs": [{ "text": "9,886" }, { "text": " Comments" }] },
        "commentEntityPayload": entity,
        "token": if first { json!("more") } else { Value::Null },
    })
}

fn lockup_of(id: &str, age: &str) -> Value {
    json!({ "lockupViewModel": {
        "contentId": id,
        "contentImage": { "thumbnailBadgeViewModel": { "text": "1:04:54" } },
        "metadata": { "lockupMetadataViewModel": {
            "title": { "content": "Listed" },
            "metadata": [{ "text": { "content": "2.4K views" } }, { "text": { "content": age } }],
        } },
    } })
}

fn channel_page() -> Value {
    json!({
        "header": {
            "imageName": "CHECK_CIRCLE_FILLED",
            "showEngagementPanelEndpoint": { "token": "about" },
        },
        "metadata": { "channelMetadataRenderer": {
            "title": "Example Channel", "description": "All about examples.",
            "vanityChannelUrl": "http://www.youtube.com/@example",
        } },
        "tabs": [{ "tabRenderer": { "selected": true, "endpoint": {
            "commandMetadata": { "webCommandMetadata": { "url": "/@example/videos" } } } } }],
        "richGridRenderer": { "contents": [
            lockup_of("aaaaaaaaaa1", "1 day ago"),
            { "richShelfRenderer": lockup_of("aaaaaaaaaa9", "1 day ago") },
            lockup_of("aaaaaaaaaa2", "Streamed 2 years ago"),
            { "continuationItemRenderer": { "token": "page 2" } },
        ] },
    })
}

const FEED: &str = r#"<feed><entry><yt:videoId>aaaaaaaaaa1</yt:videoId><title>As &amp; written</title>
    <published>2026-12-23T20:00:01+00:00</published><media:description>Two
lines</media:description><media:starRating count="12" average="5.00"/>
    <media:statistics views="2401"/></entry></feed>"#;

#[async_trait]
impl Fetcher for Site {
    async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
        let asked = req.body.as_ref().map_or("{}", |b| b.expose());
        let asked: Value = serde_json::from_str(asked).unwrap();
        let token = str_at(&asked, "/continuation");
        let id = str_at(&asked, "/videoId");
        let captions = req.headers.get("X-Goog-FieldMask") == Some(CAPTIONS);
        assert_eq!(req.via_fallback, req.url.path().ends_with("/player"));
        let body = match req.url.path().rsplit('/').next().unwrap() {
            "videos.xml" => FEED.to_owned(),
            "captions" => r#"<p t="1" d="2">All right</p>"#.to_owned(),
            "resolve_url" => json!({ "endpoint": { "browseEndpoint": { "browseId": "UC1" } } }).to_string(),
            "player" if !self.proxy => {
                json!({ "playabilityStatus": { "status": "LOGIN_REQUIRED", "reason": "not a bot" } }).to_string()
            }
            "player" if captions => json!({ "captionTracks": [
                { "languageCode": "en", "kind": "asr", "baseUrl": "https://www.youtube.com/captions" },
            ] }).to_string(),
            "player" => json!({
                "microformat": { "playerMicroformatRenderer": {
                    "publishDate": "2017-10-05T20:11:25-07:00", "likeCount": "576446", "viewCount": "25923",
                    "ownerProfileUrl": "http://www.youtube.com/@example",
                } },
                "videoDetails": { "title": "Original", "author": "Example Channel",
                    "shortDescription": "In full.", "lengthSeconds": "1120", "isLiveContent": false },
            }).to_string(),
            "next" if token.is_empty() => page_of(id).to_string(),
            "next" if req.headers.get("X-Goog-FieldMask") == Some(COMMENT_COUNT) => {
                json!({ "countText": { "simpleText": "9,886 Comments" } }).to_string()
            }
            "next" => comment_page(token != "more").to_string(),
            "browse" => match token {
                "about" => json!({ "aboutChannelViewModel": {
                    "subscriberCountText": "40.3K subscribers", "videoCountText": "265 videos",
                    "viewCountText": "431,859 views", "country": "Germany",
                    "joinedDateText": { "content": "Joined Aug 22, 2007" },
                } }).to_string(),
                "page 2" => lockup_of("aaaaaaaaaa3", "3 years ago").to_string(),
                _ => channel_page().to_string(),
            },
            other => panic!("{other}"),
        };
        Ok(FetchResponse {
            final_url: req.url,
            status: 200,
            headers: HeaderList::default(),
            body: body.into(),
            truncated: false,
            redirects: Vec::new(),
            challenge: ChallengeVerdict::default(),
            elapsed_ms: 0,
        })
    }
    fn classify(&self, _: u16, _: &HeaderList, _: &[u8]) -> ChallengeVerdict {
        ChallengeVerdict::default()
    }
}

async fn read(url: &str, limit: Option<usize>, proxy: bool) -> Vec<Record> {
    let url = Url::parse(url).unwrap();
    YouTube.read(&url, limit, &Site { proxy }).await.unwrap()
}

#[tokio::test]
async fn a_video_with_transcript_and_comments() {
    let got = read("https://youtu.be/aircAruvnKk", Some(2), true).await;
    assert_eq!(got.len(), 3);
    let said = &got[0].fields;
    assert_eq!(got[0].title, "Original");
    assert_eq!(
        got[0].text,
        "In full.\n\n## Chapters\n\n- 0:00 Introduction\n\n## Transcript\n\nAll right"
    );
    assert_eq!(
        got[0].published_date.as_deref(),
        Some("2017-10-06T03:11:25Z")
    );
    assert_eq!(
        (&said["likes"], &said["comments"]),
        (&json!(576_446), &json!(9886))
    );
    assert_eq!(
        (&said["duration_s"], &said["transcript"]),
        (&json!(1120), &json!("en"))
    );
    assert_eq!(
        (&said["handle"], &said["followers"]),
        (&json!("example"), &json!(8_860_000))
    );
    assert_eq!(
        (&got[1].fields["likes"], &got[1].fields["replies"]),
        (&json!(2100), &json!(0))
    );
    assert_eq!(
        got[2].url,
        "https://www.youtube.com/watch?v=aircAruvnKk&lc=b"
    );
}

#[tokio::test]
async fn a_video_without_a_proxy() {
    let got = read("https://www.youtube.com/watch?v=aircAruvnKk", None, false).await;
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].published_date.as_deref(), Some("2017-10-05"));
    assert_eq!(
        (&got[0].fields["likes"], &got[0].fields["views"]),
        (&json!(576_445), &json!(25_922))
    );
    assert!(
        got[0]
            .text
            .ends_with("captions only to residential addresses."),
        "{}",
        got[0].text
    );
}

/// The proxy takes requests and never answers.
struct Stalled(Site);

#[async_trait]
impl Fetcher for Stalled {
    async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
        if req.via_fallback {
            tokio::time::sleep(Duration::from_millis(req.timeout_ms)).await;
            return Err(SondeError::timeout("fetch", req.timeout_ms));
        }
        self.0.fetch(req).await
    }
    fn classify(&self, _: u16, _: &HeaderList, _: &[u8]) -> ChallengeVerdict {
        ChallengeVerdict::default()
    }
}

#[tokio::test(start_paused = true)]
async fn a_stalled_proxy_costs_seconds_and_the_exact_time() {
    let site = Stalled(Site { proxy: true });
    let url = Url::parse("https://www.youtube.com/@example/videos").unwrap();
    let started = Instant::now();
    let got = YouTube.read(&url, Some(3), &site).await.unwrap();
    assert!(started.elapsed() <= PLAYERS + Duration::from_millis(10));
    assert_eq!(got.len(), 4);
    assert_eq!(got[3].published_date.as_deref(), Some("2017-10-05"));
}

#[tokio::test]
async fn a_channel_and_its_videos() {
    let got = read("https://www.youtube.com/@example", None, true).await;
    assert_eq!(got.len(), 3);
    let said = &got[0].fields;
    assert_eq!(
        (&said["followers"], &said["posts"]),
        (&json!(40_300), &json!(265))
    );
    assert_eq!(
        (&said["location"], &said["joined"]),
        (&json!("Germany"), &json!("2007-08-22"))
    );
    assert_eq!(
        (got[1].title.as_str(), got[1].text.as_str()),
        ("As & written", "Two\nlines")
    );
    assert_eq!(
        got[1].published_date.as_deref(),
        Some("2026-12-23T20:00:01Z")
    );
    assert_eq!(
        (&got[1].fields["views"], &got[1].fields["duration_s"]),
        (&json!(2401), &json!(3894))
    );
    assert_eq!(
        (&got[2].fields["age"], &got[2].fields["kind"]),
        (&json!("2 years ago"), &json!("live"))
    );

    let got = read("https://www.youtube.com/@example/videos", Some(3), true).await;
    assert_eq!(got.len(), 4);
    for video in &got[1..] {
        assert!(video.published_date.as_ref().unwrap().contains('T'));
        assert_eq!(video.fields["comments"], 9886);
    }
    assert_eq!(got[3].url, "https://www.youtube.com/watch?v=aaaaaaaaaa3");
    let day = read("https://www.youtube.com/@example", Some(3), false).await;
    assert_eq!(day[3].published_date.as_deref(), Some("2017-10-05"));
    assert_eq!(day[3].fields.get("age"), None);
}

#[test]
fn the_first_comments_are_asked_for_like_the_page_does() {
    assert_eq!(
        first_comments("aircAruvnKk"),
        "Eg0SC2FpcmNBcnV2bktrGAYyJSIRIgthaXJjQXJ1dm5LazAAeAJCEGNvbW1lbnRzLXNlY3Rpb24="
    );
    assert_eq!(filter(Some(TimeRange::Week)), "EgQIAxAB");
    assert_eq!((seconds("4:54"), seconds("LIVE")), (Some(294), None));
}

#[test]
fn captions_become_one_text() {
    let xml = r#"<timedtext format="3"><body><p t="1" d="2">All right,
in front</p><p t="3"></p><p t="4"><s>it&#39;s</s><s t="9"> long</s></p></body></timedtext>"#;
    assert_eq!(spoken(xml), "All right, in front it's long");
    let track = |lang: &str, kind: &str| json!({ "languageCode": lang, "kind": kind });
    let tracks = json!([track("ar", ""), track("en", "asr"), track("en", "")]);
    assert_eq!(pick(&tracks).unwrap(), &track("en", ""));
    assert_eq!(
        pick(&json!([track("en", "asr"), track("de", "")])).unwrap()["kind"],
        "asr"
    );
    assert!(pick(&json!([])).is_none());
}

#[test]
fn addresses_of_videos_and_channels() {
    let reads = |u: &str| YouTube.reads(&Url::parse(u).unwrap());
    for url in [
        "https://youtu.be/aircAruvnKk?t=3",
        "https://m.youtube.com/watch?app=x&v=aircAruvnKk",
        "https://www.youtube.com/shorts/tPEE9ZwTmy0",
        "https://www.youtube.com/@example/shorts",
        "https://www.youtube.com/channel/UC1",
        "https://www.youtube.com/hashtag/example",
        "https://www.youtube.com/playlist?list=PL1",
    ] {
        assert!(reads(url), "{url}");
    }
    assert!(!reads("https://www.youtube.com/feed/trending"));
    assert!(!reads("https://www.youtube.com/@example/community"));
}
