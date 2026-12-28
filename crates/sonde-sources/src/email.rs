//! Business email addresses: how a company forms them, and whether one takes mail.
//!
//! The role accounts come from AfterShip's email-verifier (MIT), the disposable domains from
//! disposable-email-domains (CC0).

use crate::{
    names, person,
    smtp::{self, Verdict},
    web,
};
use sonde_proto::{
    BrowserProfile, EgressGuard, ErrorCode, FetchRequest, Fetcher, Record, SearchResponse,
    SearchTopic, SondeError, SondeResult, Url,
};
use std::{collections::HashSet, sync::LazyLock, time::Instant};

static DISPOSABLE: LazyLock<HashSet<&str>> =
    LazyLock::new(|| include_str!("../data/disposable.txt").lines().collect());

/// Mailboxes anyone can have, so nothing is guessed there.
const FREE: &str = " aol.com arcor.de bluewin.ch email.de freenet.de gmail.com gmx.at gmx.ch \
gmx.com gmx.de gmx.net googlemail.com hotmail.com hotmail.de icloud.com live.com live.de mac.com \
magenta.de mail.com mail.de mail.ru me.com msn.com online.de outlook.com outlook.de posteo.de \
proton.me protonmail.com t-online.de vodafone.de web.de yahoo.com yahoo.de yandex.ru zoho.com ";

const ROLES: &str = " abuse accounting accounts admin administration admissions anfrage ausbildung \
beratung bewerbung billing booking buchhaltung buero business career careers company compliance \
contact customerservice datenschutz datenschutzbeauftragter dsb editor einkauf email empfang \
enquiries events feedback finance fragen general hallo hello help helpdesk hostmaster hr impressum \
imprint info information inquiries invest investor it jobs kanzlei karriere kontakt kundenservice \
legal mail mailbox marketing media moin news newsletter no-reply noreply office orders partner \
personal post postmaster praxis presse press privacy rechnung recruiting redaktion reception recht \
sales secretary security sekretariat service shop steuerberater steuerberatung steuerkanzlei \
studio support team technik termin termine verkauf vertrieb verwaltung webmaster welcome \
willkommen work zentrale ";

/// Mail servers and who runs them.
const PROVIDERS: [(&str, &str); 16] = [
    ("google.com", "Google Workspace"),
    ("googlemail.com", "Google Workspace"),
    ("outlook.com", "Microsoft 365"),
    ("microsoft", "Microsoft 365"),
    ("kundenserver.de", "IONOS"),
    ("ionos.de", "IONOS"),
    ("rzone.de", "STRATO"),
    ("your-server.de", "Hetzner"),
    ("kasserver.com", "ALL-INKL"),
    ("t-online.de", "Telekom"),
    ("hornetsecurity.com", "Hornetsecurity"),
    ("mimecast.com", "Mimecast"),
    ("pphosted.com", "Proofpoint"),
    ("protonmail.ch", "Proton"),
    ("zoho.eu", "Zoho"),
    ("yahoodns.net", "Yahoo"),
];

/// Ways to write a mailbox, most common first. `F` and `L` are the names, `f` and `l` their
/// first letters.
const PATTERNS: [&str; 16] = [
    "F.L", "f.L", "L", "F", "fL", "FL", "F_L", "F-L", "L.F", "f-L", "f_L", "Fl", "F.l", "Lf",
    "L.f", "fl",
];
/// Mailboxes tried for one name.
const TRIES: usize = 4;

fn listed(list: &str, word: &str) -> bool {
    !word.contains(' ') && list.contains(&format!(" {word} "))
}

pub(crate) fn is_free(domain: &str) -> bool {
    listed(FREE, domain)
}

/// Shared by several people: `info@`, `karriere@`, `kanzlei-bonn@`.
pub(crate) fn is_role(local: &str) -> bool {
    let first = local.split(['.', '-', '_', '+']).next().unwrap_or(local);
    listed(ROLES, local) || listed(ROLES, first)
}

