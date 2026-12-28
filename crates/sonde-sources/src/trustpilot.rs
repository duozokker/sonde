//! Trustpilot: the rating of a company and its latest reviews, from the rendered page.

use crate::embedded::{headline, json_after, path};
use crate::web::{fields, text as str_at};
use sonde_proto::{Fetcher, Record, SearchTopic, SondeResult, Source, Url, async_trait};

pub(crate) struct Trustpilot;

fn records(html: &str, url: &Url) -> Vec<Record> {
    let data = json_after(html, "id=\"__NEXT_DATA__\"");
    let Some(props) = data.first().and_then(|d| d.pointer("/props/pageProps")) else {
        return Vec::new();
    };
    let unit = &props["businessUnit"];
    let name = str_at(unit, "/displayName");
    if name.is_empty() {
        return Vec::new();
    }
    let kinds = unit["categories"].as_array().into_iter().flatten();
    let kinds: Vec<_> = kinds.map(|c| str_at(c, "/name")).collect();
    let mut out = vec![Record {
        topic: SearchTopic::Company,
        title: name.to_owned(),
        url: url.to_string(),
        text: kinds.join(", "),
        published_date: None,
        fields: fields([
            ("website", unit["websiteUrl"].clone()),
            ("rating", unit["trustScore"].clone()),
            ("reviews", unit["numberOfReviews"].clone()),
            ("email", unit["contactInfo"]["email"].clone()),
            ("phone", unit["contactInfo"]["phone"].clone()),
            ("city", unit["contactInfo"]["city"].clone()),
        ]),
        ..Record::default()
    }];
    for review in props["reviews"].as_array().into_iter().flatten() {
        let text = str_at(review, "/text");
        out.push(Record {
            topic: SearchTopic::Post,
            title: match str_at(review, "/title") {
                "" => headline(text),
                title => title.to_owned(),
            },
            url: format!(
                "https://www.trustpilot.com/reviews/{}",
                str_at(review, "/id")
            ),
            text: text.to_owned(),
            published_date: review["dates"]["publishedDate"].as_str().map(str::to_owned),
            fields: fields([
                ("parent_url", url.as_str().into()),
                ("author", review["consumer"]["displayName"].clone()),
                ("rating", review["rating"].clone()),
                ("owner_reply", review["reply"]["message"].clone()),
                ("lang", review["language"].clone()),
                ("likes", review["likes"].clone()),
            ]),
            ..Record::default()
        });
    }
    out
}

#[async_trait]
impl Source for Trustpilot {
    fn name(&self) -> &'static str {
        "trustpilot"
    }
    fn reads(&self, url: &Url) -> bool {
        let host = url.host_str().unwrap_or_default();
        host.ends_with("trustpilot.com") && matches!(path(url)[..], ["review", _])
    }
    async fn read(&self, _: &Url, _: Option<usize>, _: &dyn Fetcher) -> SondeResult<Vec<Record>> {
        Err(crate::embedded::upstream("reviews need a browser"))
    }
    fn parse(&self, url: &Url, html: &str) -> Vec<Record> {
        records(html, url)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_company_and_its_reviews() {
        let html = include_str!("../fixtures/trustpilot.html");
        let url = Url::parse("https://www.trustpilot.com/review/example.com").unwrap();
        let got = Trustpilot.parse(&url, html);
        assert_eq!(got[0].fields["rating"], 1.7);
        assert_eq!(got[0].fields["reviews"], 300);
        assert_eq!(got[1].title, "Cannot recover account");
        assert_eq!(got[1].fields["rating"], 1);
        assert_eq!(got[1].fields["author"], "Ada Example");
        assert_eq!(got[1].fields["owner_reply"], "Please write to us.");
        assert_eq!(got[1].fields["parent_url"], url.as_str());
        assert!(Trustpilot.parse(&url, "<html></html>").is_empty());
    }
}
