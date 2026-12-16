//! Container <-> service audio-track mapping for URI plays (PURE, no I/O).
//!
//! The TV service lists a file's audio tracks in its own order, which can differ from the
//! container's: a file holding `AAC, AAC, Vorbis, Vorbis` was listed by the service as
//! `AAC, Vorbis, AAC, Vorbis`, so a naive `index = container ordinal` selected the wrong
//! track and the service answered `200 Audio Codec Not Supported` (plan, "Multi-audio
//! mapping"). [`map_tracks`] closes that gap: it normalizes both lists to descriptors and
//! returns, for every container track, the service index `selectTrack` must be given —
//! but only when that answer is forced. Anything not forced declines to the feed path.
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
//!     fn pid(&self) -> Option<i64> { self.pid } // v3: the one method worth overriding
//! }
//! ```
//!
//! (`pid` has a default of `None`, so an impl without it still compiles — it just never
//! gets the PID fast path below.)
//!
//! The blanket `impl ... for &T where T: ServiceTrackView` below means callers holding
//! `&ServiceTrack` values need no adapter of their own.
//!
//! # Semantics (v2: strict duplicates, no declaration-order tie-break)
//!
//! Design review v2 (plan point 3) rejected declaration order as a tie-breaker: if two
//! rows share a normalized descriptor, the service's order is exactly the thing that
//! cannot be trusted — the real-world case is two tracks with an empty language. There is
//! therefore **no path in this module that uses order to choose between candidates**.
//! The rules, in precedence order:
//!
//! * **Result order.** `result[k]` is the service index for the container track with the
//!   k-th smallest `ordinal`. Callers pass the container slice in ordinal order, so in
//!   practice `result[i]` aligns with `container[i]`; processing in ordinal order anyway
//!   keeps the contract ("in ordinal order") true for a shuffled slice. Duplicate ordinals
//!   (malformed input) fall back to slice order: the sort is stable. (Ordinal order fixes
//!   the *shape* of the answer; it never picks a service track.)
//! * **Descriptor.** `(codec class, channels, lang)`, with `lang` trimmed and lower-cased.
//!   Codec classes fold the two spellings (see [`codec_class`]).
//! * **PID first — only when the sets coincide (v3, as corrected in review).** The
//!   service's `sourceInfo.audioTrackInfo` carries a PID per track. The container side
//!   cannot carry one yet: the pinned Jellyfin schema has no PID field, so
//!   [`ContainerTrack::pid`] is **inert until a local container probe (the flag-gated
//!   local demux) supplies it**; the field and this phase stay so the probe drops in
//!   without an API change. When the two sides' PID sets coincide *exactly* (same
//!   multiset of stated PIDs, non-empty), a PID is an exact key: tracks pair by PID
//!   alone, descriptors cover only the PID-less remainder (so two otherwise-identical
//!   AAC tracks with empty languages become `Ok` when their PIDs differ), and every
//!   accepted pair is still validated — a contradictory codec class, or channels the
//!   service declares that disagree with the container's stated channels, is
//!   [`TrackMapError::NoMatch`]. A PID repeated on either side while the sets coincide
//!   cannot be paired injectively: also `NoMatch`. In every other case — one-sided
//!   PIDs, differing namespaces, missing PIDs — PIDs are ignored and the descriptor
//!   rules below decide the whole list: nothing is declined merely because the two
//!   PID namespaces differ.
//! * **Different lengths** -> [`TrackMapError::CountMismatch`] (both lists empty is
//!   `Ok(vec![])`).
//! * **Duplicate descriptors** -> [`TrackMapError::Ambiguous`], always. If any normalized
//!   descriptor repeats within the container list or within the service list, the mapping
//!   is declined — even if the lists line up in the same order and look coherent. Same
//!   order is not evidence: it is the untrusted input. (Within the descriptor phase this
//!   covers only the PID-less tracks; PID-paired tracks never reach it.)
//! * **Compatibility** (candidate edges): codec classes must be equal — always. `channels`
//!   must be equal, or either side may be `0` ("unknown"); `lang` must be equal, or either
//!   side may be empty ("not stated": the contract says the service leaves it empty when
//!   it does not say). A wildcard edge is only a *candidate*: it can never manufacture a
//!   match on its own (next rule).
//! * **Uniqueness.** The descriptor phase returns `Ok` only when exactly one perfect
//!   assignment exists over the compatibility graph. Zero assignments ->
//!   [`TrackMapError::NoMatch`]; more than one -> [`TrackMapError::Ambiguous`] (this is
//!   what confines the wildcards above: an empty language or unknown channels may stand
//!   in only when no other candidate makes the assignment non-unique). Because a returned
//!   assignment is the *only* perfect one, the search order inside the matcher cannot
//!   influence the answer — there is nothing to tie-break.
//! * **Verifying the choice (v3).** After `selectTrack`, the session calls
//!   [`verify_choice`] with the `audioInfo` list the service just sent: the entry at the
//!   chosen index must agree **exactly** on codec class, channels and language — no
//!   wildcards, so a 2ch/6ch swap is caught — and on PID, where both sides state one. An
//!   index that is absent, duplicated, or holding a different track is
//!   [`TrackMapError::NoMatch`] — the mapping's word is never taken alone.
//! * **DTS core vs HD.** `dca`, `DTS`, `DTS-HD`, `DTS:X` are ONE class (`Dts`): the service
//!   spelling does not reliably distinguish core from HD, so a container holding both with
//!   the same channels and language gives them identical descriptors — and under the
//!   duplicate rule that is `Ambiguous`, whichever way the service spells them. The
//!   session's `TrackSelected` verification (plan step 5) stays a backstop, never a
//!   substitute for a forced mapping.
//! * **Diagnostics.** A successful map renders through the closed serializer
//!   (`UriDiag::Map` with `order=` from `diag::order_token`); [`describe`] is the
//!   plain fragment of that rendering for non-log callers. Each refusal maps to a
//!   closed `MapDecline` token ([`TrackMapError::as_log_reason`]) — no free text
//!   ever reaches a `uri:` line.
//! * **Determinism.** No hash maps anywhere: linear scans over vectors in fixed orders, so
//!   the same inputs always produce the same output (or the same error).
//!
//! # Snapshot mapping (`map_snapshot_tracks`, container facts carried by the route)
//!
//! [`map_tracks`] above compares two lists the GLUE built from the service's own reports. The
//! route now also carries the CONTAINER's audio facts frozen at the resolve
//! (`route::AudioTrackFacts`: ordinal via `metadata::audio_ordinal`, codec, channels, ISO
//! 639-2/3 `lang_code`, sid), and the service can list the same file's tracks in a DIFFERENT
//! order than the container (device file `04a78e19…`: container `[dts 6 eng, ac3 6 ita]`,
//! service `sourceInfo` `[ac3 6 it, dts 6 en]` — treating the container ordinal as a service
//! index there selects the Italian AC3 while the app reports DTS English).
//! [`map_snapshot_tracks`] is the forced container→service map for that pair:
//!
//! * **Language is canonicalized** through `metadata::lang_key` on BOTH sides (ISO 639-1
//!   `"it"`/`"en"` from the service and 639-2/3 `"ita"`/`"eng"` from the server fold onto one
//!   key; empty/unknown stays empty). Two known-but-different canonical languages are
//!   incompatible — never a match.
//! * **Exact-multiset fast path.** Descriptor = `(codec class, channels, canonical lang)`. When
//!   the two sides' descriptor MULTISETS coincide exactly, occurrences pair stably: the k-th
//!   container occurrence of a descriptor takes the k-th service occurrence. This is the one
//!   place order pairs tracks — and only because the multiset equality proves both lists hold
//!   the same tracks, so a duplicated descriptor (two `ac3 2 en`) resolves by occurrence
//!   instead of declining (the `e69b596c…` DTS:X shape). Without multiset equality this
//!   pairing never runs.
//! * **Wildcard fallback.** When the multisets differ (an unstated channel count `0` or empty
//!   language on one side), only the ONE perfect assignment over the compatibility graph
//!   (codec class equal; channels equal-or-`0`; canonical lang equal-or-empty) is accepted —
//!   zero assignments is `NoMatch`, more than one is `Ambiguous`, exactly as [`map_tracks`].
//! * **PID** behaves as in [`map_tracks`]: pairing by PID only when the stated-PID multisets
//!   coincide exactly (validated on codec, compatible channels and compatible canonical
//!   language), the PID-less remainder by the rules above; otherwise PIDs are ignored.
//! * Counts that differ decline `CountMismatch`; a multiset mismatch with no forced assignment
//!   declines `NoMatch`/`Ambiguous`. [`map_tracks`] itself is unchanged (the glue's fallback
//!   when no container snapshot exists).
//!
//! Integration note: `player/uri/mod.rs` (another lane) declares this module; the
//! module-level `allow(dead_code)` below covers the staged interval before
//! `player::uri::session` consumes `map_tracks` — drop it then.

#![allow(dead_code)] // staged: player::uri::session (route lane) consumes map_tracks at
// integration; until then only the tests call it

/// One audio track as the container (the file / the server's stream record) describes it.
///
/// `ordinal` is the track's position in container order and the identity the state machine
/// keeps; [`map_tracks`] returns its answers in ascending `ordinal` order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerTrack {
    /// Position in container order (what the plan calls the container ordinal).
    pub ordinal: i64,
    /// The container-side track PID (`sourceInfo.audioTrackInfo`), where stated: an exact
    /// key against the service's PID (v3). Inert until a local container probe supplies
    /// it (the pinned Jellyfin schema has none); `None` leaves the track to descriptors.
    pub pid: Option<i64>,
    /// The container's spelling: `"dca"`, `"ec-3"`, `"truehd"`, `"aac"`, ...
    pub codec: String,
    /// Channel count; `0` means "unknown" (see the module doc's compatibility rule).
    pub channels: u32,
    /// Language tag as stated; empty means "not stated".
    pub lang: String,
}

/// Why a mapping was refused. Every variant sends the play to the feed path (plan steps
/// 2–4, v2 point 3): the error says which kind of refusal it was, never a partial guess.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackMapError {
    /// The lists have different lengths; matching would be guessing.
    CountMismatch,
    /// The mapping is not forced: duplicate normalized descriptors, or more than one
    /// complete assignment survives (wildcards included). Never settled by order.
    Ambiguous,
    /// No complete assignment exists (some container track matches no unused service track).
    NoMatch,
}

