//! Threads profiles, posts with replies, and search, from the data embedded in the page. More
//! posts of a profile come from the query that the page names for them.

use crate::embedded::{find, first, headline, host, json_after, open, path, unix};
use crate::instagram::{PINS, graphql, newest_first};
use crate::web::{fields, text as str_at, with_query as link};
use serde_json::{Deserializer, Value};
use sonde_proto::{
    BrowserProfile, Fetcher, Record, SearchRequest, SearchTopic, SondeError, SondeResult, Source,
    Url, async_trait,
};
use std::time::{Duration, Instant};

/// Longer lists end here, so that a part arrives before the caller gives up.
const PATIENCE: Duration = Duration::from_secs(12);

pub(crate) struct Threads;

fn target(url: &Url) -> Option<(&str, Option<&str>)> {
    match (host(url), &path(url)[..]) {
        ("threads.com" | "threads.net", [name]) => Some((name.strip_prefix('@')?, None)),
        ("threads.com" | "threads.net", [name, "post", code]) => {
            Some((name.strip_prefix('@')?, Some(code)))
        }
        _ => None,
    }
}

fn media(p: &Value) -> Vec<Value> {
    let one = |m: &Value| {
        let (kind, url) = match str_at(m, "/video_versions/0/url") {
            "" => ("image", str_at(m, "/image_versions2/candidates/0/url")),
            video => ("video", video),
        };
        (!url.is_empty()).then(|| serde_json::json!({ "type": kind, "url": url }))
    };
    match p["carousel_media"].as_array() {
        Some(all) => all.iter().filter_map(one).collect(),
        None => one(p).into_iter().collect(),
    }
}

fn post(p: &Value) -> Option<Record> {
    let name = str_at(p, "/user/username");
    let text = str_at(p, "/caption/text");
    let code = str_at(p, "/code");
    if name.is_empty() || code.is_empty() {
        return None;
    }
    let home = format!("https://www.threads.com/@{name}");
    Some(Record {
        topic: SearchTopic::Post,
        title: format!("{name}: {}", headline(text)),
        url: format!("{home}/post/{code}"),
        text: text.to_owned(),
        published_date: unix(&p["taken_at"]),
        fields: fields([
            ("author", name.into()),
            ("author_url", home.into()),
            ("handle", name.into()),
            ("kind", "thread".into()),
            ("lang", p["detected_language"].clone()),
            ("media", media(p).into()),
            ("likes", p["like_count"].clone()),
            (
                "comments",
                p["text_post_app_info"]["direct_reply_count"].clone(),
            ),
            ("shares", p["text_post_app_info"]["repost_count"].clone()),
        ]),
        ..Record::default()
    })
}

/// Posts in the order of the page, each once. What follows in a thread is part of it.
fn posts(data: &[Value]) -> Vec<Vec<Record>> {
    let threads = data.iter().flat_map(|d| find(d, "thread_items"));
    let mut out: Vec<Vec<Record>> = Vec::new();
    for thread in threads {
        let items = thread.as_array().into_iter().flatten();
        let items: Vec<_> = items.filter_map(|i| post(&i["post"])).collect();
        let known = |r: &Record| out.iter().flatten().any(|o| o.url == r.url);
        if !items.is_empty() && !items.iter().any(known) {
            out.push(items);
        }
    }
    out
}

/// The post of the page. Those in threads next to it are suggestions, not replies.
fn one(data: &[Value], code: &str) -> Option<Record> {
    let media = data.iter().flat_map(|d| find(d, "media"));
    media.filter(|m| m["code"] == code).find_map(post)
}

/// What the page shows of the replies, about 20. It holds them apart from the post.
fn replies(data: &[Value], asked: &Record) -> Vec<Record> {
    let shown = data.iter().flat_map(|d| find(d, "direct_replies"));
    let edges = shown.flat_map(|r| r["edges"].as_array().into_iter().flatten());
    let first = edges.filter_map(|e| post(&e["node"]["posts"]["edges"][0]["node"]));
    first
        .map(|mut reply| {
            let fields = &mut reply.fields;
            fields.insert("parent_url".into(), asked.url.clone().into());
            fields.insert("kind".into(), "reply".into());
            if let Some(count) = fields.remove("comments") {
                fields.insert("replies".into(), count);
            }
            reply
        })
        .collect()
}

