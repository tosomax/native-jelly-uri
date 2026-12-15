//! Pure `com.webos.media` payload builders and event decoding for URI plays.
//!
//! The behaviour encoded here derives from observations of the LG player's own media
//! service (`umediaserver` / `starfish-media-pipeline`) on real sets. The payload shapes
//! and the event whitelist are adapted from Plyn's `play-uri` crate (`uri_protocol`
//! there, GPL-3.0-or-later) — the reference implementation whose device runs established
//! these shapes — rather than transcribed: only the fields this engine consumes are
//! decoded, and no ACB envelope, adaptive-bitrate or diagnostic rendering is carried over.
//!
//! Two plan rules live entirely in this file:
//!
//! * `windowId` exists only inside the `load` payload's `option`, before any `mediaId`
//!   exists. Sending `setWindowId` after load is error 104 ("fail to create AVProxy") on
//!   the observed firmware, so this module deliberately offers no builder for it.
//! * The `load` declares no codec, no Dolby Vision node and no `windowType`.
//!
//! Service text is scrubbed before it can reach a log line: the media URL carries the
//! Jellyfin token in its query (`ApiKey=`), and the service can echo parts of what it was
//! given, so error text keeps only plain words.

use serde_json::{json, Map, Value};

/// `luna://com.webos.media` — every URI call is one method under this service.
pub const SERVICE: &str = "luna://com.webos.media";

/// The LS2 bus name the named registration rung speaks as: inside the
/// `com.webos.media.client.*` family the Developer Mode role file grants, so the
/// media service accepts its calls. It is deliberately **not** the app id
/// (`nj_base::paths::app_id()`): that id sits outside the granted family, and
/// this process already holds it, so registering it was refused (`-1028`).
pub const NAMED_CLIENT_NAME: &str = "com.webos.media.client.nativejelly";

/// The method name under [`SERVICE`] for a payload built here.
pub fn method_uri(method: &str) -> String {
    format!("{SERVICE}/{method}")
}

/// An opaque service identity, taken only from the correlated `load` reply. Its contents
/// are never diagnostic text (the reference implementation redacts it the same way).
#[derive(Clone, PartialEq, Eq)]
pub struct MediaId(String);

impl MediaId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for MediaId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MediaId(<opaque>)")
    }
}

impl From<&str> for MediaId {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

impl From<String> for MediaId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl std::ops::Deref for MediaId {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

impl serde::Serialize for MediaId {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

/// Which track list a `selectTrack` / `trackSelected` names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrackKind {
    Audio,
    Text,
}

impl TrackKind {
    /// The service's spelling in `selectTrack` / `trackSelected`.
    pub fn wire(self) -> &'static str {
        match self {
            TrackKind::Audio => "audio",
            TrackKind::Text => "text",
        }
    }

    pub fn from_wire(word: &str) -> Option<Self> {
        match word {
            "audio" => Some(TrackKind::Audio),
            "text" => Some(TrackKind::Text),
            _ => None,
        }
    }
}

/// One audio track as the service lists it. `index` is the position in the service's own
/// list — what `selectTrack` takes — which can differ from the container order (observed
/// on webOS 5.6.2: `AAC, AAC, Vorbis, Vorbis` listed as `AAC, Vorbis, AAC, Vorbis`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ServiceTrack {
    pub index: i64,
    /// The service's spelling: `"DTS"`, `"AC3"`, `"AC3 PLUS"`, `"AAC"`, `"PCM"`, …
    pub codec: String,
    pub channels: u32,
    /// Empty when the service does not say.
    pub lang: String,
    /// Set when both sides carry a PID: an exact key (plan v3), so the mapping is
    /// decided by it and the descriptor matching only covers tracks without one.
    pub pid: Option<i64>,
    /// Derived from `audioInfo.track` — the one track the service says is selected —
    /// never from a per-track flag (plan v3 §3, correcting v1's reading).
    pub selected: bool,
}

/// One subtitle track as the service lists it in `sourceInfo`'s
/// `subtitleTrackInfo`. On the LG G5/webOS 25 capture that carries the native
/// text tracks the TV pipeline itself can draw, each entry is
/// `{"trackNum":K,"language":"it","type":"text","periodStart":0,
/// "languageName":"Italian"}`; a file whose subtitles the pipeline does not
/// expose (the measured PGS shape) carries `"subtitleTrackInfo":""` and no
/// entries at all. `track_type` is the service's `type` spelling, kept
/// verbatim so the caller can restrict itself to `"text"` tracks.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SubtitleTrackInfo {
    /// The `trackNum` `selectTrack type=text` takes for this track.
    pub track_num: i64,
    /// Empty when the service does not say.
    pub language: String,
    /// The service's spelling (`"text"` on the captured sets).
    pub track_type: String,
    /// Empty when the service does not say.
    pub language_name: String,
}

/// One decoded service event: the plan's whitelist, and nothing else.
///
/// PLAN-DEVIATION: the plan's enum omits `LoadCompleted` / `UnloadCompleted`, but its own
/// state machine cannot run without them — `subscribe` follows the accepted `load`
/// reply that carries the `mediaId` (`loadCompleted` itself then arrives on that
/// subscription), and the exported window may be released only after the unload is
/// confirmed. Both are therefore carried here; every other variant is exactly the plan's.
///
/// PLAN-DEVIATION: `SeekDone.ms` is the `currentTime` carried in the same message, or 0
/// when the bare `seekDone` event carries none. The observed service sends the bare event
/// on the subscription and the position in the following `currentTime`; the clock
/// re-anchors on that following message, as the plan requires, and never trusts this field.
#[derive(Clone, Debug, PartialEq)]
pub enum UriEvent {
    Playing,
    Paused,
    /// `epoch` is assigned by the client at receipt (the seek-send and attributed
    /// `seekDone` boundaries); the decoder leaves it 0.
    CurrentTime { ms: u64, epoch: u64 },
    SeekDone { ms: u64 },
    TrackSelected { kind: TrackKind, index: i64 },
    AudioInfo { tracks: Vec<ServiceTrack> },
    VideoInfo { width: u32, height: u32 },
    BufferingStart,
    BufferingEnd,
    EndOfStream,
    Error { code: i64, text: String },
    LoadCompleted,
    UnloadCompleted,
}

/// The `load` payload: `{"uri":U,"type":"media","payload":{"option":{"appId":A
/// [,"windowId":W]}}}`. Built with the JSON writer, never by formatting the URL into a
/// string. `url` is the Jellyfin direct-play URL the app already builds
/// (`{origin}/Videos/{id}/stream.{ext}?static=true&…&ApiKey=…`); it is consumed here and
/// nowhere retained or logged by this layer.
pub fn build_load(url: &str, app_id: &str, window_id: Option<&str>) -> String {
    let mut option = Map::new();
    option.insert("appId".to_owned(), json!(app_id));
    if let Some(window) = window_id {
        option.insert("windowId".to_owned(), json!(window));
    }
    json!({ "uri": url, "type": "media", "payload": { "option": Value::Object(option) } })
        .to_string()
}

