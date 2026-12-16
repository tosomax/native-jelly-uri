---
name: uri-lane-review
description: >
  Review changes to the URI / TV-player lane before merge: audio track mapping, PGS overlay
  vs native TV text subtitles, subtitle/text workers, the single handoff, the LS2/URI
  protocol session, route-control claims, and resume (play → playing → seek). Use whenever a
  change touches the URI engine, `player/uri*`, `player/uri_route.rs`, the `uri:` diagnostic
  vocabulary, or docs that claim what the TV player does (Dolby Vision, DTS passthrough,
  subtitles). It encodes the lane's invariants and the review-before-merge process; it does
  not replace `docs/uri-engine-plan.md` or `docs/uri-diagnostics.md`, which are the design
  record and the log grammar.
---

# URI lane review — invariants, process, evidence

The URI lane plays a file with the TV's own pipeline (`com.webos.media`) instead of the
app's buffer-feed engine, to reach DTS/DTS:X passthrough. It is the least forgiving surface
in the app: the service is another process with its own timing, its track lists are not in
container order, and most failures are silent unless the log names them. Review against the
invariants below, in this order.

## Process (non-negotiable)

1. **Separate reviewer before merge or build.** Every worker output in this lane goes to a
   separate reviewer session first — model `deepseek-v4.1-flash#high`
   (`deepseek-v4.1-flash@high`). The implementer does not self-approve, and the author of a
   change does not grade it. The reviewer writes findings; the author fixes or rebuts each
   one explicitly.
2. **No local compilation.** This lane builds only in GitHub Actions
   (`gh workflow run ci.yml --repo tosomax/native-jelly-uri --ref <branch>`). A local
   `cargo`/`make` result is not evidence for or against a URI change; CI on the exact
   committed tree is. (A lane rule for URI work — it does not contradict the general
   `make check` guidance for the rest of the tree.)
3. **Device evidence over inference.** Behaviour claims about the TV pipeline need a device
   observation (event log, TV system log, receiver display, viewer confirmation) with set,
   firmware and build named. A static reading is labelled as such and stays "deduced" in
   the docs until measured — `docs/dolby-vision.md` keeps that split deliberately.
4. **Hold the TV lock for device work** and do not drive the set while another lane holds
   it (see the `tv-lock` skill). Read-only log collection is the exception.

## Invariants — check each one the diff can touch

- **Route control closes.** A URI claim applied in place returns `AppliedInPlace` and
  advances the projection; it must never leave the control in `Prepared` waiting for a
  physical `Load` that will not come from this lane. Check every claim arm, not just the
  happy one.
- **Nothing blocking on the frame thread.** Subtitle fetches (text and PGS) run on bounded
  workers with timeouts and byte caps (`player::uri::text_fetch`, the PGS pending fetch);
  the pump only polls/installs results. No HTTP, no demux, no unbounded wait in a frame.
  A fetch that lands late installs against its identity/epoch or is dropped, never applied
  blindly to a newer play.
- **One handoff, one reason.** URI → feed happens at most once per play, at the current
  confirmed position, through the single `SubtitleUnobtainable` (and sibling runtime
  reasons) path. No second handoff, no URI↔feed bounce, no play that silently drops an
  asked-for subtitle or receiver passthrough. Feed never hands back to URI.
- **Closed `uri:` vocabulary.** Every diagnostic line matches the grammar in
  `docs/uri-diagnostics.md` (T1–T15 + debug D16/D17): closed token tables, fixed field
  order, no URL, no service text, no new token without a grammar change and its tests.
  If a diff adds a line, the grammar row and the serializer/tests move together.
- **Identity and epochs.** Pending subtitle/PGS installs, seek landings and clock samples
  are tagged with the play/track identity and epoch they belong to. A stale landing
  (previous source, previous seek, previous play) must reposition or drop by rule, not by
  timing luck. Tests that touch shared globals (`SEEK_LANDED`, installed sources) hold
  `nj_base::testlock::serial()`.
