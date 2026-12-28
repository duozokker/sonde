//! `Retry-After` (RFC 9110 section 10.2.3).

use chrono::{DateTime, NaiveDateTime, Utc};
use sonde_proto::HeaderList;
use std::time::Duration;

/// Longer waits are clamped, so a hostile header cannot park a crawl forever.
pub const MAX_RETRY_AFTER: Duration = Duration::from_secs(24 * 60 * 60);

/// Wait requested by the response's `Retry-After` header, if it has a valid one.
pub fn retry_after(headers: &HeaderList) -> Option<Duration> {
    parse_retry_after(headers.get("retry-after")?, Utc::now())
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
