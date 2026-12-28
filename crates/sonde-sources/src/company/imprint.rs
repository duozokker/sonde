//! The company behind a website, from the imprint that German, Austrian and Swiss law makes
//! every business publish. The labels and the rules for register numbers, courts and names
//! follow german-impressum-extractor (MIT, Copyright 2026 Lionel Machire).

use super::{
    Ask, FetchRequest, Value, accepting, api, ask, company, decoded, gleif, json, legal_form, re,
    send, visible,
};
use regex::Regex;
use sonde_proto::{
    ErrorCode, Fetcher, Record, SearchRequest, SearchTopic, SondeError, SondeResult, Source, Url,
    async_trait,
};
use std::{sync::LazyLock, time::Duration};
use tokio::time::timeout;

pub(super) struct Imprint;

macro_rules! patterns {
    ($($name:ident = $pattern:expr;)*) => {
        $(static $name: LazyLock<Regex> = LazyLock::new(|| re($pattern));)*
    };
}

patterns! {
    LINK = r#"(?is)<a\b[^>]*?href\s*=\s*["']([^"']+)["'][^>]*>(.*?)</a>"#;
    NAMED = r"(?i)impressum|imprint|legal[\s_-]*(?:notice|info)|mentions[\s_-]*l[ée]gales|anbieterkennzeichnung";
    TAG = r"(?s)<[^>]*>";
    HEADING = r"(?i)^(?:impressum|imprint|legal notice|anbieter|angaben gem|information(?:en)? (?:gem|nach)|(?:diensteanbieter|herausgeber|medieninhaber|verantwortlich|betreiber)\b)";
    TOWN = r"(?:^|[\s,|·•–-])((?:[A-Z]{1,2}[- ]{1,3})?)(\d{4,5}) ([\p{Lu}][\p{L}.\-/() ]{1,40})";
    STREET = r"^(?:[\p{L}\d][\p{L}\d.,'’\-/& ]*\s\d+\s?[a-zA-Z]?(?:\s?[-–/+]\s?\d+\s?[a-zA-Z]?)?|[A-Z] ?\d{1,2}[, ]+\d{1,2}(?:\s?[-–]\s?\d+)?)$";
    REGISTER = r"\b(HR ?[AB]|GnR|GenReg|PR|VR|GsR)(?:[-\s.:]|Nr\.?|Nummer|\((?:beim )?(?:Amtsgericht|AG) [^)\n]{2,30}\)){0,6}\s*(\d{1,3} \d{3,4}\b|\d{1,6}(?: [A-Z]\b)?)";
    AUSTRIAN = r"\b(?:FN|Firmenbuch(?:nummer|-?Nr\.?)?)[\s:]*(?:FN\s*)?(\d{2,6} ?[a-z])\b";
    COURT = r"(?:Amtsgerichts?|Registergericht:?|\bAG|(?:Handels|Landes)gericht)[ :]+(?:Amtsgericht )?([\p{Lu}][\p{L}.\-]+(?: (?:am|an der|im|a\.|i\.|\(?[\p{Lu}])[\p{L}.)]*)*)";
    VAT = r"\b(DE ?\d(?:[ .]?\d){8}|ATU ?\d(?: ?\d){7}|CHE[- ]?\d{3}[. ]?\d{3}[. ]?\d{3})\b";
    PHONE = r"(?i)(?:tel(?:efon)?|fon|phone|telephone)\b[^\d+(\n]{0,20}\n?\s*((?:\+|\(?0)[\d ()/.–-]{5,24}\d)";
    EMAIL = r"(?i)[a-z0-9][a-z0-9._%+-]{0,63}@(?:[\p{L}\p{N}-]+\.)+\p{L}{2,24}";
    AT = r"(?i)\s*[\[({<]\s*(?:at|ät|@)\s*[\])}>]\s*";
    DOT = r"(?i)\s*[\[({<]\s*(?:dot|punkt)\s*[\])}>]\s*";
    HIDDEN_MAIL = r#"data-cfemail="([0-9a-f]+)"[^>]*>[^<]*"#;
    BOSS = r"(?i)(gesch[äa]e?ftsf[üu]e?hr\p{L}*|vorst[äa]nd\p{L}*|vertreten durch\p{L}*|vertretungsberechtigt\p{L}*|inhaber(?:in)?|managing directors?|board of directors|management board|ceo\b|pers[öo]e?nlich haftende\p{L}* gesellschafter\p{L}*|partner(?:in|innen)?:)\s*(?:gesellschafter\p{L}*|(?:die |den )?gesch[äa]e?ftsf[üu]e?hrer\p{L}*|(?:die |den )?vorstand)?";
    NOT_BOSS = r"(?i)aufsichtsrat|supervisory|verantwortlich|redaktion|kammer|haftung";
    PERSON = r"^(?:[\p{Lu}][\p{L}'’.\-]*|von|van|der|de|zu|den|di|da|al)(?: (?:[\p{Lu}][\p{L}'’.\-]*|von|van|der|de|zu|den|di|da|al)){1,4}$";
    TITLE = r"(?i)^(?:(?:diplom-\p{L}+|frau|herrn?|mr\.?|ms\.?|mrs\.?|dres|dr\.?(?:[- ]?ing\.?)?|prof\.?|h\.? ?c\.?|mult\.?|dipl\.?[- ]?\p{L}+\.?(?: ?\([^)]*\))?|mag\.?(?: ?\([^)]*\))?|rer\.?|nat\.?|pol\.?|jur\.?|med\.?|dent\.?|oec\.?|m\.?a\.?|mba|ll\.? ?m\.?|ing\.?|stb\.?|wp\.?|ra(?:in)?\.?|(?:steuerberater|rechtsanw[aä]lt|wirtschaftspr[uü]fer)(?:in)?)[\s/,]+)+";
    ROLE = r"(?i)[\s,]+(?:steuerberater|rechtsanw[aä]lt|wirtschaftspr[uü]fer)(?:in)?$";
    REFRESH = r#"(?i)<meta[^>]+http-equiv\s*=\s*["']?refresh[^>]*?url\s*=\s*['"]?([^"'>\s]+)"#;
    JSON_LD = r#"(?is)<script[^>]+application/ld\+json[^>]*>(.*?)</script>"#;
}

