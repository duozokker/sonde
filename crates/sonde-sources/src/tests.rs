use super::*;
use proptest::prelude::*;
use sonde_proto::{SondeRuntime, mock::MockRuntime};

struct Fixed(&'static str, Result<Vec<Record>, ErrorCode>);

#[async_trait]
impl Source for Fixed {
    fn name(&self) -> &'static str {
        self.0
    }
    fn topics(&self) -> &'static [SearchTopic] {
        &[SearchTopic::Company]
    }
    async fn find(&self, _: &SearchRequest, _: &dyn Fetcher) -> SondeResult<Vec<Record>> {
        self.1.clone().map_err(|code| SondeError::new(code, "down"))
    }
    fn reads(&self, url: &Url) -> bool {
        url.host_str() == Some(self.0)
    }
    async fn read(&self, _: &Url, _: &dyn Fetcher) -> SondeResult<Vec<Record>> {
        self.1.clone().map_err(|code| SondeError::new(code, "down"))
    }
}

fn record(url: &str, field: (&str, &str)) -> Record {
    Record {
        url: url.into(),
        title: url.into(),
        fields: [(field.0.to_owned(), field.1.into())].into_iter().collect(),
        ..Record::default()
    }
}

fn sources(list: Vec<Fixed>) -> Sources {
    let rt = MockRuntime::default();
    let mut s = Sources::new(rt.fetcher(), rt.search());
    s.list = list.into_iter().map(|f| Box::new(f) as _).collect();
    s
}

fn company() -> SearchRequest {
    let mut req = SearchRequest::new("example");
    req.topic = SearchTopic::Company;
    req
}

#[tokio::test]
async fn sources_complete_each_other_and_one_failure_is_reported() {
    let a = Fixed(
        "a",
        Ok(vec![
            record("x", ("city", "Bonn")),
            record("y", ("city", "Ulm")),
        ]),
    );
    let b = Fixed("b", Ok(vec![record("x", ("vat_id", "DE1"))]));
    let c = Fixed("c", Err(ErrorCode::UpstreamFailed));
    let found = sources(vec![a, b, c]).search(&company()).await.unwrap();
    assert_eq!(found.results.len(), 2);
    assert_eq!(found.results[0].fields["city"], "Bonn");
    assert_eq!(found.results[0].fields["vat_id"], "DE1");
    assert_eq!(found.engines_used, ["a", "b"]);
    assert_eq!(found.engines_failed[0].engine, "c");
}

#[test]
fn a_place_is_known_by_its_phone_and_a_colleague_is_not() {
    let hits = |topic| {
        let mut a = record("a", ("phone", "0761 000 1234"));
        let mut b = record("b", ("phone", "+49 761 0001234"));
        (a.topic, b.topic) = (topic, topic);
        b.fields.insert("email".into(), "info@a.example".into());
        merged(vec![("x", vec![a]), ("y", vec![b])])
    };
    let place = hits(SearchTopic::Place);
    assert_eq!(place.len(), 1);
    assert_eq!(place[0].fields["email"], "info@a.example");
    assert_eq!(hits(SearchTopic::Person).len(), 2);
}

#[test]
fn one_firm_under_two_addresses_is_one_hit() {
    let firm = |url: &str, title: &str, code: &str| Record {
        topic: SearchTopic::Company,
        title: title.into(),
        ..record(url, ("postal_code", code))
    };
    let staff = |name: &str, mut firm: Record| {
        firm.fields.insert("people".into(), json!([name]));
        firm
    };
    let a = vec![
        staff("Kim", firm("a/1", "Muster & Co. GmbH", "68159")),
        firm("a/2", "Ohne Ort", ""),
    ];
    let b = vec![
        staff("Jo", firm("b/1", "MUSTER & Co GmbH", "68159")),
        firm("b/2", "Ohne Ort", ""),
    ];
    let c = vec![firm("c/1", "Muster & Co. GmbH", "10115")];
    let branch = |address: &str| {
        let mut branch = firm("", "Muster Markt", "68159");
        branch.topic = SearchTopic::Place;
        branch.fields.insert("address".into(), address.into());
        super::firm(&branch)
    };
    assert_eq!(branch("Musterstr. 5"), branch("Musterstraße 5"));
    assert_ne!(branch("Musterstr. 5"), branch("Musterstr. 7"));
    assert_eq!(branch(""), None);
    let one = |name: &str| super::firm(&firm("", name, "68159"));
    assert_eq!(one("Dr. Erika Muster"), one("Muster Erika Steuerberaterin"));
    assert_ne!(one("Muster Steuerberater"), one("Muster Rechtsanwälte"));
    let got = merged(vec![("a", a), ("b", b), ("c", c)]);
    let urls: Vec<_> = got.iter().map(|h| h.url.as_str()).collect();
    assert_eq!(urls, ["a/1", "c/1", "a/2", "b/2"]);
    assert_eq!(got[0].fields["also_at"][0], "b/1");
    assert_eq!(got[0].fields["people"], json!(["Kim", "Jo"]));
    assert_eq!(got[0].engines_matched, ["a", "b"]);
}