- **Subtitles: two honest paths, never a silent third.**
  - Embedded **text the TV exposes**: drawn natively by the pipeline — no fetch, no app
    styling. The recognition heuristic is exact and narrow: a `sourceInfo.subtitleTrackInfo`
    entry whose `trackNum` **equals `desired_sub_idx`** (the app render ordinal at pick
    time — *not* a container stream index in general; the equality was measured on one
    captured file), whose type is empty or `text`, and whose language is canonically
    compatible (`native_text_lang_ok`: codes fold via `lang_matches`, a codeless track is
    matched by `languageName`, a language unknown on both sides is accepted, an explicit
    mismatch or an unmapped known name refuses). Activation waits for `Playing` +
    `sourceInfo` (or its timeout); every activation/switch sends `selectTrack type=text`
    then `setSubtitleEnable true`, and switching away hides with `false`. Limits to keep
    in review: duplicate same-language tracks cannot be told apart by language — the
    ordinal equality is the only key, so if the app ordinal and the TV numbering ever
    diverge (mixed bitmap/text lists, forced-flag variants) the match is simply absent
    and the designed fallback is the app overlay, never a widened guess; widening the
    heuristic needs new device evidence.
  - Embedded **text the TV does not expose** (empty/unmatched `subtitleTrackInfo`, refused
    native command) and **PGS**: fetched by the app (bounded worker) and drawn by the app
    renderer — libass for text, the bitmap overlay from raw PGS bytes (`player::uri::pgs`).
    VobSub/DVB are not carried in URI and decline to feed. A refused native select falls
    back to the app path; only a subtitle that cannot be obtained at all takes
    `subtitle-unobtainable`.
- **Audio mapping is by identity, not by position.** Container order and the service's
  track order differ (measured on device). Map container ↔ service tracks by descriptor
  (codec class/channels/language) and PID where both sides have one; ambiguous duplicate
  descriptors decline (`map-ambiguous`) rather than guess. After `selectTrack`, verify
  against the following `audioInfo` — never trust the index alone.
- **Resume is a sequence: play → playing → seek.** A resume lands only after the session
  reports `Playing`; seeks sent before that are early, not wrong-position. The reported
  position is the last confirmed sample (never the interpolated display clock), and a seek
  completes on its attributed `seekDone` + first `currentTime`, discarding pre-landing
  samples (epoch rule in `docs/uri-engine-plan.md` v3).

## Reading the evidence

- App event log (primary): `ssh root@<tv> 'sh -s' < tools/tv-log.sh` — filtered to the
  `uri#N:` attempt lines plus `player:`/`audio:`/`devcaps:` context. Every URI claim in a
  review should be quotable from one attempt's lines (T2 `open` → T15 `expectation`).
- TV system log (pipeline verdicts the app cannot see, e.g. `NL_DOLBYVISION_INFO` and
  `videoInfo.hdrType` in `/var/log/messages` via `starfish-media-pipeline`): the
  **pipeline's** verdict — what stream/profile it decided to play as. That is not a panel
  reading: panel state is the `settingsservice` read (`dimension.dynamicRange` /
  `pictureMode`) or a photo/viewer confirmation. Never close a "what the panel showed"
  claim with the pipeline line alone, nor a pipeline claim with the panel read — name
  which instrument measured what (the split `docs/dolby-vision.md` §6a keeps).
- Full recipes and log paths per flavour: `docs/debugging-on-device.md`.

## References

- Design record and acceptance probes: `docs/uri-engine-plan.md` (incl. the measured
  updates appended to its sections — later dated notes supersede earlier lines).
- Log grammar, token tables, failure classes: `docs/uri-diagnostics.md`.
- Dolby Vision claims and their measured/deduced split: `docs/dolby-vision.md`.
- Device logging: `docs/debugging-on-device.md`, `tools/tv-log.sh`.
- Tests: `rust-modules/src/player/uri_route_tests.rs`, `rust-modules/src/player/uri/`
  (session, pgs, text_fetch), run host-side by CI (`ci.yml`); device proof still needs a
  debug IPK installed by hand (see `docs/ci-debug-ipk.md`).

## Review checklist (paste into the review)

- [ ] Reviewer ≠ author; findings answered one by one.
- [ ] No local-build claim; CI run on the committed tree named in the PR.
- [ ] Each touched invariant above checked, with the line/test that proves it.
- [ ] Any new/changed `uri:` line has its grammar row and tests.
- [ ] Behaviour claims cite device evidence (set, firmware, build, log line) or are
      labelled deduced/open. No invented entity, path or option.
- [ ] Docs that the change made false are updated in the same PR, keeping the earlier
      reasoning visible where it explains a frozen decision.
- [ ] No secrets, hosts or account data in code, logs, commits or the PR body — use
      placeholders (`<tv>`, `host`) everywhere.