/// Words that a name of a person never has, but a line after "Vertreten durch" might.
const NO_NAME: [&str; 19] = [
    "telefon",
    "kontakt",
    "registergericht",
    "amtsgericht",
    "handelsregister",
    "sitz",
    "gmbh",
    "gesellschaft",
    "deutschland",
    "straße",
    "umsatzsteuer",
    "steuerberaterkammer",
    "impressum",
    "datenschutz",
    "e-mail",
    "geschäftsführ",
    "partner",
    "behörde",
    "bedingungen",
];

/// ISO 7064 MOD 11,10, the check digit of German VAT numbers.
fn german_vat(digits: &str) -> bool {
    let digits: Vec<u32> = digits.chars().filter_map(|c| c.to_digit(10)).collect();
    let [first @ .., check] = &*digits else {
        return false;
    };
    let product = first.iter().fold(10, |product, d| {
        let sum = (d + product) % 10;
        (if sum == 0 { 10 } else { sum }) * 2 % 11
    });
    digits.len() == 9 && (11 - product) % 10 == *check
}

fn vat(text: &str) -> Option<String> {
    VAT.find_iter(text).find_map(|m| {
        // The start of an IBAN or a waste register number.
        if text[m.end()..]
            .trim_start()
            .starts_with(|c: char| c.is_ascii_digit())
        {
            return None;
        }
        let id: String = m
            .as_str()
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .collect();
        (!id.starts_with("DE") || german_vat(&id[2..])).then_some(id)
    })
}

/// The section of the German register that a legal form belongs to.
fn section(form: &str) -> &'static str {
    match form {
        f if f.contains("KGaA") => "HRB",
        f if ["KG", "OHG", "K."].iter().any(|k| f.contains(k)) => "HRA",
        f if f.contains("mbB") || f.starts_with("Part") => "PR",
        "eG" => "GnR",
        "e.V." => "VR",
        _ => "HRB",
    }
}

