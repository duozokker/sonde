//! When an action has had its effect: pages it loads and requests it starts are done.
//! After `waitForCompletion` in Playwright (Apache-2.0).

use crate::cdp::CdpEvent;
use std::{collections::HashSet, time::Duration};
use tokio::time::Instant;

pub(crate) const EVENTS: &[&str] = &[
    "Page.frameStartedLoading",
    "Page.frameStoppedLoading",
    "Page.frameNavigated",
    "Page.fileChooserOpened",
    "Network.requestWillBeSent",
    "Network.responseReceived",
    "Network.loadingFinished",
    "Network.loadingFailed",
];

/// Requests that start this soon count as started by the action. Longer than the usual
/// 300 ms for which a search field waits before it asks.
const STARTS_WITHIN: Duration = Duration::from_millis(400);
/// Longest wait for requests: some, such as long polls, take as long as they like.
const REQUESTS_MAX: Duration = Duration::from_secs(5);
/// A loaded page has shown its content; what still runs is mostly tracking.
const REQUESTS_AFTER_LOAD: Duration = Duration::from_secs(2);
const LOAD_MAX: Duration = Duration::from_secs(15);
/// For a script to use a response, and perhaps to send the next request.
const REACTION: Duration = Duration::from_millis(50);

pub(crate) struct Activity {
    frame: String,
    loading: bool,
    load_limit: Instant,
    request_limit: Instant,
    /// Nothing is expected after this if all is quiet.
    idle: Instant,
    /// Until then every new request counts.
    window: Instant,
    open: HashSet<String>,
    seen: HashSet<String>,
}

impl Activity {
    pub fn new(frame: String, loading: bool, now: Instant) -> Self {
        Self {
            frame,
            loading,
            load_limit: now + LOAD_MAX,
            request_limit: now + REQUESTS_MAX,
            idle: now + STARTS_WITHIN,
            window: now + STARTS_WITHIN,
            open: HashSet::new(),
            seen: HashSet::new(),
        }
    }

    /// When to stop waiting unless something happens before.
    pub fn until(&self) -> Instant {
        let until = if self.loading {
            self.load_limit
        } else if self.open.is_empty() {
            self.idle
        } else {
            self.request_limit
        };
        until.min(self.load_limit)
    }

    pub fn on(&mut self, ev: &CdpEvent, now: Instant) {
        let p = &ev.params;
        match ev.method.as_str() {
            "Page.frameStartedLoading" if p["frameId"] == self.frame.as_str() => {
                self.loading = true;
            }
            "Page.frameStoppedLoading" if p["frameId"] == self.frame.as_str() => {
                self.loading = false;
                self.idle = self.idle.max(now + REACTION);
                self.request_limit = now + REQUESTS_AFTER_LOAD;
            }
            // Requests of the page before may never report their end.
            "Page.frameNavigated" if p["frame"]["id"] == self.frame.as_str() => {
                self.open.clear();
                self.seen.clear();
            }
            "Network.requestWillBeSent" => self.start(ev, now),
            "Network.responseReceived" if p["response"]["mimeType"] == "text/event-stream" => {
                self.end(ev, now);
            }
            "Network.loadingFinished" | "Network.loadingFailed" => self.end(ev, now),
            _ => {}
        }
    }

    fn start(&mut self, ev: &CdpEvent, now: Instant) {
        let p = &ev.params;
        let matters = matches!(
            p["type"].as_str(),
            Some("Document" | "Stylesheet" | "Script" | "XHR" | "Fetch")
        );
        let (Some(id), Some(url)) = (p["requestId"].as_str(), p["request"]["url"].as_str()) else {
            return;
        };
        if !matters {
            return;
        }
        // Later ones count if they follow from another, but not a poll of the same address.
        let new = self
            .seen
            .insert(url.split(['?', '#']).next().unwrap_or(url).to_owned());
        let follows = !self.open.is_empty() || now < self.idle;
        if now < self.window || self.loading || (new && follows) {
            self.open.insert(id.to_owned());
        }
    }

    fn end(&mut self, ev: &CdpEvent, now: Instant) {
        let known = ev.params["requestId"]
            .as_str()
            .is_some_and(|id| self.open.remove(id));
        if known {
            self.idle = self.idle.max(now + REACTION);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use serde_json::{Value, json};
    use std::sync::Arc;

    fn event(method: &str, params: Value) -> CdpEvent {
        CdpEvent {
            session: None,
            method: method.into(),
            params: Arc::new(params),
        }
    }
    fn sent(id: &str, url: &str) -> CdpEvent {
        let params = json!({"requestId": id, "type": "Fetch", "request": {"url": url}});
        event("Network.requestWillBeSent", params)
    }
    fn done(id: &str) -> CdpEvent {
        event("Network.loadingFinished", json!({ "requestId": id }))
    }
    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn waits_for_requests_of_the_action_and_those_that_follow() {
        let t = Instant::now();
        let mut a = Activity::new("main".into(), false, t);
        assert_eq!(a.until(), t + STARTS_WITHIN);
        a.on(&sent("1", "http://x/save"), t + 10 * MS);
        assert_eq!(a.until(), t + REQUESTS_MAX);
        a.on(&done("1"), t + 700 * MS);
        assert_eq!(a.until(), t + 750 * MS);
        a.on(&sent("2", "http://x/list"), t + 710 * MS);
        assert_eq!(a.until(), t + REQUESTS_MAX);
        a.on(&done("2"), t + 900 * MS);
        assert_eq!(a.until(), t + 950 * MS);
    }

    #[test]
    fn streams_and_polls_do_not_hold_it_up() {
        let t = Instant::now();
        let mut a = Activity::new("main".into(), false, t);
        a.on(&sent("s", "http://x/events"), t);
        let stream = json!({"requestId": "s", "response": {"mimeType": "text/event-stream"}});
        a.on(&event("Network.responseReceived", stream), t + 20 * MS);
        assert_eq!(a.until(), t + STARTS_WITHIN);
        a.on(&sent("1", "http://x/poll?n=1"), t + 350 * MS);
        a.on(&done("1"), t + 390 * MS);
        a.on(&sent("2", "http://x/poll?n=2"), t + 430 * MS);
        assert_eq!(a.until(), t + 440 * MS);
    }

    proptest! {
        /// Whatever a page does, an action ends in time.
        #[test]
        fn never_waits_past_the_limit(steps in prop::collection::vec((0u8..6, 0u8..4, 0u32..3000), 0..60)) {
            let t = Instant::now();
            let mut a = Activity::new("main".into(), false, t);
            let mut now = t;
            for (kind, n, wait) in steps {
                now += wait * MS;
                let id = n.to_string();
                a.on(&match kind {
                    0 => event("Page.frameStartedLoading", json!({"frameId": "main"})),
                    1 => event("Page.frameStoppedLoading", json!({"frameId": "main"})),
                    2 => event("Page.frameNavigated", json!({"frame": {"id": "main"}})),
                    3 => done(&id),
                    _ => sent(&id, &format!("http://x/{n}")),
                }, now);
                prop_assert!(a.until() <= t + LOAD_MAX);
            }
        }
    }
}
