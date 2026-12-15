//! player::pump — the main-thread pump (was bufferfeed_pump). Runs each frame from
//! nj_run: the pending-seek handler, the ACB-bind state machine (Stage), and the
//! feed dispatch. All ACB/Starfish control calls happen here on the main thread.
use super::engine::{
    arm_live_clock_prime, drain_aq, feed_both_lanes, feed_sample, Engine, Source,
};
use super::shared::{HlsPauseCompletion, HlsPrimeKind, HlsSeekPause, Stage};
use super::{seek_mode, SeekMode, ACB_OK, SHARED, TX};
use nj_base::task::MainThread;
use std::os::raw::{c_char, c_long};
use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};
use std::time::Duration;

/// issue #74 D.1.4: the longest the `loadCompleted` arm will wait for `sf_load` to actually
/// return before giving up and publishing `load_failed`. Kodi's own precedent
/// (`MediaPipelineWebOS.cpp:795-801`) is a 1s `wait_for` then `PLAYER_ABORT`; this budget is
/// deliberately far larger because a real `Load` on the dev set measures in the HUNDREDS OF
/// MILLISECONDS for a cold pipeline (investigation.md §A.0's own citation), and the point of this
/// timeout is to catch a genuine hang — the k5lp `DirectVoInit` block investigation.md §B
/// describes — not to interrupt an ordinary slow one. It exists so a Load that never returns
/// becomes a failure read-out instead of a permanent Connecting spinner.
pub(crate) const NATIVE_LOAD_BUDGET: Duration = Duration::from_secs(20);

/// The issued→return gate shared by the constructor wait and the loadCompleted arm.
/// Ready objects retain the existing demux-failure precedence before this gate is evaluated.
fn native_load_gate_ready(epoch: u32) -> bool {
    if SHARED.native_load_returned(epoch) { return true; }
    // Log the deferral exactly once per session (a fast Load may never hit this arm at all,
    // in which case nothing here fires and the ordinary loadCompleted path below runs
    // immediately once the gate is already open).
    if SHARED
        .native_load_deferred_logged_epoch
        .swap(epoch, Relaxed)
        != epoch
    {
        super::log("native: loadCompleted while Load in flight — deferring");
    }
    // D.1.4: bound the wait. A Load that never returns (the k5lp DirectVoInit hang,
    // investigation.md §B) must not leave the player in Connecting forever — past the
    // budget, publish the same signal an outright Load refusal sets, so the EXISTING
    // failure/rollback arm above (this function, near the top) raises the failure read-out
    // on the next tick instead of a permanent spinner.
    match SHARED.native_load_elapsed(epoch) {
        Some(elapsed) if elapsed >= NATIVE_LOAD_BUDGET => {
            super::log(&format!(
                "native: Load did not return within {}s — publishing load_failed",
                NATIVE_LOAD_BUDGET.as_secs()
            ));
            SHARED.load_failed.store(true, Release);
            SHARED.load_timed_out.store(true, Release);
            super::report::note_load_gate_for(
                crate::route::playback_trace_generation(),
                super::report::LoadElapsedClass::from_ms(elapsed.as_millis() as i64),
            );
        }
        Some(_) => {}
        // `native_load_elapsed` shares its precondition with `native_load_returned` — both
        // require the epoch to still own `NativeSessionPhase::Active`. A synchronous
        // UnloadCompleted callback (firmware type=23) for this epoch flips the phase to
        // `Unloaded` *without* this arm ever having seen `Returned`, which would otherwise
        // make the budget above unreachable at exactly the moment the gate can never open
        // again — the permanent Connecting spinner D.1.4 exists to rule out. Treat losing
        // `Active` while still deferred as a fired timeout rather than silently disabling it.
        None => {
            super::log(
                "native: Load epoch left Active while loadCompleted was still deferred — \
                 publishing load_failed",
            );
            SHARED.load_failed.store(true, Release);
            SHARED.load_timed_out.store(true, Release);
            // The epoch left Active before this arm ever saw an elapsed reading, so the exact
            // in-flight time is unknown — bucket it as the budget's own ceiling, which is the
            // honest floor for "still deferred when Active was lost".
            super::report::note_load_gate_for(
                crate::route::playback_trace_generation(),
                super::report::LoadElapsedClass::Over20s,
            );
        }
    }
    false
}

/// Publish the one value the HUD renders from. Pure derivation off signals the workers already
/// maintain — no new cross-thread plumbing, and it runs on every path out of `pump` (including
/// the early returns) so the state can never go stale behind a spinner that never resolves.
pub(crate) fn set_state(s: super::shared::PlaybackState) {
    SHARED.pb_state.store(s as u8, Relaxed);
}

/// How many seek requests this pump seek MERGED — i.e. requests that arrived while an earlier
/// seek was still resolving and so never got a seek of their own. Reset as it's read, so each
/// logged seek reports only the requests it consumed.
///
/// The count is what makes coalescing observable. `seek_to_ns` only ever holds the newest target,
/// so a burst of six taps and a single tap leave identical state behind; and the burst is applied
/// by whichever of two paths wins a race with the stuck-watchdog, which log different lines.
/// Counting either line therefore measures PMS latency, not merging — `coalesced=` measures
/// merging directly, and both paths report it.
/// Whether a direct-play seek in `mode` is a full fresh `Load` (`engine::reload_at`) rather than an
/// in-place one. Only `Reload` is: `Segment` and `NativeSeek` (LG's public `Seek`, issue #568) both
/// seek in place.
pub(super) fn seek_reloads(mode: SeekMode) -> bool {
    mode == SeekMode::Reload
}

fn take_coalesced() -> u32 {
    TX.seek_reqs.swap(0, Relaxed).saturating_sub(1)
}

fn prime_before_play(rebase_pending: bool, segmented_hls: bool) -> bool {
    rebase_pending || segmented_hls
}

/// Playable HLS reserve in the same content-time coordinates as the demux controller. The main
/// thread needs this read for the exact depleted-buffer fallback and for rebuffer diagnostics;
/// ordinary ABR decisions remain on the worker.
fn hls_buffered_ms() -> Option<i64> {
    let video = SHARED.hls_video_tail_ns.load(Acquire);
    if video < 0 {
        return None;
    }
    let audio = SHARED.hls_audio_tail_ns.load(Acquire);
    let tail = if audio >= 0 { video.min(audio) } else { video };
    let display_base = SHARED.disp_base.load(Relaxed).max(0);
    Some(
        tail.saturating_add(display_base)
            .saturating_sub(SHARED.playpos_ns.load(Relaxed).max(0))
            .max(0)
            / 1_000_000,
    )
}

/// The measured period of LG's native position callback, in milliseconds.
///
/// **Measured, not chosen.** The pipeline emits `PF_EVENT_TYPE_FRAMEREADY` at 5 Hz and the
/// device heartbeat reads `vtick=5 vgap=201ms` — unvarying across codec, raster and container,
/// on clean and on visibly stuttering playback alike (`player::sf_on_event`, measured
/// 2026-08-21). 201 is that measurement rather than the nominal 200.
const NATIVE_POSITION_PERIOD_MS: u32 = 201;

/// How many consecutive silent periods make the presentation clock physically STOPPED rather
/// than merely late.
///
/// Five, so the shortest silence this reports is 1005 ms. That is far outside anything
/// scheduling jitter can produce against a cadence measured to the millisecond, and it costs the
/// viewer about a second before a stalled stream can be acted on — against the 82 s a completing
/// fetch cost on the device (`pipe_abr_down_collapse`, 2026-09-02).
const NATIVE_CLOCK_SILENT_PERIODS: u32 = 5;

/// The silence that means the native clock has stopped: [`NATIVE_CLOCK_SILENT_PERIODS`] periods
/// of [`NATIVE_POSITION_PERIOD_MS`].
const NATIVE_CLOCK_STOPPED_MS: u32 = NATIVE_POSITION_PERIOD_MS * NATIVE_CLOCK_SILENT_PERIODS;

/// When the silence observation was last restarted, in [`super::vclock_ms`] milliseconds.
///
/// Every state that legitimately stops the native clock — user Pause, an internal rebuffer hold,
/// a stage below `Playing`, a route no stall hold applies to (`stall_hold_applies`) — restarts it, because otherwise a
/// viewer who paused for a minute would resume straight into an internal hold. Main-thread only;
/// an atomic merely to avoid a `static mut`.
static CLOCK_WATCH_SINCE_MS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Everything that stops the clock on purpose restarts the silence observation with it.
fn restart_native_clock_watch() {
    CLOCK_WATCH_SINCE_MS.store(super::vclock_ms(), Relaxed);
}

/// Milliseconds since the native position callback last fired, or `None` if this seek/session
/// epoch has not seen one at all.
///
/// `dg_vpres_at` is zeroed wherever `frames` is — session reset and the post-seek re-count in
/// this file — so a seek starts with no observation rather than with a gap the size of the seek.
/// The [`CLOCK_WATCH_SINCE_MS`] floor does the same for the deliberate holds, which do not clear
/// the stamp.
fn native_clock_silence_ms() -> Option<u32> {
    let last_tick = SHARED.dg_vpres_at.load(Relaxed);
    if last_tick == 0 {
        return None;
    }
    let since = last_tick.max(CLOCK_WATCH_SINCE_MS.load(Relaxed));
    Some(super::vclock_ms().saturating_sub(since))
}

/// **The terminal reserve boundary as a PHYSICAL fact rather than an arithmetic one.**
///
/// `hls_buffered_ms` is content-time bookkeeping: the demuxed tail minus the playhead. It reaches
/// exactly zero only if the playhead reaches the tail, and on this pipeline it does not. The last
/// fed access units cannot be presented until the ones behind them arrive, so when acquisition
/// stops the position callback stops with the playhead parked a few hundred milliseconds short,
/// and that remnant then never moves again. Device-measured 2026-09-02
/// (`pipe_abr_down_collapse`): the callback went silent at `pos=29s` with the demuxed tail at
/// ~29.96 s and stayed silent for 77 s, so neither `buffered_ms == Some(0)` here nor the worker's
/// `spent >= reserve_ms_at_start` in [`crate::ff`]'s `StallGuard` could ever be reached, and a
/// 20000 kbps object ran to completion on a 500 kbps link before any rung could be decided.
///
/// The clock's own silence is the observation both of those were standing in for. If the clock
/// had been running through it, it would have presented `silence_ms` of media and said so five
/// times a second; a reserve no larger than the silence has therefore already been outlasted, and
/// `B = 0` is true within the only resolution the arithmetic can offer.
///
/// **The inequality is one-sided on purpose.** A large surviving reserve is not a starvation
/// boundary, so a stream holding 5.6 s whose callback is 1.2 s late keeps playing and only a
/// reserve the stopped clock has already outlasted counts. An unknowable reserve (`None`, the
/// audio lane silent after an open or a seek) holds nothing, exactly as it arms no `StallGuard`.
/// User Pause never reaches here — [`maybe_begin_hls_rebuffer`] returns before this on
/// `TX.paused` and restarts the observation — and an internal hold cannot re-arm, because the
/// hold sets `prime_play`, which returns at the same place.
fn native_clock_stopped(silence_ms: Option<u32>, buffered_ms: Option<i64>) -> bool {
    let (Some(silence_ms), Some(buffered_ms)) = (silence_ms, buffered_ms) else {
        return false;
    };
    silence_ms >= NATIVE_CLOCK_STOPPED_MS && buffered_ms <= i64::from(silence_ms)
}

fn should_begin_hls_rebuffer(
    requested: bool,
    _trial_reserve_ms: i64,
    _runtime_runway_ms: i64,
    buffered_ms: Option<i64>,
    native_clock_stopped: bool,
) -> bool {
    // `runtime_runway_ms` is a boundary requirement: it says how much reserve must be present
    // when a clock starts, not how much of the same acquisition remains at every later pump tick.
    // Comparing a decreasing mid-fetch B with the original full R makes a sustainable stream
    // pause shortly before virtually every segment lands. The reserve retained by a bounded
    // candidate is a boundary balance too: `exploration_budget_ms` gives the transaction only
    // B-max(R,D), and its deadline is the actuator that enforces that spend. Treating R as a live
    // main-thread stop arm duplicates the deadline and, on the device, latched seconds of stopped
    // playback after 136 ms of harmless measurement/clock skew (B=5167, R=5303).
    //
    // Only the in-flight response, which can see its current byte progress, may request an early
    // hold. Actual B=0 remains the coefficient-free terminal condition when no response byte has
    // arrived. Keep the boundary arguments in this pure function so the regression exercises the
    // exact values the pump samples and so the diagnostic line below can continue publishing them.
    // `native_clock_stopped` is the same coefficient-free `B = 0` observation, taken from the
    // pipeline's own cadence instead of from content-time arithmetic that cannot reach zero. See
    // its doc comment for why the arithmetic form is not merely imprecise here but unreachable.
    requested || buffered_ms == Some(0) || native_clock_stopped
}

fn rebuffer_request_is_current(
    requested: bool,
    requested_tail_ns: i64,
    current_tail_ns: i64,
) -> bool {
    requested && (requested_tail_ns < 0 || current_tail_ns <= requested_tail_ns)
}

/// Stop the INTERNAL A/V clock at a physical reserve boundary while leaving demux and feeding
/// alive. This is intentionally not `TX.paused`: the viewer did not pause, and the whole point is
/// to keep acquiring until `try_prime` sees enough measured runway to resume smoothly.
/// **Which streams a stall may hold the clock for.** Segmented HLS, as it always was, and — since
/// issue #63 — a Direct Play (or other progressive) stream fed through the two AU queues, until the
/// demuxer has pushed the file's last access unit: a clock that stops after EOF is the end of the
/// file, not a stall, and no hold could ever be refilled there.
///
/// Before #63 a progressive stream had no hold at all. When its video lane ran dry the pipeline
/// stopped on its own with nothing recording it, the viewer's Pause/Play then restarted it on a
/// prime that measured no runway, and the picture caught up by dropping frames while the sound
/// stayed offset until the item was restarted. A held clock restarts both lanes from the same
/// position through `try_prime`'s balanced prime (`engine::direct_rebuffer_ready`).
fn stall_hold_applies(segmented_hls: bool, stream_queues: bool, eos_pushed: bool) -> bool {
    segmented_hls || (stream_queues && !eos_pushed)
}

/// **A Direct Play hold needs a clock that has run.** `silence_ms` is `None` until the position
/// callback has fired once in this session or seek epoch, and until then the content-time reserve
/// reads zero only because nothing has been presented yet — not because a lane ran dry. Measured on
/// the C1 (webOS 6.5.3, 2026-12-13): every Direct Play start took a hold at
/// `buf=0ms silent=-1ms` and released it 301 ms later with 1.6 s in both lanes, so the fix for
/// #63 cost each start a third of a second and wrote a stall line that was never a stall.
/// Segmented HLS keeps its own arming, unchanged.
fn direct_hold_may_begin(segmented_hls: bool, silence_ms: Option<u32>) -> bool {
    segmented_hls || silence_ms.is_some()
}

