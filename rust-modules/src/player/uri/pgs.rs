//! PGS bitmap subtitles inside a URI (TV-player) play, drawn by the app's own
//! bitmap overlay instead of handing the play off to the feed.
//!
//! The TV service on this set carries no subtitle tracks at all for the file
//! that motivated this lane (`sourceInfo.programInfo[0].numSubtitleTracks: 0`),
//! so `selectTrack text` cannot draw its PGS tracks; the feed's demuxer can,
//! but only by giving up the TV pipeline (and with it DTS:X / Dolby Vision).
//! Jellyfin serves the extracted track raw (`Stream.pgs`, measured live:
//! 27,029,836 bytes, 2,718 display sets for one feature-film track), and this
//! module owns that stream for the one selected track:
//!
//! * [`parse_index`] is a pure parser for the `.sup` framing — segments of
//!   `PG` + PTS + DTS (90 kHz) + type + size + payload, grouped into display
//!   sets closed by an `END` (0x80) segment, each set required to open with a
//!   PCS segment — producing a `{pts_ns, offset, len, segment flags}` index
//!   over the raw bytes (no copy);
//! * [`PgsSource`] holds the raw bytes (bounded by the raw-fetch cap at
//!   install), the index and the decode cursor, and hands out due display
//!   sets in the packet form pgssubdec consumes (segments as
//!   `type+size+payload`, the `PG` headers stripped — the bytes a Matroska
//!   packet carries);
//! * [`advance`] is the per-frame pump entry: it decodes due display sets
//!   through `ff::decode_pgs_display_set` into the same bitmap store the feed
//!   demuxer feeds, tagged with the render ordinal
//!   (`player::desired_sub_idx`) — never the Jellyfin index. A reposition
//!   (first sighting/resume, a playhead jump, a URI seek landing) flushes the
//!   decoder, clears stale bitmaps and walks the cursor back to an
//!   epoch-start set (a complete PCS+WDS+PDS+ODS cue, or a CLEAR — the sets
//!   that reference no earlier palette/object state), so streams that reuse
//!   PDS/ODS across sets still decode correctly after a mid-film seek.
//!
//! Lifetime: ONE global source keyed by its full [`SourceIdentity`]
//! (server/item/source/stream/sid — a new item reusing a sid never inherits
//! the old track), installed by `uri_route::prepare_uri_subtitles` before
//! the session begins (the same shape as the sidecar install — at prepare
//! time no session exists to hold it) and replaced/freed on track switch,
//! Off, stop and teardown. Installation is gated on the PGS decoder actually
//! opening: no decoder, no install (the caller declines to the feed).
//! Only the selected track's file is ever held or decoded.

use std::sync::Mutex;

/// How far ahead of the playhead display sets are decoded: enough that a cue
/// is in the store before its instant (the pump runs per frame; the URI clock
/// re-anchors ~1 Hz), bounded so the retained window stays inside the
/// bitmap-store budget's ~74 s basis (62 s of history floor + this read-ahead)
/// and a seek cannot flood the store with sets nobody will see yet.
pub(crate) const AHEAD_NS: i64 = 12 * 1_000_000_000;
/// The most display sets one pump step hands to the decoder: a seek/resume
/// backlog drains over a few frames instead of hitch­ing the frame thread
/// decoding every due set at once (16 sets/frame at 60 fps still outruns any
/// real dialogue pace by orders of magnitude).
const MAX_DECODE_PER_ADVANCE: usize = 16;
/// A playhead move larger than this (either direction) is a seek, not clock
/// drift: the cursor repositions instead of decoding forward through the gap.
/// Normal playback advances the display clock smoothly and pause freezes it,
/// so 2 s of slack never fires spuriously.
const SEEK_TOLERANCE_NS: i64 = 2 * 1_000_000_000;
/// The raw-stream bound shared with the fetch layer: install refuses more.
const MAX_RAW_BYTES: usize = crate::catalog::SUBTITLE_STREAM_RAW_MAX_BYTES;
/// One `.sup` segment header: `PG` + PTS + DTS + type + u16 size.
const SEG_HEADER_LEN: usize = 13;
/// The per-segment prefix stripped for the decoder: `PG` + PTS + DTS.
const SEG_PREFIX_LEN: usize = 10;
/// Presentation Composition Segment — opens every display set.
const SEG_PCS: u8 = 0x16;
/// Window Definition Segment.
const SEG_WDS: u8 = 0x17;
/// Palette Definition Segment.
const SEG_PDS: u8 = 0x14;
/// Object Definition Segment.
const SEG_ODS: u8 = 0x15;
/// The segment type that closes a display set.
const SEG_END: u8 = 0x80;

/// Which track a source belongs to, in full: the serving server, the item and
/// media source the endpoint names, the Jellyfin stream index, and the
/// route's stream id. The installed-for guard compares all of it, so a new
/// item (or a different server) reusing a stream id can never be mistaken
/// for the installed track.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SourceIdentity {
    pub server: crate::catalog::ServerId,
    pub item: String,
    pub media_source: String,
    pub stream_index: i64,
    pub sid: i64,
}

