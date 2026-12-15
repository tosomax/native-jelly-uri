//! The URI lane's glue between the route/engine world and the URI session state
//! machine (`player::uri::session`, the core lane's): backend choice, URI start,
//! the per-frame URI pump, the one handoff back to the feed, and URI audio
//! switching. Everything the engine/pump/mod dispatch needs to treat a TV-player
//! play as a second arm of the adapter's session sum type lives here, so the core
//! files stay untouched (blueprint `26-route-blueprint.md` §1.8).
//!
//! The invariants this module upholds (plan v2/v5, red-team rules):
//!
//! * **One in-flight control at a time, by id.** The session core owns attribution
//!   (an ack is not a landing: `seekDone`+first `currentTime`, `audioInfo`
//!   agreement); this glue never treats a send as a confirmation.
//! * **One owner for the mediaId and the window.** The slot is a sum type — a
//!   `UriSession` exists only while no `Engine` does — and the window is destroyed
//!   only after the service release is confirmed (the session's settle does that).
//!   A release still pending at teardown parks the session in the adapter and
//!   `engine::poll_release_frame` polls it once a frame ([`poll_uri_release`]) —
//!   the main thread never sleeps waiting for it.
//! * **Every wait has one deadline and one exit.** Load/play/seek timeouts live in
//!   the session and end in the single handoff; this glue consumes that handoff
//!   exactly once (`ps.uri_spent`) and never starts a second URI load.
//!
//! Deviations from the blueprint, each forced by the code as it stands (see the PR
//! account): the startup audio choice is settled by this glue after `audioInfo`
//! (the service index cannot exist before the load, so `begin` receives `None` and
//! the verified `select_audio` path does the settling); `PrepareFeed` demux
//! pre-opening is not implemented.
//!
//! **A selected embedded subtitle no longer declines this lane.** It is
//! transportable now on three facts that already exist: (1) the server serves an
//! embedded stream's extracted text at the same
//! `/Videos/{id}/{source}/Subtitles/{index}/0/Stream.{fmt}` endpoint a sidecar
//! uses (`jf::api::sidecar_subtitle` rides it; `uri::cues::plan` builds the key
//! from the session's carried subtitle facts — [`crate::route::cur_sub`]); (2) the
//! app's own whole-file text renderer (`player::sidecar`, the libass path behind
//! `screens::player::ass_subtitles`) draws a fetched file over the exported
//! window exactly as it draws a sidecar over the feed; and (3) the URI pump
//! publishes the service clock into `SHARED.playpos_ns`, which that renderer
//! samples. So [`prepare_uri_subtitles`] plans the selected track BEFORE the
//! session begins and starts its bounded fetch on a worker — PGS right away,
//! because a first server-side extraction of an embedded track can take far
//! longer than any frame budget: the frame thread never waits on the HTTP
//! fetch. The pump installs the worker's result when it lands (a failure
//! there declines into the one handoff at the current position, never a
//! silent loss), and anything the pure plan already refuses declines to the
//! feed at the choice point.
//!
//! A TEXT track additionally defers its transport decision to the pump,
//! once the session is `Playing` and `sourceInfo` has answered: when the TV
//! pipeline itself exposes that track as a text track (device-measured on
//! webOS 25: `selectTrack type=text` + `setSubtitleEnable true` draws it,
//! `false` hides it), the pipeline renders it natively and no Jellyfin
//! extraction is ever requested. Only when the pipeline does not expose it
//! (the stated-empty subtitle list, an unmatched track number/language, or
//! a refused command) does the pump start the bounded text fetch
//! (`player::uri::text_fetch`) and the app renderer draws it instead.
//! A PGS track is carried the same way, in bitmap form: the raw
//! `Stream.pgs` bytes install as a `player::uri::pgs` source and the pump
//! decodes due display sets through the existing bitmap renderer, so the play
//! stays on the TV pipeline (Dolby Vision / DTS:X intact) instead of handing
//! off to the feed for its demuxer. VobSub/DVB tracks remain the one case not
//! carried: the plan names them, this lane declines them with a dedicated
//! reason, and the feed's demuxer-drawn bitmap path shows them instead.
//!
//! An embedded pick made DURING a URI play is re-prepared in place by the pump
//! ([`check_embedded_hot_switch`]): the pick's own frozen facts ride the commit
//! (`TrackCommit::Subtitle.carried`), the pump starts the same worker fetch
//! (never a fetch on the frame thread) and installs that track when it lands, and any
//! failure stops the play into the one handoff — the feed demuxer is the only reader of
//! `desired_sub_idx`, so skipping the reinstall would lose the pick silently.

use nj_base::task::MainThread;
use nj_platform::tv::uri::diag::{ExpectationBasis, SoundOut, handoff_reason};
use nj_platform::tv::uri::{
    DefaultTransport, ExportedWindow, RuntimeReason, ServiceTrack, SinkExportedWindow,
    SubtitleTrackInfo, UriMedia,
};
use std::sync::atomic::Ordering::Relaxed;

use super::adapter::{PlayerAdapter, Session};
use super::shared::PlaybackState;
use super::uri::cues::{self, BitmapFormat, CueError, CueSource, JfStream, SubtitleSelection};
use super::uri::pgs;
use super::uri::preflight::{self, DvFacts, PreflightInput};
use super::uri::session::{
    SelectAudioError, SelectAudioOutcome, SessionState, UriEffect, UriSession,
};
use super::uri::text_fetch;
use super::uri::tracks::{self, ContainerTrack, TrackMapError};
use super::{SHARED, TX};

/// The production URI session: the worker (or unavailable) LS2 transport over the
/// sink-backed exported window. No new FFI — see `platform::tv::uri::window`.
pub(crate) type UriPlayback = UriSession<DefaultTransport, SinkExportedWindow>;

/// Which backend the live session is — a projection of the adapter's sum type for
/// the HUD badge, never a stored flag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // the HUD badge (blueprint §1.16) is the follow-up consumer
pub(crate) enum Which {
    Feed,
    Uri,
}

/// The `ServiceTrackView` the pure mapping reads (tracks.rs module doc: the six-line
/// impl belongs to whoever wires the two lanes together — here).
impl tracks::ServiceTrackView for ServiceTrack {
    fn index(&self) -> i64 {
        self.index
    }
    fn codec(&self) -> &str {
        &self.codec
    }
    fn channels(&self) -> u32 {
        self.channels
    }
    fn lang(&self) -> &str {
        &self.lang
    }
    fn pid(&self) -> Option<i64> {
        self.pid
    }
}

/// Glue state the URI pump owns beside the session, inside the adapter's `Uri` arm:
/// what the sum type cannot say and the session core does not track.
#[derive(Default)]
pub(crate) struct UriGlue {
    /// The startup audio choice has been settled (sent, already-selected, or the
    /// server default stands). Verification after a send is the session's.
    startup_audio_done: bool,
    /// A stop was requested BY THE GLUE (startup mapping refused, sidecar
    /// subtitle failed) so the release that follows is a handoff, not a user
    /// stop. The PRECISE typed reason rides here (a track-map decline keeps
    /// which of ambiguous / count-mismatch / no-match it was) — a coarse
    /// token fell back to `service-error` on the Info line. Consumed once.
    handoff_reason: Option<RuntimeReason>,
    /// The terminal `HandedOff` state was already surfaced as an outcome: the
    /// state persists in the session, so without this latch the pump would run
    /// the handoff (a reload) on every frame until the caller clears the slot.
    handoff_reported: bool,
    /// A seek this glue sent has not landed yet (its landing is the session's
    /// `seekDone` + first sample, observed as state returning to `Playing`).
    seek_in_flight: bool,
    /// The progress reporter's stop signal (its handle rides out with the scrobble
    /// worker on a real stop, exactly as the feed's does).
    report_stop: Option<std::sync::Arc<super::threads::ReportStop>>,
    report_th: Option<std::thread::JoinHandle<()>>,
    /// The TV pipeline is currently drawing a text subtitle itself
    /// (`selectTrack type=text` + `setSubtitleEnable true` sent and not since
    /// disabled): the track is `(pick sid, TV trackNum)`. While this stands
    /// no overlay source may draw — activation stopped them all.
    native_text_enabled: bool,
    native_text_track: Option<(i64, i64)>,
    /// The pick sid whose native command was refused (synchronously, or by a
    /// latched reply): its transport is the overlay fallback, and the native
    /// command is never retried for it (no per-frame loop, no spam).
    native_text_refused_sid: Option<i64>,
    /// When the pump first saw this text pick playing-but-undecided
    /// (`(sid, now_ms)`): a `sourceInfo` that never arrives must not strand
    /// the subtitle forever, so the decision times out into the fallback
    /// fetch after [`super::uri::session::PLAY_TIMEOUT_MS`].
    native_text_decision_since: Option<(i64, u64)>,
    // A PGS fetch in flight (pre-play or hot-switch) lives in `pgs`'s single
    // pending slot, not here: the pre-play fetch starts before any session —
    // and therefore before this glue — exists. The pump polls it per frame.
}

/// Whether a URI play's picture is on the panel plane: its exported window is
/// live once the session created it (after registration, before the load names
/// it). This is the bit `player::observe_video_plane` publishes into the machine
/// alongside the feed's `Stage::Streaming` (plan v6 E1) — a URI play whose window
/// is not up yet must not make the app surface transparent over black.
pub(crate) fn surface_bound<T: UriMedia, W: ExportedWindow>(u: &UriSession<T, W>) -> bool {
    u.window_live()
}

/// The engine a PARKED URI release still projects: `Uri` while the parked
/// session exists, `None` once it has been taken after its settle. Teardown
/// empties the live slot before the bus release confirms, but the parked
/// session's window is still live in that interval (destroyed only inside the
/// settle), so the badge must keep naming the TV player until the settle —
/// answering `None` for an empty slot took the badge away over a live
/// picture. Generic over the session's transport/window so the host tests
/// can drive it with the scripted fake; the production caller is
/// `PlayerAdapter::which`.
pub(crate) fn parked_which<T: UriMedia, W: ExportedWindow>(
    parked: Option<&UriSession<T, W>>,
) -> Option<Which> {
    parked.map(|_| Which::Uri)
}

/// Whether ANY URI session that still owns the panel has a live window: the
/// live session's, or a parked release's while its settle is still owed and
/// its window not yet destroyed. The opaque-surface bit follows the window,
/// not the slot it was emptied from. Generic for the same reason as
/// [`parked_which`]; the production caller is `PlayerAdapter::uri_surface_bound`.
pub(crate) fn uri_surface_bound<T: UriMedia, W: ExportedWindow>(
    live: Option<&UriSession<T, W>>,
    parked: Option<&UriSession<T, W>>,
) -> bool {
    live.is_some_and(surface_bound) || parked.is_some_and(surface_bound)
}

/// Process-monotonic milliseconds for every URI deadline: one clock for `begin`,
/// the pump's `poll`, pause/resume/seek sends and teardown drives, so a deadline
/// measured at send time is the one checked at poll time.
pub(crate) fn uri_now_ms() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
}

/// The part of a URL before any `?`/`#` — what the container extension is read from.
fn path_of(url: &str) -> &str {
    let end = url.find(['?', '#']).unwrap_or(url.len());
    &url[..end]
}

fn container_of(url: &str) -> String {
    preflight::container_extension(path_of(url))
}

/// `scheme://authority` of `url`, for the origin-trust classification. The rest of
/// the URL (path, and above all its credential query) never reaches a classifier.
fn origin_of(url: &str) -> String {
    match url.split("://").nth(1) {
        Some(rest) => {
            let authority = rest.split('/').next().unwrap_or_default();
            let scheme = url.split("://").next().unwrap_or_default();
            format!("{scheme}://{authority}")
        }
        None => String::new(),
    }
}

fn os_version() -> (u32, u32) {
    let info = nj_platform::tv::device::info();
    let minor = info
        .release
        .split('.')
        .nth(1)
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0);
    (info.major, minor)
}

/// The backend the next load should use. A decline is not an outcome — it is the
/// feed path, logged once in the closed diagnostic vocabulary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BackendChoice {
    Feed,
    Uri,
}

/// Why a URI play with a selected embedded subtitle declined to the feed at the
/// choice point (the engine logs it and falls through to the feed arm). Every
/// variant stays inside the closed runtime vocabulary — the wire token is
/// always `subtitle-unobtainable`; the variant is the distinction a test (and a
/// reader of the log's prose) can name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SubtitleDecline {
    /// No transportable facts: the session carries no embedded-subtitle snapshot
    /// for the current pick (`route::cur_sub` missing or stale), the server/ids
    /// cannot name the track, or the server's own delivery verdict refuses it.
    Unobtainable,
    /// The plan's format has no path to this lane's renderer (TTML, an unlisted
    /// codec, an `Hls` delivery).
    FormatUnsupported,
    /// A bitmap track this lane cannot draw (VobSub/DVB): planned by
    /// `cues::plan`, deliberately NOT carried — the feed's demuxer-decoded
    /// bitmap path draws those, so the play declines there instead of fetching
    /// pictures it cannot draw. (PGS is carried: see `player::uri::pgs`.) The
    /// dedicated reason this lane declines the bitmap cases it does not cover.
    BitmapUnsupported,
    /// The fetch (or its decode) failed. At the choice point (a spawn
    /// failure, or the synchronous seam) it is known BEFORE the session
    /// begins and the play never starts; discovered by the pump from a
    /// worker result after the play began, it stops the play into the one
    /// handoff to the feed at the current position — never a silent loss.
    FetchFailed,
}

