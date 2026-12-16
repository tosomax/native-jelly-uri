# Dolby Vision and Dolby Atmos on webOS 4.10.2

The record of how this app came to declare Dolby Vision and Dolby Atmos to LG's pipeline, what the
television's own binaries say about it, and what the Dolby specifications do and do not require.
Written 2026-08-21, the day both landed; later port checkpoints are dated explicitly.
Unless a later checkpoint says otherwise, every number was measured on the dev set (LG
49SM9000PLA, webOS 4.10.2) or read out of that set's libraries unless it carries a page citation.

**Read this before touching `Dovi::presentation`, `with_dolby_hdr_info`, `with_immersive`,
`acb_send_atmos` or `pts_nudge_ns`.** Several of the conclusions here replaced earlier ones that
were confidently wrong, and the replaced versions are kept alongside because the way they failed is
the useful part.

---

## 1. What ships

The declaration is conditional on one boot-time configd answer. Only an exact boolean `true` for
`tv.config.supportDolbyHDRContents` is support; a refusal, timeout, malformed answer or an answer
still pending is `Unknown` and follows the unsupported column.

| Source | Confirmed supported | Unsupported / unknown |
|---|---|---|
| **P8 single-layer, CCID 1/2/4** | declare + direct play (measured in feed on the 49SM9000, webOS 4.10.2; on the G5 in URI, 2026-12-15/16, build 0.13.0: declaration and TV-player play measured — `dv: capability=supported presentation=declare profile=8 bl_compat=1`, `sourceInfo.DolbyHdrInfo profileId=8 trackType=single`, play ok; no `NL_DOLBYVISION_INFO` line for this P8 play was captured, so the panel's DV state for P8-in-URI on the G5 is **not** measured by that log route) | no node; direct-play the HDR10/SDR/HLG base |
| **P5** | declare + direct play | refuse direct play and video copy; request a video re-encode |
| **Eligible HEVC P7, EL present, CCID 6** | convert to 8.1; declare profile 8 single (conversion host-verified; DV picture measured in feed on the C1, webOS 6.5.3; and in URI on the G5, webOS 25, 2026-12-15/16, build 0.13.0 — a P7 MKV played by the TV player logged `NL_DOLBYVISION_INFO` with `is_stream_play_as_dolby_vision:true`, `dolby_vision_profile:7`, `hdrType:"DolbyVision"`, and the viewer confirmed the TV signalling Dolby Vision with the AVR on DTS:X; see "Choosing a player" below) | convert; use HDR10 base only on an HDR10-capable panel |
| **AV1 P10 single-layer** | declare profile 10 when an AV1 decoder is present; scoped P10.0 device check passed | no node; compatible base only |
| **Other enhancement layer** | refuse → transcode | refuse → transcode |
| **Non-DV / insufficient metadata** | existing behavior | existing behavior |

Historical census taken 2026-08-21 on the dev server by fetching all 540 leaves and reading every
`streamType: 1` stream: 551 video streams, 34 of them Dolby Vision — one P5, 32 P8.1 and one P7.
The old unconditional policy declared and direct-played 33 of 34. That census establishes the
library shapes, not support on another television; current declarations additionally require the
affirmative platform result above. The base-layer predicate accepts more compatibility identifiers
than the measured 1/2/4 set, but reserved/unknown identifiers are not claimed here as validated
fallback formats.

**Profile 7 is converted to single-layer Profile 8.1 on the feed path.**
The client uses quietvoid's `dolby_vision` 3.4.0 Rust API, the implementation behind
libdovi and dovi_tool, with optional features disabled. For HEVC P7 with an enhancement
layer and compatibility id 6, `packet_to_annexb` removes UNSPEC63 and nonzero-layer NALs
and converts UNSPEC62 RPUs with `ConversionMode::To81`, as `dovi_tool -m 2` does.
Failed RPU conversions are dropped. Profile 5 and existing single-layer Profile 8 pass
through unchanged. FEL residual enhancement detail is discarded; the base picture and
converted dynamic metadata remain. This is not full FEL reconstruction.

Jellyfin's precise item facts gate the route before negotiation. HEVC range offers include
`DOVIWithEL` and `DOVIWithELHDR10Plus` only on confirmed HDR10-capable panels. A confirmed
Dolby Vision panel receives a single-layer profile-8 declaration; other panels use the
HDR10 base. Unknown/reserved P7 compatibility ids remain refused. HLS retains its existing
no-video-copy rule. A demux-side configuration check independently requires base/RPU/EL
flags and compatibility id 6; missing or contradictory container facts abort before feed,
even if server metadata advertised a convertible source. No new firmware API is used.

Host fixtures validate the MEL bytes against dovi_tool's mode-2 oracle and FEL output as
profile 8. Device playback, mode engagement, seek behavior and throughput require separate
TV acceptance before this port is called hardware-verified.

**Choosing a player for a Profile 7 file (the TV-player/URI lane).** The feed conversion above
is only one of two honest homes for a dual-layer file, and which one a play uses is now the
viewer's explicit, per-profile choice (`Settings → Playback → Dolby Vision`, frozen at the
resolve beside the TV-player opt-in; the default is the app's player — the behaviour above,
unchanged for anyone who never touches it):

- **Profile 8 in the library** (converted there, or authored single-layer): Dolby Vision and
  DTS:X together are available — on the TV's player the demuxer carries the DV layer it can
  read and the sound path can pass DTS:X; on the feed the picture is Dolby Vision with the
  DTS core. Converting a Profile 7 file to Profile 8.1 in the library is the way to have both
  at once.
