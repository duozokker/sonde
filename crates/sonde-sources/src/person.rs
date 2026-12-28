//! The people a company names on its own website: imprint, team, about and contact pages in
//! German and English.

use crate::{
    email, embedded,
    names::{OFFICER, likely, name, officers, regex, role},
    page::{self, Page},
    web,
};
use futures_util::future::join_all;
use percent_encoding::{NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use regex::Regex;
use serde_json::Value;
use sonde_proto::{
    ErrorCode, Fetcher, Record, SearchRequest, SearchTopic, SondeError, SondeResult, Source, Url,
    async_trait,
};
use std::{collections::HashSet, sync::LazyLock};

/// Pages read after the front page, in two rounds: some teams are linked from "About us" only.
const PAGES: [usize; 2] = [6, 3];
/// The [`promise`] of a link to a team page.
const TEAM: usize = 14;
/// Lines below a name that may still be about that person.
const CARD: usize = 10;

pub(crate) struct Website;

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Person {
    pub name: String,
    pub role: Option<String>,
    pub email: Option<String>,
    pub phone: Option<String>,
    pub profile: Option<String>,
    /// The page that names them.
    pub url: String,
}

impl Person {
    pub fn is(&self, name: &str) -> bool {
        let plain = |n: &str| n.to_lowercase().replace('-', " ");
        plain(&self.name) == plain(name)
    }
}

#[derive(Debug, Default)]
pub(crate) struct Site {
    pub people: Vec<Person>,
    /// Every address of the company.
    pub emails: Vec<String>,
    /// Where its people get their mail, often not the domain of the website.
    pub mail_domain: String,
    /// The page that objects to advertising mail.
    pub objection: Option<String>,
    /// More pages look as if they named people than were read.
    pub cut: bool,
}

impl Site {
    pub fn habits(&self) -> Vec<(&'static str, usize)> {
        email::habits(self.emails.iter().map(|address| {
            let mut people = self.people.iter();
            let owner = people.find(|p| p.email.as_ref() == Some(address));
            (owner.map(|p| p.name.as_str()), local(address))
        }))
    }
}

/// [`name`], when the line has more to show for it than capital letters.
fn person(text: &str, addresses: &[String]) -> Option<String> {
    let mailbox = |name: &str| {
        let own = email::mailboxes(name, true);
        addresses.iter().any(|a| own.contains(local(a)))
    };
    name(text).filter(|n| likely(text, n) || mailbox(n))
}

/// The people on one page, in the order they appear.
fn people(page: &Page) -> Vec<Person> {
    let lines = &page.lines;
    let addresses: Vec<String> = lines.iter().flat_map(|l| l.emails()).collect();
    let is_name: Vec<_> = lines.iter().map(|l| person(&l.text, &addresses)).collect();
    let run = officers(lines).into_iter();
    let mut found: Vec<_> = run.map(|(at, n, label)| (at, n, Some(label))).collect();
    let officers = found.len();
    for (i, line) in lines.iter().enumerate() {
        let one = if let Some(name) = &is_name[i] {
            let own = line.text.split_once([',', '(', '|']);
            let below = || {
                (i + 1..lines.len().min(i + 4))
                    .take_while(|j| is_name[*j].is_none())
                    .find_map(|j| role(&lines[j].text))
            };
            // Above only when that line does not belong to the person before.
            let above = || {
                let free = i < 2 || (i.saturating_sub(3)..i).all(|j| is_name[j].is_none());
                let above = i.checked_sub(1).filter(|_| free)?;
                role(&lines[above].text)
            };
            let role = own.and_then(|(_, r)| role(r)).or_else(below).or_else(above);
            Some((name.clone(), role))
        } else {
            let mut marks = [" – ", " - ", " | ", ": "].iter();
            marks
                .find_map(|m| line.text.split_once(m))
                .and_then(|(a, b)| {
                    let both = |n, r| Some((person(n, &addresses)?, Some(role(r)?)));
                    both(a, b).or_else(|| both(b, a))
                })
        };
        // The label of an imprint says it best, unless the person's own line is as clear.
        let Some((name, role)) = one else { continue };
        match found[..officers].iter_mut().find(|(_, n, _)| *n == name) {
            Some((.., label)) if role.as_ref().is_some_and(|r| OFFICER.is_match(r)) => {
                *label = role
            }
            Some(_) => {}
            None => found.push((i, name, role)),
        }
    }
    found.sort_by_key(|(at, ..)| *at);
    let card = |(at, name, role): &(usize, String, Option<String>)| {
        let others = || found.iter().map(|(at, ..)| *at);
        let end = others().find(|s| s > at).unwrap_or(lines.len());
        // Several names on one line share what follows, so it is nobody's.
        let alone = others().filter(|s| s == at).count() == 1;
        let end = if alone { end.min(at + CARD) } else { *at };
        let card = || lines[*at..end].iter();
        let network =
            |h: &&String| h.contains("linkedin.com/in/") || h.contains("xing.com/profile/");
        Person {
            name: name.clone(),
            role: role.clone(),
            email: card()
                .flat_map(|l| l.emails())
                .find(|a| !email::is_role(local(a))),
            phone: card().flat_map(|l| l.phones()).next(),
            profile: card().flat_map(|l| &l.hrefs).find(network).cloned(),
            url: page.url.to_string(),
        }
    };
    let mut out: Vec<Person> = found.iter().map(card).collect();
    let stated = page
        .records
        .iter()
        .filter(|r| r.topic == SearchTopic::Person);
    out.extend(stated.filter_map(|r| {
        let text = |key: &str| Some(r.fields.get(key)?.as_str()?.to_owned());
        Some(Person {
            name: name(&r.title)?,
            role: text("role"),
            email: text("email").map(|e| e.to_lowercase()),
            phone: text("phone"),
            profile: text("profile_url"),
            url: page.url.to_string(),
        })
    }));
    // A name alone is a headline until something says it is a person, or the page is a list.
    let path = page.url.path().to_lowercase();
    let mut lists = [
        "team",
        "people",
        "mitarbeiter",
        "ansprechpartner",
        "leadership",
    ]
    .iter();
    let list = out.len() > 2 && lists.any(|w| path.contains(w));
    let own = |p: &Person| p.email.as_ref().is_some_and(|e| belongs(e, &p.name));
    out.retain(|p| list || p.role.is_some() || p.profile.is_some() || own(p));
    out
}

fn local(address: &str) -> &str {
    address.split('@').next().unwrap_or_default()
}

fn host(address: &str) -> &str {
    address.rsplit('@').next().unwrap_or_default()
}

fn belongs(address: &str, name: &str) -> bool {
    email::mailboxes(name, false).contains(local(address))
}

/// How likely a link leads to people. The words are the ones sites use in their menus.
fn promise(url: &Url, text: &str) -> usize {
    const WORDS: [(usize, &str); 6] = [
        (9, "impressum|imprint|legal notice|legal-notice"),
        (
            8,
            "team|mitarbeiter|ansprechpartner|our people|leadership|geschäftsführung|geschaeftsfuehrung",
        ),
        (7, "management|vorstand|anwälte|anwaelte"),
        (6, "menschen|über uns|ueber-uns|uber-uns|about"),
        (5, "kanzlei|wir über"),
        (4, "partner|berater|kontakt"),
    ];
    // Customers, applicants and articles are not staff, and files are not read.
    const NO: &str = "referenz|kunden|customer|testimonial|case|partnerprogramm|karriere|career|jobs|\
stellen|/blog|/news|aktuell|mandant|datenschutz|.pdf|.jpg|.png|.zip";
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let text = text.to_lowercase();
    let path = percent_decode_str(url.path()).decode_utf8_lossy();
    let path = path.to_lowercase();
    if NO.split('|').any(|w| path.contains(w)) {
        return 0;
    }
    let menu = |w: &str| path.contains(w) || (text.len() < 50 && text.contains(w));
    let best = WORDS.iter().find(|(_, words)| words.split('|').any(menu));
    let deep = path.matches('/').count().saturating_sub(2) + path.len() / 40;
    best.map_or(0, |(score, _)| (score * 2).saturating_sub(deep))
}

/// Reads the pages of `domain` that name people.
pub(crate) async fn site(domain: &str, http: &dyn Fetcher) -> SondeResult<Site> {
    let mut pages = vec![page::front(http, domain).await?];
    let home = pages[0].url.clone();
    let owner = |url: &Url| url.host_str().map(email::owner);
    let mut known: HashSet<String> = [key(&home)].into();
    let promising = |pages: &[Page]| {
        let links = pages.iter().flat_map(|p| &p.links);
        let mut next: Vec<(usize, Url)> = links
            .filter(|(url, _)| url.scheme().starts_with("http") && owner(url) == owner(&home))
            .map(|(url, text)| (promise(url, text), url.clone()))
            .filter(|(score, _)| *score > 0)
            .collect();
        next.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
        next
    };
    for limit in PAGES {
        let mut next = promising(&pages);
        if next.is_empty() && pages.len() == 1 {
            // A menu made by a script: try where most sites have them.
            let usual = ["impressum", "team", "ueber-uns", "about", "imprint"].iter();
            next = usual
                .filter_map(|path| Some((1, home.join(&format!("/{path}")).ok()?)))
                .collect();
        }
        let next = next.into_iter().filter(|(_, url)| known.insert(key(url)));
        let next: Vec<_> = next.take(limit).collect();
        let loaded = join_all(next.into_iter().map(|(_, url)| page::get(http, url))).await;
        pages.extend(loaded.into_iter().flatten());
    }
    let left = |(score, url): &(usize, Url)| *score >= TEAM && !known.contains(&key(url));
    let cut = promising(&pages).iter().any(left);
    Ok(Site {
        cut,
        ..gather(&pages, domain)
    })
}

fn key(url: &Url) -> String {
    embedded::host(url).to_owned() + url.path().trim_end_matches('/')
}

/// Everybody once, with what all pages together say.
fn gather(pages: &[Page], domain: &str) -> Site {
    static OBJECTION: LazyLock<Regex> = LazyLock::new(|| {
        regex(
            r"(?i)(?:werbung|werbe-?\s?e?-?mails?|informationsmaterial)[^.]{0,160}(?:widersprochen|widersprechen|untersagt)|(?:widersprochen|widersprechen|untersagt)[^.]{0,200}werbung",
        )
    });
    let mut all: Vec<String> = Vec::new();
    for address in pages.iter().flat_map(|p| &p.lines).flat_map(|l| l.emails()) {
        if !all.contains(&address) {
            all.push(address);
        }
    }
    // A domain is the company's when it is the website's, or when several of its addresses are
    // on the site. One stray address is the web designer's.
    let count = |h: &str, personal: bool| {
        let theirs = |a: &&String| host(a) == h && !(personal && email::is_role(local(a)));
        all.iter().filter(theirs).count()
    };
    let related = |h: &str| email::related(h, domain);
    let own = |h: &str| related(h) || count(h, false) > 1 || email::is_free(h) || all.len() == 1;
    let emails: Vec<String> = all.iter().filter(|a| own(host(a))).cloned().collect();
    // Where people have addresses, not only `info@`.
    let hosts = emails
        .iter()
        .map(|a| host(a))
        .filter(|h| !email::is_free(h));
    let mail = hosts.max_by_key(|h| (count(h, true), related(h), count(h, false)));
    let objects = |p: &&Page| p.lines.iter().any(|l| OBJECTION.is_match(&l.text));
    let mut site = Site {
        mail_domain: mail.unwrap_or(domain).to_owned(),
        objection: pages.iter().find(objects).map(|p| p.url.to_string()),
        emails,
        ..Site::default()
    };
    // Whoever only the front page names is often a customer who praises the company.
    let front = pages.first().map(people).unwrap_or_default();
    let mut all: Vec<Person> = pages.iter().skip(1).flat_map(people).collect();
    let own = |p: &Person| p.email.as_ref().is_some_and(|e| site.emails.contains(e));
    let alone = all.is_empty();
    all.extend(front.into_iter().filter(|p| alone || own(p)));
    for mut person in all {
        // The address with the person's name in it beats the one that stands closest.
        let mailboxes = email::mailboxes(&person.name, false);
        let own = |e: &&String| mailboxes.contains(local(e));
        if let Some(own) = site.emails.iter().find(own) {
            person.email = Some(own.clone());
        } else if person.email.as_ref().is_some_and(|e| own(&e)) {
            // Works elsewhere: the photographer, the web designer.
            continue;
        }
        // Not somebody else's, and not everybody's.
        let theirs = |p: &Person, e: &String| !p.is(&person.name) && p.email.as_ref() == Some(e);
        person.email = person.email.take().filter(|e| {
            site.emails.contains(e)
                && !email::is_role(local(e))
                && !site.people.iter().any(|p| theirs(p, e))
        });
        match site.people.iter_mut().find(|p| p.is(&person.name)) {
            Some(p) => {
                p.role = p.role.take().or(person.role);
                p.email = p.email.take().or(person.email);
                p.phone = p.phone.take().or(person.phone);
                p.profile = p.profile.take().or(person.profile);
            }
            None => site.people.push(person),
        }
    }
    site
}

/// `who runs example.de` is about `example.de`.
fn domain_in(query: &str) -> Option<String> {
    let mut words = query.split_whitespace().filter(|w| w.contains('.'));
    words.find_map(|w| {
        let w = w.trim_matches(|c: char| !c.is_alphanumeric());
        email::domain(host(w))
    })
}

#[async_trait]
impl Source for Website {
    fn name(&self) -> &'static str {
        "website"
    }
    fn topics(&self) -> &'static [SearchTopic] {
        &[SearchTopic::Person]
    }
    async fn find(&self, req: &SearchRequest, http: &dyn Fetcher) -> SondeResult<Vec<Record>> {
        let named = domain_in(web::domain(req).unwrap_or(&req.query));
        let domain = named.ok_or_else(|| {
            SondeError::invalid("no website in the question")
                .with_fix("Name the company's domain, e.g. `who runs example.de`.")
        })?;
        let site = site(&domain, http).await?;
        if site.people.is_empty() {
            let nobody = "no people on the pages that this site shows without scripts";
            return Err(SondeError::new(ErrorCode::NotFound, nobody)
                .with_fix("Scrape its imprint or team page with rendering on."));
        }
        Ok(records(&site, &domain, &req.query))
    }
}

