//! The URI play session: the plan's state machine, its timeouts, and the one-way,
//! at-most-once handoff to the feed path — with the v2/v3 corrections built in.
//!
//! ```
//! Idle -register-> Registered -window-> WindowReady -load-> Loaded
//! Loaded -audioInfo-> Mapped -[selectTrack]-> Selected -play-> Playing
//! Playing <-pause/resume-> Playing
//! Playing -seek-> Seeking -seekDone+currentTime-> Playing
//! Playing -endOfStream-> Ended
//! any failure/timeout -> HandedOff (feed), never back
//! ```
//!
//! # Ownership (v5 D1) — integration contract for the route lane
//!
//! The adapter holds one live session as a sum type —
//! `enum Session { Feed(Engine), Uri(UriSession) }` — with no `kind` flag beside it:
//! the type is the state. `start_bufferfeed_inner` is the entry of every load
//! (`reload_at` and `switch_audio_native` return to it), so the URI branch is taken
//! there and only for the `Uri` arm; in URI there is no `reload_at` (a reload is
//! `stop()` + `begin()` on the same `UriSession`). `teardown` matches exhaustively
//! and calls [`UriSession::stop()`] on the Uri arm **before** every early return —
//! today's `if !pa.is_live() … return` would skip the unload and leave the system
//! pipeline alive. The handoff permission is the linear [`HandoffToken`]: issued at
//! `begin`, consumed by `take()` at the one failure — never a boolean.
//!
//! PLAN-DEVIATION (v5 D3): resume/startup sequencing, seek landing and reporting
//! still live in this session, because the common coordinator the decision assigns
//! them to does not exist yet and is another lane's files. The seams it will read
//! are already split here: confirmed vs interpolated clock readings, attributed
//! seek/track confirmations from the client, and `SHARED` writes. Moving the
//! behaviour into a coordinator is the route lane's step, not a rewrite of this
//! machine.
//!
//! # The `SHARED` contract (v2 §2)
//!
//! One writer per fact today; URI must not leave the spinner spinning:
//!
//! * every accepted `CurrentTime` writes `SHARED.playpos_ns` (and the clock's
//!   *confirmed* sample is what Jellyfin is reported — v3);
//! * duration comes from the route runtime, passed to [`begin`](Session::begin) and
//!   written to `SHARED.duration_ns` (never derived from `currentTime`);
//! * the first accepted `CurrentTime` sample while `Playing` sets
//!   `SHARED.seen_frame` — a window place binds the plane and a `VideoInfo`
//!   proves size, but neither is a picture, so neither sets it;
//! * `EndOfStream` sets `SHARED.ended`;
//! * seeks raise/clear `SHARED.seeking`;
//! * the caller starts the normal `timeline_thread` with the same lease as a feed play
//!   (its gates — picture seen, duration known — are exactly the writes above).
//!
//! # Window, seam, handoff (v2 §5/§9, v3 §3)
//!
//! The exported window is the C singleton behind the sink (`with_window_id`'s owner):
//! this session reaches it only through the platform `ExportedWindow` verbs
//! (create/place/release under the main-thread token the pump's `poll` carries) — no
//! second owner. On failure the session first emits [`UriEffect::PrepareFeed`]: while the
//! URI play is still alive (and before `Released`), the caller may open the feed's demux
//! and seek it to `confirmed − ~1.5 s` — that touches only our own HTTP client, never
//! `com.webos.media`. [`UriEffect::HandedOff`] fires only after the release fence *and*
//! the old window's destroy; the handoff is complete at the feed's first `seen_frame`.
//!
//! Time is injected (`now_ms` on every entry point) so the machine is deterministic
//! under test, except the token `poll` carries for the window verbs. Every `uri:` log
//! line comes from the closed serializer in `tv::uri::diag` (T1–T15 + debug D16/D17);
//! this module composes no `uri:` text of its own.

use super::clock::Clock;
use nj_base::task::MainThread;
use nj_platform::tv::uri::diag::{
    codec_class_token, container_token, video_token, ExpectationBasis, Stage, UriDiag,
};
use nj_platform::tv::uri::{
    ClientError, ClientPhase, ExportedWindow, ServiceTrack, SubtitleTrackInfo, TrackKind,
    UriClient, UriEvent, UriMedia,
};
use std::sync::atomic::Ordering::Relaxed;

/// Registration must answer within this (plan timeouts).
pub const REGISTER_TIMEOUT_MS: u64 = 10_000;
/// The `load` must reach `loadCompleted` within this.
pub const LOAD_TIMEOUT_MS: u64 = 15_000;
/// A sent `play` (startup or resume) must reach `playing` within this; also the budget
/// for the audio-info/selection step to settle before play.
pub const PLAY_TIMEOUT_MS: u64 = 10_000;
/// A sent seek must land (`seekDone` + first `currentTime`) within this.
/// Control deadline for a seek (numeric design: 15 s; the session-external budget).
pub const SEEK_TIMEOUT_MS: u64 = 15_000;
/// After a failure the service release is awaited at most this long before the handoff
/// is emitted anyway — a quarantined bus session must not strand the play (the reference
/// implementation's release allowance).
/// Total handoff budget (numeric design HANDOFF_TOTAL).
pub const RELEASE_ALLOWANCE_MS: u64 = 8_000;
/// A pause with no `paused` event is assumed once the clock has been frozen this
/// long (red team §1); it never hands off.
pub const PAUSE_ASSUME_MS: u64 = 3_000;
/// The prepared handoff seeks the feed demux this far before the last confirmed sample
/// (plan v3: ~1–2 s), so the feed's Load lands on a keyframe-backed position.
/// PRE_ROLL: the prepared feed seeks this far before the last confirmed sample.
pub const PREPARE_FEED_BACKOFF_MS: u64 = 1_000;

/// Whether a bus release ever failed to confirm and this process's URI option is
/// quarantined for the rest of its life (red team §3): once sealed, every later
/// play goes straight to feed — `begin` refuses without touching the bus. A
/// deadline never proves a release; only the transport's confirmed unregister
/// clears a session, and its absence seals this.
static URI_QUARANTINED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// True once any URI session's release failed to confirm (see above).
pub fn uri_quarantined() -> bool {
    URI_QUARANTINED.load(std::sync::atomic::Ordering::Relaxed)
}

fn seal_quarantine() {
    URI_QUARANTINED.store(true, std::sync::atomic::Ordering::Relaxed);
}

#[cfg(test)]
pub(crate) fn reset_quarantine_for_test() {
    URI_QUARANTINED.store(false, std::sync::atomic::Ordering::Relaxed);
}

#[cfg(test)]
pub(crate) fn seal_quarantine_for_test() {
    seal_quarantine();
}

/// The one handoff permission of a play, as a linear token (v5 D1): minted by
/// [`UriSession::begin`], consumed exactly once when a failure prepares the
/// handoff. There is no way to ask for a second one — `take()` on an
/// `Option<HandoffToken>` is the whole mechanism, replacing any `uri_tried` bool.
#[derive(Clone, Copy, Debug)]
pub struct HandoffToken {
    _private: (),
}

impl HandoffToken {
    fn mint() -> Self {
        Self { _private: () }
    }
}

/// The plan's states. `paused` is a flag on `Playing`, as the plan's machine draws it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionState {
    Idle,
    Registering,
    WindowReady,
    Loaded,
    Mapped,
    Selected,
    /// A `play` was sent and `playing` has not landed: the 10 s deadline lives
    /// here (review 1.3 — checking only in `Playing` made it unreachable).
    PlaySent,
    Playing,
    Seeking,
    Ended,
    HandedOff,
    Released,
}

/// What the caller (engine integration) must do after a `poll`.
#[derive(Clone, Debug, PartialEq)]
pub enum UriEffect {
    /// Failure is decided; prepare the feed now, while the URI play still lives:
    /// open its demux and seek to `position_ms` (confirmed − backoff). Touches only
    /// our HTTP client, never `com.webos.media`.
    PrepareFeed { position_ms: Option<u64> },
    /// The one handoff: start the feed. Emitted once, after the release fence and
    /// after the old window was destroyed. Complete at the feed's first `seen_frame`.
    HandedOff {
        position_ms: Option<u64>,
        reason: &'static str,
    },
    /// The service reached end of stream and released.
    Ended,
    /// A user stop released the service.
    Released,
    /// The video plane bound (first successful place) or unbound (teardown):
    /// the coordinator forwards this to `set_video_plane_bound`. `videoInfo`
    /// alone never emits it — it is not a picture.
    PlaneBound { bound: bool },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Terminal {
    HandedOff(&'static str),
    Ended,
    Stopped,
}

struct SeekNow {
    target_ms: u64,
    sent_ms: u64,
    /// The startup resume seek: `play` was already sent and `playing` already
    /// landed when it was sent (a seek sent in `Loaded`, before any play,
    /// never confirms on the device — no `seekDone`/`currentTime` ever comes
    /// back), so its landing returns to `Playing` with no second `play`.
    /// A runtime seek is not a startup resume; its landing also returns to
    /// `Playing`, but it does not settle `startup_seek_done`.
    startup_resume: bool,
    seek_done: bool,
}

#[derive(Clone, Copy)]
struct PendingResume {
    target_ms: u64,
    sent_ms: u64,
}

struct PendingSelect {
    index: i64,
    sent_ms: u64,
    /// Hot switch: resume playing once the selection verifies.
    resume_after: bool,
}

/// What a [`UriSession::select_audio`] call did. The route glue reads `Sent`
/// literally — it is the only outcome under which a `selectTrack` left this
/// call — so an already-selected track and a same-descriptor keep-current
/// settlement never masquerade as a sent switch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectAudioOutcome {
    /// `selectTrack` was sent by this call; the attributed confirmation is
    /// still pending (the session keeps sending nothing until it lands or
    /// its deadline fires).
    Sent,
    /// The requested index already is the selected audio: nothing sent.
    AlreadySelected,
    /// A selection for this same index is already in flight: nothing sent
    /// by this call, the in-flight one still gates whatever waits on it.
    AlreadyInFlight,
}

/// Why a [`UriSession::select_audio`] call sent nothing. `SkippedSameDescriptor`
/// is told apart from a genuine refusal on purpose: on an explicit list it is
/// the settled keep-current outcome (T7 skipped, nothing can verify which of
/// two identical tracks was taken), while `Busy`/`Refused` mean the requested
/// switch is NOT in place — a caller must never read them as settled because
/// the current track happens to share the target's descriptor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectAudioError {
    /// T7 same-descriptor skip: explicit lists only, and only once no other
    /// selection is in flight (the pending check runs first).
    SkippedSameDescriptor,
    /// Another selection is in flight for a different index, or the session
    /// state cannot select right now.
    Busy,
    /// The pause or the `selectTrack` send itself was refused.
    Refused,
}

/// One URI play, from `begin` to a terminal effect. `T` is the bus transport, `W` the
/// exported-window owner (the sink-backed one in production, a fake in tests).
pub struct UriSession<T: UriMedia, W: ExportedWindow> {
    client: UriClient<T>,
    handoff_token: Option<HandoffToken>,
    window: W,
    window_id: Option<String>,
    window_live: bool,
    plane_bound: bool,
    clock: Clock,
    state: SessionState,
    paused: bool,
    begin_ms: u64,
    load_sent_ms: Option<u64>,
    loaded_ms: Option<u64>,
    desired_audio: Option<i64>,
    selected_audio: Option<i64>,
    tracks: Vec<ServiceTrack>,
    source_tracks: Vec<ServiceTrack>,
    /// The selected index the latest `audioInfo` named (`audioInfo.track`), kept
    /// so a `sourceInfo` list that lands after that `audioInfo` can still expand
    /// the single current-track report (see `rebuild_tracks_from_source`). `None`
    /// when the last `audioInfo` named no selected track.
    audio_info_selected: Option<i64>,
    /// A non-empty `audioInfo` has landed at least once this play. Kept apart
    /// from `tracks`: a list derived from `sourceInfo` alone must never read
    /// as "the service reported its tracks".
    audio_info_seen: bool,
    /// The last `audioInfo` report was the single current-track shape, so
    /// `tracks` is (re)built from `source_tracks` whenever that list is
    /// fuller — at the report itself and on every later poll.
    last_audio_info_single: bool,
    /// Whether `tracks` currently IS the fused list rebuilt from
    /// `source_tracks` (see `rebuild_tracks_from_source`): the service list
    /// then derives from the `sourceInfo` rows by construction. That says
    /// NOTHING about container order — the service's own order can differ
    /// from the container's, so with a route container snapshot the glue maps
    /// by descriptor (`map_snapshot_tracks`) and this flag never licenses an
    /// identity ordinal→index map; only the no-snapshot fallback selects by
    /// the row's stated index, as it did before snapshots existed. `false`
    /// for an explicit multi-track `audioInfo` (kept exactly as sent), before
    /// any fuller `sourceInfo` lands, and at `begin`.
    tracks_follow_source: bool,
    resume_ms: Option<u64>,
    duration_ns: i64,
    startup_seek_done: bool,
    play_sent_ms: Option<u64>,
    seek: Option<SeekNow>,
    /// Coalesced seek target while one is in flight (latest wins, numeric §7).
    queued_seek: Option<u64>,
    pending_select: Option<PendingSelect>,
    /// A refused native-text command landed in the last client poll and has
    /// not been taken by the glue yet: `(track it belonged to, service code,
    /// was a selectTrack)`. A text refusal never fails the session (the glue
    /// falls back to its overlay), so it travels here instead of through
    /// `UriEvent::Error`.
    pending_native_refusal: Option<(Option<i64>, i64, bool)>,
    /// The last index [`Self::select_native_text`] sent, so a refused text
    /// select whose latch somehow carries no index still speaks its T7 with
    /// the track it belonged to.
    last_native_text_index: Option<i64>,
    terminal: Option<Terminal>,
    terminal_since_ms: u64,
    /// The feed resume position latched at the failure (see [`Self::handoff_position_ms`]).
    handoff_at_ms: Option<u64>,
    queued_effects: Vec<UriEffect>,
    attempt: u64,
    expectation: Option<ExpectationBasis>,
    expectation_sent: bool,
    pending_pause: Option<u64>,
    /// A `playing` landed but its T10 line waits for the first `currentTime`
    /// (the decisive S2 field `pos`): sent_ms of the play it answers.
    play_ok_pending: Option<u64>,
    /// When that `playing` landed: the T10 wait is bounded by
    /// `PLAY_TIMEOUT_MS` from here, so a play that never yields a sample
    /// hands off instead of sitting in `Playing` forever.
    playing_at_ms: Option<u64>,
    /// The route glue must still settle the startup audio mapping before
    /// `play` may be sent (route-lane plays only; direct session plays
    /// default to `false`). The glue closes it via
    /// [`Self::mark_startup_audio_settled`] in every settle outcome.
    awaiting_startup_audio: bool,
    /// The deferred T8 `audio confirmed via=audioinfo` already went out (or a
    /// `trackselected` confirmation already spoke for this selection).
    audio_confirmed_sent: bool,
    pending_resume: Option<PendingResume>,
    /// An `audioInfo` landed during the poll now running: `play` waits one
    /// poll so the route glue's startup-audio settle (which runs between
    /// polls) can select the viewer's track before any sound is heard.
    audio_info_this_poll: bool,
    window_place_retried: bool,
    last_progress_ms: u64,
}

impl<T: UriMedia, W: ExportedWindow> UriSession<T, W> {
    pub fn new(transport: T, window: W) -> Self {
        Self {
            client: UriClient::new(transport),
            handoff_token: None,
            window,
            window_id: None,
            window_live: false,
            plane_bound: false,
            clock: Clock::new(),
            state: SessionState::Idle,
            paused: false,
            begin_ms: 0,
            load_sent_ms: None,
            loaded_ms: None,
            desired_audio: None,
            selected_audio: None,
            tracks: Vec::new(),
            source_tracks: Vec::new(),
            audio_info_selected: None,
            audio_info_seen: false,
            last_audio_info_single: false,
            tracks_follow_source: false,
            resume_ms: None,
            duration_ns: 0,
            startup_seek_done: false,
            play_sent_ms: None,
            seek: None,
            queued_seek: None,
            pending_select: None,
            pending_native_refusal: None,
            last_native_text_index: None,
            terminal: None,
            terminal_since_ms: 0,
            handoff_at_ms: None,
            queued_effects: Vec::new(),
            attempt: 0,
            expectation: None,
            expectation_sent: false,
            pending_pause: None,
            play_ok_pending: None,
            playing_at_ms: None,
            awaiting_startup_audio: false,
            audio_confirmed_sent: false,
            pending_resume: None,
            audio_info_this_poll: false,
            window_place_retried: false,
            last_progress_ms: 0,
        }
    }

    pub fn state(&self) -> SessionState {
        self.state
    }

    /// The attempt number the closed diag vocabulary stamps this play with.
    pub fn attempt(&self) -> u64 {
        self.attempt
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }

    /// Whether a terminal (handoff / ended / stopped) is pending: the bus
    /// release may still be in flight while `state` still reads the live
    /// state, so glue between polls must not act on this session any more.
    pub fn is_closing(&self) -> bool {
        self.terminal.is_some()
    }

    /// Arm the startup-audio handshake: no `play` is sent until the route
    /// glue settles the startup mapping and calls
    /// [`Self::mark_startup_audio_settled`]. Route-lane plays arm this in
    /// `start_uri_inner`; direct session plays never do (default `false`).
    pub fn require_startup_audio_settle(&mut self) {
        self.awaiting_startup_audio = true;
    }

    /// Close the startup-audio handshake (every glue settle outcome: server
    /// default, already-selected, select sent — the pending selection still
    /// gates `play` via `pending_select` — or a decline that stops the play).
    pub fn mark_startup_audio_settled(&mut self) {
        self.awaiting_startup_audio = false;
    }

    pub fn awaiting_startup_audio(&self) -> bool {
        self.awaiting_startup_audio
    }

    pub fn audio_info_seen(&self) -> bool {
        self.audio_info_seen
    }

    pub fn clock(&self) -> &Clock {
        &self.clock
    }

    pub fn clock_mut(&mut self) -> &mut Clock {
        &mut self.clock
    }

    pub fn selected_audio(&self) -> Option<i64> {
        self.selected_audio
    }

    /// The service's track list as last seen, with `selected` derived from
    /// `audioInfo.track`. On the device a single-track `audioInfo` names only
    /// the current track, so when `sourceInfo` listed more tracks this is that
    /// fuller list normalized onto the `sourceInfo` descriptors with the
    /// reported current track marked selected (see `rebuild_tracks_from_source`);
    /// an explicit multi-track `audioInfo` is kept exactly as sent (its
    /// `selected` flag still follows `audioInfo.track`).
    pub fn tracks(&self) -> &[ServiceTrack] {
        &self.tracks
    }

    /// The latest `sourceInfo.audioTrackInfo` list (PID identity), for `map_tracks`.
    pub fn source_tracks(&self) -> &[ServiceTrack] {
        &self.source_tracks
    }

    /// The text tracks the TV pipeline listed in `sourceInfo` — the ones it
    /// can draw itself with `selectTrack type=text` — for the glue's
    /// native-vs-overlay decision. Empty until such a list with entries
    /// arrives.
    pub fn text_tracks(&self) -> &[SubtitleTrackInfo] {
        self.client.last_source_info_subtitles()
    }

    /// How many native text tracks the pipeline listed.
    pub fn native_text_track_count(&self) -> usize {
        self.client.last_source_info_subtitles().len()
    }

    /// A `sourceInfo` object has arrived this play (even with an empty
    /// stated subtitle list): the glue may decide the subtitle's transport.
    pub fn source_info_seen(&self) -> bool {
        self.client.source_info_seen()
    }

    /// Take a native-text refusal latched during the last poll, if any:
    /// `(track it belonged to, service code, was a selectTrack)`. Taken
    /// once; the glue answers it with its overlay fallback, never a handoff.
    pub fn take_native_text_refusal(&mut self) -> Option<(Option<i64>, i64, bool)> {
        self.pending_native_refusal.take()
    }

    /// Whether `tracks` is the fused list derived from `source_tracks` (see
    /// `rebuild_tracks_from_source`): the service list derives from
    /// `sourceInfo` — NOT from the container, whose order the service can
    /// permute — so with a container snapshot the glue still maps by
    /// descriptor and never reads this flag as container order. Only the
    /// no-snapshot fallback treats the fused rows identically (selecting the
    /// row's stated index, never running `map_tracks` over two identical
    /// lists whose duplicate PIDs/descriptors would decline an identity).
    /// An explicit multi-track `audioInfo` reads `false` and, without a
    /// snapshot, still goes through `map_tracks`.
    pub fn tracks_follow_source(&self) -> bool {
        self.tracks_follow_source
    }

    pub fn duration_ns(&self) -> i64 {
        self.duration_ns
    }

    /// Whether this play's one handoff is still unused (the token not yet consumed).
    pub fn handoff_available(&self) -> bool {
        self.handoff_token.is_some()
    }

