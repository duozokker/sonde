//! LinkedIn shows a post in one of two designs, and the anonymous `bcookie` it hands to every
//! new visitor decides which. The classic page carries the text and the comments as data. The
//! app, which about one visitor in seven gets, also says how often a post was passed on and how
//! many replies a comment has. So one visitor of each kind is kept as long as it lasts.

use crate::embedded::{number, upstream};
use crate::web;
use futures_util::{StreamExt, stream};
use regex::Regex;
use sonde_proto::{ErrorCode, FetchRequest, Fetcher, SondeResult, Url};
use std::{
    collections::{HashMap, HashSet},
    sync::LazyLock,
    time::Duration,
};
use tokio::{
    sync::Mutex,
    time::{Instant, timeout_at},
};

/// New visitors asked for at once, and how many rounds of them. 24 miss the app in 2 of 100 cases.
const AT_ONCE: usize = 4;
const ROUNDS: usize = 6;
/// A slow search must not cost the page that is there already.
const SEARCH: Duration = Duration::from_secs(8);
/// After that LinkedIn is left alone.
const REST: Duration = Duration::from_secs(600);

/// Where the app keeps its data. The classic page has no such script.
const STATE: &str = "__como_rehydration__";

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Design {
    Classic,
    App,
}

#[derive(Default)]
struct Kept {
    cookie: Option<String>,
    gave_up: Option<Instant>,
}

#[derive(Default)]
pub(crate) struct Visitors {
    classic: Mutex<Kept>,
    app: Mutex<Kept>,
}

/// A page, its design, and the cookie that came with it.
struct Page(String, Design, Option<String>);

async fn ask(url: &Url, cookie: Option<&str>, http: &dyn Fetcher) -> SondeResult<Page> {
    let mut req = FetchRequest::new(url.clone());
    req.timeout_ms = 8_000;
    let own = cookie.map(|c| format!("bcookie={c}; ")).unwrap_or_default();
    req.headers
        .push("cookie", format!("{own}lang=v=2&lang=en-us"));
    let got = web::good(http.fetch(req).await?)?;
    let mut set = got.headers.get_all("set-cookie");
    let new = set.find_map(|c| c.strip_prefix("bcookie=")?.split(';').next());
    let new = new.map(str::to_owned);
    let html = String::from_utf8_lossy(&got.body).into_owned();
    let design = if html.contains(STATE) {
        Design::App
    } else {
        Design::Classic
    };
    Ok(Page(html, design, new))
}

impl Visitors {
    fn slot(&self, design: Design) -> &Mutex<Kept> {
        match design {
            Design::Classic => &self.classic,
            Design::App => &self.app,
        }
    }

    #[cfg(test)]
    pub(crate) async fn keep(&self, design: Design, cookie: &str) {
        self.slot(design).lock().await.cookie = Some(cookie.to_owned());
    }

    /// The page in this design.
    pub(crate) async fn page(
        &self,
        url: &Url,
        design: Design,
        http: &dyn Fetcher,
    ) -> SondeResult<String> {
        let slot = self.slot(design);
        let mut tried = None;
        // The second time with the visitor that somebody else found meanwhile.
        let mut kept = loop {
            let kept = slot.lock().await;
            let Some(cookie) = kept.cookie.clone().filter(|c| tried.as_ref() != Some(c)) else {
                break kept;
            };
            drop(kept);
            let Page(html, shown, _) = ask(url, Some(&cookie), http).await?;
            if shown == design {
                return Ok(html);
            }
            tried = Some(cookie);
        };
        // Whoever comes now waits for the visitor that is found here.
        kept.cookie = None;
        let mut error = upstream("LinkedIn did not show this design of the page");
        if kept.gave_up.is_some_and(|t| t.elapsed() < REST) {
            return Err(error);
        }
        let at_once = match design {
            Design::Classic => 1,
            Design::App => AT_ONCE,
        };
        let tries = stream::iter(0..at_once * ROUNDS).map(|_| ask(url, None, http));
        let mut tries = tries.buffer_unordered(at_once);
        let end = Instant::now() + SEARCH;
        while let Ok(Some(got)) = timeout_at(end, tries.next()).await {
            let Page(html, shown, cookie) = match got {
                Ok(got) => got,
                // That is about this page, not about the visitors.
                Err(e) if e.code == ErrorCode::NotFound => return Err(e),
                Err(e) => {
                    error = e;
                    break;
                }
            };
            if shown == design {
                kept.cookie = cookie;
                return Ok(html);
            }
            // One of the other kind may be wanted next.
            if let Ok(mut other) = self.slot(shown).try_lock() {
                other.cookie = other.cookie.take().or(cookie);
            }
        }
        // The classic page is what nearly everybody gets, so it is always worth a try.
        kept.gave_up = (design == Design::App).then(Instant::now);
        Err(error)
    }
}

