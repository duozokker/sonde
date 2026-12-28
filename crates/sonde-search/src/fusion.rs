//! Reciprocal rank fusion with domain quality and query coverage.

use crate::{
    canonical::{DomainFilter, canonical_key, clean_url},
    quality::{MAX_QUALITY, domain_quality},
    text,
};
use sonde_proto::{Citation, SearchHit};
use std::collections::HashMap;

/// Dampening constant from the original RRF paper.
pub const RRF_K: f64 = 60.0;
/// Factor for a hit that contains none of the query terms. Search engines answer
/// suspected bots with loosely related pages; this keeps them below real matches.
const MIN_COVERAGE_FACTOR: f64 = 0.6;
/// A snippet shorter than this is replaced by a longer one from another engine.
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

/// Share of `terms` found in the hit; 1.0 without terms.
fn coverage(terms: &[String], hit: &SearchHit) -> f64 {
    if terms.is_empty() {
        return 1.0;
    }
    let text = format!("{} {} {}", hit.title, hit.snippet, hit.url).to_lowercase();
    let found = terms.iter().filter(|t| text.contains(t.as_str())).count();
    found as f64 / terms.len() as f64
}

/// Merge the lists into one, best first. Hits with the same canonical URL become one
/// hit that cites every engine. Links that are not http(s) are dropped.
///
/// The score is `Σ weight / (60 + rank) × domain quality × query coverage`, scaled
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
    let terms = text::terms(query);
    let best_possible: f64 = lists
        .iter()
        .filter(|l| !l.hits.is_empty())
        .map(|l| rrf_score(l.weight, 1))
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
            let key = canonical_key(&url);
            let secure = url.scheme() == "https";
            hit.url = url.into();
            let coverage = coverage(&terms, &hit);
            let citation = Citation {
                engine: engine.clone(),
                rank,
            };

            let Some(&at) = by_key.get(&key) else {
                hit.engine.clone_from(&engine);
                hit.engines_matched = vec![engine.clone()];
                hit.citations = vec![citation];
                by_key.insert(key.clone(), merged.len());
                merged.push(Merged {
                    hit,
                    key,
                    secure,
                    best: part,
                    coverage,
                    rrf: part,
                });
                continue;
            };
            let m = &mut merged[at];
            // An engine listing the same page twice votes once, with its better rank.
            if m.hit.engines_matched.contains(&engine) {
                continue;
            }
            m.rrf += part;
            m.coverage = m.coverage.max(coverage);
            m.hit.engines_matched.push(engine.clone());
            m.hit.citations.push(citation);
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
            let (old, new) = (m.hit.snippet.len(), hit.snippet.len());
            if new > old && (better || old < THIN_SNIPPET) || better && new >= THIN_SNIPPET {
                m.hit.snippet = hit.snippet;
            }
            if (secure, better) > (m.secure, false) {
                m.secure = secure;
                m.hit.url = hit.url;
            }
        }
    }

    for m in &mut merged {
        let host = m.key.trim_start_matches("https://");
        let host = host.split(['/', ':', '?', '#']).next().unwrap_or(host);
        let factor = MIN_COVERAGE_FACTOR + (1.0 - MIN_COVERAGE_FACTOR) * m.coverage;
        m.hit.score = (m.rrf * domain_quality(host) * factor / best_possible).clamp(0.0, 1.0);
        m.hit
            .citations
            .sort_by(|a, b| (a.rank, &a.engine).cmp(&(b.rank, &b.engine)));
    }
    merged.sort_by(|a, b| {
        b.hit
            .score
            .total_cmp(&a.hit.score)
            .then_with(|| b.best.total_cmp(&a.best))
            .then_with(|| a.key.cmp(&b.key))
    });
    merged.into_iter().map(|m| m.hit).collect()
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
        assert!((top.score - expected).abs() < 1e-12);
    }

    #[test]
    fn official_rises_and_spam_sinks() {
        let fused = fuse(
            vec![list(
                "a",
                &[
                    "https://www.codegrepper.com/x",
                    "https://blog.com/x",
                    "https://github.com/a/b",
                ],
            )],
            "",
        );
        assert_eq!(
            urls(&fused),
            [
                "https://github.com/a/b",
                "https://blog.com/x",
                "https://www.codegrepper.com/x"
            ]
        );
    }

    #[test]
    fn off_topic_hits_sink() {
        let mut good = hit("https://b.com/");
        good.title = "Tokio tutorial for Rust".to_owned();
        let mut lists = list("a", &["https://a.com/rust-game"]);
        lists.hits.push(good);
        let fused = fuse(vec![lists], "rust tokio tutorial");
        assert_eq!(fused[0].url, "https://b.com/");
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
