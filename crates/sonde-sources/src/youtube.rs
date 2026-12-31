//! YouTube videos with transcript and comments, channels, hashtags, playlists and video search.
//!
//! All of it comes from the JSON that YouTube's own page asks for, and from the feeds of a
//! channel. The player refuses datacenter addresses, so captions, and the exact time of videos
//! too old for the feed, take the fallback proxy. How to ask is from youtube-transcript-api,
//! youtube.js and yt-dlp; see THIRD_PARTY.md.

use crate::embedded::{
    Count, count, date, find, first, headline, host, page, path, send, upstream,
};
use crate::html;
use crate::web::{self, between, fields, plain, text as str_at, with_query as link};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use futures_util::{StreamExt, stream};
use serde_json::{Value, json};
use sonde_proto::{
    BrowserProfile, DateTime, ErrorCode, FetchRequest, Fetcher, HttpMethod, Record, SearchDepth,
    SearchRequest, SearchTopic, Sensitive, SondeError, SondeResult, Source, Url, Utc, async_trait,
};
use std::{collections::HashSet, time::Duration};
use tokio::{
    sync::Semaphore,
    time::{Instant, timeout_at},
};

const SITE: &str = "https://www.youtube.com";
/// Requests at once for the details of the videos in a list.
const AT_ONCE: usize = 8;
/// How long a list may ask the player for exact times.
const PLAYERS: Duration = Duration::from_secs(6);

/// The parts of an answer we read. The whole is a hundred times larger.
const WATCH: &str = "currentVideoEndpoint.watchEndpoint.videoId,contents.twoColumnWatchNextResults.results.results.contents(\
    videoPrimaryInfoRenderer(title,viewCount,dateText,videoActions.menuRenderer.topLevelButtons.\
    segmentedLikeDislikeButtonViewModel.likeButtonViewModel.likeButtonViewModel.\
    toggleButtonViewModel.toggleButtonViewModel.defaultButtonViewModel.buttonViewModel.\
    accessibilityText),videoSecondaryInfoRenderer(owner.videoOwnerRenderer(title,\
    navigationEndpoint.browseEndpoint,subscriberCountText),attributedDescription.content),\
    itemSectionRenderer.contents.messageRenderer.text.runs.text),\
    engagementPanels.engagementPanelSectionListRenderer(targetId,header.\
    engagementPanelTitleHeaderRenderer.contextualInfo,content.macroMarkersListRenderer.contents.\
    macroMarkersListItemRenderer(title,timeDescription))";
const COMMENTS: &str = "onResponseReceivedEndpoints(reloadContinuationItemsCommand.\
    continuationItems(commentsHeaderRenderer.countText,continuationItemRenderer.\
    continuationEndpoint.continuationCommand.token),appendContinuationItemsAction.\
    continuationItems.continuationItemRenderer.continuationEndpoint.continuationCommand.token),\
    frameworkUpdates.entityBatchUpdate.mutations.payload.commentSurfaceEntityPayload.\
    publishedTimeCommand.innertubeCommand.watchEndpoint.videoId,\
    frameworkUpdates.entityBatchUpdate.mutations.payload.commentEntityPayload(properties(\
    commentId,content.content,publishedTime),author.displayName,toolbar(likeCountNotliked,\
    likeCountA11y,replyCount,replyCountA11y))";
const COMMENT_COUNT: &str = "onResponseReceivedEndpoints.reloadContinuationItemsCommand.\
    continuationItems.commentsHeaderRenderer.countText,frameworkUpdates.entityBatchUpdate.\
    mutations.payload.commentSurfaceEntityPayload.publishedTimeCommand.innertubeCommand.watchEndpoint.videoId";
const DETAILS: &str = "microformat.playerMicroformatRenderer(publishDate,likeCount,viewCount,\
    isShortsEligible,ownerProfileUrl),videoDetails(videoId,title,author,channelId,shortDescription,lengthSeconds,\
    isLiveContent)";
/// A channel in its owner's words. YouTube translates them where it can, but hardly into Zulu.
const OWN_WORDS: &str = "metadata.channelMetadataRenderer(externalId,title,description)";
const LIST: &str = "header.playlistHeaderRenderer.playlistId,contents";
const CAPTIONS: &str = "playabilityStatus(status,reason),videoDetails(videoId,title,shortDescription),\
    captions.playerCaptionsTracklistRenderer(captionTracks(baseUrl,languageCode,kind,name),\
    audioTracks(audioTrackId,defaultCaptionTrackIndex))";

pub(crate) struct YouTube;

