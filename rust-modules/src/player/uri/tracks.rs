//! Container <-> service audio-track mapping for URI plays (PURE, no I/O).
//!
//! The TV service lists a file's audio tracks in its own order, which can differ from the
//! container's: a file holding `AAC, AAC, Vorbis, Vorbis` was listed by the service as
//! `AAC, Vorbis, AAC, Vorbis`, so a naive `index = container ordinal` selected the wrong
//! track and the service answered `200 Audio Codec Not Supported` (plan, "Multi-audio
//! mapping"). [`map_tracks`] closes that gap: it normalizes both lists to descriptors and
//! returns, for every container track, the service index `selectTrack` must be given.
//!
//! # The seam to the core's `ServiceTrack`
//!
//! This module must not name the core's `ServiceTrack` (it lands in another lane's files),
//! so it maps over the minimal [`ServiceTrackView`] trait instead. The core completes the
//! seam with this six-line impl next to its own type (paths illustrative — it follows
//! wherever `uri/mod.rs` re-exports this module):
//!
//! ```rust,ignore
//! impl ServiceTrackView for ServiceTrack {
//!     fn index(&self) -> i64 { self.index }
//!     fn codec(&self) -> &str { &self.codec }
//!     fn channels(&self) -> u32 { self.channels }
//!     fn lang(&self) -> &str { &self.lang }
//! }
//! ```
//!
//! The blanket `impl ... for &T where T: ServiceTrackView` below means callers holding
//! `&ServiceTrack` values need no adapter of their own.
//!
//! # Semantics (the decisions this module owns)
//!
//! * **Result order.** `result[k]` is the service index for the container track with the
//!   k-th smallest `ordinal`. Callers pass the container slice in ordinal order, so in
//!   practice `result[i]` aligns with `container[i]`; processing in ordinal order anyway
//!   keeps the contract ("in ordinal order") true for a shuffled slice. Duplicate ordinals
//!   (malformed input) fall back to slice order: the sort is stable.
//! * **Descriptor.** `(codec class, channels, lang)`, with `lang` trimmed and lower-cased.
//!   Codec classes fold the two spellings (see [`codec_class`]).
//! * **Compatibility.** Codec classes must be equal — always. `channels` must be equal, or
//!   either side may be `0` ("unknown": no real track has zero channels). `lang` must be
//!   equal, or either side may be empty ("not stated": the contract says the service leaves
//!   it empty when it does not say, and a non-statement cannot contradict the container).
//! * **Errors, in precedence order.** Different lengths -> [`TrackMapError::CountMismatch`]
//!   (both lists empty is `Ok(vec![])`). No complete assignment -> [`TrackMapError::NoMatch`].
//!   A second complete assignment giving some container track a *different literal
//!   descriptor* -> [`TrackMapError::Ambiguous`]. Permuting service tracks whose descriptors
//!   are literally identical is not ambiguous: the declaration-order assignment (below)
//!   resolves it, per plan step 3.
//! * **Declaration-order assignment.** The lexicographically smallest perfect matching by
//!   (container ordinal, service declaration position). Groups of identical descriptors are
//!   therefore matched in declaration order within the group, on both sides.
//! * **DTS core vs HD.** `dca`, `DTS`, `DTS-HD`, `DTS:X` are ONE class (`Dts`): the service
//!   spelling does not reliably distinguish core from HD, so a container holding both with
//!   the same channels and language gives them identical descriptors and declaration order
//!   decides. That is a known limitation, backstopped by the session's `TrackSelected`
//!   verification (plan step 5), never by guessing here.
//! * **Determinism.** No hash maps anywhere: linear scans over vectors in fixed orders, so
//!   the same inputs always produce the same output (or the same error).
//!
//! Integration note: `player/uri/mod.rs` (another lane) declares this module; the
//! module-level `allow(dead_code)` below covers the staged interval before
//! `player::uri::session` consumes `map_tracks` — drop it then.

#![allow(dead_code)] // staged pure module: session lands in another lane; tests exercise it now

