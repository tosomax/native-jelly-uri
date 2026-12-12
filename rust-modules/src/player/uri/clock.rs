//! The playback clock of a URI play, in epochs (plan v3).
//!
//! The service sends `currentTime` about once a second and nothing while paused. Two
//! readings of that stream are kept apart, because they answer to different readers:
//!
//! * [`UriClock::confirmed_ms`] — the last sample the service actually sent (and this
//!   clock accepted). This is what is reported to Jellyfin: never an interpolation.
//! * [`UriClock::now_ms`] — the interpolated playhead for the subtitle renderer:
//!   `last_ms + (mono − t)` from the anchor, monotonic within an epoch.
//!
//! The epoch rules (all measured service behaviour, plan v3):
//!
//! * interpolation is capped: past [`STALE_CEILING_MS`] without a fresh sample it
//!   freezes at the cap and logs once — it never free-runs away from the service;
//! * a new sample is slewed in (correction capped at ±2% of the time since the last
//!   sample) below 150 ms of error, half-stepped in the 150–500 ms band, and snapped
//!   to above 500 ms;
//! * pause freezes at the `paused` event; the first `currentTime` after a resume
//!   re-anchors (snap), whatever the interpolation believed;
//! * a seek opens a new epoch: every sample received before the attributed `seekDone`
//!   is discarded, and the monotonic floor is reset only by the first sample after it;
//! * a backwards jump over 2 s with no seek of ours is a reload inside the service:
//!   re-anchor and log it.
//!
//! Duration never comes from this clock: it is the route's runtime / `sourceInfo`, set
//! by the caller. Pure apart from the event-log lines the stale/reload rules require;
//! every entry point takes the caller's monotonic `now_ms`.

/// Staleness ceiling: interpolation runs at most this far past the last sample.
pub const STALE_CEILING_MS: u64 = 2_000;
/// Errors at or below this are slewed in, never snapped.
pub const SLEW_BAND_MS: i64 = 150;
/// Errors above this snap to the sample.
pub const SNAP_BAND_MS: i64 = 500;
/// A backwards jump beyond this without a seek of ours is an in-service reload.
pub const RELOAD_BACKWARD_MS: i64 = 2_000;

/// The epoch-based playback clock of one URI play.
#[derive(Clone, Debug, Default)]
pub struct UriClock {
    /// Interpolation anchor `(pos_ms, mono_ms)` the running estimate extrapolates from.
    anchor: Option<(u64, u64)>,
    /// Monotonic time of the last accepted sample (the slew cap's basis).
    last_sample_at: Option<u64>,
    /// The last accepted service sample — what Jellyfin is told.
    confirmed: Option<u64>,
    /// The frozen playhead while paused or buffering.
    frozen: Option<u64>,
    playing: bool,
    /// A seek was sent and its epoch has not been re-anchored yet: the target is
    /// reported, and until the attributed `seekDone` every sample is discarded.
    seek_pending: Option<u64>,
    /// `seekDone` landed; the next sample opens the new epoch (and resets the floor).
    awaiting_first_sample: bool,
    /// The first sample after a resume/buffering-end re-anchors by snap.
    reanchor_on_next_sample: bool,
    /// A stale episode was already logged (log once per episode).
    stale_logged: bool,
    /// High-water mark of the reported interpolation within this epoch.
    floor: u64,
    /// Bumped whenever the anchor moves discontinuously (snap, seek epoch, resume
    /// re-anchor), so a cue frame rendered against the old anchor is invalidated.
    generation: u64,
    epoch: u64,
}

