//! Transport failures as `SondeError`.
//!
//! `wreq` errors can carry full URLs, proxy URIs included, so their text is only
//! inspected here and never forwarded.

use sonde_proto::{ErrorCode, SondeError};
use std::{error::Error as _, io};

const PROXY_FIX: &str = "Check the proxy address and credentials, or retry without a proxy.";

pub(crate) fn transport_error(error: &wreq::Error, host: &str, proxied: bool) -> SondeError {
    if error.is_builder() {
        return SondeError::invalid("the HTTP client could not build this request");
    }
    if error.is_proxy_auth() {
        return proxy_auth_error();
    }
    let reason = reason(error);
    if proxied && (error.is_proxy_connect() || error.is_connect() || error.is_dns()) {
        return SondeError::new(
            ErrorCode::ProxyFailed,
            format!("could not reach {host} through the proxy: {reason}"),
        )
        .with_fix(PROXY_FIX);
    }
    if error.is_timeout() {
        return SondeError::new(
            ErrorCode::Timeout,
            format!("connecting to {host} timed out"),
        );
    }
    if error.is_dns() {
        return SondeError::new(ErrorCode::DnsFailed, format!("could not resolve {host}"));
    }
    SondeError::new(
        ErrorCode::ConnectFailed,
        format!("request to {host} failed: {reason}"),
    )
}

pub(crate) fn unreachable_through_proxy(host: &str) -> SondeError {
    SondeError::new(
        ErrorCode::ProxyFailed,
        format!("could not reach {host} through the proxy"),
    )
    .with_fix(PROXY_FIX)
}

pub(crate) fn proxy_auth_error() -> SondeError {
    SondeError::new(ErrorCode::ProxyFailed, "the proxy rejected the credentials")
        .with_fix(PROXY_FIX)
}

fn reason(error: &wreq::Error) -> &'static str {
    let mut source = error.source();
    while let Some(current) = source {
        if let Some(io) = current.downcast_ref::<io::Error>() {
            match io.kind() {
                io::ErrorKind::ConnectionRefused => return "connection refused",
                io::ErrorKind::ConnectionReset => return "connection reset",
                io::ErrorKind::TimedOut => return "timed out",
                io::ErrorKind::HostUnreachable | io::ErrorKind::NetworkUnreachable => {
                    return "host unreachable";
                }
                io::ErrorKind::UnexpectedEof => return "connection closed early",
                _ => {}
            }
        }
        source = current.source();
    }
    let text = error.to_string().to_ascii_lowercase();
    if text.contains("certificate") {
        "TLS certificate not trusted"
    } else if error.is_tls() || text.contains("ssl") || text.contains("tls") {
        "TLS handshake failed"
    } else if error.is_timeout() {
        "timed out"
    } else if error.is_decode() || error.is_body() {
        "response body was cut off or badly encoded"
    } else {
        "connection failed"
    }
}
