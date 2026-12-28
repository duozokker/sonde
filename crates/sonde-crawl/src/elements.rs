//! What a scrape can read from the elements of a page, beyond its content.

use crate::signals;
use dom_smoothie::dom_query::{Document, Matcher};
use sonde_proto::{
    AttributeQuery, AttributeValues, ErrorCode, ExtractFormat, ExtractOptions, ExtractRequest,
    ExtractedPage, Extractor, HeaderList, ScrapeOptions, Signal, SondeError, SondeResult,
};
use sonde_sources::{
    contacts,
    tech::{self, DnsRecord, Site},
};
use std::{
    collections::HashSet,
    panic::{AssertUnwindSafe, catch_unwind},
};
use url::Url;

const MAX_QUERIES: usize = 64;
const MAX_SELECTOR: usize = 512;
const MAX_VALUES: usize = 10_000;

/// Which of these a scrape asks for.
#[derive(Debug, Clone)]
pub(crate) struct Wanted {
    images: bool,
    attributes: Vec<AttributeQuery>,
    contacts: bool,
    /// The response headers and the site's DNS, to find its technology with.
    pub tech: Option<(HeaderList, Vec<DnsRecord>)>,
    signals: Vec<Signal>,
}

impl Wanted {
    pub fn new(options: &ScrapeOptions) -> Self {
        Self {
            images: options.images,
            attributes: options.attributes.clone(),
            contacts: options.contacts,
            tech: None,
            signals: options.signals.clone(),
        }
    }

    pub fn is_empty(&self) -> bool {
        !self.images
            && !self.contacts
            && self.attributes.is_empty()
            && self.tech.is_none()
            && self.signals.is_empty()
    }
}

fn matcher(selector: &str) -> SondeResult<Matcher> {
    Matcher::new(selector).map_err(|_| {
        SondeError::invalid("invalid CSS selector in attributes")
            .with_fix("Use a plain CSS selector such as `a.product` or `#price`.")
    })
}

/// Tell about bad selectors before any page is loaded.
pub(crate) fn check(queries: &[AttributeQuery]) -> SondeResult<()> {
    let too_long =
        |q: &AttributeQuery| q.selector.len() > MAX_SELECTOR || q.attribute.len() > MAX_SELECTOR;
    if queries.len() > MAX_QUERIES || queries.iter().any(too_long) {
        return Err(
            SondeError::invalid("too many or too long attribute queries")
                .with_fix("Pass at most 64 selectors of 512 bytes."),
        );
    }
    queries
        .iter()
        .try_for_each(|q| matcher(&q.selector).map(drop))
}

/// Read what is `wanted` from the whole page, whatever part of its content was selected.
pub(crate) fn fill(
    page: &mut ExtractedPage,
    wanted: &Wanted,
    extractor: &dyn Extractor,
    request: &ExtractRequest,
) -> SondeResult<()> {
    // The extractor's HTML has every link resolved and is safe to parse: hostile nesting is
    // gone. That is worth a second pass.
    let whole = extractor.extract(&ExtractRequest {
        options: ExtractOptions {
            formats: vec![
                ExtractFormat::Html,
                ExtractFormat::RawHtml,
                ExtractFormat::Text,
                ExtractFormat::Links,
                ExtractFormat::Metadata,
            ],
            only_main_content: false,
            ..ExtractOptions::default()
        },
        ..request.clone()
    })?;
    let raw = whole.raw_html.as_deref().unwrap_or_default();
    if let Some((headers, dns)) = &wanted.tech {
        page.tech = tech::detect(&Site {
            url: &request.final_url,
            html: raw,
            headers,
            dns,
        });
    }
    if !wanted.signals.is_empty() {
        page.signals = signals::on_page(&wanted.signals, &whole, &request.final_url)?;
    }
    catch_unwind(AssertUnwindSafe(|| {
        let doc = Document::from(whole.html.as_deref().unwrap_or_default());
        if wanted.images {
            let preview = whole.metadata.get("og:image").map(String::as_str);
            page.images = images(&doc, preview, &request.final_url);
        }
        page.attributes = attributes(&doc, &wanted.attributes)?;
        if wanted.contacts {
            let hrefs: Vec<String> = values(&doc, &matcher("a[href]")?, "href");
            let hidden = values(&doc, &matcher("[data-cfemail]")?, "data-cfemail");
            page.contacts = Some(contacts::find(
                whole.text.as_deref().unwrap_or_default(),
                &hrefs,
                &hidden,
                &whole.links,
                &request.final_url,
            ));
        }
        Ok(())
    }))
    .unwrap_or_else(|_| {
        Err(SondeError::new(
            ErrorCode::ExtractFailed,
            "reading the page's elements crashed",
        ))
    })
}

fn values(doc: &Document, matcher: &Matcher, attribute: &str) -> Vec<String> {
    doc.select_matcher(matcher)
        .nodes()
        .iter()
        .filter_map(|n| n.attr(attribute))
        .map(|v| v.to_string())
        .take(MAX_VALUES)
        .collect()
}

fn attributes(doc: &Document, queries: &[AttributeQuery]) -> SondeResult<Vec<AttributeValues>> {
    queries
        .iter()
        .map(|q| {
            // HTML attribute names are case-insensitive and lowercase in the tree.
            let name = q.attribute.to_ascii_lowercase();
            Ok(AttributeValues {
                selector: q.selector.clone(),
                attribute: q.attribute.clone(),
                values: values(doc, &matcher(&q.selector)?, &name),
            })
        })
        .collect()
}

/// The preview image first, then every `<img>` in document order, each once.
fn images(doc: &Document, preview: Option<&str>, base: &Url) -> Vec<String> {
    let found = Matcher::new("img[src]").map(|m| values(doc, &m, "src"));
    let mut seen = HashSet::new();
    preview
        .map(str::to_owned)
        .into_iter()
        .chain(found.unwrap_or_default())
        .filter_map(|src| base.join(&src).ok())
        .filter(|url| matches!(url.scheme(), "http" | "https"))
        .map(String::from)
        .filter(|url| seen.insert(url.clone()))
        .collect()
}
