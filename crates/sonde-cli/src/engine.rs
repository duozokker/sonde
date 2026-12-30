//! The real engine: every crate wired into one [`SondeRuntime`].

use crate::Role;
use sonde_browser::ChromiumBrowserPool;
use sonde_crawl::DefaultCrawler;
use sonde_egress::{DefaultEgressGuard, LocalEgressProxy};
use sonde_extract::DefaultExtractor;
use sonde_fetch::{TwoCaptchaSolver, WreqFetcher};
use sonde_proto::{
    BrowserPool, Crawler, EgressGuard, Extractor, Fetcher, SearchEngine, SondeConfig, SondeResult,
    SondeRuntime, TakeoverController,
};
use sonde_search::MetaSearchEngine;
use sonde_sources::Sources;
use sonde_takeover::DefaultTakeoverController;
use std::{
    os::unix::fs::DirBuilderExt,
    path::Path,
    sync::Arc,
    time::{Duration, SystemTime},
};

const OFFLOAD_MAX_AGE: Duration = Duration::from_secs(24 * 3600);
const CLEANUP_INTERVAL: Duration = Duration::from_secs(3600);

pub struct Engine {
    config: SondeConfig,
    egress: Arc<dyn EgressGuard>,
    fetcher: Arc<dyn Fetcher>,
    extractor: Arc<dyn Extractor>,
    crawler: Arc<DefaultCrawler>,
    role: Role,
    search: Arc<dyn SearchEngine>,
    pool: Arc<ChromiumBrowserPool>,
    takeover: Arc<dyn TakeoverController>,
}

impl Engine {
    /// Starts no browser yet, except the warm spares `config` asks for.
    pub async fn start(config: SondeConfig, role: Role) -> SondeResult<Arc<Self>> {
        // Cookies, crawled pages and search history: for this user only.
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&config.data_dir)?;
        let egress: Arc<dyn EgressGuard> = Arc::new(DefaultEgressGuard::from(&config));
        let fetcher: Arc<dyn Fetcher> = Arc::new(
            // Some sites answer only who comes back from a redirect with its cookie.
            WreqFetcher::from_config(&config, egress.clone())?.with_redirect_cookies(true),
        );
        let extractor: Arc<dyn Extractor> = Arc::new(DefaultExtractor::default());
        let proxy = LocalEgressProxy::new(egress.clone())
            .with_trusted_proxies(config.default_proxy.clone())
            .with_trusted_proxies(config.fallback_proxies.clone());
        let pool = Arc::new(
            ChromiumBrowserPool::start(config.clone(), egress.clone(), Arc::new(proxy))
                .await?
                .solving(
                    fetcher.clone(),
                    Arc::new(TwoCaptchaSolver::from_config(&config)?),
                ),
        );
        let browser: Arc<dyn BrowserPool> = pool.clone();
        let web = MetaSearchEngine::from_config(&config, fetcher.clone())
            .with_passages(extractor.clone());
        let search = Arc::new(Sources::new(fetcher.clone(), Arc::new(web)));
        let crawler = DefaultCrawler::builder(fetcher.clone(), extractor.clone())
            .browser(browser.clone())
            .fallback_proxy(!config.fallback_proxies.is_empty())
            .egress(egress.clone())
            .sources(search.clone())
            .data_dir(&config.data_dir)
            // Unfinished jobs belong to the daemon.
            .resume(role == Role::Daemon)
            .retention_hours(config.crawl_retention_hours)
            .store_max_mb(config.crawl_store_max_mb)
            .build()?;
        let takeover = DefaultTakeoverController::new(config.clone(), browser);
        Ok(Arc::new(Self {
            egress,
            fetcher,
            extractor,
            crawler: Arc::new(crawler),
            search,
            pool,
            takeover: Arc::new(takeover),
            role,
            config,
        }))
    }

    /// Close every browser and wait for it.
    pub async fn shutdown(&self) {
        // Interrupting a command means its crawl too, not that a daemon should finish it.
        if self.role == Role::Command {
            self.crawler.cancel_own().await;
        }
        self.pool.shutdown().await;
    }

    /// Deletes old offloaded tool results until dropped.
    pub async fn clean_up_forever(&self) {
        let dir = self.config.data_dir.join("offload");
        loop {
            delete_older_than(&dir, OFFLOAD_MAX_AGE);
            tokio::time::sleep(CLEANUP_INTERVAL).await;
        }
    }
}

/// Only what `sonde-mcp` writes there: `<uuid>.txt`, or `<uuid>.tmp` after a crash.
fn delete_older_than(dir: &Path, age: Duration) {
    let Some(limit) = SystemTime::now().checked_sub(age) else {
        return;
    };
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let old = entry
            .metadata()
            .and_then(|m| Ok(m.is_file() && m.modified()? < limit))
            .unwrap_or(false);
        if old && is_offload(&entry.path()) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn is_offload(path: &Path) -> bool {
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    let uuid = stem.len() == 36 && stem.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-');
    uuid && path.extension().is_some_and(|e| e == "txt" || e == "tmp")
}

impl SondeRuntime for Engine {
    fn config(&self) -> &SondeConfig {
        &self.config
    }
    fn egress(&self) -> Arc<dyn EgressGuard> {
        self.egress.clone()
    }
    fn fetcher(&self) -> Arc<dyn Fetcher> {
        self.fetcher.clone()
    }
    fn extractor(&self) -> Arc<dyn Extractor> {
        self.extractor.clone()
    }
    fn crawler(&self) -> Arc<dyn Crawler> {
        self.crawler.clone()
    }
    fn search(&self) -> Arc<dyn SearchEngine> {
        self.search.clone()
    }
    fn browser(&self) -> Arc<dyn BrowserPool> {
        self.pool.clone()
    }
    fn takeover(&self) -> Arc<dyn TakeoverController> {
        self.takeover.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleanup_deletes_only_old_results() {
        let dir = tempfile::tempdir().unwrap();
        let old = SystemTime::now() - Duration::from_secs(48 * 3600);
        let id = "01a2ba5e-c4da-75e4-9d61-14602a963e09";
        let name = |ext: &str| dir.path().join(format!("{id}.{ext}"));
        let (fresh, other) = (dir.path().join(id.replace("09", "10") + ".txt"), name("db"));
        let foreign = dir.path().join("notes.txt");
        for (path, aged) in [
            (&name("txt"), true),
            (&name("tmp"), true),
            (&other, true),
            (&foreign, true),
            (&fresh, false),
        ] {
            let file = std::fs::File::create(path).unwrap();
            if aged {
                file.set_modified(old).unwrap();
            }
        }
        delete_older_than(dir.path(), OFFLOAD_MAX_AGE);
        assert!(!name("txt").exists() && !name("tmp").exists());
        assert!(fresh.exists() && other.exists() && foreign.exists());
        delete_older_than(&dir.path().join("missing"), OFFLOAD_MAX_AGE);
    }
}
