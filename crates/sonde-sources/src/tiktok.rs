//! TikTok profiles from their embed, and videos from the page that Chromium renders.

use crate::embedded::{find, first, headline, host, json_after, page, path, unix};
use crate::web::{self, fields, text as str_at};
use serde_json::Value;
use sonde_proto::{Fetcher, Record, SearchTopic, SondeResult, Source, Url, async_trait};

pub(crate) struct TikTok;

fn target(url: &Url) -> Option<(&str, Option<&str>)> {
    match (host(url), &path(url)[..]) {
        ("tiktok.com", [name]) => Some((name.strip_prefix('@')?, None)),
        ("tiktok.com", [name, "video" | "photo", id]) => Some((name.strip_prefix('@')?, Some(id))),
        _ => None,
    }
}

fn video(name: &str, id: &str, about: &str) -> Record {
    Record {
        topic: SearchTopic::Post,
        title: format!("{name}: {}", headline(about)),
        url: format!("https://www.tiktok.com/@{name}/video/{id}"),
        text: about.to_owned(),
        ..Record::default()
    }
}

fn profile(data: &Value) -> SondeResult<Vec<Record>> {
    let user = first(data, "userInfo");
    let name = str_at(user, "/uniqueId");
    if name.is_empty() {
        return Err(crate::embedded::upstream("the embed names no user"));
    }
    let home = format!("https://www.tiktok.com/@{name}");
    let mut out = vec![Record {
        title: str_at(user, "/nickname").to_owned(),
        url: home.clone(),
        text: str_at(user, "/signature").to_owned(),
        fields: fields([
            ("handle", name.into()),
            ("followers", user["followerCount"].clone()),
            ("likes", user["heartCount"].clone()),
        ]),
        ..Record::default()
    }];
    for item in first(data, "videoList").as_array().into_iter().flatten() {
        let mut record = video(name, str_at(item, "/id"), str_at(item, "/desc"));
        record.fields = fields([
            ("author", name.into()),
            ("author_url", home.clone().into()),
            ("views", item["playCount"].clone()),
        ]);
        out.push(record);
    }
    Ok(out)
}

/// The page also holds videos that play next, so only the one with this id counts.
fn rendered(html: &str, id: &str) -> Option<Record> {
    let data = json_after(html, "id=\"__UNIVERSAL_DATA_FOR_REHYDRATION__\"");
    let items = data.iter().flat_map(|d| find(d, "itemStruct"));
    let item = items.into_iter().find(|i| i["id"] == id)?;
    let name = str_at(item, "/author/uniqueId");
    let mut record = video(name, id, str_at(item, "/desc"));
    record.published_date = unix(&item["createTime"]);
    record.fields = fields([
        ("author", name.into()),
        (
            "author_url",
            format!("https://www.tiktok.com/@{name}").into(),
        ),
        ("likes", item["stats"]["diggCount"].clone()),
        ("comments", item["stats"]["commentCount"].clone()),
        ("shares", item["stats"]["shareCount"].clone()),
        ("views", item["stats"]["playCount"].clone()),
    ]);
    Some(record)
}

#[async_trait]
impl Source for TikTok {
    fn name(&self) -> &'static str {
        "tiktok"
    }
    fn reads(&self, url: &Url) -> bool {
        target(url).is_some()
    }
    async fn read(
        &self,
        url: &Url,
        _: Option<usize>,
        http: &dyn Fetcher,
    ) -> SondeResult<Vec<Record>> {
        let Some((name, None)) = target(url) else {
            return Err(crate::embedded::upstream("videos need a browser"));
        };
        let html = page(
            http,
            web::url(&format!("https://www.tiktok.com/embed/@{name}"))?,
        )
        .await?;
        let data = json_after(&html, "id=\"__FRONTITY_CONNECT_STATE__\"");
        profile(data.first().unwrap_or(&Value::Null))
    }
    fn parse(&self, url: &Url, html: &str) -> Vec<Record> {
        let id = target(url).and_then(|(_, id)| id);
        id.and_then(|id| rendered(html, id)).into_iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_profile_and_its_videos() {
        let data = json!({ "source": { "data": { "/embed/@ada": {
            "userInfo": { "uniqueId": "ada", "nickname": "Ada", "followerCount": 28, "heartCount": 9, "signature": "Hi" },
            "videoList": [{ "id": "71", "desc": "One", "playCount": 37 }]
        } } } });
        let got = profile(&data).unwrap();
        assert_eq!(got[0].fields["followers"], 28);
        assert_eq!(got[1].url, "https://www.tiktok.com/@ada/video/71");
        assert_eq!(got[1].fields["views"], 37);
        assert!(profile(&json!({})).is_err());
    }

    #[test]
    fn a_page_answers_only_for_the_video_asked_for() {
        let html = r#"<script id="__UNIVERSAL_DATA_FOR_REHYDRATION__" type="application/json">{"a":{"itemInfo":
            {"itemStruct":{"id":"71","desc":"One","createTime":"1564234358","author":{"uniqueId":"ada"},"stats":{"diggCount":5}}}}}</script>"#;
        let ask = |id: &str| {
            let url = Url::parse(&format!("https://www.tiktok.com/@ada/video/{id}")).unwrap();
            TikTok.parse(&url, html)
        };
        assert_eq!(
            ask("71")[0].published_date.as_deref(),
            Some("2019-07-27T13:32:38Z")
        );
        assert_eq!(ask("71")[0].fields["likes"], 5);
        assert!(ask("72").is_empty());
    }
}
