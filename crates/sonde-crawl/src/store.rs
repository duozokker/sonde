//! SQLite persistence for crawl jobs, the frontier and the scrape cache.
//!
//! Several processes may share one database. A job belongs to the store that holds its
//! lease: only that one writes its pages, and another may [`Store::claim`] it once the
//! lease has expired.

use crate::scrape::{Known, Scraped, Validators, is_credential_header};
use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use sonde_proto::{
    ChangedPage, CrawlChanges, CrawlItem, CrawlJob, CrawlJobStatus, CrawlPage, CrawlRequest,
    ErrorCode, PageChange, ProxyConfig, ScrapeResponse, SondeError, SondeResult, Url, new_id,
};
use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::time::{Instant, sleep};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS crawl_jobs (
    seq         INTEGER PRIMARY KEY AUTOINCREMENT,
    id          TEXT NOT NULL UNIQUE,
    status      TEXT NOT NULL,
    url         TEXT NOT NULL,
    request     TEXT NOT NULL,
    proxy       TEXT,
    lost_secret INTEGER NOT NULL,
    total       INTEGER NOT NULL DEFAULT 0,
    completed   INTEGER NOT NULL DEFAULT 0,
    failed      INTEGER NOT NULL DEFAULT 0,
    created_at  TEXT NOT NULL,
    finished_at TEXT,
    error       TEXT
);
CREATE INDEX IF NOT EXISTS crawl_jobs_status ON crawl_jobs (status);
CREATE TABLE IF NOT EXISTS crawl_pages (
    id       INTEGER PRIMARY KEY AUTOINCREMENT,
    job_id   TEXT NOT NULL,
    key      TEXT NOT NULL,
    url      TEXT NOT NULL,
    depth    INTEGER NOT NULL,
    state    INTEGER NOT NULL DEFAULT 0,
    done_seq INTEGER,
    result   TEXT,
    error    TEXT,
    UNIQUE (job_id, key)
);
CREATE INDEX IF NOT EXISTS crawl_pages_done ON crawl_pages (job_id, done_seq);
-- What incremental crawls know about a page, apart from its large result.
CREATE TABLE IF NOT EXISTS crawl_stamps (
    job_id        TEXT NOT NULL,
    key           TEXT NOT NULL,
    url           TEXT NOT NULL,
    depth         INTEGER NOT NULL,
    landed_key    TEXT,          -- after redirects; NULL for a page that is gone
    hash          TEXT,          -- of the Markdown; NULL for a page that is gone
    etag          TEXT,
    last_modified TEXT,
    change        TEXT,          -- set once the crawl has completed
    PRIMARY KEY (job_id, key)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS crawl_stamps_landed ON crawl_stamps (job_id, landed_key);
-- Never used by a release: it had no bound in bytes.
DROP TABLE IF EXISTS scrape_cache;
CREATE TABLE IF NOT EXISTS page_cache (
    key       TEXT PRIMARY KEY,
    stored_ms INTEGER NOT NULL,
    bytes     INTEGER NOT NULL,
    response  TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS page_cache_age ON page_cache (stored_ms, bytes);
";

/// Columns added after the first schema: table, name, definition, backfill.
const ADDED_COLUMNS: [(&str, &str, &str, &str); 7] = [
    // Which store runs the job, and until when it may be presumed alive.
    ("crawl_jobs", "owner", "TEXT", ""),
    ("crawl_jobs", "lease_ms", "INTEGER NOT NULL DEFAULT 0", ""),
    // Size of the stored results.
    (
        "crawl_jobs",
        "bytes",
        "INTEGER NOT NULL DEFAULT 0",
        "UPDATE crawl_jobs SET bytes = (
             SELECT COALESCE(SUM(COALESCE(octet_length(result), 0)
                               + COALESCE(octet_length(error), 0)), 0)
             FROM crawl_pages WHERE job_id = crawl_jobs.id)",
    ),
    // What a finished page links to, while a shorter path to it may still turn up.
    ("crawl_pages", "links", "TEXT", ""),
    // Of incremental crawls: what makes two of them comparable, the one before, and how
    // many of its pages stayed unchecked.
    ("crawl_jobs", "fingerprint", "TEXT", ""),
    ("crawl_jobs", "previous", "TEXT", ""),
    ("crawl_jobs", "unchecked", "INTEGER NOT NULL DEFAULT 0", ""),
];

const JOB_COLUMNS: &str =
    "id, status, url, total, completed, failed, created_at, finished_at, error";

const QUEUED: i64 = 0;
const DONE: i64 = 1;
const SKIPPED: i64 = 2;

/// Status of a job whose rows are being deleted. Never leaves this module.
const DELETED: &str = "deleted";

/// Holds for jobs that no unfinished crawl is being compared with.
const NOT_NEEDED: &str = "id NOT IN (SELECT previous FROM crawl_jobs
    WHERE status IN ('queued', 'running') AND previous IS NOT NULL)";

/// How long a job stays with an owner that shows no sign of life.
const LEASE: Duration = Duration::from_secs(60);
/// Short, because the wait blocks every other query of this process; writes try again.
const BUSY_TIMEOUT: Duration = Duration::from_millis(500);
const RETRY_WRITES_FOR: Duration = Duration::from_secs(30);

/// Stored JSON in one page of results.
const MAX_PAGE_BYTES: usize = 8 * 1024 * 1024;

/// Bounds of one deletion step, so that crawls get to write in between.
const DELETE_ROWS: usize = 500;
const DELETE_BYTES: usize = 16 * 1024 * 1024;
const VACUUM_PAGES: u32 = 2000;

fn db_error(e: rusqlite::Error) -> SondeError {
    SondeError::new(ErrorCode::Storage, format!("database: {e}"))
}

