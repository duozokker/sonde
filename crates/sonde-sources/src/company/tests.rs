use super::*;
use proptest::prelude::*;

fn asked(query: &str, location: Option<&str>) -> Ask {
    let mut req = SearchRequest::new(query);
    req.location = location.map(str::to_owned);
    ask(&req)
}

#[test]
fn understands_what_is_asked_for() {
    let site = |u: &str| Ask::Site(Url::parse(u).unwrap());
    assert_eq!(
        asked("https://www.muster.example/kontakt", None),
        site("https://www.muster.example/")
    );
    assert_eq!(
        asked("company behind muster.example", None),
        site("https://muster.example/")
    );
    let named = |w: &str, p: Option<&str>| Ask::Named {
        what: w.into(),
        place: p.map(str::to_owned),
    };
    assert_eq!(
        asked("all tax firms in Mannheim", None),
        named("tax firms", Some("Mannheim"))
    );
    assert_eq!(
        asked("Steuerberater", Some(" Bonn ")),
        named("Steuerberater", Some("Bonn"))
    );
    assert_eq!(asked("Muster GmbH", None), named("Muster GmbH", None));
}

#[test]
fn a_trade_is_not_a_name() {
    let german = |q: &str| trade::trade(q).map(|t| t.german);
    assert_eq!(german("tax firms"), Some("Steuerberater"));
    assert_eq!(german("Steuerberatungskanzleien"), Some("Steuerberater"));
    assert_eq!(german("Zahnärzte"), Some("Zahnarzt"));
    assert_eq!(german("IT companies"), Some("Software"));
    assert_eq!(german("Bäckerei Muster"), None);
    assert_eq!(german("Italiener"), None);
}

#[test]
fn finds_the_legal_form() {
    for (name, form) in [
        ("Muster GmbH & Co. KG", Some("GmbH & Co. KG")),
        ("Muster AG", Some("AG")),
        (
            "Muster UG (haftungsbeschränkt)",
            Some("UG (haftungsbeschränkt)"),
        ),
        ("Muster & Partner PartG mbB", Some("PartG mbB")),
        ("Muster e.K.", Some("e.K.")),
        ("Erika Muster", None),
        ("AGENTUR Muster", None),
    ] {
        assert_eq!(legal_form(name), form, "{name}");
    }
}

#[test]
fn text_has_one_line_per_block_and_no_scripts() {
    let html = "<script>x</script><p>M&uuml;ller &amp; S&#246;hne<br>Weg&nbsp;1</p><!-- no --><div>a <b>b</b>\n c</div>";
    assert_eq!(visible(html), "Müller & Söhne\nWeg 1\na b c");
}

proptest! {
    /// Pages are hostile: every parser takes any of them.
    #[test]
    fn no_page_breaks_a_parser(noise in "\\PC{0,80}", tail in "[A-Za-zäöüß0-9 .,:()&;<>/\n-]{0,120}") {
        let url = Url::parse("https://muster.example/impressum").unwrap();
        let html = format!("<h1>Impressum</h1>{noise}<p>Muster GmbH<br>Weg 1<br>68159 Ort</p>Geschäftsführer: {tail}HRB {noise}");
        let _ = imprint::parse(&crate::page::Page::new(&html, url));
        let _ = visible(&noise);
        let _ = asked(&noise, None);
        let _ = trade::trade(&tail);
    }
}
