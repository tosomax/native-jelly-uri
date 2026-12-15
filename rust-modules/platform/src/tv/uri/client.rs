//! The poll-driven LS2 facade over `com.webos.media`: registration ladder, `load` /
//! `subscribe` / `unload`, reply correlation and event attribution. Synchronous seam
//! (plan v2 §9): there is no executor in the player — the pump calls `poll` and the
//! verbs are plain calls on the transport's worker.
//!
//! Behaviour derives from observations of the LG player's media service on real sets:
//! the named-then-anonymous registration ladder and its two refusal points, the
//! subscribe-on-the-accepted-`load`-reply sequencing (`loadCompleted` itself arrives
//! on that subscription), the uniquely-attributable `seekDone` /
//! `trackSelected` confirmations, and the close order (Luna `unload` before unregister,
//! with a ~300 ms linger so the unload flushes) are all the reference implementation's
//! measured sequences (Plyn's `play-uri` + LS2 worker, GPL-3.0-or-later), adapted to this
//! repository's transport shape: an injected [`UriMedia`] trait, a poll that takes an
//! injected monotonic clock, and decoded [`UriEvent`]s out — no worker threads are visible
//! above this module.
//!
//! PLAN-DEVIATION: the plan says this module owns the LS2 transport and the task forbids
//! new `unsafe` FFI outside the existing SDL binding. This repository's one LS2 client
//! (`webos::ls2`) is a one-reply blocking call and cannot carry a subscription. The worker
//! transport below therefore declares the same LS2/GLib symbols the existing `webos::ls2`
//! already declares (same signatures, same shapes), gated to exactly the configurations
//! `webos::ls2` is — never in host tests, where an injected fake stands in. The deviation
//! is confined to this file's worker; everything above the trait is safe, pure logic.

use super::diag::{RefusalCode, UriDiag};
use super::protocol::{
    build_load, decode, media_payload, scrub_text, seek_payload, select_track_payload,
    set_subtitle_enable_payload, subscribe_payload, MediaId, SubtitleTrackInfo, TrackKind,
    UriEvent,
};

/// A transport-assigned bus session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionId(pub u64);

/// A client-assigned call identity, echoed back on every message of that call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RequestId(pub u64);

/// One message from the bus: the reply to `request`, or a subscription event delivered on
/// that call. `bus_ok` is the transport's verdict (the call was sent and answered);
/// `payload` is the service's JSON, decoded by the client.
#[derive(Clone, Debug)]
pub struct Inbound {
    pub request: RequestId,
    pub method: String,
    pub payload: String,
    pub bus_ok: bool,
}

/// Why a transport operation could not be carried out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransportError {
    /// The hub/service refused it; the text is scrubbed before logging.
    Refused(String),
    /// The worker is gone; nothing was sent.
    Gone,
}

impl TransportError {
    pub fn reason(&self) -> &'static str {
        match self {
            TransportError::Refused(_) => "refused",
            TransportError::Gone => "gone",
        }
    }
}

/// The LS2 door, injected so the client above it is testable with no bus at all. One
/// thread owns a session at a time (the client calls every method), and the worker owns
/// the handle on its own thread.
pub trait UriMedia {
    /// Register as `shape`. The outcome may arrive later as an `Inbound` on request 0
    /// (method `"register"`); a synchronous `Err` is a refusal on the spot.
    fn register(&mut self, shape: Shape) -> Result<SessionId, TransportError>;
    /// Send one call; its replies and subscription events arrive through [`poll`].
    fn call(
        &mut self,
        session: SessionId,
        request: RequestId,
        method: &str,
        payload: &str,
    ) -> Result<(), TransportError>;
    /// Drain every inbound message waiting for `session`.
    fn poll(&mut self, session: SessionId) -> Vec<Inbound>;
    /// Close after the caller's last call (`unload`) has been sent: the worker lingers,
    /// then unregisters. Idempotent.
    fn close(&mut self, session: SessionId);
    /// True once the worker proved the unregister ("a deadline is not a release").
    fn released(&self, session: SessionId) -> bool;
}

/// Which bus identity a rung speaks as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape {
    /// The named media client the Developer Mode role file grants the media service:
    /// `protocol::NAMED_CLIENT_NAME`, inside the granted `com.webos.media.client.*`
    /// family — never the app id, which sits outside that family.
    Named,
    /// The plain anonymous client the rest of this app's LS2 uses.
    Anon,
}

impl Shape {
    pub fn label(self) -> &'static str {
        match self {
            Shape::Named => "named",
            Shape::Anon => "anon",
        }
    }
}

/// The identities, in the order they are tried. There is never a third.
pub const RUNGS: [Shape; 2] = [Shape::Named, Shape::Anon];

/// How one rung came out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Granted,
    Refused,
}

/// What the ladder does next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LadderStep {
    Register(Shape),
    Settled(Shape),
    Failed,
}

/// The rung after `tried` (one [`Outcome`] per rung, in [`RUNGS`] order). A rung is
/// granted only when its first call — the `load` — was accepted, so a registration the
/// hub took but whose `load` it denied ("Denied method call") still counts refused.
pub fn ladder_decide(tried: &[Outcome]) -> LadderStep {
    for (rung, outcome) in RUNGS.iter().zip(tried) {
        if *outcome == Outcome::Granted {
            return LadderStep::Settled(*rung);
        }
    }
    match RUNGS.get(tried.len()) {
        Some(rung) => LadderStep::Register(*rung),
        None => LadderStep::Failed,
    }
}

/// Why a client command could not be sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClientError {
    NotReady,
    Busy,
    Refused(String),
}

impl ClientError {
    pub fn reason(&self) -> &'static str {
        match self {
            ClientError::NotReady => "not-ready",
            ClientError::Busy => "busy",
            ClientError::Refused(_) => "refused",
        }
    }
}

/// Where the client is in its own (transport-level) life. The player's session keeps the
/// richer playback machine; these phases are what its timeouts key on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClientPhase {
    Idle,
    Registering,
    Registered,
    Loading,
    Loaded,
    Closing,
    Released,
    Failed,
}

struct PendingSeek {
    request: RequestId,
    acked: bool,
}

struct PendingTrack {
    request: RequestId,
    kind: TrackKind,
    index: i64,
    acked: bool,
    /// The confirming event arrived before this request's own acknowledgement; it is
    /// emitted when the ack lands, never sooner.
    early: bool,
}

/// A refused native-text command (a `selectTrack type=text`, or a
/// `setSubtitleEnable`), attributed by request id. `select` distinguishes
/// the two (only a select refusal later speaks a T7). `index` is the text
/// track the command belonged to: for a select, the track it named; for an
/// enable toggle, the most recent text select's track (captured when the
/// toggle was sent, so a late enable/disable refusal is attributed to the
/// pick that sent it and cannot contaminate a newer one). Kept as a latch
/// the session takes on its next poll, instead of the fatal
/// `UriEvent::Error` every other refusal becomes: a refused text command
/// costs the overlay fallback, never the play.
struct NativeTextRefusal {
    index: Option<i64>,
    code: i64,
    select: bool,
}

/// One in-flight `setSubtitleEnable`, with the text track it belonged to at
/// send time (see [`NativeTextRefusal`]).
struct PendingSubtitleEnable {
    request: RequestId,
    index: Option<i64>,
}

/// The facade the player session drives: `begin_register` → (window) → `send_load` →
/// `poll` for events → `play`/`pause`/`seek`/`select_track` → `stop`.
pub struct UriClient<T: UriMedia> {
    transport: T,
    phase: ClientPhase,
    phase_since_ms: u64,
    session: Option<SessionId>,
    shape: Option<Shape>,
    tried: Vec<Outcome>,
    url: Option<String>,
    app_id: String,
    window_id: Option<String>,
    media_id: Option<MediaId>,
    next_request: u64,
    load_request: Option<RequestId>,
    play_request: Option<RequestId>,
    pause_request: Option<RequestId>,
    subscribed: bool,
    pending_seek: Option<PendingSeek>,
    pending_tracks: Vec<PendingTrack>,
    pending_subtitle_enable: Vec<PendingSubtitleEnable>,
    native_text_refusal: Option<NativeTextRefusal>,
    /// The track of the most recent text `selectTrack` sent this play: what
    /// a following `setSubtitleEnable` belongs to (see
    /// [`PendingSubtitleEnable`]).
    last_text_track_index: Option<i64>,
    last_audio: Vec<super::protocol::ServiceTrack>,
    last_source_tracks: Vec<super::protocol::ServiceTrack>,
    last_source_subtitles: Vec<SubtitleTrackInfo>,
    source_info_seen: bool,
    attempt: u64,
    /// The position-sample epoch: incremented when a seek is sent and when its
    /// attributed `seekDone` lands, so every `CurrentTime` event carries the epoch
    /// it was received in (the session publishes with the event's epoch, never
    /// its own current one — that is what makes stale rejection real).
    epoch: u64,
    /// A `pause` was sent and not yet resumed: the next `play` send turns the
    /// epoch (mirrored by the session clock at the same send).
    paused_pending: bool,
    /// A rung closed for a ladder climb whose unregister is not yet proven:
    /// the next rung's `register` waits for [`UriMedia::released`] instead of
    /// being refused "busy" by the still-lingering worker (and consumed).
    pending_release: Option<SessionId>,
    queued_error: Option<UriEvent>,
}

impl<T: UriMedia> UriClient<T> {
    pub fn new(transport: T) -> Self {
        Self {
            transport,
            phase: ClientPhase::Idle,
            phase_since_ms: 0,
            session: None,
            shape: None,
            tried: Vec::new(),
            url: None,
            app_id: String::new(),
            window_id: None,
            media_id: None,
            next_request: 0,
            load_request: None,
            play_request: None,
            pause_request: None,
            subscribed: false,
            pending_seek: None,
            pending_tracks: Vec::new(),
            pending_subtitle_enable: Vec::new(),
            native_text_refusal: None,
            last_text_track_index: None,
            last_audio: Vec::new(),
            last_source_tracks: Vec::new(),
            last_source_subtitles: Vec::new(),
            source_info_seen: false,
            attempt: 0,
            epoch: 0,
            paused_pending: false,
            pending_release: None,
            queued_error: None,
        }
    }

    pub fn transport(&mut self) -> &mut T {
        &mut self.transport
    }

    pub fn phase(&self) -> ClientPhase {
        self.phase
    }

