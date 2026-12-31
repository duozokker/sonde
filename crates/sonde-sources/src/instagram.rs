//! Public Instagram profiles, posts, comments, and reels by hashtag or keyword, from the JSON
//! that its own pages ask for on behalf of visitors without an account. Where a query is
//! refused or gone, the page itself carries the same data. The pages made for embedding know
//! how many posts there are, and stand in last, with less.

use crate::embedded::{
    headline, host, json_after, number, page, path, prose, send, unix, upstream,
};
use crate::web::{self, between, fields, text as str_at};
use futures_util::stream::BoxStream;
use futures_util::{StreamExt, TryStreamExt, future, join, stream};
use regex::Regex;
use serde_json::{Deserializer, Value, json};
use sonde_proto::{
    BrowserProfile, ErrorCode, FetchRequest, Fetcher, HttpMethod, Record, SearchRequest,
    SearchTopic, Sensitive, SondeError, SondeResult, Source, Url, async_trait,
};
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;
use std::time::Duration;
use tokio::time::{Instant, timeout, timeout_at};

/// Numbers under which Instagram keeps the queries of its pages, `Polaris…Query` in their scripts.
const PROFILE: &str = "27981003384861049";
const ABOUT: &str = "29442174885450179";
const TIMELINE: &str = "29483846714553007";
const POST: &str = "40693347346977537";
const COMMENTS: &str = "29066632289630283";
const POPULAR: &str = "29239994739034889";

/// Longer lists end here, so that a part arrives before the caller gives up after 20 seconds.
/// The accounts of a hashtag come after it, twice `ACCOUNTS_PATIENCE`.
const PATIENCE: Duration = Duration::from_secs(11);
/// An account can pin this many posts above the newest ones.
pub(crate) const PINS: usize = 3;
/// Posts of a profile when nobody said how many.
const FEW: usize = 6;
/// Comments of a post when nobody said how many. It brings about twelve itself.
const SOME_COMMENTS: usize = 10;
/// The list is only roughly by time: the fifth newest post was seen in place 14. So this many
/// more are read before the newest are chosen.
const SPARE: usize = 12;
/// What only adds to a profile may take this long, so that it does not hold the rest back.
const EXTRAS_PATIENCE: Duration = Duration::from_secs(3);
/// Requests at the same time for one answer.
const AT_ONCE: usize = 12;
/// The same for the posts of an account. With room for more than the twelve of one page, the
/// next page is asked for while they load, and not only after the first of them.
const TWO_PAGES: usize = 24;
/// Accounts asked for the newest posts with a hashtag, and how long they may take together.
const ACCOUNTS: usize = 36;
const REELS: usize = 48;
const ACCOUNTS_PATIENCE: Duration = Duration::from_secs(4);
const BROKEN_OFF: &str = "the site stopped answering before a post was found";
const SOME_ACCOUNTS: &str = "posts of some accounts";

/// An address that asked too much is refused for 74 to 84 minutes. A login instead of a page says
/// nothing: it also comes while queries are answered.
const LIMIT: Duration = Duration::from_secs(90 * 60);

pub(crate) struct Instagram;

#[derive(Debug, PartialEq)]
enum Target<'a> {
    Profile(&'a str),
    Post(&'a str),
    Tag(&'a str),
}

fn target(url: &Url) -> Option<Target<'_>> {
    const PARTS: [&str; 9] = [
        "about",
        "accounts",
        "developer",
        "direct",
        "explore",
        "legal",
        "popular",
        "reels",
        "stories",
    ];
    if host(url) != "instagram.com" {
        return None;
    }
    match path(url)[..] {
        ["explore", "tags", tag] | ["popular", tag] => Some(Target::Tag(tag)),
        ["p" | "reel" | "reels" | "tv", code] | [_, "p" | "reel", code] => Some(Target::Post(code)),
        [name] | [name, "reels"] if !PARTS.contains(&name) => Some(Target::Profile(name)),
        _ => None,
    }
}

/// The number that a short code stands for, in base 64.
fn media_id(code: &str) -> Option<u64> {
    // Posts of private accounts carry a longer code with a key behind it.
    code.bytes().take(11).try_fold(0u64, |id, byte| {
        let digit = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            _ => return None,
        };
        id.checked_mul(64)?.checked_add(digit.into())
    })
}

async fn ask(http: &dyn Fetcher, query: &str, variables: Value) -> SondeResult<Value> {
    graphql(
        http,
        "https://www.instagram.com/api/graphql",
        // The query for the kind of an account is refused to a browser that has no session.
        BrowserProfile::Raw,
        query,
        variables,
    )
    .await
}

/// The answer to a stored query, which Threads keeps the same way.
pub(crate) async fn graphql(
    http: &dyn Fetcher,
    site: &str,
    profile: BrowserProfile,
    query: &str,
    variables: Value,
) -> SondeResult<Value> {
    let pairs = [("doc_id", query), ("variables", &variables.to_string())];
    let form = web::with_query("https://form.invalid", &pairs)?;
    let mut req = FetchRequest::new(web::url(site)?);
    req.method = HttpMethod::Post;
    req.only_asks = true;
    req.profile = profile;
    req.timeout_ms = 8_000;
    // As the scripts of the page ask. Without the first of the `sec-` ones a page may come.
    for (name, value) in [
        ("content-type", "application/x-www-form-urlencoded"),
        ("accept", "*/*"),
        ("sec-fetch-site", "same-origin"),
        ("sec-fetch-mode", "cors"),
        ("sec-fetch-dest", "empty"),
    ] {
        req.headers.push(name, value);
    }
    req.body = Some(Sensitive::new(form.query().unwrap_or_default()));
    let got = http.fetch(req.clone()).await;
    let refused = got.as_ref().is_ok_and(|got| got.status == 401);
    let unanswered = || upstream("the site did not answer this query");
    let failed = match got
        .and_then(web::good)
        .and_then(|got| web::parse(&got.body))
    {
        Err(e) if e.code == ErrorCode::RateLimited => return Err(e),
        Err(e) => e,
        Ok(answer) => match told(answer) {
            Some(data) => {
                http.shown(&req.url);
                return Ok(data);
            }
            None => unanswered(),
        },
    };
    // How an address is told that it asked too much, or that it is not welcome at all.
    if refused {
        let instagram = site.contains("instagram.com");
        let pause = if instagram {
            LIMIT
        } else {
            Duration::from_secs(60)
        };
        http.login(&req.url, pause)?;
    }
    if !http.has_fallback_proxy() {
        return Err(failed);
    }
    req.via_fallback = true;
    let got = web::json(http, req).await?;
    told(got).ok_or_else(unanswered)
}

/// The data of an answer. With errors it may lack anything, and a good one never has any.
fn told(mut answer: Value) -> Option<Value> {
    let failed = answer["errors"].as_array().is_some_and(|e| !e.is_empty());
    let data = answer["data"].take();
    (data.is_object() && !failed).then_some(data)
}

/// What an answer says under `key`. Null is a statement of Instagram, no such key is none.
fn held(mut data: Value, key: &str) -> SondeResult<Value> {
    let found = data.get_mut(key).map(Value::take);
    found.ok_or_else(|| upstream("the answer lacks what was asked for"))
}

/// The answer to a query as the page at `path` carries it for its own scripts, under `key`.
/// `good` says whether it holds what is needed.
async fn carried(
    http: &dyn Fetcher,
    path: &str,
    key: &str,
    good: impl Fn(&Value) -> bool,
) -> SondeResult<Value> {
    let url = web::url(&format!("https://www.instagram.com/{path}/"))?;
    let mut req = FetchRequest::new(url);
    req.timeout_ms = 8_000;
    // A profile sends some addresses to the login form, which is a page like any other.
    let tries: &[bool] = if http.has_fallback_proxy() {
        &[false, true]
    } else {
        &[false]
    };
    for &via_fallback in tries {
        req.via_fallback = via_fallback;
        let html = match send(http, req.clone()).await {
            Err(e) if e.code == ErrorCode::RateLimited => return Err(e),
            html => html.unwrap_or_default(),
        };
        let found = json_after(&html, &format!("\"{key}\":"));
        if let Some(found) = found.into_iter().find(&good) {
            return Ok(found);
        }
    }
    Err(upstream("the page carries no data"))
}

fn nodes(list: &Value) -> impl Iterator<Item = &Value> {
    let edges = list["edges"].as_array().into_iter().flatten();
    edges.map(|e| &e["node"])
}

/// Where the page after the one at `this` starts, if there is one. It is an error when Instagram
/// says so without telling where, or names the same place again.
fn next(list: &Value, this: &Value) -> SondeResult<Option<Value>> {
    let info = &list["page_info"];
    if info["has_next_page"] != true {
        return Ok(None);
    }
    let cursor = &info["end_cursor"];
    match cursor.as_str() {
        Some(place) if !place.is_empty() && cursor != this => Ok(Some(cursor.clone())),
        _ => Err(upstream("the list does not say where it goes on")),
    }
}

/// Which question it is, and its answer.
type Answer<T> = (usize, SondeResult<T>);

/// What arrives before the time is up, in the order asked, and whether that is all.
async fn in_time<T>(
    mut answers: BoxStream<'_, Answer<T>>,
    patience: Duration,
) -> (Vec<SondeResult<T>>, bool) {
    let mut got = Vec::new();
    let end = tokio::time::sleep(patience);
    tokio::pin!(end);
    let whole = loop {
        tokio::select! {
            biased;
            next = answers.next() => match next {
                Some(answer) => got.push(answer),
                None => break true,
            },
            () = &mut end => break false,
        }
    };
    got.sort_by_key(|(at, _)| *at);
    (got.into_iter().map(|(_, answer)| answer).collect(), whole)
}

/// A picture as it was posted. It stands first, before smaller ones and square cuts, and only its
/// address names no size such as `s1080x1080`. What is shown on the page is 640 wide.
fn picture(m: &Value) -> &str {
    static SIZED: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[?&]stp=([^&]*_)?[ps]\d+x\d+").expect("constant pattern"));
    match str_at(m, "/image_versions2/candidates/0/url") {
        whole if !whole.is_empty() && !SIZED.is_match(whole) => whole,
        _ => str_at(m, "/display_uri"),
    }
}

fn media(item: &Value) -> Vec<Value> {
    let one = |m: &Value| {
        let (kind, url) = match str_at(m, "/video_versions/0/url") {
            "" => ("image", picture(m)),
            video => ("video", video),
        };
        (!url.is_empty()).then(|| json!({ "type": kind, "url": url }))
    };
    match item["carousel_media"].as_array().filter(|a| !a.is_empty()) {
        Some(all) => all.iter().filter_map(one).collect(),
        None => one(item).into_iter().collect(),
    }
}

