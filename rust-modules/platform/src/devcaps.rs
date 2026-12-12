//! What this television can DECODE — the device's own codec table, read once at boot.
//!
//! # Why the app asks the device instead of knowing
//!
//! The capability profile used to be a set of constants describing the author's television: HEVC
//! yes, 4K yes, AAC/AC3/EAC3 yes. Every one of those claims is true on the 49SM9000PLA and was
//! asserted to every server as if it were true of webOS. That is the bug class issue #22 named
//! and `docs/plex-pass-audit.md` enumerates — **a claim true on the development environment,
//! asserted as universal** — and the decode-capability assertion was its last standing member
//! (the audit's closing section): a webOS set whose SoC lacks HEVC would be offered, and would
//! direct-play, streams it cannot decode, and nothing here could catch it because the only
//! device this project owns decodes everything the constants claimed.
//!
//! # Where it comes from
//!
//! `/etc/umediaserver/device_codec_capability_config.json` — published by the platform for its
//! own media stack, verified present on the dev set (webOS 4.5): per-codec rows with max
//! width/height/framerate/bitrate for video, channel counts for audio. Read once at boot, the
//! same shape as `webos::probe` (one file read, can never fail the boot, loud line either way).
//!
//! Two facts about the table shape the parse:
//!
//! * **Duplicate names are one codec.** The dev set lists BOTH `"H.265"` (4096x2304@120) and
//!   `"HEVC"` (4096x2176@60) — same decoder, two rows, different numbers. Rows naming the same
//!   codec are merged by MIN on every axis we consume, because over-claiming is the exact
//!   failure mode this module exists to end.
//! * **It cannot express bit depth.** No row carries one, so the profile's `bitDepth=10` claim
//!   stays the constant it always was (see `plex/transcoder.rs::profile_for`) — the table can
//!   neither confirm nor deny it.
//!
//! Parsed with serde_json (already a dependency of the plex layer) rather than `webos.rs`'s
//! hand scanner: this file is nested arrays of objects, not a flat string map. Any parse
//! failure — or a shape we misread — lands on [`Caps::assumed`], never on a refused boot.
//!
//! # The fallback is the old behavior, verbatim
//!
//! When the file is unreadable or unparseable, [`Caps::assumed`] restores EXACTLY the constants
//! that shipped before this module existed — the 49SM9000PLA values, the only set ever measured
//! before this module. Misreading the table must degrade to yesterday's behavior, not invent a
//! weaker television: the issue-#22 lesson cuts both ways, and a client that suddenly transcodes
//! everything on a healthy 4K panel is as wrong as one that direct-plays HEVC to a SoC without it.
use std::borrow::Cow;
use std::sync::OnceLock;

pub mod dv;
pub mod hdr;
pub mod volume;
pub mod sound_output;

/// The AUDIO codec set the buffer-feed PIPELINE decodes. This is the software half of a
/// two-sided test — what our demuxer/payload path can feed, before asking whether this
/// particular SoC can decode it. The live set is [`Caps::audio`] (this list ∩ the device's own
/// codec table), and the ONE-definition rule lives with it: the Normal routing uses
/// `plex::is_dp_audio_track` for membership and channel bounds, shared with the device profile.
/// Forced mode instead uses the implemented software feed formats and its separate profile,
/// without conservative device bounds.
///
/// Defined here, not in `plex`, because this module is the one that intersects it with the
/// device's own table and `plex` sits above the platform layer; `plex` re-exports it
/// (`plex::DP_AUDIO_CODECS`) for the profile string and route's plan.
pub const DP_AUDIO_CODECS: &str = "aac,ac3,eac3,dts";

/// The AUDIO codecs the app decodes itself and feeds the pipeline as AC-3 (`ff_audio_convert.rs`):
/// lossless and raw formats no webOS decoder takes. A track in one of these direct-plays instead
/// of making the server convert its audio, when the bundled converter loaded
/// ([`Caps::audio_converter`]) and the set decodes AC-3. Names are FFmpeg's, which Jellyfin's
/// `MediaStream.Codec` repeats. Opus is not here: it has its own staged native feed.
pub const CONVERTED_AUDIO_CODECS: &str =
    "truehd,mlp,flac,alac,vorbis,pcm_s16le,pcm_s16be,pcm_s24le,pcm_s24be,pcm_s32le,pcm_bluray,pcm_dvd";

/// The widest source the converter takes: 7.1, folded into AC-3's 5.1.
pub const CONVERTED_AUDIO_MAX_CHANNELS: u32 = 8;

/// The widest DTS core: 5.1. The demuxer feeds every DTS stream as its core
/// (`ff::dts_core_packet`), dropping the DTS-HD extension substream, so a DTS-HD MA
/// 7.1 track reaches the decoder at this width. A 6.1 DTS-ES core's extra channel
/// rides inside the core frame, which a 5.1 decoder plays as 5.1 by the format's design.
pub const DTS_CORE_MAX_CHANNELS: u32 = 6;

/// The widest DTS source a stream can declare: DTS-HD MA 7.1.
pub const DTS_SOURCE_MAX_CHANNELS: u32 = 8;

/// The width the decoder is fed for a `codec` stream declaring `channels`: DTS as its core
/// ([`DTS_CORE_MAX_CHANNELS`]), everything else as declared. An unknown width (0) stays unknown.
pub fn fed_audio_channels(codec: &str, channels: i64) -> i64 {
    if audio_codec_id(codec) == "dts" { channels.min(i64::from(DTS_CORE_MAX_CHANNELS)) } else { channels }
}

/// The channel ceiling to advertise to a server for `codec`, given the decoder's own ceiling
/// `max`: a DTS decoder that takes a full core takes any DTS source, since only its core is fed.
pub fn source_channel_ceiling(codec: &str, max: u32) -> u32 {
    if audio_codec_id(codec) == "dts" && max >= DTS_CORE_MAX_CHANNELS { DTS_SOURCE_MAX_CHANNELS } else { max }
}

/// Whether the bundled converter is usable on this run: set once by `ff::boot` after the FFmpeg
/// ABI check and an AC-3 encoder was found. Folded into every attempt's snapshot by
/// [`effective_caps`]; the boot snapshot [`caps`] itself is written before FFmpeg loads.
static AUDIO_CONVERTER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Record whether the audio converter is usable (`ff::boot`).
pub fn set_audio_converter(available: bool) {
    AUDIO_CONVERTER.store(available, std::sync::atomic::Ordering::Relaxed);
}

/// The owner's DTS passthrough setting, restored at boot and written when it changes. Folded into
/// an attempt's snapshot by [`effective_caps`] only while the set reports a receiver output
/// ([`sound_output`]).
static DTS_PASSTHROUGH: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The DTS passthrough setting as last recorded.
pub fn dts_passthrough() -> bool {
    DTS_PASSTHROUGH.load(std::sync::atomic::Ordering::Relaxed)
}

/// Record the DTS passthrough setting, and when it is on, ask where the sound goes.
pub fn set_dts_passthrough(on: bool) {
    DTS_PASSTHROUGH.store(on, std::sync::atomic::Ordering::Relaxed);
    if on {
        sound_output::refresh();
    }
}

/// The owner's TrueHD passthrough setting, kept like [`DTS_PASSTHROUGH`] and folded into an
/// attempt's snapshot under the same receiver-output rule.
static TRUEHD_PASSTHROUGH: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The TrueHD passthrough setting as last recorded.
pub fn truehd_passthrough() -> bool {
    TRUEHD_PASSTHROUGH.load(std::sync::atomic::Ordering::Relaxed)
}

/// Record the TrueHD passthrough setting, and when it is on, ask where the sound goes.
pub fn set_truehd_passthrough(on: bool) {
    TRUEHD_PASSTHROUGH.store(on, std::sync::atomic::Ordering::Relaxed);
    if on {
        sound_output::refresh();
    }
}

/// The widest DTS track passthrough admits: a DTS-HD MA or DTS:X 7.1 track, whose 5.1 core is what
/// reaches the receiver (`ff::dts_core_packet`).
pub const DTS_PASSTHROUGH_MAX_CHANNELS: u32 = 8;

const CAPS_TABLE: &str = "/etc/umediaserver/device_codec_capability_config.json";

/// Which first picture a set's Dolby Vision splitter (`libgstdvsplitter.so`, built only when a Load
/// carries a `DolbyHdrInfo` node) takes after its init or a flush. Read by the player at a landing
/// (`route::dv_first_picture`, through the attempt's caps), never by the planner or a server profile.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DvFirstPicture {
    /// Any HEVC random access point, a CRA or a BLA included: the default, what [`Caps::assumed`]
    /// and a table read promise. Only a firmware row ([`apply_dv_first_picture`]) takes it away.
    #[default]
    AnyIrap,
    /// Only an IDR (NAL type 19 or 20): every other picture is skipped until one arrives, so a
    /// landing on a CRA after a seek or on a fresh pipeline never produces a picture.
    IdrOnly,
}

/// Firmware families whose Dolby Vision splitter takes only an HEVC IDR first, as read from the
/// firmware images by upstream PlxNative (#1166). `5.6.2-21` (`jhericurl-jimna`) differs from
/// `5.5.0-19` only in the scan's byte table, which admits 16 to 21 there, so it is not named.
pub const DV_IDR_ONLY_FAMILIES: &[(&str, &str)] = &[
    // LG C1, webOS 6.5.3-47: read from the image, not observed hanging on a C1.
    (
        "kisscurl-koli",
        "libgstdvsplitter.so of the 6.5.3-47 image is the same scan as 5.5.0-19's: \
         gst_dvsplitter_chain sends only NAL types 19 and 20 to the branch that sets found_first_IDR, \
         and 16/17/18/21 only bump a counter, so a CRA or BLA first picture is skipped.",
    ),
    // LG CX, webOS 5.5.0-19: observed by the upstream reporter (84 and 16926 'non IDR. skip this
    // buffer' trace lines and no picture after a seek; Dolby Vision Off played the same landings).
    (
        "jhericurl-jervisbay",
        "libgstdvsplitter.so lets only an HEVC IDR (NAL 19 or 20) be the first picture after its init \
         or a FLUSH_STOP; a Profile 8.1 film whose later random access points are CRAs skipped every \
         buffer after a seek and on a resume.",
    ),
];

/// Apply the Dolby Vision first-picture row for `codename` (case-insensitive) to `caps`, returning
/// `true` when a row named it. Not an audio row: no audio debug flag skips it.
pub fn apply_dv_first_picture(caps: &mut Caps, codename: &str) -> bool {
    let hit = !codename.is_empty() && DV_IDR_ONLY_FAMILIES.iter().any(|(c, _)| c.eq_ignore_ascii_case(codename));
    if hit {
        caps.dv_first_picture = DvFirstPicture::IdrOnly;
    }
    hit
}

/// The decode-capability snapshot the playback stack derives from. `OnceLock` for the same
/// reason as `tv::device::Info`: written exactly once, at boot, then read on every play decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caps {
    /// The SoC decodes HEVC. Gates the `hevc` arm of route.rs's direct-play test and the
    /// hevc entries in BOTH profile codec lists (h264 needs no flag — every webOS SoC has it).
    pub hevc: bool,
    /// The video width/height upper bound — the per-axis MIN across the merged H.264 and HEVC
    /// rows, because both consumers apply one bound to EVERY codec at once: the profile's
    /// `*`-scoped limitation (a 1080p-only SoC must tell PMS 1920x1088 so 4K sources transcode
    /// down) and route.rs's local direct-play resolution gate. Taking the HEVC row alone
    /// whenever one existed — as this first shipped — assumed the dev set's shape ("HEVC is the
    /// tighter of the two decoders") as if it were universal: on a SoC with a 4K HEVC decoder
    /// beside 1080p-limited AVC (a real SoC shape) it advertised a 4K bound for h264, and PMS
    /// would direct-play 4K H.264 onto a decoder that cannot handle it — issue #22's over-claim
    /// class, reintroduced by the module built to end it. The dev set's bound is unchanged:
    /// min((4096,2304), (4096,2176)) = (4096,2176).
    pub hevc_max: (u32, u32),
    /// **Per-codec `(maxWidth, maxHeight, maxFrameRate)` as the table states them**, H.264 and HEVC
    /// respectively, duplicate rows MIN-merged per axis, `0` on any axis the table did not say.
    /// Added 2026-09-03 for ONE consumer — `engine::sink_envelope`, the Starfish Load's
    /// `adaptiveStreaming` ceiling — and clamped there only when [`measured`] is true: the assumed
    /// fallback is `(0, 0, 0)` on purpose, so an unreadable table never clamps anything. The
    /// frame rate is the axis `docs/webos10-resource-allocation.md` names as the likely
    /// discriminator on webOS 10 (the raster was not: that set's own table claims 4096x2176 for
    /// H.264 too); this module used to drop it by design, and `hevc_max` above still folds both
    /// codecs into one raster bound for the PMS profile and the direct-play gate, unchanged.
    pub h264_row: (u32, u32, u32),
    pub hevc_row: (u32, u32, u32),
    /// The device table lists a VP9 decoder row. False in `assumed()` and on every table without
    /// the row, which keeps VP9 a server job there. Until VP9 direct play this was a diagnostic
    /// only and `assumed()` claimed it; now it gates the feed, so an unreadable table must not.
    pub vp9: bool,
    /// The VP9 row's (max width, max height, ceil max frame rate), MIN-merged across duplicate
    /// rows; 0 = not stated. Read only when `vp9`.
    pub vp9_row: (u32, u32, u32),
    /// The deepest VP9 bit depth the profile claims: 10 where a 10-bit VP9 stream has been measured
    /// to decode with the right levels AND to reach HDR when its container says PQ, 8 everywhere
    /// else (the table has no bit-depth axis, so this is device evidence, not table data). Only the
    /// webOS 4 family (ACB video path) is measured, so [`vp9_bit_depth_for`] is the one place the
    /// 10 comes from; the assumed profile and a table read on any other set say 8.
    pub vp9_bit_depth: u32,
    /// The device table lists an AV1 decoder row. False in `assumed()` and on every table without
    /// the row, which keeps AV1 a server transcode there. Issue #593.
    pub av1: bool,
    /// The AV1 row's (max width, max height, ceil max frame rate), MIN-merged across duplicate
    /// rows; 0 = not stated. Read only when `av1`.
    pub av1_row: (u32, u32, u32),
    /// The direct-playable AUDIO subset: [`DP_AUDIO_CODECS`] (what the pipeline decodes)
    /// intersected with the table's audio rows, in `DP_AUDIO_CODECS`'s own URL form/order.
    /// Normal routing reads this and the channel ceilings through `plex::is_dp_audio_track`,
    /// as does its PMS profile. Forced mode starts from the pipeline's feed set with no channel
    /// ceiling and admits DTS only with a DTS row in `audio_channels` (`Caps::forced_feeds_audio`).
    pub audio: String,
    /// Nonzero, per-codec channel ceilings from the device table, duplicate rows MIN-merged.
    /// Missing legacy limits remain unknown; DTS is admitted only with a measured limit.
    pub audio_channels: std::collections::BTreeMap<String, u32>,
    /// Measured-table candidate for the staged Opus feed, capped at stereo. This
    /// is not shipping eligibility: Opus stays outside `audio` until recovery lands.
    pub opus_max_channels: u32,
    /// Hard exclusions from firmware evidence; apply to Forced mode as well.
    pub native_audio_limits: std::collections::BTreeMap<String, u32>,
    /// The bundled converter can turn [`CONVERTED_AUDIO_CODECS`] into AC-3 on this run
    /// ([`set_audio_converter`]). False in `assumed()` and in the table read; [`effective_caps`]
    /// sets it for a play attempt.
    pub audio_converter: bool,
    /// Which first picture this set's Dolby Vision splitter takes ([`DvFirstPicture`]):
    /// [`DvFirstPicture::AnyIrap`] in [`Caps::assumed`] and in a table read;
    /// [`DvFirstPicture::IdrOnly`] where a [`DV_IDR_ONLY_FAMILIES`] row says so or the
    /// `dvfirstpicture` dev trigger asks. Carried by the attempt's caps; it never reaches the
    /// server profile.
    pub dv_first_picture: DvFirstPicture,
    /// DTS goes to an external receiver as IEC 61937 bursts, not to the set's decoder
    /// ([`Caps::with_dts_passthrough`]). False in `assumed()` and in the table read;
    /// [`effective_caps`] sets it for a play attempt.
    pub dts_passthrough: bool,
    /// Dolby TrueHD may go to an external receiver unconverted (MAT bursts, where the player has a
    /// route for them). Its own switch since issue #50: a soundbar can decode TrueHD and not DTS.
    /// False in `assumed()` and in the table read; [`effective_caps`] sets it for a play attempt.
    pub truehd_passthrough: bool,
}

