//! **R1 — which engine is playing, and why the TV player is not** (plan v4).
//!
//! Two surfaces read this module, and neither may guess its fact:
//!
//! * the HUD badge (`appkit::player_hud::draw_engine_badge`), drawn from the
//!   [`Which`] the adapter's sum type projects — republished once per frame into
//!   `SHARED.dg_engine_kind` by `player::observe_video_plane`, because the render
//!   path holds no `&mut PlayerAdapter` (the diagnostics-mirror rule: strictly
//!   one-way, playback never branches on it). No live session is `0`/unknown and
//!   the badge is ABSENT then: an unknown engine must never be drawn as "app".
//! * the Info-panel reason line ([`tv_reason_line`]), shown only when this
//!   playback was declined to the feed by a preflight gate re-derived at Info
//!   time, or handed off at runtime (the spent mark plus the copied wire
//!   names the reason; a sidecar subtitle fetch that fails *during* a
//!   TV-player play reaches the line that way, as a subtitle-unobtainable
//!   runtime handoff) — and only while the TV-player opt-in frozen at this
//!   play's resolve is on. The one line that is not a decline rides the same
//!   surface: a live TV play of a Profile 7 file the viewer's Dolby Vision
//!   policy sent to the TV's player names the HDR10 picture it shows
//!   ([`dv_hdr10_line_for`]), because the badge alone ("Player: TV") would
//!   let the Dolby Vision loss pass silently. That wording is the frozen
//!   policy's premise, not a measured outcome on every set: on the LG G5
//!   (webOS 25, measured 2026-12-15/16) such a TV-player play logged Dolby
//!   Vision in the pipeline (`NL_DOLBYVISION_INFO`, `hdrType:"DolbyVision"`).
//!   The string and the gate are unchanged here; measured-evidence notes
//!   live in `docs/dolby-vision.md`. A selected subtitle that is already unobtainable
//!   *before* the play starts declines to the feed at the choice point
//!   (`prepare_uri_subtitles`) with no spent mark and no gate failure, so it
//!   shows NO line. Opt-in off stays silent, exactly as a play behaved
//!   before the feature existed.
//!
//! The gate answer is RE-DERIVED from the frozen session facts by the same pure
//! composition the backend choice used (`uri_route::uri_preflight_input` +
//! `preflight::check`): the container, codec, Dolby Vision and enhancement facts
//! on a `PlaybackSession` are frozen at resolve, so the derivation at Info time
//! is the derivation at start time, with no second record to drift or to clear.
//! The runtime handoff reason cannot be re-derived (the session that knew it is
//! gone a frame later), so the pump copies the T13 latch
//! (`nj_platform::tv::uri::diag::last_handed_off`) into [`LAST_RUNTIME_WIRE`] in
//! the handoff frame, and `route::uri_spent` on the session is the per-play
//! validity bit for that copy.
//!
//! Every reason maps to a whole localized sentence. Both tables are exhaustive
//! matches: a new `RuntimeReason`/`Decline` variant fails to compile here until
//! it has a sentence, and `line_for_wire` keeps the generic fallback —
//! "TV player unavailable" plus the raw token — for a wire token no table knows.

use super::uri::preflight::Decline;
use super::uri_route::Which;
use nj_platform::tv::uri::RuntimeReason;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Mutex;

/// The wire token of the last runtime handoff the pump observed, copied in the
/// handoff frame (see the module doc). Read only behind `route::uri_spent`, so a
/// stale copy from an earlier play is never shown for this one.
static LAST_RUNTIME_WIRE: Mutex<Option<&'static str>> = Mutex::new(None);

/// Record one handoff's wire token. The pump is the only production caller,
/// in the frame `uri_pump` reports the handoff — before `run_handoff` replaces
/// the slot, while the T13 latch still names this play.
pub(crate) fn note_runtime_wire(wire: &'static str) {
    *LAST_RUNTIME_WIRE
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = Some(wire);
}

