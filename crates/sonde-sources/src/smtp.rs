//! Asks a mail server which addresses it takes: `RCPT TO`, then `QUIT`. Never sends a mail.
//!
//! The one place in this crate with a connection of its own, as no [`Fetcher`] speaks SMTP.
//! The egress guard approves every address first. What a reply means, and the second connection
//! for servers that take one recipient each, are ported from Reacher's check-if-email-exists and
//! AfterShip's email-verifier (both MIT).
//!
//! [`Fetcher`]: sonde_proto::Fetcher

use sonde_proto::{EgressGuard, ErrorCode, SondeError, SondeResult, Url};
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::{LazyLock, Mutex, PoisonError},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
    sync::{OnceCell, Semaphore},
    time::{Instant, sleep_until, timeout},
};

const CONNECT: Duration = Duration::from_secs(6);
const REPLY: Duration = Duration::from_secs(12);
const MAX_REPLY: u64 = 8 * 1024;
/// Between two connections to the same provider, and how long a check may queue for that.
const GAP: Duration = Duration::from_secs(2);
const MAX_QUEUE: Duration = Duration::from_secs(20);
/// Answers on port 25 from everywhere, so silence means the port is closed on our side.
const CONTROL: &str = "gmail-smtp-in.l.google.com";

static SLOTS: Semaphore = Semaphore::const_new(4);
static NEXT: LazyLock<Mutex<HashMap<String, Instant>>> = LazyLock::new(Mutex::default);
static PORT_OPEN: OnceCell<bool> = OnceCell::const_new();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    Accepted,
    /// The server says there is no such mailbox.
    Refused,
    /// About us or the moment, not about the address.
    Unclear,
}

#[derive(Debug, Clone)]
pub(crate) struct Answer {
    pub verdict: Verdict,
    pub reply: String,
}

/// Asks for `addresses` in turn over one connection, until `enough` says stop. Fewer answers
/// than addresses mean the server hung up. They must have passed [`crate::email::valid`].
pub(crate) async fn ask(
    guard: &dyn EgressGuard,
    hosts: &[String],
    addresses: &[String],
    enough: impl Fn(&[Answer]) -> bool,
) -> SondeResult<Vec<Answer>> {
    let first = hosts.first().map_or("", String::as_str);
    wait_turn(first).await?;
    let _slot = SLOTS
        .acquire()
        .await
        .map_err(|_| SondeError::internal("closed"))?;
    let mut last = SondeError::internal("no mail server to ask");
    for host in hosts.iter().take(2) {
        match connect(guard, host, 25).await {
            Ok(stream) => {
                let mut answers = talk(stream, addresses, &enough).await?;
                if answers.is_empty() {
                    return Err(SondeError::new(
                        ErrorCode::UpstreamFailed,
                        "the mail server hung up on the first address",
                    ));
                }
                // Hung up, or only one recipient at a time: go on where it stopped.
                if answers.last().is_some_and(|a| a.reply.starts_with("452")) {
                    answers.pop();
                }
                let done = answers.is_empty() || answers.len() == addresses.len();
                if !done && !enough(&answers) {
                    wait_turn(host).await?;
                    if let Ok(stream) = connect(guard, host, 25).await {
                        let rest = &addresses[answers.len()..];
                        answers.extend(talk(stream, rest, &enough).await.unwrap_or_default());
                    }
                }
                return Ok(answers);
            }
            Err(e) => last = e,
        }
    }
    let open = || async { connect(guard, CONTROL, 25).await.is_ok() };
    if last.code == ErrorCode::ConnectFailed && !*PORT_OPEN.get_or_init(open).await {
        return Err(SondeError::new(
            ErrorCode::ConnectFailed,
            "outgoing port 25 is blocked here, so no mail server can be asked",
        )
        .with_fix(
            "Most clouds block it: have the provider open port 25, or run Sonde elsewhere.",
        ));
    }
    Err(last)
}

/// Spaces out the connections to one provider.
async fn wait_turn(host: &str) -> SondeResult<()> {
    let provider = crate::email::owner(host);
    let now = Instant::now();
    let turn = {
        let mut next = NEXT.lock().unwrap_or_else(PoisonError::into_inner);
        next.retain(|_, at| *at > now);
        let at = next.entry(provider).or_insert(now);
        if *at > now + MAX_QUEUE {
            return Err(SondeError::new(
                ErrorCode::RateLimited,
                "too many checks at this mail provider",
            )
            .with_fix("Wait half a minute, then go on more slowly."));
        }
        let turn = *at;
        *at += GAP;
        turn
    };
    sleep_until(turn).await;
    Ok(())
}