fn is_disposable(domain: &str) -> bool {
    // `a.b.example` counts when `b.example` is listed.
    domain
        .match_indices('.')
        .map(|(i, _)| &domain[i + 1..])
        .chain([domain])
        .any(|d| DISPOSABLE.contains(d))
}

/// The part of a host name that somebody owns, good enough to tell providers apart.
pub(crate) fn owner(host: &str) -> String {
    let labels: Vec<&str> = host.trim_end_matches('.').rsplit('.').take(2).collect();
    labels
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join(".")
        .to_lowercase()
}

/// `muster-koeln.de` and `muster.de`, `kanzlei-muster.de` and `kanzlei-muster.com`.
pub(crate) fn related(host: &str, domain: &str) -> bool {
    let (a, b) = (owner(host), owner(domain));
    let label = |d: &str| d.split('.').next().unwrap_or_default().to_owned();
    let (x, y) = (label(&a), label(&b));
    a == b || x == y || (x.len().min(y.len()) > 3 && (x.starts_with(&y) || y.starts_with(&x)))
}

/// Domain part in ASCII. `None` for what is not a public domain name.
pub(crate) fn domain(text: &str) -> Option<String> {
    let text = text
        .trim()
        .trim_end_matches(['.', '/', '?'])
        .trim_start_matches('@');
    let text = text.split_once("://").map_or(text, |(_, rest)| rest);
    let host = text.split(['/', '?', '#']).next()?;
    let host = Url::parse(&format!("http://{host}/"))
        .ok()?
        .host_str()?
        .to_owned();
    let host = host.strip_prefix("www.").unwrap_or(&host);
    let tld = host.rsplit_once('.')?.1;
    let named = host.len() <= 253
        && !text.contains([':', '@'])
        && tld.len() > 1
        && tld.starts_with(|c: char| c.is_ascii_alphabetic())
        && host
            .split('.')
            .all(|l| (1..=63).contains(&l.len()) && !l.starts_with('-'))
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.');
    named.then(|| host.to_owned())
}

/// `local@domain` in lower case when it is safe and sensible to ask a server for it.
pub(crate) fn valid(address: &str) -> Option<(String, String)> {
    let (local, host) = address.trim().rsplit_once('@')?;
    let local = local.to_ascii_lowercase();
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"!#$%&'*+-/=?^_`{|}~.".contains(&b);
    let dots = local.starts_with('.') || local.ends_with('.') || local.contains("..");
    let fine = (1..=64).contains(&local.len()) && local.bytes().all(plain) && !dots;
    fine.then_some((local, domain(host)?))
}

/// Lower-case ASCII letters and hyphens. German names lose their umlauts in one of two ways.
fn fold(name: &str, german: bool) -> String {
    let mut out = String::new();
    for c in name.chars().flat_map(char::to_lowercase) {
        let plain = match c {
            'ä' if german => "ae",
            'ö' if german => "oe",
            'ü' if german => "ue",
            'ß' => "ss",
            'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ą' => "a",
            'æ' => "ae",
            'ç' | 'ć' | 'č' => "c",
            'ď' | 'đ' => "d",
            'è' | 'é' | 'ê' | 'ë' | 'ę' | 'ě' => "e",
            'ğ' => "g",
            'ì' | 'í' | 'î' | 'ï' | 'ı' => "i",
            'ł' => "l",
            'ñ' | 'ń' | 'ň' => "n",
            'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ő' => "o",
            'œ' => "oe",
            'ř' => "r",
            'ś' | 'š' | 'ş' | 'ș' => "s",
            'ť' | 'ț' | 'ţ' => "t",
            'ù' | 'ú' | 'û' | 'ü' | 'ů' | 'ű' => "u",
            'ý' | 'ÿ' => "y",
            'ź' | 'ż' | 'ž' => "z",
            'a'..='z' | '-' => {
                out.push(c);
                continue;
            }
            _ => "",
        };
        out.push_str(plain);
    }
    out
}

