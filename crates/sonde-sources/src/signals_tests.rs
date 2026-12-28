use super::*;
use proptest::prelude::*;

fn matcher(terms: &[&str]) -> Matcher {
    let look_for = terms.iter().map(|t| (*t).to_owned()).collect();
    Matcher::new(&Signal {
        name: "Acme".into(),
        look_for,
    })
    .unwrap()
}

fn find(terms: &[&str], text: &str, html: &str) -> Option<Hit> {
    let url = Url::parse("https://www.acme-friends.example/").unwrap();
    matcher(terms).find(&Page {
        url: &url,
        text,
        html,
    })
}

#[test]
fn every_place_gives_its_proof_and_the_hardest_wins() {
    let html = r#"<a href="https://portal.acme.example/login">Portal</a>
        <img src="/img/csm_Acme_Partner_712.png" alt=""><script src="//cdn.acme.example/w.js"></script>"#;
    let place = |terms: &[&str]| {
        find(terms, "We work with Acme every day.", html)
            .unwrap()
            .place
    };
    assert_eq!(place(&["acme"]), "script");
    assert_eq!(place(&["link:acme"]), "link");
    assert_eq!(place(&["image:acme partner"]), "image");
    assert_eq!(place(&["text:acme"]), "text");
    let hit = find(&["portal.acme.example"], "", html).unwrap();
    assert_eq!(
        hit.snippet,
        r#"<a href="https://portal.acme.example/login">"#
    );
    assert!(find(&["dns:acme"], "acme", html).is_none());
}

#[test]
fn code_only_proves_hosts_and_what_was_asked_for() {
    let html = r#"<script>{"brands":["Acme","Other"],"u":"https://w.acme.example/x"}</script>"#;
    assert!(find(&["acme"], "", html).is_none());
    assert_eq!(find(&["script:acme"], "", html).unwrap().place, "script");
    assert!(find(&["w.acme.example"], "", html).is_some());
}

#[test]
fn words_end_where_they_end_unless_a_star_opens_them() {
    assert!(find(&["acme"], "Acmeology", "").is_none());
    assert!(find(&["acme*"], "Acmeology", "").is_some());
    assert!(find(&["acme one"], "", r#"<img src="acme-one.png">"#).is_some());
    // The name of the site itself is no sign.
    assert!(
        find(
            &["acme"],
            "",
            r#"<a href="https://www.acme-friends.example/x">x</a>"#
        )
        .is_none()
    );
}

#[test]
fn negated_and_far_words_do_not_count() {
    assert!(find(&["acme"], "Wir arbeiten nicht mit Acme.", "").is_none());
    assert!(find(&["acme"], "No paper. Acme does it all.", "").is_some());
    assert!(find(&["acme"], "Not Acme? Yes, we do use Acme now.", "").is_some());
    let far = format!("Publisher news {} payroll", "x ".repeat(200));
    assert!(find(&["publisher ~ payroll"], &far, "").is_none());
    assert!(find(&["publisher ~ payroll"], "Payroll by Publisher", "").is_some());
}

#[test]
fn picture_credits_are_no_sign() {
    let credits = "Bildquellen: Übung GmbH, Acme GmbH, Other Ltd.";
    assert!(find(&["acme"], credits, "").is_none());
    let hit = find(&["acme"], &format!("Partner: Acme. {credits}"), "").unwrap();
    assert!(hit.snippet.starts_with("Partner: Acme."));
    let later = format!("{credits} {} We use Acme.", "ü ".repeat(CREDIT_LIST / 3));
    assert!(find(&["acme"], &later, "").is_some());
}

#[test]
fn likely_pages_name_the_product_or_a_portal() {
    let page = Url::parse("https://a.example/").unwrap();
    let link = |url: &str, text: &str| PageLink {
        url: url.into(),
        text: text.into(),
    };
    let links = [
        link("https://a.example/anfahrt", "Anfahrt"),
        link("https://a.example/privacy", "Privacy"),
        link("https://a.example/portal", "Client portal"),
        link("https://a.example/x", "Our Acme setup"),
        link("https://a.example/portal#top", "Client portal"),
        link("https://a.example/portal.pdf", "Portal"),
        link("https://b.example/portal", "Portal"),
    ];
    let got = likely(&links, &page, &[&matcher(&["acme"])], 9);
    let got: Vec<_> = got.iter().map(Url::path).collect();
    assert_eq!(got, ["/x", "/portal", "/privacy", "/anfahrt"]);
}

#[test]
fn images_without_any_name_are_told() {
    let url = Url::parse("https://a.example/").unwrap();
    let html = r#"<img src="/logo3.png"><img src="/8f2c.jpg" alt=""><img src="/acme.png"><img src="/1.png" alt="Our team">"#;
    let got = mute_images(&Page {
        url: &url,
        text: "",
        html,
    });
    assert_eq!(
        got,
        ["https://a.example/logo3.png", "https://a.example/8f2c.jpg"]
    );
}

proptest! {
    #[test]
    fn any_page_and_any_term_are_safe(term in ".{0,20}", text in ".{0,200}", html in "[<>a-z\"'=/ é!-]{0,200}") {
        if let Ok(m) = Matcher::new(&Signal { name: String::new(), look_for: vec![term] }) {
            let url = Url::parse("https://a.example/").unwrap();
            m.find(&Page { url: &url, text: &text, html: &html });
        }
    }
}
