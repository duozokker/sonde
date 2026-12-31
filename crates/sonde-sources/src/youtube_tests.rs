use super::*;
use sonde_proto::{ChallengeVerdict, FetchResponse, HeaderList};

/// YouTube's interface with invented answers. The player says nothing without `proxy`.
struct Site {
    proxy: bool,
}

fn page_of(id: &str) -> Value {
    json!({ "currentVideoEndpoint":{"watchEndpoint":{"videoId":id}}, "contents": [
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
        "videoId": "aircAruvnKk",
        "more": first.then(||json!({"continuationItemRenderer":{"token":"more"}})),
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
            "pageHeaderViewModel":{"title":{"dynamicTextViewModel":{"text":{"content":"Example Channel",
                "attachmentRuns":[{"imageName":"CHECK_CIRCLE_FILLED"}]}}}},
            "showEngagementPanelEndpoint": { "token": "about" },
        },
        "metadata": { "channelMetadataRenderer": {
            "externalId":"UC1","title": "Example Channel", "description": "All about examples.",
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

/// The list of the channel's videos as YouTube shows it.
fn own_page(videos: &[(&str, &str)]) -> Value {
    let videos: Vec<_> = videos.iter().map(|(id, age)| lockup_of(id, age)).collect();
    json!({ "header": { "playlistHeaderRenderer": { "playlistId": "UULF1" } }, "contents": videos })
}

/// Longer than an excerpt.
const LONG: &str = "In full: The channel explains here at length what the video shows, who \
    helped to make it, which music is heard in it, where the pictures come from, when the next \
    one appears and where to write to when something in it is wrong. Below that stand the \
    chapters, the sources, the licence and a word of thanks to everybody who watched until \
    the very end.\n\nSecond paragraph.";

const FEED: &str = r#"<feed><yt:playlistId>UULF1</yt:playlistId><entry><yt:videoId>aaaaaaaaaa1</yt:videoId><title>As &amp; written</title>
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
        if asked["query"] == "week" {
            assert_eq!(asked["params"], "EgQIAxAB");
        }
        let body = match req.url.path().rsplit('/').next().unwrap() {
            "videos.xml" if req.url.query().unwrap().starts_with("channel_id=") => {
                "<feed><yt:channelId>1</yt:channelId><published>2007-08-22T17:34:43-07:00</published></feed>".into()
            }
            "videos.xml" => FEED.to_owned(),
            "captions" => r#"<timedtext><p t="1" d="2">All right</p></timedtext>"#.to_owned(),
            "resolve_url" if str_at(&asked,"/url").ends_with("/unresolved/videos") => "{}".to_string(),
            "resolve_url" if str_at(&asked,"/url").ends_with("/gone/videos") => {
                return Err(SondeError::not_found("channel", "gone"));
            }
            "resolve_url" => match str_at(&asked, "/url") {
                "https://www.youtube.com/@brand/videos" => json!({ "endpoint": { "urlEndpoint": {
                    "url": "https://www.youtube.com/user/brand/custom/videos" } } }),
                "https://www.youtube.com/user/brand/videos" | "https://www.youtube.com/@example/videos" => {
                    json!({ "endpoint": { "browseEndpoint": { "browseId": "UC1" } } })
                }
                other => panic!("{other}"),
            }.to_string(),
            "player" if !self.proxy => {
                json!({ "playabilityStatus": { "status": "LOGIN_REQUIRED", "reason": "not a bot" } }).to_string()
            }
            "player" if captions && id.ends_with("999") => json!({
                "playabilityStatus":{"status":"OK"}, "videoDetails":{"videoId":id}
            }).to_string(),
            "player" if captions && id.ends_with("555") => json!({
                "videoDetails":{"videoId":id},"captionTracks":[{"languageCode":"en","baseUrl":"https://www.youtube.com/incomplete?v=aaaaaaaa555"}]
            }).to_string(),
            "incomplete" => r#"<timedtext><p t="1">Only a part</p>"#.to_string(),
            "player" if captions && id.ends_with("000") => json!({
                "playabilityStatus":{"status":"OK"},"videoDetails":{"videoId":id},
                "captions":{"playerCaptionsTracklistRenderer":{"captionTracks":[]}}
            }).to_string(),
            "player" if captions => json!({ "videoDetails":{"videoId":id},"captionTracks": [
                { "languageCode": "en", "kind": "asr", "baseUrl": format!("https://www.youtube.com/captions?v={id}") },
            ] }).to_string(),
            "player" => json!({
                "microformat": { "playerMicroformatRenderer": {
                    "publishDate": match id {
                        "aaaaaaaaaa2" => "2026-12-22T20:00:02Z",
                        "searchhit01" => "2017-10-06T03:11:24Z",
                        "searchhit02" => "2017-10-06T03:11:25Z",
                        "searchhit03" => "2017-10-06T03:11:26Z",
                        "searchhit04" => "2017-10-06T03:11:27Z",
                        _ => "2017-10-05T20:11:25-07:00",
                    }, "likeCount": "576446", "viewCount": "25923",
                    "ownerProfileUrl": "http://www.youtube.com/@example",
                } },
                "videoDetails": { "videoId":id,"channelId":"UC1","title": "Original", "author": "Example Channel",
                    "shortDescription": LONG, "lengthSeconds": "1120", "isLiveContent": false },
            }).to_string(),
            "search" if asked["query"] == "dated" => {
                let last = match str_at(&asked,"/params") {
                    "EgIQAQ==" => 4,
                    "EgQIARAB" | "EgQIAhAB" => 1,
                    other => panic!("unexpected filter {other}"),
                };
                let hits: Vec<_> = (1..=last).map(|i| json!({"videoRenderer":{
                    "videoId":format!("searchhit0{i}"),"title":{"simpleText":"Found"}
                }})).collect();
                json!({"contents":{"twoColumnSearchResultsRenderer":{"hits":hits}}}).to_string()
            }
            "search" => json!({ "contents": { "twoColumnSearchResultsRenderer": { "videoRenderer": {
                "videoId": "aaaaaaaaaa1", "title": { "simpleText": "Found" },
                "detailedMetadataSnippets": [{ "snippetText": { "simpleText": "In fu…" } }],
            } } } }).to_string(),
            "next" if token.is_empty() && id.ends_with("000") => {
                let mut page = page_of(id);
                page["messageRenderer"] = json!({"text":{"runs":[{"text":"Comments are turned off. "},{"text":"Learn more"}]}});
                page.to_string()
            }
            "next" if token.is_empty() && id.ends_with("111") => {
                let mut page = page_of(id);
                page["engagementPanelSectionListRenderer"] = panel("1");
                page.to_string()
            }
            "next" if token == first_comments("aaaaaaaa111") => {
                json!({"countText":{"simpleText":"1 Comment"}}).to_string()
            }
            "next" if token == first_comments("aaaaaaaa000") || token == first_comments("aaaaaaaa999") => "{}".into(),
            "next" if token.is_empty() => page_of(id).to_string(),
            "next" if req.headers.get("X-Goog-FieldMask") == Some(COMMENT_COUNT) => {
                let decoded = STANDARD.decode(token).unwrap();
                let id = std::str::from_utf8(&decoded[4..15]).unwrap();
                json!({ "videoId":id,"countText": { "simpleText": "9,886 Comments" } }).to_string()
            }
            "next" => comment_page(token != "more").to_string(),
            "browse" if str_at(&asked, "/browseId").starts_with("VLUU") => {
                own_page(&[("aaaaaaaaaa1", "1 day ago"), ("aaaaaaaaaa2", "2 years ago")]).to_string()
            }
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
    assert_eq!(said["rounded"], json!(["followers"]));
    assert_eq!(got[1].fields["rounded"], json!(["likes"]));
    assert_eq!(said["automatic_captions"], true);
    assert_eq!(said["comments_end"], true);
    assert_eq!(
        got[0].text,
        format!("{LONG}\n\n## Chapters\n\n- 0:00 Introduction\n\n## Transcript\n\nAll right")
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
        (&said["duration_s"], &said["transcript"], &said["lang"]),
        (&json!(1120), &json!("en"), &json!("en"))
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
    assert_eq!(got[0].fields["channel_id"], "UC1");
    assert_eq!(got[3].published_date.as_deref(), Some("2017-10-05"));
}

#[tokio::test]
async fn a_channel_and_its_videos() {
    let got = read("https://www.youtube.com/@example", None, true).await;
    assert_eq!(got.len(), 3);
    let said = &got[0].fields;
    assert_eq!(said["rounded"], json!(["followers"]));
    assert!(!got[1].fields.contains_key("rounded"));
    assert_eq!(got[2].fields["rounded"], json!(["views"]));
    assert!(marked(&got[2], "missing", "description"));
    assert_eq!(
        (&said["followers"], &said["posts"]),
        (&json!(40_300), &json!(265))
    );
    assert_eq!(
        (&said["location"], &said["joined"]),
        (&json!("Germany"), &json!("2007-08-23T00:34:43Z"))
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
    let brand = read("https://www.youtube.com/@brand", Some(3), true).await;
    assert_eq!(brand, got);
    let day = read("https://www.youtube.com/@example", Some(3), false).await;
    assert_eq!(day[3].published_date.as_deref(), Some("2017-10-05"));
    assert_eq!(day[3].fields.get("age"), None);
}

#[tokio::test]
async fn basic_search_skips_counts_and_advanced_search_includes_them() {
    let req = SearchRequest::new("example");
    let got = YouTube.find(&req, &Site { proxy: true }).await.unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].text, LONG);
    assert!(!got[0].fields.contains_key("comments"));
    let mut req = req;
    req.search_depth = SearchDepth::Advanced;
    let got = YouTube.find(&req, &Site { proxy: true }).await.unwrap();
    assert_eq!(got[0].fields["comments"], 9886);
}

#[test]
fn only_the_front_page_leaves_the_address_of_a_brand() {
    for (address, plain) in [
        ("user/brand/custom", "user/brand"),
        ("user/brand/custom/videos", "user/brand/videos"),
        ("user/custombrand/custom", "user/custombrand"),
        ("c/custom/custom/shorts", "c/custom/shorts"),
        ("@custom/custom", "@custom"),
        ("user/custom", "user/custom"),
    ] {
        let full = |path: &str| format!("https://www.youtube.com/{path}");
        assert_eq!(plain_channel(&full(address)), full(plain));
    }
}

#[test]
fn the_first_comments_are_asked_for_like_the_page_does() {
    assert_eq!(
        first_comments("aircAruvnKk"),
        "Eg0SC2FpcmNBcnV2bktrGAYyJSIRIgthaXJjQXJ1dm5LazAAeAJCEGNvbW1lbnRzLXNlY3Rpb24="
    );

    assert_eq!(seconds("1:18446744073709551615"), None);
    assert_eq!((seconds("4:54"), seconds("LIVE")), (Some(294), None));
}

#[test]
fn captions_become_one_text() {
    let xml = r#"<timedtext format="3"><body><p t="1" d="2">All right,
in front</p><p t="3"></p><p t="4"><s>it&#39;s</s><s t="9"> long</s></p></body></timedtext>"#;
    assert_eq!(words(xml), "All right, in front it's long");
}

/// A player with these tracks, `*` before the automatic ones, and these audios.
fn player(tracks: &[&str], audios: &[&str], shown: Option<u64>, about: &str) -> Value {
    let name = |code: &str| match &code[..2] {
        "ar" => "Arabic",
        "de" => "German",
        "en" => "English",
        _ => "Spanish (Spain)",
    };
    let tracks = tracks.iter().map(|t| match t.strip_prefix('*') {
        Some(code) => {
            json!({ "languageCode": code, "kind": "asr", "name": { "simpleText": name(code) } })
        }
        None => json!({ "languageCode": t, "name": { "runs": [{ "text": name(t) }] } }),
    });
    let audio = |id: &&str| json!({ "audioTrackId": id, "defaultCaptionTrackIndex": shown });
    json!({
        "captions": { "playerCaptionsTracklistRenderer": {
            "captionTracks": tracks.collect::<Vec<_>>(),
            "audioTracks": audios.iter().map(audio).collect::<Vec<_>>(),
        } },
        "videoDetails": { "title": "Example", "shortDescription": about },
    })
}

#[test]
fn captions_are_in_the_language_of_the_video() {
    let picked = |tracks: &[&str], audios: &[&str], shown, about: &str| {
        let player = player(tracks, audios, shown, about);
        let (track, spoken) = pick(&player, None)?;
        let kind = if track["kind"] == "asr" { "*" } else { "" };
        Some((format!("{kind}{}", code(track)), spoken.map(str::to_owned)))
    };
    let is = |track: &str, spoken: &str| {
        let spoken = Some(spoken.to_owned()).filter(|s| !s.is_empty());
        Some((track.to_owned(), spoken))
    };
    // Dubbed by a machine, with automatic captions for each dub.
    let dubs = ["ar.10", "de-DE.10", "en-US.4"];
    let all = ["*ar", "*de", "en", "*en"];
    assert_eq!(picked(&all, &dubs, None, ""), is("en", "en-US"));
    assert_eq!(
        picked(&all[..2], &["en-US.10", "de-DE.4"], None, ""),
        is("*de", "de-DE")
    );
    // One audio: the automatic captions tell.
    assert_eq!(
        picked(&["ar", "en", "*de", "de-AT"], &[], Some(1), ""),
        is("de-AT", "de")
    );
    assert_eq!(
        picked(&["es", "es-ES", "*es-ES"], &[], None, ""),
        is("es-ES", "es-ES")
    );
    // Only people wrote captions, so nobody tells: the owner's words, then what YouTube shows.
    let about = "Una charla sobre cómo hablar en público: comunica, conecta y hazte recordar \
        con las palabras de siempre. Más en https://www.example.com/the/english/page #english";
    assert_eq!(
        picked(&["ar", "en", "es"], &[""], Some(1), about),
        is("es", "")
    );
    assert_eq!(picked(&["ar", "en"], &[""], Some(1), about), is("en", ""));
    assert_eq!(picked(&["ar", "en"], &[""], None, ""), is("ar", ""));
    // Nothing in the language of the video: what people wrote before what a machine heard.
    assert_eq!(picked(&["*ar", "de"], &["en.4"], None, ""), is("de", "en"));
    assert_eq!(
        picked(&["*ar", "*de"], &["en.4"], None, ""),
        is("*ar", "en")
    );
    assert_eq!(picked(&[], &[], None, ""), None);
    // The only automatic captions are of a dub, and nothing marks the original.
    let said = "How we built the largest machine in the world, and what we learned from it \
        after all these years of work.";
    let dubbed = |audio| picked(&["*de", "en"], &[audio], None, said);
    assert_eq!(dubbed("de-DE.10"), is("en", ""));
    assert_eq!(dubbed("de.3"), is("en", ""));
    assert_eq!(picked(&["*de"], &["de.10"], None, ""), is("*de", ""));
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

#[tokio::test]
async fn cutoff_is_inclusive_and_precedes_the_limit() {
    let mut req = SearchRequest::new("dated");
    req.max_results = 2;
    req.published_after = Some("2017-10-06T05:11:25+02:00".parse().unwrap());
    for (newest, ids) in [
        (false, ["searchhit02", "searchhit03"]),
        (true, ["searchhit04", "searchhit03"]),
    ] {
        req.newest_first = newest;
        let got = YouTube.find(&req, &Site { proxy: true }).await.unwrap();
        assert!(got.iter().map(|r| &r.url).eq(ids.map(watch).iter()));
    }
    // A day on its own cannot answer a question about a minute within that day.
    req.published_after = Some("2017-10-05T01:00:00Z".parse().unwrap());
    assert!(YouTube.find(&req, &Site { proxy: false }).await.is_err());
    let mut week = SearchRequest::new("week");
    week.time_range = Some(sonde_proto::TimeRange::Week);
    YouTube.find(&week, &Site { proxy: true }).await.unwrap();
}

#[tokio::test]
async fn no_count_is_not_zero_without_the_message_on_the_video() {
    let off = read("https://youtu.be/aaaaaaaa000", Some(3), true).await;
    assert_eq!(off[0].fields["comments"], 0);
    assert_eq!(off[0].fields["comments_disabled"], true);
    assert_eq!(off[0].fields["comments_end"], true);
    assert_eq!(off[0].fields["captions_available"], false);
    let unknown = read("https://youtu.be/aaaaaaaa999", Some(10), true).await;
    assert!(!unknown[0].fields.contains_key("comments_end"));
    assert_eq!(unknown[0].fields["missing"], json!(["comments"]));
    // As YouTube answers for a video that has none.
    assert_eq!(unknown[0].fields["captions_available"], false);
    let toolbar = json!({"likeCountNotliked":"Hidden"});
    let hidden = comment("id", &json!({"toolbar":toolbar}));
    assert!(!hidden.fields.contains_key("likes"));
    assert!(!hidden.fields.contains_key("replies"));
    let zero = comment("id", &json!({"toolbar":{"likeCountNotliked":" "}}));
    assert_eq!(zero.fields["likes"], 0);
}

#[test]
fn an_explicit_caption_preference_keeps_the_spoken_language() {
    let tracks = player(&["*en", "en", "*ja"], &["ja.4", "en.10"], None, "");
    let (picked, spoken) = pick(&tracks, Some("en")).unwrap();
    assert_eq!((code(picked), spoken), ("en", Some("ja")));
    assert_ne!(picked["kind"], "asr");
    let regional = player(&["*en", "en-US", "*ja"], &["ja.4", "en.10"], None, "");
    assert_eq!(code(pick(&regional, Some("en")).unwrap().0), "en-US");
    assert_eq!(code(pick(&tracks, Some("fr")).unwrap().0), "ja");
}

#[tokio::test]
async fn a_video_can_be_read_without_its_captions() {
    for (id, lang) in [
        ("aaaaaaaa111", true),
        ("aaaaaaaa555", false),
        ("aaaaaaaa000", false),
    ] {
        let got = read(
            &format!("https://youtu.be/{id}?cc_load_policy=0"),
            None,
            true,
        )
        .await;
        assert!(!got[0].text.contains("## Transcript"), "{id}");
        assert!(!got[0].fields.contains_key("transcript"));
        assert!(!marked(&got[0], "missing", "transcript"));
        assert_eq!(got[0].fields.contains_key("lang"), lang, "{id}");
    }
}

#[tokio::test]
async fn incomplete_captions_are_neither_a_transcript_nor_a_silent_video() {
    let got = read("https://youtu.be/aaaaaaaa555", None, true).await;
    assert!(!got[0].fields.contains_key("transcript"));
    assert!(!got[0].fields.contains_key("captions_available"));
    assert!(marked(&got[0], "missing", "transcript"));
}

#[tokio::test]
async fn failed_resolution_is_not_a_missing_channel() {
    for name in ["gone", "unresolved"] {
        let url = Url::parse(&format!("https://www.youtube.com/c/{name}")).unwrap();
        let site = Site { proxy: false };
        let err = YouTube.read(&url, None, &site).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::UpstreamFailed);
    }
}

fn panel(total: &str) -> Value {
    json!({
        "targetId":"engagement-panel-comments-section",
        "header":{"engagementPanelTitleHeaderRenderer":{"contextualInfo":{"runs":[{"text":total}]}}}
    })
}

#[tokio::test]
async fn a_panel_total_does_not_prove_that_the_comment_list_is_complete() {
    let got = read("https://youtu.be/aaaaaaaa111", Some(10), true).await;
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].fields["comments"], 1);
    assert!(got[0].cut);
    assert!(!got[0].fields.contains_key("comments_disabled"));
    assert!(!got[0].fields.contains_key("comments_end"));
    let mut list = vec![page_record("aaaaaaaa111"), page_record("aaaaaaaa000")];
    complete(&mut list, true, &HashSet::new(), &Site { proxy: true }).await;
    assert_eq!(list[0].fields["comments"], 1);
    assert_eq!(list[1].fields["comments_disabled"], true);
    assert_eq!(list[1].fields["comments"], 0);
    let rounded = json!({"engagementPanelSectionListRenderer":panel("46K")});
    let mut video = page_record("aaaaaaaa111");
    engagement(&mut video, panel_count(&rounded), false);
    assert_eq!(video.fields["comments"], 46_000);
    assert!(marked(&video, "rounded", "comments"));
    assert!(!marked(&video, "missing", "comments"));
}

fn page_record(id: &str) -> Record {
    video(id, &page_of(id)).unwrap()
}

#[derive(Default)]
struct SlowList {
    attempts: [std::sync::atomic::AtomicUsize; 4],
}

#[async_trait]
impl Fetcher for SlowList {
    async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
        use std::sync::atomic::Ordering::Relaxed;
        if req.headers.get("X-Goog-FieldMask") == Some(COMMENT_COUNT) {
            let body: Value = serde_json::from_str(req.body.as_ref().unwrap().expose()).unwrap();
            let token = str_at(&body, "/continuation");
            let index = (0..4)
                .find(|i| token == first_comments(&format!("aaaaaaaaaa{}", i + 1)))
                .unwrap();
            let attempt = self.attempts[index].fetch_add(1, Relaxed);
            if index == 3 && attempt == 0 {
                tokio::time::sleep(Duration::from_millis(800)).await;
            } else if attempt < index {
                tokio::time::sleep(Duration::from_secs(8)).await;
            }
        }
        let query = req.url.query().unwrap_or_default();
        if query.starts_with("playlist_id=") {
            tokio::time::sleep(Duration::from_secs(8)).await;
        }
        let channel = query.starts_with("channel_id=");
        let mut response = Site { proxy: false }.fetch(req).await?;
        if channel {
            response.body = FEED
                .replace("<feed>", "<feed><yt:channelId>1</yt:channelId>")
                .into_bytes()
                .into();
        }
        Ok(response)
    }

    fn classify(&self, _: u16, _: &HeaderList, _: &[u8]) -> ChallengeVerdict {
        ChallengeVerdict::default()
    }
}

#[tokio::test(start_paused = true)]
async fn only_missing_totals_are_retried_within_the_original_deadline() {
    let site = SlowList::default();
    let mut videos = ["aaaaaaaaaa1", "aaaaaaaaaa2", "aaaaaaaaaa3", "aaaaaaaaaa4"].map(page_record);
    let started = Instant::now();
    complete(&mut videos, true, &HashSet::new(), &site).await;
    assert!(started.elapsed() < Duration::from_millis(1210));
    assert_eq!(site.attempts.map(|n| n.into_inner()), [1, 2, 2, 2]);
    assert_eq!(videos[0].fields["comments"], 9886);
    assert_eq!(videos[1].fields["comments"], 9886);
    assert_eq!(videos[3].fields["comments"], 9886);
    assert!(!videos[2].fields.contains_key("comments"));
    assert!(
        videos[2].fields["missing"]
            .as_array()
            .unwrap()
            .contains(&json!("comments"))
    );
}

#[tokio::test(start_paused = true)]
async fn a_slow_playlist_can_use_the_matching_channel_feed_entry() {
    let site = SlowList::default();
    let url = Url::parse("https://www.youtube.com/@example/videos").unwrap();
    let started = Instant::now();
    let got = YouTube.read(&url, Some(1), &site).await.unwrap();
    assert!(started.elapsed() <= Duration::from_secs(2));
    assert!(marked(&got[0], "missing", "unchecked order"));
    assert_eq!(
        got[1].published_date.as_deref(),
        Some("2026-12-23T20:00:01Z")
    );
    assert_eq!(got[1].fields["comments"], 9886);
}

/// The feed of the channel's videos, in its order, and whose list it says it is.
struct Hidden {
    proxy: bool,
    list: &'static str,
    feed: &'static [(&'static str, &'static str, &'static str)],
    own: Value,
}