impl SubtitleDecline {
    pub(crate) fn log_line(self) -> String {
        let why = match self {
            SubtitleDecline::Unobtainable => "selected subtitle unobtainable",
            SubtitleDecline::FormatUnsupported => "selected subtitle format unsupported",
            SubtitleDecline::BitmapUnsupported => {
                "selected bitmap subtitle not carried by the TV-player lane"
            }
            SubtitleDecline::FetchFailed => "selected subtitle fetch failed",
        };
        format!(
            "player: TV-player play declined to the feed, {why} ({})",
            RuntimeReason::SubtitleUnobtainable.wire()
        )
    }
}

/// Whether `codec` (the metadata projection's spelling) names a text track.
/// `cues::plan` classifies by codec first and consults `is_text` only for
/// spellings it does not name, so this list is the projection's own text set
/// (`metadata::Stream::sidecar_renderable`'s codecs, plus the bitmap names'
/// absence): an unlisted codec the server marks text arrives here with
/// `is_text` false and plans `FormatUnsupported` — a decline to the feed,
/// never a guessed conversion.
fn subtitle_is_text_codec(codec: &str) -> bool {
    matches!(
        codec.to_ascii_lowercase().as_str(),
        "ass" | "ssa" | "srt" | "subrip" | "vtt" | "webvtt" | "smi" | "sami"
    )
}

/// The Jellyfin GUID segment `segment` names, when it names one: 32 hex digits
/// after normalisation (`jf::ids::normalize` — dashed/upper-case spellings of a
/// GUID are the same id). A decimal ratingKey is all digits, normalises to
/// itself, and is a different length, so it never passes here.
fn guid_segment(segment: &str) -> Option<String> {
    let normalized = crate::jf::ids::normalize(segment);
    (normalized.len() == 32).then_some(normalized)
}

/// The item id the subtitle endpoint (`/Videos/{item}/…`) is built from: always
/// a Jellyfin GUID, never the session's decimal ratingKey.
///
/// Preference order: the GUID the play URL itself names (`/Videos/{guid}/…` —
/// a GUID in the URL wins over a decimal `cur_rk` every time); a decimal key in
/// either the URL segment or `cur_rk` resolved back through
/// `jf::ids::guid_of_key` (the only ratingKey→GUID map this process has — a key
/// it minted from a server answer resolves, an unminted one does not); a GUID
/// carried as `rk` itself (a synthetic/dev play). When none of those names a
/// GUID the answer is empty: `cues::plan` then declines
/// `ExternalUnavailable` and the play falls through to the feed, instead of
/// fetching `/Videos/{decimal}/…` — a path whose item segment is not a GUID
/// and which the server answers 404 (the measured defect: `cur_rk` is the
/// decimal key `jf::ids::rating_key` minted, `route/decision.rs` installs it
/// as such, and it was being used as the endpoint's `item_id` verbatim).
fn subtitle_item_id(url_item: &str, rk: &str) -> String {
    if let Some(guid) = guid_segment(url_item) {
        return guid;
    }
    if let Some(guid) = crate::jf::ids::guid_of_key(url_item) {
        return guid;
    }
    if let Some(guid) = crate::jf::ids::guid_of_key(rk) {
        return guid;
    }
    guid_segment(rk).unwrap_or_default()
}

/// The [`JfStream`] view of the session's selected embedded subtitle, for
/// `cues::plan` — built only from facts the session carries (its frozen
/// [`crate::route::cur_sub`] snapshot, checked against the current pick, the
/// item GUID [`subtitle_item_id`] resolves, the media source the play URL
/// names, and the negotiated subtitle delivery). `None` when no snapshot
/// names the current selection: the caller declines, because a codec guessed
/// here could fetch the wrong track.
///
/// The server's delivery verdict for this play is propagated, not forced: the
/// route carries it as [`crate::route::cur_sub_delivery`] (the
/// `MediaStream.DeliveryMethod`/`DeliveryUrl` answer `jf::playback` folded
/// into `SubtitleDelivery`), so a burned delivery plans as
/// `supports_external_stream: false` + `Encode` — `cues::plan`'s
/// `ServerRefused`, a decline before any fetch — and an external delivery
/// plans from the server's own path. Only `None` (direct play: the server
/// stated no method for this play, and neither `metadata::Stream` nor
/// `CarriedSubtitle` carries `SupportsExternalStream` — no field is invented
/// here to pretend otherwise) keeps the optimistic `true`: the pre-play fetch
/// below is then the verification, and a server that cannot extract the track
/// fails that fetch and the play declines to the feed, exactly as a
/// `ServerRefused` plan would have declined it before.
/// The full identity of the session's selected embedded subtitle as a PGS
/// source key (`pgs::SourceIdentity`): server + item + media source + stream
/// index + sid, from the same carried facts [`uri_subtitle_stream`] reads.
/// `None` exactly when that stream view is unavailable (no carried facts for
/// the pick) — the installed-for guard then simply never matches.
fn current_pgs_identity(ps: &crate::route::PlaybackSession) -> Option<pgs::SourceIdentity> {
    let sid = crate::route::cur_sub_sid(ps);
    if sid == 0 {
        return None;
    }
    let stream = uri_subtitle_stream(ps)?;
    Some(pgs::SourceIdentity {
        server: crate::route::cur_sid(ps),
        item: stream.item_id,
        media_source: stream.media_source_id,
        stream_index: stream.index,
        sid,
    })
}

/// Stop every embedded-subtitle source this lane may have armed for a pick:
/// the installed PGS overlay source (and its in-flight fetch) and any
/// in-flight embedded TEXT fetch. Every exit that changes or abandons the
/// pick — Off, a sidecar pick, a plan decline, a failed start, a terminal
/// pump state, teardown — goes through here, so neither a stale bitmap
/// source nor a late text result can outlive the pick that superseded it.
/// (The sidecar renderer's own selection is the pick path's to deselect;
/// this frees only the lane's pending/installed embedded sources.)
fn stop_embedded_subtitle_sources() {
    pgs::stop();
    text_fetch::cancel_pending();
}

/// Forget the native-text state without sending anything: the terminal and
/// teardown paths, where the pipeline is dying anyway and a
/// `setSubtitleEnable` could only be refused by a closing session.
fn clear_native_text_state(glue: &mut UriGlue) {
    glue.native_text_enabled = false;
    glue.native_text_track = None;
    glue.native_text_refused_sid = None;
    glue.native_text_decision_since = None;
}

/// Hide a natively drawn text subtitle (`setSubtitleEnable false` — measured
/// on the device to make it disappear), once: Off, a sidecar pick, a PGS
/// pick and the overlay fallback all pass through here before their own
/// source takes the screen. A no-op when nothing native is active, so the
/// per-frame pump can call it freely; the state clears on the attempt, so a
/// failed disable is logged once and never retried per frame either (the
/// next pick's own commands are unaffected: refusals are attributed to the
/// track they belonged to, and stale ones are ignored downstream).
fn disable_native_text<T: UriMedia, W: ExportedWindow>(
    u: &mut UriSession<T, W>,
    glue: &mut UriGlue,
    now_ms: u64,
) {
    if !glue.native_text_enabled {
        glue.native_text_track = None;
        return;
    }
    let sent = u.set_subtitle_enable(false, now_ms);
    glue.native_text_enabled = false;
    glue.native_text_track = None;
    match sent {
        Ok(()) => super::log("player: TV-player native text subtitle disabled"),
        Err(_) => {
            super::log("player: TV-player native text subtitle disable unavailable")
        }
    }
}

/// The ISO code for an English language name (`"Italian"` → `"it"`), for
/// the subtitle languages files commonly carry. `None` for a name outside
/// the table: the caller must not guess at it.
fn language_name_code(name: &str) -> Option<&'static str> {
    let key = name.trim().to_ascii_lowercase();
    Some(match key.as_str() {
        "english" => "en",
        "italian" => "it",
        "french" => "fr",
        "german" => "de",
        "spanish" => "es",
        "portuguese" => "pt",
        "dutch" => "nl",
        "russian" => "ru",
        "japanese" => "ja",
        "korean" => "ko",
        "chinese" => "zh",
        "arabic" => "ar",
        "hindi" => "hi",
        "turkish" => "tr",
        "polish" => "pl",
        "swedish" => "sv",
        "norwegian" => "no",
        "danish" => "da",
        "finnish" => "fi",
        "greek" => "el",
        "czech" => "cs",
        "hungarian" => "hu",
        "romanian" => "ro",
        "ukrainian" => "uk",
        "indonesian" => "id",
        "vietnamese" => "vi",
        "thai" => "th",
        "hebrew" => "he",
        "persian" => "fa",
        "bengali" => "bn",
        "tamil" => "ta",
        "telugu" => "te",
        "malayalam" => "ml",
        "marathi" => "mr",
        "urdu" => "ur",
        "bulgarian" => "bg",
        "croatian" => "hr",
        "serbian" => "sr",
        "slovak" => "sk",
        "slovenian" => "sl",
        "lithuanian" => "lt",
        "latvian" => "lv",
        "estonian" => "et",
        "catalan" => "ca",
        "basque" => "eu",
        "galician" => "gl",
        "welsh" => "cy",
        "irish" | "gaelic" => "ga",
        "icelandic" => "is",
        "albanian" => "sq",
        "macedonian" => "mk",
        "maltese" => "mt",
        "esperanto" => "eo",
        "latin" => "la",
        _ => return None,
    })
}

/// Do the carried language and one TV text track name the same language?
/// Codes compare through the one canonical keyer (`metadata::lang_matches`
/// folds `ita`/`it`/`eng`/`en` onto one key) — it does NOT fold English
/// names, so a track with no code is compared by its `languageName`
/// through [`language_name_code`], and a stated name that does not match
/// (or is not in the table) refuses the native match rather than waving
/// any codeless track through. An unknown language on BOTH of the TV
/// track's fields, or an unstated carried language, is not a mismatch.
fn native_text_lang_ok(carried_lang: &str, track: &SubtitleTrackInfo) -> bool {
    if carried_lang.trim().is_empty() {
        return true;
    }
    if !track.language.trim().is_empty() {
        if crate::metadata::lang_matches(carried_lang, &track.language) {
            return true;
        }
        // The carried tag itself may be an English name rather than a code.
        return match language_name_code(carried_lang) {
            Some(code) => crate::metadata::lang_matches(code, &track.language),
            None => false,
        };
    }
    let name = track.language_name.trim();
    if name.is_empty() {
        return true;
    }
    match language_name_code(name) {
        Some(code) => {
            crate::metadata::lang_matches(carried_lang, code)
                || match language_name_code(carried_lang) {
                    Some(carried_code) => crate::metadata::lang_matches(carried_code, code),
                    None => false,
                }
        }
        None => false,
    }
}

/// The TV `trackNum` for the current text pick, if the pipeline exposes it:
/// the pick's render ordinal (`player::desired_sub_idx`, the app's own
/// 0-based subtitle ordering — for the captured file `04a78e19…` the Italian
/// pick is ordinal 2 and the TV track is `trackNum` 2) naming a `text`
/// track whose language is compatible with the carried facts. `None` is a
/// mapping the glue must not guess at: the caller falls back to the fetch.
fn native_text_track_for<T: UriMedia, W: ExportedWindow>(
    u: &UriSession<T, W>,
    carried_lang: &str,
) -> Option<i64> {
    let desired = i64::from(super::desired_sub_idx());
    if desired < 0 {
        return None;
    }
    u.text_tracks()
        .iter()
        .find(|track| {
            track.track_num == desired
                && (track.track_type.is_empty()
                    || track.track_type.eq_ignore_ascii_case("text"))
                && native_text_lang_ok(carried_lang, track)
        })
        .map(|track| track.track_num)
}

/// What the pump decides for one embedded TEXT pick.
enum NativeTextDecision {
    /// The pipeline is drawing it (just activated, switched, or already was).
    Active,
    /// Not decidable yet: keep waiting (no fetch started, no command sent,
    /// nothing may draw under the new pick meanwhile).
    Wait,
    /// The app's own renderer draws it (fetch on a worker, as before).
    Fallback,
}

