//! Bot-wall and SPA-shell classifier. Pure, deterministic and allocation-free for
//! ordinary content pages.
//!
//! Most protected sites load their vendor's script, and many embed a captcha in a
//! comment form, on perfectly readable pages. A vendor marker therefore counts only
//! when the status is a refusal or the page shows next to no text.

use regex::bytes::Regex;
use sonde_proto::{ChallengeKind, ChallengeVerdict, HeaderList};
use std::sync::LazyLock;

/// Challenge pages are small; anything past this is not inspected.
const MAX_SCAN: usize = 512 * 1024;
/// A page with at least this many visible characters has real content.
const THIN_TEXT: usize = 600;
/// An unrendered SPA shell shows at most a "Loading…" line.
const SHELL_TEXT: usize = 120;
/// Not a status of HTTP. LinkedIn sends it to addresses it does not like.
const LINKEDIN_REFUSAL: u16 = 999;
/// No answer to a request for a page either. t-online explains its captcha at length with it.
const CREATED: u16 = 201;

/// Classify a completed response, or browser-rendered HTML passed with its status.
pub fn classify(status: u16, headers: &HeaderList, body: &[u8]) -> ChallengeVerdict {
    inspect(status, headers, body, false)
}

/// For HTML whose scripts have not run yet: also suspects those of having work to do.
pub(crate) fn classify_unrendered(
    status: u16,
    headers: &HeaderList,
    body: &[u8],
) -> ChallengeVerdict {
    inspect(status, headers, body, true)
}

fn inspect(status: u16, headers: &HeaderList, body: &[u8], unrendered: bool) -> ChallengeVerdict {
    if header_contains(headers, "cf-mitigated", "challenge") {
        let kind = ChallengeKind::CloudflareInterstitial;
        return verdict(kind, 1.0, &["header:cf-mitigated"]);
    }
    let refused = matches!(status, 403 | 405 | 429 | 503 | LINKEDIN_REFUSAL);
    let success = (200..300).contains(&status);
    if !refused && !success {
        return ChallengeVerdict::default();
    }

    let raw = &body[..body.len().min(MAX_SCAN)];
    let html = is_html(headers.get("content-type"), raw);
    let text = if html {
        visible_text(raw, THIN_TEXT)
    } else {
        0
    };
    let explained = status == CREATED && html && text >= THIN_TEXT;
    if !refused && !explained && (!html || text >= THIN_TEXT) {
        return ChallengeVerdict::default();
    }

    let page = Page {
        status,
        headers,
        raw,
        lower: String::from_utf8_lossy(raw).to_ascii_lowercase(),
        text,
        html,
    };
    if explained {
        return page.widget().unwrap_or_default();
    }
    page.cloudflare()
        .or_else(|| page.datadome())
        .or_else(|| page.anubis())
        .or_else(|| page.widget())
        .or_else(|| page.akamai())
        .or_else(|| page.aws_waf())
        .or_else(|| page.turned_away())
        .or_else(|| page.rate_limited())
        .or_else(|| page.spa_shell())
        .or_else(|| page.vendor_script())
        .or_else(|| unrendered.then(|| page.script_page())?)
        .unwrap_or_default()
}

struct Page<'a> {
    status: u16,
    headers: &'a HeaderList,
    raw: &'a [u8],
    /// ASCII-lowercased copy of `raw`.
    lower: String,
    text: usize,
    html: bool,
}