    /// The position a handoff to the feed resumes from — the one resume answer
    /// every caller (the failure latch, the `HandedOff`/`PrepareFeed` effects and
    /// the route glue's stop-shaped handoffs) reads, so they cannot disagree.
    ///
    /// With an accepted sample it is that sample backdated by
    /// [`PREPARE_FEED_BACKOFF_MS`] (the feed's keyframe-backed landing must not
    /// re-hear seconds twice), never the interpolated display and never a
    /// runtime seek target still in flight. With **no sample yet** it is the
    /// pending seek's target, or the not-yet-sent startup (resume) seek's
    /// target: a pre-play refusal (register, window, load, audio-info
    /// deadline, track map) happens before any sample exists, and answering
    /// `None` there handed the feed off at 0:00 — discarding the resume the
    /// viewer armed and letting the feed's first `/Progress` rewrite the
    /// server's resume point to ~0. `None` means genuinely no position (a
    /// play with no resume and no sample), which the feed correctly starts
    /// at 0.
    ///
    /// The one exception to "confirmed wins" is a startup resume that has
    /// not landed yet (`startup_seek_done` false): the play starts at 0, so
    /// any sample accepted before the resume seek lands is a pre-seek sample
    /// near 0 — answering confirmed−backoff there would hand the feed off at
    /// 0 and lose the armed resume exactly as above. Until the landing, the
    /// resume target (the in-flight startup seek's target, else the armed
    /// `resume_ms`) is the answer; a runtime seek in flight after the
    /// landing keeps the confirmed sample's answer.
    pub fn handoff_position_ms(&self) -> Option<u64> {
        if !self.startup_seek_done {
            if let Some(seek) = &self.seek {
                return Some(seek.target_ms);
            }
            if let Some(resume) = self.resume_ms {
                return Some(resume);
            }
        }
        if let Some(confirmed) = self.clock.confirmed_ms() {
            return Some(confirmed.saturating_sub(PREPARE_FEED_BACKOFF_MS));
        }
        if let Some(seek) = &self.seek {
            return Some(seek.target_ms);
        }
        self.resume_ms
    }

    /// Whether this session created a window that has not been released yet.
    pub fn window_live(&self) -> bool {
        self.window_live
    }

    pub fn client(&self) -> &UriClient<T> {
        &self.client
    }

    pub fn client_mut(&mut self) -> &mut UriClient<T> {
        &mut self.client
    }

    /// Begin a play. `url` is the already-built Jellyfin direct-play URL (never logged);
    /// `desired_audio` is the *service* index the audio lane mapped the viewer's choice
    /// to (None: leave the service's own selection alone); `resume_ms` is the resume
    /// target, seeked to once `playing` lands after the first play (never before
    /// it — see `maybe_start_playback`); `duration_ns` is the route runtime written
    /// to `SHARED.duration_ns`;
    /// `container`/`video`/`audio_tracks`/`text_tracks` are the route's facts for the
    /// T2 `open` anchor (projected onto closed tokens by the serializer);
    /// `expectation` is the T15 basis evidence, when the caller gathered it.
    /// The window is created inside `poll` at `WindowReady`, after registration and
    /// before the load that names its id.
    #[allow(clippy::too_many_arguments)]
    pub fn begin(
        &mut self,
        url: String,
        app_id: &str,
        desired_audio: Option<i64>,
        resume_ms: Option<u64>,
        duration_ns: i64,
        container: &str,
        video: &str,
        audio_tracks: u32,
        text_tracks: u32,
        expectation: Option<ExpectationBasis>,
        now_ms: u64,
    ) {
        if !matches!(
            self.state,
            SessionState::Idle
                | SessionState::Ended
                | SessionState::HandedOff
                | SessionState::Released
        ) {
            // Re-beginning a live session stops it first: the LS2 registration is
            // closed, never overwritten (review 1.10).
            self.stop(now_ms);
        }
        self.window_live = false;
        self.plane_bound = false;
        self.clock.reset();
        self.paused = false;
        self.begin_ms = now_ms;
        self.load_sent_ms = None;
        self.loaded_ms = None;
        self.window_id = None;
        self.desired_audio = desired_audio;
        self.selected_audio = None;
        self.tracks.clear();
        self.source_tracks.clear();
        self.audio_info_selected = None;
        self.audio_info_seen = false;
        self.last_audio_info_single = false;
        self.tracks_follow_source = false;
        self.awaiting_startup_audio = false;
        self.audio_confirmed_sent = false;
        self.resume_ms = resume_ms;
        self.duration_ns = duration_ns;
        crate::player::SHARED.duration_ns.store(duration_ns, Relaxed);
        self.clock
            .set_duration_ms((duration_ns / 1_000_000).max(0));
        self.startup_seek_done = resume_ms.is_none();
        self.play_sent_ms = None;
        self.seek = None;
        self.queued_seek = None;
        self.pending_select = None;
        self.pending_native_refusal = None;
        self.last_native_text_index = None;
        self.terminal = None;
        self.handoff_at_ms = None;
        self.queued_effects.clear();
        self.expectation = expectation;
        self.expectation_sent = false;
        self.pending_pause = None;
        self.pending_resume = None;
        self.play_ok_pending = None;
        self.playing_at_ms = None;
        self.audio_info_this_poll = false;
        self.window_place_retried = false;
        if uri_quarantined() {
            // Quarantined for the process (red team §3): never offer URI again.
            // No attempt starts and no line is emitted (T1 is for gates, and this
            // is not one); the caller checks `uri_quarantined()` and runs feed.
            self.handoff_token = None;
            self.state = SessionState::HandedOff;
            return;
        }
        self.last_progress_ms = now_ms;
        self.attempt = nj_platform::tv::uri::diag::next_attempt();
        self.clock.set_attempt(self.attempt);
        UriDiag::Open {
            attempt: self.attempt,
            container: container_token(container),
            video: video_token(video),
            audio: audio_tracks,
            text: text_tracks,
            resume_ms,
        }
        .emit();
        self.handoff_token = Some(HandoffToken::mint());
        self.state = SessionState::Registering;
        self.client
            .begin_register(url, app_id.to_owned(), self.attempt, now_ms);
    }

    /// The descriptor `sourceInfo` states for service track `index`, if it has
    /// one (the T8 `got` side: an independent source, never the want side).
    fn got_descriptor_of(&self, index: i64) -> Option<(&'static str, u32)> {
        self.source_tracks
            .iter()
            .find(|t| t.index == index)
            .map(|t| (codec_class_token(&t.codec), t.channels))
            .or_else(|| self.descriptor_of(index))
    }

    /// The descriptor of service track `index` as closed tokens, for T7/T8 lines.
    fn descriptor_of(&self, index: i64) -> Option<(&'static str, u32)> {
        self.tracks
            .iter()
            .find(|t| t.index == index)
            .map(|t| (codec_class_token(&t.codec), t.channels))
    }

    /// Expand a one-track `audioInfo` report onto the `sourceInfo` list.
    ///
    /// On the device `audioInfo` carries only the track currently in use
    /// (`{"track":0,"mediaId":…}` — often with no codec or channels at all, so
    /// its descriptor reads `other/n`), while `sourceInfo`'s
    /// `programInfo[].audioTrackInfo` lists every audio track in the file.
    /// EVERY single-track report is normalized this way — the first one, a
    /// confirmation after `selectTrack`, one arriving in `Playing` — so a
    /// later single report never shrinks `tracks` back to one row or leaves
    /// stale `selected` flags: the list is rebuilt from the `sourceInfo`
    /// rows (codec / channels / language / PID) with the latest reported
    /// current index selected (none when `audioInfo` named none). Rebuilding
    /// an already-full list just refreshes those flags — idempotent in
    /// shape. An explicit multi-track `audioInfo` (`last_audio_info_single`
    /// false), or a `sourceInfo` list of zero or one, is left exactly as
    /// sent. While a rebuild stands, `tracks_follow_source` is true (the two
    /// service lists are then identical by construction; the route glue maps
    /// a container ordinal onto them by snapshot descriptor when it has one,
    /// and only falls back to the row identity without one); any round that
    /// does not rebuild clears it.
    fn rebuild_tracks_from_source(&mut self) {
        if !self.last_audio_info_single || self.source_tracks.len() <= 1 {
            // Not fused: either the last report was an explicit list kept as
            // sent, or no fuller `sourceInfo` list exists yet to fuse onto.
            // `poll` calls this every round, so re-asserting `false` here
            // keeps the flag true only while the rebuilt list actually stands.
            self.tracks_follow_source = false;
            return;
        }
        let current = self.audio_info_selected;
        self.tracks = self
            .source_tracks
            .iter()
            .map(|t| ServiceTrack {
                index: t.index,
                codec: t.codec.clone(),
                channels: t.channels,
                lang: t.lang.clone(),
                pid: t.pid,
                selected: current.is_some_and(|index| index == t.index),
            })
            .collect();
        self.tracks_follow_source = true;
    }

    /// The deferred T8 `audio confirmed via=audioinfo` (+ T15 with it), once
    /// per play, only when the selection it describes is actually settled:
    /// `audioInfo` seen, loaded, the startup mapping concluded (route lane),
    /// no `selectTrack` in flight, and a confirmed `selected_audio` whose
    /// descriptor the (possibly fused) track list can state. Emitting it in
    /// the `AudioInfo` branch itself was the device-log bug: it fired before
    /// `loadCompleted`, before `sourceInfo`, and before the glue's mapping,
    /// with the bare report's `other/n`, and the once-latches kept the wrong
    /// line forever. A selection confirmed by `trackSelected` speaks through
    /// `on_track_selected` instead and sets `audio_confirmed_sent`, so this
    /// deferred line never doubles it.
    fn maybe_emit_audio_confirmed(&mut self) {
        if self.audio_confirmed_sent
            || !self.audio_info_seen
            || self.awaiting_startup_audio
            || self.pending_select.is_some()
            || self.terminal.is_some()
        {
            return;
        }
        if !matches!(
            self.state,
            SessionState::Loaded
                | SessionState::Mapped
                | SessionState::Selected
                | SessionState::PlaySent
                | SessionState::Playing
        ) {
            return;
        }
        let Some(selected) = self.selected_audio else {
            return;
        };
        let Some(descriptor) = self.descriptor_of(selected) else {
            return;
        };
        self.audio_confirmed_sent = true;
        UriDiag::Audio {
            attempt: self.attempt,
            outcome: nj_platform::tv::uri::diag::AudioOutcome::Confirmed,
            index: selected,
            want: Some(descriptor),
            got: Some(descriptor),
            via: "audioinfo",
        }
        .emit();
        self.emit_expectation();
    }

    /// T15, once per play, immediately after the audio selection is confirmed.
    /// There is no positive bitstream outcome anywhere: this states an expectation.
    fn emit_expectation(&mut self) {
        if self.expectation_sent {
            return;
        }
        let Some(basis) = self.expectation else {
            return;
        };
        let Some(selected) = self.selected_audio else {
            return;
        };
        let audio = self
            .descriptor_of(selected)
            .map_or("none", |(class, _)| class);
        self.expectation_sent = true;
        UriDiag::Expectation {
            attempt: self.attempt,
            audio,
            basis,
        }
        .emit();
    }

    /// Drive the machine: drain the client, walk transitions, enforce deadlines, and
    /// settle a pending terminal release. The pump calls this every frame with the
    /// main-thread token (the window verbs run under it). Returns the effects to act on.
    pub fn poll(&mut self, now_ms: u64, mt: &MainThread) -> Vec<UriEffect> {
        self.audio_info_this_poll = false;
        let mut effects: Vec<UriEffect> = Vec::new();
        if self.state == SessionState::Idle
            || matches!(
                self.state,
                SessionState::Ended | SessionState::HandedOff | SessionState::Released
            )
        {
            return effects;
        }
        let events = self.client.poll(now_ms);
        // A refused native text command latches here instead of arriving as
        // a fatal `UriEvent::Error`: speak its T7 (the grammar already admits
        // `kind=text`) and hand the latch to the glue, which falls back to
        // the overlay renderer. The play itself is untouched.
        if let Some((index, code, select)) = self.client.take_native_text_refusal() {
            self.pending_native_refusal = Some((index, code, select));
            // Only a select refusal speaks T7: an enable/disable refusal is
            // not a selectTrack outcome, and labelling it one would misname
            // the track it belonged to. The glue still answers it (once).
            if select {
                if let Some(track) = index.or(self.last_native_text_index) {
                    if track >= 0 {
                        UriDiag::Select {
                            attempt: self.attempt,
                            outcome: nj_platform::tv::uri::diag::SelectOutcome::Refused,
                            kind: "text",
                            index: track,
                            code: Some(code),
                            reason: None,
                        }
                        .emit();
                    }
                }
            }
        }
        if !self.client.last_source_info_tracks().is_empty() {
            self.source_tracks = self.client.last_source_info_tracks().to_vec();
        }
        // A `sourceInfo` list that landed after the `audioInfo` still expands
        // a single current-track report before this poll's events (and the
        // route glue's startup settle between polls) read the track list.
        self.rebuild_tracks_from_source();
        if self.terminal.is_some() {
            self.settle_terminal(now_ms, mt, &mut effects);
            return effects;
        }
        if self.client.phase() == ClientPhase::Failed {
            self.fail("service-failed", now_ms);
            self.settle_terminal(now_ms, mt, &mut effects);
            return effects;
        }
        // Registration settled: make the window (the existing owner, via the sink)
        // before the load names its id, and place it on the canvas at once.
        if self.client.phase() == ClientPhase::Registered && self.state == SessionState::Registering {
            self.window_id = self.window.create(mt);
            self.window_live = self.window_id.is_some();
            if !self.window_live {
                // No window, no load: a load without windowId can reach `Playing`
                // picture-less (the mute-silence class). Decline here; the T4
                // `unconfirmed step=create` line follows in the else branch below
                // and the send_load arm is terminal-guarded.
                self.fail("window-unconfirmed", now_ms);
            }
            if self.window_live {
                self.place_window(mt, None, now_ms);
            } else {
                UriDiag::Window {
                    attempt: self.attempt,
                    placed: false,
                    step: "create",
                    src_w: 0,
                    src_h: 0,
                    rv: 0,
                }
                .emit();
            }
            self.state = SessionState::WindowReady;
        }
        if self.terminal.is_none()
            && self.state == SessionState::WindowReady
            && self.client.phase() == ClientPhase::Registered
        {
            let window_id = self.window_id.clone();
            // A refusal here is the client's ladder speaking (climb or fail); the next
            // Registered phase re-enters this arm with the same window held.
            let _ = self.client.send_load(window_id, now_ms);
            if self.client.phase() == ClientPhase::Loading {
                self.load_sent_ms = Some(now_ms);
            }
        }
        for event in events {
            if self.terminal.is_some() {
                break;
            }
            self.on_event(event, now_ms, mt);
        }
        if self.terminal.is_none() && self.client.phase() == ClientPhase::Failed {
            self.fail("service-failed", now_ms);
        }
        if self.terminal.is_none() {
            if self.client.phase() == ClientPhase::Loading {
                let since = self.client.phase_since_ms();
                if self.load_sent_ms.is_none_or(|sent| since > sent) {
                    self.load_sent_ms = Some(since);
                }
            }
            // The deferred T8/T15: after this poll's events, before any play
            // this poll sends — and only once the glue's between-polls settle
            // has concluded (`awaiting_startup_audio` false).
            self.maybe_emit_audio_confirmed();
            self.maybe_start_playback(now_ms);
            self.check_timeouts(now_ms);
            #[cfg(feature = "devtriggers")]
            if self.state == SessionState::Playing
                && !self.paused
                && now_ms.saturating_sub(self.last_progress_ms) >= 10_000
            {
                self.last_progress_ms = now_ms;
                UriDiag::Progress {
                    attempt: self.attempt,
                    pos_ms: self.clock.confirmed_ms().unwrap_or(0),
                }
                .emit();
            }
        }
        effects.extend(self.queued_effects.drain(..));
        if self.terminal.is_some() {
            self.settle_terminal(now_ms, mt, &mut effects);
        }
        effects
    }

    fn on_event(&mut self, event: UriEvent, now_ms: u64, mt: &MainThread) {
        match event {
            UriEvent::LoadCompleted => {
                if matches!(self.state, SessionState::Registering | SessionState::WindowReady) {
                    self.state = SessionState::Loaded;
                    self.loaded_ms = Some(now_ms);
                }
                self.settle_desired_audio(now_ms);
            }
            UriEvent::AudioInfo { tracks } => {
                // An empty report carries nothing: it must not clear the
                // track list (or un-see `audioInfo`) a fuller report built.
                if !tracks.is_empty() {
                    self.audio_info_this_poll = true;
                    self.audio_info_seen = true;
                    self.last_audio_info_single = tracks.len() == 1;
                    // Remember the current-track index this report named
                    // before any rebuild from `sourceInfo`, so a `sourceInfo`
                    // landing in a later poll can still expand the report.
                    self.audio_info_selected = tracks
                        .iter()
                        .find(|track| track.selected)
                        .map(|track| track.index);
                    self.tracks = tracks;
                    // Normalize BEFORE choosing `selected_audio` (and before
                    // the deferred T8/T15 can ever read a descriptor): a
                    // single current-track report is rebuilt onto the
                    // `sourceInfo` rows whenever that list is fuller.
                    self.rebuild_tracks_from_source();
                    if self.state == SessionState::Loaded {
                        self.state = SessionState::Mapped;
                    }
                    // Record the service-selected track only. T8/T15 are NOT
                    // emitted here: they wait for `loadCompleted`, the
                    // concluded startup mapping and a confirmed selection
                    // (`maybe_emit_audio_confirmed`, or `on_track_selected`
                    // for a selection that had to be sent).
                    if self.desired_audio.is_none() && self.selected_audio.is_none() {
                        if let Some(current) = self.tracks.iter().find(|track| track.selected) {
                            self.selected_audio = Some(current.index);
                        }
                    }
                    self.settle_desired_audio(now_ms);
                }
            }
            UriEvent::VideoInfo { width, height } => {
                // Evidence of size, never of a picture: no seen_frame here.
                if self.window_live {
                    self.place_window(mt, Some((width, height)), now_ms);
                }
            }
            UriEvent::TrackSelected {
                kind: TrackKind::Audio,
                index,
            } => self.on_track_selected(index, now_ms),
            UriEvent::TrackSelected { .. } => {}
            UriEvent::CurrentTime { ms, epoch } => {
                // Epoch-gated publish (D2): the event's epoch, never ours — a
                // rejected (stale/discarded) sample confirms no resume and writes
                // no playpos.
                if !self.clock.publish_confirmed(epoch, ms, now_ms) {
                    return;
                }
                if let Some(confirmed) = self.clock.confirmed_ms() {
                    crate::player::SHARED
                        .playpos_ns
                        .store((confirmed as i64).saturating_mul(1_000_000), Relaxed);
                }
                if let Some(sent) = self.play_ok_pending.take() {
                    self.playing_at_ms = None;
                    UriDiag::Play {
                        attempt: self.attempt,
                        outcome: nj_platform::tv::uri::diag::PlayOutcome::Ok,
                        ms: now_ms.saturating_sub(sent),
                        pos_ms: self.clock.confirmed_ms(),
                    }
                    .emit();
                }
                if let Some(pending) = self.pending_resume.take() {
                    self.paused = false;
                    UriDiag::Control {
                        attempt: self.attempt,
                        verb: "resume",
                        done: true,
                        target_ms: pending.target_ms,
                        got_ms: self.clock.confirmed_ms(),
                        ms: None,
                        discarded: None,
                        after_ms: None,
                    }
                    .emit();
                }
                self.on_current_time_after_seek(now_ms);
                // First-picture evidence is an accepted sample in `Playing` —
                // never the window place (a bound plane showing nothing) and
                // never `VideoInfo` (size only). A sample that lands a runtime
                // seek counts here too: `on_current_time_after_seek` has just
                // returned the session to `Playing`.
                if self.state == SessionState::Playing {
                    crate::player::SHARED.seen_frame.store(true, Relaxed);
                }
            }
            UriEvent::SeekDone { .. } => {
                if self.seek.is_some() {
                    self.clock.on_seek_done(now_ms);
                    if let Some(seek) = self.seek.as_mut() {
                        seek.seek_done = true;
                    }
                }
            }
            UriEvent::Playing => self.on_playing(now_ms),
            UriEvent::Paused => {
                if self.pending_pause.take().is_some() {
                    let pos = self.clock.now_ms(now_ms).unwrap_or(0);
                    UriDiag::Control {
                        attempt: self.attempt,
                        verb: "pause",
                        done: true,
                        target_ms: pos,
                        got_ms: Some(pos),
                        ms: None,
                        discarded: None,
                        after_ms: None,
                    }
                    .emit();
                } else if self.state == SessionState::Playing && !self.paused {
                    self.paused = true;
                    self.clock.on_paused(now_ms);
                }
            }
            UriEvent::BufferingStart => self.clock.on_buffering_start(now_ms),
            UriEvent::BufferingEnd => {
                if !self.paused {
                    self.clock.on_buffering_end(now_ms);
                }
            }
            UriEvent::EndOfStream => {
                self.clock.on_end_of_stream(now_ms);
                if self.duration_ns > 0 {
                    crate::player::SHARED.ended.store(true, Relaxed);
                }
                self.begin_terminal(Terminal::Ended, now_ms);
            }
            UriEvent::Error { code, .. } => {
                let pending_select = self.pending_select.take();
                if let Some(pending) = &pending_select {
                    UriDiag::Select {
                        attempt: self.attempt,
                        outcome: nj_platform::tv::uri::diag::SelectOutcome::Refused,
                        kind: "audio",
                        index: pending.index,
                        code: Some(code),
                        reason: None,
                    }
                    .emit();
                }
                let stage = if pending_select.is_some() {
                    Stage::Select
                } else if self.seek.is_some() {
                    Stage::Seek
                } else if self.play_sent_ms.is_some() {
                    Stage::Play
                } else if self.loaded_ms.is_none() {
                    Stage::Load
                } else {
                    Stage::Unknown
                };
                UriDiag::ServiceError {
                    attempt: self.attempt,
                    code,
                    stage,
                }
                .emit();
                self.fail("service-error", now_ms);
            }
            UriEvent::UnloadCompleted => {}
        }
    }

