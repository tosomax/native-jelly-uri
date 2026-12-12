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

use std::sync::atomic::{AtomicU64, Ordering};

/// The next attempt number: monotonic in the process, from 1.
static NEXT_ATTEMPT: AtomicU64 = AtomicU64::new(0);

/// Allocate the next attempt number (`uri#N`).
pub fn next_attempt() -> u64 {
    NEXT_ATTEMPT.fetch_add(1, Ordering::Relaxed) + 1
}

/// The closed reason table (T1 gate reasons and T13 runtime reasons share it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    // Gates.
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
    // Runtime.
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

impl Reason {
    pub fn wire(self) -> &'static str {
        match self {
            Reason::NotOptedIn => "not-opted-in",
            Reason::NotDirectPlay => "not-direct-play",
            Reason::Container => "container",
            Reason::Rate => "rate",
            Reason::Enhancement => "enhancement",
            Reason::DolbyVision => "dolby-vision",
            Reason::FirmwareUnproven => "firmware-unproven",
            Reason::BindingUnavailable => "binding-unavailable",
            Reason::OriginUntrusted => "origin-untrusted",
            Reason::PipelineDropsDts => "pipeline-drops-dts",
            Reason::DtsSupportUnknown => "dts-support-unknown",
            Reason::VideoCodec => "video-codec",
            Reason::RegisterRefused => "register-refused",
            Reason::WindowUnconfirmed => "window-unconfirmed",
            Reason::LoadRefused => "load-refused",
            Reason::MapAmbiguous => "map-ambiguous",
            Reason::MapCountMismatch => "map-count-mismatch",
            Reason::MapNoMatch => "map-no-match",
            Reason::SelectRefused => "select-refused",
            Reason::AudioMismatch => "audio-mismatch",
            Reason::SubtitleUnobtainable => "subtitle-unobtainable",
            Reason::PlayTimeout => "play-timeout",
            Reason::LoadTimeout => "load-timeout",
            Reason::SeekTimeout => "seek-timeout",
            Reason::ServiceError => "service-error",
            Reason::Network => "network",
            Reason::AuthExpired => "auth-expired",
            Reason::ClockLost => "clock-lost",
        }
    }
}

/// Map a session-internal failure reason (our own static strings) onto the closed table.
pub fn handoff_reason(reason: &str) -> Reason {
    match reason {
        "load-timeout" => Reason::LoadTimeout,
        "seek-timeout" => Reason::SeekTimeout,
        "play-timeout" => Reason::PlayTimeout,
        "register-timeout" | "service-failed" => Reason::RegisterRefused,
        "track-select-refused" | "track-select-timeout" => Reason::SelectRefused,
        "track-select-mismatch" => Reason::AudioMismatch,
        "load-refused" => Reason::LoadRefused,
        "window-unconfirmed" => Reason::WindowUnconfirmed,
        "clock-lost" => Reason::ClockLost,
        _ => Reason::ServiceError,
    }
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
    Declined { reason: Reason },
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
        reason: Option<Reason>,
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
        reason: Reason,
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
                discarded,
                after_ms,
            } => {
                if *done {
                    let got = got_ms.map_or_else(|| "none".to_owned(), |g| g.to_string());
                    let mut line =
                        format!("uri#{attempt}: control {verb} done target={target_ms} got={got}");
                    if let Some(discarded) = discarded {
                        line.push_str(&format!(" discarded={discarded}"));
                    }
                    line
                } else {
                    let got = got_ms.map_or_else(|| "none".to_owned(), |g| g.to_string());
                    let mut line = format!(
                        "uri#{attempt}: control {verb} unconfirmed target={target_ms} got={got}"
                    );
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
                "uri#{attempt}: expectation audio={audio} basis=patch={},edid={},out={}",
                if basis.patch { "y" } else { "n" },
                if basis.edid_dts { "y" } else { "n" },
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
        }
    }

    /// Write the one line to the event log. This is the only `uri:` writer.
    pub fn emit(&self) {
        nj_base::eventlog::log(&self.serialize());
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
                reason: Reason::MapAmbiguous,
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
                reason: Some(Reason::MapAmbiguous),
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
                discarded: Some(2),
                after_ms: None,
            },
            UriDiag::Control {
                attempt: 3,
                verb: "seek",
                done: false,
                target_ms: 71_200,
                got_ms: None,
                discarded: Some(2),
                after_ms: Some(15_000),
            },
            UriDiag::Control {
                attempt: 3,
                verb: "pause",
                done: true,
                target_ms: 44_000,
                got_ms: Some(44_000),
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
                reason: Reason::LoadTimeout,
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
            "uri: declined (map-ambiguous)",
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
            "uri#3: map declined tracks=2 reason=map-ambiguous dup=aac/5.1",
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
            "uri#3: expectation audio=dts-hd basis=patch=y,edid=y,out=earc",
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
        assert_eq!(handoff_reason("load-timeout"), Reason::LoadTimeout);
        assert_eq!(handoff_reason("track-select-mismatch"), Reason::AudioMismatch);
        assert_eq!(handoff_reason("anything-else"), Reason::ServiceError);
    }
}