impl Page<'_> {
    fn has(&self, needle: &str) -> bool {
        self.lower.contains(needle)
    }

    /// `needle` not preceded by a letter or digit, so `h-captcha` skips `auth-captcha`.
    fn has_word(&self, needle: &str) -> bool {
        self.lower
            .match_indices(needle)
            .any(|(at, _)| at == 0 || !self.lower.as_bytes()[at - 1].is_ascii_alphanumeric())
    }

    fn sets_cookie(&self, prefix: &str) -> bool {
        self.headers.get_all("set-cookie").any(|cookie| {
            cookie
                .trim_start()
                .get(..prefix.len())
                .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
        })
    }

    fn anubis(&self) -> Option<ChallengeVerdict> {
        let script = self.has("/.within.website/x/cmd/anubis") || self.has("id=\"anubis_");
        script.then(|| verdict(ChallengeKind::Anubis, 0.95, &["body:anubis"]))
    }

    fn denied(&self) -> bool {
        matches!(self.status, 403 | 405)
    }

    fn refused(&self) -> bool {
        self.denied() || matches!(self.status, 429 | 503 | LINKEDIN_REFUSAL)
    }

    fn cloudflare(&self) -> Option<ChallengeVerdict> {
        let platform = self.refused() && self.has_challenge_platform();
        first_match(
            ChallengeKind::CloudflareInterstitial,
            &[
                (self.has("_cf_chl_opt"), 0.98, "body:_cf_chl_opt"),
                (
                    self.has("<title>just a moment...</title>"),
                    0.95,
                    "title:just-a-moment",
                ),
                (platform, 0.9, "body:cdn-cgi/challenge-platform"),
                (
                    self.refused() && self.has("attention required! | cloudflare"),
                    0.8,
                    "title:attention-required",
                ),
            ],
        )
    }

    /// Cloudflare also injects `/cdn-cgi/challenge-platform/…/jsd/main.js` into normal
    /// pages. That passive script is not a challenge.
    fn has_challenge_platform(&self) -> bool {
        const PATH: &str = "/cdn-cgi/challenge-platform";
        self.lower.match_indices(PATH).any(|(at, _)| {
            let rest = &self.lower.as_bytes()[at + PATH.len()..];
            let end = rest
                .iter()
                .position(|b| matches!(b, b'"' | b'\'' | b' ' | b'>'))
                .unwrap_or(rest.len());
            !rest[..end].windows(5).any(|w| w == b"/jsd/")
        })
    }

    fn datadome(&self) -> Option<ChallengeVerdict> {
        let denied = self.denied();
        first_match(
            ChallengeKind::DataDome,
            &[
                (
                    self.has("captcha-delivery.com"),
                    0.98,
                    "body:captcha-delivery.com",
                ),
                (
                    denied && self.headers.get("x-datadome").is_some(),
                    0.9,
                    "header:x-datadome",
                ),
                (
                    denied && self.sets_cookie("datadome="),
                    0.9,
                    "cookie:datadome",
                ),
                (denied && self.has_datadome_script(), 0.8, "body:datadome"),
            ],
        )
    }

    fn has_datadome_script(&self) -> bool {
        self.has("datadome") || self.has_word("dd.js")
    }

    /// A captcha widget is on the page.
    fn widget(&self) -> Option<ChallengeVerdict> {
        let widgets = [
            (
                ChallengeKind::CloudflareTurnstile,
                "cf-turnstile",
                "body:cf-turnstile",
            ),
            (ChallengeKind::HCaptcha, "h-captcha", "body:h-captcha"),
            (ChallengeKind::ReCaptcha, "g-recaptcha", "body:g-recaptcha"),
        ];
        widgets
            .into_iter()
            .find(|(_, marker, _)| self.has_word(marker))
            .map(|(kind, _, evidence)| self.with_site_key(verdict(kind, 0.9, &[evidence])))
    }

    fn akamai(&self) -> Option<ChallengeVerdict> {
        let denied = self.denied();
        first_match(
            ChallengeKind::Akamai,
            &[
                (self.has("bm-verify"), 0.95, "body:bm-verify"),
                (self.has("/_sec/cp_challenge"), 0.95, "body:cp_challenge"),
                (
                    AKAMAI_REFERENCE.is_match(self.raw),
                    0.9,
                    "body:akamai-reference",
                ),
                (denied && self.sets_cookie("_abck="), 0.9, "cookie:_abck"),
                (denied && self.has("_abck"), 0.8, "body:_abck"),
                (denied && self.has_word("akam/"), 0.8, "body:akam/"),
                (
                    denied && self.has("errors.edgesuite.net"),
                    0.8,
                    "body:edgesuite",
                ),
                (
                    denied && header_contains(self.headers, "server", "akamaighost"),
                    0.7,
                    "header:akamaighost",
                ),
            ],
        )
    }

    fn aws_waf(&self) -> Option<ChallengeVerdict> {
        // Pages behind it may carry the script for good; only the challenge comes alone.
        let alone = self.denied() || self.status == 202;
        first_match(
            ChallengeKind::AwsWaf,
            &[
                (
                    self.headers.get("x-amzn-waf-action").is_some(),
                    0.98,
                    "header:x-amzn-waf-action",
                ),
                (self.has("window.gokuprops"), 0.95, "body:gokuProps"),
                (alone && self.has(".awswaf.com/"), 0.9, "body:awswaf.com"),
            ],
        )
    }

    /// Refusals that name no vendor and leave nothing to solve.
    fn turned_away(&self) -> Option<ChallengeVerdict> {
        first_match(
            ChallengeKind::Refused,
            &[
                (self.status == LINKEDIN_REFUSAL, 0.95, "status:999"),
                (
                    self.denied() && self.has("blocked by network security"),
                    0.95,
                    "body:network-security",
                ),
            ],
        )
    }

    fn rate_limited(&self) -> Option<ChallengeVerdict> {
        if self.status != 429 {
            return None;
        }
        let mut evidence = vec!["status:429"];
        if sonde_proto::retry_after(self.headers).is_some() {
            evidence.push("header:retry-after");
        }
        Some(verdict(ChallengeKind::RateLimited, 1.0, &evidence))
    }

    /// Next to no text, but scripts: they probably fill the page in.
    fn script_page(&self) -> Option<ChallengeVerdict> {
        let thin = self.html && self.text <= SHELL_TEXT && self.has("<script");
        (thin && !self.refused()).then(|| {
            verdict(
                ChallengeKind::EmptySpaShell,
                0.5,
                &["body:thin-with-script"],
            )
        })
    }

    fn spa_shell(&self) -> Option<ChallengeVerdict> {
        if self.refused() || !self.html || self.text > SHELL_TEXT || !self.has("<script") {
            return None;
        }
        let root = SPA_ROOT.is_match(self.raw);
        let next = self.has("__next_data__");
        let noscript = NOSCRIPT_JS.is_match(self.raw);
        let signals = [
            (root, "body:spa-root"),
            (next, "body:__NEXT_DATA__"),
            (noscript, "body:noscript-javascript"),
        ];
        let evidence: Vec<_> = signals.iter().filter(|s| s.0).map(|s| s.1).collect();
        let confidence = match evidence.len() {
            0 => return None,
            1 => 0.75,
            _ => 0.95,
        };
        Some(verdict(ChallengeKind::EmptySpaShell, confidence, &evidence))
    }

    /// Only a vendor script and hardly any content: probably a wall.
    fn vendor_script(&self) -> Option<ChallengeVerdict> {
        use ChallengeKind::{Akamai, CloudflareTurnstile, DataDome, HCaptcha, ReCaptcha};
        let scripts = [
            (
                CloudflareTurnstile,
                self.has("challenges.cloudflare.com"),
                "script:turnstile",
            ),
            (HCaptcha, self.has("hcaptcha.com"), "script:hcaptcha"),
            (
                ReCaptcha,
                self.has("google.com/recaptcha") || self.has("recaptcha.net/recaptcha"),
                "script:recaptcha",
            ),
            (DataDome, self.has_datadome_script(), "script:datadome"),
            (Akamai, self.has_word("akam/"), "script:akamai"),
        ];
        scripts
            .into_iter()
            .find(|(_, present, _)| *present)
            .map(|(kind, _, evidence)| self.with_site_key(verdict(kind, 0.6, &[evidence])))
    }

    fn with_site_key(&self, mut verdict: ChallengeVerdict) -> ChallengeVerdict {
        let kind = verdict.kind;
        let keys = SITE_KEY.captures_iter(self.raw).filter_map(|c| ascii(&c));
        verdict.site_key = pick_key(kind, keys);
        let action = || ACTION.captures(self.raw).and_then(|c| ascii(&c));
        if kind == ChallengeKind::CloudflareTurnstile {
            verdict.action = action();
        }
        if kind == ChallengeKind::ReCaptcha
            && verdict.site_key.is_none()
            && let Some(key) = V3_KEY.captures(self.raw).and_then(|c| ascii(&c))
        {
            verdict.site_key = Some(key);
            // Score-based v3. Solvers tell it from v2 by the presence of an action.
            verdict.action = action().or_else(|| Some("verify".into()));
        }
        verdict
    }
}

