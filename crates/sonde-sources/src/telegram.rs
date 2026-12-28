//! Public Telegram channels and single posts, from the preview made for the web.

use crate::embedded::{headline, number, page, path, prose};
use crate::web::{self, between, fields, markdown, with_query as link};
use sonde_proto::{
    Fetcher, Record, SearchTopic, SondeError, SondeResult, Source, Url, async_trait,
};

pub(crate) struct Telegram;

/// Channel and, if any, the post.
fn target(url: &Url) -> Option<(&str, Option<&str>)> {
    if !matches!(url.host_str(), Some("t.me" | "telegram.me")) {
        return None;
    }
    // Invitations and links into the app are no channels.
    let channel = |name: &str| {
        name.len() >= 4
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            && !matches!(
                name,
                "joinchat" | "addstickers" | "share" | "proxy" | "socks" | "addlist"
            )
    };
    let numeric = |id: &str| id.bytes().all(|b| b.is_ascii_digit());
    match path(url)[..] {
        ["s", name] | [name] if channel(name) => Some((name, None)),
        ["s", name, id] | [name, id] if channel(name) && numeric(id) => Some((name, Some(id))),
        _ => None,
    }
}

fn post(html: &str) -> Option<Record> {
    let id = html.split('"').next()?;
    let author = between(html, "tgme_widget_message_owner_name", "</a>")?
        .split_once('>')?
        .1;
    let author = markdown(author);
    let body = between(
        html,
        "js-message_text\"",
        "<div class=\"tgme_widget_message_footer",
    );
    // The text ends where the next part of the message begins.
    let body = body.and_then(|b| b.split_once('>')).map_or("", |(_, b)| b);
    let body = body
        .split("<div class=\"media_not_supported")
        .next()
        .unwrap_or_default();
    let body = body
        .split("<a class=\"tgme_widget_message_link")
        .next()
        .unwrap_or_default();
    // Emoji are set in bold italics.
    let body = prose(
        &body
            .replace("<i class=\"emoji\"", "<span")
            .replace("<b>", ""),
    );
    let channel = id.split('/').next()?;
    Some(Record {
        topic: SearchTopic::Post,
        title: format!("{author}: {}", headline(&body)),
        url: format!("https://t.me/{id}"),
        text: body,
        published_date: between(html, "<time datetime=\"", "\"").map(str::to_owned),
        fields: fields([
            ("author", author.into()),
            ("author_url", format!("https://t.me/{channel}").into()),
            (
                "views",
                between(html, "tgme_widget_message_views\">", "<")
                    .and_then(number)
                    .into(),
            ),
        ]),
        ..Record::default()
    })
}

fn posts(html: &str) -> Vec<Record> {
    let parts = html.split("data-post=\"").skip(1);
    parts.filter_map(post).collect()
}

fn channel(html: &str, name: &str) -> Option<Record> {
    let title = between(
        html,
        "<div class=\"tgme_channel_info_header_title\">",
        "</div>",
    )?;
    let about = between(
        html,
        "<div class=\"tgme_channel_info_description\">",
        "</div>",
    );
    let followers = between(
        html,
        "counter_value\">",
        "</span> <span class=\"counter_type\">subscriber",
    );
    Some(Record {
        title: markdown(title),
        url: format!("https://t.me/{name}"),
        text: about.map(prose).unwrap_or_default(),
        fields: fields([
            ("handle", name.into()),
            ("followers", followers.and_then(number).into()),
        ]),
        ..Record::default()
    })
}

#[async_trait]
impl Source for Telegram {
    fn name(&self) -> &'static str {
        "telegram"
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
        let (name, id) = target(url).ok_or_else(|| SondeError::invalid("not a channel"))?;
        if let Some(id) = id {
            let url = link(&format!("https://t.me/{name}/{id}"), &[("embed", "1")])?;
            return Ok(posts(&page(http, url).await?));
        }
        let html = page(http, web::url(&format!("https://t.me/s/{name}"))?).await?;
        // Without a preview, people and groups come back as an ordinary page.
        let about = channel(&html, name).ok_or_else(|| SondeError::not_found("channel", name))?;
        // Newest first, unlike the page.
        Ok(std::iter::once(about)
            .chain(posts(&html).into_iter().rev())
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: &str = include_str!("../fixtures/telegram.html");

    #[test]
    fn a_channel_and_its_posts() {
        let about = channel(PAGE, "example").unwrap();
        assert_eq!(about.title, "Example Channel");
        assert_eq!(about.fields["followers"], 9_610_000);
        assert_eq!(about.text, "First line.\n\nSecond line.");
        let posts = posts(PAGE);
        assert_eq!(posts.len(), 2);
        assert_eq!(posts[1].url, "https://t.me/example/563");
        assert_eq!(posts[1].text, "Plain words. 💪\n\nWrite to @examplebot");
        assert_eq!(posts[1].fields["views"], 3_080_000);
        assert_eq!(
            posts[1].published_date.as_deref(),
            Some("2026-12-28T10:16:29+00:00")
        );
    }

    #[test]
    fn invitations_are_no_channels() {
        let reads = |u: &str| Telegram.reads(&Url::parse(u).unwrap());
        assert!(reads("https://t.me/example") && reads("https://t.me/s/example/12"));
        assert!(!reads("https://t.me/+AbCdEf") && !reads("https://t.me/joinchat/AbCd"));
    }
}
