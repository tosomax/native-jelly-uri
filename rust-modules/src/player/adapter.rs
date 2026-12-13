//! **The Player ADAPTER** — the native session object and the main-thread token that confines it
//! (restructure spec §2.2, phase 9).
//!
//! An adapter holds OS/FFI resources and never logical state; the decisions live one field away in
//! [`crate::player::machine::Player`]. What this one holds is the [`Engine`] — the Starfish/ACB
//! session, its HTTP stream box, its AU queues and the handles of the three worker threads that
//! read raw pointers into all three — together with the [`MainThread`] token.
//!
//! # Why the slot moved here, and what replaced the token argument
//!
//! Until phase 9 the slot was `static mut ENGINE: Option<Engine>`, reachable only through four
//! accessors that each took a `&MainThread`. That argument was the enforcement: the accessor
//! handed out a `&'static mut` to a `static mut`, a second caller on another thread is instant UB,
//! and `static mut` carries no `Sync` bound to stop one (verified by compiling the counterexample
//! — see `docs/async-model-decision.md`).
//!
//! The reasoning is unchanged and the enforcement is stronger. **The token is now CONSUMED at
//! construction** ([`PlayerAdapter::new`] takes it by value, and `nj_run` is the only place that
//! can mint one), so holding a `&mut PlayerAdapter` IS the proof the old argument stood in for —
//! and it is a proof the borrow checker keeps rather than one a caller could satisfy twice. Two
//! live `&mut` to the engine no longer requires a convention: it does not compile.
//!
//! The rest of `player/engine.rs` keeps its `mt: &MainThread` parameters unchanged. They gate a
//! DIFFERENT thing — the ACB/Starfish seam (`tv::sink::VideoSink`'s methods, whose bind order is a
//! sequence of calls with no locking behind it) — and that surface is not this module's.

use super::engine::Engine;
use super::uri_route::{UriGlue, UriPlayback, Which};
use nj_base::task::MainThread;

/// A torn-down URI session whose bus release has not confirmed yet. Parked by
/// `engine::teardown_uri` (which polls it exactly once) and driven once a frame
/// by `engine::poll_release_frame` until its settle destroys the window — the
/// window is never destroyed before the release, and the main thread never
/// sleeps waiting for it (the session's `RELEASE_ALLOWANCE_MS` bounds the
/// settle itself). A start arriving meanwhile queues here instead of loading
/// over the still-bound window.
pub(crate) struct PendingUriRelease {
    pub(crate) session: UriPlayback,
    /// A start deferred behind this release; launched the frame the settle
    /// completes (or aborted by a stop, exactly like the feed machine's queue).
    pub(crate) queued_start: Option<crate::route::RouteStartTransaction>,
}

/// The one live native session, as a sum type (plan v5 D1): the type IS the state, so
/// no `kind` flag can disagree with what is actually in the slot. The `Uri` arm carries
/// the route attempt beside the session because the foreground/double-start guards
/// compare attempt identity, not engine type — an `Engine`-only guard reading a Uri
/// slot as "nothing live" would happily start a second load over a live URI play.
pub(crate) enum Session {
    Feed(Engine),
    Uri {
        attempt: crate::route::RouteStartAttempt,
        session: UriPlayback,
        glue: UriGlue,
    },
}

/// The pump's one borrow of the slot: session and seam token from disjoint fields, so
/// the match in `pump` is exhaustive and no feed-only arm is reachable from a Uri play
/// (and vice versa). The Uri arm carries the glue state the pump's URI driver owns.
pub(crate) enum PumpArm<'a> {
    Feed(&'a mut Engine, &'a MainThread),
    Uri(&'a mut UriPlayback, &'a mut UriGlue, &'a MainThread),
    None,
}