enum Target {
    Video(String),
    /// A channel, and which of its tabs.
    Channel(&'static str),
    Hashtag,
    Playlist(String),
}

fn target(url: &Url) -> Option<Target> {
    let path = path(url);
    let video = |id: &str| Some(Target::Video(id.to_owned()));
    let query = |key: &str| url.query_pairs().find(|(k, _)| k == key).map(|(_, v)| v);
    let tab = |rest: &[&str]| match rest.first() {
        None | Some(&("videos" | "featured" | "about")) => Some(Target::Channel("videos")),
        Some(&"shorts") => Some(Target::Channel("shorts")),
        Some(&("streams" | "live")) => Some(Target::Channel("streams")),
        _ => None,
    };
    match (host(url), &path[..]) {
        ("youtu.be", [id, ..]) => video(id),
        ("youtube.com", ["watch"]) => query("v").and_then(|id| video(&id)),
        ("youtube.com", ["shorts" | "live" | "embed", id, ..]) => video(id),
        ("youtube.com", ["playlist"]) => query("list").map(|id| Target::Playlist(id.into())),
        ("youtube.com", ["hashtag", _]) => Some(Target::Hashtag),
        ("youtube.com", ["channel" | "c" | "user", _, rest @ ..]) => tab(rest),
        ("youtube.com", [name, rest @ ..]) if name.starts_with('@') => tab(rest),
        _ => None,
    }
}

/// YouTube writes a label as `simpleText`, `content` or a list of `runs`.
fn label(value: &Value) -> String {
    let plain = [str_at(value, "/simpleText"), str_at(value, "/content")].concat();
    let runs = value["runs"].as_array().into_iter().flatten();
    plain + &runs.map(|run| str_at(run, "/text")).collect::<String>()
}

fn absolute(path: &str) -> String {
    match path {
        "" => String::new(),
        path => format!("{SITE}{path}"),
    }
}

fn watch(id: &str) -> String {
    format!("{SITE}/watch?v={id}")
}

/// `/@name` or `https://www.youtube.com/@name`
fn handle(home: &str) -> Option<&str> {
    let (_, name) = home.rsplit_once("/@")?;
    Some(name).filter(|n| !n.is_empty())
}

/// What to ask YouTube's own interface. `parts` names the fields to answer, "" for all.
async fn ask(http: &dyn Fetcher, what: &str, parts: &str, mut body: Value) -> SondeResult<Value> {
    let app = parts == CAPTIONS;
    let asked = body.get("videoId").cloned();
    // A missing API route says nothing about whether a particular video exists.
    let decode = |reply: SondeResult<String>| -> SondeResult<Value> {
        let reply = reply.map_err(|e| match e.code {
            ErrorCode::NotFound => upstream("YouTube endpoint unavailable"),
            _ => e,
        })?;
        let data: Value = serde_json::from_str(&reply)?;
        if let Some(id) = &asked {
            let got = if what == "player" {
                &data["videoDetails"]["videoId"]
            } else {
                &data["currentVideoEndpoint"]["watchEndpoint"]["videoId"]
            };
            if got != id {
                if app && got.is_null() && data["playabilityStatus"]["status"] == "LOGIN_REQUIRED" {
                    return Ok(json!({"playabilityStatus":data["playabilityStatus"]}));
                }
                return Err(upstream("YouTube did not confirm the requested video"));
            }
        }
        Ok(data)
    };

    // The page's own player does not get captions without running its script.
    let client = if app {
        json!({ "clientName": "ANDROID", "clientVersion": "20.10.38", "hl": "en" })
    } else {
        let hl = if parts == OWN_WORDS { "zu" } else { "en" };
        json!({ "clientName": "WEB", "clientVersion": "2.20261222.00.00", "hl": hl, "gl": "US" })
    };
    body["context"] = json!({ "client": client });
    let url = format!("{SITE}/youtubei/v1/{what}");
    let mut req = FetchRequest::new(link(&url, &[("prettyPrint", "false")])?);
    req.method = HttpMethod::Post;
    req.headers.push("Content-Type", "application/json");
    if !parts.is_empty() {
        req.headers.push("X-Goog-FieldMask", parts);
    }
    if app {
        req.profile = BrowserProfile::Raw;
    }
    req.body = Some(Sensitive::new(body.to_string()));
    req.timeout_ms = 8_000;
    req.only_asks = true;
    if what == "player" {
        // Answers in a quarter of a second, or its tunnel is dead.
        req.via_fallback = true;
        req.timeout_ms = 1_500;
        for _ in 0..2 {
            match send(http, req.clone()).await {
                Err(e) if matches!(e.code, ErrorCode::Timeout | ErrorCode::ProxyFailed) => {}
                answer => return decode(answer),
            }
        }
        req.timeout_ms = 3_000;
    }
    decode(send(http, req).await)
}

/// `2017-10-05T08:11:25-07:00` in UTC.
fn utc(time: &str) -> Option<String> {
    let time = DateTime::parse_from_rfc3339(time).ok()?;
    let time = time.with_timezone(&Utc);
    Some(time.format("%Y-%m-%dT%H:%M:%SZ").to_string())
}

/// `4:54` or `1:02:03` in seconds.
fn seconds(clock: &str) -> Option<u64> {
    let mut parts = clock.trim().split(':');
    let sum = parts.try_fold(0u64, |sum, p| {
        sum.checked_mul(60)?.checked_add(p.parse().ok()?)
    });
    sum.filter(|_| clock.contains(':'))
}

fn marked(record: &Record, list: &str, key: &str) -> bool {
    record
        .fields
        .get(list)
        .and_then(Value::as_array)
        .is_some_and(|items| items.iter().any(|k| k == key))
}

fn mark(record: &mut Record, list: &str, key: &str, on: bool) {
    if on == marked(record, list, key) {
        return;
    }
    let field = record.fields.entry(list).or_insert_with(|| json!([]));
    if let Some(items) = field.as_array_mut() {
        if on {
            items.push(key.into());
        } else {
            items.retain(|i| i != key);
        }
        if items.is_empty() {
            record.fields.remove(list);
        }
    }
}

fn lacks(record: &mut Record, what: &str) {
    mark(record, "missing", what, true);
}

fn put(record: &mut Record, key: &str, value: Option<Count>) {
    if let Some(n) = value {
        record.fields.insert(key.into(), n.value.into());
        mark(record, "rounded", key, n.rounded);
    }
}

/// Keep the highest count across snapshots. At the same value prefer an exact count.
fn update(record: &mut Record, mut newer: serde_json::Map<String, Value>) {
    let rounded = newer.remove("rounded").unwrap_or_default();
    for key in ["views", "likes"] {
        let Some(value) = newer.remove(key).and_then(|v| v.as_u64()) else {
            continue;
        };
        let rounded = rounded
            .as_array()
            .is_some_and(|a| a.iter().any(|v| v == key));
        let old = record.fields.get(key).and_then(Value::as_u64);
        if old < Some(value) || (old == Some(value) && !rounded) {
            put(record, key, Some(Count { value, rounded }));
        }
    }
    // A caller merging a description handles its availability alongside the text.
    newer.remove("missing");
    record.fields.extend(newer);
}

fn has_exact_time(record: &Record) -> bool {
    record
        .published_date
        .as_deref()
        .is_some_and(|d| d.contains('T'))
}

/// The page translates titles and descriptions. Only the player has the owner's words.
fn translated(record: &mut Record, player: &Value) {
    let own = |key: &str| !str_at(&player["videoDetails"], &format!("/{key}")).is_empty();
    if !own("title") || !(own("shortDescription") || record.text.is_empty()) {
        lacks(record, "original text");
    }
}

/// Without a limit nobody asks the player. What the feed has not dated has the page's words.
fn only_listed(videos: &mut [Record]) {
    for video in videos.iter_mut().filter(|v| v.published_date.is_none()) {
        translated(video, &Value::Null);
        if !has_exact_time(video) {
            lacks(video, "time");
        }
    }
}

fn detail(record: &mut Record, player: &Value) {
    let page = &player["microformat"]["playerMicroformatRenderer"];
    let about = &player["videoDetails"];
    let count = |v: &Value| v.as_str()?.parse::<u64>().ok();
    if let Some(time) = utc(str_at(page, "/publishDate")) {
        record.published_date = Some(time);
        record.fields.remove("age");
    }
    if let Some(title) = about["title"].as_str().filter(|s| !s.is_empty()) {
        title.clone_into(&mut record.title);
    }
    if let Some(text) = about["shortDescription"].as_str() {
        text.clone_into(&mut record.text);
        mark(record, "missing", "description", false);
    }
    let home = str_at(page, "/ownerProfileUrl").replace("http://", "https://");
    let live = about["isLiveContent"] == true;
    let short = page["isShortsEligible"] == true;
    let kind = [(live, "live"), (short, "short")];
    let kind = kind.into_iter().find(|(is, _)| *is).map(|(_, kind)| kind);
    // The channel's own name, where the page gave it, is newer than the player's.
    let name = record.fields.remove("author");
    let name = name.unwrap_or_else(|| about["author"].clone());
    let said = fields([
        ("kind", kind.into()),
        ("author", name),
        ("channel_id", about["channelId"].clone()),
        ("handle", handle(&home).into()),
        ("author_url", home.into()),
        ("likes", count(&page["likeCount"]).into()),
        ("views", count(&page["viewCount"]).into()),
        // Of a stream that never ended it is no length.
        (
            "duration_s",
            count(&about["lengthSeconds"])
                .filter(|s| *s > 0 && !live)
                .into(),
        ),
    ]);
    update(record, said);
}

fn video(id: &str, data: &Value) -> SondeResult<Record> {
    let main = first(data, "videoPrimaryInfoRenderer");
    let title = label(&main["title"]);
    if title.is_empty() {
        return Err(upstream("the page describes no video"));
    }
    let owner = first(data, "videoOwnerRenderer");
    // "like this video along with 576,445 other people"
    let likes = first(&main["videoActions"], "accessibilityText");
    let likes = likes.as_str().and_then(|l| count(l.split_once("with ")?.1));
    let home = str_at(owner, "/navigationEndpoint/browseEndpoint/canonicalBaseUrl");
    let description = first(data, "attributedDescription")["content"].as_str();
    let mut record = Record {
        topic: SearchTopic::Post,
        title,
        url: watch(id),
        text: description.unwrap_or_default().into(),
        published_date: date(&label(&main["dateText"])),
        fields: fields([
            ("kind", "video".into()),
            ("author", label(&owner["title"]).into()),
            ("author_url", absolute(home).into()),
            ("handle", handle(home).into()),
        ]),
        ..Record::default()
    };
    let subscribers = &owner["subscriberCountText"];
    put(
        &mut record,
        "followers",
        prefer_exact(
            count(&label(subscribers)),
            count(str_at(
                subscribers,
                "/accessibility/accessibilityData/label",
            )),
        ),
    );
    put(
        &mut record,
        "views",
        count(&label(first(&main["viewCount"], "viewCount"))),
    );
    put(&mut record, "likes", likes);
    if description.is_none() {
        lacks(&mut record, "description");
    }
    Ok(record)
}

fn chapters(data: &Value) -> String {
    let mut lines: Vec<String> = Vec::new();
    for chapter in find(data, "macroMarkersListItemRenderer") {
        let line = format!(
            "- {} {}",
            label(&chapter["timeDescription"]),
            label(&chapter["title"])
        );
        if !lines.contains(&line) {
            lines.push(line);
        }
    }
    match lines.is_empty() {
        true => String::new(),
        false => format!("\n\n## Chapters\n\n{}", lines.join("\n")),
    }
}

/// Only the watch page distinguishes disabled comments from a failed count request.
fn comments_off(page: &Value) -> bool {
    find(page, "messageRenderer")
        .iter()
        .any(|message| label(&message["text"]).starts_with("Comments are turned off."))
}

/// A video can have a count but no visible comments. The watch response confirms its ID.
/// A panel label like "46K" is less precise than the full comment total.
fn panel_count(page: &Value) -> Option<Count> {
    let panels = find(page, "engagementPanelSectionListRenderer");
    let panel = panels
        .iter()
        .find(|p| p["targetId"] == "engagement-panel-comments-section")?;
    let header = &panel["header"]["engagementPanelTitleHeaderRenderer"];
    count(&label(&header["contextualInfo"]))
}

fn prefer_exact(shown: Option<Count>, other: Option<Count>) -> Option<Count> {
    match (shown, other) {
        (Some(n), Some(m)) if n.rounded && !m.rounded => Some(m),
        _ => shown.or(other),
    }
}

fn engagement(record: &mut Record, count: Option<Count>, off: bool) {
    if off {
        record
            .fields
            .insert("comments_disabled".into(), true.into());
    }
    put(
        record,
        "comments",
        if off { Some(Count::exact(0)) } else { count },
    );
    for key in ["comments", "likes", "channel_id"] {
        if !record.fields.contains_key(key) {
            lacks(record, key);
        }
    }
    if !has_exact_time(record) {
        lacks(record, "time");
    }
}

/// What is said in a video.
struct Transcript {
    /// The language of `text`.
    language: String,
    /// The language of the video, where YouTube tells it.
    spoken: Option<String>,
    automatic: bool,
    text: String,
}

/// Without `words_too` only the languages, which `YouTube` tells without limiting them.
async fn captions(
    id: &str,
    preferred: Option<&str>,
    words_too: bool,
    http: &dyn Fetcher,
) -> SondeResult<Option<Transcript>> {
    let answer = ask(http, "player", CAPTIONS, json!({ "videoId": id })).await?;
    let tracks = &answer["captions"]["playerCaptionsTracklistRenderer"]["captionTracks"];
    let Some((track, spoken)) = pick(&answer, preferred) else {
        return match str_at(&answer, "/playabilityStatus/status") {
            "LOGIN_REQUIRED" => Err(upstream(
                match str_at(&answer, "/playabilityStatus/reason") {
                    bot if bot.contains("bot") => {
                        "YouTube gives captions only to residential addresses"
                    }
                    reason => reason,
                },
            )),
            // For a video without any, YouTube mostly leaves the whole list out.
            "OK" if answer["captions"].is_null() || tracks == &json!([]) => Ok(None),
            _ => Err(upstream("YouTube did not return a usable caption list")),
        };
    };
    if code(track).is_empty() {
        return Err(upstream("the caption track names no language"));
    }
    if !words_too {
        return Ok(Some(Transcript {
            language: code(track).to_owned(),
            spoken: spoken.map(str::to_owned),
            automatic: track["kind"] == "asr",
            text: String::new(),
        }));
    }
    let mut req = FetchRequest::new(web::url(str_at(track, "/baseUrl"))?);
    let video = req
        .url
        .query_pairs()
        .filter_map(|(k, v)| (k == "v").then_some(v));
    if req.url.scheme() != "https" || host(&req.url) != "youtube.com" || !video.eq([id]) {
        return Err(upstream("unexpected caption URL"));
    }
    req.max_redirects = 0;
    req.timeout_ms = 8_000;
    let got = web::good(http.fetch(req).await?)?;
    let xml = String::from_utf8_lossy(&got.body);
    let body = xml.trim();
    let declaration = body.strip_prefix("<?xml").and_then(|s| s.split_once("?>"));
    let root = declaration.map_or(body, |(_, text)| text.trim());
    let text = words(root);
    let timed = root.starts_with("<timedtext>") || root.starts_with("<timedtext ");
    if got.truncated || text.is_empty() || !timed || !root.ends_with("</timedtext>") {
        return Err(upstream("YouTube returned empty or incomplete captions"));
    }
    Ok(Some(Transcript {
        language: code(track).to_owned(),
        spoken: spoken.map(str::to_owned),
        text,
        automatic: track["kind"] == "asr",
    }))
}

fn code(track: &Value) -> &str {
    str_at(track, "/languageCode")
}

/// The captions to read, and the language of the video where YouTube tells it. Best are
/// those in that language that people wrote, then automatic ones, then other languages.
fn pick<'a>(player: &'a Value, preferred: Option<&str>) -> Option<(&'a Value, Option<&'a str>)> {
    let tracks = first(player, "captionTracks").as_array()?;
    let automatic = |t: &Value| t["kind"] == "asr";
    let audio = first(player, "audioTracks");
    // `en-US.4` is the original, `es.3` was dubbed by people and `ar.10` by a machine. Each
    // dub has automatic captions too, and the list is in the order of the alphabet.
    let audios = find(audio, "audioTrackId").into_iter();
    let audios: Vec<_> = audios.filter_map(|a| a.as_str()?.split_once('.')).collect();
    let original = audios.iter().find(|a| a.1 == "4").map(|a| a.0);
    let base = |code: &str| code.split('-').next().map(str::to_owned);
    let mut heard = tracks.iter().filter(|t| automatic(t)).map(code);
    let only = heard.next().filter(|_| heard.next().is_none());
    // The captions of a dub do not say what was spoken before it.
    let dub = |code: &str| {
        let mut dubs = audios.iter().filter(|a| matches!(a.1, "3" | "10"));
        dubs.any(|a| base(a.0) == base(code))
    };
    let spoken = original.or(only.filter(|code| !dub(code)));
    let best = spoken.and_then(|spoken| {
        let same = tracks.iter().filter(|t| base(code(t)) == base(spoken));
        same.min_by_key(|t| (automatic(t), code(t) != spoken))
    });
    let written = || tracks.iter().filter(|t| !automatic(t));
    // Nothing else tells what is spoken when people wrote all captions. Owners mostly describe
    // a video in its language.
    let described = || {
        let language = described_in(&player["videoDetails"])?;
        written().find(|t| label(&t["name"]).starts_with(language))
    };
    let shown = || {
        let shown = first(audio, "defaultCaptionTrackIndex").as_u64()?;
        let track = tracks.get(usize::try_from(shown).ok()?)?;
        (!automatic(track)).then_some(track)
    };
    let requested = preferred.and_then(|lang| {
        tracks
            .iter()
            .filter(|t| {
                let base = code(t).split('-').next().unwrap_or_default();
                !lang.is_empty()
                    && (code(t).eq_ignore_ascii_case(lang) || base.eq_ignore_ascii_case(lang))
            })
            .min_by_key(|t| (automatic(t), !code(t).eq_ignore_ascii_case(lang)))
    });
    let track = requested
        .or(best)
        .or_else(described)
        .or_else(shown)
        .or_else(|| written().next())
        .or(tracks.first())?;
    Some((track, spoken))
}