fn post(item: &Value) -> Option<Record> {
    let handle = str_at(item, "/user/username");
    let code = str_at(item, "/code");
    if handle.is_empty() || code.is_empty() {
        return None;
    }
    let text = str_at(item, "/caption/text");
    // The account hides them, and what stands there instead is far too low.
    let flag = &item["like_and_view_counts_disabled"];
    let hidden = flag == true;
    // What another flag means nobody knows, so the counts are not given and not called hidden.
    let unclear = !hidden && !flag.is_null() && flag != false;
    let shown = |key: &str| {
        if hidden || unclear {
            Value::Null
        } else {
            item[key].clone()
        }
    };
    let kind = match (str_at(item, "/product_type"), &item["__typename"]) {
        ("clips", _) => "reel",
        (_, kind) if kind == "XIGPolarisVideoMedia" => "video",
        _ => "post",
    };
    let name = Some(str_at(item, "/user/full_name")).filter(|n| !n.is_empty());
    // It stands in the lists of these too, under the name of the first.
    let with = item["coauthor_producers"].as_array().into_iter().flatten();
    let with = with.map(|other| str_at(other, "/username"));
    let with = with.filter(|other| !other.is_empty() && !other.eq_ignore_ascii_case(handle));
    let with: Vec<_> = with.map(home).collect();
    let media = media(item);
    // Without its list only the cover is there.
    let unread = match item["carousel_media"].as_array().filter(|a| !a.is_empty()) {
        Some(shows) => media.len() < shows.len(),
        None => str_at(item, "/product_type") == "carousel_container",
    };
    let mut record = Record {
        topic: SearchTopic::Post,
        title: format!("{handle}: {}", headline(text)),
        url: format!("https://www.instagram.com/p/{code}/"),
        text: text.to_owned(),
        published_date: unix(&item["taken_at"]),
        fields: fields([
            ("author", name.unwrap_or(handle).into()),
            ("handle", handle.into()),
            ("author_url", home(handle).into()),
            ("with", with.into()),
            ("kind", kind.into()),
            ("likes", shown("like_count")),
            ("comments", count(&item["comment_count"])),
            ("views", shown("play_count")),
            ("hidden", hidden.then(|| json!(["likes", "views"])).into()),
            ("media", media.into()),
        ]),
        ..Record::default()
    };
    if unread {
        web::lacks(&mut record, &["media"]);
    }
    if unclear {
        web::lacks(&mut record, &["likes", "views"]);
    }
    // Null is a post without words.
    if item.get("caption").is_none() {
        web::lacks(&mut record, &["text"]);
    }
    Some(record)
}

/// A number that may be written as text, or nothing.
fn count(told: &Value) -> Value {
    let written = || number(told.as_str()?);
    told.as_u64().or_else(written).into()
}

fn home(handle: &str) -> String {
    format!("https://www.instagram.com/{handle}/")
}

/// Text, time and counts of one post, and the comments that come with it. With a short code
/// its page, a hundred times as large, stands in for a refused query.
async fn whole(http: &dyn Fetcher, id: &str, code: Option<&str>) -> SondeResult<(Record, Value)> {
    let asked = ask(http, POST, json!({ "media_id": id })).await;
    let asked = asked.and_then(|data| held(data, "xig_polaris_media"));
    // Another post than the one asked for is no answer.
    let own = |media: &Value| {
        let shown = &media["if_not_gated_logged_out"];
        let its = media_id(str_at(shown, "/code")).map(|n| n.to_string());
        post(shown).is_some() && its.as_deref() == Some(id)
    };
    let mut media = match (asked, code) {
        // Without any media there is no such post. With one that is gated the page may show it.
        (Ok(media), _) if media.is_null() || own(&media) => media,
        (asked, Some(code)) => {
            let path = format!("p/{code}");
            let page = carried(http, &path, "xig_polaris_media", own).await;
            page.or(asked)?
        }
        (asked, None) => asked?,
    };
    if !media.is_null() && !media["if_not_gated_logged_out"].is_null() && !own(&media) {
        return Err(upstream("the answer is about another post"));
    }
    if media.is_null() {
        return Err(SondeError::not_found("public post", id));
    }
    // It exists, but not for visitors, or not now.
    let gated = || SondeError::new(ErrorCode::LoginRequired, "the site does not show this post");
    let record = post(&media["if_not_gated_logged_out"]).ok_or_else(gated)?;
    Ok((record, media["comments_connection"].take()))
}

fn comment(item: &Value, post: &str) -> Record {
    let name = str_at(item, "/user/username");
    let text = str_at(item, "/text");
    let mut record = Record {
        topic: SearchTopic::Post,
        title: format!("{name}: {}", headline(text)),
        url: format!("{post}c/{}/", str_at(item, "/pk")),
        text: text.to_owned(),
        published_date: unix(&item["created_at"]),
        fields: fields([
            ("parent_url", post.into()),
            ("author", name.into()),
            ("author_url", home(name).into()),
            ("likes", item["comment_like_count"].clone()),
            ("replies", item["child_comment_count"].clone()),
            // A comment without words is a moving picture.
            (
                "media",
                Some(str_at(
                    item,
                    "/giphy_media_info/first_party_cdn_proxied_images/fixed_height/url",
                ))
                .filter(|url| !url.is_empty())
                .map(|url| json!([{ "type": "image", "url": url }]))
                .into(),
            ),
        ]),
        ..Record::default()
    };
    if text.trim().is_empty() && !record.fields.contains_key("media") {
        web::lacks(&mut record, &["text"]);
    }
    record
}

async fn comments(http: &dyn Fetcher, id: &str, after: Value) -> SondeResult<Value> {
    let variables = json!({ "media_id": id, "first": 50, "after": after });
    let mut media = held(ask(http, COMMENTS, variables).await?, "xig_polaris_media")?;
    // Named `POLARIS_` and the number.
    if str_at(&media, "/id").rsplit('_').next() != Some(id) {
        return Err(upstream("the answer is about another post"));
    }
    listed(media["comments_connection"].take())
}

/// A list that is empty is one, a list that is not there is none.
fn listed(list: Value) -> SondeResult<Value> {
    let list = Some(list).filter(|l| l["edges"].is_array());
    list.ok_or_else(|| upstream("the answer holds no list"))
}

/// Says that the comments of a post did not come, unless it has none or nobody asked for them.
fn lacks_comments(record: &mut Record, limit: Option<usize>) {
    if limit != Some(0) && record.fields.get("comments") != Some(&json!(0)) {
        web::lacks(record, &["comments"]);
    }
}

/// The post, then its comments, newest first.
async fn thread(
    http: &dyn Fetcher,
    code: &str,
    id: &str,
    limit: Option<usize>,
) -> SondeResult<Vec<Record>> {
    let started = Instant::now();
    let more = async {
        match limit {
            Some(1..) => Some(in_rest(started, comments(http, id, Value::Null)).await),
            _ => None,
        }
    };
    let (whole, more) = join!(whole(http, id, Some(code)), more);
    let (record, some) = whole?;
    let link = record.url.clone();
    let mut out = vec![record];
    let (mut list, answered) = match more {
        Some(Ok(list)) => (list, true),
        _ => (some, false),
    };
    let mut place = Value::Null;
    let mut known = HashSet::new();
    loop {
        let before = out.len();
        let new = nodes(&list).filter(|c| match str_at(c, "/pk") {
            "" => true,
            id => known.insert(id.to_owned()),
        });
        out.extend(new.map(|c| comment(c, &link)));
        if limit.is_none_or(|n| out.len() > n) {
            break;
        }
        // A further page with nothing new leads nowhere.
        let stuck = out.len() == before && !place.is_null();
        let more = match next(&list, &place) {
            Ok(None) => break,
            Ok(Some(after)) if !stuck => {
                place = after.clone();
                in_rest(started, comments(http, id, after)).await
            }
            _ => Err(upstream("the list does not go on")),
        };
        let Ok(more) = more else {
            out[0].cut = true;
            break;
        };
        list = more;
    }
    let came = out.len() - 1;
    // The number counts replies too, which visitors do not get. No answer tells the two apart, so
    // a full list may be called short here, but a short one never full.
    let told = out[0].fields.get("comments").and_then(Value::as_u64);
    let more = told.map_or(!answered, |told| told > came as u64);
    out[0].cut |= more && came < limit.unwrap_or(SOME_COMMENTS);
    if out[0].cut {
        let what = if came == 0 {
            "comments"
        } else {
            "more comments"
        };
        web::lacks(&mut out[0], &[what]);
    }
    Ok(out)
}

/// What comes before the time for the whole answer is up, counted from its start. What was
/// read until then must not be lost to a page that hangs.
async fn in_rest<T>(
    started: Instant,
    asked: impl Future<Output = SondeResult<T>>,
) -> SondeResult<T> {
    let late = |_| Err(upstream("the site took too long"));
    timeout_at(started + PATIENCE, asked)
        .await
        .unwrap_or_else(late)
}

/// The first posts may be pinned ones from years ago. Each moves to where its date belongs, or
/// out when that is beyond what was read; `all` says that nothing is.
pub(crate) fn newest_first(mut posts: Vec<Record>, all: bool) -> Vec<Record> {
    let rest = posts.split_off(posts.len().min(PINS));
    let oldest = rest.iter().map(|p| p.published_date.clone()).min();
    posts.retain(|p| all || oldest.as_ref().is_none_or(|o| p.published_date >= *o));
    posts.extend(rest);
    posts.sort_by(|a, b| b.published_date.cmp(&a.published_date));
    posts
}

/// Posts of an account with their captions but without their times, and where the next start.
type Page = (Vec<Value>, SondeResult<Option<Value>>);

/// Twelve of them.
async fn page_of(http: &dyn Fetcher, name: &str, after: Value) -> SondeResult<Page> {
    let variables = json!({ "username": name, "first": 12, "after": &after,
        "__relay_internal__pv__PolarisSEOIsCrawlerrelayprovider": false });
    let mut user = held(
        ask(http, TIMELINE, variables).await?,
        "xig_user_by_username",
    )?;
    let list = listed(user["polaris_ordered_timeline_connection"].take())?;
    Ok((nodes(&list).cloned().collect(), next(&list, &after)))
}

/// Ids grow with the time of the upload.
fn number_of(post: &Value) -> u64 {
    str_at(post, "/pk").parse().unwrap_or_default()
}

/// How many of the first posts may be pinned: those older than one below them.
fn pinned(posts: &[Value]) -> usize {
    let first = posts.iter().take(PINS).enumerate();
    first
        .filter(|(at, post)| {
            let mut below = posts[at + 1..].iter();
            below.any(|other| number_of(other) > number_of(post))
        })
        .count()
}

/// The newest posts of an account, also those it shares with another one. The list itself has
/// no times, and the time in the id of a post is only when it was uploaded.
async fn timeline(http: &dyn Fetcher, name: &str, wanted: usize) -> SondeResult<Vec<Record>> {
    let started = Instant::now();
    let first = page_of(http, name, Value::Null).await?;
    let enough = wanted.saturating_add(pinned(&first.0) + SPARE);
    let more = stream::try_unfold(first.1, |after| async move {
        let Some(after) = after? else {
            return SondeResult::Ok(None);
        };
        let (posts, next) = page_of(http, name, after).await?;
        let posts = posts.into_iter().map(SondeResult::Ok);
        Ok(Some((stream::iter(posts), next)))
    });
    let mut known = HashSet::new();
    let asked = stream::iter(first.0.into_iter().map(Ok))
        .chain(more.try_flatten())
        // The list can move while it is read, and then repeats some.
        .filter(move |post: &SondeResult<Value>| {
            future::ready(post.as_ref().map_or(true, |p| known.insert(number_of(p))))
        })
        .take(enough)
        .enumerate()
        .map(|(at, post)| async move {
            let read = async { Ok(whole(http, str_at(&post?, "/pk"), None).await?.0) };
            (at, read.await)
        })
        .buffer_unordered(TWO_PAGES)
        .boxed();
    let patience = PATIENCE.saturating_sub(started.elapsed());
    let (mut posts, whole) = in_time(asked, patience).await;
    let late = !whole;
    // An account without posts is not the same as one whose posts did not come.
    if late && posts.is_empty() {
        return Err(upstream("the posts took too long"));
    }
    if !posts.is_empty() && posts.iter().all(Result::is_err) {
        return posts.remove(0).map(|post| vec![post]);
    }
    let missing = late || posts.iter().any(Result::is_err);
    let all = !missing && posts.len() < enough;
    let mut posts = newest_first(posts.into_iter().flatten().collect(), all);
    posts.truncate(wanted);
    if let Some(first) = posts.first_mut() {
        first.cut = missing;
    }
    Ok(posts)
}