/// Number and variables of the query behind the list of posts.
fn query(html: &str) -> Option<(String, Value)> {
    html.split("\"queryID\":\"").skip(1).find_map(|part| {
        let (id, rest) = part.split_once("\",\"variables\":")?;
        let mut values = Deserializer::from_str(rest).into_iter::<Value>();
        let variables = values.next()?.ok()?;
        let after = rest.get(values.byte_offset()..)?;
        let name = after.strip_prefix(",\"queryName\":\"")?;
        let ours = name.starts_with("BarcelonaProfileThreadsTab");
        ours.then(|| (id.to_owned(), variables))
    })
}

/// Where the list goes on. Quoted posts have pages of their own.
fn next(data: &Value) -> Option<Value> {
    let info = &first(data, "mediaData")["page_info"];
    (info["has_next_page"] == true && info["end_cursor"].is_string())
        .then(|| info["end_cursor"].clone())
}

/// The newest posts, four to a page.
async fn latest(
    http: &dyn Fetcher,
    html: &str,
    data: &[Value],
    wanted: usize,
) -> (Vec<Record>, bool) {
    let started = Instant::now();
    let mut found: Vec<Record> = posts(data).into_iter().flatten().collect();
    let mut after = data.iter().find_map(next);
    let query = query(html);
    let mut cut = false;
    while found.len() < wanted.saturating_add(PINS)
        && let Some(cursor) = after.take()
    {
        let Some((id, mut variables)) = query.clone() else {
            cut = true;
            break;
        };
        variables["after"] = cursor;
        let site = "https://www.threads.com/api/graphql";
        match graphql(http, site, BrowserProfile::default(), &id, variables).await {
            Ok(page) if started.elapsed() < PATIENCE => {
                let known = found.len();
                for new in posts(std::slice::from_ref(&page)).into_iter().flatten() {
                    if found.iter().all(|old| old.url != new.url) {
                        found.push(new);
                    }
                }
                after = next(&page);
                if found.len() == known && after.take().is_some() {
                    cut = true;
                }
            }
            _ => cut = true,
        }
    }
    let all = after.is_none() && !cut;
    (newest_first(found, all), cut)
}

fn profile(data: &[Value], name: &str) -> Option<Record> {
    let users = data.iter().flat_map(|d| find(d, "user"));
    let user = users.into_iter().find(|u| {
        u["biography"].is_string() && str_at(u, "/username").eq_ignore_ascii_case(name)
    })?;
    let links = user["bio_links"].as_array().into_iter().flatten();
    Some(Record {
        title: match str_at(user, "/full_name") {
            "" => name.to_owned(),
            full => full.to_owned(),
        },
        url: format!("https://www.threads.com/@{name}"),
        text: str_at(user, "/biography").to_owned(),
        fields: fields([
            ("handle", name.into()),
            ("kind", "account".into()),
            ("verified", user["is_verified"].clone()),
            ("followers", user["follower_count"].clone()),
            ("website", links.map(|l| str_at(l, "/url")).next().into()),
        ]),
        ..Record::default()
    })
}