/// `subscribe {"mediaId":M,"subscribe":true}` — sent as soon as the accepted `load`
/// reply carries the `mediaId`, before `loadCompleted` arrives on the subscription
/// this opens.
pub fn subscribe_payload(media_id: &MediaId) -> String {
    json!({ "mediaId": media_id, "subscribe": true }).to_string()
}

// PLAN-DEVIATION (v5 D6): the ACB binding is deleted in v1 — no `notifyForeground`
// builder exists here any more; webOS 25 (exported window) declines ACB at preflight.

/// `play` / `pause` / `unload` all take exactly `{"mediaId":M}`.
pub fn media_payload(media_id: &MediaId) -> String {
    json!({ "mediaId": media_id }).to_string()
}

/// `seek {"mediaId":M,"position":<ms>}`.
pub fn seek_payload(media_id: &MediaId, position_ms: u64) -> String {
    json!({ "mediaId": media_id, "position": position_ms }).to_string()
}

/// `selectTrack {"mediaId":M,"type":<kind>,"index":<service index>}`.
pub fn select_track_payload(media_id: &MediaId, kind: TrackKind, index: i64) -> String {
    json!({ "mediaId": media_id, "type": kind.wire(), "index": index }).to_string()
}

/// `setSubtitleEnable {"mediaId":M,"enable":<bool>}` — the TV pipeline draws
/// (or hides) the text track `selectTrack type=text` named, natively.
pub fn set_subtitle_enable_payload(media_id: &MediaId, enable: bool) -> String {
    json!({ "mediaId": media_id, "enable": enable }).to_string()
}

/// The most diagnostic characters of service error text a log line may carry.
const SCRUBBED_TEXT_CHARS: usize = 120;

/// First-stage address redaction: every whitespace-delimited word that could hold a URL,
/// a path, an address or a token is replaced by `<url>`, and the result is cut to
/// [`SCRUBBED_TEXT_CHARS`]. Adapted from the reference implementation's scrubber — enough
/// for the fixed vocabulary error lines (`fail to create AVProxy`, `Audio Codec Not
/// Supported`), never a channel for service text to reach diagnostics.
pub fn scrub_text(text: &str) -> String {
    let scrub_word = |word: &str| -> String {
        let bare = word.trim_matches(|c: char| {
            matches!(
                c,
                '.' | ',' | ';' | ':' | '(' | ')' | '[' | ']' | '{' | '}' | '"' | '\'' | '<'
                    | '>' | '!' | '?'
            )
        });
        let lower = bare.to_ascii_lowercase();
        let service = ["com.webos.", "com.palm.", "com.lge.", "com.beb."]
            .iter()
            .any(|prefix| lower.starts_with(prefix))
            && bare
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
        let host_port = bare
            .rsplit_once(':')
            .is_some_and(|(_, port)| !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()));
        let tainted = word.contains(['/', '@', '\\'])
            || lower.contains("token")
            || lower.contains("apikey")
            || lower.contains("api_key")
            || lower.contains("password")
            || lower.contains("secret")
            || lower.contains("plex.direct")
            || host_port
            || (bare.contains('.') && !service);
        if !tainted {
            return word.to_owned();
        }
        let start = word.find(bare).unwrap_or(0);
        format!("{}<url>{}", &word[..start], &word[start + bare.len()..])
    };
    text.split_whitespace()
        .map(scrub_word)
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(SCRUBBED_TEXT_CHARS)
        .collect()
}

/// What one service message decoded to. A reply (`returnValue`) is not an acknowledgement
/// of anything beyond the call it answers; the events are the whitelist above, already
/// stripped of a refused call's payload and of an identity-conflicted message.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Decoded {
    /// `returnValue` when the message carried one: `Some(false)` is a refusal.
    pub return_value: Option<bool>,
    pub media_id: Option<MediaId>,
    pub events: Vec<UriEvent>,
    pub error_code: Option<i64>,
    pub error_text: Option<String>,
    /// `sourceInfo.programInfo[].audioTrackInfo` (or the direct / top-level shapes)
    /// when the message carried it: the richer identity (codec / PID / language /
    /// channels) the mapping prefers (plan v3 §1). Exposed beside the events, not as
    /// one — it is metadata about the list, not an event.
    pub source_tracks: Vec<ServiceTrack>,
    /// `sourceInfo.programInfo[].subtitleTrackInfo` (or the direct / top-level
    /// shapes) when the message carried it: the subtitle list beside the audio
    /// one. An empty list beside [`Decoded::source_info_seen`] is a stated
    /// "the pipeline exposes no subtitles" (the PGS capture), never an
    /// unknown — the caller decides native-vs-fetch on exactly that.
    pub source_subtitles: Vec<SubtitleTrackInfo>,
    /// The message carried the subtitle list in any shape — a `sourceInfo`
    /// object (programme or direct), or a top-level `subtitleTrackInfo` —
    /// however empty its lists: the pump's cue to decide (native text vs
    /// the Jellyfin fetch) instead of waiting for a list that answered.
    pub source_info_seen: bool,
    /// Outer and nested identities disagreed, or an identity was not a string: the whole
    /// message is untrustworthy and carries no media id either.
    pub identity_conflict: bool,
}

impl Decoded {
    pub fn refused(&self) -> bool {
        self.return_value == Some(false)
    }

    pub fn has(&self, want: &UriEvent) -> bool {
        self.events.iter().any(|ev| ev == want)
    }
}

/// A `currentTime` value in either shape a firmware may send: a bare number, or the nested
/// object (`{"currentTime":123,"mediaId":"…"}`). Invalid, negative or overflowing values
/// never become a position.
/// Service positions above this are clamped, never wrapped: `*_ns` multiplies by
/// 10^6 into an i64, and a wrapped negative playpos is the failure this prevents.
pub const MAX_CURRENT_TIME_MS: u64 = (i64::MAX / 1_000_000) as u64;

fn current_time_of(value: &Value) -> Option<u64> {
    let number = |v: &Value| -> Option<u64> {
        let ms = if let Some(n) = v.as_i64() {
            u64::try_from(n).ok()?
        } else {
            let f = v.as_f64()?;
            if !f.is_finite() || f < 0.0 {
                return None;
            }
            f.trunc() as u64
        };
        Some(ms.min(MAX_CURRENT_TIME_MS))
    };
    number(value).or_else(|| {
        value
            .as_object()
            .and_then(|inner| inner.get("currentTime"))
            .and_then(number)
    })
}

fn as_positive_u32(value: &Value) -> Option<u32> {
    value
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .filter(|n| *n > 0)
}

