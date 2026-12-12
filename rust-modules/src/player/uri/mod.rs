//! URI playback in the player: preflight gates, the session state machine and the
//! epoch clock, over the platform transport in `nj_platform::tv::uri`.
//!
//! Staged core (docs/uri-engine-plan.md v3): the engine/route integration — backend
//! branch in `start_bufferfeed_inner`, the `uri_tried` latch on `PlaybackSession`,
//! `SessionKind` in the adapter, the `teardown` URI branch, and starting
//! `timeline_thread` for a URI play — is the route lane's work and is spelled out as a
//! contract in `session.rs`'s module doc. Nothing here is called by the engine yet, so
//! the declaration in `player/mod.rs` carries a `dead_code` allowance until it is.

pub mod clock;
pub mod preflight;
pub mod session;

pub use clock::{UriClock, RELOAD_BACKWARD_MS, SNAP_BAND_MS, SLEW_BAND_MS, STALE_CEILING_MS};
pub use preflight::{
    check as preflight_check, classify_origin_trusted, container_extension, uri_binding_major,
    Decline, DvFacts, PreflightInput,
};
pub use session::{
    Effect, Session, SessionKind, SessionState, UriLatch, LOAD_TIMEOUT_MS, PLAY_TIMEOUT_MS,
    PREPARE_FEED_BACKOFF_MS, REGISTER_TIMEOUT_MS, RELEASE_ALLOWANCE_MS, SEEK_TIMEOUT_MS,
};