async fn connect(guard: &dyn EgressGuard, host: &str, port: u16) -> SondeResult<TcpStream> {
    let url = Url::parse(&format!("http://{host}:{port}/"))
        .map_err(|_| SondeError::invalid("the mail server's name is not valid"))?;
    let mut addrs = guard.resolve_and_validate(&url).await?.addrs;
    // Large providers refuse IPv6 senders without a name far more often.
    addrs.sort_by_key(SocketAddr::is_ipv6);
    for addr in addrs.iter().take(2) {
        if let Ok(Ok(stream)) = timeout(CONNECT, TcpStream::connect(addr)).await {
            return Ok(stream);
        }
    }
    Err(SondeError::new(
        ErrorCode::ConnectFailed,
        "the mail server does not answer",
    ))
}

async fn talk(
    stream: TcpStream,
    addresses: &[String],
    enough: &impl Fn(&[Answer]) -> bool,
) -> SondeResult<Vec<Answer>> {
    let name = std::env::var("SONDE_MAIL_NAME")
        .ok()
        .filter(|n| host_like(n));
    let name = name.unwrap_or_else(
        || match stream.local_addr().map(|a| a.ip().to_canonical()) {
            Ok(IpAddr::V4(ip)) => format!("[{ip}]"),
            Ok(IpAddr::V6(ip)) => format!("[IPv6:{ip}]"),
            Err(_) => "localhost".into(),
        },
    );
    let mut stream = BufReader::new(stream);
    // The empty sender is what bounces use: nobody can be written back to.
    let hello = [String::new(), format!("EHLO {name}"), "MAIL FROM:<>".into()];
    for command in &hello {
        let reply = say(&mut stream, command).await?;
        if !reply.starts_with('2') {
            return Err(SondeError::new(
                ErrorCode::UpstreamFailed,
                format!("the mail server does not talk to this address: {reply}"),
            )
            .with_fix("Give this server a reverse DNS name and set SONDE_MAIL_NAME to it."));
        }
    }
    let mut answers = Vec::new();
    for address in addresses {
        let Ok(reply) = say(&mut stream, &format!("RCPT TO:<{address}>")).await else {
            break;
        };
        answers.push(Answer {
            verdict: judge(&reply),
            reply,
        });
        if enough(&answers) {
            break;
        }
    }
    let _ = timeout(Duration::from_secs(1), say(&mut stream, "QUIT")).await;
    Ok(answers)
}

fn host_like(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-.".contains(&b))
}

/// Sends `command`, unless it is empty, and returns the reply on one line.
async fn say(stream: &mut BufReader<TcpStream>, command: &str) -> SondeResult<String> {
    let exchange = async {
        if !command.is_empty() {
            stream
                .write_all(format!("{command}\r\n").as_bytes())
                .await?;
        }
        let mut limited = stream.take(MAX_REPLY);
        let mut reply = String::new();
        loop {
            let mut line = Vec::new();
            if limited.read_until(b'\n', &mut line).await? == 0 {
                return Err(std::io::ErrorKind::UnexpectedEof.into());
            }
            let line = String::from_utf8_lossy(&line);
            let (code, text) = line
                .trim_end()
                .split_at_checked(4)
                .unwrap_or((line.trim_end(), ""));
            if reply.is_empty() {
                reply.push_str(code.trim_end_matches('-').trim_end());
            }
            reply.push(' ');
            reply.push_str(text);
            if !code.ends_with('-') {
                return Ok::<_, std::io::Error>(reply);
            }
        }
    };
    match timeout(REPLY, exchange).await {
        Ok(Ok(reply)) => Ok(reply
            .chars()
            .filter(|c| !c.is_control())
            .take(200)
            .collect()),
        Ok(Err(_)) => Err(SondeError::new(
            ErrorCode::UpstreamFailed,
            "the mail server hung up",
        )),
        Err(_) => Err(SondeError::timeout(
            "the mail server",
            REPLY.as_millis() as u64,
        )),
    }
}