/// Another connection holds the lock.
fn is_busy(e: &rusqlite::Error) -> bool {
    use rusqlite::ErrorCode::{DatabaseBusy, DatabaseLocked};
    matches!(e.sqlite_error_code(), Some(DatabaseBusy | DatabaseLocked))
}

fn encode<T: Serialize>(value: &T) -> SondeResult<String> {
    serde_json::to_string(value)
        .map_err(|_| SondeError::new(ErrorCode::Storage, "cannot encode a record"))
}

fn decode<T: DeserializeOwned>(text: &str) -> SondeResult<T> {
    serde_json::from_str(text)
        .map_err(|_| SondeError::new(ErrorCode::Storage, "stored record is unreadable"))
}

fn status_name(status: CrawlJobStatus) -> &'static str {
    match status {
        CrawlJobStatus::Queued => "queued",
        CrawlJobStatus::Running => "running",
        CrawlJobStatus::Completed => "completed",
        CrawlJobStatus::Failed => "failed",
        CrawlJobStatus::Cancelled => "cancelled",
    }
}

fn parse_status(name: &str) -> CrawlJobStatus {
    match name {
        "queued" => CrawlJobStatus::Queued,
        "running" => CrawlJobStatus::Running,
        "completed" => CrawlJobStatus::Completed,
        "cancelled" => CrawlJobStatus::Cancelled,
        _ => CrawlJobStatus::Failed,
    }
}

fn timestamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Micros, true)
}

fn parse_time(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text)
        .map(|t| t.with_timezone(&Utc))
        .unwrap_or_default()
}

fn job_from(row: &Row<'_>) -> rusqlite::Result<CrawlJob> {
    let status: String = row.get(1)?;
    let created: String = row.get(6)?;
    let finished: Option<String> = row.get(7)?;
    let error: Option<String> = row.get(8)?;
    Ok(CrawlJob {
        id: row.get(0)?,
        status: parse_status(&status),
        url: row.get(2)?,
        total: row.get::<_, i64>(3)? as usize,
        completed: row.get::<_, i64>(4)? as usize,
        failed: row.get::<_, i64>(5)? as usize,
        created_at: parse_time(&created),
        finished_at: finished.as_deref().map(parse_time),
        error: error.and_then(|e| serde_json::from_str(&e).ok()),
    })
}

fn parse_change(name: &str) -> PageChange {
    match name {
        "same" => PageChange::Same,
        "changed" => PageChange::Changed,
        "removed" => PageChange::Removed,
        _ => PageChange::New,
    }
}

/// Equal for crawls that would visit and extract the same pages of an unchanged site.
fn fingerprint(request: &CrawlRequest, lost_secret: bool) -> SondeResult<String> {
    let mut same = request.clone();
    let plain = CrawlRequest::new(same.url.clone());
    same.limit = plain.limit;
    same.concurrency = plain.concurrency;
    same.delay_ms = plain.delay_ms;
    same.scrape.timeout_ms = plain.scrape.timeout_ms;
    same.scrape.max_age_ms = plain.scrape.max_age_ms;
    same.scrape.store_in_cache = plain.scrape.store_in_cache;
    let text = encode(&(same, lost_secret))?;
    Ok(hex::encode(Sha256::digest(text)))
}

/// A page that waits to be fetched.
#[derive(Debug, Clone)]
pub(crate) struct PageRow {
    pub id: i64,
    pub key: String,
    pub url: String,
    pub depth: u32,
}

/// A known page of a resumed job.
pub(crate) struct StoredPage {
    pub row: PageRow,
    pub state: PageState,
}

pub(crate) enum PageState {
    Queued,
    /// With its links if it might still turn out to be closer to the seed.
    Done(Option<Vec<String>>),
    Skipped,
}

/// What a fetched page ended as.
pub(crate) enum PageRecord {
    Result(Box<ScrapeResponse>),
    Error(SondeError),
    /// Not part of the result set: disallowed, or a duplicate after a redirect.
    Skipped,
}

#[derive(Debug, Clone)]
pub(crate) struct NewPage {
    pub key: String,
    pub url: String,
    pub depth: u32,
}

impl NewPage {
    pub fn seed(key: String, url: &Url) -> Self {
        Self {
            key,
            url: url.to_string(),
            depth: 0,
        }
    }
}

/// What the next incremental crawl has to know about a page.
#[derive(Debug, Clone)]
pub(crate) enum Stamp {
    Content {
        landed_key: String,
        hash: String,
        validators: Validators,
    },
    /// Not there, or a redirect to another page.
    Gone,
}

impl Stamp {
    /// `None` when the answer says nothing about the page, such as a server error.
    pub fn of(scraped: &Scraped, landed_key: String) -> Option<Self> {
        match scraped.response.status {
            200..=299 => {
                let markdown = scraped.response.page.markdown.as_deref()?;
                Some(Self::Content {
                    landed_key,
                    hash: hex::encode(Sha256::digest(markdown.trim())),
                    validators: scraped.validators.clone(),
                })
            }
            404 | 410 => Some(Self::Gone),
            _ => None,
        }
    }

    pub fn can_ask_again(&self) -> bool {
        matches!(self, Self::Content { validators, .. } if !validators.is_empty())
    }
}

/// The crawl an incremental one is compared with.
pub(crate) struct Previous {
    pub id: String,
    pub created_at: DateTime<Utc>,
}

/// A page with content of an earlier incremental crawl.
pub(crate) struct StampedPage {
    pub url: String,
    pub depth: u32,
    pub landed_key: String,
}

/// Frontier changes that belong together: after a crash either all of them are there
/// or none.
#[derive(Default)]
pub(crate) struct Change {
    pub finished: Vec<(i64, PageRecord)>,
    /// Links to keep for a finished page, see [`PageState::Done`].
    pub links: Vec<(i64, Vec<String>)>,
    /// Only of incremental crawls.
    pub stamps: Vec<(i64, Stamp)>,
    /// Pages found on a shorter path, with their new depth.
    pub moved: Vec<(i64, u32)>,
    pub added: Vec<NewPage>,
}