fn maybe_begin_hls_rebuffer(ps: &crate::route::PlaybackSession, mt: &MainThread, eng: &mut Engine) {
    let segmented_hls = crate::route::is_segmented_hls(ps);
    if !stall_hold_applies(segmented_hls, eng.uses_stream_queues(), eng.eos_pushed)
        || eng.stage < Stage::Playing
        || eng.prime_play
        || TX.paused.load(Relaxed)
    {
        // Each of these legitimately stops the native clock, so none of them may be read later as
        // a stalled one: a viewer paused for a minute must resume into playback, not into an
        // instant internal hold, and the tick after this hold releases must start counting again.
        restart_native_clock_watch();
        return;
    }
    // Before anything is consumed below, so a request this tick cannot act on is kept for the next.
    if !direct_hold_may_begin(segmented_hls, native_clock_silence_ms()) {
        return;
    }
    // Consume atomically: a worker request racing this tick must either be the value returned here
    // or remain set for the next tick, never be erased by a later unconditional store.
    let requested = SHARED.hls_rebuffer_requested.swap(false, Acquire);
    let requested_tail_ns = SHARED.hls_rebuffer_request_tail_ns.load(Acquire);
    let current_tail_ns = SHARED.hls_video_tail_ns.load(Acquire);
    let requested = rebuffer_request_is_current(requested, requested_tail_ns, current_tail_ns);
    let trial_reserve_ms = SHARED.hls_trial_reserve_ms.load(Acquire);
    let runtime_runway_ms = SHARED.hls_prime_runway_ms.load(Acquire);
    let buffered_ms = hls_buffered_ms();
    let silence_ms = native_clock_silence_ms();
    let clock_stopped = native_clock_stopped(silence_ms, buffered_ms);
    // A silent clock that does NOT become a hold is the case this gate was blind to for 82 s on
    // the device; say why, once per silent second, so a device log can answer it.
    if silence_ms.is_some_and(|ms| ms >= NATIVE_CLOCK_STOPPED_MS) && !clock_stopped {
        static LAST_SILENT_LINE_MS: std::sync::atomic::AtomicU32 =
            std::sync::atomic::AtomicU32::new(0);
        let now = super::vclock_ms();
        if now.wrapping_sub(LAST_SILENT_LINE_MS.load(Relaxed)) >= 1_000 {
            LAST_SILENT_LINE_MS.store(now, Relaxed);
            super::log(&format!(
                "hls: clock silent={}ms buf={}ms vtail={} atail={} disp_base={} pos={} \
                 requested={} stage_playing=1",
                silence_ms.unwrap_or(0),
                buffered_ms.map_or(-1, |ms| ms),
                SHARED.hls_video_tail_ns.load(Acquire),
                SHARED.hls_audio_tail_ns.load(Acquire),
                SHARED.disp_base.load(Relaxed),
                SHARED.playpos_ns.load(Relaxed),
                requested,
            ));
        }
    }
    if !should_begin_hls_rebuffer(
        requested,
        trial_reserve_ms,
        runtime_runway_ms,
        buffered_ms,
        clock_stopped,
    ) {
        return;
    }
    let Some(pause_token) = SHARED.prepare_hls_rebuffer_pause() else {
        if requested {
            SHARED.hls_rebuffer_requested.store(true, Release);
        }
        super::log("hls: auto-rebuffer pause deferred by clock transition; will retry");
        return;
    };
    let paused = unsafe { super::sink().pause(mt) };
    match SHARED.complete_hls_rebuffer_pause(pause_token, paused != 0) {
        HlsPauseCompletion::Accepted => {}
        HlsPauseCompletion::Refused => {
            if requested {
                SHARED.hls_rebuffer_requested.store(true, Release);
            }
            super::log("hls: auto-rebuffer pause refused by Starfish; will retry");
            return;
        }
        HlsPauseCompletion::Stale => {
            if requested {
                SHARED.hls_rebuffer_requested.store(true, Release);
            }
            super::log("hls: auto-rebuffer pause result was stale; will retry");
            return;
        }
    }
    arm_live_clock_prime(eng);
    if !segmented_hls {
        // No segments will prove recovery: `try_prime` releases this hold on the lanes' own depth.
        eng.direct_rebuffer_since_ms = Some(super::vclock_ms());
        super::log(&format!(
            "direct: stall hold — clock paused to refill both lanes buf={}ms silent={}ms",
            buffered_ms.unwrap_or(-1),
            silence_ms.map_or(-1, i64::from),
        ));
        return;
    }
    eng.direct_rebuffer_since_ms = None;
    // The pause-local proof was armed before sf_pause, so a completed segment in the native-call
    // window is already part of this hold instead of being silently discarded.
    // `silent=` is the only field that separates the two ways this hold is reached: an exact
    // arithmetic zero, or a presentation clock that stopped with a remnant it will never spend.
    super::log(&format!(
        "hls: auto-rebuffer pause buf={}ms trial_reserve={}ms runway={}ms silent={}ms",
        buffered_ms.unwrap_or(-1),
        trial_reserve_ms,
        runtime_runway_ms,
        silence_ms.map_or(-1, i64::from),
    ));
}

/// Place the webOS 5+ exported window: source frame -> on-screen rect.
///
/// No-op on the ACB path. `src` is the frame being FED and `dst` where it lands, and the pair is
/// what expresses scaling — so a 4K direct play must not be described as 1080p, which passing the
/// authoring canvas for both would do. The coded size comes from the demuxer, the only thing that
/// knows it for certain; before it has published, the canvas is the least-wrong fallback and the
/// caller re-places once the real one arrives.
/// Where the plane shows, on the 1920x1080 canvas, and whether that is the whole screen: a Live TV
/// preview's window ([`super::preview::window`]), else all of it.
fn plane_rect() -> (i32, i32, i32, i32, bool) {
    match super::preview::window() {
        Some(w) => (w.x, w.y, w.w, w.h, false),
        None => (0, 0, 1920, 1080, true),
    }
}

fn place_exported(mt: &MainThread, eng: &mut super::engine::Engine) {
    if super::sink().window_mode() != super::VP_EXPORTED {
        return;
    }
    let (w, h) = SHARED.video_raster();
    let src = if w > 0 && h > 0 { (w, h) } else { (1920, 1080) };
    let (x, y, w, h, _) = plane_rect();
    let rv = unsafe { super::sink().place_window(mt, src.0, src.1, x, y, w, h) };
    eng.placed_src = src;
    // RECORD it, do not merely log it. These three fields had no writer anywhere in the tree, so
    // `dg_place_rv` sat at its `i32::MIN` "never called" sentinel for the life of the process and
    // the diagnostics read-out rendered `Placed: not placed` in DANGER bold on every webOS 5+ set
    // — a fabricated fault, on the one firmware family nobody here can test, pointing every reader
    // at the video plane. The dev TV takes the ACB path, so no amount of looking at it would have
    // caught this.
    SHARED.dg_place_rv.store(rv, Relaxed);
    SHARED.dg_placed_w.store(src.0, Relaxed);
    SHARED.dg_placed_h.store(src.1, Relaxed);
    super::log(&format!(
        "vplane: exported window placed src={}x{} rv={rv}",
        src.0, src.1
    ));
}

/// Mirror Engine-confined observations into `Shared` for diagnostics and handled-error context.
///
/// The read-out cannot reach the `Engine` itself: the draw runs inside a frame where the pump
/// holds the adapter's `&mut`, and it holds no `&mut PlayerAdapter` of its own (before phase 9 the
/// slot was a `static mut` handing out `&'static mut`, so the same call was possible and was
/// instant UB). This is the only bridge, it is one-way, and nothing in the playback state machine
/// may read these fields back.
///
/// The stage is a cheap scalar and is always published so an opted-in terminal report does not
/// depend on whether Stats for Nerds happened to be open. `aq_bytes` takes each queue's pthread
/// mutex, which is why the rest is sampled HERE, once per visible diagnostics tick, and never from
/// a draw.
/// Last `frames` we saw, so a CHANGE can be stamped. A decrease counts: `frames` is seek-scoped
/// and the pump zeroes it applying a seek, which is motion, not a freeze.
static LAST_FRAMES: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

fn publish_diag(eng: &Engine, now: u32) {
    SHARED.dg_stage.store(eng.stage as u8, Relaxed);
    // Nobody is looking: skip it. `aq_bytes` takes each queue's pthread mutex, and the read-out
    // samples at 2 Hz, so publishing at 60 Hz is 30x more often than anything can observe. Costs
    // no freshness — the loop order is pump → `Diagnostics::update` → `Diagnostics::draw`
    // (`app/run.rs`), so the frame the panel
    // is switched on has already republished.
    if !super::DIAG_READOUT_ON.load(Relaxed) {
        return;
    }
    let qv = eng.aq_video.as_ref().map_or(0, |q| {
        crate::aq::aq_bytes(&**q as *const _ as *mut _) as i64
    });
    let qa = eng.aq_audio.as_ref().map_or(0, |q| {
        crate::aq::aq_bytes(&**q as *const _ as *mut _) as i64
    });
    SHARED.dg_aq_video.store(qv, Relaxed);
    SHARED.dg_aq_audio.store(qa, Relaxed);
    SHARED.dg_fed_v_pts.store(eng.max_fed_video_pts, Relaxed);
    SHARED.dg_fed_a_pts.store(eng.max_fed_audio_pts, Relaxed);
    // Stamp when the frame count MOVES. The panel needs "how long has it been stuck" and a
    // photograph has no time axis; stamping here rather than in `app::diagnostics` is what makes the
    // clock measure the STALL rather than how long the panel has been open.
    let f = SHARED.frames.load(Relaxed);
    if LAST_FRAMES.swap(f, Relaxed) != f {
        SHARED.dg_frame_at.store(now, Relaxed);
    }
}

/// The failed half of the deferred Original recovery: put the old route back and say where to
/// resume it, in nanoseconds. `None` means there was no recovery in flight, and the caller's
/// failure means what it always did.
///
/// The three failure gates below all route through here rather than one of them, because the three
/// ways a source can refuse to open are not distinguishable from the outside and all three cost
/// the same thing: `demux_io_failed` is the transfer dying, `demux_failed` with no frames is the
/// open being rejected, and `load_failed` is the pipeline refusing the payload the source implied.
/// The device case was the first; a 404 or a codec the set will not take are the other two.
enum OriginalRollbackPreparation {
    NotPending,
    RebaseFailed,
    Prepared(crate::route::OriginalRollback),
}

fn prepare_failed_original_rollback(ps: &mut crate::route::PlaybackSession, status: i32) -> OriginalRollbackPreparation {
    let Some(rollback) = crate::route::rollback_original_recovery(ps) else {
        return OriginalRollbackPreparation::NotPending;
    };
    let secs = rollback.offset_ns / 1_000_000_000;
    if status >= 400 {
        super::note_original_failure(super::ABR_FAILURE_ORIGINAL_HTTP, status);
    } else {
        // HTTP 200 followed by demux/Load failure is meaningfully different from no response.
        super::note_original_failure(super::ABR_FAILURE_ORIGINAL_OPEN, status);
    }
    // The held rollback resource is still alive, but its old start URL begins at the boundary
    // where that worker was created. Register a fresh physical HLS session at the recovery
    // position before reloading it; reopening the saved URL pairs a new display base with old media
    // and makes the picture jump backwards while the clock claims it did not.
    if crate::route::transcode_seek(ps, secs).is_none() {
        super::log("abr: restored HLS encoder but could not rebase it to the recovery position");
        return OriginalRollbackPreparation::RebaseFailed;
    }
    super::report::note_delivery_requested_for(
        crate::route::playback_trace_generation(),
        super::report::DeliveryClass::Hls,
        super::report::QualityClass::Unknown,
        super::report::DeliveryReason::OriginalOpenRollback,
    );
    OriginalRollbackPreparation::Prepared(rollback)
}

fn recover_from_failed_original(ps: &mut crate::route::PlaybackSession) -> Option<crate::route::OriginalRollback> {
    // Capture before `reload_transcode` clears the engine-scoped HTTP mirror. This sticky pair is
    // the reason a successful HLS rollback can still explain on screen why Original was refused.
    let status = SHARED.dg_http_status.load(Relaxed);
    match prepare_failed_original_rollback(ps, status) {
        OriginalRollbackPreparation::Prepared(rollback) => Some(rollback),
        OriginalRollbackPreparation::NotPending | OriginalRollbackPreparation::RebaseFailed => None,
    }
}

/// Foreground can observe a synchronous construction failure before an Engine exists for
/// [`pump`] to inspect. Take the same typed Original -> restored-HLS edge used by asynchronous
/// open failures and return the exact replacement Load token to the foreground lifecycle.
pub(crate) enum ForegroundOriginalRecovery {
    NotOriginal,
    Tracking(crate::route::RouteStartAttempt),
    /// PMS preparation succeeded and the HLS candidate remains retryable, but native Engine
    /// construction failed before an asynchronous Load could be observed.
    RetryPrepared,
    /// Rollback consumed the Original snapshot but could not rebuild/rebase a truthful HLS route.
    Terminal,
}

pub(crate) fn recover_failed_foreground_original(ps: &mut crate::route::PlaybackSession, pa: &mut super::adapter::PlayerAdapter) -> ForegroundOriginalRecovery {
    // No HTTP request necessarily happened: do not inherit the previous Engine's sticky status.
    let rollback = match prepare_failed_original_rollback(ps, 0) {
        OriginalRollbackPreparation::NotPending => {
            return ForegroundOriginalRecovery::NotOriginal;
        }
        OriginalRollbackPreparation::RebaseFailed => {
            set_state(super::shared::PlaybackState::Error);
            return ForegroundOriginalRecovery::Terminal;
        }
        OriginalRollbackPreparation::Prepared(rollback) => rollback,
    };
    match super::engine::reload_transcode_tracked(ps, pa, rollback.offset_ns) {
        super::engine::BufferfeedStartOutcome::Launched(attempt) => {
            ForegroundOriginalRecovery::Tracking(attempt)
        }
        // A reload's teardown released synchronously, so nothing defers it; if one ever did, the
        // queued transaction is the same one the retry names.
        super::engine::BufferfeedStartOutcome::Failed | super::engine::BufferfeedStartOutcome::Deferred => {
            ForegroundOriginalRecovery::RetryPrepared
        }
        super::engine::BufferfeedStartOutcome::AlreadyRunning => {
            set_state(super::shared::PlaybackState::Error);
            ForegroundOriginalRecovery::Terminal
        }
    }
}

/// Which recovery owns a source/pipeline open failure. Pure so the ordering cannot regress while
/// the device-only reload calls remain outside host tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OpenFailureAction {
    /// HLS→Original had a live encoder held specifically for this outcome.
    RollbackPendingOriginal,
    /// Cold Auto Original never produced a frame; build the HLS contingency bootstrap retained.
    StartAutoHls,
    /// Manual Original, a post-frame interruption, or no viable route.
    Error,
}

fn open_failure_action(
    pending_original: bool,
    auto_original: bool,
    no_frames: bool,
) -> OpenFailureAction {
    if pending_original {
        OpenFailureAction::RollbackPendingOriginal
    } else if auto_original && no_frames {
        OpenFailureAction::StartAutoHls
    } else {
        OpenFailureAction::Error
    }
}

/// A preview is direct-play only. A failed original open must not become an HLS transcode, and
/// it must not land on the player error read-out. On the host seam with no clock sink, `sf_load`
/// returns 0 because there is no video path. That is not an admitted Starfish failure, so it
/// must not open the preview breaker.
fn finish_preview_open_failure(
    ps: &mut crate::route::PlaybackSession,
    pa: &mut super::adapter::PlayerAdapter,
) {
    // Already retired, and its Load has not returned yet: `preview::after_pump` finishes it.
    // The failure flag stays set until then, so this arm is reached every frame in between.
    if crate::player::preview::abandoning() {
        return;
    }
    let seam_absent = cfg!(feature = "hostsim") && !nj_base::devtrig::flag("clocksink");
    if seam_absent {
        crate::player::preview::note_admission_refused();
    } else {
        crate::player::preview::note_failed(601);
    }
    crate::player::preview::retire(ps, pa, "open failed");
}

/// Recover either kind of failed Original open and return the reload position in nanoseconds.
/// Pending HLS rollback has priority; a failed rollback is terminal rather than silently starting
/// a third transaction on route state whose encoder restore already failed.
fn recover_failed_source_route(ps: &mut crate::route::PlaybackSession) -> Option<crate::route::OriginalRollback> {
    let action = open_failure_action(
        crate::route::original_recovery_pending(),
        crate::route::auto_original_watch(ps).is_some(),
        SHARED.frames.load(Relaxed) == 0,
    );
    match action {
        OpenFailureAction::RollbackPendingOriginal => recover_from_failed_original(ps),
        OpenFailureAction::StartAutoHls => {
            let status = SHARED.dg_http_status.load(Relaxed);
            if status >= 400 {
                super::note_original_failure(super::ABR_FAILURE_ORIGINAL_HTTP, status);
            } else {
                super::note_original_failure(super::ABR_FAILURE_ORIGINAL_OPEN, status);
            }
            let secs = (SHARED.playpos_ns.load(Relaxed) / 1_000_000_000).max(0);
            crate::route::fallback_unopened_auto_to_hls(ps, secs)?;
            Some(crate::route::OriginalRollback::without_deferred(
                secs * 1_000_000_000,
            ))
        }
        OpenFailureAction::Error => None,
    }
}

