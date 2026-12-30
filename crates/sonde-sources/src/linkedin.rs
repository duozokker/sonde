//! Public LinkedIn pages of companies, schools, people and posts. Jobs are in `linkedin_jobs`.
//!
//! Posts and the guest pages of organisations are open to every address. People are not:
//! LinkedIn answers datacenter addresses with status 999, so they need the fallback proxy.

use crate::embedded::{find, headline, host, json_after, number, page, path, send, unix};
use crate::html::text;
use crate::web::{self, between, fields, markdown, plain, text as str_at};
use futures_util::{StreamExt, stream};
use regex::Regex;
use serde_json::{Value, json};
use sonde_proto::{
    ErrorCode, FetchRequest, Fetcher, Record, SearchTopic, SondeError, SondeResult, Source, Url,
    async_trait,
};
use std::{collections::HashSet, sync::LazyLock};

const SITE: &str = "https://www.linkedin.com";
const PER_PAGE: usize = 10;

/// `activity-123` in the address of a post, `urn:li:activity:123` elsewhere.
static URN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(activity|share|ugcPost)(?:-|:|%3A)(\d{15,19})\b").expect("constant pattern")
});
static PICTURE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"feed-images-content__list-item"[^>]*>\s*<img[^>]*?data-delayed-url="([^"]+)""#)
        .expect("constant pattern")
});

pub(crate) struct LinkedIn;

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
    let id: i64 = URN.captures_iter(post).last()?[2].parse().ok()?;
    unix(&((id >> 22) / 1000).into())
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

/// Nothing is written where nobody reacted.
fn tally(card: &str, what: &str) -> Value {
    let said = between(card, &format!("data-num-{what}=\""), "\"");
    said.and_then(number).unwrap_or(0).into()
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
        let l = if l.contains("trk=") { clean(&l) } else { l };
        json!({ "type": "link", "url": l })
    }));
    all.into()
}

