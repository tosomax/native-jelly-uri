//! URI playback in the player: preflight gates, the session state machine, the
//! epoch clock, the container<->service track mapping (`tracks`) and the subtitle
//! cue plan (`cues`), over the platform transport in `nj_platform::tv::uri`.
//!
//! [`tracks`] is the container <-> service audio-track mapping, [`cues`] plans how a
//! selected subtitle track reaches the app's renderer. The engine/route integration —
//! the adapter's `Session::{Feed, Uri}` sum type, the exhaustive `teardown` match, and
//! starting `timeline_thread` for a URI play — is the route lane's work and is spelled
//! out as a contract in `session.rs`'s module doc.

pub mod clock;
pub mod cues;
pub mod pgs;
pub mod preflight;
pub mod session;
pub mod text_fetch;
pub mod tracks;

#[allow(unused_imports)] // staged for the route lane
pub use clock::{Clock, UriClock, RELOAD_BACKWARD_MS, SNAP_BAND_MS, SLEW_BAND_MS, STALE_CEILING_MS};
#[allow(unused_imports)]
pub use preflight::{
    check as preflight_check, classify_origin_trusted, container_extension, uri_binding_major,
    Decline, DtsSupport, DvFacts, PreflightInput,
};
#[allow(unused_imports)]
pub use session::{
    UriEffect, HandoffToken, SessionState, UriSession, LOAD_TIMEOUT_MS, PLAY_TIMEOUT_MS,
    PREPARE_FEED_BACKOFF_MS, REGISTER_TIMEOUT_MS, RELEASE_ALLOWANCE_MS, SEEK_TIMEOUT_MS,
};
