use std::io::Write as _;

use sonde_extract::{DefaultExtractor, MAX_HTML_BYTES, is_internal_link};
use sonde_proto::{
    Bytes, ErrorCode, ExtractFormat, ExtractOptions, ExtractRequest, ExtractedPage, Extractor, Url,
};

const ALL: [ExtractFormat; 6] = [
    ExtractFormat::Markdown,
    ExtractFormat::Html,
    ExtractFormat::RawHtml,
    ExtractFormat::Text,
    ExtractFormat::Links,
    ExtractFormat::Metadata,
];

fn request(body: impl Into<Vec<u8>>, content_type: Option<&str>) -> ExtractRequest {
    let url = Url::parse("https://www.example.de/dir/page.html").unwrap();
    ExtractRequest {
        url: url.clone(),
        final_url: url,
        body: Bytes::from(body.into()),
        content_type: content_type.map(Into::into),
        options: ExtractOptions {
            formats: ALL.to_vec(),
            ..ExtractOptions::default()
        },
    }
}

fn run(req: &ExtractRequest) -> ExtractedPage {
    DefaultExtractor::default().extract(req).unwrap()
}

fn html(body: &str) -> ExtractedPage {
    run(&request(body, Some("text/html; charset=utf-8")))
}

#[test]
fn german_windows_1252_page() {
    let body = b"<html><head><meta charset=\"windows-1252\"><title>\xC4rztekammer</title></head>\
        <body><h1>\xC4rztekammer</h1><p>Beitrag: 120 \x80, Stra\xDFe 5, \x84Zitat\x93</p></body></html>";
    for content_type in ["text/html", "text/html; charset=ISO-8859-1"] {
        let page = run(&request(&body[..], Some(content_type)));
        assert_eq!(page.charset, "windows-1252");
        assert_eq!(page.title.as_deref(), Some("Ärztekammer"));
        let markdown = page.markdown.unwrap();
        assert!(markdown.contains("# Ärztekammer"), "{markdown}");
        assert!(markdown.contains("120 €, Straße 5, „Zitat“"), "{markdown}");
        assert!(!markdown.contains('\u{fffd}'));
    }
}

#[test]
fn article_keeps_content_and_drops_boilerplate() {
    let paragraph = "Die Kammer hat am Dienstag beschlossen, die Gebühren zu senken, \
                     weil die Rücklagen, so der Vorstand, ausreichend gefüllt sind.";
    let body = format!(
        "<html><head><title>Gebühren sinken – Blatt</title></head><body>\
         <header><a href='/'>Blatt</a></header><nav><a href='/sport'>Sport</a></nav>\
         <div class='cookie-banner'>Wir verwenden Cookies. Alle akzeptieren</div>\
         <div class='wrap'><article><h1>Gebühren sinken</h1><p>{paragraph}</p><p>{paragraph}</p>\
         <h2>Hintergrund</h2><p>{paragraph} <a href='../archiv?x=1'>Archiv</a></p>\
         <pre><code class='language-rust'>fn main() {{\n\n\n}}</code></pre></article>\
         <aside>Meistgelesen: Werbung</aside></div>\
         <footer>Alle Rechte vorbehalten</footer><script>track()</script></body></html>"
    );
    let page = html(&body);
    let markdown = page.markdown.unwrap();
    for keep in [
        "# Gebühren sinken",
        "## Hintergrund",
        "[Archiv](https://www.example.de/archiv?x=1)",
        "```rust\nfn main() {\n\n\n}\n```",
    ] {
        assert!(markdown.contains(keep), "missing {keep:?} in {markdown}");
    }
    for drop in ["Sport", "Cookies", "Meistgelesen", "Rechte", "track()"] {
        assert!(!markdown.contains(drop), "kept {drop:?} in {markdown}");
    }
    assert!(page.word_count > 50, "{}", page.word_count);
    // Links still cover the navigation, for crawling.
    assert!(page.links.iter().any(|l| l.url.ends_with("/sport")));
}

