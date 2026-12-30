//! Public Instagram profiles, posts, comments, and reels by hashtag or keyword, from the JSON
//! that its own pages ask for on behalf of visitors without an account. Where a query is
//! refused or gone, the page itself carries the same data. The pages made for embedding know
//! how many posts there are, and stand in last, with less.

use crate::embedded::{
    headline, host, json_after, number, page, path, prose, send, unix, upstream,
};
use crate::web::{self, between, fields, text as str_at};
use futures_util::{StreamExt, TryStreamExt, join, stream};
use serde_json::{Deserializer, Value, json};
use sonde_proto::{
    BrowserProfile, FetchRequest, Fetcher, HttpMethod, Record, SearchRequest, SearchTopic,
    Sensitive, SondeError, SondeResult, Source, Url, async_trait,
};
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Numbers under which Instagram keeps the queries of its pages, `Polaris…Query` in their scripts.
const PROFILE: &str = "27981003384861049";
const ABOUT: &str = "29442174885450179";
const TIMELINE: &str = "29483846714553007";
const POST: &str = "40693347346977537";
const COMMENTS: &str = "29066632289630283";
const POPULAR: &str = "29239994739034889";

/// Longer lists end here, so that a part arrives before the caller gives up.
const PATIENCE: Duration = Duration::from_secs(12);
/// An account can pin this many posts above the newest ones.
pub(crate) const PINS: usize = 3;
/// Posts of a profile when nobody said how many.
const FEW: usize = 6;
/// Requests at the same time for one answer.
const AT_ONCE: usize = 12;
/// Accounts asked for the newest posts with a hashtag, and how long they may take together.
const ACCOUNTS: usize = 36;
const REELS: usize = 48;
const ACCOUNTS_PATIENCE: Duration = Duration::from_secs(4);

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
    if let Ok(got) = web::json(http, req.clone()).await
        && let Some(data) = told(got)
    {
        return Ok(data);
    }
    // An address that asked too much is told to log in, with a status that others use as well.
    req.via_fallback = true;
    let got = web::json(http, req).await?;
    told(got).ok_or_else(|| upstream("the site did not answer this query"))
}

/// The data of an answer. With errors it may lack anything, and a good one never has any.
fn told(mut answer: Value) -> Option<Value> {
    let failed = answer["errors"].as_array().is_some_and(|e| !e.is_empty());
    let data = answer["data"].take();
    (data.is_object() && !failed).then_some(data)
}

/// The answer to a query as the page at `path` carries it for its own scripts, under `key`.
/// `good` says whether it holds what is needed.
async fn carried(
    http: &dyn Fetcher,
    path: &str,
    key: &str,
    good: fn(&Value) -> bool,
) -> SondeResult<Value> {
    let url = web::url(&format!("https://www.instagram.com/{path}/"))?;
    let mut req = FetchRequest::new(url);
    req.timeout_ms = 8_000;
    // A profile sends some addresses to the login form, which is a page like any other.
    for via_fallback in [false, true] {
        req.via_fallback = via_fallback;
        let html = send(http, req.clone()).await.unwrap_or_default();
        let found = json_after(&html, &format!("\"{key}\":"));
        if let Some(found) = found.into_iter().find(good) {
            return Ok(found);
        }
    }
    Err(upstream("the page carries no data"))
}

/// Names what the platform did not show.
fn lacks(record: &mut Record, what: &[&str]) {
    let missing = &mut record.fields.entry("missing").or_insert_with(|| json!([]));
    if let Some(all) = missing.as_array_mut() {
        all.extend(what.iter().map(|&w| w.into()));
    }
}

fn nodes(list: &Value) -> impl Iterator<Item = &Value> {
    let edges = list["edges"].as_array().into_iter().flatten();
    edges.map(|e| &e["node"])
}

/// Where the next page of a list starts, if there is one.
fn next(list: &Value) -> Option<Value> {
    let info = &list["page_info"];
    (info["has_next_page"] == true).then(|| info["end_cursor"].clone())
}

