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

/// Break a host gets after its first refusal, and the longest one.
const FIRST_GAP: Duration = Duration::from_millis(500);
const MAX_GAP: Duration = Duration::from_secs(30);
const GAP_GONE: Duration = Duration::from_millis(100);
/// Good answers in a row before a host is asked a little faster again.
const FIRST_CALM: u32 = 8;
const MAX_CALM: u32 = 128;

/// How fast one job asks one host. A refusal (429) slows it down to one request at a time
/// with a gap in between; every run of good answers then takes back a part of that. Each
/// further refusal doubles the gap and the run, so the pace settles near what the host
/// allows. The idea is Scrapy's AutoThrottle.
#[derive(Debug, Default)]
pub(crate) struct Pace {
    /// Parallel requests taken away.
    held: usize,
    gap: Duration,
    calm: u32,
    needed: u32,
    /// No good answer since the last refusal.
    refused: bool,
}

impl Pace {
    /// Requests that may run at the same time out of `full`.
    pub fn slots(&self, full: usize) -> usize {
        full.saturating_sub(self.held).max(1)
    }

    pub fn gap(&self) -> Duration {
        self.gap
    }

    pub fn refused(&mut self) {
        // Requests that were under way together report the same refusal.
        if self.refused {
            return;
        }
        self.refused = true;
        self.held = usize::MAX;
        self.gap = (self.gap * 2).clamp(FIRST_GAP, MAX_GAP);
        self.needed = (self.needed * 2).clamp(FIRST_CALM, MAX_CALM);
        self.calm = 0;
    }

    pub fn answered(&mut self, full: usize) {
        self.refused = false;
        if self.held == 0 && self.gap.is_zero() {
            return;
        }
        self.calm += 1;
        if self.calm >= self.needed {
            self.calm = 0;
            self.held = self.held.min(full.saturating_sub(1)).saturating_sub(1);
            self.gap /= 2;
            if self.gap < GAP_GONE {
                self.gap = Duration::ZERO;
            }
        }
    }
}
