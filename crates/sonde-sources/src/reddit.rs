//! Reddit posts with comments, and the newest posts of a community, from open archives.
//!
//! Reddit itself shows servers and scripts a captcha, through any address. What it still says
//! is the title and author of a post, through its endpoint for embedding. That is asked every
//! time: a post that Reddit no longer has is not shown from an archive either. Arctic Shift
//! has the rest. While it is down, the Internet Archive often has a copy of a community's front
//! page. Lists of what one person wrote are left out: Reddit lets people hide theirs.

use crate::embedded::{host, number, path, unix, upstream};
use crate::web::{api as json, between, fields, text as str_at, with_query as link};
use scraper::{Html, Selector};
use serde_json::{Value, json};
use sonde_proto::{
    BrowserProfile, DateTime, ErrorCode, FetchRequest, Fetcher, Record, SearchTopic, SondeError,
    SondeResult, Source, Url, Utc, async_trait,
};

pub(crate) struct Reddit;

const DAY: i64 = 86_400;
/// Answers with Reddit's own field names, in `data`. Looks at every post again after a day and
/// a half, so its counts are from then.
const ARCTIC: &str = "https://arctic-shift.photon-reddit.com/api/";
/// The latest copy, as it was. Allows about 15 requests a minute, which is three communities.
const COPY: &str = "https://web.archive.org/web/2id_/https://";

enum Page<'a> {
    Post(&'a str),
    Community(&'a str),
}

fn target(url: &Url) -> Option<Page<'_>> {
    let id = |id: &'_ str| id.len() <= 10 && id.bytes().all(|b| b.is_ascii_alphanumeric());
    match (host(url), &path(url)[..]) {
        ("redd.it", [post]) if id(post) => Some(Page::Post(post)),
        ("reddit.com" | "old.reddit.com" | "new.reddit.com", segments) => match segments {
            ["r" | "user", _, "comments", post, ..] | ["comments", post, ..] if id(post) => {
                Some(Page::Post(post))
            }
            // Other orders than the newest first are not in an archive.
            ["r", name] | ["r", name, "new"] => Some(Page::Community(name)),
            _ => None,
        },
        _ => None,
    }
}

async fn arctic(http: &dyn Fetcher, what: &str, query: &[(&str, &str)]) -> SondeResult<Vec<Value>> {
    match json(http, link(&format!("{ARCTIC}{what}"), query)?).await?["data"].take() {
        Value::Array(list) => Ok(list),
        _ => Err(upstream("the archive has technical difficulties")),
    }
}

/// Oldest first, page by page until `wanted` of them answer the post itself.
async fn said(id: &str, wanted: usize, http: &dyn Fetcher) -> Vec<Value> {
    let mut all: Vec<Value> = Vec::new();
    for _ in 0..10 {
        let after = all.last().and_then(|c| seconds(&c["created_utc"]));
        let after = after.unwrap_or(0).to_string();
        let query = [
            ("link_id", id),
            ("limit", "100"),
            ("sort", "asc"),
            ("after", &after),
        ];
        let query = &query[..if all.is_empty() { 3 } else { 4 }];
        let Ok(page) = arctic(http, "comments/search", query).await else {
            break;
        };
        let full = page.len() >= 100;
        // The second of the last one is asked again.
        let known = |c: &Value| all.iter().any(|k| k["id"] == c["id"]);
        let new: Vec<_> = page.into_iter().filter(|c| !known(c)).collect();
        let done = new.is_empty() || !full;
        all.extend(new);
        if done || all.iter().filter(|c| answers(c, "t3_")).count() >= wanted {
            break;
        }
    }
    all
}

fn answers(comment: &Value, kind: &str) -> bool {
    str_at(comment, "/parent_id").starts_with(kind)
}

fn seconds(time: &Value) -> Option<i64> {
    time.as_i64().or_else(|| Some(time.as_f64()? as i64))
}

fn iso(time: &Value) -> Option<String> {
    unix(&seconds(time)?.into())
}

/// When the archive last looked. Votes counted within a day of the post say nothing.
fn counted(thing: &Value) -> Option<&Value> {
    let time = thing.pointer("/_meta/retrieved_2nd_on");
    let time = time.unwrap_or(&thing["retrieved_on"]);
    let late = seconds(time)? - seconds(&thing["created_utc"])? >= DAY;
    (late || thing["copied"] == true).then_some(time)
}

