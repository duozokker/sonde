//! Tells a site's login apart from the page that was asked for.
//!
//! Two signs count: the request ended at a login address, or the page is little more than
//! a password form. Neither does when the caller asked for the login itself.

use regex::bytes::Regex;
use sonde_proto::{ChallengeKind, ChallengeVerdict, ExtractedPage};
use std::sync::LazyLock;
use url::Url;

/// Path segments of login pages, in lower case without extension, `-` and `_`.
const SEGMENTS: [&str; 10] = [
    "authwall",
    "anmelden",
    "einloggen",
    "login",
    "logon",
    "servicelogin",
    "signin",
    "signon",
    "userlogin",
    "wplogin",
];
/// First labels of hosts that do nothing but log people in.
const HOSTS: [&str; 7] = [
    "accounts", "auth", "idp", "login", "signin", "sso", "authwall",
];
const TITLES: [&str; 9] = [
    "log in",
    "login",
    "sign in",
    "signin",
    "anmelden",
    "einloggen",
    "connexion",
    "iniciar sesi",
    "accedi",
];
/// A page with more words than this has something to say besides its login form.
const MAX_WORDS: usize = 150;

static PASSWORD: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r#"(?i)<input[^>]{0,400}type\s*=\s*["']?password"#).ok());

fn is_login(url: &Url) -> bool {
    url.path_segments().is_some_and(|mut segments| {
        segments.any(|segment| {
            let segment = segment.to_ascii_lowercase().replace(['-', '_'], "");
            let name = segment.split('.').next().unwrap_or_default();
            SEGMENTS.contains(&name)
        })
    }) || url
        .query_pairs()
        .any(|pair| pair == ("mode".into(), "login".into()))
}

/// Whether a request for `asked` was sent on to a login.
pub(crate) fn redirected(asked: &Url, landed: &Url) -> bool {
    if is_login(asked) {
        return false;
    }
    let host = landed.host_str().unwrap_or_default();
    let elsewhere = asked.host_str() != Some(host);
    is_login(landed) || (elsewhere && host.split('.').next().is_some_and(|l| HOSTS.contains(&l)))
}

/// Whether the page at `asked` is a login form and hardly anything else.
pub(crate) fn is_form(asked: &Url, page: &ExtractedPage, body: &[u8]) -> bool {
    let title = page.title.as_deref().unwrap_or_default().to_lowercase();
    page.word_count <= MAX_WORDS
        && !is_login(asked)
        && TITLES.iter().any(|t| title.contains(t))
        && PASSWORD.as_ref().is_some_and(|p| p.is_match(body))
}

/// A bot wall in front of the login is the more useful thing to report.
pub(crate) fn mark(challenge: &mut ChallengeVerdict, evidence: &str) {
    if matches!(
        challenge.kind,
        ChallengeKind::None | ChallengeKind::EmptySpaShell
    ) {
        *challenge = ChallengeVerdict {
            kind: ChallengeKind::LoginRequired,
            confidence: 0.9,
            evidence: vec![evidence.into()],
            ..ChallengeVerdict::default()
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn sent(asked: &str, landed: &str) -> bool {
        redirected(&Url::parse(asked).unwrap(), &Url::parse(landed).unwrap())
    }

    #[test]
    fn redirects_to_a_login_are_seen() {
        for (asked, landed) in [
            (
                "https://www.instagram.com/x/",
                "https://www.instagram.com/accounts/login/?next=%2Fx%2F",
            ),
            (
                "https://www.linkedin.com/company/x",
                "https://www.linkedin.com/authwall?trk=bf",
            ),
            (
                "https://www.facebook.com/x",
                "https://www.facebook.com/login/?next=x",
            ),
            (
                "https://drive.google.com/x",
                "https://accounts.google.com/v3/signin/identifier",
            ),
            ("https://a.test/wiki", "https://sso.a.test/realms/x"),
            ("https://a.test/", "https://a.test/wp-login.php"),
            ("https://a.test/", "https://a.test/de/Sign_In.aspx"),
            (
                "https://x.com/hashtag/x",
                "https://x.com/i/jf/onboarding/web?redirect_after_login=%2Fhashtag%2Fx&mode=login",
            ),
        ] {
            assert!(sent(asked, landed), "{asked}");
        }
    }

    #[test]
    fn other_pages_are_not_logins() {
        for (asked, landed) in [
            ("https://a.test/x", "https://a.test/x"),
            ("https://a.test/login", "https://a.test/login?again=1"),
            ("https://a.test/x", "https://www.a.test/how-to-login-safely"),
            ("https://a.test/x", "https://a.test/blog/logins"),
            ("https://auth.a.test/docs", "https://auth.a.test/docs/v2"),
            ("https://t.co/x", "https://news.test/story"),
        ] {
            assert!(!sent(asked, landed), "{asked}");
        }
    }

    #[test]
    fn a_form_needs_a_title_a_password_and_nothing_else() {
        let url = Url::parse("https://a.test/reports").unwrap();
        let form = br#"<form><input name=u><input class="x" TYPE='password'></form>"#;
        let page = |title: &str, word_count| ExtractedPage {
            title: Some(title.into()),
            word_count,
            ..ExtractedPage::default()
        };
        assert!(is_form(&url, &page("Sign in · A", 12), form));
        assert!(!is_form(&url, &page("Sign in · A", 900), form));
        assert!(!is_form(&url, &page("Reports", 12), form));
        assert!(!is_form(
            &url,
            &page("Sign in · A", 12),
            b"<input type=text>"
        ));
        let asked = Url::parse("https://a.test/login").unwrap();
        assert!(!is_form(&asked, &page("Sign in · A", 12), form));
    }

    #[test]
    fn a_wall_stays_a_wall() {
        let mut wall = ChallengeVerdict {
            kind: ChallengeKind::DataDome,
            ..ChallengeVerdict::default()
        };
        mark(&mut wall, "x");
        assert_eq!(wall.kind, ChallengeKind::DataDome);
        let mut shell = ChallengeVerdict {
            kind: ChallengeKind::EmptySpaShell,
            ..ChallengeVerdict::default()
        };
        mark(&mut shell, "x");
        assert_eq!(shell.kind, ChallengeKind::LoginRequired);
    }

    proptest! {
        #[test]
        fn staying_on_the_page_is_never_a_login(path in "[a-z/._-]{0,40}") {
            let url = format!("https://a.test/{path}");
            prop_assert!(!sent(&url, &url));
        }
    }
}