/// Opens (or reopens) the PGS decoder for an installation and reports whether
/// one is actually open afterwards. Production opener: `ff::reset_pgs_decoder`;
/// tests inject `|| true` / `|| false` fakes.
pub(crate) type DecoderOpener = fn() -> bool;

/// One display set in the index: its presentation time, where its raw segments
/// (headers included) lie in the source bytes, and which segment kinds it
/// carried (the flags the epoch-start walk-back reads).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DisplaySet {
    pub pts_ns: i64,
    pub offset: usize,
    pub len: usize,
    pub has_pcs: bool,
    pub has_wds: bool,
    pub has_pds: bool,
    pub has_ods: bool,
    /// An empty composition (PCS with no ODS): decoding it closes the open cue
    /// and references no palette/object state.
    pub is_clear: bool,
}

impl DisplaySet {
    /// A set a freshly flushed decoder can start from without depending on
    /// palette/object state from earlier sets: a complete cue
    /// (PCS+WDS+PDS+ODS) or a CLEAR (PCS+WDS, nothing to reference).
    fn is_epoch_start(&self) -> bool {
        self.has_pcs && self.has_wds && ((self.has_pds && self.has_ods) || self.is_clear)
    }

    /// This set's segments in the form pgssubdec consumes — each segment as
    /// `type + size + payload`, the 10-byte `PG`+PTS+DTS prefix removed (the
    /// bytes a Matroska PGS packet carries; verified against the measured
    /// file: its first set strips to exactly the 2,859-byte packet ffmpeg's
    /// matroska muxer writes for it). Defensive re-walk: a bound the parser
    /// already proved is re-checked here rather than trusted.
    fn stripped_from(&self, raw: &[u8]) -> Vec<u8> {
        let end = self.offset.saturating_add(self.len).min(raw.len());
        let mut out = Vec::with_capacity(end.saturating_sub(self.offset));
        let mut pos = self.offset;
        while pos + SEG_HEADER_LEN <= end {
            let size = u16::from_be_bytes([raw[pos + 11], raw[pos + 12]]) as usize;
            let seg_end = pos + SEG_HEADER_LEN + size;
            if seg_end > end {
                break;
            }
            out.extend_from_slice(&raw[pos + SEG_PREFIX_LEN..seg_end]);
            pos = seg_end;
        }
        out
    }
}

/// Why a byte stream is not a PGS stream this lane can index, or cannot be
/// installed. Every variant is a refusal the caller maps to the existing
/// subtitle decline (the feed then draws the track) — a malformed file never
/// panics and never installs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParseError {
    /// No bytes at all.
    Empty,
    /// A segment not starting with the `PG` sync word (offset given).
    BadSync(usize),
    /// The stream ends inside a segment header or payload (offset given).
    Truncated(usize),
    /// The stream ends with a display set no `END` segment closed (its offset).
    Unterminated(usize),
    /// A display set whose first segment is not a PCS (offset given) — every
    /// real display set opens with one; a file of bare ENDs is malformed.
    MissingPcs(usize),
    /// A display set's presentation time precedes its predecessor's: the file
    /// order the decoder must see and the time order the index binary-searches
    /// disagree, so the stream is refused rather than reordered.
    OutOfOrder(usize),
    /// Larger than the raw-stream bound.
    Oversized,
    /// The packet timestamps are not consulted (the DTS field is ignored and a
    /// set's time is its first segment's PTS), but the install gate is real:
    /// the PGS decoder is unavailable, so installing would leave a silently
    /// empty overlay. The caller declines to the feed instead.
    DecoderUnavailable,
}

/// 90 kHz ticks to nanoseconds. `i128` keeps the product exact at any tick a
/// `u32` segment timestamp can carry (films run far below the wrap).
fn ticks_to_ns(ticks: i64) -> i64 {
    ((ticks as i128 * 1_000_000_000) / 90_000) as i64
}

