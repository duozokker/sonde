//! Posts of sites that show visitors no search: web search finds them, the site is read.

use crate::{began, linkedin, web, x};
use serde_json::json;
use sonde_proto::{
    DateTime, ErrorCode, Record, SearchHit, SearchRequest, SearchResponse, SearchTopic, SondeError,
    SondeResult, TimeRange, Url,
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
/// Questions of a search that Google is asked once more. When it leaves more of them open, it is
/// down or wants to be left alone.
pub(crate) const AGAIN: usize = 3;
/// Hits of a question that is not asked in parts.
const MANY: usize = 30;
const DAY: i64 = 86_400;
/// Share of the words of a question that a post has to have. Two of two or three, three of
/// four or five: with less, a third of the posts is about something else.
const ENOUGH: f64 = 0.6;
/// Share of them that its excerpt has to have for the post to be read at all.
const HINT: f64 = 0.33;
/// Words that say nothing about what a post is about. Those of two letters in the languages of
/// Europe, since `AI`, `HR` and `KI` do say something.
const EMPTY: &str = " and con das del der die for from für how las los that the this und with \
    ab al am an as at be by da de di do du el em en er es et he if il im in is it je la le lo me \
    mi my ne no ob of on or os ou se si so su te to tu um un up us we wo zu ";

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

/// The same question for Google alone, when it failed to answer or the others were faster.
/// None when it wants fewer questions.
pub(crate) fn again(
    ask: &SearchRequest,
    answer: &SondeResult<SearchResponse>,
) -> Option<SearchRequest> {
    let error = match answer {
        _ if is_extra(ask) => None,
        Ok(found) => {
            let mut failed = found.engines_failed.iter();
            failed.find(|f| f.engine == GOOGLE).map(|f| &f.error)
        }
        Err(error) => Some(error),
    };
    let passing = |error: &&SondeError| error.code != ErrorCode::RateLimited;
    error.filter(passing).map(|_| SearchRequest {
        engines: vec![GOOGLE.into()],
        ..ask.clone()
    })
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

/// The number of the post, as those who read it take it from the address.
fn number(url: &Url) -> Option<String> {
    let on_x = x::number(url).map(str::to_owned);
    on_x.or_else(|| linkedin::number_of(url))
}

/// When a post was written, in Unix seconds: X and LinkedIn count time in the number of a post.
pub(crate) fn written(url: &Url) -> Option<i64> {
    // The first posts of X were only counted.
    let number: u64 = number(url).filter(|n| n.len() > 15)?.parse().ok()?;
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
            let key = number(&url).unwrap_or_else(|| url.path().to_owned());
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

/// A post, and what the result page says about it if the site did not show all of it.
pub(crate) type Found = (Record, Option<String>);

/// The post as its site shows it, or as far as the result page knows it.
pub(crate) fn whole(read: Option<Record>, hit: SearchHit, url: &Url) -> Found {
    let known = read.is_some();
    let mut post = read.unwrap_or_else(|| Record {
        topic: SearchTopic::Post,
        title: hit.title.clone(),
        url: hit.url,
        // Not the words of the post, which is said below.
        text: hit.snippet.clone(),
        ..Record::default()
    });
    // A post that comes without its time comes without most of its text.
    let part = post.published_date.is_none();
    if part {
        let missing = post.fields.entry("missing").or_insert_with(|| json!([]));
        if let Some(missing) = missing.as_array_mut() {
            missing.push("text".into());
        }
    }
    let exact = |date: &String| DateTime::parse_from_rfc3339(date).is_ok();
    if !post.published_date.as_ref().is_some_and(exact) {
        let number = written(url).and_then(|at| DateTime::from_timestamp(at, 0));
        let number = number.map(|at| at.format("%Y-%m-%dT%H:%M:%SZ").to_string());
        let day = post.published_date.take().or(hit.published_date);
        post.published_date = number.or(day);
    }
    let excerpt = (known && part).then(|| format!("{} {}", hit.title, hit.snippet));
    (post, excerpt)
}

/// Whether a post has enough of the question to be about it.
pub(crate) fn fits((post, excerpt): &Found, req: &SearchRequest) -> bool {
    let excerpt = excerpt.as_deref().unwrap_or_default();
    share(&req.query, &format!("{} {excerpt}", said(post))) >= ENOUGH
}

/// Puts the posts with all of the question first, or the newest.
pub(crate) fn in_order(posts: &mut [Record], req: &SearchRequest) {
    if req.newest_first {
        posts.sort_by_cached_key(|post| {
            let start = began(post.published_date.as_deref()?)?;
            Some(start.timestamp())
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
    let said = tokens(text);
    let text = flat(text);
    let query = query.to_lowercase().replace(['“', '”', '„'], "\"");
    let mut parts = query.split('"');
    let mut words = parts.next().unwrap_or_default().to_owned();
    while let Some(quoted) = parts.next() {
        match parts.next() {
            Some(_) if !quotes(&text, &flat(quoted)) => return 0.0,
            Some(rest) => words = words + " " + rest,
            // The mark was no quote: `5" pipe`.
            None => words = words + " " + quoted,
        }
    }
    // One letter says nothing, one sign of Chinese is a word.
    let long = |w: &str| w.chars().nth(1).is_some() || w.chars().any(is_unspaced);
    let says = |w: &&str| long(w) && !EMPTY.contains(&format!(" {w} "));
    let words = words.split(|c: char| !c.is_alphanumeric());
    let all: Vec<_> = words.filter(|w| !w.is_empty()).collect();
    let mut words: Vec<_> = all.iter().copied().filter(says).collect();
    if words.is_empty() {
        // Better than to take every post for an answer.
        words = all;
    }
    let found = words.iter().filter(|w| has(&said, &text, w)).count();
    if words.is_empty() {
        1.0
    } else {
        found as f64 / words.len() as f64
    }
}

/// Whether the text has this very phrase, and not only inside of longer words.
fn quotes(text: &str, phrase: &str) -> bool {
    let inside = |a: Option<char>, b: Option<char>| {
        a.zip(b)
            .is_some_and(|(a, b)| [a, b].iter().all(|c| c.is_alphanumeric() && !is_joined(*c)))
    };
    let (first, last) = (phrase.chars().next(), phrase.chars().next_back());
    text.match_indices(phrase).any(|(at, _)| {
        let (before, after) = (&text[..at], &text[at + phrase.len()..]);
        !inside(before.chars().next_back(), first) && !inside(last, after.chars().next())
    })
}

fn flat(text: &str) -> String {
    let words: Vec<_> = text.split_whitespace().collect();
    words.join(" ").to_lowercase()
}

/// The words of a text, and those that a hashtag like `#ColdEmail` is made of.
fn tokens(text: &str) -> HashSet<String> {
    let mut all = HashSet::new();
    for word in text.split(|c: char| !c.is_alphanumeric()) {
        let mut start = 0;
        let mut small = false;
        for (at, c) in word.char_indices() {
            if small && c.is_uppercase() {
                all.insert(word[start..at].to_lowercase());
                start = at;
            }
            small = c.is_lowercase();
        }
        if start > 0 {
            all.insert(word[start..].to_lowercase());
        }
        all.insert(word.to_lowercase());
    }
    all
}

/// Of a script that writes words without spaces, or puts `and` and `the` in front without one.
fn is_joined(c: char) -> bool {
    is_unspaced(c) || matches!(c, '\u{590}'..='\u{6ff}')
}

/// Of a script that writes words without spaces.
fn is_unspaced(c: char) -> bool {
    matches!(c,
        '\u{e00}'..='\u{eff}'
        | '\u{1000}'..='\u{109f}'
        | '\u{1780}'..='\u{17ff}'
        | '\u{3040}'..='\u{30ff}'
        | '\u{3400}'..='\u{9fff}')
}

/// Whether one of the words said is `word` in some form.
fn has(said: &HashSet<String>, text: &str, word: &str) -> bool {
    if word.chars().any(is_joined) {
        return text.contains(stem(word));
    }
    let long = word.chars().count();
    if long < 5 {
        // `car` is in `scar`, and `ai` is everywhere.
        return said.contains(word) || long > 2 && said.contains(&format!("{word}s"));
    }
    let start = stem(word);
    // German writes `Lohnsteuer` for a kind of `Steuer`.
    let within = |other: &String| other.starts_with(start) || long > 5 && other.contains(word);
    said.iter().any(within)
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
            title: "a".into(),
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
        is("AI", "Tea and cake", 0.0);
        is("AI agent", "An agent for tea", 0.5);
        is("ai", "What #OpenAI did", 1.0);
        is("car winter", "Scar tissue in winter", 0.5);
        is("used car", "Used cars", 1.0);
        is("cold email", "#ColdEmail works", 1.0);
        is("table", "A stable job, vegetables", 0.0);
        is("steuer", "Die Lohnsteuer steigt", 1.0);
        is("wärmepumpe", "Unsere Luftwärmepumpen", 1.0);
        is("生成AI 活用", "生成AIの活用について", 1.0);
        is("إدارة", "والإدارة الحديثة", 1.0);
        is("التسويق الرقمي", "ذكاء التسويق", 0.5);
        is("how to", "anything", 0.0);
        is("how to", "How to do it", 1.0);
        is("\"\"", "anything", 1.0);

        let mut req = SearchRequest::new("remote work burnout");
        let posts = ["remote", "remote work", "burnout at remote work"].map(post);
        let mut posts: Vec<_> = posts
            .into_iter()
            .filter(|p| fits(&(p.clone(), None), &req))
            .collect();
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
    fn a_number_in_the_title_is_not_that_of_the_post() {
        let site = "https://www.linkedin.com/posts/";
        let urls = [
            "a-activity-7536361547238092800-x-7540000000000000000",
            "b-activity-7536361547238092800-y",
            "c-activity-7536361547238092801-x-7540000000000000000",
        ];
        let urls = urls.map(|end| format!("{site}{end}"));
        let at = written(&Url::parse(&urls[0]).unwrap());
        assert_eq!(at, Some(1_796_808_611));
        let list = hits(&[&urls[0], &urls[1], &urls[2]]);
        let kept = candidates(vec![list], &SearchRequest::new("a"), NOW);
        let kept: Vec<_> = kept.into_iter().map(|(_, hit)| hit.url).collect();
        assert_eq!(kept, [&*urls[0], &*urls[2]], "one post once, another too");
    }

    #[test]
    fn one_sign_counts_and_a_quote_ends_with_its_words() {
        let is = |query: &str, text: &str, want: f64| {
            assert!((share(query, text) - want).abs() < 1e-9, "{query}: {text}");
        };
        // One sign can be the whole question.
        is("猫", "電車の旅", 0.0);
        is("猫", "うちの猫です", 1.0);
        is("猫 旅", "電車の旅", 0.5);
        // What stands in quotes is not a part of other words.
        is("\"AI\"", "The chair is green", 0.0);
        is("\"AI\"", "A chair, and AI.", 1.0);
        is("\"AI\"", "生成AIの活用", 1.0);
        is("\"art of war\"", "The start of warmth", 0.0);
        is("\"C++\"", "I like C++, really", 1.0);
        is("\"猫\"", "うちの猫です", 1.0);
    }

    #[test]
    fn a_day_is_sorted_by_its_start() {
        let mut posts =
            ["2026-12-01T10:00:00Z", "2026-12-29", "2026-12-29T00:00:01Z"].map(|date| Record {
                published_date: Some(date.into()),
                ..Record::default()
            });
        let mut req = SearchRequest::new("a");
        req.newest_first = true;
        in_order(&mut posts, &req);
        let dates = posts.map(|post| post.published_date.unwrap());
        assert_eq!(
            dates,
            ["2026-12-29T00:00:01Z", "2026-12-29", "2026-12-01T10:00:00Z"]
        );
    }

    #[test]
    fn an_excerpt_is_never_taken_for_the_post() {
        let url = Url::parse("https://x.com/a/status/2137233076199588299").unwrap();
        let hit = || SearchHit {
            url: url.as_str().into(),
            title: "Kim on X".into(),
            snippet: "remote burnout …".into(),
            published_date: Some("2026-12-19".into()),
            ..SearchHit::default()
        };
        let at = "2026-12-27T17:04:07Z";
        // Not read at all.
        let unread = whole(None, hit(), &url).0;
        assert_eq!(unread.text, "remote burnout …");
        assert_eq!(unread.fields["missing"], json!(["text"]));
        assert_eq!(unread.published_date.as_deref(), Some(at), "of its number");
        // Read in part: its own words stay alone, the others only tell what it is about.
        let part = whole(Some(post("A title")), hit(), &url);
        assert_eq!(part.0.text, "A title");
        assert_eq!(part.0.fields["missing"], json!(["text"]));
        assert!(fits(&part, &SearchRequest::new("remote burnout")));
        // Read whole.
        let read = Record {
            published_date: Some("2026-12-27T17:04:08Z".into()),
            ..post("All of it")
        };
        let read = whole(Some(read), hit(), &url);
        assert_eq!(read.0.text, "All of it");
        assert_eq!(
            read.0.published_date.as_deref(),
            Some("2026-12-27T17:04:08Z")
        );
        assert!(!read.0.fields.contains_key("missing"));
        assert!(!fits(&read, &SearchRequest::new("remote burnout")));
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
