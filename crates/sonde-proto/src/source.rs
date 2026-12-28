//! Typed answers from one site, register or public API.

use crate::{Fetcher, SearchRequest, SearchTopic, SondeError, SondeResult, Url};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// One company, person, job, place, post, product or ad. Untrusted, like any page.
///
/// `fields` uses these names, and leaves out what the source does not say:
/// - company: `website`, `legal_form`, `address`, `postal_code`, `city`, `country`, `phone`,
///   `email`, `register`, `vat_id`, `lei`, `managers`, `people`, `industry`, `employees`, `founded`,
///   `region`, `status`, `tickers`, `verified_by` (registers that confirm it); from a map
///   also what a place has
/// - person: `role`, `company`, `email`, `email_status`, `phone`, `profile_url`
/// - job: `company`, `location`, `remote`, `salary`, `apply_url`
/// - place: `address`, `postal_code`, `city`, `country`, `phone`, `email`,
///   `website`, `lat`, `lon`, `rating`, `reviews`, `category`, `specialty` (of a
///   practice), `hours`
/// - post: `author`, `author_url`, `likes`, `comments`, `views`
/// - product: `price`, `currency`, `availability`, `brand`, `gtin`, `seller`,
///   `offers` (how many shops)
/// - ad: `advertiser`, `platform`, `first_seen`, `last_seen`, `days_shown`,
///   `landing_url`, `image_url`
///
/// A search adds `also_at`, the other URLs of a company or place that several sources know.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Record {
    pub topic: SearchTopic,
    pub title: String,
    pub url: String,
    /// Markdown.
    pub text: String,
    /// ISO 8601.
    pub published_date: Option<String>,
    pub fields: Map<String, Value>,
    /// The source has more than it could list. Set on any record of the list.
    #[serde(skip)]
    pub cut: bool,
}

/// Uses only the given `Fetcher`: it brings the SSRF guard, TLS fingerprint and proxies.
#[async_trait]
pub trait Source: Send + Sync {
    /// Stable lowercase name, e.g. `gleif`; `SearchRequest::engines` selects by it.
    fn name(&self) -> &'static str;

    /// Topics that `find` answers.
    fn topics(&self) -> &'static [SearchTopic] {
        &[]
    }
    /// Best first. An empty list means the source knows nothing.
    async fn find(&self, _req: &SearchRequest, _http: &dyn Fetcher) -> SondeResult<Vec<Record>> {
        Err(SondeError::internal("this source does not search"))
    }

    /// Whether `read` understands this URL. Decided without the network.
    fn reads(&self, _url: &Url) -> bool {
        false
    }
    /// What the page is about, first the page itself, then e.g. its comments. An error
    /// sends the scrape down the normal path.
    async fn read(&self, _url: &Url, _http: &dyn Fetcher) -> SondeResult<Vec<Record>> {
        Err(SondeError::internal("this source does not read pages"))
    }
}
