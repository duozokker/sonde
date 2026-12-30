//! `Retry-After` (RFC 9110 section 10.2.3), and how long to leave a site alone after a `429`.

use crate::{ErrorCode, HeaderList, SondeError};
use chrono::{DateTime, NaiveDateTime, Utc};
use std::time::Duration;

/// Longer waits are clamped, so a hostile header cannot park a crawl forever.
pub const MAX_RETRY_AFTER: Duration = Duration::from_secs(24 * 60 * 60);

/// How long after a `429`, if the site does not say, and at most.
const REST: Duration = Duration::from_secs(60);
const LONGEST: Duration = Duration::from_secs(60 * 60);

/// Wait requested by the response, the longest if it has several valid `Retry-After`.
pub fn retry_after(headers: &HeaderList) -> Option<Duration> {
    let now = Utc::now();
    let all = headers.get_all("retry-after");
    all.filter_map(|value| parse_retry_after(value, now)).max()
}

/// How long to leave a site alone that answered `429`. X says when its limit ends instead; a
/// time that is over says nothing there.
pub fn pause_after_429(headers: &HeaderList) -> Duration {
    let reset = || {
        let at: i64 = headers.get("x-rate-limit-reset")?.trim().parse().ok()?;
        let left = u64::try_from(at.saturating_sub(Utc::now().timestamp())).ok()?;
        (left > 0).then_some(Duration::from_secs(left))
    };
    let said = retry_after(headers).or_else(reset);
    said.unwrap_or(REST).min(LONGEST)
}

impl SondeError {
    /// For a site that wants to be left alone that long.
    pub fn slow_down(left: Duration) -> Self {
        Self::new(ErrorCode::RateLimited, "the site asked to slow down")
            .with_fix("Wait before retrying, or use another source.")
            .with_retry_after_ms(left.as_micros().div_ceil(1000) as u64)
    }
}

/// Parse delay seconds or any of the three HTTP date formats. Dates in the past
/// give zero and everything is clamped to [`MAX_RETRY_AFTER`].
pub fn parse_retry_after(value: &str, now: DateTime<Utc>) -> Option<Duration> {
    let value = value.trim();
    if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        // Only overflow can fail here.
        let secs = value.parse().unwrap_or(u64::MAX);
        return Some(Duration::from_secs(secs).min(MAX_RETRY_AFTER));
    }
    let at = parse_http_date(value)?;
    Some((at - now).to_std().unwrap_or_default().min(MAX_RETRY_AFTER))
}

fn parse_http_date(value: &str) -> Option<DateTime<Utc>> {
    if let Ok(date) = DateTime::parse_from_rfc2822(value) {
        return Some(date.to_utc());
    }
    // Obsolete RFC 850 and asctime forms, which recipients must still accept.
    ["%A, %d-%b-%y %H:%M:%S GMT", "%a %b %e %H:%M:%S %Y"]
        .iter()
        .find_map(|format| NaiveDateTime::parse_from_str(value, format).ok())
        .map(|date| date.and_utc())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use proptest::prelude::*;

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(1994, 11, 6, 8, 49, 0).unwrap()
    }

    #[test]
    fn accepts_seconds_and_all_http_date_formats() {
        assert_eq!(
            parse_retry_after(" 120 ", now()),
            Some(Duration::from_secs(120))
        );
        for date in [
            "Sun, 06 Nov 1994 08:49:37 GMT",
            "Sunday, 06-Nov-94 08:49:37 GMT",
            "Sun Nov  6 08:49:37 1994",
        ] {
            assert_eq!(
                parse_retry_after(date, now()),
                Some(Duration::from_secs(37)),
                "{date}"
            );
        }
    }

    #[test]
    fn past_dates_are_zero_and_garbage_is_none() {
        assert_eq!(
            parse_retry_after("Sun, 06 Nov 1994 08:00:00 GMT", now()),
            Some(Duration::ZERO)
        );
        for bad in ["", " ", "-5", "1.5", "soon", "12 minutes", "+3"] {
            assert_eq!(parse_retry_after(bad, now()), None, "{bad:?}");
        }
    }

    #[test]
    fn reads_the_header_case_insensitively() {
        let headers = HeaderList::from_iter([("RETRY-AFTER", "7")]);
        assert_eq!(retry_after(&headers), Some(Duration::from_secs(7)));
        assert_eq!(retry_after(&HeaderList::default()), None);
        let several = ["soon", "7", "9", "0"].map(|v| ("Retry-After", v));
        let several = HeaderList::from_iter(several);
        assert_eq!(retry_after(&several), Some(Duration::from_secs(9)));
    }

    #[test]
    fn a_429_says_how_long_to_rest() {
        let secs = |all: &[(&str, &str)]| pause_after_429(&all.iter().copied().collect()).as_secs();
        let now = Utc::now();
        let date = |secs: i64| (now + chrono::Duration::seconds(secs)).to_rfc2822();
        let at = |secs: i64| (now.timestamp() + secs).to_string();
        assert_eq!(secs(&[]), 60);
        for (said, want) in [("7", 7), ("0", 0), (&date(-90), 0), ("86400", 3600)] {
            assert_eq!(secs(&[("Retry-After", said)]), want, "{said}");
        }
        assert!((85..=90).contains(&secs(&[("Retry-After", &date(90))])));
        assert!((890..=900).contains(&secs(&[("x-rate-limit-reset", &at(900))])));
        assert_eq!(secs(&[("x-rate-limit-reset", &at(-90))]), 60);
        for bad in ["-5", "soon", "", "-9223372036854775808"] {
            for name in ["Retry-After", "x-rate-limit-reset"] {
                assert_eq!(secs(&[(name, bad)]), 60, "{name}: {bad:?}");
            }
        }
        let both = [("x-rate-limit-reset", &*at(900)), ("Retry-After", "7")];
        assert_eq!(secs(&both), 7);
    }

    proptest! {
        #[test]
        fn any_digits_parse_and_clamp(digits in "[0-9]{1,40}") {
            let got = parse_retry_after(&digits, now()).unwrap();
            let want = digits.parse().map_or(MAX_RETRY_AFTER, Duration::from_secs);
            prop_assert_eq!(got, want.min(MAX_RETRY_AFTER));
        }

        #[test]
        fn dates_round_trip(offset in -200_000_i64..200_000) {
            let at = now() + chrono::Duration::seconds(offset);
            let header = at.format("%a, %d %b %Y %H:%M:%S GMT").to_string();
            let want = Duration::from_secs(offset.max(0) as u64).min(MAX_RETRY_AFTER);
            prop_assert_eq!(parse_retry_after(&header, now()), Some(want));
        }

        #[test]
        fn arbitrary_text_never_panics_or_exceeds_the_cap(value in ".*") {
            if let Some(wait) = parse_retry_after(&value, now()) {
                prop_assert!(wait <= MAX_RETRY_AFTER);
            }
        }
    }
}
