# Playback settings

Settings has **Video & playback** and **Audio & subtitles** pages. Quality and Direct Play
are saved on this television; language preferences are saved to the signed-in Jellyfin user on
the server and are shared with that user's other Jellyfin clients.

## Quality and Direct Play

Default quality uses the same ladder and saved preference as the player's More menu. Settings
changes apply to the next playback; the player menu retains its existing current-playback behavior.

Direct Play defaults to **Auto**, which uses device capabilities and normal routing.
**Disabled** excludes original-file playback while allowing a remux or transcode.
**Force Direct Play (advanced)** attempts original playback through supported engine paths,
overrides the saved quality and disables automatic remux/transcode fallback. It does not add
codec implementations of its own: TrueHD and the other formats the app converts to AC-3 play under
Force exactly as under Auto. It cannot guarantee that the TV accepts a stream.

Entering Force requires an explicit acknowledgement, initially focused on Cancel. The warning
names missing sound, incorrect pictures, freezes, crashes and the possibility that the app
cannot recover gracefully. It instructs the user to enable Force only if they know how to
restart the app and return to Auto. An enabled-state warning remains visible in Settings;
the quality controls explain that the saved quality is overridden. Returning to Auto or
Disabled needs no confirmation.

Audio passthrough remains the television's Digital Sound Output setting.

## Lossless audio to receiver

**Playback → DTS to receiver** and **Playback → Dolby TrueHD to receiver** (off by default, saved on
this television; persisted as `dts_passthrough` and `truehd_passthrough`) send DTS / DTS-HD and Dolby
TrueHD to an external receiver unconverted. They were one setting until issue #50 (a soundbar may
decode one family and not the other); an unset `truehd_passthrough` follows `dts_passthrough`, so a
TV that had the single setting on keeps both. `devcaps::effective_caps` folds each into its own
`Caps` flag (`dts_passthrough`, `truehd_passthrough`), and `engine::receiver_ready` reads the
format's own flag. Many sets
have no DTS decoder (a webOS 6 C1 refuses a `DTS` Load with `type=18 num=601`) and none plays TrueHD
from an app. Each is used only while `com.webos.service.audio/getSoundOutput` reports an
HDMI ARC or optical output (`external_arc`, its soundbar variants such as `external_arc_sound_alive`
or `external_arc_sound_mode_sync`, or `external_optical`): on the TV's speakers the bursts would be
noise. The output is read again when each DTS or TrueHD playback starts, and an output that does
not answer within about a second counts as unknown, so a switch from the receiver to the speakers
since the last playback never plays the bursts.

Three routes, chosen per title, best first:

