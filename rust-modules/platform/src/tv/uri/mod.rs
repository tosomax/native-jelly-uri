//! URI playback transport: the television's own media service (`com.webos.media`) as a
//! second playback backend, handing it the original file's URL.
//!
//! The behaviour in this directory derives from observations of the LG player on real
//! sets (webOS 5 through 25, exported-window and ACB bindings), as recorded in
//! `docs/uri-engine-plan.md`; where a sequence is taken from the reference implementation
//! (Plyn, GPL-3.0-or-later), the owning file says so. This layer owns the wire only:
//! payloads and event decoding (`protocol`), the exported window (`window`), and the
//! LS2 facade with its registration ladder (`client`). The playback state machine that
//! drives it lives in `player::uri` in the application crate.
//!
//! On a rooted set with `dts_restore_plus` installed the TV's pipeline is what emits the
//! DTS / TrueHD bitstream; the patch's presence is **not** a gate here (the user's opt-in
//! is the whole guarantee). [`dts_restore_diagnostic`] only names it for diagnostics and
//! for the settings text, reusing `devcaps`' existing parser.

pub mod client;
pub mod diag;
pub mod protocol;
pub mod window;

pub use client::{
    ladder_decide, ClientError, ClientPhase, DefaultTransport, HostUriMedia, Inbound, LadderStep,
    UriMedia,
    Outcome, RequestId, SessionId, Shape, TransportError, UriClient, RUNGS,
};
pub use diag::{
    codec_class_token, container_token, descriptor_token, handoff_reason, last_handed_off,
    last_handed_off_seq, next_attempt, video_token, ExpectationBasis, GateReason, MapDecline,
    RefusalCode, RuntimeReason, SoundOut, Stage, UriDiag,
};
pub use protocol::{
    build_load, decode, media_payload, method_uri, scrub_text, seek_payload,
    select_track_payload, set_subtitle_enable_payload, subscribe_payload, Decoded, MediaId,
    ServiceTrack, SubtitleTrackInfo, TrackKind, UriEvent, SERVICE,
};
pub use window::{placement, ExportedWindow, Placement, SinkExportedWindow, CANVAS};

/// The diagnostic line naming the patch, for the settings text and logs:
/// `audio: dts_restore detected=yes|no`. Reuses [`crate::devcaps::dts_restore_active`]
/// verbatim — the gst rank table is read by the caller, exactly as `devcaps` reads it.
pub fn dts_restore_diagnostic(gst_conf: &str) -> String {
    format!(
        "audio: dts_restore detected={}",
        if crate::devcaps::dts_restore_active(gst_conf) {
            "yes"
        } else {
            "no"
        }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_diagnostic_reuses_the_devcaps_parser_and_never_gates() {
        assert_eq!(
            dts_restore_diagnostic("[sw_decoder]\navdec_aac=100\n"),
            "audio: dts_restore detected=no"
        );
        assert_eq!(
            dts_restore_diagnostic("[sw_decoder]\nadecswitch=320\n"),
            "audio: dts_restore detected=yes"
        );
        assert_eq!(
            dts_restore_diagnostic("[sw_decoder]\nadecswitch=0\n"),
            "audio: dts_restore detected=no",
            "rank 0 is the patch's kill switch, as devcaps holds"
        );
    }
}