/// The native-vs-overlay decision for an embedded text pick, taken only
/// once the session is `Playing` and `sourceInfo` has answered (or the
/// wait for it timed out, or a native command was already refused for this
/// pick). Activation is deliberately gated on `Playing`: the
/// `selectTrack type=text` + `setSubtitleEnable true` pair was measured on
/// the device while playing, and sending it in `Loaded` before `play` is
/// unmeasured — the video starts, and the native subtitle follows in the
/// first playing frames. Every activation and every native-to-native
/// switch sends select-then-enable (the enable is idempotent, and a
/// switch must not depend on the pipeline retracking while already
/// enabled), exactly once per send, stops every overlay source, and
/// remembers the state in the glue so later frames send nothing. A
/// synchronous refusal marks this pick refused (so it is never retried),
/// cleans up with a disable when a select already went out, and decides
/// the fallback in the same frame.
fn decide_native_text<T: UriMedia, W: ExportedWindow>(
    u: &mut UriSession<T, W>,
    glue: &mut UriGlue,
    now_ms: u64,
    sid: i64,
    carried_lang: &str,
) -> NativeTextDecision {
    // Already drawing this pick: nothing to send in any state (a seek in
    // flight must not fall through to a fetch either).
    if glue.native_text_enabled
        && glue.native_text_track.is_some_and(|(track_sid, _)| track_sid == sid)
    {
        return NativeTextDecision::Active;
    }
    if u.is_closing() || u.state() != SessionState::Playing {
        return NativeTextDecision::Wait;
    }
    let refused = glue.native_text_refused_sid == Some(sid);
    if !refused && !u.source_info_seen() {
        let timed_out = match glue.native_text_decision_since {
            Some((since_sid, since_ms)) if since_sid == sid => {
                now_ms.saturating_sub(since_ms) >= super::uri::session::PLAY_TIMEOUT_MS
            }
            _ => {
                glue.native_text_decision_since = Some((sid, now_ms));
                false
            }
        };
        if !timed_out {
            return NativeTextDecision::Wait;
        }
    }
    glue.native_text_decision_since = None;
    let candidate = if refused {
        None
    } else {
        native_text_track_for(u, carried_lang)
    };
    let Some(track_num) = candidate else {
        return NativeTextDecision::Fallback;
    };
    let was_enabled = glue.native_text_enabled;
    if u.select_native_text(track_num, now_ms).is_err() {
        glue.native_text_refused_sid = Some(sid);
        super::log("player: TV-player native text subtitle unavailable, using overlay");
        if was_enabled {
            // The old native track may still be enabled on the pipeline:
            // hide it before the overlay takes the screen.
            let _ = u.set_subtitle_enable(false, now_ms);
            glue.native_text_enabled = false;
            glue.native_text_track = None;
        }
        return NativeTextDecision::Fallback;
    }
    // Select-then-enable on EVERY activation and native-to-native switch
    // (the device-measured order; the enable is idempotent and the switch
    // must not depend on the pipeline retracking while already enabled).
    match u.set_subtitle_enable(true, now_ms) {
        Ok(()) => {
            glue.native_text_enabled = true;
            glue.native_text_track = Some((sid, track_num));
            stop_embedded_subtitle_sources();
            super::sidecar::deselect();
            super::log(&format!(
                "player: TV-player native text subtitle selected index={track_num}"
            ));
            NativeTextDecision::Active
        }
        Err(_) => {
            // The select already went out: hide whatever it may have armed
            // (best effort, once) so the overlay cannot double the drawn
            // track, leave no enabled state behind, and fall back now.
            let _ = u.set_subtitle_enable(false, now_ms);
            glue.native_text_enabled = false;
            glue.native_text_track = None;
            glue.native_text_refused_sid = Some(sid);
            super::log("player: TV-player native text subtitle unavailable, using overlay");
            NativeTextDecision::Fallback
        }
    }
}

/// Answer a latched native-text refusal (taken from the session once per
/// pump frame, before anything else here runs): mark that pick refused so
/// the decision below falls back to the overlay in this frame, and hide any
/// native track the glue still believes is enabled. A refusal naming a
/// track other than the one now enabled belongs to a superseded select and
/// is ignored — the current native track stands.
fn handle_native_text_refusal<T: UriMedia, W: ExportedWindow>(
    ps: &crate::route::PlaybackSession,
    u: &mut UriSession<T, W>,
    glue: &mut UriGlue,
    now_ms: u64,
) {
    let Some((index, _code, _select)) = u.take_native_text_refusal() else {
        return;
    };
    if let (Some(refused), Some((_, current))) = (index, glue.native_text_track) {
        if refused != current {
            return;
        }
    }
    let refused_sid = glue
        .native_text_track
        .map(|(track_sid, _)| track_sid)
        .unwrap_or_else(|| crate::route::cur_sub_sid(ps));
    if refused_sid != 0 {
        glue.native_text_refused_sid = Some(refused_sid);
    }
    super::log("player: TV-player native text subtitle refused");
    if glue.native_text_enabled {
        let _ = u.set_subtitle_enable(false, now_ms);
        glue.native_text_enabled = false;
    }
    glue.native_text_track = None;
    glue.native_text_decision_since = None;
}

/// Start the worker fetch+decode for an embedded TEXT pick (pre-play or
/// hot-switch). The previous sources stop FIRST (this frame): under the new
/// pick's render ordinal neither the old PGS source nor the old text cues
/// may draw while the new file is in flight — the overlay simply pauses
/// (nothing installed) until the pump installs the worker's result. A
/// superseded text fetch's receiver is dropped by the new start (or by the
/// stop), so its late result can never install. `false` only when the
/// worker could not be spawned.
fn start_text_fetch<F: Fn(&str, &str) -> Option<Vec<u8>> + Send + 'static>(
    fetch: F,
    identity: text_fetch::TextIdentity,
) -> bool {
    super::sidecar::deselect();
    stop_embedded_subtitle_sources();
    text_fetch::start_pending(fetch, identity)
}

/// The [`text_fetch::TextIdentity`] for a planned text pick (`Ass`/`Srt`):
/// the carried stream facts plus the plan's server key and the codec the
/// fetch is asked in. Built only from facts the session carries — the same
/// facts [`current_pgs_identity`] reads, extended by the plan.
fn text_identity_for(
    ps: &crate::route::PlaybackSession,
    stream: &JfStream,
    sid: i64,
    key: String,
    codec: &str,
) -> text_fetch::TextIdentity {
    text_fetch::TextIdentity {
        server: crate::route::cur_sid(ps),
        item: stream.item_id.clone(),
        media_source: stream.media_source_id.clone(),
        stream_index: stream.index,
        sid,
        key,
        codec: codec.to_string(),
    }
}

/// The current pick as a text-fetch identity, or `None` when it is not a
/// fetchable text plan (Off, a sidecar, a bitmap plan, or no carried facts)
/// — the `current` a text poll is judged against, built by the same pure
/// planning the fetch start uses.
fn current_text_identity(
    ps: &crate::route::PlaybackSession,
) -> Option<text_fetch::TextIdentity> {
    let sid = crate::route::cur_sub_sid(ps);
    if sid == 0 || crate::route::subtitle_is_sidecar(ps) {
        // Off, or a sidecar pick: never mistake a sidecar for an embedded
        // text identity, even if carried facts for the same sid survive.
        return None;
    }
    let stream = uri_subtitle_stream(ps)?;
    let plan = cues::plan(
        std::slice::from_ref(&stream),
        SubtitleSelection::Stream(stream.index),
    )
    .ok()?;
    let (key, codec) = match &plan.source {
        CueSource::Ass { url } => (url.clone(), "ass"),
        CueSource::Srt { url } => (url.clone(), "srt"),
        _ => return None,
    };
    Some(text_identity_for(ps, &stream, sid, key, codec))
}

fn uri_subtitle_stream(ps: &crate::route::PlaybackSession) -> Option<JfStream> {
    let carried = crate::route::cur_sub(ps)?;
    if carried.sid != crate::route::cur_sub_sid(ps) {
        return None;
    }
    let url = crate::route::url(ps);
    // The item segment the play URL names, when it names one:
    // `/Videos/{item}/…`.
    let url_item = url
        .split("/Videos/")
        .nth(1)
        .and_then(|rest| rest.split('/').next())
        .unwrap_or_default();
    let rk = crate::route::cur_rk(ps);
    let (supports_external_stream, delivery_method, delivery_url) =
        match crate::route::cur_sub_delivery(ps) {
            Some(crate::catalog::SubtitleDelivery::Burned) => {
                (false, Some("Encode".to_string()), None)
            }
            Some(crate::catalog::SubtitleDelivery::External { path, .. }) => {
                (true, Some("External".to_string()), Some(path))
            }
            Some(crate::catalog::SubtitleDelivery::Embedded) => {
                (true, Some("Embed".to_string()), None)
            }
            None => (true, None, None),
        };
    Some(JfStream {
        index: carried.index,
        kind: "Subtitle".into(),
        codec: carried.codec.clone(),
        language: carried.lang,
        is_external: false,
        is_text: subtitle_is_text_codec(&carried.codec),
        supports_external_stream,
        delivery_method,
        delivery_url,
        item_id: subtitle_item_id(url_item, &rk),
        media_source_id: crate::jf::convert::media_source_id(&url)
            .unwrap_or_default()
            .to_string(),
    })
}

/// Plan the selected embedded subtitle BEFORE the URI play starts and start
/// its fetch on a worker for the app's own renderer (text:
/// `player::sidecar` — the same libass path that draws sidecars, sampling
/// the `SHARED.playpos_ns` clock the URI pump publishes; PGS:
/// `player::uri::pgs`): plan with `cues::plan` over the session's carried
/// facts (pure, on this thread), then fetch the planned server key through
/// the existing client ON THE WORKER (text via `jf::api::sidecar_subtitle`,
/// PGS via the raw `subtitle_stream_raw` fetch) with decode/parse beside
/// it. `Ok` means the play may begin with the fetch in flight — never a
/// frame-thread wait on a server extraction — and the pump installs the
/// result on a later frame, its failure declining into the one handoff at
/// the current position. `Err` is the engine's cue to fall through to the
/// feed arm, where the demuxer delivers the track — silent subtitle loss
/// is never acceptable (plan v2 §7).
///
/// No subtitle selected is `Ok` untouched (Off needs no cues). A selected
/// sidecar is drawn by this app from its own file, whose async fetch predates
/// this lane and keeps its behaviour — with one guard: a fetch already known
/// to have failed declines here (`FetchFailed`, the feed draws its failure
/// notice instead), and a fetch that fails *during* the URI play hands the
/// play off to the feed from the pump (see
/// `check_sidecar_subtitle_failure`) rather than vanishing silently.
pub(crate) fn prepare_uri_subtitles(ps: &crate::route::PlaybackSession) -> Result<(), SubtitleDecline> {
    // The fetch closure handed to a subtitle worker must own its server id
    // (it runs after this frame): capture the Copy handle, never the
    // session borrowing this frame.
    let server = crate::route::cur_sid(ps);
    prepare_uri_subtitles_async(
        ps,
        move |key, codec| fetch_planned_subtitle(server, key, codec),
        crate::ff::reset_pgs_decoder,
    )
}