    fn on_current_time_after_seek(&mut self, now_ms: u64) {
        let landed = self
            .seek
            .as_ref()
            .is_some_and(|seek| seek.seek_done && !self.clock.awaiting_anchor());
        if !landed {
            return;
        }
        let seek = self.seek.take().expect("seek present");
        if let Some(queued) = self.queued_seek.take().filter(|q| *q != seek.target_ms) {
            UriDiag::Control {
                attempt: self.attempt,
                verb: "seek",
                done: true,
                target_ms: seek.target_ms,
                got_ms: self.clock.confirmed_ms(),
                ms: Some(now_ms.saturating_sub(seek.sent_ms)),
                discarded: Some(self.clock.discarded()),
                after_ms: None,
            }
            .emit();
            // A landed startup resume settles the startup seek even when a
            // queued runtime seek supersedes it from here: the queued seek is
            // an ordinary runtime seek, never a second startup resume.
            if seek.startup_resume {
                self.startup_seek_done = true;
            }
            match self.client.seek(queued, now_ms) {
                Ok(_) => {
                    self.clock.begin_seek(queued, now_ms);
                    crate::player::SHARED.seeking.store(true, Relaxed);
                    self.seek = Some(SeekNow {
                        target_ms: queued,
                        sent_ms: now_ms,
                        startup_resume: false,
                        seek_done: false,
                    });
                    self.state = SessionState::Seeking;
                }
                Err(_) => self.fail("seek-refused", now_ms),
            }
            return;
        }
        UriDiag::Control {
            attempt: self.attempt,
            verb: "seek",
            done: true,
            target_ms: seek.target_ms,
            got_ms: self.clock.confirmed_ms(),
            ms: Some(now_ms.saturating_sub(seek.sent_ms)),
            discarded: Some(self.clock.discarded()),
            after_ms: None,
        }
        .emit();
        self.startup_seek_done = true;
        crate::player::SHARED.seeking.store(false, Relaxed);
        // Every landed seek returns to `Playing`: a runtime seek started
        // there, and a startup resume seek is only ever sent after `play`
        // and its `playing` already landed (see `on_playing`) — its landing
        // must never route back to `Loaded` to send a second `play`.
        self.state = SessionState::Playing;
    }

    /// Place the window, with the red-team §2 rule: an `rv=0` retries once on the
    /// canvas source; a second refusal declines the play (handoff) — never enter
    /// `Playing` on an unconfirmed plane. Degenerate coded sizes are clamped by
    /// `placement()` and a zero size never overwrites a good source.
    fn place_window(&mut self, mt: &MainThread, coded: Option<(u32, u32)>, now_ms: u64) {
        let (src_w, src_h) = {
            let p = nj_platform::tv::uri::placement(coded);
            (p.src_w as u32, p.src_h as u32)
        };
        let rv = self.window.place(mt, coded);
        UriDiag::Window {
            attempt: self.attempt,
            placed: rv != 0,
            step: "place",
            src_w,
            src_h,
            rv,
        }
        .emit();
        if rv != 0 {
            self.window_place_retried = false;
            if !self.plane_bound {
                self.plane_bound = true;
                // Plane bound, not a picture: `seen_frame` waits for the first
                // accepted sample in `Playing`.
                self.queued_effects.push(UriEffect::PlaneBound { bound: true });
            }
            return;
        }
        if self.window_place_retried {
            self.fail("window-unconfirmed", now_ms);
            return;
        }
        self.window_place_retried = true;
        let rv = self.window.place(mt, None);
        UriDiag::Window {
            attempt: self.attempt,
            placed: rv != 0,
            step: "rv0",
            src_w: nj_platform::tv::uri::CANVAS.0,
            src_h: nj_platform::tv::uri::CANVAS.1,
            rv,
        }
        .emit();
        if rv != 0 {
            self.window_place_retried = false;
            if !self.plane_bound {
                self.plane_bound = true;
                self.queued_effects.push(UriEffect::PlaneBound { bound: true });
            }
            return;
        }
        if rv == 0 {
            self.fail("window-unconfirmed", now_ms);
        }
    }

    fn on_playing(&mut self, now_ms: u64) {
        if let Some(sent) = self.play_sent_ms.take() {
            // T10's decisive field is the first currentTime (`pos`): emit on it,
            // not here, where confirmed is almost always still None.
            self.play_ok_pending = Some(sent);
            self.playing_at_ms = Some(now_ms);
            self.state = SessionState::Playing;
            // A resume confirms only on the first currentTime after it (red team
            // §1): until then the session still reads paused, whatever `playing`
            // said. The clock rebases now; the confirming sample re-anchors it.
            if self.pending_resume.is_none() {
                self.paused = false;
            }
            self.last_progress_ms = now_ms;
            self.clock.on_playing(now_ms);
            // Startup resume, now that `playing` has confirmed the play: send
            // the resume seek immediately — in this same event, before any
            // later `currentTime` in the stream is handled — and go to
            // `Seeking`. A seek sent before `play` (in `Loaded`) never
            // confirms on the device: the service emits no `seekDone` and no
            // `currentTime` for it, so the old seek-before-play startup timed
            // out at 15 s and handed every resumed play to the feed, while
            // the reverse order (play, then seek) is the one runtime seeks
            // already prove. `begin_seek` now discards every pre-seek sample
            // near 0 until the landing, so the pending T10 above can only
            // speak on the landing sample (its `pos` near the target), never
            // on a 0 sampled between `playing` and the seek. No second
            // `play` is sent: `play_sent_ms` is taken, the state leaves
            // `Playing` for `Seeking`, and the landing returns to `Playing`.
            if !self.startup_seek_done {
                if let Some(target) = self.resume_ms {
                    match self.client.seek(target, now_ms) {
                        Ok(_) => {
                            self.clock.begin_seek(target, now_ms);
                            crate::player::SHARED.seeking.store(true, Relaxed);
                            self.seek = Some(SeekNow {
                                target_ms: target,
                                sent_ms: now_ms,
                                startup_resume: true,
                                seek_done: false,
                            });
                            self.state = SessionState::Seeking;
                        }
                        Err(_) => self.fail("seek-refused", now_ms),
                    }
                } else {
                    self.startup_seek_done = true;
                }
            }
        } else if self.state == SessionState::Playing && !self.paused {
            // A duplicate `playing` while already playing is harmless.
        } else if self.state == SessionState::Seeking
            && (self.play_ok_pending.is_some()
                || self.seek.as_ref().is_some_and(|seek| seek.startup_resume))
        {
            // A duplicate `playing` while the startup resume seek is in
            // flight: the play it confirms has already landed once above, so
            // this is that same play speaking again, not an unsolicited one.
            // Harmless exactly like the `Playing` duplicate — and it must not
            // touch the clock, whose seek freeze the landing still owns.
        } else {
            // Plan rule: `playing` without a `play` we sent is a failure, not a success.
            UriDiag::Play {
                attempt: self.attempt,
                outcome: nj_platform::tv::uri::diag::PlayOutcome::Unsolicited,
                ms: 0,
                pos_ms: self.clock.confirmed_ms(),
            }
            .emit();
            self.fail("unsolicited-playing", now_ms);
        }
    }

    fn on_track_selected(&mut self, index: i64, now_ms: u64) {
        let Some(pending) = self.pending_select.take() else {
            return;
        };
        let (want, got) = (self.descriptor_of(pending.index), self.got_descriptor_of(index));
        if pending.index != index || (want.is_some() && got.is_some() && want != got) {
            UriDiag::Audio {
                attempt: self.attempt,
                outcome: nj_platform::tv::uri::diag::AudioOutcome::Mismatch,
                index,
                want,
                got,
                via: "trackselected",
            }
            .emit();
            self.fail("track-select-mismatch", now_ms);
            return;
        }
        UriDiag::Audio {
            attempt: self.attempt,
            outcome: nj_platform::tv::uri::diag::AudioOutcome::Confirmed,
            index,
            want,
            got,
            via: "trackselected",
        }
        .emit();
        // This confirmation spoke the T8 for the selection: the deferred
        // `via=audioinfo` line must not repeat it for the same selection.
        self.audio_confirmed_sent = true;
        self.selected_audio = Some(index);
        self.emit_expectation();
        if matches!(self.state, SessionState::Loaded | SessionState::Mapped) {
            self.state = SessionState::Selected;
        }
        if pending.resume_after {
            self.send_play(now_ms);
        }
    }

    /// After `audioInfo`: settle the desired audio without a wire call when the service
    /// already selected it, else send the one verified `selectTrack`. Verification is
    /// the follow-up `audioInfo`/`trackSelected` agreeing on the chosen index (the
    /// client's attribution); a mismatch or an error fails to handoff.
    fn settle_desired_audio(&mut self, now_ms: u64) {
        let Some(desired) = self.desired_audio else {
            return;
        };
        if self.tracks.is_empty() {
            return;
        }
        if self.selected_audio == Some(desired) || self.pending_select.is_some() {
            return;
        }
        if !matches!(self.state, SessionState::Loaded | SessionState::Mapped | SessionState::Selected) {
            return;
        }
        let already = self.tracks.iter().any(|t| t.index == desired && t.selected);
        if already {
            self.selected_audio = Some(desired);
            self.state = SessionState::Selected;
            UriDiag::Select {
                attempt: self.attempt,
                outcome: nj_platform::tv::uri::diag::SelectOutcome::Skipped,
                kind: "audio",
                index: desired,
                code: None,
                reason: Some(nj_platform::tv::uri::diag::SelectSkipReason::AlreadySelected),
            }
            .emit();
            // No T8/T15 here either: the deferred emitter speaks for this
            // selection once its conditions hold (this poll's hook, after
            // the events, when the startup mapping has concluded).
            return;
        }
        match self.client.select_track(TrackKind::Audio, desired, now_ms) {
            Ok(_) => {
                UriDiag::Select {
                    attempt: self.attempt,
                    outcome: nj_platform::tv::uri::diag::SelectOutcome::Sent,
                    kind: "audio",
                    index: desired,
                    code: None,
                    reason: None,
                }
                .emit();
                self.pending_select = Some(PendingSelect {
                    index: desired,
                    sent_ms: now_ms,
                    resume_after: false,
                });
            }
            Err(_) => {
                UriDiag::Select {
                    attempt: self.attempt,
                    outcome: nj_platform::tv::uri::diag::SelectOutcome::Refused,
                    kind: "audio",
                    index: desired,
                    code: None,
                    reason: None,
                }
                .emit();
                self.fail("track-select-refused", now_ms);
            }
        }
    }

    /// The startup sequence once loaded: track (settled by `audioInfo`), then
    /// `play`. A resume position is seeked to only after that play's `playing`
    /// lands (in `on_playing`, which sends the seek in the same event) — never
    /// before the first play: device evidence (LG G5/webOS 25) shows a seek
    /// sent in `Loaded` never confirms (no `seekDone`, no `currentTime`), so
    /// seek-before-play timed out at 15 s and handed every resumed play to
    /// the feed, while runtime seeks in `Playing` land normally. The first
    /// frames may therefore start at 0 briefly before the resume seek lands.
    fn maybe_start_playback(&mut self, now_ms: u64) {
        if self.terminal.is_some() || self.play_sent_ms.is_some() || self.seek.is_some() {
            return;
        }
        if !matches!(
            self.state,
            SessionState::Loaded | SessionState::Mapped | SessionState::Selected
        ) {
            return;
        }
        // Never play before `audioInfo`: with no track list there is nothing to
        // select against, so the viewer would hear the service default and
        // then a hot-switch. `audio_info_seen` is its own fact: a `tracks`
        // list derived from `sourceInfo` alone never satisfies it. The poll
        // that carries the first `audioInfo` also waits — the route glue
        // settles its startup mapping between polls — and a selection already
        // sent (ours or the glue's) must verify first.
        // `check_timeouts` bounds the wait (`PLAY_TIMEOUT_MS` from loaded).
        if self.tracks.is_empty()
            || !self.audio_info_seen
            || self.audio_info_this_poll
            || self.pending_select.is_some()
        {
            return;
        }
        // The startup handshake: on the route lane the glue's mapping runs
        // between polls, after this poll's events — without this gate the
        // poll that lands `loadCompleted` (with `audioInfo` already seen in
        // an earlier one) sent `play` before the glue ever mapped, and the
        // mapping could then only hot-switch in `Playing`. While awaiting,
        // a `sourceInfo` list must also have arrived for the glue to map
        // against (its settle does not conclude without one, except the
        // server-default case which closes the handshake itself); the
        // `awaiting` timeout in `check_timeouts` bounds that wait.
        if self.awaiting_startup_audio {
            return;
        }
        if self.desired_audio.is_some() && self.selected_audio.is_none() {
            return;
        }
        // No startup seek here, before or after the audio gates: with a
        // resume armed the seek follows `playing` (see `on_playing`), so
        // this entry point only ever sends the play — after the track
        // mapping above has settled, exactly as a no-resume play does.
        self.send_play(now_ms);
    }

    fn send_play(&mut self, now_ms: u64) {
        if self.paused {
            self.clock.bump_generation();
        }
        match self.client.play(now_ms) {
            Ok(_) => {
                self.play_sent_ms = Some(now_ms);
                self.state = SessionState::PlaySent;
            }
            Err(_) => self.fail("play-refused", now_ms),
        }
    }

    fn check_timeouts(&mut self, now_ms: u64) {
        if self.terminal.is_some() {
            return;
        }
        // Pause deadline (red team §1): a pause is *assumed* once the clock has been
        // frozen 3 s with no `paused` event — a real case on this service. It is
        // never a handoff: the freeze is already the safe state.
        if let Some(sent) = self.pending_pause {
            if now_ms.saturating_sub(sent) >= PAUSE_ASSUME_MS {
                self.pending_pause = None;
                let pos = self.clock.now_ms(now_ms).unwrap_or(0);
                UriDiag::Control {
                    attempt: self.attempt,
                    verb: "pause",
                    done: true,
                    target_ms: pos,
                    got_ms: Some(pos),
                    ms: Some(now_ms.saturating_sub(sent)),
                    discarded: None,
                    after_ms: None,
                }
                .emit();
            }
        }
        if let Some(pending) = self.pending_resume {
            if now_ms.saturating_sub(pending.sent_ms) > PLAY_TIMEOUT_MS {
                UriDiag::Control {
                    attempt: self.attempt,
                    verb: "resume",
                    done: false,
                    target_ms: pending.target_ms,
                    got_ms: self.clock.confirmed_ms(),
                    ms: Some(now_ms.saturating_sub(pending.sent_ms)),
                    discarded: None,
                    after_ms: Some(now_ms.saturating_sub(pending.sent_ms)),
                }
                .emit();
                self.fail("play-timeout", now_ms);
                return;
            }
        }
        let due = |limit: u64, since: u64| now_ms.saturating_sub(since) > limit;
        if self.loaded_ms.is_none() {
            match self.client.phase() {
                ClientPhase::Loading => {
                    let since = self.load_sent_ms.unwrap_or(self.begin_ms);
                    if due(LOAD_TIMEOUT_MS, since) {
                        self.fail("load-timeout", now_ms);
                    }
                    return;
                }
                ClientPhase::Registering | ClientPhase::Registered => {
                    if due(REGISTER_TIMEOUT_MS, self.begin_ms) {
                        self.fail("register-timeout", now_ms);
                    }
                    return;
                }
                _ => {}
            }
        }
        match self.state {
            SessionState::Loaded | SessionState::Mapped => {
                if self.tracks.is_empty() {
                    // No `audioInfo` ever arrived, so no `play` was sent and no
                    // PlaySent deadline exists — this is that deadline: the
                    // wait for the track list is bounded by PLAY_TIMEOUT_MS
                    // from loaded, then the one handoff (never a default-track
                    // play confirmed by nobody).
                    if due(PLAY_TIMEOUT_MS, self.loaded_ms.unwrap_or(self.begin_ms)) {
                        UriDiag::Audio {
                            attempt: self.attempt,
                            outcome: nj_platform::tv::uri::diag::AudioOutcome::Absent,
                            index: self.desired_audio.unwrap_or(0),
                            want: None,
                            got: None,
                            via: "audioinfo",
                        }
                        .emit();
                        self.fail("play-timeout", now_ms);
                    }
                } else if self.awaiting_startup_audio {
                    // `audioInfo` landed but the route glue's startup mapping
                    // never concluded — almost always because `sourceInfo`
                    // never arrived for it to map against. Same loaded
                    // deadline as the wait above: handoff, never a hang in
                    // `Loaded` and never an unmapped default-track play.
                    if due(PLAY_TIMEOUT_MS, self.loaded_ms.unwrap_or(self.begin_ms)) {
                        self.fail("play-timeout", now_ms);
                    }
                } else if let Some(pending) = &self.pending_select {
                    // A selection was sent (the desired-audio settle or the
                    // route glue's startup mapping) and never verified: the
                    // same deadline, whatever the state name is while it flies.
                    if due(PLAY_TIMEOUT_MS, pending.sent_ms) {
                        UriDiag::Select {
                            attempt: self.attempt,
                            outcome: nj_platform::tv::uri::diag::SelectOutcome::Unconfirmed,
                            kind: "audio",
                            index: pending.index,
                            code: None,
                            reason: None,
                        }
                        .emit();
                        self.fail("track-select-timeout", now_ms);
                    }
                } else if self.desired_audio.is_some() && self.selected_audio.is_none() {
                    if let Some(pending) = &self.pending_select {
                        if due(PLAY_TIMEOUT_MS, pending.sent_ms) {
                            UriDiag::Select {
                                attempt: self.attempt,
                                outcome: nj_platform::tv::uri::diag::SelectOutcome::Unconfirmed,
                                kind: "audio",
                                index: pending.index,
                                code: None,
                                reason: None,
                            }
                            .emit();
                            self.fail("track-select-timeout", now_ms);
                        }
                    } else if due(PLAY_TIMEOUT_MS, self.loaded_ms.unwrap_or(self.begin_ms)) {
                        UriDiag::Audio {
                            attempt: self.attempt,
                            outcome: nj_platform::tv::uri::diag::AudioOutcome::Absent,
                            index: self.desired_audio.unwrap_or(0),
                            want: None,
                            got: None,
                            via: "audioinfo",
                        }
                        .emit();
                        self.fail("track-select-timeout", now_ms);
                    }
                }
            }
            SessionState::Selected => {
                if let Some(pending) = &self.pending_select {
                    if due(PLAY_TIMEOUT_MS, pending.sent_ms) {
                        UriDiag::Select {
                            attempt: self.attempt,
                            outcome: nj_platform::tv::uri::diag::SelectOutcome::Unconfirmed,
                            kind: "audio",
                            index: pending.index,
                            code: None,
                            reason: None,
                        }
                        .emit();
                        self.fail("track-select-timeout", now_ms);
                    }
                }
            }
            SessionState::Seeking => {
                if let Some(seek) = &self.seek {
                    if due(SEEK_TIMEOUT_MS, seek.sent_ms) {
                        UriDiag::Control {
                            attempt: self.attempt,
                            verb: "seek",
                            done: false,
                            target_ms: seek.target_ms,
                            got_ms: None,
                            ms: Some(now_ms.saturating_sub(seek.sent_ms)),
                            discarded: Some(self.clock.discarded()),
                            after_ms: Some(now_ms.saturating_sub(seek.sent_ms)),
                        }
                        .emit();
                        self.fail("seek-timeout", now_ms);
                    }
                }
            }
            SessionState::PlaySent => {
                if let Some(sent) = self.play_sent_ms {
                    if due(PLAY_TIMEOUT_MS, sent) {
                        UriDiag::Play {
                            attempt: self.attempt,
                            outcome: nj_platform::tv::uri::diag::PlayOutcome::Unconfirmed,
                            ms: now_ms.saturating_sub(sent),
                            pos_ms: self.clock.confirmed_ms(),
                        }
                        .emit();
                        self.fail("play-timeout", now_ms);
                    }
                }
            }
            SessionState::Playing => {
                // `playing` landed but no accepted `currentTime` followed:
                // T10 (`play ok`, with its decisive `pos`) never spoke and
                // nothing else bounded the wait — the play sat in `Playing`
                // forever, picture-less. Same deadline, from `playing`.
                if self.play_ok_pending.is_some() {
                    if let Some(since) = self.playing_at_ms {
                        if due(PLAY_TIMEOUT_MS, since) {
                            UriDiag::Play {
                                attempt: self.attempt,
                                outcome: nj_platform::tv::uri::diag::PlayOutcome::Unconfirmed,
                                ms: now_ms.saturating_sub(since),
                                pos_ms: self.clock.confirmed_ms(),
                            }
                            .emit();
                            self.fail("play-timeout", now_ms);
                            return;
                        }
                    }
                }
                if let Some(pending) = &self.pending_select {
                    if due(PLAY_TIMEOUT_MS, pending.sent_ms) {
                        UriDiag::Select {
                            attempt: self.attempt,
                            outcome: nj_platform::tv::uri::diag::SelectOutcome::Unconfirmed,
                            kind: "audio",
                            index: pending.index,
                            code: None,
                            reason: None,
                        }
                        .emit();
                        self.fail("track-select-timeout", now_ms);
                    }
                }
            }
            _ => {}
        }
    }

    fn fail(&mut self, reason: &'static str, now_ms: u64) {
        if self.terminal.is_some() {
            return;
        }
        // Latch the feed resume position BEFORE the clock freezes: the display
        // clock's answer here is 0/None pre-play (no anchor yet), where the
        // resume/seek target is the position that must survive — see
        // `handoff_position_ms`.
        self.handoff_at_ms = self.handoff_position_ms();
        self.clock.on_handoff(now_ms);
        // Prepared handoff (v3), gated by the linear token (v5 D1): consumed here,
        // exactly once; without it there is nothing to prepare. The prepare
        // position is the same latched resume position: confirmed − backoff with
        // a sample, the exact target without one.
        if self.handoff_token.take().is_some() {
            let prepare = self.handoff_at_ms;
            self.queued_effects.push(UriEffect::PrepareFeed {
                position_ms: prepare,
            });
        }
        self.begin_terminal(Terminal::HandedOff(reason), now_ms);
    }

    fn begin_terminal(&mut self, terminal: Terminal, now_ms: u64) {
        if self.terminal.is_some() {
            return;
        }
        self.terminal = Some(terminal);
        self.terminal_since_ms = now_ms;
        self.play_ok_pending = None;
        self.playing_at_ms = None;
        crate::player::SHARED.seeking.store(false, Relaxed);
        self.client.stop(now_ms);
    }