/// The English name of the language in which the owner describes a video.
fn described_in(about: &Value) -> Option<&'static str> {
    let text = [str_at(about, "/title"), str_at(about, "/shortDescription")].join(" ");
    let plain = |w: &&str| !w.contains(['/', '@', '#']);
    let text: Vec<_> = text.split_whitespace().filter(plain).collect();
    let found = whatlang::detect(&text.join(" ")).filter(whatlang::Info::is_reliable)?;
    Some(match found.lang() {
        whatlang::Lang::Cmn => "Chinese",
        whatlang::Lang::Nob => "Norwegian",
        other => other.eng_name(),
    })
}

/// `<p t="1200" d="2160">All right</p>` line by line, as one text.
fn words(captions: &str) -> String {
    let lines = captions.split("<p ").skip(1).filter_map(|p| {
        let line = p.split_once('>')?.1.split("</p>").next()?;
        let line = plain(line);
        (!line.is_empty()).then_some(line)
    });
    lines.collect::<Vec<_>>().join(" ")
}

/// What asks for the first comments of a video, best first. The page hands out the same.
fn first_comments(id: &str) -> String {
    let id = id.as_bytes();
    let what = [b"\"\x11\"\x0b", id, b"0\0x\x02B\x10comments-section"].concat();
    let len = u8::try_from(what.len()).unwrap_or_default();
    STANDARD.encode([b"\x12\x0d\x12\x0b", id, b"\x18\x062", &[len], &what[..]].concat())
}