#[async_trait]
impl Fetcher for Hidden {
    async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
        let own = req.headers.get("X-Goog-FieldMask") == Some(OWN_WORDS);
        let feed = req.url.query().unwrap_or_default() == "playlist_id=UULF1";
        let body = req.body.as_ref().map_or("", |b| b.expose()).to_owned();
        let mut response = Site { proxy: self.proxy }.fetch(req).await?;
        if own {
            assert!(body.contains(r#""hl":"zu""#));
            if self.own.is_null() {
                tokio::time::sleep(Duration::from_secs(7)).await;
            }
            let own = json!({ "metadata": { "channelMetadataRenderer": self.own } });
            response.body = own.to_string().into_bytes().into();
        }
        if self.feed.is_empty() && body.contains(r#""continuation":"about""#) {
            let about = json!({"aboutChannelViewModel":{"videoCountText":"3 videos"}});
            response.body = about.to_string().into_bytes().into();
        }
        if feed {
            let entry = |(id, day, views): &(&str, &str, &str)| {
                let one = FEED.split_once("</yt:playlistId>").unwrap().1;
                one.replace("</feed>", "")
                    .replace("aaaaaaaaaa1", id)
                    .replace("12-23", day)
                    .replace("2401", views)
            };
            let all: String = self.feed.iter().map(entry).collect();
            let feed = format!(
                "<feed><yt:playlistId>{}</yt:playlistId>{all}</feed>",
                self.list
            );
            response.body = feed.into_bytes().into();
        }
        Ok(response)
    }

    fn classify(&self, _: u16, _: &HeaderList, _: &[u8]) -> ChallengeVerdict {
        ChallengeVerdict::default()
    }
}

const WITH_HIDDEN: &[(&str, &str, &str)] = &[
    ("premiere001", "12-24", "0"),
    ("hidden00000", "12-20", "7"),
    ("aaaaaaaaaa1", "12-21", "2401"),
    // The order counts, not the dates.
    ("hidden00001", "12-23", "7"),
    ("aaaaaaaaaa2", "12-22", "2401"),
];

async fn listed_with(site: Hidden, limit: usize) -> (Vec<Record>, Vec<String>) {
    let url = Url::parse("https://www.youtube.com/@example/videos").unwrap();
    let got = YouTube.read(&url, Some(limit), &site).await.unwrap();
    let ids = got[1..]
        .iter()
        .map(|r| r.url[r.url.len() - 11..].to_owned());
    let ids = ids.collect();
    (got, ids)
}

#[tokio::test]
async fn a_video_the_page_leaves_out_comes_from_the_feed_in_its_place() {
    let site = |list| Hidden {
        proxy: true,
        list,
        feed: WITH_HIDDEN,
        own: json!({ "externalId": "UC1", "title": "Exemple", "description": "Tout sur les exemples." }),
    };
    let (got, ids) = listed_with(site("UULF1"), 4).await;
    assert_eq!(
        ids,
        ["hidden00000", "aaaaaaaaaa1", "hidden00001", "aaaaaaaaaa2"]
    );
    assert_eq!(got[0].fields["description"], "Tout sur les exemples.");
    assert!(!got[0].fields.contains_key("missing"));
    let hidden = &got[3];
    assert_eq!(hidden.topic, SearchTopic::Post);
    assert_eq!(hidden.fields["kind"], "video");
    assert_eq!(hidden.fields["author"], "Exemple");
    assert_eq!(hidden.fields["comments"], 9886);
    assert!(hidden.fields.contains_key("duration_s"));
    let (_, ids) = listed_with(site("UULF1"), 2).await;
    assert_eq!(ids, ["hidden00000", "aaaaaaaaaa1"]);
    // The feed of another list, and one that shares nothing with the page.
    let (got, ids) = listed_with(site("UUSH1"), 2).await;
    assert_eq!(got[0].fields["missing"], json!(["unchecked order"]));
    assert_eq!(ids, ["aaaaaaaaaa1", "aaaaaaaaaa2"]);
    // Nor one that has them in another order.
    for feed in [
        &[("hidden00000", "12-20", "7")][..],
        &[
            ("aaaaaaaaaa2", "12-22", "7"),
            ("hidden00000", "12-20", "7"),
            ("aaaaaaaaaa1", "12-21", "7"),
        ][..],
    ] {
        let mut strange = site("UULF1");
        strange.feed = feed;
        let (got, ids) = listed_with(strange, 2).await;
        assert_eq!(got[0].fields["missing"], json!(["unchecked order"]));
        assert_eq!(ids, ["aaaaaaaaaa1", "aaaaaaaaaa2"]);
    }
}

#[tokio::test(start_paused = true)]
async fn a_channel_keeps_its_words_when_the_untranslated_ones_do_not_come() {
    for own in [
        Value::Null,
        json!({ "externalId": "UC1", "description": " " }),
        json!({ "externalId": "UC2", "title": "Other", "description": "Other" }),
        json!("text"),
    ] {
        let site = Hidden {
            proxy: true,
            list: "UULF1",
            feed: WITH_HIDDEN,
            own,
        };
        let started = Instant::now();
        let (got, _) = listed_with(site, 1).await;
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(got[0].title, "Example Channel");
        assert_eq!(got[0].fields["description"], "All about examples.");
        assert_eq!(got[0].fields["missing"], json!(["original text"]));
    }
}

#[tokio::test]
async fn words_only_the_page_gives_are_named_as_translated() {
    for proxy in [true, false] {
        let mut video = page_record("aaaaaaaaaa1");
        video.published_date = None;
        let mut list = [video];
        complete(&mut list, false, &HashSet::new(), &Site { proxy }).await;
        assert_eq!(list[0].fields.contains_key("missing"), !proxy);
        let url = Url::parse("https://www.youtube.com/watch?v=aircAruvnKk").unwrap();
        let got = YouTube.read(&url, Some(0), &Site { proxy }).await.unwrap();
        let missing = got[0].fields.get("missing");
        let named = missing.is_some_and(|m| m.to_string().contains("original text"));
        assert_eq!(named, !proxy);
    }
    // The player's title without its description.
    for about in [
        json!({ "title": "Own" }),
        json!({ "title": "Own", "shortDescription": "" }),
    ] {
        let mut video = page_record("aaaaaaaaaa1");
        translated(&mut video, &json!({ "videoDetails": about }));
        assert_eq!(video.fields["missing"], json!(["original text"]));
    }
    // Without a limit nobody asks the player. The feed dated the first one.
    let url = Url::parse("https://www.youtube.com/@example/videos").unwrap();
    let got = YouTube
        .read(&url, None, &Site { proxy: true })
        .await
        .unwrap();
    for video in &got[1..] {
        let named = video.fields.contains_key("missing");
        assert_eq!(named, video.published_date.is_none());
    }
    assert!(got[1..].iter().any(|v| v.published_date.is_none()));
}

#[tokio::test]
async fn a_channel_without_its_own_description_says_so() {
    let site = Hidden {
        proxy: true,
        list: "UULF1",
        feed: WITH_HIDDEN,
        own: json!({ "externalId": "UC1", "title": "Exemple" }),
    };
    let (got, _) = listed_with(site, 1).await;
    assert_eq!(got[0].title, "Exemple");
    assert_eq!(got[0].fields["missing"], json!(["original text"]));
}

#[test]
fn each_count_keeps_the_highest_one_seen() {
    let mut video = Record {
        fields: fields([("views", 10.into()), ("likes", 5.into())]),
        ..Record::default()
    };
    let newer = [
        ("views", 9.into()),
        ("likes", 6.into()),
        ("kind", "video".into()),
    ];
    update(&mut video, fields(newer));
    let now = [
        ("views", 10.into()),
        ("likes", 6.into()),
        ("kind", "video".into()),
    ];
    assert_eq!(video.fields, fields(now));
}

#[tokio::test]
async fn a_feed_behind_the_page_does_not_set_the_counts() {
    let site = |views, proxy| Hidden {
        proxy,
        list: "UULF1",
        feed: match views {
            "41" => &[("aaaaaaaaaa1", "12-23", "41")],
            _ => &[("aaaaaaaaaa1", "12-23", "2350")],
        },
        own: json!({}),
    };
    // The page says 2.4K.
    let (got, _) = listed_with(site("41", true), 1).await;
    let new = &got[1].fields;
    assert_eq!(
        (&new["views"], &new["likes"]),
        (&json!(25_923), &json!(576_446))
    );
    assert!(!new.contains_key("age"));
    assert_eq!(
        got[1].published_date.as_deref(),
        Some("2026-12-23T20:00:01Z")
    );
    assert_eq!(got[1].title, "As & written");
    // A mere profile asks nobody: the page's views, the feed's likes.
    let url = Url::parse("https://www.youtube.com/@example/videos").unwrap();
    let got = YouTube.read(&url, None, &site("41", true)).await.unwrap();
    let new = &got[1].fields;
    assert_eq!((&new["views"], &new["likes"]), (&json!(2400), &json!(12)));
    assert!(!new.contains_key("age"));
    // Without the player the video's page has them. The feed's time stays.
    let (got, _) = listed_with(site("41", false), 1).await;
    let new = &got[1].fields;
    assert_eq!(
        (&new["views"], &new["likes"]),
        (&json!(25_922), &json!(576_445))
    );
    assert_eq!(
        got[1].published_date.as_deref(),
        Some("2026-12-23T20:00:01Z")
    );
    assert_eq!(got[1].text, "Two\nlines");
    assert!(!new.contains_key("age"));
    let (got, _) = listed_with(site("2350", true), 1).await;
    let old = &got[1].fields;
    // The page rounds down: there are at least as many.
    assert_eq!(old["rounded"], json!(["views"]));
    assert_eq!((&old["views"], &old["likes"]), (&json!(2400), &json!(12)));
}

#[tokio::test(start_paused = true)]
async fn a_stalled_player_leaves_time_for_the_page_with_the_counts() {
    let mut video = page_record("aaaaaaaaaa1");
    video.published_date = Some("2026-12-23T20:00:01Z".into());
    video.fields.insert("likes".into(), 12.into());
    let stale = HashSet::from([video.url.clone()]);
    let mut list = [video];
    complete(&mut list, false, &stale, &Stalled(Site { proxy: true })).await;
    assert_eq!(list[0].fields["likes"], 576_445);
    assert_eq!(
        list[0].published_date.as_deref(),
        Some("2026-12-23T20:00:01Z")
    );
}

#[tokio::test]
async fn an_older_answer_does_not_lower_the_counts() {
    for proxy in [true, false] {
        let mut video = page_record("aaaaaaaaaa1");
        video.published_date = Some("2026-12-23T20:00:01Z".into());
        video.fields.insert("likes".into(), 700_000.into());
        video.fields.insert("views".into(), 27_000.into());
        let stale = HashSet::from([video.url.clone()]);
        let mut list = [video];
        complete(&mut list, false, &stale, &Site { proxy }).await;
        assert_eq!(list[0].fields["likes"], 700_000);
        assert_eq!(list[0].fields["views"], 27_000);
    }
}

/// Its player answers, but late.
struct Slow(Site);

#[async_trait]
impl Fetcher for Slow {
    async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
        if req.via_fallback {
            tokio::time::sleep(Duration::from_millis(3100)).await;
        }
        self.0.fetch(req).await
    }
    fn classify(&self, _: u16, _: &HeaderList, _: &[u8]) -> ChallengeVerdict {
        ChallengeVerdict::default()
    }
}