/// Prefer a key that looks like the vendor's: pages can carry several widgets.
fn pick_key(kind: ChallengeKind, keys: impl Iterator<Item = String>) -> Option<String> {
    let mut fallback = None;
    for key in keys {
        let typical = match kind {
            ChallengeKind::CloudflareTurnstile => key.as_bytes()[1] == b'x',
            ChallengeKind::HCaptcha => key.len() == 36,
            _ => key.starts_with("6L"),
        };
        if typical {
            return Some(key);
        }
        fallback.get_or_insert(key);
    }
    fallback
}

/// First non-empty group. The patterns only admit ASCII.
fn ascii(captures: &regex::bytes::Captures<'_>) -> Option<String> {
    let group = captures.iter().skip(1).flatten().next()?;
    String::from_utf8(group.as_bytes().to_vec()).ok()
}

macro_rules! pattern {
    ($name:ident, $re:literal) => {
        #[allow(clippy::unwrap_used)] // constant pattern, covered by tests
        static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($re).unwrap());
    };
}
// Unquoted values count only as an attribute or query parameter: `sitekey: name` in a
// script is a variable.
pattern!(
    SITE_KEY,
    r#"(?i-u)sitekey(?:["']?\s*[:=]\s*(?:"([0-9a-z_-]{8,100})"|'([0-9a-z_-]{8,100})')|=([0-9a-z_-]{8,100}))"#
);
// `render=explicit` is a mode, not a key, and is too short to match.
// `0.668c655f.1798457696.98e6c0c`: edge server, seconds since 1970, request.
pattern!(
    AKAMAI_REFERENCE,
    r"(?-u)\b[0-9]{1,2}\.[0-9a-f]{7,8}\.[0-9]{10}\.[0-9a-f]{5,8}\b"
);
pattern!(
    V3_KEY,
    r#"(?i-u)recaptcha/(?:api|enterprise)\.js\?[^"'>\s]{0,200}?render=([0-9a-z_-]{20,100})"#
);
pattern!(
    ACTION,
    r#"(?i-u)(?:data-action\s*=|\baction["']?\s*:)\s*["']([0-9a-z_-]{1,64})["']"#
);
pattern!(
    SPA_ROOT,
    r#"(?i-u)<[a-z][a-z-]*\s[^>]{0,300}?\bid\s*=\s*["']?(?:root|app|__next|__nuxt|___gatsby|svelte|q-app)["'\s>]"#
);
pattern!(
    NOSCRIPT_JS,
    r"(?i-u)<noscript[^>]{0,200}>[^\x00]{0,2000}?javascript"
);

