//! Contact data by pattern: no model, no lookups, nothing verified.
//!
//! The profile paths and the paths that are not profiles are adapted from Crawlee's
//! `social.ts` (Apache-2.0, Copyright Apify).

use percent_encoding::percent_decode_str;
use regex::Regex;
use sonde_proto::{Contacts, PageLink, SocialProfile};
use std::{collections::HashSet, sync::LazyLock};
use url::Url;

const MAX_PER_KIND: usize = 200;
/// Longer runs of digits are account numbers, shorter ones prices and postal codes.
const PHONE_DIGITS: std::ops::RangeInclusive<usize> = 7..=15;

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("constant pattern")
}

static EMAIL: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"(?i)[a-z0-9][a-z0-9._%+'-]{0,63}@(?:[\p{L}\p{N}](?:[\p{L}\p{N}-]{0,62}[\p{L}\p{N}])?\.)+(?:xn--[a-z0-9-]{2,40}|\p{L}{2,24})",
    )
});
/// `(at)`, `[ät]`, `{@}` with any space around them.
static AT: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?i)\s*[\[({<]\s*(?:at|ät|æt|@)\s*[\])}>]\s*"));
static DOT: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?i)\s*[\[({<]\s*(?:dot|punkt|\.)\s*[\])}>]\s*"));
/// `info at example dot com`. Bare words only count when the dot is spelled out as well.
static SPELLED: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"(?i)\b([a-z0-9][a-z0-9._%+-]{0,63})(?:\s+at\s+|@)([\p{L}\p{N}-]+(?:(?:\s+(?:dot|punkt)\s+|\.)[\p{L}\p{N}-]+)*\s+(?:dot|punkt)\s+\p{L}{2,24})\b",
    )
});
static SPELLED_DOT: LazyLock<Regex> = LazyLock::new(|| regex(r"(?i)\s+(?:dot|punkt)\s+"));

/// International numbers, and national ones with their leading zero.
static PHONE: LazyLock<Regex> = LazyLock::new(|| {
    regex(r"(?:\+ ?\(?[1-9]|\b00[1-9]|\(0[1-9]|\b0[1-9])[0-9 \u{a0}()/.–-]{4,30}[0-9]")
});
/// Any number that is called one.
static LABELLED: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"(?i)\b(?:tel|telefon|telephone|phone|fon|mobil|mobile|handy|call)\b[ \u{a0}.:]*([(]?[0-9][0-9 \u{a0}()/.–-]{4,30}[0-9])",
    )
});
/// Dates and opening hours look like national numbers.
static NOT_A_PHONE: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"^(?:\d{1,2}[./-]\d{1,2}[./-](?:\d{4}|\d{2}\b).*|\d{4}-\d{2}-\d{2}.*|\d{1,2}\.\d{2}\s*[–-]\s*\d{1,2}\.\d{2}.*)$",
    )
});

/// `text` is what the page shows, `hrefs` are its link targets as written and `hidden` its
/// `data-cfemail` attributes. `links` have absolute URLs.
pub fn find(
    text: &str,
    hrefs: &[String],
    hidden: &[String],
    links: &[PageLink],
    page: &Url,
) -> Contacts {
    Contacts {
        emails: emails(text, hrefs, hidden),
        phones: phones(text, hrefs),
        socials: socials(links),
        imprint_url: imprint(links, page),
    }
}

/// What follows any of `schemes`, up to the parameters, percent-decoded.
fn target<'a>(href: &'a str, schemes: &[&str], end: char) -> Option<std::borrow::Cow<'a, str>> {
    let (scheme, rest) = href.trim().split_once(':')?;
    if !schemes.iter().any(|s| s.eq_ignore_ascii_case(scheme)) {
        return None;
    }
    let rest = rest.trim_start_matches('/').split(end).next()?;
    percent_decode_str(rest).decode_utf8().ok()
}

pub(crate) fn emails(text: &str, hrefs: &[String], hidden: &[String]) -> Vec<String> {
    let mut found: Vec<String> = hrefs
        .iter()
        .filter_map(|h| target(h, &["mailto"], '?'))
        .map(String::from)
        .collect();
    found.extend(hidden.iter().filter_map(|h| cloudflare(h)));
    found.extend(hrefs.iter().filter_map(|h| {
        let (_, code) = h.split_once("/cdn-cgi/l/email-protection#")?;
        cloudflare(code)
    }));
    let text = AT.replace_all(text, "@");
    let text = DOT.replace_all(&text, ".");
    found.extend(SPELLED.captures_iter(&text).map(|c| {
        let domain = SPELLED_DOT.replace_all(&c[2], ".");
        format!("{}@{domain}", &c[1])
    }));
    found.push(text.into_owned());

    let mut seen = HashSet::new();
    found
        .iter()
        .flat_map(|text| EMAIL.find_iter(text))
        .map(|m| m.as_str().to_lowercase())
        .filter(|address| !is_file(address) && seen.insert(address.clone()))
        .take(MAX_PER_KIND)
        .collect()
}