/// Group a `.sup` stream's segments into display sets and index them.
/// A set's `pts_ns` is its FIRST segment's PTS (later segments repeating the
/// header with a different PTS/DTS do not move it — the DTS field is ignored
/// outright; on the measured file every segment of a set repeats the same
/// PTS). The first segment of every set must be a PCS. Sets must be in
/// non-decreasing time order (see [`ParseError::OutOfOrder`]). Pure: no I/O,
/// no allocation beyond the index.
pub(crate) fn parse_index(bytes: &[u8]) -> Result<Vec<DisplaySet>, ParseError> {
    if bytes.is_empty() {
        return Err(ParseError::Empty);
    }
    #[derive(Clone, Copy, Default)]
    struct Flags {
        pcs: bool,
        wds: bool,
        pds: bool,
        ods: bool,
    }
    let mut sets = Vec::new();
    let mut pos = 0usize;
    let mut open: Option<(usize, i64, Flags)> = None; // (offset, pts_ns, flags)
    let mut last_pts_ns: Option<i64> = None;
    while pos < bytes.len() {
        if bytes.len() - pos < SEG_HEADER_LEN {
            return Err(ParseError::Truncated(pos));
        }
        if bytes[pos] != b'P' || bytes[pos + 1] != b'G' {
            return Err(ParseError::BadSync(pos));
        }
        let pts_tick = i64::from(u32::from_be_bytes([
            bytes[pos + 2],
            bytes[pos + 3],
            bytes[pos + 4],
            bytes[pos + 5],
        ]));
        let typ = bytes[pos + 10];
        let size = u16::from_be_bytes([bytes[pos + 11], bytes[pos + 12]]) as usize;
        let seg_end = pos + SEG_HEADER_LEN + size;
        if seg_end > bytes.len() {
            return Err(ParseError::Truncated(pos));
        }
        if open.is_none() {
            if typ != SEG_PCS {
                return Err(ParseError::MissingPcs(pos));
            }
            let pts_ns = ticks_to_ns(pts_tick);
            if let Some(prev) = last_pts_ns {
                if pts_ns < prev {
                    return Err(ParseError::OutOfOrder(pos));
                }
            }
            last_pts_ns = Some(pts_ns);
            open = Some((pos, pts_ns, Flags::default()));
        }
        if let Some((_, _, flags)) = open.as_mut() {
            match typ {
                SEG_PCS => flags.pcs = true,
                SEG_WDS => flags.wds = true,
                SEG_PDS => flags.pds = true,
                SEG_ODS => flags.ods = true,
                _ => {}
            }
        }
        pos = seg_end;
        if typ == SEG_END {
            if let Some((offset, pts_ns, flags)) = open.take() {
                sets.push(DisplaySet {
                    pts_ns,
                    offset,
                    len: pos - offset,
                    has_pcs: flags.pcs,
                    has_wds: flags.wds,
                    has_pds: flags.pds,
                    has_ods: flags.ods,
                    is_clear: flags.pcs && !flags.ods,
                });
            }
        }
    }
    if let Some((offset, _, _)) = open {
        return Err(ParseError::Unterminated(offset));
    }
    if sets.is_empty() {
        return Err(ParseError::Empty);
    }
    Ok(sets)
}

/// The first display set at or after `pts_ns` (binary search over the index's
/// time order) — where a seek to `pts_ns` resumes decoding, modulo the
/// epoch-start walk-back [`PgsSource::seek_to`] applies.
pub(crate) fn first_at_or_after(index: &[DisplaySet], pts_ns: i64) -> usize {
    index.partition_point(|ds| ds.pts_ns < pts_ns)
}

/// The one selected track's PGS file and decode cursor. Decoding itself is
/// injected ([`PgsSource::advance_with`]) so everything here is testable
/// without the C decoder; the production closure is `ff::decode_pgs_display_set`.
pub(crate) struct PgsSource {
    raw: Vec<u8>,
    index: Vec<DisplaySet>,
    identity: SourceIdentity,
    next: usize,
    last_playhead_ns: Option<i64>,
    pending_seek_ns: Option<i64>,
    pending_from_ns: Option<i64>,
    seek_landed: bool,
}

impl PgsSource {
    /// Parse and index `raw` for `identity`.
    pub(crate) fn new(raw: Vec<u8>, identity: SourceIdentity) -> Result<Self, ParseError> {
        if raw.len() > MAX_RAW_BYTES {
            return Err(ParseError::Oversized);
        }
        let index = parse_index(&raw)?;
        Ok(Self::from_indexed(raw, index, identity))
    }

    /// A source over an index a worker already built (the hot-switch fetch
    /// parses off the pump thread; installation must not re-parse on it).
    pub(crate) fn from_indexed(
        raw: Vec<u8>,
        index: Vec<DisplaySet>,
        identity: SourceIdentity,
    ) -> Self {
        Self {
            raw,
            index,
            identity,
            next: 0,
            last_playhead_ns: None,
            pending_seek_ns: None,
            pending_from_ns: None,
            seek_landed: false,
        }
    }

    /// Record a URI seek to `target_ns` being SENT. Nothing repositions or
    /// clears yet: the clock is frozen at the old position while the seek is
    /// in flight, and that frozen frame should keep showing its cue. The
    /// reposition happens at the landing ([`PgsSource::note_seek_landed`], or
    /// the playhead itself arriving at the target — see
    /// [`PgsSource::seek_if_needed`]).
    pub(crate) fn note_seek(&mut self, target_ns: i64) {
        self.pending_seek_ns = Some(target_ns);
        self.pending_from_ns = self.last_playhead_ns;
        self.seek_landed = false;
    }

    /// The session's seek landed (`seekDone` + first sample): the next
    /// [`advance_with`](PgsSource::advance_with) repositions at whatever
    /// playhead it is handed, even for a sub-tolerance seek.
    pub(crate) fn note_seek_landed(&mut self) {
        if self.pending_seek_ns.is_some() {
            self.seek_landed = true;
        }
    }