    /// The terminal effect fires once the bus release is confirmed (window destroyed
    /// after it), or the release allowance lapses — then the window is left alone:
    /// destroying it into a quarantined session is worse than leaking it to exit.
    fn settle_terminal(&mut self, now_ms: u64, mt: &MainThread, effects: &mut Vec<UriEffect>) {
        effects.extend(self.queued_effects.drain(..));
        let Some(terminal) = self.terminal else {
            return;
        };
        let released = self.client.released(now_ms);
        let allowance_lapsed = now_ms.saturating_sub(self.terminal_since_ms) > RELEASE_ALLOWANCE_MS;
        if !released && !allowance_lapsed {
            return;
        }
        self.terminal = None;
        if !released {
            // The deadline proves nothing about the release: the bus session is
            // unconfirmed, so URI is quarantined for the rest of the process and
            // the window is left undestroyed (destroy only ever follows a
            // confirmed release, above).
            seal_quarantine();
        }
        if released && self.window_live {
            self.window.release(mt);
            self.window_live = false;
            self.window_id = None;
        }
        if self.plane_bound {
            self.plane_bound = false;
            crate::player::SHARED.seen_frame.store(false, Relaxed);
            effects.push(UriEffect::PlaneBound { bound: false });
        }
        let waited_ms = now_ms.saturating_sub(self.terminal_since_ms);
        match terminal {
            Terminal::HandedOff(reason) => {
                self.state = SessionState::HandedOff;
                UriDiag::HandedOff {
                    attempt: self.attempt,
                    reason: nj_platform::tv::uri::diag::handoff_reason(reason),
                    pos_ms: self.handoff_at_ms.unwrap_or(0),
                    waited_ms: now_ms.saturating_sub(self.begin_ms),
                    window: if released { "released" } else { "quarantined" },
                }
                .emit();
                effects.push(UriEffect::HandedOff {
                    position_ms: self.handoff_at_ms,
                    reason,
                });
            }
            Terminal::Ended => {
                self.state = SessionState::Ended;
                UriDiag::Released {
                    attempt: self.attempt,
                    outcome: if released {
                        nj_platform::tv::uri::diag::ReleasedOutcome::Ok
                    } else {
                        nj_platform::tv::uri::diag::ReleasedOutcome::Quarantined
                    },
                    ms: waited_ms,
                }
                .emit();
                effects.push(UriEffect::Ended);
            }
            Terminal::Stopped => {
                self.state = SessionState::Released;
                UriDiag::Released {
                    attempt: self.attempt,
                    outcome: if released {
                        nj_platform::tv::uri::diag::ReleasedOutcome::Ok
                    } else {
                        nj_platform::tv::uri::diag::ReleasedOutcome::Quarantined
                    },
                    ms: waited_ms,
                }
                .emit();
                effects.push(UriEffect::Released);
            }
        }
    }

    /// Pause a playing session. The clock freezes at once: the service sends no
    /// `currentTime` while paused to correct it with.
    pub fn pause(&mut self, now_ms: u64) -> Result<(), ClientError> {
        if self.state != SessionState::Playing || self.paused {
            return Err(ClientError::Busy);
        }
        self.client.pause(now_ms)?;
        self.pending_pause = Some(now_ms);
        self.paused = true;
        self.clock.on_paused(now_ms);
        Ok(())
    }

    /// Resume a paused session. Confirmation is the `playing` event (and the first
    /// `currentTime` after it), never the play reply.
    pub fn resume(&mut self, now_ms: u64) -> Result<(), ClientError> {
        if self.state != SessionState::Playing || !self.paused {
            return Err(ClientError::Busy);
        }
        self.pending_resume = Some(PendingResume {
            target_ms: self.clock.now_ms(now_ms).unwrap_or(0),
            sent_ms: now_ms,
        });
        self.send_play(now_ms);
        if self.terminal.is_some() {
            self.pending_resume = None;
            return Err(ClientError::Refused("play-refused".into()));
        }
        Ok(())
    }

    /// Seek while playing. Confirmation is the attributed `seekDone` plus the first
    /// `currentTime` after it; until then the clock reports the target and the epoch
    /// discards old-epoch samples.
    pub fn seek(&mut self, target_ms: u64, now_ms: u64) -> Result<(), ClientError> {
        if self.state != SessionState::Seeking && (self.state != SessionState::Playing || self.paused) {
            return Err(ClientError::Busy);
        }
        if self.seek.is_some() {
            // Coalesce (numeric §7): one seek in flight at the client, latest
            // target wins; it is sent when the flight lands.
            self.queued_seek = Some(target_ms);
            return Ok(());
        }
        self.client.seek(target_ms, now_ms)?;
        self.clock.begin_seek(target_ms, now_ms);
        crate::player::SHARED.seeking.store(true, Relaxed);
        self.seek = Some(SeekNow {
            target_ms,
            sent_ms: now_ms,
            startup_resume: false,
            seek_done: false,
        });
        self.state = SessionState::Seeking;
        Ok(())
    }

    /// The hot-switch descriptor key of service track `index` on the current
    /// (normalized) track list: codec class fold, channels, language.
    fn descriptor_key(&self, index: i64) -> Option<(String, u32, String)> {
        self.tracks
            .iter()
            .find(|t| t.index == index)
            .map(|t| (codec_class(&t.codec), t.channels, t.lang.to_ascii_lowercase()))
    }

    /// Switch audio track mid-play (hot switch) and at startup. Across a
    /// descriptor change (codec class / channels / language, plan v3) the
    /// switch pauses first, selects, verifies by the attributed confirmation,
    /// then resumes; a failed verification hands off at the current position
    /// (the pause freezes the clock).
    ///
    /// Between two tracks of the *same* descriptor the answer depends on the
    /// list regime. On an explicit list nothing can verify which of two
    /// identical tracks the service took, so the select is skipped
    /// ([`SelectAudioError::SkippedSameDescriptor`], T7 skipped) and the caller
    /// keeps the current track. On a FUSED list (`tracks_follow_source`) the
    /// service index the glue mapped (by snapshot descriptor, or by the legacy
    /// row identity without one) is confirmed exactly by `trackSelected`, so
    /// the veto does not apply: the index is sent like any other switch (T7
    /// sent, pending confirmation, existing timeout behind it) — this is the
    /// device's two identical AC3 tracks.
    pub fn select_audio(
        &mut self,
        service_index: i64,
        now_ms: u64,
    ) -> Result<SelectAudioOutcome, SelectAudioError> {
        if self.selected_audio == Some(service_index) {
            return Ok(SelectAudioOutcome::AlreadySelected);
        }
        if let Some(pending) = &self.pending_select {
            // A selection is already in flight: settled only if it is this
            // one. Anything else is busy, never a silent Ok for a switch
            // that was not sent.
            return if pending.index == service_index {
                Ok(SelectAudioOutcome::AlreadyInFlight)
            } else {
                Err(SelectAudioError::Busy)
            };
        }
        if !matches!(
            self.state,
            SessionState::Playing | SessionState::Selected | SessionState::Mapped | SessionState::Loaded
        ) {
            return Err(SelectAudioError::Busy);
        }
        let crosses = match (
            self.selected_audio.and_then(|i| self.descriptor_key(i)),
            self.descriptor_key(service_index),
        ) {
            (Some(current), Some(next)) => {
                if current == next && !self.tracks_follow_source {
                    UriDiag::Select {
                        attempt: self.attempt,
                        outcome: nj_platform::tv::uri::diag::SelectOutcome::Skipped,
                        kind: "audio",
                        index: service_index,
                        code: None,
                        reason: Some(
                            nj_platform::tv::uri::diag::SelectSkipReason::SameDescriptor,
                        ),
                    }
                    .emit();
                    return Err(SelectAudioError::SkippedSameDescriptor);
                }
                // A descriptor change — or, on a fused list, a different row
                // with the same descriptor: either way the switch pauses,
                // selects and resumes on the attributed confirmation.
                true
            }
            _ => self.state == SessionState::Playing && !self.paused,
        };
        let was_paused = self.paused;
        if crosses && self.state == SessionState::Playing && !was_paused {
            self.pause(now_ms).map_err(|_| SelectAudioError::Refused)?;
        }
        self.client
            .select_track(TrackKind::Audio, service_index, now_ms)
            .map_err(|_| SelectAudioError::Refused)?;
        UriDiag::Select {
            attempt: self.attempt,
            outcome: nj_platform::tv::uri::diag::SelectOutcome::Sent,
            kind: "audio",
            index: service_index,
            code: None,
            reason: None,
        }
        .emit();
        self.pending_select = Some(PendingSelect {
            index: service_index,
            sent_ms: now_ms,
            resume_after: crosses && self.state == SessionState::Playing && !was_paused,
        });
        Ok(SelectAudioOutcome::Sent)
    }

    /// Whether a native-text *disable* may be sent now: the play is loaded
    /// (or further) and no terminal is pending. Hiding a drawn track is
    /// safe in any of those states. Registration/window/load states have no
    /// media to name yet, and a closing session must receive nothing.
    fn native_text_ready(&self) -> bool {
        self.terminal.is_none()
            && matches!(
                self.state,
                SessionState::Loaded
                    | SessionState::Mapped
                    | SessionState::Selected
                    | SessionState::PlaySent
                    | SessionState::Playing
                    | SessionState::Seeking
            )
    }

    /// Whether a native-text *activation* may be sent now: only in
    /// `Playing`. The device-verified shape (`selectTrack text` +
    /// `setSubtitleEnable true` while playing) is the only one measured to
    /// draw the subtitle; sending them in `Loaded`, before `play`, is
    /// unmeasured and may not survive the `playing` transition, so the
    /// glue waits for `Playing` and the subtitle follows the first frames.
    fn native_text_playing(&self) -> bool {
        self.terminal.is_none() && self.state == SessionState::Playing
    }

    /// Ask the TV pipeline to draw text track `track_num` itself:
    /// `selectTrack {"type":"text","index":track_num}`, in `Playing` only
    /// (see [`native_text_playing`](Self::native_text_playing)). No
    /// confirmation is waited for (the pipeline may never send one —
    /// measured on webOS 25, where the subtitle simply appears); the send
    /// speaks T7 `kind=text` (the closed grammar already admits it, index
    /// non-negative). A synchronous refusal speaks T7 refused and returns
    /// the error for the glue's overlay fallback; an asynchronous refusal
    /// arrives through [`take_native_text_refusal`](Self::take_native_text_refusal)
    /// after a later poll — neither fails the play. Sending a new select
    /// first drops any untaken refusal latch from an older command, so a
    /// stale refusal can never be read as this pick's.
    pub fn select_native_text(
        &mut self,
        track_num: i64,
        now_ms: u64,
    ) -> Result<(), ClientError> {
        if track_num < 0 {
            return Err(ClientError::Refused("text-track-index".into()));
        }
        if !self.native_text_playing() {
            return Err(ClientError::Busy);
        }
        self.pending_native_refusal = None;
        self.last_native_text_index = Some(track_num);
        match self.client.select_track(TrackKind::Text, track_num, now_ms) {
            Ok(_) => {
                UriDiag::Select {
                    attempt: self.attempt,
                    outcome: nj_platform::tv::uri::diag::SelectOutcome::Sent,
                    kind: "text",
                    index: track_num,
                    code: None,
                    reason: None,
                }
                .emit();
                Ok(())
            }
            Err(err) => {
                UriDiag::Select {
                    attempt: self.attempt,
                    outcome: nj_platform::tv::uri::diag::SelectOutcome::Refused,
                    kind: "text",
                    index: track_num,
                    code: None,
                    reason: None,
                }
                .emit();
                Err(err)
            }
        }
    }

    /// Show or hide the pipeline's text track: `setSubtitleEnable`.
    /// Showing (`true`) is gated like a select — `Playing` only, the
    /// measured shape; hiding (`false`) is allowed loaded-or-later: `false`
    /// is measured to hide a drawn native subtitle, so Off/PGS/sidecar
    /// transitions disable through here in any of those states. No T7 line
    /// (it is not a select) and no confirmation waited for; refusals follow
    /// the same non-fatal path as
    /// [`select_native_text`](Self::select_native_text). Sending first
    /// drops any untaken refusal latch from an older command.
    pub fn set_subtitle_enable(
        &mut self,
        enable: bool,
        now_ms: u64,
    ) -> Result<(), ClientError> {
        let ready = if enable {
            self.native_text_playing()
        } else {
            self.native_text_ready()
        };
        if !ready {
            return Err(ClientError::Busy);
        }
        self.pending_native_refusal = None;
        self.client.set_subtitle_enable(enable, now_ms)?;
        Ok(())
    }

    /// User stop: unload → fence → destroy, driven by `poll`. This is the verb
    /// `teardown`'s URI branch calls (v2 §1); there is no handoff from a user stop.
    pub fn stop(&mut self, now_ms: u64) {
        if matches!(self.terminal, Some(Terminal::HandedOff(_))) {
            // BACK during a pending handoff: the bus is already closing; convert
            // to a plain stop so the feed is never started (red team §F).
            self.terminal = Some(Terminal::Stopped);
            return;
        }
        if self.terminal.is_none()
            && !matches!(
                self.state,
                SessionState::Idle
                    | SessionState::Ended
                    | SessionState::HandedOff
                    | SessionState::Released
            )
        {
            self.begin_terminal(Terminal::Stopped, now_ms);
        }
    }
}

impl<T: UriMedia, W: ExportedWindow> Drop for UriSession<T, W> {
    /// Dropping a live session stops the bus (unload → close) so an adapter that
    /// replaces the session without `stop()` cannot leak the system pipeline.
    /// The window itself cannot be destroyed here (that needs the main-thread
    /// token); it leaks to process exit rather than being destroyed blind.
    fn drop(&mut self) {
        if self.terminal.is_none()
            && matches!(
                self.state,
                SessionState::Registering
                    | SessionState::WindowReady
                    | SessionState::Loaded
                    | SessionState::Mapped
                    | SessionState::Selected
                    | SessionState::PlaySent
                    | SessionState::Playing
                    | SessionState::Seeking
            )
        {
            self.client.stop(0);
        }
    }
}

