//! Public TikTok profiles, videos with their captions and comments, and popular videos of a
//! hashtag, from the data in its pages and the lists that its own pages ask for.
//!
//! What to ask and where the fields are was read from yt-dlp and, for the comments, from
//! last30days; see THIRD_PARTY.md.

use crate::embedded::{find, first, headline, host, json_after, path, send, unix, upstream};
use crate::web::{self, fields, text as str_at};
use futures_util::{StreamExt, stream, try_join};
use serde_json::{Value, json};
use sonde_proto::{
    BrowserProfile, FetchRequest, Fetcher, Record, SearchRequest, SearchTopic, SondeError,
    SondeResult, Source, Url, Utc, async_trait,
};
use std::time::{Duration, Instant};
use tokio::time::timeout;

/// Longer lists end here, so that a part arrives before the caller gives up.
const PATIENCE: Duration = Duration::from_secs(12);

pub(crate) struct TikTok;

enum Target<'a> {
    Profile(&'a str),
    Video(&'a str),
    Tag(&'a str),
    /// Leads to a video.
    Short,
}

fn target(url: &Url) -> Option<Target<'_>> {
    match (host(url), &path(url)[..]) {
        ("tiktok.com", ["tag", tag]) => Some(Target::Tag(tag)),
        ("tiktok.com", ["t", _]) | ("vm.tiktok.com" | "vt.tiktok.com", [_]) => Some(Target::Short),
        ("tiktok.com", [name]) => Some(Target::Profile(name.strip_prefix('@')?)),
        ("tiktok.com", [name, "video" | "photo", id]) if name.starts_with('@') => {
            Some(Target::Video(id))
        }
        _ => None,
    }
}

/// Asked as Firefox: TikTok turns our Chrome away from the pages of videos.
async fn page(http: &dyn Fetcher, url: Url) -> SondeResult<String> {
    within(8_000, http, url).await
}

async fn within(timeout_ms: u64, http: &dyn Fetcher, url: Url) -> SondeResult<String> {
    let mut req = FetchRequest::new(url);
    req.profile = BrowserProfile::Firefox151;
    req.timeout_ms = timeout_ms;
    send(http, req).await
}

fn home(name: &str) -> String {
    format!("https://www.tiktok.com/@{name}")
}

/// Exact numbers come as text. Those that come as numbers are rounded from ten thousand on, and
/// then they are none.
fn count(item: &Value, key: &str) -> Value {
    let exact = str_at(&item["statsV2"], &format!("/{key}")).parse::<u64>();
    let small = || item["stats"][key].as_u64().filter(|n| *n < 10_000);
    exact.ok().or_else(small).into()
}

/// Names the counts that are not there.
fn lacks_counts(record: &mut Record, names: &[&str]) {
    let fields = &record.fields;
    let gone = names.iter().filter(|name| !fields.contains_key(**name));
    let gone: Vec<_> = gone.copied().collect();
    if !gone.is_empty() {
        web::lacks(record, &gone);
    }
}

/// The flat description loses line breaks. Only replace it when every word survives.
fn caption(item: &Value) -> String {
    let flat = str_at(item, "/desc");
    if flat.trim().is_empty() || flat.contains(['\n', '\r']) {
        return flat.to_owned();
    }
    let Some(parts) = item["contents"].as_array() else {
        return flat.to_owned();
    };
    let lines = parts
        .iter()
        .map(|line| line["desc"].as_str())
        .collect::<Option<Vec<_>>>();
    if let Some(lines) = lines {
        let caption = lines.join("\n");
        if caption.split_whitespace().eq(flat.split_whitespace()) {
            return caption;
        }
    }
    flat.to_owned()
}

fn video(item: &Value) -> Option<Record> {
    let (name, id) = (str_at(item, "/author/uniqueId"), str_at(item, "/id"));
    if name.is_empty() || id.is_empty() {
        return None;
    }
    let text = caption(item);
    let shown = item["imagePost"]["images"].as_array();
    let images: Vec<_> = shown
        .into_iter()
        .flatten()
        .map(|i| str_at(i, "/imageURL/urlList/0"))
        .filter(|url| !url.is_empty())
        .map(|url| json!({ "type": "image", "url": url }))
        .collect();
    // One without its address would be gone without a word, and photos are never none.
    let unread = images.len() < shown.map_or(0, Vec::len)
        || images.is_empty() && item["imagePost"].is_object();
    let missing = unread.then(|| json!(["media"]));
    let (kind, part) = match item["imagePost"].is_object() {
        true => ("post", "photo"),
        false => ("video", "video"),
    };
    let lang = Some(str_at(item, "/textLanguage")).filter(|l| *l != "un");
    let seconds = item["video"]["duration"].as_u64().filter(|s| *s > 0);
    let mut record = Record {
        topic: SearchTopic::Post,
        title: format!("{name}: {}", headline(&text)),
        url: format!("{}/{part}/{id}", home(name)),
        text,
        published_date: unix(&item["createTime"]),
        fields: fields([
            (
                "author",
                match str_at(item, "/author/nickname") {
                    "" => name.into(),
                    full => full.into(),
                },
            ),
            ("handle", name.into()),
            ("author_url", home(name).into()),
            ("kind", kind.into()),
            ("likes", count(item, "diggCount")),
            ("comments", count(item, "commentCount")),
            ("shares", count(item, "shareCount")),
            ("views", count(item, "playCount")),
            ("lang", lang.into()),
            ("duration_s", seconds.into()),
            ("media", images.into()),
            ("missing", missing.into()),
        ]),
        ..Record::default()
    };
    lacks_counts(&mut record, &["likes", "comments", "shares", "views"]);
    if !item["desc"].is_string() {
        web::lacks(&mut record, &["text"]);
    }
    Some(record)
}

/// What a page holds for its own scripts.
fn data(html: &str) -> Value {
    let found = json_after(html, "id=\"__UNIVERSAL_DATA_FOR_REHYDRATION__\"");
    found.into_iter().next().unwrap_or_default()
}

fn account(info: &Value) -> Option<Record> {
    let user = &info["user"];
    let name = str_at(user, "/uniqueId");
    if name.is_empty() {
        return None;
    }
    let mut record = Record {
        title: str_at(user, "/nickname").to_owned(),
        url: home(name),
        text: str_at(user, "/signature").trim().to_owned(),
        fields: fields([
            ("kind", "account".into()),
            ("handle", name.into()),
            ("followers", count(info, "followerCount")),
            ("following", count(info, "followingCount")),
            ("posts", count(info, "videoCount")),
            ("likes", count(info, "heartCount")),
            ("verified", user["verified"].clone()),
            ("private", user["privateAccount"].clone()),
            ("website", str_at(user, "/bioLink/link").into()),
            (
                "category",
                str_at(user, "/commerceUserInfo/category").into(),
            ),
        ]),
        ..Record::default()
    };
    lacks_counts(&mut record, &["followers", "following", "posts", "likes"]);
    Some(record)
}

/// A video published on the full second ends one page and starts the next.
fn add(out: &mut Vec<Record>, items: &[Value]) {
    for new in items.iter().filter_map(video) {
        if out.iter().all(|old| old.url != new.url) {
            out.push(new);
        }
    }
}

/// The account, then its videos, newest first. Pinned ones stay where their date belongs.
async fn profile(http: &dyn Fetcher, name: &str, limit: Option<usize>) -> SondeResult<Vec<Record>> {
    let started = Instant::now();
    let html = page(http, web::url(&home(name))?).await?;
    let data = data(&html);
    let info = first(&data, "userInfo");
    let mut out = vec![account(info).ok_or_else(|| upstream("the page names no user"))?];
    let id = str_at(info, "/user/secUid");
    let mut before = Utc::now().timestamp_millis();
    while limit.is_none_or(|n| out.len() <= n) && info["user"]["privateAccount"] != true {
        let query = [
            ("aid", "1988"),
            ("count", "15"),
            ("type", "1"),
            ("secUid", id),
            ("cursor", &before.to_string()),
        ];
        let url = web::with_query("https://www.tiktok.com/api/creator/item_list/", &query)?;
        let list = match page(http, url).await.and_then(|b| web::parse(b.as_bytes())) {
            Ok(list) if started.elapsed() < PATIENCE => list,
            Err(e) if out.len() == 1 => return Err(e),
            _ => {
                out[0].cut = true;
                break;
            }
        };
        let items = list["itemList"].as_array().map_or(&[][..], Vec::as_slice);
        add(&mut out, items);
        let last = items.last().and_then(|i| i["createTime"].as_i64());
        match last.map(|seconds| seconds * 1000) {
            Some(last) if last < before && list["hasMorePrevious"] == true => before = last,
            _ => break,
        }
        if limit.is_none() {
            break;
        }
    }
    Ok(out)
}

/// The embed of an account or a hashtag, which lists about ten videos without their dates.
async fn embed(http: &dyn Fetcher, what: &str) -> SondeResult<Value> {
    let url = web::url(&format!("https://www.tiktok.com/embed/{what}"))?;
    let html = page(http, url).await?;
    let data = json_after(&html, "id=\"__FRONTITY_CONNECT_STATE__\"");
    Ok(data.into_iter().next().unwrap_or_default())
}

/// Used when the page of an account refuses. Pinned videos lead the list, so the ids, which
/// grow with time, give the order.
fn embedded_profile(data: &Value) -> Option<Vec<Record>> {
    let user = first(data, "userInfo");
    let mut out = vec![account(&json!({ "user": user, "stats": user }))?];
    out[0].cut = true;
    let videos = first(data, "videoList").as_array().into_iter().flatten();
    let mut videos: Vec<_> = videos.collect();
    videos.sort_by_key(|v| std::cmp::Reverse(str_at(v, "/id").parse::<u64>().ok()));
    out.extend(videos.into_iter().filter_map(|v| {
        let mut video = video(&json!({ "id": v["id"], "desc": v["desc"], "author": user,
            "stats": { "playCount": v["playCount"] } }))?;
        web::lacks(&mut video, &["time"]);
        Some(video)
    }));
    Some(out)
}

/// The page also holds videos that play next, so only the one with this id counts.
fn item<'a>(data: &'a Value, id: &str) -> Option<&'a Value> {
    find(data, "itemStruct").into_iter().find(|i| i["id"] == id)
}