fn account(user: &Value, posts: Value) -> Option<Record> {
    let name = str_at(user, "/username");
    if name.is_empty() {
        return None;
    }
    Some(Record {
        title: match str_at(user, "/full_name") {
            "" => name.to_owned(),
            full => full.to_owned(),
        },
        url: home(name),
        text: str_at(user, "/biography").trim().to_owned(),
        fields: fields([
            ("kind", "account".into()),
            ("handle", name.into()),
            ("followers", user["follower_count"].clone()),
            ("following", user["following_count"].clone()),
            ("posts", count(&posts)),
            ("verified", user["is_verified"].clone()),
            ("private", user["is_private"].clone()),
            ("website", str_at(user, "/bio_links/0/url").into()),
            // 1 is a person, 2 a business, 3 a creator.
            (
                "business",
                match user["account_type"].as_u64() {
                    Some(2) => true.into(),
                    Some(1 | 3) => false.into(),
                    _ => Value::Null,
                },
            ),
            ("category", str_at(user, "/category").into()),
        ]),
        ..Record::default()
    })
}

/// Category and kind of an account, which only the query by its number tells.
async fn about(http: &dyn Fetcher, id: &str) -> Option<Value> {
    if id.is_empty() {
        return None;
    }
    let mut variables = json!({ "id": id, "enable_integrity_filters": true });
    // The query fails without these switches of the page.
    for switch in [
        "CannesGuardianExperienceEnabled",
        "CASB976ProfileEnabled",
        "ProfileInformTreatmentBannerEnabled",
        "WebSchoolsEnabled",
        "ProfileRingsGradientEnabled",
        "LegalReportEnabled",
        "RepostsConsumptionEnabled",
        "ShortDramaEnabled",
    ] {
        variables[format!("__relay_internal__pv__Polaris{switch}relayprovider")] = false.into();
    }
    let asked = timeout(EXTRAS_PATIENCE, ask(http, ABOUT, variables)).await;
    let user = held(asked.ok()?.ok()?, "user").ok()?;
    (str_at(&user, "/pk") == id).then_some(user)
}

async fn profile(http: &dyn Fetcher, name: &str, limit: Option<usize>) -> SondeResult<Vec<Record>> {
    let wanted = limit.unwrap_or(FEW);
    let posts = async {
        match wanted {
            0 => Ok(Vec::new()),
            _ => timeline(http, name, wanted).await,
        }
    };
    let embed = web::url(&format!("https://www.instagram.com/{name}/embed/"))?;
    let started = Instant::now();
    let user = async {
        let asked = async {
            let asked = ask(http, PROFILE, json!({ "username": name })).await;
            match asked.and_then(|data| held(data, "xig_user_by_username")) {
                Ok(user) => Ok((user, true)),
                Err(e) => {
                    let named = |user: &Value| !str_at(user, "/username").is_empty();
                    let page = carried(http, name, "xig_user_by_username", named).await;
                    page.or(Err(e)).map(|user| (user, false))
                }
            }
        };
        let (mut user, answered) = in_rest(started, asked).await?;
        if answered && let Some(more) = about(http, str_at(&user, "/pk")).await {
            user["account_type"] = more["account_type"].clone();
            user["category"] = more["category"].clone();
        }
        SondeResult::Ok(user)
    };
    let embed = async { timeout(EXTRAS_PATIENCE, page(http, embed)).await.ok()?.ok() };
    let (user, posts, embed) = join!(user, posts, embed);
    let embed = embed.and_then(|html| context(&html));
    let embed = embed.filter(|e| str_at(e, "/username").eq_ignore_ascii_case(name));
    let count = embed
        .as_ref()
        .map_or(Value::Null, |e| e["posts_count"].clone());
    let mut few = embed.as_ref().and_then(embedded_profile);
    let less = few.as_mut().map(|few| few.remove(0));
    // Its text says why there are no posts.
    let private = user.as_ref().is_ok_and(|user| user["is_private"] == true);
    let head = user.and_then(|user| {
        account(&user, count).ok_or_else(|| SondeError::not_found("profile", name))
    });
    let mut head = match head {
        Ok(mut head) => {
            if !head.fields.contains_key("business") {
                web::lacks(&mut head, &["category"]);
            }
            if !head.fields.contains_key("posts") {
                web::lacks(&mut head, &["number of posts"]);
            }
            head
        }
        Err(e) => {
            let mut head = less.ok_or(e)?;
            web::lacks(&mut head, &["biography", "following"]);
            head
        }
    };
    let total = head.fields.get("posts").and_then(Value::as_u64);
    let posts = match (posts, few) {
        (posts, _) if private => posts.unwrap_or_default(),
        (Ok(posts), _) => {
            if posts.first().is_some_and(|p| p.cut) {
                web::lacks(&mut head, &["some posts"]);
            } else if posts.len() < wanted && total.is_some_and(|total| total > posts.len() as u64)
            {
                // The list ended before the number that the profile tells.
                head.cut = true;
                let none = posts.is_empty();
                web::lacks(&mut head, &[if none { "posts" } else { "older posts" }]);
            }
            posts
        }
        (Err(_), Some(few)) => {
            let all = total == Some(few.len() as u64);
            let mut few = newest_first(few, all);
            if !all {
                head.cut = true;
                let short = few.len() < wanted;
                web::lacks(
                    &mut head,
                    &[if short { "older posts" } else { "some posts" }],
                );
            }
            few.truncate(wanted);
            few
        }
        (Err(_), None) => {
            web::lacks(&mut head, &["posts"]);
            Vec::new()
        }
    };
    Ok([head].into_iter().chain(posts).collect())
}

fn is_tag(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|c| c.is_alphanumeric() || c == '_')
}

/// Whether the text has exactly this hashtag, in any case.
fn tagged(text: &str, tag: &str) -> bool {
    let text = text.to_lowercase();
    let mut tags = text.split('#').skip(1);
    tags.any(|t| {
        t.strip_prefix(tag)
            .is_some_and(|rest| !rest.starts_with(|c: char| c.is_alphanumeric() || c == '_'))
    })
}

/// Reels that Instagram shows visitors for a keyword, best first, about 60 at most. `keep`
/// chooses among them. Also whether nothing broke off before there were enough.
async fn popular(
    http: &dyn Fetcher,
    keyword: &str,
    wanted: usize,
    started: Instant,
    keep: impl Fn(&Record) -> bool,
) -> SondeResult<(Vec<Record>, bool)> {
    let mut known = HashSet::new();
    let mut out: Vec<Record> = Vec::new();
    let mut after = Some(Value::Null);
    let mut whole_list = true;
    while let Some(cursor) = after.take().filter(|_| out.len() < wanted) {
        let variables = json!({ "keyword": keyword, "media_count": 24, "after": &cursor,
            "debug": null, "include_grid_engagement_signals": true, "include_post_date": true,
            "include_grid_media_style": false, "include_media_accessibility_caption": false,
            "include_reel_experience_fields": false });
        let asked = in_rest(started, ask(http, POPULAR, variables)).await;
        let list = asked.and_then(|data| held(data, "xig_logged_out_popular_search_media_info"));
        let list = match list.and_then(listed) {
            Err(e) if out.is_empty() => return Err(e),
            Err(_) => {
                whole_list = false;
                break;
            }
            Ok(list) => list,
        };
        let before = known.len();
        let reels = nodes(&list).filter_map(post);
        let reels = reels.filter(|r| known.insert(r.url.clone())).filter(&keep);
        let mut reels: Vec<_> = reels.collect();
        for reel in &mut reels {
            reel.fields.insert("kind".into(), "reel".into());
        }
        out.extend(reels);
        // A further page with nothing new leads nowhere.
        let stuck = known.len() == before && !cursor.is_null();
        let more = next(&list, &cursor);
        whole_list = out.len() >= wanted || matches!(more, Ok(None)) || (more.is_ok() && !stuck);
        after = more.unwrap_or_default().filter(|_| !stuck);
    }
    out.truncate(wanted);
    Ok((out, whole_list))
}

/// The newest of these posts, at most three of an account as long as others have some.
fn shared_out(mut posts: Vec<(u64, &str)>, wanted: usize) -> Vec<u64> {
    const SHARE: usize = 3;
    posts.sort_unstable_by(|a, b| b.cmp(a));
    posts.dedup_by_key(|(id, _)| *id);
    let mut taken: HashMap<&str, usize> = HashMap::new();
    let (first, rest): (Vec<_>, Vec<_>) = posts.into_iter().partition(|(_, account)| {
        let count = taken.entry(account).or_default();
        *count += 1;
        *count <= SHARE
    });
    let all = first.into_iter().chain(rest);
    all.map(|(id, _)| id).take(wanted).collect()
}

/// The newest posts with a hashtag from the accounts behind its popular reels. Visitors get no
/// list of all posts with it, but whoever has a popular one mostly posts on.
async fn recent(http: &dyn Fetcher, tag: &str, wanted: usize) -> SondeResult<(Vec<Record>, bool)> {
    let started = Instant::now();
    let (mut reels, mut all_reels) = popular(http, tag, REELS, started, |_| true).await?;
    if reels.is_empty() {
        // Some words have no page of their own, but one with a second word.
        let words = format!("{tag} ideas");
        let (others, all) = popular(http, &words, REELS, started, |_| true).await?;
        reels = others;
        all_reels &= all;
    }
    let (posts, whole_list) = newest_of(http, reels, false, tag, wanted).await;
    Ok((posts, whole_list && all_reels))
}