/// Text that its author or a moderator took away is gone, also when a trace is left.
fn text(thing: &Value, field: &str) -> Option<String> {
    let text = thing[field].as_str()?;
    let gone = matches!(text, "[removed]" | "[deleted]") || thing["author"] == "[deleted]";
    let plain = || {
        text.replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&")
    };
    (!gone).then(plain)
}

fn by(author: &str) -> [(&'static str, Value); 3] {
    let known = !matches!(author, "" | "[deleted]");
    let name = if known { author } else { "" };
    let url = known.then(|| format!("https://www.reddit.com/user/{author}/"));
    [
        ("author", name.into()),
        ("handle", name.into()),
        ("author_url", url.into()),
    ]
}

fn media(post: &Value) -> Vec<Value> {
    let link = str_at(post, "/url");
    let video = str_at(post, "/media/reddit_video/fallback_url");
    let kind = match str_at(post, "/post_hint") {
        _ if !video.is_empty() => return vec![json!({ "type": "video", "url": video })],
        _ if link.is_empty() || post["is_self"] == true => return Vec::new(),
        "image" => "image",
        _ if link.starts_with("https://i.redd.it/") => "image",
        _ => "link",
    };
    vec![json!({ "type": kind, "url": link })]
}

fn archive(thing: &Value) -> &'static str {
    if thing["copied"] == true {
        "Internet Archive"
    } else {
        "Arctic Shift"
    }
}

fn post(post: &Value) -> Option<Record> {
    let id = str_at(post, "/id");
    let community = str_at(post, "/subreddit");
    let title = str_at(post, "/title").replace("&amp;", "&");
    if id.is_empty() || title.is_empty() {
        return None;
    }
    let time = counted(post);
    let count = |name: &str| time.map(|_| post[name].clone()).unwrap_or_default();
    let mut known = fields([
        ("kind", "thread".into()),
        ("community", community.into()),
        ("likes", count("score")),
        ("comments", count("num_comments")),
        ("media", media(post).into()),
        ("archive", archive(post).into()),
        ("counted_at", time.and_then(iso).into()),
    ]);
    known.extend(fields(by(str_at(post, "/author"))));
    Some(Record {
        topic: SearchTopic::Post,
        title,
        url: format!("https://www.reddit.com/r/{community}/comments/{id}/"),
        text: text(post, "selftext").unwrap_or_default(),
        published_date: iso(&post["created_utc"]),
        fields: known,
        ..Record::default()
    })
}

/// Those that answer the post itself, best first.
fn comments(all: &[Value], post: &str) -> Vec<Record> {
    let record = |c: &Value| {
        let text = text(c, "body")?;
        let id = str_at(c, "/id");
        let name = format!("t1_{id}");
        let replies = all.iter().filter(|r| r["parent_id"] == *name).count();
        let likes = counted(c).map(|_| c["score"].clone()).unwrap_or_default();
        let mut known = fields([
            ("parent_url", post.into()),
            ("likes", likes),
            ("replies", replies.into()),
        ]);
        let author = str_at(c, "/author");
        known.extend(fields(by(author)));
        Some(Record {
            topic: SearchTopic::Post,
            title: format!("Comment by {author}"),
            url: format!("{post}comment/{id}/"),
            text,
            published_date: iso(&c["created_utc"]),
            fields: known,
            ..Record::default()
        })
    };
    let direct = all.iter().filter(|c| answers(c, "t3_"));
    let mut found: Vec<_> = direct.filter_map(record).collect();
    found.sort_by_key(|r| std::cmp::Reverse(r.fields.get("likes").and_then(Value::as_i64)));
    found
}

