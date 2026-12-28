//! PDF and Office files, built here so no third-party file is needed.

use std::io::{Cursor, Write as _};

use proptest::prelude::*;
use sonde_extract::{DefaultExtractor, MAX_DOCUMENT_BYTES, MAX_PDF_PAGES};
use sonde_proto::{
    Bytes, ErrorCode, ExtractFormat, ExtractOptions, ExtractRequest, ExtractedPage, Extractor,
    SondeResult, Url,
};

fn extract(body: Vec<u8>) -> SondeResult<ExtractedPage> {
    let url = Url::parse("https://example.com/file").unwrap();
    DefaultExtractor::default().extract(&ExtractRequest {
        url: url.clone(),
        final_url: url,
        body: Bytes::from(body),
        // What many servers say.
        content_type: Some("application/octet-stream".into()),
        options: ExtractOptions {
            formats: vec![ExtractFormat::Markdown, ExtractFormat::Metadata],
            ..ExtractOptions::default()
        },
    })
}

fn markdown(body: Vec<u8>) -> String {
    extract(body).unwrap().markdown.unwrap()
}

/// A PDF with one content stream per page.
fn pdf(pages: &[String]) -> Vec<u8> {
    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    let mut add = |out: &mut Vec<u8>, object: String| {
        offsets.push(out.len());
        write!(out, "{} 0 obj\n{object}\nendobj\n", offsets.len()).unwrap();
    };
    let kids: Vec<_> = (0..pages.len())
        .map(|i| format!("{} 0 R", 4 + i * 2))
        .collect();
    add(&mut out, "<</Type/Catalog/Pages 2 0 R>>".into());
    add(
        &mut out,
        format!(
            "<</Type/Pages/Count {}/Kids[{}]>>",
            pages.len(),
            kids.join(" ")
        ),
    );
    add(
        &mut out,
        "<</Type/Font/Subtype/Type1/BaseFont/Helvetica>>".into(),
    );
    for (i, content) in pages.iter().enumerate() {
        add(
            &mut out,
            format!(
                "<</Type/Page/Parent 2 0 R/MediaBox[0 0 612 792]/Contents {} 0 R\
                 /Resources<</Font<</F1 3 0 R>>>>>>",
                5 + i * 2
            ),
        );
        add(
            &mut out,
            format!(
                "<</Length {}>>\nstream\n{content}\nendstream",
                content.len()
            ),
        );
    }
    let xref = out.len();
    write!(out, "xref\n0 {}\n0000000000 65535 f \n", offsets.len() + 1).unwrap();
    for offset in &offsets {
        writeln!(out, "{offset:010} 00000 n ").unwrap();
    }
    write!(
        out,
        "trailer\n<</Size {}/Root 1 0 R>>\nstartxref\n{xref}\n%%EOF",
        offsets.len() + 1
    )
    .unwrap();
    out
}

fn text_page(text: &str) -> String {
    format!("BT /F1 12 Tf 72 700 Td ({text}) Tj ET")
}

