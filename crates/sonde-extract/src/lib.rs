//! Bytes to agent-readable content: charset detection, main-content Markdown,
//! metadata, links and sitemaps.
//!
//! [`DefaultExtractor`] implements [`sonde_proto::Extractor`]. Everything it
//! returns comes from the page and is untrusted.
//!
//! Pipeline: decode → [`prepass`] (drop scripts, bound nesting) → one DOM for
//! metadata, links and content selection → `htmd` on the selected subtree.
//!
//! Besides `og:*`, `twitter:*`, `canonical` and `lang`, the metadata map holds
//! `json_ld` (a JSON array of the page's JSON-LD blocks) and, when links were
//! requested, `links_internal` / `links_external` counts.
//!
//! Links are those of the whole page, whatever `only_main_content`, `include_tags` and
//! `exclude_tags` select: `sonde-crawl` follows them without a second pass.

mod charset;
mod document;
mod office;
mod page;
mod prepass;
mod sitemap;

use std::borrow::Cow;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::Instant;

use dom_smoothie::dom_query::{Document, Matcher, NodeRef};
use encoding_rs::{Encoding, UTF_16BE, UTF_16LE};
use htmd::HtmlToMarkdown;
use htmd::options::{BulletListMarker, NestingDepthLimit, Options};
use sonde_proto::{
    ErrorCode, ExtractFormat, ExtractRequest, ExtractedPage, Extractor, SitemapEntry, SondeError,
    SondeResult,
};
use url::Url;

pub use document::{MAX_DOCUMENT_BYTES, MAX_PDF_PAGES, WORKER_ARGUMENT, run_worker, use_worker};
pub use sitemap::MAX_SITEMAP_ENTRIES;

/// Larger documents are refused with `payload_too_large`.
pub const MAX_HTML_BYTES: usize = 10 * 1024 * 1024;
const MAX_SELECTORS: usize = 64;

/// Whether `link` stays on the site of `page` (`www.` is ignored).
pub fn is_internal_link(page: &Url, link: &str) -> bool {
    let bare = |u: &Url| {
        u.host_str()
            .map(|h| h.strip_prefix("www.").unwrap_or(h).to_string())
    };
    Url::parse(link).is_ok_and(|l| bare(&l).is_some() && bare(&l) == bare(page))
}

/// The production [`Extractor`]. Cheap to share: build once and reuse.
pub struct DefaultExtractor {
    markdown: HtmlToMarkdown,
}

impl Default for DefaultExtractor {
    fn default() -> Self {
        let markdown = HtmlToMarkdown::builder()
            .options(Options {
                bullet_list_marker: BulletListMarker::Dash,
                ul_bullet_spacing: 1,
                ol_number_spacing: 1,
                pad_table_cells: false,
                bare_pre_as_code_block: true,
                nesting_depth_limit: NestingDepthLimit::Omit(192),
                ..Options::default()
            })
            .skip_tags(vec![
                "head", "script", "style", "noscript", "template", "svg", "iframe", "select",
            ])
            .build();
        Self { markdown }
    }
}

enum Kind {
    Html,
    Text,
}

fn unsupported(what: &str) -> SondeError {
    SondeError::new(
        ErrorCode::ExtractFailed,
        format!("cannot extract text from {what}"),
    )
    .with_fix(
        "Extraction handles HTML, text, PDF, DOCX, XLSX and PPTX; download other files directly.",
    )
}