/// Short codec/language words only: a long or path-like string is not a codec name.
fn short_word(value: Option<&Value>) -> String {
    value
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= 32 && !s.bytes().any(|b| b == b'/' || b == b'\\'))
        .map_or_else(String::new, str::to_owned)
}

fn track_from(value: &Value, fallback_index: i64, selected_index: Option<i64>) -> Option<ServiceTrack> {
    let object = value.as_object()?;
    let index = object
        .get("index")
        .or_else(|| object.get("track"))
        .and_then(Value::as_i64)
        .unwrap_or(fallback_index);
    // `selected` comes only from the caller's selected-index (audioInfo.track); a
    // per-track flag in the payload is not read (plan v3).
    let selected = selected_index == Some(index);
    Some(ServiceTrack {
        index,
        codec: short_word(object.get("codec")),
        channels: object
            .get("channels")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(0),
        lang: short_word(object.get("language")).if_empty_then(short_word(object.get("lang"))),
        // A non-positive PID states none: the device reports `pid:-1` on
        // every track (measured webOS 25), and `-1` repeated would read as
        // duplicate PIDs to `map_tracks` on the explicit-list path instead
        // of the descriptors deciding.
        pid: object.get("pid").and_then(Value::as_i64).filter(|pid| *pid > 0),
        selected,
    })
}

trait IfEmptyThen {
    fn if_empty_then(self, other: String) -> String;
}

impl IfEmptyThen for String {
    fn if_empty_then(self, other: String) -> String {
        if self.is_empty() {
            other
        } else {
            self
        }
    }
}

/// The service's audio list out of one `audioInfo` value. Observed shapes, all folded to
/// the plan's [`ServiceTrack`]:
///
/// * `{"track":2,"codec":"…","channels":6}` — the single track the service says is in use
///   (named at load, before any selection);
/// * `{"tracks":[{…}, …]}` / `{"track":[{…}, …]}` — an explicit list;
/// * `[{…}, …]` — the value itself is the list.
///
/// `audioInfo.track` (the selected index) marks its entry `selected`.
fn service_tracks(info: &Value) -> Vec<ServiceTrack> {
    if let Some(list) = info.as_array() {
        return list
            .iter()
            .enumerate()
            .filter_map(|(i, entry)| track_from(entry, i as i64, None))
            .collect();
    }
    let selected_index = info.get("track").and_then(Value::as_i64);
    let list = if let Some(list) = info.get("tracks").and_then(Value::as_array) {
        Some(list.clone())
    } else if let Some(list) = info.get("track").and_then(Value::as_array) {
        Some(list.clone())
    } else {
        None
    };
    match list {
        Some(list) => list
            .iter()
            .enumerate()
            .filter_map(|(i, entry)| track_from(entry, i as i64, selected_index))
            .collect(),
        None => match track_from(info, selected_index.unwrap_or(0), selected_index) {
            Some(track) => vec![track],
            None => Vec::new(),
        },
    }
}

/// The service's audio list as [`ServiceTrack`]s, PID included when the service
/// sends one. The shape captured from a real set nests the list per programme —
/// `sourceInfo.programInfo[].audioTrackInfo`, with the media id inside `sourceInfo`
/// itself — so every programme's list is unioned here in programme-then-track
/// order. The older direct `sourceInfo.audioTrackInfo` and top-level
/// `audioTrackInfo` shapes remain as fallbacks: the first shape that yields a
/// track wins, so an absent, empty or malformed `programInfo` (or a direct list
/// that yields nothing) never masks a later shape, and a service listing the same
/// tracks in two shapes at once is not double-counted. An entry without an
/// `index` takes its position in the list it was read from (across programmes,
/// for the unioned shape) as its fallback index, exactly as the single-list
/// shapes enumerated theirs. The nested `sourceInfo.mediaId` is not an identity
/// and is never read here: identity stays with [`decode`]'s `IDENTITY_KEYS` loop,
/// so this reader cannot change it or invent events.
fn source_tracks_of(object: &Map<String, Value>) -> Vec<ServiceTrack> {
    fn collect(lists: &[&[Value]]) -> Vec<ServiceTrack> {
        let mut tracks = Vec::new();
        let mut fallback = 0_i64;
        for entry in lists.iter().flat_map(|list| list.iter()) {
            if let Some(track) = track_from(entry, fallback, None) {
                tracks.push(track);
            }
            fallback += 1;
        }
        tracks
    }

    let source_info = object.get("sourceInfo");
    let programmes: Vec<&[Value]> = source_info
        .and_then(|info| info.get("programInfo"))
        .and_then(Value::as_array)
        .map(|programs| {
            programs
                .iter()
                .filter_map(|program| {
                    program
                        .get("audioTrackInfo")
                        .and_then(Value::as_array)
                        .map(Vec::as_slice)
                })
                .collect()
        })
        .unwrap_or_default();
    let programme_tracks = collect(&programmes);
    if !programme_tracks.is_empty() {
        return programme_tracks;
    }
    let direct = source_info
        .and_then(|info| info.get("audioTrackInfo"))
        .and_then(Value::as_array)
        .map(|list| collect(&[list.as_slice()]))
        .unwrap_or_default();
    if !direct.is_empty() {
        return direct;
    }
    object
        .get("audioTrackInfo")
        .and_then(Value::as_array)
        .map(|list| collect(&[list.as_slice()]))
        .unwrap_or_default()
}

fn subtitle_track_from(
    value: &Value,
    fallback_num: i64,
) -> Option<SubtitleTrackInfo> {
    let object = value.as_object()?;
    let track_num = object
        .get("trackNum")
        .or_else(|| object.get("index"))
        .or_else(|| object.get("track"))
        .and_then(Value::as_i64)
        .unwrap_or(fallback_num);
    Some(SubtitleTrackInfo {
        track_num,
        language: short_word(object.get("language"))
            .if_empty_then(short_word(object.get("lang"))),
        track_type: short_word(object.get("type")),
        language_name: short_word(object.get("languageName"))
            .if_empty_then(short_word(object.get("language_name"))),
    })
}