/// The last noted handoff token, if the pump has ever noted one this process.
pub(crate) fn last_runtime_wire() -> Option<&'static str> {
    *LAST_RUNTIME_WIRE
        .lock()
        .unwrap_or_else(|p| p.into_inner())
}

/// `SHARED.dg_engine_kind` code for a projected engine: 0 unknown/no session,
/// 1 feed (the app's own player), 2 URI (the TV's player). Never a default:
/// `None` out of the adapter is the only road to 0.
pub(crate) fn kind_code(which: Option<Which>) -> u8 {
    match which {
        Some(Which::Feed) => 1,
        Some(Which::Uri) => 2,
        None => 0,
    }
}

/// The engine a mirror code names; any code outside the table is unknown,
/// never a guessed engine.
pub(crate) fn which_from_code(code: u8) -> Option<Which> {
    match code {
        1 => Some(Which::Feed),
        2 => Some(Which::Uri),
        _ => None,
    }
}

/// The live engine as the render path reads it (`SHARED.dg_engine_kind`,
/// published by `observe_video_plane`). `None` before the first publication
/// and whenever no session is live.
pub(crate) fn live_which() -> Option<Which> {
    which_from_code(super::SHARED.dg_engine_kind.load(Relaxed))
}

/// The badge's label for an engine, or `None` when the engine is unknown —
/// the absence is the honest answer, so there is no label for it.
pub(crate) fn badge_text(which: Option<Which>) -> Option<&'static str> {
    match which {
        Some(Which::Uri) => Some(nj_platform::i18n::msg::widgets_player_engine_tv()),
        Some(Which::Feed) => Some(nj_platform::i18n::msg::widgets_player_engine_app()),
        None => None,
    }
}

/// Why this playback is on the feed engine instead of the TV's, in the closed
/// vocabularies: a preflight [`Decline`], or a runtime reason's wire token.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TvDecline {
    Gate(Decline),
    /// A `RuntimeReason::wire` token (the subtitle gate shares this table: its
    /// decline line already carries `subtitle-unobtainable`).
    Runtime(&'static str),
}

/// PURE: the decline a playback shows in Info, from the facts any caller can
/// gather without a television. The rules, in order:
///
/// * opt-in off → nothing, ever (the feature is invisible by design);
/// * a live URI play → nothing (it was not declined, whatever a stale flag says);
/// * the one handoff spent → the runtime reason (or the generic service-error
///   token when the pump's copy is somehow absent — spent without a reason is
///   still a decline, and naming the generic class is not inventing a cause);
/// * a gate decline other than not-opted-in → that gate;
/// * otherwise nothing: a passing gate on a feed play is a preview/reload the
///   choice never offered to the TV, and silence beats a guessed reason.
pub(crate) fn decide(
    frozen_on: bool,
    which: Option<Which>,
    spent: bool,
    gate: Option<Decline>,
    runtime_wire: Option<&'static str>,
) -> Option<TvDecline> {
    if !frozen_on {
        return None;
    }
    if which == Some(Which::Uri) {
        return None;
    }
    if spent {
        return Some(TvDecline::Runtime(
            runtime_wire.unwrap_or(RuntimeReason::ServiceError.wire()),
        ));
    }
    if let Some(decline) = gate {
        if decline != Decline::NotOptedIn {
            return Some(TvDecline::Gate(decline));
        }
    }
    None
}

