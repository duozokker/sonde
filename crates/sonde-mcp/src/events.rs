//! SEP-3415 events in poll mode.
//!
//! A bounded log fed by the runtime's broadcast channels. Cursors are `<epoch>.<next>`;
//! the epoch is random per process, so a cursor from before a restart is reported as
//! `truncated` instead of silently skipping events.

use crate::protocol::{NOT_FOUND, RpcError, clip};
use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};
use sonde_proto::{McpEvent, SondeRuntime, TakeoverEvent, TakeoverState};
use std::{
    collections::VecDeque,
    sync::{Arc, LazyLock, Mutex, MutexGuard},
};
use tokio::{
    sync::broadcast::{Receiver, error::RecvError},
    task::JoinSet,
};

const CAPACITY: usize = 1024;
const DEFAULT_PAGE: u64 = 50;
const MAX_PAGE: u64 = 200;
const NEXT_POLL_MS: u64 = 2_000;

enum Entry {
    Event {
        id: String,
        at: DateTime<Utc>,
        event: McpEvent,
    },
    /// The channel overflowed: events are missing here.
    Gap,
}

struct Log {
    epoch: String,
    /// Sequence number of the first retained entry.
    first: u64,
    entries: VecDeque<Entry>,
}

/// Recent events of one server. Stops listening when dropped.
pub struct EventLog {
    log: Arc<Mutex<Log>>,
    _tasks: JoinSet<()>,
}

fn lock(log: &Mutex<Log>) -> MutexGuard<'_, Log> {
    log.lock().unwrap_or_else(|e| e.into_inner())
}

fn push(log: &Mutex<Log>, entry: Entry) {
    let mut log = lock(log);
    if log.entries.len() == CAPACITY {
        log.entries.pop_front();
        log.first += 1;
    }
    log.entries.push_back(entry);
}

fn push_event(log: &Mutex<Log>, subject: &str, at: DateTime<Utc>, event: McpEvent) {
    // Each subject reaches its end once, which makes the pair a stable id.
    let id = format!("{}:{subject}", event.name());
    push(log, Entry::Event { id, at, event });
}

/// `None` when the channel is closed.
async fn next<T: Clone>(rx: &mut Receiver<T>, log: &Mutex<Log>) -> Option<T> {
    loop {
        match rx.recv().await {
            Ok(v) => return Some(v),
            Err(RecvError::Lagged(_)) => push(log, Entry::Gap),
            Err(RecvError::Closed) => return None,
        }
    }
}

impl EventLog {
    /// Subscribes before returning, so nothing after this call is missed.
    /// Must run inside a Tokio runtime.
    pub fn start(runtime: &dyn SondeRuntime) -> Self {
        let log = Arc::new(Mutex::new(Log {
            epoch: uuid::Uuid::new_v4().simple().to_string(),
            first: 0,
            entries: VecDeque::new(),
        }));
        let mut tasks = JoinSet::new();

        let (takeover, out) = (runtime.takeover(), log.clone());
        let mut rx = takeover.subscribe();
        tasks.spawn(async move {
            while let Some(event) = next(&mut rx, &out).await {
                let (takeover_id, session_id, fallback) = match event {
                    TakeoverEvent::Finished {
                        takeover_id,
                        session_id,
                        ..
                    } => (takeover_id, session_id, TakeoverState::Finished),
                    TakeoverEvent::Expired {
                        takeover_id,
                        session_id,
                    } => (takeover_id, session_id, TakeoverState::Expired),
                    TakeoverEvent::Started { .. } | TakeoverEvent::HumanInput { .. } => continue,
                };
                // `Finished` is also sent for a cancelled takeover; the record knows which.
                let state = match takeover.info(&takeover_id).await {
                    Ok(info) if info.state.is_terminal() => info.state,
                    _ => fallback,
                };
                let subject = takeover_id.clone();
                push_event(
                    &out,
                    &subject,
                    Utc::now(),
                    McpEvent::HandoffFinished {
                        takeover_id,
                        session_id,
                        state,
                    },
                );
            }
        });

        let (mut rx, out) = (runtime.crawler().subscribe(), log.clone());
        tasks.spawn(async move {
            while let Some(job) = next(&mut rx, &out).await {
                let at = job.finished_at.unwrap_or_else(Utc::now);
                let event = McpEvent::CrawlCompleted {
                    job_id: job.id.clone(),
                    status: job.status,
                    completed: job.completed,
                    failed: job.failed,
                };
                push_event(&out, &job.id, at, event);
            }
        });

        let (mut rx, out) = (runtime.browser().subscribe(), log.clone());
        tasks.spawn(async move {
            while let Some(s) = next(&mut rx, &out).await {
                if s.state.is_terminal() {
                    let event = McpEvent::SessionClosed {
                        session_id: s.id.clone(),
                        state: s.state,
                    };
                    push_event(&out, &s.id, Utc::now(), event);
                }
            }
        });
        Self { log, _tasks: tasks }
    }

