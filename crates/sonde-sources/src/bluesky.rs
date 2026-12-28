//! Bluesky profiles, posts with replies, and post search, from its public API.

use crate::embedded::{headline, host, path, reposted};
use crate::web::{api as json, fields, since, text as str_at, with_query as link};
use serde_json::Value;
use sonde_proto::{
    Fetcher, Record, SearchRequest, SearchTopic, SondeError, SondeResult, Source, Url, async_trait,
};

pub(crate) struct Bluesky;

const API: &str = "https://public.api.bsky.app/xrpc/";
/// The other host refuses searches.
const SEARCH: &str = "https://api.bsky.app/xrpc/app.bsky.feed.searchPosts";

/// Some people ask that only logged-in readers see their posts. Bluesky's own site obeys,
/// the API leaves it to its users.
fn hidden(author: &Value) -> bool {
    let labels = author["labels"].as_array().into_iter().flatten();
    labels
        .into_iter()
        .any(|l| l["val"] == "!no-unauthenticated")
}

fn post(post: &Value) -> Option<Record> {
    let author = &post["author"];
    let text = str_at(post, "/record/text");
    let id = str_at(post, "/uri").rsplit('/').next()?;
    let handle = str_at(author, "/handle");
    if hidden(author) || handle.is_empty() {
        return None;
    }
    // A post may be nothing but a link with a preview.
    let shared = str_at(post, "/embed/external/uri");
    let shared = match shared {
        "" => String::new(),
        uri => format!("\n\n[{}]({uri})", str_at(post, "/embed/external/title")),
    };
    Some(Record {
        topic: SearchTopic::Post,
        title: format!("{handle}: {}", headline(text)),
        url: format!("https://bsky.app/profile/{handle}/post/{id}"),
        text: format!("{text}{shared}"),
        published_date: post
            .pointer("/record/createdAt")?
            .as_str()
            .map(str::to_owned),
        fields: fields([
            ("author", handle.into()),
            (
                "author_url",
                format!("https://bsky.app/profile/{handle}").into(),
            ),
            ("likes", post["likeCount"].clone()),
            ("comments", post["replyCount"].clone()),
            ("shares", post["repostCount"].clone()),
        ]),
        ..Record::default()
    })
}

fn profile(p: &Value) -> SondeResult<Record> {
    if hidden(p) {
        return Err(SondeError::new(
            sonde_proto::ErrorCode::LoginRequired,
            "this person shows the profile only to logged-in readers",
        ));
    }
    let handle = str_at(p, "/handle");
    let name = str_at(p, "/displayName");
    Ok(Record {
        title: if name.is_empty() { handle } else { name }.to_owned(),
        url: format!("https://bsky.app/profile/{handle}"),
        text: str_at(p, "/description").to_owned(),
        fields: fields([
            ("handle", handle.into()),
            ("followers", p["followersCount"].clone()),
            ("posts", p["postsCount"].clone()),
        ]),
        ..Record::default()
    })
}

fn listed(item: &Value) -> Option<Record> {
    let found = post(&item["post"])?;
    let by = str_at(item, "/reason/by/handle");
    if by.is_empty() {
        // Without a reason, or pinned.
        return Some(found);
    }
    let home = format!("https://bsky.app/profile/{by}");
    Some(reposted(found, by, &home, &item["reason"]["indexedAt"]))
}

/// What an account posted and reposted, newest first, and whether a page of it is missing.
async fn feed(who: &str, wanted: usize, http: &dyn Fetcher) -> SondeResult<(Vec<Record>, bool)> {
    let mut out = Vec::new();
    let mut cursor = String::new();
    loop {
        let count = (wanted - out.len()).clamp(1, 100).to_string();
        let mut query = vec![
            ("actor", who),
            ("limit", &count),
            ("filter", "posts_no_replies"),
        ];
        query.extend((!cursor.is_empty()).then_some(("cursor", cursor.as_str())));
        let url = link(&format!("{API}app.bsky.feed.getAuthorFeed"), &query)?;
        let page = match json(http, url).await {
            Ok(page) => page,
            Err(e) if out.is_empty() => return Err(e),
            Err(_) => return Ok((out, true)),
        };
        let posts = page["feed"].as_array().into_iter().flatten();
        out.extend(posts.filter_map(listed));
        str_at(&page, "/cursor").clone_into(&mut cursor);
        if cursor.is_empty() || out.len() >= wanted {
            return Ok((out, false));
        }
    }
}