/// [`prepare_uri_subtitles`] with the embedded track fetched
/// ASYNCHRONOUSLY: the plan, sidecar and decline paths are exactly
/// [`prepare_uri_subtitles_seamed`]'s, but a PGS plan starts the bounded
/// fetch+parse on a worker (the frame thread never waits on a server
/// extraction or a whole-film download — no dev watchdog trip, no frozen
/// UI) and returns `Ok` with the fetch in flight. The pump polls the pending
/// slots and installs on a later frame; a failure there declines into the
/// one handoff (`SubtitleUnobtainable`) at the current position, and
/// Off/stop cancels the flight. A spawn failure declines here, before play,
/// like a fetch failure. (Timeout unchanged: the PGS fetch rides its
/// bounded client timeout on its worker, so a slow server now costs one
/// handoff after that timeout, not a frozen frame.)
///
/// A TEXT plan starts nothing here: whether the TV pipeline draws the track
/// itself can only be known once `sourceInfo` answers after the load, and
/// asking Jellyfin to extract the track first (measured: ~40 min on a
/// 74 GB file, against a 15 s client timeout) would throw away exactly the
/// plays the pipeline renders natively. The plan above still runs here, so
/// every plan decline (burned, TTML/unsupported, no carried facts) falls
/// through to the feed before play exactly as before; a valid plan returns
/// `Ok` and the pump decides native-vs-fetch from `sourceInfo` (see
/// `decide_native_text`), starting the bounded text fetch only if the
/// pipeline does not expose the track.
pub(crate) fn prepare_uri_subtitles_async<F: Fn(&str, &str) -> Option<Vec<u8>> + Send + 'static>(
    ps: &crate::route::PlaybackSession,
    fetch: F,
    opener: pgs::DecoderOpener,
) -> Result<(), SubtitleDecline> {
    let sid = crate::route::cur_sub_sid(ps);
    if sid == 0 {
        stop_embedded_subtitle_sources();
        return Ok(());
    }
    if crate::route::subtitle_is_sidecar(ps) {
        stop_embedded_subtitle_sources();
        return if super::sidecar::selection_failed() {
            Err(SubtitleDecline::FetchFailed)
        } else {
            Ok(())
        };
    }
    let Some(stream) = uri_subtitle_stream(ps) else {
        stop_embedded_subtitle_sources();
        return Err(SubtitleDecline::Unobtainable);
    };
    let plan = match cues::plan(
        std::slice::from_ref(&stream),
        SubtitleSelection::Stream(stream.index),
    ) {
        Ok(plan) => plan,
        Err(e) => {
            stop_embedded_subtitle_sources();
            return Err(match e {
                CueError::FormatUnsupported => SubtitleDecline::FormatUnsupported,
                CueError::ExternalUnavailable | CueError::ServerRefused => {
                    SubtitleDecline::Unobtainable
                }
            });
        }
    };
    match plan.source {
        CueSource::Bitmap {
            url,
            format: BitmapFormat::Pgs,
        } => {
            let identity = pgs::SourceIdentity {
                server: crate::route::cur_sid(ps),
                item: stream.item_id.clone(),
                media_source: stream.media_source_id.clone(),
                stream_index: stream.index,
                sid,
            };
            super::sidecar::deselect();
            // No previous source may survive into this play's pending window:
            // stop first (the callers' teardowns already do, but the invariant
            // belongs to the install path itself).
            stop_embedded_subtitle_sources();
            if pgs::start_pending(fetch, opener, identity, url) {
                Ok(())
            } else {
                stop_embedded_subtitle_sources();
                Err(SubtitleDecline::FetchFailed)
            }
        }
        CueSource::Ass { .. } | CueSource::Srt { .. } => {
            // The plan is valid; the transport is the pump's to decide once
            // `sourceInfo` answers (native pipeline rendering when the TV
            // exposes the track, the bounded fetch otherwise). Nothing is
            // fetched here, and no previous embedded source survives into
            // the undecided window.
            stop_embedded_subtitle_sources();
            super::sidecar::deselect();
            Ok(())
        }
        CueSource::Bitmap { .. } => {
            stop_embedded_subtitle_sources();
            Err(SubtitleDecline::BitmapUnsupported)
        }
        // `cues::plan` never plans the local demux (that needs the explicit
        // flag this lane does not take); if one ever appears, decline.
        CueSource::LocalDemux { .. } => {
            stop_embedded_subtitle_sources();
            Err(SubtitleDecline::Unobtainable)
        }
    }
}

/// The production fetch behind [`prepare_uri_subtitles`] /
/// [`check_embedded_hot_switch`]: a PGS plan rides the RAW fetch (the `.pgs`
/// key verbatim, dedicated cap — a `.pgs` rewritten to `.srt` is a server
/// error), every text plan rides the existing text sidecar fetch.
fn fetch_planned_subtitle(
    server: crate::catalog::ServerId,
    key: &str,
    codec: &str,
) -> Option<Vec<u8>> {
    let client = crate::catalog::client_for(server)?;
    if codec.eq_ignore_ascii_case("pgs") {
        // Bounded (cap in flight + finite total timeout, see
        // `subtitle_stream_raw`) and labelled: callers run this on a worker
        // (pre-play and hot-switch alike), where the guard is inert but
        // harmless, and any residual inline caller is a deliberate exception
        // rather than an unlabelled frame-thread block.
        let _blocked = nj_base::task::allow_blocking(const {
            &nj_base::task::BlockingLabel::new("URI PGS subtitle fetch")
        });
        client.subtitle_stream_raw(key, codec)
    } else {
        // Same labelling as the PGS arm: production callers run this only on
        // the text-fetch worker (see `text_fetch::start_pending`), where the
        // guard is inert but harmless, and any residual inline caller is a
        // deliberate exception rather than an unlabelled frame-thread block.
        // The client's existing timeout is unchanged: on the worker a slow
        // server extraction ends in `None` there, never in a frozen frame.
        let _blocked = nj_base::task::allow_blocking(const {
            &nj_base::task::BlockingLabel::new("URI text subtitle fetch")
        });
        client.sidecar_subtitle(key, codec)
    }
}

/// [`prepare_uri_subtitles`] over an injected fetch, SYNCHRONOUSLY — the seam
/// its host tests drive (the production fetch is the catalog client's
/// subtitle GET, run on a worker by the async prepare). Production itself
/// uses only the async prepare; this synchronous seam remains for tests.
#[allow(dead_code)]
pub(crate) fn prepare_uri_subtitles_with<F: Fn(&str, &str) -> Option<Vec<u8>>>(
    ps: &crate::route::PlaybackSession,
    fetch: F,
) -> Result<(), SubtitleDecline> {
    prepare_uri_subtitles_seamed(ps, fetch, crate::ff::reset_pgs_decoder)
}

/// [`prepare_uri_subtitles_with`] over an injected PGS decoder opener too —
/// the seam that lets host tests install a PGS source without libavcodec
/// (and lets one test make the decoder unavailable and watch the decline).
#[allow(dead_code)] // the synchronous seam: host tests only (see above)
pub(crate) fn prepare_uri_subtitles_seamed<F: Fn(&str, &str) -> Option<Vec<u8>>>(
    ps: &crate::route::PlaybackSession,
    fetch: F,
    opener: pgs::DecoderOpener,
) -> Result<(), SubtitleDecline> {
    let sid = crate::route::cur_sub_sid(ps);
    if sid == 0 {
        // Off needs no cues — and any PGS source a previous pick installed is
        // freed here, so its bitmaps/decoder cannot outlive the pick.
        stop_embedded_subtitle_sources();
        return Ok(());
    }
    if crate::route::subtitle_is_sidecar(ps) {
        stop_embedded_subtitle_sources();
        return if super::sidecar::selection_failed() {
            Err(SubtitleDecline::FetchFailed)
        } else {
            Ok(())
        };
    }
    // Every non-PGS outcome below stops a previously installed PGS source:
    // this prepare call is the one place a pick becomes the screen's track,
    // and no exit from it may leave the old track's overlay armed (24+ MB
    // held, and `advance` would decode it under the NEW pick's ordinal).
    let Some(stream) = uri_subtitle_stream(ps) else {
        stop_embedded_subtitle_sources();
        return Err(SubtitleDecline::Unobtainable);
    };
    let selection = SubtitleSelection::Stream(stream.index);
    let plan = cues::plan(std::slice::from_ref(&stream), selection).map_err(|e| match e {
        CueError::FormatUnsupported => SubtitleDecline::FormatUnsupported,
        CueError::ExternalUnavailable | CueError::ServerRefused => SubtitleDecline::Unobtainable,
    });
    let plan = match plan {
        Ok(plan) => plan,
        Err(decline) => {
            stop_embedded_subtitle_sources();
            return Err(decline);
        }
    };
    let (key, codec) = match &plan.source {
        CueSource::Ass { url } => (url.clone(), "ass"),
        CueSource::Srt { url } => (url.clone(), "srt"),
        CueSource::Bitmap {
            url,
            format: BitmapFormat::Pgs,
        } => {
            // PGS is carried in place (no handoff): fetch the raw `.pgs`
            // stream through the same injected seam, parse/index it and make
            // it the active overlay source — the pump decodes it from here.
            // A failed fetch or an unparseable stream declines exactly like a
            // text fetch failure (the feed draws the track); the key itself
            // never reaches a log line.
            let identity = pgs::SourceIdentity {
                server: crate::route::cur_sid(ps),
                item: stream.item_id.clone(),
                media_source: stream.media_source_id.clone(),
                stream_index: stream.index,
                sid,
            };
            let installed = fetch(url, "pgs")
                .filter(|b| !b.is_empty())
                .and_then(|bytes| {
                    super::sidecar::deselect();
                    pgs::install_with(bytes, identity, opener).ok()
                });
            return match installed {
                Some(count) => {
                    // A synchronous PGS install supersedes any text fetch
                    // still in flight for an older pick.
                    text_fetch::cancel_pending();
                    super::log(&format!(
                        "player: TV-player PGS subtitle installed, {count} display sets"
                    ));
                    Ok(())
                }
                None => {
                    stop_embedded_subtitle_sources();
                    Err(SubtitleDecline::FetchFailed)
                }
            };
        }
        CueSource::Bitmap { .. } => {
            stop_embedded_subtitle_sources();
            return Err(SubtitleDecline::BitmapUnsupported);
        }
        // `cues::plan` never plans the local demux (that needs the explicit
        // flag this lane does not take); if one ever appears, decline.
        CueSource::LocalDemux { .. } => {
            stop_embedded_subtitle_sources();
            return Err(SubtitleDecline::Unobtainable);
        }
    };
    let Some(bytes) = fetch(&key, codec).filter(|b| !b.is_empty()) else {
        stop_embedded_subtitle_sources();
        return Err(SubtitleDecline::FetchFailed);
    };
    if !super::sidecar::install_fetched(crate::route::cur_sid(ps), sid, key, codec.to_string(), bytes) {
        stop_embedded_subtitle_sources();
        return Err(SubtitleDecline::FetchFailed);
    }
    // A text track now owns the screen: any PGS source from an earlier pick
    // stops here, so its advance can never push bitmaps under a text cue.
    stop_embedded_subtitle_sources();
    Ok(())
}

/// Compose the preflight facts from the route session. `os_major`/`os_minor` are
/// parameters so the composition is testable without a television (the production
/// caller passes the boot probe's answer via [`os_version`]).
///
/// Two facts are conservative by necessity: the certificate standing of an HTTPS
/// origin is not carried on the session, so HTTPS is classified untrusted (the TV
/// fetch cannot be told to trust a self-signed origin — and cannot be told this
/// one is public, either); and playback rate has no feature in this app, so it is
/// always 1× here (the gate still runs, against the day that changes).
pub(crate) fn uri_preflight_input(
    ps: &crate::route::PlaybackSession,
    url: &str,
    os_major: u32,
    os_minor: u32,
) -> PreflightInput {
    let dv = crate::route::stream_dovi(ps);
    PreflightInput {
        opt_in: crate::route::uri_frozen_on(ps),
        direct_play_original: !crate::route::is_transcoding(ps),
        container: container_of(url),
        rate_is_one: true,
        audio_enhancement_on: !crate::route::applied_audio_enhancements(ps).is_none(),
        video_codec_tv_decodable: match super::engine::LoadVideo::of_stream(&crate::route::stream_vcodec(ps)) {
            Some(lv) => !super::engine::load_video_refused(lv, &crate::route::attempt_caps(ps)),
            None => false,
        },
        origin_tv_trusted: preflight::classify_origin_trusted(&origin_of(url), false),
        // Diagnostic only, never a gate (owner decision): this lane gathers no
        // fresh DTS-support facts at route time, so it honestly reports Unknown.
        dts_support: preflight::DtsSupport::Unknown,
        dolby_vision: dv.present.then_some(DvFacts {
            profile7_convertible: dv.converts_to_p81(),
        }),
        // The frozen DV policy (see `route::dv_frozen_tv_player`): the one choice that
        // turns the Profile 7 arm of the DV gate from a wall into a policy.
        dv_tv_player: crate::route::dv_frozen_tv_player(ps),
        os_major,
        os_minor,
    }
}

/// The single choice point: called from `start_bufferfeed_inner` after URL
/// resolution and before any payload exists, so every load (play, reload,
/// handoff reload, audio switch) passes it exactly once. A spent handoff, a
/// preview, or any preflight decline goes to the feed. The Dolby Vision gate
/// inside preflight is a policy here, not a wall: a Profile 7 file declines to
/// the feed under the frozen app-player policy and is offered to the TV's
/// player (as HDR10, named on the Info line) under the TV-player one.
pub(crate) fn choose_backend(ps: &crate::route::PlaybackSession) -> BackendChoice {
    let (os_major, os_minor) = os_version();
    choose_backend_at_os(ps, os_major, os_minor)
}

/// [`choose_backend`] over a stated OS version — the composition's other facts are
/// already parameters ([`uri_preflight_input`]), so the choice is gradeable without
/// a television; the production caller passes the boot probe's answer via
/// [`os_version`].
pub(crate) fn choose_backend_at_os(
    ps: &crate::route::PlaybackSession,
    os_major: u32,
    os_minor: u32,
) -> BackendChoice {
    if super::uri::session::uri_quarantined() {
        // Sealed for the process (a bus release never proved itself): the
        // session would refuse at `begin`, but installing it first would
        // start a reporter and a spurious handoff around a dead play. The
        // choice point is where quarantine is honoured — straight to feed,
        // with the T1 decline line.
        super::log(
            &nj_platform::tv::uri::diag::UriDiag::Declined {
                reason: nj_platform::tv::uri::diag::GateReason::Quarantined,
            }
            .serialize(),
        );
        return BackendChoice::Feed;
    }
    if crate::route::preview_request(ps) || crate::route::uri_spent(ps) {
        return BackendChoice::Feed;
    }
    let url = crate::route::url(ps);
    if url.is_empty() {
        return BackendChoice::Feed;
    }
    let input = uri_preflight_input(ps, &url, os_major, os_minor);
    match preflight::check(&input) {
        Err(decline) => {
            // Opt-in off is invisible by design: a play with the switch off behaves
            // exactly as it did before the feature existed — no `uri:` line at all.
            if !matches!(decline, preflight::Decline::NotOptedIn) {
                super::log(&decline.log_line());
            }
            BackendChoice::Feed
        }
        // A selected embedded subtitle is NOT a decline here any more: it is
        // obtained before the play by `prepare_uri_subtitles`, which the engine
        // runs at this choice point and whose failure falls through to the feed.
        Ok(()) => BackendChoice::Uri,
    }
}