/// The human sentence for one runtime reason. Exhaustive over the closed T13
/// table: a variant without a sentence does not compile, so the table cannot
/// quietly fall behind the vocabulary.
pub(crate) fn runtime_reason_phrase(reason: RuntimeReason) -> &'static str {
    match reason {
        RuntimeReason::RegisterRefused => {
            nj_platform::i18n::msg::widgets_engine_runtime_register_refused()
        }
        RuntimeReason::WindowUnconfirmed => {
            nj_platform::i18n::msg::widgets_engine_runtime_window_unconfirmed()
        }
        RuntimeReason::LoadRefused => {
            nj_platform::i18n::msg::widgets_engine_runtime_load_refused()
        }
        RuntimeReason::MapAmbiguous => {
            nj_platform::i18n::msg::widgets_engine_runtime_map_ambiguous()
        }
        RuntimeReason::MapCountMismatch => {
            nj_platform::i18n::msg::widgets_engine_runtime_map_count_mismatch()
        }
        RuntimeReason::MapNoMatch => {
            nj_platform::i18n::msg::widgets_engine_runtime_map_no_match()
        }
        RuntimeReason::SelectRefused => {
            nj_platform::i18n::msg::widgets_engine_runtime_select_refused()
        }
        RuntimeReason::AudioMismatch => {
            nj_platform::i18n::msg::widgets_engine_runtime_audio_mismatch()
        }
        RuntimeReason::SubtitleUnobtainable => {
            nj_platform::i18n::msg::widgets_engine_runtime_subtitle_unobtainable()
        }
        RuntimeReason::PlayTimeout => {
            nj_platform::i18n::msg::widgets_engine_runtime_play_timeout()
        }
        RuntimeReason::LoadTimeout => {
            nj_platform::i18n::msg::widgets_engine_runtime_load_timeout()
        }
        RuntimeReason::SeekTimeout => {
            nj_platform::i18n::msg::widgets_engine_runtime_seek_timeout()
        }
        RuntimeReason::ServiceError => {
            nj_platform::i18n::msg::widgets_engine_runtime_service_error()
        }
        RuntimeReason::Network => nj_platform::i18n::msg::widgets_engine_runtime_network(),
        RuntimeReason::AuthExpired => {
            nj_platform::i18n::msg::widgets_engine_runtime_auth_expired()
        }
        RuntimeReason::ClockLost => nj_platform::i18n::msg::widgets_engine_runtime_clock_lost(),
    }
}

/// The human sentence for one preflight gate. Exhaustive over `Decline` for
/// the same reason; `NotOptedIn` carries a sentence only so the match is
/// total — `decide` never surfaces it (the frozen-off early return is first).
pub(crate) fn gate_reason_phrase(decline: Decline) -> &'static str {
    match decline {
        Decline::NotOptedIn => nj_platform::i18n::msg::widgets_engine_gate_not_opted_in(),
        Decline::NotDirectPlay => nj_platform::i18n::msg::widgets_engine_gate_not_direct_play(),
        Decline::Container => nj_platform::i18n::msg::widgets_engine_gate_container(),
        Decline::FirmwareUnsupported => {
            nj_platform::i18n::msg::widgets_engine_gate_firmware_unsupported()
        }
        Decline::UrlNotFetchableByTv => {
            nj_platform::i18n::msg::widgets_engine_gate_url_not_fetchable()
        }
        Decline::Rate => nj_platform::i18n::msg::widgets_engine_gate_rate(),
        Decline::AudioEnhancement => {
            nj_platform::i18n::msg::widgets_engine_gate_audio_enhancement()
        }
        Decline::VideoCodec => nj_platform::i18n::msg::widgets_engine_gate_video_codec(),
        Decline::DolbyVision => nj_platform::i18n::msg::widgets_engine_gate_dolby_vision(),
    }
}

/// The Info line for a runtime wire token: its sentence when the closed table
/// knows it, otherwise the generic lead-in plus the raw token in parentheses
/// (the log line's own shape) — a lacuna a surface can see, never a guess.
pub(crate) fn line_for_wire(wire: &str) -> String {
    match RuntimeReason::from_wire(wire) {
        Some(reason) => runtime_reason_phrase(reason).to_string(),
        None => format!(
            "{} ({wire})",
            nj_platform::i18n::msg::widgets_engine_unavailable()
        ),
    }
}