    /// `events/poll`.
    pub(crate) fn poll(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let types = event_types()
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let Some(kind) = types.iter().find(|t| t["name"] == name) else {
            return Err(RpcError::new(
                NOT_FOUND,
                format!("Unknown event `{}`.", clip(name)),
                "Use a name from events/list.",
            )
            .with_data("kind", json!("event")));
        };
        let none = Map::new();
        let filter = match params.get("arguments") {
            None | Some(Value::Null) => &none,
            Some(Value::Object(a)) => a,
            Some(_) => {
                return Err(RpcError::invalid_params(
                    "arguments is not an object.",
                    "Pass filters by name.",
                ));
            }
        };
        crate::args::check(&kind["inputSchema"], filter).map_err(|e| {
            RpcError::invalid_params(
                format!("{}.", e.message),
                e.fix.as_deref().unwrap_or_default(),
            )
        })?;
        let number = |key: &str| match params.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(v) => v.as_u64().map(Some).ok_or_else(|| {
                RpcError::invalid_params(
                    format!("{key} is not a non-negative integer."),
                    "Pass a non-negative integer or leave it out.",
                )
            }),
        };
        let max = number("maxEvents")?
            .unwrap_or(DEFAULT_PAGE)
            .clamp(1, MAX_PAGE) as usize;
        let oldest = number("maxAgeMs")?
            .and_then(|ms| i64::try_from(ms).ok())
            .and_then(chrono::TimeDelta::try_milliseconds)
            .and_then(|age| Utc::now().checked_sub_signed(age));
        let cursor = match params.get("cursor") {
            None | Some(Value::Null) => None,
            Some(Value::String(c)) => Some(c.as_str()),
            Some(_) => {
                return Err(RpcError::invalid_params(
                    "cursor is not a string.",
                    "Pass the cursor of the previous poll, or null to start from now.",
                ));
            }
        };
        Ok(lock(&self.log).read(name, filter, cursor, max, oldest))
    }
}

impl Log {
    fn read(
        &self,
        name: &str,
        filter: &Map<String, Value>,
        cursor: Option<&str>,
        max: usize,
        oldest: Option<DateTime<Utc>>,
    ) -> Value {
        let end = self.first + self.entries.len() as u64;
        let mut truncated = false;
        let mut seq = match cursor {
            None => end,
            Some(c) => match c.split_once('.').and_then(|(epoch, n)| {
                let n: u64 = n.parse().ok()?;
                (epoch == self.epoch && (self.first..=end).contains(&n)).then_some(n)
            }) {
                Some(n) => n,
                None => {
                    truncated = true;
                    self.first
                }
            },
        };
        let mut events = Vec::new();
        let skip = usize::try_from(seq - self.first).unwrap_or(usize::MAX);
        for entry in self.entries.iter().skip(skip) {
            match entry {
                Entry::Gap => truncated = true,
                Entry::Event { id, at, event } if event.name() == name => {
                    let data = json!(event)["data"].take();
                    if filter.iter().all(|(k, v)| data.get(k) == Some(v)) {
                        if oldest.is_some_and(|o| *at < o) {
                            truncated = true;
                        } else if events.len() == max {
                            break;
                        } else {
                            events.push(json!({
                                "eventId": id, "name": name, "timestamp": at, "data": data,
                            }));
                        }
                    }
                }
                Entry::Event { .. } => {}
            }
            seq += 1;
        }
        json!({
            "events": events,
            "cursor": format!("{}.{seq}", self.epoch),
            "truncated": truncated,
            "hasMore": seq < end,
            "nextPollMs": NEXT_POLL_MS,
        })
    }
}