impl TrackMapError {
    /// This refusal as a closed T6 decline token (diagnostics grammar): the
    /// caller emits `UriDiag::Map { ok: false, reason }`, never free text.
    /// (Signature changed from `&'static str` to the closed enum — no caller
    /// outside this module consumed the string form.)
    pub fn as_log_reason(self) -> nj_platform::tv::uri::diag::MapDecline {
        use nj_platform::tv::uri::diag::MapDecline;
        match self {
            TrackMapError::CountMismatch => MapDecline::CountMismatch,
            TrackMapError::Ambiguous => MapDecline::Ambiguous,
            TrackMapError::NoMatch => MapDecline::NoMatch,
        }
    }

    /// This refusal as the precise closed runtime reason a handoff carries to
    /// the surfaces (the Info line): the startup mapping decline must name
    /// WHY it declined (ambiguous / count mismatch / no match), never the
    /// coarse stop-shaped token that fell back to `service-error`.
    pub fn as_runtime_reason(self) -> nj_platform::tv::uri::diag::RuntimeReason {
        use nj_platform::tv::uri::diag::RuntimeReason;
        match self {
            TrackMapError::CountMismatch => RuntimeReason::MapCountMismatch,
            TrackMapError::Ambiguous => RuntimeReason::MapAmbiguous,
            TrackMapError::NoMatch => RuntimeReason::MapNoMatch,
        }
    }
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
/// pure module never names that type. Note there is deliberately no `selected` here: v2
/// point 3 puts the service's current track in `audioInfo.track`, which is the session's
/// concern, not the mapping's.
pub trait ServiceTrackView {
    /// Position in the service's own list — the value `selectTrack` takes.
    fn index(&self) -> i64;
    /// The service's codec spelling: `"DTS"`, `"AC3 PLUS"`, `"AAC"`, ...
    fn codec(&self) -> &str;
    /// Channel count; `0` means "unknown" (see the module doc's compatibility rule).
    fn channels(&self) -> u32;
    /// Language tag as stated; empty when the service does not say.
    fn lang(&self) -> &str;
    /// The service-side track PID (`sourceInfo.audioTrackInfo`), where the service states
    /// one. Default `None` so existing impls keep compiling; overriding it opts the whole
    /// list into exact PID pairing (module doc, "PID first").
    fn pid(&self) -> Option<i64> {
        None
    }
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
    fn pid(&self) -> Option<i64> {
        (**self).pid()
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

/// The T6 `order=` fragment of a successful map (`0>2,1>0,2>1`): delegated to
/// the serializer's `order_token`, so the rendering can contain only digits,
/// `>` and `,` by construction.
pub fn describe(map: &[i64]) -> String {
    nj_platform::tv::uri::diag::order_token(map)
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
    /// on either side. Compatibility only nominates candidates — [`map_tracks`] still
    /// requires the assignment to be unique before it trusts any of them.
    fn compatible(&self, other: &Descriptor) -> bool {
        self.codec == other.codec
            && (self.channels == 0 || other.channels == 0 || self.channels == other.channels)
            && (self.lang.is_empty() || other.lang.is_empty() || self.lang == other.lang)
    }
}

fn normalize_lang(raw: &str) -> String {
    raw.trim().to_ascii_lowercase()
}

fn has_duplicate_descriptor(descs: &[Descriptor]) -> bool {
    for i in 0..descs.len() {
        for j in (i + 1)..descs.len() {
            if descs[i] == descs[j] {
                return true;
            }
        }
    }
    false
}

/// Map container tracks to service indices: `result[k]` is the [`ServiceTrackView::index`]
/// to hand `selectTrack` for the container track with the k-th smallest
/// [`ContainerTrack::ordinal`]. Returns `Ok` only when the assignment is forced (module
/// doc); every other outcome is a typed refusal for the feed path.
pub fn map_tracks<S: ServiceTrackView>(
    container: &[ContainerTrack],
    service: &[S],
) -> Result<Vec<i64>, TrackMapError> {
    if container.len() != service.len() {
        return Err(TrackMapError::CountMismatch);
    }
    let n = container.len();

    // Container rows in ordinal order (stable: duplicate ordinals keep slice order).
    // This fixes the shape of the result only; it never chooses a service track.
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

    let container_pids: Vec<Option<i64>> = order.iter().map(|&i| container[i].pid).collect();
    let service_pids: Vec<Option<i64>> = service.iter().map(|s| s.pid()).collect();

    let assignment = assign(&container_desc, &service_desc, &container_pids, &service_pids)?;
    Ok(assignment.iter().map(|&j| service[j].index()).collect())
}

/// The canonical language key of one snapshot descriptor: `metadata::lang_key` folds the
/// ISO 639-1 spelling one side states (`"it"`) and the 639-2/3 spelling the other states
/// (`"ita"`) onto one key; an empty/unknown tag stays empty (the compatibility wildcard).
fn canonical_lang(raw: &str) -> String {
    crate::metadata::lang_key(raw)
        .map(|key| key.into_owned())
        .unwrap_or_default()
}

/// Map CONTAINER facts frozen by the route to service indices: `result[k]` is the
/// [`ServiceTrackView::index`] to hand `selectTrack` for the container track with the k-th
/// smallest [`ContainerTrack::ordinal`]. This is [`map_tracks`]' container-snapshot sibling
/// (module doc, "Snapshot mapping"): language canonicalized via `metadata::lang_key` on both
/// sides, and duplicated descriptors paired by stable occurrence ONLY when the two sides'
/// canonical descriptor multisets coincide exactly — otherwise exactly one perfect
/// compatibility assignment may stand, and anything else declines.
pub fn map_snapshot_tracks<S: ServiceTrackView>(
    container: &[ContainerTrack],
    service: &[S],
) -> Result<Vec<i64>, TrackMapError> {
    if container.len() != service.len() {
        return Err(TrackMapError::CountMismatch);
    }
    let n = container.len();

    // Container rows in ordinal order (stable: duplicate ordinals keep slice order), so
    // `result[k]` aligns with the k-th smallest ordinal, as in `map_tracks`.
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by_key(|&i| container[i].ordinal);
    let container_desc: Vec<Descriptor> = order
        .iter()
        .map(|&i| Descriptor {
            codec: codec_class(&container[i].codec),
            channels: container[i].channels,
            lang: canonical_lang(&container[i].lang),
        })
        .collect();
    let service_desc: Vec<Descriptor> = service
        .iter()
        .map(|s| Descriptor {
            codec: codec_class(s.codec()),
            channels: s.channels(),
            lang: canonical_lang(s.lang()),
        })
        .collect();

    let container_pids: Vec<Option<i64>> = order.iter().map(|&i| container[i].pid).collect();
    let service_pids: Vec<Option<i64>> = service.iter().map(|s| s.pid()).collect();

    let assignment = assign_snapshot(&container_desc, &service_desc, &container_pids, &service_pids)?;
    Ok(assignment.iter().map(|&j| service[j].index()).collect())
}

/// The snapshot twin of [`assign`]: PID pairing when the stated-PID multisets coincide
/// exactly (validated on codec class, compatible channels and compatible canonical language),
/// the PID-less remainder by [`descriptor_snapshot_assignment`]; descriptors decide the whole
/// list whenever the PID sets do not coincide. Rows are in ordinal order, columns in service
/// declaration order; the lists have equal length (the caller checked).
fn assign_snapshot(
    container_desc: &[Descriptor],
    service_desc: &[Descriptor],
    container_pids: &[Option<i64>],
    service_pids: &[Option<i64>],
) -> Result<Vec<usize>, TrackMapError> {
    let n = container_desc.len();

    let mut container_set: Vec<i64> = container_pids.iter().filter_map(|p| *p).collect();
    let mut service_set: Vec<i64> = service_pids.iter().filter_map(|p| *p).collect();
    container_set.sort_unstable();
    service_set.sort_unstable();
    if container_set.is_empty() || container_set != service_set {
        return descriptor_snapshot_assignment(container_desc, service_desc);
    }

    if has_duplicate_pid(container_pids) || has_duplicate_pid(service_pids) {
        return Err(TrackMapError::NoMatch);
    }
    let mut assignment = vec![0usize; n];
    for (row, pid) in container_pids.iter().enumerate() {
        if let Some(pid) = pid {
            let col = (0..n)
                .find(|&j| service_pids[j] == Some(*pid))
                .ok_or(TrackMapError::NoMatch)?;
            // A PID pair is still validated: codec class must agree, channels must not
            // contradict (0 = undeclared), and two KNOWN canonical languages must agree.
            if container_desc[row].codec != service_desc[col].codec {
                return Err(TrackMapError::NoMatch);
            }
            let want_ch = container_desc[row].channels;
            let got_ch = service_desc[col].channels;
            if got_ch != 0 && want_ch != 0 && want_ch != got_ch {
                return Err(TrackMapError::NoMatch);
            }
            let want_lang = &container_desc[row].lang;
            let got_lang = &service_desc[col].lang;
            if !want_lang.is_empty() && !got_lang.is_empty() && want_lang != got_lang {
                return Err(TrackMapError::NoMatch);
            }
            assignment[row] = col;
        }
    }

    let rest_rows: Vec<usize> = (0..n).filter(|&i| container_pids[i].is_none()).collect();
    let rest_cols: Vec<usize> = (0..n).filter(|&j| service_pids[j].is_none()).collect();
    let container_rest: Vec<Descriptor> =
        rest_rows.iter().map(|&i| container_desc[i].clone()).collect();
    let service_rest: Vec<Descriptor> =
        rest_cols.iter().map(|&j| service_desc[j].clone()).collect();
    let rest_assignment = descriptor_snapshot_assignment(&container_rest, &service_rest)?;
    for (k, &row) in rest_rows.iter().enumerate() {
        assignment[row] = rest_cols[rest_assignment[k]];
    }
    Ok(assignment)
}

/// The snapshot descriptor phase. When the canonical descriptor multisets coincide EXACTLY
/// the pairing is stable occurrence order (k-th container occurrence ↔ k-th service
/// occurrence) — the sanctioned resolution for duplicated descriptors, available only under
/// that equality. Otherwise a wildcard may stand only inside the ONE perfect compatibility
/// assignment (`unique_perfect_assignment`); zero is `NoMatch`, more than one `Ambiguous`.
/// The lists have equal length (the caller checked).
fn descriptor_snapshot_assignment(
    container_desc: &[Descriptor],
    service_desc: &[Descriptor],
) -> Result<Vec<usize>, TrackMapError> {
    if let Some(assignment) = stable_multiset_assignment(container_desc, service_desc) {
        return Ok(assignment);
    }
    let compat: Vec<Vec<bool>> = container_desc
        .iter()
        .map(|c| service_desc.iter().map(|s| c.compatible(s)).collect())
        .collect();
    unique_perfect_assignment(&compat)
}

/// Pair k-th container occurrence with k-th service occurrence of each descriptor, or `None`
/// when the multisets differ (some container descriptor has no unused service counterpart —
/// under equal length that is exactly multiset inequality). Positions are relative to the
/// given lists (container in ordinal order, service in declaration order).
fn stable_multiset_assignment(
    container_desc: &[Descriptor],
    service_desc: &[Descriptor],
) -> Option<Vec<usize>> {
    let n = container_desc.len();
    let mut used = vec![false; n];
    let mut assignment = vec![0usize; n];
    for (row, want) in container_desc.iter().enumerate() {
        let col = (0..n).find(|&j| !used[j] && &service_desc[j] == want)?;
        used[col] = true;
        assignment[row] = col;
    }
    Some(assignment)
}

/// Pair every row with a column: by exact PID when the two sides' PID sets coincide
/// exactly, by descriptor for the rest — and by descriptor for the whole list whenever
/// the sets do not coincide (module doc, "PID first"). Rows are in ordinal order,
/// columns in service declaration order; the returned positions are relative to those
/// lists. The two lists have equal length (the caller checked).
fn assign(
    container_desc: &[Descriptor],
    service_desc: &[Descriptor],
    container_pids: &[Option<i64>],
    service_pids: &[Option<i64>],
) -> Result<Vec<usize>, TrackMapError> {
    let n = container_desc.len();

    // The PID phase runs only when the stated-PID multisets coincide exactly (and at
    // least one PID is stated). Anything else — one-sided PIDs, differing namespaces —
    // falls back to descriptors over the whole list: never `NoMatch` for that alone.
    let mut container_set: Vec<i64> = container_pids.iter().filter_map(|p| *p).collect();
    let mut service_set: Vec<i64> = service_pids.iter().filter_map(|p| *p).collect();
    container_set.sort_unstable();
    service_set.sort_unstable();
    if container_set.is_empty() || container_set != service_set {
        return descriptor_assignment(container_desc, service_desc);
    }

    // The sets coincide: every container PID has exactly one service counterpart —
    // unless a PID repeats on a side, which cannot be paired injectively by PID alone.
    if has_duplicate_pid(container_pids) || has_duplicate_pid(service_pids) {
        return Err(TrackMapError::NoMatch);
    }
    let mut assignment = vec![0usize; n];
    for (row, pid) in container_pids.iter().enumerate() {
        if let Some(pid) = pid {
            let col = (0..n)
                .find(|&j| service_pids[j] == Some(*pid))
                .ok_or(TrackMapError::NoMatch)?;
            // An accepted PID pair is still validated: the codec class must agree, and
            // so must the channels where the service declares them (`0` = undeclared)
            // and the container states them. Language is not checked here — the PID is
            // the identity; `verify_choice` checks the descriptor exactly afterwards.
            if container_desc[row].codec != service_desc[col].codec {
                return Err(TrackMapError::NoMatch);
            }
            let want_ch = container_desc[row].channels;
            let got_ch = service_desc[col].channels;
            if got_ch != 0 && want_ch != 0 && want_ch != got_ch {
                return Err(TrackMapError::NoMatch);
            }
            assignment[row] = col;
        }
    }

    // The PID-less remainder on both sides goes through the descriptor rules. (Sizes
    // necessarily match: the PID counts coincide, as just checked.)
    let rest_rows: Vec<usize> = (0..n).filter(|&i| container_pids[i].is_none()).collect();
    let rest_cols: Vec<usize> = (0..n).filter(|&j| service_pids[j].is_none()).collect();
    let container_rest: Vec<Descriptor> =
        rest_rows.iter().map(|&i| container_desc[i].clone()).collect();
    let service_rest: Vec<Descriptor> =
        rest_cols.iter().map(|&j| service_desc[j].clone()).collect();
    let rest_assignment = descriptor_assignment(&container_rest, &service_rest)?;
    for (k, &row) in rest_rows.iter().enumerate() {
        assignment[row] = rest_cols[rest_assignment[k]];
    }
    Ok(assignment)
}

fn has_duplicate_pid(pids: &[Option<i64>]) -> bool {
    for i in 0..pids.len() {
        if let Some(pid) = pids[i] {
            for &other in pids.iter().skip(i + 1) {
                if other == Some(pid) {
                    return true;
                }
            }
        }
    }
    false
}

/// The descriptor phase (v2 rules): duplicate normalized descriptors -> `Ambiguous`;
/// exactly one perfect assignment over the compatibility graph -> that assignment (as
/// positions in the given lists); none -> `NoMatch`; more than one -> `Ambiguous`.
/// The lists have equal length (the caller checked).
fn descriptor_assignment(
    container_desc: &[Descriptor],
    service_desc: &[Descriptor],
) -> Result<Vec<usize>, TrackMapError> {
    // v2 point 3: a repeated normalized descriptor on either side is `Ambiguous`,
    // always — the service's order is exactly what cannot be trusted to separate them,
    // even when both lists happen to line up. (This also covers identical rows feeding
    // the uniqueness check below: duplicates are refused before matching even starts.)
    if has_duplicate_descriptor(container_desc) || has_duplicate_descriptor(service_desc) {
        return Err(TrackMapError::Ambiguous);
    }

    let compat: Vec<Vec<bool>> = container_desc
        .iter()
        .map(|c| service_desc.iter().map(|s| c.compatible(s)).collect())
        .collect();
    unique_perfect_assignment(&compat)
}

/// The ONE perfect assignment of a compatibility matrix, or the typed refusal: none ->
/// `NoMatch`, more than one -> `Ambiguous`. Shared by [`descriptor_assignment`] (after its
/// duplicate refusal) and [`descriptor_snapshot_assignment`]'s wildcard fallback.
fn unique_perfect_assignment(compat: &[Vec<bool>]) -> Result<Vec<usize>, TrackMapError> {
    let n = compat.len();

    let Some(assignment) = find_perfect_assignment(compat) else {
        return Err(TrackMapError::NoMatch);
    };

    // Uniqueness: if any row can take a different column in some other perfect
    // assignment, the mapping is not forced. This is the rule that confines the
    // wildcards — an empty language or unknown channels may stand in only when no
    // second assignment survives. When this loop finds nothing, `assignment` is the
    // ONLY perfect assignment, so whichever matching the search happened to build
    // first is the answer; search order tie-breaks nothing.
    for i in 0..n {
        for j in 0..n {
            if j == assignment[i] || !compat[i][j] {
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

    Ok(assignment)
}

/// Verify a `selectTrack` choice against the `audioInfo` the service reports (v3): the
/// entry whose [`ServiceTrackView::index`] is `chosen_service` must agree with `expect`
/// on codec class, channels and language — **exactly**, with none of the mapping's
/// wildcards (an unstated channel count or language on either side is a disagreement,
/// not a pass; this is the check that exposes a 2ch/6ch swap) — and on PID, where both
/// sides state one. Matching PID with a different codec (the container side
/// misdescribes the track) is a refusal, as is an absent or duplicated index. Every
/// refusal is [`TrackMapError::NoMatch`]: this index does not hold the expected track.
pub fn verify_choice<S: ServiceTrackView>(
    service: &[S],
    chosen_service: i64,
    expect: &ContainerTrack,
) -> Result<(), TrackMapError> {
    let mut found: Option<&S> = None;
    for track in service {
        if track.index() == chosen_service {
            if found.is_some() {
                return Err(TrackMapError::NoMatch);
            }
            found = Some(track);
        }
    }
    let Some(track) = found else {
        return Err(TrackMapError::NoMatch);
    };
    if let (Some(want), Some(got)) = (expect.pid, track.pid()) {
        if want != got {
            return Err(TrackMapError::NoMatch);
        }
    }
    let want = Descriptor {
        codec: codec_class(&expect.codec),
        channels: expect.channels,
        lang: normalize_lang(&expect.lang),
    };
    let got = Descriptor {
        codec: codec_class(track.codec()),
        channels: track.channels(),
        lang: normalize_lang(track.lang()),
    };
    // Exact agreement, no wildcards: `0` channels and empty language must match
    // literally, or the index is holding a different track than the one asked for.
    if want.codec == got.codec && want.channels == got.channels && want.lang == got.lang {
        Ok(())
    } else {
        Err(TrackMapError::NoMatch)
    }
}

/// One perfect assignment of the compatibility matrix, or `None` if there is none
/// (Kuhn's augmenting paths, rows and columns visited in index order). The caller
/// verifies uniqueness before trusting the result — see [`map_tracks`].
fn find_perfect_assignment(compat: &[Vec<bool>]) -> Option<Vec<usize>> {
    let n = compat.len();
    let cols_free = vec![true; n];
    let mut match_of_col: Vec<Option<usize>> = vec![None; n];
    for row in 0..n {
        let mut seen = vec![false; n];
        if !augment(row, compat, &cols_free, &mut seen, &mut match_of_col) {
            return None;
        }
    }
    let mut assignment = vec![0usize; n];
    for (col, matched) in match_of_col.iter().enumerate() {
        let row = (*matched).expect("augment matched every row");
        assignment[row] = col;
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
            pid: None,
            codec: codec.to_string(),
            channels,
            lang: lang.to_string(),
        }
    }

    fn ct_pid(
        ordinal: i64,
        codec: &str,
        channels: u32,
        lang: &str,
        pid: i64,
    ) -> ContainerTrack {
        ContainerTrack {
            pid: Some(pid),
            ..ct(ordinal, codec, channels, lang)
        }
    }

    /// Stand-in for the core's `ServiceTrack`: the trait seam is all the mapping may see.
    struct FakeService {
        index: i64,
        codec: &'static str,
        channels: u32,
        lang: &'static str,
        pid: Option<i64>,
    }

    fn svc(index: i64, codec: &'static str, channels: u32, lang: &'static str) -> FakeService {
        FakeService {
            index,
            codec,
            channels,
            lang,
            pid: None,
        }
    }

    fn svc_pid(
        index: i64,
        codec: &'static str,
        channels: u32,
        lang: &'static str,
        pid: i64,
    ) -> FakeService {
        FakeService {
            pid: Some(pid),
            ..svc(index, codec, channels, lang)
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
        fn pid(&self) -> Option<i64> {
            self.pid
        }
    }

    /// The queen case (v2 form): the observed `AAC, AAC, Vorbis, Vorbis` file listed by
    /// the service as `AAC, Vorbis, AAC, Vorbis`. Every descriptor is distinct (channels
    /// separate the two AACs and the two Vorbis tracks), so the assignment is forced:
    /// container track 1 (second AAC) takes service index 2, track 2 takes 1. With
    /// identical descriptors this same shape is `Ambiguous` — see the duplicate tests.
    #[test]
    fn permuted_service_aac_vorbis_aac_vorbis() {
        let container = [
            ct(0, "aac", 2, ""),
            ct(1, "aac", 6, ""),
            ct(2, "vorbis", 2, ""),
            ct(3, "vorbis", 6, ""),
        ];
        let service = [
            svc(0, "AAC", 2, ""),
            svc(1, "Vorbis", 2, ""),
            svc(2, "AAC", 6, ""),
            svc(3, "Vorbis", 6, ""),
        ];
        assert_eq!(map_tracks(&container, &service), Ok(vec![0, 2, 1, 3]));
    }

    /// Same distinct-descriptor file, service in container order: identity mapping.
    #[test]
    fn identical_order_distinct_descriptors_aac_aac_vorbis_vorbis() {
        let container = [
            ct(0, "aac", 2, ""),
            ct(1, "aac", 6, ""),
            ct(2, "vorbis", 2, ""),
            ct(3, "vorbis", 6, ""),
        ];
        let service = [
            svc(0, "AAC", 2, ""),
            svc(1, "AAC", 6, ""),
            svc(2, "Vorbis", 2, ""),
            svc(3, "Vorbis", 6, ""),
        ];
        assert_eq!(map_tracks(&container, &service), Ok(vec![0, 1, 2, 3]));
    }

    #[test]
    fn service_reversed_two_tracks() {
        let container = [ct(0, "aac", 2, "eng"), ct(1, "vorbis", 2, "eng")];
        let service = [svc(0, "Vorbis", 2, "eng"), svc(1, "AAC", 2, "eng")];
        assert_eq!(map_tracks(&container, &service), Ok(vec![1, 0]));
    }

    /// Two AAC tracks identical in codec and channels, told apart only by language
    /// (`ita` before `eng` in the container), listed inverted by the service. The
    /// descriptors are distinct, so the language — not the order — settles it.
    #[test]
    fn lang_disambiguates_inverted_ita_eng() {
        let container = [ct(0, "aac", 2, "ita"), ct(1, "aac", 2, "eng")];
        let service = [svc(0, "AAC", 2, "eng"), svc(1, "AAC", 2, "ita")];
        assert_eq!(map_tracks(&container, &service), Ok(vec![1, 0]));
    }

    /// v1 fell back to declaration order here (and returned the service indices 5, 9).
    /// v2: identical descriptors are `Ambiguous`, always — even when the indices look
    /// coherent, order is the untrusted input.
    #[test]
    fn identical_descriptors_are_ambiguous_never_declaration_order() {
        let container = [ct(0, "aac", 2, "eng"), ct(1, "aac", 2, "eng")];
        let service = [svc(5, "AAC", 2, "eng"), svc(9, "AAC", 2, "eng")];
        assert_eq!(
            map_tracks(&container, &service),
            Err(TrackMapError::Ambiguous)
        );
    }

    /// The real-world shape from review point 3: two tracks whose language nobody
    /// stated. v1 passed this silently in declaration order — with, potentially, the
    /// wrong index. Now: `Ambiguous`.
    #[test]
    fn duplicate_descriptors_with_empty_lang_is_ambiguous() {
        let container = [ct(0, "aac", 2, ""), ct(1, "aac", 2, "")];
        let service = [svc(0, "AAC", 2, ""), svc(1, "AAC", 2, "")];
        assert_eq!(
            map_tracks(&container, &service),
            Err(TrackMapError::Ambiguous)
        );
    }

    /// Identical AAC pair, service in the same order: v1 returned `Ok[0, 1]`. The
    /// aligned order proves nothing (it is the thing under suspicion), so: `Ambiguous`.
    #[test]
    fn duplicate_identical_aac_is_ambiguous_even_if_order_looks_right() {
        let container = [ct(0, "aac", 2, "eng"), ct(1, "aac", 2, "eng")];
        let service = [svc(0, "AAC", 2, "eng"), svc(1, "AAC", 2, "eng")];
        assert_eq!(
            map_tracks(&container, &service),
            Err(TrackMapError::Ambiguous)
        );
    }

    #[test]
    fn absent_lang_both_sides_matches_on_codec() {
        let container = [ct(0, "aac", 2, ""), ct(1, "vorbis", 2, "")];
        let service = [svc(0, "Vorbis", 2, ""), svc(1, "AAC", 2, "")];
        assert_eq!(map_tracks(&container, &service), Ok(vec![1, 0]));
    }

    /// The service states no language for a container pair that differs only by
    /// language: the service descriptors are literal duplicates, so `Ambiguous` — the
    /// wildcard cannot rescue a group the duplicate rule already refuses.
    #[test]
    fn absent_lang_service_side_is_ambiguous() {
        let container = [ct(0, "aac", 2, "eng"), ct(1, "aac", 2, "fra")];
        let service = [svc(0, "AAC", 2, ""), svc(1, "AAC", 2, "")];
        assert_eq!(
            map_tracks(&container, &service),
            Err(TrackMapError::Ambiguous)
        );
    }

    /// A wildcard with nothing else claiming the slot: the unstated container language
    /// matches the service's `eng` AAC, and the assignment is unique, so it stands.
    #[test]
    fn absent_lang_container_side_is_wildcard() {
        let container = [ct(0, "aac", 2, ""), ct(1, "vorbis", 2, "eng")];
        let service = [svc(0, "Vorbis", 2, "eng"), svc(1, "AAC", 2, "eng")];
        assert_eq!(map_tracks(&container, &service), Ok(vec![1, 0]));
    }

    /// Empty service language used exactly once, where the valued candidate is already
    /// claimed by the track that needs it: unique assignment, wildcard allowed.
    #[test]
    fn wildcard_lang_ok_when_assignment_unique() {
        let container = [ct(0, "aac", 2, "eng"), ct(1, "aac", 2, "fra")];
        let service = [svc(0, "AAC", 2, "eng"), svc(1, "AAC", 2, "")];
        assert_eq!(map_tracks(&container, &service), Ok(vec![0, 1]));
    }

    /// Descriptors are all distinct, yet the empty language overlaps both rows: two
    /// perfect assignments survive, so the wildcard manufactures ambiguity — refused.
    /// (This is the uniqueness rule, with no duplicate descriptor anywhere.)
    #[test]
    fn wildcard_overlap_nonunique_is_ambiguous() {
        let container = [ct(0, "aac", 2, "eng"), ct(1, "aac", 2, "")];
        let service = [svc(0, "AAC", 2, "eng"), svc(1, "AAC", 2, "")];
        assert_eq!(
            map_tracks(&container, &service),
            Err(TrackMapError::Ambiguous)
        );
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

    /// Verified against v2: two empty lists have no duplicate group and exactly one
    /// (empty) assignment, so this stays `Ok(vec![])`.
    #[test]
    fn both_empty_is_ok_empty() {
        let container: [ContainerTrack; 0] = [];
        let service: [FakeService; 0] = [];
        assert_eq!(map_tracks(&container, &service), Ok(vec![]));
    }

    /// The DTS decision under v2: core and HD are one class, so container `dts-hd` +
    /// `dts` at equal channels/language are identical descriptors — `Ambiguous`,
    /// whichever way the service spells them. (v1 fell back to order here.)
    #[test]
    fn dts_hd_and_dts_same_descriptor_is_ambiguous() {
        let container = [ct(0, "dts-hd", 6, "eng"), ct(1, "dts", 6, "eng")];
        let service = [svc(0, "DTS", 6, "eng"), svc(1, "DTS-HD MA", 6, "eng")];
        assert_eq!(
            map_tracks(&container, &service),
            Err(TrackMapError::Ambiguous)
        );
        let swapped = [svc(0, "DTS-HD MA", 6, "eng"), svc(1, "DTS", 6, "eng")];
        assert_eq!(
            map_tracks(&container, &swapped),
            Err(TrackMapError::Ambiguous)
        );
    }

    #[test]
    fn ac3_and_ac3plus_are_distinct_classes() {
        let container = [ct(0, "ac3", 6, "eng"), ct(1, "ec-3", 6, "eng")];
        let service = [svc(0, "AC3 PLUS", 6, "eng"), svc(1, "AC-3", 6, "eng")];
        assert_eq!(map_tracks(&container, &service), Ok(vec![1, 0]));
    }

    /// A genuine tie: both container tracks say `eng`; the service says `eng` once and
    /// leaves the other unstated. Either service track can be the first container
    /// track, and no order may settle it.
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
    /// the Vorbis track here, so it comes first in the answer. (Ordinal order shapes the
    /// result; the service pick itself is forced by the descriptors.)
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
            ct(1, "aac", 6, ""),
            ct(2, "vorbis", 2, ""),
            ct(3, "vorbis", 6, ""),
        ];
        let service = [
            svc(0, "AAC", 2, ""),
            svc(1, "Vorbis", 2, ""),
            svc(2, "AAC", 6, ""),
            svc(3, "Vorbis", 6, ""),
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

    #[test]
    fn describe_formats_compact_log_line() {
        assert_eq!(describe(&[2, 0, 1]), "0>2,1>0,2>1");
        assert_eq!(describe(&[7]), "0>7");
        assert_eq!(describe(&[]), "");
    }

    #[test]
    fn as_log_reason_vocabulary() {
        use nj_platform::tv::uri::diag::{MapDecline, UriDiag};
        assert_eq!(
            TrackMapError::CountMismatch.as_log_reason(),
            MapDecline::CountMismatch
        );
        assert_eq!(
            TrackMapError::Ambiguous.as_log_reason(),
            MapDecline::Ambiguous
        );
        assert_eq!(TrackMapError::NoMatch.as_log_reason(), MapDecline::NoMatch);
        // The precise runtime reason each refusal hands off with (defect E):
        // a startup track-map decline names its real cause on the Info line.
        assert_eq!(
            TrackMapError::CountMismatch.as_runtime_reason(),
            nj_platform::tv::uri::diag::RuntimeReason::MapCountMismatch
        );
        assert_eq!(
            TrackMapError::Ambiguous.as_runtime_reason(),
            nj_platform::tv::uri::diag::RuntimeReason::MapAmbiguous
        );
        assert_eq!(
            TrackMapError::NoMatch.as_runtime_reason(),
            nj_platform::tv::uri::diag::RuntimeReason::MapNoMatch
        );
        // The closed T6 line a caller emits for a refusal: no free text anywhere.
        let line = UriDiag::Map {
            attempt: 1,
            ok: false,
            tracks: 4,
            order: None,
            reason: Some(TrackMapError::Ambiguous.as_log_reason()),
            dup: None,
        }
        .serialize();
        assert_eq!(line, "uri#1: map declined tracks=4 reason=ambiguous");
    }

    /// v3: the identical-AAC pair with empty languages is `Ambiguous` by descriptor
    /// (see `duplicate_descriptors_with_empty_lang_is_ambiguous`) — but with PIDs on
    /// both sides the exact key decides it, inverted service order and all.
    #[test]
    fn pid_disambiguates_identical_aac_with_empty_lang() {
        let container = [
            ct_pid(0, "aac", 2, "", 256),
            ct_pid(1, "aac", 2, "", 257),
        ];
        let service = [
            svc_pid(7, "AAC", 2, "", 257),
            svc_pid(3, "AAC", 2, "", 256),
        ];
        assert_eq!(map_tracks(&container, &service), Ok(vec![3, 7]));
    }

    /// PID on one side only: PIDs are ignored and descriptors decide the whole list,
    /// in both directions.
    #[test]
    fn pid_on_one_side_only_falls_back_to_descriptors() {
        let container = [
            ct_pid(0, "aac", 2, "ita", 256),
            ct_pid(1, "aac", 2, "eng", 257),
        ];
        let service = [svc(0, "AAC", 2, "eng"), svc(1, "AAC", 2, "ita")];
        assert_eq!(map_tracks(&container, &service), Ok(vec![1, 0]));

        let container = [ct(0, "aac", 2, "ita"), ct(1, "aac", 2, "eng")];
        let service = [
            svc_pid(0, "AAC", 2, "eng", 257),
            svc_pid(1, "AAC", 2, "ita", 256),
        ];
        assert_eq!(map_tracks(&container, &service), Ok(vec![1, 0]));
    }

    /// A PID stated twice on the service side: the sets do not coincide, so PIDs are
    /// ignored and descriptors decide the whole list (distinct languages -> forced).
    #[test]
    fn duplicate_service_pid_falls_back_to_descriptors() {
        let container = [
            ct_pid(0, "aac", 2, "ita", 256),
            ct_pid(1, "aac", 2, "eng", 257),
        ];
        let service = [
            svc_pid(0, "AAC", 2, "ita", 256),
            svc_pid(1, "AAC", 2, "eng", 256),
        ];
        assert_eq!(map_tracks(&container, &service), Ok(vec![0, 1]));
    }

    /// A container PID the service never lists: the sets differ, so no `NoMatch` for
    /// that alone — descriptors decide the whole list.
    #[test]
    fn mismatched_pid_sets_fall_back_to_descriptors() {
        let container = [
            ct_pid(0, "aac", 2, "ita", 256),
            ct_pid(1, "aac", 2, "eng", 257),
        ];
        let service = [
            svc_pid(0, "AAC", 2, "ita", 256),
            svc_pid(1, "AAC", 2, "eng", 999),
        ];
        assert_eq!(map_tracks(&container, &service), Ok(vec![0, 1]));
    }

    /// Mixed lists: the PID track is paired by PID, the PID-less remainder by
    /// descriptor — the remainder's descriptors are distinct, so the map is forced.
    #[test]
    fn pid_track_and_descriptor_remainder_compose() {
        let container = [
            ct_pid(0, "aac", 2, "", 256),
            ct(1, "vorbis", 2, "eng"),
            ct(2, "aac", 6, "fra"),
        ];
        let service = [
            svc(0, "AAC", 6, "fra"),
            svc_pid(1, "AAC", 2, "", 256),
            svc(2, "Vorbis", 2, "eng"),
        ];
        assert_eq!(map_tracks(&container, &service), Ok(vec![1, 2, 0]));
    }

    /// verify_choice: PIDs agree but the codec does not — the container side
    /// misdescribes the track the index actually holds. Refused.
    #[test]
    fn verify_choice_rejects_pid_match_with_different_codec() {
        let expect = ct_pid(0, "aac", 2, "eng", 5);
        let service = [svc_pid(9, "MP3", 2, "eng", 5)];
        assert_eq!(
            verify_choice(&service, 9, &expect),
            Err(TrackMapError::NoMatch)
        );
    }

    #[test]
    fn verify_choice_accepts_agreeing_track() {
        let expect = ct_pid(0, "aac", 2, "eng", 5);
        let service = [svc_pid(9, "AAC", 2, "eng", 5), svc(10, "Vorbis", 2, "eng")];
        assert_eq!(verify_choice(&service, 9, &expect), Ok(()));
        // An index `audioInfo` never listed holds nothing we asked for.
        assert_eq!(
            verify_choice(&service, 42, &expect),
            Err(TrackMapError::NoMatch)
        );
    }

    /// verify_choice is exact: a 2ch/6ch swap (the case it exists for) and an unstated
    /// language are both refusals, not wildcard passes.
    #[test]
    fn verify_choice_rejects_channel_and_lang_swap() {
        let expect = ct(0, "aac", 2, "eng");
        let swapped = [svc(0, "AAC", 6, "eng")];
        assert_eq!(
            verify_choice(&swapped, 0, &expect),
            Err(TrackMapError::NoMatch)
        );
        let unstated = [svc(0, "AAC", 2, "")];
        assert_eq!(
            verify_choice(&unstated, 0, &expect),
            Err(TrackMapError::NoMatch)
        );
    }

    /// Sets coincide, so the PID pair is accepted for pairing — then validated: equal
    /// PID, contradictory codec -> `NoMatch`.
    #[test]
    fn pid_pair_with_contradictory_codec_is_no_match() {
        let container = [ct_pid(0, "aac", 2, "eng", 5)];
        let service = [svc_pid(0, "MP3", 2, "eng", 5)];
        assert_eq!(map_tracks(&container, &service), Err(TrackMapError::NoMatch));
    }

    /// Sets coincide; channels the service declares (non-zero) disagree with the
    /// container's stated channels -> `NoMatch`. Undeclared service channels (`0`)
    /// cannot contradict, so the same pair passes.
    #[test]
    fn pid_pair_with_discordant_channels_is_no_match() {
        let container = [ct_pid(0, "aac", 6, "eng", 5)];
        let service = [svc_pid(0, "AAC", 2, "eng", 5)];
        assert_eq!(map_tracks(&container, &service), Err(TrackMapError::NoMatch));
        let undeclared = [svc_pid(0, "AAC", 0, "eng", 5)];
        assert_eq!(map_tracks(&container, &undeclared), Ok(vec![0]));
    }

    /// Negative service indices and PIDs are plain values: matched exactly like
    /// positive ones, returned as-is.
    #[test]
    fn negative_index_and_pid_are_plain_values() {
        let container = [ct_pid(0, "aac", 2, "eng", -7)];
        let service = [svc_pid(-3, "AAC", 2, "eng", -7)];
        assert_eq!(map_tracks(&container, &service), Ok(vec![-3]));
    }

    /// Anti-mutant (greedy first-fit): row 0's wildcards match service track 0 first,
    /// but only yielding it to the constrained row 1 completes the assignment. A
    /// first-fit walk returns `NoMatch` here; the augmenting-path match finds `Ok`.
    #[test]
    fn wildcard_first_row_must_yield_constrained_row() {
        let container = [ct(0, "aac", 0, ""), ct(1, "aac", 6, "eng")];
        let service = [svc(0, "AAC", 6, "eng"), svc(1, "AAC", 2, "fra")];
        assert_eq!(map_tracks(&container, &service), Ok(vec![1, 0]));
    }

    /// Anti-mutant (non-recursive augment): rows 0-2 need the augmenting chain
    /// R2->{S0} steals R1's column, R1 moves to S2, R0 keeps S1. Without recursive
    /// reassignment Kuhn stalls at row 2 and returns `NoMatch`; the unique perfect
    /// assignment is `[1, 2, 0]`.
    #[test]
    fn augmenting_path_reassigns_two_rows() {
        let container = [
            ct(0, "aac", 2, ""),
            ct(1, "aac", 0, "eng"),
            ct(2, "aac", 2, "eng"),
        ];
        let service = [
            svc(0, "AAC", 2, "eng"),
            svc(1, "AAC", 2, "fra"),
            svc(2, "AAC", 6, "eng"),
        ];
        assert_eq!(map_tracks(&container, &service), Ok(vec![1, 2, 0]));
    }

    // ---- map_snapshot_tracks: the container facts the route froze vs the service list ----

    /// The device case (`04a78e19…`): container `[dts 6 eng, ac3 6 ita]` (Jellyfin/ffprobe
    /// order, ISO 639-2/3), service `sourceInfo` `[ac3 6 it, dts 6 en]` (ISO 639-1). The
    /// canonical multisets coincide, so the map is forced — inverted: `[1, 0]`.
    #[test]
    fn snapshot_inverted_device_order_with_mixed_lang_spellings() {
        let container = [ct(0, "dts", 6, "eng"), ct(1, "ac3", 6, "ita")];
        let service = [svc(0, "AC3", 6, "it"), svc(1, "DTS", 6, "en")];
        assert_eq!(map_snapshot_tracks(&container, &service), Ok(vec![1, 0]));
    }

    /// The DTS:X shape (`e69b596c…`): `[dts 8 en, ac3 2 en, ac3 2 en]` on both sides. The two
    /// AC3 descriptors are duplicates, which `map_tracks` declines — the snapshot map pairs
    /// occurrences stably because the multisets coincide exactly: `[0, 1, 2]`.
    #[test]
    fn snapshot_duplicate_ac3_pair_by_occurrence() {
        let container = [
            ct(0, "dts", 8, "eng"),
            ct(1, "ac3", 2, "eng"),
            ct(2, "ac3", 2, "eng"),
        ];
        let service = [
            svc(0, "DTS", 8, "en"),
            svc(1, "AC3", 2, "en"),
            svc(2, "AC3", 2, "en"),
        ];
        assert_eq!(map_snapshot_tracks(&container, &service), Ok(vec![0, 1, 2]));
    }

    /// Duplicates with the service order permuted around them: occurrence pairing still
    /// resolves every row — container AC3 #0 takes the FIRST service AC3 (index 0), #1 the
    /// second (index 2).
    #[test]
    fn snapshot_duplicate_ac3_permuted_service_pairs_by_occurrence() {
        let container = [
            ct(0, "dts", 8, "eng"),
            ct(1, "ac3", 2, "eng"),
            ct(2, "ac3", 2, "eng"),
        ];
        let service = [
            svc(0, "AC3", 2, "en"),
            svc(1, "DTS", 8, "en"),
            svc(2, "AC3", 2, "en"),
        ];
        assert_eq!(map_snapshot_tracks(&container, &service), Ok(vec![1, 0, 2]));
    }

    /// A multiset mismatch declines: no stable pairing exists under inequality, and no
    /// compatibility assignment either (the container AC3 matches nothing the service holds).
    #[test]
    fn snapshot_multiset_mismatch_is_no_match() {
        let container = [ct(0, "dts", 6, "eng"), ct(1, "ac3", 6, "ita")];
        let service = [svc(0, "DTS", 6, "en"), svc(1, "AAC", 2, "en")];
        assert_eq!(
            map_snapshot_tracks(&container, &service),
            Err(TrackMapError::NoMatch)
        );
    }

    /// Multisets differ only by an unstated channel count, and the wildcard leaves TWO
    /// perfect assignments over the duplicated rows: declined `Ambiguous`, never guessed.
    #[test]
    fn snapshot_wildcard_multiset_mismatch_with_two_assignments_is_ambiguous() {
        let container = [ct(0, "aac", 2, "eng"), ct(1, "aac", 2, "eng")];
        let service = [svc(0, "AAC", 2, "en"), svc(1, "AAC", 0, "")];
        assert_eq!(
            map_snapshot_tracks(&container, &service),
            Err(TrackMapError::Ambiguous)
        );
    }

    /// Unknown channels/language on the service side stand in only when the assignment is
    /// unique (one track, nothing else claiming it).
    #[test]
    fn snapshot_unknown_channels_and_lang_wildcard_unique() {
        let container = [ct(0, "aac", 6, "eng")];
        let service = [svc(3, "AAC", 0, "")];
        assert_eq!(map_snapshot_tracks(&container, &service), Ok(vec![3]));
    }

    /// Two KNOWN canonical languages that differ are incompatible, even at equal codec and
    /// channels — the exact-canonical preference is a hard edge, not a tie-break.
    #[test]
    fn snapshot_known_lang_conflict_is_no_match() {
        let container = [ct(0, "aac", 2, "eng")];
        let service = [svc(0, "AAC", 2, "fra")];
        assert_eq!(
            map_snapshot_tracks(&container, &service),
            Err(TrackMapError::NoMatch)
        );
    }

    /// PIDs present on both sides with coinciding sets still pair by PID inside the snapshot
    /// map (identical descriptors, inverted service order).
    #[test]
    fn snapshot_pid_pairs_identical_descriptors() {
        let container = [
            ct_pid(0, "aac", 2, "", 256),
            ct_pid(1, "aac", 2, "", 257),
        ];
        let service = [
            svc_pid(7, "AAC", 2, "", 257),
            svc_pid(3, "AAC", 2, "", 256),
        ];
        assert_eq!(map_snapshot_tracks(&container, &service), Ok(vec![3, 7]));
    }

    /// Three distinct tracks fully reordered by the service, with 639-1/639-2 language
    /// spellings mixed across the sides: the forced map is `[1, 2, 0]`.
    #[test]
    fn snapshot_three_distinct_tracks_reordered() {
        let container = [
            ct(0, "dts", 6, "eng"),
            ct(1, "ac3", 6, "ita"),
            ct(2, "aac", 2, "fra"),
        ];
        let service = [
            svc(0, "AAC", 2, "fr"),
            svc(1, "DTS", 6, "en"),
            svc(2, "AC3", 6, "it"),
        ];
        assert_eq!(map_snapshot_tracks(&container, &service), Ok(vec![1, 2, 0]));
    }

    #[test]
    fn snapshot_count_mismatch_and_both_empty() {
        let container = [ct(0, "aac", 2, "eng"), ct(1, "aac", 2, "ita")];
        let service = [svc(0, "AAC", 2, "en")];
        assert_eq!(
            map_snapshot_tracks(&container, &service),
            Err(TrackMapError::CountMismatch)
        );
        let empty_c: [ContainerTrack; 0] = [];
        let empty_s: [FakeService; 0] = [];
        assert_eq!(map_snapshot_tracks(&empty_c, &empty_s), Ok(vec![]));
    }
}

#[cfg(test)]
mod oracle_tests {
    //! Exhaustive oracle for [`map_tracks`]: the implementation must agree with a
    //! brute-force enumeration of the contract, not merely with hand-picked cases.
    //!
    //! # Specification (independent of the implementation)
    //!
    //! Written from the module doc above (v2 strict duplicates, v3 PID as corrected
    //! in review) and `docs/uri-engine-plan.md` v2 point 3 / v3 point 1 -- the texts
    //! that supersede the v1 plan. The oracle never calls `codec_class`,
    //! `Descriptor::compatible`, or the Kuhn matcher: it enumerates every
    //! assignment by permutation and counts. `Spec` below is ground truth for the
    //! generated alphabet (field indices into the tables, not spellings), so the
    //! implementation's spelling folding for AAC/DTS/AC3 is itself under test.
    //!
    //! A descriptor is `(codec, channels, lang)`. Two descriptors are
    //! *compatible* when the codec agrees, channels agree or either side is `0`
    //! ("unknown"), and languages agree or either side is `""` ("not stated").
    //! The expected result is decided in this precedence order -- each step is a
    //! documented rule, and order matters where rules overlap:
    //!
    //! 1. **PID phase, only when the stated-PID multisets coincide exactly and are
    //!    non-empty.** A PID repeated on either side then cannot be paired
    //!    injectively -> `NoMatch`. Otherwise tracks pair by equal PID; an
    //!    accepted pair is still validated on codec class (must agree) and on
    //!    channels (must agree where both sides state them), but **not** on
    //!    language -- the v3-corrected rule above ("the PID is the identity;
    //!    `verify_choice` checks the descriptor exactly afterwards"). A
    //!    contradictory PID pair -> `NoMatch`, before anything else is considered.
    //!    The PID-less remainder on both sides then goes through rule 2.
    //! 2. **Descriptor phase** (the whole list whenever rule 1 does not fire):
    //!    a normalized descriptor repeated within either side -> `Ambiguous`,
    //!    always (v2: order is never evidence, even if no assignment exists --
    //!    the refusal kind follows this bullet's "always"). Otherwise enumerate
    //!    all bijections pairing compatible descriptors: none -> `NoMatch`, two
    //!    or more -> `Ambiguous`, exactly one -> `Ok` with that bijection.
    //!    Distinctness from the duplicate check is what makes two different
    //!    bijections genuinely different (no identical descriptors to swap).
    //!
    //! Unequal lengths (`CountMismatch`) are outside this oracle: generation
    //! always produces equal lengths, and the variant is pinned by the tests
    //! above.
    //!
    //! Scope note (revival of PR #8 onto `main` #40, which added
    //! `map_snapshot_tracks` in #39): this oracle pins [`map_tracks`] only,
    //! whose semantics the snapshot refactor left unchanged. The snapshot
    //! sibling canonicalizes language through `metadata::lang_key` and pairs
    //! duplicated descriptors by stable occurrence under exact-multiset
    //! equality, so its duplicate outcomes differ by design; it is pinned by
    //! the `snapshot_*` tests above and deliberately out of scope here.
    //!
    //! # Generation (deterministic; no `rand`, no hash maps)
    //!
    //! Full alphabet `A`: codec {AAC, DTS, AC3} x channels {0, 2, 6} x
    //! lang {"", ita, eng} x pid {None, Some(1), Some(2)} = 81 atoms. The full
    //! cross product `(81^n)^2` is infeasible under the <1 s budget already at
    //! n=2 (43M pairs), so the phases are:
    //!
    //! * n=1: **all** `81 x 81 = 6,561` container/service atom pairs.
    //! * n=2: all pairs over a 10-atom representative set (100 x 100 = 10,000).
    //!   The set still contains every field value, both wildcards, and both
    //!   PIDs, so every pairwise interaction (duplicate descriptors, PID-set
    //!   coincidence and its fallbacks, wildcard overlap, contradictions) occurs.
    //! * n=3: all 1,000 representative containers x all 6 service permutations
    //!   of the exact copy (6,000), plus all 6 permutations of a
    //!   single-field-mutated copy for every second container (3,000).
    //! * n=4: all 256 containers over a 4-atom set x all 24 service
    //!   permutations of the exact copy (6,144). The 4 atoms are pairwise
    //!   descriptor-incompatible, so `Ok` cases exist at n=4. The mutated
    //!   derivation is dropped at n=4 only: mutation coverage lives at n=2
    //!   (service atoms independent), n=3, and n=5, and n=4 permutations are
    //!   the expensive axis under the 1 s budget.
    //! * n=5: 1,024 seeded samples (fixed-seed LCG) over the full 81-atom
    //!   alphabet, service side a shuffled exact or mutated copy.
    //!
    //! Mutation cycles exactly one field of the service copy's first atom
    //! (codec, channels, language, or PID, rotating) before permuting, so the
    //! mutated atom visits every service position; this manufactures
    //! `NoMatch` and PID-contradiction cases the exact-copy phases cannot.
    //!
    //! Total: 32,729 cases, in five tests the harness runs in parallel.
    //!
    //! Excluded, deliberately: n=0 (pinned above); shuffled or duplicate
    //! ordinals (rows are generated in ordinal order -- the ordinal-order
    //! contract itself is pinned by `ordinal_order_governs_result_even_if_slice_shuffled`);
    //! duplicate or negative service indices (a service `index` is a position,
    //! hence injective; generation uses `7 + 10 * position`, never the position
    //! itself); codec spellings outside AAC/DTS/AC3 and their prefix folding
    //! (`codec_class_foldings` above); un-normalized languages (the alphabet is
    //! already trimmed/lowercase); channel/PID values outside the tables.
    //!
    //! # Properties checked on every case
    //!
    //! `map_tracks` agrees with the oracle; on `Ok`, the result is a
    //! permutation of the service indices with no duplicates and every
    //! `result[i]` is compatible with `container[i]` under the phase that
    //! produced it (descriptor compatibility, or the PID-pair rule of step 1
    //! above). Idempotence -- a second call returns the same result -- is
    //! checked on every n=1 case and on a deterministic stride thereafter
    //! (every 4th case at n=2, every 16th at n=3/n=4, every 8th at n=5):
    //! `map_tracks` is pure, and the dedicated repeat-call test above pins
    //! the property itself, so the oracle does not pay double on the large
    //! phases.
    use super::*;

    const CODEC_CONTAINER: [&str; 3] = ["aac", "dts", "ac3"];
    const CODEC_SERVICE: [&str; 3] = ["AAC", "DTS", "AC3"];
    const CHANNELS: [u32; 3] = [0, 2, 6];
    const LANGS: [&str; 3] = ["", "ita", "eng"];
    const PIDS: [Option<i64>; 3] = [None, Some(1), Some(2)];

    /// One generated track as ground-truth indices into the tables above:
    /// `codec`, `channels`, `lang`, `pid` are the codec class index, the
    /// channel-count index, the language index, and the PID index.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct Spec {
        codec: usize,
        channels: usize,
        lang: usize,
        pid: usize,
    }

    impl Spec {
        fn new(codec: usize, channels: usize, lang: usize, pid: usize) -> Self {
            Self {
                codec,
                channels,
                lang,
                pid,
            }
        }

        fn channels_value(self) -> u32 {
            CHANNELS[self.channels]
        }

        fn lang_str(self) -> &'static str {
            LANGS[self.lang]
        }

        fn pid_value(self) -> Option<i64> {
            PIDS[self.pid]
        }

        fn descriptor(self) -> (usize, u32, &'static str) {
            (self.codec, self.channels_value(), self.lang_str())
        }

        fn label(self) -> String {
            let lang = if self.lang_str().is_empty() {
                "(empty)"
            } else {
                self.lang_str()
            };
            format!(
                "{}:{}:{}:{:?}",
                CODEC_SERVICE[self.codec],
                self.channels_value(),
                lang,
                self.pid_value()
            )
        }
    }

    /// The full 81-atom alphabet, decoded most-significant-field first.
    fn atom(a: usize) -> Spec {
        assert!(a < 81, "atom index out of range: {a}");
        Spec::new(a / 27, (a / 9) % 3, (a / 3) % 3, a % 3)
    }

    /// Ten representative atoms: (AAC,2,eng,-), (AAC,2,eng,P1), (AAC,2,ita,-),
    /// (AAC,2,"",-), (AAC,6,eng,-), (AAC,0,eng,-), (AAC,0,"",-), (DTS,2,eng,-),
    /// (AC3,0,"",P2), (DTS,6,ita,P1). Every field value, both wildcards, and
    /// both PIDs appear; most atoms differ from the base in exactly one field.
    fn rep10() -> [Spec; 10] {
        [
            Spec::new(0, 1, 2, 0),
            Spec::new(0, 1, 2, 1),
            Spec::new(0, 1, 1, 0),
            Spec::new(0, 1, 0, 0),
            Spec::new(0, 2, 2, 0),
            Spec::new(0, 0, 2, 0),
            Spec::new(0, 0, 0, 0),
            Spec::new(1, 1, 2, 0),
            Spec::new(2, 0, 0, 2),
            Spec::new(1, 2, 1, 1),
        ]
    }

    /// Four atoms, pairwise descriptor-incompatible (no cross-compat at all):
    /// (AAC,2,eng,-), (DTS,2,ita,P1), (AC3,6,eng,-), (AAC,6,ita,P2).
    fn rep4() -> [Spec; 4] {
        [
            Spec::new(0, 1, 2, 0),
            Spec::new(1, 1, 1, 1),
            Spec::new(2, 2, 2, 0),
            Spec::new(0, 2, 1, 2),
        ]
    }

    struct OraSvc {
        index: i64,
        spec: Spec,
    }

    impl ServiceTrackView for OraSvc {
        fn index(&self) -> i64 {
            self.index
        }
        fn codec(&self) -> &str {
            CODEC_SERVICE[self.spec.codec]
        }
        fn channels(&self) -> u32 {
            CHANNELS[self.spec.channels]
        }
        fn lang(&self) -> &str {
            LANGS[self.spec.lang]
        }
        fn pid(&self) -> Option<i64> {
            self.spec.pid_value()
        }
    }

    fn oracle_compatible(c: Spec, s: Spec) -> bool {
        c.codec == s.codec
            && (c.channels_value() == 0
                || s.channels_value() == 0
                || c.channels_value() == s.channels_value())
            && (c.lang_str().is_empty()
                || s.lang_str().is_empty()
                || c.lang_str() == s.lang_str())
    }

    fn has_duplicate_descriptor_spec(specs: &[Spec]) -> bool {
        for i in 0..specs.len() {
            for j in (i + 1)..specs.len() {
                if specs[i].descriptor() == specs[j].descriptor() {
                    return true;
                }
            }
        }
        false
    }

    fn has_duplicate_pid_spec(specs: &[Spec]) -> bool {
        for i in 0..specs.len() {
            if let Some(pid) = specs[i].pid_value() {
                for j in (i + 1)..specs.len() {
                    if specs[j].pid_value() == Some(pid) {
                        return true;
                    }
                }
            }
        }
        false
    }

    /// Lexicographic next permutation; `false` when `v` was already descending.
    fn next_permutation(v: &mut [usize]) -> bool {
        if v.len() < 2 {
            return false;
        }
        let mut i = v.len() - 2;
        loop {
            if v[i] < v[i + 1] {
                break;
            }
            if i == 0 {
                return false;
            }
            i -= 1;
        }
        let mut j = v.len() - 1;
        while v[j] <= v[i] {
            j -= 1;
        }
        v.swap(i, j);
        v[i + 1..].reverse();
        true
    }

    /// Do the stated-PID multisets coincide exactly (and non-empty)? This is
    /// the gate for the PID phase; sorted vectors, never a hash map.
    fn pid_phase_coincides(c: &[Spec], s: &[Spec]) -> bool {
        let mut container_pids: Vec<i64> =
            c.iter().filter_map(|x| x.pid_value()).collect();
        let mut service_pids: Vec<i64> = s.iter().filter_map(|x| x.pid_value()).collect();
        container_pids.sort_unstable();
        service_pids.sort_unstable();
        !container_pids.is_empty() && container_pids == service_pids
    }

    /// Backtracking enumeration of compatible bijections, rows in order:
    /// records the first complete assignment and stops (returns `true`) as
    /// soon as a second one is found. Pruning by compatibility is the only
    /// shortcut taken -- every assignment the specification allows is
    /// visited, unlike the implementation's augmenting-path matcher.
    fn descriptor_search(
        c: &[Spec],
        s: &[Spec],
        row: usize,
        used: &mut [bool],
        current: &mut Vec<usize>,
        first: &mut Option<Vec<usize>>,
    ) -> bool {
        if row == c.len() {
            // Descriptors are all distinct here (duplicate check in the
            // caller), so a second assignment is genuinely inequivalent.
            if first.is_some() {
                return true;
            }
            *first = Some(current.clone());
            return false;
        }
        for col in 0..s.len() {
            if used[col] || !oracle_compatible(c[row], s[col]) {
                continue;
            }
            used[col] = true;
            current.push(col);
            let stop = descriptor_search(c, s, row + 1, used, current, first);
            current.pop();
            used[col] = false;
            if stop {
                return true;
            }
        }
        false
    }

    /// Rule 2 of the module doc: duplicate descriptors -> `Ambiguous` before
    /// matching; then brute-force every bijection over the compatibility
    /// graph. Returns service positions in row order.
    fn descriptor_oracle(c: &[Spec], s: &[Spec]) -> Result<Vec<usize>, TrackMapError> {
        if has_duplicate_descriptor_spec(c) || has_duplicate_descriptor_spec(s) {
            return Err(TrackMapError::Ambiguous);
        }
        let mut used = vec![false; s.len()];
        let mut current: Vec<usize> = Vec::with_capacity(c.len());
        let mut first: Option<Vec<usize>> = None;
        let found_second = descriptor_search(c, s, 0, &mut used, &mut current, &mut first);
        if found_second {
            return Err(TrackMapError::Ambiguous);
        }
        match first {
            Some(assignment) => Ok(assignment),
            None => Err(TrackMapError::NoMatch),
        }
    }

    /// The whole specification, as a positions permutation or a refusal.
    fn oracle_expected(c: &[Spec], s: &[Spec]) -> Result<Vec<usize>, TrackMapError> {
        assert_eq!(c.len(), s.len(), "oracle inputs are equal-length by generation");
        if !pid_phase_coincides(c, s) {
            return descriptor_oracle(c, s);
        }
        if has_duplicate_pid_spec(c) || has_duplicate_pid_spec(s) {
            return Err(TrackMapError::NoMatch);
        }
        let n = c.len();
        let mut assignment = vec![0usize; n];
        for i in 0..n {
            if let Some(pid) = c[i].pid_value() {
                let mut found: Option<usize> = None;
                for j in 0..n {
                    if s[j].pid_value() == Some(pid) {
                        found = Some(j);
                        break;
                    }
                }
                let j = match found {
                    Some(j) => j,
                    None => return Err(TrackMapError::NoMatch),
                };
                // PID pair validation (v3 corrected): codec must agree;
                // channels must agree where both sides state them; language
                // is deliberately not checked here.
                if c[i].codec != s[j].codec {
                    return Err(TrackMapError::NoMatch);
                }
                let want_ch = c[i].channels_value();
                let got_ch = s[j].channels_value();
                if want_ch != 0 && got_ch != 0 && want_ch != got_ch {
                    return Err(TrackMapError::NoMatch);
                }
                assignment[i] = j;
            }
        }
        let container_rest: Vec<Spec> = c
            .iter()
            .copied()
            .filter(|x| x.pid_value().is_none())
            .collect();
        let service_rest: Vec<Spec> = s
            .iter()
            .copied()
            .filter(|x| x.pid_value().is_none())
            .collect();
        let rest_rows: Vec<usize> = (0..n).filter(|&i| c[i].pid_value().is_none()).collect();
        let rest_cols: Vec<usize> = (0..n).filter(|&j| s[j].pid_value().is_none()).collect();
        let rest_assignment = descriptor_oracle(&container_rest, &service_rest)?;
        for (k, &row) in rest_rows.iter().enumerate() {
            assignment[row] = rest_cols[rest_assignment[k]];
        }
        Ok(assignment)
    }

    fn fmt_specs(specs: &[Spec]) -> String {
        let parts: Vec<String> = specs.iter().map(|x| x.label()).collect();
        format!("[{}]", parts.join(", "))
    }

    #[derive(Default)]
    struct Counts {
        total: usize,
        ok: usize,
        ambiguous: usize,
        no_match: usize,
    }

    impl Counts {
        fn record(&mut self, result: &Result<Vec<i64>, TrackMapError>) {
            self.total += 1;
            match result {
                Ok(_) => {
                    self.ok += 1;
                }
                Err(TrackMapError::Ambiguous) => {
                    self.ambiguous += 1;
                }
                Err(TrackMapError::NoMatch) => {
                    self.no_match += 1;
                }
                Err(TrackMapError::CountMismatch) => {
                    // Equal lengths by generation; the oracle never emits it.
                }
            }
        }
    }

    /// The per-`Ok` properties: result is a permutation of the service
    /// indices (hence duplicate-free) and each entry is compatible with its
    /// container row under the phase that produced the mapping.
    fn check_properties(c: &[Spec], s: &[Spec], service: &[OraSvc], result: &[i64]) {
        let mut sorted_result: Vec<i64> = result.to_vec();
        sorted_result.sort_unstable();
        let mut sorted_service: Vec<i64> = service.iter().map(|x| x.index).collect();
        sorted_service.sort_unstable();
        assert_eq!(
            sorted_result, sorted_service,
            "result is not a permutation of the service indices \
             container={} service={} result={:?}",
            fmt_specs(c),
            fmt_specs(s),
            result
        );
        let pid_phase = pid_phase_coincides(c, s);
        for (i, &idx) in result.iter().enumerate() {
            let j = service
                .iter()
                .position(|track| track.index == idx)
                .expect("result index must be listed by the service");
            let pair_ok = if pid_phase && c[i].pid_value().is_some() {
                // PID-paired row: same PID, codec agrees, channels agree
                // where both stated; language is not part of this phase.
                s[j].pid_value() == c[i].pid_value()
                    && c[i].codec == s[j].codec
                    && (c[i].channels_value() == 0
                        || s[j].channels_value() == 0
                        || c[i].channels_value() == s[j].channels_value())
            } else {
                oracle_compatible(c[i], s[j])
            };
            assert!(
                pair_ok,
                "result[{}]={} is not compatible with container row {} \
                 container={} service={} result={:?}",
                i,
                idx,
                i,
                fmt_specs(c),
                fmt_specs(s),
                result
            );
        }
    }

    fn check_case(c: &[Spec], s: &[Spec], counts: &mut Counts, repeat: bool) {
        let container: Vec<ContainerTrack> = c
            .iter()
            .enumerate()
            .map(|(i, x)| ContainerTrack {
                ordinal: i as i64,
                pid: x.pid_value(),
                codec: CODEC_CONTAINER[x.codec].to_string(),
                channels: x.channels_value(),
                lang: x.lang_str().to_string(),
            })
            .collect();
        let service: Vec<OraSvc> = s
            .iter()
            .enumerate()
            .map(|(j, x)| OraSvc {
                index: 7 + 10 * (j as i64),
                spec: *x,
            })
            .collect();
        let expected: Result<Vec<i64>, TrackMapError> = oracle_expected(c, s)
            .map(|perm| perm.iter().map(|&j| service[j].index).collect());
        let got = map_tracks(&container, &service);
        if repeat {
            let got_again = map_tracks(&container, &service);
            assert_eq!(
                got, got_again,
                "idempotence: repeated call differs \
                 container={} service={}",
                fmt_specs(c),
                fmt_specs(s)
            );
        }
        assert_eq!(
            got, expected,
            "oracle divergence: container={} service={} \
             (specs are codec:channels:lang:pid; service index = 7 + 10*position)",
            fmt_specs(c),
            fmt_specs(s)
        );
        counts.record(&got);
        if let Ok(result) = &got {
            check_properties(c, s, &service, result);
        }
    }

    /// The `counter`-th length-`n` sequence over `alphabet`, least
    /// significant digit first (position 0 varies fastest).
    fn sequence_from_counter(alphabet: &[Spec], counter: usize, n: usize) -> Vec<Spec> {
        let mut out = Vec::with_capacity(n);
        let mut x = counter;
        for _ in 0..n {
            out.push(alphabet[x % alphabet.len()]);
            x /= alphabet.len();
        }
        out
    }

    /// Every permutation of the service list, by position -- including
    /// duplicates when atoms repeat, which is what "all permutations" costs.
    fn permutations_of(specs: &[Spec]) -> Vec<Vec<Spec>> {
        let mut idx: Vec<usize> = (0..specs.len()).collect();
        let mut out: Vec<Vec<Spec>> = Vec::new();
        loop {
            out.push(idx.iter().map(|&j| specs[j]).collect());
            if !next_permutation(&mut idx) {
                break;
            }
        }
        out
    }

    /// Cycle one field (0 codec, 1 channels, 2 lang, 3 pid) to its next value.
    fn mutate(spec: Spec, field: usize) -> Spec {
        let mut mutated = spec;
        match field % 4 {
            0 => {
                mutated.codec = (mutated.codec + 1) % 3;
            }
            1 => {
                mutated.channels = (mutated.channels + 1) % 3;
            }
            2 => {
                mutated.lang = (mutated.lang + 1) % 3;
            }
            _ => {
                mutated.pid = (mutated.pid + 1) % 3;
            }
        }
        mutated
    }

    fn mutated_copy(specs: &[Spec], field: usize) -> Vec<Spec> {
        let mut copy = specs.to_vec();
        if let Some(first) = copy.first_mut() {
            *first = mutate(*first, field);
        }
        copy
    }

    /// Fixed-seed LCG (Knuth MMIX constants): the n=5 sample is reproducible
    /// bit-for-bit and needs no `rand` dependency.
    struct Lcg(u64);

    impl Lcg {
        fn next_below(&mut self, bound: usize) -> usize {
            assert!(bound > 0, "bound must be positive");
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((self.0 >> 33) % (bound as u64)) as usize
        }
    }

    #[test]
    fn oracle_n1_full_alphabet_cross_product() {
        let mut counts = Counts::default();
        for a in 0..81 {
            let container = [atom(a)];
            for b in 0..81 {
                let service = [atom(b)];
                check_case(&container, &service, &mut counts, true);
            }
        }
        assert_eq!(counts.total, 81 * 81);
        // One row: no duplicate descriptor and at most one assignment, so
        // `Ambiguous` is unreachable; both other outcomes occur.
        assert_eq!(counts.ambiguous, 0);
        assert!(counts.ok > 0, "n=1 must produce Ok cases");
        assert!(counts.no_match > 0, "n=1 must produce NoMatch cases");
    }

    #[test]
    fn oracle_n2_representative_cross_product() {
        let reps = rep10();
        let sequences = reps.len() * reps.len();
        let mut counts = Counts::default();
        let mut case_no = 0usize;
        for ci in 0..sequences {
            let container = sequence_from_counter(&reps, ci, 2);
            for si in 0..sequences {
                let service = sequence_from_counter(&reps, si, 2);
                check_case(&container, &service, &mut counts, case_no % 4 == 0);
                case_no += 1;
            }
        }
        assert_eq!(counts.total, 100 * 100);
        assert!(counts.ok > 0, "n=2 must produce Ok cases");
        assert!(counts.ambiguous > 0, "n=2 must produce Ambiguous cases");
        assert!(counts.no_match > 0, "n=2 must produce NoMatch cases");
    }

    #[test]
    fn oracle_n3_all_service_permutations_exact_and_mutated() {
        let reps = rep10();
        let mut counts = Counts::default();
        let mut case_no = 0usize;
        for ci in 0..1000usize {
            let container = sequence_from_counter(&reps, ci, 3);
            for service in permutations_of(&container) {
                check_case(&container, &service, &mut counts, case_no % 16 == 0);
                case_no += 1;
            }
            // Mutated derivation for every second container, field rotating
            // over all four fields: ci=240 (even) is the container
            // [AAC:2:eng:-, AAC:6:eng:-, AAC:2:ita:-] with field (240/2)%4=0,
            // a codec mutation whose first row matches no service track --
            // a NoMatch case that needs no duplicate descriptor to trigger.
            if ci % 2 == 0 {
                let derived = mutated_copy(&container, (ci / 2) % 4);
                for service in permutations_of(&derived) {
                    check_case(&container, &service, &mut counts, case_no % 16 == 0);
                    case_no += 1;
                }
            }
        }
        assert_eq!(counts.total, 1000 * 6 + 500 * 6);
        assert!(counts.ok > 0, "n=3 must produce Ok cases");
        assert!(counts.ambiguous > 0, "n=3 must produce Ambiguous cases");
        assert!(counts.no_match > 0, "n=3 must produce NoMatch cases");
    }

    #[test]
    fn oracle_n4_all_service_permutations_exact_copy() {
        let reps = rep4();
        let mut counts = Counts::default();
        let mut case_no = 0usize;
        for ci in 0..256usize {
            let container = sequence_from_counter(&reps, ci, 4);
            for service in permutations_of(&container) {
                check_case(&container, &service, &mut counts, case_no % 16 == 0);
                case_no += 1;
            }
        }
        assert_eq!(counts.total, 256 * 24);
        assert!(counts.ok > 0, "n=4 must produce Ok cases");
        assert!(counts.ambiguous > 0, "n=4 must produce Ambiguous cases");
        assert!(counts.no_match > 0, "n=4 must produce NoMatch cases");
    }

    #[test]
    fn oracle_n5_seeded_sample_full_alphabet() {
        let mut rng = Lcg(0x9E3779B97F4A7C15);
        let mut counts = Counts::default();
        for sample in 0..1024usize {
            let container: Vec<Spec> =
                (0..5).map(|_| atom(rng.next_below(81))).collect();
            let mut service = if sample % 2 == 0 {
                container.clone()
            } else {
                mutated_copy(&container, (sample / 2) % 4)
            };
            // Fisher-Yates with the same seeded stream: one shuffle per case.
            for i in (1..service.len()).rev() {
                let j = rng.next_below(i + 1);
                service.swap(i, j);
            }
            check_case(&container, &service, &mut counts, sample % 8 == 0);
        }
        assert_eq!(counts.total, 1024);
    }
}
