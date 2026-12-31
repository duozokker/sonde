//! LinkedIn shows a post in one of two designs, and the anonymous `bcookie` it hands to every
//! new visitor decides which. The classic page carries the text and the comments as data. The
//! app, which about one visitor in seven gets, also says how often a post was passed on and how
//! many replies a comment has. So one visitor of each kind is kept as long as it lasts.

use crate::budget::Budget;
use crate::embedded::{number, upstream};
use crate::web;
use futures_util::{StreamExt, stream};
use regex::Regex;
use serde_json::Value;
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
/// After a refusal LinkedIn is left alone.
const REST: Duration = Duration::from_secs(600);
/// After mere bad luck a new search may well find one.
const BREATH: Duration = Duration::from_secs(120);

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
    /// Until then nobody searches.
    rests: Option<Instant>,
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

    /// The page in this design. Every single request asks the budget first: another page of the
    /// same read may have been refused meanwhile.
    pub(crate) async fn page(
        &self,
        url: &Url,
        design: Design,
        budget: &Budget,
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
            let Page(html, shown, _) = budget.step(ask(url, Some(&cookie), http)).await?;
            if shown == design {
                return Ok(html);
            }
            tried = Some(cookie);
        };
        // Whoever comes now waits for the visitor that is found here.
        kept.cookie = None;
        let mut error = upstream("LinkedIn did not show this design of the page");
        if kept.rests.is_some_and(|until| Instant::now() < until) {
            return Err(error);
        }
        let at_once = match design {
            Design::Classic => 1,
            Design::App => AT_ONCE,
        };
        let tries = stream::iter(0..at_once * ROUNDS);
        let tries = tries.map(|_| budget.step(ask(url, None, http)));
        let mut tries = tries.buffer_unordered(at_once);
        let end = Instant::now() + SEARCH;
        let mut rest = BREATH;
        while let Ok(Some(got)) = timeout_at(end, tries.next()).await {
            let Page(html, shown, cookie) = match got {
                Ok(got) => got,
                // That is about this page, not about the visitors.
                Err(e) if e.code == ErrorCode::NotFound => return Err(e),
                Err(e) if matches!(e.code, ErrorCode::Timeout | ErrorCode::UpstreamFailed) => {
                    // One answer that got lost says nothing about the next.
                    error = e;
                    continue;
                }
                Err(e) => {
                    error = e;
                    rest = REST;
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
        kept.rests = (design == Design::App).then(|| Instant::now() + rest);
        tracing::debug!(?design, code = %error.code, "no visitor who gets this design");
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
    /// Every picture on the page in all its sizes, by the name LinkedIn has for it.
    pub(crate) pictures: HashMap<String, Vec<(u64, String)>>,
}

/// What LinkedIn calls a picture whatever its size, and the size with its own name. The number at
/// the end is a time, which can differ by a millisecond from one page to the next.
fn picture(url: &str) -> Option<(&str, &str)> {
    let path = url.split('?').next()?;
    let path = path.strip_prefix("https://media.licdn.com/dms/image/v2/")?;
    let (path, _) = path.rsplit_once('/')?;
    path.split_once('/')
}

impl Counts {
    /// The widest form of a picture, when the app shows the same one and has a wider one.
    pub(crate) fn wider(&self, url: &str) -> Option<&str> {
        let (name, size) = picture(url)?;
        let forms = self.pictures.get(name)?;
        let same = |form: &&(u64, String)| picture(&form.1).is_some_and(|(_, s)| s == size);
        let (width, _) = forms.iter().find(same)?;
        let (widest, url) = forms.iter().max_by_key(|(width, _)| *width)?;
        (widest > width).then_some(url)
    }
}

/// The app names a picture once and then the end of the address for each size.
fn pictures(state: &str) -> HashMap<String, Vec<(u64, String)>> {
    static PICTURE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#""rootUrl":"(https://media\.licdn\.com/dms/image/v2/[^"\\]*)","imageRenditions":(\[[^\]]*\])"#)
            .expect("constant pattern")
    });
    let found = PICTURE.captures_iter(state).filter_map(|c| {
        let (_, [root, forms]) = c.extract();
        let forms: Vec<Value> = serde_json::from_str(forms).ok()?;
        let forms = forms.iter().filter_map(|f| {
            let end = f["suffixUrl"].as_str().filter(|end| !end.is_empty())?;
            Some((f["width"].as_u64()?, format!("{root}{end}")))
        });
        let forms: Vec<_> = forms.collect();
        let name = picture(&forms.first()?.1)?.0.to_owned();
        Some((name, forms))
    });
    found.collect()
}

/// A number written in full. A form that nobody has seen yet, such as `1.3K`, is none.
pub(crate) fn whole(said: &str) -> Option<u64> {
    static WHOLE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(\d+|\d{1,3}(,\d{3})+)$").expect("constant pattern"));
    WHOLE.is_match(said).then(|| number(said)).flatten()
}

/// The number a button shows. Nobody is an invisible character.
fn shown(button: &str) -> Option<u64> {
    static TAG: LazyLock<Regex> =
        LazyLock::new(|| Regex::new("<[^>]*>").expect("constant pattern"));
    let (_, inner) = button.split_once('>')?;
    // The next button begins in the last tag.
    let inner = &inner[..inner.rfind('<').unwrap_or(inner.len())];
    let said = TAG.replace_all(inner, "");
    let said = said.trim_matches(|c: char| c.is_whitespace() || c == '\u{200b}');
    match said {
        "" => Some(0),
        said => whole(said),
    }
}

