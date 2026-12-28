//! `formats`: what a scrape returns, and the document it is returned in.

use crate::Unknown;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sonde_proto::{
    AttributeQuery, AttributeValues, ChallengeKind, Contacts, ExtractFormat, PageLink,
    ScrapeOptions, ScrapeResponse, SondeError, SondeResult, Viewport,
};
use std::collections::BTreeMap;

const NO_MODEL: &str = "Sonde runs no language model. Ask for markdown and pass it to yours.";
/// `(format, fix)` for Firecrawl's formats that Sonde does not have.
const FORMAT_FIXES: &[(&str, &str)] = &[
    ("json", NO_MODEL),
    ("summary", NO_MODEL),
    ("question", NO_MODEL),
    ("highlights", NO_MODEL),
    ("branding", NO_MODEL),
    ("product", NO_MODEL),
    ("menu", NO_MODEL),
    ("parse", "Use `attributes`, or parse `html` yourself."),
    (
        "changeTracking",
        "Start a crawl with `incremental: true` and read GET /api/crawl/{id}/changes.",
    ),
];
const SCREENSHOT_FIXES: &[(&str, &str)] = &[
    ("fullPage", "Set a `viewport` as high as the page."),
    ("quality", "Screenshots are always PNG. Drop it."),
];

/// `"markdown"` or `{"type":"markdown"}`, the latter with the format's own options.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum FormatSpec {
    Name(String),
    Object {
        #[serde(rename = "type")]
        kind: String,
        #[serde(flatten)]
        options: Unknown,
    },
}

/// The formats of one request, understood.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Wanted {
    pub extract: Vec<ExtractFormat>,
    link_texts: bool,
    images: bool,
    attributes: Vec<AttributeQuery>,
    emails: bool,
    phones: bool,
    contacts: bool,
    pub screenshot: Option<Viewport>,
}

fn invalid(option: &str, fix: &str) -> SondeError {
    SondeError::invalid(format!("invalid `{option}`")).with_fix(fix)
}

/// An option of a format that is a boolean.
fn flag(options: &mut Unknown, name: &str, default: bool) -> SondeResult<bool> {
    match options.take(name) {
        None => Ok(default),
        Some(Value::Bool(value)) => Ok(value),
        Some(_) => Err(invalid(name, "Use true or false.")),
    }
}

impl Wanted {
    /// Without `formats`, the engine's default.
    pub fn new(specs: Option<&[FormatSpec]>) -> SondeResult<Self> {
        let mut out = Self::default();
        let Some(specs) = specs else {
            out.extract = ScrapeOptions::default().extract.formats;
            return Ok(out);
        };
        for spec in specs {
            match spec {
                FormatSpec::Name(name) => out.add(name, Unknown::default())?,
                FormatSpec::Object { kind, options } => out.add(kind, options.clone())?,
            }
        }
        out.extract(ExtractFormat::Metadata);
        Ok(out)
    }

    fn extract(&mut self, format: ExtractFormat) {
        if !self.extract.contains(&format) {
            self.extract.push(format);
        }
    }

    fn add(&mut self, name: &str, mut options: Unknown) -> SondeResult<()> {
        match name {
            "markdown" => {
                for part in ["includeLinks", "includeImages"] {
                    if !flag(&mut options, part, true)? {
                        return Err(SondeError::invalid(format!(
                            "`{part}: false` is not supported"
                        ))
                        .with_fix("Use the format `text`, or strip them yourself."));
                    }
                }
                self.extract(ExtractFormat::Markdown);
            }
            "html" => self.extract(ExtractFormat::Html),
            "rawHtml" => self.extract(ExtractFormat::RawHtml),
            "text" => self.extract(ExtractFormat::Text),
            "metadata" => {}
            "links" => {
                self.link_texts |= flag(&mut options, "includeText", false)?;
                self.extract(ExtractFormat::Links);
            }
            "images" => self.images = true,
            "attributes" => {
                let queries = options.take("selectors").unwrap_or_default();
                let queries: Vec<AttributeQuery> =
                    serde_json::from_value(queries).map_err(|_| {
                        invalid(
                            "selectors",
                            "Use a list of {\"selector\": \"a.item\", \"attribute\": \"href\"}.",
                        )
                    })?;
                if queries.is_empty() {
                    return Err(invalid("selectors", "Name at least one element."));
                }
                self.attributes.extend(queries);
            }
            "emails" => self.emails = true,
            "phoneNumbers" => self.phones = true,
            "contacts" => self.contacts = true,
            "screenshot" => {
                let viewport = match options.take("viewport") {
                    None => Viewport::default(),
                    Some(v) => serde_json::from_value(v)
                        .map_err(|_| invalid("viewport", "Set `width` and `height` in pixels."))?,
                };
                options.refuse(SCREENSHOT_FIXES)?;
                self.screenshot = Some(viewport);
            }
            _ => {
                let fix = FORMAT_FIXES.iter().find(|(format, _)| *format == name);
                return Err(match fix {
                    Some((format, fix)) => {
                        SondeError::invalid(format!("the format `{format}` is not supported"))
                            .with_fix(*fix)
                    }
                    None => SondeError::invalid("unsupported scrape format").with_fix(
                        "Use markdown, html, rawHtml, text, links, images, attributes, emails, \
                         phoneNumbers, contacts, screenshot or metadata.",
                    ),
                });
            }
        }
        options.refuse(&[])
    }