#[tokio::test(start_paused = true)]
async fn a_video_only_the_feed_named_waits_for_its_length() {
    let mut video = page_record("aaaaaaaaaa1");
    video.published_date = Some("2026-12-23T20:00:01Z".into());
    video.fields.remove("kind");
    video.fields.remove("duration_s");
    let mut list = [video];
    let slow = Slow(Site { proxy: true });
    complete(&mut list, false, &HashSet::new(), &slow).await;
    assert!(list[0].fields.contains_key("duration_s"));
}

#[tokio::test]
async fn a_refusing_player_leaves_the_counts_of_the_feed() {
    let mut video = page_record("aaaaaaaaaa1");
    video.published_date = Some("2026-12-23T20:00:01Z".into());
    video.fields.remove("kind");
    video.fields.insert("views".into(), 26_000.into());
    let mut list = [video];
    complete(&mut list, false, &HashSet::new(), &Site { proxy: false }).await;
    assert_eq!(list[0].fields["views"], 26_000);
}

#[test]
fn exact_labels_and_counts_replace_abbreviations() {
    let c = json!({"toolbar":{"likeCountNotliked":"2.1K","likeCountA11y":"2,135 likes","replyCount":"87"}});
    let got = comment("aaaaaaaaaa1", &c);
    assert_eq!(got.fields["likes"], 2135);
    assert_eq!(got.fields["replies"], 87);
    assert!(!got.fields.contains_key("rounded"));
    let c = json!({"toolbar":{"likeCountNotliked":"2K","likeCountA11y":"2 thousand likes","replyCount":"1.2K"}});
    let got = comment("aaaaaaaaaa1", &c);
    assert_eq!(got.fields["rounded"], json!(["likes", "replies"]));
    let mut data = channel_page();
    data["header"]["accessibilityLabel"] = json!("2,134 subscribers");
    let about = json!({"aboutChannelViewModel":{"subscriberCountText":"2.1K subscribers"}});
    let got = channel(&data, &about).unwrap();
    assert_eq!(got.fields["followers"], 2134);
    assert!(!got.fields.contains_key("rounded"));

    let mut video = page_record("aaaaaaaaaa1");
    put(&mut video, "views", count("3K views"));
    update(&mut video, fields([("views", 3000.into())]));
    assert_eq!(video.fields["rounded"], json!(["followers"]));
}