#[test]
fn non_article_imprint_falls_back_to_body() {
    let body = "<html><head><title>Impressum</title></head><body>\
        <nav><a href='/'>Start</a></nav>\
        <div><h1>Impressum</h1></div><div>Muster GmbH<br>Hauptstraße 1<br>12345 Berlin</div>\
        <div>Geschäftsführer: Erika Muster</div>\
        <div><a href='mailto:info@example.de'>info@example.de</a></div>\
        <table><tr><td>HRB</td><td>12345</td></tr><tr><td>USt-ID</td><td>DE999</td></tr></table>\
        <footer>Fußzeile</footer></body></html>";
    let markdown = html(body).markdown.unwrap();
    for keep in [
        "# Impressum",
        "Muster GmbH",
        "Hauptstraße 1",
        "12345 Berlin",
        "Erika Muster",
        "info@example.de",
        "| HRB | 12345 |",
        "| USt-ID | DE999 |",
    ] {
        assert!(markdown.contains(keep), "missing {keep:?} in {markdown}");
    }
    assert!(!markdown.contains("Start") && !markdown.contains("Fußzeile"));
}

#[test]
fn page_that_is_only_navigation_is_not_emptied() {
    let body =
        "<body><nav><a href='/a'>Verzeichnis A</a> <a href='/b'>Verzeichnis B</a></nav></body>";
    assert!(html(body).markdown.unwrap().contains("Verzeichnis A"));
}

#[test]
fn links_are_absolute_distinct_and_classified() {
    let body = "<head><base href='https://www.example.de/base/'></head><body>\
        <a href='a'>A</a><a href='a#top'>again</a><a href='/root'><img alt='Logo' src='l.png'></a>\
        <a href='//cdn.example.org/x'>CDN</a><a href='https://example.de/y'>bare</a>\
        <a href='javascript:alert(1)'>js</a><a href='mailto:a@b.de'>mail</a>\
        <a href='#/route'>route</a><img src='data:image/gif;base64,R0lGOD' data-src='lazy.jpg'></body>";
    let page = html(body);
    let got: Vec<_> = page
        .links
        .iter()
        .map(|l| (l.url.as_str(), l.text.as_str()))
        .collect();
    assert_eq!(
        got,
        [
            ("https://www.example.de/base/a", "A"),
            ("https://www.example.de/root", "Logo"),
            ("https://cdn.example.org/x", "CDN"),
            ("https://example.de/y", "bare"),
            ("https://www.example.de/base/#/route", "route"),
        ]
    );
    assert_eq!(page.metadata["links_internal"], "4");
    assert_eq!(page.metadata["links_external"], "1");
    let base = Url::parse("https://www.example.de/").unwrap();
    assert!(!is_internal_link(&base, "https://cdn.example.org/x"));
    let markdown = page.markdown.unwrap();
    assert!(
        markdown.contains("https://www.example.de/base/lazy.jpg"),
        "{markdown}"
    );
    assert!(!markdown.contains("javascript:") && !markdown.contains("data:"));
}

#[test]
fn card_links_tooltips_and_icon_lists_stay_clean() {
    let body = "<body><ul><li><a href='/x'><svg></svg></a></li><li>echt</li></ul>\
        <a href='/card' title='Tooltip'>\n<div><h3>Titel</h3></div>\n<p>Teaser<br>mehr</p></a></body>";
    let markdown = html(body).markdown.unwrap();
    assert_eq!(
        markdown,
        "- echt\n\n[Titel Teaser mehr](https://www.example.de/card)"
    );
}

#[test]
fn open_graph_and_json_ld() {
    let body = r#"<html lang="de"><head>
        <meta name="description" content="Kurz &amp; gut">
        <meta property="og:title" content="OG Titel">
        <meta property="og:image" content="https://example.de/i.png">
        <meta name="twitter:card" content="summary">
        <link rel="canonical" href="/kanonisch">
        <script type="application/ld+json">{"@type":"Organization","name":"Muster </p>"}</script>
        <script type="application/ld+json">not json</script>
        </head><body><p>x</p></body></html>"#;
    let page = html(body);
    assert_eq!(page.title.as_deref(), Some("OG Titel"));
    assert_eq!(page.description.as_deref(), Some("Kurz & gut"));
    let meta = &page.metadata;
    assert_eq!(meta["lang"], "de");
    assert_eq!(meta["og:title"], "OG Titel");
    assert_eq!(meta["og:image"], "https://example.de/i.png");
    assert_eq!(meta["twitter:card"], "summary");
    assert_eq!(meta["canonical"], "https://www.example.de/kanonisch");
    let json: serde_json::Value = serde_json::from_str(&meta["json_ld"]).unwrap();
    assert_eq!(json[0]["name"], "Muster </p>");
    assert_eq!(json.as_array().unwrap().len(), 1);
}

