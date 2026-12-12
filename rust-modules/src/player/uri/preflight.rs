//! The preflight gates: when a play may be offered to the TV's own player at all.
//!
//! Pure: the caller (route selection, another workstream) gathers these facts and this
//! module answers permit or the one decline that stopped it, named in the plan's
//! diagnostic vocabulary (`uri: declined (<reason>)`).
//!
//! Two deliberate non-gates, both product decisions:
//!
//! * **Audio and subtitle counts are not gates** — several audio tracks are mapped and
//!   verified at runtime, and subtitles are drawn by this app over the URI picture.
//! * **The `dts_restore_plus` patch is not a gate.** The target set is rooted with the
//!   patch installed and the user's opt-in is the whole guarantee; without the patch the
//!   LG player behaves as it always has. Patch detection lives only in the settings text
//!   and the `audio: dts_restore detected=…` diagnostic (see `tv::uri`).

/// Everything the gates read, gathered by the caller per play.
#[derive(Clone, Debug)]
pub struct PreflightInput {
    /// The install-wide opt-in switch (default off).
    pub opt_in: bool,
    /// The play is a direct play of the original file — no server conversion.
    pub direct_play_original: bool,
    /// Container: `"mkv"`, `".mp4"`, a path or file name — the extension is taken from
    /// the last `.` after the last `/`.
    pub container: String,
    /// Playback rate is exactly 1× (the service has no rate operation).
    pub rate_is_one: bool,
    /// Audio enhancement (loudness normalisation) is on — the TV pipeline would bypass it
    /// silently, so the play stays on feed where the app owns the audio path.
    pub audio_enhancement_on: bool,
    /// The video codec is one this television decodes.
    pub video_codec_tv_decodable: bool,
    /// The TV's own fetch can retrieve the URL, classified by [`classify_origin_trusted`]
    /// from the origin and the server's certificate standing: plain HTTP, or HTTPS with
    /// a publicly valid certificate for a named host. A self-signed or bare-IP HTTPS
    /// origin is declined before the load (plan v2 §10) — the pipeline cannot be told
    /// to trust it.
    pub origin_tv_trusted: bool,
    /// DTS support tri-state for this set (v5 D5): the pure predicate the route
    /// lane computes from fresh sound-output, EDID and patch markers. Only
    /// `PipelineDtsRanked`/`Confirmed` may be offered URI; `Unknown` and a
    /// merely `PatchPresent` patch decline (a partial patch that the TV
    /// pipeline cannot use is the mute-bitstream trap).
    pub dts_support: DtsSupport,
    /// Dolby Vision facts, when the file carries DV.
    pub dolby_vision: Option<DvFacts>,
    /// The set's webOS version.
    pub os_major: u32,
    pub os_minor: u32,
}

impl DtsSupport {
    /// The closed decline token for the declining states.
    pub fn decline_reason(&self) -> &'static str {
        nj_platform::tv::uri::diag::GateReason::DtsSupportUnknown.wire()
    }
}

/// Dolby Vision facts the demuxer gate needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DvFacts {
    /// Profile 7 with an enhancement layer and base-layer compatibility: the shape the
    /// feed path converts to a single-layer 8.1. On URI it is excluded always — even on
    /// new firmware the TV demuxer plays a P7 as plain HDR10, silently losing the DV the
    /// feed path would have shown.
    pub profile7_convertible: bool,
}

/// DTS support as one pure tri-state (v5 D5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DtsSupport {
    /// Nothing fresh establishes DTS at the receiver. Declines.
    Unknown,
    /// Patch markers seen, but the pipeline's own DTS ranking is unproven
    /// (the partial-patch trap). Declines.
    PatchPresent,
    /// The TV pipeline ranks its own DTS decoder on this set.
    PipelineDtsRanked,
    /// Every fact fresh and agreeing. Offerable.
    Confirmed,
}

/// The first gate that refused, in check order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decline {
    NotOptedIn,
    NotDirectPlay,
    Container,
    FirmwareUnsupported,
    UrlNotFetchableByTv,
    Rate,
    AudioEnhancement,
    VideoCodec,
    DtsSupportUnknown,
    DolbyVision,
}

