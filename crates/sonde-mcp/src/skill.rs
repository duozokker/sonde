//! SEP-2640: how to use Sonde, served as an Agent Skill.

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::sync::LazyLock;

pub const SKILL_URI: &str = "skill://sonde/SKILL.md";
pub(crate) const SKILL_MD: &str = include_str!("../skill/SKILL.md");

/// The file's frontmatter, which holds only single-line `key: value` pairs.
fn frontmatter() -> Map<String, Value> {
    let mut lines = SKILL_MD.lines();
    lines.next();
    lines
        .take_while(|l| *l != "---")
        .filter_map(|l| l.split_once(": "))
        .map(|(k, v)| (k.to_owned(), v.into()))
        .collect()
}

/// Entry of `skills/list` and `skills/get`.
pub(crate) fn entry() -> &'static Value {
    static ENTRY: LazyLock<Value> = LazyLock::new(|| {
        json!({
            "uri": SKILL_URI,
            "frontmatter": frontmatter(),
            "resources": [{
                "uri": SKILL_URI,
                "digest": format!("sha256:{}", hex::encode(Sha256::digest(SKILL_MD))),
                "size": SKILL_MD.len(),
            }],
        })
    });
    &ENTRY
}

/// Entry of `resources/list`.
pub(crate) fn resource() -> Value {
    let meta = &entry()["frontmatter"];
    json!({
        "uri": SKILL_URI,
        "name": meta["name"],
        "description": meta["description"],
        "mimeType": "text/markdown",
        "size": SKILL_MD.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frontmatter_is_valid_for_the_uri() {
        let f = &entry()["frontmatter"];
        assert!(SKILL_MD.starts_with("---\n"));
        assert_eq!(f["name"], "sonde");
        assert_eq!(f.as_object().unwrap().len(), 2);
        assert!((1..=1024).contains(&f["description"].as_str().unwrap().len()));
    }
}
