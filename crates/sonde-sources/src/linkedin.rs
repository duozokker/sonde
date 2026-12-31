//! Public LinkedIn pages of companies, schools, people and posts. Jobs are in `linkedin_jobs`.
//!
//! Posts and the guest pages of organisations are open to every address. People are not:
//! LinkedIn answers datacenter addresses with status 999, so they need the fallback proxy.

use crate::budget::Budget;
use crate::embedded::{find, headline, host, json_after, number, page, path, send, unix};
use crate::html::text;
use crate::linkedin_jobs;
use crate::linkedin_visitor::{Counts, Design, Visitors, counts, whole};
use crate::web::{self, between, fields, markdown, plain, text as str_at};
use futures_util::{StreamExt, stream};
use regex::Regex;
use serde_json::{Value, json};
use sonde_proto::{
    ErrorCode, FetchRequest, Fetcher, Record, SearchTopic, SondeError, SondeResult, Source, Url,
    async_trait,
};
use std::{
    collections::{HashMap, HashSet},
    sync::LazyLock,
    time::Duration,
};

const SITE: &str = "https://www.linkedin.com";
const PER_PAGE: usize = 10;
/// Where an organisation's page gets the posts after its ten.
const NEXT: &str = "/organization-guest/api/feedUpdates/";
/// Posts of a list whose own pages are read at once.
const AT_ONCE: usize = 5;
/// What is read after the page itself ends then, all of it together, so that a slow answer
/// costs only what it would have added. A source has 20 s.
const BUDGET: Duration = Duration::from_secs(12);

/// `activity-123` in the address of a post, `urn:li:activity:123` elsewhere.
static URN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(activity|share|ugcPost)(?:-|:|%3A)(\d{15,19})\b").expect("constant pattern")
});
static PICTURE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"feed-images-content__list-item"[^>]*>\s*<img[^>]*?data-delayed-url="([^"]+)""#)
        .expect("constant pattern")
});

#[derive(Default)]
pub(crate) struct LinkedIn {
    visitors: Visitors,
}

#[derive(Debug, PartialEq)]
enum Target {
    /// `company`, `school` or `showcase`, and its name.
    Organization(String, String),
    Person(String),
    /// `urn:li:activity:123`
    Post(String),
}

fn target(url: &Url) -> Option<Target> {
    let host = host(url);
    // de.linkedin.com and the like are the same site.
    if host != "linkedin.com" && !host.ends_with(".linkedin.com") {
        return None;
    }
    match path(url)[..] {
        [kind @ ("company" | "school" | "showcase"), name]
        | [
            kind @ ("company" | "school" | "showcase"),
            name,
            "about" | "posts",
        ] => Some(Target::Organization(kind.to_owned(), name.to_owned())),
        ["in", name, ..] => Some(Target::Person(name.to_owned())),
        ["posts", post] | ["feed", "update", post] | ["embed", "feed", "update", post] => {
            let urn = URN.captures_iter(post).last()?;
            Some(Target::Post(format!("urn:li:{}:{}", &urn[1], &urn[2])))
        }
        _ => None,
    }
}

/// The number of the post at this address. Its title may have others.
pub(crate) fn number_of(url: &Url) -> Option<String> {
    match target(url)? {
        Target::Post(urn) => urn.rsplit(':').next().map(str::to_owned),
        _ => None,
    }
}

/// The first 41 bits of an id are the milliseconds at which it was made.
fn made(post: &str) -> Option<String> {
    born(&URN.captures_iter(post).last()?[2])
}

fn born(id: &str) -> Option<String> {
    let id: i64 = id.parse().ok()?;
    unix(&((id >> 22) / 1000).into())
}

/// Names what LinkedIn did not show.
fn lacks(record: &mut Record, what: &str) {
    let missing = record.fields.entry("missing").or_insert_with(|| json!([]));
    if let Some(all) = missing.as_array_mut() {
        all.push(what.into());
    }
}

/// Takes back what `lacks` said, once it is known from elsewhere.
fn has(record: &mut Record, what: &str) {
    if let Some(all) = record
        .fields
        .get_mut("missing")
        .and_then(Value::as_array_mut)
    {
        all.retain(|m| m != what);
        if all.is_empty() {
            record.fields.remove("missing");
        }
    }
}

/// The start of a text that ends in `…see more`.
fn preview(said: &str) -> Option<&str> {
    let said = said.trim_end();
    let start = ["see more", "more"]
        .iter()
        .find_map(|m| said.strip_suffix(m))?;
    let start = start.trim_end();
    let start = ["…", "..."].iter().find_map(|m| start.strip_suffix(m))?;
    Some(start.trim_end())
}

/// Without the tracking, and on the main host: the others answer in other languages.
fn clean(link: &str) -> String {
    let link = link.split('?').next().unwrap_or_default();
    match link.split_once(".linkedin.com/") {
        Some((_, rest)) => format!("{SITE}/{rest}"),
        None => link.to_owned(),
    }
}

/// The name of an account in the address of its page or of one of its posts.
fn handle(link: &str) -> Option<&str> {
    let mut parts = link.split_once(".linkedin.com/")?.1.split('/');
    let (kind, name) = (parts.next()?, parts.next()?);
    let name = name.split(['?', '#']).next()?;
    match kind {
        "in" | "company" | "school" | "showcase" => Some(name),
        "posts" => name.split_once('_').map(|(name, _)| name),
        _ => None,
    }
}

