# Debugging on the device: where the event log is, and how to read an attempt

The television keeps one event log per install, and it is the primary debugging
surface for playback: every `uri:` attempt, every hand-off to the feed engine,
and the `player:` / `audio:` / `devcaps:` lines around them are in it, already
scrubbed by the app before a line is written. This document says **which file
it is for each flavour**, how to read it without guessing, what each `uri:`
line means, and how to cut one attempt out of the log as a small pasteable
"pill" for an issue.

[`tools/tv-log.sh`](../tools/tv-log.sh) does the reading. It is POSIX `sh`,
runs on the television as root, writes nothing there, and is fed over `ssh`:

```sh
ssh root@<tv> 'sh -s' < tools/tv-log.sh
```

Everything below can also be done with plain `tail` / `grep` / `sed` over
`ssh` — the script just encodes the paths and the useful-line filter so they
are not re-derived (wrongly) each time.

---

## 1. The exact path, per flavour

There are three installs, and each has its own runtime root, so the log file
**name** is the same and the **directory** is what differs
(`rust-modules/base/src/paths.rs`, `resolve_runtime_dir`, and its test
`a_flavoured_install_gets_its_own_runtime_root`; the same rule is spelled for
the shell in the `Makefile`'s `RUNDIR`/`EVENTLOG`, queryable with
`make -s print-eventlog FLAVOR=<f>`):

| flavour | app id | runtime root | event log |
|---|---|---|---|
| `stable` | `com.sostk.nativejelly` | `/tmp` | `/tmp/nativejelly-events.log` |
| `debug` | `com.sostk.nativejelly.debug` | `/tmp/com.sostk.nativejelly.debug` | `/tmp/com.sostk.nativejelly.debug/nativejelly-events.log` |
| `nightly` | `com.sostk.nativejelly.nightly` | `/tmp/com.sostk.nativejelly.nightly` | `/tmp/com.sostk.nativejelly.nightly/nativejelly-events.log` |

Two consequences worth internalising:

* **The stable install is the exception, not the rule.** It keeps `/tmp`
  itself (so every old recipe addressed at it stays true), and a flavoured
  install gets `/tmp/<app id>`. There is therefore **no**
  `/tmp/com.sostk.nativejelly/` directory and never will be: applying the
  flavoured rule to the stable id invents a path no install fills.
  `tools/tv-log.sh -p com.sostk.nativejelly` knows this; a hand-written
  `/tmp/$APPID/nativejelly-events.log` does not.
* On the development television the app being exercised is the **debug**
  install (the tracked `Makefile` default is `FLAVOR=debug`), so the log you
  want there is `/tmp/com.sostk.nativejelly.debug/nativejelly-events.log`.
  Which install produced a given log is also its first line, written before
  anything can fail:

  ```
  install: id=com.sostk.nativejelly.debug flavour=debug runtime=/tmp/com.sostk.nativejelly.debug features=dev APPID_env=<value|unset>
  ```

The log is truncated at every launch and `/tmp` is swept on reboot, so it
holds the **current launch of that install only**. Collect it before
relaunching the app or rebooting the set, or it is already gone — and a
0-byte or absent flavoured log usually means only that that install has not
run since the last sweep.

To discover which runtime roots exist on a set (stable has no
`/tmp/com.sostk.*` entry — see above):

```sh
ssh root@<tv> 'ls -d /tmp/com.sostk.* 2>/dev/null'
```

### Reading it

With the tool (recommended; defaults to the debug install, last 200 useful
lines):

```sh
ssh root@<tv> 'sh -s' < tools/tv-log.sh                       # debug, last 200 useful lines
ssh root@<tv> 'sh -s -- -n 50' < tools/tv-log.sh              # last 50 useful lines
ssh root@<tv> 'sh -s -- -p com.sostk.nativejelly' < tools/tv-log.sh   # stable install
ssh root@<tv> 'sh -s -- -p com.sostk.nativejelly.nightly' < tools/tv-log.sh
ssh root@<tv> 'sh -s -- -f' < tools/tv-log.sh                 # follow (tail -F), Ctrl-C stops
ssh root@<tv> 'sh -s -- -a' < tools/tv-log.sh                 # whole log, no filter
```

