//! Subtitle cue source for URI plays: which track the app can transport to its own
//! renderer, and (for the textual path) lightweight parsers to test timing and text.
//!
//! In a URI play the television's pipeline decodes the video, so the app's subtitle
//! renderer — which already exists and is not rewritten here — cannot ride the
//! buffer-feed demuxer any more. It needs two things instead:
//!
//! * **the selected track's content**, planned by [`plan`]: a server URL the app
//!   fetches (the existing `/Videos/{id}/{mediaSourceId}/Subtitles/{index}/0/Stream.{fmt}`
//!   endpoint, the same shape `jf::convert::stream` builds for sidecars and
//!   `jf::api::sidecar_subtitle` fetches), or the bitmap path for image subtitles; and
//! * **the playback time**, which the renderer takes from `UriClock` (service
//!   `currentTime` interpolated with the monotonic clock, re-anchored after a seek)
//!   in another lane's module. The ASS renderer keeps its current interface; only
//!   the source of the playhead changes.
//!
//! This module is pure: no network, no clock, no I/O. [`plan`] decides over the
//! minimal [`JfStream`] view below (the same seam style as the audio lane's
//! `ContainerTrack`); the session adapts `jf::models::MediaStream` rows into it
//! next to `uri/mod.rs`, so this file names no `jf` type and touches no `jf` file.
//! Fetching the planned URL stays with the session, through the existing client
//! helpers; a fetch the server refuses there is the session's `ServerRefused`,
//! exactly as a planned refusal here is.
//!
//! ## Transport rules ([`plan`])
//!
//! * Text tracks are asked of the server in the format the renderer draws best:
//!   ASS/SSA sources as `Stream.ass` (libass keeps the authored styling), every
//!   other text source (subrip/srt/webvtt and any codec the server itself marks
//!   text) as `Stream.srt` — the same preference `jf::api::sidecar_subtitle`
//!   applies to sidecars. A server delivery URL already on this server wins over a
//!   constructed path, with its extension rewritten to the chosen format and its
//!   query (the `api_key` the server appends) dropped, mirroring
//!   `jf::playback::subtitle_delivery`: the fetch carries the request header.
//! * A remote delivery URL (the source's own file, not a server path) cannot be
//!   fetched that way: [`CueError::ExternalUnavailable`].
//! * Image tracks (PGS/VobSub/DVB) plan onto the bitmap path
//!   ([`CueSource::Bitmap`]) with the same endpoint shape and the track's
//!   native bitmap format; the existing bitmap renderer/decoder consumes them
//!   over the video plane as it does on the feed.
//! * The server's own verdict for this play is honoured before any URL is built:
//!   `Drop` and `Encode` (burned — a URI play shows the original file, so no burn
//!   exists to draw) are [`CueError::ServerRefused`]; `Hls` is
//!   [`CueError::FormatUnsupported`]. TTML is unsupported outright: it is the
//!   format the feed path already refuses to draw (`jf::playback` tests), and this
//!   lane does not ask the server to convert it behind the renderer's back.
//! * **The server endpoint is the primary source for every track, embedded
//!   ones included** (plan v2 §7): a local demux of the media file is *not* the
//!   transport — "only the subtitle track" is still a full-file read for the
//!   whole duration (containers are not indexed per track), doubling egress and
//!   server load on a second credentialled connection. The Jellyfin 12 route
//!   exists in the repo's OpenAPI (`GET /Videos/{itemId}/{mediaSourceId}/
//!   Subtitles/{index}/…/Stream.{format}`, "Gets subtitles in a specified
//!   format") and the existing sidecar fetch (`jf::api::sidecar_subtitle`)
//!   already rides it; that the server
//!   answers it for an *embedded* stream's `Index`, and converts to the format
//!   asked for (ASS for an embedded ASS track, the native bitmap format for
//!   embedded PGS/VobSub), is **to be measured on a live server, not assumed**
//!   here. If the server itself states it cannot serve the track externally
//!   (`supports_external_stream` false, no usable delivery URL), the primary
//!   plan refuses with [`CueError::ServerRefused`] — for bitmap tracks too:
//!   no hoped-for `Stream.pgs` from a server that just declined to extract
//!   that track.
//! * The local demux survives only as a **last resort behind an explicit flag**
//!   ([`PlanOptions::allow_local_demux`], see [`plan_with_options`]): it hands
//!   the session the media file's own URL ([`CueSource::LocalDemux`]) at the
//!   documented cost of reading the whole file for the play's duration. The
//!   flag defaults off and [`plan`] never takes it.
//! * Cues are tagged by the **Jellyfin `Index`** ([`SubtitlePlan::stream_index`],
//!   copied from `JfStream::index`): that is the identity the rest of the app
//!   and the TV service use. A demux ordinal (a local demuxer's own numbering)
//!   never appears in this module; translating an index for the last-resort
//!   demux is the session's job.
//! * No selection (`SubtitleSelection::Off`), a selected index that is absent or
//!   is not a subtitle stream, and unusable item/source ids are all
//!   `ExternalUnavailable`. There is deliberately no "Ok, no subtitles" plan: the
//!   session calls [`plan`] only when a subtitle is on, and an `Err` here is the
//!   plan's instruction to hand the play to the feed path rather than play it
//!   silently without the subtitle the viewer asked for (plan, "Subtitles").
//!
//! ## The textual path ([`parse_srt`], [`parse_ass_dialogue`], [`cues_at`])
//!
//! These are deliberately lightweight: enough to test cue timing/text and to draw
//! plain text if libass is ever unavailable. They do not replace libass in the
//! renderer — no styling, positioning, fonts or animation survives them (ASS
//! override blocks are dropped, `\N` becomes a newline). The ASS path reads
//! `UriClock` directly; [`cues_at`] serves the textual and bitmap paths, where
//! the renderer asks "what is due at this playhead" ("due" is start-inclusive,
//! end-exclusive, overlaps included).
//!
//! There is deliberately **no cue-rebasing helper**: cue times are absolute
//! media-timeline values and the sampled clock is absolute too, so shifting
//! cues by a seek delta would apply the seek twice. Re-anchoring after a seek
//! belongs to the clock (its epochs, below), not to cue data.
//!
//! **Clock contract (plan v2 §7, v3 §2).** Nothing here assumes a continuous
//! clock. `UriClock` (another lane) *samples* the service `currentTime` and
//! interpolates between samples only up to its staleness ceiling (~2 s in
//! v3, after which it freezes and logs — never free-runs), freezes on pause,
//! buffering and seek, and re-anchors through epochs: on seek every sample
//! received before the attributed `seekDone` is discarded and the floor
//! resets there; when the anchor/epoch moves, the already-rendered frame is
//! invalidated and the next poll draws at the new instant. (Reporting to
//! Jellyfin uses the last *confirmed* sample, never the interpolated one —
//! that distinction is the clock lane's; the renderer polls playhead samples.)
//! [`cues_at`] takes one such sampled instant and answers for that instant
//! alone — a jump between two polls (a seek landing) is just two independent
//! answers, never an interpolation across the jump. That is why there is no
//! clock type in this module: the sampled `u64` is the whole interface.
//!
//! Integration note: `player/uri/mod.rs` (this lane) declares this module; the
//! module-level `allow(dead_code)` covers the staged interval before the URI
//! session consumes `plan` — drop it then.