/// Decides how to treat the decoded document, refusing binary ones.
fn classify(
    body: &[u8],
    text: &str,
    encoding: &'static Encoding,
    content_type: Option<&str>,
) -> SondeResult<Kind> {
    let mime = content_type
        .and_then(|c| c.split(';').next())
        .map(|m| m.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let binary_mime = (["image/", "audio/", "video/", "font/"]
        .iter()
        .any(|p| mime.starts_with(p))
        && mime != "image/svg+xml")
        || matches!(
            mime.as_str(),
            "application/pdf" | "application/zip" | "application/gzip"
        )
        || mime.starts_with("application/vnd.openxmlformats")
        || mime.starts_with("application/vnd.ms-");
    if binary_mime {
        return Err(unsupported("a binary content type"));
    }
    if mime == "text/html" || mime == "application/xhtml+xml" {
        return Ok(Kind::Html);
    }
    let magic = [&b"%PDF-"[..], b"PK\x03\x04", b"\x89PNG", b"\x1f\x8b"]
        .iter()
        .any(|m| body.starts_with(m));
    let nul =
        encoding != UTF_16LE && encoding != UTF_16BE && body[..body.len().min(1024)].contains(&0);
    if magic || (nul && !mime.starts_with("text/")) {
        return Err(unsupported("binary data"));
    }
    let start: String = text
        .trim_start()
        .chars()
        .take(2048)
        .collect::<String>()
        .to_ascii_lowercase();
    let is_document = start.starts_with("<!doctype html") || start.starts_with("<html");
    let textual = mime.starts_with("text/")
        || ["json", "xml", "javascript", "yaml"]
            .iter()
            .any(|p| mime.ends_with(p));
    Ok(
        if is_document
            || (!textual
                && (start.starts_with('<') || start.contains("</") || start.contains("<br")))
        {
            Kind::Html
        } else {
            Kind::Text
        },
    )
}

/// Trims line ends and collapses blank runs, leaving code fences untouched.
fn tidy(markdown: &str) -> String {
    let mut out = String::with_capacity(markdown.len());
    let mut fence: Option<&str> = None;
    let mut blank = false;
    for line in markdown.lines() {
        let lead = line.trim_start();
        if let Some(open) = fence {
            out.push_str(line);
            out.push('\n');
            if lead.starts_with(open) {
                fence = None;
            }
            continue;
        }
        let line = line.trim_end();
        if line.trim().is_empty() {
            blank = !out.is_empty();
            continue;
        }
        if std::mem::take(&mut blank) {
            out.push('\n');
        }
        out.push_str(line);
        out.push('\n');
        fence = ["```", "~~~"].into_iter().find(|f| lead.starts_with(f));
    }
    out.truncate(out.trim_end().len());
    out
}

fn count_words(text: &str) -> usize {
    text.split_whitespace()
        .filter(|w| w.chars().any(char::is_alphanumeric))
        .count()
}

fn matcher(selector: &str) -> SondeResult<Matcher> {
    Matcher::new(selector).map_err(|_| {
        SondeError::invalid("invalid CSS selector in include_tags or exclude_tags")
            .with_fix("Use plain CSS selectors such as `nav`, `.ads` or `#content`.")
    })
}

/// One matcher for all `selectors`, or `None` when there are none.
fn selector_list(selectors: &[String]) -> SondeResult<Option<Matcher>> {
    if selectors.len() > MAX_SELECTORS || selectors.iter().any(|s| s.len() > 512) {
        return Err(SondeError::invalid("too many or too long CSS selectors")
            .with_fix("Pass at most 64 selectors of 512 bytes."));
    }
    if selectors.is_empty() {
        return Ok(None);
    }
    for s in selectors {
        matcher(s)?;
    }
    matcher(&selectors.join(",")).map(Some)
}

/// Matches in document order, without those nested inside another match.
fn outermost<'a>(doc: &'a Document, matcher: &Matcher) -> Vec<NodeRef<'a>> {
    let selection = doc.select_matcher(matcher);
    let all: std::collections::HashSet<_> = selection.nodes().iter().map(|n| n.id).collect();
    selection
        .nodes()
        .iter()
        .filter(|n| !n.ancestors_it(None).any(|a| all.contains(&a.id)))
        .copied()
        .collect()
}

fn converted(req: &ExtractRequest, kind: document::Kind) -> SondeResult<ExtractedPage> {
    let got = document::convert(kind, &req.body)?;
    let wants = |f| req.options.formats.contains(&f);
    let mut out = ExtractedPage {
        url: req.url.to_string(),
        final_url: req.final_url.to_string(),
        title: got.title,
        word_count: count_words(&got.markdown),
        charset: "utf-8".into(),
        ..ExtractedPage::default()
    };
    if wants(ExtractFormat::Metadata) {
        let mut add = |name: &str, value: String| out.metadata.insert(name.into(), value);
        add("document_type", kind.name().into());
        if let Some(pages) = got.pages {
            add("pages", pages.to_string());
        }
        if !got.pages_needing_ocr.is_empty() {
            let pages: Vec<_> = got.pages_needing_ocr.iter().map(u32::to_string).collect();
            add("pages_needing_ocr", pages.join(","));
        }
        if got.truncated {
            add("truncated", "true".into());
        }
    }
    if wants(ExtractFormat::Text) {
        out.text = Some(got.markdown.clone());
    }
    if wants(ExtractFormat::Markdown) {
        out.markdown = Some(got.markdown);
    }
    Ok(out)
}

impl DefaultExtractor {
    fn run(&self, req: &ExtractRequest) -> SondeResult<ExtractedPage> {
        if let Some(kind) = document::Kind::of(&req.body) {
            return converted(req, kind);
        }
        if req.body.len() > MAX_HTML_BYTES {
            return Err(SondeError::new(
                ErrorCode::PayloadTooLarge,
                format!("document exceeds {MAX_HTML_BYTES} bytes"),
            ));
        }
        let content_type = req.content_type.as_deref();
        let (text, encoding) = charset::decode(&req.body, content_type);
        let kind = classify(&req.body, &text, encoding, content_type)?;
        let wants = |f| req.options.formats.contains(&f);
        let mut out = ExtractedPage {
            url: req.url.to_string(),
            final_url: req.final_url.to_string(),
            charset: encoding.name().to_ascii_lowercase(),
            ..ExtractedPage::default()
        };
        if wants(ExtractFormat::RawHtml) {
            out.raw_html = Some(text.to_string());
        }
        match kind {
            Kind::Text => {
                out.word_count = count_words(&text);
                let text: Cow<'_, str> = Cow::Borrowed(text.trim());
                if wants(ExtractFormat::Markdown) {
                    out.markdown = Some(text.to_string());
                }
                if wants(ExtractFormat::Text) {
                    out.text = Some(text.into_owned());
                }
            }
            Kind::Html => self.html(req, &text, &mut out)?,
        }
        Ok(out)
    }

