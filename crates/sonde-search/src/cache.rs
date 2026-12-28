//! SQLite cache: whole responses by request (TTL) and a full-text index of every
//! page seen, which answers when no engine does.

use crate::{canonical::canonicalize_url, text};
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use sonde_proto::{ErrorCode, SearchHit, SearchResponse, SondeError, SondeResult};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheConfig {
    /// `None` keeps the cache in memory.
    pub path: Option<PathBuf>,
    /// Lifetime of a complete response. News and partial answers expire sooner.
    pub ttl: Duration,
    pub max_responses: u32,
    /// How long pages stay in the full-text index.
    pub page_ttl: Duration,
    pub max_pages: u32,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            path: None,
            ttl: Duration::from_secs(15 * 60),
            max_responses: 2_000,
            page_ttl: Duration::from_secs(7 * 24 * 3600),
            max_pages: 20_000,
        }
    }
}

/// Cheap to clone.
#[derive(Clone)]
pub struct SearchCache {
    db: Arc<Mutex<Connection>>,
    config: Arc<CacheConfig>,
    /// Calls to [`Self::index`] so far.
    indexed: Arc<AtomicU32>,
}

/// Size limits are enforced once per this many answers, and with the first one, since a
/// command-line process may see no other.
const CLEANUP_INTERVAL: u32 = 64;