fn from_page(html: &str, id: &str) -> SondeResult<Value> {
    let data = data(html);
    if let Some(found) = item(&data, id) {
        return Ok(found.clone());
    }
    if first(&data, "webapp.video-detail")["statusCode"] == 10204 {
        return Err(SondeError::not_found("public video", id));
    }
    Err(upstream("the page holds no video"))
}

async fn load(http: &dyn Fetcher, url: Url, id: Option<&str>) -> SondeResult<Value> {
    // A short link may lead to either route. Only the final URL identifies its own
    // post among the recommendations on the page.
    let (url, redirected) = if id.is_none() {
        let mut req = FetchRequest::new(url);
        req.profile = BrowserProfile::Firefox151;
        req.timeout_ms = 8_000;
        let response = http.fetch(req).await?;
        (response.final_url.clone(), Some(response))
    } else {
        (url, None)
    };
    let Some(Target::Video(actual)) = target(&url) else {
        return Err(upstream("the link did not lead to a TikTok post"));
    };
    if id.is_some_and(|id| id != actual) {
        return Err(upstream("unexpected TikTok post"));
    }
    // The photo route often serves only the app shell. Try its video route first.
    if let [name, "photo", _] = path(&url)[..] {
        let mut video = url.clone();
        video.set_path(&format!("/{name}/video/{actual}"));
        if let Ok(html) = page(http, video).await
            && let Ok(found) = from_page(&html, actual)
        {
            return Ok(found);
        }
    }
    match redirected {
        Some(response) => from_page(&String::from_utf8_lossy(&web::good(response)?.body), actual),
        None => from_page(&page(http, url.clone()).await?, actual),
    }
}

