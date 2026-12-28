//! Charset detection: BOM, then HTTP header, then `<meta>`, with the two common
//! server misconfigurations corrected from the bytes themselves.

use std::borrow::Cow;

use encoding_rs::{Encoding, UTF_8, UTF_16BE, UTF_16LE, WINDOWS_1252, X_USER_DEFINED};

use crate::prepass::{comment_end, parse_tag};

const PRESCAN: usize = 4096;

/// Decodes `body` to UTF-8 and reports the encoding used.
pub(crate) fn decode<'a>(
    body: &'a [u8],
    content_type: Option<&str>,
) -> (Cow<'a, str>, &'static Encoding) {
    if let Some((encoding, bom)) = Encoding::for_bom(body) {
        let (text, _) = encoding.decode_without_bom_handling(&body[bom..]);
        return (text, encoding);
    }
    let encoding = choose(body, content_type);
    let (text, _) = encoding.decode_without_bom_handling(body);
    (text, encoding)
}

fn choose(body: &[u8], content_type: Option<&str>) -> &'static Encoding {
    let header = content_type.and_then(header_charset);
    let meta = || meta_charset(&body[..body.len().min(PRESCAN)]);
    let declared = header.or_else(meta);
    // `from_utf8` is only worth running when the answer can change the outcome.
    let utf8 = || std::str::from_utf8(body).is_ok();
    match declared {
        None if utf8() => UTF_8,
        None => WINDOWS_1252,
        // "ISO-8859-1" server default on a UTF-8 page: would read as `Ã„`.
        Some(e) if e == WINDOWS_1252 && !body.is_ascii() && utf8() => UTF_8,
        // "utf-8" server default on a single-byte page: would read as `�`.
        Some(e) if e == UTF_8 && !utf8() && !has_multibyte_utf8(body) => {
            match header.and_then(|_| meta()) {
                Some(m) if m != UTF_8 => m,
                _ => WINDOWS_1252,
            }
        }
        Some(e) => e,
    }
}

fn has_multibyte_utf8(body: &[u8]) -> bool {
    body.utf8_chunks().any(|c| !c.valid().is_ascii())
}

fn header_charset(content_type: &str) -> Option<&'static Encoding> {
    content_type.split(';').skip(1).find_map(|param| {
        let (key, value) = param.split_once('=')?;
        if !key.trim().eq_ignore_ascii_case("charset") {
            return None;
        }
        Encoding::for_label(value.trim().trim_matches(['"', '\'']).as_bytes())
    })
}

/// A declaration read as ASCII can never truthfully name UTF-16.
fn from_declaration(label: &str) -> Option<&'static Encoding> {
    let e = Encoding::for_label(label.trim().as_bytes())?;
    Some(if e == UTF_16LE || e == UTF_16BE {
        UTF_8
    } else if e == X_USER_DEFINED {
        WINDOWS_1252
    } else {
        e
    })
}

fn meta_charset(head: &[u8]) -> Option<&'static Encoding> {
    let s = encoding_rs::mem::decode_latin1(head);
    let mut i = 0;
    while let Some(off) = s[i..].find('<') {
        let lt = i + off;
        let rest = &s[lt..];
        if rest.starts_with("<!--") {
            i = comment_end(&s, lt);
            continue;
        }
        if rest.starts_with("<?xml") {
            let decl = &rest[..rest.find('>').unwrap_or(rest.len())];
            if let Some(found) = after_key(decl, "encoding").and_then(from_declaration) {
                return Some(found);
            }
        }
        if !s
            .as_bytes()
            .get(lt + 1)
            .is_some_and(u8::is_ascii_alphabetic)
        {
            i = lt + 1;
            continue;
        }
        let tag = parse_tag(&s, lt + 1)?;
        i = tag.end;
        if !tag.name.eq_ignore_ascii_case("meta") {
            continue;
        }
        if let Some(found) = tag.attr("charset").and_then(from_declaration) {
            return Some(found);
        }
        if tag
            .attr("http-equiv")
            .is_some_and(|v| v.eq_ignore_ascii_case("content-type"))
            && let Some(found) = tag
                .attr("content")
                .and_then(|c| after_key(c, "charset"))
                .and_then(from_declaration)
        {
            return Some(found);
        }
    }
    None
}

/// The value of `key=value` inside `text`, optionally quoted.
fn after_key<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let at = text.to_ascii_lowercase().find(key)? + key.len();
    let value = text[at..]
        .trim_start()
        .strip_prefix('=')?
        .trim_start()
        .trim_start_matches(['"', '\'']);
    let end = value
        .find(|c: char| c.is_ascii_whitespace() || matches!(c, '"' | '\'' | ';' | '?' | '>'))
        .unwrap_or(value.len());
    Some(&value[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(body: &[u8], ct: Option<&str>) -> (String, &'static str) {
        let (t, e) = decode(body, ct);
        (t.into_owned(), e.name())
    }

    #[test]
    fn detects_every_source() {
        let latin = b"\xC4rzte \x80 Stra\xDFe";
        let want = "Ärzte € Straße";
        for ct in [
            Some("text/html; charset=windows-1252"),
            Some("text/html; Charset=\"ISO-8859-1\""),
            Some("text/html; charset=utf-8"),
            None,
        ] {
            assert_eq!(text(latin, ct), (want.into(), "windows-1252"), "{ct:?}");
        }
        let meta =
            b"<meta http-equiv=\"Content-Type\" content=\"text/html; charset=iso-8859-15\">\xA4";
        assert!(text(meta, None).0.ends_with('€'));
        assert_eq!(text(b"<meta charset=latin1>\xDF", None).1, "windows-1252");
        assert_eq!(
            text(
                b"<?xml version=\"1.0\" encoding=\"ISO-8859-1\"?><a>\xDF</a>",
                None
            )
            .1,
            "windows-1252"
        );
        assert_eq!(text("\u{feff}ß".as_bytes(), None), ("ß".into(), "UTF-8"));
        assert_eq!(text(b"\xFF\xFEa\0", None), ("a".into(), "UTF-16LE"));
    }

    #[test]
    fn utf8_mislabelled_as_latin1_is_not_mojibake() {
        let got = text("Ärzte".as_bytes(), Some("text/html; charset=ISO-8859-1"));
        assert_eq!(got, ("Ärzte".into(), "UTF-8"));
    }
}