impl Change {
    pub fn is_empty(&self) -> bool {
        self.finished.is_empty()
            && self.links.is_empty()
            && self.stamps.is_empty()
            && self.moved.is_empty()
            && self.added.is_empty()
    }
}

/// A job loaded to be run.
pub(crate) struct StoredRequest {
    pub request: CrawlRequest,
    /// Credentials were only held in memory and are gone.
    pub lost_secret: bool,
    pub previous: Option<Previous>,
}

#[derive(Clone)]
pub(crate) struct Store {
    conn: Arc<Mutex<Connection>>,
    /// Names this store in leases.
    owner: Arc<str>,
}

impl Store {
    /// `None` keeps everything in memory.
    pub fn open(path: Option<&Path>) -> SondeResult<Self> {
        let conn = match path {
            Some(path) => {
                if let Some(dir) = path.parent() {
                    std::fs::create_dir_all(dir)?;
                }
                let conn = Connection::open(path).map_err(db_error)?;
                // Results hold page content; keep other local users out.
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
                }
                conn
            }
            None => Connection::open_in_memory().map_err(db_error)?,
        };
        Self::with_connection(conn).map_err(db_error)
    }

    fn with_connection(mut conn: Connection) -> rusqlite::Result<Self> {
        // Another process may be creating or upgrading the same file.
        conn.busy_timeout(Duration::from_secs(10))?;
        // Lets the file shrink. Works only before anything is written: in older
        // databases, deleted space is reused but not returned.
        conn.execute_batch("PRAGMA auto_vacuum=INCREMENTAL;")?;
        // `journal_mode` answers with a row; in-memory databases report `memory`.
        conn.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(()))?;
        conn.execute_batch("PRAGMA synchronous=NORMAL;")?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(SCHEMA)?;
        for (table, column, definition, backfill) in ADDED_COLUMNS {
            let known: bool = tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2)",
                [table, column],
                |r| r.get(0),
            )?;
            if !known {
                tx.execute_batch(&format!(
                    "ALTER TABLE {table} ADD COLUMN {column} {definition}"
                ))?;
                tx.execute_batch(backfill)?;
            }
        }
        tx.commit()?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            owner: new_id("crawler").into(),
        })
    }

    fn lock<T>(
        conn: &Mutex<Connection>,
        f: impl FnOnce(&mut Connection) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        f(&mut conn.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Run a query, then `convert` its rows without blocking other queries.
    async fn read<R, T: Send + 'static>(
        &self,
        query: impl FnOnce(&Connection) -> rusqlite::Result<R> + Send + 'static,
        convert: impl FnOnce(R) -> SondeResult<T> + Send + 'static,
    ) -> SondeResult<T> {
        let conn = self.conn.clone();
        blocking(move || convert(Self::lock(&conn, |c| query(c)).map_err(db_error)?)).await
    }

    /// Run `f` in a write transaction, again and again while another process holds the
    /// lock.
    async fn write<T: Send + 'static>(
        &self,
        f: impl Fn(&Connection) -> rusqlite::Result<T> + Send + Sync + 'static,
    ) -> SondeResult<T> {
        let f = Arc::new(f);
        let give_up = Instant::now() + RETRY_WRITES_FOR;
        let mut pause = Duration::from_millis(20);
        loop {
            let (conn, f) = (self.conn.clone(), f.clone());
            let done = blocking(move || {
                Ok(Self::lock(&conn, |conn| {
                    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                    let out = f(&tx)?;
                    tx.commit()?;
                    Ok(out)
                }))
            })
            .await?;
            match done {
                Err(e) if is_busy(&e) && Instant::now() < give_up => {
                    sleep(pause).await;
                    pause = (pause * 2).min(Duration::from_secs(1));
                }
                done => return done.map_err(db_error),
            }
        }
    }

    /// Insert a queued job with its seed pages, leased to this store. Credentials are
    /// never written.
    pub async fn create_job(
        &self,
        job: CrawlJob,
        request: &CrawlRequest,
        seeds: Vec<NewPage>,
    ) -> SondeResult<()> {
        let mut stored = request.clone();
        let headers_before = stored.scrape.headers.0.len();
        stored
            .scrape
            .headers
            .0
            .retain(|(k, _)| !is_credential_header(k));
        let mut lost_secret = stored.scrape.headers.0.len() != headers_before;
        let mut proxy = None;
        if let Some(p) = stored.scrape.proxy.take() {
            if p.has_credentials() {
                lost_secret = true;
            } else {
                proxy = Some(p.server());
            }
        }
        let fingerprint = stored
            .incremental
            .then(|| fingerprint(&stored, lost_secret))
            .transpose()?;
        let request = encode(&stored)?;
        let owner = self.owner.clone();
        self.write(move |tx| {
            tx.execute(
                "INSERT INTO crawl_jobs
                 (id, status, url, request, proxy, lost_secret, total, created_at, owner, lease_ms,
                  fingerprint, previous)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11,
                         (SELECT id FROM crawl_jobs WHERE fingerprint = ?11
                          AND status = 'completed' ORDER BY seq DESC LIMIT 1))",
                params![
                    job.id,
                    status_name(job.status),
                    job.url,
                    request,
                    proxy,
                    lost_secret,
                    seeds.len() as i64,
                    timestamp(job.created_at),
                    owner,
                    lease_end(),
                    fingerprint,
                ],
            )?;
            let mut insert = tx.prepare(
                "INSERT INTO crawl_pages (job_id, key, url, depth) VALUES (?1, ?2, ?3, ?4)",
            )?;
            for page in &seeds {
                insert.execute(params![job.id, page.key, page.url, page.depth])?;
            }
            Ok(())
        })
        .await
    }

    /// Take over unfinished jobs whose owner is gone, oldest first.
    pub async fn claim(&self) -> SondeResult<Vec<String>> {
        const ORPHANED: &str =
            "status IN ('queued', 'running') AND lease_ms <= ?1 AND owner IS NOT ?2";
        // Usually there is nothing to do, which needs no write lock.
        let sql = format!("SELECT EXISTS (SELECT 1 FROM crawl_jobs WHERE {ORPHANED})");
        let owner = self.owner.clone();
        let any: bool = self
            .read(
                move |conn| conn.query_row(&sql, params![now_ms(), owner], |r| r.get(0)),
                Ok,
            )
            .await?;
        if !any {
            return Ok(Vec::new());
        }
        let owner = self.owner.clone();
        self.write(move |tx| {
            let now = now_ms();
            let sql = format!("SELECT id FROM crawl_jobs WHERE {ORPHANED} ORDER BY seq");
            let ids: Vec<String> = tx
                .prepare(&sql)?
                .query_map(params![now, owner], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            let sql = format!(
                "UPDATE crawl_jobs SET status = 'queued', owner = ?2, lease_ms = ?3
                 WHERE {ORPHANED}"
            );
            tx.execute(&sql, params![now, owner, lease_end()])?;
            Ok(ids)
        })
        .await
    }

    /// Extend the leases of `ids` and return those that are no longer ours to run:
    /// finished, cancelled or taken over.
    pub async fn renew(&self, ids: Vec<String>) -> SondeResult<Vec<String>> {
        let owner = self.owner.clone();
        self.write(move |tx| {
            let mut renew = tx.prepare(
                "UPDATE crawl_jobs SET lease_ms = ?3
                 WHERE id = ?1 AND owner = ?2 AND status IN ('queued', 'running')",
            )?;
            let mut lost = Vec::new();
            for id in &ids {
                if renew.execute(params![id, owner, lease_end()])? == 0 {
                    lost.push(id.clone());
                }
            }
            Ok(lost)
        })
        .await
    }

    /// Give up all leases, so that the jobs can resume at once. Synchronous: used while
    /// dropping the crawler. If it fails, the leases just expire.
    pub fn release(&self) {
        let released = Self::lock(&self.conn, |conn| {
            conn.execute(
                "UPDATE crawl_jobs SET owner = NULL, lease_ms = 0
                 WHERE owner = ?1 AND status IN ('queued', 'running')",
                [&self.owner],
            )
        });
        if let Err(e) = released {
            tracing::warn!(error = %e, "cannot release crawl jobs");
        }
    }

    pub async fn request(&self, id: &str) -> SondeResult<StoredRequest> {
        let id = id.to_owned();
        self.read(
            move |conn| {
                conn.query_row(
                    "SELECT request, proxy, lost_secret, previous,
                            (SELECT created_at FROM crawl_jobs p WHERE p.id = j.previous)
                     FROM crawl_jobs j WHERE id = ?1",
                    [&id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
            },
            |(request, proxy, lost_secret, previous, at): (
                String,
                Option<String>,
                bool,
                Option<String>,
                Option<String>,
            )| {
                let mut request: CrawlRequest = decode(&request)?;
                request.scrape.proxy = proxy.as_deref().map(ProxyConfig::parse).transpose()?;
                Ok(StoredRequest {
                    request,
                    lost_secret,
                    previous: previous.zip(at).map(|(id, at)| Previous {
                        id,
                        created_at: parse_time(&at),
                    }),
                })
            },
        )
        .await
    }

    pub async fn job(&self, id: &str) -> SondeResult<CrawlJob> {
        let id = id.to_owned();
        self.read(
            move |conn| Ok((read_job(conn, &id)?, id)),
            |(job, id)| job.ok_or_else(|| SondeError::not_found("crawl", &id)),
        )
        .await
    }

    pub async fn list(&self, limit: usize) -> SondeResult<Vec<CrawlJob>> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        self.read(
            move |conn| {
                let sql = format!(
                    "SELECT {JOB_COLUMNS} FROM crawl_jobs WHERE status <> '{DELETED}'
                     ORDER BY seq DESC LIMIT ?1"
                );
                conn.prepare(&sql)?.query_map([limit], job_from)?.collect()
            },
            Ok,
        )
        .await
    }

    /// Finished pages in completion order, after `cursor`: at most `limit`, and at most
    /// [`MAX_PAGE_BYTES`] unless the first one alone is larger.
    pub async fn pages(
        &self,
        id: &str,
        cursor: Option<&str>,
        limit: usize,
    ) -> SondeResult<CrawlPage> {
        let after: i64 = match cursor {
            Some(c) => c.parse().map_err(|_| {
                SondeError::invalid("unknown cursor").with_fix("Pass `next_cursor` unchanged.")
            })?,
            None => 0,
        };
        let limit = limit.clamp(1, 1000);
        let id = id.to_owned();
        type Raw = (i64, String, u32, Option<String>, Option<String>);
        self.read(
            move |conn| {
                if read_job(conn, &id)?.is_none() {
                    return Ok(Err(SondeError::not_found("crawl", &id)));
                }
                let mut stmt = conn.prepare(
                    "SELECT done_seq, url, depth, result, error,
                            COALESCE(octet_length(result), 0) + COALESCE(octet_length(error), 0)
                     FROM crawl_pages
                     WHERE job_id = ?1 AND done_seq > ?2 ORDER BY done_seq LIMIT ?3",
                )?;
                let mut rows = stmt.query(params![id, after, limit as i64 + 1])?;
                let mut page: Vec<Raw> = Vec::new();
                let mut bytes = 0;
                let mut more = false;
                while let Some(r) = rows.next()? {
                    bytes += r.get::<_, i64>(5)? as usize;
                    if page.len() == limit || (bytes > MAX_PAGE_BYTES && !page.is_empty()) {
                        more = true;
                        break;
                    }
                    page.push((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?));
                }
                Ok(Ok((page, more)))
            },
            |found| {
                let (rows, more) = found?;
                let next_cursor = rows
                    .last()
                    .filter(|_| more)
                    .map(|(seq, ..)| seq.to_string());
                let items = rows
                    .into_iter()
                    .map(|(_, url, depth, result, error)| {
                        Ok(CrawlItem {
                            url,
                            depth,
                            result: result.as_deref().map(decode).transpose()?,
                            error: error.as_deref().map(decode).transpose()?,
                        })
                    })
                    .collect::<SondeResult<_>>()?;
                Ok(CrawlPage { items, next_cursor })
            },
        )
        .await
    }

    /// `false` if the job already ended or is not ours, and must not run.
    pub async fn set_running(&self, id: &str) -> SondeResult<bool> {
        let (id, owner) = (id.to_owned(), self.owner.clone());
        self.write(move |tx| {
            tx.execute(
                "UPDATE crawl_jobs SET status = 'running'
                 WHERE id = ?1 AND owner = ?2 AND status IN ('queued', 'running')",
                params![id, owner],
            )
            .map(|changed| changed == 1)
        })
        .await
    }

    /// End a job that this store runs. Does nothing if it already ended or was taken
    /// over.
    pub async fn finish_job(
        &self,
        id: &str,
        status: CrawlJobStatus,
        error: Option<&SondeError>,
    ) -> SondeResult<()> {
        let (id, owner) = (id.to_owned(), self.owner.clone());
        let error = error.map(encode).transpose()?;
        self.write(move |tx| {
            let ended = tx.execute(
                "UPDATE crawl_jobs SET status = ?3, finished_at = ?4, error = ?5
                 WHERE id = ?1 AND owner = ?2 AND status IN ('queued', 'running')",
                params![id, owner, status_name(status), timestamp(Utc::now()), error],
            )?;
            if ended == 1 && status == CrawlJobStatus::Completed {
                compare(tx, &id)?;
            }
            Ok(())
        })
        .await
    }

    /// Cancel a job, whoever runs it. `false` if it does not exist or already ended.
    pub async fn cancel_job(&self, id: &str) -> SondeResult<bool> {
        let id = id.to_owned();
        self.write(move |tx| {
            tx.execute(
                "UPDATE crawl_jobs SET status = 'cancelled', finished_at = ?2
                 WHERE id = ?1 AND status IN ('queued', 'running')",
                params![id, timestamp(Utc::now())],
            )
            .map(|changed| changed == 1)
        })
        .await
    }

    /// The page `key` of the job `id`, if its server can be asked whether it changed.
    pub async fn known_page(&self, id: &str, key: &str) -> SondeResult<Option<Known>> {
        let (id, key) = (id.to_owned(), key.to_owned());
        type Raw = (Option<String>, Option<String>, String, String);
        self.read(
            move |conn| {
                // The validators of a redirected page belong to another URL.
                conn.query_row(
                    "SELECT s.etag, s.last_modified, p.result, p.links
                     FROM crawl_stamps s JOIN crawl_pages p USING (job_id, key)
                     WHERE s.job_id = ?1 AND s.key = ?2 AND s.landed_key = s.key
                       AND (s.etag IS NOT NULL OR s.last_modified IS NOT NULL)
                       AND p.result IS NOT NULL AND p.links IS NOT NULL",
                    [&id, &key],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()
            },
            |found: Option<Raw>| {
                found
                    .map(|(etag, last_modified, response, links)| {
                        Ok(Known {
                            validators: Validators {
                                etag,
                                last_modified,
                            },
                            response: decode(&response)?,
                            links: decode(&links)?,
                        })
                    })
                    .transpose()
            },
        )
        .await
    }

    /// The pages with content of an incremental crawl.
    pub async fn stamped_pages(&self, id: &str) -> SondeResult<Vec<StampedPage>> {
        let id = id.to_owned();
        self.read(
            move |conn| {
                conn.prepare(
                    "SELECT url, depth, landed_key FROM crawl_stamps
                     WHERE job_id = ?1 AND landed_key IS NOT NULL ORDER BY depth, key",
                )?
                .query_map([&id], |r| {
                    Ok(StampedPage {
                        url: r.get(0)?,
                        depth: r.get(1)?,
                        landed_key: r.get(2)?,
                    })
                })?
                .collect()
            },
            Ok,
        )
        .await
    }

    /// The outcome of a completed incremental crawl, its pages after `cursor`.
    pub async fn changes(
        &self,
        id: &str,
        cursor: Option<&str>,
        limit: usize,
    ) -> SondeResult<CrawlChanges> {
        let (id, after) = (id.to_owned(), cursor.unwrap_or_default().to_owned());
        let limit = limit.clamp(1, 1000);
        self.read(
            move |conn| {
                let Some(job) = read_job(conn, &id)? else {
                    return Ok(Err(SondeError::not_found("crawl", &id)));
                };
                let (fingerprint, previous, unchecked): (Option<String>, Option<String>, i64) =
                    conn.query_row(
                        "SELECT fingerprint, previous, unchecked FROM crawl_jobs WHERE id = ?1",
                        [&id],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )?;
                if fingerprint.is_none() {
                    return Ok(Err(SondeError::invalid("the crawl was not incremental")
                        .with_fix("Start it with `incremental: true`.")));
                }
                if job.status != CrawlJobStatus::Completed {
                    return Ok(Err(SondeError::new(
                        ErrorCode::Conflict,
                        "only a completed crawl can be compared",
                    )
                    .with_fix("Wait until its status is `completed`.")));
                }
                let mut out = CrawlChanges {
                    previous,
                    unchecked: unchecked as usize,
                    ..CrawlChanges::default()
                };
                let mut counts = conn.prepare(
                    "SELECT change, COUNT(*) FROM crawl_stamps
                     WHERE job_id = ?1 AND change IS NOT NULL GROUP BY change",
                )?;
                let mut rows = counts.query([&id])?;
                while let Some(r) = rows.next()? {
                    let count = r.get::<_, i64>(1)? as usize;
                    *match parse_change(&r.get::<_, String>(0)?) {
                        PageChange::New => &mut out.new,
                        PageChange::Same => &mut out.same,
                        PageChange::Changed => &mut out.changed,
                        PageChange::Removed => &mut out.removed,
                    } = count;
                }
                let mut pages: Vec<(String, ChangedPage)> = conn
                    .prepare(
                        "SELECT key, url, change FROM crawl_stamps
                         WHERE job_id = ?1 AND change IS NOT NULL AND key > ?2
                         ORDER BY key LIMIT ?3",
                    )?
                    .query_map(params![id, after, limit as i64 + 1], |r| {
                        let page = ChangedPage {
                            url: r.get(1)?,
                            change: parse_change(&r.get::<_, String>(2)?),
                        };
                        Ok((r.get(0)?, page))
                    })?
                    .collect::<rusqlite::Result<_>>()?;
                if pages.len() > limit {
                    pages.truncate(limit);
                    out.next_cursor = pages.last().map(|(key, _)| key.clone());
                }
                out.pages = pages.into_iter().map(|(_, page)| page).collect();
                Ok(Ok(out))
            },
            |found| found,
        )
        .await
    }

    /// Every known page of a job in discovery order.
    pub async fn frontier(&self, id: &str) -> SondeResult<Vec<StoredPage>> {
        let id = id.to_owned();
        type Raw = (PageRow, i64, Option<String>);
        self.read(
            move |conn| {
                conn.prepare(
                    "SELECT id, key, url, depth, state, links FROM crawl_pages
                     WHERE job_id = ?1 ORDER BY depth, id",
                )?
                .query_map([&id], |r| {
                    let row = PageRow {
                        id: r.get(0)?,
                        key: r.get(1)?,
                        url: r.get(2)?,
                        depth: r.get(3)?,
                    };
                    Ok((row, r.get(4)?, r.get(5)?))
                })?
                .collect::<rusqlite::Result<Vec<Raw>>>()
            },
            |rows| {
                rows.into_iter()
                    .map(|(row, state, links)| {
                        let state = match state {
                            QUEUED => PageState::Queued,
                            SKIPPED => PageState::Skipped,
                            _ => PageState::Done(links.as_deref().map(decode).transpose()?),
                        };
                        Ok(StoredPage { row, state })
                    })
                    .collect()
            },
        )
        .await
    }

    /// Where the seed page ended up, if it was fetched.
    pub async fn seed_final_url(&self, id: &str) -> SondeResult<Option<String>> {
        let result: Option<ScrapeResponse> = self.seed_column(id, "result").await?;
        Ok(result.map(|r| r.page.final_url))
    }

    /// The error of the seed page, used to explain a job where nothing succeeded.
    pub async fn seed_error(&self, id: &str) -> SondeResult<Option<SondeError>> {
        self.seed_column(id, "error").await
    }

    async fn seed_column<T: DeserializeOwned + Send + 'static>(
        &self,
        id: &str,
        column: &'static str,
    ) -> SondeResult<Option<T>> {
        let id = id.to_owned();
        self.read(
            move |conn| {
                let sql =
                    format!("SELECT {column} FROM crawl_pages WHERE job_id = ?1 AND depth = 0");
                conn.query_row(&sql, [&id], |r| r.get(0)).optional()
            },
            |text: Option<Option<String>>| text.flatten().as_deref().map(decode).transpose(),
        )
        .await
    }

    /// Apply `change` and return the added pages with their ids. `None`, and nothing is
    /// written, once the job has ended or belongs to someone else.
    pub async fn apply(&self, job_id: &str, change: Change) -> SondeResult<Option<Vec<PageRow>>> {
        struct Finished {
            id: i64,
            state: i64,
            result: Option<String>,
            error: Option<String>,
        }
        // Results can be large: encode them neither here nor under the lock.
        let (finished, links, stamps, moved, added) = blocking(move || {
            let finished = change
                .finished
                .iter()
                .map(|(id, record)| {
                    let (state, result, error) = match record {
                        PageRecord::Result(r) => (DONE, Some(encode(r)?), None),
                        PageRecord::Error(e) => (DONE, None, Some(encode(e)?)),
                        PageRecord::Skipped => (SKIPPED, None, None),
                    };
                    Ok(Finished {
                        id: *id,
                        state,
                        result,
                        error,
                    })
                })
                .collect::<SondeResult<Vec<_>>>()?;
            let links = change
                .links
                .iter()
                .map(|(id, links)| Ok((*id, encode(links)?)))
                .collect::<SondeResult<Vec<_>>>()?;
            Ok((finished, links, change.stamps, change.moved, change.added))
        })
        .await?;

        let (job_id, owner) = (job_id.to_owned(), self.owner.clone());
        self.write(move |tx| {
            let ours: bool = tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM crawl_jobs
                 WHERE id = ?1 AND owner = ?2 AND status IN ('queued', 'running'))",
                params![job_id, owner],
                |r| r.get(0),
            )?;
            if !ours {
                return Ok(None);
            }
            let (mut total, mut completed, mut failed, mut bytes) = (0_i64, 0_i64, 0_i64, 0);
            for page in &finished {
                let changed = tx.execute(
                    "UPDATE crawl_pages SET state = ?2, result = ?3, error = ?4, done_seq =
                         CASE ?2 WHEN 1 THEN (SELECT COALESCE(MAX(done_seq), 0) + 1
                                              FROM crawl_pages WHERE job_id = ?5) END
                     WHERE id = ?1 AND state = 0",
                    params![page.id, page.state, page.result, page.error, job_id],
                )?;
                if changed == 0 {
                    continue;
                }
                match (page.state, &page.result) {
                    (SKIPPED, _) => total -= 1,
                    (_, Some(_)) => completed += 1,
                    (_, None) => failed += 1,
                }
                for text in [&page.result, &page.error].into_iter().flatten() {
                    bytes += text.len() as i64;
                }
            }
            for (id, links) in &links {
                bytes += links.len() as i64;
                tx.execute(
                    "UPDATE crawl_pages SET links = ?2 WHERE id = ?1",
                    params![id, links],
                )?;
            }
            for (id, stamp) in &stamps {
                let (landed_key, hash, validators) = match stamp {
                    Stamp::Content {
                        landed_key,
                        hash,
                        validators,
                    } => (Some(landed_key), Some(hash), Some(validators)),
                    Stamp::Gone => (None, None, None),
                };
                tx.execute(
                    "INSERT OR REPLACE INTO crawl_stamps
                     (job_id, key, url, depth, landed_key, hash, etag, last_modified)
                     SELECT job_id, key, url, depth, ?2, ?3, ?4, ?5 FROM crawl_pages WHERE id = ?1",
                    params![
                        id,
                        landed_key,
                        hash,
                        validators.and_then(|v| v.etag.as_ref()),
                        validators.and_then(|v| v.last_modified.as_ref()),
                    ],
                )?;
            }
            for (id, depth) in &moved {
                tx.execute(
                    "UPDATE crawl_pages SET depth = ?2 WHERE id = ?1",
                    params![id, depth],
                )?;
            }
            let mut rows = Vec::with_capacity(added.len());
            let mut insert = tx.prepare(
                "INSERT OR IGNORE INTO crawl_pages (job_id, key, url, depth)
                 VALUES (?1, ?2, ?3, ?4)",
            )?;
            for NewPage { key, url, depth } in &added {
                if insert.execute(params![job_id, key, url, depth])? == 1 {
                    rows.push(PageRow {
                        id: tx.last_insert_rowid(),
                        key: key.clone(),
                        url: url.clone(),
                        depth: *depth,
                    });
                }
            }
            total += rows.len() as i64;
            tx.execute(
                "UPDATE crawl_jobs SET total = total + ?2, completed = completed + ?3,
                     failed = failed + ?4, bytes = bytes + ?5 WHERE id = ?1",
                params![job_id, total, completed, failed, bytes],
            )?;
            Ok(Some(rows))
        })
        .await
    }

    /// Delete finished jobs that ended before `max_age`, and the oldest ones while all
    /// results together exceed `max_bytes`. Works in small steps so that running crawls
    /// are not held up, and continues what an earlier call left unfinished.
    pub async fn evict(
        &self,
        max_age: Option<Duration>,
        max_bytes: Option<u64>,
    ) -> SondeResult<()> {
        // Hidden first: nobody gets to see half a job.
        self.write(move |tx| {
            if let Some(age) = max_age.and_then(|a| chrono::Duration::from_std(a).ok())
                && let Some(cutoff) = Utc::now().checked_sub_signed(age)
            {
                tx.execute(
                    &format!(
                        "UPDATE crawl_jobs SET status = ?1
                         WHERE status IN ('completed', 'failed', 'cancelled')
                           AND finished_at < ?2 AND {NOT_NEEDED}"
                    ),
                    [DELETED, &timestamp(cutoff)],
                )?;
            }
            let Some(max_bytes) = max_bytes else {
                return Ok(());
            };
            let sum: i64 = tx.query_row(
                "SELECT COALESCE(SUM(bytes), 0) FROM crawl_jobs WHERE status <> ?1",
                [DELETED],
                |r| r.get(0),
            )?;
            let mut excess = sum.saturating_sub(i64::try_from(max_bytes).unwrap_or(i64::MAX));
            if excess <= 0 {
                return Ok(());
            }
            let finished: Vec<(i64, i64)> = tx
                .prepare(&format!(
                    "SELECT seq, bytes FROM crawl_jobs
                     WHERE status IN ('completed', 'failed', 'cancelled') AND {NOT_NEEDED}
                     ORDER BY finished_at, seq"
                ))?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            for (seq, bytes) in finished {
                if excess <= 0 {
                    break;
                }
                tx.execute(
                    "UPDATE crawl_jobs SET status = ?2 WHERE seq = ?1",
                    params![seq, DELETED],
                )?;
                excess -= bytes;
            }
            Ok(())
        })
        .await?;

        let mut deleted = false;
        while self.write(delete_step).await? {
            deleted = true;
        }
        if !deleted {
            return Ok(());
        }
        // Only databases with `auto_vacuum` shrink; the others reuse the space.
        loop {
            let conn = self.conn.clone();
            let shrunk = blocking(move || Self::lock(&conn, vacuum_step).map_err(db_error)).await?;
            if !shrunk {
                break;
            }
        }
        self.read(
            |conn| conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(())),
            Ok,
        )
        .await
    }

    pub async fn cache_get(&self, key: &str, ttl: Duration) -> SondeResult<Option<ScrapeResponse>> {
        let key = key.to_owned();
        let cutoff = cutoff_ms(ttl);
        self.read(
            move |conn| {
                conn.query_row(
                    "SELECT response FROM page_cache WHERE key = ?1 AND stored_ms > ?2",
                    params![key, cutoff],
                    |r| r.get(0),
                )
                .optional()
            },
            |text: Option<String>| text.as_deref().map(decode).transpose(),
        )
        .await
    }

    /// Also deletes the oldest copies while all together exceed `max_bytes`.
    pub async fn cache_put(
        &self,
        key: String,
        response: ScrapeResponse,
        max_bytes: u64,
    ) -> SondeResult<()> {
        let text = blocking(move || encode(&response)).await?;
        let max_bytes = i64::try_from(max_bytes).unwrap_or(i64::MAX);
        self.write(move |tx| {
            tx.execute(
                "INSERT OR REPLACE INTO page_cache (key, stored_ms, bytes, response)
                 VALUES (?1, ?2, ?3, ?4)",
                params![key, now_ms(), text.len() as i64, text],
            )?;
            tx.execute(
                "DELETE FROM page_cache WHERE rowid IN (
                     SELECT rowid FROM (
                         SELECT rowid, SUM(bytes) OVER (ORDER BY stored_ms DESC, rowid DESC) AS used
                         FROM page_cache)
                     WHERE used > ?1)",
                [max_bytes],
            )
            .map(drop)
        })
        .await
    }

    pub async fn cache_expire(&self, max_age: Duration) -> SondeResult<()> {
        let cutoff = cutoff_ms(max_age);
        self.write(move |tx| {
            tx.execute("DELETE FROM page_cache WHERE stored_ms <= ?1", [cutoff])
                .map(drop)
        })
        .await
    }
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> SondeResult<T> + Send + 'static,
) -> SondeResult<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|_| SondeError::new(ErrorCode::Storage, "database task failed"))?
}