/// The words of WebVTT subtitles.
fn spoken(vtt: &str) -> String {
    // Only what follows a time is spoken, up to the next empty line.
    let mut timed = false;
    let words = vtt.lines().filter(|line| {
        let time = line.contains("-->");
        timed = time || timed && !line.is_empty();
        timed && !time
    });
    let words = words.map(str::trim).filter(|line| !line.is_empty());
    words.collect::<Vec<_>>().join(" ")
}

/// Language and address of the captions in the language of the video.
fn captions(item: &Value) -> Option<(&str, Url)> {
    let all = item["video"]["claInfo"]["captionInfos"].as_array()?;
    let vtt = || all.iter().filter(|c| c["captionFormat"] == "webvtt");
    let own = vtt().find(|c| c["isOriginalCaption"] == true);
    let one = own.or_else(|| vtt().next())?;
    Some((
        str_at(one, "/languageCode"),
        Url::parse(str_at(one, "/url")).ok()?,
    ))
}

async fn watch(http: &dyn Fetcher, url: Url, id: Option<&str>) -> SondeResult<Record> {
    let item = load(http, url, id).await?;
    let mut record = video(&item).ok_or_else(|| upstream("the video names no author"))?;
    if let Some((language, url)) = captions(&item) {
        match page(http, url).await {
            Ok(vtt)
                if vtt.trim_start_matches('\u{feff}').split_whitespace().next()
                    != Some("WEBVTT") =>
            {
                web::lacks(&mut record, &["transcript"]);
            }
            Ok(vtt) => {
                let words = spoken(&vtt);
                // Captions without a word are whole: nobody speaks.
                if !words.is_empty() {
                    record.text += &format!("\n\n## Transcript\n\n{words}");
                    record.fields.insert("transcript".into(), language.into());
                }
            }
            Err(e) => {
                tracing::debug!(code = %e.code, "no transcript");
                web::lacks(&mut record, &["transcript"]);
            }
        }
    }
    Ok(record)
}

/// Picture and sticker comments can have no text. Keep the actual attachment, including
/// when the author also wrote something.
fn attachments(c: &Value) -> Value {
    let mut media = Vec::new();
    for image in c["image_list"].as_array().into_iter().flatten() {
        let url = str_at(image, "/origin_url/url_list/0");
        if !url.is_empty() {
            media.push(json!({"type": "image", "url": url}));
        }
    }
    let sticker = &c["cmt_sticker_struct"];
    for kind in ["animated_url", "static_url"] {
        let url = str_at(&sticker[kind], "/high_resolution_url/url_list/0");
        if !url.is_empty() {
            media.push(json!({"type": "image", "url": url, "sticker": true}));
            break;
        }
    }
    media.into()
}