#[async_trait]
impl Source for Threads {
    fn name(&self) -> &'static str {
        "threads"
    }
    fn topics(&self) -> &'static [SearchTopic] {
        &[SearchTopic::Post]
    }
    async fn find(&self, req: &SearchRequest, http: &dyn Fetcher) -> SondeResult<Vec<Record>> {
        let query = [("q", req.query.as_str()), ("serp_type", "default")];
        let html = open(http, link("https://www.threads.com/search", &query)?).await?;
        let found = posts(&json_after(&html, "data-sjs>"));
        Ok(found.into_iter().flatten().collect())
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
        let (name, code) = target(url).ok_or_else(|| SondeError::invalid("not a profile"))?;
        let html = open(http, url.clone()).await?;
        let data = json_after(&html, "data-sjs>");
        if let Some(code) = code {
            let mut asked = one(&data, code).ok_or_else(|| SondeError::not_found("post", code))?;
            let replies = replies(&data, &asked);
            let count = asked.fields.get("comments").and_then(Value::as_u64);
            asked.cut = limit != Some(0) && count > Some(replies.len() as u64);
            return Ok([asked].into_iter().chain(replies).collect());
        }
        let mut about =
            profile(&data, name).ok_or_else(|| SondeError::not_found("profile", name))?;
        let (posts, cut) = latest(http, &html, &data, limit.unwrap_or(0)).await;
        about.cut = cut;
        Ok([about].into_iter().chain(posts).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use sonde_proto::mock::MockRuntime;
    use sonde_proto::{
        ChallengeVerdict, ErrorCode, FetchRequest, FetchResponse, HeaderList, SondeRuntime,
    };

    const PAGE: &str = include_str!("../fixtures/threads.html");

    /// Sends every visitor to the login.
    struct Login;

    #[async_trait]
    impl Fetcher for Login {
        async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
            let mut got = MockRuntime::default().fetcher().fetch(req).await?;
            got.final_url = got.final_url.join("/login/?next=x").unwrap();
            Ok(got)
        }
        fn classify(&self, _: u16, _: &HeaderList, _: &[u8]) -> ChallengeVerdict {
            ChallengeVerdict::default()
        }
    }

    #[tokio::test]
    async fn a_login_is_not_an_empty_search() {
        let got = Threads.find(&SearchRequest::new("tea"), &Login).await;
        assert_eq!(got.unwrap_err().code, ErrorCode::LoginRequired);
    }

    #[tokio::test]
    async fn a_login_is_not_a_missing_profile() {
        let url = Url::parse("https://www.threads.com/@example").unwrap();
        let got = Threads.read(&url, None, &Login).await;
        assert_eq!(got.unwrap_err().code, ErrorCode::LoginRequired);
    }

    #[tokio::test]
    async fn a_login_is_not_a_missing_post() {
        let url = Url::parse("https://www.threads.com/@example/post/abc").unwrap();
        let got = Threads.read(&url, None, &Login).await;
        assert_eq!(got.unwrap_err().code, ErrorCode::LoginRequired);
    }

    #[test]
    fn a_post_and_not_what_is_suggested() {
        let post = |code: &str| json!({"code": code, "user": {"username": "ada"}, "caption": {"text": code}, "like_count": 3});
        let page = json!({"data": {
            "relatedPosts": {"threads": [{"thread_items": [{"post": post("other")}]}]},
            "media": post("asked"),
        }});
        let got = one(std::slice::from_ref(&page), "asked").unwrap();
        assert_eq!(got.url, "https://www.threads.com/@ada/post/asked");
        assert_eq!(got.fields["likes"], 3);
        assert!(one(&[page], "other").is_none());
    }

    #[test]
    fn replies_and_the_query_for_more_posts() {
        let reply = json!({"code": "r", "user": {"username": "bob"}, "caption": {"text": "Yes"},
            "text_post_app_info": {"direct_reply_count": 2}});
        let page = json!({"media": {"code": "asked", "user": {"username": "ada"},
            "text_post_app_info": {"direct_replies": {"edges": [
                {"node": {"posts": {"edges": [{"node": reply}]}}}]}}}});
        let data = std::slice::from_ref(&page);
        let asked = one(data, "asked").unwrap();
        let got = replies(data, &asked);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].fields["parent_url"], asked.url);
        assert_eq!(got[0].fields["replies"], 2);

        let html = r#"[{"queryID":"1","variables":{"a":1},"queryName":"Other"},
            {"queryID":"2","variables":{"first":4},"queryName":"BarcelonaProfileThreadsTabQuery"}]"#;
        assert_eq!(query(html), Some(("2".into(), json!({"first": 4}))));
        assert_eq!(query("\"queryID\":\""), None);

        let list = json!({"quoted": {"page_info": {"has_previous_page": false}},
            "mediaData": {"page_info": {"has_next_page": true, "end_cursor": "c"}}});
        assert_eq!(next(&list), Some("c".into()));
    }

    #[test]
    fn a_profile_and_its_posts() {
        let data = json_after(PAGE, "data-sjs>");
        let about = profile(&data, "example").unwrap();
        assert_eq!(about.fields["followers"], 12_818_942);
        let posts: Vec<_> = posts(&data).into_iter().flatten().collect();
        assert_eq!(posts.len(), 2);
        assert_eq!(
            posts[0].url,
            "https://www.threads.com/@example/post/DhYF8iAnqX4"
        );
        assert_eq!(posts[0].fields["likes"], 7586);
        assert_eq!(
            posts[0].published_date.as_deref(),
            Some("2026-12-25T15:24:26Z")
        );
    }
}