/// PURE: the Info line for a LIVE TV-player play of a Profile 7 file the viewer's
/// frozen Dolby Vision policy sent to the TV's player — the picture there is the
/// file's HDR10 base layer, and saying so is the other half of the honest choice
/// (the gate line names the same loss from the feed side). `None` for every other
/// play: the app-player policy never reaches a live TV play with such a file, and
/// a Profile 8 file on the TV's player shows Dolby Vision, not this note.
pub(crate) fn dv_hdr10_line_for(tv_policy: bool, profile7_convertible: bool) -> Option<&'static str> {
    (tv_policy && profile7_convertible)
        .then(nj_platform::i18n::msg::widgets_engine_dv_tv_hdr10)
}

/// The Info line for a decided decline.
pub(crate) fn line_for_decline(decline: TvDecline) -> String {
    match decline {
        TvDecline::Gate(gate) => gate_reason_phrase(gate).to_string(),
        TvDecline::Runtime(wire) => line_for_wire(wire),
    }
}

/// Re-derive this session's preflight gate from its frozen facts, exactly as
/// the backend choice composed them at start (`uri_route::uri_preflight_input`
/// is that composition, called here rather than copied). The OS minor is the
/// one fact that composition does not fetch itself; deriving it here mirrors
/// `uri_route::os_version`'s three lines because that helper is private to the
/// route lane's file — the derivation is a `device::info()` read, never stored.
fn gate_decline(ps: &crate::route::PlaybackSession) -> Option<Decline> {
    if !crate::route::has_url(ps) {
        return None;
    }
    let url = crate::route::url(ps);
    let info = nj_platform::tv::device::info();
    let minor = info
        .release
        .split('.')
        .nth(1)
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0);
    let input = super::uri_route::uri_preflight_input(ps, &url, info.major, minor);
    super::uri::preflight::check(&input).err()
}

