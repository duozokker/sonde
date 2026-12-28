//! Live view and human takeover.
//!
//! [`DefaultTakeoverController`] implements `sonde_proto::TakeoverController`:
//! who may control a session, and for how long. [`takeover_router`] serves the page a
//! human opens from the ticket link, plus the WebSocket behind it. Merge it into the
//! server **outside** the API-token layer: the human has no API token, the single-use
//! ticket is their credential.

mod controller;
mod token;
mod web;

pub use controller::DefaultTakeoverController;
pub use web::{
    ClientMessage, FRAME_HEADER_BYTES, ServerMessage, TAKEOVER_HTML, encode_frame, takeover_page,
    takeover_router,
};