/// "Amtsgericht Musterstadt HRB 123", the first in the right section: the others belong to
/// partners.
fn register(text: &str, form: &str) -> Option<String> {
    let court = |at: usize| {
        let start = text[..at]
            .char_indices()
            .rev()
            .nth(90)
            .map_or(0, |(i, _)| i);
        let end = text[at..]
            .char_indices()
            .nth(90)
            .map_or(text.len(), |(i, _)| at + i);
        let near = COURT
            .captures_iter(&text[start..end])
            .filter_map(|c| c.get(1));
        near.min_by_key(|m| (start + m.start()).abs_diff(at))
            // "Stuttgart HRA 1" and "Ansbach - HRB 1"
            .and_then(|m| m.as_str().split(" HR").next())
            .map(|court| court.trim().to_owned())
    };
    let kind = |c: &regex::Captures| c[1].replace(' ', "").replace("GenReg", "GnR");
    let fits = REGISTER
        .captures_iter(text)
        .find(|c| kind(c) == section(form));
    if let Some(c) = fits.or_else(|| REGISTER.captures(text)) {
        let number = format!(
            "{} {}",
            kind(&c),
            // "61 755", but "6089 B" keeps its letter.
            if c[2].ends_with(|l: char| l.is_ascii_digit()) {
                c[2].replace(' ', "")
            } else {
                c[2].to_owned()
            }
        );
        return Some(match court(c.get(0)?.start()) {
            Some(court) => format!("Amtsgericht {court} {number}"),
            None => number,
        });
    }
    AUSTRIAN
        .captures(text)
        .map(|c| format!("FN {}", c[1].replace(' ', "")))
}

fn person(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let raw = raw
        .strip_suffix(" und")
        .or(raw.strip_suffix(" and"))
        .unwrap_or(raw);
    // The dagger marks the dead.
    let raw = Some(raw).filter(|r| !r.contains('†'))?;
    let raw = raw
        .split(['(', '|'])
        .next()?
        .trim_matches(|c: char| !c.is_alphanumeric() && c != '.');
    let name = TITLE.replace(raw, "");
    let name = ROLE.replace(&name, "");
    let name = name.trim().trim_end_matches('.');
    let lower = name.to_lowercase();
    let fits = PERSON.is_match(name)
        && legal_form(name).is_none()
        && !NO_NAME.iter().any(|w| lower.contains(w))
        // Degrees: "MBA LL.M."
        && name.split(' ').all(|w| w.contains(char::is_lowercase) || w.ends_with('.') && w.chars().count() == 2)
        // The end of a sentence.
        && !name.split(' ').any(|w| w.ends_with('.') && w.chars().count() > 5)
        && !name.split(' ').any(|w| ["MSc", "BSc"].contains(&w))
        && !BOSS.is_match(name);
    fits.then(|| name.to_owned())
}

/// The people named after "Geschäftsführer", "Vertreten durch" and the like, on the same
/// line or on the lines below it.
fn managers(lines: &[&str]) -> Vec<String> {
    static AND: LazyLock<Regex> = LazyLock::new(|| re(r"[,;·/&]| und | and | sowie "));
    let mut found: Vec<String> = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let Some(label) = BOSS
            .find_iter(line)
            .last()
            .filter(|_| !NOT_BOSS.is_match(line))
        else {
            continue;
        };
        let rest = line[label.end()..].trim_start_matches(|c: char| !c.is_alphanumeric());
        // "Geschäftsführer der Muster GmbH: Erika Muster"
        let rest = rest.rsplit_once(": ").map_or(rest, |(_, names)| names);
        let mut add = |text: &str| {
            let names: Vec<_> = AND.split(text).filter_map(person).collect();
            let any = !names.is_empty();
            for name in names {
                if !found.contains(&name) {
                    found.push(name);
                }
            }
            any
        };
        if !add(rest) && rest.split_whitespace().count() < 4 {
            let mut below = lines[i + 1..]
                .iter()
                .take(12)
                .skip_while(|l| legal_form(l).is_some());
            while below.next().is_some_and(|l| add(l)) {}
        }
    }
    found
}

struct Address {
    line: usize,
    street: String,
    code: String,
    city: String,
    country: &'static str,
    /// What stands before the street on the same line.
    before: String,
}