/// The `ENGINE` slot and its confinement, as one owned value (`App.adapters.player`).
pub(crate) struct PlayerAdapter {
    /// Proof, held rather than passed: see the module doc. It is a ZST, so this costs nothing and
    /// is what makes `&mut PlayerAdapter` mean "the main thread, exclusively".
    mt: MainThread,
    /// The live native session, or `None` between playbacks.
    session: Option<Session>,
    repair: Option<(u64, std::sync::mpsc::Receiver<Result<(), nj_platform::tv::sandbox::Failure>>)>,
    /// A timed-out native `Load` whose media thread had not returned when its Engine was torn
    /// down. Owned here, not by a static, for the same reason the Engine is: releasing it calls
    /// the Starfish seam, which only the main thread may do. See `engine::AbandonedLoad`.
    abandoned_load: Option<super::engine::AbandonedLoad>,
    /// A real stop's native object whose `Unload` is still running on its worker
    /// (`engine::PendingRelease`): the worker's handle and the Engine it keeps alive. What may
    /// happen to it is decided by [`release`](Self::release), the pure machine this holds beside it.
    /// **The fence the off-frame release relies on is `player::sink()`:** while the object is
    /// `Releasing` the main thread's verbs reach the `RefusingSink` fence (`player::FENCE`), so [`mt`](Self::mt) and
    /// [`split`](Self::split) hand out the token without waiting for the worker (PLX-NATIVE-1Q: that
    /// wait had no bound). A `RefCell` because `take_finished_release` takes `&self`; the adapter is
    /// `!Send` (it holds the token), so the cell never crosses a thread.
    pending_release: std::cell::RefCell<Option<super::engine::PendingRelease>>,
    /// A URI session stopped by teardown whose bus release is still owed (see
    /// [`PendingUriRelease`]). Plain field, not a `RefCell`: every access is
    /// `&mut self` on the main thread, unlike the feed release's `&self` peek.
    pending_uri_release: Option<PendingUriRelease>,
    release: super::release::NativeRelease,
    /// A hero PREVIEW's start was queued behind the release: whether its slot counts as admitted
    /// once the Load actually launches (`None`: no preview start is queued). Admission is taken
    /// when the queued start runs, never when it is merely queued.
    preview_admission: Option<bool>,
}

impl PlayerAdapter {
    /// Take the token. `app::boot` calls this once, with the token `nj_run` minted.
    pub(crate) fn new(mt: MainThread) -> Self {
        Self {
            mt,
            session: None,
            repair: None,
            abandoned_load: None,
            pending_release: std::cell::RefCell::new(None),
            pending_uri_release: None,
            release: super::release::NativeRelease::new(),
            preview_admission: None,
        }
    }

    /// The preview's start was just deferred: it is admitted (`admit`) or refused when it runs.
    pub(crate) fn admit_preview_at_launch(&mut self, admit: bool) {
        self.preview_admission = Some(admit);
    }

    /// The queued start ended; settle the preview's admission with how it ended. `launched` false
    /// (refused at the deadline, failed) counts as a refused admission; a cancelled start
    /// (`settle = false`) leaves the preview machine to the stop that cancelled it.
    pub(super) fn settle_preview_admission(&mut self, launched: bool, settle: bool) {
        if let Some(admit) = self.preview_admission.take() {
            if settle {
                if launched && admit {
                    super::preview::note_admitted();
                } else {
                    super::preview::note_admission_refused();
                }
            }
        }
    }

    /// Park a real stop's off-frame release. At most one exists: a start over it is deferred.
    pub(crate) fn park_release(&mut self, release: super::engine::PendingRelease) {
        let (epoch, at) = (release.epoch(), release.handed_off_at());
        {
            let mut slot = self.pending_release.borrow_mut();
            debug_assert!(slot.is_none(), "a second off-frame release cannot exist");
            *slot = Some(release);
        }
        self.release_step(&super::release::ReleaseEvent::UnloadHandedOff { epoch, at }, &mut Vec::new());
    }

    /// Is a stopped native object's `Unload` still owed its main-thread tail?
    #[cfg(all(test, feature = "hostsim"))]
    pub(crate) fn has_pending_release(&self) -> bool {
        self.pending_release.borrow().is_some()
    }

    /// The release machine's verdict on one event; the effects are the caller's to run.
    pub(super) fn release_step(&mut self, event: &super::release::ReleaseEvent, fx: &mut Vec<super::release::ReleaseEffect>) {
        self.release.step(event, fx);
        // Publish the one fact `player::state` needs (no session copy of it can drift).
        super::SHARED
            .start_queued
            .store(self.release.has_queued(), std::sync::atomic::Ordering::Release);
    }

    /// An `Unload` is running or overdue: the object slot is not free.
    pub(crate) fn release_busy(&self) -> bool {
        self.release.is_busy()
    }

