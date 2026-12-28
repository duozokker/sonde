//! What a page says about itself in schema.org terms, as JSON-LD or microdata: jobs, products,
//! places, companies, people and articles. Works on any site. The microdata rules are ported
//! from scrapinghub/extruct (BSD-3-Clause).

use crate::web::{self, plain};
use scraper::{ElementRef, Html, Selector};
use serde_json::{Map, Value, json};
use sonde_proto::{Record, SearchTopic, Url};

const MAX_RECORDS: usize = 200;
const MAX_DEPTH: usize = 256;

/// Everything a page states. `html` comes from the extractor, which bounds hostile nesting,
/// and `blocks` are the JSON-LD scripts it cut out.
pub fn records(html: &str, blocks: &[String], page: &Url) -> Vec<Record> {
    let mut found = parsed(blocks.iter().map(String::as_str), page);
    // Pages with both say the same twice.
    if found.is_empty() && html.contains("itemscope") {
        collect(&microdata(html), page, &mut found, 0);
    }
    found
}

/// The JSON-LD of a page as it was fetched.
pub fn json_ld(html: &str, page: &Url) -> Vec<Record> {
    let scripts = html.split("application/ld+json").skip(1);
    parsed(
        scripts.filter_map(|s| web::between(s, ">", "</script>")),
        page,
    )
}

fn parsed<'a>(blocks: impl Iterator<Item = &'a str>, page: &Url) -> Vec<Record> {
    let mut found = Vec::new();
    for block in blocks {
        if let Ok(value) = serde_json::from_str(block.trim()) {
            collect(&value, page, &mut found, 0);
        }
    }
    found
}

fn microdata(html: &str) -> Value {
    let html = Html::parse_document(html);
    let items = Selector::parse("[itemscope]:not([itemprop])").expect("constant");
    html.select(&items).map(|e| item(e, 0)).collect()
}

fn item(element: ElementRef<'_>, depth: usize) -> Value {
    let kind = element.attr("itemtype").unwrap_or_default();
    let kind = kind.trim_end_matches('/').rsplit(['/', '#']).next();
    let mut node = Map::from_iter([("@type".into(), kind.into())]);
    properties(element, &mut node, depth);
    node.into()
}

fn properties(element: ElementRef<'_>, node: &mut Map<String, Value>, depth: usize) {
    if depth > MAX_DEPTH {
        return;
    }
    for child in element.child_elements() {
        let nested = child.attr("itemscope").is_some();
        for name in child
            .attr("itemprop")
            .unwrap_or_default()
            .split_whitespace()
        {
            let value = if nested {
                item(child, depth + 1)
            } else {
                value(child, name)
            };
            match node.get_mut(name) {
                None => _ = node.insert(name.into(), value),
                Some(Value::Array(all)) => all.push(value),
                Some(first) => *first = json!([first.take(), value]),
            }
        }
        if !nested {
            properties(child, node, depth + 1);
        }
    }
}

fn value(element: ElementRef<'_>, name: &str) -> Value {
    let link = matches!(name, "url" | "sameAs" | "availability" | "item");
    let attribute = match element.value().name() {
        "a" | "link" | "area" if link => element.attr("href"),
        "img" => element.attr("src"),
        "data" | "meter" => element.attr("value"),
        "time" => element.attr("datetime"),
        _ => element.attr("content"),
    };
    match attribute {
        Some(value) => value.trim().into(),
        None => element
            .text()
            .flat_map(str::split_whitespace)
            .collect::<Vec<_>>()
            .join(" ")
            .into(),
    }
}

fn collect(value: &Value, page: &Url, found: &mut Vec<Record>, depth: u8) {
    // Where pages nest further things of these kinds.
    const INSIDE: [&str; 11] = [
        "@graph",
        "mainEntity",
        "itemListElement",
        "item",
        "employee",
        "employees",
        "founder",
        "member",
        "department",
        "subOrganization",
        "location",
    ];
    if depth > 8 || found.len() >= MAX_RECORDS {
        return;
    }
    match value {
        Value::Array(all) => all.iter().for_each(|v| collect(v, page, found, depth + 1)),
        Value::Object(node) => {
            let stated = record(value, page).filter(|r| !r.fields.is_empty());
            found.extend(stated.filter(|r| !found.contains(r)));
            let inside = INSIDE.iter().filter_map(|key| node.get(*key));
            inside.for_each(|v| collect(v, page, found, depth + 1));
        }
        _ => {}
    }
}

