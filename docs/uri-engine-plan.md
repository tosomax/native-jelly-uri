# URI playback engine (opt-in): design and work split

Status: plan. Nothing here is built yet. Written 2026-12-12, against `main` at `ddc1f6a`.

## Goal

Add a second playback backend that hands an **original file's URL** to the television's own media
pipeline (`com.webos.media` → `starfish-media-pipeline`), so that on a set where
[dts_restore_plus](https://github.com/josippapez/dts_restore_plus) supplies DTS/TrueHD to the LG
player, the **TV's** pipeline emits the bitstream (DTS 5.1, DTS-HD MA, DTS:X, TrueHD/Atmos).
Opt-in, per install, off by default.

Two things this repository does that the reference implementation (Plyn) does not, and they are the
reason this work exists:

1. **Files with several audio tracks are played, not refused.** The service's `audioInfo` list can
   order tracks differently from the container; we map them at runtime and verify the choice,
   instead of declining the file (Plyn declines: "several audio tracks on the exported window").
2. **Files with subtitles are played, not refused.** This repository always draws subtitles itself
   (libass / bitmap overlay above the video plane), which is independent of who decodes the video.
   With a clock taken from the service, the same renderer works over a URI play (Plyn declines: no
   URI play with subtitle streams).

## Why not the existing feed path

The buffer-feed path already bitstreams DTS and TrueHD on **webOS 6** only:
`es_carrier.rs` is hard-gated on `MEASURED_MAJOR = 6` (`rust-modules/src/player/es_carrier.rs:79`),
the ES swap interposer speaks `liblxa`'s ioctl (`src/es_swap.c`), and a test asserts major 25 is
never armed (`es_carrier.rs:568`). On webOS 25 the sink is `libgstlgaudiosink` + `aud_hal`, which
accepts integer PCM only, and the HD carrier needs an `/dev/earc_route` lease from a kernel module.
A sandboxed app cannot take that path (dts_restore_plus's own documentation says so, and names Native
Jelly). The TV pipeline is therefore the only route to DTS-HD/X on webOS 25 — the same route Moonfin
and the official Plex app take.

What the feed path *can* still do on webOS 25 is the **DTS 5.1 core**: pack the 48 kHz core as IEC
61937 inside a 16-bit stereo PCM stream and declare PCM, which needs no privilege at all
(`webos25/docs/PASSTHROUGH.md`, "DTS core over optical"). This repository already implements that
packing; it is gated with the rest of the bitstream work on webOS 6 and has never been tried on the
new stack. That is a separate, smaller workstream (`audio/core-webos25`), tracked outside this plan
because it touches the feed path, and it is worth having regardless: it is the fallback that gives a
receiver `DTS` with no root and no patch.

## The playable URL

The app already builds exactly what the TV's pipeline needs, and measurement backs it: on Jellyfin 12
only the header form (`Authorization: MediaBrowser … Token=`) and the query form `ApiKey=` are
accepted (`?api_key=` and `X-Emby-Token` answer 401; measured, `docs/jf-spikes.md` S1). The URL is

```
{origin}/Videos/{itemId}/stream.{ext}?static=true&MediaSourceId={msid}&PlaySessionId={psid}&ApiKey={token}
```

built today by `jf/convert.rs` (`part_key`), `jf/playback.rs` (PlaySessionId) and appended last by
`direct_play_url` — the same shape Plyn uses with `X-Plex-Token`. **No local proxy is needed for
authentication.** `static=true` is also what makes the server answer `206` with `Accept-Ranges`, which
the pipeline needs for seeking. Two cases stay out of reach and are gates already: a server that
demands exotic `RequiredHttpHeaders` (the app withdraws direct play for those), and a self-signed or
bare-IP HTTPS origin, which the TV's own fetch cannot be told to trust. Plain HTTP on the LAN is the
common case and works.

## Non-goals

- The app **never** installs kernel modules and **never** patches the TV. If a module is present, we
  may use it exactly as `docs/lossless-audio.md` already describes for HBR.
- No server-side changes, no Jellyfin plugin, no transcoding decisions beyond "direct play or not".
- No change to the feed path's audio behaviour on webOS 6; it stays as it is.
- No attempt to make `Dolby Vision` work where the TV's demuxer cannot read it (see gates).

## Module boundaries

Every module below owns its files. No two workstreams edit the same file.

```
rust-modules/platform/src/tv/uri/
    mod.rs        transport, LS2 registration ladder, load/subscribe/unload   [core]
    protocol.rs   payload/response shapes, event decoding                     [core]
    window.rs     exported-window create/place/release (SDL_webOS*ExportedWindow) [core]
    client.rs     async facade: start/pause/seek/select_track/stop + events   [core]

rust-modules/src/player/uri/
    mod.rs        re-exports, `PlaybackBackend` selection                    [route]
    session.rs    state machine, timeouts, one-way handoff to feed           [route]
    preflight.rs  gates: direct play, container, DV, rate, opt-in            [route]
    tracks.rs     mapping container tracks <-> service audioInfo (PURE)      [audio]
    clock.rs      service currentTime -> playback clock, seek re-anchor      [core]
    cues.rs       subtitle cue source for URI plays (Jellyfin + file)        [subs]
```

`clock.rs` is owned by core because the state machine and the subtitle overlay both read it.

## Types (contract)

These are the shapes the workstreams agree on. Field names are fixed; the exact types may be
narrowed, not renamed.

```rust
// platform/src/tv/uri/protocol.rs
pub struct ServiceTrack {
    pub index: i64,          // position in the service's own list, what selectTrack takes
    pub codec: String,       // the service's spelling: "DTS", "AC3", "AC3 PLUS", "AAC", "PCM", ...
    pub channels: u32,
    pub lang: String,        // empty when the service does not say
    pub selected: bool,
}

pub enum UriEvent {
    Playing,
    Paused,
    CurrentTime { ms: u64 },
    SeekDone { ms: u64 },
    TrackSelected { kind: TrackKind, index: i64 },
    AudioInfo { tracks: Vec<ServiceTrack> },
    VideoInfo { width: u32, height: u32 },
    BufferingStart,
    BufferingEnd,
    EndOfStream,
    Error { code: i64, text: String },
}

// player/uri/tracks.rs  (PURE, no I/O)
pub struct ContainerTrack { pub ordinal: i64, pub codec: String, pub channels: u32, pub lang: String }
pub enum TrackMapError { CountMismatch, Ambiguous, NoMatch }
pub fn map_tracks(container: &[ContainerTrack], service: &[ServiceTrack]) -> Result<Vec<i64>, TrackMapError>;
//                       ^ result[i] = the service index for container track i
```

## State machine

```
Idle -register-> Registered -window-> WindowReady -load-> Loaded
Loaded -audioInfo-> Mapped -[selectTrack]-> Selected -play-> Playing
Playing <-pause/resume-> Playing
Playing -seek-> Seeking -seekDone+currentTime-> Playing
Playing -endOfStream-> Ended
any failure/timeout -> HandedOff (feed), never back
```

Rules inherited from the TV's service, all observed in the reference implementation:

- `windowId` goes in the **load** payload only. `setWindowId` after load is error 104
  `fail to create AVProxy` — never send it.
- The URI `load` declares **no codec, no DV, no windowType**.
- `mediaId` is taken **only** from the load reply that carries it; not from `reply` of subscribe.
- `subscribe` follows the accepted `load` reply that carries the `mediaId`; `loadCompleted` then arrives on that subscription. Before it on ACB, `notifyForeground` with `connectionId`.
- `playing` without a `play` we sent is a failure, not a success.
- While paused the service sends **no** `currentTime`.
- `seekDone` counts only when uniquely attributable to our seek.
- Close: Luna `unload` **before** unregister (linger ~300 ms), release the window only after the
  release is confirmed.
- Timeouts: registration 10 s, load 15 s, play 10 s, seek 30 s. One retry of `register` as anonymous
  if the named registration is refused (`-1027`).

## Multi-audio mapping (the hard part)

The service lists tracks by its own order, which can differ from the container: a file with
`AAC, AAC, Vorbis, Vorbis` was listed as `AAC, Vorbis, AAC, Vorbis` by the service, so a naive
`index = container ordinal` picked the wrong track and the service answered
`200 Audio Codec Not Supported`.

Strategy, in order:

1. Normalize both lists to a descriptor `(codec class, channels, lang)`; codec class folds the two
   spellings (`dca` → DTS, `ec-3` → AC3 PLUS, `truehd` → TRUEHD).
2. Different lengths → `CountMismatch` → the play goes to feed (no guessing).
3. Match on the descriptor. Groups of identical descriptors are matched **in declaration order
   within the group**, which is stable for a given file.
4. If more than one assignment survives (a genuine tie between different descriptors) → `Ambiguous`
   → feed.
5. Never trust the mapping blindly: after `selectTrack`, require `TrackSelected { kind: Audio,
   index }` matching what we asked. A mismatch is a failure → feed.
6. Track already selected (`selected: true` on the requested service index and the descriptors
   agree) → send no `selectTrack`.
7. Hot switch between two tracks of a different codec class: pause, `selectTrack`, verify, resume.
   If verification fails, stop and hand off at the current position.

The state machine keeps the *container* ordinal as its identity; the service index is a derived
value that is always verified. Plex's implementation refuses step 1–4 entirely; that is the
difference we are buying.

## Subtitles

- **Embedded text drawn by the TV itself (measured on the G5, webOS 25, build 0.13.0):** when
  `sourceInfo.subtitleTrackInfo` exposes the selected embedded track as a text track, the TV
  pipeline renders it natively (`selectTrack type=text` + `setSubtitleEnable`, `kind=text` in
  the diagnostics) and no cue fetch happens — at the cost of the app's styling. Only when the
  pipeline does not expose it (empty/unmatched `subtitleTrackInfo`, or a refused native
  command) does the app fall back to fetching the selected Jellyfin stream as text
  (ASS/SRT/VTT via the server's subtitle endpoint, bounded worker fetch) through the existing
  libass path. Sidecar text picks always take the app path.
- **PGS is the app overlay:** the raw PGS bytes are fetched (bounded, on a worker) and installed
  as a `player::uri::pgs` source decoded through the existing bitmap path over the TV picture,
  so the play stays on the TV pipeline. VobSub/DVB are not carried in URI and decline to feed.
- Embedded cues are **not** ordinarily extracted by a local FFmpeg demux of the media file
  (supersedes the earlier "demux only the subtitle stream" line): the ordinary transports are
  the two bullets above — native TV text where `subtitleTrackInfo` exposes the track, else the
  Jellyfin subtitle endpoint fetched on a bounded worker (PGS raw bytes ride the same worker
  into the app overlay). `cues::plan` never plans a local demux (`allow_local_demux` stays off
  in this lane, and a `LocalDemux` source would be declined as unobtainable); it remains an
  explicit-flag last resort in `player::uri::cues`, not a URI-lane path. If the endpoint
  refuses the asked-for subtitle, the play hands off to feed (`subtitle-unobtainable`) rather
  than playing without it.
- Time: `UriClock` (service `currentTime` interpolated with the monotonic clock, frozen on pause,
  re-anchored after `seekDone` + the first `currentTime`). The renderer keeps its current interface:
  it asks for the playhead and for seek targets, so only the source of those two facts changes.
- If the viewer selects a subtitle we cannot obtain, the play goes to feed. Silent subtitle loss is
  not acceptable.

## Gates (preflight)

URI is offered only when **all** hold: opt-in on; the play is a direct play of the original file
(no server conversion); container is `.mkv`/`.mp4`/`.m4v`; playback rate is 1×; no audio enhancement
(loudness normalisation) is on; the video codec is one the TV decodes; a Dolby Vision file is
offered only where the TV's demuxer carries it (MKV from webOS 10.3, or non-MKV). Audio and subtitle
counts are **not** gates any more — that is the point of this work.

**Owner decision (supersedes the D5 decline below):** the `dts_restore_plus`
patch is **not** a gate at any tri-state value. "I have root and
`dts_restore_plus` installed: the opt-in is fine on a TV like mine." `DtsSupport`
remains a diagnostic fact (T15 basis, settings line); the play is offered on
opt-in plus the real gates, at `Unknown` and `PatchPresent` alike. The user
chooses; the patch is diagnosed, not required.

**The target set is a rooted TV with `dts_restore_plus` installed**, and the owner accepts that the
opt-in is the whole of the safety story. So the patch is a documented prerequisite, not a gate: the
presence of the patch (`avdec_truehd` / `adecswitch` / `avdec_dca` above zero in `gstcool.conf`, or a
`TRUEHD` row in the device table — this repository already parses both, `devcaps.rs:680-716`) is used
to word the setting and to write one diagnostics line (`audio: dts_restore detected=yes|no`), and for
nothing else. A stock set is not protected from the opt-in and does not need to be: without the patch
the TV's own player simply answers what it always answered, and the play looks exactly like a feed
play with a possibly silent track — which is why the switch carries the same caution text `Direct
Play` uses when forced.

### Dolby Vision Profile 7: a choice, not a wall

A Profile 7 file (dual layer, convertible) cannot give both its picture and its sound on either
lane, so the gate below is a **policy the viewer chooses**, behind the TV-player opt-in:

- **Profile 8 converted in the library** (single-layer 8.1, an HDR10 base carrying Dolby Vision):
  both. The TV's demuxer carries the DV (the container/firmware evidence in the gates is
  unchanged by this policy), and the TV's player can pass DTS:X — Dolby Vision *and* DTS:X in one
  play. This is the way to have both, and it is a property of the file in the library, not of a
  setting here.
- **Profile 7, as the file stands in the library**: choose one. The app's player (the default,
  today's behaviour) converts it to 8.1 and shows Dolby Vision, but the sound a receiver gets
  there is the file's DTS core only — no DTS:X. The TV's player was expected to show the HDR10
  base layer instead, and can pass DTS:X to a receiver.
- The choice is per profile (`Settings → Playback → Dolby Vision: app player | TV player`),
  persisted like the other preferences, and **frozen at the resolve** beside the TV-player
  opt-in: flipping it mid-play re-prices the next play, never this one.
- Both directions are told on the Info line: a declined Profile 7 play names the app's player
  keeping Dolby Vision ("the TV player would show HDR10"), and a live TV play chosen by the
  policy names its HDR10 picture. The decline log line stays in the closed vocabulary
  (`uri: declined (dolby-vision)`).

**Measured on the G5 afterwards (webOS 25, build 0.13.0, 2026-12-15/16):** a P7 MKV
(bl_compat=6, el=1) played by the TV player logged `NL_DOLBYVISION_INFO` with
`is_stream_play_as_dolby_vision:true` / `dolby_vision_profile:7` and `hdrType:"DolbyVision"`,
with the viewer confirming Dolby Vision at the TV and DTS:X at the AVR — so on that set the
TV-player play gave both, unconverted. The "would show HDR10" premise is a static reading
(webOS 10.3) that this measurement supersedes **for the G5**; the frozen policy, its Info copy
and its tests still carry the older wording (see `docs/dolby-vision.md`, "Choosing a player").
Changing the copy or the default on measured sets is a follow-up product decision, not done
here. For P8 in URI on the G5, declaration + TV-player play are measured; no
`NL_DOLBYVISION_INFO` P8 line was captured, so no panel-state claim is made for P8 from it.

This supersedes the "a Profile 7 file stays on feed" rule in the v2 corrections (§5) for a viewer
who chose the TV's player; for the default (app player) nothing changed.

## Handoff

At most one handoff per play, from URI to feed, at the current position, after the service is
released. Feed never hands off to URI. A failure of the feed after a handoff ends the play normally
(it does not loop).

## Settings

One switch, install-wide, default off: `Settings → Video & playback → Play with the TV's own player
(experimental)`, with the same three-line caution `Direct Play` uses when forced. Diagnostics print
one line per play with a fixed vocabulary (`uri: load ok`, `uri: map ok tracks=3`,
`uri: declined (reason)`, `uri: handed off (reason)`), so a tester can paste one line per symptom.

## CI

No local builds. Every workstream pushes a branch and verifies through Actions:

- `quick.yml` (to be added): `host-lint` + `host-unit-default` on `uri/**` branches, 1–3 min.
- `CI` (existing): full gate, run before merge.
- `build + verify` (existing): debug `.ipk` at milestones, installed by hand on the TV.

## Acceptance on the owner's set (LG G5, webOS 25)

Each check is a pass/fail with a log line and, where relevant, what the AVR shows.

1. Opt-in off → every play behaves exactly as today (no `uri:` line).
2. Opt-in on, single-audio MKV, DTS → `uri: load ok` … AVR shows `DTS`.
3. Opt-in on, MKV with DTS-HD MA/X and 3 audio tracks → correct track after selection, AVR shows
   `DTS:X` (requires the patch's HD mode and Pass Through).
4. Same file, subtitle selected → subtitles on screen, in sync after a seek backwards and forwards.
5. Pulling the network during a URI play → one `uri: handed off` and the feed resumes at the
   current position; no loop.

## Licensing

GPL-3.0-or-later, like this repository. `rust-modules/platform/src/tv/uri/*` is written from the
protocol behaviour, not copied: the reference implementation's `uri_protocol` and `register_ladder`
are close enough to be adapted rather than transcribed, and its `route` logic does not apply here.
Where a quirk is inherited (error 104, track reordering, `seekDone` attribution), the code comments
name the observed behaviour and the source.

## Corrections after review (v2) — this section supersedes the text above where they conflict

A design review (independently run, 12 Dec) rejected v1 as not implementable. The blocking findings,
and the rules that replace the earlier ones:

**1. The URI session needs an owner and a latch.** `start_bufferfeed_inner` is the entry point of
*every* load: `reload_at` and `switch_audio_native` return to it, so "branch here" would make every
seek a fresh URI load, and `teardown` treats "no Engine" as "nothing to close" (`engine.rs:2313`), so
BACK would never `unload` and the system pipeline and window would stay alive. Therefore: a
`SessionKind::{Feed, Uri}` in the adapter; `UriSession::stop()` = unload → fence → destroy, called by
`teardown`; a `uri_tried` latch on `PlaybackSession` read **before** the branch; and in URI no
`reload_at` (a reload is stop + start under the same latch).

**2. The `SHARED` contract is part of the design, not an afterthought.** Today `playpos_ns`,
`dur`, `seen_frame` and `ended` have one writer each (the demux and `sf_on_event` type 0). The
Jellyfin reporter needs both, `ended` needs `dur>0`, the HUD and subtitles read `playpos_ns`. URI
must: write `SHARED.playpos_ns` on every `CurrentTime`; take duration from the route's runtime;
set `seen_frame` on the first `VideoInfo`; set `ended` on `EndOfStream`; and start the normal
timeline thread. **Without this, the first device test shows a spinner and nothing else.**

**3. Track duplicates are `Ambiguous`, never "declaration order".** If two rows share a normalized
descriptor, the service's order is exactly the thing that cannot be trusted, and the real-world case
is two tracks with an empty language. So: a group of identical descriptors of size > 1 → decline to
feed, always. `Declaration order` is removed as a tie-breaker. The service's current track is
`audioInfo.track`, not a per-track `selected` flag. And a reload is **not** an alternative to
`selectTrack`: a URI load does not preselect a track, so the tracked choice must be made at startup
(cost of a wrong choice there is one failed play), and a hot switch is allowed only between
*different* descriptors, confirmed by the `audioInfo` that follows.

**4. The gate that makes the feature work, and its opposite.** On webOS 25 LG ranks DTS at 0 and this
repository trusts `dts_restore` only behind a developer trigger, so in a release build the route
converts DTS and no URI play is ever offered. Conversely, a *partial* patch makes the app believe
there is a decoder while the TV pipeline has none: silence with no error. URI therefore needs its own
predicate, separate from the feed's trust: fresh `getSoundOutput` (reuse `receiver_ready`), an
`edidType` that contains `dts`, and the patch markers. Anything ambiguous → decline and log it.

**5. Gates on the display path and on the firmware.** Without a confirmed binding the play produces a
picture-less silence with no error, so URI is offered only on a firmware that has shown one (table, not
inference) and never on a major nobody has run (webOS 26 / major 11 is excluded until it is). The
exported window is a C singleton created by `with_window_id` (`engine.rs:1330`): `window.rs` must
*use* that owner, never `dlopen` a second one. Dolby Vision: a Profile 7 file stays on feed; an MKV
before webOS 10.3 stays on feed.

**6. Startup sequence.** Handle: resume (**play first, then seek** once `playing` lands — device
evidence on webOS 25: a seek sent in `Loaded`, before any play, never emits
`seekDone`/`currentTime` and times out into the feed handoff, while a seek in `Playing` lands;
the first frames may start at 0 briefly), a deadline on `audioInfo`, a
video-only file (no audio tracks), `SourceInfo`/duration carried to the route, and `loadCompleted`
arriving inside the load reply. The ACB ordering in v1 was written backwards; follow the spec's order.

**7. Subtitles: no local demux of the media file.** Reading "only the subtitle track" is still a full
file read for the whole duration (containers are not indexed per track) and doubles egress. Use the
server's subtitle endpoint for text tracks, embedded ones included (to be measured, not assumed) and
the same endpoint for bitmap formats; the local demux path is a last resort behind a flag. Cues are
tagged by the Jellyfin `Index`, not by a demux ordinal. The clock needs concrete numbers: interpolate
with a ceiling, freeze on pause/buffering/seek, re-anchor on `seekDone` + the first `currentTime`,
invalidate the rendered frame when the anchor moves.

**8. Registration ladder.** A refused `load` ("Denied method call") is also a rejected rung, not only
`-1027`; both close the named registration and retry anonymously, once.

**9. The seam is synchronous.** `VideoSink` is Starfish-shaped and `load` blocks; there is no async
executor in a main-thread + pump player. Keep three window verbs and a `poll()` the pump calls; no
"async facade".

**10. Security.** Never log a URL (it carries `ApiKey=`). Gate the origin: plain HTTP on the LAN, or
HTTPS with a publicly valid certificate; a self-signed or bare-IP HTTPS origin is declined before
load, because the TV's own fetch cannot be told to trust it.

**11. Acceptance is measurable.** Every check names a `uri:` log line and, where applicable, a
tolerance in milliseconds; the network-failure check is split in two (brief drop; server down), since
a feed cannot resume against a server that is gone.

**Consequence for the work split.** "Multi-audio" is not a pure mapping function any more: the
mapping may decline, and the decline is a product behaviour. The module keeps its signature, but
`Ambiguous` is now the expected answer for duplicate descriptors and must be exercised by a test that
v1 would have passed with a wrong index.

## v3 — what the brainstorming added (12 Dec)

An independent brainstorming pass (different model, same inputs) produced four changes worth taking and
one alternative worth recording.

**1. Audio identity is richer than we assumed.** The service's `sourceInfo` carries
`audioTrackInfo` (codec, PID, language, channels) and `audioInfo` names the *selected* track. On the
device an `audioInfo` report carries only that one current track (often no codec or channels at all):
the session expands it onto the `sourceInfo` rows — marking the reported index selected — before
confirming or mapping, so the service list and the source list line up (an explicit multi-track
`audioInfo`, where a firmware sends one, is kept exactly as sent). A PID,
where present, is an exact key: when both sides have one, the map is decided by PID and the
descriptor matching only covers tracks without it. That turns "identical descriptors" from a guess
into a rarity. `ContainerTrack` and `ServiceTrackView` therefore grow `pid: Option<i64>`, and the
mapping prefers it. The verification after `selectTrack` also stops trusting the index alone: the
`audioInfo` that follows must agree on codec/channels/language for the chosen index.

**2. The clock needs epochs, and the reported position must not be interpolated.** Concretely: a
monotone anchored interpolation `pos = last_ms + (mono − t)`; staleness ceiling ~2 s after which it
freezes and logs (never free-runs); a ±2% slew below 150 ms of error, a snap above 500 ms; on pause,
freeze at the `paused` event; on resume, re-anchor on the first `currentTime`; on seek, start an
epoch — every sample received before the attributed `seekDone` is discarded, the floor is reset only
there. Duration comes from `sourceInfo`/metadata, never from `currentTime`. To Jellyfin we report the
last **confirmed** sample, not the interpolated one. A backwards jump over 2 s with no seek of ours is
a reload inside the service: re-anchor and log it.

**3. The handoff can be prepared, not improvised.** While the URI play is alive, the feed's demux can
already be opened and seeked to the target position (~1–2 s before the last confirmed sample): it
touches only our own HTTP client, never `com.webos.media`. After `Released`, only the Load remains.
The handoff is complete at the feed's first `seen_frame`, and the old window is destroyed first (two
video planes flicker).

**4. The subtitle overlay has local precedent, on this very firmware.** In buffer-feed the app already
composites its HUD and cues over an exported window on webOS 25, and the URI mode's own tests on
webOS 26 measured app overlays composited over the pipeline's picture. So the topology is not
speculative — what is unmeasured is the same overlay above a pipeline in *another* process on webOS
25. The first device probe is therefore cheap: a URI play with an opaque HUD rectangle and a fake cue.
If it fails, the fallbacks in order: shrink the video's dst rect and keep a band for cues; let the
service draw the **embedded text** tracks (`selectTrack text` + subtitle enable, losing our styling);
a separate subtitle window; and only last, hand off to feed.

Additionally, the service's own **text subtitle** path is recorded as an option: it costs the styling,
the position offset and the "Off" case the app controls, so it is a fallback, not the design.

**Recorded, not adopted: local remux/HLS.** A server inside the app that remuxes the original to one
audio track in the chosen order, with cues as a WebVTT rendition and the DTS bitstream untouched,
removes the track-mapping problem, the reordering problem and the overlay dependency in one move. It
also adds an HTTP server, an index and its own seek semantics to a player that has none — a project of
its own. It stays on the table if the mapping or the overlay prove unworkable on the device.

## v4 — product requirements (independent product review)

This section supersedes "Acceptance on the owner's set" below. A product-focused review (separate
model, separate brief) found that the design's weakest point was not the plumbing but **legibility**:
the feature fails silently, and a silent failure is what makes the owner go back to Moonfin.

**R1 — the active player is always visible. This is a hard requirement, not a nicety.** On every OSD
appearance, a badge (`Player: TV` / `Player: app`, absent when the playing backend is unknown), and
in the Info panel the human reason for a decline. **What is actually shown today** (only while the
TV-player opt-in frozen at this play's resolve is on): (a) a preflight gate re-derived at Info time
— not-direct-play (the server converted this video), container, firmware unproven, origin not
offered (today this app hands the TV only plain-HTTP files), rate, audio enhancement, video codec,
Dolby Vision; (b) a runtime handoff reason — the session's T13 latch copied in the handoff frame,
or the pump's outcome mapping for the stop-shaped handoffs that emit no T13 (a sidecar subtitle
fetch that fails *during* a TV-player play arrives this way as subtitle-unobtainable). **Not shown
in Info today:** a missing or partial `dts_restore_plus` patch (there is no patch-not-detected Info
line; the patch is not a gate — see R3), a selected subtitle already unobtainable *before* the play
starts (that declines to the feed at the choice point, log only, no Info line), and the opt-in-off
case (silent by design). A startup audio-track mapping decline (ambiguous / count mismatch / no
match) hands off stop-shaped as `track-map` with no T13, so Info today shows only the generic
service-error sentence for it, not the specific map phrases held in the tables. Same facts as the
`uri:` log line, translated: five seconds to answer "TV player or feed?" and five to answer "why not?".
**Implemented:** badge in `appkit::player_hud::draw_engine_badge` (top-right chip, drawn inside `draw_hud` so it lives and leaves with the OSD, absent when `which()` is unknown) fed by `SHARED.dg_engine_kind` from `PlayerAdapter::which()`; Info reason line in `appkit::info_panel` from `player::engine_badge::tv_reason_line` (exhaustive `RuntimeReason`/`Decline` phrase tables, runtime wire copied from the diag T13 latch in the pump's handoff frame, with the outcome mapping as the fallback for stop-shaped handoffs).

**R2 — one switch, not one per format.** The benefit is a property of the file and the preflight knows
it better than the viewer. In `Video & playback`, worded to name the audio and to promise the
fallback ("if the TV won't take the file, the app picks up again"), never to promise a bitstream.

**R3 — honesty without paternalism.** Under the switch today, the TV-player picker's detail appends
only the bare fact `audio: dts_restore detected=yes/no`. **TODO (not implemented):** a localized
explanatory Settings sentence for the not-detected case exists in no locale; do not document the old
promised sentence ("the TV will do what it always did") as shown anywhere — without a working patch
a DTS track in the TV player can play silently, and the switch copy says so. No gate, no modal, no
nagging: the switch stays available regardless of detection.

**R4 — degradation rule.** If the viewer would lose receiver passthrough or a subtitle they asked
for, one non-blocking OSD line, once. If the outcome is identical (AAC stereo, PCM, rate ≠ 1×), degrade
silently: Info only.

**R5 — no uncertain state without a deadline.** Every timeout ends in a handoff at the current
position. Perceived budget ≤ ~12 s even through the full registration ladder. Never two handoffs,
never a spinner that becomes silence.

**R6 — the ten daily behaviours must be indistinguishable from feed**: resume (play, then seek
once `playing` lands — a pre-play seek never confirms on device), next episode (full teardown
before, quarantine → straight to feed), chapters and skip (bar
never jumps backwards, landing ±1.5 s), trickplay aligned to the target, audio hot switch (checkmark
only after verification; a reload is acceptable if position and subtitle survive), subtitle hot
switch (never a silent blank), long pause (freeze on the event, re-anchor on resume), stop → library
(no ghost audio, no uMS collision), reporting (confirmed sample only, `ended` with duration from
`sourceInfo`), HUD identical to feed plus the badge.

**R7 — the muted bitstream is the one undetectable failure.** A partial patch means the app believes
there is a decoder while the pipeline has none. Prevention is the gate; the diagnostics carry a
documented "first DTS" check; the app never pretends a detection it cannot make.

**R8 — no accidental lies.** Never a URL with `ApiKey=` in a log; a self-signed HTTPS origin is
explained in Settings, not as a per-play error.

### Acceptance (replaces the earlier list)

| # | Setup and actions | Must show / hear | Must never |
|---|---|---|---|
| S1 | MKV DTS:X, 3 audio tracks, switch on | picture and sound within ~10 s, badge `TV`, **AVR: DTS:X** | restarts, on-screen code, AVR in PCM without telling |
| S2 | Series with subtitles: long pause, BACK, resume next day, next episode | subtitles in sync, correct resume, episode 2 with no extra taps | burnt progress, a 30 s spinner, silently lost subtitles |
| S3 | Skip intro, three seeks, language switch while playing | landing ±1.5 s, bar never backwards, ≤2 s of silence at the switch, position kept | restart from 0, a "verified" wrong track, a jumping bar |
| S4 | LAN unplugged 5 s / server down | one `handed off`, feed resumes ~2 s back, badge plus reason | double audio, URI↔feed bouncing, black silent screen |
| S5 | Patch off, or Dolby Vision P7 file | DV P7: the frozen DV policy decides — app player (default): normal feed play with the Info gate line (its "would show HDR10" wording is the policy's static premise; on the G5, webOS 25, measured 2026-12-15/16, a TV-player P7 play logged Dolby Vision — see "Dolby Vision Profile 7" above); TV player: TV play with the HDR10 Info note (same caveat). Patch off alone: the player still follows the gates (the patch is not a gate) and DTS may play silently — the switch copy warns; the TV-player picker detail shows bare `audio: dts_restore detected=no` and no explanatory sentence (R3 TODO) | a lying badge, a crash, believing passthrough is there |

**Three defects that would make the owner abandon the feature**: (1) a failure not diagnosable in
five seconds on screen; (2) having to reason per file because preflight refuses the obvious; (3)
losing one of the ten daily behaviours — the DTS:X badge on the receiver does not pay for an evening
of friction.

## v5 — architecture decisions (maintenance review)

**D1. One live session, as a sum type.** `enum Session { Feed(Engine), Uri(UriSession) }` in the
adapter. No `kind` flag and no `uri_tried: bool` beside it: the type is the state. `teardown` matches
exhaustively and calls `UriSession::stop()` before every early return (today's `if !pa.is_live() … return`
would skip the unload). The handoff permission is a **linear token** (`Option<HandoffToken>`,
consumed), not a boolean.

**D2. `SHARED` is not "one writer per field".** `playpos_ns` already has four writers
(`mod.rs:2386`, `engine.rs:2050/2062/5196`, `pump.rs:1681`). The sum type removes the *simultaneous*
race but not the *temporal* one: a URI callback arriving after the release would publish into a
`SHARED` the feed has already reset. So the clock facts become private behind
`Clock { confirmed_ns, display_ns, epoch }`, with `publish_confirmed(epoch, ns)` that rejects a stale
epoch. `confirmed` is what is reported to Jellyfin and what `ended` uses; `display` is the
interpolated value the HUD and subtitles read. Tests: a stale sample is rejected; a backwards jump
with no seek of ours is clamped; `confirmed` is never interpolated; `ended` requires a duration.

**D3. The engines emit primitives; the coordinator owns behaviour.** `Loaded`, `Position`,
`SeekLanded`, `TrackConfirmed`, `EndOfStream`, `Failed`. One coordinator owns resume, episode end,
seek landing tolerance, track confirmation, stop and reporting, so the two engines cannot drift. The
feed's assumptions are isolated behind narrow seams: `PositionSource` (PTS at 5 Hz vs `currentTime`
at ~1 Hz), `PictureEvidence` (presented frame vs `videoInfo`, which is not proof of a picture),
`MediaFacts` (demux vs `sourceInfo`), `SeekMechanism` (in-place keyframe vs attributed `seekDone`),
`TrackIntent` (demux reload vs `selectTrack`), `CueSource`.

**D4. Keep URI alive without hardware.** A `UriMedia` trait injected into the state machine, with
`HostUriMedia` built on the **existing host simulator** and 3–5 cleaned device event fixtures. The
state machine stays pure and runs on a laptop. Do not build a GStreamer simulator: fake LS2 only.

**D5. DTS support is one pure tri-state function.** R7 implemented as
`dts_support(snapshot, sound_output, edid) -> {Unknown, PatchPresent, PipelineDtsRanked, Confirmed}`,
with `Confirmed` only when every fact is fresh; the UI shows the tri-state with its reason, and the
engine declines on `Unknown`. Fixtures cover `gstcool.conf` and the device table, partial patches
included. R7 done badly is the worst debt in this design: a heuristic "detected" that lies poisons
every report after it.

**D6. Delete, don't keep.** The ACB path in URI v1 (webOS 25 declines it), the async facade, local
subtitle demux as a default, Plyn fixtures, and the local remux. Do not build: engine traits with
no-op defaults, a second reporter or a second clock, a TV-pipeline simulator, `bool detected` as a
heuristic, per-phase timers, compile-time features for URI, per-engine copies of resume/report/HUD/
subtitles, or tests on logs / mocked JSON / slept timeouts.

**D7. Test pyramid that fits a 6–9 minute CI.** L0 ~150–200 pure tests (<1 s); L1 8–12 host-simulator
scenarios (2–4 s); L2 12–15 Feed/Uri conformance scenarios run on both engines (<1 s); L3 3–5 fixtures
(<1 s). Cost: +20–40 s on `quick.yml`, +1–2 min on CI. L4 (FFmpeg) stays where it is; L5 is the
manual S1–S7 sequence plus the ten daily behaviours, once per milestone.

**D8. Conformance is a suite, not a habit.** The same sequence (start → seek → track change → end of
stream → stop) is executed against Feed and Uri; a refactor that breaks one engine fails the suite.

## v6 — overlay, the opaque-surface trap, and the route blueprint

**E1. The app's surface is opaque in URI unless something says otherwise.** The render surface is
transparent only where the video plane is bound; `video_plane_bound` is raised by
`observe_video_plane`, which reads the *feed* engine (`pump.rs:1726`). In a URI play there is no
engine, so the bit stays false, the surface stays opaque, and the expected result is **video covered,
HUD on black, audio and clock perfect** — a silent failure no log line reports. The URI path must
publish that bit, and the first device probe must include a photo of the screen, not only the log.

**E2. Overlay topology, with the evidence separated.** Top to bottom on webOS 25: the app's GL
surface (HUD and cues, not opaque where the video shows) → the exported window at 0,0 1920×1080,
which the pipeline binds through `option.windowId` → black background. There is no z-order API on
webOS 5+; the default order is what puts the app above. Measured: HUD over moving video on a 4.5 set
through ACB (not exported), and a window created and `placed rv=1` on 10.3.1 (nobody saw the picture).
Reported, not measured: UI composited over video on 6.5.2, and a tester reading the HUD clock over a
URI play on webOS 26 — **on a C6, not the G4**, whose log said `binding=Unbound`: the earlier
attribution in this document was wrong and is corrected here. Unknown: layer parameters beyond the
default, `SDL_webOSExportedSetProperty` names (header absent), and whether `DISPLAY` capture includes
the exported window at all.

**E3. Fallbacks, in cost order**, if E1 and E2 fail on the device: shrink the video's `dst_h` and keep
the cues in the band below; hand embedded text tracks to the service (`selectTrack` + subtitle
enable, losing our styling, position and the confirmed "Off" case); a separate subtitle window (type 1
unverified, the sink accepts only VIDEO); and last, hand off to feed.

**E3, measured update (G5, webOS 25, build 0.13.0, 2026-12-15/16):** the E1/E2 overlay held —
HUD and app-drawn cues composite over the TV picture, and shipped PGS rides that overlay
(`player::uri::pgs`, bounded worker fetch). Embedded text that `subtitleTrackInfo` exposes is
drawn natively by the pipeline (`selectTrack type=text` + `setSubtitleEnable`) as the primary
path, not a fallback; the Jellyfin-endpoint app rendering is the fallback for tracks the
pipeline does not expose or refuses, and the single `subtitle-unobtainable` handoff remains the
last resort when the asked-for subtitle cannot be obtained at all. VobSub/DVB still decline to
feed. This supersedes the "Cues come from the app, never from the TV" line in §Subtitles above
for embedded text tracks the TV exposes.

**E4. E0 — the probe that costs nothing.** The exported window already exists in the feed path on
webOS 25, so the overlay order and our own cue rendering can be validated **today**, without the URI
engine: play a file with a sidecar SRT, open the HUD, seek, and photograph the screen. PASS (HUD and
cues over a moving picture) means the order holds on this firmware and the URI work can rely on it;
FAIL with black behind the HUD means the opaque-region bit; FAIL with the HUD invisible over a visible
picture means the compositor stacks the video above us and the fallbacks become the plan.

**E5. The route blueprint is `docs/route-integration.md`.** Its shape: `enum Session { Feed(Engine),
Uri { attempt, session } }` in the adapter, `engine()` unchanged (so ~20 call sites compile), a
`choose_backend` after URL resolution, `teardown` matching exhaustively with `stop()` before every
return, `reload_at` refused on a URI slot, `PumpArm` in the pump, and the reported position as a
separate confirmed value beside the display clock. Its commit order has one **point of no return**
(the sum-type spine): after it, an empty slot no longer means "nothing to close", and only the
two-engine conformance suite prevents a feed regression.
