//! Names of people and what they do, in lines of German and English text.
//!
//! Reading the officers out of an imprint is ported from impressum-parser and
//! german-impressum-extractor (both MIT).

use crate::{company::legal_form, page::Line};
use regex::Regex;
use std::{collections::HashSet, sync::LazyLock};

pub(crate) fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("constant pattern")
}

/// What those who run a company are called in an imprint.
pub(crate) static OFFICER: LazyLock<Regex> = LazyLock::new(|| {
    regex(concat!(
        r"(?i)\b(?:gesch[äa]e?ftsf[üu]e?hr(?:er|ung|ende)\p{L}*(?: (?:gesellschafter|partner)\p{L}*)?",
        r"|vorst[äa]nd(?:e|s(?:vorsitzende|mitglied)\p{L}*)?|vertreten durch|vertretungsberechtigt\p{L}*",
        r"|(?:kanzlei)?inhaber(?:in)?|pers[öo]e?nlich haftende\p{L}* gesellschafter\p{L}*",
        r"|managing directors?|board of directors|(?:executive|management) board|business executives?",
        r"|prokurist(?:in|en)?|ceo|owner)\b|^partner(?:in|innen)?\b|\bpartner(?:in|innen)?:",
    ))
});
/// Who watches over them or writes the website does not run the company.
static OTHERS: LazyLock<Regex> = LazyLock::new(|| {
    regex(r"(?i)aufsichtsr[aä]t|supervisory|verantwortlich|redaktion|kammer|haftung")
});
/// Words that make a line somebody's job.
static ROLE: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"(?i)geschäftsführ|inhaber|vorstand|vorsitz|prokurist|\bpartner(?:in)?\b|gründer|gesellschafter|steuerberat|steuerfach|steuerassist|rechtsanw|anwält|fachanwalt|wirtschaftsprüf|bilanzbuch|buchhalt|lohn|assisten|leiter|leitung|referent|sachbearbeit|sekret|berater|auszubildende|\bazubi|meister|ingenieur|architekt|entwickler|techniker|kauf(?:mann|frau)|fachwirt|betriebswirt|ansprechpartner|empfang|notar|\barzt|ärzt|therapeut|manager|direct|\bhead\b|\bchief\b|\bc[etfopm]o\b|founder|\bowner\b|president|engineer|developer|consultant|counsel|officer|\blead\b|lawyer|attorney|accountant|advisor|specialist|designer|producer|\bsupport\b|\bsales\b|marketing|vertrieb|chair",
    )
});
/// Given names of at least two known people in Germany, its neighbours, Turkey, Britain and
/// the US, from Wikidata. German writes every noun with a capital: without this list most
/// headings would be people.
static GIVEN: LazyLock<HashSet<&str>> =
    LazyLock::new(|| include_str!("../data/given_names.txt").lines().collect());

/// Words that stand next to a name and are none.
const NOT_A_NAME: &str = " ag als amtsgericht aufsichtsrat behörde board co company corporation data datenschutz \
deutschland director edition email fax foundation gesellschaft gesellschafter gesellschafterin gmbh group \
gruppe geschäftsführer geschäftsführerin geschäftsführung gbr handelsregister holding impressum inc inhaber \
inhaberin kanzlei kg kontakt license linkedin llc llp ltd management manager mbh mobil niederlassung ohg office \
online partner partnerin partnerschaft partg prokurist prokuristin registergericht rechtsanwalt rechtsanwälte \
rechtsanwältin se service sitz software steuerberater steuerberaterin steuerberatung stiftung straße support \
team telefon tel ug umsatzsteuer und unternehmen verein vorstand website wirtschaftsprüfer wirtschaftsprüferin \
xing ";

const PARTICLES: &str =
    " von v. van vom zu zum zur de del della di da dos den der ten ter la le el al bin ";

static TITLE: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"(?i)^(?:(?:dipl\.?|diplom)-[\p{L}.]+(?:\s*\((?:fh|ba|dh|uni)\))?\s+|(?:herrn?|frau|mr|mrs|ms|prof|professor|dr|dres|pd|priv|doz|dipl|mag|ing|rer|pol|oec|jur|iur|med|dent|phil|nat|publ|h|c|hc|mult|habil|kfm|kffr|kaufm|betriebsw|volksw|finw|wirt|inf|bw|stb|stbin|wp|wpin|vbp|ra|rain|rechtsanw[aä]lt(?:in)?|steuerberater(?:in)?|wirtschaftsprüfer(?:in)?|univ|techn|dott|sir)(?:\.-?|[/·]|\s+|$)|\((?:fh|ba|dh|uni)\)\s+)",
    )
});
/// `Kim Muster Steuerberater`, `Kim Muster MBA LL.M.`
static BEHIND: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"(?i)(?:\s+(?:(?:steuerberater|rechtsanw[aä]lt|wirtschaftsprüfer)(?:in)?|ll\.? ?[mb]\.?|[mb]\.? ?(?:sc|a)\.?|mba|und|and))+$",
    )
});

