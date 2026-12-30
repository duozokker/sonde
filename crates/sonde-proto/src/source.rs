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
/// - person: `role`, `company`, `website`, `phone`, `profile_url`, `email`,
///   `email_source` (where it is from: `published` by the company, `pattern` when put together,
///   `shared` by the whole company), `email_confidence` (0 to 1, that it is this person's),
///   `email_status` (what its mail server says: `valid`, `invalid`, `accept_all` or `unknown`;
///   missing when not asked), `email_kind` (`person`, `role`, `free`, `disposable`),
///   `mail_provider`, `objects_to_ads` (page on which the company refuses advertising mail;
///   nothing here ever says that one may write)
/// - job: `company`, `location`, `remote`, `salary`, `apply_url`
/// - place: `address`, `postal_code`, `city`, `country`, `phone`, `email`,
///   `website`, `lat`, `lon`, `rating`, `reviews`, `category`, `specialty` (of a
///   practice), `hours`
/// - post: `author`, `author_url`, `handle`, `likes`, `comments`, `shares`, `views`, `age` for
///   a time only given as `2 days ago`, `transcript` with the language of the one in `text`,
///   `kind` (`post`, `video`, `reel`, `short`, `live`, `article`, `thread`, `reply`,
///   `repost`), `media` (a list of
///   `{type, url}` with `image`, `video`, `audio` or `link`), `lang`, `community`, `duration_s`,
///   `original_author` of a repost, `with` (the profile URLs of the others who published it
///   together, where the platform names them)
/// - from an archive instead of the site itself: `archive` (its name), `counted_at` (when it took
///   the counts)
/// - comment and review, with the topic `post`: `parent_url` (what it is about), `author`,
///   `likes`, `replies`; a review also `rating` and `owner_reply`
/// - profile on a platform, with the topic `general`: `kind` (`person`, `company`, `account`,
///   `channel`, `community`), `handle`, `headline`, `company`, `industry`, `location`,
///   `website`, `followers`, `following`, `posts`, `likes`, `views`, `employees`, `category`,
///   `verified`, `joined`; what it says about itself is the `text`
/// - profile and post: `missing`, a list of what the platform did not show and the answer
///   therefore lacks, such as `replies to others`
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
    /// The source has more than it could list. Set on any record of the list; a search then
    /// names the source, and a scrape says so below the text.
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
    /// Better posts than those that web search knew when `find` had none, found from them.
    async fn follow(
        &self,
        _req: &SearchRequest,
        found: Vec<Record>,
        _http: &dyn Fetcher,
    ) -> SondeResult<Vec<Record>> {
        Ok(found)
    }

    /// Whether `read` understands this URL. Decided without the network.
    fn reads(&self, _url: &Url) -> bool {
        false
    }
    /// What the page is about, first the page itself, then e.g. its comments. An error
    /// sends the scrape down the normal path.
    /// `limit` is how many posts, comments or reviews are wanted besides the page itself;
    /// `None` takes what the first answer holds.
    async fn read(
        &self,
        _url: &Url,
        _limit: Option<usize>,
        _http: &dyn Fetcher,
    ) -> SondeResult<Vec<Record>> {
        Err(SondeError::internal("this source does not read pages"))
    }
    /// The same from the page's own HTML, asked when `read` failed and the page was loaded,
    /// perhaps by a browser. Empty when it holds nothing. Must not panic.
    fn parse(&self, _url: &Url, _html: &str) -> Vec<Record> {
        Vec::new()
    }
}
