//! Open jobs straight from a company's applicant system. Every system offers the same public
//! list, so one table describes them all.

use crate::{structured, web};
use futures_util::future::join_all;
use serde_json::{Value, json};
use sonde_proto::{
    ErrorCode, Fetcher, Record, SearchRequest, SearchTopic, SondeError, SondeResult, Source, Url,
    async_trait,
};

/// `*` is the company's name with the system. The other fields are JSON pointers, `jobs` into
/// the answer and the rest into one job.
struct System {
    pages: &'static [&'static str],
    api: &'static str,
    jobs: &'static str,
    title: &'static str,
    /// Or the address itself, with `#` for the job's `/id`.
    url: &'static str,
    company: &'static str,
    location: &'static str,
    text: &'static [&'static str],
    date: &'static str,
    remote: &'static str,
    salary: &'static str,
}

const SYSTEMS: [System; 10] = [
    System {
        pages: &[
            "greenhouse.io/embed/job_board?for=*",
            "greenhouse.io/embed/job_board/js?for=*",
            "boards.greenhouse.io/*",
            "job-boards.greenhouse.io/*",
            "boards.eu.greenhouse.io/*",
            "job-boards.eu.greenhouse.io/*",
            "boards-api.greenhouse.io/v1/boards/*",
        ],
        api: "https://boards-api.greenhouse.io/v1/boards/*/jobs?content=true",
        jobs: "/jobs",
        title: "/title",
        url: "/absolute_url",
        company: "/company_name",
        location: "/location/name",
        text: &["/content"],
        date: "/first_published",
        remote: "",
        salary: "",
    },
    LEVER,
    System {
        pages: &["jobs.eu.lever.co/*", "api.eu.lever.co/v0/postings/*"],
        api: "https://api.eu.lever.co/v0/postings/*?mode=json",
        ..LEVER
    },
    System {
        pages: &[
            "jobs.ashbyhq.com/*",
            "api.ashbyhq.com/posting-api/job-board/*",
        ],
        api: "https://api.ashbyhq.com/posting-api/job-board/*?includeCompensation=true",
        jobs: "/jobs",
        title: "/title",
        url: "/jobUrl",
        company: "",
        location: "/location",
        text: &["/descriptionHtml"],
        date: "/publishedAt",
        remote: "/isRemote",
        salary: "/compensation/compensationTierSummary",
    },
    System {
        pages: &["*.jobs.personio.de", "*.jobs.personio.com"],
        api: "https://*.jobs.personio.de/xml",
        jobs: "",
        title: "/name",
        url: "https://*.jobs.personio.de/job/#",
        company: "/subcompany",
        location: "/office",
        text: &["/text"],
        date: "/createdAt",
        remote: "",
        salary: "",
    },
    System {
        pages: &["apply.workable.com/*"],
        api: "https://apply.workable.com/api/v1/widget/accounts/*?details=true",
        jobs: "/jobs",
        title: "/title",
        url: "/url",
        company: "/name",
        location: "/city",
        text: &["/description"],
        date: "/published_on",
        remote: "/telecommuting",
        salary: "",
    },
    System {
        pages: &["*.recruitee.com"],
        api: "https://*.recruitee.com/api/offers/",
        jobs: "/offers",
        title: "/title",
        url: "/careers_url",
        company: "/company_name",
        location: "/location",
        text: &["/description", "/requirements"],
        date: "/published_at",
        remote: "/remote",
        salary: "",
    },
    System {
        pages: &[
            "jobs.smartrecruiters.com/*",
            "careers.smartrecruiters.com/*",
        ],
        api: "https://api.smartrecruiters.com/v1/companies/*/postings?limit=100",
        jobs: "/content",
        title: "/name",
        url: "https://jobs.smartrecruiters.com/*/#",
        company: "/company/name",
        location: "/location/fullLocation",
        text: &[],
        date: "/releasedDate",
        remote: "/location/remote",
        salary: "",
    },
    System {
        pages: &["*.teamtailor.com"],
        api: "https://*.teamtailor.com/jobs.json",
        jobs: "/items",
        title: "/title",
        url: "/url",
        company: "/_jobposting/hiringOrganization/name",
        location: "/_jobposting/jobLocation/0/address/addressLocality",
        text: &["/content_html"],
        date: "/date_published",
        remote: "",
        salary: "",
    },
    System {
        pages: &["*.breezy.hr"],
        api: "https://*.breezy.hr/json",
        jobs: "",
        title: "/name",
        url: "/url",
        company: "/company/name",
        location: "/location/name",
        text: &[],
        date: "/published_date",
        remote: "/location/is_remote",
        salary: "/salary",
    },
];