/// One post as an organisation's page and the pages after it show it. `owner` is whose page
/// it is, and what others wrote there is reposted.
fn card(card: &str, owner: Option<(&str, &str)>) -> Option<Record> {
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
    let mut said = inside(own, "card__commentary\"", "</p>");
    let (name, home) = owner.unwrap_or((&writer.0, &writer.1));
    let mut original = (!same(home, &writer.1)).then(|| writer.0.clone());
    if let Some(shared) = shared {
        let (name, _) = by(shared).unwrap_or_default();
        let quoted = inside(shared, "feed-reshare-content__commentary\"", "</p>");
        let quoted = quoted.trim().replace('\n', "\n> ");
        let quoted = format!("\n\n> {name}: {quoted}");
        // With words of its own it is a post that quotes another.
        if said.trim().is_empty() {
            original.get_or_insert(name);
        }
        said += &quoted;
    }
    Some(Record {
        topic: SearchTopic::Post,
        title: format!("{name}: {}", headline(&said)),
        published_date: made(between(card, "data-activity-urn=\"", "\"").unwrap_or(&url)),
        url,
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
            ("likes", tally(card, "reactions")),
            ("comments", tally(card, "comments")),
            ("media", media(card)),
        ]),
        ..Record::default()
    })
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
        card(&format!("href=\"{link}\" {shown}"), owner)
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
        Some(Record {
            topic: SearchTopic::Post,
            title: format!("{name}: {}", headline(&said)),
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
                ("likes", tally(link, "reactions")),
                ("comments", tally(link, "comments")),
                ("media", media(link)),
            ]),
            url,
            ..Record::default()
        })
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
    let shown = shown.and_then(|rest| card(&format!("href=\"{url}\" {rest}"), None));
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
        Record {
            topic: SearchTopic::Post,
            title: format!("{name}: {}", headline(body)),
            text: body.to_owned(),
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
        }
    });
    let seconds = str_at(p, "/duration").trim_start_matches("PT");
    own.fields
        .extend(fields([("duration_s", length(seconds).into())]));
    own.url.clone_from(&url);
    own.published_date = time(p).or(own.published_date);
    let homes: Vec<_> = html.split("comment__author").skip(1).collect();
    let all = p["comment"].as_array().into_iter().flatten();
    let comments = all.enumerate().map(|(i, c)| {
        let by = [&c["author"], &c["creator"]].map(|a| str_at(a, "/name"));
        let by = by.into_iter().find(|n| !n.is_empty()).unwrap_or_default();
        let home = homes.get(i).filter(|h| inside(h, "", "</a>").trim() == by);
        let home = home.and_then(|h| between(h, "href=\"", "\"")).map(clean);
        let said = str_at(c, "/text");
        Record {
            topic: SearchTopic::Post,
            title: format!("{by}: {}", headline(said)),
            url: url.clone(),
            text: said.to_owned(),
            published_date: time(c),
            fields: fields([
                ("parent_url", url.as_str().into()),
                ("author", by.into()),
                ("handle", home.as_deref().and_then(handle).into()),
                ("author_url", home.into()),
                ("likes", count(c, "LikeAction")),
            ]),
            ..Record::default()
        }
    });
    let mut out: Vec<_> = std::iter::once(own).chain(comments).collect();
    out[0].cut = p["commentCount"]
        .as_u64()
        .is_some_and(|n| n >= out.len() as u64);
    out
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
    let mut about = str_at(c, "/description").trim().to_owned();
    for (label, name) in [("Specialties", "specialties"), ("Company size", "size")] {
        let said = fact(html, name);
        if !said.is_empty() {
            about += &format!("\n\n{label}: {said}");
        }
    }
    let url = clean(str_at(c, "/url"));
    Record {
        title: plain(str_at(c, "/name")),
        text: about,
        fields: fields([
            ("kind", "company".into()),
            ("handle", handle(&url).into()),
            ("headline", str_at(c, "/slogan").trim().into()),
            ("website", c["sameAs"].clone()),
            ("location", fact(html, "headquarters").into()),
            ("address", place["streetAddress"].clone()),
            ("postal_code", place["postalCode"].clone()),
            ("city", place["addressLocality"].clone()),
            ("country", place["addressCountry"].clone()),
            ("industry", fact(html, "industry").into()),
            ("employees", c["numberOfEmployees"]["value"].clone()),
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
    let mut about = str_at(p, "/description").replace("<br>", "\n");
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
        out[0].cut = !posts.is_empty();
        out.extend(posts);
        return out;
    }
    if let Some(c) = graph.iter().find(|i| is(i, "Organization")) {
        let mut out = vec![organization(c, html)];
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

/// The posts after the ten on the page, as its own script asks for them.
async fn more(html: &str, limit: usize, known: &mut Vec<Record>, http: &dyn Fetcher) {
    let Some(next) = between(html, "\"/organization-guest/api/feedUpdates/", "\"") else {
        return;
    };
    let base = format!("{SITE}/organization-guest/api/feedUpdates/{}", text(next));
    let load = |page: usize| {
        let url = format!("{base}&paginationStart={}", page * PER_PAGE);
        async move {
            let url = web::url(&url)?;
            // One page that got lost must not end the list.
            match self::page(http, url.clone()).await {
                Err(_) => self::page(http, url).await,
                found => found,
            }
        }
    };
    let owner = (known[0].title.clone(), known[0].url.clone());
    let mut seen: HashSet<String> = known.iter().map(|r| r.url.clone()).collect();
    // Some pages hold fewer than ten, and after the ninth there are none.
    let at_once = (limit / PER_PAGE).clamp(1, 4);
    let mut pages = stream::iter(1..=9).map(load).buffered(at_once);
    while known.len() <= limit
        && let Some(html) = pages.next().await
    {
        let Ok(html) = html else {
            // It ends after some 80 posts, however many there are.
            known[0].cut = true;
            return;
        };
        let found = cards(&html, Some((&owner.0, &owner.1)));
        if found.is_empty() {
            return;
        }
        known.extend(found.into_iter().filter(|r| seen.insert(r.url.clone())));
    }
}

async fn read(url: &Url, limit: Option<usize>, http: &dyn Fetcher) -> SondeResult<Vec<Record>> {
    let mut last = SondeError::new(
        ErrorCode::LoginRequired,
        "LinkedIn shows this page only after a login",
    );
    let tries = match target(url) {
        Some(Target::Post(urn)) => {
            let load = |path: &str| web::url(&format!("{SITE}{path}/feed/update/{urn}"));
            // One of two designs, chosen at random, has no card. The one to embed always does.
            let (html, shown) =
                futures_util::join!(page(http, load("")?), page(http, load("/embed")?));
            let shown = shown.unwrap_or_default();
            let mut found = records(&format!("{}{shown}", html.as_deref().unwrap_or_default()));
            let alone = shown.split_once("<article");
            if let (true, Some((_, alone))) = (found.is_empty(), alone) {
                // Now and then that design comes without any data.
                let again = page(http, load("")?).await.unwrap_or_default();
                found = records(&(again + &shown));
                if found.is_empty() {
                    let own = card(&format!("href=\"{SITE}/feed/update/{urn}\" {alone}"), None);
                    found.extend(own.map(|own| Record { cut: true, ..own }));
                }
            }
            return if found.is_empty() {
                Err(html
                    .err()
                    .filter(|e| e.code != ErrorCode::NotFound)
                    .unwrap_or(last))
            } else {
                Ok(found)
            };
        }
        Some(Target::Person(name)) => {
            let mut req = FetchRequest::new(web::url(&format!("{SITE}/in/{name}"))?);
            req.via_fallback = true;
            req.timeout_ms = 8_000;
            let html = send(http, req).await;
            let html = match html {
                Err(e) if e.code == ErrorCode::NotFound => return Err(last),
                html => html?,
            };
            let found = records(&html);
            return if found.is_empty() {
                Err(last)
            } else {
                Ok(found)
            };
        }
        // A school is also known as a company, but not under that address.
        Some(Target::Organization(kind, name)) => vec![
            format!("/organization-guest/{kind}/{name}"),
            format!("/organization-guest/school/{name}"),
            format!("/{kind}/{name}"),
        ],
        None => return Err(SondeError::invalid("not a page LinkedIn shows visitors")),
    };
    // One address without a page proves nothing: it is gone when none of them has one.
    let mut gone = Vec::new();
    let addresses = tries.len();
    for path in tries {
        match page(http, web::url(&format!("{SITE}{path}"))?).await {
            Ok(html) => {
                let mut found = records(&html);
                if !found.is_empty() {
                    if let Some(limit) = limit.filter(|n| *n >= found.len()) {
                        more(&html, limit, &mut found, http).await;
                    }
                    return Ok(found);
                }
            }
            Err(e) if e.code == ErrorCode::NotFound => gone.push(e),
            Err(e) => last = e,
        }
    }
    let sure = gone.len() == addresses;
    Err(gone.pop().filter(|_| sure).unwrap_or(last))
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
        read(url, limit, http).await
    }
    fn parse(&self, _: &Url, html: &str) -> Vec<Record> {
        records(html)
    }
}

#[cfg(test)]
#[path = "linkedin_tests.rs"]
mod tests;