/// The T15 expectation basis for one play, from the two facts measured at play
/// start: the dts_restore patch marker and the set's current sound output.
/// `edid_dts` stays false — no measured EDID signal exists, and the serializer
/// prints `edid=n` until one does; an unmeasured `y` must never be claimed.
pub(crate) fn expectation_basis_for(out_label: &str, patch: bool) -> ExpectationBasis {
    let out = if out_label.is_empty() || out_label == "unknown" {
        SoundOut::Unknown
    } else if out_label.starts_with("external_arc") {
        SoundOut::Earc
    } else if out_label.starts_with("external_optical") {
        SoundOut::Optical
    } else {
        SoundOut::Tv
    };
    ExpectationBasis {
        patch,
        edid_dts: false,
        out,
    }
}

/// [`expectation_basis_for`] over the live facts: the patch marker the boot
/// probe detected and the sound output as last read by the port.
fn expectation_basis() -> ExpectationBasis {
    expectation_basis_for(
        nj_platform::devcaps::sound_output::latest().label(),
        nj_platform::devcaps::dts_restore_detected(),
    )
}

/// Publish the coded raster this URI play's subtitle renderer needs, from the facts the
/// route actually measured ([`crate::route::source_raster`]): a URI play is direct play
/// of the source file, so that raster is the one the feed demuxer would have published
/// (`ff.rs` is the only other publisher, and a URI play has no demuxer). Called at play
/// start ([`start_uri_inner`]), before any authored-ASS cue is placed: without it the
/// raster stayed (0, 0) and the ASS surface degraded its viewport to full-frame 16:9, so
/// on a 2.39:1 film every cue landed outside the picture, in the black band.
///
/// When the route measured no raster this publishes NOTHING — (0, 0) stands and that
/// degradation remains; inventing a size would be worse.
/// TODO(uri-raster): the fact that covers the (0, 0)-route case is the service's
/// `videoInfo` {width, height} event, which the session core already receives (it places
/// the window from it) but does not surface to this glue; forwarding it to
/// `SHARED.publish_video_raster` is the follow-up for such plays.
pub(crate) fn publish_uri_video_raster(ps: &crate::route::PlaybackSession) {
    let (w, h) = crate::route::source_raster(ps);
    if w > 0 && h > 0 {
        SHARED.publish_video_raster(w, h);
    }
}

/// Start a URI play in place of the feed load. The caller (`start_bufferfeed_inner`)
/// has already prepared the route transaction; this claims the attempt exactly as
/// the feed arm does, consumes a resume armed by `resume_at` as the startup seek,
/// starts the normal timeline reporter under the same lease, and installs the
/// session. No native-session/clock guards: there is no Starfish object and no
/// native epoch — the late-callback fence is the session clock's epoch and the
/// transport's release, both core-owned.
pub(crate) fn start_uri_inner(
    ps: &mut crate::route::PlaybackSession,
    pa: &mut PlayerAdapter,
    route_start: crate::route::RouteStartTransaction,
) -> Result<crate::route::RouteStartAttempt, crate::route::RouteStartResult> {
    // A failed start must free what `prepare_uri_subtitles` armed for this
    // play — a PGS source it installed, or an embedded fetch it started:
    // there is no session to tear down afterwards, so without this the raw
    // stream/decoder/bitmaps (or the fetch's late result) would outlive the
    // refused start.
    if pa.is_live() {
        // The tracked start already refuses a second live session; this is the same
        // rule at the install point — overwriting would drop a live session.
        super::log("start_bufferfeed: URI start refused, a session is already live");
        stop_embedded_subtitle_sources();
        return Err(crate::route::RouteStartResult::StartFailed);
    }
    let url = crate::route::url(ps);
    if url.is_empty() {
        stop_embedded_subtitle_sources();
        return Err(crate::route::RouteStartResult::NoRoute);
    }
    let Some(attempt) = crate::route::claim_route_start_attempt(route_start) else {
        super::log("start_bufferfeed: prepared route lost before URI construction");
        stop_embedded_subtitle_sources();
        return Err(crate::route::RouteStartResult::StartFailed);
    };
    // A resume armed for the feed (`arm_seek` via `resume_at`) is this play's
    // startup seek. Consumed exactly once: the arm is cleared so the feed arm of a
    // later reload never mistakes it for its own.
    let armed = SHARED.seek_to_ns.load(Relaxed);
    let resume_ms = if armed >= 0 {
        SHARED.seek_to_ns.store(-1, Relaxed);
        Some((armed / 1_000_000) as u64)
    } else {
        None
    };
    let container = container_of(&url);
    let video = crate::route::stream_vcodec(ps);
    let mut session = UriSession::new(DefaultTransport::default(), SinkExportedWindow::new());
    // `desired_audio` is None: the SERVICE index of the viewer's track does not
    // exist until `audioInfo` arrives after the load. The pump settles it through
    // the session's verified select path (`settle_startup_audio`); a mapping that
    // cannot be forced stops the play into its one handoff.
    // Track COUNTS are 0 for the same reason (no stream list rides the session) —
    // they feed only the T2 open diagnostic anchor, never a decision. The T15
    // expectation basis, by contrast, is gathered here from facts that exist at
    // play start (without it the session can never emit T15): the session
    // stamps it once, immediately after the audio selection confirms.
    session.begin(
        url,
        &nj_base::paths::app_id(),
        None,
        resume_ms,
        crate::route::runtime_ns(ps),
        &container,
        &video,
        0,
        0,
        Some(expectation_basis()),
        uri_now_ms(),
    );
    // Arm the startup handshake: the session's own poll runs before this
    // glue's settle between polls, so without it the `loadCompleted` poll
    // sent `play` before the mapping below ever ran. The settle closes it in
    // every outcome (`mark_startup_audio_settled`); a sent selection still
    // gates `play` through the session's `pending_select`.
    session.require_startup_audio_settle();
    // The coded raster for this play's subtitle placement, from the route's measured
    // source raster (see `publish_uri_video_raster`); published before the session is
    // installed so no cue can be placed against the (0, 0) fallback.
    publish_uri_video_raster(ps);
    let mut glue = UriGlue::default();
    if let Some(lease) = crate::route::begin_timeline_reporting(ps) {
        let stop = super::threads::ReportStop::new();
        glue.report_stop = Some(stop.clone());
        glue.report_th = nj_base::task::spawn("timeline", move || {
            super::threads::timeline_thread(lease, stop)
        });
    }
    pa.install_session(Session::Uri {
        attempt,
        session,
        glue,
    });
    // The load thread publishes this for the feed; a URI start has no load thread,
    // so publish it here — `drain_route_start_results` in the pump settles the
    // attempt to Stable exactly as the feed's is settled.
    crate::route::publish_route_start_result(attempt, crate::route::RouteStartResult::Started);
    TX.started.store(true, Relaxed);
    Ok(attempt)
}

/// What one URI pump frame produced. `HandedOff` carries the handoff itself: the
/// caller (which owns the adapter again once the borrows end) runs it.
pub(crate) enum UriPumpOutcome {
    Live,
    Ended,
    HandedOff {
        position_ms: Option<u64>,
        /// The precise typed reason: the glue's own for a stop-shaped handoff
        /// (which emits no T13), the session effect's mapped reason otherwise.
        reason: RuntimeReason,
    },
}

/// The position the feed resumes from after a handoff. The session's own
/// `HandedOff` effect (latched at the failure, carried by this frame's `poll`)
/// is authoritative; a stop-shaped handoff has no such effect (the terminal is
/// `Released`, not `HandedOff`), so its position is read off the session:
/// confirmed − backoff with a sample, else the pending/startup seek target —
/// never a bare 0 for a play that armed a resume and refused before its first
/// sample. See [`UriSession::handoff_position_ms`].
fn handoff_position<T: UriMedia, W: ExportedWindow>(
    u: &UriSession<T, W>,
    effect_position: Option<u64>,
) -> Option<u64> {
    effect_position.or_else(|| u.handoff_position_ms())
}

/// One frame of a URI play: poll the session, publish both clock readings, consume
/// the seek mailbox, settle the startup audio choice, service a native-audio
/// route claim, and publish the derived state — the same facts the feed pump
/// publishes, from the URI clock. Feed-only arms (watchdogs, DV landing, claim
/// holds, ABR) are never reached from here.
pub(crate) fn uri_pump<T: UriMedia, W: ExportedWindow>(
    ps: &mut crate::route::PlaybackSession,
    u: &mut UriSession<T, W>,
    glue: &mut UriGlue,
    mt: &MainThread,
    now_ms: u64,
) -> UriPumpOutcome {
    crate::route::drain_route_start_results(ps);
    // The session's effects are read for exactly one thing: the `HandedOff`
    // effect's latched resume position (discarding it was how a pre-play refusal
    // reached the feed at 0 — the effect is the only place the failure-time
    // answer survives to this frame). `PrepareFeed` demux pre-opening remains a
    // follow-up lane, and the exact handoff reason stays in the diag vocabulary;
    // this pump carries only the position.
    let effects = u.poll(now_ms, mt);
    let effect_position = effects
        .iter()
        .find_map(|e| match e {
            UriEffect::HandedOff { position_ms, .. } => Some(*position_ms),
            _ => None,
        })
        .flatten();
    // The session effect's internal reason token, mapped onto the closed
    // runtime table the same way the T13 line mapped it — the precise reason
    // a session-shaped handoff carries when no fresh latch is read instead.
    let effect_reason = effects.iter().find_map(|e| match e {
        UriEffect::HandedOff { reason, .. } => Some(handoff_reason(reason)),
        _ => None,
    });
    // The display clock (interpolated, frozen on pause/buffer/seek) is what the
    // HUD and the subtitle renderer read; the confirmed sample is what Jellyfin is
    // reported. Two fields, two writers' contracts (plan v5 D2) — never crossed.
    if let Some(ns) = u.clock_mut().display_ns(now_ms) {
        SHARED.playpos_ns.store(ns, Relaxed);
    }
    if let Some(ns) = u.clock().confirmed_ns() {
        SHARED.report_pos_ns.store(ns, Relaxed);
    }
    match u.state() {
        SessionState::Ended => {
            stop_embedded_subtitle_sources();
            clear_native_text_state(glue);
            return UriPumpOutcome::Ended;
        }
        SessionState::HandedOff => {
            if glue.handoff_reported {
                return UriPumpOutcome::Ended;
            }
            glue.handoff_reported = true;
            stop_embedded_subtitle_sources();
            clear_native_text_state(glue);
            return UriPumpOutcome::HandedOff {
                position_ms: handoff_position(u, effect_position),
                reason: effect_reason.unwrap_or(RuntimeReason::ServiceError),
            };
        }
        SessionState::Released => {
            stop_embedded_subtitle_sources();
            clear_native_text_state(glue);
            return match glue.handoff_reason.take() {
                Some(reason) => UriPumpOutcome::HandedOff {
                    position_ms: handoff_position(u, effect_position),
                    reason,
                },
                None => UriPumpOutcome::Ended,
            };
        }
        _ => {}
    }
    // Closing: a terminal is pending (the release may still be in flight
    // while the state still reads live) or a stop-shaped handoff is already
    // decided. The glue must not act on a closing session — no claims, no
    // seeks, no second settle — only the state publication below.
    if u.is_closing() || glue.handoff_reason.is_some() {
        publish_state(u);
        return UriPumpOutcome::Live;
    }
    service_route_claim(ps, u, now_ms);
    consume_seek(u, glue, now_ms);
    settle_startup_audio(ps, u, glue, now_ms);
    check_sidecar_subtitle_failure(ps, u, glue, now_ms);
    check_embedded_hot_switch(ps, u, glue, now_ms);
    // The PGS overlay's per-frame step: decode whatever display sets are due
    // at the playhead the pump just published, for the selected render
    // ordinal only. Off decodes nothing (and the hot-switch check above has
    // already freed the source); a seek landing repositions inside `advance`.
    if super::desired_sub_idx() >= 0 {
        pgs::advance(SHARED.playpos_ns.load(Relaxed));
    }
    publish_state(u);
    UriPumpOutcome::Live
}

fn publish_state<T: UriMedia, W: ExportedWindow>(u: &UriSession<T, W>) {
    let s = match u.state() {
        SessionState::Playing | SessionState::Ended | SessionState::HandedOff => {
            PlaybackState::Playing
        }
        SessionState::Seeking => PlaybackState::Seeking,
        SessionState::Released => PlaybackState::Idle,
        _ => {
            if super::seen_frame() {
                PlaybackState::Buffering
            } else {
                PlaybackState::Connecting
            }
        }
    };
    super::pump::set_state(s);
}