#[tokio::test]
async fn web_topics_go_to_the_web_and_empty_topics_say_so() {
    let s = sources(vec![Fixed("a", Err(ErrorCode::UpstreamFailed))]);
    let web = s.search(&SearchRequest::new("rust")).await.unwrap();
    assert_eq!(web.engines_used, ["mock"]);
    let mut job = company();
    assert_eq!(
        s.search(&job).await.unwrap_err().code,
        ErrorCode::UpstreamFailed
    );
    job.topic = SearchTopic::Job;
    assert_eq!(
        s.search(&job).await.unwrap_err().code,
        ErrorCode::NotConfigured
    );
}

#[tokio::test]
async fn a_failed_or_unknown_site_falls_back_to_the_page() {
    let url = |host: &str| Url::parse(&format!("https://{host}/1")).unwrap();
    let ok = Fixed("a.example", Ok(vec![record("x", ("author", "Kim"))]));
    let s = sources(vec![ok, Fixed("b.example", Err(ErrorCode::UpstreamFailed))]);
    assert!(s.read(&url("a.example")).await.is_some());
    assert!(s.read(&url("b.example")).await.is_none());
    assert!(s.read(&url("c.example")).await.is_none());
}

#[test]
fn the_town_is_no_part_of_the_trade() {
    let ask = |query: &str, town: Option<&str>| {
        let mut req = SearchRequest::new(query);
        req.topic = SearchTopic::Company;
        req.location = town.map(str::to_owned);
        let got = town_apart(&req);
        (got.query, got.location.unwrap_or_default())
    };
    let is = |a: (String, String), b: (&str, &str)| assert_eq!((&*a.0, &*a.1), b);
    is(ask("plumber bonn", Some("Bonn")), ("plumber", "Bonn"));
    is(ask("plumber in Bonn", Some("Bonn")), ("plumber", "Bonn"));
    is(
        ask("plumber in Bad Homburg", None),
        ("plumber", "Bad Homburg"),
    );
    is(ask("Bonn", Some("Bonn")), ("Bonn", "Bonn"));
    is(
        ask("Made in Germany GmbH", Some("Bonn")),
        ("Made in Germany GmbH", "Bonn"),
    );
    is(
        ask("Made in Germany GmbH", None),
        ("Made in Germany GmbH", ""),
    );
    is(
        ask("Plumbers Bonn GmbH", Some("Bonn")),
        ("Plumbers Bonn GmbH", "Bonn"),
    );
    is(ask("example.de", None), ("example.de", ""));
    is(ask("plumber in", None), ("plumber in", ""));
}

proptest! {
    #[test]
    fn any_question_survives(query in "(in|bonn|[a-z ,.]){0,6}", town in proptest::option::of("[a-z ]{0,8}")) {
        let mut req = SearchRequest::new(&query);
        req.topic = SearchTopic::Place;
        req.location = town;
        prop_assert!(query.trim().is_empty() || !town_apart(&req).query.trim().is_empty());
    }

    #[test]
    fn merging_keeps_every_url_once(lists in prop::collection::vec(prop::collection::vec("[a-e]", 0..6), 0..5)) {
        let mut urls: Vec<_> = lists.iter().flatten().cloned().collect();
        urls.sort();
        urls.dedup();
        let records = |l: &Vec<String>| l.iter().map(|u| record(u, ("k", u))).collect();
        let mut got: Vec<_> = merged(lists.iter().map(|l| ("s", records(l))).collect())
            .into_iter().map(|h| h.url).collect();
        got.sort();
        prop_assert_eq!(got, urls);
    }
}

#[tokio::test]
async fn a_list_cut_short_says_so() {
    let mut part = record("x", ("city", "Bonn"));
    part.cut = true;
    let list = vec![Fixed("a", Ok(vec![part]))];
    let sources = sources(list);
    let found = sources.search(&company()).await.unwrap();
    assert_eq!(found.results.len(), 1);
    assert_eq!(found.engines_failed[0].engine, "a");
    // As many as asked for: nothing is missing.
    let mut one = company();
    one.max_results = 1;
    assert!(
        sources
            .search(&one)
            .await
            .unwrap()
            .engines_failed
            .is_empty()
    );
}
