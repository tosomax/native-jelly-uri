//! External subtitles are fetched once on a worker. ASS/SSA stays authored; SRT
//! and WebVTT are charset-decoded and converted to bounded ASS scripts, using the
//! same converter and native renderer as embedded text. The whole external file
//! survives backward seeks and Off/On, independently of the embedded packet window.
//!
//! File timestamps use the movie clock on direct and external transcode delivery.
//! The renderer applies the viewer's subtitle offset. A server burn suppresses both
//! native output and failure notices. Selection generations fence late downloads and
//! restyles; one latest-pick fetch worker and one restyle worker bound concurrent work.
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[cfg(test)]
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Cue {
    pub(crate) start_ns: i64,
    pub(crate) end_ns: i64,
    pub(crate) text: String,
}

/// Why nothing is being drawn for a selected sidecar — said ON SCREEN for a few seconds, in the
/// caption's own place, because a picked subtitle that silently shows nothing is
/// indistinguishable from a film with a quiet first minute.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Failure {
    Fetch,
    Empty,
}

impl Failure {
    fn message(self) -> &'static str {
        match self {
            Failure::Fetch => nj_platform::i18n::msg::widgets_sidecar_fetch_failed(),
            Failure::Empty => nj_platform::i18n::msg::widgets_sidecar_empty(),
        }
    }
}

/// Stream ids belong to a server; the codec controls how that server is asked for the file.
/// Keep all of that identity beside the cache so identical ids on two servers cannot alias.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Selection {
    server: crate::catalog::ServerId,
    stream_id: i64,
    key: String,
    codec: String,
}

enum Content {
    Ass { source: Arc<super::ass::Source>, font_generation: Option<u64>, text_header: Option<usize> },
}

struct State {
    want: Option<Selection>,
    generation: u64,
    pending: Option<(u64, Selection)>,
    running: bool,
    restyling: bool,
    /// The complete selected file, kept across Off→On so re-picking is instant.
    loaded: Option<(Selection, Content)>,
    failed: Option<(Selection, Failure, Instant)>,
}

static STATE: Mutex<State> = Mutex::new(State {
    want: None,
    generation: 0,
    pending: None,
    running: false,
    restyling: false,
    loaded: None,
    failed: None,
});

/// How long a [`Failure`] stays on screen.
const FAILURE_SHOWN: Duration = Duration::from_secs(6);
/// A sanity bound on one file; a feature film's SRT is a couple of thousand cues.
#[cfg(test)]
const MAX_CUES: usize = 20_000;

fn state() -> std::sync::MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Select the sidecar `stream_id`, fetching `key` from `server` unless that file is already
/// loaded. MAIN THREAD.
pub(crate) fn select(server: crate::catalog::ServerId, stream_id: i64, key: String, codec: String) {
    select_with_fetch(server, stream_id, key, codec, |server, key, codec| {
        crate::catalog::client_for(server).and_then(|c| c.sidecar_subtitle(key, codec))
    });
}

/// Install a file the CALLER already fetched, synchronously, on the main thread — the URI
/// lane's synchronous prepare seam (`player::uri_route::prepare_uri_subtitles_with`,
/// which host tests drive): the bytes are decoded (charset, ASS retention / SRT
/// conversion, exactly as the worker's [`decode`] does) and published as the loaded
/// selection. Production's URI lane instead splits this pair across threads
/// ([`decode_fetched`] on its fetch worker, [`install_decoded`] on the pump) so no
/// fetch or decode runs on a frame.
/// Returns false on an unusable selection or an undecodable body, leaving NO selection behind
/// (no failure notice, no `want`): the feed arm that takes the declined play draws its own
/// embedded track through the demuxer, and a half-installed sidecar here would shadow it in
/// `ass_subtitles` and show a spurious fetch notice over it.
#[allow(dead_code)] // the synchronous seam: host tests only (production splits decode/install)
pub(crate) fn install_fetched(
    server: crate::catalog::ServerId,
    stream_id: i64,
    key: String,
    codec: String,
    bytes: Vec<u8>,
) -> bool {
    if stream_id <= 0 || key.is_empty() {
        return false;
    }
    let Some(decoded) = decode_fetched(&codec, bytes) else {
        return false;
    };
    install_decoded(server, stream_id, key, codec, decoded)
}

/// A fetched subtitle file decoded on a worker (charset, ASS retention / SRT
/// conversion — exactly [`decode`]), carried to the pump thread for
/// [`install_decoded`] so neither the HTTP fetch nor the decode hitches a
/// frame. Opaque: only this module reads the content back.
pub(crate) struct DecodedFetch {
    content: Content,
}

/// Decode `bytes` as `codec` (the worker half of [`install_fetched`]). `None`
/// is an undecodable body — the same refusal the synchronous install makes.
pub(crate) fn decode_fetched(codec: &str, bytes: Vec<u8>) -> Option<DecodedFetch> {
    decode(bytes, &codec.to_ascii_lowercase())
        .ok()
        .map(|content| DecodedFetch { content })
}