/// The newest posts with a hashtag from the accounts of these, which fill up what is missing,
/// and whether every account and post answered. Those that were `read` just now count as they
/// are and are not asked for again.
async fn newest_of(
    http: &dyn Fetcher,
    mut reels: Vec<Record>,
    read: bool,
    tag: &str,
    wanted: usize,
) -> (Vec<Record>, bool) {
    let handle = |r: &Record| Some(r.fields.get("handle")?.as_str()?.to_owned());
    let mut names: Vec<String> = Vec::new();
    for name in reels.iter().filter_map(handle) {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names.truncate(ACCOUNTS);
    reels.retain(|r| tagged(&r.text, tag));
    let asked = stream::iter(names)
        .enumerate()
        .map(|(at, name)| async move { (at, page_of(http, &name, Value::Null).await) })
        .buffer_unordered(AT_ONCE)
        .boxed();
    let (lists, mut whole_list) = in_time(asked, ACCOUNTS_PATIENCE).await;
    // A list that does not say where it goes on is not whole either.
    whole_list &= lists.iter().all(|l| matches!(l, Ok((_, Ok(_)))));
    let posts = lists.iter().flatten().flat_map(|(posts, _)| posts);
    let with_tag = posts.filter(|p| tagged(str_at(p, "/caption/text"), tag));
    let mut found: Vec<(u64, &str)> = with_tag
        .map(|p| (number_of(p), str_at(p, "/user/username")))
        .collect();
    let id_of = |r: &Record| media_id(r.url.rsplit('/').nth(1)?);
    found.extend(
        reels
            .iter()
            .filter_map(|r| Some((id_of(r)?, r.fields.get("handle")?.as_str()?))),
    );
    if read {
        // Without a name it is only what a search engine said.
        let whole = reels.iter().filter(|r| r.fields.contains_key("handle"));
        let known: HashSet<u64> = whole.filter_map(id_of).collect();
        found.retain(|(id, _)| !known.contains(id));
    }
    // Two more, in case one is gone or was published long after its upload.
    let ids = shared_out(found, wanted.saturating_add(2));
    let asked = stream::iter(ids)
        .enumerate()
        .map(|(at, id)| async move { (at, Ok((id, whole(http, &id.to_string(), None).await))) })
        .buffer_unordered(AT_ONCE)
        .boxed();
    let (answers, all) = in_time(asked, ACCOUNTS_PATIENCE).await;
    let answers: Vec<_> = answers.into_iter().flatten().collect();
    // One that is gone is not missing.
    let came = |answer: &SondeResult<_>| !matches!(answer, Err(e) if e.code != ErrorCode::NotFound);
    whole_list &= all && answers.iter().all(|(_, answer)| came(answer));
    // What a post says now counts, not what the older reel says of it.
    let settled = answers.iter().filter(|(_, answer)| came(answer));
    let settled: Vec<u64> = settled.map(|(id, _)| *id).collect();
    let posts = answers.into_iter().filter_map(|(_, answer)| answer.ok());
    let posts = posts.map(|(post, _)| post);
    let mut posts: Vec<_> = posts.filter(|p| tagged(&p.text, tag)).collect();
    let spare: Vec<_> = reels
        .into_iter()
        .filter(|r| id_of(r).is_none_or(|id| !settled.contains(&id)))
        .take(if read {
            usize::MAX
        } else {
            wanted.saturating_sub(posts.len())
        })
        .collect();
    posts.extend(spare);
    posts.sort_by(|a, b| b.published_date.cmp(&a.published_date));
    posts.truncate(wanted);
    (posts, whole_list)
}

/// A search has no record of its own, so its first post says what did not come. Nothing found
/// is only an answer when everything was read.
fn part(mut found: Vec<Record>, whole_list: bool, what: &str) -> SondeResult<Vec<Record>> {
    if !whole_list {
        let first = found.first_mut();
        web::lacks(first.ok_or_else(|| upstream(BROKEN_OFF))?, &[what]);
    }
    Ok(found)
}

async fn hashtag(http: &dyn Fetcher, tag: &str, limit: Option<usize>) -> SondeResult<Vec<Record>> {
    let tag = percent_encoding::percent_decode_str(tag).decode_utf8_lossy();
    let tag = tag.to_lowercase();
    let wanted = limit.unwrap_or(24);
    // `/popular/` also takes several words.
    let some = wanted.max(1);
    let (mut posts, whole_list) = match is_tag(&tag) {
        true => recent(http, &tag, some).await?,
        false => {
            let words = tag.replace(['-', '+'], " ");
            popular(http, &words, some, Instant::now(), |_| true).await?
        }
    };
    if posts.is_empty() && !whole_list {
        return Err(upstream(BROKEN_OFF));
    }
    if posts.is_empty() {
        return Err(SondeError::not_found("public reels for", &tag));
    }
    posts.sort_by(|a, b| b.published_date.cmp(&a.published_date));
    posts.truncate(wanted);
    let mut head = Record {
        title: format!("#{tag}"),
        url: format!("https://www.instagram.com/explore/tags/{tag}/"),
        text: "The newest posts of the accounts behind its popular reels. Instagram shows the \
               latest posts of everybody only after a login."
            .to_owned(),
        cut: true,
        ..Record::default()
    };
    if !whole_list {
        let what = if is_tag(&tag) {
            SOME_ACCOUNTS
        } else {
            "more posts"
        };
        web::lacks(&mut head, &[what]);
    }
    Ok([head].into_iter().chain(posts).collect())
}

/// The embed holds JSON inside a JSON string.
fn context(html: &str) -> Option<Value> {
    let (_, rest) = html.split_once("\"contextJSON\":")?;
    let inner: String = Deserializer::from_str(rest).into_iter().next()?.ok()?;
    let mut context: Value = serde_json::from_str(&inner).ok()?;
    Some(context["context"].take())
}

/// Followers and the six newest posts, without the biography.
fn embedded_profile(about: &Value) -> Option<Vec<Record>> {
    let user = json!({ "username": about["username"], "full_name": about["full_name"],
        "follower_count": about["followers_count"], "is_verified": about["verified"] });
    let mut out = vec![account(&user, about["posts_count"].clone())?];
    let items = about["graphql_media"].as_array().into_iter().flatten();
    out.extend(items.filter_map(|item| {
        let m = &item["shortcode_media"];
        let mut item = json!({
            "code": m["shortcode"],
            "user": { "username": about["username"] },
            "taken_at": m["taken_at_timestamp"],
            "like_count": m["edge_liked_by"]["count"],
            "comment_count": m["edge_media_to_comment"]["count"],
            "like_and_view_counts_disabled": m["like_and_view_counts_disabled"],
            "display_uri": m["display_url"],
            "__typename": if m["is_video"] == true { "XIGPolarisVideoMedia" } else { "" },
        });
        // An empty list is a post without words.
        if let Some(edges) = m["edge_media_to_caption"]["edges"].as_array() {
            item["caption"] = edges.first().map_or(Value::Null, |e| e["node"].clone());
        }
        post(&item)
    }));
    Some(out)
}

/// A post without its time and pictures.
fn embedded_post(html: &str, code: &str) -> Option<Record> {
    let caption = between(html, "class=\"Caption\"", "class=\"Footer\"")?;
    let (author, body) = caption
        .split_once("class=\"CaptionUsername\"")?
        .1
        .split_once("</a>")?;
    let author = author.rsplit('>').next()?;
    let body = prose(body.split("<div class=\"CaptionComments\"").next()?);
    let count = |class: &str| {
        let (_, words) = between(html, class, "</a>")?.rsplit_once('>')?;
        words.split_whitespace().find_map(number)
    };
    let mut record = post(&json!({
        "code": code,
        "user": { "username": author },
        "caption": { "text": body },
        "like_count": count("class=\"SocialProof\""),
        "comment_count": count("class=\"CaptionCommentsExpand\""),
    }))?;
    web::lacks(&mut record, &["time", "media"]);
    // Whether the account hides them or the page has changed, it does not say.
    if !record.fields.contains_key("likes") {
        web::lacks(&mut record, &["likes"]);
    }
    Some(record)
}

#[async_trait]
impl Source for Instagram {
    fn name(&self) -> &'static str {
        "instagram"
    }
    fn topics(&self) -> &'static [SearchTopic] {
        &[SearchTopic::Post]
    }
    /// Popular reels, or for a single `#hashtag` the newest posts of the accounts behind them.
    async fn find(&self, req: &SearchRequest, http: &dyn Fetcher) -> SondeResult<Vec<Record>> {
        let query = req.query.trim().to_lowercase();
        let tag = query.strip_prefix('#').filter(|t| is_tag(t));
        let since = req.time_range.and_then(web::since);
        let keep = |r: &Record| since.is_none() || r.published_date >= since;
        let Some(tag) = tag else {
            let words = query.replace('#', "");
            let (found, whole_list) =
                popular(http, &words, req.max_results, Instant::now(), keep).await?;
            return part(found, whole_list, "more posts");
        };
        let (mut found, whole_list) = recent(http, tag, req.max_results).await?;
        found.retain(keep);
        part(found, whole_list, SOME_ACCOUNTS)
    }
    async fn follow(
        &self,
        req: &SearchRequest,
        found: Vec<Record>,
        http: &dyn Fetcher,
    ) -> SondeResult<Vec<Record>> {
        let query = req.query.trim().to_lowercase();
        let Some(tag) = query.strip_prefix('#').filter(|t| is_tag(t)) else {
            return Ok(found);
        };
        let since = req.time_range.and_then(web::since);
        let (mut found, whole_list) = newest_of(http, found, true, tag, req.max_results).await;
        found.retain(|r| since.is_none() || r.published_date >= since);
        part(found, whole_list, SOME_ACCOUNTS)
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
            Some(Target::Profile(name)) => profile(http, name, limit).await,
            Some(Target::Tag(tag)) => hashtag(http, tag, limit).await,
            Some(Target::Post(code)) => {
                let id = media_id(code).ok_or_else(|| SondeError::not_found("post", code))?;
                match thread(http, code, &id.to_string(), limit).await {
                    Ok(records) => Ok(records),
                    Err(e) => {
                        let embed = format!("https://www.instagram.com/p/{code}/embed/captioned/");
                        let html = page(http, web::url(&embed)?).await?;
                        let mut post = embedded_post(&html, code).ok_or(e)?;
                        lacks_comments(&mut post, limit);
                        Ok(vec![post])
                    }
                }
            }
            None => Err(SondeError::invalid("not a profile, post or hashtag")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use sonde_proto::{ChallengeVerdict, FetchResponse, HeaderList};

    #[test]
    fn addresses_and_short_codes() {
        let ask = |path: &str| {
            let url = Url::parse(&format!("https://www.instagram.com/{path}")).unwrap();
            format!("{:?}", target(&url))
        };
        assert_eq!(ask("example/"), "Some(Profile(\"example\"))");
        assert_eq!(ask("example/reel/DhV/"), "Some(Post(\"DhV\"))");
        assert_eq!(ask("explore/tags/b/"), "Some(Tag(\"b\"))");
        assert_eq!(ask("explore/"), "None");
        assert_eq!(media_id("DhV6BgVjfta"), Some(4_059_405_829_282_855_770));
        assert_eq!(media_id("a.b"), None);
    }

    #[test]
    fn a_post_with_its_media_and_without_hidden_counts() {
        let mut item = json!({
            "code": "DhV", "product_type": "carousel_container", "taken_at": 1_798_212_600,
            "user": { "username": "example", "full_name": "Example" },
            "caption": { "text": "First line\nand more" }, "like_count": 9, "comment_count": 2,
            "carousel_media": [
                { "display_uri": "https://a.example/1.jpg" },
                { "display_uri": "https://a.example/2.jpg",
                  "video_versions": [{ "url": "https://a.example/2.mp4" }] },
            ],
        });
        let got = post(&item).unwrap();
        assert_eq!(got.title, "example: First line");
        assert_eq!(got.published_date.as_deref(), Some("2026-12-25T15:30:00Z"));
        assert_eq!(got.fields["author"], "Example");
        assert_eq!(got.fields["likes"], 9);
        assert_eq!(got.fields["media"][1]["type"], "video");
        assert!(!got.fields.contains_key("missing") && !got.fields.contains_key("hidden"));
        // The whole picture where there is one, not a smaller form of it.
        let mut pictured = |first: &str| {
            let sizes =
                json!([{ "url": first }, { "url": "https://a.example/1.jpg?stp=c0.1a_s9x9" }]);
            item["carousel_media"][0]["image_versions2"] = json!({ "candidates": sizes });
            post(&item).unwrap().fields["media"][0].clone()
        };
        for whole in [
            "https://a.example/1.jpg?stp=dst-jpg_e35_tt6&x=p1x1",
            "https://a.example/w.jpg",
        ] {
            assert_eq!(pictured(whole), json!({ "type": "image", "url": whole }));
        }
        for smaller in [
            "",
            "https://a.example/1.jpg?a=1&stp=dst-jpg_e35_p720x720_tt6",
            "https://a.example/1.jpg?stp=s320x320",
        ] {
            assert_eq!(pictured(smaller)["url"], "https://a.example/1.jpg");
        }
        item["carousel_media"][0] = json!({});
        let got = post(&item).unwrap();
        assert_eq!(got.fields["media"].as_array().map(Vec::len), Some(1));
        assert_eq!(got.fields["missing"], json!(["media"]));
        item["display_uri"] = json!("https://a.example/cover.jpg");
        for none in [json!([]), json!(null)] {
            item["carousel_media"] = none;
            let got = post(&item).unwrap();
            assert_eq!(got.fields["media"].as_array().map(Vec::len), Some(1));
            assert_eq!(got.fields["missing"], json!(["media"]));
        }
        item["caption"].take();
        assert_eq!(post(&item).unwrap().fields["missing"], json!(["media"]));
        item.as_object_mut().unwrap().remove("caption");
        let gone = json!(["media", "text"]);
        assert_eq!(post(&item).unwrap().fields["missing"], gone);
        item["play_count"] = 7.into();
        item["like_and_view_counts_disabled"] = false.into();
        let got = post(&item).unwrap();
        assert_eq!(
            (&got.fields["likes"], &got.fields["views"]),
            (&json!(9), &json!(7))
        );
        assert!(!got.fields.contains_key("hidden"));
        item["like_and_view_counts_disabled"] = true.into();
        let got = post(&item).unwrap();
        assert!(!got.fields.contains_key("likes") && got.fields["comments"] == 2);
        assert!(!got.fields.contains_key("views"));
        assert_eq!(got.fields["hidden"], json!(["likes", "views"]));
        assert!(post(&json!({})).is_none());
    }

    #[test]
    fn a_comment_without_words_or_a_picture_says_so() {
        let mut said = json!({ "pk": "1", "text": null, "user": { "username": "example" } });
        assert_eq!(comment(&said, "p/").fields["missing"], json!(["text"]));
        said["giphy_media_info"] = json!({ "first_party_cdn_proxied_images": {
            "fixed_height": { "url": "https://a.example/1.gif" } } });
        assert!(!comment(&said, "p/").fields.contains_key("missing"));
    }

    #[test]
    fn a_private_account_says_so() {
        let user = json!({ "username": "example", "biography": "Hi", "is_private": true });
        let got = account(&user, 3.into()).unwrap();
        assert_eq!(got.text, "Hi");
        assert_eq!(got.fields["private"], true);
        assert_eq!(got.fields["posts"], 3);
    }

    #[test]
    fn only_the_exact_hashtag_counts() {
        assert!(tagged("New #Köln, #b", "köln") && tagged("#a#b", "b"));
        assert!(!tagged("#berlinfood berlin", "berlin"));
    }

    #[test]
    fn the_embeds_stand_in() {
        let html = include_str!("../fixtures/instagram_profile.html");
        let got = embedded_profile(&context(html).unwrap()).unwrap();
        assert_eq!(got[0].title, "Example");
        assert_eq!(got[0].fields["followers"], 104_391_773);
        assert_eq!(got.len(), 2);
        assert_eq!(got[1].url, "https://www.instagram.com/p/DhV6BgVjfta/");
        assert!(got[1].fields["likes"].is_u64() && got[1].published_date.is_some());
        assert!(context("<html></html>").is_none());
        let caption = |shown: Value| {
            let mut media = json!({ "shortcode": "Dh" });
            if !shown.is_null() {
                media["edge_media_to_caption"] = json!({ "edges": shown });
            }
            let about = json!({ "username": "example",
                "graphql_media": [{ "shortcode_media": media }] });
            let got = embedded_profile(&about).unwrap().remove(1);
            let missing = got.fields.get("missing").cloned().unwrap_or_default();
            missing.to_string().contains("text")
        };
        assert!(caption(Value::Null) && !caption(json!([])));

        let html = include_str!("../fixtures/instagram_post.html");
        let got = embedded_post(html, "Bs").unwrap();
        assert_eq!(got.fields["author"], "example");
        assert_eq!(got.text, "One line.\n\n#example");
        assert_eq!(got.fields["likes"], 60_107_923);
        assert_eq!(got.fields["comments"], 3_754_227);
        assert_eq!(got.fields["missing"], json!(["time", "media"]));
        let got = embedded_post(&html.replace("SocialProof", "Other"), "Bs").unwrap();
        assert_eq!(got.fields["missing"], json!(["time", "media", "likes"]));
        assert!(!got.fields.contains_key("hidden"));
    }

    /// Instagram for an address whose queries are refused, all but those in `answered`.
    struct Site {
        answered: &'static [&'static str],
        /// The answer to a refused query. Empty is a status 401.
        refusal: &'static str,
        /// Whether the pages carry their data.
        pages: bool,
    }

    #[async_trait]
    impl Fetcher for Site {
        async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
            let form = req.body.as_ref().map_or("", |b| b.expose());
            let script = |data: Value| {
                format!(
                    "<html><script type=\"application/json\">{{\"require\":[[{data}]]}}</script>"
                )
            };
            let page = self.pages;
            let body = match req.url.path() {
                "/api/graphql" => match self.answered.iter().find(|q| form.contains(**q)) {
                    Some(&TIMELINE) => json!({ "data": { "xig_user_by_username": {
                        "polaris_ordered_timeline_connection": { "edges": [
                            { "node": { "pk": "1" } }, { "node": { "pk": "2" } }] } } } })
                    .to_string(),
                    Some(other) => panic!("{other}"),
                    None => self.refusal.to_owned(),
                },
                "/example/embed/" => include_str!("../fixtures/instagram_profile.html").to_owned(),
                "/p/DhV6BgVjfta/embed/captioned/" => {
                    include_str!("../fixtures/instagram_post.html").to_owned()
                }
                // Only some addresses see a profile, the others a login form.
                "/example/" if page && req.via_fallback => script(json!({ "data": {
                    "xig_user_by_username": { "username": "example", "full_name": "Example",
                        "biography": "All about\nexamples.", "follower_count": 9, "following_count": 3 } } })),
                "/p/DhV6BgVjfta/" if page => script(json!({ "data": { "xig_polaris_media": {
                    "if_not_gated_logged_out": { "code": "DhV6BgVjfta", "taken_at": 1_798_212_600,
                        "user": { "username": "example" }, "caption": null, "display_uri": "https://a.example/1.jpg" },
                    "comments_connection": { "edges": [{ "node": {
                        "pk": "5", "text": "Nice", "user": { "username": "someone" } } }] } } } })),
                _ => "<html>Log in</html>".to_owned(),
            };
            Ok(FetchResponse {
                final_url: req.url,
                status: if body.is_empty() { 401 } else { 200 },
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

    /// Answers the query for a post with this, and no other.
    struct Post(String);

    #[async_trait]
    impl Fetcher for Post {
        async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
            let form = req.body.as_ref().map_or("", |b| b.expose());
            let known = form.contains(POST);
            Ok(FetchResponse {
                final_url: req.url,
                status: if known { 200 } else { 401 },
                headers: HeaderList::default(),
                body: if known { self.0.clone() } else { String::new() }.into(),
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

    /// Says how often it was asked.
    #[derive(Default)]
    struct Enough(std::sync::atomic::AtomicUsize);

    #[async_trait]
    impl Fetcher for Enough {
        async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let mut got = Post(String::new()).fetch(req).await?;
            got.status = 429;
            got.headers.push("Retry-After", "0");
            Ok(got)
        }
        fn classify(&self, _: u16, _: &HeaderList, _: &[u8]) -> ChallengeVerdict {
            ChallengeVerdict::default()
        }
    }

    /// Instagram for an address it knows: this status and answer to every query. Says what it
    /// was told, and what was asked through the proxy.
    struct Known(u16, &'static str, std::sync::Mutex<Vec<&'static str>>);

    #[async_trait]
    impl Fetcher for Known {
        async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
            if req.via_fallback {
                self.2.lock().unwrap().push("proxy");
            }
            let mut got = Post(self.1.to_owned()).fetch(req).await?;
            (got.status, got.body) = (self.0, self.1.into());
            Ok(got)
        }
        fn classify(&self, _: u16, _: &HeaderList, _: &[u8]) -> ChallengeVerdict {
            ChallengeVerdict::default()
        }
        fn shown(&self, _: &Url) {
            self.2.lock().unwrap().push("shown");
        }
        fn login(&self, _: &Url, pause: Duration) -> SondeResult<()> {
            self.2.lock().unwrap().push("login");
            Err(SondeError::slow_down(pause))
        }
    }

    #[tokio::test]
    async fn only_a_refused_query_means_asked_too_often() {
        for (status, body, want) in [
            (200, r#"{"data":{"a":1}}"#, "shown"),
            (200, r#"{"errors":[1]}"#, "proxy"),
            (200, "<html>Log in</html>", "proxy"),
            (500, "", "proxy"),
            (401, "", "login"),
        ] {
            let site = Known(status, body, Default::default());
            let got = ask(&site, POST, json!({})).await;
            assert_eq!(*site.2.lock().unwrap(), [want], "{status} {body}");
            if status == 401 {
                assert_eq!(got.unwrap_err(), SondeError::slow_down(LIMIT));
            }
        }
    }

    #[tokio::test]
    async fn a_429_is_not_asked_again_through_the_proxy() {
        let site = Enough::default();
        for error in [
            ask(&site, POST, json!({})).await.unwrap_err(),
            carried(&site, "example", "user", |_| true)
                .await
                .unwrap_err(),
        ] {
            assert_eq!(error.code, ErrorCode::RateLimited);
            assert_eq!(error.retry_after_ms, Some(0));
        }
        assert_eq!(site.0.into_inner(), 2);
    }

    async fn read(site: &Site, path: &str) -> Vec<Record> {
        let url = Url::parse(&format!("https://www.instagram.com/{path}")).unwrap();
        Instagram.read(&url, Some(3), site).await.unwrap()
    }

    #[tokio::test]
    async fn the_page_stands_in_for_a_refused_query() {
        let site = Site {
            answered: &[],
            refusal: "",
            pages: true,
        };
        let got = read(&site, "example/").await;
        assert_eq!(got[0].text, "All about\nexamples.");
        assert_eq!(got[0].fields["following"], 3);
        assert_eq!(got[0].fields["posts"], 5070);
        assert_eq!(got[0].fields["missing"], json!(["category", "older posts"]));
        assert_eq!(got.len(), 2, "the post of the embed");
        let got = read(&site, "p/DhV6BgVjfta/").await;
        assert_eq!(
            got[0].published_date.as_deref(),
            Some("2026-12-25T15:30:00Z")
        );
        assert_eq!(got[0].fields["media"][0]["url"], "https://a.example/1.jpg");
        assert_eq!(got[0].fields["missing"], json!(["more comments"]));
        assert_eq!(got[1].text, "Nice");
    }

    #[tokio::test]
    async fn an_answer_with_less_says_what_is_missing() {
        let site = Site {
            answered: &[],
            refusal: "",
            pages: false,
        };
        let got = read(&site, "example/").await;
        assert_eq!(got[0].fields["followers"], 104_391_773);
        let missing = json!(["biography", "following", "older posts"]);
        assert_eq!(got[0].fields["missing"], missing);
        assert!(got[0].cut);
        let url = Url::parse("https://www.instagram.com/example/").unwrap();
        let one = Instagram.read(&url, Some(1), &site).await.unwrap();
        let missing = json!(["biography", "following", "some posts"]);
        assert_eq!(
            one[0].fields["missing"], missing,
            "as many, maybe not the newest"
        );
        let got = read(&site, "p/DhV6BgVjfta/").await;
        let missing = json!(["time", "media", "comments"]);
        assert_eq!(got[0].fields["missing"], missing);
        let url = Url::parse("https://www.instagram.com/p/DhV6BgVjfta/").unwrap();
        let alone = Instagram.read(&url, Some(0), &site).await.unwrap();
        assert_eq!(alone[0].fields["missing"], json!(["time", "media"]));
    }

    #[tokio::test]
    async fn errors_with_empty_data_are_a_refusal() {
        for pages in [true, false] {
            let site = Site {
                answered: &[],
                refusal: r#"{"data":{"xig_user_by_username":null},"errors":[{"message":"no"}]}"#,
                pages,
            };
            let got = read(&site, "example/").await;
            assert_eq!(got.len(), 2, "the post of the embed");
            assert_eq!(got[0].text.is_empty(), !pages, "the page has a biography");
            let missing = got[0].fields["missing"].as_array().unwrap();
            assert!(missing.contains(&"older posts".into()));
        }
        // Whatever came with them. Nobody by that name is no refusal.
        let part = json!({ "data": { "a": 1, "b": null }, "errors": [{}] });
        assert!(told(part).is_none());
        assert!(told(json!({ "data": { "a": 1 }, "errors": [] })).is_some());
        assert!(told(json!({ "data": { "a": null } })).is_some());
        assert!(listed(Value::Null).is_err() && listed(json!({ "edges": [] })).is_ok());
    }

    #[tokio::test]
    async fn a_gated_post_is_read_from_its_page() {
        let site = |pages| Site {
            answered: &[],
            refusal: r#"{"data":{"xig_polaris_media":{"if_not_gated_logged_out":null}}}"#,
            pages,
        };
        let got = read(&site(true), "p/DhV6BgVjfta/").await;
        assert!(got[0].published_date.is_some() && got[1].text == "Nice");
        let got = read(&site(false), "p/DhV6BgVjfta/").await;
        assert_eq!(got[0].text, "One line.\n\n#example", "the embed");
    }

    #[tokio::test]
    async fn comments_that_did_not_come_are_missing() {
        // The query for the comments fails, and the post brings none.
        const OPEN: &str = r#"{"data":{"xig_polaris_media":{"if_not_gated_logged_out":{
            "code":"DhV6BgVjfta","user":{"username":"example"},"caption":null,"comment_count":COUNT}LIST}}}"#;
        let url = Url::parse("https://www.instagram.com/p/DhV6BgVjfta/").unwrap();
        for (count, list, limit, missing) in [
            ("7", "", Some(3), true),
            ("7", "", None, true),
            ("null", "", Some(3), true),
            ("7", r#","comments_connection":{"edges":[]}"#, Some(3), true),
            (
                "7",
                r#","comments_connection":{"edges":[],"page_info":{"has_next_page":true,"end_cursor":"a"}}"#,
                Some(3),
                true,
            ),
            ("12", r#","comments_connection":{"edges":{}}"#, None, true),
            ("12", r#","comments_connection":{"edges":[]}"#, None, true),
            ("0", "", Some(3), false),
            ("7", "", Some(0), false),
        ] {
            let answer = OPEN.replace("COUNT", count).replace("LIST", list);
            let got = Instagram.read(&url, limit, &Post(answer)).await.unwrap();
            let said = got[0].fields.get("missing");
            let wanted = missing.then(|| json!(["comments"]));
            assert_eq!(said, wanted.as_ref(), "{count} {list} {limit:?}");
        }
    }

    #[tokio::test]
    async fn posts_that_did_not_come_are_not_no_posts() {
        let site = Site {
            answered: &[TIMELINE],
            refusal: "",
            pages: true,
        };
        let got = read(&site, "example/").await;
        assert_eq!(got.len(), 2, "the list came, its posts did not");
        assert_eq!(got[0].fields["missing"], json!(["category", "older posts"]));
    }

    fn dated(days: &[u8]) -> Vec<Record> {
        let record = |day: &u8| Record {
            published_date: Some(format!("2026-12-{day:02}")),
            ..Record::default()
        };
        days.iter().map(record).collect()
    }

    fn days(posts: &[Record]) -> Vec<&str> {
        let dates = posts.iter().filter_map(|p| p.published_date.as_deref());
        dates.map(|d| &d[8..]).collect()
    }

    #[test]
    fn a_pinned_post_is_older_than_one_below() {
        let list = |ids: &[u64]| -> Vec<Value> {
            let post = |id: &u64| json!({ "pk": id.to_string() });
            ids.iter().map(post).collect()
        };
        assert_eq!(pinned(&list(&[9, 8, 7, 6, 5])), 0);
        assert_eq!(pinned(&list(&[3, 1, 9, 8, 7])), 2);
        // Only the first three can be pinned; one below was uploaded long before it came out.
        assert_eq!(pinned(&list(&[9, 8, 7, 2, 6])), 0);
        assert_eq!(pinned(&[]), 0);
    }

    #[test]
    fn one_account_does_not_fill_the_list() {
        let posts = vec![
            (9, "a"),
            (8, "a"),
            (7, "a"),
            (6, "a"),
            (5, "b"),
            (9, "a"),
            (4, "c"),
        ];
        assert_eq!(shared_out(posts.clone(), 4), [9, 8, 7, 5]);
        assert_eq!(shared_out(posts, 9), [9, 8, 7, 5, 4, 6], "none is lost");
    }

    /// Instagram whose queries are answered by this, from the query and its variables. Nothing
    /// means that the answer never comes. Pages are the login form.
    struct Says<F>(F);

    #[async_trait]
    impl<F: Fn(&str, &Value) -> Option<Value> + Send + Sync> Fetcher for Says<F> {
        async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
            let mut body = "<html>Log in</html>".to_owned();
            if let Some(form) = req.body.as_ref().map(|b| b.expose().to_owned()) {
                assert_eq!(req.headers.get("sec-fetch-site"), Some("same-origin"));
                assert_eq!(
                    req.profile,
                    BrowserProfile::Raw,
                    "refused to a copied browser"
                );
                let form = Url::parse(&format!("https://form.invalid/?{form}")).unwrap();
                let form: HashMap<_, _> = form.query_pairs().into_owned().collect();
                let variables = serde_json::from_str(&form["variables"]).unwrap();
                match (self.0)(&form["doc_id"], &variables) {
                    Some(answer) => body = answer.to_string(),
                    None => std::future::pending().await,
                }
            }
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

    /// The same with a page for every embed.
    struct Embeds<T>(T, String);

    #[async_trait]
    impl<T: Fetcher> Fetcher for Embeds<T> {
        async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
            let embed = req.url.path().ends_with("/embed/");
            let mut answer = self.0.fetch(req).await?;
            if embed {
                answer.body = self.1.clone().into();
            }
            Ok(answer)
        }
        fn classify(&self, _: u16, _: &HeaderList, _: &[u8]) -> ChallengeVerdict {
            ChallengeVerdict::default()
        }
    }

    const CODES: [&str; 3] = ["DhC", "DhB", "DaA"];

    fn number_in(code: &str) -> String {
        media_id(code).unwrap().to_string()
    }

    /// A post of `CODES`, the first the newest.
    fn a_post(code: &str, caption: &str) -> Value {
        let at = CODES.iter().position(|c| *c == code).unwrap() as u64;
        json!({ "code": code, "pk": number_in(code), "taken_at": 1_798_300_000 - at * 1_000_000,
            "caption": { "text": caption }, "comment_count": 0, "user": { "username": "example" } })
    }

    fn whole_post(code: &str, caption: &str) -> Value {
        json!({ "data": { "xig_polaris_media": {
            "if_not_gated_logged_out": a_post(code, caption),
            "comments_connection": { "edges": [] } } } })
    }

    fn list_of(codes: &[&str], caption: &str) -> Value {
        let edges = codes.iter().map(|c| json!({ "node": a_post(c, caption) }));
        json!({ "data": { "xig_user_by_username": { "polaris_ordered_timeline_connection": {
            "edges": edges.collect::<Vec<_>>() } } } })
    }

    fn asked_for(variables: &Value) -> &'static str {
        let is = |code: &&str| variables["media_id"] == number_in(code);
        CODES.into_iter().find(is).unwrap()
    }

    fn popular_of(code: &str, caption: &str) -> Value {
        json!({ "data": { "xig_logged_out_popular_search_media_info":
            { "edges": [{ "node": a_post(code, caption) }] } } })
    }

    async fn ask_for(
        site: &dyn Fetcher,
        path: &str,
        limit: Option<usize>,
    ) -> SondeResult<Vec<Record>> {
        let url = Url::parse(&format!("https://www.instagram.com/{path}")).unwrap();
        Instagram.read(&url, limit, site).await
    }

    fn codes(records: &[Record]) -> Vec<&str> {
        let codes = records.iter().filter_map(|r| r.url.split("/p/").nth(1));
        codes.map(|code| code.trim_end_matches('/')).collect()
    }

    #[tokio::test]
    async fn a_hashtag_has_the_newest_posts_of_its_popular_accounts() {
        let site = Says(|query: &str, variables: &Value| {
            Some(match query {
                POPULAR => popular_of("DaA", "Bread #Rye"),
                TIMELINE => list_of(&["DhC", "DhB"], "Bread #Rye"),
                // Its tag went after the list was made.
                _ if asked_for(variables) == "DhC" => whole_post("DhC", "Wheat #ryebread"),
                _ => whole_post(asked_for(variables), "Bread #Rye"),
            })
        });
        let got = ask_for(&site, "explore/tags/rye/", Some(5)).await.unwrap();
        assert_eq!(codes(&got), ["DhB", "DaA"], "not the one with another tag");
        assert!(!got[0].fields.contains_key("missing"));
        let none = ask_for(&site, "explore/tags/rye/", Some(0)).await.unwrap();
        assert_eq!(none.len(), 1, "there are some, but nobody asked for them");
    }

    #[tokio::test]
    async fn the_newest_may_stand_on_the_second_page() {
        // Twelve posts, one an hour, then one that is newer than ten of them.
        let page = |letters: &str, next: bool| {
            let edges = letters.chars().map(|c| {
                let code = format!("Dh{c}");
                json!({ "node": { "code": code, "pk": number_in(&code) } })
            });
            json!({ "data": { "xig_user_by_username": { "polaris_ordered_timeline_connection": {
                "edges": edges.collect::<Vec<_>>(),
                "page_info": { "has_next_page": next, "end_cursor": "two" } } } } })
        };
        for refused in [false, true] {
            let site = Says(|query: &str, variables: &Value| {
                Some(match query {
                    PROFILE => json!({ "data": { "xig_user_by_username": {
                        "pk": "1", "username": "example" } } }),
                    TIMELINE if variables["after"].is_null() => page("ZYXWVUTSRQPO", true),
                    TIMELINE if refused => {
                        json!({ "errors": [{ "message": "Rate limit exceeded" }] })
                    }
                    TIMELINE => page("A", false),
                    POST => {
                        let id = variables["media_id"].as_str().unwrap();
                        let known = ('A'..='Z').map(|c| (c, format!("Dh{c}")));
                        let mut known = known.filter(|(_, code)| number_in(code) == id);
                        let (letter, code) = known.next().unwrap();
                        let hour = if letter == 'A' {
                            88.5
                        } else {
                            f64::from(letter as u32)
                        };
                        json!({ "data": { "xig_polaris_media": { "if_not_gated_logged_out": {
                            "code": code, "user": { "username": "example" },
                            "taken_at": 1_798_000_000 + (hour * 3600.0) as u64 } } } })
                    }
                    _ => json!({ "errors": [{}] }),
                })
            });
            let got = ask_for(&site, "example/", Some(4)).await.unwrap();
            let missing = got[0].fields["missing"].as_array().unwrap();
            assert_eq!(missing.contains(&"some posts".into()), refused);
            let wanted = if refused {
                ["DhZ", "DhY", "DhX", "DhW"]
            } else {
                ["DhZ", "DhY", "DhA", "DhX"]
            };
            assert_eq!(codes(&got[1..]), wanted);
        }
    }

    #[tokio::test]
    async fn found_posts_without_the_tag_are_left_out() {
        let site = Says(|query: &str, variables: &Value| match query {
            TIMELINE => Some(list_of(&["DhC", "DhB"], "Wheat")),
            _ => Some(whole_post(asked_for(variables), "Wheat")),
        });
        let found = vec![post(&a_post("DaA", "Wheat")).unwrap()];
        let req = SearchRequest::new("#rye");
        let got = Instagram.follow(&req, found, &site).await.unwrap();
        assert!(got.is_empty());
    }

    fn refusal() -> Value {
        json!({ "errors": [{ "message": "Rate limit exceeded" }] })
    }

    /// The first page of popular reels, which says that there is another.
    fn first_reels(code: &str, caption: &str) -> Value {
        let mut answer = popular_of(code, caption);
        answer["data"]["xig_logged_out_popular_search_media_info"]["page_info"] =
            json!({ "has_next_page": true, "end_cursor": "two" });
        answer
    }

    #[tokio::test]
    async fn a_list_shorter_than_the_profile_tells_is_not_whole() {
        // The embed page, which tells the number, is a fixture with 5070 posts.
        for (codes, limit, said) in [
            (&[][..], 6, Some("posts")),
            (&["DhC", "DhB"][..], 6, Some("older posts")),
            (&["DhC", "DhB"][..], 2, None),
            (&[][..], 0, None),
        ] {
            let says = Says(|query: &str, variables: &Value| {
                Some(match query {
                    PROFILE => json!({ "data": { "xig_user_by_username": {
                        "pk": "1", "username": "example" } } }),
                    TIMELINE => list_of(codes, ""),
                    POST => whole_post(asked_for(variables), ""),
                    _ => refusal(),
                })
            });
            let page = include_str!("../fixtures/instagram_profile.html");
            let site = Embeds(says, page.to_owned());
            let got = ask_for(&site, "example/", Some(limit)).await.unwrap();
            let missing = got[0].fields["missing"].as_array().unwrap();
            let missing: Vec<_> = missing.iter().filter(|m| *m != "category").collect();
            assert_eq!(missing, Vec::from_iter(said), "{codes:?} of {limit}");
        }
    }

    /// The post with these comments, which tells `told` of them.
    fn with_comments(told: &Value, ids: &[&str], page_info: Value) -> Value {
        let mut answer = whole_post("DhC", "");
        let media = &mut answer["data"]["xig_polaris_media"];
        media["id"] = format!("POLARIS_{}", number_in("DhC")).into();
        media["if_not_gated_logged_out"]["comment_count"] = told.clone();
        let one = |id| json!({ "node": { "pk": id, "text": id, "user": { "username": "b" } } });
        let edges: Vec<_> = ids.iter().map(one).collect();
        media["comments_connection"] = json!({ "edges": edges, "page_info": page_info });
        answer
    }

    #[tokio::test]
    async fn fewer_comments_than_the_post_tells_are_not_all() {
        let two = &["1", "2"][..];
        for (told, ids, limit, refused, said) in [
            // The post itself brings two, and the query for more is refused.
            (json!(30), two, Some(10), true, Some("more comments")),
            (json!(30), two, Some(2), true, None),
            (json!(2), two, Some(10), true, None),
            (Value::Null, two, Some(10), true, Some("more comments")),
            // The query answers with a list that ends after two.
            (json!(30), two, Some(10), false, Some("more comments")),
            (json!("30"), two, Some(10), false, Some("more comments")),
            (json!(2), two, Some(10), false, None),
            (Value::Null, two, Some(10), false, None),
            // Nobody said how many.
            (json!(30), two, None, false, Some("more comments")),
            (json!(2), two, None, false, None),
            // A list that is whole and empty, with the number hidden, is an answer.
            (Value::Null, &[], Some(10), false, None),
            (Value::Null, &[], Some(10), true, Some("comments")),
            (json!(30), &[], Some(10), false, Some("comments")),
        ] {
            let site = Says(|query: &str, _: &Value| {
                Some(match query {
                    COMMENTS if refused => refusal(),
                    _ => with_comments(&told, ids, json!({ "has_next_page": false })),
                })
            });
            let got = ask_for(&site, "p/DhC/", limit).await.unwrap();
            assert_eq!(got.len(), ids.len() + 1);
            let wanted = said.map(|said| json!([said]));
            let case = format!("{told} {ids:?} {limit:?} {refused}");
            assert_eq!(got[0].fields.get("missing"), wanted.as_ref(), "{case}");
        }
    }

    /// Takes this long for every answer.
    struct Slow<T>(T, Duration);

    #[async_trait]
    impl<T: Fetcher> Fetcher for Slow<T> {
        async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
            tokio::time::sleep(self.1).await;
            self.0.fetch(req).await
        }
        fn classify(&self, _: u16, _: &HeaderList, _: &[u8]) -> ChallengeVerdict {
            ChallengeVerdict::default()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_second_page_that_hangs_does_not_take_the_first() {
        let more = json!({ "has_next_page": true, "end_cursor": "two" });
        let site = Says(|query: &str, variables: &Value| match query {
            _ if variables["after"] == "two" => None,
            POPULAR => Some(first_reels("DaA", "Rye")),
            _ => Some(with_comments(&json!(30), &["1", "2"], more.clone())),
        });
        let site = Slow(site, Duration::from_secs(6));
        // `Sources` gives up after 20 seconds.
        let limit = Duration::from_secs(20);
        let got = timeout(limit, ask_for(&site, "p/DhC/", Some(10))).await;
        let got = got.unwrap().unwrap();
        assert_eq!(got.len(), 3);
        assert_eq!(got[0].fields["missing"], json!(["more comments"]));
        let req = SearchRequest::new("rye bread");
        let got = timeout(limit, Instagram.find(&req, &site)).await;
        assert_eq!(
            got.unwrap().unwrap()[0].fields["missing"],
            json!(["more posts"])
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_second_page_does_not_wait_for_the_posts_of_the_first() {
        // Two pages of twelve posts, the usual case for ten wanted.
        let page = |first: u8, next: bool| {
            let edges = (first..first + 12).map(|n| {
                let code = format!("Dh{}", char::from(b'A' + n));
                json!({ "node": { "code": code, "pk": number_in(&code) } })
            });
            let edges: Vec<_> = edges.rev().collect();
            json!({ "data": { "xig_user_by_username": { "polaris_ordered_timeline_connection": {
                "edges": edges,
                "page_info": { "has_next_page": next, "end_cursor": "two" } } } } })
        };
        let site = Says(|query: &str, variables: &Value| {
            Some(match query {
                TIMELINE if variables["after"].is_null() => page(12, true),
                TIMELINE => page(0, true),
                _ => {
                    let id: u64 = variables["media_id"].as_str().unwrap().parse().unwrap();
                    let code = format!("Dh{}", char::from(b'A' + (id % 64) as u8));
                    json!({ "data": { "xig_polaris_media": { "if_not_gated_logged_out": {
                        "code": code, "user": { "username": "example" },
                        "taken_at": 1_798_000_000 + id % 64 } } } })
                }
            })
        });
        let started = Instant::now();
        let site = Slow(site, Duration::from_secs(1));
        let got = timeline(&site, "example", 10).await.unwrap();
        assert_eq!(got.len(), 10);
        assert!(!got[0].cut);
        assert_eq!(
            started.elapsed().as_secs(),
            3,
            "two pages, then all posts at once"
        );
    }

    #[tokio::test]
    async fn posts_that_come_twice_count_once() {
        // Three posts on both pages, of six that the profile tells, once as a text.
        let page = |next: bool| {
            let mut list = list_of(&CODES, "");
            list["data"]["xig_user_by_username"]["polaris_ordered_timeline_connection"]["page_info"] =
                json!({ "has_next_page": next, "end_cursor": "two" });
            list
        };
        for told in ["6", "\"6\""] {
            let says = Says(|query: &str, variables: &Value| {
                Some(match query {
                    PROFILE => json!({ "data": { "xig_user_by_username": {
                        "pk": "1", "username": "example" } } }),
                    TIMELINE => page(variables["after"].is_null()),
                    POST => whole_post(asked_for(variables), ""),
                    _ => refusal(),
                })
            });
            let context = format!(r#"{{"context":{{"username":"example","posts_count":{told}}}}}"#);
            let site = Embeds(says, format!("{{\"contextJSON\":{}}}", json!(context)));
            let got = ask_for(&site, "example/", Some(6)).await.unwrap();
            assert_eq!(codes(&got), CODES);
            assert_eq!(got[0].fields["posts"], 6);
            assert_eq!(got[0].fields["missing"], json!(["category", "older posts"]));
        }
    }

    #[tokio::test]
    async fn a_private_account_says_so_and_lacks_no_posts() {
        for refused in [false, true] {
            let says = Says(|query: &str, _: &Value| {
                Some(match query {
                    PROFILE => json!({ "data": { "xig_user_by_username": {
                        "pk": "1", "username": "example", "is_private": true } } }),
                    TIMELINE if !refused => list_of(&[], ""),
                    _ => refusal(),
                })
            });
            let page =
                r#"{"contextJSON":"{\"context\":{\"username\":\"example\",\"posts_count\":6}}"}"#;
            let site = Embeds(says, page.to_owned());
            let got = ask_for(&site, "example/", Some(6)).await.unwrap();
            assert_eq!(got[0].fields["private"], true);
            assert_eq!(got[0].fields["missing"], json!(["category"]));
        }
    }

    #[tokio::test]
    async fn a_joint_post_names_the_others_and_nothing_is_guessed() {
        let site = Says(|query: &str, variables: &Value| {
            Some(match query {
                PROFILE => json!({ "data": { "xig_user_by_username": {
                    "pk": "1", "username": "example" } } }),
                TIMELINE => list_of(&CODES, ""),
                POST => {
                    let code = asked_for(variables);
                    let mut answer = whole_post(code, "");
                    let shown = &mut answer["data"]["xig_polaris_media"]["if_not_gated_logged_out"];
                    let (owner, others) = match code {
                        // Made together, under the name of the other account.
                        "DhC" => (
                            "other",
                            json!([
                            { "username": "example", "pk": "1" }, { "username": "Other" }]),
                        ),
                        "DhB" => ("example", json!([])),
                        _ => ("other", Value::Null),
                    };
                    shown["user"]["username"] = owner.into();
                    shown["coauthor_producers"] = others;
                    answer
                }
                _ => refusal(),
            })
        });
        let got = ask_for(&site, "example/", Some(3)).await.unwrap();
        assert_eq!(codes(&got), CODES);
        assert_eq!(got[1].fields["handle"], "other");
        let page = json!(["https://www.instagram.com/example/"]);
        assert_eq!(got[1].fields["with"], page);
        assert!(!got[2].fields.contains_key("with"), "its own");
        assert_eq!(got[3].fields["handle"], "other");
        assert!(
            !got[3].fields.contains_key("with"),
            "in the list, but without proof"
        );
    }

    #[tokio::test]
    async fn an_account_whose_list_leads_nowhere_is_missing_from_a_hashtag() {
        let site = Says(|query: &str, variables: &Value| {
            Some(match query {
                POPULAR => popular_of("DaA", "#rye"),
                TIMELINE => {
                    let mut list = list_of(&["DhB"], "#rye");
                    list["data"]["xig_user_by_username"]["polaris_ordered_timeline_connection"]["page_info"] =
                        json!({ "has_next_page": true, "end_cursor": null });
                    list
                }
                _ => whole_post(asked_for(variables), "#rye"),
            })
        });
        let got = ask_for(&site, "explore/tags/rye/", Some(5)).await.unwrap();
        assert_eq!(codes(&got), ["DhB", "DaA"]);
        assert_eq!(got[0].fields["missing"], json!([SOME_ACCOUNTS]));
    }

    #[tokio::test]
    async fn a_post_that_is_gated_now_is_kept_as_it_was_read() {
        let gated = json!({ "data": { "xig_polaris_media": { "if_not_gated_logged_out": null } } });
        let site = Says(|query: &str, _: &Value| {
            Some(match query {
                POPULAR => popular_of("DaA", "#rye"),
                TIMELINE => list_of(&["DaA"], "#rye"),
                _ => gated.clone(),
            })
        });
        let req = SearchRequest::new("#rye");
        let found = vec![post(&a_post("DaA", "#rye")).unwrap()];
        let got = Instagram.follow(&req, found, &site).await.unwrap();
        assert_eq!(codes(&got), ["DaA"]);
        assert!(
            !got[0].fields.contains_key("missing"),
            "it was read already"
        );
        let got = Instagram.find(&req, &site).await.unwrap();
        assert_eq!(codes(&got), ["DaA"]);
        assert_eq!(got[0].fields["missing"], json!([SOME_ACCOUNTS]));
    }

    #[tokio::test]
    async fn an_old_reel_does_not_stand_in_for_a_post_that_lost_its_tag() {
        let site = Says(|query: &str, variables: &Value| {
            Some(match query {
                POPULAR => popular_of("DaA", "#rye"),
                TIMELINE => list_of(&[], ""),
                _ => whole_post(asked_for(variables), "no tag any more"),
            })
        });
        let got = ask_for(&site, "explore/tags/rye/", Some(5)).await;
        assert_eq!(got.unwrap_err().code, ErrorCode::NotFound);
    }

    #[tokio::test]
    async fn a_hashtag_that_breaks_off_is_never_empty_or_silent() {
        // The reels, or the lists of their accounts, are refused in the middle.
        for (reels, lists) in [(true, false), (false, true)] {
            for caption in ["#rye", "nothing"] {
                let site = Says(|query: &str, variables: &Value| {
                    Some(match query {
                        POPULAR if !variables["after"].is_null() => refusal(),
                        POPULAR if reels => first_reels("DaA", caption),
                        POPULAR => popular_of("DaA", caption),
                        TIMELINE if lists => refusal(),
                        TIMELINE => list_of(&[], ""),
                        _ => whole_post(asked_for(variables), caption),
                    })
                });
                let read = ask_for(&site, "explore/tags/rye/", Some(5)).await;
                let req = SearchRequest::new("#rye");
                let searched = Instagram.find(&req, &site).await;
                let found = vec![post(&a_post("DaA", caption)).unwrap()];
                let followed = Instagram.follow(&req, found, &site).await;
                let mut answers = vec![read, searched];
                answers.extend(lists.then_some(followed));
                for got in answers {
                    if caption == "nothing" {
                        assert_eq!(got.unwrap_err().code, ErrorCode::UpstreamFailed);
                    } else {
                        assert_eq!(got.unwrap()[0].fields["missing"], json!([SOME_ACCOUNTS]));
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn popular_reels_that_break_off_say_so() {
        for refused in [false, true] {
            let site = Says(|_: &str, variables: &Value| {
                Some(match variables["after"].is_null() {
                    true => first_reels("DhC", "Rye"),
                    false if refused => refusal(),
                    false => popular_of("DhB", "Rye"),
                })
            });
            let got = Instagram
                .find(&SearchRequest::new("rye bread"), &site)
                .await;
            let got = got.unwrap();
            assert_eq!(got.len(), if refused { 1 } else { 2 });
            let wanted = refused.then(|| json!(["more posts"]));
            assert_eq!(got[0].fields.get("missing"), wanted.as_ref());
            let got = ask_for(&site, "popular/rye-bread/", Some(5)).await.unwrap();
            assert_eq!(got[0].fields.get("missing"), wanted.as_ref());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_account_that_does_not_answer_is_missing_from_a_hashtag() {
        let site = Says(|query: &str, variables: &Value| match query {
            POPULAR => Some(popular_of("DaA", "#rye")),
            TIMELINE => None,
            _ => Some(whole_post(asked_for(variables), "#rye")),
        });
        let got = ask_for(&site, "explore/tags/rye/", Some(5)).await.unwrap();
        assert_eq!(codes(&got), ["DaA"]);
        assert_eq!(got[0].fields["missing"], json!(["posts of some accounts"]));
    }

    #[tokio::test(start_paused = true)]
    async fn one_post_that_hangs_takes_no_other_with_it() {
        let user =
            json!({ "data": { "xig_user_by_username": { "username": "example", "pk": "7" } } });
        let site = Says(|query: &str, variables: &Value| match query {
            PROFILE => Some(user.clone()),
            ABOUT => None,
            TIMELINE => Some(list_of(&CODES, "")),
            _ if asked_for(variables) == "DhC" => None,
            _ => Some(whole_post(asked_for(variables), "")),
        });
        let got = ask_for(&site, "example/", Some(3)).await.unwrap();
        assert_eq!(codes(&got), ["DhB", "DaA"]);
        assert_eq!(
            got[0].fields["missing"],
            json!(["category", "number of posts", "some posts"])
        );
        let started = tokio::time::Instant::now();
        ask_for(&site, "example/", Some(0)).await.unwrap();
        assert!(
            started.elapsed() <= EXTRAS_PATIENCE,
            "the category holds nothing back"
        );
    }

    #[tokio::test]
    async fn answers_about_something_else_do_not_count() {
        let site = Says(|query: &str, _: &Value| {
            Some(match query {
                COMMENTS => json!({ "data": { "xig_polaris_media": { "id": "POLARIS_1",
                    "comments_connection": { "edges": [{ "node": { "text": "Other" } }] } } } }),
                PROFILE => json!({ "data": { "xig_user_by_username":
                    { "username": "example", "pk": "7" } } }),
                ABOUT => json!({ "data": { "user":
                    { "pk": "8", "account_type": 2, "category": "Bakery" } } }),
                _ => whole_post("DhB", ""),
            })
        });
        let error = ask_for(&site, "p/DhC/", None).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::UpstreamFailed);
        let got = ask_for(&site, "p/DhB/", Some(5)).await.unwrap();
        assert_eq!(got.len(), 1, "no comment of another post");
        let got = ask_for(&site, "example/", Some(0)).await.unwrap();
        assert!(!got[0].fields.contains_key("category") && !got[0].fields.contains_key("business"));
    }

    #[tokio::test]
    async fn an_answer_without_anything_is_no_statement() {
        let nothing = Says(|_: &str, _: &Value| Some(json!({ "data": {} })));
        let nobody = Says(|_: &str, _: &Value| {
            Some(json!({ "data": { "xig_user_by_username": null, "xig_polaris_media": null } }))
        });
        for path in ["example/", "p/DhC/", "explore/tags/rye/"] {
            let error = ask_for(&nothing, path, Some(3)).await.unwrap_err();
            assert_eq!(error.code, ErrorCode::UpstreamFailed, "{path}");
        }
        for path in ["example/", "p/DhC/"] {
            let error = ask_for(&nobody, path, Some(3)).await.unwrap_err();
            assert_eq!(error.code, ErrorCode::NotFound, "{path}");
        }
    }

    #[tokio::test]
    async fn skips_duplicate_fallback_retry_without_fallback_proxy() {
        use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

        struct DirectOnly(AtomicUsize, Option<ErrorCode>);
        #[async_trait]
        impl Fetcher for DirectOnly {
            async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
                self.0.fetch_add(1, Relaxed);
                if let Some(code) = self.1 {
                    return Err(SondeError::new(code, "no answer"));
                }
                Ok(FetchResponse {
                    final_url: req.url,
                    status: 200,
                    headers: HeaderList::default(),
                    body: "{}".into(),
                    truncated: false,
                    redirects: Vec::new(),
                    challenge: ChallengeVerdict::default(),
                    elapsed_ms: 0,
                })
            }
            fn classify(&self, _: u16, _: &HeaderList, _: &[u8]) -> ChallengeVerdict {
                ChallengeVerdict::default()
            }
            fn has_fallback_proxy(&self) -> bool {
                false
            }
        }

        let ask = async |direct: &DirectOnly| {
            let site = "https://www.instagram.com/graphql/query";
            graphql(direct, site, BrowserProfile::Firefox151, PROFILE, json!({}))
                .await
                .unwrap_err()
                .code
        };
        let hung = DirectOnly(AtomicUsize::new(0), Some(ErrorCode::Timeout));
        assert_eq!(ask(&hung).await, ErrorCode::Timeout, "the reason stays");
        let direct = DirectOnly(AtomicUsize::new(0), None);
        assert_eq!(ask(&direct).await, ErrorCode::UpstreamFailed);
        assert_eq!(
            direct.0.load(Relaxed),
            1,
            "must not repeat the same direct request when no fallback proxy exists"
        );
        assert!(
            carried(&direct, "example", "xig_user_by_username", |_| true)
                .await
                .is_err()
        );
        assert_eq!(direct.0.load(Relaxed), 2);
    }

    #[test]
    fn unknown_kinds_and_flags_give_no_value() {
        let mut item = a_post("DhC", "");
        item["like_count"] = 0.into();
        item["like_and_view_counts_disabled"] = "yes".into();
        let got = post(&item).unwrap().fields;
        assert!(!got.contains_key("likes") && !got.contains_key("hidden"));
        assert_eq!(got["missing"], json!(["likes", "views"]));
        let business = |kind: Value| {
            let user = json!({ "username": "example", "account_type": kind });
            account(&user, Value::Null)
                .unwrap()
                .fields
                .get("business")
                .cloned()
        };
        assert_eq!(business(2.into()), Some(true.into()));
        assert_eq!(business(3.into()), Some(false.into()));
        assert_eq!(business(9.into()), None);
    }

    #[test]
    fn a_list_that_leads_nowhere_ends() {
        let list = |more: bool, cursor: Value| json!({ "page_info": { "has_next_page": more, "end_cursor": cursor } });
        let here = Value::from("a");
        assert_eq!(next(&list(false, Value::Null), &here).unwrap(), None);
        assert_eq!(
            next(&list(true, "b".into()), &here).unwrap(),
            Some("b".into())
        );
        for cursor in [Value::Null, "".into(), "a".into()] {
            assert!(next(&list(true, cursor), &here).is_err());
        }
    }

    #[test]
    fn pinned_posts_are_not_the_newest() {
        let part = newest_first(dated(&[2, 18, 20, 19, 17]), false);
        assert_eq!(days(&part), ["20", "19", "18", "17"]);
        let all = newest_first(dated(&[2, 18, 20, 19, 17]), true);
        assert_eq!(days(&all), ["20", "19", "18", "17", "02"]);
    }

    proptest! {
        #[test]
        fn posts_come_newest_first(pins in prop::collection::vec(1u8..29, 0..4), rest in 0u8..20) {
            let mut list = pins;
            list.extend((1..=rest).rev());
            let got = newest_first(dated(&list), false);
            let got = days(&got);
            prop_assert!(got.is_sorted_by(|a, b| a >= b));
            prop_assert!(got.len() + PINS >= list.len());
        }

        #[test]
        fn any_code_is_survived(code in "\\PC{0,30}") {
            media_id(&code);
            tagged(&code, "a");
        }
    }
}
