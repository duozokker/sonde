//! Reciprocal rank fusion with domain quality and query coverage.

use crate::{
    canonical::{DomainFilter, canonical_key, clean_url},
    quality::{MAX_QUALITY, domain_quality},
    relevance::Coverage,
};
use sonde_proto::{Citation, SearchHit};
use std::collections::{HashMap, HashSet};

/// Dampening constant. The original paper merges many rankings with 60, which makes
/// neighbouring ranks nearly equal. With the few engines here that let the factors below
/// overrule a good order; see `bench/search`.
pub const RRF_K: f64 = 10.0;
/// Factor for a hit that contains none of the query terms: worth about one rank at the top.
/// Lists that miss the query altogether never get here, see `Relevance::is_unrelated`.
const MIN_COVERAGE_FACTOR: f64 = 0.9;
/// Factor for a hit with the title or text of a better one, on the same site or elsewhere.
const COPY_FACTOR: f64 = 0.7;
/// Factor for the third page of one site, squared for the fourth, and so on.
const SAME_SITE_FACTOR: f64 = 0.9;
/// A snippet shorter than this says too little to replace another one.
const THIN_SNIPPET: usize = 40;

/// Contribution of one engine that ranked a hit at `rank` (1-based).
pub fn rrf_score(weight: f64, rank: u32) -> f64 {
    weight / (RRF_K + f64::from(rank.max(1)))
}

/// Results of one engine, best first.
#[derive(Debug, Clone)]
pub struct RankedList {
    pub engine: String,
    /// Trust in this engine's ranking; 1.0 is a general web engine.
    pub weight: f64,
    pub hits: Vec<SearchHit>,
}

struct Merged {
    hit: SearchHit,
    key: String,
    secure: bool,
    best: f64,
    coverage: f64,
    rrf: f64,
}

/// Votes of the engines behind an engine such as SearXNG, beyond the one its own rank
/// stands for. An engine in `known` has a list of its own here and votes there.
fn extra_votes(hit: &SearchHit, weight: f64, known: &HashSet<String>) -> f64 {
    let behind = hit.citations.iter().skip(1);
    behind
        .filter(|c| {
            let name = c.engine.rsplit('/').next().unwrap_or(&c.engine);
            !known.contains(name)
        })
        .skip(1)
        .map(|c| rrf_score(weight, c.rank))
        .sum()
}

/// Push down what adds little to the hits above it: copies, and the third and later
/// pages of one site. `hits` is sorted by score.
fn demote_repetition(hits: &mut [Merged]) {
    let mut titles = HashSet::new();
    let mut texts = HashSet::new();
    let mut hosts: HashMap<String, i32> = HashMap::new();
    for m in hits {
        let host = host(&m.key).to_owned();
        let letters = |s: &str| -> String {
            let kept = s.chars().filter(|c| c.is_alphanumeric());
            kept.flat_map(char::to_lowercase).collect()
        };
        let (title, text) = (letters(&m.hit.title), letters(&m.hit.snippet));
        let copied_text = text.len() >= THIN_SNIPPET && !texts.insert(text);
        if !titles.insert((host.clone(), title)) | copied_text {
            m.hit.score *= COPY_FACTOR;
        }
        let earlier = hosts.entry(host).or_default();
        m.hit.score *= SAME_SITE_FACTOR.powi((*earlier - 1).max(0));
        *earlier += 1;
    }
}

fn host(key: &str) -> &str {
    let host = key.trim_start_matches("https://");
    host.split(['/', ':', '?', '#']).next().unwrap_or(host)
}

fn sort(hits: &mut [Merged]) {
    hits.sort_by(|a, b| {
        b.hit
            .score
            .total_cmp(&a.hit.score)
            .then_with(|| b.best.total_cmp(&a.best))
            .then_with(|| a.key.cmp(&b.key))
    });
}

/// Merge the lists into one, best first. Hits with the same canonical URL become one
/// hit that cites every engine. Links that are not http(s) are dropped.
///
/// The score is `Σ weight / (RRF_K + rank) × domain quality × query coverage`, scaled
/// so that 1.0 means first place in every list on an official domain.
pub fn fuse(lists: Vec<RankedList>, query: &str) -> Vec<SearchHit> {
    fuse_allowed(lists, query, &DomainFilter::default())
}