#![allow(dead_code)] // staged pure module: the URI session lands in another lane; tests exercise it now

/// One media stream as the URI subtitle planner needs it — the fields of
/// `jf::models::MediaStream` this lane reads, nothing more. The session builds
/// these from the PlaybackInfo answer's streams for the chosen media source.
///
/// `item_id`/`media_source_id` repeat on every stream of the source because
/// [`plan`]'s agreed signature takes only the streams and the selection; the
/// adapter copies the same pair onto each row.
#[derive(Clone, Default, PartialEq, Eq)] // no derived Debug: `delivery_url` can carry `api_key` (see `redacted_url`)
pub struct JfStream {
    /// The Jellyfin stream index (`MediaStream.Index`) — what the server's
    /// subtitle endpoint, the app's track identity and the TV service all
    /// name. It is *not* a demux ordinal (plan v2 §7): a local demuxer numbers
    /// streams in its own order, and that numbering must never leak into cue
    /// identity.
    pub index: i64,
    /// The server's kind spelling: `"Video" | "Audio" | "Subtitle" | …`.
    /// [`plan`] only ever selects `"Subtitle"` rows.
    pub kind: String,
    /// The server's codec spelling: `"ass"`, `"ssa"`, `"subrip"`, `"webvtt"`,
    /// `"pgssub"`, `"dvdsub"`, `"dvbsub"`, `"ttml"`, …
    pub codec: String,
    /// Language tag as stated (`"eng"`, …); empty when the server does not say.
    pub language: String,
    /// True for a sidecar file delivered beside the media, false for a stream
    /// embedded in the container.
    pub is_external: bool,
    /// The server's own verdict that the codec is text (`IsTextSubtitleStream`).
    /// A codec this lane does not name but the server marks text is asked of the
    /// server as SRT (see the module doc); a codec the server marks non-text and
    /// this lane does not name is unsupported.
    pub is_text: bool,
    /// Whether the server can deliver this stream as an external file
    /// (`SupportsExternalStream`) — the extraction route [`plan`] builds URLs for.
    pub supports_external_stream: bool,
    /// How a PlaybackInfo answer delivers this subtitle to the play it negotiated:
    /// `External | Embed | Encode | Hls | Drop`; `None` when the server states no
    /// method (an ordinary media-source record).
    pub delivery_method: Option<String>,
    /// With `External`: where the file is — a server path (possibly carrying the
    /// `api_key` query the server appends) or a remote source's own URL.
    pub delivery_url: Option<String>,
    /// The item this stream belongs to (Jellyfin GUID, dashed or not).
    pub item_id: String,
    /// The media source this stream belongs to (Jellyfin GUID, dashed or not).
    pub media_source_id: String,
}

/// The viewer's subtitle choice for a URI play, in container stream indexes
/// (the same identity the feed path's track selection uses).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubtitleSelection {
    /// No subtitle. [`plan`] answers [`CueError::ExternalUnavailable`] for this:
    /// there is no cue source to plan, and the session must not call [`plan`] at
    /// all when subtitles are off.
    Off,
    /// The subtitle stream with this container index.
    Stream(i64),
}

/// An image-subtitle format: no text form exists, so the cue source is the
/// existing bitmap path (the renderer's PGS/VobSub decoder over the video plane).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BitmapFormat {
    /// Blu-ray PGS (`pgssub`).
    Pgs,
    /// DVD VobSub (`dvdsub`).
    VobSub,
    /// DVB subtitle (`dvbsub`).
    Dvb,
}

impl BitmapFormat {
    /// The extension the subtitle endpoint is asked for, in the app's spelling
    /// (`jf::convert::codec`: `pgssub → pgs`, `dvdsub → vobsub`).
    fn extension(self) -> &'static str {
        match self {
            BitmapFormat::Pgs => "pgs",
            BitmapFormat::VobSub => "vobsub",
            BitmapFormat::Dvb => "dvbsub",
        }
    }
}

/// What a last-resort local demux ([`CueSource::LocalDemux`]) should look for
/// in the media file: a text track for the text/libass path, or a bitmap track
/// of a named format for the bitmap decoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DemuxKind {
    /// A text subtitle stream.
    Text,
    /// An image subtitle stream of this format.
    Bitmap(BitmapFormat),
}

/// Where the selected subtitle's content comes from, for the URI play's renderer.
#[derive(Clone, PartialEq, Eq)] // no derived Debug: `LocalDemux::url` carries the credential query (see `redacted_url`)
pub enum CueSource {
    /// Authored ASS (or an SSA source asked of the server as ASS): fetch `url`
    /// and feed it to the existing libass path, headers and fonts intact.
    Ass {
        /// Server path on the playback origin (`/Videos/…/Stream.ass`); the
        /// session resolves it against the origin and fetches it through the
        /// existing client (which carries the credential header).
        url: String,
    },
    /// Plain text asked of the server as SubRip: fetch `url`; draw it through
    /// the text path (`parse_srt` here covers its timing/text; the renderer's
    /// own text path keeps its synthesized styles).
    Srt {
        /// Server path on the playback origin (`/Videos/…/Stream.srt`).
        url: String,
    },
    /// An image subtitle: the bitmap path consumes `url`'s stream (demuxed for
    /// the existing decoder) and draws it over the video plane.
    Bitmap {
        /// Server path on the playback origin (`/Videos/…/Stream.{ext}`).
        url: String,
        /// Which decoder/canvas the bitmap path should expect.
        format: BitmapFormat,
    },
    /// Last resort only, behind [`PlanOptions::allow_local_demux`]: the media
    /// file itself, to be demuxed locally for this one subtitle stream.
    /// Demuxing "only" that track still reads the whole file for the play's
    /// duration (containers are not indexed per track) on a second
    /// credentialled connection — the documented cost of this variant, and
    /// the reason it is never the primary plan (plan v2 §7).
    LocalDemux {
        /// The direct-play file URL the session supplies (it carries the
        /// credential query, so it must never be logged — plan v2 §10). The
        /// session demuxes it with the bundled demuxer, reading no other
        /// track's cues into the renderer.
        url: String,
        /// The subtitle's **Jellyfin index** (the same value as
        /// [`SubtitlePlan::stream_index`]): the identity the app and the TV
        /// service use. The session translates it to the demuxer's own
        /// ordinal for the actual demux; the ordinal never replaces this tag.
        stream_index: i64,
        /// Text or bitmap, and which bitmap decoder/canvas to expect.
        kind: DemuxKind,
    },
}