/// Whether both are the page of one account. A person and a company may share a name.
fn same(a: &str, b: &str) -> bool {
    let person = |link: &str| link.contains(".linkedin.com/in/");
    handle(a) == handle(b) && person(a) == person(b)
}

fn is(value: &Value, kind: &str) -> bool {
    value["@type"] == kind
}

/// How many `likes`, `comments` or followers, by the name of the schema.org action.
fn count(value: &Value, action: &str) -> Value {
    let all = &value["interactionStatistic"];
    let one = std::slice::from_ref(all);
    let mut all = all.as_array().map_or(one, |a| a).iter();
    let found = all.find(|s| str_at(s, "/interactionType").ends_with(action));
    found.map_or(Value::Null, |s| s["userInteractionCount"].clone())
}

/// What stands in the element that carries `mark`.
fn inside(html: &str, mark: &str, end: &str) -> String {
    let inner = html.split_once(mark).and_then(|(_, rest)| {
        let (_, inner) = rest.split_once('>')?;
        inner.split_once(end)
    });
    inner.map(|(inner, _)| text(inner)).unwrap_or_default()
}

/// How many likes and comments the card names. It leaves out a zero, but only beside the other
/// number: a card without a number in full does not say.
/// `of_original` is a card that shows the numbers of a post that was passed on.
fn tally(post: &mut Record, card: &str, of_original: bool) {
    let said =
        ["reactions", "comments"].map(|what| between(card, &format!("data-num-{what}=\""), "\""));
    let any = said.iter().flatten().any(|said| whole(said).is_some());
    for (key, said) in ["likes", "comments"].into_iter().zip(said) {
        let known = match said {
            Some(said) => whole(said),
            None => any.then_some(0),
        };
        if let Some(known) = known {
            post.fields.insert(of(key, of_original), known.into());
        }
        if of_original || known.is_none() {
            lacks(post, key);
        }
    }
}

/// The name of a number, by whose it is.
fn of(key: &str, of_original: bool) -> String {
    match of_original {
        true => format!("original_{key}"),
        false => key.to_owned(),
    }
}

/// Whether the numbers beside a post are those of the one that it passes on, whose address or
/// author's address it then has. A quote without a word of its own names only an author: it is a
/// post with its own numbers.
fn borrows(post: &Record) -> bool {
    let original = ["original_url", "original_author_url"];
    original.iter().any(|k| post.fields.contains_key(*k))
}

/// The page behind LinkedIn's own redirect, which names it in its query.
fn leads_to(link: &str) -> Option<String> {
    let link = Url::parse(link).ok()?;
    let ours = link.domain()?.ends_with(".linkedin.com") && link.path() == "/redir/redirect";
    let mut query = link.query_pairs().filter(|_| ours);
    let page = query.find(|(key, _)| key == "url")?.1.into_owned();
    (page.starts_with("https://") || page.starts_with("http://")).then_some(page)
}

fn media(card: &str) -> Value {
    let mut all: Vec<Value> = PICTURE
        .captures_iter(card)
        .map(|c| json!({ "type": "image", "url": text(&c[1]) }))
        .collect();
    let clips = between(card, "data-sources=\"", "\"").map(text);
    let clips: Vec<Value> = clips
        .and_then(|c| serde_json::from_str(&c).ok())
        .unwrap_or_default();
    // The best one comes last.
    all.extend(
        clips
            .last()
            .map(|c| json!({ "type": "video", "url": c["src"] })),
    );
    let link = card.split("data-test-id=\"article-content\"").next();
    let link = link.filter(|before| before.len() < card.len());
    let link = link.and_then(|before| between(&before[before.rfind("<a ")?..], "href=\"", "\""));
    all.extend(link.map(|l| {
        let l = text(l);
        // A shared page keeps its query, which may name it.
        let l = match leads_to(&l) {
            Some(page) => page,
            None if l.contains("trk=") => clean(&l),
            None => l,
        };
        json!({ "type": "link", "url": l })
    }));
    all.into()
}