/// `logo@2x.png` is an image.
fn is_file(address: &str) -> bool {
    const EXTENSIONS: [&str; 9] = [
        "avif", "css", "gif", "jpeg", "jpg", "js", "png", "svg", "webp",
    ];
    address
        .rsplit_once('.')
        .is_some_and(|(_, last)| EXTENSIONS.contains(&last))
}

/// Cloudflare's address protection: hex, every byte XORed with the first.
pub(crate) fn cloudflare(code: &str) -> Option<String> {
    let bytes = hex::decode(code.split(['?', '&']).next()?).ok()?;
    let (key, rest) = bytes.split_first()?;
    String::from_utf8(rest.iter().map(|b| b ^ key).collect()).ok()
}

pub(crate) fn phones(text: &str, hrefs: &[String]) -> Vec<String> {
    let linked = hrefs
        .iter()
        .filter_map(|h| target(h, &["tel", "callto", "phone", "telephone"], ';'))
        .map(String::from);
    let written = text.lines().flat_map(|line| {
        let plain = PHONE
            .find_iter(line)
            .filter(|m| starts_a_number(&line[..m.start()]));
        let labelled = LABELLED.captures_iter(line).filter_map(|c| c.get(1));
        plain
            .chain(labelled)
            .filter(|m| !is_fax(&line[..m.start()]))
            .map(|m| m.as_str().to_owned())
            .collect::<Vec<_>>()
    });
    let mut seen = HashSet::new();
    linked
        .chain(written)
        .filter_map(|raw| {
            let phone = tidy(&raw);
            let digits: String = phone.chars().filter(char::is_ascii_digit).collect();
            let fits = PHONE_DIGITS.contains(&digits.len()) && !NOT_A_PHONE.is_match(&phone);
            let key = digits.strip_prefix("00").unwrap_or(&digits).to_owned();
            (fits && seen.insert(key)).then_some(phone)
        })
        .take(MAX_PER_KIND)
        .collect()
}

/// The middle of a bank account is not where a number starts.
fn starts_a_number(before: &str) -> bool {
    let last = before.trim_end().chars().next_back();
    !last.is_some_and(|c| c.is_ascii_digit())
}

fn is_fax(before: &str) -> bool {
    let label = before.trim_end_matches(|c: char| !c.is_alphabetic());
    // Only a label right in front counts, not one of an earlier number.
    before.len() - label.len() <= 4 && label.to_lowercase().ends_with("fax")
}

/// One kind of space, and no bracket without its partner.
fn tidy(raw: &str) -> String {
    let mut out = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let count = |s: &str, c| s.matches(c).count();
    if count(&out, '(') != count(&out, ')') {
        out.retain(|c| c != '(' && c != ')');
    }
    out.trim().to_owned()
}

fn socials(links: &[PageLink]) -> Vec<SocialProfile> {
    let mut seen = HashSet::new();
    links
        .iter()
        .filter_map(|link| social(&link.url))
        .filter(|profile| seen.insert(profile.url.to_lowercase()))
        .take(MAX_PER_KIND)
        .collect()
}