/// Title, author and community as Reddit has them now, the rest from the archive.
fn joined(live: &Value, archived: Option<Record>, id: &str) -> Option<Record> {
    let title = str_at(live, "/title");
    let author = str_at(live, "/author_name");
    if title.is_empty() {
        return archived;
    }
    let community = between(str_at(live, "/html"), "reddit.com/r/", "/").unwrap_or_default();
    let mut record = archived.unwrap_or_else(|| Record {
        topic: SearchTopic::Post,
        url: format!("https://www.reddit.com/comments/{id}/"),
        text: "Only the title and author: Reddit shows the rest to nobody but people, and no \
               open archive that answers has this post."
            .into(),
        fields: fields([("kind", "thread".into()), ("community", community.into())]),
        ..Record::default()
    });
    record.title = title.to_owned();
    if matches!(author, "" | "[deleted]") {
        // Perhaps the author took the text back too.
        record.text.clear();
        for field in ["author", "author_url", "handle"] {
            record.fields.remove(field);
        }
    } else {
        record.fields.extend(fields(by(author)));
    }
    Some(record)
}

async fn thread(id: &str, limit: Option<usize>, http: &dyn Fetcher) -> SondeResult<Vec<Record>> {
    // It wants a community and takes any.
    let url = format!("https://www.reddit.com/r/all/comments/{id}/");
    let live = json(
        http,
        link("https://www.reddit.com/oembed", &[("url", &url)])?,
    );
    let archived = async {
        let wanted = limit.unwrap_or(1);
        let said = async {
            Ok(match wanted {
                0 => Vec::new(),
                _ => said(id, wanted, http).await,
            })
        };
        // Without the post nobody has to wait for its comments.
        let ids = [("ids", id)];
        let found = arctic(http, "posts/ids", &ids);
        let (found, said) = tokio::try_join!(found, said).ok()?;
        Some((post(found.iter().find(|p| p["id"] == id)?)?, said))
    };
    let (live, archived) = tokio::join!(live, archived);
    if let Err(gone) = &live
        && gone.code == ErrorCode::NotFound
    {
        return Err(gone.clone());
    }
    let (record, said) = archived.unzip();
    let said = said.unwrap_or_default();
    let mut asked = match live {
        Ok(live) => joined(&live, record, id),
        Err(_) => record,
    }
    .ok_or_else(|| upstream("neither Reddit nor an archive answers"))?;
    let known = asked.fields.get("comments").and_then(Value::as_u64);
    asked.cut = known.is_some_and(|n| n > said.len() as u64);
    let comments = comments(&said, &asked.url);
    Ok(std::iter::once(asked).chain(comments).collect())
}

fn about(community: &Value, name: &str) -> Record {
    let title = str_at(community, "/title");
    Record {
        title: if title.is_empty() { name } else { title }.to_owned(),
        url: format!("https://www.reddit.com/r/{name}/"),
        text: text(community, "public_description").unwrap_or_default(),
        fields: fields([
            ("kind", "community".into()),
            ("handle", name.into()),
            ("followers", community["subscribers"].clone()),
            ("joined", iso(&community["created_utc"]).into()),
            ("archive", archive(community).into()),
            ("counted_at", iso(&community["retrieved_on"]).into()),
        ]),
        ..Record::default()
    }
}

/// The community and its posts, newest first.
async fn newest(name: &str, wanted: usize, http: &dyn Fetcher) -> SondeResult<(Value, Vec<Value>)> {
    let named = [("subreddit", name)];
    let facts = arctic(http, "subreddits/search", &named);
    let posts = async {
        let mut all: Vec<Value> = Vec::new();
        while all.len() < wanted {
            let size = (wanted - all.len()).min(100).to_string();
            let before = all.last().and_then(|p| seconds(&p["created_utc"]));
            let before = before.unwrap_or(0).to_string();
            let query = [
                ("subreddit", name),
                ("limit", &size),
                ("sort", "desc"),
                ("before", &before),
            ];
            let query = &query[..if all.is_empty() { 3 } else { 4 }];
            let page = arctic(http, "posts/search", query).await?;
            if page.is_empty() {
                break;
            }
            all.extend(page);
        }
        Ok::<_, SondeError>(all)
    };
    let (facts, posts) = tokio::join!(facts, posts);
    let facts = facts.ok().and_then(|f| f.into_iter().next());
    Ok((facts.unwrap_or_default(), posts?))
}