/// What only the app tells about a post.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Counts {
    pub(crate) shares: Option<u64>,
    /// By the id of the comment. Only comments to the post itself, not replies.
    pub(crate) replies: HashMap<String, u64>,
    /// The recording of a live event, which the other design leaves out.
    pub(crate) live: Option<String>,
}

/// The state that the app starts from, a script in pieces: `[ '…', '…' ]`.
pub(crate) fn counts(html: &str) -> Counts {
    static SEAM: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"',\s*'").expect("constant pattern"));
    static SHARES: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#""repostCount-urn:li:\w+:\d+"[^$]{0,80}"\$case":"intValue","intValue":(\d+)"#)
            .expect("constant pattern")
    });
    static SHOWN: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r">([\d.,]+[KM]?)<").expect("constant pattern"));
    static REPLIES: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#""replyCountBinding-urn:li:comment:\([^)"]*,(\d+)\)"[^$]{0,80}"\$case":"intValue","intValue":(\d+)"#)
            .expect("constant pattern")
    });
    /// A reply cannot be replied to and lacks this.
    static OWN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"createdRepliesAnchor-urn:li:comment:\([^)"]*,(\d+)\)"#)
            .expect("constant pattern")
    });
    static LIVE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#""src":"(https://dms\.licdn\.com/playlist/vid/[^"\\]*/live-[^"\\]*)","type":"video/mp4""#,
        )
        .expect("constant pattern")
    });
    let Some((_, state)) = html.split_once(STATE) else {
        return Counts::default();
    };
    let state = SEAM.replace_all(state, "");
    // The page counts for other posts too, and only the first button belongs to this one.
    let shown = html.split_once("aria-label=\"Repost\"").map(|(_, rest)| {
        let near = rest.split("aria-label=").next().unwrap_or_default();
        // Nothing is written where nobody did.
        SHOWN.captures(near).map_or("0", |c| c.extract::<1>().1[0])
    });
    let own = html.split("aria-label=\"Repost\"").next();
    let live = own.is_some_and(|own| own.contains("id=\"liveVideoUpdate"));
    let live = live.then(|| LIVE.captures(&state)).flatten();
    let known = SHARES.captures_iter(&state);
    let known = known.filter_map(|c| c[1].parse::<u64>().ok());
    let shares = shown.and_then(|shown| {
        // `12K` is one of the known ones, rounded.
        let slack = match shown.chars().last()? {
            'K' => 500,
            'M' => 500_000,
            _ => 0,
        };
        let shown = number(shown)?;
        let mut fits = known.filter(|n| n.abs_diff(shown) <= slack);
        let first = fits.next()?;
        // Of two that it may be, neither is.
        fits.all(|n| n == first).then_some(first)
    });
    let own: HashSet<&str> = OWN
        .captures_iter(&state)
        .map(|c| c.extract::<1>().1[0])
        .collect();
    let replies = REPLIES.captures_iter(&state).filter_map(|c| {
        let (_, [id, count]) = c.extract();
        Some((own.get(id)?.to_string(), count.parse().ok()?))
    });
    Counts {
        shares,
        replies: replies.collect(),
        live: live.map(|c| c[1].to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_count_is_that_of_the_post_itself() {
        let app = include_str!("../fixtures/linkedin_app.html");
        let got = counts(app);
        // The page counts 2 for another post first.
        assert_eq!(got.shares, Some(1314));
        assert_eq!(
            got.replies,
            HashMap::from([("7542574975000000001".to_owned(), 11)])
        );
        let shown = |text: &str| counts(&app.replace("1,314", text)).shares;
        assert_eq!(shown("1.3K"), Some(1314));
        let of_another = "\"intValue\":2}";
        assert!(app.contains(of_another));
        let two = app.replacen(of_another, "\"intValue\":1290}", 1);
        assert_eq!(counts(&two.replace("1,314", "1.3K")).shares, None);
        assert_eq!(counts(&two).shares, Some(1314));
        // Two numbers that disagree are no answer.
        assert_eq!(shown("77"), None);
        assert_eq!(counts(&app.replace("Repost", "Other")).shares, None);
        assert_eq!(counts("<article>"), Counts::default());

        let video = "https://dms.licdn.com/playlist/vid/v2/D4/live-vod/0/1?e=1&t=x";
        let state = format!(r#"[ '{{"src":"{video}","type":"video/mp4"}},"#);
        let app = app.replacen("[ '", &state, 1);
        assert_eq!(counts(&app).live, None);
        let event = r#"<div id="liveVideoUpdateReplaceableSlot:1"></div><a aria-label="Comment">"#;
        let own = app.replacen("<a aria-label=\"Comment\">", event, 1);
        assert_eq!(counts(&own).live.as_deref(), Some(video));
        let of_another = format!("{app}{event}");
        assert_eq!(counts(&of_another).live, None);
    }
}