#[test]
fn records_from_both_notations_in_any_charset() {
    let script = r#"<script type="application/ld+json">{"@type":"Product","name":"Schlüssel",
        "offers":{"price":"3.50","priceCurrency":"EUR"}}</script>"#;
    let markup = r#"<div itemscope itemtype="https://schema.org/Product"><b itemprop="name">Schlüssel</b>
        <p itemprop="offers" itemscope><meta itemprop="price" content="3.50">
        <meta itemprop="priceCurrency" content="EUR"></p></div>"#;
    for body in [script, markup] {
        let latin1: Vec<u8> = body.chars().map(|c| c as u8).collect();
        let page = run(&request(latin1, Some("text/html; charset=iso-8859-1")));
        assert_eq!(page.records.len(), 1, "{body}");
        assert_eq!(page.records[0].title, "Schlüssel");
        assert_eq!(page.records[0].fields["price"], 3.5);
        assert_eq!(page.records[0].fields["currency"], "EUR");
    }
}

#[test]
fn images_come_from_where_the_page_keeps_them() {
    for (img, want) in [
        ("<img src='/blank.gif' data-src='/a.jpg'>", "/a.jpg"),
        ("<img src='/s.jpg' data-src='/x_{width}.jpg'>", "/s.jpg"),
        (
            "<img src='/lazy.svg' srcset='/s.jpg 320w, /l.jpg 1280w, /m.jpg 640w'>",
            "/l.jpg",
        ),
        // Commas inside the URL, and a candidate without a descriptor.
        (
            "<img srcset='/w_1,c_fill/a.jpg, /w_2,c_fill/a.jpg 2x'>",
            "/w_2,c_fill/a.jpg",
        ),
        (
            "<picture><source srcset='/p.webp 2x'><img alt=''></picture>",
            "/p.webp",
        ),
        ("<img src='/real.jpg' srcset='/big.jpg 4x'>", "/real.jpg"),
        ("<img src='/blank.gif'>", "/blank.gif"),
    ] {
        let markdown = html(&format!("<body><p>{img}</p></body>"))
            .markdown
            .unwrap();
        assert_eq!(
            markdown,
            format!("![](https://www.example.de{want})"),
            "{img}"
        );
    }
}

#[test]
fn code_blocks_keep_their_language() {
    for (block, want) in [
        (
            "<pre class='lang-js prettyprint'><code>x</code></pre>",
            "js",
        ),
        ("<pre><code class='hljs python'>x</code></pre>", "python"),
        (
            "<div class='highlight highlight-source-shell'><pre>x</pre></div>",
            "shell",
        ),
        (
            "<div class='highlight-text-html-basic'><pre>x</pre></div>",
            "html",
        ),
        ("<pre class='brush: sql; gutter: false'>x</pre>", "sql"),
        ("<pre lang='rust'><code>x</code></pre>", "rust"),
        (
            "<div data-lang='go'><div><pre><code>x</code></pre></div></div>",
            "go",
        ),
        ("<pre class='language-foo'><code>x</code></pre>", "foo"),
        (
            "<div class='lang-cs go'><pre lang='de'><code>x</code></pre></div>",
            "",
        ),
    ] {
        let markdown = html(&format!("<body>{block}</body>")).markdown.unwrap();
        assert_eq!(markdown, format!("```{want}\nx\n```"), "{block}");
    }
}

#[test]
fn a_forum_that_hides_its_posts_in_noscript_is_read() {
    let posts = "<div class=post><p>Die Antwort steht nur hier im Beitrag.</p></div>".repeat(20);
    let page = html(&format!(
        "<html><body><div id=main></div><noscript>{posts}</noscript></body></html>"
    ));
    assert_eq!(page.markdown.unwrap().matches("Die Antwort").count(), 20);
}

const SENTENCE: &str =
    "The kettle holds two litres, boils in four minutes and switches itself off. ";

#[test]
fn a_shop_page_keeps_the_product_and_loses_what_surrounds_it() {
    let product = SENTENCE.repeat(8);
    let page = html(&format!(
        "<body><div class=top><h1>Kettle</h1><p>{product}</p>\
         <div class='reviewed'><p>Tested in our lab</p></div></div>\
         <div id='product-reviews'><p>Five stars from Ann</p></div>\
         <div class='l1'><div class='l2'><h3>You may also like</h3></div><p>Toaster</p></div>\
         <div class='x-breadcrumb-x'><p>Home, Kitchen</p></div></body>"
    ));
    let markdown = page.markdown.unwrap();
    for gone in ["Five stars", "Toaster", "You may also", "Home, Kitchen"] {
        assert!(!markdown.contains(gone), "{gone}: {markdown}");
    }
    assert!(markdown.contains("two litres") && markdown.contains("Tested in our lab"));
}