/// Publish a [`decode_fetched`] result as the loaded selection (the pump half
/// of [`install_fetched`]: no decode runs here). Returns false on an unusable
/// selection, leaving no selection behind.
pub(crate) fn install_decoded(
    server: crate::catalog::ServerId,
    stream_id: i64,
    key: String,
    codec: String,
    decoded: DecodedFetch,
) -> bool {
    if stream_id <= 0 || key.is_empty() {
        return false;
    }
    let selection = Selection {
        server,
        stream_id,
        key,
        codec: codec.to_ascii_lowercase(),
    };
    let mut st = state();
    // Mirror the worker publication in `select`: the generation bump fences any fetch still
    // in flight for an older pick (its loop discards on a generation mismatch).
    st.generation = st.generation.wrapping_add(1);
    st.want = Some(selection.clone());
    st.pending = None;
    st.failed = None;
    st.loaded = Some((selection, decoded.content));
    true
}

fn select_with_fetch(
    server: crate::catalog::ServerId, stream_id: i64, key: String, codec: String,
    fetch: impl Fn(crate::catalog::ServerId, &str, &str) -> Option<Vec<u8>> + Send + 'static,
) {
    if stream_id <= 0 || key.is_empty() {
        deselect();
        return;
    }
    let selection = Selection { server, stream_id, key, codec: codec.to_ascii_lowercase() };
    {
        let mut st = state();
        st.generation = st.generation.wrapping_add(1);
        st.want = Some(selection.clone());
        st.failed = None;
        st.pending = None;
        if matches!(&st.loaded, Some((source, _)) if *source == selection) {
            return;
        }
        st.loaded = None;
        st.pending = Some((st.generation, selection.clone()));
        if st.running { return; }
        st.running = true;
    }
    let spawned = nj_base::task::spawn_small("sidecar", move || loop {
        let (gen, selection) = {
            let mut st = state();
            let Some(request) = st.pending.take() else {
                st.running = false;
                return;
            };
            request
        };
        let stream_id = selection.stream_id;
        super::log(&format!("sidecar: fetching stream {stream_id}"));
        let body = fetch(selection.server, &selection.key, &selection.codec);
        let outcome = match body {
            None => Err(Failure::Fetch),
            Some(bytes) => decode(bytes, &selection.codec),
        };
        let mut st = state();
        if st.generation != gen {
            continue; // check and publication share the selection/reset lock
        }
        match outcome {
            Ok(content) => {
                super::log(&format!("sidecar: stream {stream_id} ready, native text renderer"));
                st.loaded = Some((selection, content));
            }
            Err(why) => {
                super::log(&format!("sidecar: stream {stream_id} FAILED ({why:?})"));
                st.failed = Some((selection, why, Instant::now()));
            }
        }
        nj_machine::present::wake_from_worker();
    });
    if !spawned {
        let mut st = state();
        st.running = false;
        st.pending = None;
        st.failed = Some((selection, Failure::Fetch, Instant::now()));
    }
}

/// Stop drawing a sidecar (Off, or an embedded track was picked). The loaded file is KEPT, so
/// turning the same one back on is instant. MAIN THREAD.
pub(crate) fn deselect() {
    let mut st = state();
    st.generation = st.generation.wrapping_add(1);
    st.pending = None;
    st.want = None;
    st.failed = None;
}

/// Is a sidecar the selected subtitle? True from the pick, before its file has arrived — the
/// question is which KIND of track the viewer chose (it decides the timing offset's range,
/// `player::subtitle_offset_range_ms`), not whether a cue is ready.
pub(crate) fn selected() -> bool {
    state().want.is_some()
}

/// The stream id of the currently selected subtitle file, if any. The URI lane reads it to
/// tell "this embedded pick is already installed with the renderer" (the pre-play install, or
/// a hot-switch reinstall that just landed) from "an embedded pick still owes an install"
/// (deselected by the pick, nothing drawn) — the one fact that keeps the pump's hot-switch
/// check from re-fetching on every frame.
pub(crate) fn selected_stream_id() -> Option<i64> {
    state().want.as_ref().map(|s| s.stream_id)
}

/// Has the selected sidecar's fetch (or decode) failed? True only for the
/// CURRENT selection: a failure recorded for a superseded pick says nothing
/// about this one. The URI lane reads it to hand a silently-subtitle-less play
/// off to the feed instead of letting the subtitle simply never appear.
pub(crate) fn selection_failed() -> bool {
    let st = state();
    let Some(want) = &st.want else {
        return false;
    };
    matches!(&st.failed, Some((source, _, _)) if source == want)
}

/// Mark `stream_id` as the selected sidecar with its fetch already failed —
/// for tests of the failure readers above, which never draw a cue.
#[cfg(test)]
pub(crate) fn fail_selection_for_test(stream_id: i64) {
    let mut st = state();
    st.generation = st.generation.wrapping_add(1);
    st.pending = None;
    let selection = Selection {
        server: crate::catalog::ServerId::UNSET,
        stream_id,
        key: String::new(),
        codec: String::new(),
    };
    st.want = Some(selection.clone());
    st.loaded = None;
    st.failed = Some((selection, Failure::Fetch, Instant::now()));
}

