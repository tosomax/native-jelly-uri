//! PGS bitmap subtitles inside a URI (TV-player) play, drawn by the app's own
//! bitmap overlay instead of handing the play off to the feed.
//!
//! The TV service on this set carries no subtitle tracks at all for the file
//! that motivated this lane (`sourceInfo.programInfo[0].numSubtitleTracks: 0`),
//! so `selectTrack text` cannot draw its PGS tracks; the feed's demuxer can,
//! but only by giving up the TV pipeline (and with it DTS:X / Dolby Vision).
//! Jellyfin, however, serves the extracted track: `GET
//! /Videos/{item}/{source}/Subtitles/{index}/0/Stream.pgs` answers 200 with a
//! raw `.sup`-framed PGS stream (measured live: 27,029,836 bytes, 2,718 display
//! sets for one feature-film track, `platform` capture in the PR). This module
//! owns that stream for the one selected track:
//!
//! * [`parse_index`] is a pure parser for the `.sup` framing — segments of
//!   `PG` + PTS + DTS (90 kHz) + type + size + payload, grouped into display
//!   sets closed by an `END` (0x80) segment — producing a light
//!   `{pts_ns, offset, len}` index over the raw bytes (no copy);
//! * [`PgsSource`] holds the raw bytes (the measured 27 MB; bounded by the
//!   raw-fetch cap at install), the index and the decode cursor, and hands
//!   out due display sets in the packet form pgssubdec consumes (segments as
//!   `type+size+payload`, the `PG` headers stripped — the bytes a Matroska
//!   packet carries);
//! * [`advance`] is the per-frame pump entry: it decodes every set due within
//!   [`AHEAD_NS`] of the playhead through `ff::decode_pgs_display_set`, which
//!   pushes into the same bitmap store the feed demuxer feeds, tagged with
//!   the render ordinal (`player::desired_sub_idx`) — never the Jellyfin
//!   index. A playhead jump (URI seek landing, clock re-anchor) repositions
//!   the cursor by binary search to the set in progress at the new playhead
//!   and clears stale bitmaps, so a seek never flashes the old position's cue.
//!
//! Lifetime: ONE global source, installed by `uri_route::prepare_uri_subtitles`
//! before the session begins (the same shape as the sidecar install — at
//! prepare time no session exists to hold it) and replaced/freed by
//! [`install`]/[`stop`] on track switch, Off, stop and teardown. Only the
//! selected track's file is ever held or decoded.

use std::sync::Mutex;

/// How far ahead of the playhead display sets are decoded: enough that a cue
/// is in the store before its instant (the pump runs per frame; the URI clock
/// re-anchors ~1 Hz), bounded so a long pause or a far seek cannot flood the
/// 40 MiB bitmap budget with sets nobody will see yet.
pub(crate) const AHEAD_NS: i64 = 20 * 1_000_000_000;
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
/// The segment type that closes a display set.
const SEG_END: u8 = 0x80;

/// One display set in the index: its presentation time and where its raw
/// segments (headers included) lie in the source bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DisplaySet {
    pub pts_ns: i64,
    pub offset: usize,
    pub len: usize,
}

impl DisplaySet {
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

/// Why a byte stream is not a PGS stream this lane can index. Every variant is
/// a refusal the caller maps to the existing subtitle decline (the feed then
/// draws the track) — a malformed file never panics and never installs.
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
    /// A display set's presentation time precedes its predecessor's: the file
    /// order the decoder must see and the time order the index binary-searches
    /// disagree, so the stream is refused rather than reordered.
    OutOfOrder(usize),
    /// Larger than the raw-stream bound.
    Oversized,
}

/// 90 kHz ticks to nanoseconds. `i128` keeps the product exact at any tick a
/// `u32` segment timestamp can carry (films run far below the wrap).
fn ticks_to_ns(ticks: i64) -> i64 {
    ((ticks as i128 * 1_000_000_000) / 90_000) as i64
}

