//! Germany's federal job board: about a million open jobs, full-text search, no account.

use crate::web;
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::future::join_all;
use serde_json::Value;
use sonde_proto::{
    FetchRequest, Fetcher, Record, SearchRequest, SearchTopic, SondeResult, Source, Url,
    async_trait,
};

const API: &str = "https://rest.arbeitsagentur.de/jobboerse/jobsuche-service/pc";
const PAGE: &str = "https://www.arbeitsagentur.de/jobsuche/jobdetail/";

pub(crate) struct Arbeitsagentur;

async fn ask(http: &dyn Fetcher, url: Url) -> SondeResult<Value> {
    let mut req = FetchRequest::new(url);
    // The same public client id for everyone.
    req.headers.push("X-API-Key", "jobboerse-jobsuche");
    web::json(http, req).await
}

async fn details(http: &dyn Fetcher, id: &str) -> SondeResult<Record> {
    let id = STANDARD.encode(id).replace('/', "%2F");
    let url = web::url(&format!("{API}/v4/jobdetails/{id}"))?;
    Ok(record(&ask(http, url).await?))
}

fn record(job: &Value) -> Record {
    let id = web::text(job, "/referenznummer");
    let place = "/stellenlokationen/0/adresse";
    let location = [
        web::text(job, &format!("{place}/plz")),
        web::text(job, &format!("{place}/ort")),
    ];
    let pay = |key| job.get(key).and_then(Value::as_f64).filter(|n| *n > 0.0);
    let salary = match (pay("gehaltsspanneVon"), pay("gehaltsspanneBis")) {
        (Some(low), Some(high)) => format!("{low}–{high} EUR"),
        (Some(pay), None) | (None, Some(pay)) => format!("{pay} EUR"),
        _ => String::new(),
    };
    Record {
        topic: SearchTopic::Job,
        title: web::text(job, "/stellenangebotsTitel").into(),
        url: format!("{PAGE}{id}"),
        text: web::text(job, "/stellenangebotsBeschreibung").into(),
        published_date: job["datumErsteVeroeffentlichung"].as_str().map(Into::into),
        fields: web::fields([
            ("company", job["firma"].clone()),
            ("location", location.join(" ").trim().into()),
            ("remote", job["homeofficemoeglich"].clone()),
            ("salary", salary.into()),
            ("apply_url", job["externeURL"].clone()),
        ]),
        ..Record::default()
    }
}

#[async_trait]
impl Source for Arbeitsagentur {
    fn name(&self) -> &'static str {
        "arbeitsagentur"
    }
    fn topics(&self) -> &'static [SearchTopic] {
        &[SearchTopic::Job]
    }
    async fn find(&self, req: &SearchRequest, http: &dyn Fetcher) -> SondeResult<Vec<Record>> {
        if web::domain(req).is_some() {
            return Ok(Vec::new());
        }
        let size = req.max_results.min(100).to_string();
        let mut query = vec![("was", req.query.as_str()), ("size", &size), ("page", "1")];
        let town = req.location.as_deref().unwrap_or_default();
        let town = town.split(',').next().unwrap_or_default().trim();
        let everywhere = ["", "germany", "deutschland", "de"].contains(&&*town.to_lowercase());
        if !everywhere {
            query.extend([("wo", town), ("umkreis", "25")]);
        }
        let since = req.time_range.map(|r| web::days(r).min(100).to_string());
        if let Some(days) = &since {
            query.push(("veroeffentlichtseit", days));
        }
        let found = ask(http, web::with_query(&format!("{API}/v6/jobs"), &query)?).await?;
        // It turns Paris into Parin rather than saying that it has no such town.
        let understood = web::text(&found, "/woOutput/bereinigterOrt").to_lowercase();
        if !everywhere && !understood.contains(&town.to_lowercase()) {
            return Ok(Vec::new());
        }
        let jobs = found["ergebnisliste"].as_array().into_iter().flatten();
        let full = jobs.map(|job| async {
            let mut listed = record(job);
            if let Ok(job) = details(http, web::text(job, "/referenznummer")).await {
                listed.text = web::excerpt(&job.text, &req.query);
            }
            listed
        });
        Ok(join_all(full).await)
    }
    fn reads(&self, url: &Url) -> bool {
        url.as_str().starts_with(PAGE)
    }
    async fn read(
        &self,
        url: &Url,
        _: Option<usize>,
        http: &dyn Fetcher,
    ) -> SondeResult<Vec<Record>> {
        let id = url.path_segments().and_then(|mut s| s.next_back());
        Ok(vec![details(http, id.unwrap_or_default()).await?])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_job_from_the_list() {
        let job = record(
            &web::parse(include_bytes!("../fixtures/arbeitsagentur.json")).unwrap()["ergebnisliste"]
                [0],
        );
        assert_eq!(job.url, format!("{PAGE}10000-1234567890-S"));
        assert_eq!(job.fields["company"], "Muster Steuerberatung GmbH");
        assert_eq!(job.fields["location"], "79098 Freiburg im Breisgau");
        assert_eq!(job.fields["salary"], "40000–55000 EUR");
        assert_eq!(job.published_date.as_deref(), Some("2026-12-08"));
    }
}
