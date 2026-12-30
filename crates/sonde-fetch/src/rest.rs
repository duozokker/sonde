//! Sites that answered `429` are left alone for a while, whatever address would ask them.

use sonde_proto::{ErrorCode, HeaderList, SondeError, SondeResult, Url, pause_after_429};
use std::{
    collections::HashMap,
    sync::{Mutex, PoisonError},
    time::Instant,
};

/// Pauses remembered at once. While that many last, a new one could not be kept, so nobody
/// new is asked.
const MOST: usize = 65_536;

/// Who is left alone, and until when. A pause ends by itself: an answer that arrives meanwhile
/// was asked for before.
#[derive(Default)]
pub(crate) struct Resting(Mutex<HashMap<String, Instant>>);

impl Resting {
    pub(crate) fn check(&self, url: &Url) -> SondeResult<()> {
        let now = Instant::now();
        let mut all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if all.len() >= MOST {
            all.retain(|_, until| *until > now);
        }
        let left = |until: &Instant| until.saturating_duration_since(now);
        match all.get(&key(url)).map(left) {
            Some(left) if !left.is_zero() => Err(SondeError::slow_down(left)),
            None if all.len() >= MOST => Err(SondeError::new(
                ErrorCode::CapacityExhausted,
                "too many sites asked to slow down, so no other one is asked",
            )
            .with_fix("Retry later.")),
            _ => Ok(()),
        }
    }

    /// After a `429`. Never shortens a pause.
    pub(crate) fn add(&self, url: &Url, headers: &HeaderList) {
        let until = Instant::now() + pause_after_429(headers);
        let mut all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let known = all.entry(key(url)).or_insert(until);
        *known = until.max(*known);
    }
}

/// X counts every query on its own, `YouTube` the captions, all others the requests to a host.
fn key(url: &Url) -> String {
    let host = url.host_str().unwrap_or_default().trim_end_matches('.');
    let alone = match (host, url.path()) {
        ("api.x.com", path) | ("www.youtube.com", path @ "/api/timedtext") => path,
        _ => "",
    };
    format!("{host}{alone}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn url(url: &str) -> Url {
        Url::parse(url).unwrap()
    }
    fn after(secs: &str) -> HeaderList {
        HeaderList::from_iter([("Retry-After", secs)])
    }

    #[test]
    fn nobody_else_rests() {
        let resting = Resting::default();
        let rests = |at: &str| resting.check(&url(at)).is_err();
        // Only X counts by query and YouTube its captions, whatever others put into their headers.
        let limited = HeaderList::from_iter([("x-rate-limit-reset", "99999999999")]);
        for at in [
            "https://a.test/x",
            "https://api.x.com/one?a=1",
            "https://www.youtube.com/api/timedtext?v=1",
        ] {
            resting.add(&url(at), &limited);
        }
        for same in [
            "https://a.test/y",
            "https://a.test./x",
            "https://api.x.com/one?a=2",
            "https://www.youtube.com/api/timedtext?v=2",
        ] {
            assert!(rests(same), "{same}");
        }
        for other in [
            "https://www.a.test/x",
            "https://test/x",
            "https://api.x.com/two",
            "https://publish.x.com/one",
            "https://www.youtube.com/youtubei/v1/next",
        ] {
            assert!(!rests(other), "{other}");
        }
    }

    #[test]
    fn a_pause_is_never_shortened() {
        let (resting, site) = (Resting::default(), url("https://a.test/"));
        resting.add(&site, &after("0"));
        assert!(resting.check(&site).is_ok());
        for secs in ["90", "7", "0"] {
            resting.add(&site, &after(secs));
            let left = resting.check(&site).unwrap_err().retry_after_ms.unwrap();
            assert!((80_000..=90_000).contains(&left), "{secs}: {left}");
        }
    }

    #[test]
    fn no_pause_is_lost_when_there_are_too_many() {
        let resting = Resting::default();
        let site = |n: usize| url(&format!("https://{n}.test/"));
        let code = |n| resting.check(&site(n)).map_err(|e| e.code);
        for n in 0..MOST {
            assert_eq!(code(n), Ok(()));
            resting.add(&site(n), &after("90"));
        }
        assert_eq!(code(0), Err(ErrorCode::RateLimited));
        assert_eq!(code(MOST), Err(ErrorCode::CapacityExhausted));
        // Room again once a pause is over.
        let past = Instant::now() - Duration::from_millis(1);
        resting.0.lock().unwrap().insert("1.test".into(), past);
        assert_eq!(code(MOST), Ok(()));
    }
}