fn read_job(conn: &Connection, id: &str) -> rusqlite::Result<Option<CrawlJob>> {
    let sql = format!("SELECT {JOB_COLUMNS} FROM crawl_jobs WHERE id = ?1 AND status <> ?2");
    conn.query_row(&sql, [id, DELETED], job_from).optional()
}

/// Set how each page of the completed job `id` differs from the crawl before it.
fn compare(tx: &Connection, id: &str) -> rusqlite::Result<()> {
    let previous: Option<String> = tx
        .query_row(
            "SELECT previous FROM crawl_jobs WHERE id = ?1 AND fingerprint IS NOT NULL",
            [id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    tx.execute(
        "UPDATE crawl_stamps AS now SET change = COALESCE(
             (SELECT CASE WHEN was.hash = now.hash THEN 'same' ELSE 'changed' END
              FROM crawl_stamps was
              WHERE was.job_id = ?2 AND was.landed_key = now.landed_key LIMIT 1),
             'new')
         WHERE job_id = ?1 AND landed_key IS NOT NULL",
        params![id, previous],
    )?;
    // Gone, unless the page is still there under another URL.
    tx.execute(
        "UPDATE crawl_stamps AS now SET change = 'removed'
         WHERE job_id = ?1 AND landed_key IS NULL AND EXISTS (
             SELECT 1 FROM crawl_stamps was
             WHERE was.job_id = ?2 AND was.landed_key IS NOT NULL
               AND (was.landed_key = now.key OR was.key = now.key)
               AND NOT EXISTS (SELECT 1 FROM crawl_stamps
                               WHERE job_id = ?1 AND landed_key = was.landed_key))",
        params![id, previous],
    )?;
    tx.execute(
        "UPDATE crawl_jobs SET unchecked = MAX(0,
             (SELECT COUNT(*) FROM crawl_stamps WHERE job_id = ?2 AND landed_key IS NOT NULL)
             - (SELECT COUNT(*) FROM crawl_stamps
                WHERE job_id = ?1 AND change IN ('same', 'changed', 'removed')))
         WHERE id = ?1",
        params![id, previous],
    )
    .map(drop)
}