/// **C3: offer a pre-picture failure to this request's audio recovery** (`route::open_recovery`),
/// the rung between a pending HLS->Original rollback and [`recover_failed_source_route`]'s Auto
/// HLS contingency (the machine passes while a rollback is pending, under Force and after a
/// picture). Records what the failure taught, then — when the machine asks — rebuilds the route
/// with the refused audio converted and reloads it at the position the viewer intends, a seek
/// pressed during the failed open included. The viewer's pause is the transport's and survives
/// the reload (`TX::reset_for_reload`). Returns the reload position in nanoseconds once the
/// conversion's route is installed ([`reload_refused_audio`] starts it); `None` leaves the failure
/// to the ladder.
fn recover_refused_audio(
    ps: &mut crate::route::PlaybackSession,
    failure: crate::route::open_recovery::OpenFailure,
) -> Option<i64> {
    use crate::route::open_recovery::{Action, OpenFacts};
    let facts = OpenFacts {
        failure,
        audio: crate::route::fed_audio(ps),
        seen_picture: SHARED.seen_frame.load(Relaxed),
        forced: crate::route::forced_direct_play(ps),
        pending_original: crate::route::original_recovery_pending(),
        video_native: crate::route::video_fed_natively(ps),
        auto_original: crate::route::auto_original_watch(ps).is_some(),
    };
    let step = crate::route::open_recovery_failure(ps, &facts);
    if let Some(record) = &step.record {
        record_audio_refusal(record);
    }
    let offset_secs = (super::intended_pos_ns(ps) / 1_000_000_000).max(0);
    match step.action {
        Action::Pass => return None,
        Action::Convert(audio) => {
            super::log(&format!("audio recovery: {failure:?} with native {} before any picture", audio.codec));
            crate::route::convert_refused_audio(ps, &audio, offset_secs)?;
        }
        Action::EncodeVideo => {
            super::log(&format!("video recovery: {failure:?} before any picture"));
            crate::route::encode_refused_video(ps, offset_secs)?;
        }
    }
    Some(offset_secs * 1_000_000_000)
}

/// The native surround Opus watchdog ([`super::native_stall`]): true on the one frame it fires.
/// The caller hands the audio to the recovery, whose named record is the learner.
fn native_audio_stall_fired(ps: &crate::route::PlaybackSession, eng: &mut Engine, now: u32) -> bool {
    use super::native_stall::{Probe, Step, NATIVE_AUDIO_STALL_MS};
    let queue = |q: &Option<Box<crate::aq::AuQueue>>| {
        q.as_ref().map_or(0, |q| crate::aq::aq_bytes(&**q as *const _ as *mut _) as i64)
    };
    let (qa, qv) = (queue(&eng.aq_audio), queue(&eng.aq_video));
    let fed = crate::route::fed_audio(ps);
    let channels = fed.as_ref().filter(|audio| audio.codec == "opus").map_or(0, |audio| audio.channels);
    let (fed_video, fed_audio) = super::engine::fed_totals();
    let probe = Probe {
        now,
        channels,
        feed_open: TX.feed_allowed(),
        load_returned: SHARED.native_load_returned(eng.native_epoch),
        frames: SHARED.frames.load(Relaxed),
        accepted: fed_video + fed_audio,
        audio_queue_bytes: qa,
        video_queue_bytes: qv,
        landing_held: eng.dv_start.landing_held(),
    };
    match eng.native_stall.step(&probe) {
        Step::Quiet => false,
        Step::Armed => {
            super::log(&format!(
                "native audio: watching Opus with {channels} channels (audio queue {qa} B, video queue {qv} B); \
                 fires if nothing is accepted for {NATIVE_AUDIO_STALL_MS} ms with no picture"
            ));
            false
        }
        Step::Fire { armed_ms, stalled_ms, accepted } => {
            super::log(&format!(
                "native audio: STALL, no picture: {accepted} AUs accepted, none for {stalled_ms} ms \
                 (watching for {armed_ms} ms), audio queue {qa} B, video queue {qv} B"
            ));
            true
        }
    }
}

/// The Dolby Vision landing guard's work for this frame ([`super::dv_start`], upstream #1166): the
/// withdrawal the feed path raised at a landing it predicted a skip for, else the watch's verdict
/// on this tick's [`Probe`](super::dv_start::Probe). A report-only guard's silence is logged here
/// and answers `None`.
///
/// A claim owns the route's reload (`route::claim_in_flight`), so while one is out a pending
/// withdrawal waits and the watch's clock does not run: the first frame after it clears takes the
/// withdrawal, at the target read THEN.
fn dv_start_due(eng: &mut Engine, now: u32) -> Option<super::dv_start::Withdrawal> {
    use super::dv_start::{Mode, Probe, Step};
    if eng.dv_start.mode() == Mode::Inert {
        return None;
    }
    let flying = crate::route::claim_in_flight();
    if !flying {
        if let Some(w) = eng.dv_start.take_withdrawal() {
            return Some(w);
        }
    }
    let probe = Probe {
        now,
        landed: !eng.rebase_pending,
        prime_released: !eng.prime_play,
        accepted_ns: eng.max_fed_video_pts - eng.seek_base_pts,
        feed_open: TX.feed_allowed(),
        // The viewer's clock runs (or a paused-seek preroll is open). A claim holds presentation,
        // so it is not a running clock.
        clock_running: !flying && (!TX.paused.load(Acquire) || TX.seek_preroll_active()),
        frames: SHARED.frames.load(Relaxed),
    };
    match eng.dv_start.step(&probe) {
        Step::Quiet => None,
        Step::Report(r) => {
            super::log(&r.line());
            None
        }
        Step::Withdraw(w) => Some(w),
    }
}

/// Withdraw the route's Dolby Vision declaration for `w` and answer where the reload goes. `None`:
/// the route refused (it no longer declares what it can take out, a race the arming did not see),
/// the guard stands down and the held landing feeds.
///
/// The target is read NOW, not when the withdrawal was raised: the newest coalesced tap if one is
/// pending (as the seek stuck-watchdog adopts it, `commit_user_seek` included), else, for an
/// in-place landing, the seek's own target, else the target the Engine was armed with (a resume),
/// else the landed keyframe (a plain start).
fn withdraw_dolby_vision(
    ps: &mut crate::route::PlaybackSession,
    eng: &mut Engine,
    w: &super::dv_start::Withdrawal,
) -> Option<i64> {
    if !crate::route::withdraw_dv_presentation(ps, &w.why()) {
        super::log("dv: the route no longer declares a Dolby Vision node it can withdraw; nothing changed");
        eng.dv_start.stand_down();
        return None;
    }
    let tap = TX.seek_to_ns.swap(-1, Relaxed);
    let target = if tap >= 0 {
        crate::route::commit_user_seek();
        tap
    } else {
        let in_place = SHARED.seek_target_ns.load(Relaxed);
        if w.in_place && in_place >= 0 { in_place } else { w.armed_target.unwrap_or(w.kf_pts) }
    }
    .max(0);
    super::log(&w.line(target));
    Some(target)
}

/// Reload onto the conversion [`recover_refused_audio`] installed. A reload that cannot start
/// spends the rung and raises the read-out (`settle_reload`).
fn reload_refused_audio(
    ps: &mut crate::route::PlaybackSession,
    pa: &mut super::adapter::PlayerAdapter,
    offset_ns: i64,
) {
    let started = settle_reload(
        super::engine::reload_transcode(ps, pa, offset_ns),
        "conversion after a native refusal",
    );
    if !started {
        crate::route::open_recovery_reload_failed(ps);
    }
}

/// The learner's write for a recovery record: fire-and-forget on the storage worker.
fn record_audio_refusal(record: &crate::route::open_recovery::Record) {
    use crate::route::open_recovery::Record;
    let _ = match record {
        Record::Named(a) => crate::catalog::session::record_named_refusal(&a.codec, a.channels),
        Record::Proof(a) => crate::catalog::session::record_refusal_proof(&a.codec, a.channels),
    };
}

/// How close to the container's duration the playhead must be, after the EOS, to count as the end.
const EOS_TAIL_NS: i64 = 1_000_000_000;

/// Whether a stream whose EOS has been pushed has ended: the pipeline said so
/// (`Shared::pipeline_eos`), or the playhead is within [`EOS_TAIL_NS`] of the duration. The
/// duration is the longest track's, so a film whose audio outlasts its video by more than the
/// tail never gets there on the arithmetic alone.
fn stream_ended(pos_ns: i64, duration_ns: i64, pipeline_eos: bool) -> bool {
    pipeline_eos || (duration_ns > 0 && pos_ns >= duration_ns - EOS_TAIL_NS)
}

/// Settle a synchronous native reload effect.  A failed `start_bufferfeed` used to be only a log:
/// callers had already advanced the route reducer and then returned, leaving no Engine to publish
/// the failure and (for Original) an `OriginalTrial` which could never receive its first frame.
fn settle_reload(outcome: super::engine::ReloadOutcome, operation: &str) -> bool {
    if outcome == super::engine::ReloadOutcome::Started {
        return true;
    }
    super::log(&format!(
        "route transition: {operation} failed synchronously ({outcome:?})",
    ));
    set_state(super::shared::PlaybackState::Error);
    false
}

/// Start the native half of an HLS→Original transaction.  The reducer already owns a complete HLS
/// rollback snapshot; a synchronous Load construction failure is the same typed rejection as an
/// HTTP/demux/Load callback failure and must cross that rollback edge immediately.
fn start_original_trial_reload(
    ps: &mut crate::route::PlaybackSession,
    pa: &mut super::adapter::PlayerAdapter,
    reload: crate::route::AutoOriginalReload,
    position_ns: i64,
) -> bool {
    let outcome = match reload {
        crate::route::AutoOriginalReload::Direct => super::engine::reload_at(ps, pa, position_ns),
        crate::route::AutoOriginalReload::Remux => super::engine::reload_transcode(ps, pa, position_ns),
    };
    if outcome == super::engine::ReloadOutcome::Started {
        return true;
    }
    super::log(&format!(
        "abr: Original trial could not start ({outcome:?}); taking explicit rollback edge",
    ));
    let Some(rollback) = recover_from_failed_original(ps) else {
        set_state(super::shared::PlaybackState::Error);
        return false;
    };
    let restored = super::engine::reload_transcode(ps, pa, rollback.offset_ns);
    if restored == super::engine::ReloadOutcome::Started {
        true
    } else {
        super::log(&format!("abr: HLS rollback could not start ({restored:?})",));
        set_state(super::shared::PlaybackState::Error);
        false
    }
}

/// Re-borrow the live Engine + main-thread token from `pa` after a claim's `Rejected` tail, which
/// leaves the Engine exactly where it was. `run_claim_tail` itself takes `pa` back (the only way to
/// call a function that MAY replace the Engine), which ends the pump's own `eng`/`mt` borrows for
/// the call's duration; this restores them so the rest of `pump` can keep reading/mutating `eng`.
fn reacquire_engine(pa: &mut super::adapter::PlayerAdapter) -> (&mut Engine, &MainThread) {
    let (eng, mt) = pa.split();
    (
        eng.expect("a rejected route claim never tears down the live Engine"),
        mt,
    )
}

/// Physical half of a claimed user action whose PMS half `route` already ran (`ClaimTail`).
/// Returns whether it replaced the Engine: every arm but `Rejected` does, and the caller must
/// return immediately in that case (`eng` dangles); `Rejected` restores the previous projection
/// and lets the pump keep using the live Engine, so callers read
/// `if run_claim_tail(..) { return; } eng = ...; mt = ...;` via [`reacquire_engine`] — passing `pa`
/// into this function ends the pump's own borrow of it for the call, same as every other function
/// here that might replace the Engine.
fn run_claim_tail(
    ps: &mut crate::route::PlaybackSession,
    pa: &mut super::adapter::PlayerAdapter,
    action: &crate::route::ClaimedRouteAction,
    tail: crate::route::ClaimTail,
    pending_seek: i64,
    user_target: i64,
) -> bool {
    match tail {
        crate::route::ClaimTail::Retranscode => {
            retranscode_tail(ps, pa, action, pending_seek, user_target);
            true
        }
        crate::route::ClaimTail::NativeAudio => {
            native_audio_tail(ps, pa, action, pending_seek, user_target);
            true
        }
        crate::route::ClaimTail::Original(reload) => {
            original_tail(ps, pa, reload, user_target);
            true
        }
        crate::route::ClaimTail::Rejected(msg) => {
            rejected_tail(ps, action, msg);
            false
        }
    }
}

/// At claim-landing time, decide whether the seek target this claim was built with (`pending_seek`,
/// captured when the claim was made) is still the newest one requested. The pump's own pending-seek
/// branch skips entirely while `claim_in_flight()` holds (see its own doc), so a fresher tap that
/// landed during this claim's flight sits untouched in `TX.seek_to_ns` rather than being folded in —
/// committing THIS claim's stale target with `commit_user_seek` would silently discard it. Returns
/// the fresher value to re-arm into `TX.seek_to_ns` after the reload resets it
/// (`TX::reset_for_reload`), or `None` if there is nothing to carry.
fn commit_or_carry_seek(pending_seek: i64) -> Option<i64> {
    let current = TX.seek_to_ns.load(Relaxed);
    // Anything on the mailbox that is not exactly the target this claim was built for is a press
    // the claim never saw — including the first press of the flight when NO seek was pending at
    // claim time (`pending_seek < 0`), which the reload's `TX.reset_for_reload()` would otherwise
    // clear. Its reducer intent (`pending_seek_ns`) is left owed: the pump's own seek branch
    // commits it when it applies the re-armed target.
    if current >= 0 && current != pending_seek {
        return Some(current);
    }
    if pending_seek >= 0 {
        // The reload lands AT the claim's own seek: cross it in the reducer now.
        crate::route::commit_user_seek();
    }
    None
}

/// Restore a fresher seek target carried past a reload by [`commit_or_carry_seek`]. The pump's
/// ordinary pending-seek branch (no longer blocked — the claim it was waiting on just settled)
/// picks it up on the very next tick, exactly as if it had just arrived.
fn rearm_carried_seek(carried: Option<i64>) {
    if let Some(target) = carried {
        TX.seek_to_ns.store(target, Release);
    }
}

/// The shared shape of the two prepared-route tails: settle the action, cross or carry the seek,
/// log the transition, run `reload`, re-arm the carried seek. `label` names the transition in the
/// log and `detail` is anything it adds after the label.
fn land_prepared_route(
    ps: &mut crate::route::PlaybackSession,
    pa: &mut super::adapter::PlayerAdapter,
    action: &crate::route::ClaimedRouteAction,
    pending_seek: i64,
    user_target: i64,
    (label, detail): (&str, &str),
    reload: impl FnOnce(&mut crate::route::PlaybackSession, &mut super::adapter::PlayerAdapter, i64) -> super::engine::ReloadOutcome,
) {
    if !crate::route::finish_route_action(ps, action, crate::route::RouteApplyResult::Prepared) {
        // A teardown or a fresh playback request superseded this action while the worker ran (see
        // `finish_route_action`'s own doc on its `bool` return) — `ps` may already belong to a
        // different item. Reloading onto it now would be exactly the corruption the mailbox-clearing
        // fix exists to prevent.
        super::log(&format!("route transition: {label} landing superseded; not reloading"));
        return;
    }
    let carried_seek = commit_or_carry_seek(pending_seek);
    super::log(&format!(
        "route transition: {label}{detail} at {}s{}",
        user_target / 1_000_000_000,
        if pending_seek >= 0 { " + seek" } else { "" },
    ));
    settle_reload(reload(ps, pa, user_target), &format!("{label} reload"));
    rearm_carried_seek(carried_seek);
}

/// A prepared transcode route: settle the action, cross the seek, reload onto it.
fn retranscode_tail(
    ps: &mut crate::route::PlaybackSession,
    pa: &mut super::adapter::PlayerAdapter,
    action: &crate::route::ClaimedRouteAction,
    pending_seek: i64,
    user_target: i64,
) {
    land_prepared_route(ps, pa, action, pending_seek, user_target, ("user retranscode", ""), super::engine::reload_transcode);
}

/// A staged native audio switch (`desired_audio_idx` + payload codec): settle, reload direct.
fn native_audio_tail(
    ps: &mut crate::route::PlaybackSession,
    pa: &mut super::adapter::PlayerAdapter,
    action: &crate::route::ClaimedRouteAction,
    pending_seek: i64,
    user_target: i64,
) {
    let idx = SHARED.desired_audio_idx.load(Relaxed);
    land_prepared_route(
        ps,
        pa,
        action,
        pending_seek,
        user_target,
        ("native audio", &format!(" idx={idx}")),
        |ps, pa, target| super::engine::switch_audio_native(ps, pa, idx, target),
    );
}

