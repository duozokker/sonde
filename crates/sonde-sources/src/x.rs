//! X profiles, their posts, and single posts with replies: what x.com shows without a login.
//!
//! Asks the queries of the web app with the anonymous guest token that X hands to every
//! visitor. Visitors get three replies to a post, and of about half the accounts only the
//! five newest posts. No list holds what an account replied to others, so the answer names
//! what is missing. Search and hashtags need an account. When X changes its queries, a post
//! still comes from the official endpoint for embedding, without counts.

use crate::embedded::{date, find, first, headline, host, path, prose, unix, upstream};
use crate::web::{api as json, between, fields, text as str_at, with_query as link};
use serde_json::{Value, json};
use sonde_proto::{
    DateTime, ErrorCode, FetchRequest, Fetcher, HttpMethod, Record, SearchTopic, Sensitive,
    SondeError, SondeResult, Source, Url, async_trait,
};
use tokio::sync::Mutex;

#[derive(Default)]
pub(crate) struct X {
    /// Good for some hours. X counts requests per token, so one is kept as long as it lasts.
    guest: Mutex<Option<String>>,
}

const API: &str = "https://api.x.com/";
/// Names the web app itself, the same for every visitor.
const APP: &str = "Bearer AAAAAAAAAAAAAAAAAAAAANRILgAAAAAAnNwIzUejRCOuH5E6I8xnZz4puTs%3D1Zv7ttfk8LF81IUq16cHjhLTvJu4FA33AGWWjCpTnA";
const USER: &str = "xmU6X_CKVnQ5lSrCbAmJsg/UserByScreenName";
/// Newest first with further pages, or a mix of popular posts, depending on the account.
const POSTS: &str = "E3opETHurmVJflFsUBVuUQ/UserTweets";
/// The five newest of any account.
const NEWEST: &str = "JPHh5YxR8-2_Y5zRE0FHrQ/UserOriginalsTimeline";
const THREAD: &str = "BD36lCQN4CoTHK5ZsMy-Ug/TweetDetail";
/// Views in lists, and the text of long posts.
const FEATURES: &str =
    r#"{"view_counts_everywhere_api_enabled":true,"longform_notetweets_consumption_enabled":true}"#;
/// Switches that the last two want to be told, all off.
const SWITCHES: [&str; 15] = [
    "brandpartnerlabelenabled",
    "brandpartnerreviewenabled",
    "brandpartnertaggingenabled",
    "composerv2enabled",
    "replydownvoteenabled",
    "timelineuserbioautotranslation",
    "xclientsfeaturesappviewerisloggedin",
    "xclientsfeaturestranslationgroktranslatedpostenabled",
    "xclientsfeaturestranslationnoteautotranslationenabled",
    "xclientsfeaturestweetcomponentsgrokanalyzepost",
    "xclientsfeaturestweetcomponentsmediavideochaptersfetchenabled",
    "xclientsfeaturestweetcomponentspostctapostctafetchenabled",
    "xclientsfeaturestweetcomponentssupplementaryframeenabled",
    "xclientsfeaturestweetliveeventpostcontextliveeventpostcontextenabled",
    "xclientsfeaturestweetsportspostcontextenabled",
];

enum Page<'a> {
    Post { who: &'a str, id: &'a str },
    Profile(&'a str),
}

fn target(url: &Url) -> Option<Page<'_>> {
    const OTHER: [&str; 12] = [
        "compose", "explore", "hashtag", "home", "i", "intent", "jobs", "login", "privacy",
        "search", "settings", "tos",
    ];
    if !matches!(host(url), "x.com" | "twitter.com") {
        return None;
    }
    let post = |who, id: &'_ str| id.bytes().all(|b| b.is_ascii_digit()).then_some(who);
    match path(url)[..] {
        [who, "status" | "statuses", id, ..] | [who, "web", "status", id, ..] => {
            post(who, id).map(|who| Page::Post { who, id })
        }
        [who] | [who, "with_replies" | "media"] => {
            let name =
                who.len() <= 15 && who.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
            (name && !OTHER.contains(&who)).then_some(Page::Profile(who))
        }
        _ => None,
    }
}

impl X {
    async fn token(&self, http: &dyn Fetcher) -> SondeResult<String> {
        let mut guest = self.guest.lock().await;
        if let Some(token) = &*guest {
            return Ok(token.clone());
        }
        let mut req = FetchRequest::new(link(&format!("{API}1.1/guest/activate.json"), &[])?);
        req.method = HttpMethod::Post;
        req.only_asks = true;
        req.headers.push("authorization", APP);
        req.body = Some(Sensitive::new(""));
        let answer = crate::web::json(http, req).await?;
        let token = str_at(&answer, "/guest_token").to_owned();
        if token.is_empty() {
            return Err(upstream("X gave no guest token"));
        }
        Ok(guest.insert(token).clone())
    }

