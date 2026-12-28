//! The HTTP/1.1 subset a forward proxy needs: message heads and request bodies.
//!
//! Each client connection carries one request. Reusing it would let an origin that
//! ignores `Connection: close` receive the browser's next request, meant for another host.

use std::io;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub(crate) const MAX_HEAD: u64 = 256 * 1024;

type Header = (String, Vec<u8>);

/// Read up to and including the empty line. `None` when the peer closed without sending.
pub(crate) async fn read_head<R: AsyncBufRead + Unpin>(rd: &mut R) -> io::Result<Option<Vec<u8>>> {
    let mut head = Vec::new();
    let mut left = MAX_HEAD;
    loop {
        let start = head.len();
        let n = (&mut *rd).take(left).read_until(b'\n', &mut head).await?;
        left -= n as u64;
        match &head[start..] {
            [] if head.is_empty() && left > 0 => return Ok(None),
            // Blank lines before the start line are tolerated.
            b"\r\n" | b"\n" if start == 0 => head.clear(),
            b"\r\n" | b"\n" => return Ok(Some(head)),
            [.., b'\n'] => {}
            _ => return Err(invalid("message head is truncated or too large")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Body {
    Empty,
    Length(u64),
    Chunked,
}

#[derive(Debug)]
pub(crate) struct Request {
    pub method: String,
    pub target: String,
    pub body: Body,
    headers: Vec<Header>,
}

impl Request {
    /// Strict: anything two parsers could read differently is refused.
    pub(crate) fn parse(head: &[u8]) -> Result<Self, &'static str> {
        let mut lines = Vec::new();
        for line in head.split_inclusive(|b| *b == b'\n') {
            let line = line.strip_suffix(b"\r\n").ok_or("line must end in CRLF")?;
            if line.iter().any(|b| matches!(b, b'\r' | 0)) {
                return Err("control character in head");
            }
            lines.push(line);
        }
        let start = lines.first().ok_or("empty request")?;
        let start = std::str::from_utf8(start).map_err(|_| "request line is not UTF-8")?;
        let mut parts = start.split(' ');
        let (Some(method), Some(target), Some(version), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err("malformed request line");
        };
        if !is_token(method.as_bytes()) || target.is_empty() {
            return Err("malformed request line");
        }
        if !matches!(version, "HTTP/1.1" | "HTTP/1.0") {
            return Err("unsupported HTTP version");
        }
        let mut headers = Vec::new();
        for line in lines[1..].iter().filter(|l| !l.is_empty()) {
            let colon = line
                .iter()
                .position(|b| *b == b':')
                .ok_or("malformed header")?;
            let (name, value) = (&line[..colon], line[colon + 1..].trim_ascii());
            if !is_token(name) {
                return Err("malformed header name");
            }
            headers.push((lower(name), value.to_vec()));
        }
        Ok(Self {
            method: method.to_owned(),
            target: target.to_owned(),
            body: body_of(&headers, version)?,
            headers,
        })
    }

    /// The head to send on: hop-by-hop headers removed, `Host` taken from the target.
    pub(crate) fn encode(&self, target: &str, host: &str, proxy_auth: Option<&str>) -> Vec<u8> {
        let mut out = format!("{} {target} HTTP/1.1\r\nHost: {host}\r\n", self.method).into_bytes();
        for (name, value) in end_to_end(&self.headers) {
            // The framing was validated and is written once, in canonical form.
            if !matches!(
                name.as_str(),
                "host" | "content-length" | "transfer-encoding"
            ) {
                push_header(&mut out, name, value);
            }
        }
        match self.body {
            Body::Empty => {}
            Body::Length(n) => push_header(&mut out, "content-length", n.to_string().as_bytes()),
            Body::Chunked => push_header(&mut out, "transfer-encoding", b"chunked"),
        }
        if let Some(auth) = proxy_auth {
            push_header(&mut out, "proxy-authorization", auth.as_bytes());
        }
        out.extend_from_slice(b"connection: close\r\n\r\n");
        out
    }
}

fn body_of(headers: &[Header], version: &str) -> Result<Body, &'static str> {
    let all = |wanted: &str| -> Vec<&[u8]> {
        headers
            .iter()
            .filter(|(n, _)| n == wanted)
            .map(|(_, v)| v.as_slice())
            .collect()
    };
    match (
        all("content-length").as_slice(),
        all("transfer-encoding").as_slice(),
    ) {
        ([], []) => Ok(Body::Empty),
        ([len], []) => std::str::from_utf8(len)
            .ok()
            .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|s| s.parse().ok())
            .map(Body::Length)
            .ok_or("invalid Content-Length"),
        ([], [te]) if version == "HTTP/1.1" && te.eq_ignore_ascii_case(b"chunked") => {
            Ok(Body::Chunked)
        }
        _ => Err("ambiguous message length"),
    }
}

/// Parse a response head and re-encode it so the client closes after this response.
/// Lenient about line endings and folding, like browsers are.
pub(crate) fn rewrite_response(head: &[u8]) -> Result<(u16, Vec<u8>), &'static str> {
    let mut lines = head
        .split(|b| *b == b'\n')
        .map(|l| l.strip_suffix(b"\r").unwrap_or(l));
    let start = lines.next().unwrap_or_default();
    let status = response_status(start).ok_or("malformed status line")?;
    let mut headers: Vec<Header> = Vec::new();
    for line in lines.filter(|l| !l.is_empty()) {
        if matches!(line[0], b' ' | b'\t') {
            if let Some((_, value)) = headers.last_mut() {
                value.push(b' ');
                value.extend_from_slice(line.trim_ascii());
            }
        } else if let Some(colon) = line.iter().position(|b| *b == b':') {
            let name = line[..colon].trim_ascii();
            if is_token(name) {
                headers.push((lower(name), line[colon + 1..].trim_ascii().to_vec()));
            }
        }
    }
    let mut out = Vec::with_capacity(head.len() + 32);
    push_clean(&mut out, start);
    out.extend_from_slice(b"\r\n");
    for (name, value) in end_to_end(&headers) {
        push_header(&mut out, name, value);
    }
    out.extend_from_slice(b"connection: close\r\n\r\n");
    Ok((status, out))
}