- **Profile 7 as it stands**: pick one, because the file cannot give both here — that was the
  policy's premise, from a static reading that the TV's demuxer would carry only the base layer.
  In the app's player the picture is Dolby Vision (converted as above) and the sound is the DTS
  core only. In the TV's player the picture was expected to be the HDR10 base layer, with DTS:X
  reaching a receiver.
- The loss is named where it happens: the Info gate line on a declined Profile 7 play says
  Dolby Vision plays in the app's player and the TV player would show HDR10; a live TV play
  chosen by the policy carries the HDR10 picture note. Profile 8 files are unaffected by the
  choice — they follow the demuxer/firmware evidence exactly as before.
  (`docs/uri-engine-plan.md`, "Dolby Vision Profile 7: a choice, not a wall".)

**Measured on the G5 afterwards (2026-12-15/16, webOS 25, build 0.13.0) — the premise above
does not hold on that set.** An HEVC Profile 7 MKV (bl_compat=6, el=1) played by the TV player
(URI lane) logged, in the TV's own `/var/log/messages`:
`starfish-media-pipeline NL_DOLBYVISION_INFO {"is_platform_support_dolby_vision":true,"is_stream_play_as_dolby_vision":true,"dolby_vision_profile":7,…,"container":"mkv","vdec":"HEVC main-10 5.1","error_code":0}`,
with `videoInfo.hdrType:"DolbyVision"`, and the viewer confirmed the TV signalling Dolby Vision
while the AVR showed DTS:X — Dolby Vision *and* DTS:X in one TV-player play, no library
conversion. So on the G5 the "TV player would show HDR10" sentence is superseded by the
measurement for a live TV play; it remains the frozen policy's wording (the gate, the Info
strings and their tests are unchanged by this correction — changing the copy or the default
choice is a product decision, not a docs cleanup, and is flagged as follow-up). What is
measured is the G5/webOS 25 pipeline for that file; other firmwares and panels keep the
earlier evidence. For Profile 8 in URI on the G5 only the declaration and a successful
TV-player play are measured (above); no `NL_DOLBYVISION_INFO` P8 line was captured, so no
panel-state claim is made for P8-in-URI from that log.

The minimal-feature converter adds 13 registry packages (84 total in both ARM feature
graphs, up from 71 including subtitle charset support). The package budgets are 87,
retaining three packages of headroom. These dependencies supply the upstream RPU parser,
bitstream writer, mapping conversion and CRC machinery; importing that implementation
avoids duplicating the Dolby bitstream format or adding a C ABI. Notices cover all 13.
Build timing and ARM size must be assessed independently of this deterministic graph count.

**AV1 Profile 10 port — 2026-10-30:** the route and Load payload now allow Profile 10 on AV1,
with a confirmed Dolby Vision capability and an AV1 decoder row. The codec remains `AV1`;
existing AV1 framing preserves metadata OBUs. This follows upstream #838; a later scoped
Native Jelly check on webOS 6.5.3 displayed a public P10.0 sample in Dolby Vision (measured on 6.5.3, not on the G5). Profile/codec pairing is enforced at planning, route installation and Load;
HEVC P7 conversion cannot apply to AV1. Jellyfin range-only AV1 metadata implies Profile 10,
and video-copy conversions preserve the frozen declaration. Re-encoded output clears it.
Jellyfin offers compatible HDR10/SDR/HLG bases only according to panel capabilities, with the
non-compatible `DOVI` range requiring confirmed DV support. No AV1 enhancement-layer range is
offered. Later device checks confirmed decoded pictures, Dolby Vision panel state and ordinary
native seeks on the AV1-capable webOS 6.5.3 set — not measured on the G5. The initial pause/seek
overlap needed a reload;
a later [watchdog and user-hold fix](verification/2026-10-30-paused-seek.md) passed 3-second
and 6.5-second overlap holds with one Load and no reopen/reload. Real-server P10, P10.1 HDR10
fallback, audio-only-copy and broader performance acceptance remain pending; see
[the C2 record](verification/2026-10-30-av1-dolby-vision.md).

