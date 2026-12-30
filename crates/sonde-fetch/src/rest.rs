//! Sites that answered `429` are left alone for a while, whatever address would ask them.

use chrono::Utc;
use sonde_proto::{ErrorCode, HeaderList, SondeError, SondeResult, Url};
use std::{
    collections::HashMap,
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};

/// How long, if the site does not say, and at most.
const REST: Duration = Duration::from_secs(60);
const LONGEST: Duration = Duration::from_secs(3600);
/// Pauses remembered at once. Past that, those that are over go; if none is, a new one is not
/// kept, and the site is asked again. Even then its `429` is no reason to use a proxy.
const MOST: usize = 4096;

/// Hosts by their exact name, or single queries of one, and until when. A pause ends by itself.
/// An answer that arrives meanwhile was asked for before, so it does not end it.
#[derive(Default)]
pub(crate) struct Resting(Mutex<HashMap<String, Instant>>);

impl Resting {
    /// The error for a site that is left alone for now.
    pub(crate) fn check(&self, url: &Url) -> SondeResult<()> {
        let all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let until = [host(url), query(url)].map(|key| all.get(&key).copied());
        let left = until.into_iter().flatten().max();
        match left.and_then(|until| until.checked_duration_since(Instant::now())) {
            Some(left) => Err(SondeError::new(
                ErrorCode::RateLimited,
                "the site asked to slow down",
            )
            .with_fix("Wait before retrying, or use another source.")
            .with_retry_after_ms((left.as_millis() as u64).max(1))),
            None => Ok(()),
        }
    }

    /// After a `429`. `Retry-After` counts first. X limits every query on its own, and names
    /// the time at which that ends in a header.
    pub(crate) fn add(&self, url: &Url, headers: &HeaderList) {
        let reset = headers.get("x-rate-limit-reset").map(|at| {
            let left = at.trim().parse().unwrap_or(0) - Utc::now().timestamp();
            Duration::from_secs(left.try_into().unwrap_or(0))
        });
        let key = if reset.is_some() { query } else { host }(url);
        // A time that is over says nothing.
        let said = [crate::retry_after(headers), reset];
        let said = said.into_iter().flatten().find(|left| !left.is_zero());
        let (now, pause) = (Instant::now(), said.unwrap_or(REST).min(LONGEST));
        let mut all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if all.len() >= MOST {
            all.retain(|_, until| *until > now);
        }
        if all.len() < MOST || all.contains_key(&key) {
            all.insert(key, now + pause);
        }
    }
}

fn host(url: &Url) -> String {
    url.host_str().unwrap_or_default().to_owned()
}

fn query(url: &Url) -> String {
    host(url) + url.path()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeDelta;

    fn url(url: &str) -> Url {
        Url::parse(url).unwrap()
    }
    fn headers(all: &[(&str, &str)]) -> HeaderList {
        let own = |(k, v): &(&str, &str)| ((*k).to_owned(), (*v).to_owned());
        all.iter().map(own).collect()
    }
    /// Seconds that a site rests after a 429 with these headers.
    fn pause(all: &[(&str, &str)]) -> u64 {
        let resting = Resting::default();
        resting.add(&url("https://a.test/x"), &headers(all));
        let error = resting.check(&url("https://a.test/x")).unwrap_err();
        assert_eq!(error.code, ErrorCode::RateLimited);
        error.retry_after_ms.unwrap().div_ceil(1000)
    }

    #[test]
    fn the_site_says_how_long() {
        let now = Utc::now();
        let date = |secs: i64| (now + TimeDelta::seconds(secs)).to_rfc2822();
        let at = |secs: i64| (now.timestamp() + secs).to_string();
        assert_eq!(pause(&[]), 60);
        assert_eq!(pause(&[("Retry-After", "7")]), 7);
        assert!((85..=90).contains(&pause(&[("Retry-After", &date(90))])));
        assert_eq!(pause(&[("Retry-After", "86400")]), 3600);
        assert_eq!(pause(&[("Retry-After", &date(86_400))]), 3600);
        for bad in ["-5", "soon", "", "1.5", "0", &date(-90)] {
            assert_eq!(pause(&[("Retry-After", bad)]), 60, "{bad:?}");
        }
        assert!((890..=900).contains(&pause(&[("x-rate-limit-reset", &at(900))])));
        for bad in ["-5", "soon", "", &at(-90)] {
            assert_eq!(pause(&[("x-rate-limit-reset", bad)]), 60, "{bad:?}");
        }
        let both = [("x-rate-limit-reset", &*at(900)), ("Retry-After", "7")];
        assert_eq!(pause(&both), 7);
    }

    #[test]
    fn nobody_else_rests() {
        let resting = Resting::default();
        resting.add(&url("https://a.test/x"), &headers(&[]));
        assert!(resting.check(&url("https://a.test/y")).is_err());
        for other in ["https://www.a.test/x", "https://test/x", "https://b.test/x"] {
            assert!(resting.check(&url(other)).is_ok(), "{other}");
        }
        let reset = (Utc::now().timestamp() + 900).to_string();
        let limited = headers(&[("x-rate-limit-reset", &reset)]);
        resting.add(&url("https://api.test/one?a=1"), &limited);
        assert!(resting.check(&url("https://api.test/one?a=2")).is_err());
        assert!(resting.check(&url("https://api.test/two")).is_ok());
    }

    #[test]
    fn only_so_many_are_remembered() {
        let resting = Resting::default();
        let site = |n: usize| url(&format!("https://{n}.test/"));
        for n in 0..=MOST {
            resting.add(&site(n), &headers(&[]));
        }
        assert_eq!(resting.0.lock().unwrap().len(), MOST);
        assert!(resting.check(&site(0)).is_err());
        assert!(resting.check(&site(MOST)).is_ok(), "one too many");
        resting.add(&site(0), &headers(&[("Retry-After", "7")]));
        let left = resting.check(&site(0)).unwrap_err().retry_after_ms;
        assert!(left.unwrap() <= 7_000, "a known one is still changed");
        // Room again once a pause is over.
        let past = Instant::now();
        resting.0.lock().unwrap().insert("1.test".into(), past);
        resting.add(&site(MOST), &headers(&[]));
        assert!(resting.check(&site(MOST)).is_err());
    }
}
