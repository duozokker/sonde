//! Small text helpers shared by the engines and the ranking.

use chrono::{DateTime, NaiveDate, NaiveDateTime};
use scraper::Html;

/// Characters kept of a snippet.
pub(crate) const SNIPPET_CHARS: usize = 500;
const TITLE_CHARS: usize = 300;

/// Single-spaced, without control characters and soft hyphens, cut at a word boundary.
fn squash(text: &str, max_chars: usize) -> String {
    let text = &text.replace('\u{ad}', "");
    let mut out = String::with_capacity(text.len().min(max_chars * 4));
    let mut chars = 0;
    for word in text.split(|c: char| c.is_whitespace() || c.is_control()) {
        if word.is_empty() {
            continue;
        }
        let len = word.chars().count() + usize::from(chars > 0);
        if chars + len > max_chars {
            if chars == 0 {
                out.extend(word.chars().take(max_chars));
            }
            out.push('…');
            return out;
        }
        if chars > 0 {
            out.push(' ');
        }
        out.push_str(word);
        chars += len;
    }
    out
}

pub(crate) fn snippet(text: &str) -> String {
    squash(text, SNIPPET_CHARS)
}

pub(crate) fn title(text: &str) -> String {
    squash(text, TITLE_CHARS)
}

/// Text of an HTML fragment such as `a <strong>b</strong> &amp; c`.
pub(crate) fn strip_html(fragment: &str) -> String {
    if fragment.contains(['<', '&']) {
        Html::parse_fragment(fragment)
            .root_element()
            .text()
            .collect()
    } else {
        fragment.to_owned()
    }
}

/// ISO 8601 when the format is known, otherwise the engine's own words.
pub(crate) fn date(raw: &str) -> Option<String> {
    const DATES: [&str; 5] = ["%Y-%m-%d", "%b %d, %Y", "%B %d, %Y", "%d %b %Y", "%d.%m.%Y"];
    const DATE_TIMES: [&str; 2] = ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f"];
    let raw = squash(raw, 60);
    if raw.is_empty() {
        return None;
    }
    if DateTime::parse_from_rfc3339(&raw).is_ok() {
        return Some(raw);
    }
    if let Ok(t) = DateTime::parse_from_rfc2822(&raw) {
        return Some(t.to_rfc3339());
    }
    if let Some(t) = DATE_TIMES
        .iter()
        .find_map(|f| NaiveDateTime::parse_from_str(&raw, f).ok())
    {
        return Some(t.format("%Y-%m-%dT%H:%M:%S").to_string());
    }
    let day = DATES
        .iter()
        .find_map(|f| NaiveDate::parse_from_str(&raw, f).ok());
    Some(day.map_or(raw, |d| d.to_string()))
}

const STOPWORDS: &[&str] = &[
    "about", "am", "an", "and", "are", "as", "at", "auf", "be", "by", "can", "das", "dem", "den",
    "der", "des", "die", "do", "does", "ein", "eine", "for", "from", "für", "how", "im", "in",
    "is", "ist", "it", "mit", "not", "of", "on", "or", "that", "the", "this", "to", "und", "von",
    "was", "what", "when", "where", "which", "who", "why", "wie", "with", "zu", "zum", "zur",
];

/// Distinct lowercase content words, without stop words and `site:`-style operators.
pub(crate) fn terms(query: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for word in query.split_whitespace() {
        let operator = word.split_once(':').is_some_and(|(name, _)| {
            matches!(
                name.trim_start_matches('-'),
                "site" | "filetype" | "intitle" | "inurl" | "lang"
            )
        });
        if operator || word.starts_with('-') {
            continue;
        }
        for term in word.split(|c: char| !c.is_alphanumeric()) {
            let term = term.to_lowercase();
            if !term.is_empty() && !STOPWORDS.contains(&term.as_str()) && !out.contains(&term) {
                out.push(term);
            }
        }
    }
    out
}