/// Total, comments, and whether the last page of top-level comments was reached.
async fn comments(
    id: &str,
    limit: usize,
    http: &dyn Fetcher,
) -> SondeResult<(Option<Count>, Vec<Record>, bool)> {
    let parts = if limit == 0 { COMMENT_COUNT } else { COMMENTS };
    let mut next = first_comments(id);
    let (mut total, mut out) = (None, Vec::new());
    let mut seen = HashSet::new();
    let until = Instant::now() + Duration::from_secs(12);
    loop {
        let request = ask(http, "next", parts, json!({ "continuation": next }));
        let Ok(Ok(answer)) = timeout_at(until, request).await else {
            return Ok((total, out, false));
        };
        total = prefer_exact(total, count(&label(first(&answer, "countText"))));
        let page = find(&answer, "commentEntityPayload");
        let ids = find(&answer, "videoId");
        if ids.iter().any(|v| *v != id)
            || (ids.is_empty() && (!page.is_empty() || total.is_some_and(|n| n.value > 0)))
        {
            return Err(upstream("comment page did not confirm the video"));
        }
        let more = find(&answer, "continuationItemRenderer");
        let before = out.len();
        let size = page.len();
        for c in page {
            let key = str_at(c, "/properties/commentId");
            if !key.is_empty() && seen.insert(key.to_owned()) {
                out.push(comment(id, c));
            }
        }
        let end = more.is_empty() && out.len() <= limit && size > 0 && out.len() - before == size;
        let token = more.last().and_then(|v| first(v, "token").as_str());
        match token {
            Some(t) if out.len() < limit && out.len() > before && t != next => {
                t.clone_into(&mut next)
            }
            _ => return Ok((total, out, end)),
        }
    }
}

fn comment(video: &str, c: &Value) -> Record {
    let said = str_at(c, "/properties/content/content");
    let by = str_at(c, "/author/displayName");
    let toolbar = &c["toolbar"];
    let total = |key: &str, accessible: &str| {
        let shown = toolbar[key].as_str().and_then(|s| match s.trim() {
            "" => Some(Count::exact(0)),
            text => count(text),
        });
        let spoken = toolbar[accessible].as_str().and_then(count);
        prefer_exact(shown, spoken)
    };
    let mut record = Record {
        topic: SearchTopic::Post,
        title: format!("{by}: {}", headline(said)),
        url: format!("{}&lc={}", watch(video), str_at(c, "/properties/commentId")),
        text: said.to_owned(),
        fields: fields([
            ("parent_url", watch(video).into()),
            ("author", by.into()),
            ("age", str_at(c, "/properties/publishedTime").into()),
        ]),
        ..Record::default()
    };
    put(
        &mut record,
        "likes",
        total("likeCountNotliked", "likeCountA11y"),
    );
    put(
        &mut record,
        "replies",
        total("replyCount", "replyCountA11y"),
    );
    record
}

async fn read_video(
    id: &str,
    limit: usize,
    preferred: Option<&str>,
    words_too: bool,
    http: &dyn Fetcher,
) -> SondeResult<Vec<Record>> {
    let about = json!({ "videoId": id });
    let (page, player, comments, captions) = futures_util::join!(
        ask(http, "next", WATCH, about.clone()),
        ask(http, "player", DETAILS, about),
        comments(id, limit, http),
        captions(id, preferred, words_too, http)
    );
    let page = page?;
    let mut record = video(id, &page)?;
    let player = player.unwrap_or_default();
    detail(&mut record, &player);
    translated(&mut record, &player);
    record.text += &chapters(&page);
    match captions {
        Ok(Some(said)) if !words_too => {
            record.fields.extend(fields([("lang", said.spoken.into())]))
        }
        _ if !words_too => {}
        Ok(Some(said)) => {
            record.text += &format!("\n\n## Transcript\n\n{}", said.text);
            record.fields.extend(fields([
                ("transcript", said.language.into()),
                ("automatic_captions", said.automatic.into()),
                ("lang", said.spoken.into()),
            ]));
        }
        Ok(None) => {
            record
                .fields
                .insert("captions_available".into(), false.into());
        }
        // The reader should not take a refusal for a silent video.
        Err(e) => {
            record.text += &format!("\n\n## Transcript\n\nNot loaded: {}.", e.message);
            lacks(&mut record, "transcript");
        }
    }
    let (count, comments, end) = comments.unwrap_or_default();
    let off = count.is_none() && comments.is_empty() && comments_off(&page);
    let total = prefer_exact(count, panel_count(&page));
    engagement(&mut record, total, off);
    if limit > 0 {
        // The displayed total includes replies and cannot tell us when to stop.
        record.cut = !(end || off);
        if !record.cut {
            record.fields.insert("comments_end".into(), true.into());
        }
    }
    Ok(std::iter::once(record).chain(comments).collect())
}

/// The videos of a list in its order. A shelf in between shows something else.
fn items<'a>(value: &'a Value, out: &mut Vec<(&'a str, &'a Value)>) {
    match value {
        Value::Object(map) => map.iter().for_each(|(key, inner)| match key.as_str() {
            "lockupViewModel" | "shortsLockupViewModel" | "videoRenderer" => {
                out.push((key, inner));
            }
            "gridShelfViewModel" | "reelShelfRenderer" | "richShelfRenderer" => {}
            _ => items(inner, out),
        }),
        Value::Array(list) => list.iter().for_each(|inner| items(inner, out)),
        _ => {}
    }
}

fn listed(data: &Value) -> Vec<Record> {
    let mut all = Vec::new();
    items(data, &mut all);
    let mut seen = HashSet::new();
    let read = all.into_iter().map(|(way, item)| match way {
        "lockupViewModel" => lockup(item),
        "videoRenderer" => hit(item),
        _ => {
            let about = &item["overlayMetadata"];
            entry(
                str_at(item, "/onTap/innertubeCommand/reelWatchEndpoint/videoId"),
                label(&about["primaryText"]),
                "short",
                count(&label(&about["secondaryText"])),
                [],
            )
        }
    });
    read.filter(|r| !r.title.is_empty() && r.url.len() == watch("").len() + 11)
        .filter(|r| seen.insert(r.url.clone()))
        .collect()
}

/// A video on the page of a channel or playlist.
fn lockup(item: &Value) -> Record {
    let about = &item["metadata"]["lockupMetadataViewModel"];
    let said: Vec<String> = find(&about["metadata"], "text")
        .into_iter()
        .map(label)
        .collect();
    let said = |word: &str| said.iter().find(|l| l.contains(word));
    let badge = str_at(
        first(&item["contentImage"], "thumbnailBadgeViewModel"),
        "/text",
    );
    let age = said(" ago");
    let live = badge == "LIVE" || age.is_some_and(|a| a.starts_with("Streamed"));
    entry(
        str_at(item, "/contentId"),
        label(&about["title"]),
        if live { "live" } else { "video" },
        said("view").and_then(|v| count(v)),
        [
            ("age", age.map(|a| a.trim_start_matches("Streamed ")).into()),
            ("duration_s", seconds(badge).into()),
        ],
    )
}