/// Consume the shared seek mailbox (`request_seek`'s contract) once: while a
/// startup or a pause holds the play, the mailbox stays armed and is consumed when
/// the play can take it; a refusal abandons the spinner instead of stranding it
/// (the documented feed bug this mirrors). The landing is the session's — this
/// glue only observes it to report now.
fn consume_seek<T: UriMedia, W: ExportedWindow>(u: &mut UriSession<T, W>, glue: &mut UriGlue, now_ms: u64) {
    if glue.seek_in_flight
        && u.state() == SessionState::Playing
        && !u.clock().awaiting_anchor()
    {
        glue.seek_in_flight = false;
        // The PGS overlay repositions at THIS landing (not at the send): its
        // target was recorded by `on_seek`, and the frozen frame kept its cue
        // for the whole flight.
        pgs::on_seek_landed();
        // The landing commits the user's seek in the route epoch too (as the
        // feed pump does at the same point): without it a claim after a
        // handoff could still adopt this seek's stale target.
        crate::route::commit_user_seek();
        super::report_now();
    }
    let target_ns = TX.seek_to_ns.load(Relaxed);
    if target_ns < 0 || glue.seek_in_flight {
        return;
    }
    if u.state() != SessionState::Playing || u.is_paused() {
        return;
    }
    match u.seek((target_ns / 1_000_000) as u64, now_ms) {
        Ok(()) => {
            TX.seek_to_ns.store(-1, Relaxed);
            glue.seek_in_flight = true;
            // The PGS overlay repositions when the service clock lands at this
            // target (its own jump detection is the backstop if they differ).
            pgs::on_seek((target_ns / 1_000_000) as u64);
        }
        Err(_) => {
            TX.seek_to_ns.store(-1, Relaxed);
            super::abandon_seek();
        }
    }
}

/// The startup audio choice, settled once `audioInfo` (and `sourceInfo`'s track
/// list) has arrived: map the carried container ordinal to a service index and
/// let the session's verified select path apply it. A mapping that cannot be
/// forced (duplicates, count mismatch) stops the play into its one handoff — the
/// viewer hears the wrong track or the feed, never a guess. The decline settles
/// the choice too (`startup_audio_done`), so the stop it sends is never
/// re-derived — one T6 decline, one stop — on every poll until the release
/// lands. Every concluded outcome also closes the session's startup
/// handshake (`mark_startup_audio_settled`): `play` waits on it inside the
/// session's poll, which runs before this settle between polls — without
/// the handshake the `loadCompleted` poll sent `play` first.
fn settle_startup_audio<T: UriMedia, W: ExportedWindow>(
    ps: &crate::route::PlaybackSession,
    u: &mut UriSession<T, W>,
    glue: &mut UriGlue,
    now_ms: u64,
) {
    if glue.startup_audio_done {
        return;
    }
    if u.is_closing() || glue.handoff_reason.is_some() {
        // The play is already stopping (or a stop-shaped handoff decided):
        // never re-derive the settle — one decline, one stop per attempt.
        return;
    }
    if !matches!(
        u.state(),
        SessionState::Loaded | SessionState::Mapped | SessionState::Selected | SessionState::Playing
    ) {
        return;
    }
    if u.tracks().is_empty() {
        // No `audioInfo` yet: the session's own deadline owns that wait.
        return;
    }
    // A user switch staged before this settles wins over the carried pick: its
    // ordinal is already in the shared mailbox the feed stages through.
    let staged = i64::from(SHARED.desired_audio_idx.load(Relaxed));
    let ordinal = if staged >= 0 { staged } else { crate::route::cur_audio_ordinal(ps) };
    if ordinal < 0 {
        // Server default: whatever the service selected stands — no mapping
        // to do, so the startup handshake closes even if `sourceInfo` never
        // arrives (the `audioInfo` list, or its source-expanded form, is all
        // a default play needs). The glue stays open until `sourceInfo` has
        // landed, so a pick staged later in the startup window still maps.
        u.mark_startup_audio_settled();
        if !u.source_tracks().is_empty() {
            glue.startup_audio_done = true;
        }
        return;
    }
    if u.source_tracks().is_empty() {
        // A carried pick cannot map without the `sourceInfo` list: wait. The
        // session's awaiting-startup deadline (`PLAY_TIMEOUT_MS` from
        // loaded) bounds the wait — a `play-timeout` handoff, never a hang
        // and never an unmapped default-track play.
        return;
    }
    match switch_audio_uri(ps, u, ordinal, now_ms) {
        Ok(_) => {
            // Sent (verification is the session's — a mismatch fails there into
            // the handoff), already selected, or same-descriptor kept: settled.
            // A sent selection still gates `play` via the session's
            // `pending_select`; closing the handshake here only releases the
            // startup gate the `play` was waiting on behind it.
            glue.startup_audio_done = true;
            u.mark_startup_audio_settled();
        }
        Err(e) => {
            // Settled, declined — before the stop below: never re-run the
            // settle for this attempt. Without this the stop left the session
            // in a state this function re-entered every poll, re-emitting the
            // T6 decline (and this line) until the release settled.
            glue.startup_audio_done = true;
            u.mark_startup_audio_settled();
            super::log(&format!(
                "player: TV-player audio track mapping declined ({})",
                e.as_log_reason().wire()
            ));
            if glue.handoff_reason.is_none() {
                // The precise reason, not a coarse "track-map": the Info line
                // must say ambiguous / count-mismatch / no-match, as T6 did.
                glue.handoff_reason = Some(e.as_runtime_reason());
                u.stop(now_ms);
            }
        }
    }
}

/// If the selected subtitle is a sidecar whose async fetch has failed during
/// this URI play, hand the play off to the feed: on the feed the failure is
/// the app's familiar on-screen notice (and a repick refetches), while on URI
/// it would simply never appear — a picked subtitle silently showing nothing
/// is indistinguishable from a quiet film. The stop-shaped handoff (the
/// glue's `handoff_reason`, consumed when the release settles) carries the
/// closed `subtitle-unobtainable` reason; no second stop is issued once one
/// is already pending.
fn check_sidecar_subtitle_failure<T: UriMedia, W: ExportedWindow>(
    ps: &crate::route::PlaybackSession,
    u: &mut UriSession<T, W>,
    glue: &mut UriGlue,
    now_ms: u64,
) {
    if glue.handoff_reason.is_some() {
        return;
    }
    if !crate::route::subtitle_is_sidecar(ps) || !super::sidecar::selection_failed() {
        return;
    }
    super::log(&format!(
        "player: TV-player play handed off to the feed, selected sidecar subtitle fetch failed ({})",
        RuntimeReason::SubtitleUnobtainable.wire()
    ));
    glue.handoff_reason = Some(RuntimeReason::SubtitleUnobtainable);
    u.stop(now_ms);
}

/// An EMBEDDED subtitle picked mid-play on a live URI play, re-prepared in place.
///
/// The pick path (`app::playback::commit_track`) deselects the sidecar renderer and sets
/// `desired_sub_idx` — which only the feed demuxer reads, and a URI play has none — so
/// without this check the picked track would never be drawn and the loss would be silent.
/// The pump is where a live URI session is guaranteed, so it owns the reinstall: when the
/// session's embedded pick (non-Off, not a sidecar) is not the file the renderer currently
/// has installed, the same worker fetch as at play start installs it exactly as at play
/// start — for a PGS pick that installs the `player::uri::pgs` overlay source instead of
/// the text renderer, and the play never stops. Both a PGS pick's fetch+parse and a text
/// pick's fetch+decode run on a worker (starting either stops the old sources first, so
/// nothing decodes or draws under the new pick while the new track is in flight); the
/// pump installs its result when it lands and never fetches on the frame thread.
/// The plan's own declines (no carried facts for the pick, an
/// unsupported/VobSub/DVB format) stop the play into the one handoff
/// immediately, and a worker failure (fetch or decode) lands at the poll
/// that applies it, likewise into the one handoff — the feed demuxer then
/// draws the track, never a silent subtitle-less continuation. The
/// installed-stream guards (`sidecar::selected_stream_id`,
/// `pgs::is_installed_for`) and the pending-slot polls
/// (`pgs::poll_pending`, `text_fetch::poll_pending`) make the
/// check a no-op once the reinstall lands or while its fetch is in flight
/// (and throughout a play whose embedded track was installed before it
/// began); a re-pick of the same row re-prepares, because the pick
/// deselected the renderer — the same fetch the play start already pays,
/// on the worker for text and PGS alike. Off and sidecar picks simply free
/// the embedded sources here.
///
/// A TEXT pick first asks the pipeline: once `Playing` with `sourceInfo`
/// answered, a text track the TV exposes (render ordinal = `trackNum`,
/// language compatible) is drawn natively — `selectTrack type=text` +
/// `setSubtitleEnable true` (sent on every activation and switch), no
/// fetch at all — and switching away
/// (Off, sidecar, PGS, or the overlay fallback) hides it with
/// `setSubtitleEnable false`. Only a track the pipeline does not expose,
/// or a refused native command, takes the worker-fetch path above.
fn check_embedded_hot_switch<T: UriMedia, W: ExportedWindow>(
    ps: &crate::route::PlaybackSession,
    u: &mut UriSession<T, W>,
    glue: &mut UriGlue,
    now_ms: u64,
) {
    // The fetch closure handed to a subtitle worker must own its server id
    // (it runs on the worker thread, long after this frame): capture the
    // Copy handle, never the session borrowing this frame.
    let server = crate::route::cur_sid(ps);
    check_embedded_hot_switch_with(ps, u, glue, now_ms, move |key, codec| {
        fetch_planned_subtitle(server, key, codec)
    });
}

/// [`check_embedded_hot_switch`] over an injected fetch — the seam its tests
/// drive. The fetch must be `Send + 'static`: every embedded pick's fetch
/// (text and PGS alike) runs on a worker (below), never on this frame thread.
pub(crate) fn check_embedded_hot_switch_with<T: UriMedia, W: ExportedWindow, F: Fn(&str, &str) -> Option<Vec<u8>> + Send + 'static>(
    ps: &crate::route::PlaybackSession,
    u: &mut UriSession<T, W>,
    glue: &mut UriGlue,
    now_ms: u64,
    fetch: F,
) {
    check_embedded_hot_switch_seamed(ps, u, glue, now_ms, fetch, crate::ff::reset_pgs_decoder);
}

/// What one poll of an in-flight embedded fetch (PGS or text) decided.
enum SubtitlePoll {
    /// Applied or declined this frame: the check is done.
    Settled,
    /// Still fetching for the current pick: the check waits (and the pump's
    /// advance/draw sees no source — the old ones were stopped when the
    /// fetch began).
    StillPending,
    /// No fetch applies to the current pick any more: fall through to the
    /// ordinary pick handling below.
    Gone,
}

/// The one hot-switch decline: log the closed line, stop into the single
/// handoff. (A worker fetch failure lands here exactly once — at the poll
/// that applies its result, never per frame.)
fn decline_hot_switch<T: UriMedia, W: ExportedWindow>(
    u: &mut UriSession<T, W>,
    glue: &mut UriGlue,
    now_ms: u64,
    decline: SubtitleDecline,
) {
    super::log(&decline.log_line());
    glue.handoff_reason = Some(RuntimeReason::SubtitleUnobtainable);
    u.stop(now_ms);
}

/// Poll the in-flight PGS fetch once: install its result on THIS (pump)
/// thread when it has landed for the still-current pick, decline once on
/// failure, or drop it when the pick has moved on.
fn poll_pgs_pending<T: UriMedia, W: ExportedWindow>(
    ps: &crate::route::PlaybackSession,
    u: &mut UriSession<T, W>,
    glue: &mut UriGlue,
    now_ms: u64,
) -> SubtitlePoll {
    let current = current_pgs_identity(ps);
    match pgs::poll_pending(current.as_ref()) {
        pgs::PendingPoll::Installed(count) => {
            super::log(&format!(
                "player: TV-player PGS subtitle installed, {count} display sets"
            ));
            SubtitlePoll::Settled
        }
        pgs::PendingPoll::Failed => {
            decline_hot_switch(u, glue, now_ms, SubtitleDecline::FetchFailed);
            SubtitlePoll::Settled
        }
        pgs::PendingPoll::StillPending => SubtitlePoll::StillPending,
        pgs::PendingPoll::None_ => SubtitlePoll::Gone,
    }
}