    async fn ask(&self, http: &dyn Fetcher, query: &str, vars: Value) -> SondeResult<Value> {
        let url = format!("{API}graphql/{query}");
        let query = [("variables", &*vars.to_string()), ("features", FEATURES)];
        let url = link(&url, &query)?;
        let mut renewed = false;
        loop {
            let token = self.token(http).await?;
            let mut req = FetchRequest::new(url.clone());
            req.timeout_ms = 8_000;
            req.headers.push("authorization", APP);
            req.headers.push("x-guest-token", token.as_str());
            let got = http.fetch(req).await?;
            // Too old. Running out of requests is 429 and stays an error.
            if matches!(got.status, 401 | 403) && !renewed {
                self.guest.lock().await.take_if(|known| *known == token);
                renewed = true;
                continue;
            }
            // An outdated query is 404 too, which says nothing about what was asked for.
            if got.status == 404 {
                return Err(upstream("X no longer knows this query"));
            }
            return crate::web::parse(&crate::web::good(got)?.body);
        }
    }

    async fn thread(&self, id: &str, http: &dyn Fetcher) -> SondeResult<Vec<Record>> {
        let vars =
            json!({ "focalTweetId": id, "withFocalTweet": true, "withRuxInjections": false });
        thread(&self.ask(http, THREAD, switched(vars)).await?, id)
    }

    /// A single repost comes as `RT @name: …` with no likes of its own. Only the embed names
    /// the post it shares, which has the counts and the whole text.
    async fn original(
        &self,
        found: Vec<Record>,
        id: &str,
        http: &dyn Fetcher,
    ) -> SondeResult<Vec<Record>> {
        let shown = embed(&found[0].url, http).await?;
        let shown = str_at(&shown, "/html").rsplit_once("/status/");
        let shared = shown.and_then(|(_, rest)| rest.split(|c: char| !c.is_ascii_digit()).next());
        let shared = shared.ok_or_else(|| upstream("the embed names no post"))?;
        // Somebody typed these letters.
        if shared == id {
            return Ok(found);
        }
        let mut all = self.thread(shared, http).await?;
        let own = &found[0];
        let author = ["author", "author_url", "handle"];
        let author = author.map(|k| (k, own.fields.get(k).cloned().unwrap_or_default()));
        let post = std::mem::take(&mut all[0]);
        all[0] = repost(post, author, own.url.clone(), own.published_date.clone());
        Ok(all)
    }

    async fn profile(
        &self,
        name: &str,
        limit: Option<usize>,
        http: &dyn Fetcher,
    ) -> SondeResult<Vec<Record>> {
        let user = self.ask(http, USER, json!({ "screen_name": name })).await?;
        // X leaves out an account that does not exist, without an error.
        if user["errors"].is_null() && user["data"].as_object().is_some_and(|d| d.is_empty()) {
            return Err(SondeError::not_found("X account", name));
        }
        let user = &user["data"]["user"]["result"];
        let mut about = profile(user)?;
        let private = user["legacy"]["protected"] == true;
        if private || limit == Some(0) {
            return Ok(vec![Record {
                cut: private,
                ..about
            }]);
        }
        let page = |cursor: Option<String>| {
            let vars = json!({
                "userId": user["rest_id"], "count": 40, "cursor": cursor,
                "includePromotedContent": false, "withVoice": false,
            });
            self.ask(http, POSTS, vars)
        };
        let newest = switched(json!({ "screenName": name, "count": 40 }));
        let (list, newest) = tokio::join!(page(None), self.ask(http, NEWEST, newest));
        let handle = str_at(user, "/legacy/screen_name");
        let mut posts = Vec::new();
        let mut next = list.as_ref().ok().and_then(cursor);
        let popular = next.is_none();
        let refused = popular && newest.is_err();
        if popular {
            // Failing both is a failure. Knowing neither, the popular ones are no answer.
            add(&mut posts, &newest.or(list.map(|_| Value::Null))?, handle);
        } else if let Ok(list) = &list {
            add(&mut posts, list, handle);
        }
        let mut all = true;
        while let Some(at) = next
            .take()
            .filter(|_| limit.is_some_and(|n| posts.len() < n))
        {
            // What is there already counts more than a page that fails.
            match page(Some(at)).await {
                Ok(more) if add(&mut posts, &more, handle) => next = cursor(&more),
                Ok(_) => {}
                Err(_) => all = false,
            }
        }
        posts.sort_by(|a, b| b.published_date.cmp(&a.published_date));
        // Only a total that is known and reached says that nothing is missing.
        let total = user["legacy"]["statuses_count"].as_u64();
        let more = total.is_none_or(|n| n > posts.len() as u64);
        let cut = !all || popular && more;
        let missing = [
            (refused && more, "newest posts"),
            (cut, "older posts"),
            (popular && more, "replies"),
            (popular && more, "reposts"),
            (!popular && (more || !all), "replies to others"),
        ];
        let missing = missing.iter().filter(|(is, _)| *is).map(|(_, what)| *what);
        about
            .fields
            .extend(fields([("missing", missing.collect())]));
        Ok(std::iter::once(Record { cut, ..about })
            .chain(posts)
            .collect())
    }
}