const SCHEMA: &str = "
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
CREATE TABLE IF NOT EXISTS responses (
    key TEXT PRIMARY KEY, body TEXT NOT NULL, expires_at INTEGER NOT NULL
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS responses_expiry ON responses (expires_at);
CREATE TABLE IF NOT EXISTS pages (
    id INTEGER PRIMARY KEY, canonical TEXT NOT NULL UNIQUE, url TEXT NOT NULL,
    title TEXT NOT NULL, snippet TEXT NOT NULL, published TEXT, seen_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS pages_age ON pages (seen_at);
CREATE VIRTUAL TABLE IF NOT EXISTS pages_fts USING fts5 (
    title, snippet, content = 'pages', content_rowid = 'id',
    tokenize = 'unicode61 remove_diacritics 2'
);
CREATE TRIGGER IF NOT EXISTS pages_insert AFTER INSERT ON pages BEGIN
    INSERT INTO pages_fts (rowid, title, snippet) VALUES (new.id, new.title, new.snippet);
END;
CREATE TRIGGER IF NOT EXISTS pages_delete AFTER DELETE ON pages BEGIN
    INSERT INTO pages_fts (pages_fts, rowid, title, snippet)
    VALUES ('delete', old.id, old.title, old.snippet);
END;
CREATE TRIGGER IF NOT EXISTS pages_update AFTER UPDATE ON pages BEGIN
    INSERT INTO pages_fts (pages_fts, rowid, title, snippet)
    VALUES ('delete', old.id, old.title, old.snippet);
    INSERT INTO pages_fts (rowid, title, snippet) VALUES (new.id, new.title, new.snippet);
END;
";

fn storage(e: impl std::fmt::Display) -> SondeError {
    SondeError::new(ErrorCode::Storage, format!("search cache: {e}"))
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn in_ms(d: Duration) -> i64 {
    i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
}

/// Queries are private, so the file is created for its owner only.
fn create_private(path: &Path) -> std::io::Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.append(true).create(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path).map(drop)
}

impl SearchCache {
    pub fn open(config: CacheConfig) -> SondeResult<Self> {
        let db = match &config.path {
            Some(path) => {
                create_private(path).map_err(storage)?;
                Connection::open(path)
            }
            None => Connection::open_in_memory(),
        }
        .map_err(storage)?;
        db.busy_timeout(Duration::from_millis(500))
            .map_err(storage)?;
        db.execute_batch(SCHEMA).map_err(storage)?;
        Ok(Self {
            db: Arc::new(Mutex::new(db)),
            config: Arc::new(config),
            indexed: Arc::default(),
        })
    }

    pub(crate) fn ttl(&self) -> Duration {
        self.config.ttl
    }

    /// Hash of whatever identifies a request.
    pub(crate) fn key(parts: &impl serde::Serialize) -> SondeResult<String> {
        Ok(hex::encode(Sha256::digest(serde_json::to_vec(parts)?)))
    }

    async fn run<T: Send + 'static>(
        &self,
        job: impl FnOnce(&mut Connection, &CacheConfig) -> rusqlite::Result<T> + Send + 'static,
    ) -> SondeResult<T> {
        let this = self.clone();
        tokio::task::spawn_blocking(move || {
            let mut db = this.db.lock().unwrap_or_else(PoisonError::into_inner);
            job(&mut db, &this.config).map_err(storage)
        })
        .await
        .map_err(storage)?
    }

    pub(crate) async fn get(&self, key: String) -> SondeResult<Option<SearchResponse>> {
        let body: Option<String> = self
            .run(move |db, _| {
                db.prepare_cached("SELECT body FROM responses WHERE key = ?1 AND expires_at > ?2")?
                    .query_row(params![key, now_ms()], |r| r.get(0))
                    .optional()
            })
            .await?;
        // An entry written by another version is a miss.
        Ok(body.and_then(|b| serde_json::from_str(&b).ok()))
    }

    /// Store a response. One small row, so that waiting for it costs next to nothing
    /// and even a process that ends right after its answer keeps it.
    pub(crate) async fn put(
        &self,
        key: String,
        response: &SearchResponse,
        ttl: Duration,
    ) -> SondeResult<()> {
        let body = serde_json::to_string(response)?;
        self.run(move |db, _| {
            let now = now_ms();
            let tx = db.transaction()?;
            tx.prepare_cached(
                "INSERT OR REPLACE INTO responses (key, body, expires_at) VALUES (?1, ?2, ?3)",
            )?
            .execute(params![key, body, now.saturating_add(in_ms(ttl))])?;
            tx.prepare_cached("DELETE FROM responses WHERE expires_at <= ?1")?
                .execute([now])?;
            tx.commit()
        })
        .await
    }

    /// Add pages to the full-text index, and now and then enforce the size limits. Takes
    /// a while; nobody should wait for it.
    pub(crate) async fn index(&self, hits: Vec<SearchHit>) -> SondeResult<()> {
        let clean = self
            .indexed
            .fetch_add(1, Ordering::Relaxed)
            .is_multiple_of(CLEANUP_INTERVAL);
        self.run(move |db, config| {
            let now = now_ms();
            let tx = db.transaction()?;
            {
                let mut upsert = tx.prepare_cached(
                    "INSERT INTO pages (canonical, url, title, snippet, published, seen_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                     ON CONFLICT (canonical) DO UPDATE SET url = excluded.url,
                        title = excluded.title, snippet = excluded.snippet,
                        published = excluded.published, seen_at = excluded.seen_at",
                )?;
                for h in &hits {
                    let Some(canonical) = canonicalize_url(&h.url) else {
                        continue;
                    };
                    upsert.execute(params![
                        canonical,
                        h.url,
                        h.title,
                        h.snippet,
                        h.published_date,
                        now
                    ])?;
                }
            }
            if !clean {
                return tx.commit();
            }
            tx.prepare_cached(
                "DELETE FROM responses WHERE key IN
                 (SELECT key FROM responses ORDER BY expires_at DESC LIMIT -1 OFFSET ?1)",
            )?
            .execute([config.max_responses])?;
            tx.prepare_cached("DELETE FROM pages WHERE seen_at <= ?1")?
                .execute([now.saturating_sub(in_ms(config.page_ttl))])?;
            tx.prepare_cached(
                "DELETE FROM pages WHERE id IN
                 (SELECT id FROM pages ORDER BY seen_at DESC LIMIT -1 OFFSET ?1)",
            )?
            .execute([config.max_pages])?;
            tx.commit()
        })
        .await
    }

    /// Pages seen earlier that contain every term of `query`, best match first.
    pub async fn search_pages(&self, query: &str, limit: u32) -> SondeResult<Vec<SearchHit>> {
        // Terms are alphanumeric only, so quoting is enough to disarm FTS syntax.
        let terms: Vec<_> = text::terms(query)
            .iter()
            .map(|t| format!("\"{t}\""))
            .collect();
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        let expression = terms.join(" ");
        self.run(move |db, config| {
            let oldest = now_ms().saturating_sub(in_ms(config.page_ttl));
            db.prepare_cached(
                "SELECT p.url, p.title, p.snippet, p.published
                 FROM pages_fts JOIN pages p ON p.id = pages_fts.rowid
                 WHERE pages_fts MATCH ?1 AND p.seen_at > ?2
                 ORDER BY bm25(pages_fts, 3.0, 1.0) LIMIT ?3",
            )?
            .query_map(params![expression, oldest, limit], |r| {
                Ok(SearchHit {
                    url: r.get(0)?,
                    title: r.get(1)?,
                    snippet: r.get(2)?,
                    published_date: r.get(3)?,
                    ..SearchHit::default()
                })
            })?
            .collect()
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(urls: &[(&str, &str)]) -> SearchResponse {
        SearchResponse {
            query: "q".to_owned(),
            results: urls
                .iter()
                .map(|(url, title)| SearchHit {
                    url: (*url).to_owned(),
                    title: (*title).to_owned(),
                    ..SearchHit::default()
                })
                .collect(),
            ..SearchResponse::default()
        }
    }
    const HOUR: Duration = Duration::from_secs(3600);

    #[tokio::test]
    async fn round_trip_and_expiry() {
        let c = SearchCache::open(CacheConfig::default()).unwrap();
        let r = response(&[("https://a.com/", "A")]);
        c.put("k".into(), &r, HOUR).await.unwrap();
        assert_eq!(c.get("k".into()).await.unwrap(), Some(r.clone()));
        assert_eq!(c.get("other".into()).await.unwrap(), None);
        c.put("k".into(), &r, Duration::ZERO).await.unwrap();
        assert_eq!(c.get("k".into()).await.unwrap(), None);
    }

    #[tokio::test]
    async fn survives_a_restart_and_is_private() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/search_cache.db");
        let config = CacheConfig {
            path: Some(path.clone()),
            ..CacheConfig::default()
        };
        let r = response(&[("https://a.com/", "A")]);
        let c = SearchCache::open(config.clone()).unwrap();
        c.put("k".into(), &r, HOUR).await.unwrap();
        drop(c);
        let c = SearchCache::open(config).unwrap();
        assert_eq!(c.get("k".into()).await.unwrap(), Some(r));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[tokio::test]
    async fn eviction_keeps_the_newest() {
        let c = SearchCache::open(CacheConfig {
            max_responses: 2,
            max_pages: 1,
            ..CacheConfig::default()
        })
        .unwrap();
        for (i, key) in ["a", "b", "c"].into_iter().enumerate() {
            let ttl = HOUR * (i as u32 + 1);
            c.put(key.into(), &response(&[]), ttl).await.unwrap();
        }
        let two = response(&[
            ("https://a.com/", "tokio one"),
            ("https://b.com/", "tokio two"),
        ]);
        c.index(two.results).await.unwrap();
        assert!(c.get("a".into()).await.unwrap().is_none());
        assert!(c.get("c".into()).await.unwrap().is_some());
        assert_eq!(c.search_pages("tokio", 9).await.unwrap().len(), 1);

        // The next cleanup comes after a batch, not with every answer.
        for i in 1..=CLEANUP_INTERVAL {
            let url = format!("https://site{i}.com/");
            let one = response(&[(&url, "tokio again")]);
            c.index(one.results).await.unwrap();
            let kept = c.search_pages("tokio", 99).await.unwrap().len();
            let want = if i < CLEANUP_INTERVAL { i + 1 } else { 1 };
            assert_eq!(kept, want as usize);
        }
    }

    #[tokio::test]
    async fn full_text_search_needs_every_term_and_sees_updates() {
        let c = SearchCache::open(CacheConfig::default()).unwrap();
        let r = response(&[
            ("https://a.com/", "Tokio runtime für Rust"),
            ("https://b.com/", "Rust game"),
        ]);
        c.index(r.results).await.unwrap();
        let found = c.search_pages("rust TOKIO", 9).await.unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].url, "https://a.com/");

        let r = response(&[("http://www.a.com", "Renamed")]);
        c.index(r.results).await.unwrap();
        assert!(c.search_pages("tokio", 9).await.unwrap().is_empty());
        assert_eq!(c.search_pages("renamed", 9).await.unwrap().len(), 1);

        for hostile in ["\" OR *", "NEAR(a b)", "title:x", "", "-"] {
            c.search_pages(hostile, 9).await.unwrap();
        }
    }
}
