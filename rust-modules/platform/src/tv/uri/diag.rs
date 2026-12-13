//! The closed `uri:` log vocabulary (plan diagnostics, approved design): fifteen
//! stable templates plus two debug-only ones, generated only by this serializer.
//!
//! The guarantee is structural, like `diag/schema.rs`'s: [`UriDiag`] fields are
//! integers, booleans and closed-table enums — there is no field in which a caller can
//! put a runtime string, so a media URL (which carries `ApiKey=`), a service error
//! message, a host or a mediaId cannot reach a log line even by mistake. Call sites
//! never format `uri:` text themselves; they build a variant and emit it.
//!
//! Forms (`uri#N` is the per-attempt counter, monotonic in the process from 1; T1 gate
//! lines carry no number because no attempt started):
//!
//! * T1 `declined (reason)` — preflight refused before any attempt;
//! * T2 `open container=… video=… audio=… text=… [resume=…]` — the attempt anchor;
//! * T3 `register ok|refused rung=… [code=…]` — each ladder rung;
//! * T4 `window placed|unconfirmed step=… src=… rv=…` — exported window;
//! * T5 `load ok|refused [ms=…] [code=…|denied]` — the load reply;
//! * T6 `map ok|declined …` — the mapping lane's verdict (emitted there, not here);
//! * T7 `select …` / T8 `audio confirmed|mismatch|absent …` — selection and proof;
//! * T9 `subtitle …` — emitted by the subtitle lane (variant kept here so the grammar
//!   is complete in one place);
//! * T10 `play …`, T11 `control …` (with `discarded=` epoch evidence and the verbatim
//!   `after=<ms>ms; refused (TimedOut)` tail), T12 `service-error` (code only, never
//!   the service's text);
//! * T13 `handed off (reason) …`, T14 `released …` — the closing lines;
//! * T15 `expectation …` — what the setup leads us to expect, never a claim about the
//!   HDMI bitstream: there is deliberately no outcome that asserts the wiring, so the
//!   mute-bitstream failure class is a residue read by exclusion, not a detection.
//!
//! Codec and channel words are projected onto closed token tables
//! ([`codec_class_token`], [`channels_token`]); a service spelling the tables do not
//! know becomes `other` / `n`, never the spelling itself.

use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

/// The next attempt number: monotonic in the process, from 1.
static NEXT_ATTEMPT: AtomicU64 = AtomicU64::new(0);

/// Allocate the next attempt number (`uri#N`).
pub fn next_attempt() -> u64 {
    NEXT_ATTEMPT.fetch_add(1, Ordering::Relaxed) + 1
}

/// The closed T1 gate-reason table. `Declined` accepts only this type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GateReason {
    NotOptedIn,
    NotDirectPlay,
    Container,
    Rate,
    Enhancement,
    DolbyVision,
    FirmwareUnproven,
    BindingUnavailable,
    OriginUntrusted,
    PipelineDropsDts,
    DtsSupportUnknown,
    VideoCodec,
    /// A bus release never proved itself, so URI is quarantined for the
    /// process and every later play goes straight to the feed.
    Quarantined,
}

impl GateReason {
    pub fn wire(self) -> &'static str {
        match self {
            GateReason::NotOptedIn => "not-opted-in",
            GateReason::NotDirectPlay => "not-direct-play",
            GateReason::Container => "container",
            GateReason::Rate => "rate",
            GateReason::Enhancement => "enhancement",
            GateReason::DolbyVision => "dolby-vision",
            GateReason::FirmwareUnproven => "firmware-unproven",
            GateReason::BindingUnavailable => "binding-unavailable",
            GateReason::OriginUntrusted => "origin-untrusted",
            GateReason::PipelineDropsDts => "pipeline-drops-dts",
            GateReason::DtsSupportUnknown => "dts-support-unknown",
            GateReason::VideoCodec => "video-codec",
            GateReason::Quarantined => "quarantined",
        }
    }
}

/// The closed T13 runtime-reason table. `HandedOff` accepts only this type;
/// the two tables are disjoint by construction (a gate line can never carry a
/// runtime reason and vice versa).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuntimeReason {
    RegisterRefused,
    WindowUnconfirmed,
    LoadRefused,
    MapAmbiguous,
    MapCountMismatch,
    MapNoMatch,
    SelectRefused,
    AudioMismatch,
    SubtitleUnobtainable,
    PlayTimeout,
    LoadTimeout,
    SeekTimeout,
    ServiceError,
    Network,
    AuthExpired,
    ClockLost,
}

impl RuntimeReason {
    /// Every variant, in [`index`](Self::index) order — the closed table a consumer
    /// (the Info panel's human-reason table) must cover completely. Adding a variant
    /// without adding it here (and a phrase for it there) leaves the table short:
    /// `runtime_reason_table_is_complete_and_round_trips` counts 16 on purpose.
    pub const ALL: [RuntimeReason; 16] = [
        RuntimeReason::RegisterRefused,
        RuntimeReason::WindowUnconfirmed,
        RuntimeReason::LoadRefused,
        RuntimeReason::MapAmbiguous,
        RuntimeReason::MapCountMismatch,
        RuntimeReason::MapNoMatch,
        RuntimeReason::SelectRefused,
        RuntimeReason::AudioMismatch,
        RuntimeReason::SubtitleUnobtainable,
        RuntimeReason::PlayTimeout,
        RuntimeReason::LoadTimeout,
        RuntimeReason::SeekTimeout,
        RuntimeReason::ServiceError,
        RuntimeReason::Network,
        RuntimeReason::AuthExpired,
        RuntimeReason::ClockLost,
    ];

    /// This reason's slot in [`ALL`](Self::ALL). Exhaustive on purpose: a new
    /// variant fails to compile here until it is placed in the table.
    pub(crate) const fn index(self) -> u8 {
        match self {
            RuntimeReason::RegisterRefused => 0,
            RuntimeReason::WindowUnconfirmed => 1,
            RuntimeReason::LoadRefused => 2,
            RuntimeReason::MapAmbiguous => 3,
            RuntimeReason::MapCountMismatch => 4,
            RuntimeReason::MapNoMatch => 5,
            RuntimeReason::SelectRefused => 6,
            RuntimeReason::AudioMismatch => 7,
            RuntimeReason::SubtitleUnobtainable => 8,
            RuntimeReason::PlayTimeout => 9,
            RuntimeReason::LoadTimeout => 10,
            RuntimeReason::SeekTimeout => 11,
            RuntimeReason::ServiceError => 12,
            RuntimeReason::Network => 13,
            RuntimeReason::AuthExpired => 14,
            RuntimeReason::ClockLost => 15,
        }
    }

