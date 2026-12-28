//! Single posts on X and Reddit, from the official endpoints for embedding them (oEmbed).
//!
//! X gives the text, author and date, without counts and replies. Reddit gives only title
//! and author; its pages, `.json` and RSS refused servers and residential addresses alike.

use crate::embedded::{date, headline, host, path, prose};
use crate::web::{api as json, between, fields, text as str_at, with_query as link};
use serde_json::Value;
use sonde_proto::{
    Fetcher, Record, SearchTopic, SondeError, SondeResult, Source, Url, async_trait,
};

pub(crate) struct X;
pub(crate) struct Reddit;

fn status(url: &Url) -> Option<String> {
    match (host(url), &path(url)[..]) {
        ("x.com" | "twitter.com", [who, "status" | "statuses", id, ..]) => {
            Some(format!("https://x.com/{who}/status/{id}"))
        }
        _ => None,
    }
}

/// `<blockquote><p>text</p>&mdash; Name (@name) <a href="…">October 28, 2022</a></blockquote>`
fn tweet(answer: &Value) -> SondeResult<Record> {
    let html = str_at(answer, "/html");
    let body = between(html, "<p", "</p>").and_then(|p| p.split_once('>'));
    let body = body.map(|(_, body)| prose(body)).unwrap_or_default();
    let author = str_at(answer, "/author_name");
    if author.is_empty() {
        return Err(crate::embedded::upstream("the embed names no author"));
    }
    let when = html
        .rsplit_once("\">")
        .and_then(|(_, rest)| rest.split("</a>").next());
    Ok(Record {
        topic: SearchTopic::Post,
        title: format!("{author}: {}", headline(&body)),
        url: str_at(answer, "/url").to_owned(),
        text: body,
        published_date: when.and_then(date),
        fields: fields([
            ("author", author.into()),
            ("author_url", answer["author_url"].clone()),
        ]),
        ..Record::default()
    })
}

#[async_trait]
impl Source for X {
    fn name(&self) -> &'static str {
        "x"
    }
    fn reads(&self, url: &Url) -> bool {
        status(url).is_some()
    }
    async fn read(
        &self,
        url: &Url,
        _: Option<usize>,
        http: &dyn Fetcher,
    ) -> SondeResult<Vec<Record>> {
        let post = status(url).ok_or_else(|| SondeError::invalid("not a post"))?;
        let query = [("url", post.as_str()), ("omit_script", "1"), ("dnt", "1")];
        let answer = json(http, link("https://publish.x.com/oembed", &query)?).await?;
        Ok(vec![tweet(&answer)?])
    }
}

fn thread(answer: &Value, url: &Url) -> SondeResult<Record> {
    let title = str_at(answer, "/title");
    if title.is_empty() {
        return Err(crate::embedded::upstream("the embed has no title"));
    }
    let author = str_at(answer, "/author_name");
    Ok(Record {
        topic: SearchTopic::Post,
        title: title.to_owned(),
        url: url.to_string(),
        text: "Only the title and author: Reddit refused this server the text and comments. A \
               browser session with a saved profile that is logged in may see them."
            .into(),
        fields: fields([
            ("author", author.into()),
            (
                "author_url",
                format!("https://www.reddit.com/user/{author}/").into(),
            ),
        ]),
        ..Record::default()
    })
}

#[async_trait]
impl Source for Reddit {
    fn name(&self) -> &'static str {
        "reddit"
    }
    fn reads(&self, url: &Url) -> bool {
        matches!(host(url), "reddit.com" | "old.reddit.com")
            && matches!(path(url)[..], ["r" | "user", _, "comments", _, ..])
    }
    async fn read(
        &self,
        url: &Url,
        _: Option<usize>,
        http: &dyn Fetcher,
    ) -> SondeResult<Vec<Record>> {
        let post = format!("https://www.reddit.com{}", url.path());
        let answer = json(
            http,
            link("https://www.reddit.com/oembed", &[("url", &post)])?,
        )
        .await?;
        Ok(vec![thread(&answer, url)?])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_post_on_x() {
        let answer = json!({
            "url": "https://x.com/ada/status/1", "author_name": "Ada", "author_url": "https://x.com/ada",
            "html": "<blockquote class=\"twitter-tweet\"><p lang=\"en\" dir=\"ltr\">Hello &amp; bye<br>now</p>\
                     &mdash; Ada (@ada) <a href=\"https://x.com/ada/status/1?ref_src=x\">October 28, 2022</a></blockquote>\n"
        });
        let got = tweet(&answer).unwrap();
        assert_eq!(got.title, "Ada: Hello & bye");
        assert_eq!(got.text, "Hello & bye\nnow");
        assert_eq!(got.published_date.as_deref(), Some("2022-10-28"));
        assert!(tweet(&json!({ "html": "" })).is_err());
    }

    #[test]
    fn reddit_says_what_is_missing() {
        let url = Url::parse("https://old.reddit.com/r/x/comments/1/y/").unwrap();
        assert!(Reddit.reads(&url));
        let got = thread(&json!({ "title": "Example", "author_name": "ada" }), &url).unwrap();
        assert!(got.text.contains("refused"));
        assert!(!Reddit.reads(&Url::parse("https://www.reddit.com/r/x/").unwrap()));
    }
}