/// A video in the results of a search or under a hashtag.
fn hit(item: &Value) -> Record {
    let owner = &item["ownerText"];
    let home = "/runs/0/navigationEndpoint/browseEndpoint/canonicalBaseUrl";
    let home = str_at(owner, home);
    let to = first(&item["navigationEndpoint"], "url").as_str();
    let live = find(&item["badges"], "style");
    let kind = match to {
        Some(to) if to.starts_with("/shorts/") => "short",
        _ if live.iter().any(|s| *s == "BADGE_STYLE_TYPE_LIVE_NOW") => "live",
        _ => "video",
    };
    let mut record = entry(
        str_at(item, "/videoId"),
        label(&item["title"]),
        kind,
        count(&label(&item["viewCountText"])),
        [
            ("author", label(owner).into()),
            (
                "channel_id",
                str_at(owner, "/runs/0/navigationEndpoint/browseEndpoint/browseId").into(),
            ),
            ("author_url", absolute(home).into()),
            ("handle", handle(home).into()),
            ("age", label(&item["publishedTimeText"]).into()),
            ("duration_s", seconds(&label(&item["lengthText"])).into()),
        ],
    );
    record.text = label(first(&item["detailedMetadataSnippets"], "snippetText"));
    record
}

fn entry<const N: usize>(
    id: &str,
    title: String,
    kind: &str,
    views: Option<Count>,
    said: [(&str, Value); N],
) -> Record {
    let mut record = Record {
        topic: SearchTopic::Post,
        title,
        url: watch(id),
        fields: fields(said),
        ..Record::default()
    };
    record.fields.insert("kind".into(), kind.into());
    put(&mut record, "views", views);
    // A listing may give a snippet. Only a feed, player or watch page gives the description.
    lacks(&mut record, "description");
    record
}

/// The next page of a list. Its token is the last one, after those that sort it.
fn next(data: &Value) -> Option<String> {
    let all = find(data, "continuationItemRenderer");
    let token = all.last().map(|c| first(c, "token"))?;
    token.as_str().map(str::to_owned)
}

/// A list page by page until it holds `limit` videos. Whether there would be more.
async fn all(
    what: &str,
    start: &Value,
    limit: usize,
    http: &dyn Fetcher,
) -> SondeResult<(Vec<Record>, bool)> {
    let mut out = listed(start);
    let mut seen: HashSet<_> = out.iter().map(|r| r.url.clone()).collect();
    let mut token = next(start);
    while out.len() < limit {
        let Some(from) = token.take() else {
            break;
        };
        let Ok(page) = ask(http, what, "", json!({ "continuation": from })).await else {
            return Ok((out, true));
        };
        let found = listed(&page);
        let before = out.len();
        out.extend(found.into_iter().filter(|r| seen.insert(r.url.clone())));
        token = next(&page);
        if out.len() == before || token.as_ref() == Some(&from) {
            return Ok((out, token.is_some()));
        }
    }
    Ok((out, false))
}

/// The newest 15 of a list with exact times, the full description, likes and views.
fn feed(xml: &str) -> Vec<Record> {
    let entries = xml.split("<entry>").skip(1).filter_map(|e| {
        let id = between(e, "<yt:videoId>", "</yt:videoId>")?;
        let count = |tag: &str| between(e, tag, "\"")?.parse::<u64>().ok();
        let description = between(e, "<media:description>", "</media:description>").or_else(|| {
            (e.contains("<media:description/>") || e.contains("<media:description />"))
                .then_some("")
        });
        let mut record = Record {
            title: html::text(between(e, "<title>", "</title>")?),
            url: watch(id),
            topic: SearchTopic::Post,
            text: html::text(description.unwrap_or_default()),
            published_date: utc(between(e, "<published>", "<")?),
            fields: fields([
                ("likes", count("<media:starRating count=\"").into()),
                ("views", count("<media:statistics views=\"").into()),
            ]),
            ..Record::default()
        };
        if description.is_none() {
            lacks(&mut record, "description");
        }
        Some(record)
    });
    entries.collect()
}

/// Both feeds are optional. A slow feed must leave time for the player.
async fn feed_xml(key: &str, id: &str, http: &dyn Fetcher) -> Option<String> {
    let url = link(&format!("{SITE}/feeds/videos.xml"), &[(key, id)]).ok()?;
    // Only the playlist can verify the order, and it often takes longer than the channel.
    let ms = if key == "playlist_id" { 2000 } else { 1500 };
    tokio::time::timeout(Duration::from_millis(ms), page(http, url))
        .await
        .ok()?
        .ok()
}

/// An empty playlist can agree with a complete page. An unavailable feed cannot.
async fn newest(list: &str, http: &dyn Fetcher) -> Option<Vec<Record>> {
    let xml = feed_xml("playlist_id", list, http).await?;
    let head = xml.split("<entry>").next()?;
    if between(head, "<yt:playlistId>", "<")? != list {
        return None;
    }
    let videos = feed(&xml);
    (!videos.is_empty() || !xml.contains("<entry>")).then_some(videos)
}

/// The same list as YouTube itself shows it. It has a new video within about a minute, the page up
/// to a minute later and the feed only after five to thirteen.
async fn own_list(list: &str, http: &dyn Fetcher) -> Option<Vec<Record>> {
    let asked = ask(
        http,
        "browse",
        LIST,
        json!({ "browseId": format!("VL{list}") }),
    );
    let data = tokio::time::timeout(Duration::from_secs(2), asked)
        .await
        .ok()?
        .ok()?;
    let named = str_at(&data, "/header/playlistHeaderRenderer/playlistId") == list;
    named.then(|| listed(&data["contents"]))
}

/// Keep the first request alive if it is merely slow. A retry shares its deadline.
async fn list_count(id: &str, deadline: Instant, http: &dyn Fetcher) -> Option<Count> {
    let mut attempts = stream::FuturesUnordered::new();
    attempts.push(comments(id, 0, http));
    let halfway = deadline - Duration::from_millis(600);
    if let Ok(Some(Ok((Some(n), _, _)))) = timeout_at(halfway, attempts.next()).await {
        return Some(n);
    }
    attempts.push(comments(id, 0, http));
    while let Ok(Some(result)) = timeout_at(deadline, attempts.next()).await {
        if let Ok((Some(n), _, _)) = result {
            return Some(n);
        }
    }
    None
}

/// Exact times, likes and lengths for videos of a list, and with `counted` their comments.
/// `stale` are addresses of dated videos whose counts are old.
async fn complete(
    records: &mut [Record],
    counted: bool,
    stale: &HashSet<String>,
    http: &dyn Fetcher,
) {
    let slots = Semaphore::new(AT_ONCE);
    complete_with(records, counted, stale, http, &slots).await;
}