impl Decline {
    /// The token inside `uri: declined (<reason>)`, from the closed reason table.
    pub fn reason(&self) -> &'static str {
        self.closed_reason().wire()
    }

    /// The closed-table reason (plan diagnostics): the gate vocabulary has no
    /// video-codec token, so an undecodable codec declines as `not-direct-play` —
    /// for this television that is what it is.
    pub fn closed_reason(&self) -> nj_platform::tv::uri::diag::GateReason {
        use nj_platform::tv::uri::diag::GateReason as Reason;
        match self {
            Decline::NotOptedIn => Reason::NotOptedIn,
            Decline::NotDirectPlay => Reason::NotDirectPlay,
            Decline::Container => Reason::Container,
            Decline::FirmwareUnsupported => Reason::FirmwareUnproven,
            Decline::UrlNotFetchableByTv => Reason::OriginUntrusted,
            Decline::Rate => Reason::Rate,
            Decline::AudioEnhancement => Reason::Enhancement,
            Decline::VideoCodec => Reason::VideoCodec,
            Decline::DtsSupportUnknown => Reason::DtsSupportUnknown,
            Decline::DolbyVision => Reason::DolbyVision,
        }
    }

    pub fn log_line(&self) -> String {
        nj_platform::tv::uri::diag::UriDiag::Declined {
            reason: self.closed_reason(),
        }
        .serialize()
    }
}

/// The file's container extension, lower-cased, without the dot: from the last `.` in
/// the part after the last `/`. Empty when there is none.
pub fn container_extension(container: &str) -> String {
    let tail = container.rsplit('/').next().unwrap_or(container);
    // A bare "mkv" (no dot) is already the extension; a file name needs its last dot.
    let ext = match tail.rfind('.') {
        Some(dot) if dot + 1 < tail.len() => &tail[dot + 1..],
        _ => tail,
    };
    ext.trim().trim_start_matches('.').to_ascii_lowercase()
}

/// Firmware majors with a **measured** URI binding (v2 §5: a table, not an
/// inference — without a confirmed binding the play is picture-less silence with
/// no error). Only 5 and 10 have run the exported window on a real set; 6–9 were
/// merely bracketed between them and have never run, major 4's ACB binding is
/// deleted in v1 (v5 D6), and major 11 (webOS 26) is unproven. A major enters
/// only with its own device run (the plan's per-major evidence rule).
pub fn uri_binding_major(major: u32) -> bool {
    matches!(major, 5 | 10)
}

/// Whether the television's own fetch can be trusted with this origin, from the origin
/// string and the certificate's standing — the caller knows the latter (server config),
/// this judges the former. HTTP to any named or address host is fetchable; HTTPS only
/// with a publicly valid certificate for a *named* host — a bare IP literal (v4 dotted
/// quad or bracketed v6) cannot match a public certificate the pipeline will accept,
/// and the pipeline cannot be told to trust a self-signed one.
pub fn classify_origin_trusted(origin: &str, cert_publicly_valid: bool) -> bool {
    let Some((scheme, rest)) = origin.split_once("://") else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or_default();
    let host_port = authority.rsplit('@').next().unwrap_or_default();
    let (host, bracketed) = match host_port.strip_prefix('[') {
        Some(after) => (after.split(']').next().unwrap_or_default(), true),
        None => (host_port.split(':').next().unwrap_or_default(), false),
    };
    if host.is_empty() {
        return false;
    }
    let ipv4 = !bracketed
        && host.split('.').count() == 4
        && host.split('.').all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()));
    match scheme.to_ascii_lowercase().as_str() {
        "http" => true,
        "https" => cert_publicly_valid && !ipv4 && !bracketed,
        _ => false,
    }
}

/// Whether the TV's demuxer carries this DV file: non-MKV always (the MP4 path has
/// carried `dvcC`/`dvvC` on every imaged firmware), MKV only from webOS 10.3, where
/// `matroskademux` first parses the block additions — before that it ignores them and
/// produces no Dolby Vision caps at all.
fn pipeline_carries_dolby_vision(input: &PreflightInput, ext: &str) -> bool {
    let Some(dv) = &input.dolby_vision else {
        return true;
    };
    if dv.profile7_convertible {
        return false;
    }
    if ext != "mkv" {
        return true;
    }
    input.os_major > 10 || (input.os_major == 10 && input.os_minor >= 3)
}