#[test]
fn a_channel_without_a_badge_differs_from_one_whose_badge_is_not_known() {
    let read = |title: Value| {
        let mut data = channel_page();
        data["header"]["pageHeaderViewModel"]["title"] = title;
        let got = channel(&data, &Value::Null).unwrap();
        let verified = got.fields.get("verified").and_then(Value::as_bool);
        assert_eq!(marked(&got, "missing", "verified"), verified.is_none());
        verified
    };
    let named = |runs: Value| json!({ "dynamicTextViewModel": { "text": { "content": "Example Channel", "attachmentRuns": runs } } });
    let icon = |name: &str| {
        json!({ "element": { "type": { "imageType": { "image": { "sources": [
            { "clientResource": { "imageName": name } }] } } } } })
    };
    for name in ["CHECK_CIRCLE_FILLED", "AUDIO_BADGE"] {
        assert_eq!(read(named(json!([icon(name)]))), Some(true));
        assert_eq!(read(named(json!([icon("OTHER"), icon(name)]))), Some(true));
    }
    assert_eq!(read(named(json!([]))), Some(false));
    assert_eq!(read(named(Value::Null)), Some(false));
    // An icon we do not know may be a badge, and another form of the title may hold it elsewhere.
    assert_eq!(read(named(json!([icon("OTHER")]))), None);
    let nameless = json!({ "dynamicTextViewModel": {} });
    for title in [
        json!({}),
        json!({ "simpleText": "Example Channel" }),
        nameless,
        Value::Null,
    ] {
        assert_eq!(read(title), None);
    }
}