fn record(node: &Value, page: &Url) -> Option<Record> {
    let kind = one(&node["@type"]).as_str()?;
    let has = |keys: &[&str]| keys.iter().any(|k| !node[*k].is_null());
    let (topic, fields) = match kind {
        "JobPosting" => (SearchTopic::Job, job(node)),
        "Product" | "ProductGroup" | "IndividualProduct" => (SearchTopic::Product, product(node)),
        "Person" => (SearchTopic::Person, person(node)),
        _ if kind.ends_with("Article") || kind.ends_with("Posting") => {
            (SearchTopic::Post, article(node))
        }
        "Corporation" | "NGO" | "OnlineStore" | "OnlineBusiness" => {
            (SearchTopic::Company, business(node, ""))
        }
        _ if kind.ends_with("Organization") => (SearchTopic::Company, business(node, "")),
        // Every trade has a type of its own; what they share is an address to go to.
        _ if has(&["address"])
            && has(&[
                "telephone",
                "geo",
                "openingHours",
                "openingHoursSpecification",
            ]) =>
        {
            (SearchTopic::Place, business(node, kind))
        }
        _ => return None,
    };
    let title = ["title", "name", "headline"].map(|k| one(&node[k]).as_str().unwrap_or_default());
    let link = one(&node["url"]).as_str().and_then(|u| page.join(u).ok());
    let date = node["datePosted"]
        .as_str()
        .or(node["datePublished"].as_str());
    Some(Record {
        topic,
        title: plain(title.into_iter().find(|t| !t.is_empty())?),
        url: link.as_ref().unwrap_or(page).to_string(),
        text: web::markdown(one(&node["description"]).as_str().unwrap_or_default()),
        published_date: date.map(Into::into),
        fields,
        ..Record::default()
    })
}

fn job(node: &Value) -> Map<String, Value> {
    let address = &one(&node["jobLocation"])["address"];
    let town = [&address["addressLocality"], &address["addressRegion"]];
    let town: Vec<_> = town.into_iter().filter_map(Value::as_str).collect();
    let remote = node["jobLocationType"] == "TELECOMMUTE";
    web::fields([
        ("company", name(&node["hiringOrganization"])),
        ("location", town.join(", ").into()),
        ("remote", remote.then_some(true).into()),
        ("salary", salary(one(&node["baseSalary"])).into()),
    ])
}

fn product(node: &Value) -> Map<String, Value> {
    let own = one(&node["offers"]);
    let variant = one(&node["hasVariant"]);
    let offer = if own.is_null() {
        one(&variant["offers"])
    } else {
        own
    };
    let offer = if offer["offers"].is_null() || !offer["lowPrice"].is_null() {
        offer
    } else {
        one(&offer["offers"])
    };
    let detail = one(&offer["priceSpecification"]);
    let stock = one(&offer["availability"])
        .as_str()
        .and_then(|s| s.rsplit('/').next());
    web::fields([
        (
            "price",
            number(any(&[
                (offer, "price"),
                (offer, "lowPrice"),
                (detail, "price"),
            ])),
        ),
        (
            "currency",
            any(&[(offer, "priceCurrency"), (detail, "priceCurrency")]),
        ),
        ("availability", stock.into()),
        ("brand", name(&node["brand"])),
        (
            "gtin",
            any(&["gtin13", "gtin", "gtin14", "gtin12", "gtin8"].map(|k| (node, k))),
        ),
        ("seller", name(&offer["seller"])),
        ("offers", number(any(&[(offer, "offerCount")]))),
    ])
}

fn person(node: &Value) -> Map<String, Value> {
    let mut fields = web::fields([
        ("role", name(&node["jobTitle"])),
        (
            "company",
            name(&any(&[(node, "worksFor"), (node, "affiliation")])),
        ),
        ("email", contact(&node["email"])),
        ("phone", contact(&node["telephone"])),
    ]);
    // The author of a page is no contact yet.
    if !fields.is_empty() {
        let profile = any(&[(node, "sameAs"), (node, "url")]);
        fields.extend(web::fields([("profile_url", profile)]));
    }
    fields
}

