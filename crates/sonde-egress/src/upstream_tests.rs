//! Handshakes against a scripted peer, byte for byte.

use super::*;
use tokio::net::TcpListener;

/// Run a handshake while the peer expects and answers the given bytes in turn.
/// Returns the result and the first bytes readable afterwards.
async fn handshake(
    proxy: &str,
    dest: Dest,
    script: Vec<(Vec<u8>, Vec<u8>)>,
) -> (SondeResult<()>, Vec<u8>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let stream = TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    let mut conn = Conn::new(stream);
    let (mut peer, _) = listener.accept().await.unwrap();
    let peer = tokio::spawn(async move {
        for (expected, answer) in script {
            let mut got = vec![0; expected.len()];
            peer.read_exact(&mut got).await.unwrap();
            assert_eq!(got, expected, "{}", String::from_utf8_lossy(&got));
            peer.write_all(&answer).await.unwrap();
        }
    });
    let proxy = ProxyConfig::parse(proxy).unwrap();
    let result = match proxy.scheme {
        ProxyScheme::Http => http_connect(&mut conn, &dest, &proxy).await,
        _ => socks5_connect(&mut conn, &dest, &proxy).await,
    };
    peer.await.unwrap();
    let mut rest = Vec::new();
    let _ = conn.rd.read_to_end(&mut rest).await;
    (result, rest)
}

fn name() -> Dest {
    Dest::Name("example.com".into(), 443)
}
fn step(expected: &[u8], answer: &[u8]) -> (Vec<u8>, Vec<u8>) {
    (expected.to_vec(), answer.to_vec())
}

#[tokio::test]
async fn socks5_sends_the_domain_and_logs_in() {
    let script = vec![
        step(&[5, 2, 0, 2], &[5, 2]),
        step(b"\x01\x04user\x06p@ss:1", &[1, 0]),
        // A domain-typed bound address, followed by early data that must not be lost.
        step(
            b"\x05\x01\x00\x03\x0bexample.com\x01\xbb",
            b"\x05\x00\x00\x03\x02ab\x00\x00early",
        ),
    ];
    let (result, rest) = handshake("socks5h://user:p%40ss%3A1@h:1", name(), script).await;
    assert_eq!(result, Ok(()));
    assert_eq!(rest, b"early");
}

#[tokio::test]
async fn socks5_without_login_sends_addresses() {
    let v6 = Dest::Addr("[2606:4700::1]:80".parse().unwrap());
    let mut request = vec![5, 1, 0, 4, 0x26, 6, 0x47, 0];
    request.extend([0; 11]);
    request.extend([1, 0, 80]);
    let mut answer = vec![5, 0, 0, 4];
    answer.extend([0; 18]);
    let script = vec![step(&[5, 1, 0], &[5, 0]), (request, answer)];
    assert_eq!(
        handshake("socks5://h:1", v6, script).await,
        (Ok(()), vec![])
    );

    let v4 = Dest::Addr("1.2.3.4:80".parse().unwrap());
    let script = vec![
        step(&[5, 1, 0], &[5, 0]),
        step(
            &[5, 1, 0, 1, 1, 2, 3, 4, 0, 80],
            &[5, 0, 0, 1, 0, 0, 0, 0, 0, 0],
        ),
    ];
    assert_eq!(
        handshake("socks5://h:1", v4, script).await,
        (Ok(()), vec![])
    );
}

#[tokio::test]
async fn socks5_failures_are_told_apart() {
    let login = step(&[5, 2, 0, 2], &[5, 2]);
    let denied = vec![login, step(b"\x01\x01u\x07hunter2", &[1, 1])];
    let error = handshake("socks5://u:hunter2@h:1", name(), denied)
        .await
        .0
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ProxyFailed);
    assert!(error.message.contains("credentials") && !format!("{error:?}").contains("hunter2"));

    // A server must not talk us into a login we did not offer.
    for reply in [[5, 2], [5, 255], [4, 0]] {
        let result = handshake("socks5://h:1", name(), vec![step(&[5, 1, 0], &reply)])
            .await
            .0;
        assert_eq!(result.unwrap_err().code, ErrorCode::ProxyFailed);
    }
    for (code, expected) in [
        (2, ErrorCode::ProxyFailed),
        (4, ErrorCode::ConnectFailed),
        (5, ErrorCode::ConnectFailed),
    ] {
        let script = vec![
            step(&[5, 1, 0], &[5, 0]),
            step(b"\x05\x01\x00\x03\x0bexample.com\x01\xbb", &[5, code, 0, 1]),
        ];
        let result = handshake("socks5h://h:1", name(), script).await.0;
        assert_eq!(result.unwrap_err().code, expected);
    }
}

#[tokio::test]
async fn http_connect_logs_in_and_keeps_early_data() {
    let plain = b"CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443\r\n\r\n";
    let login = b"CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443\r\n\
        Proxy-Authorization: Basic dXNlcjpwQHNz\r\n\r\n";
    let ok = b"HTTP/1.1 200 OK\r\nX: y\r\n\r\nearly";
    let script = vec![step(login, ok)];
    let result = handshake("http://user:p%40ss@h:1", name(), script).await;
    assert_eq!(result, (Ok(()), b"early".to_vec()));

    for (answer, word) in [
        ("HTTP/1.1 407 Auth\r\n\r\n", "credentials"),
        ("HTTP/1.1 503 Busy\r\n\r\n", "503"),
        ("SSH-2.0\r\n\r\n", "valid"),
        ("", "closed"),
    ] {
        // An empty answer means the peer hangs up.
        let script = vec![step(plain, answer.as_bytes())];
        let error = handshake("http://h:1", name(), script).await.0.unwrap_err();
        assert_eq!(error.code, ErrorCode::ProxyFailed);
        assert!(error.message.contains(word) || answer.is_empty(), "{error}");
    }
}

#[test]
fn names_go_out_only_when_allowed() {
    let target = Target {
        host: Host::Domain("example.com".into()),
        port: 443,
        addrs: vec![
            "[2606:4700::1]:443".parse().unwrap(),
            "1.1.1.1:443".parse().unwrap(),
        ],
    };
    assert_eq!(target.dest(true).to_string(), "example.com:443");
    assert_eq!(target.dest(false).to_string(), "1.1.1.1:443");
}