/// The profile a link points at, without tracking parameters. Links that share, sign in or
/// show a single post are none.
fn social(link: &str) -> Option<SocialProfile> {
    let mut url = Url::parse(link).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    let on = |domain: &str| {
        host.strip_suffix(domain)
            .is_some_and(|sub| matches!(sub, "" | "www." | "m." | "mobile.") || sub.len() == 3)
    };
    let path: Vec<&str> = url.path().split('/').filter(|p| !p.is_empty()).collect();
    let first = path.first()?.to_ascii_lowercase();
    let named = |reserved: &[&str]| !reserved.contains(&first.as_str());
    let below = |kinds: &[&str]| kinds.contains(&first.as_str()) && path.len() > 1;
    let handle = first.len() > 1 && first.starts_with('@');

    let (network, is_profile) = if on("linkedin.com") {
        ("linkedin", below(&["in", "company", "school"]))
    } else if on("xing.com") {
        ("xing", below(&["profile", "pages", "companies"]))
    } else if on("instagram.com") {
        let posts = ["accounts", "explore", "p", "reel", "reels", "stories", "tv"];
        ("instagram", named(&posts))
    } else if on("x.com") || on("twitter.com") {
        const RESERVED: [&str; 19] = [
            "account",
            "compose",
            "explore",
            "hashtag",
            "home",
            "i",
            "intent",
            "jobs",
            "login",
            "messages",
            "notifications",
            "oauth",
            "privacy",
            "search",
            "settings",
            "share",
            "signup",
            "tos",
            "widgets",
        ];
        ("x", named(&RESERVED))
    } else if on("facebook.com") || on("fb.com") {
        const RESERVED: [&str; 24] = [
            "ads",
            "business",
            "dialog",
            "events",
            "gaming",
            "groups",
            "hashtag",
            "help",
            "l.php",
            "legal",
            "login",
            "marketplace",
            "permalink.php",
            "photo.php",
            "plugins",
            "policies",
            "policy.php",
            "privacy",
            "recover",
            "share",
            "share.php",
            "sharer",
            "sharer.php",
            "watch",
        ];
        ("facebook", named(&RESERVED))
    } else if on("youtube.com") {
        ("youtube", handle || below(&["c", "channel", "user"]))
    } else if on("tiktok.com") {
        ("tiktok", handle)
    } else if on("threads.net") || on("threads.com") {
        ("threads", handle)
    } else if on("bsky.app") {
        ("bluesky", below(&["profile"]))
    } else if on("pinterest.com") || on("pinterest.de") {
        ("pinterest", named(&["pin", "search", "ideas"]))
    } else {
        return None;
    };
    if !is_profile {
        return None;
    }
    let id = url
        .query_pairs()
        .find(|(k, _)| k == "id")
        .map(|(_, v)| v.into_owned());
    url.set_query(None);
    url.set_fragment(None);
    if first == "profile.php" {
        url.query_pairs_mut().append_pair("id", &id?);
    }
    Some(SocialProfile {
        network: network.into(),
        url: url.into(),
    })
}

/// How well a link fits the page that names the site's owner. German sites have to have one.
pub(crate) fn imprint_score(url: &Url, text: &str) -> Option<usize> {
    const NAMES: [&str; 10] = [
        "impressum",
        "imprint",
        "anbieterkennzeichnung",
        "legal notice",
        "legal info",
        "mentions légales",
        "mentions legales",
        "aviso legal",
        "note legali",
        "colofon",
    ];
    let text = text.trim().to_lowercase();
    let path = url.path().to_lowercase().replace(['-', '_'], " ");
    let fits = NAMES.iter().enumerate().filter_map(|(i, name)| {
        let fit = if text == *name {
            3
        } else if path.contains(name) {
            2
        } else if text.contains(name) && text.len() < 60 {
            1
        } else {
            return None;
        };
        Some(fit * NAMES.len() - i)
    });
    fits.max()
}