fn article(node: &Value) -> Map<String, Value> {
    web::fields([
        ("author", name(&node["author"])),
        (
            "author_url",
            one(&node["author"]).get("url").cloned().into(),
        ),
        ("comments", number(node["commentCount"].clone())),
    ])
}

fn business(node: &Value, kind: &str) -> Map<String, Value> {
    let address = one(&node["address"]);
    let rating = one(&node["aggregateRating"]);
    let street = address.get("streetAddress").unwrap_or(address);
    let last = |v: &Value| Some(v.as_str()?.rsplit('/').next()?.to_owned());
    let specialty: Vec<_> = match &node["medicalSpecialty"] {
        Value::Array(all) => all.iter().filter_map(|v| last(&name(v))).collect(),
        value => last(&name(value)).into_iter().collect(),
    };
    web::fields([
        (
            "address",
            if street.is_object() {
                Value::Null
            } else {
                street.clone()
            },
        ),
        ("postal_code", address["postalCode"].clone()),
        ("city", address["addressLocality"].clone()),
        ("country", name(&address["addressCountry"])),
        ("phone", contact(&node["telephone"])),
        ("email", contact(&node["email"])),
        ("website", one(&node["url"]).clone()),
        ("lat", number(one(&node["geo"])["latitude"].clone())),
        ("lon", number(one(&node["geo"])["longitude"].clone())),
        ("rating", number(rating["ratingValue"].clone())),
        (
            "reviews",
            number(any(&[(rating, "reviewCount"), (rating, "ratingCount")])),
        ),
        ("category", kind.into()),
        ("specialty", specialty.join(", ").into()),
        ("hours", node["openingHours"].clone()),
        ("vat_id", node["vatID"].clone()),
        ("founded", node["foundingDate"].clone()),
        (
            "employees",
            number(name(&any(&[
                (&node["numberOfEmployees"], "value"),
                (node, "numberOfEmployees"),
            ]))),
        ),
    ])
}

/// Lists often hold what other pages state directly.
fn one(value: &Value) -> &Value {
    match value {
        Value::Array(all) => all.first().unwrap_or(&Value::Null),
        value => value,
    }
}

/// The first of these that is there.
fn any(places: &[(&Value, &str)]) -> Value {
    let mut said = places.iter().map(|(node, key)| one(&node[*key]));
    said.find(|v| !v.is_null()).cloned().unwrap_or_default()
}

/// A plain value, or the name of what it stands for.
fn name(value: &Value) -> Value {
    match one(value) {
        Value::Object(node) => one(node.get("name").unwrap_or(&Value::Null)).clone(),
        value => value.clone(),
    }
}

fn contact(value: &Value) -> Value {
    let value = one(value).as_str().unwrap_or_default().trim();
    value
        .trim_start_matches("mailto:")
        .trim_start_matches("tel:")
        .into()
}

/// Shops write numbers as text too.
fn number(value: Value) -> Value {
    let parsed = value.as_str().and_then(|s| s.trim().parse::<f64>().ok());
    parsed.map_or(value, Into::into)
}