/// One post as an organisation's page and the pages after it show it. `owner` is whose page
/// it is, and what others wrote there is reposted. Without one the card stands on its own page,
/// where a line above it names who passed it on. `full` is the text from elsewhere, for a card
/// with only its start.
fn card(card: &str, owner: Option<(&str, &str)>, full: &str) -> Option<Record> {
    let url = clean(between(card, "href=\"", "\"")?);
    let card = &card[..card.find("social-action-bar").unwrap_or(card.len())];
    let (own, shared) = match card.split_once("data-test-id=\"feed-reshare-content\"") {
        Some((own, shared)) => (own, Some(shared)),
        None => (card, None),
    };
    let by = |part: &str| {
        let link = &part[..part.find("feed-actor-name")?];
        let link = clean(between(&link[link.rfind("href=\"")?..], "href=\"", "?")?);
        Some((
            inside(part, "feed-actor-name\"", "</a>").trim().to_owned(),
            link,
        ))
    };
    let writer = by(own)?;
    let here = between(card, "data-activity-urn=\"", "\"").unwrap_or(&url);
    let tag = card.split('>').next().unwrap_or_default();
    let passed_on = between(tag, "data-featured-activity-urn=\"", "\"").filter(|f| *f != here);
    // Between pages of one owner only the line above the card tells, and the id of the content.
    // That id alone is no sign: a planned post is older than its publication too.
    let header = between(own, "main-feed-activity-card__header", "</p>").unwrap_or_default();
    let reposted = text(header).trim_end().ends_with(" reposted this");
    let content = between(tag, "data-attributed-urn=\"", "\"").filter(|_| reposted);
    let passed_on = passed_on.or(content);
    let words = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let quoted = shared.map(|s| inside(s, "feed-reshare-content__commentary\"", "</p>"));
    let mut said = inside(own, "card__commentary\"", "</p>");
    let mut partly = false;
    if let Some(start) = preview(&said).map(str::to_owned) {
        partly = !words(full).starts_with(&words(&start)) || preview(full).is_some();
        said = if partly { start } else { full.to_owned() };
    }
    // A card of only a video has no place for the text. That of the data may be the quoted one.
    let of_quote = |full: &str| {
        let quoted = quoted.as_deref().map(|q| words(preview(q).unwrap_or(q)));
        // Every text starts with the empty one of a quoted picture.
        quoted.is_some_and(|q| !q.is_empty() && words(full).starts_with(&q))
    };
    if said.trim().is_empty() && !of_quote(full) {
        let start = preview(full);
        partly = start.is_some();
        said = start.unwrap_or(full).to_owned();
    }
    let sharer = passed_on.map(|_| {
        let link = between(header, "href=\"", "\"").map(clean);
        (
            inside(header, "<a ", "</a>").trim().to_owned(),
            link.unwrap_or_default(),
        )
    });
    let shown = sharer.as_ref().unwrap_or(&writer);
    let (name, home) = owner.unwrap_or((&shown.0, &shown.1));
    let mut original = (passed_on.is_some() || !same(home, &writer.1)).then(|| writer.0.clone());
    let original_home = original.is_some().then(|| writer.1.clone());
    if let (Some(shared), Some(quoted)) = (shared, &quoted) {
        let (name, _) = by(shared).unwrap_or_default();
        let start = preview(quoted);
        partly |= start.is_some();
        let quoted = start.unwrap_or(quoted).trim().replace('\n', "\n> ");
        let quoted = format!("\n\n> {name}: {quoted}");
        // With words of its own it is a post that quotes another.
        if said.trim().is_empty() {
            original.get_or_insert(name);
        }
        said += &quoted;
    }
    let mut post = Record {
        topic: SearchTopic::Post,
        title: format!("{name}: {}", headline(&said)),
        published_date: made(here),
        url: url.clone(),
        text: said.trim().to_owned(),
        fields: fields([
            (
                "kind",
                if original.is_some() { "repost" } else { "post" }.into(),
            ),
            ("author", name.into()),
            ("author_url", home.into()),
            ("handle", handle(home).into()),
            ("original_author", original.into()),
            ("original_author_url", original_home.into()),
            (
                "original_url",
                passed_on.map(|p| format!("{SITE}/feed/update/{p}")).into(),
            ),
            ("original_published_date", passed_on.and_then(made).into()),
            ("media", media(card)),
            ("images", images(card).into()),
        ]),
        ..Record::default()
    };
    let of_original = borrows(&post);
    tally(&mut post, card, of_original);
    if name.is_empty() {
        lacks(&mut post, "author");
    }
    if partly {
        lacks(&mut post, "text");
    }
    Some(post)
}

/// How many pictures a post has when the page shows only the first of them, with `+3` on the last.
fn images(card: &str) -> Option<u64> {
    let more = inside(card, "feed-images-content__overlay\"", "</");
    let more: u64 = more.trim().strip_prefix('+')?.parse().ok()?;
    more.checked_add(PICTURE.captures_iter(card).count() as u64)
}

/// What else LinkedIn calls a post, by the number in its address: the content, and the original.
type Names = HashMap<String, Vec<String>>;

fn names(html: &str) -> Names {
    let cards = html.split("<article").skip(1);
    let cards = cards.filter_map(|card| {
        let tag = card.split('>').next()?;
        let named = |what: &str| between(tag, &format!("data-{what}-urn=\""), "\"");
        let id = named("activity")?.rsplit(':').next()?.to_owned();
        let other = ["featured-activity", "attributed"].into_iter();
        Some((id, other.filter_map(named).map(str::to_owned).collect()))
    });
    cards.collect()
}

fn cards(html: &str, owner: Option<(&str, &str)>) -> Vec<Record> {
    let mut at = 0;
    let parts = html.split("<article").map(|part| {
        let start = at;
        at += part.len() + "<article".len();
        (start, part)
    });
    // Only a whole card carries this, not a post quoted in one.
    let whole = |part: &str| {
        let tag = part.split('>').next();
        tag.is_some_and(|tag| tag.contains("data-id=\"main-feed-card\""))
    };
    let starts = parts.skip(1).filter(|(_, part)| whole(part));
    let starts: Vec<_> = starts.map(|(at, _)| at - "<article".len()).collect();
    let ends = starts.iter().skip(1).copied().chain([html.len()]);
    let mut last = 0;
    let read = starts.iter().zip(ends).filter_map(|(&start, end)| {
        let (before, shown) = (&html[last..start], &html[start..end]);
        last = start;
        // The link lies over the card. Some posts that others wrote have none.
        let before = before.rsplit("</article>").next();
        let link = before.and_then(|b| b.split_once("main-feed-card__overlay-link"));
        let link = link.and_then(|(_, link)| between(link, "href=\"", "\""));
        let link = link.map(str::to_owned).or_else(|| {
            let post = between(shown, "data-activity-urn=\"", "\"")?;
            Some(format!("{SITE}/feed/update/{post}"))
        })?;
        card(&format!("href=\"{link}\" {shown}"), owner, "")
    });
    read.collect()
}

