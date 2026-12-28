//! Random operation sequences, checked after every step against a small model.

mod common;

use common::*;
use proptest::prelude::*;
use sonde_proto::*;
use std::time::Duration;
use tokio::time::sleep;

const SESSIONS: usize = 2;
const TICKET_TTL_MS: u64 = 10_000;
const CONTROL_TTL_MS: u64 = 15_000;

#[derive(Debug, Clone)]
enum Op {
    Request(usize),
    /// Takeovers are picked by index, wrapping around, so old ones stay in play.
    Redeem {
        pick: usize,
        genuine: bool,
    },
    Input {
        pick: usize,
        genuine: bool,
    },
    Finish {
        pick: usize,
        genuine: bool,
    },
    Cancel(usize),
    Advance {
        secs: u64,
    },
    CloseSession(usize),
}

fn op() -> impl Strategy<Value = Op> {
    let genuine = || prop::bool::weighted(0.85);
    prop_oneof![
        6 => (0..SESSIONS).prop_map(Op::Request),
        6 => (0..4usize, genuine()).prop_map(|(pick, genuine)| Op::Redeem { pick, genuine }),
        3 => (0..4usize, genuine()).prop_map(|(pick, genuine)| Op::Input { pick, genuine }),
        3 => (0..4usize, genuine()).prop_map(|(pick, genuine)| Op::Finish { pick, genuine }),
        2 => (0..4usize).prop_map(Op::Cancel),
        4 => (1..9u64).prop_map(|secs| Op::Advance { secs }),
        1 => (0..SESSIONS).prop_map(Op::CloseSession),
    ]
}

struct Model {
    session: usize,
    state: TakeoverState,
    deadline_ms: u64,
    ticket: TakeoverTicket,
    /// Kept after the end: a stale token must stay useless.
    control: Option<Sensitive>,
}

#[derive(Default)]
struct World {
    now_ms: u64,
    closed: [bool; SESSIONS],
    /// Newest first, so small picks hit recent takeovers.
    takeovers: Vec<Model>,
    begins: usize,
    ends: usize,
    inputs: [usize; SESSIONS],
    /// Expected `Finished` and `Expired` events.
    endings: (usize, usize),
}

impl World {
    fn is_open(&self, session: usize) -> bool {
        let mut on_session = self.takeovers.iter().filter(|t| t.session == session);
        on_session.any(|t| !t.state.is_terminal())
    }
    fn end(&mut self, index: usize, state: TakeoverState) {
        let t = &mut self.takeovers[index];
        if t.state.is_terminal() {
            return;
        }
        if t.state == TakeoverState::Active && !self.closed[t.session] {
            self.ends += 1;
        }
        t.state = state;
        if state == TakeoverState::Expired {
            self.endings.1 += 1;
        } else {
            self.endings.0 += 1;
        }
    }
    async fn advance(&mut self, ms: u64) {
        sleep(Duration::from_millis(ms)).await;
        self.now_ms += ms;
        for i in 0..self.takeovers.len() {
            if self.takeovers[i].deadline_ms <= self.now_ms {
                self.end(i, TakeoverState::Expired);
            }
        }
    }
}