const LEVER: System = System {
    pages: &["jobs.lever.co/*", "api.lever.co/v0/postings/*"],
    api: "https://api.lever.co/v0/postings/*?mode=json",
    jobs: "",
    title: "/text",
    url: "/hostedUrl",
    company: "",
    location: "/categories/location",
    text: &["/description", "/lists", "/additional"],
    date: "/createdAt",
    remote: "",
    salary: "",
};

/// Not companies: the systems' own pages and assets.
const RESERVED: [&str; 14] = [
    "api", "app", "assets", "careers", "cdn", "embed", "help", "j", "jobs", "support", "static",
    "www", "v1", "account",
];

/// The applicant system that an address, or any page, points to.
fn board(html: &str) -> Option<(&'static System, String)> {
    let name = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    let find = |page: &str| {
        let (before, after) = page.split_once('*')?;
        let mark = if before.is_empty() { after } else { before };
        let mut names = html.match_indices(mark).filter_map(|(at, _)| {
            let found = if before.is_empty() {
                let left = &html[..at];
                &left[left.trim_end_matches(name).len()..]
            } else {
                let right = &html[at + mark.len()..];
                &right[..right.len() - right.trim_start_matches(name).len()]
            };
            (!found.is_empty() && !RESERVED.contains(&found)).then(|| found.to_owned())
        });
        names.next()
    };
    let known = SYSTEMS.iter();
    let mut hits = known.filter_map(|s| Some((s, s.pages.iter().find_map(|p| find(p))?)));
    hits.next()
}

fn html(value: &Value) -> String {
    match value {
        // Greenhouse escapes its HTML once more.
        Value::String(s) if s.starts_with("&lt;") => s
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&amp;", "&"),
        Value::String(s) => s.clone(),
        Value::Array(parts) => {
            let part = |p| {
                format!(
                    "<h3>{}</h3><ul>{}</ul>",
                    web::text(p, "/text"),
                    web::text(p, "/content")
                )
            };
            parts.iter().map(part).collect()
        }
        _ => String::new(),
    }
}

fn record(system: &System, name: &str, answer: &Value, job: &Value) -> Record {
    let at = |pointer: &str| match pointer {
        "" => Value::Null,
        _ => job.pointer(pointer).cloned().unwrap_or_default(),
    };
    let id = match &job["id"] {
        Value::String(id) => id.clone(),
        id => id.to_string(),
    };
    let company = [
        web::text(job, system.company),
        web::text(answer, system.company),
        name,
    ];
    let html: String = system.text.iter().map(|p| html(&at(p))).collect();
    Record {
        topic: SearchTopic::Job,
        title: web::text(job, system.title).trim().into(),
        url: match system.url.strip_prefix('/') {
            Some(_) => web::text(job, system.url).into(),
            None => system.url.replace('*', name).replace('#', &id),
        },
        text: web::markdown(&html),
        published_date: match at(system.date) {
            Value::Number(ms) => web::day(ms.as_i64().unwrap_or_default() / 1000),
            date => date.as_str().map(|d| d.chars().take(10).collect()),
        },
        fields: web::fields([
            (
                "company",
                company.iter().find(|c| !c.is_empty()).copied().into(),
            ),
            ("location", at(system.location)),
            ("remote", at(system.remote)),
            ("salary", at(system.salary)),
        ]),
        ..Record::default()
    }
}