/// The codec-class fold the hot-switch descriptor keys on: spellings of one class are
/// one class (`EAC3`/`EC-3` are the service's AC3 PLUS, `DCA` is its DTS).
fn codec_class(codec: &str) -> String {
    let upper = codec.trim().to_ascii_uppercase();
    match upper.as_str() {
        "EC-3" | "EAC3" | "AC3 PLUS" => "AC3 PLUS".into(),
        "DCA" => "DTS".into(),
        _ => upper,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nj_platform::tv::uri::{Inbound, RequestId, SessionId, Shape, TransportError};
    use std::collections::VecDeque;

    // A scripted bus: register outcomes auto-answer unless silenced, every call is
    // recorded, inbound messages are pushed by the test, close proves its release.
    #[derive(Default)]
    struct Fake {
        sent: Vec<(u64, String, String)>,
        inbound: VecDeque<(u64, String, String)>,
        released_sessions: Vec<u64>,
        next_session: u64,
        silent_register: bool,
        // Release only after this many transport polls since close (0 = immediate).
        release_after_polls: u32,
        polls_since_close: std::cell::Cell<u32>,
        closed: std::cell::Cell<bool>,
    }

    impl Fake {
        fn queue(&mut self, request: u64, method: &str, payload: &str) {
            self.inbound.push_back((request, method.into(), payload.into()));
        }
        fn methods(&self) -> Vec<&str> {
            self.sent.iter().map(|(_, m, _)| m.as_str()).collect()
        }
        fn request_of(&self, method: &str) -> u64 {
            self.sent
                .iter()
                .rev()
                .find(|(_, m, _)| m == method)
                .map(|(r, _, _)| *r)
                .expect("call sent")
        }
    }

    impl UriMedia for Fake {
        fn register(&mut self, _shape: Shape) -> Result<SessionId, TransportError> {
            self.next_session += 1;
            if !self.silent_register {
                self.queue(0, "register", "");
            }
            Ok(SessionId(self.next_session))
        }
        fn call(
            &mut self,
            _session: SessionId,
            request: RequestId,
            method: &str,
            payload: &str,
        ) -> Result<(), TransportError> {
            self.sent.push((request.0, method.into(), payload.into()));
            Ok(())
        }
        fn poll(&mut self, _session: SessionId) -> Vec<Inbound> {
            if self.closed.get() {
                self.polls_since_close
                    .set(self.polls_since_close.get().saturating_add(1));
            }
            self.inbound
                .drain(..)
                .map(|(request, method, payload)| Inbound {
                    request: RequestId(request),
                    method,
                    payload,
                    bus_ok: true,
                })
                .collect()
        }
        fn close(&mut self, session: SessionId) {
            if self.release_after_polls == 0 {
                self.released_sessions.push(session.0);
            } else {
                self.closed.set(true);
            }
        }
        fn released(&self, session: SessionId) -> bool {
            self.released_sessions.contains(&session.0)
                || (self.release_after_polls > 0
                    && self.polls_since_close.get() >= self.release_after_polls)
        }
    }

    struct FakeWindow {
        id: Option<String>,
        released: bool,
        creates: u32,
        placed: Vec<(u32, u32)>,
        place_rv: i32,
        create_fails: bool,
    }

    impl FakeWindow {
        fn new() -> Self {
            Self {
                id: None,
                released: false,
                creates: 0,
                placed: Vec::new(),
                place_rv: 1,
                create_fails: false,
            }
        }
    }

    impl ExportedWindow for FakeWindow {
        fn create(&mut self, _mt: &MainThread) -> Option<String> {
            self.creates += 1;
            if self.create_fails {
                return None;
            }
            self.id = Some("win-1".into());
            self.id.clone()
        }
        fn place(&mut self, _mt: &MainThread, coded: Option<(u32, u32)>) -> i32 {
            let p = nj_platform::tv::uri::placement(coded);
            self.placed.push((p.src_w as u32, p.src_h as u32));
            self.place_rv
        }
        fn release(&mut self, _mt: &MainThread) {
            self.id = None;
            self.released = true;
        }
        fn window_id(&self) -> Option<&str> {
            self.id.as_deref()
        }
    }

    type TestSession = UriSession<Fake, FakeWindow>;

    fn tick<T: UriMedia>(session: &mut UriSession<T, FakeWindow>, now: u64) -> Vec<UriEffect> {
        // SAFETY: test-only token, the pattern player/mod.rs's own tests use; the fake
        // window ignores it and no sink is reached.
        let mt = unsafe { MainThread::assume() };
        session.poll(now, &mt)
    }

    fn begun(desired: Option<i64>, resume: Option<u64>) -> TestSession {
        let mut session = UriSession::new(Fake::default(), FakeWindow::new());
        session.begin(
            "http://h/v.mkv?ApiKey=t".into(),
            "app",
            desired,
            resume,
            3_600_000_000_000,
            "mkv",
            "hevc",
            1,
            0,
            Some(ExpectationBasis {
                patch: true,
                edid_dts: true,
                out: nj_platform::tv::uri::diag::SoundOut::Earc,
            }),
            0,
        );
        session
    }

    fn loaded_session(session: &mut TestSession, now: u64) {
        let effects = tick(session, now);
        assert!(
            effects
                .iter()
                .all(|e| matches!(e, UriEffect::PlaneBound { bound: true })),
            "{effects:?}"
        );
        assert_eq!(session.state(), SessionState::WindowReady, "window made, load sent");
        assert!(session.window_live());
        let load = session.client_mut().transport().request_of("load");
        session
            .client_mut()
            .transport()
            .queue(load, "load", r#"{"returnValue":true,"mediaId":"m1","loadCompleted":true}"#);
        tick(session, now + 1);
    }

    /// Land a one-track `audioInfo` and the poll after it, so the deferred
    /// `play` is sent. For tests that start from [`loaded_session`].
    fn audio_info_then_play(session: &mut TestSession, now: u64) {
        let sub = session.client_mut().transport().request_of("subscribe");
        session.client_mut().transport().queue(
            sub,
            "subscribe",
            r#"{"audioInfo":{"track":0,"codec":"AAC","channels":2,"mediaId":"m1"}}"#,
        );
        tick(session, now);
        tick(session, now + 1);
    }

    fn playing_session() -> TestSession {
        let mut session = begun(None, None);
        loaded_session(&mut session, 10);
        // Play waits for audioInfo (and one poll past it): land the track list.
        let sub = session.client_mut().transport().request_of("subscribe");
        session.client_mut().transport().queue(
            sub,
            "subscribe",
            r#"{"audioInfo":{"track":0,"codec":"AAC","channels":2,"mediaId":"m1"}}"#,
        );
        tick(&mut session, 12);
        tick(&mut session, 13);
        let play = session.client_mut().transport().request_of("play");
        let sub = session.client_mut().transport().request_of("subscribe");
        session
            .client_mut()
            .transport()
            .queue(play, "play", r#"{"returnValue":true,"mediaId":"m1"}"#);
        tick(&mut session, 20);
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"playing":true,"mediaId":"m1"}"#);
        tick(&mut session, 21);
        assert_eq!(session.state(), SessionState::Playing);
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"currentTime":5000,"mediaId":"m1"}"#);
        tick(&mut session, 22);
        session
    }

    /// Drive a resume-armed session to the startup resume seek in flight, in
    /// the device's order: loadCompleted -> audioInfo -> `play` sent (and no
    /// seek anywhere yet) -> play ack -> `playing` -> the resume seek sent in
    /// that same event, state `Seeking` at t=21.
    fn resume_seek_in_flight(target: u64) -> TestSession {
        let mut session = begun(None, Some(target));
        loaded_session(&mut session, 10);
        audio_info_then_play(&mut session, 12);
        assert_eq!(session.state(), SessionState::PlaySent, "play sent after audioInfo");
        assert!(
            !session.client_mut().transport().methods().contains(&"seek"),
            "no seek before play/playing, however long the resume is"
        );
        let play = session.client_mut().transport().request_of("play");
        let sub = session.client_mut().transport().request_of("subscribe");
        session
            .client_mut()
            .transport()
            .queue(play, "play", r#"{"returnValue":true,"mediaId":"m1"}"#);
        tick(&mut session, 20);
        assert!(
            !session.client_mut().transport().methods().contains(&"seek"),
            "still no seek: `playing` has not landed"
        );
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"playing":true,"mediaId":"m1"}"#);
        tick(&mut session, 21);
        assert_eq!(session.state(), SessionState::Seeking, "playing sends the resume seek at once");
        assert!(!session.startup_seek_done, "the startup seek has not landed yet");
        let sent = &session.client_mut().transport().sent;
        let seek = sent
            .iter()
            .find(|(_, m, _)| m == "seek")
            .expect("the resume seek was sent on playing");
        assert!(
            seek.2.contains(&format!("\"position\":{target}")),
            "the seek targets the resume position: {}",
            seek.2
        );
        let methods = session.client_mut().transport().methods();
        let play_at = methods.iter().position(|m| *m == "play").expect("play sent");
        let seek_at = methods.iter().position(|m| *m == "seek").expect("seek sent");
        assert!(play_at < seek_at, "call order is play before seek: {methods:?}");
        session
    }

    #[test]
    fn handoff_permission_is_a_linear_token() {
        let _serial = nj_base::testlock::serial();
        let mut session = begun(None, None);
        assert!(session.handoff_available(), "minted at begin");
        tick(&mut session, 1); // register ok drained, window made, load sent at t=1
        assert!(session.handoff_available());
        let effects = tick(&mut session, 1 + LOAD_TIMEOUT_MS + 1);
        assert!(!session.handoff_available(), "consumed at the failure");
        assert!(
            effects.iter().any(|e| matches!(e, UriEffect::PrepareFeed { .. })),
            "the token prepared exactly one handoff: {effects:?}"
        );
        assert!(
            effects.iter().any(|e| matches!(e, UriEffect::HandedOff { .. })),
            "{effects:?}"
        );
    }

    #[test]
    fn happy_path_registers_windows_loads_and_plays() {
        let _serial = nj_base::testlock::serial();
        let mut session = begun(None, None);
        assert_eq!(session.state(), SessionState::Registering);
        loaded_session(&mut session, 10);
        let sent = session.client_mut().transport().sent.clone();
        let load = sent.iter().find(|(_, m, _)| m == "load").unwrap();
        assert!(load.2.contains(r#""windowId":"win-1""#), "{}", load.2);
        assert!(sent.iter().any(|(_, m, _)| m == "subscribe"));
        assert!(!sent.iter().any(|(_, m, _)| m == "play"), "no play before audioInfo");
        let sub = session.client_mut().transport().request_of("subscribe");
        session.client_mut().transport().queue(
            sub,
            "subscribe",
            r#"{"audioInfo":{"track":0,"codec":"AAC","channels":2,"mediaId":"m1"}}"#,
        );
        tick(&mut session, 12);
        tick(&mut session, 13);
        let play = session.client_mut().transport().request_of("play");
        session
            .client_mut()
            .transport()
            .queue(play, "play", r#"{"returnValue":true,"mediaId":"m1"}"#);
        tick(&mut session, 20);
        let sub = session.client_mut().transport().request_of("subscribe");
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"playing":{"mediaId":"m1"}}"#);
        let effects = tick(&mut session, 21);
        assert!(effects.is_empty());
        assert_eq!(session.state(), SessionState::Playing);
        assert!(
            !session.client_mut().transport().methods().contains(&"seek"),
            "no resume armed: the direct play is the whole startup, no seek follows playing"
        );
    }

    #[test]
    fn register_timeout_hands_off_once_at_no_position() {
        let _serial = nj_base::testlock::serial();
        let mut session = UriSession::new(
            Fake {
                silent_register: true,
                ..Fake::default()
            },
            FakeWindow::new(),
        );
        session.begin("http://h/v".into(), "app", None, None, 0, "mkv", "hevc", 1, 0, None, 0);
        let effects = tick(&mut session, REGISTER_TIMEOUT_MS + 1);
        assert!(
            effects.iter().any(|e| matches!(e, UriEffect::HandedOff { position_ms: None, reason, .. } if *reason == "register-timeout")),
            "{effects:?}"
        );
        assert_eq!(session.state(), SessionState::HandedOff);
        assert!(tick(&mut session, u64::MAX / 2).is_empty(), "handoff exactly once");
    }

    #[test]
    fn load_timeout_hands_off_once() {
        let _serial = nj_base::testlock::serial();
        let mut session = begun(None, None);
        tick(&mut session, 1);
        assert_eq!(session.state(), SessionState::WindowReady);
        let effects = tick(&mut session, 1 + LOAD_TIMEOUT_MS + 1);
        assert!(
            effects.iter().any(|e| matches!(e, UriEffect::HandedOff { reason, .. } if *reason == "load-timeout")),
            "{effects:?}"
        );
        assert_eq!(session.state(), SessionState::HandedOff);
    }

    /// A refusal before the first sample (here: the load never completes) must
    /// hand off at the armed resume target, not at 0: the feed's first
    /// `/Progress` would otherwise rewrite the server's resume point to ~0.
    /// With no resume armed there is genuinely no position (`None` → feed at 0).
    #[test]
    fn pre_sample_failure_hands_off_at_the_resume_target() {
        let _serial = nj_base::testlock::serial();
        let mut session = begun(None, Some(42_000));
        tick(&mut session, 1);
        assert_eq!(session.state(), SessionState::WindowReady, "load sent, no sample yet");
        assert_eq!(session.clock().confirmed_ms(), None);
        assert_eq!(session.handoff_position_ms(), Some(42_000));
        let effects = tick(&mut session, 1 + LOAD_TIMEOUT_MS + 1);
        assert!(
            effects.iter().any(|e| matches!(e, UriEffect::HandedOff { position_ms: Some(42_000), reason, .. } if *reason == "load-timeout")),
            "the resume target survives the pre-play refusal: {effects:?}"
        );
        assert_eq!(session.handoff_position_ms(), Some(42_000), "still readable after the failure latched it");

        let mut bare = begun(None, None);
        tick(&mut bare, 1);
        assert_eq!(bare.handoff_position_ms(), None, "no resume, no sample: no position");
        let effects = tick(&mut bare, 1 + LOAD_TIMEOUT_MS + 1);
        assert!(
            effects.iter().any(|e| matches!(e, UriEffect::HandedOff { position_ms: None, reason, .. } if *reason == "load-timeout")),
            "a play without a resume hands off at 0 (None): {effects:?}"
        );
    }

    #[test]
    fn unsolicited_playing_fails_the_play() {
        let _serial = nj_base::testlock::serial();
        let mut session = begun(Some(1), None);
        loaded_session(&mut session, 10);
        let sub = session.client_mut().transport().request_of("subscribe");
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"playing":true,"mediaId":"m1"}"#);
        let effects = tick(&mut session, 100);
        assert!(
            effects.iter().any(|e| matches!(e, UriEffect::HandedOff { reason, .. } if *reason == "unsolicited-playing")),
            "{effects:?}"
        );
        assert!(
            !session.client_mut().transport().methods().contains(&"seek"),
            "an unsolicited playing sends no resume seek: there was no play to resume from"
        );
    }

    #[test]
    fn pause_freezes_the_clock_and_resume_continues() {
        let _serial = nj_base::testlock::serial();
        let mut session = playing_session();
        assert_eq!(session.clock().confirmed_ms(), Some(5000));
        session.pause(100).unwrap();
        assert!(session.is_paused());
        let pause_req = session.client_mut().transport().request_of("pause");
        session
            .client_mut()
            .transport()
            .queue(pause_req, "pause", r#"{"returnValue":true,"mediaId":"m1"}"#);
        tick(&mut session, 101);
        let sub = session.client_mut().transport().request_of("subscribe");
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"paused":true,"mediaId":"m1"}"#);
        tick(&mut session, 102);
        assert_eq!(session.clock_mut().now_ms(5_000), Some(5078));
        session.resume(200).unwrap();
        let play = session.client_mut().transport().request_of("play");
        session
            .client_mut()
            .transport()
            .queue(play, "play", r#"{"returnValue":true,"mediaId":"m1"}"#);
        tick(&mut session, 201);
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"playing":true,"mediaId":"m1"}"#);
        tick(&mut session, 202);
        assert!(session.is_paused(), "`playing` alone does not confirm a resume");
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"currentTime":6100,"mediaId":"m1"}"#);
        tick(&mut session, 300);
        assert!(!session.is_paused(), "the first currentTime after resume confirms it");
        assert_eq!(session.clock_mut().now_ms(1_300), Some(7100));
    }

    #[test]
    fn seek_reanchors_on_seek_done_plus_first_current_time() {
        let _serial = nj_base::testlock::serial();
        let mut session = playing_session();
        session.seek(60_000, 100).unwrap();
        assert_eq!(session.state(), SessionState::Seeking);
        let seek = session.client_mut().transport().request_of("seek");
        session
            .client_mut()
            .transport()
            .queue(seek, "seek", r#"{"returnValue":true,"mediaId":"m1"}"#);
        tick(&mut session, 101);
        let sub = session.client_mut().transport().request_of("subscribe");
        session.client_mut().transport().queue(sub, "subscribe", r#"{"seekDone":true}"#);
        tick(&mut session, 102);
        assert_eq!(session.state(), SessionState::Seeking, "an unattributed seekDone lands nothing");
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"seekDone":{"mediaId":"m1"},"currentTime":59400}"#);
        tick(&mut session, 103);
        assert_eq!(session.state(), SessionState::Playing);
        assert_eq!(session.clock_mut().now_ms(1_103), Some(60_400));
        assert_eq!(session.clock().confirmed_ms(), Some(59_400));
    }

    #[test]
    fn seek_timeout_hands_off_at_the_target() {
        let _serial = nj_base::testlock::serial();
        let mut session = playing_session();
        session.seek(60_000, 100).unwrap();
        let effects = tick(&mut session, 100 + SEEK_TIMEOUT_MS + 1);
        assert!(
            effects.iter().any(|e| matches!(e, UriEffect::HandedOff { position_ms: Some(4_000), .. })),
            "confirmed 5000 minus the prepare backoff — not the frozen display (5_078) and never the in-flight target: {effects:?}"
        );
        assert!(
            effects.iter().any(|e| matches!(e, UriEffect::PrepareFeed { position_ms: Some(4_000) })),
            "prepare targets confirmed (5000) minus PRE_ROLL (1000): {effects:?}"
        );
    }

    /// The device sequence that used to fail every resumed play (LG G5,
    /// resume=833749): loadCompleted -> play -> `playing` -> seek to the
    /// resume target -> attributed seekDone + first currentTime near the
    /// target -> `Playing`, with no second play and T10 speaking the landing
    /// position, never a pre-seek 0.
    #[test]
    fn startup_resume_plays_first_then_seeks_and_lands_playing() {
        let _serial = nj_base::testlock::serial();
        reset_quarantine_for_test();
        let mut session = resume_seek_in_flight(833_749);
        assert!(session.play_ok_pending.is_some(), "premise: T10 waits for its landing sample");
        let sub = session.client_mut().transport().request_of("subscribe");
        // A duplicate `playing` while the resume seek is in flight confirms
        // the same play again: harmless, never unsolicited, never a seek.
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"playing":true,"mediaId":"m1"}"#);
        tick(&mut session, 22);
        assert_eq!(session.state(), SessionState::Seeking, "the duplicate playing lands nothing");
        assert!(!session.is_closing(), "the duplicate playing is not a failure");
        // A pre-seek currentTime near 0 is discarded by the seek epoch and
        // must not speak T10 (pos=0) — the play is not landed yet.
        let log_path = nj_base::eventlog::events_log();
        let before = std::fs::metadata(&log_path).map_or(0, |m| m.len());
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"currentTime":0,"mediaId":"m1"}"#);
        tick(&mut session, 23);
        assert_eq!(session.state(), SessionState::Seeking);
        assert!(session.play_ok_pending.is_some(), "the discarded 0 spoke no T10");
        assert_eq!(session.clock().confirmed_ms(), None, "the 0 was discarded, not confirmed");
        let tail = std::fs::read(&log_path)
            .ok()
            .filter(|b| b.len() as u64 >= before)
            .map(|b| String::from_utf8_lossy(&b[before as usize..]).into_owned())
            .unwrap_or_default();
        assert!(!tail.contains("play ok"), "no T10 pos=0 from a pre-seek sample: {tail:?}");
        // The seek ack alone never lands it; neither does an unattributed
        // seekDone.
        let seek = session.client_mut().transport().request_of("seek");
        session
            .client_mut()
            .transport()
            .queue(seek, "seek", r#"{"returnValue":true,"mediaId":"m1"}"#);
        tick(&mut session, 24);
        assert_eq!(session.state(), SessionState::Seeking, "an ack is never a landing");
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"seekDone":true}"#);
        tick(&mut session, 25);
        assert_eq!(session.state(), SessionState::Seeking, "an unattributed seekDone lands nothing");
        // The attributed seekDone arms the landing; a stale pre-seek sample
        // far from the target is discarded, the first sample near the target
        // lands it.
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"seekDone":{"mediaId":"m1"}}"#);
        tick(&mut session, 26);
        assert_eq!(session.state(), SessionState::Seeking, "seekDone alone still owes its sample");
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"currentTime":5000,"mediaId":"m1"}"#);
        tick(&mut session, 27);
        assert_eq!(session.state(), SessionState::Seeking, "a far-from-target sample is stale");
        assert!(session.play_ok_pending.is_some(), "the stale sample spoke no T10");
        let before = std::fs::metadata(&log_path).map_or(0, |m| m.len());
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"currentTime":833200,"mediaId":"m1"}"#);
        tick(&mut session, 28);
        assert_eq!(session.state(), SessionState::Playing, "the landing returns to Playing");
        assert!(session.startup_seek_done, "the startup seek is settled by its landing");
        assert!(session.play_ok_pending.is_none(), "the landing sample spoke the T10");
        assert_eq!(session.clock().confirmed_ms(), Some(833_200));
        let methods = session.client_mut().transport().methods();
        assert_eq!(
            methods.iter().filter(|m| **m == "play").count(),
            1,
            "no second play after the resume landing: {methods:?}"
        );
        assert_eq!(
            methods.iter().filter(|m| **m == "seek").count(),
            1,
            "exactly the one resume seek: {methods:?}"
        );
        let tail = std::fs::read(&log_path)
            .ok()
            .filter(|b| b.len() as u64 >= before)
            .map(|b| String::from_utf8_lossy(&b[before as usize..]).into_owned())
            .unwrap_or_default();
        assert!(
            tail.contains("play ok") && tail.contains("pos=833200"),
            "T10 speaks the landing position near the target: {tail:?}"
        );
        assert!(
            tail.contains("control seek done target=833749 got=833200"),
            "the control line grades the landing against the target: {tail:?}"
        );
        let effects = tick(&mut session, 28 + SEEK_TIMEOUT_MS + PLAY_TIMEOUT_MS);
        assert_eq!(session.state(), SessionState::Playing, "no deadline handoff after the landing");
        assert!(
            !effects.iter().any(|e| matches!(e, UriEffect::HandedOff { .. })),
            "{effects:?}"
        );
    }

    /// The resume seek after `playing` never confirming is the old failure
    /// mode with the order fixed: 15 s of silence -> `control seek
    /// unconfirmed ... refused (TimedOut)` -> the one handoff at the resume
    /// target (never at 0, even if a pre-play currentTime 0 was accepted),
    /// and no retry loop of plays or seeks.
    #[test]
    fn startup_resume_seek_timeout_hands_off_at_the_target() {
        let _serial = nj_base::testlock::serial();
        reset_quarantine_for_test();
        let mut session = begun(None, Some(833_749));
        loaded_session(&mut session, 10);
        audio_info_then_play(&mut session, 12);
        // A currentTime 0 accepted before `playing` (the service starting at
        // 0): it must not become the handoff answer once the resume seek is
        // in flight.
        let play = session.client_mut().transport().request_of("play");
        let sub = session.client_mut().transport().request_of("subscribe");
        session
            .client_mut()
            .transport()
            .queue(play, "play", r#"{"returnValue":true,"mediaId":"m1"}"#);
        tick(&mut session, 20);
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"currentTime":0,"mediaId":"m1"}"#);
        tick(&mut session, 21);
        assert_eq!(session.clock().confirmed_ms(), Some(0), "premise: the 0 sample was accepted");
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"playing":true,"mediaId":"m1"}"#);
        tick(&mut session, 22);
        assert_eq!(session.state(), SessionState::Seeking, "premise: resume seek in flight");
        assert_eq!(
            session.handoff_position_ms(),
            Some(833_749),
            "the unlanded resume target wins over the pre-seek 0"
        );
        let log_path = nj_base::eventlog::events_log();
        let before = std::fs::metadata(&log_path).map_or(0, |m| m.len());
        let effects = tick(&mut session, 22 + SEEK_TIMEOUT_MS + 1);
        assert!(
            effects.iter().any(|e| matches!(e, UriEffect::HandedOff { position_ms: Some(833_749), reason, .. } if *reason == "seek-timeout")),
            "the seek-timeout handoff resumes at the target: {effects:?}"
        );
        assert_eq!(session.state(), SessionState::HandedOff);
        let tail = std::fs::read(&log_path)
            .ok()
            .filter(|b| b.len() as u64 >= before)
            .map(|b| String::from_utf8_lossy(&b[before as usize..]).into_owned())
            .unwrap_or_default();
        assert!(
            tail.contains("control seek unconfirmed target=833749 got=none"),
            "the unconfirmed control line: {tail:?}"
        );
        assert!(
            tail.contains("handed off (seek-timeout) pos=833749"),
            "the handoff line carries the target: {tail:?}"
        );
        assert!(!tail.contains("play ok"), "no T10 ever spoke for this play: {tail:?}");
        let methods = session.client_mut().transport().methods();
        assert_eq!(methods.iter().filter(|m| **m == "play").count(), 1, "no play retry: {methods:?}");
        assert_eq!(methods.iter().filter(|m| **m == "seek").count(), 1, "no seek retry: {methods:?}");
        let effects = tick(&mut session, 22 + SEEK_TIMEOUT_MS + 10_000);
        assert!(effects.is_empty(), "the handoff fires exactly once: {effects:?}");
    }

    /// With a desired-audio pick staged before play, the whole startup waits
    /// for the verified selection first (the session's pending select and the
    /// route handshake alike): selectTrack -> confirmation -> play ->
    /// `playing` -> resume seek, in that order and no earlier.
    #[test]
    fn startup_resume_seek_waits_for_the_audio_pick() {
        let _serial = nj_base::testlock::serial();
        reset_quarantine_for_test();
        let mut session = begun(Some(2), Some(180_000));
        session.require_startup_audio_settle();
        loaded_session(&mut session, 10);
        let sub = session.client_mut().transport().request_of("subscribe");
        session.client_mut().transport().queue(
            sub,
            "subscribe",
            r#"{"audioInfo":{"track":0,"tracks":[{"index":0,"codec":"AAC","channels":6},{"index":2,"codec":"DTS","channels":6}],"mediaId":"m1"}}"#,
        );
        tick(&mut session, 100);
        let methods = session.client_mut().transport().methods();
        assert!(methods.contains(&"selectTrack"), "the pick is sent pre-play: {methods:?}");
        assert!(!methods.contains(&"play"), "no play before the selection verifies: {methods:?}");
        assert!(!methods.contains(&"seek"), "no resume seek before play/playing: {methods:?}");
        assert!(session.awaiting_startup_audio(), "premise: the handshake is still open");
        session.mark_startup_audio_settled();
        tick(&mut session, 101);
        let methods = session.client_mut().transport().methods();
        assert!(
            !methods.contains(&"play"),
            "the settled handshake still waits on the pending selection: {methods:?}"
        );
        assert!(!methods.contains(&"seek"), "still no seek while the pick is in flight");
        let select = session.client_mut().transport().request_of("selectTrack");
        session
            .client_mut()
            .transport()
            .queue(select, "selectTrack", r#"{"returnValue":true,"mediaId":"m1"}"#);
        tick(&mut session, 102);
        assert!(
            !session.client_mut().transport().methods().contains(&"play"),
            "the ack alone does not release play"
        );
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"trackSelected":{"type":"audio","index":2},"mediaId":"m1"}"#);
        tick(&mut session, 103);
        assert_eq!(session.selected_audio(), Some(2), "the pick verified");
        let methods = session.client_mut().transport().methods();
        assert!(methods.contains(&"play"), "play follows the verified pick: {methods:?}");
        assert!(!methods.contains(&"seek"), "the resume seek still waits for `playing`");
        let play = session.client_mut().transport().request_of("play");
        session
            .client_mut()
            .transport()
            .queue(play, "play", r#"{"returnValue":true,"mediaId":"m1"}"#);
        tick(&mut session, 110);
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"playing":true,"mediaId":"m1"}"#);
        tick(&mut session, 111);
        assert_eq!(session.state(), SessionState::Seeking, "playing sends the resume seek");
        let sent = &session.client_mut().transport().sent;
        assert!(
            sent.iter().any(|(_, m, p)| m == "seek" && p.contains("\"position\":180000")),
            "the seek targets the resume position: {sent:?}"
        );
        let methods = session.client_mut().transport().methods();
        let at = |needle: &str| methods.iter().position(|m| *m == needle).expect(needle);
        assert!(
            at("selectTrack") < at("play") && at("play") < at("seek"),
            "order is select, play, seek: {methods:?}"
        );
        let seek = session.client_mut().transport().request_of("seek");
        session
            .client_mut()
            .transport()
            .queue(seek, "seek", r#"{"returnValue":true,"mediaId":"m1"}"#);
        tick(&mut session, 112);
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"seekDone":{"mediaId":"m1"},"currentTime":179500}"#);
        tick(&mut session, 113);
        assert_eq!(session.state(), SessionState::Playing, "the resume landing plays on");
        assert!(session.startup_seek_done);
        assert_eq!(session.clock().confirmed_ms(), Some(179_500));
    }

    /// T15 is emitted once per play, immediately after the audio selection
    /// confirms — the expectation line a track decline is diagnosed against.
    #[test]
    fn expectation_is_emitted_at_the_first_confirmed_selection() {
        let _serial = nj_base::testlock::serial();
        reset_quarantine_for_test();
        let mut session = begun(Some(3), None);
        loaded_session(&mut session, 10);
        let sub = session.client_mut().transport().request_of("subscribe");
        session.client_mut().transport().queue(
            sub,
            "subscribe",
            r#"{"audioInfo":{"track":3,"codec":"DTS","channels":6,"mediaId":"m1"}}"#,
        );
        let log_path = nj_base::eventlog::events_log();
        let before = std::fs::metadata(&log_path).map_or(0, |m| m.len());
        tick(&mut session, 100);
        assert_eq!(session.selected_audio(), Some(3), "premise: selection confirmed");
        let tail = std::fs::read(&log_path)
            .ok()
            .filter(|b| b.len() as u64 >= before)
            .map(|b| String::from_utf8_lossy(&b[before as usize..]).into_owned())
            .unwrap_or_default();
        assert!(
            tail.contains("expectation audio=dts basis=patch=y,edid=n,out=earc"),
            "the T15 line missing from the log tail: {tail:?}"
        );
    }

    /// On the device `audioInfo` names only the current track — here without
    /// codec or channels, so its own descriptor would read `other/n` — while
    /// `sourceInfo.programInfo[].audioTrackInfo` lists all three tracks. The
    /// session expands the single report onto the `sourceInfo` rows BEFORE
    /// confirming, so T8/T15 carry the fused row's descriptor, never `other/n`.
    #[test]
    fn single_audio_info_merges_programme_source_tracks_before_confirming() {
        let _serial = nj_base::testlock::serial();
        reset_quarantine_for_test();
        let mut session = begun(None, None);
        loaded_session(&mut session, 10);
        let sub = session.client_mut().transport().request_of("subscribe");
        session.client_mut().transport().queue(
            sub,
            "subscribe",
            r#"{"sourceInfo":{"numPrograms":1,"programInfo":[{"audioTrackInfo":[{"codec":"DTS:X","channels":8,"language":"en","pid":257},{"codec":"AC3","channels":6,"language":"en","pid":258},{"codec":"AAC","channels":2,"language":"en","pid":259}]}],"mediaId":"m1"}}"#,
        );
        session.client_mut().transport().queue(
            sub,
            "subscribe",
            r#"{"audioInfo":{"track":0,"mediaId":"m1"}}"#,
        );
        let log_path = nj_base::eventlog::events_log();
        let before = std::fs::metadata(&log_path).map_or(0, |m| m.len());
        tick(&mut session, 100);
        assert_eq!(session.tracks().len(), 3, "the single report expanded onto sourceInfo");
        assert!(session.tracks_follow_source(), "premise: tracks is the fused source list");
        assert_eq!(session.tracks()[0].codec, "DTS:X");
        assert_eq!(session.tracks()[0].channels, 8);
        assert!(session.tracks()[0].selected, "track 0 is the reported current track");
        assert!(!session.tracks()[1].selected);
        assert!(!session.tracks()[2].selected);
        assert_eq!(session.selected_audio(), Some(0));
        let tail = std::fs::read(&log_path)
            .ok()
            .filter(|b| b.len() as u64 >= before)
            .map(|b| String::from_utf8_lossy(&b[before as usize..]).into_owned())
            .unwrap_or_default();
        assert!(
            tail.contains("audio confirmed index=0 want=dts-x/7.1 got=dts-x/7.1 via=audioinfo"),
            "T8 must carry the fused descriptor: {tail:?}"
        );
        assert!(
            tail.contains("expectation audio=dts-x basis=patch=y,edid=n,out=earc"),
            "T15 must carry the fused descriptor: {tail:?}"
        );
        assert!(!tail.contains("other/n"), "never the bare report's descriptor: {tail:?}");
    }

    /// The `sourceInfo` list can land in a later poll than the `audioInfo`:
    /// the remembered current-track index still expands the single report on
    /// the next poll, and a further poll does not re-fuse or lose `selected`.
    #[test]
    fn source_tracks_arriving_after_audio_info_still_expand_it_next_poll() {
        let _serial = nj_base::testlock::serial();
        reset_quarantine_for_test();
        let mut session = begun(None, None);
        loaded_session(&mut session, 10);
        let sub = session.client_mut().transport().request_of("subscribe");
        session.client_mut().transport().queue(
            sub,
            "subscribe",
            r#"{"audioInfo":{"track":0,"mediaId":"m1"}}"#,
        );
        tick(&mut session, 100);
        assert_eq!(session.tracks().len(), 1, "premise: sourceInfo has not landed yet");
        assert!(!session.tracks_follow_source(), "nothing fused yet: one bare report row");
        session.client_mut().transport().queue(
            sub,
            "subscribe",
            r#"{"sourceInfo":{"audioTrackInfo":[{"codec":"DTS:X","channels":8,"language":"en","pid":257},{"codec":"AC3","channels":6,"language":"en","pid":258},{"codec":"AAC","channels":2,"language":"en","pid":259}]}}"#,
        );
        tick(&mut session, 101);
        assert_eq!(session.tracks().len(), 3, "the late sourceInfo expanded the single report");
        assert!(session.tracks_follow_source(), "the late list fused the single report");
        assert_eq!(session.tracks()[0].codec, "DTS:X");
        assert!(session.tracks()[0].selected);
        assert_eq!(session.selected_audio(), Some(0));
        tick(&mut session, 102);
        assert!(session.tracks_follow_source(), "still fused on the next poll");
        assert_eq!(session.tracks().len(), 3, "idempotent: a full list is never re-fused");
        assert!(session.tracks()[0].selected, "selected survives the later polls");
        assert_eq!(session.selected_audio(), Some(0));

        // An explicit multi-track report landing mid-play ends the fused
        // regime: the flag clears and the sent list stands exactly as sent.
        session.client_mut().transport().queue(
            sub,
            "subscribe",
            r#"{"audioInfo":{"track":8,"tracks":[{"index":7,"codec":"AAC","channels":2},{"index":8,"codec":"DTS","channels":6}],"mediaId":"m1"}}"#,
        );
        tick(&mut session, 103);
        assert!(!session.tracks_follow_source(), "the explicit list is not fused");
        assert_eq!(session.tracks().len(), 2, "the explicit list stands as sent");
        assert!(session.tracks()[1].selected, "its own selected entry stands");
    }

    /// An explicit multi-track `audioInfo` is kept exactly as sent even when
    /// `sourceInfo` lists a different number of tracks: fusion is only for
    /// the single current-track report.
    #[test]
    fn explicit_audio_info_list_is_not_fused_onto_source_tracks() {
        let _serial = nj_base::testlock::serial();
        reset_quarantine_for_test();
        let mut session = begun(None, None);
        loaded_session(&mut session, 10);
        let sub = session.client_mut().transport().request_of("subscribe");
        session.client_mut().transport().queue(
            sub,
            "subscribe",
            r#"{"sourceInfo":{"audioTrackInfo":[{"codec":"DTS:X","channels":8,"language":"en","pid":257},{"codec":"AC3","channels":6,"language":"en","pid":258},{"codec":"AAC","channels":2,"language":"en","pid":259}]}}"#,
        );
        session.client_mut().transport().queue(
            sub,
            "subscribe",
            r#"{"audioInfo":{"track":1,"tracks":[{"index":0,"codec":"AAC","channels":2},{"index":1,"codec":"DTS","channels":6}],"mediaId":"m1"}}"#,
        );
        tick(&mut session, 100);
        assert!(!session.tracks_follow_source(), "an explicit list never reads as fused");
        assert_eq!(session.tracks().len(), 2, "the explicit list stands as sent");
        assert_eq!(session.tracks()[1].codec, "DTS");
        assert!(session.tracks()[1].selected);
        assert_eq!(session.selected_audio(), Some(1));
    }

    /// A single-track `audioInfo` that names no current track (the array
    /// shape carries no `audioInfo.track`) still expands onto `sourceInfo`,
    /// with no track selected — as before, nothing is confirmed from it.
    #[test]
    fn single_audio_info_without_a_current_index_fuses_with_none_selected() {
        let _serial = nj_base::testlock::serial();
        reset_quarantine_for_test();
        let mut session = begun(None, None);
        loaded_session(&mut session, 10);
        let sub = session.client_mut().transport().request_of("subscribe");
        session.client_mut().transport().queue(
            sub,
            "subscribe",
            r#"{"sourceInfo":{"audioTrackInfo":[{"codec":"DTS:X","channels":8,"language":"en","pid":257},{"codec":"AC3","channels":6,"language":"en","pid":258},{"codec":"AAC","channels":2,"language":"en","pid":259}]}}"#,
        );
        session.client_mut().transport().queue(
            sub,
            "subscribe",
            r#"{"audioInfo":[{"codec":"DTS:X","channels":8,"mediaId":"m1"}]}"#,
        );
        tick(&mut session, 100);
        assert_eq!(session.tracks().len(), 3, "expanded onto the sourceInfo rows");
        assert!(
            session.tracks().iter().all(|t| !t.selected),
            "no valid current index: no track selected"
        );
        assert_eq!(session.selected_audio(), None);
    }

    /// T8/T15 are deferred: with the startup handshake armed, an `audioInfo`
    /// landing before `sourceInfo` (and before the glue settles) emits
    /// nothing; once the source list lands and the settle concludes, exactly
    /// one T8/T15 pair goes out with the fused descriptor.
    #[test]
    fn audio_confirmed_is_deferred_until_source_and_startup_settle() {
        let _serial = nj_base::testlock::serial();
        reset_quarantine_for_test();
        let mut session = begun(None, None);
        session.require_startup_audio_settle();
        loaded_session(&mut session, 10);
        let sub = session.client_mut().transport().request_of("subscribe");
        session.client_mut().transport().queue(
            sub,
            "subscribe",
            r#"{"audioInfo":{"track":0,"mediaId":"m1"}}"#,
        );
        let log_path = nj_base::eventlog::events_log();
        let before = std::fs::metadata(&log_path).map_or(0, |m| m.len());
        let tail_from = |before: u64| {
            std::fs::read(&log_path)
                .ok()
                .filter(|b| b.len() as u64 >= before)
                .map(|b| String::from_utf8_lossy(&b[before as usize..]).into_owned())
                .unwrap_or_default()
        };
        tick(&mut session, 100);
        assert_eq!(session.tracks().len(), 1, "premise: no sourceInfo yet");
        assert!(
            !tail_from(before).contains("audio confirmed"),
            "nothing confirmed before sourceInfo + settle: {:?}",
            tail_from(before)
        );
        session.client_mut().transport().queue(
            sub,
            "subscribe",
            r#"{"sourceInfo":{"audioTrackInfo":[{"codec":"DTS:X","channels":8,"language":"en","pid":257},{"codec":"AC3","channels":6,"language":"en","pid":258},{"codec":"AAC","channels":2,"language":"en","pid":259}]}}"#,
        );
        tick(&mut session, 101);
        assert_eq!(session.tracks().len(), 3, "premise: expanded onto sourceInfo");
        assert!(
            !tail_from(before).contains("audio confirmed"),
            "still nothing: the startup settle has not concluded: {:?}",
            tail_from(before)
        );
        session.mark_startup_audio_settled();
        tick(&mut session, 102);
        let tail = tail_from(before);
        assert_eq!(
            tail.matches("audio confirmed index=0 want=dts-x/7.1 got=dts-x/7.1 via=audioinfo")
                .count(),
            1,
            "exactly one fused T8: {tail:?}"
        );
        assert!(
            tail.contains("expectation audio=dts-x basis=patch=y,edid=n,out=earc"),
            "the fused T15 with it: {tail:?}"
        );
        assert!(!tail.contains("other/n"), "never the bare report's descriptor: {tail:?}");
        tick(&mut session, 103);
        assert_eq!(
            tail_from(before).matches("audio confirmed").count(),
            1,
            "still exactly one after another poll"
        );
    }

    /// A single-track `audioInfo` confirmation after a `selectTrack` (the
    /// device shape) must not shrink the fused list or poison the check:
    /// `tracks` stays the 3-row source list, `selected` moves to the
    /// confirmed track, and the `trackSelected` verification compares fused
    /// descriptors — confirmed, no mismatch.
    #[test]
    fn single_audio_info_confirmation_in_playing_keeps_fused_list_and_verifies() {
        let _serial = nj_base::testlock::serial();
        reset_quarantine_for_test();
        let mut session = playing_session();
        let sub = session.client_mut().transport().request_of("subscribe");
        session.client_mut().transport().queue(
            sub,
            "subscribe",
            r#"{"sourceInfo":{"audioTrackInfo":[{"codec":"DTS:X","channels":8,"language":"en","pid":257},{"codec":"AC3","channels":6,"language":"en","pid":258},{"codec":"AAC","channels":2,"language":"en","pid":259}]}}"#,
        );
        tick(&mut session, 30);
        assert_eq!(session.tracks().len(), 3, "premise: fused list in Playing");
        session.select_audio(1, 40).unwrap();
        let select = session.client_mut().transport().request_of("selectTrack");
        session
            .client_mut()
            .transport()
            .queue(select, "selectTrack", r#"{"returnValue":true,"mediaId":"m1"}"#);
        tick(&mut session, 41);
        let log_path = nj_base::eventlog::events_log();
        let before = std::fs::metadata(&log_path).map_or(0, |m| m.len());
        session.client_mut().transport().queue(
            sub,
            "subscribe",
            r#"{"audioInfo":{"track":1,"mediaId":"m1"}}"#,
        );
        tick(&mut session, 42);
        assert_eq!(session.tracks().len(), 3, "the single confirmation did not shrink tracks");
        assert!(!session.tracks()[0].selected);
        assert!(session.tracks()[1].selected, "selected moved to the confirmed track");
        assert_eq!(session.selected_audio(), Some(1), "verified via the fused descriptors");
        let tail = std::fs::read(&log_path)
            .ok()
            .filter(|b| b.len() as u64 >= before)
            .map(|b| String::from_utf8_lossy(&b[before as usize..]).into_owned())
            .unwrap_or_default();
        assert!(
            tail.contains("audio confirmed index=1 want=ac3/5.1 got=ac3/5.1 via=trackselected"),
            "confirmed with the fused descriptor: {tail:?}"
        );
        assert!(!tail.contains("audio mismatch"), "no mismatch from the bare report: {tail:?}");
        assert!(!tail.contains("other/n"), "never the bare report's descriptor: {tail:?}");
    }

    /// `playing` with no accepted `currentTime` after it: bounded by
    /// `PLAY_TIMEOUT_MS` from `playing`, then the one handoff — the play
    /// must not sit in `Playing` forever without T10.
    #[test]
    fn playing_without_first_current_time_times_out_to_handoff() {
        let _serial = nj_base::testlock::serial();
        reset_quarantine_for_test();
        let mut session = begun(None, None);
        loaded_session(&mut session, 10);
        audio_info_then_play(&mut session, 12);
        let play = session.client_mut().transport().request_of("play");
        let sub = session.client_mut().transport().request_of("subscribe");
        session
            .client_mut()
            .transport()
            .queue(play, "play", r#"{"returnValue":true,"mediaId":"m1"}"#);
        tick(&mut session, 20);
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"playing":true,"mediaId":"m1"}"#);
        tick(&mut session, 21);
        assert_eq!(session.state(), SessionState::Playing);
        assert!(session.play_ok_pending.is_some(), "premise: T10 waits for its sample");
        // No currentTime ever arrives.
        let effects = tick(&mut session, 21 + PLAY_TIMEOUT_MS + 1);
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, UriEffect::HandedOff { reason, .. } if *reason == "play-timeout")),
            "the first-sample deadline hands off: {effects:?}"
        );
        assert_eq!(session.state(), SessionState::HandedOff);
    }

    /// The same first sample arriving inside the deadline speaks T10 and
    /// disarms the deadline: no later handoff.
    #[test]
    fn first_current_time_in_time_speaks_t10_and_disarms_deadline() {
        let _serial = nj_base::testlock::serial();
        reset_quarantine_for_test();
        let mut session = begun(None, None);
        loaded_session(&mut session, 10);
        audio_info_then_play(&mut session, 12);
        let play = session.client_mut().transport().request_of("play");
        let sub = session.client_mut().transport().request_of("subscribe");
        session
            .client_mut()
            .transport()
            .queue(play, "play", r#"{"returnValue":true,"mediaId":"m1"}"#);
        tick(&mut session, 20);
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"playing":true,"mediaId":"m1"}"#);
        tick(&mut session, 21);
        let log_path = nj_base::eventlog::events_log();
        let before = std::fs::metadata(&log_path).map_or(0, |m| m.len());
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"currentTime":5000,"mediaId":"m1"}"#);
        tick(&mut session, 22);
        assert!(session.play_ok_pending.is_none(), "the sample spoke the T10");
        let tail = std::fs::read(&log_path)
            .ok()
            .filter(|b| b.len() as u64 >= before)
            .map(|b| String::from_utf8_lossy(&b[before as usize..]).into_owned())
            .unwrap_or_default();
        assert!(tail.contains("play ok"), "T10 in time: {tail:?}");
        let effects = tick(&mut session, 22 + PLAY_TIMEOUT_MS + 5_000);
        assert_eq!(session.state(), SessionState::Playing, "no deadline handoff after T10");
        assert!(
            !effects.iter().any(|e| matches!(e, UriEffect::HandedOff { .. })),
            "{effects:?}"
        );
    }

    #[test]
    fn desired_audio_already_selected_sends_no_select_track() {
        let _serial = nj_base::testlock::serial();
        let mut session = begun(Some(3), None);
        loaded_session(&mut session, 10);
        let sub = session.client_mut().transport().request_of("subscribe");
        session.client_mut().transport().queue(
            sub,
            "subscribe",
            r#"{"audioInfo":{"track":3,"codec":"DTS","channels":6,"mediaId":"m1"}}"#,
        );
        tick(&mut session, 100);
        assert_eq!(session.selected_audio(), Some(3));
        tick(&mut session, 101);
        assert!(!session.client_mut().transport().methods().contains(&"selectTrack"));
        assert!(session.client_mut().transport().methods().contains(&"play"));
    }

    #[test]
    fn desired_audio_is_selected_and_verified_before_play() {
        let _serial = nj_base::testlock::serial();
        let mut session = begun(Some(2), None);
        loaded_session(&mut session, 10);
        let sub = session.client_mut().transport().request_of("subscribe");
        session.client_mut().transport().queue(
            sub,
            "subscribe",
            r#"{"audioInfo":{"track":0,"tracks":[{"index":0,"codec":"AAC","channels":6},{"index":2,"codec":"DTS","channels":6}],"mediaId":"m1"}}"#,
        );
        tick(&mut session, 100);
        assert!(session.client_mut().transport().methods().contains(&"selectTrack"));
        assert!(!session.client_mut().transport().methods().contains(&"play"));
        let select = session.client_mut().transport().request_of("selectTrack");
        session
            .client_mut()
            .transport()
            .queue(select, "selectTrack", r#"{"returnValue":true,"mediaId":"m1"}"#);
        tick(&mut session, 101);
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"trackSelected":{"type":"audio","index":2},"mediaId":"m1"}"#);
        tick(&mut session, 102);
        assert_eq!(session.selected_audio(), Some(2));
        assert!(session.client_mut().transport().methods().contains(&"play"));
    }

    #[test]
    fn play_waits_for_audio_info() {
        let _serial = nj_base::testlock::serial();
        reset_quarantine_for_test();
        let mut session = begun(None, None);
        loaded_session(&mut session, 10);
        assert!(
            !session.client_mut().transport().methods().contains(&"play"),
            "loaded is not playable: no audioInfo has arrived yet"
        );
        let sub = session.client_mut().transport().request_of("subscribe");
        session.client_mut().transport().queue(
            sub,
            "subscribe",
            r#"{"audioInfo":{"track":0,"codec":"AAC","channels":2,"mediaId":"m1"}}"#,
        );
        tick(&mut session, 20);
        assert!(
            !session.client_mut().transport().methods().contains(&"play"),
            "the poll carrying audioInfo never plays: the route glue settles between polls"
        );
        tick(&mut session, 21);
        assert!(
            session.client_mut().transport().methods().contains(&"play"),
            "once audioInfo has landed and a poll has passed, play is sent"
        );
        assert_eq!(session.state(), SessionState::PlaySent);
    }

    #[test]
    fn audio_info_deadline_hands_off() {
        let _serial = nj_base::testlock::serial();
        reset_quarantine_for_test();
        let mut session = begun(None, Some(42_000));
        loaded_session(&mut session, 10);
        // audioInfo never arrives: no play is ever sent, and PLAY_TIMEOUT_MS
        // from loaded is the deadline that hands off (at the resume target).
        let effects = tick(&mut session, 11 + PLAY_TIMEOUT_MS + 1);
        assert!(
            !session.client_mut().transport().methods().contains(&"play"),
            "no default-track play while waiting for audioInfo"
        );
        assert!(
            effects.iter().any(|e| matches!(e, UriEffect::HandedOff { position_ms: Some(42_000), reason, .. } if *reason == "play-timeout")),
            "the audioInfo deadline hands off at the armed resume: {effects:?}"
        );
        assert_eq!(session.state(), SessionState::HandedOff);
    }

    #[test]
    fn service_error_prepares_the_feed_then_hands_off_once() {
        let _serial = nj_base::testlock::serial();
        let mut session = playing_session();
        let sub = session.client_mut().transport().request_of("subscribe");
        session.client_mut().transport().queue(
            sub,
            "subscribe",
            r#"{"error":{"errorCode":200,"errorText":"Audio Codec Not Supported"},"mediaId":"m1"}"#,
        );
        let effects = tick(&mut session, 1_000);
        let prepare_at = effects.iter().position(|e| matches!(e, UriEffect::PrepareFeed { .. }));
        let handoff_at = effects.iter().position(|e| matches!(e, UriEffect::HandedOff { .. }));
        assert!(prepare_at.is_some() && handoff_at.is_some() && prepare_at < handoff_at, "{effects:?}");
        assert!(
            matches!(
                &effects[handoff_at.unwrap()],
                UriEffect::HandedOff { position_ms: Some(4_000), .. }
            ),
            "the handoff resumes at confirmed 5000 minus the backoff, not the interpolated display: {effects:?}"
        );
        assert!(!session.window_live(), "the old window is destroyed before the handoff");
        assert!(tick(&mut session, 2_000).is_empty(), "exactly once");
    }

    #[test]
    fn end_of_stream_sets_ended_and_releases_without_a_handoff() {
        let _serial = nj_base::testlock::serial();
        crate::player::SHARED.reset_session();
        let mut session = playing_session();
        let sub = session.client_mut().transport().request_of("subscribe");
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"endOfStream":true,"mediaId":"m1"}"#);
        let effects = tick(&mut session, 100);
        assert_eq!(effects, [UriEffect::PlaneBound { bound: false }, UriEffect::Ended]);
        assert_eq!(session.state(), SessionState::Ended);
        assert!(crate::player::SHARED.ended.load(Relaxed));
        assert!(tick(&mut session, 200).is_empty());
    }

    #[test]
    fn user_stop_releases_without_a_handoff() {
        let _serial = nj_base::testlock::serial();
        let mut session = playing_session();
        session.stop(100);
        let effects = tick(&mut session, 101);
        assert_eq!(effects, [UriEffect::PlaneBound { bound: false }, UriEffect::Released]);
        assert_eq!(session.state(), SessionState::Released);
        assert!(!session.window_live());
    }

    #[test]
    fn shared_contract_writes_duration_playpos_and_seen_frame() {
        let _serial = nj_base::testlock::serial();
        crate::player::SHARED.reset_session();
        let mut session = UriSession::new(Fake::default(), FakeWindow::new());
        session.begin(
            "http://h/v.mkv".into(),
            "app",
            None,
            None,
            3_600_000_000_000,
            "mkv",
            "hevc",
            1,
            0,
            None,
            0,
        );
        assert_eq!(crate::player::SHARED.duration_ns.load(Relaxed), 3_600_000_000_000);
        loaded_session(&mut session, 10);
        audio_info_then_play(&mut session, 12);
        let play = session.client_mut().transport().request_of("play");
        session
            .client_mut()
            .transport()
            .queue(play, "play", r#"{"returnValue":true,"mediaId":"m1"}"#);
        tick(&mut session, 20);
        let sub = session.client_mut().transport().request_of("subscribe");
        session.client_mut().transport().queue(
            sub,
            "subscribe",
            r#"{"playing":true,"mediaId":"m1"}"#,
        );
        tick(&mut session, 21);
        assert_eq!(session.state(), SessionState::Playing);
        assert!(
            !crate::player::SHARED.seen_frame.load(Relaxed),
            "placed and playing, but no accepted sample yet: no picture evidence"
        );
        session.client_mut().transport().queue(
            sub,
            "subscribe",
            r#"{"currentTime":12345,"videoInfo":{"width":1920,"height":1040},"mediaId":"m1"}"#,
        );
        tick(&mut session, 100);
        assert_eq!(crate::player::SHARED.playpos_ns.load(Relaxed), 12_345_000_000);
        assert!(
            crate::player::SHARED.seen_frame.load(Relaxed),
            "the first accepted sample in Playing presents"
        );
        crate::player::SHARED.reset_session();
    }

    /// `seen_frame` is picture evidence: neither the window place (plane bound)
    /// nor a `VideoInfo` (size) nor the `playing` event alone may set it — only
    /// the first accepted `CurrentTime` sample in `Playing` does.
    #[test]
    fn seen_frame_waits_for_the_first_accepted_sample() {
        let _serial = nj_base::testlock::serial();
        crate::player::SHARED.reset_session();
        let mut session = begun(None, None);
        loaded_session(&mut session, 10);
        assert!(
            !crate::player::SHARED.seen_frame.load(Relaxed),
            "window placed: the plane is bound, not a picture"
        );
        audio_info_then_play(&mut session, 12);
        let play = session.client_mut().transport().request_of("play");
        session
            .client_mut()
            .transport()
            .queue(play, "play", r#"{"returnValue":true,"mediaId":"m1"}"#);
        tick(&mut session, 20);
        let sub = session.client_mut().transport().request_of("subscribe");
        session.client_mut().transport().queue(
            sub,
            "subscribe",
            r#"{"playing":true,"mediaId":"m1"}"#,
        );
        tick(&mut session, 21);
        assert_eq!(session.state(), SessionState::Playing);
        assert!(
            !crate::player::SHARED.seen_frame.load(Relaxed),
            "playing event alone: still no sample, no picture"
        );
        session.client_mut().transport().queue(
            sub,
            "subscribe",
            r#"{"videoInfo":{"width":1920,"height":1040},"mediaId":"m1"}"#,
        );
        tick(&mut session, 22);
        assert!(
            !crate::player::SHARED.seen_frame.load(Relaxed),
            "VideoInfo is size evidence, never a presented frame"
        );
        session.client_mut().transport().queue(
            sub,
            "subscribe",
            r#"{"currentTime":5000,"mediaId":"m1"}"#,
        );
        tick(&mut session, 23);
        assert_eq!(session.clock().confirmed_ms(), Some(5_000));
        assert!(
            crate::player::SHARED.seen_frame.load(Relaxed),
            "the first accepted sample in Playing presents"
        );
        crate::player::SHARED.reset_session();
    }

    #[test]
    fn hot_switch_across_descriptors_pauses_selects_and_resumes() {
        let _serial = nj_base::testlock::serial();
        let mut session = begun(Some(0), None);
        loaded_session(&mut session, 10);
        let sub = session.client_mut().transport().request_of("subscribe");
        session.client_mut().transport().queue(
            sub,
            "subscribe",
            r#"{"audioInfo":{"track":0,"tracks":[{"index":0,"codec":"AAC","channels":6},{"index":1,"codec":"DTS","channels":6},{"index":2,"codec":"AAC","channels":6}],"mediaId":"m1"}}"#,
        );
        tick(&mut session, 50);
        tick(&mut session, 51);
        let play = session.client_mut().transport().request_of("play");
        session
            .client_mut()
            .transport()
            .queue(play, "play", r#"{"returnValue":true,"mediaId":"m1"}"#);
        tick(&mut session, 51);
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"playing":true,"mediaId":"m1"}"#);
        tick(&mut session, 52);
        assert_eq!(session.state(), SessionState::Playing);
        // Same descriptor as the current track (AAC 6ch) on this explicit
        // list: the select is skipped as same-descriptor, told apart from a
        // genuine Busy refusal.
        assert_eq!(
            session.select_audio(2, 90),
            Err(SelectAudioError::SkippedSameDescriptor)
        );
        let before = session.client_mut().transport().sent.len();
        session.select_audio(1, 100).unwrap();
        let sent = &session.client_mut().transport().sent[before..];
        assert_eq!(sent[0].1, "pause", "pause first across a descriptor change");
        assert_eq!(sent[1].1, "selectTrack");
        let select = session.client_mut().transport().request_of("selectTrack");
        session
            .client_mut()
            .transport()
            .queue(select, "selectTrack", r#"{"returnValue":true,"mediaId":"m1"}"#);
        tick(&mut session, 101);
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"trackSelected":{"type":"audio","index":1},"mediaId":"m1"}"#);
        tick(&mut session, 102);
        assert_eq!(session.selected_audio(), Some(1));
        assert!(
            session.client_mut().transport().methods().iter().filter(|m| **m == "play").count() >= 2,
            "resumed after the verified switch"
        );
    }
    #[test]
    fn pause_has_a_deadline() {
        let _serial = nj_base::testlock::serial();
        let mut session = playing_session();
        session.pause(100).unwrap();
        // No `paused` event ever arrives (a real case): at 3 s frozen the pause is
        // assumed — and crucially there is no handoff for an unconfirmed pause.
        let effects = tick(&mut session, 100 + PAUSE_ASSUME_MS);
        assert!(session.is_paused());
        assert!(!effects.iter().any(|e| matches!(e, UriEffect::HandedOff { .. })), "{effects:?}");
        // A late `paused` after the assumption is harmless.
        let sub = session.client_mut().transport().request_of("subscribe");
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"paused":true,"mediaId":"m1"}"#);
        tick(&mut session, 3_200);
        assert!(session.is_paused());
        assert_eq!(session.state(), SessionState::Playing);
        // Resume confirms only on the first currentTime, not on `playing`.
        session.resume(3_300).unwrap();
        let play = session.client_mut().transport().request_of("play");
        session
            .client_mut()
            .transport()
            .queue(play, "play", r#"{"returnValue":true,"mediaId":"m1"}"#);
        tick(&mut session, 3_400);
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"playing":true,"mediaId":"m1"}"#);
        tick(&mut session, 3_401);
        assert!(session.is_paused(), "playing alone never confirms a resume");
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"currentTime":9000,"mediaId":"m1"}"#);
        tick(&mut session, 3_500);
        assert!(!session.is_paused());
    }

    #[test]
    fn place_zero_declines() {
        let _serial = nj_base::testlock::serial();
        let mut session = UriSession::new(
            Fake::default(),
            FakeWindow {
                place_rv: 0,
                ..FakeWindow::new()
            },
        );
        session.begin(
            "http://h/v.mkv".into(),
            "app",
            None,
            None,
            0,
            "mkv",
            "hevc",
            1,
            0,
            None,
            0,
        );
        let effects = tick(&mut session, 10);
        assert_eq!(session.window.placed.len(), 2, "initial place + one canvas retry");
        assert!(
            effects.iter().any(|e| matches!(e, UriEffect::HandedOff { reason, .. } if *reason == "window-unconfirmed")),
            "{effects:?}"
        );
        assert!(
            !session.client_mut().transport().methods().contains(&"load"),
            "never load (let alone play) on an unconfirmed plane"
        );
    }

    #[test]
    fn video_info_is_clamped() {
        let _serial = nj_base::testlock::serial();
        let mut session = playing_session();
        session.window.placed.clear();
        let sub = session.client_mut().transport().request_of("subscribe");
        // Degenerate 0x0: ignored entirely, a good source is never overwritten by it.
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"videoInfo":{"width":0,"height":0},"mediaId":"m1"}"#);
        tick(&mut session, 100);
        assert!(session.window.placed.is_empty(), "0x0 places nothing");
        // Legitimate coded size beyond the canvas passes through (3840 on a 1920 canvas).
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"videoInfo":{"width":3840,"height":1608},"mediaId":"m1"}"#);
        tick(&mut session, 101);
        assert_eq!(session.window.placed.last(), Some(&(3840, 1608)));
        // Absurd sizes clamp to the 8K ceiling.
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"videoInfo":{"width":16384,"height":8640},"mediaId":"m1"}"#);
        tick(&mut session, 102);
        assert_eq!(session.window.placed.last(), Some(&(7680, 4320)));
        assert_eq!(session.state(), SessionState::Playing);
    }

    #[test]
    fn only_seek_done_lands() {
        let _serial = nj_base::testlock::serial();
        let mut session = playing_session();
        session.seek(60_000, 100).unwrap();
        let seek = session.client_mut().transport().request_of("seek");
        session
            .client_mut()
            .transport()
            .queue(seek, "seek", r#"{"returnValue":true,"mediaId":"m1"}"#);
        tick(&mut session, 101);
        assert_eq!(session.state(), SessionState::Seeking, "an ack is never a landing");
    }

    #[test]
    fn seek_done_needs_its_id() {
        let _serial = nj_base::testlock::serial();
        let mut session = playing_session();
        session.seek(60_000, 100).unwrap();
        let sub = session.client_mut().transport().request_of("subscribe");
        // Bare seekDone (no media id) and another media's seekDone: neither lands.
        session.client_mut().transport().queue(sub, "subscribe", r#"{"seekDone":true}"#);
        tick(&mut session, 101);
        assert_eq!(session.state(), SessionState::Seeking);
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"seekDone":{"mediaId":"other"},"currentTime":1}"#);
        tick(&mut session, 102);
        assert_eq!(session.state(), SessionState::Seeking);
        // The loaded media's attributed seekDone, then its first currentTime, lands.
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"seekDone":{"mediaId":"m1"},"currentTime":59900}"#);
        tick(&mut session, 103);
        assert_eq!(session.state(), SessionState::Playing);
    }

    fn playing_with_delayed_release() -> TestSession {
        let mut session = UriSession::new(
            Fake {
                release_after_polls: 3,
                ..Fake::default()
            },
            FakeWindow::new(),
        );
        session.begin(
            "http://h/v.mkv?ApiKey=t".into(),
            "app",
            None,
            None,
            3_600_000_000_000,
            "mkv",
            "hevc",
            1,
            0,
            Some(ExpectationBasis {
                patch: true,
                edid_dts: true,
                out: nj_platform::tv::uri::diag::SoundOut::Earc,
            }),
            0,
        );
        loaded_session(&mut session, 10);
        let sub = session.client_mut().transport().request_of("subscribe");
        session.client_mut().transport().queue(
            sub,
            "subscribe",
            r#"{"audioInfo":{"track":0,"codec":"AAC","channels":2,"mediaId":"m1"}}"#,
        );
        tick(&mut session, 12);
        tick(&mut session, 13);
        let play = session.client_mut().transport().request_of("play");
        session
            .client_mut()
            .transport()
            .queue(play, "play", r#"{"returnValue":true,"mediaId":"m1"}"#);
        tick(&mut session, 20);
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"playing":true,"mediaId":"m1"}"#);
        tick(&mut session, 21);
        assert_eq!(session.state(), SessionState::Playing);
        session
    }

    #[test]
    fn release_is_confirmed_before_destroy() {
        let _serial = nj_base::testlock::serial();
        reset_quarantine_for_test();
        let mut session = playing_with_delayed_release();
        let sub = session.client_mut().transport().request_of("subscribe");
        session.client_mut().transport().queue(
            sub,
            "subscribe",
            r#"{"error":{"errorCode":200,"errorText":"boom"},"mediaId":"m1"}"#,
        );
        // Failure decided: PrepareFeed fires, but no handoff and no destroy yet —
        // the release is not confirmed (the fake needs 3 polls after close).
        let effects = tick(&mut session, 1_000);
        assert!(effects.iter().any(|e| matches!(e, UriEffect::PrepareFeed { .. })), "{effects:?}");
        assert!(!effects.iter().any(|e| matches!(e, UriEffect::HandedOff { .. })), "{effects:?}");
        assert!(session.window_live(), "destroy only ever follows a confirmed release");
        let mut effects = Vec::new();
        for now in 1_001..1_010 {
            effects = tick(&mut session, now);
            if effects.iter().any(|e| matches!(e, UriEffect::HandedOff { .. })) {
                break;
            }
        }
        assert!(effects.iter().any(|e| matches!(e, UriEffect::HandedOff { .. })), "{effects:?}");
        assert!(!session.window_live(), "destroyed after the confirmed release");
        assert!(!uri_quarantined(), "a confirmed release never quarantines");
    }

    #[test]
    fn quarantined_session_never_offers_uri_again() {
        let _serial = nj_base::testlock::serial();
        reset_quarantine_for_test();
        let mut session = UriSession::new(
            Fake {
                release_after_polls: u32::MAX,
                ..Fake::default()
            },
            FakeWindow::new(),
        );
        session.begin(
            "http://h/v.mkv?ApiKey=t".into(),
            "app",
            None,
            None,
            3_600_000_000_000,
            "mkv",
            "hevc",
            1,
            0,
            None,
            0,
        );
        loaded_session(&mut session, 10);
        audio_info_then_play(&mut session, 12);
        let play = session.client_mut().transport().request_of("play");
        let sub = session.client_mut().transport().request_of("subscribe");
        session
            .client_mut()
            .transport()
            .queue(play, "play", r#"{"returnValue":true,"mediaId":"m1"}"#);
        tick(&mut session, 20);
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"playing":true,"mediaId":"m1"}"#);
        tick(&mut session, 21);
        session.client_mut().transport().queue(
            sub,
            "subscribe",
            r#"{"error":{"errorCode":200,"errorText":"boom"},"mediaId":"m1"}"#,
        );
        tick(&mut session, 1_000);
        assert!(session.window_live(), "unconfirmed release: window left alone");
        let effects = tick(&mut session, 1_000 + RELEASE_ALLOWANCE_MS + 1);
        assert!(
            effects.iter().any(|e| matches!(e, UriEffect::HandedOff { .. })),
            "the allowance lapse still hands off, window quarantined: {effects:?}"
        );
        assert!(uri_quarantined(), "sealed for the rest of the process");
        // Every later play is offered feed only: begin refuses without a bus call.
        let mut next = begun(None, None);
        assert_eq!(next.state(), SessionState::HandedOff);
        assert!(next.client_mut().transport().sent.is_empty(), "no register, no load");
        assert!(!next.handoff_available());
        reset_quarantine_for_test();
    }

    #[test]
    fn window_is_per_session() {
        let _serial = nj_base::testlock::serial();
        reset_quarantine_for_test();
        let mut session = begun(None, None);
        loaded_session(&mut session, 10);
        assert_eq!(session.window.creates, 1);
        session.stop(100);
        tick(&mut session, 101);
        assert!(!session.window_live());
        assert!(session.window.released, "destroyed with its session, after release");
        // The next play on the same session object makes a fresh window.
        session.begin(
            "http://h/v2.mkv".into(),
            "app",
            None,
            None,
            0,
            "mkv",
            "h264",
            1,
            0,
            None,
            200,
        );
        loaded_session(&mut session, 210);
        assert_eq!(session.window.creates, 2, "one window per session, never shared");
    }

    #[test]
    fn teardown_always_unloads() {
        let _serial = nj_base::testlock::serial();
        reset_quarantine_for_test();
        let mut session = playing_session();
        session.stop(100);
        let effects = tick(&mut session, 101);
        assert_eq!(effects, [UriEffect::PlaneBound { bound: false }, UriEffect::Released]);
        assert!(
            session.client_mut().transport().methods().contains(&"unload"),
            "stop always unloads before the release fence"
        );
    }

    #[test]
    fn drop_hands_off_once() {
        let _serial = nj_base::testlock::serial();
        reset_quarantine_for_test();
        let mut session = playing_session();
        let sub = session.client_mut().transport().request_of("subscribe");
        session.client_mut().transport().queue(
            sub,
            "subscribe",
            r#"{"error":{"errorCode":200,"errorText":"boom"},"mediaId":"m1"}"#,
        );
        let mut handed = 0;
        let mut prepared = 0;
        for now in [1_000, 1_100, 1_200, 1_300, 1_400] {
            for effect in tick(&mut session, now) {
                match effect {
                    UriEffect::HandedOff { .. } => handed += 1,
                    UriEffect::PrepareFeed { .. } => prepared += 1,
                    _ => {}
                }
            }
        }
        assert_eq!((prepared, handed), (1, 1), "one preparation, one handoff, ever");
    }

    #[test]
    fn load_timeout_unloads_first() {
        let _serial = nj_base::testlock::serial();
        let mut session = begun(None, None);
        tick(&mut session, 1); // load sent
        let load = session.client_mut().transport().request_of("load");
        // The load reply carries the mediaId but loadCompleted never arrives.
        session
            .client_mut()
            .transport()
            .queue(load, "load", r#"{"returnValue":true,"mediaId":"m1"}"#);
        tick(&mut session, 2);
        let effects = tick(&mut session, 2 + LOAD_TIMEOUT_MS + 1);
        assert!(
            effects.iter().any(|e| matches!(e, UriEffect::HandedOff { reason, .. } if *reason == "load-timeout")),
            "{effects:?}"
        );
        let methods = session.client_mut().transport().methods();
        assert!(methods.contains(&"unload"), "unload precedes the handoff effect: {methods:?}");
    }
    #[test]
    fn stale_current_time_after_seek_done_is_discarded() {
        let _serial = nj_base::testlock::serial();
        let mut session = playing_session();
        session.seek(60_000, 100).unwrap();
        let sub = session.client_mut().transport().request_of("subscribe");
        // seekDone lands with no sample in the same message.
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"seekDone":{"mediaId":"m1"}}"#);
        tick(&mut session, 110);
        assert_eq!(session.state(), SessionState::Seeking);
        // A pre-seek sample delivered late (old position): far from the target,
        // so it cannot masquerade as the new epoch's first sample.
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"currentTime":5100,"mediaId":"m1"}"#);
        tick(&mut session, 120);
        assert_eq!(session.state(), SessionState::Seeking, "still awaiting a landing sample");
        assert_eq!(session.clock().confirmed_ms(), Some(5000), "confirmed never moved");
        assert!(session.clock().discarded() >= 1, "the stale sample was counted");
        // The real first sample lands the seek.
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"currentTime":59900,"mediaId":"m1"}"#);
        tick(&mut session, 130);
        assert_eq!(session.state(), SessionState::Playing);
        assert_eq!(session.clock().confirmed_ms(), Some(59_900));
    }

    #[test]
    fn a_discarded_sample_never_confirms_a_resume() {
        let _serial = nj_base::testlock::serial();
        let mut session = playing_session();
        session.pause(100).unwrap();
        session.resume(200).unwrap();
        let sub = session.client_mut().transport().request_of("subscribe");
        // A sample arrives before `playing`: the clock is still frozen from the
        // pause, so it is discarded — and must not confirm the resume.
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"currentTime":99999,"mediaId":"m1"}"#);
        tick(&mut session, 210);
        assert!(session.is_paused(), "a discarded sample confirms nothing");
        assert_eq!(session.clock().confirmed_ms(), Some(5000));
        // Playing, then a fresh sample: now the resume confirms.
        let play = session.client_mut().transport().request_of("play");
        session
            .client_mut()
            .transport()
            .queue(play, "play", r#"{"returnValue":true,"mediaId":"m1"}"#);
        tick(&mut session, 220);
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"playing":true,"mediaId":"m1"}"#);
        tick(&mut session, 230);
        assert!(session.is_paused(), "playing alone still confirms nothing");
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"currentTime":5300,"mediaId":"m1"}"#);
        tick(&mut session, 240);
        assert!(!session.is_paused());
        assert_eq!(session.clock().confirmed_ms(), Some(5300));
    }

    #[test]
    fn multiple_seeks_coalesce_to_the_latest_target() {
        let _serial = nj_base::testlock::serial();
        let mut session = playing_session();
        session.seek(60_000, 100).unwrap();
        session.seek(90_000, 110).unwrap();
        let seeks = session
            .client_mut()
            .transport()
            .methods()
            .iter()
            .filter(|m| **m == "seek")
            .count();
        assert_eq!(seeks, 1, "one seek in flight at the client; the second is queued");
        let sub = session.client_mut().transport().request_of("subscribe");
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"seekDone":{"mediaId":"m1"},"currentTime":59900}"#);
        tick(&mut session, 120);
        // Landed at 60s, then the coalesced 90s seek went out immediately.
        let seeks = session
            .client_mut()
            .transport()
            .methods()
            .iter()
            .filter(|m| **m == "seek")
            .count();
        assert_eq!(seeks, 2);
        assert_eq!(session.state(), SessionState::Seeking);
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"seekDone":{"mediaId":"m1"},"currentTime":89800}"#);
        tick(&mut session, 130);
        assert_eq!(session.state(), SessionState::Playing);
        assert_eq!(session.clock().confirmed_ms(), Some(89_800));
    }
    #[test]
    fn play_never_answered_hands_off() {
        let _serial = nj_base::testlock::serial();
        reset_quarantine_for_test();
        let mut session = begun(None, None);
        loaded_session(&mut session, 10);
        audio_info_then_play(&mut session, 12);
        assert_eq!(session.state(), SessionState::PlaySent, "play sent, awaiting playing");
        let effects = tick(&mut session, 13 + PLAY_TIMEOUT_MS + 1);
        assert!(
            effects.iter().any(|e| matches!(e, UriEffect::HandedOff { reason, .. } if *reason == "play-timeout")),
            "{effects:?}"
        );
        let loads = session.client_mut().transport().methods().iter().filter(|m| **m == "load").count();
        assert_eq!(loads, 1, "no second load after the play deadline");
    }

    #[test]
    fn window_create_failure_declines_before_load() {
        let _serial = nj_base::testlock::serial();
        reset_quarantine_for_test();
        let mut session = UriSession::new(
            Fake::default(),
            FakeWindow {
                create_fails: true,
                ..FakeWindow::new()
            },
        );
        session.begin(
            "http://h/v.mkv".into(),
            "app",
            None,
            None,
            0,
            "mkv",
            "hevc",
            1,
            0,
            None,
            0,
        );
        let effects = tick(&mut session, 10);
        assert!(
            effects.iter().any(|e| matches!(e, UriEffect::HandedOff { reason, .. } if *reason == "window-unconfirmed")),
            "{effects:?}"
        );
        assert!(
            !session.client_mut().transport().methods().contains(&"load"),
            "never load without a window"
        );
        assert!(!session.window_live());
    }
    #[test]
    fn video_info_is_not_a_picture() {
        let _serial = nj_base::testlock::serial();
        reset_quarantine_for_test();
        let mut session = playing_session();
        // Undo the bound-plane proof from the initial place, then let a videoInfo
        // arrive whose place refuses: videoInfo alone must declare no picture.
        crate::player::SHARED.seen_frame.store(false, Relaxed);
        session.window.place_rv = 0;
        let sub = session.client_mut().transport().request_of("subscribe");
        session.client_mut().transport().queue(
            sub,
            "subscribe",
            r#"{"videoInfo":{"width":1920,"height":1040},"mediaId":"m1"}"#,
        );
        tick(&mut session, 100);
        assert!(
            !crate::player::SHARED.seen_frame.load(Relaxed),
            "videoInfo is size evidence, never a presented frame"
        );
    }

    #[test]
    fn buffering_end_keeps_a_paused_clock_frozen() {
        let _serial = nj_base::testlock::serial();
        let mut session = playing_session();
        session.pause(100).unwrap();
        let sub = session.client_mut().transport().request_of("subscribe");
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"bufferingStart":true,"mediaId":"m1"}"#);
        tick(&mut session, 200);
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"bufferingEnd":true,"mediaId":"m1"}"#);
        tick(&mut session, 300);
        assert!(session.is_paused());
        assert_eq!(
            session.clock_mut().now_ms(5_000),
            Some(5078),
            "bufferingEnd must not restart a user-paused clock"
        );
    }

    #[test]
    fn hot_switch_while_paused_does_not_resume() {
        let _serial = nj_base::testlock::serial();
        reset_quarantine_for_test();
        let mut session = begun(Some(0), None);
        loaded_session(&mut session, 10);
        let sub = session.client_mut().transport().request_of("subscribe");
        session.client_mut().transport().queue(
            sub,
            "subscribe",
            r#"{"audioInfo":{"track":0,"tracks":[{"index":0,"codec":"AAC","channels":6},{"index":1,"codec":"DTS","channels":6}],"mediaId":"m1"}}"#,
        );
        tick(&mut session, 50);
        tick(&mut session, 51);
        let play = session.client_mut().transport().request_of("play");
        session
            .client_mut()
            .transport()
            .queue(play, "play", r#"{"returnValue":true,"mediaId":"m1"}"#);
        tick(&mut session, 51);
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"playing":true,"mediaId":"m1"}"#);
        tick(&mut session, 52);
        session.pause(100).unwrap();
        let plays_before = session
            .client_mut()
            .transport()
            .methods()
            .iter()
            .filter(|m| **m == "play")
            .count();
        session.select_audio(1, 200).unwrap();
        let select = session.client_mut().transport().request_of("selectTrack");
        session
            .client_mut()
            .transport()
            .queue(select, "selectTrack", r#"{"returnValue":true,"mediaId":"m1"}"#);
        tick(&mut session, 201);
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"trackSelected":{"type":"audio","index":1},"mediaId":"m1"}"#);
        tick(&mut session, 202);
        assert_eq!(session.selected_audio(), Some(1));
        assert!(session.is_paused(), "a hot switch never resumes a paused play");
        let plays_after = session
            .client_mut()
            .transport()
            .methods()
            .iter()
            .filter(|m| **m == "play")
            .count();
        assert_eq!(plays_before, plays_after, "no play sent by the switch");
    }

    #[test]
    fn stop_during_a_pending_handoff_never_starts_feed() {
        let _serial = nj_base::testlock::serial();
        reset_quarantine_for_test();
        let mut session = playing_with_delayed_release();
        let sub = session.client_mut().transport().request_of("subscribe");
        session.client_mut().transport().queue(
            sub,
            "subscribe",
            r#"{"error":{"errorCode":200,"errorText":"boom"},"mediaId":"m1"}"#,
        );
        let effects = tick(&mut session, 1_000);
        assert!(effects.iter().any(|e| matches!(e, UriEffect::PrepareFeed { .. })));
        assert!(!effects.iter().any(|e| matches!(e, UriEffect::HandedOff { .. })));
        session.stop(1_100);
        let mut saw_released = false;
        for now in 1_101..1_120 {
            for effect in tick(&mut session, now) {
                assert!(
                    !matches!(effect, UriEffect::HandedOff { .. }),
                    "BACK during the fence must never start the feed"
                );
                if matches!(effect, UriEffect::Released) {
                    saw_released = true;
                }
            }
            if saw_released {
                break;
            }
        }
        assert!(saw_released);
        assert!(!session.window_live());
    }

    #[test]
    fn begin_clears_a_previous_duration() {
        let _serial = nj_base::testlock::serial();
        reset_quarantine_for_test();
        crate::player::SHARED.reset_session();
        let mut session = begun(None, None);
        assert_eq!(crate::player::SHARED.duration_ns.load(Relaxed), 3_600_000_000_000);
        session.begin(
            "http://h/v2.mkv".into(),
            "app",
            None,
            None,
            0,
            "mkv",
            "h264",
            1,
            0,
            None,
            500,
        );
        assert_eq!(
            crate::player::SHARED.duration_ns.load(Relaxed),
            0,
            "a duration-less begin clears the previous play's duration"
        );
        crate::player::SHARED.reset_session();
    }

    #[test]
    fn begin_clears_window_live() {
        let _serial = nj_base::testlock::serial();
        reset_quarantine_for_test();
        let mut session = begun(None, None);
        loaded_session(&mut session, 10);
        assert!(session.window_live());
        session.begin(
            "http://h/v2.mkv".into(),
            "app",
            None,
            None,
            0,
            "mkv",
            "h264",
            1,
            0,
            None,
            500,
        );
        assert!(!session.window_live(), "no window is live across a begin");
    }

    #[derive(Clone)]
    struct SharedFake(std::rc::Rc<std::cell::RefCell<Fake>>);

    impl SharedFake {
        fn queue(&self, request: u64, method: &str, payload: &str) {
            self.0.borrow_mut().queue(request, method, payload);
        }
        fn request_of(&self, method: &str) -> u64 {
            self.0.borrow().request_of(method)
        }
        fn unload_count(&self) -> usize {
            self.0
                .borrow()
                .methods()
                .iter()
                .filter(|m| **m == "unload")
                .count()
        }
    }

    impl UriMedia for SharedFake {
        fn register(
            &mut self,
            shape: Shape,
        ) -> Result<SessionId, TransportError> {
            self.0.borrow_mut().register(shape)
        }
        fn call(
            &mut self,
            session: SessionId,
            request: RequestId,
            method: &str,
            payload: &str,
        ) -> Result<(), TransportError> {
            self.0.borrow_mut().call(session, request, method, payload)
        }
        fn poll(&mut self, session: SessionId) -> Vec<Inbound> {
            self.0.borrow_mut().poll(session)
        }
        fn close(&mut self, session: SessionId) {
            self.0.borrow_mut().close(session);
        }
        fn released(&self, session: SessionId) -> bool {
            self.0.borrow().released(session)
        }
    }

    #[test]
    fn drop_stops_the_bus_and_unloads_once() {
        let _serial = nj_base::testlock::serial();
        reset_quarantine_for_test();
        let fake = SharedFake(std::rc::Rc::new(std::cell::RefCell::new(Fake::default())));
        let mut session = UriSession::new(fake.clone(), FakeWindow::new());
        session.begin(
            "http://h/v.mkv".into(),
            "app",
            None,
            None,
            0,
            "mkv",
            "hevc",
            1,
            0,
            None,
            0,
        );
        tick(&mut session, 1);
        let load = fake.request_of("load");
        fake.queue(load, "load", r#"{"returnValue":true,"mediaId":"m1","loadCompleted":true}"#);
        tick(&mut session, 2);
        let sub = fake.request_of("subscribe");
        fake.queue(
            sub,
            "subscribe",
            r#"{"audioInfo":{"track":0,"codec":"AAC","channels":2,"mediaId":"m1"}}"#,
        );
        tick(&mut session, 3);
        tick(&mut session, 4);
        let play = fake.request_of("play");
        fake.queue(play, "play", r#"{"returnValue":true,"mediaId":"m1"}"#);
        tick(&mut session, 5);
        fake.queue(sub, "subscribe", r#"{"playing":true,"mediaId":"m1"}"#);
        tick(&mut session, 6);
        assert_eq!(session.state(), SessionState::Playing);
        drop(session);
        assert_eq!(fake.unload_count(), 1, "Drop must unload the system pipeline exactly once");
    }
    #[test]
    fn select_refusal_carries_code_200_in_t7() {
        let _serial = nj_base::testlock::serial();
        reset_quarantine_for_test();
        let mut session = begun(Some(2), None);
        loaded_session(&mut session, 10);
        let sub = session.client_mut().transport().request_of("subscribe");
        session.client_mut().transport().queue(
            sub,
            "subscribe",
            r#"{"audioInfo":{"track":0,"tracks":[{"index":0,"codec":"AAC","channels":6},{"index":2,"codec":"DTS","channels":6}],"mediaId":"m1"}}"#,
        );
        tick(&mut session, 100);
        assert!(session.pending_select.is_some(), "the select is in flight");
        // The service refuses the select with code 200: the pending select is
        // retired through the T7-refused path (code carried), then T12 + handoff.
        let select = session.client_mut().transport().request_of("selectTrack");
        session.client_mut().transport().queue(
            select,
            "selectTrack",
            r#"{"error":{"errorCode":200,"errorText":"Audio Codec Not Supported"},"mediaId":"m1"}"#,
        );
        let effects = tick(&mut session, 101);
        assert!(session.pending_select.is_none(), "the refused select was retired, not left pending");
        assert_eq!(session.selected_audio(), None);
        assert!(
            effects.iter().any(|e| matches!(e, UriEffect::HandedOff { reason, .. } if *reason == "service-error")),
            "{effects:?}"
        );
    }

    #[test]
    fn audio_mismatch_when_sourceinfo_disagrees() {
        let _serial = nj_base::testlock::serial();
        reset_quarantine_for_test();
        let mut session = begun(Some(2), None);
        loaded_session(&mut session, 10);
        let sub = session.client_mut().transport().request_of("subscribe");
        // sourceInfo says index 2 is AC3; audioInfo (the want side) says DTS.
        session.client_mut().transport().queue(
            sub,
            "subscribe",
            r#"{"sourceInfo":{"audioTrackInfo":[{"index":2,"codec":"AC3","channels":6,"pid":300}]},"mediaId":"m1"}"#,
        );
        tick(&mut session, 100);
        session.client_mut().transport().queue(
            sub,
            "subscribe",
            r#"{"audioInfo":{"track":0,"tracks":[{"index":0,"codec":"AAC","channels":6},{"index":2,"codec":"DTS","channels":6}],"mediaId":"m1"}}"#,
        );
        tick(&mut session, 101);
        let select = session.client_mut().transport().request_of("selectTrack");
        session
            .client_mut()
            .transport()
            .queue(select, "selectTrack", r#"{"returnValue":true,"mediaId":"m1"}"#);
        tick(&mut session, 102);
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"trackSelected":{"type":"audio","index":2},"mediaId":"m1"}"#);
        let effects = tick(&mut session, 103);
        assert!(
            effects.iter().any(|e| matches!(e, UriEffect::HandedOff { reason, .. } if *reason == "track-select-mismatch")),
            "index agreement with a lying descriptor is a mismatch: {effects:?}"
        );
    }

    #[test]
    fn destroy_without_create() {
        let _serial = nj_base::testlock::serial();
        reset_quarantine_for_test();
        let mut session = UriSession::new(
            Fake::default(),
            FakeWindow {
                create_fails: true,
                ..FakeWindow::new()
            },
        );
        session.begin(
            "http://h/v.mkv".into(),
            "app",
            None,
            None,
            0,
            "mkv",
            "hevc",
            1,
            0,
            None,
            0,
        );
        tick(&mut session, 10);
        assert!(!session.window.released, "destroy is never called for a window never created");
        assert_eq!(session.window.creates, 1);
    }

    #[test]
    fn second_load_is_never_sent_after_loaded() {
        let _serial = nj_base::testlock::serial();
        reset_quarantine_for_test();
        let mut session = playing_session();
        session.seek(60_000, 100).unwrap();
        let sub = session.client_mut().transport().request_of("subscribe");
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"seekDone":{"mediaId":"m1"},"currentTime":59900}"#);
        tick(&mut session, 110);
        session.pause(200).unwrap();
        session.resume(300).unwrap();
        let loads = session
            .client_mut()
            .transport()
            .methods()
            .iter()
            .filter(|m| **m == "load")
            .count();
        assert_eq!(loads, 1, "seeks and resumes never reload the URI");
    }

    #[test]
    fn first_current_time_updates_play_pos() {
        let _serial = nj_base::testlock::serial();
        let mut session = begun(None, None);
        loaded_session(&mut session, 10);
        audio_info_then_play(&mut session, 12);
        let play = session.client_mut().transport().request_of("play");
        let sub = session.client_mut().transport().request_of("subscribe");
        session
            .client_mut()
            .transport()
            .queue(play, "play", r#"{"returnValue":true,"mediaId":"m1"}"#);
        tick(&mut session, 20);
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"playing":true,"mediaId":"m1"}"#);
        tick(&mut session, 21);
        assert_eq!(session.state(), SessionState::Playing);
        assert!(session.play_ok_pending.is_some(), "T10 waits for its pos sample");
        session
            .client_mut()
            .transport()
            .queue(sub, "subscribe", r#"{"currentTime":1234,"mediaId":"m1"}"#);
        tick(&mut session, 22);
        assert!(session.play_ok_pending.is_none(), "the first sample carried the T10 pos");
    }

    #[test]
    fn native_text_select_and_enable_send_the_device_payloads() {
        let _serial = nj_base::testlock::serial();
        reset_quarantine_for_test();
        let mut session = playing_session();
        // The payloads measured on the LG G5: select the Italian text track,
        // then enable the pipeline's own subtitle rendering.
        session.select_native_text(2, 100).unwrap();
        let sent = session.client_mut().transport().sent.last().unwrap().clone();
        assert_eq!(sent.1, "selectTrack");
        assert!(sent.2.contains(r#""type":"text""#), "{}", sent.2);
        assert!(sent.2.contains(r#""index":2"#), "{}", sent.2);
        session.set_subtitle_enable(true, 101).unwrap();
        let sent = session.client_mut().transport().sent.last().unwrap().clone();
        assert_eq!(sent.1, "setSubtitleEnable");
        assert!(sent.2.contains(r#""enable":true"#), "{}", sent.2);
        session.set_subtitle_enable(false, 102).unwrap();
        let sent = session.client_mut().transport().sent.last().unwrap().clone();
        assert!(sent.2.contains(r#""enable":false"#), "{}", sent.2);
        // A negative index is refused before anything is sent (the T7
        // grammar admits only non-negative indices).
        let before = session.client_mut().transport().sent.len();
        assert!(session.select_native_text(-1, 103).is_err());
        assert_eq!(session.client_mut().transport().sent.len(), before);
    }

    #[test]
    fn text_tracks_are_exposed_once_source_info_lands() {
        let _serial = nj_base::testlock::serial();
        reset_quarantine_for_test();
        let mut session = playing_session();
        assert!(!session.source_info_seen());
        assert_eq!(session.native_text_track_count(), 0);
        let sub = session.client_mut().transport().request_of("subscribe");
        session.client_mut().transport().queue(
            sub,
            "subscribe",
            r#"{"sourceInfo":{"programInfo":[{"numSubtitleTracks":4,"subtitleTrackInfo":[{"trackNum":0,"language":"en","type":"text","languageName":"English"},{"trackNum":2,"language":"it","type":"text","languageName":"Italian"}]}]},"mediaId":"m1"}"#,
        );
        tick(&mut session, 100);
        assert!(session.source_info_seen());
        assert_eq!(session.native_text_track_count(), 2);
        assert_eq!(session.text_tracks()[1].track_num, 2);
        assert_eq!(session.text_tracks()[1].language, "it");
        assert_eq!(session.text_tracks()[1].language_name, "Italian");
    }

    #[test]
    fn refused_text_reply_latches_without_failing_the_play() {
        let _serial = nj_base::testlock::serial();
        reset_quarantine_for_test();
        let mut session = playing_session();
        session.select_native_text(2, 100).unwrap();
        let select = session.client_mut().transport().request_of("selectTrack");
        session.client_mut().transport().queue(
            select,
            "selectTrack",
            r#"{"returnValue":false,"mediaId":"m1","error":{"errorCode":200,"errorText":"refused"}}"#,
        );
        let effects = tick(&mut session, 101);
        assert_eq!(session.state(), SessionState::Playing, "a text refusal never hands off");
        assert!(
            effects.iter().all(|e| !matches!(e, UriEffect::HandedOff { .. })),
            "{effects:?}"
        );
        assert_eq!(session.take_native_text_refusal(), Some((Some(2), 200, true)));
        assert_eq!(session.take_native_text_refusal(), None, "taken once");
        // A normal ack afterwards is not an error either (measured device shape).
        session.set_subtitle_enable(true, 102).unwrap();
        let enable = session.client_mut().transport().request_of("setSubtitleEnable");
        session.client_mut().transport().queue(
            enable,
            "setSubtitleEnable",
            r#"{"errorCode":0,"returnValue":true,"mediaId":"m1"}"#,
        );
        tick(&mut session, 103);
        assert_eq!(session.state(), SessionState::Playing);
        assert_eq!(session.take_native_text_refusal(), None);
    }

    #[test]
    fn native_text_commands_refuse_before_loaded_and_when_closing() {
        let _serial = nj_base::testlock::serial();
        reset_quarantine_for_test();
        // Registering/window phase: no mediaId exists to name yet.
        let mut session = begun(None, None);
        assert!(matches!(
            session.select_native_text(0, 10),
            Err(ClientError::Busy)
        ));
        assert!(matches!(
            session.set_subtitle_enable(true, 10),
            Err(ClientError::Busy)
        ));
        // Loaded but not yet Playing: activation (select / enable true) is
        // Busy — only the device-measured Playing shape may send — while a
        // disable is already allowed.
        loaded_session(&mut session, 20);
        assert_eq!(session.state(), SessionState::Loaded, "premise: loaded, not playing");
        assert!(matches!(
            session.select_native_text(0, 25),
            Err(ClientError::Busy)
        ));
        assert!(matches!(
            session.set_subtitle_enable(true, 25),
            Err(ClientError::Busy)
        ));
        session.set_subtitle_enable(false, 26).unwrap();
        // Closing (a stop is pending): nothing more may be sent.
        session.stop(30);
        assert!(session.is_closing());
        assert!(session.select_native_text(0, 31).is_err());
        assert!(session.set_subtitle_enable(false, 31).is_err());
    }
}