    /// When the current phase began, on the caller's monotonic clock (the `poll` /
    /// command `now_ms` values). The session's registration and load deadlines key on it.
    pub fn phase_since_ms(&self) -> u64 {
        self.phase_since_ms
    }

    pub fn shape(&self) -> Option<Shape> {
        self.shape
    }

    pub fn media_id(&self) -> Option<&MediaId> {
        self.media_id.as_ref()
    }

    pub fn last_audio_info(&self) -> &[super::protocol::ServiceTrack] {
        &self.last_audio
    }

    /// The latest `sourceInfo.audioTrackInfo` list (PID identity included), for the
    /// track-mapping lane. Empty until the service sends one.
    pub fn last_source_info_tracks(&self) -> &[super::protocol::ServiceTrack] {
        &self.last_source_tracks
    }

    /// The latest `sourceInfo.subtitleTrackInfo` list: the text tracks the TV
    /// pipeline itself can draw natively. Empty until the service sends a
    /// non-empty one (an empty stated list never clears a fuller earlier one).
    pub fn last_source_info_subtitles(&self) -> &[SubtitleTrackInfo] {
        &self.last_source_subtitles
    }

    /// A `sourceInfo` object has arrived at least once this play — however
    /// empty its lists (the stated-empty `subtitleTrackInfo:""` counts): the
    /// pump's cue that the subtitle list has answered and it may decide
    /// native-vs-fetch.
    pub fn source_info_seen(&self) -> bool {
        self.source_info_seen
    }

    /// Take the latched native-text refusal, if one landed since the last
    /// poll: `(track index the command belonged to, service code, was a
    /// selectTrack)`.
    pub fn take_native_text_refusal(&mut self) -> Option<(Option<i64>, i64, bool)> {
        self.native_text_refusal
            .take()
            .map(|refusal| (refusal.index, refusal.code, refusal.select))
    }

    fn set_phase(&mut self, phase: ClientPhase, now_ms: u64) {
        if self.phase != phase {
            self.phase = phase;
            self.phase_since_ms = now_ms;
        }
    }

    fn alloc(&mut self) -> RequestId {
        self.next_request = self.next_request.checked_add(1).expect("uri request ids exhausted");
        RequestId(self.next_request)
    }

    /// Start the ladder: register the first rung. `url` is the Jellyfin direct-play URL;
    /// it is held only until a `load` is accepted, then dropped.
    pub fn begin_register(
        &mut self,
        url: String,
        app_id: String,
        attempt: u64,
        now_ms: u64,
    ) {
        self.attempt = attempt;
        self.tried.clear();
        self.session = None;
        self.shape = None;
        self.media_id = None;
        self.window_id = None;
        self.load_request = None;
        self.play_request = None;
        self.pause_request = None;
        self.subscribed = false;
        self.pending_seek = None;
        self.pending_tracks.clear();
        self.pending_subtitle_enable.clear();
        self.native_text_refusal = None;
        self.last_text_track_index = None;
        self.last_audio.clear();
        self.last_source_tracks.clear();
        self.last_source_subtitles.clear();
        self.source_info_seen = false;
        self.epoch = 0;
        self.paused_pending = false;
        self.pending_release = None;
        self.queued_error = None;
        self.url = Some(url);
        self.app_id = app_id;
        self.set_phase(ClientPhase::Registering, now_ms);
        self.register_next(now_ms);
    }

    /// Register the shape the ladder now names. A synchronous refusal is one refused
    /// rung on the spot; the ladder walks at most twice.
    fn register_next(&mut self, now_ms: u64) {
        loop {
            match ladder_decide(&self.tried) {
                LadderStep::Register(shape) => match self.transport.register(shape) {
                    Ok(session) => {
                        self.session = Some(session);
                        self.shape = Some(shape);
                        self.set_phase(ClientPhase::Registering, now_ms);
                        return;
                    }
                    Err(err) => {
                        UriDiag::Register {
                            attempt: self.attempt,
                            ok: false,
                            rung: shape.label(),
                            code: Some(refusal_code_of(&err)),
                        }
                        .emit();
                        self.tried.push(Outcome::Refused);
                    }
                },
                LadderStep::Settled(shape) => {
                    self.shape = Some(shape);
                    return;
                }
                LadderStep::Failed => {
                    self.fail(Outcome::Refused, now_ms);
                    return;
                }
            }
        }
    }

    fn fail(&mut self, _outcome: Outcome, now_ms: u64) {
        self.pending_release = None;
        if let Some(session) = self.session.take() {
            self.transport.close(session);
        }
        self.queued_error = Some(UriEvent::Error {
            code: -1027,
            text: "registration refused".into(),
        });
        self.set_phase(ClientPhase::Failed, now_ms);
    }

    /// The current rung's `load` was refused: close it silently (no failure reaches the
    /// player), climb once, or fail. The URL is still held, so the next rung re-loads.
    ///
    /// The close is not a release: the real worker lingers (~300 ms) flushing
    /// the unload before it unregisters, and a `register` in that window is
    /// refused "busy". Registering the next rung now would consume it on that
    /// refusal — certain failure on the real transport, invisible to a fake
    /// that releases at once. So the climb waits for the proven release
    /// ([`climb_after_release`](Self::climb_after_release), driven by `poll`);
    /// the rung is not tried until then.
    fn load_refused(&mut self, now_ms: u64) {
        if let Some(session) = self.session.take() {
            self.transport.close(session);
            self.pending_release = Some(session);
        }
        self.tried.push(Outcome::Refused);
        match ladder_decide(&self.tried) {
            LadderStep::Register(_) => {
                self.set_phase(ClientPhase::Registering, now_ms);
                if self.pending_release.is_some() {
                    self.climb_after_release(now_ms);
                } else {
                    self.register_next(now_ms);
                }
            }
            _ => self.fail(Outcome::Refused, now_ms),
        }
    }

    /// Register the ladder's next rung iff the closed rung's release is proven.
    /// Called from [`load_refused`](Self::load_refused) and from every `poll`
    /// while a climb is pending; a release that never proves leaves the client
    /// in `Registering` for the session's registration deadline, never busy.
    fn climb_after_release(&mut self, now_ms: u64) {
        let Some(closed) = self.pending_release else {
            return;
        };
        if !self.transport.released(closed) {
            return;
        }
        self.pending_release = None;
        self.register_next(now_ms);
    }

    /// Send the `load` — the only call that carries `windowId`, in `option`.
    pub fn send_load(&mut self, window_id: Option<String>, now_ms: u64) -> Result<RequestId, ClientError> {
        if self.phase != ClientPhase::Registered {
            return Err(ClientError::NotReady);
        }
        let Some(session) = self.session else {
            return Err(ClientError::NotReady);
        };
        let Some(url) = self.url.clone() else {
            return Err(ClientError::NotReady);
        };
        self.window_id = window_id.clone();
        let request = self.alloc();
        let payload = build_load(&url, &self.app_id, window_id.as_deref());
        self.load_request = Some(request);
        self.set_phase(ClientPhase::Loading, now_ms);
        match self.transport.call(session, request, "load", &payload) {
            Ok(()) => Ok(request),
            Err(err) => {
                self.load_request = None;
                self.load_refused(now_ms);
                Err(ClientError::Refused(err.reason().into()))
            }
        }
    }

    fn call_media(
        &mut self,
        method: &'static str,
        payload: String,
        now_ms: u64,
    ) -> Result<RequestId, ClientError> {
        let _ = now_ms;
        if self.phase != ClientPhase::Loaded {
            return Err(ClientError::NotReady);
        }
        let (Some(session), Some(_media)) = (self.session, self.media_id.as_ref()) else {
            return Err(ClientError::NotReady);
        };
        let request = self.alloc();
        self.transport
            .call(session, request, method, &payload)
            .map_err(|err| ClientError::Refused(err.reason().into()))?;
        Ok(request)
    }

    fn media_payload_now(&self) -> Result<String, ClientError> {
        self.media_id
            .as_ref()
            .map(media_payload)
            .ok_or(ClientError::NotReady)
    }

    /// `play {mediaId}`. The reply is only an ack; the `playing` event confirms.
    pub fn play(&mut self, now_ms: u64) -> Result<RequestId, ClientError> {
        let payload = self.media_payload_now()?;
        let request = self.call_media("play", payload, now_ms)?;
        if self.paused_pending {
            // Play-after-pause send boundary (numeric design epoch rule).
            self.epoch = self.epoch.saturating_add(1);
            self.paused_pending = false;
        }
        self.play_request = Some(request);
        Ok(request)
    }

    /// `pause {mediaId}`. The service sends no `currentTime` while paused.
    pub fn pause(&mut self, now_ms: u64) -> Result<RequestId, ClientError> {
        let payload = self.media_payload_now()?;
        let request = self.call_media("pause", payload, now_ms)?;
        self.paused_pending = true;
        self.pause_request = Some(request);
        Ok(request)
    }

    /// `seek {mediaId, position}`. One seek at a time: with two pending, a subscription
    /// `seekDone` could not be attributed to either, so a second is `Busy`.
    pub fn seek(&mut self, position_ms: u64, now_ms: u64) -> Result<RequestId, ClientError> {
        if self.pending_seek.is_some() {
            return Err(ClientError::Busy);
        }
        let Some(media) = self.media_id.clone() else {
            return Err(ClientError::NotReady);
        };
        let request = self.call_media("seek", seek_payload(&media, position_ms), now_ms)?;
        self.epoch = self.epoch.saturating_add(1); // seek-send boundary
        self.pending_seek = Some(PendingSeek {
            request,
            acked: false,
        });
        Ok(request)
    }

    /// `selectTrack {mediaId, type, index}`. For audio, confirmation is the
    /// attributed `trackSelected` / `audioInfo`, never this call's reply. For
    /// text there is no required confirmation (the TV may never send a
    /// `trackSelected` for it — measured on webOS 25): the pending entry is
    /// retired by the reply's ack instead, so it can neither accumulate nor
    /// wedge the audio attribution, and a reply that refuses it latches a
    /// native-text refusal (see [`take_native_text_refusal`]) rather than the
    /// fatal error an audio refusal becomes.
    pub fn select_track(
        &mut self,
        kind: TrackKind,
        index: i64,
        now_ms: u64,
    ) -> Result<RequestId, ClientError> {
        let Some(media) = self.media_id.clone() else {
            return Err(ClientError::NotReady);
        };
        let request = self.call_media("selectTrack", select_track_payload(&media, kind, index), now_ms)?;
        if kind == TrackKind::Text {
            self.last_text_track_index = Some(index);
        }
        self.pending_tracks.push(PendingTrack {
            request,
            kind,
            index,
            acked: false,
            early: false,
        });
        Ok(request)
    }

