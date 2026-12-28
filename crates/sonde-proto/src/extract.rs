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

/// Every string here is untrusted page content. Formats not requested are `None`/empty.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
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