fn switched(mut vars: Value) -> Value {
    for name in SWITCHES {
        vars[format!("__relay_internal__pv__{name}relayprovider")] = false.into();
    }
    vars
}

fn cursor(answer: &Value) -> Option<String> {
    fn bottom(value: &Value) -> Option<&str> {
        match value {
            Value::Object(map) if value["cursorType"] == "Bottom" => map.get("value")?.as_str(),
            Value::Object(map) => map.values().find_map(bottom),
            Value::Array(list) => list.iter().find_map(bottom),
            _ => None,
        }
    }
    bottom(answer).map(str::to_owned)
}

/// Adds the posts of one account. Says whether there was a new one.
fn add(posts: &mut Vec<Record>, answer: &Value, handle: &str) -> bool {
    let before = posts.len();
    for post in tweets(answer) {
        let own = post.fields["handle"] == handle;
        if own && posts.iter().all(|p| p.url != post.url) {
            posts.push(post);
        }
    }
    posts.len() > before
}

fn tweets(answer: &Value) -> Vec<Record> {
    let found = find(answer, "tweet_results");
    found
        .into_iter()
        .filter_map(|t| tweet(&t["result"]))
        .collect()
}

/// The first value that is there. The queries name the same things differently.
fn either<'a>(value: &'a Value, pointers: &[&str]) -> &'a Value {
    let mut known = pointers.iter().filter_map(|p| value.pointer(p));
    known.find(|v| !v.is_null()).unwrap_or(&Value::Null)
}

fn time(tweet: &Value) -> Option<String> {
    if let Some(ms) = tweet["details"]["created_at_ms"].as_i64() {
        return unix(&(ms / 1000).into());
    }
    since(str_at(tweet, "/legacy/created_at"))
}

/// `Fri Oct 28 03:49:11 +0000 2022`
fn since(text: &str) -> Option<String> {
    let (_, text) = text.split_once(' ')?;
    let time = DateTime::parse_from_str(text, "%b %d %H:%M:%S %z %Y").ok()?;
    unix(&time.timestamp().into())
}