/// The value [`caps`] answers before [`probe`] has run: [`Caps::assumed`].
impl Default for Caps {
    fn default() -> Self {
        Caps::assumed()
    }
}

impl Caps {
    /// The 49SM9000PLA values — the only set ever measured before this module. Byte-for-byte,
    /// these reproduce the profile the app has always sent (the transcoder test pins that), so
    /// an unreadable table changes nothing for any device that was working yesterday.
    pub fn assumed() -> Caps {
        Caps {
            hevc: true,
            hevc_max: (3840, 2176),
            h264_row: (0, 0, 0),
            hevc_row: (0, 0, 0),
            vp9: false,
            vp9_row: (0, 0, 0),
            vp9_bit_depth: 8,
            av1: false,
            av1_row: (0, 0, 0),
            audio: "aac,ac3,eac3".to_string(),
            audio_channels: Default::default(),
            opus_max_channels: 0,
            native_audio_limits: Default::default(),
            audio_converter: false,
            dv_first_picture: DvFirstPicture::AnyIrap,
            dts_passthrough: false,
            truehd_passthrough: false,
        }
    }

    /// Membership test on [`Caps::audio`]. `codec` is any spelling of the name
    /// ([`audio_codec_id`]): PMS says `dca` where the table and the pipeline say `dts`.
    pub fn audio_has(&self, codec: &str) -> bool {
        let id = audio_codec_id(codec);
        self.audio.split(',').any(|c| c == id)
    }

    /// Is `codec` audio the app converts to AC-3 itself on this attempt? A refusal recorded for it
    /// (`native_audio_limits` 0) withdraws it like a native codec.
    pub fn converts_audio(&self, codec: &str) -> bool {
        let id = audio_codec_id(codec);
        self.audio_converter
            && self.audio_has("ac3")
            && CONVERTED_AUDIO_CODECS.split(',').any(|c| c == id)
            && self.native_audio_limits.get(id.as_ref()) != Some(&0)
    }

    /// The converter's width bound, under any narrower refusal. An unknown width (0) is the
    /// converter's own to check against the stream it opens; it refuses what it cannot fold.
    fn converted_width_fits(&self, id: &str, channels: i64) -> bool {
        let max = self.native_audio_limits.get(id).copied().unwrap_or(CONVERTED_AUDIO_MAX_CHANNELS)
            .min(CONVERTED_AUDIO_MAX_CHANNELS);
        channels <= i64::from(max)
    }

    /// Local counterpart of the profile's codec-scoped audio.channels limitations.
    pub fn audio_supports(&self, codec: &str, channels: i64) -> bool {
        let id = audio_codec_id(codec);
        if self.converts_audio(&id) {
            return self.converted_width_fits(&id, channels);
        }
        let channels = fed_audio_channels(&id, channels);
        if !self.audio_has(&id) || self.native_audio_limits.get(id.as_ref())
            .is_some_and(|&max| channels <= 0 || channels > i64::from(max)) {
            return false;
        }
        match self.audio_channels.get(id.as_ref()) {
            Some(&limit) => (channels > 0 || id != "dts") && channels <= i64::from(limit),
            None => id != "dts",
        }
    }

    /// Force Direct Play's audio gate: the pipeline's feed formats ([`DP_AUDIO_CODECS`]), with
    /// no channel ceiling. DTS additionally needs the evidence Auto asks for
    /// ([`Caps::forced_admits_dts`]). The planner and the forced profile both read this.
    pub fn forced_feeds_audio(&self, codec: &str) -> bool {
        let id = audio_codec_id(codec);
        if self.native_audio_limits.get(id.as_ref()) == Some(&0) {
            return false;
        }
        if self.converts_audio(&id) {
            return true;
        }
        if id == "dts" {
            return self.forced_admits_dts();
        }
        DP_AUDIO_CODECS.split(',').any(|c| c == id)
    }

    /// Hard channel exclusions are never bypassed by Force. A constrained
    /// codec needs a stated count, even if its ordinary firmware bound is unknown.
    pub fn forced_supports_audio(&self, codec: &str, channels: i64) -> bool {
        let id = audio_codec_id(codec);
        if self.converts_audio(&id) {
            return self.converted_width_fits(&id, channels);
        }
        let channels = fed_audio_channels(&id, channels);
        self.forced_feeds_audio(&id) && self.native_audio_limits.get(id.as_ref())
            .is_none_or(|&max| channels > 0 && channels <= i64::from(max))
    }

    /// Staged decoder eligibility, used by the explicit pipeline fixture only.
    /// Normal and Forced routes continue to withhold Opus until recovery is ready.
    pub fn native_opus_supports(&self, channels: i64) -> bool {
        channels > 0 && channels <= i64::from(self.opus_max_channels)
            && self.native_audio_limits.get("opus")
                .is_none_or(|&max| channels <= i64::from(max))
    }

    /// A per-fixture, debug entry can explicitly test wider native Opus. It
    /// cannot invent an unread decoder or bypass a decoder ranked off. Ordinary
    /// routes never supply this override and keep the measured stereo ceiling.
    pub fn opus_fixture_supports(&self, channels: i64, allow_wide: bool) -> bool {
        self.native_opus_supports(channels)
            || (allow_wide && (3..=8).contains(&channels) && self.opus_max_channels > 0
                && self.native_audio_limits.get("opus") != Some(&0))
    }

    /// The Forced-mode DTS rule, one predicate so the owner can flip it: the table has a DTS
    /// row with a stated channel count (an absent decoder would hang the Load like #584 instead
    /// of refusing). The channel ceiling itself is not applied.
    pub fn forced_admits_dts(&self) -> bool {
        self.audio_channels.contains_key("dts")
    }

    /// The transcode-target chain's HEAD — the codec the profile asks PMS to ENCODE when a
    /// source must re-encode: `hevc` where the SoC decodes it (keeps 4K + HDR10 through a
    /// transcode), else `h264`. ONE definition on purpose: route.rs's /decision-unreachable
    /// Load-payload guess and retranscode's codec record must name the codec the profile
    /// actually asked the server to produce, and as three hand-copied `if caps().hevc`
    /// expressions they could drift — a Load payload naming a codec the profile never requested
    /// is exactly the payload/output mismatch of docs/plex-pass-audit.md row 1 (issue #22).
    /// `transcoder.rs::profile_for` builds the target list's head from this, and its test pins
    /// the agreement.
    pub fn encode_vcodec(&self) -> &'static str {
        if self.hevc {
            "hevc"
        } else {
            "h264"
        }
    }
}

static CAPS: OnceLock<Caps> = OnceLock::new();
/// Did [`probe`] READ the table, or is [`caps`] returning [`Caps::assumed`]?
///
/// The two are indistinguishable from the values alone — on the 49SM9000PLA they are equal by
/// construction, and on every other set the fallback silently claims that set's profile. The event
/// log says which happened, in one line at boot, and that was enough while a log was the only
/// consumer. It stopped being enough when the diagnostics read-out started printing these values:
/// its output format is a PHOTOGRAPH, from a television nobody here owns, and a panel that prints
/// the dev set's decoder profile as if it had measured the reporter's is the [[silent-instrument-
/// trap]] shape exactly — an instrument that cannot say it did not measure.
///
/// **`false` when `probe` has not run**, which covers host tests as well as a boot that never got
/// here: "not measured" is the honest reading of both.
static MEASURED: OnceLock<bool> = OnceLock::new();

/// What this device decodes. Falls back to [`Caps::assumed`] if [`probe`] has not run — the
/// boot calls it first, so that path exists for host tests, not the TV.
pub fn caps() -> &'static Caps {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(caps) = THREAD_CAPS.with(std::cell::Cell::get) {
        return caps;
    }
    CAPS.get_or_init(Caps::assumed)
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static THREAD_CAPS: std::cell::Cell<Option<&'static Caps>> = const { std::cell::Cell::new(None) };
}

/// Make [`caps`] answer `caps` on THIS test thread until the guard drops (the
/// `i18n::language_on_this_thread_for_test` precedent). Tests run in parallel and the
/// process-wide snapshot is write-once, so a thread-local door is how one test plays a set whose
/// table lists a DTS decoder. The snapshot is leaked: a test-only cost.
#[cfg(any(test, feature = "test-support"))]
pub fn caps_on_this_thread_for_test(caps: Caps) -> CapsGuard {
    let caps: &'static Caps = Box::leak(Box::new(caps));
    CapsGuard(THREAD_CAPS.with(|slot| slot.replace(Some(caps))))
}

#[cfg(any(test, feature = "test-support"))]
pub struct CapsGuard(Option<&'static Caps>);

#[cfg(any(test, feature = "test-support"))]
impl Drop for CapsGuard {
    fn drop(&mut self) {
        THREAD_CAPS.with(|slot| slot.set(self.0));
    }
}

/// The one canonical spelling of an AUDIO codec name, for every comparison between vocabularies:
/// lowercase, PMS's `dca` is the pipeline's `dts`, and `ec-3` is `eac3`. Applied at membership
/// ([`Caps::audio_has`]) and at the Load payload; inbound data stays raw (track memory compares
/// the raw string).
pub fn audio_codec_id(codec: &str) -> Cow<'_, str> {
    if codec.bytes().any(|b| b.is_ascii_uppercase()) {
        return Cow::Owned(audio_codec_id(&codec.to_ascii_lowercase()).into_owned());
    }
    match codec {
        "dca" => Cow::Borrowed("dts"),
        "ec-3" => Cow::Borrowed("eac3"),
        _ => Cow::Borrowed(codec),
    }
}

/// One codec name, canonicalized: the table writes `"H.264"`, `"H.265"`, `"HEVC"`, `"EAC3"`;
/// dropping dots/dashes and case folds the spelling variants ("H265", "E-AC3") onto one key
/// so a firmware's formatting choice cannot un-recognize a codec.
fn canon(name: &str) -> String {
    name.chars()
        .filter(|c| !matches!(c, '.' | '-'))
        .collect::<String>()
        .to_ascii_lowercase()
}

/// Per-axis conservative merge: min of the nonzero values, 0 (= the row didn't say) only when
/// neither row said. A row missing its dimensions must not zero out one that has them.
fn min_nz(a: u32, b: u32) -> u32 {
    match (a, b) {
        (0, x) | (x, 0) => x,
        (a, b) => a.min(b),
    }
}

/// The table's shape, structurally: unknown fields (maxBitRate, the license blurb) are
/// ignored by serde, and every field is defaulted so one malformed row degrades to "row said
/// nothing" instead of failing the whole parse. `maxFrameRate` was in that ignored list until
/// 2026-09-03; it is read now for the per-codec rows and nothing else.
#[derive(serde::Deserialize)]
struct Table {
    #[serde(default, rename = "videoCodecs")]
    video_codecs: Vec<VideoRow>,
    #[serde(default, rename = "audioCodecs")]
    audio_codecs: Vec<AudioRow>,
}
#[derive(serde::Deserialize)]
struct VideoRow {
    #[serde(default)]
    name: String,
    #[serde(default, rename = "maxWidth")]
    max_width: u32,
    #[serde(default, rename = "maxHeight")]
    max_height: u32,
    /// A float on the wire is tolerated and rounded UP (59.94 → 60): this is a ceiling the
    /// stream has to fit under, and flooring it would clamp a 59.94 stream to 59. The table on
    /// the dev set writes integers.
    #[serde(default, rename = "maxFrameRate")]
    max_frame_rate: f64,
}
#[derive(serde::Deserialize)]
struct AudioRow {
    #[serde(default)]
    name: String,
    #[serde(default)]
    channels: u32,
}

