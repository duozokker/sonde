//! Every ad a company runs on Google, from the Ads Transparency Center. Ported from
//! block-town/google-ads-transparency-mcp (MIT).

use crate::web::{self, between};
use futures_util::future::join_all;
use serde_json::{Value, json};
use sonde_proto::{
    FetchRequest, Fetcher, HttpMethod, Record, SearchRequest, SearchTopic, Sensitive, SondeError,
    SondeResult, Source, Url, async_trait,
};
use std::cmp::Reverse;

const SITE: &str = "https://adstransparency.google.com";

pub(crate) struct GoogleAds;

async fn rpc(http: &dyn Fetcher, method: &str, ask: Value) -> SondeResult<Value> {
    let form = web::with_query("https://form.invalid", &[("f.req", &ask.to_string())])?;
    let mut req = FetchRequest::new(web::url(&format!("{SITE}/anji/_/rpc/{method}?authuser="))?);
    req.method = HttpMethod::Post;
    req.only_asks = true;
    let kind = "application/x-www-form-urlencoded;charset=UTF-8";
    req.headers.push("content-type", kind);
    req.body = Some(Sensitive::new(form.query().unwrap_or_default()));
    web::json(http, req).await
}

/// ISO 3166 code of a country and Google's number for it: 2000 plus the ISO one.
fn country(name: &str) -> SondeResult<(&'static str, u32)> {
    Ok(match name.trim().to_lowercase().as_str() {
        "de" | "germany" | "deutschland" => ("DE", 2276),
        "at" | "austria" | "österreich" => ("AT", 2040),
        "ch" | "switzerland" | "schweiz" => ("CH", 2756),
        "us" | "usa" | "united states" => ("US", 2840),
        "gb" | "uk" | "united kingdom" => ("GB", 2826),
        "fr" | "france" => ("FR", 2250),
        "it" | "italy" => ("IT", 2380),
        "es" | "spain" => ("ES", 2724),
        "nl" | "netherlands" => ("NL", 2528),
        "pl" | "poland" => ("PL", 2616),
        _ => {
            let error = SondeError::invalid("ads can be narrowed to a few countries only");
            return Err(error
                .with_fix("Use DE, AT, CH, US, GB, FR, IT, ES, NL or PL, or leave location out."));
        }
    })
}

/// Of Google's suggestions the one that bears the name, is from the country and runs the most
/// ads. Groups have an entry per country and often forgotten ones with a single ad.
fn best(suggestions: &Value, name: &str, code: Option<&str>) -> Option<String> {
    let name = name.trim().to_lowercase();
    let all = suggestions["1"].as_array()?.iter().map(|s| &s["1"]);
    let found = all.filter(|a| a["2"].is_string()).min_by_key(|a| {
        let theirs = web::text(a, "/1").to_lowercase();
        let rest = theirs.strip_prefix(&name);
        let named = rest.is_some_and(|r| r.is_empty() || r.starts_with(' '));
        let abroad = code.is_some_and(|code| web::text(a, "/3") != code);
        let ads: u64 = web::text(a, "/4/2/2").parse().unwrap_or(0);
        (!named, abroad, Reverse(ads))
    });
    found.map(|a| web::text(a, "/2").to_owned())
}

/// `who` is a domain, or an advertiser's number.
async fn ads(http: &dyn Fetcher, who: &str, req: &SearchRequest) -> SondeResult<Vec<Record>> {
    let mut filter = match who.contains('.') {
        true => json!({"12": {"1": who, "2": true}}),
        false => json!({"12": {"1": "", "2": true}, "13": {"1": [who]}}),
    };
    if let Some(name) = &req.location {
        filter["8"] = json!([country(name)?.1]);
    }
    let ask = json!({"2": req.max_results.min(100), "3": filter, "7": {"1": 1}});
    let answer = rpc(http, "SearchService/SearchCreatives", ask).await?;
    let list = answer["1"].as_array().into_iter().flatten();
    let full = list.map(|ad| async move {
        let mut record = record(ad);
        if let Ok(url) = web::url(web::text(ad, "/3/1/4"))
            && let Ok(script) = web::page(http, url).await
        {
            describe(&mut record, &String::from_utf8_lossy(&script.body));
        }
        record
    });
    Ok(join_all(full).await)
}

fn record(ad: &Value) -> Record {
    let seen = |key: &str| {
        let seconds = web::text(&ad[key], "/1").parse().ok();
        seconds.and_then(web::day)
    };
    let (advertiser, id) = (web::text(ad, "/1"), web::text(ad, "/2"));
    let name = web::text(ad, "/12");
    let last = seen("7");
    Record {
        topic: SearchTopic::Ad,
        title: format!("Ad by {name}"),
        url: format!("{SITE}/advertiser/{advertiser}/creative/{id}"),
        text: String::new(),
        published_date: seen("6"),
        fields: web::fields([
            ("advertiser", name.into()),
            ("platform", "google".into()),
            ("first_seen", seen("6").into()),
            ("last_seen", last.into()),
            ("days_shown", ad["13"].clone()),
            ("landing_url", ad["14"].clone()),
            (
                "image_url",
                between(web::text(ad, "/3/3/2"), "src=\"", "\"").into(),
            ),
        ]),
        ..Record::default()
    }
}

