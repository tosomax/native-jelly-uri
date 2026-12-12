//! uri — opt-in playback through the television's own media pipeline
//! (`com.webos.media` → `starfish-media-pipeline`); design: `docs/uri-engine-plan.md`.
//!
//! Declared ahead of its session/route consumers (the route lane) so the pure pieces
//! compile and are tested on their own: [`tracks`] is the container <-> service
//! audio-track mapping, [`cues`] plans how a selected subtitle track reaches the app's
//! renderer. Session, preflight and clock land here as their lanes merge.

pub mod cues;
pub mod tracks;