**A landing the splitter would skip — ported from upstream PlxNative #1166, 2026-11-18.** Some LG
Dolby Vision splitters (`libgstdvsplitter.so`, built only when the Load carries `DolbyHdrInfo`) let
only an HEVC IDR (NAL 19 or 20) be the first picture after the pipeline starts or flushes; a CRA
(21) or BLA (16-18) landing is skipped for good. Upstream read this from the firmware images of
webOS 5.5.0-19 (`jhericurl-jervisbay`, an LG CX, where it was observed) and **6.5.3-47
(`kisscurl-koli`, the LG C1 — the dev set's firmware)**; 4.10.2-31 and 5.6.2-21 accept 16-21. A
film whose only IDR is frame 0 therefore sits on Buffering after every resume and seek. Here:

- the demux thread records each HEVC keyframe as an IDR or as its non-IDR IRAP type
  (`ff::Keyframe`, carried in `aq::AuNode::key`; the `ff: AU#0` and `rebase:` lines name it);
- `devcaps::DV_IDR_ONLY_FAMILIES` sets `Caps::dv_first_picture = IdrOnly` for those two
  codenames, carried on the attempt's caps; a debug build's `dvfirstpicture` trigger (`idr` or
  `any`) overrides it;
- `player/dv_start.rs` is a pure guard per Engine. Under the row a non-IDR landing keyframe is
  held unfed, with no native Seek. On any firmware, a fed landing with no position update for 4 s
  after 700 ms of video was accepted is withdrawn too. The pump runs it before the audio-stall and
  seek stuck-watchdogs and calls `reload_at` once;
- `route::withdraw_dv_presentation` rewrites the stored presentation (stream, source and the Auto
  Original candidate) to what the no-node rule plans, keeping the probed capability. The rest of
  that play is the HDR10 base layer; the next play declares Dolby Vision again;
- a Profile 5 direct play, and a server conversion that copies a declared video, have no rung and
  are only logged (`dv: landing keyframe … fed as before`).

Host-verified only. Not measured on a set: the C1 hang itself, that its splitter shows a picture
from a CRA once the declaration is gone, the 4 s threshold, and the panel's switch to HDR10.

Profiles not supported here: **4** is dual-layer and deprecated (P&L §1.1 p. 6); **9** is
single-layer **AVC**, which falls back without a node because profile/codec eligibility is
part of the route policy; **20** is MV-HEVC and has no declaration path. The original dev panel
has no AV1 decoder; plain AV1 and Profile 10 both require another set with an AV1 row.

---

## 2. The Load payload: two nodes, both recovered from the set's own binaries

Both live in `option.externalStreamingInfo.contents`, spliced at the `"provider":"nativejelly"`
anchor — the last key of `contents`, asserted present exactly once by a test so a `replace` cannot
double-splice.

### 2a. `DolbyHdrInfo` — the video half

```json
"DolbyHdrInfo": { "trackType": "single", "encryptionType": "clear", "profileId": 5 }
```

`libpf-1.0.so.1.0.0`'s `CustomPipeline::parseOptionStringSpi` builds the literal key
`option.externalStreamingInfo.contents.DolbyHdrInfo`, asks `Options::checkKeyExistance` for it, and
on a hit sets `hasDolbyHdrInfo` — **unconditionally, before a single sub-field is read and with no
platform gate**. `getVideoCaps` then appends `dolby-vision=TRUE` (plus `dolby-vision-profile` when
`profileId != -1`) to the `video/x-h265` caps it was already building. Without the node, appsrc
gets plain `video/x-h265` and nothing downstream can engage Dolby Vision at all.

Three things that look like they should change and do not:

- **for HEVC, the codec string stays `"H265"`.** `getVideoCaps` maps H265 to `video/x-h265` and that branch
  falls THROUGH into the Dolby Vision tail. There is no DVHE/DVH1 row in its codec table — those
  literals belong to AdaptivePipeline's RFC-6381 parser, a different pipeline. LG's own Chromium
  client also reports `codec.video = "H265"` for a Dolby Vision stream.
- **`profileId` must be a JSON integer** (`getInt`). Quoting it leaves the pipeline's `-1` sentinel,
  which still yields `dolby-vision=TRUE` with only the profile hint missing — a legitimate fallback.
- **library-injected platform metadata is not protection.** On every Load,
  `libplayerAPIs::generateJsonPayloadForPlayer` reads configd and injects
  `platformSupportDolbyVision` / `supportDolbyTVATMOS` at the tree root. But `libpf` enables its DV
  path from the presence of our `contents.DolbyHdrInfo` node regardless of that injected value.
  We therefore do not send a duplicate root field, but we do make our own anonymous configd query
  once at boot and require its exact affirmative answer before adding our node. The supplied ACL
  proves a public permission exists on the dev firmware; it does not prove this app's anonymous
  registration receives it on every set.

### 2b. `contents.immersive` — the audio half

```json
"immersive": "ATMOS"
```

Neither half of this is guessable and a wrong one is silent, so both were read out:

- `libpf` holds the literal key path `option.externalStreamingInfo.contents.immersive`, logs it as
  `PF_EXT_IMMERSIVE : %s`, and carries the string onto the audio caps it builds —
  `audio mediaInfo … channels[%d] language[%s] … immersive[%s] role[%s]`. It is `%s` the whole way:
  **libpf validates nothing**, so the value cannot be inferred from libpf.
- The value therefore has to come from whoever fills it, and **the bare literal `ATMOS` exists in
  exactly ONE library on this television: `libcbe.so`** — Chromium's media backend, the path LG's
  own web apps (Plex's included) take. In its string pool that literal sits immediately after
  `immersive` and in the same run as `externalStreamingInfo`, `esInfo`, `seperatedPTS`, `provider`,
  `DolbyHdrInfo`, `encryptionType`, `profileId` and `contents` — our payload, key for key.

**Whether a track HAS Atmos is `Stream.profile` and only there** — `"dolby digital plus + dolby
atmos"`, while its `audioChannelLayout` is a plain `"5.1(side)"` and its `title` is null. A client
reading the layout, the title or the channel count badges nothing, forever and silently. Dolby's
own AC-4 spec §3.1.1.1 says the same from the other end: *"It is not possible to derive whether
content is branded as Dolby Atmos by inspecting the channel configuration."*

It is taken off **the track we actually picked**, not off the part — a film ships an Atmos track
beside a plain one and a commentary — and only on the direct-play branch, because a transcode
re-encodes the audio and its Atmos is gone.

---

## 3. Forwarding Atmos to ACB, and a rule that was never true

Sending the node is not enough for the television's on-screen read-out. `libpf` puts `ATMOS` on the
audio caps and the pipeline then hands **us** a callback — `smp_cb type=7`, carrying
`{"track":-1,"dualMono":false,"immersive":"ATMOS"}` — which LG's own client turns into an ACB call.
We ignored it until 2026-08-21.

`libcbe.so`'s `media::MediaAPIsWrapper::SetDolbyAtmosInfoToACB` @0x01b976f0 — the only caller of the
ACB audio entry point in ~70 harvested libraries — builds a two-key jsoncpp object and hands it to
`Acb::setMediaAudioData` on the **same handle as the video bind**, with a NULL taskId:

```
{"audio":{"immersive":"ATMOS"},"context":"<mediaId>"}\n
```

`context` is the identical string `acb_bind` already passes to `setMediaId`. Carrying it is the
entire reason LG synthesises this object instead of forwarding the callback string:
`StarfishMediaAPIs::handleAudioInfoEvent` builds that string from `track` and `dualMono` only and has
**no context**, while `generateVideoInfoPtree` @0x3755c puts one in the VIDEO envelope we already
forward verbatim and which already works. The same object, one codec over.

It fires immediately after `setMediaId` (libcbe 0x1b98d78, on LOADCOMPLETED) — before the
frame-gated `setMediaVideoData`. No decoded frame is needed and no state is read.

### The `SOUND_ERROR_019` retraction

`src/starfish.c` and `rust-modules/src/player/CLAUDE.md` said, from the **initial commit**
(`f2523483`), that audio must never be fed to ACB because it causes `SOUND_ERROR_019`, and that
`setMediaAudioData` is therefore unused. The clause sat beside the 3-arg-taskId note, which does
carry its evidence.

**That literal exists in no library on this television.** Swept three ways across the whole harvest
— `strings` per file, a `SOUND_ERROR|SOUND_*ERR` pattern, and a raw byte search — including 92 MB of
Chromium. The only `SOUND_` hits anywhere are `SOUND_INITIALIZED` in a udev table and
`WIRELESSSOUND_SMSC` in `libdile_i2c`. No log line containing it has ever been committed.

What the rule is **right** about is the audio elementary stream: the pipeline owns it and we still
never hand ACB a sink. `AcbAPI_setMediaAudioData` @0x1836c is instruction-for-instruction the same
316-byte shape as `AcbAPI_setMediaVideoData` @0x16fac, and below it `ACB::AcbCore::setMediaAudioData`
@0xfda4 parses the JSON, dedups against its cached copy, and posts one async
`luna://com.webos.service.acb/setAudioInfo` with `{"appId":…,"pipelineId":<mediaId>,"audioInfo":…}`.
A validity check, a dedup and one Luna post. It cannot reach a sink.

Armed behind a trigger first, measured, then defaulted: `rv=1`, 1600 audio AUs fed with `reply=O`
and no error, playback unbroken, and the set's own "Dolby Vision / Dolby Atmos" read-out
photographed on screen.

**Portability:** `setMediaAudioData` is deliberately NOT in `vp_mode`'s all-present AND-gate. It is
exported on 3.9.2 / 4.4.2 / 4.10.0 but **absent on 2.2.3 and 3.4.0** (`tools/fwcompat.py --lib
libAcbAPI.so.1.0.0 --grep setMedia`); gating ACB on it would refuse ACB outright there and take all
video with it. An Atmos read-out is not worth a black screen.

---

## 4. The Profile 5 stutter: one 90 kHz tick

A declared Profile 5 pulsed at ~2 Hz. It took a day, ten agents and six refuted hypotheses; the
answer is one increment.

### The mechanism

`gstdualsequencer.c:606` (`libgstdualsequencer.so` 0x25b0–0x25e4, DWARF intact) keys the LUT entry
it hands the display firmware with a **double truncation** of the DM packet's nanosecond PTS:

```
ulTimeStamp = trunc(trunc(pts_ns) * 9 / 100000)        // ns -> 90 kHz ticks
```

`DOVI_SWSync_SetDoviLUTnMap` (`libkadaptor.so.2.0.1` 0xe30e8) then scans all 95 slots for **exact
32-bit equality** on that key — no tolerance, no nearest match. With LG's own level-2 KADP logging
armed mid-playback, **38 of 40** misses showed the key written into the ring to be exactly the key
the firmware asked for **plus one**. One tick. 11.1 µs. On a lookup with zero slack.

A miss costs no frame — the firmware reuses the previous entry — so the symptom is a **stale tone
mapping for 2 frames in every 12**, i.e. a 0.5005 s pulse in brightness, *not* judder. That
distinction cost most of a day on its own; see §5.

### The fix

Feed the pipeline a PTS one nanosecond **lower** (`pts_nudge_ns`, default `-1`, overridable with
`/tmp/nativejelly-ptsnudge=<ns>`; `0` disables). Alternating unseeked legs, same title, same binary,
scene controlled by alternation:

```
nudge = -1   misses 1        nudge = 0   misses 81
nudge = -1   misses 1        nudge = 0   misses 81
```

and on the shipped default, 90 s of playback with nothing armed: **3 misses**, against 160 in 45 s
before.

**Why the doc comment does not model this to the nanosecond, and should not pretend to:** our fed
PTS is not passed through. The pipeline re-timestamps by NEAREST-rounding on the 1001/24000 lattice
(measured: the DM branch's PTS alternates −0.333/+0.333 ns against the exact rational), so the path
from one nanosecond on our side to one tick on theirs runs through code we do not have. What is
claimed is what was measured.

### Six hypotheses that were wrong, and how each died

Kept because every one of them was believed, and because the pattern of failure is the lesson.

| Hypothesis | Killed by |
|---|---|
| **"the metadata write never happens"** — the premise the whole first day rested on | The log mask. See §5. |
| **"the MD entry was never written for the missed frames"** | Traces already in hand: `got pair` / `extra_meta2` 608 / 632 / 658 / `push_dual OK` are all **1233** in a 1233-frame run, with zero bail lines. Every frame wrote. Zero device cost. |
| **"the ring slot was recycled"** (95-slot ring) | Measurement: the producer leads the display by **4 frames** (p50 0.167 s, max 0.250 s). ~20× inside the ring. |
| **"insufficient pipeline lead"** — the firmware asks further ahead than we produce | Same measurement, plus arithmetic: no constant lookahead yields 16.7 % with zero variance. |
| **"+1 ns fixes it"** — right mechanism, wrong sign | Measured inert: 163/165 against 164 for zero. The earlier A/B that seemed to show +1 making it *worse* (118 vs 230) ran under `autoseek`, where `pts_shift` re-phases the nanosecond lattice; that pair was variance, and reading it as a treatment effect was an error of ours, not the instrument's. |
| **"frames are being dropped"** | Nothing is dropped anywhere (push_dual 1233 / read_picture 1233 / callback 1234) and the sink is metronomic: gap p50 41.71 ms, p95 41.89, p99 43.17, **zero gaps over 120 ms in 52 s**. Upstream jitter of up to 133 ms exists and is fully absorbed. |

---

## 5. Instruments, and three that were silent by construction

**This is the section to read first if an investigation here stalls.** Every wrong turn above
descends from an instrument that could not see its own subject.

1. **LG's KADP log masks gate BITWISE, not by threshold.** `KADP_LOGM_WriteLog` (libkadaptor
   @0x88c34) tests `(1 << level) & rec[0x20] & ~rec[0x24]`, and `kad-hdr` ships with
   `enable=0x0000000b` — levels 0, 1 and 3, **bit 2 clear** (read off the live device, not inferred).
   `DOVI_MDAsync_WriteOTTMetaData`'s only unconditional line is level 2, so **a perfectly healthy
   metadata writer logs nothing** and "it never appears in the log" is a fact about the mask.
   **`tools/logmprobe`** (`make logmprobe`) reads and flips those masks: the table is mmap'd
   `MAP_SHARED` from `/dev/lg/logm`, so a second ssh session can arm a level **on a running app** —
   no rebuild, no relaunch, no perturbation of the session being measured. Read-only unless given
   `set`/`clear`. It ended this investigation in one run.
2. **`vtick=` / `vgap=` in the heartbeat are a 5 Hz position probe, not a frame counter.** They
   count `smp_cb type=0`, which the pipeline emits five times a second; at 23.976 fps they cannot
   resolve a two-frame loss, and they read a flat `vgap=201ms` straight through a visible stutter.
   The comment above them said "a frame was PRESENTED" — written from the callback's NAME, never
   from its rate.
3. **`GST_DEBUG=dualsequencer:6` does NOT perturb.** The reputation is real but belongs to level
   **9**. Calibrated by measuring the same scene both ways: **123 LUT misses uninstrumented, 122
   traced**. It is the only per-frame cadence instrument this project has, and it was avoided for
   months. Armed via `/tmp/nativejelly-gstlog`, written to `nativejelly-gst.log` in the runtime dir.

Also useful: `/tmp/nativejelly-dvnonode` drops the payload node while keeping direct play (the fine
bisect — the picture is then deliberately WRONG, for judging cadence not colour); `/tmp/nativejelly-nodv`
withholds the declaration entirely, which re-imposes the old refusal and therefore bisects "declared
vs transcoded"; `/tmp/nativejelly-nofps` withholds the esInfo fps rational (withholding it is
**worse** — 163/160 misses against 82/3 — which is how we learned the pipeline's lattice depends on
what we send, shortly before learning it does not depend on it in the way we hoped).

Capability experiments use two presence-only, boot-latched triggers:
`/tmp/nativejelly-dvcaps0` forces Unsupported and `/tmp/nativejelly-dvcaps1` forces Supported. If both
exist, `dvcaps0` wins and the conflict is logged. Restart the app between cases; changing a file
cannot alter either the completed capability result or an installed playback decision. These
overrides change capability only — they do not bypass `nodv`, the enhancement-layer refusal or the
profile/codec guard (HEVC P5/7/8 or AV1 P10). `dvnonode` remains the deliberate diagnostic exception: it suppresses a node
after a route has already frozen `Declare`, and logs that disagreement explicitly.

---

## 6. What the Dolby specifications actually say

Read against six Dolby PDFs (ISOBMFF v2.8, Profiles & Levels v1.5, HLS v3.0, DASH v3.0, AC-4 v1.0,
Immersive Audio Channels) plus Rec. ITU-T H.265 v8. **Framing first:** none of the four Dolby
documents contains a conformance-language clause and **the word "shall" appears zero times in any of
them**; they use lowercase "must" as house style, and P&L's notices page says the document *"is
provided solely for informational purposes"*. The actual conformance instrument is named in P&L §3
p. 18: *"Every Dolby Vision playback device must pass Dolby Vision system development kit
certification."* So "the Dolby spec SHALL-requires X" is a sentence nobody can write from this set.

### 6a. There is no player contract

**No specification in the set places any requirement on any component to deliver, preserve, forward
or not discard the RPU.** ISOBMFF has zero occurrences of "discard", "preserve", "parser", "demux";
P&L's only profile-scoped device MUSTs all land on profile 20; HLS's are scoped to Apple devices and
are producer-side; DASH uses the word "player" once in 22 pages. A `h265parse`-style stage between a
Feed() seam and a display engine is an actor with no representation in the corpus. So "does LG's
pipeline dropping NAL 62 count as a defect" is not settleable from documents — only against the
firmware.

What the set does give, all sub-normative and all pointing one way: Dolby's exemplary player logic
(ISOBMFF Annex B p. 33) offers profile 5 exactly two outcomes — *handle as Dolby Vision* or *reject
playback* — with no "decode as the base layer signals" branch, that branch existing only for
cross-compatible sample entries; the one sentence permitting removal of DV elements (P&L §1 p. 4) is
explicitly scoped to profiles with a cross-compatible base layer, which profile 5 is not; and the
RPU is normatively required to stay **unencrypted** (ISOBMFF §5 p. 27), a rule only coherent if
something downstream parses it in-band.

That is why absent or unknown platform support rejects Profile 5 here. P5 has no independently
displayable base-layer outcome; without an affirmative capability result the client requests a
video re-encode and also forbids a remux/video copy of the same unusable bitstream. This is
fail-closed and not cost-free: a server unable to perform the conversion may fail playback, and a
successful PMS encode is not by itself proof that the returned colours are correct.

### 6b. "The RPU is HEVC NAL type 62" is our measurement, not a Dolby fact

**No NAL unit type number appears anywhere in any of the four Dolby documents.** What Dolby says is a
table entry — P&L §2.1 Table 1 p. 9, profile 5's *"Metadata carriage mechanism: Unspecified NALu"* —
and a pointer out to ISO/IEC 23008-2 §7.4.2.2 plus MP4RA registration. The number lives in the
licensee-only *Dolby Vision Consumer Decoder Specification*. Contrast AV1, where Dolby pins the
carrier to the byte (`metadata_specific_parameters = 0xB5003B`); for HEVC it declines.

Our 97/97 scan of the test asset is good evidence about **that file**. Say "measured", every time.

### 6c. A conformant HEVC parser is *not* entitled to discard UNSPEC48..63

The premise that a strict parser may drop them is wrong on the law, and the correction changed the
investigation's direction. H.265 §7.4.2.2 p. 65 carries two deliberately different paragraphs: units
in `UNSPEC48..UNSPEC63` *"shall not affect the decoding process specified in this Specification"*;
decoders *"shall ignore (remove from the bitstream and discard) the contents of all NAL units that
use **reserved** values"*. The only removal mandate is scoped to **reserved** (41..47). §3.139 vs
§3.187 keep the classes apart — reserved means *ITU may claim it later*, unspecified means *this
document permanently declines it*. NOTE 1 delegates the unspecified range *"as determined by the
application … defined or managed in the controlling application or transport specification"*, which
here is Dolby's.

Three more H.265 statements cut against blind discard, and one vindicates our asset: §3.5 binds a
`UNSPEC56..63` unit to *the preceding VCL NAL unit in decoding order*; §7.4.2.4.4 pp. 70–71 says
such units *shall not precede the first VCL NAL unit of the access unit* — our measured layout
(AUD 35, SEI 39, slice, 62) is exactly conformant; and clause 10, the only normative removal process
in H.265, removes by `TemporalId` and `nuh_layer_id` and never touches 48..63. The strongest true
statement left is **"H.265 does not forbid dropping them"** — permitted by silence.

### 6d. Confirmed constants worth having

- **`dvcC` for profiles ≤ 7, `dvvC` for 8–10** (ISOBMFF §3.2 p. 13), exactly one, mandatory. Profile
  5 uses `dvcC`. `dv_version_major` must be 1, `rpu_present_flag` and `bl_present_flag` must be 1,
  and **`dv_md_compression` must be 0 for profiles ≤ 7** — a cheap conformance check on any asset.
- **`dv_bl_signal_compatibility_id`, complete list** (P&L §2.1 pp. 10–11): 0 none/IPT-PQ · 1 HDR10 ·
  2 SDR · 3 reserved-proprietary · 4 HLG · 5 reserved · **6 Ultra HD Blu-ray Disc HDR** · 7 reserved ·
  15 reserved-proprietary. **Our server reporting CCID 6 for the Profile 7 file is exactly correct** —
  it is the only value Table 1 assigns to profile 7. It looked surprising only because **ISOBMFF v2.8
  never mentions CCID 6 at all** and its Annex B pseudocode accepts only 0/1/4. P&L is the authority;
  ISOBMFF defers to it.
- **Profile 7 is the only current dual-layer profile.** `BL:EL = N/A` in Table 1 means "no
  enhancement layer" for 5, 8, 9, 10 and 20. Withdrawn: 0, 1, 2, 3, 4, 6, and profile 8 with CCID 5.
- **Profile 5's colour is standardised, not undefined.** CCID 0 is BT.2020-2 primaries, **"PQ with
  reshaping"**, IPT-PQ-C2 matrix per SMPTE ST 2128:2023, 4:2:0 — and JVET standardised the code point
  (15). VUI is *optional* for profile 5 and is either `1,2,2,2,0` ("original") or `1,9,16,15,0`
  ("preferred"). Footnote [b] p. 11 is a trap: even signalled as transfer 16, the actual
  characteristic is "PQ with reshaping", so a stage applying textbook PQ produces a colour error.
- **Profile 5 may legally be `dvhe`, not only `dvh1`.** The pair differs in parameter-set carriage
  (`dvh1`/`hvc1` = sample entries only; `dvhe`/`hev1` = in-band permitted). Tooling that assumes
  profile 5 is always `dvh1` is wrong. Codec string is
  `[fourCC].[profileID].[levelID]`, e.g. `dvhe.05.07`.
- **Dolby's own architecture puts the DV stage AFTER the video decoder** — P&L §2.2.1 p. 17 explains
  that DV level IDs are unrelated to HEVC levels because of *"a postcompression Dolby Vision
  processing pipeline and an MPEG reference video elementary stream decoder"*. That is the model our
  `dvbin → dvsplitter → {lxvideodec, dvmdparse} → dualsequencer` chain implements.
- **One RPU per frame is a glossary definition** (P&L p. 25), not a normative clause. Our 97/97 is
  consistent with it; neither proves the other.

### 6e. Atmos does not require AC-4

If anyone is carrying the assumption that the ATMOS badge needs AC-4, it is refuted: HLS §3.3.1 p. 14
declares Atmos as `CODECS="dvh1.05.07,ec-3"` + `CHANNELS="16/JOC"` in every example — 42 occurrences
of "atmos", **zero of AC-4 in the whole document** — and AC-4's own glossary p. 34 defines Dolby
Atmos as *"delivered via multiple audio codecs including Dolby Digital Plus, Dolby AC-4, Dolby MAT,
and Dolby TrueHD."* Our path is E-AC3 with JOC, which is what the dev server's asset carries and what
the television decodes (`_AUDIO_DecodedInfoCb_AC3: eac3 : 1, ATMOS : 1, channelNum : 6`).

---

## 6a. The panel confirms it — and it will tell you so itself (2026-08-22)

**Settled: the television enters its own Dolby Vision picture mode on this app's declaration.** Every
document in this repo, and v0.4.0's release note twice over, had carefully declined to claim this —
the evidence stopped at the pipeline accepting the declaration, which is a different claim from the
panel acting on it, and the assumed way to close the gap was a human photographing the set's info
screen.

It does not need a photograph. `com.webos.settingsservice` reports the panel's CURRENT dynamic-range
state as a free side-effect of a settings read, in the `dimension` envelope rather than in
`settings`:

```sh
ssh root@$(cat .tv-host) 'script -qc "luna-send -n 1 -f \
  luna://com.webos.settingsservice/getSystemSettings \
  {\"category\":\"picture\",\"keys\":[\"pictureMode\"]}" /dev/null'
```

```json
"dimension": { "input": "default", "_3dStatus": "2d", "dynamicRange": "dolbyHdr" },
"settings":  { "pictureMode": "dolbyHdrCinemaBright" }
```

`luna-send` needs a tty here, hence `script -qc` — the same wrapper the capture recipes use. The
`keys` argument is required but irrelevant: `dynamicRange` rides in `dimension` whatever you ask for.
Note the errorKey/`returnValue:false` on a set with no Dolby picture modes is not a failure of the read —
`dimension` is still populated.

Historical measurements before Profile 7 conversion, on the dev set
(49SM9000PLA, webOS 4.10.2), one launch per row, `nativejelly-play=<rk>`:

| content | what the app declared | pipeline `hdrType` | `dynamicRange` | `pictureMode` |
| --- | --- | --- | --- | --- |
| nothing playing | — | — | `sdr` | `normal` |
| **DV Profile 5** | `DolbyHdrInfo profileId=5 trackType=single`, direct play | `DolbyVision` | **`dolbyHdr`** | **`dolbyHdrCinemaBright`** |
| **DV Profile 8** (bl_compat=1) | `DolbyHdrInfo profileId=8 trackType=single`, direct play | `DolbyVision` | **`dolbyHdr`** | **`dolbyHdrCinemaBright`** |
| **DV Profile 7** (bl_compat=6, el=1) | *refused* — "dual-layer, base layer is not self-displayable; re-encoding (no copy)" | `HDR10` | `hdr` | `hdrVivid` |

These are supported-set measurements made before the capability gate was added. They remain
evidence that declaration drives the dev panel, but are not measurements of the new unforced
anonymous query or of the base-layer path on a non-DV SKU. No supported/base-layer result is added
to this table until those current paths are measured on hardware.

Three distinct panel states, each the one the app asked for. That makes this a test of the whole
chain rather than of Dolby Vision alone: **the Profile 7 refusal is confirmed by the same reading**,
landing on HDR10 under the policy that applied then, which no amount of reading our own log could have
shown. A log line proves what we sent; `dimension.dynamicRange` proves what the panel did with it.

**URI lane, LG G5 (webOS 25), 2026-12-15/16, build 0.13.0 — measured afterwards.** A P7 MKV
(bl_compat=6, el=1) played by the TV player was *not* refused and did *not* land on HDR10 on
this set: the TV's `starfish-media-pipeline` logged `NL_DOLBYVISION_INFO` with
`is_stream_play_as_dolby_vision:true` and `dolby_vision_profile:7` (`error_code:0`), `videoInfo`
read `hdrType:"DolbyVision"`, and the viewer confirmed the TV signalling Dolby Vision with the
AVR on DTS:X. That is the pipeline's own verdict for the URI play, not a panel-mode read through
`dimension` — a distinct instrument, named as such. A P8 file (bl_compat=1) in the same session
measured only the app side (`dv: capability=supported presentation=declare profile=8
bl_compat=1`; `sourceInfo.DolbyHdrInfo profileId=8 trackType=single`; TV-player play ok): no
`NL_DOLBYVISION_INFO` P8 line was captured, so P8-in-URI panel state on the G5 stays unmeasured
by that route. The historical table above is unchanged — it records the 49SM9000 feed refusal
under the policy that applied then.

**Why this belongs beside §5's silent instruments.** §5 is about instruments that cannot see the
thing they are pointed at. This is the opposite failure and worth naming as its own: an instrument
that existed the whole time, answered the question in one call, and was never asked — while the
open item stayed open for want of somebody with a camera. Before concluding that a claim needs a
human at the panel, check whether the platform already publishes it.

## 7. Open

- **Profile 7.** The feed now converts eligible single-track dual-layer HEVC to 8.1;
  scoped real-Jellyfin DV/HDR10 panel-mode and native-seek checks passed on webOS 6.5.3
  ([C1 record](verification/2026-10-30-dovi-profile7.md)); broader throughput acceptance remains open.
  Full enhancement-layer reconstruction and feeding a true dual-layer pipeline remain unexamined.
  In URI, a P7 MKV played by the TV player on the G5 (webOS 25, 2026-12-15/16) was measured as
  Dolby Vision by the pipeline (`NL_DOLBYVISION_INFO`, `hdrType:"DolbyVision"`) with DTS:X at
  the AVR — the earlier static prediction (plain HDR10 on URI) is superseded for that set and
  file, and only for it. Whether the frozen DV-policy copy/default should change on such sets
  is an open product decision; the gate and Info strings still carry the older premise.
- **Cross-firmware configd access.** An unforced query from this app returned supported for DV
  and HDR on the connected webOS 6.5.3 set on 2026-10-30. That observation does not establish
  anonymous-registration access on every firmware or hardware model.
- **Cross-firmware reply behavior.** The libplayerAPIs mechanism exists in the symbol/decompile
  census from 3.9.2 through 11.2.0, but the key, ACL and reply semantics have not been exercised
  across that range. Older or refusing firmware remains Unknown rather than being inferred from a
  version or from unrelated `updateConfig` symbols.
- **Profile 9's gate/payload disagreement is closed in code.** `presentation` now takes the output
  codec and an AVC stream cannot produce `Declare`; the regression covers the SDR-compatible
  fallback and an unusable-base non-HEVC refusal. No Profile 9 asset has been measured on device.
- **The 95-slot LUT ring is unlocked.** `DOVI_SWSync_Start` writes on the backend thread while
  `DOVI_SWSync_SetDoviLUTnMap` scans on the FW-comm thread, and the key sits at offset 0 of a
  0x71d0-byte `memcpy` into the slot. A lookup can match a slot whose LUT body is still being
  copied. Not our bug and not the one we fixed, but the same visible shape.
- **A `GetOTTMetaData` index bug in LG's code**: case 3 indexes the 200-entry MD ring with `% 95`,
  the LUT ring's size. Our path is case 1, so it does not bite us.

Operational risks which remain: a transient boot failure disables DV until restart by design;
`Supported` identifies an SKU capability, not every profile, level or malformed stream; PMS P5
re-encoding still needs picture validation; recovery/synthetic/codec seams are guarded by frozen
decision regressions but remain high-value bypass points; and a stale forced-support trigger can
reproduce the original corruption, which is why its `forced` provenance is visible in diagnostics.
Atmos remains independent of this policy: E-AC3 JOC fallback properties do not establish that
LG's complete `immersive=ATMOS` path is harmless on every non-Atmos SKU.

## What is measured on which set

**Measured** (set and firmware per line):

- P5 and P8 single-layer declare + direct play in feed, panel reading `dolbyHdr` /
  `dolbyHdrCinemaBright` — 49SM9000PLA, webOS 4.10.2 (§6a table).
- P7 refused under the pre-conversion policy landing on HDR10 (`hdr` / `hdrVivid`) —
  49SM9000PLA, webOS 4.10.2 (§6a table, historical).
- P7 (bl_compat=6, el=1) MKV played by the TV player in URI: pipeline `NL_DOLBYVISION_INFO`
  `is_stream_play_as_dolby_vision:true`, `dolby_vision_profile:7`, `error_code:0`;
  `videoInfo.hdrType:"DolbyVision"`; viewer-confirmed Dolby Vision signalling with AVR DTS:X —
  LG G5, webOS 25, build 0.13.0 (2026-12-15/16).
- P8 (bl_compat=1) in URI: app-side declaration and TV-player play only
  (`presentation=declare profile=8 bl_compat=1`; `DolbyHdrInfo profileId=8 trackType=single`) —
  LG G5, webOS 25, build 0.13.0 (2026-12-15/16). No `NL_DOLBYVISION_INFO` P8 line captured;
  panel state by that route is not measured.
- P7 → 8.1 conversion bytes against dovi_tool's mode-2 oracle — host fixtures, no set.
  The resulting DV picture and panel-mode/native-seek checks — feed, C1, webOS 6.5.3
  (2026-10-30).
- P10.0 sample displayed in Dolby Vision, with decoded pictures, DV panel state and
  native seeks — AV1-capable webOS 6.5.3 set (2026-10-30). Not measured on the G5.
- Unforced configd query returning Supported for DV and HDR — connected webOS 6.5.3 set,
  2026-10-30. A capability answer, not a panel measurement.

**Deduced** (static reading, not measured on the set named):

- A P7 admitted on URI would play as plain HDR10, silently losing the DV — static reading
  of webOS 10.3. **Superseded on the G5 (webOS 25) by the measurement above** (2026-12-15/16):
  that P7 TV-player play logged Dolby Vision in the pipeline. The reading may still describe
  other firmwares/panels; it is no longer a claim about the G5.
- MKV Dolby Vision is carried only from webOS 10.3, where `matroskademux` first parses
  the block additions — static reading behind the preflight gate.
- IDR-only first-picture behaviour on webOS 5.5.0 and 6.5.3 — read out of the firmware
  images (and observed upstream on a CX); the C1 hang itself was not measured here.

**To measure** (LG G5, webOS 25):

- P0a: P8 single-layer in URI on the G5 — panel state/photo. Declaration and TV-player play are
  measured (2026-12-15/16); a captured `NL_DOLBYVISION_INFO` line or panel read for P8-in-URI
  is still outstanding.
- P0b: P7 converted to 8.1 in URI on the G5 — panel state/photo. (A P7 *as-authored* TV-player
  play is measured as Dolby Vision, above; the converted-8.1-in-URI play is a different file
  and remains to measure.)