/// What a person wrote or shared. The page also lists what they liked, which is left out.
fn activity(html: &str, name: &str, home: &str) -> Vec<Record> {
    let cards = html
        .split("profile-feed-activity-card__ellipsis-menu")
        .skip(1);
    let read = cards.filter_map(|card| {
        let link = card.split_once("base-card__full-link")?.1;
        let did = inside(link, "<span", "</span>");
        let shown = ["posted", "shared", "reposted"];
        if !shown.iter().any(|d| did.contains(&format!(" {d} this"))) {
            return None;
        }
        let url = clean(between(link, "href=\"", "\"")?);
        let said = inside(link, "data-see-more-link=\"", "</div>");
        // Another account's name in the address: they passed it on as it was.
        let original = handle(&url).filter(|h| Some(*h) != handle(home));
        let link = &link[..link.find("social-action-bar").unwrap_or(link.len())];
        let start = preview(&said).or_else(|| said.trim_end().strip_suffix('…'));
        let partly = start.is_some();
        let said = start.unwrap_or(&said);
        let mut post = Record {
            topic: SearchTopic::Post,
            title: format!("{name}: {}", headline(said)),
            published_date: made(&url),
            text: said.trim().to_owned(),
            fields: fields([
                (
                    "kind",
                    if original.is_some() { "repost" } else { "post" }.into(),
                ),
                ("author", name.into()),
                ("author_url", home.into()),
                ("handle", handle(home).into()),
                ("original_author", original.into()),
                ("original_url", original.map(|_| url.as_str()).into()),
                ("media", media(link)),
            ]),
            url,
            ..Record::default()
        };
        let of_original = borrows(&post);
        tally(&mut post, link, of_original);
        if partly {
            lacks(&mut post, "text");
        }
        Some(post)
    });
    read.collect()
}

fn article(a: &Value) -> Record {
    let author = str_at(a, "/author/name");
    Record {
        topic: SearchTopic::Post,
        title: format!("{author}: {}", str_at(a, "/headline")),
        url: str_at(a, "/url").to_owned(),
        text: str_at(a, "/headline").to_owned(),
        published_date: time(a),
        fields: fields([
            ("kind", "article".into()),
            ("author", author.into()),
            ("author_url", a["author"]["url"].clone()),
            ("likes", count(a, "LikeAction")),
        ]),
        ..Record::default()
    }
}

/// `2026-10-21T20:41:14.000+00:00` without the fractions.
fn time(value: &Value) -> Option<String> {
    let said = value["datePublished"].as_str()?;
    Some(format!("{}Z", said.get(..19)?))
}

/// The post itself, then the comments that visitors see.
fn post(p: &Value, html: &str) -> Vec<Record> {
    // A video names its author differently.
    let author = ["author", "creator"].map(|k| &p[k]);
    let author = author
        .into_iter()
        .find(|a| a.is_object())
        .unwrap_or(&Value::Null);
    let name = str_at(author, "/name");
    let body = ["/articleBody", "/text", "/description", "/headline"].map(|k| str_at(p, k));
    let body = body.into_iter().find(|t| !t.is_empty()).unwrap_or_default();
    let url = ["/@id", "/mainEntityOfPage", "/url"].map(|k| str_at(p, k));
    let url = clean(url.into_iter().find(|u| !u.is_empty()).unwrap_or_default());
    let home = clean(str_at(author, "/url"));
    // The card shows the pictures and a quoted post too.
    let shown = html.split_once("<article").map(|(_, rest)| rest);
    let shown = shown.and_then(|rest| card(&format!("href=\"{url}\" {rest}"), None, body));
    let mut own = shown.unwrap_or_else(|| {
        let link = |key: &str, kind: &str| {
            let url = [&p[key]["url"], &p[key]]
                .into_iter()
                .find_map(Value::as_str);
            url.map(|url| json!({ "type": kind, "url": url }))
        };
        let media: Vec<_> = [link("image", "image"), link("contentUrl", "video")]
            .into_iter()
            .flatten()
            .collect();
        let start = preview(body);
        let mut post = Record {
            topic: SearchTopic::Post,
            title: format!("{name}: {}", headline(body)),
            text: start.unwrap_or(body).to_owned(),
            fields: fields([
                ("kind", "post".into()),
                ("author", name.into()),
                ("author_url", home.as_str().into()),
                ("handle", handle(&home).into()),
                ("likes", count(p, "LikeAction")),
                ("comments", p["commentCount"].clone()),
                ("media", media.into()),
            ]),
            ..Record::default()
        };
        if start.is_some() {
            lacks(&mut post, "text");
        }
        post
    });
    let seconds = str_at(p, "/duration").trim_start_matches("PT");
    own.fields
        .extend(fields([("duration_s", length(seconds).into())]));
    own.url.clone_from(&url);
    // The card may leave a number out or be older than the data.
    let of_original = borrows(&own);
    for (key, known) in [
        ("likes", count(p, "LikeAction")),
        ("comments", p["commentCount"].clone()),
    ] {
        let name = of(key, of_original);
        let shown = own.fields.get(&name).and_then(Value::as_u64);
        if known.as_u64() > shown {
            own.fields.insert(name, known);
            if !of_original {
                has(&mut own, key);
            }
        }
    }
    // The data of a repost may be that of the original, its number is its own.
    own.published_date = match of_original {
        true => own.published_date.or_else(|| time(p)),
        false => time(p).or(own.published_date),
    };
    let homes = comment_cards(html);
    let all = p["comment"].as_array().map(Vec::as_slice);
    let all = all.unwrap_or_default();
    let author = |c: &Value| {
        let by = [&c["author"], &c["creator"]].map(|a| str_at(a, "/name").to_owned());
        by.into_iter().find(|n| !n.is_empty()).unwrap_or_default()
    };
    // Two people may have one name. Then the second of the comment tells them apart, or nothing.
    let alone = |by: &str, at: Option<&str>| {
        let same =
            |c: &&Value| author(c) == by && at.is_none_or(|at| time(c).as_deref() == Some(at));
        all.iter().filter(same).count() == 1
    };
    let card_of = |by: &str, at: Option<&str>| {
        let made = |h: &&Comment| h.id.as_deref().and_then(born);
        let same = |h: &&Comment| h.by == by && at.is_none_or(|at| made(h).as_deref() == Some(at));
        let mut same = homes.iter().filter(same);
        same.next()
            .filter(|_| alone(by, at) && same.next().is_none())
    };
    let comments = all.iter().map(|c| {
        let (by, at) = (author(c), time(c));
        let home = at.as_deref().and_then(|at| card_of(&by, Some(at)));
        // The name alone is enough only when a time is missing, not when the two differ.
        let timeless = |h: &&Comment| at.is_none() || h.id.as_deref().and_then(born).is_none();
        let home = home.or_else(|| card_of(&by, None).filter(timeless));
        let said = Comment {
            by,
            home: home.and_then(|h| h.home.clone()),
            id: None,
            text: str_at(c, "/text").to_owned(),
            likes: count(c, "LikeAction"),
        };
        let mut said = said.record(&url);
        said.published_date = at;
        said
    });
    let mut out: Vec<_> = std::iter::once(own).chain(comments).collect();
    out[0].cut = lacks_comments(&out);
    out
}

