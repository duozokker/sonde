//! Limits shared by every job: the pause between requests to one host, and how much
//! runs at the same time.

use dashmap::DashMap;
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore},
    time::{Instant, sleep_until},
};

const PRUNE_AT: usize = 4096;

/// A process-wide limit on concurrent work.
#[derive(Debug, Clone)]
pub(crate) struct Slots(Arc<Semaphore>);

/// Permission to do one piece of work, until dropped.
pub(crate) type Slot = Option<OwnedSemaphorePermit>;

impl Slots {
    pub fn new(n: usize) -> Self {
        Self(Arc::new(Semaphore::new(n.clamp(1, Semaphore::MAX_PERMITS))))
    }

    pub async fn take(&self) -> Slot {
        // Fails only for a closed semaphore, and this one never is.
        self.0.clone().acquire_owned().await.ok()
    }
}

#[derive(Debug, Default)]
pub(crate) struct HostLimiter {
    /// Earliest start of the next request per host.
    next: DashMap<String, Instant>,
}

impl HostLimiter {
    /// Wait until `host` may be asked again and `slots` has room. The next request to
    /// the host then has to keep a distance of `delay`.
    pub async fn wait(&self, host: &str, delay: Duration, slots: &Slots) -> Slot {
        if self.next.len() > PRUNE_AT {
            let now = Instant::now();
            self.next.retain(|_, at| *at > now);
        }
        loop {
            let ready = self.next.get(host).map(|at| *at);
            if let Some(at) = ready {
                sleep_until(at).await;
            }
            // Taken last, so that nobody holds a slot while sleeping.
            let slot = slots.take().await;
            let now = Instant::now();
            let mut next = self.next.entry(host.to_owned()).or_insert(now);
            // Meanwhile another request may have gone first, or the host asked for a pause.
            if *next <= now {
                *next = now + delay;
                return slot;
            }
        }
    }

    /// Hold back all requests to `host`, e.g. after a 429.
    pub fn penalize(&self, host: &str, pause: Duration) {
        let until = Instant::now() + pause;
        let mut slot = self.next.entry(host.to_owned()).or_insert(until);
        *slot = (*slot).max(until);
    }
}