/// Mark `stream_id` as the selected sidecar without fetching anything — for tests of what the
/// selection KIND decides (the timing offset's range), which never draw a cue.
#[cfg(test)]
pub(crate) fn select_without_fetch_for_test(stream_id: i64) {
    let mut st = state();
    st.generation = st.generation.wrapping_add(1);
    st.pending = None;
    st.want = Some(Selection {
        server: crate::catalog::ServerId::UNSET, stream_id, key: String::new(), codec: String::new(),
    });
    st.failed = None;
}

/// A new item is starting: nothing of the previous one's may survive. MAIN THREAD.
pub(crate) fn reset() {
    let mut st = state();
    st.generation = st.generation.wrapping_add(1);
    st.pending = None;
    st.want = None;
    st.loaded = None;
    st.failed = None;
}

/// **Honour a sidecar the SERVER already has selected for this part** — picked here in an earlier
/// session, or on another client. The embedded twin is `route::pick_dp_subtitle`, which
/// leaves an external selection off because nothing could render it; now something can.
/// Direct play only (the caller's gate): a conversion asks for that sidecar in its negotiation
/// and is pointed at the server's delivery instead (`route::adopt_subtitle_delivery`).
pub(crate) fn restore_server_selection(server: crate::catalog::ServerId, meta: crate::metadata::MetadataView<'_>) -> Option<i64> {
    let item = meta.playing()?;
    if let Some(s) = crate::metadata::server_selected_sidecar(item) {
        super::log(&format!("server-selected sidecar subtitle: sid={}", s.id));
        select(server, s.id, s.key.clone(), s.codec.clone());
        return Some(s.id);
    }
    None
}

/// A temporary failure notice if a sidecar is selected and the playing route has not burned
/// the selection into the picture (`suppressed`).
pub(crate) fn active(_now_ns: i64, suppressed: bool) -> Option<String> {
    let st = state();
    if suppressed {
        return None; // the conversion BURNS the selection; drawing it too would double the line
    }
    let want = st.want.as_ref()?;
    if let Some((source, why, at)) = &st.failed {
        if source == want && at.elapsed() < FAILURE_SHOWN {
            return Some(why.message().to_string());
        }
    }
    None
}

/// The selected styled script, unless the playing route burned it (`suppressed`). It is the same
/// immutable source through seeks and Off→On; render requests carry the current clock, so no cue
/// is lost on a backward seek.
pub(crate) fn ass_source(suppressed: bool) -> Option<Arc<super::ass::Source>> {
    if suppressed { return None; }
    restyle_if_needed();
    let mut st = state();
    let State { want, loaded, .. } = &mut *st;
    let want = want.as_ref()?;
    match loaded {
        Some((selection, Content::Ass { source, font_generation, .. })) if selection == want => {
            // The file can arrive before its movie's demuxer discovers attachments. Preserve
            // both buffers by Arc and revise only when that immutable font publication changes.
            // The font store never acquires the sidecar lock, so this short snapshot has one
            // lock order; no native work runs under either lock.
            let (generation, fonts) = super::ass_source::font_snapshot();
            if *font_generation != Some(generation) {
                let super::ass::Content::Script { bytes, .. } = &source.content else { return None; };
                *source = Arc::new(super::ass::Source {
                    id: source.id, revision: source.revision.wrapping_add(1), origin: source.origin,
                    content: super::ass::Content::Script { bytes: bytes.clone(), fonts },
                });
                *font_generation = Some(generation);
            }
            Some(source.clone())
        }
        _ => None,
    }
}

/// Joining a multi-megabyte sidecar is worker work. Keep the previous look until
/// publication; a generation and selection check fence Off, repicks and new items.
fn restyle_if_needed() {
    let style = super::text_style::TextStyle::current();
    let mut st = state();
    if st.restyling { return; }
    let Some((selection, Content::Ass {source, text_header: Some(header_len), ..})) = &st.loaded else { return };
    if st.want.as_ref() != Some(selection) || source.origin == super::ass::Origin::Text(style) { return; }
    let super::ass::Content::Script {bytes, ..} = &source.content else { return };
    let bytes = bytes.clone(); let old_header = *header_len;
    let selection = selection.clone(); let generation = st.generation;
    st.restyling = true;
    drop(st);
    if nj_base::task::spawn("subtitle restyle", move || {
        let mut next = super::text_ass::header(&style).into_bytes();
        let header_len = next.len();
        next.extend_from_slice(&bytes[old_header..]);
        let next: Arc<[u8]> = next.into();
        let mut st = state();
        st.restyling = false;
        if st.generation != generation || st.want.as_ref() != Some(&selection) { return; }
        let Some((loaded, Content::Ass {source, text_header, ..})) = &mut st.loaded else { return };
        if loaded != &selection { return; }
        let super::ass::Content::Script {fonts, ..} = &source.content else { return };
        *source = Arc::new(super::ass::Source {id:source.id, revision:source.revision.wrapping_add(1),
            origin:super::ass::Origin::Text(style), content:super::ass::Content::Script {bytes:next, fonts:fonts.clone()}});
        *text_header = Some(header_len);
        drop(st);
        nj_machine::present::wake_from_worker();
    }).is_none() { state().restyling = false; }
}