/// Text with the real addresses in place of the short ones, without the link that X adds for
/// its own pictures and quotes.
fn full(text: &str, links: &[&Value]) -> String {
    let mut text = text.to_owned();
    for link in links.iter().filter_map(|l| l.as_array()).flatten() {
        if let (Some(short), Some(long)) = (link["url"].as_str(), link["expanded_url"].as_str()) {
            text = text.replace(short, long);
        }
    }
    while let Some(at) = text.rfind("https://t.co/").max(text.rfind("http://t.co/")) {
        if text[at..].contains(char::is_whitespace) {
            break;
        }
        text.truncate(text[..at].trim_end().len());
    }
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

fn media(tweet: &Value) -> (Vec<Value>, Option<u64>) {
    let list = either(
        tweet,
        &["/media_entities2", "/legacy/extended_entities/media"],
    );
    let mut length = None;
    let item = |m: &Value| {
        let versions = m["video_info"]["variants"].as_array().into_iter().flatten();
        let best = versions.max_by_key(|v| v["bitrate"].as_u64());
        let (kind, url) = match best {
            Some(video) => ("video", &video["url"]),
            None => ("image", &m["media_url_https"]),
        };
        let ms = m["video_info"]["duration_millis"].as_u64();
        length = length.or(ms.map(|ms| ms.div_ceil(1000)));
        json!({ "type": kind, "url": url })
    };
    let all = list.as_array().into_iter().flatten().map(item).collect();
    (all, length)
}

/// `shared` as the account in `author` passed it on.
fn repost(
    mut shared: Record,
    author: [(&str, Value); 3],
    url: String,
    published_date: Option<String>,
) -> Record {
    let title = format!(
        "{} shared {}",
        author[0].1.as_str().unwrap_or_default(),
        shared.title
    );
    let about = [
        ("kind", "repost".into()),
        ("original_author", shared.fields["handle"].clone()),
        ("parent_url", shared.url.into()),
    ];
    let known = about.into_iter().chain(author);
    shared.fields.extend(known.map(|(k, v)| (k.to_owned(), v)));
    Record {
        title,
        url,
        published_date,
        ..shared
    }
}

fn tweet(value: &Value) -> Option<Record> {
    // Some posts come wrapped together with who may answer them.
    let t = if value["tweet"].is_object() {
        &value["tweet"]
    } else {
        value
    };
    let id = str_at(t, "/rest_id");
    let user = &t["core"]["user_results"]["result"];
    let handle = either(user, &["/core/screen_name", "/legacy/screen_name"]).as_str()?;
    let name = either(user, &["/core/name", "/legacy/name"])
        .as_str()
        .unwrap_or(handle);
    let url = format!("https://x.com/{handle}/status/{id}");
    let author = [
        ("author", Value::from(name)),
        ("author_url", format!("https://x.com/{handle}").into()),
        ("handle", handle.into()),
    ];
    let shared = &t["legacy"]["retweeted_status_result"]["result"];
    if let Some(shared) = tweet(shared) {
        return Some(repost(shared, author, url, time(t)));
    }
    let note = &t["note_tweet"]["note_tweet_results"]["result"];
    let text = either(t, &["/details/full_text", "/legacy/full_text"]);
    let text = note["text"].as_str().or(text.as_str())?;
    let links = [
        &note["entity_set"]["urls"],
        &t["url_entities"],
        &t["legacy"]["entities"]["urls"],
    ];
    let mut text = full(text, &links);
    let title = format!("{name}: {}", headline(&text));
    let quoted = [
        "/quoted_tweet_results/result",
        "/quoted_status_result/result",
    ];
    if let Some(quoted) = tweet(either(t, &quoted)) {
        let lines = quoted.text.replace('\n', "\n> ");
        text += &format!("\n\n> {lines}\n> {}", quoted.url);
    }
    let parent = [
        "/reply_to_results/rest_id",
        "/legacy/in_reply_to_status_id_str",
    ];
    let parent = either(t, &parent).as_str();
    let (media, seconds) = media(t);
    let count =
        |name: &str| either(t, &[&format!("/counts/{name}"), &format!("/legacy/{name}")]).clone();
    let views = str_at(t, "/views/count").parse::<u64>().ok();
    let lang = str_at(t, "/legacy/lang");
    let mut known = fields([
        (
            "kind",
            if parent.is_some() { "reply" } else { "post" }.into(),
        ),
        ("likes", count("favorite_count")),
        ("comments", count("reply_count")),
        ("shares", count("retweet_count")),
        ("views", views.into()),
        // Codes such as `zxx` stand for no language.
        ("lang", if lang.len() == 2 { lang } else { "" }.into()),
        ("media", media.into()),
        ("duration_s", seconds.into()),
        (
            "parent_url",
            parent
                .map(|id| format!("https://x.com/i/status/{id}"))
                .into(),
        ),
    ]);
    known.extend(author.map(|(k, v)| (k.to_owned(), v)));
    Some(Record {
        topic: SearchTopic::Post,
        title,
        url,
        text,
        published_date: time(t),
        fields: known,
        ..Record::default()
    })
}

/// The post, then those that answer it.
fn thread(answer: &Value, id: &str) -> SondeResult<Vec<Record>> {
    let end = format!("/status/{id}");
    let mut all = tweets(answer);
    let asked = all.iter().position(|p| p.url.ends_with(&end));
    let mut asked = all.remove(asked.ok_or_else(|| {
        // A post that is protected or for adults only has a tombstone in its place. X repeats
        // only the id of a post it does not have.
        let said = find(answer, "tombstone").into_iter();
        let said = said
            .map(|t| str_at(t, "/text/text"))
            .find(|t| !t.is_empty());
        if let Some(said) = said {
            return SondeError::new(ErrorCode::Forbidden, format!("X says: {said}"));
        }
        let shown = find(answer, "tweet_results");
        let empty = |t: &&Value| t["rest_id"] == id && t["result"].is_null();
        if answer["errors"].is_null() && !shown.is_empty() && shown.iter().all(empty) {
            SondeError::not_found("X post", id)
        } else {
            upstream("X does not show this post")
        }
    })?);
    all.retain(|p| {
        let parent = p.fields.get("parent_url").and_then(Value::as_str);
        parent.is_some_and(|url| url.ends_with(&end))
    });
    for reply in &mut all {
        if let Some(replies) = reply.fields.remove("comments") {
            reply.fields.insert("replies".into(), replies);
        }
        reply
            .fields
            .insert("parent_url".into(), asked.url.clone().into());
    }
    let replies = asked.fields.get("comments").and_then(Value::as_u64);
    asked.cut = replies > Some(all.len() as u64);
    Ok(std::iter::once(asked).chain(all).collect())
}

fn profile(user: &Value) -> SondeResult<Record> {
    let known = &user["legacy"];
    let handle = str_at(known, "/screen_name");
    if handle.is_empty() {
        // Suspended and age-restricted accounts are there, but have only a message.
        let why = str_at(user, "/message");
        return Err(match why {
            "" => upstream("X does not show this profile"),
            _ => SondeError::new(ErrorCode::Forbidden, format!("X says: {why}")),
        });
    }
    let links = [&known["entities"]["description"]["urls"]];
    // Businesses and governments are named, a paid badge is not.
    let blue = user["is_blue_verified"] == true;
    let badge = known["verified_type"].as_str().or(blue.then_some("Blue"));
    Ok(Record {
        title: str_at(known, "/name").to_owned(),
        url: format!("https://x.com/{handle}"),
        text: full(str_at(known, "/description"), &links),
        fields: fields([
            ("kind", "account".into()),
            ("handle", handle.into()),
            ("location", known["location"].clone()),
            (
                "website",
                first(&known["entities"]["url"], "expanded_url").clone(),
            ),
            ("followers", known["followers_count"].clone()),
            ("following", known["friends_count"].clone()),
            ("posts", known["statuses_count"].clone()),
            (
                "category",
                first(&user["professional"]["category"], "name").clone(),
            ),
            ("verified", badge.is_some().into()),
            ("verified_type", badge.into()),
            ("joined", since(str_at(known, "/created_at")).into()),
        ]),
        ..Record::default()
    })
}

async fn embed(post: &str, http: &dyn Fetcher) -> SondeResult<Value> {
    let query = [("url", post), ("omit_script", "1"), ("dnt", "1")];
    json(http, link("https://publish.x.com/oembed", &query)?).await
}

/// `<blockquote><p>text</p>&mdash; Name (@name) <a href="…">October 28, 2022</a></blockquote>`
fn embedded(answer: &Value) -> SondeResult<Record> {
    let html = str_at(answer, "/html");
    let body = between(html, "<p", "</p>").and_then(|p| p.split_once('>'));
    let body = body.map(|(_, body)| prose(body)).unwrap_or_default();
    let author = str_at(answer, "/author_name");
    if author.is_empty() {
        return Err(upstream("the embed names no author"));
    }
    let when = html
        .rsplit_once("\">")
        .and_then(|(_, rest)| rest.split("</a>").next());
    Ok(Record {
        topic: SearchTopic::Post,
        title: format!("{author}: {}", headline(&body)),
        url: str_at(answer, "/url").to_owned(),
        text: body,
        published_date: when.and_then(date),
        fields: fields([
            ("author", author.into()),
            ("author_url", answer["author_url"].clone()),
        ]),
        ..Record::default()
    })
}

#[async_trait]
impl Source for X {
    fn name(&self) -> &'static str {
        "x"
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
        let (who, id) = match target(url).ok_or_else(|| SondeError::invalid("not a post"))? {
            Page::Profile(name) => return self.profile(name, limit, http).await,
            Page::Post { who, id } => (who, id),
        };
        let refused = match self.thread(id, http).await {
            Ok(found) if found[0].text.starts_with("RT @") => {
                let own = found[0].clone();
                return Ok(self.original(found, id, http).await.unwrap_or_else(|_| {
                    let mut own = Record { cut: true, ..own };
                    own.fields.insert("kind".into(), "repost".into());
                    // These zeros are not the counts of the post it shares.
                    for unknown in ["likes", "comments", "views"] {
                        own.fields.remove(unknown);
                    }
                    vec![own]
                }));
            }
            Ok(found) => return Ok(found),
            Err(e) => e,
        };
        // The embed has no private posts either, so its word alone does not mean there is none.
        match embed(&format!("https://x.com/{who}/status/{id}"), http).await {
            Ok(answer) => Ok(vec![embedded(&answer)?]),
            Err(_) => Err(refused),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use sonde_proto::{Bytes, ChallengeVerdict, FetchResponse, HeaderList};
    use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

    fn at(url: &str) -> Url {
        Url::parse(url).unwrap()
    }

    /// As the web app's queries for visitors have it.
    fn new(id: &str, handle: &str, parent: Option<&str>, ms: i64) -> Value {
        json!({ "tweet_results": { "result": {
            "rest_id": id,
            "core": { "user_results": { "result": { "core": { "name": "Ada", "screen_name": handle } } } },
            "details": { "created_at_ms": ms, "full_text": "Tea &amp; cake https://t.co/a https://t.co/b" },
            "url_entities": [{ "url": "https://t.co/a", "expanded_url": "https://a.example/" }],
            "counts": { "favorite_count": 7, "reply_count": 9, "retweet_count": 2 },
            "views": { "count": "120" },
            "legacy": { "lang": "en" },
            "media_entities2": [{ "media_url_https": "https://m.example/p.jpg", "video_info": {
                "duration_millis": 1500, "variants": [
                    { "url": "https://m.example/list.m3u8" },
                    { "url": "https://m.example/big.mp4", "bitrate": 9 },
                    { "url": "https://m.example/small.mp4", "bitrate": 1 }] } }],
            "reply_to_results": parent.map(|id| json!({ "rest_id": id })),
        } } })
    }

    /// As the older queries have it.
    fn old(id: &str, text: &str, day: u8) -> Value {
        json!({
            "rest_id": id,
            "core": { "user_results": { "result": { "legacy": { "name": "Ada", "screen_name": "ada" } } } },
            "legacy": { "created_at": format!("Fri Dec {day:02} 10:00:00 +0000 2026"),
                        "full_text": text, "favorite_count": 1, "lang": "zxx" },
        })
    }

    #[test]
    fn pages_of_x() {
        for url in [
            "https://x.com/ada/status/12",
            "https://twitter.com/ada/statuses/12/photo/1",
            "https://x.com/i/web/status/12",
            "https://mobile.twitter.com/i/status/12",
        ] {
            assert!(
                matches!(target(&at(url)), Some(Page::Post { id: "12", .. })),
                "{url}"
            );
        }
        assert!(matches!(
            target(&at("https://x.com/ada_1/media")),
            Some(Page::Profile("ada_1"))
        ));
        for url in [
            "https://x.com/",
            "https://x.com/search?q=a",
            "https://x.com/hashtag/a",
            "https://x.com/ada/status/b",
        ] {
            assert!(target(&at(url)).is_none(), "{url}");
        }
    }

    #[test]
    fn a_post_and_those_that_answer_it() {
        let list = json!([
            new("9", "bob", None, 0),
            new("1", "ada", Some("9"), 1_798_212_600_000),
            new("2", "bob", Some("1"), 0),
            new("3", "eve", Some("2"), 0)
        ]);
        let got = thread(&list, "1").unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].text, "Tea & cake https://a.example/");
        assert_eq!(
            got[0].published_date.as_deref(),
            Some("2026-12-25T15:30:00Z")
        );
        assert_eq!(got[0].fields["views"], 120);
        assert_eq!(got[0].fields["comments"], 9);
        assert_eq!(got[0].fields["kind"], "reply");
        assert_eq!(got[0].fields["duration_s"], 2);
        assert_eq!(
            got[0].fields["media"],
            json!([{ "type": "video", "url": "https://m.example/big.mp4" }])
        );
        assert!(got[0].cut, "nine replies, one shown");
        assert_eq!(got[1].fields["parent_url"], "https://x.com/ada/status/1");
        assert_eq!(got[1].fields["replies"], 9);
        assert!(thread(&list, "4").is_err());
    }

    #[test]
    fn quotes_and_reposts_name_the_other_post() {
        let mut quote = old("5", "Look https://t.co/q", 2);
        quote["quoted_status_result"] = json!({ "result": old("4", "One\ntwo", 1) });
        let got = tweet(&quote).unwrap();
        assert_eq!(
            got.text,
            "Look\n\n> One\n> two\n> https://x.com/ada/status/4"
        );
        assert!(!got.fields.contains_key("lang"));
        let mut shared = old("6", "RT @ada: cut short…", 3);
        shared["core"]["user_results"]["result"]["legacy"]["screen_name"] = "bob".into();
        shared["legacy"]["retweeted_status_result"] = json!({ "result": { "tweet": quote } });
        let got = tweet(&shared).unwrap();
        assert_eq!(got.url, "https://x.com/bob/status/6");
        assert!(got.text.starts_with("Look"));
        assert_eq!(got.fields["kind"], "repost");
        assert_eq!(got.fields["handle"], "bob");
        assert_eq!(got.fields["original_author"], "ada");
        assert_eq!(got.published_date.as_deref(), Some("2026-12-03T10:00:00Z"));
    }

    #[test]
    fn the_embed_still_gives_a_post() {
        let answer = json!({
            "url": "https://x.com/ada/status/1", "author_name": "Ada", "author_url": "https://x.com/ada",
            "html": "<blockquote class=\"twitter-tweet\"><p lang=\"en\" dir=\"ltr\">Hello &amp; bye<br>now</p>\
                     &mdash; Ada (@ada) <a href=\"https://x.com/ada/status/1?ref_src=x\">October 28, 2022</a></blockquote>\n"
        });
        let got = embedded(&answer).unwrap();
        assert_eq!(got.title, "Ada: Hello & bye");
        assert_eq!(got.text, "Hello & bye\nnow");
        assert_eq!(got.published_date.as_deref(), Some("2022-10-28"));
        assert!(embedded(&json!({ "html": "" })).is_err());
    }

    /// Answers the embed and the posts by the ids in their addresses.
    struct Posts {
        embed: Option<&'static str>,
        known: Value,
    }

    #[async_trait]
    impl Fetcher for Posts {
        async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
            let url = req.url.to_string();
            let (status, body) = if url.contains("activate") {
                (200, json!({ "guest_token": "1" }))
            } else if url.contains("oembed") {
                let html = self.embed.map(|to| {
                    format!("<a href=\"https://x.com/ada/status/{to}?ref_src=x\">Dec 1, 2026</a>")
                });
                (html.as_ref().map_or(404, |_| 200), json!({ "html": html }))
            } else {
                let vars = req
                    .url
                    .query_pairs()
                    .find(|(k, _)| k == "variables")
                    .unwrap()
                    .1;
                let vars: Value = serde_json::from_str(&vars).unwrap();
                let id = vars["focalTweetId"].as_str().unwrap();
                (200, self.known.get(id).cloned().unwrap_or(Value::Null))
            };
            Ok(FetchResponse {
                final_url: req.url,
                status,
                headers: HeaderList::default(),
                body: Bytes::from(body.to_string()),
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
    async fn a_single_repost_has_the_counts_of_the_post_it_shares() {
        let mut shared = new("6", "bob", None, 1_798_212_600_000);
        let own = &mut shared["tweet_results"]["result"];
        own["details"]["full_text"] = "RT @ada: Tea &amp; cake".into();
        own["counts"] = json!({ "favorite_count": 0, "reply_count": 0, "retweet_count": 2 });
        let known = json!({ "6": shared, "5": new("5", "ada", None, 0) });
        let read = async |embed| {
            let http = Posts {
                embed,
                known: known.clone(),
            };
            let url = at("https://x.com/bob/status/6");
            X::default()
                .read(&url, None, &http)
                .await
                .unwrap()
                .remove(0)
        };
        let got = read(Some("5")).await;
        assert_eq!(got.url, "https://x.com/bob/status/6");
        assert_eq!(got.published_date.as_deref(), Some("2026-12-25T15:30:00Z"));
        assert_eq!(got.text, "Tea & cake https://a.example/");
        for (key, value) in [
            ("kind", json!("repost")),
            ("handle", json!("bob")),
            ("original_author", json!("ada")),
            ("parent_url", json!("https://x.com/ada/status/5")),
            ("likes", json!(7)),
            ("comments", json!(9)),
        ] {
            assert_eq!(got.fields[key], value, "{key}");
        }
        assert_eq!(
            read(Some("6")).await.fields["kind"],
            "post",
            "typed by hand"
        );
        let alone = read(None).await;
        assert_eq!(alone.fields["kind"], "repost");
        assert!(alone.cut && !alone.fields.contains_key("likes"));
    }

    #[tokio::test]
    async fn only_the_word_of_x_means_that_there_is_nothing() {
        let named = |result: Value| json!({ "7": { "tweet_results": result } });
        let protected = json!({ "tombstone": { "text": { "text": "Not available" } } });
        for (known, code) in [
            (named(json!({ "rest_id": "7" })), ErrorCode::NotFound),
            (
                named(json!({ "rest_id": "7", "result": protected })),
                ErrorCode::Forbidden,
            ),
            (
                named(json!({ "rest_id": "7", "result": {} })),
                ErrorCode::UpstreamFailed,
            ),
            (json!({}), ErrorCode::UpstreamFailed),
        ] {
            let http = Posts { embed: None, known };
            let got = X::default()
                .read(&at("https://x.com/ada/status/7"), None, &http)
                .await;
            assert_eq!(got.unwrap_err().code, code);
        }
        let gone = json!({ "__typename": "UserUnavailable", "reason": "Suspended",
                           "message": "User is age-restricted" });
        assert_eq!(profile(&gone).unwrap_err().code, ErrorCode::Forbidden);
        assert_eq!(
            profile(&json!({})).unwrap_err().code,
            ErrorCode::UpstreamFailed
        );
    }

    #[test]
    fn the_kind_of_badge() {
        let badge = |blue: bool, kind: Value| {
            let known = json!({ "screen_name": "ada", "verified_type": kind });
            let got = profile(&json!({ "is_blue_verified": blue, "legacy": known })).unwrap();
            (
                got.fields["verified"].clone(),
                got.fields.get("verified_type").cloned(),
            )
        };
        assert_eq!(
            badge(false, json!("Business")),
            (json!(true), Some(json!("Business")))
        );
        assert_eq!(badge(true, Value::Null), (json!(true), Some(json!("Blue"))));
        assert_eq!(badge(false, Value::Null), (json!(false), None));
    }

    /// An account whose list has `pages` pages, or only popular posts when there are none.
    struct Site {
        pages: u8,
        /// Part of the queries that are refused.
        refused: &'static str,
        total: Option<u32>,
        tokens: AtomicU32,
    }

    impl Site {
        fn of(pages: u8) -> Self {
            Self {
                pages,
                refused: "none",
                total: Some(500),
                tokens: AtomicU32::new(0),
            }
        }
        async fn read(&self, limit: Option<usize>) -> Vec<Record> {
            let url = at("https://x.com/ada");
            X::default().read(&url, limit, self).await.unwrap()
        }
    }

    #[async_trait]
    impl Fetcher for Site {
        async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
            let url = req.url.to_string();
            let vars = req.url.query_pairs().find(|(k, _)| k == "variables");
            let vars: Value = serde_json::from_str(&vars.map_or("{}".into(), |(_, v)| v)).unwrap();
            let (mut status, mut body) = (200, Value::Null);
            if url.contains("activate") {
                body = json!({ "guest_token": self.tokens.fetch_add(1, Relaxed).to_string() });
            } else if req.headers.get("x-guest-token") == Some("0") {
                status = 403;
            } else if url.contains(self.refused) {
                status = 429;
            } else if url.contains("UserByScreenName") {
                body = json!({ "data": { "user": { "result": { "rest_id": "1", "legacy": {
                    "screen_name": "ada", "name": "Ada", "statuses_count": self.total } } } } });
            } else if url.contains("UserOriginalsTimeline") {
                body = new("70", "ada", None, 1_798_212_600_000);
            } else {
                let page: u8 = vars["cursor"].as_str().map_or(0, |c| c.parse().unwrap());
                body = json!([{ "tweet_results": { "result": old(&format!("{page}"), "Hi", 20 - page) } }]);
                if page + 1 < self.pages {
                    let next = json!({ "cursorType": "Bottom", "value": (page + 1).to_string() });
                    body.as_array_mut().unwrap().push(next);
                }
            }
            Ok(FetchResponse {
                final_url: req.url,
                status,
                headers: HeaderList::default(),
                body: Bytes::from(body.to_string()),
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
    async fn a_list_is_the_newest_posts_and_says_when_there_are_more() {
        let read = async |pages, limit| {
            let site = Site::of(pages);
            let got = site.read(limit).await;
            assert_eq!(site.tokens.load(Relaxed), 2, "one token too old, one kept");
            got
        };
        let ids = |got: &[Record]| -> Vec<String> {
            got[1..]
                .iter()
                .map(|r| r.url.rsplit('/').next().unwrap().to_owned())
                .collect()
        };
        let got = read(4, Some(3)).await;
        assert_eq!(ids(&got), ["0", "1", "2"]);
        assert!(!got[0].cut);
        assert_eq!(got[0].fields["missing"], json!(["replies to others"]));
        assert_eq!(ids(&read(4, None).await), ["0"]);
        let popular = read(1, Some(3)).await;
        assert_eq!(ids(&popular), ["70"], "popular posts are not the newest");
        assert!(popular[0].cut);
        assert_eq!(
            popular[0].fields["missing"],
            json!(["older posts", "replies", "reposts"])
        );
        let alone = read(4, Some(0)).await;
        assert_eq!(alone.len(), 1);
        assert!(!alone[0].fields.contains_key("missing"), "no list");
    }

    #[tokio::test]
    async fn a_refusal_shows_whatever_the_total_says() {
        // The cursor of the second page, in the address of the query.
        const SECOND: &str = "cursor%22%3A%221%22";
        for (total, pages, refused, missing) in [
            (None, 4, SECOND, json!(["older posts", "replies to others"])),
            (
                Some(1),
                4,
                SECOND,
                json!(["older posts", "replies to others"]),
            ),
            (
                None,
                1,
                "none",
                json!(["older posts", "replies", "reposts"]),
            ),
            (
                Some(500),
                1,
                "UserOriginalsTimeline",
                json!(["newest posts", "older posts", "replies", "reposts"]),
            ),
        ] {
            let site = Site {
                refused,
                total,
                ..Site::of(pages)
            };
            let got = site.read(Some(3)).await;
            assert_eq!(got[0].fields["missing"], missing, "{total:?} {refused}");
            assert!(got[0].cut, "{total:?} {refused}");
        }
        let site = Site {
            total: Some(1),
            ..Site::of(1)
        };
        let got = site.read(Some(3)).await;
        assert!(!got[0].cut && !got[0].fields.contains_key("missing"));
    }

    proptest! {
        #[test]
        fn any_text_is_survived(text in "(https://t.co/|[a&;ü \n]){0,12}") {
            full(&text, &[&json!([{ "url": "https://t.co/a", "expanded_url": "ü" }])]);
            since(&text);
        }
    }
}