    /// `setSubtitleEnable {mediaId, enable}`: show (or hide) the text track a
    /// `selectTrack type=text` named, drawn by the TV pipeline itself. Like a
    /// text select, a refusal latches a native-text refusal instead of the
    /// fatal error; there is no confirming event to wait for.
    pub fn set_subtitle_enable(
        &mut self,
        enable: bool,
        now_ms: u64,
    ) -> Result<RequestId, ClientError> {
        let Some(media) = self.media_id.clone() else {
            return Err(ClientError::NotReady);
        };
        let request = self.call_media(
            "setSubtitleEnable",
            set_subtitle_enable_payload(&media, enable),
            now_ms,
        )?;
        self.pending_subtitle_enable.push(PendingSubtitleEnable {
            request,
            index: self.last_text_track_index,
        });
        Ok(request)
    }

    /// Close: Luna `unload` first (the worker lingers ~300 ms flushing it), then the
    /// transport close. The window release waits for [`released`](Self::released).
    pub fn stop(&mut self, now_ms: u64) {
        if self.phase == ClientPhase::Idle || self.phase == ClientPhase::Released {
            return;
        }
        self.set_phase(ClientPhase::Closing, now_ms);
        self.pending_release = None;
        if let (Some(session), Some(media)) = (self.session, self.media_id.clone()) {
            let request = self.alloc();
            let _ = self.transport.call(session, request, "unload", &media_payload(&media));
        }
        if let Some(session) = self.session {
            self.transport.close(session);
        }
        self.update_released(now_ms);
    }

    /// True once the transport proved the unregister. Polls the phase forward.
    pub fn released(&mut self, now_ms: u64) -> bool {
        self.update_released(now_ms);
        self.phase == ClientPhase::Released
    }

    fn update_released(&mut self, now_ms: u64) {
        if self.phase != ClientPhase::Closing {
            return;
        }
        let done = match self.session {
            Some(session) => self.transport.released(session),
            None => true,
        };
        if done {
            self.set_phase(ClientPhase::Released, now_ms);
        }
    }

    /// Send the subscription once, as soon as the accepted `load` reply carries a
    /// `mediaId` — in `Loading`, before `loadCompleted` — or, if `loadCompleted` rode
    /// along in that same reply, from the `LoadCompleted` handling below. The
    /// subscription is what delivers `loadCompleted` and the playback events, so
    /// waiting for `loadCompleted` first would deadlock until the load timeout; the
    /// phase stays `Loading` until `loadCompleted` arrives. Idempotent via
    /// `subscribed`: whichever call site sends first, the other is a no-op.
    ///
    /// A synchronous transport refusal (worker gone, session closed) never marks
    /// `subscribed` and is never swallowed: it queues the same `UriEvent::Error`
    /// the async `refused()` branch emits, drained at the next `poll`. This is a
    /// single attempt — only the load-reply / `LoadCompleted` triggers above call
    /// this, and neither repeats on an empty poll, so a failed send cannot spin;
    /// the session fails on the queued error instead of waiting out the timeout.
    fn maybe_subscribe(&mut self, now_ms: u64) {
        if self.subscribed || !matches!(self.phase, ClientPhase::Loading | ClientPhase::Loaded) {
            return;
        }
        let (Some(session), Some(media)) = (self.session, self.media_id.clone()) else {
            return;
        };
        let request = self.alloc();
        let sent = self
            .transport
            .call(session, request, "subscribe", &subscribe_payload(&media));
        match sent {
            Ok(()) => {
                self.subscribed = true;
            }
            Err(err) => {
                self.queued_error = Some(UriEvent::Error {
                    code: -1,
                    text: err.reason().into(),
                });
            }
        }
        let _ = now_ms;
    }

    /// Drain the bus and fold every message into events: ladder steps, `mediaId`
    /// capture, subscribe sequencing and confirmation attribution all happen here.
    /// Unattributed `seekDone` / `trackSelected` events are dropped, never emitted.
    pub fn poll(&mut self, now_ms: u64) -> Vec<UriEvent> {
        let mut out: Vec<UriEvent> = Vec::new();
        if let Some(err) = self.queued_error.take() {
            out.push(err);
        }
        self.update_released(now_ms);
        if self.phase == ClientPhase::Registering && self.pending_release.is_some() {
            self.climb_after_release(now_ms);
        }
        let Some(session) = self.session else {
            return out;
        };
        let inbound = self.transport.poll(session);
        for message in inbound {
            if self.session != Some(session) {
                // A ladder climb replaced the session mid-drain; the rest of this batch
                // belongs to a rung that no longer exists.
                break;
            }
            self.on_inbound(message, now_ms, &mut out);
        }
        self.update_released(now_ms);
        out
    }

    fn on_inbound(&mut self, message: Inbound, now_ms: u64, out: &mut Vec<UriEvent>) {
        let method = message.method.as_str();
        if message.request == RequestId(0) && method == "register" {
            if self.phase != ClientPhase::Registering {
                return;
            }
            if message.bus_ok {
                UriDiag::Register {
                    attempt: self.attempt,
                    ok: true,
                    rung: self.shape.map_or("anon", Shape::label),
                    code: None,
                }
                .emit();
                self.set_phase(ClientPhase::Registered, now_ms);
            } else {
                UriDiag::Register {
                    attempt: self.attempt,
                    ok: false,
                    rung: self.shape.map_or("anon", Shape::label),
                    code: Some(refusal_code_of_text(&message.payload)),
                }
                .emit();
                self.tried.push(Outcome::Refused);
                // The failed worker already released its slot; drop the dead session.
                self.session = None;
                match ladder_decide(&self.tried) {
                    LadderStep::Register(_) => self.register_next(now_ms),
                    _ => self.fail(Outcome::Refused, now_ms),
                }
            }
            return;
        }
        if !message.bus_ok {
            // The call never reached the service, or the worker could not send it.
            if Some(message.request) == self.load_request && self.phase == ClientPhase::Loading {
                self.load_request = None;
                UriDiag::Load {
                    attempt: self.attempt,
                    ok: false,
                    ms: Some(now_ms.saturating_sub(self.phase_since_ms)),
                    code: Some(RefusalCode::Denied),
                }
                .emit();
                self.load_refused(now_ms);
            } else if self.pending_native_text(message.request).is_some() {
                // A native text command that never reached the service: the
                // same non-fatal latch as a service refusal (below).
                self.latch_native_text_refusal(message.request, -1);
            } else {
                out.push(UriEvent::Error {
                    code: -1,
                    text: scrub_text(&message.payload),
                });
                self.clear_pending_for(message.request);
            }
            return;
        }

        let decoded = decode(&message.payload);
        if decoded.identity_conflict {
            return;
        }
        if let (Some(known), Some(other)) = (&self.media_id, &decoded.media_id) {
            if known != other {
                return;
            }
        }
        if !decoded.source_tracks.is_empty() {
            self.last_source_tracks = decoded.source_tracks.clone();
        }
        if decoded.source_info_seen {
            self.source_info_seen = true;
        }
        if !decoded.source_subtitles.is_empty() {
            self.last_source_subtitles = decoded.source_subtitles.clone();
        }

        let is_load_reply = method == "load" && Some(message.request) == self.load_request;
        if is_load_reply {
            if decoded.refused() {
                self.load_request = None;
                UriDiag::Load {
                    attempt: self.attempt,
                    ok: false,
                    ms: Some(now_ms.saturating_sub(self.phase_since_ms)),
                    code: Some(match decoded.error_code {
                        Some(code) => RefusalCode::Code(code),
                        None => RefusalCode::Denied,
                    }),
                }
                .emit();
                self.load_refused(now_ms);
                return;
            }
            // The one place a mediaId may be taken from.
            if self.media_id.is_none() {
                self.media_id = decoded.media_id.clone();
            }
            self.url = None; // accepted: the URL copy is discarded
            self.load_request = None;
            self.tried.push(Outcome::Granted);
            // Subscribe now, on this reply's `mediaId`: `loadCompleted` and the
            // playback events arrive on the subscription, not on the `load` reply.
            // A no-op without a `mediaId`, and idempotent if `loadCompleted` rode
            // along in this reply (the `LoadCompleted` handling calls it again).
            self.maybe_subscribe(now_ms);
        }

        // Acknowledgements: a bus-ok reply with returnValue:true acks its own request.
        let acked = decoded.return_value == Some(true);
        if acked {
            if let Some(pending) = self
                .pending_tracks
                .iter_mut()
                .find(|p| p.request == message.request)
            {
                pending.acked = true;
            }
            if let Some(pending) = self
                .pending_seek
                .as_mut()
                .filter(|p| p.request == message.request)
            {
                pending.acked = true;
            }
            if Some(message.request) == self.play_request {
                self.play_request = None;
            }
            if Some(message.request) == self.pause_request {
                self.pause_request = None;
            }
            // An ack retires an enable pending only when the message carries
            // no error code: a contradictory `returnValue:true` +
            // `errorCode!=0` reply must still attribute through the events
            // loop below (its Error event latches instead of failing), so
            // the pending entry survives until then on that shape alone.
            if decoded.error_code.unwrap_or(0) == 0 {
                self.pending_subtitle_enable
                    .retain(|pending| pending.request != message.request);
            }
        }
        if decoded.refused() && !is_load_reply {
            if self.pending_native_text(message.request).is_some() {
                // A refused native text command is the overlay fallback's
                // cue, never a fatal service error: latch it for the session
                // and retire the pending entry (no event escapes).
                self.latch_native_text_refusal(
                    message.request,
                    decoded.error_code.unwrap_or(-1),
                );
                return;
            }
            out.push(UriEvent::Error {
                code: decoded.error_code.unwrap_or(-1),
                text: decoded.error_text.clone().unwrap_or_default(),
            });
            self.clear_pending_for(message.request);
            return;
        }

        let media_matches =
            decoded.media_id.is_some() && decoded.media_id == self.media_id;
        for event in decoded.events {
            match event {
                UriEvent::LoadCompleted => {
                    // Accepted only while a load of ours is in flight; a stale or
                    // foreign loadCompleted (e.g. from an old subscription) is
                    // dropped whole — it must never fabricate a Loaded state.
                    if self.phase == ClientPhase::Loading {
                        UriDiag::Load {
                            attempt: self.attempt,
                            ok: true,
                            ms: Some(now_ms.saturating_sub(self.phase_since_ms)),
                            code: None,
                        }
                        .emit();
                        self.set_phase(ClientPhase::Loaded, now_ms);
                        self.maybe_subscribe(now_ms);
                        out.push(UriEvent::LoadCompleted);
                    }
                }
                UriEvent::SeekDone { .. } => {
                    if self.attribute_seek(&message, media_matches) {
                        self.epoch = self.epoch.saturating_add(1); // seekDone boundary
                        out.push(event);
                    }
                }
                UriEvent::CurrentTime { ms, .. } => {
                    out.push(UriEvent::CurrentTime {
                        ms,
                        epoch: self.epoch,
                    });
                }
                UriEvent::TrackSelected { kind, index } => {
                    if let Some(done) = self.attribute_track(kind, index) {
                        out.push(done);
                    }
                }
                UriEvent::AudioInfo { tracks } => {
                    self.last_audio = tracks.clone();
                    out.push(UriEvent::AudioInfo { tracks });
                    if let Some(selected) = self
                        .last_audio
                        .iter()
                        .find(|t| t.selected)
                        .map(|t| t.index)
                    {
                        if let Some(done) = self.attribute_track(TrackKind::Audio, selected) {
                            out.push(done);
                        }
                    }
                }
                UriEvent::Error { .. } => {
                    if self.pending_native_text(message.request).is_some() {
                        let code = if let UriEvent::Error { code, .. } = &event {
                            *code
                        } else {
                            -1
                        };
                        self.latch_native_text_refusal(message.request, code);
                    } else {
                        self.clear_pending_for(message.request);
                        out.push(event);
                    }
                }
                other => out.push(other),
            }
        }

        // An acknowledgement that lands after its confirming event emits the confirmation
        // now (the event preceded the ack on the wire).
        if acked {
            let mut emit: Vec<UriEvent> = Vec::new();
            self.pending_tracks.retain(|p| {
                if p.request == message.request && p.early {
                    emit.push(UriEvent::TrackSelected {
                        kind: p.kind,
                        index: p.index,
                    });
                    false
                } else if p.request == message.request && p.kind == TrackKind::Text {
                    // A text select needs no confirmation (the TV may never
                    // send one): its ack alone retires it, so pending text
                    // entries never accumulate across switches. A
                    // `trackSelected` that arrives later attributes to
                    // nothing and is dropped, which is harmless — nothing
                    // downstream waits on it.
                    false
                } else {
                    true
                }
            });
            out.extend(emit);
        }
    }