impl UriClock {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// The last confirmed service sample. This — not the interpolation — is what is
    /// reported to Jellyfin.
    pub fn confirmed_ms(&self) -> Option<u64> {
        self.confirmed
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Bumped on every discontinuous anchor move (snap, seek epoch, resume re-anchor).
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn is_playing(&self) -> bool {
        self.playing
    }

    /// True between the attributed `seekDone` and the first sample of the new epoch.
    pub fn awaiting_anchor(&self) -> bool {
        self.awaiting_first_sample
    }

    /// The interpolated playhead at `now_ms`: monotone within the epoch, frozen at the
    /// staleness ceiling, frozen outright while paused/buffering, and the seek target
    /// while a seek is in flight (the renderer holds on the target, as a feed seek does).
    pub fn now_ms(&mut self, now_ms: u64) -> Option<u64> {
        if let Some(target) = self.seek_pending {
            return Some(target);
        }
        if let Some(frozen) = self.frozen {
            return Some(frozen);
        }
        let (pos, at) = self.anchor?;
        let elapsed = now_ms.saturating_sub(at);
        if self.playing && elapsed > STALE_CEILING_MS && !self.stale_logged {
            self.stale_logged = true;
            nj_base::eventlog::log("uri: clock stale (no currentTime for over 2s); playhead frozen");
        }
        let estimate = if self.playing {
            pos.saturating_add(elapsed.min(STALE_CEILING_MS))
        } else {
            pos
        };
        self.floor = self.floor.max(estimate);
        Some(self.floor)
    }

    fn estimate_at(&self, now_ms: u64) -> u64 {
        match self.anchor {
            Some((pos, at)) if self.playing => {
                pos.saturating_add(now_ms.saturating_sub(at).min(STALE_CEILING_MS))
            }
            Some((pos, _)) => pos,
            None => 0,
        }
    }

    /// A service sample. Accepted samples update [`confirmed_ms`](Self::confirmed_ms)
    /// always; the anchor follows by slew / half-step / snap as above.
    pub fn on_current_time(&mut self, service_ms: u64, now_ms: u64) {
        if self.seek_pending.is_some() && !self.awaiting_first_sample {
            return; // pre-seekDone sample of the old epoch: discarded
        }
        if self.frozen.is_some() && !self.awaiting_first_sample && !self.reanchor_on_next_sample {
            return; // nothing is trusted while paused/buffering
        }
        self.stale_logged = false;
        let first_of_epoch = self.awaiting_first_sample;
        let reanchor = self.reanchor_on_next_sample || first_of_epoch;
        self.confirmed = Some(service_ms);
        match self.anchor {
            None => {
                self.anchor = Some((service_ms, now_ms));
                self.floor = service_ms;
            }
            Some(_) if reanchor => {
                self.anchor = Some((service_ms, now_ms));
                self.floor = service_ms;
                self.generation = self.generation.saturating_add(1);
            }
            Some(_) => {
                let predicted = self.estimate_at(now_ms);
                let err = i128::from(service_ms) - i128::from(predicted);
                if err < -(RELOAD_BACKWARD_MS as i128) {
                    nj_base::eventlog::log(
                        "uri: clock re-anchored (service reload: position moved backwards)",
                    );
                    self.anchor = Some((service_ms, now_ms));
                    self.floor = service_ms;
                    self.generation = self.generation.saturating_add(1);
                } else if err.abs() > i128::from(SNAP_BAND_MS) {
                    self.anchor = Some((service_ms, now_ms));
                    self.floor = self.floor.max(service_ms);
                    self.generation = self.generation.saturating_add(1);
                } else if err.abs() > i128::from(SLEW_BAND_MS) {
                    // Half-step, and rebase the anchor to `(stepped, now)` so the
                    // staleness ceiling always measures from the latest sample.
                    let stepped = (i128::from(predicted) + err / 2).max(0) as u64;
                    self.anchor = Some((stepped, now_ms));
                } else {
                    let since_sample = self.last_sample_at.map_or(0, |t| now_ms.saturating_sub(t));
                    let cap = ((since_sample / 50).max(1)) as i128;
                    let correction = err.clamp(-cap, cap);
                    let stepped = (i128::from(predicted) + correction).max(0) as u64;
                    self.anchor = Some((stepped, now_ms));
                }
            }
        }
        self.last_sample_at = Some(now_ms);
        if first_of_epoch {
            self.awaiting_first_sample = false;
            self.seek_pending = None;
        }
        self.reanchor_on_next_sample = false;
    }

    /// The service started or resumed. After a freeze the anchor is rebased to the
    /// frozen spot now, and the first `currentTime` after this re-anchors by snap.
    pub fn on_playing(&mut self, now_ms: u64) {
        if let Some(frozen) = self.frozen.take() {
            self.anchor = Some((frozen, now_ms));
            self.floor = frozen;
            self.reanchor_on_next_sample = true;
        } else if self.anchor.is_some() {
            let position = self.estimate_at(now_ms);
            self.anchor = Some((position, now_ms));
        }
        self.playing = true;
        self.stale_logged = false;
    }

    /// The service paused: freeze at the interpolated position.
    pub fn on_paused(&mut self, now_ms: u64) {
        if self.frozen.is_none() {
            self.frozen = self.now_ms(now_ms);
        }
        self.playing = false;
    }

    /// Buffering started: freeze like a pause (the playhead must not run away from a
    /// stalling pipeline).
    pub fn on_buffering_start(&mut self, now_ms: u64) {
        self.on_paused(now_ms);
    }

    /// Buffering ended: resume interpolation from the frozen spot; the next sample
    /// re-anchors.
    pub fn on_buffering_end(&mut self, now_ms: u64) {
        if self.frozen.is_some() {
            self.on_playing(now_ms);
        }
    }

    /// A seek was sent: open the pending epoch. Until the attributed `seekDone`, every
    /// sample is discarded and the target is reported.
    pub fn begin_seek(&mut self, target_ms: u64) {
        self.seek_pending = Some(target_ms);
        self.awaiting_first_sample = false;
        self.frozen = None;
    }

    /// The attributed `seekDone` landed: the epoch turns over here. The floor is reset
    /// only by the first sample after this point.
    pub fn on_seek_done(&mut self) {
        if self.seek_pending.is_some() {
            self.awaiting_first_sample = true;
            self.epoch = self.epoch.saturating_add(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn playing_at(pos: u64, mono: u64) -> UriClock {
        let mut clock = UriClock::new();
        clock.on_current_time(pos, mono);
        clock.on_playing(mono);
        clock
    }

    #[test]
    fn confirmed_is_the_last_sample_while_now_interpolates() {
        let mut clock = playing_at(10_000, 1_000);
        assert_eq!(clock.confirmed_ms(), Some(10_000));
        assert_eq!(clock.now_ms(2_500), Some(11_500));
        assert_eq!(
            clock.confirmed_ms(),
            Some(10_000),
            "Jellyfin hears the sample, never the interpolation"
        );
        clock.on_current_time(11_600, 2_600);
        assert_eq!(clock.confirmed_ms(), Some(11_600));
        // err = 11600 - 11600 predicted(at 2600: 10000+1600) = 0: anchor unchanged.
        assert_eq!(clock.now_ms(3_600), Some(12_600));
    }

    #[test]
    fn interpolation_freezes_at_the_staleness_ceiling() {
        let mut clock = playing_at(10_000, 0);
        assert_eq!(clock.now_ms(1_500), Some(11_500));
        assert_eq!(clock.now_ms(9_000), Some(12_000), "capped 2 s past the sample, never free-run");
        assert_eq!(clock.now_ms(60_000), Some(12_000));
        clock.on_current_time(19_000, 60_000);
        assert_eq!(clock.now_ms(60_500), Some(19_500), "a fresh sample thaws the clock (snap)");
    }

    #[test]
    fn small_error_slews_and_large_error_snaps() {
        // Slew: sample 100 ms ahead of prediction at 1 s cadence -> correction capped
        // at 2% of 1000 ms = 20 ms, so the anchor moves 20, not 100.
        let mut clock = playing_at(10_000, 0);
        clock.on_current_time(11_100, 1_000);
        assert_eq!(clock.confirmed_ms(), Some(11_100));
        assert_eq!(
            clock.now_ms(1_000),
            Some(11_020),
            "slew: 10000 + 1000 elapsed + 20 correction, not a 100 ms jump"
        );
        // Snap: sample 5 s ahead -> anchor jumps to the sample.
        let mut clock = playing_at(10_000, 0);
        clock.on_current_time(16_000, 1_000);
        assert_eq!(clock.now_ms(1_000), Some(16_000));
        assert!(clock.generation() > 0, "a snap invalidates rendered frames");
    }

    #[test]
    fn samples_before_seek_done_are_discarded_and_the_floor_resets_after() {
        let mut clock = playing_at(10_000, 0);
        clock.begin_seek(60_000);
        assert_eq!(clock.now_ms(100), Some(60_000), "the seek target is reported in flight");
        clock.on_current_time(10_100, 100);
        assert_eq!(clock.confirmed_ms(), Some(10_000), "pre-seekDone sample discarded");
        clock.on_seek_done();
        assert_eq!(clock.epoch(), 1);
        assert!(clock.awaiting_anchor());
        clock.on_current_time(59_500, 300);
        assert_eq!(clock.confirmed_ms(), Some(59_500));
        assert!(!clock.awaiting_anchor());
        assert_eq!(clock.now_ms(1_300), Some(60_500), "the new epoch interpolates from its sample");
    }

    #[test]
    fn freeze_on_pause_and_reanchor_on_first_sample_after_resume() {
        let mut clock = playing_at(40_000, 0);
        clock.on_paused(5_000);
        assert_eq!(clock.now_ms(9_000), Some(42_000), "frozen 2 s past the sample (ceiling), then held");
        clock.on_current_time(99_000, 9_500);
        assert_eq!(clock.confirmed_ms(), Some(40_000), "nothing confirmed while paused");
        clock.on_playing(10_000);
        assert_eq!(clock.now_ms(11_000), Some(43_000), "interpolating from the frozen spot");
        clock.on_current_time(44_000, 10_800);
        assert_eq!(clock.confirmed_ms(), Some(44_000));
        assert_eq!(clock.now_ms(11_800), Some(45_000), "snapped to the first post-resume sample");
    }

    #[test]
    fn anomalous_backwards_jump_reanchors_as_an_in_service_reload() {
        let mut clock = playing_at(100_000, 0);
        clock.on_current_time(101_000, 1_000);
        clock.on_current_time(50_000, 2_000);
        assert_eq!(clock.confirmed_ms(), Some(50_000));
        assert_eq!(clock.now_ms(2_500), Some(50_500), "floor reset with the reload");
    }

    #[test]
    fn buffering_freezes_and_the_next_sample_reanchors() {
        let mut clock = playing_at(10_000, 0);
        clock.on_buffering_start(1_000);
        assert_eq!(clock.now_ms(5_000), Some(11_000));
        clock.on_buffering_end(5_000);
        clock.on_current_time(13_000, 5_400);
        assert_eq!(clock.now_ms(6_400), Some(14_000));
    }

    #[test]
    fn seek_done_without_a_seek_is_ignored() {
        let mut clock = UriClock::new();
        clock.on_seek_done();
        assert_eq!(clock.epoch(), 0);
        assert_eq!(clock.now_ms(0), None);
    }
}