/// The one explicit opt-in this module takes: whether [`plan_with_options`]
/// may fall back to a local demux of the media file when the server endpoint
/// cannot deliver the selected track. Off by default ([`plan`] is exactly
/// `plan_with_options` with `PlanOptions::default()`).
#[derive(Clone, Default, PartialEq, Eq)] // no derived Debug: `local_file_url` carries the credential query (see `redacted_url`)
pub struct PlanOptions {
    /// Allow the last-resort local demux ([`CueSource::LocalDemux`]). Cost
    /// when taken: a full-file read for the whole play on a second
    /// connection, i.e. doubled egress for the subtitle track (plan v2 §7).
    /// A session should set this only behind its own explicit setting/dev
    /// trigger, never by default.
    pub allow_local_demux: bool,
    /// The media file's direct-play URL (with its credential query), supplied
    /// by the session; required when `allow_local_demux` is set and the
    /// fallback is actually taken. An empty/`None` value with the flag on
    /// still plans nothing — the result stays
    /// [`CueError::ServerRefused`], never a guessed file URL. Never log
    /// this value (plan v2 §10).
    pub local_file_url: Option<String>,
}

/// The plan for one selected subtitle: its transportable source, and the stream
/// identity the renderer and the diagnostics keep naming.
#[derive(Clone, PartialEq, Eq)] // no derived Debug: the source can carry a credentialled URL (see `redacted_url`)
pub struct SubtitlePlan {
    /// The content source the session fetches/demuxes for the renderer.
    pub source: CueSource,
    /// Jellyfin `Index` of the selected subtitle stream — the identity the
    /// app and the TV service use (plan v2 §7), never a demux ordinal.
    pub stream_index: i64,
    /// Language tag as the server stated it; empty when it did not say.
    pub lang: String,
}

/// Why the selected subtitle cannot be transported to the URI renderer. Every
/// variant sends the play to the feed path (plan, "Subtitles": silent subtitle
/// loss is not acceptable); the variant says which refusal it was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CueError {
    /// There is no fetchable source here: no selection, no such subtitle
    /// stream, a remote (non-server) external file, or unusable ids.
    ExternalUnavailable,
    /// The track's format has no path to the renderer: a codec this lane does
    /// not draw (TTML, an unlisted non-text codec), an `Hls` delivery, or a
    /// delivery method spelling this lane does not know.
    FormatUnsupported,
    /// The server refused this delivery for this play: it answered `Drop`,
    /// `Encode` (burned server-side — a URI play of the original file has no
    /// burn to draw), or it states it cannot serve the selected track
    /// externally at all (`SupportsExternalStream` false with no usable
    /// delivery URL — for bitmap tracks too: no hoped-for `Stream.pgs`).
    /// The session hands off to the feed, which can negotiate the transcode
    /// instead.
    ServerRefused,
}

impl core::fmt::Display for CueError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            CueError::ExternalUnavailable => "subtitle external source unavailable",
            CueError::FormatUnsupported => "subtitle format unsupported",
            CueError::ServerRefused => "server refused subtitle delivery",
        })
    }
}

impl std::error::Error for CueError {}

/// One textual cue: the half-open interval `[start_ms, end_ms)` and its text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cue {
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
}

/// A URL safe to print: everything from the first `?`/`#` dropped (that is
/// where Jellyfin puts `api_key`/`ApiKey`) and any `user:pass@` userinfo cut
/// from the authority. Diagnostics log `Debug` output, and a credential in a
/// log line is a leak (plan v2 §10) — that is why the types carrying URLs
/// above have no derived `Debug` and print through this instead.
fn redacted_url(url: &str) -> String {
    let end = url.find(['?', '#']).unwrap_or(url.len());
    let head = &url[..end];
    if let Some((scheme, rest)) = head.split_once("://") {
        if let Some(at) = rest.find('@') {
            let slash = rest.find('/').unwrap_or(rest.len());
            if at < slash {
                return format!("{scheme}://{}", &rest[at + 1..]);
            }
        }
    }
    head.to_string()
}

impl core::fmt::Debug for JfStream {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("JfStream")
            .field("index", &self.index)
            .field("kind", &self.kind)
            .field("codec", &self.codec)
            .field("language", &self.language)
            .field("is_external", &self.is_external)
            .field("is_text", &self.is_text)
            .field("supports_external_stream", &self.supports_external_stream)
            .field("delivery_method", &self.delivery_method)
            .field(
                "delivery_url",
                &self.delivery_url.as_deref().map(redacted_url),
            )
            .field("item_id", &self.item_id)
            .field("media_source_id", &self.media_source_id)
            .finish()
    }
}

impl core::fmt::Debug for CueSource {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            CueSource::Ass { url } => f
                .debug_struct("Ass")
                .field("url", &redacted_url(url))
                .finish(),
            CueSource::Srt { url } => f
                .debug_struct("Srt")
                .field("url", &redacted_url(url))
                .finish(),
            CueSource::Bitmap { url, format } => f
                .debug_struct("Bitmap")
                .field("url", &redacted_url(url))
                .field("format", format)
                .finish(),
            CueSource::LocalDemux {
                url,
                stream_index,
                kind,
            } => f
                .debug_struct("LocalDemux")
                .field("url", &redacted_url(url))
                .field("stream_index", stream_index)
                .field("kind", kind)
                .finish(),
        }
    }
}

impl core::fmt::Debug for PlanOptions {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PlanOptions")
            .field("allow_local_demux", &self.allow_local_demux)
            .field(
                "local_file_url",
                &self.local_file_url.as_deref().map(redacted_url),
            )
            .finish()
    }
}

impl core::fmt::Debug for SubtitlePlan {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SubtitlePlan")
            .field("source", &self.source)
            .field("stream_index", &self.stream_index)
            .field("lang", &self.lang)
            .finish()
    }
}

/// How a subtitle codec classifies for transport. `TextAss`/`TextSrt` name the
/// format asked of the server, in the module doc's preference order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CodecClass {
    TextAss,
    TextSrt,
    Bitmap(BitmapFormat),
    Unsupported,
}

fn classify(codec: &str, is_text: bool) -> CodecClass {
    match codec.trim().to_ascii_lowercase().as_str() {
        "ass" | "ssa" => CodecClass::TextAss,
        "subrip" | "srt" | "webvtt" | "vtt" => CodecClass::TextSrt,
        "pgssub" | "hdmv_pgs_subtitle" | "pgs" => CodecClass::Bitmap(BitmapFormat::Pgs),
        "dvdsub" | "dvd_subtitle" | "vobsub" | "dvd" => CodecClass::Bitmap(BitmapFormat::VobSub),
        "dvbsub" | "dvb_subtitle" => CodecClass::Bitmap(BitmapFormat::Dvb),
        // TTML is a deliverable the feed path already refuses to draw; asking the
        // server to convert it to SRT behind the renderer's back is a negotiation
        // this lane does not invent.
        "ttml" | "dfxp" => CodecClass::Unsupported,
        // Anything else the server itself marks text, it can also convert to SRT
        // (`jf::api::sidecar_subtitle` asks every non-ASS sidecar as SubRip).
        _ if is_text => CodecClass::TextSrt,
        _ => CodecClass::Unsupported,
    }
}