/// The Info panel's TV-player line for this playback, or `None` when there is
/// nothing to name (opt-in off, a live TV play that is not a policy-chosen
/// Profile 7 file, a preview, Live TV, or a feed play the choice never offered
/// to the TV). See [`decide`] and [`dv_hdr10_line_for`] for the rules
/// and the module doc for where each input comes from. Reads cached route
/// facts only; the one allocation is the gate re-derivation's URL clone, and
/// only on the path that can produce a line.
pub(crate) fn tv_reason_line(ps: &crate::route::PlaybackSession) -> Option<String> {
    if !crate::route::uri_frozen_on(ps) {
        return None;
    }
    // A preview is forced to the feed before any offer, and Live TV has no file
    // to offer: neither is a decline, and naming one would be a lie.
    if crate::route::is_live(ps) || crate::route::preview_request(ps) {
        return None;
    }
    let which = live_which();
    // A live TV play the viewer's DV policy chose: not a decline, but the picture
    // is HDR10 and the badge alone would not say so — name it on this line instead.
    // (A handoff back to the feed renames it correctly by itself: spent answers
    // below, and the feed shows the Dolby Vision again.)
    if which == Some(Which::Uri) {
        if let Some(line) = dv_hdr10_line_for(
            crate::route::dv_frozen_tv_player(ps),
            crate::route::stream_dovi(ps).converts_to_p81(),
        ) {
            return Some(line.to_string());
        }
    }
    let spent = crate::route::uri_spent(ps);
    // The gate is re-derived only where it can be the answer: not spent (the
    // runtime latch answers then) and not on a live TV play (`decide`'s own
    // early return) — both known before paying for the derivation.
    let gate = if spent || which == Some(Which::Uri) {
        None
    } else {
        gate_decline(ps)
    };
    decide(
        true,
        which,
        spent,
        gate,
        if spent { last_runtime_wire() } else { None },
    )
    .map(line_for_decline)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The mirror encoding: both engines and the empty slot, as codes — and
    /// codes outside the table decode to unknown, never to an engine. (The
    /// adapter projection itself, `PlayerAdapter::which` over a live Feed/Uri
    /// slot and an empty one, is pinned in `player::uri_route_tests`.)
    #[test]
    fn kind_codes_name_both_engines_and_never_invent_one() {
        assert_eq!(kind_code(None), 0);
        assert_eq!(kind_code(Some(Which::Feed)), 1);
        assert_eq!(kind_code(Some(Which::Uri)), 2);
        for which in [None, Some(Which::Feed), Some(Which::Uri)] {
            assert_eq!(which_from_code(kind_code(which)), which);
        }
        for code in [3u8, 99, u8::MAX] {
            assert_eq!(which_from_code(code), None, "code {code} names no engine");
        }
    }

    #[test]
    fn badge_text_is_absent_when_the_engine_is_unknown() {
        assert_eq!(badge_text(None), None, "no engine, no badge — never a default");
        assert_eq!(badge_text(Some(Which::Feed)), Some("Player: app"));
        assert_eq!(badge_text(Some(Which::Uri)), Some("Player: TV"));
    }

    /// The completeness contract the task names: EVERY `RuntimeReason` has a
    /// sentence, its wire token resolves back to it, and no two reasons share
    /// a sentence (a copy-pasted arm would hide one reason behind another).
    /// A future variant also breaks `runtime_reason_phrase`'s exhaustive
    /// match at compile time; this test is the runtime half of that guard.
    #[test]
    fn every_runtime_reason_has_its_own_human_sentence() {
        let unavailable = nj_platform::i18n::msg::widgets_engine_unavailable();
        let mut phrases: Vec<&str> = Vec::new();
        assert_eq!(RuntimeReason::ALL.len(), 16);
        for reason in RuntimeReason::ALL {
            let phrase = runtime_reason_phrase(reason);
            assert!(!phrase.trim().is_empty(), "{reason:?} has no sentence");
            assert_ne!(phrase, unavailable, "{reason:?} fell back to the generic line");
            assert_eq!(
                line_for_wire(reason.wire()),
                phrase,
                "wire {} must resolve to its sentence",
                reason.wire()
            );
            phrases.push(phrase);
        }
        phrases.sort_unstable();
        phrases.dedup();
        assert_eq!(phrases.len(), 16, "every reason's sentence is its own");
    }

    #[test]
    fn every_gate_decline_has_its_own_human_sentence() {
        let all = [
            Decline::NotOptedIn,
            Decline::NotDirectPlay,
            Decline::Container,
            Decline::FirmwareUnsupported,
            Decline::UrlNotFetchableByTv,
            Decline::Rate,
            Decline::AudioEnhancement,
            Decline::VideoCodec,
            Decline::DolbyVision,
        ];
        let mut phrases: Vec<&str> = Vec::new();
        for decline in all {
            let phrase = gate_reason_phrase(decline);
            assert!(!phrase.trim().is_empty(), "{decline:?} has no sentence");
            phrases.push(phrase);
        }
        phrases.sort_unstable();
        phrases.dedup();
        assert_eq!(phrases.len(), all.len(), "every gate's sentence is its own");
    }

    #[test]
    fn an_unknown_wire_token_falls_back_without_hiding_the_token() {
        assert_eq!(
            line_for_wire("a-reason-this-build-does-not-know"),
            "TV player unavailable (a-reason-this-build-does-not-know)"
        );
        // The known service-error token is a real sentence, not the fallback:
        // the two shapes must stay distinguishable on screen.
        assert_ne!(
            line_for_wire("service-error"),
            "TV player unavailable (service-error)"
        );
    }

    #[test]
    fn decide_names_a_decline_only_where_one_happened() {
        use Decline as D;
        // Opt-in off is silent whatever else is true — the pre-feature behaviour.
        assert_eq!(
            decide(false, Some(Which::Feed), true, Some(D::Container), Some("load-timeout")),
            None
        );
        // A live TV play was not declined.
        assert_eq!(
            decide(true, Some(Which::Uri), false, None, None),
            None,
            "a live URI play shows no reason"
        );
        // Spent handoff: the runtime token the pump copied.
        assert_eq!(
            decide(true, Some(Which::Feed), true, None, Some("map-ambiguous")),
            Some(TvDecline::Runtime("map-ambiguous"))
        );
        // Spent with no copy: the generic class, still a decline.
        assert_eq!(
            decide(true, Some(Which::Feed), true, None, None),
            Some(TvDecline::Runtime("service-error"))
        );
        // Gate declines name their gate; not-opted-in never surfaces.
        assert_eq!(
            decide(true, Some(Which::Feed), false, Some(D::DolbyVision), None),
            Some(TvDecline::Gate(D::DolbyVision))
        );
        assert_eq!(
            decide(true, Some(Which::Feed), false, Some(D::NotOptedIn), None),
            None
        );
        // A subtitle decline is a runtime fact now: it arrives through the latch.
        assert_eq!(
            decide(true, Some(Which::Feed), true, None, Some("subtitle-unobtainable")),
            Some(TvDecline::Runtime("subtitle-unobtainable"))
        );
        // A passing gate with nothing spent and no subtitle is not a decline.
        assert_eq!(decide(true, Some(Which::Feed), false, None, None), None);
        // An unknown engine mirror does not suppress a gate fact about this
        // session (the badge hides; the Info reason is about the session).
        assert_eq!(
            decide(true, None, false, Some(D::Container), None),
            Some(TvDecline::Gate(D::Container))
        );
    }

    #[test]
    fn the_runtime_wire_copy_round_trips() {
        // Smoke only, deliberately not an equality on the stored token: the
        // pump-driven URI tests note a wire through the production path without
        // taking the serial lock, so an exact assertion here could race a
        // handoff landing between the note and the read. The copy's VALUE rule
        // (fresh latch else outcome mapping) is pump code; `decide` above pins
        // what a copied token does.
        let _g = nj_base::testlock::serial();
        let previous = last_runtime_wire();
        note_runtime_wire("seek-timeout");
        assert!(last_runtime_wire().is_some());
        // Restore: the store is process state other tests share.
        *LAST_RUNTIME_WIRE.lock().unwrap_or_else(|p| p.into_inner()) = previous;
    }

    #[test]
    fn the_dolby_vision_lines_say_what_is_lost_in_which_direction() {
        // The decline side: the file stays in the app's player FOR Dolby Vision, and
        // the sentence says the TV player would show HDR10 — the loss named in the
        // direction it would have happened, never a bare "Dolby Vision file".
        let decline = gate_reason_phrase(Decline::DolbyVision);
        assert!(
            decline.contains("app's player") && decline.contains("HDR10"),
            "the gate line names both players and the HDR10 loss: {decline}"
        );
        // The live-TV side: only the policy-chosen Profile 7 play carries the note,
        // and it names the HDR10 picture the badge alone would hide.
        let note = dv_hdr10_line_for(true, true).expect("TV policy + Profile 7 carries the note");
        assert!(note.contains("HDR10"), "the live line names the picture: {note}");
        assert_eq!(dv_hdr10_line_for(true, false), None, "Profile 8 on the TV shows Dolby Vision: no note");
        assert_eq!(dv_hdr10_line_for(false, true), None, "the app policy never reaches a live TV play with this file");
        assert_eq!(dv_hdr10_line_for(false, false), None);
        // The two sides must not collapse into one sentence: the decline explains a
        // feed play, the note explains a TV play.
        assert_ne!(decline, note);
    }

    /// A frozen opted-in session carrying `dovi`, with the live mirror the
    /// production path publishes for the engine actually playing. The DV
    /// fixtures mirror `player::uri_route_tests`' `p7_dovi`/`p8_dovi`.
    fn live_dv_session(
        dovi: crate::metadata::Dovi,
        tv_player: bool,
    ) -> crate::route::PlaybackSession {
        let mut ps = crate::route::PlaybackSession::default();
        crate::route::set_url(&mut ps, "http://tv.local:8096/Videos/x/stream.mkv?static=true");
        crate::route::set_uri_frozen_for_test(&mut ps, true);
        crate::route::set_dv_policy_frozen_for_test(
            &mut ps,
            if tv_player {
                crate::catalog::session::DvPolicy::TvPlayer
            } else {
                crate::catalog::session::DvPolicy::AppPlayer
            },
        );
        assert!(
            crate::route::set_stream_declaration_for_test(
                &mut ps,
                "hevc",
                "eac3",
                23.976,
                dovi,
                false,
                nj_platform::devcaps::dv::DvCapability::Supported,
            ),
            "premise: the declared stream is installed"
        );
        ps
    }

    /// **M1: the HDR10 note reaches Info through the real `tv_reason_line`
    /// path, not only through the pure `dv_hdr10_line_for`.**
    ///
    /// Mutant killed: deleting (or neutering) the `Which::Uri` branch in
    /// `tv_reason_line` that calls `dv_hdr10_line_for`. The pure-function
    /// test above still passes under that mutant, and `tv_reason_line`
    /// falls through to `decide` — which answers `None` for a live TV play —
    /// so a policy-chosen Profile 7 play on the TV's player shows the bare
    /// badge and its HDR10 picture goes unnamed. This test drives the
    /// production entry point with the live-engine mirror published as
    /// `observe_video_plane` publishes it, so the deletion fails here.
    /// The Profile 8 and app-policy controls pin the branch's two
    /// conditions through the same path.
    #[test]
    fn tv_reason_line_names_hdr10_on_a_live_tv_policy_p7_play() {
        let _serial = nj_base::testlock::serial();
        let p7 = crate::metadata::Dovi {
            present: true,
            profile: 7,
            bl_compat: 6,
            el_present: true,
            bl_present: true,
            rpu_present: true,
            ..crate::metadata::Dovi::NONE
        };
        let p8 = crate::metadata::Dovi {
            present: true,
            profile: 8,
            bl_compat: 1,
            bl_present: true,
            rpu_present: true,
            ..crate::metadata::Dovi::NONE
        };
        let ps = live_dv_session(p7, true);
        let ps_p8 = live_dv_session(p8, true);
        let ps_app = live_dv_session(p7, false);
        assert!(
            crate::route::uri_frozen_on(&ps) && crate::route::dv_frozen_tv_player(&ps),
            "premise: opted-in, frozen TV-player policy"
        );
        assert!(
            crate::route::stream_dovi(&ps).converts_to_p81(),
            "premise: the stream is a convertible Profile 7 file"
        );

        let previous = crate::player::SHARED.dg_engine_kind.load(std::sync::atomic::Ordering::Relaxed);
        crate::player::SHARED.dg_engine_kind.store(
            kind_code(Some(Which::Uri)),
            std::sync::atomic::Ordering::Relaxed,
        );
        assert_eq!(live_which(), Some(Which::Uri), "premise: the mirror names a live TV play");
        let line = tv_reason_line(&ps);
        let line_p8 = tv_reason_line(&ps_p8);
        let line_app = tv_reason_line(&ps_app);
        crate::player::SHARED.dg_engine_kind.store(previous, std::sync::atomic::Ordering::Relaxed);

        assert_eq!(
            line.as_deref(),
            Some(nj_platform::i18n::msg::widgets_engine_dv_tv_hdr10()),
            "a live policy-chosen P7 TV play names its HDR10 picture in Info"
        );
        assert_eq!(line_p8, None, "Profile 8 on the TV shows Dolby Vision: no note, through the same path");
        assert_eq!(line_app, None, "the app policy never reaches a live TV play with this file");
    }

    #[test]
    fn an_idle_session_with_the_switch_off_has_no_reason_line() {
        let ps = crate::route::PlaybackSession::IDLE;
        assert!(!crate::route::uri_frozen_on(&ps));
        assert_eq!(tv_reason_line(&ps), None, "opt-in off: silent, as before the feature");
    }
}