    /// Reposition the cursor for a playhead at `playhead_ns`: start at the
    /// set in progress there (the last set at or before it), walked back to
    /// the nearest epoch-start set (see [`DisplaySet::is_epoch_start`]) so a
    /// flushed decoder sees complete palette/object state before any partial
    /// set that references it. Past the final content set there is nothing to
    /// publish: the cursor parks at the end instead of re-decoding (and
    /// re-showing) an open-ended last cue forever.
    fn seek_to(&mut self, playhead_ns: i64) {
        let len = self.index.len();
        if len == 0 {
            self.next = 0;
            self.last_playhead_ns = Some(playhead_ns);
            return;
        }
        let last = self.index[len - 1];
        if playhead_ns > last.pts_ns && !last.is_clear {
            self.next = len;
            self.last_playhead_ns = Some(playhead_ns);
            return;
        }
        let mut cursor = self
            .index
            .partition_point(|ds| ds.pts_ns <= playhead_ns)
            .saturating_sub(1);
        while cursor > 0 && !self.index[cursor].is_epoch_start() {
            cursor -= 1;
        }
        self.next = cursor;
        self.last_playhead_ns = Some(playhead_ns);
    }

    /// Whether this playhead shows a pending seek landed by motion alone:
    /// it moved from the send-time position toward the target and is now at
    /// (within tolerance) or past it. The frozen pre-landing playhead is by
    /// construction NOT landed — this is what keeps a ≤2 s backward seek
    /// from being consumed (and its cue window skipped) on the send frame.
    fn pending_landed_by_motion(&self, playhead_ns: i64) -> bool {
        let (Some(target), Some(from)) = (self.pending_seek_ns, self.pending_from_ns) else {
            return false;
        };
        if target == from {
            return playhead_ns == target;
        }
        let moved_toward = if target > from {
            playhead_ns > from
        } else {
            playhead_ns < from
        };
        if !moved_toward {
            return false;
        }
        let near = (playhead_ns - target).abs() <= SEEK_TOLERANCE_NS;
        let passed = if target > from {
            playhead_ns >= target
        } else {
            playhead_ns <= target
        };
        near || passed
    }

    /// Whether the cursor must reposition for this playhead (and do so):
    /// a pending URI seek at its landing, the first sighting of a playhead
    /// (install/resume mid-film), or a jump beyond [`SEEK_TOLERANCE_NS`]
    /// either way. A pending seek the clock has not reached yet leaves the
    /// cursor decoding at the old position (the frozen frame keeps its cue);
    /// a playhead that jumps AWAY from a pending target drops the stale
    /// pending seek and falls through to jump detection.
    fn seek_if_needed(&mut self, playhead_ns: i64) -> bool {
        if self.pending_seek_ns.is_some() {
            if self.pending_from_ns.is_none() {
                // Seek sent before the first advance: the frozen position is
                // this playhead; motion is measured from here.
                self.pending_from_ns = Some(playhead_ns);
            }
            if self.seek_landed || self.pending_landed_by_motion(playhead_ns) {
                self.pending_seek_ns = None;
                self.pending_from_ns = None;
                self.seek_landed = false;
                self.seek_to(playhead_ns);
                return true;
            }
            let target = self.pending_seek_ns.unwrap();
            let from = self.pending_from_ns.unwrap();
            let moved_away = (target > from && playhead_ns < from - SEEK_TOLERANCE_NS)
                || (target < from && playhead_ns > from + SEEK_TOLERANCE_NS);
            if !moved_away {
                return false;
            }
            self.pending_seek_ns = None;
            self.pending_from_ns = None;
            self.seek_landed = false;
        }
        match self.last_playhead_ns {
            None => {
                self.seek_to(playhead_ns);
                true
            }
            Some(last) => {
                if playhead_ns < last - SEEK_TOLERANCE_NS
                    || playhead_ns > last + SEEK_TOLERANCE_NS
                {
                    self.seek_to(playhead_ns);
                    true
                } else {
                    false
                }
            }
        }
    }

    /// The display sets due at `playhead_ns` (pts within [`AHEAD_NS`] ahead,
    /// at most [`MAX_DECODE_PER_ADVANCE`] of them), in file order and in
    /// decoder packet form, advancing the cursor past them. Assumes the
    /// cursor is positioned (see [`PgsSource::advance_with`]).
    pub(crate) fn take_due(&mut self, playhead_ns: i64) -> Vec<(i64, Vec<u8>)> {
        let horizon = playhead_ns.saturating_add(AHEAD_NS);
        let mut due = Vec::new();
        while self.next < self.index.len() && due.len() < MAX_DECODE_PER_ADVANCE {
            let ds = self.index[self.next];
            if ds.pts_ns > horizon {
                break;
            }
            due.push((ds.pts_ns, ds.stripped_from(&self.raw)));
            self.next += 1;
        }
        self.last_playhead_ns = Some(playhead_ns);
        due
    }