    pub fn wire(self) -> &'static str {
        match self {
            RuntimeReason::RegisterRefused => "register-refused",
            RuntimeReason::WindowUnconfirmed => "window-unconfirmed",
            RuntimeReason::LoadRefused => "load-refused",
            RuntimeReason::MapAmbiguous => "map-ambiguous",
            RuntimeReason::MapCountMismatch => "map-count-mismatch",
            RuntimeReason::MapNoMatch => "map-no-match",
            RuntimeReason::SelectRefused => "select-refused",
            RuntimeReason::AudioMismatch => "audio-mismatch",
            RuntimeReason::SubtitleUnobtainable => "subtitle-unobtainable",
            RuntimeReason::PlayTimeout => "play-timeout",
            RuntimeReason::LoadTimeout => "load-timeout",
            RuntimeReason::SeekTimeout => "seek-timeout",
            RuntimeReason::ServiceError => "service-error",
            RuntimeReason::Network => "network",
            RuntimeReason::AuthExpired => "auth-expired",
            RuntimeReason::ClockLost => "clock-lost",
        }
    }

    /// The closed-table reason a wire token names, or `None` for a token this
    /// build does not know — the honest answer a surface turns into its generic
    /// fallback line plus the raw token, rather than a guessed reason.
    pub fn from_wire(token: &str) -> Option<RuntimeReason> {
        RuntimeReason::ALL
            .iter()
            .copied()
            .find(|reason| reason.wire() == token)
    }
}

/// T6's bare decline reasons (`reason=ambiguous|count-mismatch|no-match`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapDecline {
    Ambiguous,
    CountMismatch,
    NoMatch,
}

impl MapDecline {
    pub fn wire(self) -> &'static str {
        match self {
            MapDecline::Ambiguous => "ambiguous",
            MapDecline::CountMismatch => "count-mismatch",
            MapDecline::NoMatch => "no-match",
        }
    }
}

/// Map a session-internal failure reason (our own static strings) onto the
/// closed runtime table.
pub fn handoff_reason(reason: &str) -> RuntimeReason {
    match reason {
        "load-timeout" => RuntimeReason::LoadTimeout,
        "seek-timeout" => RuntimeReason::SeekTimeout,
        "play-timeout" => RuntimeReason::PlayTimeout,
        "register-timeout" => RuntimeReason::RegisterRefused,
        "service-failed" => RuntimeReason::ServiceError,
        "track-select-refused" | "track-select-timeout" => RuntimeReason::SelectRefused,
        "track-select-mismatch" => RuntimeReason::AudioMismatch,
        "load-refused" => RuntimeReason::LoadRefused,
        "window-unconfirmed" => RuntimeReason::WindowUnconfirmed,
        "map-ambiguous" => RuntimeReason::MapAmbiguous,
        "map-count-mismatch" => RuntimeReason::MapCountMismatch,
        "map-no-match" => RuntimeReason::MapNoMatch,
        // The bare T6 decline tokens (`reason=ambiguous|count-mismatch|no-match`):
        // a string-shaped path carrying a mapping refusal's token names the
        // same precise reasons, never the generic service-error fallback.
        "ambiguous" => RuntimeReason::MapAmbiguous,
        "count-mismatch" => RuntimeReason::MapCountMismatch,
        "no-match" => RuntimeReason::MapNoMatch,
        "clock-lost" => RuntimeReason::ClockLost,
        // A sidecar subtitle failure hands off stop-shaped (no T13), so this is
        // the only place the pump's own token reaches the Info line.
        "subtitle-unobtainable" => RuntimeReason::SubtitleUnobtainable,
        _ => RuntimeReason::ServiceError,
    }
}

/// **The last runtime handoff's reason, latched for the surface that must name it.**
///
/// The T13 `handed off (<reason>)` line is the one place the precise typed reason
/// survives: the session settles it once into [`UriDiag::HandedOff`], the pump
/// outcome that follows carries only a coarse string, and the slot is a feed
/// session a frame later. So [`UriDiag::emit`] latches it here (the serializer's
/// own module — the same place the pill counters above already keep per-attempt
/// state) and the pump copies it into the app-side badge store in the same frame,
/// told apart from a stale latch by [`last_handed_off_seq`]: a glue-forced stop
/// (a startup track-map decline, a sidecar subtitle failure) emits no T13 at
/// all — its precise typed reason rides the pump outcome instead — and must
/// never be misread as the previous play's reason.
///
/// Process-wide and monotonic, like the pill bookkeeping. Validity for a
/// PARTICULAR play is the caller's (`route::uri_spent` on its session), never
/// this latch's — it answers "what was the last handoff", nothing more.
static LAST_HANDED_OFF_SEQ: AtomicU64 = AtomicU64::new(0);
static LAST_HANDED_OFF_CODE: AtomicU8 = AtomicU8::new(u8::MAX);

/// Latch one handoff reason. [`UriDiag::emit`] is the production caller; the
/// pump reads the latch back through [`last_handed_off`] in the same frame.
pub fn note_handed_off(reason: RuntimeReason) {
    LAST_HANDED_OFF_CODE.store(reason.index(), Ordering::Relaxed);
    LAST_HANDED_OFF_SEQ.fetch_add(1, Ordering::Relaxed);
}

/// How many handoffs have been latched in this process (0 = none ever).
pub fn last_handed_off_seq() -> u64 {
    LAST_HANDED_OFF_SEQ.load(Ordering::Relaxed)
}

/// The most recent latched handoff as `(sequence, reason)`, or `None` before the
/// first. A sequence equal to a caller's earlier reading proves nothing new was
/// latched in between — the freshness test the pump's copy relies on.
pub fn last_handed_off() -> Option<(u64, RuntimeReason)> {
    let seq = last_handed_off_seq();
    if seq == 0 {
        return None;
    }
    let code = LAST_HANDED_OFF_CODE.load(Ordering::Relaxed);
    let reason = RuntimeReason::ALL.get(usize::from(code)).copied()?;
    Some((seq, reason))
}

/// The service stage a `service-error` belongs to (T12).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Load,
    Subscribe,
    Play,
    Seek,
    Select,
    Unknown,
}

impl Stage {
    pub fn wire(self) -> &'static str {
        match self {
            Stage::Load => "load",
            Stage::Subscribe => "subscribe",
            Stage::Play => "play",
            Stage::Seek => "seek",
            Stage::Select => "select",
            Stage::Unknown => "unknown",
        }
    }
}

/// Project a codec spelling (ours or the service's) onto the closed class table.
/// The result is a `&'static str` token; the spelling itself is never stored or logged.
pub fn codec_class_token(codec: &str) -> &'static str {
    let upper = codec.trim().to_ascii_uppercase();
    if upper.contains("DTS:X") || upper.contains("DTS-X") {
        return "dts-x";
    }
    if upper.contains("DTS-HD") || upper.contains("DTSHD") {
        return "dts-hd";
    }
    match upper.as_str() {
        "DTS" | "DCA" => "dts",
        "TRUEHD" => "truehd",
        "AC3 PLUS" | "EC-3" | "EAC3" => "eac3",
        "AC3" => "ac3",
        "AAC" => "aac",
        "MP3" => "mp3",
        "FLAC" => "flac",
        "VORBIS" => "vorbis",
        "OPUS" => "opus",
        "PCM" => "pcm",
        _ => "other",
    }
}