async fn complete_with(
    records: &mut [Record],
    counted: bool,
    stale: &HashSet<String>,
    http: &dyn Fetcher,
    slots: &Semaphore,
) {
    // A proxy that stalls costs the exact time of the rest, not the whole list.
    let until = Instant::now() + PLAYERS;
    let load = |record: &Record| {
        let id = record.url[watch("").len()..].to_owned();
        let dated = record.published_date.is_some();
        // What only the feed named still lacks its length.
        let late = stale.contains(&record.url);
        let timed = dated && record.fields.contains_key("kind") && !late;
        async move {
            let _slot = slots.acquire().await.ok();
            let about = json!({ "videoId": id });
            let details = async {
                if timed {
                    return Value::Null;
                }
                let player = ask(http, "player", DETAILS, about.clone());
                // The page can stand in for the counts, if it is asked in time.
                let by = if late { until - PLAYERS / 2 } else { until };
                timeout_at(by, player)
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .unwrap_or_default()
            };
            let deadline = Instant::now() + Duration::from_millis(1200);
            let count = async {
                if !counted {
                    return None;
                }
                list_count(&id, deadline, http).await
            };
            let (player, mut count) = futures_util::join!(details, count);
            // The player can refuse the exact time and counts. The page still gives the day and these.
            let fallback = (!dated || late) && !player["microformat"].is_object();
            let mut page = None;
            let mut off = false;
            if fallback || (counted && count.is_none()) {
                let watch = ask(http, "next", WATCH, about);
                let by = if fallback { until } else { deadline };
                let data = timeout_at(by, watch)
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .unwrap_or_default();
                off = count.is_none() && comments_off(&data);
                count = prefer_exact(count, panel_count(&data));
                if fallback {
                    page = video(&id, &data).ok();
                }
            }
            ((player, page), count, off)
        }
    };
    let loads: Vec<_> = records
        .iter()
        .enumerate()
        .map(|(i, record)| {
            let fut = load(record);
            async move { (i, fut.await) }
        })
        .collect();
    let mut got: Vec<_> = stream::iter(loads)
        .buffer_unordered(AT_ONCE)
        .collect()
        .await;
    got.sort_unstable_by_key(|(i, _)| *i);
    for (record, (_, ((player, page), count, off))) in records.iter_mut().zip(got) {
        let dated = record.published_date.is_some();
        if let Some(mut page) = page {
            // The list knows more about these.
            for known in ["kind", "followers"] {
                page.fields.remove(known);
            }
            if page.published_date.is_some() {
                record.fields.remove("age");
            }
            // The feed's time is exact, its text not translated.
            if dated {
                page.fields.retain(|key, _| {
                    matches!(key.as_str(), "likes" | "views" | "rounded" | "missing")
                });
            } else {
                record.published_date = page.published_date.take();
            }
            if (!dated || marked(record, "missing", "description"))
                && !marked(&page, "missing", "description")
            {
                record.text = page.text;
                mark(record, "missing", "description", false);
                if dated && !record.text.is_empty() {
                    lacks(record, "original text");
                }
            }
            update(record, page.fields);
        }
        if dated {
            // The rest is known from the feed.
            let mut now = Record::default();
            detail(&mut now, &player);
            if marked(record, "missing", "description")
                && player["videoDetails"]["shortDescription"].is_string()
            {
                record.text = now.text;
                mark(record, "missing", "description", false);
            }
            now.fields.retain(|key, _| match key.as_str() {
                "likes" | "views" | "duration_s" => true,
                "kind" => !record.fields.contains_key("kind"),
                _ => false,
            });
            update(record, now.fields);
        } else {
            detail(record, &player);
            translated(record, &player);
        }
        if counted {
            engagement(record, count, off);
        } else if !has_exact_time(record) {
            lacks(record, "time");
        }
    }
}

/// The page of a channel lacks videos depending on the exit, perhaps those its country may not
/// see. The feed of the same list names them: put them where the feed has them, next to one that
/// both have. One without views stays out, it may yet premiere. These have no `kind` yet.
fn fill(videos: &mut Vec<Record>, feed: &[Record], gaps: &mut Vec<(usize, usize, usize)>) -> bool {
    let place = |videos: &[Record], f: &Record| videos.iter().position(|v| v.url == f.url);
    let shared: Vec<_> = feed.iter().filter_map(|f| place(videos, f)).collect();
    // In another order the feed cannot tell a place.
    let mut seen = HashSet::new();
    if shared.is_empty() || !shared.is_sorted() || !feed.iter().all(|v| seen.insert(&v.url)) {
        return false;
    }
    // Between two shared videos each source may have its own run of videos.
    // Before the first shared video the page comes first, elsewhere the feed does.
    let mut start = 0;
    let mut gap = |end: usize, added: usize| {
        if added > 0 && start + added < end {
            let split = if start == 0 {
                end - added
            } else {
                start + added
            };
            gaps.push((start, split, end));
        }
        start = end + 1;
    };
    let mut at = shared[0];
    let mut added = 0;
    for video in feed {
        if let Some(there) = place(videos, video) {
            gap(there, added);
            added = 0;
            at = there + 1;
        } else if video.fields.get("views").is_some_and(|n| *n != 0) {
            videos.insert(at, video.clone());
            added += 1;
            at += 1;
        }
    }
    gap(videos.len(), added);
    true
}

fn dated(record: &Record) -> bool {
    let time = record.published_date.as_deref();
    time.is_some_and(|s| s.ends_with('Z'))
}

fn newest_first(videos: &[Record]) -> bool {
    videos.iter().all(dated) && videos.is_sorted_by(|x, y| x.published_date >= y.published_date)
}

/// Put the videos in front that the page does not have yet. How many, or nothing when the list
/// cannot tell: it shares no video with the page, or each has newer ones of its own. A video of
/// neither age nor views may yet premiere.
fn lead(videos: &mut Vec<Record>, list: &[Record]) -> Option<usize> {
    let place = |r: &Record| videos.iter().position(|v| v.url == r.url);
    let (ahead, there) = list
        .iter()
        .enumerate()
        .find_map(|(i, r)| Some((i, place(r)?)))?;
    let out = |r: &&Record| {
        r.fields.contains_key("age") || r.fields.get("views").is_some_and(|n| *n != 0)
    };
    let newer: Vec<_> = list[..ahead].iter().filter(out).cloned().collect();
    if !newer.is_empty() && there > 0 {
        return None;
    }
    let count = newer.len();
    videos.splice(..0, newer);
    Some(count)
}

/// Order only a mixed gap, preserving each source's own sequence. A day or a tie
/// between sources cannot establish which video came first.
fn order_gap(videos: &mut [Record], &(start, split, end): &(usize, usize, usize)) -> bool {
    let Some(run) = videos.get_mut(start..end) else {
        return false;
    };
    let (a, b) = run.split_at(split - start);
    if !newest_first(a)
        || !newest_first(b)
        || a.iter()
            .any(|x| b.iter().any(|y| x.published_date == y.published_date))
    {
        return false;
    }
    run.sort_by(|x, y| y.published_date.cmp(&x.published_date));
    true
}

/// The channel feed dates the channel itself. Its uploads playlist dates the playlist.
async fn channel_feed(id: &str, http: &dyn Fetcher) -> Option<(Option<String>, Vec<Record>)> {
    let xml = feed_xml("channel_id", id, http).await?;
    let header = xml.split("<entry>").next()?;
    // Only the feed header drops the UC prefix. The entries keep it.
    let channel = between(header, "<yt:channelId>", "<")?;
    if channel != id && Some(channel) != id.strip_prefix("UC") {
        return None;
    }
    Some((
        between(header, "<published>", "<").and_then(utc),
        feed(&xml),
    ))
}

/// The tab that an answer shows, and the ones there are, by the end of their address.
fn tabs(data: &Value) -> (Option<&str>, Vec<(&str, &str)>) {
    let all = find(data, "tabRenderer").into_iter().filter_map(|tab| {
        let url = str_at(tab, "/endpoint/commandMetadata/webCommandMetadata/url");
        let params = str_at(tab, "/endpoint/browseEndpoint/params");
        Some((url.rsplit_once('/')?.1, params, tab["selected"] == true))
    });
    let all: Vec<_> = all.collect();
    let shown = all.iter().find(|(.., selected)| *selected).map(|t| t.0);
    (shown, all.into_iter().map(|t| (t.0, t.1)).collect())
}

/// Brands may have a front page of their own, `/user/NAME/custom`, below which are the tabs.
/// The address without it.
fn plain_channel(address: &str) -> String {
    let mut parts: Vec<_> = address.split('/').collect();
    // `https:`, nothing, the host, perhaps `user` or `c`, and the name.
    let named = parts.get(3).is_some_and(|p| p.starts_with('@'));
    let front = if named { 4 } else { 5 };
    if parts.get(front) == Some(&"custom") {
        parts.remove(front);
    }
    parts.join("/")
}