fn first_match(kind: ChallengeKind, signals: &[(bool, f32, &str)]) -> Option<ChallengeVerdict> {
    let confidence = signals.iter().find(|s| s.0)?.1;
    let evidence: Vec<_> = signals.iter().filter(|s| s.0).map(|s| s.2).collect();
    Some(verdict(kind, confidence, &evidence))
}

fn verdict(kind: ChallengeKind, confidence: f32, evidence: &[&str]) -> ChallengeVerdict {
    ChallengeVerdict {
        kind,
        confidence,
        evidence: evidence.iter().map(|&e| e.to_owned()).collect(),
        ..ChallengeVerdict::default()
    }
}

fn header_contains(headers: &HeaderList, name: &str, needle: &str) -> bool {
    headers
        .get_all(name)
        .any(|value| value.to_ascii_lowercase().contains(needle))
}

fn is_html(content_type: Option<&str>, body: &[u8]) -> bool {
    match content_type {
        Some(value) => value.to_ascii_lowercase().contains("html"),
        None => body.trim_ascii_start().starts_with(b"<"),
    }
}

/// `<noscript>` text this long is the readable page, as Discourse forums send it.
/// `sonde-extract` (`prepass.rs`) keeps such text by the same rules.
const MIN_NOSCRIPT_TEXT: usize = 500;
/// Up to this length, "JavaScript" near the start makes it a notice.
const MAX_NOTICE_TEXT: usize = 1500;
const NOTICE_START: usize = 300;

/// Count visible non-space characters, stopping at `cap`. Multi-byte characters
/// count once.
fn visible_text(html: &[u8], cap: usize) -> usize {
    let mut count = 0;
    each_visible(html, true, |_| {
        count += 1;
        count < cap
    });
    count
}

/// Calls `see` with the first byte of every visible non-space character until it
/// returns false.
fn each_visible(html: &[u8], look_into_noscript: bool, mut see: impl FnMut(u8) -> bool) {
    const HIDDEN: [&[u8]; 6] = [
        b"noscript",
        b"script",
        b"style",
        b"template",
        b"title",
        b"svg",
    ];
    let mut rest = html;
    while !rest.is_empty() {
        if rest[0] != b'<' {
            let visible = !rest[0].is_ascii_whitespace() && rest[0] & 0xC0 != 0x80;
            if visible && !see(rest[0]) {
                return;
            }
            rest = &rest[1..];
        } else if rest.starts_with(b"<!--") {
            rest = after(&rest[4..], b"-->");
        } else if let Some(name) = HIDDEN.iter().find(|name| opens(rest, name)) {
            let next = after_close(rest, name);
            if look_into_noscript && name == &HIDDEN[0] {
                let body = after(&rest[..rest.len() - next.len()], b">");
                for b in fallback_text(body) {
                    if !see(b) {
                        return;
                    }
                }
            }
            rest = next;
        } else {
            rest = after(rest, b">");
        }
    }
}

/// The text of a `<noscript>` body, or nothing when it is only a notice.
fn fallback_text(noscript: &[u8]) -> Vec<u8> {
    let mut text = Vec::new();
    each_visible(noscript, false, |b| {
        text.push(b.to_ascii_lowercase());
        text.len() < MAX_NOTICE_TEXT
    });
    let start = &text[..text.len().min(NOTICE_START)];
    let notice = text.len() < MAX_NOTICE_TEXT && start.windows(10).any(|w| w == b"javascript");
    if text.len() < MIN_NOSCRIPT_TEXT || notice {
        text.clear();
    }
    text
}

