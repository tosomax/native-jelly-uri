# URI state failures: the register and the recovery contract

This document is the register of the ways a URI play can stop, lie, or leave a resource behind, and
the recovery contract that goes with it: one row per failure state, the line that detects it, what
it endangers, how the session recovers, and the test that pins it. It extends the rules of
`docs/uri-engine-plan.md` (v2, v3 and v5 included) and cites the `uri:` line shapes defined in
`docs/uri-diagnostics.md`, so every row here is observable in one pasted pill.

> **Revival note (2026-12-16):** this register was written on 2026-12-12 and revived onto
> `main` at #40 (upstream v0.13.0 included) by the cleanup PR that absorbs old PR #10, together
> with old #8 (the `map_tracks` oracle in `tracks.rs`) and old #9 (the `devcaps` tri-state trust
> and M1 markers line), then aligned below with #41's G5 measures. The test names in the table
> and the checklist below are historical pin names as written then, not current test fn names;
> the current tree pins the same rows under descriptive names, for example
> `handoff_permission_is_a_linear_token` and `register_timeout_hands_off_once_at_no_position`
> (rows 1–2), `load_timeout_hands_off_once` and `audio_info_deadline_hands_off` (rows 7, 9),
> `select_refusal_carries_code_200_in_t7` and `audio_mismatch_when_sourceinfo_disagrees`
> (rows 13–14), `a_stale_epoch_cannot_publish` in `clock.rs` (row 20), and
> `release_is_confirmed_before_destroy` / `teardown_always_unloads` (row 21), mostly in
> `rust-modules/src/player/uri/session.rs` and `uri_route_tests.rs`. Features measured since
> the register was written and now part of these rows' surface: the startup resume seek
> (play first, then seek; row 16/19 area); the URI subtitle paths of row 22 split in two —
> exposed TV text (`subtitleTrackInfo`, T7 `kind=text`) takes no fetch, and a refused native
> select falls back to the app-overlay fetch instead of handing off, while PGS bitmaps are
> the app overlay, taken by the bounded worker fetch and handed off on refusal (class 5 in
> `docs/uri-diagnostics.md`). Dolby Vision in URI, per `docs/dolby-vision.md` as measured on
> the G5 (webOS 25, build 0.13.0, 2026-12-15/16): a P7 **as-authored** TV-player play is
> measured as Dolby Vision (`NL_DOLBYVISION_INFO` profile 7, `hdrType:"DolbyVision"`,
> viewer-confirmed DV with AVR DTS:X); P8 single-layer in URI is measured only for its
> declaration (`profileId=8`, trackType single) and a successful TV-player play — no
> `NL_DOLBYVISION_INFO` P8 line was captured, so the panel's DV state for P8-in-URI is **not**
> measured; and P7 converted to 8.1 in URI remains to measure (P0b), as does the P8 panel
> read (P0a). Row 24's expect-never-claim rule therefore still governs the unmeasured legs:
> "P7/P8 in URI" is neither wholly open nor wholly closed.

## The register

Rows are terse by design. `T1`–`T15`, `D16` and `D17` are the line shapes of
`docs/uri-diagnostics.md`; `handoff` is T13 and `release` is T14. The last column is the test that
must fail against the broken behaviour before the row counts as handled.

