//! Scripted [`Fetcher`] for unit tests.

use sonde_proto::{
    Bytes, ChallengeKind, ChallengeVerdict, FetchRequest, FetchResponse, Fetcher, HeaderList,
    SearchHit, SondeError, SondeResult, Url, async_trait,
};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

type Outcome = SondeResult<FetchResponse>;

#[derive(Default)]
struct Inner {
    routes: Mutex<Vec<(String, Duration, Outcome)>>,
    requests: Mutex<Vec<FetchRequest>>,
    /// Running now, and the most there ever were.
    in_flight: Mutex<(usize, usize)>,
}

/// Answers by substring of `host/path`; the most recently added route wins.
#[derive(Clone, Default)]
pub struct MockFetcher(Arc<Inner>);

pub fn reply(status: u16, body: &str) -> FetchResponse {
    FetchResponse {
        final_url: Url::parse("https://mock.invalid/").unwrap(),
        status,
        headers: HeaderList::default(),
        body: Bytes::copy_from_slice(body.as_bytes()),
        truncated: false,
        redirects: Vec::new(),
        challenge: ChallengeVerdict::default(),
        elapsed_ms: 1,
    }
}

pub fn blocked(kind: ChallengeKind) -> FetchResponse {
    let mut resp = reply(403, "<title>Just a moment...</title>");
    resp.challenge.kind = kind;
    resp.challenge.confidence = 1.0;
    resp
}

impl MockFetcher {
    pub fn new() -> Self {
        Self::default()
    }
    fn route(self, pattern: &str, delay: Duration, outcome: Outcome) -> Self {
        let mut routes = self.0.routes.lock().unwrap();
        routes.insert(0, (pattern.to_owned(), delay, outcome));
        drop(routes);
        self
    }
    pub fn on(self, pattern: &str, resp: FetchResponse) -> Self {
        self.route(pattern, Duration::ZERO, Ok(resp))
    }
    pub fn slow(self, pattern: &str, delay: Duration, resp: FetchResponse) -> Self {
        self.route(pattern, delay, Ok(resp))
    }
    pub fn fails(self, pattern: &str, error: SondeError) -> Self {
        self.route(pattern, Duration::ZERO, Err(error))
    }
    pub fn shared(&self) -> Arc<dyn Fetcher> {
        Arc::new(self.clone())
    }
    pub fn requests(&self) -> Vec<FetchRequest> {
        self.0.requests.lock().unwrap().clone()
    }
    pub fn peak_in_flight(&self) -> usize {
        self.0.in_flight.lock().unwrap().1
    }
    /// Requests whose `host/path` contains `pattern`.
    pub fn count(&self, pattern: &str) -> usize {
        self.requests()
            .iter()
            .filter(|r| place(&r.url).contains(pattern))
            .count()
    }
}

fn place(url: &Url) -> String {
    format!("{}{}", url.host_str().unwrap_or_default(), url.path())
}

#[async_trait]
impl Fetcher for MockFetcher {
    async fn fetch(&self, req: FetchRequest) -> SondeResult<FetchResponse> {
        let place = place(&req.url);
        self.0.requests.lock().unwrap().push(req);
        let found = self
            .0
            .routes
            .lock()
            .unwrap()
            .iter()
            .find(|(pattern, ..)| place.contains(pattern.as_str()))
            .cloned();
        let (_, delay, outcome) = found.unwrap_or_else(|| panic!("unexpected request to {place}"));
        {
            let mut n = self.0.in_flight.lock().unwrap();
            n.0 += 1;
            n.1 = n.1.max(n.0);
        }
        tokio::time::sleep(delay).await;
        self.0.in_flight.lock().unwrap().0 -= 1;
        outcome
    }
    fn classify(&self, _: u16, _: &HeaderList, _: &[u8]) -> ChallengeVerdict {
        ChallengeVerdict::default()
    }
}

pub fn hits(found: &[(&str, &str, &str)]) -> Vec<SearchHit> {
    found
        .iter()
        .map(|(title, url, snippet)| SearchHit {
            title: (*title).to_owned(),
            url: (*url).to_owned(),
            snippet: (*snippet).to_owned(),
            ..SearchHit::default()
        })
        .collect()
}

/// A Bing result page.
pub fn bing_page(found: &[(&str, &str, &str)]) -> String {
    let results: String = found
        .iter()
        .map(|(title, url, snippet)| {
            format!(
                "<li class=\"b_algo\"><h2><a href=\"{url}\">{title}</a></h2>\
                 <div class=\"b_caption\"><p>{snippet}</p></div></li>"
            )
        })
        .collect();
    format!("<ol id=\"b_results\">{results}</ol>")
}

/// Modelled on what Bing told a datacenter address about `zahnarzt hamburg altona`.
pub const DENTISTS_ELSEWHERE: &[(&str, &str, &str)] = &[
    (
        "Zahnarztpraxis am Rathaus",
        "https://praxis-rathaus.example/",
        "Ihr Zahnarzt in Rangendingen. Termine nach Vereinbarung.",
    ),
    (
        "Zahnarzt Rangendingen",
        "https://zahnarzt-rangendingen.example/",
        "Zahnärzte in 72414 Rangendingen mit Bewertungen.",
    ),
    (
        "Dr. Beck, Zahnarzt",
        "https://dr-beck.example/",
        "Prophylaxe, Implantate und Zahnersatz in Rangendingen.",
    ),
    (
        "Die besten Zahnärzte in Rangendingen",
        "https://aerzte.example/rangendingen",
        "Finden Sie Ihren Zahnarzt.",
    ),
    (
        "Zahnärztlicher Notdienst",
        "https://notdienst.example/",
        "Zahnarzt Notdienst Rangendingen und Hechingen.",
    ),
    (
        "Kinderzahnarzt Rangendingen",
        "https://kinder.example/",
        "Zahnheilkunde für Kinder im Zollernalbkreis.",
    ),
];

/// The same for `steuerberater münchen`.
pub const FIRMS_IN_MAINZ: &[(&str, &str, &str)] = &[
    (
        "Steuerberater Mainz",
        "https://stb-mainz.example/",
        "Ihre Kanzlei in der Mainzer Altstadt.",
    ),
    (
        "Kanzlei Weber",
        "https://weber.example/",
        "Steuerberater und Wirtschaftsprüfer in Mainz.",
    ),
    (
        "Steuerberatung Klein",
        "https://klein.example/",
        "Steuerberatung für Unternehmen in Mainz und Wiesbaden.",
    ),
    (
        "Die besten Steuerberater in Mainz",
        "https://liste.example/mainz",
        "Bewertungen und Öffnungszeiten.",
    ),
    (
        "Steuerkanzlei am Dom",
        "https://dom.example/",
        "Steuerberater, Lohnbuchhaltung, Jahresabschluss. 55116 Mainz.",
    ),
];
