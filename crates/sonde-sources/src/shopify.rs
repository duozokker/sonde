//! Any Shopify shop: its public product search and its whole catalogue.

use crate::web;
use serde_json::Value;
use sonde_proto::{
    Fetcher, Record, SearchRequest, SearchTopic, SondeResult, Source, Url, async_trait,
};

pub(crate) struct Shopify;

fn record(product: &Value, base: &Url, currency: &Value) -> Record {
    let first = &product["variants"][0];
    let link = match web::text(product, "/handle") {
        "" => web::text(product, "/url")
            .split('?')
            .next()
            .unwrap_or_default()
            .to_owned(),
        handle => format!("/products/{handle}"),
    };
    let known = |key: &str| {
        product
            .get(key)
            .or(first.get(key))
            .cloned()
            .unwrap_or_default()
    };
    let price = web::text(&known("price"), "").parse::<f64>().ok();
    let stock = known("available")
        .as_bool()
        .map(|yes| if yes { "InStock" } else { "OutOfStock" });
    let text = web::text(product, "/body_html");
    Record {
        topic: SearchTopic::Product,
        title: web::text(product, "/title").into(),
        url: base.join(&link).map(String::from).unwrap_or_default(),
        text: web::markdown(if text.is_empty() {
            web::text(product, "/body")
        } else {
            text
        }),
        published_date: product["published_at"].as_str().map(Into::into),
        fields: web::fields([
            ("price", price.into()),
            ("currency", currency.clone()),
            ("availability", stock.into()),
            ("brand", product["vendor"].clone()),
        ]),
        ..Record::default()
    }
}

async fn ask(http: &dyn Fetcher, base: &Url, path: &Url, list: &str) -> SondeResult<Vec<Record>> {
    let shop = async {
        web::parse(
            &web::page(http, base.join("/meta.json").ok()?)
                .await
                .ok()?
                .body,
        )
        .ok()
    };
    let (found, shop) = futures_util::join!(web::page(http, path.clone()), shop);
    let found = web::parse(&found?.body)?;
    let currency = shop.map(|s| s["currency"].clone()).unwrap_or_default();
    let list = found
        .pointer(list)
        .and_then(Value::as_array)
        .into_iter()
        .flatten();
    Ok(list.map(|p| record(p, base, &currency)).collect())
}

#[async_trait]
impl Source for Shopify {
    fn name(&self) -> &'static str {
        "shopify"
    }
    fn topics(&self) -> &'static [SearchTopic] {
        &[SearchTopic::Product]
    }
    /// Needs the shop's domain.
    async fn find(&self, req: &SearchRequest, http: &dyn Fetcher) -> SondeResult<Vec<Record>> {
        let Some(domain) = web::domain(req) else {
            return Ok(Vec::new());
        };
        let base = web::url(&format!("https://{domain}/"))?;
        if domain == req.query.trim() {
            let all = web::url(&format!("{base}products.json?limit=250"))?;
            return ask(http, &base, &all, "/products").await;
        }
        let query = [
            ("q", req.query.as_str()),
            ("resources[type]", "product"),
            ("resources[limit]", "10"),
        ];
        let url = web::with_query(&format!("{base}search/suggest.json"), &query)?;
        let mut found = ask(http, &base, &url, "/resources/results/products").await?;
        for product in &mut found {
            product.text = web::excerpt(&product.text, &req.query);
        }
        Ok(found)
    }
    fn reads(&self, url: &Url) -> bool {
        url.path().ends_with("/products.json")
    }
    async fn read(
        &self,
        url: &Url,
        _: Option<usize>,
        http: &dyn Fetcher,
    ) -> SondeResult<Vec<Record>> {
        ask(http, url, url, "/products").await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn search_and_catalogue_give_the_same_product() {
        let base = Url::parse("https://shop.example/products.json").unwrap();
        let listed = json!({"title": "Mug", "handle": "mug", "body_html": "<p>Big</p>", "vendor": "Acme",
            "variants": [{"price": "12.90", "available": true}]});
        let searched = json!({"title": "Mug", "url": "/products/mug?_pos=1", "body": "<p>Big</p>", "vendor": "Acme",
            "price": "12.90", "available": true});
        for product in [listed, searched] {
            let found = record(&product, &base, &json!("EUR"));
            assert_eq!(found.url, "https://shop.example/products/mug");
            assert_eq!((found.title.as_str(), found.text.as_str()), ("Mug", "Big"));
            let fields = json!({"price": 12.9, "currency": "EUR", "availability": "InStock", "brand": "Acme"});
            assert_eq!(Value::from(found.fields), fields);
        }
    }
}
