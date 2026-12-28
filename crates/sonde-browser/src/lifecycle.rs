//! Session state, agent leases and frame channels as one unit.
//!
//! The owner keeps a [`Lifecycle`] behind a single mutex. That is what makes "no lease
//! and no live-view frame while a human has control" hold without further ordering.

use sonde_proto::{ErrorCode, FrameViewer, ScreenFrame, SessionState, SondeError, SondeResult};
use tokio::sync::{broadcast, watch};

const FRAME_BUFFER: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Transition {
    Launched,
    BeginTakeover,
    EndTakeover,
    BeginClose,
    /// Resources are released; `crashed` decides the final state.
    Finish {
        crashed: bool,
    },
}

/// What an agent needs to reach the browser, valid until `revoked` turns true.
#[derive(Clone)]
pub(crate) struct Lease {
    pub token: String,
    pub revoked: watch::Receiver<bool>,
}

pub(crate) struct Lifecycle {
    state: SessionState,
    /// Bumped on every change, so a frame stream belongs to exactly one state.
    epoch: u64,
    revoked: watch::Sender<bool>,
    token: String,
    /// Dropped when the session ends, which closes the receivers.
    live: Option<broadcast::Sender<ScreenFrame>>,
    /// Exists only during a takeover.
    takeover: Option<broadcast::Sender<ScreenFrame>>,
}