fn judge(reply: &str) -> Verdict {
    const NOBODY: &str = " 5.1.|#5.1.| 5.4.1 |no mail-enabled subscriptions|not exist|n't exist|user unknown|\
        unknown user|user not found|unknown recipient|recipient unknown|\
        recipient not found|no such|invalid recipient|recipient invalid|invalid address|\
        invalid mailbox|not a valid mailbox|mailbox not found|no mailbox|\
        mailbox unavailable|mailbox is unavailable|unrouteable|account closed|\
        no longer available|not our customer|unknown local part|could not be found|\
        utilisateur inconnu";
    const FULL: &str = " 5.2.2|mailbox full|quota|storage";
    const US: &str = " 5.7.|spamhaus|proofpoint|cloudmark|banned|blacklist|blocked|block list|\
        blocklist|denied|reputation|relay|reverse|client host";
    let text = reply.to_lowercase();
    let says = |words: &str| words.split('|').any(|w| text.contains(w));
    match text.get(..3).unwrap_or_default() {
        "250" | "251" => Verdict::Accepted,
        // Microsoft: a tenant without mailboxes.
        code if !code.starts_with('5') && !text.contains("no mail-enabled subscriptions") => {
            Verdict::Unclear
        }
        // Full, so it exists.
        "552" => Verdict::Accepted,
        _ if says(FULL) => Verdict::Accepted,
        _ if says(NOBODY) => Verdict::Refused,
        "550" | "551" | "553" if !says(US) => Verdict::Refused,
        _ => Verdict::Unclear,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn a_refusal_of_us_says_nothing_about_the_address() {
        for (reply, verdict) in [
            ("250 2.1.5 OK", Verdict::Accepted),
            ("552 5.2.2 Mailbox full", Verdict::Accepted),
            (
                "550 5.1.1 The email account that you tried to reach does not exist.",
                Verdict::Refused,
            ),
            (
                "550 5.4.1 Recipient address rejected: Access denied.",
                Verdict::Refused,
            ),
            ("550 #5.1.0 Address rejected.", Verdict::Refused),
            (
                "550 5.7.1 Service unavailable, client host blocked using Spamhaus",
                Verdict::Unclear,
            ),
            ("554 5.7.1 Relay access denied", Verdict::Unclear),
            (
                "550 5.7.1 Recipient address rejected: SPF",
                Verdict::Unclear,
            ),
            ("550 No such recipient", Verdict::Refused),
            (
                "554 5.7.1 <mta.example[]>: Client host rejected: Access denied",
                Verdict::Unclear,
            ),
            (
                "450 4.4.4 tenant which has no mail-enabled subscriptions",
                Verdict::Refused,
            ),
            (
                "450 4.2.0 Greylisted, user unknown for now",
                Verdict::Unclear,
            ),
            ("452 Too many recipients", Verdict::Unclear),
            ("", Verdict::Unclear),
        ] {
            assert_eq!(judge(reply), verdict, "{reply}");
        }
    }

    #[tokio::test]
    async fn asks_and_leaves_without_sending() {
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = TcpStream::connect(server.local_addr().unwrap())
            .await
            .unwrap();
        let (socket, _) = server.accept().await.unwrap();
        let script = tokio::spawn(async move {
            let mut socket = BufReader::new(socket);
            let mut heard = Vec::new();
            socket
                .write_all(b"220-hello\r\n220 there\r\n")
                .await
                .unwrap();
            let mut line = String::new();
            while socket.read_line(&mut line).await.unwrap() > 0 {
                let reply = match line.trim() {
                    "RCPT TO:<erika@example.org>" => "250 ok\r\n",
                    l if l.starts_with("RCPT") => "550 5.1.1 unknown\r\n",
                    _ => "250-one\r\n250 two\r\n",
                };
                socket.write_all(reply.as_bytes()).await.unwrap();
                heard.push(std::mem::take(&mut line).trim().to_owned());
            }
            heard
        });
        let ask = ["x1", "erika", "never"].map(|l| format!("{l}@example.org"));
        let stop = |a: &[Answer]| a.last().is_some_and(|a| a.verdict == Verdict::Accepted);
        let got = talk(client, &ask, &stop).await.unwrap();
        let verdicts: Vec<_> = got.iter().map(|a| a.verdict).collect();
        assert_eq!(verdicts, [Verdict::Refused, Verdict::Accepted]);
        let heard = script.await.unwrap();
        assert_eq!(heard[0], "EHLO [127.0.0.1]");
        assert_eq!(heard.last().unwrap(), "QUIT");
        assert!(
            heard
                .iter()
                .all(|l| !l.starts_with("DATA") && !l.contains("never"))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn one_provider_is_asked_slowly_and_not_without_end() {
        let started = Instant::now();
        for i in 0..3 {
            wait_turn(&format!("mx{i}.slow.example")).await.unwrap();
        }
        assert_eq!(started.elapsed(), GAP * 2);
        wait_turn("mx.other.example").await.unwrap();
        assert_eq!(started.elapsed(), GAP * 2);
        let queue = futures_util::future::join_all((0..20).map(|_| wait_turn("mx.slow.example")));
        let refused = queue.await.into_iter().filter(Result::is_err).count();
        assert!(refused > 0);
    }
}