Options: `-n N` (default 200; with the filter, the last N *useful* lines —
the log is filtered first, then tailed, so heartbeats cannot push an attempt
out of the window), `-a` (everything without the filter: the whole log,
unless `-n` is given explicitly, in which case the last N lines of it; in
follow mode it still starts from the last N lines), `-f` (follow with
`tail -F`), `-p <app id>`. The useful-line filter keeps `uri#…` and
`uri: declined`, `player: TV-player …`, `audio: …`, `devcaps: …` and
`markers: …` lines. The resolved path is printed to stderr, so stdout stays a
clean, pasteable log. If the file is absent the script says exactly which
path it sought, whether that install's runtime root exists at all, and which
`/tmp/com.sostk.*` roots (with logs) the set does have — "app never launched
since the sweep" and "wrong app id" look different in that output.

By hand, the same reads are:

```sh
ssh root@<tv> 'tail -n 200 /tmp/com.sostk.nativejelly.debug/nativejelly-events.log'
ssh root@<tv> 'grep -E "uri#|uri:|player: TV-player|audio:|devcaps:|markers:" \
                 /tmp/com.sostk.nativejelly.debug/nativejelly-events.log | tail -n 200'
ssh root@<tv> 'tail -F /tmp/com.sostk.nativejelly.debug/nativejelly-events.log'
```

(substituting the stable or nightly path from the table for those installs).
Nothing above writes to the television, and no line printed needs redacting
by you: the app scrubs credentials, hosts, bare addresses and viewing
identity **before** writing (`base/src/eventlog/scrub.rs`), and the `uri:`
vocabulary itself has no field that can carry a URL, a title or a service
error text (§3). Do not add `grep` patterns of your own that go hunting for
URLs in other files and paste the result.

---

## 2. How to read one attempt

A play through the TV player is one **attempt**, numbered `uri#N` (monotonic
per process, from 1). Read it anchor-to-terminal:

1. **`uri#N: open …` (T2) is the anchor.** Everything after it with the same
   `#N` belongs to this attempt. Its fields state what was asked for: the
   container *class*, the video *class*, how many audio and text tracks the
   container declares, and the resume position if any.
2. **Follow the same `#N` through the stages** — register, window, load,
   map, select/audio, subtitle, play, expectation, control — until a
   **terminal** line closes it: `uri#N: handed off (…)` (T13, the one-way
   hand-off to the feed engine, with the closed runtime reason) or
   `uri#N: released …` (T14, a clean close). An attempt with no terminal is
   cut off by a crash, a relaunch (which truncates the log), or an attempt
   still in flight — say which, do not invent the missing line.
3. **`uri: declined (…)` (T1) has no `#N`**, because no attempt started: the
   preflight gate refused before `open`. It precedes the attempts it
   explains and is the whole diagnosis by itself.