/// Permit or the first decline, in the plan's gate order.
pub fn check(input: &PreflightInput) -> Result<(), Decline> {
    if !input.opt_in {
        return Err(Decline::NotOptedIn);
    }
    if !input.direct_play_original {
        return Err(Decline::NotDirectPlay);
    }
    let ext = container_extension(&input.container);
    if !matches!(ext.as_str(), "mkv" | "mp4" | "m4v") {
        return Err(Decline::Container);
    }
    if !uri_binding_major(input.os_major) {
        return Err(Decline::FirmwareUnsupported);
    }
    if !input.origin_tv_trusted {
        return Err(Decline::UrlNotFetchableByTv);
    }
    if !input.rate_is_one {
        return Err(Decline::Rate);
    }
    if input.audio_enhancement_on {
        return Err(Decline::AudioEnhancement);
    }
    if !input.video_codec_tv_decodable {
        return Err(Decline::VideoCodec);
    }
    if matches!(
        input.dts_support,
        DtsSupport::Unknown | DtsSupport::PatchPresent
    ) {
        return Err(Decline::DtsSupportUnknown);
    }
    if !pipeline_carries_dolby_vision(input, &ext) {
        return Err(Decline::DolbyVision);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn permit() -> PreflightInput {
        PreflightInput {
            opt_in: true,
            direct_play_original: true,
            container: "movie.mkv".into(),
            rate_is_one: true,
            audio_enhancement_on: false,
            video_codec_tv_decodable: true,
            origin_tv_trusted: true,
            dts_support: DtsSupport::Confirmed,
            dolby_vision: None,
            os_major: 10,
            os_minor: 3,
        }
    }

    #[test]
    fn a_clean_direct_play_is_permitted() {
        assert_eq!(check(&permit()), Ok(()));
    }

    #[test]
    fn each_gate_declines_with_its_reason_in_order() {
        let mut input = permit();
        input.opt_in = false;
        input.direct_play_original = false;
        assert_eq!(check(&input), Err(Decline::NotOptedIn), "opt-in is asked first");

        let mut input = permit();
        input.direct_play_original = false;
        assert_eq!(check(&input), Err(Decline::NotDirectPlay));

        for container in ["movie.avi", "movie", "movie.ts", ""] {
            let mut input = permit();
            input.container = container.into();
            assert_eq!(check(&input), Err(Decline::Container), "{container}");
        }
        for container in ["movie.MKV", "a/b/movie.mp4", ".m4v", "mkv", "movie.Mp4"] {
            let mut input = permit();
            input.container = container.into();
            assert_eq!(check(&input), Ok(()), "{container}");
        }

        let mut input = permit();
        input.origin_tv_trusted = false;
        assert_eq!(check(&input), Err(Decline::UrlNotFetchableByTv));

        for major in [0, 3, 4, 6, 7, 8, 9, 11, 12, 25] {
            let mut input = permit();
            input.os_major = major;
            assert_eq!(check(&input), Err(Decline::FirmwareUnsupported), "major {major}");
        }
        for major in [5, 10] {
            assert!(uri_binding_major(major), "major {major} has a measured binding");
        }
        assert!(!uri_binding_major(11), "webOS 26 / major 11 is unproven: excluded");

        let mut input = permit();
        input.rate_is_one = false;
        assert_eq!(check(&input), Err(Decline::Rate));

        let mut input = permit();
        input.audio_enhancement_on = true;
        assert_eq!(check(&input), Err(Decline::AudioEnhancement));

        let mut input = permit();
        input.video_codec_tv_decodable = false;
        assert_eq!(check(&input), Err(Decline::VideoCodec));
    }

    #[test]
    fn dolby_vision_follows_the_demuxer_evidence() {
        let dv = |profile7: bool| {
            Some(DvFacts {
                profile7_convertible: profile7,
            })
        };
        // MKV: carried only from webOS 10.3.
        let mut input = permit();
        input.dolby_vision = dv(false);
        input.os_major = 10;
        input.os_minor = 2;
        assert_eq!(check(&input), Err(Decline::DolbyVision));
        input.os_minor = 3;
        assert_eq!(check(&input), Ok(()));
        input.os_major = 5;
        input.os_minor = 0;
        assert_eq!(check(&input), Err(Decline::DolbyVision), "MKV DV before 10.3 on an admitted major");
        input.os_major = 10;
        input.os_minor = 3;
        assert_eq!(check(&input), Ok(()));
        // Non-MKV: carried on any firmware the binding table admits.
        let mut input = permit();
        input.container = "movie.mp4".into();
        input.dolby_vision = dv(false);
        input.os_major = 5;
        input.os_minor = 0;
        assert_eq!(check(&input), Ok(()));
        // Profile 7 convertible: never on URI, the feed path converts and shows it.
        let mut input = permit();
        input.dolby_vision = dv(true);
        assert_eq!(check(&input), Err(Decline::DolbyVision));
        let mut input = permit();
        input.container = "movie.mp4".into();
        input.dolby_vision = dv(true);
        assert_eq!(check(&input), Err(Decline::DolbyVision));
    }

    #[test]
    fn decline_log_line_uses_the_plan_vocabulary() {
        assert_eq!(Decline::NotOptedIn.log_line(), "uri: declined (not-opted-in)");
        assert_eq!(Decline::DolbyVision.log_line(), "uri: declined (dolby-vision)");
    }

    #[test]
    fn only_majors_with_a_measured_binding_are_admitted() {
        for major in [6, 7, 8, 9] {
            let mut input = permit();
            input.os_major = major;
            assert_eq!(
                check(&input),
                Err(Decline::FirmwareUnsupported),
                "major {major} was only ever bracketed, never run"
            );
        }
        for major in [5, 10] {
            let mut input = permit();
            input.os_major = major;
            assert_eq!(check(&input), Ok(()), "major {major}");
        }
    }

    #[test]
    fn unknown_dts_support_declines() {
        for support in [DtsSupport::Unknown, DtsSupport::PatchPresent] {
            let mut input = permit();
            input.dts_support = support;
            assert_eq!(check(&input), Err(Decline::DtsSupportUnknown), "{support:?}");
            assert_eq!(input.dts_support.decline_reason(), "dts-support-unknown");
        }
        for support in [DtsSupport::PipelineDtsRanked, DtsSupport::Confirmed] {
            let mut input = permit();
            input.dts_support = support;
            assert_eq!(check(&input), Ok(()), "{support:?}");
        }
    }

    #[test]
    fn video_codec_has_its_own_reason() {
        let mut input = permit();
        input.video_codec_tv_decodable = false;
        assert_eq!(check(&input), Err(Decline::VideoCodec));
        assert_eq!(Decline::VideoCodec.reason(), "video-codec");
        assert_eq!(
            Decline::VideoCodec.log_line(),
            "uri: declined (video-codec)",
            "the file IS direct play; the codec is the liar, not the play"
        );
    }

    #[test]
    fn origin_classification_gates_the_tv_fetch() {
        // Plain HTTP anywhere fetchable; the LAN case is the common one.
        assert!(classify_origin_trusted("http://192.168.1.5:8096", false));
        assert!(classify_origin_trusted("http://nas.local:8096", false));
        // HTTPS needs a publicly valid certificate for a named host.
        assert!(classify_origin_trusted("https://jellyfin.example.com", true));
        assert!(!classify_origin_trusted("https://jellyfin.example.com", false), "self-signed");
        assert!(!classify_origin_trusted("https://192.168.1.5:8920", true), "bare-IP HTTPS");
        assert!(!classify_origin_trusted("https://[fd00::1]:8920", true), "bare-IP HTTPS v6");
        assert!(!classify_origin_trusted("ftp://nas.local", true));
        assert!(!classify_origin_trusted("nas.local:8096", false), "no scheme");
        assert!(!classify_origin_trusted("http://", false));
    }

    #[test]
    fn extension_extraction() {
        assert_eq!(container_extension("a/b/Clip.MKV"), "mkv");
        assert_eq!(container_extension(".mp4"), "mp4");
        assert_eq!(container_extension("mkv"), "mkv");
        assert_eq!(container_extension("noext"), "noext");
        assert_eq!(container_extension(""), "");
    }
}
