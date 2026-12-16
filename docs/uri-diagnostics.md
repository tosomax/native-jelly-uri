# URI diagnostics: a closed line vocabulary, six failure classes, one log pill

Status: **spec**. The URI engine itself is staged (`rust-modules/src/player/uri/` landed from the
`uri/audio`, `uri/core`, `uri/subs` lanes; only `tracks.rs` speaks the `uri:` prefix so far — see
§4's migration note). This document is the contract the rest of the implementation must satisfy.
Parent design: `docs/uri-engine-plan.md` — the v4 product requirements R1–R8 this serves, and the
v5 architecture decisions D1–D8 it is aligned with (§13). Written 2026-12-12. Every code anchor
cited below was verified to exist at the stated path; where the research draft cited something that
does not exist, §12 records the fix.

Project goal: the owner pastes ≤3 decisive lines per probe (at most one pill of ≤20 lines), and a
stranger — or the owner himself weeks later — reconstructs the cause without follow-up questions.
An ambiguous line is a design bug in that line.

---

## 1. The principle: reuse the `DiagEvent` discipline

`rust-modules/src/diag/schema.rs` already solved this exact problem for usage telemetry, and URI
diagnostics reuse its shape rather than inventing one:

* Every event is a variant of one enum (`DiagEvent` there; **`UriDiag`** here). Every field of every
  variant is **an integer, a bool, or a `&'static str` from a fixed table**, and one exhaustive
  serializer turns variants into wire/log records. In its words: *"There is no field a caller can
  put a runtime string into"* — so a call site cannot leak a URL, a mediaId or the service's error
  text the way `log(&format!(…))` could. The precedent is not decorative: that module doc records
  that the enum exists because free-text logging leaked at seven call sites.
* Adding a variant is a **three-things-move-together protocol** (variant, serializer arm, schema
  table in the doc), enforced by tests — `schema.rs`'s own [`no_variant_can_carry_a_runtime_string`]
  greps the file for `String` fields. §11 restates this for `UriDiag`.
* `log("uri: {}", …)` from a call site is **banned by design**: the prefix `uri:` belongs only to
  the `UriDiag` serializer.

`scrub_local` (`rust-modules/base/src/eventlog/scrub.rs`) runs on every line that reaches the
on-disk event log and already redacts the values in `CREDENTIAL_PARAMS` (`apikey=`, `api_key=`,
`token=`, `access_token=`, `password=`, `x-plex-token=`) and the values of `CREDENTIAL_HEADERS`
(`authorization:`, `cookie:`, `set-cookie:`, `x-plex-token:`, `proxy-authorization:`). For URI
diagnostics it is a **backstop, not the guarantee**: the guarantee is at the type level (no field
can hold runtime text); `scrub_local` only catches a future call site that composes a `log()`
outside the vocabulary. Depth in that order.

---

## 2. Format rules

```
uri#N: <verb> <outcome>[ <key>=<value>]...
```

* `N` — URI attempt counter, monotone per process run, starts at 1. Gate lines (T1) carry no
  `#N` because no attempt started. **Self-sufficiency**: `uri#N: open …` anchors the attempt; every
  other line is readable alone because its fields repeat the facts it needs. Nobody should have to
  read the previous line to interpret one line.
* `verb` and `outcome` are closed tokens. Values are only: integers, milliseconds, `WxH`, and
  tokens from the tables in §3. **Never**: URLs, hosts, mediaIds, itemIds, titles, raw language
  codes, service text, free-text codec names (they project onto a class token).
* Field order is fixed by the template. A field that does not apply to the outcome is **not
  printed** (no `field=none` except where a template explicitly says so).
* One template per line shape; lines are produced only by the `UriDiag` serializer.
* The debug-only shapes (D16, D17) exist only in `FLAVOR=debug` builds.

---

## 3. Token tables

These are the closed tables the grammar in §10 expands to. New tokens move only with a grammar
change and the tests of §11 — never ad hoc at a call site.

| Token | Values | Notes |
|---|---|---|
| `class` (audio) | `aac ac3 eac3 dts dts-hd dts-x truehd mp3 flac vorbis opus pcm other` | service codec text projects onto these |
| `channels` | `1.0 2.0 5.1 6.1 7.1 5.1.2 7.1.2 n` | `n` = non-listed layout |
| `container` | `mkv mp4 ts m2ts other` | direct-play URL extension class, never the URL |
| `videoclass` | `h264 hevc av1 vp9 vc1 mpeg2 other` | codec class; DV is a gate reason, not a token |
| `fmt` (subtitle) | `srt ass vtt pgs vobsub` | |
| `gate reasons` (T1) | `not-opted-in not-direct-play container rate enhancement dolby-vision firmware-unproven binding-unavailable origin-untrusted pipeline-drops-dts dts-support-unknown` | `pipeline-drops-dts` and `dts-support-unknown` are the v5 D5 tri-state's two decline answers (§13) |
| `runtime reasons` (T13) | `register-refused window-unconfirmed load-refused map-ambiguous map-count-mismatch map-no-match select-refused audio-mismatch subtitle-unobtainable play-timeout load-timeout seek-timeout service-error network auth-expired clock-lost` | |
| `rung` | `named anon` | registration ladder |
| `out` (T15) | `earc optical tv unknown` | sound-output **class**; `rust-modules/platform/src/webos/sound_output.rs` reads `getSoundOutput` (reuse per plan §v2#4) |

`patch-not-detected` is **not** a decline reason (R3: the switch stays available) and **not** an
Info line. It is only the `basis=patch=n` field of T15. **TODO (R3, not implemented):** no
localized explanatory Settings sentence for the not-detected case exists in any locale today;
the TV-player picker's detail appends only the bare `audio: dts_restore detected=yes/no` fact.
Do not document a fuller promise ("the TV will do what it always did") as shown anywhere — that
sentence is in no catalog, and without a working patch a DTS track in the TV player can play
silently. The detection fact itself is the devcaps probe (`adecswitch > 0` in the gstcool.conf
ranks, `rust-modules/platform/src/devcaps.rs`).

---

## 4. The 15 stable shapes (+2 debug-only)

Fields are listed **in their fixed order**; `[ … ]` = optional. One serializer arm produces one
line; the same facts never appear under two verbs.

| # | Template | Emitted when |
|---|---|---|
| T1 | `uri: declined (<gate-reason>)` | preflight gate: no attempt starts |
| T2 | `uri#N: open container=<container> video=<videoclass> audio=<n> text=<n> [resume=<ms>]` | attempt start, after the gates |
| T3 | `uri#N: register <ok\|refused> rung=<named\|anon> [code=-1027\|-1028\|denied]` | every rung of the registration ladder |
| T4 | `uri#N: window <placed\|unconfirmed> step=<create\|place\|rv0> src=<WxH> rv=<int>` | exported window created/placed and placement outcome |
| T5 | `uri#N: load <ok\|refused> [ms=<n>] [code=<int>\|denied]` | when `loadCompleted` is processed (in the load reply or on the subscription) |
| T6 | `uri#N: map <ok\|declined> tracks=<n> [order=<a>b,<c>d,…] [reason=<ambiguous\|count-mismatch\|no-match>] [dup=<class/ch>]` | `map_tracks` outcome |
| T7 | `uri#N: select <sent\|skipped\|refused\|unconfirmed> kind=<audio\|text> index=<n> [stream=<sid>] [code=<int>] [reason=<already-selected\|same-descriptor>]` | one `selectTrack` outcome (`kind=text` is the TV pipeline drawing an embedded text track itself after `setSubtitleEnable`, once `sourceInfo.subtitleTrackInfo` has exposed that track as text; no `trackSelected` confirmation follows it, and a refused text select — or a track the pipeline does not expose — falls back to the app overlay fetch instead of handing off. PGS never speaks `kind=text`: it is the app overlay, fetched by a bounded worker and decoded by `player::uri::pgs`) |
| T8 | `uri#N: audio <confirmed\|mismatch\|absent> index=<n> want=<class/ch> got=<class/ch\|none> via=<audioinfo\|trackselected>` | post-select verification (never trust the index alone) |
| T9 | `uri#N: subtitle <ok\|refused> src=<server\|file> fmt=<srt\|ass\|vtt\|pgs\|vobsub> code=<httpNNN\|int> ms=<n>` | cue fetch outcome (Jellyfin subtitle endpoint via the bounded worker; `src=file` is in the grammar for the demux last-resort transport, which the URI lane does not take — its ordinary transports are the endpoint fetch and, for exposed text, no fetch at all, T7 `kind=text`) |
| T10 | `uri#N: play <ok\|unsolicited\|unconfirmed> ms=<n> pos=<ms\|none>` | `playing` event compared against our `play`; `pos` = first `currentTime` |
| T11 | `uri#N: control <seek\|pause\|resume> <done\|unconfirmed> target=<ms> got=<ms\|none> [ms=<n>] [discarded=<n>] [after=<n>ms; refused (TimedOut)]` | control outcome with deferred confirmation |
| T12 | `uri#N: service-error code=<int> stage=<load\|subscribe\|play\|seek\|select\|unknown> [x<run>]` | the service's `error` event (its text never) |
| T13 | `uri#N: handed off (<runtime-reason>) pos=<ms> waited=<ms> window=<released\|quarantined\|pending>` | the one-way transition to feed |
| T14 | `uri#N: released <ok\|linger-exceeded\|quarantined> ms=<n>` | session close (anti ghost-audio) |
| T15 | `uri#N: expectation audio=<class\|none> basis=patch=<y\|n>,edid=<y\|n>,out=<earc\|optical\|tv\|unknown>` | right after load-ok + audio confirmed: what we **expect** at the receiver, not what we measured |
| D16 | `uri#N: clock <frozen\|resumed\|rewind> pos=<ms> drift=<ms>` | debug only (staleness ceiling 2 s; rewind >2 s without a seek) |
| D17 | `uri#N: progress pos=<ms>` | debug only, every 10 s of play |

Notes on two rows:

* **T11 `ms=`** is the control's own latency, added because the S7 example line in the design
  review (`control seek done target=71200 got=71300 ms=480 discarded=2`) carries it; field order
  is fixed at `target → got → ms → discarded → after`. The trailing
  `unconfirmed after <n>ms; refused (TimedOut)` keeps, verbatim, the spelling an intermediate
  build already emitted, so old logs stay grep-able.
* **T12 `x<run>`** folds repeats: an identical `(code, stage)` pair occurring again in the same
  attempt does not add lines — the serializer emits one line with the run length (`x2`, `x3`, …;
  the suffix means "≥2 occurrences", it is never written `x1`).
  Consumers grep the line, they do not count them.
* **T3 `code=`** — `code=-1027` is the hub's invalid-permissions refusal (the
  Developer Mode role does not grant this bus identity); `code=-1028` is the
  name-in-use refusal (the bus name is already held); `code=denied` is any other
  refusal whose hub/service words carried no recognised numeric code (a gone
  worker included). The `named` rung registers `com.webos.media.client.nativejelly`
  — inside the `com.webos.media.client.*` family the Developer Mode role file
  grants, with outbound access to `com.webos.media` — **never the app id**, which
  sits outside that family and is already held by this process. A refused `named`
  rung still climbs to `anon` exactly once; the T5 `code=` that follows says what
  the service then did with the anonymous client's `load` (§5 class 2).
* **v5 D2 tie-in (T11, D16):** `discarded=` counts rejections of the private
  `Clock::publish_confirmed(epoch, ns)` — a sample whose epoch is stale is dropped, and the drop is
  a logged fact, not silence. D16 `rewind` is the same coordinator clamping a backwards jump that
  was not our seek (its `drift=` is how far back the clamp reached).

### Mapping from the spellings already committed in `docs/uri-engine-plan.md`

The plan's vocabulary (`uri: load ok`, `uri: map ok tracks=3`, `uri: declined (reason)`,
`uri: handed off (reason)`) is preserved inside T5/T6/T1/T13; the plan's four committed strings
keep recognizable spelling, and the T11 tail survives verbatim (see above). Logs from
**intermediate device builds** (e.g. `uri: selectTrack sent kind=audio index=N stream=SID`,
`uri: exported window placed src=WxH rv=N`, the `tracks map=3 [0->2, 1->0, 2->1]` harness line)
translate to T7, T4 and T6 `order=` respectively. That mapping is a legend for reading old logs —
**the grammar in §10 binds new serializations only**; it does not accept old spellings.

