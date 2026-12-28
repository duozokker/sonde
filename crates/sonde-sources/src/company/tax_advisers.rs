//! Germany's official register of tax advisers (Bundessteuerberaterkammer, § 86b StBerG):
//! everyone who may call themselves one, so its lists are complete. Its robots.txt keeps the
//! detail pages for people; they are linked, never fetched.

use super::{Ask, ask, body, company, decoded, form, gather, re, trade, words};
use crate::{openstreetmap, place, web};
use futures_util::{StreamExt, TryStreamExt, stream};
use regex::Regex;
use sonde_proto::{
    FetchRequest, Fetcher, Record, SearchRequest, SearchTopic, SondeResult, Source, async_trait,
};
use std::sync::LazyLock;

const SITE: &str = "https://steuerberaterverzeichnis.berufs-org.de/";

pub(super) struct TaxAdvisers;

#[derive(Debug, Default)]
struct Entry {
    url: String,
    profession: String,
    name: String,
    /// Firm or building, then the street, then "12345 Town".
    address: Vec<String>,
}

#[derive(Debug, Default)]
struct Page {
    entries: Vec<Entry>,
    /// Too many to list. `postcodes` splits them up.
    too_many: bool,
    postcodes: Vec<String>,
}

fn parse(html: &str) -> Page {
    static CARD: LazyLock<Regex> =
        LazyLock::new(|| re(r#"(?s)<a class="link-to-detail" href="([^"]+)">(.*?)</a>"#));
    static PART: LazyLock<Regex> =
        LazyLock::new(|| re(r#"(?s)<p class="([a-z-]+) text-wrap">(.*?)</p>"#));
    static CODE: LazyLock<Regex> = LazyLock::new(|| re(r"<option[^>]*>\s*(\d{5})\s*</option>"));
    static BREAK: LazyLock<Regex> = LazyLock::new(|| re(r"<br\s*/?>"));
    let entry = |c: regex::Captures| {
        let mut entry = Entry {
            url: format!("{SITE}{}", &c[1]),
            ..Entry::default()
        };
        for part in PART.captures_iter(&c[2]) {
            let lines: Vec<_> = BREAK
                .split(&part[2])
                .map(|l| decoded(l).trim().to_owned())
                .filter(|l| !l.is_empty())
                .collect();
            match &part[1] {
                "beruf" => entry.profession = lines.join(" "),
                "name" => entry.name = lines.join(" "),
                "address-display" => entry.address = lines,
                _ => {}
            }
        }
        entry
    };
    let mut postcodes: Vec<_> = CODE.captures_iter(html).map(|c| c[1].to_owned()).collect();
    postcodes.dedup();
    Page {
        entries: CARD.captures_iter(html).map(entry).collect(),
        too_many: html.contains("Zu viele mögliche Treffer"),
        postcodes,
    }
}

/// One record per practice: the firm with everyone who gives its name and address, or
/// the adviser who works alone.
fn practices(entries: Vec<Entry>) -> Vec<Record> {
    static FIRM: LazyLock<Regex> = LazyLock::new(|| {
        re(
            r"(?i)steuer|partner|kanzlei|treuhand|kollegen|sozietät|revision|wirtschaftspr|rechtsanw|audit|tax|&|\+|\b(?:gmbh|mbh|mbb|kg|ag|se|gbr|ug|co)\b",
        )
    });
    let (firms, people): (Vec<_>, Vec<_>) =
        entries.into_iter().partition(|e| e.profession.is_empty());
    let mut found: Vec<(Vec<String>, String, Record, Vec<String>)> = Vec::new();
    for entry in firms.into_iter().chain(people) {
        let (code, city) = entry
            .address
            .last()
            .and_then(|l| l.split_once(' '))
            .unwrap_or_default();
        let street = entry
            .address
            .iter()
            .rev()
            .nth(1)
            .cloned()
            .unwrap_or_default();
        let above = entry.address[..entry.address.len().saturating_sub(2)].join(" ");
        let above = above.trim_start_matches("c/o ").to_owned();
        let person = !entry.profession.is_empty();
        let firm = if !person {
            entry.name.clone()
        } else if FIRM.is_match(&above) || found.iter().any(|f| f.0 == words(&above)) {
            above
        } else {
            entry.name.clone()
        };
        let key = words(&firm);
        let place = found
            .iter()
            .position(|(k, c, ..)| *k == key && c == code)
            .unwrap_or_else(|| {
                let record = company(
                    &firm,
                    &entry.url,
                    [
                        ("legal_form", super::legal_form(&firm).into()),
                        ("address", street.into()),
                        ("postal_code", code.into()),
                        ("city", city.into()),
                        ("country", "DE".into()),
                        ("industry", "tax advisor".into()),
                    ],
                );
                found.push((key, code.to_owned(), record, Vec::new()));
                found.len() - 1
            });
        if person {
            found[place].3.push(entry.name);
        }
    }
    let with_people = |(_, _, mut record, people): (_, _, Record, Vec<String>)| {
        if !people.is_empty() {
            record.text = format!("Tax advisers: {}", people.join(", "));
            record.fields.insert("people".into(), people.into());
        }
        record
    };
    found.into_iter().map(with_people).collect()
}

async fn page(http: &dyn Fetcher, name: &str, city: &str, code: &str) -> SondeResult<Page> {
    let fields = [
        ("nachnameOrFirmenname", name),
        ("ortFilter", city),
        ("plzFilter", code),
    ];
    let req = form(
        FetchRequest::new(web::url(&format!("{SITE}?lang=de"))?),
        fields,
    );
    Ok(parse(&body(http, req).await?))
}

#[async_trait]
impl Source for TaxAdvisers {
    fn name(&self) -> &'static str {
        "tax_advisers"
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
        if trade::trade(&what).is_none_or(|t| t.german != "Steuerberater") {
            return Ok(Vec::new());
        }
        let Some(place) = place::locate(http, &town)
            .await?
            .filter(|p| p.country == "de")
        else {
            return Ok(Vec::new());
        };
        let is_code = town.len() == 5 && town.bytes().all(|b| b.is_ascii_digit());
        let (city, code) = if is_code {
            ("", &*town)
        } else {
            (&*place.name, "")
        };
        let first = page(http, "", city, code).await?;
        if !first.too_many && !first.entries.is_empty() {
            return Ok(practices(first.entries));
        }
        // Too many for one page, or no town but a district or a state.
        let (codes, region) = if first.too_many {
            (first.postcodes, None)
        } else {
            let region = openstreetmap::region(http, &place).await?;
            (region.postcodes.clone(), Some(region))
        };
        let town = if region.is_some() { "" } else { city };
        let inside = |r: &Record| {
            let town = r
                .fields
                .get("city")
                .and_then(|c| c.as_str())
                .unwrap_or_default();
            region.as_ref().is_none_or(|region| region.has(town))
        };
        let load =
            |code: String| async move { Ok(practices(page(http, "", town, &code).await?.entries)) };
        let pages = stream::iter(codes).map(load).buffered(4);
        let pages = pages.map_ok(|mut found| {
            found.retain(inside);
            found
        });
        gather(pages, Vec::new(), req.max_results).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CARDS: &str = r#"<option value="">68159</option>
<a class="link-to-detail" href="details/0A/?lang=de"><p class="name text-wrap">Muster &amp; Kollegen<br>Steuerberatungsgesellschaft mbH</p><p class="address-display text-wrap">E 1 1<br>68159 Mannheim</p></a>
<a class="link-to-detail" href="details/0B/?lang=de"><p class="beruf text-wrap">Steuerberaterin</p><p class="name text-wrap">Erika Muster</p><p class="address-display text-wrap">Muster &amp; Kollegen<br>Steuerberatungsgesellschaft mbH<br>E 1 1<br>68159 Mannheim</p></a>
<a class="link-to-detail" href="details/0C/?lang=de"><p class="beruf text-wrap">Steuerberater</p><p class="name text-wrap">Max Beispiel</p><p class="address-display text-wrap">Haus Rheinblick<br>Musterweg 5<br>68159 Mannheim</p></a>"#;

    #[test]
    fn people_join_their_firm_and_the_others_stand_alone() {
        let page = parse(CARDS);
        assert!(!page.too_many);
        assert_eq!(page.postcodes, ["68159"]);
        let got = practices(page.entries);
        assert_eq!(got.len(), 2);
        assert_eq!(
            got[0].title,
            "Muster & Kollegen Steuerberatungsgesellschaft mbH"
        );
        assert_eq!(got[0].fields["people"][0], "Erika Muster");
        assert_eq!(got[0].fields["legal_form"], "mbH");
        assert_eq!(got[1].title, "Max Beispiel");
        assert_eq!(got[1].fields["address"], "Musterweg 5");
    }
}