| # | trigger | detection | resource at risk | recovery | test that pins it |
|---|---|---|---|---|---|
| 1 | named reg refused | T3 rung=named | LS2 conn | anon retry once | uri_register_named_retries_anon |
| 2 | anon reg refused | T3 anon or 10 s | LS2 conn | handoff register-refused | uri_register_anon_hands_off |
| 3 | window fails | T4 rv≠1 | window | handoff window-unconfirmed | uri_window_placement_hands_off |
| 4 | setWindowId late | T5 code=104 | AVProxy | never send; unload+release | uri_no_late_set_window |
| 5 | load refused | T5 code=104/N | pipeline | unload; 104 releases; handoff | uri_load_refused_hands_off |
| 6 | load denied | T5 code=denied | rung | close rung; anon retry | uri_load_denied_retries_anon |
| 7 | load deadline 15 s | no T5 in 15 s | pipeline | handoff load-timeout | uri_load_timeout_ignores_late |
| 8 | subscribe blind | T12 stage=subscribe | events | order; else handoff | uri_subscribe_once_or_handoff |
| 9 | audioInfo missing | no T6 by deadline | track map | handoff service-error | uri_audio_info_deadline |
| 10 | count differs | T6 count-mismatch | map | handoff map-count-mismatch | uri_map_count_mismatch |
| 11 | dup descriptor | T6 ambiguous dup= | audio | handoff map-ambiguous | uri_map_ambiguous_duplicate |
| 12 | no descriptor match | T6 no-match | audio track | handoff map-no-match | uri_map_no_match |
| 13 | select refused 200 | T7 refused code=200 | audio track | handoff select-refused | uri_select_refused |
| 14 | ack differs | T8 mismatch | audio track | handoff audio-mismatch | uri_audio_mismatch_hands_off |
| 15 | select unconfirmed | no T8 by deadline | session | handoff select-refused | uri_select_unconfirmed |
| 16 | switch in seek | T7 before seekDone | pos epoch | queue until seekDone | uri_select_queued_in_seek |
| 17 | playing unsolicited | T10 unsolicited | session truth | handoff; never success | uri_play_unsolicited |
| 18 | play unconfirmed 10 s | no T10 ok in 10 s | session | handoff play-timeout | uri_play_timeout |
| 19 | seekDone not ours | T11 got≠target or 30 s | position | handoff seek-timeout | uri_seek_attribution |
| 20 | back jump/old epoch | D16 rewind; reject | SHARED clock | clamp; re-anchor | uri_clock_epoch_guards |
| 21 | unload unconfirmed | T14 linger | window | quarantine; no destroy | uri_release_before_destroy |
| 22 | subtitle refused | T9 code=http404 | subtitle | handoff subtitle-unobtainable | uri_subtitle_refused |
| 23 | EOS, dur=0 | no duration | reporter/ended | duration from sourceInfo | uri_ended_needs_duration |
| 24 | all green, AVR silent | no negative line | receiver | expect; never claim | uri_expectation_not_claim |
| 25 | transport | no reply / 401 | position | handoff network/auth-expired | uri_transport_hands_off_once |

## Three rules that make the worst cases impossible

### R1. One handoff, by linear token

The permission to hand off is a value that is consumed, never a boolean: `Option<HandoffToken>` in
the coordinator, taken by the one transition that uses it. After `handed off (…)` the URI engine is
unreachable for that item, the feed never hands back, and a failure of the feed is a feed failure.
Double audio and URI↔feed bouncing are therefore unrepresentable, not merely avoided. Pinned by row
25 (`uri_transport_hands_off_once`).

### R2. The clock is epoch-tagged, and a stale epoch cannot publish

Every position sample carries the epoch of the session and seek it belongs to.
`publish_confirmed(epoch, ns)` rejects a sample whose epoch is not current, so a `currentTime`
delivered after the release cannot write `SHARED` or be reported to Jellyfin. The displayed
position may interpolate; the confirmed position never does. Pinned by row 20
(`uri_clock_epoch_guards`).

### R3. Release is a total order, and the feed waits for it

`unload` → fence (no further events) → release confirmed or quarantined → destroy the exported
window → only then may the feed present its first frame. Destroying the window while the pipeline
still holds it is a double-free; presenting the feed first is two video planes. If the release is
not confirmed, the window is quarantined, never reused. Pinned by row 21
(`uri_release_before_destroy`).

## Three additions to the plan

### A1. The session MUST be a sum type with an exhaustive teardown

`enum Session { Feed(Engine), Uri(UriSession) }` MUST be the only state, with no `kind` flag and no
`uri_tried` beside it. `teardown` MUST call `UriSession::stop()` before every early return;
`if !live { return }` MUST NOT skip the unload. BACK and a dead engine MUST leave no window, no
pipeline and no audio behind. See row 21.