fn imprint(links: &[PageLink], page: &Url) -> Option<String> {
    let own = imprint_score(page, "").map(|s| (s, page.clone()));
    links
        .iter()
        .filter_map(|link| {
            let url = Url::parse(&link.url).ok()?;
            Some((imprint_score(&url, &link.text)?, url))
        })
        .chain(own)
        // The first of equals wins.
        .reduce(|best, next| if next.0 > best.0 { next } else { best })
        .map(|(_, mut url)| {
            url.set_fragment(None);
            url.into()
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn mails(text: &str) -> Vec<String> {
        emails(text, &[], &[])
    }

    #[test]
    fn addresses_in_every_common_spelling() {
        for text in [
            "Mail: Info@Example.de.",
            "info(at)example.de",
            "info [at] example [dot] de",
            "info (ät) example (punkt) de",
            "info{@}example.de",
            "info at example dot de",
            "schreib an info AT example PUNKT de!",
        ] {
            assert_eq!(mails(text), ["info@example.de"], "{text}");
        }
        assert_eq!(
            mails("a.b+c@mail.example.co.uk, kontakt@müller.de; a.b+c@mail.example.co.uk"),
            ["a.b+c@mail.example.co.uk", "kontakt@müller.de"]
        );
        for text in [
            "logo@2x.png",
            "meet at noon",
            "we are at example.de",
            "@handle",
            "a@b",
        ] {
            assert!(mails(text).is_empty(), "{text}");
        }
        let hrefs = [
            "mailto:Chef%40Firma.de?subject=x@y.de".to_owned(),
            "/cdn-cgi/l/email-protection#422b2c242d02273a232f322e276c2627".to_owned(),
        ];
        assert_eq!(
            emails("", &hrefs, &[]),
            ["chef@firma.de", "info@example.de"]
        );
        let hidden = [
            "422b2c242d02273a232f322e276c2627".to_owned(),
            "zz".to_owned(),
        ];
        assert_eq!(emails("", &[], &hidden), ["info@example.de"]);
    }

    #[test]
    fn numbers_that_are_phones() {
        let found = |text: &str| phones(text, &[]);
        for (text, number) in [
            ("Telefon: +49 (0)30 1234567", "+49 (0)30 1234567"),
            ("Tel. 030/123 45-0", "030/123 45-0"),
            ("(030) 1234567", "(030) 1234567"),
            ("+ 49 30 1234567", "+ 49 30 1234567"),
            ("Tel. 0 30 / 12 34 – 0", "0 30 / 12 34 – 0"),
            ("0049 171 1234567", "0049 171 1234567"),
            ("Phone: 415-555-2671", "415-555-2671"),
            ("Fax +49 30 999999, Tel: +49 30 1234567", "+49 30 1234567"),
        ] {
            assert_eq!(found(text), [number], "{text}");
        }
        for text in [
            "Telefax: 030 1234567",
            "am 01.02.2026 um 9",
            "geöffnet 08.00 – 18.00 Uhr",
            "IBAN DE89 3704 0044 0532 0130 00",
            "01067 Dresden",
            "HRB 123456 B",
            "0.123456789",
            "415-555-2671 ohne Hinweis",
        ] {
            assert!(found(text).is_empty(), "{text}: {:?}", found(text));
        }
        let hrefs = ["tel:+49%2030%201234567".to_owned()];
        let both = phones("0049 30 1234567", &hrefs);
        assert_eq!(both, ["+49 30 1234567"], "one number, written twice");
    }

    #[test]
    fn profiles_but_no_share_buttons() {
        for (link, network) in [
            ("https://www.linkedin.com/company/acme/?trk=x", "linkedin"),
            ("https://de.linkedin.com/in/erika-m", "linkedin"),
            ("https://www.xing.com/pages/acme", "xing"),
            ("https://instagram.com/acme", "instagram"),
            ("https://x.com/acme", "x"),
            ("https://www.facebook.com/acme.gmbh", "facebook"),
            ("https://www.youtube.com/@acme", "youtube"),
            ("https://www.tiktok.com/@acme", "tiktok"),
        ] {
            let found = social(link).unwrap_or_else(|| panic!("{link}"));
            assert_eq!(found.network, network);
            assert!(!found.url.contains('?'));
        }
        let by_id = social("https://facebook.com/profile.php?id=1000123&ref=x").unwrap();
        assert_eq!(by_id.url, "https://facebook.com/profile.php?id=1000123");
        for link in [
            "https://www.facebook.com/sharer/sharer.php?u=x",
            "https://twitter.com/intent/tweet?text=x",
            "https://www.linkedin.com/shareArticle?url=x",
            "https://www.youtube.com/watch?v=x",
            "https://www.instagram.com/p/abc/",
            "https://netflix.com/acme",
            "https://www.linkedin.com/",
        ] {
            assert!(social(link).is_none(), "{link}");
        }
    }

    #[test]
    fn the_imprint_is_found_by_text_or_path() {
        let page = Url::parse("https://a.de/").unwrap();
        let link = |url: &str, text: &str| PageLink {
            url: url.into(),
            text: text.into(),
        };
        let find = |links: &[PageLink]| imprint(links, &page);
        let links = [
            link("https://a.de/blog/impressum-richtig-schreiben", "Artikel"),
            link("https://a.de/recht?id=4#top", " Impressum "),
            link("https://a.de/datenschutz", "Datenschutz"),
        ];
        assert_eq!(find(&links).as_deref(), Some("https://a.de/recht?id=4"));
        let by_path = [link("https://a.de/legal-notice", "")];
        assert_eq!(find(&by_path).as_deref(), Some("https://a.de/legal-notice"));
        assert_eq!(find(&links[2..]), None);
        let itself = Url::parse("https://a.de/impressum/").unwrap();
        assert_eq!(
            imprint(&[], &itself).as_deref(),
            Some("https://a.de/impressum/")
        );
    }

    proptest! {
        #[test]
        fn any_text_is_fine(text in "\\PC{0,200}", href in "(mailto|tel|https)?:?\\PC{0,60}") {
            let page = Url::parse("https://a.de/").unwrap();
            let links = [PageLink { url: href.clone(), text: text.clone() }];
            let found = find(&text, std::slice::from_ref(&href), std::slice::from_ref(&text), &links, &page);
            prop_assert!(found.emails.iter().all(|e| e.contains('@')));
        }

        #[test]
        fn hidden_addresses_are_recovered(user in "[a-z]{1,10}", key in any::<u8>()) {
            let address = format!("{user}@example.org");
            let mut bytes = vec![key];
            bytes.extend(address.bytes().map(|b| b ^ key));
            prop_assert_eq!(emails("", &[], &[hex::encode(bytes)]), [address]);
        }
    }
}
