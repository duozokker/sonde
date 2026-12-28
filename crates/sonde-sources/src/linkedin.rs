//! Public LinkedIn pages of companies, people and posts, from their JSON-LD. Jobs are in
//! `linkedin_jobs`.
//!
//! LinkedIn answers datacenter addresses with status 999, so this needs the fallback proxy.

use crate::embedded::{find, headline, host, json_after, meta, number, page, path};
use crate::web::{between, fields, markdown, plain, text as str_at};
use serde_json::Value;
use sonde_proto::{
    Fetcher, Record, SearchTopic, SondeError, SondeResult, Source, Url, async_trait,
};

pub(crate) struct LinkedIn;

fn reads(url: &Url) -> bool {
    let host = host(url);
    // de.linkedin.com and the like are the same site.
    (host == "linkedin.com" || host.ends_with(".linkedin.com"))
        && matches!(
            path(url)[..],
            ["company" | "school" | "showcase" | "in" | "posts", _] | ["feed", "update", _]
        )
}

fn is(value: &Value, kind: &str) -> bool {
    value["@type"] == kind
}

/// How many `likes`, `comments` or followers, by the name of the schema.org action.
fn count(value: &Value, action: &str) -> Value {
    let all = &value["interactionStatistic"];
    let one = std::slice::from_ref(all);
    let mut all = all.as_array().map_or(one, |a| a).iter();
    let found = all.find(|s| str_at(s, "/interactionType").ends_with(action));
    found.map_or(Value::Null, |s| s["userInteractionCount"].clone())
}

fn post(p: &Value) -> Record {
    // A video names its author differently.
    let author = ["author", "creator"].map(|k| &p[k]);
    let author = author
        .into_iter()
        .find(|a| a.is_object())
        .unwrap_or(&Value::Null);
    let name = str_at(author, "/name");
    let body = ["/articleBody", "/text", "/description", "/headline"].map(|k| str_at(p, k));
    let body = body.into_iter().find(|t| !t.is_empty()).unwrap_or_default();
    let url = ["/@id", "/mainEntityOfPage", "/url"].map(|k| str_at(p, k));
    let url = url.into_iter().find(|u| !u.is_empty()).unwrap_or_default();
    Record {
        topic: SearchTopic::Post,
        title: format!("{name}: {}", headline(body)),
        url: url.to_owned(),
        text: body.to_owned(),
        published_date: p["datePublished"].as_str().map(str::to_owned),
        fields: fields([
            ("author", name.into()),
            ("author_url", author["url"].clone()),
            ("likes", count(p, "LikeAction")),
            ("comments", p["commentCount"].clone()),
        ]),
        ..Record::default()
    }
}

/// `Industry`, `Founded` and the like stand only in the markup.
fn fact(html: &str, name: &str) -> String {
    let row = between(
        html,
        &format!("data-test-id=\"about-us__{name}\""),
        "</div>",
    );
    let value = row.and_then(|r| between(r, "<dd", "</dd>")?.split_once('>'));
    value.map(|(_, v)| markdown(v)).unwrap_or_default()
}

fn company(c: &Value, html: &str) -> Record {
    let place = &c["address"];
    let followers = meta(html, "og:description");
    let followers = between(&followers, "| ", " followers").and_then(number);
    let specialties = fact(html, "specialties");
    let mut about = str_at(c, "/description").trim().to_owned();
    if !specialties.is_empty() {
        about += &format!("\n\nSpecialties: {specialties}");
    }
    Record {
        topic: SearchTopic::Company,
        title: plain(str_at(c, "/name")),
        url: str_at(c, "/url").to_owned(),
        text: about,
        published_date: None,
        fields: fields([
            ("website", c["sameAs"].clone()),
            ("address", place["streetAddress"].clone()),
            ("postal_code", place["postalCode"].clone()),
            ("city", place["addressLocality"].clone()),
            ("country", place["addressCountry"].clone()),
            ("industry", fact(html, "industry").into()),
            (
                "employees",
                fact(html, "size").trim_end_matches(" employees").into(),
            ),
            ("founded", fact(html, "foundedOn").into()),
            ("legal_form", fact(html, "organizationType").into()),
            ("followers", followers.into()),
        ]),
        ..Record::default()
    }
}

