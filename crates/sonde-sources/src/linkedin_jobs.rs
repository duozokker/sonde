//! LinkedIn's job search as guests see it. Ported from JobSpy (MIT).

use crate::web::{self, between, markdown, plain};
use futures_util::{StreamExt, stream};
use sonde_proto::{
    ErrorCode, Fetcher, Record, SearchRequest, SearchTopic, SondeError, SondeResult, Source, Url,
    async_trait,
};

use std::time::Duration;
use tokio::time::{Instant, timeout_at};

const GUEST: &str = "https://www.linkedin.com/jobs-guest/jobs/api";
/// The first 60 jobs at once. It ignores every number of a later page.
const SEARCH: &str = "https://www.linkedin.com/jobs/search/";
const HINTS: &str = "https://www.linkedin.com/jobs-guest/api/typeaheadHits";
const PER_PAGE: usize = 10;
/// Jobs of a list whose own pages are read at once.
const AT_ONCE: usize = 5;
/// A whole search ends then, with what it has: a slow page costs only itself. A source has 20 s.
const BUDGET: Duration = Duration::from_secs(14);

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
                ("company_url", company_url(card).into()),
                ("location", part(card, "job-search-card__location").into()),
            ]),
            ..Record::default()
        })
    });
    read.collect()
}

/// `https://www.linkedin.com/company/example` of the first company in it.
fn company_url(html: &str) -> Option<String> {
    let (_, rest) = html.split_once(".linkedin.com/company/")?;
    let name = rest.split(['?', '"', '/', '&']).next()?;
    (!name.is_empty()).then(|| format!("https://www.linkedin.com/company/{name}"))
}

/// The four facts below the text, in this order in every language. The last two are the
/// field of work and the industries.
fn criterion(html: &str, at: usize) -> String {
    let nth = html.split("description__job-criteria-text ").nth(at + 1);
    let said = nth.and_then(|rest| rest.split_once('>')?.1.split_once("</"));
    said.map(|(said, _)| plain(said)).unwrap_or_default()
}

/// What stands before the `</div>` that ends this element, whatever is in it.
fn to_its_end(html: &str) -> &str {
    let mut depth = 0u32;
    for (at, _) in html.match_indices("div") {
        let before = &html[..at];
        if before.ends_with("</") {
            if depth == 0 {
                return &before[..at - 2];
            }
            depth -= 1;
        } else if before.ends_with('<') {
            depth += 1;
        }
    }
    html
}

