//! Request header rules.

use sonde_proto::{HeaderList, SondeError, SondeResult};
use wreq::header::{HeaderMap, HeaderName, HeaderValue};

/// The HTTP client owns these. A caller-supplied `content-length` could desynchronise
/// a pooled connection that other requests reuse.
const CLIENT_OWNED: [&str; 10] = [
    "connection",
    "content-length",
    "expect",
    "host",
    "keep-alive",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "transfer-encoding",
    "upgrade",
];

const CREDENTIAL_HINTS: [&str; 6] = ["auth", "cookie", "token", "key", "secret", "password"];

/// Convert caller headers, dropping the ones the HTTP client owns.
pub(crate) fn request_headers(headers: &HeaderList) -> SondeResult<HeaderMap> {
    let mut map = HeaderMap::with_capacity(headers.0.len());
    for (name, value) in headers.iter() {
        // Neither message repeats the value: it may be a credential.
        let name = HeaderName::from_bytes(name.trim().as_bytes())
            .map_err(|_| SondeError::invalid("request header name is not a valid HTTP token"))?;
        if CLIENT_OWNED.contains(&name.as_str()) {
            continue;
        }
        let mut value = HeaderValue::from_str(value).map_err(|_| {
            SondeError::invalid(format!("value of request header `{name}` is not valid"))
                .with_fix("Remove line breaks and control characters.")
        })?;
        value.set_sensitive(is_credential(&name));
        map.append(name, value);
    }
    Ok(map)
}

pub(crate) fn response_headers(headers: &HeaderMap) -> HeaderList {
    headers
        .iter()
        .map(|(name, value)| (name.as_str(), String::from_utf8_lossy(value.as_bytes())))
        .collect()
}

/// Remove everything that must not follow a redirect to another origin.
pub(crate) fn strip_credentials(headers: &mut HeaderMap) {
    let doomed: Vec<_> = headers
        .keys()
        .filter(|n| is_credential(n))
        .cloned()
        .collect();
    for name in doomed {
        headers.remove(name);
    }
}

/// Remove headers describing a body that is no longer sent.
pub(crate) fn strip_body_headers(headers: &mut HeaderMap) {
    let doomed: Vec<_> = headers
        .keys()
        .filter(|n| n.as_str().starts_with("content-"))
        .cloned()
        .collect();
    for name in doomed {
        headers.remove(name);
    }
}

fn is_credential(name: &HeaderName) -> bool {
    CREDENTIAL_HINTS.iter().any(|h| name.as_str().contains(h))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_owned_headers_are_dropped_and_repeats_kept() {
        let list = HeaderList::from_iter([
            ("Host", "evil.test"),
            ("Content-Length", "0"),
            ("X-Tag", "a"),
            ("x-tag", "b"),
        ]);
        let map = request_headers(&list).unwrap();
        assert_eq!(map.len(), 2);
        assert_eq!(map.get_all("x-tag").iter().count(), 2);
    }

    #[test]
    fn invalid_values_are_refused_without_echo() {
        let list = HeaderList::from_iter([("Authorization", "hunter2\r\nX: y")]);
        let error = request_headers(&list).unwrap_err();
        assert!(!format!("{error:?}").contains("hunter2"));
    }

    #[test]
    fn credentials_are_stripped_by_name() {
        let list = HeaderList::from_iter([
            ("Authorization", "a"),
            ("Cookie", "b"),
            ("X-Subscription-Token", "c"),
            ("X-Api-Key", "d"),
            ("Accept", "e"),
        ]);
        let mut map = request_headers(&list).unwrap();
        strip_credentials(&mut map);
        assert_eq!(
            map.keys().map(|k| k.as_str()).collect::<Vec<_>>(),
            ["accept"]
        );
    }
}