/// Whether the post has more comments than the different ones that follow it.
fn lacks_comments(found: &[Record]) -> bool {
    let told = ["comments", "original_comments"].map(|k| found[0].fields.get(k)?.as_u64());
    let key = |c: &Record| (c.title.clone(), c.published_date.clone(), c.text.clone());
    let read: HashSet<_> = found[1..].iter().map(key).collect();
    told.into_iter().flatten().max() > Some(read.len() as u64)
}

/// A comment as the page shows it.
struct Comment {
    by: String,
    home: Option<String>,
    id: Option<String>,
    text: String,
    likes: Value,
}

impl Comment {
    fn record(self, post: &str) -> Record {
        Record {
            topic: SearchTopic::Post,
            title: format!("{}: {}", self.by, headline(&self.text)),
            url: post.to_owned(),
            text: self.text,
            published_date: self.id.as_deref().and_then(born),
            fields: fields([
                ("parent_url", post.into()),
                ("author", self.by.into()),
                ("handle", self.home.as_deref().and_then(handle).into()),
                ("author_url", self.home.into()),
                ("likes", self.likes),
            ]),
            ..Record::default()
        }
    }
}

fn comment_cards(html: &str) -> Vec<Comment> {
    let cards = html.split("comment__author").skip(1);
    let read = cards.map(|card| {
        let id = between(card, "data-semaphore-content-urn=\"urn:li:comment:(", ")");
        let likes = inside(card, "comment__reactions-count", "</");
        Comment {
            by: inside(card, "", "</a>").trim().to_owned(),
            home: between(card, "href=\"", "\"").map(clean),
            id: id.and_then(|id| Some(id.rsplit_once(',')?.1.to_owned())),
            text: inside(card, "comment__text", "</p>").trim().to_owned(),
            likes: number(&likes).unwrap_or(0).into(),
        }
    });
    read.collect()
}

/// `1H2M33S` in seconds.
fn length(duration: &str) -> Option<u64> {
    let mut parts = duration.split_inclusive(['H', 'M', 'S']);
    let sum = parts.try_fold(0u64, |sum, part| {
        let (value, unit) = part.split_at_checked(part.len().checked_sub(1)?)?;
        let unit = match unit {
            "H" => 3600,
            "M" => 60,
            _ => 1,
        };
        Some(sum + value.parse::<u32>().ok().map(u64::from)? * unit)
    });
    sum.filter(|s| *s > 0)
}

/// `Industry`, `Founded` and the like stand only in the markup.
fn fact(html: &str, name: &str) -> String {
    let row = between(
        html,
        &format!("data-test-id=\"about-us__{name}\""),
        "</div>",
    );
    let value = row.and_then(|r| between(r, "<dd", "</dd>")?.split_once('>'));
    value.map(|(_, v)| markdown(v)).unwrap_or_default()
}

fn organization(c: &Value, html: &str) -> Record {
    let place = &c["address"];
    // "Siemens | 9,697,340 followers on LinkedIn."
    let followers = crate::embedded::meta(html, "og:description");
    let followers = between(&followers, "| ", " followers").and_then(number);
    let country = str_at(place, "/addressCountry");
    let mut seat = fact(html, "headquarters");
    if !seat.is_empty() && !country.is_empty() {
        seat += &format!(", {country}");
    }
    let url = clean(str_at(c, "/url"));
    Record {
        title: plain(str_at(c, "/name")),
        text: str_at(c, "/description").trim().to_owned(),
        fields: fields([
            ("kind", "company".into()),
            ("handle", handle(&url).into()),
            ("headline", str_at(c, "/slogan").trim().into()),
            ("website", c["sameAs"].clone()),
            ("location", seat.into()),
            ("address", place["streetAddress"].clone()),
            ("postal_code", place["postalCode"].clone()),
            ("city", place["addressLocality"].clone()),
            ("country", place["addressCountry"].clone()),
            ("industry", fact(html, "industry").into()),
            ("employees", c["numberOfEmployees"]["value"].clone()),
            ("company_size", fact(html, "size").into()),
            ("specialties", fact(html, "specialties").into()),
            ("founded", fact(html, "foundedOn").into()),
            ("legal_form", fact(html, "organizationType").into()),
            ("followers", followers.into()),
        ]),
        url,
        ..Record::default()
    }
}