fn opens(html: &[u8], name: &[u8]) -> bool {
    html.get(1..=name.len())
        .is_some_and(|tag| tag.eq_ignore_ascii_case(name))
        && html
            .get(1 + name.len())
            .is_none_or(|b| !b.is_ascii_alphanumeric() && *b != b'-')
}

fn after<'a>(html: &'a [u8], end: &[u8]) -> &'a [u8] {
    html.windows(end.len())
        .position(|w| w == end)
        .map_or(&[][..], |at| &html[at + end.len()..])
}

/// Skip to the end of `</name>`, or to the end of input when it is never closed.
fn after_close<'a>(mut html: &'a [u8], name: &[u8]) -> &'a [u8] {
    while let Some(at) = html.iter().skip(1).position(|&b| b == b'<') {
        html = &html[at + 1..];
        let closes = html.get(1) == Some(&b'/')
            && html
                .get(2..2 + name.len())
                .is_some_and(|tag| tag.eq_ignore_ascii_case(name));
        if closes {
            return after(html, b">");
        }
    }
    &[]
}

#[cfg(test)]
mod tests {
    use super::*;
    use ChallengeKind::*;
    use proptest::prelude::*;

    fn html(status: u16, body: &str) -> ChallengeVerdict {
        with_headers(status, &[], body)
    }

    fn with_headers(status: u16, extra: &[(&str, &str)], body: &str) -> ChallengeVerdict {
        let mut headers = HeaderList::from_iter([("content-type", "text/html; charset=utf-8")]);
        for (name, value) in extra {
            headers.push(*name, *value);
        }
        classify(status, &headers, body.as_bytes())
    }

    fn article(extra: &str) -> String {
        let text = "Readable words of a real article. ".repeat(40);
        format!("<html><body><main>{text}</main>{extra}</body></html>")
    }

    const SPA: &str = r#"<!doctype html><html><head><title>App</title></head><body>
        <noscript>You need to enable JavaScript to run this app.</noscript>
        <div id="root"></div><script src="/main.js"></script></body></html>"#;

    #[test]
    fn anubis() {
        let page = r#"<title>Verifying your request...</title><script id="anubis_challenge">{}</script><p>Loading...</p>"#;
        let got = html(200, page);
        assert_eq!(got.kind, ChallengeKind::Anubis);
        assert!(got.is_wall() && got.needs_browser());
    }

    #[test]
    fn cloudflare_interstitial() {
        let page = r#"<html><head><title>Just a moment...</title></head><body>
            <script>window._cf_chl_opt={cType:'managed'};
            a.src='/cdn-cgi/challenge-platform/h/g/orchestrate/chl_page/v1';</script>"#;
        let got = html(403, page);
        assert_eq!(got.kind, CloudflareInterstitial);
        assert_eq!(got.evidence.len(), 3);
        assert!(got.needs_browser());
        // Rendered HTML handed over by the browser has no useful status.
        assert_eq!(html(200, page).kind, CloudflareInterstitial);
        // The header alone is conclusive, even on a 429.
        let got = with_headers(429, &[("CF-Mitigated", "challenge")], "");
        assert_eq!((got.kind, got.confidence), (CloudflareInterstitial, 1.0));
    }

    #[test]
    fn a_captcha_with_a_long_explanation() {
        let wall = article("<div class=\"cf-turnstile\" data-sitekey=\"0x4AAA\"></div>");
        assert_eq!(html(201, &wall).kind, ChallengeKind::CloudflareTurnstile);
        assert_eq!(html(200, &wall).kind, ChallengeKind::None, "a comment form");
        assert_eq!(html(201, &article("")).kind, ChallengeKind::None);
    }

    #[test]
    fn passive_cloudflare_script_is_not_a_challenge() {
        let script = "<script>a.src='/cdn-cgi/challenge-platform/scripts/jsd/main.js'</script>";
        assert_eq!(html(403, script).kind, None);
        assert_eq!(html(200, &article(script)).kind, None);
        let old = "<script src='/cdn-cgi/challenge-platform/h/b/scripts/jsd/x/main.js'></script>";
        assert_eq!(html(503, old).kind, None);
    }

    #[test]
    fn nearly_empty_pages_with_scripts_are_worth_rendering_once() {
        let headers = HeaderList::default();
        let page = "<html><title>Quotes</title><h1>Quotes</h1><a href=/login>Login</a>\
            <script>var data = [1]; for (var d of data) document.write(d)</script></html>";
        let got = classify_unrendered(200, &headers, page.as_bytes());
        assert_eq!(got.kind, EmptySpaShell);
        assert_eq!(classify(200, &headers, page.as_bytes()).kind, None);
        let plain = page.replace("script", "i");
        assert_eq!(
            classify_unrendered(200, &headers, plain.as_bytes()).kind,
            None
        );
        let long = page.replace("Login", &"word ".repeat(40));
        assert_eq!(
            classify_unrendered(200, &headers, long.as_bytes()).kind,
            None
        );
    }

