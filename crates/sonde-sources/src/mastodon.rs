//! Mastodon profiles, posts with replies, and posts with a hashtag, from the public API
//! that every server has.

use crate::embedded::{headline, path, prose, reposted};
use crate::web::{api as json, fields, markdown, text as str_at, with_query as link};
use serde_json::Value;
use sonde_proto::{
    Fetcher, Record, SearchRequest, SearchTopic, SondeError, SondeResult, Source, Url, async_trait,
};

pub(crate) struct Mastodon;

const PER_PAGE: usize = 40;

/// Other sites with addresses such as `/@name`.
const OTHERS: [&str; 7] = [
    "medium.com",
    "threads.com",
    "threads.net",
    "tiktok.com",
    "youtube.com",
    "substack.com",
    "t.me",
];

enum Target<'a> {
    Profile(&'a str),
    Post(&'a str),
}

fn target(url: &Url) -> Option<Target<'_>> {
    let host = crate::embedded::host(url);
    let below = |o: &str| {
        host.strip_suffix(o)
            .is_some_and(|h| h.is_empty() || h.ends_with('.'))
    };
    if OTHERS.into_iter().any(below) {
        return None;
    }
    match path(url)[..] {
        [name] => name.strip_prefix('@').map(Target::Profile),
        [name, id] if name.starts_with('@') && id.bytes().all(|b| b.is_ascii_digit()) => {
            Some(Target::Post(id))
        }
        _ => None,
    }
}

fn post(p: &Value) -> Option<Record> {
    let author = str_at(p, "/account/acct");
    let mut body = prose(str_at(p, "/content"));
    let link = str_at(p, "/card/url");
    if !link.is_empty() {
        body += &format!("\n\n[{}]({link})", str_at(p, "/card/title"));
    }
    if author.is_empty() || !matches!(str_at(p, "/visibility"), "public" | "unlisted") {
        return None;
    }
    Some(Record {
        topic: SearchTopic::Post,
        title: format!("{author}: {}", headline(&body)),
        url: str_at(p, "/url").to_owned(),
        text: body,
        published_date: p["created_at"].as_str().map(str::to_owned),
        fields: fields([
            ("author", author.into()),
            ("author_url", p["account"]["url"].clone()),
            ("likes", p["favourites_count"].clone()),
            ("comments", p["replies_count"].clone()),
            ("shares", p["reblogs_count"].clone()),
        ]),
        ..Record::default()
    })
}

fn profile(a: &Value) -> Record {
    let named = a["fields"].as_array().into_iter().flatten();
    let named = named.map(|f| {
        format!(
            "\n- {}: {}",
            str_at(f, "/name"),
            markdown(str_at(f, "/value"))
        )
    });
    Record {
        title: str_at(a, "/display_name").to_owned(),
        url: str_at(a, "/url").to_owned(),
        text: format!(
            "{}\n{}",
            prose(str_at(a, "/note")),
            named.collect::<String>()
        ),
        fields: fields([
            ("handle", a["acct"].clone()),
            ("followers", a["followers_count"].clone()),
            ("posts", a["statuses_count"].clone()),
        ]),
        ..Record::default()
    }
}

fn posts(list: &Value) -> impl Iterator<Item = Record> + '_ {
    let list = list.as_array().into_iter().flatten();
    list.filter_map(|p| {
        // A boost holds the post of somebody else.
        if !p["reblog"].is_object() {
            return post(p);
        }
        let by = &p["account"];
        let (name, home) = (str_at(by, "/acct"), str_at(by, "/url"));
        Some(reposted(post(&p["reblog"])?, name, home, &p["created_at"]))
    })
}