fn is_ass_script(text: &str) -> bool {
    text.lines().any(|line| line.trim().eq_ignore_ascii_case("[Events]"))
        && text.lines().any(|line| line.trim_start().get(..9)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("Dialogue:")))
}

fn decode(bytes: Vec<u8>, codec: &str) -> Result<Content, Failure> {
    if bytes.len() > crate::catalog::SIDECAR_MAX_BYTES { return Err(Failure::Empty); }
    let text = super::sub_charset::subtitle_text_whole(&bytes, &super::sub_charset::TrackCharset::unknown());
    if is_ass_script(&text) {
        // Validate only the presence of events. libass owns the script grammar, including
        // style/format declarations, overlapping dialogue and vector drawing events.
        return Ok(Content::Ass {
            source: Arc::new(super::ass::Source {
                id: super::ass::next_source_id(), revision: 1, origin: super::ass::Origin::Authored,
                content: super::ass::Content::Script { bytes: text.as_bytes().into(), fonts: Arc::from([]) },
            }),
            font_generation: None, text_header: None,
        });
    }
    // A server conversion or error must not silently turn an ASS selection into plain text.
    if codec.eq_ignore_ascii_case("ass") || codec.eq_ignore_ascii_case("ssa") {
        return Err(Failure::Empty);
    }
    let clean = if text.contains('\0') { std::borrow::Cow::Owned(text.replace('\0', "")) }
        else { std::borrow::Cow::Borrowed(text.as_ref()) };
    let converted = if codec.eq_ignore_ascii_case("webvtt") || codec.eq_ignore_ascii_case("vtt")
        || clean.trim_start_matches('\u{feff}').starts_with("WEBVTT") {
        super::text_ass::script_from_vtt(&clean)
    } else { super::text_ass::script_from_srt(&clean) };
    if converted.cues == 0 { return Err(Failure::Empty); }
    let style = super::text_style::TextStyle::current();
    let header = super::text_ass::header(&style);
    let header_len = header.len();
    // Download buffers are no longer needed when allocating the final shared script.
    drop(clean); drop(text); drop(bytes);
    let mut script = header;
    script.push_str(&converted.events);
    Ok(Content::Ass {
        source: Arc::new(super::ass::Source { id: super::ass::next_source_id(), revision: 1,
            origin: super::ass::Origin::Text(style), content: super::ass::Content::Script {
                bytes: script.into_bytes().into(), fonts: Arc::from([]),
            }}),
        font_generation: None, text_header: Some(header_len),
    })
}

/// The newest-starting cue covering `now_ns` in a list sorted by start — the same "newest wins"
/// rule `active_subtitle` applies to the embedded store. Search the bounded whole-file store:
/// a long-running sign may outlive any number of shorter dialogue cues.
#[cfg(test)]
fn cue_at(cues: &[Cue], now_ns: i64) -> Option<&Cue> {
    let after = cues.partition_point(|c| c.start_ns <= now_ns);
    cues[..after]
        .iter()
        .rev()
        .find(|c| now_ns < c.end_ns)
}

// ---- parsing (pure) ---------------------------------------------------------------------------

/// Parse a whole subtitle file into sorted cues. SubRip and WebVTT share one reader (a timing
/// line containing `-->`, text until the next blank line; `,` or `.` before the milliseconds,
/// hours optional). ASS/SSA belongs to the native renderer and is never flattened here.
#[cfg(test)]
pub(crate) fn parse(bytes: &[u8]) -> Vec<Cue> {
    if bytes.len() > crate::catalog::SIDECAR_MAX_BYTES { return Vec::new(); }
    let text = super::sub_charset::subtitle_text_whole(bytes, &super::sub_charset::TrackCharset::unknown());
    let text = text.trim_start_matches('\u{feff}');
    if is_ass_script(text) { return Vec::new(); }
    let mut cues = parse_srt(text);
    cues.retain(|c| c.end_ns > c.start_ns && !c.text.is_empty());
    for cue in &mut cues {
        if let Some((end, _)) = cue.text.char_indices().nth(4096) {
            cue.text.truncate(end);
        }
    }
    cues.sort_by_key(|c| c.start_ns);
    cues.truncate(MAX_CUES);
    cues
}