fn person(p: &Value, html: &str) -> Record {
    // What visitors may not see is written as `****`.
    let seen = |name: &str| !name.trim_matches(['*', ' ']).is_empty();
    let list = |key: &str| p[key].as_array().cloned().unwrap_or_default();
    let mut about = text(str_at(p, "/description"));
    for (heading, key) in [
        ("Works for", "worksFor"),
        ("Before, at work or school", "alumniOf"),
    ] {
        let known = list(key).into_iter().filter(|o| seen(str_at(o, "/name")));
        let lines = known.map(|o| {
            let since = ["startDate", "endDate"].map(|d| match &o["member"][d] {
                Value::Null => String::new(),
                year => year.to_string().trim_matches('"').to_owned(),
            });
            let since = since.join("–");
            format!("\n- {} {since}", str_at(&o, "/name").trim())
                .trim_end_matches(['–', ' '])
                .to_owned()
        });
        let lines: String = lines.collect();
        if !lines.is_empty() {
            about += &format!("\n\n{heading}:\n{lines}");
        }
    }
    let url = clean(str_at(p, "/url"));
    // Exact up to 500, then only `500+`.
    let known = html.split("not-first-middot").skip(1);
    let known = known.filter_map(|part| part.split("</div>").next());
    let known = known.flat_map(|part| part.split("</span>")).map(text);
    let known = known.filter_map(|said| {
        let (count, _) = said.split_once(" connection")?;
        Some(count.rsplit(char::is_whitespace).next()?.to_owned())
    });
    let connections = known
        .into_iter()
        .find(|c| c.starts_with(|c: char| c.is_ascii_digit()));
    let connections = connections.map(|c| c.parse::<u64>().map_or(json!(c), Value::from));
    let job = str_at(p, "/jobTitle/0");
    let company = str_at(p, "/worksFor/0/name").trim();
    Record {
        title: str_at(p, "/name").to_owned(),
        text: about.trim().to_owned(),
        fields: fields([
            ("kind", "person".into()),
            ("handle", handle(&url).into()),
            (
                "headline",
                plain(&inside(html, "top-card-layout__headline", "</h2>")).into(),
            ),
            ("role", Some(job).filter(|j| seen(j)).into()),
            ("company", Some(company).filter(|c| seen(c)).into()),
            ("location", p["address"]["addressLocality"].clone()),
            ("country", p["address"]["addressCountry"].clone()),
            ("followers", count(p, "FollowAction")),
            ("connections", connections.into()),
            (
                "influencer",
                html.contains("top-card__influencer-icon").into(),
            ),
        ]),
        url,
        ..Record::default()
    }
}

/// First what the page is about, then its posts, newest first, or the comments.
fn records(html: &str) -> Vec<Record> {
    let data = json_after(html, "application/ld+json\"");
    let graph: Vec<&Value> = data
        .iter()
        .flat_map(|d| {
            let graph = find(d, "@graph").into_iter().filter_map(Value::as_array);
            std::iter::once(d).chain(graph.flatten())
        })
        .collect();
    if let Some(p) = graph.iter().find(|i| is(i, "Person")) {
        let mut out = vec![person(p, html)];
        let mut posts = activity(html, &out[0].title, &out[0].url);
        posts.extend(
            graph
                .iter()
                .filter(|i| is(i, "Article"))
                .map(|a| article(a)),
        );
        posts.sort_by(|a, b| b.published_date.cmp(&a.published_date));
        // The address is that of the original, and so was the time.
        for post in posts.iter_mut().filter(|p| p.fields["kind"] == "repost") {
            post.published_date = None;
            lacks(post, "published_date");
        }
        out[0].cut = !posts.is_empty();
        out.extend(posts);
        return out;
    }
    if let Some(c) = graph.iter().find(|i| is(i, "Organization")) {
        let mut out = vec![organization(c, html)];
        out[0].cut = html.contains(NEXT);
        out.extend(cards(html, Some((&out[0].title, &out[0].url))));
        return out;
    }
    let posted = [
        "SocialMediaPosting",
        "VideoObject",
        "DiscussionForumPosting",
    ];
    let own = graph.iter().find(|i| posted.iter().any(|k| is(i, k)));
    own.map(|p| post(p, html)).unwrap_or_default()
}

/// After this nothing else is worth asking: the site has enough, or the time is over.
fn stops(e: &SondeError) -> bool {
    matches!(e.code, ErrorCode::RateLimited | ErrorCode::Timeout)
}