/// Text ads come as a script that draws them. Its data holds headline, address and text.
fn describe(ad: &mut Record, script: &str) {
    let plain = unescape(script);
    let Some(data) = plain.split("data-p=\"").nth(1) else {
        return;
    };
    let data = data
        .split("\">")
        .next()
        .unwrap_or_default()
        .replace("&quot;", "\"");
    let strings: Vec<_> = data.split('"').skip(1).step_by(2).collect();
    // Two layouts: `[headline, text, address]`, and `{number: [.., headline, address, text]}`.
    let (headline, text, address) = match strings[..] {
        [key, headline, address, text, ..] if key.bytes().all(|b| b.is_ascii_digit()) => {
            (headline, text, address)
        }
        [headline, text, address, ..] => (headline, text, address),
        _ => return,
    };
    ad.title = web::plain(headline);
    ad.text = web::plain(text);
    ad.fields.insert("landing_url".into(), address.into());
}

/// `\x22` and `\\x22` to `"`.
fn unescape(script: &str) -> String {
    let mut parts = script.split("\\x");
    let mut out = parts
        .next()
        .unwrap_or_default()
        .trim_end_matches('\\')
        .to_owned();
    for part in parts {
        let code = part
            .get(..2)
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        let rest = if code.is_some() { &part[2..] } else { part };
        out.extend(code.map(char::from));
        out.push_str(rest.trim_end_matches('\\'));
    }
    out
}

#[async_trait]
impl Source for GoogleAds {
    fn name(&self) -> &'static str {
        "google_ads"
    }
    fn topics(&self) -> &'static [SearchTopic] {
        &[SearchTopic::Ad]
    }
    /// The query is the advertiser: a domain, which is exact, or a name.
    async fn find(&self, req: &SearchRequest, http: &dyn Fetcher) -> SondeResult<Vec<Record>> {
        if let Some(domain) = web::domain(req) {
            return ads(http, domain, req).await;
        }
        let code = req.location.as_deref().map(country).transpose()?;
        let ask = json!({"1": req.query, "2": 10, "3": 10});
        let suggestions = rpc(http, "SearchService/SearchSuggestions", ask).await?;
        match best(&suggestions, &req.query, code.map(|c| c.0)) {
            Some(id) => ads(http, &id, req).await,
            None => Ok(Vec::new()),
        }
    }
    fn reads(&self, url: &Url) -> bool {
        url.as_str().starts_with(&format!("{SITE}/advertiser/AR"))
    }
    async fn read(
        &self,
        url: &Url,
        _: Option<usize>,
        http: &dyn Fetcher,
    ) -> SondeResult<Vec<Record>> {
        let parts: Vec<_> = url.path_segments().into_iter().flatten().collect();
        let mut req = SearchRequest::new("");
        req.max_results = 100;
        let mut all = ads(http, parts[1], &req).await?;
        if let Some(id) = parts.get(3) {
            all.retain(|ad| ad.url.ends_with(id));
        }
        Ok(all)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_image_ad() {
        let ad = record(
            &json!({"1": "AR1", "2": "CR2", "4": 1, "12": "Muster AG", "13": 75, "14": "muster.example",
            "3": {"3": {"2": "<img src=\"https://images.example/1\" height=\"1\">"}},
            "6": {"1": "1792047455"}, "7": {"1": "1798443623"}}),
        );
        assert_eq!(
            ad.url,
            "https://adstransparency.google.com/advertiser/AR1/creative/CR2"
        );
        assert_eq!(ad.fields["image_url"], "https://images.example/1");
        assert_eq!(ad.fields["first_seen"], "2026-10-15");
        assert_eq!(ad.fields["last_seen"], "2026-12-28");
    }

    #[test]
    fn the_advertiser_meant() {
        let one = |name, id, country, ads| json!({"1": {"1": name, "2": id, "3": country, "4": {"2": {"2": ads}}}});
        let all = json!({"1": [one("ACME", "AR1", "FR", "1"), one("Acmeville", "AR2", "DE", "900"),
            one("Acme SRL", "AR3", "IT", "600"), one("Acme GmbH", "AR4", "DE", "300"), {"2": {"1": "acme.example"}}]});
        assert_eq!(best(&all, "acme", Some("DE")).as_deref(), Some("AR4"));
        assert_eq!(best(&all, "acme", None).as_deref(), Some("AR3"));
        assert_eq!(best(&json!({}), "acme", None), None);
    }

    #[test]
    fn text_ads_in_both_layouts() {
        for script in [
            r#"'\\x3cdiv data-p\x3d\x22%.@.null,[{&quot;36&quot;:[null,&quot;Payroll &amp; Tax&quot;,&quot;muster.example/&quot;,&quot;Try it.&quot;]}]\x22\x3e'"#,
            r#"data-p="%.@.[1,[&quot;Payroll &amp; Tax&quot;,&quot;Try it.&quot;,&quot;muster.example/&quot;]]">"#,
        ] {
            let mut ad = Record::default();
            describe(&mut ad, script);
            assert_eq!(
                (ad.title.as_str(), ad.text.as_str()),
                ("Payroll & Tax", "Try it.")
            );
            assert_eq!(ad.fields["landing_url"], "muster.example/");
        }
    }
}