/// Channel count → layout token, or `n` outside the table.
pub fn channels_token(channels: u32) -> &'static str {
    match channels {
        1 => "1.0",
        2 => "2.0",
        6 => "5.1",
        7 => "6.1",
        8 => "7.1",
        _ => "n",
    }
}

/// Container extension → closed token.
pub fn container_token(ext: &str) -> &'static str {
    match ext.trim().trim_start_matches('.').to_ascii_lowercase().as_str() {
        "mkv" => "mkv",
        "mp4" => "mp4",
        "m4v" => "m4v",
        _ => "other",
    }
}

/// Video codec → closed token.
pub fn video_token(codec: &str) -> &'static str {
    let upper = codec.trim().to_ascii_uppercase();
    match upper.as_str() {
        "H264" | "AVC" => "h264",
        "H265" | "HEVC" => "hevc",
        "AV1" => "av1",
        "VP9" => "vp9",
        _ => "other",
    }
}

/// A register/ladder refusal code: the hub's numeric code, or the `denied` marker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefusalCode {
    Code(i64),
    Denied,
}

/// `out=` basis for T15.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SoundOut {
    Earc,
    Optical,
    Tv,
    Unknown,
}

impl SoundOut {
    pub fn wire(self) -> &'static str {
        match self {
            SoundOut::Earc => "earc",
            SoundOut::Optical => "optical",
            SoundOut::Tv => "tv",
            SoundOut::Unknown => "unknown",
        }
    }
}

/// The indirect evidence T15 is allowed to state (plan v3): patch marker, DTS in the
/// set's EDID type, and the sound-output class. All booleans/tokens — nothing measured
/// about the bitstream itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExpectationBasis {
    pub patch: bool,
    pub edid_dts: bool,
    pub out: SoundOut,
}