/// Everything [`probe`] extracts, as a pure function of the file's text — testable without a
/// filesystem. `None` means "this is not a codec table we understand" — bad JSON, no video rows,
/// no H.264 row (every webOS SoC decodes it), or no stated width/height bound — and the caller
/// falls back to [`Caps::assumed`] WHOLE: a misread must never splice assumed numbers into
/// table-derived ones (that is how "(device table)" once logged invented values).
fn parse(s: &str) -> Option<Caps> {
    let t: Table = serde_json::from_str(s).ok()?;
    if t.video_codecs.is_empty() {
        // A table that names no video codec is a shape we misread, not a TV that decodes
        // nothing — fall back whole rather than deriving a client that transcodes everything.
        return None;
    }
    let (mut h264, mut hevc, mut vp9, mut av1) = (false, false, false, false);
    let (mut hevc_wh, mut h264_wh, mut vp9_wh, mut av1_wh) =
        ((0u32, 0u32), (0u32, 0u32), (0u32, 0u32), (0u32, 0u32));
    let (mut hevc_fps, mut h264_fps, mut vp9_fps, mut av1_fps) = (0u32, 0u32, 0u32, 0u32);
    for row in &t.video_codecs {
        let wh = (row.max_width, row.max_height);
        let fps = if row.max_frame_rate.is_finite() && row.max_frame_rate > 0.0 {
            row.max_frame_rate.ceil() as u32
        } else {
            0
        };
        match canon(&row.name).as_str() {
            // "H.265" and "HEVC" are duplicate rows for one decoder — MIN on every axis.
            "h265" | "hevc" => {
                hevc = true;
                hevc_wh = (min_nz(hevc_wh.0, wh.0), min_nz(hevc_wh.1, wh.1));
                hevc_fps = min_nz(hevc_fps, fps);
            }
            "h264" => {
                h264 = true;
                h264_wh = (min_nz(h264_wh.0, wh.0), min_nz(h264_wh.1, wh.1));
                h264_fps = min_nz(h264_fps, fps);
            }
            // VP9 and AV1 are capability bits with their own bounds. Neither feeds `hevc_max`, the
            // H.264 guard or the audio logic: those stay exactly as the table without them
            // computes them.
            "vp9" => {
                vp9 = true;
                vp9_wh = (min_nz(vp9_wh.0, wh.0), min_nz(vp9_wh.1, wh.1));
                vp9_fps = min_nz(vp9_fps, fps);
            }
            "av1" => {
                av1 = true;
                av1_wh = (min_nz(av1_wh.0, wh.0), min_nz(av1_wh.1, wh.1));
                av1_fps = min_nz(av1_fps, fps);
            }
            _ => {}
        }
    }
    // Every webOS SoC decodes H.264, so a table without the row (VP9-only, say) is a misread of
    // the file, not a TV without the codec — and the reject must be WHOLE, like the empty-list
    // guard above: `transcoder.rs`'s profile doc promises exactly that, yet this used to splice
    // `assumed` axes into table-derived ones instead, so probe() logged invented numbers under
    // the "(device table)" provenance tag.
    if !h264 {
        return None;
    }
    // The bound BOTH consumers apply to every codec at once — the per-axis MIN across the two
    // decoders' merged rows, so neither decoder is over-claimed (see the field doc).
    let hevc_max = (min_nz(h264_wh.0, hevc_wh.0), min_nz(h264_wh.1, hevc_wh.1));
    if hevc_max.0 == 0 || hevc_max.1 == 0 {
        // Rows present but no stated bound on some axis: the same misread rule — fall back
        // whole rather than publish half a table's numbers as the device's.
        return None;
    }
    // DP_AUDIO_CODECS ∩ the table, keeping DP_AUDIO_CODECS's order so the profile string stays
    // stable across firmwares that merely reorder their rows.
    let mut audio_channels = std::collections::BTreeMap::new();
    for row in &t.audio_codecs {
        if row.channels > 0 {
            let codec = canon(&row.name);
            let old = audio_channels.get(&codec).copied().unwrap_or(0);
            audio_channels.insert(codec, min_nz(old, row.channels));
        }
    }
    let table_audio: Vec<String> = t.audio_codecs.iter().map(|r| canon(&r.name)).collect();
    let audio: Vec<&str> = DP_AUDIO_CODECS
        .split(',')
        .filter(|c| table_audio.iter().any(|t| t == c))
        .filter(|c| *c != "dts" || audio_channels.contains_key("dts"))
        .collect();
    let opus_max_channels = if audio.is_empty() { 0 } else {
        audio_channels.get("opus").copied().unwrap_or(2).min(2)
    };
    let audio = if audio.is_empty() {
        // Every webOS SoC decodes AAC; a table naming none of the three is evidence about our
        // reading of it, not about the television. Same reasoning as the empty-video guard.
        Caps::assumed().audio
    } else {
        audio.join(",")
    };
    Some(Caps {
        hevc,
        hevc_max,
        h264_row: (h264_wh.0, h264_wh.1, h264_fps),
        hevc_row: if hevc {
            (hevc_wh.0, hevc_wh.1, hevc_fps)
        } else {
            (0, 0, 0)
        },
        vp9,
        vp9_row: (vp9_wh.0, vp9_wh.1, vp9_fps),
        vp9_bit_depth: 8,
        av1,
        av1_row: (av1_wh.0, av1_wh.1, av1_fps),
        audio,
        audio_channels,
        opus_max_channels,
        native_audio_limits: Default::default(),
        audio_converter: false,
        dv_first_picture: DvFirstPicture::AnyIrap,
        dts_passthrough: false,
        truehd_passthrough: false,
    })
}

/// Decoder ranks in the sections the media stack consumes. An absent or
/// malformed measurement remains unknown; it must not invent decoder support.
pub fn parse_gst_ranks(text: &str) -> std::collections::BTreeMap<String, i64> {
    let mut ranks = std::collections::BTreeMap::new();
    let mut wanted = false;
    for line in text.lines().map(str::trim) {
        if let Some(section) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            wanted = matches!(section.trim(), "rank" | "sw_decoder");
        } else if wanted && !line.starts_with('#') && !line.starts_with(';') {
            if let Some((name, value)) = line.split_once('=') {
                if let Ok(rank) = value.trim().parse::<i64>() {
                    let name = name.trim();
                    if !name.is_empty() { ranks.insert(name.to_owned(), rank); }
                }
            }
        }
    }
    ranks
}

/// Remove capabilities only. Missing ranks leave table evidence unchanged;
/// positive ranks cannot add codecs. Force observes the same explicit exclusions.
pub fn apply_audio_restrictions(caps: &mut Caps, codename: &str, conf: &str) {
    apply_audio_restrictions_with(caps, codename, conf, false);
}

/// `/etc/gst/gstcool.conf`, the file whose ranks `probe` reads at boot.
const GSTCOOL_CONF: &str = "/etc/gst/gstcool.conf";

/// How the boot read of [`GSTCOOL_CONF`] ended — the three cases the old
/// `read_to_string(...).unwrap_or_default()` collapsed into one empty string. **A missing
/// file and a file the app may not read are different facts:** `Absent` is a definite "no
/// patch conf there", while `Unreadable(errno)` says nothing about the contents at all (the
/// file may hold `adecswitch=320` behind a permission this process does not have). Treating
/// the second as the first was the bug: an unreadable conf read exactly like "not patched".
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GstConfRead {
    /// The file was read; the payload is the conf text.
    Read(String),
    /// The file does not exist (`ENOENT`) — definitely no patch conf there.
    Absent,
    /// The read failed for another reason (e.g. `EACCES`, errno 13); the errno is preserved
    /// so the log and the trust answer can name it instead of guessing.
    Unreadable(i32),
}

impl GstConfRead {
    /// The conf text when one was read, `""` otherwise. Only the *ranks* ride this: unknown
    /// ranks alter nothing (see `apply_audio_restrictions`), so `Absent` and `Unreadable`
    /// share it — what they must not share is the detection, which [`detection_from_conf`]
    /// derives from the variant itself, never from this text.
    fn text(&self) -> &str {
        match self {
            GstConfRead::Read(text) => text,
            GstConfRead::Absent | GstConfRead::Unreadable(_) => "",
        }
    }
}

/// Classify one `read_to_string` result into [`GstConfRead`]: the pure seam that makes the
/// three cases host-testable without touching `/etc/gst/gstcool.conf` on the test machine.
fn classify_gstconf(result: std::io::Result<String>) -> GstConfRead {
    match result {
        Ok(text) => GstConfRead::Read(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => GstConfRead::Absent,
        Err(e) => GstConfRead::Unreadable(e.raw_os_error().unwrap_or(0)),
    }
}

/// What the boot conf read says about dts_restore_plus, in three states. `Unknown(errno)` is
/// **neither** `Detected` **nor** `Absent`: it must never be spent as either (see
/// [`dts_restore_trusted`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DtsRestoreDetection {
    /// A conf was read and names `adecswitch > 0` ([`dts_restore_active`]).
    Detected,
    /// A conf was read without it, or there is no conf to read (`ENOENT`): definitely not
    /// patched — the only two readings that may mean "not patched".
    Absent,
    /// The conf exists (or not — the app cannot tell) but the read failed; errno preserved.
    Unknown(i32),
}

/// The detection a boot conf read yields: `Read` decides on its `adecswitch` line, `Absent`
/// is a definite no, `Unreadable` degrades to `Unknown` with its errno.
fn detection_from_conf(conf: &GstConfRead) -> DtsRestoreDetection {
    match conf {
        GstConfRead::Read(text) if dts_restore_active(text) => DtsRestoreDetection::Detected,
        GstConfRead::Read(_) | GstConfRead::Absent => DtsRestoreDetection::Absent,
        GstConfRead::Unreadable(errno) => DtsRestoreDetection::Unknown(*errno),
    }
}

/// Is dts_restore_plus (github.com/josippapez/dts_restore_plus) active in a *read* conf text?
/// Its install binds its own `gstcool.conf` over LG's, adding `adecswitch` (its decoder
/// switch, rank 320) to `[sw_decoder]`; LG's stock file never names that element. While it is
/// active, its `dtsdec` decodes DTS (or passes it to a receiver) in LG's GStreamer pipeline
/// even where LG ranks its own DTS decoders 0, as on the webOS 25 sets it targets (issue #50).
/// On an unread text this is never consulted — [`detection_from_conf`] owns that case.
pub fn dts_restore_active(conf: &str) -> bool {
    parse_gst_ranks(conf).get("adecswitch").is_some_and(|&rank| rank > 0)
}

/// What `probe`'s boot read of `/etc/gst/gstcool.conf` said about dts_restore_plus
/// ([`DtsRestoreDetection`]). Written once at boot by [`probe`], read per play attempt by
/// [`effective_caps`] — that split exists because the boot probe runs before the owner's *DTS
/// to receiver* setting is restored from the session, so the setting cannot be consulted
/// there (see [`dts_restore_trusted`]). Before `probe` has run the answer is
/// `Unknown(0)`: "not measured" is the honest reading, never a guessed `Absent`.
static DTS_RESTORE_DETECTION: OnceLock<DtsRestoreDetection> = OnceLock::new();

/// The trust answer in three states: [`DtsRestoreTrust::Unknown`] is neither trusted nor
/// disarmed — it is what an unreadable conf degrades to (see [`dts_restore_trusted`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DtsRestoreTrust {
    /// Patch detected, *DTS to receiver* on, inverse trigger absent: keep the DTS row.
    Trusted,
    /// Known not to trust: no patch, the setting off, or the inverse trigger armed.
    NotTrusted,
    /// The conf could not be read, so the patch question itself is unanswered.
    Unknown,
}

impl DtsRestoreTrust {
    /// The admission answer only (`Trusted` admits; `NotTrusted` and `Unknown` do not):
    /// the one place the three states collapse, for a caller that needs a yes/no.
    pub fn is_trusted(self) -> bool {
        self == DtsRestoreTrust::Trusted
    }
}

/// Issue #50 policy, as one pure predicate so the whole matrix is host-testable: trust
/// dts_restore_plus's DTS decoder — keep the DTS row LG ranked out — exactly when the patch is
/// **detected** **and** the owner has *DTS to receiver* on **and** the inverse developer
/// trigger is absent. No trigger is needed to trust it any more.
///
/// **Unreadable degrades to `Unknown`, in every cell.** `detection` is
/// [`DtsRestoreDetection::Unknown`] when the app's own boot read of gstcool.conf failed
/// (`EACCES` and friends, errno in the detection): that reading is neither "not patched" —
/// the file may well hold `adecswitch=320` behind a permission this process lacks — nor
/// "patch present", so no setting or trigger state may upgrade it. Only two readings are a
/// definite `NotTrusted` on patch grounds: a *read* conf with no `adecswitch > 0`, and a
/// conf that does not exist at all (`ENOENT`).
///
/// **Seen by root is not read by the app.** `tools/dts-verify.sh` runs as root over SSH and
/// can list and read the patch's files on a set where this in-process read — jailed, as the
/// app user, under the mount namespace the app actually runs in — gets `EACCES` (or does not
/// see the bind at all). Root-side evidence therefore never upgrades an in-process
/// `Unknown`: the gstcool.conf line and the marker files have to be readable *from here*,
/// by this process, for the patch to count as detected. (The boot `markers: dir=…` line in
/// `probe` measures exactly that gap for the marker directory.)
///
/// The trigger that used to opt in (`nativejelly-dtsrestore`, dev builds only — a release build
/// reads no trigger at all) is now the inverse override: its presence *disarms* the trust, for a
/// set where the patch misbehaves in this app's buffer-stream feed. Whether that decoder engages
/// for the feed rather than only LG's own player remains unverified on a set; trusting the row
/// only admits DTS — the engine still decides the declaration per start, and a refused Load falls
/// to the open recovery's server conversion.
///
/// **Fail-open, by decision (not by accident) — for a *detected* patch only.** The only evidence
/// is one config line (`adecswitch > 0` in gstcool.conf): it cannot prove the decoder plugin
/// loaded or that the patch is whole. A partial patch therefore keeps the row, the server does
/// not convert, and if nothing decodes the track the failure is *silence*, which the Load-refusal
/// recovery cannot see. The owner accepted that opt-in risk for rooted sets running a working
/// patch (the setting's own copy says the track can go silent), so there is deliberately **no
/// additional gate** here. An *unreadable* conf gets none of that reasoning: there is no
/// detected patch to be fail-open about, and the answer stays `Unknown`. What keeps the trusted
/// case diagnosable is the log evidence at the first DTS play
/// (`audio: dts_restore detected=yes trusting=yes evidence=gstcool adecswitch>0 …`): one line
/// that says which assumption was trusted; an unreadable conf logs
/// `detected=unknown trusting=unknown errno=<n>` there instead. Pinned by
/// `a_detected_patch_is_trusted_on_the_conf_alone_fail_open_by_decision` (trusted) and
/// `unreadable_conf_degrades_trust_to_unknown_never_admits_on_patch_ground` (unknown).
fn dts_restore_trusted(
    detection: DtsRestoreDetection,
    dts_setting_on: bool,
    distrust_trigger: bool,
) -> DtsRestoreTrust {
    match detection {
        DtsRestoreDetection::Detected if dts_setting_on && !distrust_trigger => {
            DtsRestoreTrust::Trusted
        }
        DtsRestoreDetection::Detected | DtsRestoreDetection::Absent => DtsRestoreTrust::NotTrusted,
        DtsRestoreDetection::Unknown(_) => DtsRestoreTrust::Unknown,
    }
}

/// What `probe`'s boot read of gstcool.conf said about dts_restore_plus
/// ([`DTS_RESTORE_DETECTION`]). The authoritative detection answer, in three states.
pub fn dts_restore_detection() -> DtsRestoreDetection {
    DTS_RESTORE_DETECTION
        .get()
        .copied()
        .unwrap_or(DtsRestoreDetection::Unknown(0))
}

/// Legacy boolean projection of [`dts_restore_detection`]: `true` only when `Detected`.
/// Read at a DTS play start by the engine's route line, which needs a yes/no. `Unknown`
/// reads `false` here — the tri-state answer above is the one the trust decision spends;
/// this projection merely declines to print the detected-patch line on an unanswered conf.
pub fn dts_restore_detected() -> bool {
    dts_restore_detection() == DtsRestoreDetection::Detected
}

/// The live trust answer, in three states: [`dts_restore_detection`] + the owner's current
/// *DTS to receiver* setting + the inverse trigger, evaluated now (the per-attempt form is
/// [`attempt_passthrough`]).
pub fn dts_restore_trust_now() -> DtsRestoreTrust {
    dts_restore_trusted(dts_restore_detection(), dts_passthrough(), dtsrestore_distrusted())
}

/// Legacy boolean projection of [`dts_restore_trust_now`]: `true` only when `Trusted`
/// (`Unknown` does not admit). Kept for the engine's log line; the trust decision itself
/// spends the three-state answer.
pub fn dts_restore_trusted_now() -> bool {
    dts_restore_trust_now().is_trusted()
}

/// Is the `dtsrestore` developer trigger armed? Presence now means *do not trust* (see
/// [`dts_restore_trusted`]); always `false` in a build without dev triggers.
fn dtsrestore_distrusted() -> bool {
    #[cfg(feature = "devtriggers")]
    let distrusted = nj_base::devtrig::flag("dtsrestore");
    #[cfg(not(feature = "devtriggers"))]
    let distrusted = false;
    distrusted
}

