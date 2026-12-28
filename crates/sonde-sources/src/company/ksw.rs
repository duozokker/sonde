//! Austria's official register of tax advisers and auditors (Kammer der Steuerberater:innen
//! und Wirtschaftsprüfer:innen), with email, website and who represents each firm.

use super::{Ask, ask, company, decoded, gather, link, place, re, text, trade};
use futures_util::{StreamExt, TryStreamExt, stream};
use regex::Regex;
use sonde_proto::{
    FetchRequest, Fetcher, Record, SearchRequest, SearchTopic, SondeResult, Source, Url,
    async_trait,
};
use std::sync::LazyLock;

const PER_PAGE: usize = 25;

pub(super) struct Ksw;

fn address(who: &str, place: &str, page: usize) -> SondeResult<Url> {
    let mut url = link("https://ksw.or.at/mitgliederverzeichnis/")?;
    let mut query = url.query_pairs_mut();
    if !who.is_empty() {
        query.append_pair("tx_kswmembers_memberdirectory[memberWho]", who);
    }
    query.append_pair("tx_kswmembers_memberdirectory[memberWhere]", place);
    if page > 1 {
        query.append_pair(
            "tx_kswmembers_membersdirectory[currentPage]",
            &page.to_string(),
        );
    }
    drop(query);
    Ok(url)
}

/// The members of a page and how many there are in all.
fn parse(html: &str) -> SondeResult<(Vec<Record>, usize)> {
    static ALL: LazyLock<Regex> = LazyLock::new(|| re(r"(\d+) Ergebnisse gefunden"));
    static HOME: LazyLock<Regex> =
        LazyLock::new(|| re(r#"(?s)<p class="mb-0">\s*([^<]*)<br>\s*(\d{4,5}) ([^<]*)<"#));
    static PHONE: LazyLock<Regex> = LazyLock::new(|| re(r#"href="tel:([^"]+)""#));
    static MAIL: LazyLock<Regex> = LazyLock::new(|| re(r">([^<>\s]+)\(at\)([^<>\s]+)</a>"));
    static SITE: LazyLock<Regex> =
        LazyLock::new(|| re(r#"icon-globe[^>]*></span>\s*<a href="([^"]+)""#));
    static PERSON: LazyLock<Regex> =
        LazyLock::new(|| re(r"(?s)<button[^>]*representedBy[^>]*>(.*?)</button>"));
    let clean = |s: &str| decoded(s).split_whitespace().collect::<Vec<_>>().join(" ");
    let mut found = Vec::new();
    for member in html.split("<h4>").skip(1) {
        let (Some((name, rest)), Some(home)) = (member.split_once("</h4>"), HOME.captures(member))
        else {
            continue;
        };
        let name = clean(name);
        // What follows belongs to the people.
        let own = rest.split("vertreten durch").next().unwrap_or(rest);
        let people: Vec<String> = PERSON.captures_iter(rest).map(|c| clean(&c[1])).collect();
        found.push(company(
            &name,
            address(&name, &home[2], 1)?.as_str(),
            &[
                (
                    "website",
                    SITE.captures(own).map(|c| c[1].to_owned()).into(),
                ),
                (
                    "email",
                    MAIL.captures(own)
                        .map(|c| format!("{}@{}", &c[1], &c[2]))
                        .into(),
                ),
                ("phone", PHONE.captures(own).map(|c| c[1].to_owned()).into()),
                ("legal_form", super::legal_form(&name).into()),
                ("address", clean(&home[1]).into()),
                ("postal_code", home[2].into()),
                ("city", clean(&home[3]).into()),
                ("country", "AT".into()),
                ("industry", "tax advisor".into()),
                ("people", people.into()),
            ],
        ));
    }
    let all = ALL.captures(html).and_then(|c| c[1].parse().ok());
    Ok((found, all.unwrap_or_default()))
}

#[async_trait]
impl Source for Ksw {
    fn name(&self) -> &'static str {
        "ksw"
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
        if trade::trade(&what)
            .is_none_or(|t| !matches!(t.german, "Steuerberater" | "Wirtschaftsprüfer"))
        {
            return Ok(Vec::new());
        }
        let Some(place) = place::locate(http, &town)
            .await?
            .filter(|p| p.country == "at")
        else {
            return Ok(Vec::new());
        };
        let town = if place.is_country { "" } else { &*place.name };
        let load = |page: usize| {
            let url = address("", town, page);
            async move { parse(&text(http, FetchRequest::new(url?)).await?) }
        };
        let (first, all) = load(1).await?;
        let last = all.min(req.max_results).div_ceil(PER_PAGE);
        let pages = stream::iter(2..=last).map(load).buffered(6);
        gather(pages.map_ok(|(page, _)| page), first, req.max_results).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_firm_keeps_its_own_contacts() {
        let (got, all) = parse(r##"<span>470 Ergebnisse gefunden</span><h4>Muster Steuerberatung GmbH</h4><p class="mb-0 text-[18px]">StB </p>
<p class="mb-0">Musterplatz 4a<br>
 5020 Salzburg<br> Gemeinde: Salzburg</p><a href="tel:+436621">+43 662 1</a><a href="#">office(at)muster.example</a>
<span class="icon-globe mr-3"></span><a href="http://www.muster.example">x</a><div>vertreten durch:<button class="a" id="representedByItemHeading-1"> Muster Erika Mag. </button>
<a href="tel:+43664000">privat</a></div>"##).unwrap();
        assert_eq!((got.len(), all), (1, 470));
        assert_eq!(got[0].fields["email"], "office@muster.example");
        assert_eq!(got[0].fields["people"][0], "Muster Erika Mag.");
        assert!(!format!("{:?}", got[0]).contains("664000"));
        assert!(
            got[0]
                .url
                .contains("memberWho%5D=Muster+Steuerberatung+GmbH")
        );
    }
}
