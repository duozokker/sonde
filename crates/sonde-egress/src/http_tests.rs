use super::*;
use proptest::prelude::*;
use tokio::io::BufReader;

fn encode(raw: &str) -> String {
    let request = Request::parse(raw.as_bytes()).unwrap();
    String::from_utf8(request.encode("/p", "a.example", None)).unwrap()
}

async fn relay(raw: &[u8], body: Body) -> (Result<(), Stop>, Vec<u8>, Vec<u8>) {
    let (mut rd, mut out, mut rest) = (BufReader::new(raw), Vec::new(), Vec::new());
    let result = relay_body(&mut rd, &mut out, body).await;
    rd.read_to_end(&mut rest).await.unwrap();
    (result, out, rest)
}

#[test]
fn request_head_is_cleaned_for_the_next_hop() {
    let out = encode(
        "POST http://a.example/p HTTP/1.1\r\nHost: evil.example\r\nCookie: k=v\r\n\
         Connection: keep-alive, X-Drop, Content-Length\r\nX-Drop: 1\r\nProxy-Connection: keep-alive\r\n\
         Proxy-Authorization: Basic c2VjcmV0\r\nUpgrade: websocket\r\nContent-Length: 03\r\n\r\n",
    );
    assert_eq!(
        out,
        "POST /p HTTP/1.1\r\nHost: a.example\r\ncookie: k=v\r\ncontent-length: 3\r\n\
         connection: close\r\n\r\n"
    );
}

#[test]
fn ambiguous_requests_are_refused() {
    for headers in [
        "Content-Length: 5\r\nContent-Length: 6\r\n",
        "Content-Length: 5\r\nTransfer-Encoding: chunked\r\n",
        "Transfer-Encoding: chunked\r\nTransfer-Encoding: chunked\r\n",
        "Transfer-Encoding: gzip, chunked\r\n",
        "Transfer-Encoding: xchunked\r\n",
        "Content-Length: +5\r\n",
        "Content-Length: 5, 5\r\n",
        "Content-Length:\r\n",
        "Content-Length: 99999999999999999999\r\n",
        "Content-Length : 5\r\n",
        " folded: 1\r\n",
        "no-colon\r\n",
        "X: a\nContent-Length: 5\r\n",
        "X: a\rContent-Length: 5\r\n",
        "X: \0\r\n",
    ] {
        let raw = format!("POST http://a/ HTTP/1.1\r\n{headers}\r\n");
        assert!(Request::parse(raw.as_bytes()).is_err(), "{headers:?}");
    }
    for line in [
        "GET http://a/",
        "GET  http://a/ HTTP/1.1",
        "GET http://a/ HTTP/2.0",
        "G@T http://a/ HTTP/1.1",
    ] {
        assert!(
            Request::parse(format!("{line}\r\n\r\n").as_bytes()).is_err(),
            "{line}"
        );
    }
}

#[test]
fn response_always_closes() {
    let (status, out) = rewrite_response(
        b"HTTP/1.1 200 OK\nConnection : keep-alive\nKeep-Alive: timeout=9\r\nX: a\n  b\r\nY: 1\rConnection: keep-alive\n\n",
    )
    .unwrap();
    assert_eq!(status, 200);
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "HTTP/1.1 200 OK\r\nx: a b\r\ny: 1 Connection: keep-alive\r\nconnection: close\r\n\r\n"
    );
    for bad in [
        "",
        "ICY 200 OK\r\n\r\n",
        "HTTP/1.1 20\r\n\r\n",
        "HTTP/1.1 2000 x\r\n\r\n",
        "<html>",
    ] {
        assert!(rewrite_response(bad.as_bytes()).is_err(), "{bad}");
    }
}

#[tokio::test]
async fn heads_are_bounded() {
    let huge = vec![b'a'; MAX_HEAD as usize + 10];
    assert!(read_head(&mut &huge[..]).await.is_err());
    assert!(read_head(&mut &b"GET / HTTP/1.1\r\nHos"[..]).await.is_err());
    assert_eq!(read_head(&mut &b""[..]).await.unwrap(), None);
    let mut two = &b"\r\nA\r\n\r\nrest"[..];
    assert_eq!(read_head(&mut two).await.unwrap().unwrap(), b"A\r\n\r\n");
    assert_eq!(two, b"rest");
}

#[tokio::test]
async fn bodies_stop_at_their_end() {
    let (ok, out, rest) = relay(b"helloGET http://b/", Body::Length(5)).await;
    assert_eq!(
        (ok, &out[..], &rest[..]),
        (Ok(()), &b"hello"[..], &b"GET http://b/"[..])
    );

    let chunked = b"5;ext=1\r\nhello\r\n0A\r\n0123456789\r\n0\r\nTrailer: x\r\n\r\nNEXT";
    let (ok, out, rest) = relay(chunked, Body::Chunked).await;
    assert_eq!(ok, Ok(()));
    assert_eq!(out, b"5\r\nhello\r\na\r\n0123456789\r\n0\r\n\r\n");
    assert_eq!(rest, b"NEXT");

    for bad in [
        "-1\r\n",
        "\r\n",
        "5\nhello",
        "2\r\nhello\r\n",
        "11111111111111111\r\n",
        "5\r\nhel",
    ] {
        assert_eq!(
            relay(bad.as_bytes(), Body::Chunked).await.0,
            Err(Stop::Client),
            "{bad:?}"
        );
    }
    assert_eq!(relay(b"abc", Body::Length(4)).await.0, Err(Stop::Client));
}

proptest! {
    #[test]
    fn parsers_never_panic(raw in proptest::collection::vec(any::<u8>(), 0..300)) {
        let _ = Request::parse(&raw);
        let _ = rewrite_response(&raw);
        let _ = rewrite_response(&[b"HTTP/1.1 200 ", &raw[..]].concat());
    }

    /// Whatever an origin sends, the browser sees one head that ends the connection.
    #[test]
    fn rewritten_response_is_one_closing_head(raw in "[a-zA-Z:, \t\r\n]{0,200}") {
        let head = format!("HTTP/1.1 200 OK\r\nConnection: keep-alive\r\n{raw}\r\n\r\n");
        let (_, out) = rewrite_response(head.as_bytes()).unwrap();
        let out = String::from_utf8(out).unwrap();
        prop_assert_eq!(out.find("\r\n\r\n"), Some(out.len() - 4));
        let connection: Vec<_> = out.lines().filter(|l| l.starts_with("connection:")).collect();
        prop_assert_eq!(connection, ["connection: close"]);
        prop_assert_eq!(out.matches('\r').count(), out.matches("\r\n").count());
    }

    #[test]
    fn chunked_bodies_survive_reframing(chunks in proptest::collection::vec("[a-z]{1,40}", 0..8)) {
        let mut raw = String::new();
        for c in &chunks {
            raw.push_str(&format!("{:04X};x=y\r\n{c}\r\n", c.len()));
        }
        raw.push_str("0\r\n\r\ntail");
        let canonical: String = chunks.iter().map(|c| format!("{:x}\r\n{c}\r\n", c.len())).collect();
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let (ok, out, rest) = runtime.block_on(relay(raw.as_bytes(), Body::Chunked));
        prop_assert_eq!(ok, Ok(()));
        prop_assert_eq!(String::from_utf8(out).unwrap(), canonical + "0\r\n\r\n");
        prop_assert_eq!(rest, b"tail");
    }
}