/// The same from the copy of a front page, with the names of Arctic Shift. The old design has 25
/// posts and the number of members, the new one 3 posts.
fn copied(html: &str, seen: &Value) -> (Value, Vec<Value>) {
    let page = Html::parse_document(html);
    let first = |css: &str| page.select(&Selector::parse(css).ok()?).next();
    let words = |css: &str| Some(first(css)?.text().collect::<String>());
    let header = first("shreddit-subreddit-header");
    let header = |name: &str| Some(header?.attr(name)?.to_owned());
    let described = first("meta[name=description]").and_then(|m| m.attr("content"));
    let about = json!({
        "title": header("display-name").or_else(|| words("title")),
        "public_description": header("description").or(described.map(str::to_owned)),
        "subscribers": words(".subscribers .number").and_then(|n| number(&n)),
        "retrieved_on": seen, "copied": true,
    });
    let title = Selector::parse("a.title").ok();
    let things = Selector::parse("div.thing[data-fullname^=t3_], shreddit-post[id^=t3_]");
    let things = things.iter().flat_map(|css| page.select(css));
    let posts = things.filter_map(|thing| {
        let at = |old: &str, new: &str| thing.attr(old).or(thing.attr(new)).unwrap_or_default();
        let title = || Some(thing.select(title.as_ref()?).next()?.text().collect());
        let time = at("data-timestamp", "created-timestamp");
        let exact = || DateTime::parse_from_str(time, "%Y-%m-%dT%H:%M:%S%.f%z");
        let time = time
            .parse()
            .or_else(|_| exact().map(|t| t.timestamp_millis()));
        let link = at("data-url", "content-href");
        let own = link.starts_with('/') || link.contains("reddit.com/r/");
        (thing.attr("data-promoted") != Some("true")).then(|| {
            json!({
                "id": at("data-fullname", "id").trim_start_matches("t3_"),
                "title": thing.attr("post-title").map(str::to_owned).or_else(title),
                "author": at("data-author", "author"),
                "subreddit": at("data-subreddit", "subreddit-name"),
                "created_utc": time.ok().map(|ms| ms / 1000),
                "score": at("data-score", "score").parse::<i64>().ok(),
                "num_comments": at("data-comments-count", "comment-count").parse::<u64>().ok(),
                "url": link, "is_self": own, "retrieved_on": seen, "copied": true,
            })
        })
    });
    let posts = posts.collect();
    (about, posts)
}

async fn copy(site: &str, name: &str, http: &dyn Fetcher) -> SondeResult<(Value, Vec<Value>)> {
    let mut req = FetchRequest::new(crate::web::url(&format!("{COPY}{site}/r/{name}/"))?);
    // It lets those wait who only claim to be a browser.
    req.profile = BrowserProfile::Raw;
    req.timeout_ms = 8_000;
    let got = crate::web::good(http.fetch(req).await?)?;
    // `/web/20261203112307id_/https://…`
    let time = got.final_url.path().get(5..19).unwrap_or_default();
    let seen = DateTime::parse_from_str(&format!("{time}+0000"), "%Y%m%d%H%M%S%z")
        .map_err(|_| upstream("the copy has no date"))?;
    let seen = seen.timestamp().into();
    Ok(copied(&String::from_utf8_lossy(&got.body), &seen))
}

/// What the latest copies of both designs show, newest first.
async fn copies(name: &str, http: &dyn Fetcher) -> SondeResult<(Value, Vec<Value>)> {
    let (old, new) = tokio::join!(
        copy("old.reddit.com", name, http),
        copy("www.reddit.com", name, http)
    );
    let mut found = [old, new].into_iter().flatten().filter(|c| !c.1.is_empty());
    // That there is no copy does not say that there is no such community.
    let missing = || upstream("no archive of Reddit answers with this community");
    let (about, mut posts) = found.next().ok_or_else(missing)?;
    for newer in found.flat_map(|c| c.1) {
        posts.retain(|p| p["id"] != newer["id"]);
        posts.push(newer);
    }
    posts.sort_by_key(|p| std::cmp::Reverse(p["created_utc"].as_i64()));
    Ok((about, posts))
}