fn office(parts: &[(&str, &str)]) -> Vec<u8> {
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (name, content) in parts {
        let options = zip::write::SimpleFileOptions::default();
        zip.start_file(*name, options).unwrap();
        zip.write_all(content.as_bytes()).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

fn relations(entries: &[(&str, &str, &str)]) -> String {
    let entries: String = entries
        .iter()
        .map(|(id, kind, target)| {
            let mode = if target.contains("://") {
                "TargetMode='External'"
            } else {
                ""
            };
            format!("<Relationship Id='{id}' Type='http://x/{kind}' Target='{target}' {mode}/>")
        })
        .collect();
    format!("<Relationships>{entries}</Relationships>")
}

fn docx(body: &str) -> Vec<u8> {
    let document = format!("<w:document><w:body>{body}</w:body></w:document>");
    office(&[
        // Not the usual name: Word for the web writes this one.
        (
            "_rels/.rels",
            &relations(&[("r1", "officeDocument", "word/document2.xml")]),
        ),
        (
            "word/_rels/document2.xml.rels",
            &relations(&[
                ("s", "styles", "styles.xml"),
                ("n", "numbering", "numbering.xml"),
                ("l", "hyperlink", "https://example.com/a"),
            ]),
        ),
        (
            "word/styles.xml",
            "<w:styles><w:style w:styleId='berschrift2'><w:name w:val='heading 2'/></w:style></w:styles>",
        ),
        (
            "word/numbering.xml",
            "<w:numbering><w:abstractNum w:abstractNumId='7'><w:lvl w:ilvl='0'><w:numFmt w:val='decimal'/></w:lvl>\
             <w:lvl w:ilvl='1'><w:numFmt w:val='bullet'/></w:lvl></w:abstractNum>\
             <w:num w:numId='3'><w:abstractNumId w:val='7'/></w:num></w:numbering>",
        ),
        ("word/document2.xml", &document),
        (
            "docProps/core.xml",
            "<cp:coreProperties><dc:title>Bericht &amp; Plan</dc:title></cp:coreProperties>",
        ),
    ])
}

const DOCX_BODY: &str = "\
    <w:p><w:pPr><w:pStyle w:val='berschrift2'/></w:pPr><w:r><w:t>Ziele</w:t></w:r></w:p>\
    <w:p><w:r><w:t xml:space='preserve'>Siehe </w:t></w:r><w:hyperlink r:id='l'><w:r><w:t>hier</w:t></w:r></w:hyperlink>\
      <w:del><w:r><w:t>weg</w:t></w:r></w:del><w:r><w:t>.</w:t></w:r></w:p>\
    <w:p><w:pPr><w:numPr><w:ilvl w:val='0'/><w:numId w:val='3'/></w:numPr></w:pPr><w:r><w:t>eins</w:t></w:r></w:p>\
    <w:p><w:pPr><w:numPr><w:ilvl w:val='1'/><w:numId w:val='3'/></w:numPr></w:pPr><w:r><w:t>tiefer</w:t></w:r></w:p>\
    <w:tbl><w:tr><w:tc><w:tcPr><w:gridSpan w:val='2'/></w:tcPr><w:p><w:r><w:t>Kopf</w:t></w:r></w:p></w:tc><w:tc><w:p/></w:tc></w:tr>\
      <w:tr><w:tc><w:p><w:r><w:t>a|b</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>c</w:t></w:r></w:p></w:tc></w:tr></w:tbl>";

fn xlsx(strings: &str, rows: &str) -> Vec<u8> {
    office(&[
        (
            "_rels/.rels",
            &relations(&[("r1", "officeDocument", "/xl/workbook.xml")]),
        ),
        (
            "xl/_rels/workbook.xml.rels",
            &relations(&[
                ("a", "worksheet", "worksheets/sheet1.xml"),
                ("b", "worksheet", "worksheets/sheet2.xml"),
                ("c", "sharedStrings", "sharedStrings.xml"),
                ("d", "styles", "styles.xml"),
            ]),
        ),
        (
            "xl/workbook.xml",
            "<workbook><sheets><sheet name='Preise' sheetId='1' r:id='a'/>\
             <sheet name='Intern' sheetId='2' state='hidden' r:id='b'/></sheets></workbook>",
        ),
        ("xl/sharedStrings.xml", &format!("<sst>{strings}</sst>")),
        (
            "xl/styles.xml",
            "<styleSheet><numFmts><numFmt numFmtId='164' formatCode='dd.mm.yyyy'/></numFmts>\
             <cellXfs><xf numFmtId='0'/><xf numFmtId='164'/></cellXfs></styleSheet>",
        ),
        (
            "xl/worksheets/sheet1.xml",
            &format!("<worksheet><sheetData>{rows}</sheetData></worksheet>"),
        ),
        (
            "xl/worksheets/sheet2.xml",
            "<worksheet><sheetData><row><c><v>99</v></c></row></sheetData></worksheet>",
        ),
    ])
}

const XLSX_STRINGS: &str = "<si><t>Artikel</t></si><si><r><t>Ab</t></r><r><t> Datum</t></r></si>";
const XLSX_ROWS: &str = "\
    <row r='2'><c r='B2' t='s'><v>0</v></c><c r='C2' t='s'><v>1</v></c></row>\
    <row r='3'><c r='B3' t='inlineStr'><is><t>Tee</t></is></c><c r='C3' s='1'><v>45658</v></c></row>\
    <row r='4'><c r='C4'><v>0.30000000000000004</v></c></row>";

fn pptx() -> Vec<u8> {
    office(&[
        (
            "_rels/.rels",
            &relations(&[("r1", "officeDocument", "ppt/presentation.xml")]),
        ),
        (
            "ppt/_rels/presentation.xml.rels",
            &relations(&[
                ("x", "slide", "slides/slide1.xml"),
                ("y", "slide", "slides/slide2.xml"),
            ]),
        ),
        (
            "ppt/presentation.xml",
            // The order here counts, not the file names.
            "<p:presentation><p:sldIdLst><p:sldId id='256' r:id='y'/><p:sldId id='257' r:id='x'/></p:sldIdLst></p:presentation>",
        ),
        (
            "ppt/slides/slide1.xml",
            "<p:sld><p:sp><p:nvPr><p:ph type='title'/></p:nvPr><a:p><a:r><a:t>Zweite</a:t></a:r></a:p></p:sp></p:sld>",
        ),
        (
            "ppt/slides/slide2.xml",
            "<p:sld><p:sp><p:nvPr><p:ph type='ctrTitle'/></p:nvPr><a:p><a:r><a:t>Erste</a:t></a:r></a:p></p:sp>\
             <p:sp><p:nvPr><p:ph idx='1'/></p:nvPr><a:p><a:r><a:t>Punkt</a:t></a:r></a:p>\
             <a:p><a:pPr lvl='1'/><a:r><a:t>Unterpunkt</a:t></a:r></a:p></p:sp>\
             <a:tbl><a:tr><a:tc><a:p><a:r><a:t>K</a:t></a:r></a:p></a:tc></a:tr><a:tr><a:tc><a:p><a:r><a:t>W</a:t></a:r></a:p></a:tc></a:tr></a:tbl></p:sld>",
        ),
    ])
}

#[test]
fn pdf_text_and_page_count() {
    let page = extract(pdf(&[
        text_page("The first page has text."),
        text_page("And so does the second one."),
    ]))
    .unwrap();
    let text = page.markdown.unwrap();
    assert!(text.contains("The first page has text."), "{text}");
    assert!(text.contains("the second one"), "{text}");
    assert_eq!(page.metadata["document_type"], "pdf");
    assert_eq!(page.metadata["pages"], "2");
    assert!(!page.metadata.contains_key("truncated"));
}

#[test]
fn a_scanned_pdf_says_so() {
    let error = extract(pdf(&["0 0 612 792 re f".into()])).unwrap_err();
    assert_eq!(error.code, ErrorCode::ExtractFailed);
    assert!(
        error.message.contains("no readable text"),
        "{}",
        error.message
    );
}

#[test]
fn a_long_pdf_is_cut_off_and_says_so() {
    let pages: Vec<_> = (1..=MAX_PDF_PAGES + 2)
        .map(|i| text_page(&format!("This is sheet number x{i}x of many.")))
        .collect();
    let page = extract(pdf(&pages)).unwrap();
    let text = page.markdown.unwrap();
    // Every page once, across the steps the conversion takes.
    for i in 1..=MAX_PDF_PAGES {
        assert_eq!(text.matches(&format!("x{i}x")).count(), 1, "page {i}");
    }
    assert!(!text.contains(&format!("x{}x", MAX_PDF_PAGES + 1)));
    assert_eq!(page.metadata["truncated"], "true");
}

#[test]
fn docx_structure() {
    let page = extract(docx(DOCX_BODY)).unwrap();
    assert_eq!(page.title.as_deref(), Some("Bericht & Plan"));
    assert_eq!(page.metadata["document_type"], "docx");
    assert_eq!(
        page.markdown.unwrap(),
        "## Ziele\n\nSiehe [hier](https://example.com/a).\n\n1. eins\n   - tiefer\n\n\
         | Kopf |  |  |\n| --- | --- | --- |\n| a\\|b | c |"
    );
}

#[test]
fn xlsx_sheets_become_tables() {
    assert_eq!(
        markdown(xlsx(XLSX_STRINGS, XLSX_ROWS)),
        "## Preise\n\n| Artikel | Ab Datum |\n| --- | --- |\n| Tee | 2025-01-01 |\n|  | 0.3 |"
    );
}

#[test]
fn pptx_slides_in_order() {
    assert_eq!(
        markdown(pptx()),
        "## Erste\n\n- Punkt\n   - Unterpunkt\n\n| K |\n| --- |\n| W |\n\n## Zweite"
    );
}

#[test]
fn small_files_that_unpack_to_much_are_stopped() {
    let started = std::time::Instant::now();
    // 80 MB of spaces in the main part.
    let error = extract(docx(&" ".repeat(80 << 20))).unwrap_err();
    assert_eq!(error.code, ErrorCode::PayloadTooLarge);

    // One long string shown by every cell.
    let long = format!("<si><t>{}</t></si>", "wort ".repeat(6000));
    let row = format!("<row>{}</row>", "<c t='s'><v>0</v></c>".repeat(50));
    let page = extract(xlsx(&long, &row.repeat(1000))).unwrap();
    assert_eq!(page.metadata["truncated"], "true");
    assert!(page.markdown.unwrap().len() < 5 << 20);

    // A cell in the last column of every row, and very wide merged cells.
    let far = "<row><c r='XFD1'><v>1</v></c><c r='IV1'><v>1</v></c></row>".repeat(50_000);
    assert_eq!(
        extract(xlsx("", &far)).unwrap().metadata["truncated"],
        "true"
    );
    let wide = "<w:tr><w:tc><w:tcPr><w:gridSpan w:val='99999'/></w:tcPr><w:p/></w:tc></w:tr>";
    let wide = format!("<w:tbl>{}</w:tbl>", wide.repeat(50_000));
    assert_eq!(extract(docx(&wide)).unwrap().metadata["truncated"], "true");

    extract(docx(&"<w:p><w:tbl>".repeat(200_000))).unwrap();
    assert!(started.elapsed().as_secs() < 60);
}

#[test]
fn oversized_and_unknown_files_are_refused() {
    let mut big = b"%PDF-1.7".to_vec();
    big.resize(MAX_DOCUMENT_BYTES + 1, b' ');
    assert_eq!(extract(big).unwrap_err().code, ErrorCode::PayloadTooLarge);
    let archive = office(&[("readme.txt", "hello")]);
    assert_eq!(extract(archive).unwrap_err().code, ErrorCode::ExtractFailed);
}

fn check(body: Vec<u8>) {
    let is_pdf = body.starts_with(b"%PDF");
    if let Err(e) = extract(body) {
        assert!(!e.message.contains("panicked"), "{}", e.message);
        // Panics of the PDF library are caught; ours should not happen.
        assert!(is_pdf || !e.message.contains("crashed"), "{}", e.message);
        assert!(!e.message.contains("too long"), "{}", e.message);
    }
}

fn samples() -> Vec<Vec<u8>> {
    vec![
        pdf(&[text_page("A page of text."), text_page("Another page.")]),
        docx(DOCX_BODY),
        xlsx(XLSX_STRINGS, XLSX_ROWS),
        pptx(),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn mutated_files_never_panic_or_hang(
        sample in 0usize..4,
        changes in prop::collection::vec((any::<prop::sample::Index>(), any::<u8>()), 1..12),
        cut in prop::option::of(any::<prop::sample::Index>()),
    ) {
        let mut body = samples().swap_remove(sample);
        for (at, byte) in changes {
            let at = at.index(body.len());
            body[at] = byte;
        }
        if let Some(cut) = cut {
            body.truncate(cut.index(body.len()));
        }
        check(body);
    }

    /// Changes inside the compressed parts, which the checksum would otherwise catch.
    #[test]
    fn broken_xml_never_panics(at in any::<prop::sample::Index>(), cut in any::<prop::sample::Index>(), junk in "[<>&/='a-z:0-9]{0,12}") {
        for (kind, xml) in [(0, DOCX_BODY), (1, XLSX_ROWS)] {
            let boundary = |i: usize| (0..=i).rev().find(|i| xml.is_char_boundary(*i)).unwrap();
            let (at, cut) = (boundary(at.index(xml.len())), boundary(cut.index(xml.len())));
            let broken = format!("{}{junk}{}", &xml[..at], &xml[cut..]);
            check(if kind == 0 { docx(&broken) } else { xlsx(XLSX_STRINGS, &broken) });
        }
    }
}