    fn html(&self, req: &ExtractRequest, text: &str, out: &mut ExtractedPage) -> SondeResult<()> {
        let options = &req.options;
        let include = selector_list(&options.include_tags)?;
        let exclude = selector_list(&options.exclude_tags)?;
        let wants = |f| options.formats.contains(&f);

        let cleaned = prepass::prepass(text);
        let doc = Document::from(cleaned.html.as_str());
        let head = page::head(&doc, &req.final_url, &cleaned.json_ld);
        let base = head.base.clone().unwrap_or_else(|| req.final_url.clone());

        // Links come from the whole page: crawlers need the navigation.
        if wants(ExtractFormat::Links) {
            out.links = page::links(&doc, &base);
        }
        out.records =
            sonde_sources::structured::records(&cleaned.html, &cleaned.json_ld, &req.final_url);
        out.title = head.title;
        out.description = head.description;
        if wants(ExtractFormat::Metadata) {
            out.metadata = head.metadata;
            if wants(ExtractFormat::Links) {
                let internal = out
                    .links
                    .iter()
                    .filter(|l| is_internal_link(&req.final_url, &l.url))
                    .count();
                out.metadata
                    .insert("links_internal".into(), internal.to_string());
                out.metadata.insert(
                    "links_external".into(),
                    (out.links.len() - internal).to_string(),
                );
            }
        }

        if let Some(exclude) = &exclude {
            for n in outermost(&doc, exclude) {
                n.remove_from_parent();
            }
        }
        let needs_content = [
            ExtractFormat::Markdown,
            ExtractFormat::Html,
            ExtractFormat::Text,
        ]
        .into_iter()
        .any(wants);
        if !needs_content {
            out.word_count = doc.body().map_or(0, |b| count_words(&b.formatted_text()));
            return Ok(());
        }

        page::normalize(&doc, &base);
        let main_only = options.only_main_content && include.is_none();
        let article = if main_only {
            page::strip_boilerplate(&doc);
            // A readability failure only means: use the cleaned body.
            catch_unwind(AssertUnwindSafe(|| {
                page::article(&doc, head.looks_like_article)
            }))
            .unwrap_or_default()
        } else {
            None
        };
        let roots: Vec<NodeRef<'_>> = match (&include, &article) {
            (Some(include), _) => outermost(&doc, include),
            (None, Some(article)) => vec![article.root()],
            (None, None) if main_only => page::fallback_root(&doc).into_iter().collect(),
            (None, None) => doc.body().into_iter().collect(),
        };

        if main_only {
            for root in &roots {
                page::strip_extras(root, head.looks_like_article);
            }
        }

        let plain = roots
            .iter()
            .map(|n| n.formatted_text().trim().to_string())
            .collect::<Vec<_>>()
            .join("\n\n");
        out.word_count = count_words(&plain);
        if wants(ExtractFormat::Text) {
            out.text = Some(plain);
        }
        let serialize = |n: &NodeRef<'_>| {
            let body = n.node_name().is_some_and(|t| &*t == "body");
            let html = if body {
                n.try_inner_html()
            } else {
                n.try_html()
            };
            html.map(|h| h.trim().to_string()).unwrap_or_default()
        };
        if wants(ExtractFormat::Html) {
            out.html = Some(roots.iter().map(serialize).collect::<Vec<_>>().join("\n"));
        }
        if wants(ExtractFormat::Markdown) {
            let mut markdown = String::new();
            for root in &roots {
                page::prepare_for_markdown(root);
                let part = self.markdown.convert(serialize(root)).map_err(|_| {
                    SondeError::new(ErrorCode::ExtractFailed, "Markdown conversion failed")
                })?;
                markdown.push_str(&part);
                markdown.push_str("\n\n");
            }
            let mut markdown = tidy(&markdown);
            // Readability often drops the headline as a duplicate of the title.
            if article.is_some()
                && let Some(h1) = &head.h1
                && !markdown.lines().any(|l| l.starts_with("# "))
            {
                markdown = format!("# {h1}\n\n{markdown}");
            }
            out.markdown = Some(markdown);
        }
        Ok(())
    }
}

impl Extractor for DefaultExtractor {
    fn extract(&self, req: &ExtractRequest) -> SondeResult<ExtractedPage> {
        let started = Instant::now();
        // Last line of defence: a parser bug must not take the caller down.
        let mut page = catch_unwind(AssertUnwindSafe(|| self.run(req))).unwrap_or_else(|_| {
            tracing::warn!("extractor panicked");
            Err(SondeError::new(
                ErrorCode::ExtractFailed,
                "extractor panicked",
            ))
        })?;
        page.extract_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        Ok(page)
    }

    fn parse_sitemap(&self, body: &[u8]) -> SondeResult<Vec<SitemapEntry>> {
        catch_unwind(|| sitemap::parse(body)).unwrap_or_else(|_| {
            tracing::warn!("sitemap parser panicked");
            Err(SondeError::new(
                ErrorCode::ExtractFailed,
                "extractor panicked",
            ))
        })
    }
}
