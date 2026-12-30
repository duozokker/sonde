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
use std::{collections::HashSet, time::Duration};
use tokio::{sync::Mutex, time::timeout};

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
/// One post without replies, but with the one it shares.
const SINGLE: &str = "Uj-M8JBEbY-foCjwgJZ62A/TweetResultByRestId";
/// The post is read already and must not wait long for what it shares.
const SHARED: Duration = Duration::from_secs(2);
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

/// X counts each of its addresses apart. When one has enough of us, none is asked further.
fn limited(error: &SondeError) -> bool {
    error.code == ErrorCode::RateLimited
}

/// The number of the post at this address.
pub(crate) fn number(url: &Url) -> Option<&str> {
    match target(url)? {
        Page::Post { id, .. } => Some(id),
        Page::Profile(_) => None,
    }
}

fn number_in(link: &str) -> Option<String> {
    number(&Url::parse(link).ok()?).map(str::to_owned)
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
            return crate::web::parse(&crate::web::good(got)?.body);
        }
    }

    async fn thread(&self, id: &str, http: &dyn Fetcher) -> SondeResult<Vec<Record>> {
        let vars =
            json!({ "focalTweetId": id, "withFocalTweet": true, "withRuxInjections": false });
        let mut found = thread(&self.ask(http, THREAD, switched(vars)).await?, id)?;
        // A thread shows a repost as `RT @name: …` with counts of 0, as if somebody typed that.
        if found[0].text.starts_with("RT @") {
            let single = timeout(SHARED, self.single(id, http)).await;
            let single = single.ok().and_then(Result::ok).unwrap_or_default();
            shared(&mut found[0], &single, id);
        }
        Ok(found)
    }

    /// What X says about the post alone. It allows this more often than the thread.
    async fn single(&self, id: &str, http: &dyn Fetcher) -> SondeResult<Value> {
        let vars = switched(json!({ "restId": id, "withFocalTweet": true }));
        let mut answer = self.ask(http, SINGLE, vars).await?;
        Ok(answer["data"]["tweet_result_by_rest_id"]["result"].take())
    }

    async fn alone(&self, id: &str, http: &dyn Fetcher) -> SondeResult<Record> {
        let single = self.single(id, http).await?;
        let known = unwrapped(&single)["rest_id"] == id;
        let post = tweet(&single).filter(|_| known);
        let mut post = post.ok_or_else(|| SondeError::not_found("post", id))?;
        post.cut = post.fields.get("comments").and_then(Value::as_u64) != Some(0);
        if post.text.starts_with("RT @") {
            shared(&mut post, &single, id);
        }
        Ok(post)
    }

    async fn profile(
        &self,
        name: &str,
        limit: Option<usize>,
        http: &dyn Fetcher,
    ) -> SondeResult<Vec<Record>> {
        let user = self.ask(http, USER, json!({ "screen_name": name })).await?;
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
        let mut seen_cursors = HashSet::new();
        let mut next = list.as_ref().ok().and_then(cursor);
        let popular = next.is_none();
        let refused = newest.is_err();
        let enough = newest.as_ref().is_err_and(limited);
        let newest = if popular {
            // Failing both is a failure. Knowing neither, the popular ones are no answer.
            let newest = match (newest, list) {
                (Err(e), Err(_)) if limited(&e) => return Err(e),
                (Err(_), Err(e)) => return Err(e),
                (newest, _) => newest.unwrap_or_default(),
            };
            add(&mut posts, &newest, handle);
            None
        } else {
            if let Ok(list) = &list {
                add(&mut posts, list, handle);
            }
            newest.ok()
        };
        let mut all = true;
        while let Some(at) = next
            .take()
            .filter(|_| limit.is_some_and(|n| posts.len() < n))
        {
            // X wants to be left alone.
            if enough {
                all = false;
                break;
            }
            seen_cursors.insert(at.clone());
            // What is there already counts more than a page that fails.
            match page(Some(at)).await {
                Ok(more) => {
                    let (had_own, fresh) = add(&mut posts, &more, handle);
                    let bottom = cursor(&more);
                    let repeated = bottom.as_ref().is_some_and(|c| seen_cursors.contains(c));
                    if repeated {
                        if limit.is_some_and(|n| posts.len() < n) {
                            all = false;
                        }
                    } else if fresh {
                        next = bottom;
                    } else if had_own {
                        all = false;
                    }
                }
                Err(_) => all = false,
            }
        }
        // Only add posts from the originals timeline that UserTweets did not return, so the
        // richer UserTweets copy always wins regardless of which page carried it.
        if let Some(newest) = &newest {
            add(&mut posts, newest, handle);
        }
        posts.sort_by(|a, b| b.published_date.cmp(&a.published_date));
        // Only a total that is known and reached says that nothing is missing.
        let total = count(&user["legacy"]["statuses_count"]);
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

/// Adds the posts of one account. Returns `(had_own, fresh)`: whether the page had any post of
/// this account, and whether any of them was not already in `posts`.
fn add(posts: &mut Vec<Record>, answer: &Value, handle: &str) -> (bool, bool) {
    let mut had_own = false;
    let before = posts.len();
    for post in tweets(answer) {
        if post.fields["handle"] != handle {
            continue;
        }
        had_own = true;
        if posts.iter().all(|p| p.url != post.url) {
            posts.push(post);
        }
    }
    (had_own, posts.len() > before)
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

/// Text with the real addresses in place of the short ones. X ends a post with one more link for
/// its pictures and one for the post it quotes: those in `own` are left out, any other one stays.
fn full(text: &str, links: &[&Value], own: &[&str]) -> String {
    let mut text = text.to_owned();
    for link in links.iter().filter_map(|l| l.as_array()).flatten() {
        if let (Some(short), Some(long)) = (link["url"].as_str(), link["expanded_url"].as_str()) {
            text = text.replace(short, long);
        }
    }
    for link in own {
        if let Some(rest) = text.strip_suffix(link) {
            text.truncate(rest.trim_end().len());
        }
    }
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// X's codes for a post without words, one in no known language and one that is only links,
/// hashtags or pictures (`qme`, `qht` and so on) name no language.
fn speaks(lang: &str) -> bool {
    !matches!(lang, "und" | "zxx") && !lang.starts_with('q') || lang == "qu"
}

/// What is shown with the post, the seconds it lasts, and where it comes from if that is not this
/// post or an earlier version of it.
fn media(tweet: &Value) -> (Vec<Value>, Option<u64>, Option<&str>) {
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
    let edits = &tweet["edit_control"];
    let edits = [edits, &edits["edit_control_initial"]].map(|e| e["edit_tweet_ids"].as_array());
    let own =
        |id: &str| tweet["rest_id"] == id || edits.iter().flatten().any(|e| e.contains(&id.into()));
    let origin = list.as_array().into_iter().flatten().find_map(|m| {
        let to = m["expanded_url"].as_str()?;
        (!own(&number_in(to)?)).then_some(to)
    });
    (all, length, origin)
}

/// Some posts come wrapped together with who may answer them.
fn unwrapped(value: &Value) -> &Value {
    let inner = &value["tweet"];
    if inner.is_object() { inner } else { value }
}

/// The post that `tweet` passes on, as X marks it.
fn passed_on(tweet: &Value) -> &Value {
    let names = ["/retweeted_status_result", "/retweeted_status_results"];
    either(&tweet["legacy"], &names)
}

/// Makes `post` what X's answer about it alone, `single`, says it is.
fn shared(post: &mut Record, single: &Value, id: &str) {
    let single = unwrapped(single);
    let known = single["rest_id"] == id;
    let original = passed_on(single);
    if known && original.is_null() {
        // Somebody typed these letters.
        return;
    }
    let whole = tweet(single).filter(|t| known && t.fields["kind"] == "repost");
    // An id beside the post must be the one of the post.
    let named = &original["rest_id"];
    let whole =
        whole.filter(|_| named.is_null() || *named == unwrapped(&original["result"])["rest_id"]);
    if let Some(whole) = whole {
        let replies = whole.fields.get("comments").and_then(Value::as_u64);
        let cut = replies != Some(0);
        *post = Record { cut, ..whole };
        return;
    }
    // The counts would be those of the repost, which X writes as 0.
    let mut missing = vec!["likes", "comments", "shares", "views"];
    if known {
        post.fields.insert("kind".into(), "repost".into());
    } else {
        // With likes or replies of its own, the counts are right whatever it is.
        let own = |k: &str| post.fields.get(k).and_then(Value::as_u64) > Some(0);
        if own("likes") || own("comments") {
            missing.clear();
        }
        missing.push("kind");
    }
    for name in &missing {
        post.fields.remove(*name);
    }
    post.fields.insert("missing".into(), json!(missing));
    post.cut = true;
}

/// X writes some counts as text.
fn count(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| value.as_str()?.parse().ok())
}

fn tweet(value: &Value) -> Option<Record> {
    let t = unwrapped(value);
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
    let shared = &passed_on(t)["result"];
    if let Some(mut shared) = tweet(shared) {
        let about = [
            ("kind", "repost".into()),
            ("original_author", shared.fields["handle"].clone()),
            ("parent_url", shared.url.clone().into()),
        ];
        let known = about.into_iter().chain(author);
        shared.fields.extend(known.map(|(k, v)| (k.to_owned(), v)));
        return Some(Record {
            title: format!("{name} shared {}", shared.title),
            url,
            published_date: time(t),
            ..shared
        });
    }
    let note = &t["note_tweet"]["note_tweet_results"]["result"];
    let short = either(t, &["/details/full_text", "/legacy/full_text"]).as_str();
    let text = note["text"].as_str().or(short)?;
    let links = [
        &note["entity_set"]["urls"],
        &t["url_entities"],
        &t["legacy"]["entities"]["urls"],
    ];
    let (media, seconds, origin) = media(t);
    let quoted = [
        "/quoted_tweet_results/result",
        "/quoted_status_result/result",
    ];
    let quoted = tweet(either(t, &quoted));
    // The short form of a long text ends with X's own links, the long one mostly without.
    let own = usize::from(!media.is_empty()) + usize::from(quoted.is_some());
    let words = short.unwrap_or_default().split_whitespace().rev().take(own);
    let link = |word: &'_ str| word.rfind("https://t.co/").or(word.rfind("http://t.co/"));
    let own: Vec<_> = words.map_while(|word| Some(&word[link(word)?..])).collect();
    let mut text = full(text, &links, &own);
    let title = format!("{name}: {}", headline(&text));
    // Nothing else names the post that the media belong to. X's link to it comes last.
    let names = |origin: &&str| {
        let links = text
            .split_whitespace()
            .flat_map(|w| w.match_indices("http").map(|(at, _)| &w[at..]));
        let mut links = links.map(|l| l.trim_end_matches(|c: char| !c.is_alphanumeric()));
        links.any(|link| number_in(link) == number_in(origin))
    };
    if let Some(origin) = origin.filter(|origin| !names(origin)) {
        text = format!("{text} {origin}").trim_start().to_owned();
    }
    if let Some(quoted) = quoted {
        let lines = quoted.text.replace('\n', "\n> ");
        text += &format!("\n\n> {lines}\n> {}", quoted.url);
    }
    let parent = [
        "/reply_to_results/rest_id",
        "/legacy/in_reply_to_status_id_str",
    ];
    let parent = either(t, &parent).as_str();
    let answered = [
        "/reply_to_user_results/result/core/screen_name",
        "/legacy/in_reply_to_screen_name",
    ];
    // `i` stands for any account: X finds the post by its number.
    let answered = either(t, &answered).as_str().unwrap_or("i");
    let counted = |name: &str| {
        let places = [&*format!("/counts/{name}"), &*format!("/legacy/{name}")];
        Value::from(count(either(t, &places)))
    };
    let lang = str_at(t, "/legacy/lang");
    let mut known = fields([
        (
            "kind",
            if parent.is_some() { "reply" } else { "post" }.into(),
        ),
        ("likes", counted("favorite_count")),
        ("comments", counted("reply_count")),
        ("shares", counted("retweet_count")),
        ("views", count(&t["views"]["count"]).into()),
        ("lang", if speaks(lang) { lang } else { "" }.into()),
        ("media", media.into()),
        ("duration_s", seconds.into()),
        (
            "parent_url",
            parent
                .map(|id| format!("https://x.com/{answered}/status/{id}"))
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
    let mut asked = all.remove(asked.ok_or_else(|| SondeError::not_found("post", id))?);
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
    // Not knowing how many there are is no proof that these are all.
    asked.cut = replies.is_none_or(|n| n > all.len() as u64);
    Ok(std::iter::once(asked).chain(all).collect())
}

fn profile(user: &Value) -> SondeResult<Record> {
    let known = &user["legacy"];
    let handle = str_at(known, "/screen_name");
    if handle.is_empty() {
        // Suspended accounts have only a reason.
        return Err(upstream("X shows no such profile"));
    }
    let links = [&known["entities"]["description"]["urls"]];
    // Businesses and governments are named, a paid badge is not.
    let blue = user["is_blue_verified"] == true;
    let badge = known["verified_type"].as_str().or(blue.then_some("Blue"));
    Ok(Record {
        title: str_at(known, "/name").to_owned(),
        url: format!("https://x.com/{handle}"),
        text: full(str_at(known, "/description"), &links, &[]),
        fields: fields([
            ("kind", "account".into()),
            ("handle", handle.into()),
            ("location", known["location"].clone()),
            (
                "website",
                first(&known["entities"]["url"], "expanded_url").clone(),
            ),
            ("followers", count(&known["followers_count"]).into()),
            ("following", count(&known["friends_count"]).into()),
            ("posts", count(&known["statuses_count"]).into()),
            (
                "category",
                first(&user["professional"]["category"], "name").clone(),
            ),
            ("verified", badge.is_some().into()),
            ("verified_type", badge.into()),
            ("private", known["protected"].clone()),
            ("joined", since(str_at(known, "/created_at")).into()),
        ]),
        ..Record::default()
    })
}

/// The embed ends a long text with `…`, and puts the links to pictures and quotes behind it.
fn is_cut(html: &str) -> bool {
    let mut said = html.trim_end();
    while let Some((before, _)) = said
        .strip_suffix("</a>")
        .and_then(|said| said.rsplit_once("<a "))
    {
        said = before.trim_end();
    }
    said.ends_with('…') || said.ends_with("&hellip;")
}

/// `<blockquote><p>text</p>&mdash; Name (@name) <a href="…">October 28, 2022</a></blockquote>`
fn embedded(answer: &Value) -> SondeResult<Record> {
    let html = str_at(answer, "/html");
    let body = between(html, "<p", "</p>").and_then(|p| p.split_once('>'));
    let (tag, body) = body.unwrap_or_default();
    let lang = between(tag, "lang=\"", "\"").filter(|lang| speaks(lang));
    let mut missing = vec!["likes", "comments", "shares", "views"];
    if is_cut(body) {
        missing.push("text");
    }
    let body = prose(body);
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
            ("lang", lang.into()),
            ("missing", json!(missing)),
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
        if limit == Some(0) {
            match self.alone(id, http).await {
                Ok(post) => return Ok(vec![post]),
                Err(e) if limited(&e) => return Err(e),
                Err(_) => {}
            }
        }
        match self.thread(id, http).await {
            Err(e) if !limited(&e) => {}
            read => return read,
        }
        let post = format!("https://x.com/{who}/status/{id}");
        let query = [("url", post.as_str()), ("omit_script", "1"), ("dnt", "1")];
        let answer = json(http, link("https://publish.x.com/oembed", &query)?).await?;
        Ok(vec![embedded(&answer)?])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use sonde_proto::{Bytes, ChallengeKind, ChallengeVerdict, FetchResponse, HeaderList};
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
    fn a_reply_names_the_post_with_its_account_if_known() {
        let parent = |answer: Value| tweet(&answer).unwrap().fields["parent_url"].clone();
        let mut reply = old("5", "Yes", 2);
        reply["legacy"]["in_reply_to_status_id_str"] = "4".into();
        assert_eq!(parent(reply.clone()), "https://x.com/i/status/4");
        reply["legacy"]["in_reply_to_screen_name"] = "ada".into();
        assert_eq!(parent(reply.clone()), "https://x.com/ada/status/4");
        // As the newer queries have it.
        reply["reply_to_user_results"] = json!({ "result": { "core": { "screen_name": "bob" } } });
        assert_eq!(parent(reply), "https://x.com/bob/status/4");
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
    fn only_the_link_x_adds_itself_is_left_out() {
        let says = |post: &Value| tweet(post).unwrap().text;
        let mut post = old("5", "Read https://t.co/x https://t.co/y", 2);
        assert_eq!(says(&post), "Read https://t.co/x https://t.co/y");
        let picture = json!([{ "media_url_https": "https://m.example/p.jpg" }]);
        post["legacy"]["extended_entities"] = json!({ "media": picture });
        assert_eq!(says(&post), "Read https://t.co/x");
        post["quoted_status_result"] = json!({ "result": old("4", "One", 1) });
        assert!(says(&post).starts_with("Read\n\n> One"));
        // Only the short form of a long text ends with X's own link.
        let mut long = old("5", "Read… https://t.co/y", 2);
        long["legacy"]["extended_entities"] = json!({ "media": picture });
        for (text, want) in [
            ("Read all https://t.co/x", "Read all https://t.co/x"),
            ("Read all https://t.co/y", "Read all"),
        ] {
            long["note_tweet"] = json!({ "note_tweet_results": { "result": { "text": text } } });
            assert_eq!(says(&long), want);
        }
        // Of two links at the end, each one counts by itself.
        long["legacy"]["full_text"] = "Read…https://t.co/y https://t.co/q".into();
        long["quoted_status_result"] = json!({ "result": old("4", "One", 1) });
        long["note_tweet"]["note_tweet_results"]["result"]["text"] =
            "Read https://t.co/x https://t.co/q".into();
        assert!(says(&long).starts_with("Read https://t.co/x\n\n> One"));
        let bio = |text: &str| {
            let about = json!({ "screen_name": "ada", "name": "Ada", "description": text });
            profile(&json!({ "legacy": about })).unwrap().text
        };
        assert_eq!(bio("https://t.co/x"), "https://t.co/x");
    }

    #[test]
    fn media_of_another_post_name_it() {
        const OTHER: &str = "https://x.com/eve/status/3/video/1";
        const OWN: &str = "https://x.com/ada/status/5/photo/1";
        let says = |post: &Value| tweet(post).unwrap().text;
        let shows = |to: Value| {
            let mut post = old("5", "See https://t.co/x https://t.co/y", 2);
            post["media_entities2"] =
                json!([{ "media_url_https": "https://m.example/p.jpg", "expanded_url": to }]);
            post
        };
        for (to, want) in [
            (OWN.into(), "See https://t.co/x"),
            (Value::Null, "See https://t.co/x"),
            ("no address".into(), "See https://t.co/x"),
            ("https://t.co/a".into(), "See https://t.co/x"),
            (
                OTHER.into(),
                "See https://t.co/x https://x.com/eve/status/3/video/1",
            ),
        ] {
            let post = shows(to);
            assert_eq!(says(&post), want);
            assert_eq!(
                tweet(&post).unwrap().fields["media"],
                json!([{ "type": "image", "url": "https://m.example/p.jpg" }])
            );
        }
        // An edited post has a new number, and its pictures may keep the first.
        let mut edited = shows("https://x.com/ada/status/4/photo/1".into());
        let versions = json!({ "edit_tweet_ids": ["4", "5"] });
        for control in [
            versions.clone(),
            json!({ "edit_control_initial": versions }),
        ] {
            edited["edit_control"] = control;
            assert_eq!(says(&edited), "See https://t.co/x");
        }
        // The older queries, with a picture of its own beside the video.
        let mut both = shows(OTHER.into());
        let video = both["media_entities2"][0].take();
        both["media_entities2"] = Value::Null;
        both["legacy"]["extended_entities"] = json!({ "media": [{ "expanded_url": OWN }, video] });
        assert_eq!(says(&both), format!("See https://t.co/x {OTHER}"));
        // An address that is no post is no source.
        both["legacy"]["extended_entities"]["media"][0]["expanded_url"] = "https://t.co/a".into();
        assert_eq!(says(&both), format!("See https://t.co/x {OTHER}"));
        let mut alone = shows(OTHER.into());
        alone["legacy"]["full_text"] = "https://t.co/y".into();
        assert_eq!(says(&alone), OTHER);
        // Who wrote it named the other post already.
        let mut named = shows(OTHER.into());
        for (link, more) in [
            (OTHER, ""),
            ("https://twitter.com/eve/status/3", ""),
            (
                "https://x.com/eve/status/30",
                " https://x.com/eve/status/3/video/1",
            ),
        ] {
            named["url_entities"] = json!([{ "url": "https://t.co/x", "expanded_url": link }]);
            for (before, after) in [
                ("See ", ""),
                ("See (", ")."),
                ("See [it](https://a.example),", ""),
            ] {
                named["legacy"]["full_text"] =
                    format!("{before}https://t.co/x{after} https://t.co/y").into();
                assert_eq!(says(&named), format!("{before}{link}{after}{more}"));
            }
        }
        // The title is that of the words alone, however long they are.
        for words in ["Tea".to_owned(), "a".repeat(99)] {
            let title = |to: &str| {
                let mut post = shows(to.into());
                post["legacy"]["full_text"] = format!("{words} https://t.co/y").into();
                tweet(&post).unwrap().title
            };
            assert_eq!(title(OTHER), format!("Ada: {words}"));
            assert_eq!(title(OWN), title(OTHER));
        }
        // A long text, with X's link as it mostly is not, and without.
        for text in ["See it all", "See it all https://t.co/y"] {
            for (to, want) in [
                (OTHER, format!("See it all {OTHER}")),
                (OWN, "See it all".to_owned()),
            ] {
                let mut long = shows(to.into());
                long["note_tweet"] =
                    json!({ "note_tweet_results": { "result": { "text": text } } });
                assert_eq!(says(&long), want);
            }
        }
        // The link to a quoted post stands before it, and goes as ever.
        let mut quote = old("6", "Look https://t.co/q https://t.co/y", 2);
        quote["quoted_status_result"] = json!({ "result": shows(OTHER.into()) });
        quote["media_entities2"] = shows(OTHER.into())["media_entities2"].take();
        assert_eq!(
            says(&quote),
            format!("Look {OTHER}\n\n> See https://t.co/x {OTHER}\n> https://x.com/ada/status/5")
        );
    }

    #[test]
    fn a_language_is_named_whatever_the_length_of_its_code() {
        for lang in ["en", "ckb", "qu"] {
            let mut post = old("5", "One", 2);
            post["legacy"]["lang"] = lang.into();
            assert_eq!(tweet(&post).unwrap().fields["lang"], lang);
        }
        for none in ["und", "zxx", "qme", "qht", ""] {
            let mut post = old("5", "One", 2);
            post["legacy"]["lang"] = none.into();
            assert!(!tweet(&post).unwrap().fields.contains_key("lang"), "{none}");
        }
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
        assert_eq!(got.fields["lang"], "en");
        assert_eq!(got.published_date.as_deref(), Some("2022-10-28"));
        let counts = json!(["likes", "comments", "shares", "views"]);
        assert_eq!(got.fields["missing"], counts, "it shows none");
        let link = "<a href=\"https://t.co/a\">pic.twitter.com/a</a>";
        for (html, cut) in [
            (format!("A long story and… {link}"), true),
            (format!("A long story …{link} {link}"), true),
            ("A long story and…".to_owned(), true),
            (format!("Wait… what? {link}"), false),
            (link.to_owned(), false),
            (String::new(), false),
        ] {
            assert_eq!(is_cut(&html), cut, "{html}");
            let mut answer = answer.clone();
            answer["html"] = format!("<p lang=\"en\">{html}</p>").into();
            let missing = embedded(&answer).unwrap().fields["missing"].clone();
            let missing = missing.as_array().unwrap().contains(&json!("text"));
            assert_eq!(missing, cut, "{html}");
        }
        assert!(embedded(&json!({ "html": "" })).is_err());
    }

    /// X's answers to the query for a thread and to the one for a single post, which may hang.
    struct Post {
        thread: Value,
        single: Option<Value>,
    }

    #[async_trait]
    impl Fetcher for Post {
        async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
            let url = req.url.to_string();
            let body = if url.contains("activate") {
                json!({ "guest_token": "1" })
            } else if url.contains("TweetDetail") {
                self.thread.clone()
            } else if let Some(single) = &self.single {
                json!({ "data": { "tweet_result_by_rest_id": { "result": single } } })
            } else {
                std::future::pending().await
            };
            Ok(FetchResponse {
                final_url: req.url,
                status: 200,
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

    /// Post 6 of Bob, which begins with `RT @ada:`, read with what X says about it alone.
    async fn read_rt(likes: u32, single: Option<Value>) -> Record {
        let mut thread = new("6", "bob", None, 1_798_212_600_000);
        let own = &mut thread["tweet_results"]["result"];
        own["details"]["full_text"] = "RT @ada: Tea https://x.com/eve/status/8".into();
        own["counts"] = json!({ "favorite_count": likes, "reply_count": 0, "retweet_count": 2 });
        // X's words about the post alone are about the same post.
        let single = single.map(|more| {
            let mut whole = own.clone();
            whole["legacy"] = more;
            whole
        });
        let http = Post { thread, single };
        let url = at("https://x.com/bob/status/6");
        X::default()
            .read(&url, None, &http)
            .await
            .unwrap()
            .remove(0)
    }

    #[tokio::test]
    async fn a_repost_has_the_text_and_counts_of_the_post_x_marks() {
        let mut original = new("5", "ada", None, 0)["tweet_results"]["result"].take();
        // A link to somebody else's post stands behind the text.
        original["details"]["full_text"] = "Tea https://x.com/eve/status/8".into();
        original["counts"]["reply_count"] = "9".into();
        let marked = |id: &str, result: &Value| {
            Some(json!({ "retweeted_status_results": { "rest_id": id, "result": result } }))
        };
        let got = read_rt(0, marked("5", &original)).await;
        assert_eq!(got.url, "https://x.com/bob/status/6");
        assert_eq!(got.published_date.as_deref(), Some("2026-12-25T15:30:00Z"));
        assert_eq!(got.text, "Tea https://x.com/eve/status/8");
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
        assert!(got.cut, "nine replies, none shown");
        // The original is another post than the one named, or cannot be read.
        for single in [marked("4", &original), marked("5", &Value::Null)] {
            let got = read_rt(0, single).await;
            assert_eq!(got.fields["kind"], "repost");
            for unknown in ["likes", "comments", "shares", "views"] {
                assert!(!got.fields.contains_key(unknown), "{unknown}");
            }
            assert!(got.cut);
        }
    }

    /// Counts what is asked for, and refuses the post alone when `spent`.
    struct Alone {
        spent: bool,
        asked: std::sync::Mutex<Vec<&'static str>>,
    }

    #[async_trait]
    impl Fetcher for Alone {
        async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
            let url = req.url.to_string();
            let mut post = new("6", "bob", None, 1_798_212_600_000);
            let (kind, status, body) = if url.contains("activate") {
                ("token", 200, json!({ "guest_token": "1" }))
            } else if url.contains("TweetDetail") {
                ("thread", 200, post)
            } else {
                let result = post["tweet_results"]["result"].take();
                let body = json!({ "data": { "tweet_result_by_rest_id": { "result": result } } });
                ("alone", if self.spent { 429 } else { 200 }, body)
            };
            self.asked.lock().unwrap().push(kind);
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

    #[tokio::test(start_paused = true)]
    async fn a_post_without_replies_is_asked_for_alone_while_x_allows_it() {
        let url = at("https://x.com/bob/status/6");
        for (spent, want) in [
            (false, &["token", "alone", "alone"][..]),
            (true, &["token", "alone", "alone"]),
        ] {
            let http = Alone {
                spent,
                asked: Default::default(),
            };
            let x = X::default();
            for _ in 0..2 {
                let got = x.read(&url, Some(0), &http).await;
                if spent {
                    assert_eq!(got.unwrap_err().code, ErrorCode::RateLimited);
                    continue;
                }
                let got = got.unwrap();
                assert_eq!((got.len(), &*got[0].url), (1, url.as_str()));
                assert_eq!(got[0].fields["likes"], 7);
            }
            assert_eq!(*http.asked.lock().unwrap(), want);
        }
    }

    /// Shows no post, or this thread. Its addresses for one alone, for a thread and for the embed
    /// page have these statuses, and the last may have a wall in front.
    struct Shut {
        status: [u16; 3],
        thread: Option<Value>,
        wall: ChallengeKind,
        asked: std::sync::Mutex<Vec<FetchRequest>>,
    }

    #[async_trait]
    impl Fetcher for Shut {
        async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
            let url = req.url.to_string();
            let embed = url.contains("publish.x.com");
            let thread = self.thread.as_ref().filter(|_| url.contains("TweetDetail"));
            let body = thread.map_or(r#"{"guest_token":"1"}"#.into(), Value::to_string);
            let status = match () {
                () if url.contains("activate") => 200,
                () if embed => self.status[2],
                () if url.contains("TweetDetail") => self.status[1],
                () => self.status[0],
            };
            self.asked.lock().unwrap().push(req);
            Ok(FetchResponse {
                final_url: at(&url),
                status,
                headers: [("retry-after", "77")].into_iter().collect(),
                body: body.into(),
                truncated: false,
                redirects: Vec::new(),
                challenge: ChallengeVerdict {
                    kind: if embed {
                        self.wall
                    } else {
                        ChallengeKind::None
                    },
                    ..ChallengeVerdict::default()
                },
                elapsed_ms: 0,
            })
        }
        fn classify(&self, _: u16, _: &HeaderList, _: &[u8]) -> ChallengeVerdict {
            ChallengeVerdict::default()
        }
    }

    #[tokio::test]
    async fn no_address_is_asked_after_one_that_has_enough() {
        use ErrorCode::{ChallengeBlocked, RateLimited, UpstreamFailed};
        let (open, wall) = (ChallengeKind::None, ChallengeKind::CloudflareTurnstile);
        // The guest token is asked for first.
        for (status, wall, want, asked) in [
            ([429, 200, 200], open, RateLimited, 2),
            ([200, 429, 200], open, RateLimited, 3),
            ([200, 200, 429], open, RateLimited, 4),
            ([200, 200, 403], open, UpstreamFailed, 4),
            ([200, 200, 503], open, UpstreamFailed, 4),
            ([200, 200, 403], wall, ChallengeBlocked, 4),
        ] {
            let http = Shut {
                status,
                thread: None,
                wall,
                asked: Default::default(),
            };
            let url = at("https://x.com/bob/status/6");
            let got = X::default().read(&url, Some(0), &http).await.unwrap_err();
            assert_eq!(got.code, want, "{status:?}");
            let wait = (want == RateLimited).then_some(77_000);
            assert_eq!(got.retry_after_ms, wait, "{status:?}");
            let all = http.asked.lock().unwrap();
            assert_eq!(all.len(), asked, "{status:?}");
            if let Some(embed) = all.get(3) {
                assert_eq!(embed.url.host_str(), Some("publish.x.com"));
                // Other refusals are left to the fetcher and its proxies, and so are redirects.
                let usual = FetchRequest::new(embed.url.clone());
                assert_eq!(embed.max_redirects, usual.max_redirects);
                assert_eq!((embed.by_key, embed.method), (false, HttpMethod::Get));
            }
        }
    }

    #[tokio::test]
    async fn a_thread_that_was_read_is_kept_and_says_what_it_lacks() {
        let mut thread = new("6", "bob", None, 1_798_212_600_000);
        let own = &mut thread["tweet_results"]["result"];
        own["details"]["full_text"] = "RT @ada: Tea".into();
        own["counts"] = json!({ "favorite_count": 0, "reply_count": 0, "retweet_count": 2 });
        let http = Shut {
            status: [429, 200, 200],
            thread: Some(thread),
            wall: ChallengeKind::None,
            asked: Default::default(),
        };
        let url = at("https://x.com/bob/status/6");
        let got = X::default().read(&url, None, &http).await.unwrap();
        assert_eq!(
            (got.len(), &*got[0].text, got[0].cut),
            (1, "RT @ada: Tea", true)
        );
        let missing = json!(["likes", "comments", "shares", "views", "kind"]);
        assert_eq!(got[0].fields["missing"], missing);
        let asked = http.asked.lock().unwrap().len();
        assert_eq!(asked, 3, "the token, the thread and the post alone");
    }

    #[tokio::test(start_paused = true)]
    async fn typed_letters_make_no_repost() {
        let got = read_rt(3, Some(json!({}))).await;
        assert_eq!(got.fields["kind"], "post");
        assert_eq!(got.fields["likes"], 3);
        assert!(!got.fields.contains_key("missing"));
        // Without an answer in time nobody knows, and what was read is kept.
        let got = read_rt(3, None).await;
        assert!(got.text.starts_with("RT @ada: Tea") && got.cut);
        assert_eq!(got.fields["missing"], json!(["kind"]));
        assert!(!got.fields.contains_key("kind"));
        assert_eq!(got.fields["likes"], 3);
        assert_eq!(got.fields["shares"], 2);
        let got = read_rt(0, None).await;
        let missing = json!(["likes", "comments", "shares", "views", "kind"]);
        assert_eq!(got.fields["missing"], missing);
        assert!(!got.fields.contains_key("shares"));
    }

    #[test]
    fn counts_written_as_text_are_numbers() {
        let mut post = new("1", "ada", None, 0);
        let mut read = |replies: Value| {
            post["tweet_results"]["result"]["counts"]["reply_count"] = replies;
            thread(&post, "1").unwrap().remove(0)
        };
        let got = read(json!("9"));
        assert_eq!(got.fields["comments"], json!(9));
        assert!(got.cut);
        assert!(!read(json!("0")).cut);
        let got = read(json!("many"));
        assert!(got.cut && !got.fields.contains_key("comments"));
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

    /// The cursor of the second page, in the address of the query.
    const SECOND: &str = "cursor%22%3A%221%22";

    /// An account whose list has `pages` pages, or only popular posts when there are none.
    struct Site {
        pages: u8,
        /// Part of the queries that are refused, and of those that fail.
        refused: &'static str,
        down: &'static str,
        total: Option<u32>,
        tokens: AtomicU32,
        /// How often the list was asked for.
        lists: AtomicU32,
    }

    impl Site {
        fn of(pages: u8) -> Self {
            Self {
                pages,
                refused: "none",
                down: "none",
                total: Some(500),
                tokens: AtomicU32::new(0),
                lists: AtomicU32::new(0),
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
                self.lists
                    .fetch_add(url.contains("UserTweets").into(), Relaxed);
                status = 429;
            } else if url.contains(self.down) {
                status = 503;
            } else if url.contains("UserByScreenName") {
                body = json!({ "data": { "user": { "result": { "rest_id": "1", "legacy": {
                    "screen_name": "ada", "name": "Ada", "statuses_count": self.total } } } } });
            } else if url.contains("UserOriginalsTimeline") {
                body = new("70", "ada", None, 1_798_212_600_000);
            } else {
                self.lists.fetch_add(1, Relaxed);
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
        assert_eq!(ids(&got), ["70", "0", "1", "2"]);
        assert!(!got[0].cut);
        assert_eq!(got[0].fields["missing"], json!(["replies to others"]));
        assert_eq!(ids(&read(4, None).await), ["70", "0"]);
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

    #[tokio::test]
    async fn no_page_is_asked_for_after_a_429() {
        for (refused, limit, asked, len, lacks, missing) in [
            (
                "UserOriginalsTimeline",
                3,
                1,
                2,
                true,
                json!(["newest posts", "older posts", "replies to others"]),
            ),
            (
                SECOND,
                3,
                2,
                3,
                true,
                json!(["older posts", "replies to others"]),
            ),
            // Nothing more was wanted.
            (
                "UserOriginalsTimeline",
                1,
                1,
                2,
                false,
                json!(["newest posts", "replies to others"]),
            ),
        ] {
            let site = Site {
                refused,
                ..Site::of(4)
            };
            let got = site.read(Some(limit)).await;
            assert_eq!(site.lists.load(Relaxed), asked, "{refused} {limit}");
            assert_eq!((got.len(), got[0].cut), (len, lacks), "{refused} {limit}");
            assert_eq!(got[0].fields["missing"], missing, "{refused} {limit}");
        }
        // Another failure of the second list is no reason to stop.
        let site = Site {
            down: "UserOriginalsTimeline",
            ..Site::of(4)
        };
        assert_eq!(site.read(Some(3)).await.len(), 4);
    }

    #[tokio::test]
    async fn too_many_requests_are_told_before_any_other_failure() {
        use ErrorCode::{RateLimited, UpstreamFailed};
        let url = at("https://x.com/ada");
        let (list, newest, both) = ("UserTweets", "UserOriginalsTimeline", "count%22%3A40");
        for (refused, down, want) in [
            (newest, list, RateLimited),
            (list, newest, RateLimited),
            (both, "none", RateLimited),
            ("none", both, UpstreamFailed),
        ] {
            let site = Site {
                refused,
                down,
                ..Site::of(1)
            };
            let got = X::default().read(&url, None, &site).await;
            assert_eq!(got.unwrap_err().code, want, "{refused} {down}");
        }
    }

    #[tokio::test]
    async fn paginated_profile_merges_originals_timeline_and_reports_refusal() {
        struct MockX {
            private: bool,
            fail_newest: bool,
            order: std::sync::Mutex<Vec<&'static str>>,
        }
        #[async_trait]
        impl Fetcher for MockX {
            async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
                let url = req.url.to_string();
                let (status, body) = if url.contains("activate") {
                    (200, json!({ "guest_token": "1" }))
                } else if url.contains("UserByScreenName") {
                    self.order.lock().unwrap().push("user");
                    (
                        200,
                        json!({ "data": { "user": { "result": { "rest_id": "1", "legacy": {
                            "screen_name": "ada", "name": "Ada", "statuses_count": 50,
                            "protected": self.private } } } } }),
                    )
                } else if url.contains("UserOriginalsTimeline") {
                    self.order.lock().unwrap().push("newest");
                    if self.fail_newest {
                        (429, Value::Null)
                    } else {
                        // Contains unique post "70" AND duplicate post "0" also in UserTweets.
                        (
                            200,
                            json!([
                                new("70", "ada", None, 1_798_212_600_000),
                                new("0", "ada", None, 1_666_260_000_000)
                            ]),
                        )
                    }
                } else {
                    self.order.lock().unwrap().push("posts");
                    (
                        200,
                        json!([
                            { "tweet_results": { "result": old("0", "Hi", 20) } },
                            { "cursorType": "Bottom", "value": "1" }
                        ]),
                    )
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

        // Private account: NEWEST must never be requested before or after USER.
        let private_site = MockX {
            private: true,
            fail_newest: true,
            order: Default::default(),
        };
        let got = X::default()
            .read(&at("https://x.com/ada"), Some(20), &private_site)
            .await
            .unwrap();
        assert_eq!((got.len(), got[0].cut), (1, true));
        assert_eq!(*private_site.order.lock().unwrap(), ["user"]);

        // Paginated account merges unique post "70" from NEWEST and deduplicates shared post "0".
        let merged = MockX {
            private: false,
            fail_newest: false,
            order: Default::default(),
        };
        let got = X::default()
            .read(&at("https://x.com/ada"), None, &merged)
            .await
            .unwrap();
        assert_eq!(merged.order.lock().unwrap()[0], "user");
        let ids: Vec<_> = got[1..]
            .iter()
            .map(|r| r.url.rsplit('/').next().unwrap())
            .collect();
        assert_eq!(ids, ["70", "0"]);
        assert_eq!(got[0].fields["missing"], json!(["replies to others"]));

        // Paginated account where NEWEST fails names "newest posts" in missing.
        let refused = MockX {
            private: false,
            fail_newest: true,
            order: Default::default(),
        };
        let got = X::default()
            .read(&at("https://x.com/ada"), None, &refused)
            .await
            .unwrap();
        assert_eq!(
            got[0].fields["missing"],
            json!(["newest posts", "replies to others"])
        );
    }

    #[tokio::test]
    async fn pagination_continues_when_page_posts_overlap_originals_timeline() {
        enum Page2 {
            Next,
            FailPage3,
            RepeatCursor,
            RepeatPostA,
            EmptyRepeatCursor,
            Empty,
        }
        struct OverlapSite {
            mode: Page2,
            page_calls: AtomicU32,
        }
        #[async_trait]
        impl Fetcher for OverlapSite {
            async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
                let url = req.url.to_string();
                let vars = req.url.query_pairs().find(|(k, _)| k == "variables");
                let vars: Value =
                    serde_json::from_str(&vars.map_or("{}".into(), |(_, v)| v)).unwrap();
                let (status, body) = if url.contains("activate") {
                    (200, json!({ "guest_token": "1" }))
                } else if url.contains("UserByScreenName") {
                    (
                        200,
                        json!({ "data": { "user": { "result": { "rest_id": "1", "legacy": {
                            "screen_name": "ada", "name": "Ada", "statuses_count": 4 } } } } }),
                    )
                } else if url.contains("UserOriginalsTimeline") {
                    // Originals has post B (Dec 19 2026 10:00Z, also returned on UserTweets page 2).
                    (200, json!([new("B", "ada", None, 1_797_674_400_000)]))
                } else {
                    self.page_calls.fetch_add(1, Relaxed);
                    match (vars["cursor"].as_str(), &self.mode) {
                        (None, _) => (
                            200,
                            json!([
                                { "tweet_results": { "result": old("A", "post A", 20) } },
                                { "cursorType": "Bottom", "value": "c1" }
                            ]),
                        ),
                        (Some("c1"), Page2::Empty) => (200, json!([])),
                        (Some("c1"), Page2::EmptyRepeatCursor) => {
                            (200, json!([{ "cursorType": "Bottom", "value": "c1" }]))
                        }
                        (Some("c1"), Page2::RepeatPostA) => (
                            200,
                            json!([
                                { "tweet_results": { "result": old("A", "post A", 20) } },
                                { "cursorType": "Bottom", "value": "c1" }
                            ]),
                        ),
                        (Some("c1"), mode) => {
                            let next = if matches!(mode, Page2::RepeatCursor) {
                                "c1"
                            } else {
                                "c2"
                            };
                            (
                                200,
                                json!([
                                    { "tweet_results": { "result": old("B", "post B", 19) } },
                                    { "cursorType": "Bottom", "value": next }
                                ]),
                            )
                        }
                        (Some("c2"), Page2::FailPage3) => (429, Value::Null),
                        (Some("c2"), _) => (
                            200,
                            json!([
                                { "tweet_results": { "result": old("C", "post C", 18) } },
                                { "tweet_results": { "result": old("D", "post D", 17) } },
                                { "cursorType": "Bottom", "value": "c3" }
                            ]),
                        ),
                        (other, _) => panic!("unexpected cursor: {other:?}"),
                    }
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

        let run = |mode| async move {
            let site = OverlapSite {
                mode,
                page_calls: AtomicU32::new(0),
            };
            let got = X::default()
                .read(&at("https://x.com/ada"), Some(4), &site)
                .await
                .unwrap();
            let ids: Vec<String> = got[1..]
                .iter()
                .map(|r| r.url.rsplit('/').next().unwrap().to_owned())
                .collect();
            (got, ids, site.page_calls.load(Relaxed))
        };

        // Page 1 [A] + c1, originals [B], page 2 [B] + c2, page 3 [C, D]: all four must arrive.
        let (got, ids, calls) = run(Page2::Next).await;
        assert_eq!(ids, ["A", "B", "C", "D"]);
        assert!(!got[0].cut);
        assert_eq!(calls, 3);

        // If page 3 fails after page 2 overlapped with originals, "older posts" must be named.
        let (got, ids, calls) = run(Page2::FailPage3).await;
        assert_eq!(ids, ["A", "B"]);
        assert_eq!(calls, 3);
        assert!(got[0].cut);
        assert_eq!(
            got[0].fields["missing"],
            json!(["older posts", "replies to others"])
        );

        // Any repeated cursor (with new posts, already-seen posts, or no usable posts at all)
        // must stop and mark cut / "older posts" while more posts were asked for.
        for mode in [
            Page2::RepeatCursor,
            Page2::RepeatPostA,
            Page2::EmptyRepeatCursor,
        ] {
            let (got, ids, calls) = run(mode).await;
            assert_eq!(ids, ["A", "B"]);
            assert_eq!(calls, 2);
            assert!(got[0].cut);
            assert_eq!(
                got[0].fields["missing"],
                json!(["older posts", "replies to others"])
            );
        }

        // Only a page without any posts and without a repeated cursor ends the timeline cleanly.
        let (got, ids, calls) = run(Page2::Empty).await;
        assert_eq!(ids, ["A", "B"]);
        assert_eq!(calls, 2);
        assert!(!got[0].cut);
        assert_eq!(got[0].fields["missing"], json!(["replies to others"]));
    }

    #[tokio::test]
    async fn timeline_count_decides_pagination_not_merged_count() {
        // Page 1 returns 19 usable posts (Dec 25..7) + cursor c1.
        // Originals returns 1 older original (Dec 1).
        // Page 2 returns 1 newer repost (Dec 6, newer than the older original!).
        // With limit=20, the reader must still fetch page 2 so the newest 20 include the repost
        // rather than stopping at 19+1=20 merged posts and returning the older original with cut=false.
        struct NineteenPlusOldOriginal {
            page_calls: AtomicU32,
        }
        #[async_trait]
        impl Fetcher for NineteenPlusOldOriginal {
            async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
                let url = req.url.to_string();
                let vars = req.url.query_pairs().find(|(k, _)| k == "variables");
                let vars: Value =
                    serde_json::from_str(&vars.map_or("{}".into(), |(_, v)| v)).unwrap();
                let (status, body) = if url.contains("activate") {
                    (200, json!({ "guest_token": "1" }))
                } else if url.contains("UserByScreenName") {
                    (
                        200,
                        json!({ "data": { "user": { "result": { "rest_id": "1", "legacy": {
                            "screen_name": "ada", "name": "Ada", "statuses_count": 30 } } } } }),
                    )
                } else if url.contains("UserOriginalsTimeline") {
                    // Dec 01 2026 10:00:00 UTC (older than every post on page 1 and page 2).
                    (
                        200,
                        json!([new("orig_old", "ada", None, 1_796_119_200_000)]),
                    )
                } else {
                    self.page_calls.fetch_add(1, Relaxed);
                    match vars["cursor"].as_str() {
                        None => {
                            let mut items: Vec<Value> = (0u8..19)
                                .map(|i| {
                                    json!({ "tweet_results": { "result": old(
                                        &format!("p{i:02}"),
                                        "post",
                                        25 - i,
                                    ) } })
                                })
                                .collect();
                            items.push(json!({ "cursorType": "Bottom", "value": "c1" }));
                            (200, Value::Array(items))
                        }
                        Some("c1") => (
                            200,
                            json!([
                                { "tweet_results": { "result": old("rt_newer", "RT @bob: hi", 6) } },
                                { "cursorType": "Bottom", "value": "c2" }
                            ]),
                        ),
                        other => panic!("unexpected cursor: {other:?}"),
                    }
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

        let site = NineteenPlusOldOriginal {
            page_calls: AtomicU32::new(0),
        };
        let got = X::default()
            .read(&at("https://x.com/ada"), Some(20), &site)
            .await
            .unwrap();
        assert_eq!(site.page_calls.load(Relaxed), 2, "must fetch page 2");
        let ids: Vec<_> = got[1..]
            .iter()
            .map(|r| r.url.rsplit('/').next().unwrap())
            .collect();
        let top20 = &ids[..20];
        assert!(
            top20.contains(&"rt_newer"),
            "newest 20 must include the newer repost from page 2: {top20:?}"
        );
        assert!(
            !top20.contains(&"orig_old"),
            "older original must not displace the newer repost in the newest 20: {top20:?}"
        );
        assert!(!got[0].cut);
    }

    #[tokio::test]
    async fn timeline_copy_wins_over_originals_copy_on_later_page() {
        struct RicherPage2;
        #[async_trait]
        impl Fetcher for RicherPage2 {
            async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
                let url = req.url.to_string();
                let vars = req.url.query_pairs().find(|(k, _)| k == "variables");
                let vars: Value =
                    serde_json::from_str(&vars.map_or("{}".into(), |(_, v)| v)).unwrap();
                let (status, body) = if url.contains("activate") {
                    (200, json!({ "guest_token": "1" }))
                } else if url.contains("UserByScreenName") {
                    (
                        200,
                        json!({ "data": { "user": { "result": { "rest_id": "1", "legacy": {
                            "screen_name": "ada", "name": "Ada", "statuses_count": 3 } } } } }),
                    )
                } else if url.contains("UserOriginalsTimeline") {
                    // Originals has post B without its video attachment.
                    (200, json!([new("B", "ada", None, 1_797_674_400_000)]))
                } else {
                    match vars["cursor"].as_str() {
                        None => (
                            200,
                            json!([
                                { "tweet_results": { "result": old("A", "post A", 20) } },
                                { "cursorType": "Bottom", "value": "c1" }
                            ]),
                        ),
                        Some("c1") => {
                            let mut b = old("B", "post B", 19);
                            b["legacy"]["extended_entities"] = json!({
                                "media": [{
                                    "video_info": {
                                        "duration_millis": 12_000,
                                        "variants": [{
                                            "bitrate": 832_000,
                                            "url": "https://video.example/b.mp4"
                                        }]
                                    }
                                }]
                            });
                            (
                                200,
                                json!([
                                    { "tweet_results": { "result": b } },
                                    { "tweet_results": { "result": old("C", "post C", 18) } }
                                ]),
                            )
                        }
                        other => panic!("unexpected cursor: {other:?}"),
                    }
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

        let got = X::default()
            .read(&at("https://x.com/ada"), Some(3), &RicherPage2)
            .await
            .unwrap();
        let b = got
            .iter()
            .find(|r| r.url.ends_with("/B"))
            .expect("post B present");
        assert_eq!(
            b.fields.get("media"),
            Some(&json!([{ "type": "video", "url": "https://video.example/b.mp4" }])),
            "UserTweets copy with video attachment must win over poorer originals copy"
        );
        assert_eq!(b.fields.get("duration_s"), Some(&json!(12)));
    }

    proptest! {
        #[test]
        fn any_text_is_survived(text in "(https://t.co/|[a&;ü \n]){0,12}") {
            full(&text, &[&json!([{ "url": "https://t.co/a", "expanded_url": "ü" }])], &["https://t.co/", "ü"]);
            since(&text);
        }
    }
}