async fn read_channel(
    url: &Url,
    tab: &str,
    limit: Option<usize>,
    http: &dyn Fetcher,
) -> SondeResult<Vec<Record>> {
    // The page answers in the tab of the address; `videos` is asked for by name.
    let named: Vec<_> = path(url)
        .iter()
        .take_while(|p| !matches!(**p, "featured" | "about" | "live"))
        .copied()
        .collect();
    let mut address = format!("{SITE}/{}", named.join("/"));
    if !address.ends_with(&format!("/{tab}")) {
        address += &format!("/{tab}");
    }
    let resolve = |url: String| ask(http, "navigation/resolve_url", "", json!({ "url": url }));
    let mut found = resolve(address).await?;
    if let Some(to) = found.pointer("/endpoint/urlEndpoint/url") {
        found = resolve(plain_channel(to.as_str().unwrap_or_default())).await?;
    }
    let found = &found["endpoint"]["browseEndpoint"];
    let id = str_at(found, "/browseId");
    if !id.starts_with("UC") {
        return Err(upstream("the channel address did not resolve"));
    }
    let list = |tab: &str| {
        let kind = match tab {
            "shorts" => "UUSH",
            "streams" => "UULV",
            _ => "UULF",
        };
        format!("{kind}{}", &id[2..])
    };
    let show = |params: &str| {
        ask(
            http,
            "browse",
            "",
            json!({ "browseId": id, "params": params }),
        )
    };
    // Nobody asked for videos: then their order is no matter either.
    let ordered = limit != Some(0);
    let shown_as = async |feed: &str| match ordered {
        true => own_list(feed, http).await,
        false => None,
    };
    let feed = list(tab);
    let (data, mut fresh, mut order, channel_data) = futures_util::join!(
        show(str_at(found, "/params")),
        newest(&feed, http),
        shown_as(&feed),
        channel_feed(id, http)
    );
    let mut data = data?;
    let mut listed = tab;
    // A channel without long videos may have shorts or streams.
    let (shown, others) = tabs(&data);
    if shown != Some(tab) {
        let other = ["videos", "shorts", "streams"]
            .into_iter()
            .find_map(|name| {
                let other = others.iter().find(|(tab, _)| *tab == name)?;
                Some((name, other.1.to_owned()))
            });
        match other {
            Some((name, params)) => {
                let feed = list(name);
                listed = name;
                let (tab, fed, own) =
                    futures_util::join!(show(&params), newest(&feed, http), shown_as(&feed));
                (data, fresh, order) = (tab?, fed, own);
            }
            None => (fresh, order) = (None, None),
        }
    }
    if first(&data, "channelMetadataRenderer")["externalId"] != id {
        return Err(upstream("YouTube did not confirm the requested channel"));
    }
    let about_token = find(&data["header"], "showEngagementPanelEndpoint")
        .into_iter()
        .find_map(|e| first(e, "token").as_str().map(str::to_owned));
    let slots = Semaphore::new(AT_ONCE);
    let about_slot = about_token.as_ref().and_then(|_| slots.try_acquire().ok());
    let about = async {
        let _slot = about_slot;
        match about_token {
            Some(token) => ask(http, "browse", "", json!({ "continuation": token }))
                .await
                .unwrap_or_default(),
            None => Value::Null,
        }
    };
    // Without an answer in time the translated words stay.
    let own = tokio::time::timeout(
        Duration::from_millis(1500),
        ask(http, "browse", OWN_WORDS, json!({ "browseId": id })),
    );
    let list_and_complete = async {
        let grid = first(&data, "richGridRenderer");
        let (own, videos) = futures_util::join!(own, all("browse", grid, limit.unwrap_or(0), http));
        let (mut videos, cut) = videos?;
        // Another tab than asked for has another feed. The page puts live and coming streams first,
        // the feed does not.
        let empty_playlist = fresh.as_ref().is_some_and(Vec::is_empty);
        let mut fresh = fresh.unwrap_or_default();
        let mut gaps = Vec::new();
        let first_shown = videos.first().map(|v| v.url.clone());
        let same_tab = listed != "streams" && tabs(&data).0 == Some(listed);
        let ahead = match order {
            Some(order) if same_tab => lead(&mut videos, &order),
            _ => None,
        };
        let mut checked =
            same_tab && fill(&mut videos, &fresh, &mut gaps) && (!ordered || ahead.is_some());
        let own = own.ok().and_then(Result::ok).unwrap_or_default();
        let own = &own["metadata"]["channelMetadataRenderer"];
        let mut only_translated = false;
        if let Some(said) = data.pointer_mut("/metadata/channelMetadataRenderer") {
            for key in ["title", "description"] {
                let words = str_at(own, &format!("/{key}")).trim();
                let only_empty =
                    key == "description" && own[key].is_string() && !said[key].is_string();
                if own["externalId"] == id && (!words.is_empty() || only_empty) {
                    said[key] = own[key].clone();
                } else {
                    only_translated |= said[key].as_str().is_some_and(|w| !w.trim().is_empty());
                }
            }
        }
        let meta = first(&data, "channelMetadataRenderer");
        let author = str_at(meta, "/title");
        if author.is_empty() {
            return Err(upstream("the page describes no channel"));
        }
        let author_url = str_at(meta, "/vanityChannelUrl").replace("http://", "https://");
        let author_handle = handle(&author_url);
        let (created, recent) = channel_data.unwrap_or_default();
        fresh.extend(recent);
        let mut stale = HashSet::new();
        for video in &mut videos {
            let views = |r: &Record| r.fields.get("views").and_then(Value::as_u64);
            let shown = views(video).unwrap_or(0);
            // Both feeds can have it, one newer than the other.
            let mut fed = 0;
            let url = video.url.clone();
            for known in fresh.iter().filter(|f| f.url == url) {
                fed = fed.max(views(known).unwrap_or(0));
                video.fields.remove("age");
                update(video, known.fields.clone());
                // As its owner wrote it, not translated.
                video.title.clone_from(&known.title);
                if !marked(known, "missing", "description") {
                    video.text.clone_from(&known.text);
                    mark(video, "missing", "description", false);
                }
                video.published_date.clone_from(&known.published_date);
            }
            // The feeds lag by hours, which is most of the life of a new video. The page's count is
            // rounded, but never up. When it is far ahead, the player has to say.
            if video.published_date.is_some() && shown * 100 > fed * 103 {
                stale.insert(url);
            }
            video.fields.extend(fields([
                ("author", author.into()),
                ("author_url", author_url.as_str().into()),
                ("channel_id", id.into()),
                ("handle", author_handle.into()),
            ]));
        }
        let listed_count = videos.len();
        // Resolve from both feeds before truncating, then use any exact player times.
        gaps.retain(|gap| !order_gap(&mut videos, gap));
        if let Some(limit) = limit {
            videos.truncate(limit);
            gaps.retain(|&(start, _, _)| start < videos.len());
            complete_with(&mut videos, true, &stale, http, &slots).await;
            gaps.retain(|gap| !order_gap(&mut videos, gap));
            // The list may be sorted by something else: only the exact times say that it is not.
            if ahead > Some(0) {
                let upto = videos
                    .iter()
                    .position(|v| Some(&v.url) == first_shown.as_ref());
                checked &= upto.is_some_and(|i| newest_first(&videos[..=i]));
            }
        } else {
            only_listed(&mut videos);
        }
        let kind = match listed {
            "shorts" => "short",
            "streams" => "live",
            _ => "video",
        };
        for video in &mut videos {
            video.fields.entry("kind").or_insert(kind.into());
        }
        SondeResult::Ok((
            videos,
            listed_count,
            cut,
            only_translated,
            created,
            empty_playlist,
            checked,
            gaps,
        ))
    };
    let (about, result) = futures_util::join!(about, list_and_complete);
    let (videos, listed_count, cut, only_translated, created, empty_playlist, checked, gaps) =
        result?;
    let mut out = vec![channel(&data, &about)?];
    if only_translated {
        lacks(&mut out[0], "original text");
    }
    let complete_page = empty_playlist
        && !cut
        && !marked(&out[0], "rounded", "posts")
        && out[0].fields.get("posts").and_then(Value::as_u64) == Some(listed_count as u64);
    out[0].cut = cut;
    out[0].fields.insert("channel_id".into(), id.into());
    if let Some(time) = created {
        out[0].fields.insert("joined".into(), time.into());
    }
    if limit != Some(0) && !complete_page && (!checked || !gaps.is_empty()) {
        lacks(&mut out[0], "unchecked order");
    }
    out.extend(videos);
    Ok(out)
}