/// Group a `.sup` stream's segments into display sets and index them.
/// A set's `pts_ns` is its FIRST segment's PTS (every segment of a real set
/// repeats it); sets must be in non-decreasing time order (see
/// [`ParseError::OutOfOrder`]). Pure: no I/O, no allocation beyond the index.
pub(crate) fn parse_index(bytes: &[u8]) -> Result<Vec<DisplaySet>, ParseError> {
    if bytes.is_empty() {
        return Err(ParseError::Empty);
    }
    let mut sets = Vec::new();
    let mut pos = 0usize;
    let mut open: Option<(usize, i64)> = None; // (offset, pts_ns) of the unclosed set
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
            let pts_ns = ticks_to_ns(pts_tick);
            if let Some(prev) = last_pts_ns {
                if pts_ns < prev {
                    return Err(ParseError::OutOfOrder(pos));
                }
            }
            last_pts_ns = Some(pts_ns);
            open = Some((pos, pts_ns));
        }
        pos = seg_end;
        if typ == SEG_END {
            if let Some((offset, pts_ns)) = open.take() {
                sets.push(DisplaySet {
                    pts_ns,
                    offset,
                    len: pos - offset,
                });
            }
        }
    }
    if let Some((offset, _)) = open {
        return Err(ParseError::Unterminated(offset));
    }
    if sets.is_empty() {
        return Err(ParseError::Empty);
    }
    Ok(sets)
}

/// The first display set at or after `pts_ns` (binary search over the index's
/// time order) — where a seek to `pts_ns` resumes decoding, modulo the
/// one-set margin [`PgsSource::seek_to`] keeps for the cue in progress.
pub(crate) fn first_at_or_after(index: &[DisplaySet], pts_ns: i64) -> usize {
    index.partition_point(|ds| ds.pts_ns < pts_ns)
}

/// The one selected track's PGS file and decode cursor. Decoding itself is
/// injected ([`PgsSource::advance_with`]) so everything here is testable
/// without the C decoder; the production closure is `ff::decode_pgs_display_set`.
pub(crate) struct PgsSource {
    raw: Vec<u8>,
    index: Vec<DisplaySet>,
    sid: i64,
    next: usize,
    last_playhead_ns: Option<i64>,
    pending_seek_ns: Option<i64>,
}

impl PgsSource {
    /// Parse and index `raw` for the selected subtitle `sid` (the route's
    /// stream id — the identity the hot-switch guard compares).
    pub(crate) fn new(raw: Vec<u8>, sid: i64) -> Result<Self, ParseError> {
        if raw.len() > MAX_RAW_BYTES {
            return Err(ParseError::Oversized);
        }
        let index = parse_index(&raw)?;
        Ok(Self {
            raw,
            index,
            sid,
            next: 0,
            last_playhead_ns: None,
            pending_seek_ns: None,
        })
    }

    /// Reposition the cursor for a playhead at `playhead_ns`: the set in
    /// progress there (the last set at or before it) is decoded first, then
    /// everything due after it — one set of margin behind the first set at
    /// or after the playhead, so the on-screen cue is republished and its
    /// CLEAR still lands in order.
    fn seek_to(&mut self, playhead_ns: i64) {
        self.next = first_at_or_after(&self.index, playhead_ns).saturating_sub(1);
        self.last_playhead_ns = Some(playhead_ns);
    }

