//! The German commercial register. The portal has no API; the form flow and the shape of a
//! result row follow handelsregister-cli (MIT, Copyright 2026 Despot Bitschnau).

use super::{Ask, ask, body, company, decoded, form, names, re, trade, visible};
use crate::{place, web};
use regex::Regex;
use sonde_proto::{
    ErrorCode, FetchRequest, Fetcher, Record, SearchRequest, SearchTopic, SondeError, SondeResult,
    Source, async_trait,
};
use std::{
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

const SEARCH: &str = "https://www.handelsregister.de/rp_web/erweitertesuche/welcome.xhtml";
const HOUR: Duration = Duration::from_secs(3600);
/// Its terms of use allow no more.
const PER_HOUR: usize = 60;
const PER_PAGE: usize = 100;

#[derive(Default)]
pub(super) struct Handelsregister {
    asked: Mutex<Vec<Instant>>,
}

impl Handelsregister {
    fn admit(&self, now: Instant) -> SondeResult<()> {
        let mut asked = self.asked.lock().unwrap_or_else(|e| e.into_inner());
        asked.retain(|t| now.duration_since(*t) < HOUR);
        if let Some(first) = asked.first().filter(|_| asked.len() >= PER_HOUR) {
            let wait = HOUR.saturating_sub(now.duration_since(*first));
            return Err(SondeError::new(
                ErrorCode::RateLimited,
                "handelsregister.de allows 60 searches an hour",
            )
            .with_retry_after_ms(wait.as_millis() as u64));
        }
        asked.push(now);
        Ok(())
    }
}

fn parse(html: &str) -> Vec<Record> {
    static NUMBER: LazyLock<Regex> =
        LazyLock::new(|| re(r"(.*?)\s*((?:HRA|HRB|GnR|GsR|VR|PR) \d+(?: [A-Z]{1,3})?)$"));
    let row = |row: &str| {
        let text = visible(row);
        let mut lines = text.lines();
        let (state, entry) = lines.next()?.split_once("Amtsgericht")?;
        let entry = format!("Amtsgericht{entry}");
        let number = NUMBER.captures(&entry)?;
        let (name, seat, status) = (lines.next()?, lines.next()?, lines.next()?);
        // Results have no address of their own.
        Some(company(
            name,
            &format!("{SEARCH}#{}", entry.replace(' ', "-")),
            [
                ("legal_form", super::legal_form(name).into()),
                ("city", seat.into()),
                ("country", "DE".into()),
                ("register", format!("{} {}", &number[1], &number[2]).into()),
                (
                    "status",
                    if status == "aktuell" {
                        "active"
                    } else {
                        status
                    }
                    .into(),
                ),
                ("region", state.trim().into()),
            ],
        ))
    };
    html.split("<tr data-ri=")
        .skip(1)
        .filter_map(|r| row(r.split_once('>')?.1))
        .collect()
}

#[async_trait]
impl Source for Handelsregister {
    fn name(&self) -> &'static str {
        "handelsregister"
    }
    fn topics(&self) -> &'static [SearchTopic] {
        &[SearchTopic::Company]
    }
    async fn find(&self, req: &SearchRequest, http: &dyn Fetcher) -> SondeResult<Vec<Record>> {
        static STATE: LazyLock<Regex> =
            LazyLock::new(|| re(r#"name="javax\.faces\.ViewState"[^>]*?value="([^"]+)""#));
        let Ask::Named { what, place: town } = ask(req) else {
            return Ok(Vec::new());
        };
        // It knows names, not trades.
        if trade::trade(&what).is_some() {
            return Ok(Vec::new());
        }
        let mut seat = String::new();
        if let Some(town) = town {
            match place::locate(http, &town)
                .await?
                .filter(|p| p.country == "de")
            {
                Some(place) if place.is_country => {}
                Some(place) => seat.clone_from(&place.name),
                None => return Ok(Vec::new()),
            }
        }
        self.admit(Instant::now())?;
        let url = web::url(SEARCH)?;
        let mut start = FetchRequest::new(url.clone());
        // Its results are in the language of the visitor.
        start.headers.push("accept-language", "de");
        let mut search = start.clone();
        let start = web::good(http.fetch(start).await?)?;
        let cookies: Vec<_> = start
            .headers
            .get_all("set-cookie")
            .filter_map(|c| c.split(';').next())
            .collect();
        let cookies = cookies.join("; ");
        let page = String::from_utf8_lossy(&start.body).into_owned();
        let state = page
            .split_once(r#"id="form""#)
            .and_then(|(_, form)| STATE.captures(form));
        let state = decoded(
            &state.ok_or_else(|| SondeError::internal("the register changed its form"))?[1],
        );
        search.headers.push("cookie", cookies);
        let fields = [
            ("form", "form"),
            ("suchTyp", "e"),
            ("form:schlagwoerter", &*what),
            ("form:schlagwortOptionen", "1"),
            ("form:ort", &*seat),
            ("form:ergebnisseProSeite_input", &*PER_PAGE.to_string()),
            ("form:btnSuche", ""),
            ("javax.faces.ViewState", &*state),
        ];
        let mut found = parse(&body(http, form(search, fields)).await?);
        if found.len() >= PER_PAGE {
            super::mark_cut(&mut found);
        }
        found.sort_by_key(|r| (!names(&what, &r.title), r.title.len()));
        Ok(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_rows() {
        let got = parse(
            r#"<table><tr data-ri="0" class="x"><td><table><tr><td>Bayern  <span> Amtsgericht N&uuml;rnberg HRB 35000 B </span></td></tr>
<tr><td><span>Muster Beteiligungen GmbH</span></td><td><span>N&uuml;rnberg</span></td><td>aktuell</td><td><a>AD</a></td></tr></table></td></tr></table>"#,
        );
        assert_eq!(got[0].title, "Muster Beteiligungen GmbH");
        assert_eq!(
            got[0].fields["register"],
            "Amtsgericht Nürnberg HRB 35000 B"
        );
        assert_eq!(got[0].fields["status"], "active");
    }

    #[test]
    fn asks_no_more_than_the_terms_allow() {
        let register = Handelsregister::default();
        let now = Instant::now();
        assert!((0..PER_HOUR).all(|_| register.admit(now).is_ok()));
        assert_eq!(
            register.admit(now).unwrap_err().code,
            ErrorCode::RateLimited
        );
        assert!(register.admit(now + HOUR).is_ok());
    }
}