fn media(item: &Value) -> Vec<Value> {
    let one = |m: &Value| {
        let (kind, url) = match str_at(m, "/video_versions/0/url") {
            "" => ("image", str_at(m, "/display_uri")),
            video => ("video", video),
        };
        (!url.is_empty()).then(|| json!({ "type": kind, "url": url }))
    };
    match item["carousel_media"].as_array() {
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
    let hidden = item["like_and_view_counts_disabled"] == true;
    let shown = |key: &str| {
        if hidden {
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
    Some(Record {
        topic: SearchTopic::Post,
        title: format!("{handle}: {}", headline(text)),
        url: format!("https://www.instagram.com/p/{code}/"),
        text: text.to_owned(),
        published_date: unix(&item["taken_at"]),
        fields: fields([
            ("author", name.unwrap_or(handle).into()),
            ("handle", handle.into()),
            ("author_url", home(handle).into()),
            ("kind", kind.into()),
            ("likes", shown("like_count")),
            ("comments", item["comment_count"].clone()),
            ("views", shown("play_count")),
            ("media", media(item).into()),
        ]),
        ..Record::default()
    })
}

fn home(handle: &str) -> String {
    format!("https://www.instagram.com/{handle}/")
}

/// Text, time and counts of one post, and the comments that come with it. With a short code
/// its page, a hundred times as large, stands in for a refused query.
async fn whole(http: &dyn Fetcher, id: &str, code: Option<&str>) -> SondeResult<(Record, Value)> {
    let asked = ask(http, POST, json!({ "media_id": id })).await;
    let asked = asked.map(|mut data| data["xig_polaris_media"].take());
    let open = |media: &Value| post(&media["if_not_gated_logged_out"]).is_some();
    let mut media = match (asked, code) {
        // Without any media there is no such post. With one that is gated the page may show it.
        (Ok(media), _) if media.is_null() || open(&media) => media,
        (asked, Some(code)) => {
            let path = format!("p/{code}");
            let page = carried(http, &path, "xig_polaris_media", open).await;
            page.or(asked)?
        }
        (asked, None) => asked?,
    };
    let record = post(&media["if_not_gated_logged_out"]);
    let record = record.ok_or_else(|| SondeError::not_found("public post", id))?;
    Ok((record, media["comments_connection"].take()))
}

fn comment(item: &Value, post: &str) -> Record {
    let name = str_at(item, "/user/username");
    let text = str_at(item, "/text");
    Record {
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
    }
}

async fn comments(http: &dyn Fetcher, id: &str, after: Value) -> SondeResult<Value> {
    let variables = json!({ "media_id": id, "first": 50, "after": after });
    let mut data = ask(http, COMMENTS, variables).await?;
    listed(data["xig_polaris_media"]["comments_connection"].take())
}

/// A list that is empty is one, a list that is not there is none.
fn listed(list: Value) -> SondeResult<Value> {
    let list = Some(list).filter(Value::is_object);
    list.ok_or_else(|| upstream("the answer holds no list"))
}

/// Says that the comments of a post did not come, unless it has none or nobody asked for them.
fn lacks_comments(record: &mut Record, limit: Option<usize>) {
    if limit != Some(0) && record.fields.get("comments") != Some(&json!(0)) {
        lacks(record, &["comments"]);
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
            Some(1..) => Some(comments(http, id, Value::Null).await),
            _ => None,
        }
    };
    let (whole, more) = join!(whole(http, id, Some(code)), more);
    let (record, some) = whole?;
    let link = record.url.clone();
    let mut out = vec![record];
    let mut failed = matches!(more, Some(Err(_)));
    let mut list = match more {
        Some(Ok(list)) => list,
        _ => some,
    };
    failed |= !list.is_object();
    loop {
        out.extend(nodes(&list).map(|c| comment(c, &link)));
        let Some(after) = next(&list).filter(|_| limit.is_some_and(|n| out.len() <= n)) else {
            break;
        };
        list = match comments(http, id, after).await {
            Ok(list) if started.elapsed() < PATIENCE => list,
            _ => {
                (out[0].cut, failed) = (true, true);
                break;
            }
        };
    }
    if failed && out.len() == 1 {
        lacks_comments(&mut out[0], limit);
    } else if out[0].cut {
        lacks(&mut out[0], &["more comments"]);
    }
    Ok(out)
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

/// Twelve posts of an account with their captions but without their times, and where the next start.
async fn page_of(
    http: &dyn Fetcher,
    name: &str,
    after: Value,
) -> SondeResult<(Vec<Value>, Option<Value>)> {
    let variables = json!({ "username": name, "first": 12, "after": after,
        "__relay_internal__pv__PolarisSEOIsCrawlerrelayprovider": false });
    let mut data = ask(http, TIMELINE, variables).await?;
    let user = &mut data["xig_user_by_username"];
    let list = listed(user["polaris_ordered_timeline_connection"].take())?;
    Ok((nodes(&list).cloned().collect(), next(&list)))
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
    let wanted_and_pinned = wanted.saturating_add(pinned(&first.0));
    let more = stream::try_unfold(first.1, |after| async move {
        let Some(after) = after else {
            return SondeResult::Ok(None);
        };
        let (posts, next) = page_of(http, name, after).await?;
        Ok(Some((
            stream::iter(posts.into_iter().map(SondeResult::Ok)),
            next,
        )))
    });
    let posts = stream::iter(first.0.into_iter().map(Ok))
        .chain(more.try_flatten())
        .take(wanted_and_pinned)
        .map(|post| async move { Ok(whole(http, str_at(&post?, "/pk"), None).await?.0) })
        .buffered(AT_ONCE)
        .take_until(tokio::time::sleep(
            PATIENCE.saturating_sub(started.elapsed()),
        ))
        .boxed();
    let mut posts: Vec<SondeResult<Record>> = posts.collect().await;
    let late = started.elapsed() >= PATIENCE;
    // An account without posts is not the same as one whose posts did not come.
    if late && posts.is_empty() {
        return Err(upstream("the posts took too long"));
    }
    if !posts.is_empty() && posts.iter().all(Result::is_err) {
        return posts.remove(0).map(|post| vec![post]);
    }
    let missing = late || posts.iter().any(Result::is_err);
    let all = !missing && posts.len() < wanted_and_pinned;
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
    let mut text = str_at(user, "/biography").to_owned();
    if user["is_private"] == true {
        text += "\n\nThis account is private: only followers it accepted see its posts.";
    }
    Some(Record {
        title: match str_at(user, "/full_name") {
            "" => name.to_owned(),
            full => full.to_owned(),
        },
        url: home(name),
        text: text.trim().to_owned(),
        fields: fields([
            ("kind", "account".into()),
            ("handle", name.into()),
            ("followers", user["follower_count"].clone()),
            ("following", user["following_count"].clone()),
            ("posts", posts),
            ("verified", user["is_verified"].clone()),
            ("website", str_at(user, "/bio_links/0/url").into()),
            // 1 is a person, 2 a business, 3 a creator.
            (
                "business",
                user["account_type"].as_u64().map(|kind| kind == 2).into(),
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
    let mut data = ask(http, ABOUT, variables).await.ok()?;
    Some(data["user"].take()).filter(Value::is_object)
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
    let user = async {
        match ask(http, PROFILE, json!({ "username": name })).await {
            Ok(mut data) => {
                let mut user = data["xig_user_by_username"].take();
                if let Some(more) = about(http, str_at(&user, "/pk")).await {
                    user["account_type"] = more["account_type"].clone();
                    user["category"] = more["category"].clone();
                }
                Ok(user)
            }
            Err(e) => {
                let named = |user: &Value| !str_at(user, "/username").is_empty();
                let page = carried(http, name, "xig_user_by_username", named).await;
                page.or(Err(e))
            }
        }
    };
    let (user, posts, embed) = join!(user, posts, page(http, embed));
    let embed = embed.ok().and_then(|html| context(&html));
    let count = embed
        .as_ref()
        .map_or(Value::Null, |e| e["posts_count"].clone());
    let mut few = embed.as_ref().and_then(embedded_profile);
    let less = few.as_mut().map(|few| few.remove(0));
    let head = user.and_then(|user| {
        account(&user, count).ok_or_else(|| SondeError::not_found("profile", name))
    });
    let mut head = match head {
        Ok(mut head) => {
            if !head.fields.contains_key("business") {
                lacks(&mut head, &["category"]);
            }
            head
        }
        Err(e) => {
            let mut head = less.ok_or(e)?;
            lacks(&mut head, &["biography", "following"]);
            head
        }
    };
    let posts = match (posts, few) {
        (Ok(posts), _) => {
            if posts.first().is_some_and(|p| p.cut) {
                lacks(&mut head, &["some posts"]);
            }
            posts
        }
        (Err(_), Some(few)) => {
            let total = head.fields.get("posts").and_then(Value::as_u64);
            let all = total == Some(few.len() as u64);
            let mut few = newest_first(few, all);
            if !all && few.len() < wanted {
                head.cut = true;
                lacks(&mut head, &["older posts"]);
            }
            few.truncate(wanted);
            few
        }
        (Err(_), None) => {
            lacks(&mut head, &["posts"]);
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
/// chooses among them.
async fn popular(
    http: &dyn Fetcher,
    keyword: &str,
    wanted: usize,
    keep: impl Fn(&Record) -> bool,
) -> SondeResult<Vec<Record>> {
    let started = Instant::now();
    let mut out: Vec<Record> = Vec::new();
    let mut after = Some(Value::Null);
    while let Some(cursor) = after.take().filter(|_| out.len() < wanted) {
        let variables = json!({ "keyword": keyword, "media_count": 24, "after": cursor,
            "debug": null, "include_grid_engagement_signals": true, "include_post_date": true,
            "include_grid_media_style": false, "include_media_accessibility_caption": false,
            "include_reel_experience_fields": false });
        let data = match ask(http, POPULAR, variables).await {
            Err(e) if out.is_empty() => return Err(e),
            got => got.unwrap_or_default(),
        };
        let list = &data["xig_logged_out_popular_search_media_info"];
        let mut reels: Vec<_> = nodes(list).filter_map(post).filter(&keep).collect();
        for reel in &mut reels {
            reel.fields.insert("kind".into(), "reel".into());
        }
        out.extend(reels);
        after = next(list).filter(|_| started.elapsed() < PATIENCE);
    }
    out.truncate(wanted);
    Ok(out)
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
async fn recent(http: &dyn Fetcher, tag: &str, wanted: usize) -> SondeResult<Vec<Record>> {
    let mut reels = popular(http, tag, REELS, |_| true).await?;
    if reels.is_empty() {
        // Some words have no page of their own, but one with a second word.
        reels = popular(http, &format!("{tag} ideas"), REELS, |_| true).await?;
    }
    Ok(newest_of(http, reels, tag, wanted).await)
}

/// The newest posts with a hashtag from the accounts of these, which fill up what is missing.
async fn newest_of(
    http: &dyn Fetcher,
    mut reels: Vec<Record>,
    tag: &str,
    wanted: usize,
) -> Vec<Record> {
    let handle = |r: &Record| Some(r.fields.get("handle")?.as_str()?.to_owned());
    let mut names: Vec<String> = Vec::new();
    for name in reels.iter().filter_map(handle) {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names.truncate(ACCOUNTS);
    reels.retain(|r| tagged(&r.text, tag));
    let lists = stream::iter(names)
        .map(|name| async move { page_of(http, &name, Value::Null).await })
        .buffer_unordered(AT_ONCE)
        .take_until(tokio::time::sleep(ACCOUNTS_PATIENCE));
    let lists: Vec<_> = lists.collect().await;
    let posts = lists.iter().flatten().flat_map(|(posts, _)| posts);
    let with_tag = posts.filter(|p| tagged(str_at(p, "/caption/text"), tag));
    let mut found: Vec<(u64, &str)> = with_tag
        .map(|p| (number_of(p), str_at(p, "/user/username")))
        .collect();
    found.extend(reels.iter().filter_map(|r| {
        let id = media_id(r.url.rsplit('/').nth(1)?)?;
        Some((id, r.fields.get("handle")?.as_str()?))
    }));
    // Two more, in case one is gone or was published long after its upload.
    let ids = shared_out(found, wanted.saturating_add(2));
    let posts = stream::iter(ids)
        .map(|id| async move { whole(http, &id.to_string(), None).await })
        .buffered(AT_ONCE)
        .take_until(tokio::time::sleep(ACCOUNTS_PATIENCE));
    let posts: Vec<_> = posts.collect().await;
    let mut posts: Vec<_> = posts.into_iter().flatten().map(|(post, _)| post).collect();
    let spare: Vec<_> = reels
        .into_iter()
        .filter(|r| posts.iter().all(|p| p.url != r.url))
        .take(wanted.saturating_sub(posts.len()))
        .collect();
    posts.extend(spare);
    posts.sort_by(|a, b| b.published_date.cmp(&a.published_date));
    posts.truncate(wanted);
    posts
}

async fn hashtag(http: &dyn Fetcher, tag: &str, limit: Option<usize>) -> SondeResult<Vec<Record>> {
    let tag = percent_encoding::percent_decode_str(tag).decode_utf8_lossy();
    let tag = tag.to_lowercase();
    let wanted = limit.unwrap_or(24);
    // `/popular/` also takes several words.
    let mut posts = match is_tag(&tag) {
        true => recent(http, &tag, wanted).await?,
        false => popular(http, &tag.replace(['-', '+'], " "), wanted, |_| true).await?,
    };
    if posts.is_empty() {
        return Err(SondeError::not_found("public reels for", &tag));
    }
    posts.sort_by(|a, b| b.published_date.cmp(&a.published_date));
    let head = Record {
        title: format!("#{tag}"),
        url: format!("https://www.instagram.com/explore/tags/{tag}/"),
        text: "The newest posts of the accounts behind its popular reels. Instagram shows the \
               latest posts of everybody only after a login."
            .to_owned(),
        cut: true,
        ..Record::default()
    };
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
        post(&json!({
            "code": m["shortcode"],
            "user": { "username": about["username"] },
            "caption": m["edge_media_to_caption"]["edges"][0]["node"],
            "taken_at": m["taken_at_timestamp"],
            "like_count": m["edge_liked_by"]["count"],
            "comment_count": m["edge_media_to_comment"]["count"],
            "like_and_view_counts_disabled": m["like_and_view_counts_disabled"],
            "display_uri": m["display_url"],
            "__typename": if m["is_video"] == true { "XIGPolarisVideoMedia" } else { "" },
        }))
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
    lacks(&mut record, &["time", "media"]);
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
            return popular(http, &query.replace('#', ""), req.max_results, keep).await;
        };
        let mut found = recent(http, tag, req.max_results).await?;
        found.retain(keep);
        Ok(found)
    }
    async fn follow(
        &self,
        req: &SearchRequest,
        found: Vec<Record>,
        http: &dyn Fetcher,
    ) -> Vec<Record> {
        let query = req.query.trim().to_lowercase();
        let Some(tag) = query.strip_prefix('#').filter(|t| is_tag(t)) else {
            return found;
        };
        let since = req.time_range.and_then(web::since);
        let mut found = newest_of(http, found, tag, req.max_results).await;
        found.retain(|r| since.is_none() || r.published_date >= since);
        found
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
        item["like_and_view_counts_disabled"] = true.into();
        let got = post(&item).unwrap();
        assert!(!got.fields.contains_key("likes") && got.fields["comments"] == 2);
        assert!(post(&json!({})).is_none());
    }

    #[test]
    fn a_private_account_says_so() {
        let user = json!({ "username": "example", "biography": "Hi", "is_private": true });
        let got = account(&user, 3.into()).unwrap();
        assert!(got.text.starts_with("Hi\n\nThis account is private"));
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

        let html = include_str!("../fixtures/instagram_post.html");
        let got = embedded_post(html, "Bs").unwrap();
        assert_eq!(got.fields["author"], "example");
        assert_eq!(got.text, "One line.\n\n#example");
        assert_eq!(got.fields["likes"], 60_107_923);
        assert_eq!(got.fields["comments"], 3_754_227);
        assert_eq!(got.fields["missing"], json!(["time", "media"]));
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
                        "user": { "username": "example" }, "display_uri": "https://a.example/1.jpg" },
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
        assert!(!got[0].fields.contains_key("missing"));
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
            "code":"DhV6BgVjfta","user":{"username":"example"},"comment_count":COUNT}LIST}}}"#;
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

    /// Instagram for a hashtag: a popular reel of one account and its newer posts.
    struct Tagged;

    #[async_trait]
    impl Fetcher for Tagged {
        async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
            let form = req.body.as_ref().map_or("", |b| b.expose());
            let media = |code: &str, time: u64| {
                json!({ "code": code, "pk": media_id(code).unwrap().to_string(),
                    "taken_at": time, "caption": { "text": "Bread #Rye" },
                    "user": { "username": "example" } })
            };
            let data = if form.contains(POPULAR) {
                json!({ "xig_logged_out_popular_search_media_info":
                    { "edges": [{ "node": media("DaA", 1_780_000_000) }] } })
            } else if form.contains(TIMELINE) {
                let mut other = media("DhC", 1_798_300_000);
                other["caption"]["text"] = "Wheat #ryebread".into();
                json!({ "xig_user_by_username": { "polaris_ordered_timeline_connection": {
                    "edges": [{ "node": other }, { "node": media("DhB", 1_798_200_000) }] } } })
            } else {
                let (code, time) = match form.contains(&media_id("DhB").unwrap().to_string()) {
                    true => ("DhB", 1_798_200_000),
                    false => ("DaA", 1_780_000_000),
                };
                json!({ "xig_polaris_media": { "if_not_gated_logged_out": media(code, time) } })
            };
            Ok(FetchResponse {
                final_url: req.url,
                status: 200,
                headers: HeaderList::default(),
                body: json!({ "data": data }).to_string().into(),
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

    #[tokio::test]
    async fn a_hashtag_has_the_newest_posts_of_its_popular_accounts() {
        let url = Url::parse("https://www.instagram.com/explore/tags/rye/").unwrap();
        let got = Instagram.read(&url, Some(5), &Tagged).await.unwrap();
        let urls: Vec<_> = got.iter().skip(1).map(|r| r.url.as_str()).collect();
        let post = |code| format!("https://www.instagram.com/p/{code}/");
        assert_eq!(
            urls,
            [post("DhB"), post("DaA")],
            "not the one with another tag"
        );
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
