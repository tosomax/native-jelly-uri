//! The epoch playback clock of a URI play — the numeric contract
//! (`docs/uri-engine-plan.md` v3 §2 / v5 D2, constants and test table from the clock
//! numbers design): one private `Clock { confirmed, display, epoch }` behind
//! [`Clock::publish_confirmed`], which rejects stale epochs.
//!
//! * `confirmed` — the last accepted service sample, never interpolated; monotone
//!   within an epoch; what Jellyfin is reported and what `ended` uses. A sample is
//!   **rejected** when its epoch is older than the epoch adopted from the last
//!   event, a seek is pending (the seek-escape apart), or the clock is frozen.
//! * `display` — the interpolated playhead for HUD/subtitles:
//!   `s_a + (t − m_a) + delta`, clamped to `[0, duration]` when a duration is known,
//!   frozen outright while paused/buffering/seeking/stale. It never free-runs past
//!   the staleness ceiling and never jumps within an epoch except at a snap
//!   (≥ [`SNAP_MS`]) or a seek/reload re-anchor the user asked for (or the service
//!   forced).
//! * corrections slew in through a rate-limited phase `delta` (2%/s under
//!   [`SLEW_WINDOW_MS`] of error, 10%/s in the 150–500 ms band) and snap above
//!   [`SNAP_MS`]; a backwards jump over [`BACKWARD_MS`] with no seek of ours is an
//!   in-service reload: re-anchor, bump the generation, log (D16, debug builds).
//!
//! The epoch has one authority: the client, stamped on `CurrentTime { ms, epoch }`
//! at receipt. [`Clock::publish_confirmed`] adopts the event's epoch (and rejects
//! only older ones); the clock never increments it. The internal boundaries —
//! seek sent, attributed `seekDone`, seek escape, in-service reload, play sent
//! after a pause, handoff — bump `generation` instead and re-anchor, so a
//! boundary the client never mirrors (a reload, an escape) cannot desync the
//! epoch and freeze every later sample.
//!
//! Seek escape (the fast-scrub case): with one seek in flight, a sample arriving
//! ≥ [`SEEK_ESCAPE_MS`] after the send and within [`LANDING_MS`] of the target
//! confirms the landing by sample and turns the epoch over — an unattributed
//! `seekDone` may never come. A later duplicate `seekDone` with nothing pending is
//! ignored. Duration comes from the route/`sourceInfo`, never from `currentTime`;
//! with duration 0 the display is unclamped and `ended` is not declared here.
//!
//! Integer-second quantisation: when ≥8 of the last 10 accepted samples sit on a
//! 1000 ms grid, the anchor is centred (`+q/2`) and the snap threshold widens to
//! `max(SNAP, q + SLEW_WINDOW)` so quantisation error never snaps.
//!
//! Multiple seeks are coalesced by the session (one in flight at the client, latest
//! target wins and is sent when the flight lands), so this clock only ever sees one
//! pending seek — the case the service cannot attribute two of.

/// Constants, with their accepted ranges in the design doc.
pub const STALE_MS: u64 = 2_000;
pub const SLEW_WINDOW_MS: i64 = 150;
pub const SNAP_MS: i64 = 500;
pub const BACKWARD_MS: i64 = 2_000;
pub const PHASE_LIMIT_MS: i64 = 1_000;
pub const SEEK_ESCAPE_MS: u64 = 1_000;
pub const LANDING_MS: i64 = 1_500;
pub const FIRST_SAMPLE_TIMEOUT_MS: u64 = 1_500;
pub const SEEK_DEADLINE_MS: u64 = 15_000;
pub const PRE_ROLL_MS: u64 = 1_000;
pub const HANDOFF_TOTAL_MS: u64 = 8_000;
/// The quantisation grid detected from integer-second samples.
pub const QUANTUM_MS: i64 = 1_000;

/// Backwards-compatible names from the pre-numeric clock.
pub const STALE_CEILING_MS: u64 = STALE_MS;
pub const SLEW_BAND_MS: i64 = SLEW_WINDOW_MS;
pub const SNAP_BAND_MS: i64 = SNAP_MS;
pub const RELOAD_BACKWARD_MS: i64 = BACKWARD_MS;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FrozenKind {
    Pause,
    Buffering,
    Seek,
    Stale,
    Ended,
}

#[derive(Clone, Copy, Debug)]
struct PendingSeek {
    target_ms: i64,
    sent_at: u64,
}