fn address(lines: &[&str], at: usize) -> Option<Address> {
    let c = TOWN.captures(lines[at])?;
    let whole = c.get(0)?;
    let before = lines[at][..whole.start()].trim_end_matches(|c: char| !c.is_alphanumeric());
    let city = c[3].split(" - ").next()?.split([',', '/', '(']).next()?;
    let end = [
        " Tel",
        " Deutschland",
        " Germany",
        " Österreich",
        " Austria",
        " Schweiz",
        " Switzerland",
    ];
    let city = end
        .iter()
        .fold(city, |city, end| city.split(end).next().unwrap_or(city));
    let city = city.trim().to_owned();
    let parts: Vec<_> = before
        .split([',', '|', '·', '•'])
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    let (line, street, before) = match parts.split_last() {
        Some((street, rest)) if STREET.is_match(street) => (at, *street, rest.join(", ")),
        _ => {
            // A district or a floor may stand between.
            let line = (at.saturating_sub(3)..at)
                .rev()
                .find(|&i| STREET.is_match(lines[i]) && lines[i].contains(char::is_alphabetic))?;
            (line, lines[line], String::new())
        }
    };
    let country = match (c[1].trim_end_matches(['-', ' ']), c[2].len()) {
        ("A" | "AT", _) => "AT",
        ("CH", _) => "CH",
        (_, 5) => "DE",
        _ => "",
    };
    Some(Address {
        line,
        street: street.to_owned(),
        code: c[2].to_owned(),
        city,
        country,
        before,
    })
}

pub(super) fn parse(html: &str, page: &Url) -> Option<Record> {
    let html = HIDDEN_MAIL.replace_all(html, |c: &regex::Captures| format!(">{}", unhidden(&c[1])));
    let text = visible(&html);
    let lines: Vec<&str> = text.lines().collect();
    // Menus and footers carry the word as well, so the address after the heading decides.
    let headings: Vec<usize> = (0..lines.len())
        .filter(|&i| HEADING.is_match(lines[i]))
        .collect();
    let near = |i: usize| (i..lines.len().min(i + 14)).find_map(|at| address(&lines, at));
    let found = headings.iter().find_map(|&i| near(i));
    let found = found.or_else(|| (0..lines.len()).find_map(|at| address(&lines, at)))?;

    let tidy = |line: &str| {
        let line = line.rsplit(": ").next().unwrap_or(line);
        // "Muster GmbH, eingetragen im Handelsregister ..."
        let end = legal_form(line).and_then(|f| line.rfind(f).map(|i| i + f.len()));
        line[..end.unwrap_or(line.len())].trim().to_owned()
    };
    let above = &lines[found.line.saturating_sub(6)..found.line];
    // "Steuerberaterin" on a line of its own is what she does, not who she is.
    let title = |l: &str| TITLE.replace(&format!("{l} "), "").is_empty();
    let fits = |l: &&str| {
        l.chars().count() < 120 && !HEADING.is_match(l) && !title(l) && !l.contains('@')
            || l.contains(": ")
    };
    let name = [&*found.before]
        .into_iter()
        .chain(above.iter().rev().copied())
        .filter(|l| !l.is_empty())
        .find(|l| legal_form(l).is_some() && l.chars().count() < 160)
        .or_else(|| Some(&*found.before).filter(|b| !b.is_empty()))
        .or_else(|| above.iter().rev().copied().find(fits))
        .map(tidy)?;
    let start = lines[..found.line]
        .iter()
        .rposition(|l| l.contains(&name))
        .unwrap_or(found.line);

    let after = lines[start..].join("\n");
    let mail = DOT
        .replace_all(&AT.replace_all(&after, "@"), ".")
        .into_owned();
    // Its own address before one of an authority or an agency.
    let own = page.domain().unwrap_or_default().trim_start_matches("www.");
    let own = own.split('.').next().unwrap_or_default();
    let email = EMAIL
        .find_iter(&mail)
        .find(|m| {
            m.as_str()
                .split('@')
                .next_back()
                .is_some_and(|d| d.contains(own))
        })
        .or_else(|| EMAIL.find(&mail).filter(|m| m.start() < 600))
        .map(|m| m.as_str().to_lowercase());
    let vat_id = vat(&text);
    let country = match (found.country, vat_id.as_deref().and_then(|v| v.get(..2))) {
        ("", Some("AT")) => "AT",
        ("", Some("CH")) => "CH",
        ("", _) => match page.domain().and_then(|d| d.rsplit('.').next()) {
            Some("at") => "AT",
            Some("ch") => "CH",
            _ => "",
        },
        (country, _) => country,
    };
    let form = legal_form(&name).unwrap_or_default();
    let register = match &vat_id {
        Some(uid) if country == "CH" => Some(uid.clone()),
        _ => register(&after, form).or_else(|| register(&text, form)),
    };
    let origin = page.origin().ascii_serialization();
    let mut record = company(
        &name,
        page.as_str(),
        &[
            ("website", origin.into()),
            ("legal_form", legal_form(&name).into()),
            ("address", found.street.into()),
            ("postal_code", found.code.into()),
            ("city", found.city.into()),
            ("country", country.into()),
            (
                "phone",
                PHONE.captures(&after).map(|c| c[1].to_owned()).into(),
            ),
            ("email", email.into()),
            ("register", register.into()),
            ("vat_id", vat_id.into()),
            ("managers", managers(&lines[start..]).into()),
        ],
    );
    record.text = lines[found.line.saturating_sub(2)..].join("\n\n");
    Some(record)
}