fn channel(data: &Value, about: &Value) -> SondeResult<Record> {
    let own = first(data, "channelMetadataRenderer");
    let name = str_at(own, "/title");
    if name.is_empty() {
        return Err(upstream("the page describes no channel"));
    }
    let more = first(about, "aboutChannelViewModel");
    let url = str_at(own, "/vanityChannelUrl").replace("http://", "https://");
    let mut text = str_at(own, "/description").trim().to_owned();
    let links = find(&more["links"], "channelExternalLinkViewModel").into_iter();
    let links = links.map(|l| format!("- {}: {}", label(&l["title"]), label(&l["link"])));
    let links: Vec<_> = links.collect();
    if !links.is_empty() {
        text += &format!("\n\nLinks:\n\n{}", links.join("\n"));
    }
    let total = |key: &str| count(str_at(more, key));
    let title = &first(&data["header"], "pageHeaderViewModel")["title"];
    let title = &title["dynamicTextViewModel"]["text"];
    let icons = find(title, "imageName");
    // The badge stands behind the name, a note for the official channel of an artist. Only a
    // name without any icon says that there is none: another icon may be a badge we do not know.
    let known = |icon: &&Value| **icon == "CHECK_CIRCLE_FILLED" || **icon == "AUDIO_BADGE";
    let verified = if str_at(title, "/content").is_empty() {
        None
    } else if icons.is_empty() {
        Some(false)
    } else {
        icons.iter().any(known).then_some(true)
    };
    let joined = label(&more["joinedDateText"]);
    let mut record = Record {
        title: name.to_owned(),
        text,
        fields: fields([
            ("kind", "channel".into()),
            ("handle", handle(&url).into()),
            ("location", more["country"].clone()),
            ("joined", date(&joined).into()),
            ("verified", verified.into()),
        ]),
        url,
        ..Record::default()
    };
    if verified.is_none() {
        lacks(&mut record, "verified");
    }
    if let Some(description) = own["description"].as_str() {
        record
            .fields
            .insert("description".into(), description.into());
    } else {
        lacks(&mut record, "description");
    }
    let spoken = find(&data["header"], "accessibilityLabel")
        .into_iter()
        .filter_map(Value::as_str)
        .find(|s| s.ends_with(" subscribers"))
        .and_then(count);
    put(
        &mut record,
        "followers",
        prefer_exact(total("/subscriberCountText"), spoken),
    );
    put(&mut record, "posts", total("/videoCountText"));
    put(&mut record, "views", total("/viewCountText"));
    Ok(record)
}

/// A hashtag or playlist: its name, then its videos in YouTube's order.
async fn read_list(
    url: &Url,
    browse: Value,
    limit: Option<usize>,
    http: &dyn Fetcher,
) -> SondeResult<Vec<Record>> {
    let data = ask(http, "browse", "", browse).await?;
    let (mut videos, cut) = all("browse", &data["contents"], limit.unwrap_or(0), http).await?;
    let title = [
        str_at(&data["header"], "/pageHeaderRenderer/pageTitle"),
        str_at(&data, "/metadata/playlistMetadataRenderer/title"),
    ];
    let title = title.into_iter().find(|t| !t.is_empty());
    let Some(title) = title.filter(|_| !videos.is_empty()) else {
        return Err(upstream("the page describes no list"));
    };
    if let Some(limit) = limit {
        videos.truncate(limit);
        complete(&mut videos, true, &HashSet::new(), http).await;
    } else {
        only_listed(&mut videos);
    }
    let head = Record {
        title: title.to_owned(),
        url: url.to_string(),
        fields: fields([("kind", "community".into())]),
        cut,
        ..Record::default()
    };
    Ok(std::iter::once(head).chain(videos).collect())
}

/// YouTube offers five age filters. Use the narrowest one containing the requested interval.
const WINDOWS: [i64; 5] = [3600, 86400, 7 * 86400, 30 * 86400, 365 * 86400];

fn filter(window: Option<usize>) -> String {
    STANDARD.encode(match window {
        Some(i) => vec![0x12, 4, 8, i as u8 + 1, 0x10, 1],
        None => vec![0x12, 2, 0x10, 1],
    })
}

/// The old upload-date sort still returns popular videos from months ago. For newest first,
/// start in the last hour, widen as needed and order by the player timestamps.
async fn search(req: &SearchRequest, http: &dyn Fetcher) -> SondeResult<Vec<Record>> {
    let now = Utc::now();
    let relative = req.time_range.and_then(|r| {
        DateTime::from_timestamp(now.timestamp() - i64::from(web::days(r)) * 86400, 0)
    });
    let since = relative.max(req.published_after);
    let widest = since.and_then(|t| WINDOWS.iter().position(|&s| (now - t).num_seconds() <= s));
    let early = (0..widest.unwrap_or(2).min(2)).filter(|_| req.newest_first);
    let windows = early.map(Some).chain([widest]);
    let wanted = req.max_results.min(100);
    let counted = req.search_depth == SearchDepth::Advanced;
    let mut seen = HashSet::new();
    let mut hits = Vec::new();
    let mut partial = false;
    for window in windows {
        let query = json!({ "query": req.query, "params": filter(window) });
        let start = ask(http, "search", "", query).await?;
        if !start["contents"]["twoColumnSearchResultsRenderer"].is_object() {
            return Err(upstream("YouTube returned no search page"));
        }
        let (mut rows, cut) = all("search", &start, wanted, http).await?;
        partial |= cut;
        rows.retain(|r| !seen.contains(&r.url));
        let mut rows = rows.into_iter();
        let lower = window
            .filter(|w| Some(*w) != widest)
            .and_then(|i| DateTime::from_timestamp(now.timestamp() - WINDOWS[i], 0))
            .or(since);
        for _ in 0..3 {
            let left = wanted.saturating_sub(hits.len());
            let count = if req.newest_first { rows.len() } else { left };
            let mut batch: Vec<_> = rows.by_ref().take(count).collect();
            if batch.is_empty() {
                break;
            }
            complete(&mut batch, counted, &HashSet::new(), http).await;
            for row in batch {
                if let Some(after) = lower {
                    let date = row.published_date.as_deref().unwrap_or_default();
                    let day = after.format("%Y-%m-%d").to_string();
                    let exact = DateTime::parse_from_rfc3339(date);
                    partial |=
                        exact.is_err() && window == widest && (date.is_empty() || date == day);
                    if exact.map_or(date <= day.as_str(), |time| time < after) {
                        continue;
                    }
                }
                seen.insert(row.url.clone());
                hits.push(row);
            }
        }
        if hits.len() >= wanted {
            break;
        }
        partial |= window == widest && (rows.len() > 0 || next(&start).is_some());
    }
    if req.newest_first {
        hits.sort_by(|a, b| b.published_date.cmp(&a.published_date));
        hits.truncate(wanted);
    }
    if partial && hits.len() < wanted {
        let first = hits
            .first_mut()
            .ok_or_else(|| upstream("YouTube returned no dated results"))?;
        first.cut = true;
    }
    Ok(hits)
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
        search(req, http).await
    }
    fn reads(&self, url: &Url) -> bool {
        target(url).is_some()
    }
    async fn read(
        &self,
        url: &Url,
        limit: Option<usize>,
        http: &dyn Fetcher,
    ) -> SondeResult<Vec<Record>> {
        match target(url) {
            Some(Target::Channel(tab)) => read_channel(url, tab, limit, http).await,
            Some(Target::Video(id)) => {
                let asked = |key| url.query_pairs().find(|(k, _)| k == key).map(|(_, v)| v);
                let lang = asked("cc_lang_pref");
                let words_too = asked("cc_load_policy").is_none_or(|v| v != "0");
                read_video(&id, limit.unwrap_or(0), lang.as_deref(), words_too, http).await
            }
            Some(Target::Playlist(id)) => {
                let list = json!({ "browseId": format!("VL{id}") });
                read_list(url, list, limit, http).await
            }
            Some(Target::Hashtag) => {
                let url_only = json!({ "url": url.as_str() });
                let tag = ask(http, "navigation/resolve_url", "", url_only).await?;
                let tag = &tag["endpoint"]["browseEndpoint"];
                let list = json!({ "browseId": tag["browseId"], "params": tag["params"] });
                read_list(url, list, limit, http).await
            }
            None => Err(SondeError::invalid("not a video, channel or list")),
        }
    }
}

#[cfg(test)]
#[path = "youtube_tests.rs"]
mod tests;
