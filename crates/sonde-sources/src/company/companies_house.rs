//! Companies House, the British register, from its public search pages.

use super::{Ask, ask, company, decoded, link, names, or_empty, place, re, text, trade, visible};
use regex::Regex;
use sonde_proto::{
    FetchRequest, Fetcher, Record, SearchRequest, SearchTopic, SondeResult, Source, async_trait,
};
use std::sync::LazyLock;

const SITE: &str = "https://find-and-update.company-information.service.gov.uk";

pub(super) struct CompaniesHouse;

/// Both result pages: a link to the company, then its facts line by line.
fn parse(html: &str) -> Vec<Record> {
    static ROW: LazyLock<Regex> = LazyLock::new(|| {
        re(
            r#"(?s)href="?/company/(\w{8})"?[^>]*>(.*?)(?:</a>|<span)(.*?)(?:</tr>|</li>\s*(?:<li class="type|</ul>))"#,
        )
    });
    static SINCE: LazyLock<Regex> =
        LazyLock::new(|| re(r"(?:Incorporated|Registered) on (\d{1,2} \w+ \d{4})"));
    static CODE: LazyLock<Regex> = LazyLock::new(|| re(r"\b[A-Z]{1,2}\d[A-Z\d]? \d[A-Z]{2}$"));
    ROW.captures_iter(html)
        .map(|c| {
            let facts = visible(&c[3]);
            let address = facts.lines().find(|l| CODE.is_match(l));
            let sic = facts.lines().find_map(|l| l.strip_prefix("SIC codes - "));
            let form = facts
                .lines()
                .find(|l| l.contains("company") || l.contains("artnership"));
            company(
                &decoded(&c[2]),
                &format!("{SITE}/company/{}", &c[1]),
                &[
                    ("legal_form", form.filter(|f| !f.contains("(link")).into()),
                    ("address", address.into()),
                    (
                        "postal_code",
                        address
                            .and_then(|a| CODE.find(a))
                            .map(|m| m.as_str())
                            .into(),
                    ),
                    ("country", "GB".into()),
                    ("register", format!("Companies House {}", &c[1]).into()),
                    ("industry", sic.map(|s| format!("SIC {s}")).into()),
                    (
                        "founded",
                        SINCE.captures(&facts).map(|c| c[1].to_owned()).into(),
                    ),
                ],
            )
        })
        .collect()
}

#[async_trait]
impl Source for CompaniesHouse {
    fn name(&self) -> &'static str {
        "companies_house"
    }
    fn topics(&self) -> &'static [SearchTopic] {
        &[SearchTopic::Company]
    }
    async fn find(&self, req: &SearchRequest, http: &dyn Fetcher) -> SondeResult<Vec<Record>> {
        let Ask::Named { what, place: town } = ask(req) else {
            return Ok(Vec::new());
        };
        let trade = trade::trade(&what);
        let Some(town) = town else {
            if trade.is_some() {
                return Ok(Vec::new());
            }
            let mut url = link(&format!("{SITE}/search/companies"))?;
            url.query_pairs_mut().append_pair("q", &what);
            let mut found = parse(&text(http, FetchRequest::new(url)).await?);
            found.retain(|r| names(&what, &r.title));
            return Ok(found);
        };
        let Some(place) = place::locate(http, &town)
            .await?
            .filter(|p| p.country == "gb")
        else {
            return Ok(Vec::new());
        };
        let mut found = Vec::new();
        for page in 1..=req.max_results.div_ceil(20).min(10) {
            let mut url = link(&format!("{SITE}/advanced-search/get-results?status=active"))?;
            {
                let mut query = url.query_pairs_mut();
                match trade {
                    Some(t) => query.append_pair("sicCodes", t.sic),
                    None => query.append_pair("companyNameIncludes", &what),
                };
                if !place.is_country {
                    query.append_pair("registeredOfficeAddress", &place.name);
                }
                query.append_pair("page", &page.to_string());
            }
            let got = parse(&or_empty(text(http, FetchRequest::new(url)).await)?);
            let last = got.len() < 20;
            found.extend(got);
            if last {
                break;
            }
        }
        Ok(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_both_result_pages() {
        let got = parse(
            r#"<tr><td><h2><a class="govuk-link" href=/company/14000000 target="_blank">MUSTER &amp; SONS LTD<span class="x">(link opens)</span></a></h2>
<ul><li>Private limited company</li><li>14000000 - Incorporated on 17 May 2022</li><li>26 Sample Way, Brighton, England BN1 8BA</li><li>SIC codes - 69201, 69202</li></ul></td></tr>
<ul><li class="type-company"><h3><a class="govuk-link" href="/company/09000000" onclick="x"title="View company"> SAMPLE BANK LIMITED </a></h3>
<p>09000000 - Incorporated on 18 February 2015</p><p>5 Sample Street, London, England, EC2A 2AG</p></li></ul>"#,
        );
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].title, "MUSTER & SONS LTD");
        assert_eq!(got[0].fields["industry"], "SIC 69201, 69202");
        assert_eq!(got[1].fields["postal_code"], "EC2A 2AG");
        assert_eq!(got[1].fields["founded"], "18 February 2015");
    }
}