/// Personio's list is XML; its search has JSON, but without the descriptions.
fn personio(xml: &str) -> Value {
    let tag = |xml, name: &str| web::between(xml, &format!("<{name}>"), &format!("</{name}>"));
    let jobs = xml.split("<position>").skip(1).map(|job| {
        let text = tag(job, "jobDescriptionCombined").unwrap_or_default().trim();
        let text = text.trim_start_matches("<![CDATA[").trim_end_matches("]]>");
        let offices = job.split("<office>").skip(1);
        let offices: Vec<_> = offices.filter_map(|o| o.split('<').next()).collect();
        let plain = |name| web::plain(tag(job, name).unwrap_or_default());
        json!({
            "id": plain("id"), "name": plain("name"), "subcompany": plain("subcompany"),
            "createdAt": plain("createdAt"), "office": web::plain(&offices.join(", ")), "text": text,
        })
    });
    jobs.collect()
}

async fn jobs(http: &dyn Fetcher, (system, name): (&System, String)) -> SondeResult<Vec<Record>> {
    let url = web::url(&system.api.replace('*', &name))?;
    let answer = if system.api.ends_with("/xml") {
        // Descriptions come in one language only, and are missing in the others.
        let english = web::url(&format!("{url}?language=en"))?;
        let (own, english) = futures_util::join!(web::page(http, url), web::page(http, english));
        let own = String::from_utf8_lossy(&own?.body).into_owned();
        let english = english.map(|p| String::from_utf8_lossy(&p.body).into_owned());
        let described = |xml: &String| xml.contains("<jobDescriptionCombined>");
        personio(
            &english
                .ok()
                .filter(|e| described(e) && !described(&own))
                .unwrap_or(own),
        )
    } else {
        web::api(http, url).await?
    };
    let list = answer.pointer(system.jobs).and_then(Value::as_array);
    let list = list.ok_or_else(|| SondeError::new(ErrorCode::UpstreamFailed, "no job list"))?;
    let read = |job| record(system, &name, &answer, job);
    Ok(list.iter().map(read).collect())
}

/// Links that lead to a company's open jobs.
fn career_links(html: &str, base: &Url) -> Vec<Url> {
    const HINTS: [&str; 6] = ["career", "karriere", "jobs", "stellen", "join-us", "vacanc"];
    let mut links: Vec<Url> = Vec::new();
    for href in html.split("href=").skip(1) {
        let href = href.trim_start_matches(['"', '\'']);
        let href = href
            .split(['"', '\'', ' ', '>', '#'])
            .next()
            .unwrap_or_default();
        let lower = href.to_lowercase();
        if let Ok(link) = base.join(href)
            && HINTS.iter().any(|h| lower.contains(h))
            && !lower.ends_with(".css")
            && !lower.ends_with(".js")
            && !links.contains(&link)
        {
            links.push(link);
        }
    }
    links.sort_by_key(|l| l.as_str().len());
    links.truncate(4);
    links
}

/// Follows the company's own links, because a guessed name may be someone else's.
async fn of_company(http: &dyn Fetcher, domain: &str) -> SondeResult<Vec<Record>> {
    let home = web::page(http, web::url(&format!("https://{domain}/"))?).await?;
    let html = String::from_utf8_lossy(&home.body);
    if let Some(board) = board(&html) {
        return jobs(http, board).await;
    }
    let links = career_links(&html, &home.final_url);
    let pages = join_all(links.into_iter().map(|link| web::page(http, link))).await;
    let pages: Vec<_> = pages.into_iter().flatten().collect();
    let mut stated = Vec::new();
    for page in &pages {
        let html = String::from_utf8_lossy(&page.body);
        if let Some(board) = board(page.final_url.as_str()).or_else(|| board(&html)) {
            return jobs(http, board).await;
        }
        stated.extend(structured::json_ld(&html, &page.final_url));
    }
    stated.retain(|r| r.topic == SearchTopic::Job);
    if stated.is_empty() {
        return Ok(guessed(http, domain).await);
    }
    Ok(stated)
}