fn comment(video: &str, c: &Value) -> Record {
    let handle = str_at(c, "/user/unique_id");
    let name = str_at(c, "/user/nickname");
    let text = str_at(c, "/text");
    let profile = (!handle.is_empty()).then(|| home(handle));
    let media = attachments(c);
    let empty = text.trim().is_empty() && media.as_array().is_none_or(Vec::is_empty);
    let mut record = Record {
        topic: SearchTopic::Post,
        title: format!("{name}: {}", headline(text)),
        // As in the links that TikTok makes for sharing a comment.
        url: format!("{video}?share_comment_id={}", str_at(c, "/cid")),
        text: text.to_owned(),
        published_date: unix(&c["create_time"]),
        fields: fields([
            ("parent_url", video.into()),
            ("author", name.into()),
            ("handle", handle.into()),
            ("author_url", profile.into()),
            ("likes", c["digg_count"].clone()),
            ("replies", c["reply_comment_total"].clone()),
            ("media", media),
        ]),
        ..Record::default()
    };
    if empty {
        web::lacks(&mut record, &["text"]);
    }
    record
}

/// TikTok can return fewer than 50 comments even when asked for 100. Read overlapping
/// windows at offsets 0, 50 and 100 for ranking, then continue if the caller needs more.
async fn comments(
    http: &dyn Fetcher,
    id: &str,
    wanted: usize,
    all: &mut Vec<Value>,
) -> SondeResult<()> {
    let (mut cursor, mut empty) = (0, 0);
    while wanted > 0 && (cursor < 150 || all.len() < wanted) {
        let query = [
            ("aid", "1988"),
            ("aweme_id", id),
            ("count", if cursor == 0 { "100" } else { "50" }),
            ("cursor", &cursor.to_string()),
        ];
        let url = web::with_query("https://www.tiktok.com/api/comment/list/", &query)?;
        let mut list = web::parse(within(3_000, http, url).await?.as_bytes())?;
        if list["status_code"] != 0 {
            return Err(upstream("TikTok refuses the comments"));
        }
        cursor += 50;
        // Somewhere in the middle TikTok says that this was all, or has nothing new on a page. The
        // next one goes on, so only two without any are the end.
        let before = all.len();
        for new in list["comments"].as_array_mut().into_iter().flatten() {
            if !str_at(new, "/cid").is_empty() && all.iter().all(|old| old["cid"] != new["cid"]) {
                all.push(new.take());
            }
        }
        empty = if all.len() > before { 0 } else { empty + 1 };
        if empty == 2 || list["total"].as_u64().is_some_and(|total| total <= cursor) {
            break;
        }
    }
    Ok(())
}

/// The video, then as many comments as wanted.
async fn thread(
    http: &dyn Fetcher,
    url: Url,
    id: Option<&str>,
    limit: Option<usize>,
) -> SondeResult<Vec<Record>> {
    let started = Instant::now();
    let wanted = limit.unwrap_or(0);
    let mut said = Vec::new();
    let mut ask = async |id: &str| {
        let left = PATIENCE.saturating_sub(started.elapsed());
        let asked = timeout(left, comments(http, id, wanted, &mut said)).await;
        asked.unwrap_or_else(|_| Err(SondeError::timeout("comments", PATIENCE.as_millis() as u64)))
    };
    let video = watch(http, url, id);
    let (mut record, asked) = match id {
        Some(id) => try_join!(video, async { Ok(ask(id).await) })?,
        // Only the page tells which video a short link means.
        None => {
            let record = video.await?;
            let id = record.url.rsplit('/').next().unwrap_or_default();
            let asked = ask(id).await;
            (record, asked)
        }
    };
    // Stable sort preserves TikTok's order among comments with the same number of likes.
    said.sort_by_key(|c| std::cmp::Reverse(c["digg_count"].as_u64()));
    let count = record.fields.get("comments").and_then(Value::as_u64);
    let short = said.len() < wanted && count != Some(said.len() as u64);
    let incomplete = wanted > 0 && (asked.is_err() || short);
    record.cut = incomplete || said.len() > wanted || (wanted > 0 && count > Some(wanted as u64));
    if incomplete {
        web::lacks(&mut record, &["comments"]);
    }
    let said: Vec<_> = said
        .iter()
        .take(wanted)
        .map(|c| comment(&record.url, c))
        .collect();
    Ok([record].into_iter().chain(said).collect())
}

/// About ten popular videos, which is all that visitors see of a hashtag, and what is known
/// about the hashtag. Their own pages tell the dates.
async fn popular(
    http: &dyn Fetcher,
    tag: &str,
    wanted: usize,
) -> SondeResult<(Value, Vec<Record>)> {
    let data = embed(http, &format!("tag/{tag}")).await?;
    let videos = first(&data, "videoList").as_array().into_iter().flatten();
    let mut seen = std::collections::HashSet::new();
    let whole: Vec<_> = videos
        .filter_map(|v| {
            let (name, id) = (str_at(v, "/authorUniqueId"), str_at(v, "/id"));
            (id.is_empty() || seen.insert(id)).then_some((name, id))
        })
        .take(wanted)
        .map(|(name, id)| {
            let url = web::url(&format!("{}/video/{id}", home(name)));
            async move { load(http, url?, Some(id)).await }
        })
        .collect();
    let found: Vec<_> = stream::iter(whole).buffered(4).collect().await;
    let found = found.iter().flatten().filter_map(video).collect();
    Ok((first(&data, "embedInfo").clone(), found))
}