### A2. Every wait MUST have a deadline, and every deadline MUST end in a terminal

No state may wait without a deadline, and no deadline may end in silence: its outcome MUST be a
terminal line (T13 or T14) within the R5 budget (≤12 s perceived, registration ladder included). A
spinner that becomes silence is a defect of the same severity as a crash. See rows 2, 7, 9, 15, 18
and 19.

### A3. Every derived identity MUST be verified before it is used

A `mediaId` MUST come only from the load reply that carries it; a service track index MUST be used
only after `audioInfo`/`trackSelected` agrees on codec, channels and language; a seek landing MUST
come only from a `seekDone` uniquely attributable to our seek; a duration MUST come from
`sourceInfo`, never from `currentTime`. An unverified identity is a failure, never a default. See
rows 14, 19 and 23.

## Test names

Alphabetical, as a checklist; every name below is one of the table's 25 pins.

- `uri_audio_info_deadline`
- `uri_audio_mismatch_hands_off`
- `uri_clock_epoch_guards`
- `uri_ended_needs_duration`
- `uri_expectation_not_claim`
- `uri_load_denied_retries_anon`
- `uri_load_refused_hands_off`
- `uri_load_timeout_ignores_late`
- `uri_map_ambiguous_duplicate`
- `uri_map_count_mismatch`
- `uri_map_no_match`
- `uri_no_late_set_window`
- `uri_play_timeout`
- `uri_play_unsolicited`
- `uri_register_anon_hands_off`
- `uri_register_named_retries_anon`
- `uri_release_before_destroy`
- `uri_seek_attribution`
- `uri_select_queued_in_seek`
- `uri_select_refused`
- `uri_select_unconfirmed`
- `uri_subscribe_once_or_handoff`
- `uri_subtitle_refused`
- `uri_transport_hands_off_once`
- `uri_window_placement_hands_off`

## Open

1. **`subscribe` denied on the anonymous rung.** It is unknown whether an anonymous client may
   subscribe at all, or only `notifyForeground` works. If it may not, the ladder's second rung is a
   myth and every named refusal is already a handoff. Closes on the device: read
   `uri#N: register ok rung=anon` followed by either `uri#N: service-error code=… stage=subscribe`
   or the first T2/T7 lines.
2. **Track change during a seek.** It is unknown whether `selectTrack` while `Seeking` invalidates
   the pending `seekDone`, is ignored, or lands the seek on the new track's timeline. Closes on the
   device with S5 and S7 in one run: compare `uri#N: control seek done target=… got=… discarded=…`
   with the preceding `uri#N: select sent kind=audio index=…` and the following
   `uri#N: audio confirmed …`. If the seek is never attributed after the select, the queue rule
   (row 16) is mandatory; if it is, the epoch must carry the track generation too.
3. **What `released ok` actually means.** It is unknown whether the unload reply means the pipeline
   has let the plane go, or only that the request was accepted (linger). Closes on the device with
   two loads in one process: read T14 `released ok ms=…`, then the next T4
   `window placed … rv=…`; `rv=0` after `released ok` proves the release is a lie and quarantine is
   required (row 21).
4. **Is `seekDone` unique when two seeks queue?** Closes on the device by repeating S7 twice
   quickly and counting `discarded=`: one `seekDone` carrying two targets shows up as a `got=` for
   the first target while the second is still pending.
5. **Does `audioInfo.track` update synchronously after `selectTrack`?** Closes on the device by
   reading T7 `select sent` immediately followed by T8 `audio confirmed … via=audioinfo`: if the
   `audioInfo` that follows still names the old track, verification must wait for the next event,
   not the first one.
6. **Is `currentTime` emitted while buffering?** Closes on the device by comparing D17
   `progress pos=…` gaps against the `buffering` events; if samples continue, the clock must freeze
   on `buffering`, not interpolate.