/// The state that the app starts from, a script in pieces: `[ '…', '…' ]`. It counts for other
/// posts too, under the names of their content. `id` is the number in the address of this post
/// and `names` what else its card calls it.
pub(crate) fn counts(html: &str, id: &str, names: &[String]) -> Counts {
    static SEAM: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"',\s*'").expect("constant pattern"));
    static SHARES: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#""repostCount-(urn:li:\w+:\d+)"[^$]{0,80}"\$case":"intValue","intValue":(\d+)"#,
        )
        .expect("constant pattern")
    });
    /// Below a comment stands which content it belongs to, and at which address.
    static THREAD: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#""thread":"(urn:li:\w+:\d+)"\},"updateKey":\{[^}]*?"activityId":"(\d+)""#)
            .expect("constant pattern")
    });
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
    // The first button is that of the post itself.
    let button = html.split_once("aria-label=\"Repost\"");
    let button = button.and_then(|(_, rest)| shown(rest.split("aria-label=").next()?));
    let own = html.split("aria-label=\"Repost\"").next();
    let live = own.is_some_and(|own| own.contains("id=\"liveVideoUpdate"));
    let live = live.then(|| LIVE.captures(&state)).flatten();
    let threads = THREAD.captures_iter(&state).filter(|c| &c[2] == id);
    let threads = threads.map(|c| c[1].to_owned());
    let mut names: HashSet<String> = threads.chain(names.iter().cloned()).collect();
    names.insert(format!("urn:li:activity:{id}"));
    let known = SHARES
        .captures_iter(&state)
        .filter(|c| names.contains(&c[1]));
    let known: HashSet<u64> = known.filter_map(|c| c[2].parse().ok()).collect();
    let shares = button.filter(|n| known.len() == 1 && known.contains(n));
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
        pictures: pictures(&state),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "7542574946422579201";

    fn counts(html: &str) -> Counts {
        super::counts(html, ID, &[])
    }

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
        assert_eq!(shown("1.3K"), None);
        // Not even when a number of another post would round to it.
        let of_another = "\"intValue\":2}";
        assert!(app.contains(of_another));
        let near = app.replacen(of_another, "\"intValue\":1100}", 1);
        assert_eq!(counts(&near.replace("1,314", "1.3K")).shares, None);
        assert_eq!(counts(&near).shares, Some(1314));
        // A small letter is no more a number, and least of all a zero.
        assert_eq!(shown("1.3k"), None);
        assert_eq!(shown("viele"), None);
        let none = app.replace("\"intValue\":13',\n '14}", "\"intValue\":0',\n '}");
        assert_ne!(none, app);
        assert_eq!(counts(&none.replace("1,314", "\u{200b}")).shares, Some(0));
        // Two numbers that disagree are no answer.
        assert_eq!(shown("77"), None);
        assert_eq!(counts(&app.replace("Repost", "Other")).shares, None);
        assert_eq!(counts("<article>"), Counts::default());
        // The same number under another post proves nothing, only the name of this one does.
        let nameless = app.replace("\"thread\"", "\"other\"");
        let same = nameless.replacen(of_another, "\"intValue\":1314}", 1);
        assert_eq!(counts(&same).shares, None);
        let content = ["urn:li:ugcPost:7542574900000000000".to_owned()];
        assert_eq!(super::counts(&nameless, ID, &content).shares, Some(1314));
        assert_eq!(super::counts(app, "1", &[]).shares, None);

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

    #[test]
    fn a_picture_is_known_in_its_widest_form() {
        let at = "https://media.licdn.com/dms/image/v2";
        // In pieces, as the app has it.
        let state = format!(
            r#"{STATE} = [ '{{"rootUrl":"{at}/D4a/feedshare-","imageRenditions":[{{"width":800,"height":9,"suffixUrl":"shrink_800/B4Ag-/0/17?e=1&v=b&t=x"}},{{"wid',
 'th":1280,"height":9,"suffixUrl":"shrink_1280/B4AI-/0/16?e=1&v=b&t=y"}},{{"width":1228,"height":9,"suffixUrl":"image-high-res/B4AQ-/0/16?e=1&v=b&t=z"}},{{"width":2048,"suffixUrl":""}}]}}' ]"#
        );
        let got = counts(&state);
        let wide = format!("{at}/D4a/feedshare-shrink_1280/B4AI-/0/16?e=1&v=b&t=y");
        let wider = |path: &str| got.wider(&format!("{at}/{path}")).map(str::to_owned);
        // The time at the end is another one there.
        let small = "feedshare-shrink_800/B4Ag-/0/18?e=2&v=b&t=q";
        assert_eq!(wider(&format!("D4a/{small}")), Some(wide));
        assert_eq!(wider("D4a/feedshare-shrink_1280/B4AI-/0/16?e=2"), None);
        // Another picture, and a size the app does not name: how wide that is nobody knows.
        assert_eq!(wider(&format!("D4b/{small}")), None);
        assert_eq!(wider("D4a/feedshare-shrink_2048/B4Aw-/0/16?e=2"), None);
        assert_eq!(got.wider("https://example.com/a.jpg"), None);
        assert_eq!(Counts::default().wider(at), None);
    }
}