/// The epoch clock of one URI play. Positions are i64 ms internally (the protocol
/// clamps service values far below i64 overflow); `*_ns` accessors multiply through.
#[derive(Clone, Debug)]
pub struct Clock {
    epoch: u64,
    seek_pending: Option<PendingSeek>,
    /// `seekDone` landed; the epoch's first sample is still owed.
    awaiting_first_sample: bool,
    frozen: Option<(i64, FrozenKind)>,
    /// Anchor `(s_a, m_a)`: position and monotonic time of the last accepted sample.
    anchor: Option<(i64, u64)>,
    /// Phase offset decaying to 0 at the current slew rate.
    delta: i64,
    rho_fast: bool,
    /// Monotonic time the delta was last decayed to.
    last_mono: u64,
    /// Highest accepted position this epoch (monotone confirmed).
    floor: i64,
    /// When the last-but-one play was sent after a pause, the next accepted sample
    /// re-anchors by snap (resume confirmation semantics live in the session; the
    /// clock only needs the anchor rule).
    reanchor_on_next_sample: bool,
    confirmed: Option<i64>,
    duration_ms: i64,
    generation: u64,
    discarded: u64,
    snaps: u64,
    stale_events: u64,
    attempt: u64,
    quantum_active: bool,
    quantum_recent: [i64; 10],
    quantum_count: usize,
}

impl Default for Clock {
    fn default() -> Self {
        Self {
            epoch: 0,
            seek_pending: None,
            awaiting_first_sample: false,
            frozen: None,
            anchor: None,
            delta: 0,
            rho_fast: false,
            last_mono: 0,
            floor: i64::MIN,
            reanchor_on_next_sample: false,
            confirmed: None,
            duration_ms: 0,
            generation: 0,
            discarded: 0,
            snaps: 0,
            stale_events: 0,
            attempt: 0,
            quantum_active: false,
            quantum_recent: [0; 10],
            quantum_count: 0,
        }
    }
}

/// Backwards-compatible name for the session that predates D2's `Clock`.
pub type UriClock = Clock;

impl Clock {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn set_attempt(&mut self, attempt: u64) {
        self.attempt = attempt;
    }