#[cfg(test)]
fn parse_srt(text: &str) -> Vec<Cue> {
    fn flush(cur: &mut Option<(i64, i64, String)>, out: &mut Vec<Cue>) {
        if let Some((start_ns, end_ns, raw)) = cur.take() {
            out.push(Cue {
                start_ns,
                end_ns,
                text: super::sub_text(raw.as_bytes()),
            });
        }
    }
    let mut out = Vec::new();
    let mut cur: Option<(i64, i64, String)> = None;
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if let Some((start, end)) = timing_line(line) {
            flush(&mut cur, &mut out);
            cur = Some((start, end, String::new()));
        } else if line.trim().is_empty() {
            flush(&mut cur, &mut out);
        } else if let Some((_, _, raw)) = cur.as_mut() {
            if !raw.is_empty() {
                raw.push('\n');
            }
            raw.push_str(line);
        }
        // anything else is outside a cue: the counter line, `WEBVTT`, a NOTE — not text
    }
    flush(&mut cur, &mut out);
    out
}

/// `00:01:02,500 --> 00:01:05,000` (SubRip), `01:02.500 --> 01:05.000 line:0` (WebVTT).
#[cfg(test)]
fn timing_line(line: &str) -> Option<(i64, i64)> {
    let (a, b) = line.split_once("-->")?;
    let start = timestamp(a.trim())?;
    let end = timestamp(b.split_whitespace().next()?)?;
    Some((start, end))
}