/// The `events` array of `events/list`. Static, like every listing.
pub(crate) fn event_types() -> &'static Value {
    static TYPES: LazyLock<Value> = LazyLock::new(|| {
        let id = |what: &str| json!({ "type": "string", "description": what });
        let count = json!({ "type": "integer", "minimum": 0 });
        let kind = |name: &str, description: &str, filters: Value, payload: Value| {
            json!({
                "name": name,
                "description": description,
                "delivery": ["poll"],
                "inputSchema": { "type": "object", "properties": filters, "additionalProperties": false },
                "payloadSchema": { "type": "object", "properties": payload },
            })
        };
        let states = |s: &[&str]| json!({ "type": "string", "enum": s });
        let [handoff, crawl, session] = McpEvent::NAMES;
        json!([
            kind(
                handoff,
                "A human finished, cancelled or let expire a browser handoff. The agent may use the session again.",
                json!({ "takeover_id": id("Only this handoff."), "session_id": id("Only this session.") }),
                json!({
                    "takeover_id": { "type": "string" },
                    "session_id": { "type": "string" },
                    "state": states(&["finished", "expired", "cancelled"]),
                }),
            ),
            kind(
                crawl,
                "A crawl job ended.",
                json!({ "job_id": id("Only this job.") }),
                json!({
                    "job_id": { "type": "string" },
                    "status": states(&["completed", "failed", "cancelled"]),
                    "completed": count,
                    "failed": count,
                }),
            ),
            kind(
                session,
                "A browser session closed or crashed.",
                json!({ "session_id": id("Only this session.") }),
                json!({ "session_id": { "type": "string" }, "state": states(&["closed", "crashed"]) }),
            ),
        ])
    });
    &TYPES
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use sonde_proto::SessionState;

    fn log(first: u64) -> Log {
        Log {
            epoch: "e".into(),
            first,
            entries: VecDeque::new(),
        }
    }
    fn closed(n: usize) -> Entry {
        Entry::Event {
            id: n.to_string(),
            at: Utc::now(),
            event: McpEvent::SessionClosed {
                session_id: n.to_string(),
                state: SessionState::Closed,
            },
        }
    }

    #[test]
    fn overflow_restart_and_gap_are_reported_as_truncated() {
        let mut l = log(7);
        l.entries.extend([closed(0), Entry::Gap, closed(1)]);
        let read = |c: &str| l.read("session.closed", &Map::new(), Some(c), 10, None);
        assert_eq!(read("e.3")["truncated"], true, "fell out of the log");
        assert_eq!(read("other.7")["truncated"], true, "previous process");
        assert_eq!(read("junk")["truncated"], true);
        assert_eq!(read("e.7")["truncated"], true, "gap inside the range");
        assert_eq!(read("e.9")["truncated"], false);
        assert_eq!(read("e.9")["events"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn log_is_bounded() {
        let l = Mutex::new(log(0));
        for n in 0..CAPACITY + 10 {
            push(&l, closed(n));
        }
        let l = l.into_inner().unwrap();
        assert_eq!((l.entries.len(), l.first), (CAPACITY, 10));
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]
        /// Paging with any page size delivers every matching event once, in order.
        #[test]
        fn paging_loses_and_repeats_nothing(kinds in prop::collection::vec(any::<bool>(), 0..60), max in 1usize..9) {
            let mut l = log(3);
            for (n, matching) in kinds.iter().enumerate() {
                l.entries.push_back(if *matching { closed(n) } else {
                    Entry::Event { id: n.to_string(), at: Utc::now(), event: McpEvent::HandoffFinished {
                        takeover_id: n.to_string(), session_id: "s".into(), state: TakeoverState::Finished } }
                });
            }
            let (mut cursor, mut seen) = ("e.3".to_owned(), Vec::new());
            loop {
                let page = l.read("session.closed", &Map::new(), Some(&cursor), max, None);
                prop_assert_eq!(&page["truncated"], &json!(false));
                seen.extend(page["events"].as_array().unwrap().iter().map(|e| e["eventId"].as_str().unwrap().to_owned()));
                cursor = page["cursor"].as_str().unwrap().to_owned();
                if page["hasMore"] == false { break; }
            }
            let want: Vec<_> = kinds.iter().enumerate().filter(|(_, m)| **m).map(|(n, _)| n.to_string()).collect();
            prop_assert_eq!(seen, want);
        }
    }
}