    /// One pump step: reposition if the playhead says so (invoking `on_seek`
    /// so the caller drops stale bitmaps and flushes the decoder), then hand
    /// every due set to `decode(data, pts_ns, track)` in order. Returns how
    /// many sets were handed over. `track` is the render ordinal the bitmap
    /// store keys on.
    pub(crate) fn advance_with<F: FnMut(&[u8], i64, i32), G: FnMut()>(
        &mut self,
        playhead_ns: i64,
        track: i32,
        mut decode: F,
        mut on_seek: G,
    ) -> usize {
        if self.seek_if_needed(playhead_ns) {
            on_seek();
        }
        let due = self.take_due(playhead_ns);
        let n = due.len();
        for (pts_ns, bytes) in &due {
            decode(bytes, *pts_ns, track);
        }
        n
    }
}

static ACTIVE: Mutex<Option<PgsSource>> = Mutex::new(None);

fn lock_active() -> std::sync::MutexGuard<'static, Option<PgsSource>> {
    ACTIVE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Install `bytes` as THE active PGS source for `identity`, replacing any
/// previous one — gated on `opener` actually opening the decoder (a source
/// that can never decode declines instead of installing an empty overlay;
/// on refusal the previous source is left in place for the caller's decline
/// path to stop). Returns the display-set count (for the one installation
/// log line in the caller).
pub(crate) fn install_with(
    raw: Vec<u8>,
    identity: SourceIdentity,
    opener: DecoderOpener,
) -> Result<usize, ParseError> {
    if raw.len() > MAX_RAW_BYTES {
        return Err(ParseError::Oversized);
    }
    let index = parse_index(&raw)?;
    install_indexed_with(raw, index, identity, opener)
}

/// [`install_with`] over an index a fetch worker already built.
pub(crate) fn install_indexed_with(
    raw: Vec<u8>,
    index: Vec<DisplaySet>,
    identity: SourceIdentity,
    opener: DecoderOpener,
) -> Result<usize, ParseError> {
    if raw.len() > MAX_RAW_BYTES {
        return Err(ParseError::Oversized);
    }
    if !opener() {
        return Err(ParseError::DecoderUnavailable);
    }
    let count = index.len();
    let source = PgsSource::from_indexed(raw, index, identity);
    *lock_active() = Some(source);
    crate::player::clear_subtitle_bitmaps();
    Ok(count)
}

/// [`install_with`] with the production decoder opener.
pub(crate) fn install(raw: Vec<u8>, identity: SourceIdentity) -> Result<usize, ParseError> {
    install_with(raw, identity, crate::ff::reset_pgs_decoder)
}

/// Free the active source (raw bytes, decoder context, bitmaps). `true` when
/// one was installed. Idempotent — the pump and teardown paths call it on
/// every frame/teardown and only the first finds anything to free.
pub(crate) fn stop() -> bool {
    let was = lock_active().take().is_some();
    if was {
        crate::player::clear_subtitle_bitmaps();
        crate::ff::close_pgs_decoder();
        crate::player::log("player: TV-player PGS subtitle source stopped");
    }
    was
}

/// Whether the active source is exactly `identity` — the hot-switch guard
/// that keeps the pump from re-fetching a whole `.pgs` stream every frame,
/// keyed on the full identity so a new item/server never inherits it.
pub(crate) fn is_installed_for(identity: &SourceIdentity) -> bool {
    lock_active().as_ref().is_some_and(|s| &s.identity == identity)
}

/// A URI seek to `new_position_ms` was SENT: record the target only. Nothing
/// repositions or clears here — the frozen pre-landing frame keeps its cue;
/// the reposition (with bitmap clear + decoder flush) happens at the landing
/// ([`on_seek_landed`], or the playhead arriving at the target). No source,
/// no-op.
pub(crate) fn on_seek(new_position_ms: u64) {
    let target_ns = (new_position_ms.min(i64::MAX as u64 / 1_000_000) * 1_000_000) as i64;
    if let Some(source) = lock_active().as_mut() {
        source.note_seek(target_ns);
    }
}

/// The session reports a seek landed: the next [`advance`] repositions at
/// its playhead even for a sub-tolerance seek.
pub(crate) fn on_seek_landed() {
    if let Some(source) = lock_active().as_mut() {
        source.note_seek_landed();
    }
}

