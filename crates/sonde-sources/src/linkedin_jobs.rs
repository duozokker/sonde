//! LinkedIn's job search as guests see it. Ported from JobSpy (MIT).

use crate::web::{self, between, markdown, plain};
use sonde_proto::{
    Fetcher, Record, SearchRequest, SearchTopic, SondeResult, Source, Url, async_trait,
};

const GUEST: &str = "https://www.linkedin.com/jobs-guest/jobs/api";
const PER_PAGE: usize = 10;

pub(crate) struct LinkedInJobs;

/// Text of the first element with this class.
fn part(html: &str, class: &str) -> String {
    let inner = html.split_once(class).and_then(|(_, rest)| {
        let (_, inner) = rest.split_once('>')?;
        inner.split_once("</").map(|(inner, _)| inner)
    });
    plain(inner.unwrap_or_default())
}

fn cards(html: &str) -> Vec<Record> {
    let cards = html.split("data-entity-urn=\"urn:li:jobPosting:").skip(1);
    let read = cards.filter_map(|card| {
        let id = card.split('"').next()?;
        let title = part(card, "base-search-card__title");
        let company = match part(card, "hidden-nested-link") {
            unlinked if unlinked.is_empty() => part(card, "base-search-card__subtitle"),
            linked => linked,
        };
        (!title.is_empty()).then(|| Record {
            topic: SearchTopic::Job,
            title,
            url: format!("https://www.linkedin.com/jobs/view/{id}"),
            published_date: between(card, "datetime=\"", "\"").map(Into::into),
            fields: web::fields([
                ("company", company.into()),
                ("location", part(card, "job-search-card__location").into()),
            ]),
            ..Record::default()
        })
    });
    read.collect()
}

fn posting(html: &str, id: &str) -> Record {
    let text = between(html, "show-more-less-html__markup", "</section>")
        .and_then(|rest| rest.split_once('>'))
        .and_then(|(_, rest)| rest.split_once("</div>"));
    Record {
        topic: SearchTopic::Job,
        title: part(html, "topcard__title"),
        url: format!("https://www.linkedin.com/jobs/view/{id}"),
        text: markdown(text.unwrap_or_default().0),
        fields: web::fields([
            ("company", part(html, "topcard__org-name-link").into()),
            ("location", part(html, "topcard__flavor--bullet").into()),
            ("salary", part(html, "compensation__salary").into()),
        ]),
        ..Record::default()
    }
}

/// `/jobs/view/<id>` or `/jobs/view/<title>-<id>`.
fn job_id(url: &Url) -> Option<&str> {
    let ours = url.host_str()?.ends_with("linkedin.com");
    let slug = url.path().strip_prefix("/jobs/view/")?;
    let id = slug.trim_end_matches('/').rsplit('-').next()?;
    (ours && !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())).then_some(id)
}

#[async_trait]
impl Source for LinkedInJobs {
    fn name(&self) -> &'static str {
        "linkedin_jobs"
    }
    fn topics(&self) -> &'static [SearchTopic] {
        &[SearchTopic::Job]
    }
    async fn find(&self, req: &SearchRequest, http: &dyn Fetcher) -> SondeResult<Vec<Record>> {
        let mut found: Vec<Record> = Vec::new();
        if web::domain(req).is_some() {
            return Ok(found);
        }
        let since = req
            .time_range
            .map(|r| format!("r{}", web::days(r) * 86_400));
        while found.len() < req.max_results.min(5 * PER_PAGE) {
            let start = found.len().to_string();
            let mut query = vec![("keywords", req.query.as_str()), ("start", &start)];
            query.extend(req.location.as_deref().map(|l| ("location", l)));
            query.extend(since.as_deref().map(|s| ("f_TPR", s)));
            let url = web::with_query(&format!("{GUEST}/seeMoreJobPostings/search"), &query)?;
            let page = match web::page(http, url).await {
                Err(e) if found.is_empty() => return Err(e),
                Err(_) => break,
                Ok(page) => cards(&String::from_utf8_lossy(&page.body)),
            };
            let full = page.len() >= PER_PAGE;
            found.extend(page);
            if !full {
                break;
            }
        }
        Ok(found)
    }
    fn reads(&self, url: &Url) -> bool {
        job_id(url).is_some()
    }
    async fn read(
        &self,
        url: &Url,
        _: Option<usize>,
        http: &dyn Fetcher,
    ) -> SondeResult<Vec<Record>> {
        let id = job_id(url).unwrap_or_default();
        let page = web::page(http, web::url(&format!("{GUEST}/jobPosting/{id}"))?).await?;
        let job = posting(&String::from_utf8_lossy(&page.body), id);
        Ok(Vec::from_iter((!job.title.is_empty()).then_some(job)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cards_and_the_job_itself() {
        let found = cards(include_str!("../fixtures/linkedin_jobs.html"));
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].title, "Tax & Payroll Clerk (m/f/d)");
        assert_eq!(
            found[0].url,
            "https://www.linkedin.com/jobs/view/4000000001"
        );
        assert_eq!(found[0].fields["company"], "Muster & Partner");
        assert_eq!(found[1].fields["company"], "Hidden GmbH");
        assert_eq!(found[1].fields["location"], "Greater Freiburg Area");
        assert_eq!(found[1].published_date.as_deref(), Some("2026-11-10"));

        let job = posting(include_str!("../fixtures/linkedin_job.html"), "4000000001");
        assert_eq!(job.title, "Tax Clerk");
        assert_eq!(job.fields["location"], "Freiburg, Germany");
        assert_eq!(job.text, "**About us**\n\nWe work with DATEV.");
    }

    #[test]
    fn job_addresses() {
        let id = |url: &str| job_id(&Url::parse(url).unwrap()).map(str::to_owned);
        let known = "https://de.linkedin.com/jobs/view/clerk-m%C3%BCllheim-at-x-4000000001?trk=a";
        assert_eq!(id(known).as_deref(), Some("4000000001"));
        assert_eq!(
            id("https://www.linkedin.com/jobs/view/4000000001/").as_deref(),
            Some("4000000001")
        );
        assert_eq!(id("https://www.linkedin.com/company/x"), None);
    }
}