/// Poll the in-flight TEXT fetch once, exactly like [`poll_pgs_pending`]:
/// install its decoded file on THIS (pump) thread when it has landed for
/// the still-current pick, decline once on failure, or drop it when the
/// pick has moved on. While it is still flying the check simply waits —
/// no second fetch is started for the same pick on the next frame.
fn poll_text_pending<T: UriMedia, W: ExportedWindow>(
    ps: &crate::route::PlaybackSession,
    u: &mut UriSession<T, W>,
    glue: &mut UriGlue,
    now_ms: u64,
) -> SubtitlePoll {
    let current = current_text_identity(ps);
    match text_fetch::poll_pending(current.as_ref()) {
        text_fetch::PendingPoll::Installed => {
            super::log("player: TV-player embedded text subtitle installed");
            SubtitlePoll::Settled
        }
        text_fetch::PendingPoll::Failed => {
            decline_hot_switch(u, glue, now_ms, SubtitleDecline::FetchFailed);
            SubtitlePoll::Settled
        }
        text_fetch::PendingPoll::StillPending => SubtitlePoll::StillPending,
        text_fetch::PendingPoll::None_ => SubtitlePoll::Gone,
    }
}

/// Start the worker fetch+parse for a PGS hot switch. The previous source is
/// stopped FIRST (this frame): under the new pick's render ordinal the pump
/// must never decode the old track while the new one is in flight — the
/// overlay simply pauses (no source) until the install lands. A spawn
/// failure declines immediately, exactly like a fetch failure.
fn start_pgs_fetch<T: UriMedia, W: ExportedWindow, F: Fn(&str, &str) -> Option<Vec<u8>> + Send + 'static>(
    u: &mut UriSession<T, W>,
    glue: &mut UriGlue,
    now_ms: u64,
    fetch: F,
    opener: pgs::DecoderOpener,
    identity: pgs::SourceIdentity,
    url: String,
) {
    stop_embedded_subtitle_sources();
    super::sidecar::deselect();
    if !pgs::start_pending(fetch, opener, identity, url) {
        decline_hot_switch(u, glue, now_ms, SubtitleDecline::FetchFailed);
    }
}

/// Start the worker fetch+decode for a TEXT hot switch (the text twin of
/// [`start_pgs_fetch`]): the old sources stop first on this frame, the
/// fetch runs detached, and the pump installs from its result. A spawn
/// failure declines immediately, exactly like a fetch failure.
fn start_text_hot_switch<T: UriMedia, W: ExportedWindow, F: Fn(&str, &str) -> Option<Vec<u8>> + Send + 'static>(
    u: &mut UriSession<T, W>,
    glue: &mut UriGlue,
    now_ms: u64,
    fetch: F,
    identity: text_fetch::TextIdentity,
) {
    if !start_text_fetch(fetch, identity) {
        decline_hot_switch(u, glue, now_ms, SubtitleDecline::FetchFailed);
    }
}

/// [`check_embedded_hot_switch_with`] over an injected PGS decoder opener too.
/// No embedded pick ever fetches on this frame thread: the worker (HTTP +
/// parse for PGS, HTTP + decode for text) runs detached, the pump installs
/// from its result, and a failure declines once to the one handoff. The
/// pure plan (and its declines) runs here, synchronously, before any fetch.
pub(crate) fn check_embedded_hot_switch_seamed<T: UriMedia, W: ExportedWindow, F: Fn(&str, &str) -> Option<Vec<u8>> + Send + 'static>(
    ps: &crate::route::PlaybackSession,
    u: &mut UriSession<T, W>,
    glue: &mut UriGlue,
    now_ms: u64,
    fetch: F,
    opener: pgs::DecoderOpener,
) {
    if glue.handoff_reason.is_some() {
        return;
    }
    // A refused native command (latched by the client during the session
    // poll that precedes this check) decides its pick's fallback before
    // anything else runs this frame.
    handle_native_text_refusal(ps, u, glue, now_ms);
    if pgs::has_pending() {
        match poll_pgs_pending(ps, u, glue, now_ms) {
            SubtitlePoll::Settled | SubtitlePoll::StillPending => return,
            SubtitlePoll::Gone => {}
        }
    }
    if text_fetch::has_pending() {
        match poll_text_pending(ps, u, glue, now_ms) {
            SubtitlePoll::Settled | SubtitlePoll::StillPending => return,
            SubtitlePoll::Gone => {}
        }
    }
    let sid = crate::route::cur_sub_sid(ps);
    if sid == 0 || crate::route::subtitle_is_sidecar(ps) {
        // Off (or a sidecar pick): no embedded source may advance, draw or
        // linger, and any in-flight fetch for one is cancelled with it. A
        // natively drawn text track is hidden (`setSubtitleEnable false`,
        // measured to disappear) so it cannot linger over either pick.
        stop_embedded_subtitle_sources();
        disable_native_text(u, glue, now_ms);
        return;
    }
    if super::sidecar::selected_stream_id() == Some(sid) {
        // The text file this pick installed is already the renderer's: the
        // guard that keeps the pump from re-fetching it on every frame.
        // (Any PGS fetch still flying belongs to a superseded pick.) The
        // overlay owns this pick, so nothing native may be drawing either.
        stop_embedded_subtitle_sources();
        disable_native_text(u, glue, now_ms);
        return;
    }
    let Some(identity) = current_pgs_identity(ps) else {
        // No carried facts for the pick: decline exactly as prepare would,
        // before any fetch — a guessed codec must never fetch the wrong track.
        decline_hot_switch(u, glue, now_ms, SubtitleDecline::Unobtainable);
        return;
    };
    if pgs::is_installed_for(&identity) {
        // The PGS source this pick installed is already the active one: the
        // guard that keeps the pump from re-fetching the whole `.pgs` stream
        // on every frame (the bitmap analogue of the sidecar guard above).
        // The bitmap overlay owns this pick: nothing native draws beside it.
        disable_native_text(u, glue, now_ms);
        return;
    }
    // Classify the pick first (pure planning, no fetch): a PGS plan goes to
    // its worker, a text plan to the text worker, and every plan decline
    // (burned/unlisted formats, VobSub/DVB) stops the play into the one
    // handoff here, exactly as the pre-play prepare declines it — no fetch
    // is attempted for a track this lane will not draw.
    let Some(stream) = uri_subtitle_stream(ps) else {
        decline_hot_switch(u, glue, now_ms, SubtitleDecline::Unobtainable);
        return;
    };
    let plan = match cues::plan(
        std::slice::from_ref(&stream),
        SubtitleSelection::Stream(stream.index),
    ) {
        Ok(plan) => plan,
        Err(e) => {
            stop_embedded_subtitle_sources();
            decline_hot_switch(
                u,
                glue,
                now_ms,
                match e {
                    CueError::FormatUnsupported => SubtitleDecline::FormatUnsupported,
                    CueError::ExternalUnavailable | CueError::ServerRefused => {
                        SubtitleDecline::Unobtainable
                    }
                },
            );
            return;
        }
    };
    match plan.source {
        CueSource::Bitmap {
            url,
            format: BitmapFormat::Pgs,
        } => {
            // The bitmaps take the screen: hide any natively drawn text
            // first (once), then the PGS worker runs exactly as before.
            disable_native_text(u, glue, now_ms);
            start_pgs_fetch(u, glue, now_ms, fetch, opener, identity, url);
        }
        CueSource::Ass { url } => {
            let identity = text_identity_for(ps, &stream, sid, url, "ass");
            match decide_native_text(u, glue, now_ms, sid, &stream.language) {
                NativeTextDecision::Active => {}
                NativeTextDecision::Wait => {
                    // Undecided (loaded, but `sourceInfo` has not answered):
                    // nothing may draw under the new pick meanwhile, and no
                    // fetch is started on a guess.
                    stop_embedded_subtitle_sources();
                    super::sidecar::deselect();
                }
                NativeTextDecision::Fallback => {
                    disable_native_text(u, glue, now_ms);
                    start_text_hot_switch(u, glue, now_ms, fetch, identity);
                }
            }
        }
        CueSource::Srt { url } => {
            let identity = text_identity_for(ps, &stream, sid, url, "srt");
            match decide_native_text(u, glue, now_ms, sid, &stream.language) {
                NativeTextDecision::Active => {}
                NativeTextDecision::Wait => {
                    stop_embedded_subtitle_sources();
                    super::sidecar::deselect();
                }
                NativeTextDecision::Fallback => {
                    disable_native_text(u, glue, now_ms);
                    start_text_hot_switch(u, glue, now_ms, fetch, identity);
                }
            }
        }
        CueSource::Bitmap { .. } => {
            stop_embedded_subtitle_sources();
            decline_hot_switch(u, glue, now_ms, SubtitleDecline::BitmapUnsupported);
        }
        CueSource::LocalDemux { .. } => {
            stop_embedded_subtitle_sources();
            decline_hot_switch(u, glue, now_ms, SubtitleDecline::Unobtainable);
        }
    }
}

/// A claimed user route action during a URI play. Only the native-audio switch is
/// this play's to honour (it maps + selects in place, no reload); every other
/// route change is the feed's machinery and is rejected, leaving the URI play
/// undisturbed and the action settled rather than stranded.
fn service_route_claim<T: UriMedia, W: ExportedWindow>(
    ps: &mut crate::route::PlaybackSession,
    u: &mut UriSession<T, W>,
    now_ms: u64,
) {
    if u.state() != SessionState::Playing {
        return;
    }
    let Some(action) = crate::route::claim_route_action() else {
        return;
    };
    match &action.intent {
        crate::route::RouteIntent::User(crate::route::UserRouteIntent::NativeAudioReload) => {
            crate::route::honour_displaced_pick(ps, action.displaced_pick, "NativeAudioReload");
            let ordinal = i64::from(SHARED.desired_audio_idx.load(Relaxed));
            // The pick's facts are already staged in `ps` by
            // `commit_audio_selection`; only a sent select (or a target that
            // already is / is already becoming the playing track) may commit
            // them. Every other outcome — decline, out-of-range, an unset
            // mailbox, a same-descriptor skip that kept the current track —
            // closes `Rejected`, restoring the previously applied projection
            // (cur_audio/stream_acodec included) so the menu and the timeline
            // keep naming the track that is actually playing. Either way the
            // claim closes in this frame: `Prepared` would strand every
            // later claim for the rest of the play.
            // The mailbox speaks container ordinals: bound it by the snapshot when one
            // exists (the snapshot regime then declines count mismatches precisely),
            // else by the service source list the legacy fallback indexes.
            let bound = {
                let snapshot = crate::route::cur_audio_tracks(ps);
                if snapshot.is_empty() {
                    u.source_tracks().len()
                } else {
                    snapshot.len()
                }
            };
            let result = if ordinal < 0 {
                // Unset mailbox: nothing was asked this claim.
                crate::route::RouteApplyResult::Rejected
            } else if (ordinal as usize) < bound {
                match switch_audio_uri(ps, u, ordinal, now_ms) {
                    // Only a switch this call actually sent is "sent"; a
                    // kept current track sent nothing.
                    Ok(AudioSwitchOutcome::Sent) => {
                        super::log("player: TV-player audio switch sent");
                        crate::route::RouteApplyResult::AppliedInPlace
                    }
                    Ok(AudioSwitchOutcome::Kept) => {
                        crate::route::RouteApplyResult::AppliedInPlace
                    }
                    Ok(AudioSwitchOutcome::SkippedSameDescriptor) => {
                        crate::route::RouteApplyResult::Rejected
                    }
                    // Ambiguous/NoMatch: keep the current track, no reload (the cost
                    // of a handoff per switch would dwarf the benefit).
                    Err(e) => {
                        super::log(&format!(
                            "player: TV-player audio track mapping declined ({})",
                            e.as_log_reason().wire()
                        ));
                        crate::route::RouteApplyResult::Rejected
                    }
                }
            } else {
                // A staged pick outside the source list is a real decline,
                // spoken in the existing closed sentence rather than
                // discarded mutely.
                super::log(&format!(
                    "player: TV-player audio track mapping declined ({})",
                    TrackMapError::NoMatch.as_log_reason().wire()
                ));
                crate::route::RouteApplyResult::Rejected
            };
            let settled = crate::route::finish_route_action(ps, &action, result);
            if settled && result == crate::route::RouteApplyResult::Rejected {
                // The projection is back on the playing track; put the
                // shared mailbox there too, so a later claim or settle can
                // never re-apply the refused pick.
                SHARED
                    .desired_audio_idx
                    .store(crate::route::cur_audio_ordinal(ps) as i32, Relaxed);
            }
        }
        _ => {
            if crate::route::finish_route_action(
                ps,
                &action,
                crate::route::RouteApplyResult::Rejected,
            ) {
                super::log("player: route change declined during TV-player play");
            }
        }
    }
}

/// Emit the closed T6 decline line for a mapping refusal — the diagnostic that
/// says *why* a track pick could not be forced without reading the code
/// (`uri#N: map declined tracks=<n> reason=…`, no free text anywhere).
fn emit_map_declined<T: UriMedia, W: ExportedWindow>(
    u: &UriSession<T, W>,
    tracks: u32,
    error: TrackMapError,
) {
    nj_platform::tv::uri::diag::UriDiag::Map {
        attempt: u.attempt(),
        ok: false,
        tracks,
        order: None,
        reason: Some(error.as_log_reason()),
        dup: None,
    }
    .emit();
}