/// The posts after the ten on the page, as its own script asks for them.
async fn more(
    html: &str,
    limit: usize,
    known: &mut Vec<Record>,
    ids: &mut Names,
    budget: &Budget,
    http: &dyn Fetcher,
) {
    let Some(next) = between(html, &format!("\"{NEXT}"), "\"") else {
        return;
    };
    let base = format!("{SITE}{NEXT}{}", text(next));
    let load = |page: usize| {
        let url = format!("{base}&paginationStart={}", page * PER_PAGE);
        async move {
            let url = web::url(&url)?;
            // One page that got lost must not end the list.
            match budget.step(self::page(http, url.clone())).await {
                Err(e) if !stops(&e) => budget.step(self::page(http, url)).await,
                found => found,
            }
        }
    };
    let owner = (known[0].title.clone(), known[0].url.clone());
    let mut seen: HashSet<String> = known.iter().map(|r| r.url.clone()).collect();
    // Some pages hold fewer than ten, and after the ninth there are none.
    let at_once = (limit / PER_PAGE).clamp(1, 4);
    let mut pages = stream::iter(1..=9).map(load).buffered(at_once);
    known[0].cut = false;
    while known.len() <= limit {
        let html = match pages.next().await {
            Some(Ok(html)) => html,
            // It ends after some 80 posts, however many there are.
            end => {
                known[0].cut = true;
                if end.is_some_and(|end| end.is_err_and(|e| stops(&e))) {
                    lacks(&mut known[0], "posts");
                }
                return;
            }
        };
        let found = cards(&html, Some((&owner.0, &owner.1)));
        if found.is_empty() {
            // The end of the list is no page of its own, a login is.
            known[0].cut = html.contains("<html");
            return;
        }
        ids.extend(names(&html));
        known.extend(found.into_iter().filter(|r| seen.insert(r.url.clone())));
    }
}

/// Who passed a post on, from the head of its page. Some cards lack the line that says so.
fn sharer(post: &mut Record, html: &str) {
    if post.fields.contains_key("author") {
        return;
    }
    let address = crate::embedded::meta(html, "og:url");
    let number = |url: &str| Some(URN.captures_iter(url).last()?[2].to_owned());
    // The head of another post, such as the original, names somebody else.
    if number(&address).is_none_or(|n| Some(n) != number(&post.url)) {
        return;
    }
    let title = crate::embedded::meta(html, "og:title");
    let name = title.strip_prefix("See ");
    let name = name.and_then(|t| t.strip_suffix("’s activity on LinkedIn"));
    let Some(name) = name.map(str::trim).filter(|n| !n.is_empty()) else {
        return;
    };
    post.title = format!("{name}: {}", headline(&post.text));
    let known = fields([("author", name.into()), ("handle", handle(&address).into())]);
    post.fields.extend(known);
    has(post, "author");
}

/// What only the rarer design tells of a post.
fn complete(post: &mut Record, counts: &Counts) {
    // The page of a repost counts for the original.
    let repost = borrows(post);
    let key = if repost { "original_shares" } else { "shares" };
    if let Some(shares) = counts.shares {
        post.fields.insert(key.into(), shares.into());
    }
    if repost || counts.shares.is_none() {
        lacks(post, "shares");
    }
    if let Some(live) = &counts.live
        && !post.fields.contains_key("media")
    {
        let video = json!([{"type": "video", "url": live}]);
        post.fields.insert("media".into(), video);
    }
    // The classic page has most pictures 800 wide.
    let media = post.fields.get_mut("media").and_then(Value::as_array_mut);
    for one in media.into_iter().flatten().filter(|m| m["type"] == "image") {
        if let Some(wider) = one["url"].as_str().and_then(|url| counts.wider(url)) {
            one["url"] = wider.into();
        }
    }
}

impl LinkedIn {
    async fn post(
        &self,
        urn: &str,
        budget: &Budget,
        http: &dyn Fetcher,
    ) -> SondeResult<Vec<Record>> {
        let link = format!("{SITE}/feed/update/{urn}");
        let url = web::url(&link)?;
        let classic = async {
            let html = self.visitors.page(&url, Design::Classic, budget, http);
            match budget.step(html).await {
                // The site has enough, so the other design is not waited for either.
                Err(e) if e.code == ErrorCode::RateLimited => Err(e),
                html => Ok(html),
            }
        };
        let app = async {
            Ok(budget
                .step(self.visitors.page(&url, Design::App, budget, http))
                .await)
        };
        let (html, app) = futures_util::try_join!(classic, app)?;
        let mut found = html.as_deref().map(records).unwrap_or_default();
        let shown = html.as_deref().map(comment_cards).unwrap_or_default();
        let ids: Vec<_> = shown
            .iter()
            .filter_map(|c| Some((c.by.clone(), born(c.id.as_ref()?), c.id.clone()?)))
            .collect();
        if found.is_empty() {
            // Some posts, such as those that quote another, come without data.
            let page = match &html {
                Err(e) if e.code == ErrorCode::NotFound => return Err(hidden()),
                Ok(html) if html.contains("<article") => html.clone(),
                _ => {
                    let embed = web::url(&format!("{SITE}/embed/feed/update/{urn}"))?;
                    budget.step(page(http, embed)).await.map_err(unproven)?
                }
            };
            let own = page.split_once("<article");
            let own = own.and_then(|(_, own)| card(&format!("href=\"{link}\" {own}"), None, ""));
            let Some(mut own) = own else {
                return Err(html.err().unwrap_or_else(hidden));
            };
            sharer(&mut own, &page);
            found.push(own);
            found.extend(shown.into_iter().map(|c| c.record(&link)));
            found[0].cut = lacks_comments(&found);
        }
        let id = urn.rsplit(':').next().unwrap_or_default();
        let names = html.as_deref().map(names).unwrap_or_default();
        let names = names.get(id).map(Vec::as_slice).unwrap_or_default();
        let counts = app.map(|app| counts(&app, id, names)).unwrap_or_default();
        complete(&mut found[0], &counts);
        // Two in one second by one person cannot be told apart, neither here nor there.
        let who = |c: &Record| (c.fields.get("author").cloned(), c.published_date.clone());
        let all: Vec<_> = found.iter().skip(1).map(who).collect();
        for comment in found.iter_mut().skip(1) {
            let me = who(comment);
            let alone = all.iter().filter(|c| **c == me).count() == 1;
            let by = comment.fields.get("author").and_then(Value::as_str);
            let mut same = ids
                .iter()
                .filter(|(who, at, _)| Some(&**who) == by && *at == comment.published_date);
            let id = same.next().filter(|_| alone && same.next().is_none());
            match id.and_then(|(_, _, id)| counts.replies.get(id)) {
                Some(&n) => drop(comment.fields.insert("replies".into(), n.into())),
                None => lacks(comment, "replies"),
            }
        }
        Ok(found)
    }