/// One audio track as the container (the file / the server's stream record) describes it.
///
/// `ordinal` is the track's position in container order and the identity the state machine
/// keeps; [`map_tracks`] returns its answers in ascending `ordinal` order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerTrack {
    /// Position in container order (what the plan calls the container ordinal).
    pub ordinal: i64,
    /// The container's spelling: `"dca"`, `"ec-3"`, `"truehd"`, `"aac"`, ...
    pub codec: String,
    /// Channel count; `0` means "unknown" (see the module doc's compatibility rule).
    pub channels: u32,
    /// Language tag as stated; empty means "not stated".
    pub lang: String,
}

/// Why a mapping was refused. Every variant sends the play to the feed path (plan steps
/// 2–4): the error says which kind of refusal it was, never a partial guess.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackMapError {
    /// The lists have different lengths; matching would be guessing.
    CountMismatch,
    /// Descriptors genuinely tie: more than one complete assignment survives and they
    /// disagree about which service descriptor lands on some container track.
    Ambiguous,
    /// No complete assignment exists (some container track matches no unused service track).
    NoMatch,
}

impl core::fmt::Display for TrackMapError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            TrackMapError::CountMismatch => "track count mismatch",
            TrackMapError::Ambiguous => "ambiguous track mapping",
            TrackMapError::NoMatch => "no track mapping",
        })
    }
}

impl std::error::Error for TrackMapError {}

/// The read-only view of a service audio track that [`map_tracks`] needs.
///
/// The core implements this for its `ServiceTrack` (six lines, module doc above) so this
/// pure module never names that type.
pub trait ServiceTrackView {
    /// Position in the service's own list — the value `selectTrack` takes.
    fn index(&self) -> i64;
    /// The service's codec spelling: `"DTS"`, `"AC3 PLUS"`, `"AAC"`, ...
    fn codec(&self) -> &str;
    /// Channel count; `0` means "unknown" (see the module doc's compatibility rule).
    fn channels(&self) -> u32;
    /// Language tag as stated; empty when the service does not say.
    fn lang(&self) -> &str;
}

impl<T: ServiceTrackView + ?Sized> ServiceTrackView for &T {
    fn index(&self) -> i64 {
        (**self).index()
    }
    fn codec(&self) -> &str {
        (**self).codec()
    }
    fn channels(&self) -> u32 {
        (**self).channels()
    }
    fn lang(&self) -> &str {
        (**self).lang()
    }
}

/// The closed codec vocabulary descriptors compare in. Spellings that match no known
/// family keep their compacted spelling in [`Other`](CodecClass::Other), so two identical
/// unknown spellings still match each other — and nothing else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodecClass {
    /// `dca`, `DTS`, `DTS-HD`, `DTS:X`, `DTS-HD MA` — deliberately one class (module doc).
    Dts,
    /// `ec-3`, `EAC3`, `AC3 PLUS`.
    Ac3Plus,
    /// `ac3`, `AC-3`.
    Ac3,
    /// `truehd`, `TrueHD`, `mlp` (Meridian Lossless Packing is TrueHD's essence).
    TrueHd,
    /// `aac`, `AAC`.
    Aac,
    /// `flac`.
    Flac,
    /// `opus`.
    Opus,
    /// `vorbis`.
    Vorbis,
    /// `mp3`.
    Mp3,
    /// `pcm`, `pcm_s16le`, ...
    Pcm,
    /// Anything else, as its compacted (lower-cased, alphanumerics-only) spelling.
    Other(String),
}

/// Fold a codec spelling from either side into its class.
///
/// The spelling is compacted first (trimmed, lower-cased, stripped to ASCII
/// alphanumerics), so `DTS-HD MA` -> `dtshdma`, `AC3 PLUS` -> `ac3plus`,
/// `ec-3` -> `ec3`, `pcm_s16le` -> `pcms16le`. Matching is then by prefix, most specific
/// family first — `ac3plus` before `ac3` is the one order that matters.
pub fn codec_class(raw: &str) -> CodecClass {
    let compact = compact_codec(raw);
    match () {
        _ if compact.starts_with("ac3plus")
            || compact.starts_with("eac3")
            || compact.starts_with("ec3") =>
        {
            CodecClass::Ac3Plus
        }
        _ if compact.starts_with("dca") || compact.starts_with("dts") => CodecClass::Dts,
        _ if compact.starts_with("truehd") || compact.starts_with("mlp") => CodecClass::TrueHd,
        _ if compact.starts_with("ac3") => CodecClass::Ac3,
        _ if compact.starts_with("aac") => CodecClass::Aac,
        _ if compact.starts_with("flac") => CodecClass::Flac,
        _ if compact.starts_with("opus") => CodecClass::Opus,
        _ if compact.starts_with("vorbis") => CodecClass::Vorbis,
        _ if compact.starts_with("mp3") => CodecClass::Mp3,
        _ if compact.starts_with("pcm") => CodecClass::Pcm,
        _ => CodecClass::Other(compact),
    }
}