#[test]
fn a_missing_description_differs_from_an_empty_one() {
    let mut data = channel_page();
    let meta = &mut data["metadata"]["channelMetadataRenderer"];
    meta.as_object_mut().unwrap().remove("description");
    let got = channel(&data, &Value::Null).unwrap();
    assert_eq!(got.fields["missing"], json!(["description"]));
    data["metadata"]["channelMetadataRenderer"]["description"] = json!("");
    let got = channel(&data, &Value::Null).unwrap();
    assert_eq!(got.fields["description"], "");
    assert!(!got.fields.contains_key("missing"));

    let mut page = page_of("aaaaaaaaaa1");
    page["contents"][1]["videoSecondaryInfoRenderer"]
        .as_object_mut()
        .unwrap()
        .remove("attributedDescription");
    let mut got = video("aaaaaaaaaa1", &page).unwrap();
    detail(&mut got, &json!({"videoDetails":{"title":"Title"}}));
    assert_eq!(got.fields["missing"], json!(["description"]));
    detail(&mut got, &json!({"videoDetails":{"shortDescription":""}}));
    assert!(!got.fields.contains_key("missing"));

    for tag in [
        "",
        "<media:description/>",
        "<media:description></media:description>",
    ] {
        let xml = FEED.replace("<media:description>Two\nlines</media:description>", tag);
        let got = feed(&xml);
        assert!(got[0].text.is_empty());
        assert_eq!(marked(&got[0], "missing", "description"), tag.is_empty());
    }
}