#[test]
fn misleading_class_names_do_not_empty_the_page() {
    // One block holds most of the text, or many small ones do together.
    let whole = format!(
        "<body><div class=sidebar><p>{}</p></div><p>x</p></body>",
        SENTENCE.repeat(5)
    );
    let parts = format!("<div class='related'><p>{SENTENCE}</p></div>").repeat(6);
    for page in [whole, format!("<body>{parts}<p>x</p></body>")] {
        assert!(html(&page).markdown.unwrap().contains("two litres"));
    }
    // A headline is never part of the surroundings.
    let headed = format!("<body><div class=modal><h1>Kettle</h1></div><p>{SENTENCE}</p></body>");
    assert!(html(&headed).markdown.unwrap().contains("# Kettle"));
}

#[test]
fn an_article_may_be_about_reviews() {
    let page = html(&format!(
        "<head><meta property='og:type' content='article'></head><body><main><h1>Kettles</h1>\
         <p>{}</p><div class=review><p>Our verdict is good.</p></div></main></body>",
        SENTENCE.repeat(8)
    ));
    assert!(page.markdown.unwrap().contains("Our verdict"));
}

#[test]
fn a_teaser_is_not_taken_for_the_article() {
    let teaser = format!(
        "<article><p>{}</p></article>",
        "A short teaser, with commas, for one story. ".repeat(8)
    );
    let rest: String = (0..12)
        .map(|i| {
            format!("<div><h2>Topic {i}</h2><p>{SENTENCE}</p><ul><li>{SENTENCE}</li></ul></div>")
        })
        .collect();
    let markdown = html(&format!("<body>{teaser}<section>{rest}</section></body>"))
        .markdown
        .unwrap();
    assert!(markdown.contains("Topic 11"), "{markdown}");
}

#[test]
fn many_comments_do_not_outweigh_the_article() {
    let story: String = (0..6)
        .map(|_| format!("<p>{}</p>", SENTENCE.repeat(3)))
        .collect();
    let comment = format!("<li><p>I disagree, strongly. {SENTENCE}</p></li>");
    let markdown = html(&format!(
        "<body><article><h1>Kettles</h1>{story}</article><div id=comments><ul>{}</ul></div></body>",
        comment.repeat(50)
    ))
    .markdown
    .unwrap();
    assert!(markdown.contains("two litres"));
    assert!(!markdown.contains("I disagree"), "{markdown}");
}

#[test]
fn main_wins_over_a_long_menu() {
    let menu = "<div><a href='/c'>Category</a></div>".repeat(60);
    let markdown = html(&format!(
        "<body><div>{menu}</div><main><ul><li>{}</li></ul></main></body>",
        SENTENCE.repeat(4)
    ))
    .markdown
    .unwrap();
    assert!(
        !markdown.contains("Category") && markdown.contains("two litres"),
        "{markdown}"
    );
}

#[test]
fn formats_and_selectors() {
    let body =
        "<body><div id='a'><p>eins</p><p class='ad'>Werbung</p></div><div id='b'>zwei</div></body>";
    let mut req = request(body, Some("text/html"));
    req.options.include_tags = vec!["#a".into(), "#a p".into()];
    req.options.exclude_tags = vec![".ad".into()];
    req.options.formats = vec![ExtractFormat::Text];
    let page = run(&req);
    assert_eq!(page.text.as_deref(), Some("eins"));
    assert!(page.markdown.is_none() && page.html.is_none() && page.raw_html.is_none());
    assert!(page.links.is_empty() && page.metadata.is_empty());

    req.options.exclude_tags = vec!["<<".into()];
    let err = DefaultExtractor::default().extract(&req).unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidRequest);
}

#[test]
fn full_page_keeps_navigation() {
    let mut req = request("<body><nav>Menü</nav><p>Text</p></body>", Some("text/html"));
    req.options.only_main_content = false;
    assert!(run(&req).markdown.unwrap().contains("Menü"));
}

