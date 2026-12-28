//! Turning bytes into agent-readable content.

use crate::SondeResult;
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use url::Url;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtractFormat {
    Markdown,
    /// Cleaned main content.
    Html,
    /// The document as received, decoded to UTF-8.
    RawHtml,
    Text,
    /// Of the whole page, whatever part of its content was selected.
    Links,
    Metadata,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExtractOptions {
    pub formats: Vec<ExtractFormat>,
    /// Drop navigation, footers and boilerplate.
    pub only_main_content: bool,
    /// CSS selectors to keep; empty keeps everything.
    pub include_tags: Vec<String>,
    /// CSS selectors to remove.
    pub exclude_tags: Vec<String>,
}

impl Default for ExtractOptions {
    fn default() -> Self {
        Self {
            formats: vec![ExtractFormat::Markdown, ExtractFormat::Metadata],
            only_main_content: true,
            include_tags: Vec::new(),
            exclude_tags: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExtractRequest {
    /// URL originally requested.
    pub url: Url,
    /// URL after redirects; base for relative links.
    pub final_url: Url,
    /// Undecoded body: the extractor detects the charset.
    pub body: Bytes,
    /// `Content-Type` header value.
    #[serde(default)]
    pub content_type: Option<String>,
    #[serde(flatten)]
    pub options: ExtractOptions,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PageLink {
    /// Absolute.
    pub url: String,
    pub text: String,
}

/// Which attribute of which elements to read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttributeQuery {
    /// CSS.
    pub selector: String,
    pub attribute: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttributeValues {
    pub selector: String,
    pub attribute: String,
    /// In document order.
    pub values: Vec<String>,
}

/// How to reach whoever runs a site, found by patterns and not checked in any way.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Contacts {
    /// Lowercase. Includes spellings such as `info (at) example (dot) com`.
    pub emails: Vec<String>,
    /// As written, without decoration around the digits.
    pub phones: Vec<String>,
    pub socials: Vec<SocialProfile>,
    /// The page naming the site's owner: `Impressum`, `Imprint`, `Legal notice`.
    pub imprint_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SocialProfile {
    /// Lowercase, e.g. `linkedin`.
    pub network: String,
    pub url: String,
}

/// Something a site is built with or runs on.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Tech {
    pub name: String,
    /// E.g. `CMS`, `Ecommerce`, `Analytics`, `Email`, `Hosting`.
    pub categories: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// The piece of the page, header or DNS record that tells.
    pub evidence: String,
}

/// Something to look for on a site, e.g. a product its owner may use.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Signal {
    pub name: String,
    /// Any of these is proof, unless the text negates it. Words, hosts or parts of file
    /// names, ignoring case: `acme`, `portal.acme.com`. `acme*` also finds `acmeSoft`.
    /// `acme ~ payroll` needs both within a sentence or so. A prefix limits where to look:
    /// `text:`, `link:`, `image:` (file name, alt text), `script:` (also frames and inline code), or `dns:`
    /// for mail and name servers, which only this prefix asks. `logo:https://…/badge.png`
    /// compares the site's pictures with that one, for badges without a telling name.
    pub look_for: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Answer {
    Yes,
    /// The pages were read and show nothing.
    No,
    /// Some page could not be read, so nobody can tell.
    #[default]
    Unclear,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SignalAnswer {
    pub name: String,
    pub answer: Answer,
    /// Of a yes: the page, where on it (`text`, `link`, …), and the proof.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub place: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snippet: Option<String>,
    /// Of an unclear: what kept us from an answer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Pages read.
    pub pages: usize,
    /// Of a no: images whose name and alt text say nothing. One may show the product.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub mute_images: Vec<String>,
}

/// Every string here is untrusted page content. Formats not requested are `None`/empty.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExtractedPage {
    pub url: String,
    pub final_url: String,
    pub title: Option<String>,
    pub description: Option<String>,
    pub markdown: Option<String>,
    pub html: Option<String>,
    pub raw_html: Option<String>,
    pub text: Option<String>,
    pub links: Vec<PageLink>,
    /// Absolute URLs. This and the next two are filled by `Crawler::scrape`, see
    /// `ScrapeOptions`; an `Extractor` leaves them empty.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attributes: Vec<AttributeValues>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contacts: Option<Contacts>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tech: Vec<Tech>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub signals: Vec<SignalAnswer>,
    /// From a [`Source`](crate::Source) that knows the site, or what the page itself states in
    /// JSON-LD or microdata.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub records: Vec<crate::Record>,
    /// `og:*`, `twitter:*`, `canonical`, `lang`, …
    pub metadata: BTreeMap<String, String>,
    pub word_count: usize,
    /// Detected encoding label, e.g. `utf-8`.
    pub charset: String,
    pub extract_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SitemapEntry {
    pub loc: String,
    #[serde(default)]
    pub lastmod: Option<String>,
    #[serde(default)]
    pub priority: Option<f32>,
    /// `loc` is another sitemap (from a sitemap index), not a page.
    #[serde(default)]
    pub is_index: bool,
}

/// CPU-bound and synchronous: async callers wrap it in `spawn_blocking`.
/// Must not panic or hang on malformed input.
pub trait Extractor: Send + Sync {
    fn extract(&self, req: &ExtractRequest) -> SondeResult<ExtractedPage>;
    /// XML (plain or gzipped) or plain-text sitemaps. Output size is bounded.
    fn parse_sitemap(&self, body: &[u8]) -> SondeResult<Vec<SitemapEntry>>;
}