/// Cloudflare's address protection: every byte XORed with the first.
fn unhidden(code: &str) -> String {
    let byte = |i: usize| {
        code.get(i..i + 2)
            .and_then(|b| u8::from_str_radix(b, 16).ok())
    };
    let bytes: Vec<u8> = (0..code.len()).step_by(2).filter_map(byte).collect();
    let key = bytes.first().copied().unwrap_or_default();
    bytes.iter().skip(1).map(|b| char::from(b ^ key)).collect()
}

/// Links called "Impressum" first, then those that only lead to something like it.
fn links(html: &str, home: &Url) -> Vec<Url> {
    let mut found: Vec<(bool, Url)> = LINK
        .captures_iter(html)
        .filter_map(|c| {
            let label = decoded(&TAG.replace_all(&c[2], ""));
            let label = label.trim();
            let url = home.join(&decoded(&c[1])).ok()?;
            let web = matches!(url.scheme(), "http" | "https");
            let named = NAMED.is_match(label) || NAMED.is_match(url.path());
            (web && named).then(|| {
                (
                    NAMED.find(label).is_none_or(|m| m.len() != label.len()),
                    url,
                )
            })
        })
        .collect();
    found.sort_by_key(|(inexact, _)| *inexact);
    let mut urls: Vec<Url> = found.into_iter().map(|(_, url)| url).collect();
    urls.dedup();
    urls.truncate(2);
    for path in ["/impressum", "/imprint", "/impressum.html"] {
        urls.extend(home.join(path).ok().filter(|u| !urls.contains(u)));
    }
    urls
}

async fn page(http: &dyn Fetcher, url: Url) -> SondeResult<(Url, String)> {
    let ask = |mut req: FetchRequest| {
        req.timeout_ms = 6_000;
        req.headers.push("accept-language", "de,en;q=0.5");
        send(http, req)
    };
    let got = match ask(FetchRequest::new(url.clone())).await {
        // Some hosts turn browsers from a data centre away, but not a client that says what it is.
        Err(e) if e.code == ErrorCode::UpstreamFailed => ask(accepting(url, "text/html")).await?,
        got => got?,
    };
    Ok((
        got.final_url,
        String::from_utf8_lossy(&got.body).into_owned(),
    ))
}

/// The home page, also of a site that has no certificate or only answers with "www.".
async fn front(http: &dyn Fetcher, site: &Url) -> SondeResult<(Url, String)> {
    let domain = site.domain().unwrap_or_default();
    let mut got = page(http, site.clone()).await;
    for other in [
        format!("https://www.{domain}/"),
        format!("http://{domain}/"),
    ] {
        if got.is_err() && !other.contains("www.www.") {
            got = page(http, super::link(&other)?).await.or(got);
        }
    }
    let (home, html) = got?;
    match REFRESH.captures(&html).map(|c| home.join(&decoded(&c[1]))) {
        Some(Ok(next)) if next != home => page(http, next).await,
        _ => Ok((home, html)),
    }
}

/// What a page says about its owner in schema.org terms: a site drawn by scripts often has
/// no other text.
fn structured(html: &str, home: &Url) -> Option<Record> {
    fn owner(value: &Value) -> Option<&Value> {
        let firm = value["name"].is_string()
            && value["address"]["streetAddress"].is_string()
            && value["@type"] != "Place";
        match value {
            _ if firm => Some(value),
            Value::Object(o) => o.values().find_map(owner),
            Value::Array(a) => a.iter().find_map(owner),
            _ => None,
        }
    }
    let blocks: Vec<Value> = JSON_LD
        .captures_iter(html)
        .filter_map(|c| serde_json::from_str(&c[1]).ok())
        .collect();
    let firm = blocks.iter().find_map(owner)?;
    let text = |pointer| decoded(super::str_at(firm, pointer));
    let name = text("/name");
    Some(company(
        &name,
        home.as_str(),
        &[
            ("website", home.origin().ascii_serialization().into()),
            ("legal_form", legal_form(&name).into()),
            ("address", text("/address/streetAddress").into()),
            ("postal_code", text("/address/postalCode").into()),
            ("city", text("/address/addressLocality").into()),
            ("country", text("/address/addressCountry").into()),
            ("phone", text("/telephone").into()),
            ("email", text("/email").into()),
            ("vat_id", vat(&text("/vatID")).into()),
        ],
    ))
}

