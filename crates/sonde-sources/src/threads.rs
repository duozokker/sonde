//! Threads profiles, posts and search, from the data embedded in the page.

use crate::embedded::{find, headline, host, json_after, page, path, unix};
use crate::web::{fields, text as str_at, with_query as link};
use serde_json::Value;
use sonde_proto::{
    Fetcher, Record, SearchRequest, SearchTopic, SondeError, SondeResult, Source, Url, async_trait,
};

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
        let html = page(http, link("https://www.threads.com/search", &query)?).await?;
        let found = posts(&json_after(&html, "data-sjs>"));
        Ok(found.into_iter().flatten().collect())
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
        let (name, code) = target(url).ok_or_else(|| SondeError::invalid("not a profile"))?;
        let data = json_after(&page(http, url.clone()).await?, "data-sjs>");
        if let Some(code) = code {
            let asked = one(&data, code).ok_or_else(|| SondeError::not_found("post", code))?;
            return Ok(vec![asked]);
        }
        let about = profile(&data, name).ok_or_else(|| SondeError::not_found("profile", name))?;
        Ok(std::iter::once(about)
            .chain(posts(&data).into_iter().flatten())
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const PAGE: &str = include_str!("../fixtures/threads.html");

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