#[tokio::test]
async fn an_empty_playlist_needs_the_full_page_total() {
    for (list, limit, unchecked) in [("UULF1", 3, false), ("UULF1", 2, true), ("UUSH1", 3, true)] {
        let site = Hidden {
            proxy: true,
            list,
            feed: &[],
            own: json!({}),
        };
        let (got, _) = listed_with(site, limit).await;
        assert_eq!(marked(&got[0], "missing", "unchecked order"), unchecked);
    }
}

#[tokio::test]
async fn a_dated_video_can_still_have_only_a_translated_description() {
    let mut list = feed(&FEED.replace("<media:description>Two\nlines</media:description>", ""));
    let stale = HashSet::from([list[0].url.clone()]);
    complete(&mut list, false, &stale, &Site { proxy: false }).await;
    assert_eq!(list[0].text, "Short.");
    assert_eq!(
        list[0].fields.get("missing"),
        Some(&json!(["original text"]))
    );
}

#[tokio::test(start_paused = true)]
async fn channel_overlaps_about_with_video_completion() {
    struct TimedChannel;
    #[async_trait]
    impl Fetcher for TimedChannel {
        async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
            let body = req.body.as_ref().map_or("{}", |b| b.expose());
            if body.contains("\"about\"")
                || req.headers.get("X-Goog-FieldMask") == Some(COMMENT_COUNT)
            {
                tokio::time::sleep(Duration::from_millis(400)).await;
            }
            Site { proxy: true }.fetch(req).await
        }
        fn classify(&self, _: u16, _: &HeaderList, _: &[u8]) -> ChallengeVerdict {
            ChallengeVerdict::default()
        }
    }

    let url = Url::parse("https://www.youtube.com/@example/videos").unwrap();
    let started = Instant::now();
    let got = YouTube.read(&url, Some(2), &TimedChannel).await.unwrap();
    assert_eq!(got.len(), 3);
    assert_eq!(got[0].fields["followers"], 40_300);
    assert_eq!(got[1].fields["comments"], 9886);
    assert_eq!(got[1].fields["channel_id"], got[0].fields["channel_id"]);
    let missing = got[1]
        .fields
        .get("missing")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    assert!(
        !missing.contains(&json!("channel_id")),
        "missing must not name channel_id once it is filled in: {missing:?}"
    );
    assert!(
        started.elapsed() < Duration::from_millis(600),
        "about and complete should overlap: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn two_videos_in_the_same_gap_need_exact_times_to_decide_their_order() {
    // The page has 1, 2, 3. The playlist has 1, hidden, 3.
    for proxy in [false, true] {
        let site = Hidden {
            proxy,
            list: "UULF1",
            feed: &[
                ("aaaaaaaaaa1", "12-23", "2401"),
                ("hidden00000", "12-22", "7"),
                ("aaaaaaaaaa3", "12-21", "2401"),
            ],
            own: json!({}),
        };
        let (got, ids) = listed_with(site, 4).await;
        // The player dates 2 one second after the hidden upload. The page gives only a day.
        let mut expected = ["aaaaaaaaaa1", "hidden00000", "aaaaaaaaaa2", "aaaaaaaaaa3"];
        if proxy {
            expected.swap(1, 2);
        }
        assert_eq!(ids, expected);
        assert_eq!(marked(&got[0], "missing", "unchecked order"), !proxy);
    }
}

/// A channel whose own list says something else than its page and feed.
struct Ahead {
    list: Option<Value>,
    /// When the player says that `newvideo001` came.
    came: &'static str,
}

#[async_trait]
impl Fetcher for Ahead {
    async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
        let body = req.body.as_ref().map_or("{}", |b| b.expose());
        let asked: Value = serde_json::from_str(body).unwrap();
        let own = str_at(&asked, "/browseId") == "VLUULF1";
        let new =
            str_at(&asked, "/videoId") == "newvideo001" && req.url.path().ends_with("/player");
        let mut response = Site { proxy: true }.fetch(req).await?;
        if own {
            let list = self.list.as_ref();
            let list = list.ok_or_else(|| upstream("no list"))?;
            response.body = list.to_string().into_bytes().into();
        } else if new {
            let mut player: Value = serde_json::from_slice(&response.body).unwrap();
            let about = &mut player["microformat"]["playerMicroformatRenderer"];
            about["publishDate"] = self.came.into();
            about["viewCount"] = "0".into();
            response.body = player.to_string().into_bytes().into();
        }
        Ok(response)
    }
    fn classify(&self, _: u16, _: &HeaderList, _: &[u8]) -> ChallengeVerdict {
        ChallengeVerdict::default()
    }
}

async fn ahead(list: Option<Value>, came: &'static str, limit: usize) -> (Vec<String>, bool) {
    let url = Url::parse("https://www.youtube.com/@example/videos").unwrap();
    let site = Ahead { list, came };
    let got = YouTube.read(&url, Some(limit), &site).await.unwrap();
    let ids = got[1..]
        .iter()
        .map(|r| r.url[r.url.len() - 11..].to_owned());
    (ids.collect(), marked(&got[0], "missing", "unchecked order"))
}

