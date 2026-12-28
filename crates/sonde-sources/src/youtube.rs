//! YouTube videos with their transcript, channels, and video search.
//!
//! Everything but the captions comes from the data embedded in the page, which YouTube
//! also sends to datacenter addresses. The list of captions it does not, so that one
//! request takes the fallback proxy. Asking for it as the Android app is what
//! youtube-transcript-api does; see THIRD_PARTY.md.

use crate::embedded::{date, find, first, headline, host, json_after, number, page, path, send};
use crate::web::{self, fields, plain, text as str_at, with_query as link};
use serde_json::{Value, json};
use sonde_proto::{
    BrowserProfile, FetchRequest, Fetcher, HttpMethod, Record, SearchRequest, SearchTopic,
    Sensitive, SondeError, SondeResult, Source, Url, async_trait,
};

pub(crate) struct YouTube;

enum Target {
    Video(String),
    Channel(String),
}

fn target(url: &Url) -> Option<Target> {
    let path = path(url);
    let video = |id: &str| Some(Target::Video(id.to_owned()));
    match (host(url), &path[..]) {
        ("youtu.be", [id, ..]) => video(id),
        ("youtube.com", ["watch"]) => url
            .query_pairs()
            .find(|(k, _)| k == "v")
            .and_then(|(_, id)| video(&id)),
        ("youtube.com", ["shorts" | "live" | "embed", id, ..]) => video(id),
        ("youtube.com", [name, ..]) if name.starts_with('@') => {
            Some(Target::Channel((*name).to_owned()))
        }
        ("youtube.com", [kind @ ("channel" | "c" | "user"), name, ..]) => {
            Some(Target::Channel(format!("{kind}/{name}")))
        }
        _ => None,
    }
}

/// YouTube writes a label as `simpleText`, `content` or a list of `runs`.
fn label(value: &Value) -> String {
    let plain = [str_at(value, "/simpleText"), str_at(value, "/content")].concat();
    let runs = value["runs"].as_array().into_iter().flatten();
    plain + &runs.map(|run| str_at(run, "/text")).collect::<String>()
}

fn initial(html: &str) -> SondeResult<Value> {
    json_after(html, "ytInitialData")
        .into_iter()
        .next()
        .ok_or_else(|| crate::embedded::upstream("the page carries no data"))
}

fn video(id: &str, data: &Value, description: &str) -> SondeResult<Record> {
    let main = first(data, "videoPrimaryInfoRenderer");
    let title = label(&main["title"]);
    if title.is_empty() {
        return Err(SondeError::not_found("video", id));
    }
    let owner = first(data, "videoOwnerRenderer");
    let facts = first(data, "videoDescriptionHeaderRenderer");
    let fact = |name: &str| {
        let all = find(facts, "factoidRenderer");
        let fact = all.iter().find(|f| label(&f["label"]) == name)?;
        number(str_at(fact, "/accessibilityText"))
    };
    let mut text = match description {
        "" => label(first(data, "attributedDescription")),
        full => full.to_owned(),
    };
    let mut chapters: Vec<String> = Vec::new();
    for chapter in find(data, "macroMarkersListItemRenderer") {
        let line = format!(
            "- {} {}",
            label(&chapter["timeDescription"]),
            label(&chapter["title"])
        );
        if !chapters.contains(&line) {
            chapters.push(line);
        }
    }
    if !chapters.is_empty() {
        text += &format!("\n\n## Chapters\n\n{}", chapters.join("\n"));
    }
    let home = str_at(owner, "/navigationEndpoint/browseEndpoint/canonicalBaseUrl");
    Ok(Record {
        topic: SearchTopic::Post,
        title,
        url: format!("https://www.youtube.com/watch?v={id}"),
        text,
        published_date: date(&label(&facts["publishDate"])),
        fields: fields([
            ("author", label(&owner["title"]).into()),
            ("author_url", absolute(home).into()),
            (
                "followers",
                number(&label(&owner["subscriberCountText"])).into(),
            ),
            (
                "views",
                number(str_at(
                    first(data, "videoViewCountRenderer"),
                    "/originalViewCount",
                ))
                .into(),
            ),
            ("likes", fact("Likes").into()),
        ]),
        ..Record::default()
    })
}

fn absolute(path: &str) -> String {
    match path {
        "" => String::new(),
        path => format!("https://www.youtube.com{path}"),
    }
}

