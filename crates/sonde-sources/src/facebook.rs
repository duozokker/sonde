//! Public Facebook pages and their latest posts, from the data embedded in the page.

use crate::embedded::{
    find, first, headline, host, json_after, meta, number, page, path, send, unix,
};
use crate::web::{fields, text as str_at};
use serde_json::Value;
use sonde_proto::{
    ErrorCode, FetchRequest, Fetcher, Record, SearchTopic, SondeError, SondeResult, Source, Url,
    async_trait,
};

pub(crate) struct Facebook;

/// Parts of the site that look like the name of a page.
const PARTS: [&str; 14] = [
    "ads",
    "events",
    "gaming",
    "groups",
    "hashtag",
    "help",
    "login",
    "marketplace",
    "pages",
    "photo",
    "policies",
    "reel",
    "search",
    "watch",
];

fn name(url: &Url) -> Option<&str> {
    let mut path = path(url).into_iter();
    let name = path
        .next()
        .filter(|_| matches!(host(url), "facebook.com" | "fb.com"))?;
    let page = path.next().is_none() && !name.ends_with(".php") && !PARTS.contains(&name);
    page.then_some(name)
}

fn read_page(html: &str, url: &Url) -> SondeResult<Vec<Record>> {
    let title = meta(html, "og:title");
    let data = json_after(html, "data-sjs>");
    // "Siemens, Munich. 1,719,038 followers · 1,680 talking about this. What it does."
    let about = meta(html, "og:description");
    let followers = about
        .split(" followers")
        .next()
        .filter(|s| s.len() < about.len());
    if title.is_empty() || followers.is_none() {
        return Err(SondeError::new(
            ErrorCode::LoginRequired,
            "Facebook shows this page only after a login",
        ));
    }
    let followers = followers
        .and_then(|s| s.split_whitespace().last())
        .and_then(number);
    let text = about
        .split_once("talking about this. ")
        .map_or("", |(_, text)| text);
    let mut site = Value::Null;
    let mut lines = vec![text.to_owned()];
    for item in data.iter().flat_map(|d| find(d, "timeline_context_item")) {
        let label = ["title", "plaintext_title"].map(|k| str_at(first(item, k), "/text"));
        let label = label
            .into_iter()
            .find(|l| !l.is_empty())
            .unwrap_or_default();
        let kind = &item["timeline_context_list_item_type"];
        if kind == "INTRO_CARD_WEBSITE" && !label.contains("facebook.com") {
            site = label.into();
        }
        let line = format!("- {label}");
        if !label.is_empty() && !lines.contains(&line) {
            lines.push(line);
        }
    }
    let mut out = vec![Record {
        title: title.trim().to_owned(),
        url: url.to_string(),
        text: lines.join("\n"),
        fields: fields([("followers", followers.into()), ("website", site)]),
        ..Record::default()
    }];
    for story in data.iter().flat_map(|d| find(d, "comet_sections")) {
        let text = find(story, "message")
            .into_iter()
            .map(|m| str_at(m, "/text"));
        let Some(text) = text.into_iter().find(|t| !t.is_empty()) else {
            continue;
        };
        if out.iter().any(|r| r.text == text) {
            continue;
        }
        out.push(Record {
            topic: SearchTopic::Post,
            title: headline(text),
            url: find(story, "wwwURL")
                .into_iter()
                .chain(find(story, "url"))
                .filter_map(Value::as_str)
                .find(|u| {
                    ["/posts/", "/reel/", "/videos/", "/photo"]
                        .iter()
                        .any(|p| u.contains(p))
                })
                .unwrap_or(url.as_str())
                .to_owned(),
            text: text.to_owned(),
            published_date: unix(first(story, "creation_time")),
            fields: fields([
                ("author", title.trim().into()),
                ("author_url", url.as_str().into()),
            ]),
            ..Record::default()
        });
    }
    Ok(out)
}

#[async_trait]
impl Source for Facebook {
    fn name(&self) -> &'static str {
        "facebook"
    }
    fn reads(&self, url: &Url) -> bool {
        name(url).is_some()
    }
    async fn read(
        &self,
        url: &Url,
        _: Option<usize>,
        http: &dyn Fetcher,
    ) -> SondeResult<Vec<Record>> {
        let direct = read_page(&page(http, url.clone()).await?, url);
        if !matches!(&direct, Err(e) if e.code == ErrorCode::LoginRequired) {
            return direct;
        }
        // After a few pages, Facebook asks an address for a login. Others still see the page.
        let mut again = FetchRequest::new(url.clone());
        again.via_fallback = true;
        read_page(&send(http, again).await?, url)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: &str = include_str!("../fixtures/facebook.html");

    #[test]
    fn a_page_and_its_latest_post() {
        let url = Url::parse("https://www.facebook.com/example").unwrap();
        let got = read_page(PAGE, &url).unwrap();
        assert_eq!(got[0].title, "Example | Munich");
        assert_eq!(got[0].fields["followers"], 1_719_038);
        assert_eq!(got[0].fields["website"], "example.com");
        assert_eq!(
            got[0].text,
            "Makes examples.\n- Page · Industrial Company\n- example.com"
        );
        assert_eq!(got.len(), 2);
        assert_eq!(
            got[1].url,
            "https://www.facebook.com/reel/1744067533976152/"
        );
        let login = read_page("<title>Log in</title>", &url).unwrap_err();
        assert_eq!(login.code, ErrorCode::LoginRequired);
        assert!(!Facebook.reads(&Url::parse("https://www.facebook.com/groups").unwrap()));
    }
}
