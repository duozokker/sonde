//! Hacker News posts with their comments, and search, from the public Algolia API.

use crate::embedded::{headline, prose};
use crate::web::{self, api as json, fields, text as str_at, with_query as link};
use serde_json::Value;
use sonde_proto::{
    BrowserProfile, FetchRequest, Fetcher, Record, SearchRequest, SearchTopic, SondeError,
    SondeResult, Source, Url, Utc, async_trait,
};

pub(crate) struct HackerNews;

const API: &str = "https://hn.algolia.com/api/v1/";
/// A long discussion would bury the rest.
const MAX_COMMENTS: usize = 200;

fn id(url: &Url) -> Option<String> {
    let item = url.host_str() == Some("news.ycombinator.com") && url.path() == "/item";
    let id = url
        .query_pairs()
        .find(|(k, _)| k == "id")
        .map(|(_, id)| id.into_owned());
    id.filter(|id| item && !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
}

/// Items and search hits name the same things differently.
fn record(item: &Value, comments: Value) -> Record {
    let id = match &item["objectID"] {
        Value::String(id) => id.clone(),
        _ => item["id"].to_string(),
    };
    let author = str_at(item, "/author");
    let body = prose(
        [str_at(item, "/text"), str_at(item, "/story_text")]
            .concat()
            .as_str(),
    );
    let title = match str_at(item, "/title") {
        "" => format!("{author}: {}", headline(&body)),
        title => title.to_owned(),
    };
    let link = match str_at(item, "/url") {
        "" => String::new(),
        url => format!("[{url}]({url})\n\n"),
    };
    Record {
        topic: SearchTopic::Post,
        title,
        url: format!("https://news.ycombinator.com/item?id={id}"),
        text: format!("{link}{body}").trim_end().to_owned(),
        published_date: item["created_at"].as_str().map(str::to_owned),
        fields: fields([
            ("author", author.into()),
            (
                "author_url",
                format!("https://news.ycombinator.com/user?id={author}").into(),
            ),
            ("likes", item["points"].clone()),
            ("comments", comments),
        ]),
        ..Record::default()
    }
}

/// Depth first, as the site shows them.
fn thread(item: &Value) -> Vec<Record> {
    fn walk(item: &Value, out: &mut Vec<Record>) {
        for child in item["children"].as_array().into_iter().flatten() {
            // Deleted comments have no author.
            if out.len() <= MAX_COMMENTS && child["author"].is_string() {
                out.push(record(child, Value::Null));
            }
            walk(child, out);
        }
    }
    fn count(item: &Value) -> usize {
        let children = item["children"].as_array().into_iter().flatten();
        children.map(|c| 1 + count(c)).sum()
    }
    let mut out = vec![record(item, count(item).into())];
    walk(item, &mut out);
    out
}

#[async_trait]
impl Source for HackerNews {
    fn name(&self) -> &'static str {
        "hackernews"
    }
    fn topics(&self) -> &'static [SearchTopic] {
        &[SearchTopic::Post]
    }
    async fn find(&self, req: &SearchRequest, http: &dyn Fetcher) -> SondeResult<Vec<Record>> {
        let limit = req.max_results.clamp(1, 100).to_string();
        let after = req
            .time_range
            .map(web::days)
            .map_or(0, |days| Utc::now().timestamp() - i64::from(days) * 86_400);
        let after = format!("created_at_i>{after}");
        let query = [
            ("query", req.query.as_str()),
            ("tags", "story"),
            ("hitsPerPage", &limit),
            ("numericFilters", &after),
        ];
        let mut ask = FetchRequest::new(link(&format!("{API}search"), &query)?);
        ask.profile = BrowserProfile::Raw;
        // On some days it takes much longer than the other sources of posts.
        ask.timeout_ms = 5_000;
        let found = web::json(http, ask).await?;
        let hits = found["hits"].as_array().into_iter().flatten();
        Ok(hits.map(|h| record(h, h["num_comments"].clone())).collect())
    }
    fn reads(&self, url: &Url) -> bool {
        id(url).is_some()
    }
    async fn read(
        &self,
        url: &Url,
        _: Option<usize>,
        http: &dyn Fetcher,
    ) -> SondeResult<Vec<Record>> {
        let id = id(url).ok_or_else(|| SondeError::invalid("not an item"))?;
        Ok(thread(
            &json(http, web::url(&format!("{API}items/{id}"))?).await?,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_discussion_is_read_in_order() {
        let comment = |id: u32, by: &str, children: Value| json!({ "id": id, "author": by, "text": "<p>Why &amp; how?", "children": children });
        let story = json!({
            "id": 1, "author": "ada", "title": "Show HN: Example", "url": "https://a.example/", "points": 9,
            "children": [
                comment(2, "bob", json!([comment(3, "eve", json!([]))])),
                { "id": 4, "author": null, "children": [comment(5, "kim", json!([]))] }
            ]
        });
        let got = thread(&story);
        let authors: Vec<_> = got
            .iter()
            .map(|r| r.fields["author"].as_str().unwrap())
            .collect();
        assert_eq!(authors, ["ada", "bob", "eve", "kim"]);
        assert_eq!(got[0].fields["comments"], 4);
        assert_eq!(got[0].text, "[https://a.example/](https://a.example/)");
        assert_eq!(got[1].title, "bob: Why & how?");
    }
}