fn thread(answer: &Value) -> Vec<Record> {
    let replies = answer.pointer("/thread/replies").and_then(Value::as_array);
    let all = answer
        .pointer("/thread/post")
        .into_iter()
        .chain(replies.into_iter().flatten().map(|r| &r["post"]));
    let mut all = all.map(post);
    // Replies without the post they answer would pass for it.
    let Some(Some(asked)) = all.next() else {
        return Vec::new();
    };
    std::iter::once(asked).chain(all.flatten()).collect()
}

#[async_trait]
impl Source for Bluesky {
    fn name(&self) -> &'static str {
        "bluesky"
    }
    fn topics(&self) -> &'static [SearchTopic] {
        &[SearchTopic::Post]
    }
    async fn find(&self, req: &SearchRequest, http: &dyn Fetcher) -> SondeResult<Vec<Record>> {
        // Some are left out below.
        let limit = (req.max_results + 10).min(100).to_string();
        let mut query = vec![
            ("q", req.query.as_str()),
            ("sort", "top"),
            ("limit", &limit),
        ];
        let since = req.time_range.and_then(since);
        let since = since.map(|day| format!("{day}T00:00:00Z"));
        query.extend(since.as_deref().map(|time| ("since", time)));
        let found = json(http, link(SEARCH, &query)?).await?;
        let posts = found["posts"].as_array().into_iter().flatten();
        Ok(posts.filter_map(post).take(req.max_results).collect())
    }
    fn reads(&self, url: &Url) -> bool {
        host(url) == "bsky.app"
            && matches!(path(url)[..], ["profile", _] | ["profile", _, "post", _])
    }
    async fn read(
        &self,
        url: &Url,
        limit: Option<usize>,
        http: &dyn Fetcher,
    ) -> SondeResult<Vec<Record>> {
        let call = |method: &str, query: &[(&str, &str)]| link(&format!("{API}{method}"), query);
        match path(url)[..] {
            ["profile", who, "post", id] => {
                let uri = format!("at://{who}/app.bsky.feed.post/{id}");
                let query = [("uri", uri.as_str()), ("depth", "1"), ("parentHeight", "0")];
                Ok(thread(
                    &json(http, call("app.bsky.feed.getPostThread", &query)?).await?,
                ))
            }
            ["profile", who] => {
                let about = call("app.bsky.actor.getProfile", &[("actor", who)])?;
                let feed = feed(who, limit.unwrap_or(20), http);
                let (about, (posts, cut)) = futures_util::try_join!(json(http, about), feed)?;
                let about = Record {
                    cut,
                    ..profile(&about)?
                };
                Ok(std::iter::once(about).chain(posts).collect())
            }
            _ => Err(SondeError::invalid("not a profile or post")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample(handle: &str, label: &str) -> Value {
        json!({
            "uri": "at://did:plc:x/app.bsky.feed.post/3abc",
            "author": { "handle": handle, "labels": [{ "val": label }] },
            "record": { "text": "Hello\nworld", "createdAt": "2026-12-01T10:00:00Z" },
            "likeCount": 3, "replyCount": 1, "repostCount": 0
        })
    }

    #[test]
    fn a_repost_belongs_to_who_passed_it_on() {
        let item = json!({ "post": sample("ada.example", ""),
            "reason": { "by": { "handle": "bob.example" }, "indexedAt": "2026-12-05T10:00:00Z" } });
        let got = listed(&item).unwrap();
        assert_eq!(got.title, "bob.example: Hello");
        assert_eq!(got.published_date.as_deref(), Some("2026-12-05T10:00:00Z"));
        assert_eq!(got.fields["original_author"], "ada.example");
        assert_eq!(
            got.fields["author_url"],
            "https://bsky.app/profile/bob.example"
        );
        let pinned = json!({ "post": sample("ada.example", ""), "reason": { "$type": "pin" } });
        assert!(!listed(&pinned).unwrap().fields.contains_key("kind"));
    }

    #[test]
    fn a_thread_keeps_the_wish_for_privacy() {
        let reply = |p| json!({ "post": p });
        let open = sample("ada.example", "");
        let private = sample("bob.example", "!no-unauthenticated");
        let answer = json!({ "thread": { "post": open, "replies": [reply(private.clone()), reply(open.clone())] } });
        let got = thread(&answer);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].title, "ada.example: Hello");
        assert_eq!(got[0].url, "https://bsky.app/profile/ada.example/post/3abc");
        assert_eq!(got[0].fields["likes"], 3);
        let hidden = json!({ "thread": { "post": private, "replies": [reply(open)] } });
        assert!(thread(&hidden).is_empty());
    }
}