async fn hashtag(http: &dyn Fetcher, tag: &str, limit: Option<usize>) -> SondeResult<Vec<Record>> {
    let (about, mut videos) = popular(http, tag, limit.unwrap_or(10)).await?;
    videos.sort_by(|a, b| b.published_date.cmp(&a.published_date));
    let tag = percent_encoding::percent_decode_str(tag).decode_utf8_lossy();
    let number = |key| str_at(&about, key).parse::<u64>().ok();
    let views = number("/viewCount").ok_or_else(|| SondeError::not_found("hashtag", &tag))?;
    let head = Record {
        title: format!("#{tag}"),
        url: format!("https://www.tiktok.com/tag/{tag}"),
        text: "Popular videos, newest first. TikTok shows its full list of a hashtag only after \
               a captcha."
            .to_owned(),
        fields: fields([
            ("views", views.into()),
            ("posts", number("/videoCount").into()),
        ]),
        cut: true,
        ..Record::default()
    };
    Ok([head].into_iter().chain(videos).collect())
}

#[async_trait]
impl Source for TikTok {
    fn name(&self) -> &'static str {
        "tiktok"
    }
    fn topics(&self) -> &'static [SearchTopic] {
        &[SearchTopic::Post]
    }
    /// Visitors cannot search, only open a hashtag: the words of the query joined to one.
    async fn find(&self, req: &SearchRequest, http: &dyn Fetcher) -> SondeResult<Vec<Record>> {
        let kept = |c: &char| c.is_alphanumeric() || *c == '_';
        let tag: String = req.query.to_lowercase().chars().filter(kept).collect();
        let since = req.time_range.and_then(web::since);
        // Those of the last days may be any of them.
        let wanted = since.as_ref().map_or(req.max_results, |_| usize::MAX);
        let (_, mut found) = popular(http, &tag, wanted).await?;
        found.retain(|r| since.is_none() || r.published_date >= since);
        Ok(found)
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
            Some(Target::Profile(name)) => match profile(http, name, limit).await {
                Ok(records) => Ok(records),
                Err(e) => {
                    let data = embed(http, &format!("@{name}")).await?;
                    embedded_profile(&data).ok_or(e)
                }
            },
            Some(Target::Video(id)) => thread(http, url.clone(), Some(id), limit).await,
            Some(Target::Short) => thread(http, url.clone(), None, limit).await,
            Some(Target::Tag(tag)) => hashtag(http, tag, limit).await,
            None => Err(SondeError::invalid("not a profile, video or hashtag")),
        }
    }
    fn parse(&self, url: &Url, html: &str) -> Vec<Record> {
        let Some(Target::Video(id)) = target(url) else {
            return Vec::new();
        };
        let data = data(html);
        item(&data, id).and_then(video).into_iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sonde_proto::mock::MockRuntime;
    use sonde_proto::{ChallengeVerdict, FetchResponse, HeaderList, SondeRuntime};

    /// The numbers of a post with so many comments.
    fn counts(comments: u64) -> Value {
        json!({ "diggCount": 9, "commentCount": comments, "shareCount": 0, "playCount": 99 })
    }

    #[test]
    fn a_rounded_or_absent_number_is_missing() {
        let mut item = json!({ "id": "71", "desc": "One", "author": { "uniqueId": "ada" },
            "stats": { "diggCount": 2_800_000, "commentCount": 9_999, "shareCount": 0 },
            "statsV2": { "playCount": "2795940" } });
        let got = video(&item).unwrap();
        assert_eq!(got.fields["comments"], 9_999);
        assert_eq!(got.fields["views"], 2_795_940);
        assert!(!got.fields.contains_key("likes"));
        assert_eq!(got.fields["missing"], json!(["likes"]));
        item["statsV2"] = json!({ "diggCount": "2795940" });
        item["desc"].take();
        let got = video(&item).unwrap();
        assert_eq!(got.fields["missing"], json!(["views", "text"]));
        let info = json!({ "user": { "uniqueId": "ada" }, "stats": { "followerCount": 10_000,
            "followingCount": 0, "videoCount": 7, "heartCount": 1 } });
        assert_eq!(
            account(&info).unwrap().fields["missing"],
            json!(["followers"])
        );
    }

    #[test]
    fn a_comment_without_words_or_a_picture_says_so() {
        let mut said = json!({ "cid": "1", "text": " ", "user": { "unique_id": "bob" } });
        assert_eq!(comment("v", &said).fields["missing"], json!(["text"]));
        said["image_list"] = json!([{ "origin_url": { "url_list": ["https://a.example/1.jpg"] } }]);
        assert!(!comment("v", &said).fields.contains_key("missing"));
    }

    #[test]
    fn an_account_with_exact_numbers() {
        let info = json!({
            "user": { "uniqueId": "ada", "nickname": "Ada", "signature": "Hi",
                "bioLink": { "link": "https://a.example" }, "privateAccount": true },
            "stats": { "followerCount": 2_800_000, "videoCount": 7 },
            "statsV2": { "followerCount": "2795940" },
        });
        let got = account(&info).unwrap();
        assert_eq!(got.fields["followers"], 2_795_940);
        assert_eq!(got.fields["posts"], 7);
        assert_eq!(got.fields["website"], "https://a.example");
        assert_eq!(got.text, "Hi");
        assert_eq!(got.fields["private"], true);
        assert!(account(&json!({})).is_none());
    }

    #[test]
    fn pages_may_overlap() {
        let item = |id: &str| json!({"id": id, "createTime": 1, "author": {"uniqueId": "ada"}});
        let mut out = Vec::new();
        add(&mut out, &[item("3"), item("2")]);
        add(&mut out, &[item("2"), item("1")]);
        let ids: Vec<_> = out
            .iter()
            .filter_map(|r| r.url.split('/').next_back())
            .collect();
        assert_eq!(ids, ["3", "2", "1"]);
    }

    #[test]
    fn caption_keeps_blank_lines_but_never_drops_words() {
        let mut item = json!({"id":"71", "author":{"uniqueId":"museum"},
        "desc":"New exhibit. Opens today.", "contents":[
            {"desc":"New exhibit."}, {"desc":""}, {"desc":"Opens today."}
        ]});
        let got = video(&item).unwrap();
        assert_eq!(got.text, "New exhibit.\n\nOpens today.");
        assert_eq!(got.title, "museum: New exhibit.");
        for parts in [
            json!([{"desc":"New exhibit."}]),
            json!([{"desc":"New exhibit."}, {}, {"desc":"Opens today."}]),
        ] {
            item["contents"] = parts;
            assert_eq!(caption(&item), "New exhibit. Opens today.");
        }
        let mut missing = json!({"contents":[{"desc":"Slide one"},{"desc":"Slide one"}]});
        assert_eq!(caption(&missing), "");
        for value in [json!(null), json!(""), json!(1)] {
            missing["desc"] = value;
            assert_eq!(caption(&missing), "");
        }
        missing["desc"] = json!("Slide one\n\nSlide one");
        assert_eq!(caption(&missing), "Slide one\n\nSlide one");
    }

    #[test]
    fn photos_are_posts() {
        let mut item = json!({ "id": "71", "desc": "One", "createTime": 1_564_234_358,
            "stats": counts(0), "author": { "uniqueId": "ada" }, "textLanguage": "un",
            "imagePost": { "images": [{ "imageURL": { "urlList": ["https://a.example/1.jpg"] } }] } });
        let got = video(&item).unwrap();
        assert_eq!(got.url, "https://www.tiktok.com/@ada/photo/71");
        assert_eq!(got.fields["kind"], "post");
        assert_eq!(got.fields["media"][0]["type"], "image");
        assert!(!got.fields.contains_key("lang") && !got.fields.contains_key("missing"));
        let images = item["imagePost"]["images"].as_array_mut().unwrap();
        images.push(json!({ "imageURL": { "urlList": [] } }));
        let got = video(&item).unwrap();
        assert_eq!(got.fields["media"].as_array().map(Vec::len), Some(1));
        assert_eq!(got.fields["missing"], json!(["media"]));
        item["imagePost"] = json!({});
        assert_eq!(video(&item).unwrap().fields["missing"], json!(["media"]));
    }

    #[test]
    fn a_pinned_video_does_not_lead_the_embed() {
        let data = json!({ "source": { "data": { "/embed/@ada": {
            "userInfo": { "uniqueId": "ada", "nickname": "Ada", "followerCount": 28 },
            "videoList": [{ "id": "5", "desc": "Pinned" }, { "id": "71", "desc": "New", "playCount": 37 }]
        } } } });
        let got = embedded_profile(&data).unwrap();
        assert_eq!(got[0].fields["followers"], 28);
        assert_eq!(got[1].url, "https://www.tiktok.com/@ada/video/71");
        assert_eq!(got[1].fields["views"], 37);
        let gone = json!(["likes", "comments", "shares", "time"]);
        assert_eq!(got[1].fields["missing"], gone);
        assert!(embedded_profile(&json!({})).is_none());
    }

    #[test]
    fn a_picture_or_sticker_is_not_a_lost_comment() {
        let photo =
            json!({"image_list":[{"origin_url":{"url_list":["https://a.example/one.jpg"]}}]});
        let got = comment("https://a.example/video/1", &photo);
        assert!(got.text.is_empty());
        assert_eq!(got.fields["media"][0]["url"], "https://a.example/one.jpg");
        let sticker = json!({"text":"Great", "cmt_sticker_struct":{
            "static_url":{"high_resolution_url":{"url_list":["https://a.example/two.png"]}}}});
        let got = comment("https://a.example/video/1", &sticker);
        assert_eq!(got.text, "Great");
        assert_eq!(got.fields["media"][0]["sticker"], true);
    }

    #[test]
    fn captions_in_the_language_of_the_video() {
        let item = json!({ "video": { "claInfo": { "captionInfos": [
            { "languageCode": "en", "captionFormat": "webvtt", "url": "https://a.example/en" },
            { "languageCode": "de", "captionFormat": "webvtt", "url": "https://a.example/de",
              "isOriginalCaption": true },
        ] } } });
        assert_eq!(captions(&item).unwrap().0, "de");
        assert!(captions(&json!({})).is_none());
        let vtt = "WEBVTT\n\n00:00:00.560 --> 00:00:03.820\nGuten Tag\n\n00:00:04.480 --> 00:00:05.960\nzusammen";
        assert_eq!(spoken(vtt), "Guten Tag zusammen");
        assert_eq!(spoken("WEBVTT\n\nNOTE\nNo dialogue\n"), "");
        let blank = "WEBVTT\n\n00:01.000 --> 00:02.000\nOne\n\u{a0}\ntwo\n";
        assert_eq!(spoken(blank), "One two");
    }

    #[test]
    fn a_page_answers_only_for_the_video_asked_for() {
        let html = r#"<script id="__UNIVERSAL_DATA_FOR_REHYDRATION__" type="application/json">{"a":{"itemInfo":
            {"itemStruct":{"id":"71","desc":"One","createTime":"1564234358","author":{"uniqueId":"ada"},"stats":{"diggCount":5}}}}}</script>"#;
        let ask = |id: &str| {
            let url = Url::parse(&format!("https://www.tiktok.com/@ada/video/{id}")).unwrap();
            TikTok.parse(&url, html)
        };
        assert_eq!(
            ask("71")[0].published_date.as_deref(),
            Some("2019-07-27T13:32:38Z")
        );
        assert_eq!(ask("71")[0].fields["likes"], 5);
        assert!(ask("72").is_empty());
    }

    /// A video with three comments, one of them on two pages with an empty one in between, and an
    /// answer to one. Or its comments never come.
    struct Site(MockRuntime, bool);

    #[async_trait]
    impl Fetcher for Site {
        async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
            let path = req.url.path().to_owned();
            let photo = json!({"itemStruct":{"id":"73","desc":"Gallery","author":{"uniqueId":"museum"},
                "imagePost":{"images":[{"imageURL":{"urlList":["https://a.example/slide.jpg"]}}]}}});
            let query = req.url.query().unwrap_or_default().to_owned();
            let said = |id: &str| {
                json!({ "cid": id, "text": "Nice\none", "create_time": 1_564_234_400,
                "digg_count": if id == "3" { 7 } else { 4 }, "reply_comment_total": i32::from(id == "1"),
                "user": { "unique_id": "bob", "nickname": "Bob" } })
            };
            let body = match query.contains("aweme_id=71") {
                true if self.1 => {
                    tokio::time::sleep(Duration::from_millis(req.timeout_ms)).await;
                    return Err(SondeError::timeout("fetch", req.timeout_ms));
                }
                false if query.contains("aweme_id=74") => {
                    assert!(query.ends_with("cursor=0"));
                    json!({"status_code":0, "total":1, "comments":[said("2")]})
                }
                false if path == "/@museum/video/74" => {
                    json!({"itemStruct":{"id":"74","author":{"uniqueId":"museum"},
                        "desc":"","stats":counts(1)}})
                }
                true => {
                    let page = match query.rsplit('=').next() {
                        Some("0") => {
                            assert!(query.contains("count=100&"));
                            vec![said("1"), said("1"), said("2")]
                        }
                        Some("50") => Vec::new(),
                        _ => vec![said("2"), said("3")],
                    };
                    json!({ "status_code": 0, "comments": page, "total": 120, "has_more": 0 })
                }
                false if path == "/captions" && !self.1 => return Err(upstream("gone")),
                false if path == "/captions" => json!({}),
                false if path == "/@museum/video/75" => {
                    json!({"itemStruct":{"id":"75","author":{"uniqueId":"museum"},"desc":"","stats":counts(0),
                        "video":{"claInfo":{"captionInfos":[{"languageCode":"en",
                            "captionFormat":"webvtt","url":"https://a.example/captions"}]}}}})
                }
                false if path == "/@museum/video/73" && self.1 => {
                    return Err(upstream("no video route"));
                }
                false if path == "/@museum/video/73" || (path == "/@museum/photo/73" && self.1) => {
                    photo
                }
                false if path == "/p" || path == "/@museum/photo/73" => json!({}),
                false => {
                    json!({ "a": {"itemStruct":{"id":"99"}}, "itemStruct": { "id": "71", "desc": "One",
                    "author": { "uniqueId": "ada" }, "stats": counts(4) } })
                }
            };
            let mut got = self.0.fetcher().fetch(req).await?;
            if path == "/p" {
                got.final_url = web::url("https://www.tiktok.com/@museum/photo/73")?;
            } else if path == "/abc" {
                got.final_url = web::url("https://www.tiktok.com/@museum/video/71")?;
            }
            got.body = match query.is_empty() {
                true => {
                    format!("<script id=\"__UNIVERSAL_DATA_FOR_REHYDRATION__\">{body}</script>")
                }
                false => body.to_string(),
            }
            .into();
            Ok(got)
        }
        fn classify(&self, _: u16, _: &HeaderList, _: &[u8]) -> ChallengeVerdict {
            ChallengeVerdict::default()
        }
    }

    async fn read(url: &str, limit: Option<usize>, stalled: bool) -> Vec<Record> {
        let site = Site(MockRuntime::default(), stalled);
        let url = Url::parse(url).unwrap();
        TikTok.read(&url, limit, &site).await.unwrap()
    }

    #[tokio::test]
    async fn a_photo_link_loads_the_video_route() {
        let link = "https://www.tiktok.com/@museum/photo/73";
        for (url, refused) in [
            (link, false),
            (link, true),
            ("https://vm.tiktok.com/p", false),
        ] {
            let photo = read(url, None, refused).await;
            assert_eq!(photo[0].url, link);
            assert_eq!(
                photo[0].fields["media"][0]["url"],
                "https://a.example/slide.jpg"
            );
        }
        let short = read("https://vm.tiktok.com/abc", None, false).await;
        assert_eq!(short[0].text, "One");
    }

    #[tokio::test]
    async fn captions_that_do_not_load_are_missing() {
        for empty in [false, true] {
            let got = read("https://www.tiktok.com/@museum/video/75", None, empty).await;
            assert_eq!(got[0].fields["missing"], json!(["transcript"]));
            assert!(!got[0].fields.contains_key("transcript"));
        }
    }

    #[tokio::test]
    async fn a_video_with_the_comments_asked_for() {
        let url = "https://www.tiktok.com/@ada/video/71";
        let got = read(url, Some(10), false).await;
        assert_eq!((got.len(), got[0].cut), (4, true));
        assert_eq!(got[0].fields["comments"], 4);
        assert_eq!(got[0].fields["missing"], json!(["comments"]));
        assert_eq!(got[1].title, "Bob: Nice");
        assert_eq!(got[1].url, format!("{url}?share_comment_id=3"));
        assert_eq!(got[2].url, format!("{url}?share_comment_id=1"));
        let time = got[1].published_date.as_deref();
        assert_eq!(time, Some("2019-07-27T13:33:20Z"));
        assert_eq!(got[1].fields["parent_url"], url);
        assert_eq!(got[2].fields["replies"], 1);
        let few = read("https://vm.tiktok.com/abc", Some(1), false).await;
        assert_eq!((few.len(), few[0].cut), (2, true));
        assert_eq!(few[1].fields["likes"], 7);
        assert!(!few[0].fields.contains_key("missing"));
    }

    #[tokio::test]
    async fn a_short_list_can_be_complete() {
        let got = read("https://www.tiktok.com/@museum/video/74", Some(20), false).await;
        assert_eq!((got.len(), got[0].cut), (2, false));
        assert!(!got[0].fields.contains_key("missing"));
    }

    #[tokio::test]
    async fn popular_deduplicates_videos_before_taking_wanted() {
        use std::sync::Mutex;

        struct DupTag(Mutex<Vec<String>>);
        #[async_trait]
        impl Fetcher for DupTag {
            async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
                let url = req.url.to_string();
                let body = if url.contains("/embed/tag/") {
                    let state = json!({
                        "embedInfo": { "viewCount": "100", "videoCount": "2" },
                        "videoList": [
                            { "id": "1", "authorUniqueId": "ada" },
                            { "id": "1", "authorUniqueId": "ada" },
                            { "id": "2", "authorUniqueId": "bob" }
                        ]
                    });
                    format!(r#"<script id="__FRONTITY_CONNECT_STATE__">{state}</script>"#)
                } else {
                    let id = url.rsplit('/').next().unwrap_or_default().to_owned();
                    self.0.lock().unwrap().push(id.clone());
                    let who = if id == "1" { "ada" } else { "bob" };
                    let item = json!({
                        "__DEFAULT_SCOPE__": {
                            "webapp.video-detail": {
                                "itemInfo": {
                                    "itemStruct": {
                                        "id": id,
                                        "desc": format!("video-{id}"),
                                        "createTime": "1700000000",
                                        "author": { "uniqueId": who, "nickname": who },
                                        "stats": { "playCount": 10, "diggCount": 2, "commentCount": 0, "shareCount": 0 }
                                    }
                                }
                            }
                        }
                    });
                    format!(r#"<script id="__UNIVERSAL_DATA_FOR_REHYDRATION__">{item}</script>"#)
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

        let site = DupTag(Mutex::default());
        let (_, videos) = popular(&site, "tea", 2).await.unwrap();
        let urls: Vec<_> = videos.iter().map(|r| r.url.as_str()).collect();
        assert_eq!(
            urls,
            [
                "https://www.tiktok.com/@ada/video/1",
                "https://www.tiktok.com/@bob/video/2"
            ]
        );
        assert_eq!(
            site.0.lock().unwrap().len(),
            2,
            "duplicate must not be fetched twice"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_video_does_not_need_its_comments() {
        let url = "https://www.tiktok.com/@ada/video/71";
        let started = tokio::time::Instant::now();
        assert_eq!(read(url, None, true).await.len(), 1);
        assert!(started.elapsed() < Duration::from_secs(1), "not even asked");
        let got = read(url, Some(10), true).await;
        assert!(
            !got[0].text.contains("Comments"),
            "the text is the author's"
        );
        assert_eq!((got.len(), got[0].cut), (1, true));
        assert_eq!(got[0].fields["missing"], json!(["comments"]));
        assert!(started.elapsed() < Duration::from_secs(4));
    }
}