    pub fn apply(&self, options: &mut ScrapeOptions) {
        options.extract.formats.clone_from(&self.extract);
        options.images = self.images;
        options.attributes.clone_from(&self.attributes);
        options.contacts = self.emails || self.phones || self.contacts;
    }

    /// For requests about many pages.
    pub fn without_screenshot(self) -> SondeResult<Self> {
        if self.screenshot.is_some() {
            return Err(
                SondeError::invalid("`screenshot` is only supported for single pages")
                    .with_fix("Ask for it with POST /v2/scrape, page by page."),
            );
        }
        Ok(self)
    }
}

/// One scraped page. Every string is untrusted web content.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct FirecrawlDocument {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub markdown: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub html: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_html: Option<String>,
    /// Sonde extension.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub links: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub links_with_text: Option<Vec<PageLink>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub images: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attributes: Option<Vec<AttributeValues>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub emails: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phone_numbers: Option<Vec<String>>,
    /// Sonde extension: e-mail addresses, phone numbers, social profiles and the imprint.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contacts: Option<Contacts>,
    /// A PNG as a `data:` URL; Firecrawl links to a file instead.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub screenshot: Option<String>,
    pub metadata: BTreeMap<String, Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

/// Names in the page's `<meta>` tags, and the ones Firecrawl's SDKs read.
const METADATA_NAMES: &[(&str, &str)] = &[
    ("lang", "language"),
    ("canonical", "canonicalUrl"),
    ("og:title", "ogTitle"),
    ("og:description", "ogDescription"),
    ("og:url", "ogUrl"),
    ("og:image", "ogImage"),
    ("og:audio", "ogAudio"),
    ("og:determiner", "ogDeterminer"),
    ("og:locale", "ogLocale"),
    ("og:site_name", "ogSiteName"),
    ("og:video", "ogVideo"),
    ("article:published_time", "publishedTime"),
    ("article:modified_time", "modifiedTime"),
    ("article:tag", "articleTag"),
    ("article:section", "articleSection"),
];

fn metadata(tags: BTreeMap<String, String>) -> BTreeMap<String, Value> {
    let mut out: BTreeMap<String, Value> = METADATA_NAMES
        .iter()
        .filter_map(|(tag, name)| Some(((*name).into(), tags.get(*tag)?.as_str().into())))
        .collect();
    if let Some(locale) = tags.get("og:locale:alternate") {
        // The SDKs expect a list.
        out.insert("ogLocaleAlternate".into(), vec![locale.as_str()].into());
    }
    // The tags themselves stay, so a page cannot replace a value above.
    for (tag, value) in tags {
        out.entry(tag).or_insert(Value::String(value));
    }
    out
}

impl From<ScrapeResponse> for FirecrawlDocument {
    /// Everything the engine returned.
    fn from(r: ScrapeResponse) -> Self {
        let page = r.page;
        let mut metadata = metadata(page.metadata);
        if let Some(title) = page.title {
            metadata.insert("title".into(), title.into());
        }
        if let Some(description) = page.description {
            metadata.insert("description".into(), description.into());
        }
        metadata.insert("sourceURL".into(), page.url.into());
        metadata.insert("url".into(), page.final_url.into());
        metadata.insert("statusCode".into(), r.status.into());
        metadata.insert("rendered".into(), r.rendered.into());
        let some = |list: Vec<String>| (!list.is_empty()).then_some(list);
        Self {
            markdown: page.markdown,
            html: page.html,
            raw_html: page.raw_html,
            text: page.text,
            links: some(page.links.iter().map(|l| l.url.clone()).collect()),
            links_with_text: (!page.links.is_empty()).then_some(page.links),
            images: some(page.images),
            attributes: (!page.attributes.is_empty()).then_some(page.attributes),
            contacts: page.contacts,
            metadata,
            warning: match r.challenge.kind {
                ChallengeKind::None => None,
                ChallengeKind::LoginRequired => {
                    Some("The target showed its login; this is not the page's content.".into())
                }
                _ => Some(
                    "The target answered with a bot wall; this is not the page's content.".into(),
                ),
            },
            ..Self::default()
        }
    }
}