/// The service's subtitle list as [`SubtitleTrackInfo`]s, unioned over every
/// programme exactly as [`source_tracks_of`] unions the audio list. The
/// captured shape nests the list per programme —
/// `sourceInfo.programInfo[].subtitleTrackInfo` (an array of
/// `{trackNum, language, type, languageName}` on the text-capable capture,
/// the empty string `""` on the PGS capture, which yields no entries) — so
/// every programme's list is unioned here in programme-then-track order.
/// The older direct `sourceInfo.subtitleTrackInfo` and top-level
/// `subtitleTrackInfo` shapes remain as fallbacks: the first shape that
/// yields a track wins, so an absent, empty or malformed `programInfo`
/// never masks a later shape, and a service listing the same tracks in two
/// shapes at once is not double-counted. An entry without a `trackNum`
/// takes its position in the unioned list as its fallback number, exactly
/// as the audio shapes enumerate theirs. The `type` is kept verbatim (the
/// caller restricts itself to `"text"`); nothing here invents an event.
fn source_subtitles_of(object: &Map<String, Value>) -> Vec<SubtitleTrackInfo> {
    fn collect(lists: &[&[Value]]) -> Vec<SubtitleTrackInfo> {
        let mut tracks = Vec::new();
        let mut fallback = 0_i64;
        for entry in lists.iter().flat_map(|list| list.iter()) {
            if let Some(track) = subtitle_track_from(entry, fallback) {
                tracks.push(track);
            }
            fallback += 1;
        }
        tracks
    }

    let source_info = object.get("sourceInfo");
    let programmes: Vec<&[Value]> = source_info
        .and_then(|info| info.get("programInfo"))
        .and_then(Value::as_array)
        .map(|programs| {
            programs
                .iter()
                .filter_map(|program| {
                    program
                        .get("subtitleTrackInfo")
                        .and_then(Value::as_array)
                        .map(Vec::as_slice)
                })
                .collect()
        })
        .unwrap_or_default();
    let programme_tracks = collect(&programmes);
    if !programme_tracks.is_empty() {
        return programme_tracks;
    }
    let direct = source_info
        .and_then(|info| info.get("subtitleTrackInfo"))
        .and_then(Value::as_array)
        .map(|list| collect(&[list.as_slice()]))
        .unwrap_or_default();
    if !direct.is_empty() {
        return direct;
    }
    object
        .get("subtitleTrackInfo")
        .and_then(Value::as_array)
        .map(|list| collect(&[list.as_slice()]))
        .unwrap_or_default()
}

/// Keys whose nested `mediaId`, when present, must agree with the message's own.
const IDENTITY_KEYS: [&str; 10] = [
    "loadCompleted",
    "playing",
    "paused",
    "endOfStream",
    "currentTime",
    "videoInfo",
    "audioInfo",
    "seekDone",
    "trackSelected",
    "unloadCompleted",
];

