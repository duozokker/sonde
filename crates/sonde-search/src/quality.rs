//! Static per-domain trust factor.

use crate::canonical::host_matches;

const OFFICIAL: f64 = 1.15;
const DOCS: f64 = 1.10;
const SPAM: f64 = 0.5;
/// Largest value [`domain_quality`] returns.
pub(crate) const MAX_QUALITY: f64 = OFFICIAL;

/// Primary sources, subdomains included.
const OFFICIAL_DOMAINS: &[&str] = &[
    "admin.ch",
    "arxiv.org",
    "bund.de",
    "docs.rs",
    "europa.eu",
    "gesetze-im-internet.de",
    "go.dev",
    "gv.at",
    "ietf.org",
    "kernel.org",
    "kubernetes.io",
    "nodejs.org",
    "postgresql.org",
    "python.org",
    "rfc-editor.org",
    "rust-lang.org",
    "sqlite.org",
    "w3.org",
    "whatwg.org",
    "who.int",
    "wikipedia.org",
];

/// Public suffixes reserved for governments and universities.
const OFFICIAL_SUFFIXES: &[&str] = &[
    "ac.at", "ac.jp", "ac.uk", "edu", "edu.au", "gc.ca", "gouv.fr", "gov", "gov.au", "gov.uk",
    "mil",
];

const DOCS_LABELS: &[&str] = &["developer", "developers", "docs"];

/// Sites that republish Stack Overflow, GitHub or Wikipedia content.
const SPAM_DOMAINS: &[&str] = &[
    "9to5answer.com",
    "bleepcoder.com",
    "codegrepper.com",
    "coderedirect.com",
    "codetd.com",
    "giters.com",
    "githubhot.com",
    "githubmemory.com",
    "githubplus.com",
    "gitmemory.cn",
    "gitmemory.com",
    "issueexplorer.com",
    "it-swarm.dev",
    "it-swarm.com.de",
    "itnan.ru",
    "newbedev.com",
    "programmerall.com",
    "programmersought.com",
    "qastack.com.de",
    "solveforum.com",
    "stackoom.com",
    "stackovergo.com",
    "wiki2.org",
    "wikizero.com",
];

/// Ranking factor: above 1 for official sources and documentation hosts, below 1
/// for known scraper mirrors, 1 otherwise. A boost is worth two or three ranks near the top.
pub fn domain_quality(host: &str) -> f64 {
    let any = |list: &[&str]| list.iter().any(|d| host_matches(host, d));
    if any(SPAM_DOMAINS) {
        SPAM
    } else if any(OFFICIAL_DOMAINS) || any(OFFICIAL_SUFFIXES) {
        OFFICIAL
    } else if host
        .split_once('.')
        .is_some_and(|(label, rest)| DOCS_LABELS.contains(&label) && rest.contains('.'))
    {
        DOCS
    } else {
        1.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiers() {
        for official in [
            "de.wikipedia.org",
            "www.gesetze-im-internet.de",
            "doc.rust-lang.org",
            "www.nasa.gov",
            "cs.stanford.edu",
            "www.legislation.gov.uk",
        ] {
            assert_eq!(domain_quality(official), OFFICIAL, "{official}");
        }
        assert_eq!(domain_quality("docs.stripe.com"), DOCS);
        assert_eq!(domain_quality("developer.mozilla.org"), DOCS);
        assert_eq!(domain_quality("www.codegrepper.com"), SPAM);
        for plain in [
            "example.com",
            "docs.com",
            // Anyone can publish there, and most queries are not about code.
            "github.com",
            "notgithub.com",
            "gov.example.com",
        ] {
            assert_eq!(domain_quality(plain), 1.0, "{plain}");
        }
    }
}
