# Verifying DTS passthrough from the TV side (no receiver dependency)

Status: design document, read-only against `dts_restore_plus` (clone at
`/tmp/opencode/dts_research/dts-plus`, gate `init_dts25.sh` W25). Companion script:
`tools/dts-verify.sh` (staged at `tools/dts-verify.sh`).

## 0. Why, and what the soundbar actually tells us

The owner's receiver is a **Samsung HW-Q70T** soundbar on eARC. Its display names
only two input formats: **DTS:X** and **Dolby Atmos**. For every other format
(plain DTS, DTS-HD MA without an X extension, AC-3, PCM) it shows nothing.
This is exactly the case `dts_restore_plus` documents for this model
(webos25/README.md, issue #71): *a Samsung HW-Q70T plays DTS:X and lists no
DTS-HD in its SADs*, which is why the app has **My receiver plays DTS-HD
anyway** (`/var/lib/webosbrew/dts25/rx-plays-dtshd`).

Consequences, stated once and used everywhere below:

- **`DTS:X` or `Dolby Atmos` on the bar's display = strong positive evidence** a
  matching bitstream reached it. The bar does not label upmixed material with
  these names, so a label appearing is a fact, not a suggestion.
- **No label = no information at all.** Silence on the display is compatible
  with DTS core bitstream, DTS-HD MA bitstream, or PCM — the bar never names
  them. For those formats the verdict must come from the TV side only.
- **Without `rx-plays-dtshd`, the patch decodes DTS on this TV anyway**: the
  boot watcher sees no DTS-HD in the bar's SAD list, writes
  `/var/lib/webosbrew/dts25/decode-dts`, and `dtsdec` decodes every DTS track
  (TrueHD still goes out). On a Q70T the marker state is therefore *part of the
  measurement*, not just configuration trivia.

## 1. Truth sources, in order of reliability

All commands run as root over SSH on the TV. `tools/dts-verify.sh` collects
them in one paste-able block.

### T1. Soundbar display — DTS:X / Dolby Atmos only (strong, narrow)

Play the clip; read the display.

| Reading | Proves | Does NOT prove |
|---|---|---|
| `DTS:X` shown | a DTS:X bitstream arrived over eARC | anything about DTS/DTS-HD MA tracks you did not play |
| `Dolby Atmos` shown | an Atmos-capable Dolby bitstream arrived (E-AC-3+Atmos or TrueHD+Atmos MAT) | that DTS went anywhere |
| nothing shown | **nothing** | failure — the bar is mute for DTS, DTS-HD MA, AC-3, PCM |

The patch's **"DTS:X to the receiver"** switch (the `earcdtsx` LD_PRELOAD on
arccontroller) cannot help here: it only sets the DTS:X bit inside a DTS-HD
descriptor the receiver already lists, and the Q70T lists none (app/README.md,
issue #71 note). It must not be counted as a way to obtain the label.

### T2. `/proc/lgtv-driver/audio/sndout` — the kernel's own route (primary TV truth)

```sh
date '+%T'; cat /proc/lgtv-driver/audio/sndout
```

The file has sections `[SPK]`, `[OPTIC]`, `[ARC]`, `[EARC]`. The route element
`lgroute.c` reads the **`[ARC]` section** only, these keys (see
`restore/src/lgroute.c`, `arc_status()`/`lg_bypassing()`):

| Field | Values seen | Meaning |
|---|---|---|
| `ArcMode` | `EARC`, `ARC`, `BYPASS` | link mode in use |
| `OutputCodec` | `Pass-Through` | **kernel bypass: renderer bypass port → mixer bypass port → eARC output**. This is the positive sign of a bitstream route |
| `OutputCodec` | `PCM`, `DD`, `DDP`, `AAC`, `MAT`, `AC3`, … | LG's mixer or an encoder feeds eARC: the app's bitstream is *not* on the wire untouched (`MAT` during our carrier = white noise at a receiver) |
| `OutputChannel` | int | channels on the output |
| `Mute` | 0/1 | output mute |
| `Underflow` | counter | underflow events on this route (rising ⇒ pace problems) |
| `[EARC] EArcOnOff` | `On`/`Off` | eARC link state |
| `[SPK]`/`[OPTIC]` sections | — | TV speaker / optical mirror of the same fields; read-only here |

Reading rules encoded by the patch itself:

- `OutputCodec=Pass-Through` in `[ARC]` ⇒ bypass (`lg_bypassing()==1`).
- a codec name ⇒ mixed (`lg_bypassing()==0`); the route element only trusts
  this negatively **after** the kernel has shown `Pass-Through` once since boot
  (`/run/dts25/bypass-seen`), so a kernel that words the route differently
  can never be falsely condemned.
- `bypass-seen` exists ⇒ this kernel ever reported the bypass since boot.

Limits — what sndout does **not** say:

- **It never names the codec family inside a bypass.** `Pass-Through` is the
  same string for DTS core, DTS-HD MA, DTS:X and TrueHD MAT. Which bitstream is
  on the wire comes from *what you played* + the app-side declaration (T4, T7),
  plus the negative control (AC3 must not produce the same label set — §4).
- It is a snapshot; LG rewrites it on every policy change. Sample it *during*
  playback (the script stamps the time).
- Field layout is model-dependent (`lgroute.c` parses `[ARC]` only, and the
  project's own test fixture is "a C5's layout"). Absent fields ⇒ unknown, not
  mixed.

### T3. The patch's markers — what the app decided

```sh
ls -l /run/dts25/ /var/lib/webosbrew/dts25/
cat /run/dts25/sound-output 2>/dev/null
```

| Marker | Written by | Meaning |
|---|---|---|
| `/var/lib/webosbrew/dts25/passthrough` | app, **Sound to your receiver = DTS** | core passthrough opt-in; watcher runs |
| `…/passthrough-hd` | app, **= DTS-HD and TrueHD** | HD opt-in; with it, plain DTS also goes out as DTS-HD — *unless `decode-dts` is present* |
| `…/decode-dts` | **boot watcher**, from the receiver SADs | receiver lists no DTS-HD ⇒ with the HD choice, `dtsdec` **decodes all DTS on the TV**; TrueHD still goes out. On the Q70T this is the default state (its list has no DTS-HD) |
| `…/rx-plays-dtshd` | app, **My receiver plays DTS-HD anyway** | override for bars like the Q70T: watcher never writes `decode-dts` and removes it ⇒ DTS/DTS-HD go out as bitstream |
| `…/rx-no-dts` | boot watcher | receiver lists no DTS at all (code 7 and 11 both absent) ⇒ DTS decoded whatever the HD choice; TrueHD still out |
| `…/multich` | app, **Send decoded sound as 5.1 PCM** | decoded sound leaves as multichannel PCM, not LG's stereo copy |
| `/run/dts25/sound-output` | watcher | `"<watcher pid> <soundOutput> <soundOutputDigital>"`, e.g. `1234 external_arc passThrough`. dtsdec arms passthrough **only** while this line exists, its pid lives, the output is `external_arc` (HD) / `external_arc|external_optical` (core) and the digital mode is `passThrough` (`lgroute-control.c`) |
| `/run/dts25/sink-ok` | boot script | this LG `libgstlgaudiosink.so` build is on the allowlist; **without it HD is not offered at all** |
| `/run/dts25/native-es` | boot script | exact C2 build that uses LG's native ES bypass |
| `/run/dts25/bypass-seen` | route element | kernel showed `Pass-Through` here at least once since boot (§T2) |
| `/run/dts25/watcher.pid`, `stopping` | watcher / stop path | liveness; `stopping` = passthrough being withdrawn |

DTS route verdict (the script prints it as `dts_route=`):

- `rx-plays-dtshd` present → **bitstream** (override wins over the SAD rule).
- else `decode-dts` or `rx-no-dts` present → **decode** (TV-side DTS decode;
  the bar stays mute because it gets PCM).
- else → **default**: core bitstream out only if `passthrough` is on and
  `/run/dts25/sound-output` is live with `external_arc passThrough`; HD is
  offered only with `sink-ok` + `passthrough-hd` + eARC unmixed.

These markers state the app's *decision*, not the kernel's act: they must be
crossed with T2 to conclude anything about the wire.

### T4. The soundbar's SAD list (drives decode-dts; read from the TV)

```sh
luna-send -n 1 -w 3000 luna://com.webos.service.arccontroller/getARCState '{}'
```

Fields: `arcActivation`, `audioDeviceType`, `earcCapability`,
`advancedEarcCapability[]` (`audioCodingType`, `hexSAD`). The watcher's own
interpretation (`init_dts25.sh` `w25_rx_dtshd`/`w25_rx_anydts`):

- **DTS-HD/DTS:X present**: `audioCodingType` matching `DTS(HD|X)` or a
  `hexSAD` first byte in `0x58–0x5f` (CTA format code 11).
- **any DTS present**: `audioCodingType` starting `DTS`, or first byte in
  `0x38–0x3f` (code 7) or 11.
- empty `advancedEarcCapability` → eARC not up yet → watcher keeps the last
  decision (stale markers are a real state — check `arcActivation`).

The Q70T measures as **"plays DTS:X, lists none"**: expect code 11 absent and
the marker logic of T3. The list cannot be told from a Sonos Beam Gen 2's —
which is why the override switch exists and why this line is evidence of the
*watcher's input*, not of playback.

### T5. ALSA eARC words — what LG asked for

```sh
amixer -c0 cget name='Sndout EARC OnOff'
amixer -c0 cget name='Sndout EARC Outputtype'   # st,ct,channel,rate,mix
```

`Outputtype`'s 5th value `mix`: **0 = eARC unmixed (bypass path available)**,
1 = LG mixes (`lgroute-control.c` `lgroute_control_unmixed`). Digital Sound
Output must be **Pass Through**; `Auto` re-encodes and re-mixes on every
policy rewrite (`lgroute_control_receiver()` reads the watcher's `mode`).
Caveat encoded by the patch: *the mixer word is LG's request, not the
kernel's act* — a mixed word coexisted with the mixer holding the carrier
(white noise) on a tester's TV. T2 outranks T5 whenever they disagree.

### T6. Device codec table — capability advertisement only

```sh
cat /etc/umediaserver/device_codec_capability_config.json
grep -c device_codec_capability /proc/mounts
```

Entries are `{name, channels}` (AC3/EAC3/DTS/DTSE/DTSH/TRUEHD/MLP): a
*decode* capability for umediaserver, **not** a passthrough flag — AC3 and DTS
entries are identical in shape. What it does prove: stock webOS 25 tables lack
`TRUEHD`/`MLP`; the patch bind-mounts an edited copy that adds them. `TRUEHD`
present + bind in `/proc/mounts` ⇒ the patch's capability override is live.
Nothing about the eARC route.

### T7. `gstcool.conf` ranks — graph wiring, not wire state

```sh
awk '/^\[/{s=$0} /=/{print s" "$0}' /etc/gst/gstcool.conf | \
  grep -E 'dtsdec|adecswitch|avdec_truehd|avdec_mlp|avdec_dca|dts_audiodec|decproxy'
grep gstcool /proc/mounts
```

Expected with the patch enabled (`[rank]` applies in LG's playbin3 pipelines):
`[rank] adecswitch=320` (the same-family switch bin, kill switch at 0),
`[sw_decoder] adecswitch=0`, `[sw_decoder] avdec_truehd=310`,
`avdec_mlp=310`; LG's stock webOS 25 has `dts_audiodec=0` (why native DTS is
dead) and no `dtsdec`. A bind mount over `/etc/gst/gstcool.conf` from
`/var/lib/webosbrew/truehd/` proves the patch, not the route.

### T8. `com.webos.audioStatus` via luna-send — **TO MEASURE, not assumed**

```sh
luna-send -n 1 luna://com.webos.service.bus/findService '{"name":"com.webos.audioStatus"}'
luna-send -n 1 -w 2000 luna://com.webos.audioStatus '{"subscribe":true}'
```

A public status broadcast plausibly carrying sound-output/format state. No
implementation in the surveyed projects reads it, and the exact service URI,
schema and whether it names a codec are **unmeasured**. Rules of use:

- Record the service-existence answer, then a raw capture of ~10 s while
  playing F2 (DTS:X) and 10 s while playing F1 (AC3), and diff.
- It may show `soundOutput` transitions (a *fact* about output routing).
- Treat any codec-looking field as LG's userspace label until measured against
  T2 on the same playback — do not put it in a PASS criterion before that
  cross-check exists. Until then it contributes nothing to S3/S4 verdicts.

### T9. LG's playback label — `getAudioInputProperty` (belief, not truth)

```sh
luna-send -n 1 -w 3000 luna://com.webos.service.audio/tv/getAudioInputProperty '{}'
```

What LG's pipeline says is playing. Structural limit: while the HD carrier is
live, the patch deliberately describes it to LG as 8-channel `pcm` (the label
returns to LG's own only when the carrier stops), so during our own playback
`PCM` here is *compatible with a healthy bitstream* and rules nothing out.
Useful as corroboration when it reports a real codec (native paths), never as
a bypass verdict.

### T10. Logs — decisions with their evidence

- `/run/dts25/lgroute.log` — every give-up and every mixer transition, with the
  appended `; LG output: ArcMode=… OutputCodec=… …` snapshot (T2 embedded).
  Lines: `eARC unmixed, carrier passes`, `LG keeps eARC mixing on`,
  `dts: decoding, only TrueHD goes to the receiver` (proves `decode-dts` took
  effect on that track), `carrier slow…`.
- `/var/log/legacy-log` (or `logread` where present) — grep
  `BYPASS|setArcOnOff|setEArcOutputType|sndout_connect|gst_lg_audio_render_set_caps`.
- `/sys/module/earc_route/parameters/` — `lease`, `hits`, `overrides`,
  `mix_clears`, `hd_probes_registered`: the module that *forces* the bypass
  when leased; `lease != 0` during playback = dtsdec holds the route.

## 2. Interpretation tables

### (a) Is the bitstream bypassed toward eARC?

| Evidence | Verdict |
|---|---|
| `[ARC] OutputCodec=Pass-Through` sampled during playback | **PASS** — kernel bypass active |
| `OutputCodec ∈ {PCM,DD,DDP,AAC,MAT}` + `bypass-seen` exists | **FAIL** — carrier is in LG's mixer; at the bar it is noise or silence, dtsdec falls back |
| `OutputCodec` codec name, `bypass-seen` absent | INCONCLUSIVE — kernel words the route differently or has never bypassed; treat as "not yet proven", never as FAIL |
| `Sndout EARC Outputtype` 5th value = 1 while dtsdec is feeding for ≥1 s | FAIL (mixed), per lgroute's own give-up rule |
| eARC down / `arcActivation` off | NOT MEASURABLE — fix the link first |

### (b) Is the codec on the wire DTS core / DTS-HD / MAT?

No TV-side source distinguishes codec families inside a bypass — say it
plainly. The verdict is built from the **played file + declaration chain**:

| Evidence | Verdict |
|---|---|
| Bar shows `DTS:X` while F2(X) plays + (a) PASS | **DTS:X bitstream confirmed** (strongest case, the only display-named one) |
| Bar shows `Dolby Atmos` during a TrueHD-Atmos clip + (a) PASS | TrueHD-MAT+Atmos confirmed |
| (a) PASS + `dtsdec` fed an HD carrier (`lgroute.log` carrier lines, `hd_probes_registered`) + DTS track played + `decode-dts`/`rx-no-dts` absent | DTS-HD/X bitstream out, **bar-side unverifiable if the stream carries no X extension** |
| `decode-dts` (or `rx-no-dts`) present + `lgroute.log: dts: decoding…` | DTS decoded on the TV — no DTS bitstream, whatever sndout says for other tracks |
| Core-only route (48 kHz, no HD markers) + (a) PASS | DTS core IEC 61937 out; display still mute on the Q70T — accepted as TV-only PASS |
| `device_codec_capability_config.json` DTS/DTSH rows | proves *nothing* about the wire (decode advertisement) |

### (c) Is this the patched path or LG's mixer?

| Evidence | Verdict |
|---|---|
| `dtsdec` in registry (`gst-inspect-1.0 dtsdec` with the live registry) + `[rank] adecswitch=320` + binds in `/proc/mounts` | patch graph installed |
| playback goes through `starfish-media-pipeline`/`adecswitch` (`lgroute.log` stream lines) + (a) PASS | patched bypass route in use |
| (a) FAIL with a codec name + same file previously bypassed | LG re-mixed (policy rewrite / Auto mode / eARC retrain) |
| `multich` present + label `pcm` + no carrier lines in lgroute | decoded-PCM path by design, not a failure |

### (d) New measures M1/M2 — markers from inside a jail, and the sound-output service

Two questions that the root-side marker/sndout evidence above cannot answer on
its own. `tools/dts-verify.sh` now ends its block with them; neither installs
nor modifies anything.

**M1 — are the patch markers visible from an app jail?** The script lists
`ls -la /var/lib/webosbrew/dts25/` and `ls -la /run/dts25/` (when present),
then, for up to 10 apps under `/var/palm/jail/*/` (names truncated), checks
whether `…/var/lib/webosbrew/dts25/` exists at the jail path and holds the
same file *names* as the global marker root. No symlink is followed, nothing
is descended more than the one marker level, and no file contents are read —
names only. Per app it prints `jail=<appid> markers=visible|absent|no-mount`:

| Per-app reading | Meaning |
|---|---|
| `visible` | the jail-path marker directory exists and holds the same names as the global root: a bind/mount exposes the markers into this jail |
| `absent` | the jail-path directory exists but its name set differs (empty, or missing markers): the path is there, the markers are not |
| `no-mount` | no `var/lib/webosbrew/dts25/` at the jail path at all — or a symlink in the way, which the script refuses to follow: nothing exposes the markers into this jail |

and closes with one interpreted line, `m1: markers_from_jail=yes|no|partial
basis=checked=<n>,visible=<n>,absent=<n>,no-mount=<n>,global=<state>`:

| `m1` verdict | Means | Implies for `dts_support` (plan v5, D5) |
|---|---|---|
| `yes` | every checked jail shows the markers (`visible`) | the snapshot/marker fact is readable where the app runs, so `Confirmed` becomes *possible* — still not sufficient: D5 requires every fact (`snapshot`, `sound_output`, `edid`) fresh/readable, `Confirmed` only then |
| `no` | no checked jail shows them (all `absent`/`no-mount`, or no jail apps checked): root-side markers exist, app-side they do not | `Confirmed` is **impossible**: the snapshot fact is unavailable from inside the jail, so the classification stays `Unknown` — a perfect root-side marker state must not be read as app-side `PatchPresent`/`Confirmed`. Note what this does **not** do today: `Unknown` does not decline the play. The shipped route composition reports `dts_support=Unknown` and `preflight::check` never consults it (owner decision: the patch is diagnosed, not required), so an M1 `no` bounds the classification only, not the TV-player offer |
| `partial` | some jails `visible`, others not | the verdict is per-app: only a `jail=<this app> markers=visible` line supports readability for that app; for `absent`/`no-mount` apps `Confirmed` is impossible (`Unknown`), and the aggregate `partial` never upgrades a non-visible app |

Stated once, because it bounds every use of M1: the script runs as root
*outside* any jail, so `visible` is filesystem evidence at the jail's mount
point (path present, same names) — it is not proof that an in-process open
succeeds (permissions and mount-namespace timing are not exercised). The
truth-table consequence stands regardless: **`Confirmed` requires readable
markers, and readable means readable from the app's jail, not from root.**
Until M1 says `yes` for the app in question, the snapshot leg of D5's truth
table can at best be `Unknown`. That bounds the D5 *classification* only:
today's route composition always reports `Unknown` and offers the play
anyway, because `dts_support` is not consulted by the preflight gates
(owner decision in `preflight.rs`: the patch is diagnosed, not required).

**M1 in-process — the app logs what it can open itself.** `devcaps::probe`
runs inside the app process, and once per boot it lists
`/var/lib/webosbrew/dts25/` (entry *names* only — no file is opened or read)
and logs one line. **The exact string to search in the app log is
`markers: dir=`**:

```
markers: dir=present|absent|unreadable files=<sorted names> errno=<n>
```

| In-process reading | Meaning |
|---|---|
| `dir=present files=<names> errno=0` | the app process itself opened and listed the directory at boot; `files=` is the sorted, comma-joined entry names (empty for an empty directory) |
| `dir=absent files= errno=2` | `ENOENT`: from the app's point of view there is no such directory at boot (no mount exposed it, or no patch is installed) |
| `dir=unreadable files= errno=<n>` | the opening failed with errno `<n>` (e.g. `13`, `EACCES`): the directory may be plainly visible to root — global root *and* jail path above — yet not openable from inside the app. This is precisely the gap the root-side measures cannot close |

This line is a measurement, not a decision: nothing in the app depends on
it (no trust, admission or route answer reads it), and it does not replace
the script's M1 above — the script checks, from root, whether a bind/mount
exposes the same names at each jail path; this line checks, from inside the
running app, whether the open itself succeeds, permissions, user and mount
namespace included, at the moment `probe` runs. Read together: a root-side
`markers=visible` with an in-process `dir=unreadable errno=13` means *seen
by root, not readable by the app* — the snapshot fact is unavailable where
it would be spent, so D5 stays `Unknown`. An in-process `dir=present` with
the expected names is the app-side half of M1 `yes` (still not sufficient
alone; D5 needs every leg).

The same root/app gap applies to the patch detection itself:
`devcaps::probe` reads `/etc/gst/gstcool.conf` in-process, and an unreadable
conf (again e.g. errno 13) is logged as
`devcaps: /etc/gst/gstcool.conf unreadable errno=<n> — dts_restore detection unknown`
and degrades the trust answer to `Unknown` — never to "not patched" (which
only a *read* conf without `adecswitch>0`, or `ENOENT`, may mean) and never
to "patch present", however readable the file is to root over SSH.

**M2 — does the sound-output service answer?** Only when `luna-send` exists
(`command -v luna-send`), time-bounded like every other service read, the
script calls `luna-send -n 1 -f luna://com.webos.service.audio/getSoundOutput
'{}'`; if that yields no accepted reading it falls back to
`luna://com.webos.audio/getSoundOutput`. Only the `soundOutput` value is
extracted (accepted only under `"returnValue":true`, the same rule as the
app's own parser in `platform/src/webos/sound_output.rs`); the raw reply —
and anything token-shaped in it — is never printed. The line is
`m2: soundoutput=<value>|no-service|timeout` plus `via=<service that
answered>`:

| `m2` reading | Meaning |
|---|---|
| `soundoutput=<value> via=com.webos.service.audio` | the primary service answered; `<value>` is LG's userspace label (e.g. `external_arc`), the same class of fact as the watcher's `sound-output` line — corroboration of the output routing, never codec-on-the-wire proof (see §5/T9 rules) |
| `soundoutput=<value> via=com.webos.audio` | only the fallback URI answered; same meaning, and the `via=` records which surface the set actually exposes |
| `soundoutput=no-service` (`via=none`, or `basis=no-luna-send`) | neither URI produced an accepted reading (or there is no `luna-send`): the `sound_output` fact is unavailable — that feeds D5 `Unknown`, it is not evidence about the audio route itself |
| `soundoutput=timeout via=<service>` | the call hung past the script's 5 s bound: likewise `Unknown` for that fact, and no retry is attempted in the same run |

For D5 the two measures are complementary legs of the same truth table: M1
gates the `snapshot` fact (markers readable from the jail ⇒ `Confirmed`
*reachable*), M2 gates the `sound_output` fact (service answers with a value
⇒ that leg is fresh; `no-service`/`timeout` ⇒ it is not). A marker-perfect,
service-silent capture is still `Unknown`, not `Confirmed`. These legs feed
that classification only — today neither an unavailable snapshot nor an
unavailable sound-output fact declines a TV-player offer (`Unknown` is
reported at route time and never gates; see the M1 table above).

## 3. S1 — closed as a fact

**S1 = PASS, recorded 2026-12:** Moonfin (LG pipeline + patch) playing the
DTS:X file showed **DTS:X on the HW-Q70T display**. Per §T1 that label means
the bitstream arrived. Do not re-run it; it is the environmental premise.

## 4. S3 / S4 / S5 re-criteria (TV-side verification)

Common rules: capture `dts-verify.sh` output **during** the 30–60 s window of
each clip (sndout is a snapshot); one variable at a time as before; an
"INCONCLUSIVE" is not a PASS and not a FAIL — it names the missing sensor.

### S3 — our URI load delivers the restored decoder (primary: DTS:X)

Run the sequence **three times, same video, three files**:

1. **F2-X (DTS:X)** — primary pass:
   - **PASS** iff bar shows `DTS:X` **and** sndout `[ARC]` shows
     `OutputCodec=Pass-Through` (or the route log shows the carrier passing)
     **and** no `decode-dts`-driven log line contradicts it.
   - **FAIL** bar silent *and* sndout shows `PCM/MAT` with `bypass-seen`
     present (kernel refused/lost the bypass), or lgroute shows `dts: decoding`.
   - Bar silent *and* sndout = `Pass-Through` → SPLIT: X-specific (bar didn't
     get an X stream) vs route — check the file is really DTS:X.
2. **F2-HD (DTS-HD MA, no X)** — TV-side only:
   - **PASS** iff `dts_route=bitstream` basis=markers **and** (a) PASS at
     playback time **and** the app log shows `T8 audio confirmed got=dts…`
     class line (or `uri: load ok` + position advancing with audio on).
   - Display: **no expectation** — the bar is mute for this format. Writing
     "display silent" in the S3 row means nothing; omit it.
   - **FAIL** iff `dts_route=decode` (missing `rx-plays-dtshd`!) or (a) FAIL.
3. **F2-core (DTS 5.1 core)** — same as (2), with the sharper edge: if
   `decode-dts` is present, **it is not bitstream at all** and a PASS is
   impossible — first set the app switches (§6), then re-measure.

S3 PASS = (1) passes; (2) and (3) pass with `dts_route=bitstream`. If (1)
passes but (2)/(3) only hold with `dts_route=decode`, the deliverable is the
X/HDR path and plain DTS stays decoded on the TV — a scope decision, not a bug.

### S4 — track identity on three tracks (F3: DTS-HD MA / AC3 / AAC)

Per selection, the AV**R** label is only a sensor on the X/Atmos tracks; for
the others use the declaration + route pair:

| Selection | Sensor that works | PASS |
|---|---|---|
| AC3 | LG native path: display silent (expected, uninformative); `getAudioInputProperty` label + sndout | label `AC3/DD`-class **or** mixer PCM with audio audible — plus app `T8 audio confirmed` for the right index |
| AAC | same as AC3 | decoded PCM out (label `PCM`), audio audible |
| DTS-HD (no X) | markers + sndout + app log | `dts_route=bitstream` + (a) PASS + `T8 audio confirmed got=dts…` |
| *(if F3 is re-authored with a DTS:X track)* | bar display | `DTS:X` — strongest identity proof |

Mapping correctness (`tracks map=3 [0->2,…]`) must agree with the per-selection
readings; one mismatch = mapping bug, exactly as before — but the mismatch
detector is the app's `audio confirmed` line vs the container, and only
the X track adds the bar.

### S5 — hot switch

Same instruments as S4, plus: on each switch the captured sndout snapshot
changes or keeps `Pass-Through` within ~1–2 s (a carrier re-arm is logged by
`lgroute.log` with a fresh "LG output:" tail), position keeps advancing, no
`uri: handed off`. Bar: only the X↔Atmos switches produce label changes; a
label dropping from `DTS:X` to blank when switching to AC3 is **expected**
(the bar names nothing) and is *not* evidence of failure.

### Negative controls (both required)

- **N1 — AC3 (F1) through the same URI load.** Expect: bar shows **neither
  `DTS:X` nor `Dolby Atmos`** (it will be blank — never read the blank as
  failure); sndout `[ARC]` shows the *native* AC3 route — with Digital Sound
  Output on Pass Through, LG takes AC3 as its own bitstream and the kernel
  reports `OutputCodec=Pass-Through` **while the app's declaration chain shows
  `AC3`, not DTS** — or `OutputCodec=DD/PCM` if this firmware mixes it; record
  which, this is the calibration row that makes the DTS `Pass-Through` reading
  meaningful. Audio audible throughout. If the bar shows nothing here and
  `DTS:X` on F2-X, the label was never an upmix artifact — premise closed.
- **N2 — DTS file while `decode-dts` is present** (switches: DTS-HD on,
  "plays anyway" **off** — the Q70T's default watcher state). Expect: playback
  fine, bar blank, sndout shows `PCM`/mixer route or no carrier lines in
  lgroute, and `lgroute.log` says `dts: decoding, only TrueHD goes to the
  receiver`. This is the "patch present but decoding" signature; it proves the
  marker actually gates the route, and separates *configured-for-bitstream*
  from *bitstream-on-the-wire*. Turning "plays DTS-HD anyway" on and seeing
  `decode-dts` disappear + N2 re-run under (a) PASS is the A/B pair.

## 5. What each source must never be used for

- Bar display: anything other than presence of DTS:X / Atmos. Never "PCM vs
  DTS" on the Q70T — it cannot say PCM.
- sndout `Pass-Through`: codec identity (it names no codec on a bypass).
- Markers: actual wire state (they are decisions; pair with T2).
- Codec table / gstcool ranks: passthrough at all — they prove installation.
- `getAudioInputProperty` during carrier playback: any negative reading (by
  design it says PCM).
- `com.webos.audioStatus`: nothing yet — measure before citing.
- M1 jail visibility: wire state or a `Confirmed` by itself — it gates whether
  the marker fact is readable from the jail at all (§2(d)); pair it with T2.
- M2 `soundoutput=` value: codec identity — it is LG's routing label, usable
  only as the `sound_output` leg of D5's truth table.

## 6. Questions for the owner (Samsung HW-Q70T is known)

Model questions are obsolete; ask only what changes the measurement:

1. DTS Enabler app **version** (screen / About), and webOS/firmware as printed
   by `dts-verify.sh` header.
2. **Sound to your receiver** — which is selected: *Off* / *DTS* /
   *DTS-HD and TrueHD*?
3. **My receiver plays DTS-HD anyway** — ON or OFF? (With OFF, expect
   `decode-dts` on the Q70T and *no DTS bitstream at all*; the bar's silence
   then means nothing about the wire.)
4. **Send decoded sound as 5.1 PCM** — ON or OFF?
5. Optional, only if a second bar/receiver is available: does it have a Direct/
   Pure Direct mode that names input formats, or a local HTTP API reporting the
   input format? Not needed for the TV-side protocol above.

## 7. Script

`tools/dts-verify.sh` — POSIX sh, read-only, runs as root on the TV:
`ssh root@<tv> 'sh -s' < tools/dts-verify.sh`. Emits a delimited
`=== dts-verify begin/end ===` block: identity + audio stack, marker states
with the `dts_route=` verdict line, watcher line + liveness, receiver SADs
with the watcher's own yes/no/unknown regexes, ALSA eARC words, timestamped
sndout sections with the bypass/mixed interpretation, gstcool ranks, codec
table audio rows + bind presence, lgroute.log and legacy-log tails, the
`com.webos.audioStatus` TO-MEASURE capture, and the closing M1/M2 measures
(§2(d): jail visibility of the marker names, and the bounded
`getSoundOutput` answer with the service that responded). Every
driver/service read is timeout-bounded (LG's audio driver can hang); the only file touched is a
scratch file in /tmp, removed on exit.

## Owner's configuration (measured 2026-12-12)

Recorded because it decides how every DTS test must be read:

| Item | Value |
|---|---|
| DTS Enabler (`dts_restore_plus`) | latest version |
| **Sound to your receiver** | **DTS-HD and TrueHD** (HD bitstream mode) |
| **My receiver plays DTS-HD anyway** | **ON** (`rx-plays-dtshd` present) |
| **Send decoded sound as 5.1 PCM** | **OFF** |
| Receiver | Samsung HW-Q70T on eARC (advertises no DTS-HD, plays DTS:X — the model `dts_restore_plus` documents as issue #71) |

What follows from it, and must not be re-derived:

1. **`decode-dts` is not written.** The `rx-plays-dtshd` marker suppresses it, so DTS tracks go to
   the receiver as a bitstream rather than being decoded on the TV. A `dts-verify` run showing
   `dts_route=decode` on this set is a **finding**, not the expected state.
2. **The display is silent for anything that is not DTS:X or Atmos** — including the DTS core and
   DTS-HD MA, which this configuration does send. Silence on the soundbar is therefore not a
   failure signal, and must never be recorded as one.
3. **`DTS:X` on the display is positive evidence** of a DTS:X bitstream (the display does not label
   upmixed or non-X input), which is why a DTS:X file is the primary acceptance case for the URI
   path.
4. **The "DTS:X to the receiver" toggle is irrelevant here**: it sets a bit on a DTS-HD descriptor
   the soundbar does not advertise.
5. Negative control N2 (`decode-dts` present) does **not** apply to this set; the useful control is
   N1 (AC-3 file): no `DTS:X`/`Atmos` on the display, `sndout` showing the native AC-3 route.