fn compact_codec(raw: &str) -> String {
    raw.trim()
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect()
}

/// One normalized track: the unit both lists are compared in.
#[derive(Clone, PartialEq, Eq)]
struct Descriptor {
    codec: CodecClass,
    channels: u32,
    lang: String,
}

impl Descriptor {
    /// Can this container descriptor be the same track as that service descriptor?
    /// Codec class must match exactly; channels and language may be unknown (`0` / empty)
    /// on either side (module doc).
    fn compatible(&self, other: &Descriptor) -> bool {
        self.codec == other.codec
            && (self.channels == 0 || other.channels == 0 || self.channels == other.channels)
            && (self.lang.is_empty() || other.lang.is_empty() || self.lang == other.lang)
    }
}

fn normalize_lang(raw: &str) -> String {
    raw.trim().to_ascii_lowercase()
}

/// Map container tracks to service indices: `result[k]` is the [`ServiceTrackView::index`]
/// to hand `selectTrack` for the container track with the k-th smallest
/// [`ContainerTrack::ordinal`]. See the module doc for the full semantics.
pub fn map_tracks<S: ServiceTrackView>(
    container: &[ContainerTrack],
    service: &[S],
) -> Result<Vec<i64>, TrackMapError> {
    if container.len() != service.len() {
        return Err(TrackMapError::CountMismatch);
    }
    let n = container.len();

    // Container rows in ordinal order (stable: duplicate ordinals keep slice order).
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by_key(|&i| container[i].ordinal);
    let container_desc: Vec<Descriptor> = order
        .iter()
        .map(|&i| Descriptor {
            codec: codec_class(&container[i].codec),
            channels: container[i].channels,
            lang: normalize_lang(&container[i].lang),
        })
        .collect();
    let service_desc: Vec<Descriptor> = service
        .iter()
        .map(|s| Descriptor {
            codec: codec_class(s.codec()),
            channels: s.channels(),
            lang: normalize_lang(s.lang()),
        })
        .collect();
    let compat: Vec<Vec<bool>> = container_desc
        .iter()
        .map(|c| service_desc.iter().map(|s| c.compatible(s)).collect())
        .collect();

    let Some(assignment) = declaration_order_assignment(&compat) else {
        return Err(TrackMapError::NoMatch);
    };

    // A genuine tie: some other complete assignment puts a service track with a different
    // literal descriptor on container row `i`. Swaps among identical descriptors do not
    // count — declaration order already settled those.
    for i in 0..n {
        for j in 0..n {
            if j == assignment[i] || !compat[i][j] {
                continue;
            }
            if service_desc[j] == service_desc[assignment[i]] {
                continue;
            }
            let mut rows_free = vec![true; n];
            let mut cols_free = vec![true; n];
            rows_free[i] = false;
            cols_free[j] = false;
            if has_perfect_matching(&compat, &rows_free, &cols_free) {
                return Err(TrackMapError::Ambiguous);
            }
        }
    }

    Ok(assignment.iter().map(|&j| service[j].index()).collect())
}