fn random_token() -> String {
    use rand::Rng;
    let bytes: [u8; 32] = rand::rng().random();
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

impl Lifecycle {
    pub fn new() -> Self {
        Self {
            state: SessionState::Starting,
            epoch: 0,
            revoked: watch::Sender::new(true),
            token: random_token(),
            live: Some(broadcast::channel(FRAME_BUFFER).0),
            takeover: None,
        }
    }

    pub fn state(&self) -> SessionState {
        self.state
    }
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// `Ok(true)` when the state changed, `Ok(false)` for an allowed no-op.
    pub fn apply(&mut self, t: Transition) -> SondeResult<bool> {
        use SessionState as S;
        let next = match (self.state, t) {
            (S::Starting, Transition::Launched) => S::Ready,
            (S::Ready, Transition::BeginTakeover) => S::InTakeover,
            (S::InTakeover, Transition::EndTakeover) => S::Ready,
            (_, Transition::EndTakeover) => return Ok(false),
            (S::Closing | S::Closed | S::Crashed, Transition::BeginClose) => return Ok(false),
            (_, Transition::BeginClose) => S::Closing,
            (S::Closing, Transition::Finish { crashed: false }) => S::Closed,
            (S::Closing, Transition::Finish { crashed: true }) => S::Crashed,
            (S::InTakeover, Transition::BeginTakeover) => {
                return Err(SondeError::new(
                    ErrorCode::Conflict,
                    "a takeover is already active",
                ));
            }
            (from, _) => return Err(not_usable(from)),
        };
        // Leaving any state ends its leases first.
        self.revoked.send_replace(true);
        self.takeover = None;
        match next {
            S::Ready => {
                self.revoked = watch::Sender::new(false);
                self.token = random_token();
            }
            S::InTakeover => self.takeover = Some(broadcast::channel(FRAME_BUFFER).0),
            _ => self.live = None,
        }
        self.state = next;
        self.epoch += 1;
        Ok(true)
    }

    /// The one gate for agent access.
    pub fn lease(&self, session_id: &str) -> SondeResult<Lease> {
        match self.state {
            SessionState::Ready => Ok(Lease {
                token: self.token.clone(),
                revoked: self.revoked.subscribe(),
            }),
            SessionState::InTakeover => Err(SondeError::takeover_active(session_id)),
            other => Err(not_usable(other)),
        }
    }

    pub fn subscribe(&self, viewer: FrameViewer) -> SondeResult<broadcast::Receiver<ScreenFrame>> {
        match (viewer, &self.live, &self.takeover) {
            (FrameViewer::LiveView, Some(tx), _) | (FrameViewer::Takeover, _, Some(tx)) => {
                Ok(tx.subscribe())
            }
            (FrameViewer::Takeover, Some(_), None) => Err(SondeError::new(
                ErrorCode::Conflict,
                "no takeover is active",
            )),
            _ => Err(not_usable(self.state)),
        }
    }

    fn audience(&self) -> Option<&broadcast::Sender<ScreenFrame>> {
        match self.state {
            SessionState::Ready => self.live.as_ref(),
            SessionState::InTakeover => self.takeover.as_ref(),
            _ => None,
        }
    }
    pub fn has_viewers(&self) -> bool {
        self.audience().is_some_and(|tx| tx.receiver_count() > 0)
    }

    /// Deliver a frame captured during `epoch`. `false` tells the stream to stop.
    pub fn publish(&self, epoch: u64, frame: ScreenFrame) -> bool {
        epoch == self.epoch && self.audience().is_some_and(|tx| tx.send(frame).is_ok())
    }
}

fn not_usable(state: SessionState) -> SondeError {
    let message = match state {
        SessionState::Starting => "session is still starting",
        SessionState::Crashed => "the session's browser crashed",
        SessionState::Closing | SessionState::Closed => "session is closed",
        SessionState::Ready | SessionState::InTakeover => "session is already running",
    };
    SondeError::new(ErrorCode::Conflict, message).with_fix("Create a new session.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use sonde_proto::Bytes;
    use tokio::sync::broadcast::error::TryRecvError;

    fn frame(seq: u64) -> ScreenFrame {
        ScreenFrame {
            jpeg: Bytes::from_static(b"jpeg"),
            width: 1,
            height: 1,
            seq,
        }
    }

    fn transition() -> impl Strategy<Value = Transition> {
        prop_oneof![
            4 => Just(Transition::Launched),
            6 => Just(Transition::BeginTakeover),
            6 => Just(Transition::EndTakeover),
            1 => Just(Transition::BeginClose),
            1 => any::<bool>().prop_map(|crashed| Transition::Finish { crashed }),
        ]
    }

    proptest! {
        #[test]
        fn isolation_holds_for_every_transition_sequence(
            steps in prop::collection::vec(transition(), 1..60)
        ) {
            let mut life = Lifecycle::new();
            let mut live = life.subscribe(FrameViewer::LiveView).unwrap();
            let mut leases: Vec<Lease> = Vec::new();
            let mut seq = 0;
            for step in steps {
                let before = (life.state(), life.epoch());
                let result = life.apply(step);
                let changed = matches!(result, Ok(true));
                prop_assert_eq!(changed, before.1 != life.epoch());
                if !changed {
                    prop_assert_eq!(before.0, life.state());
                }
                // Terminal states are final.
                if before.0.is_terminal() {
                    prop_assert_eq!(before.0, life.state());
                }
                // A change ends every earlier lease; a new one exists only when Ready.
                if changed {
                    for l in &leases {
                        prop_assert!(l.revoked.has_changed().is_err() || *l.revoked.borrow());
                        prop_assert!(*l.revoked.borrow());
                    }
                }
                match life.lease("s") {
                    Ok(l) => {
                        prop_assert_eq!(life.state(), SessionState::Ready);
                        prop_assert!(!*l.revoked.borrow());
                        prop_assert!(leases.iter().all(|o| *o.revoked.borrow() || o.token == l.token));
                        leases.push(l);
                    }
                    Err(e) => {
                        prop_assert_ne!(life.state(), SessionState::Ready);
                        prop_assert_eq!(
                            e.code == ErrorCode::TakeoverActive,
                            life.state() == SessionState::InTakeover
                        );
                    }
                }
                // Frames: the live view sees them only when Ready, stale epochs never pass.
                let mut control = life.subscribe(FrameViewer::Takeover);
                prop_assert_eq!(control.is_ok(), life.state() == SessionState::InTakeover);
                seq += 1;
                prop_assert!(!life.publish(life.epoch().wrapping_sub(1), frame(0)));
                life.publish(life.epoch(), frame(seq));
                let got = live.try_recv();
                if life.state() == SessionState::Ready {
                    prop_assert_eq!(got.unwrap().seq, seq);
                } else {
                    prop_assert!(matches!(got, Err(TryRecvError::Empty | TryRecvError::Closed)));
                }
                if let Ok(rx) = &mut control {
                    prop_assert_eq!(rx.try_recv().unwrap().seq, seq);
                }
            }
        }
    }

    #[test]
    fn a_takeover_receiver_dies_with_its_takeover() {
        let mut life = Lifecycle::new();
        life.apply(Transition::Launched).unwrap();
        life.apply(Transition::BeginTakeover).unwrap();
        let mut first = life.subscribe(FrameViewer::Takeover).unwrap();
        life.apply(Transition::EndTakeover).unwrap();
        life.apply(Transition::BeginTakeover).unwrap();
        life.publish(life.epoch(), frame(1));
        assert_eq!(first.try_recv(), Err(TryRecvError::Closed));
    }

    #[test]
    fn second_takeover_conflicts_and_ending_twice_is_fine() {
        let mut life = Lifecycle::new();
        assert_eq!(
            life.apply(Transition::BeginTakeover).unwrap_err().code,
            ErrorCode::Conflict
        );
        life.apply(Transition::Launched).unwrap();
        life.apply(Transition::BeginTakeover).unwrap();
        assert_eq!(
            life.apply(Transition::BeginTakeover).unwrap_err().code,
            ErrorCode::Conflict
        );
        assert!(life.apply(Transition::EndTakeover).unwrap());
        assert!(!life.apply(Transition::EndTakeover).unwrap());
    }
}