/// The one `audio: dts_restore …` line per (detection, trust) pair: logged by
/// [`effective_caps`] when the answer changes, so toggling the setting re-states it and an
/// unchanged run does not repeat it on every attempt. An unreadable conf states the unknown
/// with its errno (`detected=unknown trusting=unknown errno=<n>`) instead of borrowing the
/// detected-patch wording; a definite `Absent` logs nothing here (nothing was trusted and
/// nothing is in question).
fn log_dts_restore_trust(detection: DtsRestoreDetection, trust: DtsRestoreTrust) {
    static LAST: std::sync::Mutex<Option<(DtsRestoreDetection, DtsRestoreTrust)>> =
        std::sync::Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if *last == Some((detection, trust)) {
        return;
    }
    *last = Some((detection, trust));
    drop(last);
    let line = match detection {
        DtsRestoreDetection::Detected => format!(
            "audio: dts_restore detected=yes trusting={} evidence=gstcool adecswitch>0",
            if trust.is_trusted() { "yes" } else { "no" }
        ),
        DtsRestoreDetection::Unknown(errno) => format!(
            "audio: dts_restore detected=unknown trusting=unknown errno={errno} evidence=gstcool unreadable"
        ),
        DtsRestoreDetection::Absent => return,
    };
    nj_base::eventlog::log(&line);
}

/// dts_restore_plus's per-receiver markers, as its watcher writes them under
/// `/var/lib/webosbrew/dts25/` (`restore/init_dts25.sh` in dts_restore_plus): `decode-dts`
/// is written when the receiver's declared format list has no DTS-HD — the patch then decodes
/// DTS on the TV — unless `rx-plays-dtshd` exists (the patch app's "My receiver plays DTS-HD
/// anyway" switch, e.g. for a Samsung HW-Q70T, which plays DTS-HD/DTS:X without declaring
/// DTS-HD), which removes it again. `None` is *unreadable* (permission/sandbox), kept distinct
/// from `Some(false)` (absent): whether a jailed app may traverse that root-owned directory is
/// itself unverified on a set, so the diagnostic line says `unknown` rather than guessing.
///
/// These markers are **reported, never acted on**: no admission, declaration or burst decision
/// in this crate or the engine reads the receiver's declared formats or these files. The core
/// route is declared `PCM`, so it does not enter the patch decoder's DTS caps either; the
/// markers matter to read alongside a DTS-declared fallback or LG's own player.
const DTS_DECODE_MARKER: &str = "/var/lib/webosbrew/dts25/decode-dts";
const DTS_RX_PLAYS_HD_MARKER: &str = "/var/lib/webosbrew/dts25/rx-plays-dtshd";

/// The patch watcher's marker directory (see [`DTS_DECODE_MARKER`]), listed once per boot by
/// [`log_markers_boot_line`] — names only, no file content is ever read for it.
const DTS_MARKERS_DIR: &str = "/var/lib/webosbrew/dts25";

/// The boot marker-directory line, as a pure function of the in-process directory read:
/// `markers: dir=present|absent|unreadable files=<sorted names> errno=<n>`.
///
/// * `present` (errno 0): this process opened and listed the directory; `files=` is the
///   comma-joined, sorted entry names (empty for an empty directory).
/// * `absent` (errno 2, `ENOENT`): no such directory from this process's point of view.
/// * `unreadable` (any other errno, e.g. 13 `EACCES`): the opening failed — exactly the M1
///   datum: the directory may be plainly visible to root (`tools/dts-verify.sh` lists it over
///   SSH) yet unopenable from the app's jail/user, and from here that is `unreadable`, not
///   `absent`.
///
/// The injected `Result<Vec<String>, i32>` is the seam (`Ok(names)` / `Err(errno)`): this
/// module has no `Files` trait to fake, so the line is built from the read's outcome alone
/// and the real filesystem only appears in [`read_dts25_dir_names`].
fn markers_dir_line(result: Result<Vec<String>, i32>) -> String {
    match result {
        Ok(mut names) => {
            names.sort();
            format!("markers: dir=present files={} errno=0", names.join(","))
        }
        // ENOENT is the one errno that may mean "the directory is not there".
        Err(2) => "markers: dir=absent files= errno=2".to_owned(),
        Err(errno) => format!("markers: dir=unreadable files= errno={errno}"),
    }
}

/// List [`DTS_MARKERS_DIR`]'s entry names as this process sees them, or the errno the
/// opening failed with (`0` when the OS reported none). Names only — nothing is followed,
/// opened or read.
fn read_dts25_dir_names() -> Result<Vec<String>, i32> {
    let errno = |e: &std::io::Error| e.raw_os_error().unwrap_or(0);
    let entries = std::fs::read_dir(DTS_MARKERS_DIR).map_err(|e| errno(&e))?;
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| errno(&e))?;
        names.push(entry.file_name().to_string_lossy().into_owned());
    }
    Ok(names)
}

/// Log [`markers_dir_line`] for the real directory, **once per boot** (called from
/// [`probe`], which itself runs once; the latch keeps a repeat call from repeating the
/// line). A measurement, not a decision: nothing reads this line — no admission, trust or
/// route answer depends on it. It exists so a captured app log answers M1 *in-process*
/// ("could the app open its own marker directory at boot, and with what errno?"), the fact
/// a root-side listing cannot supply (docs/verify-passthrough.md §M1).
fn log_markers_boot_line() {
    static LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    nj_base::eventlog::log(&markers_dir_line(read_dts25_dir_names()));
}

fn marker_present(result: std::io::Result<std::fs::Metadata>) -> Option<bool> {
    match result {
        Ok(_) => Some(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(false),
        Err(_) => None,
    }
}

/// `(decode-dts, rx-plays-dtshd)` as the patch left them at call time; see the marker constants.
pub fn dts_markers() -> (Option<bool>, Option<bool>) {
    (
        marker_present(std::fs::metadata(DTS_DECODE_MARKER)),
        marker_present(std::fs::metadata(DTS_RX_PLAYS_HD_MARKER)),
    )
}

/// The patch's own route verdict from its two markers, in the same vocabulary as
/// `tools/dts-verify.sh`'s `dts_route=` (docs/verify-passthrough.md §T3), as far as these two
/// markers alone decide it: the `rx-plays-dtshd` override wins (`bitstream`), else a present
/// `decode-dts` means the patch decodes DTS on the TV (`decode`), else with both markers
/// definitely absent `default`. Any unreadable marker the verdict would need makes it
/// `unknown` — on the owner's recorded configuration (override on; see verify-passthrough.md)
/// `decode` is an anomaly to report (stale watcher or switch state), not an expected state.
fn dts_route_word(decode: Option<bool>, rx_plays_dtshd: Option<bool>) -> &'static str {
    if rx_plays_dtshd == Some(true) {
        "bitstream"
    } else if decode == Some(true) {
        "decode"
    } else if decode == Some(false) && rx_plays_dtshd == Some(false) {
        "default"
    } else {
        "unknown"
    }
}

fn markers_line(decode: Option<bool>, rx_plays_dtshd: Option<bool>) -> String {
    fn word(v: Option<bool>) -> &'static str {
        match v {
            Some(true) => "yes",
            Some(false) => "no",
            None => "unknown",
        }
    }
    format!(
        "audio: dts markers decode={} rx-plays-dtshd={} dts_route={}",
        word(decode),
        word(rx_plays_dtshd),
        dts_route_word(decode, rx_plays_dtshd)
    )
}

/// The one diagnostic line for the patch's markers at a DTS play start.
pub fn dts_markers_line() -> String {
    let (decode, rx) = dts_markers();
    markers_line(decode, rx)
}

/// [`apply_audio_restrictions`], and with `trust_dts_restore` a DTS that LG ranks out is kept when
/// [`dts_restore_active`] says dts_restore_plus supplies a decoder. The caller computes that
/// argument with [`dts_restore_trusted`]; `probe` passes `false` because the boot snapshot is
/// written before the owner's setting is restored, and [`effective_caps`] applies the trust per
/// play attempt instead.
pub fn apply_audio_restrictions_with(caps: &mut Caps, codename: &str, conf: &str, trust_dts_restore: bool) {
    // Upstream #1034: C1 webOS 6.5.3, surround Opus stalls above ~1500-byte
    // packets; Vorbis is refused with type=18 num=200. No broader family claim.
    if codename.eq_ignore_ascii_case("kisscurl-koli") {
        caps.native_audio_limits.insert("opus".into(), 2);
        caps.native_audio_limits.insert("vorbis".into(), 0);
        caps.opus_max_channels = caps.opus_max_channels.min(2);
    }
    let ranks = parse_gst_ranks(conf);
    let restored_dts = trust_dts_restore && dts_restore_active(conf);
    // Per codec: its HARDWARE decoders (the LG `*_audiodec` of webOS 4-6, the OpenMAX `omx*dec` of
    // webOS 11), its SOFTWARE ones, and whether every webOS set decodes it in hardware.
    for (codec, hardware, software, hardware_family) in [
        ("aac", &["aac_audiodec", "omxaacdec"][..], &["avdec_aac", "faad"][..], true),
        ("ac3", &["ac3_audiodec", "omxac3dec"][..], &["avdec_ac3"][..], true),
        ("eac3", &["ac3_audiodec", "omxac3dec"][..], &["avdec_eac3"][..], true),
        ("dts", &["dts_audiodec", "omxdtsdec"][..], &["avdec_dca"][..], false),
        ("opus", &["opus_audiodec"][..], &["opusdec", "avdec_opus"][..], false),
        ("vorbis", &["vorbis_audiodec"][..], &["vorbisdec", "ivorbisdec"][..], false),
    ] {
        // #50: when dts_restore_plus supplies the DTS decoder and the caller trusts it
        // (`dts_restore_trusted` in `effective_caps`), do not withdraw DTS on the LG ranks.
        if codec == "dts" && restored_dts {
            continue;
        }
        let ranked = |names: &[&str]| names.iter().filter_map(|e| ranks.get(*e).copied()).collect::<Vec<i64>>();
        let (hw, sw) = (ranked(hardware), ranked(software));
        let off = |listed: &[i64]| !listed.is_empty() && listed.iter().all(|&rank| rank <= 0);
        // **A software decoder ranked off is not the set refusing the codec.** webOS 11 ranks its
        // libav fallbacks to 0 (`[sw_decoder] avdec_aac=0 avdec_ac3=0 avdec_eac3=0`) because its
        // OpenMAX decoders (`omxaacdec`, `omxac3dec` — sink caps `audio/x-ac3` and `audio/x-eac3`,
        // 1-9 channels, measured on a 2025 QNED, webOS 11.0.0) do the work, and those are
        // registered by the plugin, never named in this file. Reading the software ranks alone
        // withdrew AAC, AC-3 and E-AC-3 — the very format the converter writes — so every
        // conversion to AC-3 was refused. So a codec every set decodes in hardware is withdrawn
        // only when a hardware decoder is named and ranked off (and no software one is ranked on,
        // as before); the others keep reading both lists exactly as before.
        let all: Vec<i64> = hw.iter().chain(&sw).copied().collect();
        let withdrawn = if hardware_family {
            off(&hw) && sw.iter().all(|&rank| rank <= 0)
        } else {
            off(&all)
        };
        if withdrawn {
            caps.native_audio_limits.insert(codec.into(), 0);
        }
    }
    project_audio_limits(caps);
}

/// Fold `native_audio_limits` into the announced set, channel ceilings and the
/// Opus candidate. Idempotent and only ever narrows.
fn project_audio_limits(caps: &mut Caps) {
    let limits = &caps.native_audio_limits;
    caps.audio = caps.audio.split(',').filter(|codec| limits.get(*codec) != Some(&0))
        .collect::<Vec<_>>().join(",");
    for (codec, max) in limits {
        if *max == 0 { caps.audio_channels.remove(codec); }
        else if let Some(channels) = caps.audio_channels.get_mut(codec) {
            *channels = (*channels).min(*max);
        }
    }
    if let Some(max) = limits.get("opus") {
        caps.opus_max_channels = caps.opus_max_channels.min(*max);
    }
}

/// Lower `codec`'s hard limit to `max` (never raise it) and project it.
fn limit_codec(caps: &mut Caps, codec: &str, max: u32) {
    let id = audio_codec_id(codec).into_owned();
    if id.is_empty() {
        return;
    }
    let slot = caps.native_audio_limits.entry(id).or_insert(max);
    *slot = (*slot).min(max);
    project_audio_limits(caps);
}

/// A native audio combination this install watched the pipeline refuse, on one
/// exact firmware build. The install preference owns the stored list; this is
/// the shape a play start applies ([`Caps::minus`], [`effective_caps`]).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Refusal {
    pub codec: String,
    /// The refused track's channel count; 0 when the width was unknown.
    pub channels: u32,
    /// `tv::device::Info::build`. A row says nothing about another build, and a
    /// row with no build (or a set that cannot name its own) applies nowhere.
    pub build: String,
}

impl Refusal {
    pub fn watched_on(&self, build: &str) -> bool {
        !self.build.is_empty() && self.build == build
    }
}

/// What a refusal of a `channels`-wide track leaves of its codec: mono, stereo
/// or an unknown width takes the codec away; a surround refusal keeps stereo.
/// One rule for a stored row ([`Caps::minus`]) and an attempt's own
/// narrowing ([`Caps::without_audio`]).
pub fn refusal_ceiling(channels: u32) -> u32 {
    if channels <= 2 { 0 } else { 2 }
}

impl Caps {
    /// A copy that no longer offers `codec` at `channels` natively. Pure: it
    /// records nothing, so a recovery can narrow an attempt before any proof.
    pub fn without_audio(&self, codec: &str, channels: u32) -> Caps {
        let mut next = self.clone();
        limit_codec(&mut next, codec, refusal_ceiling(channels));
        next
    }

    /// This value less the stored `rows` watched on `build`. Pure, monotone and
    /// idempotent: it only ever removes.
    /// DTS for a receiver: its core is sent as IEC 61937 bursts in stereo PCM and decoded by the
    /// receiver, so the set's DTS decoder row, its channel ceiling, a decoder ranked off and a
    /// stored refusal of the `DTS` declaration no longer apply. Any width is admitted up to
    /// [`DTS_PASSTHROUGH_MAX_CHANNELS`].
    pub fn with_dts_passthrough(mut self) -> Caps {
        self.dts_passthrough = true;
        self.native_audio_limits.remove("dts");
        self.audio_channels.insert("dts".into(), DTS_PASSTHROUGH_MAX_CHANNELS);
        if !self.audio_has("dts") {
            self.audio = if self.audio.is_empty() { "dts".into() } else { format!("{},dts", self.audio) };
        }
        self
    }

    pub fn minus(&self, rows: &[Refusal], build: &str) -> Caps {
        let mut next = self.clone();
        for row in rows.iter().filter(|row| row.watched_on(build)) {
            limit_codec(&mut next, &row.codec, refusal_ceiling(row.channels));
        }
        next
    }
}

/// The running firmware identity a refusal is stored and applied under:
/// `(codename, build)`, or `None` when the set does not name both.
pub fn learning_firmware() -> Option<(String, String)> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(identity) = THREAD_FIRMWARE.with(|slot| slot.borrow().clone()) {
        return identity;
    }
    let info = crate::tv::device::info();
    (!info.codename.is_empty() && !info.build.is_empty())
        .then(|| (info.codename.clone(), info.build.clone()))
}

