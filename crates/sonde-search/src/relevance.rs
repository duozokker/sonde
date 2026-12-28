//! Whether hits have anything to do with the query.
//!
//! Search engines answer addresses they distrust with well-formed results that match only
//! the most generic word: dentists somewhere else for `zahnarzt hamburg altona`.
//! Everything here prefers to accept: a page counts as containing a word when it has an
//! inflected, compounded, misspelled or differently accented form of it.

use crate::text::{self, Language};
use sonde_proto::SearchHit;

/// Fewer hits prove nothing.
const MIN_HITS: usize = 5;
/// Shorter words are too often left out of titles and snippets.
const LONG: usize = 5;
const MIN_WORD: usize = 3;
/// Words that make a text English. None of them is also German.
const ENGLISH: [&str; 6] = ["the", "and", "of", "with", "your", "for"];

/// Lowercase without accents, once with `ü` as `ue` and once as `u`.
struct Folded {
    long: String,
    short: String,
}

impl Folded {
    fn new(text: &str) -> Self {
        let mut long = String::with_capacity(text.len() + 8);
        let mut short = String::with_capacity(text.len());
        for c in text.chars().flat_map(char::to_lowercase) {
            let (l, s) = match c {
                'ä' => ("ae", "a"),
                'ö' => ("oe", "o"),
                'ü' => ("ue", "u"),
                'ß' => ("ss", "ss"),
                'à' | 'á' | 'â' | 'ã' | 'å' | 'ą' => ("a", "a"),
                'ç' | 'ć' | 'č' => ("c", "c"),
                'è' | 'é' | 'ê' | 'ë' | 'ę' | 'ě' => ("e", "e"),
                'ì' | 'í' | 'î' | 'ï' => ("i", "i"),
                'ł' => ("l", "l"),
                'ñ' | 'ń' | 'ň' => ("n", "n"),
                'ò' | 'ó' | 'ô' | 'õ' | 'ø' | 'ő' => ("o", "o"),
                'ř' => ("r", "r"),
                'ś' | 'š' => ("s", "s"),
                'ù' | 'ú' | 'û' | 'ů' | 'ű' => ("u", "u"),
                'ý' | 'ÿ' => ("y", "y"),
                'ź' | 'ż' | 'ž' => ("z", "z"),
                // Combining accents of decomposed text.
                '\u{300}'..='\u{36f}' => ("", ""),
                other => {
                    long.push(other);
                    short.push(other);
                    continue;
                }
            };
            long.push_str(l);
            short.push_str(s);
        }
        Self { long, short }
    }
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
}