/// What only the player says.
struct Player {
    /// The page shortens the links in it.
    description: String,
    /// Language and text, made by people if there are any.
    captions: Option<(String, String)>,
}

async fn player(id: &str, http: &dyn Fetcher) -> SondeResult<Player> {
    let client = json!({ "clientName": "ANDROID", "clientVersion": "20.10.38" });
    let body = json!({ "context": { "client": client }, "videoId": id });
    let mut req = FetchRequest::new(link(
        "https://www.youtube.com/youtubei/v1/player",
        &[("prettyPrint", "false")],
    )?);
    req.method = HttpMethod::Post;
    req.profile = BrowserProfile::Raw;
    req.headers.push("Content-Type", "application/json");
    req.body = Some(Sensitive::new(body.to_string()));
    req.via_fallback = true;
    let answer: Value = serde_json::from_str(&send(http, req).await?)?;
    if str_at(&answer, "/playabilityStatus/status") == "LOGIN_REQUIRED" {
        return Err(crate::embedded::upstream("YouTube refuses this address"));
    }
    let captions = match pick(first(&answer, "captionTracks")) {
        Some(track) => {
            let text = page(http, web::url(str_at(track, "/baseUrl"))?).await?;
            Some((str_at(track, "/languageCode").to_owned(), spoken(&text)))
        }
        None => None,
    };
    Ok(Player {
        description: str_at(&answer, "/videoDetails/shortDescription").to_owned(),
        captions,
    })
}

/// The automatic captions tell which language is spoken. People wrote better ones.
fn pick(tracks: &Value) -> Option<&Value> {
    let tracks = tracks.as_array()?;
    let automatic = tracks.iter().find(|t| t["kind"] == "asr");
    let written = tracks.iter().find(|t| {
        t["kind"] != "asr" && automatic.is_none_or(|a| a["languageCode"] == t["languageCode"])
    });
    written.or(automatic).or(tracks.first())
}

/// `<p t="1200" d="2160">All right</p>` line by line, as one text.
fn spoken(captions: &str) -> String {
    let lines = captions.split("<p ").skip(1).filter_map(|p| {
        let line = p.split_once('>')?.1.split("</p>").next()?;
        let line = plain(line);
        (!line.is_empty()).then_some(line)
    });
    lines.collect::<Vec<_>>().join(" ")
}

fn channel(data: &Value) -> SondeResult<Vec<Record>> {
    let about = first(data, "channelMetadataRenderer");
    let name = str_at(about, "/title");
    if name.is_empty() {
        return Err(crate::embedded::upstream("the page describes no channel"));
    }
    let url = str_at(about, "/vanityChannelUrl").replace("http://", "https://");
    let header = &data["header"];
    // "40.3 thousand subscribers, 265 videos"
    let counts = find(header, "accessibilityLabel")
        .into_iter()
        .filter_map(Value::as_str)
        .find(|l| l.contains("subscriber"))
        .unwrap_or_default();
    let videos = counts.rsplit_once(", ").map_or("", |(_, videos)| videos);
    let mut out = vec![Record {
        title: name.to_owned(),
        url: url.clone(),
        text: str_at(about, "/description").to_owned(),
        fields: fields([
            ("followers", number(counts).into()),
            ("posts", number(videos).into()),
        ]),
        ..Record::default()
    }];
    for item in find(data, "lockupViewModel") {
        let id = str_at(item, "/contentId");
        let about = &item["metadata"]["lockupMetadataViewModel"];
        let title = label(&about["title"]);
        if id.len() != 11 || title.is_empty() {
            continue;
        }
        let labels = find(&about["metadata"], "accessibilityLabel");
        let said = |word: &str| {
            labels
                .iter()
                .filter_map(|l| l.as_str())
                .find(|l| l.contains(word))
        };
        out.push(Record {
            topic: SearchTopic::Post,
            title,
            url: format!("https://www.youtube.com/watch?v={id}"),
            fields: fields([
                ("author", name.into()),
                ("author_url", url.clone().into()),
                ("views", said("view").and_then(number).into()),
                ("age", said(" ago").into()),
            ]),
            ..Record::default()
        });
    }
    Ok(out)
}