/// What is left of `text` without the titles it starts with.
pub(crate) fn untitled(mut text: &str) -> &str {
    while let Some(title) = TITLE.find(text).filter(|t| t.end() > 0) {
        text = text[title.end()..].trim_start_matches(['-', '.', ' ', ',', '/', '·']);
    }
    text
}

/// The bare name when `text` is one: two to five capitalised words, titles removed. The
/// dagger marks the dead.
pub(crate) fn name(text: &str) -> Option<String> {
    if text.contains('†') {
        return None;
    }
    let rest = untitled(text.trim_matches(|c: char| !c.is_alphanumeric() && !"(.".contains(c)));
    // Degrees behind the name: `Kim Muster, LL.M.`
    let rest = rest.split([',', '(', '|']).next()?;
    let rest = BEHIND.replace(rest.trim(), "");
    let mut words: Vec<&str> = rest.split_whitespace().collect();
    // `Betriebswirt Kim Muster`
    if words.len() > 2 && !is_given(words[0]) && is_given(words[1]) {
        words.remove(0);
    }
    if !(2..=5).contains(&words.len()) || rest.len() > 50 || rest.contains(':') {
        return None;
    }
    let part = |w: &str| {
        let letters = w.trim_end_matches('.');
        w.starts_with(char::is_uppercase)
            && letters
                .chars()
                .all(|c| c.is_alphabetic() || "-'’".contains(c))
            && (letters.chars().count() > 1 || w.ends_with('.'))
            && !NOT_A_NAME.contains(&format!(" {} ", letters.to_lowercase()))
    };
    let last = words.len() - 1;
    let particle = |w: &str| PARTICLES.contains(&format!(" {} ", w.to_lowercase()));
    let fits = |(i, w): (usize, &&str)| part(w) || (i > 0 && i < last && particle(w));
    // ERIKA MUSTERMANN is a heading, GDPR FAQ is not a name.
    let loud = |w: &str| w.chars().count() > 1 && !w.contains(char::is_lowercase);
    let short = words.iter().any(|w| w.chars().count() < 4) && !is_given(words[0]);
    if !words.iter().enumerate().all(fits)
        || words[last].ends_with('.')
        || short && words.iter().any(|w| loud(w))
    {
        return None;
    }
    let calm = |w: &str| {
        let parts = w.split('-').map(|part| {
            let (first, rest) = part.split_at(part.chars().next().map_or(0, char::len_utf8));
            first.to_owned() + &rest.to_lowercase()
        });
        parts.collect::<Vec<_>>().join("-")
    };
    let words = words
        .iter()
        .map(|w| if loud(w) { calm(w) } else { (*w).to_owned() });
    Some(words.collect::<Vec<_>>().join(" "))
}

fn is_given(word: &str) -> bool {
    let first = word.split('-').next().unwrap_or(word).to_lowercase();
    GIVEN.contains(first.as_str())
}

/// Whether `text` has more to show for `name` than capital letters.
pub(crate) fn likely(text: &str, name: &str) -> bool {
    text.contains("Dr.") || text.contains("Prof.") || name.split(' ').next().is_some_and(is_given)
}

/// The job in a short line, when it is one.
pub(crate) fn role(text: &str) -> Option<String> {
    let text = text.trim_matches(['|', '-', '–', '·', ',', ':', '/', ' ']);
    let text = if text.contains('(') {
        text
    } else {
        text.trim_end_matches(')')
    };
    let short = (2..=110).contains(&text.len()) && text.split_whitespace().count() <= 12;
    let sentence = text.ends_with(['.', '!', '?']) || text.contains(". ") || text.contains('@');
    (short && !sentence && ROLE.is_match(text)).then(|| text.to_owned())
}

/// `A, B und C` as names, as long as every part is one, and which of them are [`likely`].
/// Remarks in brackets do not count.
fn names(text: &str) -> Vec<(String, bool)> {
    static REMARK: LazyLock<Regex> = LazyLock::new(|| regex(r"\([^)†]*\)"));
    static AND: LazyLock<Regex> =
        LazyLock::new(|| regex(r"\s*[,;|&•]\s*|\s+(?:[/·]|und|and|sowie)\s+"));
    let text = REMARK.replace_all(text, "");
    let parts = AND.split(&text).map(|part| (part, name(part)));
    // `Kim Muster, LL.M., Alex Beispiel`
    parts
        .take_while(|(part, name)| {
            name.is_some() || part.trim().is_empty() || part.contains(['.', '†'])
        })
        .filter_map(|(part, name)| {
            let sure = likely(part, name.as_ref()?);
            Some((name?, sure))
        })
        .collect()
}