/// First and last names a mailbox may be made of, the likeliest first.
fn spellings(name: &str) -> Vec<(String, String)> {
    let words: Vec<&str> = name
        .split_whitespace()
        .filter(|w| !w.ends_with('.'))
        .collect();
    let (Some(first), Some(last)) = (words.first(), words.last()) else {
        return Vec::new();
    };
    if words.len() < 2 {
        return Vec::new();
    }
    // `von Berg` writes itself vonberg, von-berg or berg.
    let from = words[1..words.len() - 1]
        .iter()
        .position(|w| w.starts_with(char::is_lowercase))
        .map_or(words.len() - 1, |i| i + 1);
    let mut lasts = vec![
        words[from..].concat(),
        words[from..].join("-"),
        (*last).to_owned(),
    ];
    lasts.push(last.replace('-', ""));
    lasts.extend(last.split('-').next().map(str::to_owned));
    let short = first.split('-').next().unwrap_or(first).to_owned();
    let firsts = [(*first).to_owned(), first.replace('-', ""), short];
    let mut out = Vec::new();
    for german in [true, false] {
        for l in &lasts {
            for f in &firsts {
                let pair = (fold(f, german), fold(l, german));
                if !pair.0.is_empty() && !pair.1.is_empty() && !out.contains(&pair) {
                    out.push(pair);
                }
            }
        }
    }
    out
}

fn write(pattern: &str, (first, last): &(String, String)) -> String {
    let mut out = String::new();
    for c in pattern.chars() {
        match c {
            'F' => out.push_str(first),
            'L' => out.push_str(last),
            'f' => out.extend(first.chars().next()),
            'l' => out.extend(last.chars().next()),
            other => out.push(other),
        }
    }
    out
}

/// How `local` is made of `name`.
fn pattern(name: &str, local: &str) -> Option<&'static str> {
    let names = spellings(name);
    PATTERNS
        .into_iter()
        .find(|p| names.iter().any(|n| write(p, n) == local))
}

/// Every mailbox that would be `name`'s; `strict` leaves out those with one name only.
pub(crate) fn mailboxes(name: &str, strict: bool) -> HashSet<String> {
    let names = spellings(name);
    let patterns = PATTERNS
        .iter()
        .filter(|p| !strict || (p.len() > 1 && p.contains('L')));
    patterns
        .flat_map(|p| names.iter().map(|n| write(p, n)))
        .collect()
}

