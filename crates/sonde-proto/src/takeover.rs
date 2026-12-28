//! Handing a browser session to a human and back.
//!
//! `request` → human opens `TakeoverTicket::url` → `redeem` (agent access closes)
//! → `input`/`frames` → `finish` (agent access reopens).

use crate::{ScreenFrame, Sensitive, SondeResult};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TakeoverRequest {
    pub session_id: String,
    /// Shown to the human, e.g. "Please complete the 2FA prompt".
    pub reason: String,
    /// Time to open the link.
    #[serde(default = "default_ticket_ttl")]
    pub ticket_ttl_secs: u64,
    /// Time in control before it ends automatically.
    #[serde(default = "default_control_ttl")]
    pub control_ttl_secs: u64,
}

fn default_ticket_ttl() -> u64 {
    600
}
fn default_control_ttl() -> u64 {
    900
}

impl TakeoverRequest {
    pub fn new(session_id: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            reason: reason.into(),
            ticket_ttl_secs: default_ticket_ttl(),
            control_ttl_secs: default_control_ttl(),
        }
    }
}

/// Single-use invitation with at least 256 bits of randomness. Store only its hash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TakeoverTicket {
    pub takeover_id: String,
    pub session_id: String,
    pub token: Sensitive,
    /// From `SondeConfig::takeover_url`; contains the token.
    pub url: Sensitive,
    pub expires_at: DateTime<Utc>,
}

/// Proof of control, given once to the browser tab that redeemed the ticket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TakeoverGrant {
    pub takeover_id: String,
    pub session_id: String,
    pub reason: String,
    pub control_token: Sensitive,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TakeoverState {
    /// Ticket issued; the agent may keep working.
    Pending,
    Active,
    Finished,
    /// Ticket or control time ran out.
    Expired,
    Cancelled,
}

impl TakeoverState {
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Finished | Self::Expired | Self::Cancelled)
    }
}

/// Safe for agents: holds no token and nothing the human typed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TakeoverInfo {
    pub id: String,
    pub session_id: String,
    pub state: TakeoverState,
    pub reason: String,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    /// The human's message to the agent.
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TakeoverEvent {
    Started {
        takeover_id: String,
        session_id: String,
    },
    /// Activity signal only. The input itself is never published.
    HumanInput {
        takeover_id: String,
        session_id: String,
    },
    /// Also sent when a takeover is cancelled.
    Finished {
        takeover_id: String,
        session_id: String,
        note: Option<String>,
    },
    Expired {
        takeover_id: String,
        session_id: String,
    },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    #[default]
    None,
    Left,
    Middle,
    Right,
}

/// Input from the takeover page, in viewport CSS pixels. `Debug` hides keys and text.
/// `modifiers` is the CDP bit field: Alt 1, Ctrl 2, Meta 4, Shift 8.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InputEvent {
    MouseMove {
        x: f64,
        y: f64,
        #[serde(default)]
        buttons_down: MouseButton,
    },
    MouseDown {
        x: f64,
        y: f64,
        button: MouseButton,
        #[serde(default)]
        click_count: u8,
    },
    MouseUp {
        x: f64,
        y: f64,
        button: MouseButton,
        #[serde(default)]
        click_count: u8,
    },
    Scroll {
        x: f64,
        y: f64,
        delta_x: f64,
        delta_y: f64,
    },
    /// `key` and `code` as in the DOM `KeyboardEvent`.
    KeyDown {
        key: Sensitive,
        code: Sensitive,
        #[serde(default)]
        modifiers: u8,
    },
    KeyUp {
        key: Sensitive,
        code: Sensitive,
        #[serde(default)]
        modifiers: u8,
    },
    /// Paste, IME and mobile keyboards.
    Text { text: Sensitive },
}

/// Watches `BrowserPool::subscribe`: when a session ends, its open takeover becomes
/// `Cancelled`. Bad, used or expired tokens yield `TicketInvalid`; compare them in constant time.
#[async_trait]
pub trait TakeoverController: Send + Sync {
    /// `Conflict` while another takeover of the session is pending or active.
    async fn request(&self, req: TakeoverRequest) -> SondeResult<TakeoverTicket>;
    async fn info(&self, takeover_id: &str) -> SondeResult<TakeoverInfo>;
    /// Operator abort. Idempotent: on a takeover that is already over it must not touch
    /// the session, which may be in someone else's hands by now.
    async fn cancel(&self, takeover_id: &str) -> SondeResult<TakeoverInfo>;

    /// Atomically consume the ticket. When this returns, `BrowserPool::begin_takeover`
    /// has completed.
    async fn redeem(&self, takeover_id: &str, token: &str) -> SondeResult<TakeoverGrant>;
    async fn input(
        &self,
        takeover_id: &str,
        control_token: &str,
        event: InputEvent,
    ) -> SondeResult<()>;
    async fn frames(
        &self,
        takeover_id: &str,
        control_token: &str,
    ) -> SondeResult<broadcast::Receiver<ScreenFrame>>;
    /// End control and reopen agent access.
    async fn finish(
        &self,
        takeover_id: &str,
        control_token: &str,
        note: Option<String>,
    ) -> SondeResult<TakeoverInfo>;

    fn subscribe(&self) -> broadcast::Receiver<TakeoverEvent>;
}