/// Delete some pages of a deleted job, or the job once it has none. `false` when no such
/// job is left.
fn delete_step(tx: &Connection) -> rusqlite::Result<bool> {
    let job: Option<String> = tx
        .query_row(
            "SELECT id FROM crawl_jobs WHERE status = ?1 LIMIT 1",
            [DELETED],
            |r| r.get(0),
        )
        .optional()?;
    let Some(job) = job else {
        return Ok(false);
    };
    let mut stmt = tx.prepare(
        "SELECT id, COALESCE(octet_length(result), 0) FROM crawl_pages WHERE job_id = ?1 LIMIT ?2",
    )?;
    let mut rows = stmt.query(params![job, DELETE_ROWS as i64])?;
    let mut ids: Vec<i64> = Vec::new();
    let mut bytes = 0;
    while let Some(r) = rows.next()?
        && bytes < DELETE_BYTES
    {
        ids.push(r.get(0)?);
        bytes += r.get::<_, i64>(1)? as usize;
    }
    let mut delete = tx.prepare("DELETE FROM crawl_pages WHERE id = ?1")?;
    for id in &ids {
        delete.execute([id])?;
    }
    if ids.is_empty() {
        tx.execute("DELETE FROM crawl_stamps WHERE job_id = ?1", [&job])?;
        tx.execute("DELETE FROM crawl_jobs WHERE id = ?1", [&job])?;
    }
    Ok(true)
}

/// Return some free space to the file system. `false` when there is nothing to gain.
fn vacuum_step(conn: &mut Connection) -> rusqlite::Result<bool> {
    let free = |conn: &Connection| -> rusqlite::Result<i64> {
        conn.query_row("PRAGMA freelist_count", [], |r| r.get(0))
    };
    let before = free(conn)?;
    // One page is freed per step of the statement, so it has to run to its end.
    let mut stmt = conn.prepare(&format!("PRAGMA incremental_vacuum({VACUUM_PAGES})"))?;
    let mut rows = stmt.query([])?;
    while rows.next()?.is_some() {}
    let after = free(conn)?;
    Ok(after > 0 && after < before)
}

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

fn lease_end() -> i64 {
    now_ms() + LEASE.as_millis() as i64
}

fn cutoff_ms(ttl: Duration) -> i64 {
    let ttl = i64::try_from(ttl.as_millis()).unwrap_or(i64::MAX);
    now_ms().saturating_sub(ttl)
}