    /// A list does not say how often its posts were passed on, their own pages do.
    async fn shares(
        &self,
        posts: &mut [Record],
        names: &Names,
        budget: &Budget,
        http: &dyn Fetcher,
    ) {
        let urls = posts.iter().map(|post| {
            let urn = URN.captures_iter(&post.url).last()?;
            let page = format!("{SITE}/feed/update/urn:li:{}:{}", &urn[1], &urn[2]);
            Some((web::url(&page).ok()?, urn[2].to_owned()))
        });
        let ask = |of: Option<(Url, String)>| async move {
            let (url, id) = of?;
            let html = self.visitors.page(&url, Design::App, budget, http);
            let html = budget.step(html).await.ok()?;
            let names = names.get(&id).map(Vec::as_slice).unwrap_or_default();
            Some(counts(&html, &id, names))
        };
        let urls: Vec<_> = urls.collect();
        let found = stream::iter(urls).map(ask).buffered(AT_ONCE);
        let found: Vec<_> = found.collect().await;
        for (post, counts) in posts.iter_mut().zip(found) {
            complete(post, &counts.unwrap_or_default());
        }
    }

    async fn list(
        &self,
        page_of: Target,
        limit: Option<usize>,
        budget: &Budget,
        http: &dyn Fetcher,
    ) -> SondeResult<(Vec<Record>, Names)> {
        let (kind, name) = match page_of {
            Target::Person(name) => {
                let mut req = FetchRequest::new(web::url(&format!("{SITE}/in/{name}"))?);
                req.via_fallback = true;
                req.timeout_ms = 8_000;
                let html = budget.step(send(http, req)).await.map_err(unproven)?;
                let found = records(&html);
                let found = (!found.is_empty()).then_some(found).ok_or_else(hidden)?;
                return Ok((found, Names::new()));
            }
            Target::Organization(kind, name) => (kind, name),
            Target::Post(urn) => {
                return Ok((self.post(&urn, budget, http).await?, Names::new()));
            }
        };
        // Visitors see an organisation only under its name, and its jobs know that.
        let name = match name.bytes().all(|b| b.is_ascii_digit()) {
            true => budget
                .step(linkedin_jobs::company(&name, http))
                .await
                .map_err(unproven)?
                .ok_or_else(hidden)?,
            false => name,
        };
        let mut last = hidden();
        // An organisation is gone when none of its addresses has a page.
        let mut gone = Vec::new();
        // A school is also known as a company, but not under that address.
        let other = if kind == "school" {
            "company"
        } else {
            "school"
        };
        let paths = [
            format!("/organization-guest/{kind}/{name}"),
            format!("/organization-guest/{other}/{name}"),
            format!("/{kind}/{name}"),
        ];
        let addresses = paths.len();
        for path in paths {
            let url = web::url(&format!("{SITE}{path}"))?;
            match budget.step(page(http, url)).await {
                Ok(html) => {
                    let mut found = records(&html);
                    if !found.is_empty() {
                        let mut names = names(&html);
                        match limit {
                            Some(limit) if limit >= found.len() => {
                                more(&html, limit, &mut found, &mut names, budget, http).await;
                            }
                            // As many as were asked for.
                            Some(_) => found[0].cut = false,
                            None => {}
                        }
                        return Ok((found, names));
                    }
                }
                Err(e) if e.code == ErrorCode::NotFound => gone.push(e),
                Err(e) if stops(&e) => return Err(e),
                Err(e) => last = e,
            }
        }
        let sure = gone.len() == addresses;
        Err(gone.pop().filter(|_| sure).unwrap_or(last))
    }
}

/// One address without a page does not prove that there is none.
fn unproven(e: SondeError) -> SondeError {
    if e.code == ErrorCode::NotFound {
        hidden()
    } else {
        e
    }
}

fn hidden() -> SondeError {
    SondeError::new(
        ErrorCode::LoginRequired,
        "LinkedIn shows this page only after a login",
    )
}

#[async_trait]
impl Source for LinkedIn {
    fn name(&self) -> &'static str {
        "linkedin"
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
        let Some(target) = target(url) else {
            return Err(SondeError::invalid("not a page LinkedIn shows visitors"));
        };
        let of_post = matches!(target, Target::Post(_));
        let budget = Budget::new(BUDGET);
        let (mut found, names) = self.list(target, limit, &budget, http).await?;
        // One more page per post, so only for those that were asked for.
        if let Some(limit) = limit.filter(|_| !of_post) {
            let asked = found.len().min(limit.saturating_add(1));
            let posts = &mut found[1..asked];
            self.shares(posts, &names, &budget, http).await;
        }
        Ok(found)
    }
    fn parse(&self, _: &Url, html: &str) -> Vec<Record> {
        records(html)
    }
}

#[cfg(test)]
#[path = "linkedin_tests.rs"]
mod tests;