/// Equal but for one letter changed, added, dropped or swapped with its neighbour.
fn one_typo_apart(a: &[u8], b: &[u8]) -> bool {
    let start = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let (a, b) = (&a[start..], &b[start..]);
    let end = a
        .iter()
        .rev()
        .zip(b.iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    match (&a[..a.len() - end], &b[..b.len() - end]) {
        ([] | [_], [] | [_]) => true,
        ([x, y], [v, w]) => x == w && y == v,
        _ => false,
    }
}

/// The start of a long word that its inflections and compounds share.
fn stem(term: &str) -> &str {
    let len = LONG.max((term.len() * 3).div_ceil(5));
    term.get(..len).unwrap_or(term)
}

/// Beginnings of words, without accents, that a page about `term` can have: `münchen` is
/// also `muenchen`, and the other way round.
pub(crate) fn prefixes(term: &str) -> Vec<String> {
    let Folded { long, short } = Folded::new(term);
    let undone = long
        .replace("ae", "a")
        .replace("oe", "o")
        .replace("ue", "u");
    let mut all: Vec<_> = [long, short, undone]
        .iter()
        .map(|t| stem(t).to_owned())
        .collect();
    all.sort_unstable();
    all.dedup();
    all
}

/// `text` has `term`, a word with the same stem, or one spelled almost the same.
fn contains(text: &str, term: &str) -> bool {
    if text.contains(term) {
        return true;
    }
    // A number that differs in one digit is another number.
    if term.len() < LONG || term.bytes().any(|b| b.is_ascii_digit()) {
        return false;
    }
    let stem = stem(term);
    words(text).any(|w| w.starts_with(stem) || one_typo_apart(w.as_bytes(), term.as_bytes()))
}

struct Term {
    folded: Folded,
    accented: bool,
}

impl Term {
    fn new(term: String) -> Self {
        Self {
            accented: !term.is_ascii(),
            folded: Folded::new(&term),
        }
    }
    fn is_in(&self, page: &Folded) -> bool {
        contains(&page.long, &self.folded.long) || contains(&page.short, &self.folded.short)
    }
    fn is_long(&self) -> bool {
        self.folded.long.len() >= LONG
    }
}

fn page(hit: &SearchHit) -> Folded {
    Folded::new(&format!("{} {} {}", hit.title, hit.snippet, hit.url))
}

/// Share of the words of a query that a hit has, in whatever form.
pub(crate) struct Coverage(Vec<Term>);

impl Coverage {
    pub fn of(query: &str) -> Self {
        Self(text::terms(query).into_iter().map(Term::new).collect())
    }
    pub fn len(&self) -> usize {
        self.0.len()
    }
    /// Which of the words `text` has.
    pub fn found_in(&self, text: &str) -> Vec<bool> {
        let text = Folded::new(text);
        self.0.iter().map(|t| t.is_in(&text)).collect()
    }
    /// 1.0 for a query without words.
    pub fn share(&self, hit: &SearchHit) -> f64 {
        if self.0.is_empty() {
            return 1.0;
        }
        let page = page(hit);
        self.0.iter().filter(|t| t.is_in(&page)).count() as f64 / self.0.len() as f64
    }
}

/// The words of one query that can be looked for in its hits.
pub(crate) struct Relevance {
    terms: Vec<Term>,
    german: bool,
    /// The query itself uses an English function word.
    english: bool,
}

impl Relevance {
    pub fn new(query: &str) -> Self {
        let terms = text::terms(query)
            .into_iter()
            .map(Term::new)
            // Numbers are often missing from snippets, and other scripts do not
            // separate or inflect words like this.
            .filter(|t| {
                t.folded.long.len() >= MIN_WORD
                    && t.folded.long.bytes().all(|b| b.is_ascii_alphabetic())
            })
            .collect();
        Self {
            terms,
            german: Language::detect(query) == Language::German,
            english: words(&query.to_lowercase()).any(|w| ENGLISH.contains(&w)),
        }
    }

    /// The hits match one word of the query, and at least half of its longer words
    /// appear in almost none of them.
    pub fn is_unrelated(&self, hits: &[SearchHit]) -> bool {
        let long: Vec<&Term> = self.terms.iter().filter(|t| t.is_long()).collect();
        if long.len() < 2 || hits.len() < MIN_HITS {
            return false;
        }
        // Bing answers some clients with hits for the first word alone. Hits in another
        // language than the query look the same, so the query has to be English.
        if self.english && !hits.iter().any(|hit| self.supports(hit)) {
            return true;
        }
        let pages: Vec<Folded> = hits.iter().map(page).collect();
        let (found, missing): (Vec<&Term>, Vec<&Term>) = long
            .iter()
            .partition(|t| pages.iter().filter(|p| t.is_in(p)).count() * 10 > pages.len());
        if missing.len() * 2 < long.len() {
            return false;
        }
        // Not one of the words: sign-up pages for a weather warning. Even answers in
        // another language repeat a name or two.
        if found.is_empty() {
            return true;
        }
        // Hits in another language than the query lack its words too. English answers to
        // other languages are the common case, so they need proof that the query is
        // English: one of its words used as a common noun.
        let english = |p: &&Folded| words(&p.short).any(|w| ENGLISH.contains(&w));
        if pages.iter().filter(english).count() * 2 < pages.len() {
            return true;
        }
        let common_noun = |t: &&Term| {
            let used = |h: &&SearchHit| {
                [&h.title, &h.snippet]
                    .iter()
                    .any(|text| words(text).any(|w| w.starts_with(&t.folded.short)))
            };
            hits.iter().filter(used).count() * 3 >= hits.len()
        };
        !self.german && !missing.iter().any(|t| t.accented) && found.iter().any(common_noun)
    }

    /// The hit has at least half of the query's words. Single words always pass.
    pub fn supports(&self, hit: &SearchHit) -> bool {
        self.terms.len() < 2 || self.matched(&page(hit)) * 2 >= self.terms.len()
    }

    /// The hit is about the query: most of its words, and one of them in the title.
    pub fn is_about(&self, hit: &SearchHit) -> bool {
        self.terms.len() < 2
            || (self.matched(&page(hit)) * 2 > self.terms.len()
                && self.matched(&Folded::new(&hit.title)) > 0)
    }

    fn matched(&self, page: &Folded) -> usize {
        self.terms.iter().filter(|t| t.is_in(page)).count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{DENTISTS_ELSEWHERE, FIRMS_IN_MAINZ, hits};
    use proptest::prelude::*;

    fn unrelated(query: &str, found: &[(&str, &str, &str)]) -> bool {
        Relevance::new(query).is_unrelated(&hits(found))
    }

    #[test]
    fn answers_for_the_first_word_alone_are_unrelated() {
        let best = [
            (
                "Best Buy | Official Online Store",
                "https://www.bestbuy.com/",
                "Shop now & save.",
            ),
            (
                "BEST | English meaning",
                "https://dictionary.example/best",
                "of the highest quality",
            ),
            ("BESTSECRET", "https://bestsecret.example/", "Members only."),
            (
                "Best - Wikipedia",
                "https://en.wikipedia.org/wiki/Best",
                "Best or The Best may refer to",
            ),
            (
                "BEST | Definition",
                "https://words.example/best",
                "excelling all others",
            ),
        ];
        assert!(unrelated("best crm for small agencies", &best));
        assert!(!unrelated("best", &best));
    }

    #[test]
    fn answers_without_any_word_of_the_query_are_unrelated() {
        let signup = (
            "LinkedIn: Log In or Sign Up",
            "https://www.linkedin.com/signup",
            "Manage your professional identity and engage with your network.",
        );
        assert!(unrelated("wetterwarnung deutschland", &[signup; 5]));
        assert!(!unrelated("wetterwarnung", &[signup; 5]));
    }

    #[test]
    fn answers_for_another_place_are_unrelated() {
        assert!(unrelated("zahnarzt hamburg altona", DENTISTS_ELSEWHERE));
        assert!(unrelated("steuerberater münchen", FIRMS_IN_MAINZ));
        assert!(unrelated("steuerberater muenchen", FIRMS_IN_MAINZ));
        let plumbers = [
            (
                "Plumbers in Leeds",
                "https://a.uk/",
                "Find a local plumber for the job.",
            ),
            (
                "Emergency plumber",
                "https://b.uk/",
                "Our plumbers and heating engineers.",
            ),
            (
                "Leeds Plumbing",
                "https://c.uk/",
                "Call a trusted plumber with your problem.",
            ),
            (
                "Boiler repair",
                "https://d.uk/",
                "The plumber of choice for Yorkshire.",
            ),
            (
                "Drains",
                "https://e.uk/",
                "A plumber and a drain expert for your home.",
            ),
        ];
        assert!(unrelated("plumber austin texas", &plumbers));
    }

    #[test]
    fn the_same_answers_fit_their_own_place() {
        assert!(!unrelated("zahnarzt rangendingen", DENTISTS_ELSEWHERE));
        assert!(!unrelated("steuerberater mainz", FIRMS_IN_MAINZ));
    }

    #[test]
    fn spelling_and_inflection_are_no_reason() {
        let munich = [
            (
                "Steuerkanzlei Huber",
                "https://huber-muenchen.de/",
                "Steuerberatung",
            ),
            (
                "Kanzlei Maier",
                "https://maier.de/",
                "Steuerberater im Münchner Westen",
            ),
            (
                "StB Schulz",
                "https://schulz.de/",
                "Ihre Steuerberaterin in MÜNCHEN",
            ),
            (
                "Kanzlei Lang",
                "https://lang.de/",
                "Steuerberatungsgesellschaft Mu\u{308}nchen",
            ),
            (
                "Kanzlei Roth",
                "https://roth.de/munchen",
                "Steuern und Beratung",
            ),
        ];
        for query in [
            "steuerberater münchen",
            "steuerberater muenchen",
            "steuerberater munchen",
            "steuerberater müncehn",
            "steuerbertaer münchen",
        ] {
            assert!(!unrelated(query, &munich), "{query}");
        }
    }

    #[test]
    fn short_queries_few_hits_and_filler_words_are_no_reason() {
        assert!(!unrelated("hamburg", DENTISTS_ELSEWHERE));
        assert!(!unrelated("zahnarzt ulm", DENTISTS_ELSEWHERE));
        assert!(!unrelated(
            "zahnarzt hamburg altona",
            &DENTISTS_ELSEWHERE[..4]
        ));
        assert!(!unrelated(
            "zahnarzt rangendingen erfahrungen",
            DENTISTS_ELSEWHERE
        ));
        assert!(!unrelated("zahnarzt 72414 20457", DENTISTS_ELSEWHERE));
        assert!(!unrelated(
            "東京の天気予報 大阪の天気予報",
            DENTISTS_ELSEWHERE
        ));
    }

    #[test]
    fn answers_in_english_to_another_language_are_kept() {
        let paris = [
            (
                "Paris travel guide",
                "https://a.com/",
                "The best of Paris and the Louvre.",
            ),
            (
                "Visit Paris",
                "https://b.com/",
                "Plan your trip to Paris with the locals.",
            ),
            (
                "Paris landmarks",
                "https://c.com/",
                "History of the tower and the city.",
            ),
            (
                "Paris in a day",
                "https://d.com/",
                "A walk for the whole family.",
            ),
            (
                "Hotels in Paris",
                "https://e.com/",
                "Find a hotel with the best view.",
            ),
        ];
        assert!(!unrelated("paris geschichte sehenswuerdigkeiten", &paris));
        assert!(!unrelated("paris sehenswürdigkeiten", &paris));
    }

    #[test]
    fn single_hits() {
        let r = Relevance::new("steuerberater münchen");
        let found = hits(&[
            (
                "Codename",
                "https://a.org/",
                "List of code names of the war",
            ),
            (
                "München",
                "https://b.org/",
                "Landeshauptstadt des Freistaates Bayern",
            ),
            (
                "Max Huber",
                "https://c.org/",
                "Politiker und Steuerberater aus München",
            ),
            (
                "Steuerberater",
                "https://d.org/",
                "Beruf; Kammern in München und Berlin",
            ),
        ]);
        let pass = |f: &dyn Fn(&SearchHit) -> bool| found.iter().map(f).collect::<Vec<_>>();
        assert_eq!(pass(&|h| r.supports(h)), [false, true, true, true]);
        assert_eq!(pass(&|h| r.is_about(h)), [false, false, false, true]);
        assert!(Relevance::new("münchen").is_about(&found[0]));
    }

    #[test]
    fn coverage_sees_through_spelling() {
        let share = |query: &str, title: &str| {
            Coverage::of(query).share(&hits(&[(title, "https://a.com/", "")])[0])
        };
        assert_eq!(
            share("steuerberater muenchen", "Steuerberatung in München"),
            1.0
        );
        assert_eq!(
            share("steuerberater münchen", "Steuerberater Muenchen"),
            1.0
        );
        assert_eq!(share("zahnarzt 20457", "Zahnarzt 20458"), 0.5);
        assert_eq!(share("", "x"), 1.0);
        assert_eq!(share("погода москва", "Погода в Лондоне"), 0.5);
    }

    proptest! {
        #[test]
        fn hits_with_every_word_always_pass(
            query in prop::collection::vec("[a-zäöüß]{3,14}", 1..6), n in 1usize..12,
        ) {
            let query = query.join(" ");
            let r = Relevance::new(&query);
            let upper = query.to_uppercase();
            let found = hits(&vec![(upper.as_str(), "https://a.com/", ""); n]);
            prop_assert!(!r.is_unrelated(&found));
            prop_assert!(r.supports(&found[0]) && r.is_about(&found[0]));
        }

        #[test]
        fn hostile_text_never_panics(query in ".{0,80}", title in ".{0,80}", snippet in ".{0,80}") {
            let r = Relevance::new(&query);
            let found = hits(&[(title.as_str(), "https://a.com/", snippet.as_str()); 5]);
            r.is_unrelated(&found);
            r.is_about(&found[0]);
        }
    }
}