/// Everyone named after "Geschäftsführer", "Vertreten durch" and the like, on the same line or
/// on those below, with the number of the line and the label.
pub(crate) fn officers(lines: &[Line]) -> Vec<(usize, String, String)> {
    let mut found = Vec::new();
    for (i, Line { text, .. }) in lines.iter().enumerate() {
        let labels: Vec<_> = OFFICER.find_iter(text).collect();
        let (Some(first), Some(last)) = (labels.first(), labels.last()) else {
            continue;
        };
        if OTHERS.is_match(&text[..last.start()]) {
            continue;
        }
        let colon = text.contains(':');
        let said = labels.iter().rev().find_map(|label| {
            let rest = text[label.end()..].trim_start();
            // "Geschäftsführer der Muster GmbH: Erika Muster"
            let (about, rest) = match rest.strip_prefix(':') {
                Some(rest) => ("", rest),
                None => rest.rsplit_once(": ").unwrap_or(("", rest)),
            };
            let mut names = names(rest);
            names.retain(|(_, sure)| (colon || *sure) && !OTHERS.is_match(about));
            (!names.is_empty()).then_some((label, names))
        });
        let called = |label: &regex::Match<'_>| label.as_str().trim_end_matches(':').to_owned();
        if let Some((label, names)) = said {
            found.extend(names.into_iter().map(|(n, _)| (i, n, called(label))));
            continue;
        }
        // Each on a line of their own, maybe with their profession. But "Geschäftsführer" below
        // a name is about that one.
        let heading = first.start() == 0 && !text.contains(['·', '|', ',']) || text.ends_with(':');
        let mut above = lines[..i].iter().rev().take(3).map(|l| &l.text);
        let above = above.find(|t| role(t).is_none() || name(t).is_some());
        let card = !colon && above.is_some_and(|t| name(t).is_some_and(|n| likely(t, &n)));
        let long = !text.ends_with(':') && text[last.end()..].split_whitespace().count() > 3;
        if !heading || card || long {
            continue;
        }
        let before = found.len();
        for (j, Line { text, .. }) in lines.iter().enumerate().skip(i + 1).take(24) {
            let mut names = names(text);
            // A rare name in its place. What follows it is a job: `Dr. Kim Muster, Human Resources`.
            if let Some((_, sure)) = names.first_mut() {
                *sure |= colon && (j == i + 1 || ROLE.is_match(text));
            }
            names.retain(|(_, sure)| *sure);
            let goes_on = if found.len() == before {
                legal_form(text).is_some()
            } else {
                role(text).is_some()
            };
            if names.is_empty() && !goes_on && !text.contains('†') || OTHERS.is_match(text) {
                break;
            }
            found.extend(names.into_iter().map(|(n, _)| (j, n, called(last))));
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_but_no_headings() {
        for (text, wanted) in [
            (
                "Prof. Dr. Erika von der Heide, Steuerberaterin",
                Some("Erika von der Heide"),
            ),
            (
                "Frau Dipl.-Betriebswirtin (FH) Anna-Lena Groß",
                Some("Anna-Lena Groß"),
            ),
            (
                "Dr. Franz-Stephan v. Muster (WP/RA/StB)",
                Some("Franz-Stephan v. Muster"),
            ),
            ("Betriebswirt Max Beispiel", Some("Max Beispiel")),
            ("KIM MUSTER-BEISPIEL MBA", Some("Kim Muster-Beispiel")),
            ("Dr. Xaxa Quuxmann", Some("Xaxa Quuxmann")),
            ("Digitale Transformation", None),
            ("Gesetzliche Berufsbezeichnung", None),
            ("Max Beispiel GmbH", None),
            ("Max Beispiel †", None),
            ("GDPR FAQ", None),
            ("Unsere Leistungen im Überblick", None),
        ] {
            let found = name(text).filter(|n| likely(text, n));
            assert_eq!(found.as_deref(), wanted, "{text}");
        }
    }

    #[test]
    fn officers_but_no_supervisors() {
        let found = |text: &str| {
            let line = |text: &str| Line {
                text: text.into(),
                ..Line::default()
            };
            let lines: Vec<_> = text.split('/').map(line).collect();
            let names = officers(&lines).into_iter().map(|(_, name, _)| name);
            names.collect::<Vec<_>>().join(", ")
        };
        for text in [
            "Geschäftsführer der Muster GmbH: Erika Muster",
            "Muster KG, vertreten durch:/Muster Verwaltungs GmbH/Karl Muster †/Erika Muster",
            "Persönlich haftende Gesellschafterin: Erika Muster",
            "Vertreten durch Erika Muster (Geschäftsführerin)",
            "Vorstand:/Dr. Erika Muster, Human Resources, Legal Affairs",
            "Vorstand: Erika Muster, Aufsichtsrat: Otto Rat",
            "Vorstand:/Erika Muster/Vorsitzender des Aufsichtsrates:/Otto Rat",
            "Gesellschafter: Karl Muster († 2020) und Muster AG/Vertreten durch den Vorstand (Board) der Muster AG aus Musterstadt:/Erika Muster, Vorsitz",
        ] {
            assert_eq!(found(text), "Erika Muster", "{text}");
        }
        for text in [
            "Vorsitzender des Aufsichtsrats und früherer Vorstand: Otto Rat",
            "Verantwortlich für den Inhalt/Otto Rat",
            "Max Beispiel/Geschäftsführer/Otto Rat/Lohnbuchhalter",
            "Geschäftsführer/Steuerberater/Otto Rat/Lohnbuchhalter",
        ] {
            assert_eq!(found(text), "", "{text}");
        }
    }
}