| Route | Carries | Needs |
|---|---|---|
| DD+ carrier, HBR | DTS-HD MA and DTS:X at full rate, TrueHD and Atmos (MAT) | webOS 6, and `/dev/earc_route` from the HBR install (this page's row, or the companion app) on a rooted TV |
| DD+ carrier, 192 kHz | DTS-HD MA up to ~6 Mb/s per frame (larger frames send their core) | webOS 6, and a receiver LG passes Dolby Digital Plus through to |
| PCM core | the DTS 5.1 core | any receiver on ARC/eARC or optical |

Without HBR, or with *Dolby TrueHD to receiver* off, TrueHD keeps the on-TV AC-3 conversion
(`ff_audio_convert.rs`).

**dts_restore_plus on newer TVs (issue #50, unverified).** On the webOS 25/26 sets it targets,
[dts_restore_plus](https://github.com/josippapez/dts_restore_plus) adds its own DTS decoder to LG's
GStreamer pipeline and binds its own `/etc/gst/gstcool.conf`, which names its decoder switch
`adecswitch`. `devcaps::dts_restore_active` detects that line (rank > 0). LG's own DTS decoders stay
ranked 0 there, so the boot caps withdraw DTS as before — but per play attempt, when the patch is
detected **and** *DTS to receiver* is on, the DTS row is kept (`devcaps::dts_restore_trusted` in
`effective_caps`). **No developer trigger is needed for that.** The check is deliberately
**fail-open**: the only evidence is the `adecswitch > 0` line itself, which cannot prove the
decoder plugin loaded — a partial patch (decoder absent, plugin not loaded, stale conf) keeps the
row, the server does not convert, and the track can play **silently**, with no Load refusal for
the open recovery to act on. That risk is the accepted opt-in of the setting (its copy warns the
track can go silent; turn it off for the server conversion), and there is no extra gate. It stays
diagnosable in one line: the first DTS play of a run logs
`audio: dts_restore detected=yes trusting=yes evidence=gstcool adecswitch>0 route=<chosen>`, and
`effective_caps` logs the same trust marker when its answer changes. The old `dtsrestore` trigger
(`/tmp/nativejelly-dtsrestore`, a debug build) is now the inverse override: arming it disarms the
trust on a set where the patch misbehaves in this app's feed. Whether dts_restore_plus's decoder
also serves this app's buffer-stream feed (and not only LG's own player) has not been seen on a
set, so on webOS 25 the core below remains experimental and unverified. **Acceptance is never the
receiver's display**: many receivers label only DTS:X / Dolby Atmos and show nothing at all for a
DTS core or DTS-HD MA, so an unchanged display is expected even when the bitstream is correct.
Read the outcome instead from (a) the app's log lines (`audio: dts_restore … route=…`,
`audio: dts markers …`, `audio: core iec61937 on webos 25 (unverified)`), (b) the patch markers
themselves, and (c) the TV-side kernel route (`cat /proc/lgtv-driver/audio/sndout` during
playback: `[ARC] OutputCodec=Pass-Through` is the bypass; a codec name such as `PCM` means LG's
mixer/encoder feeds ARC instead, which would re-encode the carrier). Native Jelly makes **no**
decision from the receiver's declared format list (EDID/SAD): admission reads only the setting
and the sound-output destination, and the engine only the fresh output — a soundbar that
declares no DTS-HD (e.g. a Samsung HW-Q70T, which plays DTS:X regardless) is neither converted
nor switched off by us. The one place that list decides anything is the patch's own watcher:
without its *My receiver plays DTS-HD anyway* switch (`rx-plays-dtshd`) it writes `decode-dts`
and the patch decodes DTS on the TV; with the switch it leaves DTS to the receiver. Every DTS
play start logs those markers with the same route verdict as `tools/dts-verify.sh`
(`audio: dts markers decode=yes|no|unknown rx-plays-dtshd=yes|no|unknown
dts_route=bitstream|decode|default|unknown`; `unknown` when the jailed app cannot read them) —
reported, never acted on. The owner's recorded configuration (docs/verify-passthrough.md:
DTS Enabler, *Sound to your receiver = DTS-HD and TrueHD*, *My receiver plays DTS-HD anyway*
**on**, *Send decoded sound as 5.1 PCM* **off**, HW-Q70T on eARC) therefore expects
`dts_route=bitstream`: on that set a `decode-dts` marker is an **anomaly to report** (switch or
watcher state), not an expected state — and our `PCM`-declared core cannot be decoded by the
patch either way, since `adecswitch`'s sink caps carry no `audio/x-raw` (see the
`with_iec_pcm_info` comment in `player/engine.rs`). A set whose own DTS decoder LG ranks in, such
as the C3 on webOS 11.2
(`dts_audiodec=290`), is unaffected either way.

**The PCM core.** The app packs each 48 kHz DTS core frame into an IEC 61937 burst (as FFmpeg's
`spdif` muxer does) and declares the stream `PCM` with `pcmInfo` S16LE stereo 48 (kHz). LG allocates
a PCM decoder instead, and a receiver set to passthrough receives the untouched core — whether
its display labels that `DTS` depends on the receiver (many show nothing for a core or DTS-HD
MA; see the acceptance note above), never on whether the bursts arrived. Only the 5.1 core is
sent, never the DTS-HD MA extension. A core that does not fit the burst period (1536 kb/s at 512
samples per frame needs 2044 of 2040 bytes) is refused before any audio is fed, so the open recovery
converts it on the server. On webOS 25 this core is the only DTS route (the DD+ carrier stays gated
on webOS 6 in `es_carrier::firmware_measured`) and it is unverified there: the armed log line reads
`audio: core iec61937 on webos 25 (unverified)`, and the `/tmp/nativejelly-nocore25` developer
trigger disarms it on that major alone, leaving the declaration as plain `DTS` for the open
recovery to convert if LG refuses it. That trigger exists **only in development builds** — without
`devtriggers`, `devtrig::flag` is `false` at compile time, so it is not a user escape hatch and
release builds cannot be disarmed with it; for a user, turning *DTS to receiver* off is the way
to stop this route.