/// Status code of a response head or status line.
pub(crate) fn response_status(head: &[u8]) -> Option<u16> {
    let rest = head
        .strip_prefix(b"HTTP/1.1 ")
        .or_else(|| head.strip_prefix(b"HTTP/1.0 "))?;
    let digits = rest.get(..3)?;
    let ended = rest.get(3).is_none_or(|b| b.is_ascii_whitespace());
    let status = std::str::from_utf8(digits).ok()?.parse().ok()?;
    (ended && digits.iter().all(u8::is_ascii_digit) && status >= 100).then_some(status)
}

/// Why a request body stopped short.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Stop {
    /// The client left or sent a malformed body.
    Client,
    /// The origin takes no more input. It may still answer, e.g. with 413.
    Origin,
}

/// Forward exactly one request body.
pub(crate) async fn relay_body<R, W>(rd: &mut R, wr: &mut W, body: Body) -> Result<(), Stop>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    match body {
        Body::Empty => Ok(()),
        Body::Length(n) => relay_exact(rd, wr, n).await,
        Body::Chunked => relay_chunked(rd, wr).await,
    }
}

async fn relay_exact<R, W>(rd: &mut R, wr: &mut W, mut left: u64) -> Result<(), Stop>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    while left > 0 {
        let buf = rd.fill_buf().await.map_err(|_| Stop::Client)?;
        if buf.is_empty() {
            return Err(Stop::Client);
        }
        let n = buf.len().min(usize::try_from(left).unwrap_or(usize::MAX));
        wr.write_all(&buf[..n]).await.map_err(|_| Stop::Origin)?;
        rd.consume(n);
        left -= n as u64;
    }
    Ok(())
}

/// Re-frames chunks; extensions and trailers are dropped.
async fn relay_chunked<R, W>(rd: &mut R, wr: &mut W) -> Result<(), Stop>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    loop {
        let line = read_line(rd).await?;
        let size = line.split(|b| *b == b';').next().unwrap_or_default();
        let size = std::str::from_utf8(size.trim_ascii())
            .ok()
            .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit()))
            .and_then(|s| u64::from_str_radix(s, 16).ok())
            .ok_or(Stop::Client)?;
        if size == 0 {
            for _ in 0..128 {
                if read_line(rd).await?.is_empty() {
                    return wr.write_all(b"0\r\n\r\n").await.map_err(|_| Stop::Origin);
                }
            }
            return Err(Stop::Client);
        }
        let header = format!("{size:x}\r\n");
        wr.write_all(header.as_bytes())
            .await
            .map_err(|_| Stop::Origin)?;
        relay_exact(rd, wr, size).await?;
        if !read_line(rd).await?.is_empty() {
            return Err(Stop::Client);
        }
        wr.write_all(b"\r\n").await.map_err(|_| Stop::Origin)?;
    }
}

async fn read_line<R: AsyncBufRead + Unpin>(rd: &mut R) -> Result<Vec<u8>, Stop> {
    let mut line = Vec::new();
    (&mut *rd)
        .take(8 * 1024)
        .read_until(b'\n', &mut line)
        .await
        .map_err(|_| Stop::Client)?;
    let len = line.strip_suffix(b"\r\n").ok_or(Stop::Client)?.len();
    line.truncate(len);
    Ok(line)
}

/// Headers that survive a hop.
fn end_to_end(headers: &[Header]) -> impl Iterator<Item = &Header> {
    let nominated: Vec<String> = headers
        .iter()
        .filter(|(n, _)| n == "connection" || n == "proxy-connection")
        .flat_map(|(_, v)| v.split(|b| *b == b','))
        .map(|n| lower(n.trim_ascii()))
        // Dropping the framing would change where the message ends.
        .filter(|n| n != "content-length" && n != "transfer-encoding")
        .collect();
    headers.iter().filter(move |(name, _)| {
        !matches!(
            name.as_str(),
            "connection"
                | "proxy-connection"
                | "keep-alive"
                | "proxy-authorization"
                | "proxy-authenticate"
                | "te"
                | "upgrade"
        ) && !nominated.contains(name)
    })
}

fn push_header(out: &mut Vec<u8>, name: &str, value: &[u8]) {
    out.extend_from_slice(name.as_bytes());
    out.extend_from_slice(b": ");
    push_clean(out, value);
    out.extend_from_slice(b"\r\n");
}

/// A stray CR or NUL must not become a line break in a more lenient parser.
fn push_clean(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend(bytes.iter().map(|b| match b {
        b'\r' | b'\n' | 0 => b' ',
        b => *b,
    }));
}

fn lower(name: &[u8]) -> String {
    String::from_utf8_lossy(name).to_ascii_lowercase()
}

fn is_token(s: &[u8]) -> bool {
    !s.is_empty()
        && s.iter()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(b))
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
#[path = "http_tests.rs"]
mod tests;
