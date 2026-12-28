//! Per-engine circuit breaker.

use serde::{Deserialize, Serialize};
use sonde_proto::{ErrorCode, SondeError};
use std::{
    sync::{Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BreakerConfig {
    /// Consecutive transient failures (timeouts, 5xx) before the engine is paused.
    pub failure_threshold: u32,
    /// First pause after transient failures; doubles each time.
    pub base_backoff: Duration,
    /// First pause after a captcha, rate limit or rejected key; doubles each time.
    pub block_backoff: Duration,
    /// Also caps a `Retry-After` sent by the engine.
    pub max_backoff: Duration,
}

impl Default for BreakerConfig {
    fn default() -> Self {
        Self {
            failure_threshold: 3,
            base_backoff: Duration::from_secs(5),
            block_backoff: Duration::from_secs(60),
            max_backoff: Duration::from_secs(3600),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineStatus {
    Healthy,
    /// Failed recently, still queried.
    Degraded,
    /// Paused until `retry_after_ms` has passed, then probed with one request.
    CoolingDown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineHealth {
    pub engine: String,
    pub status: EngineStatus,
    pub consecutive_failures: u32,
    pub retry_after_ms: Option<u64>,
    pub last_error: Option<ErrorCode>,
}

#[derive(Debug, Default)]
struct State {
    failures: u32,
    /// Pauses since the last success; drives the backoff.
    pauses: u32,
    open_until: Option<Instant>,
    /// Counts pauses and never goes back: answers to calls from before the latest pause
    /// say nothing about the engine now.
    generation: u64,
    last_error: Option<SondeError>,
}

/// What another process needs to know about an engine in trouble.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Trouble {
    pub failures: u32,
    pub pauses: u32,
    pub pause_left: Duration,
    pub code: ErrorCode,
}

#[derive(Debug)]
pub(crate) struct Breaker {
    config: BreakerConfig,
    state: Mutex<State>,
}

/// Permission for one call.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Permit {
    probe: bool,
    generation: u64,
}

/// The engine itself refused; retrying soon only makes it worse.
fn is_block(code: ErrorCode) -> bool {
    matches!(
        code,
        ErrorCode::ChallengeBlocked
            | ErrorCode::RateLimited
            | ErrorCode::CaptchaFailed
            | ErrorCode::Unauthorized
            | ErrorCode::Forbidden
            | ErrorCode::EgressBlocked
            | ErrorCode::NotConfigured
    )
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

impl Breaker {
    pub fn new(config: BreakerConfig) -> Self {
        Self {
            config,
            state: Mutex::default(),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Continue where an earlier process stopped.
    pub fn restore(&self, trouble: &Trouble, now: Instant) {
        let code = trouble.code;
        let mut s = self.state();
        s.failures = trouble.failures;
        s.pauses = trouble.pauses;
        s.last_error = Some(SondeError::new(code, format!("failed earlier with {code}")));
        // A pause that is over leaves the probe to the next caller.
        s.open_until =
            (trouble.pauses > 0).then(|| now + trouble.pause_left.min(self.config.max_backoff));
    }

    /// `None` when the engine is fine.
    pub fn trouble(&self, now: Instant) -> Option<Trouble> {
        let s = self.state();
        Some(Trouble {
            failures: s.failures,
            pauses: s.pauses,
            pause_left: s
                .open_until
                .map_or(Duration::ZERO, |t| t.duration_since(now)),
            code: s.last_error.as_ref()?.code,
        })
    }

    pub fn is_open(&self, now: Instant) -> bool {
        self.state().open_until.is_some_and(|t| t > now)
    }

    /// `Err` while paused. After the pause one caller gets a probe; `lease` keeps
    /// the others out until it reports, or expires if it never does.
    pub fn acquire(&self, now: Instant, lease: Duration) -> Result<Permit, SondeError> {
        let mut s = self.state();
        let generation = s.generation;
        match s.open_until {
            None => Ok(Permit {
                probe: false,
                generation,
            }),
            Some(until) if until > now => {
                let code = s
                    .last_error
                    .as_ref()
                    .map_or(ErrorCode::UpstreamFailed, |e| e.code);
                Err(
                    SondeError::new(code, format!("skipped: cooling down after {code}"))
                        .with_retry_after_ms(millis(until - now)),
                )
            }
            Some(_) => {
                s.open_until = Some(now + lease);
                Ok(Permit {
                    probe: true,
                    generation,
                })
            }
        }
    }

    pub fn success(&self, permit: Permit) {
        let mut s = self.state();
        if permit.generation == s.generation {
            *s = State {
                generation: s.generation,
                ..State::default()
            };
        }
    }

    pub fn failure(&self, permit: Permit, now: Instant, error: &SondeError) {
        let mut s = self.state();
        if permit.generation != s.generation {
            return;
        }
        if matches!(error.code, ErrorCode::InvalidRequest | ErrorCode::Cancelled) {
            // Says nothing about the engine: hand the probe to the next caller.
            if permit.probe {
                s.open_until = Some(now);
            }
            return;
        }
        s.failures = s.failures.saturating_add(1);
        s.last_error = Some(error.clone());
        let block = is_block(error.code);
        if !(block || permit.probe || s.failures >= self.config.failure_threshold) {
            return;
        }
        let base = if block {
            self.config.block_backoff
        } else {
            self.config.base_backoff
        };
        let asked = Duration::from_millis(error.retry_after_ms.unwrap_or(0));
        let pause = base
            .saturating_mul(1 << s.pauses.min(16))
            .max(asked)
            .min(self.config.max_backoff);
        s.pauses = s.pauses.saturating_add(1);
        s.generation += 1;
        s.open_until = Some(now + pause);
    }

    pub fn snapshot(&self, engine: &str, now: Instant) -> EngineHealth {
        let s = self.state();
        let left = s
            .open_until
            .and_then(|t| t.checked_duration_since(now))
            .filter(|d| !d.is_zero());
        EngineHealth {
            engine: engine.to_owned(),
            status: match (left, s.failures) {
                (Some(_), _) => EngineStatus::CoolingDown,
                (None, 0) => EngineStatus::Healthy,
                (None, _) => EngineStatus::Degraded,
            },
            consecutive_failures: s.failures,
            retry_after_ms: left.map(millis),
            last_error: s.last_error.as_ref().map(|e| e.code),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEASE: Duration = Duration::from_secs(2);
    fn err(code: ErrorCode) -> SondeError {
        SondeError::new(code, "x")
    }
    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn transient_failures_need_a_streak() {
        let b = Breaker::new(BreakerConfig::default());
        let t = Instant::now();
        for _ in 0..2 {
            let p = b.acquire(t, LEASE).unwrap();
            b.failure(p, t, &err(ErrorCode::Timeout));
        }
        assert_eq!(b.snapshot("e", t).status, EngineStatus::Degraded);
        let p = b.acquire(t, LEASE).unwrap();
        b.failure(p, t, &err(ErrorCode::Timeout));
        assert!(b.is_open(t));
        assert_eq!(b.snapshot("e", t).retry_after_ms, Some(5000));
        let probe = b.acquire(t + secs(5), LEASE).unwrap();
        b.success(probe);
        assert_eq!(b.snapshot("e", t).status, EngineStatus::Healthy);
    }

    #[test]
    fn a_block_pauses_at_once_and_backs_off() {
        let b = Breaker::new(BreakerConfig::default());
        let mut t = Instant::now();
        let p = b.acquire(t, LEASE).unwrap();
        b.failure(p, t, &err(ErrorCode::ChallengeBlocked));
        let refused = b.acquire(t, LEASE).unwrap_err();
        assert_eq!(refused.code, ErrorCode::ChallengeBlocked);
        assert_eq!(refused.retry_after_ms, Some(60_000));

        t += secs(60);
        let probe = b.acquire(t, LEASE).unwrap();
        assert!(b.acquire(t, LEASE).is_err(), "only one probe at a time");
        b.failure(probe, t, &err(ErrorCode::ChallengeBlocked));
        assert_eq!(b.snapshot("e", t).retry_after_ms, Some(120_000));

        t += secs(120);
        b.acquire(t, LEASE).unwrap();
        let second = b.acquire(t + LEASE, LEASE).expect("lost probe expires");
        b.success(second);
        assert!(!b.is_open(t));
    }

    #[test]
    fn a_permanently_blocked_engine_is_asked_about_once_an_hour() {
        let b = Breaker::new(BreakerConfig::default());
        let start = Instant::now();
        let mut asked = 0;
        for minute in 0..24 * 60 {
            let t = start + secs(60 * minute);
            if let Ok(p) = b.acquire(t, LEASE) {
                asked += 1;
                b.failure(p, t, &err(ErrorCode::ChallengeBlocked));
            }
        }
        assert!((20..=30).contains(&asked), "{asked}");
    }

    #[test]
    fn a_new_process_continues_the_pause() {
        let t = Instant::now();
        let old = Breaker::new(BreakerConfig::default());
        assert_eq!(old.trouble(t), None);
        let p = old.acquire(t, LEASE).unwrap();
        old.failure(p, t, &err(ErrorCode::ChallengeBlocked));
        let trouble = old.trouble(t).unwrap();

        let new = Breaker::new(BreakerConfig::default());
        new.restore(&trouble, t);
        let refused = new.acquire(t, LEASE).unwrap_err();
        assert_eq!(refused.code, ErrorCode::ChallengeBlocked);
        assert_eq!(refused.retry_after_ms, Some(60_000));
        let probe = new.acquire(t + secs(60), LEASE).unwrap();
        new.failure(probe, t, &err(ErrorCode::ChallengeBlocked));
        assert_eq!(new.snapshot("e", t).retry_after_ms, Some(120_000));

        // Failures that have not led to a pause yet count too.
        let one = Trouble {
            failures: 2,
            pauses: 0,
            pause_left: Duration::ZERO,
            code: ErrorCode::Timeout,
        };
        let new = Breaker::new(BreakerConfig::default());
        new.restore(&one, t);
        let p = new.acquire(t, LEASE).unwrap();
        new.failure(p, t, &err(ErrorCode::Timeout));
        assert!(new.is_open(t));
    }

    #[test]
    fn answers_from_before_a_pause_change_nothing() {
        let b = Breaker::new(BreakerConfig::default());
        let t = Instant::now();
        let [slow_ok, slow_err, limited] = [(); 3].map(|()| b.acquire(t, LEASE).unwrap());
        b.failure(limited, t, &err(ErrorCode::RateLimited));
        b.success(slow_ok);
        assert!(b.is_open(t), "the pause outlives an older success");
        assert_eq!(b.snapshot("e", t).retry_after_ms, Some(60_000));

        // Not even after the pause, while the probe is still running.
        let later = t + secs(60);
        let probe = b.acquire(later, LEASE).unwrap();
        b.success(slow_ok);
        b.failure(slow_err, later, &err(ErrorCode::RateLimited));
        assert!(b.acquire(later, LEASE).is_err(), "still only one probe");
        b.success(probe);
        assert_eq!(b.snapshot("e", later).status, EngineStatus::Healthy);
        b.failure(slow_err, later, &err(ErrorCode::RateLimited));
        assert_eq!(b.snapshot("e", later).status, EngineStatus::Healthy);
    }

    #[test]
    fn concurrent_blocks_count_once() {
        let b = Breaker::new(BreakerConfig::default());
        let t = Instant::now();
        let permits: Vec<_> = (0..10).map(|_| b.acquire(t, LEASE).unwrap()).collect();
        for p in permits {
            b.failure(p, t, &err(ErrorCode::RateLimited));
        }
        assert_eq!(b.snapshot("e", t).retry_after_ms, Some(60_000));
    }

    #[test]
    fn retry_after_is_honored_up_to_the_cap() {
        for (asked, want) in [(300_000, 300_000), (u64::MAX, 3_600_000)] {
            let b = Breaker::new(BreakerConfig::default());
            let t = Instant::now();
            let p = b.acquire(t, LEASE).unwrap();
            b.failure(
                p,
                t,
                &err(ErrorCode::RateLimited).with_retry_after_ms(asked),
            );
            assert_eq!(b.snapshot("e", t).retry_after_ms, Some(want));
        }
    }

    #[test]
    fn caller_mistakes_do_not_count() {
        let b = Breaker::new(BreakerConfig::default());
        let t = Instant::now();
        for _ in 0..9 {
            let p = b.acquire(t, LEASE).unwrap();
            b.failure(p, t, &err(ErrorCode::InvalidRequest));
        }
        assert_eq!(b.snapshot("e", t).status, EngineStatus::Healthy);
    }
}