/// The parts of a query in quotes, in lowercase.
pub(crate) fn phrases(query: &str) -> Vec<String> {
    let query = query.to_lowercase().replace(['“', '”', '„'], "\"");
    let parts: Vec<_> = query.split('"').collect();
    // What follows the last quote is not quoted: `5" pipe` has no phrase.
    let quoted = parts[..parts.len() - 1].iter().skip(1).step_by(2);
    let quoted = quoted.map(|p| squash(p, TITLE_CHARS));
    quoted.filter(|p| !p.is_empty()).collect()
}

/// Query language, for engines with localized editions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Language {
    English,
    German,
}

impl Language {
    pub const fn code(self) -> &'static str {
        match self {
            Self::English => "en",
            Self::German => "de",
        }
    }
    pub(crate) const fn other(self) -> Self {
        match self {
            Self::English => Self::German,
            Self::German => Self::English,
        }
    }
    /// German when the query carries an unambiguous marker, English otherwise.
    pub fn detect(query: &str) -> Self {
        // Words that also exist in English ("die", "was", "am") are left out on purpose.
        const WORDS: &[&str] = &[
            "auf", "bei", "das", "der", "ein", "eine", "einen", "für", "gegen", "ich", "im", "ist",
            "kann", "mein", "mit", "nach", "nicht", "oder", "und", "von", "wann", "warum",
            "welche", "welcher", "welches", "wer", "wie", "wird", "wo", "zum", "zur",
        ];
        const ENDINGS: &[&str] = &[
            "anwalt",
            "arzt",
            "berater",
            "geld",
            "gesetz",
            "gesetzbuch",
            "heit",
            "keit",
            "pflicht",
            "recht",
            "schaft",
            "schein",
            "steuer",
            "ung",
            "ungen",
            "vertrag",
            "werk",
            "zeiten",
        ];
        let lower = query.to_lowercase();
        let german = lower.contains(['ä', 'ö', 'ü', 'ß'])
            || lower.split(|c: char| !c.is_alphanumeric()).any(|w| {
                WORDS.contains(&w) || (w.len() > 7 && ENDINGS.iter().any(|e| w.ends_with(e)))
            });
        if german { Self::German } else { Self::English }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn dates() {
        for (raw, want) in [
            ("2026-01-02T03:04:05Z", "2026-01-02T03:04:05Z"),
            ("2025-11-05T13:21:09", "2025-11-05T13:21:09"),
            ("2026-01-02T00:00:00.0000000", "2026-01-02T00:00:00"),
            ("Thu, 17 Dec 2026 16:00:00 GMT", "2026-12-17T16:00:00+00:00"),
            ("Jan 5, 2026", "2026-01-05"),
            ("5 Jan 2026", "2026-01-05"),
            ("3 days ago", "3 days ago"),
        ] {
            assert_eq!(date(raw).as_deref(), Some(want), "{raw}");
        }
        assert_eq!(date("  "), None);
    }

    #[test]
    fn languages() {
        for q in [
            "Bundesdatenschutzgesetz",
            "wie funktioniert tokio",
            "Kündigungsfrist",
            "steuerberater kassel",
            "balkonkraftwerk",
        ] {
            assert_eq!(Language::detect(q), Language::German, "{q}");
        }
        for q in ["rust tokio tutorial", "why did the king die", "Samsung"] {
            assert_eq!(Language::detect(q), Language::English, "{q}");
        }
    }

    #[test]
    fn query_terms() {
        assert_eq!(
            terms("How to use the Tokio-runtime site:docs.rs -java tokio"),
            ["use", "tokio", "runtime"]
        );
    }

    #[test]
    fn quoted_phrases() {
        assert_eq!(
            phrases("kanzlei \"Mandanten  Portal\" „Digitale Akte“ \"x\" \"open"),
            ["mandanten portal", "digitale akte", "x"]
        );
    }

    #[test]
    fn html_fragments() {
        assert_eq!(strip_html("a <strong>b</strong> &amp; c"), "a b & c");
        assert_eq!(strip_html("plain"), "plain");
    }

    proptest! {
        #[test]
        fn squash_respects_the_limit(s in ".{0,200}", max in 1usize..50) {
            let out = squash(&s, max);
            prop_assert!(out.chars().count() <= max + 1);
            prop_assert!(!out.contains("  ") && !out.contains(char::is_control));
        }
    }
}