fn results(data: &Value) -> Vec<Record> {
    let videos = find(data, "videoRenderer").into_iter();
    videos
        .map(|v| {
            let owner = &v["ownerText"];
            let home = str_at(
                owner,
                "/runs/0/navigationEndpoint/browseEndpoint/canonicalBaseUrl",
            );
            Record {
                topic: SearchTopic::Post,
                title: label(&v["title"]),
                url: format!("https://www.youtube.com/watch?v={}", str_at(v, "/videoId")),
                text: label(first(&v["detailedMetadataSnippets"], "snippetText")),
                fields: fields([
                    ("author", label(owner).into()),
                    ("author_url", absolute(home).into()),
                    ("views", number(&label(&v["viewCountText"])).into()),
                    ("age", label(&v["publishedTimeText"]).into()),
                ]),
                ..Record::default()
            }
        })
        .filter(|r| !headline(&r.title).is_empty())
        .collect()
}

#[async_trait]
impl Source for YouTube {
    fn name(&self) -> &'static str {
        "youtube"
    }
    fn topics(&self) -> &'static [SearchTopic] {
        &[SearchTopic::Post]
    }
    async fn find(&self, req: &SearchRequest, http: &dyn Fetcher) -> SondeResult<Vec<Record>> {
        let query = [("search_query", req.query.as_str()), ("hl", "en")];
        let url = link("https://www.youtube.com/results", &query)?;
        Ok(results(&initial(&page(http, url).await?)?))
    }
    fn reads(&self, url: &Url) -> bool {
        target(url).is_some()
    }
    async fn read(
        &self,
        url: &Url,
        _: Option<usize>,
        http: &dyn Fetcher,
    ) -> SondeResult<Vec<Record>> {
        match target(url) {
            Some(Target::Channel(name)) => {
                let url = format!("https://www.youtube.com/{name}/videos");
                channel(&initial(&page(http, link(&url, &[("hl", "en")])?).await?)?)
            }
            Some(Target::Video(id)) => {
                let query = [("v", id.as_str()), ("hl", "en")];
                let url = link("https://www.youtube.com/watch", &query)?;
                let (html, player) = futures_util::join!(page(http, url), player(&id, http));
                let description = player.as_ref().map_or("", |p| &p.description);
                let mut record = video(&id, &initial(&html?)?, description)?;
                match player.map(|p| p.captions) {
                    Ok(Some((language, words))) => {
                        record.text += &format!("\n\n## Transcript\n\n{words}");
                        record.fields.insert("transcript".into(), language.into());
                    }
                    Ok(None) => {}
                    // The reader should not take a refusal for a silent video.
                    Err(e) => {
                        record.text += "\n\n## Transcript\n\nNot loaded: YouTube gives captions \
                                        only to residential addresses.";
                        tracing::debug!(code = %e.code, "no transcript");
                    }
                }
                Ok(vec![record])
            }
            None => Err(SondeError::invalid("not a video or channel")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_video_with_chapters() {
        let html = include_str!("../fixtures/youtube_video.html");
        let got = video("x", &initial(html).unwrap(), "").unwrap();
        assert_eq!(got.fields["author"], "Example Channel");
        assert_eq!(got.fields["author_url"], "https://www.youtube.com/@example");
        assert_eq!(got.fields["views"], 25_922_284);
        assert_eq!(got.fields["likes"], 576_000);
        assert_eq!(got.fields["followers"], 8_860_000);
        assert_eq!(got.published_date.as_deref(), Some("2017-10-05"));
        assert_eq!(
            got.text.matches("0:00 Introduction example").count(),
            1,
            "{}",
            got.text
        );
        assert!(video("x", &json!({}), "").is_err());
    }

    #[test]
    fn a_channel_and_its_videos() {
        let html = include_str!("../fixtures/youtube_channel.html");
        let got = channel(&initial(html).unwrap()).unwrap();
        assert_eq!(got[0].fields["followers"], 40_300);
        assert_eq!(got[0].fields["posts"], 265);
        assert_eq!(got[1].title, "The first example");
        assert_eq!(got[1].fields["views"], 2400);
        assert_eq!(got[1].fields["age"], "10 days ago");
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
            "https://www.youtube.com/@example/videos",
            "https://www.youtube.com/channel/UC1",
        ] {
            assert!(reads(url), "{url}");
        }
        assert!(!reads("https://www.youtube.com/feed/trending"));
    }
}
