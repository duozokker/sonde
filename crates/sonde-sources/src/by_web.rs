//! Posts of sites that show visitors no search: web search finds them, the site is read.

use crate::web;
use sonde_proto::{
    DateTime, Record, SearchHit, SearchRequest, SearchResponse, SearchTopic, TimeRange, Url,
};
use std::{cmp::Reverse, collections::HashSet};

/// How result pages show the address of a post, by source. In quotes this finds as much as
/// `site:` does, after which Google's stand-ins refuse an address at the second search.
const SHOWN: [(&str, &str); 3] = [
    ("linkedin", r#""linkedin.com/posts""#),
    ("reddit", r#""reddit.com/r" "comments""#),
    ("x", r#""x.com" "status""#),
];
/// Parts a time window is asked in at once, because each brings a page of its own.
const PARTS: i64 = 10;
/// The engine that shows Google's results.
const GOOGLE: &str = "tonline";
const PER_PAGE: usize = 10;
/// Hits of a question that is not asked in parts.
const MANY: usize = 30;
const DAY: i64 = 86_400;
/// Share of the words of a question that a post has to have. Two of two or three, three of
/// four or five: with less, a third of the posts is about something else.
const ENOUGH: f64 = 0.6;
/// Share of them that its excerpt has to have for the post to be read at all.
const HINT: f64 = 0.33;
/// Words that say nothing about what a post is about.
const EMPTY: [&str; 17] = [
    "and", "con", "das", "del", "der", "die", "for", "from", "für", "how", "las", "los", "that",
    "the", "this", "und", "with",
];

/// The searches that find posts of the source, or `None` when no phrasing for it is known.
/// `now` in Unix seconds.
pub(crate) fn questions(source: &str, req: &SearchRequest, now: i64) -> Option<Vec<SearchRequest>> {
    let (_, shown) = SHOWN.into_iter().find(|(name, _)| *name == source)?;
    let ask = |when: &str, max_results| SearchRequest {
        max_results,
        exclude_domains: req.exclude_domains.clone(),
        topic: SearchTopic::Post,
        ..SearchRequest::new(format!("{} {shown}{when}", req.query))
    };
    // Any time is asked for as such, and in parts of the last year.
    let start = since(req, now);
    let long = now - start.unwrap_or(now - 365 * DAY);
    // Both ends of a part are whole days, so parts shorter than one would be the same.
    let parts = (long / DAY).clamp(1, PARTS);
    let day = |time| web::day(time).unwrap_or_default();
    let part = |i: i64| {
        let after = day(now - long / parts * (i + 1));
        let before = match i {
            0 => String::new(),
            _ => format!(" before:{}", day(now - long / parts * i + DAY)),
        };
        SearchRequest {
            engines: vec![GOOGLE.into()],
            ..ask(&format!(" after:{after}{before}"), PER_PAGE)
        }
    };
    // Every engine may answer the whole, only the best knows days.
    let after = start.map_or_else(String::new, |since| format!(" after:{}", day(since)));
    let mut all = vec![ask(&after, if parts > 1 { PER_PAGE } else { MANY })];
    all.extend((0..parts).filter(|_| parts > 1).map(part));
    // Engines with an index of their own, which know other and newer posts than Google.
    let elsewhere = |engine: &str, site: &str| SearchRequest {
        engines: vec![engine.into()],
        include_domains: vec![site.into()],
        exclude_domains: req.exclude_domains.clone(),
        topic: SearchTopic::Post,
        max_results: 20,
        // To the day, or no question would ever be asked twice.
        published_after: since(req, now)
            .and_then(|since| DateTime::from_timestamp(since - since % DAY, 0)),
        time_range: since(req, now).map(|since| match (now - since) / DAY {
            ..=1 => TimeRange::Day,
            2..=7 => TimeRange::Week,
            8..=31 => TimeRange::Month,
            _ => TimeRange::Year,
        }),
        ..SearchRequest::new(&req.query)
    };
    match source {
        "x" => all.push(elsewhere("yahoo", "x.com")),
        "linkedin" => all.push(elsewhere("parallel", "linkedin.com")),
        _ => {}
    }
    Some(all)
}

/// Whether Google's results are among what was found, even if it had none.
pub(crate) fn from_google(found: &SearchResponse) -> bool {
    found.engines_used.iter().any(|engine| engine == GOOGLE)
}

/// Asked besides Google, and never missed.
pub(crate) fn is_extra(ask: &SearchRequest) -> bool {
    !ask.engines.is_empty() && ask.engines != [GOOGLE]
}

/// The start of the time asked for, in Unix seconds.
pub(crate) fn since(req: &SearchRequest, now: i64) -> Option<i64> {
    let range = req
        .time_range
        .map(|range| now - i64::from(web::days(range)) * DAY);
    range.max(req.published_after.map(|time| time.timestamp()))
}

fn number(url: &Url) -> Option<&str> {
    let mut numbers = url.path().rsplit(|c: char| !c.is_ascii_digit());
    numbers.find(|n| n.len() > 15)
}

/// When a post was written, in Unix seconds: X and LinkedIn count time in the number of a post.
pub(crate) fn written(url: &Url) -> Option<i64> {
    let number: u64 = number(url)?.parse().ok()?;
    let host = url.host_str()?.trim_start_matches("www.");
    let ms = match host {
        "x.com" | "twitter.com" => (number >> 22) + 1_288_834_974_657,
        _ if host.ends_with("linkedin.com") => number >> 22,
        _ => return None,
    };
    i64::try_from(ms / 1_000).ok()
}

/// One list of posts out of several, taking the best of each in turn, without those that are
/// too old. The newest first, or those whose excerpt fits.
pub(crate) fn candidates(
    lists: Vec<Vec<SearchHit>>,
    req: &SearchRequest,
    now: i64,
) -> Vec<(Url, SearchHit)> {
    let since = since(req, now);
    // Excerpts leave out what stands in quotes more often than single words.
    let words = req.query.replace(['"', '“', '”', '„'], " ");
    let ranked = lists
        .into_iter()
        .flat_map(|hits| hits.into_iter().enumerate());
    let mut ranked: Vec<_> = ranked.collect();
    ranked.sort_by_key(|(rank, _)| *rank);
    let mut found = HashSet::new();
    let mut posts: Vec<_> = ranked
        .into_iter()
        .filter_map(|(_, hit)| {
            let url = Url::parse(&hit.url).ok()?;
            let hint = share(&words, &format!("{} {}", hit.title, hit.snippet)) >= HINT;
            let old = written(&url)
                .zip(since)
                .is_some_and(|(at, since)| at < since);
            // `/kim/status/1` and `/kim/status/1/photo/1` are one post.
            let key = number(&url).unwrap_or(url.path()).to_owned();
            (hint && !old && found.insert(key)).then_some((url, hit))
        })
        .collect();
    if req.newest_first {
        posts.sort_by_key(|(url, _)| Reverse(written(url)));
    } else {
        // An excerpt mostly shows whether the post is about the question.
        by_share(&mut posts, |(_, hit)| {
            share(&req.query, &format!("{} {}", hit.title, hit.snippet))
        });
    }
    posts
}

/// The post as its site shows it. One that comes without its time comes without its text too,
/// so what the result page says of both is kept.
pub(crate) fn whole(mut post: Record, found: Record) -> Record {
    if post.published_date.is_none() {
        post.published_date = found.published_date;
        post.text = format!("{}\n\n{}", found.text, post.text);
    }
    post
}

/// Whether a post has enough of the question to be about it.
pub(crate) fn fits(post: &Record, req: &SearchRequest) -> bool {
    share(&req.query, &said(post)) >= ENOUGH
}

/// Puts the posts with all of the question first, or the newest.
pub(crate) fn in_order(posts: &mut [Record], req: &SearchRequest) {
    if req.newest_first {
        posts.sort_by_cached_key(|post| {
            let date = post.published_date.as_deref()?;
            Some(DateTime::parse_from_rfc3339(date).ok()?.timestamp())
        });
        posts.reverse();
    } else {
        by_share(posts, |post| share(&req.query, &said(post)));
    }
}

/// The largest share first; what is equal keeps its order.
fn by_share<T>(list: &mut [T], share: impl Fn(&T) -> f64) {
    list.sort_by_cached_key(|item| Reverse((share(item) * 1e6) as u32));
}

/// Everything about a post that a word of the question can stand in.
fn said(post: &Record) -> String {
    let field = |name| post.fields.get(name).and_then(|v| v.as_str()).unwrap_or("");
    let (author, handle) = (field("author"), field("handle"));
    [&post.title, &post.text, author, handle, field("community")].join(" ")
}

/// Share of the words of the question that the text has in some form. None when it lacks what
/// stands in quotes.
fn share(query: &str, text: &str) -> f64 {
    let text = flat(text);
    let query = query.to_lowercase().replace(['“', '”', '„'], "\"");
    let mut parts = query.split('"');
    let mut words = parts.next().unwrap_or_default().to_owned();
    while let Some(quoted) = parts.next() {
        match parts.next() {
            Some(_) if !text.contains(&flat(quoted)) => return 0.0,
            Some(rest) => words = words + " " + rest,
            // The mark was no quote: `5" pipe`.
            None => words = words + " " + quoted,
        }
    }
    // Two letters are a word only in scripts that need no more.
    let says = |w: &&str| (w.len() > 2) && !EMPTY.contains(w);
    let words: Vec<_> = words
        .split(|c: char| !c.is_alphanumeric())
        .filter(says)
        .collect();
    let has = words.iter().filter(|w| text.contains(stem(w))).count();
    if words.is_empty() {
        1.0
    } else {
        has as f64 / words.len() as f64
    }
}

fn flat(text: &str) -> String {
    let words: Vec<_> = text.split_whitespace().collect();
    words.join(" ").to_lowercase()
}

/// The start of a word that its other forms share.
fn stem(word: &str) -> &str {
    let long = word.chars().count();
    let keep = if long > 4 {
        4.max((long * 3).div_ceil(5))
    } else {
        long
    };
    let end = word
        .char_indices()
        .nth(keep)
        .map_or(word.len(), |(at, _)| at);
    &word[..end]
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    /// 30 December 2026, noon.
    const NOW: i64 = 1_798_632_000;

    fn post(text: &str) -> Record {
        Record {
            text: text.into(),
            ..Record::default()
        }
    }
    fn hits(urls: &[&str]) -> Vec<SearchHit> {
        let hit = |url: &&str| SearchHit {
            url: (*url).to_owned(),
            ..SearchHit::default()
        };
        urls.iter().map(hit).collect()
    }

    #[test]
    fn a_month_is_asked_in_parts() {
        let mut req = SearchRequest::new("cold email");
        let asked = |req: &SearchRequest, source: &str| -> Vec<_> {
            let all = questions(source, req, NOW).unwrap();
            let all = all.into_iter();
            all.map(|ask| ask.query + &ask.engines.concat()).collect()
        };
        let any = asked(&req, "linkedin");
        assert_eq!(any.len(), 12);
        assert_eq!(
            [&any[0], &any[1], &any[11]],
            [
                r#"cold email "linkedin.com/posts""#,
                r#"cold email "linkedin.com/posts" after:2026-11-24tonline"#,
                "cold emailparallel"
            ]
        );
        assert!(questions("tiktok", &req, NOW).is_none());
        req.time_range = Some(TimeRange::Month);
        let month = asked(&req, "reddit");
        assert_eq!(month.len(), 11);
        assert_eq!(
            [&month[0], &month[1], &month[2], &month[10]],
            [
                r#"cold email "reddit.com/r" "comments" after:2026-11-30"#,
                r#"cold email "reddit.com/r" "comments" after:2026-12-27tonline"#,
                r#"cold email "reddit.com/r" "comments" after:2026-12-24 before:2026-12-28tonline"#,
                r#"cold email "reddit.com/r" "comments" after:2026-11-30 before:2026-12-04tonline"#,
            ]
        );
        req.time_range = Some(TimeRange::Day);
        assert_eq!(
            asked(&req, "x"),
            [
                r#"cold email "x.com" "status" after:2026-12-29"#,
                "cold emailyahoo"
            ]
        );
        // The exact time wins over the range around it.
        req.published_after = DateTime::from_timestamp(NOW - 3_600, 0);
        assert_eq!(since(&req, NOW), Some(NOW - 3_600));
    }

    #[test]
    fn the_address_tells_the_time() {
        let at = |url: &str| written(&Url::parse(url).unwrap());
        // 27 December 2026, 17:04:07.
        assert_eq!(
            at("https://x.com/a/status/2137233076199588299"),
            Some(1_798_391_047)
        );
        assert_eq!(
            at("https://www.linkedin.com/posts/kim-lee_a-7-activity-7536361547238092800-x1Y2"),
            Some(1_796_808_611)
        );
        assert_eq!(at("https://x.com/a/status/20"), None);
        assert_eq!(at("https://a.example/status/2137233076199588299"), None);
    }

    #[test]
    fn the_best_of_each_list_in_turn_or_the_newest() {
        let (old, new) = (
            "https://x.com/a/status/2064898225958744443",
            "https://x.com/a/status/2137233076199588299",
        );
        let lists = || {
            vec![
                hits(&[old, "https://x.com/b/status/2137233076199588299/photo/1"]),
                hits(&[new]),
            ]
        };
        let mut req = SearchRequest::new("a");
        let urls = |req: &SearchRequest| -> Vec<_> {
            let all = candidates(lists(), req, NOW);
            all.into_iter().map(|(_, hit)| hit.url).collect()
        };
        assert_eq!(urls(&req), [old, new]);
        req.newest_first = true;
        assert_eq!(urls(&req), [new, old]);
        req.time_range = Some(TimeRange::Month);
        assert_eq!(urls(&req), [new]);
    }

    #[test]
    fn a_post_has_to_have_the_words() {
        let is = |query: &str, text: &str, want: f64| {
            assert!((share(query, text) - want).abs() < 1e-9, "{query}: {text}");
        };
        is(
            "employee onboarding checklist",
            "Checklists for onboarded employees",
            1.0,
        );
        is("electric car winter", "My car hates the winter", 2.0 / 3.0);
        is(
            "\"lessons learned\" startup",
            "Startup lessons we learned",
            0.0,
        );
        is(
            "“Lessons  learned” startup",
            "lessons\nlearned at my startup",
            1.0,
        );
        is("5\" pipe", "a pipe", 1.0);
        is("転職 エンジニア", "エンジニアの転職", 1.0);
        is("التسويق الرقمي", "ذكاء التسويق", 0.5);
        is("how to", "anything", 1.0);

        let mut req = SearchRequest::new("remote work burnout");
        let posts = ["remote", "remote work", "burnout at remote work"].map(post);
        let mut posts: Vec<_> = posts.into_iter().filter(|p| fits(p, &req)).collect();
        assert_eq!(posts.len(), 2);
        in_order(&mut posts, &req);
        assert_eq!(posts[0].text, "burnout at remote work");
        posts[0].published_date = Some("2026-12-01T10:00:00Z".into());
        posts[1].published_date = Some("2026-12-01T10:00:01Z".into());
        req.newest_first = true;
        in_order(&mut posts, &req);
        assert_eq!(posts[0].text, "remote work");
    }

    #[test]
    fn a_post_without_its_time_keeps_what_the_result_page_says() {
        let found = || Record {
            published_date: Some("2026-12-19".into()),
            ..post("excerpt")
        };
        let bare = whole(post("title only"), found());
        assert_eq!(bare.text, "excerpt\n\ntitle only");
        assert_eq!(bare.published_date.as_deref(), Some("2026-12-19"));
        let mut read = found();
        read.text = "whole".into();
        assert_eq!(whole(read, found()).text, "whole");
    }

    proptest! {
        #[test]
        fn any_question_and_text_survive(query in ".{0,40}", text in ".{0,80}", back in 0i64..500_000_000) {
            let share = share(&query, &text);
            prop_assert!((0.0..=1.0).contains(&share));
            let mut req = SearchRequest::new(query);
            req.published_after = DateTime::from_timestamp(NOW - back, 0);
            let asked = questions("x", &req, NOW).unwrap();
            prop_assert!((2..=12).contains(&asked.len()));
        }
    }
}
