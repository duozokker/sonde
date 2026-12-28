//! What people type into Google around a query.

use crate::text::Language;
use futures_util::future::join_all;
use sonde_proto::{FetchRequest, Fetcher, Url};

const TIMEOUT_MS: u64 = 2500;

/// Completions of `query`, and questions people ask about it. Empty when Google refuses.
pub(crate) async fn suggest(fetcher: &dyn Fetcher, query: &str) -> (Vec<String>, Vec<String>) {
    let (country, words): (_, &[&str]) = match Language::detect(query) {
        Language::German => ("DE", &["wie", "was", "warum", "wann", "welche", "wo"]),
        Language::English => ("US", &["how", "what", "why", "when", "which", "where"]),
    };
    let language = Language::detect(query).code();
    let asked = words.iter().map(|word| format!("{word} {query}"));
    let asked = std::iter::once(query.to_owned()).chain(asked);
    let mut answers = join_all(asked.map(|q| complete(fetcher, q, language, country))).await;
    let mut keywords = answers.remove(0);
    keywords.retain(|k| !k.eq_ignore_ascii_case(query));
    // Turn by turn, so that every question word gets its best ones in.
    let mut questions: Vec<String> = Vec::new();
    for rank in 0..3 {
        for (word, found) in words.iter().zip(&answers) {
            let is_question = |k: &&String| k.split(' ').any(|w| w == *word) && k.contains(' ');
            if let Some(q) = found.iter().filter(is_question).nth(rank)
                && !questions.contains(q)
            {
                questions.push(q.clone());
            }
        }
    }
    (keywords, questions)
}

async fn complete(fetcher: &dyn Fetcher, q: String, language: &str, country: &str) -> Vec<String> {
    let mut url = Url::parse("https://suggestqueries.google.com/complete/search?client=firefox")
        .expect("static URL");
    url.query_pairs_mut()
        .append_pair("hl", language)
        .append_pair("gl", country)
        .append_pair("ie", "utf-8")
        .append_pair("oe", "utf-8")
        .append_pair("q", &q);
    let request = FetchRequest {
        timeout_ms: TIMEOUT_MS,
        ..FetchRequest::new(url)
    };
    let Ok(answer) = fetcher.fetch(request).await else {
        return Vec::new();
    };
    // ["query", ["completion", …], …]
    let answer: Vec<serde_json::Value> = serde_json::from_slice(&answer.body).unwrap_or_default();
    let found = answer.into_iter().nth(1);
    found
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{MockFetcher, reply};

    #[tokio::test]
    async fn keywords_and_questions() {
        let body = r#"["x",["wärmepumpe","wärmepumpe kosten","wie wärmepumpe reinigen","wärmepumpe was beachten"],[],{}]"#;
        let mock = MockFetcher::new().on("suggestqueries.google.com", reply(200, body));
        let (keywords, questions) = suggest(&mock, "wärmepumpe").await;
        assert_eq!(keywords[0], "wärmepumpe kosten");
        assert_eq!(
            questions,
            ["wie wärmepumpe reinigen", "wärmepumpe was beachten"]
        );
        assert!(mock.requests()[0].url.as_str().contains("gl=DE"));

        let mock = MockFetcher::new().on("google", reply(429, "<html>"));
        assert_eq!(suggest(&mock, "heat pump").await, (Vec::new(), Vec::new()));
    }
}