    /// Whether the cursor must reposition for this playhead (and do so):
    /// a pending URI seek whose landing the clock has reached, the first
    /// sighting of a playhead (install/resume mid-film), or a jump beyond
    /// [`SEEK_TOLERANCE_NS`] either way. A pending seek the clock has not
    /// reached yet leaves the cursor decoding at the old position.
    fn seek_if_needed(&mut self, playhead_ns: i64) -> bool {
        if let Some(target) = self.pending_seek_ns {
            if (playhead_ns - target).abs() <= SEEK_TOLERANCE_NS {
                self.pending_seek_ns = None;
                self.seek_to(playhead_ns);
                return true;
            }
            return false;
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

    /// The display sets due at `playhead_ns` (pts within [`AHEAD_NS`] ahead),
    /// in file order and in decoder packet form, advancing the cursor past
    /// them. Assumes the cursor is positioned (see [`PgsSource::advance_with`]).
    pub(crate) fn take_due(&mut self, playhead_ns: i64) -> Vec<(i64, Vec<u8>)> {
        let horizon = playhead_ns.saturating_add(AHEAD_NS);
        let mut due = Vec::new();
        while self.next < self.index.len() {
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
    /// so the caller drops stale bitmaps), then hand every due set to
    /// `decode(data, pts_ns, track)` in order. Returns how many sets were
    /// handed over. `track` is the render ordinal the bitmap store keys on.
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

/// Install `raw` as THE active PGS source for `sid`, replacing any previous
/// one: parses first (a refused stream leaves the previous source untouched
/// for the caller's decline to tear down), clears stale bitmaps and opens a
/// fresh decoder context. Returns the display-set count (for the one
/// installation log line in the caller).
pub(crate) fn install(raw: Vec<u8>, sid: i64) -> Result<usize, ParseError> {
    let source = PgsSource::new(raw, sid)?;
    let count = source.index.len();
    *lock_active() = Some(source);
    crate::player::clear_subtitle_bitmaps();
    let _ = crate::ff::reset_pgs_decoder();
    Ok(count)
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

/// Whether the active source is exactly the selected `sid` — the hot-switch
/// guard that keeps the pump from re-fetching a 27 MB track every frame.
pub(crate) fn is_installed_for(sid: i64) -> bool {
    sid != 0 && lock_active().as_ref().is_some_and(|s| s.sid == sid)
}

/// A URI seek to `new_position_ms` was sent: remember the target so the next
/// [`advance`] whose playhead has landed there repositions (and drops the old
/// position's bitmaps now, rather than at landing). No source, no-op.
pub(crate) fn on_seek(new_position_ms: u64) {
    let target_ns = (new_position_ms.min(i64::MAX as u64 / 1_000_000) * 1_000_000) as i64;
    let present = {
        let mut guard = lock_active();
        match guard.as_mut() {
            Some(source) => {
                source.pending_seek_ns = Some(target_ns);
                true
            }
            None => false,
        }
    };
    if present {
        crate::player::clear_subtitle_bitmaps();
    }
}

/// One pump frame's PGS step: decode every display set due at `playhead_ns`
/// for the currently selected render ordinal. Subtitles Off
/// (`desired_sub_idx() < 0`) or no source installed decodes nothing.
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
        crate::player::clear_subtitle_bitmaps,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEC_TICKS: u32 = 90_000;

    fn seg(out: &mut Vec<u8>, pts_tick: u32, typ: u8, payload: &[u8]) {
        out.extend_from_slice(b"PG");
        out.extend_from_slice(&pts_tick.to_be_bytes());
        out.extend_from_slice(&pts_tick.to_be_bytes()); // DTS = PTS in these fixtures
        out.push(typ);
        out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        out.extend_from_slice(payload);
    }

    /// One display set at `pts_tick`: a PCS segment carrying `payload`, then END.
    fn display_set(out: &mut Vec<u8>, pts_tick: u32, payload: &[u8]) {
        seg(out, pts_tick, 0x14, payload);
        seg(out, pts_tick, SEG_END, &[]);
    }

    fn stream_at(seconds: &[u32]) -> Vec<u8> {
        let mut out = Vec::new();
        for &s in seconds {
            display_set(&mut out, s * SEC_TICKS, b"cue");
        }
        out
    }

    fn recorded(
        source: &mut PgsSource,
        playhead_ns: i64,
    ) -> (Vec<i64>, usize, usize) {
        let mut seen: Vec<i64> = Vec::new();
        let mut seeks = 0usize;
        let n = source.advance_with(
            playhead_ns,
            3,
            |_data, pts_ns, track| {
                assert_eq!(track, 3, "the render ordinal is what the store keys on");
                seen.push(pts_ns);
            },
            || seeks += 1,
        );
        (seen, seeks, n)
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
        seg(&mut raw, 17_770_230, 0x14, &[1, 2, 3]);
        seg(&mut raw, 17_770_230, 0x15, &[9]);
        seg(&mut raw, 17_770_230, SEG_END, &[]);
        display_set(&mut raw, 18_000_000, b"next");

        let index = parse_index(&raw).expect("the fixture is a valid .sup stream");
        assert_eq!(index.len(), 2);
        assert_eq!(index[0].pts_ns, 197_447_000_000);
        assert_eq!(index[0].offset, 0);
        assert_eq!(index[0].len + index[1].len, raw.len(), "sets tile the stream");
        assert_eq!(index[1].offset, index[0].len);
        // Packet form: type+size+payload per segment, PG headers gone. This is
        // byte-for-byte what a Matroska PGS packet carries.
        assert_eq!(
            index[0].stripped_from(&raw),
            vec![0x14, 0, 3, 1, 2, 3, 0x15, 0, 1, 9, SEG_END, 0, 0]
        );
        assert_eq!(first_at_or_after(&index, 0), 0);
        assert_eq!(first_at_or_after(&index, index[0].pts_ns), 0);
        assert_eq!(first_at_or_after(&index, index[0].pts_ns + 1), 1);
        assert_eq!(first_at_or_after(&index, i64::MAX), 2);
    }

    #[test]
    fn malformed_streams_are_refused_without_panicking() {
        assert_eq!(parse_index(&[]), Err(ParseError::Empty));

        let mut bad_sync = stream_at(&[1]);
        bad_sync[0] = b'X';
        assert_eq!(parse_index(&bad_sync), Err(ParseError::BadSync(0)));

        // Cut inside the END segment header.
        let mut truncated = stream_at(&[1]);
        truncated.truncate(truncated.len() - 5);
        assert!(matches!(parse_index(&truncated), Err(ParseError::Truncated(_))));

        // A segment whose declared size runs past the buffer.
        let mut overrun = Vec::new();
        seg(&mut overrun, SEC_TICKS, 0x14, &[1, 2]);
        overrun[11] = 0xFF; // size high byte: claims 65k payload bytes
        assert!(matches!(parse_index(&overrun), Err(ParseError::Truncated(0))));

        // A display set no END ever closes.
        let mut unterminated = Vec::new();
        seg(&mut unterminated, SEC_TICKS, 0x14, b"cue");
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
        let mut source = PgsSource::new(stream_at(&[1, 2, 3, 100]), 7).unwrap();
        // First sighting positions the cursor; everything within AHEAD is due.
        let (seen, seeks, n) = recorded(&mut source, 0);
        assert_eq!(seen, vec![1_000_000_000, 2_000_000_000, 3_000_000_000]);
        assert_eq!((seeks, n), (1, 3));
        // Next frame: nothing new is due, nothing re-seeks.
        let (seen, seeks, n) = recorded(&mut source, 1_000_000_000);
        assert!(seen.is_empty() && n == 0 && seeks == 0);
        // A forward jump repositions: the margin set (3 s) is republished,
        // then the 100 s set — the 1 s/2 s sets are NOT replayed.
        let (seen, seeks, n) = recorded(&mut source, 100_000_000_000);
        assert_eq!(seen, vec![3_000_000_000, 100_000_000_000]);
        assert_eq!((seeks, n), (1, 2));
    }

    #[test]
    fn seek_back_repositions_to_the_cue_in_progress() {
        let mut source = PgsSource::new(stream_at(&[1, 2, 3, 100]), 7).unwrap();
        let (seen, _, _) = recorded(&mut source, 10_000_000_000);
        assert_eq!(seen, vec![3_000_000_000], "mid-gap: the 3 s cue is in progress");
        let (seen, seeks, _) = recorded(&mut source, 0);
        assert_eq!(seen, vec![1_000_000_000, 2_000_000_000, 3_000_000_000]);
        assert_eq!(seeks, 1);
    }

    #[test]
    fn pending_uri_seek_waits_for_the_clock_to_land() {
        let mut source = PgsSource::new(stream_at(&[1, 2, 3, 100]), 7).unwrap();
        let _ = recorded(&mut source, 0);
        source.pending_seek_ns = Some(100_000_000_000);
        // The clock still reports the old position: no reposition, no decode.
        let (seen, seeks, n) = recorded(&mut source, 1_000_000_000);
        assert!(seen.is_empty() && n == 0 && seeks == 0);
        // Landing at the target repositions like any other seek.
        let (seen, seeks, _) = recorded(&mut source, 100_000_000_000);
        assert_eq!(seen, vec![3_000_000_000, 100_000_000_000]);
        assert_eq!(seeks, 1);
        assert_eq!(source.pending_seek_ns, None);
    }

    #[test]
    fn take_due_strips_headers_and_advances_the_cursor() {
        let mut source = PgsSource::new(stream_at(&[1, 100]), 7).unwrap();
        let due = source.take_due(0);
        assert_eq!(due.len(), 1, "only the 1 s set is within AHEAD_NS");
        assert_eq!(due[0].0, 1_000_000_000);
        assert!(!due[0].1.starts_with(b"PG"), "packet form, no .sup framing");
        assert!(source.take_due(0).is_empty(), "due sets are handed over once");
    }
}