/// The GUID segment the endpoint paths carry: lower-case hex, dashes dropped —
/// the same normalisation `jf::convert::stream` applies via `jf::ids::normalize`
/// (duplicated here so this module names no `jf` item; see the module doc).
fn guid_segment(guid: &str) -> String {
    guid.chars()
        .filter(|c| c.is_ascii_hexdigit())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// `/Videos/{itemId}/{mediaSourceId}/Subtitles/{index}/0/Stream.{fmt}` — the path
/// `jf::convert::stream` builds for a sidecar, with the real stream index and a
/// zero start position (the measured shape; the plan's `{index}` shorthand).
fn subtitle_path(item_id: &str, media_source_id: &str, index: i64, ext: &str) -> String {
    format!(
        "/Videos/{}/{}/Subtitles/{}/0/Stream.{ext}",
        guid_segment(item_id),
        guid_segment(media_source_id),
        index
    )
}

/// The URL [`plan`] hands the session for `stream` at extension `ext`:
/// the server's own on-server delivery URL when there is one (query dropped —
/// the fetch carries the credential header — and the extension rewritten to the
/// format being asked for), else the constructed endpoint path. A delivery URL
/// that is not on this server is a remote source's own file, which the session's
/// fetch cannot reach with the server's credential: `ExternalUnavailable`.
fn source_url(stream: &JfStream, ext: &str) -> Result<String, CueError> {
    if let Some(url) = stream.delivery_url.as_deref().filter(|u| !u.trim().is_empty()) {
        let no_query_end = url.find(['?', '#']).unwrap_or(url.len());
        let no_query = &url[..no_query_end];
        // An absolute on-server URL contributes only its path: the authority
        // is not trusted here (the session resolves against the playback
        // origin), and the query — the `api_key` — is dropped either way.
        let path = match no_query.split_once("://") {
            Some((_, rest)) => match rest.find('/') {
                Some(at) => &rest[at..],
                None => "",
            },
            None => no_query,
        };
        let on_server = path.starts_with("/Videos/") && path.contains("/Subtitles/");
        if on_server {
            if let Some((head, _)) = path.rsplit_once("/Stream.") {
                return Ok(format!("{head}/Stream.{ext}"));
            }
            if path.ends_with("/Stream") {
                return Ok(format!("{path}.{ext}"));
            }
            return Ok(path.to_string());
        }
        if stream.is_external
            || stream
                .delivery_method
                .as_deref()
                .is_some_and(|m| m.eq_ignore_ascii_case("external"))
        {
            return Err(CueError::ExternalUnavailable);
        }
        // An embedded stream carrying an off-server URL: fall through and build
        // the endpoint path from the ids instead of trusting that URL.
    }
    let ids_unusable = guid_segment(&stream.item_id).is_empty()
        || guid_segment(&stream.media_source_id).is_empty();
    if ids_unusable {
        return Err(CueError::ExternalUnavailable);
    }
    // The caller has already refused (or diverted behind the flag) tracks the
    // server cannot serve externally — for every codec class, bitmaps
    // included — so reaching here means the endpoint path is the plan.
    Ok(subtitle_path(&stream.item_id, &stream.media_source_id, stream.index, ext))
}

/// The last-resort local demux source, when (and only when) the explicit flag
/// is on and the session supplied a usable file URL. `None` means the caller
/// must refuse — with [`CueError::ServerRefused`], never a guessed file URL.
fn demux_fallback(options: &PlanOptions, stream: &JfStream, kind: DemuxKind) -> Option<CueSource> {
    if !options.allow_local_demux {
        return None;
    }
    let url = options
        .local_file_url
        .as_deref()
        .filter(|u| !u.trim().is_empty())?;
    Some(CueSource::LocalDemux {
        url: url.to_string(),
        stream_index: stream.index,
        kind,
    })
}

/// Decide whether the selected subtitle can be transported to the URI renderer,
/// and as what. Pure: the session fetches the planned [`CueSource`] URL through
/// the existing client; a refusal there is the session's to map (module doc).
///
/// This is [`plan_with_options`] with the local-demux last resort switched
/// off: the server endpoint is the only transport it ever plans. Any `Err`
/// means the play declines to the feed path — a URI play never starts without
/// the subtitle the viewer selected (plan, "Subtitles"; the tests pin this
/// for every refusal shape).
pub fn plan(streams: &[JfStream], selection: SubtitleSelection) -> Result<SubtitlePlan, CueError> {
    plan_with_options(streams, selection, &PlanOptions::default())
}

/// [`plan`] with explicit options — currently only the local-demux last
/// resort. When the server states it cannot serve the selected embedded
/// track externally (`supports_external_stream` false, no usable delivery
/// URL — checked for every codec class, bitmaps included), the primary plan
/// refuses with [`CueError::ServerRefused`]; only then, and only with
/// `options.allow_local_demux` set *and* a usable `options.local_file_url`,
/// does it become [`CueSource::LocalDemux`] instead (full-file-read cost,
/// see [`PlanOptions`]). Every other case plans identically to [`plan`].
pub fn plan_with_options(
    streams: &[JfStream],
    selection: SubtitleSelection,
    options: &PlanOptions,
) -> Result<SubtitlePlan, CueError> {
    let selected = match selection {
        SubtitleSelection::Off => return Err(CueError::ExternalUnavailable),
        SubtitleSelection::Stream(index) => index,
    };
    let stream = streams
        .iter()
        .find(|s| s.index == selected && s.kind.eq_ignore_ascii_case("subtitle"))
        .ok_or(CueError::ExternalUnavailable)?;

    // The server's verdict for this play comes first: Drop/Encode are refusals
    // (a burn does not exist on an original-file URI play), Hls is a playlist,
    // not a cue file, and a spelling this lane does not know stays unsupported
    // rather than guessed at.
    let method = stream
        .delivery_method
        .as_deref()
        .map(|m| m.trim().to_ascii_lowercase());
    match method.as_deref() {
        None | Some("") | Some("external") | Some("embed") => {}
        Some("drop") | Some("encode") => return Err(CueError::ServerRefused),
        // `hls` (a playlist, not a cue file) and every unlisted spelling.
        Some(_) => return Err(CueError::FormatUnsupported),
    }

    let lang = stream.language.trim().to_string();
    let plan_with = |source: CueSource| SubtitlePlan {
        source,
        stream_index: stream.index,
        lang: lang.clone(),
    };

    // The server's own statement that it cannot serve this track externally
    // gates EVERY class, bitmaps included: without it, an embedded PGS would
    // be planned to a `Stream.pgs` the server just refused to produce. A
    // sidecar is already external, and a usable delivery URL is the server
    // serving the track, so neither is gated. The local demux behind the
    // explicit flag is the only way past this gate.
    let has_delivery = stream
        .delivery_url
        .as_deref()
        .is_some_and(|u| !u.trim().is_empty());
    let server_cannot_serve =
        !stream.is_external && !stream.supports_external_stream && !has_delivery;

    match classify(&stream.codec, stream.is_text) {
        CodecClass::Unsupported => Err(CueError::FormatUnsupported),
        CodecClass::TextAss | CodecClass::TextSrt => {
            if server_cannot_serve {
                return match demux_fallback(options, stream, DemuxKind::Text) {
                    Some(source) => Ok(plan_with(source)),
                    None => Err(CueError::ServerRefused),
                };
            }
            let is_ass = matches!(classify(&stream.codec, stream.is_text), CodecClass::TextAss);
            let ext = if is_ass { "ass" } else { "srt" };
            let url = source_url(stream, ext)?;
            Ok(plan_with(if is_ass {
                CueSource::Ass { url }
            } else {
                CueSource::Srt { url }
            }))
        }
        CodecClass::Bitmap(format) => {
            if server_cannot_serve {
                return match demux_fallback(options, stream, DemuxKind::Bitmap(format)) {
                    Some(source) => Ok(plan_with(source)),
                    None => Err(CueError::ServerRefused),
                };
            }
            let url = source_url(stream, format.extension())?;
            Ok(plan_with(CueSource::Bitmap { url, format }))
        }
    }
}

/// Fold CRLF and CR-only line endings to LF. `str::lines` splits on LF and
/// CRLF but not on a lone CR (classic-Mac SRT/ASS exports), which would
/// otherwise read as one giant line; CRLF must fold first or it would become
/// two LFs (a spurious blank line).
fn normalize_newlines(input: &str) -> String {
    input.replace("\r\n", "\n").replace('\r', "\n")
}

/// Parse SRT text into cues, in file order. A leading BOM is tolerated, CRLF,
/// LF and CR-only line endings are all line-split (see `normalize_newlines`),
/// blank lines separate blocks, and a block's cue is its
/// `-->` timing line plus the text lines under it (joined with `\n`). Blocks
/// without a parseable timing line, with `end <= start`, or with no text are
/// skipped. Times accept `HH:MM:SS,mmm` and `MM:SS,mmm`; the fraction is read
/// as a decimal fraction of a second (`",5"` is 500 ms). Tags in the text are
/// kept verbatim — stripping them is the drawing path's business, not the
/// parser's.
pub fn parse_srt(input: &str) -> Vec<Cue> {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    let normalized = normalize_newlines(input);
    let input = normalized.as_str();
    let mut cues = Vec::new();
    let mut block: Vec<&str> = Vec::new();
    for line in input.lines() {
        if line.trim().is_empty() {
            if let Some(cue) = parse_srt_block(&block) {
                cues.push(cue);
            }
            block.clear();
        } else {
            block.push(line);
        }
    }
    if let Some(cue) = parse_srt_block(&block) {
        cues.push(cue);
    }
    cues
}

fn parse_srt_block(lines: &[&str]) -> Option<Cue> {
    let at = lines.iter().position(|l| l.contains("-->"))?;
    let timing = lines[at].trim();
    let (a, b) = timing.split_once("-->")?;
    let start_ms = hms_to_ms(a.trim())?;
    let end_token = b.trim().split_whitespace().next()?;
    let end_ms = hms_to_ms(end_token)?;
    if end_ms <= start_ms {
        return None;
    }
    let text = lines[at + 1..]
        .iter()
        .map(|l| l.trim_end())
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string();
    if text.is_empty() {
        return None;
    }
    Some(Cue {
        start_ms,
        end_ms,
        text,
    })
}

/// Parse the `Dialogue:` events of an ASS/SSA script into cues, in file order.
/// Only the timing and the plain text survive: override blocks (`{...}`) are
/// dropped and `\N`/`\n` become newlines. Event columns are located by name
/// from the `Format:` line when one is present (it may reorder columns), and
/// the standard ASS order otherwise; the text column absorbs the rest of the
/// line, so commas inside the spoken line are kept. Events with unparseable
/// times, `end <= start`, or no surviving text are skipped. Times are
/// `H:MM:SS.cc` (centiseconds, read as a decimal fraction: `0:00:01.5` is
/// 1500 ms, `0:00:01.05` is 1050 ms).
pub fn parse_ass_dialogue(input: &str) -> Vec<Cue> {
    let normalized = normalize_newlines(input);
    let input = normalized.as_str();
    // The standard ASS event order, used until a `Format:` line says otherwise.
    let mut columns: Vec<String> = [
        "layer", "start", "end", "style", "name", "marginl", "marginr", "marginv", "effect",
        "text",
    ]
    .iter()
    .map(|c| c.to_string())
    .collect();
    let mut cues = Vec::new();
    for line in input.lines() {
        let trimmed = line.trim_start();
        if let Some(fmt) = trimmed.strip_prefix("Format:") {
            let cols: Vec<String> = fmt
                .split(',')
                .map(|c| c.trim().to_ascii_lowercase())
                .collect();
            if cols.iter().any(|c| c == "text") {
                columns = cols;
            }
            continue;
        }
        let Some(rest) = trimmed.strip_prefix("Dialogue:") else {
            continue;
        };
        let pos = |name: &str| columns.iter().position(|c| c == name);
        let (Some(start_at), Some(end_at), Some(text_at)) =
            (pos("start"), pos("end"), pos("text"))
        else {
            continue;
        };
        if start_at >= text_at || end_at >= text_at {
            continue;
        }
        // Split only up to the text column: everything from there on (commas
        // included) is the spoken line.
        let fields: Vec<&str> = rest.splitn(text_at + 1, ',').collect();
        if fields.len() <= text_at {
            continue;
        }
        let (Some(start_ms), Some(end_ms)) =
            (hms_to_ms(fields[start_at]), hms_to_ms(fields[end_at]))
        else {
            continue;
        };
        if end_ms <= start_ms {
            continue;
        }
        let text = ass_plain_text(fields[text_at]);
        if text.is_empty() {
            continue;
        }
        cues.push(Cue {
            start_ms,
            end_ms,
            text,
        });
    }
    cues
}

/// ASS event text with its drawing directives removed: `{...}` override blocks
/// dropped, `\N`/`\n` as newlines, surrounding whitespace trimmed.
fn ass_plain_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        match c {
            '{' => {
                // Skip the override block (an unclosed one runs to end of text).
                for c in chars.by_ref() {
                    if c == '}' {
                        break;
                    }
                }
            }
            '\\' => match chars.next() {
                Some('N') | Some('n') => out.push('\n'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            },
            _ => out.push(c),
        }
    }
    out.trim().to_string()
}