    /// The `Unload` outlived its deadline: it stays parked and every start is refused.
    #[cfg(all(test, feature = "hostsim"))]
    pub(crate) fn release_overdue(&self) -> bool {
        self.release.is_overdue()
    }

    /// The parked release, taken only once its worker has returned (so joining it cannot block).
    pub(super) fn take_finished_release(&self) -> Option<super::engine::PendingRelease> {
        let mut slot = self.pending_release.borrow_mut();
        if slot.as_ref().is_some_and(|p| p.is_finished()) {
            slot.take()
        } else {
            None
        }
    }

    /// The parked release whether or not its worker returned: only the exit, which leaks it
    /// (`engine::leak_parked_for_exit`), takes it that way.
    pub(super) fn take_pending_release_any(&self) -> Option<super::engine::PendingRelease> {
        self.pending_release.borrow_mut().take()
    }

    /// Park a URI session teardown stopped but could not yet release: at most
    /// one exists, because no new session can start while the slot is full
    /// (`engine::start_bufferfeed_for` queues behind it).
    pub(crate) fn park_uri_release(&mut self, session: UriPlayback) {
        debug_assert!(self.pending_uri_release.is_none(), "a second parked URI release cannot exist");
        self.pending_uri_release = Some(PendingUriRelease {
            session,
            queued_start: None,
        });
    }

    /// Is a URI release still owed its settle?
    pub(crate) fn has_pending_uri_release(&self) -> bool {
        self.pending_uri_release.is_some()
    }

    /// Poll the parked URI release exactly once. `true` when its settle has run
    /// (or nothing is parked): the caller then takes and drops it.
    pub(crate) fn poll_pending_uri_release_once(&mut self, now_ms: u64) -> bool {
        let mt = &self.mt;
        let Some(parked) = self.pending_uri_release.as_mut() else {
            return true;
        };
        super::uri_route::poll_uri_release(&mut parked.session, mt, now_ms)
    }

    /// Queue `route_start` behind the parked release, returning the transaction
    /// it superseded (the caller settles the old one, as the release machine
    /// does for a superseded queued start).
    pub(crate) fn queue_uri_release_start(
        &mut self,
        route_start: crate::route::RouteStartTransaction,
    ) -> Option<crate::route::RouteStartTransaction> {
        let parked = self.pending_uri_release.as_mut()?;
        let superseded = parked.queued_start.replace(route_start);
        superseded.filter(|old| *old != route_start)
    }

    /// The start queued behind the parked release, taken (a stop cancels it).
    pub(crate) fn take_uri_queued_start(&mut self) -> Option<crate::route::RouteStartTransaction> {
        self.pending_uri_release
            .as_mut()
            .and_then(|parked| parked.queued_start.take())
    }

    /// The parked URI release, taken once its settle has run (or by the exit,
    /// which leaks it instead of dropping it under a live bus session).
    pub(crate) fn take_pending_uri_release(&mut self) -> Option<PendingUriRelease> {
        self.pending_uri_release.take()
    }

    /// UI-thread resource effect. The owner spends the attempt before the worker can run.
    pub(crate) fn repair_sandbox(&mut self, owner: &mut super::machine::RepairAttempt, supported: bool) {
        let Some(token) = owner.begin(supported) else { return; };
        let (tx, rx) = std::sync::mpsc::channel();
        if nj_base::task::spawn_small("jail repair", move || {
            let _ = tx.send(nj_platform::tv::sandbox::repair());
        }) {
            self.repair = Some((token, rx));
        } else {
            owner.complete(token, Err(nj_platform::tv::sandbox::Failure::StartFailed));
        }
    }

