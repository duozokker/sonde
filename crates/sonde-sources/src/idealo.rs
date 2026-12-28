//! Prices across shops from Idealo's search, Europe's largest price comparison.

use crate::web::{self, between, plain};
use sonde_proto::{Fetcher, Record, SearchRequest, SearchTopic, SondeResult, Source, async_trait};

pub(crate) struct Idealo;

/// The search page and currency of a country.
fn shop(location: Option<&str>) -> Option<(&'static str, &'static str)> {
    Some(
        match location.unwrap_or("de").trim().to_lowercase().as_str() {
            "de" | "germany" | "deutschland" => (
                "https://www.idealo.de/preisvergleich/MainSearchProductCategory.html",
                "EUR",
            ),
            "at" | "austria" | "österreich" => (
                "https://www.idealo.at/preisvergleich/MainSearchProductCategory.html",
                "EUR",
            ),
            "gb" | "uk" | "united kingdom" => ("https://www.idealo.co.uk/mscat.html", "GBP"),
            _ => return None,
        },
    )
}

/// `1.234,56 €` and `£1,234.56`.
fn price(text: &str) -> Option<f64> {
    let digits = |c: &char| c.is_ascii_digit() || matches!(c, '.' | ',');
    let number: String = text.chars().filter(digits).collect();
    let (whole, cents) = number.rsplit_once(['.', ','])?;
    let whole: String = whole.chars().filter(char::is_ascii_digit).collect();
    format!("{whole}.{cents}").parse().ok()
}

fn products(html: &str, currency: &str) -> Vec<Record> {
    let items = html.split("data-testid=\"result-item\"").skip(1);
    let read = items.filter_map(|item| {
        let part = |id: &str| {
            let (_, rest) = item.split_once(&format!("data-testid=\"{id}\""))?;
            rest.split_once('>').map(|(_, inner)| inner)
        };
        // Without a page of its own it is one shop's offer.
        let link = between(item, "data-testid=\"resultItemLink\"><a href=\"", "\"")?;
        let title = part("product-summary-title")?.split("</div>").next()?;
        // "79 Angebote"
        let shops =
            part("detailed-price-info").map(|p| plain(p.split("</div>").next().unwrap_or("")));
        let shops = shops.and_then(|s| s.split(' ').next()?.parse::<u64>().ok());
        let paid = part("detailed-price-info-price")?.split("</div>").next()?;
        Some(Record {
            topic: SearchTopic::Product,
            title: plain(title),
            url: link.into(),
            text: between(item, "<p ", "</p>")
                .and_then(|p| p.split_once('>'))
                .map(|(_, p)| plain(p))
                .unwrap_or_default(),
            published_date: None,
            fields: web::fields([
                ("price", price(&plain(paid)).into()),
                ("currency", currency.into()),
                ("offers", shops.into()),
            ]),
            ..Record::default()
        })
    });
    read.collect()
}

#[async_trait]
impl Source for Idealo {
    fn name(&self) -> &'static str {
        "idealo"
    }
    fn topics(&self) -> &'static [SearchTopic] {
        &[SearchTopic::Product]
    }
    async fn find(&self, req: &SearchRequest, http: &dyn Fetcher) -> SondeResult<Vec<Record>> {
        let Some((search, currency)) = shop(req.location.as_deref()) else {
            return Ok(Vec::new());
        };
        if web::domain(req).is_some() {
            return Ok(Vec::new());
        }
        let page = web::page(http, web::with_query(search, &[("q", &req.query)])?).await?;
        Ok(products(&String::from_utf8_lossy(&page.body), currency))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compared_products_only() {
        let found = products(include_str!("../fixtures/idealo.html"), "EUR");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].title, "Acme Phone & Case");
        assert_eq!(found[0].text, "Bluetooth, 10 h");
        assert_eq!(found[0].fields["price"], 1197.01);
        assert_eq!(found[0].fields["offers"], 79);
    }

    #[test]
    fn prices_of_both_kinds() {
        assert_eq!(price("ab 1.234,56 €"), Some(1234.56));
        assert_eq!(price("from £1,234.56"), Some(1234.56));
        assert_eq!(price("–"), None);
    }
}