/// Asks the EU's VAT register and the legal entity register about what the page claims.
async fn verify(http: &dyn Fetcher, record: &mut Record) {
    let field = |name: &str| {
        record
            .fields
            .get(name)
            .and_then(Value::as_str)
            .unwrap_or_default()
    };
    let vat_id = field("vat_id").to_owned();
    let vies = async {
        let (country, number) = vat_id.split_at_checked(2).filter(|(c, _)| *c != "CH")?;
        let url = format!(
            "https://ec.europa.eu/taxation_customs/vies/rest-api/ms/{country}/vat/{number}"
        );
        json(http, api(Url::parse(&url).ok()?)).await.ok()?["isValid"].as_bool()
    };
    let patience = Duration::from_secs(5);
    let known = gleif::by_register(http, &record.title, field("register"));
    let (vies, known) = tokio::join!(timeout(patience, vies), timeout(patience, known));
    let mut by: Vec<Value> = Vec::new();
    if vies == Ok(Some(true)) {
        by.push("vies".into());
    }
    if let Ok(Some(known)) = known {
        // The registered name, which a page may abbreviate.
        record.title = known.title;
        for name in ["lei", "legal_form"] {
            if let Some(value) = known.fields.get(name) {
                record.fields.insert(name.into(), value.clone());
            }
        }
        by.push("gleif".into());
    }
    if !by.is_empty() {
        record.fields.insert("verified_by".into(), by.into());
    }
}