    /// Poll on every app frame, including while the player page is absent.
    pub(crate) fn poll_repair(&mut self, owner: &mut super::machine::RepairAttempt) -> bool {
        let Some((token, rx)) = self.repair.as_ref() else { return false; };
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(std::sync::mpsc::TryRecvError::Empty) => return false,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Err(nj_platform::tv::sandbox::Failure::StartFailed),
        };
        let changed = owner.complete(*token, result);
        self.repair = None;
        changed
    }

    /// The live FEED session, borrowed mutably — `None` on the Uri arm, which is the
    /// right answer for every feed-only guard (they no-op: there is no Engine to
    /// release, suspend or follow). Signature deliberately unchanged from the
    /// pre-sum-type slot so the ~20 feed call sites compile untouched.
    #[inline]
    pub(crate) fn engine(&mut self) -> Option<&mut Engine> {
        match self.session.as_mut() {
            Some(Session::Feed(e)) => Some(e),
            _ => None,
        }
    }

    /// The live URI (TV-player) session, borrowed mutably.
    #[inline]
    pub(crate) fn uri(&mut self) -> Option<&mut UriPlayback> {
        match self.session.as_mut() {
            Some(Session::Uri { session, .. }) => Some(session),
            _ => None,
        }
    }

    /// Is the live session a URI play?
    #[inline]
    pub(crate) fn is_uri(&self) -> bool {
        matches!(self.session, Some(Session::Uri { .. }))
    }

    /// The live session's route attempt, either arm — the identity the
    /// double-start/foreground guards compare (see [`Session`]).
    #[inline]
    pub(crate) fn live_attempt(&self) -> Option<crate::route::RouteStartAttempt> {
        match self.session.as_ref() {
            Some(Session::Feed(e)) => Some(e.route_start),
            Some(Session::Uri { attempt, .. }) => Some(*attempt),
            None => None,
        }
    }

    /// Which backend is live — a pure projection of the sum type for the HUD badge,
    /// never a stored flag that could drift from it. Its consumer is
    /// `player::observe_video_plane`, which republishes it into the render
    /// path's `SHARED.dg_engine_kind` mirror (plan R1; `engine_badge`).
    ///
    /// An empty live slot is not the whole truth while a URI release is PARKED
    /// (`pending_uri_release`): teardown emptied the slot, but the parked
    /// session's exported window is still live until its settle destroys it (up
    /// to the session's `RELEASE_ALLOWANCE_MS`), and the TV player is still the
    /// engine on the panel. Answering `None` there made the badge vanish and
    /// the opaque-surface bit drop over a video still playing, with no log
    /// line. The parked session therefore projects `Uri` too — the same
    /// engine identity the live arm reports before its window exists — and
    /// the projection returns to `None` only when the settle has taken the
    /// parked session (window destroyed).
    #[inline]
    pub(crate) fn which(&self) -> Option<Which> {
        match self.session {
            Some(Session::Feed(_)) => Some(Which::Feed),
            Some(Session::Uri { .. }) => Some(Which::Uri),
            None => super::uri_route::parked_which(
                self.pending_uri_release.as_ref().map(|p| &p.session),
            ),
        }
    }

    /// Is a URI window live on the panel — the live session's, or the PARKED
    /// release's while its settle is still owed (see [`which`](Self::which)):
    /// the window outlives the slot it was emptied from, so the opaque-surface
    /// bit must follow the window, not the slot. `observe_video_plane` is the
    /// consumer.
    pub(crate) fn uri_surface_bound(&self) -> bool {
        let live = match &self.session {
            Some(Session::Uri { session, .. }) => Some(session),
            _ => None,
        };
        super::uri_route::uri_surface_bound(
            live,
            self.pending_uri_release.as_ref().map(|p| &p.session),
        )
    }

    /// Is a session live? Distinct from [`engine`](Self::engine) because it answers without taking
    /// the exclusive borrow — `start_bufferfeed`'s double-start guard only needs to ask.
    /// Both arms count: a live URI session is a live session for every guard.
    #[inline]
    pub(crate) fn is_live(&self) -> bool {
        self.session.is_some()
    }

    /// Install the freshly-built FEED session. Overwriting a live slot would DROP an Engine whose
    /// workers hold raw pointers into the boxes it owns; `start_bufferfeed` guards on
    /// [`is_live`](Self::is_live) first.
    #[inline]
    pub(crate) fn install(&mut self, e: Engine) {
        self.session = Some(Session::Feed(e));
    }

    /// Install a freshly-built session of either arm (the URI start).
    #[inline]
    pub(crate) fn install_session(&mut self, s: Session) {
        debug_assert!(self.session.is_none(), "installing over a live session");
        self.session = Some(s);
    }

    /// Take the FEED session out of the slot; the caller then joins its workers and drops
    /// it. On the Uri arm this is `None` and leaves the slot intact — teardown takes the
    /// whole slot ([`take_session`](Self::take_session)) to match exhaustively.
    #[inline]
    pub(crate) fn take(&mut self) -> Option<Engine> {
        if !matches!(self.session, Some(Session::Feed(_))) {
            return None;
        }
        match self.session.take() {
            Some(Session::Feed(e)) => Some(e),
            _ => unreachable!("arm just matched"),
        }
    }

    /// Take whichever session is live out of the slot.
    #[inline]
    pub(crate) fn take_session(&mut self) -> Option<Session> {
        self.session.take()
    }

    /// The pump's one borrow: live session and seam token split from disjoint fields.
    #[inline]
    pub(crate) fn pump_arm(&mut self) -> PumpArm<'_> {
        match self.session.as_mut() {
            Some(Session::Feed(e)) => PumpArm::Feed(e, &self.mt),
            Some(Session::Uri { session, glue, .. }) => PumpArm::Uri(session, glue, &self.mt),
            None => PumpArm::None,
        }
    }

    /// Park a still-in-flight Load for a later main-thread release. At most one can exist: the
    /// C seam owns one object at a time and every start is refused while this slot is full.
    pub(crate) fn park_abandoned_load(&mut self, load: super::engine::AbandonedLoad) {
        debug_assert!(self.abandoned_load.is_none(), "a second abandoned Load cannot exist");
        self.abandoned_load = Some(load);
    }

    /// Is a native object still parked behind a Load that has not been released?
    pub(crate) fn has_abandoned_load(&self) -> bool {
        self.abandoned_load.is_some()
    }

    /// The parked Load, borrowed mutably (its once-only log latch), or taken once it returned.
    pub(crate) fn abandoned_load_mut(&mut self) -> Option<&mut super::engine::AbandonedLoad> {
        self.abandoned_load.as_mut()
    }

    pub(crate) fn take_abandoned_load(&mut self) -> Option<super::engine::AbandonedLoad> {
        self.abandoned_load.take()
    }

    /// The token, for the ACB/Starfish seam. `tv::sink::VideoSink`'s methods still take one — see the
    /// module doc for why that surface keeps its own argument.
    ///
    /// Does not wait for a pending off-frame release: a caller holding the token may call any verb,
    /// and while the object is `Releasing` `player::sink()` answers a sink on which every verb is
    /// a no-op, so none of them reaches the object the worker is inside.
    #[inline]
    pub(crate) fn mt(&self) -> &MainThread {
        &self.mt
    }

    /// The session AND the token at once, borrowed from disjoint fields.
    ///
    /// `pump` needs both for the whole of its body — it reads the live `Engine` and issues
    /// `sf_pause`/`sf_flush` against the same session — and two separate accessor calls cannot
    /// give it that, `engine()` taking `&mut self` and [`mt`](Self::mt) `&self`. One `&mut self`
    /// split into two field borrows can, and the borrow checker still refuses to let either
    /// outlive a `reload_*` that replaces the slot: that is the `eng` dangles rule of `pump`,
    /// which was a COMMENT for as long as the slot handed out `&'static mut`.
    #[inline]
    pub(crate) fn split(&mut self) -> (Option<&mut Engine>, &MainThread) {
        let eng = match self.session.as_mut() {
            Some(Session::Feed(e)) => Some(e),
            _ => None,
        };
        (eng, &self.mt)
    }
}

#[cfg(test)]
mod repair_receipt_tests {
    use super::*;
    use nj_platform::tv::sandbox::{Failure, State};
    #[test]
    fn a_receipt_lands_without_a_player_screen_and_cannot_rearm_the_attempt() {
        let mut owner = super::super::machine::RepairAttempt::new();
        let token = owner.begin(true).unwrap();
        let mut adapter = PlayerAdapter::new(unsafe { MainThread::assume() });
        let (tx, rx) = std::sync::mpsc::channel();
        adapter.repair = Some((token, rx));
        assert!(!adapter.poll_repair(&mut owner));
        tx.send(Err(Failure::Timeout)).unwrap();
        assert!(adapter.poll_repair(&mut owner));
        assert_eq!(owner.state(), State::Failed(Failure::Timeout));
        assert!(!adapter.poll_repair(&mut owner));
        assert_eq!(owner.begin(true), None);
    }
}