/// Many companies go by the first part of their domain. A stranger of that name is told apart
/// by never mentioning the domain.
async fn guessed(http: &dyn Fetcher, domain: &str) -> Vec<Record> {
    let name = domain.trim_start_matches("www.").split('.').next();
    let name = name.unwrap_or_default();
    let tries = SYSTEMS
        .iter()
        .map(|system| jobs(http, (system, name.to_owned())));
    let lists = join_all(tries).await.into_iter().flatten();
    let ours = |job: &Record| job.url.contains(domain) || job.text.contains(domain);
    let mut lists = lists.filter(|jobs| jobs.iter().any(ours));
    lists.next().unwrap_or_default()
}

/// Workable is the one system that also searches across all its companies.
async fn anywhere(http: &dyn Fetcher, req: &SearchRequest) -> SondeResult<Vec<Record>> {
    let mut query = vec![("query", req.query.as_str())];
    query.extend(req.location.as_deref().map(|l| ("location", l)));
    let url = web::with_query("https://jobs.workable.com/api/v1/jobs", &query)?;
    let answer = web::api(http, url).await?;
    let list = answer["jobs"].as_array().into_iter().flatten();
    let job = |job: &Value| Record {
        topic: SearchTopic::Job,
        title: web::text(job, "/title").into(),
        url: web::text(job, "/url").into(),
        text: web::markdown(web::text(job, "/description")),
        published_date: Some(web::text(job, "/created").chars().take(10).collect()),
        fields: web::fields([
            ("company", job["company"]["title"].clone()),
            ("location", job["location"]["city"].clone()),
            ("remote", (job["workplace"] == "remote").into()),
        ]),
        ..Record::default()
    };
    Ok(list.map(job).collect())
}

pub(crate) struct Ats;

