//! Long-lived Chromium sessions.

use crate::{
    BrowserProfile, FetchResponse, HeaderList, InputEvent, ProxyConfig, Sensitive, SondeResult,
};
use async_trait::async_trait;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, watch};
use url::Url;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Viewport {
    pub width: u32,
    pub height: u32,
}

impl Default for Viewport {
    fn default() -> Self {
        Self {
            width: 1280,
            height: 800,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CreateSessionRequest {
    /// Persistent cookies and storage. One live session per profile, else `Conflict`.
    pub profile_id: Option<String>,
    pub proxy: Option<ProxyConfig>,
    pub viewport: Viewport,
    pub timeout_secs: u64,
    pub stealth: bool,
    /// Survive client disconnects until `timeout_secs`.
    pub keep_alive: bool,
    pub user_agent: Option<String>,
}

impl Default for CreateSessionRequest {
    fn default() -> Self {
        Self {
            profile_id: None,
            proxy: None,
            viewport: Viewport::default(),
            timeout_secs: 3600,
            stealth: true,
            keep_alive: false,
            user_agent: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    Starting,
    Ready,
    /// A human has control; every agent path is closed.
    InTakeover,
    Closing,
    Closed,
    Crashed,
}

impl SessionState {
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Closed | Self::Crashed)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub id: String,
    pub state: SessionState,
    /// From `SondeConfig::cdp_ws_url`. Contains no credential.
    pub cdp_ws_url: String,
    /// From `SondeConfig::live_view_url`. Lets its holder watch this session.
    pub live_view_url: String,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    #[serde(default)]
    pub profile_id: Option<String>,
    pub has_proxy: bool,
}

/// Elements are addressed by a `ref` from a snapshot, e.g. `e12`. A ref belongs to one
/// element for good and is never used again in the session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum PageAction {
    Navigate {
        url: Url,
    },
    Click {
        r#ref: String,
    },
    /// Replaces the field's content.
    Fill {
        r#ref: String,
        text: Sensitive,
    },
    Select {
        r#ref: String,
        value: String,
    },
    /// Move the mouse there, as for menus and tooltips.
    Hover {
        r#ref: String,
    },
    /// From the element `ref` to the element `to`.
    Drag {
        r#ref: String,
        to: String,
    },
    /// Choose files for a file field, or for the button that opens its dialog. `files` are
    /// paths below the session's upload folder.
    Upload {
        r#ref: String,
        files: Vec<String>,
    },
    /// Answer the next dialog that opens. Without this, dialogs are dismissed.
    AnswerDialog {
        accept: bool,
        /// Input for a `prompt`.
        #[serde(default)]
        text: Option<Sensitive>,
    },
    /// A key or chord such as `Enter` or `Control+A`.
    Press {
        key: String,
    },
    Scroll {
        delta_x: f64,
        delta_y: f64,
    },
    /// Until the text appears, or just the timeout when `None`.
    WaitFor {
        #[serde(default)]
        text: Option<String>,
        timeout_ms: u64,
    },
    /// The JSON result lands in `PageSnapshot::eval_result`.
    Evaluate {
        expression: String,
    },
    Back,
    Forward,
    Reload,
    /// No change; just return the snapshot.
    Snapshot,
    /// No change. The snapshot's `text` and `elements` hold only the lines of the whole page
    /// that contain this text, in any case.
    Find {
        text: String,
    },
    /// No change; the snapshot lists the tabs.
    ListTabs,
    /// `tab` is an id from `PageSnapshot::tabs`, e.g. `t2`.
    SwitchTab {
        tab: String,
    },
    CloseTab {
        tab: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PageActionRequest {
    #[serde(flatten)]
    pub action: PageAction,
    /// Attach a PNG to the snapshot.
    #[serde(default)]
    pub screenshot: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SnapshotElement {
    pub r#ref: String,
    /// ARIA role.
    pub role: String,
    pub name: String,
    /// Always `None` for password and one-time-code fields.
    pub value: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub disabled: bool,
    /// Checked, pressed or selected. `None` if the element has no such state.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checked: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expanded: Option<bool>,
}

/// A native dialog that opened since the last snapshot, and how it was answered.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PageDialog {
    /// `alert`, `confirm`, `prompt` or `beforeunload`.
    pub kind: String,
    pub message: String,
    pub accepted: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PageTab {
    pub id: String,
    pub url: String,
    pub title: String,
    pub active: bool,
}

/// Page state after an action. Untrusted content throughout.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PageSnapshot {
    pub url: String,
    pub title: String,
    /// Readable page outline.
    pub text: String,
    /// Interactive elements.
    pub elements: Vec<SnapshotElement>,
    pub screenshot_png_base64: Option<String>,
    pub eval_result: Option<serde_json::Value>,
    /// After an action: unified diff of `text` against the snapshot before, empty if nothing
    /// changed. `None` if there is nothing to compare or most of the page is new.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changes: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub dialogs: Vec<PageDialog>,
    /// Filled if there are several, or for the tab actions.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tabs: Vec<PageTab>,
    /// Set if the page asked for a file: where `Upload` takes files from, relative to the
    /// data directory.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upload_dir: Option<String>,
}

/// One-shot render in a throwaway context, for scraping.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RenderRequest {
    pub url: Url,
    #[serde(default)]
    pub headers: HeaderList,
    #[serde(default)]
    pub profile: BrowserProfile,
    #[serde(default)]
    pub proxy: Option<ProxyConfig>,
    #[serde(default)]
    pub wait_ms: u64,
    #[serde(default = "crate::fetch::default_timeout_ms")]
    pub timeout_ms: u64,
    /// Spend a configured captcha key when a solvable challenge appears.
    #[serde(default)]
    pub solve_challenges: bool,
    /// Use `SondeConfig::fallback_proxies` if one is set and `proxy` is not.
    #[serde(skip)]
    pub via_fallback: bool,
}

/// Permission to pipe an agent to Chromium's DevTools socket.
#[derive(Debug, Clone)]
pub struct CdpLease {
    /// Loopback DevTools URL. Never send it to a client.
    pub upstream_ws_url: Sensitive,
    /// Turns `true` when a takeover starts or the session ends. The gateway must then
    /// drop both sockets immediately; a closed channel means the same.
    pub revoked: watch::Receiver<bool>,
}

/// Who is watching a session's frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameViewer {
    /// Live view. Receives nothing during a takeover, so agents holding the API
    /// token cannot watch a password being typed.
    LiveView,
    /// The human in control.
    Takeover,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenFrame {
    pub jpeg: Bytes,
    pub width: u32,
    pub height: u32,
    pub seq: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolStats {
    pub active: usize,
    pub warm: usize,
    pub max: usize,
}

/// Every session method returns `NotFound` for unknown ids.
#[async_trait]
pub trait BrowserPool: Send + Sync {
    /// Resolves once `Ready`. `CapacityExhausted` when full.
    async fn create(&self, req: CreateSessionRequest) -> SondeResult<SessionInfo>;
    async fn get(&self, id: &str) -> SondeResult<SessionInfo>;
    async fn list(&self) -> SondeResult<Vec<SessionInfo>>;
    /// Idempotent. Ends a running takeover.
    async fn close(&self, id: &str) -> SondeResult<SessionInfo>;
    async fn stats(&self) -> PoolStats;
    /// Emits on every state change.
    fn subscribe(&self) -> broadcast::Receiver<SessionInfo>;

    /// Agent access. `TakeoverActive` while a human has control.
    async fn act(&self, id: &str, req: PageActionRequest) -> SondeResult<PageSnapshot>;
    /// Agent access. `TakeoverActive` while a human has control.
    async fn acquire_cdp(&self, id: &str) -> SondeResult<CdpLease>;

    /// Put a file where `PageAction::Upload` finds it as `name`, replacing one of that name.
    /// Agent access. `TakeoverActive` while a human has control.
    async fn put_file(&self, id: &str, name: &str, content: Bytes) -> SondeResult<()>;

    /// `challenge` in the response is left at its default; callers classify.
    async fn render(&self, req: RenderRequest) -> SondeResult<FetchResponse>;

    /// Set `InTakeover`, revoke all CDP leases and abort running actions **before**
    /// returning. `Conflict` if a takeover is already active.
    /// Only a `TakeoverController` calls this.
    async fn begin_takeover(&self, id: &str) -> SondeResult<()>;
    /// Back to `Ready`. Idempotent.
    async fn end_takeover(&self, id: &str) -> SondeResult<()>;
    /// Human input. `Conflict` outside a takeover.
    async fn dispatch_input(&self, id: &str, event: InputEvent) -> SondeResult<()>;
    async fn subscribe_frames(
        &self,
        id: &str,
        viewer: FrameViewer,
    ) -> SondeResult<broadcast::Receiver<ScreenFrame>>;
}