/// `[H+:]MM:SS[,.]fff` → ns. The fraction is read as written (`.5` is half a second, `.50` too).
#[cfg(test)]
fn timestamp(s: &str) -> Option<i64> {
    let (clock, frac) = match s.rsplit_once([',', '.']) {
        Some((c, f)) => (c, f),
        None => (s, ""),
    };
    let mut secs: i64 = 0;
    let mut fields = 0;
    for part in clock.split(':') {
        let v: i64 = part.trim().parse().ok().filter(|v| *v >= 0)?;
        secs = secs.checked_mul(60)?.checked_add(v)?;
        fields += 1;
    }
    if !(2..=3).contains(&fields) {
        return None;
    }
    let mut frac_ns: i64 = 0;
    let mut scale: i64 = 100_000_000;
    for ch in frac.chars().take(9) {
        frac_ns += ch.to_digit(10)? as i64 * scale;
        scale /= 10;
    }
    secs.checked_mul(1_000_000_000)?.checked_add(frac_ns)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering::Relaxed;

    #[test]
    fn srt_and_vtt_publish_native_sources_and_restyle_without_fetching_again() {
        let _g = nj_base::testlock::serial();
        reset(); finish_download();
        let old = crate::route::subtitle_size();
        crate::route::restore_subtitle_size(crate::catalog::session::SubtitleSize::Medium);
        let server = crate::catalog::ServerId::from_raw(0);
        select_with_fetch(server,42,"fixture.vtt".into(),"webvtt".into(),|_,_,_|
            Some(b"WEBVTT\n\n00:01.000 --> 00:03.000 line:0\nTop &amp; <i>sign</i>\n".to_vec()));
        finish_download();
        let before = ass_source(false).unwrap();
        assert_eq!(active(2_000_000_000,false),None,"no duplicate plain caption");
        assert!(script_text().contains(",An8,,0,0,0,,Top & {\\i1}sign"));
        crate::route::restore_subtitle_size(crate::catalog::session::SubtitleSize::Large);
        let until = Instant::now()+Duration::from_secs(2);
        let after = loop {
            let source=ass_source(false).unwrap();
            if source.origin != before.origin {break source;}
            assert!(Instant::now()<until,"restyle published");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(before.id,after.id); assert!(after.revision>before.revision);
        deselect();
        select_with_fetch(server,42,"fixture.vtt".into(),"webvtt".into(),|_,_,_|panic!("Off/On must reuse"));
        assert_eq!(ass_source(false).unwrap().id,before.id);
        crate::route::restore_subtitle_size(old);
        reset();
    }

    fn script_text() -> String {
        let Some(source) = ass_source(false) else { return String::new() };
        let super::super::ass::Content::Script {bytes, ..} = &source.content else { panic!() };
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    fn finish_download() {
        let until = Instant::now() + Duration::from_secs(2);
        while state().running && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!state().running, "sidecar worker finished");
    }

    const STYLED_SCRIPT: &[u8] = b"[Script Info]\nScriptType: v4.00+\n[Events]\n\
        Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,{\\pos(300,100)\\c&H0000FF&}SIGN\n";

    #[test]
    fn styled_sidecar_source_survives_seek_and_off_on_but_not_new_items() {
        let _guard = nj_base::testlock::serial();
        reset();
        finish_download();
        let server = crate::catalog::ServerId::from_raw(0);
        select_with_fetch(server, 42, "/library/streams/42".into(), "ass".into(),
            |_, _, _| Some(STYLED_SCRIPT.to_vec()));
        finish_download();
        let first = ass_source(false).expect("native script available");
        assert!(ass_source(true).is_none(), "a server burn silences the native script");
        for clock in [2_000_000_000, 80_000_000_000, 1_000_000_000] {
            assert_eq!(active(clock, false), None, "ASS never enters the plain renderer");
            assert_eq!(ass_source(false).unwrap().id, first.id, "seek keeps the whole script");
        }
        deselect();
        assert!(!selected());
        assert!(ass_source(false).is_none());
        select_with_fetch(server, 42, "/library/streams/42".into(), "ASS".into(),
            |_, _, _| panic!("the same cached script must not be downloaded again"));
        assert!(Arc::ptr_eq(&ass_source(false).unwrap(), &first));
        reset();
        assert!(ass_source(false).is_none(), "new item drops the old source");
    }

    #[test]
    fn styled_sidecar_adopts_font_attachments_that_arrive_after_its_download() {
        let _guard = nj_base::testlock::serial();
        reset();
        finish_download();
        super::super::ass_source::reset();
        select_with_fetch(crate::catalog::ServerId::from_raw(0), 42,
            "/library/streams/42".into(), "ass".into(), |_, _, _| Some(STYLED_SCRIPT.to_vec()));
        finish_download();
        let before = ass_source(false).unwrap();
        let font = super::super::ass::Font { name: "sign.ttf".into(), data: Arc::from(&b"font"[..]) };
        // Fonts belong to the media even when it has no embedded ASS track.
        super::super::ass_source::begin("fixture", Vec::new(), vec![font]);
        let after = ass_source(false).unwrap();
        assert_eq!(after.id, before.id, "the script's identity is stable");
        assert!(after.revision > before.revision, "new fonts invalidate native rasterization");
        let super::super::ass::Content::Script { bytes: old_bytes, fonts: old_fonts } = &before.content else { panic!() };
        let super::super::ass::Content::Script { bytes, fonts } = &after.content else { panic!() };
        assert!(old_fonts.is_empty());
        assert_eq!(fonts.len(), 1);
        assert_eq!(fonts[0].name, "sign.ttf");
        assert!(Arc::ptr_eq(bytes, old_bytes), "script bytes must not be recopied per font update");
        assert!(Arc::ptr_eq(fonts, &super::super::ass_source::font_snapshot().1));
        assert!(Arc::ptr_eq(&ass_source(false).unwrap(), &after), "unchanged frames reuse the source");
        reset();
        super::super::ass_source::reset();
    }

    #[test]
    fn identical_stream_ids_on_different_servers_do_not_reuse_the_sidecar() {
        let _guard = nj_base::testlock::serial();
        reset();
        finish_download();
        let key = "/library/streams/42";
        for server in [0, 1] {
            select_with_fetch(crate::catalog::ServerId::from_raw(server), 42, key.into(), "srt".into(),
                move |_, _, _| Some(format!("00:00:01 --> 00:00:03\nserver {server}\n").into_bytes()));
            finish_download();
            assert!(script_text().contains(&format!("server {server}")));
        }
        reset();
    }

    #[test]
    fn styled_sidecars_never_draw_a_flattened_second_caption() {
        let _guard = nj_base::testlock::serial();
        reset();
        let until = Instant::now() + Duration::from_secs(2);
        while state().running && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!state().running);
        let script = b"[Script Info]\nScriptType: v4.00+\n[Events]\n\
            Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,{\\pos(300,100)\\c&H0000FF&}SIGN\n";
        select_with_fetch(crate::catalog::ServerId::from_raw(0), 42,
            "/library/streams/42.ass".into(), "ass".into(), move |_, _, _| Some(script.to_vec()));
        let until = Instant::now() + Duration::from_secs(2);
        while state().running && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        let plain_caption = active(2_000_000_000, false);
        reset();
        assert_eq!(plain_caption, None, "styled ASS belongs to its native renderer");
    }

    #[test]
    fn sidecar_picks_share_one_worker_and_drop_abandoned_answers() {
        let _guard = nj_base::testlock::serial();
        reset();
        // A prior route test may have left its now-abandoned worker finishing a no-client
        // result. Let that worker retire before installing this test's controlled transport.
        let until = Instant::now() + Duration::from_secs(2);
        while state().running && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!state().running);
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = std::sync::Arc::new(Mutex::new(release_rx));
        let fetch = {
            let calls = calls.clone();
            move |_: crate::catalog::ServerId, key: &str, _: &str| {
                let n = calls.fetch_add(1, Relaxed);
                started_tx.send(()).unwrap();
                if n == 0 { release_rx.lock().unwrap().recv().unwrap(); }
                Some(format!("00:00:01 --> 00:00:03\n{key}\n").into_bytes())
            }
        };
        let sid = crate::catalog::ServerId::from_raw(0);
        select_with_fetch(sid, 1, "old".into(), "srt".into(), fetch.clone());
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        reset();
        select_with_fetch(sid, 1, "new".into(), "srt".into(), fetch);
        let parallel = started_rx.recv_timeout(Duration::from_millis(100)).is_ok();
        release_tx.send(()).unwrap();
        let until = Instant::now() + Duration::from_secs(2);
        while !script_text().contains(",,new\n") && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(script_text().contains(",,new\n"));
        reset();
        assert!(!parallel, "an abandoned fetch must finish before another worker is started");
    }

    #[test]
    fn sidecar_download_refuses_an_oversized_body() {
        let mut body = b"00:00:01 --> 00:00:03\n".to_vec();
        body.resize(4 * 1024 * 1024 + 1, b'x');
        assert!(parse(&body).is_empty(), "oversized sidecars must not allocate a parsed copy");
        assert!(decode(body, "ass").is_err(), "native scripts obey the same download bound");
    }

    #[test]
    fn sidecar_cue_text_is_bounded_before_reaching_the_ui() {
        let body = format!("00:00:01 --> 00:00:03\n{}", "é".repeat(8192));
        let cues = parse(body.as_bytes());
        assert!(cues[0].text.chars().count() <= 4096);
    }

    #[test]
    fn sidecar_long_cue_survives_many_short_overlaps() {
        let mut cues = vec![Cue { start_ns: 0, end_ns: 1000, text: "sign".into() }];
        cues.extend((1..40).map(|n| Cue { start_ns: n, end_ns: n + 1, text: "dialogue".into() }));
        assert_eq!(cue_at(&cues, 100).map(|c| c.text.as_str()), Some("sign"));
    }

    const S: i64 = 1_000_000_000;

