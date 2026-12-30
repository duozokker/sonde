//! How much may come through the fallback proxies in a day.

use chrono::Utc;
use std::sync::{Mutex, PoisonError};

const MB: u64 = 1_000_000;

/// Bytes a day, in UTC. Starts at zero with the process.
#[derive(Default)]
pub(crate) struct Budget {
    /// 0 is unlimited.
    max: u64,
    /// The day, and what was used on it.
    used: Mutex<(i64, u64)>,
}

impl Budget {
    pub(crate) fn of_mb(max: u64) -> Self {
        Self {
            max: max.saturating_mul(MB),
            ..Self::default()
        }
    }

    pub(crate) fn add(&self, bytes: usize) {
        self.add_on(Utc::now().timestamp() / 86_400, bytes as u64);
    }

    pub(crate) fn is_spent(&self) -> bool {
        self.is_spent_on(Utc::now().timestamp() / 86_400)
    }

    fn add_on(&self, day: i64, bytes: u64) {
        if self.max == 0 {
            return;
        }
        let mut used = self.used.lock().unwrap_or_else(PoisonError::into_inner);
        // At midnight somebody may still come with yesterday.
        if used.0 < day {
            *used = (day, 0);
        }
        let before = used.1;
        used.1 = before.saturating_add(bytes);
        if before < self.max && used.1 >= self.max {
            let mb = self.max / MB;
            tracing::warn!(
                mb,
                "the fallback proxies are not used again before 0:00 UTC"
            );
        }
    }

    fn is_spent_on(&self, day: i64) -> bool {
        let used = self.used.lock().unwrap_or_else(PoisonError::into_inner);
        self.max > 0 && used.0 >= day && used.1 >= self.max
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_day_has_its_own() {
        let budget = Budget::of_mb(1);
        budget.add_on(1, MB - 1);
        assert!(!budget.is_spent_on(1));
        budget.add_on(1, 1);
        assert!(budget.is_spent_on(1));
        assert!(!budget.is_spent_on(2));
        budget.add_on(2, 1);
        assert!(!budget.is_spent_on(2), "yesterday's does not count");
        budget.add_on(1, 1);
        budget.add_on(2, MB - 2);
        assert!(budget.is_spent_on(2), "nothing of today is lost");
        assert!(budget.is_spent_on(1));
        let off = Budget::default();
        off.add_on(1, u64::MAX);
        assert!(!off.is_spent_on(1));
    }
}
