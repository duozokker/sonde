//! Neither entry point may panic. The extractor turns panics into errors, so
//! the assertion is that the error never says so.

use proptest::prelude::*;
use sonde_extract::DefaultExtractor;
use sonde_proto::{Bytes, ExtractFormat, ExtractOptions, ExtractRequest, Extractor, Url};

fn check_extract(body: Vec<u8>, content_type: Option<String>, main: bool) {
    let url = Url::parse("https://example.com/a/b").unwrap();
    let req = ExtractRequest {
        url: url.clone(),
        final_url: url,
        body: Bytes::from(body),
        content_type,
        options: ExtractOptions {
            formats: vec![
                ExtractFormat::Markdown,
                ExtractFormat::Html,
                ExtractFormat::Text,
                ExtractFormat::Links,
                ExtractFormat::Metadata,
            ],
            only_main_content: main,
            ..ExtractOptions::default()
        },
    };
    if let Err(e) = DefaultExtractor::default().extract(&req) {
        assert_ne!(e.message, "extractor panicked");
    }
}

fn check_sitemap(body: &[u8]) {
    if let Err(e) = DefaultExtractor::default().parse_sitemap(body) {
        assert_ne!(e.message, "extractor panicked");
    }
}

fn content_type() -> impl Strategy<Value = Option<String>> {
    prop_oneof![
        Just(None),
        Just(Some("text/html".to_string())),
        "text/html; charset=(utf-8|utf-16|latin1|shift_jis|iso-2022-kr|gbk|big5)".prop_map(Some),
        ".{0,40}".prop_map(Some),
    ]
}

/// Soup built from the pieces that steer tokenizers and tree builders.
fn soup() -> impl Strategy<Value = String> {
    let piece = prop_oneof![
        prop::sample::select(vec![
            "<",
            ">",
            "/",
            "=",
            "\"",
            "'",
            " ",
            "<!--",
            "-->",
            "<!",
            "<?",
            "</",
            "<![CDATA[",
            "<!DOCTYPE html>",
            "<html>",
            "<head>",
            "<body>",
            "<div>",
            "</div>",
            "<p>",
            "</p>",
            "<a href=",
            "<a href='//[",
            "</a>",
            "<table>",
            "<tr>",
            "<td>",
            "<th>",
            "</table>",
            "<ul>",
            "<ol start=99999999999999999999>",
            "<li>",
            "<pre>",
            "<code>",
            "<b>",
            "<font ",
            "<svg>",
            "</svg>",
            "<math>",
            "<template>",
            "</template>",
            "<script>",
            "</script>",
            "<script type=application/ld+json>",
            "<style>",
            "<textarea>",
            "<title>",
            "<plaintext>",
            "<select>",
            "<frameset>",
            "<meta charset=",
            "<meta property=og:title content=",
            "<base href=",
            "<img src=",
            "data:",
            "javascript:",
            "http://",
            "<article>",
            "<nav>",
            "<h1>",
            "<br>",
            "&amp;",
            "&#x0;",
            "&",
            "```",
            "|",
            "*",
            "_",
            "[",
            "]",
            "\\",
            "\0",
            "ä€ß",
            "\u{feff}",
            "\u{2028}",
            "class=cookie-banner ",
            "role=main ",
            "hidden ",
        ])
        .prop_map(str::to_string),
        "[a-zA-Z0-9 ,.]{0,30}",
        ".{0,8}",
    ];
    prop::collection::vec(piece, 0..200).prop_map(|v| v.concat())
}

fn xml_soup() -> impl Strategy<Value = String> {
    let piece = prop_oneof![
        prop::sample::select(vec![
            "<?xml version='1.0'?>",
            "<urlset>",
            "</urlset>",
            "<sitemapindex>",
            "<url>",
            "</url>",
            "<sitemap>",
            "<loc>",
            "</loc>",
            "<lastmod>",
            "<priority>",
            "</priority>",
            "<a:loc>",
            "<![CDATA[",
            "]]>",
            "<!--",
            "<!DOCTYPE x [",
            "&amp;",
            "&#99999999;",
            "&",
            ";",
            "<",
            ">",
            "https://a.de/",
            "NaN",
            "1e99",
            "\n",
        ])
        .prop_map(str::to_string),
        ".{0,8}",
    ];
    prop::collection::vec(piece, 0..100).prop_map(|v| v.concat())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn extract_bytes(body in prop::collection::vec(any::<u8>(), 0..4096), ct in content_type(), main in any::<bool>()) {
        check_extract(body, ct, main);
    }

    #[test]
    fn extract_html(body in soup(), ct in content_type(), main in any::<bool>()) {
        check_extract(body.into_bytes(), ct, main);
    }

    #[test]
    fn sitemap_bytes(body in prop::collection::vec(any::<u8>(), 0..4096), gzip in any::<bool>()) {
        let mut data = if gzip { vec![0x1f, 0x8b, 8, 0] } else { Vec::new() };
        data.extend(body);
        check_sitemap(&data);
    }

    #[test]
    fn sitemap_xml(body in xml_soup()) {
        check_sitemap(body.as_bytes());
    }
}