#[tokio::test]
async fn a_video_that_neither_page_nor_feed_has_yet_comes_from_the_channels_own_list() {
    const NEW: &str = "2026-12-24T08:00:00Z";
    let (one, two) = (("aaaaaaaaaa1", "1 day ago"), ("aaaaaaaaaa2", "2 years ago"));
    let with = |new| Some(own_page(&[new, one, two]));
    // Nobody has seen it, so the list gives its age and no views.
    let mut fresh = with(("newvideo001", "1 minute ago"));
    let said = "/contents/0/lockupViewModel/metadata/lockupMetadataViewModel/metadata";
    *fresh.as_mut().unwrap().pointer_mut(said).unwrap() =
        json!([{ "text": { "content": "1 minute ago" } }]);
    let (ids, unchecked) = ahead(fresh, NEW, 2).await;
    assert_eq!(ids, ["newvideo001", "aaaaaaaaaa1"]);
    assert!(!unchecked);
    // One that is announced is not out yet.
    let mut soon = with(("newvideo001", "Premieres 12/31/26, 6:00 PM"));
    *soon.as_mut().unwrap().pointer_mut(said).unwrap() =
        json!([{ "text": { "content": "Premieres 12/31/26, 6:00 PM" } }]);
    let (ids, unchecked) = ahead(soon, NEW, 2).await;
    assert_eq!(ids, ["aaaaaaaaaa1", "aaaaaaaaaa2"]);
    assert!(!unchecked);
}

#[tokio::test]
async fn a_list_that_cannot_tell_what_is_newest_leaves_the_order_unchecked() {
    let one = ("aaaaaaaaaa1", "1 day ago");
    let two = ("aaaaaaaaaa2", "2 years ago");
    let new = ("newvideo001", "1 minute ago");
    let late = "2026-12-24T08:00:00Z";
    let mut other = own_page(&[one, two]);
    other["header"]["playlistHeaderRenderer"]["playlistId"] = "UULF2".into();
    for (list, came, unchecked) in [
        (Some(own_page(&[one, two])), late, false),
        // It is behind the page.
        (Some(own_page(&[two])), late, false),
        // It does not come, is another one, or shares nothing with the page.
        (None, late, true),
        (Some(other), late, true),
        (Some(own_page(&[new])), late, true),
        // Both have newer ones of their own, or its first one is old.
        (Some(own_page(&[new, two])), late, true),
        (
            Some(own_page(&[new, one, two])),
            "2020-01-01T08:00:00Z",
            true,
        ),
    ] {
        let said = format!("{list:?} {came}");
        assert_eq!(ahead(list, came, 2).await.1, unchecked, "{said}");
    }
}

async fn limited_gap(limit: usize) -> Vec<Record> {
    // The page and feed agree on the first video, but each has a different second one.
    let site = Hidden {
        proxy: false,
        list: "UULF1",
        feed: &[
            ("aaaaaaaaaa1", "12-23", "2401"),
            ("hidden00000", "12-22", "7"),
        ],
        own: json!({}),
    };
    listed_with(site, limit).await.0
}

#[tokio::test]
async fn a_gap_after_the_last_result_does_not_affect_the_list() {
    let got = limited_gap(1).await;
    assert_eq!(got.len(), 2);
    assert!(!marked(&got[0], "missing", "unchecked order"));
}

#[tokio::test]
async fn a_gap_across_the_limit_can_change_the_last_result() {
    let got = limited_gap(2).await;
    assert_eq!(got.len(), 3);
    assert!(marked(&got[0], "missing", "unchecked order"));
}

#[tokio::test]
async fn missing_names_time_when_exact_date_is_absent() {
    let has_time = |record: &Record| {
        record
            .fields
            .get("missing")
            .and_then(Value::as_array)
            .is_some_and(|m| m.contains(&json!("time")))
    };

    // Day-only fallback (player refused, watch page gives YYYY-MM-DD) names "time" in missing.
    for counted in [true, false] {
        let mut video = page_record("aaaaaaaaaa2");
        video.published_date = None;
        let mut list = [video];
        complete(&mut list, counted, &HashSet::new(), &Site { proxy: false }).await;
        assert_eq!(list[0].published_date.as_deref(), Some("2017-10-05"));
        assert!(
            has_time(&list[0]),
            "day-only fallback must name time in missing (counted={counted}): {:?}",
            list[0].fields.get("missing")
        );
    }

    // Exact timestamp present (player succeeded) does NOT name "time" in missing.
    let mut video = page_record("aaaaaaaaaa2");
    video.published_date = None;
    let mut list = [video];
    complete(&mut list, true, &HashSet::new(), &Site { proxy: true }).await;
    assert!(list[0].published_date.as_deref().unwrap().contains('T'));
    assert!(
        !has_time(&list[0]),
        "exact timestamp must not name time in missing: {:?}",
        list[0].fields.get("missing")
    );
}