#[async_trait]
impl Source for Ats {
    fn name(&self) -> &'static str {
        "ats"
    }
    fn topics(&self) -> &'static [SearchTopic] {
        &[SearchTopic::Job]
    }
    /// With a domain, that company's jobs; otherwise jobs anywhere.
    async fn find(&self, req: &SearchRequest, http: &dyn Fetcher) -> SondeResult<Vec<Record>> {
        let mut found = match web::domain(req) {
            Some(domain) => {
                let mut found = of_company(http, domain).await?;
                let words = web::words(if domain == req.query.trim() {
                    ""
                } else {
                    &req.query
                });
                let town = req.location.as_deref().unwrap_or_default().to_lowercase();
                found.retain(|job| {
                    let all = format!("{} {}", job.title, job.text).to_lowercase();
                    words.iter().all(|w| all.contains(w))
                        && job
                            .fields
                            .get("location")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_lowercase()
                            .contains(&town)
                });
                found
            }
            None => anywhere(http, req).await?,
        };
        for job in &mut found {
            job.text = web::excerpt(&job.text, &req.query);
        }
        Ok(found)
    }
    fn reads(&self, url: &Url) -> bool {
        board(url.as_str()).is_some()
    }
    /// One job when the address names it, else the whole list in short.
    async fn read(
        &self,
        url: &Url,
        _: Option<usize>,
        http: &dyn Fetcher,
    ) -> SondeResult<Vec<Record>> {
        let Some((system, name)) = board(url.as_str()) else {
            return Ok(Vec::new());
        };
        let path = url.path().trim_matches('/');
        let whole = ["", "jobs", "embed/job_board", &name].contains(&path);
        let mut all = jobs(http, (system, name)).await?;
        if whole {
            for job in &mut all {
                job.text = web::excerpt(&job.text, "");
            }
            return Ok(all);
        }
        // A job without its text is better read from its page.
        all.retain(|job| {
            let id = job.url.trim_end_matches('/').rsplit(['/', '=']).next();
            !job.text.is_empty() && id.is_some_and(|id| url.path().contains(id))
        });
        Ok(all)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn known(html: &str) -> Option<(&'static str, String)> {
        board(html).map(|(system, name)| (system.api, name))
    }

    #[test]
    fn systems_by_address_and_in_pages() {
        for (html, host, name) in [
            (
                "https://boards.greenhouse.io/acme/jobs/1",
                "boards-api.greenhouse.io",
                "acme",
            ),
            (
                "<script src=\"https://boards.greenhouse.io/embed/job_board/js?for=acme\">",
                "boards-api.greenhouse.io",
                "acme",
            ),
            (
                "<a href='https://jobs.eu.lever.co/acme'>",
                "api.eu.lever.co",
                "acme",
            ),
            (
                "https://acme-gmbh.jobs.personio.de/job/7",
                "jobs.personio.de",
                "acme-gmbh",
            ),
            (
                "https://www.recruitee.com x https://acme.recruitee.com/",
                "recruitee.com",
                "acme",
            ),
        ] {
            let (api, found) = known(html).unwrap();
            assert!(api.contains(host), "{html}");
            assert_eq!(found, name, "{html}");
        }
        assert!(known("https://www.recruitee.com/pricing").is_none());
        assert!(known("https://apply.workable.com/j/81B4").is_none());
    }

    #[test]
    fn jobs_of_every_shape() {
        let system = |host: &str| SYSTEMS.iter().find(|s| s.api.contains(host)).unwrap();
        let green = record(
            system("greenhouse"),
            "acme",
            &Value::Null,
            &json!({"id": 1, "title": "Clerk",
            "absolute_url": "https://acme.example/jobs?gh_jid=1", "location": {"name": "Bonn"},
            "content": "&lt;p&gt;Tax &amp;amp; pay&lt;/p&gt;", "first_published": "2026-09-18T13:27:51-04:00"}),
        );
        assert_eq!(green.text, "Tax & pay");
        assert_eq!(green.published_date.as_deref(), Some("2026-09-18"));
        assert_eq!(green.fields["company"], "acme");

        let lever = record(
            system("api.lever.co"),
            "acme",
            &Value::Null,
            &json!({"text": "Clerk", "hostedUrl": "https://jobs.lever.co/acme/1",
            "createdAt": 1786469891368u64, "description": "<p>Hi</p>", "lists": [{"text": "You", "content": "<li>use DATEV</li>"}]}),
        );
        assert!(lever.text.contains("### You") && lever.text.contains("use DATEV"));
        assert_eq!(lever.published_date.as_deref(), Some("2026-08-11"));

        let list = personio(
            "<position><id>7</id><office>Bonn</office><additionalOffices><office>Ulm</office></additionalOffices><name>Tax &amp; Pay</name><createdAt>2026-01-02T00:00:00</createdAt>
             <jobDescriptions><name>x</name></jobDescriptions><jobDescriptionCombined><![CDATA[<p>Hi</p>]]></jobDescriptionCombined></position>",
        );
        let personio = record(system("personio"), "acme", &list, &list[0]);
        assert_eq!(personio.fields["location"], "Bonn, Ulm");
        assert_eq!(
            (personio.title.as_str(), personio.text.as_str()),
            ("Tax & Pay", "Hi")
        );
        assert_eq!(personio.url, "https://acme.jobs.personio.de/job/7");
    }

    #[test]
    fn career_links_only() {
        let base = Url::parse("https://acme.example/").unwrap();
        let links = career_links(
            "<a href=/karriere#top><a href=\"/blog\"><link href='/jobs.css'>",
            &base,
        );
        assert_eq!(
            links.iter().map(Url::as_str).collect::<Vec<_>>(),
            ["https://acme.example/karriere"]
        );
    }
}
