//! Public Instagram profiles and posts, from the pages made for embedding them. The
//! ordinary pages send servers to the login.

use crate::embedded::{headline, host, number, page, path, prose, unix};
use crate::web::{self, between, fields, text as str_at};
use serde_json::{Deserializer, Value};
use sonde_proto::{
    Fetcher, Record, SearchTopic, SondeError, SondeResult, Source, Url, async_trait,
};

pub(crate) struct Instagram;

enum Target<'a> {
    Profile(&'a str),
    Post(&'a str),
}

fn target(url: &Url) -> Option<Target<'_>> {
    const PARTS: [&str; 7] = [
        "about",
        "accounts",
        "developer",
        "direct",
        "explore",
        "legal",
        "reels",
    ];
    if host(url) != "instagram.com" {
        return None;
    }
    match path(url)[..] {
        ["p" | "reel" | "tv", code] | [_, "p" | "reel", code] => Some(Target::Post(code)),
        [name] if !PARTS.contains(&name) => Some(Target::Profile(name)),
        _ => None,
    }
}

/// The embed holds JSON inside a JSON string.
fn context(html: &str) -> Option<Value> {
    let (_, rest) = html.split_once("\"contextJSON\":")?;
    let inner: String = Deserializer::from_str(rest).into_iter().next()?.ok()?;
    let mut context: Value = serde_json::from_str(&inner).ok()?;
    Some(context["context"].take())
}

fn profile(html: &str) -> Option<Vec<Record>> {
    let about = context(html)?;
    let name = about["username"].as_str()?;
    let home = format!("https://www.instagram.com/{name}/");
    let mut out = vec![Record {
        title: match str_at(&about, "/full_name") {
            "" => name.to_owned(),
            full => full.to_owned(),
        },
        url: home.clone(),
        fields: fields([
            ("handle", name.into()),
            ("followers", about["followers_count"].clone()),
            ("posts", about["posts_count"].clone()),
        ]),
        ..Record::default()
    }];
    for item in about["graphql_media"].as_array().into_iter().flatten() {
        let media = &item["shortcode_media"];
        let text = str_at(media, "/edge_media_to_caption/edges/0/node/text");
        out.push(Record {
            topic: SearchTopic::Post,
            title: format!("{name}: {}", headline(text)),
            url: format!(
                "https://www.instagram.com/p/{}/",
                str_at(media, "/shortcode")
            ),
            text: text.to_owned(),
            published_date: unix(&media["taken_at_timestamp"]),
            fields: fields([
                ("author", name.into()),
                ("author_url", home.clone().into()),
                ("likes", media["edge_liked_by"]["count"].clone()),
                ("comments", media["edge_media_to_comment"]["count"].clone()),
                ("views", media["video_view_count"].clone()),
            ]),
            ..Record::default()
        });
    }
    Some(out)
}

fn post(html: &str, code: &str) -> Option<Record> {
    let caption = between(html, "class=\"Caption\"", "class=\"Footer\"")?;
    let (author, body) = caption
        .split_once("class=\"CaptionUsername\"")?
        .1
        .split_once("</a>")?;
    let author = author.rsplit('>').next()?;
    let body = prose(body.split("<div class=\"CaptionComments\"").next()?);
    let count = |class: &str| {
        let (_, words) = between(html, class, "</a>")?.rsplit_once('>')?;
        words.split_whitespace().find_map(number)
    };
    Some(Record {
        topic: SearchTopic::Post,
        title: format!("{author}: {}", headline(&body)),
        url: format!("https://www.instagram.com/p/{code}/"),
        text: body,
        fields: fields([
            ("author", author.into()),
            (
                "author_url",
                format!("https://www.instagram.com/{author}/").into(),
            ),
            ("likes", count("class=\"SocialProof\"").into()),
            ("comments", count("class=\"CaptionCommentsExpand\"").into()),
        ]),
        ..Record::default()
    })
}

#[async_trait]
impl Source for Instagram {
    fn name(&self) -> &'static str {
        "instagram"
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
        let embed = |path: String| web::url(&format!("https://www.instagram.com/{path}"));
        match target(url) {
            Some(Target::Profile(name)) => {
                let html = page(http, embed(format!("{name}/embed/"))?).await?;
                profile(&html).ok_or_else(|| SondeError::not_found("public profile", name))
            }
            Some(Target::Post(code)) => {
                let html = page(http, embed(format!("p/{code}/embed/captioned/"))?).await?;
                let post = post(&html, code);
                Ok(vec![post.ok_or_else(|| {
                    SondeError::not_found("public post", code)
                })?])
            }
            None => Err(SondeError::invalid("not a profile or post")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_profile_with_recent_posts() {
        let got = profile(include_str!("../fixtures/instagram_profile.html")).unwrap();
        assert_eq!(got[0].title, "Example");
        assert_eq!(got[0].fields["followers"], 104_391_773);
        assert_eq!(got.len(), 2);
        assert_eq!(got[1].url, "https://www.instagram.com/p/DhV6BgVjfta/");
        assert!(got[1].fields["likes"].is_u64() && got[1].published_date.is_some());
        assert!(profile("<html></html>").is_none());
    }

    #[test]
    fn a_post_with_its_counts() {
        let got = post(include_str!("../fixtures/instagram_post.html"), "Bs").unwrap();
        assert_eq!(got.fields["author"], "example");
        assert_eq!(got.text, "One line.\n\n#example");
        assert_eq!(got.fields["likes"], 60_107_923);
        assert_eq!(got.fields["comments"], 3_754_227);
    }
}