/// `H:MM:SS.frac` / `MM:SS.frac` → milliseconds. The fraction is a decimal
/// fraction of a second (ASS centiseconds `"50"` → 500 ms; SRT `",250"` →
/// 250 ms), padded right and truncated to three digits. `None` on any
/// malformed field or overflow.
fn hms_to_ms(s: &str) -> Option<u64> {
    let s = s.trim();
    let parts: Vec<&str> = s.split(':').collect();
    let (hours, minutes, sec) = match parts.len() {
        2 => (0u64, parts[0], parts[1]),
        3 => (parts[0].parse().ok()?, parts[1], parts[2]),
        _ => return None,
    };
    let minutes: u64 = minutes.parse().ok()?;
    let sec_norm = sec.replace(',', ".");
    let (secs, frac) = match sec_norm.split_once('.') {
        Some((a, b)) => (a, b),
        None => (sec_norm.as_str(), ""),
    };
    let secs: u64 = secs.parse().ok()?;
    if !frac.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let mut ms_str = String::with_capacity(3);
    ms_str.push_str(&frac[..frac.len().min(3)]);
    while ms_str.len() < 3 {
        ms_str.push('0');
    }
    let frac_ms: u64 = ms_str.parse().ok()?;
    hours
        .checked_mul(3_600_000)?
        .checked_add(minutes.checked_mul(60_000)?)?
        .checked_add(secs.checked_mul(1_000)?)?
        .checked_add(frac_ms)
}