/// The lexicographically smallest perfect matching (rows in order, columns in declaration
/// order) of the compatibility matrix, or `None` if there is none. Each tentative pick is
/// kept only if the remaining submatrix still admits a perfect matching, so the result is
/// the declaration-order assignment plan step 3 prescribes — inside identical-descriptor
/// groups, earliest container row gets earliest service column.
fn declaration_order_assignment(compat: &[Vec<bool>]) -> Option<Vec<usize>> {
    let n = compat.len();
    let mut used = vec![false; n];
    let mut assignment = vec![0usize; n];
    for i in 0..n {
        let mut chosen = None;
        for j in 0..n {
            if used[j] || !compat[i][j] {
                continue;
            }
            used[j] = true;
            let rows_free: Vec<bool> = (0..n).map(|r| r > i).collect();
            let cols_free: Vec<bool> = used.iter().map(|u| !u).collect();
            if has_perfect_matching(compat, &rows_free, &cols_free) {
                chosen = Some(j);
                break;
            }
            used[j] = false;
        }
        assignment[i] = chosen?;
    }
    Some(assignment)
}

/// Kuhn's augmenting-path check: does the free rows/columns submatrix admit a perfect
/// matching? Deterministic — rows and columns are always visited in index order.
fn has_perfect_matching(compat: &[Vec<bool>], rows_free: &[bool], cols_free: &[bool]) -> bool {
    let n = compat.len();
    let mut match_of_col: Vec<Option<usize>> = vec![None; n];
    for row in 0..n {
        if !rows_free[row] {
            continue;
        }
        let mut seen = vec![false; n];
        if !augment(row, compat, cols_free, &mut seen, &mut match_of_col) {
            return false;
        }
    }
    true
}