fn salary(base: &Value) -> String {
    let value = one(&base["value"]);
    let said = [
        &value["minValue"],
        &value["maxValue"],
        &value["value"],
        value,
    ];
    let said = said.into_iter().filter(|v| v.is_number() || v.is_string());
    let mut pay: Vec<_> = said
        .map(|v| v.as_str().map_or_else(|| v.to_string(), Into::into))
        .collect();
    pay.dedup();
    if pay.is_empty() {
        return String::new();
    }
    let unit = web::text(value, "/unitText").to_lowercase();
    let per = if unit.is_empty() {
        unit
    } else {
        format!(" per {unit}")
    };
    format!("{} {}{per}", pay.join("–"), web::text(base, "/currency"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn page() -> Url {
        Url::parse("https://a.example/x").unwrap()
    }
    fn read(html: &str) -> Vec<Record> {
        records(html, &[], &page())
    }
    fn json(json: &str) -> Vec<Record> {
        json_ld(
            &format!("<script type='application/ld+json'>{json}</script>"),
            &page(),
        )
    }

    #[test]
    fn a_job() {
        let job = &json(
            r#"{"@graph":[{"@type":"WebSite","name":"x"},{"@type":["JobPosting"],
            "title":"Clerk &amp; Co","description":"<p>We use <b>ADDISON</b></p>","datePosted":"2026-12-01",
            "hiringOrganization":{"@type":"Organization","name":"Muster GmbH"},
            "jobLocation":[{"address":{"addressLocality":"Bonn"}}],
            "baseSalary":{"currency":"EUR","value":{"minValue":40000,"maxValue":"50000","unitText":"YEAR"}}}]}"#,
        )[0];
        assert_eq!(
            (job.title.as_str(), job.text.as_str()),
            ("Clerk & Co", "We use **ADDISON**")
        );
        assert_eq!(job.url, "https://a.example/x");
        assert_eq!(job.published_date.as_deref(), Some("2026-12-01"));
        assert_eq!(
            Value::from(job.fields.clone()),
            json!({"company": "Muster GmbH", "location": "Bonn", "salary": "40000–50000 EUR per year"})
        );
    }

    #[test]
    fn a_product_in_both_notations() {
        let wanted =
            json!({"price": 12.9, "currency": "EUR", "availability": "InStock", "brand": "Acme"});
        let script = json(
            r#"{"@type":"Product","name":"Mug","url":"/mug","brand":{"name":"Acme"},
            "offers":[{"price":"12.90","priceCurrency":"EUR","availability":"https://schema.org/InStock"}]}"#,
        );
        let markup = read(
            r#"<div itemscope itemtype="https://schema.org/Product"><a itemprop="url" href="/mug">
            <h1 itemprop="name">Mug</h1></a><div><span itemprop="brand">Acme</span></div>
            <div itemprop="offers" itemscope itemtype="http://schema.org/Offer"><b itemprop="price" content="12.90">12,90 €</b>
            <meta itemprop="priceCurrency" content="EUR"><link itemprop="availability" href="http://schema.org/InStock"></div></div>"#,
        );
        for found in [script, markup] {
            assert_eq!(
                (found[0].title.as_str(), found[0].url.as_str()),
                ("Mug", "https://a.example/mug")
            );
            assert_eq!(Value::from(found[0].fields.clone()), wanted);
        }
    }

    #[test]
    fn a_practice_with_its_people() {
        let found = json(
            r#"{"@type":"MedicalClinic","name":"Praxis Muster","telephone":"tel:+49 228 000000",
            "address":{"streetAddress":"Weg 1","postalCode":"53111","addressLocality":"Bonn"},
            "medicalSpecialty":["https://schema.org/Dermatology"],"geo":{"latitude":"50.7","longitude":7.1},
            "employee":[{"@type":"Person","name":"Dr. Kim Muster","jobTitle":"Dermatologist","email":"mailto:kim@praxis.example"},
            {"@type":"Person","name":"No Role"}]}"#,
        );
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].topic, SearchTopic::Place);
        assert_eq!(found[0].fields["phone"], "+49 228 000000");
        assert_eq!(found[0].fields["specialty"], "Dermatology");
        assert_eq!(found[0].fields["lat"], 50.7);
        assert_eq!(found[1].topic, SearchTopic::Person);
        assert_eq!(found[1].fields["email"], "kim@praxis.example");
    }

    #[test]
    fn a_company_and_an_article() {
        let found = json(
            r#"[{"@type":"Organization","name":"Muster AG","vatID":"DE000000000",
            "numberOfEmployees":{"@type":"QuantitativeValue","value":12}},
            {"@type":"NewsArticle","headline":"Hello","datePublished":"2026-01-02","author":[{"@type":"Person","name":"Kim"}]},
            {"@type":"BreadcrumbList","itemListElement":[{"@type":"ListItem","item":{"name":"Home"}}]}]"#,
        );
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].topic, SearchTopic::Company);
        assert_eq!(found[0].fields["employees"], 12);
        assert_eq!(found[1].topic, SearchTopic::Post);
        assert_eq!(found[1].fields["author"], "Kim");
    }

    proptest! {
        #[test]
        fn any_page_is_survived(
            body in r#"(\{|\}|\[|\]|"|:|,|"@type"|"Product"|"JobPosting"|"offers"|"url"|1){0,40}"#,
            tags in "(<div itemscope itemtype=Product>|<a itemprop=url>|<b itemprop='name x'>|</div>|</b>|x){0,30}",
        ) {
            json(&body);
            read(&tags);
        }
    }
}