/// The cues due at the sampled instant `t_ms`, in slice order, overlaps
/// included: a cue is due when `start_ms <= t_ms < end_ms` (start inclusive,
/// end exclusive).
///
/// `t_ms` is a *sampled* playhead — interpolated from `currentTime` with a
/// ceiling, frozen on pause/buffering/seek, re-anchored after a seek (see the
/// module doc's clock contract) — not a continuous clock reading. This
/// function assumes no continuity between polls: after a seek lands, the
/// caller discards the frame rendered at the old anchor and simply asks
/// again at the new sample.
pub fn cues_at<'a>(cues: &'a [Cue], t_ms: u64) -> impl Iterator<Item = &'a Cue> {
    cues.iter()
        .filter(move |c| c.start_ms <= t_ms && t_ms < c.end_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ITEM: &str = "0123456789abcdef0123456789abcdef";
    const SOURCE: &str = "fedcba9876543210fedcba9876543210";

    /// A subtitle stream of the chosen item/source: embedded, text-or-not by
    /// codec, externals supported, no delivery stated — the ordinary
    /// media-source record. Tests mutate the fields they exercise.
    fn stream(index: i64, codec: &str) -> JfStream {
        let is_text = matches!(
            codec,
            "ass" | "ssa" | "subrip" | "srt" | "webvtt" | "vtt" | "mov_text" | "ttml"
        );
        JfStream {
            index,
            kind: "Subtitle".into(),
            codec: codec.into(),
            language: "eng".into(),
            is_external: false,
            is_text,
            supports_external_stream: true,
            delivery_method: None,
            delivery_url: None,
            item_id: ITEM.into(),
            media_source_id: SOURCE.into(),
        }
    }

    #[test]
    fn embedded_ass_plans_to_ass_endpoint() {
        let streams = vec![stream(4, "ass")];
        let p = plan(&streams, SubtitleSelection::Stream(4)).unwrap();
        assert_eq!(p.stream_index, 4);
        assert_eq!(p.lang, "eng");
        assert_eq!(
            p.source,
            CueSource::Ass {
                url: format!("/Videos/{ITEM}/{SOURCE}/Subtitles/4/0/Stream.ass")
            }
        );
    }

    #[test]
    fn embedded_ssa_is_asked_as_ass() {
        let streams = vec![stream(2, "ssa")];
        let p = plan(&streams, SubtitleSelection::Stream(2)).unwrap();
        assert!(matches!(p.source, CueSource::Ass { .. }), "{:?}", p.source);
    }

    #[test]
    fn embedded_srt_plans_to_srt_not_ass() {
        // The ASS preference applies only where the source is ASS/SSA; a subrip
        // source is asked as SRT, as sidecars are.
        let streams = vec![stream(3, "subrip")];
        let p = plan(&streams, SubtitleSelection::Stream(3)).unwrap();
        assert_eq!(
            p.source,
            CueSource::Srt {
                url: format!("/Videos/{ITEM}/{SOURCE}/Subtitles/3/0/Stream.srt")
            }
        );
    }

    #[test]
    fn embedded_pgs_plans_to_bitmap_path() {
        let streams = vec![stream(5, "pgssub")];
        let p = plan(&streams, SubtitleSelection::Stream(5)).unwrap();
        assert_eq!(
            p.source,
            CueSource::Bitmap {
                url: format!("/Videos/{ITEM}/{SOURCE}/Subtitles/5/0/Stream.pgs"),
                format: BitmapFormat::Pgs,
            }
        );
    }

    #[test]
    fn embedded_dvdsub_plans_to_vobsub_bitmap() {
        let streams = vec![stream(6, "dvdsub")];
        let p = plan(&streams, SubtitleSelection::Stream(6)).unwrap();
        assert_eq!(
            p.source,
            CueSource::Bitmap {
                url: format!("/Videos/{ITEM}/{SOURCE}/Subtitles/6/0/Stream.vobsub"),
                format: BitmapFormat::VobSub,
            }
        );
    }

    #[test]
    fn sidecar_srt_uses_delivery_url_without_query() {
        let mut s = stream(2, "subrip");
        s.is_external = true;
        s.delivery_method = Some("External".into());
        s.delivery_url = Some(format!(
            "/Videos/{ITEM}/{SOURCE}/Subtitles/2/0/Stream.srt?api_key=tok"
        ));
        let p = plan(&[s], SubtitleSelection::Stream(2)).unwrap();
        assert_eq!(
            p.source,
            CueSource::Srt {
                url: format!("/Videos/{ITEM}/{SOURCE}/Subtitles/2/0/Stream.srt")
            }
        );
    }

    #[test]
    fn sidecar_without_delivery_url_builds_path_from_ids() {
        let mut s = stream(7, "srt");
        s.is_external = true;
        // Dashed spellings normalise to the undashed endpoint segments.
        s.item_id = "01234567-89ab-cdef-0123-456789abcdef".into();
        let p = plan(&[s], SubtitleSelection::Stream(7)).unwrap();
        assert_eq!(
            p.source,
            CueSource::Srt {
                url: format!("/Videos/{ITEM}/{SOURCE}/Subtitles/7/0/Stream.srt")
            }
        );
    }

    #[test]
    fn no_selection_is_unavailable() {
        let streams = vec![stream(1, "ass")];
        assert_eq!(
            plan(&streams, SubtitleSelection::Off),
            Err(CueError::ExternalUnavailable)
        );
    }

    #[test]
    fn absent_or_non_subtitle_selection_is_unavailable() {
        let mut audio = stream(1, "ac3");
        audio.kind = "Audio".into();
        let streams = vec![audio, stream(2, "ass")];
        assert_eq!(
            plan(&streams, SubtitleSelection::Stream(9)),
            Err(CueError::ExternalUnavailable),
            "an index no stream carries"
        );
        assert_eq!(
            plan(&streams, SubtitleSelection::Stream(1)),
            Err(CueError::ExternalUnavailable),
            "an index that names the audio stream"
        );
        assert_eq!(
            plan(&streams, SubtitleSelection::Stream(-1)),
            Err(CueError::ExternalUnavailable),
            "a negative index (Jellyfin's -1 = off sentinel) selects nothing"
        );
    }

    #[test]
    fn server_drop_is_refused() {
        let mut s = stream(2, "ass");
        s.delivery_method = Some("Drop".into());
        assert_eq!(
            plan(&[s], SubtitleSelection::Stream(2)),
            Err(CueError::ServerRefused)
        );
    }

    #[test]
    fn server_encode_burn_is_refused() {
        // A burn exists only inside a server transcode; the URI play shows the
        // original file, so the session must hand off to the feed instead.
        let mut s = stream(2, "ass");
        s.delivery_method = Some("Encode".into());
        assert_eq!(
            plan(&[s], SubtitleSelection::Stream(2)),
            Err(CueError::ServerRefused)
        );
    }

    #[test]
    fn unsupported_format_is_format_unsupported() {
        let streams = vec![stream(2, "ttml")];
        assert_eq!(
            plan(&streams, SubtitleSelection::Stream(2)),
            Err(CueError::FormatUnsupported)
        );
        let mut unknown = stream(3, "tx3g");
        unknown.is_text = false;
        assert_eq!(
            plan(&[unknown], SubtitleSelection::Stream(3)),
            Err(CueError::FormatUnsupported),
            "an unlisted codec the server does not mark text"
        );
    }

    #[test]
    fn embedded_text_without_external_support_is_server_refused() {
        let mut s = stream(2, "ass");
        s.supports_external_stream = false;
        assert_eq!(
            plan(&[s], SubtitleSelection::Stream(2)),
            Err(CueError::ServerRefused)
        );
    }

    #[test]
    fn embedded_bitmap_without_external_support_is_server_refused() {
        // The gate is not text-only: a server that cannot extract this PGS
        // track must not be planned to a hoped-for `Stream.pgs` either.
        let mut s = stream(5, "pgssub");
        s.supports_external_stream = false;
        assert_eq!(
            plan(&[s.clone()], SubtitleSelection::Stream(5)),
            Err(CueError::ServerRefused)
        );
        // Behind the explicit flag the same track plans the last-resort demux.
        let opts = PlanOptions {
            allow_local_demux: true,
            local_file_url: Some("/Videos/x/stream.mkv".into()),
        };
        let p = plan_with_options(&[s], SubtitleSelection::Stream(5), &opts).unwrap();
        assert_eq!(
            p.source,
            CueSource::LocalDemux {
                url: "/Videos/x/stream.mkv".into(),
                stream_index: 5,
                kind: DemuxKind::Bitmap(BitmapFormat::Pgs),
            }
        );
    }

    #[test]
    fn local_demux_is_last_resort_behind_explicit_flag() {
        // Plan v2 §7: the server endpoint is primary, embedded included; the
        // local demux exists only behind the flag, at full-file-read cost,
        // and its cues stay tagged by the Jellyfin Index, not a demux ordinal.
        let mut s = stream(8, "ass");
        s.supports_external_stream = false;
        let streams = vec![s];
        assert_eq!(
            plan(&streams, SubtitleSelection::Stream(8)),
            Err(CueError::ServerRefused),
            "the default plan never demuxes locally; the server refused the track"
        );
        let flag_no_url = PlanOptions {
            allow_local_demux: true,
            local_file_url: None,
        };
        assert_eq!(
            plan_with_options(&streams, SubtitleSelection::Stream(8), &flag_no_url),
            Err(CueError::ServerRefused),
            "flag on but no session file URL: still a decline, never a guessed URL"
        );
        let file_url = format!("/Videos/{ITEM}/{SOURCE}/stream.mkv");
        let opts = PlanOptions {
            allow_local_demux: true,
            local_file_url: Some(file_url.clone()),
        };
        let p = plan_with_options(&streams, SubtitleSelection::Stream(8), &opts).unwrap();
        assert_eq!(p.stream_index, 8, "tagged by the Jellyfin Index");
        assert_eq!(
            p.source,
            CueSource::LocalDemux {
                url: file_url,
                stream_index: 8,
                kind: DemuxKind::Text,
            }
        );
    }

    #[test]
    fn unobtainable_selection_declines_to_feed_not_silent_loss() {
        // Plan, "Subtitles" + v2 §7: a selected subtitle we cannot obtain
        // declines the play to the feed path. There is no Ok shape without a
        // cue source, so `plan` must refuse every unobtainable selection —
        // the session's decline is driven by exactly this Err.
        let mut drop = stream(1, "ass");
        drop.delivery_method = Some("Drop".into());
        let mut burn = stream(2, "ass");
        burn.delivery_method = Some("Encode".into());
        let mut no_ext = stream(3, "ass");
        no_ext.supports_external_stream = false;
        let cases: Vec<(Vec<JfStream>, SubtitleSelection)> = vec![
            (vec![drop], SubtitleSelection::Stream(1)),
            (vec![burn], SubtitleSelection::Stream(2)),
            (vec![no_ext], SubtitleSelection::Stream(3)),
            (vec![stream(4, "ttml")], SubtitleSelection::Stream(4)),
            (vec![stream(5, "ass")], SubtitleSelection::Off),
            (vec![stream(5, "ass")], SubtitleSelection::Stream(99)),
        ];
        for (streams, selection) in cases {
            assert!(
                plan(&streams, selection).is_err(),
                "selection {selection:?} must decline to feed, not start without subtitles"
            );
        }
    }

    #[test]
    fn remote_delivery_url_is_unavailable() {
        let mut s = stream(2, "srt");
        s.is_external = true;
        s.delivery_method = Some("External".into());
        s.delivery_url = Some("https://cdn.example.com/subs/movie.srt".into());
        assert_eq!(
            plan(&[s], SubtitleSelection::Stream(2)),
            Err(CueError::ExternalUnavailable)
        );
    }

    #[test]
    fn srt_overlapping_cues_and_milliseconds() {
        let srt = "\u{feff}1\r\n00:00:01,250 --> 00:00:03,500\r\nHello\r\nworld\r\n\r\n\
                   2\r\n00:00:03,000 --> 00:00:04,750\r\nOverlap line\r\n\r\n\
                   3\r\n00:00:05,000 --> 00:00:04,000\r\nBackwards, skipped\r\n";
        let cues = parse_srt(srt);
        assert_eq!(cues.len(), 2, "{cues:?}");
        assert_eq!((cues[0].start_ms, cues[0].end_ms), (1250, 3500));
        assert_eq!(cues[0].text, "Hello\nworld");
        assert_eq!((cues[1].start_ms, cues[1].end_ms), (3000, 4750));
        assert_eq!(cues[1].text, "Overlap line");
    }

    #[test]
    fn srt_skips_block_without_timing() {
        let srt = "a stray preamble\n\n1\n00:01.000 --> 00:02.000\nShort form\n";
        let cues = parse_srt(srt);
        assert_eq!(cues.len(), 1, "{cues:?}");
        assert_eq!((cues[0].start_ms, cues[0].end_ms), (1000, 2000));
    }

    #[test]
    fn ass_dialogue_keeps_commas_in_text_and_strips_overrides() {
        let ass = "[Events]\n\
                   Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
                   Dialogue: 0,0:00:01.00,0:00:03.50,Default,,0,0,0,,{\\an8}Hello, world, again\\Nsecond line\n\
                   Comment: 0,0:00:09.00,0:00:10.00,Default,,0,0,0,,Not a cue\n\
                   Dialogue: 0,0:00:04.00,0:00:05.25,Default,,0,0,0,,{\\pos(10,20)}After\n";
        let cues = parse_ass_dialogue(ass);
        assert_eq!(cues.len(), 2, "{cues:?}");
        assert_eq!((cues[0].start_ms, cues[0].end_ms), (1000, 3500));
        assert_eq!(cues[0].text, "Hello, world, again\nsecond line");
        assert_eq!((cues[1].start_ms, cues[1].end_ms), (4000, 5250));
        assert_eq!(cues[1].text, "After");
    }

    fn sample_cues() -> Vec<Cue> {
        vec![
            Cue {
                start_ms: 1000,
                end_ms: 3000,
                text: "first".into(),
            },
            Cue {
                start_ms: 2000,
                end_ms: 4000,
                text: "overlap".into(),
            },
            Cue {
                start_ms: 5000,
                end_ms: 6000,
                text: "last".into(),
            },
        ]
    }

    #[test]
    fn cues_at_start_inclusive_end_exclusive_with_overlaps() {
        let cues = sample_cues();
        let texts = |t: u64| cues_at(&cues, t).map(|c| c.text.as_str()).collect::<Vec<_>>();
        assert_eq!(texts(999), Vec::<&str>::new());
        assert_eq!(texts(1000), vec!["first"], "start is inclusive");
        assert_eq!(texts(2500), vec!["first", "overlap"], "overlaps are both due");
        assert_eq!(texts(3000), vec!["overlap"], "end is exclusive");
        assert_eq!(texts(6000), Vec::<&str>::new());
    }

    #[test]
    fn debug_output_never_carries_the_credential() {
        // Plan v2 §10: diagnostics log Debug output, so no `{:?}` of a type
        // holding a URL may contain the credential query, in either spelling.
        let mut s = stream(8, "ass");
        s.supports_external_stream = false;
        s.delivery_url = Some(format!(
            "https://user:pass@192.168.1.10:8096/Videos/{ITEM}/{SOURCE}/\
             Subtitles/8/0/Stream.ass?api_key=tok-secret"
        ));
        let opts = PlanOptions {
            allow_local_demux: true,
            local_file_url: Some("http://192.168.1.10:8096/Videos/x/stream.mkv?ApiKey=tok-secret".into()),
        };
        let printed = format!("{:?} {:?} {:?}", s, opts, opts.local_file_url.as_deref().map(redacted_url));
        assert!(!printed.contains("tok-secret"), "{printed}");
        assert!(!printed.contains("api_key"), "{printed}");
        assert!(!printed.contains("ApiKey"), "{printed}");
        assert!(!printed.contains("user:pass"), "{printed}");
        assert!(printed.contains("/Videos/"), "the path head still prints: {printed}");

        // And a whole plan: the LocalDemux URL (credentialled by construction)
        // is redacted by SubtitlePlan's Debug too. (The delivery URL above is
        // on-server, so this track plans through it; drop it to reach the flag.)
        let mut bare = stream(8, "ass");
        bare.supports_external_stream = false;
        let p = plan_with_options(&[bare], SubtitleSelection::Stream(8), &opts).unwrap();
        let printed = format!("{p:?}");
        assert!(!printed.contains("tok-secret"), "{printed}");
        assert!(!printed.contains("ApiKey"), "{printed}");
        assert!(printed.contains("stream.mkv"), "{printed}");
    }

    #[test]
    fn absolute_on_server_delivery_url_plans_by_path() {
        let mut s = stream(2, "subrip");
        s.is_external = true;
        s.delivery_method = Some("External".into());
        s.delivery_url = Some(format!(
            "http://192.168.1.10:8096/Videos/{ITEM}/{SOURCE}/Subtitles/2/0/Stream.srt?api_key=tok"
        ));
        let p = plan(&[s], SubtitleSelection::Stream(2)).unwrap();
        assert_eq!(
            p.source,
            CueSource::Srt {
                url: format!("/Videos/{ITEM}/{SOURCE}/Subtitles/2/0/Stream.srt")
            }
        );
    }

    #[test]
    fn stream_without_extension_gets_the_asked_format() {
        let mut s = stream(3, "srt");
        s.is_external = true;
        s.delivery_url = Some(format!(
            "/Videos/{ITEM}/{SOURCE}/Subtitles/3/0/Stream?api_key=tok"
        ));
        let p = plan(&[s], SubtitleSelection::Stream(3)).unwrap();
        assert_eq!(
            p.source,
            CueSource::Srt {
                url: format!("/Videos/{ITEM}/{SOURCE}/Subtitles/3/0/Stream.srt")
            }
        );
    }

    #[test]
    fn ass_format_line_reorders_dialogue_columns() {
        // End before Start in the declared Format: the times must be read by
        // column name, not by the standard positions.
        let ass = "[Events]\n\
                   Format: Layer, End, Start, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
                   Dialogue: 0,0:00:05.00,0:00:01.00,Default,,0,0,0,,Swapped, still commas\n";
        let cues = parse_ass_dialogue(ass);
        assert_eq!(cues.len(), 1, "{cues:?}");
        assert_eq!((cues[0].start_ms, cues[0].end_ms), (1000, 5000));
        assert_eq!(cues[0].text, "Swapped, still commas");
    }

    #[test]
    fn ass_fraction_is_a_decimal_fraction() {
        // The documented drift, pinned: one fractional digit is tenths of a
        // second (500 ms), two are centiseconds (50 ms) — right-padded, never
        // read as a bare millisecond count.
        let ass = "Dialogue: 0,0:00:01.5,0:00:02.05,Default,,0,0,0,,Fractions\n";
        let cues = parse_ass_dialogue(ass);
        assert_eq!(cues.len(), 1, "{cues:?}");
        assert_eq!((cues[0].start_ms, cues[0].end_ms), (1500, 2050));
    }

    #[test]
    fn srt_with_cr_only_line_endings() {
        let srt = "1\r00:00:01,000 --> 00:00:02,000\rMac line endings\r\r\
                   2\r00:00:03,000 --> 00:00:04,000\rSecond cue\r";
        let cues = parse_srt(srt);
        assert_eq!(cues.len(), 2, "{cues:?}");
        assert_eq!((cues[0].start_ms, cues[0].end_ms), (1000, 2000));
        assert_eq!(cues[0].text, "Mac line endings");
        assert_eq!(cues[1].text, "Second cue");
    }
}