/// The patterns in use, most frequent first, and how many addresses follow each. An address
/// without a known owner still tells when it has the form `erika.mustermann` or `e.mustermann`.
pub(crate) fn habits<'a>(
    known: impl IntoIterator<Item = (Option<&'a str>, &'a str)>,
) -> Vec<(&'static str, usize)> {
    let mut count: Vec<(&'static str, usize)> = Vec::new();
    for (name, local) in known {
        let shape = || {
            let (first, last) = local.split_once('.')?;
            let person = last.len() > 2 && !last.contains('.') && !is_role(local);
            match first.len() {
                1 if person => Some("f.L"),
                3.. if person => Some("F.L"),
                _ => None,
            }
        };
        let Some(found) = name.and_then(|n| pattern(n, local)).or_else(shape) else {
            continue;
        };
        match count.iter_mut().find(|(p, _)| *p == found) {
            Some((_, n)) => *n += 1,
            None => count.push((found, 1)),
        }
    }
    count.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    count
}

/// Mailboxes `name` may have, the likeliest first, and how sure the first one is.
pub(crate) fn guesses(name: &str, habits: &[(&'static str, usize)]) -> (Vec<String>, f64) {
    let names = spellings(name);
    let mut out: Vec<String> = Vec::new();
    let known = habits.iter().map(|(p, _)| *p);
    for p in known.chain(PATTERNS) {
        if let Some(local) = names.first().map(|n| write(p, n))
            && !out.contains(&local)
        {
            out.push(local);
        }
    }
    let all: usize = habits.iter().map(|(_, n)| n).sum();
    // Measured on nine German firms that publish theirs: one known address foretells the next in
    // 96 of 100 cases, and without any the first pattern is right for six of the nine.
    let sure = match habits.first() {
        Some((_, n)) => 0.95 * (*n as f64) / (all as f64 + 0.15),
        None => 0.5,
    };
    (out, (sure * 100.0).round() / 100.0)
}

/// The mail servers of `domain`, best first; empty when it takes no mail.
async fn mail_servers(http: &dyn Fetcher, domain: &str) -> SondeResult<Vec<String>> {
    let mx = dns(http, domain, "MX").await?;
    let mut servers: Vec<(u16, String)> = mx
        .iter()
        .filter_map(|data| {
            let (rank, host) = data.split_once(' ')?;
            let host = host.trim_end_matches('.').to_lowercase();
            // A lone dot says that the domain takes no mail.
            (!host.is_empty()).then_some((rank.parse().ok()?, host))
        })
        .collect();
    servers.sort();
    if mx.is_empty() && !dns(http, domain, "A").await?.is_empty() {
        servers.push((0, domain.to_owned()));
    }
    Ok(servers.into_iter().map(|(_, host)| host).collect())
}

/// Over HTTPS, because the fetcher can do that. Two resolvers, as one may be out of reach.
async fn dns(http: &dyn Fetcher, name: &str, kind: &str) -> SondeResult<Vec<String>> {
    let mut last = SondeError::new(
        ErrorCode::DnsFailed,
        "the mail servers could not be looked up",
    );
    for resolver in [
        "https://cloudflare-dns.com/dns-query",
        "https://dns.google/resolve",
    ] {
        let url = Url::parse_with_params(resolver, [("name", name), ("type", kind)])
            .map_err(|_| SondeError::invalid("not a domain name"))?;
        let mut req = FetchRequest::new(url);
        req.profile = BrowserProfile::Raw;
        req.headers.push("accept", "application/dns-json");
        req.timeout_ms = 6_000;
        match web::json(http, req).await {
            // 0 is an answer, 3 says that there is no such name.
            Ok(answer) if matches!(answer["Status"].as_u64(), Some(0 | 3)) => {
                let number = if kind == "MX" { 15 } else { 1 };
                let rows = answer["Answer"].as_array().into_iter().flatten();
                let rows = rows.filter(|r| r["type"] == number);
                return Ok(rows.map(|r| web::text(r, "/data").to_owned()).collect());
            }
            Ok(_) => {}
            Err(e) => last = e,
        }
    }
    Err(last)
}

fn provider(server: &str) -> String {
    PROVIDERS
        .iter()
        .find(|(host, _)| server.ends_with(host) || server.contains(&format!(".{host}.")))
        .map_or_else(|| owner(server), |(_, name)| (*name).to_owned())
}

/// Answers `erika.mustermann@example.de` (does it take mail?) and
/// `Erika Mustermann@example.de` (what is the address?).
///
/// `email_status` is what the mail server said. It is asked without sending anything. Whether
/// one may write to the address is another matter, which no server answers.
pub async fn email(
    question: &str,
    http: &dyn Fetcher,
    guard: &dyn EgressGuard,
) -> SondeResult<SearchResponse> {
    let started = Instant::now();
    let record = answer(question, http, guard).await?;
    Ok(SearchResponse {
        query: question.to_owned(),
        results: crate::merged(vec![("email", vec![record])]),
        engines_used: vec!["email".into()],
        response_time_ms: started.elapsed().as_millis() as u64,
        ..SearchResponse::default()
    })
}

async fn answer(
    question: &str,
    http: &dyn Fetcher,
    guard: &dyn EgressGuard,
) -> SondeResult<Record> {
    let usage = || {
        SondeError::invalid("neither an email address nor a name at a domain").with_fix(
            "Pass erika@example.de, or a full name and a domain: Erika Mustermann@example.de.",
        )
    };
    if let Some((local, domain)) = valid(question) {
        return check(vec![local], &domain, None, http, guard).await;
    }
    let question = question.trim();
    let (name, host) = question
        .rsplit_once('@')
        .or_else(|| question.rsplit_once(char::is_whitespace))
        .ok_or_else(usage)?;
    let domain = domain(host).ok_or_else(usage)?;
    let name = names::name(name).ok_or_else(usage)?;
    if is_free(&domain) {
        return Err(
            SondeError::invalid("anyone can have a mailbox at this provider")
                .with_fix("Pass the domain of the person's company."),
        );
    }
    // A site that does not answer still leaves the usual patterns.
    let site = person::site(&domain, http).await.unwrap_or_default();
    let known = site
        .people
        .iter()
        .find(|p| p.is(&name) && p.email.is_some());
    if let Some(p) = known {
        let local = p.email.as_deref().and_then(valid).ok_or_else(usage)?;
        return check(
            vec![local.0],
            &local.1,
            Some((&name, 0.95, &p.url)),
            http,
            guard,
        )
        .await;
    }
    let domain = if site.mail_domain.is_empty() {
        domain
    } else {
        site.mail_domain.clone()
    };
    let (locals, sure) = guesses(&name, &site.habits());
    let locals = locals.into_iter().take(TRIES).collect();
    check(locals, &domain, Some((&name, sure, "")), http, guard).await
}

/// Which of `locals` takes mail. `owner` is the name behind them, how sure the first one
/// belongs to it, and the page that says so.
async fn check(
    mut locals: Vec<String>,
    domain: &str,
    owner: Option<(&str, f64, &str)>,
    http: &dyn Fetcher,
    guard: &dyn EgressGuard,
) -> SondeResult<Record> {
    let servers = mail_servers(http, domain).await?;
    let sure = owner.map_or(0.5, |(_, sure, _)| sure);
    let published = owner.is_some_and(|(.., page)| !page.is_empty());
    let guessed = owner.is_some() && !published;
    let (status, sure, why, pick) = if servers.is_empty() {
        ("invalid", 0.0, "The domain takes no mail.".to_owned(), 0)
    } else {
        // An address nobody has shows whether the server tells them apart.
        let nobody = format!("{}@{domain}", &sonde_proto::new_id("")[13..31]);
        let asked: Vec<String> = [nobody]
            .into_iter()
            .chain(locals.iter().map(|l| format!("{l}@{domain}")))
            .collect();
        let enough = |a: &[smtp::Answer]| a.last().is_some_and(|a| a.verdict != Verdict::Refused);
        match smtp::ask(guard, &servers, &asked, enough).await {
            Err(e) => {
                let fix = e.fix.map_or(String::new(), |f| format!(" {f}"));
                (
                    "unknown",
                    sure,
                    format!("Not checked: {}.{fix}", e.message),
                    0,
                )
            }
            Ok(answers) => {
                let reply = answers.last().map_or("", |a| a.reply.as_str());
                let tried = answers.len().saturating_sub(1);
                match (
                    answers.first().map(|a| a.verdict),
                    answers.last().map(|a| a.verdict),
                ) {
                    (Some(Verdict::Accepted), _) => (
                        "accept_all",
                        sure,
                        "The server takes every address, so it cannot tell.".to_owned(),
                        0,
                    ),
                    (Some(Verdict::Refused), Some(Verdict::Accepted)) => (
                        "valid",
                        if guessed { 0.9 } else { 0.98 },
                        format!("The server takes it and refuses an invented one: {reply}"),
                        tried - 1,
                    ),
                    (Some(Verdict::Refused), Some(Verdict::Refused)) if tried == locals.len() => {
                        let what = if guessed {
                            "none of the usual spellings"
                        } else {
                            "no such mailbox"
                        };
                        (
                            "invalid",
                            0.0,
                            format!("The server knows {what}: {reply}"),
                            0,
                        )
                    }
                    _ => (
                        "unknown",
                        sure,
                        format!("The server gave no clear answer: {reply}"),
                        0,
                    ),
                }
            }
        }
    };
    let local = locals.swap_remove(pick);
    let kind = match () {
        () if is_disposable(domain) => "disposable",
        () if is_free(domain) => "free",
        () if is_role(&local) => "role",
        () => "person",
    };
    let address = format!("{local}@{domain}");
    let page = owner.map(|o| o.2).filter(|url| !url.is_empty());
    let source = if published { "published" } else { "pattern" };
    Ok(Record {
        topic: SearchTopic::Person,
        title: owner.map_or(&*address, |(name, ..)| name).to_owned(),
        url: page.map_or_else(|| format!("mailto:{address}"), str::to_owned),
        text: why,
        fields: web::fields([
            ("email", address.into()),
            ("email_status", status.into()),
            ("email_source", owner.map(|_| source).into()),
            ("email_confidence", sure.into()),
            ("email_kind", kind.into()),
            ("mail_provider", servers.first().map(|s| provider(s)).into()),
        ]),
        ..Record::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn a_company_writes_every_name_the_same_way() {
        for (name, local, written) in [
            ("Jörg Müller", "joerg.mueller", Some("F.L")),
            ("Jörg Müller", "j.muller", Some("f.L")),
            ("Anna-Lena Groß", "grossa", Some("Lf")),
            ("Kim van der Berg", "k.vanderberg", Some("f.L")),
            ("Kim Meier-Lang", "kim_meier", Some("F_L")),
            ("Kim Q. Meier", "meier", Some("L")),
            ("Kim Meier", "info", None),
        ] {
            assert_eq!(pattern(name, local), written, "{name} {local}");
        }
        let known = [
            (Some("Kim Meier"), "kmeier"),
            (None, "a.schulz"),
            (None, "b.vogt"),
            (None, "info"),
        ];
        let habits = habits(known);
        assert_eq!(habits, [("f.L", 2), ("fL", 1)]);
        let (locals, sure) = guesses("Jörg Müller", &habits);
        assert_eq!(locals[..3], ["j.mueller", "jmueller", "joerg.mueller"]);
        assert!((0.5..0.7).contains(&sure));
    }

    #[test]
    fn addresses_and_what_kind_they_are() {
        let split = |a: &str| valid(a).map(|(l, d)| format!("{l} {d}"));
        assert_eq!(
            split(" Kim@Mail.Example.de ").as_deref(),
            Some("kim mail.example.de")
        );
        assert_eq!(
            split("kim@müller.example").as_deref(),
            Some("kim xn--mller-kva.example")
        );
        for bad in [
            "kim",
            "@example.de",
            "a..b@example.de",
            "a b@example.de",
            "a@localhost",
            "a@127.0.0.1",
            "a@example.de:25",
            "a>\r\nDATA@example.de",
            "a@b@example.de",
            "a@-x.de",
        ] {
            assert_eq!(valid(bad), None, "{bad}");
        }
        assert!(is_role("info") && is_role("info-bonn") && !is_role("kim.meier"));
        assert!(is_disposable("mailinator.com") && is_disposable("x.mailinator.com"));
        assert!(!is_disposable("example.de") && is_free("web.de") && !is_free("eb.de"));
        assert!(
            related("meier-partner.com", "meier-partner.de") && !related("studio.de", "meier.de")
        );
        assert_eq!(
            provider("example-de.mail.protection.outlook.com"),
            "Microsoft 365"
        );
        assert_eq!(provider("mx.example.net"), "example.net");
    }

    proptest! {
        #[test]
        fn nothing_valid_can_end_the_command(address in "\\PC{0,20}@\\PC{0,20}", tail in "[\r\n<> ]") {
            for a in [address.clone(), format!("a{tail}b@example.de"), format!("a@exam{tail}ple.de")] {
                if let Some((local, domain)) = valid(&a) {
                    let command = local + &domain;
                    prop_assert!(!command.contains(['<', '>', '\r', '\n', ' ', '@']));
                }
            }
        }

        #[test]
        fn every_guess_is_an_address_of_that_name(first in "[A-ZÄÖÜ][a-zäöüß]{1,9}", last in "[A-ZÄÖÜ][a-zäöüß]{1,9}") {
            let name = format!("{first} {last}");
            for local in guesses(&name, &[]).0 {
                prop_assert!(pattern(&name, &local).is_some());
                let address = format!("{local}@example.de");
                prop_assert!(valid(&address).is_some());
            }
        }
    }
}