/// [`fuse`] without the hits that `filter` refuses. Engines filter too, but only this
/// makes it a guarantee.
pub(crate) fn fuse_allowed(
    lists: Vec<RankedList>,
    query: &str,
    filter: &DomainFilter,
) -> Vec<SearchHit> {
    let query = Coverage::of(query);
    let known: HashSet<String> = lists.iter().map(|l| l.engine.clone()).collect();
    let best_possible: f64 = lists
        .iter()
        .filter(|l| !l.hits.is_empty())
        .map(|l| {
            let extra = l.hits.iter().map(|h| extra_votes(h, l.weight, &known));
            rrf_score(l.weight, 1) + extra.fold(0.0, f64::max)
        })
        .sum::<f64>()
        * MAX_QUALITY;

    let mut merged: Vec<Merged> = Vec::new();
    let mut by_key: HashMap<String, usize> = HashMap::new();
    for RankedList {
        engine,
        weight,
        hits,
    } in lists
    {
        for (i, mut hit) in hits.into_iter().enumerate() {
            let Some(url) = clean_url(&hit.url).filter(|url| filter.allows(url)) else {
                continue;
            };
            let position = u32::try_from(i + 1).unwrap_or(u32::MAX);
            // Engines report the original position, which survives domain filtering.
            let rank = hit.citations.first().map_or(position, |c| c.rank.max(1));
            let part = rrf_score(weight, rank);
            let votes = part + extra_votes(&hit, weight, &known);
            let key = canonical_key(&url);
            let secure = url.scheme() == "https";
            hit.url = url.into();
            let coverage = query.share(&hit);
            let mut citations = std::mem::take(&mut hit.citations);
            if citations.is_empty() {
                citations.push(Citation {
                    engine: engine.clone(),
                    rank,
                });
            }

            let Some(&at) = by_key.get(&key) else {
                hit.engine.clone_from(&engine);
                hit.engines_matched = vec![engine.clone()];
                hit.citations = citations;
                by_key.insert(key.clone(), merged.len());
                merged.push(Merged {
                    hit,
                    key,
                    secure,
                    best: part,
                    coverage,
                    rrf: votes,
                });
                continue;
            };
            let m = &mut merged[at];
            // An engine listing the same page twice votes once, with its better rank.
            if m.hit.engines_matched.contains(&engine) {
                continue;
            }
            m.rrf += votes;
            m.coverage = m.coverage.max(coverage);
            m.hit.engines_matched.push(engine.clone());
            m.hit.citations.extend(citations);
            if m.hit.published_date.is_none() {
                m.hit.published_date = hit.published_date;
            }
            let better = part > m.best;
            if better {
                m.best = part;
                m.hit.engine.clone_from(&engine);
                if !hit.title.is_empty() {
                    m.hit.title = hit.title;
                }
            } else if m.hit.title.is_empty() {
                m.hit.title = hit.title;
            }
            // The text that says most about the query, and of two equals the much longer one.
            let words = |text: &str| query.found_in(text).iter().filter(|f| **f).count();
            let (old, new) = (words(&m.hit.snippet), words(&hit.snippet));
            let longer = hit.snippet.len() > m.hit.snippet.len() * 3 / 2;
            if hit.snippet.len() >= THIN_SNIPPET && (new > old || new == old && longer)
                || m.hit.snippet.is_empty()
            {
                m.hit.snippet = hit.snippet;
            }
            if (secure, better) > (m.secure, false) {
                m.secure = secure;
                m.hit.url = hit.url;
            }
        }
    }

    for m in &mut merged {
        let factor = MIN_COVERAGE_FACTOR + (1.0 - MIN_COVERAGE_FACTOR) * m.coverage;
        m.hit.score =
            (m.rrf * domain_quality(host(&m.key)) * factor / best_possible).clamp(0.0, 1.0);
        m.hit
            .citations
            .sort_by(|a, b| (a.rank, &a.engine).cmp(&(b.rank, &b.engine)));
    }
    sort(&mut merged);
    if filter.include().is_empty() {
        demote_repetition(&mut merged);
        sort(&mut merged);
    }
    merged
        .into_iter()
        .map(|mut m| {
            // Few enough digits to come back unchanged from a cache that stores JSON.
            m.hit.score = (m.hit.score * 1e6).round() / 1e6;
            m.hit
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn hit(url: &str) -> SearchHit {
        SearchHit {
            title: format!("title of {url}"),
            url: url.to_owned(),
            snippet: "a snippet".to_owned(),
            ..SearchHit::default()
        }
    }
    fn list(engine: &str, urls: &[&str]) -> RankedList {
        RankedList {
            engine: engine.to_owned(),
            weight: 1.0,
            hits: urls.iter().map(|u| hit(u)).collect(),
        }
    }
    fn urls(hits: &[SearchHit]) -> Vec<&str> {
        hits.iter().map(|h| h.url.as_str()).collect()
    }

    #[test]
    fn agreement_beats_a_single_first_place() {
        let fused = fuse(
            vec![
                list("a", &["https://one.com/", "https://both.com/x"]),
                list(
                    "b",
                    &["https://two.com/", "http://www.both.com/x/?utm_source=b"],
                ),
            ],
            "",
        );
        assert_eq!(
            urls(&fused),
            ["https://both.com/x", "https://one.com/", "https://two.com/"]
        );
        let top = &fused[0];
        assert_eq!(top.engines_matched, ["a", "b"]);
        assert_eq!(top.citations.len(), 2);
        assert_eq!(top.citations[0].rank, 2);
        let expected = 2.0 * rrf_score(1.0, 2) / (2.0 * rrf_score(1.0, 1) * MAX_QUALITY);
        assert!((top.score - expected).abs() < 1e-6);
    }

    #[test]
    fn official_rises_and_spam_sinks() {
        let fused = fuse(
            vec![list(
                "a",
                &[
                    "https://www.codegrepper.com/x",
                    "https://blog.com/x",
                    "https://sqlite.org/fts5.html",
                ],
            )],
            "",
        );
        assert_eq!(
            urls(&fused),
            [
                "https://sqlite.org/fts5.html",
                "https://blog.com/x",
                "https://www.codegrepper.com/x"
            ]
        );
    }

    #[test]
    fn off_topic_hits_sink() {
        let mut good = hit("https://b.com/");
        good.title = "Tokio tutorial for Rust".to_owned();
        let mut lists = list("a", &["https://a.com/game"]);
        lists.hits.push(good);
        let fused = fuse(vec![lists], "rust tokio tutorial");
        assert_eq!(fused[0].url, "https://b.com/");
    }

    #[test]
    fn a_good_order_survives_missing_words() {
        let mut lists = list("a", &["https://a.com/", "https://b.com/", "https://c.com/"]);
        lists.hits[2].title = "Zulassungsstelle online".to_owned();
        let fused = fuse(vec![lists], "zulassungsstelle online");
        assert_eq!(fused[0].url, "https://a.com/");
    }

    #[test]
    fn repetition_sinks_unless_one_site_was_asked_for() {
        let mut lists = list(
            "a",
            &[
                "https://a.com/1",
                "https://a.com/2",
                "https://a.com/3",
                "https://c.com/",
                "https://b.com/copy",
            ],
        );
        let text = "The same long text about the same thing on two sites";
        lists.hits[0].snippet = text.to_owned();
        lists.hits[4].snippet = text.to_uppercase();
        let fused = fuse(vec![lists.clone()], "");
        assert_eq!(
            urls(&fused),
            [
                "https://a.com/1",
                "https://a.com/2",
                "https://c.com/",
                "https://a.com/3",
                "https://b.com/copy"
            ]
        );
        let only = DomainFilter::new(&["a.com".to_owned(), "b.com".to_owned()], &[]).unwrap();
        let fused = fuse_allowed(vec![lists], "", &only);
        assert_eq!(fused[2].url, "https://a.com/3");
    }

    #[test]
    fn engines_behind_an_engine_vote_once_each() {
        let by = |engine: &str, rank| Citation {
            engine: engine.to_owned(),
            rank,
        };
        let found = |others: &[&str]| {
            let mut sx = list("searxng", &["https://one.com/", "https://agreed.com/"]);
            sx.hits[0].citations = vec![by("searxng", 1), by("searxng/x", 1)];
            sx.hits[1].citations = vec![by("searxng", 2)];
            let others = others.iter().map(|o| by(&format!("searxng/{o}"), 2));
            sx.hits[1].citations.extend(others);
            fuse(vec![sx, list("bing", &["https://other.com/"])], "")
        };
        assert_eq!(found(&["x", "y"])[0].url, "https://agreed.com/");
        // Bing has a list of its own and does not vote through SearXNG as well.
        assert_ne!(found(&["x", "bing"])[0].url, "https://agreed.com/");
        assert_eq!(found(&["x", "y"])[0].citations.len(), 3);
    }

    #[test]
    fn merging_keeps_the_best_parts() {
        let mut thin = hit("http://a.com/x");
        thin.snippet = "short".to_owned();
        let mut rich = hit("https://a.com/x");
        rich.snippet = "a much longer snippet that says what the page is about".to_owned();
        rich.published_date = Some("2026-01-01".to_owned());
        let one = |engine: &str, h: SearchHit| RankedList {
            engine: engine.to_owned(),
            weight: 1.0,
            hits: vec![h],
        };
        let fused = fuse(vec![one("a", thin), one("b", rich.clone())], "");
        assert_eq!(fused.len(), 1);
        assert_eq!(fused[0].engine, "a");
        assert_eq!(fused[0].url, "https://a.com/x");
        assert_eq!(fused[0].snippet, rich.snippet);
        assert_eq!(fused[0].published_date, rich.published_date);
    }

    #[test]
    fn repeated_pages_vote_once_and_bad_links_vanish() {
        let fused = fuse(
            vec![list(
                "a",
                &["https://a.com/", "https://a.com/?utm_id=1", "javascript:x"],
            )],
            "",
        );
        assert_eq!(fused.len(), 1);
        assert_eq!(fused[0].citations.len(), 1);
        assert_eq!(fused[0].citations[0].rank, 1);
    }

    /// Two lists of `n` filler pages, with the target at the given ranks (0 = absent).
    fn target_score(n: usize, ranks: [usize; 2], weights: [f64; 2]) -> f64 {
        let lists = (0..2)
            .map(|l| {
                let mut hits: Vec<_> = (0..n)
                    .map(|i| hit(&format!("https://filler{l}x{i}.com/")))
                    .collect();
                if ranks[l] > 0 {
                    hits[ranks[l] - 1] = hit("https://target.com/");
                }
                RankedList {
                    engine: format!("e{l}"),
                    weight: weights[l],
                    hits,
                }
            })
            .collect();
        fuse(lists, "")
            .into_iter()
            .find(|h| h.url == "https://target.com/")
            .map_or(0.0, |h| h.score)
    }

    proptest! {
        #[test]
        fn better_ranks_and_more_votes_never_hurt(
            a in 1usize..20, b in 0usize..20, c in 1usize..20, w0 in 0.1f64..2.0, w1 in 0.1f64..2.0,
        ) {
            let w = [w0, w1];
            let (better, worse) = (a.min(c), a.max(c));
            prop_assert!(target_score(20, [better, b], w) >= target_score(20, [worse, b], w));
            if better < worse {
                prop_assert!(rrf_score(w0, better as u32) > rrf_score(w0, worse as u32));
            }
            prop_assert!(target_score(20, [a, c], w) > target_score(20, [a, 0], w));
        }

        #[test]
        fn output_is_sorted_unique_and_order_independent(
            a in prop::collection::vec(0u8..12, 0..12), b in prop::collection::vec(0u8..12, 0..12),
        ) {
            let make = |name: &str, ids: &[u8]| {
                let urls: Vec<_> = ids.iter().map(|i| format!("https://site{i}.com/p")).collect();
                list(name, &urls.iter().map(String::as_str).collect::<Vec<_>>())
            };
            let ab = fuse(vec![make("a", &a), make("b", &b)], "page");
            prop_assert!(ab.windows(2).all(|w| w[0].score >= w[1].score));
            prop_assert!(ab.iter().all(|h| (0.0..=1.0).contains(&h.score)));
            let mut seen = urls(&ab);
            seen.sort_unstable();
            seen.dedup();
            prop_assert_eq!(seen.len(), ab.len());
            let ba = fuse(vec![make("b", &b), make("a", &a)], "page");
            prop_assert_eq!(urls(&ab), urls(&ba));
        }
    }
}