/// The passthrough half of one attempt, as a pure seam over the boot snapshot: every input the
/// statics and the sound-output reading would supply, passed in, so the whole
/// patch × setting × receiver × trigger matrix is host-testable without a set. Returns the
/// attempt's caps and the trust answer (for the log line).
///
/// Admission only: keeping the DTS row here never by itself sends a burst — the engine sends
/// the PCM core only on its own fresh receiver reading, so a trusted-but-speakers attempt
/// admits the track (for the patch's decoder) without IEC 61937 reaching the set's speakers.
/// `truehd_passthrough` keeps its older rule: set only on a receiver reading.
fn attempt_passthrough(
    mut next: Caps,
    detection: DtsRestoreDetection,
    dts_setting: bool,
    truehd_setting: bool,
    receiver: bool,
    distrust_trigger: bool,
) -> (Caps, DtsRestoreTrust) {
    let trust = dts_restore_trusted(detection, dts_setting, distrust_trigger);
    if receiver {
        if dts_setting {
            next = next.with_dts_passthrough();
        }
        next.truehd_passthrough = truehd_setting;
    } else if trust.is_trusted() {
        // Only `Trusted` admits on patch grounds: `NotTrusted` (known no/disarmed) and
        // `Unknown` (unreadable conf — the patch question is unanswered) both leave the
        // caps alone here. A receiver reading above admits either way, as before: that
        // route rests on the fresh sound-output reading, not on the conf.
        next = next.with_dts_passthrough();
    }
    (next, trust)
}

/// One play attempt's capability value: the write-once boot snapshot less the
/// stored refusals watched on this build. A set that cannot name its firmware
/// applies none. Every route gate and the Jellyfin profile of the attempt read
/// this one value; [`caps`] itself never changes.
pub fn effective_caps(rows: &[Refusal]) -> std::sync::Arc<Caps> {
    let boot = caps();
    let mut next = match learning_firmware() {
        Some((_, build)) if !rows.is_empty() => boot.minus(rows, &build),
        _ => boot.clone(),
    };
    next.audio_converter |= AUDIO_CONVERTER.load(std::sync::atomic::Ordering::Relaxed);
    let dts = DTS_PASSTHROUGH.load(std::sync::atomic::Ordering::Relaxed);
    let truehd = TRUEHD_PASSTHROUGH.load(std::sync::atomic::Ordering::Relaxed);
    if dts || truehd {
        // The reading this attempt uses is the one already in; the nudge keeps the next fresh.
        sound_output::refresh();
        // #50: a detected dts_restore_plus keeps the DTS row for this attempt when the owner
        // turned *DTS to receiver* on — no developer trigger needed (`dtsrestore` now only
        // disarms that trust). This is decided here, not in the boot snapshot `probe` writes,
        // because `probe` runs before the setting is restored from the session; by the first
        // play attempt the setting static above is the owner's. An unreadable conf reaches
        // this as `Unknown` and is logged as such below — degraded, never spent as absent
        // or as detected.
        let detection = dts_restore_detection();
        let (applied, trust) = attempt_passthrough(
            next,
            detection,
            dts,
            truehd,
            sound_output::latest().is_receiver(),
            dtsrestore_distrusted(),
        );
        if detection != DtsRestoreDetection::Absent {
            log_dts_restore_trust(detection, trust);
        }
        next = applied;
    }
    std::sync::Arc::new(next)
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static THREAD_FIRMWARE: std::cell::RefCell<Option<Option<(String, String)>>> =
        const { std::cell::RefCell::new(None) };
}

/// Make [`learning_firmware`] answer `(codename, build)` on this test thread
/// (empty strings model a set that names neither) until the guard drops.
#[cfg(any(test, feature = "test-support"))]
pub fn firmware_on_this_thread_for_test(codename: &str, build: &str) -> FirmwareGuard {
    let identity = (!codename.is_empty() && !build.is_empty())
        .then(|| (codename.to_owned(), build.to_owned()));
    FirmwareGuard(THREAD_FIRMWARE.with(|slot| slot.replace(Some(identity))))
}

#[cfg(any(test, feature = "test-support"))]
pub struct FirmwareGuard(Option<Option<(String, String)>>);

#[cfg(any(test, feature = "test-support"))]
impl Drop for FirmwareGuard {
    fn drop(&mut self) {
        THREAD_FIRMWARE.with(|slot| *slot.borrow_mut() = self.0.take());
    }
}

/// The VP9 bit depth to claim on a set running webOS `major` (0 = unknown). 10 on webOS 1 to 4, the
/// ACB video path, where the dev set (4.x) decoded a 10-bit Profile 2 stream with correct levels and a
/// PQ-tagged one switched the panel to HDR through `player::vp9_hdr`. 8 on every other set: on webOS 5+
/// there is no ACB, so `vp9_hdr` sends nothing, and whether a PQ VP9 stream reaches HDR there is
/// unknown, which means a 10-bit file might direct-play with washed-out colour where the server
/// would have converted it correctly.
pub fn vp9_bit_depth_for(major: u32) -> u32 {
    if (1..=4).contains(&major) {
        10
    } else {
        8
    }
}

/// Read the table once and log what was derived. Called at boot right after `webos::probe`,
/// before anything can fail; safe when the file does not exist (older/odd firmware → assumed).
pub fn probe() {
    let mut measured = false;
    let caps = match std::fs::read_to_string(CAPS_TABLE) {
        Ok(s) => match parse(&s) {
            Some(c) => {
                measured = true;
                let av1_row = if c.av1 {
                    format!(" av1={}x{}@{}", c.av1_row.0, c.av1_row.1, c.av1_row.2)
                } else {
                    String::new()
                };
                let vp9_row = if c.vp9 {
                    format!(" vp9={}x{}@{}", c.vp9_row.0, c.vp9_row.1, c.vp9_row.2)
                } else {
                    String::new()
                };
                let mut c = c;
                c.vp9_bit_depth = vp9_bit_depth_for(crate::tv::device::info().major);
                nj_base::eventlog::log(&format!(
                    "devcaps: hevc={} {}x{} vp9={} av1={} audio={} rows: h264={}x{}@{} hevc={}x{}@{}{vp9_row}{av1_row} vp9bits={} (device table)",
                    c.hevc,
                    c.hevc_max.0,
                    c.hevc_max.1,
                    c.vp9,
                    c.av1,
                    c.audio,
                    c.h264_row.0,
                    c.h264_row.1,
                    c.h264_row.2,
                    c.hevc_row.0,
                    c.hevc_row.1,
                    c.hevc_row.2,
                    c.vp9_bit_depth
                ));
                c
            }
            None => {
                nj_base::eventlog::log(&format!(
                    "devcaps: {CAPS_TABLE} unparseable — assuming the 49SM9000PLA profile"
                ));
                Caps::assumed()
            }
        },
        Err(e) => {
            nj_base::eventlog::log(&format!(
                "devcaps: {CAPS_TABLE} unreadable ({e}) — assuming the 49SM9000PLA profile"
            ));
            Caps::assumed()
        }
    };
    let mut caps = caps;
    // Read the conf in the three states it can end in ([`GstConfRead`]) — never
    // `unwrap_or_default()`, which spent an unreadable file (this process may not read it)
    // as an empty, patch-free one. Record the detection for the per-attempt trust in
    // `effective_caps` (#50), and apply the boot restrictions WITHOUT it: this probe runs
    // before the session restores the owner's *DTS to receiver* setting, so
    // `dts_restore_trusted` cannot be evaluated here yet. The
    // `audio: dts_restore detected=yes trusting=…` line is logged there, with the live
    // answer. An unreadable conf is loud here, once: its ranks are unknown (they withdraw
    // nothing) and its detection degrades to `Unknown(errno)` there.
    let conf = classify_gstconf(std::fs::read_to_string(GSTCOOL_CONF));
    let _ = DTS_RESTORE_DETECTION.set(detection_from_conf(&conf));
    if let GstConfRead::Unreadable(errno) = &conf {
        nj_base::eventlog::log(&format!(
            "devcaps: {GSTCOOL_CONF} unreadable errno={errno} — dts_restore detection unknown (neither patched nor unpatched), audio ranks unknown"
        ));
    }
    // M1 in-process, once per boot: what this process can see of the patch's marker
    // directory (names + errno). Diagnostic only — see `log_markers_boot_line`.
    log_markers_boot_line();
    apply_audio_restrictions_with(&mut caps, &crate::tv::device::info().codename, conf.text(), false);
    if apply_dv_first_picture(&mut caps, &crate::tv::device::info().codename) {
        nj_base::eventlog::log("devcaps: dv-first-picture=idr (this firmware's Dolby Vision splitter takes only an IDR first)");
    }
    // `dvfirstpicture` (a file holding `idr` or `any`) overrides the firmware row for this run: `idr`
    // forces it on, to exercise the landing guard on a set no row names; `any` forces it off, so the
    // no-picture watch can be exercised on a set a row covers.
    match nj_base::devtrig::read("dvfirstpicture").as_deref() {
        Some("idr") => caps.dv_first_picture = DvFirstPicture::IdrOnly,
        Some("any") => caps.dv_first_picture = DvFirstPicture::AnyIrap,
        _ => {}
    }
    nj_base::eventlog::log(&format!(
        "devcaps: audio policy audio={} staged_opus_max={} limits={:?}",
        caps.audio, caps.opus_max_channels, caps.native_audio_limits,
    ));
    let _ = MEASURED.set(measured);
    let _ = CAPS.set(caps);
}