fn person(p: &Value) -> Record {
    let list = |key: &str| p[key].as_array().cloned().unwrap_or_default();
    let mut about = str_at(p, "/description").replace("<br>", "\n");
    for (heading, key) in [
        ("Works for", "worksFor"),
        ("Before, at work or school", "alumniOf"),
    ] {
        let lines = list(key).into_iter().map(|o| {
            let since = ["startDate", "endDate"].map(|d| match &o["member"][d] {
                Value::Null => String::new(),
                year => year.to_string().trim_matches('"').to_owned(),
            });
            let since = since.join("–");
            format!("\n- {} {since}", str_at(&o, "/name").trim())
                .trim_end_matches(['–', ' '])
                .to_owned()
        });
        let lines: String = lines.collect();
        if !lines.is_empty() {
            about += &format!("\n\n{heading}:\n{lines}");
        }
    }
    let url = str_at(p, "/url");
    Record {
        topic: SearchTopic::Person,
        title: str_at(p, "/name").to_owned(),
        url: url.to_owned(),
        text: about.trim().to_owned(),
        published_date: None,
        fields: fields([
            (
                "role",
                p.pointer("/jobTitle/0").cloned().unwrap_or_default(),
            ),
            ("company", str_at(p, "/worksFor/0/name").trim().into()),
            ("city", p["address"]["addressLocality"].clone()),
            ("profile_url", url.into()),
            ("followers", count(p, "FollowAction")),
        ]),
        ..Record::default()
    }
}

fn records(html: &str, url: &Url) -> Vec<Record> {
    let data = json_after(html, "application/ld+json\"");
    let graph = data.iter().flat_map(|d| {
        let graph = find(d, "@graph").into_iter().filter_map(Value::as_array);
        std::iter::once(d).chain(graph.flatten())
    });
    let mut out: Vec<Record> = Vec::new();
    let mut posts = Vec::new();
    let of_person = path(url).first() == Some(&"in");
    for item in graph {
        if is(item, "Organization") {
            out.push(company(item, html));
        } else if is(item, "Person") {
            out.push(person(item));
        } else if !of_person && (is(item, "SocialMediaPosting") || is(item, "VideoObject")) {
            posts.push(post(item));
        }
    }
    out.extend(posts);
    out
}

#[async_trait]
impl Source for LinkedIn {
    fn name(&self) -> &'static str {
        "linkedin"
    }
    fn reads(&self, url: &Url) -> bool {
        reads(url)
    }
    async fn read(
        &self,
        url: &Url,
        _: Option<usize>,
        http: &dyn Fetcher,
    ) -> SondeResult<Vec<Record>> {
        let found = records(&page(http, url.clone()).await?, url);
        if found.is_empty() {
            return Err(SondeError::new(
                sonde_proto::ErrorCode::LoginRequired,
                "LinkedIn shows this page only after a login",
            ));
        }
        Ok(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(html: &str, url: &str) -> Vec<Record> {
        records(html, &Url::parse(url).unwrap())
    }

    #[test]
    fn a_company_and_its_posts() {
        let html = include_str!("../fixtures/linkedin_company.html");
        let got = read(html, "https://www.linkedin.com/company/example");
        assert_eq!(
            (got[0].topic, got[0].title.as_str()),
            (SearchTopic::Company, "Example")
        );
        assert_eq!(got[0].fields["city"], "Munich");
        assert_eq!(
            got[0].fields["industry"],
            "Automation Machinery Manufacturing"
        );
        assert_eq!(got[0].fields["employees"], "10,001+");
        assert_eq!(got[0].fields["followers"], 9_697_168);
        assert_eq!(got[1].topic, SearchTopic::Post);
        assert_eq!(got[1].fields["likes"], 136);
    }

    #[test]
    fn a_person() {
        let html = include_str!("../fixtures/linkedin_person.html");
        let got = read(html, "https://www.linkedin.com/in/ada-example");
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].fields["role"], "Co-chair");
        assert_eq!(got[0].fields["company"], "Example Foundation");
        assert!(
            got[0].text.contains("- Example University 1973–1975"),
            "{}",
            got[0].text
        );
        assert!(!reads(
            &Url::parse("https://www.linkedin.com/feed/").unwrap()
        ));
    }
}