/// One pump frame's PGS step: decode every display set due at `playhead_ns`
/// for the currently selected render ordinal. Subtitles Off
/// (`desired_sub_idx() < 0`) or no source installed decodes nothing. A
/// reposition clears stale bitmaps and flushes the decoder before the new
/// position's sets decode.
pub(crate) fn advance(playhead_ns: i64) -> usize {
    let track = crate::player::desired_sub_idx();
    if track < 0 {
        return 0;
    }
    let mut guard = lock_active();
    let Some(source) = guard.as_mut() else {
        return 0;
    };
    source.advance_with(
        playhead_ns,
        track,
        |data, pts_ns, track| crate::ff::decode_pgs_display_set(data, pts_ns, track),
        || {
            crate::player::clear_subtitle_bitmaps();
            crate::ff::flush_pgs_decoder();
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEC_TICKS: u32 = 90_000;
    const SEC_NS: i64 = 1_000_000_000;

    fn test_identity(sid: i64) -> SourceIdentity {
        SourceIdentity {
            server: crate::catalog::ServerId::UNSET,
            item: "item".into(),
            media_source: "source".into(),
            stream_index: sid,
            sid,
        }
    }

    fn seg(out: &mut Vec<u8>, pts_tick: u32, typ: u8, payload: &[u8]) {
        out.extend_from_slice(b"PG");
        out.extend_from_slice(&pts_tick.to_be_bytes());
        out.extend_from_slice(&pts_tick.to_be_bytes()); // DTS = PTS in these fixtures
        out.push(typ);
        out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        out.extend_from_slice(payload);
    }

    /// A complete cue display set at `pts_tick`, the measured file's shape:
    /// PCS (19 B) + WDS (10 B) + PDS + ODS + END.
    fn cue_set(out: &mut Vec<u8>, pts_tick: u32) {
        seg(out, pts_tick, SEG_PCS, &[0u8; 19]);
        seg(out, pts_tick, SEG_WDS, &[0u8; 10]);
        seg(out, pts_tick, SEG_PDS, &[0xAA; 8]);
        seg(out, pts_tick, SEG_ODS, &[0xBB; 8]);
        seg(out, pts_tick, SEG_END, &[]);
    }

    /// A CLEAR display set: PCS (11 B) + WDS (10 B) + END, no objects.
    fn clear_set(out: &mut Vec<u8>, pts_tick: u32) {
        seg(out, pts_tick, SEG_PCS, &[0u8; 11]);
        seg(out, pts_tick, SEG_WDS, &[0u8; 10]);
        seg(out, pts_tick, SEG_END, &[]);
    }

    /// A partial set referencing earlier palette state: PCS + WDS + ODS, no
    /// PDS of its own — not an epoch start, not a CLEAR.
    fn partial_set(out: &mut Vec<u8>, pts_tick: u32) {
        seg(out, pts_tick, SEG_PCS, &[0u8; 19]);
        seg(out, pts_tick, SEG_WDS, &[0u8; 10]);
        seg(out, pts_tick, SEG_ODS, &[0xBB; 8]);
        seg(out, pts_tick, SEG_END, &[]);
    }

    fn stream_at(seconds: &[u32]) -> Vec<u8> {
        let mut out = Vec::new();
        for &s in seconds {
            cue_set(&mut out, s * SEC_TICKS);
        }
        out
    }

    fn recorded(source: &mut PgsSource, playhead_ns: i64) -> (Vec<i64>, usize, usize) {
        let mut seen: Vec<i64> = Vec::new();
        let mut repositions = 0usize;
        let n = source.advance_with(
            playhead_ns,
            3,
            |_data, pts_ns, track| {
                assert_eq!(track, 3, "the render ordinal is what the store keys on");
                seen.push(pts_ns);
            },
            || repositions += 1,
        );
        (seen, repositions, n)
    }

    #[test]
    fn ticks_convert_at_90khz() {
        assert_eq!(ticks_to_ns(90_000), 1_000_000_000);
        assert_eq!(ticks_to_ns(45_000), 500_000_000);
        // The measured file's first display set: 17770230 ticks = 197.447 s.
        assert_eq!(ticks_to_ns(17_770_230), 197_447_000_000);
    }

    #[test]
    fn parses_display_sets_and_strips_segment_prefixes() {
        let mut raw = Vec::new();
        seg(&mut raw, 17_770_230, SEG_PCS, &[1, 2, 3]);
        seg(&mut raw, 17_770_230, SEG_WDS, &[9]);
        seg(&mut raw, 17_770_230, SEG_END, &[]);
        cue_set(&mut raw, 18_000_000);

        let index = parse_index(&raw).expect("the fixture is a valid .sup stream");
        assert_eq!(index.len(), 2);
        assert_eq!(index[0].pts_ns, 197_447_000_000);
        assert_eq!(index[0].offset, 0);
        assert_eq!(index[0].len + index[1].len, raw.len(), "sets tile the stream");
        assert_eq!(index[1].offset, index[0].len);
        // The first set is a CLEAR (PCS+WDS, no ODS): epoch-safe, closes a cue.
        assert!(index[0].has_pcs && index[0].has_wds && !index[0].has_pds && !index[0].has_ods);
        assert!(index[0].is_clear && index[0].is_epoch_start());
        // The second is a complete cue.
        assert!(index[1].has_pds && index[1].has_ods && !index[1].is_clear && index[1].is_epoch_start());
        // Packet form: type+size+payload per segment, PG headers gone. This is
        // byte-for-byte what a Matroska PGS packet carries.
        assert_eq!(
            index[0].stripped_from(&raw),
            vec![SEG_PCS, 0, 3, 1, 2, 3, SEG_WDS, 0, 1, 9, SEG_END, 0, 0]
        );
        assert_eq!(first_at_or_after(&index, 0), 0);
        assert_eq!(first_at_or_after(&index, index[0].pts_ns), 0);
        assert_eq!(first_at_or_after(&index, index[0].pts_ns + 1), 1);
        assert_eq!(first_at_or_after(&index, i64::MAX), 2);
    }

    #[test]
    fn set_time_is_its_first_segments_pts() {
        // Later segments repeating the header with other timestamps (and any
        // DTS) do not move the set's time — it is the PCS's PTS.
        let mut raw = Vec::new();
        seg(&mut raw, 1 * SEC_TICKS, SEG_PCS, &[0u8; 19]);
        seg(&mut raw, 9 * SEC_TICKS, SEG_WDS, &[0u8; 10]);
        seg(&mut raw, 9 * SEC_TICKS, SEG_END, &[]);
        let index = parse_index(&raw).unwrap();
        assert_eq!(index[0].pts_ns, SEC_NS);
    }

    #[test]
    fn malformed_streams_are_refused_without_panicking() {
        assert_eq!(parse_index(&[]), Err(ParseError::Empty));

        let mut bad_sync = stream_at(&[1]);
        bad_sync[0] = b'X';
        assert_eq!(parse_index(&bad_sync), Err(ParseError::BadSync(0)));

        // A file of bare ENDs is malformed: every set must open with a PCS.
        let mut ends_only = Vec::new();
        seg(&mut ends_only, SEC_TICKS, SEG_END, &[]);
        assert_eq!(parse_index(&ends_only), Err(ParseError::MissingPcs(0)));

        // A set opening with a WDS instead of a PCS is refused the same way.
        let mut wds_first = Vec::new();
        seg(&mut wds_first, SEC_TICKS, SEG_WDS, &[0u8; 10]);
        seg(&mut wds_first, SEC_TICKS, SEG_END, &[]);
        assert_eq!(parse_index(&wds_first), Err(ParseError::MissingPcs(0)));

        // Cut inside the END segment header.
        let mut truncated = stream_at(&[1]);
        truncated.truncate(truncated.len() - 5);
        assert!(matches!(parse_index(&truncated), Err(ParseError::Truncated(_))));

        // A segment whose declared size runs past the buffer.
        let mut overrun = Vec::new();
        seg(&mut overrun, SEC_TICKS, SEG_PCS, &[1, 2]);
        overrun[11] = 0xFF; // size high byte: claims 65k payload bytes
        assert!(matches!(parse_index(&overrun), Err(ParseError::Truncated(0))));

        // A display set no END ever closes.
        let mut unterminated = Vec::new();
        seg(&mut unterminated, SEC_TICKS, SEG_PCS, &[0u8; 19]);
        assert!(matches!(
            parse_index(&unterminated),
            Err(ParseError::Unterminated(0))
        ));

        // Time going backwards between sets.
        let out_of_order = stream_at(&[2, 1]);
        assert!(matches!(
            parse_index(&out_of_order),
            Err(ParseError::OutOfOrder(_))
        ));
    }

    #[test]
    fn advance_decodes_due_sets_only_once_in_order() {
        let mut source = PgsSource::new(stream_at(&[1, 2, 3, 100]), test_identity(7)).unwrap();
        // First sighting positions the cursor; everything within AHEAD is due.
        let (seen, repositions, n) = recorded(&mut source, 0);
        assert_eq!(seen, vec![SEC_NS, 2 * SEC_NS, 3 * SEC_NS]);
        assert_eq!((repositions, n), (1, 3));
        // Next frame: nothing new is due, nothing re-seeks.
        let (seen, repositions, n) = recorded(&mut source, SEC_NS);
        assert!(seen.is_empty() && n == 0 && repositions == 0);
        // A forward jump repositions at the set in progress there (the 100 s
        // set itself) — earlier sets are NOT replayed.
        let (seen, repositions, n) = recorded(&mut source, 100 * SEC_NS);
        assert_eq!(seen, vec![100 * SEC_NS]);
        assert_eq!((repositions, n), (1, 1));
    }

    #[test]
    fn seek_back_repositions_to_the_cue_in_progress() {
        let mut source = PgsSource::new(stream_at(&[1, 2, 3, 100]), test_identity(7)).unwrap();
        let (seen, _, _) = recorded(&mut source, 10 * SEC_NS);
        assert_eq!(seen, vec![3 * SEC_NS], "mid-gap: the 3 s cue is in progress");
        let (seen, repositions, _) = recorded(&mut source, 0);
        assert_eq!(seen, vec![SEC_NS, 2 * SEC_NS, 3 * SEC_NS]);
        assert_eq!(repositions, 1);
    }

    #[test]
    fn seek_past_the_last_content_set_publishes_nothing() {
        // Last set is a cue with no following CLEAR: a playhead beyond it must
        // not re-decode (and re-show) it forever.
        let mut source = PgsSource::new(stream_at(&[1, 2]), test_identity(7)).unwrap();
        let (seen, _, _) = recorded(&mut source, 100 * SEC_NS);
        assert!(seen.is_empty(), "past the end: nothing is republished");
        // But exactly at the last set's PTS it is that cue.
        let mut source = PgsSource::new(stream_at(&[1, 2]), test_identity(7)).unwrap();
        let (seen, _, _) = recorded(&mut source, 2 * SEC_NS);
        assert_eq!(seen, vec![2 * SEC_NS]);
    }

    fn epoch_stream() -> Vec<u8> {
        let mut raw = Vec::new();
        cue_set(&mut raw, 1 * SEC_TICKS); // epoch start (complete)
        partial_set(&mut raw, 2 * SEC_TICKS); // references the 1 s palette
        partial_set(&mut raw, 3 * SEC_TICKS); // references it too
        cue_set(&mut raw, 4 * SEC_TICKS); // epoch start (complete)
        raw
    }

    #[test]
    fn seek_walks_back_to_an_epoch_start_set() {
        let mut source = PgsSource::new(epoch_stream(), test_identity(7)).unwrap();
        // Seeking into the 3 s partial set starts decoding at the 1 s epoch
        // start, so palette state is re-established in order.
        let (seen, _, _) = recorded(&mut source, 3 * SEC_NS + SEC_NS / 2);
        assert_eq!(seen[0], SEC_NS, "decode resumes at the epoch start, not mid-epoch");
        // Seeking exactly onto the 4 s complete set starts there (its own
        // epoch) — a playhead past it would park at the end instead (the
        // last-set rule in `seek_to`).
        let mut source = PgsSource::new(epoch_stream(), test_identity(7)).unwrap();
        let (seen, repositions, _) = recorded(&mut source, 4 * SEC_NS);
        assert_eq!(seen, vec![4 * SEC_NS]);
        assert_eq!(repositions, 1);
    }

    #[test]
    fn small_backward_seek_repositions_at_the_landing_not_the_send() {
        let mut source = PgsSource::new(stream_at(&[1, 2, 3, 100]), test_identity(7)).unwrap();
        let _ = recorded(&mut source, 3 * SEC_NS);
        // A 1 s backward seek is SENT while the clock is frozen at 3 s: the
        // pending target (2 s) is within tolerance of the frozen playhead, but
        // nothing may reposition on this frame — the cue window between the
        // target and the margin set must not be skipped.
        source.note_seek(2 * SEC_NS);
        let (seen, repositions, n) = recorded(&mut source, 3 * SEC_NS);
        assert!(seen.is_empty() && n == 0 && repositions == 0, "the send frame changes nothing");
        // The landing: the session confirms the seek; the next step
        // repositions at the landed playhead and republishes from there.
        source.note_seek_landed();
        let (seen, repositions, _) = recorded(&mut source, 2 * SEC_NS + SEC_NS / 2);
        assert_eq!(repositions, 1);
        assert_eq!(seen, vec![2 * SEC_NS, 3 * SEC_NS]);
        assert_eq!(source.pending_seek_ns, None);
    }

    #[test]
    fn pending_seek_also_lands_by_playhead_motion() {
        let mut source = PgsSource::new(stream_at(&[1, 2, 3, 100]), test_identity(7)).unwrap();
        let _ = recorded(&mut source, 3 * SEC_NS);
        source.note_seek(2 * SEC_NS);
        // No landed flag: the clock itself arriving at the target is the land.
        let (seen, repositions, _) = recorded(&mut source, 2 * SEC_NS);
        assert_eq!(repositions, 1);
        assert_eq!(seen, vec![2 * SEC_NS, 3 * SEC_NS]);
        assert_eq!(source.pending_seek_ns, None);
    }

    #[test]
    fn take_due_strips_headers_caps_per_step_and_advances() {
        let seconds: Vec<u32> = (1..=20).collect();
        let mut source = PgsSource::new(stream_at(&seconds), test_identity(7)).unwrap();
        let due = source.take_due(10 * SEC_NS);
        assert_eq!(due.len(), MAX_DECODE_PER_ADVANCE, "one step is paced");
        assert!(!due[0].1.starts_with(b"PG"), "packet form, no .sup framing");
        let rest = source.take_due(10 * SEC_NS);
        assert_eq!(rest.len(), 20 - MAX_DECODE_PER_ADVANCE, "the backlog drains next step");
        assert!(source.take_due(10 * SEC_NS).is_empty(), "due sets are handed over once");
    }

    #[test]
    fn install_is_gated_on_the_decoder_opening() {
        let _serial = nj_base::testlock::serial();
        let identity = test_identity(9);
        let refused = install_with(synthetic_valid(), identity.clone(), || false);
        assert_eq!(refused, Err(ParseError::DecoderUnavailable));
        assert!(!is_installed_for(&identity), "no decoder, no install (the caller declines)");

        let count = install_with(synthetic_valid(), identity.clone(), || true).unwrap();
        assert_eq!(count, 1);
        assert!(is_installed_for(&identity));
        // A later refusal does not clobber the live source.
        assert_eq!(
            install_with(synthetic_valid(), identity.clone(), || false),
            Err(ParseError::DecoderUnavailable)
        );
        assert!(is_installed_for(&identity), "the previous source survives a refused reinstall");
        assert!(stop());
        assert!(!is_installed_for(&identity));
        // Identity is the whole tuple: another item reusing the sid is not it.
        let other = SourceIdentity { item: "other-item".into(), ..identity.clone() };
        assert!(!is_installed_for(&other));
    }

    fn synthetic_valid() -> Vec<u8> {
        let mut out = Vec::new();
        cue_set(&mut out, SEC_TICKS);
        out
    }
}