/// Whether [`caps`] reflects THIS set's table or the assumed profile — see [`MEASURED`].
pub fn measured() -> bool {
    *MEASURED.get().unwrap_or(&false)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The dev set's real file, trimmed but formatting-verbatim (the ` : ` spacing, the license
    /// blurb, the fields nothing consumes): the parser has to survive the platform's own
    /// formatting, not a tidied version of it. Full copy captured off the TV 2026-08-10.
    const REAL: &str = r#"{
  "license" : "@@@LICENSE  Copyright (c) 2018 LG Electronics, Inc.  LICENSE@@@",
  "version" : "1.0",
  "videoCodecs" : [
    {
      "name" : "H.264",
      "maxWidth" : 4096,
      "maxHeight" : 2304,
      "maxFrameRate" : 60,
      "maxBitRate" : 50
    },

    {
      "name" : "H.265",
      "maxWidth" : 4096,
      "maxHeight" : 2304,
      "maxFrameRate" : 120,
      "maxBitRate" : 50
    },

    {
      "name" : "HEVC",
      "maxWidth" : 4096,
      "maxHeight" : 2176,
      "maxFrameRate" : 60,
      "maxBitRate" : 50
    },

    {
      "name" : "MPEG2",
      "maxWidth" : 1920,
      "maxHeight" : 1088,
      "maxFrameRate" : 30,
      "maxBitRate" : 40
    },

    {
      "name" : "VP8",
      "maxWidth" : 1920,
      "maxHeight" : 1088,
      "maxFrameRate" : 30,
      "maxBitRate" : 40
    },

    {
      "name" : "VP9",
      "maxWidth" : 4096,
      "maxHeight" : 2304,
      "maxFrameRate" : 60,
      "maxBitRate" : 50
    }
  ],
  "audioCodecs" : [
    {
      "name" : "MPEG",
      "channels" : 2
    },

    {
      "name" : "AAC",
      "channels" : 6
    },

    {
      "name" : "AC3",
      "channels" : 6
    },

    {
      "name" : "EAC3",
      "channels" : 8
    },

    {
      "name" : "DTS",
      "channels" : 6
    },

    {
      "name" : "FLAC",
      "channels" : 6
    }
  ]
}"#;

    #[test]
    fn reads_the_dev_sets_real_table() {
        let c = parse(REAL).expect("the real table parses");
        assert!(c.hevc && c.vp9);
        // the dev set's VP9 row is its own bound, not folded into the shared one
        assert_eq!(c.vp9_row, (4096, 2304, 60));
        // H.265 (4096x2304) merged with HEVC (4096x2176) by min — NOT either row verbatim.
        assert_eq!(c.hevc_max, (4096, 2176));
        // the per-codec rows, frame rate included: H.264 is one row; "H.265"+"HEVC" MIN-merge
        // to 4096x2176@60 (the 120 on the H.265 row loses to the HEVC row's 60)
        assert_eq!(c.h264_row, (4096, 2304, 60));
        assert_eq!(c.hevc_row, (4096, 2176, 60));
        // a table with no AV1 row leaves the AV1 capability off, with no bound stated
        assert!(!c.av1 && c.av1_row == (0, 0, 0));
        // a fractional cap is a CEILING the stream must fit under: 59.94 reads as 60, never 59
        let frac = parse(r#"{"videoCodecs":[{"name":"H.264","maxWidth":1920,"maxHeight":1088,"maxFrameRate":59.94}]}"#).unwrap();
        assert_eq!(frac.h264_row, (1920, 1088, 60));
        // FLAC/MPEG are in the table but not in the pipeline's decode set; the subset keeps
        // DP_AUDIO_CODECS's own order, not the table's.
        assert_eq!(c.audio, "aac,ac3,eac3,dts");
    }

    /// PMS names DTS `dca` (every DTS entry in the profiles shipped with PMS spells it so); the
    /// pipeline and the device table say `dts`. Both spellings must reach the same answer.
    #[test]
    fn pms_spelling_dca_is_dts_for_membership_and_channel_bounds() {
        let caps = parse(REAL).unwrap();
        assert!(caps.audio_supports("dca", 6));
        assert!(caps.audio_supports("dca", 8), "a DTS-HD 7.1 source is fed as its 5.1 core");
        assert!(!caps.audio_supports("dca", 0));
        assert!(caps.audio_supports("DCA", 6), "case folds too");
        assert!(caps.audio_supports("ec-3", 8), "ec-3 is eac3");
        assert!(!Caps::assumed().audio_has("dca"));
        assert_eq!(audio_codec_id("DCA"), "dts");
        assert_eq!(audio_codec_id("AC3"), "ac3");
    }

    /// Forced mode admits DTS only on table evidence (a DTS row with channels), but skips the
    /// channel ceiling.
    #[test]
    fn forced_dts_needs_a_table_row_but_no_channel_ceiling() {
        let caps = parse(REAL).unwrap();
        assert!(caps.forced_feeds_audio("dca"));
        assert!(caps.forced_feeds_audio("dts"));
        assert!(caps.forced_supports_audio("dca", 8));
        assert!(!Caps::assumed().forced_feeds_audio("dca"));
        assert!(!Caps::assumed().forced_feeds_audio("dts"));
        let no_row = parse(&REAL.replace("DTS", "WMA")).unwrap();
        assert!(!no_row.forced_feeds_audio("dca"));
        for c in ["aac", "ac3", "eac3", "EAC3"] {
            assert!(Caps::assumed().forced_feeds_audio(c), "{c}");
        }
        assert!(!Caps::assumed().forced_feeds_audio("truehd"));
    }

    /// A DTS stream is fed as its core, at most 5.1: a decoder that takes a full core takes any
    /// DTS source, and is advertised so; a narrower decoder or a learned refusal still bounds it.
    #[test]
    fn dts_is_judged_by_its_core_width() {
        assert_eq!(fed_audio_channels("dca", 8), 6);
        assert_eq!(fed_audio_channels("dts", 2), 2);
        assert_eq!(fed_audio_channels("dts", 0), 0);
        assert_eq!(fed_audio_channels("eac3", 8), 8);
        assert_eq!(source_channel_ceiling("dts", 6), 8);
        assert_eq!(source_channel_ceiling("dts", 2), 2);
        assert_eq!(source_channel_ceiling("ac3", 6), 6);
        let stereo = parse(&REAL.replace("\"name\" : \"DTS\",\n      \"channels\" : 6",
            "\"name\" : \"DTS\",\n      \"channels\" : 2")).unwrap();
        assert!(stereo.audio_supports("dts", 2));
        assert!(!stereo.audio_supports("dts", 6));
        assert!(!stereo.audio_supports("dts", 8), "a 5.1 core does not fit a stereo decoder");
        let refused = parse(REAL).unwrap().without_audio("dts", 8);
        assert!(!refused.audio_supports("dts", 8));
        assert!(!refused.forced_supports_audio("dts", 8));
        assert!(refused.audio_supports("dts", 2));
    }

    #[test]
    fn dts_requires_an_explicit_device_row() {
        assert!(parse(REAL).unwrap().audio_has("dts"));
        assert!(!Caps::assumed().audio_has("dts"));
        assert!(!parse(&REAL.replace("DTS", "WMA")).unwrap().audio_has("dts"));
    }

    #[test]
    fn audio_limits_retain_and_merge_the_devices_channel_bounds() {
        let caps = parse(REAL).unwrap();
        assert!(caps.audio_supports("dts", 6));
        assert!(caps.audio_supports("dts", 8), "fed as its 5.1 core");
        assert!(!caps.audio_supports("dts", 0));
        assert!(caps.audio_supports("aac", 2));
        assert!(caps.audio_supports("aac", 6));
        assert!(!caps.audio_supports("aac", 8));
        assert!(caps.audio_supports("eac3", 8));
        let merged = parse(&REAL.replace("\"name\" : \"FLAC\"", "\"name\" : \"EAC3\"" )).unwrap();
        assert!(!merged.audio_supports("eac3", 8));
        let unbounded = parse(&REAL.replace("\"channels\" : 6", "\"channels\" : 0")).unwrap();
        assert!(!unbounded.audio_has("dts"));
        assert!(!Caps::assumed().audio_supports("truehd", 6));
    }

    /// The merge is per-AXIS min, not a pick of the smaller row: a table whose duplicate rows
    /// each win one axis must combine into the bound neither row states alone. (The roomier
    /// H.264 row is there because an h264-less table is rejected whole — and it must not win
    /// an axis back from the hevc merge.)
    #[test]
    fn duplicate_rows_merge_by_min_on_every_axis() {
        let c = parse(
            r#"{"videoCodecs":[
                {"name":"H.264","maxWidth":4096,"maxHeight":2304},
                {"name":"H.265","maxWidth":3000,"maxHeight":2304},
                {"name":"HEVC","maxWidth":4096,"maxHeight":2176}
            ]}"#,
        )
        .unwrap();
        assert_eq!(c.hevc_max, (3000, 2176));
    }

    /// The issue-#22 shape the first cut of this module REINTRODUCED: a 4K HEVC decoder beside
    /// 1080p-limited AVC. Bounding at the HEVC rows alone ("HEVC is the tighter decoder" — a
    /// dev-set fact asserted as universal) advertised a `*`-scoped 3840x2160, and PMS would
    /// direct-play 4K H.264 onto the 1080p decoder. The bound is the min across BOTH.
    #[test]
    fn the_bound_is_the_min_across_both_decoders_not_the_hevc_rows_alone() {
        let c = parse(
            r#"{"videoCodecs":[
                {"name":"H.264","maxWidth":1920,"maxHeight":1088},
                {"name":"HEVC","maxWidth":3840,"maxHeight":2160}
            ]}"#,
        )
        .unwrap();
        assert!(c.hevc);
        assert_eq!(c.hevc_max, (1920, 1088));
    }

    /// A row that omits its dimensions says nothing — it must not zero out the rows that spoke.
    #[test]
    fn a_dimensionless_duplicate_does_not_erase_the_stated_bound() {
        let c = parse(
            r#"{"videoCodecs":[
                {"name":"H.264","maxWidth":4096,"maxHeight":2304},
                {"name":"HEVC","maxWidth":4096,"maxHeight":2176},
                {"name":"H.265"}
            ]}"#,
        )
        .unwrap();
        assert_eq!(c.hevc_max, (4096, 2176));
    }

    /// The issue-#22 case this module exists for: a SoC whose table has no HEVC row. The width/
    /// height bound must then come from the H.264 row — telling PMS 3840 wide on a 1080p-only
    /// decoder would direct-play 4K H.264 onto hardware that cannot play it.
    #[test]
    fn a_soc_without_hevc_bounds_at_its_h264_row() {
        let c = parse(
            r#"{"videoCodecs":[{"name":"H.264","maxWidth":1920,"maxHeight":1088}],
                "audioCodecs":[{"name":"AAC","channels":2}]}"#,
        )
        .unwrap();
        assert!(!c.hevc);
        assert_eq!(c.hevc_max, (1920, 1088));
        assert_eq!(c.audio, "aac");
    }

    /// Codec-name matching survives the spelling variants firmwares use: case, dots, dashes
    /// ("EAC3" here, "E-AC3" elsewhere in LG's own configs).
    #[test]
    fn codec_names_match_case_and_punctuation_insensitively() {
        let c = parse(
            r#"{"videoCodecs":[{"name":"H264","maxWidth":3840,"maxHeight":2160},
                              {"name":"h265","maxWidth":3840,"maxHeight":2160}],
                "audioCodecs":[{"name":"aAc"},{"name":"Ac-3"},{"name":"E-AC3"}]}"#,
        )
        .unwrap();
        assert!(c.hevc);
        assert_eq!(c.audio, "aac,ac3,eac3");
    }

    /// Garbage in must not panic AND must not half-parse: every unusable input lands on None so
    /// probe() falls back to the assumed profile whole — never spliced with it, which is how a
    /// misread once logged assumed numbers under the "(device table)" provenance tag. This runs
    /// during boot.
    #[test]
    fn garbage_and_vacuous_tables_are_none_not_a_panic() {
        for bad in [
            "",
            "not json at all",
            "{",
            "{}",
            r#"{"videoCodecs":[]}"#,
            r#"{"videoCodecs":"nope"}"#,
            // no H.264 row (every webOS SoC decodes it — a misread, not a VP9-only television)
            r#"{"videoCodecs":[{"name":"VP9","maxWidth":3840,"maxHeight":2160}]}"#,
            // rows, but no stated bound on an axis — half a table is not a device profile
            r#"{"videoCodecs":[{"name":"H.264"}]}"#,
            r#"{"videoCodecs":[{"name":"H.264","maxWidth":1920}]}"#,
        ] {
            assert!(parse(bad).is_none(), "input {bad:?}");
        }
    }

    /// A parsed table whose audio rows miss every direct-playable codec falls back to the full
    /// set: that is a misread (every webOS SoC decodes AAC), and misreads must degrade to
    /// yesterday's behavior, not to a client that transcodes all audio.
    #[test]
    fn an_empty_audio_intersection_falls_back_to_the_full_dp_set() {
        let c = parse(
            r#"{"videoCodecs":[{"name":"H.264","maxWidth":1920,"maxHeight":1088}],
                "audioCodecs":[{"name":"DTS"},{"name":"WMA"}]}"#,
        )
        .unwrap();
        assert_eq!(c.audio, "aac,ac3,eac3");
    }

    /// The fallback IS yesterday's constants — the values the app asserted for every device
    /// before this module existed (the profile-string pin in plex/transcoder.rs is the other
    /// half of this contract).
    #[test]
    fn the_assumed_profile_is_todays_constants() {
        let c = Caps::assumed();
        assert!(c.hevc);
        assert_eq!(c.hevc_max, (3840, 2176));
        assert_eq!(c.audio, "aac,ac3,eac3");
    }

    /// An AV1 row is a capability bit with its own bound, and it does not move the shared
    /// bound: `hevc_max` is what the table says without the AV1 row. The row's nested
    /// `restrictions` array and `maxBitRate` are unknown fields to this parser and must parse
    /// through without touching the row's own dimensions. Synthetic table, not a device file.
    #[test]
    fn an_av1_row_sets_the_av1_capability_and_its_bound() {
        let base = r#"{"videoCodecs":[
                {"name":"H.264","maxWidth":1920,"maxHeight":1080,"maxFrameRate":60},
                {"name":"HEVC","maxWidth":3840,"maxHeight":2160,"maxFrameRate":60}
            ]}"#;
        let with_av1 = r#"{"videoCodecs":[
                {"name":"H.264","maxWidth":1920,"maxHeight":1080,"maxFrameRate":60},
                {"name":"HEVC","maxWidth":3840,"maxHeight":2160,"maxFrameRate":60},
                {"name":"AV1","maxWidth":3840,"maxHeight":2160,"maxFrameRate":60,
                 "maxBitRate":50,
                 "restrictions":[{"mode":"x","maxWidth":1920,"maxHeight":1088,"maxFrameRate":60}]}
            ]}"#;
        let c = parse(with_av1).expect("a table with an AV1 row parses");
        assert!(c.av1);
        assert_eq!(c.av1_row, (3840, 2160, 60));
        assert_eq!(c.hevc_max, parse(base).unwrap().hevc_max);
    }

    /// Duplicate AV1 rows MIN-merge per axis like the other decoders' duplicates do: the
    /// roomier 8K row cannot win an axis back from the 4K one.
    #[test]
    fn duplicate_av1_rows_merge_to_the_minimum() {
        let c = parse(
            r#"{"videoCodecs":[
                {"name":"H.264","maxWidth":1920,"maxHeight":1080},
                {"name":"AV1","maxWidth":3840,"maxHeight":2160,"maxFrameRate":60},
                {"name":"AV1","maxWidth":7680,"maxHeight":4320,"maxFrameRate":30}
            ]}"#,
        )
        .unwrap();
        assert!(c.av1);
        assert_eq!(c.av1_row, (3840, 2160, 30));
    }

    /// The AV1 row is not an H.264 row: a table with AV1 and no H.264 is rejected whole, the
    /// same rule every table without H.264 follows, so AV1 can never be the only thing a
    /// misread table claims.
    #[test]
    fn an_av1_only_table_is_still_rejected() {
        assert!(parse(r#"{"videoCodecs":[{"name":"AV1","maxWidth":3840,"maxHeight":2160}]}"#).is_none());
    }

    /// The fallback never claims AV1: an unreadable table, or a table that lacks the row, keeps
    /// AV1 a server transcode, exactly as before this capability existed.
    #[test]
    fn assumed_never_claims_av1() {
        let c = Caps::assumed();
        assert!(!c.av1);
        assert_eq!(c.av1_row, (0, 0, 0));
    }

    /// A VP9 row is a capability bit with its own bound, like AV1's: duplicate rows MIN-merge per
    /// axis, and it never moves the shared bound (`hevc_max`) the other codecs derive from.
    #[test]
    fn a_vp9_row_sets_the_vp9_capability_and_its_bound() {
        let base = r#"{"videoCodecs":[
                {"name":"H.264","maxWidth":1920,"maxHeight":1080,"maxFrameRate":60}
            ]}"#;
        let with_vp9 = r#"{"videoCodecs":[
                {"name":"H.264","maxWidth":1920,"maxHeight":1080,"maxFrameRate":60},
                {"name":"VP9","maxWidth":3840,"maxHeight":2160,"maxFrameRate":60},
                {"name":"VP9","maxWidth":4096,"maxHeight":2304,"maxFrameRate":30}
            ]}"#;
        let c = parse(with_vp9).expect("a table with a VP9 row parses");
        assert!(c.vp9);
        assert_eq!(c.vp9_row, (3840, 2160, 30));
        assert_eq!(c.hevc_max, parse(base).unwrap().hevc_max);
        let without = parse(base).unwrap();
        assert!(!without.vp9 && without.vp9_row == (0, 0, 0));
    }

    /// The fallback never claims VP9 either: VP9 direct play is gated on the table's own row, so
    /// an unreadable table keeps VP9 a server job, as it was before the gate existed.
    #[test]
    fn assumed_never_claims_vp9() {
        let c = Caps::assumed();
        assert!(!c.vp9);
        assert_eq!(c.vp9_row, (0, 0, 0));
    }

    /// 10-bit VP9 is claimed only on the webOS 4 family (the ACB path it was measured on); an unknown
    /// release, webOS 5+ and the assumed profile all say 8.
    #[test]
    fn vp9_bit_depth_is_ten_only_where_it_was_measured() {
        assert_eq!(vp9_bit_depth_for(0), 8, "unknown release");
        for major in 1..=4 {
            assert_eq!(vp9_bit_depth_for(major), 10, "webOS {major}");
        }
        for major in [5, 6, 7, 8, 9, 10, 11, 25] {
            assert_eq!(vp9_bit_depth_for(major), 8, "webOS {major}");
        }
        assert_eq!(Caps::assumed().vp9_bit_depth, 8);
        assert_eq!(parse(REAL).unwrap().vp9_bit_depth, 8, "parse() alone never claims it; probe() sets it");
    }
    /// C3 is staged: the payload path alone must not opt normal/forced routing in
    /// before the firmware and successful-retry refusal policy is integrated.
    #[test]
    fn opus_is_withheld_until_recovery_is_integrated() {
        let mut table: serde_json::Value = serde_json::from_str(REAL).unwrap();
        table["audioCodecs"].as_array_mut().unwrap().push(serde_json::json!({
            "name": "OPUS", "channels": 8,
        }));
        for caps in [Caps::assumed(), parse(&table.to_string()).unwrap()] {
            assert!(!caps.audio_has("opus"));
            assert!(!caps.forced_feeds_audio("opus"));
            for channels in [0, 1, 2, 6, 8] {
                assert!(!caps.audio_supports("opus", channels));
            }
        }
    }

    #[test]
    fn opus_candidate_requires_a_valid_audio_table_and_never_exceeds_stereo() {
        assert!(!Caps::assumed().native_opus_supports(2));
        let caps = parse(REAL).unwrap();
        assert!(caps.native_opus_supports(1) && caps.native_opus_supports(2));
        for channels in [-1, 0, 3, 6, 8] { assert!(!caps.native_opus_supports(channels)); }
        let mut table: serde_json::Value = serde_json::from_str(REAL).unwrap();
        table["audioCodecs"] = serde_json::json!([]);
        assert!(!parse(&table.to_string()).unwrap().native_opus_supports(1));
        table["audioCodecs"] = serde_json::json!([{"name":"AAC", "channels":6}, {"name":"Opus", "channels":1}]);
        let mono = parse(&table.to_string()).unwrap();
        assert!(mono.native_opus_supports(1) && !mono.native_opus_supports(2));
    }

    #[test]
    fn audio_ranks_only_remove_and_require_positive_exclusion_evidence() {
        let table = parse(REAL).unwrap();
        for conf in ["", "[other]\navdec_dca=0", "[rank]\navdec_dca=unknown", "[rank]\n#avdec_dca=0"] {
            let mut caps = table.clone();
            apply_audio_restrictions(&mut caps, "unmeasured", conf);
            assert_eq!(caps, table, "unknown ranks cannot alter capabilities");
        }
        let mut caps = table.clone();
        apply_audio_restrictions(&mut caps, "unmeasured", "[rank]\navdec_dca=0\nopusdec=0\n[sw_decoder]\navdec_opus=-1");
        assert!(!caps.audio_has("dts") && !caps.forced_feeds_audio("dca"));
        assert!(!caps.native_opus_supports(1));
        let mut on = table.clone();
        apply_audio_restrictions(&mut on, "unmeasured", "[rank]\nopusdec=0\n[sw_decoder]\navdec_opus=256");
        assert_eq!(on, table, "one enabled decoder suffices; positive ranks add nothing");
        assert_eq!(parse_gst_ranks("[rank]\n opusdec = 0\n[sw_decoder]\nopusdec=64").get("opusdec"), Some(&64));
    }

    /// webOS 11 (a 2025 QNED, 11.0.0) ranks its libav fallbacks off and decodes AAC, AC-3 and
    /// E-AC-3 with OpenMAX decoders the file never names. Those software ranks alone must not
    /// withdraw the codecs — AC-3 is what the converter writes, so withdrawing it refused every
    /// conversion. A hardware decoder that IS named and ranked off still withdraws its codec.
    #[test]
    fn software_ranks_alone_never_withdraw_a_hardware_audio_codec() {
        let table = parse(REAL).unwrap();
        let webos11 = "[rank]\navenc_ac3=0\navenc_eac3=0\n[sw_decoder]\navdec_aac=0\navdec_ac3=0\navdec_eac3=0\nvorbisdec=0\n";
        let mut caps = table.clone();
        apply_audio_restrictions(&mut caps, "queue-qausui", webos11);
        for codec in ["aac", "ac3", "eac3"] {
            assert_eq!(caps.audio_has(codec), table.audio_has(codec), "{codec} stays as the table says");
            assert!(!caps.native_audio_limits.contains_key(codec), "{codec}");
        }
        assert_eq!(caps.native_audio_limits.get("vorbis"), Some(&0), "a software-only codec is still read from its ranks");

        let mut off = table.clone();
        apply_audio_restrictions(&mut off, "unmeasured", "[rank]\nac3_audiodec=0\n[sw_decoder]\navdec_ac3=0\navdec_eac3=0");
        assert_eq!(off.native_audio_limits.get("ac3"), Some(&0), "a named hardware decoder ranked off withdraws");
        let mut fallback = table.clone();
        apply_audio_restrictions(&mut fallback, "unmeasured", "[rank]\nac3_audiodec=0\n[sw_decoder]\navdec_ac3=256");
        assert!(!fallback.native_audio_limits.contains_key("ac3"), "a software decoder ranked on still suffices");
    }

    #[test]
    fn dv_first_picture_c1_and_cx_families_take_only_an_idr() {
        for codename in ["kisscurl-koli", "Kisscurl-Koli", "jhericurl-jervisbay"] {
            let mut c = Caps::assumed();
            assert_eq!(c.dv_first_picture, DvFirstPicture::AnyIrap, "a table read promises any IRAP");
            assert!(apply_dv_first_picture(&mut c, codename), "{codename}");
            assert_eq!(c.dv_first_picture, DvFirstPicture::IdrOnly, "{codename}");
            // The row takes away nothing else.
            assert_eq!(c, Caps { dv_first_picture: DvFirstPicture::IdrOnly, ..Caps::assumed() });
        }
    }

    #[test]
    fn dv_first_picture_5_6_2_and_unknown_families_take_any_irap() {
        for codename in ["jhericurl-jimna", "goldilocks2-grampians", "unmeasured", ""] {
            let mut c = Caps::assumed();
            assert!(!apply_dv_first_picture(&mut c, codename), "{codename:?}");
            assert_eq!(c.dv_first_picture, DvFirstPicture::AnyIrap, "{codename:?}");
        }
    }

    /// Issue #50: dts_restore_plus binds a gstcool.conf with `adecswitch=320`. `apply…_with` keeps
    /// DTS for a caller that trusts it (the matrix below computes that trust), and never changes a
    /// set whose own DTS decoder LG ranks in.
    #[test]
    fn dts_restore_plus_keeps_dts_only_when_trusted_and_only_where_lg_ranked_it_out() {
        // LG's own lines on a webOS 25 set without DTS, and a C3 (webOS 11.2) that has it.
        const NO_DTS: &str = "[rank]\ndts_audiodec=0\n[sw_decoder]\navdec_dca=0\n";
        const C3: &str = "[rank]\ndts_audiodec=290\n[sw_decoder]\navdec_dca=0\n";
        const RESTORED: &str = "[rank]\ndts_audiodec=0\n[sw_decoder]\navdec_dca=0\navdec_truehd=310\nadecswitch=320\n";
        assert!(!dts_restore_active(NO_DTS) && !dts_restore_active(C3));
        assert!(dts_restore_active(RESTORED));
        assert!(!dts_restore_active("[sw_decoder]\nadecswitch=0\n"), "rank 0 is its kill switch");
        let has_dts = |conf: &str, trust: bool| {
            let mut caps = parse(REAL).unwrap();
            apply_audio_restrictions_with(&mut caps, "unmeasured", conf, trust);
            caps.audio_has("dts")
        };
        assert!(parse(REAL).unwrap().audio_has("dts"), "the fixture's table lists DTS");
        assert!(!has_dts(NO_DTS, true), "no dts_restore_plus: LG's ranks stand");
        assert!(has_dts(C3, false), "LG's own decoder: nothing to restore");
        assert!(!has_dts(RESTORED, false), "untrusted: LG's ranks still withdraw DTS here");
        assert!(has_dts(RESTORED, true));
    }

    /// Issue #50 trust matrix: patch detected/absent/unknown × *DTS to receiver* on/off ×
    /// the `dtsrestore` trigger (now the inverse override). Only detected + setting on +
    /// trigger off trusts the patch — and that case must keep the DTS row no trigger-armed run
    /// needed first. Unknown (unreadable conf) is its own answer in every cell.
    #[test]
    fn dts_restore_trust_matrix_patch_setting_trigger() {
        use DtsRestoreDetection as Det;
        use DtsRestoreTrust as Trust;
        const NO_DTS: &str = "[rank]\ndts_audiodec=0\n[sw_decoder]\navdec_dca=0\n";
        const RESTORED: &str = "[rank]\ndts_audiodec=0\n[sw_decoder]\navdec_dca=0\nadecswitch=320\n";
        // The predicate itself: all twelve detection × setting × trigger combinations.
        for (detection, setting, trigger, want) in [
            (Det::Absent, false, false, Trust::NotTrusted),
            (Det::Absent, false, true, Trust::NotTrusted),
            (Det::Absent, true, false, Trust::NotTrusted),
            (Det::Absent, true, true, Trust::NotTrusted),
            (Det::Detected, false, false, Trust::NotTrusted),
            (Det::Detected, false, true, Trust::NotTrusted),
            (Det::Detected, true, false, Trust::Trusted),
            (Det::Detected, true, true, Trust::NotTrusted),
            (Det::Unknown(13), false, false, Trust::Unknown),
            (Det::Unknown(13), false, true, Trust::Unknown),
            (Det::Unknown(13), true, false, Trust::Unknown),
            (Det::Unknown(13), true, true, Trust::Unknown),
        ] {
            assert_eq!(
                dts_restore_trusted(detection, setting, trigger),
                want,
                "detection={detection:?} setting={setting} trigger={trigger}",
            );
        }
        // The same matrix through the restrictions, on a table that lists DTS and ranks that
        // withdraw it: the row survives only in the one trusted cell.
        let kept = |conf: &str, setting_on: bool, trigger_on: bool| {
            let detection = detection_from_conf(&GstConfRead::Read(conf.to_owned()));
            let trust = dts_restore_trusted(detection, setting_on, trigger_on);
            let mut caps = parse(REAL).unwrap();
            apply_audio_restrictions_with(&mut caps, "unmeasured", conf, trust.is_trusted());
            caps.audio_has("dts")
        };
        assert!(
            kept(RESTORED, true, false),
            "patch + DTS to receiver on + trigger off keeps DTS (#50)"
        );
        assert!(
            !kept(RESTORED, true, true),
            "the trigger now disarms the trust, it does not grant it"
        );
        assert!(!kept(RESTORED, false, false), "no setting, no trust");
        assert!(!kept(RESTORED, false, true));
        assert!(!kept(NO_DTS, true, false), "no patch: LG's ranks stand");
        assert!(!kept(NO_DTS, true, true));
        assert!(!kept(NO_DTS, false, false));
        assert!(!kept(NO_DTS, false, true));
        // The detected/absent above both came through a *read* conf; an absent file reads
        // identically to the read-without-`adecswitch` case (a definite `Absent`), which is
        // the cell the trust matrix names `Det::Absent`.
        assert_eq!(
            detection_from_conf(&GstConfRead::Absent),
            Det::Absent,
            "a missing conf file is a definite no, the one unread case that may mean it"
        );
    }

    /// The boot conf read in its three cases, classified without touching the real file:
    /// `Read` carries the text and decides on `adecswitch`, `Absent` (`ENOENT`) is a definite
    /// "not patched", and `Unreadable(errno)` keeps its errno and degrades the detection to
    /// `Unknown(errno)` — never `Absent` (the old `unwrap_or_default()` bug: an unreadable
    /// conf spent as an empty, patch-free one) and never `Detected`.
    #[test]
    fn gstconf_read_distinguishes_read_absent_and_unreadable() {
        use DtsRestoreDetection as Det;
        const PATCHED: &str = "[sw_decoder]\nadecswitch=320\n";
        const STOCK: &str = "[rank]\ndts_audiodec=0\n";
        // Read: the payload survives verbatim and decides on its ranks line.
        let read = classify_gstconf(Ok(PATCHED.to_owned()));
        assert_eq!(read, GstConfRead::Read(PATCHED.to_owned()));
        assert_eq!(read.text(), PATCHED);
        assert_eq!(detection_from_conf(&read), Det::Detected);
        let stock = classify_gstconf(Ok(STOCK.to_owned()));
        assert_eq!(detection_from_conf(&stock), Det::Absent, "read, no adecswitch: not patched");
        // Absent: ENOENT (raw errno 2) is the one unread case that IS a definite no.
        let absent = classify_gstconf(Err(std::io::Error::from_raw_os_error(2)));
        assert_eq!(absent, GstConfRead::Absent);
        assert_eq!(absent.text(), "", "no ranks to apply");
        assert_eq!(detection_from_conf(&absent), Det::Absent);
        // Unreadable: EACCES (raw errno 13) keeps its errno and is neither patched nor not.
        let unreadable = classify_gstconf(Err(std::io::Error::from_raw_os_error(13)));
        assert_eq!(unreadable, GstConfRead::Unreadable(13));
        assert_eq!(unreadable.text(), "", "unknown ranks alter nothing — but the variant remembers");
        assert_eq!(detection_from_conf(&unreadable), Det::Unknown(13));
        assert_ne!(detection_from_conf(&unreadable), Det::Absent, "unreadable is not 'not patched'");
        assert_ne!(detection_from_conf(&unreadable), Det::Detected, "unreadable is not 'patched'");
        // A synthetic permission error classifies the same way by kind, not by host file
        // (its errno is the EACCES above when the OS supplies one; the kind is the fact).
        let denied = classify_gstconf(Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied)));
        assert!(matches!(denied, GstConfRead::Unreadable(_)), "{denied:?}");
        assert!(matches!(detection_from_conf(&denied), Det::Unknown(_)), "{denied:?}");
    }

    /// The propagation to the decision: an unreadable conf degrades `dts_restore_trusted` to
    /// `Unknown` and admits nothing on patch grounds — distinct from `Absent`'s
    /// `NotTrusted` in the answer, identical in admitting nothing — while a *detected* patch
    /// admits exactly as before. A fresh receiver reading still admits under any detection:
    /// that route rests on the sound-output reading, not on the conf.
    #[test]
    fn unreadable_conf_degrades_trust_to_unknown_never_admits_on_patch_ground() {
        use DtsRestoreDetection as Det;
        use DtsRestoreTrust as Trust;
        const NO_DTS: &str = "[rank]\ndts_audiodec=0\n[sw_decoder]\navdec_dca=0\n";
        let mut base = parse(REAL).unwrap();
        apply_audio_restrictions_with(&mut base, "unmeasured", NO_DTS, false);
        assert!(!base.audio_has("dts"), "boot caps withdrew DTS on LG's ranks");
        // Unknown + setting on + no receiver: trust Unknown, caps untouched.
        let (out, trust) = attempt_passthrough(base.clone(), Det::Unknown(13), true, false, false, false);
        assert_eq!(trust, Trust::Unknown);
        assert_eq!(out, base, "unknown admits nothing on patch grounds");
        // Absent in the same cell: the known-no answer, also admitting nothing.
        let (out, trust) = attempt_passthrough(base.clone(), Det::Absent, true, false, false, false);
        assert_eq!(trust, Trust::NotTrusted, "absent is a definite no, not an unknown");
        assert_eq!(out, base);
        // Detected in the same cell: Trusted, the row is kept as before.
        let (out, trust) = attempt_passthrough(base.clone(), Det::Detected, true, false, false, false);
        assert_eq!(trust, Trust::Trusted);
        assert!(out.audio_has("dts"));
        // Unknown + a receiver reading: the receiver route admits regardless of the conf.
        let (out, trust) = attempt_passthrough(base.clone(), Det::Unknown(13), true, false, true, false);
        assert_eq!(trust, Trust::Unknown, "the trust answer stays unknown");
        assert!(out.audio_has("dts"), "but the receiver reading admits on its own evidence");
    }

    /// **Fail-open, written down.** A conf that names only `adecswitch=320` — no decoder
    /// element ranked in, nothing proving the plugin loaded — still counts as detected, and
    /// with the setting on the DTS row is kept. That is the owner's accepted opt-in risk on
    /// a rooted set with a working patch: a partial patch can leave the track silent, with
    /// no Load refusal for the recovery to act on. This test pins that as a decision (see
    /// `dts_restore_trusted`), not as an accident of the rank check; the safeguard is the
    /// setting copy's silence warning and the `evidence=gstcool adecswitch>0` log line.
    #[test]
    fn a_detected_patch_is_trusted_on_the_conf_alone_fail_open_by_decision() {
        // LG ranks every DTS decoder out and names no software decoder at all: the conf
        // alone, with its one `adecswitch` line, is the entire evidence.
        const PARTIAL: &str = "[rank]\ndts_audiodec=0\n[sw_decoder]\nadecswitch=320\n";
        assert!(dts_restore_active(PARTIAL), "the rank line is the detection evidence");
        let detection = detection_from_conf(&GstConfRead::Read(PARTIAL.to_owned()));
        let trust = dts_restore_trusted(detection, true, false);
        assert_eq!(trust, DtsRestoreTrust::Trusted, "patch + setting on + trigger off trusts, on the conf alone");
        let mut caps = parse(REAL).unwrap();
        apply_audio_restrictions_with(&mut caps, "unmeasured", PARTIAL, trust.is_trusted());
        assert!(caps.audio_has("dts"), "fail-open: the row is kept even for a partial patch");
    }

    /// The `effective_caps` passthrough half, through its pure seam: all sixteen
    /// patch × setting × receiver × trigger combinations (the required 2×2×2 at trigger
    /// off, plus the trigger-on row). The row is kept exactly when the setting is on and
    /// (a receiver is read **or** the patch is trusted); with no receiver and no trust the
    /// caps come back byte-identical — no admission, hence no burst route at all.
    #[test]
    fn attempt_passthrough_matrix_patch_setting_receiver_trigger() {
        use DtsRestoreDetection as Det;
        const NO_DTS: &str = "[rank]\ndts_audiodec=0\n[sw_decoder]\navdec_dca=0\n";
        let mut base = parse(REAL).unwrap();
        apply_audio_restrictions_with(&mut base, "unmeasured", NO_DTS, false);
        assert!(!base.audio_has("dts") && !base.dts_passthrough, "boot caps withdrew DTS");
        for detection in [Det::Absent, Det::Detected, Det::Unknown(13)] {
            for setting in [false, true] {
                for receiver in [false, true] {
                    for trigger in [false, true] {
                        let trust = dts_restore_trusted(detection, setting, trigger);
                        let (out, got_trust) = attempt_passthrough(
                            base.clone(),
                            detection,
                            setting,
                            false,
                            receiver,
                            trigger,
                        );
                        let tag = format!(
                            "detection={detection:?} setting={setting} receiver={receiver} trigger={trigger}"
                        );
                        assert_eq!(got_trust, trust, "{tag}");
                        let want = setting && (receiver || trust.is_trusted());
                        assert_eq!(out.audio_has("dts"), want, "{tag}");
                        assert_eq!(out.dts_passthrough, want, "{tag}");
                        if want {
                            assert!(out.audio_supports("dts", 6), "{tag}: admitted at 5.1");
                        }
                        if !receiver && !trust.is_trusted() {
                            assert_eq!(out, base, "{tag}: no admission — caps unchanged");
                        }
                        assert!(!out.truehd_passthrough, "{tag}: TrueHD setting was off");
                    }
                }
            }
        }
        // The named cells, spelled out:
        let kept = |detection: Det, setting: bool, receiver: bool, trigger: bool| {
            attempt_passthrough(base.clone(), detection, setting, false, receiver, trigger)
                .0
                .audio_has("dts")
        };
        assert!(kept(Det::Detected, true, true, false), "patch + setting + receiver keeps DTS");
        assert!(
            kept(Det::Detected, true, false, false),
            "trusted patch keeps DTS without a receiver reading"
        );
        assert!(!kept(Det::Detected, false, true, false), "patch + setting off: DTS gone");
        assert!(kept(Det::Absent, true, true, false), "no patch + receiver: unchanged behaviour keeps it");
        assert!(!kept(Det::Absent, true, false, false), "no patch, no receiver: DTS gone, no burst route");
        assert!(
            !kept(Det::Unknown(13), true, false, false),
            "unreadable conf + no receiver: unknown admits nothing on patch grounds"
        );
        assert!(
            kept(Det::Unknown(13), true, true, false),
            "unreadable conf + receiver: the receiver reading still admits, as before"
        );
        assert!(
            kept(Det::Detected, true, true, true),
            "the trigger disarms only the trust admission; a receiver reading still admits, as before"
        );
        assert!(!kept(Det::Detected, true, false, true), "trigger on + no receiver: the trust admission is gone");
        // TrueHD keeps its receiver-only rule inside the same seam.
        let (out, _) = attempt_passthrough(base.clone(), Det::Detected, true, true, false, false);
        assert!(out.audio_has("dts") && !out.truehd_passthrough, "trusted DTS admitted, TrueHD not");
        let (out, _) = attempt_passthrough(base.clone(), Det::Absent, false, true, true, false);
        assert!(out.truehd_passthrough && !out.audio_has("dts"), "receiver sets TrueHD alone");
    }

    /// The patch markers, read as the watcher leaves them: absent is `no`, present is `yes`,
    /// and an unreadable marker (the jailed app may not traverse the root-owned directory —
    /// unverified on a set) is `unknown`, never guessed into either. Diagnostic only: nothing
    /// decides on these values (see `dts_markers`).
    #[test]
    fn patch_markers_distinguish_absent_present_and_unreadable() {
        use std::io::ErrorKind;
        assert_eq!(marker_present(std::fs::metadata(std::env::temp_dir())), Some(true));
        assert_eq!(
            marker_present(Err(std::io::Error::from(ErrorKind::NotFound))),
            Some(false),
            "absent is a definite no"
        );
        assert_eq!(
            marker_present(Err(std::io::Error::from(ErrorKind::PermissionDenied))),
            None,
            "unreadable stays unknown"
        );
        assert_eq!(
            markers_line(Some(true), Some(false)),
            "audio: dts markers decode=yes rx-plays-dtshd=no dts_route=decode"
        );
        assert_eq!(
            markers_line(Some(false), Some(true)),
            "audio: dts markers decode=no rx-plays-dtshd=yes dts_route=bitstream"
        );
        assert_eq!(
            markers_line(Some(false), Some(false)),
            "audio: dts markers decode=no rx-plays-dtshd=no dts_route=default"
        );
        assert_eq!(
            markers_line(None, None),
            "audio: dts markers decode=unknown rx-plays-dtshd=unknown dts_route=unknown"
        );
        // The route classification itself (dts-verify.sh's precedence: the override wins):
        assert_eq!(dts_route_word(Some(true), Some(true)), "bitstream", "override present wins");
        assert_eq!(dts_route_word(Some(true), Some(false)), "decode");
        assert_eq!(dts_route_word(Some(false), Some(false)), "default");
        assert_eq!(dts_route_word(None, Some(true)), "bitstream", "a present override decides alone");
        assert_eq!(dts_route_word(Some(true), None), "decode", "a present decode marker decides alone");
        assert_eq!(dts_route_word(Some(false), None), "unknown", "unreadable override: no verdict");
        assert_eq!(dts_route_word(None, Some(false)), "unknown", "unreadable decode: no verdict");
    }

    /// The once-per-boot M1 line, built from an injected directory read (no `Files` seam in
    /// this module, so the outcome is the injection): a present directory lists its names
    /// sorted with errno 0, `ENOENT` (2) is `absent`, and any other errno is `unreadable`
    /// with that errno — the in-process fact a root-side listing cannot give (a directory
    /// root lists fine can still fail to open here). Diagnostic only: this line decides
    /// nothing.
    #[test]
    fn markers_dir_line_reports_present_absent_and_unreadable_with_errno() {
        assert_eq!(
            markers_dir_line(Ok(vec![
                "rx-plays-dtshd".to_owned(),
                "decode-dts".to_owned(),
                "passthrough".to_owned(),
            ])),
            "markers: dir=present files=decode-dts,passthrough,rx-plays-dtshd errno=0",
            "names sorted, errno 0 on a successful list"
        );
        assert_eq!(
            markers_dir_line(Ok(vec![])),
            "markers: dir=present files= errno=0",
            "an empty directory is present with no names"
        );
        assert_eq!(
            markers_dir_line(Err(2)),
            "markers: dir=absent files= errno=2",
            "ENOENT is the one errno that may mean absent"
        );
        assert_eq!(
            markers_dir_line(Err(13)),
            "markers: dir=unreadable files= errno=13",
            "EACCES: there (maybe), but not openable from this process — never 'absent'"
        );
        assert_eq!(
            markers_dir_line(Err(20)),
            "markers: dir=unreadable files= errno=20",
            "ENOTDIR and every other failure stay unreadable with their errno"
        );
    }

    #[test]
        fn dts_passthrough_admits_any_width_past_the_table_ranks_and_refusals() {
        let mut caps = parse(REAL).unwrap();
        apply_audio_restrictions(&mut caps, "unmeasured", "[rank]\navdec_dca=0");
        caps.native_audio_limits.insert("dts".into(), 0);
        assert!(!caps.audio_supports("dts", 6) && !caps.forced_feeds_audio("dca"));
        let on = caps.clone().with_dts_passthrough();
        assert!(on.dts_passthrough);
        assert!(on.audio_has("dca"));
        for channels in [2, 6, 8] {
            assert!(on.audio_supports("dts", channels), "{channels}");
            assert!(on.forced_supports_audio("dts", channels), "{channels}");
        }
        // Only the core is fed, so the declared width is clamped to it (`fed_audio_channels`).
        assert!(on.audio_supports("dts", 9));
        assert_eq!(on.clone().with_dts_passthrough(), on, "idempotent");
        let mut no_dts = Caps::assumed();
        no_dts.audio.clear();
        assert_eq!(no_dts.with_dts_passthrough().audio, "dts");
        assert!(!Caps::assumed().dts_passthrough, "off unless an attempt turns it on");
        assert!(!Caps::assumed().truehd_passthrough, "off unless an attempt turns it on");
    }

    #[test]
    fn c1_exclusions_apply_to_force_and_never_create_a_candidate() {
        let mut caps = parse(REAL).unwrap();
        // Model the future shipping set: a hard exclusion must still constrain Force.
        caps.audio.push_str(",opus,vorbis");
        apply_audio_restrictions(&mut caps, "KISSCURL-KOLI", "");
        assert!(caps.native_opus_supports(2));
        assert!(!caps.native_opus_supports(6));
        assert!(!caps.forced_supports_audio("opus", 6));
        assert!(!caps.forced_feeds_audio("vorbis"));
        let once = caps.clone();
        apply_audio_restrictions(&mut caps, "kisscurl-koli", "");
        assert_eq!(caps, once, "policy is idempotent");
        caps.native_audio_limits.insert("aac".into(), 2);
        assert!(caps.forced_supports_audio("aac", 2));
        assert!(!caps.forced_supports_audio("aac", 6));
        assert!(!caps.forced_supports_audio("aac", 0));
        let mut missing = Caps::assumed();
        apply_audio_restrictions(&mut missing, "kisscurl-koli", "[rank]\nopusdec=256");
        assert!(!missing.native_opus_supports(1), "ranks and exclusions cannot invent a table");
    }


    fn opus_caps() -> Caps {
        let mut caps = parse(REAL).unwrap();
        caps.audio.push_str(",opus");
        caps
    }

    #[test]
    fn a_learned_refusal_narrows_like_the_static_rows_and_only_removes() {
        let caps = opus_caps();
        assert!(caps.audio_supports("opus", 2));
        let stereo = caps.without_audio("OPUS", 2);
        assert!(!stereo.audio_has("opus") && !stereo.forced_feeds_audio("opus"));
        assert!(!stereo.native_opus_supports(1));
        let surround = caps.without_audio("ac3", 6);
        assert!(surround.audio_supports("ac3", 2) && !surround.audio_supports("ac3", 6));
        assert!(!surround.forced_supports_audio("ac3", 6), "Force observes the narrowing");
        assert!(!caps.without_audio("ac3", 0).audio_has("ac3"), "unknown width removes the codec");
        assert_eq!(stereo.without_audio("opus", 2), stereo, "idempotent");
        assert_eq!(caps.without_audio("vorbis", 2).audio, caps.audio, "an absent codec is already without");
        let narrowed = caps.without_audio("eac3", 6);
        assert_eq!(narrowed.without_audio("eac3", 8), narrowed, "a wider refusal never raises a lower limit");
    }

    #[test]
    fn stored_rows_apply_only_on_the_build_that_watched_them() {
        let caps = opus_caps();
        let row = |build: &str| Refusal { codec: "opus".into(), channels: 2, build: build.into() };
        assert!(!caps.minus(&[row("6.5.3-47")], "6.5.3-47").audio_has("opus"));
        assert_eq!(caps.minus(&[row("6.5.3-46")], "6.5.3-47"), caps, "another build is not evidence");
        assert_eq!(caps.minus(&[row("")], "6.5.3-47"), caps, "an untagged row is not evidence");
        assert_eq!(caps.minus(&[row("")], ""), caps, "an unnamed set applies nothing");
        let _boot = caps_on_this_thread_for_test(caps.clone());
        {
            let _fw = firmware_on_this_thread_for_test("kisscurl-koli", "6.5.3-47");
            assert!(!effective_caps(&[row("6.5.3-47")]).audio_has("opus"));
            assert_eq!(*effective_caps(&[]), caps);
            assert_eq!(learning_firmware(), Some(("kisscurl-koli".into(), "6.5.3-47".into())));
        }
        let _fw = firmware_on_this_thread_for_test("", "");
        assert_eq!(learning_firmware(), None);
        assert_eq!(*effective_caps(&[row("6.5.3-47")]), caps);
        assert_eq!(*super::caps(), caps, "the boot snapshot never moves");
    }

    #[test]
    fn opus_wide_fixture_override_is_explicit_and_never_changes_normal_caps() {
        let mut caps = parse(REAL).unwrap();
        apply_audio_restrictions(&mut caps, "kisscurl-koli", "");
        for channels in [6, 8] {
            assert!(!caps.native_opus_supports(channels));
            assert!(!caps.opus_fixture_supports(channels, false));
            assert!(caps.opus_fixture_supports(channels, true));
            assert!(!caps.audio_supports("opus", channels));
            assert!(!caps.forced_supports_audio("opus", channels));
            assert!(!Caps::assumed().opus_fixture_supports(channels, true));
        }
        assert!(!caps.opus_fixture_supports(9, true));
        apply_audio_restrictions(&mut caps, "kisscurl-koli", "[rank]\nopusdec=0");
        assert!(!caps.opus_fixture_supports(6, true));
    }


    /// The audio the app converts itself: TrueHD and friends ride a direct play as AC-3 only when
    /// the bundled converter loaded AND the set decodes AC-3.
    #[test]
    fn converted_audio_needs_the_converter_and_an_ac3_decoder() {
        let on = Caps { audio_converter: true, ..Caps::assumed() };
        assert!(on.converts_audio("truehd"));
        assert!(on.converts_audio("FLAC"), "any spelling");
        assert!(on.audio_supports("truehd", 8));
        assert!(on.audio_supports("pcm_s24le", 6));
        assert!(on.audio_supports("flac", 0), "an unknown width is the converter's to check");
        assert!(!on.audio_supports("truehd", 9), "nothing past 7.1");
        assert!(!on.converts_audio("aac"), "native audio is never converted");
        assert!(!on.converts_audio("opus"), "Opus keeps its own staged feed");
        let off = Caps::assumed();
        assert!(!off.converts_audio("truehd"));
        assert!(!off.audio_supports("truehd", 6));
        let no_ac3 = Caps { audio_converter: true, audio: "aac".into(), ..Caps::assumed() };
        assert!(!no_ac3.converts_audio("truehd"), "AC-3 is what the pipeline is fed");
    }

    /// A refused conversion narrows exactly like a refused native feed, so the recovery's retry and
    /// a learned row both send the track to the server.
    #[test]
    fn a_refusal_narrows_converted_audio_too() {
        let on = Caps { audio_converter: true, ..Caps::assumed() };
        let header = on.without_audio("truehd", 0);
        assert!(!header.converts_audio("truehd"));
        assert!(!header.audio_supports("truehd", 2));
        let wide = on.without_audio("truehd", 8);
        assert!(!wide.audio_supports("truehd", 8));
        assert!(wide.audio_supports("truehd", 2));
        assert!(wide.audio_supports("flac", 8), "only the refused codec");
    }

    #[test]
    fn force_feeds_converted_audio_as_well() {
        let on = Caps { audio_converter: true, ..Caps::assumed() };
        assert!(on.forced_feeds_audio("truehd"));
        assert!(on.forced_supports_audio("truehd", 8));
        assert!(!Caps::assumed().forced_feeds_audio("truehd"));
    }
}