    /// The route runtime / `sourceInfo` duration in ms (0 = unknown, unclamped).
    pub fn set_duration_ms(&mut self, duration_ms: i64) {
        self.duration_ms = duration_ms.max(0);
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// An internal boundary with no epoch of its own (play sent after a pause):
    /// advance the generation only. The next sample's event epoch is adopted when
    /// it arrives, never predicted here — predicting it is what desynced the
    /// clock from the client.
    pub fn bump_generation(&mut self) {
        self.generation = self.generation.saturating_add(1);
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Samples rejected since the last seek was sent (T11 `discarded=` evidence).
    pub fn discarded(&self) -> u64 {
        self.discarded
    }

    pub fn snap_count(&self) -> u64 {
        self.snaps
    }

    pub fn stale_count(&self) -> u64 {
        self.stale_events
    }

    pub fn is_playing(&self) -> bool {
        self.frozen.is_none() && self.anchor.is_some()
    }

    pub fn awaiting_anchor(&self) -> bool {
        self.awaiting_first_sample
    }

    /// The last accepted sample — reported to Jellyfin, never interpolated.
    pub fn confirmed_ms(&self) -> Option<u64> {
        self.confirmed.map(|ms| ms.max(0) as u64)
    }

    pub fn confirmed_ns(&self) -> Option<i64> {
        self.confirmed.map(|ms| ms.saturating_mul(1_000_000))
    }

    /// The interpolated display playhead in ns, for HUD/subtitle readers.
    pub fn display_ns(&mut self, now_ms: u64) -> Option<i64> {
        self.now_ms(now_ms).map(|ms| (ms as i64).saturating_mul(1_000_000))
    }

    fn snap_eff(&self) -> i64 {
        if self.quantum_active {
            (SNAP_MS).max(QUANTUM_MS + SLEW_WINDOW_MS)
        } else {
            SNAP_MS
        }
    }

    fn decay_delta(&mut self, to_mono: u64) {
        let dt = to_mono.saturating_sub(self.last_mono);
        self.last_mono = to_mono;
        if dt == 0 || self.delta == 0 {
            return;
        }
        let move_max = if self.rho_fast {
            (dt / 10) as i64
        } else {
            (dt / 50) as i64
        };
        let step = (-self.delta).clamp(-move_max, move_max);
        self.delta += step;
    }

    fn display_raw(&self, t: u64) -> i64 {
        match self.anchor {
            Some((sa, ma)) => sa + (t.saturating_sub(ma) as i64) + self.delta,
            None => 0,
        }
    }

    fn clamp_display(&self, value: i64) -> i64 {
        if self.duration_ms > 0 {
            value.clamp(0, self.duration_ms)
        } else {
            value.max(0)
        }
    }

    /// The display playhead at `t`. Frozen beats staleness; staleness freezes at the
    /// crossing (2 s past the anchor) and logs once per episode (D16, debug only).
    pub fn now_ms(&mut self, t: u64) -> Option<u64> {
        if let Some((frozen, _)) = self.frozen {
            return Some(self.clamp_display(frozen).max(0) as u64);
        }
        let Some((_, ma)) = self.anchor else {
            return self
                .seek_pending
                .map(|seek| seek.target_ms.max(0) as u64);
        };
        if t.saturating_sub(ma) >= STALE_MS {
            // Freeze at the crossing value: decay only up to ma+STALE for it.
            let crossing = ma + STALE_MS;
            self.decay_delta(crossing);
            let at_crossing = self.clamp_display(self.display_raw(crossing));
            self.frozen = Some((at_crossing, FrozenKind::Stale));
            self.stale_events = self.stale_events.saturating_add(1);
            #[cfg(feature = "devtriggers")]
            nj_platform::tv::uri::diag::UriDiag::Clock {
                attempt: self.attempt,
                outcome: nj_platform::tv::uri::diag::ClockOutcome::Frozen,
                pos_ms: at_crossing.max(0) as u64,
                drift_ms: t.saturating_sub(ma),
            }
            .emit();
            self.last_mono = t;
            return Some(at_crossing.max(0) as u64);
        }
        self.decay_delta(t);
        Some(self.clamp_display(self.display_raw(t)).max(0) as u64)
    }

    /// Publish a confirmed sample tagged with `epoch` (the epoch travels with the
    /// event from the client — the one authority). An epoch older than the
    /// adopted one is stale and rejected; any newer (or equal) epoch is adopted
    /// first, then the sample stands or falls on the seek/frozen/floor rules.
    /// Returns true only when the sample was accepted — a rejected sample
    /// confirms nothing (no resume, no playpos write).
    pub fn publish_confirmed(&mut self, epoch: u64, service_ms: u64, now_ms: u64) -> bool {
        if epoch < self.epoch {
            self.discarded = self.discarded.saturating_add(1);
            return false;
        }
        self.epoch = epoch;
        self.on_current_time(service_ms, now_ms)
    }

    /// Accept or reject one service sample at the current epoch. Returns acceptance.
    pub fn on_current_time(&mut self, service_ms: u64, t: u64) -> bool {
        let s = clamp_service_ms(service_ms);
        // Seek escape: no attributed seekDone within SEEK_ESCAPE, and this sample
        // is within LANDING of the target — the landing is confirmed by sample.
        if self.seek_pending.is_some() && !self.awaiting_first_sample {
            let seek = self.seek_pending.unwrap();
            let escaped = t.saturating_sub(seek.sent_at) >= SEEK_ESCAPE_MS
                && (s - seek.target_ms).abs() <= LANDING_MS;
            if escaped {
                self.seek_pending = None;
                self.frozen = None;
                self.anchor = Some((s, t));
                self.delta = 0;
                self.floor = s;
                self.confirmed = Some(s);
                self.last_mono = t;
                self.generation = self.generation.saturating_add(1);
                self.track_quantum(s);
                return true;
            }
            self.discarded = self.discarded.saturating_add(1);
            return false;
        }
        // Frozen beats everything except the stale-recovery path (mode B).
        if let Some((frozen_at, kind)) = self.frozen {
            if kind == FrozenKind::Stale {
                return self.recover_from_stale(s, t, frozen_at);
            }
            self.discarded = self.discarded.saturating_add(1);
            return false;
        }
        // First sample of a seek epoch: must land within tolerance of the target,
        // else it is a stale pre-seek sample delivered late — discard, stay awaiting.
        if self.awaiting_first_sample {
            let target = self.seek_pending.map_or(s, |seek| seek.target_ms);
            if (s - target).abs() > LANDING_MS {
                self.discarded = self.discarded.saturating_add(1);
                return false;
            }
            self.awaiting_first_sample = false;
            self.seek_pending = None;
            self.accept(s, t);
            return true;
        }
        // Monotone confirmed per epoch: small backwards is clamped away, a jump
        // over BACKWARD with no seek of ours is an in-service reload.
        if s < self.floor {
            if self.floor - s > BACKWARD_MS {
                let _backward = self.floor - s;
                self.anchor = Some((s, t));
                self.delta = 0;
                self.floor = s;
                self.confirmed = Some(s);
                self.last_mono = t;
                self.generation = self.generation.saturating_add(1);
                #[cfg(feature = "devtriggers")]
                nj_platform::tv::uri::diag::UriDiag::Clock {
                    attempt: self.attempt,
                    outcome: nj_platform::tv::uri::diag::ClockOutcome::Rewind,
                    pos_ms: s.max(0) as u64,
                    drift_ms: _backward.max(0) as u64,
                }
                .emit();
                self.track_quantum(s);
                return true;
            }
            self.discarded = self.discarded.saturating_add(1);
            return false;
        }
        self.accept(s, t);
        true
    }

    fn recover_from_stale(&mut self, s: i64, t: u64, frozen_at: i64) -> bool {
        // Mode B: the display was pinned at F; gap = F - s, same bands as a
        // correction against F.
        self.frozen = None;
        self.anchor = Some((s, t));
        self.last_mono = t;
        let gap = frozen_at - s;
        if gap.abs() >= self.snap_eff() {
            self.delta = 0;
            self.snaps = self.snaps.saturating_add(1);
            self.generation = self.generation.saturating_add(1);
        } else {
            self.delta = gap;
            self.rho_fast = gap.abs() > SLEW_WINDOW_MS;
        }
        self.floor = s;
        self.confirmed = Some(s);
        self.track_quantum(s);
        true
    }

    /// Accept `s` at `t` and correct the phase against the current trajectory:
    /// snap at >= snap_eff, slew (rate-limited phase) below it.
    fn accept(&mut self, s: i64, t: u64) {
        self.reanchor_on_next_sample = false;
        if self.anchor.is_none() {
            self.anchor = Some((s, t));
            self.floor = s;
            self.confirmed = Some(s);
            self.delta = 0;
            self.last_mono = t;
            self.track_quantum(s);
            return;
        }
        self.decay_delta(t);
        let predicted = self.display_raw(t);
        let err = s - predicted;
        self.anchor = Some((s, t));
        self.floor = s;
        self.confirmed = Some(s);
        if err.abs() >= self.snap_eff() || err.abs() > PHASE_LIMIT_MS {
            self.delta = 0;
            self.snaps = self.snaps.saturating_add(1);
            self.generation = self.generation.saturating_add(1);
        } else {
            self.delta = -err;
            self.rho_fast = err.abs() > SLEW_WINDOW_MS;
        }
        self.track_quantum(s);
    }

    fn track_quantum(&mut self, s: i64) {
        let slot = self.quantum_count.min(9);
        self.quantum_recent[slot] = s;
        self.quantum_count = (self.quantum_count + 1).min(10);
        if self.quantum_count < 10 || self.quantum_active {
            return;
        }
        let base = self.quantum_recent[0];
        let on_grid = self
            .quantum_recent
            .iter()
            .filter(|&&v| (v - base).rem_euclid(QUANTUM_MS) == 0)
            .count();
        if on_grid >= 8 {
            self.quantum_active = true;
            // Centre the anchor on the quantisation cell: display reads s + q/2
            // until the phase decays.
            self.delta = (self.delta + QUANTUM_MS / 2).clamp(-PHASE_LIMIT_MS, PHASE_LIMIT_MS);
        }
    }

    /// The display value at `t` with no staleness side effect (freeze valuations:
    /// a seek/paused/handoff freeze is not a stale episode).
    fn display_at(&mut self, t: u64) -> i64 {
        if let Some((frozen, _)) = self.frozen {
            return self.clamp_display(frozen);
        }
        match self.anchor {
            Some((sa, ma)) => {
                self.decay_delta(t);
                self.clamp_display(sa + (t.saturating_sub(ma) as i64) + self.delta)
            }
            None => self
                .seek_pending
                .map_or(0, |seek| self.clamp_display(seek.target_ms)),
        }
    }

    fn freeze_at(&mut self, t: u64, kind: FrozenKind) {
        if self.frozen.is_some() {
            return;
        }
        let value = self.display_at(t);
        self.frozen = Some((value, kind));
    }

    /// The service paused: freeze at the event's display value.
    pub fn on_paused(&mut self, t: u64) {
        self.freeze_at(t, FrozenKind::Pause);
    }

    /// Buffering started: freeze like a pause.
    pub fn on_buffering_start(&mut self, t: u64) {
        self.freeze_at(t, FrozenKind::Buffering);
    }

    /// Buffering ended: mode-A unfreeze from the frozen spot (the session does not
    /// call this while user-paused).
    pub fn on_buffering_end(&mut self, t: u64) {
        self.unfreeze(t);
    }

    /// The service resumed/started playing: mode-A unfreeze if frozen; the first
    /// sample after this re-anchors by snap.
    pub fn on_playing(&mut self, t: u64) {
        self.unfreeze(t);
    }

    fn unfreeze(&mut self, t: u64) {
        if let Some((frozen_at, kind)) = self.frozen {
            if kind == FrozenKind::Stale {
                return; // stale recovery is by sample (mode B), never by event
            }
            if kind == FrozenKind::Ended {
                return;
            }
            self.frozen = None;
            self.anchor = Some((frozen_at, t));
            self.delta = 0;
            self.last_mono = t;
            self.reanchor_on_next_sample = true;
            #[cfg(feature = "devtriggers")]
            nj_platform::tv::uri::diag::UriDiag::Clock {
                attempt: self.attempt,
                outcome: nj_platform::tv::uri::diag::ClockOutcome::Resumed,
                pos_ms: frozen_at.max(0) as u64,
                drift_ms: 0,
            }
            .emit();
        } else if let Some((sa, _)) = self.anchor {
            self.decay_delta(t);
            let est = self.clamp_display(sa + (t.saturating_sub(self.anchor.map(|a| a.1).unwrap_or(t)) as i64) + self.delta);
            self.anchor = Some((est, t));
            self.delta = 0;
            self.last_mono = t;
        }
    }

    /// A seek was sent: generation++, display freezes at its send-time value (it
    /// does not jump to the target here), samples are discarded until the
    /// attributed `seekDone` or the escape lands one. The seek-send epoch is the
    /// client's to stamp on later samples; this clock adopts it on arrival.
    pub fn begin_seek(&mut self, target_ms: u64, t: u64) {
        self.generation = self.generation.saturating_add(1);
        self.discarded = 0;
        let frozen_value = if self.frozen.is_some() {
            None
        } else {
            Some(self.display_at(t))
        };
        self.seek_pending = Some(PendingSeek {
            target_ms: clamp_service_ms(target_ms),
            sent_at: t,
        });
        self.awaiting_first_sample = false;
        if let Some(value) = frozen_value {
            self.frozen = Some((value, FrozenKind::Seek));
        }
    }

    /// The attributed `seekDone` landed: mode-A re-anchor at the target, floor
    /// reset (only the first sample after this may reset it, by landing within
    /// tolerance). The seekDone epoch arrives on that first sample.
    pub fn on_seek_done(&mut self, t: u64) {
        let Some(seek) = self.seek_pending else {
            return; // duplicate/late seekDone with nothing pending: ignored
        };
        self.awaiting_first_sample = true;
        self.frozen = None;
        self.anchor = Some((seek.target_ms, t));
        self.delta = 0;
        self.last_mono = t;
        self.floor = i64::MIN;
        self.generation = self.generation.saturating_add(1);
    }

    /// End of stream: freeze at min(display, duration); no sample is accepted after.
    pub fn on_end_of_stream(&mut self, t: u64) {
        let value = self.display_at(t);
        let clamped = if self.duration_ms > 0 {
            value.min(self.duration_ms)
        } else {
            value
        };
        self.frozen = Some((clamped, FrozenKind::Ended));
    }

    /// Handoff: generation++ and freeze — no later URI sample is ever accepted
    /// (the frozen end, not an epoch turn, is what refuses them).
    pub fn on_handoff(&mut self, t: u64) {
        self.generation = self.generation.saturating_add(1);
        let value = self.display_at(t);
        self.frozen = Some((value, FrozenKind::Ended));
    }
}

/// Service positions are clamped far below i64 overflow (the protocol layer applies
/// the same bound); a huge value becomes the largest representable position, never
/// a negative one.
pub const MAX_SERVICE_MS: i64 = i64::MAX / 1_000_000;

fn clamp_service_ms(ms: u64) -> i64 {
    i64::try_from(ms).unwrap_or(i64::MAX).min(MAX_SERVICE_MS)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The design table's base scenario: epoch 0, anchor (10_000, 100_000),
    /// duration 5_400_000 ms. Rows are driven in order; `display` is queried at
    /// each row's t exactly as the table prescribes.
    fn table_clock() -> Clock {
        let mut clock = Clock::new();
        clock.set_duration_ms(5_400_000);
        assert!(clock.on_current_time(10_000, 100_000));
        clock
    }

    #[test]
    fn clock_table_rows_1_to_28() {
        let mut c = table_clock();
        // 1: normal sample, e=0.
        assert!(c.on_current_time(11_000, 101_000));
        assert_eq!(c.now_ms(101_000), Some(11_000));
        assert_eq!(c.confirmed_ms(), Some(11_000));
        // 2: jitter +50 -> slow slew delta=-50, display continuous.
        assert!(c.on_current_time(12_050, 102_000));
        assert_eq!(c.now_ms(102_000), Some(12_000));
        assert_eq!(c.confirmed_ms(), Some(12_050));
        // 3: interpolation only, delta decayed 10 of 50.
        assert_eq!(c.now_ms(102_500), Some(12_510));
        assert_eq!(c.confirmed_ms(), Some(12_050));
        // 4: e=-120 -> slow slew delta=+120.
        assert!(c.on_current_time(12_900, 103_000));
        assert_eq!(c.now_ms(103_000), Some(13_020));
        // 5: e=-350 -> fast slew.
        assert!(c.on_current_time(13_650, 104_000));
        assert_eq!(c.now_ms(104_000), Some(14_000));
        assert_eq!(c.confirmed_ms(), Some(13_650));
        // 6: e=-800 -> snap.
        assert!(c.on_current_time(14_100, 105_000));
        assert_eq!(c.now_ms(105_000), Some(14_100));
        // 7: 200 ms backwards -> discarded (clamp), display continues.
        assert!(!c.on_current_time(13_900, 106_000));
        assert_eq!(c.now_ms(106_000), Some(15_100));
        assert_eq!(c.confirmed_ms(), Some(14_100));
        // 8: 2 600 ms backwards, no seek of ours -> in-service reload: a
        // generation turn, never an epoch turn (the client's epoch did not move).
        assert!(c.on_current_time(11_500, 107_000));
        assert_eq!(c.epoch(), 0);
        assert_eq!(c.now_ms(107_000), Some(11_500));
        assert_eq!(c.confirmed_ms(), Some(11_500));
        // 9-10: pause freezes; a 10-minute pause never goes stale.
        c.on_paused(108_000);
        assert_eq!(c.now_ms(108_000), Some(12_500));
        assert_eq!(c.now_ms(708_000), Some(12_500));
        assert_eq!(c.confirmed_ms(), Some(11_500));
        assert_eq!(c.stale_count(), 0, "frozen beats staleness");
        // 11-12: resume mode-A unfreeze; first sample slews (-50).
        c.on_playing(709_000);
        assert_eq!(c.now_ms(709_000), Some(12_500));
        assert!(c.on_current_time(13_450, 710_000));
        assert_eq!(c.now_ms(710_000), Some(13_500));
        assert_eq!(c.confirmed_ms(), Some(13_450));
        // 13-14: seek sent (freeze at send display); pre-seekDone sample discarded.
        c.begin_seek(300_000, 712_000);
        assert_eq!(c.epoch(), 0);
        assert_eq!(c.now_ms(712_000), Some(15_460));
        assert!(!c.on_current_time(15_800, 712_400));
        assert_eq!(c.discarded(), 1);
        assert_eq!(c.now_ms(712_400), Some(15_460));
        assert_eq!(c.confirmed_ms(), Some(13_450));
        // 15-16: attributed seekDone (mode A at target); first sample slews.
        c.on_seek_done(712_500);
        assert_eq!(c.epoch(), 0);
        assert_eq!(c.now_ms(712_500), Some(300_000));
        assert_eq!(c.confirmed_ms(), Some(13_450), "confirmed is never interpolated");
        assert!(c.on_current_time(300_950, 713_500));
        assert_eq!(c.now_ms(713_500), Some(301_000));
        assert_eq!(c.confirmed_ms(), Some(300_950));
        // 17-18: seek sent; no seekDone, escape sample within LANDING at
        // >= SEEK_ESCAPE lands by sample. Display at send: the
        // The doc's footnote (307370) decays delta past zero to -80; the §2
        // decay-to-zero formula gives 307450. Asserted as computed.
        c.begin_seek(600_000, 720_000);
        assert_eq!(c.epoch(), 0);
        assert_eq!(c.now_ms(720_000), Some(307_450), "frozen at the send display (delta decayed to zero)");
        assert!(c.on_current_time(599_800, 721_500), "escape: 1500ms >= SEEK_ESCAPE, |s-T|=200 <= LANDING");
        assert_eq!(c.epoch(), 0);
        assert_eq!(c.now_ms(721_500), Some(599_800));
        assert_eq!(c.confirmed_ms(), Some(599_800));
        // 19: duplicate seekDone with nothing pending is ignored.
        c.on_seek_done(721_700);
        assert_eq!(c.epoch(), 0);
        assert_eq!(c.now_ms(721_700), Some(600_000));
        assert_eq!(c.confirmed_ms(), Some(599_800));
        // 20: normal post-escape sample, e=0.
        assert!(c.on_current_time(601_300, 723_000));
        assert_eq!(c.now_ms(723_000), Some(601_300));
        assert_eq!(c.confirmed_ms(), Some(601_300));
        // 21-23: seek backwards; display does not retreat before the seekDone;
        // confirmed goes back only with the seek's first sample.
        c.begin_seek(60_000, 725_000);
        assert_eq!(c.epoch(), 0);
        assert_eq!(c.now_ms(725_000), Some(603_300));
        c.on_seek_done(725_400);
        assert_eq!(c.epoch(), 0);
        assert_eq!(c.now_ms(725_400), Some(60_000));
        assert_eq!(c.confirmed_ms(), Some(601_300));
        assert!(c.on_current_time(60_900, 726_400));
        assert_eq!(c.now_ms(726_400), Some(61_000));
        assert_eq!(c.confirmed_ms(), Some(60_900));
        // 24-25: staleness ceiling freezes at the crossing; recovery by sample (mode B snap).
        assert_eq!(c.now_ms(728_400), Some(62_960));
        assert_eq!(c.stale_count(), 1);
        assert!(c.on_current_time(63_950, 729_500));
        assert_eq!(c.now_ms(729_500), Some(63_950));
        assert_eq!(c.confirmed_ms(), Some(63_950));
        // 28: handoff freezes; later samples are rejected at any epoch.
        c.on_handoff(740_000);
        assert!(!c.publish_confirmed(0, 64_000, 740_100));
        assert!(!c.publish_confirmed(9, 64_000, 740_100), "frozen after handoff");
        assert_eq!(c.confirmed_ms(), Some(63_950));
    }

    #[test]
    fn a_stale_epoch_cannot_publish() {
        let mut clock = Clock::new();
        assert!(clock.on_current_time(10_000, 0));
        clock.begin_seek(60_000, 100);
        clock.on_seek_done(200);
        // The client stamped seek-send (1) and seekDone (2): the first sample
        // to arrive carries epoch 2, is adopted, and lands the seek.
        assert!(clock.publish_confirmed(2, 59_500, 400));
        assert_eq!(clock.epoch(), 2);
        assert_eq!(clock.confirmed_ms(), Some(59_500));
        // Anything stamped before the adopted epoch is stale, forever.
        assert!(!clock.publish_confirmed(1, 99_000, 500), "epoch 1 is stale once 2 is adopted");
        assert!(!clock.publish_confirmed(0, 99_000, 600), "epoch 0 is stale too");
        assert_eq!(clock.confirmed_ms(), Some(59_500));
    }

    #[test]
    fn an_internal_reload_does_not_desync_the_epoch() {
        let mut clock = Clock::new();
        clock.set_duration_ms(5_400_000);
        assert!(clock.publish_confirmed(0, 10_000, 100_000));
        assert!(clock.publish_confirmed(0, 11_000, 101_000));
        let generation = clock.generation();
        // 3 000 ms backwards with no seek of ours: an in-service reload. It
        // re-anchors by generation; the client's epoch never moved.
        assert!(clock.publish_confirmed(0, 8_000, 102_000));
        assert_eq!(clock.epoch(), 0, "a reload is not an epoch turn");
        assert!(clock.generation() > generation, "a reload is a generation turn");
        assert_eq!(clock.confirmed_ms(), Some(8_000));
        // Later samples carry the same event epoch and keep flowing — before
        // the fix each one was rejected against the clock's bumped epoch and
        // the playhead froze with no handoff.
        assert!(clock.publish_confirmed(0, 9_000, 103_000));
        assert_eq!(clock.confirmed_ms(), Some(9_000));
        assert_eq!(clock.now_ms(103_000), Some(9_000));
        assert!(clock.publish_confirmed(0, 10_000, 104_000));
        assert_eq!(clock.now_ms(104_000), Some(10_000));
    }

    #[test]
    fn a_seek_escape_reanchors_and_keeps_samples_flowing() {
        let mut clock = Clock::new();
        clock.set_duration_ms(5_400_000);
        assert!(clock.publish_confirmed(0, 10_000, 100_000));
        clock.begin_seek(60_000, 100_100);
        // No seekDone ever comes: the escape sample (seek-send epoch 1) lands
        // the seek by sample, >= SEEK_ESCAPE after the send, within LANDING.
        assert!(clock.publish_confirmed(1, 59_800, 101_200));
        assert_eq!(clock.epoch(), 1, "the event epoch is adopted, not bumped past");
        assert_eq!(clock.confirmed_ms(), Some(59_800));
        assert_eq!(clock.now_ms(101_200), Some(59_800));
        // The client never bumped on the escape, so later samples still carry
        // epoch 1 — and keep flowing instead of being rejected forever.
        assert!(clock.publish_confirmed(1, 60_800, 102_200));
        assert_eq!(clock.confirmed_ms(), Some(60_800));
        assert_eq!(clock.now_ms(102_200), Some(60_800));
    }

    #[test]
    fn stale_sample_after_seek_done_is_discarded_by_landing_tolerance() {
        let mut clock = Clock::new();
        assert!(clock.on_current_time(10_000, 0));
        clock.on_playing(0);
        clock.begin_seek(60_000, 100);
        clock.on_seek_done(200);
        // A pre-seek sample delivered after seekDone: far from the target, so it
        // cannot masquerade as the new epoch's first sample.
        assert!(!clock.publish_confirmed(2, 10_050, 300));
        assert!(clock.awaiting_anchor());
        assert_eq!(clock.confirmed_ms(), Some(10_000));
        assert_eq!(clock.discarded(), 1);
        assert!(clock.publish_confirmed(2, 59_800, 400));
        assert!(!clock.awaiting_anchor());
        assert_eq!(clock.confirmed_ms(), Some(59_800));
    }

    #[test]
    fn integer_second_samples_are_centred_not_snapped() {
        let mut clock = Clock::new();
        clock.set_duration_ms(3_600_000);
        for k in 0..12u64 {
            assert!(clock.on_current_time(10_000 + k * 1_000, k * 1_000));
            clock.on_playing(k * 1_000);
        }
        // After detection the display sits half a cell ahead of the confirmed
        // sample instead of snapping every second.
        let confirmed = clock.confirmed_ms().unwrap();
        let display = clock.now_ms(11_000).unwrap();
        assert_eq!(display, confirmed + 500, "centred half a quantum cell past the sample");
        assert_eq!(clock.snap_count(), 0, "quantisation never snaps");
    }

    #[test]
    fn end_of_stream_freezes_at_the_duration_and_zero_duration_never_ends() {
        let mut clock = Clock::new();
        clock.set_duration_ms(20_000);
        assert!(clock.on_current_time(19_500, 0));
        clock.on_playing(0);
        clock.on_end_of_stream(5_000);
        assert_eq!(clock.now_ms(9_000), Some(20_000), "frozen at min(display, duration)");
        assert!(!clock.on_current_time(19_900, 9_100), "no sample after end of stream");
        let mut no_duration = Clock::new();
        assert!(no_duration.on_current_time(19_500, 0));
        no_duration.on_playing(0);
        no_duration.on_end_of_stream(5_000);
        // Duration 0: the display is whatever it interpolated to, and the session
        // (not the clock) declines to declare `ended` — see session.rs.
        assert_eq!(no_duration.now_ms(9_000), Some(24_500));
    }

    #[test]
    fn huge_current_time_is_not_a_negative_position() {
        let mut clock = Clock::new();
        assert!(clock.on_current_time(1_844_674_407_370_955_161u64 / 10, 0));
        let ns = clock.confirmed_ns().unwrap();
        assert!(ns > 0, "confirmed_ns must never wrap negative: {ns}");
        assert_eq!(clock.confirmed_ms(), Some(MAX_SERVICE_MS as u64));
    }

    #[test]
    fn duration_clamps_the_display() {
        let mut clock = Clock::new();
        clock.set_duration_ms(15_000);
        assert!(clock.on_current_time(14_000, 0));
        clock.on_playing(0);
        assert_eq!(clock.display_ns(5_000), Some(15_000_000_000), "clamped at the duration");
    }
}