/// A staged Original trial: its PendingOriginal already owns the phase, so there is no
/// `finish_route_action` here; the reload lands on the requested position unconditionally.
fn original_tail(
    ps: &mut crate::route::PlaybackSession,
    pa: &mut super::adapter::PlayerAdapter,
    reload: crate::route::AutoOriginalReload,
    user_target: i64,
) {
    crate::route::commit_user_seek();
    start_original_trial_reload(ps, pa, reload, user_target);
}

/// Refused: restore the previous projection and keep playing what plays.
fn rejected_tail(
    ps: &mut crate::route::PlaybackSession,
    action: &crate::route::ClaimedRouteAction,
    msg: &str,
) {
    if crate::route::finish_route_action(ps, action, crate::route::RouteApplyResult::Rejected) {
        super::log(msg);
    }
}

pub(crate) fn pump(ps: &mut crate::route::PlaybackSession, pa: &mut super::adapter::PlayerAdapter, now: u32) {
    use super::shared::PlaybackState;
    if super::engine::release_failed_engine(ps, pa) {
        return;
    }
    // ONE `&mut PlayerAdapter`, split into the live session and the seam token. Everything below
    // that replaces the session (`reload_*`) takes `pa` back, which the borrow checker only allows
    // where neither half is read afterwards — the "`eng` dangles after it, return immediately"
    // rule this function used to state in three comments and enforce by hand.
    //
    // The sum type decides the frame: a URI play goes to its own driver whole (no
    // feed-only arm below — silent-route, DV landing, stall and seek watchdogs,
    // claim holds — is reachable from it), and a handoff it produces is run here,
    // after the borrows end and the adapter is this function's again.
    if pa.is_uri() {
        // The T13 latch's sequence before this frame's poll: the precise runtime
        // reason is settled into the diag latch during the poll. A changed
        // sequence after the poll proves the latch now names THIS handoff; an
        // unchanged one (a glue-forced stop — a startup track-map decline, a
        // sidecar subtitle failure — emits no T13) must fall back to the
        // outcome's own typed reason, never to a previous play's latched reason
        // and never to a coarse token that reads as a service error.
        let handed_off_seq = nj_platform::tv::uri::last_handed_off_seq();
        let outcome = {
            let (u, glue, mt) = match pa.pump_arm() {
                super::adapter::PumpArm::Uri(u, glue, mt) => (u, glue, mt),
                _ => unreachable!("is_uri just matched"),
            };
            super::uri_route::uri_pump(ps, u, glue, mt, super::uri_route::uri_now_ms())
        };
        if let super::uri_route::UriPumpOutcome::HandedOff { position_ms, reason } = outcome {
            // Copy the reason for the Info panel (R1) BEFORE `run_handoff`
            // replaces the slot — afterwards the session that knew it is gone
            // and only this copy (gated by `route::uri_spent`) can name it.
            let wire = match nj_platform::tv::uri::last_handed_off() {
                Some((seq, latched)) if seq != handed_off_seq => latched.wire(),
                _ => reason.wire(),
            };
            super::engine_badge::note_runtime_wire(wire);
            super::uri_route::run_handoff(ps, pa, position_ms, reason);
        }
        return;
    }
    let (mut eng, mut mt): (&mut Engine, &MainThread) = match pa.pump_arm() {
        super::adapter::PumpArm::Feed(e, m) => (e, m),
        super::adapter::PumpArm::None => {
            set_state(PlaybackState::Idle);
            return;
        }
        super::adapter::PumpArm::Uri(..) => unreachable!("the Uri arm returned above"),
    };
    // Republish the Engine-confined values the diagnostics read-out needs, BEFORE the early
    // returns below. Placed here, immediately after the borrow, for two reasons: it is the one
    // spot that cannot be forgotten as the pump grows, and it therefore keeps reporting through
    // the `sf_ready` and producer-died bail-outs — which is precisely when a stalled user is
    // looking at the panel. See `Shared`'s diagnostics-mirror block for the one-way rule.
    publish_diag(eng, now);
    // The media thread may have returned from sf_load immediately, but it is not allowed to make
    // the route Stable before this Engine exists in the main-thread slot. Drain its exact-token
    // result here, after installation and before any worker publication can be accepted.
    crate::route::drain_route_start_results(ps);
    // `sf_load == 0` may leave no callable object, so this must precede the sf_ready wait below;
    // otherwise the pump returns Connecting forever and never consumes the explicit failure.
    if SHARED.load_failed.load(Acquire) {
        if crate::route::preview_request(ps) {
            finish_preview_open_failure(ps, pa);
            return;
        }
        let failure = if SHARED.load_timed_out.load(Acquire) {
            crate::route::open_recovery::OpenFailure::TimedOut
        } else {
            crate::route::open_recovery::OpenFailure::Refused { num: SHARED.load_refusal() }
        };
        if let Some(offset_ns) = recover_refused_audio(ps, failure) {
            reload_refused_audio(ps, pa, offset_ns);
            return;
        }
        if let Some(rollback) = recover_failed_source_route(ps) {
            let started = settle_reload(
                super::engine::reload_transcode(ps, pa, rollback.offset_ns),
                "HLS rollback after native Load failure",
            );
            let _ = started;
            return;
        }
        crate::route::fail_current_engine();
        eng.release_after_error = true;
        set_state(PlaybackState::Error);
        return;
    }
    // ---------- the Dolby Vision landing guard (upstream #1166): a declared landing the firmware's
    // splitter would skip (the keyframe was held back at the landing) or that no position update
    // follows turns the declaration off for this play and reloads once. It runs BEFORE the native
    // surround-audio watchdog below and before the seek stuck-watchdog further down, which yields to
    // a pending withdrawal. The order against `native_audio_stall_fired` matters on a tie: the audio
    // verdict writes an install-wide learned refusal for a fault that may be the splitter's.
    if let Some(w) = dv_start_due(eng, now) {
        if let Some(target) = withdraw_dolby_vision(ps, eng, &w) {
            settle_reload(super::engine::reload_at(ps, pa, target), "Dolby Vision withdrawn at a landing");
            return; // REPLACES the engine — eng dangles
        }
    }
    if !eng.preview_abandon && native_audio_stall_fired(ps, eng, now) {
        // A trailer preview is direct-play only: its stall ends the preview, never the player.
        if crate::route::preview_request(ps) {
            finish_preview_open_failure(ps, pa);
            return;
        }
        if let Some(offset_ns) = recover_refused_audio(ps, crate::route::open_recovery::OpenFailure::Stalled) {
            reload_refused_audio(ps, pa, offset_ns);
            return;
        }
        // Nothing to convert to: end like any refusal the ladder has no rung for (the arm above,
        // next frame), never a spinner for good.
        SHARED.load_failed.store(true, Release);
        return;
    }
    if crate::player::es_carrier::silent_route(SHARED.frames.load(Relaxed)) {
        // LG played our silent E-AC-3 itself: its DD+ route is not in pass-through on this output.
        super::log("es_carrier: no ES write after the first pictures; reloading without the DD+ carrier");
        settle_reload(
            super::engine::reload_at(ps, pa, SHARED.playpos_ns.load(Relaxed).max(0)),
            "reload without the DD+ carrier",
        );
        return;
    }
    // wait for the media-thread ctor
    if unsafe { super::sink().ready(mt) } == 0 {
        // Same `!eng.preview_abandon` reasoning as the loadCompleted arms below: an abandoned
        // trailer-preview Load must not drive the D.1.4 deferral logging/budget clock just
        // because this earlier ctor-wait poll happens to run first.
        if eng.stage == Stage::Loading && !eng.preview_abandon {
            native_load_gate_ready(eng.native_epoch);
        }
        set_state(PlaybackState::Connecting);
        return;
    }
    // ---------- the Original recovery, once it has to answer for itself ----------
    //
    // `recover_auto_to_original` deferred two irreversible things — the server-side stop and the
    // old route — because the probes that authorised the switch are a claim about a byte range
    // fetched seconds ago, not about the fresh open the reload above just performed. Here is where
    // that open is graded.
    //
    // **Decoded frames, not `loadCompleted`.** A completed Load is the pipeline accepting a
    // PAYLOAD DECLARATION; it says nothing about the source delivering. `frames` is zeroed by
    // `teardown(for_reload=true)` on the way into this reload (`SHARED::reset_session`), so a
    // non-zero count here belongs to the new source and to nothing else.
    if crate::route::original_recovery_pending() && SHARED.frames.load(Relaxed) > 0 {
        crate::route::confirm_original_recovery(ps);
    }
    if SHARED.frames.load(Relaxed) > 0 {
        crate::route::confirm_resume_presented(ps);
    }
    if SHARED.seen_frame.load(Relaxed) {
        if let Some(proof) = crate::route::open_recovery_first_picture(ps) {
            record_audio_refusal(&proof);
        }
    }

    // The producer died before publishing a duration: the EOS path is gated on `duration_ns > 0`
    // so it can NEVER fire, and the player used to sit on a black screen forever with no error
    // and no exit. Surface it instead — BACK is already the escape.
    //
    // **Unless there is a way back**, which is the whole of the deferral above. Device,
    // 2026-08-29: the viewer asked for Original by hand on a film that was playing, the source URL
    // failed the way the same server's Original probe had failed forty seconds earlier, and this
    // line raised the failure read-out on a stream that had been working. A failed recovery is
    // worth a second reload; it is not worth the playback.
    // A worker may publish a more specific terminal code immediately before this generic Release
    // flag. Acquire is the matching hand-off; `error_now` can then report the transaction cause
    // instead of racing it into the generic producer bucket.
    if SHARED.demux_io_failed.load(Acquire) {
        if crate::route::preview_request(ps) {
            finish_preview_open_failure(ps, pa);
            return;
        }
        if let Some(rollback) = recover_failed_source_route(ps) {
            let started = settle_reload(
                super::engine::reload_transcode(ps, pa, rollback.offset_ns),
                "HLS rollback after source I/O failure",
            );
            let _ = started;
            return;
        }
        crate::route::fail_current_engine();
        eng.release_after_error = true;
        set_state(PlaybackState::Error);
        return;
    }
    if SHARED.demux_failed.load(Acquire) && SHARED.frames.load(Relaxed) == 0 {
        if crate::route::preview_request(ps) {
            finish_preview_open_failure(ps, pa);
            return;
        }
        if let Some(offset_ns) = SHARED.native_audio_header_refused.load(Acquire)
            .then(|| recover_refused_audio(ps, crate::route::open_recovery::OpenFailure::HeaderUnsupported))
            .flatten()
        {
            reload_refused_audio(ps, pa, offset_ns);
            return;
        }
        if let Some(rollback) = recover_failed_source_route(ps) {
            let started = settle_reload(
                super::engine::reload_transcode(ps, pa, rollback.offset_ns),
                "HLS rollback after demux failure",
            );
            let _ = started;
            return;
        }
        crate::route::fail_current_engine();
        eng.release_after_error = true;
        set_state(PlaybackState::Error);
        return;
    }
    let stream = matches!(eng.source, Source::Stream);

    // ---------- one synchronized route/action state machine ----------
    //
    // User quality/track changes survive pre-roll and outrank automatic ABR. A simultaneous seek
    // is not a competing mailbox: it supplies this action's target, so the two become ONE reload
    // instead of either resetting the seek or rebuilding at the position the viewer already left.
    if stream && eng.stage >= Stage::Playing && !(eng.flushed && eng.rebase_pending) {
        // A retranscode claim's PMS half may now be running on a worker (the freeze this fixes:
        // `execute_retranscode_claim` used to run `put_selection` + `/decision` right on this frame
        // thread). Drain any landing BEFORE trying to claim a new action — `ControlPhase` stays
        // `Applying` the whole time, so `claim_route_action` below never fires for the SAME action
        // while this is pending; it only starts returning `Some` again once `run_claim_tail`
        // settles the drained landing.
        if let Some((action, tail, pending_seek, user_target)) = crate::route::take_ready_retranscode_claim(ps) {
            // The claim held presentation at its offset for the flight (`claim_hold`). Give play
            // back only once the tail has run: a rejection left the same Engine playing, and an
            // accepted claim's reload has kept the pause, so the Play lands on the NEW stream.
            let hold = super::claim_hold::take(action.serial());
            let replaced = run_claim_tail(ps, pa, &action, tail, pending_seek, user_target);
            // The reload (if any) has moved the Engine onto the new stream; only now is the
            // encoder it replaced safe to stop.
            crate::route::retire_superseded_encoder();
            super::claim_hold::release(pa, hold);
            if replaced {
                return;
            }
            (eng, mt) = reacquire_engine(pa);
        } else if let Some(action) = crate::route::claim_route_action() {
            let pending_seek = TX.seek_to_ns.load(Relaxed);
            let current_pos = SHARED.playpos_ns.load(Relaxed).max(0);
            let user_target = if pending_seek >= 0 {
                pending_seek
            } else {
                current_pos
            };
            match action.intent.clone() {
                crate::route::RouteIntent::User(intent) => match intent {
                    crate::route::UserRouteIntent::Retranscode => {
                        // "Retranscode" means "reconcile at claim" (issue #266): the route PMS
                        // half decides between the enhancement and today's rebuild.
                        let secs = user_target / 1_000_000_000;
                        match crate::route::execute_retranscode_claim(ps, &action, secs, pending_seek, user_target) {
                            crate::route::RetranscodeClaimDispatch::Sync(tail) => {
                                if run_claim_tail(ps, pa, &action, tail, pending_seek, user_target) {
                                    return;
                                }
                                (eng, mt) = reacquire_engine(pa);
                            }
                            crate::route::RetranscodeClaimDispatch::Pending => {
                                // A worker now owns the PMS half. The drain at the top of this
                                // block picks up the landing later — never a join, never a
                                // blocked frame. Meanwhile presentation holds at the claim offset:
                                // the landing reloads THERE, so letting the flight play would show
                                // the same seconds twice.
                                super::claim_hold::engage(pa, action.serial());
                                (eng, mt) = reacquire_engine(pa);
                            }
                        }
                    }
                    crate::route::UserRouteIntent::NativeAudioReload => {
                        crate::route::honour_displaced_pick(ps, action.displaced_pick, "NativeAudioReload");
                        native_audio_tail(ps, pa, &action, pending_seek, user_target);
                        return;
                    }
                    crate::route::UserRouteIntent::AdaptiveReload => {
                        if crate::route::is_transcoding(ps) {
                            let secs = user_target / 1_000_000_000;
                            if crate::route::transcode_seek(ps, secs).is_some() {
                                crate::route::honour_displaced_pick(ps, action.displaced_pick, "AdaptiveReload");
                                crate::route::finish_route_action(
                                    ps,
                                    &action,
                                    crate::route::RouteApplyResult::Prepared,
                                );
                                if pending_seek >= 0 {
                                    crate::route::commit_user_seek();
                                }
                                super::log(&format!(
                                    "route transition: adaptive worker reload at {secs}s{}",
                                    if pending_seek >= 0 { " + seek" } else { "" },
                                ));
                                settle_reload(
                                    super::engine::reload_transcode(ps, pa, user_target),
                                    "adaptive HLS reload",
                                );
                                return;
                            }
                            // `is_transcoding(ps)` still holds here (this whole arm is inside that
                            // branch), so `honour_displaced_pick` logs the same sentence and returns
                            // right after without staging native audio — byte-identical to the
                            // hand-written `if action.displaced_pick { log(...) }` this replaces.
                            crate::route::honour_displaced_pick(ps, action.displaced_pick, "AdaptiveReload");
                            rejected_tail(ps, &action, "route transition: adaptive transcode reload was rejected");
                        } else {
                            crate::route::honour_displaced_pick(ps, action.displaced_pick, "AdaptiveReload");
                            crate::route::finish_route_action(
                                ps,
                                &action,
                                crate::route::RouteApplyResult::Prepared,
                            );
                            if pending_seek >= 0 {
                                crate::route::commit_user_seek();
                            }
                            super::log(&format!(
                                "route transition: adaptive direct reload at {}s{}",
                                user_target / 1_000_000_000,
                                if pending_seek >= 0 { " + seek" } else { "" },
                            ));
                            settle_reload(
                                super::engine::reload_at(ps, pa, user_target),
                                "adaptive direct reload",
                            );
                            return;
                        }
                    }
                    crate::route::UserRouteIntent::RecoverOriginal(cause) => {
                        let secs = user_target / 1_000_000_000;
                        let tail = crate::route::execute_recover_original_claim(ps, &action, secs, cause);
                        if run_claim_tail(ps, pa, &action, tail, pending_seek, user_target) {
                            return;
                        }
                        (eng, mt) = reacquire_engine(pa);
                    }
                },
                crate::route::RouteIntent::Automatic(intent) => {
                    match intent {
                        crate::route::AutomaticRouteIntent::OriginalToHls {
                            ticket,
                            conservative_kbps,
                            position_ns,
                        } => {
                            let position_ns = position_ns.max(0);
                            let secs = position_ns / 1_000_000_000;
                            if ticket != action.ticket {
                                crate::route::finish_route_action(
                                    ps,
                                    &action,
                                    crate::route::RouteApplyResult::Cancelled,
                                );
                                super::log("auto: discarded fallback action whose ticket changed before claim");
                                return;
                            }
                            if crate::route::fallback_auto_to_hls_for(
                                ps,
                                &action.ticket,
                                conservative_kbps,
                                secs,
                            )
                            .is_some()
                            {
                                crate::route::finish_route_action(
                                    ps,
                                    &action,
                                    crate::route::RouteApplyResult::Prepared,
                                );
                                crate::route::commit_user_seek();
                                settle_reload(
                                    super::engine::reload_transcode(ps, pa, position_ns),
                                    "automatic Original-to-HLS reload",
                                );
                                return;
                            }
                            crate::route::finish_route_action(
                                ps,
                                &action,
                                crate::route::RouteApplyResult::Rejected,
                            );
                            super::log("auto: synchronized Original fallback could not build HLS");
                            SHARED.demux_io_failed.store(true, Relaxed);
                        }
                        crate::route::AutomaticRouteIntent::HlsToOriginal {
                            ticket,
                            evidence_kbps: _,
                            position_ns,
                        } => {
                            let position_ns = position_ns.max(0);
                            let secs = position_ns / 1_000_000_000;
                            if ticket != action.ticket {
                                crate::route::finish_route_action(
                                    ps,
                                    &action,
                                    crate::route::RouteApplyResult::Cancelled,
                                );
                                super::log("auto: discarded Original action whose ticket changed before claim");
                                return;
                            }
                            match crate::route::recover_auto_to_original_for(
                                ps,
                                &action.ticket,
                                secs,
                                crate::route::RecoveryCause::Automatic,
                            ) {
                                Some(reload) => {
                                    crate::route::commit_user_seek();
                                    start_original_trial_reload(ps, pa, reload, position_ns);
                                    return;
                                }
                                None => {
                                    crate::route::finish_route_action(
                                        ps,
                                        &action,
                                        crate::route::RouteApplyResult::Rejected,
                                    );
                                    // The HLS worker stopped only to hand this action to the main
                                    // thread. A refused/lost Original decision leaves its route fully
                                    // intact, so rebuild that exact HLS Engine instead of converting a
                                    // recoverable probe failure into the terminal playback screen.
                                    super::log(
                                        "auto: Original recovery was rejected; reopening retained HLS",
                                    );
                                    crate::route::commit_user_seek();
                                    settle_reload(
                                        super::engine::reload_transcode(ps, pa, position_ns),
                                        "retained HLS reopen after rejected Original",
                                    );
                                    return;
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // ---------- an in-place seek is still resolving (flushed, not yet re-anchored): COALESCE.
    // Firing another now would race the demux reopen (rapid tap-seeks) and the rebase guard would
    // then eat everything → stuck. Hold the latest requested target (it stays in TX.seek_to_ns) and
    // process it once this seek anchors. If it hasn't anchored within SEEK_STUCK_MS the reopen was
    // lost — first RETRY the reopen cheaply (re-interrupt the demuxer + re-arm), and only fall back
    // to a full (slow) reload if the retries also fail.
    // SEEK_STUCK_MS must comfortably exceed a real reopen+av_seek+first-keyframe on 4K HEVC over
    // PMS (~700ms): the retry closes the demux socket, so a premature watchdog KILLS an open that
    // was about to succeed and restarts it — at 500ms a rapid tap-burst self-DoS'd into the
    // reload fallback every time (caught by the seek_rapid harness cases).
    // A claim's worker owns `ControlPhase::Applying` and has no vocabulary for a seek reload
    // reaching in and replacing the encoder/engine out from under it (see `claim_in_flight`'s own
    // doc). Skip both this branch and the plain pending-seek branch below while one is in flight —
    // `TX.seek_to_ns` stays exactly where it is and the retranscode/native-audio tail re-checks it
    // once the claim lands (`commit_or_carry_seek`).
    const SEEK_STUCK_MS: u32 = 1200;
    // ---------- a Segment seek Played but has not reached the panel: reload once at the target.
    // Some webOS 4 sets accept the flush, the new segment and Play while the video sink stays on
    // the old timeline; the watchdog below covers only the reopen before the keyframe anchors.
    if eng.segment_landing.is_some_and(|l| l.has_played()) {
        let facts = super::engine::segment_landing_facts(eng);
        let may_wait = TX.feed_allowed()
            && TX.seek_to_ns.load(Relaxed) < 0
            && !crate::route::claim_in_flight()
            && !eng.dv_start.landing_held();
        let step = eng
            .segment_landing
            .as_mut()
            .map(|l| l.step(&facts, now, may_wait));
        match step {
            Some(super::segment_landing::Step::Landed) => {
                eng.segment_landing = None;
                super::log("seek(segment): the picture follows the seek");
            }
            Some(super::segment_landing::Step::Reload) => {
                eng.segment_landing = None;
                let tgt = SHARED.seek_target_ns.load(Relaxed).max(0);
                super::log(&format!(
                    "seek(segment): played {}ms without reaching the panel (pos_ticks={} counter={} pos={} runway={}..{}) → reload at {}s",
                    super::segment_landing::PRESENTATION_MS,
                    facts.position_ticks,
                    facts.counter_seen,
                    facts.position,
                    facts.runway.0,
                    facts.runway.1,
                    tgt / 1_000_000_000
                ));
                settle_reload(
                    super::engine::reload_at(ps, pa, tgt),
                    "segment seek reload",
                ); // REPLACES the engine — eng dangles, return
                return;
            }
            _ => {}
        }
    }
    // A Pause accepted after arming the seek can hold the first post-seek keyframe in the
    // queue. Feeding is deliberately closed, so absence of re-anchoring is not a failed reopen.
    // Keep a fresh watchdog budget for Resume. A paused-seek preview has its own feed override
    // and must still recover if it genuinely stalls while decoding that landed frame.
    if eng.flushed && eng.rebase_pending && !TX.feed_allowed() {
        eng.seek_armed_at = now;
    }
    if eng.flushed && eng.rebase_pending
        && now.wrapping_sub(eng.seek_armed_at) > SEEK_STUCK_MS
        && !crate::route::claim_in_flight()
        && !eng.dv_start.landing_held() // the Dolby Vision guard holds this landing and reloads it itself
    {
        // Adopt the NEWEST coalesced target if later taps landed while this seek was resolving
        // (TX.seek_to_ns holds the latest request): retrying/reloading at the original armed
        // target would land where the user already tapped away from, then seek AGAIN.
        let pending = TX.seek_to_ns.swap(-1, Relaxed);
        let tgt = if pending >= 0 {
            pending
        } else {
            SHARED.seek_target_ns.load(Relaxed)
        }
        .max(0);
        if pending >= 0 {
            // The coalesced tap is a distinct desired timeline. It used to replace the demux
            // target below without crossing the reducer boundary, leaving `pending_seek_ns`
            // permanently Busy and old ABR evidence authorized against the new bytes.
            crate::route::commit_user_seek();
        }
        // A refused native `Seek` leaves the engine flushed with the target re-posted for the
        // reload: never retry the reopen (it would re-open the feed and re-publish an av_seek
        // into a session whose mode no longer anchors in place), go straight to `reload_at`.
        if eng.seek_retries < 2 && !seek_reloads(seek_mode()) {
            eng.seek_retries += 1;
            SHARED.seek_to_ns.store(tgt, Release); // re-publish; the demux thread seeks on it
            SHARED.seek_target_ns.store(tgt, Relaxed); // rebase guard keys on the retried target
            eng.seek_armed_at = now;
            super::log(&format!(
                "seek: in-place stuck → retry reopen at {}s (#{}) coalesced={}",
                tgt / 1_000_000_000,
                eng.seek_retries,
                take_coalesced()
            ));
        } else {
            super::log(&format!(
                "seek: in-place stuck → reload at {}s",
                tgt / 1_000_000_000
            ));
            settle_reload(
                super::engine::reload_at(ps, pa, tgt),
                "stuck in-place seek reload",
            ); // REPLACES the engine — eng dangles, return
            return;
        }
    }
    // ---------- pending seek: flush, drop queued AUs, re-point the demux ----------
    let t = TX.seek_to_ns.load(Relaxed);
    // A live transcode has NO Content-Length (file_size stays -1), so gate it on duration
    // only and seek by RESTARTING the transcode at a time &offset (below). Direct-play
    // seeks in place via av_seek.
    let is_transcode = crate::route::is_transcoding(ps);
    if stream
        && t >= 0
        && !crate::route::original_recovery_pending()
        && !crate::route::claim_in_flight() // see the SEEK_STUCK_MS branch's doc above
        // coalesce: don't stack in-place seeks. Not in `Reload` mode: a refused native `Seek`
        // leaves the engine flushed and re-posts the target for exactly this branch to reload at.
        && !(eng.flushed && eng.rebase_pending && !seek_reloads(seek_mode()))
        && eng.stage >= Stage::Playing
        && SHARED.duration_ns.load(Relaxed) > 0
        && (is_transcode || SHARED.file_size.load(Relaxed) > 0)
    {
        TX.seek_to_ns.store(-1, Relaxed);
        let coalesced = take_coalesced(); // read here so BOTH branches consume this seek's requests
        let t = t.max(0);
        // TRANSCODE seek: restart the encode at the new &offset and do a FULL RELOAD (fresh Load).
        // A flush()+refeed of the new start.mkv left a STALE GStreamer segment → visual artifacts on
        // the jump (the same class of bug the in-place seek cured for direct-play; a transcode can't
        // use the in-place path — the stream content itself changes at the new offset). A fresh Load
        // rebuilds the segment by construction. reload_transcode REPLACES the ENGINE, so `eng`
        // dangles after it — return immediately and let the next pump() tick drive the fresh engine.
        if is_transcode {
            let secs = t / 1_000_000_000;
            if crate::route::transcode_seek(ps, secs).is_some() {
                crate::route::commit_user_seek();
                settle_reload(
                    super::engine::reload_transcode(ps, pa, t),
                    "transcode seek reload",
                );
            } else {
                // Give up on THIS seek and say so, or the spinner and the frozen playhead outlive
                // the playback — see `player::abandon_seek`. The engine is untouched here (no
                // flush has happened), so the stream itself carries on from where it was.
                super::abandon_seek();
                super::log("seek(transcode): rebuild failed");
            }
            return;
        }
        // DIRECT-PLAY seek: IN-PLACE — pause, av_seek the demuxer and, in feed_stream on the first
        // post-seek keyframe, re-anchor the GStreamer segment WITHOUT a reload/decoder re-init (no
        // A/V-resync glitch): `Segment` = flush here + setTimeToDecode + sendSegmentEvent (Kodi),
        // `NativeSeek` = LG's public Seek(millis), which flushes by itself. A plain flush()+refeed
        // with NO fresh segment left a STALE GStreamer segment → the HW sink stops draining ~48 s
        // later → permanent BufferFull + "Playing error" (root-caused by decompiling
        // libpipeline/lxvideosink; see engine::reload_at). `Reload` mode — selected for old-ABI
        // libraries, or set by feed_stream when sendSegmentEvent can't find the pipeline or a
        // native Seek is refused — is reload-per-seek. reload_at REPLACES the ENGINE, so `eng`
        // dangles after it: return immediately.
        if seek_reloads(seek_mode()) {
            crate::route::commit_user_seek();
            settle_reload(super::engine::reload_at(ps, pa, t), "direct seek reload");
            return;
        }
        // Pause, user-held seek reuse and eventual prime all share one actuator state. In
        // particular a seek from Paused must not issue a redundant native Pause, and a result from
        // an older transition must not authorize flushing this session's queues.
        match SHARED.prepare_seek_pause(TX.seek_preroll_active()) {
            Some(HlsSeekPause::AlreadyHeld) => {}
            Some(HlsSeekPause::Issue(token)) => {
                let accepted = unsafe { super::sink().pause(mt) } != 0;
                match SHARED.complete_seek_pause(token, accepted) {
                    HlsPauseCompletion::Accepted => {}
                    HlsPauseCompletion::Refused => {
                        super::log("seek(in-place): Starfish refused Pause → reload fallback");
                        crate::route::commit_user_seek();
                        settle_reload(
                            super::engine::reload_at(ps, pa, t),
                            "seek reload after native Pause refusal",
                        );
                        return;
                    }
                    HlsPauseCompletion::Stale => {
                        super::log("seek(in-place): stale Pause result → reload fallback");
                        crate::route::commit_user_seek();
                        settle_reload(
                            super::engine::reload_at(ps, pa, t),
                            "seek reload after stale Pause",
                        );
                        return;
                    }
                }
            }
            None => {
                // The main-thread transition in flight will settle before the next pump tick. Keep
                // the newest seek mailbox intact rather than consuming it into no operation.
                TX.seek_to_ns.store(t, Release);
                TX.seek_reqs.store(1, Release);
                super::log("seek(in-place): clock transition busy; retrying");
                return;
            }
        }
        if !SHARED.begin_native_media_discontinuity(eng.native_epoch) {
            crate::route::commit_user_seek();
            super::log("seek(in-place): native callback epoch retired → reload fallback");
            settle_reload(
                super::engine::reload_at(ps, pa, t),
                "seek reload after retired native epoch",
            );
            return;
        }
        // This is the applied media boundary: everything after it belongs to the new playhead.
        // Advancing earlier would strand the live worker when PMS/native refused; advancing later
        // would let pre-seek ABR evidence publish while queues are already being reset.
        crate::route::commit_user_seek();
        // `NativeSeek` does not flush here: LG's public `Seek` flushes the pipeline itself when
        // `feed_stream` calls it on the landed keyframe, and a `flush()` is itself a seek to 0, so
        // flushing after (or instead of re-anchoring) leaves the stale segment at 0 (#568).
        if seek_mode() != SeekMode::NativeSeek {
            unsafe {
                super::sink().flush(mt); // drop decoded/queued frames only after the clock is really held
            }
        }
        drain_aq(eng);
        // in-place direct-play seek: publish the target and let the DEMUX THREAD av_seek_frame
        // between two reads (ff.rs's inner loop). Nothing here interrupts the socket: the pump
        // used to shutdown(2) it to break the read so the outer loop would reopen+seek, but our
        // AVIO is seekable, so libavformat just healed the broken read through `seek_cb` and read
        // on — no reopen, no seek, and every direct-play seek escalated to a reload. See ff.rs.
        // eng.flushed → feed_stream fires setTimeToDecode+sendSegmentEvent on the first post-seek
        // keyframe. disp_base=0 (rebase to the landed keyframe).
        eng.flushed = true;
        eng.presentation_rearm_pending = false;
        SHARED.seek_to_ns.store(t, Release); // the demux thread's av_seek target
        SHARED.seek_target_ns.store(t, Relaxed); // rebase guard: reject stale drifted keyframes
        SHARED.disp_base.store(0, Relaxed);
        super::log(&format!(
            "seek(in-place): av_seek t={t} coalesced={coalesced}"
        ));
        // zero-base the fed timeline on the first post-seek keyframe (feed_stream), so it
        // presents against the flush-reset clock immediately — no catch-up freeze
        eng.rebase_pending = true;
        eng.rebase_drops = 0;
        eng.seek_armed_at = now; // stuck-watchdog start (see the coalesce/escape above)
        eng.seek_retries = 0;
        eng.max_fed_video_pts = 0;
        eng.max_fed_audio_pts = 0;
        eng.audio_start_fp = None;
        eng.audio_stale_dropped = 0;
        // Drop any AU held from BEFORE the seek (the per-lane BufferFull retry). drain_aq cleared the
        // QUEUES but not these pending AUs; feeding a stale pre-seek AU after the seek re-bases it to
        // the NEW pts_shift → a big A/V desync — the stale audio pts advances max_fed_audio_pts, then
        // the STALE_BACKJUMP guard drops the fresh post-seek audio as "too far back" → no sound. The
        // reopened stream supplies fresh post-seek AUs.
        eng.pending_video = None;
        eng.pending_audio = None;
        eng.dv_start.rearm(Some(t)); // a fresh landing for the Dolby Vision guard (`player::dv_start`)
        // A Segment seek stays unresolved past its Play until the picture follows it
        // (`player::segment_landing`); every other mode has its own proof.
        eng.segment_landing = (seek_mode() == SeekMode::Segment).then(Default::default);
        eng.prime_play = true; // paused above; Play once PRIME_NS is buffered (no fast-forward)
                               // "no post-seek frame presented yet" — the feed-ahead throttle feeds freely until the first
                               // real presented pts lands, instead of comparing the new fed pts against the STALE pre-seek
                               // presented position (which would wrongly break feeding on a forward in-place seek).
        SHARED.pres_fed.store(super::engine::PRES_NONE, Relaxed);
        eng.feed_pace = super::engine::FeedPace::default(); // the run-on belongs to the pre-seek report
        SHARED.frames.store(0, Relaxed); // count only POST-seek frames (rebind + resume re-pause gate)
                                         // …and forget the last presentation stamp with it. The plane goes dark across a seek by
                                         // design, so the first frame after one would otherwise post a gap the size of the seek and
                                         // read as a stutter (`Shared`'s `dg_vpres_*` block).
        SHARED.dg_vpres_at.store(0, Relaxed);
        SHARED.playpos_ns.store(t, Relaxed); // displayed position jumps; wall clock takes over
    }

    // ---------- load -> Play (decode fed frames as soon as loaded) ----------
    // issue #74 D.1: the gate below requires `SHARED.native_load_returned(eng.native_epoch)`
    // BEFORE this arm may even poll `sf_is_load_completed` — that poll is itself a concurrent
    // Starfish call, and on v0.6.0 it was the FIRST thing this arm did while `sf_load` was still
    // executing (synchronously) on the load thread. See `src/starfish.c`'s `g_load_returned` for
    // the matching seam-side half; `threads::load_thread` flips the Rust side right after the
    // real, blocking `sf_load` call returns. Gated on `!eng.preview_abandon` too, same as the
    // completion arm below: an abandoned trailer-preview Load must not drive any of this — no
    // deferral logging, no budget clock, nothing that reacts to it as if it were live. That is
    // why the guard is checked BEFORE `native_load_gate_ready` is even called: the helper is
    // where the deferral logging and D.1.4 budget/telemetry actually live (see its own doc).
    if eng.stage == Stage::Loading
        && !eng.preview_abandon
        && native_load_gate_ready(eng.native_epoch)
        && (SHARED.load_completed.load(Relaxed) || unsafe { super::sink().is_load_completed(mt) } != 0)
    {
        // "native: Load returned after Nms" is logged unconditionally at the gate transition
        // itself (`threads::load_thread`, right where `mark_native_load_returned` flips it), not
        // here — see `load-returned-log-is-conditional-on-loadcompleted-and-unbounded-after`. It
        // used to live in this arm, which meant it only ever appeared paired with the deferral
        // line above, and never at all on the path this fix is most likely to be read on: Load
        // eventually returns but `loadCompleted` goes quiet, so this arm never runs.
        SHARED.load_completed.store(true, Relaxed);
        // when it completed, so the panel can say how long we have been waiting for a frame since
        SHARED.dg_load_at.store(now, Relaxed);
        super::log("SMP loadCompleted");
        eng.stage = Stage::Playing;
        // webOS 5+: place the exported window HERE, the instant Load reports success — which is
        // exactly where ss4s does it (smp_player.c calls StarfishResourcePostLoad synchronously
        // on the line after StarfishMediaAPIs_load returns true).
        //
        // It used to wait for `frames >= 2`, copied from the ACB block below, and that is a
        // DEADLOCK on this path: the pipeline does not emit frames until its sink is bound, and
        // the sink is not placed until frames arrive. The symptom is a player stuck in buffering
        // forever, which is what webOS 6 and 10 reported. The gate is right for ACB and only for
        // ACB — `setMediaVideoData` there needs the sourceInfo envelope, which cannot exist until
        // the pipeline has produced something. The exported window has no such dependency: the
        // BINDING already happened via `option.windowId` in the Load payload, and this call is
        // pure geometry.
        place_exported(mt, eng);
        if super::sink().window_mode() == super::VP_EXPORTED {
            // Playing -> Streaming directly: there is no bind sequence to sit in the middle of.
            // The transition is load-bearing beyond bookkeeping — `pushEOS` is gated on
            // `>= Streaming`, so without it the last frames never drain and Up Next never fires.
            eng.stage = Stage::Streaming;
        }
        // A fresh Load for a seek/resume primes before Play so the clock does not free-run through
        // the demux reopen gap. Segmented HLS needs the same gate even at offset zero: its video
        // and AAC arrive through independent queues, and starting Starfish's audio-master clock
        // before AAC is present produced silent initial playback that recovered only after a seek
        // (the seek path already primed both lanes). Progressive initial play keeps its proven
        // immediate-start behavior.
        if prime_before_play(eng.rebase_pending, crate::route::is_segmented_hls(ps)) {
            eng.prime_play = true;
            super::log("SMP loadCompleted (priming before Play)");
        } else {
            let generation = SHARED.hls_candidate_generation.load(Acquire);
            let recovery = SHARED.hls_recovery();
            if let Some((token, _)) =
                SHARED.reserve_hls_prime_play(HlsPrimeKind::Fresh, generation, recovery)
            {
                let accepted = unsafe { super::sink().play(mt) } != 0;
                match SHARED.complete_hls_prime_play(token, accepted) {
                    super::shared::HlsPlayCompletion::Accepted { resume_acb } => {
                        if resume_acb {
                            super::acb_mirror_playstate_at(mt, eng.stage, true);
                        }
                        super::log("SMP Play");
                    }
                    super::shared::HlsPlayCompletion::Refused => {
                        eng.prime_play = true;
                        super::log("SMP Play refused; priming for retry");
                    }
                    super::shared::HlsPlayCompletion::Stale => {
                        eng.prime_play = true;
                        super::log("SMP Play result stale; priming for retry");
                    }
                }
            } else {
                eng.prime_play = true;
                super::log("SMP Play fenced; priming before retry");
            }
        }
    } else if eng.stage == Stage::Loading
        && !eng.preview_abandon
        && SHARED.native_load_returned(eng.native_epoch)
    {
        // Load HAS returned here (the first arm's `native_load_gate_ready` failed) and
        // `loadCompleted` has NOT arrived (the previous arm's condition also failed) — the other
        // half of issue #74 D.1's budget, and the one `load-returned-log-is-conditional-on-
        // loadcompleted-and-unbounded-after` found unbounded: on v0.6.0 and unchanged until now,
        // a Load that returns ok=1 and then never signals `loadCompleted` left the player parked
        // in Connecting forever, with no counterpart to the D.1.4 timeout above. Gated on
        // `!eng.preview_abandon` too: an abandoned trailer-preview Load has nobody watching a
        // failure read-out for, and must not publish `load_failed`/`load_timed_out` either.
        // Budget it from
        // the moment Load RETURNED, not from when it was ISSUED — `native_load_elapsed` (used
        // above) never resets, so a Load that used most of its own budget getting here would
        // otherwise leave this second wait almost none of its own.
        match SHARED.native_load_returned_elapsed(eng.native_epoch) {
            Some(elapsed) if elapsed >= NATIVE_LOAD_BUDGET => {
                super::log(&format!(
                    "native: loadCompleted did not arrive within {}s after Load returned — \
                     publishing load_failed",
                    NATIVE_LOAD_BUDGET.as_secs()
                ));
                SHARED.load_failed.store(true, Release);
                SHARED.load_timed_out.store(true, Release);
                super::report::note_load_gate_for(
                    crate::route::playback_trace_generation(),
                    super::report::LoadElapsedClass::from_ms(elapsed.as_millis() as i64),
                );
            }
            Some(_) => {}
            // Same rationale as the `None` arm above: losing `Active` (a synchronous
            // UnloadCompleted for this epoch) while still waiting on `loadCompleted` must fire
            // the timeout rather than silently going quiet forever.
            None => {
                super::log(
                    "native: Load epoch left Active while still waiting on loadCompleted after \
                     Load returned — publishing load_failed",
                );
                SHARED.load_failed.store(true, Release);
                SHARED.load_timed_out.store(true, Release);
                super::report::note_load_gate_for(
                    crate::route::playback_trace_generation(),
                    super::report::LoadElapsedClass::Over20s,
                );
            }
        }
    }

    // ---------- ACB bind, Kodi/ss4s order: setSinkType(MAIN)+setMediaId+setState(LOADED) ----------
    if eng.stage == Stage::Playing && ACB_OK.load(Relaxed) {
        let id = SHARED.media_id.lock().unwrap().clone();
        if let Some(id) = id {
            unsafe { super::sink().plane_bind(mt, id.as_ptr()) };
            super::log(&format!("SMP ACB bound id={}", id.to_string_lossy()));
            // **Dolby Atmos, to ACB, exactly here** — this is where LG's own client fires it
            // (`libcbe` 0x1b98d78, on LOADCOMPLETED): after setMediaId, and BEFORE the
            // frame-gated setMediaVideoData below. It needs no decoded frame and reads no
            // state; `context` is the `id` we have in hand, which is the whole reason the call
            // exists rather than a forward of the pipeline's own AUDIO_INFO callback (that
            // string carries `track` and `dualMono` and no context). See `acb_send_atmos`.
            //
            // **This looks like it breaks the "never feed audio to ACB" rule and it does not** —
            // the rule is about the audio ELEMENTARY STREAM, which the pipeline owns and which we
            // still never hand ACB. This is a two-key metadata descriptor, and the distinction is
            // now readable rather than remembered (see `acb_send_atmos` in `src/starfish.c` for
            // the addresses). The rule's stated consequence, `SOUND_ERROR_019`, is a literal that
            // exists in NO library on this device.
            //
            // Ran behind `/tmp/nativejelly-atmosacb` first, then measured, then made the default:
            // `rv=1` accepted, 1600 audio AUs fed with `reply=O` and no error of any kind, and the
            // television's own read-out — "Dolby Vision / Dolby Atmos", both lines — photographed
            // in a DISPLAY capture at 11 s. `/tmp/nativejelly-noatmosacb` is the way back out.
            if crate::route::stream_immersive(ps) && !nj_base::devtrig::flag("noatmosacb") {
                let rv = unsafe { super::sink().plane_send_atmos(mt, id.as_ptr()) };
                super::log(&format!("atmos: acb setMediaAudioData rv={rv}"));
            }
            eng.stage = Stage::Bound;
        }
    }

    // ---------- send the WHOLE sourceInfo envelope once frames flow (verbatim, except a
    // container-PQ VP9 stream, see below), then
    // window + PLAYING (setMediaVideoData -> setDisplayWindow -> setState PLAYING) ----------
    if eng.stage == Stage::Bound && !eng.video_info_sent && SHARED.frames.load(Relaxed) >= 2 {
        let bytes = SHARED.source_info.lock().unwrap().clone();
        if let Some(mut bytes) = bytes {
            // A VP9 stream's PQ lives in the container, which the pipeline never sees, so its own
            // envelope says "hdrType":"none". Say HDR10 here when the demuxer found PQ (see
            // `vp9_hdr`). `/tmp/nativejelly-novp9hdr` sends the envelope as the pipeline made it.
            let container_hdr = *SHARED.container_hdr.lock().unwrap();
            if let Some(h) = container_hdr {
                if !nj_base::devtrig::flag("novp9hdr") {
                    if let Some(rewritten) = super::vp9_hdr::rewrite_source_info(&bytes, &h) {
                        super::log(&super::vp9_hdr::log_line(&h));
                        bytes = rewritten;
                    }
                }
            }
            let rv = unsafe { super::sink().plane_send_video_data(mt, bytes.as_ptr() as *const c_char) };
            super::log(&format!(
                "setMediaVideoData rv={rv} frames={}",
                SHARED.frames.load(Relaxed)
            ));
            if rv != -1 {
                // -1 = client-side isJsonError reject; else accepted
                eng.video_info_sent = true;
                let (x, y, w, h, full) = plane_rect();
                unsafe {
                    super::sink().plane_start(mt, c_long::from(x), c_long::from(y), c_long::from(w), c_long::from(h), full)
                };
                eng.stage = Stage::Streaming;
                super::log("setMediaVideoData sent → window+PLAYING");
            }
        }
    }

    // ---------- webOS 5+ (VP_EXPORTED): correct the placement if the real frame size only
    // became known after Load. The demuxer publishes the coded size when it opens the stream,
    // which races the load thread — so the placement above may have used the fallback. Re-placing
    // costs one call, and Kodi re-places on every render-area change anyway.
    // ----------
    if eng.stage >= Stage::Playing && eng.placed_src != (0, 0) {
        let now = SHARED.video_raster();
        if now.0 > 0 && now.1 > 0 && now != eng.placed_src {
            place_exported(mt, eng);
        }
    }

    // ---------- feed AUs after the initial Load has reached Playing. The native clock may itself
    // be Running or Paused: runtime rebuffer and ResumePrime deliberately fill both lanes before
    // issuing Play. NOT while a seek is armed: on a resume the seek is armed before PLAYING, so
    // feeding first would present the file start for a frame before the seek repositions — a
    // visible jump. ----------
    maybe_begin_hls_rebuffer(ps, mt, eng);
    if eng.stage >= Stage::Playing && TX.feed_allowed() && TX.seek_to_ns.load(Relaxed) < 0 {
        if stream {
            // Two-lane feed, then the prime attempt — the ordering and the reason both live in
            // `feed_both_lanes`, so this call site cannot drift from them.
            nj_base::diag::spans::span("feed", || feed_both_lanes(mt, eng));
        } else {
            nj_base::diag::spans::span("feed", || feed_sample(mt, eng));
        }
    }

    // ---------- end-of-stream: the producer hit file EOF (eos_pushed → all AUs to the end were
    // fed) and the pipeline has now played out to within EOS_TAIL of the duration. Mark ended so
    // app.rs tears the player down at the credits instead of freezing on the last frame. Paused
    // at the end stays paused (playpos won't climb) — correct; it fires when resumed. Any seek
    // clears the flag (request_seek), so seeking back from the end doesn't re-trigger. ----------
    // ---------- publish the derived UI state (see PlaybackState's doc) ----------
    // Order matters: a seek in flight outranks "we have frames", because the frames on the panel
    // are the PRE-seek ones and the HUD must show the target, not them.
    set_state(if SHARED.seeking.load(Relaxed) {
        PlaybackState::Seeking
    } else if eng.stage == Stage::Loading {
        PlaybackState::Connecting
    } else if SHARED.hls_rebuffering.load(Relaxed) || SHARED.frames.load(Relaxed) == 0 {
        PlaybackState::Buffering
    } else {
        PlaybackState::Playing
    });

    if eng.eos_pushed && !SHARED.ended.load(Relaxed) {
        let dur = SHARED.duration_ns.load(Relaxed);
        let pos = SHARED.playpos_ns.load(Relaxed);
        if stream_ended(pos, dur, SHARED.pipeline_eos.load(Relaxed)) {
            SHARED.ended.store(true, Relaxed);
            super::log(&format!(
                "EOS reached: playpos={}s/{}s → ended",
                pos / 1_000_000_000,
                dur / 1_000_000_000
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        commit_or_carry_seek, rearm_carried_seek, TX,
        hls_buffered_ms, native_clock_silence_ms, native_clock_stopped, open_failure_action,
        prime_before_play, rebuffer_request_is_current, should_begin_hls_rebuffer,
        OpenFailureAction, CLOCK_WATCH_SINCE_MS, NATIVE_CLOCK_STOPPED_MS, SHARED,
        direct_hold_may_begin, stall_hold_applies, stream_ended,
    };

    /// Issue #63: a Direct Play stream that ran dry stalled with no hold, so the viewer's
    /// Pause/Play restarted it unbalanced and the sound stayed offset from the picture. A
    /// progressive stream fed through the AU queues is now held like segmented HLS — except
    /// after its last access unit, where a stopped clock is the end of the file.
    #[test]
    fn a_progressive_stream_is_held_on_a_stall_until_its_end_of_file() {
        assert!(stall_hold_applies(true, true, false), "segmented HLS is held, as before");
        assert!(stall_hold_applies(true, true, true), "HLS keeps its own end-of-stream rules");
        assert!(
            stall_hold_applies(false, true, false),
            "a Direct Play stream must be held when its clock stops short of the end"
        );
        assert!(
            !stall_hold_applies(false, true, true),
            "past the last access unit nothing can refill a hold"
        );
        assert!(
            !stall_hold_applies(false, false, false),
            "a single-sample feed has no lanes to refill"
        );
    }

    /// The stall evidence from the #63 log, read with the gate the hold uses: the position
    /// callback went silent at 4446 s with well under a second of video left in the queue.
    #[test]
    fn a_direct_play_start_is_not_a_stall() {
        assert!(
            !direct_hold_may_begin(false, None),
            "before the first position tick the reserve reads zero because nothing has played"
        );
        assert!(direct_hold_may_begin(false, Some(0)), "a clock that has run may be held");
        assert!(direct_hold_may_begin(false, Some(NATIVE_CLOCK_STOPPED_MS)));
        assert!(direct_hold_may_begin(true, None), "segmented HLS keeps its own arming");
    }

    #[test]
    fn the_issue_63_stall_is_one_the_gate_recognises() {
        let silent = NATIVE_CLOCK_STOPPED_MS;
        assert!(native_clock_stopped(Some(silent), Some(400)));
        assert!(should_begin_hls_rebuffer(false, -1, 0, Some(400), native_clock_stopped(Some(silent), Some(400))));
    }

    /// **The pipeline's own end-of-stream ends the film even short of the duration.** C1,
    /// 2026-10-20: audio ran 3 s past the last video frame, the clock stopped at 5894 s of
    /// 5897 s after the EOS, and the player sat on the last frame for good because the playhead
    /// never came within a second of the duration.
    #[test]
    fn the_pipelines_end_of_stream_ends_a_film_whose_audio_outlasts_its_video() {
        const S: i64 = 1_000_000_000;
        assert!(!stream_ended(5894 * S, 5897 * S, false), "short of the duration, nothing said");
        assert!(stream_ended(5894 * S, 5897 * S, true), "the pipeline said it reached the end");
        assert!(stream_ended(5896_500_000_000, 5897 * S, false), "within the tail, as before");
        assert!(!stream_ended(5894 * S, 0, false), "no duration, no arithmetic");
    }
    use std::sync::atomic::Ordering::{Relaxed, Release};

    /// The device's measured position-callback period, so the replay below advances in the same
    /// steps the television reports in (`vtick=5 vgap=201ms`; `player::sf_on_event`).
    const POSITION_PERIOD_MS: u32 = 201;

    /// Put the three atomics `hls_buffered_ms` samples back where a fresh session leaves them, so
    /// a replay cannot leak a frozen playhead into another test holding the same serial lock.
    fn clear_hls_reserve_sample() {
        SHARED.hls_video_tail_ns.store(-1, Release);
        SHARED.hls_audio_tail_ns.store(-1, Release);
        SHARED.disp_base.store(0, Relaxed);
        SHARED.playpos_ns.store(0, Relaxed);
    }

    /// **Regression: `pipe_abr_down_collapse` on the television, 2026-09-02.** A 40000 kbps link
    /// collapsed to 500 kbps at t=25 s while a 20000 kbps rung was active. The controller's
    /// descent was correct once it could run, but it could not run for 82 s, and the case failed
    /// its `pos_climb` gate with 38 s of progress in a 120 s run.
    ///
    /// What stopped it is the terminal boundary being defined arithmetically. Segment 9 was
    /// demuxed to a video tail of ~29.96 s; the pipeline then stopped reporting a position
    /// altogether (`play=0pm vtick=0 vgap=0ms`, log line 248, holding `pos=29s` for the next
    /// 77 s) with the playhead parked SHORT of that tail, because the last fed access units
    /// cannot be presented until the ones behind them arrive. So `hls_buffered_ms` stuck at a
    /// small positive remnant forever, `should_begin_hls_rebuffer`'s `buffered_ms == Some(0)`
    /// never became true, no `hls: auto-rebuffer pause` was ever written, and the worker's
    /// `StallGuard` — which reads that same hold as `terminal_hold_started` — never abandoned the
    /// fetch. The 5.17 MB object therefore ran to completion on a 500 kbps link
    /// (`open_probe_ms=82431 total_ms=82682`, log line 323) before any rung decision existed.
    ///
    /// The physical fact the arithmetic cannot see is that the clock has STOPPED. This replays
    /// the numbers the log carries and asserts the hold begins about a second after it stops,
    /// not when the fetch completes.
    #[test]
    fn a_stopped_native_clock_reaches_the_terminal_boundary_the_arithmetic_never_will() {
        let _serial = nj_base::testlock::serial();
        // Segment 9 demuxed: 48 video AUs at 24 fps and 94 AAC frames, ending the tenth 2 s
        // segment of the stream (`hls: segment=9 ... v=48 a=94`, log line 235).
        SHARED.hls_video_tail_ns.store(29_958_000_000, Release);
        SHARED.hls_audio_tail_ns.store(29_980_000_000, Release);
        SHARED.disp_base.store(0, Relaxed);
        // The playhead then froze. The log prints whole seconds, so the exact remnant is not
        // recoverable from it; what the log does prove is that it never reached zero, because the
        // auto-rebuffer line that an exact zero writes was never written in those 77 s.
        SHARED.playpos_ns.store(29_700_000_000, Relaxed);
        let buffered_ms = hls_buffered_ms();
        // Clear the shared sample BEFORE the first assertion: `testlock::serial()` recovers a
        // poisoned lock, so a panic past this point would otherwise leak a frozen playhead into
        // every later serial test (see the test-suite pollution note in `lib.rs`).
        clear_hls_reserve_sample();
        assert_eq!(
            buffered_ms,
            Some(258),
            "the arithmetic reserve the main thread samples is positive and stays there"
        );

        // Walk the silence forward one position-callback period at a time and find the first tick
        // at which the main thread holds the clock. That tick is also what the worker's
        // `StallGuard` reads as `terminal_hold_started`, so it is when the oversized fetch is
        // abandoned and a cheaper rung becomes decidable.
        let mut held_at_ms: Option<u32> = None;
        let mut silence_ms = 0u32;
        while silence_ms <= 82_682 {
            let stopped = native_clock_stopped(Some(silence_ms), buffered_ms);
            if should_begin_hls_rebuffer(false, -1, 5_668, buffered_ms, stopped) {
                held_at_ms = Some(silence_ms);
                break;
            }
            silence_ms += POSITION_PERIOD_MS;
        }
        assert!(
            held_at_ms.is_some_and(|ms| ms <= 1_500),
            "a presentation clock that has physically stopped is the terminal reserve boundary:              expected the hold within 1500 ms of the last position callback, got {held_at_ms:?}              (the device waited 82682 ms for the fetch to complete instead)"
        );
    }

    #[test]
    fn a_failed_original_open_prefers_rollback_then_cold_auto_before_error() {
        use OpenFailureAction::{Error, RollbackPendingOriginal, StartAutoHls};

        assert_eq!(
            open_failure_action(true, true, true),
            RollbackPendingOriginal
        );
        assert_eq!(open_failure_action(false, true, true), StartAutoHls);
        assert_eq!(
            open_failure_action(false, true, false),
            Error,
            "a post-frame failure is not a cold open"
        );
        assert_eq!(
            open_failure_action(false, false, true),
            Error,
            "manual Original stays the user's fixed choice"
        );
    }

    #[test]
    fn segmented_hls_primes_both_lanes_even_without_a_seek() {
        assert!(prime_before_play(false, true));
        assert!(prime_before_play(true, true));
        assert!(prime_before_play(true, false));
        assert!(!prime_before_play(false, false));
    }

    #[test]
    fn boundary_reserves_are_resume_gates_not_mid_acquisition_pause_triggers() {
        assert!(
            !should_begin_hls_rebuffer(false, -1, 3_000, Some(2_999), false),
            "a full acquisition runway cannot be compared to a partially spent buffer mid-fetch",
        );
        assert!(
            should_begin_hls_rebuffer(true, -1, 3_000, Some(2_999), false),
            "the in-flight fetch may still request a controlled hold from its live progress",
        );
        assert!(
            !should_begin_hls_rebuffer(false, 5_303, 5_303, Some(5_167), false),
            "a bounded candidate that reaches its deadline must finish instead of latching a \
             multi-second playback hold at the retrospective replay balance",
        );
        assert!(
            should_begin_hls_rebuffer(false, -1, 3_000, Some(0), false),
            "physical depletion must hold the clock even when a fetch has no measurable prefix",
        );
        assert!(
            should_begin_hls_rebuffer(false, -1, 3_000, Some(258), true),
            "a presentation clock that has stopped is that same physical depletion, observed \
             where the content-time arithmetic cannot reach zero",
        );
    }

    /// The stopped-clock observation is one-sided: it must fire on the device's remnant and must
    /// not fire on a healthy reserve whose callback is merely late.
    #[test]
    fn only_a_reserve_the_stopped_clock_has_outlasted_is_a_terminal_boundary() {
        assert_eq!(NATIVE_CLOCK_STOPPED_MS, 1_005, "five 201 ms position periods");
        assert!(
            !native_clock_stopped(Some(NATIVE_CLOCK_STOPPED_MS - 1), Some(258)),
            "four and a bit periods of silence is jitter, not a stopped clock",
        );
        assert!(
            native_clock_stopped(Some(NATIVE_CLOCK_STOPPED_MS), Some(258)),
            "the device's remnant is smaller than the silence that has already outlasted it",
        );
        assert!(
            !native_clock_stopped(Some(1_200), Some(5_668)),
            "a stream holding 5.6 s of reserve is not starving because one callback was late",
        );
        assert!(
            native_clock_stopped(Some(5_668), Some(5_668)),
            "silence long enough to have presented the whole reserve is the same boundary",
        );
        assert!(
            !native_clock_stopped(None, Some(0)),
            "an epoch with no position callback yet has nothing to call stopped",
        );
        assert!(
            !native_clock_stopped(Some(82_682), None),
            "an unknowable reserve holds nothing, exactly as it arms no StallGuard",
        );
    }

    /// A seek and a session reset both zero `dg_vpres_at`, so the silence must read as absent
    /// rather than as a gap the size of the seek.
    #[test]
    fn a_seek_leaves_no_silence_observation_behind() {
        let _serial = nj_base::testlock::serial();
        let restore = SHARED.dg_vpres_at.swap(0, Relaxed);
        assert_eq!(
            native_clock_silence_ms(),
            None,
            "a cleared presentation stamp is no observation, not an infinite one",
        );
        // And a deliberate hold floors the observation at the moment it was restarted, so a long
        // user Pause cannot be read as a stall on the first tick after Resume.
        SHARED.dg_vpres_at.store(1, Relaxed);
        CLOCK_WATCH_SINCE_MS.store(super::super::vclock_ms(), Relaxed);
        assert!(
            native_clock_silence_ms().is_some_and(|ms| ms < NATIVE_CLOCK_STOPPED_MS),
            "a just-restarted watch cannot already be a stopped clock",
        );
        CLOCK_WATCH_SINCE_MS.store(0, Relaxed);
        SHARED.dg_vpres_at.store(restore, Relaxed);
    }

    #[test]
    fn media_completed_after_a_hold_request_makes_that_request_stale() {
        assert!(rebuffer_request_is_current(true, 10_000, 10_000));
        assert!(
            !rebuffer_request_is_current(true, 10_000, 12_000),
            "a completed and feedable segment removed the underflow the old request described",
        );
        assert!(!rebuffer_request_is_current(false, 10_000, 10_000));
    }

    /// Run one claim landing's seek settlement the way the tails do: the viewer pressed `pressed`
    /// (if anything) during the flight, the claim was built with `pending_seek`, then the reload
    /// resets the mailbox. Returns what was carried, the mailbox after the re-arm, and whether the
    /// reducer still owed the seek intent.
    fn run_carry(pending_seek: i64, pressed: Option<i64>) -> (Option<i64>, i64, bool) {
        let _serial = nj_base::testlock::serial();
        TX.reset();
        crate::route::reject_user_seek();
        if let Some(target) = pressed {
            crate::route::note_user_seek_intent(target);
            TX.seek_to_ns.store(target, Release);
        }
        let carried = commit_or_carry_seek(pending_seek);
        TX.reset_for_reload();
        rearm_carried_seek(carried);
        let landed = TX.seek_to_ns.load(Relaxed);
        let still_owed = crate::route::commit_user_seek();
        TX.reset();
        crate::route::reject_user_seek();
        (carried, landed, still_owed)
    }

    /// Finding: a seek pressed during a claim's flight, when NO seek was pending at claim time
    /// (`pending_seek < 0`), was dropped — `commit_or_carry_seek` returned `None` for every
    /// negative `pending_seek`, and the reload's `TX.reset_for_reload()` then cleared the press.
    #[test]
    fn a_seek_pressed_mid_flight_lands_after_the_reload_when_none_was_pending_at_claim_time() {
        let target = 40_000_000_000;
        let (_, landed, intent_still_owed) = run_carry(-1, Some(target));
        assert_eq!(landed, target, "the mid-flight seek was cleared by the reload instead of carried");
        assert!(intent_still_owed, "the seek intent stays owed for the pump's own seek branch to commit");
    }

    /// A seek pressed AFTER the claim captured an older one supersedes it: carried, not committed.
    #[test]
    fn a_fresher_seek_than_the_claims_is_carried_past_the_reload() {
        let (_, landed, owed) = run_carry(30_000_000_000, Some(50_000_000_000));
        assert_eq!(landed, 50_000_000_000);
        assert!(owed);
    }

    /// The exact-match path: the claim's own seek is still the newest, so the reload crosses it and
    /// the intent is committed (settled) rather than carried.
    #[test]
    fn the_claims_own_seek_is_committed_not_carried() {
        let target = 30_000_000_000;
        let (carried, landed, still_owed) = run_carry(target, Some(target));
        assert_eq!(carried, None);
        assert_eq!(landed, -1, "nothing is re-armed: the reload lands AT the claim's target");
        assert!(!still_owed, "the exact-match commit settled the intent");
    }

    /// No seek anywhere: nothing to carry, nothing to commit.
    #[test]
    fn no_seek_at_all_carries_nothing() {
        let (carried, _, still_owed) = run_carry(-1, None);
        assert_eq!(carried, None);
        assert!(!still_owed);
    }
}

/// #568, at the PUMP level: a direct-play seek on a `VP_EXPORTED` (webOS 5+) session, driven by
/// the real `pump` ticks and the real `feed_stream` against the host sink with the clock sink
/// armed (which reports `VP_EXPORTED`). `reload_at` has no route to reload in a unit rig (an empty
/// URL is ignored), so each call is read off `engine::RELOAD_AT_LOG`; the rig stands in for the
/// reload's EFFECT (a new Engine) where the next seek needs one.
#[cfg(all(test, feature = "hostsim"))]
mod native_seek_pump_tests {
    use super::*;
    use crate::player::ffi_host;
    use crate::player::SeekMode;
    use std::os::raw::c_int;

    pub(super) const TARGET_NS: i64 = 905_000_000_000;
    const NEXT_NS: i64 = 1_200_000_000_000;
    pub(super) const V_STEP_NS: i64 = 41_708_333;

    pub(super) struct Rig {
        pub(super) ps: crate::route::PlaybackSession,
        pub(super) pa: super::super::adapter::PlayerAdapter,
        pub(super) now: u32,
    }

    impl Rig {
        pub(super) fn new(force_seek: Option<c_int>) -> Rig {
            SHARED.reset_session();
            TX.reset();
            super::super::claim_hold::clear();
            ffi_host::reset_native_lifecycle_for_test();
            ffi_host::force_clocksink_for_test(true);
            ffi_host::force_object_ready_for_test(true);
            ffi_host::reset_seek_probe_for_test(force_seek);
            super::super::engine::RELOAD_AT_LOG.lock().unwrap_or_else(|e| e.into_inner()).clear();
            crate::player::set_native_seek_refused(false);
            let mut pa = super::super::adapter::PlayerAdapter::new(unsafe { MainThread::assume() });
            let epoch = SHARED.begin_native_session().expect("native session");
            let mut eng = super::super::engine::streaming_engine_for_test(epoch);
            eng.stage = Stage::Playing;
            pa.install(eng);
            SHARED.duration_ns.store(7_200_000_000_000, Relaxed);
            SHARED.file_size.store(50_000_000_000, Relaxed);
            SHARED.playpos_ns.store(60_000_000_000, Relaxed);
            crate::player::set_seek_mode(SeekMode::NativeSeek);
            Rig { ps: crate::route::PlaybackSession::IDLE, pa, now: 1_000 }
        }

        pub(super) fn frame(&mut self) {
            let _frame = nj_base::task::FrameScope::enter();
            self.now += 16;
            pump(&mut self.ps, &mut self.pa, self.now);
        }

        pub(super) fn eng(&mut self) -> &mut Engine {
            self.pa.engine().expect("engine")
        }

        /// The demux thread's job: the first keyframe at `ns` and the AUs after it.
        fn land_keyframe(&mut self, ns: i64) {
            self.land_keyframe_with_key(ns, 60, crate::aq::AU_KEY);
        }

        /// [`Self::land_keyframe`] with `n` AUs whose first carries `first_key` (the AU's `key`:
        /// `1` an IDR or any plain keyframe, `21` an HEVC CRA, see `aq::AuNode`).
        pub(super) fn land_keyframe_with_key(&mut self, ns: i64, n: i64, first_key: c_int) {
            // The demux thread took the av_seek mailbox before it produced the keyframe.
            SHARED.seek_to_ns.store(-1, Release);
            let au = [0u8; 64];
            let qv = &mut **self.eng().aq_video.as_mut().unwrap() as *mut crate::aq::AuQueue;
            for i in 0..n {
                let key = if i == 0 { first_key } else { 0 };
                crate::aq::aq_push(qv, au.as_ptr(), au.len() as c_int, ns + i * V_STEP_NS, key, 1);
            }
        }

        /// Request a seek and frame until the pump has armed it (flushed, awaiting the keyframe).
        pub(super) fn arm(&mut self, ns: i64) {
            crate::player::request_seek(ns);
            for _ in 0..20 {
                self.frame();
                if self.eng().flushed {
                    return;
                }
            }
            panic!("the pump never armed the seek");
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            crate::player::set_native_seek_refused(false);
            crate::player::set_seek_mode(SeekMode::Segment);
            ffi_host::reset_seek_probe_for_test(None);
            ffi_host::reset_native_lifecycle_for_test();
            ffi_host::force_clocksink_for_test(false);
            ffi_host::force_object_ready_for_test(false);
            SHARED.test_force_native_idle();
            SHARED.reset_session();
            TX.reset();
            crate::route::reset_player_control_for_test(crate::route::idle_session_for_test());
        }
    }

    pub(super) fn reloads() -> Vec<i64> {
        super::super::engine::RELOAD_AT_LOG.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// A decoder that swallows a native surround Opus feed gives no picture and no error, so the
    /// viewer sat on "Buffering" for good. With no way to convert (this rig plans no route) the
    /// stall must still end on the read-out.
    #[test]
    fn a_swallowed_surround_opus_feed_ends_on_the_read_out_not_the_spinner() {
        let _serial = nj_base::testlock::serial();
        let mut rig = Rig::new(None);
        crate::route::feed_native_audio_for_test(&mut rig.ps, "opus", 6);
        let epoch = rig.eng().native_epoch;
        assert!(SHARED.mark_native_load_returned(epoch).is_some(), "premise: the Load returned");
        let eng = rig.eng();
        eng.stage = Stage::Loading;
        for (queue, es) in [(eng.aq_video.as_mut(), 1), (eng.aq_audio.as_mut(), 2)] {
            let q = &mut **queue.expect("the Engine's queues") as *mut crate::aq::AuQueue;
            assert_eq!(crate::aq::aq_push(q, [0u8; 64].as_ptr(), 64, 0, 1, es), 0);
        }
        rig.frame();
        assert_ne!(crate::player::state(&rig.ps), crate::player::PlaybackState::Error, "the watchdog only armed");
        rig.now += super::super::native_stall::NATIVE_AUDIO_STALL_MS + 100;
        rig.frame();
        rig.frame();
        assert_eq!(crate::player::state(&rig.ps), crate::player::PlaybackState::Error);
    }

    #[test]
    fn a_terminal_error_releases_the_pipeline_and_keeps_the_readout() {
        let _serial = nj_base::testlock::serial();
        let mut rig = Rig::new(None);
        SHARED.frames.store(10, Relaxed);
        SHARED.seen_frame.store(true, Relaxed);
        SHARED.demux_io_failed.store(true, Release);
        let cause = crate::player::error_now(&rig.ps).kind;
        rig.frame();
        assert_eq!(crate::player::state(&rig.ps), crate::player::PlaybackState::Error);
        rig.frame();
        assert!(!rig.pa.is_live(), "the failed pipeline is released");
        assert_eq!(crate::player::state(&rig.ps), crate::player::PlaybackState::Error);
        assert_eq!(crate::player::error_now(&rig.ps).kind, cause, "the error survives release");
        assert_eq!(crate::route::unpresented_resume_ns(&rig.ps), 60_000_000_000);
        rig.frame();
        assert_eq!(crate::player::state(&rig.ps), crate::player::PlaybackState::Error);
        crate::player::stop_bufferfeed(&mut rig.ps, &mut rig.pa);
        crate::route::cancel_play(&mut rig.ps);
        assert_ne!(crate::player::state(&rig.ps), crate::player::PlaybackState::Error);
    }

    #[test]
    fn a_terminal_error_during_a_seek_still_releases_a_previously_presented_pipeline() {
        let _serial = nj_base::testlock::serial();
        let mut rig = Rig::new(None);
        // A seek resets frames, but the TV has already presented video this session.
        SHARED.frames.store(0, Relaxed);
        SHARED.seen_frame.store(true, Relaxed);
        SHARED.seeking.store(true, Relaxed);
        SHARED.demux_io_failed.store(true, Release);
        rig.frame();
        rig.frame();
        assert!(!rig.pa.is_live(), "seek-scoped frames must not retain the failed pipeline");
        assert_eq!(crate::player::state(&rig.ps), crate::player::PlaybackState::Error);
        crate::player::stop_bufferfeed(&mut rig.ps, &mut rig.pa);
        crate::route::cancel_play(&mut rig.ps);
    }

    #[test]
    fn pause_after_seek_arming_does_not_spend_the_recovery_budget() {
        let _serial = nj_base::testlock::serial();
        let mut rig = Rig::new(None);
        rig.arm(TARGET_NS);
        assert!(crate::player::pause(&mut rig.pa));
        rig.land_keyframe(TARGET_NS);
        for _ in 0..300 {
            rig.frame();
        }
        assert!(TX.paused.load(Relaxed), "the viewer's Pause remains authoritative");
        assert!(ffi_host::seek_log_for_test().is_empty(), "no feed while user-held");
        assert_eq!(rig.eng().seek_retries, 0, "a held feed is not a stuck demuxer");
        assert!(reloads().is_empty(), "Pause cannot trigger a fresh Load");
        assert!(crate::player::resume(&mut rig.pa));
        for _ in 0..5 { rig.frame(); }
        assert_eq!(ffi_host::seek_log_for_test(), vec![TARGET_NS / 1_000_000]);
        assert!(!rig.eng().rebase_pending);
        assert!(reloads().is_empty());
    }

    #[test]
    fn seek_armed_after_pause_keeps_resume_authorized() {
        let _serial = nj_base::testlock::serial();
        let mut rig = Rig::new(None);
        assert!(crate::player::pause(&mut rig.pa));
        rig.arm(TARGET_NS);
        rig.land_keyframe(TARGET_NS);
        for _ in 0..300 { rig.frame(); }
        assert!(TX.paused.load(Relaxed));
        assert_eq!(rig.eng().seek_retries, 0);
        assert!(crate::player::resume(&mut rig.pa), "a seek must not discard the accepted user hold");
        for _ in 0..5 { rig.frame(); }
        assert_eq!(ffi_host::seek_log_for_test(), vec![TARGET_NS / 1_000_000]);
        assert!(!rig.eng().rebase_pending);
        assert!(reloads().is_empty());
    }

    #[test]
    fn paused_seek_preview_keeps_the_stuck_watchdog_active() {
        let _serial = nj_base::testlock::serial();
        let mut rig = Rig::new(None);
        rig.arm(TARGET_NS);
        assert!(crate::player::pause(&mut rig.pa));
        assert!(TX.begin_paused_seek());
        rig.now += 1300;
        rig.frame();
        assert_eq!(rig.eng().seek_retries, 1, "preview decoding still needs recovery when no keyframe arrives");
        assert!(TX.paused.load(Relaxed), "recovery does not change viewer intent");
        assert!(reloads().is_empty());
    }

    #[test]
    fn a_native_seek_lands_on_the_keyframe_without_a_flush_or_a_reload() {
        let _serial = nj_base::testlock::serial();
        let mut rig = Rig::new(None);
        rig.arm(TARGET_NS);
        assert_eq!(SHARED.seek_to_ns.load(Relaxed), TARGET_NS, "the demux thread is told to av_seek");
        rig.land_keyframe(TARGET_NS);
        for _ in 0..5 {
            rig.frame();
        }
        assert_eq!(ffi_host::seek_log_for_test(), vec![TARGET_NS / 1_000_000], "one native Seek, at the keyframe");
        assert_eq!(ffi_host::flush_calls_for_test(), 0, "Seek flushes itself; the pump must not");
        assert_eq!(ffi_host::segment_calls_for_test(), 0, "the private Segment verbs never run on VP_EXPORTED");
        assert!(reloads().is_empty(), "no fresh Load");
        assert!(!rig.eng().flushed && !rig.eng().rebase_pending, "the seek is applied");
        assert_eq!(crate::player::seek_mode(), SeekMode::NativeSeek);
    }

    /// Arm a Segment seek, land its keyframe and frame until the prime has Played.
    fn segment_seek_played(rig: &mut Rig) {
        crate::player::set_seek_mode(SeekMode::Segment);
        rig.arm(TARGET_NS);
        rig.land_keyframe(TARGET_NS);
        let au = [0u8; 64];
        let qa = &mut **rig.eng().aq_audio.as_mut().unwrap() as *mut crate::aq::AuQueue;
        for i in 0..100 {
            crate::aq::aq_push(qa, au.as_ptr(), au.len() as c_int, TARGET_NS + i * 32_000_000, 1, 2);
        }
        for _ in 0..60 {
            rig.frame();
            if !rig.eng().prime_play {
                break;
            }
        }
        assert!(!rig.eng().prime_play, "PRECONDITION: the seek's prime Played");
        assert!(
            rig.eng().segment_landing.is_some_and(|l| l.has_played()),
            "PRECONDITION: a Segment seek is unresolved past its Play"
        );
    }

    /// Upstream #1313: a Segment seek whose sink stays on the old timeline (Play accepted, no
    /// position on the landed video) used to sit there with nothing on the panel.
    #[test]
    fn a_segment_seek_that_never_reaches_the_panel_reloads_once_at_its_target() {
        let _serial = nj_base::testlock::serial();
        let mut rig = Rig::new(None);
        segment_seek_played(&mut rig);
        for _ in 0..10 {
            rig.frame();
        }
        assert!(reloads().is_empty(), "not before the presentation deadline");
        rig.now += 5_000;
        for _ in 0..4 {
            rig.frame();
            if !reloads().is_empty() {
                break;
            }
        }
        assert_eq!(reloads(), vec![TARGET_NS], "one reload, at the seek's target");
    }

    /// Upstream #1437: a set that sends no displayed-frame counter lands on the clock alone.
    #[test]
    fn a_segment_seek_whose_clock_reaches_the_landed_video_needs_no_reload() {
        let _serial = nj_base::testlock::serial();
        let mut rig = Rig::new(None);
        segment_seek_played(&mut rig);
        let base = rig.eng().seek_base_pts;
        SHARED.dg_vpres_ct.fetch_add(1, Relaxed);
        SHARED.pres_fed.store(base + V_STEP_NS, Relaxed);
        rig.frame();
        assert!(rig.eng().segment_landing.is_none(), "the landing resolved");
        rig.now += 5_000;
        for _ in 0..4 {
            rig.frame();
        }
        assert!(reloads().is_empty());
    }

    #[test]
    fn a_refused_seek_reloads_exactly_once_at_the_target_even_past_the_stuck_watchdog() {
        let _serial = nj_base::testlock::serial();
        let mut rig = Rig::new(Some(0));
        rig.arm(TARGET_NS);
        rig.land_keyframe(TARGET_NS);
        rig.frame(); // the feed refuses the Seek and re-posts the target for the reload
        assert_eq!(ffi_host::seek_log_for_test().len(), 1, "one refused Seek");
        assert_eq!(TX.seek_to_ns.load(Relaxed), TARGET_NS, "re-posted for the reload");
        // Late in the window: the stuck watchdog (SEEK_STUCK_MS) is due on the very next tick, and
        // it runs BEFORE the pending-seek branch.
        rig.now += 5_000;
        for _ in 0..6 {
            rig.frame();
            if !reloads().is_empty() {
                break;
            }
        }
        assert_eq!(ffi_host::seek_log_for_test().len(), 1, "one refused Seek");
        assert_eq!(reloads(), vec![TARGET_NS], "exactly one reload_at, at the user's target");
        assert_eq!(
            SHARED.seek_to_ns.load(Relaxed),
            -1,
            "the demux feed is not re-opened with a second av_seek in Reload mode"
        );
        assert_eq!(crate::player::seek_mode(), SeekMode::Reload);
        assert!(crate::player::native_seek_refused());

        // Another keyframe reaching the flushed engine must not anchor through the private offsets.
        rig.land_keyframe(TARGET_NS + 1_000_000_000);
        for _ in 0..3 {
            rig.eng(); // the real reload replaced the engine; here it is the same, still flushed
            let mt = unsafe { MainThread::assume() };
            super::super::engine::feed_both_lanes(&mt, rig.eng());
        }
        assert_eq!(ffi_host::segment_calls_for_test(), 0, "no setTimeToDecode/setContentInfo/sendSegment, ever");
        assert_eq!(ffi_host::flush_calls_for_test(), 0);
    }

    #[test]
    fn once_refused_the_same_playback_reloads_every_later_seek_without_calling_seek() {
        let _serial = nj_base::testlock::serial();
        let mut rig = Rig::new(Some(0));
        rig.arm(TARGET_NS);
        rig.land_keyframe(TARGET_NS);
        for _ in 0..3 {
            rig.frame();
        }
        assert_eq!(ffi_host::seek_log_for_test().len(), 1);
        assert_eq!(reloads(), vec![TARGET_NS]);

        // The reload starts a NEW session in the same playback: it must not re-offer the Seek.
        let mode = super::super::engine::session_seek_mode(true, crate::player::VP_EXPORTED, None);
        assert_eq!(mode, SeekMode::Reload, "the downgrade survives reload_at");
        crate::player::set_seek_mode(mode);
        // Stand in for the reload's new Engine.
        let epoch = SHARED.begin_native_session().unwrap_or(0);
        let mut fresh = super::super::engine::streaming_engine_for_test(epoch);
        fresh.stage = Stage::Playing;
        rig.pa.install(fresh);
        crate::player::request_seek(NEXT_NS);
        for _ in 0..4 {
            rig.frame();
        }
        assert_eq!(reloads(), vec![TARGET_NS, NEXT_NS], "the next seek is a reload");
        assert_eq!(ffi_host::seek_log_for_test().len(), 1, "Seek is not called again this playback");
        assert_eq!(ffi_host::segment_calls_for_test(), 0);

        // A fresh play is a new playback and gets to try the native Seek again.
        let _ = crate::player::start_bufferfeed_tracked(&mut rig.ps, &mut super::super::adapter::PlayerAdapter::new(unsafe { MainThread::assume() }));
        assert!(!crate::player::native_seek_refused(), "a fresh play clears the latch");
    }
}

#[cfg(all(test, feature = "hostsim"))]
#[path = "dv_start_pump_tests.rs"]
mod dv_start_pump_tests;
