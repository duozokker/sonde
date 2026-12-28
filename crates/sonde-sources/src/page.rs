//! A page of any website: how to get it, and its text in the lines that a browser shows.

use crate::{company, contacts, structured, web};
use ego_tree::iter::Edge;
use scraper::{Html, node::Node};
use sonde_proto::{ErrorCode, FetchRequest, Fetcher, Record, SondeError, SondeResult, Url};

/// One line, with what its links point at.
#[derive(Debug, Default)]
pub(crate) struct Line {
    pub text: String,
    pub hrefs: Vec<String>,
}

impl Line {
    pub fn emails(&self) -> Vec<String> {
        contacts::emails(&self.text, &self.hrefs, &[])
    }
    pub fn phones(&self) -> Vec<String> {
        contacts::phones(&self.text, &self.hrefs)
    }
}

pub(crate) struct Page {
    pub url: Url,
    /// None is empty.
    pub lines: Vec<Line>,
    /// Target and text, those in menus as well.
    pub links: Vec<(Url, String)>,
    /// What the page states in JSON-LD.
    pub records: Vec<Record>,
    /// Where it sends the browser.
    next: Option<Url>,
}

impl Page {
    pub fn new(html: &str, url: Url) -> Self {
        const INLINE: [&str; 16] = [
            "a", "abbr", "b", "bdi", "em", "font", "i", "img", "label", "mark", "small", "span",
            "strong", "sub", "sup", "u",
        ];
        const SKIP: [&str; 9] = [
            "script", "style", "noscript", "svg", "nav", "select", "template", "head", "iframe",
        ];
        let mut page = Self {
            records: structured::json_ld(html, &url),
            url,
            lines: Vec::new(),
            links: Vec::new(),
            next: None,
        };
        let mut line = Line::default();
        // Inside this node nothing is shown.
        let mut skipped = None;
        let mut open_link = false;
        for edge in Html::parse_document(html).tree.root().traverse() {
            let (node, opens) = match edge {
                Edge::Open(node) => (node, true),
                Edge::Close(node) => (node, false),
            };
            let element = match node.value() {
                Node::Text(text) if opens => {
                    if let Some((_, label)) = page.links.last_mut().filter(|_| open_link) {
                        label.push_str(text);
                    }
                    if skipped.is_none() {
                        line.text.push_str(text);
                    }
                    continue;
                }
                Node::Element(element) => element,
                _ => continue,
            };
            let tag = element.name();
            if tag == "a" {
                let target = element.attr("href").and_then(|h| page.url.join(h).ok());
                open_link = opens && target.is_some();
                let link = target.filter(|_| opens).map(|t| (t, String::new()));
                page.links.extend(link);
            }
            let refresh = |e: &&str| e.eq_ignore_ascii_case("refresh");
            if element.attr("http-equiv").filter(refresh).is_some() {
                let target = element.attr("content").and_then(|c| c.split_once('='));
                let target = target.map(|(_, t)| t.trim().trim_matches(['\'', '"']));
                page.next = target.and_then(|t| page.url.join(t).ok());
            }
            let hidden = element.attr("data-cfemail");
            if skipped.is_none() && opens && (SKIP.contains(&tag) || hidden.is_some()) {
                skipped = Some(node.id());
                let address = hidden.and_then(contacts::cloudflare);
                line.text.push_str(&address.unwrap_or_default());
            } else if !opens && skipped == Some(node.id()) {
                skipped = None;
            } else if skipped.is_none() {
                if !INLINE.contains(&tag) {
                    page.end(std::mem::take(&mut line));
                } else if tag == "span" || tag == "a" {
                    line.text.push(' ');
                }
                let href = element.attr("href").filter(|_| opens);
                line.hrefs.extend(href.map(str::to_owned));
            }
        }
        page.end(line);
        page
    }

    fn end(&mut self, line: Line) {
        let text = line.text.replace(['\u{ad}', '\u{200b}', '\u{feff}'], "");
        let text = text.replace(['\u{2010}', '\u{2011}'], "-");
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if !text.is_empty() {
            let hrefs = line.hrefs;
            self.lines.push(Line { text, hrefs });
        } else if let Some(last) = self.lines.last_mut() {
            // An icon belongs to what stands before it.
            last.hrefs.extend(line.hrefs);
        }
    }
}

pub(crate) async fn get(http: &dyn Fetcher, url: Url) -> SondeResult<Page> {
    let ask = |mut req: FetchRequest| {
        req.timeout_ms = 6_000;
        req.max_bytes = 3 << 20;
        req.headers.push("accept-language", "de,en;q=0.5");
        async { web::good(http.fetch(req).await?) }
    };
    let got = match ask(FetchRequest::new(url.clone())).await {
        // Some hosts turn browsers from a data centre away, but not a client that says what it is.
        Err(e) if e.code == ErrorCode::UpstreamFailed => {
            ask(company::accepting(url, "text/html")).await?
        }
        got => got?,
    };
    Ok(Page::new(
        &String::from_utf8_lossy(&got.body),
        got.final_url,
    ))
}

/// The home page, also of a site that has no certificate or only answers with "www.".
pub(crate) async fn front(http: &dyn Fetcher, domain: &str) -> SondeResult<Page> {
    let mut failed = None;
    for start in ["https://", "https://www.", "http://"] {
        if start.ends_with("www.") && domain.starts_with("www.") {
            continue;
        }
        match get(http, web::url(&format!("{start}{domain}/"))?).await {
            Ok(page) => {
                return match page.next.clone().filter(|next| *next != page.url) {
                    Some(next) => get(http, next).await,
                    None => Ok(page),
                };
            }
            // Who does not answer at all will not do so under another name.
            Err(e) if e.code == ErrorCode::Timeout => return Err(e),
            Err(e) => failed = failed.or(Some(e)),
        }
    }
    Err(failed.unwrap_or_else(|| SondeError::invalid("not a domain name")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_is_what_a_browser_shows() {
        let page = Page::new(
            "<head><meta http-equiv=Refresh content=\"0; url='/de/'\"></head><nav><a href=/team>Unser <b>Team</b></a></nav>
            <p>M&uuml;ller&#8209;S&#246;hne<br>Mail: <a data-cfemail=422b2c242d02273a232f322e276c2627>[hidden]</a></p>
            <a href=tel:+49301234567><img></a><script>x</script>",
            Url::parse("https://a.example/").unwrap(),
        );
        let lines: Vec<_> = page.lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(lines, ["Müller-Söhne", "Mail: info@example.de"]);
        assert_eq!(page.lines[1].phones(), ["+49301234567"]);
        assert_eq!(page.links[0].0.path(), "/team");
        assert_eq!(page.links[0].1, "Unser Team");
        assert_eq!(page.next.unwrap().path(), "/de/");
    }
}
