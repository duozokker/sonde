//! The business directory of the Austrian Economic Chambers, with email and website.
//! Membership is mandatory for trades and crafts; professions have chambers of their own.
//! The first 50 of a town.

use super::{Ask, ask, body, company, re, trade};
use crate::{place, web};
use regex::Regex;
use sonde_proto::{
    FetchRequest, Fetcher, Record, SearchRequest, SearchTopic, SondeError, SondeResult, Source,
    async_trait,
};
use std::sync::LazyLock;

const PER_PAGE: usize = 50;
const SITE: &str = "https://firmen.wko.at";

pub(super) struct Wko;

fn parse(html: &str) -> Vec<Record> {
    static TITLE: LazyLock<Regex> =
        LazyLock::new(|| re(r#"(?s)class="title-link" href="([^"]+)"[^>]*>\s*<h3>(.*?)</h3>"#));
    static LINK: LazyLock<Regex> =
        LazyLock::new(|| re(r#"href=["']([^"']+)["'][^>]*itemprop=["'](telephone|email|url)["']"#));
    static STREET: LazyLock<Regex> =
        LazyLock::new(|| re(r#"(?s)<div class="street"[^>]*>(.*?)</div>"#));
    static TOWN: LazyLock<Regex> =
        LazyLock::new(|| re(r#"(?s)<div class="place"[^>]*>\s*(\d{4})(.*?)</div>"#));
    let read = |article: &str| {
        let title = TITLE.captures(article)?;
        let name = web::plain(&title[2]);
        let contact = |kind: &str| {
            let found = LINK.captures_iter(article).find(|c| &c[2] == kind)?;
            let value = found[1]
                .trim_start_matches("mailto:")
                .trim_start_matches("tel:");
            Some(value.replace("%20", " "))
        };
        let town = TOWN.captures(article);
        Some(company(
            &name,
            &format!("{SITE}{}", &title[1]),
            [
                ("website", contact("url").into()),
                ("email", contact("email").into()),
                ("phone", contact("telephone").into()),
                ("legal_form", super::legal_form(&name).into()),
                (
                    "address",
                    STREET.captures(article).map(|c| web::plain(&c[1])).into(),
                ),
                ("postal_code", town.as_ref().map(|c| c[1].to_owned()).into()),
                ("city", town.as_ref().map(|c| web::plain(&c[2])).into()),
                ("country", "AT".into()),
            ],
        ))
    };
    html.split("<article").skip(1).filter_map(read).collect()
}

#[async_trait]
impl Source for Wko {
    fn name(&self) -> &'static str {
        "wko"
    }
    fn topics(&self) -> &'static [SearchTopic] {
        &[SearchTopic::Company]
    }
    async fn find(&self, req: &SearchRequest, http: &dyn Fetcher) -> SondeResult<Vec<Record>> {
        let Ask::Named {
            what,
            place: Some(town),
        } = ask(req)
        else {
            return Ok(Vec::new());
        };
        let Some(place) = place::locate(http, &town)
            .await?
            .filter(|p| p.country == "at" && !p.is_country)
        else {
            return Ok(Vec::new());
        };
        let what = trade::trade(&what).map_or(&*what, |t| t.german);
        let mut url = web::url(SITE)?;
        url.path_segments_mut()
            .map_err(|()| SondeError::internal("no path"))?
            .extend([&*what.to_lowercase(), &*place.name.to_lowercase(), ""]);
        let mut found = parse(&body(http, FetchRequest::new(url)).await?);
        // Its further pages load by script.
        if found.len() >= PER_PAGE {
            super::mark_cut(&mut found);
        }
        Ok(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_an_article() {
        let got = parse(
            r#"<article class='x'><a title="D" class="title-link" href="/muster/salzburg/1"><h3>Muster Beratung GmbH &amp; Co KG</h3></a>
<a href="tel:+43%206468%201" class="l" itemprop='telephone'></a><a title='' href='mailto:office@muster.example' class="l" itemprop='email'></a>
<a href='https://www.muster.example/' class="l" itemprop='url'></a><div class="street" data-nosnippet="true">Musterdorf 26</div><div class="place">5452   &nbsp;Musterwerfen</div></article>"#,
        );
        assert_eq!(got[0].title, "Muster Beratung GmbH & Co KG");
        assert_eq!(got[0].fields["email"], "office@muster.example");
        assert_eq!(got[0].fields["phone"], "+43 6468 1");
        assert_eq!(
            (&got[0].fields["postal_code"], &got[0].fields["city"]),
            (&"5452".into(), &"Musterwerfen".into())
        );
    }
}