#[tokio::test]
async fn channel_list_request_count_for_10_20_and_50() {
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    struct LargeChannel {
        proxy: bool,
        requests: AtomicUsize,
    }

    fn vid(i: usize) -> String {
        format!("vid000000{i:02}")
    }

    #[async_trait]
    impl Fetcher for LargeChannel {
        async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
            self.requests.fetch_add(1, Relaxed);
            let asked: Value =
                serde_json::from_str(req.body.as_ref().map_or("{}", |b| b.expose())).unwrap();
            let token = str_at(&asked, "/continuation");
            let id = str_at(&asked, "/videoId");
            let body = match req.url.path().rsplit('/').next().unwrap() {
                "resolve_url" => json!({ "endpoint": { "browseEndpoint": { "browseId": "UC1" } } })
                    .to_string(),
                "videos.xml" if req.url.query().unwrap_or_default().starts_with("channel_id=") => {
                    "<feed><yt:channelId>1</yt:channelId><published>2007-08-22T17:34:43-07:00</published></feed>"
                        .to_owned()
                }
                "videos.xml" => {
                    let entries: String = (1..=15)
                        .map(|i| {
                            format!(
                                "<entry><yt:videoId>{}</yt:videoId><title>Video {i}</title>\
                                 <published>2026-12-{:02}T20:00:01+00:00</published>\
                                 <media:description>Desc {i}</media:description>\
                                 <media:starRating count=\"12\" average=\"5.00\"/>\
                                 <media:statistics views=\"2400\"/></entry>",
                                vid(i),
                                25 - i,
                            )
                        })
                        .collect();
                    format!("<feed><yt:playlistId>UULF1</yt:playlistId>{entries}</feed>")
                }
                "browse" if token == "about" => json!({ "aboutChannelViewModel": {
                    "subscriberCountText": "40.3K subscribers",
                    "videoCountText": "55 videos",
                    "viewCountText": "1,000,000 views",
                    "joinedDateText": { "content": "Joined Aug 22, 2007" },
                } })
                .to_string(),
                "browse" if token == "grid-2" => {
                    let items: Vec<_> = (31..=55)
                        .map(|i| lockup_of(&vid(i), "2 months ago"))
                        .collect();
                    json!({ "continuationItems": items }).to_string()
                }
                "browse" => {
                    let mut items: Vec<_> = (1..=30)
                        .map(|i| lockup_of(&vid(i), "1 week ago"))
                        .collect();
                    items.push(json!({ "continuationItemRenderer": { "token": "grid-2" } }));
                    json!({
                        "header": {
                            "pageHeaderViewModel": { "title": { "imageName": "CHECK_CIRCLE_FILLED" } },
                            "showEngagementPanelEndpoint": { "token": "about" },
                        },
                        "metadata": { "channelMetadataRenderer": {
                            "externalId": "UC1",
                            "title": "Example Channel",
                            "description": "All about examples.",
                            "vanityChannelUrl": "http://www.youtube.com/@example",
                        } },
                        "tabs": [{ "tabRenderer": { "selected": true, "endpoint": {
                            "commandMetadata": { "webCommandMetadata": { "url": "/@example/videos" } }
                        } } }],
                        "richGridRenderer": { "contents": items },
                    })
                    .to_string()
                }
                "player" if !self.proxy => {
                    json!({ "playabilityStatus": { "status": "LOGIN_REQUIRED" } }).to_string()
                }
                "player" => json!({
                    "microformat": { "playerMicroformatRenderer": {
                        "publishDate": "2026-10-05T20:11:25Z",
                        "likeCount": "100",
                        "viewCount": "2400",
                        "ownerProfileUrl": "http://www.youtube.com/@example",
                    } },
                    "videoDetails": {
                        "videoId": id,
                        "channelId": "UC1",
                        "title": format!("Original {id}"),
                        "author": "Example Channel",
                        "shortDescription": "Desc",
                        "lengthSeconds": "300",
                        "isLiveContent": false,
                    },
                })
                .to_string(),
                "next" if !token.is_empty() => {
                    let v = (1..=55)
                        .map(vid)
                        .find(|v| first_comments(v) == token)
                        .unwrap();
                    let mut page = comment_page(true);
                    page["videoId"] = v.into();
                    page.to_string()
                }
                "next" => page_of(id).to_string(),
                other => panic!("unexpected endpoint {other}"),
            };
            Ok(FetchResponse {
                final_url: req.url,
                status: 200,
                headers: HeaderList::default(),
                body: body.into_bytes().into(),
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

    let url = Url::parse("https://www.youtube.com/@example/videos").unwrap();
    // One more than 0.5.3, the channel's own list:
    // base = 1 resolve_url + 2 browse(tab, list) + 2 feeds + 1 about + 1 own = 7 (+1 grid cont for 50).
    // + N comment counts + max(0, N-15) player (+ max(0, N-15) watch fallback when player refuses).
    for (proxy, expected) in [
        (true, [(10, 17), (20, 32), (50, 93)]),
        (false, [(10, 17), (20, 37), (50, 128)]),
    ] {
        for (limit, want) in expected {
            let site = LargeChannel {
                proxy,
                requests: AtomicUsize::new(0),
            };
            let got = YouTube.read(&url, Some(limit), &site).await.unwrap();
            assert_eq!(got.len(), limit + 1);
            assert_eq!(
                site.requests.load(Relaxed),
                want,
                "proxy={proxy} limit={limit}"
            );
        }
    }
}

#[tokio::test]
async fn about_counts_toward_enrichment_concurrency_limit() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    };
    use tokio::sync::Notify;

    struct ConcurrencyChannel {
        in_flight: AtomicUsize,
        peak: AtomicUsize,
        about_open: Arc<Notify>,
        release_about: Arc<Notify>,
        comments_started: AtomicUsize,
        seven_comments: Arc<Notify>,
        release_comments: Arc<Notify>,
        comments_released: AtomicBool,
    }

    fn vid(i: usize) -> String {
        format!("lim000000{i:02}")
    }

    #[async_trait]
    impl Fetcher for ConcurrencyChannel {
        async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
            let asked: Value =
                serde_json::from_str(req.body.as_ref().map_or("{}", |b| b.expose())).unwrap();
            let token = str_at(&asked, "/continuation");
            let endpoint = req.url.path().rsplit('/').next().unwrap();
            let is_about = endpoint == "browse" && token == "about";
            let is_comment =
                endpoint == "next" && req.headers.get("X-Goog-FieldMask") == Some(COMMENT_COUNT);

            if is_about || is_comment {
                let now = self.in_flight.fetch_add(1, SeqCst) + 1;
                self.peak.fetch_max(now, SeqCst);
            }

            if is_about {
                self.about_open.notify_one();
                self.release_about.notified().await;
            } else if is_comment {
                if self.comments_started.fetch_add(1, SeqCst) + 1 == AT_ONCE - 1 {
                    self.seven_comments.notify_one();
                }
                while !self.comments_released.load(SeqCst) {
                    self.release_comments.notified().await;
                }
            }

            let body = match endpoint {
                "resolve_url" => {
                    json!({ "endpoint": { "browseEndpoint": { "browseId": "UC1" } } }).to_string()
                }
                "videos.xml"
                    if req
                        .url
                        .query()
                        .unwrap_or_default()
                        .starts_with("channel_id=") =>
                {
                    "<feed><yt:channelId>1</yt:channelId></feed>".to_owned()
                }
                "videos.xml" => {
                    let entries: String = (1..=10)
                        .map(|i| {
                            format!(
                                "<entry><yt:videoId>{}</yt:videoId><title>V{i}</title>\
                                 <published>2026-12-{:02}T20:00:01+00:00</published>\
                                 <media:description>D{i}</media:description>\
                                 <media:starRating count=\"12\" average=\"5.00\"/>\
                                 <media:statistics views=\"2400\"/></entry>",
                                vid(i),
                                25 - i,
                            )
                        })
                        .collect();
                    format!("<feed><yt:playlistId>UULF1</yt:playlistId>{entries}</feed>")
                }
                "browse" if token == "about" => json!({ "aboutChannelViewModel": {
                    "subscriberCountText": "10K subscribers",
                    "videoCountText": "10 videos",
                } })
                .to_string(),
                "browse" => {
                    let items: Vec<_> =
                        (1..=10).map(|i| lockup_of(&vid(i), "1 week ago")).collect();
                    json!({
                        "header": {
                            "showEngagementPanelEndpoint": { "token": "about" },
                        },
                        "metadata": { "channelMetadataRenderer": {
                            "externalId": "UC1",
                            "title": "Example Channel",
                            "description": "All about examples.",
                            "vanityChannelUrl": "http://www.youtube.com/@example",
                        } },
                        "tabs": [{ "tabRenderer": { "selected": true, "endpoint": {
                            "commandMetadata": { "webCommandMetadata": { "url": "/@example/videos" } }
                        } } }],
                        "richGridRenderer": { "contents": items },
                    })
                    .to_string()
                }
                "next" => {
                    let v = (1..=10)
                        .map(vid)
                        .find(|v| first_comments(v) == token)
                        .unwrap();
                    let mut page = comment_page(true);
                    page["videoId"] = v.into();
                    page.to_string()
                }
                other => panic!("unexpected endpoint {other}"),
            };

            if is_about || is_comment {
                self.in_flight.fetch_sub(1, SeqCst);
            }

            Ok(FetchResponse {
                final_url: req.url,
                status: 200,
                headers: HeaderList::default(),
                body: body.into_bytes().into(),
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

    let site = Arc::new(ConcurrencyChannel {
        in_flight: AtomicUsize::new(0),
        peak: AtomicUsize::new(0),
        about_open: Arc::new(Notify::new()),
        release_about: Arc::new(Notify::new()),
        comments_started: AtomicUsize::new(0),
        seven_comments: Arc::new(Notify::new()),
        release_comments: Arc::new(Notify::new()),
        comments_released: AtomicBool::new(false),
    });
    let s = site.clone();
    let task = tokio::spawn(async move {
        let url = Url::parse("https://www.youtube.com/@example/videos").unwrap();
        YouTube.read(&url, Some(10), s.as_ref()).await.unwrap()
    });

    site.about_open.notified().await;
    site.seven_comments.notified().await;
    // Give any 8th enrichment task a chance to erroneously fire while About is still open.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        site.in_flight.load(SeqCst),
        AT_ONCE,
        "About + enrichment workers must never exceed AT_ONCE ({AT_ONCE})"
    );
    assert_eq!(
        site.peak.load(SeqCst),
        AT_ONCE,
        "peak concurrent requests (counting About) must stay <= {AT_ONCE}"
    );

    // Release About, then release comment requests so all 10 videos complete.
    site.release_about.notify_one();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(
        site.peak.load(SeqCst) <= AT_ONCE,
        "releasing About must not push peak above {AT_ONCE}"
    );
    site.comments_released.store(true, SeqCst);
    site.release_comments.notify_waiters();

    let got = task.await.unwrap();
    assert_eq!(got.len(), 11);
    assert!(
        site.peak.load(SeqCst) <= AT_ONCE,
        "overall peak must never exceed {AT_ONCE}, saw {}",
        site.peak.load(SeqCst)
    );
}
