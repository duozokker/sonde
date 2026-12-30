//! What the steps of one read share: the time they have, and the word of a site that has enough.

use sonde_proto::{ErrorCode, SondeError, SondeResult};
use std::{
    sync::{Mutex, PoisonError},
    time::Duration,
};
use tokio::time::{Instant, timeout_at};

pub(crate) struct Budget {
    of: Duration,
    end: Instant,
    /// The `429` after which nothing more is asked.
    enough: Mutex<Option<SondeError>>,
}

impl Budget {
    pub(crate) fn new(of: Duration) -> Self {
        Self {
            of,
            end: Instant::now() + of,
            enough: Mutex::default(),
        }
    }

    pub(crate) fn enough(&self) -> Option<SondeError> {
        let enough = self.enough.lock().unwrap_or_else(PoisonError::into_inner);
        enough.clone()
    }

    /// Does this step if there is time left and the site did not ask to be left alone. A step
    /// may consist of others: then each of them asks again.
    pub(crate) async fn step<T>(
        &self,
        work: impl Future<Output = SondeResult<T>>,
    ) -> SondeResult<T> {
        if let Some(enough) = self.enough() {
            return Err(enough);
        }
        let late = || Err(SondeError::timeout("reading", self.of.as_millis() as u64));
        if Instant::now() >= self.end {
            return late();
        }
        let got = timeout_at(self.end, work).await;
        let got = got.unwrap_or_else(|_| late());
        if let Err(e) = &got
            && e.code == ErrorCode::RateLimited
        {
            let mut enough = self.enough.lock().unwrap_or_else(PoisonError::into_inner);
            enough.get_or_insert_with(|| e.clone());
        }
        got
    }
}