    /// Whether `request` is a native-text command still in flight, as
    /// `(track it belonged to, was a selectTrack)`: for a text select the
    /// track it named, for a `setSubtitleEnable` the track captured at send
    /// time (see [`PendingSubtitleEnable`]). Attribution by request id, so
    /// an unrelated error the same frame cannot be mistaken for one, and a
    /// late refusal lands on the pick that sent it — never on a newer one.
    fn pending_native_text(&self, request: RequestId) -> Option<(Option<i64>, bool)> {
        if let Some(pending) = self
            .pending_tracks
            .iter()
            .find(|p| p.request == request && p.kind == TrackKind::Text)
        {
            return Some((Some(pending.index), true));
        }
        if let Some(pending) = self
            .pending_subtitle_enable
            .iter()
            .find(|p| p.request == request)
        {
            return Some((pending.index, false));
        }
        None
    }

    /// Latch the refusal of the native-text command `request` (attributed by
    /// [`pending_native_text`](Self::pending_native_text)) and retire every
    /// pending entry for it.
    fn latch_native_text_refusal(&mut self, request: RequestId, code: i64) {
        if let Some((index, select)) = self.pending_native_text(request) {
            self.native_text_refusal = Some(NativeTextRefusal {
                index,
                code,
                select,
            });
        }
        self.clear_pending_for(request);
    }

    fn clear_pending_for(&mut self, request: RequestId) {
        self.pending_tracks.retain(|p| p.request != request);
        self.pending_subtitle_enable
            .retain(|p| p.request != request);
        if self.pending_seek.as_ref().is_some_and(|p| p.request == request) {
            self.pending_seek = None;
        }
        if self.play_request == Some(request) {
            self.play_request = None;
        }
        if self.pause_request == Some(request) {
            self.pause_request = None;
        }
    }

    /// A `seekDone` counts only when uniquely attributable: the seek's own reply naming
    /// it, or a subscription event carrying the loaded media's id with exactly one seek
    /// pending. Returns true (and retires the seek) when attributed.
    fn attribute_seek(&mut self, message: &Inbound, media_matches: bool) -> bool {
        let Some(pending) = self.pending_seek.as_ref() else {
            return false;
        };
        let attributed = if message.method == "seek" && pending.request == message.request {
            true
        } else {
            media_matches
        };
        if attributed {
            self.pending_seek = None;
        }
        attributed
    }

    /// A typed track confirmation attributes only to the one pending request naming that
    /// (kind, index), and emits only once that request was acknowledged. Returns the
    /// event to emit, retiring the pending request.
    fn attribute_track(&mut self, kind: TrackKind, index: i64) -> Option<UriEvent> {
        let matches: Vec<usize> = self
            .pending_tracks
            .iter()
            .enumerate()
            .filter(|(_, p)| p.kind == kind && p.index == index)
            .map(|(i, _)| i)
            .collect();
        let [only] = matches.as_slice() else {
            return None;
        };
        let pending = &mut self.pending_tracks[*only];
        if pending.acked {
            let done = UriEvent::TrackSelected {
                kind: pending.kind,
                index: pending.index,
            };
            self.pending_tracks.remove(*only);
            Some(done)
        } else {
            pending.early = true;
            None
        }
    }
}

/// The closed code for a transport refusal: -1027 when the hub's words carry it
/// (the dev-mode role refusal), -1028 when they carry the name-in-use refusal,
/// else the `denied` marker. The hub text itself is never logged; only this
/// projection is.
fn refusal_code_of(err: &TransportError) -> RefusalCode {
    match err {
        TransportError::Refused(text) => refusal_code_of_text(text),
        TransportError::Gone => RefusalCode::Denied,
    }
}

fn refusal_code_of_text(text: &str) -> RefusalCode {
    if text.contains("-1027") {
        RefusalCode::Code(-1027)
    } else if text.contains("-1028") {
        RefusalCode::Code(-1028)
    } else {
        RefusalCode::Denied
    }
}

/// The host simulator's transport (v5 D4): there is no LS2 in the simulator, so every
/// register is refused and a URI play hands off to feed there — the honest outcome on
/// a machine with no television pipeline. The device worker is [`WorkerTransport`]
/// where it exists; tests inject their own fake against the same trait.
#[derive(Default)]
pub struct HostUriMedia;

impl UriMedia for HostUriMedia {
    fn register(&mut self, _shape: Shape) -> Result<SessionId, TransportError> {
        Err(TransportError::Refused("no LS2 bus in the host simulator".into()))
    }
    fn call(
        &mut self,
        _session: SessionId,
        _request: RequestId,
        _method: &str,
        _payload: &str,
    ) -> Result<(), TransportError> {
        Err(TransportError::Gone)
    }
    fn poll(&mut self, _session: SessionId) -> Vec<Inbound> {
        Vec::new()
    }
    fn close(&mut self, _session: SessionId) {}
    fn released(&self, _session: SessionId) -> bool {
        true
    }
}

/// A transport with no bus behind it: every register is refused. The host configurations
/// (hostsim, tests) use it, and a build produced anywhere the real worker cannot run
/// still types — it just hands every play off.
#[derive(Default)]
pub struct UnavailableTransport;

impl UriMedia for UnavailableTransport {
    fn register(&mut self, _shape: Shape) -> Result<SessionId, TransportError> {
        Err(TransportError::Refused("ls2 unavailable in this build".into()))
    }
    fn call(
        &mut self,
        _session: SessionId,
        _request: RequestId,
        _method: &str,
        _payload: &str,
    ) -> Result<(), TransportError> {
        Err(TransportError::Gone)
    }
    fn poll(&mut self, _session: SessionId) -> Vec<Inbound> {
        Vec::new()
    }
    fn close(&mut self, _session: SessionId) {}
    fn released(&self, _session: SessionId) -> bool {
        true
    }
}

/// The transport a production build wires in: the worker on a television, the
/// unavailable stub everywhere a host test binary runs.
// PLAN-DEVIATION: see the module doc — the worker exists only in the configurations
// `webos::ls2` exists in, because those are the only ones that link libluna-service2.
#[cfg(all(not(feature = "hostsim"), not(any(test, feature = "test-support"))))]
pub type DefaultTransport = worker::WorkerTransport;
#[cfg(not(all(
    not(feature = "hostsim"),
    not(any(test, feature = "test-support"))
)))]
pub type DefaultTransport = UnavailableTransport;

#[cfg(all(not(feature = "hostsim"), not(any(test, feature = "test-support"))))]
mod worker {
    //! The LS2 worker: one thread owns the bus handle, pumps its private glib context,
    //! and posts every reply/event onto a bounded queue the client drains. Adapted from
    //! the reference implementation's `ls2/uri` worker (Plyn, GPL-3.0-or-later) over the
    //! same symbol shapes this crate's `webos::ls2` already uses. The registration
    //! outlives the play: `unload` is flushed through a ~300 ms linger before unregister,
    //! because uMediaserver unloads a pipeline whose load client leaves the bus.
    use super::super::protocol::NAMED_CLIENT_NAME;
    use super::{Inbound, UriMedia, RequestId, SessionId, Shape, TransportError};
    use std::collections::VecDeque;
    use std::ffi::{CStr, CString};
    use std::os::raw::{c_char, c_int, c_ulong, c_void};
    use std::sync::{mpsc, Arc, Mutex};
    use std::time::{Duration, Instant};

    const REPLY_QUEUE: usize = 256;
    const PUMP_EVERY: Duration = Duration::from_millis(5);
    const CLOSE_LINGER: Duration = Duration::from_millis(300);
    const PUMP_ROUNDS: usize = 64;

    #[repr(C)]
    struct LSError {
        error_code: c_int,
        message: *mut c_char,
        file: *const c_char,
        line: c_int,
        func: *const c_char,
        padding: *mut c_void,
        magic: c_ulong,
    }

    struct LsError(LSError);