async fn run(ops: Vec<Op>) {
    let rig = Rig::new();
    let mut events = rig.takeover.subscribe();
    let sessions = [rig.session().await, rig.session().await];
    let mut w = World::default();
    let mut seen = (0, 0);

    for op in ops {
        let count = w.takeovers.len();
        match op {
            Op::Request(s) => {
                let mut req = TakeoverRequest::new(&sessions[s], "2FA");
                req.ticket_ttl_secs = TICKET_TTL_MS / 1000;
                req.control_ttl_secs = CONTROL_TTL_MS / 1000;
                let result = rig.takeover.request(req).await;
                if w.closed[s] || w.is_open(s) {
                    assert_eq!(code(result), ErrorCode::Conflict);
                } else {
                    let model = Model {
                        session: s,
                        state: TakeoverState::Pending,
                        deadline_ms: w.now_ms + TICKET_TTL_MS,
                        ticket: result.unwrap(),
                        control: None,
                    };
                    w.takeovers.insert(0, model);
                }
            }
            Op::Advance { secs } => w.advance(secs * 1000).await,
            Op::CloseSession(s) => {
                rig.pool.close(&sessions[s]).await.unwrap();
                w.closed[s] = true;
                for i in 0..count {
                    if w.takeovers[i].session == s {
                        w.end(i, TakeoverState::Cancelled);
                    }
                }
            }
            _ if count == 0 => continue,
            Op::Redeem { pick, genuine } => {
                let t = &mut w.takeovers[pick % count];
                let token = if genuine {
                    t.ticket.token.expose()
                } else {
                    "forged"
                };
                let result = rig.takeover.redeem(&t.ticket.takeover_id, token).await;
                if genuine && t.state == TakeoverState::Pending {
                    t.control = Some(result.unwrap().control_token);
                    t.state = TakeoverState::Active;
                    t.deadline_ms = w.now_ms + CONTROL_TTL_MS;
                    w.begins += 1;
                } else {
                    assert_eq!(code(result), ErrorCode::TicketInvalid);
                }
            }
            Op::Input { pick, genuine } => {
                let t = &w.takeovers[pick % count];
                let token = t.control.as_ref().filter(|_| genuine);
                let token = token.unwrap_or(&t.ticket.token).expose();
                let result = rig
                    .takeover
                    .input(&t.ticket.takeover_id, token, text("k"))
                    .await;
                if genuine && t.state == TakeoverState::Active {
                    result.unwrap();
                    w.inputs[t.session] += 1;
                } else {
                    assert_eq!(code(result), ErrorCode::TicketInvalid);
                }
            }
            Op::Finish { pick, genuine } => {
                let i = pick % count;
                let t = &w.takeovers[i];
                let token = t.control.as_ref().filter(|_| genuine);
                let token = token.unwrap_or(&t.ticket.token).expose();
                let result = rig
                    .takeover
                    .finish(&t.ticket.takeover_id, token, None)
                    .await;
                if genuine && t.state == TakeoverState::Active {
                    result.unwrap();
                    w.end(i, TakeoverState::Finished);
                } else {
                    assert_eq!(code(result), ErrorCode::TicketInvalid);
                }
            }
            Op::Cancel(pick) => {
                let i = pick % count;
                let id = w.takeovers[i].ticket.takeover_id.clone();
                w.end(i, TakeoverState::Cancelled);
                let info = rig.takeover.cancel(&id).await.unwrap();
                assert_eq!(info.state, w.takeovers[i].state);
            }
        }
        // One extra millisecond per step also keeps deadlines off the exact tick.
        w.advance(1).await;

        for t in &w.takeovers {
            assert_eq!(rig.state(&t.ticket.takeover_id).await, t.state);
        }
        for (s, id) in sessions.iter().enumerate() {
            let held = w
                .takeovers
                .iter()
                .any(|t| t.session == s && t.state == TakeoverState::Active);
            let expected = match (w.closed[s], held) {
                (true, _) => SessionState::Closed,
                (_, true) => SessionState::InTakeover,
                _ => SessionState::Ready,
            };
            assert_eq!(rig.session_state(id).await, expected);
            let agent_has_access = rig.pool.acquire_cdp(id).await.is_ok();
            assert_eq!(agent_has_access, expected == SessionState::Ready);
            assert_eq!(rig.mock.received_input(id).len(), w.inputs[s]);
        }
        assert_eq!(rig.pool.count("begin"), w.begins);
        assert_eq!(rig.pool.count("end"), w.ends);
        while let Ok(event) = events.try_recv() {
            match event {
                TakeoverEvent::Finished { .. } => seen.0 += 1,
                TakeoverEvent::Expired { .. } => seen.1 += 1,
                _ => {}
            }
        }
        assert_eq!(seen, w.endings, "exactly one final event per takeover");
    }

    // Whatever happened, nothing stays locked once every deadline has passed.
    w.advance(CONTROL_TTL_MS + 1).await;
    for id in &sessions {
        assert_ne!(rig.session_state(id).await, SessionState::InTakeover);
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, failure_persistence: None, ..Default::default() })]
    #[test]
    fn random_sequences_match_the_model(ops in prop::collection::vec(op(), 1..60)) {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap()
            .block_on(run(ops));
    }
}