async fn community(
    name: &str,
    limit: Option<usize>,
    http: &dyn Fetcher,
) -> SondeResult<Vec<Record>> {
    let (facts, posts) = match newest(name, limit.unwrap_or(25), http).await {
        Ok(found) => found,
        Err(_) => copies(name, http).await?,
    };
    let posts: Vec<_> = posts.iter().filter_map(post).collect();
    if posts.is_empty() {
        return Err(SondeError::not_found("community", name));
    }
    let mut about = about(&facts, name);
    let last = posts.first().and_then(|p| p.published_date.as_deref());
    let last = last.and_then(|t| t.parse::<DateTime<Utc>>().ok());
    let day = last
        .map(|t| t.format("%Y-%m-%d"))
        .filter(|_| last.is_some_and(|t| (Utc::now() - t).num_seconds() > DAY));
    if facts["copied"] == true {
        about.text += "\n\nThese posts were on the front page when the Internet Archive copied it. \
                       Others were newer even then.";
    }
    if let Some(day) = day {
        about.text +=
            &format!("\n\nThe archive has no post after {day}. Reddit may have newer ones.");
    }
    about.text = about.text.trim().to_owned();
    Ok(std::iter::once(about).chain(posts).collect())
}

#[async_trait]
impl Source for Reddit {
    fn name(&self) -> &'static str {
        "reddit"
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
        match target(url).ok_or_else(|| SondeError::invalid("not a post"))? {
            Page::Post(id) => thread(id, limit, http).await,
            Page::Community(name) => community(name, limit, http).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const URL: &str = "https://www.reddit.com/r/tea/comments/1abc/";
    const POSTED: i64 = 1_798_212_600;

    fn archived(looked_after: i64) -> Value {
        json!({
            "id": "1abc", "subreddit": "tea", "title": "Green &amp; black", "author": "ada",
            "selftext": "Which one?", "created_utc": 1_798_212_600.0, "score": 12, "num_comments": 3,
            "is_self": true, "url": URL, "retrieved_on": POSTED + 60,
            "_meta": { "retrieved_2nd_on": POSTED + looked_after },
        })
    }

    fn comment(id: &str, parent: &str, author: &str, score: i64) -> Value {
        json!({ "id": id, "parent_id": parent, "author": author, "body": "Green", "score": score,
                "created_utc": POSTED, "retrieved_on": POSTED + 2 * DAY })
    }

    fn live(author: &str) -> Value {
        json!({ "title": "Green or black", "author_name": author,
                "html": "<a href=\"https://www.reddit.com/r/tea/\">tea</a>" })
    }

    #[test]
    fn pages_of_reddit() {
        let is = |url: &str| {
            target(&Url::parse(url).unwrap()).map(|page| match page {
                Page::Post(id) => format!("post {id}"),
                Page::Community(name) => format!("community {name}"),
            })
        };
        for url in [
            "https://old.reddit.com/r/tea/comments/1abc/title/",
            "https://www.reddit.com/r/tea/comments/1abc/title/k2/",
            "https://redd.it/1abc",
        ] {
            assert_eq!(is(url).as_deref(), Some("post 1abc"), "{url}");
        }
        assert_eq!(
            is("https://www.reddit.com/r/tea/new/").as_deref(),
            Some("community tea")
        );
        for url in [
            "https://www.reddit.com/user/ada/",
            "https://www.reddit.com/r/tea/top/",
            "https://www.reddit.com/",
        ] {
            assert_eq!(is(url), None, "{url}");
        }
    }

    #[test]
    fn an_archive_says_how_old_its_counts_are() {
        let got = post(&archived(2 * DAY)).unwrap();
        assert_eq!(got.title, "Green & black");
        assert_eq!(got.url, URL);
        assert_eq!(got.published_date.as_deref(), Some("2026-12-25T15:30:00Z"));
        assert_eq!(got.fields["likes"], 12);
        assert_eq!(got.fields["counted_at"], "2026-12-27T15:30:00Z");
        assert!(!got.fields.contains_key("media"));
        // One minute after the post nobody had voted yet.
        let early = post(&archived(60)).unwrap();
        assert!(!early.fields.contains_key("likes"));
    }

    #[test]
    fn a_copied_front_page_has_both_designs_and_no_ads() {
        let thing = |id: &str, ms: i64, more: &str| {
            format!(
                "<div class=\" thing link\" data-fullname=\"t3_{id}\" data-author=\"ada\" \
                 data-subreddit=\"tea\" data-timestamp=\"{ms}\" data-score=\"40\" \
                 data-comments-count=\"7\" {more}><a class=\"thumbnail\"></a>\
                 <a class=\"title may-blank\" href=\"#\">Post &amp; {id}</a></div>"
            )
        };
        let html = [
            "<html><head><title>Tea lovers</title><meta name=\"description\" content=\"All tea\" />\
             </head><body><span class=\"subscribers\"><span class=\"number\">433,805</span></span>",
            &thing("old", POSTED * 1000, "data-url=\"/r/tea/comments/old/x/\""),
            &thing(
                "new",
                (POSTED + 60) * 1000,
                "data-url=\"https://i.redd.it/a.png\"",
            ),
            &thing("ad", POSTED * 1000, "data-promoted=\"true\""),
            // The new design.
            "<shreddit-post id=\"t3_top\" post-title=\"Tea &amp; milk\" author=\"bob\" score=\"5\" \
             subreddit-name=\"tea\" created-timestamp=\"2026-12-25T15:30:00.166000+0000\" \
             comment-count=\"9\" content-href=\"https://www.reddit.com/r/tea/comments/top/x/\">\
             </shreddit-post>",
        ]
        .concat();
        let (facts, posts) = copied(&html, &(POSTED + 120).into());
        let about = about(&facts, "tea");
        assert_eq!(
            (about.title.as_str(), about.text.as_str()),
            ("Tea lovers", "All tea")
        );
        assert_eq!(about.fields["followers"], 433_805);
        assert_eq!(about.fields["archive"], "Internet Archive");
        let posts: Vec<_> = posts.iter().filter_map(post).collect();
        let titles: Vec<_> = posts.iter().map(|p| p.title.as_str()).collect();
        assert_eq!(titles, ["Post & old", "Post & new", "Tea & milk"]);
        assert_eq!(posts[1].fields["media"][0]["type"], "image");
        for own in [&posts[0], &posts[2]] {
            assert!(!own.fields.contains_key("media"));
            assert_eq!(own.published_date.as_deref(), Some("2026-12-25T15:30:00Z"));
            assert_eq!(own.fields["counted_at"], "2026-12-25T15:32:00Z");
        }
        assert_eq!(
            (&posts[0].fields["likes"], &posts[2].fields["comments"]),
            (&json!(40), &json!(9))
        );
    }

    #[test]
    fn what_reddit_says_now_counts_more() {
        let old = || post(&archived(2 * DAY));
        let got = joined(&live("ada"), old(), "1abc").unwrap();
        assert_eq!(
            (got.title.as_str(), got.text.as_str()),
            ("Green or black", "Which one?")
        );
        let gone = joined(&live("[deleted]"), old(), "1abc").unwrap();
        assert!(gone.text.is_empty() && !gone.fields.contains_key("author"));
        let alone = joined(&live("ada"), None, "1abc").unwrap();
        assert!(alone.text.contains("Only the title"));
        assert_eq!(alone.fields["community"], "tea");
        assert!(joined(&json!({}), None, "1abc").is_none());
    }

    #[test]
    fn comments_answer_the_post_and_deleted_ones_stay_deleted() {
        let mut removed = comment("k5", "t3_1abc", "eve", 99);
        removed["body"] = "[removed]".into();
        let all = [
            comment("k1", "t3_1abc", "bob", 2),
            comment("k2", "t3_1abc", "eve", 8),
            comment("k3", "t1_k1", "ada", 50),
            comment("k4", "t3_1abc", "[deleted]", 70),
            removed,
        ];
        let got = comments(&all, URL);
        let ids: Vec<_> = got.iter().map(|c| c.url.as_str()).collect();
        assert_eq!(
            ids,
            [format!("{URL}comment/k2/"), format!("{URL}comment/k1/")]
        );
        assert_eq!(got[1].fields["replies"], 1);
        assert_eq!(got[1].fields["parent_url"], URL);
    }

    proptest! {
        #[test]
        fn any_copy_is_survived(html in "\\PC{0,60}", id in "\\PC{0,8}") {
            copied(&format!("<div class=thing data-fullname=\"t3_{id}\">{html}"), &Value::Null);
        }

        #[test]
        fn any_archive_is_survived(author in "\\PC{0,8}", time in any::<f64>(), body in "\\PC{0,20}") {
            let thing = json!({ "id": author, "title": body, "author": author, "body": body,
                                "created_utc": time, "retrieved_on": time, "parent_id": "t3_1" });
            post(&thing);
            comments(&[thing], URL);
        }
    }
}
