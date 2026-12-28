//! Das Örtliche, the German phone directory: any trade or name in any town, from the
//! JSON-LD of its result pages. 25 per page.

use super::{
    Ask, Value, ask, company, gather, openstreetmap, or_empty, place, re, str_at, text, trade,
};
use futures_util::{StreamExt, TryStreamExt, future::ready, stream};
use sonde_proto::{
    FetchRequest, Fetcher, Record, SearchRequest, SearchTopic, SondeError, SondeResult, Source,
    Url, async_trait,
};
use std::sync::LazyLock;

const PER_PAGE: usize = 25;

pub(super) struct DasOertliche;

fn parse(html: &str) -> Vec<Record> {
    static DATA: LazyLock<regex::Regex> =
        LazyLock::new(|| re(r"(?s)<script[^>]*ld\+json[^>]*>(.*?)</script>"));
    let lists = DATA
        .captures_iter(html)
        .filter_map(|c| serde_json::from_str::<Value>(c[1].trim()).ok());
    let mut found = Vec::new();
    for list in lists {
        for item in list["itemListElement"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|i| &i["item"])
        {
            if str_at(item, "/@type") != "LocalBusiness" {
                continue;
            }
            let name = str_at(item, "/name");
            found.push(company(
                name,
                str_at(item, "/url"),
                &[
                    ("legal_form", super::legal_form(name).into()),
                    ("address", str_at(item, "/address/streetAddress").into()),
                    ("postal_code", str_at(item, "/address/postalCode").into()),
                    ("city", str_at(item, "/address/addressLocality").into()),
                    ("country", "DE".into()),
                    ("phone", str_at(item, "/telephone").into()),
                ],
            ));
        }
    }
    found
}

fn address(what: &str, town: &str, page: usize) -> SondeResult<Url> {
    // Its own spelling: a blank is `-` and a hyphen `--`.
    let slug = |s: &str| {
        s.replace('-', "--")
            .replace(' ', "-")
            .replace(['/', '?'], "")
    };
    let page = if page > 1 {
        format!("-Seite-{page}")
    } else {
        String::new()
    };
    let mut url = super::link("https://www.dasoertliche.de/Themen")?;
    url.path_segments_mut()
        .map_err(|()| SondeError::internal("no path"))?
        .extend([slug(what), format!("{}{page}.html", slug(town))]);
    Ok(url)
}

#[async_trait]
impl Source for DasOertliche {
    fn name(&self) -> &'static str {
        "dasoertliche"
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
            .filter(|p| p.country == "de" && !p.is_country)
        else {
            return Ok(Vec::new());
        };
        let what = trade::trade(&what).map_or(&*what, |t| t.german);
        let load = |town: String, n: usize| {
            let url = address(what, &town, n);
            async move {
                or_empty(
                    text(http, FetchRequest::new(url?))
                        .await
                        .map(|html| parse(&html)),
                )
            }
        };
        let first = load(place.name.clone(), 1).await?;
        if first.is_empty() {
            // No town but a district or a state: the first page of each postal code.
            let region = openstreetmap::region(http, &place).await?;
            let pages = stream::iter(region.postcodes.clone()).map(|code| load(code, 1));
            let pages = pages.buffered(4).map_ok(|mut found| {
                found.retain(|r| {
                    region.has(
                        r.fields
                            .get("city")
                            .and_then(Value::as_str)
                            .unwrap_or_default(),
                    )
                });
                found
            });
            return gather(pages, first, req.max_results).await;
        }
        if first.len() < PER_PAGE {
            return Ok(first);
        }
        let last = req.max_results.div_ceil(PER_PAGE).min(40);
        let pages = stream::iter(2..=last)
            .map(|n| load(place.name.clone(), n))
            .buffered(4);
        let more = |page: &SondeResult<Vec<Record>>| ready(!page.as_ref().is_ok_and(Vec::is_empty));
        gather(pages.take_while(more), first, req.max_results).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_list_and_writes_its_addresses() {
        let html = r#"<script type="application/ld+json">{"@type":"BreadcrumbList","itemListElement":[{"item":"x"}]}</script>
<script type="application/ld+json"> {"@type":"ItemList","itemListElement":[{"item":{"@type":"LocalBusiness","name":"Muster GmbH","url":"https://www.dasoertliche.de/Themen/Muster","telephone":"0621 1 23","address":{"addressLocality":"Mannheim","postalCode":"68159","streetAddress":"E 1 1"}}}]}</script>"#;
        let got = parse(html);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].fields["legal_form"], "GmbH");
        assert_eq!(got[0].fields["phone"], "0621 1 23");
        let url = address("Steuerberater", "Garmisch-Partenkirchen", 2).unwrap();
        assert_eq!(
            url.path(),
            "/Themen/Steuerberater/Garmisch--Partenkirchen-Seite-2.html"
        );
    }
}
