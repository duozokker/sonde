//! Bearer / API-key auth, and the guard for token-less loopback servers.

use crate::{ApiError, ApiState};
use axum::{
    extract::{Request, State},
    http::{HeaderMap, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use sonde_proto::{ErrorCode, SondeConfig, SondeError};
use std::{net::IpAddr, sync::atomic::Ordering};
use subtle::ConstantTimeEq;
use url::Url;

/// `x-bb-api-key` is what the Browserbase SDKs send.
pub(crate) const KEY_HEADERS: [&str; 2] = ["x-api-key", "x-bb-api-key"];

/// Time depends on the length of `expected` only.
pub(crate) fn constant_time_eq(presented: &[u8], expected: &[u8]) -> bool {
    let mut equal = (presented.len() as u64).ct_eq(&(expected.len() as u64));
    for (i, byte) in expected.iter().enumerate() {
        equal &= presented.get(i).copied().unwrap_or(0).ct_eq(byte);
    }
    equal.into()
}

pub(crate) fn bearer(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then(|| token.trim())
        .filter(|t| !t.is_empty())
}

/// The configured token, if auth is on.
pub(crate) fn api_token(config: &SondeConfig) -> Option<&str> {
    config
        .api_token
        .as_ref()
        .filter(|t| !t.is_empty())
        .map(|t| t.expose())
}

/// True when no token is configured or the request carries it.
pub(crate) fn is_operator(config: &SondeConfig, headers: &HeaderMap) -> bool {
    let Some(expected) = api_token(config) else {
        return true;
    };
    bearer(headers)
        .into_iter()
        .chain(
            KEY_HEADERS
                .iter()
                .filter_map(|name| headers.get(*name)?.to_str().ok()),
        )
        .any(|presented| constant_time_eq(presented.as_bytes(), expected.as_bytes()))
}

pub(crate) fn unauthorized() -> SondeError {
    SondeError::new(ErrorCode::Unauthorized, "missing or wrong API token")
        .with_fix("Send `Authorization: Bearer <token>` or `x-api-key: <token>`.")
}

pub(crate) async fn require_token(
    State(state): State<ApiState>,
    req: Request,
    next: Next,
) -> Response {
    if is_operator(state.config(), req.headers()) {
        return next.run(req).await;
    }
    state
        .metrics()
        .auth_failures
        .fetch_add(1, Ordering::Relaxed);
    ApiError::from(unauthorized())
        .for_path(req.uri().path())
        .into_response()
}

/// Without a token the only thing between a web page and this server is the
/// browser's same-origin policy. Refuse foreign `Origin`s (cross-site POSTs and
/// WebSockets) and foreign `Host`s (DNS rebinding).
///
/// That policy does not cover WebSockets at all, so those of a foreign page are refused
/// with a token too. Clients other than browsers send no `Origin`.
pub(crate) async fn guard_local(
    State(state): State<ApiState>,
    req: Request,
    next: Next,
) -> Response {
    let config = state.config();
    let headers = req.headers();
    let foreign = if api_token(config).is_none() {
        !is_local_request(config, headers)
    } else {
        headers.contains_key(header::UPGRADE) && !is_own_origin(config, headers)
    };
    if foreign {
        return ApiError::from(
            SondeError::new(ErrorCode::Forbidden, "cross-origin request refused")
                .with_fix("Call the server through its own origin, see `public_url`."),
        )
        .into_response();
    }
    next.run(req).await
}

fn is_local_request(config: &SondeConfig, headers: &HeaderMap) -> bool {
    let trusted = match headers.get(header::HOST).map(|h| h.to_str()) {
        None => true,
        Some(host) => host.is_ok_and(|h| is_trusted_host(config, h)),
    };
    trusted && is_own_origin(config, headers)
}

/// No `Origin`, that of `public_url`, or that of the host the request was sent to.
fn is_own_origin(config: &SondeConfig, headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN) else {
        return true;
    };
    let Some(origin) = origin.to_str().ok().and_then(|o| Url::parse(o).ok()) else {
        return false;
    };
    if config
        .public_url
        .as_ref()
        .is_some_and(|u| u.origin() == origin.origin())
    {
        return true;
    }
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok());
    host.and_then(|h| Url::parse(&format!("{}://{h}", origin.scheme())).ok())
        .is_some_and(|h| h.origin() == origin.origin())
}

fn is_trusted_host(config: &SondeConfig, host: &str) -> bool {
    let Ok(url) = Url::parse(&format!("http://{host}")) else {
        return false;
    };
    let ip_ok = |ip: IpAddr| ip.is_loopback() || ip == config.bind_addr.ip();
    let public = config.public_url.as_ref().and_then(Url::host_str);
    match url.host() {
        Some(url::Host::Ipv4(ip)) => ip_ok(ip.into()) || url.host_str() == public,
        Some(url::Host::Ipv6(ip)) => ip_ok(ip.into()) || url.host_str() == public,
        Some(url::Host::Domain(name)) => {
            let name = name.trim_end_matches('.');
            name == "localhost" || name.ends_with(".localhost") || Some(name) == public
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        pairs
            .iter()
            .map(|(k, v)| {
                (
                    header::HeaderName::from_static(k),
                    v.parse().expect("header value"),
                )
            })
            .collect()
    }

    #[test]
    fn local_guard() {
        let config = SondeConfig::default();
        let ok = |pairs: &[(&'static str, &str)]| is_local_request(&config, &headers(pairs));
        assert!(ok(&[]));
        assert!(ok(&[("host", "127.0.0.1:7317")]));
        assert!(ok(&[("host", "localhost:9")]));
        assert!(ok(&[("host", "[::1]:7317")]));
        assert!(ok(&[
            ("host", "localhost:7317"),
            ("origin", "http://localhost:7317")
        ]));
        assert!(!ok(&[("host", "rebound.example:7317")]));
        assert!(!ok(&[
            ("host", "rebound.example"),
            ("origin", "http://rebound.example")
        ]));
        assert!(!ok(&[
            ("host", "127.0.0.1:7317"),
            ("origin", "https://evil.example")
        ]));
        assert!(!ok(&[
            ("host", "localhost:7317"),
            ("origin", "http://localhost:3000")
        ]));
        assert!(!ok(&[("host", "127.0.0.1"), ("origin", "null")]));

        let public = SondeConfig {
            public_url: Some("https://sonde.example.com".parse().expect("url")),
            ..SondeConfig::default()
        };
        assert!(is_local_request(
            &public,
            &headers(&[
                ("host", "sonde.example.com"),
                ("origin", "https://sonde.example.com")
            ])
        ));
    }

    proptest! {
        #[test]
        fn constant_time_eq_matches_eq(
            a in proptest::collection::vec(any::<u8>(), 0..40),
            b in proptest::collection::vec(any::<u8>(), 0..40),
        ) {
            prop_assert_eq!(constant_time_eq(&a, &b), a == b);
            prop_assert!(constant_time_eq(&a, &a));
        }
    }
}