fn posting(html: &str, id: &str) -> Record {
    let text = html.split_once("show-more-less-html__markup");
    let text = text.and_then(|(_, rest)| rest.split_once('>'));
    let text = markdown(text.map(|(_, rest)| to_its_end(rest)).unwrap_or_default());
    let missing: &[&str] = if text.is_empty() { &["text"] } else { &[] };
    Record {
        topic: SearchTopic::Job,
        title: part(html, "topcard__title"),
        url: format!("https://www.linkedin.com/jobs/view/{id}"),
        text,
        fields: web::fields([
            ("company", part(html, "topcard__org-name-link").into()),
            ("company_url", company_url(html).into()),
            ("seniority", criterion(html, 0).into()),
            ("employment_type", criterion(html, 1).into()),
            ("location", part(html, "topcard__flavor--bullet").into()),
            ("salary", part(html, "compensation__salary").into()),
            ("missing", missing.into()),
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

async fn board(http: &dyn Fetcher, query: &[(&str, &str)]) -> SondeResult<Vec<Record>> {
    let url = web::with_query(&format!("{GUEST}/seeMoreJobPostings/search"), query)?;
    let page = web::page(http, url).await?;
    listed(&String::from_utf8_lossy(&page.body))
}

/// The list is a piece of a page. A whole page without a job is a login.
fn listed(html: &str) -> SondeResult<Vec<Record>> {
    let found = cards(html);
    if found.is_empty() && html.contains("<html") {
        return Err(SondeError::new(
            ErrorCode::LoginRequired,
            "LinkedIn asked for a login instead of listing jobs",
        ));
    }
    Ok(found)
}

/// The name in the address of the company with this number, which its jobs link to.
pub(crate) async fn company(number: &str, http: &dyn Fetcher) -> SondeResult<Option<String>> {
    let jobs = board(http, &[("f_C", number), ("start", "0")]).await?;
    let url = jobs
        .iter()
        .find_map(|job| job.fields.get("company_url")?.as_str());
    Ok(url.and_then(|url| Some(url.rsplit_once('/')?.1.to_owned())))
}

/// Number and name of what LinkedIn's own search field offers first.
async fn hint(kind: &str, name: &str, http: &dyn Fetcher) -> SondeResult<Option<(String, String)>> {
    let mut query = vec![("typeaheadType", kind), ("query", name)];
    if kind == "GEO" {
        query.push((
            "geoTypes",
            "POPULATED_PLACE,ADMIN_DIVISION_2,MARKET_AREA,COUNTRY_REGION",
        ));
    }
    let page = web::page(http, web::with_query(HINTS, &query)?).await?;
    let hits = web::parse(&page.body)?;
    let hits = hits.as_array().map(Vec::as_slice).unwrap_or_default();
    let mut hits = hits.iter().map(|hit| {
        let text = |key| web::text(hit, key).to_owned();
        (text("/id"), text("/displayName"))
    });
    let first = hits.next();
    let exact = first
        .iter()
        .cloned()
        .chain(hits)
        .find(|(_, n)| n.eq_ignore_ascii_case(name));
    Ok(exact.or(first))
}

/// What the search page shows, or nothing where LinkedIn does not answer the question.
async fn at_once(query: &[(String, String)], http: &dyn Fetcher) -> Option<Vec<Record>> {
    let query: Vec<_> = query.iter().map(|(k, v)| (&**k, &**v)).collect();
    let page = web::page(http, web::with_query(SEARCH, &query).ok()?).await;
    let html = String::from_utf8_lossy(&page.ok()?.body).into_owned();
    let found = cards(&html);
    // Only this says that there are none.
    (!found.is_empty() || html.contains("no-results")).then_some(found)
}

/// The jobs, and whether a later page of them did not come.
async fn pages(
    query: &[(String, String)],
    limit: usize,
    end: Instant,
    http: &dyn Fetcher,
) -> SondeResult<(Vec<Record>, bool)> {
    if let Ok(Some(found)) = timeout_at(end, at_once(query, http)).await {
        return Ok((found, false));
    }
    let mut found: Vec<Record> = Vec::new();
    while found.len() < limit {
        let start = found.len().to_string();
        let mut page: Vec<_> = query.iter().map(|(k, v)| (&**k, &**v)).collect();
        page.push(("start", &start));
        let page = match timeout_at(end, board(http, &page)).await {
            Ok(Ok(page)) => page,
            _ if !found.is_empty() => return Ok((found, true)),
            Ok(Err(e)) => return Err(e),
            Err(_) => return Err(SondeError::timeout("linkedin_jobs", 14_000)),
        };
        let full = page.len() >= PER_PAGE;
        found.extend(page);
        if !full {
            break;
        }
    }
    Ok((found, false))
}

async fn details(job: Record, end: Instant, http: &dyn Fetcher) -> Record {
    let id = job.url.rsplit('/').next().unwrap_or_default().to_owned();
    // The same job at two addresses. A refusal may come as a page without one.
    let mut more = None;
    for url in [format!("{GUEST}/jobPosting/{id}"), job.url.clone()] {
        let page = timeout_at(end, async { web::page(http, web::url(&url)?).await });
        let Ok(page) = page.await else { break };
        let read = page.map(|page| posting(&String::from_utf8_lossy(&page.body), &id));
        more = read.ok().filter(|job| !job.title.is_empty());
        if more.is_some() {
            break;
        }
    }
    let Some(more) = more else {
        let missing = [("missing", serde_json::json!(["text"]))];
        return Record {
            fields: job.fields.into_iter().chain(web::fields(missing)).collect(),
            ..job
        };
    };
    let mut fields = more.fields;
    fields.extend(job.fields);
    Record {
        text: more.text,
        fields,
        ..job
    }
}

/// A search as in the address of the job board. `company` takes a name as well, which the
/// board itself only knows by its number.
async fn search(url: &Url, limit: usize, http: &dyn Fetcher) -> SondeResult<Vec<Record>> {
    let end = Instant::now() + BUDGET;
    let asked: Vec<(String, String)> = url.query_pairs().into_owned().collect();
    let value = |key: &str| asked.iter().find(|(k, v)| k == key && !v.is_empty());
    let mut query: Vec<(String, String)> = Vec::new();
    for key in [
        "keywords", "f_C", "f_TPR", "f_JT", "f_E", "f_WT", "geoId", "sortBy",
    ] {
        query.extend(value(key).cloned());
    }
    if let Some((_, name)) = value("company") {
        let Some((id, _)) = hint("COMPANY", name, http).await? else {
            return Err(SondeError::new(
                ErrorCode::NotFound,
                "LinkedIn knows no company of this name",
            ));
        };
        query.push(("f_C".into(), id));
    }
    let place = value("location").map(|(_, place)| place.clone());
    query.extend(value("location").cloned());
    let (mut found, mut short) = pages(&query, limit, end, http).await?;
    if let Some(place) = place.filter(|_| value("geoId").is_none()) {
        // LinkedIn guesses what a place is: it finds nothing in Amsterdam, and for München
        // jobs in Nuremberg. Its search field knows both, the second under another name.
        let hit = timeout_at(end, hint("GEO", &place, http)).await;
        let town = place
            .split(',')
            .next()
            .unwrap_or_default()
            .trim()
            .to_lowercase();
        let hit = match hit {
            Ok(Ok(hit)) => hit,
            // Nobody said which town it was, so the jobs have to.
            _ => {
                let there = |job: &Record| {
                    let place = job.fields.get("location").and_then(|l| l.as_str());
                    place.is_some_and(|l| l.to_lowercase().contains(&town))
                };
                short |= !found.iter().any(there);
                None
            }
        };
        let hit = hit.filter(|(_, name)| found.is_empty() || !name.to_lowercase().contains(&town));
        if let Some((id, _)) = hit {
            query.push(("geoId".into(), id));
            match pages(&query, limit, end, http).await {
                Ok(there) => (found, short) = there,
                Err(e) if found.is_empty() => return Err(e),
                // Better the first answer than none, but it may be of another town.
                Err(_) => short = true,
            }
        }
    }
    found.truncate(limit);
    let jobs = stream::iter(found).map(|job| details(job, end, http));
    let jobs: Vec<_> = jobs.buffered(AT_ONCE).collect().await;
    let words: Vec<_> = ["keywords", "company", "location"]
        .into_iter()
        .filter_map(|key| Some(value(key)?.1.as_str()))
        .collect();
    let missing: &[&str] = if short { &["jobs"] } else { &[] };
    let head = Record {
        title: format!("LinkedIn jobs: {}", words.join(", ")),
        url: url.to_string(),
        fields: web::fields([("kind", "jobs".into()), ("missing", missing.into())]),
        cut: short,
        ..Record::default()
    };
    Ok(std::iter::once(head).chain(jobs).collect())
}

fn is_search(url: &Url) -> bool {
    let ours = url
        .host_str()
        .is_some_and(|h| h == "linkedin.com" || h.ends_with(".linkedin.com"));
    ours && url.path().trim_end_matches('/') == "/jobs/search"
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
            let page = web::page(http, url).await;
            let page = page.and_then(|page| listed(&String::from_utf8_lossy(&page.body)));
            let page = match page {
                Err(e) if found.is_empty() => return Err(e),
                Err(_) => {
                    found[0].cut = true;
                    break;
                }
                Ok(page) => page,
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
        job_id(url).is_some() || is_search(url)
    }
    async fn read(
        &self,
        url: &Url,
        limit: Option<usize>,
        http: &dyn Fetcher,
    ) -> SondeResult<Vec<Record>> {
        if is_search(url) {
            return search(url, limit.unwrap_or(PER_PAGE).min(5 * PER_PAGE), http).await;
        }
        let id = job_id(url).unwrap_or_default();
        let page = web::page(http, web::url(&format!("{GUEST}/jobPosting/{id}"))?).await?;
        let job = posting(&String::from_utf8_lossy(&page.body), id);
        Ok(Vec::from_iter((!job.title.is_empty()).then_some(job)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sonde_proto::{ChallengeVerdict, FetchRequest, FetchResponse, HeaderList};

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
        assert_eq!(
            found[0].fields["company_url"],
            "https://www.linkedin.com/company/muster"
        );
        assert_eq!(found[1].fields["company"], "Hidden GmbH");
        assert!(!found[1].fields.contains_key("company_url"));
        assert_eq!(found[1].fields["location"], "Greater Freiburg Area");
        assert_eq!(found[1].published_date.as_deref(), Some("2026-11-10"));

        let job = posting(include_str!("../fixtures/linkedin_job.html"), "4000000001");
        assert_eq!(job.title, "Tax Clerk");
        assert_eq!(job.fields["location"], "Freiburg, Germany");
        assert_eq!(job.fields["seniority"], "Entry level");
        assert_eq!(job.fields["employment_type"], "Full-time");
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

    /// Every answer takes 7 s.
    struct Slow(Board);

    #[async_trait]
    impl Fetcher for Slow {
        async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
            tokio::time::sleep(Duration::from_secs(7)).await;
            self.0.fetch(req).await
        }
        fn classify(&self, _: u16, _: &HeaderList, _: &[u8]) -> ChallengeVerdict {
            ChallengeVerdict::default()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_second_try_keeps_the_first_jobs() {
        let slow = Slow(Board(std::sync::Mutex::default()));
        let url = "https://www.linkedin.com/jobs/search?keywords=clerk&location=M%C3%BCnchen";
        let start = Instant::now();
        let url = Url::parse(url).unwrap();
        let got = LinkedInJobs.read(&url, Some(5), &slow).await.unwrap();
        assert!(
            start.elapsed() <= Duration::from_secs(15),
            "{:?}",
            start.elapsed()
        );
        assert_eq!((got.len(), got[0].cut), (3, true));
        assert_eq!(got[0].fields["missing"], serde_json::json!(["jobs"]));
        assert_eq!(got[1].fields["missing"], serde_json::json!(["text"]));
    }

    /// The board knows Munich by its number only, and nothing of a town called Nowhere.
    struct Board(std::sync::Mutex<Vec<String>>);

    #[async_trait]
    impl Fetcher for Board {
        async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
            let url = req.url.to_string();
            self.0.lock().unwrap().push(url.clone());
            let busy = self.0.lock().unwrap()[0].contains("keywords=busy");
            let two = include_str!("../fixtures/linkedin_jobs.html").to_owned();
            let (status, body) = match &*url {
                u if u.contains("query=Muster") => (200, r#"[{"id":"7","displayName":"Muster & Partner"},{"id":"8","displayName":"muster"}]"#.to_owned()),
                u if u.contains("query=M%C3%BCnchen") => (200, r#"[{"id":"9","displayName":"Munich, Bavaria, Germany"}]"#.to_owned()),
                u if u.contains("typeahead") => (200, "[]".to_owned()),
                u if u.contains("4000000002") => (500, String::new()),
                u if u.contains("jobPosting/") && busy => (200, String::new()),
                u if u.contains("jobPosting/") || u.contains("/jobs/view/") => (200, include_str!("../fixtures/linkedin_job.html").to_owned()),
                u if u.contains("Nowhere") => (200, "<section class=\"no-results\">".to_owned()),
                u if u.contains("keywords=empty") && u.starts_with(SEARCH) => (200, String::new()),
                u if u.contains("keywords=many") && u.starts_with(SEARCH) => (500, String::new()),
                u if u.contains("keywords=busy") && u.contains("geoId=9") => (500, String::new()),
                u if u.contains("keywords=many") && u.contains("start=0") => (200, two.repeat(5)),
                u if u.contains("keywords=many") => (500, String::new()),
                _ => (200, two),
            };
            Ok(FetchResponse {
                final_url: req.url,
                status,
                headers: HeaderList::default(),
                body: body.into(),
                truncated: false,
                redirects: Vec::new(),
                challenge: ChallengeVerdict::default(),
                elapsed_ms: 0,
            })
        }
        fn classify(&self, _: u16, _: &HeaderList, _: &[u8]) -> ChallengeVerdict {
            ChallengeVerdict::default()
        }
    }

    async fn asked(query: &str) -> (Vec<Record>, Vec<String>) {
        asked_for(query, 5).await
    }

    async fn asked_for(query: &str, limit: usize) -> (Vec<Record>, Vec<String>) {
        let board = Board(std::sync::Mutex::default());
        let url = Url::parse(&format!("https://www.linkedin.com/jobs/search?{query}")).unwrap();
        assert!(LinkedInJobs.reads(&url));
        let got = LinkedInJobs.read(&url, Some(limit), &board).await.unwrap();
        (got, board.0.into_inner().unwrap())
    }

    #[tokio::test]
    async fn a_search_with_what_each_job_says() {
        let (got, urls) = asked("keywords=clerk&company=Muster&location=Berlin").await;
        assert_eq!(got[0].title, "LinkedIn jobs: clerk, Muster, Berlin");
        assert_eq!(got.len(), 3);
        // The company of exactly this name, not the first.
        assert!(urls.iter().any(|u| u.contains("f_C=8")), "{urls:?}");
        assert_eq!(got[1].text, "**About us**\n\nWe work with DATEV.");
        assert_eq!(got[1].fields["seniority"], "Entry level");
        assert_eq!(got[1].title, "Tax & Payroll Clerk (m/f/d)");
        assert_eq!(got[2].fields["missing"], serde_json::json!(["text"]));
        assert_eq!(got[2].fields["company"], "Hidden GmbH");
    }

    #[tokio::test]
    async fn places_are_asked_for_by_number_only_when_linkedin_guesses() {
        let numbered = |urls: &[String]| urls.iter().any(|u| u.contains("geoId=9"));
        let (_, urls) = asked("keywords=clerk&location=M%C3%BCnchen").await;
        assert!(numbered(&urls));
        let (_, urls) = asked("keywords=clerk&location=Berlin").await;
        assert!(!numbered(&urls));
        let (got, _) = asked("keywords=clerk&location=Nowhere").await;
        assert_eq!(got.len(), 1);
    }

    #[tokio::test]
    async fn a_refusal_on_the_way_keeps_what_was_found_and_is_said() {
        let short = serde_json::json!(["jobs"]);
        let (got, _) = asked("keywords=busy&location=M%C3%BCnchen").await;
        assert_eq!((got.len(), &got[0].fields["missing"]), (3, &short));
        // Its other address had the job.
        assert_eq!(got[1].fields["seniority"], "Entry level");
        assert!(!got[1].fields.contains_key("missing"));
        let (got, _) = asked_for("keywords=many", 20).await;
        assert_eq!((got.len(), &got[0].fields["missing"]), (11, &short));
        let (got, _) = asked("keywords=empty").await;
        assert_eq!(got.len(), 3);
        let (got, _) = asked("keywords=many").await;
        assert_eq!(got.len(), 6);
        assert!(!got[0].fields.contains_key("missing"));
    }

    #[test]
    fn a_text_ends_where_its_element_does() {
        let html = include_str!("../fixtures/linkedin_job.html");
        let inner = "<p>We work with DATEV.</p>";
        assert!(html.contains(inner));
        let nested = format!("<div><div>One</div>{inner}</div><p>Two</p>");
        let job = posting(&html.replace(inner, &nested), "1");
        assert!(job.text.contains("DATEV"), "{}", job.text);
        assert!(job.text.ends_with("Two"), "{}", job.text);
        assert!(!job.fields.contains_key("missing"));
        // A page that names the job and hides the rest behind a login.
        let hidden = html.replace("show-more-less-html__markup", "x");
        let job = posting(&hidden, "1");
        assert_eq!(job.fields["missing"], serde_json::json!(["text"]));
    }

    #[tokio::test]
    async fn a_login_is_not_an_empty_list() {
        let login = "<!DOCTYPE html><html><form>Sign in</form></html>";
        assert_eq!(listed(login).unwrap_err().code, ErrorCode::LoginRequired);
        assert!(listed("<!DOCTYPE html>\n<!---->").unwrap().is_empty());
        // Neither is ten jobs and then a refusal the whole.
        let mut req = SearchRequest::new("many");
        req.max_results = 20;
        let board = Board(std::sync::Mutex::default());
        let got = LinkedInJobs.find(&req, &board).await.unwrap();
        assert_eq!((got.len(), got[0].cut), (10, true));
    }

    #[tokio::test]
    async fn a_company_by_number() {
        let board = Board(std::sync::Mutex::default());
        let name = company("1035", &board).await.unwrap();
        assert_eq!(name.as_deref(), Some("muster"));
    }
}