fn augment(
    row: usize,
    compat: &[Vec<bool>],
    cols_free: &[bool],
    seen: &mut [bool],
    match_of_col: &mut [Option<usize>],
) -> bool {
    for col in 0..compat.len() {
        if !compat[row][col] || !cols_free[col] || seen[col] {
            continue;
        }
        seen[col] = true;
        match match_of_col[col] {
            None => {
                match_of_col[col] = Some(row);
                return true;
            }
            Some(other) => {
                if augment(other, compat, cols_free, seen, match_of_col) {
                    match_of_col[col] = Some(row);
                    return true;
                }
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ct(ordinal: i64, codec: &str, channels: u32, lang: &str) -> ContainerTrack {
        ContainerTrack {
            ordinal,
            codec: codec.to_string(),
            channels,
            lang: lang.to_string(),
        }
    }

    /// Stand-in for the core's `ServiceTrack`: the trait seam is all the mapping may see.
    struct FakeService {
        index: i64,
        codec: &'static str,
        channels: u32,
        lang: &'static str,
    }

    fn svc(index: i64, codec: &'static str, channels: u32, lang: &'static str) -> FakeService {
        FakeService {
            index,
            codec,
            channels,
            lang,
        }
    }

    impl ServiceTrackView for FakeService {
        fn index(&self) -> i64 {
            self.index
        }
        fn codec(&self) -> &str {
            self.codec
        }
        fn channels(&self) -> u32 {
            self.channels
        }
        fn lang(&self) -> &str {
            self.lang
        }
    }

    /// The file shape from the plan: container `AAC, AAC, Vorbis, Vorbis`, service in the
    /// same order — identity mapping.
    #[test]
    fn identical_order_aac_aac_vorbis_vorbis() {
        let container = [
            ct(0, "aac", 2, ""),
            ct(1, "aac", 2, ""),
            ct(2, "vorbis", 2, ""),
            ct(3, "vorbis", 2, ""),
        ];
        let service = [
            svc(0, "AAC", 2, ""),
            svc(1, "AAC", 2, ""),
            svc(2, "Vorbis", 2, ""),
            svc(3, "Vorbis", 2, ""),
        ];
        assert_eq!(map_tracks(&container, &service), Ok(vec![0, 1, 2, 3]));
    }

    /// The observed case: the service interleaved the same file as
    /// `AAC, Vorbis, AAC, Vorbis`. Group members keep declaration order, so container
    /// track 1 (second AAC) takes service index 2 and track 2 takes 1.
    #[test]
    fn permuted_service_aac_vorbis_aac_vorbis() {
        let container = [
            ct(0, "aac", 2, ""),
            ct(1, "aac", 2, ""),
            ct(2, "vorbis", 2, ""),
            ct(3, "vorbis", 2, ""),
        ];
        let service = [
            svc(0, "AAC", 2, ""),
            svc(1, "Vorbis", 2, ""),
            svc(2, "AAC", 2, ""),
            svc(3, "Vorbis", 2, ""),
        ];
        assert_eq!(map_tracks(&container, &service), Ok(vec![0, 2, 1, 3]));
    }

    #[test]
    fn service_reversed_two_tracks() {
        let container = [ct(0, "aac", 2, "eng"), ct(1, "vorbis", 2, "eng")];
        let service = [svc(0, "Vorbis", 2, "eng"), svc(1, "AAC", 2, "eng")];
        assert_eq!(map_tracks(&container, &service), Ok(vec![1, 0]));
    }

    /// Mandatory case: two AAC tracks identical in codec and channels, told apart only by
    /// language (`ita` before `eng` in the container), listed inverted by the service.
    /// The mapping must follow the language, not the order.
    #[test]
    fn lang_disambiguates_inverted_ita_eng() {
        let container = [ct(0, "aac", 2, "ita"), ct(1, "aac", 2, "eng")];
        let service = [svc(0, "AAC", 2, "eng"), svc(1, "AAC", 2, "ita")];
        assert_eq!(map_tracks(&container, &service), Ok(vec![1, 0]));
    }

    /// Identical descriptors on both sides (same codec, channels, language) resolve in
    /// declaration order; the answer carries service `index()` values (5, 9), not the
    /// positions in the service slice.
    #[test]
    fn identical_descriptors_fall_back_to_declaration_order() {
        let container = [ct(0, "aac", 2, "eng"), ct(1, "aac", 2, "eng")];
        let service = [svc(5, "AAC", 2, "eng"), svc(9, "AAC", 2, "eng")];
        assert_eq!(map_tracks(&container, &service), Ok(vec![5, 9]));
    }

    #[test]
    fn absent_lang_both_sides_matches_on_codec() {
        let container = [ct(0, "aac", 2, ""), ct(1, "vorbis", 2, "")];
        let service = [svc(0, "Vorbis", 2, ""), svc(1, "AAC", 2, "")];
        assert_eq!(map_tracks(&container, &service), Ok(vec![1, 0]));
    }

    /// The service not stating a language at all: every service descriptor is the same
    /// literal, so declaration order decides and nothing is ambiguous.
    #[test]
    fn absent_lang_service_side_is_wildcard() {
        let container = [ct(0, "aac", 2, "eng"), ct(1, "aac", 2, "fra")];
        let service = [svc(0, "AAC", 2, ""), svc(1, "AAC", 2, "")];
        assert_eq!(map_tracks(&container, &service), Ok(vec![0, 1]));
    }

    #[test]
    fn absent_lang_container_side_is_wildcard() {
        let container = [ct(0, "aac", 2, ""), ct(1, "vorbis", 2, "eng")];
        let service = [svc(0, "Vorbis", 2, "eng"), svc(1, "AAC", 2, "eng")];
        assert_eq!(map_tracks(&container, &service), Ok(vec![1, 0]));
    }

    /// Both sides state a language and they disagree: no assignment.
    #[test]
    fn lang_conflict_is_no_match() {
        let container = [ct(0, "aac", 2, "eng")];
        let service = [svc(0, "AAC", 2, "fra")];
        assert_eq!(map_tracks(&container, &service), Err(TrackMapError::NoMatch));
    }

    #[test]
    fn channels_disambiguate_duplicates() {
        let container = [ct(0, "aac", 2, "eng"), ct(1, "aac", 6, "eng")];
        let service = [svc(0, "AAC", 6, "eng"), svc(1, "AAC", 2, "eng")];
        assert_eq!(map_tracks(&container, &service), Ok(vec![1, 0]));
    }

    #[test]
    fn channels_conflict_is_no_match() {
        let container = [ct(0, "aac", 6, "eng")];
        let service = [svc(0, "AAC", 2, "eng")];
        assert_eq!(map_tracks(&container, &service), Err(TrackMapError::NoMatch));
    }

    #[test]
    fn unknown_channels_service_side_is_wildcard() {
        let container = [ct(0, "aac", 6, "eng")];
        let service = [svc(3, "AAC", 0, "")];
        assert_eq!(map_tracks(&container, &service), Ok(vec![3]));
    }

    #[test]
    fn unknown_channels_container_side_is_wildcard() {
        let container = [ct(0, "aac", 0, "")];
        let service = [svc(4, "AAC", 2, "eng")];
        assert_eq!(map_tracks(&container, &service), Ok(vec![4]));
    }

    #[test]
    fn single_track_truehd_mlp_fold() {
        let container = [ct(0, "mlp", 8, "eng")];
        let service = [svc(2, "TrueHD", 8, "eng")];
        assert_eq!(map_tracks(&container, &service), Ok(vec![2]));
    }

    #[test]
    fn single_track_codec_mismatch_is_no_match() {
        let container = [ct(0, "aac", 2, "eng")];
        let service = [svc(0, "MP3", 2, "eng")];
        assert_eq!(map_tracks(&container, &service), Err(TrackMapError::NoMatch));
    }

    #[test]
    fn count_mismatch_container_longer() {
        let container = [ct(0, "aac", 2, ""), ct(1, "aac", 2, "")];
        let service = [svc(0, "AAC", 2, "")];
        assert_eq!(
            map_tracks(&container, &service),
            Err(TrackMapError::CountMismatch)
        );
    }

    #[test]
    fn count_mismatch_service_longer() {
        let container = [ct(0, "aac", 2, "")];
        let service = [svc(0, "AAC", 2, ""), svc(1, "AAC", 2, "")];
        assert_eq!(
            map_tracks(&container, &service),
            Err(TrackMapError::CountMismatch)
        );
    }

    #[test]
    fn empty_service_is_count_mismatch() {
        let container = [ct(0, "aac", 2, "")];
        let service: [FakeService; 0] = [];
        assert_eq!(
            map_tracks(&container, &service),
            Err(TrackMapError::CountMismatch)
        );
    }

    #[test]
    fn both_empty_is_ok_empty() {
        let container: [ContainerTrack; 0] = [];
        let service: [FakeService; 0] = [];
        assert_eq!(map_tracks(&container, &service), Ok(vec![]));
    }

    /// The documented DTS decision: core and HD are one class, so with equal channels and
    /// language the descriptors are identical and declaration order — not the spelling —
    /// decides, whichever way round the service spells them.
    #[test]
    fn dts_hd_and_dts_same_descriptor_fall_back_to_order() {
        let container = [ct(0, "dts-hd", 6, "eng"), ct(1, "dts", 6, "eng")];
        let service = [svc(0, "DTS", 6, "eng"), svc(1, "DTS-HD MA", 6, "eng")];
        assert_eq!(map_tracks(&container, &service), Ok(vec![0, 1]));
        let swapped = [svc(0, "DTS-HD MA", 6, "eng"), svc(1, "DTS", 6, "eng")];
        assert_eq!(map_tracks(&container, &swapped), Ok(vec![0, 1]));
    }

    #[test]
    fn ac3_and_ac3plus_are_distinct_classes() {
        let container = [ct(0, "ac3", 6, "eng"), ct(1, "ec-3", 6, "eng")];
        let service = [svc(0, "AC3 PLUS", 6, "eng"), svc(1, "AC-3", 6, "eng")];
        assert_eq!(map_tracks(&container, &service), Ok(vec![1, 0]));
    }

    /// A genuine tie: both container tracks say `eng`; the service says `eng` once and
    /// leaves the other unstated. Either service track can be the first container track,
    /// and the literal descriptors differ, so no declaration order can settle it.
    #[test]
    fn ambiguous_when_wildcard_lang_leaves_real_tie() {
        let container = [ct(0, "aac", 2, "eng"), ct(1, "aac", 2, "eng")];
        let service = [svc(0, "AAC", 2, "eng"), svc(1, "AAC", 2, "")];
        assert_eq!(
            map_tracks(&container, &service),
            Err(TrackMapError::Ambiguous)
        );
    }

    #[test]
    fn codec_class_foldings() {
        for spelling in ["dca", "DTS", "DTS-HD", "DTS:X", "DTS-HD MA", "dtshd_hr"] {
            assert_eq!(codec_class(spelling), CodecClass::Dts, "{spelling}");
        }
        for spelling in ["ec-3", "EAC3", "AC3 PLUS", "eac3"] {
            assert_eq!(codec_class(spelling), CodecClass::Ac3Plus, "{spelling}");
        }
        for spelling in ["ac3", "AC-3"] {
            assert_eq!(codec_class(spelling), CodecClass::Ac3, "{spelling}");
        }
        for spelling in ["truehd", "TrueHD", "MLP"] {
            assert_eq!(codec_class(spelling), CodecClass::TrueHd, "{spelling}");
        }
        for spelling in ["aac", "AAC"] {
            assert_eq!(codec_class(spelling), CodecClass::Aac, "{spelling}");
        }
        assert_eq!(codec_class("flac"), CodecClass::Flac);
        assert_eq!(codec_class("opus"), CodecClass::Opus);
        assert_eq!(codec_class("vorbis"), CodecClass::Vorbis);
        assert_eq!(codec_class("mp3"), CodecClass::Mp3);
        assert_eq!(codec_class("pcm_s16le"), CodecClass::Pcm);
        assert_eq!(codec_class("PCM"), CodecClass::Pcm);
        assert_eq!(codec_class("alac"), CodecClass::Other("alac".to_string()));
        assert_eq!(codec_class("ALAC"), CodecClass::Other("alac".to_string()));
        assert_eq!(codec_class(""), CodecClass::Other(String::new()));
    }

    #[test]
    fn unknown_codec_matches_only_itself() {
        let container = [ct(0, "alac", 2, "eng")];
        let service = [svc(0, "ALAC", 2, "eng")];
        assert_eq!(map_tracks(&container, &service), Ok(vec![0]));
        let other = [svc(0, "FLAC", 2, "eng")];
        assert_eq!(map_tracks(&container, &other), Err(TrackMapError::NoMatch));
    }

    /// The blanket impl: mapping over `&FakeService` values works with no extra adapter.
    #[test]
    fn references_impl_service_track_view() {
        let container = [ct(0, "aac", 2, ""), ct(1, "vorbis", 2, "")];
        let a = svc(0, "Vorbis", 2, "");
        let b = svc(1, "AAC", 2, "");
        let refs: Vec<&FakeService> = vec![&a, &b];
        assert_eq!(map_tracks(&container, &refs), Ok(vec![1, 0]));
    }

    /// The result is in ordinal order even when the slice arrives shuffled: ordinal 0 is
    /// the Vorbis track here, so it comes first in the answer.
    #[test]
    fn ordinal_order_governs_result_even_if_slice_shuffled() {
        let container = [ct(1, "aac", 2, "eng"), ct(0, "vorbis", 2, "eng")];
        let service = [svc(0, "Vorbis", 2, "eng"), svc(1, "AAC", 2, "eng")];
        assert_eq!(map_tracks(&container, &service), Ok(vec![0, 1]));
    }

    #[test]
    fn deterministic_repeat_calls() {
        let container = [
            ct(0, "aac", 2, ""),
            ct(1, "aac", 2, ""),
            ct(2, "vorbis", 2, ""),
            ct(3, "vorbis", 2, ""),
        ];
        let service = [
            svc(0, "AAC", 2, ""),
            svc(1, "Vorbis", 2, ""),
            svc(2, "AAC", 2, ""),
            svc(3, "Vorbis", 2, ""),
        ];
        let first = map_tracks(&container, &service);
        let second = map_tracks(&container, &service);
        assert_eq!(first, second);
        assert_eq!(first, Ok(vec![0, 2, 1, 3]));
    }

    #[test]
    fn three_track_mixed_permutation() {
        let container = [
            ct(0, "dca", 6, "eng"),
            ct(1, "aac", 2, "eng"),
            ct(2, "dts-hd", 6, "fra"),
        ];
        let service = [
            svc(0, "AAC", 2, "eng"),
            svc(1, "DTS", 6, "fra"),
            svc(2, "DTS-HD MA", 6, "eng"),
        ];
        assert_eq!(map_tracks(&container, &service), Ok(vec![2, 0, 1]));
    }
}