    impl LsError {
        fn new() -> Self {
            let mut error: LSError = unsafe { std::mem::zeroed() };
            unsafe { LSErrorInit(&mut error) };
            Self(error)
        }
        fn text(&self) -> String {
            if self.0.message.is_null() {
                return format!("code {}", self.0.error_code);
            }
            let msg = unsafe { CStr::from_ptr(self.0.message) }.to_string_lossy();
            format!("code {}: {}", self.0.error_code, msg.trim())
        }
    }

    impl Drop for LsError {
        fn drop(&mut self) {
            unsafe { LSErrorFree(&mut self.0) };
        }
    }

    extern "C" {
        fn LSErrorInit(error: *mut LSError) -> bool;
        fn LSErrorFree(error: *mut LSError);
        fn LSRegister(name: *const c_char, handle: *mut *mut c_void, error: *mut LSError) -> bool;
        fn LSUnregister(handle: *mut c_void, error: *mut LSError) -> bool;
        fn LSGmainContextAttach(
            handle: *mut c_void,
            context: *mut c_void,
            error: *mut LSError,
        ) -> bool;
        fn LSCall(
            handle: *mut c_void,
            uri: *const c_char,
            payload: *const c_char,
            callback: extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> bool,
            context: *mut c_void,
            token: *mut c_ulong,
            error: *mut LSError,
        ) -> bool;
        fn LSMessageGetPayload(message: *mut c_void) -> *const c_char;
        fn g_main_context_new() -> *mut c_void;
        fn g_main_context_iteration(context: *mut c_void, may_block: c_int) -> c_int;
        fn g_main_context_unref(context: *mut c_void);
    }

    struct CallContext {
        request: RequestId,
        method: String,
        shared: Arc<Shared>,
    }

    #[derive(Default)]
    struct QueueState {
        queue: VecDeque<Inbound>,
        released: bool,
    }

    struct Shared {
        state: Mutex<QueueState>,
    }

    impl Shared {
        fn new() -> Self {
            Self {
                state: Mutex::new(QueueState::default()),
            }
        }
        fn push(&self, inbound: Inbound) {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if state.queue.len() >= REPLY_QUEUE {
                // Full: the newest message is dropped (a session produces a handful of
                // messages and a currentTime a second; the main thread polls per frame).
                return;
            }
            state.queue.push_back(inbound);
        }
        fn drain(&self) -> Vec<Inbound> {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state.queue.drain(..).collect()
        }
        fn finish(&self, released: bool) {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state.released = released;
        }
        fn is_released(&self) -> bool {
            self.state.lock().unwrap_or_else(|p| p.into_inner()).released
        }
    }

    enum Op {
        Call {
            request: RequestId,
            method: String,
            payload: CString,
        },
        Close,
    }

    struct Reg {
        handle: *mut c_void,
        context: *mut c_void,
    }

    fn register(shape: Shape) -> Result<Reg, String> {
        let mut error = LsError::new();
        let context = unsafe { g_main_context_new() };
        if context.is_null() {
            return Err("no glib context".into());
        }
        let name = match shape {
            Shape::Named => Some(
                CString::new(NAMED_CLIENT_NAME).map_err(|_| "client name holds a NUL".to_owned())?,
            ),
            Shape::Anon => None,
        };
        let mut handle = std::ptr::null_mut();
        let name_ptr = name.as_ref().map_or(std::ptr::null(), |n| n.as_ptr());
        let ok = unsafe { LSRegister(name_ptr, &mut handle, &mut error.0) };
        if !ok || handle.is_null() {
            let text = error.text();
            unsafe { g_main_context_unref(context) };
            return Err(text);
        }
        if !unsafe { LSGmainContextAttach(handle, context, &mut error.0) } {
            let text = error.text();
            let mut fresh = LsError::new();
            unsafe {
                LSUnregister(handle, &mut fresh.0);
                g_main_context_unref(context);
            }
            return Err(text);
        }
        Ok(Reg { handle, context })
    }

    fn unregister(reg: &Reg) -> bool {
        let mut error = LsError::new();
        let ok = unsafe { LSUnregister(reg.handle, &mut error.0) };
        if ok {
            unsafe { g_main_context_unref(reg.context) };
        }
        ok
    }

    fn pump(reg: &Reg) {
        for _ in 0..PUMP_ROUNDS {
            if unsafe { g_main_context_iteration(reg.context, 0) } == 0 {
                break;
            }
        }
    }

    extern "C" fn on_message(_handle: *mut c_void, message: *mut c_void, context: *mut c_void) -> bool {
        if context.is_null() || message.is_null() {
            return true;
        }
        // SAFETY: `context` is the CallContext box `send` registered; the worker keeps
        // every box alive in its list until after the registration is gone.
        let call = unsafe { &*(context as *const CallContext) };
        let payload = unsafe { LSMessageGetPayload(message) };
        let text = if payload.is_null() {
            String::new()
        } else {
            unsafe { CStr::from_ptr(payload) }.to_string_lossy().into_owned()
        };
        call.shared.push(Inbound {
            request: call.request,
            method: call.method.clone(),
            payload: text,
            bus_ok: true,
        });
        true
    }

    fn send(
        reg: &Reg,
        request: RequestId,
        method: &str,
        payload: &CStr,
        shared: &Arc<Shared>,
    ) -> Result<Box<CallContext>, String> {
        let uri = CString::new(format!("luna://com.webos.media/{method}"))
            .map_err(|_| "uri holds a NUL".to_owned())?;
        let context = Box::new(CallContext {
            request,
            method: method.to_owned(),
            shared: Arc::clone(shared),
        });
        let mut error = LsError::new();
        // SAFETY: the callback context points at the box moved back to the caller on
        // success; on failure the box is dropped here and never registered.
        let called = unsafe {
            LSCall(
                reg.handle,
                uri.as_ptr(),
                payload.as_ptr(),
                on_message,
                &*context as *const CallContext as *mut c_void,
                std::ptr::null_mut(),
                &mut error.0,
            )
        };
        if called {
            Ok(context)
        } else {
            Err(error.text())
        }
    }