### What the tree already emits (migration owed by the implementation PR)

`player/uri/tracks.rs`, the one staged module that logs today, emits its refusals through
`TrackMapError::as_log_reason` as `uri: declined (audio track count mismatch)`,
`uri: declined (ambiguous audio tracks)`, `uri: declined (no matching audio track)`, and renders a
successful map through `describe` as the fragment `tracks map=3 [0->2, 1->0, 2->1]`. These are the
plan's older free-text vocabulary: the three `declined (…)` strings **fail the T1 grammar** (a
free-text reason in a closed-token slot), and a map refusal is a T6 outcome, not a T1 gate event.
The migration is mechanical — `as_log_reason` retires and `map_tracks` results serialize as T6
`map declined tracks=<n> reason=count-mismatch|ambiguous|no-match [dup=<class/ch>]` (and
`map ok … order=0>2,1->0…` absorbs `describe`) — and test §11.1 will not compile green until it is
done. `describe`'s `0->2` arrows become the grammar's `0>2` (one glyph, never the `->` that
overloads diff reading).

### Terminal shapes and the reserved meta lines

An attempt is closed **by construction** between T2 `open` and a terminal: T13 `handed off` or
T14 `released`. Two serializer bookkeeping lines exist and are grammar-legal but are not templates:

```
uri#N: diag truncated lines=<n>
uri#N: diag malformed stage=<verb>
```