/// What an account posted and boosted, newest first, and whether a page of it is missing.
async fn feed(url: &Url, wanted: usize, http: &dyn Fetcher) -> SondeResult<(Vec<Record>, bool)> {
    let mut out = Vec::new();
    let mut before = String::new();
    loop {
        let count = (wanted - out.len()).clamp(1, PER_PAGE).to_string();
        let mut query = vec![("limit", count.as_str()), ("exclude_replies", "true")];
        query.extend((!before.is_empty()).then_some(("max_id", before.as_str())));
        let page = match json(http, link(url.as_str(), &query)?).await {
            Ok(page) => page,
            Err(e) if out.is_empty() => return Err(e),
            Err(_) => return Ok((out, true)),
        };
        out.extend(posts(&page));
        let last = page.as_array().and_then(|p| p.last());
        let Some(last) = last.filter(|_| out.len() < wanted) else {
            return Ok((out, false));
        };
        str_at(last, "/id").clone_into(&mut before);
    }
}

#[async_trait]
impl Source for Mastodon {
    fn name(&self) -> &'static str {
        "mastodon"
    }
    fn topics(&self) -> &'static [SearchTopic] {
        &[SearchTopic::Post]
    }
    /// Without an account there is no full text search, only hashtags.
    async fn find(&self, req: &SearchRequest, http: &dyn Fetcher) -> SondeResult<Vec<Record>> {
        let tag: String = req.query.chars().filter(|c| c.is_alphanumeric()).collect();
        let url = format!("https://mastodon.social/api/v1/timelines/tag/{tag}");
        let limit = req.max_results.clamp(1, 40).to_string();
        Ok(posts(&json(http, link(&url, &[("limit", &limit)])?).await?).collect())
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
        let api = |rest: &str| url.join("/api/v1/").and_then(|u| u.join(rest));
        match target(url) {
            Some(Target::Post(id)) => {
                let (asked, around) = futures_util::try_join!(
                    json(http, api(&format!("statuses/{id}"))?),
                    json(http, api(&format!("statuses/{id}/context"))?)
                )?;
                let asked = post(&asked).ok_or_else(|| SondeError::not_found("post", id))?;
                Ok(std::iter::once(asked)
                    .chain(posts(&around["descendants"]))
                    .collect())
            }
            Some(Target::Profile(name)) => {
                let account = json(
                    http,
                    link(api("accounts/lookup")?.as_str(), &[("acct", name)])?,
                );
                let account = account.await?;
                let id = str_at(&account, "/id");
                let recent = api(&format!("accounts/{id}/statuses"))?;
                let (posts, cut) = feed(&recent, limit.unwrap_or(20), http).await?;
                let about = Record {
                    cut,
                    ..profile(&account)
                };
                Ok(std::iter::once(about).chain(posts).collect())
            }
            None => Err(SondeError::invalid("not a profile or post")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn boosts_name_the_original_and_private_posts_stay_out() {
        let one = |who: &str, visibility: &str| {
            json!({
                "account": { "acct": who, "url": format!("https://social.example/@{who}") },
                "url": format!("https://social.example/@{who}/1"), "visibility": visibility,
                "content": "<p>Hello <a href=\"x\">#<span>world</span></a></p>", "favourites_count": 2
            })
        };
        let mut boost = one("ada", "public");
        boost["reblog"] = one("bob@other.example", "public");
        boost["created_at"] = "2026-12-05T10:00:00.000Z".into();
        let list = json!([boost, one("eve", "private")]);
        let got: Vec<_> = posts(&list).collect();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].title, "ada: Hello #world");
        assert_eq!(got[0].fields["original_author"], "bob@other.example");
        assert!(got[0].published_date.is_some());
        assert_eq!(got[0].fields["likes"], 2);
    }

    #[test]
    fn only_mastodon_addresses_are_read() {
        let reads = |u: &str| Mastodon.reads(&Url::parse(u).unwrap());
        assert!(reads("https://social.example/@ada"));
        assert!(reads("https://social.example/@ada/113"));
        assert!(!reads("https://medium.com/@ada"));
        assert!(!reads("https://ada.medium.com/@ada"));
        assert!(!reads("https://social.example/about"));
    }
}