4. **Absence is evidence.** The stage where the lines stop *is* the finding,
   read together with the terminal reason: no `register` line at all points
   at the bus/registration, `window unconfirmed` at the video plane,
   `load refused` at the load, and so on (§3 gives each line's meaning). The
   filtered view keeps the `player: TV-player …` prose hand-off lines next to
   the `uri#N` lines for the same moment, which corroborate the reason in
   words.
5. **A fully green attempt still does not prove the receiver decoded
   anything.** `open → load ok → map ok → select sent → audio confirmed →
   expectation → play ok` proves what the app and the service *reported*.
   Whether the bitstream reached and was decoded by the receiver is outside
   the log — T15 is named `expectation` precisely because no vocabulary
   outcome may assert the HDMI wiring (see §4, mistake 2 and 3).

---

## 3. The closed `uri:` vocabulary (T1–T15)

The fifteen stable templates below are the whole `uri:` language
(`rust-modules/platform/src/tv/uri/diag.rs`, the `UriDiag` serializer — the
only writer of `uri:` lines; the design contract is `docs/uri-diagnostics.md`).
Fields are integers, booleans or closed-table tokens only: no URLs, hosts,
mediaIds, titles, raw language codes or service error text can appear. The
meaning here is what a reader of a log needs; the wordings in the table are
the serialised shapes, with optional fields in `[ … ]`.

| # | Line shape | Meaning |
|---|---|---|
| T1 | `uri: declined (<gate-reason>)` | The preflight gate refused; **no attempt started** (hence no `#N`). One closed reason: `not-opted-in`, `not-direct-play`, `container`, `rate`, `enhancement`, `dolby-vision`, `firmware-unproven`, `binding-unavailable`, `origin-untrusted`, `pipeline-drops-dts`, `dts-support-unknown`, `video-codec` or `quarantined`. This line alone is the diagnosis. |
| T2 | `uri#N: open container=<c> video=<v> audio=<n> text=<n> [resume=<ms>]` | **Attempt anchor:** the gates passed and this attempt started. Container/video are *classes* (`mkv`, `hevc`, …), `audio=`/`text=` are the declared track counts. |
| T3 | `uri#N: register <ok\|refused> rung=<named\|anon> [code=<int>\|denied]` | One rung of the service-registration ladder (`named`, then `anon`) and its outcome. Two `refused` rungs = registration exhausted; the terminal will say `register-refused`. |
| T4 | `uri#N: window <placed\|unconfirmed> step=<create\|place\|rv0> src=<WxH> rv=<int>` | The exported video window was created/placed (or not). `unconfirmed` at any `step=` means the pipeline never got a plane to render on — never blame a "suppressed" load downstream of it. |
| T5 | `uri#N: load <ok\|refused> [ms=<n>] [code=<int>\|denied]` | The service's reply to `load`. `denied` ties back to a refused registration rung (T3); a numeric `code=` (e.g. `104` for a missing/late `windowId` in the AVProxy path) is the service's refusal code, never its error text. |
| T6 | `uri#N: map <ok\|declined> tracks=<n> [order=0>2,…] [reason=<ambiguous\|count-mismatch\|no-match>] [dup=<class/ch>]` | The container-tracks → service-tracks mapping and its verdict. `ok` carries the permutation as `order=` (`0>2,1>0,2>1`: container index `>` service index). `declined` is a *mapping* refusal (ambiguous duplicate descriptors, count mismatch, no match) — a T6 outcome, not a T1 gate event, and it always carries its `reason=`. |
| T7 | `uri#N: select <sent\|skipped\|refused\|unconfirmed> kind=<audio\|text> index=<n> [stream=<sid>] [code=<int>] [reason=<already-selected\|same-descriptor>]` | One `selectTrack` outcome for one track. `skipped` with `same-descriptor`/`already-selected` is deliberate (nothing to change); `refused` + `code=` is the service rejecting that index, so the map — not the file — is the suspect. |
| T8 | `uri#N: audio <confirmed\|mismatch\|absent> index=<n> want=<class/ch> got=<class/ch\|none> via=<audioinfo\|trackselected>` | Post-select **verification**: what the service says is actually selected, checked against what was wanted. Never trust the T7 index alone — `mismatch` (ack arrived, truth differs) and `absent` (no track declared) are the failures this line exists to catch. |
| T9 | `uri#N: subtitle <ok\|refused> src=<server\|file> fmt=<srt\|ass\|vtt\|pgs\|vobsub> code=<httpNNN\|int> ms=<n>` | The cue fetch for the chosen subtitle (from the server endpoint, or the demux last resort), with its HTTP/outcome code and latency. `refused` here is the subtitle-unobtainable path — a play that silently dropped the asked-for subtitle must never be reported as success. |
| T10 | `uri#N: play <ok\|unsolicited\|unconfirmed> ms=<n> pos=<ms\|none>` | Our `play` compared against the service's `playing` event. `unsolicited` (playing with no `play` from us) is a failure shape, not a success; `pos=` is the first reported position. |
| T11 | `uri#N: control <seek\|pause\|resume> <done\|unconfirmed> target=<ms> got=<ms\|none> [ms=<n>] [discarded=<n>] [after=<n>ms; refused (TimedOut)]` | A user control and its deferred confirmation. `got=` vs `target=` grades the landing; `discarded=` counts clock samples rejected as stale-epoch (the clock coordinator dropping evidence, logged rather than silent); the `after=…; refused (TimedOut)` tail is the unconfirmed-after-timeout spelling. One line per control the user actually actuated. |
| T12 | `uri#N: service-error code=<int> stage=<load\|subscribe\|play\|seek\|select\|unknown>` | The service emitted an `error` event. Only the numeric `code=` and the `stage=` survive — the service's own message text never enters the log. An identical `(code, stage)` repeat within the same attempt is printed once. |
| T13 | `uri#N: handed off (<runtime-reason>) pos=<ms> waited=<ms> window=<released\|quarantined\|pending>` | **Terminal:** the one-way hand-off from the TV player to the feed engine, with the closed runtime reason (`register-refused`, `window-unconfirmed`, `load-refused`, `map-ambiguous`, `select-refused`, `audio-mismatch`, `subtitle-unobtainable`, `play-timeout`, `load-timeout`, `seek-timeout`, `service-error`, `network`, `auth-expired`, `clock-lost`, …), the position handed off at, how long the attempt waited (a `waited=` over the perceived-start budget is by itself a finding), and the window's fate. |
| T14 | `uri#N: released <ok\|linger-exceeded\|quarantined> ms=<n>` | **Terminal:** the session closed (user stop / end of stream / quarantine), in `ms=`. |
| T15 | `uri#N: expectation audio=<class\|none> basis=patch=<y\|n>,edid=n,out=<earc\|optical\|tv\|unknown>` | Right after load-ok and a confirmed audio selection: what the setup leads us to **expect** at the receiver, from the measured basis facts (DTS-restore patch present?, sound-output class). It is a prediction, admitted in its own name — there is deliberately no `bitstream ok/confirmed` outcome anywhere, because the app cannot know what the receiver locked onto (§2, point 5). `edid=` stays `n` until an EDID signal is actually measured on the set. |

Debug builds add two debug-only shapes on top of the fifteen — `uri#N: clock
<frozen|resumed|rewind> …` (D16, clock-coordinator transitions; a `rewind`
without our seek is the stale-sample clamp made visible) and `uri#N: progress
pos=<ms>` (D17, periodic position) — plus the serializer's own bookkeeping
(`uri#N: diag truncated lines=20` when an attempt exceeds the 20-line pill
cap, after which only terminals print; T13/T14/T12 are never suppressed).
Reading an issue's pill pasted from a debug log, expect to see D16/D17 and
know they are not failures.

---

## 4. Three mistakes that waste a round-trip

### 1. Reading `/tmp/nativejelly-events.log` as if it were the log

That path is the **stable** install's log, and only the stable install's
(§1). On a television being driven through the debug install — the normal
development case — it is either absent or it is a *different app's* log from
some earlier launch: it exists, it is plausible, and it says nothing about
the build you just exercised. This is the "evidence about the wrong process"
failure shape, and it is silent: no error anywhere, just a confident reading
of the wrong file. Ask which install you mean first —
`make -s print-eventlog FLAVOR=<f>` on the computer, `ls -d /tmp/com.sostk.*`
on the set, or just run `tools/tv-log.sh`, whose default is the debug install
and whose missing-file message lists the roots that do exist. Older prose
that says "send us `/tmp/nativejelly-events.log`" without naming a flavour
means the stable path; do not carry it over to a flavoured install.

### 2. Trusting `sndout` alone

`/proc/lgtv-driver/audio/sndout` is the kernel's own account of the audio
route, and it is worth reading — *during* playback, since LG rewrites it on
every policy change — but it proves much less than it appears to
(`docs/verify-passthrough.md` §5 is the full list):

* `OutputCodec=Pass-Through` is a **bypass**, and bypass names no codec: the
  identical string covers DTS core, DTS-HD MA, DTS:X and TrueHD. Which
  bitstream is on the wire comes from what you played plus the app-side
  declaration (T7/T8/T15), not from `sndout`.
* It is a snapshot of the TV's output port. It does not prove the receiver
  locked, decoded or displayed anything, and the `[ARC]` / `[EARC]` sections
  can disagree (`tools/uri-play-probe.sh` refuses to pick the nicer one and
  reports `unknown` on a conflict, for exactly this reason).
* Absent fields mean *unknown* on that firmware, not *mixed*; and a codec
  name (`PCM`, `DD`, `MAT`, …) means LG's mixer/encoder feeds the output —
  the negative reading is only trusted after the kernel has shown
  `Pass-Through` once since boot.

So: app log (what was asked for and what the service confirmed) + `sndout`
snapshot taken during the same playback (what the kernel route was) + the
receiver's own display / your ears (what arrived). Any one alone is a claim
looking for its corroboration.

### 3. Mistaking a log echo for a photograph

A log line is the app (or the service, as reported by the app) saying what it
believes happened. It is not a picture of the panel, and treating it as one
inverts the evidence:

* `play ok`, `audio confirmed`, `expectation …` can all be green while the
  screen shows no subtitle cue, a black video plane, or a receiver reading
  `PCM` — those are compositing / plane / wiring facts, and only a phone
  photograph of the screen (or of the receiver's display) proves them. The
  inverse also holds: an invisible subtitle *with* `play ok` present is a
  compositing finding, not a playability one.
* Repetition is not corroboration. The same state echoed on the next
  heartbeat, or a `markers:`/`audio:` line restating a decision the app made
  earlier, is one source talking again — not a second witness.
* The on-screen diagnostics panel is a separate channel with its own
  contract (it is designed to be photographed, and it carries no log-only
  facts by construction). Quote it as a photograph, with the flavour and
  app version visible or noted, and quote the log as a log; do not let
  either impersonate the other in an issue report.

---

## 5. Collecting a "pill" for an issue

A pill is one attempt, whole: from its `uri#N: open` anchor to its terminal
line (§2). It is at most ~20 `uri:` lines, pasteable as-is, and needs no
follow-up questions. (The harness prints `pill S<n> begin/end` markers around
scripted sequences for the same reason.)

1. **Reproduce once, then stop.** Note the attempt number:
   `grep -n 'uri#.*: open' <log>` on the set, or capture the `tv-log.sh -f`
   stream while you press play. Do **not** relaunch the app before
   collecting — relaunch truncates the log (§1).
2. **Cut the pill on the television** (debug path shown; substitute the
   flavour's path from §1, or set `LOG=` once):

   ```sh
   LOG=/tmp/com.sostk.nativejelly.debug/nativejelly-events.log
   sed -n '/uri#7: open/,/handed off\|released/p' "$LOG" > /tmp/pill.log
   ```

   with `7` replaced by the attempt number from step 1. The range ends at
   the first terminal (`handed off` or `released`); if there is no terminal
   line for that `#N`, copy from `open` to the last line of that attempt and
   say the pill is **incomplete** (crash / relaunch / still in flight) —
   never synthesise the missing ending.
3. **Fetch and check it before posting:**

   ```sh
   ssh root@<tv> 'cat /tmp/pill.log' > pill.log   # or: scp root@<tv>:/tmp/pill.log pill.log
   grep -cE '^uri' pill.log        # expect ~20: the non-terminal cap, plus any `diag truncated` marker and terminals
   grep -nEi '(api[_-]?key|token|authorization)=|://' pill.log   # must print nothing
   ```

   The `uri:` lines carry no URLs, hosts, titles or credentials by
   construction (§3), and the file was scrubbed before writing (§1) — the
   second check is a cheap belt over both braces, and if it ever prints
   something, the pill does not get posted.
4. **Post the pill with its provenance, and nothing else it doesn't need:**

   * the pill itself, whole, in a code block;
   * which install produced it: flavour/app id and the exact log path
     (§1's table) — `tools/tv-log.sh` prints it to stderr for exactly this;
   * what you did, in media-class terms ("played an MKV with DTS-HD audio
     and an ASS subtitle; switched audio twice") — never a title, URL or
     server address (none of them are in the pill; keep it that way in the
     prose too);
   * the outside-the-log facts the log cannot carry, if the claim needs
     them: the receiver display's label, your ears, a `sndout` snapshot
     *taken during the same playback* with its timestamp (§4.2), or a
     photograph of the screen / diagnostics panel for a visual claim (§4.3).

If the decisive line is missing — the expected template simply is not in the
pill — paste the pill anyway and say which template you expected: the
silence of a line is itself the outcome (§2, point 4), and it is often the
whole diagnosis.

---

## 6. Where this sits

* `tools/tv-log.sh` — the reader (this document's §1).
* `docs/uri-diagnostics.md` — the `uri:` vocabulary as a design contract:
  token tables, the six failure classes, the probe procedures whose decisive
  lines §2's reading rules come from, and the grammar the serializer is
  tested against.
* `docs/verify-passthrough.md` — what `sndout`, the patch markers and the
  receiver display each do and do not prove (§4.2), and `tools/dts-verify.sh`
  / `tools/uri-play-probe.sh` for sampling them during playback.
* `docs/lab-diagnostics.md` — the same log leaving a television that has no
  `ssh` at all (Cloud Test Lab), over the lab bridge instead of a shell.