/// Reduce one service payload to [`Decoded`]. A whitelist: `false`/`null`/foreign words
/// are not events, a refused (`returnValue:false`) message carries no events at all, and
/// an `errorCode ≠ 0` on a message that was not refused is an `Error` event. Other
/// whitelisted-on-firmware events (`bufferRange`, `sourceInfo`, `streamingInfo`, …) are
/// recognised by the wider reference whitelist but map to no plan event and are dropped.
pub fn decode(payload: &str) -> Decoded {
    let mut out = Decoded::default();
    let Ok(Value::Object(object)) = serde_json::from_str::<Value>(payload) else {
        return out;
    };
    out.return_value = object.get("returnValue").and_then(Value::as_bool);
    out.media_id = object
        .get("mediaId")
        .and_then(Value::as_str)
        .map(MediaId::from);

    let error_object = object.get("error").and_then(Value::as_object);
    let field = |key: &str| {
        object
            .get(key)
            .or_else(|| error_object.and_then(|inner| inner.get(key)))
    };
    out.error_code = field("errorCode").and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
    });
    out.error_text = field("errorText")
        .and_then(Value::as_str)
        .or_else(|| object.get("error").and_then(Value::as_str))
        .map(scrub_text);

    let current_time = object.get("currentTime").and_then(current_time_of);
    out.source_tracks = source_tracks_of(&object);
    // Seen means the subtitle list answered in any of its shapes: a
    // `sourceInfo` object (programme or direct), or a top-level
    // `subtitleTrackInfo` field (an array of tracks, or the stated-empty
    // string) travelling without one.
    out.source_info_seen = object
        .get("sourceInfo")
        .is_some_and(Value::is_object)
        || object.contains_key("subtitleTrackInfo");
    out.source_subtitles = source_subtitles_of(&object);

    if object.get("mediaId").is_some_and(|id| !id.is_string()) {
        out.identity_conflict = true;
    }
    for key in IDENTITY_KEYS {
        let Some(inner) = object.get(key).and_then(Value::as_object) else {
            continue;
        };
        if inner.get("mediaId").is_some_and(|id| !id.is_string()) {
            out.identity_conflict = true;
        }
        if let Some(id) = inner.get("mediaId").and_then(Value::as_str) {
            let id = MediaId::from(id);
            if out.media_id.as_ref().is_some_and(|outer| outer != &id) {
                out.identity_conflict = true;
            } else {
                out.media_id = Some(id);
            }
        }
    }

    let event_present = |key: &str| -> Option<&Value> {
        let value = object.get(key)?;
        match value {
            Value::Null | Value::Bool(false) => None,
            _ => Some(value),
        }
    };
    let flag = |key: &str| -> bool {
        event_present(key).is_some_and(|v| v == &Value::Bool(true) || v.is_object())
    };

    // Order matters: `seekDone` precedes the `currentTime` that re-anchors the clock,
    // and `audioInfo` precedes a same-message `loadCompleted` only in that both are always
    // delivered (the session stores audio facts independently of its state).
    if flag("loadCompleted") {
        out.events.push(UriEvent::LoadCompleted);
    }
    if flag("seekDone") {
        out.events.push(UriEvent::SeekDone {
            ms: current_time.unwrap_or(0),
        });
    }
    if let Some(ms) = current_time {
        out.events.push(UriEvent::CurrentTime { ms, epoch: 0 });
    }
    if flag("playing") {
        out.events.push(UriEvent::Playing);
    }
    if flag("paused") {
        out.events.push(UriEvent::Paused);
    }
    if flag("endOfStream") {
        out.events.push(UriEvent::EndOfStream);
    }
    if flag("bufferingStart") {
        out.events.push(UriEvent::BufferingStart);
    }
    if flag("bufferingEnd") {
        out.events.push(UriEvent::BufferingEnd);
    }
    if flag("unloadCompleted") {
        out.events.push(UriEvent::UnloadCompleted);
    }
    if let Some(info) = event_present("videoInfo").filter(|v| v.is_object()) {
        if let (Some(width), Some(height)) = (
            info.get("width").and_then(as_positive_u32),
            info.get("height").and_then(as_positive_u32),
        ) {
            out.events.push(UriEvent::VideoInfo { width, height });
        }
    }
    if let Some(info) = event_present("audioInfo") {
        if info.is_object() || info.is_array() {
            out.events.push(UriEvent::AudioInfo {
                tracks: service_tracks(info),
            });
        }
    }
    if let Some(track) = event_present("trackSelected").and_then(Value::as_object) {
        let typed = track.get("type").and_then(Value::as_str).and_then(TrackKind::from_wire);
        if let (Some(kind), Some(index)) = (typed, track.get("index").and_then(Value::as_i64)) {
            out.events.push(UriEvent::TrackSelected { kind, index });
        }
    }
    // State words some builds send as a value (`"state":"playing"`), and the old client's
    // `"loaded"`. Only the exact event names count; a description is never state.
    for key in ["state", "event"] {
        let Some(word) = object.get(key).and_then(Value::as_str) else {
            continue;
        };
        let pushed = match word {
            "playing" => UriEvent::Playing,
            "paused" => UriEvent::Paused,
            "endOfStream" => UriEvent::EndOfStream,
            "bufferingStart" => UriEvent::BufferingStart,
            "bufferingEnd" => UriEvent::BufferingEnd,
            "seekDone" => UriEvent::SeekDone {
                ms: current_time.unwrap_or(0),
            },
            "loadCompleted" | "loaded" => UriEvent::LoadCompleted,
            "unloadCompleted" => UriEvent::UnloadCompleted,
            _ => continue,
        };
        if !out.events.contains(&pushed) {
            out.events.push(pushed);
        }
    }
    if out
        .error_code
        .is_some_and(|code| code != 0)
        && out.return_value != Some(false)
    {
        out.events.push(UriEvent::Error {
            code: out.error_code.unwrap_or(0),
            text: out.error_text.clone().unwrap_or_default(),
        });
    }

    if out.identity_conflict {
        out.events.clear();
        out.source_tracks.clear();
        out.source_subtitles.clear();
        out.source_info_seen = false;
        out.media_id = None;
    } else if out.refused() {
        // A refusal still belongs to an opaque identity (the caller's ladder grades it),
        // but none of its payload is an event.
        out.events.clear();
        out.source_tracks.clear();
        out.source_subtitles.clear();
        out.source_info_seen = false;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_carries_window_id_in_option_only_and_declares_nothing_else() {
        let payload: Value =
            serde_json::from_str(&build_load("http://h/v.mkv?ApiKey=t", "com.example.app", Some("win1")))
                .unwrap();
        assert_eq!(payload["type"], "media");
        assert_eq!(payload["payload"]["option"]["appId"], "com.example.app");
        assert_eq!(payload["payload"]["option"]["windowId"], "win1");
        let text = payload.to_string();
        for forbidden in ["codec", "DolbyHdrInfo", "windowType", "setWindowId"] {
            assert!(!text.contains(forbidden), "{forbidden} in {text}");
        }
        let bare: Value = serde_json::from_str(&build_load("http://h/v", "app", None)).unwrap();
        assert!(bare["payload"]["option"].get("windowId").is_none());
        let id = MediaId::from("m1");
        assert_eq!(method_uri("load"), "luna://com.webos.media/load");
        assert_eq!(
            serde_json::from_str::<Value>(&subscribe_payload(&id)).unwrap(),
            json!({"mediaId":"m1","subscribe":true})
        );
        assert_eq!(
            serde_json::from_str::<Value>(&seek_payload(&id, 42)).unwrap(),
            json!({"mediaId":"m1","position":42})
        );
        assert_eq!(
            serde_json::from_str::<Value>(&select_track_payload(&id, TrackKind::Audio, 2)).unwrap(),
            json!({"mediaId":"m1","type":"audio","index":2})
        );
        assert_eq!(
            serde_json::from_str::<Value>(&select_track_payload(&id, TrackKind::Text, 2)).unwrap(),
            json!({"mediaId":"m1","type":"text","index":2})
        );
        assert_eq!(
            serde_json::from_str::<Value>(&set_subtitle_enable_payload(&id, true)).unwrap(),
            json!({"mediaId":"m1","enable":true})
        );
        assert_eq!(
            serde_json::from_str::<Value>(&set_subtitle_enable_payload(&id, false)).unwrap(),
            json!({"mediaId":"m1","enable":false})
        );
        assert_eq!(
            serde_json::from_str::<Value>(&media_payload(&id)).unwrap(),
            json!({"mediaId":"m1"})
        );
    }

    #[test]
    fn strict_events_ignore_false_null_and_unrelated_words() {
        for text in [
            r#"{"description":"playing"}"#,
            r#"{"description":"endOfStream","playing":false}"#,
            r#"{"playing":null}"#,
            r#"{"playing":"yes"}"#,
            r#"{"returnValue":true}"#,
        ] {
            assert!(decode(text).events.is_empty(), "{text}");
        }
        assert_eq!(decode(r#"{"state":"playing"}"#).events, [UriEvent::Playing]);
        assert_eq!(decode(r#"{"playing":true}"#).events, [UriEvent::Playing]);
        assert!(!decode(r#"{"playing":{}}"#).events.is_empty());
        assert_eq!(decode(r#"{"bufferRange":{"beginTime":1}}"#).events.len(), 0);
    }

    #[test]
    fn refusal_carries_no_events_but_keeps_identity_and_code() {
        let d = decode(
            r#"{"returnValue":false,"mediaId":"m1","playing":true,"error":{"errorCode":104,"errorText":"fail to create AVProxy"}}"#,
        );
        assert!(d.refused());
        assert!(d.events.is_empty());
        assert_eq!(d.media_id.as_deref(), Some("m1"));
        assert_eq!(d.error_code, Some(104));
        assert_eq!(d.error_text.as_deref(), Some("fail to create AVProxy"));
    }

    #[test]
    fn error_event_only_when_not_refused_and_code_nonzero() {
        assert_eq!(
            decode(r#"{"error":"failure","errorCode":104}"#).events,
            [UriEvent::Error {
                code: 104,
                text: "failure".into()
            }]
        );
        assert!(decode(r#"{"errorCode":0,"playing":true}"#).events.contains(&UriEvent::Playing));
    }

    #[test]
    fn current_time_shapes_and_rejections() {
        assert_eq!(
            decode(r#"{"currentTime":40.9}"#).events,
            [UriEvent::CurrentTime { ms: 40, epoch: 0 }]
        );
        assert_eq!(
            decode(r#"{"currentTime":{"currentTime":41,"mediaId":"m1"}}"#).events,
            [UriEvent::CurrentTime { ms: 41, epoch: 0 }]
        );
        for value in ["-1", "-0.01", "null", r#""123""#] { // 1e100 clamps instead (huge_current_time_clamps_instead_of_wrapping)
            let d = decode(&format!(r#"{{"currentTime":{value}}}"#));
            assert!(d.events.is_empty(), "{value}: {:?}", d.events);
        }
    }

    #[test]
    fn identity_conflict_discards_the_message() {
        let d = decode(
            r#"{"mediaId":"a","currentTime":{"currentTime":41,"mediaId":"b"},"playing":true}"#,
        );
        assert!(d.identity_conflict);
        assert!(d.events.is_empty());
        assert!(d.media_id.is_none());
        let nested = decode(r#"{"loadCompleted":{"mediaId":"nested"}}"#);
        assert_eq!(nested.media_id.as_deref(), Some("nested"));
        assert_eq!(nested.events, [UriEvent::LoadCompleted]);
        let bad = decode(r#"{"mediaId":"owner","videoInfo":{"mediaId":42,"width":1,"height":1}}"#);
        assert!(bad.identity_conflict);
    }

    #[test]
    fn huge_current_time_clamps_instead_of_wrapping() {
        let d = decode(r#"{"currentTime":1e100}"#);
        assert_eq!(
            d.events,
            [UriEvent::CurrentTime {
                ms: MAX_CURRENT_TIME_MS,
                epoch: 0
            }]
        );
        assert!(MAX_CURRENT_TIME_MS.checked_mul(1_000_000).is_some());
    }

    #[test]
    fn scrub_text_redacts_apikey_and_password() {
        for text in ["ApiKey=SEGRETO", "api_key=SEGRETO", "password=hunter2", "client_secret=xyz"] {
            let out = scrub_text(text);
            assert!(!out.contains("SEGRETO") && !out.contains("hunter2") && !out.contains("xyz"), "{text} -> {out}");
        }
    }

    #[test]
    fn seek_done_precedes_its_current_time() {
        let d = decode(r#"{"seekDone":{"mediaId":"m1"},"currentTime":7000}"#);
        assert_eq!(
            d.events,
            [UriEvent::SeekDone { ms: 7000 }, UriEvent::CurrentTime { ms: 7000, epoch: 0 }]
        );
        let bare = decode(r#"{"seekDone":true}"#);
        assert_eq!(bare.events, [UriEvent::SeekDone { ms: 0 }]);
    }

    #[test]
    fn video_info_requires_positive_dimensions() {
        assert_eq!(
            decode(r#"{"videoInfo":{"width":1920,"height":1040}}"#).events,
            [UriEvent::VideoInfo {
                width: 1920,
                height: 1040
            }]
        );
        for text in [
            r#"{"videoInfo":{"width":0,"height":1040}}"#,
            r#"{"videoInfo":{"width":1920}}"#,
            r#"{"videoInfo":true}"#,
        ] {
            assert!(decode(text).events.is_empty(), "{text}");
        }
    }

    #[test]
    fn audio_info_single_and_list_shapes() {
        let single = decode(r#"{"audioInfo":{"track":3,"codec":"DTS","channels":6,"mediaId":"m1"}}"#);
        assert_eq!(
            single.events,
            [UriEvent::AudioInfo {
                tracks: vec![ServiceTrack {
                    index: 3,
                    codec: "DTS".into(),
                    channels: 6,
                    lang: String::new(),
                    pid: None,
                    selected: true,
                }]
            }]
        );
        let list = decode(
            r#"{"audioInfo":{"track":1,"tracks":[{"index":0,"codec":"AAC","channels":6,"language":"en"},{"index":1,"codec":"DTS","channels":6}]}}"#,
        );
        let UriEvent::AudioInfo { tracks } = &list.events[0] else {
            panic!("audioInfo expected");
        };
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].codec, "AAC");
        assert_eq!(tracks[0].lang, "en");
        assert!(!tracks[0].selected);
        assert!(tracks[1].selected, "audioInfo.track marks the selected entry");
        let array = decode(r#"{"audioInfo":[{"codec":"PCM","channels":2}]}"#);
        let UriEvent::AudioInfo { tracks } = &array.events[0] else {
            panic!("audioInfo expected");
        };
        assert_eq!(tracks[0].index, 0);
        assert!(!tracks[0].selected);
    }

    #[test]
    fn selected_comes_from_audio_track_not_a_per_track_flag_and_pid_survives() {
        // audioInfo.track=1 is the selected track; a per-entry "selected":true on
        // index 2 is not read (plan v3).
        let d = decode(
            r#"{"audioInfo":{"track":1,"tracks":[{"index":1,"codec":"AAC","pid":256},{"index":2,"codec":"DTS","selected":true}]}}"#,
        );
        let UriEvent::AudioInfo { tracks } = &d.events[0] else {
            panic!("audioInfo expected");
        };
        assert!(tracks[0].selected);
        assert!(!tracks[1].selected, "the per-track flag is ignored");
        assert_eq!(tracks[0].pid, Some(256));
        // sourceInfo.audioTrackInfo carries the PID identity beside audioInfo.
        let d = decode(
            r#"{"sourceInfo":{"audioTrackInfo":[{"index":0,"codec":"DTS","channels":6,"language":"en","pid":257},{"index":1,"codec":"AAC","channels":2,"pid":258}]}}"#,
        );
        assert_eq!(d.source_tracks.len(), 2);
        assert_eq!(d.source_tracks[0].pid, Some(257));
        assert_eq!(d.source_tracks[0].lang, "en");
        assert_eq!(d.source_tracks[1].codec, "AAC");
        assert!(!d.source_tracks[0].selected);
        // A refused message keeps none of it.
        let refused = decode(
            r#"{"returnValue":false,"sourceInfo":{"audioTrackInfo":[{"index":0,"pid":257}]}}"#,
        );
        assert!(refused.source_tracks.is_empty());
    }

    #[test]
    fn non_positive_pid_reads_as_none_not_a_duplicated_identity() {
        // The device's real shape (webOS 25): every track carries `pid:-1`
        // meaning "no PID stated". Read literally, three `-1`s are duplicate
        // PIDs and the explicit-list mapper declines on them; sanitized to
        // `None`, descriptors decide and a stated positive PID still survives.
        let d = decode(
            r#"{"sourceInfo":{"audioTrackInfo":[{"codec":"dts","channels":8,"pid":-1},{"codec":"ac3","channels":2,"pid":-1},{"codec":"ac3","channels":2,"pid":-1},{"codec":"aac","channels":2,"pid":0},{"codec":"aac","channels":2,"pid":301}]}}"#,
        );
        assert_eq!(d.source_tracks.len(), 5);
        let pids: Vec<Option<i64>> = d.source_tracks.iter().map(|t| t.pid).collect();
        assert_eq!(pids, [None, None, None, None, Some(301)]);
        // The same sanitation applies to an explicit audioInfo list.
        let d = decode(
            r#"{"audioInfo":{"track":0,"tracks":[{"index":0,"codec":"DTS","pid":-1},{"index":1,"codec":"AAC","pid":258}]}}"#,
        );
        let UriEvent::AudioInfo { tracks } = &d.events[0] else {
            panic!("audioInfo expected");
        };
        assert_eq!(tracks[0].pid, None);
        assert_eq!(tracks[1].pid, Some(258));
    }

    #[test]
    fn captured_source_info_programme_tracks_land_without_events_or_identity() {
        // The exact subscription message captured on the 4.5 set: the track list
        // sits in `sourceInfo.programInfo[0].audioTrackInfo`, the entry carries no
        // `index`, and the media id is nested inside `sourceInfo` itself.
        const CAPTURED_SOURCE_INFO: &str = r#"{"sourceInfo":{"numPrograms":1,"seekable":true,"trickable":true,"startDate":-1,"rotation":0,"programInfo":[{"duration":90000,"numAudioTracks":1,"audioTrackInfo":[{"bitRate":0,"codec":"aac","profile":"lc","level":2,"sampleRate":48,"channels":1,"pid":257,"ctag":-1,"audioType":0,"trackId":-1,"immersive":"none","periodStart":0}],"numVideoTracks":1,"videoTrackInfo":[{"angleNumber":0,"codec":"h264","profile":"high","level":4.1,"frameRate":24,"pid":256,"ctag":-1,"trackId":-1,"orgCodec":"h264","width":1280,"height":720,"periodStart":0}],"numSubtitleTracks":0,"subtitleTrackInfo":""}],"mediaId":"m1"}}"#;
        let d = decode(CAPTURED_SOURCE_INFO);
        assert_eq!(d.source_tracks.len(), 1);
        assert_eq!(d.source_tracks[0].codec, "aac");
        assert_eq!(d.source_tracks[0].channels, 1);
        assert_eq!(d.source_tracks[0].pid, Some(257));
        assert_eq!(
            d.source_tracks[0].index, 0,
            "no index in the capture: the list position is the fallback"
        );
        assert!(!d.source_tracks[0].selected);
        assert!(
            d.events.is_empty(),
            "sourceInfo is metadata, never a playback event: {:?}",
            d.events
        );
        // The nested sourceInfo mediaId is not adopted, and does not conflict.
        assert!(d.media_id.is_none(), "the nested mediaId stays unread");
        assert!(!d.identity_conflict);
        // An outer identity stands untouched beside the nested one.
        let outer = decode(
            r#"{"mediaId":"owner","sourceInfo":{"programInfo":[{"audioTrackInfo":[{"codec":"aac","channels":1,"pid":257}]}],"mediaId":"m1"}}"#,
        );
        assert_eq!(outer.media_id.as_deref(), Some("owner"));
        assert!(!outer.identity_conflict);
        assert_eq!(outer.source_tracks.len(), 1);
        assert!(outer.events.is_empty(), "{:?}", outer.events);
        // A refused message keeps none of the programme tracks either.
        let refused = decode(
            r#"{"returnValue":false,"sourceInfo":{"programInfo":[{"audioTrackInfo":[{"codec":"aac","channels":1,"pid":257}]}]}}"#,
        );
        assert!(refused.refused());
        assert!(refused.source_tracks.is_empty());
    }

    #[test]
    fn programme_tracks_union_in_programme_then_track_order() {
        let d = decode(
            r#"{"sourceInfo":{"programInfo":[{"duration":90000,"audioTrackInfo":[{"codec":"ac3","channels":6,"pid":301},{"codec":"aac","channels":2,"pid":302}]},{"duration":90000,"audioTrackInfo":[{"codec":"dts","channels":6,"pid":303}]}]}}"#,
        );
        let pids: Vec<Option<i64>> = d.source_tracks.iter().map(|t| t.pid).collect();
        assert_eq!(pids, [Some(301), Some(302), Some(303)]);
        let codecs: Vec<&str> = d.source_tracks.iter().map(|t| t.codec.as_str()).collect();
        assert_eq!(codecs, ["ac3", "aac", "dts"]);
        let indices: Vec<i64> = d.source_tracks.iter().map(|t| t.index).collect();
        assert_eq!(
            indices,
            [0, 1, 2],
            "with no index stated, the fallback is the position in the unioned list"
        );
        assert!(d.events.is_empty(), "{:?}", d.events);
    }

    #[test]
    fn empty_or_malformed_programmes_keep_the_direct_and_top_level_shapes() {
        let direct = r#"{"index":0,"codec":"DTS","channels":6,"pid":257}"#;
        for payload in [
            // No programInfo at all: the pre-existing direct shape, unchanged.
            format!(r#"{{"sourceInfo":{{"audioTrackInfo":[{direct}]}}}}"#),
            // Empty programInfo must not mask the direct shape.
            format!(r#"{{"sourceInfo":{{"programInfo":[],"audioTrackInfo":[{direct}]}}}}"#),
            // Programmes without a usable list (absent key, empty list, a
            // non-array list, a non-object programme, a non-object entry)
            // yield nothing and fall through to the direct shape.
            format!(r#"{{"sourceInfo":{{"programInfo":[{{}},{{"audioTrackInfo":[]}},{{"audioTrackInfo":"none"}},"junk",{{"audioTrackInfo":[42]}}],"audioTrackInfo":[{direct}]}}}}"#),
            // A non-array programInfo is ignored the same way.
            format!(r#"{{"sourceInfo":{{"programInfo":{{"audioTrackInfo":[{{"codec":"AAC","channels":2,"pid":258}}]}},"audioTrackInfo":[{direct}]}}}}"#),
        ] {
            let d = decode(&payload);
            assert_eq!(d.source_tracks.len(), 1, "{payload}");
            assert_eq!(d.source_tracks[0].codec, "DTS", "{payload}");
            assert_eq!(d.source_tracks[0].pid, Some(257), "{payload}");
            assert!(d.events.is_empty(), "{payload}: {:?}", d.events);
        }
        // Programme tracks that do yield win over a direct list instead of
        // double-counting the same tracks in both shapes.
        let both = decode(
            r#"{"sourceInfo":{"programInfo":[{"audioTrackInfo":[{"codec":"AAC","channels":2,"pid":301}]}],"audioTrackInfo":[{"codec":"DTS","channels":6,"pid":257}]}}"#,
        );
        assert_eq!(both.source_tracks.len(), 1);
        assert_eq!(both.source_tracks[0].codec, "AAC");
        assert_eq!(both.source_tracks[0].pid, Some(301));
        // The top-level shape still serves when neither sourceInfo list yields.
        for payload in [
            r#"{"audioTrackInfo":[{"index":0,"codec":"AAC","channels":2,"pid":258}]}"#,
            r#"{"sourceInfo":{"programInfo":[],"audioTrackInfo":[]},"audioTrackInfo":[{"index":0,"codec":"AAC","channels":2,"pid":258}]}"#,
        ] {
            let d = decode(payload);
            assert_eq!(d.source_tracks.len(), 1, "{payload}");
            assert_eq!(d.source_tracks[0].pid, Some(258), "{payload}");
        }
        // Nothing usable anywhere: an empty list and no events, never a panic.
        for payload in [
            r#"{"sourceInfo":{"programInfo":[{"audioTrackInfo":[]}]}}"#,
            r#"{"sourceInfo":{"programInfo":"junk"}}"#,
            r#"{"sourceInfo":"junk"}"#,
        ] {
            let d = decode(payload);
            assert!(d.source_tracks.is_empty(), "{payload}");
            assert!(d.events.is_empty(), "{payload}: {:?}", d.events);
        }
    }

    #[test]
    fn captured_native_text_tracks_land_beside_the_audio_list() {
        // The device capture that proves native text rendering (LG G5/webOS 25,
        // file `04a78e19…`): four embedded TEXT tracks the pipeline itself
        // exposes, in `sourceInfo.programInfo[0].subtitleTrackInfo`, beside the
        // audio list the mapping already reads.
        const CAPTURED: &str = r#"{"sourceInfo":{"numPrograms":1,"programInfo":[{"duration":90000,"numAudioTracks":2,"audioTrackInfo":[{"codec":"dts","channels":6,"language":"en","pid":257},{"codec":"ac3","channels":6,"language":"it","pid":258}],"numSubtitleTracks":4,"subtitleTrackInfo":[{"trackNum":0,"language":"en","type":"text","periodStart":0,"languageName":"English"},{"trackNum":1,"language":"en","type":"text","periodStart":0,"languageName":"English"},{"trackNum":2,"language":"it","type":"text","periodStart":0,"languageName":"Italian"},{"trackNum":3,"language":"it","type":"text","periodStart":0,"languageName":"Italian"}]}],"mediaId":"m1"}}"#;
        let d = decode(CAPTURED);
        assert!(d.source_info_seen, "the message carried sourceInfo");
        assert_eq!(d.source_tracks.len(), 2, "the audio list is untouched");
        assert_eq!(
            d.source_subtitles,
            [
                SubtitleTrackInfo {
                    track_num: 0,
                    language: "en".into(),
                    track_type: "text".into(),
                    language_name: "English".into(),
                },
                SubtitleTrackInfo {
                    track_num: 1,
                    language: "en".into(),
                    track_type: "text".into(),
                    language_name: "English".into(),
                },
                SubtitleTrackInfo {
                    track_num: 2,
                    language: "it".into(),
                    track_type: "text".into(),
                    language_name: "Italian".into(),
                },
                SubtitleTrackInfo {
                    track_num: 3,
                    language: "it".into(),
                    track_type: "text".into(),
                    language_name: "Italian".into(),
                },
            ],
            "four text tracks, trackNum 0..3, en/en/it/it"
        );
        assert!(d.events.is_empty(), "sourceInfo is metadata, never an event: {:?}", d.events);
        assert!(!d.identity_conflict);
    }

    #[test]
    fn empty_subtitle_string_is_seen_with_no_tracks_and_programmes_union() {
        // The PGS capture's shape: `subtitleTrackInfo:""` states that the
        // pipeline exposes no subtitles — seen, with an empty list, so the
        // caller falls back to its own overlay instead of waiting forever.
        let pgs = decode(
            r#"{"sourceInfo":{"numPrograms":1,"programInfo":[{"numSubtitleTracks":0,"subtitleTrackInfo":""}],"mediaId":"m1"}}"#,
        );
        assert!(pgs.source_info_seen);
        assert!(pgs.source_subtitles.is_empty(), "{:?}", pgs.source_subtitles);
        // A sourceInfo object with no subtitle field at all reads the same.
        let bare = decode(r#"{"sourceInfo":{"numPrograms":1,"programInfo":[{"duration":90000}]}}"#);
        assert!(bare.source_info_seen);
        assert!(bare.source_subtitles.is_empty());
        // No sourceInfo at all: not seen, so nothing decides yet.
        let none = decode(r#"{"playing":true,"mediaId":"m1"}"#);
        assert!(!none.source_info_seen);
        assert!(none.source_subtitles.is_empty());
        // Multiple programmes union in programme-then-track order, with the
        // list position as the fallback trackNum where none is stated.
        let multi = decode(
            r#"{"sourceInfo":{"programInfo":[{"subtitleTrackInfo":[{"language":"en","type":"text"}]},{"subtitleTrackInfo":[{"trackNum":7,"language":"it","type":"text","languageName":"Italian"},{"trackNum":8,"language":"fr","type":"image","languageName":"French"}]}]}}"#,
        );
        assert!(multi.source_info_seen);
        let nums: Vec<i64> = multi.source_subtitles.iter().map(|t| t.track_num).collect();
        assert_eq!(nums, [0, 7, 8], "fallback numbering continues across programmes");
        assert_eq!(multi.source_subtitles[2].track_type, "image", "the type is kept verbatim");
        // The direct and top-level shapes still serve.
        let direct = decode(
            r#"{"sourceInfo":{"subtitleTrackInfo":[{"trackNum":2,"language":"it","type":"text"}]}}"#,
        );
        assert_eq!(direct.source_subtitles.len(), 1);
        assert_eq!(direct.source_subtitles[0].track_num, 2);
        let top = decode(r#"{"subtitleTrackInfo":[{"trackNum":1,"language":"en","type":"text"}]}"#);
        assert_eq!(top.source_subtitles.len(), 1);
        assert!(
            top.source_info_seen,
            "the top-level shape answers too: the pump may decide on it"
        );
        // A refused message keeps none of it (the audio rule, mirrored).
        let refused = decode(
            r#"{"returnValue":false,"sourceInfo":{"programInfo":[{"subtitleTrackInfo":[{"trackNum":0,"language":"en","type":"text"}]}]}}"#,
        );
        assert!(refused.refused());
        assert!(refused.source_subtitles.is_empty());
        assert!(!refused.source_info_seen);
    }

    #[test]
    fn track_selected_needs_type_and_index() {
        assert_eq!(
            decode(r#"{"trackSelected":{"type":"audio","index":2}}"#).events,
            [UriEvent::TrackSelected {
                kind: TrackKind::Audio,
                index: 2
            }]
        );
        assert!(decode(r#"{"trackSelected":true}"#).events.is_empty());
        assert!(decode(r#"{"trackSelected":{"type":"subtitle","index":0}}"#).events.is_empty());
    }

    #[test]
    fn scrub_removes_urls_and_tokens_but_keeps_vocabulary() {
        let text = scrub_text("Denied method call load for com.webos.media.client.plxprobe at http://h/v.mkv?ApiKey=SECRET");
        assert!(!text.contains("SECRET"), "{text}");
        assert!(text.contains("com.webos.media.client.plxprobe"), "{text}");
        assert!(text.contains("<url>"), "{text}");
        assert_eq!(scrub_text("Audio Codec Not Supported"), "Audio Codec Not Supported");
    }

    #[test]
    fn named_client_name_is_the_granted_family_not_the_app_id() {
        assert_eq!(NAMED_CLIENT_NAME, "com.webos.media.client.nativejelly");
        assert!(NAMED_CLIENT_NAME.starts_with("com.webos.media.client."));
        assert_ne!(NAMED_CLIENT_NAME, nj_base::paths::app_id());
    }

    #[test]
    fn media_id_debug_never_prints_the_identity() {
        assert_eq!(format!("{:?}", MediaId::from("SECRETID")), "MediaId(<opaque>)");
    }
}