/// What a successful [`switch_audio_uri`] did. `Sent` is literal: a
/// `selectTrack` left that call. `Kept` sent nothing because the requested
/// track already is (or is already becoming) the playing one — callers must
/// not log it as sent, but may commit its projection. `SkippedSameDescriptor`
/// also sent nothing, yet the current track was KEPT instead of the pick:
/// a claim must not commit the pick's projection for it (the route layer
/// reads the played track from there).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AudioSwitchOutcome {
    Sent,
    Kept,
    SkippedSameDescriptor,
}

/// Send a mapped service index through the session's verified select path and
/// read its typed answer. The same-descriptor skip
/// ([`SelectAudioError::SkippedSameDescriptor`] — explicit lists, and only
/// with no other selection in flight, which the session checks first) stays
/// its own outcome: the startup settle may conclude on it (the current track
/// IS the settled outcome there), but a route claim must not commit the
/// pick's projection for a track that never started playing. `Busy`
/// (another track's selection in flight, or a state that cannot select) and
/// `Refused` are real declines even when the current track shares the
/// target's descriptor — reading them as settled left the startup settle
/// believing the requested track was in place while a different selection
/// landed. A decline speaks the existing closed `NoMatch` reason and its T6.
fn select_settled<T: UriMedia, W: ExportedWindow>(
    u: &mut UriSession<T, W>,
    target: i64,
    now_ms: u64,
    tracks: u32,
) -> Result<AudioSwitchOutcome, TrackMapError> {
    match u.select_audio(target, now_ms) {
        Ok(SelectAudioOutcome::Sent) => Ok(AudioSwitchOutcome::Sent),
        Ok(SelectAudioOutcome::AlreadySelected | SelectAudioOutcome::AlreadyInFlight) => {
            Ok(AudioSwitchOutcome::Kept)
        }
        Err(SelectAudioError::SkippedSameDescriptor) => {
            Ok(AudioSwitchOutcome::SkippedSameDescriptor)
        }
        Err(_) => {
            emit_map_declined(u, tracks, TrackMapError::NoMatch);
            Err(TrackMapError::NoMatch)
        }
    }
}

/// Map a container audio ordinal to its service index and select it, verified by
/// the session (`audioInfo` agreement / attributed `trackSelected`). Three regimes,
/// in precedence order:
///
/// * **Container snapshot present** (`route::cur_audio_tracks` non-empty — the normal
///   production case): the container side is the route-frozen facts and the service
///   side is `sourceInfo` (`u.source_tracks()`), mapped by
///   `tracks::map_snapshot_tracks` — canonical descriptors (codec class, channels,
///   `metadata::lang_key`-canonical language), stable occurrence pairing for duplicates
///   only under exact multiset coincidence, otherwise the one forced assignment or a
///   decline. This is the device-correct map: the service's own order can differ from
///   the container's (file `04a78e19…`: container `[dts eng, ac3 ita]`, service
///   `[ac3 it, dts en]`), so a container ordinal is NEVER used as a service index here.
///   The already-selected fast path compares the SERVICE index (`selected_audio` /
///   `selected` flags stay in the service domain; `container_ordinal` stays in the
///   container domain).
/// * **Fused lists, no snapshot** (`u.tracks_follow_source()`): `tracks` was rebuilt
///   from the very `sourceInfo` rows, so the service list and the rows the legacy
///   container side is built from are identical by construction and the map is the
///   identity over those rows (`source[container_ordinal].index`). NOTE what fused
///   does NOT mean: `tracks_follow_source` says the service list derives from
///   `sourceInfo` — it says nothing about container order, which is exactly why the
///   snapshot regime above must win whenever facts exist. `map_tracks` never runs
///   here: over identical lists it can only decline on duplicate PIDs/descriptors
///   (`NoMatch`/`Ambiguous`), which is the on-device mid-play refusal this bypass
///   removes. That `selectTrack` takes that row's index (Plyn ordinal reading: on the
///   device the rows carry fallback indices `0..n`, so the index *is* the service
///   position) remains a hypothesis the device confirms through its own
///   `trackSelected` / next `audioInfo` — verified by the session as always.
/// * **Explicit lists, no snapshot**: an explicit multi-track `audioInfo` goes through
///   the forced `map_tracks` over the `sourceInfo` rows against the service list,
///   unchanged — duplicate descriptors or PIDs there decline as before, never a
///   guessed order.
///
/// `Err` is a mapping/selection refusal, and every refusal except the
/// same-descriptor keep-current settlement emits its T6 line before returning.
/// `Ok` carries [`AudioSwitchOutcome`]: `Sent` only when this call really sent
/// a `selectTrack`.
pub(crate) fn switch_audio_uri<T: UriMedia, W: ExportedWindow>(
    ps: &crate::route::PlaybackSession,
    u: &mut UriSession<T, W>,
    container_ordinal: i64,
    now_ms: u64,
) -> Result<AudioSwitchOutcome, TrackMapError> {
    let service = u.tracks().to_vec();
    let source = u.source_tracks().to_vec();
    if service.is_empty() || source.is_empty() {
        emit_map_declined(u, service.len() as u32, TrackMapError::NoMatch);
        return Err(TrackMapError::NoMatch);
    }
    // Container snapshot (doc above): a true container→service map by canonical
    // descriptors. The blind fused identity below must never run when facts exist —
    // `tracks_follow_source` says the service list derives from `sourceInfo`, not
    // that its order is the container's.
    let snapshot = crate::route::cur_audio_tracks(ps);
    if !snapshot.is_empty() {
        return switch_audio_uri_snapshot(u, &service, &source, snapshot, container_ordinal, now_ms);
    }
    // Fused lists (doc above): identity map, no `map_tracks`. Bounds-checked
    // against the source rows the ordinal indexes; already-selected settles
    // with nothing sent, anything else goes through the verified select.
    if u.tracks_follow_source() {
        let Some(want) = source.get(usize::try_from(container_ordinal).unwrap_or(usize::MAX))
        else {
            emit_map_declined(u, source.len() as u32, TrackMapError::NoMatch);
            return Err(TrackMapError::NoMatch);
        };
        let target = want.index;
        if u.selected_audio() == Some(target)
            || service.iter().any(|t| t.index == target && t.selected)
        {
            return Ok(AudioSwitchOutcome::Kept);
        }
        return select_settled(u, target, now_ms, source.len() as u32);
    }
    // Already playing the requested track (fast path, doc above): nothing to
    // map, select or verify — duplicate descriptors do not decline the
    // service's own current track.
    if let Some(want) = source.get(usize::try_from(container_ordinal).unwrap_or(usize::MAX)) {
        if u.selected_audio() == Some(want.index) {
            return Ok(AudioSwitchOutcome::Kept);
        }
    }
    let container: Vec<ContainerTrack> = source
        .iter()
        .enumerate()
        .map(|(pos, t)| ContainerTrack {
            ordinal: pos as i64,
            pid: t.pid,
            codec: t.codec.clone(),
            channels: t.channels,
            lang: t.lang.clone(),
        })
        .collect();
    let map = match tracks::map_tracks(&container, &service) {
        Ok(map) => map,
        Err(error) => {
            emit_map_declined(u, container.len() as u32, error);
            return Err(error);
        }
    };
    let Some(&target) = map.get(usize::try_from(container_ordinal).unwrap_or(usize::MAX)) else {
        emit_map_declined(u, container.len() as u32, TrackMapError::NoMatch);
        return Err(TrackMapError::NoMatch);
    };
    if service.iter().any(|t| t.index == target && t.selected) {
        return Ok(AudioSwitchOutcome::Kept);
    }
    select_settled(u, target, now_ms, container.len() as u32)
}

/// The snapshot regime of [`switch_audio_uri`]: map the route-frozen container facts
/// (`snapshot`, fetched-list order) against the service `sourceInfo` rows by canonical
/// descriptor, then select the mapped SERVICE index through the verified path.
/// `container_ordinal` is looked up by ordinal in the facts (the map answers in
/// ascending-ordinal order); an ordinal the snapshot does not hold declines `NoMatch`.
/// Already-selected (service domain: `selected_audio` or a `selected` flag on either
/// service list) settles `Kept` with nothing sent — duplicates cannot decline the
/// track the service itself is already playing once the map has named it.
fn switch_audio_uri_snapshot<T: UriMedia, W: ExportedWindow>(
    u: &mut UriSession<T, W>,
    service: &[ServiceTrack],
    source: &[ServiceTrack],
    snapshot: &[crate::route::AudioTrackFacts],
    container_ordinal: i64,
    now_ms: u64,
) -> Result<AudioSwitchOutcome, TrackMapError> {
    let container: Vec<ContainerTrack> = snapshot
        .iter()
        .map(|f| ContainerTrack {
            ordinal: i64::from(f.ordinal),
            pid: None,
            codec: f.codec.clone(),
            channels: f.channels,
            lang: f.lang_code.clone(),
        })
        .collect();
    let map = match tracks::map_snapshot_tracks(&container, source) {
        Ok(map) => map,
        Err(error) => {
            emit_map_declined(u, snapshot.len() as u32, error);
            return Err(error);
        }
    };
    // `map[k]` answers the k-th smallest ordinal: find the requested ordinal's rank.
    let mut ordinals: Vec<i64> = container.iter().map(|c| c.ordinal).collect();
    ordinals.sort_unstable();
    let Some(pos) = ordinals.iter().position(|&o| o == container_ordinal) else {
        emit_map_declined(u, snapshot.len() as u32, TrackMapError::NoMatch);
        return Err(TrackMapError::NoMatch);
    };
    let target = map[pos];
    // `selected_audio` is authoritative when the session holds one: the `selected`
    // FLAGS on a fused list are rebuilt only by `audioInfo`, so after a landed
    // `trackSelected` they still name the PREVIOUS track — trusting them here would
    // settle "already playing" on a track the session knows it left. Flags count
    // only while the session has named no selection at all.
    let already_selected = match u.selected_audio() {
        Some(selected) => selected == target,
        None => {
            service.iter().any(|t| t.index == target && t.selected)
                || source.iter().any(|t| t.index == target && t.selected)
        }
    };
    if already_selected {
        return Ok(AudioSwitchOutcome::Kept);
    }
    select_settled(u, target, now_ms, snapshot.len() as u32)
}

/// The one handoff of a play (plan: at most once, URI → feed, at the current
/// position, after the service is released; never back). The slot is emptied by a
/// reload teardown first — that is the one reload a URI slot permits — and the
/// spent mark is set BEFORE the reload, so the choice inside it cannot offer URI
/// again: the feed starts, and a feed failure after this ends the play normally.
pub(crate) fn run_handoff(
    ps: &mut crate::route::PlaybackSession,
    pa: &mut PlayerAdapter,
    position_ms: Option<u64>,
    reason: RuntimeReason,
) {
    crate::route::mark_uri_spent(ps);
    let pos_ns = position_ms.map_or(0, |ms| (ms.min(i64::MAX as u64 / 1_000_000) * 1_000_000) as i64);
    super::log(&format!(
        "player: TV-player play handed off to the feed at {}s ({})",
        pos_ns / 1_000_000_000,
        reason.wire()
    ));
    // Reload teardown on the (already released) URI slot: stop is a no-op there,
    // the window is already destroyed by the session's settle, and the slot comes
    // back empty with the reload reset applied.
    super::engine::suspend_bufferfeed(ps, pa);
    let _ = super::engine::reload_at(ps, pa, pos_ns);
}

/// One non-blocking poll of a stopping session toward its release: unload →
/// fence → destroy, driven by `poll`, exactly once. `true` when the settle has
/// run (the session is `Released`/`HandedOff`/`Ended`/`Idle` — the window was
/// destroyed only inside that settle, after the confirmed release, or left
/// alone quarantined when the session's own [`RELEASE_ALLOWANCE_MS`] lapsed).
/// `false` means the release is still owed: the caller parks the session and
/// the next frame polls again — this fn never sleeps on the main thread.
///
/// [`RELEASE_ALLOWANCE_MS`]: super::uri::session::RELEASE_ALLOWANCE_MS
pub(crate) fn poll_uri_release<T: UriMedia, W: ExportedWindow>(
    u: &mut UriSession<T, W>,
    mt: &MainThread,
    now_ms: u64,
) -> bool {
    let _ = u.poll(now_ms, mt);
    matches!(
        u.state(),
        SessionState::Released | SessionState::HandedOff | SessionState::Ended | SessionState::Idle
    )
}

/// Stop a live URI session's reporter and take its thread handle for the scrobble
/// worker (the feed teardown's ownership shape). Called by engine teardown.
pub(crate) fn take_reporter(glue: &mut UriGlue) -> Option<std::thread::JoinHandle<()>> {
    // Every URI teardown (real stop, reload, handoff — `engine::teardown_uri`
    // calls this unconditionally) frees the embedded sources here: any
    // in-flight fetch (PGS or text) is cancelled and the raw stream, its
    // decoder context and its bitmaps never outlive the play.
    stop_embedded_subtitle_sources();
    clear_native_text_state(glue);
    if let Some(stop) = glue.report_stop.take() {
        stop.stop();
    }
    glue.report_th.take()
}