(`diag malformed` is debug-build self-defense: if a serializer arm produces a line that fails the
grammar, debug replaces it with this; the CI grammar test, not the runtime, is the real guard. On
stable, a line can escape only if the type permitted it, and the type does not.)

---

## 5. The six failure classes

Each class has **one discriminating line**; the absence of that line excludes the class. A whole
failure mode with no line of its own is the design bug this section exists to prevent.

| Class | Discriminating line | How the line alone reads |
|---|---|---|
| 1. binding refused | `uri#N: window unconfirmed step=create\|place\|rv0 …` | the pipeline never got a plane to render on → never blame a "suppressed" load; handoff `window-unconfirmed` |
| 2. load refused | `uri#N: load refused code=104\|601\|denied` | 104 = AVProxy (windowId absent/late); `denied` = rung refused — the sibling T3 says `named` or `anon` exhausted |
| 3. ambiguous track | `uri#N: map declined reason=ambiguous dup=<class/ch>` | two identical descriptors (or no PID): declined by design, never by "declaration order" |
| 4. selectTrack refused | `uri#N: select refused kind=audio index=<n> code=200` | the service will not take that index → the map was wrong or the track is not portable; soft variant: `audio mismatch want=dts got=ac3` (ack arrived, truth contradicted) |
| 5. subtitle unobtainable | `uri#N: subtitle refused src=server fmt=ass code=http404` | the app-overlay fetch does not serve the embedded track (measure, do not assume) and no native path was exposed: handoff `subtitle-unobtainable`; never a play that silently drops the asked-for subtitle. A text track the TV pipeline exposes via `subtitleTrackInfo` does not take this fetch at all (T7 `kind=text`); PGS takes the worker fetch and the same handoff on refusal |
| 6. muted bitstream | **no negative line exists** — see below | |

### Class 6 — the undetectable failure (R7), diagnosed by documented exclusion