#[test]
fn non_html_bodies() {
    let json = run(&request("{\"a\": \"<b>\"}", Some("application/json")));
    assert_eq!(json.markdown.as_deref(), Some("{\"a\": \"<b>\"}"));
    let extractor = DefaultExtractor::default();
    for (body, content_type) in [
        (&b"%PDF-1.7"[..], Some("application/pdf")),
        (b"PK\x03\x04", Some("application/zip")),
        (b"\x89PNG\r\n", None),
        (b"ab\0\0cd", Some("application/octet-stream")),
    ] {
        let err = extractor.extract(&request(body, content_type)).unwrap_err();
        assert_eq!(err.code, ErrorCode::ExtractFailed);
    }
    let big = vec![b'a'; MAX_HTML_BYTES + 1];
    let err = extractor.extract(&request(big, None)).unwrap_err();
    assert_eq!(err.code, ErrorCode::PayloadTooLarge);
}

#[test]
fn urlset() {
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9" xmlns:image="x">
          <url><loc> https://example.de/a?x=1&amp;y=&#50; </loc><lastmod>2026-01-02</lastmod>
            <priority>0.8</priority><image:image><image:loc>https://example.de/i.png</image:loc></image:image></url>
          <url><loc><![CDATA[https://example.de/b]]></loc><priority>nonsense</priority></url>
          <url><loc>https://example.de/c?a=1&b=2</loc></url>
          <url><loc>/relative</loc></url>
        </urlset>"#;
    let entries = DefaultExtractor::default()
        .parse_sitemap(xml.as_bytes())
        .unwrap();
    let locs: Vec<_> = entries.iter().map(|e| e.loc.as_str()).collect();
    assert_eq!(
        locs,
        [
            "https://example.de/a?x=1&y=2",
            "https://example.de/b",
            "https://example.de/c?a=1&b=2"
        ]
    );
    assert_eq!(entries[0].lastmod.as_deref(), Some("2026-01-02"));
    assert_eq!(entries[0].priority, Some(0.8));
    assert_eq!(entries[1].priority, None);
    assert!(entries.iter().all(|e| !e.is_index));
}

#[test]
fn sitemap_index_gzipped_truncated_and_plain() {
    let xml = "<sitemapindex><sitemap><loc>https://example.de/s1.xml</loc></sitemap>\
               <sitemap><loc>https://example.de/s2.xml</loc></sitemap></sitemapindex>";
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(xml.as_bytes()).unwrap();
    let extractor = DefaultExtractor::default();
    let entries = extractor.parse_sitemap(&gz.finish().unwrap()).unwrap();
    assert_eq!(entries.len(), 2);
    assert!(entries.iter().all(|e| e.is_index));

    let cut = &xml[..xml.find("s2.xml").unwrap()];
    assert_eq!(extractor.parse_sitemap(cut.as_bytes()).unwrap().len(), 1);

    let plain = extractor
        .parse_sitemap(b"https://example.de/a\r\n\r\nhttps://example.de/b\n")
        .unwrap();
    assert_eq!(plain.len(), 2);

    assert!(
        extractor
            .parse_sitemap(b"<urlset></urlset>")
            .unwrap()
            .is_empty()
    );
    for junk in [
        &b"<!DOCTYPE html><html></html>"[..],
        b"",
        b"hello",
        b"\x1f\x8bxx",
    ] {
        let err = extractor.parse_sitemap(junk).unwrap_err();
        assert_eq!(err.code, ErrorCode::ExtractFailed, "{junk:?}");
    }
}

/// Shapes that are quadratic or recursive in a naive pipeline. Runs on the
/// 2 MiB test thread stack, like a blocking worker.
#[test]
fn hostile_documents_finish_quickly() {
    let many_attrs: String = (0..100_000).map(|i| format!(" a{i}=1")).collect();
    let formatting: String = (0..10_000).map(|i| format!("<p><b id={i}>x</p>")).collect();
    let fonts: String = (0..20_000)
        .map(|i| format!("<div><font id={i}><i class={i}>x"))
        .collect();
    let cases = [
        "<div>".repeat(200_000),
        "<div><p>Ein langer Absatz, mit Kommas, und Text. ".repeat(3000),
        "<table><tr><td>".repeat(20_000),
        "<ul><li>".repeat(25_000),
        "<blockquote><span><em><a href=x>".repeat(20_000),
        "<svg>".repeat(100_000),
        "<template>".repeat(100_000),
        "</div>".repeat(100_000),
        "<body a=1>".repeat(50_000),
        "<".repeat(200_000),
        "<!--".repeat(50_000),
        "<a b='".repeat(50_000),
        format!("<div{many_attrs}>x</div>"),
        formatting,
        fonts,
        "<div class=related>x".repeat(50_000),
        "<h2>Related items</h2>x".repeat(50_000),
        "<pre><code>".repeat(20_000),
        "<noscript>".repeat(50_000),
        format!(
            "{}</noscript>{}",
            "<noscript>x".repeat(50_000),
            "<noscript>y</noscript>".repeat(20_000)
        ),
        format!("<img srcset='{}'>", ", a 1w".repeat(200_000)),
    ];
    let extractor = DefaultExtractor::default();
    for case in cases {
        let head: String = case.chars().take(40).collect();
        let started = std::time::Instant::now();
        let result = extractor.extract(&request(case, Some("text/html")));
        if let Err(e) = result {
            assert_ne!(e.message, "extractor panicked", "{head}");
        }
        // Generous: this is a debug build.
        assert!(started.elapsed().as_secs() < 60, "slow: {head}");
    }
}

fn news_page(paragraphs: usize) -> String {
    let nav: String = (0..80)
        .map(|i| format!("<li><a href='/r/{i}'>Rubrik {i}</a></li>"))
        .collect();
    let text: String = (0..paragraphs)
        .map(|i| {
            format!(
                "<h2>Abschnitt {i}</h2><p class='text'>Die <a href='/k/{i}'>Kammer</a> hat \
                 beschlossen, die <strong>Gebühren</strong> zu senken, weil die Rücklagen, so der \
                 Vorstand, ausreichend gefüllt sind und niemand widersprach.</p>"
            )
        })
        .collect();
    let script = "var a = '<div></div>';".repeat(400);
    format!(
        "<!DOCTYPE html><html lang=de><head><title>T</title><style>{script}</style></head><body>\
         <nav><ul>{nav}</ul></nav><main><article><h1>T</h1>{text}</article></main>\
         <script>{script}</script></body></html>"
    )
}

/// `cargo test -p sonde-extract --release -- --ignored --nocapture`
#[test]
#[ignore = "timing report, meaningful only in release"]
fn timing() {
    let extractor = DefaultExtractor::default();
    for paragraphs in [50, 150, 350] {
        let body = news_page(paragraphs);
        for (label, formats, main) in [
            ("markdown, full page", vec![ExtractFormat::Markdown], false),
            (
                "markdown, main content",
                vec![ExtractFormat::Markdown],
                true,
            ),
            ("all formats", ALL.to_vec(), true),
        ] {
            let mut req = request(body.clone(), Some("text/html; charset=utf-8"));
            req.options.formats = formats;
            req.options.only_main_content = main;
            // The fastest run is the one least disturbed by other processes.
            let fastest = (0..300)
                .map(|_| {
                    let started = std::time::Instant::now();
                    std::hint::black_box(extractor.extract(&req).unwrap());
                    started.elapsed()
                })
                .min()
                .unwrap();
            println!("{:>3} KB  {label:<24} {fastest:?}", body.len() / 1024);
        }
    }
}

#[test]
fn links_ignore_the_content_selection() {
    let mut req = request(
        "<nav><a href='/nav'>Nav</a></nav><main><p>Text</p></main><footer><a href='/imprint'>Imprint</a></footer>",
        Some("text/html"),
    );
    req.options.formats = vec![ExtractFormat::Markdown, ExtractFormat::Links];
    req.options.include_tags = vec!["main".into()];
    req.options.exclude_tags = vec!["footer".into()];
    let page = run(&req);
    assert_eq!(page.markdown.as_deref(), Some("Text"));
    let links: Vec<_> = page.links.iter().map(|l| l.text.as_str()).collect();
    assert_eq!(links, ["Nav", "Imprint"]);
}

#[test]
fn sitemaps_beyond_16_mib_are_read_to_the_end() {
    let padding = format!("<!--{}-->", "x".repeat(17 * 1024 * 1024));
    let xml = format!(
        "<urlset><url><loc>https://example.de/a</loc></url>{padding}\
         <url><loc>https://example.de/z</loc></url></urlset>"
    );
    let entries = DefaultExtractor::default()
        .parse_sitemap(xml.as_bytes())
        .unwrap();
    assert_eq!(entries.last().unwrap().loc, "https://example.de/z");
}