/// One line of the closed vocabulary. Every field is an integer, a boolean, or a
/// closed-table enum — by construction no runtime string can be carried here.
#[derive(Clone, Debug, PartialEq)]
pub enum UriDiag {
    /// T1 — no attempt started.
    Declined { reason: GateReason },
    /// T2 — the attempt anchor.
    Open {
        attempt: u64,
        container: &'static str,
        video: &'static str,
        audio: u32,
        text: u32,
        resume_ms: Option<u64>,
    },
    /// T3 — one ladder rung's verdict.
    Register {
        attempt: u64,
        ok: bool,
        rung: &'static str,
        code: Option<RefusalCode>,
    },
    /// T4 — `step` is `create` or `place`; `src` is `WxH` as two integers.
    Window {
        attempt: u64,
        placed: bool,
        step: &'static str,
        src_w: u32,
        src_h: u32,
        rv: i32,
    },
    /// T5 — `ms` is load-reply latency where known.
    Load {
        attempt: u64,
        ok: bool,
        ms: Option<u64>,
        code: Option<RefusalCode>,
    },
    /// T6 — emitted by the mapping lane. `order` is the container→service index
    /// mapping (integers only, rendered `a>b` by the serializer); `dup` is a
    /// class/channels descriptor as token + count.
    Map {
        attempt: u64,
        ok: bool,
        tracks: u32,
        order: Option<Vec<i64>>,
        reason: Option<MapDecline>,
        dup: Option<(&'static str, u32)>,
    },
    /// T7 — one select's fate. `code` is the service's numeric code when it refused.
    Select {
        attempt: u64,
        outcome: SelectOutcome,
        kind: &'static str,
        index: i64,
        code: Option<i64>,
        reason: Option<SelectSkipReason>,
    },
    /// T8 — post-select proof: want vs got class/channels, and how it was learned.
    /// A descriptor is a closed class token plus a channel count; `None` renders
    /// `none` (the service never declared the track).
    Audio {
        attempt: u64,
        outcome: AudioOutcome,
        index: i64,
        want: Option<(&'static str, u32)>,
        got: Option<(&'static str, u32)>,
        via: &'static str,
    },
    /// T9 — subtitle acquisition (the subtitle lane emits this).
    Subtitle {
        attempt: u64,
        ok: bool,
        src: &'static str,
        fmt: &'static str,
        code: SubtitleCode,
        ms: u64,
    },
    /// T10 — `playing` measured against our `play`.
    Play {
        attempt: u64,
        outcome: PlayOutcome,
        ms: u64,
        pos_ms: Option<u64>,
    },
    /// T11 — a deferred-confirmation control. `discarded` is the epoch-evidence
    /// sample count for seeks; the unconfirmed tail is the verbatim TimedOut spelling.
    Control {
        attempt: u64,
        verb: &'static str,
        done: bool,
        target_ms: u64,
        got_ms: Option<u64>,
        ms: Option<u64>,
        discarded: Option<u64>,
        after_ms: Option<u64>,
    },
    /// T12 — a service error: code and stage only, never its text.
    ServiceError {
        attempt: u64,
        code: i64,
        stage: Stage,
    },
    /// T13 — the one-way handoff. `waited_ms` is the release-fence wait, `window` the
    /// window's fate (`released` / `quarantined` / `pending`).
    HandedOff {
        attempt: u64,
        reason: RuntimeReason,
        pos_ms: u64,
        waited_ms: u64,
        window: &'static str,
    },
    /// T14 — a clean close (user stop / end of stream).
    Released {
        attempt: u64,
        outcome: ReleasedOutcome,
        ms: u64,
    },
    /// T15 — expectation, not measurement. Emitted only immediately after a confirmed
    /// audio selection; there is no positive bitstream outcome anywhere in this enum.
    Expectation {
        attempt: u64,
        audio: &'static str,
        basis: ExpectationBasis,
    },
    /// D16 (debug builds only) — clock freeze/resume/rewind transitions.
    Clock {
        attempt: u64,
        outcome: ClockOutcome,
        pos_ms: u64,
        drift_ms: u64,
    },
    /// D17 (debug builds only) — periodic progress.
    Progress { attempt: u64, pos_ms: u64 },
    /// M1 — the attempt exceeded the 20-line pill cap; emitted once by `emit`.
    Truncated { attempt: u64, lines: u64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectOutcome {
    Sent,
    Skipped,
    Refused,
    Unconfirmed,
}

impl SelectOutcome {
    fn wire(self) -> &'static str {
        match self {
            SelectOutcome::Sent => "sent",
            SelectOutcome::Skipped => "skipped",
            SelectOutcome::Refused => "refused",
            SelectOutcome::Unconfirmed => "unconfirmed",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectSkipReason {
    AlreadySelected,
    SameDescriptor,
}

impl SelectSkipReason {
    fn wire(self) -> &'static str {
        match self {
            SelectSkipReason::AlreadySelected => "already-selected",
            SelectSkipReason::SameDescriptor => "same-descriptor",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioOutcome {
    Confirmed,
    Mismatch,
    Absent,
}

impl AudioOutcome {
    fn wire(self) -> &'static str {
        match self {
            AudioOutcome::Confirmed => "confirmed",
            AudioOutcome::Mismatch => "mismatch",
            AudioOutcome::Absent => "absent",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubtitleCode {
    Http(i64),
    Debug,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlayOutcome {
    Ok,
    Unsolicited,
    Unconfirmed,
}

impl PlayOutcome {
    fn wire(self) -> &'static str {
        match self {
            PlayOutcome::Ok => "ok",
            PlayOutcome::Unsolicited => "unsolicited",
            PlayOutcome::Unconfirmed => "unconfirmed",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReleasedOutcome {
    Ok,
    LingerExceeded,
    Quarantined,
}

impl ReleasedOutcome {
    fn wire(self) -> &'static str {
        match self {
            ReleasedOutcome::Ok => "ok",
            ReleasedOutcome::LingerExceeded => "linger-exceeded",
            ReleasedOutcome::Quarantined => "quarantined",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClockOutcome {
    Frozen,
    Resumed,
    Rewind,
}

impl ClockOutcome {
    fn wire(self) -> &'static str {
        match self {
            ClockOutcome::Frozen => "frozen",
            ClockOutcome::Resumed => "resumed",
            ClockOutcome::Rewind => "rewind",
        }
    }
}

/// Render a mapping permutation as the T6 `order=` value (`0>2,1>0,2>1`): the
/// serializer's own rendering of integer pairs — it can contain nothing but digits,
/// `>` and `,` by construction.
pub fn order_token(mapping: &[i64]) -> String {
    mapping
        .iter()
        .enumerate()
        .map(|(container, service)| format!("{container}>{service}"))
        .collect::<Vec<_>>()
        .join(",")
}

/// Pill admission verdict for one line (see [`UriDiag::emit`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Admit {
    Line,
    Truncated,
    Suppress,
}

impl UriDiag {
    /// Serialize to the one line. Total: every variant renders, no partial states.
    pub fn serialize(&self) -> String {
        match self {
            UriDiag::Declined { reason } => format!("uri: declined ({})", reason.wire()),
            UriDiag::Open {
                attempt,
                container,
                video,
                audio,
                text,
                resume_ms,
            } => {
                let mut line = format!(
                    "uri#{attempt}: open container={container} video={video} audio={audio} text={text}"
                );
                if let Some(resume) = resume_ms {
                    line.push_str(&format!(" resume={resume}"));
                }
                line
            }
            UriDiag::Register {
                attempt,
                ok,
                rung,
                code,
            } => {
                let mut line = format!(
                    "uri#{attempt}: register {} rung={rung}",
                    if *ok { "ok" } else { "refused" }
                );
                if let Some(code) = code {
                    line.push_str(&format!(" code={}", refusal_code_token(*code)));
                }
                line
            }
            UriDiag::Window {
                attempt,
                placed,
                step,
                src_w,
                src_h,
                rv,
            } => format!(
                "uri#{attempt}: window {} step={step} src={src_w}x{src_h} rv={rv}",
                if *placed { "placed" } else { "unconfirmed" }
            ),
            UriDiag::Load {
                attempt,
                ok,
                ms,
                code,
            } => {
                let mut line = format!(
                    "uri#{attempt}: load {}",
                    if *ok { "ok" } else { "refused" }
                );
                if let Some(ms) = ms {
                    line.push_str(&format!(" ms={ms}"));
                }
                if let Some(code) = code {
                    line.push_str(&format!(" code={}", refusal_code_token(*code)));
                }
                line
            }
            UriDiag::Map {
                attempt,
                ok,
                tracks,
                order,
                reason,
                dup,
            } => {
                let mut line = format!(
                    "uri#{attempt}: map {} tracks={tracks}",
                    if *ok { "ok" } else { "declined" }
                );
                if let Some(order) = order {
                    line.push_str(&format!(" order={}", order_token(order)));
                }
                if let Some(reason) = reason {
                    line.push_str(&format!(" reason={}", reason.wire()));
                }
                if let Some(dup) = dup {
                    line.push_str(&format!(" dup={}/{}", dup.0, channels_token(dup.1)));
                }
                line
            }
            UriDiag::Select {
                attempt,
                outcome,
                kind,
                index,
                code,
                reason,
            } => {
                let mut line = format!(
                    "uri#{attempt}: select {} kind={kind} index={index}",
                    outcome.wire()
                );
                if let Some(code) = code {
                    line.push_str(&format!(" code={code}"));
                }
                if let Some(reason) = reason {
                    line.push_str(&format!(" reason={}", reason.wire()));
                }
                line
            }
            UriDiag::Audio {
                attempt,
                outcome,
                index,
                want,
                got,
                via,
            } => format!(
                "uri#{attempt}: audio {} index={index} want={} got={} via={via}",
                outcome.wire(),
                descriptor_wire(*want),
                descriptor_wire(*got)
            ),
            UriDiag::Subtitle {
                attempt,
                ok,
                src,
                fmt,
                code,
                ms,
            } => {
                let code = match code {
                    SubtitleCode::Http(n) => format!("http{n}"),
                    SubtitleCode::Debug => "debug".to_owned(),
                };
                format!(
                    "uri#{attempt}: subtitle {} src={src} fmt={fmt} code={code} ms={ms}",
                    if *ok { "ok" } else { "refused" }
                )
            }
            UriDiag::Play {
                attempt,
                outcome,
                ms,
                pos_ms,
            } => {
                let pos = pos_ms.map_or_else(|| "none".to_owned(), |p| p.to_string());
                format!(
                    "uri#{attempt}: play {} ms={ms} pos={pos}",
                    outcome.wire()
                )
            }
            UriDiag::Control {
                attempt,
                verb,
                done,
                target_ms,
                got_ms,
                ms,
                discarded,
                after_ms,
            } => {
                if *done {
                    let got = got_ms.map_or_else(|| "none".to_owned(), |g| g.to_string());
                    let mut line =
                        format!("uri#{attempt}: control {verb} done target={target_ms} got={got}");
                    if let Some(ms) = ms {
                        line.push_str(&format!(" ms={ms}"));
                    }
                    if let Some(discarded) = discarded {
                        line.push_str(&format!(" discarded={discarded}"));
                    }
                    line
                } else {
                    let got = got_ms.map_or_else(|| "none".to_owned(), |g| g.to_string());
                    let mut line = format!(
                        "uri#{attempt}: control {verb} unconfirmed target={target_ms} got={got}"
                    );
                    if let Some(ms) = ms {
                        line.push_str(&format!(" ms={ms}"));
                    }
                    if let Some(discarded) = discarded {
                        line.push_str(&format!(" discarded={discarded}"));
                    }
                    line.push_str(&format!(
                        " after={}ms; refused (TimedOut)",
                        after_ms.unwrap_or(0)
                    ));
                    line
                }
            }
            UriDiag::ServiceError {
                attempt,
                code,
                stage,
            } => format!("uri#{attempt}: service-error code={code} stage={}", stage.wire()),
            UriDiag::HandedOff {
                attempt,
                reason,
                pos_ms,
                waited_ms,
                window,
            } => format!(
                "uri#{attempt}: handed off ({}) pos={pos_ms} waited={waited_ms} window={window}",
                reason.wire()
            ),
            UriDiag::Released {
                attempt,
                outcome,
                ms,
            } => format!("uri#{attempt}: released {} ms={ms}", outcome.wire()),
            UriDiag::Expectation { attempt, audio, basis } => format!(
                // edid is n until a measured EDID signal exists (diagnostics §5.2):
                // the serializer refuses to print y from an unmeasured claim.
                "uri#{attempt}: expectation audio={audio} basis=patch={},edid=n,out={}",
                if basis.patch { "y" } else { "n" },
                basis.out.wire()
            ),
            UriDiag::Clock {
                attempt,
                outcome,
                pos_ms,
                drift_ms,
            } => format!(
                "uri#{attempt}: clock {} pos={pos_ms} drift={drift_ms}",
                outcome.wire()
            ),
            UriDiag::Progress { attempt, pos_ms } => {
                format!("uri#{attempt}: progress pos={pos_ms}")
            }
            UriDiag::Truncated { attempt, lines } => {
                format!("uri#{attempt}: diag truncated lines={lines}")
            }
        }
    }

    /// Write the one line to the event log. This is the only `uri:` writer.
    /// Pill bookkeeping (diagnostics §3): at most 20 non-terminal lines per
    /// attempt, then one `diag truncated` line and suppression; terminals
    /// (T12/T13/T14/T1) always print; an identical T12 repeats is folded.
    pub fn emit(&self) {
        // The T13 latch (see `note_handed_off`): latched even if a pill rule were
        // to suppress the line, because the surface's need for the reason does
        // not depend on the log's admission of it.
        if let UriDiag::HandedOff { reason, .. } = self {
            note_handed_off(*reason);
        }
        match self.admit() {
            Admit::Line => nj_base::eventlog::log(&self.serialize()),
            Admit::Truncated => {
                nj_base::eventlog::log(
                    &UriDiag::Truncated {
                        attempt: self.attempt_of().unwrap_or(0),
                        lines: 20,
                    }
                    .serialize(),
                );
            }
            Admit::Suppress => {}
        }
    }

    fn attempt_of(&self) -> Option<u64> {
        match self {
            UriDiag::Declined { .. } => None,
            UriDiag::Open { attempt, .. }
            | UriDiag::Register { attempt, .. }
            | UriDiag::Window { attempt, .. }
            | UriDiag::Load { attempt, .. }
            | UriDiag::Map { attempt, .. }
            | UriDiag::Select { attempt, .. }
            | UriDiag::Audio { attempt, .. }
            | UriDiag::Subtitle { attempt, .. }
            | UriDiag::Play { attempt, .. }
            | UriDiag::Control { attempt, .. }
            | UriDiag::ServiceError { attempt, .. }
            | UriDiag::HandedOff { attempt, .. }
            | UriDiag::Released { attempt, .. }
            | UriDiag::Expectation { attempt, .. }
            | UriDiag::Clock { attempt, .. }
            | UriDiag::Progress { attempt, .. }
            | UriDiag::Truncated { attempt, .. } => Some(*attempt),
        }
    }

    fn admit(&self) -> Admit {
        use std::collections::HashMap;
        use std::sync::Mutex;
        static COUNTS: Mutex<Option<HashMap<u64, u32>>> = Mutex::new(None);
        static SERVICE_COUNTS: Mutex<Option<HashMap<(u64, i64, &'static str), u32>>> =
            Mutex::new(None);
        static TRUNCATED_SENT: Mutex<Option<std::collections::HashSet<u64>>> = Mutex::new(None);
        let terminal = matches!(
            self,
            UriDiag::Declined { .. }
                | UriDiag::ServiceError { .. }
                | UriDiag::HandedOff { .. }
                | UriDiag::Released { .. }
        );
        if let UriDiag::ServiceError {
            attempt,
            code,
            stage,
        } = self
        {
            let mut counts = SERVICE_COUNTS.lock().unwrap_or_else(|p| p.into_inner());
            let counts = counts.get_or_insert_with(HashMap::new);
            let seen = counts.entry((*attempt, *code, stage.wire())).or_insert(0);
            *seen = seen.saturating_add(1);
            if *seen > 1 {
                return Admit::Suppress;
            }
            return Admit::Line;
        }
        if terminal {
            return Admit::Line;
        }
        let Some(attempt) = self.attempt_of() else {
            return Admit::Line;
        };
        let mut counts = COUNTS.lock().unwrap_or_else(|p| p.into_inner());
        let counts = counts.get_or_insert_with(HashMap::new);
        let seen = counts.entry(attempt).or_insert(0);
        *seen = seen.saturating_add(1);
        if *seen <= 20 {
            return Admit::Line;
        }
        let mut sent = TRUNCATED_SENT.lock().unwrap_or_else(|p| p.into_inner());
        let sent = sent.get_or_insert_with(std::collections::HashSet::new);
        if sent.insert(attempt) {
            Admit::Truncated
        } else {
            Admit::Suppress
        }
    }
}

fn refusal_code_token(code: RefusalCode) -> String {
    match code {
        RefusalCode::Code(n) => n.to_string(),
        RefusalCode::Denied => "denied".to_owned(),
    }
}

/// A `class/channels` descriptor token for T8 (`want=`/`got=`), projected through the
/// closed tables. Owned by the serializer's module so call sites pass integers and
/// codec spellings, never a composed string.
pub fn descriptor_token(codec: &str, channels: u32) -> String {
    format!("{}/{}", codec_class_token(codec), channels_token(channels))
}

fn descriptor_wire(descriptor: Option<(&'static str, u32)>) -> String {
    match descriptor {
        Some((class, channels)) => format!("{class}/{}", channels_token(channels)),
        None => "none".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn every_line() -> Vec<UriDiag> {
        vec![
            UriDiag::Declined {
                reason: GateReason::DtsSupportUnknown,
            },
            UriDiag::Open {
                attempt: 3,
                container: "mkv",
                video: "hevc",
                audio: 3,
                text: 1,
                resume_ms: Some(51_000),
            },
            UriDiag::Open {
                attempt: 4,
                container: "mp4",
                video: "h264",
                audio: 0,
                text: 0,
                resume_ms: None,
            },
            UriDiag::Register {
                attempt: 3,
                ok: true,
                rung: "named",
                code: None,
            },
            UriDiag::Register {
                attempt: 3,
                ok: false,
                rung: "named",
                code: Some(RefusalCode::Code(-1027)),
            },
            UriDiag::Register {
                attempt: 3,
                ok: false,
                rung: "anon",
                code: Some(RefusalCode::Denied),
            },
            UriDiag::Window {
                attempt: 3,
                placed: true,
                step: "place",
                src_w: 1920,
                src_h: 1040,
                rv: 1,
            },
            UriDiag::Window {
                attempt: 3,
                placed: false,
                step: "create",
                src_w: 0,
                src_h: 0,
                rv: 0,
            },
            UriDiag::Load {
                attempt: 3,
                ok: true,
                ms: Some(812),
                code: None,
            },
            UriDiag::Load {
                attempt: 3,
                ok: false,
                ms: None,
                code: Some(RefusalCode::Code(104)),
            },
            UriDiag::Load {
                attempt: 3,
                ok: false,
                ms: Some(40),
                code: Some(RefusalCode::Denied),
            },
            UriDiag::Map {
                attempt: 3,
                ok: true,
                tracks: 3,
                order: Some(vec![2, 0, 1]),
                reason: None,
                dup: None,
            },
            UriDiag::Map {
                attempt: 3,
                ok: false,
                tracks: 2,
                order: None,
                reason: Some(MapDecline::Ambiguous),
                dup: Some(("aac", 6)),
            },
            UriDiag::Select {
                attempt: 3,
                outcome: SelectOutcome::Sent,
                kind: "audio",
                index: 2,
                code: None,
                reason: None,
            },
            UriDiag::Select {
                attempt: 3,
                outcome: SelectOutcome::Skipped,
                kind: "audio",
                index: 0,
                code: None,
                reason: Some(SelectSkipReason::AlreadySelected),
            },
            UriDiag::Select {
                attempt: 3,
                outcome: SelectOutcome::Refused,
                kind: "audio",
                index: 1,
                code: Some(200),
                reason: None,
            },
            UriDiag::Select {
                attempt: 3,
                outcome: SelectOutcome::Unconfirmed,
                kind: "audio",
                index: 1,
                code: None,
                reason: None,
            },
            UriDiag::Audio {
                attempt: 3,
                outcome: AudioOutcome::Confirmed,
                index: 2,
                want: Some(("dts", 6)),
                got: Some(("dts", 6)),
                via: "audioinfo",
            },
            UriDiag::Audio {
                attempt: 3,
                outcome: AudioOutcome::Mismatch,
                index: 1,
                want: Some(("dts", 6)),
                got: Some(("ac3", 6)),
                via: "trackselected",
            },
            UriDiag::Audio {
                attempt: 3,
                outcome: AudioOutcome::Absent,
                index: 0,
                want: None,
                got: None,
                via: "audioinfo",
            },
            UriDiag::Subtitle {
                attempt: 3,
                ok: false,
                src: "server",
                fmt: "ass",
                code: SubtitleCode::Http(404),
                ms: 320,
            },
            UriDiag::Subtitle {
                attempt: 3,
                ok: true,
                src: "server",
                fmt: "srt",
                code: SubtitleCode::Http(200),
                ms: 41,
            },
            UriDiag::Play {
                attempt: 3,
                outcome: PlayOutcome::Ok,
                ms: 640,
                pos_ms: Some(51_200),
            },
            UriDiag::Play {
                attempt: 3,
                outcome: PlayOutcome::Unsolicited,
                ms: 0,
                pos_ms: None,
            },
            UriDiag::Play {
                attempt: 3,
                outcome: PlayOutcome::Unconfirmed,
                ms: 10_000,
                pos_ms: None,
            },
            UriDiag::Control {
                attempt: 3,
                verb: "seek",
                done: true,
                target_ms: 71_200,
                got_ms: Some(71_300),
                ms: None,
                discarded: Some(2),
                after_ms: None,
            },
            UriDiag::Control {
                attempt: 3,
                verb: "seek",
                done: false,
                target_ms: 71_200,
                got_ms: None,
                ms: None,
                discarded: Some(2),
                after_ms: Some(15_000),
            },
            UriDiag::Control {
                attempt: 3,
                verb: "pause",
                done: true,
                target_ms: 44_000,
                got_ms: Some(44_000),
                ms: None,
                discarded: None,
                after_ms: None,
            },
            UriDiag::ServiceError {
                attempt: 3,
                code: 104,
                stage: Stage::Load,
            },
            UriDiag::HandedOff {
                attempt: 3,
                reason: RuntimeReason::LoadTimeout,
                pos_ms: 51_000,
                waited_ms: 15_400,
                window: "released",
            },
            UriDiag::Released {
                attempt: 3,
                outcome: ReleasedOutcome::Ok,
                ms: 312,
            },
            UriDiag::Released {
                attempt: 3,
                outcome: ReleasedOutcome::Quarantined,
                ms: 10_000,
            },
            UriDiag::Expectation {
                attempt: 3,
                audio: "dts-hd",
                basis: ExpectationBasis {
                    patch: true,
                    edid_dts: true,
                    out: SoundOut::Earc,
                },
            },
            UriDiag::Expectation {
                attempt: 3,
                audio: "none",
                basis: ExpectationBasis {
                    patch: false,
                    edid_dts: false,
                    out: SoundOut::Unknown,
                },
            },
            UriDiag::Clock {
                attempt: 3,
                outcome: ClockOutcome::Frozen,
                pos_ms: 51_000,
                drift_ms: 2_100,
            },
            UriDiag::Progress {
                attempt: 3,
                pos_ms: 61_000,
            },
        ]
    }

    #[test]
    fn every_template_and_outcome_serializes_to_its_stable_form() {
        let lines: Vec<String> = every_line().iter().map(UriDiag::serialize).collect();
        let expected = [
            "uri: declined (dts-support-unknown)",
            "uri#3: open container=mkv video=hevc audio=3 text=1 resume=51000",
            "uri#4: open container=mp4 video=h264 audio=0 text=0",
            "uri#3: register ok rung=named",
            "uri#3: register refused rung=named code=-1027",
            "uri#3: register refused rung=anon code=denied",
            "uri#3: window placed step=place src=1920x1040 rv=1",
            "uri#3: window unconfirmed step=create src=0x0 rv=0",
            "uri#3: load ok ms=812",
            "uri#3: load refused code=104",
            "uri#3: load refused ms=40 code=denied",
            "uri#3: map ok tracks=3 order=0>2,1>0,2>1",
            "uri#3: map declined tracks=2 reason=ambiguous dup=aac/5.1",
            "uri#3: select sent kind=audio index=2",
            "uri#3: select skipped kind=audio index=0 reason=already-selected",
            "uri#3: select refused kind=audio index=1 code=200",
            "uri#3: select unconfirmed kind=audio index=1",
            "uri#3: audio confirmed index=2 want=dts/5.1 got=dts/5.1 via=audioinfo",
            "uri#3: audio mismatch index=1 want=dts/5.1 got=ac3/5.1 via=trackselected",
            "uri#3: audio absent index=0 want=none got=none via=audioinfo",
            "uri#3: subtitle refused src=server fmt=ass code=http404 ms=320",
            "uri#3: subtitle ok src=server fmt=srt code=http200 ms=41",
            "uri#3: play ok ms=640 pos=51200",
            "uri#3: play unsolicited ms=0 pos=none",
            "uri#3: play unconfirmed ms=10000 pos=none",
            "uri#3: control seek done target=71200 got=71300 discarded=2",
            "uri#3: control seek unconfirmed target=71200 got=none discarded=2 after=15000ms; refused (TimedOut)",
            "uri#3: control pause done target=44000 got=44000",
            "uri#3: service-error code=104 stage=load",
            "uri#3: handed off (load-timeout) pos=51000 waited=15400 window=released",
            "uri#3: released ok ms=312",
            "uri#3: released quarantined ms=10000",
            "uri#3: expectation audio=dts-hd basis=patch=y,edid=n,out=earc",
            "uri#3: expectation audio=none basis=patch=n,edid=n,out=unknown",
            "uri#3: clock frozen pos=51000 drift=2100",
            "uri#3: progress pos=61000",
        ];
        assert_eq!(lines.len(), expected.len());
        for (line, want) in lines.iter().zip(expected) {
            assert_eq!(line, want);
        }
        // The unconfirmed control keeps its verbatim TimedOut tail even though the
        // closed grammar otherwise tokenizes everything.
        assert!(lines[26].ends_with("after=15000ms; refused (TimedOut)"));
    }

    #[test]
    fn no_line_can_carry_a_secret_or_a_free_string() {
        for line in every_line().iter().map(UriDiag::serialize) {
            let lower = line.to_ascii_lowercase();
            for forbidden in ["://", "apikey", "api_key", "token", "authorization", "password", "secret"] {
                assert!(!lower.contains(forbidden), "{forbidden:?} in {line:?}");
            }
            // There is deliberately no positive bitstream outcome in the vocabulary.
            for forbidden in ["bitstream ok", "bitstream confirmed", "bitstreamok"] {
                assert!(!lower.contains(forbidden), "{forbidden:?} in {line:?}");
            }
        }
        // Hostile input path: a service error whose text embeds a URL and token. The
        // caller extracts only the numeric code (protocol::decode already scrubs; the
        // serializer could not carry the text even if handed it).
        let hostile = "http://10.0.0.5:8096/Videos/x/stream.mkv?ApiKey=SEGRETO fail";
        let code: i64 = hostile
            .split("ApiKey=")
            .nth(1)
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .len() as i64;
        let line = UriDiag::ServiceError {
            attempt: 9,
            code,
            stage: Stage::Select,
        }
        .serialize();
        assert_eq!(line, "uri#9: service-error code=7 stage=select");
        assert!(!line.contains("SEGRETO") && !line.contains("://"));
    }

    #[test]
    fn projections_land_on_closed_tables() {
        assert_eq!(codec_class_token("DTS"), "dts");
        assert_eq!(codec_class_token("dca"), "dts");
        assert_eq!(codec_class_token("DTS-HD MA"), "dts-hd");
        assert_eq!(codec_class_token("DTS:X"), "dts-x");
        assert_eq!(codec_class_token("AC3 PLUS"), "eac3");
        assert_eq!(codec_class_token("ec-3"), "eac3");
        assert_eq!(codec_class_token("truehd"), "truehd");
        assert_eq!(codec_class_token("http://evil/x?ApiKey=SEGRETO"), "other");
        assert_eq!(channels_token(6), "5.1");
        assert_eq!(channels_token(3), "n");
        assert_eq!(container_token(".MKV"), "mkv");
        assert_eq!(container_token("avi"), "other");
        assert_eq!(video_token("HEVC"), "hevc");
        assert_eq!(descriptor_token("DTS", 6), "dts/5.1");
        assert_eq!(order_token(&[]), "");
    }

    #[test]
    fn attempt_numbers_are_monotonic_from_one() {
        let a = next_attempt();
        let b = next_attempt();
        assert!(a >= 1 && b > a, "{a} then {b}");
    }

    #[test]
    fn handoff_reasons_map_onto_the_closed_table() {
        assert_eq!(handoff_reason("load-timeout"), RuntimeReason::LoadTimeout);
        assert_eq!(handoff_reason("track-select-mismatch"), RuntimeReason::AudioMismatch);
        assert_eq!(handoff_reason("anything-else"), RuntimeReason::ServiceError);
        assert_eq!(
            handoff_reason("subtitle-unobtainable"),
            RuntimeReason::SubtitleUnobtainable,
            "the sidecar handoff is stop-shaped and carries no T13, so its token is the Info line"
        );
        assert_eq!(
            handoff_reason("service-failed"),
            RuntimeReason::ServiceError,
            "a post-registration service failure is not a registration refusal"
        );
        // A track-map decline names its real reason on every string-shaped
        // path (defect E): the precise tokens and the bare T6 tokens alike.
        assert_eq!(handoff_reason("map-ambiguous"), RuntimeReason::MapAmbiguous);
        assert_eq!(handoff_reason("map-count-mismatch"), RuntimeReason::MapCountMismatch);
        assert_eq!(handoff_reason("map-no-match"), RuntimeReason::MapNoMatch);
        assert_eq!(handoff_reason("ambiguous"), RuntimeReason::MapAmbiguous);
        assert_eq!(handoff_reason("count-mismatch"), RuntimeReason::MapCountMismatch);
        assert_eq!(handoff_reason("no-match"), RuntimeReason::MapNoMatch);
    }
    /// Grammar shapes, mirrored from `ci/uri-log-grammar.txt` (the executable
    /// source of truth): verb after the attempt prefix, then fields in order.
    fn shape_matches(id: &str, line: &str) -> bool {
        fn keys_in_order(line: &str, keys: &[&str]) -> bool {
            let mut from = 0usize;
            for key in keys {
                match line[from..].find(key) {
                    Some(at) => from += at + key.len(),
                    None => return false,
                }
            }
            true
        }
        fn body<'a>(line: &'a str) -> Option<&'a str> {
            let rest = line.strip_prefix("uri#")?;
            let digits = rest.chars().take_while(|c| c.is_ascii_digit()).count();
            if digits == 0 {
                return None;
            }
            rest[digits..].strip_prefix(": ")
        }
        if id == "T1" {
            return line.starts_with("uri: declined (")
                && [
                    "not-opted-in",
                    "not-direct-play",
                    "container",
                    "rate",
                    "enhancement",
                    "dolby-vision",
                    "firmware-unproven",
                    "binding-unavailable",
                    "origin-untrusted",
                    "pipeline-drops-dts",
                    "dts-support-unknown",
                    "video-codec",
                ]
                .iter()
                .any(|reason| line.ends_with(&format!("{reason})")));
        }
        let Some(body) = body(line) else {
            return false;
        };
        let (verb, keys): (&str, &[&str]) = match id {
            "T2" => ("open", &["container=", "video=", "audio=", "text="]),
            "T3" => ("register", &["rung="]),
            "T4" => ("window", &["step=", "src=", "rv="]),
            "T5" => ("load", &[]),
            "T6" => ("map", &["tracks="]),
            "T7" => ("select", &["kind=", "index="]),
            "T8" => ("audio", &["index=", "want=", "got=", "via="]),
            "T9" => ("subtitle", &["src=", "fmt=", "code=", "ms="]),
            "T10" => ("play", &["ms=", "pos="]),
            "T11" => ("control", &["target=", "got="]),
            "T12" => ("service-error", &["code=", "stage="]),
            "T13" => ("handed off (", &["pos=", "waited=", "window="]),
            "T14" => ("released", &["ms="]),
            "T15" => ("expectation", &["audio=", "basis="]),
            "D16" => ("clock", &["pos=", "drift="]),
            "D17" => ("progress", &["pos="]),
            "M1" => ("diag truncated", &["lines="]),
            _ => return false,
        };
        body.starts_with(verb) && keys_in_order(body, keys)
    }

    #[test]
    fn uri_diag_serialization_matches_grammar() {
        let grammar = include_str!("../../../../../ci/uri-log-grammar.txt");
        for id in [
            "T1", "T2", "T3", "T4", "T5", "T6", "T7", "T8", "T9", "T10", "T11", "T12", "T13",
            "T14", "T15", "D16", "D17", "M1", "M2",
        ] {
            assert!(
                grammar.lines().any(|l| l.starts_with(id) && l.as_bytes().get(id.len()) == Some(&b'\t')),
                "grammar entry {id} missing"
            );
        }
        let ids = [
            "T1", "T2", "T2", "T3", "T3", "T3", "T4", "T4", "T5", "T5", "T5", "T6", "T6", "T7",
            "T7", "T7", "T7", "T8", "T8", "T8", "T9", "T9", "T10", "T10", "T10", "T11", "T11",
            "T11", "T12", "T13", "T14", "T14", "T15", "T15", "D16", "D17",
        ];
        let corpus = every_line();
        assert_eq!(corpus.len(), ids.len());
        for (diag, want_id) in corpus.iter().zip(ids) {
            let line = diag.serialize();
            assert!(shape_matches(want_id, &line), "{want_id}: {line}");
            for other in ["T1", "T2", "T3", "T4", "T5", "T6", "T7", "T8", "T9", "T10", "T11", "T12", "T13", "T14", "T15", "D16", "D17"] {
                if other != want_id {
                    assert!(!shape_matches(other, &line), "{line} also matches {other}");
                }
            }
        }
    }

    #[test]
    fn no_uri_field_can_carry_a_runtime_string() {
        let source = include_str!("diag.rs");
        let start = source
            .find("pub enum UriDiag {")
            .expect("UriDiag enum present");
        let rest = &source[start..];
        let end = rest.find("\n}\n").expect("enum closes");
        for line in rest[..end].lines() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("//") {
                continue;
            }
            assert!(
                !trimmed.contains("String"),
                "UriDiag may not carry a runtime String field: {line}"
            );
        }
    }

    #[test]
    fn uri_diag_hostile_service_error() {
        // The hostile payload really flows through the decoder into the serializer:
        // only the numeric code survives; the text (URL + token + header) cannot.
        let hostile = r#"{"error":{"errorCode":200,"errorText":"http://10.0.0.5:8096/Videos/x/stream.mkv?ApiKey=SEGRETO Authorization: Bearer abc"}}"#;
        let decoded = super::super::protocol::decode(hostile);
        let line = UriDiag::ServiceError {
            attempt: 9,
            code: decoded.error_code.unwrap_or(-1),
            stage: Stage::Select,
        }
        .serialize();
        assert_eq!(line, "uri#9: service-error code=200 stage=select");
        assert!(shape_matches("T12", &line));
        let lower = line.to_ascii_lowercase();
        for forbidden in ["segreto", "://", "apikey", "authorization", "bearer"] {
            assert!(!lower.contains(forbidden), "{forbidden} in {line}");
        }
    }

    #[test]
    fn uri_pill_truncation_keeps_terminals() {
        let mut lines = 0;
        let mut truncated = 0;
        let mut suppressed = 0;
        for _ in 0..25 {
            let progress = UriDiag::Progress {
                attempt: 910,
                pos_ms: 1,
            };
            match progress.admit() {
                Admit::Line => lines += 1,
                Admit::Truncated => truncated += 1,
                Admit::Suppress => suppressed += 1,
            }
        }
        assert_eq!((lines, truncated, suppressed), (20, 1, 4));
        // Terminals still print after the cap.
        assert_eq!(
            UriDiag::HandedOff {
                attempt: 910,
                reason: RuntimeReason::Network,
                pos_ms: 0,
                waited_ms: 1,
                window: "released",
            }
            .admit(),
            Admit::Line
        );
    }

    #[test]
    fn uri_pill_dedup() {
        let err = UriDiag::ServiceError {
            attempt: 911,
            code: 104,
            stage: Stage::Load,
        };
        assert_eq!(err.admit(), Admit::Line);
        assert_eq!(err.admit(), Admit::Suppress, "identical repeats fold away");
        assert_eq!(err.admit(), Admit::Suppress);
    }

    #[test]
    fn edid_n_until_measured() {
        let line = UriDiag::Expectation {
            attempt: 5,
            audio: "dts",
            basis: ExpectationBasis {
                patch: true,
                edid_dts: true,
                out: SoundOut::Earc,
            },
        }
        .serialize();
        assert!(line.contains("edid=n"), "unmeasured EDID claims never print y: {line}");
        assert!(!line.contains("edid=y"));
    }

    #[test]
    fn t1_accepts_only_gate_reasons_and_t13_only_runtime() {
        // Type-level: Declined takes GateReason, HandedOff takes RuntimeReason —
        // this test pins the wire forms of one token from each disjoint table.
        let gate = UriDiag::Declined {
            reason: GateReason::VideoCodec,
        }
        .serialize();
        assert_eq!(gate, "uri: declined (video-codec)");
        assert!(shape_matches("T1", &gate));
        let runtime = UriDiag::HandedOff {
            attempt: 2,
            reason: RuntimeReason::LoadTimeout,
            pos_ms: 0,
            waited_ms: 15_000,
            window: "released",
        }
        .serialize();
        assert!(shape_matches("T13", &runtime));
        assert!(!shape_matches("T1", &runtime));
    }

    #[test]
    fn runtime_reason_table_is_complete_and_round_trips() {
        // Sixteen is the closed T13 table as built; a seventeenth variant must
        // grow this count, `ALL`, `index` and the surface phrase table together.
        assert_eq!(RuntimeReason::ALL.len(), 16);
        let mut wires: Vec<&str> = Vec::new();
        for reason in RuntimeReason::ALL {
            assert_eq!(
                RuntimeReason::ALL[usize::from(reason.index())],
                reason,
                "index must address ALL: {reason:?}"
            );
            assert_eq!(
                RuntimeReason::from_wire(reason.wire()),
                Some(reason),
                "wire must round-trip: {reason:?}"
            );
            wires.push(reason.wire());
        }
        wires.sort_unstable();
        wires.dedup();
        assert_eq!(wires.len(), 16, "every wire token is distinct: {wires:?}");
        assert_eq!(RuntimeReason::from_wire("no-such-reason"), None);
    }

    #[test]
    fn handed_off_latch_records_the_last_reason_with_a_fresh_sequence() {
        let _g = nj_base::testlock::serial();
        let before = last_handed_off_seq();
        note_handed_off(RuntimeReason::MapAmbiguous);
        assert_eq!(
            last_handed_off(),
            Some((before + 1, RuntimeReason::MapAmbiguous)),
            "the latch the pump copies in the handoff frame"
        );
        assert_eq!(last_handed_off_seq(), before + 1);
    }
}
