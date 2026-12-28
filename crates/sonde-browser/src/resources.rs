//! Things a browser occupies. Each cleans up after itself even when only dropped.

use crate::cdp::CdpTransport;
use crate::chromium::reap_orphans;
use sonde_proto::{EgressProxy, ErrorCode, ProxyRoute, SondeError, SondeResult, new_id};
use std::{
    fs::File,
    net::SocketAddr,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

/// An open listener of the egress proxy.
pub(crate) struct Egress {
    proxy: Arc<dyn EgressProxy>,
    id: Option<String>,
    pub addr: SocketAddr,
}

impl Egress {
    pub async fn open(proxy: &Arc<dyn EgressProxy>, route: ProxyRoute) -> SondeResult<Self> {
        let endpoint = proxy.open(route).await?;
        Ok(Self {
            proxy: proxy.clone(),
            id: Some(endpoint.id),
            addr: endpoint.addr,
        })
    }
    pub async fn close(mut self) {
        if let Some(id) = self.id.take()
            && let Err(e) = self.proxy.close(&id).await
        {
            tracing::warn!(code = %e.code, "closing an egress listener failed");
        }
    }
}

impl Drop for Egress {
    fn drop(&mut self) {
        if let Some(id) = self.id.take()
            && let Ok(rt) = tokio::runtime::Handle::try_current()
        {
            let proxy = self.proxy.clone();
            rt.spawn(async move { proxy.close(&id).await });
        }
    }
}

/// Create a directory only this user can enter: it will hold cookies.
pub(crate) fn private_dir(path: &Path) -> SondeResult<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    Ok(())
}

const LOCK: &str = ".lock";

fn warn_reaped(orphans: usize) {
    if orphans > 0 {
        tracing::warn!(orphans, "killed browsers left behind by an earlier run");
    }
}

/// A directory on disk, deleted at the end if it is temporary.
pub(crate) struct Dir {
    pub path: PathBuf,
    temporary: bool,
    /// Held as long as the directory is in use, across processes.
    _lock: Option<File>,
}

impl Dir {
    pub fn create(path: PathBuf, temporary: bool) -> SondeResult<Self> {
        private_dir(&path)?;
        Ok(Self {
            path,
            temporary,
            _lock: None,
        })
    }

    /// The persistent profile `name`, for one browser at a time on this machine.
    pub fn profile(browser_root: &Path, name: &str) -> SondeResult<Self> {
        let locks = browser_root.join("locks");
        private_dir(&locks)?;
        let lock = File::create(locks.join(name))?;
        if lock.try_lock().is_err() {
            return Err(
                SondeError::new(ErrorCode::Conflict, "profile is already in use")
                    .with_fix("Close the session that uses it first."),
            );
        }
        let path = browser_root.join("profiles").join(name);
        private_dir(&path)?;
        // Nobody holds the profile, so a browser still on it outlived its server.
        warn_reaped(reap_orphans(&path));
        Ok(Self {
            path,
            temporary: false,
            _lock: Some(lock),
        })
    }

    /// This process's own directory, so a daemon, MCP servers and one-shot commands can
    /// share a data directory. Also clears what killed processes left behind.
    pub fn run(browser_root: &Path) -> SondeResult<Self> {
        let runs = browser_root.join("run");
        private_dir(&runs)?;
        // Without this a sweep could take a new directory before its owner locks it.
        let claim = File::create(browser_root.join("run.lock"))?;
        claim.lock()?;
        for entry in std::fs::read_dir(&runs)?.flatten() {
            let path = entry.path();
            let abandoned = File::create(path.join(LOCK)).is_ok_and(|f| f.try_lock().is_ok());
            if abandoned {
                warn_reaped(reap_orphans(&path));
                let _ = std::fs::remove_dir_all(&path);
            }
        }
        let path = runs.join(new_id("run"));
        private_dir(&path)?;
        let lock = File::create(path.join(LOCK))?;
        lock.lock()?;
        Ok(Self {
            path,
            temporary: true,
            _lock: Some(lock),
        })
    }

    async fn remove(mut self) {
        if !std::mem::take(&mut self.temporary) {
            return;
        }
        // A dying renderer may still add a file between listing and removal.
        for attempt in 1..=5 {
            match tokio::fs::remove_dir_all(&self.path).await {
                Ok(()) => return,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
                Err(_) => tokio::time::sleep(Duration::from_millis(20 * attempt)).await,
            }
        }
        tracing::warn!("a temporary browser directory could not be removed");
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        if self.temporary {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

/// A running browser with everything that belongs to it.
pub(crate) struct OwnedBrowser {
    // Field order is drop order: the process goes before its proxy and files.
    pub transport: Arc<dyn CdpTransport>,
    pub egress: Egress,
    pub profile: Dir,
    pub downloads: Dir,
}

impl OwnedBrowser {
    pub async fn dispose(self) {
        // Only a persistent profile has anything worth flushing.
        self.transport.shutdown(!self.profile.temporary).await;
        self.egress.close().await;
        self.profile.remove().await;
        self.downloads.remove().await;
    }
    pub fn is_gone(&self) -> bool {
        *self.transport.closed().borrow()
    }
}