#[test] fn utf16_sidecar_keeps_its_cue() {
 let s="1\n00:00:01,000 --> 00:00:03,000\nCafé\n";
 let mut bytes=vec![0xff,0xfe]; bytes.extend(s.encode_utf16().flat_map(u16::to_le_bytes));
 let cues=parse(&bytes); assert_eq!(cues.len(),1); assert_eq!(cues[0].text,"Café");
}
#[test] fn windows1252_sidecar_keeps_its_letters() {
 let cues=parse(b"1\n00:00:01,000 --> 00:00:03,000\nO\xf9 est-ce qu'on d\xeene ce soir ? J'ai tr\xe8s faim.\n");
 assert_eq!(cues[0].text,"Où est-ce qu'on dîne ce soir ? J'ai très faim.");
}

    /// The ordinary file: counters, CRLF, a BOM, italics, a two-line cue — and the counter line
    /// must never leak into the text of the cue before it.
    #[test]
    fn a_subrip_file_becomes_clean_sorted_cues() {
        let srt = "\u{feff}1\r\n00:00:01,000 --> 00:00:03,500\r\n<i>Hello</i>\r\nthere\r\n\r\n\
                   2\r\n00:01:00,250 --> 00:01:02,000\r\n{\\an8}Second line\r\n";
        let cues = parse(srt.as_bytes());
        assert_eq!(
            cues,
            vec![
                Cue { start_ns: S, end_ns: 3 * S + S / 2, text: "Hello\nthere".into() },
                Cue { start_ns: 60 * S + S / 4, end_ns: 62 * S, text: "Second line".into() },
            ]
        );
    }

    /// PMS is asked for SubRip but may answer in whatever it has. WebVTT differs in three ways
    /// that matter — a header, `.` before the milliseconds with the hours optional, and cue
    /// settings after the end time — and none of them may cost a cue or reach the text.
    #[test]
    fn a_webvtt_file_parses_through_the_same_reader() {
        let vtt = "WEBVTT\n\nNOTE made by hand\n\n01:02.500 --> 01:05.000 line:0 position:50%\nHi\n\n\
                   1:00:00.000 --> 1:00:01.000\nAn hour in\n";
        let cues = parse(vtt.as_bytes());
        assert_eq!(cues.len(), 2);
        assert_eq!((cues[0].start_ns, cues[0].end_ns), (62 * S + S / 2, 65 * S));
        assert_eq!(cues[0].text, "Hi");
        assert_eq!(cues[1].start_ns, 3600 * S);
    }

    #[test]
    fn styled_script_keeps_headers_overrides_and_overlapping_events() {
        let script = b"[Script Info]\nScriptType: v4.00+\n[V4+ Styles]\nStyle: Sign,Example\n[Events]\n\
            Dialogue: 0,0:00:01.00,0:00:03.00,Sign,,0,0,0,,{\\pos(300,100)}SIGN\n\
            Dialogue: 1,0:00:01.00,0:00:03.00,Default,,0,0,0,,{\\k20}Dialogue\n";
        for codec in ["ass", "SSA"] {
            let Content::Ass { source, .. } = decode(script.to_vec(), codec).unwrap();
            let super::super::ass::Content::Script { bytes, .. } = &source.content else { panic!() };
            assert_eq!(bytes.as_ref(), script);
        }
        assert!(parse(script).is_empty(), "the plain parser must not flatten a styled script");
        assert!(decode(b"1\n00:00:01,000 --> 00:00:03,000\nSIGN\n".to_vec(), "ass").is_err(),
            "a converted response must not silently discard styling");
    }

    /// Out-of-order files exist (merged fan subs); lookup is a binary search, so order is owed.
    /// A cue that ends before it starts, or says nothing, is dropped rather than drawn.
    #[test]
    fn cues_are_sorted_and_the_unusable_ones_dropped() {
        let srt = "2\n00:00:10,000 --> 00:00:11,000\nlater\n\n1\n00:00:01,000 --> 00:00:02,000\nsooner\n\n\
                   3\n00:00:05,000 --> 00:00:04,000\nbackwards\n\n4\n00:00:20,000 --> 00:00:21,000\n<i></i>\n";
        let cues = parse(srt.as_bytes());
        let texts: Vec<&str> = cues.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(texts, ["sooner", "later"]);
    }

    /// Garbage in, nothing out — an HTML error page or an image subtitle must not panic and must
    /// not produce cues, because "no cues" is what turns into the on-screen explanation.
    #[test]
    fn a_body_that_is_not_a_subtitle_yields_no_cues() {
        assert!(parse(b"<html><body>501 Not Implemented</body></html>").is_empty());
        assert!(parse(&[0xff, 0xfe, 0x00, 0x01, 0x02]).is_empty());
        assert!(parse(b"").is_empty());
        assert!(parse(b"1\n99:99:99,999 --> nonsense\ntext\n").is_empty());
    }

    /// The lookup is what a SEEK depends on: any position, in any order, answers from the whole
    /// file — the property the windowed embedded store cannot give a sidecar.
    #[test]
    fn a_position_finds_its_cue_wherever_the_playhead_came_from() {
        let cues = parse(
            b"1\n00:00:01,000 --> 00:00:03,000\na\n\n2\n00:00:02,000 --> 00:00:04,000\nb\n\n\
              3\n00:10:00,000 --> 00:10:02,000\nc\n",
        );
        let at = |ns: i64| cue_at(&cues, ns).map(|c| c.text.as_str());
        assert_eq!(at(0), None);
        assert_eq!(at(S + S / 2), Some("a"));
        assert_eq!(at(2 * S + S / 2), Some("b"), "where two overlap, the newer one wins");
        assert_eq!(at(3 * S + S / 2), Some("b"));
        assert_eq!(at(5 * S), None, "a gap is silence");
        assert_eq!(at(601 * S), Some("c"));
        assert_eq!(at(S + S / 2), Some("a"), "…and back again after a backward seek");
        assert_eq!(at(3 * S), Some("b"), "an end time is exclusive");
    }

    #[test]
    fn timestamps_accept_both_separators_and_refuse_nonsense() {
        assert_eq!(timestamp("00:00:01,000"), Some(S));
        assert_eq!(timestamp("00:01.5"), Some(S + S / 2));
        assert_eq!(timestamp("1:02:03.250"), Some(3723 * S + S / 4));
        assert_eq!(timestamp("12"), None, "a bare counter line is not a time");
        assert_eq!(timestamp("a:b:c"), None);
        assert_eq!(timestamp("1:2:3:4"), None);
        assert_eq!(timestamp("-1:00:00,000"), None);
    }

    /// Issue #266 I6: the route withholds the audio enhancement exactly when this restore would
    /// put a sidecar on screen, so the two must read ONE predicate
    /// (`metadata::server_selected_sidecar`). Graded against every shape the predicate splits on:
    /// a drawable selected sidecar is restored and is the shared answer; an unselected one, a
    /// keyless one, a bitmap one and a selected EMBEDDED track are all nothing to both.
    #[test]
    fn restore_uses_shared_server_selected_sidecar() {
        let _guard = nj_base::testlock::serial();
        let sidecar = |id: i64, codec: &str, key: &str, selected: bool, external: bool| crate::metadata::Stream {
            id,
            codec: codec.into(),
            key: key.into(),
            selected,
            external,
            ..Default::default()
        };
        let cases: [(Vec<crate::metadata::Stream>, Option<i64>); 5] = [
            (vec![sidecar(1, "srt", "/library/streams/1", false, true), sidecar(2, "srt", "/library/streams/2", true, true)], Some(2)),
            (vec![sidecar(3, "srt", "/library/streams/3", false, true)], None),
            (vec![sidecar(4, "srt", "", true, true)], None),
            (vec![sidecar(5, "pgs", "/library/streams/5", true, true)], None),
            (vec![sidecar(6, "srt", "", true, false)], None),
        ];
        for (subs, want) in cases {
            let ids: Vec<i64> = subs.iter().map(|s| s.id).collect();
            let item = crate::metadata::PlayingItem::with_subs(subs);
            assert_eq!(crate::metadata::server_selected_sidecar(&item).map(|s| s.id), want, "{ids:?}");
            let mut store = crate::stores::metadata::MetadataStore::default();
            assert!(store.run(crate::stores::metadata::MetadataCmd::InstallPlaying(Some(item))));
            assert_eq!(restore_server_selection(crate::catalog::ServerId::UNSET, store.view()), want, "{ids:?}");
            finish_download();
            deselect();
        }
    }
}