The full positive signature: `open` → `load ok` → `map ok` → `select sent` → `audio confirmed
got=dts-x` → `play ok pos>0` → T11 `seek done`. The attempt is **green on every line**; the only
refutation lives outside the log (the AVR's display). Honest diagnostics must:

1. Make class 6 a **residual**, not a detection: if all green lines coexist with a contradicting
   AVR label (`PCM`, or silence), the cause is the bitstream, and the log says so *by documented
   exclusion* — it never asserts it.
2. Log the indirect evidence available without privileges (T15): class verified via
   `audioInfo`/`trackSelected` (a fact: what the service *says*), the patch marker
   (`gstcool.conf` parsing exists in `rust-modules/platform/src/devcaps.rs`), `getSoundOutput`
   (`rust-modules/platform/src/webos/sound_output.rs`) as `out=`. All of it is what the app *knows*
   and nothing else. `edid=` is **y only once an EDID-based DTS signal is actually read from the
   set**; the current `getSoundOutput` reader parses `soundOutput`/`lastSoundOutput` only, so
   until that field is measured and parsed, `edid=n` is the only legal value (§11, test 9 pins this).
3. **Never** a line like `bitstream ok|confirmed|silent`: the vocabulary has no outcome that
   asserts HDMI wiring. `expectation` is the honest name — the line admits in its own semantics
   that it is a prediction. The only tolerated "verification" is the human cross-check on probe
   S3 (the AVR label).
4. Lines that **strengthen the residual** without a claim: audio `want=` vs container class
   (`audio absent` = the service never declared the track), `play ok` while `control seek done
   got=` is stuck (video decodes, audio dead — consistent with a partial patch), and the
   documented "first-ever DTS" check from R7 that the app cannot automate.
5. (Exploratory, debug-only, must be measured on the device before it is written: a change of
   `soundOutput` on the public `com.webos.service.audio` status signal is a fact, its *format* is
   not. If measured, it becomes D18 `uri#N: soundoutput to=<hdmi|tv> ms=<n>`; if not measured, it
   does not exist. It is deliberately absent from the grammar.)

---

## 6. The log pill (≤20 lines, delimited, pasteable whole)

* **Structural delimitation.** An attempt is closed between `uri#N: open` and a terminal
  (`handed off` / `released`), so
  `sed -n '/uri#7: open/,/handed off\|released/p' nativejelly-events.log`
  extracts the pill without counting lines. The probe harness prints `pill S<n> begin` /
  `pill S<n> end` around each sequence (a restart mid-attempt leaves the harness marking
  `pill end INCOMPLETE` — no terminal line is synthesized).
* **Per-template noise caps.** Every template once per attempt, except: T3 ≤2 (two rungs),
  T7/T8 ≤ tracks per switch, T11 ≤ controls the user actually actuated, T15 once per load. If an
  attempt would exceed 20 lines: `uri#N: diag truncated lines=20` is emitted and from then on
  **only terminals print** — T13/T14/T12 are never suppressed by truncation. Dedup: D16
  `clock frozen/resumed` prints on transitions only; a second identical T12 folds into `xN` (§4).
* Generic transport lines (`loop=`, `vplane:`, heartbeats) are **not** in the pill: the pill is
  `uri` (plus the `audio:` marker) only, hence ≤20 lines and pasteable whole. The answer format
  asks for ≤3 decisive lines per probe; the pill is the fallback when the decisive line is
  missing — **the silence of an expected line is itself an outcome** (grep for the expected
  template; empty = outcome).
* `waited=` in T13 makes the R5 budget (≤12 s perceived) visible without summing timestamps. A
  `handed off` with `waited>12000` is by itself a review finding — never "spinner → silence": a
  spinner always ends in a terminal line within the budget.

---

## 7. Secret hygiene (R8)

1. **The URL never enters the vocabulary.** `direct_play_url` lives in the transport and is
   dropped after load; **no template has a `url`/`href`/`uri` field** (the prefix `uri:` is the
   engine's name, not a URI). Of the origin, only its **class** survives: `origin-untrusted` as a
   gate reason (self-signed / bare-IP), `out=` as a class — never a host, never a port, never a
   query string, not even "redacted".
2. **Transport errors are tokens, not text.** `auth-expired` for 401/403 on the static URL (an
   expired token is the real case, and a Jellyfin 401 body can echo request headers); `network`
   plus a numeric `code=` for everything else. Luna/curl error text is **never copied** into a
   `uri:` line. In the predecessor project this was scrubbing; here it is structural: no String
   field exists to copy into.
3. **Type-level guarantee**: the `UriDiag` enum has only `i64`/`bool`/`&'static str`-from-tables
   fields and one serializer, exactly like `rust-modules/src/diag/schema.rs`; the grep test that
   file carries for `String` is duplicated for the new file (§11, `no_uri_field_can_carry_a_runtime_string`).
4. **Backstop**: `scrub_local` runs on every line and covers `apikey=`/`api_key=`/`token=`/… and
   the `authorization:` header (§1). The guarantee does not depend on it; it exists so a future
   out-of-vocabulary `log()` is still caught.
5. The `stream=<sid>` field (already committed by the plan) is a **session integer**, not a key —
   it is grammar-legal precisely because the grammar types it `<int>`.

---

## 8. OSD vs log

**OSD (R1/R4):** a `Player: TV` / `Player: app` badge at every appearance; the Info panel carries
engine + human reason; exactly **one non-blocking OSD line**, and only where the viewer loses
something (receiver passthrough or an asked-for subtitle). Degradations with an identical outcome
are Info-only and silent on screen. Never numeric codes, never the service's words — the OSD has
the *phrase*, the log has the *token*.

**Log:** everything, closed, no human interpretation.

Token → user phrase (the tests in §11 require this table to stay in sync; phrasing is the plan's
"the app picks up" voice, R2):

| token | OSD / Info sentence |
|---|---|
| `not-opted-in` | (no line — normal behaviour) |
| `pipeline-drops-dts` | "This TV doesn't accept DTS. The app will play it instead." |
| `dts-support-unknown` | Info only (v5 D5 declines on Unknown; outcome identical to feed): "The app couldn't confirm this TV passes DTS through. The app will play it instead." |
| `patch=n` (Settings, R3) | **TODO — not implemented:** no localized Settings sentence exists. The TV-player picker detail appends only bare `audio: dts_restore detected=yes/no`; there is no "not detected — the TV will do what it always did" line in any locale, and without a working patch a DTS track can play silently in the TV player (the switch copy says so). |
| `firmware-unproven` | Info only: "This TV software hasn't been tested with the TV's player." |
| `origin-untrusted` | Settings only (R8): "The server address can't be trusted by the TV's player." |
| `dolby-vision` | Info only, decline copy verbatim (`widgets.engine.gate.dolby_vision`): "Dolby Vision plays in the app's player; the TV player would show HDR10" (the live-TV note is `widgets.engine.dv_tv_hdr10`: "TV player: picture is HDR10, not Dolby Vision"). Frozen policy wording. Measured afterwards on the G5, webOS 25, 2026-12-15/16: a P7 TV-player play logged Dolby Vision in the pipeline — the copy above is the policy's premise, not a measured outcome on that set; see `docs/dolby-vision.md`. |
| `rate` / `enhancement` / `not-direct-play` / `container` | Info only, no on-screen line (identical outcome). |
| `map-ambiguous` | "Two audio tracks look identical to the TV — the app is picking up instead." |
| `select-refused` (200) | "The TV rejected that audio track. The app is picking up instead." |
| `audio-mismatch` | "The TV picked a different track than asked — the app is picking up instead." |
| `subtitle-unobtainable` | "Couldn't get the subtitles you chose. The app is picking up instead." |
| `window-unconfirmed` | "The TV's player couldn't take the screen. The app is picking up." |
| `load-refused` / `register-refused` | "The TV's player refused this file. The app is picking up." |
| `play-timeout` / `load-timeout` / `seek-timeout` / `clock-lost` | "The TV's player was too slow. The app is picking up." |
| `auth-expired` | "The TV's session with the server expired. The app is picking up." |
| class 6 (muted bitstream) | nothing on screen (undetectable, R7); Info: "Player: TV — check your receiver's display on DTS files. This can't be detected from the app." |

---

## 9. Probes S1–S7: decisive line and mechanical PASS/FAIL

Probe ids **S1–S7** here are the device-research probes whose fixtures §11 requires — they are
the manual sequence the plan's v5 D7 places at tier L5. They are a
different list from the acceptance table S1–S5 in `docs/uri-engine-plan.md` (v4); keep the two
apart in test names and issue threads. Every verdict is a numeric/string comparison on the pasted
line itself — no interpretation.

| probe | decisive line(s) | PASS (mechanical) | FAIL (mechanical) |
|---|---|---|---|
| S1 — system-player baseline (no build) | no NJ line exists; the paste is `S1 <outcome> avr=<label>` | AVR label on file F2 ∈ {DTS-HD MA, DTS:X} and F1 = Dolby Digital | PCM/silence on F2 (one repeat with Pass Through) |
| S2 — TV player takes the file | `uri#N: play ok ms=<≤15000> pos=<ms>`, `pos>0` | T5 `load ok`, T4 `window placed … rv=1`, `play ok`, and a later `pos` > play's `pos`; AVR = Dolby Digital | any one of the four missing — the **absent** line names the stage (`register ok` missing = bus; `window unconfirmed` = plane; `load refused` = load; `play unsolicited/unconfirmed` = play) |
| S3 — bitstream at the receiver | `uri#N: expectation audio=dts-hd basis=patch=y,edid=n,out=earc` + `uri#N: audio confirmed index=0 want=dts-hd got=dts-hd via=audioinfo` | the two green lines **and** AVR ∈ {DTS, DTS-HD MA, DTS:X} | green lines but AVR = PCM/silence → **class 6 by exclusion**, not our bug; red lines → S2/S4 explain |
| S4 — track mapping | `uri#N: map ok tracks=3 order=0>2,1>0,2>1` + three `select sent`→`audio confirmed` pairs | valid permutation; each `want=` matches the hand-picked track; AVR label changes within 2 s for all three | `map declined reason=ambiguous` (→ PID mandatory or remux); `select refused code=200`; `audio mismatch` (map bug); confirmed but AVR contradicts → wrong mapping confirmed: fix the map, no retry |
| S5 — audio hot switch | `uri#N: select sent kind=audio index=<n2>` followed by `audio confirmed`, with **no** new `open` | one select→confirmed pair per switch, no second `uri#M: open`, no `handed off`, position kept (Δpos ≤ 2000 ms) | second `open` = reload demanded (product decision); `control pause unconfirmed` = uncooperative service; `handed off` = spurious handoff |
| S6 — subtitle compositing (visual) | support lines `uri#N: play ok … pos>0` + `uri#N: expectation …` | cue visible and opaque over moving video: `play ok` proves playback was alive, so invisibility is **compositing**, not playability | invisible with `play ok` present → band/native renderer/window; invisible with `play unconfirmed` → not S6, it is S2 |
| S7 — seek and subtitle sync | `uri#N: control seek done target=71200 got=71300 ms=480 discarded=2` (+debug `clock rewind`) | \|got−target\| ≤ 1500 ms; `discarded=>0` proves epoch-drop; no `seek done` line without our seek; on-screen cue is the target's | `control seek unconfirmed … after=15000ms; refused (TimedOut)` = service; \|got−target\|>1500 = rebase bug; stale cue with seek ok = clock/epoch bug (v3#2); seek ok but `subtitle refused src=file code=http404` = server doesn't serve the embedded track |

Edge cases the harness must expect:

* **`playing` without our `play`** → T10 `play unsolicited` → handoff `service-error` with
  `stage=play`. Never treated as success.
* **Normal sequence — `subscribe` before `loadCompleted`**: the accepted `load` reply
  carries only the `mediaId`; `subscribe` is sent immediately on that reply (the client
  stays in `Loading`), and `loadCompleted` — like the playback events — arrives on that
  subscription. T5 `load ok` prints when that `loadCompleted` is processed.
* **`loadCompleted` arriving in the load reply** → T5 `load ok` prints at load; the startup
  deadline is cancelled the same; no second `load ok`, and no second `subscribe` (the one
  sent on the reply's acceptance already covers it).
* **Video-only file**: `open … audio=0`, `map ok tracks=0`; T15, T7, T8 are **absent** (a silent
  `none` expectation has no diagnostic value).
* **Hot switch between identical descriptors**: never attempted → `select skipped
  reason=same-descriptor`.
* **Two handoffs**: impossible by the v5 D1 type design — handoff permission is a linear
  `Option<HandoffToken>` consumed on use (the `uri_tried` bool the earlier plan carried is
  explicitly gone); if the feed fails after handoff, no second
  `uri:` attempt exists — the gate test asserts never two `open` lines for the same item in one
  attempt.
* **A line that fails the grammar** (serialization bug): debug prints `diag malformed`; stable
  can only produce it if the type allowed it, and the type doesn't.

---

## 10. Executable grammar

The file **`ci/uri-log-grammar.txt`** (to be added with the implementation) holds one entry per
line, `<id> TAB <anchored regex>`, valid for the Rust `regex` crate and for `grep -E`. It is the
single source of truth: the serializer test (§11) reads it with `include_str!` and so does the
fixture gate. Anchoring is mandatory: a line may not match more than one entry, and every line
starting `^uri` must match exactly one (or `^uri: declined` / the two `diag` meta lines).

```text
# ci/uri-log-grammar.txt — one anchored pattern per shape, TAB-separated
T1	^uri: declined \((not-opted-in|not-direct-play|container|rate|enhancement|dolby-vision|firmware-unproven|binding-unavailable|origin-untrusted|pipeline-drops-dts|dts-support-unknown)\)$
T2	^uri#([1-9][0-9]*): open container=(mkv|mp4|ts|m2ts|other) video=(h264|hevc|av1|vp9|vc1|mpeg2|other) audio=([0-9]+) text=([0-9]+)( resume=([0-9]+))?$
T3	^uri#([1-9][0-9]*): register (ok|refused) rung=(named|anon)( code=(-1027|-1028|denied))?$
T4	^uri#([1-9][0-9]*): window (placed|unconfirmed) step=(create|place|rv0) src=([0-9]+x[0-9]+) rv=(-?[0-9]+)$
T5	^uri#([1-9][0-9]*): load (ok|refused)( ms=([0-9]+))?( code=(-?[0-9]+|denied))?$
T6	^uri#([1-9][0-9]*): map (ok|declined) tracks=([0-9]+)( order=[0-9]+>[0-9]+(,[0-9]+>[0-9]+)*)?( reason=(ambiguous|count-mismatch|no-match))?( dup=(aac|ac3|eac3|dts|dts-hd|dts-x|truehd|mp3|flac|vorbis|opus|pcm|other)/(1\.0|2\.0|5\.1|6\.1|7\.1|5\.1\.2|7\.1\.2|n))?$
T7	^uri#([1-9][0-9]*): select (sent|skipped|refused|unconfirmed) kind=(audio|text) index=([0-9]+)( stream=([0-9]+))?( code=(-?[0-9]+))?( reason=(already-selected|same-descriptor))?$
T8	^uri#([1-9][0-9]*): audio (confirmed|mismatch|absent) index=([0-9]+) want=(aac|ac3|eac3|dts|dts-hd|dts-x|truehd|mp3|flac|vorbis|opus|pcm|other)/(1\.0|2\.0|5\.1|6\.1|7\.1|5\.1\.2|7\.1\.2|n) got=((aac|ac3|eac3|dts|dts-hd|dts-x|truehd|mp3|flac|vorbis|opus|pcm|other)/(1\.0|2\.0|5\.1|6\.1|7\.1|5\.1\.2|7\.1\.2|n)|none) via=(audioinfo|trackselected)$
T9	^uri#([1-9][0-9]*): subtitle (ok|refused) src=(server|file) fmt=(srt|ass|vtt|pgs|vobsub) code=(http[0-9]{3}|-?[0-9]+) ms=([0-9]+)$
T10	^uri#([1-9][0-9]*): play (ok|unsolicited|unconfirmed) ms=([0-9]+) pos=([0-9]+|none)$
T11	^uri#([1-9][0-9]*): control (seek|pause|resume) (done|unconfirmed) target=([0-9]+) got=([0-9]+|none)( ms=([0-9]+))?( discarded=([0-9]+))?( after=[0-9]+ms; refused \(TimedOut\))?$
T12	^uri#([1-9][0-9]*): service-error code=([0-9]+) stage=(load|subscribe|play|seek|select|unknown)( x(?:[2-9]|[1-9][0-9]+))?$
T13	^uri#([1-9][0-9]*): handed off \((register-refused|window-unconfirmed|load-refused|map-ambiguous|map-count-mismatch|map-no-match|select-refused|audio-mismatch|subtitle-unobtainable|play-timeout|load-timeout|seek-timeout|service-error|network|auth-expired|clock-lost)\) pos=([0-9]+) waited=([0-9]+) window=(released|quarantined|pending)$
T14	^uri#([1-9][0-9]*): released (ok|linger-exceeded|quarantined) ms=([0-9]+)$
T15	^uri#([1-9][0-9]*): expectation audio=((aac|ac3|eac3|dts|dts-hd|dts-x|truehd|mp3|flac|vorbis|opus|pcm|other)|none) basis=patch=(y|n),edid=(y|n),out=(earc|optical|tv|unknown)$
D16	^uri#([1-9][0-9]*): clock (frozen|resumed|rewind) pos=([0-9]+) drift=(-?[0-9]+)$
D17	^uri#([1-9][0-9]*): progress pos=([0-9]+)$
M1	^uri#([1-9][0-9]*): diag truncated lines=([0-9]+)$
M2	^uri#([1-9][0-9]*): diag malformed stage=(open|register|window|load|map|select|audio|subtitle|play|control|service-error|handed|released|expectation|clock|progress)$
```

The two secret patterns the same gate asserts against every `^uri` line:

```text
SECRET (?i)(api[_-]?key|token|authorization)=
SCHEME ://
```

Note what makes this cheap to keep true: `SECRET` and `SCHEME` have **no legal match site** in the
grammar above — no field is named `token`/`apikey`, no value is a URL. If a future template adds a
field that could ever trip them, the fixture gate fails on first paste, not in the field.

Worked extraction of one pill (what the owner actually runs):

```sh
# on the television the event log is /tmp/nativejelly-events.log (rust-modules/base/src/eventlog.rs)
sed -n '/uri#4: open/,/handed off\|released/p' /tmp/nativejelly-events.log > pill.log
grep -cE '^uri' pill.log                                  # ≤ 20 (+1 if diag truncated)
grep -nEi '(api[_-]?key|token|authorization)=|://' pill.log   # must print nothing
```

---

## 11. Tests that must exist (the PR that implements this adds them)

All of these assert on **serializer return values**, not on log files read back through the app —
the v5 D6 list bans "tests on logs" and these are not that; only test 7 consumes committed static
device captures, which is data, not a live log tail.

1. **`uri_diag_serialization_matches_grammar`** — the full cross product: every template × every
   outcome × optional-field present/absent combinations are constructed and serialized; each line
   must match **exactly one** entry of `ci/uri-log-grammar.txt`, and must match no other entry
   (shape disambiguation: e.g. T2's `audio=` count vs T8's verb `audio` may never both match).
2. **`uri_diag_lines_carry_no_secrets`** — over the same corpus: zero matches of
   `(?i)(api[_-]?key|token|authorization)=` and zero of `://`.
3. **`no_uri_field_can_carry_a_runtime_string`** — the `schema.rs` precedent, duplicated for the
   new source file: grep `UriDiag` for `String` fields; fail on any. (Same style as
   `no_variant_can_carry_a_runtime_string` in `rust-modules/src/diag/schema.rs`.)
4. **`uri_diag_hostile_service_error`** — poisoned input: force a service/transport error whose
   text contains `http://10.0.0.5:8096/Videos/x/stream.mkv?ApiKey=SEGRETO` (and an
   `Authorization:` header line). Assert the serialized output contains **only** `code=` numerics,
   matches the grammar, and yields zero `SECRET`/`SCHEME` matches. The scrub unit is *not* invoked
   in this test — it must pass at the type level first.
5. **`uri_pill_truncation_keeps_terminals`** — an attempt of >20 lines emits exactly one
   `diag truncated lines=20` after the cap and every terminal (T13/T14/T12) after the cap still
   prints; non-terminals after the cap never print.
6. **`uri_pill_dedup`** — three identical T12s in one attempt serialize to one line carrying `x3`;
   D16 prints on transitions only.
7. **Probe fixtures under `tests/fixtures/uri/`** — one device-captured log per probe,
   `S1.log` … `S7.log` (from a debug build, scrubbed by the same pipeline, no hostnames), plus a
   gate test: every `^uri` line in every fixture matches `ci/uri-log-grammar.txt`, zero
   `SECRET`/`SCHEME` matches, and each pill's extraction (§10) terminates on a terminal line.
   These are the **same** two checks as tests 1–2, applied to real device output.
8. **`every_decline_reason_has_an_osd_row`** — each `gate reasons` and `runtime reasons` token
   appears exactly once in §8's table (mirrors schema.rs's privacy-document test: the doc is
   written *before* the thing ships; here the table is the OSD string source).
9. **`uri_diag_basis_edid_requires_measurement`** — `edid=y` is produced only from a dedicated,
   measured input (a `SoundOutput`-reader extension that parses the EDID signal); default state of
   the code today must serialize `edid=n`. Guards the §5.2 honesty rule.

The addition protocol, verbatim in intent from `schema.rs`'s "Adding a variant": **a new template
means three things at once — a grammar line in `ci/uri-log-grammar.txt` + a row in this document
+ the OSD phrase if the viewer loses anything (R1/R4) — and the tests above fail without them.**

---

## 12. Corrections applied while transferring the research design (path audit)

The design this document turns into an artifact was drafted against research notes. Everything it
cited was re-verified against this checkout; the following were wrong or ambiguous and are fixed
above:

| Draft said | Reality | Fix in this doc |
|---|---|---|
| `DiagEvent` in `rust-modules/…/diag/schema.rs` | Real path here is **`rust-modules/src/diag/schema.rs`** (the fork moved it out of the telemetry crate the project of origin uses) | cited at the real path |
| line `audio: dts_restore detected=yes|no` "exists" | Not emitted by any code today. It is **promised** by `docs/uri-engine-plan.md` (R3); what exists is `devcaps: dts_restore_plus is active (adecswitch in gstcool.conf); …` in `rust-modules/platform/src/devcaps.rs` | §3/§5 cite the plan promise as the plan promise and the devcaps line as the current marker |
| `edidType` contains `dts` → `basis=edid=y` | `edidType` appears nowhere in this repo; the `getSoundOutput` reader (`rust-modules/platform/src/webos/sound_output.rs`) parses only `soundOutput`/`lastSoundOutput` | `edid=y` gated behind a measurement that does not exist yet (test 9) |
| D18 `soundoutput` line | never measured on the device | excluded from templates and grammar (§5.5) |
| T11 template omitted `ms=` while the S7 example carried it | contradiction between template table and probe example in the draft | `ms=` made an optional fixed-position field (§4 note) |
| reason set shared unsplit by T1/T13 | gate reasons can never occur at runtime and vice versa | two disjoint token rows (§3); grammar enforces T1=gate, T13=runtime |
| `19-probes.md`, `08-uri-spec.md`, "Plyn spec A.4/A.7" | files from the scratch research dir, not this repo | their content that matters (probe table §9, transport drops URL) is inlined with repo-local anchors |
| `tests/fixtures/uri/`, `ci/uri-log-grammar.txt` | do not exist yet | named as **required deliverables of the implementation PR**, with exact paths |
| drafted against plan v4, "nothing built yet" | while transferring, plan **v5 (D1–D8)** and the `uri/*` code lanes landed on `main` | status header and §13 align the vocabulary with D1–D7; nothing in v5 invalidated the shapes |
| code will live in `rust-modules/platform/src/tv/uri/*` (the plan's Licensing section) | the merged implementation is at **`rust-modules/src/player/uri/`** | header cites the real path; §4 records the free-text `declined (…)` strings already emitted there as migration owed |

Also verified as real and cited unchanged: `rust-modules/base/src/eventlog/scrub.rs` with
`scrub_local` + `CREDENTIAL_PARAMS`/`CREDENTIAL_HEADERS`; `receiver_ready` in
`rust-modules/src/player/engine.rs`; the exported-window placement line in
`rust-modules/src/player/pump.rs`; `docs/uri-engine-plan.md`; `docs/lab-diagnostics.md` (the
lab log path the pill rides out on); `PRIVACY.md` (repository root) and the schema-table test
`the_privacy_document_carries_the_generated_table` referenced by `schema.rs`.

## 13. Alignment with plan v5 (D1–D8)

The plan gained an architecture section while this document was being transferred; the vocabulary
is deliberately the observability half of it, with no new facts invented:

* **D1 (session sum type).** The terminal anchor of §6 is the observable twin of exhaustive
  `teardown`: `released` (T14) is the line `UriSession::stop()` produces, and the "no second
  handoff" edge is the linear `HandoffToken`, not a boolean.
* **D2 (Clock epochs).** Already pinned in §4's note: T11 `discarded=` is stale-epoch rejection
  made visible; D16 `rewind` is the clamped backwards jump.
* **D3 (primitive events).** Every engine primitive has exactly one line shape, and the `UriDiag`
  serializer is the only renderer of it: `Loaded`→T5, `TrackConfirmed`→T8, `SeekLanded`→T11,
  `Position`→T10 `pos=` (continuous only in D17), `EndOfStream`→T14, `Failed`→T12 (then T13/T14).
  The coordinator chooses **whether and with which closed reason** a line prints; it never writes
  text.
* **D5 (tri-state `dts_support`).** The three input facts of the function are exactly T15's
  `basis=` triple (snapshot→`patch`, `sound_output`→`out`, `edid`→`edid`, and `edid` stays `n`
  until measured, §5.2). `Unknown` is the new gate token `dts-support-unknown` (§3, §8, grammar
  T1); the absence of DTS ranking is `pipeline-drops-dts`. `Confirmed` **never** appears in a line:
  even then T15 prints as `expectation`, because D5's own warning — a heuristic "detected" that
  lies poisons every report after it — is R7's class-6 rule restated.
* **D6 (delete, don't keep).** "Tests on logs" is why §11 asserts on serializer outputs; D6's
  ban on `bool detected` is why the vocabulary has `expectation`/`basis` and no `confirmed` for
  anything downstream of the set's analog output.
* **D7 (test pyramid).** The §11 grammar/serialization/pill tests are L0 pure tests and run in the
  host build; the seven fixture files are static captures (<1 s, L3); the probes of §9 are exactly
  D7's L5 manual sequence.
* **D4 (UriMedia on the host simulator).** The serialization corpus of §11.1–§11.2 needs no
  device; only §11.7's fixture files are device-sourced.

## CI note for this documentation PR

`.github/workflows/quick.yml` triggers only on pushes to `uri/**`, `ci/**`, `fix/**` (plus manual
dispatch) — a `docs/**` branch does not match, and `ci.yml` deliberately excludes `docs/**/*.md`
from its `paths` filter. So this PR is expected to show **no checks**; the repo runs no
required status checks on `main`, and prose gates nothing. The grammar becomes executable when
`ci/uri-log-grammar.txt` lands with the implementation (§10 and its §11 tests).