    #[test]
    fn turnstile_with_key_and_action() {
        let got = html(
            200,
            r#"<div class="cf-turnstile" data-sitekey="0x4AAAAAAADnPIDROrmt1Wwj" data-action="login"></div>
            <script src="https://challenges.cloudflare.com/turnstile/v0/api.js"></script>"#,
        );
        assert_eq!(got.kind, CloudflareTurnstile);
        assert_eq!(got.site_key.as_deref(), Some("0x4AAAAAAADnPIDROrmt1Wwj"));
        assert_eq!(got.action.as_deref(), Some("login"));
        assert!(got.needs_browser());
    }

    #[test]
    fn turnstile_from_script_only() {
        let got = html(
            200,
            r#"<script src="https://challenges.cloudflare.com/turnstile/v0/api.js"></script>
            <script>turnstile.render('#x', {sitekey: '1x00000000000000000000AA', action: 'gate'})</script>"#,
        );
        assert_eq!(got.kind, CloudflareTurnstile);
        assert_eq!(got.site_key.as_deref(), Some("1x00000000000000000000AA"));
        assert_eq!(got.action.as_deref(), Some("gate"));
    }

    #[test]
    fn site_keys_are_not_confused_with_script_variables() {
        let key = |page: &str| html(200, page).site_key;
        let variable = "<div class=cf-turnstile></div><script>f({sitekey: turnstileKey})</script>";
        assert_eq!(key(variable), Option::None);
        let attribute = "<div class=cf-turnstile data-sitekey=0x4AAAAAAA></div>";
        assert_eq!(key(attribute).as_deref(), Some("0x4AAAAAAA"));
        // The Turnstile key wins over another vendor's earlier one.
        let two =
            "<i data-sitekey='6Labcdefgh'></i><i class=cf-turnstile data-sitekey='0x4BBBBBBB'>";
        assert_eq!(key(two).as_deref(), Some("0x4BBBBBBB"));
    }