/// Keep only what was asked for, whatever the engine returned, and an empty list where
/// there was nothing to find. Without `wanted`, which is lost when the server restarts
/// during a crawl, keep everything.
pub(crate) fn document(response: ScrapeResponse, wanted: Option<&Wanted>) -> FirecrawlDocument {
    let mut doc = FirecrawlDocument::from(response);
    let Some(wanted) = wanted else {
        doc.links_with_text = None;
        return doc;
    };
    let wants = |f| wanted.extract.contains(&f);
    let list = |wants: bool, found: Option<Vec<String>>| wants.then(|| found.unwrap_or_default());
    doc.markdown = doc.markdown.filter(|_| wants(ExtractFormat::Markdown));
    doc.html = doc.html.filter(|_| wants(ExtractFormat::Html));
    doc.raw_html = doc.raw_html.filter(|_| wants(ExtractFormat::RawHtml));
    doc.text = doc.text.filter(|_| wants(ExtractFormat::Text));
    doc.links = list(wants(ExtractFormat::Links), doc.links);
    doc.links_with_text = wanted
        .link_texts
        .then(|| doc.links_with_text.unwrap_or_default());
    doc.images = list(wanted.images, doc.images);
    doc.attributes = (!wanted.attributes.is_empty()).then(|| doc.attributes.unwrap_or_default());
    let contacts = doc.contacts.take().unwrap_or_default();
    doc.emails = wanted.emails.then(|| contacts.emails.clone());
    doc.phone_numbers = wanted.phones.then(|| contacts.phones.clone());
    doc.contacts = wanted.contacts.then_some(contacts);
    doc
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use sonde_proto::ExtractedPage;

    fn wanted(formats: Value) -> SondeResult<Wanted> {
        let specs: Vec<FormatSpec> = serde_json::from_value(formats).expect("formats");
        Wanted::new(Some(&specs))
    }

    #[test]
    fn formats_and_their_options() {
        let all = wanted(json!([
            "markdown", { "type": "markdown", "includeLinks": true, "includeImages": null },
            { "type": "links", "includeText": true }, "images", "emails", "phoneNumbers",
            { "type": "attributes", "selectors": [{ "selector": "a", "attribute": "href" }] },
            { "type": "screenshot", "fullPage": false, "viewport": { "width": 9, "height": 8 } },
        ]))
        .expect("formats");
        assert_eq!(
            all.extract,
            [
                ExtractFormat::Markdown,
                ExtractFormat::Links,
                ExtractFormat::Metadata
            ]
        );
        let size = Viewport {
            width: 9,
            height: 8,
        };
        assert_eq!(all.screenshot, Some(size));
        let mut options = ScrapeOptions::default();
        all.apply(&mut options);
        assert!(options.images && options.contacts);
        assert_eq!(options.attributes[0].attribute, "href");
        assert!(all.without_screenshot().is_err());

        for bad in [
            json!([{ "type": "markdown", "includeLinks": false }]),
            json!([{ "type": "markdown", "sourcePreference": ["markdown-direct"] }]),
            json!([{ "type": "images", "detailed": true }]),
            json!([{ "type": "attributes" }]),
            json!([{ "type": "attributes", "selectors": [{ "selector": "a" }] }]),
            json!([{ "type": "screenshot", "fullPage": true }]),
            json!([{ "type": "screenshot", "quality": 80 }]),
            json!([{ "type": "json", "schema": {} }]),
            json!(["changeTracking"]),
            json!(["hologram"]),
        ] {
            let error = wanted(bad.clone()).expect_err("refused");
            assert!(error.fix.is_some(), "{bad}");
        }
    }

    #[test]
    fn metadata_has_the_names_the_sdks_read() {
        let tags = [
            ("og:title", "T"),
            ("og:site_name", "S"),
            ("og:locale:alternate", "de_DE"),
            ("article:published_time", "2026-01-02"),
            ("ogTitle", "a tag that is really called so"),
            ("twitter:card", "summary"),
        ];
        let page = ExtractedPage {
            metadata: tags.map(|(k, v)| (k.into(), v.into())).into(),
            ..ExtractedPage::default()
        };
        let doc = FirecrawlDocument::from(ScrapeResponse {
            page,
            status: 200,
            challenge: Default::default(),
            rendered: false,
            elapsed_ms: 0,
        });
        for (name, value) in [
            ("ogTitle", json!("T")),
            ("og:title", json!("T")),
            ("ogSiteName", json!("S")),
            ("ogLocaleAlternate", json!(["de_DE"])),
            ("publishedTime", json!("2026-01-02")),
            ("twitter:card", json!("summary")),
        ] {
            assert_eq!(doc.metadata[name], value, "{name}");
        }
    }
}
