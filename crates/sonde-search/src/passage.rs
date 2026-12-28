//! The parts of a page that answer a query, in place of an engine's snippet.

use crate::relevance::Coverage;

/// Shorter blocks are menus, labels and buttons.
const MIN_CHARS: usize = 40;
/// Longer blocks are split between sentences.
const BLOCK_CHARS: usize = 450;
const MAX_BLOCKS: usize = 3;

/// Text of Markdown without images, link targets and marks.
fn plain(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(at) = rest.find("](") {
        let (head, tail) = rest.split_at(at);
        let open = head.rfind('[').unwrap_or(0);
        let image = head[..open].ends_with('!');
        out.push_str(head[..open].trim_end_matches('!'));
        if !image {
            out.push_str(head[open..].trim_start_matches('['));
        }
        rest = tail.find(')').map_or("", |end| &tail[end + 1..]);
    }
    out.push_str(rest);
    out.retain(|c| !matches!(c, '*' | '`' | '|' | '#' | '\u{ad}'));
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Paragraphs, lists and table rows with the heading above them.
fn blocks(markdown: &str) -> Vec<(String, String)> {
    let mut all = Vec::new();
    let (mut heading, mut text) = (String::new(), String::new());
    let mut close = |heading: &str, text: &mut String| {
        if text.chars().count() >= MIN_CHARS {
            all.push((heading.to_owned(), text.clone()));
        }
        text.clear();
    };
    for line in markdown.lines() {
        if line.trim().is_empty() {
            close(&heading, &mut text);
        } else if line.starts_with('#') {
            close(&heading, &mut text);
            heading = plain(line);
        } else {
            for sentence in plain(line).split_inclusive(". ") {
                if text.len() + sentence.len() > BLOCK_CHARS {
                    close(&heading, &mut text);
                }
                text.push_str(sentence);
            }
            text.push(' ');
        }
    }
    close(&heading, &mut text);
    all
}

/// The blocks with the most, and the rarest, words of the query, in page order. `None` if
/// no block has more of them than `snippet`. At most `max_chars` long.
pub(crate) fn best(
    query: &Coverage,
    markdown: &str,
    snippet: &str,
    max_chars: usize,
) -> Option<String> {
    let blocks = blocks(markdown);
    let found: Vec<(Vec<bool>, Vec<bool>)> = blocks
        .iter()
        .map(|(heading, text)| (query.found_in(heading), query.found_in(text)))
        .collect();
    let rarity: Vec<f64> = (0..query.len())
        .map(|t| {
            let having = found.iter().filter(|(_, text)| text[t]).count();
            (1.0 + blocks.len() as f64 / (1 + having) as f64).ln()
        })
        .collect();
    let score = |(heading, text): &(Vec<bool>, Vec<bool>)| -> f64 {
        let words = rarity.iter().zip(heading.iter().zip(text));
        words
            .map(|(rare, (above, within))| match (within, above) {
                (true, _) => *rare,
                (false, true) => rare / 2.0,
                _ => 0.0,
            })
            .sum()
    };
    let mut ranked: Vec<(usize, f64)> = found.iter().map(score).enumerate().collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    let top = ranked.first()?.1;
    let mut left = max_chars;
    let mut chosen: Vec<usize> = ranked
        .into_iter()
        .filter(|(_, score)| *score > 0.0 && *score >= top / 2.0)
        .map(|(i, _)| i)
        .take(MAX_BLOCKS)
        .take_while(|i| {
            let len = blocks[*i].1.chars().count();
            let fits = len <= left || left == max_chars;
            left = left.saturating_sub(len);
            fits
        })
        .collect();
    chosen.sort_unstable();
    let texts: Vec<&str> = chosen.iter().map(|i| blocks[*i].1.trim()).collect();
    let passage: String = texts.join(" … ").chars().take(max_chars).collect();
    let words = |text: &str| query.found_in(text).iter().filter(|f| **f).count();
    (words(&passage) > 0 && words(&passage) >= words(snippet)).then_some(passage)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const PAGE: &str = "[Start](/) [Kontakt](/k)\n\n# Hallenbad Nord\n\n\
        ![Foto](a.jpg) Willkommen in unserem Bad, wir freuen uns auf Ihren Besuch bei uns.\n\n\
        ## Öffnungszeiten\n\n| Tag | Zeit |\n|---|---|\n| Montag bis Freitag | 6:30 bis 21:00 Uhr |\n\n\
        ## Preise\n\nErwachsene zahlen **5,50 Euro**, [Kinder](/kinder) unter sechs Jahren nichts.\n";

    #[test]
    fn the_answer_instead_of_the_welcome() {
        let ask = |query, snippet| best(&Coverage::of(query), PAGE, snippet, 900);
        let hours = ask("öffnungszeiten montag", "Willkommen").unwrap();
        assert!(hours.contains("6:30 bis 21:00 Uhr"), "{hours}");
        let price = ask("preise kinder", "").unwrap();
        assert!(
            price.ends_with("5,50 Euro, Kinder unter sechs Jahren nichts."),
            "{price}"
        );
        assert_eq!(ask("sauna", ""), None);
        assert_eq!(
            ask("preise kinder", "Preise für Kinder und Erwachsene"),
            None
        );
    }

    proptest! {
        #[test]
        fn never_panics_and_stays_short(page in "[a-zß \\[\\]()!#|*.\n]{0,600}", query in "[a-z ]{0,20}") {
            if let Some(p) = best(&Coverage::of(&query), &page, "", 300) {
                prop_assert!(p.chars().count() <= 300);
            }
        }
    }
}
