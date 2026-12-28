//! SEC EDGAR: companies listed in the United States.

use super::{Ask, Value, ask, company, names, trade};
use crate::{place, web};
use futures_util::future::join_all;
use sonde_proto::{
    FetchRequest, Fetcher, Record, SearchRequest, SearchTopic, SondeResult, Source, async_trait,
};

/// Each needs a request of its own.
const MOST: usize = 5;

pub(super) struct Edgar;

fn parse(filer: &Value) -> Record {
    let address = |name: &str| web::text(filer, &format!("/addresses/business/{name}")).to_owned();
    let cik = web::text(filer, "/cik");
    company(
        web::text(filer, "/name"),
        &format!("https://www.sec.gov/edgar/browse/?CIK={cik}"),
        [
            ("website", web::text(filer, "/website").into()),
            ("address", address("street1").into()),
            ("postal_code", address("zipCode").into()),
            ("city", address("city").into()),
            ("region", address("stateOrCountry").into()),
            ("phone", web::text(filer, "/phone").into()),
            ("register", format!("CIK {cik}").into()),
            ("lei", web::text(filer, "/lei").into()),
            ("industry", web::text(filer, "/sicDescription").into()),
            ("tickers", filer["tickers"].clone()),
        ],
    )
}

#[async_trait]
impl Source for Edgar {
    fn name(&self) -> &'static str {
        "edgar"
    }
    fn topics(&self) -> &'static [SearchTopic] {
        &[SearchTopic::Company]
    }
    async fn find(&self, req: &SearchRequest, http: &dyn Fetcher) -> SondeResult<Vec<Record>> {
        let Ask::Named { what, place: town } = ask(req) else {
            return Ok(Vec::new());
        };
        if trade::trade(&what).is_some() {
            return Ok(Vec::new());
        }
        if let Some(town) = town
            && place::locate(http, &town)
                .await?
                .is_none_or(|p| p.country != "us")
        {
            return Ok(Vec::new());
        }
        let query = [("keysTyped", &*what)];
        let url = web::with_query("https://efts.sec.gov/LATEST/search-index", &query)?;
        let hits = web::json(http, FetchRequest::new(url)).await?;
        let hits = hits["hits"]["hits"].as_array().into_iter().flatten();
        // People who file as insiders have no ticker.
        let ids = hits
            .filter(|h| {
                !web::text(h, "/_source/tickers").is_empty()
                    && names(&what, web::text(h, "/_source/entity"))
            })
            .filter_map(|h| web::text(h, "/_id").parse::<u64>().ok())
            .take(req.max_results.min(MOST));
        let filers = ids.map(|id| async move {
            let url = web::url(&format!(
                "https://data.sec.gov/submissions/CIK{id:010}.json"
            ))?;
            web::json(http, FetchRequest::new(url))
                .await
                .map(|f| parse(&f))
        });
        join_all(filers).await.into_iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_filer() {
        let got = parse(
            &serde_json::json!({"cik": "0000000001", "name": "Sample Inc.", "tickers": ["SMPL"], "website": "",
            "sicDescription": "Electronic Computers", "addresses": {"business": {"street1": "1 SAMPLE WAY", "city": "CUPERTINO", "zipCode": "95014"}}}),
        );
        assert_eq!(got.fields["tickers"][0], "SMPL");
        assert_eq!(got.fields["city"], "CUPERTINO");
        assert!(!got.fields.contains_key("website"));
    }
}