#[async_trait]
impl Source for Imprint {
    fn name(&self) -> &'static str {
        "imprint"
    }
    fn topics(&self) -> &'static [SearchTopic] {
        &[SearchTopic::Company]
    }
    async fn find(&self, req: &SearchRequest, http: &dyn Fetcher) -> SondeResult<Vec<Record>> {
        let Ask::Site(site) = ask(req) else {
            return Ok(Vec::new());
        };
        // A home page that needs a browser may still have a plain imprint.
        let (home, html, mut failed) = match front(http, &site).await {
            Ok((home, html)) => (home, html, None),
            Err(e) => (site, String::new(), Some(e)),
        };
        for url in links(&html, &home) {
            match page(http, url).await {
                Ok((url, html)) => {
                    if let Some(mut record) = parse(&html, &url) {
                        verify(http, &mut record).await;
                        return Ok(vec![record]);
                    }
                }
                Err(e) if e.http_status() == 404 => {}
                Err(e) => failed = failed.or(Some(e)),
            }
        }
        let mut own = parse(&html, &home);
        // A footer address without any number of a register is a guess.
        own = own.filter(|r| r.fields.contains_key("register") || r.fields.contains_key("vat_id"));
        match (own.or_else(|| structured(&html, &home)), failed) {
            (None, Some(e)) => Err(e),
            (own, _) => Ok(own.into_iter().collect()),
        }
    }

    fn reads(&self, url: &Url) -> bool {
        NAMED.is_match(url.path())
    }
    async fn read(&self, url: &Url, http: &dyn Fetcher) -> SondeResult<Vec<Record>> {
        let (url, html) = page(http, url.clone()).await?;
        let mut record =
            parse(&html, &url).ok_or_else(|| SondeError::internal("no company on this page"))?;
        verify(http, &mut record).await;
        Ok(vec![record])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(html: &str) -> Record {
        parse(
            html,
            &Url::parse("https://www.muster.example/impressum").unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn reads_a_full_imprint() {
        let got = record(
            "<nav><a>Impressum</a><a>Karriere</a></nav><h1>Impressum</h1><p>Angaben gem&auml;&szlig; &sect; 5 DDG</p>\
<p>Muster &amp; S&ouml;hne GmbH &amp; Co. KG<br>Musterstra&szlig;e 12-14<br>D-68159 Mannheim</p>\
<p>Pers&ouml;nlich haftend: Muster Verwaltungs GmbH, Amtsgericht Mannheim HRB 999</p>\
<p>vertreten durch die Gesch&auml;ftsf&uuml;hrer: Dr. Erika Muster, Max von Beispiel (Vors.)</p>\
<p>Vorsitzender des Aufsichtsrats: Otto Rat</p><p>Tel.: +49 (0) 621 123-0<br>E-Mail: info [at] muster.example</p>\
<p>AG Mannheim, HRA 1234</p><p>IBAN: DE56 6539 0120 0010 0000 03</p><p>USt-IdNr.: DE 136 695 976</p>",
        );
        assert_eq!(got.title, "Muster & Söhne GmbH & Co. KG");
        assert_eq!(got.fields["register"], "Amtsgericht Mannheim HRA 1234");
        let f = &got.fields;
        assert_eq!(f["legal_form"], "GmbH & Co. KG");
        assert_eq!(
            (&f["address"], &f["postal_code"], &f["city"]),
            (
                &"Musterstraße 12-14".into(),
                &"68159".into(),
                &"Mannheim".into()
            )
        );
        assert_eq!(
            f["managers"],
            serde_json::json!(["Erika Muster", "Max von Beispiel"])
        );
        assert_eq!(f["vat_id"], "DE136695976");
        assert_eq!(f["email"], "info@muster.example");
        assert_eq!(f["phone"], "+49 (0) 621 123-0");
    }

    #[test]
    fn reads_an_adviser_who_works_alone_and_an_austrian_firm() {
        let got = record(
            "<h1>Impressum</h1><p>Erika Muster, Steuerberaterin</p><p>E 2 1-3, 68159 Mannheim</p>",
        );
        assert_eq!(got.title, "Erika Muster, Steuerberaterin");
        assert_eq!(got.fields["address"], "E 2 1-3");
        let got = record(
            "<h1>Impressum</h1><p>Muster Beratung GmbH</p><p>Musterweg 26</p><p>A-5452 Musterwerfen</p><p>Firmenbuchnummer: FN 123456 a<br>UID: ATU 12345678</p>",
        );
        assert_eq!(got.fields["country"], "AT");
        assert_eq!(got.fields["register"], "FN 123456a");
        assert_eq!(got.fields["vat_id"], "ATU12345678");
    }

    #[test]
    fn what_someone_does_is_not_a_name() {
        let got = record(
            "<title>Impressum | Muster</title><p>0331 60018249</p><p>Musterstraße 10 in 68165 Mannheim</p><h1>Impressum</h1><p>Dipl.-Kff. Erika Muster<br>Steuerberaterin<br>Musterstraße 10<br>68165 Mannheim</p>\
<p>Vertreten durch:<br>Max Beispiel, Wirtschaftsprüfer<br>Jo Probe Steuerberater<br>Weitere Partner</p>",
        );
        assert_eq!(got.title, "Dipl.-Kff. Erika Muster");
        let managers = serde_json::json!(["Max Beispiel", "Jo Probe"]);
        assert_eq!(got.fields["managers"], managers);
    }

    #[test]
    fn reads_what_a_scripted_page_says_about_its_owner() {
        let html = r#"<script type="application/ld+json">{"@graph":[{"@type":"WebSite","name":"Muster"},
{"@type":"AccountingService","name":"Muster &amp; Partner mbB","telephone":"+49621123","address":{"streetAddress":"Musterweg 1","postalCode":"68163","addressLocality":"Mannheim"}}]}</script><div id="root"></div>"#;
        let got = structured(html, &Url::parse("https://muster.example/").unwrap()).unwrap();
        assert_eq!(got.title, "Muster & Partner mbB");
        assert_eq!(got.fields["postal_code"], "68163");
        assert!(!got.fields.contains_key("email"));
    }

    #[test]
    fn the_link_called_imprint_wins() {
        let home = Url::parse("https://muster.example/").unwrap();
        let html = r#"<a href="/tools/impressum-generator">Impressum-Generator</a><a href="/recht"><b>Impressum</b></a>"#;
        assert_eq!(links(html, &home)[0].path(), "/recht");
        assert!(Imprint.reads(&home.join("/de/impressum/").unwrap()) && !Imprint.reads(&home));
    }

    #[test]
    fn numbers_that_only_look_like_vat_ids_do_not_count() {
        assert_eq!(vat("DE56 6539 0120 0010 0000 03"), None);
        assert_eq!(vat("DE 123456789"), None);
        assert_eq!(vat("DE136695976"), Some("DE136695976".into()));
    }
}