**The DD+ carrier** (`player/es_carrier.rs`). LG's own audio library (liblxa, with libkadaptor and
libpf) runs inside this process, and for a Dolby Digital Plus title it packs each E-AC-3 frame into
an IEC 61937 burst and writes it into LG's ES renderer (`ioctl(fd, 0x40285207, arg)`, word 8 = 1),
from where LG's eARC pass-through sends it untouched. The app declares a DTS or TrueHD title as
`AC3 PLUS`, feeds a silent 384-byte E-AC-3 frame every 32 ms on contiguous timestamps, and packs the
real track into IEC 61937 bursts: DTS-HD as type IV (three 512-sample frames per carrier frame),
TrueHD as MAT (type 22, a port of FFmpeg 9.0's `spdif` muxer, matched byte for byte in a test).
`src/es_swap.c` exports `ioctl` from the executable, so libkadaptor's call lands there first. Only
while a playback has armed the carrier (`nj_es_armed`) does it read the argument: each ES write is
pointed at the next queued chunk, and the argument's buffer and size words are put back after the
syscall, so liblxa reads back the block it passed. With the carrier off, or on any firmware but the
webOS 6 the write was measured on, the hook forwards every call untouched. LG keeps timing, A/V
sync, pause and seek exactly as for a DD+ title. A write the renderer refuses (`-1`, buffer full) is
retried by liblxa with the same chunk. If LG makes no ES write by the 75th picture, its DD+ route is
not in pass-through on this output: the carrier is switched off for the app run and the title
reloads at the same position on the PCM core or the AC-3 converter. Only titles with video reach
this engine (a direct play needs a video track), so the picture count always advances.

**HBR** (8 channels at 192 kHz, 4x the stereo carrier) is what TrueHD and full-rate DTS-HD need. LG
never opens it for an app. On rooted TVs the `earc_route` kernel module of
[dts_restore_plus](https://github.com/josippapez/dts_restore_plus) can: while a process holds its
lease, it makes LG configure the eARC link as 8 channels at 192 kHz. Native Jelly does not ship or
install the module; it only uses a lease node something else has put in its sandbox. DTS Enabler
2.86.9+ ships the module with these hooks (off until `es_out`/`es_ch`/`es_rate` are set) but no
app opt-in, so that something is still the same installer
(`companion/hbr/nativejelly-hbr.sh`), run as root through Homebrew Channel's `exec` either by the
companion app in `companion/hbr/` (Native Jelly HBR) or, on explicit request, by Native Jelly itself:
with DTS or TrueHD to receiver on, on webOS 6, the Playback page shows *Atmos, TrueHD and DTS:X (root)*, and
*Download and install* (after a confirmation) downloads the module and loader from this repository
at a pinned commit, refuses them unless their SHA-256 values match the ones compiled in, and runs
the installer, which checks its root-owned copies against the same values before loading anything
(`player/hbr_support.rs`). It installs the module, its boot hook and the node
(`/dev/earc_route`), opened only when `/sys/dev/char/<major>:<minor>/uevent` names `earc_route`,
because its number changes per load. During a playback the app writes `2` to the node and writes
4x larger bursts, and closes it when playback ends. Without the node nothing changes. Tested on an
LG C1 (webOS 6) with a Sony STR-DN1080 (DTS-HD MA, DTS:X and TrueHD Atmos with picture) and with an
LG soundbar on eARC.

## Jellyfin user preferences

**Audio & subtitles** edits the four playback fields of the signed-in user's Jellyfin
`UserConfiguration` (`jf/preferences.rs`, issue #41):

| Row | Field | Options |
|---|---|---|
| Preferred audio language | `AudioLanguagePreference` | No preference, or one of the server's languages |
| Subtitles | `SubtitleMode` | As the file marks them (`Default`), When audio isn't in the subtitle language (`Smart`), Always, Only forced subtitles (`OnlyForced`), Off (`None`) |
| Subtitle language | `SubtitleLanguagePreference` | No preference, or one of the server's languages |
| Default audio track | `PlayDefaultAudioTrack` | Play the file's default track, or Prefer my audio language |

The values live on the server, per user, so every Jellyfin client of that user shares them, and
nothing is stored on the television. Playback reads them from `/Users/Me` at each start
(`Jf::language_prefs`), so a save applies from the next playback.

A load reads `GET /Users/Me` (its `Id` must be the signed-in user, or the answer is refused as
stale) and `GET /Localization/Cultures`. The languages are the server's list, keyed by
`ThreeLetterISOLanguageName` (`eng`, `fre`): the codes the server stores and reports on a stream,
and the list jellyfin-web's settings page offers. A stored code the server no longer lists stays
visible and selected.

`POST /Users/Configuration?userId=` replaces the WHOLE configuration, so a save reads
`/Users/Me` again, changes only the field picked, and sends every other field back as the server
gave it. If the four fields no longer match what the page showed (another client changed them),
the save is refused as stale and the page reloads instead of overwriting a change nobody saw. A
pick of the value already checked sends nothing. Confirmed values stay authoritative if a save
fails; the page offers Retry. A request captured under one sign-in cannot be saved under another.

Jellyfin has no forced-subtitle preference beside the mode, so the Plex-era *Forced subtitles*
row is gone; `OnlyForced` is a Subtitles mode.

## Verification boundary

Host tests drive the load and save against a fake server (`jf/preferences_tests.rs`). A real
user's preferences must not be changed as part of verification: use a throwaway user on a test
server.

Host tests cannot establish DTS sound, synchronization, resource allocation or DTS-HD core
acceptance. Those require the synthetic DTS fixture and server-backed playback on the television.
A muted device run proves pipeline behavior, not audible output.

A DTS track is judged by the core it is fed as, not by its declared width. Every DTS stream is
fed as its core (`ff::dts_core_packet`), and a DTS core is at most 5.1, so a decoder whose table
row takes six channels is offered any DTS source, DTS-HD MA 7.1 included
(`devcaps::fed_audio_channels`, `devcaps::source_channel_ceiling`); a narrower DTS row or a learned
refusal still bounds it, and a track with no usable channel count still converts. The demuxer proves
the claim per packet: it reads the core's own AMODE and LFE bits (`ff::dts_core_channels`) and a
core wider than 5.1 refuses the native feed, before any audio is fed, as an unsupported header
that the open recovery converts on the server.

### Implementation verification — 2026-09-27

- `make check` passed: default and hostsim Rust suites, feature checks, native helpers and the
  Python harness. After the final initial-load focus correction, all ten composed Settings
  tests passed, including load/retry focus, save focus, and Force confirmation/cancellation.
- Shipping-feature check (`--no-default-features`, `CARGO_INCREMENTAL=0`), ARM cross-build,
  ELF assertions, and the supported firmware loader matrix passed. No new FFI was introduced.
- All three committed replay anchors were freshly recorded after the state-shape change and
  passed both Targets and Resolve: six runs, every difference counter zero. The alphabet adds
  only source-backed Direct Play enum values and fixed Settings copy.
- Simulator: full account language picker, initial focus, regional-code save to the mock,
  warning with Cancel selected, and persistent Force/quality-override presentation inspected.
- LG webOS 4.10.2 debug install: Force warning and persistent enabled-state copy captured and
  inspected. A server-backed H.264/AC3 case passed while Force was persisted, using the managed
  Guest test identity. Direct Play was then returned to Auto.
- Native H.264/DTS 5.1 synthetic playback passed all pipeline assertions, including declaration,
  video binding, clock progress, displayed frames and in-place seeking.
- DTS-HD MA 5.1 core playback passed the same assertions using a temporary interoperability
  fixture. The public source sample's truncated tail was removed before looping its valid first
  3.4 seconds; every one of the resulting 5,532 audio packets contained a complete core. The
  malformed packet guard remains intact. The sample media is not distributed in this repository.

The television remained muted with its panel off. These results do not claim audible output
verification, and no real Plex account language preferences were written. The throwaway-account
PMS propagation measurement was never made, and is moot since #41: the page no longer writes plex.tv.