    fn run(shape: Shape, inbox: mpsc::Receiver<Op>, shared: Arc<Shared>) {
        let started = Instant::now();
        let reg = match register(shape) {
            Ok(reg) => reg,
            Err(text) => {
                nj_base::eventlog::log(&format!(
                    "ls2uri: register shape={} refused ({})",
                    shape.label(),
                    super::scrub_text(&text)
                ));
                shared.push(Inbound {
                    request: RequestId(0),
                    method: "register".into(),
                    payload: text,
                    bus_ok: false,
                });
                shared.finish(true);
                return;
            }
        };
        nj_base::eventlog::log(&format!(
            "ls2uri: register shape={} ok after {}ms",
            shape.label(),
            started.elapsed().as_millis()
        ));
        shared.push(Inbound {
            request: RequestId(0),
            method: "register".into(),
            payload: String::new(),
            bus_ok: true,
        });
        let mut contexts: Vec<Box<CallContext>> = Vec::new();
        loop {
            match inbox.recv_timeout(PUMP_EVERY) {
                Ok(Op::Call {
                    request,
                    method,
                    payload,
                }) => match send(&reg, request, &method, &payload, &shared) {
                    Ok(context) => contexts.push(context),
                    Err(text) => shared.push(Inbound {
                        request,
                        method,
                        payload: text,
                        bus_ok: false,
                    }),
                },
                Ok(Op::Close) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
            pump(&reg);
        }
        if !contexts.is_empty() {
            let until = Instant::now() + CLOSE_LINGER;
            while Instant::now() < until {
                pump(&reg);
                std::thread::sleep(PUMP_EVERY);
            }
        }
        let released = unregister(&reg);
        if released {
            shared.finish(true);
            nj_base::eventlog::log("ls2uri: released");
        } else {
            // Keep both alive: a second unregister attempt must never run invisibly, and
            // no callback may outlive its context. Quarantined until the process exits.
            std::mem::forget(contexts);
            std::mem::forget(reg);
            shared.finish(false);
            nj_base::eventlog::log("ls2uri: quarantined");
        }
    }

    /// The worker transport the port wires in. One session at a time: a second
    /// `register` while one is live is refused, never queued behind it.
    pub struct WorkerTransport {
        ops: Option<mpsc::Sender<Op>>,
        shared: Option<Arc<Shared>>,
        session: Option<SessionId>,
        close_sent: bool,
        next_session: u64,
    }

    impl Default for WorkerTransport {
        fn default() -> Self {
            Self {
                ops: None,
                shared: None,
                session: None,
                close_sent: false,
                next_session: 0,
            }
        }
    }

    impl UriMedia for WorkerTransport {
        fn register(&mut self, shape: Shape) -> Result<SessionId, TransportError> {
            if let (Some(session), Some(shared)) = (self.session, &self.shared) {
                if !shared.is_released() {
                    let _ = session;
                    return Err(TransportError::Refused("uri session busy".into()));
                }
            }
            let (ops, inbox) = mpsc::channel();
            let shared = Arc::new(Shared::new());
            let worker_shared = Arc::clone(&shared);
            let spawned = nj_base::task::spawn("ls2uri", move || run(shape, inbox, worker_shared));
            if spawned.is_none() {
                return Err(TransportError::Gone);
            }
            self.next_session = self.next_session.saturating_add(1);
            let session = SessionId(self.next_session);
            self.ops = Some(ops);
            self.shared = Some(shared);
            self.session = Some(session);
            self.close_sent = false;
            Ok(session)
        }

        fn call(
            &mut self,
            session: SessionId,
            request: RequestId,
            method: &str,
            payload: &str,
        ) -> Result<(), TransportError> {
            if self.session != Some(session) {
                return Err(TransportError::Gone);
            }
            let payload =
                CString::new(payload).map_err(|_| TransportError::Refused("payload holds a NUL".into()))?;
            let ops = self.ops.as_ref().ok_or(TransportError::Gone)?;
            ops.send(Op::Call {
                request,
                method: method.to_owned(),
                payload,
            })
            .map_err(|_| TransportError::Gone)
        }

        fn poll(&mut self, session: SessionId) -> Vec<Inbound> {
            if self.session != Some(session) {
                return Vec::new();
            }
            self.shared.as_ref().map_or_else(Vec::new, |s| s.drain())
        }

        fn close(&mut self, session: SessionId) {
            if self.session != Some(session) || self.close_sent {
                return;
            }
            self.close_sent = true;
            if let Some(ops) = &self.ops {
                let _ = ops.send(Op::Close);
            }
        }

        fn released(&self, session: SessionId) -> bool {
            self.session == Some(session)
                && self
                    .shared
                    .as_ref()
                    .is_some_and(|s| s.is_released())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    /// A scripted bus: register outcomes are queued, every call is recorded, inbound
    /// messages are pushed by the test, and `close` proves its release at once
    /// unless `slow_release` is set — then the release is withheld until
    /// [`finish_release`](Self::finish_release), modelling the real worker's
    /// ~300 ms linger between `close` and unregister. With `subscribe_call_fails`
    /// set, a `subscribe` call is recorded and then refused synchronously with
    /// `Gone` (the worker is dead: nothing reached the service).
    #[derive(Default)]
    pub struct FakeTransport {
        pub register_results: VecDeque<Result<SessionId, TransportError>>,
        pub sent: Vec<(SessionId, RequestId, String, String)>,
        pub log: Vec<String>,
        pub slow_release: bool,
        pub subscribe_call_fails: bool,
        inbound: VecDeque<Inbound>,
        released_sessions: Vec<SessionId>,
        closing_sessions: Vec<SessionId>,
        next_session: u64,
    }

    impl FakeTransport {
        pub fn queue(&mut self, request: RequestId, method: &str, payload: &str) {
            self.inbound.push_back(Inbound {
                request,
                method: method.into(),
                payload: payload.into(),
                bus_ok: true,
            });
        }
        pub fn queue_register(&mut self, ok: bool) {
            self.inbound.push_back(Inbound {
                request: RequestId(0),
                method: "register".into(),
                payload: if ok { String::new() } else { "code -1027: Invalid permissions".into() },
                bus_ok: ok,
            });
        }
        pub fn sent_methods(&self) -> Vec<&str> {
            self.sent.iter().map(|(_, _, m, _)| m.as_str()).collect()
        }
        /// Prove every withheld release (the linger elapsed).
        pub fn finish_release(&mut self) {
            self.slow_release = false;
            for session in std::mem::take(&mut self.closing_sessions) {
                if !self.released_sessions.contains(&session) {
                    self.released_sessions.push(session);
                }
            }
        }
    }

    impl UriMedia for FakeTransport {
        fn register(&mut self, shape: Shape) -> Result<SessionId, TransportError> {
            self.log.push(format!("register:{}", shape.label()));
            if let Some(result) = self.register_results.pop_front() {
                return result;
            }
            self.next_session += 1;
            let session = SessionId(self.next_session);
            self.queue_register(true);
            Ok(session)
        }
        fn call(
            &mut self,
            session: SessionId,
            request: RequestId,
            method: &str,
            payload: &str,
        ) -> Result<(), TransportError> {
            self.log.push(format!("call:{method}"));
            self.sent.push((session, request, method.into(), payload.into()));
            if method == "subscribe" && self.subscribe_call_fails {
                return Err(TransportError::Gone);
            }
            Ok(())
        }
        fn poll(&mut self, _session: SessionId) -> Vec<Inbound> {
            self.inbound.drain(..).collect()
        }
        fn close(&mut self, session: SessionId) {
            self.log.push("close".into());
            if self.slow_release {
                if !self.closing_sessions.contains(&session) {
                    self.closing_sessions.push(session);
                }
            } else if !self.released_sessions.contains(&session) {
                self.released_sessions.push(session);
            }
        }
        fn released(&self, session: SessionId) -> bool {
            self.released_sessions.contains(&session)
        }
    }

    fn begun() -> UriClient<FakeTransport> {
        let mut client = UriClient::new(FakeTransport::default());
        client.begin_register("http://h/v.mkv?ApiKey=t".into(), "app".into(), 1, 0);
        client
    }

    fn registered_named() -> UriClient<FakeTransport> {
        let mut client = begun();
        let events = client.poll(1);
        assert!(events.is_empty(), "{events:?}");
        assert_eq!(client.phase(), ClientPhase::Registered);
        client
    }

    fn loaded() -> UriClient<FakeTransport> {
        let mut client = registered_named();
        let request = client.send_load(Some("win1".into()), 2).unwrap();
        assert_eq!(client.phase(), ClientPhase::Loading);
        client.transport().queue(
            request,
            "load",
            r#"{"returnValue":true,"mediaId":"m1","loadCompleted":true}"#,
        );
        let events = client.poll(3);
        assert!(events.contains(&UriEvent::LoadCompleted), "{events:?}");
        assert_eq!(client.phase(), ClientPhase::Loaded);
        client
    }

    #[test]
    fn ladder_walks_named_then_anon_and_never_a_third() {
        assert_eq!(RUNGS, [Shape::Named, Shape::Anon]);
        assert_eq!(ladder_decide(&[]), LadderStep::Register(Shape::Named));
        assert_eq!(ladder_decide(&[Outcome::Refused]), LadderStep::Register(Shape::Anon));
        assert_eq!(ladder_decide(&[Outcome::Granted]), LadderStep::Settled(Shape::Named));
        assert_eq!(
            ladder_decide(&[Outcome::Refused, Outcome::Granted]),
            LadderStep::Settled(Shape::Anon)
        );
        assert_eq!(ladder_decide(&[Outcome::Refused, Outcome::Refused]), LadderStep::Failed);
        assert_eq!(
            ladder_decide(&[Outcome::Refused, Outcome::Refused, Outcome::Refused]),
            LadderStep::Failed
        );
    }

    #[test]
    fn the_named_rung_registers_the_media_client_name_not_the_app_id() {
        let source = include_str!("client.rs");
        let register = source
            .split("fn register(shape: Shape)")
            .nth(1)
            .and_then(|rest| rest.split("fn unregister").next())
            .expect("worker register present");
        assert!(register.contains("NAMED_CLIENT_NAME"), "{register}");
        assert!(!register.contains("app_id"), "{register}");
    }

    #[test]
    fn refusal_codes_project_onto_the_closed_vocabulary() {
        assert_eq!(
            refusal_code_of_text("code -1027: Invalid permissions"),
            RefusalCode::Code(-1027)
        );
        assert_eq!(
            refusal_code_of_text("code -1028: already registered"),
            RefusalCode::Code(-1028)
        );
        assert_eq!(
            refusal_code_of_text("Denied method call load"),
            RefusalCode::Denied
        );
        assert_eq!(refusal_code_of_text(""), RefusalCode::Denied);
        assert_eq!(refusal_code_of(&TransportError::Gone), RefusalCode::Denied);
        assert_eq!(
            refusal_code_of(&TransportError::Refused("code -1028".into())),
            RefusalCode::Code(-1028)
        );
    }

    #[test]
    fn load_reply_with_media_id_subscribes_before_load_completed() {
        // The device sequence (Plyn on the same webOS 25): the `load` reply carries
        // only the `mediaId` — no `loadCompleted` — and `subscribe` goes out on that
        // reply; `loadCompleted` then arrives on the subscription. Restoring a
        // `phase == Loaded` guard in `maybe_subscribe` deadlocks this sequence until
        // the load timeout, and this test must fail if that guard ever returns.
        let mut client = registered_named();
        let request = client.send_load(Some("win1".into()), 2).unwrap();
        let sent = client.transport().sent.clone();
        assert_eq!(sent[0].2, "load");
        assert!(sent[0].3.contains(r#""windowId":"win1""#), "{}", sent[0].3);
        assert!(!sent.iter().any(|(_, _, m, _)| m == "subscribe"));
        client.transport().queue(
            request,
            "load",
            r#"{"errorCode":0,"returnValue":true,"errorText":"No Error","mediaId":"m1"}"#,
        );
        let events = client.poll(3);
        assert!(events.is_empty(), "no loadCompleted yet: {events:?}");
        assert_eq!(
            client.phase(),
            ClientPhase::Loading,
            "still Loading until loadCompleted arrives on the subscription"
        );
        assert_eq!(client.media_id().map(|m| m.as_str()), Some("m1"));
        assert_eq!(
            client.transport().sent_methods(),
            ["load", "subscribe"],
            "subscribe is already sent before any loadCompleted"
        );
        let sub = client.transport().sent.last().unwrap().1;
        assert!(
            client.transport().sent.last().unwrap().3.contains(r#""mediaId":"m1""#),
            "subscribe names the load's mediaId: {}",
            client.transport().sent.last().unwrap().3
        );
        // A subscribe reply naming another media authorizes nothing and drives nothing.
        client.transport().queue(sub, "subscribe", r#"{"mediaId":"other","playing":true}"#);
        let events = client.poll(4);
        assert!(events.is_empty(), "{events:?}");
        assert_eq!(client.phase(), ClientPhase::Loading);
        // `loadCompleted` arrives as a subscription event: the client becomes
        // Loaded (the T5 `load ok` path) and sends no second subscribe.
        client.transport().queue(sub, "subscribe", r#"{"mediaId":"m1","loadCompleted":true}"#);
        let events = client.poll(5);
        assert_eq!(events, [UriEvent::LoadCompleted], "{events:?}");
        assert_eq!(client.phase(), ClientPhase::Loaded);
        assert_eq!(
            client.transport().sent_methods(),
            ["load", "subscribe"],
            "no second subscribe after loadCompleted"
        );
    }

    #[test]
    fn load_completed_in_the_load_reply_still_subscribes_exactly_once() {
        // The other observed shape: `loadCompleted` rides along inside the `load`
        // reply itself (the `loaded()` helper's shape). Both `maybe_subscribe` call
        // sites fire for that one message; the subscription still goes out once.
        let mut client = registered_named();
        let request = client.send_load(Some("win1".into()), 2).unwrap();
        client.transport().queue(
            request,
            "load",
            r#"{"returnValue":true,"mediaId":"m1","loadCompleted":true}"#,
        );
        let events = client.poll(3);
        assert_eq!(events, [UriEvent::LoadCompleted], "{events:?}");
        assert_eq!(client.phase(), ClientPhase::Loaded);
        assert_eq!(client.transport().sent_methods(), ["load", "subscribe"]);
    }

    #[test]
    fn subscribe_refusal_surfaces_an_error_instead_of_silence() {
        // A refused `subscribe` is not dropped: the `refused()` branch emits
        // `UriEvent::Error` (and an `errorCode`-only reply reaches the same event
        // through the decoder), so the session fails as service-error instead of
        // waiting out the load timeout for a `loadCompleted` that will never come.
        let mut client = registered_named();
        let request = client.send_load(Some("win1".into()), 2).unwrap();
        client.transport().queue(
            request,
            "load",
            r#"{"errorCode":0,"returnValue":true,"errorText":"No Error","mediaId":"m1"}"#,
        );
        client.poll(3);
        assert_eq!(client.transport().sent_methods(), ["load", "subscribe"]);
        let sub = client.transport().sent.last().unwrap().1;
        client.transport().queue(
            sub,
            "subscribe",
            r#"{"returnValue":false,"mediaId":"m1","error":{"errorCode":104,"errorText":"fail to create AVProxy"}}"#,
        );
        let events = client.poll(4);
        assert_eq!(
            events,
            [UriEvent::Error {
                code: 104,
                text: "fail to create AVProxy".into()
            }],
            "{events:?}"
        );
        client.transport().queue(
            sub,
            "subscribe",
            r#"{"errorCode":77,"errorText":"subscription denied","mediaId":"m1"}"#,
        );
        let events = client.poll(5);
        assert_eq!(
            events,
            [UriEvent::Error {
                code: 77,
                text: "subscription denied".into()
            }],
            "{events:?}"
        );
    }

    #[test]
    fn subscribe_send_failure_queues_an_error_and_does_not_retry_on_poll() {
        // A synchronous transport refusal on `subscribe` (worker gone, session
        // closed) must neither mark `subscribed` nor be swallowed: it queues the
        // same `UriEvent::Error` shape as the async `refused()` branch, surfaced
        // on the next poll. `maybe_subscribe` is only triggered by the load reply
        // / a `LoadCompleted` receipt — neither repeats on an empty poll — so the
        // failed send is a single attempt (no retry loop), and the session fails
        // on the queued error instead of waiting out the load timeout.
        let mut client = registered_named();
        client.transport().subscribe_call_fails = true;
        let request = client.send_load(Some("win1".into()), 2).unwrap();
        client.transport().queue(
            request,
            "load",
            r#"{"errorCode":0,"returnValue":true,"errorText":"No Error","mediaId":"m1"}"#,
        );
        let events = client.poll(3);
        assert!(events.is_empty(), "the failure is queued for the next poll: {events:?}");
        assert_eq!(
            client.transport().sent_methods(),
            ["load", "subscribe"],
            "exactly one recorded subscribe attempt"
        );
        assert_eq!(client.phase(), ClientPhase::Loading);
        let events = client.poll(4);
        assert_eq!(
            events,
            [UriEvent::Error {
                code: -1,
                text: "gone".into()
            }],
            "{events:?}"
        );
        // Subsequent polls retry nothing: no events, no further subscribe attempts.
        assert!(client.poll(5).is_empty());
        assert!(client.poll(6).is_empty());
        assert_eq!(client.transport().sent_methods(), ["load", "subscribe"]);
    }

    #[test]
    fn named_register_refused_climbs_to_anon_once() {
        let mut transport = FakeTransport::default();
        transport.register_results.push_back(Err(TransportError::Refused("denied".into())));
        let mut client = UriClient::new(transport);
        client.begin_register("http://h/v".into(), "app".into(), 1, 0);
        assert_eq!(client.shape(), Some(Shape::Anon));
        assert_eq!(client.transport().log, ["register:named", "register:anon"]);
        client.poll(1);
        assert_eq!(client.phase(), ClientPhase::Registered);
    }

    #[test]
    fn named_load_denied_closes_silently_and_reloads_on_anon() {
        let mut client = registered_named();
        let request = client.send_load(Some("win1".into()), 2).unwrap();
        client.transport().queue(
            request,
            "load",
            r#"{"returnValue":false,"error":{"errorCode":-1,"errorText":"Denied method call load"}}"#,
        );
        let events = client.poll(3);
        assert!(events.is_empty(), "a refused rung is silent: {events:?}");
        assert_eq!(client.shape(), Some(Shape::Anon));
        // The anon register ok is already queued by the fake; the load must be re-sent
        // with the same URL (held until accepted) and the same window.
        client.poll(4);
        assert_eq!(client.phase(), ClientPhase::Registered);
        let again = client.send_load(Some("win1".into()), 5).unwrap();
        let loads: Vec<_> = client
            .transport()
            .sent
            .iter()
            .filter(|(_, _, m, _)| m == "load")
            .collect();
        assert_eq!(loads.len(), 2);
        assert!(loads[1].3.contains("http://h/v.mkv"), "{}", loads[1].3);
        client.transport().queue(
            again,
            "load",
            r#"{"returnValue":true,"mediaId":"m2","loadCompleted":true}"#,
        );
        client.poll(6);
        assert_eq!(client.media_id().map(|m| m.as_str()), Some("m2"));
    }

    #[test]
    fn anon_rung_survives_a_slow_named_release() {
        let mut client = registered_named();
        // The real worker lingers ~300 ms between close and unregister; a
        // register in that window is refused "busy". Withhold the release.
        client.transport().slow_release = true;
        let request = client.send_load(Some("win1".into()), 2).unwrap();
        client.transport().queue(
            request,
            "load",
            r#"{"returnValue":false,"error":{"errorCode":-1,"errorText":"Denied method call load"}}"#,
        );
        let events = client.poll(3);
        assert!(events.is_empty(), "a refused rung is silent: {events:?}");
        // Named is closed but unreleased: the anon rung must not be attempted
        // (attempting now would consume it on the busy refusal), and the
        // client must not fail.
        assert!(
            !client.transport().log.iter().any(|l| l == "register:anon"),
            "no register while the named release is unproven: {:?}",
            client.transport().log
        );
        assert_eq!(client.phase(), ClientPhase::Registering);
        client.poll(4);
        client.poll(5);
        assert!(
            !client.transport().log.iter().any(|l| l == "register:anon"),
            "still no register before the release is proven: {:?}",
            client.transport().log
        );
        assert_eq!(client.phase(), ClientPhase::Registering, "the rung survives the wait");
        // The linger elapses: the release is proven, and only now is anon tried.
        client.transport().finish_release();
        client.poll(6);
        assert!(
            client.transport().log.iter().any(|l| l == "register:anon"),
            "anon registers once the release is proven: {:?}",
            client.transport().log
        );
        assert_eq!(client.shape(), Some(Shape::Anon));
        client.poll(7);
        assert_eq!(client.phase(), ClientPhase::Registered);
    }

    #[test]
    fn both_rungs_refused_fail_without_a_third_register() {
        let mut transport = FakeTransport::default();
        transport.register_results.push_back(Err(TransportError::Refused("no".into())));
        transport.register_results.push_back(Err(TransportError::Refused("no".into())));
        let mut client = UriClient::new(transport);
        client.begin_register("http://h/v".into(), "app".into(), 1, 0);
        assert_eq!(client.phase(), ClientPhase::Failed);
        assert_eq!(client.transport().log, ["register:named", "register:anon"]);
        let events = client.poll(1);
        assert!(matches!(events.first(), Some(UriEvent::Error { .. })), "{events:?}");
    }

    #[test]
    fn register_reply_refused_also_climbs() {
        // A scripted Ok(session) consumes no auto-reply, so the only register inbound
        // in flight is the refusal queued next.
        let mut transport = FakeTransport::default();
        transport.register_results.push_back(Ok(SessionId(9)));
        let mut client = UriClient::new(transport);
        client.begin_register("http://h/v".into(), "app".into(), 1, 0);
        client.transport().queue_register(false);
        client.poll(1);
        assert_eq!(client.shape(), Some(Shape::Anon));
        assert_eq!(client.transport().log.last().unwrap(), "register:anon");
        client.poll(2);
        assert_eq!(client.phase(), ClientPhase::Registered);
    }

    #[test]
    fn seek_done_attributes_only_to_the_one_pending_seek_of_this_media() {
        let mut client = loaded();
        let sub = client
            .transport()
            .sent
            .iter()
            .find(|(_, _, m, _)| m == "subscribe")
            .unwrap()
            .1;
        // No seek pending: even a media-named seekDone is nothing.
        client.transport().queue(sub, "subscribe", r#"{"seekDone":{"mediaId":"m1"}}"#);
        assert!(client.poll(10).is_empty());
        let seek = client.seek(5000, 11).unwrap();
        assert_eq!(client.seek(6000, 12), Err(ClientError::Busy));
        // A bare seekDone names no media: unattributed, dropped, seek still pending.
        client.transport().queue(sub, "subscribe", r#"{"seekDone":true}"#);
        assert!(client.poll(13).is_empty());
        assert_eq!(client.seek(6000, 14), Err(ClientError::Busy));
        // Another media's seekDone is dropped with its message.
        client.transport().queue(sub, "subscribe", r#"{"seekDone":{"mediaId":"other"}}"#);
        assert!(client.poll(15).is_empty());
        // The loaded media's seekDone attributes and retires the seek.
        client.transport().queue(sub, "subscribe", r#"{"seekDone":{"mediaId":"m1"},"currentTime":4990}"#);
        let events = client.poll(16);
        assert_eq!(
            events,
            [
                UriEvent::SeekDone { ms: 4990 },
                UriEvent::CurrentTime { ms: 4990, epoch: 2 }
            ],
            "the sample in the seekDone message already carries the new epoch"
        );
        assert!(client.seek(6000, 17).is_ok(), "the seek retired: {:?}", seek);
    }

    #[test]
    fn track_selected_attributes_only_after_ack_and_only_uniquely() {
        let mut client = loaded();
        let sub = client
            .transport()
            .sent
            .iter()
            .find(|(_, _, m, _)| m == "subscribe")
            .unwrap()
            .1;
        let select = client.select_track(TrackKind::Audio, 2, 10).unwrap();
        // Bare trackSelected carries no (type,index): never a confirmation.
        client.transport().queue(sub, "subscribe", r#"{"trackSelected":true}"#);
        assert!(client.poll(11).is_empty());
        // Typed but for another index: dropped.
        client.transport().queue(sub, "subscribe", r#"{"trackSelected":{"type":"audio","index":1}}"#);
        assert!(client.poll(12).is_empty());
        // Typed match BEFORE the ack: held, emitted when the ack lands.
        client.transport().queue(sub, "subscribe", r#"{"trackSelected":{"type":"audio","index":2}}"#);
        assert!(client.poll(13).is_empty());
        client.transport().queue(select, "selectTrack", r#"{"returnValue":true,"mediaId":"m1"}"#);
        assert_eq!(
            client.poll(14),
            [UriEvent::TrackSelected {
                kind: TrackKind::Audio,
                index: 2
            }]
        );
        // audioInfo naming the selected track confirms a pending select the same way.
        let select2 = client.select_track(TrackKind::Audio, 1, 15).unwrap();
        client.transport().queue(select2, "selectTrack", r#"{"returnValue":true,"mediaId":"m1"}"#);
        client.poll(16);
        client.transport().queue(
            sub,
            "subscribe",
            r#"{"audioInfo":{"track":1,"codec":"DTS","channels":6,"mediaId":"m1"}}"#,
        );
        let events = client.poll(17);
        assert!(events.contains(&UriEvent::TrackSelected {
            kind: TrackKind::Audio,
            index: 1
        }), "{events:?}");
    }

    #[test]
    fn unload_is_sent_before_the_transport_closes() {
        let mut client = loaded();
        client.stop(20);
        let log = client.transport().log.clone();
        let unload_at = log.iter().position(|l| l == "call:unload").unwrap();
        let close_at = log.iter().position(|l| l == "close").unwrap();
        assert!(unload_at < close_at, "{log:?}");
        assert!(client.released(21));
        assert_eq!(client.phase(), ClientPhase::Released);
    }
    #[test]
    fn media_id_not_overwritten_by_foreign_subscribe() {
        let mut client = loaded();
        assert_eq!(client.media_id().map(|m| m.as_str()), Some("m1"));
        let sub = client.transport().sent.last().unwrap().1;
        client.transport().queue(sub, "subscribe", r#"{"mediaId":"other","playing":true}"#);
        let events = client.poll(50);
        assert!(events.is_empty());
        assert_eq!(
            client.media_id().map(|m| m.as_str()),
            Some("m1"),
            "a foreign subscribe reply can never overwrite the load's mediaId"
        );
    }

    #[test]
    fn load_completed_before_load_is_ignored() {
        let mut client = registered_named();
        // A loadCompleted arriving with no load in flight (stale subscription):
        // dropped whole, phase unchanged.
        client
            .transport()
            .queue(RequestId(7), "subscribe", r#"{"loadCompleted":{"mediaId":"m1"}}"#);
        let events = client.poll(5);
        assert!(events.is_empty(), "{events:?}");
        assert_eq!(client.phase(), ClientPhase::Registered);
    }

    #[test]
    fn source_info_subtitles_land_and_the_seen_flag_sticks() {
        let mut client = loaded();
        assert!(!client.source_info_seen());
        assert!(client.last_source_info_subtitles().is_empty());
        let sub = client.transport().sent.last().unwrap().1;
        // The captured native-text shape (file `04a78e19…`).
        client.transport().queue(
            sub,
            "subscribe",
            r#"{"sourceInfo":{"numPrograms":1,"programInfo":[{"numSubtitleTracks":4,"subtitleTrackInfo":[{"trackNum":0,"language":"en","type":"text","periodStart":0,"languageName":"English"},{"trackNum":1,"language":"en","type":"text","periodStart":0,"languageName":"English"},{"trackNum":2,"language":"it","type":"text","periodStart":0,"languageName":"Italian"},{"trackNum":3,"language":"it","type":"text","periodStart":0,"languageName":"Italian"}]}]},"mediaId":"m1"}"#,
        );
        let events = client.poll(10);
        assert!(events.is_empty(), "sourceInfo is metadata, never an event: {events:?}");
        assert!(client.source_info_seen());
        let tracks: Vec<i64> = client
            .last_source_info_subtitles()
            .iter()
            .map(|t| t.track_num)
            .collect();
        assert_eq!(tracks, [0, 1, 2, 3]);
        assert_eq!(client.last_source_info_subtitles()[2].language, "it");
        assert_eq!(client.last_source_info_subtitles()[2].track_type, "text");
        // A later stated-empty sourceInfo (the PGS shape) keeps the seen flag
        // and does not clear the fuller list it already learned.
        client.transport().queue(
            sub,
            "subscribe",
            r#"{"sourceInfo":{"programInfo":[{"numSubtitleTracks":0,"subtitleTrackInfo":""}]},"mediaId":"m1"}"#,
        );
        client.poll(11);
        assert!(client.source_info_seen());
        assert_eq!(client.last_source_info_subtitles().len(), 4);
    }

    #[test]
    fn stated_empty_subtitles_mark_seen_with_no_tracks() {
        let mut client = loaded();
        let sub = client.transport().sent.last().unwrap().1;
        client.transport().queue(
            sub,
            "subscribe",
            r#"{"sourceInfo":{"programInfo":[{"numSubtitleTracks":0,"subtitleTrackInfo":""}]},"mediaId":"m1"}"#,
        );
        client.poll(10);
        assert!(client.source_info_seen(), "the stated-empty shape still answers");
        assert!(client.last_source_info_subtitles().is_empty());
    }

    #[test]
    fn text_select_ack_retires_without_any_confirmation() {
        let mut client = loaded();
        let sub = client.transport().sent.last().unwrap().1;
        let select = client.select_track(TrackKind::Text, 2, 10).unwrap();
        let sent = client.transport().sent.last().unwrap().clone();
        assert_eq!(sent.2, "selectTrack");
        assert!(sent.3.contains(r#""type":"text""#), "{}", sent.3);
        assert!(sent.3.contains(r#""index":2"#), "{}", sent.3);
        assert_eq!(client.pending_tracks.len(), 1, "premise: in flight");
        client
            .transport()
            .queue(select, "selectTrack", r#"{"returnValue":true,"mediaId":"m1"}"#);
        let events = client.poll(11);
        assert!(events.is_empty(), "no confirmation is required or emitted: {events:?}");
        assert!(
            client.pending_tracks.is_empty(),
            "the ack alone retires a text select: never accumulated"
        );
        assert_eq!(client.take_native_text_refusal(), None);
        // A trackSelected text arriving after the fact attributes to nothing
        // and is dropped whole — unchanged behaviour for the session.
        client
            .transport()
            .queue(sub, "subscribe", r#"{"trackSelected":{"type":"text","index":2}}"#);
        assert!(client.poll(12).is_empty());
    }

    #[test]
    fn subtitle_enable_sends_and_acks_cleanly() {
        let mut client = loaded();
        let enable = client.set_subtitle_enable(true, 10).unwrap();
        let sent = client.transport().sent.last().unwrap().clone();
        assert_eq!(sent.2, "setSubtitleEnable");
        assert!(sent.3.contains(r#""mediaId":"m1""#), "{}", sent.3);
        assert!(sent.3.contains(r#""enable":true"#), "{}", sent.3);
        client.transport().queue(
            enable,
            "setSubtitleEnable",
            r#"{"errorCode":0,"returnValue":true,"mediaId":"m1"}"#,
        );
        assert!(client.poll(11).is_empty(), "a normal ack is never an error");
        assert!(client.pending_subtitle_enable.is_empty());
        assert_eq!(client.take_native_text_refusal(), None);
        let disable = client.set_subtitle_enable(false, 12).unwrap();
        let sent = client.transport().sent.last().unwrap().clone();
        assert!(sent.3.contains(r#""enable":false"#), "{}", sent.3);
        client.transport().queue(
            disable,
            "setSubtitleEnable",
            r#"{"errorCode":0,"returnValue":true,"mediaId":"m1"}"#,
        );
        assert!(client.poll(13).is_empty());
    }

    #[test]
    fn refused_text_commands_latch_instead_of_erroring() {
        let mut client = loaded();
        // A refused text select: no Error event, one latch naming the track.
        let select = client.select_track(TrackKind::Text, 2, 10).unwrap();
        client.transport().queue(
            select,
            "selectTrack",
            r#"{"returnValue":false,"mediaId":"m1","error":{"errorCode":200,"errorText":"bad index"}}"#,
        );
        let events = client.poll(11);
        assert!(events.is_empty(), "a text refusal is not fatal: {events:?}");
        assert_eq!(
            client.take_native_text_refusal(),
            Some((Some(2), 200, true)),
            "a select refusal: its track, flagged as a select"
        );
        assert_eq!(client.take_native_text_refusal(), None, "the latch is taken once");
        assert!(client.pending_tracks.is_empty());
        // A refused enable: attributed to the track the last text select
        // named (captured at send time), flagged as not-a-select — so a late
        // enable/disable refusal can never land on a newer pick.
        let enable = client.set_subtitle_enable(true, 12).unwrap();
        client.transport().queue(
            enable,
            "setSubtitleEnable",
            r#"{"returnValue":false,"mediaId":"m1","error":{"errorCode":200,"errorText":"refused"}}"#,
        );
        assert!(client.poll(13).is_empty());
        assert_eq!(client.take_native_text_refusal(), Some((Some(2), 200, false)));
        // A contradictory ack+error reply for an enable latches the same way
        // (the pending entry survives the acked block on that shape alone).
        let enable = client.set_subtitle_enable(true, 16).unwrap();
        client.transport().queue(
            enable,
            "setSubtitleEnable",
            r#"{"returnValue":true,"mediaId":"m1","errorCode":200,"errorText":"refused"}}"#,
        );
        let events = client.poll(17);
        assert!(events.is_empty(), "an ack+error enable reply is not fatal: {events:?}");
        assert_eq!(client.take_native_text_refusal(), Some((Some(2), 200, false)));
        assert!(client.pending_subtitle_enable.is_empty());
        // An audio refusal still becomes the fatal error, unchanged.
        let audio = client.select_track(TrackKind::Audio, 1, 18).unwrap();
        client.transport().queue(
            audio,
            "selectTrack",
            r#"{"returnValue":false,"mediaId":"m1","error":{"errorCode":200,"errorText":"bad index"}}"#,
        );
        let events = client.poll(19);
        assert!(
            events.iter().any(|e| matches!(e, UriEvent::Error { code: 200, .. })),
            "audio refusals stay fatal: {events:?}"
        );
        assert_eq!(client.take_native_text_refusal(), None);
    }

    #[test]
    fn no_window_id_outside_the_load_payload() {
        let mut client = loaded();
        client.play(10).unwrap();
        client.pause(11).unwrap();
        client.seek(1000, 12).unwrap();
        client.select_track(TrackKind::Audio, 1, 13).unwrap();
        client.stop(14);
        for (_, _, method, payload) in &client.transport().sent {
            if method == "load" {
                assert!(payload.contains("windowId"), "load carries it: {payload}");
            } else {
                assert!(!payload.contains("windowId"), "{method} must never carry windowId: {payload}");
            }
        }
    }
}