fn records(site: &Site, domain: &str, query: &str) -> Vec<Record> {
    let habits = site.habits();
    let shared = site.emails.iter().find(|e| email::is_role(local(e)));
    let mut words = web::words(query);
    words.retain(|w| w.len() > 3);
    let record = |p: &Person| {
        // How sure it is that this is this person's mailbox. A shared one is not.
        let (address, source, sure) = match (&p.email, shared) {
            (Some(e), _) => {
                let sure = if belongs(e, &p.name) { 0.95 } else { 0.6 };
                (Some(e.clone()), "published", Some(sure))
            }
            (None, _) if !habits.is_empty() => {
                let (locals, sure) = email::guesses(&p.name, &habits);
                let address = locals.first().map(|l| format!("{l}@{}", site.mail_domain));
                (address, "pattern", Some(sure))
            }
            (None, Some(e)) => (Some(e.clone()), "shared", None),
            (None, None) => (None, "", None),
        };
        // Browsers scroll to it, and it tells the people of one page apart.
        let anchor = utf8_percent_encode(&p.name, NON_ALPHANUMERIC);
        Record {
            topic: SearchTopic::Person,
            title: p.name.clone(),
            url: format!("{}#:~:text={anchor}", p.url),
            text: p.role.clone().unwrap_or_default(),
            fields: web::fields([
                ("role", p.role.clone().into()),
                ("phone", p.phone.clone().into()),
                ("profile_url", p.profile.clone().into()),
                ("website", domain.into()),
                ("email", address.into()),
                ("email_source", source.into()),
                ("email_confidence", sure.map_or(Value::Null, Value::from)),
                ("objects_to_ads", site.objection.clone().into()),
            ]),
            cut: site.cut,
            ..Record::default()
        }
    };
    let mut ranked: Vec<Record> = site.people.iter().map(record).collect();
    ranked.sort_by_cached_key(|r| {
        let about = format!("{} {}", r.title, r.text).to_lowercase();
        let asked = words.iter().filter(|w| about.contains(*w)).count();
        let runs = OFFICER.is_match(&r.text) || about.contains("founder");
        std::cmp::Reverse(asked * 2 + usize::from(runs))
    });
    ranked
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOMAIN: &str = "example.de";

    fn read(path: &str, html: &str) -> Page {
        Page::new(
            html,
            Url::parse(&format!("https://{DOMAIN}{path}")).unwrap(),
        )
    }

    fn told(page: &Page) -> Vec<(String, String)> {
        let role = |p: Person| (p.name, p.role.unwrap_or_default());
        people(page).into_iter().map(role).collect()
    }

    #[test]
    fn officers_of_an_imprint() {
        for html in [
            "<p>Geschäftsführer: Dr. Erika Mustermann (Vorsitz), Dipl.-Kfm. Max Beispiel, LL.M.</p>",
            "<p>Vertreten durch die Geschäftsführer:<br>Erika Mustermann und Max Beispiel</p>",
            "<h3>Geschäftsführung</h3><p>ERIKA MUSTERMANN</p><p>Max Beispiel</p><p>HRB 1234</p>",
            "<p>Geschäftsführer</p><p>WP/StB Erika Mustermann</p><p>Steuerberaterin</p><p>WP·StB Max Beispiel</p><p>Gesetzliche Berufsbezeichnung</p>",
            "<p>Managing Directors</p><ul><li>Erika Mustermann</li><li>Max Beispiel</li></ul>",
        ] {
            let found = told(&read("/impressum", html));
            let names: Vec<_> = found.iter().map(|(n, _)| n.as_str()).collect();
            assert_eq!(names, ["Erika Mustermann", "Max Beispiel"], "{html}");
        }
    }

    #[test]
    fn an_address_makes_a_name() {
        let known = ["x.quuxmann@example.de".to_owned()];
        assert!(
            person("Xaxa Quuxmann", &[]).is_none() && person("Xaxa Quuxmann", &known).is_some()
        );
    }

    #[test]
    fn a_team_with_addresses_teaches_the_pattern() {
        let team = read(
            "/team",
            r##"<nav>Max Menü Partner</nav>
            <div><h3>Erika Mustermann</h3><p>Steuerberaterin</p><a href="tel:+493012345-1">Tel</a>
              <a href="mailto:e.mustermann@mail-example.de">E-Mail</a></div>
            <div><h3>Max Beispiel</h3><p>Steuerfachangestellter</p><a href="mailto:info@example.de">Mail</a></div>
            <div><h3>Digitale Beratung</h3><p>Unser Marketing</p></div>"##,
        );
        let imprint = read(
            "/impressum",
            "<p>info@example.de, t.muster@mail-example.de</p>
            <p>Der Zusendung von Werbung wird hiermit widersprochen.</p>
            <p>Foto: Kim Linse</p><p>kim@linse.example</p>",
        );
        let front = read("/", "<p>Karl Kunde</p><p>Geschäftsführer, Kunde GmbH</p>");
        let site = gather(&[front, team, imprint], DOMAIN);
        assert_eq!(site.mail_domain, "mail-example.de");
        let found = records(&site, DOMAIN, "wer macht Steuerberatung bei example.de");
        assert_eq!(found.len(), 2, "{found:?}");
        let field = |i: usize, key: &str| found[i].fields.get(key).cloned().unwrap_or_default();
        assert_eq!(found[0].title, "Erika Mustermann");
        assert_eq!(field(0, "email"), "e.mustermann@mail-example.de");
        assert_eq!(field(0, "email_source"), "published");
        assert_eq!(field(0, "phone"), "+493012345-1");
        assert_eq!(field(0, "objects_to_ads"), "https://example.de/impressum");
        assert_eq!(field(1, "email"), "m.beispiel@mail-example.de");
        assert_eq!(field(1, "email_source"), "pattern");
        assert_ne!(found[0].url, found[1].url);
    }

    #[test]
    fn structured_data_and_links_worth_following() {
        let page = read(
            "/about",
            r#"<script type="application/ld+json">{"@graph":[{"@type":"Person",
            "name":"Erika Mustermann","jobTitle":"CEO","email":"mailto:erika@example.de"}]}</script>"#,
        );
        assert_eq!(
            told(&page),
            [("Erika Mustermann".to_owned(), "CEO".to_owned())]
        );
        let score = |path: &str, text: &str| promise(&page.url.join(path).unwrap(), text);
        assert!(score("/impressum", "") > score("/kontakt", ""));
        assert!(score("/x", "Unser Team") > 0);
        for (path, text) in [
            ("/karriere/team", "Team"),
            ("/team.pdf", "Team"),
            ("/preise", "Preise"),
        ] {
            assert_eq!(score(path, text), 0, "{path}");
        }
        assert_eq!(
            domain_in("who runs https://www.example.de/team?").as_deref(),
            Some(DOMAIN)
        );
        assert_eq!(domain_in("Wer leitet Example GmbH?"), None);
    }

    proptest::proptest! {
        #[test]
        fn any_page_is_fine(html in "(<(p|a href=x|h1|nav|script|div)>|</(p|a|nav|script)>|\\PC{0,12}|Max Muster|Partner: ){0,20}") {
            gather(&[read("/", ""), read("/team", &html)], DOMAIN);
        }
    }
}