    #[test]
    fn hcaptcha() {
        let key = "10000000-ffff-ffff-ffff-000000000001";
        let got = html(
            403,
            &format!(r#"<div class="h-captcha" data-sitekey="{key}"></div>"#),
        );
        assert_eq!((got.kind, got.site_key.as_deref()), (HCaptcha, Some(key)));
        let script = r#"<script src="https://js.hcaptcha.com/1/api.js"></script>"#;
        assert_eq!(html(200, script).kind, HCaptcha);
        assert_eq!(html(200, "<p class=auth-captcha>hi</p>").kind, None);
    }

    #[test]
    fn recaptcha_v2_and_v3() {
        let key = "6LeIxAcTAAAAAJcZVRqyHh71UMIEGNQ_MXjiZKhI";
        let v2 = html(
            429,
            &format!(
                r#"<form action="login"><div class="g-recaptcha" data-sitekey="{key}"></div>
                <script>post({{action: 'save'}})</script></form>"#
            ),
        );
        assert_eq!((v2.kind, v2.site_key.as_deref()), (ReCaptcha, Some(key)));
        assert_eq!(v2.action, Option::None);

        let v3 = html(
            200,
            &format!(r#"<script src="https://www.google.com/recaptcha/api.js?render={key}">"#),
        );
        assert_eq!((v3.kind, v3.site_key.as_deref()), (ReCaptcha, Some(key)));
        assert_eq!(v3.action.as_deref(), Some("verify"));

        let explicit = "<script src='https://www.google.com/recaptcha/api.js?render=explicit'>";
        assert_eq!(html(200, explicit).site_key, Option::None);
    }

    #[test]
    fn datadome() {
        let page = r#"<script>var dd={'host':'geo.captcha-delivery.com'}</script>"#;
        assert_eq!(html(403, page).kind, DataDome);
        assert_eq!(html(200, page).kind, DataDome);
        assert_eq!(
            html(403, "<script src='/js/dd.js'></script>").kind,
            DataDome
        );
        let cookie = [("set-cookie", "datadome=abc; Path=/")];
        assert_eq!(with_headers(403, &cookie, "").kind, DataDome);
        assert_eq!(with_headers(200, &cookie, &article("")).kind, None);
        // XHR endpoints answer in JSON.
        let headers = HeaderList::from_iter([("content-type", "application/json")]);
        let json = br#"{"url":"https://geo.captcha-delivery.com/captcha/?x"}"#;
        assert_eq!(classify(403, &headers, json).kind, DataDome);
    }

    #[test]
    fn akamai() {
        let denied = "<h1>Access Denied</h1>Reference #18.x https://errors.edgesuite.net/18.x";
        assert_eq!(html(403, denied).kind, Akamai);
        let cookie = [("set-cookie", "_abck=1~-1~; Path=/")];
        let got = with_headers(403, &cookie, "<script src='/akam/13/abc'></script>");
        assert_eq!((got.kind, got.evidence.len()), (Akamai, 2));
        // Akamai sets the cookie on every normal response too.
        assert_eq!(with_headers(200, &cookie, &article("")).kind, None);
        assert_eq!(with_headers(503, &cookie, "down").kind, None);
    }

    #[test]
    fn akamai_error_page_with_status_200() {
        let page =
            "<h1>Oops! Something went wrong</h1><p>error code: 0.668c655f.1798457696.98e6c0c</p>";
        let got = html(200, page);
        assert_eq!(got.kind, Akamai);
        assert!(got.is_wall() && got.is_for_scripts());
        assert_eq!(html(200, "<p>version 10.20.1798457696.1</p>").kind, None);
    }

    #[test]
    fn aws_waf() {
        let trustpilot = r#"<title>Verifying Connection</title>
            <script src="https://a.edge.sdk.awswaf.com/a/b/challenge.js"></script>
            <h1>Verifying your connection...</h1>"#;
        let got = html(403, trustpilot);
        assert_eq!(got.kind, AwsWaf);
        assert!(got.is_wall() && got.needs_browser());
        let kununu = "<title></title><script>window.gokuProps = {}</script>";
        assert_eq!(html(202, kununu).kind, AwsWaf);
        assert_eq!(html(405, kununu).kind, AwsWaf);
        // The script stays on pages that let everybody in.
        assert_eq!(html(200, trustpilot).kind, None);
        assert_eq!(html(200, &article(kununu)).kind, None);
    }

    #[test]
    fn refusals_need_another_address_and_no_browser() {
        let linkedin = "<html><head><script>window.onload = function() {}</script></head></html>";
        let reddit = "<body>You've been blocked by network security.</body>";
        for got in [html(999, linkedin), html(403, reddit)] {
            assert_eq!(got.kind, Refused);
            assert!(got.is_wall() && !got.needs_browser());
        }
    }

    #[test]
    fn rate_limits_do_not_need_a_browser() {
        let got = with_headers(429, &[("retry-after", "30")], "slow down");
        assert_eq!(got.kind, RateLimited);
        assert_eq!(got.evidence, ["status:429", "header:retry-after"]);
        assert!(got.is_blocked() && !got.needs_browser());
        let passive = "<script src='https://js.datadome.co/tags.js'></script>";
        assert_eq!(html(429, passive).kind, RateLimited);
    }

    #[test]
    fn spa_shells() {
        let got = html(200, SPA);
        assert_eq!((got.kind, got.confidence), (EmptySpaShell, 0.95));
        assert!(got.needs_browser());
        let next = r#"<div id=__next></div><script id="__NEXT_DATA__">{}</script>"#;
        assert_eq!(html(200, next).kind, EmptySpaShell);
        let app = r#"<div class="x" id='app'>Loading…</div><script src=/a.js></script>"#;
        assert_eq!(html(200, app).kind, EmptySpaShell);
        // An invisible reCAPTCHA on a shell does not make it a wall.
        let v3 = format!("{SPA}<script src='https://www.google.com/recaptcha/api.js'></script>");
        assert_eq!(html(200, &v3).kind, EmptySpaShell);
        // Server-rendered apps have content.
        let rendered = article(r#"<div id="root"></div><script></script>"#);
        assert_eq!(html(200, &rendered).kind, None);
    }

    #[test]
    fn ordinary_responses_are_clean() {
        assert_eq!(html(200, "<h1>Hello</h1>").kind, None);
        assert_eq!(html(403, "<h1>Forbidden</h1>").kind, None);
        assert_eq!(html(404, SPA).kind, None);
        assert_eq!(html(302, "<div class=g-recaptcha>").kind, None);
        let json = HeaderList::from_iter([("content-type", "application/json")]);
        assert_eq!(classify(200, &json, br#"{"a":"cf-turnstile"}"#).kind, None);
        let widget = r#"<form><div class="g-recaptcha" data-sitekey="6Labcdefgh"></div></form>"#;
        assert_eq!(html(200, &article(widget)).kind, None);
    }

    #[test]
    fn missing_content_type_is_sniffed() {
        let headers = HeaderList::default();
        assert_eq!(classify(200, &headers, SPA.as_bytes()).kind, EmptySpaShell);
        assert_eq!(classify(200, &headers, b"cf-turnstile").kind, None);
    }

    #[test]
    fn hidden_markup_is_not_visible_text() {
        let count = |s: &str| visible_text(s.as_bytes(), 1000);
        assert_eq!(count("<p>ab c</p>"), 3);
        assert_eq!(count("<SCRIPT>if(a<b){x}</Script >ok"), 2);
        assert_eq!(count("<!-- <p>no</p> --><b>é</b>"), 1);
        assert_eq!(count("<style>never closed"), 0);
        assert_eq!(count("<scripty>yes</scripty>"), 3);
        assert_eq!(visible_text(&[b'a'; 50], 10), 10);
    }

    #[test]
    fn a_page_inside_noscript_needs_no_browser() {
        let post = "A forum post that only this block contains. ".repeat(20);
        let page = |noscript: &str| {
            html(
                200,
                &format!("<div id=app></div><script></script><noscript>{noscript}</noscript>"),
            )
        };
        assert_eq!(page(&post).kind, None);
        assert_eq!(
            page(&format!("{post} Best viewed with JavaScript.")).kind,
            None
        );
        let notice = format!(
            "Please enable JavaScript. {}",
            "Follow the steps. ".repeat(40)
        );
        assert_eq!(page(&notice).kind, EmptySpaShell);
        assert_eq!(page("Loading failed").kind, EmptySpaShell);
        // A refusal stays one, whatever its fallback says.
        let wall = format!("<div class=h-captcha></div><noscript>{post}</noscript><p>");
        assert_eq!(html(403, &wall).kind, HCaptcha);
    }

    /// Every blocking body with the kind it must produce on a 403.
    fn walls() -> impl Strategy<Value = (&'static str, ChallengeKind)> {
        prop::sample::select(vec![
            ("<title>Just a moment...</title>", CloudflareInterstitial),
            ("window._cf_chl_opt = {}", CloudflareInterstitial),
            ("<div class=\"cf-turnstile\">", CloudflareTurnstile),
            ("https://challenges.cloudflare.com/x", CloudflareTurnstile),
            ("<div class=\"h-captcha\">", HCaptcha),
            ("https://hcaptcha.com/1/api.js", HCaptcha),
            ("<div class=\"g-recaptcha\">", ReCaptcha),
            ("https://www.google.com/recaptcha/api.js", ReCaptcha),
            ("https://geo.captcha-delivery.com/c", DataDome),
            ("<script src=\"/akam/13/x\">", Akamai),
            ("window.gokuProps = {}", AwsWaf),
        ])
    }

    proptest! {
        #[test]
        fn arbitrary_input_never_panics(
            status in any::<u16>(),
            headers in prop::collection::vec((".{0,20}", ".{0,20}"), 0..5),
            body in prop::collection::vec(any::<u8>(), 0..2000),
        ) {
            let headers = HeaderList(headers);
            let got = classify(status, &headers, &body);
            prop_assert!((0.0..=1.0).contains(&got.confidence));
            prop_assert_eq!(got.is_blocked(), !got.evidence.is_empty());
            prop_assert_eq!(&got, &classify(status, &headers, &body));
        }

        #[test]
        fn markup_soup_never_panics(
            parts in prop::collection::vec(prop::sample::select(vec![
                "<", ">", "<!--", "-->", "<script", "</script", "</", "é", " id=root ",
                "sitekey='", "'", "<noscript>", "javascript", "/cdn-cgi/challenge-platform", "a",
            ]), 0..60),
            status in prop::sample::select(vec![200_u16, 403, 429, 503]),
        ) {
            html(status, &parts.concat());
        }

        #[test]
        fn walls_are_found_in_any_case_and_position(
            (marker, kind) in walls(),
            before in "[ xyz]{0,300}",
            after in "[ xyz]{0,300}",
            upper in any::<bool>(),
        ) {
            let marker = if upper { marker.to_ascii_uppercase() } else { marker.to_owned() };
            let got = html(403, &format!("{before} {marker} {after}"));
            prop_assert_eq!(got.kind, kind);
            prop_assert!(got.needs_browser());
        }

        #[test]
        fn readable_pages_are_never_walls((marker, _) in walls()) {
            prop_assert_eq!(html(200, &article(marker)).kind, None);
        }

        #[test]
        fn plain_429_is_always_a_rate_limit(body in "[a-z ]{0,400}") {
            prop_assert_eq!(html(429, &body).kind, RateLimited);
        }

        #[test]
        fn site_keys_are_extracted_verbatim(key in "0x[0-9A-Za-z_-]{20,60}") {
            let page = format!("<div class='cf-turnstile' data-sitekey='{key}'></div>");
            prop_assert_eq!(html(200, &page).site_key, Some(key));
        }
    }
}
